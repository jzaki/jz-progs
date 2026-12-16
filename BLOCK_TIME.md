# Keeping LEZ block timestamps near real time

A block's timestamp is its producer's wall clock. Programs act on it, through validity windows (`timestamp_window`) and clock reads (`ReadTimestamp`), so a sequencer with a bad clock can open a time-lock early or keep one shut.

This doc covers two things:
- **The bounds that are built** (§2): a block must be stamped after its parent, and a final block must be stamped near the start of the L1 slot it finalized in.
- **A proposal not built** (§4–§6): sequencers attest to when they saw each block, so a node catching up can check the timestamp against what the committee observed.

Status: §2 is built on LEZ branch `jzaki/bound-block-timestamp` (`a6ea41994`, on `dev` at `397f493b7`), not merged. §4 onwards is a design only. No malice is assumed throughout: an out-of-bounds block is invalid, but its producer is not penalised.

Links go to the LEZ working tree on that branch.

## 1. Before the branch

The only check was that a block's last transaction is the clock tick for its header's ID and timestamp ([apply.rs:193](../logos-execution-zone/lez/chain_state/src/apply.rs#L193)). The producer stamps the block with `chrono::Utc::now()`. Nothing stopped the timestamp going backwards, or drifting any distance from real time.

## 2. What the branch adds

| Rule | Bound | Checked | On failure |
|---|---|---|---|
| 1. After the parent | `timestamp > parent's`, read from the clock account | Every apply path, in `apply_judged_block_to_state` ([apply.rs:198](../logos-execution-zone/lez/chain_state/src/apply.rs#L198)) | `TimestampNotIncreasing` |
| 2. Near the L1 slot | `slot_start − 1 h ≤ timestamp ≤ slot_start + 30 s`, where `slot_start` is when the L1 slot holding the block's channel message starts | The final tier only ([chain.rs:739](../logos-execution-zone/lez/chain_state/src/chain.rs#L739)) | `TimestampOffL1Slot` |

Genesis is exempt from both. The constants are in [timestamp.rs:27](../logos-execution-zone/lez/chain_state/src/timestamp.rs#L27).

Both rules read only chain data, so every node reaches the same verdict, including one that syncs months later:
- **Rule 1** reads the parent's timestamp from the clock account in the pre-state.
- **Rule 2** needs each slot's start time. The bedrock actor reads the L1's era schedule from `/time/info` before the first event that finalizes anything ([channel.rs:157](../logos-execution-zone/lez/sequencer/actors/bedrock/src/actor/channel.rs#L157)). It then stamps each finalized `ChannelEntry` with its slot's start in `final_slot_start`. `SlotClock` computes slot starts the same way the L1's own `EraSchedule::checked_time_of` does ([timestamp.rs:124](../logos-execution-zone/lez/chain_state/src/timestamp.rs#L124)).

**Not slashed.** Both errors count as invalid blocks, so the final tier skips them like any other invalid block. Neither blames the producer ([ingest_error.rs:149](../logos-execution-zone/lez/chain_state/src/ingest_error.rs#L149)), so `faults::block_offence` never reports one.

**The producer** stamps a block `max(now, parent + 1)` and warns when the parent is stamped well ahead of its clock ([lib.rs:1377](../logos-execution-zone/lez/sequencer/core/src/lib.rs#L1377)). A clock that steps back still produces valid blocks.

### 2.1 Why there is no cap on the step from the parent

A rule like "at most N minutes after the parent" looks like an upper bound, but it fails two ways:
- **It doesn't bound drift.** The cap applies per block, so it compounds. With a 5-minute cap, a fast clock reaches an hour ahead within 12 blocks.
- **It can halt the chain.** After an outage of length D, the next honest block's timestamp is D after its parent. If D is more than the cap, the producer may stamp at most `parent + cap`, which is in the past. Rule 2 rejects anything over an hour behind. So after an outage longer than `cap + 1 h`, no valid timestamp exists and the chain stops for good.

Only an outside reference bounds drift. Rule 2 is the upper bound: at most 30 seconds past the slot start.

### 2.2 What the rules leave open

- **The head tier is unchecked against real time.** Rule 2 needs the slot a block finalized in. Head blocks have no slot yet, because the pinned zone SDK's `InscriptionInfo` has none. A far-future block can sit in the head until finality parks it. Final state is never affected, but head state is.
- **The lag bound is loose.** One hour has to cover building a block, landing it on L1, and resubmitting pending blocks after a restart. A timestamp up to an hour stale passes.
- **Every reference is L1 time.** If the L1's clock is wrong, LEZ inherits it.

## 3. What any time source must give

A rule that marks blocks invalid must give the same answer on every node, at any time. A node's own clock fails that: a node syncing a year-old block would reject everything. So a local observation can't be the rule's input directly. It has to become **chain data** first: signed, recorded and replayable.

There are two such sources:
- **L1 slot time**, already agreed by the L1 and readable for free. Rule 2 uses it.
- **Committee observations**: sequencers record when they saw each block (§4).

## 4. Proposal: committee seen-at attestations

### 4.1 The attestation

```rust
/// A sequencer saw block `block_id`, hashed `block_hash`, at `seen_at` ms by its clock.
struct SeenAt {
    block_id: u64,
    block_hash: HashType,
    seen_at: u64,
}

struct SignedSeenAt {
    seen: SeenAt,
    signer: SequencerKey,
    /// Over a domain-separated message, like `slash_approval_message`:
    /// `"/LEZ/v0.4/SeenAt/…" || channel_id || salt || seen`.
    signature: [u8; 64],
}
```

The domain separation matches [`slash_approval_message`](../logos-execution-zone/lez/programs/sequencer_stake/core/src/lib.rs#L401), so a signature can't be replayed as another kind of approval, or on another channel.

### 4.2 Flow

1. **Observe.** A committee sequencer notes its clock the first time it sees block N.
2. **Sign and gossip.** It signs a `SeenAt` and publishes it on a new per-channel topic, next to the existing approvals topics ([gossip actor.rs:362](../logos-execution-zone/lez/sequencer/actors/gossip/src/actor.rs#L362)).
3. **Collect.** Every sequencer pools the attestations by block.
4. **Record.** A producer includes the attestations for earlier blocks in its block, through a system transaction. The receiving program checks each signature, and checks that the signer is on the committee.
5. **Judge.** Once a block's attestations are recorded, its verdict is computed from them (§4.3).

### 4.3 The verdict

- **Use the median, not the average.** One broken clock can move an average any distance. The median ignores any minority of bad clocks, at no extra cost.
- **Bounds:** `median − lag ≤ timestamp ≤ median + lead`. The lag covers the time from production to being seen, so it is asymmetric like rule 2.
- **Quorum:** a verdict needs attestations from a set fraction of the committee, such as two thirds, the slashing threshold ([sequencer_stake lib.rs:372](../logos-execution-zone/lez/programs/sequencer_stake/core/src/lib.rs#L372)). Short of quorum, the block stands.

### 4.4 Catching up

A syncing node never uses its own clock. It replays the recorded attestations, verifies them, and recomputes the median and verdict. That is deterministic, as rules 1 and 2 are.

### 4.5 What it reuses

Slashing already takes signed observations from many sequencers to an on-chain verdict:

| Slashing piece | Seen-at counterpart |
|---|---|
| `Offence` ([slasher protocol.rs:19](../logos-execution-zone/lez/sequencer/actors/slasher/src/protocol.rs#L19)) | `SeenAt` |
| `Approval`, gossiped on the approvals topic ([protocol.rs:61](../logos-execution-zone/lez/sequencer/actors/slasher/src/protocol.rs#L61)) | `SignedSeenAt` on a seen-at topic |
| The slasher actor's pool, and `Propose` for a block | A seen-at pool, and inclusion in a block |
| `Message::Slash { approvals }`, checked against two thirds of the committee ([lib.rs:117](../logos-execution-zone/lez/programs/sequencer_stake/core/src/lib.rs#L117)) | A system transaction carrying `SignedSeenAt`s, checked against a quorum |

System-upgrade approvals ([`SignedApproval`](../logos-execution-zone/lez/programs/system_upgrader/core/src/lib.rs#L274)) follow the same pattern.

## 5. Hard problems

### 5.1 The verdict comes after the block

This is the main obstacle. Attestations for block N are made after N exists and recorded in a later block, so N has already been applied and built on by the time its verdict is known. Today an invalid block is skipped at finality before anything is final on top of it ([finality.md](../logos-execution-zone/docs/lez-guide/src/integrate/finality.md)). LEZ has no way to reject a block after later blocks build on it.

The options:

| Option | How | Cost |
|---|---|---|
| A. Gate finality | The final tier doesn't apply N until N's attestations are themselves final | Slower finality. Needs a timeout rule for attestations that never arrive |
| B. Reject after the fact | A late verdict drops N and every block built on it | Rewinds final state, which breaks what "final" means. Not recommended |
| C. Flag only | The verdict is recorded but doesn't invalidate N: it feeds metrics, alerts, or a later reputation or slashing rule | No rollback, but nothing is marked invalid |

A is the only option that keeps "invalid at finality" without rewinding state. C is the cheap first step: it measures how far real timestamps sit from the committee's view before any rule depends on it.

### 5.2 When sequencers first see a block

Blocks aren't gossiped. The topics carry transactions, configs, slash approvals and system approvals ([gossip actor.rs:349-370](../logos-execution-zone/lez/sequencer/actors/gossip/src/actor.rs#L349)). Other sequencers first see a block when its channel message lands on L1 and enters their view. So `seen_at` already includes the landing delay that forces rule 2's one-hour lag.

To get bounds much tighter than rule 2, blocks would also need gossiping when produced. Without that, attestations measure much the same thing rule 2 already does, at far greater cost.

### 5.3 Who attests, and absences

- Only the committee in force when N was produced should count, so the record must say which committee that was.
- If sequencers are offline the quorum isn't met. Under option A that delays finality, so a timeout must decide.

### 5.4 Volume

Every committee member attesting to every block adds committee-size signatures per block. The network configs create a block every 10 to 30 seconds (`block_create_timeout`). Two ways to cut it:
- **Flag only on disagreement.** A sequencer signs only when `|seen_at − timestamp|` is out of bounds, and a block is invalid once a quorum has flagged it. This is the slashing flow almost exactly, and costs nothing when clocks are fine. Late verdicts remain.
- **Batch.** One attestation covers a run of blocks: a root over their `(hash, seen_at)` pairs, signed once.

### 5.5 Trust

No malice is assumed now. If that changes:
- The median survives any minority of liars.
- An attester whose `seen_at` provably predates the block's production can't be detected from these messages alone.
- Attesting with the channel signing key ties attestations to staked identities, which slashing already relies on.

## 6. Compared

| | Rule 2 (built) | Rule 2 at head time | Seen-at attestations |
|---|---|---|---|
| Time source | L1 slot | L1 slot | Committee clocks, median |
| Deterministic for late sync | Yes | Yes | Yes, from recorded attestations |
| When a bad block is caught | Finality | When it enters the view | After its attestations are recorded |
| Tightness | −1 h / +30 s | Same | Tighter only if blocks are gossiped (§5.2) |
| Extra cost | None | None | Signatures and transactions per block |
| Needs | Nothing more | Inclusion slot on `InscriptionInfo` from the zone SDK | A new topic, pool, system transaction, a verdict program, and an answer to §5.1 |
| Independent of L1 time | No | No | Yes |

## 7. Recommendation

1. **Merge §2 as it is.** It bounds timestamps against real time on both sides, deterministically, at no runtime cost.
2. **For earlier detection, move rule 2 into the head tier.** It needs the zone SDK to report the slot of the L1 block holding each adopted inscription. That is the slot the block will finalize in if that branch finalizes, so the check stays deterministic per view.
3. **Build attestations only for a time source that doesn't depend on the L1, or for bounds much tighter than landing delay allows.** Start with option C (flag only, §5.1) to measure real skew. Gossip blocks at production first (§5.2), or the measurements mostly repeat rule 2.

## 8. Open questions

- What is the real distribution of `slot_start − timestamp` on devnet? That settles whether the one-hour lag can shrink. It is measurable from final blocks alone, without attestations.
- Under option A, how long may finality wait for a quorum before the block stands?
- Should seen-at attestations go in `sequencer_stake`, next to slashing, or a new system program?
- Does the zone SDK already know each adopted inscription's L1 slot internally? If so, exposing it is the whole cost of recommendation 2.

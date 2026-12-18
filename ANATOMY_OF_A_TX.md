# Anatomy of an LEZ transaction

From the wallet to an irreversible place on the L1 channel: each step, how consensus is reached, and what you trust along the way.

**Versions read:**

| Repo | Version |
|---|---|
| logos-execution-zone | `dev` @ `d11302f8d` |
| Bedrock, via `logos-zone-sdk` v0.2.1 | `logos-blockchain` tag `0.4.0` |

The local `logos-blockchain` checkout is `release/0.5` (0.5.0-rc.1). LEZ does not build against it yet; see [Bedrock 0.5](#bedrock-05-not-yet-used-by-lez) at the end.

## The idea in one paragraph

LEZ is a channel on the Logos L1 (Bedrock). The sequencer whose turn it is writes each LEZ block into the channel as a signed inscription. Bedrock orders the inscriptions and checks only who signed them and what they chain on. It never reads the payload. Every LEZ node then derives the zone state by replaying the channel in order with one pure function: it applies each block that validly extends the chain and skips any that doesn't. So ordering and finality come from the L1, validity comes from deterministic replay, and a sequencer that inscribes a bad block is slashed. No LEZ-level vote is taken on blocks.

## Steps

### 1. Build and sign (client)

**Public transaction**
- The wallet names the program, accounts, instruction, nonces and fee declaration, then signs.
- Signatures cover the zone (channel id plus genesis hash), so the transaction can't be replayed on another zone or after a re-genesis.
- Nothing is proven. The program runs later, on the sequencer and on every replaying node.

**Private transaction**
- The wallet runs the program locally inside the privacy-preserving circuit (RISC0) and produces a proof. The proof shows that:
  - each input note exists under a known commitment root;
  - its nullifier is derived correctly;
  - the new commitments and encrypted notes are correct;
  - the fee reserve is paid inside the proof (classify.rs).
- Private inputs never leave the client.
- The transaction may also carry a public part. That part runs at settlement, against live state ([Step 4](#4-build-the-block-turn-holder-only)).

### 2. Submit and admit (any sequencer's RPC)

The RPC caps the size of the request body before decoding it. The executor then caps the transaction size at what a block can carry. [`admit`](../logos-execution-zone/lez/sequencer/core/src/lib.rs#L1811) runs these checks in order against the head state:
1. **Private only, replay check** ([`check_unseen`](../logos-execution-zone/lee/state_machine/src/privacy_preserving_transaction/transaction.rs#L63)). Its commitments, nullifiers and recovery bindings must be new. This runs first, so a replay is refused however its proof or fee was altered.
2. **Fee screen.** An unfundable transaction costs no signature verification.
3. **Signatures and nonces**, against the head plus this node's pending signer keys.
4. **Pending slot.** One transaction per `(account, nonce)`, first seen wins (pending.rs).
5. **Private only, proof check** ([`has_valid_proof`](../logos-execution-zone/lee/state_machine/src/privacy_preserving_transaction/transaction.rs#L79)). Only a succinct receipt is accepted; composite and Groth16 receipts are refused before decoding.

Only a malformed transaction is refused for good. Every other refusal reflects this node's head and mempool at that moment.

An admitted transaction goes into the mempool and is gossiped over libp2p to the other committee sequencers. The gossip message id is derived from the whole payload, and a private transaction that is already seen is not relayed. Gossiped transactions get the same full validation as user submissions. Gossip only reduces latency; if it is down, a node behaves as if it only had L1.

> "Accepted" from the RPC only means "in this node's mempool".

### 3. Wait for a turn

- The Bedrock channel config lists the **accredited keys**. These mirror the `sequencer_stake` committee, read from *finalized* LEZ state only (committee_discovery.rs).
- The L1 ledger decides whose turn it is with a round-robin over those keys (`ChannelState::round_robin`):
  - the turn moves every `posting_timeframe` slots;
  - if the holder posts nothing for `posting_timeout` slots, the turn passes to the next key.
- zone-sdk reports the turn to each sequencer, and only the turn holder builds.

### 4. Build the block (turn holder only)

[`run_production_turn`](../logos-execution-zone/lez/sequencer/core/src/lib.rs#L728) calls [`build_block_from_mempool`](../logos-execution-zone/lez/sequencer/core/src/lib.rs#L1222), which builds on the head: its tip is the parent and its state is the validation base.

Each candidate is settled on a scratch clone of the state ([`settle_transaction`](../logos-execution-zone/lez/chain_state/src/apply.rs#L433)), the same function every replaying node uses. The clock account is only written by the trailing `Tick` (see below), so everything settled here, and any program that reads the clock, sees block N-1's time, not block N's own timestamp:
- **Public:** the program is re-executed in the executor, with no proof.
- **Private** ([`from_privacy_preserving_transaction_metered`](../logos-execution-zone/lee/state_machine/src/validated_state_diff/mod.rs#L348)), in order:
  1. Checks with no state: no duplicate nullifiers or commitments, signatures, and the validity window.
  2. Commitments fresh, nullifiers unspent, recovery bindings new.
  3. The proof.
  4. The public part runs.

Failures split into two kinds ([`settle_charged_transaction`](../logos-execution-zone/lez/chain_state/src/apply.rs#L696)):
- **Precondition failure** (unaffordable reserve, bad authorization): the transaction is dropped. A block including it would be invalid.
- **Action failure**, now including an action that breaks a system-account guard: the transaction is included and reverted, and the fee is kept. A private transaction falls back to its proven fee fallback; without one, the failure is a precondition failure.

Intake is bounded by a deadline, because failed candidates count toward no cap. Transactions that can never settle are skipped, including deposits and unstakes. Only a deposit injected by the sequencer may write bridge state; a user-submitted or gossiped deposit mint is dropped.

The sequencer then appends its own transactions:
- the forced fee/payout transaction (the fee guest recomputes the payout);
- bridge deposit mints;
- `system_upgrader` applies;
- `FinalizeUnstake`s;
- any approved `Slash`;
- a trailing clock `Tick`, always last.

**The clock lags by one block.** The block's `timestamp` is chosen by the producer when it builds the block. It reaches the clock account only through the final `Tick`, so within block N the clock reads N-1's value. Validity windows are different: they are checked against block N's own id and timestamp, so a window check is one block "newer" than a clock read. Replaying nodes apply the transactions in the same order, so they see the same values, and a block whose `Tick` isn't exactly the one expected for its id and timestamp is invalid. Where the tick sits changes only what programs see, not whether nodes agree. I haven't checked whether `apply_block` bounds the timestamp (monotonic, or near L1 time), and that bound limits how far a producer can skew the clock.

### 4b. Between build and inscription: nobody checks

No other party reviews the block before it goes out.
- Gossip carries only transactions and system approvals ([`Publish`](../logos-execution-zone/lez/sequencer/actors/gossip/src/protocol.rs)). Blocks are never gossiped, so peers can't veto one.
- The L1 doesn't check the payload either (see step 6).
- The only check is the producer's own: it settled every transaction on a scratch clone, and then folds its block into its own head ([`record_produced_block`](../logos-execution-zone/lez/sequencer/core/src/lib.rs#L1120)). That protects an honest producer from its own bugs. It does nothing against a dishonest one, which can inscribe whatever bytes it likes.

Checking therefore happens after the fact, by replay, and it has two stages:
1. **Once the inscription is on L1 (head).** Every node replays the new entry as part of the view. An invalid or undecodable block is skipped, so it changes no state. Its transactions never take effect, but the turn is wasted.
2. **Once the entry is final.** A finalized entry that was the next one past the final tip and fails to apply is reported as an offence ([`block_offence`](../logos-execution-zone/lez/sequencer/core/src/faults.rs)): `InvalidBlock` or `MisplacedBlock` if the fault is the producer's, and `NotABlock` for a payload that doesn't decode. The slasher collects approvals from committee peers, a `Slash` burns the stake, and a config op removes the key.

Slashing waits for finality on purpose: a head entry can still be orphaned by an L1 reorg, and the producer shouldn't be punished for a block that never became canonical. So the sequencer's honesty is enforced by consequences, not prevented in advance.

### 5. Inscribe on the L1 channel

- The Bedrock actor, through zone-sdk, sends a Mantle transaction carrying a `ChannelInscribe`:
  - **payload:** the block bytes;
  - **parent:** the channel's last message (the "pin");
  - **signature:** the sequencer's Ed25519 channel key;
  - **fee:** paid from its Bedrock wallet note.
- **Deposits** can be minted before L1 finality by *pinning* the block on them: a `ChannelTransfer` that spends the deposit notes, signed by a threshold of accredited keys. If the signatures don't arrive within half a block interval, the block is rebuilt without those mints, which then wait for finality.
- **Withdrawals** are disabled in this version: the bridge program refuses them, so value moves onto the zone but not back off it.

### 6. L1 inclusion

A Bedrock block includes the Mantle transaction. The ledger checks only these three things (`core/src/mantle/ops/channel/inscribe.rs` @ 0.4.0):
1. The Ed25519 signature is valid and the key is not weak.
2. `parent == channel.tip_message`, so the channel stays a single linear chain of messages.
3. The signer is `accredited_keys[round_robin(block_slot)]`, the current turn holder.

It never looks at the payload. An invalid block is still a valid inscription.

L1 consensus is Cryptarchia: a stake-weighted leader lottery with Ouroboros Praos/Genesis-style fork choice (`consensus/cryptarchia-engine`).

### 7. Head (soft confirmation)

- Every sequencer and indexer follows the channel. [`ChainState`](../logos-execution-zone/lez/chain_state/src/chain.rs#L125) has two tiers:
  - `final`, which is irreversible;
  - the head, which is `final` folded over the unfinalized message lineage (the "view").
- The fold applies each block that validly extends the tip and skips the rest: invalid, empty (a missed turn) or undecodable. Every node holding the same view derives the same head.
- **Deposit mints in the head** must be backed either by a deposit this node saw on L1 before the block, or by the entry's own pin. A mint the node hasn't seen on L1 is refused, and deposits a reorg drops are forgotten.
- **L1 reorg:** the channel update arrives as a `Conflict`. The view is replayed from the fork point, and user transactions from orphaned blocks return to the mempool. They can reappear in a later block, or not.

### 8. Finality

- The L1 block holding the inscription becomes immutable once the tip is no more than `security_param` (k) blocks past it. k is 3 on the local stack, 30 by node default and 120 in the testnet template; it is read per era.
- The entry and the ancestors it pulls in move into the `final` tier. Finality is a single watermark (the highest finalized block id), not a per-block flag.
- The final tier mints only deposits that are *final* on L1 and positioned before the entry (`apply_finalized_at`).
- If a final entry that was the next one past the final tip fails to apply, it is skipped and its signer is reported for slashing (faults.rs).
- Committee changes and full stake releases follow finalized state only. The channel parameter `finality_depth` (35 local, 180 devnet/testnet) is a separate setting: it gates full stake release after a key leaves the config, and does **not** define block finality.

### 9. Reading results

- **Sequencer RPC:** queries take `finality: Option<Finality>`, either `Head` (the default) or `Final`.
- **Indexer:** runs the same `apply_block` on the same channel. It serves `getLastFinalizedBlockId` and `subscribeToFinalizedBlocks`.
- **Wallets:** scan for their encrypted private notes.
- **The explorer** now reads from a read-only sequencer instead of the indexer.

A client should treat anything of value as done only once its block id is at or below the finalized watermark.

## How consensus is achieved

| Concern | Mechanism |
|---|---|
| Ordering and data availability | The L1 alone: Cryptarchia plus the channel rules (turn holder only, strict parent chaining). The payload sits on L1, so anyone can replay it. |
| Who may write | The accredited keys in the channel config, rotated by slot. Liveness comes from `posting_timeout` handing the turn on. |
| Validity | Deterministic replay by every node of the same order with the same pure `apply_block`. A bad block is skipped, not adopted, so it can't fork honest nodes. |
| Accountability | Slashing: committee peers collect approvals for an offence, a `Slash` burns the stake, and a channel config op removes the key. |
| Committee membership | `sequencer_stake` on LEZ (finalized state), mirrored into the channel config by a `ChannelConfigOp`. That op needs ⅔ of the accredited keys, capped at n−1 so an offender can be removed without its own signature. Two keys stay single-signer. |
| Gossip | A latency optimization only, never a source of truth. |

## Trust assumptions at each stage

| Stage | What you trust | What you don't need to trust |
|---|---|---|
| Submission | The sequencer you contact not to censor you (mitigated by rotating turns, gossip, and sending to several sequencers). It sees your IP and timing. | It can't forge or alter a transaction, because signatures and proofs prevent that. |
| Private transaction | Soundness of RISC0 and the privacy circuit. **`RISC0_DEV_MODE=1` accepts fake receipts, so local tests give no soundness.** | The sequencer learns only nullifiers, commitments, recovery bindings and the public part. |
| RPC "accepted" | Nothing; it's a mempool entry. | |
| Head, before L1 finality | That L1 won't reorg past it. It's a soft confirmation, and a pinned deposit's mint rests on the committee threshold until final. | The producer: invalid blocks are skipped. |
| L1 inclusion and finality | An honest stake majority in Cryptarchia, for ordering, availability and immutability past depth k. This is probabilistic, not absolute. | |
| Block validity | Your own replay, or the node or indexer you query. Bedrock doesn't execute payloads and there are no validity proofs for blocks, so anyone reading only L1 must replay. | The sequencer committee. |
| Committee changes, slashing, system upgrades | An honest ⅔ of the committee. | |

LEZ is not a ZK validity rollup. Private transactions carry proofs, but correctness of the state rests on every full node replaying the channel deterministically, with slashing as the penalty.

## Bedrock 0.5 (not yet used by LEZ)

The `release/0.5` channel ops differ from 0.4.0:
- `channel_transfer.rs` is gone. Inscriptions instead carry ordered **steps**: ZkTransfer moves of channel notes, each with its own proof, verified against the channel's note set.
- Notes are private UTXOs (RFC-553) with nullifier trees.
- The parent, signer and round-robin checks are kept.

LEZ's deposit pinning and withdrawals will need porting when zone-sdk moves to 0.5, so steps 5 and 6 will change then.

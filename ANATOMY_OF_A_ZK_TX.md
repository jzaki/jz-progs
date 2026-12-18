# Anatomy of an LEZ transaction as a ZK rollup

> **Disclaimer: the cryptography here will change.** Post-quantum and AI-related updates are coming to the cryptographic functions this design uses, so treat the named primitives as current choices, not fixed ones. For example:
> - **Groth16 over BN254**, for the STF proofs. Its security rests on pairing and discrete-log assumptions, which a large quantum computer breaks.
> - **Ed25519**, for the sequencer signatures on inscriptions. Its security rests on the same kind of discrete-log assumption.
>
> The structure (inscribe, then prove one step at a time) doesn't depend on these choices, but proof sizes, gas costs and the fixed size of the verification key may.

A companion to [ANATOMY_OF_A_TX.md](ANATOMY_OF_A_TX.md). That document follows a transaction through LEZ as it runs today, on a plain Bedrock channel. This one follows the same transaction through LEZ as it could run on a **ZK channel**, the channel kind specified in [Mantle ZK Channels](https://github.com/logos-co/logos-lips/blob/master/docs/blockchain/raw/bedrock-mantle-zk-channels.md) (LIP 252).

**Sources:**

| Source | Version |
|---|---|
| Mantle ZK Channels (LIP 252) | 1.0.0, status *raw*, 2026-11-25 |
| `logos-blockchain` | `release/0.5` @ `91ba15d6f`: no ZK channel code yet |

Everything here is a design sketch. The spec defines what Bedrock checks. How LEZ would fill in the rest (what its STF proves, how it pays provers, how its committee works) is my reading, not an existing plan. Those parts are marked *(LEZ choice)*.

## The idea in one paragraph

On a ZK channel, the L1 checks validity as well as ordering. Sequencers still take turns to inscribe blocks, and the L1 still doesn't read them. But each inscription then waits for a **step**: anyone can post a `ZK_CHANNEL_PROVE` carrying a Groth16 proof that the channel's state transition function (STF) takes the old state root to a new one for exactly that inscription. The ledger verifies the proof, stores the new state root, and moves the channel's funds as the proof says. It proves inscriptions one at a time, oldest first, so the proven state is always a prefix of the channel. Validity no longer rests on every node replaying, and an invalid block can't change state. Slashing is still needed, to stop a sequencer wasting its turns, but the STF can slash in the same step that proves the block invalid.

## What changes, at a glance

| | LEZ today (plain channel) | LEZ on a ZK channel |
|---|---|---|
| Who checks a block | Every node, by replay | The L1, by verifying one STF proof per inscription |
| Invalid block | Skipped on replay, producer slashed once final | Proven as a no-op step (recommended by the LIP); the STF can slash the producer in that step *(LEZ choice)* |
| State on L1 | Payload only | Payload, plus a verified `state_root` per proven step |
| Deposits | `ChannelTransfer` pinning, threshold of accredited keys | `ZK_CHANNEL_DEPOSIT` queues it; a step mints it |
| Withdrawals | Disabled | Payouts of a step create notes in the L1 ledger |
| Committee changes | `ChannelConfigOp`, ⅔ of accredited keys | `next_config` in a step, decided by the STF proof |
| New role | none | Prover: anyone, paid inside the zone *(LEZ choice)* |

## Steps

### 1–4. Build, sign, submit, wait for a turn, build the block

Unchanged. The wallet signs or proves the transaction, a sequencer admits it into its mempool, gossip spreads it, and the turn holder builds a block from the head ([steps 1–4](ANATOMY_OF_A_TX.md#steps) of the companion). The round-robin is the same one plain channels use: `posting_timeframe` moves the turn and `posting_timeout` skips a silent holder.

One thing should change *(LEZ choice)*: the block timestamp. Today the producer picks it and I haven't found what bounds it. A ZK channel's STF proof takes the slot of the inscription's L1 block as a public input, so the STF can derive block time from that slot instead of trusting the producer.

### 4b. Between build and inscription

Still nobody checks the block before it goes out. The difference is what happens after: an invalid block can't be proven valid, so the sequencer can't change state. It can still waste its turn, and without a penalty that becomes an attack:
- **It holds the turn.** `posting_timeout` only skips a holder that posts *nothing*; an invalid block counts as posting. Only `posting_timeframe` moves the turn on, so LEZ must keep it non-zero.
- **It costs provers.** Every invalid inscription needs a proven no-op step before any later block can be proven. A block that fails on its last transaction costs as much to prove as a valid one, and the prover pays the Mantle fee.

So slashing is still needed, for liveness rather than safety. See [Accountability](#how-consensus-is-achieved).

### 5. Inscribe: `ZK_CHANNEL_INSCRIBE`

The sequencer posts the block bytes as `inscription`, with `parent` and `signer`, signed over the Mantle transaction hash. The ledger checks the same four things as for a plain channel:
1. size at most `MAX_OPERATION_DATA_SIZE`;
2. the signer is `accredited_keys[round_robin(block_slot)]`;
3. `parent == tip_hash`;
4. the Ed25519 signature.

It then sets the tip to the inscription's `op_id`, and appends `(op_id, block_slot)` to the channel's `unproven` queue. Nothing about the payload is checked yet.

**Deposits** are a separate operation, `ZK_CHANNEL_DEPOSIT`, sent by the user, not the sequencer. It spends L1 notes (proved with a ZkTransfer) and records a `PendingDeposit { value, intent }` in the channel's `deposits` map. `intent` commits to what the depositor expects, such as the LEZ account to credit. It also carries an `inscription` of its own, so a user can publish data on L1 without a sequencer. The ledger never refunds a deposit: it waits until a step mints it, and the STF decides when that is.

### 6. L1 inclusion

As today: a Cryptarchia block includes the Mantle transaction, and L1 finality comes after `k` blocks.

### 7. Prove: `ZK_CHANNEL_PROVE` (new)

Anyone can post the step for the **oldest** unproven inscription. A step carries:
- `inscription_id`: the `op_id` being proven, which must be the head of `unproven`;
- `state_root`: the new state root;
- `deposits`: the pending deposits it mints;
- `transfers`: moves of the channel's notes (inputs, outputs and `payouts` to the L1 ledger);
- `stf_slot`: a slot the STF may read, at most the slot of the step's own block;
- `next_config`: optionally, new accredited keys, rotation parameters and verification key.

Its proof has one ZkTransfer per transfer and one Groth16 **STF proof** with exactly eight public inputs:

| # | Public input |
|---|---|
| 1, 2 | state root before, state root after |
| 3, 4 | config root before, config root after |
| 5 | `op_id` of the inscription |
| 6 | slot of the inscription's block |
| 7 | `stf_slot` |
| 8 | hash of the Mantle transaction carrying the step |

Input 8 binds the proof to the transaction, so the ledger applies exactly the deposits, transfers, payouts and config the proof covers. The LIP recommends the circuit recompute input 5 from the inscription bytes, so the proof covers exactly what the sequencer inscribed.

The ledger then:
1. merges the minted deposits into one **deposit note** held by `PK0` (the key everyone knows), so any later prover can spend it;
2. checks each transfer as a ZkTransfer with `excess_value = 0`, against the channel's own note set. Value is conserved and nothing is spent twice, whatever the STF says;
3. verifies the STF proof under the channel's current key;
4. pops the inscription, stores the new state root, adds payouts to the L1 ledger, and applies `next_config` if there is one, restarting the round-robin.

For LEZ *(LEZ choice)*, the natural STF is the existing `apply_block`, run in RISC0 and wrapped in Groth16:
- **Valid block:** the new state root is the result of applying it.
- **Invalid or undecodable block:** the LIP recommends the STF allow a no-op step (same state root, no mints, no transfers), so the inscription doesn't block the ones after it. That is today's "skip" rule, now proven.
- **Public transactions:** program execution has to be proven inside the STF, not just re-run.
- **Private transactions:** their receipts are already succinct RISC0 proofs, so the STF would verify them by recursion.
- **Deposits:** the STF credits each minted deposit to the account its `intent` names. The ledger only merges the value.
- **Withdrawals:** the STF burns the zone balance and emits a payout note to the user's L1 key.
- **Prover pay:** the step pays no fee, and the prover pays the Mantle transaction's fees. The LIP recommends paying provers inside the zone.

I haven't checked how a RISC0 Groth16 receipt maps onto the fixed eight public inputs. RISC0's own wrapper circuit has a different set, so LEZ would likely need its own wrapper circuit, with its own setup.

### 8. Head, proven, final

There are now three positions an LEZ block can be in, plus L1 finality for each:

| Position | What it means | Who can check it |
|---|---|---|
| **Inscribed (head)** | Ordered on L1 and waiting in `unproven`. Its outcome is already fixed, since the STF is deterministic. | Anyone who replays |
| **Proven** | A step for it is on L1 and the ledger holds its state root. | Anyone reading L1, with no replay |
| **Final** | The L1 block holding the step is `k` deep. | Anyone reading L1 |

Replay still gives the soonest answer, as today. The proof doesn't change the result. It changes who can trust it without replaying: a light client, a bridge, or the L1 itself.

Two caveats:
- **`stf_slot` is the prover's choice.** If the STF reads it, two provers can produce different steps for the same inscription. The LIP's recommendation is to depend only on the inscription, the prior state, the inscription's block slot and `stf_slot`, and to use `stf_slot` only for rules that apply once a slot has passed, such as timeouts. LEZ's replay must use the same `stf_slot` as the proven step, or the head can differ from the proven state.
- **Proofs are posted strictly in order.** One slow or missing proof holds back every later step. Provers can work ahead off-chain, because replay gives every intermediate root, and several steps can share one transaction.

### 9. Reading results

Same RPCs as today. What's new is that the L1 holds a verified `state_root`. If LEZ defines that root so it supports inclusion proofs *(LEZ choice)*, a client can check an answer from any node against L1, instead of trusting that node's replay. The thing to wait for becomes a proven step in an L1-final block, rather than the finalized block id alone.

## How consensus is achieved

| Concern | Mechanism |
|---|---|
| Ordering and data availability | Unchanged: Cryptarchia plus the channel rules. Inscriptions carry the full block bytes. |
| Who may write | Accredited keys, rotated by slot. The STF now sets them through `next_config`. |
| Validity | One Groth16 STF proof per inscription, verified by the L1 ledger. |
| Value conservation | Enforced by the ledger, independent of the STF: every transfer of a step balances exactly. |
| Accountability | Needed for liveness, not safety. The STF burns the producer's stake and drops its key (via `next_config`) in the no-op step for an invalid block *(LEZ choice)*. The proof shows the fault, and the ledger has already checked the signer, so no approvals are needed. No wait for finality either: if the inscription is reorged away, so is the step that slashed for it. |
| Committee membership | `sequencer_stake` in proven state, written into the channel config by a step. No ⅔ signature round. |
| Upgrades | A new verification key goes in `next_config`, under whatever rule the current STF enforces. |

## Trust assumptions

| Stage | What you trust | What you no longer need to trust |
|---|---|---|
| Submission, turn | As today: the sequencer you reach, and rotation to get past one that censors. | |
| Sequencers | To inscribe at all. With `posting_timeframe` set, a sequencer can only **delay** a transaction until an honest one takes the turn. With no inscriptions, nothing can be proven and the channel's funds are frozen. The ledger has no forced exit. | To build valid blocks: an invalid one is a no-op for its transactions. It still costs a turn and a proof, which slashing deters. |
| Block validity | The STF circuit, the rule by which it changes its own key, and the Groth16 setup of each key. A faulty circuit or a forgeable key can **pay the channel's funds to anyone**. | Your own replay or the node you query. The committee. |
| Value | Nothing beyond the L1: steps can misallocate the channel's funds but can't create value. So channel notes can safely count towards Proof of Stake. | |
| Deposits | That a sequencer eventually mints yours. There is no refund. | The committee threshold that pins deposits today. |
| Withdrawals | That a step pays you out, which needs an inscription and a proof. | |
| Provers | That someone posts proofs. Anyone can, so nobody can withhold one for good. | Provers for correctness: the proof covers it. |
| L1 | An honest stake majority in Cryptarchia, as today. | |

The main shift: today you trust ⅔ of the committee for committee changes, slashing and upgrades, and you trust replay for validity. On a ZK channel you trust a circuit and its setup for all of those, and the committee is left with liveness only.

## Open questions for LEZ

- **Proving cost.** Proving every block, public program execution included, in RISC0 and wrapping each in Groth16. Today public transactions are never proven.
- **Proving invalid blocks.** A no-op step has to prove *why* a block fails, which can cost as much as proving a valid one. Should the STF, or the prover reward, make an invalid block's producer pay for it?
- **Wrapper circuit.** A Groth16 circuit with the eight LIP inputs around a RISC0 receipt, and its own setup.
- **Forced inclusion.** A deposit's own `inscription` reaches L1 without a sequencer, but only takes effect when a step mints it. Could the STF force a step to mint deposits older than some slot? The ledger doesn't track pending deposits in the state root, so the STF would need to.
- **Migration.** `ZK_CHANNEL_CREATE` takes a `parent`, so a ZK channel can continue an existing lineage. LEZ's plain channel could hand over to a ZK channel with the current state root as its initial state.

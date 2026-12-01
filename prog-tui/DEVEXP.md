# Developing and testing a LEZ program: the tasks and the tools

What it takes to go from an idea to a program tested on chain, step by step, and which tool covers each step. It targets LEZ v0.4 (the actor model). Status checked 2026-12-01.

## Versions

LEZ v0.4 is released: `v0.4.0` (2026-11-27), then `v0.4.1` (2026-11-30), on `main`. prog-tui and the tools around it run on `v0.4.1`:

| Tool | Version | LEZ it builds against |
|---|---|---|
| LEZ (`wallet`, sequencer, `just`) | `v0.4.1` | itself |
| spel | `v0.8.0`, on a local branch `lez-v0.4.1` | `v0.4.1`. Upstream v0.8.0 pins `v0.4.0-rc6`, whose signatures a v0.4.1 chain refuses (they aren't bound to the zone); the branch moves the pins and puts the zone in `send --export` files |
| lez-programs | `refactor/lez-v0.4.x` (`472ea41`) | `v0.4.0-rc6`. Its guests run on v0.4.1: the guest API is the same |
| prog-tui, its jz guests, lez-devtools, multisig, payroll | this repo | `v0.4.1` |
| lez-call + lez-dryrun | this repo / [lez-prog-call](https://github.com/jzaki/lez-prog-call) | `v0.4.1`: initial keys (`ik:`), per-actor signing |
| logos-scaffold (`lgs`) | `v0.5.0` | `v0.2.4`, with spel `v0.7.0` |

**What changed between rc3 and v0.4.1 matters for programs**, so a tool built for rc3 refuses or misplans against a v0.4.1 chain:
- authority is scoped to actors and passed only by explicit grants (#1144);
- signatures are bound to the zone;
- a public account's key rotates with every nonce;
- blocks carry a receipt per transaction (applied or reverted, and the fee charged);
- cross-zone messaging is gone;
- from rc6, LEZ links risc0-zkvm 3.1, so proving and the sequencer need the r0vm 3.1 server (`rzup install`).

## The loop

```mermaid
flowchart LR
  subgraph Code
    W[Write<br>core + guest] --> B[Build guest<br>.bin]
    W --> I[Interface<br>IDL]
    W --> U[Unit tests]
    B --> E[Engine tests<br>in-process]
  end
  subgraph Chain["Local chain or devnet"]
    C[Run chain<br>reset] --> F[Wallet + accounts<br>fund]
    F --> D[Deploy<br>upgrade]
    D --> K[Call<br>public / private]
    K --> V[Inspect<br>verify]
  end
  B --> D
  I --> K
  I --> V
  V -. fix .-> W
  E -. fix .-> W
```

Two halves:
- **Code:** writing the guest and testing it without a chain. Cargo and the RISC Zero toolchain do most of it.
- **Chain:** running a sequencer, deploying, calling and checking state. This half has the most tools, and the most overlap between them.

## The tasks

| # | Task | What it involves | Tools |
|---|---|---|---|
| 1 | **Set up** | Rust, the RISC Zero toolchain (`rzup`, r0vm 3.1 from rc6 on), `just`; a LEZ checkout at the tag your tools pin; build the sequencer and wallet | LEZ (`nix develop`, `just`), prog-tui `b` |
| 2 | **Learn the model** | Actors, sync/async messages, authorization and grants, PDAs, private accounts, fees | The actor-program book (LEZ `docs/actor-program-development-book/`), [INTRO.md](../INTRO.md), [GUIDE_v0.2_v0.4.md](../GUIDE_v0.2_v0.4.md) for ports, spel's tutorial (`docs/tutorial.md`), examples (below). All of these describe rc3 or rc6, not v0.4.1 |
| 3 | **Write the program** | A core crate (the `Message` enum, the state types), the handler, a guest with `actor_entrypoint!`, a methods crate | `lee_core`; `spel init` (a counter: core, handler and guest crates, `spel.toml`, Makefile); `spel-attrs` markers (`#[message]`, `#[state]`, `#[event]`); lez-programs' layout; prog-tui's single-file `jz/` package ([templates/jz](templates/jz)), [example_progs](../example_progs) |
| 4 | **Build the guest** | Compile for `riscv32im`, package as a deployable `.bin`, get its ImageID | lez-programs `make build-programs` and `spel init`'s `make build` (both Docker); a methods crate's `cargo build` (no Docker); prog-tui `b`, `u`; `spel program-id` |
| 5 | **Describe the interface** | An IDL: messages, state layouts, events, PDA seeds | `spel generate-idl` (flags, `spel.toml`, or the crate's markers) / lez-programs `make idl`; `lez-call idl` (from the guest's source, no annotations) |
| 6 | **Unit test** | The handler logic as plain Rust, no zkVM | `cargo test`, with `RISC0_DEV_MODE=1`; `spel init`'s handler crate comes with tests (`make test`) |
| 7 | **Engine test** | Run the real guests through LEZ's engine in-process, against an in-memory state, with no sequencer | `lee` + `lee_core`'s `test_utils` feature, as lez-programs' `programs/integration_tests` do (`make integration-test`); `lez-dryrun` runs one call this way against a live chain's state |
| 8 | **Run a chain** | Start, stop and reset a standalone sequencer (`RISC0_DEV_MODE=1`, 1s blocks); or point at a devnet | LEZ `just run-sequencer-standalone`, `just clean`; LEZ's docker devnet, and its sequencer image run by logosctl; `wallet change-network`, `wallet check-health`; prog-tui `s`, `R`, network selector |
| 9 | **Accounts and funds** | Initialise a wallet, import the funded test accounts, create accounts, move native funds. Private: fund a private payer from genesis. From L1: bridge a deposit | `wallet` (`account new`, `auth-transfer send`, `pending receive`); `spel transfer` (public or private, or to a public PDA); `lez-devtools import-genesis-private`; prog-tui `i`, `n`, `t`, L1 view `b`; `logosctl` |
| 10 | **Deploy and upgrade** | Header and segment accounts, then the upload; note the program id (its header account), and every id derived from it. Later: new code at the same address, or lock it | `wallet program-loader deploy`; `spel deploy` (records the address in `spel.toml`), `spel upgrade`, `spel finalize`, `spel program-info --verify`; prog-tui `d`, `u` |
| 11 | **Call, public** | Encode the message; pick the root actor, the declared actors, the signers, the evidence; simulate; send. Some calls need signatures from several wallets | `spel send` (IDL-driven; signers by hand, per account or per actor with `--signer ACCOUNT@PROGRAM`), and `send --co-signer --export`, `sign`, `submit` for several wallets; `wallet program call`; `lez-call` + `lez-dryrun` (plan inferred by a dry run); prog-tui `c` |
| 12 | **Call, private** | Prove locally, seal or recover destinations, pay fees from a private account or a public signer, share group secrets, register private PDAs | `spel send` (`--seal`, `--recover`, `--binary`), `spel pda --owner \| --group --register`, `spel blind`; `wallet group …`, `wallet pending receive`; `lez-devtools sealing-key` |
| 13 | **Inspect and verify** | Read and decode actor state; check what a call changed, whether it applied, what it cost; find why it reverted; check what a private call leaked | `spel inspect` (private state too), `spel tx` (applied or reverted, fee, decoded call); `wallet account get`; `lez-call decode`; prog-tui Account pane; the sequencer log; `lez-devtools audit`, `block` |
| 14 | **Scenario tests** | Multi-step, multi-party flows, scripted and repeatable | Shell over spel (`multisig.sh`, `payroll.sh`); `env.sh` for ids; spel's exit codes (`0` changed, `2` refused, reverted or no-op) and `--format json`; prog-tui `W` |
| 15 | **L1** | Run the Logos blockchain node, mine, claim, move funds between L1 keys | `logosctl`; prog-tui L1 view (`s`, `m`, `a`, `p`, `t`) |

## Who covers what

How far each tool goes per task. ● covers it; ◐ covers part of it, or with caveats; blank: not at all. Each is as of the version in the table above.

| Task | LEZ `wallet` / `just` | spel | lez-call + lez-dryrun | lez-devtools | prog-tui | lez-programs repo |
|---|:-:|:-:|:-:|:-:|:-:|:-:|
| 1 Set up | ● | | | | ◐ builds | |
| 3 Write | | ● `init` | | | ◐ template | ● layout |
| 4 Build | | ◐ `init`, id | | | ● | ● |
| 5 Interface | | ● | ● | | ◐ runs both | ● `make idl` |
| 6 Unit test | | ◐ `init` | | | | ● |
| 7 Engine test | | | ◐ one call | | | ● |
| 8 Run a chain | ● | | | | ● | |
| 9 Accounts, funds | ● | ● `transfer` | | ◐ private genesis | ● | |
| 10 Deploy, upgrade | ● | ● | | | ◐ deploy | |
| 11 Call, public | ◐¹ | ● | ●² | | ● | |
| 12 Call, private | ◐ native only | ● | | ◐ helpers | | |
| 13 Inspect | ◐ raw | ● | ● decode | ◐ audit | ● | |
| 14 Scenarios | | ● scriptable | ● `--json` | | ◐ walkthrough | ● tests |
| 15 L1 | | | | | ● | |

1. `wallet program call` (since v0.4.0) sends exactly the transaction you give it: you encode the message and declare the actors and signers yourself. Public only.
2. Public only. It infers actors, signers and evidence by a dry run. Since v0.4.0 a signature authorizes only the actors it marks, so the plan marks `:sign` on the actor that needs it, not its whole account.

**Not on v0.4:**
- **logos-scaffold** (`lgs`) `v0.5.0` pins LEZ `v0.2.4` and spel `v0.7.0`; its open PR #273 moves it to v0.3.1. On those lines it covers tasks 1, 4, 8, 9 and 10 in one CLI, and adds a dashboard (`lgs tui`) and throwaway sequencers for integration tests (`lgs test-node`) ([SCAFFOLD.md](../SCAFFOLD.md), written before both).
- **spel-client-gen**, which generates clients from v1 IDLs. It's parked.

## How the tools fit together

- **LEZ** is the base: the sequencer, the wallet, the program loader, the engine. Every other tool drives these, or links them.
- **spel** is the client toolchain for actor programs: it starts a project, generates the IDL, deploys and upgrades, sends public and private calls (from several wallets if need be), and looks up state and transactions. You name the signers. Since v0.8.0 it has no guest framework: you write the guest against `lee_core`.
- **lez-call** and **lez-dryrun** cover what spel can't describe, such as a message that isn't an `enum Message` or a deployment with no IDL. They infer the plan (actors, signers, evidence) by running the call through the engine ([LEZCALL.md](../LEZCALL.md)).
- **lez-devtools** holds the local-chain helpers that aren't program calls ([README](../lez-devtools/README.md)).
- **prog-tui** puts the local loop in one screen. It builds, runs the chain, deploys, calls through spel or lez-call, shows state, and writes `env.sh` so every command also works by hand ([README.md](README.md)).
- **lez-programs** is the reference for a production program: its layout, unit and engine tests, IDLs and CI.

## Gaps

Tasks no tool covers well yet:
- **One LEZ version upstream.** Upstream spel v0.8.0 and lez-programs pin `v0.4.0-rc6`; LEZ is at `v0.4.1`. Signatures are bound to the zone since v0.4.1, so upstream spel can't sign for a v0.4.1 chain: here it runs from a local branch.
- **A LEZ v0.4 testnet.** The L1 side of testnet v0.4 is out: blockchain module `0.4.0`, bootstrap peers on `65.109.51.37` (logos-docs' CLI node guide, logos-node), new rules from 7 December 2026 15:10 UTC. The LEZ side isn't: logos-docs' Testnet endpoints page lists the v0.4 LEZ RPC, explorer and channel as TBD, and `https://testnet.lez.logos.co` (the wallet's `testnet` alias) is still the v0.3 testnet. The docker devnet and prog-tui's `networks.json` stand in.
- **Docs for v0.4.0's changes.** The actor book, INTRO.md and spel's tutorial predate explicit grants, zone-bound signatures and key rotation.
- **Engine tests for your own guests.** lez-programs' harness lives inside its workspace, and `spel init` gives unit tests only. A single-file guest gets no in-process tests, only `lez-dryrun` against a running chain.
- **Signers.** spel doesn't infer them. lez-dryrun does, for public calls only.
- **Private calls from prog-tui**, and **events** in spel's send output.
- **Revert reasons.** A block's receipt now says whether each transaction applied, and `spel tx` shows it, but not why. The reason is only in the sequencer's log, which you can't read on a remote network.
- **Client generation**, still parked in spel.

---

> This is an independent community project intended to demonstrate some of the capabilities and potential uses of the Logos technology stack. It has been developed independently by its contributor(s) and is not built for, on behalf of, or as part of the work of Logos or the Institute of Free Technology. It has not been reviewed, audited, approved, or endorsed by Logos or the Institute of Free Technology. The project, including its code, documentation, views, and functionality, is the sole responsibility of its contributor(s) and should not be attributed to Logos or the Institute of Free Technology.

//! The programs that are part of LEZ itself, and their addresses.
//!
//! Three sit at fixed addresses (`lee/state_machine/core/src`): the native token (`[0; 32]`) and
//! the program loader (`[0xFE; 32]`), both run by the engine rather than interpreted from a guest,
//! and the `system_upgrader` guest (`[0xFD; 32]`). The other system programs are guests in
//! `lez/programs/`, each at the `system_upgrader`'s PDA for its name
//! (`AccountId::from_system_program_name`), which upgrades them in place.

use sha2::{Digest as _, Sha256};

/// `SYSTEM_PROGRAM_SEED_PREFIX` in `PdaSeed::for_system_program`
/// (`lee/state_machine/core/src/program/mod.rs`).
const SYSTEM_SEED_PREFIX: &[u8; 32] = b"/LEE/SystemUpgrader/v1/Name\x00\x00\x00\x00\x00";

/// `SYSTEM_UPGRADER_ACCOUNT_ID`: the `system_upgrader` program, and the owner of every other
/// system program's address.
const SYSTEM_UPGRADER: [u8; 32] = [0xFD; 32];

/// The `*_NAME` constants (`SystemProgramName`) in `lez/programs/*/core/src/lib.rs`.
const GUEST_NAMES: [&str; 4] = ["clock", "fee", "bridge", "sequencer_stake"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Builtin {
    pub name: &'static str,
    pub id: String,
    /// Run by the engine itself, so always available. The others are guests that a chain has to
    /// deploy at genesis, and the dev chain deploys only some.
    pub engine: bool,
    /// Where the address comes from.
    pub origin: &'static str,
}

pub fn native_token_id() -> String {
    bs58::encode([0_u8; 32]).into_string()
}

pub fn program_loader_id() -> String {
    bs58::encode([0xFE_u8; 32]).into_string()
}

/// `AccountId::from_system_program_name`: the `system_upgrader`'s public PDA whose seed is
/// `SHA-256(SYSTEM_SEED_PREFIX ‖ name)`, the name zero-padded to 32 bytes (`SystemProgramName`).
fn named_id(name: &str) -> String {
    let mut padded = [0_u8; 32];
    padded[..name.len()].copy_from_slice(name.as_bytes());
    let seed: [u8; 32] = Sha256::new()
        .chain_update(SYSTEM_SEED_PREFIX)
        .chain_update(padded)
        .finalize()
        .into();
    public_pda(&SYSTEM_UPGRADER, &seed)
}

/// `CLOCK_PROGRAM_ACCOUNT_ID` in `lez/programs/clock/core/src/lib.rs`: the account that holds the
/// clock's block id and timestamp.
const CLOCK_ACCOUNT: &[u8; 32] = b"/LEZ/ClockProgramAccount/0000000";

/// The clock's actor, `account@program` (`clock_core::clock_actor()`): what a program that reads
/// the clock sends `ReadTimestamp` to, so a call to it declares this actor.
pub fn clock_actor() -> String {
    format!("{}@{}", bs58::encode(CLOCK_ACCOUNT).into_string(), named_id("clock"))
}

/// `PROGRAM_DERIVED_ACCOUNT_ID_PREFIX` in `lee/state_machine/core/src/program/mod.rs`.
const PDA_PREFIX: &[u8; 32] = b"/LEE/v0.2/AccountId/PDA/\x00\x00\x00\x00\x00\x00\x00\x00";

/// `AccountId::for_public_pda(program, seed)`: `SHA-256(PREFIX ‖ program ‖ seed)`, as base58.
pub fn public_pda(program: &[u8; 32], seed: &[u8; 32]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(PDA_PREFIX);
    hasher.update(program);
    hasher.update(seed);
    bs58::encode(hasher.finalize()).into_string()
}

/// Every built-in program, fixed ones first.
pub fn builtins() -> Vec<Builtin> {
    let mut all = vec![
        Builtin {
            name: "native token",
            id: native_token_id(),
            engine: true,
            origin: "fixed address: 32 zero bytes (NATIVE_TOKEN_PROGRAM_ID). Holds every balance; run by the engine, not a guest",
        },
        Builtin {
            name: "program_loader",
            id: program_loader_id(),
            engine: true,
            origin: "fixed address: 32 bytes of 0xFE (PROGRAM_LOADER_ACCOUNT_ID). Stores deployed programs as header and segment accounts; run by the engine, not a guest",
        },
        Builtin {
            name: "system_upgrader",
            id: bs58::encode(SYSTEM_UPGRADER).into_string(),
            engine: false,
            origin: "fixed address: 32 bytes of 0xFD (SYSTEM_UPGRADER_ACCOUNT_ID). A guest in lez/programs/ that upgrades the other system programs in place, on the sequencer committee's approval",
        },
    ];
    all.extend(GUEST_NAMES.iter().map(|name| Builtin {
        name,
        id: named_id(name),
        engine: false,
        origin: "a guest in lez/programs/, at system_upgrader's PDA for its name (AccountId::from_system_program_name)",
    }));
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_addresses() {
        assert_eq!(native_token_id(), "1".repeat(32));
        assert_eq!(
            program_loader_id(),
            "JAQ5MVHbCkSYRzXunsrNuM2m1LS859PGveHfoYPAmcvZ"
        );
    }

    #[test]
    fn named_addresses_match_the_system_upgraders_pdas() {
        // `from_system_program_name` at LEZ v0.4.1, computed independently. The live chain's
        // `getProgramIds` lists the same.
        let expected = [
            ("clock", "7timEoFDdtDAjQdKWNB5GFAHBAtZy6j1hfu6UKvjoki2"),
            ("fee", "A4mG7xw3u7HTf93mshirDTaxTNRe1XoxsNULwTdHEagv"),
            ("bridge", "FWNkCaAi28cvmPWSyGKyrXrpzBcKDnws79b2oihTkTbB"),
            (
                "sequencer_stake",
                "Eh9qoActBRwoXhy6A2taVbanTVTCRnggNP9yfJSBkE9x",
            ),
        ];
        for (name, id) in expected {
            assert_eq!(named_id(name), id, "{name}");
        }
        assert_eq!(
            builtins().iter().find(|b| b.name == "system_upgrader").map(|b| b.id.as_str()),
            Some("J6UnDBpacT9KHuHQMaXTcUFzmBDvQ5hTNEd1kALa2Hbr")
        );
    }

    /// Both as lee_core and clock_core compute them at v0.4.1.
    #[test]
    fn derived_addresses_match_lee_core() {
        assert_eq!(public_pda(&[7; 32], &[1; 32]), "B8eG72E2vv9kQRMotzFsRMyL4vvdVHZTArYZwtXLDinp");
        assert_eq!(
            clock_actor(),
            "4BdcjoXkq786TMWcBGGHqcxeLYMZmn17rL4eM9ZyRWNT@7timEoFDdtDAjQdKWNB5GFAHBAtZy6j1hfu6UKvjoki2"
        );
    }

    #[test]
    fn lists_everything_once() {
        let all = builtins();
        assert_eq!(all.len(), 3 + GUEST_NAMES.len());
        let mut ids: Vec<&str> = all.iter().map(|b| b.id.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), all.len());
    }

    #[test]
    fn only_the_fixed_ones_are_engine_programs() {
        let engine: Vec<&str> = builtins().iter().filter(|b| b.engine).map(|b| b.name).collect();
        assert_eq!(engine, ["native token", "program_loader"]);
    }
}

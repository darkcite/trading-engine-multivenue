// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Anton (darkcite)

//! The recorder build (`--features profile-recorder`): the feeds and the
//! PMLR capture, and nothing that decides or trades.
//!
//! * `run` takes the one strategy name [`STRATEGY`] — no member is enabled;
//! * the exec artifact, an arming switch, a member's artifact or a signing
//!   key in the environment each refuse the boot ([`check_flags`],
//!   [`check_env`]): a recorder box is a rented box, and a key on it is a
//!   mistake, not a setting;
//! * the live-order branch of `run` and every operator verb that signs are
//!   not compiled in.
//!
//! Boot-only; may allocate.

/// Is this binary the recorder build?
pub const BUILD: bool = cfg!(feature = "profile-recorder");

/// The only `--strategy` the recorder build runs. Unknown to the full build.
pub const STRATEGY: &str = "record";

#[cfg(all(
    feature = "profile-recorder",
    any(
        feature = "arm-binance",
        feature = "arm-polymarket",
        feature = "arm-jupiter",
        feature = "arm-hypercall",
        feature = "arm-hyperevm"
    )
))]
compile_error!("profile-recorder has no order arm: build it with --no-default-features");

/// Every environment variable that carries a signing key, an exchange
/// credential or a command key in this repo. A test greps the sources for
/// names missing here.
pub const KEY_VARS: &[&str] = &[
    "AI_INGRESS_HMAC_KEY",
    "ANTHROPIC_API_KEY",
    "BINANCE_API_KEY",
    "BINANCE_ED25519_SEED",
    "BINANCE_DEMO_ED25519_SEED",
    "BINANCE_DEMO_API_KEY",
    "BINANCE_DEMO_HMAC_API_KEY",
    "BINANCE_DEMO_HMAC_SECRET_KEY",
    "BINANCE_HMAC_API_KEY",
    "BINANCE_HMAC_SECRET_KEY",
    "HYPERCALL_AGENT_KEY",
    "HYPEREVM_MAINNET_KEY",
    "HYPEREVM_TESTNET_KEY",
    "HYPERLIQUID_AGENT_KEY",
    "HYPERLIQUID_TESTNET_AGENT_KEY",
    "HYPERLIQUID_XMM_AGENT_KEY",
    "HYPERLIQUID_XMM_TESTNET_AGENT_KEY",
    "JUP_API_KEY",
    "PM15_API_KEY",
    "PM15_API_PASSPHRASE",
    "PM15_API_SECRET",
    "PM15_OWNER_KEY",
    "PM15_RELAYER_API_KEY",
    "PMJ_WALLET_KEYFILE",
    "POLYMARKET_EIP712_KEY",
    "POLY_API_KEY",
    "POLY_PASSPHRASE",
    "RELAYER_API_KEY",
    "TERM_DOOR_HMAC_KEY",
];

/// The recorder's `run` flags: the strategy is [`STRATEGY`] and none of
/// `given` (flag name, present?) is there.
///
/// # Errors
/// The first flag a recorder cannot take.
pub fn check_flags(strategy: &str, given: &[(&str, bool)]) -> Result<(), String> {
    if strategy != STRATEGY {
        return Err(format!(
            "this is the recorder build: --strategy must be `{STRATEGY}`, not `{strategy}` \
             (no strategy and no order path is in it)"
        ));
    }
    match given.iter().find(|(_, on)| *on) {
        Some((flag, _)) => Err(format!("this is the recorder build: {flag} has no meaning here")),
        None => Ok(()),
    }
}

/// No key in the environment (`.env` included — asked after it loaded).
/// `get` answers a variable's value; the value is never kept or shown.
///
/// # Errors
/// The first variable found, by name only.
pub fn check_env(get: impl Fn(&str) -> bool) -> Result<(), String> {
    match KEY_VARS.iter().find(|v| get(v)) {
        Some(v) => Err(format!(
            "this is the recorder build and {v} is set: it signs nothing, so no key belongs \
             on this host — remove it from .env and the service"
        )),
        None => Ok(()),
    }
}

/// Is `var` set and non-empty in the process environment?
#[must_use]
pub fn env_set(var: &str) -> bool {
    std::env::var_os(var).is_some_and(|v| !v.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_record_strategy_with_no_member_flag_passes() {
        assert_eq!(check_flags("record", &[("--exec", false)]), Ok(()));
        assert!(check_flags("bin15", &[]).unwrap_err().contains("`record`"));
        assert!(check_flags("record", &[("--xmm", false), ("--exec", true)])
            .unwrap_err()
            .contains("--exec"));
    }

    #[test]
    fn the_full_grammar_does_not_know_the_name() {
        assert!(strategy_set::parse_strategy(STRATEGY).is_err());
    }

    #[test]
    fn a_key_in_the_environment_is_refused_by_name() {
        assert_eq!(check_env(|_| false), Ok(()));
        let e = check_env(|v| v == "HYPERLIQUID_AGENT_KEY").unwrap_err();
        assert!(e.contains("HYPERLIQUID_AGENT_KEY"));
    }

    /// Every `"…_KEY"` / `"…_SECRET"` / `"…PASSPHRASE"` / `"…KEYFILE"` /
    /// `"…_SEED"`
    /// literal in the crates' sources is in [`KEY_VARS`] or named here.
    #[test]
    fn no_key_variable_in_the_sources_is_missing() {
        const NOT_KEYS: &[&str] = &[
            "CORE_CONFIG_TEST_HEX_KEY",
            "PARENT_SECRET",
        ];
        fn walk(dir: &std::path::Path, out: &mut Vec<String>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    if p.file_name().is_some_and(|n| n != "target") {
                        walk(&p, out);
                    }
                } else if p.extension().is_some_and(|x| x == "rs") {
                    for lit in std::fs::read_to_string(&p).unwrap().split('"') {
                        let caps = lit.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
                        let key = ["_KEY", "_SECRET", "_PASSPHRASE", "_KEYFILE", "_SEED", "_MNEMONIC", "_PRIVKEY"].iter().any(|s| lit.ends_with(s));
                        if caps && key && lit.len() < 64 {
                            out.push(lit.to_string());
                        }
                    }
                }
            }
        }
        let mut found = Vec::new();
        walk(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(".."), &mut found);
        found.retain(|v| {
            !KEY_VARS.contains(&v.as_str())
                && !NOT_KEYS.contains(&v.as_str())
                && !v.starts_with("XMM_CFG_T_")
                && !v.starts_with('_')
        });
        found.sort();
        found.dedup();
        assert!(found.is_empty(), "key variables missing from KEY_VARS: {found:?}");
    }
}

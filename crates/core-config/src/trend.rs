// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Anton (darkcite)

//! # trend — how the slot-10 paper account runs (`~/multivenue/trend.toml`)
//!
//! One `[trend]` section, `key = whole number`, comments; every key required.
//! The RULE is not here: its numbers are constants of `strategy-trend`. An
//! unknown, missing or repeated key, a second section and every value out of
//! range are fatal. Boot only; allocation is fine.

use std::path::Path;

use super::icdp::{parse_value, strip_comment, Value};

/// Parse or load failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrendError(pub String);

impl ::core::fmt::Display for TrendError {
    fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
        write!(f, "trend.toml: {}", self.0)
    }
}

impl std::error::Error for TrendError {}

/// The parsed file, in its own units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrendFile {
    /// Capital of a new account, whole USD.
    pub capital_usd: i64,
    /// Most gross notional, whole USD.
    pub max_gross_usd: i64,
    /// Time to live of every order, seconds.
    pub ttl_s: i64,
    /// Limit past the touch, bps.
    pub slip_bps: i64,
    /// Taker fee booked, tenths of a bp (`50` = 5 bps).
    pub fee_tenth_bps: i64,
    /// Decision this long after 00:00 UTC, seconds.
    pub decide_after_s: i64,
}

/// The member's slot. PAPER ONLY: `core_config::exec` refuses it live at
/// parse, `cli::exec_boot` refuses `--arm-live 10`.
pub const TREND_SLOT: usize = 10;

/// Default location beside `universe.toml`.
pub fn default_trend_path() -> Result<String, super::ConfigError> {
    super::expand_tilde("~/multivenue/trend.toml")
}

/// `(key, lowest, highest)`, in the order of [`TrendFile`].
const KEYS: [(&str, i64, i64); 6] = [
    ("capital_usd", 1_000, 1_000_000),
    ("max_gross_usd", 1_000, 100_000),
    ("ttl_s", 1, 60),
    ("slip_bps", 0, 200),
    ("fee_tenth_bps", 0, 1_000),
    ("decide_after_s", 60, 43_200),
];

/// Read and parse; the bytes come back for the identity hash.
pub fn load(path: &Path) -> Result<(TrendFile, Vec<u8>), TrendError> {
    let bytes = std::fs::read(path).map_err(|e| TrendError(format!("{}: {e}", path.display())))?;
    let src = std::str::from_utf8(&bytes).map_err(|_| TrendError(format!("{}: not UTF-8", path.display())))?;
    Ok((parse(src)?, bytes))
}

/// Parse the text.
pub fn parse(src: &str) -> Result<TrendFile, TrendError> {
    let mut got: [Option<i64>; KEYS.len()] = [None; KEYS.len()];
    let mut open = false;
    for (i, raw) in src.lines().enumerate() {
        let ln = i + 1;
        let line = strip_comment(raw);
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            if line != "[trend]" || open {
                return Err(TrendError(format!("line {ln}: one [trend] section and nothing else, found `{line}`")));
            }
            open = true;
            continue;
        }
        if !open {
            return Err(TrendError(format!("line {ln}: key outside [trend]")));
        }
        let Some((key, val)) = line.split_once('=') else {
            return Err(TrendError(format!("line {ln}: expected `key = value`")));
        };
        let key = key.trim();
        let Some(k) = KEYS.iter().position(|(n, _, _)| *n == key) else {
            return Err(TrendError(format!("line {ln}: unknown key `{key}`")));
        };
        if got[k].is_some() {
            return Err(TrendError(format!("line {ln}: `{key}` twice")));
        }
        let Value::Int(v) = parse_value(val, ln).map_err(|e| TrendError(e.0))? else {
            return Err(TrendError(format!("line {ln}: `{key}` must be a whole number")));
        };
        let (_, lo, hi) = KEYS[k];
        if !(lo..=hi).contains(&v) {
            return Err(TrendError(format!("line {ln}: {key} = {v} outside [{lo}, {hi}]")));
        }
        got[k] = Some(v);
    }
    let mut v = [0i64; KEYS.len()];
    for (k, g) in got.iter().enumerate() {
        v[k] = g.ok_or_else(|| TrendError(format!("missing [trend] {}", KEYS[k].0)))?;
    }
    Ok(TrendFile {
        capital_usd: v[0],
        max_gross_usd: v[1],
        ttl_s: v[2],
        slip_bps: v[3],
        fee_tenth_bps: v[4],
        decide_after_s: v[5],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = include_str!("../../../trend.toml.example");

    #[test]
    fn the_shipped_example_parses() {
        assert_eq!(
            parse(EXAMPLE).unwrap(),
            TrendFile {
                capital_usd: 10_000,
                max_gross_usd: 50_000,
                ttl_s: 5,
                slip_bps: 20,
                fee_tenth_bps: 50,
                decide_after_s: 900
            }
        );
    }

    #[test]
    fn everything_malformed_is_refused() {
        let ok = "[trend]\ncapital_usd = 10000\nmax_gross_usd = 50000\nttl_s = 5\nslip_bps = 20\nfee_tenth_bps = 50\ndecide_after_s = 900\n";
        assert!(parse(ok).is_ok());
        for (a, b) in [
            ("[trend]", ""),
            ("[trend]", "[trend]\n[trend]"),
            ("[trend]", "[xsd]"),
            ("ttl_s = 5", ""),
            ("ttl_s = 5", "ttl_s = 0"),
            ("ttl_s = 5", "ttl_s = 5\nttl_s = 5"),
            ("ttl_s = 5", "ttl_s = \"5\""),
            ("ttl_s = 5", "ttl_s 5"),
            ("ttl_s = 5", "ttl_s = 5\nlookback = 7"),
            ("50000", "100001"),
            ("900", "59"),
        ] {
            assert!(parse(&ok.replace(a, b)).is_err(), "{a} -> {b}");
        }
        assert!(load(Path::new("/nonexistent/trend.toml")).is_err());
    }
}

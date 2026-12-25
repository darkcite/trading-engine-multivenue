// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Anton (darkcite)

//! # book — the two limits over every strategy together (`~/multivenue/book.toml`)
//!
//! One `[book]` section, whole US dollars, both keys required. No file = no
//! limit: the caps of each strategy stand alone, as before. Boot only.
//!
//! ```toml
//! [book]
//! max_gross_usd = 20000      # long + short, filled or ordered, all strategies
//! max_day_loss_usd = 500     # lost since 00:00 UTC: nothing grows until tomorrow
//! ```

use std::path::Path;

use super::icdp::{parse_value, strip_comment, Value};

/// Parse or load failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookError(pub String);

impl ::core::fmt::Display for BookError {
    fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
        write!(f, "book.toml: {}", self.0)
    }
}

impl std::error::Error for BookError {}

/// The limits, whole USD.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BookFile {
    /// Most gross notional.
    pub max_gross_usd: i64,
    /// Loss of a UTC day that stops growth.
    pub max_day_loss_usd: i64,
}

/// Default location beside `universe.toml`.
pub fn default_book_path() -> Result<String, super::ConfigError> {
    super::expand_tilde("~/multivenue/book.toml")
}

const KEYS: [&str; 2] = ["max_gross_usd", "max_day_loss_usd"];
/// Far past anything this engine trades, far from overflow in USD ×1e6.
const MOST: i64 = 1_000_000_000;

/// Read and parse.
pub fn load(path: &Path) -> Result<BookFile, BookError> {
    parse(&std::fs::read_to_string(path).map_err(|e| BookError(format!("{}: {e}", path.display())))?)
}

/// Parse the text.
pub fn parse(src: &str) -> Result<BookFile, BookError> {
    let (mut got, mut open) = ([None; KEYS.len()], false);
    for (i, raw) in src.lines().enumerate() {
        let (ln, line) = (i + 1, strip_comment(raw));
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            if line != "[book]" || open {
                return Err(BookError(format!("line {ln}: one [book] section and nothing else, found `{line}`")));
            }
            open = true;
            continue;
        }
        let Some((key, val)) = line.split_once('=').filter(|_| open) else {
            return Err(BookError(format!("line {ln}: expected `key = value` under [book]")));
        };
        let Some(k) = KEYS.iter().position(|n| *n == key.trim()) else {
            return Err(BookError(format!("line {ln}: unknown key `{}`", key.trim())));
        };
        let Value::Int(v) = parse_value(val, ln).map_err(|e| BookError(e.0))? else {
            return Err(BookError(format!("line {ln}: `{}` must be a whole number", KEYS[k])));
        };
        if !(1..=MOST).contains(&v) {
            return Err(BookError(format!("line {ln}: {} = {v} outside [1, {MOST}]", KEYS[k])));
        }
        if got[k].replace(v).is_some() {
            return Err(BookError(format!("line {ln}: `{}` twice", KEYS[k])));
        }
    }
    match got {
        [Some(max_gross_usd), Some(max_day_loss_usd)] => Ok(BookFile { max_gross_usd, max_day_loss_usd }),
        _ => Err(BookError(format!("both {} and {} are required", KEYS[0], KEYS[1]))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shipped_example_parses_and_everything_malformed_is_refused() {
        let ok = include_str!("../../../book.toml.example");
        assert_eq!(parse(ok).unwrap(), BookFile { max_gross_usd: 20_000, max_day_loss_usd: 500 });
        for (a, b) in [
            ("[book]", ""),
            ("[book]", "[book]\n[book]"),
            ("[book]", "[risk]"),
            ("max_day_loss_usd = 500", ""),
            ("max_day_loss_usd = 500", "max_day_loss_usd = 0"),
            ("max_day_loss_usd = 500", "max_day_loss_usd = -500"),
            ("max_day_loss_usd = 500", "max_day_loss_usd = \"500\""),
            ("max_day_loss_usd = 500", "max_day_loss_usd = 500\nmax_day_loss_usd = 500"),
            ("max_day_loss_usd = 500", "max_day_loss_usd = 500\nmax_net_usd = 5"),
            ("20000", "1000000001"),
        ] {
            assert!(parse(&ok.replace(a, b)).is_err(), "{a} -> {b}");
        }
        assert!(load(Path::new("/nonexistent/book.toml")).is_err());
    }
}

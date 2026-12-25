// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Anton (darkcite)

//! # book_boot — switching the book guard on (BOOK)
//!
//! `book.toml` names the limits ([`core_config::book`]); `book-state.tsv` beside
//! it carries the UTC day, its profit so far and the stop across a restart. The
//! guard itself is [`engine::book_guard`]. Boot and the cold state write only.

use std::path::{Path, PathBuf};

use core_types::SymbolId;
use engine::book_guard::{BookGuard, BookGuardView, BookLimits, GUARD_EXCLUDED};

/// Everything the loop needs to switch the guard on.
#[derive(Clone, Debug)]
pub struct BookBoot {
    /// The limits.
    pub limits: BookLimits,
    /// Instruments whose size times price is not US dollars.
    pub excluded: Vec<SymbolId>,
    /// `(day, profit so far USD ×1e6, stopped)` of the state file, when it is
    /// today's.
    pub carried: Option<(i64, i64, bool)>,
    /// Today, days since the epoch.
    pub today: i64,
    /// Where the state goes.
    pub state_path: PathBuf,
}

/// Whether the guard leaves an instrument alone: options are quoted in coins on
/// some venues, COIN-M sizes are contracts with a face value.
#[must_use]
pub fn not_usd(descriptor: &str) -> bool {
    descriptor.starts_with("binance-coinm:")
        || core_config::instrument_class::class_of_descriptor(descriptor) == Some(core_types::instrument_class::InstrumentClass::Option)
}

/// The state file's one line. Cold path.
pub fn render_state(v: &BookGuardView, out: &mut String) {
    use core::fmt::Write as _;
    out.clear();
    let _ = write!(out, "# Written by the engine: UTC day, profit so far (USD x1e6), stopped\nD\t{}\t{}\t{}\n", v.day, v.day_pnl_1e6, v.stopped);
}

/// `None` = nothing readable for `today`: a new day starts from zero.
fn parse_state(text: &str, today: i64) -> Result<Option<(i64, i64, bool)>, String> {
    let line = text.lines().find(|l| l.starts_with("D\t")).ok_or("book-state.tsv: no D row")?;
    let v: Vec<i64> = line.split('\t').skip(1).map_while(|x| x.parse().ok()).collect();
    match v[..] {
        [day, pnl, s @ (0 | 1)] => Ok((day == today).then_some((day, pnl, s == 1))),
        _ => Err(format!("book-state.tsv: malformed row `{line}`")),
    }
}

/// Load it. `Ok(None)` = no `book.toml` at the default path: no guard.
///
/// # Errors
/// A named file that is absent, or anything that does not parse: limits that
/// were asked for and cannot be read refuse the boot.
pub fn load_book_boot(path: Option<&Path>, excluded: Vec<SymbolId>, today: i64) -> Result<Option<BookBoot>, String> {
    let toml = match path {
        Some(p) => p.to_path_buf(),
        None => PathBuf::from(core_config::book::default_book_path().map_err(|e| e.to_string())?),
    };
    if path.is_none() && !toml.exists() {
        return Ok(None);
    }
    let f = core_config::book::load(&toml).map_err(|e| e.to_string())?;
    if excluded.len() > GUARD_EXCLUDED {
        return Err(format!("book: {} options and coin-margined contracts, the guard can leave out {GUARD_EXCLUDED}", excluded.len()));
    }
    let state_path = toml.with_file_name("book-state.tsv");
    let carried = match std::fs::read_to_string(&state_path) {
        Ok(t) => parse_state(&t, today)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("{}: {e}", state_path.display())),
    };
    Ok(Some(BookBoot {
        limits: BookLimits { max_gross_1e6: f.max_gross_usd * 1_000_000, max_day_loss_1e6: f.max_day_loss_usd * 1_000_000 },
        excluded,
        carried,
        today,
        state_path,
    }))
}

impl BookBoot {
    /// Build the guard over what the restarted members still hold.
    ///
    /// # Errors
    /// More positions than the guard has rows.
    pub fn build<S: strategy_core::StrategyCounters>(&self, strat: &S) -> Result<Box<BookGuard>, String> {
        let (day, pnl, stopped) = self.carried.unwrap_or((self.today, 0, false));
        let mut g = BookGuard::new(self.limits, day, pnl, stopped);
        let mut ok = true;
        for s in &self.excluded {
            ok &= g.exclude(*s);
        }
        let mut n = 0;
        let mut xsd = [strategy_core::XsdPositionView::default(); strategy_xsd::XSD_MAX_TARGETS];
        let k = (strat.xsd_positions_view(&mut xsd) as usize).min(xsd.len());
        for p in &xsd[..k] {
            ok &= g.seed(p.sym, if p.side == 2 { -p.qty_1e6 } else { p.qty_1e6 });
            n += 1;
        }
        let mut trend = [strategy_core::TrendPositionView::default(); strategy_trend::TREND_MAX_SYMS];
        let k = (strat.trend_positions_view(&mut trend) as usize).min(trend.len());
        for p in &trend[..k] {
            ok &= g.seed(p.sym, p.qty_1e6);
            n += 1;
        }
        if !ok {
            return Err(format!("book: {n} restored positions and {} left-out instruments do not fit the guard", self.excluded.len()));
        }
        tracing::info!(
            max_gross_usd = self.limits.max_gross_1e6 / 1_000_000,
            max_day_loss_usd = self.limits.max_day_loss_1e6 / 1_000_000,
            restored_positions = n,
            left_out = self.excluded.len(),
            day_pnl_usd = pnl as f64 / 1e6,
            stopped,
            "book: the limits over all strategies are ON"
        );
        Ok(g)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_day_survives_a_restart_and_only_the_day() {
        let v = BookGuardView { day: 9, day_pnl_1e6: -7, stopped: 1, ..BookGuardView::default() };
        let mut t = String::new();
        render_state(&v, &mut t);
        assert_eq!(parse_state(&t, 9), Ok(Some((9, -7, true))));
        assert_eq!(parse_state(&t, 10), Ok(None), "yesterday's stop is over");
        for bad in ["", "D\t9\t-7\n", "D\t9\tx\t0\n", "D\t9\t1\t2\n"] {
            assert!(parse_state(bad, 9).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_named_file_must_exist_and_limits_must_parse() {
        assert!(load_book_boot(Some(Path::new("/nonexistent/book.toml")), vec![], 1).is_err());
        let d = std::env::temp_dir().join(format!("book-boot-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("book.toml");
        std::fs::write(&p, "[book]\nmax_gross_usd = 5\n").unwrap();
        assert!(load_book_boot(Some(&p), vec![], 1).is_err());
        std::fs::write(&p, "[book]\nmax_gross_usd = 5\nmax_day_loss_usd = 2\n").unwrap();
        let b = load_book_boot(Some(&p), vec![], 1).unwrap().unwrap();
        assert_eq!((b.limits.max_gross_1e6, b.carried), (5_000_000, None));
        std::fs::write(d.join("book-state.tsv"), "garbage").unwrap();
        assert!(load_book_boot(Some(&p), vec![], 1).is_err(), "a stop that cannot be read is not lifted");
        assert!(load_book_boot(Some(&p), vec![0; GUARD_EXCLUDED + 1], 1).is_err());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn options_and_coin_margined_contracts_are_left_out() {
        for d in ["binance-coinm:btcusd_perp", "deribit:BTC-30NOV26-58000-P"] {
            assert!(not_usd(d), "{d}");
        }
        for d in ["binance-usdm:btcusdt", "binance:btcusdt", "hyperliquid:BTC", "deribit:BTC-PERPETUAL"] {
            assert!(!not_usd(d), "{d}");
        }
    }
}

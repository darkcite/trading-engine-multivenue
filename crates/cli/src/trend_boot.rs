// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Anton (darkcite)

//! # trend_boot — slot 10's artifacts (TREND)
//!
//! `trend.toml` and, beside it, three tab-separated files that speak
//! DESCRIPTORS, so reordering the universe cannot re-aim a position:
//!
//! | file | row | law |
//! |---|---|---|
//! | `trend-table.tsv` | `descriptor, status, lot_1e6, min_usd_1e6` | status `1` member, `0` on its way out, `-1` the perp is gone. A member the universe lacks is dropped and counted; no usable member refuses the boot |
//! | `trend-seed.tsv` | `descriptor, day, close_1e9` | official closes; a day at or after today, or an unknown coin, is dropped and counted; absent is legal (every coin is then held) |
//! | `trend-state.tsv` | `V`, `A`, `P` rows ([`render_state`]) | the engine's own; absent = a new account |
//!
//! A held coin the table does not name joins it as "on its way out". One
//! the table calls gone is booked out ([`TrendStrategy::write_off`]). One the
//! universe cannot name and the table does not call gone REFUSES the boot: a
//! position nobody prices needs a hand.
//!
//! Boot only, plus the state writer; allocation is fine.

use std::path::{Path, PathBuf};

use core_time::WallAnchor;
use core_types::SymbolId;
use strategy_core::{TrendCounters, TrendPositionView};
use strategy_trend::{TrendAccount, TrendParams, TrendRow, TrendStrategy, DAY_NS, TREND_MAX_SYMS};

/// `trend-state.tsv` grammar version.
pub const TREND_STATE_VERSION: i64 = 1;

/// Everything the member needs, resolved.
#[derive(Clone, Debug)]
pub struct TrendBoot {
    /// The account's parameters.
    pub params: TrendParams,
    /// Table rows the universe carries, plus held coins it no longer names.
    pub rows: Vec<TrendRow>,
    /// `(coin, day, close ×1e9)`.
    pub seed: Vec<(SymbolId, i64, i64)>,
    /// The persisted account; `None` = a new one.
    pub account: Option<TrendAccount>,
    /// Positions to resume.
    pub restore: Vec<TrendPositionView>,
    /// `(coins ×1e6, last mark ×1e6)` of positions in perps that are gone.
    pub gone: Vec<(i64, i64)>,
    /// Descriptor per row, for the state writer.
    pub descriptors: Vec<(SymbolId, String)>,
    /// Members the universe does not carry.
    pub rows_dropped: usize,
    /// Seed rows dropped here.
    pub seed_dropped: usize,
    /// Where the state goes back.
    pub state_path: PathBuf,
    /// sha256 of `trend.toml`.
    pub hash: [u8; 32],
}

/// Whether the requested mask names the member.
#[must_use]
pub fn trend_wanted(requested: core_types::SlotMask) -> bool {
    requested & strategy_set::BIT_TREND != 0
}

/// Today as days since the epoch.
#[must_use]
pub fn today() -> i64 {
    (core_time::wall_ms() / (DAY_NS / 1_000_000)) as i64
}

fn rows_of<'a>(text: &'a str, file: &'a str) -> impl Iterator<Item = (String, Vec<&'a str>)> + 'a {
    text.lines().enumerate().filter_map(move |(i, raw)| {
        let line = raw.trim();
        (!line.is_empty() && !line.starts_with('#')).then(|| (format!("{file} line {}", i + 1), line.split('\t').collect()))
    })
}

fn num(f: &[&str], i: usize, at: &str) -> Result<i64, String> {
    f.get(i).and_then(|x| x.parse().ok()).ok_or_else(|| format!("{at}: field {} is not a whole number", i + 1))
}

/// The state as text. Cold path.
pub fn render_state(a: &TrendAccount, names: &[(SymbolId, String)], pos: &[TrendPositionView], out: &mut String) {
    use core::fmt::Write as _;
    out.clear();
    out.push_str(
        "# Written by the engine, read at boot; not for hand editing. Delete it to start a new account.\n\
         # V version | A cash_1e6 peak_1e6 decided_day stopped | P descriptor qty_1e6 mark_1e6 rate_1e9 next_ms\n",
    );
    let _ = writeln!(out, "V\t{TREND_STATE_VERSION}");
    let _ = writeln!(out, "A\t{}\t{}\t{}\t{}", a.cash_1e6, a.peak_1e6, a.decided_day, u8::from(a.stopped));
    for p in pos {
        let Some((_, d)) = names.iter().find(|(s, _)| *s == p.sym) else {
            debug_assert!(false, "a trend position on an unnamed coin");
            continue;
        };
        let _ = writeln!(out, "P\t{d}\t{}\t{}\t{}\t{}", p.qty_1e6, p.mark_1e6, p.rate_1e9, p.next_ms);
    }
}

type State<'a> = (TrendAccount, Vec<(&'a str, TrendPositionView)>);

/// The state back from text, still in descriptors.
fn parse_state(text: &str) -> Result<State<'_>, String> {
    let (mut version, mut account, mut pos) = (false, None, Vec::new());
    for (at, f) in rows_of(text, "trend-state.tsv") {
        match f[0] {
            "V" if num(&f, 1, &at)? == TREND_STATE_VERSION => version = true,
            "A" if account.is_none() => {
                account = Some(TrendAccount {
                    cash_1e6: num(&f, 1, &at)?,
                    peak_1e6: num(&f, 2, &at)?,
                    decided_day: num(&f, 3, &at)?,
                    stopped: num(&f, 4, &at)? != 0,
                });
            }
            "P" => {
                let v = TrendPositionView {
                    qty_1e6: num(&f, 2, &at)?,
                    mark_1e6: num(&f, 3, &at)?,
                    rate_1e9: num(&f, 4, &at)?,
                    next_ms: num(&f, 5, &at)?,
                    ..TrendPositionView::default()
                };
                if v.qty_1e6 == 0 || v.mark_1e6 <= 0 {
                    return Err(format!("{at}: a position needs a size and a mark"));
                }
                if pos.iter().any(|(d, _)| *d == f[1]) {
                    return Err(format!("{at}: `{}` twice", f[1]));
                }
                pos.push((f[1], v));
            }
            _ => return Err(format!("{at}: unexpected row `{}`", f[0])),
        }
    }
    match (version, account) {
        (true, Some(a)) => Ok((a, pos)),
        _ => Err("trend-state.tsv: the V or A row is missing".to_owned()),
    }
}

impl TrendBoot {
    /// Resolve the texts of the files. `state` / `seed` `None` = absent.
    ///
    /// # Errors
    /// The refusal, naming file and line.
    #[allow(clippy::too_many_arguments)]
    pub fn build(
        file: &core_config::trend::TrendFile,
        hash: [u8; 32],
        table: &str,
        seed: Option<&str>,
        state: Option<&str>,
        state_path: PathBuf,
        resolve: &dyn Fn(&str) -> Option<SymbolId>,
        today: i64,
    ) -> Result<Self, String> {
        let mut b = Self {
            params: TrendParams {
                capital_usd_1e6: file.capital_usd * 1_000_000,
                max_gross_usd_1e6: file.max_gross_usd * 1_000_000,
                ttl_ns: file.ttl_s as u64 * 1_000_000_000,
                slip_1e9: file.slip_bps * 100_000,
                fee_1e9: file.fee_tenth_bps * 10_000,
                decide_after_ns: file.decide_after_s as u64 * 1_000_000_000,
            },
            rows: Vec::new(),
            seed: Vec::new(),
            account: None,
            restore: Vec::new(),
            gone: Vec::new(),
            descriptors: Vec::new(),
            rows_dropped: 0,
            seed_dropped: 0,
            state_path,
            hash,
        };
        let mut dead: Vec<&str> = Vec::new();
        for (at, f) in rows_of(table, "trend-table.tsv") {
            let (status, lot_1e6, min_usd_1e6) = (num(&f, 1, &at)?, num(&f, 2, &at)?, num(&f, 3, &at)?);
            match (status, resolve(f[0])) {
                (-1, _) => dead.push(f[0]),
                (0 | 1, Some(sym)) => b.push(sym, f[0], status == 1, lot_1e6, min_usd_1e6),
                (1, None) => b.rows_dropped += 1,
                (0, None) => {}
                _ => return Err(format!("{at}: status {status} is not 1, 0 or -1")),
            }
        }
        if !b.rows.iter().any(|r| r.member) {
            return Err(format!("trend-table.tsv: no member the universe carries ({} dropped)", b.rows_dropped));
        }
        if let Some(text) = state {
            let (account, pos) = parse_state(text)?;
            b.account = Some(account);
            for (d, mut v) in pos {
                if dead.contains(&d) {
                    b.gone.push((v.qty_1e6, v.mark_1e6));
                    continue;
                }
                let Some(sym) = resolve(d) else {
                    return Err(format!(
                        "trend-state.tsv holds `{d}`, which the universe does not carry and the table does not call gone. \
                         Put it back in universe.toml, or delete the state file to start a new account"
                    ));
                };
                if !b.rows.iter().any(|r| r.sym == sym) {
                    b.push(sym, d, false, 1, 0);
                }
                v.sym = sym;
                b.restore.push(v);
            }
        }
        if b.rows.len() > TREND_MAX_SYMS {
            return Err(format!("trend-table.tsv: more than {TREND_MAX_SYMS} coins"));
        }
        for (at, f) in rows_of(seed.unwrap_or(""), "trend-seed.tsv") {
            let (day, close) = (num(&f, 1, &at)?, num(&f, 2, &at)?);
            match b.descriptors.iter().find(|(_, d)| d == f[0]) {
                Some((sym, _)) if day < today && close > 0 => b.seed.push((*sym, day, close)),
                _ => b.seed_dropped += 1,
            }
        }
        Ok(b)
    }

    fn push(&mut self, sym: SymbolId, d: &str, member: bool, lot_1e6: i64, min_usd_1e6: i64) {
        self.rows.push(TrendRow { sym, member, lot_1e6, min_usd_1e6 });
        self.descriptors.push((sym, d.to_owned()));
    }

    /// Hand everything to the member.
    ///
    /// # Errors
    /// The member's refusal.
    pub fn apply(&self, m: &mut TrendStrategy, anchor: WallAnchor) -> Result<(), String> {
        m.configure(anchor, &self.params, &self.rows).map_err(|e| format!("{e:?}"))?;
        for (sym, day, close) in &self.seed {
            m.seed_close(*sym, *day, *close);
        }
        if let Some(a) = &self.account {
            m.restore_account(a);
        }
        for p in &self.restore {
            m.restore_position(p)?;
        }
        for (qty, mark) in &self.gone {
            m.write_off(*qty, *mark);
        }
        Ok(())
    }
}

/// Load the files. `Ok(None)` = no `trend.toml` at the default path.
///
/// # Errors
/// A named file that is absent, or any file that does not parse.
pub fn load_trend_boot(
    path: Option<&Path>,
    resolve: &dyn Fn(&str) -> Option<SymbolId>,
    today: i64,
) -> Result<Option<TrendBoot>, String> {
    let toml = match path {
        Some(p) => p.to_path_buf(),
        None => PathBuf::from(core_config::trend::default_trend_path().map_err(|e| e.to_string())?),
    };
    if path.is_none() && !toml.exists() {
        return Ok(None);
    }
    let (file, bytes) = core_config::trend::load(&toml).map_err(|e| e.to_string())?;
    let read = |name: &str| -> Result<Option<String>, String> {
        let p = toml.with_file_name(name);
        match std::fs::read_to_string(&p) {
            Ok(t) => Ok(Some(t)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", p.display())),
        }
    };
    let table = read("trend-table.tsv")?.ok_or("trend: no trend-table.tsv beside trend.toml")?;
    let (seed, state) = (read("trend-seed.tsv")?, read("trend-state.tsv")?);
    let state_path = toml.with_file_name("trend-state.tsv");
    TrendBoot::build(&file, core_crypto::sha256(&bytes), &table, seed.as_deref(), state.as_deref(), state_path, resolve, today)
        .map(Some)
}

/// The boot line.
#[must_use]
pub fn render_boot_tell(b: &TrendBoot, c: &TrendCounters) -> String {
    format!(
        "trend: PAPER account {}; equity ${:.2}, {} positions ({} booked out as gone); {} members, {} not in the universe; \
         {} closes ({} dropped); hash {}",
        if b.account.is_some() { "resumed" } else { "new" },
        c.equity_1e6 as f64 / 1e6,
        c.positions,
        c.written_off,
        b.rows.iter().filter(|r| r.member).count(),
        b.rows_dropped,
        c.seed_rows,
        c.seed_dropped as usize + b.seed_dropped,
        crate::xsd_boot::hex_lower(&b.hash),
    )
}

#[cfg(test)]
mod tests {
    use core_types::{make_symbol_id, VenueId};

    use super::*;

    fn resolve(d: &str) -> Option<SymbolId> {
        let n = d.strip_prefix("binance-usdm:c")?.strip_suffix("usdt")?.parse().ok()?;
        (n < 40).then(|| make_symbol_id(VenueId::Binance, n))
    }

    const FILE: core_config::trend::TrendFile = core_config::trend::TrendFile {
        capital_usd: 10_000,
        max_gross_usd: 50_000,
        ttl_s: 5,
        slip_bps: 20,
        fee_tenth_bps: 50,
        decide_after_s: 900,
    };
    const TABLE: &str = "# d\tstatus\tlot\tmin\nbinance-usdm:c1usdt\t1\t1000\t5000000\nbinance-usdm:c2usdt\t0\t10\t0\nbinance-usdm:c77usdt\t1\t1\t0\nbinance-usdm:c78usdt\t-1\t1\t0\n";

    fn build(table: &str, seed: Option<&str>, state: Option<&str>) -> Result<TrendBoot, String> {
        TrendBoot::build(&FILE, [7; 32], table, seed, state, PathBuf::new(), &resolve, 100)
    }

    #[test]
    fn units_and_rows_resolve() {
        let b = build(TABLE, Some("binance-usdm:c1usdt\t99\t5\nbinance-usdm:c1usdt\t100\t5\nbinance-usdm:c9usdt\t99\t5\n"), None).unwrap();
        assert_eq!((b.params.slip_1e9, b.params.fee_1e9), (2_000_000, 500_000), "20 bps and 5 bps");
        assert_eq!((b.rows.len(), b.rows_dropped, b.seed.len(), b.seed_dropped), (2, 1, 1, 2), "today and strangers are dropped");
        assert!(b.rows[0].member && !b.rows[1].member && b.account.is_none());
        let mut m = TrendStrategy::new();
        b.apply(&mut m, WallAnchor::new(0, 0)).unwrap();
        assert_eq!(m.account().cash_1e6, 10_000_000_000);
        assert!(render_boot_tell(&b, &strategy_core::StrategyCounters::trend_counters(&m)).contains("account new"));
    }

    #[test]
    fn the_account_survives_a_round_trip_and_a_changed_table() {
        let a = TrendAccount { cash_1e6: -5, peak_1e6: 9, decided_day: 98, stopped: true };
        let p = |n, qty| TrendPositionView { sym: make_symbol_id(VenueId::Binance, n), qty_1e6: qty, mark_1e6: 100_000_000, rate_1e9: -3, next_ms: 4, ..Default::default() };
        let names: Vec<(SymbolId, String)> = [1u32, 5].iter().map(|n| (make_symbol_id(VenueId::Binance, *n), format!("binance-usdm:c{n}usdt"))).collect();
        let mut t = String::new();
        render_state(&a, &names, &[p(1, 1_000_000), p(5, -2_000_000)], &mut t);
        t.push_str("P\tbinance-usdm:c78usdt\t1000000\t100000000\t0\t0\n");
        let b = build(TABLE, None, Some(&t)).unwrap();
        assert_eq!(b.account, Some(a));
        assert_eq!(b.restore, vec![p(1, 1_000_000), p(5, -2_000_000)]);
        assert_eq!(b.rows.len(), 3, "coin 5 left the table while held: it joins on its way out");
        assert!(!b.rows[2].member);
        assert_eq!(b.gone, vec![(1_000_000, 100_000_000)]);
        let mut m = TrendStrategy::new();
        b.apply(&mut m, WallAnchor::new(0, 0)).unwrap();
        assert_eq!(m.account().cash_1e6, -5 + 90_000_000, "100 USD booked out at 90");
        let mut v = [TrendPositionView::default(); 4];
        assert_eq!(m.positions_view(&mut v), 2);
        let mut again = String::new();
        render_state(&m.account(), &b.descriptors, &v[..2], &mut again);
        assert!(build(TABLE, None, Some(&again)).is_ok());
    }

    #[test]
    fn refusals_name_the_line() {
        for (table, state) in [
            ("binance-usdm:c1usdt\t2\t1\t0\n", None),
            ("binance-usdm:c1usdt\t1\tx\t0\n", None),
            ("binance-usdm:c77usdt\t1\t1\t0\n", None),
            ("", None),
            (TABLE, Some("A\t1\t1\t1\t0\n")),
            (TABLE, Some("V\t2\nA\t1\t1\t1\t0\n")),
            (TABLE, Some("V\t1\n")),
            (TABLE, Some("V\t1\nA\t1\t1\t1\t0\nP\tbinance-usdm:c99usdt\t1\t1\t0\t0\n")),
            (TABLE, Some("V\t1\nA\t1\t1\t1\t0\nP\tbinance-usdm:c1usdt\t0\t1\t0\t0\n")),
            (TABLE, Some("V\t1\nA\t1\t1\t1\t0\nP\tbinance-usdm:c1usdt\t1\t1\t0\t0\nP\tbinance-usdm:c1usdt\t1\t1\t0\t0\n")),
            (TABLE, Some("V\t1\nA\t1\t1\t1\t0\nQ\n")),
        ] {
            assert!(build(table, None, state).is_err(), "{table:?} {state:?}");
        }
        assert!(load_trend_boot(Some(Path::new("/nonexistent/trend.toml")), &resolve, 1).is_err());
    }
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Anton (darkcite)

//! # trend-replay — the slot-10 member over years of daily bars
//!
//! `backtest` cuts at most two hours of a capture, which a rule that decides
//! once a day never trades in. This drives the SAME member, boot code and state
//! file through daily bars, one restart a day as in production:
//!
//! 00:10 boot from the files (closes up to yesterday, yesterday's table, the
//! state written last night) → quotes at the day's open → 00:15 decision →
//! fills at the open → funding → quotes at the close → midnight roll, state.
//!
//! Input, tab separated, days since the epoch, money ×1e9:
//!
//! ```text
//! B  coin  day  open_1e9  close_1e9  funding_1e9     one bar
//! U  day   coin  coin  …                             members from this day's close on
//! ```
//!
//! Output: one `F` row per fill, one `D` row per day (equity at the open, before
//! trading), one `H` row when members were held for a missing close, `E` totals.
//! Fills are at the open with the configured fee and no spread: what the research
//! assumes, so the two can be compared row by row. OFFLINE: allocation is fine.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;

use core_time::WallAnchor;
use core_types::{make_symbol_id, ChannelEvent, ChannelId, Fill, Order, Price, Qty, SymbolId, Tick, VenueId, FILL_ORIGIN_PAPER};
use strategy_core::{Ctx, Strategy, StrategyCounters, SubmitErr, TrendPositionView};
use strategy_trend::{TrendStrategy, DAY_NS, RING_DAYS, TREND_MAX_SYMS};

use crate::trend_boot::{render_state, TrendBoot};

/// `(open, close, funding)` ×1e9.
type Bar = (i64, i64, i64);

/// The parsed input.
#[derive(Debug, Default)]
pub struct Bars {
    coins: Vec<(String, BTreeMap<i64, Bar>)>,
    members: BTreeMap<i64, Vec<usize>>,
}

struct Tape(Vec<Order>);

impl Ctx for Tape {
    fn submit(&mut self, o: Order) -> Result<(), SubmitErr> {
        self.0.push(o);
        Ok(())
    }
    fn now_ns(&self) -> u64 {
        0
    }
}

/// Parse the input text.
///
/// # Errors
/// The first malformed line.
pub fn parse(text: &str) -> Result<Bars, String> {
    let mut b = Bars::default();
    let mut idx: BTreeMap<&str, usize> = BTreeMap::new();
    let mut lists = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let f: Vec<&str> = line.split('\t').collect();
        let n = |k: usize| -> Result<i64, String> {
            f.get(k).and_then(|x| x.parse().ok()).ok_or_else(|| format!("line {}: field {} is not a whole number", i + 1, k + 1))
        };
        match f[0] {
            "B" if f.len() == 6 => {
                let k = *idx.entry(f[1]).or_insert_with(|| {
                    b.coins.push((f[1].to_owned(), BTreeMap::new()));
                    b.coins.len() - 1
                });
                b.coins[k].1.insert(n(2)?, (n(3)?, n(4)?, n(5)?));
            }
            "U" if f.len() >= 2 => lists.push((n(1)?, f[2..].to_vec())),
            "" | "#" => {}
            _ => return Err(format!("line {}: neither a B nor a U row", i + 1)),
        }
    }
    for (day, names) in lists {
        let v: Option<Vec<usize>> = names.iter().map(|s| idx.get(s).copied()).collect();
        b.members.insert(day, v.ok_or_else(|| format!("day {day}: a member without bars"))?);
    }
    Ok(b)
}

fn sym(i: usize) -> SymbolId {
    make_symbol_id(VenueId::Binance, i as u32)
}

/// Replay days `from..=to` with the account of `file`; the output text.
///
/// # Errors
/// A boot the member refuses.
pub fn run(bars: &Bars, file: &core_config::trend::TrendFile, from: i64, to: i64) -> Result<String, String> {
    let resolve = |d: &str| bars.coins.iter().position(|(n, _)| n == d).map(sym);
    let mut out = String::new();
    let mut state: Option<String> = None;
    let mut views = [TrendPositionView::default(); TREND_MAX_SYMS];
    let anchor = WallAnchor::new(0, 0);
    let (mut held_out, mut last_eq) = (0u64, 0i64);
    for d in from..=to {
        let Some((_, members)) = bars.members.range(..d).next_back() else { continue };
        if members.is_empty() {
            continue;
        }
        let today = |i: usize| bars.coins[i].1.get(&d);
        // The nightly files.
        let (mut table, mut seed) = (String::new(), String::new());
        for (i, (name, b)) in bars.coins.iter().enumerate() {
            let held = state.as_deref().is_some_and(|s| s.contains(&format!("P\t{name}\t")));
            let status = match (today(i), members.contains(&i)) {
                (None, _) if held => -1,
                (Some(_), true) => 1,
                (Some(_), false) if held => 0,
                _ => continue,
            };
            let _ = writeln!(table, "{name}\t{status}\t1\t0");
            for (k, x) in b.range(d - RING_DAYS as i64 + 1..d) {
                let _ = writeln!(seed, "{name}\t{k}\t{}", x.1);
            }
        }
        let boot = TrendBoot::build(file, [0; 32], &table, Some(&seed), state.as_deref(), PathBuf::new(), &resolve, d)
            .map_err(|e| format!("day {d}: {e}"))?;
        let mut m = TrendStrategy::new();
        boot.apply(&mut m, anchor).map_err(|e| format!("day {d}: {e}"))?;
        // The day.
        let at = |s: u64| d as u64 * DAY_NS + s * 1_000_000_000;
        let mut tape = Tape(Vec::new());
        let rows: Vec<(SymbolId, Bar)> = boot.rows.iter().filter_map(|r| Some((r.sym, *today(core_types::symbol_ordinal(r.sym) as usize)?))).collect();
        let quote = |m: &mut TrendStrategy, t: &mut Tape, s: u64, close: bool| {
            for (y, b) in &rows {
                let px = Price::from_raw((if close { b.1 } else { b.0 }) / 1_000);
                m.on_tick(&Tick::new(at(s), VenueId::Binance, *y, 0, px, Qty::from_raw(1), px, Qty::from_raw(1)), t);
            }
        };
        m.on_timer(at(600), &mut tape);
        quote(&mut m, &mut tape, 899, false);
        // Equity at the open: the levels follow the ticks at the timer.
        m.on_timer(at(899), &mut tape);
        let eq = m.trend_counters().equity_1e6;
        let _ = writeln!(out, "D\t{d}\t{eq}\t{}", m.trend_counters().positions);
        m.on_timer(at(file.decide_after_s as u64), &mut tape);
        let mut s = file.decide_after_s as u64;
        while m.pending() > 0 {
            s += 1;
            quote(&mut m, &mut tape, s, false);
            for o in std::mem::take(&mut tape.0) {
                let px = rows.iter().find(|(y, _)| *y == o.sym).map_or(0, |(_, b)| b.0 / 1_000);
                let f = Fill::new(at(s), o.sym, o.side, Price::from_raw(px), o.qty, o.client_oid)
                    .with_attribution(strategy_set::SLOT_TREND, FILL_ORIGIN_PAPER);
                m.on_fill(&f, &mut tape);
                let q = if o.side == core_types::Side::Bid { o.qty.raw() } else { -o.qty.raw() };
                let name = &bars.coins[core_types::symbol_ordinal(o.sym) as usize].0;
                let _ = writeln!(out, "F\t{d}\t{name}\t{q}\t{px}");
            }
        }
        for (y, b) in &rows {
            // Today's rate against the payment due, then the payment after it.
            for next in [d, d + 1] {
                let e = ChannelEvent::new(at(s + 1), VenueId::Binance, ChannelId::Funding, *y, 0, 0, b.2, next);
                m.on_venue_event(&e, &mut tape);
            }
        }
        quote(&mut m, &mut tape, 86_399, true);
        m.on_timer(at(86_401), &mut tape);
        let c = m.trend_counters();
        held_out += c.held_no_history;
        if c.held_no_history > 0 {
            let _ = writeln!(out, "H\t{d}\t{}", c.held_no_history);
        }
        last_eq = c.equity_1e6;
        let n = m.positions_view(&mut views) as usize;
        let mut text = String::new();
        render_state(&m.account(), &boot.descriptors, &views[..n], &mut text);
        state = Some(text);
    }
    let _ = writeln!(out, "E\t{last_eq}\t{held_out}");
    Ok(out)
}

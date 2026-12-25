// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Anton (darkcite)

use core_types::{make_symbol_id, FILL_ORIGIN_PAPER, TICK_FLAG_STALE};
use strategy_core::SubmitErr;

use super::*;

const DAY0: i64 = 20_800;
const S: u64 = 1_000_000_000;

struct RecCtx {
    orders: Vec<Order>,
    refuse: bool,
}

impl Ctx for RecCtx {
    fn submit(&mut self, order: Order) -> Result<(), SubmitErr> {
        if self.refuse {
            return Err(SubmitErr::RingFull);
        }
        self.orders.push(order);
        Ok(())
    }
    fn now_ns(&self) -> NsTs {
        0
    }
}

fn ctx() -> RecCtx {
    RecCtx { orders: Vec::new(), refuse: false }
}

fn sym(i: u32) -> SymbolId {
    make_symbol_id(VenueId::Binance, i)
}

fn params() -> TrendParams {
    TrendParams {
        capital_usd_1e6: 10_000_000_000,
        max_gross_usd_1e6: 50_000_000_000,
        ttl_ns: 5 * S,
        slip_1e9: 2_000_000,
        fee_1e9: 500_000,
        decide_after_ns: 900 * S,
    }
}

fn row(i: u32) -> TrendRow {
    TrendRow { sym: sym(i), member: true, lot_1e6: 1_000, min_usd_1e6: 5_000_000 }
}

/// Monotonic time `sec` into day `day`: the anchor puts mono 0 at the epoch.
fn at(day: i64, sec: u64) -> NsTs {
    day as u64 * DAY_NS + sec * S
}

fn tick(i: u32, ts: NsTs, bid: i64, ask: i64) -> Tick {
    Tick::new(ts, VenueId::Binance, sym(i), 0, Price::from_raw(bid), Qty::from_raw(1), Price::from_raw(ask), Qty::from_raw(1))
}

/// A path that rises (`up`) or falls 1 % a day with a small wobble.
fn close(d: i64, up: bool) -> i64 {
    let mut p = 100_000_000_000f64;
    for k in 0..(d - (DAY0 - 70)) {
        let w = if k % 2 == 0 { 0.02 } else { -0.02 };
        p *= 1.0 + if up { 0.01 } else { -0.01 } + w;
    }
    p as i64
}

fn strat(rows: &[TrendRow]) -> TrendStrategy {
    let mut s = TrendStrategy::new();
    s.configure(WallAnchor::new(0, 0), &params(), rows).unwrap();
    s
}

fn seeded(ups: &[bool]) -> TrendStrategy {
    let rows: Vec<TrendRow> = (0..ups.len() as u32).map(row).collect();
    let mut s = strat(&rows);
    for (i, up) in ups.iter().enumerate() {
        for d in DAY0 - 57..DAY0 {
            assert!(s.seed_close(sym(i as u32), d, close(d, *up)));
        }
    }
    s
}

fn fill_all(s: &mut TrendStrategy, c: &mut RecCtx, px: impl Fn(&Order) -> i64) -> usize {
    let o: Vec<Order> = c.orders.drain(..).collect();
    for x in &o {
        let f = Fill::new(x.ts_ns + 1, x.sym, x.side, Price::from_raw(px(x)), x.qty, x.client_oid)
            .with_attribution(10, FILL_ORIGIN_PAPER);
        s.on_fill(&f, c);
    }
    o.len()
}

#[test]
fn the_square_root_is_exact_below_and_never_above() {
    for v in [0u128, 1, 2, 3, 4, 15, 16, 17, 1 << 64, (1 << 64) - 1, 365 * 10u128.pow(18)] {
        let r = isqrt(v);
        assert!(r * r <= v && (r + 1) * (r + 1) > v, "{v}");
    }
}

#[test]
fn the_judgement_matches_floating_point() {
    let mut ring = [0i64; RING_DAYS];
    for d in DAY0 - 57..DAY0 {
        ring[d.rem_euclid(RING_DAYS as i64) as usize] = close(d, true);
    }
    let (sig, full) = judge(&ring, DAY0 - 1).unwrap();
    assert_eq!(sig, 4, "every look-back is up");
    let r: Vec<f64> = (0..28).map(|k| close(DAY0 - 1 - k, true) as f64 / close(DAY0 - 2 - k, true) as f64 - 1.0).collect();
    let m = r.iter().sum::<f64>() / 28.0;
    let vol = (r.iter().map(|x| (x - m) * (x - m)).sum::<f64>() / 27.0 * 365.0).sqrt();
    let want = 0.4 / vol / 30.0;
    assert!((full as f64 / 1e9 - want).abs() < 1e-7, "{full} {want}");
    ring[(DAY0 - 30).rem_euclid(RING_DAYS as i64) as usize] = 0;
    assert_eq!(judge(&ring, DAY0 - 1), None, "one missing close: no judgement");
}

#[test]
fn a_calm_coin_is_sized_on_the_volatility_floor() {
    let ring = [100_000_000_000i64; RING_DAYS];
    let (sig, full) = judge(&ring, DAY0 - 1).unwrap();
    assert_eq!(sig, 0, "flat is not a trend");
    assert_eq!(full, 66_666_666, "0.4 / 0.2 / 30");
}

#[test]
fn it_decides_once_after_the_delay_and_trades_on_the_next_tick() {
    let mut s = seeded(&[true, false]);
    let mut c = ctx();
    let px = close(DAY0 - 1, true) / 1_000;
    s.on_tick(&tick(0, at(DAY0, 1), px - 10, px + 10), &mut c);
    s.on_tick(&tick(1, at(DAY0, 1), px - 10, px + 10), &mut c);
    s.on_timer(at(DAY0, 899), &mut c);
    assert_eq!(s.trend_counters().decisions, 0, "the restart has not brought the table yet");
    s.on_tick(&tick(0, at(DAY0, 899), px - 10, px + 10), &mut c);
    s.on_tick(&tick(1, at(DAY0, 899), px - 10, px + 10), &mut c);
    s.on_timer(at(DAY0, 900), &mut c);
    assert_eq!(s.trend_counters().decisions, 1);
    assert_eq!((c.orders.len(), s.pending()), (0, 2), "orders leave on ticks");
    s.on_tick(&tick(0, at(DAY0, 901), px - 10, px + 10), &mut c);
    s.on_tick(&tick(1, at(DAY0, 901), px - 10, px + 10), &mut c);
    assert_eq!(c.orders.len(), 2);
    assert_eq!((c.orders[0].side, c.orders[1].side), (Side::Bid, Side::Ask));
    assert!(c.orders[0].px.raw() > px + 10 && c.orders[1].px.raw() < px - 10, "the limit is past the touch");
    // No second order while the first is in flight.
    s.on_tick(&tick(0, at(DAY0, 902), px - 10, px + 10), &mut c);
    assert_eq!(c.orders.len(), 2);
    fill_all(&mut s, &mut c, |_| px);
    assert_eq!(s.pending(), 0);
    let k = s.trend_counters();
    assert_eq!((k.positions, k.fills), (2, 2));
    assert_eq!(k.fees_usd_1e6, k.traded_usd_1e6 / 2_000, "5 bps");
    assert_eq!(k.equity_1e6, 10_000_000_000 - k.fees_usd_1e6, "bought and sold at the mark");
    // The same day never decides again, and the next day only past the delay.
    s.on_timer(at(DAY0, 80_000), &mut c);
    s.on_timer(at(DAY0 + 1, 100), &mut c);
    assert_eq!(s.trend_counters().decisions, 1);
    s.on_timer(at(DAY0 + 1, 900), &mut c);
    assert_eq!(s.trend_counters().decisions, 2);
}

#[test]
fn a_restart_does_not_decide_the_day_twice() {
    let mut s = seeded(&[true]);
    s.restore_account(&TrendAccount { cash_1e6: 9_000_000_000, peak_1e6: 9_500_000_000, decided_day: DAY0, stopped: false });
    let mut c = ctx();
    s.on_tick(&tick(0, at(DAY0, 5_000), 1_000_000, 1_000_100), &mut c);
    s.on_timer(at(DAY0, 9_000), &mut c);
    assert_eq!(s.trend_counters().decisions, 0);
    // A boot late in a day that was missed decides once quotes have settled.
    let mut s = seeded(&[true]);
    s.on_tick(&tick(0, at(DAY0, 50_000), 1_000_000, 1_000_100), &mut c);
    s.on_timer(at(DAY0, 50_059), &mut c);
    assert_eq!(s.trend_counters().decisions, 0);
    s.on_timer(at(DAY0, 50_060), &mut c);
    assert_eq!(s.trend_counters().decisions, 1);
}

fn with_position(qty: i64, px: i64, ups: &[bool]) -> TrendStrategy {
    let mut s = seeded(ups);
    s.restore_account(&TrendAccount { cash_1e6: 10_000_000_000, peak_1e6: 10_000_000_000, decided_day: DAY0 - 1, stopped: false });
    s.restore_position(&TrendPositionView { sym: sym(0), qty_1e6: qty, mark_1e6: px, ..Default::default() }).unwrap();
    s
}

fn decide(s: &mut TrendStrategy, c: &mut RecCtx, px: i64) {
    s.on_tick(&tick(0, at(DAY0, 899), px, px), c);
    s.on_timer(at(DAY0, 959), c);
    s.on_tick(&tick(0, at(DAY0, 960), px, px), c);
}

#[test]
fn a_missing_close_or_price_holds_the_position() {
    let px = 100_000_000;
    let mut s = with_position(1_000_000, px, &[true]);
    s.st.coins[0].closes[(DAY0 - 40).rem_euclid(RING_DAYS as i64) as usize] = 0;
    let mut c = ctx();
    decide(&mut s, &mut c, px);
    assert_eq!(s.trend_counters().held_no_history, 1);
    assert!(c.orders.is_empty(), "a hole in the history never sells");
    let mut s = with_position(1_000_000, px, &[true]);
    s.on_timer(at(DAY0, 0), &mut c);
    s.on_timer(at(DAY0, 960), &mut c);
    assert_eq!((s.trend_counters().decisions, s.trend_counters().held_no_price), (1, 1));
    // A stale tick is no price.
    let mut t = tick(0, at(DAY0, 961), px, px);
    t.flags |= TICK_FLAG_STALE;
    s.on_tick(&t, &mut c);
    assert_eq!(s.pending(), 0);
}

#[test]
fn a_coin_that_left_the_table_is_closed_even_under_the_minimum() {
    let px = 100_000_000;
    let mut rows = [row(0)];
    rows[0].member = false;
    let mut s = strat(&rows);
    s.restore_account(&TrendAccount { cash_1e6: 10_000_000_000, peak_1e6: 10_000_000_000, decided_day: DAY0 - 1, stopped: false });
    s.restore_position(&TrendPositionView { sym: sym(0), qty_1e6: -2_000, mark_1e6: px, ..Default::default() }).unwrap();
    let mut c = ctx();
    decide(&mut s, &mut c, px);
    assert_eq!(c.orders.len(), 1, "20 cents, below the 5 USD minimum, and still closed");
    assert_eq!((c.orders[0].side, c.orders[0].qty.raw()), (Side::Bid, 2_000));
    fill_all(&mut s, &mut c, |_| px);
    assert_eq!((s.trend_counters().positions, s.pending()), (0, 0));
}

#[test]
fn a_position_inside_the_band_stands() {
    let mut s = seeded(&[true]);
    let mut c = ctx();
    let px = close(DAY0 - 1, true) / 1_000;
    decide(&mut s, &mut c, px);
    fill_all(&mut s, &mut c, |_| px);
    let q = s.st.coins[0].qty_1e6;
    // Next day the price is 5 % higher: the weight drifted less than a quarter.
    s.seed_close(sym(0), DAY0, close(DAY0, true));
    let px = px * 105 / 100;
    s.on_tick(&tick(0, at(DAY0 + 1, 899), px, px), &mut c);
    s.on_timer(at(DAY0 + 1, 900), &mut c);
    s.on_tick(&tick(0, at(DAY0 + 1, 901), px, px), &mut c);
    assert_eq!(s.trend_counters().decisions, 2);
    assert!(c.orders.is_empty());
    assert_eq!(s.st.coins[0].qty_1e6, q);
}

#[test]
fn an_order_that_never_fills_is_tried_five_times() {
    let mut s = seeded(&[true]);
    let mut c = ctx();
    let px = close(DAY0 - 1, true) / 1_000;
    decide(&mut s, &mut c, px);
    let mut t = 960;
    for _ in 0..10 {
        t += 8;
        s.on_tick(&tick(0, at(DAY0, t), px, px), &mut c);
    }
    assert_eq!(c.orders.len(), MAX_TRIES as usize);
    let k = s.trend_counters();
    assert_eq!((k.unfilled, k.gave_up, k.positions), (5, 1, 0));
    assert_eq!(s.pending(), 0);
}

#[test]
fn a_refused_submit_does_not_use_up_a_try() {
    let mut s = seeded(&[true]);
    let mut c = ctx();
    c.refuse = true;
    let px = close(DAY0 - 1, true) / 1_000;
    decide(&mut s, &mut c, px);
    assert_eq!((s.orders_dropped(), s.orders_emitted(), s.pending()), (1, 0, 1));
    // Asked again a second later, not on every tick.
    let last = at(DAY0, 960);
    for ms in [1, 400, 999] {
        s.on_tick(&tick(0, last + ms * 1_000_000, px, px), &mut c);
    }
    assert_eq!(s.orders_dropped(), 1);
    c.refuse = false;
    s.on_tick(&tick(0, at(DAY0, 961), px, px), &mut c);
    assert_eq!(c.orders.len(), 1);
}

#[test]
fn a_partial_fill_asks_for_the_rest() {
    let mut s = seeded(&[true]);
    let mut c = ctx();
    let px = close(DAY0 - 1, true) / 1_000;
    decide(&mut s, &mut c, px);
    let o = c.orders.pop().unwrap();
    let part = Fill::new(1, o.sym, o.side, Price::from_raw(px), Qty::from_raw(o.qty.raw() - 1_000), 1);
    s.on_fill(&part, &mut c);
    assert_eq!(s.pending(), 1);
    s.on_tick(&tick(0, at(DAY0, 970), px, px), &mut c);
    assert_eq!(c.orders[0].qty.raw(), 1_000);
}

#[test]
fn funding_is_booked_when_the_payment_time_moves_on() {
    let px = 100_000_000;
    let mut s = with_position(-5_000_000, px, &[true]);
    let mut c = ctx();
    let ev = |v0, v1| ChannelEvent::new(1, VenueId::Binance, ChannelId::Funding, sym(0), 0, 0, v0, v1);
    s.on_venue_event(&ev(100_000, 1_000), &mut c);
    s.on_venue_event(&ev(200_000, 1_000), &mut c);
    assert_eq!(s.trend_counters().funding_prints, 0);
    s.on_venue_event(&ev(50_000, 2_000), &mut c);
    let k = s.trend_counters();
    assert_eq!((k.funding_prints, k.funding_usd_1e6), (1, 100_000), "a short of 500 USD receives 2 bps");
    assert_eq!(s.account().cash_1e6, 10_000_100_000);
    // The mark channel and other coins do nothing.
    s.on_venue_event(&ChannelEvent::new(1, VenueId::Binance, ChannelId::Mark, sym(0), 0, 0, 1, 9_000), &mut c);
    s.on_venue_event(&ChannelEvent::new(1, VenueId::Binance, ChannelId::Funding, sym(9), 0, 0, 1, 9_000), &mut c);
    assert_eq!(s.trend_counters().funding_prints, 1);
}

#[test]
fn a_fall_of_a_quarter_closes_everything_for_good() {
    let px = 100_000_000;
    let mut s = with_position(1_000_000, px, &[true]);
    s.restore_account(&TrendAccount { cash_1e6: 7_300_000_000, peak_1e6: 10_000_000_000, decided_day: DAY0 - 1, stopped: false });
    let mut c = ctx();
    decide(&mut s, &mut c, px);
    assert!(s.account().stopped);
    assert_eq!((c.orders[0].side, c.orders[0].qty.raw()), (Side::Ask, 1_000_000));
    fill_all(&mut s, &mut c, |_| px);
    s.seed_close(sym(0), DAY0, close(DAY0, true));
    s.on_tick(&tick(0, at(DAY0 + 1, 1), px, px), &mut c);
    s.on_timer(at(DAY0 + 1, 900), &mut c);
    assert_eq!((s.pending(), s.trend_counters().decisions), (0, 2), "stopped stays stopped");
}

#[test]
fn the_gross_cap_refuses_what_would_pass_it() {
    let mut p = params();
    p.max_gross_usd_1e6 = 50_000_000;
    let mut s = TrendStrategy::new();
    s.configure(WallAnchor::new(0, 0), &p, &[row(0)]).unwrap();
    for d in DAY0 - 57..DAY0 {
        s.seed_close(sym(0), d, close(d, true));
    }
    let mut c = ctx();
    decide(&mut s, &mut c, close(DAY0 - 1, true) / 1_000);
    assert_eq!((c.orders.len(), s.trend_counters().caps_rejected), (0, 1));
}

#[test]
fn a_gone_perp_is_booked_out_ten_percent_against_us() {
    let mut s = strat(&[row(0)]);
    s.write_off(1_000_000, 100_000_000);
    assert_eq!(s.account().cash_1e6, 10_090_000_000);
    s.write_off(-1_000_000, 100_000_000);
    assert_eq!(s.account().cash_1e6, 9_980_000_000);
    assert_eq!(s.trend_counters().written_off, 2);
}

#[test]
fn malformed_boots_are_refused_whole() {
    let mut s = TrendStrategy::new();
    let a = WallAnchor::new(0, 0);
    let bad = |f: fn(&mut TrendParams)| {
        let mut p = params();
        f(&mut p);
        p
    };
    for p in [
        bad(|p| p.capital_usd_1e6 = 0),
        bad(|p| p.max_gross_usd_1e6 = strategy_core::CAPS_BASE.table_usd_1e6 + 1),
        bad(|p| p.ttl_ns = 0),
        bad(|p| p.decide_after_ns = DAY_NS),
        bad(|p| p.slip_1e9 = -1),
        bad(|p| p.fee_1e9 = 10_000_001),
    ] {
        assert!(s.configure(a, &p, &[row(0)]).is_err());
    }
    let many: Vec<TrendRow> = (0..31).map(row).collect();
    assert!(s.configure(a, &params(), &many).is_err(), "31 members");
    assert!(s.configure(a, &params(), &[row(0), row(0)]).is_err(), "a coin twice");
    assert!(s.configure(a, &params(), &[]).is_err());
    let mut z = row(0);
    z.lot_1e6 = 0;
    assert!(s.configure(a, &params(), &[z]).is_err());
    assert!(!s.is_configured() && s.on_start(&mut ctx()).is_err());
    assert_eq!(s.timer_period_ns(), u64::MAX);
    s.configure(a, &params(), &[row(0)]).unwrap();
    assert!(s.restore_position(&TrendPositionView { sym: sym(7), qty_1e6: 1, mark_1e6: 1, ..Default::default() }).is_err());
    assert!(!s.seed_close(sym(7), DAY0, 1) && !s.seed_close(sym(0), DAY0, 0));
    assert_eq!(s.trend_counters().seed_dropped, 2);
}

#[test]
fn the_ring_forgets_and_refuses_old_days() {
    let mut s = strat(&[row(0)]);
    assert!(s.seed_close(sym(0), DAY0, 5));
    assert!(s.seed_close(sym(0), DAY0 - 63, 6));
    assert!(!s.seed_close(sym(0), DAY0 - 64, 7), "older than the ring");
    assert!(s.seed_close(sym(0), DAY0 + 2, 8));
    let at = |s: &TrendStrategy, d: i64| s.st.coins[0].closes[d.rem_euclid(RING_DAYS as i64) as usize];
    assert_eq!((at(&s, DAY0), at(&s, DAY0 + 1), at(&s, DAY0 + 2)), (5, 0, 8), "a skipped day reads as missing");
    assert!(s.seed_close(sym(0), DAY0 + 500, 9));
    assert_eq!(s.st.coins[0].closes.iter().filter(|x| **x != 0).count(), 1);
}

/// The machine started today, after 00:00 UTC: its monotonic clock cannot name the
/// day's open. The decision still comes, and the day's own close is still taken.
#[test]
fn a_machine_started_today_decides_and_keeps_its_close() {
    let mut s = TrendStrategy::new();
    let boot = 50_000u64;
    s.configure(WallAnchor::new(5 * S, at(DAY0, boot)), &params(), &[row(0)]).unwrap();
    for d in DAY0 - 57..DAY0 {
        assert!(s.seed_close(sym(0), d, close(d, true)));
    }
    let mut c = ctx();
    let px = close(DAY0 - 1, true) / 1_000;
    s.on_tick(&tick(0, 5 * S, px, px), &mut c);
    s.on_timer(6 * S, &mut c);
    s.on_tick(&tick(0, 65 * S, px, px), &mut c);
    assert_eq!(s.trend_counters().decisions, 0);
    s.on_timer(66 * S, &mut c);
    assert_eq!(s.trend_counters().decisions, 1);
    let midnight = 5 * S + (86_400 - boot) * S;
    s.on_tick(&tick(0, midnight - 60 * S, px, px), &mut c);
    s.on_timer(midnight, &mut c);
    assert_eq!(s.st.coins[0].closes[(DAY0 as usize) % RING_DAYS], px * 1_000);
    s.on_timer(midnight + 899 * S, &mut c);
    assert_eq!(s.trend_counters().decisions, 1);
    s.on_timer(midnight + 900 * S, &mut c);
    assert_eq!(s.trend_counters().decisions, 2);
}

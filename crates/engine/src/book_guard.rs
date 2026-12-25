// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Anton (darkcite)

//! # The book guard — two limits over every strategy together
//!
//! Each member and each live slot has its own caps; nothing added them up. The
//! guard does, for the whole engine, paper and armed alike:
//!
//! 1. **Gross**: long plus short notional of the netted book, plus what is
//!    already ordered and not yet filled, may not pass `max_gross`.
//! 2. **Day loss**: when the book has lost `max_day_loss` since 00:00 UTC, no
//!    order may grow a position until the next UTC day.
//!
//! **An order that shrinks the netted position of its instrument always
//! passes**, and a cancel is never asked: the guard can stop risk from growing,
//! never from being taken off. It sends nothing itself.
//!
//! "Shrinks" is judged against the filled position: several orders out that each
//! shrink it may together pass zero. What they then hold counts, and growth
//! stops there. One order that turns a position over to a larger one the other
//! way is growth, and is refused whole.
//!
//! ## What it counts
//!
//! Positions come from the fills the engine dispatches, plus what a restarted
//! member still held ([`BookGuard::seed`]); marks are mid prices of fresh ticks.
//! Profit is before fees and funding. Instruments whose size times price is not
//! US dollars (options quoted in coins, contracts with a face value) are named at
//! boot ([`BookGuard::exclude`]): their orders pass and are counted, not judged.
//!
//! ## Doctrine
//!
//! Off unless configured: the engine holds an `Option`, one predictable branch
//! per order and per tick. On: one hash probe per tick, a pass over at most
//! [`GUARD_SYMS`] rows per growing order. Fixed arrays, one boot-time box, no
//! allocation after it. A full table refuses growth instead of guessing.

use core_types::{
    CancelReq, Fill, Order, OrderEvent, Side, SymbolId, Tick, ORDER_EVENT_CANCELED,
    ORDER_EVENT_FILLED, ORDER_EVENT_REJECTED, SYMBOL_ID_NONE,
};

/// Instruments with a position or an open order at one time.
pub const GUARD_SYMS: usize = 256;
/// Growing orders not yet filled or gone.
pub const GUARD_OPEN: usize = 256;
/// Instruments the guard may be told not to judge.
pub const GUARD_EXCLUDED: usize = 1024;
const MAP: usize = 1024;
const NONE: usize = usize::MAX;
/// An order counts as gone this long after its time to live.
const GONE_NS: u64 = 2_000_000_000;
const DAY_MS: u64 = 86_400_000;

/// The two limits, USD ×1e6, both positive.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct BookLimits {
    /// Most gross notional.
    pub max_gross_1e6: i64,
    /// Loss of a UTC day that stops growth.
    pub max_day_loss_1e6: i64,
}

/// What the guard says of itself (`/state.book`, `engine_book_*`, the state
/// file).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct BookGuardView {
    /// `1` = configured.
    pub on: u64,
    /// `1` = the day-loss stop holds.
    pub stopped: u64,
    /// UTC day the numbers belong to, days since the epoch.
    pub day: i64,
    /// Profit of that day before fees and funding, USD ×1e6.
    pub day_pnl_1e6: i64,
    /// Gross notional at the last marks, USD ×1e6.
    pub gross_1e6: i64,
    /// Ordered and not yet filled, USD ×1e6.
    pub open_1e6: i64,
    /// The limits, USD ×1e6.
    pub max_gross_1e6: i64,
    /// See [`Self::max_gross_1e6`].
    pub max_day_loss_1e6: i64,
    /// Orders refused by the gross limit (a full table included).
    pub refused_gross: u64,
    /// Orders refused by the day-loss stop.
    pub refused_loss: u64,
    /// Orders on instruments the guard does not judge.
    pub outside: u64,
    /// Times the day-loss stop fired in this process.
    pub stops: u64,
}

#[derive(Copy, Clone)]
#[repr(C)]
struct Row {
    qty_1e6: i64,
    mark_1e6: i64,
    sym: SymbolId,
    /// Seeded and not yet marked: its value enters at the first mark.
    unpriced: bool,
}

/// A growing order the guard let through.
#[derive(Copy, Clone)]
#[repr(C)]
pub struct Open {
    left_1e6: i64,
    oid: u64,
    gone_at: u64,
    sym: SymbolId,
    slot: u8,
    side: Side,
}

/// The guard. Built once at boot, boxed by the engine.
#[repr(C, align(64))]
pub struct BookGuard {
    rows: [Row; GUARD_SYMS],
    open: [Open; GUARD_OPEN],
    map_sym: [SymbolId; MAP],
    map_idx: [u16; MAP],
    excluded: [SymbolId; GUARD_EXCLUDED],
    n_rows: usize,
    n_open: usize,
    n_excluded: usize,
    limits: BookLimits,
    /// Cash side of every fill and seed, USD ×1e6.
    cash_1e6: i64,
    /// Profit at the start of the day, less what the day had made before this
    /// boot.
    base_1e6: i64,
    view: BookGuardView,
    /// Moves when the persisted part does.
    epoch: u64,
}

#[inline(always)]
const fn home(sym: SymbolId) -> usize {
    ((sym as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 54) as usize & (MAP - 1)
}

#[inline(always)]
const fn usd(qty_1e6: i64, px_1e6: i64) -> i64 {
    let v = qty_1e6 as i128 * px_1e6 as i128 / 1_000_000;
    if v > i64::MAX as i128 {
        i64::MAX
    } else if v < i64::MIN as i128 + 1 {
        i64::MIN + 1
    } else {
        v as i64
    }
}

impl BookGuard {
    /// Boot. `day`, `day_pnl_1e6` and `stopped` are the state file's when it was
    /// written on this UTC day, zeros otherwise.
    #[must_use]
    pub fn new(limits: BookLimits, day: i64, day_pnl_1e6: i64, stopped: bool) -> Box<Self> {
        debug_assert!(limits.max_gross_1e6 > 0 && limits.max_day_loss_1e6 > 0);
        Box::new(Self {
            rows: [Row { qty_1e6: 0, mark_1e6: 0, sym: SYMBOL_ID_NONE, unpriced: false }; GUARD_SYMS],
            open: [Open { left_1e6: 0, oid: 0, gone_at: 0, sym: SYMBOL_ID_NONE, slot: 0, side: Side::Bid }; GUARD_OPEN],
            map_sym: [SYMBOL_ID_NONE; MAP],
            map_idx: [0; MAP],
            excluded: [SYMBOL_ID_NONE; GUARD_EXCLUDED],
            n_rows: 0,
            n_open: 0,
            n_excluded: 0,
            limits,
            cash_1e6: 0,
            base_1e6: -day_pnl_1e6,
            view: BookGuardView {
                on: 1,
                stopped: stopped as u64,
                day,
                day_pnl_1e6,
                max_gross_1e6: limits.max_gross_1e6,
                max_day_loss_1e6: limits.max_day_loss_1e6,
                ..BookGuardView::default()
            },
            epoch: 0,
        })
    }

    /// Boot: do not judge `sym`. `false` = the table is full.
    pub fn exclude(&mut self, sym: SymbolId) -> bool {
        if self.n_excluded == GUARD_EXCLUDED {
            return false;
        }
        self.excluded[self.n_excluded] = sym;
        self.n_excluded += 1;
        // Sorted, for the probe in `judged`.
        self.excluded[..self.n_excluded].sort_unstable();
        true
    }

    /// Boot: a position a restarted member still holds. Its value enters at the
    /// first mark, so yesterday's profit on it is not today's. `false` = the
    /// table is full.
    pub fn seed(&mut self, sym: SymbolId, qty_1e6: i64) -> bool {
        if !self.judged(sym) || qty_1e6 == 0 {
            return true;
        }
        let i = self.row(sym);
        if i == NONE {
            return false;
        }
        self.rows[i].qty_1e6 += qty_1e6;
        self.rows[i].unpriced = true;
        true
    }

    /// The numbers as of the last [`Self::poll`] or refusal.
    #[inline]
    #[must_use]
    pub const fn view(&self) -> &BookGuardView {
        &self.view
    }

    /// Moves with the day, the stop, and (once a minute at most, the caller's
    /// cadence) the day's profit.
    #[inline]
    #[must_use]
    pub const fn epoch(&self) -> u64 {
        self.epoch
    }

    #[inline]
    fn judged(&self, sym: SymbolId) -> bool {
        self.n_excluded == 0 || self.excluded[..self.n_excluded].binary_search(&sym).is_err()
    }

    #[inline(always)]
    fn find(&self, sym: SymbolId) -> usize {
        let mut h = home(sym);
        loop {
            let v = self.map_sym[h];
            if v == sym {
                return self.map_idx[h] as usize;
            }
            if v == SYMBOL_ID_NONE {
                return NONE;
            }
            h = (h + 1) & (MAP - 1);
        }
    }

    /// The row of `sym`, made if it is new; [`NONE`] when the table is full of
    /// live positions.
    fn row(&mut self, sym: SymbolId) -> usize {
        let i = self.find(sym);
        if i != NONE {
            return i;
        }
        if self.n_rows == GUARD_SYMS && !self.sweep() {
            return NONE;
        }
        let i = self.n_rows;
        self.rows[i] = Row { qty_1e6: 0, mark_1e6: 0, sym, unpriced: false };
        self.n_rows += 1;
        self.map_put(sym, i as u16);
        i
    }

    fn map_put(&mut self, sym: SymbolId, i: u16) {
        let mut h = home(sym);
        while self.map_sym[h] != SYMBOL_ID_NONE {
            h = (h + 1) & (MAP - 1);
        }
        self.map_sym[h] = sym;
        self.map_idx[h] = i;
    }

    /// Drop rows without a position or an open order. Rolling markets bring a
    /// new instrument every few minutes; this runs once per table of them.
    #[cold]
    #[inline(never)]
    fn sweep(&mut self) -> bool {
        let (mut k, mut i) = (0, 0);
        while i < self.n_rows {
            let r = self.rows[i];
            if r.qty_1e6 != 0 || self.open[..self.n_open].iter().any(|o| o.sym == r.sym) {
                self.rows[k] = r;
                k += 1;
            }
            i += 1;
        }
        let freed = k < self.n_rows;
        self.n_rows = k;
        self.map_sym = [SYMBOL_ID_NONE; MAP];
        let mut i = 0;
        while i < k {
            self.map_put(self.rows[i].sym, i as u16);
            i += 1;
        }
        freed
    }

    #[inline]
    fn drop_open(&mut self, i: usize) {
        self.n_open -= 1;
        self.open[i] = self.open[self.n_open];
    }

    fn expire(&mut self, now: u64) {
        let mut i = 0;
        while i < self.n_open {
            if now > self.open[i].gone_at {
                self.drop_open(i);
            } else {
                i += 1;
            }
        }
    }

    /// `(profit since the epoch of this process, gross)`.
    fn worth(&self) -> (i64, i64) {
        let (mut pnl, mut gross, mut i) = (self.cash_1e6, 0i64, 0);
        while i < self.n_rows {
            let r = &self.rows[i];
            let v = usd(r.qty_1e6, r.mark_1e6);
            if !r.unpriced {
                pnl = pnl.saturating_add(v);
            }
            gross = gross.saturating_add(v.abs());
            i += 1;
        }
        (pnl, gross)
    }

    fn open_usd(&self) -> i64 {
        let (mut s, mut i) = (0i64, 0);
        while i < self.n_open {
            s = s.saturating_add(self.open[i].left_1e6);
            i += 1;
        }
        s
    }

    /// Refresh the numbers and trip the stop. Returns the gross and the open
    /// notional.
    fn measure(&mut self) -> (i64, i64) {
        let (pnl, gross) = self.worth();
        let open = self.open_usd();
        let v = &mut self.view;
        v.day_pnl_1e6 = pnl.saturating_sub(self.base_1e6);
        v.gross_1e6 = gross;
        v.open_1e6 = open;
        if v.stopped == 0 && v.day_pnl_1e6 <= -self.limits.max_day_loss_1e6 {
            v.stopped = 1;
            v.stops += 1;
            self.epoch += 1;
        }
        (gross, open)
    }

    /// Once a second from the engine loop, with the wall clock in ms.
    pub fn poll(&mut self, now_ns: u64, wall_ms: u64) {
        self.expire(now_ns);
        self.measure();
        let day = (wall_ms / DAY_MS) as i64;
        if day > self.view.day {
            self.base_1e6 += self.view.day_pnl_1e6;
            self.view.day = day;
            self.view.day_pnl_1e6 = 0;
            self.view.stopped = 0;
            self.epoch += 1;
        }
    }

    /// The day's profit is worth writing again (the caller's minute).
    pub fn touch(&mut self) {
        self.epoch += 1;
    }

    /// May this order go out? A growing order that may is remembered until it
    /// fills, ends or outlives its time.
    pub fn admit(&mut self, o: &Order) -> bool {
        if !self.judged(o.sym) {
            self.view.outside += 1;
            return true;
        }
        let i = self.row(o.sym);
        let (have, q) = (if i == NONE { 0 } else { self.rows[i].qty_1e6 }, o.qty.raw());
        let after = if o.side == Side::Bid { have.saturating_add(q) } else { have.saturating_sub(q) };
        let grows = after.saturating_abs().saturating_sub(have.saturating_abs());
        if grows <= 0 {
            return true;
        }
        self.expire(o.ts_ns);
        let (gross, open) = self.measure();
        if self.view.stopped != 0 {
            self.view.refused_loss += 1;
            return false;
        }
        let more = usd(grows, o.px.raw());
        if i == NONE || self.n_open == GUARD_OPEN || gross.saturating_add(open).saturating_add(more) > self.limits.max_gross_1e6 {
            self.view.refused_gross += 1;
            return false;
        }
        self.open[self.n_open] = Open {
            left_1e6: more,
            oid: o.client_oid,
            gone_at: if o.ttl_ns == 0 { u64::MAX } else { o.ts_ns.saturating_add(o.ttl_ns).saturating_add(GONE_NS) },
            sym: o.sym,
            slot: o.strategy_id,
            side: o.side,
        };
        self.n_open += 1;
        true
    }

    /// Take back what [`Self::admit`] remembered of one order.
    pub fn take(&mut self, slot: u8, oid: u64) -> Option<Open> {
        let mut i = 0;
        while i < self.n_open {
            let o = self.open[i];
            if o.slot == slot && o.oid == oid {
                self.drop_open(i);
                return Some(o);
            }
            i += 1;
        }
        None
    }

    /// Undo [`Self::take`]. Room is certain: nothing was added since.
    pub fn put_back(&mut self, o: Option<Open>) {
        if let Some(o) = o {
            debug_assert!(self.n_open < GUARD_OPEN);
            if self.n_open < GUARD_OPEN {
                self.open[self.n_open] = o;
                self.n_open += 1;
            }
        }
    }

    /// The dispatcher refused an order [`Self::admit`] let through, or it is
    /// gone.
    #[inline]
    pub fn forget(&mut self, slot: u8, oid: u64) {
        let _ = self.take(slot, oid);
    }

    /// A cancel the dispatcher took.
    #[inline]
    pub fn on_cancel(&mut self, r: &CancelReq) {
        self.forget(r.strategy_id, r.client_oid);
    }

    /// An order's end.
    #[inline]
    pub fn on_order_event(&mut self, e: &OrderEvent) {
        if matches!(e.kind, ORDER_EVENT_CANCELED | ORDER_EVENT_REJECTED | ORDER_EVENT_FILLED) {
            self.forget(e.strategy_id, e.client_oid);
        }
    }

    /// Mark an instrument the book knows. A miss is one probe.
    #[inline(always)]
    pub fn on_tick(&mut self, t: &Tick) {
        let i = self.find(t.sym);
        if i == NONE {
            return;
        }
        let (bid, ask) = (t.bid_px.raw(), t.ask_px.raw());
        if t.is_stale() || bid <= 0 || ask < bid {
            return;
        }
        let r = &mut self.rows[i];
        r.mark_1e6 = (bid + ask) >> 1;
        if r.unpriced {
            r.unpriced = false;
            self.cash_1e6 = self.cash_1e6.saturating_sub(usd(r.qty_1e6, r.mark_1e6));
        }
    }

    /// Book a fill: paper, venue, settlement and adopted alike.
    pub fn on_fill(&mut self, f: &Fill) {
        if !self.judged(f.sym) {
            return;
        }
        let i = self.row(f.sym);
        if i == NONE {
            // Nothing can be booked: refuse growth until the next boot.
            self.view.refused_gross += 1;
            return;
        }
        let (px, q) = (f.px.raw(), f.qty.raw());
        let v = usd(q, px);
        let r = &mut self.rows[i];
        if r.unpriced {
            r.unpriced = false;
            self.cash_1e6 = self.cash_1e6.saturating_sub(usd(r.qty_1e6, px));
        }
        if f.side == Side::Bid {
            r.qty_1e6 = r.qty_1e6.saturating_add(q);
            self.cash_1e6 = self.cash_1e6.saturating_sub(v);
        } else {
            r.qty_1e6 = r.qty_1e6.saturating_sub(q);
            self.cash_1e6 = self.cash_1e6.saturating_add(v);
        }
        if r.mark_1e6 == 0 || f.is_settlement() {
            r.mark_1e6 = px;
        }
        // The oldest growing order of that slot, instrument and side shrinks.
        let mut k = 0;
        while k < self.n_open {
            let o = &mut self.open[k];
            if o.sym == f.sym && o.side == f.side && (o.slot == f.strategy_id || f.strategy_id == core_types::STRATEGY_ID_NONE) {
                o.left_1e6 -= v;
                if o.left_1e6 <= 0 {
                    self.drop_open(k);
                }
                break;
            }
            k += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use core_types::{make_symbol_id, Price, Qty, VenueId, FILL_FLAG_SETTLEMENT, FILL_ORIGIN_PAPER};

    use super::*;

    const A: SymbolId = make_symbol_id(VenueId::Binance, 1);
    const B: SymbolId = make_symbol_id(VenueId::Hyperliquid, 2);
    const S: u64 = 1_000_000_000;
    const DAY: i64 = 20_000;

    fn guard(gross: i64, loss: i64) -> Box<BookGuard> {
        BookGuard::new(BookLimits { max_gross_1e6: gross * 1_000_000, max_day_loss_1e6: loss * 1_000_000 }, DAY, 0, false)
    }

    fn order(slot: u8, sym: SymbolId, side: Side, qty: i64, px: i64, oid: u64, ts: u64) -> Order {
        let mut o = Order::new(ts, VenueId::Binance, sym, side, 1, Price::from_raw(px * 1_000_000), Qty::from_raw(qty * 1_000_000), oid).with_ttl_ns(5 * S);
        o.strategy_id = slot;
        o
    }

    fn fill(slot: u8, sym: SymbolId, side: Side, qty: i64, px: i64) -> Fill {
        Fill::new(1, sym, side, Price::from_raw(px * 1_000_000), Qty::from_raw(qty * 1_000_000), 1).with_attribution(slot, FILL_ORIGIN_PAPER)
    }

    fn tick(sym: SymbolId, px: i64) -> Tick {
        let p = Price::from_raw(px * 1_000_000);
        Tick::new(1, VenueId::Binance, sym, 0, p, Qty::from_raw(1), p, Qty::from_raw(1))
    }

    #[test]
    fn two_strategies_share_one_gross_limit() {
        let mut g = guard(1_000, 500);
        assert!(g.admit(&order(1, A, Side::Bid, 6, 100, 1, 0)));
        // Ordered and not filled already counts.
        assert!(!g.admit(&order(2, B, Side::Ask, 5, 100, 1, 0)));
        g.on_fill(&fill(1, A, Side::Bid, 6, 100));
        assert!(g.admit(&order(2, B, Side::Ask, 4, 100, 2, 0)));
        g.on_fill(&fill(2, B, Side::Ask, 4, 100));
        g.poll(0, DAY as u64 * DAY_MS);
        assert_eq!((g.view().gross_1e6, g.view().open_1e6), (1_000_000_000, 0));
        assert!(!g.admit(&order(1, A, Side::Bid, 1, 100, 3, 0)));
        assert_eq!(g.view().refused_gross, 2);
    }

    #[test]
    fn what_shrinks_the_book_always_passes() {
        let mut g = guard(1_000, 100);
        g.on_fill(&fill(1, A, Side::Bid, 10, 100));
        g.on_tick(&tick(A, 50));
        g.poll(0, DAY as u64 * DAY_MS);
        assert_eq!((g.view().stopped, g.view().day_pnl_1e6), (1, -500_000_000));
        assert!(g.admit(&order(1, A, Side::Ask, 10, 50, 1, 0)), "out");
        assert!(g.admit(&order(2, A, Side::Ask, 20, 50, 1, 0)), "through zero to the same size is no growth");
        assert!(!g.admit(&order(2, A, Side::Ask, 21, 50, 1, 0)), "one more is");
        assert!(!g.admit(&order(2, B, Side::Bid, 1, 1, 1, 0)));
        assert_eq!(g.view().refused_loss, 2);
    }

    #[test]
    fn the_stop_ends_with_the_utc_day() {
        let mut g = guard(10_000, 100);
        g.on_fill(&fill(1, A, Side::Bid, 10, 100));
        g.on_tick(&tick(A, 80));
        assert!(!g.admit(&order(1, A, Side::Bid, 1, 80, 1, 0)), "judged at the order, not a second later");
        let e = g.epoch();
        g.poll(0, (DAY as u64 + 1) * DAY_MS);
        assert_eq!((g.view().stopped, g.view().day, g.view().day_pnl_1e6), (0, DAY + 1, 0));
        assert!(g.epoch() > e && g.admit(&order(1, A, Side::Bid, 1, 80, 1, 0)));
        // The new day starts from its own prices.
        g.on_tick(&tick(A, 71));
        g.poll(0, (DAY as u64 + 1) * DAY_MS);
        assert_eq!(g.view().day_pnl_1e6, -90_000_000);
    }

    #[test]
    fn a_restart_keeps_the_day_and_does_not_book_old_profit() {
        let l = BookLimits { max_gross_1e6: 10_000_000_000, max_day_loss_1e6: 100_000_000 };
        let mut g = BookGuard::new(l, DAY, -60_000_000, false);
        assert!(g.seed(A, 10_000_000) && g.seed(B, 0));
        g.poll(0, DAY as u64 * DAY_MS);
        assert_eq!(g.view().day_pnl_1e6, -60_000_000);
        g.on_tick(&tick(A, 100));
        g.poll(0, DAY as u64 * DAY_MS);
        assert_eq!((g.view().day_pnl_1e6, g.view().gross_1e6), (-60_000_000, 1_000_000_000));
        g.on_tick(&tick(A, 96));
        g.poll(0, DAY as u64 * DAY_MS);
        assert_eq!((g.view().day_pnl_1e6, g.view().stopped), (-100_000_000, 1));
        let g = BookGuard::new(l, DAY, -100_000_000, true);
        assert_eq!(g.view().stopped, 1, "a restart does not lift the stop");
        // A seeded position that fills before its first tick enters at the fill.
        let mut g = BookGuard::new(l, DAY, 0, false);
        g.seed(A, 10_000_000);
        g.on_fill(&fill(1, A, Side::Ask, 10, 90));
        g.poll(0, DAY as u64 * DAY_MS);
        assert_eq!((g.view().day_pnl_1e6, g.view().gross_1e6), (0, 0));
    }

    #[test]
    fn open_orders_leave_by_cancel_event_refusal_or_age() {
        let mut g = guard(1_000, 100);
        let full = |oid, ts| order(3, A, Side::Bid, 10, 100, oid, ts);
        assert!(g.admit(&full(1, 0)) && !g.admit(&full(2, 0)));
        g.on_cancel(&CancelReq::of(&full(1, 0), 0));
        assert!(g.admit(&full(2, 0)));
        // A replacement is judged without what it replaces, and undone whole.
        let old = g.take(3, 2);
        assert!(old.is_some() && !g.admit(&order(3, A, Side::Bid, 11, 100, 9, 0)));
        g.put_back(old);
        assert!(!g.admit(&full(3, 0)));
        g.forget(3, 2);
        assert!(g.admit(&full(3, 0)));
        let e = |kind| OrderEvent::new(1, VenueId::Binance, A, 3, 3, kind, 0, 0);
        g.on_order_event(&e(core_types::ORDER_EVENT_RESTING));
        assert!(!g.admit(&full(4, 0)), "resting is still open");
        g.on_order_event(&e(ORDER_EVENT_REJECTED));
        assert!(g.admit(&full(4, 0)));
        assert!(!g.admit(&full(5, 7 * S)), "ttl 5 s and the 2 s after it");
        assert!(g.admit(&full(5, 7 * S + 1)));
        // An order without a time to live stays until something ends it.
        let mut o = full(6, 20 * S);
        o.ttl_ns = 0;
        assert!(g.admit(&o) && !g.admit(&full(7, u64::MAX - 10 * S)));
    }

    #[test]
    fn settlement_and_excluded_instruments() {
        let mut g = guard(1_000, 100);
        assert!(g.exclude(B));
        assert!(g.admit(&order(1, B, Side::Bid, 1_000, 1_000, 1, 0)));
        g.on_fill(&fill(1, B, Side::Bid, 1_000, 1_000));
        assert_eq!((g.view().outside, g.n_rows), (1, 0));
        g.on_fill(&fill(1, A, Side::Bid, 50, 1));
        g.on_fill(&fill(1, A, Side::Ask, 50, 0).with_flags(FILL_FLAG_SETTLEMENT));
        g.poll(0, DAY as u64 * DAY_MS);
        assert_eq!((g.view().gross_1e6, g.view().day_pnl_1e6), (0, -50_000_000));
    }

    #[test]
    fn flat_rows_make_room_and_a_table_of_positions_refuses_growth() {
        let mut g = guard(1_000_000, 1_000);
        let s = |i: u32| make_symbol_id(VenueId::Polymarket, i);
        for i in 0..1_000 {
            g.on_fill(&fill(1, s(i), Side::Bid, 1, 1));
            g.on_fill(&fill(1, s(i), Side::Ask, 1, 1));
        }
        for i in 0..GUARD_SYMS as u32 {
            g.on_fill(&fill(1, s(5_000 + i), Side::Bid, 1, 1));
        }
        assert_eq!(g.n_rows, GUARD_SYMS);
        assert!(!g.admit(&order(1, s(9_999), Side::Bid, 1, 1, 1, 0)));
        assert!(g.admit(&order(1, s(5_003), Side::Ask, 1, 1, 1, 0)), "and still lets positions out");
        assert_eq!(g.view().refused_gross, 1);
        for i in 0..GUARD_SYMS as u32 {
            assert_eq!(g.rows[g.find(s(5_000 + i))].qty_1e6, 1_000_000);
        }
    }
}

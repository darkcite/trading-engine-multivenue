// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Anton (darkcite)

//! # strategy-trend — multi-week trend on perps (slot 10, PAPER ONLY)
//!
//! Once a UTC day, for every coin of the booted table: the mean of the
//! signs of the last 7, 14, 28 and 56 days' returns, times a size that
//! shrinks with the coin's own volatility. A position moves only when the
//! target is more than a quarter of the coin's full size away. Nothing else
//! happens between two decisions.
//!
//! ## The rule is code, the account is configuration
//!
//! Every number of the rule is a constant below ([`LOOKBACKS`],
//! [`VOL_DAYS`], [`COINS`], [`VOL_TARGET_1E9`], [`VOL_FLOOR_1E9`],
//! [`WEIGHT_CAP_1E9`], [`BAND_DIV`], [`STOP_FALL_1E9`]): changing one makes
//! another rule. `trend.toml` carries only how the account runs
//! ([`TrendParams`]). WHICH coins is data: `trend-table.tsv`, rewritten
//! before each daily restart; `trend-seed.tsv` brings the official daily
//! closes; `trend-state.tsv` is the account. This crate takes the resolved
//! forms and never touches a file.
//!
//! ## Clock
//!
//! Days are UTC days through the boot [`WallAnchor`]. The decision of day
//! `D` uses closes up to `D − 1` and runs once, at the later of `D`'s open
//! plus `decide_after` (so the nightly restart has brought the new table and
//! closes) and [`SETTLE_NS`] after the first event of this boot (so quotes
//! are in). `decided_day` is persisted: a restart never decides twice, and
//! an engine that was down decides late instead of skipping the day.
//!
//! ## What a gap does
//!
//! A coin without all 57 closes, or without a price, is HELD and counted.
//! It is never read as "no signal": a missing seed must not sell the book. A
//! coin the table no longer names as a member has target zero and is closed.
//!
//! ## Orders and the account
//!
//! One IoC taker order per coin, priced at the coin's own next fresh tick
//! after the decision, at the touch plus `slip`. The account moves on FILLS
//! only: quantity, cash and fee. An order with no fill inside its time to
//! live plus [`FILL_GRACE_NS`] is tried again, [`MAX_TRIES`] times; what is
//! left waits for tomorrow's decision. Funding is booked from the venue's
//! own rate when its next-payment time moves on.
//!
//! ## Hot-path rules
//!
//! No allocation after [`TrendStrategy::new`] (one boot-time box). Integer
//! only: weights, returns and volatility ×1e9, USD and coins ×1e6. `on_tick`
//! is one hash probe, five stores and one compare; the daily decision is
//! `O(rows × 57)` off the tick path.

#![forbid(unsafe_op_in_unsafe_fn)]
#![deny(
    missing_docs,
    unused_imports,
    unused_must_use,
    unreachable_pub,
    clippy::missing_safety_doc,
    clippy::undocumented_unsafe_blocks
)]

use core_time::{BarClock, NsTs, WallAnchor};
use core_types::{
    symbol_venue_byte, ChannelEvent, ChannelId, Fill, Order, Price, Qty, Side, Signal, SymbolId,
    Tick, VenueId, SYMBOL_ID_NONE,
};
use strategy_core::{Ctx, Strategy, StrategyCounters, StrategyError};

pub use core_fill::ORDER_KIND_IOC;
/// The account and position views (defined in `strategy-core`, so the cli's
/// state writer and `/state` never name this crate).
pub use strategy_core::{TrendCounters, TrendPositionView};

// ---------------------------------------------------------------
// The rule
// ---------------------------------------------------------------

/// Look-backs of the signal, days.
pub const LOOKBACKS: [i64; 4] = [7, 14, 28, 56];
/// Daily returns behind the volatility.
pub const VOL_DAYS: i64 = 28;
/// Closes a decision needs: the longest look-back and its base day.
pub const CLOSES_NEEDED: i64 = LOOKBACKS[3] + 1;
/// Coins the capital is divided by, whatever the table holds.
pub const COINS: i64 = 30;
/// Yearly volatility each coin is sized to, before the division ×1e9.
pub const VOL_TARGET_1E9: i64 = 400_000_000;
/// The volatility used is never lower than this ×1e9.
pub const VOL_FLOOR_1E9: i64 = 200_000_000;
/// Most of the capital one coin may get ×1e9.
pub const WEIGHT_CAP_1E9: i64 = 100_000_000;
/// A position moves when it is more than full size / this away.
pub const BAND_DIV: i64 = 4;
/// Days in the year of the volatility.
const YEAR_DAYS: u128 = 365;
/// Fall from the account's peak that ends the run: everything is closed and
/// the member stays stopped until the operator resets the state ×1e9.
pub const STOP_FALL_1E9: i64 = 250_000_000;

// ---------------------------------------------------------------
// Capacities and constants
// ---------------------------------------------------------------

/// Table rows: the 30 members and the coins on their way out.
pub const TREND_MAX_SYMS: usize = 64;
/// Daily closes kept per coin (a power of two above [`CLOSES_NEEDED`]).
pub const RING_DAYS: usize = 64;
/// Open-addressed sym map slots.
const MAP_SLOTS: usize = 256;
/// One UTC day in ns.
pub const DAY_NS: u64 = 86_400_000_000_000;
/// Poll cadence of the roll and the decision.
pub const TREND_TIMER_NS: u64 = 1_000_000_000;
/// A refused order is asked again after this long.
const RETRY_NS: u64 = 1_000_000_000;
/// Quotes get this long after boot before a decision.
pub const SETTLE_NS: u64 = 60_000_000_000;
/// Added to an order's time to live before it counts as unfilled.
pub const FILL_GRACE_NS: u64 = 2_000_000_000;
/// A quote older than this does not price a decision.
pub const QUOTE_MAX_AGE_NS: u64 = 600_000_000_000;
/// Orders tried per coin and day.
pub const MAX_TRIES: u8 = 5;
const NO_DAY: i64 = i64::MIN;
const NO_SYM: usize = usize::MAX;

// ---------------------------------------------------------------
// Boot forms
// ---------------------------------------------------------------

/// `trend.toml`, resolved. POD.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct TrendParams {
    /// Capital of a NEW account, USD ×1e6 (an existing state file wins).
    pub capital_usd_1e6: i64,
    /// Most gross notional the book may reach, USD ×1e6.
    pub max_gross_usd_1e6: i64,
    /// Time to live of every IoC, ns.
    pub ttl_ns: u64,
    /// Limit offset past the touch, fraction ×1e9.
    pub slip_1e9: i64,
    /// Taker fee booked on each fill, fraction ×1e9.
    pub fee_1e9: i64,
    /// Delay of the decision after the day's open, ns (`< DAY_NS`).
    pub decide_after_ns: u64,
}

/// One resolved table row.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct TrendRow {
    /// The perp.
    pub sym: SymbolId,
    /// `false` = on its way out: target zero.
    pub member: bool,
    /// Size step, coins ×1e6 (`≥ 1`).
    pub lot_1e6: i64,
    /// Smallest order the venue takes, USD ×1e6 (a closing order is exempt).
    pub min_usd_1e6: i64,
}

/// The account as persisted.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct TrendAccount {
    /// USD ×1e6, signed: what a full liquidation would leave, less the marks.
    pub cash_1e6: i64,
    /// Highest equity seen at a decision, USD ×1e6.
    pub peak_1e6: i64,
    /// UTC day of the last decision (days since the epoch).
    pub decided_day: i64,
    /// The stop fired.
    pub stopped: bool,
}

// ---------------------------------------------------------------
// State
// ---------------------------------------------------------------

#[derive(Copy, Clone)]
#[repr(C, align(64))]
struct Coin {
    // Tick path: one line.
    bid_1e6: i64,
    ask_1e6: i64,
    mid_1e6: i64,
    ts: NsTs,
    qty_1e6: i64,
    goal_1e6: i64,
    /// Unfilled part of the order in flight; 0 = none.
    flight_1e6: i64,
    sym: SymbolId,
    want: bool,
    tries: u8,
    member: bool,
    venue: u8,
    // Second line: orders and funding.
    deadline: NsTs,
    /// No new order before this: a submit was refused.
    retry_at: NsTs,
    lot_1e6: i64,
    min_usd_1e6: i64,
    rate_1e9: i64,
    next_ms: i64,
    /// Newest day in the ring.
    newest: i64,
    weight_1e9: i64,
    full_1e9: i64,
    /// Close ×1e9 of day `d` at `d mod RING_DAYS`; 0 = none.
    closes: [i64; RING_DAYS],
}

const _: () = assert!(core::mem::offset_of!(Coin, deadline) == 64);
const _: () = assert!(RING_DAYS as i64 > CLOSES_NEEDED);

#[repr(C, align(64))]
struct TrendState {
    coins: [Coin; TREND_MAX_SYMS],
    map_sym: [SymbolId; MAP_SLOTS],
    map_idx: [u16; MAP_SLOTS],
    params: TrendParams,
    clock: BarClock,
    account: TrendAccount,
    /// The day accumulating ([`NO_DAY`] before the first event).
    day: i64,
    day_close: NsTs,
    /// Earliest decision of `day`.
    decide_at: NsTs,
    first_event: NsTs,
    counters: TrendCounters,
    n: usize,
    epoch: u64,
    emitted: u64,
    dropped: u64,
    next_oid: u64,
    configured: bool,
}

/// The strategy: a thin owner of one boxed state block.
pub struct TrendStrategy {
    st: Box<TrendState>,
}

impl Default for TrendStrategy {
    fn default() -> Self {
        Self::new()
    }
}

#[inline(always)]
const fn map_home(sym: SymbolId) -> usize {
    ((sym as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) as usize & (MAP_SLOTS - 1)
}

/// USD ×1e6 of `qty_1e6` coins at `px_1e6`, signed.
#[inline(always)]
const fn usd_1e6(qty_1e6: i64, px_1e6: i64) -> i64 {
    (qty_1e6 as i128 * px_1e6 as i128 / 1_000_000) as i64
}

/// `v · f / 1e9`.
#[inline(always)]
const fn scale_1e9(v: i64, f_1e9: i64) -> i64 {
    (v as i128 * f_1e9 as i128 / 1_000_000_000) as i64
}

/// Nearest whole multiple of `lot`, half away from zero.
#[inline(always)]
const fn to_lot(v: i128, lot: i64) -> i64 {
    let l = lot as i128;
    let half = if v < 0 { -(l / 2) } else { l / 2 };
    ((v + half) / l * l) as i64
}

const fn isqrt(v: u128) -> u128 {
    if v < 2 {
        return v;
    }
    let mut x = 1u128 << (v.ilog2() / 2 + 1);
    loop {
        let y = (x + v / x) >> 1;
        if y >= x {
            return x;
        }
        x = y;
    }
}

/// `(signal in quarters −4..=4, full size ×1e9)` from 57 closes ending at
/// `day`; `None` when one is missing.
fn judge(closes: &[i64; RING_DAYS], day: i64) -> Option<(i64, i64)> {
    let at = |d: i64| closes[d.rem_euclid(RING_DAYS as i64) as usize];
    let mut d = 0;
    while d < CLOSES_NEEDED {
        if at(day - d) <= 0 {
            return None;
        }
        d += 1;
    }
    let last = at(day);
    let mut sig = 0i64;
    let mut i = 0;
    while i < LOOKBACKS.len() {
        sig += (last - at(day - LOOKBACKS[i])).signum();
        i += 1;
    }
    let (mut sum, mut sq, mut k) = (0i128, 0i128, 0i64);
    while k < VOL_DAYS {
        let (b, a) = (at(day - k) as i128, at(day - k - 1) as i128);
        let r = (b - a) * 1_000_000_000 / a;
        sum += r;
        sq += r * r;
        k += 1;
    }
    // Sample variance: (n·Σr² − (Σr)²) / (n·(n − 1)), in ×1e18.
    let n = VOL_DAYS as i128;
    let var = ((n * sq - sum * sum) / (n * (n - 1))) as u128;
    let vol = isqrt(var * YEAR_DAYS).min(i64::MAX as u128) as i64;
    let vol = vol.max(VOL_FLOOR_1E9);
    let full = (VOL_TARGET_1E9 as i128 * 1_000_000_000 / (vol as i128 * COINS as i128)) as i64;
    Some((sig, full.min(WEIGHT_CAP_1E9)))
}

impl TrendStrategy {
    /// Unconfigured and inert. Boot path: the one allocation.
    pub fn new() -> Self {
        let layout = core::alloc::Layout::new::<TrendState>();
        // SAFETY: TrendState is `#[repr(C)]` and holds only integers, bools,
        // arrays of them and PODs of them, so all-zero is a valid value;
        // the sentinels are written by `reset` before the box is handed out.
        // The pointer is non-null, sized and aligned for the layout, and the
        // box is its only owner.
        let mut st = unsafe {
            let p = std::alloc::alloc_zeroed(layout).cast::<TrendState>();
            assert!(!p.is_null(), "TrendState boot allocation failed");
            Box::from_raw(p)
        };
        st.reset();
        Self { st }
    }

    /// Boot: anchor, parameters and table; all or nothing. A new account
    /// starts with `capital_usd` in cash until [`Self::restore_account`].
    pub fn configure(
        &mut self,
        anchor: WallAnchor,
        params: &TrendParams,
        rows: &[TrendRow],
    ) -> Result<(), StrategyError> {
        let p = params;
        if p.capital_usd_1e6 <= 0 || p.max_gross_usd_1e6 <= 0 {
            return Err(StrategyError::Config("trend: capital and max_gross must be positive"));
        }
        if p.max_gross_usd_1e6 > strategy_core::CAPS_BASE.table_usd_1e6 {
            return Err(StrategyError::Config("trend: max_gross above the book cap"));
        }
        if p.ttl_ns == 0 || p.decide_after_ns >= DAY_NS - SETTLE_NS {
            return Err(StrategyError::Config("trend: ttl or decide_after out of range"));
        }
        if !(0..=20_000_000).contains(&p.slip_1e9) || !(0..=10_000_000).contains(&p.fee_1e9) {
            return Err(StrategyError::Config("trend: slip above 2 % or fee above 1 %"));
        }
        if rows.is_empty() || rows.len() > TREND_MAX_SYMS {
            return Err(StrategyError::Config("trend: table row count out of range"));
        }
        let mut members = 0i64;
        let mut i = 0;
        while i < rows.len() {
            let r = &rows[i];
            if r.sym == SYMBOL_ID_NONE || r.lot_1e6 < 1 || r.min_usd_1e6 < 0 {
                return Err(StrategyError::Config("trend: malformed table row"));
            }
            if strategy_core::caps_for_sym(r.sym).leg_usd_1e6 <= 0 {
                return Err(StrategyError::Config("trend: this venue is capped in coins, the rule sizes in USD"));
            }
            let mut j = 0;
            while j < i {
                if rows[j].sym == r.sym {
                    return Err(StrategyError::Config("trend: duplicate table row"));
                }
                j += 1;
            }
            members += r.member as i64;
            i += 1;
        }
        if members > COINS {
            return Err(StrategyError::Config("trend: more members than the rule holds"));
        }
        let st = &mut *self.st;
        st.reset();
        st.params = *p;
        st.clock = BarClock::new(anchor, DAY_NS, 0);
        st.account.cash_1e6 = p.capital_usd_1e6;
        st.account.peak_1e6 = p.capital_usd_1e6;
        st.n = rows.len();
        let mut i = 0;
        while i < rows.len() {
            let c = &mut st.coins[i];
            c.sym = rows[i].sym;
            c.member = rows[i].member;
            c.lot_1e6 = rows[i].lot_1e6;
            c.min_usd_1e6 = rows[i].min_usd_1e6;
            c.venue = symbol_venue_byte(rows[i].sym);
            st.map_insert(rows[i].sym, i as u16);
            i += 1;
        }
        st.configured = true;
        st.refresh();
        Ok(())
    }

    /// Boot: one official close (×1e9) of UTC day `day`. Returns whether it
    /// landed; an unknown sym, a non-positive close or a day older than the
    /// ring is counted in `seed_dropped`.
    pub fn seed_close(&mut self, sym: SymbolId, day: i64, close_1e9: i64) -> bool {
        let st = &mut *self.st;
        let i = st.lookup(sym);
        if i == NO_SYM || close_1e9 <= 0 || !st.coins[i].put_close(day, close_1e9) {
            st.counters.seed_dropped += 1;
            return false;
        }
        st.counters.seed_rows += 1;
        true
    }

    /// Boot: the persisted account.
    pub fn restore_account(&mut self, a: &TrendAccount) {
        self.st.account = *a;
        self.st.refresh();
    }

    /// Boot: one persisted position with its last mark (prices the account
    /// until the first tick) and funding clock.
    pub fn restore_position(&mut self, p: &TrendPositionView) -> Result<(), &'static str> {
        let st = &mut *self.st;
        let i = st.lookup(p.sym);
        if i == NO_SYM {
            return Err("trend: restored position outside the table");
        }
        let c = &mut st.coins[i];
        if p.qty_1e6 == 0 || p.mark_1e6 <= 0 {
            return Err("trend: restored position without a size or a mark");
        }
        if c.qty_1e6 != 0 {
            return Err("trend: restored position twice");
        }
        c.qty_1e6 = p.qty_1e6;
        c.mid_1e6 = p.mark_1e6;
        c.rate_1e9 = p.rate_1e9;
        c.next_ms = p.next_ms;
        st.refresh();
        Ok(())
    }

    /// Boot: a persisted position in a perp that no longer exists. Booked out
    /// at its last mark, 10 % against us, the penalty the rule was tested with.
    pub fn write_off(&mut self, qty_1e6: i64, mark_1e6: i64) {
        let st = &mut *self.st;
        let v = usd_1e6(qty_1e6, mark_1e6);
        st.account.cash_1e6 += v - v.abs() / 10;
        st.counters.written_off += 1;
        st.refresh();
        st.touch();
    }

    /// True after a successful [`Self::configure`].
    #[inline]
    pub fn is_configured(&self) -> bool {
        self.st.configured
    }

    /// The account.
    #[inline]
    pub fn account(&self) -> TrendAccount {
        self.st.account
    }

    /// Moves with every change of the persisted state.
    #[inline]
    pub fn state_epoch(&self) -> u64 {
        self.st.epoch
    }

    /// Orders in flight or still wanted (0 = today's trading is done).
    pub fn pending(&self) -> usize {
        let st = &*self.st;
        let (mut n, mut i) = (0, 0);
        while i < st.n {
            n += (st.coins[i].want || st.coins[i].flight_1e6 != 0) as usize;
            i += 1;
        }
        n
    }

    /// Copies the open positions; returns how many there are.
    pub fn positions_view(&self, out: &mut [TrendPositionView]) -> u32 {
        let st = &*self.st;
        let (mut n, mut i) = (0usize, 0);
        while i < st.n {
            let c = &st.coins[i];
            if c.qty_1e6 != 0 {
                if n < out.len() {
                    out[n] = TrendPositionView {
                        sym: c.sym,
                        qty_1e6: c.qty_1e6,
                        mark_1e6: c.mid_1e6,
                        weight_1e9: c.weight_1e9,
                        rate_1e9: c.rate_1e9,
                        next_ms: c.next_ms,
                    };
                }
                n += 1;
            }
            i += 1;
        }
        n as u32
    }
}

impl Coin {
    fn put_close(&mut self, day: i64, close_1e9: i64) -> bool {
        if self.newest == NO_DAY || day >= self.newest + RING_DAYS as i64 {
            self.closes = [0; RING_DAYS];
            self.newest = day;
        }
        while self.newest < day {
            self.newest += 1;
            self.closes[self.newest.rem_euclid(RING_DAYS as i64) as usize] = 0;
        }
        if self.newest - day >= RING_DAYS as i64 {
            return false;
        }
        self.closes[day.rem_euclid(RING_DAYS as i64) as usize] = close_1e9;
        true
    }
}

impl TrendState {
    fn reset(&mut self) {
        self.map_sym = [SYMBOL_ID_NONE; MAP_SLOTS];
        self.map_idx = [0; MAP_SLOTS];
        let mut i = 0;
        while i < TREND_MAX_SYMS {
            self.coins[i] = Coin {
                bid_1e6: 0,
                ask_1e6: 0,
                mid_1e6: 0,
                ts: 0,
                qty_1e6: 0,
                goal_1e6: 0,
                flight_1e6: 0,
                sym: SYMBOL_ID_NONE,
                want: false,
                tries: 0,
                member: false,
                venue: 0,
                deadline: 0,
                retry_at: 0,
                lot_1e6: 1,
                min_usd_1e6: 0,
                rate_1e9: 0,
                next_ms: 0,
                newest: NO_DAY,
                weight_1e9: 0,
                full_1e9: 0,
                closes: [0; RING_DAYS],
            };
            i += 1;
        }
        self.clock = BarClock::new(WallAnchor::new(0, 0), DAY_NS, 0);
        self.account = TrendAccount { cash_1e6: 0, peak_1e6: 0, decided_day: NO_DAY, stopped: false };
        self.day = NO_DAY;
        self.day_close = u64::MAX;
        self.decide_at = u64::MAX;
        self.first_event = 0;
        self.counters = TrendCounters::default();
        self.n = 0;
        self.epoch = 0;
        self.emitted = 0;
        self.dropped = 0;
        self.next_oid = 1;
        self.configured = false;
    }

    /// The persisted state moved: show it and have it written.
    fn touch(&mut self) {
        self.refresh();
        self.epoch = self.epoch.wrapping_add(1);
    }

    fn map_insert(&mut self, sym: SymbolId, idx: u16) {
        let mut h = map_home(sym);
        while self.map_sym[h] != SYMBOL_ID_NONE {
            h = (h + 1) & (MAP_SLOTS - 1);
        }
        self.map_sym[h] = sym;
        self.map_idx[h] = idx;
    }

    /// The table is at most a quarter full: a miss ends within a short run.
    #[inline(always)]
    fn lookup(&self, sym: SymbolId) -> usize {
        let mut h = map_home(sym);
        loop {
            let v = self.map_sym[h];
            if v == SYMBOL_ID_NONE {
                return NO_SYM;
            }
            if v == sym {
                return self.map_idx[h] as usize;
            }
            h = (h + 1) & (MAP_SLOTS - 1);
        }
    }

    /// The day clock and the decision; from the timer and from ticks past
    /// midnight.
    fn advance(&mut self, now: NsTs) {
        let day = self.clock.bar_id(now) as i64;
        if self.day == NO_DAY {
            self.first_event = now;
        } else if day > self.day {
            // The engine's own closes; a seeded official close replaces them
            // at the next boot.
            let to = self.day_close;
            let mut i = 0;
            while i < self.n {
                let c = &mut self.coins[i];
                if c.mid_1e6 > 0 && c.ts < to && to - c.ts <= DAY_NS {
                    c.put_close(self.day, c.mid_1e6 * 1_000);
                }
                i += 1;
            }
            self.counters.rolls += 1;
        }
        if day != self.day {
            self.day = day;
            self.day_close = self.clock.close_mono(day as u64);
            // Counted from now: the day may have opened before the machine
            // started, an instant its monotonic clock cannot name.
            let into = self.clock.anchor.wall_of(now) - self.clock.open_wall(day as u64);
            self.decide_at = (now + self.params.decide_after_ns.saturating_sub(into)).max(self.first_event + SETTLE_NS);
        }
    }

    /// `(equity, gross)`, USD ×1e6, at the last marks.
    fn worth(&self) -> (i64, i64) {
        let (mut eq, mut gross, mut i) = (self.account.cash_1e6, 0i64, 0);
        while i < self.n {
            let v = usd_1e6(self.coins[i].qty_1e6, self.coins[i].mid_1e6);
            eq += v;
            gross += v.abs();
            i += 1;
        }
        (eq, gross)
    }

    /// The levels `/state` and the state file show.
    fn refresh(&mut self) {
        let (eq, gross) = self.worth();
        let c = &mut self.counters;
        c.equity_1e6 = eq;
        c.gross_1e6 = gross;
        c.cash_1e6 = self.account.cash_1e6;
        c.peak_1e6 = self.account.peak_1e6;
        c.decided_day = if self.account.decided_day == NO_DAY { 0 } else { self.account.decided_day };
        c.stopped = self.account.stopped as u64;
        let (mut n, mut i) = (0, 0);
        while i < self.n {
            n += (self.coins[i].qty_1e6 != 0) as u64;
            i += 1;
        }
        c.positions = n;
    }

    /// The daily decision: every row at once, on the same equity.
    fn decide(&mut self, now: NsTs) {
        let (eq, _) = self.worth();
        self.account.decided_day = self.day;
        self.counters.decisions += 1;
        if eq > self.account.peak_1e6 {
            self.account.peak_1e6 = eq;
        }
        if eq <= 0 || self.account.peak_1e6 - eq > scale_1e9(self.account.peak_1e6, STOP_FALL_1E9) {
            self.account.stopped = true;
        }
        let max_order = strategy_core::CAPS_BASE.sym_usd_1e6;
        let (mut gross, mut i) = (0i64, 0);
        while i < self.n {
            let stopped = self.account.stopped;
            let c = &mut self.coins[i];
            i += 1;
            c.want = false;
            c.tries = 0;
            let held = usd_1e6(c.qty_1e6, c.mid_1e6).abs();
            let judged = judge(&c.closes, self.day - 1);
            let (target, full) = match judged {
                _ if stopped || !c.member => (0, 0),
                Some((sig, full)) => (sig * full / 4, full),
                None => {
                    self.counters.held_no_history += 1;
                    gross += held;
                    continue;
                }
            };
            (c.weight_1e9, c.full_1e9) = (target, full);
            if c.mid_1e6 <= 0 || c.ts == 0 || now.saturating_sub(c.ts) > QUOTE_MAX_AGE_NS {
                if target != 0 || c.qty_1e6 != 0 {
                    self.counters.held_no_price += 1;
                }
                gross += held;
                continue;
            }
            // Weights in USD ×1e6 of the same equity: no rounding of a ratio.
            let have = usd_1e6(c.qty_1e6, c.mid_1e6);
            let goal_usd = if eq > 0 { scale_1e9(eq, target).clamp(-max_order, max_order) } else { 0 };
            let band = scale_1e9(eq.max(0), full) / BAND_DIV;
            let closes_out = target == 0 && c.qty_1e6 != 0;
            if !closes_out && (goal_usd - have).abs() <= band {
                gross += held;
                continue;
            }
            let goal = to_lot(goal_usd as i128 * 1_000_000 / c.mid_1e6 as i128, c.lot_1e6);
            let move_usd = usd_1e6(goal - c.qty_1e6, c.mid_1e6).abs();
            if goal == c.qty_1e6 || (target != 0 && move_usd < c.min_usd_1e6) {
                self.counters.under_minimum += 1;
                gross += held;
                continue;
            }
            let after = usd_1e6(goal, c.mid_1e6).abs();
            if after > held && gross + after > self.params.max_gross_usd_1e6 {
                self.counters.caps_rejected += 1;
                gross += held;
                continue;
            }
            gross += after;
            c.goal_1e6 = goal;
            c.want = true;
            self.counters.wanted += 1;
        }
        self.touch();
    }

    /// Price the coin's wanted change at its fresh touch.
    fn act<C: Ctx>(&mut self, ctx: &mut C, i: usize, now: NsTs) {
        let p = self.params;
        let c = &mut self.coins[i];
        if c.flight_1e6 != 0 {
            if now <= c.deadline {
                return;
            }
            c.flight_1e6 = 0;
            self.counters.unfilled += 1;
        }
        if !c.want || now < c.retry_at {
            return;
        }
        if c.tries >= MAX_TRIES {
            c.want = false;
            self.counters.gave_up += 1;
            return;
        }
        let delta = c.goal_1e6 - c.qty_1e6;
        debug_assert!(delta != 0);
        let (side, px) = if delta > 0 {
            (Side::Bid, c.ask_1e6 + scale_1e9(c.ask_1e6, p.slip_1e9))
        } else {
            (Side::Ask, (c.bid_1e6 - scale_1e9(c.bid_1e6, p.slip_1e9)).max(1))
        };
        // The per-order cap splits a large change over several orders.
        let most = (strategy_core::CAPS_BASE.leg_usd_1e6 as i128 * 1_000_000 / px as i128) as i64;
        let mut qty = delta.abs();
        if qty > most {
            qty = most / c.lot_1e6 * c.lot_1e6;
        }
        let Some(venue) = VenueId::from_u8(c.venue) else {
            debug_assert!(false, "a table row with no venue");
            return;
        };
        if qty <= 0 {
            c.want = false;
            self.counters.caps_rejected += 1;
            return;
        }
        let order =
            Order::new(now, venue, c.sym, side, ORDER_KIND_IOC, Price::from_raw(px), Qty::from_raw(qty), self.next_oid)
                .with_ttl_ns(p.ttl_ns);
        self.next_oid = self.next_oid.wrapping_add(1);
        // Refused or no room: the change stays wanted, asked again in a second
        // (a limit over all strategies can hold it for the whole day).
        if ctx.submit(order).is_err() {
            c.retry_at = now + RETRY_NS;
            self.dropped = self.dropped.wrapping_add(1);
            return;
        }
        self.emitted = self.emitted.wrapping_add(1);
        c.tries += 1;
        c.flight_1e6 = qty;
        c.deadline = now + p.ttl_ns + FILL_GRACE_NS;
    }
}

impl StrategyCounters for TrendStrategy {
    #[inline]
    fn orders_emitted(&self) -> u64 {
        self.st.emitted
    }
    #[inline]
    fn orders_dropped(&self) -> u64 {
        self.st.dropped
    }
    #[inline]
    fn strategy_kind(&self) -> &'static str {
        "trend"
    }
    #[inline]
    fn trend_counters(&self) -> TrendCounters {
        self.st.counters
    }
    #[inline]
    fn trend_state_epoch(&self) -> u64 {
        self.st.epoch
    }
    fn trend_positions_view(&self, out: &mut [TrendPositionView]) -> u32 {
        self.positions_view(out)
    }
}

impl Strategy for TrendStrategy {
    fn on_start<C: Ctx>(&mut self, _ctx: &mut C) -> Result<(), StrategyError> {
        if !self.st.configured {
            return Err(StrategyError::Config("trend: enabled without trend.toml and its table"));
        }
        Ok(())
    }

    #[inline(always)]
    fn on_tick<C: Ctx>(&mut self, tick: &Tick, ctx: &mut C) {
        let st = &mut *self.st;
        let i = st.lookup(tick.sym);
        if i == NO_SYM {
            return;
        }
        let now = tick.ts_ns;
        if now >= st.day_close || st.day == NO_DAY {
            st.advance(now);
        }
        let (bid, ask) = (tick.bid_px.raw(), tick.ask_px.raw());
        if tick.is_stale() || bid <= 0 || ask < bid {
            return;
        }
        let c = &mut st.coins[i];
        c.bid_1e6 = bid;
        c.ask_1e6 = ask;
        c.mid_1e6 = (bid + ask) >> 1;
        c.ts = now;
        if c.want || c.flight_1e6 != 0 {
            st.act(ctx, i, now);
        }
    }

    #[inline(always)]
    fn on_signal<C: Ctx>(&mut self, _signal: &Signal, _ctx: &mut C) {}

    /// The only place the account trades.
    fn on_fill<C: Ctx>(&mut self, fill: &Fill, _ctx: &mut C) {
        let st = &mut *self.st;
        let i = st.lookup(fill.sym);
        let (px, qty) = (fill.px.raw(), fill.qty.raw());
        if i == NO_SYM || px <= 0 || qty <= 0 {
            return;
        }
        let usd = usd_1e6(qty, px);
        let fee = scale_1e9(usd, st.params.fee_1e9);
        let c = &mut st.coins[i];
        if fill.side == Side::Bid {
            c.qty_1e6 += qty;
            st.account.cash_1e6 -= usd + fee;
        } else {
            c.qty_1e6 -= qty;
            st.account.cash_1e6 += usd - fee;
        }
        c.flight_1e6 = (c.flight_1e6 - qty).max(0);
        if c.qty_1e6 == c.goal_1e6 {
            c.want = false;
        }
        st.counters.fills += 1;
        st.counters.traded_usd_1e6 += usd;
        st.counters.fees_usd_1e6 += fee;
        st.touch();
    }

    /// The venue's funding rate and the time of its next payment. When that
    /// time moves on, the payment at the rate last shown has happened.
    fn on_venue_event<C: Ctx>(&mut self, e: &ChannelEvent, _ctx: &mut C) {
        if e.channel != ChannelId::Funding as u8 || e.v1 <= 0 {
            return;
        }
        let st = &mut *self.st;
        let i = st.lookup(e.sym);
        if i == NO_SYM {
            return;
        }
        let c = &mut st.coins[i];
        if c.next_ms != 0 && e.v1 > c.next_ms && c.qty_1e6 != 0 {
            let paid = scale_1e9(usd_1e6(c.qty_1e6, c.mid_1e6), c.rate_1e9);
            st.account.cash_1e6 -= paid;
            st.counters.funding_usd_1e6 -= paid;
            st.counters.funding_prints += 1;
            c.rate_1e9 = e.v0;
            c.next_ms = e.v1;
            st.touch();
            return;
        }
        c.rate_1e9 = e.v0;
        c.next_ms = e.v1;
    }

    fn on_timer<C: Ctx>(&mut self, now: NsTs, _ctx: &mut C) {
        let st = &mut *self.st;
        if !st.configured {
            return;
        }
        if st.day == NO_DAY || now >= st.day_close {
            st.advance(now);
        }
        if now >= st.decide_at {
            st.decide_at = u64::MAX;
            if st.account.decided_day == NO_DAY || st.account.decided_day < st.day {
                st.decide(now);
            }
        }
        // The levels of a quiet day: once a minute is enough for `/state`.
        if now.wrapping_sub(st.counters.marked_ns) >= 60_000_000_000 {
            st.counters.marked_ns = now;
            st.refresh();
        }
    }

    fn timer_period_ns(&self) -> u64 {
        if self.st.configured {
            TREND_TIMER_NS
        } else {
            u64::MAX
        }
    }

    /// Positions outlive a restart by design (the state file).
    fn on_stop<C: Ctx>(&mut self, _ctx: &mut C) {}
}

#[cfg(test)]
mod tests;

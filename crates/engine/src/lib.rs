// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Anton (darkcite)

//! # engine
//!
//! `Engine<S: Strategy, D: OrderDispatch>`. The single-writer,
//! compile-time-monomorphized main loop. Drains the tick / signal /
//! fill rings in priority order and dispatches to the strategy's
//! callbacks.
//!
//! Phase 8a generalizes the fan-in: instead of one hardwired
//! consumer field + drain arm per venue, the engine owns **lane
//! arrays** indexed by `VenueId` — five tick lanes and four fill
//! lanes. Unspawned venues hand the engine a permanently-empty ring
//! (a `try_pop_ref() → None` is two atomic loads — negligible), which
//! makes venues 4..N mechanical instead of structural.

#![forbid(unsafe_op_in_unsafe_fn)]
#![deny(
    missing_docs,
    unused_imports,
    unused_must_use,
    unreachable_pub,
    clippy::missing_safety_doc,
    clippy::undocumented_unsafe_blocks
)]

pub mod book_guard;

use book_guard::BookGuard;
use std::sync::Arc;

use clob_dispatcher::{DispatchError, OrderDispatch};
use core_io::SlotCapture;
use core_latency::LatencyTracker;
use core_ring::Consumer;
use core_time::{now_ns, NsTs};
use core_types::{
    AiCmd, CancelReq, ChannelEvent, DepthTopK, Fill, ModifyReq, OptSummary, Order, OrderEvent,
    RuleTableSlot, Signal, SignalSource, T2tRecord, Tick, TradePrint, VenueId, AI_RING_SIZE,
    DEPTH_RING_SIZE, EVENT_RING_SIZE, OPT_RING_SIZE, ORDER_EVENT_RING_SIZE,
    RULE_TABLE_RING_SLOTS, TRADE_RING_SIZE,
};
use engine_snapshot::{RecentRing, RECENT_FILLS, RECENT_ORDERS};
use ingress_ai::AiIngressStatus;
use strategy_core::{Ctx, Strategy, StrategyError, SubmitErr};

/// File name of the engine-thread fills capture inside the per-run
/// capture directory (Phase 8f item 6). `SlotKind::Fill` slots: paper
/// fills now, venue fills ride the same path post-8j. This file is
/// the positions/P&L feed for the offline research loop — the AI sees
/// open positions via replay, never via a new IPC channel (design §2).
pub const ENGINE_FILLS_FILE: &str = "engine-fills.pmlr";

/// Engine-thread order-intent capture (M4.1 M-a): every order the
/// dispatcher ACCEPTED via `ctx.submit`, staged next to the fills
/// file. Refusals (ring-full etc.) remain counters only. This file is
/// the `audit-pnl` "logged intents" input (mvp-plan §9.9) — before it
/// existed, paper mode captured neither intents nor fills.
pub const ENGINE_ORDERS_FILE: &str = "engine-orders.pmlr";

/// XMM XH5d: the engine-thread order-event capture — every
/// [`OrderEvent`] the engine drains (the dispatcher pump and the lane),
/// every slot's, staged BEFORE the member sees it, like the fills. The
/// measurement's ACK record: kind, reason, client oid, symbol, slot and
/// the venue's time (`SlotKind::OrderEvent`).
pub const ENGINE_EVENTS_FILE: &str = "engine-events.pmlr";

/// T2T T0: the engine-thread per-order latency capture — one
/// [`T2tRecord`] for every order a dispatcher took, staged in
/// `EngineCtx::submit` after the intent (`SlotKind::Latency`).
pub const ENGINE_LATENCY_FILE: &str = "engine-latency.pmlr";

// ---------------------------------------------------------------
// Compile-time ring sizes + lane geometry
// ---------------------------------------------------------------

/// Capacity of **every** venue tick ring (Phase 8a §3.3: one
/// standardized size so the lane array has a single consumer type).
/// 64 B × 16 384 = 1 MiB per ring; five rings = 5 MiB.
/// Ingress crates' `DEFAULT_TICK_RING_CAP` must equal this — the cli
/// const-asserts it.
pub const TICK_RING_SIZE: usize = 16_384;
/// Signal ring capacity. Matches
/// `ingress_rpc::run_loop::DEFAULT_SIGNAL_RING_CAP` so the
/// consumer type lines up without a re-allocate.
pub const SIGNAL_RING_SIZE: usize = 1_024;
/// HYPARB H3b: the pool-event lane (the HyperEVM ingress's
/// `Signal`s). Larger than the RPC lane because a pool snapshot is a
/// burst — `SNAPSHOT` + up to 1,024 `TICK`s + `STATE` per pool — which
/// the ingress flow-controls against this ring rather than dropping.
/// `ingress_hyperevm::run_loop::DEFAULT_POOL_RING_CAP` must equal this
/// — the cli const-asserts it.
pub const POOL_RING_SIZE: usize = 4_096;
/// Fill ring capacity (per lane).
pub const FILL_RING_SIZE: usize = 1_024;

/// Number of tick lanes: 0 = Polymarket, 1 = Binance, 2 = OKX,
/// 3 = Deribit, 4 = Hyperliquid, 5 = Bybit (WS9), 6 = MEXC (MX2),
/// 7 = Hypercall (HC1), 8 = Polymarket's ROLLING 15-minute families
/// (PM15, [`PM15_LANE`]), 9 = its ROLLING 5-minute families (PMJ J1b,
/// [`PM5_LANE`]).
/// Lane indices are BOOT-WIRED and NO LONGER equal `VenueId as usize`
/// past lane 4:
/// `VenueId::Ai = 5` has no tick lane (AI commands ride their own
/// ring, 8f), so `VenueId::Bybit = 6` occupies lane 5 and
/// `VenueId::Mexc = 7` lane 6; `VenueId::HyperEvm = 8` has none (pool
/// events ride the signal lane), so `VenueId::Hypercall = 9` occupies
/// lane 7 — see [`tick_lane_of`].
pub const NUM_TICK_LANES: usize = 10;

/// PM15: the lane of Polymarket's ROLLING 15-minute families — ticks and
/// events of their own ingress thread (`ingress_polymarket::pm15_loop`),
/// beside the static markets' lane 0. Its ticks and events carry venue
/// byte Polymarket, so [`tick_lane_of`] does not name it: the boot wires
/// it by index.
pub const PM15_LANE: usize = 8;

/// PMJ J1b: the lane of Polymarket's ROLLING 5-minute families — the
/// 5-minute pipeline's own ingress thread (`ingress_polymarket::pm15_loop`
/// driven for `PmPeriod::M5`), one writer per lane as for
/// [`PM15_LANE`]. Venue byte Polymarket; wired by index at boot. Empty
/// (the unspawned shape) without a `[polymarket] rolling` `:5m` key.
pub const PM5_LANE: usize = 9;

/// Tick-lane index for a market-data venue (WS9 — the lane↔venue
/// identity broke when Bybit's discriminant landed past `Ai`).
/// `None` for `Ai` (no market data). Cold-path helper for boot
/// wiring — the drain loop walks all lanes unconditionally.
#[inline]
pub const fn tick_lane_of(venue: VenueId) -> Option<usize> {
    match venue {
        VenueId::Polymarket => Some(0),
        VenueId::Binance => Some(1),
        VenueId::Okx => Some(2),
        VenueId::Deribit => Some(3),
        VenueId::Hyperliquid => Some(4),
        VenueId::Bybit => Some(5),
        VenueId::Mexc => Some(6),
        // HC1: option BBO ticks off the indicative (quote-provider) feed.
        VenueId::Hypercall => Some(7),
        // HYPARB: HyperEVM pool events ride the signal lane — no ticks.
        // PMJ J3: Jupiter is an execution route — no market data.
        VenueId::Ai | VenueId::HyperEvm | VenueId::Jupiter => None,
    }
}

/// Number of venue-event lanes (WS10-A): mirrors the tick-lane
/// geometry — same indices, same [`tick_lane_of`] map. Every lane
/// carries [`ChannelEvent`] slots; venues without an event source
/// (PM, RPC in v1) hand the engine a permanently-empty ring (§3.3
/// unspawned pattern). Ring capacity is
/// [`core_types::EVENT_RING_SIZE`].
pub const NUM_EVENT_LANES: usize = NUM_TICK_LANES;

/// Number of depth lanes (WS10-B): only the venues with an L2 delta
/// subscription — 0 = OKX (`books`), 1 = Deribit (`book.100ms`).
/// [`DepthTopK`] slots, [`DEPTH_RING_SIZE`] capacity, mapped by
/// [`depth_lane_of`]. Extending to another venue grows this constant
/// and the map — mechanical, like the tick lanes.
///
/// PMJ J8 (R-PMJ-S23): lanes 2 and 3 carry the Polymarket rolling legs'
/// top five per side — [`PM15_DEPTH_LANE`], [`PM5_DEPTH_LANE`], one per
/// rolling ingress thread (Polymarket is one venue byte with two
/// producers, so they are named, not mapped). They reach the dispatcher
/// only, for the paper fill law; members see the venue lanes alone
/// ([`NUM_VENUE_DEPTH_LANES`]).
pub const NUM_DEPTH_LANES: usize = 4;

/// PMJ J8: the depth lanes whose records also reach the members (OKX,
/// Deribit) — the lanes before the rolling ones.
pub const NUM_VENUE_DEPTH_LANES: usize = 2;

/// PMJ J8: the 15-minute rolling legs' depth lane (`ingress-pm15`).
pub const PM15_DEPTH_LANE: usize = 2;

/// PMJ J8: the 5-minute rolling legs' depth lane (`ingress-pm5`).
pub const PM5_DEPTH_LANE: usize = 3;

const _: () = assert!(PM15_DEPTH_LANE >= NUM_VENUE_DEPTH_LANES && PM5_DEPTH_LANE < NUM_DEPTH_LANES);

/// Depth-lane index for a venue with an L2 subscription; `None` for
/// every other venue. Cold-path helper for boot wiring.
#[inline]
pub const fn depth_lane_of(venue: VenueId) -> Option<usize> {
    match venue {
        VenueId::Okx => Some(0),
        VenueId::Deribit => Some(1),
        VenueId::Polymarket
        | VenueId::Binance
        | VenueId::Hyperliquid
        | VenueId::Ai
        | VenueId::Bybit
        // MX2: MEXC spot incremental depth is `Blocked!` on the public
        // tier and futures BBO rides `depth.full` top-5 — no L2 lane.
        | VenueId::Mexc
        | VenueId::HyperEvm
        // HC1: Hypercall's book is RFQ-provider indicative quotes — a
        // touch per instrument, no L2 depth to stream.
        | VenueId::Hypercall
        | VenueId::Jupiter => None,
    }
}

/// Number of options-summary lanes (VM2 V2): the venues with an
/// options analytics channel — 0 = OKX (`opt-summary`), 1 = Deribit
/// (option `ticker.100ms`), 2 = Binance (`<uly>@optionMarkPrice` on
/// fstream `/market`, BX0-F2 — dark from the venue's 2025-12 options
/// migration until then), 3 = Hypercall (REST `/options-summary`, HC1 —
/// the mark / IV / greeks row the indicative feed does not carry).
/// [`OptSummary`] slots, [`OPT_RING_SIZE`] capacity, mapped by
/// [`opt_lane_of`].
pub const NUM_OPT_LANES: usize = 4;

/// Options-summary lane index for a venue with an options channel;
/// `None` for every other venue. Cold-path helper for boot wiring.
#[inline]
pub const fn opt_lane_of(venue: VenueId) -> Option<usize> {
    match venue {
        VenueId::Okx => Some(0),
        VenueId::Deribit => Some(1),
        VenueId::Binance => Some(2),
        VenueId::Hypercall => Some(3),
        VenueId::Polymarket
        | VenueId::Hyperliquid
        | VenueId::Ai
        | VenueId::Bybit
        | VenueId::Mexc
        | VenueId::HyperEvm
        | VenueId::Jupiter => None,
    }
}

/// Number of fill lanes: Polymarket, OKX, Deribit, Hyperliquid, and
/// (BX3) Binance — whose fills are produced on its gateway thread and
/// cross to the engine on lane 4, the SPSC ring that crossing needs
/// (plan §3.1). Until the Binance arm exists (BX6) nothing produces on
/// it, and the drain reads it empty.
pub const NUM_FILL_LANES: usize = 5;

/// Per-iteration drain budget for the AI command lane (Phase 8f §4.3).
///
/// Deliberately its own constant rather than reusing `max_per_ring`:
/// AI commands are control-plane traffic at ~1 cmd/s steady state, so
/// the lane is almost always empty; a small fixed budget bounds the
/// worst-case tick-time contribution while still draining a fully
/// backed-up `AI_RING_SIZE` (1024) ring within 128 iterations of an
/// engine loop that spins far faster than the producer can refill.
pub const AI_DRAIN_BUDGET: usize = 8;

/// Fill-lane index for an execution venue. `None` for venues that
/// cannot produce fills (Ai = command feed, and the data-only venues).
/// Cold-path helper for dispatcher wiring — not used in the drain
/// loop, which walks all lanes unconditionally.
#[inline]
pub const fn fill_lane_of(venue: VenueId) -> Option<usize> {
    match venue {
        VenueId::Polymarket => Some(0),
        VenueId::Okx => Some(1),
        VenueId::Deribit => Some(2),
        VenueId::Hyperliquid => Some(3),
        // BX3: the Binance gateway thread's fills (plan §3.1).
        VenueId::Binance => Some(4),
        // WS9: Bybit is market-data-only in Stage 2 (order
        // submission is Stage-3, gaps-doc §7) — no fill lane yet.
        // MX2: MEXC is data-only by operator ruling O-MX1 — no exec
        // arm, no fill lane.
        // HYPARB: AMM fills are PAPER fills (the matcher's judge); the
        // O-H12 testnet sends are a shadow and never reach the book.
        // HC1: Hypercall is data-only by operator ruling O-HC1 — no exec
        // arm (HC9 waits for its own ruling), no fill lane.
        // PMJ J3: Jupiter's fills come from its arm (`exec-jupiter`)
        // through the dispatcher, never a fill lane.
        VenueId::Ai
        | VenueId::Bybit
        | VenueId::Mexc
        | VenueId::HyperEvm
        | VenueId::Hypercall
        | VenueId::Jupiter => None,
    }
}

// ---------------------------------------------------------------
// Engine
// ---------------------------------------------------------------

/// The engine. Generic over the strategy `S` and the dispatcher `D`
/// so both are monomorphized at compile time.
pub struct Engine<S: Strategy, D: OrderDispatch> {
    strat: S,
    disp: D,
    /// The limits over every strategy together ([`book_guard`]), set by
    /// [`Self::set_book_guard`] (boot only). `None` = off.
    guard: Option<Box<BookGuard>>,
    /// Tick lanes indexed by `VenueId as usize` (§3.3).
    tick_lanes: [Consumer<Tick, TICK_RING_SIZE>; NUM_TICK_LANES],
    /// Venue-event lanes (WS10-A), tick-lane indexing. v1 carries
    /// funding only (the spawn-time `event_mask` gates producers).
    event_lanes: [Consumer<ChannelEvent, EVENT_RING_SIZE>; NUM_EVENT_LANES],
    /// Depth lanes (WS10-B), [`depth_lane_of`] indexing.
    depth_lanes: [Consumer<DepthTopK, DEPTH_RING_SIZE>; NUM_DEPTH_LANES],
    /// Options-summary lanes (VM2 V2), [`opt_lane_of`] indexing.
    /// Unspawned venues hand a producer-dropped ring (§3.3 pattern).
    opt_lanes: [Consumer<OptSummary, OPT_RING_SIZE>; NUM_OPT_LANES],
    sig_cons: Consumer<Signal, SIGNAL_RING_SIZE>,
    /// HYPARB H3b: the pool-event lane, attached by
    /// [`Self::set_pool_lane`] (boot-only). `None` = no HyperEVM source.
    pool_cons: Option<Consumer<Signal, POOL_RING_SIZE>>,
    /// XMM XH1: the trade-print lane, attached by
    /// [`Self::set_trade_lane`] (boot-only). `None` = no source feeds
    /// prints (every boot before XH1, and every test that does not).
    trade_cons: Option<Consumer<TradePrint, TRADE_RING_SIZE>>,
    /// XMM XH1: the order-event lane, attached by
    /// [`Self::set_order_event_lane`] (boot-only) — the live gateway's
    /// events (XH4). `None` = nothing produces them.
    order_event_cons: Option<Consumer<OrderEvent, ORDER_EVENT_RING_SIZE>>,
    /// Fill lanes; see [`fill_lane_of`] for the venue → index map.
    fill_lanes: [Consumer<Fill, FILL_RING_SIZE>; NUM_FILL_LANES],
    /// AI command lane (Phase 8f §4.3). Sole consumer of the
    /// `Ring<AiCmd, AI_RING_SIZE>` produced by the `ingress-ai`
    /// thread. When `ingress-ai` is not spawned the producer half is
    /// dropped and this lane reads empty forever (§3.3 pattern).
    ai_cons: Consumer<AiCmd, AI_RING_SIZE>,
    /// Shared AI-ingress status slot. The engine writes exactly one
    /// field — `expired_total` via `inc_expired()` (TTL-expiry is
    /// observable at pop, not at accept; per-field single-writer
    /// discipline documented in `ingress-ai::status`).
    ai_status: Arc<AiIngressStatus>,
    /// Ruleset table-handoff lane (Phase 8g §6, item 7). Sole
    /// consumer of the `Ring<RuleTableSlot, 2>` the ingress-ai side
    /// path pushes validated tables into at Stage time. Popped
    /// IMMEDIATELY before the AI-cmd drain each iteration and read in
    /// its slot by `Strategy::on_ruleset_table` (→ the set's vm
    /// member, whose copy into its staged buffer is documented copy
    /// #2). When `ingress-ai` is not spawned the producer half is
    /// dropped and this lane reads empty forever (§3.3 pattern — one
    /// acquire load per iteration).
    table_cons: Consumer<RuleTableSlot, RULE_TABLE_RING_SLOTS>,
    /// AI commands dispatched to `Strategy::on_ai` (post TTL + shape
    /// checks). Read by paper-mode stats and tests.
    pub ai_dispatched: u64,
    /// AI commands dropped by the drain-site shape re-check. The
    /// ingress already rejects malformed frames (§4.4 step 4), so a
    /// nonzero value means a producer bug or ring corruption —
    /// defense in depth, mirrored to
    /// `engine_ai_drain_malformed_total` by the cli.
    pub ai_drain_malformed: u64,
    /// Engine-thread fills capture → [`ENGINE_FILLS_FILE`] (Phase 8f
    /// item 6). `None` when the cli did not wire one (tests, replay
    /// tooling). Every fill dispatched to `Strategy::on_fill` — fill
    /// lanes and dispatcher pump alike — is staged BEFORE the
    /// strategy callback runs, so a strategy panic cannot lose the
    /// record. Flush cadence is caller-driven:
    /// [`Self::maybe_flush_fill_capture`] from the cli report tick +
    /// an unconditional drain in [`Self::stop`].
    fill_capture: Option<SlotCapture<Fill>>,
    /// Engine-thread order-intent capture → [`ENGINE_ORDERS_FILE`]
    /// (M4.1 M-a). `None` when the cli did not wire one. Appended in
    /// `EngineCtx::submit` AFTER the dispatcher accepts — the intent
    /// log records what was TAKEN; refusals remain counters. Flush
    /// rides [`Self::maybe_flush_fill_capture`]'s caller cadence via
    /// [`Self::maybe_flush_order_capture`] + the [`Self::stop`] drain.
    order_capture: Option<SlotCapture<Order>>,
    /// XMM XH5d: the order-event capture → [`ENGINE_EVENTS_FILE`]. `None`
    /// when the cli did not wire one. Appended before
    /// `Strategy::on_order_event` runs, from both sources; flushed on the
    /// fills capture's caller cadence ([`Self::maybe_flush_event_capture`])
    /// and drained in [`Self::stop`].
    event_capture: Option<SlotCapture<OrderEvent>>,
    /// RG6 `/state` `recent` section: the last [`RECENT_ORDERS`]
    /// orders the dispatcher ACCEPTED (pushed in `EngineCtx::submit`
    /// beside the intent capture — same "what was taken" law) and the
    /// last [`RECENT_FILLS`] fills dispatched (both drains). Fixed
    /// rings, one 64 B store per event; the cli copies them into the
    /// 1 s snapshot by value.
    recent_orders: RecentRing<Order, RECENT_ORDERS>,
    recent_fills: RecentRing<Fill, RECENT_FILLS>,
    /// E5: what the strategy did to orders it had already sent. See
    /// [`LifecycleCounters`] — the non-zero values are the signal
    /// that `engine-orders.pmlr` no longer fully describes this boot.
    lifecycle: LifecycleCounters,
    last_timer_ns: NsTs,
    /// Number of iterations completed (wraps on u64; for paper-mode stats).
    pub iterations: u64,
    /// Cumulative ticks dispatched (all lanes combined).
    pub ticks_dispatched: u64,
    /// Cumulative signals dispatched.
    pub signals_dispatched: u64,
    /// Cumulative fills dispatched (fill lanes + dispatcher pump).
    pub fills_dispatched: u64,
    /// Cumulative venue events dispatched to `on_venue_event`
    /// (WS10-A, all event lanes combined).
    pub events_dispatched: u64,
    /// Cumulative depth snapshots drained from every depth lane (WS10-B;
    /// PMJ J8: the rolling legs' lanes too — those reach the dispatcher
    /// only, the venue lanes the members as well).
    pub depths_dispatched: u64,
    /// Cumulative options records dispatched to `on_opt_summary`
    /// (VM2 V2, all opt lanes combined).
    pub opts_dispatched: u64,
    /// Cumulative trade prints dispatched to `on_trade` (XMM XH1).
    pub trades_dispatched: u64,
    /// Cumulative order events dispatched to `on_order_event` (XMM XH1).
    pub order_events_dispatched: u64,

    // ---- Per-stage latency trackers (lock-free) ----
    //
    // `ingest_to_strategy` is recorded on every tick: the gap
    // between the producer's timestamp inside `Tick.ts_ns` and the
    // engine's `now_ns()` when the strategy callback is about to
    // fire. Captures ring + drain latency.
    //
    // `submit_to_ack` is recorded on every consumed fill.
    //
    // The order path's stages (parse, member, decide, route) and the
    // per-order record live in `lat` — see [`LatStage`].
    ingest_lat: LatencyTracker<24>,
    lat: StageLat,
    ack_lat: LatencyTracker<24>,

    /// Per-bucket last-tick timestamps. Each bucket holds the
    /// `now_ns()` of the most recent tick whose mixed symbol hash
    /// (see `core_types::symbol_bucket_mix` — venue byte folded into
    /// the low bits) landed in it. Stale buckets surface as a high
    /// `max_tick_age_ns()` — useful for detecting a silenced
    /// market mid-soak.
    ///
    /// 64 buckets covers any realistic symbol set with low
    /// collision; collisions just mean two syms hash to the same
    /// bucket and refresh each other, which is conservative (no
    /// false-positive staleness).
    last_tick_ns_per_sym: [u64; SYM_BUCKETS],
    /// How many distinct buckets have ever observed a tick.
    /// Lets `max_tick_age_ns` skip uninitialized slots.
    sym_populated: u64,
}

/// Number of per-symbol last-tick buckets. Power-of-two so the
/// modulo collapses to a bitmask.
pub const SYM_BUCKETS: usize = 64;

impl<S: Strategy, D: OrderDispatch> Engine<S, D> {
    /// Construct an engine that owns the strategy, dispatcher, and
    /// the consumer ends of every lane. Unspawned venues pass the
    /// consumer half of a ring whose producer was dropped — it reads
    /// empty forever at the cost of two atomic loads per iteration.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        strat: S,
        disp: D,
        tick_lanes: [Consumer<Tick, TICK_RING_SIZE>; NUM_TICK_LANES],
        event_lanes: [Consumer<ChannelEvent, EVENT_RING_SIZE>; NUM_EVENT_LANES],
        depth_lanes: [Consumer<DepthTopK, DEPTH_RING_SIZE>; NUM_DEPTH_LANES],
        opt_lanes: [Consumer<OptSummary, OPT_RING_SIZE>; NUM_OPT_LANES],
        sig_cons: Consumer<Signal, SIGNAL_RING_SIZE>,
        fill_lanes: [Consumer<Fill, FILL_RING_SIZE>; NUM_FILL_LANES],
        ai_cons: Consumer<AiCmd, AI_RING_SIZE>,
        ai_status: Arc<AiIngressStatus>,
        table_cons: Consumer<RuleTableSlot, RULE_TABLE_RING_SLOTS>,
    ) -> Self {
        Self {
            strat,
            disp,
            guard: None,
            tick_lanes,
            event_lanes,
            depth_lanes,
            opt_lanes,
            sig_cons,
            pool_cons: None,
            trade_cons: None,
            order_event_cons: None,
            fill_lanes,
            ai_cons,
            ai_status,
            table_cons,
            ai_dispatched: 0,
            ai_drain_malformed: 0,
            fill_capture: None,
            order_capture: None,
            event_capture: None,
            recent_orders: RecentRing::new(ZERO_ORDER),
            recent_fills: RecentRing::new(ZERO_FILL),
            lifecycle: LifecycleCounters::new(),
            last_timer_ns: 0,
            iterations: 0,
            ticks_dispatched: 0,
            signals_dispatched: 0,
            fills_dispatched: 0,
            events_dispatched: 0,
            depths_dispatched: 0,
            opts_dispatched: 0,
            trades_dispatched: 0,
            order_events_dispatched: 0,
            ingest_lat: LatencyTracker::new(),
            lat: StageLat::new(),
            ack_lat: LatencyTracker::new(),
            last_tick_ns_per_sym: [0u64; SYM_BUCKETS],
            sym_populated: 0,
        }
    }

    /// Call `on_start` on the owned strategy.
    pub fn start(&mut self) -> Result<(), StrategyError> {
        let mut ctx = EngineCtx {
            disp: &mut self.disp,
            lat: &mut self.lat,
            trig: Trigger::NONE,
            guard: self.guard.as_deref_mut(),
            order_capture: self.order_capture.as_mut(),
            recent_orders: &mut self.recent_orders,
            lifecycle: &mut self.lifecycle,
            now: now_ns(),
        };
        self.strat.on_start(&mut ctx)
    }

    /// Drain each lane once (up to `max_per_ring` items per lane).
    /// This is the single-writer hot path body — the real run loop
    /// calls this in a tight `loop { ... }`.
    ///
    /// Tick lanes drain in **fixed `VenueId` order** (Polymarket,
    /// Binance, OKX, Deribit, Hyperliquid) so the venue book update
    /// precedes any cross-venue trigger within one iteration; the
    /// per-lane budget prevents starvation. Then the trade lane and the
    /// order-event lane (XMM XH1, when attached), then signals, then fill
    /// lanes, then the dispatcher's own fill queue (D3 fix — paper
    /// and queued dispatchers surface fills via `try_next_fill`,
    /// live venue dispatchers via their fill lane), then the ruleset
    /// table pop (8g §6 — always immediately before the AI-cmd
    /// drain), then the AI command lane.
    ///
    /// **Latency recording.** Every drained tick samples the
    /// `now - tick.ts_ns` gap into the `ingest_lat` tracker, and a
    /// Hyperliquid tick's `rx_lag_ns` into the parse stage. Every
    /// `ctx.submit` samples the decide, member and route stages and
    /// stages one per-order record ([`LatStage`]). Every record path is
    /// zero-alloc.
    ///
    /// **Read in place (ZC pass A).** Every lane drains with
    /// `try_pop_ref`: the item is read in its ring slot through the
    /// `Popped` guard, and the slot goes back to its producer when the
    /// guard drops at the end of the arm. The one copy out of a slot is
    /// the fill lanes' 64 B store into the `/state` recent-fills ring,
    /// whose history outlives the slot. The guard borrows one lane of
    /// `self`, so an arm reaches everything else field by field, and the
    /// two helpers the arms share are associated fns over the fields
    /// they touch.
    #[inline]
    pub fn tick(&mut self, max_per_ring: usize) -> usize {
        self.iterations = self.iterations.wrapping_add(1);
        // **CONSUMED, not dispatched.** The cli's loop reads this as
        // "did this iteration do work" and gates the live arm's
        // blocking venue work on the answer, so it has to count every
        // item taken off a ring — not only the ones that reached a
        // member. An AI command that expired or failed its shape
        // check, a fill the dispatcher pump produced, a ruleset table
        // slot: all of them are work, and a producer flooding
        // malformed commands would otherwise read as a silent engine
        // and drive an HTTPS round trip every time round the loop.
        //
        // Counted locally rather than differenced from the
        // `*_dispatched` counters, which was the first cut: those
        // count what reached a MEMBER, three of the eight lanes had
        // no counter at all, and two AI outcomes have none by
        // construction. One `usize` on the stack answers the question
        // that is actually being asked.
        let mut consumed = 0usize;

        // --- tick lanes, fixed VenueId order ---
        // E-2: per-item clock sample. Capturing `now` once per batch
        // would bias every record after the first toward zero; each
        // pop re-samples — ~14 ns/tick for a truthful histogram.
        let mut lane = 0;
        while lane < NUM_TICK_LANES {
            let mut i = 0;
            while i < max_per_ring {
                match self.tick_lanes[lane].try_pop_ref() {
                    Some(t) => {
                        consumed += 1;
                        let now = now_ns();
                        self.ingest_lat.record(now.saturating_sub(t.ts_ns));
                        // T2T T0: the ingress parse, where the venue
                        // stamps its read turn (0 = not measured). One
                        // predictable branch per lane.
                        if t.rx_lag_ns != 0 {
                            self.lat.parse.record(u64::from(t.rx_lag_ns));
                        }
                        Self::touch_sym_bucket(
                            &mut self.sym_populated,
                            &mut self.last_tick_ns_per_sym,
                            t.sym,
                            now,
                        );
                        // X1: the dispatcher sees the tick FIRST, so a
                        // PAPER one can judge its open orders against
                        // it (`core_fill` — the harness's own law). A
                        // live dispatcher's default impl does nothing.
                        //
                        // Order of effects inside one iteration: this
                        // tick judges pending orders, the member's
                        // `on_tick` runs next, and the fills it
                        // produced are pumped at the END of the
                        // iteration — so a member always sees the tick
                        // before the fill that tick caused. That is an
                        // ordering NO member may depend on: the
                        // harness drives marks, fills and the member
                        // callback in its own order, and only the
                        // resulting position has to agree.
                        self.disp.observe_tick(&t, now);
                        if let Some(g) = self.guard.as_deref_mut() {
                            g.on_tick(&t);
                        }
                        let mut ctx = EngineCtx {
                            disp: &mut self.disp,
                            lat: &mut self.lat,
                            trig: Trigger::of(&t),
                            guard: self.guard.as_deref_mut(),
                            order_capture: self.order_capture.as_mut(),
                            recent_orders: &mut self.recent_orders,
                            lifecycle: &mut self.lifecycle,
                            now,
                        };
                        self.strat.on_tick(&t, &mut ctx);
                        self.ticks_dispatched = self.ticks_dispatched.wrapping_add(1);
                    }
                    None => break,
                }
                i += 1;
            }
            lane += 1;
        }

        // --- trade lane (XMM XH1) ---
        // Right after the tick lanes: prints are market data, and a
        // maker reading its queue from the tape sees the quote before
        // the prints of the same iteration. Same per-lane budget. No
        // latency sample and no sym-bucket touch: tick freshness is
        // the tick lanes' question. An unattached lane costs one branch.
        if let Some(trades) = self.trade_cons.as_mut() {
            let mut i = 0;
            while i < max_per_ring {
                match trades.try_pop_ref() {
                    Some(t) => {
                        consumed += 1;
                        let now = now_ns();
                        // XMM XH2: the dispatcher sees the print FIRST,
                        // as it sees a tick first — a PAPER one judges
                        // its post-only makers by the queue law, and the
                        // fills it produced are pumped at the END of the
                        // iteration. A live dispatcher does nothing.
                        self.disp.observe_trade(&t, now);
                        let mut ctx = EngineCtx {
                            disp: &mut self.disp,
                            lat: &mut self.lat,
                            trig: Trigger::NONE,
                            guard: self.guard.as_deref_mut(),
                            order_capture: self.order_capture.as_mut(),
                            recent_orders: &mut self.recent_orders,
                            lifecycle: &mut self.lifecycle,
                            now,
                        };
                        self.strat.on_trade(&t, &mut ctx);
                        self.trades_dispatched = self.trades_dispatched.wrapping_add(1);
                    }
                    None => break,
                }
                i += 1;
            }
        }

        // --- signals ---
        let mut i = 0;
        while i < max_per_ring {
            match self.sig_cons.try_pop_ref() {
                Some(s) => {
                    consumed += 1;
                    let mut ctx = EngineCtx {
                        disp: &mut self.disp,
                        lat: &mut self.lat,
                        trig: Trigger::NONE,
                        guard: self.guard.as_deref_mut(),
                        order_capture: self.order_capture.as_mut(),
                        recent_orders: &mut self.recent_orders,
                        lifecycle: &mut self.lifecycle,
                        now: now_ns(),
                    };
                    Self::dispatch_signal(
                        &s,
                        &mut self.strat,
                        &self.ingest_lat,
                        &mut self.signals_dispatched,
                        &mut ctx,
                    );
                }
                None => break,
            }
            i += 1;
        }
        // --- pool events (HYPARB H3b) ---
        if let Some(pool) = self.pool_cons.as_mut() {
            let mut i = 0;
            while i < max_per_ring {
                match pool.try_pop_ref() {
                    Some(s) => {
                        consumed += 1;
                        let mut ctx = EngineCtx {
                            disp: &mut self.disp,
                            lat: &mut self.lat,
                            trig: Trigger::NONE,
                            guard: self.guard.as_deref_mut(),
                            order_capture: self.order_capture.as_mut(),
                            recent_orders: &mut self.recent_orders,
                            lifecycle: &mut self.lifecycle,
                            now: now_ns(),
                        };
                        Self::dispatch_signal(
                            &s,
                            &mut self.strat,
                            &self.ingest_lat,
                            &mut self.signals_dispatched,
                            &mut ctx,
                        );
                    }
                    None => break,
                }
                i += 1;
            }
        }

        // --- fill lanes ---
        let mut lane = 0;
        while lane < NUM_FILL_LANES {
            let mut i = 0;
            while i < max_per_ring {
                match self.fill_lanes[lane].try_pop_ref() {
                    Some(f) => {
                        consumed += 1;
                        let now = now_ns();
                        self.ack_lat.record(now.saturating_sub(f.ts_ns));
                        // Phase 8f: stage the fill to
                        // engine-fills.pmlr before the strategy sees
                        // it (audit completeness over callback order).
                        if let Some(cap) = self.fill_capture.as_mut() {
                            cap.append(&f);
                        }
                        // The history keeps its own 64 B copy: it
                        // outlives the slot.
                        self.recent_fills.push(*f);
                        // E6: THE DISPATCHER FIRST, for the reason the
                        // venue-event drain below carries. A member
                        // handed a fill may submit in the same call,
                        // and the router's exposure ledger has to have
                        // booked that fill before it judges the order
                        // it causes — otherwise the first order after
                        // a cap-filling trade is sized against the
                        // position as it was BEFORE the trade, which
                        // is exactly the order the cap exists to stop.
                        //
                        // This is also the ONLY way a venue fill
                        // reaches the router at all: lane 3 is drained
                        // here, not through `try_next_fill`.
                        self.disp.on_fill_booked(&f);
                        if let Some(g) = self.guard.as_deref_mut() {
                            g.on_fill(&f);
                        }
                        let mut ctx = EngineCtx {
                            disp: &mut self.disp,
                            lat: &mut self.lat,
                            trig: Trigger::NONE,
                            guard: self.guard.as_deref_mut(),
                            order_capture: self.order_capture.as_mut(),
                            recent_orders: &mut self.recent_orders,
                            lifecycle: &mut self.lifecycle,
                            now,
                        };
                        self.strat.on_fill(&f, &mut ctx);
                        self.fills_dispatched = self.fills_dispatched.wrapping_add(1);
                    }
                    None => break,
                }
                i += 1;
            }
            lane += 1;
        }

        // --- dispatcher fill pump (D3) ---
        // `try_next_fill` was declared in Phase 1 and never called:
        // fills from the paper/queued dispatchers were unreachable
        // and `Strategy::on_fill` was dead code. Budgeted like every
        // other source.
        let mut i = 0;
        while i < max_per_ring {
            match self.disp.try_next_fill() {
                Some(f) => {
                    consumed += 1;
                    let now = now_ns();
                    self.ack_lat.record(now.saturating_sub(f.ts_ns));
                    // Phase 8f: paper/queued fills are captured on
                    // the same path as venue fills (design §2 row —
                    // one file, both sources).
                    if let Some(cap) = self.fill_capture.as_mut() {
                        cap.append(&f);
                    }
                    self.recent_fills.push(f);
                    // E6: the pump's fills go through the same hook as
                    // the lanes'. A PAPER fill is what comes out here,
                    // and the ledger ignores it — but the filtering is
                    // the ledger's single decision, made in one place,
                    // rather than an omission at one of two call sites
                    // that would read as "paper fills do not exist".
                    self.disp.on_fill_booked(&f);
                    if let Some(g) = self.guard.as_deref_mut() {
                        g.on_fill(&f);
                    }
                    let mut ctx = EngineCtx {
                        disp: &mut self.disp,
                        lat: &mut self.lat,
                        trig: Trigger::NONE,
                        guard: self.guard.as_deref_mut(),
                        order_capture: self.order_capture.as_mut(),
                        recent_orders: &mut self.recent_orders,
                        lifecycle: &mut self.lifecycle,
                        now,
                    };
                    self.strat.on_fill(&f, &mut ctx);
                    self.fills_dispatched = self.fills_dispatched.wrapping_add(1);
                }
                None => break,
            }
            i += 1;
        }

        // --- dispatcher order-event pump (XMM XH2) ---
        // The paper arm's order events (the queue law's RESTING,
        // REJECTED, CANCELED, FILLED) — after the fill pump, so a member
        // sees a fill before the FILLED it causes, and before the lane
        // below for the same reason the lane is where it is. Budgeted
        // like every other source; a dispatcher without events returns
        // `false` at once.
        let mut ev = OrderEvent::ZERO;
        let mut i = 0;
        while i < max_per_ring && self.disp.try_next_order_event(&mut ev) {
            consumed += 1;
            // XMM XH5d: one 64 B slot staged (SlotCapture policy) before
            // the member sees it.
            if let Some(cap) = self.event_capture.as_mut() {
                cap.append(&ev);
            }
            if let Some(g) = self.guard.as_deref_mut() {
                g.on_order_event(&ev);
            }
            let mut ctx = EngineCtx {
                disp: &mut self.disp,
                lat: &mut self.lat,
                trig: Trigger::NONE,
                guard: self.guard.as_deref_mut(),
                order_capture: self.order_capture.as_mut(),
                recent_orders: &mut self.recent_orders,
                lifecycle: &mut self.lifecycle,
                now: now_ns(),
            };
            self.strat.on_order_event(&ev, &mut ctx);
            self.order_events_dispatched = self.order_events_dispatched.wrapping_add(1);
            i += 1;
        }

        // --- order-event lane (XMM XH1) ---
        // After EVERY fill source — the fill lanes and the dispatcher
        // pump above — for the E6 reason those carry: a member handed
        // an order event (a CANCELED, a FILLED) may submit in the same
        // call, and a fill already waiting this iteration has to be
        // booked by the router, and seen by the member, before the
        // order it causes is judged. The venue sends an order's state
        // and its fills on different streams with no order between
        // them, so this fixes only what one iteration does; a member
        // must handle either arriving first. Same per-lane budget.
        if let Some(events) = self.order_event_cons.as_mut() {
            let mut i = 0;
            while i < max_per_ring {
                match events.try_pop_ref() {
                    Some(e) => {
                        consumed += 1;
                        // XMM XH5d: one 64 B slot staged (SlotCapture
                        // policy) before the member sees it.
                        if let Some(cap) = self.event_capture.as_mut() {
                            cap.append(&e);
                        }
                        if let Some(g) = self.guard.as_deref_mut() {
                            g.on_order_event(&e);
                        }
                        let mut ctx = EngineCtx {
                            disp: &mut self.disp,
                            lat: &mut self.lat,
                            trig: Trigger::NONE,
                            guard: self.guard.as_deref_mut(),
                            order_capture: self.order_capture.as_mut(),
                            recent_orders: &mut self.recent_orders,
                            lifecycle: &mut self.lifecycle,
                            now: now_ns(),
                        };
                        self.strat.on_order_event(&e, &mut ctx);
                        self.order_events_dispatched =
                            self.order_events_dispatched.wrapping_add(1);
                    }
                    None => break,
                }
                i += 1;
            }
        }

        // --- venue-event lanes (WS10-A) ---
        // Drained after every market-data/fill source (funding is
        // analytics-cadence, 1–10 Hz/venue — ticks keep priority)
        // and before the control plane. Same fixed lane order and
        // per-lane budget as ticks. No latency sample and no sym-
        // bucket touch: events are not tick freshness.
        let mut lane = 0;
        while lane < NUM_EVENT_LANES {
            let mut i = 0;
            while i < max_per_ring {
                match self.event_lanes[lane].try_pop_ref() {
                    Some(e) => {
                        consumed += 1;
                        let now = now_ns();
                        // THE DISPATCHER FIRST, and the order is
                        // load-bearing. A roll tells the live arm how
                        // to route an instance (LAW E-4: bound, never
                        // derived) and tells the member that the
                        // instance exists — and a member handed a roll
                        // may submit into it in this very call, via the
                        // ctx below. Strategy-first would refuse that
                        // order against a table it was about to fill
                        // in. `a_roll_binds_before_the_strategy_can_act`
                        // holds this.
                        self.disp.on_venue_event(&e);
                        // BX6 (O-BX29): an execution-only event (a Binance
                        // mark) reaches the dispatcher, never a member.
                        if e.flags & core_types::EVENT_FLAG_EXEC_ONLY == 0 {
                            let mut ctx = EngineCtx {
                                disp: &mut self.disp,
                                lat: &mut self.lat,
                                trig: Trigger::NONE,
                                guard: self.guard.as_deref_mut(),
                                order_capture: self.order_capture.as_mut(),
                                recent_orders: &mut self.recent_orders,
                                lifecycle: &mut self.lifecycle,
                                now,
                            };
                            self.strat.on_venue_event(&e, &mut ctx);
                        }
                        self.events_dispatched = self.events_dispatched.wrapping_add(1);
                    }
                    None => break,
                }
                i += 1;
            }
            lane += 1;
        }

        // --- depth lanes (WS10-B) ---
        // Change-gated at the ingress (a slot means the top-K moved);
        // 10–20 Hz/instrument — drained after the event lanes with
        // the same budget shape.
        let mut lane = 0;
        while lane < NUM_DEPTH_LANES {
            let mut i = 0;
            while i < max_per_ring {
                match self.depth_lanes[lane].try_pop_ref() {
                    Some(d) => {
                        consumed += 1;
                        let now = now_ns();
                        // PMJ J8: the dispatcher first, as a tick — a
                        // PAPER one judges its due rolling IoCs against
                        // the book before this record, then holds it.
                        self.disp.observe_depth(&d, now);
                        if lane < NUM_VENUE_DEPTH_LANES {
                            let mut ctx = EngineCtx {
                                disp: &mut self.disp,
                                lat: &mut self.lat,
                                trig: Trigger::NONE,
                                guard: self.guard.as_deref_mut(),
                                order_capture: self.order_capture.as_mut(),
                                recent_orders: &mut self.recent_orders,
                                lifecycle: &mut self.lifecycle,
                                now,
                            };
                            self.strat.on_depth(&d, &mut ctx);
                        }
                        self.depths_dispatched = self.depths_dispatched.wrapping_add(1);
                    }
                    None => break,
                }
                i += 1;
            }
            lane += 1;
        }

        // --- options-summary lanes (VM2 V2) ---
        // Options analytics cadence (100 ms tickers / family-burst
        // pushes) — drained after depth with the same budget shape.
        // No latency sample, no sym-bucket touch: analytics, not
        // tick freshness.
        let mut lane = 0;
        while lane < NUM_OPT_LANES {
            let mut i = 0;
            while i < max_per_ring {
                match self.opt_lanes[lane].try_pop_ref() {
                    Some(o) => {
                        consumed += 1;
                        let now = now_ns();
                        // BX3: the dispatcher FIRST, as for a venue event
                        // — the router's ledger prices its option rows
                        // from this summary, and a member handed it may
                        // submit in this very call.
                        // `an_opt_summary_reaches_the_dispatcher_before_the_strategy`
                        // holds this.
                        self.disp.on_opt_summary(&o);
                        let mut ctx = EngineCtx {
                            disp: &mut self.disp,
                            lat: &mut self.lat,
                            trig: Trigger::NONE,
                            guard: self.guard.as_deref_mut(),
                            order_capture: self.order_capture.as_mut(),
                            recent_orders: &mut self.recent_orders,
                            lifecycle: &mut self.lifecycle,
                            now,
                        };
                        self.strat.on_opt_summary(&o, &mut ctx);
                        self.opts_dispatched = self.opts_dispatched.wrapping_add(1);
                    }
                    None => break,
                }
                i += 1;
            }
            lane += 1;
        }

        // --- ruleset table lane (Phase 8g §6, item 7) ---
        // Popped IMMEDIATELY before the AI-cmd drain, every
        // iteration: a table Staged and Commit'd in the same batch
        // must land in the vm member's staged buffer BEFORE the
        // Commit AiCmd dispatches through `on_ai` (§6 in-stream flip
        // ordering). Drain-to-newest with gate-35 semantics: every
        // popped slot is delivered in ring order and the receiver's
        // staged buffer keeps the last one (restage supersedes —
        // `VmStrategy::receive_table` overwrites). The while-let is
        // bounded by construction (RULE_TABLE_RING_SLOTS = 2); an
        // empty lane costs one acquire load (§3.3 unspawned shape).
        // The ~32 KiB table is read in its slot; the one copy is the
        // member's, slot → its staged buffer (documented copy #2, §6),
        // operator cadence, bytes not heap.
        while let Some(t) = self.table_cons.try_pop_ref() {
            // The loop's "did we do work" answer is `consumed`; the
            // member's own `table_epoch` is the operator-facing count
            // of tables it took, so no second counter lives here (a
            // `tables_dispatched` that nothing read was removed at
            // the E7 review).
            consumed += 1;
            self.strat.on_ruleset_table(&t);
        }

        // --- AI command lane (Phase 8f §4.3) ---
        // Drained LAST among event sources: AI commands are control
        // plane; market data and fills keep priority within an
        // iteration. Budget is [`AI_DRAIN_BUDGET`], not
        // `max_per_ring` — see the constant's docs.
        let mut i = 0;
        while i < AI_DRAIN_BUDGET {
            match self.ai_cons.try_pop_ref() {
                Some(cmd) => {
                    consumed += 1;
                    // Per-item clock sample (E-2 pattern): TTL
                    // arithmetic needs the pop-time clock, and a
                    // batch-captured `now` would misclassify
                    // commands expiring mid-batch.
                    let now = now_ns();
                    // TTL-on-pop (§3, §13 decision 1): `ts_ns` is
                    // engine-monotonic since the accept-time rewrite,
                    // so residency = now - ts_ns with no cross-clock
                    // term. `ttl_ns == 0` means no expiry.
                    if cmd.ttl_ns != 0 && now.saturating_sub(cmd.ts_ns) > cmd.ttl_ns {
                        // Designated drain-site write into the shared
                        // status slot (its only engine-written field).
                        self.ai_status.inc_expired();
                    } else if cmd.validate_shape().is_err() {
                        // Defense in depth: the ingress already
                        // shape-checked at accept (§4.4 step 4), so
                        // this fires only on a producer bug or ring
                        // corruption. Counted, not asserted — the §11
                        // "malformed rejected" drain test exercises
                        // this path, and the asserting boundary is
                        // the ingress.
                        self.ai_drain_malformed = self.ai_drain_malformed.wrapping_add(1);
                    } else {
                        let mut ctx = EngineCtx {
                            disp: &mut self.disp,
                            lat: &mut self.lat,
                            trig: Trigger::NONE,
                            guard: self.guard.as_deref_mut(),
                            order_capture: self.order_capture.as_mut(),
                            recent_orders: &mut self.recent_orders,
                            lifecycle: &mut self.lifecycle,
                            now,
                        };
                        self.strat.on_ai(&cmd, &mut ctx);
                        self.ai_dispatched = self.ai_dispatched.wrapping_add(1);
                    }
                }
                None => break,
            }
            i += 1;
        }

        // --- timer ---
        let period = self.strat.timer_period_ns();
        if period != u64::MAX {
            let now = now_ns();
            if now.saturating_sub(self.last_timer_ns) >= period {
                self.last_timer_ns = now;
                let mut ctx = EngineCtx {
                    disp: &mut self.disp,
                    lat: &mut self.lat,
                    trig: Trigger::NONE,
                    guard: self.guard.as_deref_mut(),
                    order_capture: self.order_capture.as_mut(),
                    recent_orders: &mut self.recent_orders,
                    lifecycle: &mut self.lifecycle,
                    now,
                };
                self.strat.on_timer(now, &mut ctx);
            }
        }

        consumed
    }

    /// **E6 — give the dispatcher the idle moment it owns sockets for.**
    ///
    /// A LIVE dispatcher owns the venue relationship — the user-event
    /// socket, the reconciliation timer, the budget's state file — and
    /// none of it has a thread of its own on the `--exec` path.
    /// `DispatcherWorker::run` calls `OrderDispatch::on_idle` for the
    /// legacy Polymarket `--live` path; the `--exec` path hands its
    /// `RoutedDispatcher` straight to this loop, so until this commit
    /// **nothing called the hook on the one path that can arm
    /// Hyperliquid**. The WS never pumped, the reconciler never ran,
    /// the budget never persisted, and E6's halt triggers had no
    /// source of truth to read.
    ///
    /// **It BLOCKS, and that is the accepted cost.** The socket work
    /// is non-blocking (mio, edge-triggered, drained to `WouldBlock`),
    /// but the reconciler is one HTTPS round trip a minute and a
    /// pending LAW E-8 sweep is another, on this thread, stalling
    /// every slot including the paper ones. The alternative was moving
    /// the live arm behind a queue, which takes the HTTP response off
    /// the calling thread — and the HTTP response being the ACK is
    /// LAW E-5.
    ///
    /// Returns whether the dispatcher reported doing any work.
    #[inline]
    pub fn drive_dispatcher_idle(&mut self) -> bool {
        self.disp.on_idle()
    }

    /// Put the two whole-book limits over every strategy. Boot only, after the
    /// restored positions were seeded into the guard.
    pub fn set_book_guard(&mut self, g: Box<BookGuard>) {
        self.guard = Some(g);
    }

    /// The guard's numbers; `None` when it is off.
    #[inline]
    #[must_use]
    pub fn book_guard(&self) -> Option<&BookGuard> {
        self.guard.as_deref()
    }

    /// The guard's second: ages, the day roll, the loss stop. The caller's cold
    /// cadence, with the wall clock in ms.
    #[inline]
    pub fn poll_book_guard(&mut self, now: NsTs, wall_ms: u64) -> Option<&mut BookGuard> {
        let g = self.guard.as_deref_mut()?;
        g.poll(now, wall_ms);
        Some(g)
    }

    /// One stage's histogram (ns). Read with `percentile` (a bucket's
    /// upper bound, 0 without samples) and `max_bound`.
    #[inline]
    #[must_use]
    pub fn stage_lat(&self, stage: LatStage) -> &LatencyTracker<24> {
        match stage {
            LatStage::Parse => &self.lat.parse,
            LatStage::Ingest => &self.ingest_lat,
            LatStage::Member => &self.lat.member,
            LatStage::Decide => &self.lat.decide,
            LatStage::Route => &self.lat.route,
            LatStage::Ack => &self.ack_lat,
        }
    }

    /// Touch the per-symbol last-tick bucket. Zero-alloc. The venue
    /// byte is mixed into the bucket index (Phase 8a §3.1) so two
    /// venues' ordinal-0 symbols do not collide on low bits.
    ///
    /// Over the two fields, not `&mut self`: the tick is read in its
    /// ring slot, and the slot guard borrows a lane of the engine while
    /// this runs.
    #[inline(always)]
    fn touch_sym_bucket(
        sym_populated: &mut u64,
        last_tick_ns_per_sym: &mut [u64; SYM_BUCKETS],
        sym: core_types::SymbolId,
        now: NsTs,
    ) {
        let bucket = (core_types::symbol_bucket_mix(sym) as usize) & (SYM_BUCKETS - 1);
        // Bit `bucket` flagged in `sym_populated` so
        // `max_tick_age_ns` only inspects buckets we've actually
        // touched.
        *sym_populated |= 1u64 << bucket;
        last_tick_ns_per_sym[bucket] = now;
    }

    /// Maximum tick age across every populated symbol bucket, in
    /// nanoseconds. Returns 0 if no symbols have been touched.
    ///
    /// Useful for staleness detection — pair with a `tracing::warn!`
    /// once it crosses a configured threshold (e.g. 30 s).
    pub fn max_tick_age_ns(&self, now: NsTs) -> u64 {
        if self.sym_populated == 0 {
            return 0;
        }
        let mut max_age: u64 = 0;
        let mut mask = self.sym_populated;
        while mask != 0 {
            // Index of the lowest set bit.
            let bucket = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            let last = self.last_tick_ns_per_sym[bucket];
            let age = now.saturating_sub(last);
            if age > max_age {
                max_age = age;
            }
        }
        max_age
    }

    /// Number of distinct populated symbol buckets. Useful for
    /// asserting that the engine actually saw multiple symbols.
    #[inline]
    pub fn populated_sym_count(&self) -> u32 {
        self.sym_populated.count_ones()
    }

    /// Tick age for a specific bucket, in nanoseconds. Returns 0
    /// when the bucket has never been touched. Used by the cli to
    /// publish one Prometheus gauge per bucket — operators can pick
    /// out which specific symbol slot went silent instead of only
    /// seeing the across-buckets max.
    #[inline]
    pub fn tick_age_ns_bucket(&self, bucket: usize, now: NsTs) -> u64 {
        if bucket >= SYM_BUCKETS {
            return 0;
        }
        if self.sym_populated & (1u64 << bucket) == 0 {
            return 0;
        }
        now.saturating_sub(self.last_tick_ns_per_sym[bucket])
    }

    /// Bitmask of which buckets have ever seen a tick. The cli
    /// reads this to skip empty buckets when publishing per-bucket
    /// gauges.
    #[inline]
    pub fn populated_sym_mask(&self) -> u64 {
        self.sym_populated
    }

    /// Write every stage's LatencyTracker histogram to `out` as
    /// human-readable text. Used by the cli's periodic dump.
    /// Allocation is OK here — this is not on the hot path.
    pub fn write_latency_hgrm(&self, out: &mut dyn std::io::Write) -> std::io::Result<()> {
        self.lat.parse.write_hgrm(out, "engine.read_to_tick")?;
        self.ingest_lat
            .write_hgrm(out, "engine.ingest_to_strategy")?;
        self.lat.member.write_hgrm(out, "engine.pop_to_submit")?;
        self.lat.decide
            .write_hgrm(out, "engine.strategy_to_submit")?;
        self.lat.route.write_hgrm(out, "engine.submit_to_routed")?;
        self.ack_lat.write_hgrm(out, "engine.submit_to_ack")?;
        Ok(())
    }

    /// One signal, from either signal lane: latency sample, the
    /// dispatcher's pool hook (HYPARB H2 — a pool event reaches the
    /// dispatcher FIRST, exactly as a tick does: a PAPER one keeps pool
    /// state and judges its AMM swaps on each head, a live one does
    /// nothing), then the member. `ctx.now` is the pop-time clock.
    ///
    /// Over the fields it touches, not `&mut self`: the signal is read
    /// in its ring slot, and the slot guard borrows a lane of the engine
    /// while this runs.
    #[inline(always)]
    fn dispatch_signal(
        s: &Signal,
        strat: &mut S,
        ingest_lat: &LatencyTracker<24>,
        signals_dispatched: &mut u64,
        ctx: &mut EngineCtx<'_, D>,
    ) {
        ingest_lat.record(ctx.now.saturating_sub(s.ts_ns));
        if s.source == SignalSource::HyperEvm as u8 {
            ctx.disp.observe_amm(s.sym, &s.payload, ctx.now);
        }
        strat.on_signal(s, ctx);
        *signals_dispatched = signals_dispatched.wrapping_add(1);
    }

    /// HYPARB H3b: attach the pool-event lane (boot-only, before
    /// [`Self::start`]). Drained every iteration right after the RPC
    /// signal lane, through the same per-signal path.
    pub fn set_pool_lane(&mut self, cons: Consumer<Signal, POOL_RING_SIZE>) {
        self.pool_cons = Some(cons);
    }

    /// XMM XH1: attach the trade-print lane (boot-only, before
    /// [`Self::start`]). Drained every iteration right after the tick
    /// lanes, into [`Strategy::on_trade`].
    pub fn set_trade_lane(&mut self, cons: Consumer<TradePrint, TRADE_RING_SIZE>) {
        self.trade_cons = Some(cons);
    }

    /// XMM XH1: attach the order-event lane (boot-only, before
    /// [`Self::start`]). Drained every iteration right after the trade
    /// lane, into [`Strategy::on_order_event`].
    pub fn set_order_event_lane(&mut self, cons: Consumer<OrderEvent, ORDER_EVENT_RING_SIZE>) {
        self.order_event_cons = Some(cons);
    }

    /// Attach the engine-thread fills capture (boot-only, before
    /// [`Self::start`]). The cli opens [`ENGINE_FILLS_FILE`] inside
    /// the per-run capture directory and hands it over here.
    pub fn set_fill_capture(&mut self, cap: SlotCapture<Fill>) {
        self.fill_capture = Some(cap);
    }

    /// Attach the engine-thread order-intent capture (M4.1; boot-only,
    /// before [`Self::start`]). The cli opens [`ENGINE_ORDERS_FILE`]
    /// inside the per-run capture directory and hands it over here.
    pub fn set_order_capture(&mut self, cap: SlotCapture<Order>) {
        self.order_capture = Some(cap);
    }

    /// T2T T0: attach the per-order latency capture (boot-only, before
    /// [`Self::start`]). The cli opens [`ENGINE_LATENCY_FILE`] inside the
    /// per-run capture directory and hands it over here.
    pub fn set_latency_capture(&mut self, cap: SlotCapture<T2tRecord>) {
        self.lat.capture = Some(cap);
    }

    /// XMM XH5d: attach the engine-thread order-event capture (boot-only,
    /// before [`Self::start`]). The cli opens [`ENGINE_EVENTS_FILE`]
    /// inside the per-run capture directory and hands it over here.
    pub fn set_event_capture(&mut self, cap: SlotCapture<OrderEvent>) {
        self.event_capture = Some(cap);
    }

    /// Drain staged fills to disk if the capture flush interval has
    /// elapsed. Called from the cli's 5 s report tick — off the hot
    /// path — so staged fills reach disk within one report period
    /// even when no further fills arrive. No-op without a capture.
    #[inline]
    pub fn maybe_flush_fill_capture(&mut self, now_ns: u64) {
        if let Some(cap) = self.fill_capture.as_mut() {
            cap.maybe_flush(now_ns);
        }
    }

    /// Drain staged order intents to disk on the same caller cadence
    /// as the fills capture (cli 5 s report tick). No-op without a
    /// capture.
    #[inline]
    pub fn maybe_flush_order_capture(&mut self, now_ns: u64) {
        if let Some(cap) = self.order_capture.as_mut() {
            cap.maybe_flush(now_ns);
        }
    }

    /// T2T T0: drain staged latency records on the same caller cadence
    /// (cli 5 s report tick). No-op without a capture.
    #[inline]
    pub fn maybe_flush_latency_capture(&mut self, now_ns: u64) {
        if let Some(cap) = self.lat.capture.as_mut() {
            cap.maybe_flush(now_ns);
        }
    }

    /// XMM XH5d: drain staged order events on the same caller cadence
    /// (cli 5 s report tick). No-op without a capture.
    #[inline]
    pub fn maybe_flush_event_capture(&mut self, now_ns: u64) {
        if let Some(cap) = self.event_capture.as_mut() {
            cap.maybe_flush(now_ns);
        }
    }

    /// XMM XH5d: order events staged to the capture since boot (0 without
    /// one). Mirrored into the `engine_events_capture_records` gauge.
    #[inline]
    pub fn event_capture_records(&self) -> u64 {
        match self.event_capture.as_ref() {
            Some(cap) => cap.records(),
            None => 0,
        }
    }

    /// XMM XH5d: event-capture I/O errors (the first sticky-disables; 0
    /// without one). Mirrored into the `engine_events_capture_io_errors`
    /// gauge.
    #[inline]
    pub fn event_capture_io_errors(&self) -> u64 {
        match self.event_capture.as_ref() {
            Some(cap) => cap.io_errors(),
            None => 0,
        }
    }

    /// Orders staged to the intent capture since boot (0 without a
    /// capture). Mirrored into the `engine_orders_capture_records`
    /// gauge.
    #[inline]
    pub fn order_capture_records(&self) -> u64 {
        match self.order_capture.as_ref() {
            Some(cap) => cap.records(),
            None => 0,
        }
    }

    /// Intent-capture I/O errors (first one sticky-disables; 0
    /// without a capture). Mirrored into the
    /// `engine_orders_capture_io_errors` gauge.
    #[inline]
    pub fn order_capture_io_errors(&self) -> u64 {
        match self.order_capture.as_ref() {
            Some(cap) => cap.io_errors(),
            None => 0,
        }
    }

    /// T2T T0: latency records staged since boot (0 without a
    /// capture). Mirrored into the `engine_latency_capture_records` gauge.
    #[inline]
    pub fn latency_capture_records(&self) -> u64 {
        match self.lat.capture.as_ref() {
            Some(cap) => cap.records(),
            None => 0,
        }
    }

    /// T2T T0: latency-capture I/O errors (the first one sticky-disables;
    /// 0 without a capture). Mirrored into the
    /// `engine_latency_capture_io_errors` gauge.
    #[inline]
    pub fn latency_capture_io_errors(&self) -> u64 {
        match self.lat.capture.as_ref() {
            Some(cap) => cap.io_errors(),
            None => 0,
        }
    }

    /// Fills staged to the capture since boot (0 without a capture).
    /// Mirrored into the `engine_fills_capture_records` gauge.
    #[inline]
    pub fn fill_capture_records(&self) -> u64 {
        match self.fill_capture.as_ref() {
            Some(cap) => cap.records(),
            None => 0,
        }
    }

    /// Capture I/O errors (first one sticky-disables the sink; 0
    /// without a capture). Mirrored into the
    /// `engine_fills_capture_io_errors` gauge — nonzero is a soak
    /// red flag even though trading continues.
    #[inline]
    pub fn fill_capture_io_errors(&self) -> u64 {
        match self.fill_capture.as_ref() {
            Some(cap) => cap.io_errors(),
            None => 0,
        }
    }

    /// Call `on_stop` on the owned strategy, let the dispatcher take
    /// its resting orders off any venue, then drain the fills capture
    /// (orderly-shutdown path; drop would also drain, but an explicit
    /// flush surfaces the I/O error counter first).
    ///
    /// **S7-L1** — `OrderDispatch::on_shutdown` runs AFTER the members'
    /// `on_stop`, so a member that cancels its own orders there goes
    /// first and the dispatcher's sweep takes whatever is left. A no-op
    /// for every dispatcher that models rather than trades.
    pub fn stop(&mut self) {
        let mut ctx = EngineCtx {
            disp: &mut self.disp,
            lat: &mut self.lat,
            trig: Trigger::NONE,
            guard: self.guard.as_deref_mut(),
            order_capture: self.order_capture.as_mut(),
            recent_orders: &mut self.recent_orders,
            lifecycle: &mut self.lifecycle,
            now: now_ns(),
        };
        self.strat.on_stop(&mut ctx);
        self.disp.on_shutdown();
        if let Some(cap) = self.fill_capture.as_mut() {
            // Sticky-disable policy: errors here are counted by the
            // sink itself; nothing to propagate at teardown.
            let _ = cap.flush_all();
        }
        if let Some(cap) = self.order_capture.as_mut() {
            // Same policy for the M4.1 intent log.
            let _ = cap.flush_all();
        }
        if let Some(cap) = self.event_capture.as_mut() {
            // And for XMM XH5d's order events.
            let _ = cap.flush_all();
        }
        if let Some(cap) = self.lat.capture.as_mut() {
            // And for T2T T0's latency records.
            let _ = cap.flush_all();
        }
    }

    /// Borrow the dispatcher (for paper-mode stats reads).
    #[inline]
    pub fn dispatcher(&self) -> &D {
        &self.disp
    }

    /// Borrow the dispatcher mutably — boot only (XMM XH2: the queue
    /// law's instruments are tracked on the engine's own dispatcher).
    #[inline]
    pub fn dispatcher_mut(&mut self) -> &mut D {
        &mut self.disp
    }

    /// Borrow the strategy (for paper-mode stats reads).
    #[inline]
    pub fn strategy(&self) -> &S {
        &self.strat
    }

    /// Borrow the shared AI-ingress status slot (cli metrics mirror +
    /// tests). The engine's own write into it is `inc_expired` at the
    /// drain site; everything else is read-only from here.
    #[inline]
    pub fn ai_status(&self) -> &AiIngressStatus {
        &self.ai_status
    }

    /// RG6: the last accepted orders (cli snapshot publish).
    #[inline]
    pub fn recent_orders(&self) -> &RecentRing<Order, RECENT_ORDERS> {
        &self.recent_orders
    }

    /// RG6: the last dispatched fills (cli snapshot publish).
    #[inline]
    pub fn recent_fills(&self) -> &RecentRing<Fill, RECENT_FILLS> {
        &self.recent_fills
    }

    /// E5: what this boot did to orders it had already sent. Both
    /// verbs are in `engine-orders.pmlr` beside the places, so this
    /// is observability rather than a caveat on the capture.
    #[inline]
    #[must_use]
    pub const fn lifecycle_counters(&self) -> LifecycleCounters {
        self.lifecycle
    }
}

/// Ring filler for `recent_orders` (never rendered: the ring's
/// `total` bounds every read).
const ZERO_ORDER: Order = Order::new(
    0,
    VenueId::Polymarket,
    0,
    core_types::Side::Bid,
    0,
    core_types::Price::from_raw(0),
    core_types::Qty::from_raw(0),
    0,
);

/// Ring filler for `recent_fills` (same law).
const ZERO_FILL: Fill = Fill::new(
    0,
    0,
    core_types::Side::Bid,
    core_types::Price::from_raw(0),
    core_types::Qty::from_raw(0),
    0,
);

/// **T2T T0 — one in-process latency stage**, as [`Engine::stage_lat`]
/// reads it. In path order; every one is a histogram of ns.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum LatStage {
    /// The ingress read turn → the tick's stamp: the TLS decrypt, the
    /// WebSocket deframe and the parse (`Tick::rx_lag_ns`; Hyperliquid
    /// only).
    Parse,
    /// The tick's (or signal's) stamp → the engine's pop: the ring.
    Ingest,
    /// The engine's pop → `ctx.submit`: the member.
    Member,
    /// `Order::ts_ns` → `ctx.submit`: ingest + member for a member that
    /// stamps its order with the tick (bin15), the callback alone for one
    /// that stamps `ctx.now_ns()`.
    Decide,
    /// `ctx.submit` → the dispatcher took the order: live, the router's
    /// clamps and the arm's ring push; paper, the paper book. Accepted
    /// orders only.
    Route,
    /// The fill's stamp → the engine's pop of it.
    Ack,
}

impl LatStage {
    /// Every stage, in path order.
    pub const ALL: [Self; 6] = [
        Self::Parse,
        Self::Ingest,
        Self::Member,
        Self::Decide,
        Self::Route,
        Self::Ack,
    ];

    /// The stage's metric name (`engine_latency_<name>_*`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Parse => "parse",
            Self::Ingest => "ingest",
            Self::Member => "member",
            Self::Decide => "decide",
            Self::Route => "route",
            Self::Ack => "ack",
        }
    }
}

/// The order path's stage histograms and the per-order record sink. One
/// owner (the engine thread); a callback's ctx reborrows it.
struct StageLat {
    parse: LatencyTracker<24>,
    member: LatencyTracker<24>,
    decide: LatencyTracker<24>,
    route: LatencyTracker<24>,
    /// → [`ENGINE_LATENCY_FILE`]; `None` when the cli wired no capture.
    capture: Option<SlotCapture<T2tRecord>>,
}

impl StageLat {
    fn new() -> Self {
        Self {
            parse: LatencyTracker::new(),
            member: LatencyTracker::new(),
            decide: LatencyTracker::new(),
            route: LatencyTracker::new(),
            capture: None,
        }
    }
}

/// The tick a callback runs on, as the per-order record needs it: its read
/// turn and its stamp. Zero for every other callback.
#[derive(Copy, Clone)]
struct Trigger {
    rx_ns: NsTs,
    tick_ns: NsTs,
}

impl Trigger {
    const NONE: Self = Self {
        rx_ns: 0,
        tick_ns: 0,
    };

    /// `rx_ns` is 0 when the venue does not stamp its read turn.
    #[inline(always)]
    fn of(t: &Tick) -> Self {
        let measured = u64::from(t.rx_lag_ns != 0);
        Self {
            rx_ns: t.ts_ns.saturating_sub(u64::from(t.rx_lag_ns)) * measured,
            tick_ns: t.ts_ns,
        }
    }
}

/// Concrete `Ctx` passed into strategy callbacks.
struct EngineCtx<'a, D: OrderDispatch> {
    disp: &'a mut D,
    /// The limits over every strategy together; `None` = not configured.
    guard: Option<&'a mut BookGuard>,
    /// T2T T0: the stage histograms and the per-order record sink.
    lat: &'a mut StageLat,
    /// T2T T0: the tick this callback runs on ([`Trigger::NONE`] if none).
    trig: Trigger,
    /// M4.1 intent log — reborrowed from the engine per callback;
    /// `None` when the cli wired no capture (tests, replay tooling).
    order_capture: Option<&'a mut SlotCapture<Order>>,
    /// RG6 `recent` ring — reborrowed like the intent log.
    recent_orders: &'a mut RecentRing<Order, RECENT_ORDERS>,
    /// E5 lifecycle tally — reborrowed like the rings.
    lifecycle: &'a mut LifecycleCounters,
    now: NsTs,
}

/// **E5 — what the strategy did to orders it had already sent.**
///
/// E5 commit 3 left these as the alarm on a real gap:
/// `engine-orders.pmlr` had one record type and no way to say "and
/// then I pulled that one", so a boot that cancelled produced a
/// capture that no longer described it. **That gap is closed** —
/// [`Order::verb`] and [`Order::prev_client_oid`] came out of the
/// slot's explicit padding, and a performed verb is appended to the
/// capture exactly as a submit is, in the same stream and therefore
/// in the same order.
///
/// What is left is the ordinary reason to count something: an
/// operator reading `/metrics` can see how much of a boot's
/// behaviour is reprice rather than place, and how often a verb was
/// refused — the `_err` halves are almost entirely races lost to a
/// fill, which is normal and worth watching the rate of.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct LifecycleCounters {
    /// Cancels the dispatcher performed. **Part of the capture gap.**
    pub cancels_ok: u64,
    /// Cancels the dispatcher refused — including the ordinary race
    /// where a fill beat the cancel.
    pub cancels_err: u64,
    /// Modifies the dispatcher performed. **Part of the capture gap.**
    pub modifies_ok: u64,
    /// Modifies the dispatcher refused.
    pub modifies_err: u64,
}

impl LifecycleCounters {
    /// All zero.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self {
            cancels_ok: 0,
            cancels_err: 0,
            modifies_ok: 0,
            modifies_err: 0,
        }
    }
}

/// Map a dispatcher error onto the strategy-facing one.
///
/// **Exhaustive on purpose — no `_` arm.** Before E5 this was
/// `Err(_) => SubmitErr::RingFull`, which told a strategy that a
/// disabled slot was back-pressure. That was harmless while
/// `SubmitErr` had one variant and every caller dropped the order
/// either way; it stops being harmless the moment a strategy has to
/// tell "retry later" apart from "that order is already gone". A new
/// `DispatchError` variant is now a compile error here, which is the
/// only way this mapping stays honest.
#[inline(always)]
fn submit_err_of(e: DispatchError) -> SubmitErr {
    match e {
        DispatchError::QueueFull => SubmitErr::RingFull,
        DispatchError::Unsupported => SubmitErr::Unsupported,
        DispatchError::NoSuchOrder => SubmitErr::NoSuchOrder,
        DispatchError::Disconnected
        | DispatchError::SignerRejected
        | DispatchError::EncodeOverflow
        | DispatchError::JsonMalformed
        | DispatchError::Http(_)
        | DispatchError::SlotDisabled
        | DispatchError::NoLiveRoute
        | DispatchError::IdentityMismatch
        | DispatchError::Unroutable
        | DispatchError::AmbiguousOrder
        | DispatchError::RiskRefused => SubmitErr::Refused,
    }
}

impl<'a, D: OrderDispatch> Ctx for EngineCtx<'a, D> {
    #[inline(always)]
    fn submit(&mut self, order: Order) -> Result<(), SubmitErr> {
        // `decide`: from the member's own stamp on the order (bin15: the
        // tick's; most members: `ctx.now_ns()`). `member`: from the
        // engine's pop of the item this callback runs on. Atomic records
        // — never block.
        let t_submit = now_ns();
        self.lat.decide.record(t_submit.saturating_sub(order.ts_ns));
        self.lat.member.record(t_submit.saturating_sub(self.now));
        // Before any arm sees it. A refusal reads as the risk gate's to the
        // member and is counted by the guard.
        if let Some(g) = self.guard.as_deref_mut() {
            if !g.admit(&order) {
                return Err(SubmitErr::Refused);
            }
        }
        match self.disp.submit(&order) {
            Ok(()) => {
                // T2T T0: `route` and the per-order record, accepted
                // orders only (capture-what-was-accepted, as below).
                let t_routed = now_ns();
                self.lat.route.record(t_routed.saturating_sub(t_submit));
                if let Some(cap) = self.lat.capture.as_mut() {
                    // COPY: one 64 B record built on the stack and staged
                    // into the capture buffer (SlotCapture policy) — the
                    // record exists only once these stamps are taken.
                    cap.append(&T2tRecord::of(
                        &order,
                        self.trig.rx_ns,
                        self.trig.tick_ns,
                        self.now,
                        t_submit,
                        t_routed,
                    ));
                }
                // M4.1: capture-what-was-accepted — stage the intent
                // to engine-orders.pmlr AFTER the dispatcher takes
                // it; refusals stay counters. Staged copy of one
                // 64 B slot; zero-alloc (SlotCapture policy).
                if let Some(cap) = self.order_capture.as_deref_mut() {
                    cap.append(&order);
                }
                self.recent_orders.push(order);
                Ok(())
            }
            Err(e) => {
                if let Some(g) = self.guard.as_deref_mut() {
                    g.forget(order.strategy_id, order.client_oid);
                }
                Err(submit_err_of(e))
            }
        }
    }

    /// **E5 — take one resting order back.**
    ///
    /// Captured like a submit, and for the same reason: the capture
    /// is what an offline replay reconstructs the boot from, and a
    /// replay that never learns the quote was pulled fills an order
    /// the engine no longer had. `CancelReq::as_record` is the one
    /// place that builds the slot.
    ///
    /// **Captured only on success**, exactly as a submit is staged
    /// only after the dispatcher takes it — capture-what-was-accepted.
    /// A refused cancel left the book alone, so a record of it would
    /// describe something that did not happen.
    ///
    /// No decide-latency record — `decide` measures the time a
    /// strategy spent between `ctx.now_ns()` and its submit, and a
    /// `CancelReq`'s `ts_ns` is bookkeeping the strategy is free to
    /// set from anywhere. Recording it would fold a made-up number
    /// into the histogram operators read.
    #[inline(always)]
    fn cancel(&mut self, req: CancelReq) -> Result<(), SubmitErr> {
        match self.disp.cancel(&req) {
            Ok(()) => {
                if let Some(g) = self.guard.as_deref_mut() {
                    g.on_cancel(&req);
                }
                self.lifecycle.cancels_ok = self.lifecycle.cancels_ok.wrapping_add(1);
                // COPY: a 64 B Order synthesised from a 24 B CancelReq —
                // there is no Order to borrow; the record does not
                // exist until this builds it. Then the two designed
                // slot copies: the capture stage and the /state ring.
                let rec = req.as_record();
                if let Some(cap) = self.order_capture.as_deref_mut() {
                    cap.append(&rec);
                }
                self.recent_orders.push(rec);
                Ok(())
            }
            Err(e) => {
                self.lifecycle.cancels_err = self.lifecycle.cancels_err.wrapping_add(1);
                Err(submit_err_of(e))
            }
        }
    }

    /// **E5, LAW E-7 — replace a resting order in place.**
    ///
    /// Captured like a submit — but as a MODIFY record, never as a
    /// second place. A replay that saw two places would model two
    /// resting orders where the engine had one that moved, which is
    /// worse than seeing nothing at all. `ModifyReq` stamps the verb
    /// and the previous id at construction, so the record cannot be
    /// built untagged.
    #[inline(always)]
    fn modify(&mut self, prev_client_oid: u64, order: Order) -> Result<(), SubmitErr> {
        let req = ModifyReq::new(prev_client_oid, order);
        // The replacement is judged without the order it replaces, which comes
        // back if either the guard or the arm says no.
        let mut old = None;
        if let Some(g) = self.guard.as_deref_mut() {
            old = g.take(order.strategy_id, prev_client_oid);
            if !g.admit(req.order()) {
                g.put_back(old);
                return Err(SubmitErr::Refused);
            }
        }
        match self.disp.modify(&req) {
            Ok(()) => {
                self.lifecycle.modifies_ok = self.lifecycle.modifies_ok.wrapping_add(1);
                // The replacement IS the record (the verb and the
                // previous id are stamped on it): borrowed straight
                // into the capture, no intermediate `Order` copy.
                // COPY: one 64 B POD into the capture stage and the
                // /state ring — the designed publish copies.
                if let Some(cap) = self.order_capture.as_deref_mut() {
                    cap.append(req.order());
                }
                self.recent_orders.push(*req.order());
                Ok(())
            }
            Err(e) => {
                if let Some(g) = self.guard.as_deref_mut() {
                    g.forget(req.order().strategy_id, req.order().client_oid);
                    g.put_back(old);
                }
                self.lifecycle.modifies_err = self.lifecycle.modifies_err.wrapping_add(1);
                Err(submit_err_of(e))
            }
        }
    }

    #[inline(always)]
    fn now_ns(&self) -> NsTs {
        self.now
    }

    /// XMM XH4f (D7): slot `slot`'s health from the dispatcher, at the
    /// callback's clock.
    #[inline(always)]
    fn exec_health_of(&self, slot: u8) -> core_types::ExecHealth {
        self.disp.exec_health(slot, self.now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clob_dispatcher::{DispatchError, DispatchStats, PaperDispatcher};
    use core_ring::{Producer, Ring};
    use core_types::{Price, Qty, Side};

    #[derive(Default)]
    struct Counter {
        ticks: u32,
        signals: u32,
        fills: u32,
        ai_cmds: u32,
        /// Venue events delivered via `on_venue_event` (WS10-A).
        events: u32,
        /// v0 of the most recent delivered event — pins payload
        /// pass-through.
        last_event_v0: i64,
        /// Depth snapshots delivered via `on_depth` (WS10-B).
        depths: u32,
        /// Best-bid px of the most recent snapshot — pins payload
        /// pass-through.
        last_depth_bid_px: i64,
        /// Options records delivered via `on_opt_summary` (VM2 V2).
        opts: u32,
        /// Mark IV of the most recent record — pins payload
        /// pass-through.
        last_opt_iv: i64,
        /// Ruleset tables delivered via `on_ruleset_table` (8g §6).
        tables: u32,
        /// Epoch of the most recent delivered table — pins in-ring
        /// delivery order (the receiver keeps the last = supersede).
        last_table_epoch: u32,
        /// `tables` observed when the FIRST AiCmd dispatched — pins
        /// the §6 pop-precedes-AI-drain same-iteration ordering.
        tables_at_first_ai: u32,
        /// Trade prints delivered via `on_trade` (XMM XH1).
        trades: u32,
        /// tid of the most recent print — pins payload pass-through.
        last_trade_tid: u64,
        /// `ticks` observed when the FIRST print arrived — pins the
        /// tick-lanes-then-trade-lane order within one iteration.
        ticks_at_first_trade: u32,
        /// Order events delivered via `on_order_event` (XMM XH1).
        order_events: u32,
        /// `(kind, reason)` of the most recent event — pins pass-through.
        last_order_event: (u8, u8),
        /// `fills` observed when the FIRST order event arrived — pins
        /// the fill-lanes-then-order-event-lane order (E6).
        fills_at_first_order_event: u32,
    }

    impl strategy_core::StrategyCounters for Counter {}

    impl Strategy for Counter {
        fn on_start<C: Ctx>(&mut self, _ctx: &mut C) -> Result<(), StrategyError> {
            Ok(())
        }
        fn on_tick<C: Ctx>(&mut self, _t: &Tick, _ctx: &mut C) {
            self.ticks += 1;
        }
        fn on_signal<C: Ctx>(&mut self, _s: &Signal, _ctx: &mut C) {
            self.signals += 1;
        }
        fn on_fill<C: Ctx>(&mut self, _f: &Fill, _ctx: &mut C) {
            self.fills += 1;
        }
        fn on_ai<C: Ctx>(&mut self, _cmd: &AiCmd, _ctx: &mut C) {
            if self.ai_cmds == 0 {
                self.tables_at_first_ai = self.tables;
            }
            self.ai_cmds += 1;
        }
        fn on_venue_event<C: Ctx>(&mut self, e: &ChannelEvent, _ctx: &mut C) {
            self.events += 1;
            self.last_event_v0 = e.v0;
        }
        fn on_depth<C: Ctx>(&mut self, d: &DepthTopK, _ctx: &mut C) {
            self.depths += 1;
            self.last_depth_bid_px = d.bids[0].px_1e6;
        }
        fn on_opt_summary<C: Ctx>(&mut self, o: &core_types::OptSummary, _ctx: &mut C) {
            self.opts += 1;
            self.last_opt_iv = o.mark_iv_1e9;
        }
        fn on_ruleset_table(&mut self, table: &core_types::RuleTableV2) {
            self.tables += 1;
            self.last_table_epoch = table.epoch;
        }
        fn on_trade<C: Ctx>(&mut self, t: &TradePrint, _ctx: &mut C) {
            if self.trades == 0 {
                self.ticks_at_first_trade = self.ticks;
            }
            self.trades += 1;
            self.last_trade_tid = t.tid;
        }
        fn on_order_event<C: Ctx>(&mut self, e: &OrderEvent, _ctx: &mut C) {
            if self.order_events == 0 {
                self.fills_at_first_order_event = self.fills;
            }
            self.order_events += 1;
            self.last_order_event = (e.kind, e.reason);
        }
        fn on_timer<C: Ctx>(&mut self, _n: NsTs, _ctx: &mut C) {}
        fn timer_period_ns(&self) -> u64 {
            u64::MAX
        }
        fn on_stop<C: Ctx>(&mut self, _ctx: &mut C) {}
    }

    fn mk_trade(tid: u64) -> TradePrint {
        TradePrint::new(
            0,
            VenueId::Hyperliquid,
            core_types::make_symbol_id(VenueId::Hyperliquid, 1),
            tid,
            0,
            187_000_000,
            1_000_000,
            core_types::TRADE_AGGRESSOR_SELL,
        )
    }

    fn mk_order_event(oid: u64, kind: u8, reason: u8) -> OrderEvent {
        OrderEvent::new(
            0,
            VenueId::Hyperliquid,
            core_types::make_symbol_id(VenueId::Hyperliquid, 1),
            oid,
            6,
            kind,
            reason,
            0,
        )
    }

    /// XMM XH1: prints reach `on_trade` in ring order, AFTER the tick
    /// lanes of the same iteration, and count as consumed work.
    #[test]
    fn trade_lane_reaches_on_trade_after_the_tick_lanes() {
        let (mut eng, mut tp, _ep, _sp, _fp, _ap, _tblp) = build_engine();
        let (mut trp, trc) = Ring::<TradePrint, TRADE_RING_SIZE>::new().split();
        eng.set_trade_lane(trc);
        eng.start().unwrap();
        assert!(tp[VenueId::Hyperliquid as usize].try_push_ref(&mk_tick(VenueId::Hyperliquid, 1, 1)));
        assert!(tp[VenueId::Hyperliquid as usize].try_push_ref(&mk_tick(VenueId::Hyperliquid, 1, 2)));
        for tid in 1..=3u64 {
            assert!(trp.try_push_ref(&mk_trade(tid)));
        }
        let consumed = eng.tick(16);
        assert_eq!(consumed, 5, "two ticks and three prints are work");
        assert_eq!(eng.trades_dispatched, 3);
        assert_eq!(eng.strategy().trades, 3);
        assert_eq!(eng.strategy().last_trade_tid, 3, "ring order");
        assert_eq!(eng.strategy().ticks_at_first_trade, 2, "tick lanes first");
    }

    /// XMM XH2: the paper dispatcher sees a print before `on_trade`, and
    /// the queue law's order events reach `on_order_event` after the
    /// fill pump of the same iteration.
    #[test]
    fn paper_queue_fills_and_order_events_reach_the_member() {
        let (mut eng, mut tp, _ep, _sp, _fp, _ap, _tblp) = build_engine();
        let (mut trp, trc) = Ring::<TradePrint, TRADE_RING_SIZE>::new().split();
        eng.set_trade_lane(trc);
        eng.start().unwrap();
        let sym = core_types::make_symbol_id(VenueId::Hyperliquid, 1);
        eng.dispatcher_mut().track_queue_sym(sym);
        // Emitted at 0: it lands at the first book after Δ_hl, and the
        // engine clock is far past that.
        let mut o = Order::new(
            0,
            VenueId::Hyperliquid,
            sym,
            core_types::Side::Bid,
            0,
            Price::from_raw(187_000_000),
            Qty::from_raw(1_000_000),
            5,
        )
        .with_post_only();
        o.strategy_id = 6;
        eng.dispatcher_mut().submit(&o).unwrap();
        let book = Tick::new(
            0,
            VenueId::Hyperliquid,
            sym,
            1,
            Price::from_raw(187_000_000),
            Qty::from_raw(0),
            Price::from_raw(188_000_000),
            Qty::from_raw(1_000_000),
        );
        assert!(tp[VenueId::Hyperliquid as usize].try_push_ref(&book));
        // A seller takes 1.0 at 187: nothing shown ahead, so it is ours.
        assert!(trp.try_push_ref(&mk_trade(1)));
        eng.tick(16);
        assert_eq!(eng.fills_dispatched, 1, "the queue fill is pumped");
        assert_eq!(eng.order_events_dispatched, 2, "RESTING, then FILLED");
        assert_eq!(
            eng.strategy().last_order_event,
            (core_types::ORDER_EVENT_FILLED, core_types::ORDER_EVENT_REASON_NONE)
        );
        assert_eq!(eng.dispatcher().open_orders(), 0);
        // Failure mode: a dispatcher with nothing to say costs one call.
        assert_eq!(eng.tick(16), 0);
        assert_eq!(eng.order_events_dispatched, 2);
    }

    /// The trade lane obeys the per-lane budget, and a backlog drains
    /// across iterations.
    #[test]
    fn trade_lane_budget_caps_one_iteration() {
        let (mut eng, _tp, _ep, _sp, _fp, _ap, _tblp) = build_engine();
        let (mut trp, trc) = Ring::<TradePrint, TRADE_RING_SIZE>::new().split();
        eng.set_trade_lane(trc);
        eng.start().unwrap();
        for tid in 1..=5u64 {
            assert!(trp.try_push_ref(&mk_trade(tid)));
        }
        assert_eq!(eng.tick(2), 2);
        assert_eq!(eng.trades_dispatched, 2);
        eng.tick(16);
        assert_eq!(eng.trades_dispatched, 5);
        assert_eq!(eng.strategy().last_trade_tid, 5);
    }

    /// Failure mode: an engine with neither lane attached — every boot
    /// before XH1 — dispatches nothing to either hook and reports no
    /// work, and a producer-dropped lane reads empty forever.
    #[test]
    fn unattached_or_dropped_xmm_lanes_do_nothing() {
        let (mut eng, _tp, _ep, _sp, _fp, _ap, _tblp) = build_engine();
        eng.start().unwrap();
        assert_eq!(eng.tick(16), 0);
        assert_eq!((eng.trades_dispatched, eng.order_events_dispatched), (0, 0));
        let (trp, trc) = Ring::<TradePrint, TRADE_RING_SIZE>::new().split();
        let (oep, oec) = Ring::<OrderEvent, ORDER_EVENT_RING_SIZE>::new().split();
        drop(trp);
        drop(oep);
        eng.set_trade_lane(trc);
        eng.set_order_event_lane(oec);
        assert_eq!(eng.tick(16), 0);
        assert_eq!(eng.strategy().trades, 0);
        assert_eq!(eng.strategy().order_events, 0);
    }

    /// XMM XH1: order events reach `on_order_event` unchanged, AFTER
    /// the fill lanes of the same iteration (E6: a fill waiting this
    /// iteration is booked before a member can act on an order event),
    /// under the same budget.
    #[test]
    fn order_event_lane_reaches_on_order_event_after_the_fill_lanes() {
        let (mut eng, _tp, _ep, _sp, mut fp, _ap, _tblp) = build_engine();
        let (mut oep, oec) = Ring::<OrderEvent, ORDER_EVENT_RING_SIZE>::new().split();
        eng.set_order_event_lane(oec);
        eng.start().unwrap();
        assert!(fp[0].try_push_ref(&Fill::new(
            10,
            7,
            Side::Bid,
            Price::from_raw(1),
            Qty::from_raw(1),
            99,
        )));
        assert!(oep.try_push_ref(&mk_order_event(
            7,
            core_types::ORDER_EVENT_RESTING,
            core_types::ORDER_EVENT_REASON_NONE
        )));
        assert!(oep.try_push_ref(&mk_order_event(
            8,
            core_types::ORDER_EVENT_REJECTED,
            core_types::ORDER_EVENT_REASON_BAD_ALO_PX
        )));
        assert!(oep.try_push_ref(&mk_order_event(
            9,
            core_types::ORDER_EVENT_CANCELED,
            core_types::ORDER_EVENT_REASON_CANCEL_REQUESTED
        )));
        assert_eq!(eng.tick(2), 3, "one fill and a budget of two events");
        assert_eq!(eng.order_events_dispatched, 2);
        assert_eq!(eng.strategy().fills_at_first_order_event, 1, "fill lanes first");
        assert_eq!(
            eng.strategy().last_order_event,
            (core_types::ORDER_EVENT_REJECTED, core_types::ORDER_EVENT_REASON_BAD_ALO_PX)
        );
        eng.tick(16);
        assert_eq!(eng.order_events_dispatched, 3);
        assert_eq!(
            eng.strategy().last_order_event,
            (core_types::ORDER_EVENT_CANCELED, core_types::ORDER_EVENT_REASON_CANCEL_REQUESTED)
        );
    }

    /// XMM XH5d: every order event the engine drains is staged to the
    /// capture before the member sees it, and reads back as written — the
    /// venue's time with it.
    #[test]
    fn events_capture_stages_every_drained_order_event() {
        let dir = std::env::temp_dir().join(format!("xh5d_engine_events_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(ENGINE_EVENTS_FILE);
        let (mut eng, _tp, _ep, _sp, _fp, _ap, _tblp) = build_engine();
        let (mut oep, oec) = Ring::<OrderEvent, ORDER_EVENT_RING_SIZE>::new().split();
        eng.set_order_event_lane(oec);
        eng.set_event_capture(
            core_io::SlotCapture::open(&path, core_io::SlotKind::OrderEvent, 7).unwrap(),
        );
        eng.start().unwrap();
        let mut stamped = mk_order_event(
            7,
            core_types::ORDER_EVENT_RESTING,
            core_types::ORDER_EVENT_REASON_NONE,
        );
        stamped.venue_time_ms = 1_791_000_000_000;
        assert!(oep.try_push_ref(&stamped));
        assert!(oep.try_push_ref(&mk_order_event(
            8,
            core_types::ORDER_EVENT_CANCELED,
            core_types::ORDER_EVENT_REASON_CANCEL_REQUESTED
        )));
        eng.tick(16);
        assert_eq!(eng.order_events_dispatched, 2);
        assert_eq!(
            (eng.event_capture_records(), eng.event_capture_io_errors()),
            (2, 0)
        );
        eng.stop();
        let r = core_io::PmlrReader::<OrderEvent>::open(&path).unwrap();
        assert_eq!(r.slot_kind(), core_io::SlotKind::OrderEvent);
        assert_eq!(r.len(), 2);
        assert_eq!(
            r.records()[0],
            stamped,
            "as written, the venue's time with it"
        );
        assert_eq!(r.records()[1].kind, core_types::ORDER_EVENT_CANCELED);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn mk_tick(venue: VenueId, sym: u32, seq: u32) -> Tick {
        Tick::new(
            0,
            venue,
            sym,
            seq,
            Price::from_raw(0),
            Qty::from_raw(0),
            Price::from_raw(0),
            Qty::from_raw(0),
        )
    }

    /// `N` freshly split rings of one slot type — built over the lane
    /// count, so a new lane (HC1: tick lane 7, opt lane 3) is not an
    /// edit here. Test-only (allocates).
    #[allow(clippy::type_complexity)]
    fn split_lanes<T: Copy, const CAP: usize, const N: usize>(
    ) -> ([Producer<T, CAP>; N], [Consumer<T, CAP>; N]) {
        let (ps, cs): (Vec<_>, Vec<_>) = (0..N).map(|_| Ring::<T, CAP>::new().split()).unzip();
        match (ps.try_into(), cs.try_into()) {
            (Ok(ps), Ok(cs)) => (ps, cs),
            _ => unreachable!("exactly N rings were split"),
        }
    }

    fn split_tick_lanes() -> (
        [Producer<Tick, TICK_RING_SIZE>; NUM_TICK_LANES],
        [Consumer<Tick, TICK_RING_SIZE>; NUM_TICK_LANES],
    ) {
        split_lanes()
    }

    fn split_event_lanes() -> (
        [Producer<ChannelEvent, EVENT_RING_SIZE>; NUM_EVENT_LANES],
        [Consumer<ChannelEvent, EVENT_RING_SIZE>; NUM_EVENT_LANES],
    ) {
        split_lanes()
    }

    fn split_depth_lanes() -> (
        [Producer<DepthTopK, DEPTH_RING_SIZE>; NUM_DEPTH_LANES],
        [Consumer<DepthTopK, DEPTH_RING_SIZE>; NUM_DEPTH_LANES],
    ) {
        split_lanes()
    }

    fn split_opt_lanes() -> (
        [Producer<OptSummary, OPT_RING_SIZE>; NUM_OPT_LANES],
        [Consumer<OptSummary, OPT_RING_SIZE>; NUM_OPT_LANES],
    ) {
        split_lanes()
    }

    fn split_fill_lanes() -> (
        [Producer<Fill, FILL_RING_SIZE>; NUM_FILL_LANES],
        [Consumer<Fill, FILL_RING_SIZE>; NUM_FILL_LANES],
    ) {
        split_lanes()
    }

    /// Build an engine plus producer halves for every lane. Tick
    /// producers are indexed by `VenueId as usize`, fill producers
    /// by [`fill_lane_of`]; the last producer feeds the 8g ruleset
    /// table lane.
    #[allow(clippy::type_complexity)]
    fn build_engine() -> (
        Engine<Counter, PaperDispatcher>,
        [Producer<Tick, TICK_RING_SIZE>; NUM_TICK_LANES],
        [Producer<ChannelEvent, EVENT_RING_SIZE>; NUM_EVENT_LANES],
        Producer<Signal, SIGNAL_RING_SIZE>,
        [Producer<Fill, FILL_RING_SIZE>; NUM_FILL_LANES],
        Producer<AiCmd, AI_RING_SIZE>,
        Producer<RuleTableSlot, RULE_TABLE_RING_SLOTS>,
    ) {
        let (tp, tc) = split_tick_lanes();
        let (ep, ec) = split_event_lanes();
        // Depth + opt producers deliberately dropped — the dedicated
        // depth/opt tests build their own engines with live producers.
        let (_dp, dc) = split_depth_lanes();
        let (_op, oc) = split_opt_lanes();
        let sig_ring: std::sync::Arc<Ring<Signal, SIGNAL_RING_SIZE>> = Ring::new();
        let (sp, sc) = sig_ring.split();
        let (fp, fc) = split_fill_lanes();
        let (ap, ac) = Ring::<AiCmd, AI_RING_SIZE>::new().split();
        let (tblp, tblc) = Ring::<RuleTableSlot, RULE_TABLE_RING_SLOTS>::new().split();

        let strat = Counter::default();
        let disp = PaperDispatcher::new();
        let eng = Engine::new(
            strat,
            disp,
            tc,
            ec,
            dc,
            oc,
            sc,
            fc,
            ac,
            Arc::new(AiIngressStatus::new()),
            tblc,
        );
        (eng, tp, ep, sp, fp, ap, tblp)
    }

    #[test]
    fn engine_drains_polymarket_tick_lane() {
        let (mut eng, mut tp, _ep, _sp, _fp, _ap, _tblp) = build_engine();
        eng.start().unwrap();
        for i in 0..3u32 {
            assert!(tp[VenueId::Polymarket as usize].try_push_ref(&mk_tick(
                VenueId::Polymarket,
                1,
                i + 1
            )));
        }
        eng.tick(16);
        assert_eq!(eng.iterations, 1);
        assert_eq!(eng.ticks_dispatched, 3);
    }

    #[test]
    fn engine_drains_every_lane_per_iteration() {
        let (mut eng, mut tp, _ep, _sp, _fp, _ap, _tblp) = build_engine();
        eng.start().unwrap();
        let venues = [
            VenueId::Polymarket,
            VenueId::Binance,
            VenueId::Okx,
            VenueId::Deribit,
            VenueId::Hyperliquid,
        ];
        let mut i = 0;
        while i < venues.len() {
            let v = venues[i];
            assert!(tp[v as usize].try_push_ref(&mk_tick(v, core_types::make_symbol_id(v, 1), 1)));
            i += 1;
        }
        eng.tick(16);
        assert_eq!(eng.ticks_dispatched, 5, "one tick per venue lane");
    }

    #[test]
    fn engine_respects_max_per_ring_cap_per_lane() {
        let (mut eng, mut tp, _ep, _sp, _fp, _ap, _tblp) = build_engine();
        eng.start().unwrap();
        for i in 0..10u32 {
            assert!(tp[0].try_push_ref(&mk_tick(VenueId::Polymarket, 1, i + 1)));
            assert!(tp[2].try_push_ref(&mk_tick(VenueId::Okx, 2, i + 1)));
        }
        eng.tick(3);
        // 3 drained per lane on this iteration; the rest stay queued.
        assert_eq!(eng.ticks_dispatched, 6);
        eng.tick(16);
        assert_eq!(eng.ticks_dispatched, 20);
    }

    /// A dispatcher that counts its idle moments and reports work
    /// the way a live arm does.
    #[derive(Debug, Default)]
    struct IdleCounter {
        idles: usize,
        busy: bool,
    }
    impl OrderDispatch for IdleCounter {
        fn cancel(&mut self, _r: &core_types::CancelReq) -> Result<(), DispatchError> {
            Err(DispatchError::Unsupported)
        }
        fn modify(&mut self, _r: &core_types::ModifyReq) -> Result<(), DispatchError> {
            Err(DispatchError::Unsupported)
        }
        fn submit(&mut self, _o: &Order) -> Result<(), DispatchError> {
            Ok(())
        }
        fn try_next_fill(&mut self) -> Option<Fill> {
            None
        }
        fn stats(&self) -> DispatchStats {
            DispatchStats::default()
        }
        fn on_idle(&mut self) -> bool {
            self.idles += 1;
            self.busy
        }
    }

    fn engine_with<D: OrderDispatch>(
        disp: D,
    ) -> (
        Engine<Counter, D>,
        [Producer<Tick, TICK_RING_SIZE>; NUM_TICK_LANES],
        [Producer<Fill, FILL_RING_SIZE>; NUM_FILL_LANES],
    ) {
        let (tp, tc) = split_tick_lanes();
        let (_ep, ec) = split_event_lanes();
        let (_dp, dc) = split_depth_lanes();
        let (_op, oc) = split_opt_lanes();
        let (_sp, sc) = Ring::<Signal, SIGNAL_RING_SIZE>::new().split();
        let (fp, fc) = split_fill_lanes();
        let (_ap, ac) = Ring::<AiCmd, AI_RING_SIZE>::new().split();
        let (_tblp, tblc) = Ring::<RuleTableSlot, RULE_TABLE_RING_SLOTS>::new().split();
        let eng = Engine::new(
            Counter::default(),
            disp,
            tc,
            ec,
            dc,
            oc,
            sc,
            fc,
            ac,
            Arc::new(AiIngressStatus::new()),
            tblc,
        );
        (eng, tp, fp)
    }

    /// **E6 commit 3a — the number the `--exec` loop gates its idle
    /// driver on.**
    ///
    /// `tick` returned `()` and the loop had no way to tell a quiet
    /// iteration from a busy one, so the live arm's socket work had
    /// nothing to hang off.
    #[test]
    fn tick_reports_how_much_it_dispatched() {
        let (mut eng, mut tp, mut fp) = engine_with(IdleCounter::default());
        eng.start().unwrap();
        assert_eq!(eng.tick(16), 0, "an empty engine dispatched nothing");

        assert!(tp[VenueId::Polymarket as usize].try_push_ref(&Tick::new(
            1,
            VenueId::Polymarket,
            7,
            0,
            Price::from_raw(1),
            Qty::from_raw(1),
            Price::from_raw(2),
            Qty::from_raw(1),
        )));
        let f = Fill::new(10, 7, Side::Bid, Price::from_raw(1), Qty::from_raw(1), 99);
        assert!(fp[0].try_push_ref(&f));
        assert!(fp[3].try_push_ref(&f));
        assert_eq!(eng.tick(16), 3, "one tick and two fills");
        assert_eq!(eng.tick(16), 0, "and the rings are empty again");
    }

    /// **Every lane the loop drains must count as work.**
    ///
    /// The first cut differenced the `*_dispatched` counters, which
    /// count what reached a MEMBER: it summed five of the eight
    /// lanes, three had no counter at all, and two AI outcomes
    /// (expired, malformed) have none by construction. The cli gates
    /// its blocking venue work on this reading zero, so a market busy
    /// on a missed lane — or a producer flooding malformed commands —
    /// would have read as idle and driven an HTTPS round trip every
    /// time round the loop.
    ///
    /// It counts CONSUMPTION now. This pushes one item into every
    /// lane `tick` drains and asserts the count matches what was
    /// pushed, so a new lane that forgets to count fails here.
    #[test]
    fn tick_reports_every_lane_it_drains() {
        let (tp, tc) = split_tick_lanes();
        let (mut ep, ec) = split_event_lanes();
        let (mut dp, dc) = split_depth_lanes();
        let (mut op, oc) = split_opt_lanes();
        let (sp, sc) = Ring::<Signal, SIGNAL_RING_SIZE>::new().split();
        let (mut fp, fc) = split_fill_lanes();
        let (ap, ac) = Ring::<AiCmd, AI_RING_SIZE>::new().split();
        let (mut tblp, tblc) = Ring::<RuleTableSlot, RULE_TABLE_RING_SLOTS>::new().split();
        let mut eng = Engine::new(
            Counter::default(),
            IdleCounter::default(),
            tc,
            ec,
            dc,
            oc,
            sc,
            fc,
            ac,
            Arc::new(AiIngressStatus::new()),
            tblc,
        );
        eng.start().unwrap();
        let mut tp = tp;
        let mut sp = sp;
        let mut ap = ap;

        // One item into every lane `tick` drains, counted as we go so
        // the expectation cannot silently drift from what was pushed.
        let mut pushed = 0usize;

        assert!(tp[VenueId::Polymarket as usize].try_push_ref(&Tick::new(
            1,
            VenueId::Polymarket,
            7,
            0,
            Price::from_raw(1),
            Qty::from_raw(1),
            Price::from_raw(2),
            Qty::from_raw(1),
        )));
        pushed += 1;

        assert!(sp.try_push_ref(&Signal::new(
            2,
            7,
            core_types::LatencyClass::Hot,
            0,
            [0u8; 40]
        )));
        pushed += 1;

        assert!(fp[0].try_push_ref(&Fill::new(
            10,
            7,
            Side::Bid,
            Price::from_raw(1),
            Qty::from_raw(1),
            99,
        )));
        pushed += 1;

        assert!(
            ep[tick_lane_of(VenueId::Hyperliquid).unwrap()].try_push_ref(&mk_funding_event(
                VenueId::Hyperliquid,
                9,
                10
            ))
        );
        pushed += 1;

        assert!(dp[depth_lane_of(VenueId::Okx).unwrap()].try_push_ref(&DepthTopK::EMPTY));
        pushed += 1;

        assert!(
            op[opt_lane_of(VenueId::Okx).unwrap()].try_push_ref(&OptSummary::new(
                3,
                VenueId::Okx,
                7,
                0,
                1,
                1,
                1,
                1,
                1,
                1,
                1,
                1,
            ))
        );
        pushed += 1;

        assert!(tblp.try_push_ref(&mk_table(1)));
        pushed += 1;

        assert!(ap.try_push_ref(&AiCmd::new(
            4,
            1,
            7,
            1,
            1,
            0,
            core_types::AiCmdKind::Heartbeat,
            VenueId::Polymarket,
            0,
            0,
            0,
            0,
        )));
        pushed += 1;

        assert_eq!(
            eng.tick(16),
            pushed,
            "a lane the loop drains is not counted as work"
        );
        assert_eq!(eng.tick(16), 0, "and everything is drained");
    }

    /// **The live arm's only thread, on the `--exec` path.**
    ///
    /// `DispatcherWorker::run` drives `on_idle` for the legacy
    /// Polymarket `--live` path. The `--exec` path has no worker, so
    /// without this forward the venue's user-event socket never
    /// pumps, the reconciler never runs and the budget never
    /// persists — on the one path that can arm Hyperliquid.
    #[test]
    fn the_engine_can_drive_the_dispatchers_idle_moment() {
        let (mut eng, _tp, _fp) = engine_with(IdleCounter::default());
        eng.start().unwrap();
        assert!(!eng.drive_dispatcher_idle(), "it reported no work");
        assert!(!eng.drive_dispatcher_idle());
        assert_eq!(eng.dispatcher().idles, 2);
    }

    #[test]
    fn the_dispatchers_own_answer_about_having_worked_is_forwarded() {
        // The loop uses it to decide whether to sleep in the legacy
        // path; a forward that swallowed it would throttle a busy
        // user-event stream to one message per backoff.
        let (mut eng, _tp, _fp) = engine_with(IdleCounter {
            idles: 0,
            busy: true,
        });
        eng.start().unwrap();
        assert!(eng.drive_dispatcher_idle());
    }

    #[test]
    fn engine_drains_fill_lanes() {
        let (mut eng, _tp, _ep, _sp, mut fp, _ap, _tblp) = build_engine();
        eng.start().unwrap();
        let f = Fill::new(10, 7, Side::Bid, Price::from_raw(1), Qty::from_raw(1), 99);
        assert!(fp[0].try_push_ref(&f)); // Polymarket fill lane
        assert!(fp[3].try_push_ref(&f)); // Hyperliquid fill lane
        eng.tick(16);
        assert_eq!(eng.fills_dispatched, 2);
        assert_eq!(eng.strategy().fills, 2);
    }

    /// WS10-A fixture: a funding event with a recognizable payload.
    fn mk_funding_event(venue: VenueId, sym: u32, rate_1e9: i64) -> ChannelEvent {
        ChannelEvent::new(
            1,
            venue,
            core_types::ChannelId::Funding,
            sym,
            0,
            1_700_000_000_000,
            rate_1e9,
            1_700_000_400_000,
        )
    }

    #[test]
    fn engine_drains_event_lanes_and_dispatches() {
        let (mut eng, _tp, mut ep, _sp, _fp, _ap, _tblp) = build_engine();
        eng.start().unwrap();
        // One funding event per producing venue (lane indices per
        // tick_lane_of: okx 2, deribit 3, bn 1, bybit 5, mexc 6).
        assert!(ep[2].try_push_ref(&mk_funding_event(VenueId::Okx, 7, 125)));
        assert!(ep[3].try_push_ref(&mk_funding_event(VenueId::Deribit, 8, -50)));
        assert!(ep[1].try_push_ref(&mk_funding_event(VenueId::Binance, 9, 10)));
        assert!(ep[5].try_push_ref(&mk_funding_event(VenueId::Bybit, 10, 99)));
        assert!(
            ep[tick_lane_of(VenueId::Mexc).unwrap()].try_push_ref(&mk_funding_event(
                VenueId::Mexc,
                11,
                77
            ))
        );
        eng.tick(16);
        assert_eq!(eng.events_dispatched, 5, "one event per producing lane");
        assert_eq!(eng.strategy().events, 5);
        // Lanes drain in fixed index order → the last delivered is
        // lane 6 (mexc); payload passes through untouched.
        assert_eq!(eng.strategy().last_event_v0, 77);
        // Ticks/fills untouched by the event path.
        assert_eq!(eng.ticks_dispatched, 0);
        assert_eq!(eng.fills_dispatched, 0);
    }

    #[test]
    fn engine_event_lanes_respect_budget_and_empty_is_noop() {
        let (mut eng, _tp, mut ep, _sp, _fp, _ap, _tblp) = build_engine();
        eng.start().unwrap();
        // Empty lanes: a tick() is a per-lane no-op.
        eng.tick(16);
        assert_eq!(eng.events_dispatched, 0);
        // Budget: 10 queued on one lane, budget 3 → 3 per iteration.
        for i in 0..10 {
            assert!(ep[2].try_push_ref(&mk_funding_event(VenueId::Okx, 7, i as i64)));
        }
        eng.tick(3);
        assert_eq!(eng.events_dispatched, 3, "budget caps one iteration");
        eng.tick(16);
        assert_eq!(
            eng.events_dispatched, 10,
            "backlog drains across iterations"
        );
    }

    #[test]
    fn engine_drains_depth_lanes_and_dispatches() {
        // WS10-B: own engine build — the shared harness drops depth
        // producers.
        let (_tp, tc) = split_tick_lanes();
        let (_ep, ec) = split_event_lanes();
        let (mut dp, dc) = split_depth_lanes();
        let (_op, oc) = split_opt_lanes();
        let (_sp, sc) = Ring::<Signal, SIGNAL_RING_SIZE>::new().split();
        let (_fp, fc) = split_fill_lanes();
        let (_ap, ac) = Ring::<AiCmd, AI_RING_SIZE>::new().split();
        let (_tblp, tblc) = Ring::<RuleTableSlot, RULE_TABLE_RING_SLOTS>::new().split();
        let mut eng = Engine::new(
            Counter::default(),
            PaperDispatcher::new(),
            tc,
            ec,
            dc,
            oc,
            sc,
            fc,
            ac,
            Arc::new(AiIngressStatus::new()),
            tblc,
        );
        eng.start().unwrap();

        let mut bids = [core_types::DepthLevel::EMPTY; core_types::DEPTH_K];
        bids[0] = core_types::DepthLevel {
            px_1e6: 65_000_010_000,
            qty_1e6: 1_000_000,
        };
        let d_okx = DepthTopK::new(
            1,
            VenueId::Okx,
            7,
            0,
            bids,
            [core_types::DepthLevel::EMPTY; core_types::DEPTH_K],
        );
        // Lane map: OKX = 0, Deribit = 1 (depth_lane_of).
        assert!(dp[depth_lane_of(VenueId::Okx).unwrap()].try_push_ref(&d_okx));
        assert!(dp[depth_lane_of(VenueId::Deribit).unwrap()].try_push_ref(&DepthTopK::EMPTY));
        eng.tick(16);
        assert_eq!(eng.depths_dispatched, 2, "one per depth lane");
        assert_eq!(eng.strategy().depths, 2);
        // Lanes drain in index order → deribit's EMPTY (bid px 0)
        // arrives last; okx's payload passed through en route.
        assert_eq!(eng.strategy().last_depth_bid_px, 0);
        assert_eq!(eng.ticks_dispatched, 0);
        // Empty lanes are per-iteration no-ops.
        eng.tick(16);
        assert_eq!(eng.depths_dispatched, 2);
    }

    /// PMJ J8: a dispatcher that counts the depth records it is shown.
    #[derive(Debug, Default)]
    struct DepthWitness {
        depths: usize,
        rolling: usize,
    }
    impl OrderDispatch for DepthWitness {
        fn cancel(&mut self, _r: &core_types::CancelReq) -> Result<(), DispatchError> {
            Err(DispatchError::Unsupported)
        }
        fn modify(&mut self, _r: &core_types::ModifyReq) -> Result<(), DispatchError> {
            Err(DispatchError::Unsupported)
        }
        fn submit(&mut self, _o: &Order) -> Result<(), DispatchError> {
            Ok(())
        }
        fn try_next_fill(&mut self) -> Option<Fill> {
            None
        }
        fn stats(&self) -> DispatchStats {
            DispatchStats::default()
        }
        fn observe_depth(&mut self, d: &DepthTopK, _now_ns: NsTs) {
            self.depths += 1;
            if d.venue == VenueId::Polymarket as u8 {
                self.rolling += 1;
            }
        }
    }

    /// PMJ J8 (R-PMJ-S23): every depth lane reaches the dispatcher; only the
    /// venue lanes (OKX, Deribit) reach the members — the rolling legs'
    /// lanes are the paper fill law's alone.
    #[test]
    fn rolling_depth_reaches_the_dispatcher_and_never_a_member() {
        let (_tp, tc) = split_tick_lanes();
        let (_ep, ec) = split_event_lanes();
        let (mut dp, dc) = split_depth_lanes();
        let (_op, oc) = split_opt_lanes();
        let (_sp, sc) = Ring::<Signal, SIGNAL_RING_SIZE>::new().split();
        let (_fp, fc) = split_fill_lanes();
        let (_ap, ac) = Ring::<AiCmd, AI_RING_SIZE>::new().split();
        let (_tblp, tblc) = Ring::<RuleTableSlot, RULE_TABLE_RING_SLOTS>::new().split();
        let mut eng = Engine::new(
            Counter::default(),
            DepthWitness::default(),
            tc,
            ec,
            dc,
            oc,
            sc,
            fc,
            ac,
            Arc::new(AiIngressStatus::new()),
            tblc,
        );
        eng.start().unwrap();
        let none = [core_types::DepthLevel::EMPTY; core_types::DEPTH_K];
        let pm = |ts: u64| DepthTopK::new(ts, VenueId::Polymarket, 4_096, 0, none, none);
        assert!(dp[PM15_DEPTH_LANE].try_push_ref(&pm(1)));
        assert!(dp[PM5_DEPTH_LANE].try_push_ref(&pm(2)));
        eng.tick(16);
        assert_eq!((eng.disp.depths, eng.disp.rolling), (2, 2));
        assert_eq!(eng.strategy().depths, 0, "no member sees a rolling leg's depth");
        assert_eq!(eng.depths_dispatched, 2);
        let okx = DepthTopK::new(3, VenueId::Okx, 7, 0, none, none);
        assert!(dp[depth_lane_of(VenueId::Okx).unwrap()].try_push_ref(&okx));
        // A Deribit record by name: `DepthTopK::EMPTY`'s venue byte is 0,
        // which is Polymarket's.
        let deribit = DepthTopK::new(4, VenueId::Deribit, 7, 0, none, none);
        assert!(dp[depth_lane_of(VenueId::Deribit).unwrap()].try_push_ref(&deribit));
        eng.tick(16);
        assert_eq!((eng.disp.depths, eng.disp.rolling), (4, 2));
        assert_eq!(eng.strategy().depths, 2, "the venue lanes reach both");
    }

    #[test]
    fn depth_lane_map_matches_layout() {
        assert_eq!(depth_lane_of(VenueId::Okx), Some(0));
        assert_eq!(depth_lane_of(VenueId::Deribit), Some(1));
        assert_eq!(depth_lane_of(VenueId::Polymarket), None);
        assert_eq!(depth_lane_of(VenueId::Binance), None);
        assert_eq!(depth_lane_of(VenueId::Hyperliquid), None);
        assert_eq!(depth_lane_of(VenueId::Bybit), None);
        assert_eq!(depth_lane_of(VenueId::Mexc), None);
        assert_eq!(depth_lane_of(VenueId::Ai), None);
        assert_eq!(depth_lane_of(VenueId::HyperEvm), None);
        assert_eq!(depth_lane_of(VenueId::Hypercall), None);
    }

    #[test]
    fn engine_drains_opt_lanes_and_dispatches() {
        // VM2 V2: own engine build — the shared harness drops opt
        // producers.
        let (_tp, tc) = split_tick_lanes();
        let (_ep, ec) = split_event_lanes();
        let (_dp, dc) = split_depth_lanes();
        let (mut op, oc) = split_opt_lanes();
        let (_sp, sc) = Ring::<Signal, SIGNAL_RING_SIZE>::new().split();
        let (_fp, fc) = split_fill_lanes();
        let (_ap, ac) = Ring::<AiCmd, AI_RING_SIZE>::new().split();
        let (_tblp, tblc) = Ring::<RuleTableSlot, RULE_TABLE_RING_SLOTS>::new().split();
        let mut eng = Engine::new(
            Counter::default(),
            PaperDispatcher::new(),
            tc,
            ec,
            dc,
            oc,
            sc,
            fc,
            ac,
            Arc::new(AiIngressStatus::new()),
            tblc,
        );
        eng.start().unwrap();

        let o_okx = core_types::OptSummary::new(
            1,
            VenueId::Okx,
            core_types::make_symbol_id(VenueId::Okx, 600),
            0,
            0,
            654_300_000, // IV 0.6543
            65_000_000_000_000,
            0,
            500_000_000,
            1,
            1,
            -1,
        );
        let o_dbt = core_types::OptSummary::new(
            2,
            VenueId::Deribit,
            core_types::make_symbol_id(VenueId::Deribit, 601),
            core_types::OPT_SUMMARY_FLAG_MARK_PX,
            41_500_000,
            700_000_000, // IV 0.70 — delivered last
            65_000_000_000_000,
            0,
            -400_000_000,
            2,
            3,
            -5,
        );
        // Lane map: OKX = 0, Deribit = 1, Binance = 2 (opt_lane_of).
        assert!(op[opt_lane_of(VenueId::Okx).unwrap()].try_push_ref(&o_okx));
        assert!(op[opt_lane_of(VenueId::Deribit).unwrap()].try_push_ref(&o_dbt));
        eng.tick(16);
        assert_eq!(eng.opts_dispatched, 2, "one per populated opt lane");
        assert_eq!(eng.strategy().opts, 2);
        // Lanes drain in index order → deribit's record arrives last;
        // okx's payload passed through en route.
        assert_eq!(eng.strategy().last_opt_iv, 700_000_000);
        assert_eq!(eng.ticks_dispatched, 0);
        // Empty lanes are per-iteration no-ops; budget shape matches
        // the other lanes.
        eng.tick(16);
        assert_eq!(eng.opts_dispatched, 2);
        for i in 0..10 {
            let mut o = o_okx;
            o.ts_ns = 10 + i;
            assert!(op[0].try_push_ref(&o));
        }
        eng.tick(3);
        assert_eq!(eng.opts_dispatched, 5, "budget caps one iteration");
        eng.tick(16);
        assert_eq!(eng.opts_dispatched, 12, "backlog drains across iterations");
    }

    #[test]
    fn opt_lane_map_matches_layout() {
        assert_eq!(opt_lane_of(VenueId::Okx), Some(0));
        assert_eq!(opt_lane_of(VenueId::Deribit), Some(1));
        assert_eq!(opt_lane_of(VenueId::Binance), Some(2));
        assert_eq!(opt_lane_of(VenueId::Polymarket), None);
        assert_eq!(opt_lane_of(VenueId::Hyperliquid), None);
        assert_eq!(opt_lane_of(VenueId::Bybit), None);
        assert_eq!(opt_lane_of(VenueId::Mexc), None);
        assert_eq!(opt_lane_of(VenueId::Ai), None);
        assert_eq!(opt_lane_of(VenueId::HyperEvm), None);
        // HC1: the REST `/options-summary` mark row, lane 3.
        assert_eq!(opt_lane_of(VenueId::Hypercall), Some(3));
        // The last options venue occupies the last lane — no gaps.
        assert_eq!(NUM_OPT_LANES, 4);
    }

    /// Dispatcher that emits one queued fill — proves the D3 pump.
    struct OneFillDispatcher {
        fill: Option<Fill>,
        stats: DispatchStats,
    }

    impl OrderDispatch for OneFillDispatcher {
        fn cancel(&mut self, _r: &core_types::CancelReq) -> Result<(), DispatchError> {
            Err(DispatchError::Unsupported)
        }
        fn modify(&mut self, _r: &core_types::ModifyReq) -> Result<(), DispatchError> {
            Err(DispatchError::Unsupported)
        }
        fn submit(&mut self, _o: &Order) -> Result<(), DispatchError> {
            Ok(())
        }
        fn try_next_fill(&mut self) -> Option<Fill> {
            self.fill.take()
        }
        fn stats(&self) -> DispatchStats {
            self.stats
        }
    }

    #[test]
    fn engine_pumps_dispatcher_fills_d3() {
        let (_tp, tc) = split_tick_lanes();
        let (_sig_p, sc) = Ring::<Signal, SIGNAL_RING_SIZE>::new().split();
        let (_ep, ec) = split_event_lanes();
        let (_dp, dc) = split_depth_lanes();
        let (_op, oc) = split_opt_lanes();
        let (_fp, fc) = split_fill_lanes();
        let disp = OneFillDispatcher {
            fill: Some(Fill::new(
                5,
                3,
                Side::Ask,
                Price::from_raw(2),
                Qty::from_raw(1),
                42,
            )),
            stats: DispatchStats::default(),
        };
        let strat = Counter::default();
        let (_ap, ac) = Ring::<AiCmd, AI_RING_SIZE>::new().split();
        let (_tblp, tblc) = Ring::<RuleTableSlot, RULE_TABLE_RING_SLOTS>::new().split();
        let mut eng = Engine::new(
            strat,
            disp,
            tc,
            ec,
            dc,
            oc,
            sc,
            fc,
            ac,
            Arc::new(AiIngressStatus::new()),
            tblc,
        );
        eng.start().unwrap();
        eng.tick(16);
        assert_eq!(
            eng.fills_dispatched, 1,
            "dispatcher fill must reach on_fill"
        );
        assert_eq!(eng.strategy().fills, 1);
    }

    #[test]
    fn fill_lane_map_matches_layout() {
        assert_eq!(fill_lane_of(VenueId::Polymarket), Some(0));
        assert_eq!(fill_lane_of(VenueId::Okx), Some(1));
        assert_eq!(fill_lane_of(VenueId::Deribit), Some(2));
        assert_eq!(fill_lane_of(VenueId::Hyperliquid), Some(3));
        assert_eq!(fill_lane_of(VenueId::Binance), Some(4));
        assert_eq!(fill_lane_of(VenueId::Ai), None);
        // HYPARB: AMM fills are paper fills — never a lane.
        assert_eq!(fill_lane_of(VenueId::HyperEvm), None);
        assert_eq!(fill_lane_of(VenueId::Bybit), None);
        // MX2 / O-MX1: MEXC is data-only — never a fill lane.
        assert_eq!(fill_lane_of(VenueId::Mexc), None);
        assert_eq!(fill_lane_of(VenueId::HyperEvm), None);
        // HC1 / O-HC1: Hypercall is data-only — no fill lane until HC9.
        assert_eq!(fill_lane_of(VenueId::Hypercall), None);
    }

    #[test]
    fn tick_lane_map_matches_layout() {
        assert_eq!(tick_lane_of(VenueId::Polymarket), Some(0));
        assert_eq!(tick_lane_of(VenueId::Binance), Some(1));
        assert_eq!(tick_lane_of(VenueId::Okx), Some(2));
        assert_eq!(tick_lane_of(VenueId::Deribit), Some(3));
        assert_eq!(tick_lane_of(VenueId::Hyperliquid), Some(4));
        assert_eq!(tick_lane_of(VenueId::Bybit), Some(5));
        assert_eq!(tick_lane_of(VenueId::Mexc), Some(6));
        assert_eq!(tick_lane_of(VenueId::Hypercall), Some(7));
        // PM15: the rolling families' lanes are the last two, and no venue
        // maps to either (their records carry the Polymarket byte; boot
        // wires them): 15 m on 8, PMJ J1b's 5 m on 9.
        assert_eq!(PM15_LANE, 8);
        assert_eq!(PM5_LANE, NUM_TICK_LANES - 1);
        assert_ne!(tick_lane_of(VenueId::Polymarket), Some(PM15_LANE));
        assert_ne!(tick_lane_of(VenueId::Polymarket), Some(PM5_LANE));
        assert_eq!(tick_lane_of(VenueId::Ai), None);
        assert_eq!(tick_lane_of(VenueId::HyperEvm), None);
        // The last market venue occupies lane 7, PM15's rolling families
        // lane 8 (`PM15_LANE`), the 5-minute ones lane 9 — no gaps.
        assert_eq!(NUM_TICK_LANES, 10);
        assert_eq!(NUM_EVENT_LANES, NUM_TICK_LANES);
    }

    #[test]
    fn engine_dispatcher_starts_with_zero_accepted() {
        let (eng, _tp, _ep, _sp, _fp, _ap, _tblp) = build_engine();
        assert_eq!(eng.dispatcher().stats().accepted, 0);
    }

    #[test]
    fn max_tick_age_zero_before_any_tick() {
        let (eng, _tp, _ep, _sp, _fp, _ap, _tblp) = build_engine();
        assert_eq!(eng.populated_sym_count(), 0);
        assert_eq!(eng.max_tick_age_ns(1_000_000), 0);
    }

    #[test]
    fn max_tick_age_tracks_freshest_per_bucket() {
        let (mut eng, mut tp, _ep, _sp, _fp, _ap, _tblp) = build_engine();
        eng.start().unwrap();
        assert!(tp[0].try_push_ref(&mk_tick(VenueId::Polymarket, 7, 1)));
        assert!(tp[0].try_push_ref(&mk_tick(VenueId::Polymarket, 11, 1)));
        eng.tick(16);
        // Two distinct symbols → two populated buckets (no mix
        // collision for venue-0 syms 7 and 11).
        assert_eq!(eng.populated_sym_count(), 2);
        let far_future = core_time::now_ns().saturating_add(1_000_000_000);
        let age = eng.max_tick_age_ns(far_future);
        assert!(age > 0, "expected non-zero age, got {age}");
        assert!(eng.populated_sym_count() <= SYM_BUCKETS as u32);
    }

    #[test]
    fn same_ordinal_on_two_venues_lands_in_two_buckets() {
        // The §3.1 regression the mixed bucket exists to prevent:
        // ordinal 0 on every venue used to collapse into bucket 0.
        let (mut eng, mut tp, _ep, _sp, _fp, _ap, _tblp) = build_engine();
        eng.start().unwrap();
        let pm = core_types::make_symbol_id(VenueId::Polymarket, 0);
        let okx = core_types::make_symbol_id(VenueId::Okx, 0);
        assert!(tp[0].try_push_ref(&mk_tick(VenueId::Polymarket, pm, 1)));
        assert!(tp[2].try_push_ref(&mk_tick(VenueId::Okx, okx, 1)));
        eng.tick(16);
        assert_eq!(eng.populated_sym_count(), 2);
    }

    // ---------------- fills capture (Phase 8f item 6) ----------------

    #[test]
    fn fills_capture_stages_lane_and_dispatcher_fills() {
        let dir = std::env::temp_dir().join(format!("stage2_engine_fills_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(ENGINE_FILLS_FILE);

        // Dispatcher-pump source: one queued fill (D3 shape).
        let (_tp, tc) = split_tick_lanes();
        let (_sig_p, sc) = Ring::<Signal, SIGNAL_RING_SIZE>::new().split();
        let (_ep, ec) = split_event_lanes();
        let (_dp, dc) = split_depth_lanes();
        let (_op, oc) = split_opt_lanes();
        let (mut fp, fc) = split_fill_lanes();
        let (_ap, ac) = Ring::<AiCmd, AI_RING_SIZE>::new().split();
        let disp = OneFillDispatcher {
            fill: Some(Fill::new(
                5,
                3,
                Side::Ask,
                Price::from_raw(2),
                Qty::from_raw(1),
                42,
            )),
            stats: DispatchStats::default(),
        };
        let strat = Counter::default();
        let (_tblp, tblc) = Ring::<RuleTableSlot, RULE_TABLE_RING_SLOTS>::new().split();
        let mut eng = Engine::new(
            strat,
            disp,
            tc,
            ec,
            dc,
            oc,
            sc,
            fc,
            ac,
            Arc::new(AiIngressStatus::new()),
            tblc,
        );
        eng.set_fill_capture(
            core_io::SlotCapture::open(&path, core_io::SlotKind::Fill, 7).unwrap(),
        );
        eng.start().unwrap();

        // Fill-lane source: one Polymarket fill.
        assert!(fp[0].try_push_ref(&Fill::new(
            10,
            7,
            Side::Bid,
            Price::from_raw(1),
            Qty::from_raw(1),
            99,
        )));
        eng.tick(16);
        assert_eq!(eng.fills_dispatched, 2);
        assert_eq!(eng.fill_capture_records(), 2, "both fill sources captured");
        assert_eq!(eng.fill_capture_io_errors(), 0);
        eng.stop(); // drains staging

        let r = core_io::PmlrReader::<Fill>::open(&path).unwrap();
        assert_eq!(r.slot_kind(), core_io::SlotKind::Fill);
        assert_eq!(r.len(), 2);
        // Lane fills drain before the dispatcher pump within tick().
        assert_eq!(r.records()[0].ts_ns, 10);
        assert_eq!(r.records()[1].ts_ns, 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fills_capture_getters_zero_without_capture() {
        let (eng, _tp, _ep, _sp, _fp, _ap, _tblp) = build_engine();
        assert_eq!(eng.fill_capture_records(), 0);
        assert_eq!(eng.fill_capture_io_errors(), 0);
    }

    // ---------------- M4.1: order-intent capture ----------------

    /// A strategy that submits one PM order per tick — the
    /// intent-capture coverage double.
    struct SubmitOnTick;
    impl strategy_core::StrategyCounters for SubmitOnTick {}
    impl Strategy for SubmitOnTick {
        fn on_start<C: Ctx>(&mut self, _ctx: &mut C) -> Result<(), StrategyError> {
            Ok(())
        }
        fn on_tick<C: Ctx>(&mut self, t: &Tick, ctx: &mut C) {
            let _ = ctx.submit(Order::new(
                t.ts_ns,
                VenueId::Polymarket,
                t.sym,
                Side::Bid,
                0,
                Price::from_raw(410_000),
                Qty::from_raw(1_000_000),
                77,
            ));
        }
        fn on_signal<C: Ctx>(&mut self, _s: &Signal, _ctx: &mut C) {}
        fn on_fill<C: Ctx>(&mut self, _f: &Fill, _ctx: &mut C) {}
        fn on_ai<C: Ctx>(&mut self, _c: &AiCmd, _ctx: &mut C) {}
        fn on_ruleset_table(&mut self, _t: &core_types::RuleTableV2) {}
        fn on_timer<C: Ctx>(&mut self, _now: u64, _ctx: &mut C) {}
        fn timer_period_ns(&self) -> u64 {
            u64::MAX
        }
        fn on_stop<C: Ctx>(&mut self, _ctx: &mut C) {}
    }

    #[test]
    fn orders_capture_logs_accepted_intents() {
        let dir =
            std::env::temp_dir().join(format!("engine_orders_capture_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(ENGINE_ORDERS_FILE);

        let (mut tp, tc) = split_tick_lanes();
        let (_sig_p, sc) = Ring::<Signal, SIGNAL_RING_SIZE>::new().split();
        let (_ep, ec) = split_event_lanes();
        let (_dp, dc) = split_depth_lanes();
        let (_op, oc) = split_opt_lanes();
        let (_fp, fc) = split_fill_lanes();
        let (_ap, ac) = Ring::<AiCmd, AI_RING_SIZE>::new().split();
        let (_tblp, tblc) = Ring::<RuleTableSlot, RULE_TABLE_RING_SLOTS>::new().split();
        let mut eng = Engine::new(
            SubmitOnTick,
            PaperDispatcher::new(),
            tc,
            ec,
            dc,
            oc,
            sc,
            fc,
            ac,
            Arc::new(AiIngressStatus::new()),
            tblc,
        );
        eng.set_order_capture(
            core_io::SlotCapture::open(&path, core_io::SlotKind::Order, 7).unwrap(),
        );
        eng.start().unwrap();
        assert!(tp[VenueId::Polymarket as usize].try_push_ref(&mk_tick(VenueId::Polymarket, 1, 1)));
        eng.tick(16);
        assert_eq!(eng.order_capture_records(), 1, "accepted intent staged");
        assert_eq!(eng.order_capture_io_errors(), 0);
        eng.stop(); // drains staging

        let r = core_io::PmlrReader::<Order>::open(&path).unwrap();
        assert_eq!(r.slot_kind(), core_io::SlotKind::Order);
        assert_eq!(r.epoch_ns(), 7);
        assert_eq!(r.len(), 1);
        let o = r.records()[0];
        assert_eq!(o.client_oid, 77);
        assert_eq!(o.sym, 1);
        // The ENGINE does not stamp attribution — bare strategies
        // stay STRATEGY_ID_NONE (the set's StampCtx stamps; pinned
        // in strategy-set tests).
        assert_eq!(o.strategy_id, core_types::STRATEGY_ID_NONE);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Records the ORDER in which the dispatcher and the strategy were
    /// told about a venue event.
    #[derive(Default)]
    struct OrderWitness {
        log: std::rc::Rc<std::cell::RefCell<Vec<&'static str>>>,
    }
    impl OrderDispatch for OrderWitness {
        fn cancel(&mut self, _r: &core_types::CancelReq) -> Result<(), DispatchError> {
            Err(DispatchError::Unsupported)
        }
        fn modify(&mut self, _r: &core_types::ModifyReq) -> Result<(), DispatchError> {
            Err(DispatchError::Unsupported)
        }
        fn submit(&mut self, _o: &Order) -> Result<(), DispatchError> {
            self.log.borrow_mut().push("submit");
            Ok(())
        }
        fn try_next_fill(&mut self) -> Option<Fill> {
            None
        }
        fn stats(&self) -> DispatchStats {
            DispatchStats::default()
        }
        fn on_venue_event(&mut self, _e: &ChannelEvent) {
            self.log.borrow_mut().push("dispatcher");
        }
        fn on_fill_booked(&mut self, _f: &Fill) {
            self.log.borrow_mut().push("dispatcher");
        }
        fn observe_amm(&mut self, _sym: core_types::SymbolId, _p: &[u8; 40], _now: NsTs) {
            self.log.borrow_mut().push("dispatcher-amm");
        }
        fn on_opt_summary(&mut self, _s: &core_types::OptSummary) {
            self.log.borrow_mut().push("dispatcher-opt");
        }
    }

    /// A member that SUBMITS on an options summary.
    struct SubmitsOnOpt {
        log: std::rc::Rc<std::cell::RefCell<Vec<&'static str>>>,
    }
    impl strategy_core::StrategyCounters for SubmitsOnOpt {}
    impl Strategy for SubmitsOnOpt {
        fn on_start<C: Ctx>(&mut self, _ctx: &mut C) -> Result<(), StrategyError> {
            Ok(())
        }
        fn on_tick<C: Ctx>(&mut self, _t: &Tick, _ctx: &mut C) {}
        fn on_signal<C: Ctx>(&mut self, _s: &Signal, _ctx: &mut C) {}
        fn on_fill<C: Ctx>(&mut self, _f: &Fill, _ctx: &mut C) {}
        fn on_timer<C: Ctx>(&mut self, _now: NsTs, _ctx: &mut C) {}
        fn timer_period_ns(&self) -> u64 {
            0
        }
        fn on_stop<C: Ctx>(&mut self, _ctx: &mut C) {}
        fn on_venue_event<C: Ctx>(&mut self, _e: &ChannelEvent, _ctx: &mut C) {}
        fn on_opt_summary<C: Ctx>(&mut self, _o: &core_types::OptSummary, ctx: &mut C) {
            self.log.borrow_mut().push("strategy");
            let o = Order::new(
                1,
                VenueId::Binance,
                5,
                Side::Bid,
                0,
                Price::from_raw(1),
                Qty::from_raw(1),
                19_419,
            );
            let _ = ctx.submit(o);
        }
    }

    /// **BX3 — the ledger prices an option row from the summary BEFORE
    /// the member can act on it**, the ordering a venue event has.
    /// Break-and-watch: swapping the two calls in the opt-lane drain
    /// puts "strategy" first.
    #[test]
    fn an_opt_summary_reaches_the_dispatcher_before_the_strategy() {
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let (_tp, tc) = split_tick_lanes();
        let (_ep, ec) = split_event_lanes();
        let (_dp, dc) = split_depth_lanes();
        let (mut op, oc) = split_opt_lanes();
        let (_sp, sc) = Ring::<Signal, SIGNAL_RING_SIZE>::new().split();
        let (_fp, fc) = split_fill_lanes();
        let (_ap, ac) = Ring::<AiCmd, AI_RING_SIZE>::new().split();
        let (_tblp, tblc) = Ring::<RuleTableSlot, RULE_TABLE_RING_SLOTS>::new().split();
        let mut eng = Engine::new(
            SubmitsOnOpt {
                log: std::rc::Rc::clone(&log),
            },
            OrderWitness {
                log: std::rc::Rc::clone(&log),
            },
            tc,
            ec,
            dc,
            oc,
            sc,
            fc,
            ac,
            Arc::new(AiIngressStatus::new()),
            tblc,
        );
        eng.start().unwrap();
        let s = core_types::OptSummary::new(
            1,
            VenueId::Binance,
            5,
            core_types::OPT_SUMMARY_FLAG_MARK_PX,
            1_000_000_000,
            0,
            80_000_000_000_000,
            0,
            0,
            0,
            0,
            0,
        );
        assert!(op[0].try_push_ref(&s));
        eng.tick(16);
        assert_eq!(*log.borrow(), vec!["dispatcher-opt", "strategy", "submit"]);
    }

    /// A member that only logs the signals it is handed.
    struct LogsSignals {
        log: std::rc::Rc<std::cell::RefCell<Vec<&'static str>>>,
    }
    impl strategy_core::StrategyCounters for LogsSignals {}
    impl Strategy for LogsSignals {
        fn on_start<C: Ctx>(&mut self, _ctx: &mut C) -> Result<(), StrategyError> {
            Ok(())
        }
        fn on_tick<C: Ctx>(&mut self, _t: &Tick, _ctx: &mut C) {}
        fn on_signal<C: Ctx>(&mut self, _s: &Signal, _ctx: &mut C) {
            self.log.borrow_mut().push("strategy");
        }
        fn on_fill<C: Ctx>(&mut self, _f: &Fill, _ctx: &mut C) {}
        fn on_timer<C: Ctx>(&mut self, _now: NsTs, _ctx: &mut C) {}
        fn timer_period_ns(&self) -> u64 {
            0
        }
        fn on_stop<C: Ctx>(&mut self, _ctx: &mut C) {}
    }

    /// **HYPARB H2 — a pool event reaches the dispatcher BEFORE the
    /// member**, exactly as a tick does: the paper matcher's pool state
    /// must already include the event the member is about to size
    /// against. Only HyperEVM-source signals take the hook.
    #[test]
    fn a_pool_event_reaches_the_dispatcher_before_the_strategy() {
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let (_tp, tc) = split_tick_lanes();
        let (_ep, ec) = split_event_lanes();
        let (_dp, dc) = split_depth_lanes();
        let (_op, oc) = split_opt_lanes();
        let (mut sp, sc) = Ring::<Signal, SIGNAL_RING_SIZE>::new().split();
        let (_fp, fc) = split_fill_lanes();
        let (_ap, ac) = Ring::<AiCmd, AI_RING_SIZE>::new().split();
        let (_tblp, tblc) = Ring::<RuleTableSlot, RULE_TABLE_RING_SLOTS>::new().split();
        let mut eng = Engine::new(
            LogsSignals {
                log: std::rc::Rc::clone(&log),
            },
            OrderWitness {
                log: std::rc::Rc::clone(&log),
            },
            tc,
            ec,
            dc,
            oc,
            sc,
            fc,
            ac,
            Arc::new(AiIngressStatus::new()),
            tblc,
        );
        eng.start().unwrap();
        let pool = core_types::make_symbol_id(VenueId::HyperEvm, 1);
        let amm = Signal::new(
            1,
            pool,
            core_types::LatencyClass::Warm,
            SignalSource::HyperEvm as u8,
            [0; 40],
        );
        let rpc = Signal::new(
            2,
            7,
            core_types::LatencyClass::Warm,
            SignalSource::Rpc as u8,
            [0; 40],
        );
        assert!(sp.try_push_ref(&amm));
        assert!(sp.try_push_ref(&rpc));
        eng.tick(16);
        assert_eq!(
            *log.borrow(),
            vec!["dispatcher-amm", "strategy", "strategy"],
            "the pool event is booked first; a foreign source never takes the hook"
        );

        // HYPARB H3b: the dedicated pool lane takes the same path.
        log.borrow_mut().clear();
        let (mut pp, pc) = Ring::<Signal, POOL_RING_SIZE>::new().split();
        eng.set_pool_lane(pc);
        let n0 = eng.signals_dispatched;
        assert!(pp.try_push_ref(&amm));
        eng.tick(16);
        assert_eq!(*log.borrow(), vec!["dispatcher-amm", "strategy"]);
        assert_eq!(eng.signals_dispatched, n0 + 1, "counted as a signal");
    }

    /// A member that SUBMITS on a roll — the case the ordering exists
    /// for.
    struct SubmitsOnRoll {
        log: std::rc::Rc<std::cell::RefCell<Vec<&'static str>>>,
    }
    impl strategy_core::StrategyCounters for SubmitsOnRoll {}
    impl Strategy for SubmitsOnRoll {
        fn on_start<C: Ctx>(&mut self, _ctx: &mut C) -> Result<(), StrategyError> {
            Ok(())
        }
        fn on_tick<C: Ctx>(&mut self, _t: &Tick, _ctx: &mut C) {}
        fn on_signal<C: Ctx>(&mut self, _s: &Signal, _ctx: &mut C) {}
        fn on_fill<C: Ctx>(&mut self, _f: &Fill, _ctx: &mut C) {}
        fn on_timer<C: Ctx>(&mut self, _now: NsTs, _ctx: &mut C) {}
        fn timer_period_ns(&self) -> u64 {
            0
        }
        fn on_stop<C: Ctx>(&mut self, _ctx: &mut C) {}
        fn on_venue_event<C: Ctx>(&mut self, _e: &ChannelEvent, ctx: &mut C) {
            self.log.borrow_mut().push("strategy");
            let o = Order::new(
                1,
                VenueId::Hyperliquid,
                4096,
                Side::Bid,
                0,
                Price::from_raw(1),
                Qty::from_raw(1),
                19_418,
            );
            let _ = ctx.submit(o);
        }
    }

    /// A member that SUBMITS on a fill — the case E6's fill-hook
    /// ordering exists for.
    struct SubmitsOnFill {
        log: std::rc::Rc<std::cell::RefCell<Vec<&'static str>>>,
    }
    impl strategy_core::StrategyCounters for SubmitsOnFill {}
    impl Strategy for SubmitsOnFill {
        fn on_start<C: Ctx>(&mut self, _ctx: &mut C) -> Result<(), StrategyError> {
            Ok(())
        }
        fn on_tick<C: Ctx>(&mut self, _t: &Tick, _ctx: &mut C) {}
        fn on_signal<C: Ctx>(&mut self, _s: &Signal, _ctx: &mut C) {}
        fn on_timer<C: Ctx>(&mut self, _now: NsTs, _ctx: &mut C) {}
        fn timer_period_ns(&self) -> u64 {
            0
        }
        fn on_stop<C: Ctx>(&mut self, _ctx: &mut C) {}
        fn on_venue_event<C: Ctx>(&mut self, _e: &ChannelEvent, _ctx: &mut C) {}
        fn on_fill<C: Ctx>(&mut self, _f: &Fill, ctx: &mut C) {
            self.log.borrow_mut().push("strategy");
            let o = Order::new(
                1,
                VenueId::Hyperliquid,
                4096,
                Side::Bid,
                0,
                Price::from_raw(1),
                Qty::from_raw(1),
                19_418,
            );
            let _ = ctx.submit(o);
        }
    }

    /// **E6 — the same ordering property, for fills.**
    ///
    /// A fill changes what a slot has at stake, and the member handed
    /// that fill may submit in the same call. If the strategy ran
    /// first, the router's exposure ledger would size the refusal
    /// against the position as it was BEFORE the trade — which is
    /// exactly the order the cap exists to stop. Book, then act.
    ///
    /// Driven through fill LANE 3, which is the only path a venue fill
    /// takes: `try_next_fill` carries the paper arm alone, so without
    /// this hook a live fill reaches the router never.
    #[test]
    fn a_fill_is_booked_before_the_strategy_can_act_on_it() {
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let (_tp, tc) = split_tick_lanes();
        let (_ep, ec) = split_event_lanes();
        let (_dp, dc) = split_depth_lanes();
        let (_op, oc) = split_opt_lanes();
        let (_sp, sc) = Ring::<Signal, SIGNAL_RING_SIZE>::new().split();
        let (mut fp, fc) = split_fill_lanes();
        let (_ap, ac) = Ring::<AiCmd, AI_RING_SIZE>::new().split();
        let (_tblp, tblc) = Ring::<RuleTableSlot, RULE_TABLE_RING_SLOTS>::new().split();
        let mut eng = Engine::new(
            SubmitsOnFill {
                log: std::rc::Rc::clone(&log),
            },
            OrderWitness {
                log: std::rc::Rc::clone(&log),
            },
            tc,
            ec,
            dc,
            oc,
            sc,
            fc,
            ac,
            Arc::new(AiIngressStatus::new()),
            tblc,
        );
        eng.start().unwrap();

        let f = Fill::new(
            10,
            4096,
            Side::Bid,
            Price::from_raw(1),
            Qty::from_raw(1),
            99,
        );
        assert!(fp[fill_lane_of(VenueId::Hyperliquid).unwrap()].try_push_ref(&f));
        eng.tick(16);

        assert_eq!(
            *log.borrow(),
            vec!["dispatcher", "strategy", "submit"],
            "the ledger must hold the fill BEFORE the member can trade on it"
        );
    }

    /// The dispatcher's fill PUMP goes through the same hook.
    ///
    /// Not a duplicate of the test above: it is the other of the two
    /// call sites, and an omission at one of them would read as
    /// "paper fills do not exist" rather than as the deliberate
    /// filtering the router does in one place.
    #[test]
    fn the_dispatcher_fill_pump_also_books_before_the_strategy_acts() {
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));

        /// A dispatcher that hands out exactly one fill from its own
        /// pump, and logs both the pump hook and any submit.
        struct PumpWitness {
            log: std::rc::Rc<std::cell::RefCell<Vec<&'static str>>>,
            left: usize,
        }
        impl OrderDispatch for PumpWitness {
            fn cancel(&mut self, _r: &core_types::CancelReq) -> Result<(), DispatchError> {
                Err(DispatchError::Unsupported)
            }
            fn modify(&mut self, _r: &core_types::ModifyReq) -> Result<(), DispatchError> {
                Err(DispatchError::Unsupported)
            }
            fn submit(&mut self, _o: &Order) -> Result<(), DispatchError> {
                self.log.borrow_mut().push("submit");
                Ok(())
            }
            fn try_next_fill(&mut self) -> Option<Fill> {
                if self.left == 0 {
                    return None;
                }
                self.left -= 1;
                Some(Fill::new(
                    10,
                    4096,
                    Side::Bid,
                    Price::from_raw(1),
                    Qty::from_raw(1),
                    7,
                ))
            }
            fn stats(&self) -> DispatchStats {
                DispatchStats::default()
            }
            fn on_fill_booked(&mut self, _f: &Fill) {
                self.log.borrow_mut().push("dispatcher");
            }
        }

        let (_tp, tc) = split_tick_lanes();
        let (_ep, ec) = split_event_lanes();
        let (_dp, dc) = split_depth_lanes();
        let (_op, oc) = split_opt_lanes();
        let (_sp, sc) = Ring::<Signal, SIGNAL_RING_SIZE>::new().split();
        let (_fp, fc) = split_fill_lanes();
        let (_ap, ac) = Ring::<AiCmd, AI_RING_SIZE>::new().split();
        let (_tblp, tblc) = Ring::<RuleTableSlot, RULE_TABLE_RING_SLOTS>::new().split();
        let mut eng = Engine::new(
            SubmitsOnFill {
                log: std::rc::Rc::clone(&log),
            },
            PumpWitness {
                log: std::rc::Rc::clone(&log),
                left: 1,
            },
            tc,
            ec,
            dc,
            oc,
            sc,
            fc,
            ac,
            Arc::new(AiIngressStatus::new()),
            tblc,
        );
        eng.start().unwrap();
        eng.tick(16);
        assert_eq!(*log.borrow(), vec!["dispatcher", "strategy", "submit"]);
    }

    /// **The property the roll handler's whole design rests on.**
    ///
    /// A roll tells the live arm how to route an instance and tells the
    /// member that the instance exists. The member may submit into it
    /// in the same call — so if the strategy ran first, its order would
    /// be refused against an asset table the dispatcher was about to
    /// fill in. Bind, then act.
    #[test]
    fn a_roll_binds_before_the_strategy_can_act() {
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let (_tp, tc) = split_tick_lanes();
        let (mut ep, ec) = split_event_lanes();
        let (_dp, dc) = split_depth_lanes();
        let (_op, oc) = split_opt_lanes();
        let (_sp, sc) = Ring::<Signal, SIGNAL_RING_SIZE>::new().split();
        let (_fp, fc) = split_fill_lanes();
        let (_ap, ac) = Ring::<AiCmd, AI_RING_SIZE>::new().split();
        let (_tblp, tblc) = Ring::<RuleTableSlot, RULE_TABLE_RING_SLOTS>::new().split();
        let mut eng = Engine::new(
            SubmitsOnRoll {
                log: std::rc::Rc::clone(&log),
            },
            OrderWitness {
                log: std::rc::Rc::clone(&log),
            },
            tc,
            ec,
            dc,
            oc,
            sc,
            fc,
            ac,
            Arc::new(AiIngressStatus::new()),
            tblc,
        );
        eng.start().unwrap();

        let ev = ChannelEvent::new(
            1,
            VenueId::Hyperliquid,
            core_types::ChannelId::InstrumentRoll,
            4096,
            19_418,
            0,
            1,
            1,
        );
        assert!(ep[tick_lane_of(VenueId::Hyperliquid).unwrap()].try_push_ref(&ev));
        eng.tick(16);

        assert_eq!(
            *log.borrow(),
            vec!["dispatcher", "strategy", "submit"],
            "the dispatcher must be bound BEFORE a member can submit into the instance"
        );
    }

    /// BX6 (O-BX29): an execution-only event — a Binance mark — reaches the
    /// dispatcher and NEVER a member; an unflagged one reaches both.
    #[test]
    fn an_exec_only_event_reaches_the_dispatcher_alone() {
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let (_tp, tc) = split_tick_lanes();
        let (mut ep, ec) = split_event_lanes();
        let (_dp, dc) = split_depth_lanes();
        let (_op, oc) = split_opt_lanes();
        let (_sp, sc) = Ring::<Signal, SIGNAL_RING_SIZE>::new().split();
        let (_fp, fc) = split_fill_lanes();
        let (_ap, ac) = Ring::<AiCmd, AI_RING_SIZE>::new().split();
        let (_tblp, tblc) = Ring::<RuleTableSlot, RULE_TABLE_RING_SLOTS>::new().split();
        let mut eng = Engine::new(
            SubmitsOnRoll { log: std::rc::Rc::clone(&log) },
            OrderWitness { log: std::rc::Rc::clone(&log) },
            tc,
            ec,
            dc,
            oc,
            sc,
            fc,
            ac,
            Arc::new(AiIngressStatus::new()),
            tblc,
        );
        eng.start().unwrap();
        let lane = tick_lane_of(VenueId::Binance).unwrap();
        let mark = ChannelEvent::new(1, VenueId::Binance, core_types::ChannelId::Mark, 513, 0, 0, 65_000_000_000, 65_000_000_000);
        assert!(ep[lane].try_push_ref(&mark.with_flags(core_types::EVENT_FLAG_EXEC_ONLY)));
        eng.tick(16);
        assert_eq!(*log.borrow(), vec!["dispatcher"], "a member never sees an execution-only event");
        assert!(ep[lane].try_push_ref(&mark));
        eng.tick(16);
        // The member (which submits on any event it sees) sees this one.
        assert_eq!(*log.borrow(), vec!["dispatcher", "dispatcher", "strategy", "submit"]);
    }

    /// Dispatcher that refuses everything — capture-what-was-accepted
    /// means a refused submit is NEVER staged.
    struct RefuseAllDispatcher;
    impl OrderDispatch for RefuseAllDispatcher {
        fn cancel(&mut self, _r: &core_types::CancelReq) -> Result<(), DispatchError> {
            Err(DispatchError::Unsupported)
        }
        fn modify(&mut self, _r: &core_types::ModifyReq) -> Result<(), DispatchError> {
            Err(DispatchError::Unsupported)
        }
        fn submit(&mut self, _o: &Order) -> Result<(), DispatchError> {
            Err(DispatchError::QueueFull)
        }
        fn try_next_fill(&mut self) -> Option<Fill> {
            None
        }
        fn stats(&self) -> DispatchStats {
            DispatchStats::default()
        }
    }

    #[test]
    fn orders_capture_skips_refused_submits() {
        let dir =
            std::env::temp_dir().join(format!("engine_orders_refused_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(ENGINE_ORDERS_FILE);

        let (mut tp, tc) = split_tick_lanes();
        let (_sig_p, sc) = Ring::<Signal, SIGNAL_RING_SIZE>::new().split();
        let (_ep, ec) = split_event_lanes();
        let (_dp, dc) = split_depth_lanes();
        let (_op, oc) = split_opt_lanes();
        let (_fp, fc) = split_fill_lanes();
        let (_ap, ac) = Ring::<AiCmd, AI_RING_SIZE>::new().split();
        let (_tblp, tblc) = Ring::<RuleTableSlot, RULE_TABLE_RING_SLOTS>::new().split();
        let mut eng = Engine::new(
            SubmitOnTick,
            RefuseAllDispatcher,
            tc,
            ec,
            dc,
            oc,
            sc,
            fc,
            ac,
            Arc::new(AiIngressStatus::new()),
            tblc,
        );
        eng.set_order_capture(
            core_io::SlotCapture::open(&path, core_io::SlotKind::Order, 0).unwrap(),
        );
        eng.start().unwrap();
        assert!(tp[VenueId::Polymarket as usize].try_push_ref(&mk_tick(VenueId::Polymarket, 1, 1)));
        eng.tick(16);
        assert_eq!(
            eng.order_capture_records(),
            0,
            "refusal is a counter, not a record"
        );
        eng.stop();
        let r = core_io::PmlrReader::<Order>::open(&path).unwrap();
        assert_eq!(r.len(), 0, "header-only file after refused submits");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn orders_capture_getters_zero_without_capture() {
        let (eng, _tp, _ep, _sp, _fp, _ap, _tblp) = build_engine();
        assert_eq!(eng.order_capture_records(), 0);
        assert_eq!(eng.order_capture_io_errors(), 0);
    }

    // ---------------- AI command lane (Phase 8f §11) ----------------

    /// Well-formed Heartbeat with a caller-chosen accept time + TTL.
    /// Shape rules (§3 table): Heartbeat carries no sym/px/qty/ttl —
    /// so for TTL tests we use SetFairValue, which REQUIRES ttl > 0.
    fn mk_heartbeat(ts_ns: u64, seq: u32) -> AiCmd {
        AiCmd::new(
            ts_ns,
            seq,
            core_types::SYMBOL_ID_NONE,
            0,
            0,
            0,
            core_types::AiCmdKind::Heartbeat,
            VenueId::Ai,
            core_types::STRATEGY_SLOT_NONE,
            core_types::AI_SIDE_NONE,
            0,
            0,
        )
    }

    /// Well-formed SetFairValue whose expiry is fully caller-driven:
    /// `ts_ns` is the (simulated) engine accept time, `ttl_ns` the
    /// allowed ring residency.
    fn mk_fair_value(ts_ns: u64, seq: u32, ttl_ns: u64) -> AiCmd {
        AiCmd::new(
            ts_ns,
            seq,
            core_types::make_symbol_id(VenueId::Polymarket, 1),
            500_000,
            0,
            ttl_ns,
            core_types::AiCmdKind::SetFairValue,
            VenueId::Ai,
            core_types::STRATEGY_SLOT_NONE,
            core_types::AI_SIDE_NONE,
            0,
            0,
        )
    }

    #[test]
    fn ai_lane_dispatches_to_on_ai() {
        let (mut eng, _tp, _ep, _sp, _fp, mut ap, _tblp) = build_engine();
        eng.start().unwrap();
        // ts = now, no TTL → never expires; heartbeat has no shape
        // surprises.
        assert!(ap.try_push_ref(&mk_heartbeat(now_ns(), 1)));
        eng.tick(16);
        assert_eq!(eng.ai_dispatched, 1);
        assert_eq!(eng.strategy().ai_cmds, 1);
        assert_eq!(eng.ai_status().expired(), 0);
        assert_eq!(eng.ai_drain_malformed, 0);
    }

    #[test]
    fn ai_lane_ttl_expires_on_pop() {
        let (mut eng, _tp, _ep, _sp, _fp, mut ap, _tblp) = build_engine();
        eng.start().unwrap();
        let now = now_ns();
        // Accepted 10 ms ago with a 1 ms TTL → expired at pop.
        assert!(ap.try_push_ref(&mk_fair_value(now.saturating_sub(10_000_000), 1, 1_000_000)));
        // Accepted now with a generous TTL → dispatched.
        assert!(ap.try_push_ref(&mk_fair_value(now, 2, 60_000_000_000)));
        eng.tick(16);
        assert_eq!(eng.ai_status().expired(), 1, "stale command dropped at pop");
        assert_eq!(eng.ai_dispatched, 1, "fresh command still dispatched");
        assert_eq!(eng.strategy().ai_cmds, 1);
    }

    #[test]
    fn ai_lane_respects_drain_budget() {
        let (mut eng, _tp, _ep, _sp, _fp, mut ap, _tblp) = build_engine();
        eng.start().unwrap();
        let n = (AI_DRAIN_BUDGET * 2 + 3) as u32;
        for i in 0..n {
            assert!(ap.try_push_ref(&mk_heartbeat(now_ns(), i + 1)));
        }
        eng.tick(16);
        assert_eq!(
            eng.ai_dispatched, AI_DRAIN_BUDGET as u64,
            "one iteration must drain at most AI_DRAIN_BUDGET commands"
        );
        eng.tick(16);
        eng.tick(16);
        assert_eq!(
            eng.ai_dispatched, n as u64,
            "backlog drains across iterations"
        );
    }

    #[test]
    fn ai_lane_recheck_rejects_malformed_at_drain() {
        let (mut eng, _tp, _ep, _sp, _fp, mut ap, _tblp) = build_engine();
        eng.start().unwrap();
        // Bypass the ingress (the ring producer is ours) and push a
        // shape violation: Heartbeat must not carry px.
        let mut bad = mk_heartbeat(now_ns(), 1);
        bad.px = 1;
        assert!(bad.validate_shape().is_err(), "fixture must be malformed");
        assert!(ap.try_push_ref(&bad));
        assert!(ap.try_push_ref(&mk_heartbeat(now_ns(), 2)));
        eng.tick(16);
        assert_eq!(
            eng.ai_drain_malformed, 1,
            "malformed slot counted, not dispatched"
        );
        assert_eq!(eng.ai_dispatched, 1);
        assert_eq!(eng.strategy().ai_cmds, 1);
        assert_eq!(
            eng.ai_status().malformed(),
            0,
            "ingress-side malformed counter must NOT move from the drain site"
        );
    }

    // ------------- ruleset table lane (Phase 8g §6, item 7) -------------

    /// Table slot with a recognizable epoch (contents immaterial to
    /// the engine — it moves slots, never reads rows).
    fn mk_table(epoch: u32) -> RuleTableSlot {
        let mut t = core_types::RuleTableV2::EMPTY;
        t.epoch = epoch;
        t
    }

    /// §6 ordering invariant, engine-level: a table pushed and an
    /// AiCmd (the in-stream Commit's lane) arriving in the SAME batch
    /// are delivered table-first within ONE `tick()` — the pop runs
    /// immediately before the AI-cmd drain.
    #[test]
    fn ruleset_table_pop_precedes_ai_drain_same_iteration() {
        let (mut eng, _tp, _ep, _sp, _fp, mut ap, mut tblp) = build_engine();
        eng.start().unwrap();
        assert!(tblp.try_push_ref(&mk_table(7)));
        assert!(ap.try_push_ref(&mk_heartbeat(now_ns(), 1)));
        eng.tick(16);
        assert_eq!(
            eng.strategy().tables,
            1,
            "table delivered in the same iteration"
        );
        assert_eq!(eng.strategy().ai_cmds, 1);
        assert_eq!(
            eng.strategy().tables_at_first_ai,
            1,
            "pop must precede the AI-cmd drain within one iteration (§6)"
        );
        assert_eq!(eng.strategy().last_table_epoch, 7);
    }

    /// Drain-to-newest (gate-35 semantics): both queued slots are
    /// delivered in ring order in one iteration; the receiver keeps
    /// the last (restage supersedes — pinned here via epoch order).
    #[test]
    fn ruleset_table_lane_drains_all_slots_in_order() {
        let (mut eng, _tp, _ep, _sp, _fp, _ap, mut tblp) = build_engine();
        eng.start().unwrap();
        assert!(tblp.try_push_ref(&mk_table(1)));
        assert!(tblp.try_push_ref(&mk_table(2)));
        assert!(
            !tblp.try_push_ref(&mk_table(3)),
            "cap-2 ring must reject the third undrained stage (§5)"
        );
        eng.tick(16);
        assert_eq!(
            eng.strategy().tables,
            2,
            "both slots delivered in one iteration"
        );
        assert_eq!(
            eng.strategy().last_table_epoch,
            2,
            "in-ring order: newest last"
        );
        // Ring drained ⇒ the lane accepts stages again.
        assert!(tblp.try_push_ref(&mk_table(4)));
        eng.tick(16);
        assert_eq!(eng.strategy().tables, 3);
        assert_eq!(eng.strategy().last_table_epoch, 4);
    }

    /// Failure-mode shape: an unwired/empty lane is a per-iteration
    /// no-op (the §3.3 unspawned pattern — the hook never fires).
    #[test]
    fn ruleset_table_lane_empty_is_noop() {
        let (mut eng, _tp, _ep, _sp, _fp, _ap, _tblp) = build_engine();
        eng.start().unwrap();
        eng.tick(16);
        eng.tick(16);
        assert_eq!(eng.strategy().tables, 0);
        assert_eq!(eng.strategy().tables_at_first_ai, 0);
    }

    #[test]
    fn max_tick_age_handles_now_before_recorded() {
        let (mut eng, mut tp, _ep, _sp, _fp, _ap, _tblp) = build_engine();
        eng.start().unwrap();
        assert!(tp[0].try_push_ref(&mk_tick(VenueId::Polymarket, 7, 1)));
        eng.tick(16);
        // `now` < last_touched → saturating_sub returns 0, not
        // wrapping nonsense.
        assert_eq!(eng.max_tick_age_ns(0), 0);
    }

    // ---------------- E5: the strategy-facing error names ----------------

    /// **The mapping is the point.** Before E5 every dispatcher error
    /// arrived at a strategy as `RingFull`, which says "retry later"
    /// about a slot the operator switched off. Each condition now
    /// carries its own name, and the test names which is which so a
    /// future edit cannot quietly re-merge them.
    #[test]
    fn each_dispatcher_error_reaches_the_strategy_under_its_own_name() {
        // Retryable back-pressure — and the ONLY thing that is.
        assert_eq!(submit_err_of(DispatchError::QueueFull), SubmitErr::RingFull);

        // The verb does not exist on this dispatcher.
        assert_eq!(
            submit_err_of(DispatchError::Unsupported),
            SubmitErr::Unsupported
        );

        // The order is already gone — a race, and the caller must be
        // able to tell it from back-pressure.
        assert_eq!(
            submit_err_of(DispatchError::NoSuchOrder),
            SubmitErr::NoSuchOrder
        );

        // Everything else is an operator condition the strategy
        // cannot act on. `SlotDisabled` is the one that used to read
        // as `RingFull`.
        for e in [
            DispatchError::Disconnected,
            DispatchError::SignerRejected,
            DispatchError::EncodeOverflow,
            DispatchError::JsonMalformed,
            DispatchError::Http(429),
            DispatchError::SlotDisabled,
            DispatchError::NoLiveRoute,
            DispatchError::IdentityMismatch,
            DispatchError::Unroutable,
        ] {
            assert_eq!(submit_err_of(e), SubmitErr::Refused, "{e:?}");
        }
        assert_ne!(
            submit_err_of(DispatchError::SlotDisabled),
            SubmitErr::RingFull,
            "a slot the operator turned off is not back-pressure"
        );
    }

    /// A dispatcher that performs both verbs, so the engine's tally
    /// can be observed. Records nothing else — the counters are what
    /// is under test.
    struct LifecycleDispatcher {
        cancel_ok: bool,
        modify_ok: bool,
    }
    impl OrderDispatch for LifecycleDispatcher {
        fn submit(&mut self, _o: &Order) -> Result<(), DispatchError> {
            Ok(())
        }
        fn cancel(&mut self, _req: &CancelReq) -> Result<(), DispatchError> {
            if self.cancel_ok {
                Ok(())
            } else {
                Err(DispatchError::NoSuchOrder)
            }
        }
        fn modify(&mut self, _req: &ModifyReq) -> Result<(), DispatchError> {
            if self.modify_ok {
                Ok(())
            } else {
                Err(DispatchError::IdentityMismatch)
            }
        }
        fn try_next_fill(&mut self) -> Option<Fill> {
            None
        }
        fn stats(&self) -> DispatchStats {
            DispatchStats::default()
        }
    }

    fn lifecycle_ctx<'a>(
        d: &'a mut LifecycleDispatcher,
        lat: &'a mut StageLat,
        recent: &'a mut RecentRing<Order, RECENT_ORDERS>,
        lc: &'a mut LifecycleCounters,
    ) -> EngineCtx<'a, LifecycleDispatcher> {
        EngineCtx {
            guard: None,
            disp: d,
            lat,
            trig: Trigger::NONE,
            order_capture: None,
            recent_orders: recent,
            lifecycle: lc,
            now: 1_000,
        }
    }

    fn a_cancel() -> CancelReq {
        CancelReq::new(1_000, VenueId::Hyperliquid, 42, 7)
    }

    fn an_order() -> Order {
        Order::new(
            1_000,
            VenueId::Hyperliquid,
            42,
            Side::Bid,
            0,
            Price::from_raw(500_000),
            Qty::from_raw(1_000_000),
            8,
        )
    }

    /// **The capture gap, closed.**
    ///
    /// A performed verb is appended to the same ordered stream the
    /// places go into, carrying the verb tag and the id of the order
    /// it acted on — so a replay of the capture can apply it, and
    /// cannot apply it before the place it refers to.
    #[test]
    fn a_performed_lifecycle_verb_is_appended_to_the_intent_capture() {
        let mut lat = StageLat::new();
        let mut recent = RecentRing::new(ZERO_ORDER);
        let mut lc = LifecycleCounters::new();
        let mut d = LifecycleDispatcher {
            cancel_ok: true,
            modify_ok: true,
        };
        {
            let mut ctx = lifecycle_ctx(&mut d, &mut lat, &mut recent, &mut lc);
            assert_eq!(ctx.cancel(a_cancel()), Ok(()));
            assert_eq!(ctx.modify(7, an_order()), Ok(()));
        }
        assert_eq!(lc.cancels_ok, 1);
        assert_eq!(lc.modifies_ok, 1);
        assert_eq!(recent.total, 2, "one record per performed verb");

        let c = *recent.oldest_first(0).expect("the cancel record");
        assert_eq!(c.verb, core_types::ORDER_VERB_CANCEL);
        assert_eq!(c.prev_client_oid, 7, "the order it took back");
        assert_eq!(
            c.client_oid, 0,
            "a cancel creates no order, so it has no id of its own"
        );
        assert_eq!(c.px.raw(), 0, "and asserts no price");
        assert_eq!(c.sym, 42);
        assert_eq!(c.venue, VenueId::Hyperliquid as u8);

        let m = *recent.oldest_first(1).expect("the modify record");
        assert_eq!(m.verb, core_types::ORDER_VERB_MODIFY);
        assert_eq!(m.prev_client_oid, 7, "the order it replaced");
        assert_eq!(m.client_oid, 8, "and the id the replacement carries");
        assert_eq!(m.px.raw(), 500_000);
    }

    /// The other half, and the one that is easy to get wrong: a
    /// REFUSED verb changed nothing at the dispatcher, so a record of
    /// it would describe something that did not happen. Same
    /// capture-what-was-accepted law a refused submit obeys.
    #[test]
    fn a_refused_lifecycle_verb_appends_nothing() {
        let mut lat = StageLat::new();
        let mut recent = RecentRing::new(ZERO_ORDER);
        let mut lc = LifecycleCounters::new();
        let mut d = LifecycleDispatcher {
            cancel_ok: false,
            modify_ok: false,
        };
        {
            let mut ctx = lifecycle_ctx(&mut d, &mut lat, &mut recent, &mut lc);
            assert_eq!(ctx.cancel(a_cancel()), Err(SubmitErr::NoSuchOrder));
            assert_eq!(ctx.modify(7, an_order()), Err(SubmitErr::Refused));
        }
        assert_eq!(lc.cancels_err, 1);
        assert_eq!(lc.modifies_err, 1);
        assert_eq!(lc.cancels_ok, 0);
        assert_eq!(lc.modifies_ok, 0);
        assert_eq!(recent.total, 0, "nothing happened, so nothing is recorded");
    }

    /// A modify is recorded as a MODIFY and never as a second place.
    /// A replay that saw two places would model two resting orders
    /// where the engine had one that moved — worse than seeing
    /// nothing, which is why this is pinned rather than left to the
    /// constructor's good intentions.
    #[test]
    fn a_modify_is_never_recorded_as_a_second_place() {
        let mut lat = StageLat::new();
        let mut recent = RecentRing::new(ZERO_ORDER);
        let mut lc = LifecycleCounters::new();
        let mut d = LifecycleDispatcher {
            cancel_ok: true,
            modify_ok: true,
        };
        {
            let mut ctx = lifecycle_ctx(&mut d, &mut lat, &mut recent, &mut lc);
            assert_eq!(ctx.submit(an_order()), Ok(()));
            assert_eq!(ctx.modify(8, an_order()), Ok(()));
        }
        assert_eq!(recent.total, 2);
        let place = *recent.oldest_first(0).unwrap();
        let modify = *recent.oldest_first(1).unwrap();
        assert_eq!(place.verb, core_types::ORDER_VERB_PLACE);
        assert_eq!(place.prev_client_oid, 0, "a place acts on nothing");
        assert_eq!(modify.verb, core_types::ORDER_VERB_MODIFY);
        assert_ne!(
            modify.verb, place.verb,
            "the two must be distinguishable in the stream"
        );
    }

    /// A `Ctx` that never heard of the verbs answers `Unsupported`,
    /// not `Ok`. Forty `impl Ctx` blocks take these defaults.
    #[test]
    fn the_default_ctx_verbs_refuse() {
        struct Bare;
        impl Ctx for Bare {
            fn submit(&mut self, _o: Order) -> Result<(), SubmitErr> {
                Ok(())
            }
            fn now_ns(&self) -> NsTs {
                0
            }
        }
        let mut b = Bare;
        assert_eq!(b.cancel(a_cancel()), Err(SubmitErr::Unsupported));
        assert_eq!(b.modify(7, an_order()), Err(SubmitErr::Unsupported));
    }

    /// BOOK: buys one unit on every tick, sells one, or waits.
    struct OneATick {
        way: std::rc::Rc<std::cell::Cell<Option<Side>>>,
        oid: u64,
        refused: std::rc::Rc<std::cell::Cell<u32>>,
    }
    impl strategy_core::StrategyCounters for OneATick {}
    impl Strategy for OneATick {
        fn on_start<C: Ctx>(&mut self, _ctx: &mut C) -> Result<(), StrategyError> {
            Ok(())
        }
        fn on_tick<C: Ctx>(&mut self, t: &Tick, ctx: &mut C) {
            let Some(side) = self.way.get() else { return };
            let px = if side == Side::Ask { t.bid_px } else { t.ask_px };
            self.oid += 1;
            let o = Order::new(t.ts_ns, VenueId::Binance, t.sym, side, 1, px, Qty::from_raw(1_000_000), self.oid)
                .with_ttl_ns(60_000_000_000);
            if ctx.submit(o) == Err(SubmitErr::Refused) {
                self.refused.set(self.refused.get() + 1);
            }
        }
        fn on_signal<C: Ctx>(&mut self, _s: &Signal, _ctx: &mut C) {}
        fn on_fill<C: Ctx>(&mut self, _f: &Fill, _ctx: &mut C) {}
        fn on_timer<C: Ctx>(&mut self, _now: NsTs, _ctx: &mut C) {}
        fn timer_period_ns(&self) -> u64 {
            u64::MAX
        }
        fn on_stop<C: Ctx>(&mut self, _ctx: &mut C) {}
    }

    /// **BOOK — the guard sits between every member and every arm.** Through the
    /// real paper matcher: growth stops at the limit, the way out stays open,
    /// and without a guard nothing changes.
    #[test]
    fn the_book_guard_stops_growth_and_never_the_way_out() {
        for limit in [Some(300_000_000i64), None] {
            let (way, refused) = (std::rc::Rc::new(std::cell::Cell::new(Some(Side::Bid))), std::rc::Rc::new(std::cell::Cell::new(0)));
            let (mut tp, tc) = split_tick_lanes();
            let (_ep, ec) = split_event_lanes();
            let (_dp, dc) = split_depth_lanes();
            let (_op, oc) = split_opt_lanes();
            let (_sp, sc) = Ring::<Signal, SIGNAL_RING_SIZE>::new().split();
            let (_fp, fc) = split_fill_lanes();
            let (_ap, ac) = Ring::<AiCmd, AI_RING_SIZE>::new().split();
            let (_tblp, tblc) = Ring::<RuleTableSlot, RULE_TABLE_RING_SLOTS>::new().split();
            let strat = OneATick { way: way.clone(), oid: 0, refused: refused.clone() };
            let mut eng = Engine::new(strat, PaperDispatcher::new(), tc, ec, dc, oc, sc, fc, ac, Arc::new(AiIngressStatus::new()), tblc);
            if let Some(l) = limit {
                eng.set_book_guard(BookGuard::new(
                    book_guard::BookLimits { max_gross_1e6: l, max_day_loss_1e6: 1_000_000_000_000 },
                    0,
                    0,
                    false,
                ));
            }
            eng.start().unwrap();
            let sym = core_types::make_symbol_id(VenueId::Binance, 512);
            let mut turn = |eng: &mut Engine<OneATick, PaperDispatcher>, n: usize| {
                let mut i = 0;
                while i < n {
                    let px = Price::from_raw(100_000_000);
                    let q = Qty::from_raw(50_000_000);
                    assert!(tp[VenueId::Binance as usize].try_push_ref(&Tick::new(now_ns(), VenueId::Binance, sym, 0, px, q, px, q)));
                    eng.tick(16);
                    i += 1;
                }
                eng.poll_book_guard(now_ns(), 0);
            };
            turn(&mut eng, 10);
            match limit {
                Some(l) => {
                    let v = *eng.book_guard().unwrap().view();
                    assert_eq!((v.gross_1e6, v.open_1e6), (0, l), "three of ten, ordered and not filled");
                    assert_eq!((refused.get(), v.refused_gross), (7, 7));
                    // Past the paper law's activation the three fill.
                    std::thread::sleep(std::time::Duration::from_millis(400));
                    way.set(None);
                    turn(&mut eng, 1);
                    let v = *eng.book_guard().unwrap().view();
                    assert_eq!((v.gross_1e6, v.open_1e6), (l, 0));
                    way.set(Some(Side::Ask));
                    turn(&mut eng, 3);
                    assert_eq!(refused.get(), 7, "every sale of what is held passed");
                    assert_eq!(eng.disp.stats().accepted, 6);
                }
                None => {
                    assert!(eng.book_guard().is_none() && eng.poll_book_guard(1, 1).is_none());
                    assert_eq!((refused.get(), eng.disp.stats().accepted), (0, 10));
                }
            }
        }
    }
}

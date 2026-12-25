// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Anton (darkcite)

//! # ingress-hyperliquid run-loop
//!
//! Hyperliquid public WS over TLS. Same opening-handshake shape as
//! every ingress; steady state is push-driven:
//!
//! ```text
//! Connecting ──► NeedsWsWrite ──► AwaitingWsUpgrade ──► Steady ──┐
//!      ▲                                                          │
//!      └──────────────── Closed / Err / Stale ────────────────────┘
//! ```
//!
//! On entry to `Steady` the driver queues **one subscribe frame per
//! configured subscription** — Hyperliquid has no batch form; N
//! frames sit far inside the 2000 client msgs/min budget. Every
//! subscription must be acknowledged by a `subscriptionResponse`
//! echo within [`HL_SUB_ACK_BUDGET_NS`]; the expected/found bitmask
//! is checked by [`session_health`] and a missed deadline fails the
//! session (**without** a debug assert — ack latency is a venue
//! timing condition, not a code invariant; contrast venue `error`
//! frames, which are misconfiguration and crash debug builds).
//!
//! Keepalive is the venue-specific `{"method":"ping"}` text frame
//! queued when `core_net::Keepalive` says so (50 s interval vs the
//! venue's 60 s idle cutoff); the `{"channel":"pong"}` answer counts
//! as activity like any frame.
//!
//! Integrity per §6.2: **staleness only** — stateless snapshots have
//! no chain. [`crate::HlStaleness`] is armed once all acks verify;
//! a coin whose `l2Book` venue time stops advancing within the
//! budget trips `gaps_total` and ends the session with
//! [`RunResult::Stale`] (reconnect; the next snapshot recovers all
//! state by construction).
//!
//! ## Oversize-frame guard
//!
//! `l2Book` snapshots are ≤ 20 levels/side (~2 KiB) — [`RX_BUF_SIZE`]
//! (256 KiB, OKX-sized) is two orders of magnitude of headroom. The
//! guard still applies: a frame that cannot fit the rx buffer never
//! completes — detected (buffer full + frame incomplete) and failed
//! rather than livelocked (fail-fast doctrine).
//!
//! ## Reconnect hygiene — dead HIP-4 instances (2026-09-26)
//!
//! The venue answers a subscribe to a SETTLED or unknown coin by
//! dropping the whole socket: a bare FIN, no `error` frame, no Close
//! (probed from the engine host). A reconnect that re-subscribed a
//! family's settled instance therefore died within a second, before
//! `outcomeMetaUpdates` (subscribed last) could deliver the successor
//! — and that channel replays nothing on subscribe, so a missed
//! `outcomeCreated` never comes back — and the lane reconnected every
//! ~1.2 s until the process restarted. Three rules close it:
//!
//! 1. [`Driver::reset_for_reconnect`] retires every family whose
//!    instance settled or passed its expiry before the sweep can name
//!    it; the caller re-discovers successors over `/info`
//!    ([`Driver::rebind_dormant`]).
//! 2. [`session_health`] stops judging an instance's rows at its
//!    expiry, not only at `outcomeSettled` — the expiry + 10 s
//!    staleness trip was what started the loop.
//! 3. Every error and every peer-initiated end names itself on the
//!    status slot — the T1(a) triple, now with `peer-eof` /
//!    `peer-close` + code — so the caller's `run-loop returned` line
//!    says what `res=Disconnected` never did (`IdleTimeout`, `Stale`
//!    and `Stopped` are named by `res` itself).
//!
//! Everything after the handshake is zero-alloc: parsers slice the
//! rx buffer in place; subscribe frames are masked into tx from their
//! wire parts, pings from their literal; the only copy is the 64-byte
//! `Tick` moved into the ring.

use core::sync::atomic::{AtomicBool, Ordering};
use std::io;
use std::sync::Arc;

use core_metrics::{IngressState, IngressStatus};
use core_net::{
    constant_time_eq, expected_accept, queue_masked_text_frame, queue_masked_text_frame_parts,
    read_server_handshake, sec_websocket_key_from_seed, write_client_handshake,
    ws_mask_from_counter, ws_read_frame, ws_unmask_in_place, ws_write_pong, Drained,
    HandshakeResult, IoBuf, Keepalive, KeepaliveAction, ReqKind, RxFill, Status, SubErr, SubId,
    SubTable, Transport, WsOpcode, WsReadResult,
};
use core_ring::Producer;
use core_time::{now_ns, FeedClock, WallAnchor};
use core_types::{
    trade_routed, Capture, ChannelEvent, ChannelId, DepthLevel, DepthPair, DepthTopK, Price, Qty,
    SymbolId, Tick, TradePrint, VenueId, DEPTH_K, EVENT_LANE_TRADE, EVENT_RING_SIZE,
    EVENT_TRADE_RESERVE, TICK_FLAG_STALE, TRADE_AGGRESSOR_BUY, TRADE_AGGRESSOR_SELL,
    TRADE_RING_SIZE,
};

use crate::discovery::{parse_outcome_spec, HlOutcomeSpec};
use crate::family::{pack_roll_seq, HlFamilyTable, HlRollStatus, ROLL_ACK_ALL, ROLL_CHANNELS};
use crate::{
    bit_of, classify, coin_wants_asset_ctx, expected_mask, extract_coin, is_empty_data_array,
    is_outcome_coin, is_unsub_response, outcome_meta_description, parse_active_asset_ctx,
    parse_all_mids, parse_bbo, parse_l2book_depth, parse_l2book_header, parse_outcome_meta,
    parse_sub_response, parse_trade, sub_id_of, subscription_parts, GlobalBits, HlChannel,
    HlCoinTable, HlMsgKind, HlStaleness, HlSubVerb, MaskBits, ALL_MIDS_BIT, CHANNELS_PER_COIN,
    HL_MAX_COINS, OUTCOME_CREATED, OUTCOME_ENC_NONE, OUTCOME_META_BIT, OUTCOME_SETTLED,
    PING_PAYLOAD,
};

// ---------------------------------------------------------------
// Sizing
// ---------------------------------------------------------------

/// Rx buffer: an `l2Book` snapshot is ≤ 20 levels/side (~2 KiB);
/// 256 KiB (OKX-sized) absorbs bursts of snapshots across all
/// configured coins plus `allMids` sweeps. Boot-time allocation.
pub const RX_BUF_SIZE: usize = 256 * 1024;

/// Tx buffer: handshake + up to [`MAX_SUBS`] individually-framed
/// subscribes (~100 B masked each) + pings.
///
/// **16 KiB → 64 KiB (BIN15 O2.)** Two pressures grew at once:
/// [`HL_MAX_COINS`] 16 → 32 put [`MAX_SUBS`] at 130 (≈ 13 KiB in the
/// single drive cycle that queues them all, which 16 KiB barely
/// covered), and a family ROLL queues 12 more frames mid-session —
/// six unsubscribes and six subscribes — for every family that rolls
/// inside one drain. 64 KiB is a boot-time allocation and removes
/// both cliffs; a full tx is an `io::Error` that kills the session,
/// so the margin is worth more than the 48 KiB.
pub const TX_BUF_SIZE: usize = 64 * 1024;

/// Tick-ring capacity. Must equal `engine::TICK_RING_SIZE` — the cli
/// const-asserts the equality when wiring lanes (8a §3.3 pattern).
pub const TICK_RING_CAP: usize = 16_384;

/// Upper bound on subscriptions: 4 per-coin channels ×
/// [`HL_MAX_COINS`] + `allMids` + `outcomeMetaUpdates`.
pub const MAX_SUBS: usize = CHANNELS_PER_COIN * HL_MAX_COINS + 2;

/// Ack deadline: every subscribe must be echoed within this budget
/// of entering `Steady` (acks normally arrive within one RTT; 5 s
/// tolerates a congested venue without masking a dead sub).
pub const HL_SUB_ACK_BUDGET_NS: u64 = 5_000_000_000;

/// **ROLLWATCH — the roll watchdog's delay.** A bound family whose
/// instance expired more than this long ago, with no roll replacing it,
/// ends the session ([`RunResult::RollOverdue`]); the caller's reconnect
/// path then retires it and re-discovers its successor over `/info` —
/// the recovery the frequent staleness reconnects gave by accident, made
/// explicit now that sessions last hours.
///
/// 30 s: every in-session 15-minute roll in the captures landed between
/// 2.7 and 13.9 s after the expiry (the venue creates the successor about
/// 3.5 s after it), so 30 s is more than twice the slowest one seen and a
/// roll that is merely slow is never pre-empted. A false fire costs one
/// reconnect. It is also well under the family's next `outcomeCreated`
/// (about 903 s after the expiry), which would otherwise be the first
/// recovery.
pub const HL_ROLL_OVERDUE_NS: u64 = 30_000_000_000;

/// ROLLRETRY (2026-12-24): how long a session may run with a retired
/// family still waiting for its successor before it ends to re-read
/// `/info`. The watchdog above fires once; when that one re-read failed,
/// or ran before the venue listed the successor, the family used to wait
/// for its NEXT instance and sat out a whole 15-minute market.
pub const HL_ROLL_RETRY_NS: u64 = 60_000_000_000;

/// ROLLRETRY: re-reads per stuck roll. A deployer that stopped creating
/// instances costs three reconnects, never one a minute.
pub const HL_ROLL_RETRIES_MAX: u8 = 3;

/// ROLLRETRY: no retry starts this close to a bound family's expiry — a
/// reconnect blanks every book for about a second, and the minute before an
/// expiry is when those books matter most. The retry moves past the expiry
/// and its overdue delay.
pub const HL_ROLL_RETRY_QUIET_NS: u64 = 40_000_000_000;

// ---------------------------------------------------------------
// Subscription kinds for the core-net SubTable
// ---------------------------------------------------------------

/// Subscription-table tag (mirrors [`HlChannel`] + free sentinel).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum HlSubKind {
    /// `bbo`.
    Bbo = 0,
    /// `l2Book`.
    L2Book = 1,
    /// `trades`.
    Trades = 2,
    /// `activeAssetCtx`.
    AssetCtx = 3,
    /// `allMids`.
    AllMids = 4,
    /// `outcomeMetaUpdates`.
    OutcomeMeta = 5,
    /// Slot free.
    None = 255,
}

impl ReqKind for HlSubKind {
    const FREE: Self = HlSubKind::None;
}

impl HlSubKind {
    #[inline]
    const fn from_channel(c: HlChannel) -> Self {
        match c {
            HlChannel::Bbo => HlSubKind::Bbo,
            HlChannel::L2Book => HlSubKind::L2Book,
            HlChannel::Trades => HlSubKind::Trades,
            HlChannel::ActiveAssetCtx => HlSubKind::AssetCtx,
            HlChannel::AllMids => HlSubKind::AllMids,
            HlChannel::OutcomeMetaUpdates => HlSubKind::OutcomeMeta,
        }
    }
}

/// Subscription-table capacity (= [`MAX_SUBS`]).
pub const SUB_CAP: usize = MAX_SUBS;

// ---------------------------------------------------------------
// State + outer result
// ---------------------------------------------------------------

/// Run-loop state.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum State {
    /// TLS handshake in progress.
    Connecting,
    /// TLS ready; WebSocket opening request not yet sent.
    NeedsWsWrite,
    /// Opening request sent; awaiting `101 Switching Protocols`.
    AwaitingWsUpgrade,
    /// Upgraded — subscribed, pushes flowing.
    Steady,
    /// Peer closed.
    Closed,
}

/// How a run-loop invocation terminated.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RunResult {
    /// External stop flag observed.
    Stopped,
    /// Peer closed the connection.
    Disconnected,
    /// No inbound bytes within the keepalive idle budget — caller
    /// reconnects.
    IdleTimeout,
    /// A coin's `l2Book` venue time stopped advancing within the
    /// staleness budget (§6.2) — caller reconnects; the next
    /// snapshot recovers all state by construction. `gaps_total`
    /// was incremented (module doc).
    Stale,
    /// Fatal transport / protocol error (includes venue `error`
    /// frames and a missed ack deadline — fail-fast).
    Error,
    /// ROLLWATCH: a bound family's instance expired more than
    /// [`HL_ROLL_OVERDUE_NS`] ago and no roll replaced it — caller
    /// reconnects, which retires the family and re-discovers its
    /// successor. Counted on `HlRollStatus::roll_overdue`; the family and
    /// instance are [`Driver::last_roll_overdue`].
    RollOverdue,
    /// ROLLRETRY: a retired family still has no successor
    /// [`HL_ROLL_RETRY_NS`] into the session — caller reconnects and
    /// re-reads `/info`, at most [`HL_ROLL_RETRIES_MAX`] times a stuck
    /// roll.
    RollRetry,
}

/// RFC 6455 §7.4.1 status 1005: a Close frame that carried no code.
const WS_CLOSE_NO_STATUS: u16 = 1005;

// ---------------------------------------------------------------
// Driver
// ---------------------------------------------------------------

/// Mutable per-connection state owned by the run-loop. Preallocated
/// at construction; never reallocates in steady state.
///
/// **Single-writer invariant.** One thread drives one `Driver`; the
/// `PhantomData<UnsafeCell<()>>` marker makes it `!Sync` so sharing
/// is a compile error. `Send` stays allowed — the cli moves it onto
/// its dedicated ingress thread at boot.
pub struct Driver {
    state: State,
    rx: IoBuf,
    tx: IoBuf,
    sec_key: [u8; 24],
    expected_accept_val: [u8; 28],
    last_activity_ns: u64,
    mask_counter: u64,
    /// T2T T0: `now_ns()` at the top of the current read turn
    /// ([`drive_one`]); every tick parsed in the turn carries its lag from
    /// here (`Tick::rx_lag_ns`). 0 before the first turn.
    turn_ns: u64,
    /// T2T T1-b: inside this window the loop polls without blocking, so a
    /// trigger frame is read the moment it lands, never after a kernel
    /// wake-up. Off until the boot publishes a member's window.
    hot: Option<Arc<core_time::HotCell>>,
    /// T2T T1-b: this poll iteration is inside the window, so each step
    /// reads once ([`core_net::fill_rx_once`]) and parses what landed.
    hot_turn: bool,

    /// Boot-built `coin → SymbolId` map (venue-namespaced ids).
    coins: HlCoinTable,
    /// Acknowledged subscriptions.
    subs: SubTable<HlSubKind, SUB_CAP>,
    /// Per-coin ack bits this session must collect ([`expected_mask`]).
    expected: MaskBits,
    /// Per-coin ack bits collected so far.
    found: MaskBits,
    /// BIN15 O2: the two venue-GLOBAL ack bits, split out of
    /// [`MaskBits`] when 32 coins × 4 channels filled it exactly.
    expected_global: GlobalBits,
    /// Global ack bits collected so far.
    found_global: GlobalBits,
    /// BIN15 O2: rolling HIP-4 families. Empty ⇒ every path below is
    /// the pre-BIN15 one, bit for bit.
    families: HlFamilyTable,
    /// Roll counters and the O8 one-sided-`bbo` count, shared with
    /// `/metrics` — a private, unpublished slot until
    /// [`Self::set_families`] hands over the published one.
    roll_status: Arc<HlRollStatus>,
    /// BIN15 O2: the boot's monotonic↔wall anchor.
    ///
    /// A HIP-4 expiry is a WALL instant (`time:20260912-0630`), and
    /// every clock in this loop is MONOTONIC-since-boot. Comparing
    /// the two directly is how a family silently matches nothing —
    /// the expiry looks like it is 55 years away. Taken at
    /// `set_families` (boot; two syscalls) and never re-taken: a
    /// reconnect is not a new clock.
    wall: WallAnchor,
    /// Per-coin `l2Book` staleness monitor (armed on verification).
    staleness: HlStaleness,
    /// Ack deadline budget (ns from `Steady` entry).
    sub_ack_budget_ns: u64,
    /// `now_ns` at the upgrade→Steady edge (ack-deadline anchor).
    steady_since_ns: u64,
    /// BIN15 O2 / E7 R0: the boot-bound families have been announced
    /// (see [`emit_boot_rolls`]). Once per process, never on reconnect.
    boot_rolls_emitted: bool,
    /// MONOTONIC instant of the next bound family instance's expiry —
    /// the one compare [`session_health`] makes per iteration before
    /// `unwatch_expired` sweeps; `u64::MAX` when none is ahead, 0 to
    /// force a sweep (set on every change of the bindings).
    next_expiry_ns: u64,
    /// ROLLWATCH: MONOTONIC instant at which the earliest bound family
    /// whose instance has EXPIRED becomes overdue (its expiry +
    /// [`HL_ROLL_OVERDUE_NS`]); `u64::MAX` when none. Computed by
    /// `unwatch_expired` with the schedule above, so it is re-derived
    /// after every roll (a roll sets `next_expiry_ns` to 0).
    roll_overdue_ns: u64,
    /// ROLLRETRY: MONOTONIC instant this session ends to look for a
    /// retired family's successor again; `u64::MAX` when none waits or the
    /// retries are spent.
    roll_retry_at_ns: u64,
    /// ROLLRETRY: retries spent on the current stuck roll. Zeroed when the
    /// watchdog fires for a new one and when no family waits.
    roll_retries: u8,
    /// ROLLWATCH: the last overdue family and the instance it was stuck
    /// on, `(family, outcome)` — for the caller's one log line.
    last_overdue: Option<(u8, u32)>,
    /// BIN15 O2: the spec of the roll phase 1 decided on, read by phase
    /// 2 when the dispatch is `Roll` — parked here because inside the
    /// dispatch value it would widen it past the 64 B bound.
    roll_spec: HlOutcomeSpec,
    /// WS10-B for outcome legs (2026-09-19): the change gate per coin
    /// slot — the last top-K snapshot captured, and the row the next
    /// `l2Book` walk lifts its levels into, in place. A push whose top
    /// five levels did not move (the venue re-sends the whole book on
    /// a 5.3 s timer; 59 % of pushes change nothing) writes nothing; a
    /// changed one becomes the last snapshot by a row flip, never a
    /// 192 B copy. Boot-owned, one pair per [`HL_MAX_COINS`] slot;
    /// outcome and (XMM XH1) perp coins touch theirs, spot coins never.
    depth: Box<[DepthPair]>,
    /// BIN15 O8b (2026-10-23): each outcome leg's OWN top of book, as
    /// its last `bbo` said it, indexed like the [`HlCoinTable`] rows. The
    /// venue's `bbo` for a HIP-4 leg carries that leg's resting orders
    /// only: a `null` side is EMPTY, and the other leg's best bid is
    /// this leg's best ask (`1 − b`; buying here mints the pair against
    /// it), so a leg's two-sided touch is composed from both legs' rows
    /// ([`compose_outcome`]). Boot-owned; zeroed per connection and when
    /// a family rolls or retires.
    own: Box<[OwnBbo]>,
    /// FASTBOOK: the boot asked for the venue's fast `l2Book`
    /// ([`Self::set_fast_book`]). `false` = every frame this driver ever
    /// queues is byte-identical to the pre-FASTBOOK ingress.
    fast_book: bool,
    /// FASTBOOK: this connection's `l2Book` frames carry the flag. Fixed
    /// per connection ([`Self::reset_for_reconnect`]) so an unsubscribe
    /// names the object its subscribe did; dropped only when the venue
    /// answers without the flag.
    fast_on: bool,
    /// FASTBOOK, per coin row: its last subscribe carried the flag and the
    /// venue has not answered without it — so its unsubscribe carries it too,
    /// whatever the venue granted the other rows.
    fast_row: [bool; HL_MAX_COINS],
    /// FASTBOOK: this connection's fast book went quiet on a live socket.
    fast_failed: bool,
    /// FASTBOOK: connections opened before this instant ask for the
    /// normal book (0 = never failed).
    fast_retry_at_ns: u64,
    /// Set once the post-upgrade subscribe frames have been queued.
    subscribed: bool,
    /// Set once every expected ack is in — `found & expected ==
    /// expected`, and the same for the global bits (staleness armed at
    /// that edge).
    verified: bool,
    /// VT2: this connection's venue-clock offset estimator + staleness
    /// judge for `bbo` (`time`, ms — block-paced, so the 700 ms default
    /// is cadence + delay). Reset on reconnect; threshold = venue
    /// default or `--stale-after-ms hl:<ms>` via
    /// [`Self::set_stale_after_ms`]. Distinct from the §6.2
    /// [`HlStaleness`] monitor, which watches `l2Book` cadence per coin
    /// and kills the session — this one flags individual ticks.
    feed_clock: FeedClock,
    /// HK32: each coin row's arrival sequencer — the `Tick.venue_seq`
    /// law (crate docs) — indexed like the [`HlCoinTable`] rows. ONE per
    /// row across both tick sources of an outcome leg (`bbo` and the
    /// `l2Book` touch: one book, one block clock). Its ordinal is
    /// process-lifetime and survives a roll (the row's `SymbolId` is the
    /// family's, fixed), so it never falls under a book; its clock is per
    /// connection ([`Self::reset_for_reconnect`]).
    coin_seq: [core_types::ArrivalSeq; HL_MAX_COINS],
    /// XMM XH1: the engine's trade-print lane, attached by
    /// [`Self::set_trade_lane`] (boot). `None` = prints are captured and
    /// go nowhere else — every driver before XH1, and every test that
    /// does not attach one.
    trade_tx: Option<Producer<TradePrint, TRADE_RING_SIZE>>,
    /// PVM B'1: the pine slot's Trade route on this ingress's event
    /// lane, attached by [`Self::set_trade_route`] (boot). Empty = no
    /// Trade event is ever pushed (every boot without the pine slot).
    trade_route: &'static [SymbolId],
    /// `!Sync` marker — see struct doc.
    _not_sync: ::core::marker::PhantomData<::core::cell::UnsafeCell<()>>,
}

impl Driver {
    /// Allocate buffers (boot-time) and seed the handshake nonce.
    /// `coins` maps every configured coin (HIP-4 `#<enc>` included);
    /// `staleness_budget_ns` is the §6.2 per-coin budget (default
    /// [`crate::HL_STALENESS_BUDGET_NS`]); `sub_ack_budget_ns` the
    /// ack deadline (default [`HL_SUB_ACK_BUDGET_NS`]).
    pub fn new(
        nonce_seed: u64,
        coins: HlCoinTable,
        staleness_budget_ns: u64,
        sub_ack_budget_ns: u64,
    ) -> Self {
        let sec_key = sec_websocket_key_from_seed(nonce_seed);
        let accept = expected_accept(&sec_key);
        Self {
            state: State::Connecting,
            rx: IoBuf::with_capacity(RX_BUF_SIZE),
            tx: IoBuf::with_capacity(TX_BUF_SIZE),
            sec_key,
            expected_accept_val: accept,
            last_activity_ns: 0,
            turn_ns: 0,
            hot: None,
            hot_turn: false,
            mask_counter: 0,
            coins,
            subs: SubTable::new(),
            expected: 0,
            found: 0,
            expected_global: 0,
            found_global: 0,
            families: HlFamilyTable::new(),
            roll_status: Arc::new(HlRollStatus::new()),
            wall: WallAnchor::new(0, 0),
            staleness: HlStaleness::new(staleness_budget_ns),
            sub_ack_budget_ns,
            steady_since_ns: 0,
            boot_rolls_emitted: false,
            next_expiry_ns: 0,
            roll_overdue_ns: u64::MAX,
            roll_retry_at_ns: u64::MAX,
            roll_retries: 0,
            last_overdue: None,
            roll_spec: HlOutcomeSpec::empty(0),
            depth: vec![DepthPair::new(DepthTopK::new(0, VenueId::Hyperliquid, 0, 0, [DepthLevel::EMPTY; DEPTH_K], [DepthLevel::EMPTY; DEPTH_K])); HL_MAX_COINS]
                .into_boxed_slice(),
            // COPY: boot-time, one 40 B row per coin slot.
            own: vec![OwnBbo::NONE; HL_MAX_COINS].into_boxed_slice(),
            fast_book: false,
            fast_on: false,
            fast_row: [false; HL_MAX_COINS],
            fast_failed: false,
            fast_retry_at_ns: 0,
            subscribed: false,
            verified: false,
            feed_clock: FeedClock::new(VenueId::Hyperliquid.default_stale_after_ms()),
            coin_seq: [core_types::ArrivalSeq::ZERO; HL_MAX_COINS],
            trade_tx: None,
            trade_route: &[],
            _not_sync: ::core::marker::PhantomData,
        }
    }

    /// XMM XH1: attach the engine's trade-print lane (boot-only). From
    /// here every parsed `trades` row is pushed to the engine as well as
    /// captured; a full ring drops the print and bumps
    /// `IngressStatus::trade_ring_drops`. The driver outlives reconnects,
    /// so the lane is attached once per process.
    pub fn set_trade_lane(&mut self, tx: Producer<TradePrint, TRADE_RING_SIZE>) {
        self.trade_tx = Some(tx);
    }

    /// PVM B'1: attach the pine slot's spawn-time Trade route (≤
    /// `TRADE_ROUTE_MAX` syms). A routed print is pushed onto the event
    /// lane as its capture row's `ChannelEvent` only while the spawn
    /// mask carries `EVENT_LANE_TRADE`. Boot-only.
    pub fn set_trade_route(&mut self, route: &'static [SymbolId]) {
        debug_assert!(route.len() <= core_types::TRADE_ROUTE_MAX);
        self.trade_route = route;
    }

    /// T2T T1-b: read the hot window from `cell` (set by the boot once a
    /// member's window is known). Boot-time, before the first connect.
    pub fn set_hot_cell(&mut self, cell: Arc<core_time::HotCell>) {
        self.hot = Some(cell);
    }

    /// FASTBOOK (2026-12-24): ask for the venue's fast `l2Book` from the
    /// next connection on. Boot-time; `false` is the default and changes
    /// no byte on the wire.
    pub fn set_fast_book(&mut self, on: bool) {
        self.fast_book = on;
    }

    /// Whether this connection's book is the fast one.
    #[inline]
    #[must_use]
    pub fn fast_book_on(&self) -> bool {
        self.fast_on
    }

    /// FASTBOOK: choose the next connection's book, from how the last one
    /// ended. A fast connection that never verified, or whose book went
    /// quiet on a live socket, sends the next ones to the normal book for
    /// [`crate::HL_FAST_BOOK_RETRY_NS`]. Runs BEFORE the per-connection
    /// flags it reads are cleared.
    fn choose_book(&mut self, now_ns: u64) {
        if self.fast_on && (self.fast_failed || (self.subscribed && !self.verified)) {
            self.fast_retry_at_ns = now_ns.saturating_add(crate::HL_FAST_BOOK_RETRY_NS);
            self.roll_status.inc_fast_book_fallbacks();
        }
        self.fast_failed = false;
        self.fast_on = self.fast_book && now_ns >= self.fast_retry_at_ns;
        self.roll_status.set_fast_book_on(self.fast_on);
    }

    /// Whether the loop must not block now (T2T T1-b).
    #[inline]
    fn hot_now(&self) -> bool {
        match self.hot.as_ref() {
            Some(c) => c.is_hot_now(),
            None => false,
        }
    }

    /// BIN15 O2: attach the rolling families and the counter slot
    /// `/metrics` reads (the rolls, and the O8 one-sided-`bbo` drop).
    ///
    /// Boot-time only, before the first connect. A driver that never
    /// gets this call has no families, takes no roll path and is
    /// bit-identical to the pre-BIN15 ingress — which is why this is a
    /// setter and not a constructor parameter.
    pub fn set_families(
        &mut self,
        families: HlFamilyTable,
        roll_status: Arc<HlRollStatus>,
        wall: WallAnchor,
    ) {
        roll_status.set_dormant(families.dormant_count() as u64);
        self.families = families;
        self.roll_status = roll_status;
        self.wall = wall;
    }

    /// The rolling families (boot tells, tests).
    #[inline]
    #[must_use]
    pub fn families(&self) -> &HlFamilyTable {
        &self.families
    }

    /// VT2: override the staleness threshold (operator
    /// `--stale-after-ms hl:<ms>`). Boot-time only — re-arms the
    /// estimator unlearned, exactly like a fresh connection.
    #[inline]
    pub fn set_stale_after_ms(&mut self, ms: u32) {
        self.feed_clock = FeedClock::new(ms);
    }

    /// VT2: the connection's smoothed `bbo` feed delay in ms.
    #[inline]
    pub fn feed_delay_ema_ms(&self) -> u32 {
        self.feed_clock.delay_ema_ms()
    }

    /// Current state (metrics + tests).
    #[inline]
    pub fn state(&self) -> State {
        self.state
    }

    /// Force a state in tests.
    #[cfg(test)]
    pub(crate) fn set_state(&mut self, s: State) {
        self.state = s;
    }

    /// Acknowledged-subscription count.
    #[inline]
    pub fn sub_count(&self) -> usize {
        self.subs.count()
    }

    /// Whether every expected subscription has been acknowledged.
    #[inline]
    pub fn is_verified(&self) -> bool {
        self.verified
    }

    /// Reset per-connection state for a reconnect. Subscriptions,
    /// ack masks and the staleness monitor are connection-scoped.
    ///
    /// Also retires every family bound to a dead instance (settled, or
    /// past its expiry) before the next subscribe sweep can name it,
    /// and returns how many — the caller logs them and re-discovers
    /// their successors ([`Self::rebind_dormant`]).
    pub fn reset_for_reconnect(&mut self, nonce_seed: u64) -> usize {
        self.choose_book(now_ns());
        self.state = State::Connecting;
        self.rx.clear();
        self.tx.clear();
        self.sec_key = sec_websocket_key_from_seed(nonce_seed);
        self.expected_accept_val = expected_accept(&self.sec_key);
        self.last_activity_ns = 0;
        self.mask_counter = 0;
        self.subs.clear();
        self.expected = 0;
        self.found = 0;
        self.expected_global = 0;
        self.found_global = 0;
        // BIN15 O2: a reconnect re-subscribes the table's CURRENT
        // bindings like any coin (§4.3 rule 4), so the families and
        // their live instances survive — only the in-flight ack
        // bookkeeping is connection-scoped. A DEAD instance does not
        // survive: `retire_dead_families` below takes it off the table.
        let mut f = 0usize;
        while f < self.families.len() {
            if let Some(row) = self.families.get_mut(f) {
                row.pending_ack = 0;
                row.ack_deadline_ns = 0;
                row.ack_retried = false;
            }
            f += 1;
        }
        self.staleness.disarm();
        // ROLLWATCH: session-scoped; the next verification's sweep
        // re-derives it from the surviving bindings.
        self.roll_overdue_ns = u64::MAX;
        self.roll_retry_at_ns = u64::MAX;
        self.steady_since_ns = 0;
        self.subscribed = false;
        self.verified = false;
        // VT2: a new connection is a new offset; the threshold stays.
        self.feed_clock.reset();
        // HK32: every row's ordinal stays (monotone — no book sees it
        // fall); its clock is zeroed, so a reconnect clears a clock a
        // far-future stamp poisoned. rx is cleared and the old socket gone:
        // no tick of the old connection can follow.
        core_types::ArrivalSeq::reset_clocks(&mut self.coin_seq);
        // O8b: a new connection re-sends every leg's book; nothing of the
        // old one may stand in for it.
        self.own.fill(OwnBbo::NONE);
        self.retire_dead_families(self.wall.wall_of(now_ns()))
    }

    /// Retire every family whose bound instance is dead — settled, or
    /// past its expiry at WALL instant `wall_now_ns`
    /// ([`HlFamily::instance_dead`](crate::family::HlFamily::instance_dead)):
    /// its rows go EMPTY, so the next subscribe sweep and ack mask skip
    /// it, and it waits for a successor. Returns how many.
    ///
    /// Why, and why only between sessions: the venue drops the socket on
    /// a subscribe to a settled or expired coin (a bare FIN, probed
    /// 2026-09-26), and `outcomeMetaUpdates` replays nothing on
    /// subscribe, so an `outcomeCreated` a dead session missed never
    /// comes back. A reconnect that re-subscribed the old binding
    /// therefore died within a second, every second, until the process
    /// restarted — 15 190 reconnects on 2026-09-26 alone. On a LIVE
    /// session the dead coins stay bound and subscribed (the venue keeps
    /// an existing subscription) until `perform_roll` adopts the
    /// successor.
    fn retire_dead_families(&mut self, wall_now_ns: u64) -> usize {
        debug_assert!(
            self.state == State::Connecting && !self.subscribed,
            "families are retired between sessions only"
        );
        let mut retired = 0usize;
        let mut f = 0usize;
        while f < self.families.len() {
            let dead = match self.families.get(f) {
                Some(row) => row.instance_dead(wall_now_ns),
                None => false,
            };
            if dead {
                // `retire` refuses only a row index the table never
                // handed out — a programming error, never venue input.
                if let Some(row) = self.families.get(f) {
                    self.own[usize::from(row.coin_idx[0]) % HL_MAX_COINS] = OwnBbo::NONE;
                    self.own[usize::from(row.coin_idx[1]) % HL_MAX_COINS] = OwnBbo::NONE;
                }
                let ok = self.families.retire(f, &mut self.coins).is_ok();
                debug_assert!(ok, "hl retire: family {f} names a missing coin row");
                retired += usize::from(ok);
            }
            f += 1;
        }
        if retired > 0 {
            // ROLLRETRY: a newly lost family gets its own retries, even when
            // another one has spent them.
            self.roll_retries = 0;
            self.roll_status
                .set_dormant(self.families.dormant_count() as u64);
        }
        retired
    }

    /// Bind every family that names no instance — retired at a
    /// reconnect, or dormant since boot — to the instance trading now
    /// out of a fresh `/info {"type":"outcomeMeta"}` body's `specs`
    /// ([`HlFamilyTable::best_live_spec`], the boot's own rule), judged
    /// on the driver's own WALL anchor. Returns how many were bound.
    ///
    /// Between sessions only: it writes the coin table and never the
    /// wire — the next subscribe sweep subscribes the new coins like any
    /// bound row. Each adoption is announced exactly as `perform_roll`
    /// announces one (a created `InstrumentRoll`), unless the boot
    /// announcement has not gone out yet, in which case
    /// `emit_boot_rolls` announces the binding at the first `Steady`.
    /// A family that still holds an instance is never touched, so no
    /// binding is ever announced twice.
    pub fn rebind_dormant<C: Capture>(
        &mut self,
        specs: &[HlOutcomeSpec],
        event_tx: &mut Producer<ChannelEvent, EVENT_RING_SIZE>,
        event_mask: u16,
        status: &IngressStatus,
        capture: &mut C,
    ) -> usize {
        debug_assert!(
            self.state == State::Connecting && !self.subscribed,
            "families are re-discovered between sessions only"
        );
        let now = now_ns();
        let wall_now = self.wall.wall_of(now);
        let mut bound = 0usize;
        let mut f = 0usize;
        while f < self.families.len() {
            let (vacant, sym_yes) = match self.families.get(f) {
                Some(row) => (row.live.outcome == 0, row.sym[0]),
                None => break,
            };
            if vacant {
                if let Some(spec) = self.families.best_live_spec(f, specs, wall_now) {
                    if self.families.bind(f, &spec, &mut self.coins).is_ok() {
                        bound += 1;
                        self.roll_status.inc_rolls();
                        if self.boot_rolls_emitted {
                            emit_roll_event(
                                now, sym_yes, &spec, f, false, event_tx, event_mask, status,
                                capture,
                            );
                        }
                    }
                }
            }
            f += 1;
        }
        if bound > 0 {
            self.roll_status
                .set_dormant(self.families.dormant_count() as u64);
        }
        bound
    }

    /// ROLLWATCH: the family and the expired instance the last
    /// [`RunResult::RollOverdue`] named — `(family index, outcome id)`.
    #[inline]
    #[must_use]
    pub fn last_roll_overdue(&self) -> Option<(usize, u32)> {
        self.last_overdue.map(|(f, o)| (usize::from(f), o))
    }

    /// Families retired at a reconnect and still waiting for a
    /// successor — the caller re-discovers them while this is non-zero.
    #[inline]
    #[must_use]
    pub fn families_awaiting(&self) -> usize {
        self.families.awaiting_count()
    }

    /// `(acknowledged, expected)` subscriptions of the current session —
    /// how far the subscribe sweep got before a session ended.
    #[inline]
    #[must_use]
    pub fn ack_progress(&self) -> (u32, u32) {
        (
            self.found.count_ones() + self.found_global.count_ones(),
            self.expected.count_ones() + self.expected_global.count_ones(),
        )
    }
}

// ---------------------------------------------------------------
// drive_one — single-tick state machine advance
// ---------------------------------------------------------------

/// Pump the transport once and advance the state machine. Zero-alloc
/// once the handshake has completed.
///
/// * `producer`: this venue's Tick lane. A full ring drops the tick
///   and bumps `IngressStatus::ring_drops`.
/// * `status`: per-ingress observability slot; this thread is its
///   single writer.
///
/// Returns `Ok(true)` when this step's read stopped on a full rx
/// ([`RxFill::Full`]): input may still wait below it, so the caller
/// drives again ([`core_net::drain`]).
#[allow(clippy::too_many_arguments)]
pub fn drive_one<T: Transport, C: Capture>(
    transport: &mut T,
    drv: &mut Driver,
    host: &[u8],
    path: &[u8],
    producer: &mut Producer<Tick, TICK_RING_CAP>,
    event_tx: &mut Producer<ChannelEvent, EVENT_RING_SIZE>,
    event_mask: u16,
    status: &IngressStatus,
    capture: &mut C,
) -> io::Result<bool> {
    // T2T T0: the turn's stamp precedes the read, so a tick's lag holds
    // the read (and its TLS decrypt) as well as the deframe and the parse.
    drv.turn_ns = now_ns();
    flush_tx(transport, drv)?;
    // T2T T1-b: in the window, one read per step — a burst still arriving
    // is parsed wave by wave, not after its last byte.
    let fill = if drv.hot_turn {
        core_net::fill_rx_once(transport, &mut drv.rx)?
    } else {
        core_net::fill_rx(transport, &mut drv.rx)?
    };

    match drv.state {
        State::Connecting => {}
        State::NeedsWsWrite => {
            write_handshake_to_tx(drv, host, path)?;
            drv.state = State::AwaitingWsUpgrade;
        }
        State::AwaitingWsUpgrade => {
            advance_ws_upgrade(drv, status)?;
            if drv.state == State::Steady {
                queue_subscribe_all(drv)?;
                emit_boot_rolls(drv, event_tx, event_mask, status, capture);
            }
        }
        State::Steady => {
            drain_ws_frames(drv, producer, event_tx, event_mask, status, capture)?;
        }
        State::Closed => {}
    }

    // HK2: an EOF closes the session only now — the frames that arrived
    // with the FIN were parsed above — and nothing is flushed to a peer
    // that has closed.
    if fill == RxFill::Eof {
        drv.state = State::Closed;
        return Ok(false);
    }
    flush_tx(transport, drv)?;
    Ok(fill == RxFill::Full)
}

/// I-3 ([`core_net::drain`]): drive the connection until a step makes no
/// progress — its read did not stop on a full rx, it published no tick,
/// its state held — or [`core_net::DRAIN_STEP_CAP`] steps have run.
#[allow(clippy::too_many_arguments)]
fn drive_until_idle<T: Transport, C: Capture>(
    transport: &mut T,
    drv: &mut Driver,
    host: &[u8],
    path: &[u8],
    producer: &mut Producer<Tick, TICK_RING_CAP>,
    event_tx: &mut Producer<ChannelEvent, EVENT_RING_SIZE>,
    event_mask: u16,
    status: &IngressStatus,
    capture: &mut C,
) -> Drained {
    core_net::drain_until_idle!(
        step: drive_one(transport, drv, host, path, producer, event_tx, event_mask, status, capture),
        published: producer.published(),
        key: drv.state(),
        closed: drv.state() == State::Closed,
    )
}

/// Bump `Connecting → NeedsWsWrite` once the transport is TLS-ready.
#[inline]
pub fn note_transport_ready(drv: &mut Driver, status: Status) {
    match status {
        Status::Ready if drv.state == State::Connecting => {
            drv.state = State::NeedsWsWrite;
        }
        Status::Closed => {
            drv.state = State::Closed;
        }
        _ => {}
    }
}

// ---------------------------------------------------------------
// tx / handshake helpers (template shape — see ingress-okx)
// ---------------------------------------------------------------

fn flush_tx<T: Transport>(transport: &mut T, drv: &mut Driver) -> io::Result<()> {
    if drv.tx.is_empty() {
        return Ok(());
    }
    let mut written = 0;
    while written < drv.tx.len() {
        match transport.write(&drv.tx.filled()[written..]) {
            Ok(0) => break,
            Ok(n) => written += n,
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) => return Err(e),
        }
    }
    if written == drv.tx.len() {
        drv.tx.clear();
    } else if written > 0 {
        drv.tx.consume(written);
    }
    Ok(())
}

fn write_handshake_to_tx(drv: &mut Driver, host: &[u8], path: &[u8]) -> io::Result<()> {
    let dst = drv.tx.free_mut();
    let n = write_client_handshake(dst, host, path, &drv.sec_key)
        .map_err(|_| io::Error::other("ws handshake buffer too small"))?;
    drv.tx.advance(n);
    Ok(())
}

fn advance_ws_upgrade(drv: &mut Driver, status: &IngressStatus) -> io::Result<()> {
    match read_server_handshake(drv.rx.filled()) {
        HandshakeResult::Incomplete => Ok(()),
        HandshakeResult::Upgraded {
            accept_start,
            accept_end,
            header_end,
        } => {
            let got = &drv.rx.filled()[accept_start..accept_end];
            if got.len() != drv.expected_accept_val.len()
                || !constant_time_eq(got, &drv.expected_accept_val)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Sec-WebSocket-Accept mismatch",
                ));
            }
            drv.rx.consume(header_end);
            drv.state = State::Steady;
            // D7: publish Up exactly at the upgrade→Steady edge.
            status.set_state(IngressState::Up);
            // D5: the 101 response is inbound activity.
            let now = now_ns();
            drv.last_activity_ns = now;
            drv.steady_since_ns = now;
            status.touch_activity(now);
            status.add_bytes(header_end as u64);
            Ok(())
        }
        HandshakeResult::Malformed => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "malformed server handshake",
        )),
    }
}

// ---------------------------------------------------------------
// Subscribe queueing (one frame per subscription — venue protocol)
// ---------------------------------------------------------------

/// Queue one (un)subscribe frame, its parts masked straight into `tx`.
///
/// Takes the two tx fields, never the driver: every caller reads its
/// coin in place from `drv.coins`, a field disjoint from these, so no
/// coin is copied out first. An unsubscribe awaits no ack (see
/// [`HlSubVerb::Unsubscribe`]).
#[inline]
fn queue_one(
    tx: &mut IoBuf,
    mask_counter: &mut u64,
    verb: HlSubVerb,
    channel: HlChannel,
    coin: Option<&[u8]>,
    fast_book: bool,
) -> io::Result<()> {
    let mut parts: [&[u8]; 5] = [b""; 5];
    if !subscription_parts(verb, channel, coin, fast_book, &mut parts) {
        return Err(io::Error::other(
            "hl: coin presence disagrees with the channel",
        ));
    }
    queue_masked_text_frame_parts(tx, mask_counter, &parts)
}

/// Queue the three per-coin channels for one coin — the roll's
/// subscribe half.
#[inline]
fn queue_roll_subscribes(
    tx: &mut IoBuf,
    mask_counter: &mut u64,
    coin: &[u8],
    fast_book: bool,
) -> io::Result<()> {
    let mut c = 0usize;
    while c < ROLL_CHANNELS.len() {
        queue_one(
            tx,
            mask_counter,
            HlSubVerb::Subscribe,
            ROLL_CHANNELS[c],
            Some(coin),
            fast_book,
        )?;
        c += 1;
    }
    Ok(())
}

/// BIN15 O2 / E7 R0 (2026-09-19): announce the families the BOOT bound.
///
/// `HlFamilyTable::bind_live` runs in the cli before this thread exists
/// and binds each family's live instance straight into the coin table,
/// so the first `Steady` subscribes it like any coin — but no
/// `InstrumentRoll` event was ever written for it, and that event is
/// the ONLY way the member (and the exec arm's asset table) learn which
/// instance a slot means. Every consumer therefore stayed dormant until
/// the venue's next `outcomeCreated` push: at most 15 min for the
/// 15-minute family, up to a whole day for a daily one — and with three
/// restarts a day the dailies were live for the member ~2.5 h in 24
/// (zero daily-family fills across six paper days, doc 21).
///
/// Emitted ONCE per process, at the first `Steady`, before any position
/// can exist: `Bin15Strategy::bind` flattens the instance it rebinds, so
/// repeating this on a reconnect would not be safe and is not done. The
/// event is byte-identical in shape to [`perform_roll`]'s step (e) —
/// same channel, same packed identity, `settled = false` — so every
/// offline reader (`claude_worker.hip4.instance_at` takes the newest
/// created roll at or before an instant) reads it as what it is.
fn emit_boot_rolls<C: Capture>(
    drv: &mut Driver,
    event_tx: &mut Producer<ChannelEvent, EVENT_RING_SIZE>,
    event_mask: u16,
    status: &IngressStatus,
    capture: &mut C,
) {
    if drv.boot_rolls_emitted {
        return;
    }
    drv.boot_rolls_emitted = true;
    let now = now_ns();
    let mut f = 0usize;
    while f < drv.families.len() {
        let Some(row) = drv.families.get(f) else {
            break;
        };
        if row.dormant || row.live.outcome == 0 {
            f += 1;
            continue;
        }
        let spec = row.live;
        let sym_yes = row.sym[0];
        emit_roll_event(
            now, sym_yes, &spec, f, false, event_tx, event_mask, status, capture,
        );
        f += 1;
    }
}

/// Announce one roll: the `InstrumentRoll` event keyed on the family's
/// YES slot — captured first, then onto the event lane when the lane
/// carries rolls. The one shape shared by [`perform_roll`] step (e),
/// [`emit_boot_rolls`] and [`Driver::rebind_dormant`], so every offline
/// reader and the member see the same record however the binding came.
#[inline]
fn emit_roll_event<C: Capture>(
    now: u64,
    sym_yes: core_types::SymbolId,
    spec: &HlOutcomeSpec,
    family_idx: usize,
    settled: bool,
    event_tx: &mut Producer<ChannelEvent, EVENT_RING_SIZE>,
    event_mask: u16,
    status: &IngressStatus,
    capture: &mut C,
) {
    let ev = ChannelEvent::new(
        now,
        VenueId::Hyperliquid,
        ChannelId::InstrumentRoll,
        sym_yes,
        pack_roll_seq(spec.outcome, spec.twap_s, family_idx, settled),
        0,
        spec.strike_1e6,
        spec.expiry_ns as i64,
    );
    capture.event(&ev);
    if event_mask & core_types::event_lane_bit(ChannelId::InstrumentRoll) != 0
        && !event_tx.try_push_ref(&ev)
    {
        status.inc_event_ring_drops();
    }
}

/// BIN15 O2: adopt a family's new instance, or record that its
/// current one settled.
///
/// The order is load-bearing. The OLD coins are unsubscribed before
/// the table is rebound, because after the rebind their strings are
/// gone; the staleness stamps are re-baselined because the dead
/// instance stopped publishing at its expiry and its silence would
/// otherwise condemn the fresh coin and kill the session at the first
/// roll; and the `InstrumentRoll` event is emitted last, so a capture
/// consumer never sees a roll recorded for a binding that failed.
///
/// A SETTLED instance keeps its coins bound and subscribed ON THIS
/// SESSION: the book is simply empty until the next `outcomeCreated`
/// rebinds them, and unsubscribing first would open a window with no
/// subscription for no gain. It is flagged `settled`, though, because
/// a NEW subscribe to it makes the venue drop the socket — the next
/// reconnect retires it instead ([`Driver::retire_dead_families`]).
#[allow(clippy::too_many_arguments)]
fn perform_roll<C: Capture>(
    drv: &mut Driver,
    family_idx: usize,
    spec: &HlOutcomeSpec,
    settled: bool,
    event_tx: &mut Producer<ChannelEvent, EVENT_RING_SIZE>,
    event_mask: u16,
    status: &IngressStatus,
    capture: &mut C,
) -> io::Result<()> {
    let now = now_ns();
    let Some(row) = drv.families.get(family_idx) else {
        debug_assert!(false, "hl roll: family index out of range");
        return Ok(());
    };
    let coin_idx = [row.coin_idx[0] as usize, row.coin_idx[1] as usize];
    let sym_yes = row.sym[0];
    let had_live = row.live.outcome != 0;

    if !settled {
        // (a) Unsubscribe the outgoing instance while its coins are
        // still in the table — the rebind below overwrites them. The
        // frames go through `tx`, a field disjoint from `coins`, so each
        // coin is read in place.
        if had_live {
            let mut side = 0usize;
            while side < 2 {
                if let Some((coin, _sym)) = drv.coins.get(coin_idx[side]) {
                    if !coin.is_empty() {
                        let mut c = 0usize;
                        while c < ROLL_CHANNELS.len() {
                            queue_one(
                                &mut drv.tx,
                                &mut drv.mask_counter,
                                HlSubVerb::Unsubscribe,
                                ROLL_CHANNELS[c],
                                Some(coin),
                                drv.fast_row[coin_idx[side] % HL_MAX_COINS],
                            )?;
                            c += 1;
                        }
                    }
                }
                side += 1;
            }
        }
        // (b) Rebind both slots and make the family live. O8b: the
        // outgoing instance's books say nothing about the incoming one.
        drv.own[coin_idx[0] % HL_MAX_COINS] = OwnBbo::NONE;
        drv.own[coin_idx[1] % HL_MAX_COINS] = OwnBbo::NONE;
        if drv.families.bind(family_idx, spec, &mut drv.coins).is_err() {
            debug_assert!(false, "hl roll: rebind refused");
            return Ok(());
        }
        // (c) Subscribe the incoming instance — its coins now sit in the
        // table, read there in place.
        let mut side = 0usize;
        while side < 2 {
            if let Some((coin, _sym)) = drv.coins.get(coin_idx[side]) {
                queue_roll_subscribes(&mut drv.tx, &mut drv.mask_counter, coin, drv.fast_on)?;
            }
            drv.fast_row[coin_idx[side] % HL_MAX_COINS] = drv.fast_on;
            side += 1;
        }
        if let Some(row) = drv.families.get_mut(family_idx) {
            row.pending_ack = ROLL_ACK_ALL;
            row.ack_deadline_ns = now.saturating_add(drv.sub_ack_budget_ns);
            row.ack_retried = false;
        }
        // (d) The new coins inherit no cadence from the dead ones.
        drv.staleness.reset(coin_idx[0], now);
        drv.staleness.reset(coin_idx[1], now);
        drv.roll_status.inc_rolls();
        drv.roll_status
            .set_dormant(drv.families.dormant_count() as u64);
        // The new instance's expiry joins the unwatch schedule.
        drv.next_expiry_ns = 0;
    } else {
        // BIN15 O7: a settled instance stops publishing while keeping
        // its coins bound, so the staleness monitor must stop judging
        // it until the successor rebinds (which calls `reset`). See
        // `HlStaleness::unwatch`.
        drv.staleness.unwatch(coin_idx[0]);
        drv.staleness.unwatch(coin_idx[1]);
        // …and it must never be subscribed again: flag it for the next
        // reconnect's retire (see the doc above).
        if let Some(row) = drv.families.get_mut(family_idx) {
            row.settled = true;
        }
    }

    // (e) The offline record: which instance this slot means from now.
    emit_roll_event(
        now, sym_yes, spec, family_idx, settled, event_tx, event_mask, status, capture,
    );
    Ok(())
}

/// BIN15 O2: the hot-subscribe deadline for rolling families — NON
/// fatal, unlike the session's own ack budget.
///
/// A fresh coin has nothing to drop, so a timeout here is a venue
/// hiccup rather than a misconfiguration, and killing a session that
/// is happily serving every other instrument would cost more than the
/// one family it would fix. The retry is single-shot, under the whole
/// budget again (`HlFamily::ack_retried`): a second timeout stops the
/// asking until the family's next roll, which is at most one period
/// away. The family stays bound and is NOT marked dormant — dormant
/// means no live instance — and its data is the staleness monitor's to
/// judge, as every bound coin's is (HK1, 2026-10-13).
pub fn roll_health<C: Capture>(
    drv: &mut Driver,
    status: &IngressStatus,
    capture: &mut C,
    now_ns: u64,
) -> io::Result<()> {
    if drv.state != State::Steady || drv.families.is_empty() {
        return Ok(());
    }
    let mut f = 0usize;
    while f < drv.families.len() {
        let (overdue, retried, coin_idx, sym_yes) = match drv.families.get(f) {
            Some(row) => (
                row.pending_ack != 0 && row.ack_deadline_ns != 0 && now_ns > row.ack_deadline_ns,
                row.ack_retried,
                [row.coin_idx[0] as usize, row.coin_idx[1] as usize],
                row.sym[0],
            ),
            None => break,
        };
        if overdue {
            drv.roll_status.inc_ack_timeouts();
            status.inc_sub_drops();
            capture.event(&ChannelEvent::new(
                now_ns,
                VenueId::Hyperliquid,
                ChannelId::SubDrop,
                sym_yes,
                0,
                0,
                0,
                -1,
            ));
            if retried {
                // Second strike: stop asking until the next roll. The
                // instance stays bound (not dormant: dormant means no
                // live instance); staleness judges its data.
                if let Some(row) = drv.families.get_mut(f) {
                    row.pending_ack = 0;
                    row.ack_deadline_ns = 0;
                    row.ack_retried = false;
                }
            } else {
                // Re-queue both sides' three channels once
                // (`HlFamily::ack_retried` marks it).
                let mut side = 0usize;
                while side < 2 {
                    if let Some((coin, _sym)) = drv.coins.get(coin_idx[side]) {
                        if !coin.is_empty() {
                            queue_roll_subscribes(&mut drv.tx, &mut drv.mask_counter, coin, drv.fast_on)?;
                        }
                    }
                    drv.fast_row[coin_idx[side] % HL_MAX_COINS] = drv.fast_on;
                    side += 1;
                }
                // The retry gets the whole budget again; a second
                // timeout is the strike above. (The `u64::MAX` sentinel
                // this replaced could never be overdue, so a family whose
                // retry also went unanswered waited forever.)
                if let Some(row) = drv.families.get_mut(f) {
                    row.ack_deadline_ns = now_ns.saturating_add(drv.sub_ack_budget_ns);
                    row.ack_retried = true;
                }
            }
        }
        f += 1;
    }
    Ok(())
}

/// Queue one subscribe frame per configured subscription and set the
/// expected-ack mask. Per-coin: `bbo` + `l2Book` + `trades`
/// (+ `activeAssetCtx` for perp coins); global: `allMids` +
/// `outcomeMetaUpdates`.
fn queue_subscribe_all(drv: &mut Driver) -> io::Result<()> {
    debug_assert!(
        !drv.subscribed,
        "subscribe frames must be queued exactly once"
    );
    if drv.coins.is_empty() {
        return Err(io::Error::other("hl: no coins configured"));
    }
    let fast = drv.fast_on;
    drv.fast_row = [fast; HL_MAX_COINS];
    let mut i = 0;
    while i < drv.coins.len() {
        // Row `i` exists — bounded by the loop condition.
        let (coin, _sym) = match drv.coins.get(i) {
            Some(row) => row,
            None => break,
        };
        // BIN15 O2: a RESERVED row (a dormant family's slot) names no
        // instrument — nothing to subscribe, and nothing waited on in
        // `expected_mask` either.
        if coin.is_empty() {
            i += 1;
            continue;
        }
        // The coin is read in place: the frames go through `tx` and
        // `mask_counter`, fields disjoint from `coins`.
        let (tx, mc) = (&mut drv.tx, &mut drv.mask_counter);
        let sub = HlSubVerb::Subscribe;
        queue_one(tx, mc, sub, HlChannel::Bbo, Some(coin), fast)?;
        queue_one(tx, mc, sub, HlChannel::L2Book, Some(coin), fast)?;
        queue_one(tx, mc, sub, HlChannel::Trades, Some(coin), fast)?;
        if coin_wants_asset_ctx(coin) {
            queue_one(tx, mc, sub, HlChannel::ActiveAssetCtx, Some(coin), fast)?;
        }
        i += 1;
    }
    let (tx, mc) = (&mut drv.tx, &mut drv.mask_counter);
    queue_one(tx, mc, HlSubVerb::Subscribe, HlChannel::AllMids, None, fast)?;
    queue_one(
        tx,
        mc,
        HlSubVerb::Subscribe,
        HlChannel::OutcomeMetaUpdates,
        None,
        fast,
    )?;
    let (expected, expected_global) = expected_mask(&drv.coins);
    drv.expected = expected;
    drv.expected_global = expected_global;
    drv.found = 0;
    drv.found_global = 0;
    drv.subscribed = true;
    Ok(())
}

// ---------------------------------------------------------------
// Session health — ack deadline + staleness (called from `run`)
// ---------------------------------------------------------------

/// Post-drain health check for a `Steady` session.
///
/// * Ack verification: once every expected subscription is acked
///   (`found & expected == expected` and the same for the global bits
///   — masked, as a roll can ack rows the sweep never expected), marks
///   the session verified and arms the staleness monitor, expired
///   instances left out. A session still
///   unverified past the ack budget returns
///   `Some(`[`RunResult::Error`]`)` (fail-fast; no debug assert —
///   module doc).
/// * Staleness: a stale coin increments `gaps_total` and returns
///   `Some(`[`RunResult::Stale`]`)`.
///
/// Returns `None` while the session is healthy.
pub fn session_health(drv: &mut Driver, status: &IngressStatus, now_ns: u64) -> Option<RunResult> {
    if drv.state != State::Steady || !drv.subscribed {
        return None;
    }
    if !drv.verified {
        // Masked, not `==`: a roll that adopts a family retired before
        // this sweep acks rows the sweep never expected.
        if drv.found & drv.expected == drv.expected
            && drv.found_global & drv.expected_global == drv.expected_global
        {
            drv.verified = true;
            drv.staleness.arm(now_ns, &drv.coins);
            // `arm` watches every named row — an instance that expired
            // before this session verified must drop out again.
            unwatch_expired(drv, now_ns);
            schedule_roll_retry(drv, now_ns);
        } else if now_ns.saturating_sub(drv.steady_since_ns) > drv.sub_ack_budget_ns {
            // T1(a): name it — `venue_code` = the count of missing acks.
            let missing = (drv.expected & !drv.found).count_ones()
                + (drv.expected_global & !drv.found_global).count_ones();
            status.note_venue_err_code(missing);
            status.note_session_err(core_metrics::ERR_SITE_SUBSCRIBE_MISSING, 0);
            return Some(RunResult::Error);
        }
        return None;
    }
    if now_ns >= drv.next_expiry_ns {
        unwatch_expired(drv, now_ns);
    }
    if drv.staleness.first_stale(now_ns).is_some() {
        // §6.2: staleness counts into gaps_total (no dedicated
        // counter — crate doc), and the session reconnects.
        status.inc_gaps();
        // FASTBOOK: the book went quiet while the socket was alive — the
        // fast feed's own fault; the next connection asks for the normal one.
        if drv.fast_on
            && now_ns.saturating_sub(drv.last_activity_ns) < crate::HL_FAST_BOOK_ALIVE_NS
        {
            drv.fast_failed = true;
        }
        return Some(RunResult::Stale);
    }
    // ROLLWATCH: one compare per iteration; the scan runs only once an
    // expired, un-rolled instance has passed its delay. After the
    // staleness check, so a session both would end is still a counted
    // staleness trip, exactly as before ROLLPAIR (the reconnect retires the
    // stuck family either way).
    if now_ns >= drv.roll_overdue_ns {
        return roll_overdue(drv, now_ns);
    }
    // ROLLRETRY: one compare per iteration.
    if now_ns >= drv.roll_retry_at_ns {
        return roll_retry(drv, now_ns);
    }
    None
}

/// ROLLRETRY: plan this session's look for a missing successor, at the
/// edge that verified it.
fn schedule_roll_retry(drv: &mut Driver, now_ns: u64) {
    if drv.families.awaiting_count() == 0 {
        drv.roll_retries = 0;
        drv.roll_retry_at_ns = u64::MAX;
    } else if drv.roll_retries < HL_ROLL_RETRIES_MAX {
        drv.roll_retry_at_ns = now_ns.saturating_add(HL_ROLL_RETRY_NS);
    } else {
        drv.roll_retry_at_ns = u64::MAX;
    }
}

/// ROLLRETRY: the planned instant passed. End the session if a family is
/// still waiting and no bound family is about to expire; a family that
/// rolled in the meantime clears the plan.
///
/// Cold: reached only once `Driver::roll_retry_at_ns` has passed.
#[cold]
#[inline(never)]
fn roll_retry(drv: &mut Driver, now_ns: u64) -> Option<RunResult> {
    if drv.families.awaiting_count() == 0 {
        schedule_roll_retry(drv, now_ns);
        return None;
    }
    // `next_expiry_ns` is ahead of `now_ns` here: the sweep above ran.
    if drv.next_expiry_ns != u64::MAX
        && drv.next_expiry_ns.saturating_sub(now_ns) <= HL_ROLL_RETRY_QUIET_NS
    {
        drv.roll_retry_at_ns = drv.next_expiry_ns.saturating_add(HL_ROLL_OVERDUE_NS);
        return None;
    }
    drv.roll_retries += 1;
    drv.roll_status.inc_roll_retries();
    Some(RunResult::RollRetry)
}

/// Stop judging the rows of every family instance whose expiry has
/// passed, and schedule the next sweep at the earliest expiry still
/// ahead (`Driver::next_expiry_ns`).
///
/// An expired instance stops publishing at its expiry second, but its
/// `outcomeSettled` arrives only after the settlement TWAP. Judged in
/// between, its silence tripped the WHOLE session at expiry + 10 s
/// whenever the venue created the successor late — and that
/// reconnect then re-subscribed the dead coin (2026-09-26, 01:45:11Z).
/// [`perform_roll`] re-watches the successor's rows when it binds.
/// Integer compares over at most [`crate::family::HL_MAX_FAMILIES`]
/// rows, run once per expiry.
fn unwatch_expired(drv: &mut Driver, now_ns: u64) {
    let wall_now = drv.wall.wall_of(now_ns);
    let mut next = u64::MAX;
    let mut overdue = u64::MAX;
    let mut f = 0usize;
    while f < drv.families.len() {
        if let Some(row) = drv.families.get(f) {
            if row.live.outcome != 0 {
                if row.live.expiry_ns <= wall_now {
                    drv.staleness.unwatch(row.coin_idx[0] as usize);
                    drv.staleness.unwatch(row.coin_idx[1] as usize);
                    // ROLLWATCH: expired and not yet replaced — its
                    // watchdog deadline.
                    let due = overdue_at(drv, row.live.expiry_ns);
                    if due < overdue {
                        overdue = due;
                    }
                } else {
                    let at = drv.wall.mono_of(row.live.expiry_ns);
                    if at < next {
                        next = at;
                    }
                }
            }
        }
        f += 1;
    }
    drv.next_expiry_ns = next;
    drv.roll_overdue_ns = overdue;
}

/// ROLLWATCH: the MONOTONIC instant an instance expiring at WALL
/// `expiry_ns` becomes overdue. One definition for the schedule and the
/// check, so the two cannot disagree.
#[inline]
fn overdue_at(drv: &Driver, expiry_ns: u64) -> u64 {
    drv.wall
        .mono_of(expiry_ns)
        .saturating_add(HL_ROLL_OVERDUE_NS)
}

/// **ROLLWATCH — the roll watchdog.** The first bound family whose
/// instance expired more than [`HL_ROLL_OVERDUE_NS`] ago with no roll
/// replacing it ends the session: counted (`roll_overdue`), named
/// ([`Driver::last_roll_overdue`]) and returned as
/// [`RunResult::RollOverdue`]. The caller's reconnect then takes the
/// existing path — `retire_dead_families` (the instance is past its
/// expiry, so it is dead) and `/info` re-discovery of the successor.
///
/// Fires once per stuck instance, never in a loop: the retire leaves the
/// family with no instance (`live.outcome == 0`), which this never
/// judges — nor a dormant family, nor one that never had an instance
/// (SOL 15m while the venue lists none). A roll that came in time moved
/// the family to an instance whose expiry is ahead, and the sweep that
/// every roll forces has already taken it off the schedule.
///
/// Cold: reached only once `Driver::roll_overdue_ns` has passed.
#[cold]
#[inline(never)]
fn roll_overdue(drv: &mut Driver, now_ns: u64) -> Option<RunResult> {
    let mut f = 0usize;
    while f < drv.families.len() {
        if let Some(row) = drv.families.get(f) {
            if row.live.outcome != 0 && now_ns >= overdue_at(drv, row.live.expiry_ns) {
                drv.last_overdue = Some((f as u8, row.live.outcome));
                drv.roll_status.inc_roll_overdue();
                // ROLLRETRY: a new stuck roll gets its own retries.
                drv.roll_retries = 0;
                return Some(RunResult::RollOverdue);
            }
        }
        f += 1;
    }
    // Nothing overdue after all (the schedule is re-derived on every
    // roll, so this is only reachable through a stale deadline): re-derive.
    unwatch_expired(drv, now_ns);
    None
}

// ---------------------------------------------------------------
// Frame drain + dispatch
// ---------------------------------------------------------------

/// Per-push `trades` scan result (phase-1 output; `Copy`).
#[derive(Copy, Clone)]
struct TradeScan {
    rows_parsed: u32,
    rows_rejected: u32,
}

/// Phase-1 dispatch outcome — everything pre-parsed while the rx
/// borrow is live, applied after it ends (template pattern).
#[derive(Copy, Clone)]
enum Dispatch {
    /// Unparseable / unclassifiable — one rejection.
    Nothing,
    /// Keepalive pong — activity only.
    Quiet,
    /// Subscribe ack for one subscription.
    SubAck {
        id: SubId,
        kind: HlSubKind,
        bit: AckBit,
        /// FASTBOOK: an `l2Book` ack without the fast flag we asked for.
        slow: bool,
    },
    /// Venue `error` frame — fatal (fail-fast).
    VenueError,
    /// The venue echoed one of a roll's `unsubscribe`s — well-formed,
    /// awaited by no mask, counted on its own
    /// (`HlRollStatus::unsub_acks`), never as a rejection.
    UnsubAck,
    /// `bbo` push became the phase-1 tick.
    Bbo,
    /// BIN15 O8: a HIP-4 outcome leg's one-sided `bbo` (its ask
    /// `null`) on a leg with no known pair — well-formed, dropped by
    /// policy, counted on its own (`HlRollStatus::outcome_bbo_one_sided`),
    /// never as a rejection.
    OutcomeBboOneSided,
    /// BIN15 O8b: an outcome leg of a bound family — its own row updated
    /// and the touch composed for it (`tick`) and, once the other leg's
    /// book is known, for the other leg (`tick2`, `paired`).
    /// `one_sided`: the push had a `null` ask (counted as O8 counts it).
    OutcomeBbo { one_sided: bool, paired: bool },
    /// `l2Book` snapshot header (staleness food), plus — BIN15 O8 —
    /// the touch it yields for a HIP-4 outcome leg, whose `bbo` the
    /// venue publishes one-sided: `touch` says the phase-1 tick holds
    /// it. `false` for every other coin, which keeps `bbo` the sole
    /// tick source for perps.
    L2Book {
        coin_idx: u8,
        venue_ts_ns: u64,
        touch: bool,
    },
    /// `trades` push scanned.
    Trades { scan: TradeScan },
    /// HK37: the venue's empty `trades` snapshot on subscribe to a
    /// coin that has not printed (a fresh HIP-4 outcome leg) — no
    /// coin, no rows; well-formed, counted on its own
    /// (`HlRollStatus::trades_empty`), never as a rejection.
    TradesEmpty,
    /// `activeAssetCtx` / `allMids` / `outcomeMetaUpdates` push
    /// validated (slow-lane capture).
    Slow,
    /// BIN15 O2: a rolling family's instance changed — rebind its two
    /// coins, re-subscribe, and record the roll. Decided under the rx
    /// borrow (phase 1), performed after it ends (phase 2), like every
    /// other dispatch here. The new spec is parked in
    /// `Driver::roll_spec` (64 B — here it would widen the dispatch).
    Roll { family: u8, settled: bool },
    /// An `outcomeCreated` push that belongs to no configured family.
    /// The steady state, not an error: the venue publishes every
    /// deployer's markets on one channel.
    RollUnmatched,
    /// ROLLPAIR: an `outcomeMetaUpdates` push — its `data` elements are
    /// walked in phase 2, one lifecycle event each
    /// ([`handle_outcome_meta`]).
    OutcomeMeta,
}

// The dispatch value crosses phase 1 → phase 2 by value: pinned
// within the 64 B by-value bound (frames ride in phase-1 scratch).
const _: () = assert!(core::mem::size_of::<Dispatch>() <= 64);

fn drain_ws_frames<C: Capture>(
    drv: &mut Driver,
    producer: &mut Producer<Tick, TICK_RING_CAP>,
    event_tx: &mut Producer<ChannelEvent, EVENT_RING_SIZE>,
    event_mask: u16,
    status: &IngressStatus,
    capture: &mut C,
) -> io::Result<()> {
    loop {
        let read_result = ws_read_frame(drv.rx.filled());
        match read_result {
            // Oversize guard: a frame that cannot fit the rx buffer never
            // completes — fail the session instead of livelocking (module
            // doc; the shared guard since HK2).
            WsReadResult::Incomplete => return core_net::incomplete_frame(&mut drv.rx),
            WsReadResult::Malformed => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "malformed ws frame",
                ));
            }
            WsReadResult::Frame { header, payload } => {
                let total = header.header_len as usize + header.payload_len as usize;
                debug_assert!(total <= drv.rx.filled().len());

                if header.masked {
                    let mask = header.mask;
                    let start = payload.start;
                    let end = payload.end;
                    ws_unmask_in_place(&mut drv.rx.filled_mut()[start..end], mask);
                }

                match header.opcode {
                    WsOpcode::Text | WsOpcode::Binary => {
                        handle_data_frame(
                            drv,
                            payload.start..payload.end,
                            producer,
                            event_tx,
                            event_mask,
                            status,
                            capture,
                        )?;
                    }
                    WsOpcode::Ping => {
                        let mask = ws_mask_from_counter(drv.mask_counter);
                        drv.mask_counter = drv.mask_counter.wrapping_add(1);
                        // The echo goes straight from rx into tx (disjoint
                        // field borrows) — no scratch; `ws_read_frame`
                        // already refused a control payload over 125 B.
                        if let Ok(n) = ws_write_pong(
                            drv.tx.free_mut(),
                            &drv.rx.filled()[payload.start..payload.end],
                            mask,
                        ) {
                            drv.tx.advance(n);
                        }
                    }
                    WsOpcode::Pong => {}
                    WsOpcode::Close => {
                        drv.state = State::Closed;
                        // T1(a): the peer's own Close — RFC 6455 §5.5.1:
                        // an optional 2-byte status code leads the
                        // (already unmasked) payload.
                        let p = &drv.rx.filled()[payload.start..payload.end];
                        let code = if p.len() >= 2 {
                            u16::from_be_bytes([p[0], p[1]])
                        } else {
                            WS_CLOSE_NO_STATUS
                        };
                        status.note_venue_err_code(u32::from(code));
                        status.note_session_err(core_metrics::ERR_SITE_PEER_CLOSE, 0);
                    }
                    WsOpcode::Continuation => {
                        // Hyperliquid does not fragment public pushes;
                        // drop rather than allocate a reassembly buffer.
                    }
                }

                // D5: every completed frame is inbound activity.
                let now = now_ns();
                drv.last_activity_ns = now;
                status.touch_activity(now);
                status.add_bytes(total as u64);
                drv.rx.consume(total);

                if drv.state == State::Closed {
                    return Ok(());
                }
            }
        }
    }
}

/// **ROLLPAIR — every element of an `outcomeMetaUpdates` push, in the
/// order the venue sent them.** The venue batches lifecycle elements in
/// one push (`[created ETH, created BTC]` at 2026-11-16 07:30:03Z;
/// settled pairs at 07:45 and 08:00). Before ROLLPAIR only the FIRST element
/// was read, and the frame was classified by whichever kind appeared
/// anywhere in it: a family whose `outcomeCreated` came second never
/// rolled on the session, and only the ~12 s staleness reconnects'
/// re-discovery rescued it (at about T+65 s).
///
/// Each element is decided ([`outcome_meta_dispatch`], the former per
/// push body, unchanged, on the element's slice) and then applied
/// ([`apply_outcome_meta`]) before the next element is decided, exactly
/// as if the venue had sent the elements as separate pushes: a roll the
/// first element performs is visible to the second's match. The payload
/// is re-borrowed per element by offsets — the rx buffer is not consumed
/// until the caller has returned, and `perform_roll` writes only `tx`,
/// the coin and family tables and the counters, never `rx`.
///
/// A push with no `data` ARRAY (the legacy object fixture shape) is one
/// element, the whole payload, as before. An empty array is rejected as
/// before (one parse error). A malformed element counts one parse error
/// and stops the walk; every element before it has been applied. The
/// parse-reject tap gets the WHOLE push once, at its first failure, so a
/// one-element push taps exactly what it tapped before.
///
/// Cold channel (a few pushes per 15 minutes); zero-alloc, zero-copy.
#[allow(clippy::too_many_arguments)]
fn handle_outcome_meta<C: Capture>(
    drv: &mut Driver,
    frame: core::ops::Range<usize>,
    event_tx: &mut Producer<ChannelEvent, EVENT_RING_SIZE>,
    event_mask: u16,
    status: &IngressStatus,
    capture: &mut C,
) -> io::Result<()> {
    let (f0, f1) = (frame.start, frame.end);
    let Some(mut elems) = crate::HlOutcomeMetaElems::new(&drv.rx.filled()[f0..f1]) else {
        let d = outcome_meta_dispatch(drv, f0, f1, capture);
        let mut tapped = false;
        return apply_outcome_meta(
            drv,
            d,
            f0,
            f1,
            &mut tapped,
            event_tx,
            event_mask,
            status,
            capture,
        );
    };
    let mut tapped = false;
    let mut n = 0u32;
    loop {
        match elems.next(&drv.rx.filled()[f0..f1]) {
            crate::HlMetaElem::Elem { start, end } => {
                n += 1;
                let d = outcome_meta_dispatch(drv, f0 + start, f0 + end, capture);
                apply_outcome_meta(
                    drv,
                    d,
                    f0,
                    f1,
                    &mut tapped,
                    event_tx,
                    event_mask,
                    status,
                    capture,
                )?;
            }
            crate::HlMetaElem::End => {
                if n == 0 {
                    // `"data":[]` — no lifecycle event at all, rejected as
                    // before ROLLPAIR.
                    apply_outcome_meta(
                        drv,
                        Dispatch::Nothing,
                        f0,
                        f1,
                        &mut tapped,
                        event_tx,
                        event_mask,
                        status,
                        capture,
                    )?;
                }
                return Ok(());
            }
            crate::HlMetaElem::Malformed { .. } => {
                return apply_outcome_meta(
                    drv,
                    Dispatch::Nothing,
                    f0,
                    f1,
                    &mut tapped,
                    event_tx,
                    event_mask,
                    status,
                    capture,
                );
            }
        }
    }
}

/// Phase 2 of ONE `outcomeMetaUpdates` element — the former arms of
/// [`handle_data_frame`] for `Nothing` / `Slow` / `RollUnmatched` /
/// `Roll`, unchanged in what they count. `tapped`: the push was already
/// handed to the parse-reject tap (once per push).
#[allow(clippy::too_many_arguments)]
fn apply_outcome_meta<C: Capture>(
    drv: &mut Driver,
    d: Dispatch,
    f0: usize,
    f1: usize,
    tapped: &mut bool,
    event_tx: &mut Producer<ChannelEvent, EVENT_RING_SIZE>,
    event_mask: u16,
    status: &IngressStatus,
    capture: &mut C,
) -> io::Result<()> {
    match d {
        Dispatch::Roll { family, settled } => {
            status.add_msgs(1);
            // Out of the driver (64 B, at the by-value bound):
            // `perform_roll` takes the whole driver mutably.
            let spec = drv.roll_spec;
            perform_roll(
                drv,
                family as usize,
                &spec,
                settled,
                event_tx,
                event_mask,
                status,
                capture,
            )?;
        }
        Dispatch::RollUnmatched => {
            status.add_msgs(1);
            drv.roll_status.inc_ignored();
        }
        Dispatch::Slow => {
            status.add_msgs(1);
            status.add_ticks(1);
        }
        _ => {
            status.inc_parse_errors();
            if !*tapped {
                *tapped = true;
                capture.parse_reject(now_ns(), &drv.rx.filled()[f0..f1]);
            }
        }
    }
    Ok(())
}

/// Phase 1 of ONE `outcomeMetaUpdates` element, `rx[start..end]` (the
/// whole push for the legacy shape): the capture event and the roll
/// decision. This is the former body of the `OutcomeMetaUpdates` arm
/// of [`handle_data_frame`], unchanged, applied to the element's slice —
/// so a one-element push decides exactly what it decided before. The
/// spec it parses is parked in `Driver::roll_spec` (disjoint from `rx`)
/// for [`apply_outcome_meta`]. Returns `Slow`, `Nothing`,
/// `RollUnmatched` or `Roll`.
fn outcome_meta_dispatch<C: Capture>(
    drv: &mut Driver,
    start: usize,
    end: usize,
    capture: &mut C,
) -> Dispatch {
    let payload = &drv.rx.filled()[start..end];
    let mut f = crate::HlOutcomeMetaFrame::ZERO;
    if parse_outcome_meta(payload, &mut f) {
        // §6.5 capture: v0 = lifecycle kind byte
        // (HlOutcomeMetaFrame::kind — OUTCOME_* /
        // QUESTION_* consts); venue_time_ms from the
        // optional `time` (0 when absent). sym
        // resolves only when the update carries a
        // `#<enc>` coin present in the table.
        let sym = if f.enc != OUTCOME_ENC_NONE {
            extract_coin(payload)
                .and_then(|coin| drv.coins.lookup(coin))
                .unwrap_or(core_types::SYMBOL_ID_NONE)
        } else {
            core_types::SYMBOL_ID_NONE
        };
        capture.event(&ChannelEvent::new(
            now_ns(),
            VenueId::Hyperliquid,
            ChannelId::OutcomeMeta,
            sym,
            0,
            f.ts_ns / 1_000_000,
            f.kind as i64,
            0,
        ));
        // BIN15 O2: the lifecycle push is also the
        // ROLL signal. Decide here, under the rx
        // borrow — `outcome_meta_description` returns
        // a slice INTO this payload, so the grammar
        // must be parsed before the borrow ends. The
        // resulting `HlOutcomeSpec` is `Copy` and
        // carries no borrow into phase 2.
        if drv.families.is_empty() {
            Dispatch::Slow
        } else {
            match f.kind {
                OUTCOME_CREATED => {
                    match outcome_meta_description(payload) {
                        Some((id, desc)) => {
                            // Parsed straight into the
                            // roll slot phase 2 reads.
                            drv.roll_spec = parse_outcome_spec(id, desc);
                            // A-S7-47: its deployer's venue,
                            // borrowed like the description.
                            drv.roll_spec.set_venue(crate::outcome_venue_field(payload));
                            // WALL, not monotonic: the
                            // expiry in the
                            // description is an epoch
                            // instant.
                            let now = drv.wall.wall_of(now_ns());
                            match drv.families.match_spec(&drv.roll_spec, now) {
                                Some(fam) => {
                                    let (live, live_expiry) = drv
                                        .families
                                        .get(fam)
                                        .map_or((0, 0), |r| (r.live.outcome, r.live.expiry_ns));
                                    if live != 0
                                        && live != drv.roll_spec.outcome
                                        && live_expiry == drv.roll_spec.expiry_ns
                                    {
                                        // A-S7-47 (risk review
                                        // r1): a sibling expiring
                                        // with the live instance is
                                        // no successor — the tie
                                        // rule of boot and
                                        // rediscovery, counted
                                        // unmatched.
                                        Dispatch::RollUnmatched
                                    } else if live == drv.roll_spec.outcome {
                                        // Already held: a repeat
                                        // changes nothing. The
                                        // venue pushes a roll
                                        // once and replays none
                                        // on subscribe (probed
                                        // 2026-09-26), but an
                                        // instance adopted from
                                        // an `/info` snapshot
                                        // (boot, or a reconnect's
                                        // re-discovery) can see
                                        // its own push after.
                                        Dispatch::Slow
                                    } else {
                                        Dispatch::Roll {
                                            family: fam as u8,
                                            settled: false,
                                        }
                                    }
                                }
                                None => Dispatch::RollUnmatched,
                            }
                        }
                        None => Dispatch::RollUnmatched,
                    }
                }
                OUTCOME_SETTLED if f.enc != OUTCOME_ENC_NONE => {
                    // `enc` is `10 * id`, so the id is
                    // recoverable without re-parsing.
                    let id = f.enc / 10;
                    match drv.families.index_of_outcome(id) {
                        Some(fam) => {
                            drv.roll_spec = drv
                                .families
                                .get(fam)
                                .map_or(HlOutcomeSpec::empty(id), |r| r.live);
                            Dispatch::Roll {
                                family: fam as u8,
                                settled: true,
                            }
                        }
                        None => Dispatch::Slow,
                    }
                }
                _ => Dispatch::Slow,
            }
        }
    } else {
        Dispatch::Nothing
    }
}

/// PVM B'1 (impl-Bp §3.3): the pine slot's Trade route on this
/// ingress's event lane, built per `trades` push from the loop's
/// event producer, spawn mask and the driver's route. One law at all
/// five ingress sites: mask test first (bit clear = one AND and a
/// not-taken branch per print), then the route, then the reserve — a
/// print never takes the ring past `EVENT_RING_SIZE −
/// EVENT_TRADE_RESERVE`, so a Trade burst cannot cost a Funding /
/// AssetCtx / Mark / InstrumentRoll push. A refused print is counted on
/// `trade_shed_total`, never retried.
struct TradeLane<'a> {
    tx: &'a mut Producer<ChannelEvent, EVENT_RING_SIZE>,
    mask: u16,
    route: &'static [SymbolId],
    status: &'a IngressStatus,
}

impl TradeLane<'_> {
    #[inline(always)]
    fn offer(&mut self, ev: &ChannelEvent) {
        if self.mask & EVENT_LANE_TRADE == 0 || !trade_routed(self.route, ev.sym) {
            return;
        }
        // The ring-slot publish is the designed copy (CLAUDE.md).
        if self.tx.len() >= EVENT_RING_SIZE - EVENT_TRADE_RESERVE || !self.tx.try_push_ref(ev) {
            self.status.inc_trade_shed();
        }
    }
}

/// Walk the `trades` rows of one push. Rows are sliced at successive
/// `"coin":"` markers; each slice parses independently (`side`/`px`/
/// `sz`/`time`/`tid` all follow `coin` within a row). Each parsed row
/// is captured as a `ChannelId::Trade` event (§6.5): `venue_seq` =
/// trade `tid`, `venue_time_ms` from the venue `time`, `v0` = px ×1e6,
/// `v1` = sz ×1e6 (HL sz is base-coin units) negated for side `'A'`
/// (ask/sell prints).
///
/// XMM XH1: with a trade lane attached, the same row is also pushed to
/// the engine as a [`TradePrint`] (the capture row's lossless twin —
/// `TradePrint::read_trade_event` rebuilds it offline). The capture
/// comes first, as for ticks: a print the ring refuses is still on the
/// tape, and counted in `trade_ring_drops`.
fn scan_trades<C: Capture>(
    payload: &[u8],
    sym: u32,
    capture: &mut C,
    mut trade_tx: Option<&mut Producer<TradePrint, TRADE_RING_SIZE>>,
    status: &IngressStatus,
    lane: &mut TradeLane<'_>,
) -> TradeScan {
    const MARKER: &[u8] = b"\"coin\":\"";
    let mut scan = TradeScan {
        rows_parsed: 0,
        rows_rejected: 0,
    };
    let mut at = 0usize;
    while let Some(off) = memchr::memmem::find(&payload[at..], MARKER) {
        let row_start = at + off;
        let next = memchr::memmem::find(&payload[row_start + MARKER.len()..], MARKER)
            .map(|o| row_start + MARKER.len() + o);
        let row_end = next.unwrap_or(payload.len());
        let mut t = crate::HlTradeFrame::ZERO;
        if parse_trade(&payload[row_start..row_end], sym, &mut t) {
            scan.rows_parsed += 1;
            let signed_qty = if t.side == 1 { -t.qty_1e6 } else { t.qty_1e6 };
            let now = now_ns();
            let ev = ChannelEvent::new(
                now,
                VenueId::Hyperliquid,
                ChannelId::Trade,
                sym,
                t.tid,
                t.ts_ns / 1_000_000,
                t.px_1e6,
                signed_qty,
            );
            capture.event(&ev); // capture first, unchanged
            lane.offer(&ev); // PVM B'1: then the pine route
            if let Some(tx) = trade_tx.as_deref_mut() {
                let aggressor = if t.side == 1 {
                    TRADE_AGGRESSOR_SELL
                } else {
                    TRADE_AGGRESSOR_BUY
                };
                let print = TradePrint::new(
                    now,
                    VenueId::Hyperliquid,
                    sym,
                    t.tid,
                    t.ts_ns / 1_000_000,
                    t.px_1e6,
                    t.qty_1e6,
                    aggressor,
                );
                if !tx.try_push_ref(&print) {
                    status.inc_trade_ring_drops();
                }
            }
        } else {
            scan.rows_rejected += 1;
            // Tap the exact rejected row slice — the §6.5 raw-tap
            // differential audit consumes these.
            capture.parse_reject(now_ns(), &payload[row_start..row_end]);
        }
        at = row_end;
    }
    scan
}

/// Ack-mask bit for one parsed `subscriptionResponse`, or `None`
/// when the echoed coin is not in the table (venue noise /
/// misconfiguration — counted as a rejection).
#[inline]
fn ack_bit(coins: &HlCoinTable, channel: HlChannel, coin: Option<&[u8]>) -> Option<AckBit> {
    match channel {
        HlChannel::AllMids => Some(AckBit::Global(ALL_MIDS_BIT)),
        HlChannel::OutcomeMetaUpdates => Some(AckBit::Global(OUTCOME_META_BIT)),
        _ => {
            let idx = coins.index_of_coin(coin?)?;
            Some(AckBit::Coin {
                bit: bit_of(idx, channel),
                coin_idx: idx as u8,
                channel,
            })
        }
    }
}

/// Which ack mask an echoed subscription belongs to. BIN15 O2 split
/// the two venue-global channels out of [`MaskBits`]; a per-coin ack
/// also carries what the roll needs to clear a family's pending bit.
#[derive(Copy, Clone)]
enum AckBit {
    /// A per-coin channel.
    Coin {
        bit: MaskBits,
        coin_idx: u8,
        channel: HlChannel,
    },
    /// `allMids` or `outcomeMetaUpdates`.
    Global(GlobalBits),
}

fn handle_data_frame<C: Capture>(
    drv: &mut Driver,
    payload_range: core::ops::Range<usize>,
    producer: &mut Producer<Tick, TICK_RING_CAP>,
    event_tx: &mut Producer<ChannelEvent, EVENT_RING_SIZE>,
    event_mask: u16,
    status: &IngressStatus,
    capture: &mut C,
) -> io::Result<()> {
    // Retained for the phase-2 reject re-borrow (Range is not Copy).
    let reject_range = payload_range.clone();
    // Phase 1's tick, built in place: riding inside the dispatch value
    // it would widen every dispatch past the 64 B bound and cross phase
    // 1 → phase 2 by value. `Dispatch::Bbo` and `Dispatch::L2Book {
    // touch: true }` say it was written.
    let mut tick = Tick::ZERO;
    // BIN15 O8b: an outcome leg's push re-composes BOTH legs' touches (the
    // other leg's ask is this leg's bid mirrored); the other's lands here.
    let mut tick2 = Tick::ZERO;
    // Phase 1: immutable borrow of rx (+ coins) — classify, resolve
    // the coin, pre-parse into a Copy dispatch value. Capture hooks
    // that need parsed values fire here (events); the raw tap sees
    // every data payload pre-classify.
    let dispatch: Dispatch = {
        let payload = &drv.rx.filled()[payload_range];
        capture.raw_frame(now_ns(), payload);
        match classify(payload) {
            HlMsgKind::Pong => Dispatch::Quiet,
            HlMsgKind::Error => Dispatch::VenueError,
            HlMsgKind::SubResponse => match parse_sub_response(payload) {
                Some((channel, coin)) => match ack_bit(&drv.coins, channel, coin) {
                    Some(bit) => Dispatch::SubAck {
                        id: sub_id_of(channel, coin.unwrap_or(b"")),
                        kind: HlSubKind::from_channel(channel),
                        bit,
                        // FASTBOOK: asked for, and not what the venue applied.
                        slow: matches!(channel, HlChannel::L2Book)
                            && matches!(bit, AckBit::Coin { coin_idx, .. }
                                if drv.fast_row[usize::from(coin_idx) % HL_MAX_COINS])
                            && !crate::sub_response_is_fast(payload),
                    },
                    None => Dispatch::Nothing,
                },
                None if is_unsub_response(payload) => Dispatch::UnsubAck,
                None => Dispatch::Nothing,
            },
            HlMsgKind::Data(channel) => match channel {
                // Global channels resolve no coin.
                HlChannel::AllMids => match parse_all_mids(payload) {
                    Some(n) => {
                        // §6.5 capture: venue-global sweep — sym is
                        // SYMBOL_ID_NONE; v0 = mid entry count (the
                        // parser lifts only the count; values stay
                        // in the rx buffer).
                        capture.event(&ChannelEvent::new(
                            now_ns(),
                            VenueId::Hyperliquid,
                            ChannelId::AllMids,
                            core_types::SYMBOL_ID_NONE,
                            0,
                            0,
                            n as i64,
                            0,
                        ));
                        Dispatch::Slow
                    }
                    None => Dispatch::Nothing,
                },
                // ROLLPAIR: one push may carry several lifecycle
                // elements — walked in phase 2, element by element
                // ([`handle_outcome_meta`]); nothing is parsed here.
                HlChannel::OutcomeMetaUpdates => Dispatch::OutcomeMeta,
                _ => {
                    match extract_coin(payload).and_then(|coin| {
                        drv.coins
                            .lookup(coin)
                            .map(|sym| (sym, drv.coins.index_of(sym)))
                    }) {
                        Some((sym, Some(coin_idx))) => match channel {
                            HlChannel::Bbo => {
                                let mut bbo = crate::HlBboFrame::ZERO;
                                // O8b: a bound family's leg reads a both-`null` push
                                // too — its own book EMPTIED, which is news.
                                let fam_leg = drv
                                    .coins
                                    .get(coin_idx)
                                    .is_some_and(|(c, _)| is_outcome_coin(c))
                                    && drv.families.index_of_coin_row(coin_idx).is_some();
                                let parsed = if fam_leg {
                                    crate::parse_bbo_any(payload, sym, &mut bbo)
                                } else {
                                    parse_bbo(payload, sym, &mut bbo)
                                };
                                match parsed.then_some(&bbo) {
                                    // BIN15 O8b (2026-10-23, the probe of #16315x/#16316x/
                                    // #16317x): a HIP-4 leg's `bbo` carries ITS OWN resting
                                    // orders only. A `null` ask is an EMPTY own side, and the
                                    // leg's real ask is the other leg's best bid mirrored
                                    // (`1 − b`, the size of that bid): the venue mints the pair
                                    // against it, which is how all three live fills of
                                    // 10-22/23 filled. Dropping the push (O8) left the last
                                    // ask standing in every book after its side emptied —
                                    // 23 IoCs at a ghost on 10-22 19:14Z. For a leg of a
                                    // bound family the row is kept and both legs' touches
                                    // are composed from the two rows; until the other leg's
                                    // first push a one-sided push is still O8's drop (its ask
                                    // is unknown, not empty), and `l2Book` carries the touch.
                                    Some(f) if fam_leg => {
                                        let one_sided = f.ask_px_1e6 == 0;
                                        drv.own[coin_idx] = OwnBbo::of(f);
                                        let pair = drv.families.index_of_coin_row(coin_idx).and_then(
                                            |(fi, side)| {
                                                drv.families.get(fi).map(|r| {
                                                    (usize::from(r.coin_idx[1 - side]), r.sym[1 - side])
                                                })
                                            },
                                        );
                                        let other = pair
                                            .and_then(|(o, _)| drv.own.get(o).copied())
                                            .unwrap_or(OwnBbo::NONE);
                                        if other.seen == 0 && one_sided {
                                            Dispatch::OutcomeBboOneSided
                                        } else {
                                            let now = now_ns();
                                            let venue_time_ms = f.ts_ns / 1_000_000;
                                            let judged = drv.feed_clock.judge(venue_time_ms, now);
                                            let flags = (judged.stale as u8) * TICK_FLAG_STALE;
                                            let mine = drv.own[coin_idx];
                                            let c = compose_outcome(&mine, &other);
                                            tick = Tick::new_stamped(
                                                now,
                                                VenueId::Hyperliquid,
                                                sym,
                                                drv.coin_seq[coin_idx].next(venue_time_ms),
                                                Price::from_raw(c.bid_px_1e6),
                                                Qty::from_raw(c.bid_qty_1e6),
                                                Price::from_raw(c.ask_px_1e6),
                                                Qty::from_raw(c.ask_qty_1e6),
                                                venue_time_ms,
                                                flags,
                                            )
                                            .with_rx_ns(drv.turn_ns);
                                            let mut paired = false;
                                            if let Some((o, osym)) = pair {
                                                if other.seen != 0 && o < HL_MAX_COINS {
                                                    let c2 = compose_outcome(&other, &mine);
                                                    tick2 = Tick::new_stamped(
                                                        now,
                                                        VenueId::Hyperliquid,
                                                        osym,
                                                        drv.coin_seq[o].next(venue_time_ms),
                                                        Price::from_raw(c2.bid_px_1e6),
                                                        Qty::from_raw(c2.bid_qty_1e6),
                                                        Price::from_raw(c2.ask_px_1e6),
                                                        Qty::from_raw(c2.ask_qty_1e6),
                                                        venue_time_ms,
                                                        flags,
                                                    )
                                                    .with_rx_ns(drv.turn_ns);
                                                    paired = true;
                                                }
                                            }
                                            Dispatch::OutcomeBbo { one_sided, paired }
                                        }
                                    }
                                    // BIN15 O8: the venue sends a HIP-4
                                    // outcome leg's ask as `null`, so a
                                    // bbo touch here would pin `ask = 0`
                                    // and no arm could ever read the book
                                    // as actionable. The l2Book arm below
                                    // carries the real two-sided touch.
                                    // Kept as a CONDITION rather than a
                                    // blanket skip so the moment the venue
                                    // publishes both sides, bbo resumes
                                    // being the faster source. Counted on
                                    // its own, not as a rejection: routed
                                    // through `Nothing` it was ~1.5/s of
                                    // `parse_errors_total` (probed
                                    // 2026-09-26), each one tapped as a
                                    // reject.
                                    Some(f)
                                        if f.ask_px_1e6 == 0
                                            && drv
                                                .coins
                                                .get(coin_idx)
                                                .is_some_and(|(c, _)| is_outcome_coin(c)) =>
                                    {
                                        Dispatch::OutcomeBboOneSided
                                    }
                                    Some(f) => {
                                        // VT2: one parse-complete stamp
                                        // serves the tick AND the judgement;
                                        // `time` is the venue block time.
                                        let now = now_ns();
                                        let venue_time_ms = f.ts_ns / 1_000_000;
                                        let judged = drv.feed_clock.judge(venue_time_ms, now);
                                        // HK32: venue_seq = the coin row's
                                        // arrival ordinal (crate docs).
                                        tick = Tick::new_stamped(
                                            now,
                                            VenueId::Hyperliquid,
                                            sym,
                                            drv.coin_seq[coin_idx].next(venue_time_ms),
                                            Price::from_raw(f.bid_px_1e6),
                                            Qty::from_raw(f.bid_qty_1e6),
                                            Price::from_raw(f.ask_px_1e6),
                                            Qty::from_raw(f.ask_qty_1e6),
                                            venue_time_ms,
                                            (judged.stale as u8) * TICK_FLAG_STALE,
                                        )
                                        .with_rx_ns(drv.turn_ns);
                                        Dispatch::Bbo
                                    }
                                    None => Dispatch::Nothing,
                                }
                            },
                            HlChannel::L2Book => {
                                let (outcome, perp) = drv
                                    .coins
                                    .get(coin_idx)
                                    .map_or((false, false), |(c, _)| {
                                        // The perps are the coins that carry
                                        // an `activeAssetCtx` (not `#`, not `@`).
                                        (is_outcome_coin(c), coin_wants_asset_ctx(c))
                                    });
                                // WS10-B for outcome legs (2026-09-19): one
                                // walk yields the header AND lifts the top-K
                                // of both sides straight into the slot's
                                // spare depth row. XMM XH1: perps too — their
                                // top-K is the queue-ahead research tape
                                // (plan §6); spot coins need only the header.
                                let deep = outcome || perp;
                                let mut f = crate::HlL2BookFrame::ZERO;
                                let parsed = if deep {
                                    let spare = drv.depth[coin_idx].spare_mut();
                                    parse_l2book_depth(payload, sym, now_ns(), spare, &mut f)
                                } else {
                                    parse_l2book_header(payload, sym, &mut f)
                                };
                                if parsed {
                                    // §6.5 capture: stateless
                                    // snapshots carry no seq →
                                    // venue_seq = 0; venue_time_ms =
                                    // the l2Book `time`; v0/v1 = bid/
                                    // ask level counts (n_bids /
                                    // n_asks).
                                    capture.event(&ChannelEvent::new(
                                        now_ns(),
                                        VenueId::Hyperliquid,
                                        ChannelId::Book,
                                        sym,
                                        0,
                                        f.ts_ns / 1_000_000,
                                        f.n_bids as i64,
                                        f.n_asks as i64,
                                    ));
                                    // The top-K into `hl-depth.pmlr`,
                                    // change-gated like OKX/Deribit's
                                    // ladders — the venue re-sends the
                                    // whole book every 5.3 s whether or
                                    // not it moved. A changed walk becomes
                                    // the last snapshot by the row flip.
                                    if deep {
                                        let pair = &mut drv.depth[coin_idx];
                                        let (snap, last) = pair.spare_and_last();
                                        if snap.bids != last.bids || snap.asks != last.asks {
                                            capture.depth(snap);
                                            pair.commit();
                                        }
                                    }
                                    // BIN15 O8: for a HIP-4 outcome
                                    // leg this snapshot is the only
                                    // two-sided touch the venue
                                    // publishes. Same stamp + staleness
                                    // judgement the bbo arm applies.
                                    // O8b: an EMPTY side is news too — the venue removed
                                    // the last order on it, and a touch that kept its old
                                    // price would be a ghost. Both sides empty, or a
                                    // crossed book (a settling instance), stays out.
                                    // FASTBOOK: nor may a push that arrives
                                    // behind a newer `bbo` put the older touch
                                    // back: the member and the paper law read
                                    // no ordinal. Not seen on one connection
                                    // (22 min live, 2026-12-24); between two
                                    // connections 2.5 % of the pushes did.
                                    let late = outcome
                                        && drv.coin_seq[coin_idx].is_older(f.ts_ns / 1_000_000);
                                    if late {
                                        drv.roll_status.inc_late_book_touches();
                                    }
                                    let touch = outcome
                                        && !late
                                        && (f.best_bid_px_1e6 > 0 || f.best_ask_px_1e6 > 0)
                                        && (f.best_bid_px_1e6 == 0
                                            || f.best_ask_px_1e6 == 0
                                            || f.best_ask_px_1e6 > f.best_bid_px_1e6);
                                    if touch {
                                        let now = now_ns();
                                        let venue_time_ms = f.ts_ns / 1_000_000;
                                        let judged =
                                            drv.feed_clock.judge(venue_time_ms, now);
                                        // HK32: the leg's bbo sequencer —
                                        // one book, one ordinal stream. A
                                        // block's l2Book follows its bbo and
                                        // is never the looser view, so this
                                        // later arrival wins the block
                                        // (crate docs).
                                        tick = Tick::new_stamped(
                                            now,
                                            VenueId::Hyperliquid,
                                            sym,
                                            drv.coin_seq[coin_idx].next(venue_time_ms),
                                            Price::from_raw(f.best_bid_px_1e6),
                                            Qty::from_raw(f.best_bid_sz_1e6),
                                            Price::from_raw(f.best_ask_px_1e6),
                                            Qty::from_raw(f.best_ask_sz_1e6),
                                            venue_time_ms,
                                            (judged.stale as u8) * TICK_FLAG_STALE,
                                        )
                                        .with_rx_ns(drv.turn_ns);
                                    }
                                    Dispatch::L2Book {
                                        coin_idx: coin_idx as u8,
                                        venue_ts_ns: f.ts_ns,
                                        touch,
                                    }
                                } else {
                                    Dispatch::Nothing
                                }
                            },
                            HlChannel::Trades => Dispatch::Trades {
                                scan: scan_trades(
                                    payload,
                                    sym,
                                    capture,
                                    drv.trade_tx.as_mut(),
                                    status,
                                    &mut TradeLane {
                                        tx: &mut *event_tx,
                                        mask: event_mask,
                                        route: drv.trade_route,
                                        status,
                                    },
                                ),
                            },
                            HlChannel::ActiveAssetCtx => {
                                let mut f = crate::HlAssetCtxFrame::ZERO;
                                if parse_active_asset_ctx(payload, sym, &mut f) {
                                    // §6.5 capture: v0 =
                                    // funding_1e9 (rate ×1e9),
                                    // v1 = oi_1e6 (open interest
                                    // as stored — base-coin
                                    // units ×1e6). The ctx
                                    // carries no venue timestamp
                                    // → venue_time_ms = 0.
                                    // WS3 (gaps §2.5): venue_seq
                                    // carries `premium` ×1e9
                                    // BIT-CAST i64→u64 (the slot
                                    // was a constant 0 here; the
                                    // ctx has no venue seq — the
                                    // M4 hash128-in-px/qty
                                    // packing precedent).
                                    let ev = ChannelEvent::new(
                                        now_ns(),
                                        VenueId::Hyperliquid,
                                        ChannelId::AssetCtx,
                                        sym,
                                        f.premium_1e9 as u64,
                                        0,
                                        f.funding_1e9,
                                        f.oi_1e6,
                                    );
                                    capture.event(&ev);
                                    // VM2 V2: HL funding rides
                                    // the ctx — onto the venue-
                                    // event lane when the spawn
                                    // mask carries the AssetCtx
                                    // bit (capture stays first,
                                    // §6.5 law).
                                    if event_mask
                                        & core_types::event_lane_bit(
                                            ChannelId::AssetCtx,
                                        )
                                        != 0
                                        && !event_tx.try_push_ref(&ev)
                                    {
                                        status.inc_event_ring_drops();
                                    }
                                    // BIN15 O2: the MARK, which
                                    // the ctx parser has always
                                    // lifted and capture has never
                                    // carried. A HIP-4 strike is
                                    // the perp mark at creation
                                    // and its settlement is a mark
                                    // TWAP, so without this row
                                    // neither can be reconstructed
                                    // offline from our own tape.
                                    let mk = ChannelEvent::new(
                                        now_ns(),
                                        VenueId::Hyperliquid,
                                        ChannelId::Mark,
                                        sym,
                                        0,
                                        0,
                                        f.mark_px_1e6,
                                        f.oracle_px_1e6,
                                    );
                                    capture.event(&mk);
                                    if event_mask
                                        & core_types::event_lane_bit(ChannelId::Mark)
                                        != 0
                                        && !event_tx.try_push_ref(&mk)
                                    {
                                        status.inc_event_ring_drops();
                                    }
                                    Dispatch::Slow
                                } else {
                                    Dispatch::Nothing
                                }
                            }
                            // Handled above.
                            HlChannel::AllMids | HlChannel::OutcomeMetaUpdates => Dispatch::Nothing,
                        },
                        // HK37: an empty `trades` snapshot names no
                        // coin. Asked only once the lookup has failed,
                        // so a push that resolves pays nothing new.
                        None if channel == HlChannel::Trades && is_empty_data_array(payload) => {
                            Dispatch::TradesEmpty
                        }
                        // Data for a coin we never configured — a
                        // mapping bug or venue noise; count it.
                        _ => Dispatch::Nothing,
                    }
                }
            },
            HlMsgKind::Unknown => Dispatch::Nothing,
        }
    };

    // Phase 2: mutable applies. The rx borrow above has ended.
    match dispatch {
        Dispatch::Nothing => {
            status.inc_parse_errors();
            // Tap the rejected payload (re-borrow is safe: dispatch is
            // Copy and the rx buffer is untouched since phase 1).
            capture.parse_reject(now_ns(), &drv.rx.filled()[reject_range]);
        }
        Dispatch::Quiet => {}
        Dispatch::UnsubAck => {
            status.add_msgs(1);
            drv.roll_status.inc_unsub_acks();
        }
        Dispatch::OutcomeBboOneSided => {
            status.add_msgs(1);
            drv.roll_status.inc_outcome_bbo_one_sided();
        }
        Dispatch::OutcomeBbo { one_sided, paired } => {
            status.add_msgs(1);
            if one_sided {
                drv.roll_status.inc_outcome_bbo_one_sided();
            }
            // The same road as a bbo tick: capture BEFORE the push, ring
            // drops counted, never blocking — once per leg it composed.
            let mut k = 0u8;
            while k < 1 + u8::from(paired) {
                let t = if k == 0 { &tick } else { &tick2 };
                status.add_ticks(1);
                if t.is_stale() {
                    status.inc_stale_ticks();
                }
                status.note_arrival_seq(t.venue_seq);
                capture.tick(t);
                if !producer.try_push_ref(t) {
                    status.inc_ring_drops();
                }
                k += 1;
            }
            status.set_feed_delay_ema_ms(drv.feed_clock.delay_ema_ms());
        }
        Dispatch::TradesEmpty => {
            status.add_msgs(1);
            drv.roll_status.inc_trades_empty();
        }
        Dispatch::SubAck { id, kind, bit, slow } => {
            status.add_msgs(1);
            if slow {
                if let AckBit::Coin { coin_idx, .. } = bit {
                    drv.fast_row[usize::from(coin_idx) % HL_MAX_COINS] = false;
                }
                // The venue serves the normal book: the later rolls ask for
                // it, and so do the next connections until the retry is due.
                // One sweep's refusals are one fallback.
                if drv.fast_on {
                    drv.fast_on = false;
                    drv.fast_retry_at_ns = now_ns().saturating_add(crate::HL_FAST_BOOK_RETRY_NS);
                    drv.roll_status.inc_fast_book_fallbacks();
                    drv.roll_status.set_fast_book_on(false);
                }
            }
            match bit {
                AckBit::Coin {
                    bit,
                    coin_idx,
                    channel,
                } => {
                    drv.found |= bit;
                    // BIN15 O2: an ack for a coin a family owns clears
                    // that family's pending bit — the hot subscribes a
                    // roll queued mid-session are tracked per family,
                    // not by the session-fatal mask.
                    if let Some((f, side)) = drv.families.index_of_coin_row(coin_idx as usize) {
                        if let Some(row) = drv.families.get_mut(f) {
                            row.pending_ack &= !crate::family::roll_ack_bit(side, channel);
                            if row.pending_ack == 0 {
                                row.ack_deadline_ns = 0;
                                row.ack_retried = false;
                            }
                        }
                    }
                }
                AckBit::Global(g) => drv.found_global |= g,
            }
            match drv.subs.insert(id, kind) {
                Ok(()) => {}
                Err(SubErr::ReservedId) => {}
                Err(SubErr::Full) => {
                    debug_assert!(false, "hl sub table full at SUB_CAP={SUB_CAP}");
                }
            }
        }
        Dispatch::RollUnmatched | Dispatch::Roll { .. } => {
            debug_assert!(false, "roll dispatches are decided per element");
        }
        Dispatch::OutcomeMeta => {
            handle_outcome_meta(drv, reject_range, event_tx, event_mask, status, capture)?;
        }
        Dispatch::VenueError => {
            // Fail-fast doctrine: a venue error frame means our
            // subscribe (or framing) is wrong. Crash loudly in debug,
            // surface a session error in release — the reconnect
            // path applies backoff and the operator sees it.
            status.note_session_err(core_metrics::ERR_SITE_VENUE_ERROR, 0);
            debug_assert!(false, "hl venue error frame");
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "hl venue error frame",
            ));
        }
        Dispatch::Bbo => {
            status.add_msgs(1);
            status.add_ticks(1);
            // VT2: stale ticks are captured and pushed like any other
            // (the flag travels with the slot); counted here, gauge
            // published per tick.
            if tick.is_stale() {
                status.inc_stale_ticks();
            }
            // HK32: older than its coin's newest (`venue_seq` 0, dropped
            // by every book) — counted, so a stuck coin shows.
            status.note_arrival_seq(tick.venue_seq);
            status.set_feed_delay_ema_ms(drv.feed_clock.delay_ema_ms());
            // §6.5 capture BEFORE the push — a ring-dropped tick must
            // still reach the replay log (the audit pairs capture
            // counts with ring_drops_total).
            capture.tick(&tick);
            // D4: a full ring is data loss — count it, never block.
            if !producer.try_push_ref(&tick) {
                status.inc_ring_drops();
            }
        }
        Dispatch::L2Book {
            coin_idx,
            venue_ts_ns,
            touch,
        } => {
            status.add_msgs(1);
            status.add_ticks(1);
            drv.staleness
                .on_l2book(coin_idx as usize, venue_ts_ns, now_ns());
            // BIN15 O8: the outcome leg's touch travels the same road
            // as a bbo tick — capture BEFORE the push, ring drops
            // counted, never blocking.
            if touch {
                if tick.is_stale() {
                    status.inc_stale_ticks();
                }
                status.note_arrival_seq(tick.venue_seq);
                status.set_feed_delay_ema_ms(drv.feed_clock.delay_ema_ms());
                capture.tick(&tick);
                if !producer.try_push_ref(&tick) {
                    status.inc_ring_drops();
                }
            }
        }
        Dispatch::Trades { scan } => {
            status.add_msgs(scan.rows_parsed as u64);
            status.add_ticks(scan.rows_parsed as u64);
            let mut r = 0;
            while r < scan.rows_rejected {
                status.inc_parse_errors();
                r += 1;
            }
        }
        Dispatch::Slow => {
            status.add_msgs(1);
            status.add_ticks(1);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------
// BIN15 O8b — an outcome leg's touch from both legs' own books
// ---------------------------------------------------------------

/// One outcome leg's OWN top of book, as its last `bbo` said it (`0` =
/// that side empty). 40 B, one per coin slot ([`Driver`]'s `own`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(C)]
pub(crate) struct OwnBbo {
    bid_px_1e6: i64,
    bid_qty_1e6: i64,
    ask_px_1e6: i64,
    ask_qty_1e6: i64,
    /// `1` once a `bbo` named this row on this connection.
    seen: u8,
    _pad: [u8; 7],
}

const _: () = assert!(::core::mem::size_of::<OwnBbo>() == 40);

impl OwnBbo {
    /// No push seen.
    pub(crate) const NONE: Self = Self {
        bid_px_1e6: 0,
        bid_qty_1e6: 0,
        ask_px_1e6: 0,
        ask_qty_1e6: 0,
        seen: 0,
        _pad: [0; 7],
    };

    #[inline]
    fn of(f: &crate::HlBboFrame) -> Self {
        Self {
            bid_px_1e6: f.bid_px_1e6,
            bid_qty_1e6: f.bid_qty_1e6,
            ask_px_1e6: f.ask_px_1e6,
            ask_qty_1e6: f.ask_qty_1e6,
            seen: 1,
            _pad: [0; 7],
        }
    }
}

/// A composed outcome touch ×1e6 (`0` = side empty).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct OutcomeTouch {
    pub(crate) bid_px_1e6: i64,
    pub(crate) bid_qty_1e6: i64,
    pub(crate) ask_px_1e6: i64,
    pub(crate) ask_qty_1e6: i64,
}

/// One outcome unit ×1e6: a Yes and a No together pay 1.
const OUTCOME_ONE_1E6: i64 = 1_000_000;

/// BIN15 O8b: leg X's touch from X's own book and the other leg Y's.
///
/// Buying X at `1 − b` fills against Y's bid `b` (the venue mints the
/// pair), and selling X at `1 − a` against Y's ask `a`; so Y's best bid is
/// an ask of X and Y's best ask a bid of X. Each side takes the better of
/// own and mirrored; sizes add where the two tie. A side neither book has
/// is 0 — empty, which no arm can act on. Matches the venue's own merged
/// `l2Book` (the 2026-10-23 probe: `#163150` ask 0.9979 × 26 = 1 −
/// `#163151` bid 0.0021 × 26).
#[inline]
pub(crate) fn compose_outcome(own: &OwnBbo, other: &OwnBbo) -> OutcomeTouch {
    let (mb, mbq) = if other.ask_px_1e6 > 0 {
        (OUTCOME_ONE_1E6 - other.ask_px_1e6, other.ask_qty_1e6)
    } else {
        (0, 0)
    };
    let (ma, maq) = if other.bid_px_1e6 > 0 {
        (OUTCOME_ONE_1E6 - other.bid_px_1e6, other.bid_qty_1e6)
    } else {
        (0, 0)
    };
    let (bid, bq) = if own.bid_px_1e6 == mb {
        (mb, own.bid_qty_1e6 + mbq)
    } else if own.bid_px_1e6 > mb {
        (own.bid_px_1e6, own.bid_qty_1e6)
    } else {
        (mb, mbq)
    };
    let (ask, aq) = if own.ask_px_1e6 == 0 {
        (ma, maq)
    } else if ma == 0 || own.ask_px_1e6 < ma {
        (own.ask_px_1e6, own.ask_qty_1e6)
    } else if own.ask_px_1e6 == ma {
        (ma, own.ask_qty_1e6 + maq)
    } else {
        (ma, maq)
    };
    OutcomeTouch {
        bid_px_1e6: bid,
        bid_qty_1e6: bq,
        ask_px_1e6: ask,
        ask_qty_1e6: aq,
    }
}

// ---------------------------------------------------------------
// Top-level driver — mio-driven loop
// ---------------------------------------------------------------

/// Stop flag raised by external threads for graceful shutdown.
pub type StopFlag = AtomicBool;

/// Run the Hyperliquid ingress loop until `stop` is set or the
/// session ends. Reconnect is the caller's responsibility.
///
/// `keepalive` drives the venue-specific probe: on `SendPing` the
/// `{"method":"ping"}` text frame is queued and flushed (venue cuts
/// idle connections at 60 s; cli configures a 50 s interval); on
/// `Reconnect` the session is dead by policy →
/// [`RunResult::IdleTimeout`]. [`session_health`] then enforces the
/// ack deadline and the §6.2 staleness budget.
#[allow(clippy::too_many_arguments)]
pub fn run<T: Transport, C: Capture>(
    transport: &mut T,
    drv: &mut Driver,
    host: &[u8],
    path: &[u8],
    producer: &mut Producer<Tick, TICK_RING_CAP>,
    event_tx: &mut Producer<ChannelEvent, EVENT_RING_SIZE>,
    event_mask: u16,
    poll: &mut mio::Poll,
    events: &mut mio::Events,
    token: mio::Token,
    stop: &StopFlag,
    status: &IngressStatus,
    keepalive: &mut Keepalive,
    capture: &mut C,
) -> RunResult {
    let session_start_ns = now_ns();
    keepalive.reset();

    if let Err(e) = transport.register(poll.registry(), token) {
        return session_err(status, core_metrics::ERR_SITE_REGISTER, e.kind());
    }
    let mut last_interest = transport.interest();
    let mut repoll_now = false;

    while !stop.load(Ordering::Relaxed) {
        // T2T T1-b: inside the hot window, never block in the poll, and
        // read once per step.
        drv.hot_turn = drv.hot_now();
        let timeout = core_net::poll_timeout(repoll_now || drv.hot_turn);
        if let Err(e) = poll.poll(events, Some(timeout)) {
            return session_err(status, core_metrics::ERR_SITE_POLL, e.kind());
        }

        for ev in events.iter() {
            if ev.token() != token {
                continue;
            }
            let transport_status = match transport.pump(ev) {
                Ok(s) => s,
                Err(e) => return session_err(status, core_metrics::ERR_SITE_PUMP, e.kind()),
            };
            note_transport_ready(drv, transport_status);
        }

        // I-3 (core_net::drain): drive until a step leaves nothing
        // behind; re-poll at once if the step cap cut a backlog short.
        match drive_until_idle(
            transport, drv, host, path, producer, event_tx, event_mask, status, capture,
        ) {
            Drained::Idle => repoll_now = false,
            Drained::Capped => repoll_now = true,
            // T1(a): the peer ended the stream. A Close frame already
            // recorded `peer-close` + its code (first-error-wins);
            // otherwise it was a bare FIN — the venue's whole answer to
            // a subscribe for a settled or unknown coin.
            Drained::Closed => {
                status.note_session_err(core_metrics::ERR_SITE_PEER_EOF, 0);
                return RunResult::Disconnected;
            }
            // A venue error frame recorded `venue-error` first.
            Drained::Failed(kind) => {
                return session_err(status, core_metrics::ERR_SITE_DRIVE, kind);
            }
        }

        // §6.5: staged capture reaches disk within the flush interval
        // even on quiet feeds (one clock read + one branch per poll
        // iteration; ~50 ms cadence).
        capture.maybe_flush(now_ns());

        if drv.state() == State::Steady {
            let now = now_ns();
            // Keepalive: JSON ping; the venue's pong (or any push)
            // refreshes the activity clock.
            let last = if drv.last_activity_ns == 0 {
                session_start_ns
            } else {
                drv.last_activity_ns
            };
            match keepalive.poll(now, last) {
                KeepaliveAction::None => {}
                KeepaliveAction::SendPing => {
                    let sent = match queue_masked_text_frame(
                        &mut drv.tx,
                        &mut drv.mask_counter,
                        PING_PAYLOAD,
                    ) {
                        Ok(()) => flush_tx(transport, drv),
                        Err(e) => Err(e),
                    };
                    if let Err(e) = sent {
                        return session_err(status, core_metrics::ERR_SITE_KEEPALIVE, e.kind());
                    }
                    keepalive.mark_ping_sent(now);
                }
                KeepaliveAction::Reconnect => return RunResult::IdleTimeout,
            }
            // Ack deadline + per-coin staleness.
            if let Some(r) = session_health(drv, status, now) {
                return r;
            }
            // BIN15 O2: the families' own, non-fatal ack deadline.
            if let Err(e) = roll_health(drv, status, capture, now) {
                return session_err(status, core_metrics::ERR_SITE_DRIVE, e.kind());
            }
        }

        let cur = transport.interest();
        if cur != last_interest {
            if let Err(e) = transport.reregister(poll.registry(), token) {
                return session_err(status, core_metrics::ERR_SITE_REREGISTER, e.kind());
            }
            last_interest = cur;
        }
    }

    RunResult::Stopped
}

/// T1(a): record where the session died and its io-kind class on the
/// status slot (the caller names both on its `run-loop returned` line),
/// then fail the session. The one cold exit every error in [`run`] takes.
#[cold]
fn session_err(status: &IngressStatus, site: u8, kind: io::ErrorKind) -> RunResult {
    status.note_session_err(site, core_metrics::io_kind_code(kind));
    RunResult::Error
}

// ---------------------------------------------------------------
// Tests — TestTransport-driven
// ---------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use book_builder::{ApplyOutcome, TopOfBook};
    use core_net::{
        expected_accept as expected_accept_pub, sec_websocket_key_from_seed as sec_key_pub,
        KeepaliveCfg, TestTransport,
    };
    use core_ring::Ring;
    use core_types::NullCapture;

    /// Venue-namespaced test symbols (venue byte 4 = Hyperliquid).
    const SYM_BTC: u32 = (4 << 24) | 1;
    const SYM_HIP4: u32 = (4 << 24) | 2;

    fn test_coins() -> HlCoinTable {
        let mut t = HlCoinTable::new();
        t.insert(b"BTC", SYM_BTC).unwrap();
        t.insert(b"#330", SYM_HIP4).unwrap();
        t
    }

    fn new_driver() -> Driver {
        Driver::new(
            7,
            test_coins(),
            crate::HL_STALENESS_BUDGET_NS,
            HL_SUB_ACK_BUDGET_NS,
        )
    }

    fn event_ring_pair() -> (
        Producer<ChannelEvent, EVENT_RING_SIZE>,
        core_ring::Consumer<ChannelEvent, EVENT_RING_SIZE>,
    ) {
        Ring::<ChannelEvent, EVENT_RING_SIZE>::new().split()
    }

    /// VM2 V2 shim (the WS10 shim pattern, first applied to this
    /// venue now that HL gained an event lane): legacy tests drive
    /// with a fresh throwaway event lane (mask = FUNDING|ASSET_CTX;
    /// consumer dropped). A local item shadows the glob-imported
    /// `super::drive_one`; the dedicated lane tests call
    /// `super::drive_one` directly.
    #[allow(clippy::too_many_arguments)]
    fn drive_one<T: Transport, C: Capture>(
        transport: &mut T,
        drv: &mut Driver,
        host: &[u8],
        path: &[u8],
        producer: &mut Producer<Tick, TICK_RING_CAP>,
        status: &IngressStatus,
        capture: &mut C,
    ) -> io::Result<bool> {
        let (mut etx, _erx) = event_ring_pair();
        super::drive_one(
            transport,
            drv,
            host,
            path,
            producer,
            &mut etx,
            core_types::EVENT_LANE_FUNDING | core_types::EVENT_LANE_ASSET_CTX,
            status,
            capture,
        )
    }

    /// VM2 V2 shim for `run` — same rationale.
    #[allow(clippy::too_many_arguments)]
    fn run<T: Transport, C: Capture>(
        transport: &mut T,
        drv: &mut Driver,
        host: &[u8],
        path: &[u8],
        producer: &mut Producer<Tick, TICK_RING_CAP>,
        poll: &mut mio::Poll,
        events: &mut mio::Events,
        token: mio::Token,
        stop: &StopFlag,
        status: &IngressStatus,
        keepalive: &mut Keepalive,
        capture: &mut C,
    ) -> RunResult {
        let (mut etx, _erx) = event_ring_pair();
        super::run(
            transport,
            drv,
            host,
            path,
            producer,
            &mut etx,
            core_types::EVENT_LANE_FUNDING | core_types::EVENT_LANE_ASSET_CTX,
            poll,
            events,
            token,
            stop,
            status,
            keepalive,
            capture,
        )
    }

    fn steady_driver() -> Driver {
        let mut d = new_driver();
        d.set_state(State::Steady);
        d.subscribed = true;
        let (e, g) = expected_mask(&d.coins);
        d.expected = e;
        d.expected_global = g;
        d.steady_since_ns = now_ns();
        d
    }

    /// Steady, all acks found, staleness armed — the post-verification
    /// shape a healthy session has.
    fn verified_driver() -> Driver {
        let mut d = steady_driver();
        d.found = d.expected;
        d.found_global = d.expected_global;
        let status = IngressStatus::new();
        assert_eq!(session_health(&mut d, &status, now_ns()), None);
        assert!(d.is_verified());
        d
    }

    fn generous_keepalive() -> Keepalive {
        Keepalive::new(KeepaliveCfg {
            ping_interval_ns: u64::MAX / 4,
            idle_timeout_ns: u64::MAX / 2,
        })
    }

    fn build_server_response(accept: &[u8; 28]) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::with_capacity(256);
        out.extend_from_slice(b"HTTP/1.1 101 Switching Protocols\r\n");
        out.extend_from_slice(b"Upgrade: websocket\r\n");
        out.extend_from_slice(b"Connection: Upgrade\r\n");
        out.extend_from_slice(b"Sec-WebSocket-Accept: ");
        out.extend_from_slice(accept);
        out.extend_from_slice(b"\r\n\r\n");
        out
    }

    /// Unmasked (server→client) WS text frame around `body`.
    fn wrap_text_frame(body: &[u8], out: &mut [u8]) -> usize {
        out[0] = 0x81;
        if body.len() <= 125 {
            out[1] = body.len() as u8;
            out[2..2 + body.len()].copy_from_slice(body);
            2 + body.len()
        } else {
            assert!(body.len() <= u16::MAX as usize);
            out[1] = 126;
            let len_be = (body.len() as u16).to_be_bytes();
            out[2] = len_be[0];
            out[3] = len_be[1];
            out[4..4 + body.len()].copy_from_slice(body);
            4 + body.len()
        }
    }

    /// Unmask every masked client frame in `buf`, concatenating the
    /// payloads (test-side inspection of our own tx stream).
    fn unmask_client_frames(mut buf: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        while buf.len() >= 2 {
            let masked = buf[1] & 0x80 != 0;
            let mut len = (buf[1] & 0x7F) as usize;
            let mut at = 2;
            if len == 126 {
                len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
                at = 4;
            }
            assert!(masked, "client frames must be masked");
            let mask = [buf[at], buf[at + 1], buf[at + 2], buf[at + 3]];
            at += 4;
            for i in 0..len {
                out.push(buf[at + i] ^ mask[i & 3]);
            }
            buf = &buf[at + len..];
        }
        out
    }

    fn ring_pair() -> (
        Producer<Tick, TICK_RING_CAP>,
        core_ring::Consumer<Tick, TICK_RING_CAP>,
    ) {
        let ring = Ring::<Tick, TICK_RING_CAP>::new();
        ring.split()
    }

    fn inject_text(t: &mut TestTransport, body: &[u8]) {
        let mut frame = vec![0u8; body.len() + 8];
        let n = wrap_text_frame(body, &mut frame);
        t.inject_incoming(&frame[..n]);
    }

    /// The WS Ping echo goes rx → tx with no scratch (the BX0 shape): an
    /// empty, a 4 B and a 125 B (control-frame cap) ping each come back
    /// as exactly one masked pong carrying the same bytes.
    #[test]
    fn a_ws_ping_is_echoed_straight_from_rx() {
        for payload in TestTransport::PING_ECHO_CASES {
            let mut t = TestTransport::with_capacity(4096);
            let mut d = steady_driver();
            let (mut prod, _cons) = ring_pair();
            let status = IngressStatus::new();
            t.inject_server_ping(payload);
            drive_one(
                &mut t,
                &mut d,
                b"host",
                b"/",
                &mut prod,
                &status,
                &mut NullCapture,
            )
            .unwrap();
            t.expect_pong_echo(payload);
        }
    }

    #[test]
    fn driver_starts_in_connecting() {
        let d = new_driver();
        assert_eq!(d.state(), State::Connecting);
        assert_eq!(d.sub_count(), 0);
        assert!(!d.subscribed);
        assert!(!d.is_verified());
    }

    #[test]
    fn note_transport_ready_advances_and_closes() {
        let mut d = new_driver();
        note_transport_ready(&mut d, Status::Ready);
        assert_eq!(d.state(), State::NeedsWsWrite);
        note_transport_ready(&mut d, Status::Closed);
        assert_eq!(d.state(), State::Closed);
    }

    #[test]
    fn handshake_completes_and_per_sub_frames_are_emitted() {
        let mut t = TestTransport::with_capacity(65536);
        let mut d = new_driver();
        let status = IngressStatus::new();
        let (mut prod, _cons) = ring_pair();

        note_transport_ready(&mut d, Status::Ready);
        drive_one(
            &mut t,
            &mut d,
            b"api.hyperliquid.xyz",
            b"/ws",
            &mut prod,
            &status,
            &mut NullCapture,
        )
        .unwrap();
        let mut scratch = vec![0u8; 65536];
        let _ = t.drain_outgoing(&mut scratch);

        let key = sec_key_pub(7);
        let accept = expected_accept_pub(&key);
        let resp = build_server_response(&accept);
        t.inject_incoming(&resp);

        drive_one(
            &mut t,
            &mut d,
            b"api.hyperliquid.xyz",
            b"/ws",
            &mut prod,
            &status,
            &mut NullCapture,
        )
        .unwrap();
        assert_eq!(d.state(), State::Steady);
        assert!(d.subscribed);
        assert_eq!(status.state(), IngressState::Up);
        assert_eq!((d.expected, d.expected_global), expected_mask(&d.coins));

        let n = t.drain_outgoing(&mut scratch);
        let body = unmask_client_frames(&scratch[..n]);
        // One frame per subscription (no batch form on this venue):
        // BTC (perp): bbo+l2Book+trades+ctx; #330 (outcome): 3 —
        // ctx gated off; + allMids + outcomeMetaUpdates = 9.
        assert_eq!(
            memchr::memmem::find_iter(&body, b"{\"method\":\"subscribe\"").count(),
            9
        );
        assert!(memchr::memmem::find(&body, br#"{"type":"bbo","coin":"BTC"}"#).is_some());
        assert!(memchr::memmem::find(&body, br##"{"type":"l2Book","coin":"#330"}"##).is_some());
        assert!(
            memchr::memmem::find(&body, br#"{"type":"activeAssetCtx","coin":"BTC"}"#).is_some()
        );
        assert!(
            memchr::memmem::find(&body, br##"{"type":"activeAssetCtx","coin":"#330"}"##).is_none(),
            "outcome coins must not subscribe activeAssetCtx"
        );
        assert!(memchr::memmem::find(&body, br#"{"type":"allMids"}"#).is_some());
        assert!(memchr::memmem::find(&body, br#"{"type":"outcomeMetaUpdates"}"#).is_some());
    }

    #[test]
    fn sub_response_registers_and_sets_found_bit() {
        let mut t = TestTransport::with_capacity(8192);
        let mut d = steady_driver();
        let status = IngressStatus::new();
        let (mut prod, _cons) = ring_pair();

        inject_text(
            &mut t,
            br#"{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"bbo","coin":"BTC"}}}"#,
        );
        drive_one(
            &mut t,
            &mut d,
            b"h",
            b"/",
            &mut prod,
            &status,
            &mut NullCapture,
        )
        .unwrap();
        assert_eq!(d.sub_count(), 1);
        assert_eq!(status.msgs_total(), 1);
        assert_eq!(d.found, bit_of(0, HlChannel::Bbo));
        assert_eq!(
            d.subs.kind_of(sub_id_of(HlChannel::Bbo, b"BTC")),
            Some(HlSubKind::Bbo)
        );
    }

    #[test]
    fn all_acks_verify_and_arm_staleness() {
        let mut t = TestTransport::with_capacity(16384);
        let mut d = steady_driver();
        let status = IngressStatus::new();
        let (mut prod, _cons) = ring_pair();

        // All 9 expected acks: 4×BTC, 3×#330, 2 global.
        for body in [
            &br#"{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"bbo","coin":"BTC"}}}"#[..],
            &br#"{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"l2Book","coin":"BTC"}}}"#[..],
            &br#"{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"trades","coin":"BTC"}}}"#[..],
            &br#"{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"activeAssetCtx","coin":"BTC"}}}"#[..],
            &br##"{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"bbo","coin":"#330"}}}"##[..],
            &br##"{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"l2Book","coin":"#330"}}}"##[..],
            &br##"{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"trades","coin":"#330"}}}"##[..],
            &br#"{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"allMids"}}}"#[..],
            &br#"{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"outcomeMetaUpdates"}}}"#[..],
        ] {
            inject_text(&mut t, body);
        }
        drive_one(
            &mut t,
            &mut d,
            b"h",
            b"/",
            &mut prod,
            &status,
            &mut NullCapture,
        )
        .unwrap();
        assert_eq!(d.sub_count(), 9);
        assert_eq!(d.found, d.expected);

        assert_eq!(session_health(&mut d, &status, now_ns()), None);
        assert!(d.is_verified());
        assert!(d.staleness.is_armed());
    }

    #[test]
    fn ack_deadline_miss_returns_error() {
        let status = IngressStatus::new();
        let mut d = steady_driver();
        // One ack short of expected, past the deadline.
        let t0 = d.steady_since_ns;
        assert_eq!(
            session_health(&mut d, &status, t0 + 1),
            None,
            "inside budget"
        );
        assert_eq!(
            session_health(&mut d, &status, t0 + HL_SUB_ACK_BUDGET_NS + 1),
            Some(RunResult::Error),
            "unverified past the ack budget fails the session"
        );
        assert!(!d.is_verified());
    }

    #[test]
    fn staleness_trips_gap_and_stale_result() {
        let status = IngressStatus::new();
        let mut d = verified_driver();
        let now = now_ns();
        // Both coins fresh…
        d.staleness.on_l2book(0, 1_000, now);
        d.staleness.on_l2book(1, 1_000, now);
        assert_eq!(session_health(&mut d, &status, now), None);
        assert_eq!(status.gaps_total(), 0);
        // …then the budget passes with no advancing snapshot.
        let later = now + crate::HL_STALENESS_BUDGET_NS + 1;
        assert_eq!(
            session_health(&mut d, &status, later),
            Some(RunResult::Stale)
        );
        assert_eq!(status.gaps_total(), 1, "staleness counts into gaps_total");
    }

    // ---- FASTBOOK (2026-12-24) -----------------------------------

    /// The subscribe sweep one driver queues, unmasked.
    fn sweep_of(fast: bool) -> Vec<u8> {
        let mut d = new_driver();
        d.set_fast_book(fast);
        let _ = d.reset_for_reconnect(7);
        queue_subscribe_all(&mut d).unwrap();
        unmask_client_frames(d.tx.filled())
    }

    #[test]
    fn fast_book_changes_the_l2book_frames_and_nothing_else() {
        let (off, on) = (sweep_of(false), sweep_of(true));
        // Off = the pre-FASTBOOK bytes: no flag anywhere.
        assert!(memchr::memmem::find(&off, b"fast").is_none());
        assert_eq!(memchr::memmem::find_iter(&on, br#""fast":true"#).count(), 2, "one per coin");
        assert!(memchr::memmem::find(&on, br##"{"type":"l2Book","coin":"#330","fast":true}"##).is_some());
        let (off, on) = (String::from_utf8(off).unwrap(), String::from_utf8(on).unwrap());
        assert_eq!(on.replace(",\"fast\":true", ""), off);
    }

    #[test]
    fn a_fast_connection_that_never_verified_falls_back_and_retries_later() {
        let mut d = new_driver();
        d.set_fast_book(true);
        let _ = d.reset_for_reconnect(1);
        assert!(d.fast_book_on() && d.roll_status.fast_book_on());
        assert_eq!(d.roll_status.fast_book_fallbacks(), 0);
        // Subscribed, refused (a venue error, a close, a missing ack).
        d.subscribed = true;
        let t = now_ns();
        let _ = d.reset_for_reconnect(2);
        assert!(!d.fast_book_on() && !d.roll_status.fast_book_on());
        assert_eq!(d.roll_status.fast_book_fallbacks(), 1);
        assert!(d.fast_retry_at_ns >= t + crate::HL_FAST_BOOK_RETRY_NS);
        // A normal connection that fails is nobody's fast-feed fault.
        d.subscribed = true;
        let _ = d.reset_for_reconnect(3);
        assert!(!d.fast_book_on());
        assert_eq!(d.roll_status.fast_book_fallbacks(), 1);
        // Past the retry instant the next connection asks again.
        d.fast_retry_at_ns = 1;
        let _ = d.reset_for_reconnect(4);
        assert!(d.fast_book_on());
        // A verified connection that ends keeps the fast book.
        d.subscribed = true;
        d.verified = true;
        let _ = d.reset_for_reconnect(5);
        assert!(d.fast_book_on());
        // A connect that failed before the subscribe says nothing either.
        let _ = d.reset_for_reconnect(6);
        assert!(d.fast_book_on());
        assert_eq!(d.roll_status.fast_book_fallbacks(), 1);
    }

    #[test]
    fn a_quiet_fast_book_falls_back_only_when_the_socket_was_alive() {
        for (alive, falls_back) in [(true, true), (false, false)] {
            let status = IngressStatus::new();
            let mut d = verified_driver();
            d.set_fast_book(true);
            d.fast_on = true;
            let now = now_ns();
            d.staleness.on_l2book(0, 1_000, now);
            d.staleness.on_l2book(1, 1_000, now);
            let later = now + crate::HL_STALENESS_BUDGET_NS + 1;
            d.last_activity_ns = if alive { later - 1 } else { now };
            assert_eq!(session_health(&mut d, &status, later), Some(RunResult::Stale));
            let _ = d.reset_for_reconnect(9);
            assert_eq!(d.fast_book_on(), !falls_back, "alive={alive}");
            assert_eq!(d.roll_status.fast_book_fallbacks(), u64::from(falls_back));
        }
    }

    #[test]
    fn a_quiet_normal_book_is_no_fallback() {
        let status = IngressStatus::new();
        let mut d = verified_driver();
        let now = now_ns();
        let later = now + crate::HL_STALENESS_BUDGET_NS + 1;
        d.last_activity_ns = later;
        assert_eq!(session_health(&mut d, &status, later), Some(RunResult::Stale));
        let _ = d.reset_for_reconnect(9);
        assert_eq!(d.roll_status.fast_book_fallbacks(), 0);
    }

    #[test]
    fn an_ack_without_the_flag_is_a_refusal_the_session_survives() {
        let mut t = TestTransport::with_capacity(8192);
        let mut d = steady_driver();
        d.set_fast_book(true);
        d.fast_on = true;
        d.fast_row = [true; HL_MAX_COINS];
        let status = IngressStatus::new();
        let (mut prod, _cons) = ring_pair();
        inject_text(&mut t, br#"{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"l2Book","coin":"BTC","nSigFigs":null,"mantissa":null,"fast":true}}}"#);
        drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut NullCapture).unwrap();
        assert!(d.fast_book_on(), "granted");
        inject_text(&mut t, br#"{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"bbo","coin":"BTC"}}}"#);
        drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut NullCapture).unwrap();
        assert!(d.fast_book_on(), "a bbo ack carries no flag and means nothing");
        // Two refusals in one sweep are one fallback.
        for body in [
            &br##"{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"l2Book","coin":"#330","nSigFigs":null,"mantissa":null,"fast":false}}}"##[..],
            &br#"{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"l2Book","coin":"BTC","nSigFigs":null,"mantissa":null,"fast":false}}}"#[..],
        ] {
            inject_text(&mut t, body);
            drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut NullCapture).unwrap();
        }
        assert!(!d.fast_book_on() && !d.roll_status.fast_book_on());
        assert_eq!(d.roll_status.fast_book_fallbacks(), 1);
        assert_eq!(d.found.count_ones(), 3, "every ack still counts");
        // Each row remembers what IT was granted, for its unsubscribe.
        let refused = d.fast_row.iter().filter(|f| !**f).count();
        assert_eq!(refused, 2);
        assert_eq!(status.parse_errors_total(), 0);
        let _ = d.reset_for_reconnect(3);
        assert!(!d.fast_book_on(), "the retry is not due");
        assert_eq!(d.roll_status.fast_book_fallbacks(), 1, "counted once");
    }

    /// T2T T1-b: inside the window a step reads once, publishes what
    /// landed and asks to be driven again (a burst still arriving is parsed
    /// wave by wave); outside it, a step reads until the transport would
    /// block, as before. Both publish the same tick.
    #[test]
    fn a_hot_step_reads_once_and_asks_to_be_driven_again() {
        const BBO: &[u8] = br#"{"channel":"bbo","data":{"coin":"BTC","time":1708622398623,"bbo":[{"px":"64437.0","sz":"1.4491","n":2},{"px":"64438.0","sz":"0.541","n":3}]}}"#;
        let status = IngressStatus::new();
        let (mut prod, mut cons) = ring_pair();

        let mut t = TestTransport::with_capacity(8192);
        let mut d = steady_driver();
        d.hot_turn = true;
        inject_text(&mut t, BBO);
        let again = drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut NullCapture);
        assert!(again.unwrap(), "a hot step that read asks to be driven again");
        assert_eq!(cons.try_pop_ref().expect("published in the same step").sym, SYM_BTC);
        let again = drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut NullCapture);
        assert!(!again.unwrap(), "nothing more landed: the drain stops");

        let mut t = TestTransport::with_capacity(8192);
        let mut d = steady_driver();
        inject_text(&mut t, BBO);
        let again = drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut NullCapture);
        assert!(!again.unwrap(), "outside the window one step reads to WouldBlock");
        assert_eq!(cons.try_pop_ref().expect("the same tick").sym, SYM_BTC);
        assert_eq!(status.msgs_total(), 2);
    }

    #[test]
    fn bbo_push_emits_tick_with_venue_byte_and_ordinal_seq() {
        let mut t = TestTransport::with_capacity(8192);
        let mut d = steady_driver();
        let status = IngressStatus::new();
        let (mut prod, mut cons) = ring_pair();

        inject_text(
            &mut t,
            br#"{"channel":"bbo","data":{"coin":"BTC","time":1708622398623,"bbo":[{"px":"64437.0","sz":"1.4491","n":2},{"px":"64438.0","sz":"0.541","n":3}]}}"#,
        );
        drive_one(
            &mut t,
            &mut d,
            b"h",
            b"/",
            &mut prod,
            &status,
            &mut NullCapture,
        )
        .unwrap();
        assert_eq!(status.msgs_total(), 1);
        assert_eq!(status.ring_drops_total(), 0);

        let tick = *cons.try_pop_ref().expect("tick must be pushed");
        assert_eq!(tick.sym, SYM_BTC);
        assert_eq!(tick.venue, VenueId::Hyperliquid as u8);
        // HK32: venue_seq = the coin row's arrival ordinal (crate docs).
        assert_eq!(tick.venue_seq, 1);
        assert_eq!(tick.bid_px.raw(), 64_437_000_000);
        assert_eq!(tick.ask_px.raw(), 64_438_000_000);
        assert_eq!(tick.bid_qty.raw(), 1_449_100);
        assert_eq!(tick.ask_qty.raw(), 541_000);
        assert!(tick.ts_ns > 0);
        // VT2: the venue stamp rides the slot in full.
        assert_eq!(tick.venue_time_ms, 1_708_622_398_623);
    }

    /// I-3: a burst of non-tick frames past a full rx no longer strands
    /// what follows it until the next readiness edge — one drain reads it
    /// all, the tick behind it included; a backlog past `DRAIN_STEP_CAP`
    /// full-rx steps ends `Capped` (the loop re-polls at once) and the
    /// next drain finishes it.
    #[test]
    fn drive_until_idle_reads_past_a_full_rx_and_caps_a_backlog() {
        let bbo = br#"{"channel":"bbo","data":{"coin":"BTC","time":1708622398623,"bbo":[{"px":"64437.0","sz":"1.4491","n":2},{"px":"64438.0","sz":"0.541","n":3}]}}"#;
        for (fills, first) in [(2, Drained::Idle), (core_net::DRAIN_STEP_CAP as usize, Drained::Capped)] {
            let mut t = TestTransport::with_capacity((fills + 1) * RX_BUF_SIZE);
            let mut d = steady_driver();
            let (mut prod, mut cons) = ring_pair();
            let (mut etx, _erx) = event_ring_pair();
            let status = IngressStatus::new();
            t.inject_server_pongs(fills * RX_BUF_SIZE);
            inject_text(&mut t, bbo);
            for expect in [first, Drained::Idle] {
                assert_eq!(
                    drive_until_idle(
                        &mut t,
                        &mut d,
                        b"h",
                        b"/",
                        &mut prod,
                        &mut etx,
                        core_types::EVENT_LANE_FUNDING | core_types::EVENT_LANE_ASSET_CTX,
                        &status,
                        &mut NullCapture,
                    ),
                    expect
                );
                if expect == Drained::Capped {
                    assert!(cons.try_pop_ref().is_none(), "the tick still waits below the cap");
                }
            }
            assert_eq!(cons.try_pop_ref().expect("the tick behind the burst").sym, SYM_BTC);
            assert_eq!(t.incoming_len(), 0, "every byte was read");
        }
    }

    /// VT2 helper: one `bbo` push for BTC stamped `time = ts_ms`
    /// through the steady driver; returns the tick it produced.
    fn push_bbo_with_time(
        t: &mut TestTransport,
        d: &mut Driver,
        prod: &mut Producer<Tick, TICK_RING_CAP>,
        cons: &mut core_ring::Consumer<Tick, TICK_RING_CAP>,
        status: &IngressStatus,
        ts_ms: u64,
    ) -> Tick {
        let s = format!(
            r#"{{"channel":"bbo","data":{{"coin":"BTC","time":{ts_ms},"bbo":[{{"px":"64437.0","sz":"1.4491","n":2}},{{"px":"64438.0","sz":"0.541","n":3}}]}}}}"#
        );
        inject_text(t, s.as_bytes());
        drive_one(t, d, b"h", b"/", prod, status, &mut NullCapture).unwrap();
        *cons.try_pop_ref().expect("bbo must produce a tick")
    }

    #[test]
    fn bbo_ticks_carry_the_stale_judgement() {
        // VT2: first stamped push = the offset (fresh); a push whose
        // block time is 5 s older is stale at hl 700 ms (flag +
        // counter); a later stamp is fresh again.
        let mut t = TestTransport::with_capacity(8192);
        let mut d = steady_driver();
        let status = IngressStatus::new();
        let (mut prod, mut cons) = ring_pair();
        let t0: u64 = 1_755_216_000_000;

        let fresh = push_bbo_with_time(&mut t, &mut d, &mut prod, &mut cons, &status, t0);
        assert_eq!(fresh.venue_time_ms, t0);
        assert!(!fresh.is_stale());
        assert_eq!(status.stale_ticks_total(), 0);

        let stale = push_bbo_with_time(&mut t, &mut d, &mut prod, &mut cons, &status, t0 - 5_000);
        assert!(stale.is_stale());
        assert_eq!(stale.flags, TICK_FLAG_STALE);
        assert_eq!(status.stale_ticks_total(), 1);
        assert!(status.feed_delay_ema_ms() > 0);

        let again = push_bbo_with_time(&mut t, &mut d, &mut prod, &mut cons, &status, t0 + 10);
        assert!(!again.is_stale());
        assert_eq!(status.stale_ticks_total(), 1);
        assert_eq!(status.ticks_total(), 3);
    }

    #[test]
    fn stale_threshold_override_and_reconnect_reset_apply() {
        let mut t = TestTransport::with_capacity(8192);
        let mut d = steady_driver();
        d.set_stale_after_ms(10_000);
        let status = IngressStatus::new();
        let (mut prod, mut cons) = ring_pair();
        let t0: u64 = 1_755_216_000_000;
        let _ = push_bbo_with_time(&mut t, &mut d, &mut prod, &mut cons, &status, t0);
        let five_s = push_bbo_with_time(&mut t, &mut d, &mut prod, &mut cons, &status, t0 - 5_000);
        assert!(!five_s.is_stale(), "5 s is under a 10 s threshold");
        assert_eq!(status.stale_ticks_total(), 0);

        d.reset_for_reconnect(9);
        // Re-arm the steady shape the helper builds (the reconnect
        // cleared it) — the estimator is what is under test here.
        d.set_state(State::Steady);
        d.subscribed = true;
        let (e, g) = expected_mask(&d.coins);
        d.expected = e;
        d.expected_global = g;
        d.steady_since_ns = now_ns();
        let after = push_bbo_with_time(&mut t, &mut d, &mut prod, &mut cons, &status, t0 - 60_000);
        assert!(!after.is_stale(), "a reconnect starts a fresh offset");
        assert_eq!(after.venue_time_ms, t0 - 60_000);
    }

    /// HK32 rig: a steady driver over the test coins (`BTC` perp, `#330`
    /// outcome leg); `feed` drives one payload and returns its ticks in
    /// ring order.
    struct SeqRig {
        t: TestTransport,
        d: Driver,
        prod: Producer<Tick, TICK_RING_CAP>,
        cons: core_ring::Consumer<Tick, TICK_RING_CAP>,
        status: IngressStatus,
    }

    impl SeqRig {
        fn new() -> Self {
            Self::with_driver(steady_driver())
        }

        fn with_driver(d: Driver) -> Self {
            let (prod, cons) = ring_pair();
            Self {
                t: TestTransport::with_capacity(16 * 1024),
                d,
                prod,
                cons,
                status: IngressStatus::new(),
            }
        }

        fn feed(&mut self, payload: &str) -> Vec<Tick> {
            inject_text(&mut self.t, payload.as_bytes());
            drive_one(
                &mut self.t,
                &mut self.d,
                b"h",
                b"/",
                &mut self.prod,
                &self.status,
                &mut NullCapture,
            )
            .unwrap();
            let mut out = Vec::new();
            while let Some(t) = self.cons.try_pop_ref() {
                out.push(*t);
            }
            out
        }

        /// A reconnect, then the steady shape again.
        fn reconnect(&mut self) {
            self.d.reset_for_reconnect(9);
            self.d.set_state(State::Steady);
            self.d.subscribed = true;
            let (e, g) = expected_mask(&self.d.coins);
            self.d.expected = e;
            self.d.expected_global = g;
            self.d.steady_since_ns = now_ns();
        }
    }

    /// A live-shape `bbo` push for `coin` at block `time` `ms`: touch
    /// `bid` × 1.5 / `ask` × 2.5.
    fn bbo_frame(coin: &str, ms: u64, bid: &str, ask: &str) -> String {
        format!(
            r#"{{"channel":"bbo","data":{{"coin":"{coin}","time":{ms},"bbo":[{{"px":"{bid}","sz":"1.5","n":2}},{{"px":"{ask}","sz":"2.5","n":3}}]}}}}"#
        )
    }

    /// A live-shape `l2Book` snapshot for `coin` at `time` `ms`: touch
    /// `bid` × 64 / `ask` × 69, one level behind each.
    fn l2book_frame(coin: &str, ms: u64, bid: &str, ask: &str) -> String {
        format!(
            r#"{{"channel":"l2Book","data":{{"coin":"{coin}","time":{ms},"levels":[[{{"px":"{bid}","sz":"64.0","n":1}},{{"px":"0.01","sz":"64.0","n":1}}],[{{"px":"{ask}","sz":"69.0","n":1}},{{"px":"0.99","sz":"69.0","n":1}}]]}}}}"#
        )
    }

    /// A live block time (the 2026-10-15 hour).
    const T0: u64 = 1_792_068_605_354;

    /// HK32, the measured case (115 in the 2026-10-15 hour): an outcome
    /// leg's `l2Book` touch right behind its `bbo` in the same block —
    /// both apply and the snapshot's touch is the book's. Old law: one
    /// seq, the snapshot `Stale` (84 of the 115 moved the touch price).
    #[test]
    fn an_outcome_legs_l2book_touch_in_its_bbos_block_applies() {
        let mut r = SeqRig::new();
        let mut book = TopOfBook::empty(SYM_HIP4);
        let b = r.feed(&bbo_frame("#330", T0, "0.21", "0.25098"));
        let l2 = r.feed(&l2book_frame("#330", T0, "0.21", "0.25"));
        assert_eq!(book.apply(&b[0]), ApplyOutcome::Applied);
        assert_eq!(
            book.apply(&l2[0]),
            ApplyOutcome::Applied,
            "same block, later arrival"
        );
        assert_eq!((book.bid_px.raw(), book.ask_px.raw()), (210_000, 250_000));
        assert_eq!(book.ask_qty.raw(), 69_000_000);
        assert_eq!(
            (b[0].venue_seq, l2[0].venue_seq),
            (1, 2),
            "one sequencer per leg"
        );
    }

    /// HK32: two `bbo` pushes for one coin in one millisecond are two
    /// updates — both apply and the second's touch is the book's. Old law:
    /// one seq, the second `Stale`.
    #[test]
    fn same_ms_bbo_pushes_both_apply_and_the_second_is_the_touch() {
        let mut r = SeqRig::new();
        let mut book = TopOfBook::empty(SYM_BTC);
        let a = r.feed(&bbo_frame("BTC", T0, "64437.0", "64438.0"));
        let b = r.feed(&bbo_frame("BTC", T0, "64437.5", "64438.0"));
        assert_eq!(book.apply(&a[0]), ApplyOutcome::Applied);
        assert_eq!(
            book.apply(&b[0]),
            ApplyOutcome::Applied,
            "same ms, later arrival"
        );
        assert_eq!(book.bid_px.raw(), 64_437_500_000);
        assert_eq!(book.stale_drops(), 0);
    }

    /// HK32: a tick OLDER than its coin's newest carries 0 — `Stale` at
    /// every book, one that missed the newest tick included — takes no
    /// ordinal and is counted on `seq_regressions_total`; an outcome
    /// leg's `l2Book` touch older than its `bbo` is not published at all
    /// (`late_book_touches`). Old law: the
    /// low-32-bit stamp, so a book that missed the newest applied the
    /// older touch, and nothing was counted.
    #[test]
    fn an_older_tick_is_stale_at_every_book_counted_and_the_ordinal_holds() {
        let mut r = SeqRig::new();
        let mut book = TopOfBook::empty(SYM_BTC);
        // Never sees the newest tick (a ring drop, a late slot claim).
        let mut missed = TopOfBook::empty(SYM_BTC);
        let newest = r.feed(&bbo_frame("BTC", T0 + 5, "64437.0", "64438.0"));
        let older = r.feed(&bbo_frame("BTC", T0, "64400.0", "64500.0"));
        let next = r.feed(&bbo_frame("BTC", T0 + 5, "64437.5", "64438.0"));
        assert_eq!(book.apply(&newest[0]), ApplyOutcome::Applied);
        assert_eq!(book.apply(&older[0]), ApplyOutcome::Stale);
        assert_eq!(missed.apply(&older[0]), ApplyOutcome::Stale);
        assert!(!missed.has_quotes());
        assert_eq!(
            book.apply(&next[0]),
            ApplyOutcome::Applied,
            "same ms as the newest"
        );
        assert_eq!(book.bid_px.raw(), 64_437_500_000);
        assert_eq!(book.gaps(), 0, "the older tick took no ordinal");
        assert_eq!(r.status.seq_regressions_total(), 1);
        let b = r.feed(&bbo_frame("#330", T0 + 5, "0.4", "0.6"));
        // FASTBOOK: a book push behind the leg's newer `bbo` publishes no
        // tick at all — consumers that read no ordinal never see it.
        let l2 = r.feed(&l2book_frame("#330", T0, "0.4", "0.5"));
        assert_eq!((b[0].venue_seq, l2.len()), (1, 0));
        assert_eq!(r.status.seq_regressions_total(), 1);
        assert_eq!(r.d.roll_status.late_book_touches(), 1);
        let l2 = r.feed(&l2book_frame("#330", T0 + 5, "0.4", "0.5"));
        assert_eq!(l2[0].venue_seq, 2, "the same block's book still wins it");
        assert_eq!(r.d.roll_status.late_book_touches(), 1);
    }

    /// HK32: each coin counts from 1 on its own, and a one-sided outcome
    /// `bbo` (dropped by policy, BIN15 O8) takes no ordinal. Old law: every
    /// tick carried its stamp's low 32 bits.
    #[test]
    fn interleaved_coins_keep_independent_ordinals_from_1() {
        let mut r = SeqRig::new();
        let mut seqs = Vec::new();
        for frame in [
            bbo_frame("BTC", T0, "64437.0", "64438.0"),
            bbo_frame("#330", T0, "0.4", "0.6"),
            bbo_frame("BTC", T0, "64437.5", "64438.0"),
            r##"{"channel":"bbo","data":{"coin":"#330","time":1792068605355,"bbo":[{"px":"0.5","sz":"64.0","n":1},null]}}"##.to_owned(),
            l2book_frame("#330", T0 + 1, "0.4", "0.5"),
            bbo_frame("BTC", T0 + 1, "64437.0", "64438.0"),
        ] {
            seqs.extend(r.feed(&frame).iter().map(|t| (t.sym, t.venue_seq)));
        }
        assert_eq!(
            seqs,
            [
                (SYM_BTC, 1),
                (SYM_HIP4, 1),
                (SYM_BTC, 2),
                (SYM_HIP4, 2),
                (SYM_BTC, 3)
            ]
        );
        assert_eq!(r.d.roll_status.outcome_bbo_one_sided(), 1);
    }

    /// HK32: a reconnect keeps the ordinal — the first push of the new
    /// connection in the same ms as the last one of the old applies (3
    /// after 1, 2) and the stream goes on from it, dense. Old law: that
    /// push was `Stale`.
    #[test]
    fn the_ordinal_stays_monotone_across_a_reconnect() {
        let mut r = SeqRig::new();
        let mut book = TopOfBook::empty(SYM_BTC);
        let mut ticks = r.feed(&bbo_frame("BTC", T0, "64437.0", "64438.0"));
        ticks.extend(r.feed(&bbo_frame("BTC", T0, "64437.5", "64438.0")));
        r.reconnect();
        ticks.extend(r.feed(&bbo_frame("BTC", T0, "64438.0", "64439.0")));
        ticks.extend(r.feed(&bbo_frame("BTC", T0 + 1, "64438.0", "64440.0")));
        for t in &ticks {
            assert_eq!(book.apply(t), ApplyOutcome::Applied);
        }
        let seqs: Vec<u32> = ticks.iter().map(|t| t.venue_seq).collect();
        assert_eq!(seqs, [1, 2, 3, 4]);
        assert_eq!(book.ask_px.raw(), 64_440_000_000);
        assert_eq!(book.gaps(), 0, "dense: no tick lost");
    }

    /// HK32: one far-future stamp poisons its coin's clock — later normal
    /// ticks are older, take 0, are `Stale` and COUNTED (the stuck coin
    /// shows); the other coin's clock is its own; a reconnect clears the
    /// clock and keeps the ordinal. Old law: nothing counted, and no
    /// reconnect could clear it.
    #[test]
    fn a_far_future_stamp_is_counted_until_a_reconnect_clears_it() {
        let mut r = SeqRig::new();
        let mut book = TopOfBook::empty(SYM_BTC);
        let mut ticks = r.feed(&bbo_frame("BTC", T0, "64437.0", "64438.0"));
        ticks.extend(r.feed(&bbo_frame("BTC", T0 + 86_400_000, "64437.0", "64438.0")));
        for ms in [T0 + 1, T0 + 2] {
            ticks.extend(r.feed(&bbo_frame("BTC", ms, "64437.5", "64438.0")));
        }
        assert_eq!(r.status.seq_regressions_total(), 2);
        assert_eq!(
            r.feed(&bbo_frame("#330", T0 + 3, "0.4", "0.6"))[0].venue_seq,
            1
        );
        assert_eq!(r.status.seq_regressions_total(), 2);
        r.reconnect();
        ticks.extend(r.feed(&bbo_frame("BTC", T0 + 4, "64438.0", "64439.0")));
        let seqs: Vec<u32> = ticks.iter().map(|t| t.venue_seq).collect();
        assert_eq!(seqs, [1, 2, 0, 0, 3]);
        let outcomes: Vec<ApplyOutcome> = ticks.iter().map(|t| book.apply(t)).collect();
        assert_eq!(
            outcomes,
            [
                ApplyOutcome::Applied,
                ApplyOutcome::Applied,
                ApplyOutcome::Stale,
                ApplyOutcome::Stale,
                ApplyOutcome::Applied
            ]
        );
        assert_eq!(book.bid_px.raw(), 64_438_000_000);
        assert_eq!(r.status.seq_regressions_total(), 2);
    }

    /// HK32: a mid-session roll rebinds the leg's row to the successor coin
    /// under the SAME `SymbolId` (`rebind_outcome`), and the row keeps its
    /// sequencer — the successor's first tick takes the next ordinal and
    /// applies; the book never sees the ordinal fall or restart.
    #[test]
    fn a_mid_session_roll_keeps_the_rows_ordinal() {
        let t0 = now_ns();
        let mut d = family_driver(WallAnchor::new(t0, spec_2649().expiry_ns - 1_000));
        d.set_state(State::Steady);
        d.subscribed = true;
        let (e, g) = expected_mask(&d.coins);
        d.expected = e;
        d.expected_global = g;
        d.steady_since_ns = t0;
        let mut r = SeqRig::with_driver(d);
        let yes = crate::family::rolling_sym(0, 0);
        let mut book = TopOfBook::empty(yes);
        let before = r.feed(&bbo_frame("#26490", T0, "0.4", "0.6"));
        let (mut etx, _erx) = event_ring_pair();
        perform_roll(
            &mut r.d,
            0,
            &spec_2650(),
            false,
            &mut etx,
            core_types::event_lane_bit(ChannelId::InstrumentRoll),
            &r.status,
            &mut NullCapture,
        )
        .unwrap();
        let after = r.feed(&bbo_frame("#26500", T0 + 1, "0.5", "0.6"));
        assert_eq!((before[0].sym, after[0].sym), (yes, yes), "one SymbolId");
        assert_eq!((before[0].venue_seq, after[0].venue_seq), (1, 2));
        assert_eq!(book.apply(&before[0]), ApplyOutcome::Applied);
        assert_eq!(book.apply(&after[0]), ApplyOutcome::Applied);
        assert_eq!(book.bid_px.raw(), 500_000);
    }

    /// HK32: no wrap — across the low-32-bit ms boundary (next at
    /// 2026-11-21 21:25:29.728Z) the stream keeps applying. Old law: the
    /// seq fell from `u32::MAX` to 0 and every later tick was `Stale`
    /// until a restart.
    #[test]
    fn the_low_32_bit_ms_boundary_does_not_wrap_the_ordinal() {
        const WRAP: u64 = 418 << 32; // 1 795 296 329 728 ms
        let mut r = SeqRig::new();
        let mut book = TopOfBook::empty(SYM_BTC);
        let mut seqs = Vec::new();
        for ms in [WRAP - 1, WRAP, WRAP + 1] {
            let t = r.feed(&bbo_frame("BTC", ms, "64437.0", "64438.0"));
            assert_eq!(book.apply(&t[0]), ApplyOutcome::Applied, "{ms}");
            seqs.push(t[0].venue_seq);
        }
        assert_eq!(seqs, [1, 2, 3]);
    }

    /// WS10-B for outcome legs (2026-09-19): an outcome coin's `l2Book`
    /// push writes its top-K into the depth capture ONLY when the top-K
    /// changed (the venue re-sends the book on a 5.3 s timer). XMM XH1:
    /// a perp's `l2Book` now writes its top-K under the same change gate
    /// (the queue-ahead research tape, plan §6) — per coin, so the perp
    /// never disturbs the outcome slot; a malformed level row behind a
    /// valid header is counted and not half-captured.
    #[test]
    fn l2book_depth_is_captured_on_change_only_for_outcomes_and_perps() {
        let mut t = TestTransport::with_capacity(16384);
        let mut d = steady_driver();
        let status = IngressStatus::new();
        let (mut prod, mut cons) = ring_pair();
        let mut cap = CountingCapture::default();
        const SNAP_A: &[u8] = br##"{"channel":"l2Book","data":{"coin":"#330","time":1789252941096,"levels":[[{"px":"0.5","sz":"64.0","n":1},{"px":"0.49","sz":"64.0","n":1}],[{"px":"0.69","sz":"69.0","n":1},{"px":"0.7","sz":"69.0","n":1}]]}}"##;
        const SNAP_A2: &[u8] = br##"{"channel":"l2Book","data":{"coin":"#330","time":1789252946400,"levels":[[{"px":"0.5","sz":"64.0","n":1},{"px":"0.49","sz":"64.0","n":1}],[{"px":"0.69","sz":"69.0","n":1},{"px":"0.7","sz":"69.0","n":1}]]}}"##;
        const SNAP_B: &[u8] = br##"{"channel":"l2Book","data":{"coin":"#330","time":1789252951700,"levels":[[{"px":"0.5","sz":"64.0","n":1},{"px":"0.48","sz":"10.0","n":1}],[{"px":"0.69","sz":"69.0","n":1},{"px":"0.7","sz":"69.0","n":1}]]}}"##;
        const PERP: &[u8] = br#"{"channel":"l2Book","data":{"coin":"BTC","time":1789252941097,"levels":[[{"px":"1.0","sz":"1.0","n":1}],[{"px":"2.0","sz":"1.0","n":1}]]}}"#;

        inject_text(&mut t, SNAP_A);
        drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut cap).unwrap();
        assert_eq!(cap.depths, 1, "the first snapshot is a change from nothing");
        let snap = cap.last_depth.as_ref().expect("captured");
        assert_eq!(snap.sym, SYM_HIP4);
        assert_eq!(snap.venue, VenueId::Hyperliquid as u8);
        assert_eq!(snap.bids[1], DepthLevel { px_1e6: 490_000, qty_1e6: 64_000_000 });
        assert_eq!(snap.asks[1], DepthLevel { px_1e6: 700_000, qty_1e6: 69_000_000 });
        assert_eq!(snap.bids[2], DepthLevel::EMPTY);
        assert!(cons.try_pop_ref().is_some(), "the touch tick still flows");

        // The same book 5.3 s later: a new venue time, nothing moved —
        // no depth row.
        inject_text(&mut t, SNAP_A2);
        drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut cap).unwrap();
        assert_eq!(cap.depths, 1, "an unchanged top-K writes nothing");

        // The second bid level moved: one more row.
        inject_text(&mut t, SNAP_B);
        drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut cap).unwrap();
        assert_eq!(cap.depths, 2);
        assert_eq!(
            cap.last_depth.as_ref().expect("captured").bids[1],
            DepthLevel { px_1e6: 480_000, qty_1e6: 10_000_000 }
        );

        // XMM XH1: a perp's l2Book writes its top-K too — its first
        // snapshot is a change from nothing — and no touch tick (a
        // perp's touch rides `bbo`). The outcome books above each left a
        // touch tick; drain them so the ring holds only what PERP adds.
        while cons.try_pop_ref().is_some() {}
        inject_text(&mut t, PERP);
        drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut cap).unwrap();
        assert_eq!(cap.depths, 3, "a perp's first snapshot is a change");
        let snap = cap.last_depth.as_ref().expect("captured");
        assert_eq!(snap.sym, SYM_BTC);
        assert_eq!(snap.bids[0], DepthLevel { px_1e6: 1_000_000, qty_1e6: 1_000_000 });
        assert_eq!(snap.asks[0], DepthLevel { px_1e6: 2_000_000, qty_1e6: 1_000_000 });
        assert!(cons.try_pop_ref().is_none(), "a perp's l2Book is not a touch");
        // The same perp book again: the gate holds for perps too.
        inject_text(&mut t, PERP);
        drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut cap).unwrap();
        assert_eq!(cap.depths, 3, "an unchanged perp top-K writes nothing");

        // Back to book A: a change again, and the gate is per coin —
        // the perp in between did not disturb the outcome slot.
        inject_text(&mut t, SNAP_A);
        drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut cap).unwrap();
        assert_eq!(cap.depths, 4);
        assert_eq!(status.parse_errors_total(), 0);
        while cons.try_pop_ref().is_some() {}
    }

    /// XMM XH1: with a trade lane attached every parsed `trades` row is
    /// pushed to the engine as the capture row's lossless twin (size
    /// positive, direction in `aggressor`), AFTER the capture; a full
    /// lane drops the print — still captured — and counts it. Without a
    /// lane (every driver before XH1) nothing is pushed or counted.
    #[test]
    fn trades_reach_the_trade_lane_and_a_full_lane_counts_its_drops() {
        let mut t = TestTransport::with_capacity(16384);
        let mut d = steady_driver();
        let status = IngressStatus::new();
        let (mut prod, _cons) = ring_pair();
        let mut cap = CountingCapture::default();
        const TRADES: &[u8] = br#"{"channel":"trades","data":[{"coin":"BTC","side":"A","px":"64437.5","sz":"0.25","hash":"0x1","time":1789252941000,"tid":71},{"coin":"BTC","side":"B","px":"64438.0","sz":"1.5","hash":"0x2","time":1789252941001,"tid":72}]}"#;

        // No lane: captured, nothing pushed, nothing counted.
        inject_text(&mut t, TRADES);
        drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut cap).unwrap();
        assert_eq!(cap.events, 2);
        assert_eq!(status.trade_ring_drops_total(), 0);

        let (tp, mut tc) = Ring::<TradePrint, TRADE_RING_SIZE>::new().split();
        d.set_trade_lane(tp);
        inject_text(&mut t, TRADES);
        drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut cap).unwrap();
        assert_eq!(cap.events, 4, "captured exactly as before");
        let a = *tc.try_pop_ref().expect("the sell print");
        assert_eq!(
            (a.sym, a.tid, a.px_1e6, a.qty_1e6, a.aggressor, a.venue_time_ms),
            (SYM_BTC, 71, 64_437_500_000, 250_000, TRADE_AGGRESSOR_SELL, 1_789_252_941_000)
        );
        assert_eq!(a.venue, VenueId::Hyperliquid as u8);
        let b = *tc.try_pop_ref().expect("the buy print");
        assert_eq!((b.tid, b.qty_1e6, b.aggressor), (72, 1_500_000, TRADE_AGGRESSOR_BUY));
        assert!(tc.try_pop_ref().is_none());

        // A full lane: the prints are dropped, counted, still captured.
        let (tp, _tc_full) = Ring::<TradePrint, TRADE_RING_SIZE>::new().split();
        d.set_trade_lane(tp);
        let filler = a;
        let mut pushed = 0usize;
        while d.trade_tx.as_mut().expect("attached").try_push_ref(&filler) {
            pushed += 1;
        }
        assert_eq!(pushed, TRADE_RING_SIZE);
        inject_text(&mut t, TRADES);
        drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut cap).unwrap();
        assert_eq!(status.trade_ring_drops_total(), 2);
        assert_eq!(cap.events, 6, "a dropped print is still on the tape");
        assert_eq!(status.ring_drops_total(), 0, "tick loss is a different number");
    }

    // ── PVM B'1: the pine slot's Trade route (impl-Bp §7.1) ──────────

    const B1_TRADES: &[u8] = br#"{"channel":"trades","data":[{"coin":"BTC","side":"A","px":"64437.5","sz":"0.25","hash":"0x1","time":1789252941000,"tid":71},{"coin":"BTC","side":"B","px":"64438.0","sz":"1.5","hash":"0x2","time":1789252941001,"tid":72}]}"#;
    static B1_ROUTE: [SymbolId; 1] = [SYM_BTC];
    static B1_OTHER: [SymbolId; 1] = [SYM_BTC + 1];

    /// Capture double: records every event and the event lane's depth at
    /// the moment the capture saw it (capture-first ⇒ 0 for a fresh lane).
    struct B1Cap<'c> {
        rows: Vec<(ChannelEvent, usize)>,
        lane: &'c core_ring::Consumer<ChannelEvent, EVENT_RING_SIZE>,
    }
    impl core_types::Capture for B1Cap<'_> {
        fn event(&mut self, e: &ChannelEvent) {
            self.rows.push((*e, self.lane.len()));
        }
    }

    fn b1_key(e: &ChannelEvent) -> (u64, u8, u8, u32, u64, u64, i64, i64) {
        (
            e.ts_ns,
            e.venue,
            e.channel,
            e.sym,
            e.venue_seq,
            e.venue_time_ms,
            e.v0,
            e.v1,
        )
    }

    fn b1_scan(
        route: &'static [SymbolId],
        mask: u16,
        tx: &mut Producer<ChannelEvent, EVENT_RING_SIZE>,
        cap: &mut B1Cap<'_>,
        status: &IngressStatus,
    ) -> TradeScan {
        let mut lane = TradeLane {
            tx,
            mask,
            route,
            status,
        };
        scan_trades(B1_TRADES, SYM_BTC, cap, None, status, &mut lane)
    }

    #[test]
    fn hl_trade_route_off_pushes_nothing_and_counts_nothing() {
        let (mut tx, rx) = Ring::<ChannelEvent, EVENT_RING_SIZE>::new().split();
        let status = IngressStatus::new();
        let mut cap = B1Cap {
            rows: Vec::new(),
            lane: &rx,
        };
        let funding = core_types::EVENT_LANE_FUNDING | core_types::EVENT_LANE_ASSET_CTX;
        // Bit clear, route set.
        b1_scan(&B1_ROUTE, funding, &mut tx, &mut cap, &status);
        // Bit set, route empty.
        b1_scan(&[], funding | EVENT_LANE_TRADE, &mut tx, &mut cap, &status);
        assert_eq!(cap.rows.len(), 4, "captured exactly as before");
        assert_eq!(rx.len(), 0);
        assert_eq!(status.trade_shed_total(), 0);
    }

    #[test]
    fn hl_routed_trade_is_captured_first_and_byte_identical() {
        let (mut tx, mut rx) = Ring::<ChannelEvent, EVENT_RING_SIZE>::new().split();
        let status = IngressStatus::new();
        let rows = {
            let mut cap = B1Cap {
                rows: Vec::new(),
                lane: &rx,
            };
            let scan = b1_scan(&B1_ROUTE, EVENT_LANE_TRADE, &mut tx, &mut cap, &status);
            assert_eq!(scan.rows_parsed, 2);
            cap.rows
        };
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].1, 0, "row 1 captured before its push");
        assert_eq!(rows[1].1, 1, "row 2 captured before its push");
        for (row, _) in &rows {
            let got = *rx.try_pop_ref().expect("routed print");
            assert_eq!(b1_key(&got), b1_key(row));
        }
        assert!(rx.try_pop_ref().is_none());
        assert_eq!(status.trade_shed_total(), 0);
    }

    #[test]
    fn hl_unrouted_symbol_prints_are_never_pushed() {
        let (mut tx, rx) = Ring::<ChannelEvent, EVENT_RING_SIZE>::new().split();
        let status = IngressStatus::new();
        let mut cap = B1Cap {
            rows: Vec::new(),
            lane: &rx,
        };
        b1_scan(&B1_OTHER, EVENT_LANE_TRADE, &mut tx, &mut cap, &status);
        assert_eq!(cap.rows.len(), 2);
        assert_eq!(rx.len(), 0);
        assert_eq!(status.trade_shed_total(), 0);
    }

    #[test]
    fn hl_trade_burst_never_costs_a_funding_push() {
        let (mut tx, rx) = Ring::<ChannelEvent, EVENT_RING_SIZE>::new().split();
        let status = IngressStatus::new();
        let mut cap = B1Cap {
            rows: Vec::new(),
            lane: &rx,
        };
        // A burst far past the ring: 600 pushes × 2 prints.
        for _ in 0..600 {
            b1_scan(&B1_ROUTE, EVENT_LANE_TRADE, &mut tx, &mut cap, &status);
        }
        assert_eq!(rx.len(), EVENT_RING_SIZE - EVENT_TRADE_RESERVE);
        let funding = ChannelEvent::new(
            1,
            VenueId::Hyperliquid,
            ChannelId::AssetCtx,
            SYM_BTC,
            0,
            0,
            1,
            1,
        );
        for _ in 0..EVENT_TRADE_RESERVE {
            assert!(
                tx.try_push_ref(&funding),
                "the reserve holds every non-Trade push"
            );
        }
    }

    #[test]
    fn hl_every_shed_print_is_counted_once() {
        let (mut tx, rx) = Ring::<ChannelEvent, EVENT_RING_SIZE>::new().split();
        let status = IngressStatus::new();
        let mut cap = B1Cap {
            rows: Vec::new(),
            lane: &rx,
        };
        let pushes = (EVENT_RING_SIZE - EVENT_TRADE_RESERVE) / 2 + 5;
        for _ in 0..pushes {
            b1_scan(&B1_ROUTE, EVENT_LANE_TRADE, &mut tx, &mut cap, &status);
        }
        let offered = (pushes * 2) as u64;
        assert_eq!(status.trade_shed_total(), offered - rx.len() as u64);
        assert_eq!(status.trade_shed_total(), 10);
        assert_eq!(
            cap.rows.len() as u64,
            offered,
            "a shed print is still captured"
        );
        assert_eq!(status.event_ring_drops_total(), 0);
    }

    #[test]
    fn hip4_coin_bbo_roundtrips_to_tick() {
        let mut t = TestTransport::with_capacity(8192);
        let mut d = steady_driver();
        let status = IngressStatus::new();
        let (mut prod, mut cons) = ring_pair();

        inject_text(
            &mut t,
            br##"{"channel":"bbo","data":{"coin":"#330","time":1723600000001,"bbo":[{"px":"0.4","sz":"100.0","n":1},{"px":"0.6","sz":"50.0","n":1}]}}"##,
        );
        drive_one(
            &mut t,
            &mut d,
            b"h",
            b"/",
            &mut prod,
            &status,
            &mut NullCapture,
        )
        .unwrap();
        let tick = *cons
            .try_pop_ref()
            .expect("HIP-4 tick must flow the same path");
        assert_eq!(tick.sym, SYM_HIP4);
        assert_eq!(tick.venue, VenueId::Hyperliquid as u8);
        assert_eq!(tick.bid_px.raw(), 400_000);
        assert_eq!(tick.ask_px.raw(), 600_000);
    }

    /// HK1: a roll's `unsubscribe` echoes are answers, not rejections.
    /// Before, each counted one `parse_errors_total` and was tapped as a
    /// reject — six a roll, every 15 minutes per family. A
    /// `subscriptionResponse` naming no channel we know is still one.
    #[test]
    fn a_rolls_unsubscribe_echoes_are_counted_not_rejected() {
        let mut t = TestTransport::with_capacity(8192);
        let mut d = verified_driver();
        let status = IngressStatus::new();
        let (mut prod, mut cons) = ring_pair();
        let mut cap = CountingCapture::default();
        inject_text(
            &mut t,
            br##"{"channel":"subscriptionResponse","data":{"method":"unsubscribe","subscription":{"type":"bbo","coin":"#330"}}}"##,
        );
        inject_text(
            &mut t,
            br##"{"channel":"subscriptionResponse","data":{"method":"unsubscribe","subscription":{"type":"l2Book","coin":"#330"}}}"##,
        );
        inject_text(
            &mut t,
            br##"{"channel":"subscriptionResponse","data":{"method":"unsubscribe","subscription":{"type":"trades","coin":"#330"}}}"##,
        );
        drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut cap).unwrap();
        assert_eq!(d.roll_status.unsub_acks(), 3);
        assert_eq!(status.parse_errors_total(), 0);
        assert_eq!(status.msgs_total(), 3);
        assert_eq!(status.ticks_total(), 0);
        assert_eq!(cap.rejects, 0, "an answer is never tapped as a reject");
        assert!(cons.try_pop_ref().is_none());

        inject_text(
            &mut t,
            br#"{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"candle","coin":"BTC"}}}"#,
        );
        drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut cap).unwrap();
        assert_eq!(status.parse_errors_total(), 1, "an unknown channel is still a rejection");
        assert_eq!(cap.rejects, 1);
        assert_eq!(d.roll_status.unsub_acks(), 3);
    }

    /// HK37: a fresh HIP-4 leg's empty `trades` snapshot is venue data,
    /// not a rejection. The venue answers a `trades` subscribe to a leg
    /// that has not printed with `{"channel":"trades","data":[]}` — no
    /// coin, so the lookup failed and the catch-all counted it: the
    /// 16 records of the 2026-10-16 reject tap (4 at boot, then every
    /// roll) were all these 30 bytes, ~21 an hour. Now: a message and
    /// its own count; no parse error, no reject tap, no tick, no print.
    #[test]
    fn an_empty_trades_snapshot_is_counted_not_rejected() {
        let mut t = TestTransport::with_capacity(8192);
        let mut d = verified_driver();
        let status = IngressStatus::new();
        let (mut prod, mut cons) = ring_pair();
        let (tp, mut tc) = Ring::<TradePrint, TRADE_RING_SIZE>::new().split();
        d.set_trade_lane(tp);
        let mut cap = CountingCapture::default();
        // The tap's payload, verbatim, as many times as the tap held it.
        const SNAP: &[u8] = br#"{"channel":"trades","data":[]}"#;
        assert_eq!(SNAP.len(), 30);
        let mut i = 0;
        while i < 16 {
            inject_text(&mut t, SNAP);
            i += 1;
        }
        drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut cap).unwrap();
        assert_eq!(d.roll_status.trades_empty(), 16);
        assert_eq!(status.parse_errors_total(), 0);
        assert_eq!(status.msgs_total(), 16);
        assert_eq!(status.ticks_total(), 0);
        assert_eq!(cap.rejects, 0, "venue data is never tapped as a reject");
        assert_eq!(cap.raw_frames, 16, "still tapped raw, like every frame");
        assert_eq!((cap.ticks, cap.events), (0, 0));
        assert!(cons.try_pop_ref().is_none());
        assert!(tc.try_pop_ref().is_none());

        // JSON whitespace in the array is the same snapshot.
        inject_text(&mut t, br#"{"channel":"trades","data": [ ]}"#);
        drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut cap).unwrap();
        assert_eq!(d.roll_status.trades_empty(), 17);
        assert_eq!(status.parse_errors_total(), 0);
        assert_eq!(status.msgs_total(), 17);

        // Still rejections, each tapped: a broken array, a row for a
        // coin we never configured, an empty array on another channel.
        inject_text(&mut t, br#"{"channel":"trades","data":[}"#);
        inject_text(
            &mut t,
            br#"{"channel":"trades","data":[{"coin":"UNKNOWN","side":"B","px":"1","sz":"1","hash":"0x1","time":1,"tid":1}]}"#,
        );
        inject_text(&mut t, br#"{"channel":"bbo","data":[]}"#);
        drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut cap).unwrap();
        assert_eq!(status.parse_errors_total(), 3);
        assert_eq!(cap.rejects, 3);
        assert_eq!(d.roll_status.trades_empty(), 17);
        assert_eq!(status.msgs_total(), 17);
        assert!(cons.try_pop_ref().is_none());
        assert!(tc.try_pop_ref().is_none());

        // A real push on a configured coin is untouched: its rows, its
        // prints, no new snapshot count.
        inject_text(
            &mut t,
            br#"{"channel":"trades","data":[{"coin":"BTC","side":"B","px":"1.0","sz":"1.0","hash":"0x1","time":1000,"tid":1},{"coin":"BTC","side":"A","px":"1.1","sz":"2.0","hash":"0x2","time":1001,"tid":2}]}"#,
        );
        drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut cap).unwrap();
        assert_eq!(status.msgs_total(), 19, "both rows counted");
        assert_eq!(status.parse_errors_total(), 3);
        assert_eq!(d.roll_status.trades_empty(), 17);
        assert_eq!(tc.try_pop_ref().expect("first print").tid, 1);
        assert_eq!(tc.try_pop_ref().expect("second print").tid, 2);
        assert!(tc.try_pop_ref().is_none());
    }

    /// BIN15 O8: a HIP-4 outcome leg's touch comes from `l2Book`,
    /// because the venue publishes its `bbo` ONE-SIDED.
    ///
    /// The payloads are the live 2026-09-12 probe of `#27760`, retyped
    /// onto this driver's `#330`: `bbo` carried
    /// `[{"px":"0.5",...}, null]` while `l2Book` on the same coin in
    /// the same second had six asks, best `0.69`. Before this every
    /// outcome tick pinned `ask = 0`, so `Touch::actionable` was false
    /// on every reprice and bin15 skipped 2,938 times in 27 minutes
    /// without submitting a single order. The drop is counted on its
    /// own, never as a parse error (2026-09-26).
    #[test]
    fn a_one_sided_outcome_bbo_is_dropped_and_l2book_carries_the_touch() {
        let mut t = TestTransport::with_capacity(8192);
        let mut d = verified_driver();
        let status = IngressStatus::new();
        let (mut prod, mut cons) = ring_pair();

        // (1) The venue's one-sided bbo must NOT reach the ring: a
        // touch with `ask = 0` is worse than no touch at all.
        inject_text(
            &mut t,
            br##"{"channel":"bbo","data":{"coin":"#330","time":1789252917210,"bbo":[{"px":"0.5","sz":"64.0","n":1},null]}}"##,
        );
        let mut cap = CountingCapture::default();
        drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut cap).unwrap();
        assert!(
            cons.try_pop_ref().is_none(),
            "a one-sided outcome touch must never reach the ring"
        );
        // …and it is a well-formed frame dropped by policy, not a
        // rejection: its own counter, no parse error, no reject tap —
        // and no tick either, which would keep the last-tick age fresh
        // and reset the backoff on frames the lane throws away.
        assert_eq!(d.roll_status.outcome_bbo_one_sided(), 1);
        assert_eq!(status.parse_errors_total(), 0);
        assert_eq!(status.msgs_total(), 1);
        assert_eq!(status.ticks_total(), 0);
        assert_eq!(cap.ticks, 0);
        assert_eq!(cap.rejects, 0, "a policy drop is never tapped as a reject");
        assert_eq!(cap.raw_frames, 1, "still tapped raw, like every frame");

        // A bbo with BOTH sides null is no drop but a parse failure: one
        // rejection, one reject tap, the O8 count untouched.
        inject_text(
            &mut t,
            br##"{"channel":"bbo","data":{"coin":"#330","time":1789252917211,"bbo":[null,null]}}"##,
        );
        drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut cap).unwrap();
        assert_eq!(status.parse_errors_total(), 1);
        assert_eq!(cap.rejects, 1);
        assert_eq!(d.roll_status.outcome_bbo_one_sided(), 1);
        assert!(cons.try_pop_ref().is_none());

        // (2) The l2Book snapshot carries the real two-sided touch.
        inject_text(
            &mut t,
            br##"{"channel":"l2Book","data":{"coin":"#330","time":1789252941096,"levels":[[{"px":"0.5","sz":"64.0","n":1},{"px":"0.49","sz":"64.0","n":1}],[{"px":"0.69","sz":"69.0","n":1},{"px":"0.7","sz":"69.0","n":1}]]}}"##,
        );
        drive_one(
            &mut t,
            &mut d,
            b"h",
            b"/",
            &mut prod,
            &status,
            &mut NullCapture,
        )
        .unwrap();
        let tick = *cons
            .try_pop_ref()
            .expect("l2Book must yield the outcome touch");
        assert_eq!(tick.sym, SYM_HIP4);
        assert_eq!(tick.bid_px.raw(), 500_000);
        assert_eq!(tick.ask_px.raw(), 690_000, "the ask the bbo dropped");
        assert_eq!(tick.bid_qty.raw(), 64_000_000);
        assert_eq!(tick.ask_qty.raw(), 69_000_000);

        // (3) A PERP's l2Book must not produce a tick — bbo stays its
        // sole source, so no existing venue number moves.
        inject_text(
            &mut t,
            br#"{"channel":"l2Book","data":{"coin":"BTC","time":1789252941097,"levels":[[{"px":"1.0","sz":"1.0","n":1}],[{"px":"2.0","sz":"1.0","n":1}]]}}"#,
        );
        drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut NullCapture).unwrap();
        assert!(
            cons.try_pop_ref().is_none(),
            "a perp's touch still comes from bbo alone"
        );

        // (4) A TWO-SIDED outcome bbo is still a tick: the drop is a
        // condition on the frame, not a blanket rule, so the faster
        // source resumes the moment the venue publishes both sides.
        inject_text(
            &mut t,
            br##"{"channel":"bbo","data":{"coin":"#330","time":1789252950000,"bbo":[{"px":"0.51","sz":"10.0","n":1},{"px":"0.68","sz":"11.0","n":1}]}}"##,
        );
        drive_one(
            &mut t,
            &mut d,
            b"h",
            b"/",
            &mut prod,
            &status,
            &mut NullCapture,
        )
        .unwrap();
        let tick = *cons
            .try_pop_ref()
            .expect("a two-sided outcome bbo is still a tick");
        assert_eq!(tick.bid_px.raw(), 510_000);
        assert_eq!(tick.ask_px.raw(), 680_000);
        assert_eq!(
            d.roll_status.outcome_bbo_one_sided(),
            1,
            "only the one-sided push was counted as dropped"
        );
    }

    #[test]
    fn l2book_push_feeds_staleness_monitor() {
        let mut t = TestTransport::with_capacity(8192);
        let mut d = verified_driver();
        let status = IngressStatus::new();
        let (mut prod, _cons) = ring_pair();

        // Deterministic baselines: both coins armed exactly one
        // budget in the past, so an un-refreshed coin is stale at
        // `t0 + 2` while a drive-refreshed one is fresh.
        let t0 = now_ns();
        d.staleness = HlStaleness::new(crate::HL_STALENESS_BUDGET_NS);
        d.staleness
            .arm(t0.saturating_sub(crate::HL_STALENESS_BUDGET_NS), &d.coins);

        inject_text(
            &mut t,
            br#"{"channel":"l2Book","data":{"coin":"BTC","time":1677700000000,"levels":[[{"px":"1.0","sz":"1.0","n":1}],[{"px":"2.0","sz":"1.0","n":1}]]}}"#,
        );
        drive_one(
            &mut t,
            &mut d,
            b"h",
            b"/",
            &mut prod,
            &status,
            &mut NullCapture,
        )
        .unwrap();
        assert_eq!(status.msgs_total(), 1);
        // Coin 0 was refreshed by the drive at ~t0; coin 1 (#330)
        // still sits on the aged baseline — it is the stale one.
        assert_eq!(d.staleness.first_stale(t0 + 2), Some(1));
    }

    #[test]
    fn trades_multi_row_push_counts_each_row() {
        let mut t = TestTransport::with_capacity(8192);
        let mut d = steady_driver();
        let status = IngressStatus::new();
        let (mut prod, _cons) = ring_pair();

        inject_text(
            &mut t,
            br#"{"channel":"trades","data":[{"coin":"BTC","side":"B","px":"1.0","sz":"1.0","hash":"0x1","time":1000,"tid":1},{"coin":"BTC","side":"A","px":"1.1","sz":"2.0","hash":"0x2","time":1001,"tid":2}]}"#,
        );
        drive_one(
            &mut t,
            &mut d,
            b"h",
            b"/",
            &mut prod,
            &status,
            &mut NullCapture,
        )
        .unwrap();
        assert_eq!(status.msgs_total(), 2, "both rows counted");
        assert_eq!(status.parse_errors_total(), 0);
    }

    /// Records every hook invocation — pins the §6.5 capture-site
    /// semantics without touching the filesystem.
    #[derive(Default)]
    struct CountingCapture {
        ticks: u32,
        events: u32,
        raw_frames: u32,
        rejects: u32,
        flushes: u32,
        depths: u32,
        last_depth: Option<DepthTopK>,
        last_event_channel: u8,
        last_event_sym: u32,
    }

    impl core_types::Capture for CountingCapture {
        fn tick(&mut self, _t: &Tick) {
            self.ticks += 1;
        }
        fn depth(&mut self, d: &DepthTopK) {
            self.depths += 1;
            // COPY: one 192 B `DepthTopK` into the recorder's slot — a
            // test double keeps what it was handed for the assertions —
            // rejected: a borrow, which cannot outlive this call.
            self.last_depth = Some(*d);
        }
        fn event(&mut self, e: &ChannelEvent) {
            self.events += 1;
            self.last_event_channel = e.channel;
            self.last_event_sym = e.sym;
        }
        fn raw_frame(&mut self, _ts_ns: u64, _payload: &[u8]) {
            self.raw_frames += 1;
        }
        fn parse_reject(&mut self, _ts_ns: u64, _payload: &[u8]) {
            self.rejects += 1;
        }
        fn maybe_flush(&mut self, _now_ns: u64) {
            self.flushes += 1;
        }
    }

    #[test]
    fn capture_hooks_fire_at_documented_sites() {
        let mut t = TestTransport::with_capacity(16384);
        let mut d = steady_driver();
        let status = IngressStatus::new();
        let (mut prod, _cons) = ring_pair();
        let mut cap = CountingCapture::default();

        // One bbo (tick + raw), one l2Book (Book event + raw), one
        // trades push with one good + one broken row (Trade event +
        // row reject + raw), one allMids last (AllMids event, sym
        // NONE + raw), one garbage frame (reject + raw).
        inject_text(
            &mut t,
            br#"{"channel":"bbo","data":{"coin":"BTC","time":1708622398623,"bbo":[{"px":"64437.0","sz":"1.4491","n":2},{"px":"64438.0","sz":"0.541","n":3}]}}"#,
        );
        inject_text(
            &mut t,
            br#"{"channel":"l2Book","data":{"coin":"BTC","time":1677700000000,"levels":[[{"px":"1.0","sz":"1.0","n":1}],[{"px":"2.0","sz":"1.0","n":1}]]}}"#,
        );
        inject_text(
            &mut t,
            br#"{"channel":"trades","data":[{"coin":"BTC","side":"A","px":"1.5","sz":"2.0","hash":"0x1","time":1000,"tid":7},{"coin":"BTC","broken":true}]}"#,
        );
        inject_text(
            &mut t,
            br#"{"channel":"allMids","data":{"mids":{"BTC":"1.0"}}}"#,
        );
        inject_text(&mut t, br#"{"what":"ever"}"#);

        drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut cap).unwrap();

        assert_eq!(cap.raw_frames, 5, "every data payload is tapped");
        assert_eq!(cap.ticks, 1, "bbo captured as tick");
        assert_eq!(cap.events, 3, "Book + Trade + AllMids events");
        assert_eq!(cap.last_event_channel, core_types::ChannelId::AllMids as u8);
        assert_eq!(
            cap.last_event_sym,
            core_types::SYMBOL_ID_NONE,
            "allMids is venue-global"
        );
        assert_eq!(
            cap.rejects, 2,
            "broken trade row + garbage frame both tapped as rejects"
        );
        assert_eq!(status.parse_errors_total(), 2);
        // Tick still captured when the ring is full: fill it, resend.
        while prod.try_push_ref(&Tick::new(
            1,
            VenueId::Hyperliquid,
            SYM_BTC,
            1,
            Price::from_raw(1),
            Qty::from_raw(1),
            Price::from_raw(2),
            Qty::from_raw(1),
        )) {}
        inject_text(
            &mut t,
            br#"{"channel":"bbo","data":{"coin":"BTC","time":1708622398624,"bbo":[{"px":"64437.0","sz":"1.4491","n":2},{"px":"64438.0","sz":"0.541","n":3}]}}"#,
        );
        drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut cap).unwrap();
        assert_eq!(cap.ticks, 2, "ring-dropped tick still captured");
        assert_eq!(status.ring_drops_total(), 1);
    }

    #[test]
    fn slow_channels_validate_and_count() {
        let mut t = TestTransport::with_capacity(8192);
        let mut d = steady_driver();
        let status = IngressStatus::new();
        let (mut prod, _cons) = ring_pair();

        inject_text(
            &mut t,
            br#"{"channel":"activeAssetCtx","data":{"coin":"BTC","ctx":{"funding":"0.0000125","markPx":"1.0","oraclePx":"1.0","openInterest":"2.0"}}}"#,
        );
        inject_text(
            &mut t,
            br#"{"channel":"allMids","data":{"mids":{"BTC":"1.0"}}}"#,
        );
        inject_text(
            &mut t,
            br##"{"channel":"outcomeMetaUpdates","data":[{"kind":"outcomeCreated","coin":"#330","time":1}]}"##,
        );
        drive_one(
            &mut t,
            &mut d,
            b"h",
            b"/",
            &mut prod,
            &status,
            &mut NullCapture,
        )
        .unwrap();
        assert_eq!(status.msgs_total(), 3);
        assert_eq!(status.parse_errors_total(), 0);
    }

    /// Records every ChannelEvent — WS3 premium-packing pinning.
    #[derive(Default)]
    struct EventRecCap {
        events: Vec<ChannelEvent>,
    }
    impl core_types::Capture for EventRecCap {
        fn event(&mut self, e: &ChannelEvent) {
            self.events.push(*e);
        }
    }

    #[test]
    fn asset_ctx_event_packs_premium_into_venue_seq() {
        // WS3 (gaps §2.5): the `premium` wire field was parsed
        // nowhere. It now rides the AssetCtx event's venue_seq slot
        // (bit-cast i64→u64; the ctx has no venue seq — the slot was
        // a constant 0 pre-WS3).
        let mut t = TestTransport::with_capacity(8192);
        let mut d = steady_driver();
        let status = IngressStatus::new();
        let (mut prod, _cons) = ring_pair();
        let mut cap = EventRecCap::default();

        inject_text(
            &mut t,
            br#"{"channel":"activeAssetCtx","data":{"coin":"BTC","ctx":{"funding":"0.0000125","markPx":"1.0","oraclePx":"1.0","openInterest":"2.0","premium":"-0.00031774"}}}"#,
        );
        drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut cap).unwrap();
        let ev = cap
            .events
            .iter()
            .find(|e| e.channel == ChannelId::AssetCtx as u8)
            .expect("AssetCtx event captured");
        assert_eq!(ev.venue_seq as i64, -317_740, "premium ×1e9, sign intact");
        assert_eq!(ev.v0, 12_500, "funding unchanged in v0");
        assert_eq!(ev.v1, 2_000_000, "OI unchanged in v1");
    }

    /// BIN15 O2 / E7 R0: a family the BOOT bound is announced to the
    /// engine with one created `InstrumentRoll` at the first Steady —
    /// once per process — and a dormant family is not.
    #[test]
    fn boot_bound_families_are_announced_once_and_dormant_ones_are_not() {
        use crate::family::{rolling_sym, HlFamilyKind};

        let mut fams = HlFamilyTable::new();
        fams.push(HlFamilyKind::Out15m, b"BTC", 900, [0, 1], [rolling_sym(0, 0), rolling_sym(0, 1)])
            .expect("family 0");
        fams.push(HlFamilyKind::NativeDaily, b"ETH", 86_400, [2, 3], [rolling_sym(1, 0), rolling_sym(1, 1)])
            .expect("family 1");
        let mut coins = crate::HlCoinTable::new();
        for f in 0..2usize {
            coins.reserve(rolling_sym(f, 0)).unwrap();
            coins.reserve(rolling_sym(f, 1)).unwrap();
        }
        let spec = parse_outcome_spec(
            2649,
            b"perp:BTC|priceDescription:x|seconds:60|threshold:77177|time:20260912-0630",
        );
        fams.bind(0, &spec, &mut coins).expect("bind family 0");
        assert!(fams.get(1).unwrap().dormant, "family 1 stays dormant");

        let mut d = new_driver();
        d.set_families(fams, Arc::new(HlRollStatus::new()), WallAnchor::now());
        let status = IngressStatus::new();
        let (mut etx, mut erx) = event_ring_pair();
        let mut cap = EventRecCap::default();
        let mask = core_types::event_lane_bit(ChannelId::InstrumentRoll);

        emit_boot_rolls(&mut d, &mut etx, mask, &status, &mut cap);
        let rolls: Vec<&ChannelEvent> = cap
            .events
            .iter()
            .filter(|e| e.channel == ChannelId::InstrumentRoll as u8)
            .collect();
        assert_eq!(rolls.len(), 1, "one boot roll: the bound family, not the dormant one");
        let ev = rolls[0];
        assert_eq!(ev.sym, rolling_sym(0, 0), "keyed on the family's YES slot");
        let (outcome, twap_s, family, settled) = core_types::unpack_roll_seq(ev.venue_seq);
        assert_eq!((outcome, twap_s, family, settled), (2649, 60, 0, false));
        assert_eq!(ev.v0, 77_177_000_000, "strike ×1e6");
        assert_eq!(ev.v1 as u64, spec.expiry_ns, "expiry ns");
        assert!(erx.try_pop_ref().is_some(), "and it rode the event ring");
        assert!(erx.try_pop_ref().is_none());

        // Once per process: a second Steady (reconnect) announces nothing.
        emit_boot_rolls(&mut d, &mut etx, mask, &status, &mut cap);
        assert_eq!(
            cap.events.iter().filter(|e| e.channel == ChannelId::InstrumentRoll as u8).count(),
            1
        );
        assert_eq!(status.event_ring_drops_total(), 0);
    }

    #[test]
    fn unknown_coin_counts_parse_error() {
        let mut t = TestTransport::with_capacity(8192);
        let mut d = steady_driver();
        let status = IngressStatus::new();
        let (mut prod, mut cons) = ring_pair();

        inject_text(
            &mut t,
            br#"{"channel":"bbo","data":{"coin":"DOGE","time":1000,"bbo":[{"px":"1.0","sz":"1.0","n":1},{"px":"1.1","sz":"1.0","n":1}]}}"#,
        );
        drive_one(
            &mut t,
            &mut d,
            b"h",
            b"/",
            &mut prod,
            &status,
            &mut NullCapture,
        )
        .unwrap();
        assert_eq!(status.parse_errors_total(), 1);
        assert_eq!(status.msgs_total(), 0);
        assert!(cons.try_pop_ref().is_none());
    }

    #[test]
    fn venue_error_frame_fails_the_session() {
        // debug builds crash on the debug_assert (fail-fast); the
        // release-path behaviour is a session error → reconnect.
        if cfg!(debug_assertions) {
            return;
        }
        let mut t = TestTransport::with_capacity(8192);
        let mut d = steady_driver();
        let status = IngressStatus::new();
        let (mut prod, _cons) = ring_pair();

        inject_text(
            &mut t,
            br#"{"channel":"error","data":"Invalid subscription {\"type\":\"nope\"}"}"#,
        );
        let e = drive_one(
            &mut t,
            &mut d,
            b"h",
            b"/",
            &mut prod,
            &status,
            &mut NullCapture,
        )
        .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn pong_is_quiet_activity() {
        let mut t = TestTransport::with_capacity(4096);
        let mut d = steady_driver();
        let status = IngressStatus::new();
        let (mut prod, _cons) = ring_pair();

        inject_text(&mut t, br#"{"channel":"pong"}"#);
        drive_one(
            &mut t,
            &mut d,
            b"h",
            b"/",
            &mut prod,
            &status,
            &mut NullCapture,
        )
        .unwrap();
        assert_eq!(status.msgs_total(), 0);
        assert_eq!(status.parse_errors_total(), 0);
        assert!(
            status.last_activity_ns() > 0,
            "pong refreshes the idle clock"
        );
    }

    /// HK2: a push that arrives in the same read as the venue's FIN is
    /// published before the session closes. Before, the EOF set `Closed`
    /// ahead of the state machine and the push was dropped.
    #[test]
    fn a_frame_that_arrives_with_the_fin_is_published_then_the_session_closes() {
        let mut t = TestTransport::with_capacity(8192);
        let mut d = verified_driver();
        let status = IngressStatus::new();
        let (mut prod, mut cons) = ring_pair();
        inject_text(
            &mut t,
            br#"{"channel":"bbo","data":{"coin":"BTC","time":1708622398623,"bbo":[{"px":"64437.0","sz":"1.4491","n":2},{"px":"64438.0","sz":"0.541","n":3}]}}"#,
        );
        t.mark_closed();
        let full = drive_one(&mut t, &mut d, b"h", b"/", &mut prod, &status, &mut NullCapture)
            .unwrap();
        assert!(!full);
        assert_eq!(cons.try_pop_ref().map(|t| t.sym), Some(SYM_BTC), "published before the close");
        assert_eq!(d.state(), State::Closed);
    }

    #[test]
    fn oversize_frame_fails_session_instead_of_livelock() {
        let mut t = TestTransport::with_capacity(RX_BUF_SIZE + 1024);
        let mut d = steady_driver();
        let status = IngressStatus::new();
        let (mut prod, _cons) = ring_pair();

        // 64-bit-length header claiming a payload larger than the rx
        // buffer, then enough bytes to fill rx completely.
        let huge = (RX_BUF_SIZE as u64 + 4096).to_be_bytes();
        let mut frame = vec![0u8; RX_BUF_SIZE + 512];
        frame[0] = 0x81;
        frame[1] = 127;
        frame[2..10].copy_from_slice(&huge);
        t.inject_incoming(&frame);

        let e = drive_one(
            &mut t,
            &mut d,
            b"h",
            b"/",
            &mut prod,
            &status,
            &mut NullCapture,
        )
        .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn reset_for_reconnect_clears_connection_state() {
        let mut d = verified_driver();
        d.subs
            .insert(sub_id_of(HlChannel::Bbo, b"BTC"), HlSubKind::Bbo)
            .unwrap();
        d.reset_for_reconnect(9);
        assert_eq!(d.state(), State::Connecting);
        assert_eq!(d.sub_count(), 0);
        assert!(!d.subscribed);
        assert!(!d.is_verified());
        assert_eq!(d.found, 0);
        assert_eq!(d.expected, 0);
        assert!(!d.staleness.is_armed());
    }

    #[test]
    fn run_returns_idle_timeout_on_dead_session() {
        let mut t = TestTransport::with_capacity(4096);
        let mut d = steady_driver();
        let status = IngressStatus::new();
        let (mut prod, _cons) = ring_pair();
        let stop = StopFlag::new(false);
        let mut poll = mio::Poll::new().unwrap();
        let mut events = mio::Events::with_capacity(4);
        let mut ka = Keepalive::new(KeepaliveCfg {
            ping_interval_ns: 1,
            idle_timeout_ns: 2,
        });

        let res = run(
            &mut t,
            &mut d,
            b"h",
            b"/",
            &mut prod,
            &mut poll,
            &mut events,
            mio::Token(1),
            &stop,
            &status,
            &mut ka,
            &mut NullCapture,
        );
        assert_eq!(res, RunResult::IdleTimeout);
    }

    #[test]
    fn run_emits_json_ping_before_idle_timeout() {
        let mut t = TestTransport::with_capacity(4096);
        let mut d = steady_driver();
        let status = IngressStatus::new();
        let (mut prod, _cons) = ring_pair();
        let stop = StopFlag::new(false);
        let mut poll = mio::Poll::new().unwrap();
        let mut events = mio::Events::with_capacity(4);
        // Ping due immediately; death after ~150 ms of silence.
        let mut ka = Keepalive::new(KeepaliveCfg {
            ping_interval_ns: 1,
            idle_timeout_ns: 150_000_000,
        });

        let res = run(
            &mut t,
            &mut d,
            b"h",
            b"/",
            &mut prod,
            &mut poll,
            &mut events,
            mio::Token(1),
            &stop,
            &status,
            &mut ka,
            &mut NullCapture,
        );
        assert_eq!(res, RunResult::IdleTimeout);
        let mut scratch = [0u8; 4096];
        let n = t.drain_outgoing(&mut scratch);
        let body = unmask_client_frames(&scratch[..n]);
        assert!(
            memchr::memmem::find(&body, b"{\"method\":\"ping\"}").is_some(),
            "JSON ping frame must have been sent"
        );
    }

    #[test]
    fn run_returns_stale_when_no_snapshots_advance() {
        let mut t = TestTransport::with_capacity(4096);
        let mut d = verified_driver();
        // Tiny staleness budget so the armed monitor trips fast.
        d.staleness = HlStaleness::new(1);
        d.staleness.arm(now_ns(), &d.coins);
        let status = IngressStatus::new();
        let (mut prod, _cons) = ring_pair();
        let stop = StopFlag::new(false);
        let mut poll = mio::Poll::new().unwrap();
        let mut events = mio::Events::with_capacity(4);
        let mut ka = generous_keepalive();

        let res = run(
            &mut t,
            &mut d,
            b"h",
            b"/",
            &mut prod,
            &mut poll,
            &mut events,
            mio::Token(1),
            &stop,
            &status,
            &mut ka,
            &mut NullCapture,
        );
        assert_eq!(res, RunResult::Stale);
        assert_eq!(status.gaps_total(), 1);
    }

    #[test]
    fn run_disconnects_on_server_close() {
        let mut t = TestTransport::with_capacity(4096);
        let mut d = steady_driver();
        // Server-side Close frame (unmasked, empty payload).
        t.inject_incoming(&[0x88, 0x00]);
        let status = IngressStatus::new();
        let (mut prod, _cons) = ring_pair();
        let stop = StopFlag::new(false);
        let mut poll = mio::Poll::new().unwrap();
        let mut events = mio::Events::with_capacity(4);
        let mut ka = generous_keepalive();

        let res = run(
            &mut t,
            &mut d,
            b"h",
            b"/",
            &mut prod,
            &mut poll,
            &mut events,
            mio::Token(1),
            &stop,
            &status,
            &mut ka,
            &mut NullCapture,
        );
        assert_eq!(res, RunResult::Disconnected);
        assert_eq!(status.bytes_total(), 2);
    }

    // -----------------------------------------------------------
    // 2026-09-26 reconnect loop: dead HIP-4 instances
    // -----------------------------------------------------------

    /// 2026-09-12T06:29:00Z — one minute before 2649 expires.
    const T_0629: u64 = 1_789_194_540_000_000_000;
    /// 2026-09-12T06:31:00Z — one minute after.
    const T_0631: u64 = 1_789_194_660_000_000_000;

    fn spec_2649() -> HlOutcomeSpec {
        let mut s = parse_outcome_spec(
            2649,
            b"perp:BTC|priceDescription:BTC-USDC perp mark|seconds:60|threshold:77177|time:20260912-0630",
        );
        s.set_venue(Some(crate::family::OUT_VENUE));
        s
    }

    fn spec_2650() -> HlOutcomeSpec {
        let mut s = parse_outcome_spec(
            2650,
            b"perp:BTC|priceDescription:BTC-USDC perp mark|seconds:60|threshold:77201|time:20260912-0645",
        );
        s.set_venue(Some(crate::family::OUT_VENUE));
        s
    }

    fn spec_eth_daily() -> HlOutcomeSpec {
        parse_outcome_spec(
            3254,
            b"class:priceBinary|underlying:ETH|expiry:20260913-0600|targetPrice:2686.3|period:1d",
        )
    }

    /// BTC perp (row 0) + `out:BTC:15m` bound to 2649 (rows 1–2) +
    /// `native:ETH:1d` bound to 3254 (rows 3–4), judged on `wall`.
    fn family_driver(wall: WallAnchor) -> Driver {
        use crate::family::{rolling_sym, HlFamilyKind};
        let mut coins = HlCoinTable::new();
        coins.insert(b"BTC", SYM_BTC).unwrap();
        let mut fams = HlFamilyTable::new();
        fams.push(
            HlFamilyKind::Out15m,
            b"BTC",
            900,
            [1, 2],
            [rolling_sym(0, 0), rolling_sym(0, 1)],
        )
        .unwrap();
        fams.push(
            HlFamilyKind::NativeDaily,
            b"ETH",
            86_400,
            [3, 4],
            [rolling_sym(1, 0), rolling_sym(1, 1)],
        )
        .unwrap();
        for f in 0..2usize {
            coins.reserve(rolling_sym(f, 0)).unwrap();
            coins.reserve(rolling_sym(f, 1)).unwrap();
        }
        fams.bind(0, &spec_2649(), &mut coins).unwrap();
        fams.bind(1, &spec_eth_daily(), &mut coins).unwrap();
        let mut d = Driver::new(
            7,
            coins,
            crate::HL_STALENESS_BUDGET_NS,
            HL_SUB_ACK_BUDGET_NS,
        );
        d.set_families(fams, Arc::new(HlRollStatus::new()), wall);
        d
    }

    /// The loop's own shape, end to end on the wire: a reconnect after
    /// 2649 expired retires that family BEFORE the subscribe sweep, so
    /// the dead coin is never sent (the venue would drop the socket)
    /// and never waited on, while the live daily and the perp are.
    #[test]
    fn a_reconnect_never_resubscribes_an_expired_instance() {
        let mut d = family_driver(WallAnchor::new(now_ns(), T_0631));
        assert_eq!(d.reset_for_reconnect(7), 1, "exactly the expired family");
        assert_eq!(d.families_awaiting(), 1);
        let row = *d.families().get(0).unwrap();
        assert!(row.dormant && row.awaiting);
        assert!(
            !d.families().get(1).unwrap().dormant,
            "the live daily stays bound"
        );

        let mut t = TestTransport::with_capacity(65536);
        let status = IngressStatus::new();
        let (mut prod, _cons) = ring_pair();
        note_transport_ready(&mut d, Status::Ready);
        drive_one(
            &mut t,
            &mut d,
            b"h",
            b"/ws",
            &mut prod,
            &status,
            &mut NullCapture,
        )
        .unwrap();
        let mut scratch = vec![0u8; 65536];
        let _ = t.drain_outgoing(&mut scratch);
        let accept = expected_accept_pub(&sec_key_pub(7));
        t.inject_incoming(&build_server_response(&accept));
        drive_one(
            &mut t,
            &mut d,
            b"h",
            b"/ws",
            &mut prod,
            &status,
            &mut NullCapture,
        )
        .unwrap();
        assert_eq!(d.state(), State::Steady);

        let n = t.drain_outgoing(&mut scratch);
        let body = unmask_client_frames(&scratch[..n]);
        assert!(
            memchr::memmem::find(&body, b"#2649").is_none(),
            "the expired instance is never named on the wire"
        );
        // BTC perp 4 + the daily's 2 sides × 3 + allMids + outcomeMetaUpdates.
        assert_eq!(
            memchr::memmem::find_iter(&body, b"{\"method\":\"subscribe\"").count(),
            12
        );
        assert!(memchr::memmem::find(&body, br##"{"type":"l2Book","coin":"#32540"}"##).is_some());
        assert!(memchr::memmem::find(&body, br##"{"type":"trades","coin":"#32541"}"##).is_some());
        // …and never waited on: the ack mask covers what was sent.
        assert_eq!((d.expected, d.expected_global), expected_mask(&d.coins));
        assert_eq!(
            d.expected & (bit_of(1, HlChannel::Bbo) | bit_of(2, HlChannel::Bbo)),
            0
        );
    }

    /// An `outcomeSettled` push keeps the instance bound on its own
    /// session but flags it; the next reconnect retires it even though
    /// its expiry is still ahead.
    #[test]
    fn a_settled_instance_stays_bound_on_its_session_and_is_retired_at_the_reconnect() {
        use crate::family::rolling_sym;
        let mut d = family_driver(WallAnchor::new(now_ns(), T_0629));
        let status = IngressStatus::new();
        let (mut etx, _erx) = event_ring_pair();
        let mask = core_types::event_lane_bit(ChannelId::InstrumentRoll);
        let spec = d.families().get(0).unwrap().live;
        perform_roll(
            &mut d,
            0,
            &spec,
            true,
            &mut etx,
            mask,
            &status,
            &mut NullCapture,
        )
        .unwrap();
        assert!(d.families().get(0).unwrap().settled);
        assert_eq!(
            d.coins.lookup(b"#26490"),
            Some(rolling_sym(0, 0)),
            "still bound on this session"
        );

        assert_eq!(d.reset_for_reconnect(7), 1);
        assert_eq!(d.coins.lookup(b"#26490"), None);
        assert_eq!(d.coins.lookup(b"#26491"), None);
        assert!(d.families().get(0).unwrap().awaiting);
        assert_eq!(d.reset_for_reconnect(8), 0, "retiring is idempotent");
    }

    /// The trigger of 2026-09-26 01:45:11Z: an instance that expired
    /// stops publishing, and judged until its settlement it tripped the
    /// whole session at expiry + 10 s. It is unwatched AT its expiry;
    /// a live row that goes silent still trips.
    #[test]
    fn staleness_stops_judging_an_instance_at_its_expiry() {
        let t0 = now_ns();
        // 2649's expiry falls 2 s after `t0`, so its silence passes the
        // staleness budget before the roll watchdog (as long) is due.
        let mut d = family_driver(WallAnchor::new(t0, spec_2649().expiry_ns - 2_000_000_000));
        d.set_state(State::Steady);
        d.subscribed = true;
        let (e, g) = expected_mask(&d.coins);
        d.expected = e;
        d.expected_global = g;
        d.found = e;
        d.found_global = g;
        d.steady_since_ns = t0;
        let status = IngressStatus::new();
        assert_eq!(session_health(&mut d, &status, t0), None);
        assert!(d.is_verified());

        // The perp and the daily's two rows publish; 2649's rows fall
        // silent at their expiry. Times in budgets, not
        // literal seconds.
        let b = crate::HL_STALENESS_BUDGET_NS;
        let fresh = t0 + b + 500_000_000;
        for row in [0usize, 3, 4] {
            d.staleness.on_l2book(row, 1, fresh);
        }
        assert_eq!(
            session_health(&mut d, &status, t0 + b + 1_000_000_000),
            None,
            "an expired instance's silence never trips the session"
        );
        assert_eq!(status.gaps_total(), 0);
        // A live row going silent still does.
        assert_eq!(
            session_health(&mut d, &status, fresh + b + 500_000_000),
            Some(RunResult::Stale)
        );
    }

    /// ROLLRETRY: the first re-read failed — the session looks again after
    /// 60 s, three times at most, and a found successor ends it.
    #[test]
    fn a_failed_re_read_is_retried_three_times_and_a_success_clears_it() {
        let t0 = now_ns();
        let status = IngressStatus::new();
        let (mut etx, _erx) = event_ring_pair();
        let mask = core_types::event_lane_bit(ChannelId::InstrumentRoll);
        let exp = t0 + 1_000_000_000;
        let at = exp + HL_ROLL_OVERDUE_NS;
        for found_at in [None, Some(1u8), Some(3)] {
            let mut d = out15_driver(t0, T_1116_0730 - 1_000_000_000);
            feed_fresh_perps(&mut d, at);
            assert_eq!(session_health(&mut d, &status, at), Some(RunResult::RollOverdue));
            d.wall = WallAnchor::new(now_ns(), T_1116_0730 + 32_000_000_000);
            assert_eq!(d.reset_for_reconnect(9), 2);
            // The forced `/info` read failed: nothing bound.
            let mut t = at + 2_000_000_000;
            let mut fired = 0u8;
            loop {
                verify_at(&mut d, t);
                if d.families_awaiting() == 0 {
                    assert_eq!((d.roll_retry_at_ns, d.roll_retries), (u64::MAX, 0));
                    assert_eq!(Some(fired), found_at);
                    break;
                }
                if fired == HL_ROLL_RETRIES_MAX {
                    assert_eq!(d.roll_retry_at_ns, u64::MAX, "spent");
                    assert_eq!(found_at, None);
                    break;
                }
                feed_fresh_perps(&mut d, t + HL_ROLL_RETRY_NS);
                assert_eq!(session_health(&mut d, &status, t + HL_ROLL_RETRY_NS - 1), None);
                assert_eq!(
                    session_health(&mut d, &status, t + HL_ROLL_RETRY_NS),
                    Some(RunResult::RollRetry)
                );
                fired += 1;
                let _ = d.reset_for_reconnect(9);
                if found_at == Some(fired) {
                    let specs = [out15(37363, "BTC", "0745"), out15(37362, "ETH", "0745")];
                    assert_eq!(d.rebind_dormant(&specs, &mut etx, mask, &status, &mut NullCapture), 2);
                }
                t += HL_ROLL_RETRY_NS + 2_000_000_000;
            }
        }
    }

    /// ROLLRETRY: one family that spent the retries never costs the next one
    /// its own.
    #[test]
    fn a_newly_lost_family_gets_its_own_retries() {
        let mut d = out15_driver(now_ns(), T_1116_0730 - 1_000_000_000);
        d.roll_retries = HL_ROLL_RETRIES_MAX;
        assert_eq!(d.reset_for_reconnect(9), 0);
        assert_eq!(d.roll_retries, HL_ROLL_RETRIES_MAX, "nothing new was lost");
        d.wall = WallAnchor::new(now_ns(), T_1116_0730 + 32_000_000_000);
        assert_eq!(d.reset_for_reconnect(9), 2);
        let t = now_ns();
        verify_at(&mut d, t);
        assert_eq!(d.roll_retry_at_ns, t + HL_ROLL_RETRY_NS);
    }

    /// ROLLRETRY: no reconnect in the last 40 s of another family's market.
    #[test]
    fn a_retry_waits_out_a_bound_family_that_is_about_to_expire() {
        let status = IngressStatus::new();
        let mut d = out15_driver(now_ns(), T_1116_0730 - 1_000_000_000);
        d.wall = WallAnchor::new(now_ns(), T_1116_0730 + 32_000_000_000);
        assert_eq!(d.reset_for_reconnect(9), 2);
        let t = now_ns();
        verify_at(&mut d, t);
        let due = t + HL_ROLL_RETRY_NS;
        let expiry = due + HL_ROLL_RETRY_QUIET_NS;
        d.next_expiry_ns = expiry;
        feed_fresh_perps(&mut d, due);
        assert_eq!(session_health(&mut d, &status, due), None, "inside the quiet zone");
        assert_eq!(d.roll_retry_at_ns, expiry + HL_ROLL_OVERDUE_NS);
        assert_eq!(d.roll_retries, 0, "a postponed retry is not spent");
        // One nanosecond more room and it goes ahead.
        d.roll_retry_at_ns = due;
        d.next_expiry_ns = expiry + 1;
        assert_eq!(session_health(&mut d, &status, due), Some(RunResult::RollRetry));
    }

    /// The re-discovery half: an awaiting family adopts the instance
    /// trading now out of an `/info outcomeMeta` body — the coin table
    /// only, nothing on the wire — and the adoption is announced as a
    /// created roll once the boot announcement has gone out (before it,
    /// `emit_boot_rolls` announces the binding instead).
    #[test]
    fn rebind_dormant_adopts_the_live_successor_and_announces_it() {
        use crate::family::rolling_sym;
        let mask = core_types::event_lane_bit(ChannelId::InstrumentRoll);
        for booted in [true, false] {
            let mut d = family_driver(WallAnchor::new(now_ns(), T_0631));
            assert_eq!(d.reset_for_reconnect(7), 1);
            d.boot_rolls_emitted = booted;
            let status = IngressStatus::new();
            let (mut etx, mut erx) = event_ring_pair();
            let mut cap = EventRecCap::default();

            let specs = [spec_2649(), spec_2650(), spec_eth_daily()];
            let bound = d.rebind_dormant(&specs, &mut etx, mask, &status, &mut cap);
            assert_eq!(
                bound, 1,
                "only the dormant family; the live daily is left alone"
            );
            assert_eq!(d.families_awaiting(), 0);
            assert_eq!(d.families().get(0).unwrap().live.outcome, 2650);
            assert_eq!(d.coins.lookup(b"#26500"), Some(rolling_sym(0, 0)));
            assert_eq!(d.coins.lookup(b"#26501"), Some(rolling_sym(0, 1)));
            assert!(d.tx.is_empty(), "nothing queued before the upgrade");
            assert_eq!(d.roll_status.rolls_total(), 1);

            let rolls: Vec<&ChannelEvent> = cap
                .events
                .iter()
                .filter(|e| e.channel == ChannelId::InstrumentRoll as u8)
                .collect();
            if booted {
                assert_eq!(rolls.len(), 1);
                assert_eq!(rolls[0].sym, rolling_sym(0, 0));
                assert_eq!(
                    core_types::unpack_roll_seq(rolls[0].venue_seq),
                    (2650, 60, 0, false)
                );
                assert!(erx.try_pop_ref().is_some(), "and it rode the event ring");
            } else {
                assert!(rolls.is_empty(), "the boot announcement will carry it");
                assert!(erx.try_pop_ref().is_none());
            }
        }
    }

    /// T1(a) for this venue: every end names itself on the status slot —
    /// the peer's Close with its code (1005 when none), a bare EOF (the
    /// venue's whole answer to a subscribe for a settled coin), and a
    /// missed ack deadline with the count of missing acks.
    #[test]
    fn the_end_of_a_session_is_named_on_the_status_slot() {
        fn run_once(t: &mut TestTransport, d: &mut Driver, status: &IngressStatus) -> RunResult {
            let (mut prod, _cons) = ring_pair();
            let stop = StopFlag::new(false);
            let mut poll = mio::Poll::new().unwrap();
            let mut events = mio::Events::with_capacity(4);
            let mut ka = generous_keepalive();
            run(
                t,
                d,
                b"h",
                b"/",
                &mut prod,
                &mut poll,
                &mut events,
                mio::Token(1),
                &stop,
                status,
                &mut ka,
                &mut NullCapture,
            )
        }

        // A Close carrying 1008 (policy violation).
        let mut t = TestTransport::with_capacity(4096);
        let mut d = steady_driver();
        let status = IngressStatus::new();
        t.inject_incoming(&[0x88, 0x02, 0x03, 0xF0]);
        assert_eq!(run_once(&mut t, &mut d, &status), RunResult::Disconnected);
        let err = status.take_last_err();
        assert_eq!(err.site, core_metrics::ERR_SITE_PEER_CLOSE);
        assert_eq!(err.venue_code, 1008);

        // A Close with no code.
        let mut t = TestTransport::with_capacity(4096);
        let mut d = steady_driver();
        t.inject_incoming(&[0x88, 0x00]);
        assert_eq!(run_once(&mut t, &mut d, &status), RunResult::Disconnected);
        let err = status.take_last_err();
        assert_eq!(err.site, core_metrics::ERR_SITE_PEER_CLOSE);
        assert_eq!(err.venue_code, u32::from(WS_CLOSE_NO_STATUS));

        // A bare EOF: no Close, the stream just ends.
        let mut t = TestTransport::with_capacity(4096);
        let mut d = steady_driver();
        t.mark_closed();
        assert_eq!(run_once(&mut t, &mut d, &status), RunResult::Disconnected);
        let err = status.take_last_err();
        assert_eq!(err.site, core_metrics::ERR_SITE_PEER_EOF);
        assert_eq!(err.venue_code, 0);

        // The ack deadline: nothing acknowledged of the nine subscribes.
        let mut d = steady_driver();
        let past = d.steady_since_ns + HL_SUB_ACK_BUDGET_NS + 1;
        assert_eq!(
            session_health(&mut d, &status, past),
            Some(RunResult::Error)
        );
        let err = status.take_last_err();
        assert_eq!(err.site, core_metrics::ERR_SITE_SUBSCRIBE_MISSING);
        assert_eq!(err.venue_code, 9);
    }

    /// The production shape of the expiry schedule: a family that rolls
    /// MID-SESSION must have its successor's expiry swept too, or the
    /// successor's silence after ITS expiry trips the session one period
    /// later (`perform_roll` re-arms the schedule).
    #[test]
    fn a_mid_session_roll_puts_the_successor_on_the_unwatch_schedule() {
        let t0 = now_ns();
        let mut d = family_driver(WallAnchor::new(t0, spec_2649().expiry_ns - 1_000));
        d.set_state(State::Steady);
        d.subscribed = true;
        let (e, g) = expected_mask(&d.coins);
        d.expected = e;
        d.expected_global = g;
        d.found = e;
        d.found_global = g;
        d.steady_since_ns = t0;
        let status = IngressStatus::new();
        assert_eq!(session_health(&mut d, &status, t0), None);

        // 2649 expires; the sweep unwatches it and schedules the daily.
        let s = 1_000_000_000u64;
        for row in [0usize, 3, 4] {
            d.staleness.on_l2book(row, 1, t0 + s);
        }
        assert_eq!(session_health(&mut d, &status, t0 + 2 * s), None);

        // The successor binds mid-session (re-watched from now) …
        let (mut etx, _erx) = event_ring_pair();
        let mask = core_types::event_lane_bit(ChannelId::InstrumentRoll);
        perform_roll(
            &mut d,
            0,
            &spec_2650(),
            false,
            &mut etx,
            mask,
            &status,
            &mut NullCapture,
        )
        .unwrap();
        // … and falls silent at ITS expiry (t0 + 900 s): the perp and the
        // daily keep publishing, so only 2650's rows could trip.
        for row in [0usize, 3, 4] {
            d.staleness.on_l2book(row, 2, t0 + 910 * s + s / 2);
        }
        assert_eq!(
            session_health(&mut d, &status, t0 + 911 * s),
            None,
            "the rolled successor is unwatched at its own expiry"
        );
        assert_eq!(status.gaps_total(), 0);
    }

    /// HK1: a roll whose hot subscribes go unanswered TWICE. The first
    /// timeout re-queues them under a fresh, whole budget; the second
    /// stops the asking until the next roll, the instance still bound and
    /// NOT dormant (dormant means no live instance). Before, the retry's
    /// `u64::MAX` deadline sentinel could never be overdue, so the second
    /// strike was unreachable and the family waited forever with its acks
    /// pending.
    #[test]
    fn a_roll_whose_retry_also_times_out_stops_asking() {
        let t0 = now_ns();
        let mut d = family_driver(WallAnchor::new(t0, spec_2649().expiry_ns - 1_000));
        d.set_state(State::Steady);
        d.subscribed = true;
        let status = IngressStatus::new();
        let (mut etx, _erx) = event_ring_pair();
        let mask = core_types::event_lane_bit(ChannelId::InstrumentRoll);
        perform_roll(
            &mut d,
            0,
            &spec_2650(),
            false,
            &mut etx,
            mask,
            &status,
            &mut NullCapture,
        )
        .unwrap();
        let b = HL_SUB_ACK_BUDGET_NS;
        let row = *d.families().get(0).unwrap();
        assert_eq!(row.pending_ack, ROLL_ACK_ALL);
        assert!(!row.ack_retried && !row.dormant);
        let deadline = row.ack_deadline_ns;

        // Inside the budget: nothing.
        roll_health(&mut d, &status, &mut NullCapture, deadline).unwrap();
        assert_eq!(d.roll_status.family_ack_timeouts(), 0);

        // The first strike re-queues, under the whole budget again.
        let t1 = deadline + 1;
        let tx_before = d.tx.len();
        roll_health(&mut d, &status, &mut NullCapture, t1).unwrap();
        assert_eq!(d.roll_status.family_ack_timeouts(), 1);
        let row = *d.families().get(0).unwrap();
        assert!(row.ack_retried && !row.dormant);
        assert_eq!(row.pending_ack, ROLL_ACK_ALL);
        assert_eq!(row.ack_deadline_ns, t1 + b, "the retry gets the whole budget");
        assert!(d.tx.len() > tx_before, "the hot subscribes are re-queued");

        // Nothing more inside the retry's budget …
        roll_health(&mut d, &status, &mut NullCapture, t1 + b).unwrap();
        assert_eq!(d.roll_status.family_ack_timeouts(), 1);

        // … then the second strike: no more asking until the next roll,
        // the instance still bound.
        let tx_before = d.tx.len();
        roll_health(&mut d, &status, &mut NullCapture, t1 + b + 1).unwrap();
        assert_eq!(d.roll_status.family_ack_timeouts(), 2);
        let row = *d.families().get(0).unwrap();
        assert!(!row.dormant && !row.ack_retried);
        assert_eq!(row.live.outcome, 2650, "the instance stays bound");
        assert_eq!(row.pending_ack, 0);
        assert_eq!(row.ack_deadline_ns, 0);
        assert_eq!(d.tx.len(), tx_before, "nothing re-queued a second time");
        assert_eq!(d.roll_status.families_dormant(), 0);

        // Silent from then on.
        roll_health(&mut d, &status, &mut NullCapture, t1 + 10 * b).unwrap();
        assert_eq!(d.roll_status.family_ack_timeouts(), 2);

        // The next roll starts the count afresh.
        let mut spec_2651 = parse_outcome_spec(
            2651,
            b"perp:BTC|priceDescription:BTC-USDC perp mark|seconds:60|threshold:77250|time:20260912-0700",
        );
        spec_2651.set_venue(Some(crate::family::OUT_VENUE));
        perform_roll(
            &mut d,
            0,
            &spec_2651,
            false,
            &mut etx,
            mask,
            &status,
            &mut NullCapture,
        )
        .unwrap();
        let row = *d.families().get(0).unwrap();
        assert!(!row.dormant && !row.ack_retried);
        assert_eq!(row.live.outcome, 2651);
        assert_eq!(row.pending_ack, ROLL_ACK_ALL);
    }

    /// The FIRST connect takes the same path: a boot binding that
    /// expired before the first socket is retired and re-discovered
    /// silently, and the boot announcement at the first `Steady` names
    /// the successor — each binding exactly once, the dead coin never.
    #[test]
    fn a_boot_binding_dead_before_the_first_connect_is_announced_once() {
        let mut d = family_driver(WallAnchor::new(now_ns(), T_0631));
        assert_eq!(d.reset_for_reconnect(7), 1);
        let status = IngressStatus::new();
        let (mut etx, mut erx) = event_ring_pair();
        let mut cap = EventRecCap::default();
        let mask = core_types::event_lane_bit(ChannelId::InstrumentRoll);
        assert_eq!(
            d.rebind_dormant(&[spec_2650()], &mut etx, mask, &status, &mut cap),
            1
        );
        assert!(cap.events.is_empty(), "silent before the boot announcement");

        let mut t = TestTransport::with_capacity(65536);
        let (mut prod, _cons) = ring_pair();
        note_transport_ready(&mut d, Status::Ready);
        super::drive_one(
            &mut t, &mut d, b"h", b"/ws", &mut prod, &mut etx, mask, &status, &mut cap,
        )
        .unwrap();
        let mut scratch = vec![0u8; 65536];
        let _ = t.drain_outgoing(&mut scratch);
        let accept = expected_accept_pub(&sec_key_pub(7));
        t.inject_incoming(&build_server_response(&accept));
        super::drive_one(
            &mut t, &mut d, b"h", b"/ws", &mut prod, &mut etx, mask, &status, &mut cap,
        )
        .unwrap();
        assert_eq!(d.state(), State::Steady);

        let mut outcomes: Vec<u32> = cap
            .events
            .iter()
            .filter(|e| e.channel == ChannelId::InstrumentRoll as u8)
            .map(|e| core_types::unpack_roll_seq(e.venue_seq).0)
            .collect();
        outcomes.sort_unstable();
        assert_eq!(
            outcomes,
            vec![2650, 3254],
            "each live binding once, 2649 never"
        );
        let mut on_ring = 0;
        while erx.try_pop_ref().is_some() {
            on_ring += 1;
        }
        assert_eq!(on_ring, 2);

        let n = t.drain_outgoing(&mut scratch);
        let body = unmask_client_frames(&scratch[..n]);
        assert!(memchr::memmem::find(&body, b"#2649").is_none());
        assert!(memchr::memmem::find(&body, br##"{"type":"bbo","coin":"#26500"}"##).is_some());
    }

    // ---- BIN15 O8b: both legs' own books make each leg's touch ----------

    /// `family_driver` at 06:29 (2649 live, rows 1–2 `#26490` / `#26491`),
    /// in the steady shape.
    fn o8b_rig() -> SeqRig {
        let mut d = family_driver(WallAnchor::new(now_ns(), T_0629));
        d.set_state(State::Steady);
        d.subscribed = true;
        let (e, g) = expected_mask(&d.coins);
        d.expected = e;
        d.expected_global = g;
        d.steady_since_ns = now_ns();
        SeqRig::with_driver(d)
    }

    /// One outcome `bbo` push: each side `Some((px, sz))` or `null`.
    fn own_bbo(coin: &str, ms: u64, bid: Option<(&str, &str)>, ask: Option<(&str, &str)>) -> String {
        let side = |v: Option<(&str, &str)>| {
            v.map_or_else(
                || "null".to_owned(),
                |(px, sz)| format!(r#"{{"px":"{px}","sz":"{sz}","n":1}}"#),
            )
        };
        format!(
            r#"{{"channel":"bbo","data":{{"coin":"{coin}","time":{ms},"bbo":[{},{}]}}}}"#,
            side(bid),
            side(ask)
        )
    }

    fn touch_of(t: &Tick) -> (i64, i64, i64, i64) {
        (t.bid_px.raw(), t.bid_qty.raw(), t.ask_px.raw(), t.ask_qty.raw())
    }

    /// The live 2026-10-23 probe of `#163150` / `#163151` (BTC 15 m, 19:28Z),
    /// retyped onto `#26490` / `#26491`: each leg's `bbo` carried its own
    /// bid and a `null` ask, while each leg's `l2Book` showed the OTHER
    /// leg's bid mirrored as its ask.
    #[test]
    fn o8b_a_legs_ask_is_the_other_legs_bid_mirrored() {
        use crate::family::rolling_sym;
        let mut r = o8b_rig();
        // The pair's first one-sided push: its ask is unknown, not empty —
        // still O8's drop, and `l2Book` carries the touch until the other
        // leg speaks.
        assert!(r.feed(&own_bbo("#26490", T0, Some(("0.0102", "99.0")), None)).is_empty());
        assert_eq!(r.d.roll_status.outcome_bbo_one_sided(), 1);
        // The No leg's first push composes BOTH legs.
        let t = r.feed(&own_bbo("#26491", T0 + 1, Some(("0.0021", "477.0")), None));
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].sym, rolling_sym(0, 1));
        assert_eq!(touch_of(&t[0]), (2_100, 477_000_000, 989_800, 99_000_000));
        assert_eq!(t[1].sym, rolling_sym(0, 0));
        assert_eq!(touch_of(&t[1]), (10_200, 99_000_000, 997_900, 477_000_000));
        assert_eq!(r.d.roll_status.outcome_bbo_one_sided(), 2, "still counted");
        // A size change on No's bid moves Yes's ask at once — no 5.3 s wait
        // for the next `l2Book`.
        let t = r.feed(&own_bbo("#26491", T0 + 2, Some(("0.0021", "26.0")), None));
        assert_eq!(touch_of(&t[1]), (10_200, 99_000_000, 997_900, 26_000_000));
    }

    /// The 10-22 19:14Z ghost: No's ask was the mirror of Yes's 0.05411 bid;
    /// that bid went at 19:14:26.996 and the venue's snapshots showed no
    /// ask for 25 s, while O8's book kept 0.94589 × 20 and the member sent
    /// 23 IoCs at it. Now the emptied side reaches the ring as 0.
    #[test]
    fn o8b_an_emptied_side_is_zero_never_a_ghost() {
        use crate::family::rolling_sym;
        let mut r = o8b_rig();
        r.feed(&own_bbo("#26490", T0, Some(("0.05411", "20.0")), None));
        let t = r.feed(&own_bbo("#26491", T0 + 1, Some(("0.81", "25.0")), None));
        assert_eq!(touch_of(&t[0]), (810_000, 25_000_000, 945_890, 20_000_000));
        // Yes's own book empties on both sides: a both-`null` push, which a
        // perp's parse refuses but a family leg reads.
        let t = r.feed(&own_bbo("#26490", T0 + 2, None, None));
        let no = t.iter().find(|x| x.sym == rolling_sym(0, 1)).expect("No re-composed");
        assert_eq!(no.ask_px.raw(), 0, "the side is EMPTY, never the old price");
        assert_eq!(no.ask_qty.raw(), 0);
        assert_eq!(no.bid_px.raw(), 810_000, "its own bid stands");
        let yes = t.iter().find(|x| x.sym == rolling_sym(0, 0)).expect("Yes composed");
        assert_eq!(touch_of(yes), (0, 0, 190_000, 25_000_000));
        assert_eq!(r.status.parse_errors_total(), 0);
    }

    /// Own and mirrored liquidity: the better price wins each side; a tie
    /// adds sizes (two different resting orders).
    #[test]
    fn o8b_compose_takes_the_better_side_and_adds_a_tie() {
        let own = OwnBbo {
            bid_px_1e6: 400_000,
            bid_qty_1e6: 5_000_000,
            ask_px_1e6: 620_000,
            ask_qty_1e6: 7_000_000,
            seen: 1,
            _pad: [0; 7],
        };
        let other = OwnBbo {
            bid_px_1e6: 380_000,
            bid_qty_1e6: 9_000_000,
            ask_px_1e6: 600_000,
            ask_qty_1e6: 3_000_000,
            seen: 1,
            _pad: [0; 7],
        };
        let c = compose_outcome(&own, &other);
        assert_eq!(
            (c.bid_px_1e6, c.bid_qty_1e6, c.ask_px_1e6, c.ask_qty_1e6),
            (400_000, 8_000_000, 620_000, 16_000_000)
        );
        let c = compose_outcome(&OwnBbo::NONE, &OwnBbo::NONE);
        assert_eq!((c.bid_px_1e6, c.ask_px_1e6), (0, 0));
    }

    /// A reconnect zeroes the rows: the first one-sided push after it is
    /// O8's drop again, never composed against the old connection's book.
    #[test]
    fn o8b_a_reconnect_forgets_the_old_books() {
        let mut r = o8b_rig();
        r.feed(&own_bbo("#26490", T0, Some(("0.0102", "99.0")), None));
        assert_eq!(r.feed(&own_bbo("#26491", T0 + 1, Some(("0.0021", "477.0")), None)).len(), 2);
        r.reconnect();
        assert!(r.feed(&own_bbo("#26491", T0 + 2, Some(("0.0021", "477.0")), None)).is_empty());
    }

    /// An outcome `l2Book` whose ask side is empty is a touch with ask 0 —
    /// before O8b it yielded nothing and the last ask stood.
    #[test]
    fn o8b_an_l2book_with_no_asks_empties_the_touch() {
        use crate::family::rolling_sym;
        let mut r = o8b_rig();
        let t = r.feed(r##"{"channel":"l2Book","data":{"coin":"#26491","time":1792068605360,"levels":[[{"px":"0.81","sz":"25.0","n":1}],[]]}}"##);
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].sym, rolling_sym(0, 1));
        assert_eq!(touch_of(&t[0]), (810_000, 25_000_000, 0, 0));
        // Both sides empty: nothing to say.
        let t = r.feed(r##"{"channel":"l2Book","data":{"coin":"#26491","time":1792068605361,"levels":[[],[]]}}"##);
        assert!(t.is_empty());
    }

    // -----------------------------------------------------------
    // ROLLPAIR — every element of an outcomeMetaUpdates push
    // ROLLWATCH — the roll watchdog
    // -----------------------------------------------------------

    /// 2026-11-16T07:30:00Z, the expiry of the probe's predecessors.
    const T_1116_0730: u64 = 1_794_814_200_000_000_000;

    fn out15(id: u32, und: &str, hhmm: &str) -> HlOutcomeSpec {
        let d = format!(
            "perp:{und}|priceDescription:{und}-USDC perp mark|seconds:60|threshold:100|time:20261116-{hhmm}"
        );
        let mut s = parse_outcome_spec(id, d.as_bytes());
        s.set_venue(Some(crate::family::OUT_VENUE));
        s
    }

    /// A usual shape: BTC/ETH perps (rows 0-1), `out:BTC:15m`
    /// (rows 2-3) bound to 37354, `out:ETH:15m` (rows 4-5) bound to 37353
    /// — both expiring 07:30 — and `out:SOL:15m` (rows 6-7) with NO
    /// instance (the venue lists none). Steady and verified at mono `t0`,
    /// where the wall reads `wall_at_t0`.
    fn out15_driver(t0: u64, wall_at_t0: u64) -> Driver {
        use crate::family::{rolling_sym, HlFamilyKind};
        let mut coins = HlCoinTable::new();
        coins.insert(b"BTC", SYM_BTC).unwrap();
        coins.insert(b"ETH", (4 << 24) | 3).unwrap();
        let mut fams = HlFamilyTable::new();
        for (f, und) in [b"BTC", b"ETH", b"SOL"].iter().enumerate() {
            let r = 2 + 2 * f as u8;
            fams.push(
                HlFamilyKind::Out15m,
                &und[..],
                900,
                [r, r + 1],
                [rolling_sym(f, 0), rolling_sym(f, 1)],
            )
            .unwrap();
            coins.reserve(rolling_sym(f, 0)).unwrap();
            coins.reserve(rolling_sym(f, 1)).unwrap();
        }
        fams.bind(0, &out15(37354, "BTC", "0730"), &mut coins)
            .unwrap();
        fams.bind(1, &out15(37353, "ETH", "0730"), &mut coins)
            .unwrap();
        let mut d = Driver::new(
            7,
            coins,
            crate::HL_STALENESS_BUDGET_NS,
            HL_SUB_ACK_BUDGET_NS,
        );
        d.set_families(
            fams,
            Arc::new(HlRollStatus::new()),
            WallAnchor::new(t0, wall_at_t0),
        );
        verify_at(&mut d, t0);
        d
    }

    fn verify_at(d: &mut Driver, t: u64) {
        d.set_state(State::Steady);
        d.subscribed = true;
        let (e, g) = expected_mask(&d.coins);
        d.expected = e;
        d.expected_global = g;
        d.found = e;
        d.found_global = g;
        d.steady_since_ns = t;
        assert_eq!(session_health(d, &IngressStatus::new(), t), None);
        assert!(d.is_verified());
    }

    /// Feed one push through the real drive path; the roll events are
    /// recorded by the capture and ride the event ring.
    fn feed_meta(d: &mut Driver, status: &IngressStatus, cap: &mut EventRecCap, body: &[u8]) {
        let mut t = TestTransport::with_capacity(64 * 1024);
        let (mut prod, _cons) = ring_pair();
        let (mut etx, _erx) = event_ring_pair();
        inject_text(&mut t, body);
        super::drive_one(
            &mut t,
            d,
            b"h",
            b"/",
            &mut prod,
            &mut etx,
            core_types::event_lane_bit(ChannelId::InstrumentRoll),
            status,
            cap,
        )
        .unwrap();
    }

    fn rolls_of(cap: &EventRecCap) -> Vec<(u32, bool)> {
        cap.events
            .iter()
            .filter(|e| e.channel == ChannelId::InstrumentRoll as u8)
            .map(|e| {
                let (id, _, _, settled) = core_types::unpack_roll_seq(e.venue_seq);
                (id, settled)
            })
            .collect()
    }

    /// The defect F1, on the venue's own bytes: at 07:30:03.585Z one push
    /// carried ETH's successor first and BTC's second. Both families roll
    /// on the session, ETH first, and nothing is counted unmatched or
    /// rejected. (Before ROLLPAIR: ETH rolled, BTC stayed on its expired
    /// instance until a reconnect re-discovered it.)
    #[test]
    fn a_two_element_created_push_rolls_both_families_in_venue_order() {
        let t0 = now_ns();
        let mut d = out15_driver(t0, T_1116_0730 + 3_585_000_000);
        let status = IngressStatus::new();
        let mut cap = EventRecCap::default();
        feed_meta(
            &mut d,
            &status,
            &mut cap,
            crate::tests::PROBE_0730_CREATED_PAIR,
        );
        assert_eq!(
            d.families().get(0).unwrap().live.outcome,
            37363,
            "BTC rolled"
        );
        assert_eq!(
            d.families().get(1).unwrap().live.outcome,
            37362,
            "ETH rolled"
        );
        assert_eq!(
            d.families().get(2).unwrap().live.outcome,
            0,
            "SOL untouched"
        );
        assert_eq!(d.roll_status.rolls_total(), 2);
        assert_eq!(d.roll_status.rolls_ignored_unmatched(), 0);
        assert_eq!(status.parse_errors_total(), 0);
        assert_eq!(rolls_of(&cap), vec![(37362, false), (37363, false)]);
        let meta: Vec<i64> = cap
            .events
            .iter()
            .filter(|e| e.channel == ChannelId::OutcomeMeta as u8)
            .map(|e| e.v0)
            .collect();
        assert_eq!(
            meta,
            vec![OUTCOME_CREATED as i64; 2],
            "one capture row per element"
        );
        // Both successors' coins are subscribed on the wire.
        assert!(d.coins.lookup(b"#373620").is_some() && d.coins.lookup(b"#373630").is_some());
        // And the watchdog has nothing to say about either afterwards.
        let later = t0 + HL_ROLL_OVERDUE_NS + 10_000_000_000;
        feed_fresh_perps(&mut d, later);
        assert_eq!(session_health(&mut d, &status, later), None);
        assert_eq!(d.roll_status.roll_overdue(), 0);
    }

    /// The settled pairs the probe and the raw tap saw (07:45, 08:00):
    /// both instances are flagged settled, in venue order; and a mixed
    /// push applies its settle and its create each to its own family.
    #[test]
    fn settled_pairs_and_mixed_pushes_apply_every_element() {
        let t0 = now_ns();
        let mut d = out15_driver(t0, T_1116_0730 + 3_000_000_000);
        let status = IngressStatus::new();
        let mut cap = EventRecCap::default();
        feed_meta(
            &mut d,
            &status,
            &mut cap,
            crate::tests::PROBE_0730_CREATED_PAIR,
        );
        feed_meta(
            &mut d,
            &status,
            &mut cap,
            crate::tests::PROBE_0745_SETTLED_PAIR,
        );
        assert!(d.families().get(0).unwrap().settled && d.families().get(1).unwrap().settled);
        assert_eq!(
            rolls_of(&cap)[2..],
            [(37363, true), (37362, true)],
            "both settles, BTC first as sent"
        );

        // Mixed: BTC's settle (37354) and ETH's successor in one push.
        let mut d = out15_driver(t0, T_1116_0730 + 3_000_000_000);
        let mut cap = EventRecCap::default();
        let mixed = br##"{"channel":"outcomeMetaUpdates","data":[{"outcomeSettled":37354},{"outcomeCreated":{"outcome":37362,"name":"template:binaryPrice","description":"perp:ETH|priceDescription:ETH-USDC perp mark|seconds:60|threshold:1818.2|time:20261116-0745","sideSpecs":[{"name":"template:Yes"},{"name":"template:No"}],"quoteToken":"USDC","venue":"out","deployerFeeScale":"1.0"}}]}"##;
        feed_meta(&mut d, &status, &mut cap, mixed);
        assert!(d.families().get(0).unwrap().settled, "BTC's settle applied");
        assert_eq!(d.families().get(0).unwrap().live.outcome, 37354);
        assert_eq!(
            d.families().get(1).unwrap().live.outcome,
            37362,
            "ETH rolled"
        );
        assert_eq!(rolls_of(&cap), vec![(37354, true), (37362, false)]);
        assert_eq!(status.parse_errors_total(), 0);
    }

    /// Three elements — another deployer's, then BTC's, then ETH's — each
    /// decided on the table the previous one left: the stranger is counted
    /// unmatched, both families roll.
    #[test]
    fn a_three_element_push_counts_the_stranger_and_rolls_the_rest() {
        let t0 = now_ns();
        let mut d = out15_driver(t0, T_1116_0730 + 3_500_000_000);
        let status = IngressStatus::new();
        let mut cap = EventRecCap::default();
        let three = br##"{"channel":"outcomeMetaUpdates","data":[{"outcomeCreated":{"outcome":37359,"name":"template:binaryPrice","description":"perp:BTC|priceDescription:the Hyperliquid BTC perp trade, 1-minute candle|seconds:180|threshold:64700|time:20261116-0745","sideSpecs":[{"name":"template:Yes"},{"name":"template:No"}],"quoteToken":"USDC","venue":"fox"}},{"outcomeCreated":{"outcome":37363,"name":"template:binaryPrice","description":"perp:BTC|priceDescription:BTC-USDC perp mark|seconds:60|threshold:64747|time:20261116-0745","sideSpecs":[{"name":"template:Yes"},{"name":"template:No"}],"quoteToken":"USDC","venue":"out","deployerFeeScale":"1.0"}},{"outcomeCreated":{"outcome":37362,"name":"template:binaryPrice","description":"perp:ETH|priceDescription:ETH-USDC perp mark|seconds:60|threshold:1818.2|time:20261116-0745","sideSpecs":[{"name":"template:Yes"},{"name":"template:No"}],"quoteToken":"USDC","venue":"out","deployerFeeScale":"1.0"}}]}"##;
        feed_meta(&mut d, &status, &mut cap, three);
        assert_eq!(
            d.roll_status.rolls_ignored_unmatched(),
            1,
            "the `fox` 1-minute market"
        );
        assert_eq!(rolls_of(&cap), vec![(37363, false), (37362, false)]);
        assert_eq!(status.msgs_total(), 3, "one message per element");
        // A repeat of the same push changes nothing: both already held.
        feed_meta(&mut d, &status, &mut cap, three);
        assert_eq!(d.roll_status.rolls_total(), 2);
        assert_eq!(d.roll_status.rolls_ignored_unmatched(), 2);
    }

    /// A malformed element fails as this parser always failed — one parse
    /// error, the push handed to the reject tap once — without losing the
    /// elements before it. The empty array is rejected as before.
    #[test]
    fn a_malformed_element_keeps_the_elements_before_it() {
        #[derive(Default)]
        struct RejCap {
            rej: Vec<Vec<u8>>,
            ev: EventRecCap,
        }
        impl core_types::Capture for RejCap {
            fn event(&mut self, e: &ChannelEvent) {
                self.ev.events.push(*e);
            }
            fn parse_reject(&mut self, _ts: u64, p: &[u8]) {
                self.rej.push(p.to_vec());
            }
        }
        let t0 = now_ns();
        let mut d = out15_driver(t0, T_1116_0730 + 3_500_000_000);
        let status = IngressStatus::new();
        let mut cap = RejCap::default();
        let bad = br##"{"channel":"outcomeMetaUpdates","data":[{"outcomeCreated":{"outcome":37363,"name":"template:binaryPrice","description":"perp:BTC|priceDescription:BTC-USDC perp mark|seconds:60|threshold:64747|time:20261116-0745","venue":"out"}},{"bogus":1},{"outcomeSettled":"##;
        let mut t = TestTransport::with_capacity(64 * 1024);
        let (mut prod, _cons) = ring_pair();
        let (mut etx, _erx) = event_ring_pair();
        inject_text(&mut t, bad);
        super::drive_one(
            &mut t, &mut d, b"h", b"/", &mut prod, &mut etx, 0, &status, &mut cap,
        )
        .unwrap();
        assert_eq!(
            d.families().get(0).unwrap().live.outcome,
            37363,
            "the first element rolled"
        );
        // `{"bogus":1}` is no lifecycle kind; the third never terminates.
        assert_eq!(status.parse_errors_total(), 2);
        assert_eq!(cap.rej, vec![bad.to_vec()], "the whole push, tapped once");

        let empty = br#"{"channel":"outcomeMetaUpdates","data":[]}"#;
        let status = IngressStatus::new();
        inject_text(&mut t, empty);
        super::drive_one(
            &mut t, &mut d, b"h", b"/", &mut prod, &mut etx, 0, &status, &mut cap,
        )
        .unwrap();
        assert_eq!(status.parse_errors_total(), 1);
        assert_eq!(cap.rej.last().unwrap(), &empty.to_vec());
    }

    /// Fresh `l2Book` for every row the monitor still judges, so only
    /// the watchdog can end the session.
    fn feed_fresh_perps(d: &mut Driver, at: u64) {
        let mut row = 0usize;
        while row < d.coins.len() {
            d.staleness.on_l2book(row, at, at);
            row += 1;
        }
    }

    /// ROLLWATCH: no roll came — the session ends `HL_ROLL_OVERDUE_NS`
    /// after the expiry, not a nanosecond before, counted once and
    /// naming the family and its stuck instance.
    #[test]
    fn the_roll_watchdog_fires_after_its_delay_when_no_roll_came() {
        let t0 = now_ns();
        // The expiry (07:30:00Z) falls 1 s after `t0`.
        let mut d = out15_driver(t0, T_1116_0730 - 1_000_000_000);
        let status = IngressStatus::new();
        let exp = t0 + 1_000_000_000;
        let before = exp + HL_ROLL_OVERDUE_NS - 1;
        feed_fresh_perps(&mut d, before - 1_000_000_000);
        assert_eq!(session_health(&mut d, &status, before), None);
        assert_eq!(d.roll_status.roll_overdue(), 0);
        let at = exp + HL_ROLL_OVERDUE_NS;
        assert_eq!(
            session_health(&mut d, &status, at),
            Some(RunResult::RollOverdue)
        );
        assert_eq!(d.roll_status.roll_overdue(), 1);
        assert_eq!(
            d.last_roll_overdue(),
            Some((0, 37354)),
            "BTC, its first row"
        );
        assert_eq!(status.gaps_total(), 0, "not a staleness trip");
    }

    /// ROLLWATCH: both rolls came in time (T+3.5 s) — the watchdog never
    /// fires, however long the session lives; the same with the roll
    /// arriving at T+29 s.
    #[test]
    fn the_roll_watchdog_does_not_fire_when_the_roll_came() {
        for roll_after_s in [3u64, 29] {
            let t0 = now_ns();
            let mut d = out15_driver(t0, T_1116_0730 - 1_000_000_000);
            let status = IngressStatus::new();
            let exp = t0 + 1_000_000_000;
            // The sweep at the expiry puts both families on the watchdog.
            feed_fresh_perps(&mut d, exp);
            assert_eq!(session_health(&mut d, &status, exp + 1), None);
            assert_eq!(d.roll_overdue_ns, exp + HL_ROLL_OVERDUE_NS);
            // The rolls land; the next health pass re-derives the schedule.
            let (mut etx, _erx) = event_ring_pair();
            let mask = core_types::event_lane_bit(ChannelId::InstrumentRoll);
            for (f, spec) in [
                (0usize, out15(37363, "BTC", "0745")),
                (1, out15(37362, "ETH", "0745")),
            ] {
                perform_roll(
                    &mut d,
                    f,
                    &spec,
                    false,
                    &mut etx,
                    mask,
                    &status,
                    &mut NullCapture,
                )
                .unwrap();
            }
            let at = exp + roll_after_s * 1_000_000_000;
            feed_fresh_perps(&mut d, at);
            assert_eq!(session_health(&mut d, &status, at), None);
            assert_eq!(d.roll_overdue_ns, u64::MAX, "nothing expired is bound");
            let mut s = 10u64;
            while s <= 890 {
                let t = exp + s * 1_000_000_000;
                feed_fresh_perps(&mut d, t);
                assert_eq!(
                    session_health(&mut d, &status, t),
                    None,
                    "{s} s after the expiry"
                );
                s += 10;
            }
            assert_eq!(d.roll_status.roll_overdue(), 0);
        }
    }

    /// ROLLWATCH: a family with no instance — SOL, which the venue does
    /// not list, or a family a reconnect retired — is never judged; and
    /// once the watchdog fired, the reconnect retires the stuck family
    /// and it never fires again for it (no loop), even when the
    /// re-discovery finds no successor.
    #[test]
    fn the_roll_watchdog_ignores_families_without_an_instance_and_fires_once() {
        let t0 = now_ns();
        let mut d = out15_driver(t0, T_1116_0730 - 1_000_000_000);
        let status = IngressStatus::new();
        assert_eq!(d.families().get(2).unwrap().live.outcome, 0, "SOL has none");
        // ETH rolls in time; BTC's push is lost.
        let (mut etx, _erx) = event_ring_pair();
        let mask = core_types::event_lane_bit(ChannelId::InstrumentRoll);
        perform_roll(
            &mut d,
            1,
            &out15(37362, "ETH", "0745"),
            false,
            &mut etx,
            mask,
            &status,
            &mut NullCapture,
        )
        .unwrap();
        let exp = t0 + 1_000_000_000;
        let at = exp + HL_ROLL_OVERDUE_NS;
        feed_fresh_perps(&mut d, at);
        assert_eq!(
            session_health(&mut d, &status, at),
            Some(RunResult::RollOverdue)
        );
        assert_eq!(d.last_roll_overdue(), Some((0, 37354)));

        // The caller reconnects: BTC is retired (dead: past its expiry).
        // `reset_for_reconnect` reads the real clock: re-anchor the wall so
        // that "now" is 32 s past the expiry, as on the venue.
        d.wall = WallAnchor::new(now_ns(), T_1116_0730 + 32_000_000_000);
        assert_eq!(d.reset_for_reconnect(9), 1);
        assert_eq!(d.families_awaiting(), 1);
        // Re-discovery found nothing (an empty `/info`): BTC stays vacant.
        assert_eq!(
            d.rebind_dormant(&[], &mut etx, mask, &status, &mut NullCapture),
            0
        );
        let t1 = at + 2_000_000_000;
        verify_at(&mut d, t1);
        let mut s = 0u64;
        while s <= 800 {
            let t = t1 + s * 1_000_000_000;
            feed_fresh_perps(&mut d, t);
            // ROLLRETRY: from 60 s on the session asks to look again; here
            // nobody reconnects, so its budget runs out and it goes quiet.
            let got = session_health(&mut d, &status, t);
            assert!(
                got.is_none() || (s >= 60 && got == Some(RunResult::RollRetry)),
                "{s} s into the new session: {got:?}"
            );
            d.roll_retry_at_ns = if s >= 60 { u64::MAX } else { d.roll_retry_at_ns };
            s += 20;
        }
        assert_eq!(d.roll_status.roll_overdue(), 1, "fired once");
        assert_eq!(d.roll_status.roll_retries(), 1);

        // With the successor listed, the re-discovery binds it instead.
        let mut d = out15_driver(t0, T_1116_0730 - 1_000_000_000);
        feed_fresh_perps(&mut d, at);
        assert_eq!(
            session_health(&mut d, &status, at),
            Some(RunResult::RollOverdue)
        );
        d.wall = WallAnchor::new(now_ns(), T_1116_0730 + 32_000_000_000);
        assert_eq!(d.reset_for_reconnect(9), 2, "both expired, both retired");
        let specs = [out15(37363, "BTC", "0745"), out15(37362, "ETH", "0745")];
        assert_eq!(
            d.rebind_dormant(&specs, &mut etx, mask, &status, &mut NullCapture),
            2
        );
        assert_eq!(d.families().get(0).unwrap().live.outcome, 37363);
        verify_at(&mut d, t1);
        feed_fresh_perps(&mut d, t1 + 100_000_000_000);
        assert_eq!(session_health(&mut d, &status, t1 + 100_000_000_000), None);
    }
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Anton (darkcite)

//! # engine-snapshot
//!
//! RG6 (`docs/regime-and-dashboard-plan.md` §6.1): the engine's
//! observability snapshot and the plumbing that carries it off the
//! engine thread.
//!
//! * [`EngineSnapshot`] — ONE `#[repr(C, align(64))]` `Copy` POD
//!   (≈ 32 KB) holding every dashboard-facing datum: boot identity,
//!   loop counters, latency percentiles, the regime detector's
//!   observables, per-slot strategy counters, the vm's active table
//!   row-by-row, the xmm member, the AI plane, per-venue ingress
//!   health, capture health and the last 64 orders + 64 fills.
//! * [`SnapshotCell`] — the single-writer **seqlock** (generic over
//!   its POD; the `tui` crate's Phase-8a cell, generalized). The
//!   engine thread publishes once per second (one memcpy — the
//!   deliberate, documented copy of plan §8); readers (the `/state`
//!   server thread, the TUI) copy it out under the version bracket.
//! * [`encode_state_json`] — the hand-written JSON writer behind
//!   `GET /state`. No serde, no allocation: it writes straight into
//!   the HTTP response buffer and refuses (never truncates) when the
//!   buffer is too small.
//! * [`RecentRing`] — the fixed order/fill rings the engine keeps for
//!   the `recent` section (the snapshot embeds them by value).
//!
//! ## Doctrine
//!
//! Nothing here runs per tick. The engine's publish is a 1 s timer
//! branch in the cli loop; the JSON encode runs on the server thread.
//! Both are zero-alloc anyway (alloc gate in `crates/bench`) — the
//! snapshot is a plain value, the writer a cursor over a borrowed
//! buffer. Timestamps in the snapshot are ENGINE-MONOTONIC ns; the
//! header carries the wall clock of the same instant so a reader
//! converts (`wall = wall_ns + (t - mono_ns)`).

#![forbid(unsafe_op_in_unsafe_fn)]
#![deny(
    missing_docs,
    unused_imports,
    unused_must_use,
    unreachable_pub,
    clippy::missing_safety_doc,
    clippy::undocumented_unsafe_blocks
)]

mod cell;
mod json;
mod snapshot;

pub use cell::SnapshotCell;
pub use json::{encode_state_json, JsonOverflow, STATE_JSON_MAX};
pub use snapshot::{ BookSnapshot,
    bn_mode_word, congestion_word, deadman_availability_word, halt_reason_word, hold_word,
    sweep_word,
    AiSnapshot, ArmSnapshot, BinanceGwSnapshot, BootInfo, CaptureSnapshot, EngineSnapshot,
    ExecSnapshot, GatewayArmSnapshot, HarSnapshot,
    HcvSnapshot, HyparbSnapshot, IngressSnapshot, LatencySnapshot, LoopCounters, PineSnapshot,
    RecentRing, VmSnapshot, XmmSnapshot, BN_REFUSAL_WORDS, BOOT_TEXT_MAX, HALT_REASON_WORDS,
    HOLD_WORDS, RECENT_FILLS,
    RECENT_ORDERS,
    RESERVED_SLOT_NAME, RETIRED_WHY_UNKNOWN, RETIRED_WHY_WORDS, RUN_DIR_MAX, SLOT_NAMES,
    SNAPSHOT_HYPARB_COINS,
    SNAPSHOT_HYPARB_POOLS, SNAPSHOT_SCHEMA, SNAPSHOT_SLOTS, SNAPSHOT_VENUES, SNAPSHOT_XMM_PERPS,
    VENUE_NAMES,
};

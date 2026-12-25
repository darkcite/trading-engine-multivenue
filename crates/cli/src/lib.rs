// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Anton (darkcite)

//! # cli
//!
//! Orchestration glue for the multivenue trading engine in
//! `--paper` mode. Spawns one ingress thread per external source
//! (Polymarket WSS, Binance WSS, OKX WSS when `--okx-symbols` is
//! set, Deribit WSS when `--deribit-symbols` is set, Hyperliquid
//! WSS when `--hl-coins` is set, Polygon
//! JSON-RPC WSS), pins each to a dedicated
//! CPU core, installs a SIGINT handler that cooperatively shuts the
//! rings down, and drives the engine loop on the main thread.
//!
//! This crate carries the "scaffolding only" code — the actual run-
//! loop bodies live in the four `ingress-*` crates. We deliberately
//! avoid building yet another orchestration framework: it's <600
//! lines of plain stdlib `std::thread`, raw libc affinity calls, and
//! a hand-rolled SIGINT handler.
//!
//! ## Why this lives in a lib (not just the binary)
//!
//! The thread-spawn / pin / SIGINT / drain logic has tests. The
//! binary `multivenue-engine` is a 30-line dispatch shim that calls
//! into here.

#![forbid(unsafe_op_in_unsafe_fn)]
// An absent arm's metric family is empty (`absent/pm_stats.rs`): the loops
// over its words compare against zero.
#![cfg_attr(
    not(all(feature = "arm-polymarket", feature = "arm-jupiter")),
    allow(clippy::absurd_extreme_comparisons)
)]
#![deny(
    missing_docs,
    unused_imports,
    unused_must_use,
    unreachable_pub,
    clippy::missing_safety_doc,
    clippy::undocumented_unsafe_blocks
)]

/// Build profiles: the order arms this binary was built without, and what
/// stands in for them (`Cargo.toml` `[features]`).
pub mod absent;
pub mod audit_pnl;
pub mod audit_replay;
pub mod backtest;
pub mod bin15_boot;
pub mod bin15_live;
/// BX7b: the Binance Demo battery (`exec-smoke --binance … --lifecycle`).
#[cfg(feature = "arm-binance")]
pub mod bn_battery;
/// BX10: the Binance Stocks battery (`exec-smoke --binance equity
/// --lifecycle`) — MAINNET, the operator's to run (ruling S-3).
#[cfg(feature = "arm-binance")]
pub mod bn_equity_battery;
/// BX7b: the Binance Demo tools' shared client (`exec-smoke --binance…`) —
/// the crate's own: the binary reaches it only through the two tools.
#[cfg(feature = "arm-binance")]
pub(crate) mod bn_demo;
#[cfg(feature = "arm-binance")]
pub mod bn_fees;
/// `bn-fees`' default, for the verb's `--help` in a build without the arm.
#[cfg(not(feature = "arm-binance"))]
pub mod bn_fees {
    /// Fills a class needs before its rate is printed.
    pub const FEE_N: u64 = 30;
}
/// `bn_ops`' default, for the verb's `--help` in a build without the arm.
#[cfg(not(feature = "arm-binance"))]
pub mod bn_ops {
    /// The setup's leverage cap.
    pub const DEFAULT_LEVERAGE_CAP: u8 = 20;
}
#[cfg(feature = "arm-binance")]
pub mod bn_live;
#[cfg(not(feature = "arm-binance"))]
#[path = "absent/bn_live.rs"]
pub mod bn_live;
#[cfg(feature = "arm-binance")]
pub mod bn_ops;
/// BX7b: the K-probes on Binance Demo (`exec-smoke --binance-probe`).
#[cfg(feature = "arm-binance")]
pub mod bn_probe;
pub mod capture_catalog;
#[cfg(feature = "arm-hyperevm")]
pub mod evm_live;
#[cfg(feature = "arm-hyperevm")]
pub mod evm_shadow;
#[cfg(feature = "arm-hyperevm")]
pub mod evm_testnet;
pub mod exec_boot;
/// impl-07 T1b: the one `--fee-bps` parser (backtest, `pine`, lane B'3).
pub mod fee_flags;
/// HAR H3.4: `har.toml` + the seeds + the engine's own state → the long-tenor set.
pub mod har_boot;
/// One boot-only `/info` post, shared by every Hyperliquid arm's boot.
pub(crate) mod hl_info;
/// HAR H3.7: the long-tenor state files, rendered and written off the engine thread.
pub mod har_writer;
/// BIN15 H90 L4: the late window's live dust test (`hl-outcome-probe`) —
/// MAINNET, the operator's to run (ruling O-H90-3).
pub mod hl_outcome_probe;
/// B'4 T27: `exec-smoke --perp-probe` — the Hyperliquid perp limits probe
/// (TESTNET; writes `hl-perp-limits.tsv`, which the perp boot requires).
pub mod hl_perp_probe;
/// PMJ J4: `pmj.toml` → slot 11's member (paper).
pub mod pmj_boot;
// TERM M5c: the door and the member rings (O-T17, paper O-T18).
pub mod term_boot;
#[cfg(feature = "arm-jupiter")]
pub mod pmj_dust;
/// PMJ J16: slot 11's gate-line grammar (`PMJ-DUST-GATE: ruled YYYY-MM-DD`),
/// shared with `build.rs` through `include!` — one parser, unit-tested here.
pub mod gate_line;
/// PMJ J16: slot 11's operator checks (`pmj-exec --self-test | --key-check`).
#[cfg(feature = "arm-jupiter")]
pub mod pmj_exec;
/// PMJ J16: slot 11's live boot — the Jupiter arm, jup-gw, the wallet.
#[cfg(feature = "arm-jupiter")]
pub mod pmj_live;
#[cfg(not(feature = "arm-jupiter"))]
#[path = "absent/pmj_live.rs"]
pub mod pmj_live;
pub mod pm15_boot;
#[cfg(feature = "arm-polymarket")]
pub mod pm15_live;
#[cfg(not(feature = "arm-polymarket"))]
#[path = "absent/pm15_live.rs"]
pub mod pm15_live;
#[cfg(feature = "arm-polymarket")]
pub mod pm15_polybolt;
pub mod pm15_probe;
/// HYPARB H5: `hyparb.toml` → the slot-0 member's params.
pub mod hyparb_boot;
#[cfg(feature = "arm-hyperevm")]
pub mod hyparb_live;
#[cfg(not(feature = "arm-hyperevm"))]
#[path = "absent/evm.rs"]
mod absent_evm;
#[cfg(not(feature = "arm-hyperevm"))]
pub use absent_evm::{evm_live, evm_testnet, hyparb_live};
#[cfg(feature = "arm-hyperevm")]
pub mod hyparb_rehearsal;
pub mod options_manifest;
/// XMM XH4i-8: the outcome battery — slot 3's gateway arm on testnet HIP-4
/// (`exec-smoke --hl-outcome --lifecycle --outcome <id>`).
pub mod outcome_battery;
pub mod paper;
/// Slot 9's arm metric words (empty without `arm-polymarket`).
#[cfg(feature = "arm-polymarket")]
pub use exec_polymarket::stats as pm15x_stats;
#[cfg(not(feature = "arm-polymarket"))]
/// Slot 9's arm metric words (empty without `arm-polymarket`).
pub mod pm15x_stats {
    pub use crate::absent::pm_stats::{Stats as PmExecStats, ARM_LEVELS, ARM_NAMES, ARM_WORDS, GW_LEVELS, GW_NAMES, GW_WORDS};
}
/// Slot 11's arm metric words (empty without `arm-jupiter`).
#[cfg(feature = "arm-jupiter")]
pub use exec_jupiter::stats as pmjx_stats;
#[cfg(not(feature = "arm-jupiter"))]
/// Slot 11's arm metric words (empty without `arm-jupiter`).
pub mod pmjx_stats {
    pub use crate::absent::pm_stats::{Stats as JupExecStats, ARM_LEVELS, ARM_NAMES, ARM_WORDS, GW_LEVELS, GW_NAMES, GW_WORDS};
}
/// HC11b: a member's persisted state, rendered and written off the engine
/// thread (the long-tenor series' and slot 7's book).
pub mod persist;
/// impl-07 T11+: `multivenue-engine pine <SUBVERB>` — the tier-1 Pine screener's operator verbs.
pub mod pine;
/// PVM impl-08: the slot-8 (Pine member) boot seam — today the F19 refusal of a requested,
/// unconfigurable slot 8.
pub mod pine_boot;
/// Binance plan PB1 / PB5 / PB9: Pine on Binance USDⓈ-M — live facts from the arm's bound row,
/// the D19 snapshot, the boot rules (dark: nothing arms).
pub mod pine_bn;
/// B'4 T26: the Hyperliquid perp boot state — the router's perp seed (D19) and PL3's rows (dark:
/// nothing arms).
pub mod pine_hl;
/// PVM impl-08 T17: slot 8's `engine_pine_*` family (5 s mirror) and the incident drain / log line.
pub mod pine_metrics;
/// PVM impl-08 T18: the `--pine-tape` writer (`seq.bin`, `decisions.bin`, `set.tsv`).
pub mod pine_tape;
/// PVM impl-08 (R5/R6): slot 8's loop hook — the boot record and the delivery journal.
pub mod pine_delivery;
/// PVM impl-08 T21: `pine-verify`, the 8g-A determinism gate (`VerifyCtx`, eligibility, pooling).
pub mod pine_verify;
pub mod pinning;
/// The recorder build: feeds and capture, no order path.
pub mod recorder;
pub mod regime_boot;
pub mod sigint;
pub mod state_file;
/// PVM B'1 (impl-Bp §3.5): the pine slot's per-lane Trade route, resolved at boot.
pub mod trade_route;
pub mod universe_boot;
/// VRP V5: the VRP member's boot artifacts (`vrp.toml` + `vrp-seed.tsv`).
pub mod vrp_boot;
/// BOOK: switching the limits over every strategy on.
pub mod book_boot;
/// TREND: slot 10's boot artifacts and its account file.
pub mod trend_boot;
/// TREND: the slot-10 member over years of daily bars (`trend-replay`).
pub mod trend_replay;
pub mod xsd_boot;
/// XMM XH4g: the testnet battery (`exec-smoke --hl-perp --lifecycle`).
pub mod xmm_battery;
/// XMM XH1: the slot-6 member's boot (`xmm.toml` → `XmmParams`).
pub mod xmm_boot;
/// XMM XH4f: slot 6's live arm — the Hyperliquid gateway, booted (testnet).
pub mod xmm_live;
/// XMM XH5e: slot 6's preflight — its boot's checks on a flip's files, up to
/// the boot's first network read (`multivenue-engine xmm-preflight`).
pub mod xmm_preflight;
/// HC11: the slot-7 member's boot (`hcv.toml` → `HcvParams`), its
/// calendar reader thread and (HC11b) its book's file.
pub mod hcv_boot;

pub use paper::{
    bn_book_driver, bn_coinm_specs, bn_options_path, bn_usdm_route_slot, bn_usdm_specs,
    boot_discovery, boot_info, build_ai_universe, build_deribit_symbol_table, build_hl_coin_table,
    build_hl_families, build_okx_symbol_table, engine_loop_ev_full, engine_loop_ev_paper,
    engine_loop_rule_tree_full, engine_loop_set_full, extend_deribit_table_with_combos,
    extend_deribit_table_with_options, extend_okx_table_with_options, funding_lane_mask,
    hl_lane_mask, hyperevm_pool_table, join_reverse, log_hl_families, new_capture_run_dir,
    open_events_capture, open_fills_capture, open_latency_capture, open_orders_capture,
    parse_ai_hmac_key, parse_raw_tap_flags, parse_stale_after_ms, signal_shutdown, spawn_ai,
    spawn_binance, spawn_binance_multi, spawn_bybit, spawn_deribit, spawn_hypercall,
    spawn_hyperevm, spawn_hyperliquid, spawn_mexc, spawn_okx, spawn_pm15, spawn_pm5,
    spawn_polymarket, spawn_rpc,
    split_host_port, state_writer, AiIngressCounterIds, AiIngressStatus, BinanceConnSpec,
    BybitConnSpec, CaptureGaugeIds, CaptureMetrics, Consumers, EngineConfig, EngineCounters,
    EngineLoopResult, EngineLoopStats, ExecObs, HcMetricIds, HypercallSpec, IngressCounterIds,
    IngressStatusSet, LatencyDump, LiveDispatcher, LiveDispatcherErr, MexcConnSpec, Observability,
    Pm15MetricIds, RawTapConfig, Rings, RunDirGuard, StrategyPair, WssEndpoint, STRATEGY_SLOTS,
};
pub use pinning::{pin_current_thread_to_core, PinError};
pub use sigint::{install_sigint_handler, shutdown_requested, SHUTDOWN};

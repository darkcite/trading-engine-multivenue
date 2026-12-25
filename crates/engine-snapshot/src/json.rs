// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Anton (darkcite)

//! Hand-written JSON writer for `GET /state` (plan §6.1). No serde, no
//! allocation, no `format!` — a cursor over the caller's buffer with a
//! sticky overflow flag: the body is either complete or refused
//! ([`JsonOverflow`]), never truncated.
//!
//! ## Number law
//!
//! JavaScript reads JSON numbers as f64 — exact only below 2^53. So:
//! counters, masks, small ids and ×1e6 prices/quantities are emitted
//! as NUMBERS; nanosecond timestamps, 64-bit hashes/words/ids
//! (`name_h`, `client_oid`, `order_id`, regime words) are emitted as
//! STRINGS (decimal for stamps and ids, lower-hex for hashes/words).
//! Ages (`*_age_s`) are derived here against the snapshot's own
//! `mono_ns` and emitted as numbers; `-1` = never.
//!
//! The schema is documented field-by-field in
//! `docs/regime-and-dashboard-plan.md` §6.1 and pinned by the
//! byte-exact test in `tests/encode.rs`.

use core_types::{Fill, Order, RegimeWord, REGIME_PROFILES};
use strategy_core::{
    HarSeriesView, RegimeCounters, RegimeRelView, VmRowView, HAR_VIEW_SERIES, HAR_VIEW_TENORS,
    HAR_VIEW_TENORS_D, HAR_VIEW_WEEKDAYS,
};

use crate::snapshot::{
    EngineSnapshot, HarSnapshot, IngressSnapshot, RecentRing, SLOT_NAMES, SNAPSHOT_SLOTS,
    SNAPSHOT_VENUES, VENUE_NAMES,
};

/// The destination buffer was too small for the body. The caller's
/// buffer is the fixed 256 KiB response scratch — this is a sizing
/// bug, surfaced as HTTP 500, never as a truncated body.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct JsonOverflow;

/// Upper bound of a full-snapshot body (256 rows, 64 + 64 recents,
/// every text field at capacity) — the server's response buffer must
/// hold this plus its header budget; `tests/encode.rs` pins it.
/// Schema 3 (S16-5, sixteen slot rows, gates and halt words at their
/// widest) measures 143,064 B: ≈ 20 KiB under the bound.
pub const STATE_JSON_MAX: usize = 160 * 1024;

/// Profile names in `RegimeCounters` index order (only
/// [`REGIME_PROFILES`] are emitted).
const PROFILE_NAMES: [&str; 2] = ["fast", "slow"];

/// Encode `s` as the `/state` JSON body into `dst`; `Ok(len)` or
/// [`JsonOverflow`]. Zero-alloc; ≈ 140 KB for a full snapshot (schema 3).
pub fn encode_state_json(s: &EngineSnapshot, dst: &mut [u8]) -> Result<usize, JsonOverflow> {
    let mut c = Cursor::new(dst);
    c.put(b"{\"v\":");
    c.u64(u64::from(s.schema));
    c.key("seq");
    c.u64(s.seq);

    // --- now ---
    c.key("now");
    c.put(b"{\"mono_ns\":");
    c.u64_str(s.mono_ns);
    c.key("wall_ns");
    c.u64_str(s.wall_ns);
    c.key("uptime_s");
    c.u64(s.mono_ns.saturating_sub(s.boot.boot_mono_ns) / 1_000_000_000);
    c.put(b"}");

    // --- boot ---
    let b = &s.boot;
    c.key("boot");
    c.put(b"{\"pid\":");
    c.u64(u64::from(b.pid));
    c.key("git_sha");
    c.text(b.git_sha());
    c.key("binary_mtime_ns");
    c.u64_str(b.binary_mtime_ns);
    c.key("boot_wall_ns");
    c.u64_str(b.boot_wall_ns);
    c.key("run_epoch_ns");
    c.u64_str(b.run_epoch_ns);
    c.key("run_dir");
    c.text(b.run_dir());
    c.key("strategy");
    c.text(b.strategy_name());
    c.key("strategy_kind");
    c.text(s.strategy_kind());
    c.key("paper");
    c.u64(u64::from(b.paper));
    c.key("requested_mask");
    c.u64(u64::from(b.requested_mask));
    c.key("configured_mask");
    c.u64(u64::from(b.configured_mask));
    c.key("enabled_mask");
    c.u64(u64::from(s.enabled_mask));
    c.key("halted");
    c.u64(u64::from(s.halted));
    c.key("ruleset_hash");
    c.hex(&s.vm.active_hash);
    c.key("ruleset_staged_hash");
    c.hex(&s.vm.staged_hash);
    c.key("xmm_hash");
    c.hex(&b.xmm_hash);
    c.key("xmm_coins");
    c.text(b.xmm_coins());
    c.key("regime_hash");
    c.hex(&b.regime_hash);
    c.key("regime_configured");
    c.u64(u64::from(b.regime_configured));
    c.put(b"}");

    // --- counters ---
    let k = &s.counters;
    c.key("counters");
    c.put(b"{\"iterations\":");
    c.u64(k.iterations);
    c.key("ticks");
    c.u64(k.ticks);
    c.key("signals");
    c.u64(k.signals);
    c.key("fills");
    c.u64(k.fills);
    c.key("events");
    c.u64(k.events);
    c.key("depths");
    c.u64(k.depths);
    c.key("opts");
    c.u64(k.opts);
    c.key("orders_emitted");
    c.u64(k.orders_emitted);
    c.key("orders_dropped");
    c.u64(k.orders_dropped);
    c.key("ai_dispatched");
    c.u64(k.ai_dispatched);
    c.key("ai_drain_malformed");
    c.u64(k.ai_drain_malformed);
    c.put(b"}");

    // --- latency ---
    c.key("latency");
    c.put(b"{");
    let stages: [&[u8]; 3] = [b"ingest", b"decide", b"ack"];
    let mut i = 0usize;
    while i < 3 {
        if i > 0 {
            c.put(b",");
        }
        c.quoted(stages[i]);
        c.put(b":{\"p50_ns\":");
        c.u64(s.latency.p50_ns[i]);
        c.key("p99_ns");
        c.u64(s.latency.p99_ns[i]);
        c.put(b"}");
        i += 1;
    }
    c.put(b"}");

    // --- regime ---
    c.key("regime");
    regime(&mut c, &s.regime, &s.regime_rel, s.mono_ns);

    // --- slots ---
    c.key("slots");
    c.put(b"[");
    let mut slot = 0usize;
    while slot < SNAPSHOT_SLOTS {
        if slot > 0 {
            c.put(b",");
        }
        let sc = &s.slots[slot];
        c.put(b"{\"slot\":");
        c.u64(slot as u64);
        c.key("name");
        c.text(SLOT_NAMES[slot].as_bytes());
        c.key("configured");
        c.u64(u64::from((s.boot.configured_mask >> slot) & 1));
        c.key("enabled");
        c.u64(u64::from((s.enabled_mask >> slot) & 1));
        c.key("gate");
        c.u64(u64::from(s.regime.gates[slot]));
        c.key("label_terms");
        c.u64(u64::from(sc.label_terms));
        c.key("label_off");
        c.u64(u64::from(sc.label_off));
        c.key("orders_emitted");
        c.u64(sc.orders_emitted);
        c.key("orders_dropped");
        c.u64(sc.orders_dropped);
        c.put(b"}");
        slot += 1;
    }
    c.put(b"]");

    // --- vm ---
    let v = &s.vm;
    c.key("vm");
    c.put(b"{\"active_hash\":");
    c.hex(&v.active_hash);
    c.key("staged_hash");
    c.hex(&v.staged_hash);
    c.key("rows_active");
    c.u64(u64::from(v.rows_active));
    c.key("epoch");
    c.u64(u64::from(v.epoch));
    c.key("fires");
    c.u64(v.fires);
    c.key("orders_emitted");
    c.u64(v.orders_emitted);
    c.key("orders_dropped");
    c.u64(v.orders_dropped);
    c.key("commit_dropped");
    c.u64(v.commit_dropped);
    c.key("regime_blocked");
    c.u64(v.regime_blocked);
    c.key("regime_hard_exits");
    c.u64(v.regime_hard_exits);
    c.key("rows");
    c.put(b"[");
    let n = (v.rows_active as usize).min(v.rows.len());
    let mut i = 0usize;
    while i < n {
        if i > 0 {
            c.put(b",");
        }
        vm_row(&mut c, i, &v.rows[i], s.mono_ns);
        i += 1;
    }
    c.put(b"]}");

    // --- xmm (XMM XH3; schema 2 — it replaced `icdp`) ---
    //
    // The counters sit flat in the object (the hyparb precedent); one row
    // per quoted perp, its feed ages against this publish's clock.
    let xm = &s.xmm;
    let xc = &xm.counters;
    c.key("xmm");
    c.put(b"{\"configured\":");
    c.u64(u64::from(xm.n_perps > 0));
    c.key("n_perps");
    c.u64(u64::from(xm.n_perps));
    c.key("placed");
    c.u64(xc.placed);
    c.key("modifies");
    c.u64(xc.modifies);
    c.key("lead_cancels");
    c.u64(xc.lead_cancels);
    c.key("requote_cancels");
    c.u64(xc.requote_cancels);
    c.key("pull_cancels");
    c.u64(xc.pull_cancels);
    c.key("expiry_cancels");
    c.u64(xc.expiry_cancels);
    c.key("gated");
    c.u64(xc.gated);
    c.key("gate_overflow");
    c.u64(xc.gate_overflow);
    c.key("capped");
    c.u64(xc.capped);
    c.key("rejected_alo");
    c.u64(xc.rejected_alo);
    c.key("rejected_other");
    c.u64(xc.rejected_other);
    c.key("canceled");
    c.u64(xc.canceled);
    c.key("filled");
    c.u64(xc.filled);
    c.key("fills");
    c.u64(xc.fills);
    c.key("unmatched");
    c.u64(xc.unmatched);
    c.key("ctx_refused");
    c.u64(xc.ctx_refused);
    c.key("stuck");
    c.u64(xc.stuck);
    // XMM XH4f (D8): the health pulls.
    c.key("blocked_cancels");
    c.u64(xc.blocked_cancels);
    c.key("rtt_cancels");
    c.u64(xc.rtt_cancels);
    c.key("congestion_cancels");
    c.u64(xc.congestion_cancels);
    c.key("health_held");
    c.u64(xc.health_held);
    c.key("busy_deferred");
    c.u64(xc.busy_deferred);
    // XMM XH5d: the ALO priority's bids and the HYPE they committed.
    c.key("priority_places");
    c.u64(xc.priority_places);
    c.key("priority_fee_usd_1e6");
    c.u64(xc.priority_fee_usd_1e6);
    c.key("priority_refused");
    c.u64(xc.priority_refused);
    c.key("perps");
    c.put(b"[");
    let np = (xm.n_perps as usize).min(crate::SNAPSHOT_XMM_PERPS);
    let mut i = 0usize;
    while i < np {
        let r = &xm.perps[i];
        if i > 0 {
            c.put(b",");
        }
        c.put(b"{\"hl_sym\":");
        c.u64(u64::from(r.hl_sym));
        c.key("lead_sym");
        c.u64(u64::from(r.lead_sym));
        c.key("pos_1e6");
        c.i64(r.pos_1e6);
        c.key("touch_bid_1e6");
        c.i64(r.touch_bid_1e6);
        c.key("touch_ask_1e6");
        c.i64(r.touch_ask_1e6);
        c.key("bid_px_1e6");
        c.i64(r.bid_px_1e6);
        c.key("ask_px_1e6");
        c.i64(r.ask_px_1e6);
        c.key("bid_state");
        c.u64(u64::from(r.bid_state));
        c.key("ask_state");
        c.u64(u64::from(r.ask_state));
        c.key("stale_flags");
        c.u64(u64::from(r.stale_flags));
        c.key("lead_age_ms");
        c.age_ms(s.mono_ns, r.lead_rx_ns);
        c.key("fol_age_ms");
        c.age_ms(s.mono_ns, r.fol_rx_ns);
        c.put(b"}");
        i += 1;
    }
    c.put(b"]}");

    // --- hcv (HC11: slot 7, Hypercall S1 — DARK, paper only) ---
    //
    // Flat, like `xmm`'s counters; `configured` is the artifact's
    // presence (its hash — rendered here, the `vrp` precedent, so the
    // pinned `boot` section is unchanged), so an unconfigured member
    // reads all zeros.
    let hc = &s.hcv.counters;
    c.key("hcv");
    c.put(b"{\"configured\":");
    c.u64(u64::from(s.boot.hcv_hash != [0u8; 32]));
    c.key("hash");
    c.hex(&s.boot.hcv_hash);
    c.key("judged");
    c.u64(hc.judged);
    c.key("sells");
    c.u64(hc.sells);
    c.key("buys");
    c.u64(hc.buys);
    c.key("option_fills");
    c.u64(hc.option_fills);
    c.key("hedges");
    c.u64(hc.hedges);
    c.key("hedge_fills");
    c.u64(hc.hedge_fills);
    c.key("unwind_slices");
    c.u64(hc.unwind_slices);
    c.key("settlements");
    c.u64(hc.settlements);
    c.key("settle_fallbacks");
    c.u64(hc.settle_fallbacks);
    c.key("skip_event");
    c.u64(hc.skip_event);
    c.key("skip_stale");
    c.u64(hc.skip_stale);
    c.key("skip_forecast");
    c.u64(hc.skip_forecast);
    c.key("skip_caps");
    c.u64(hc.skip_caps);
    c.key("skip_stopped");
    c.u64(hc.skip_stopped);
    c.key("ctx_refused");
    c.u64(hc.ctx_refused);
    c.key("calendars");
    c.u64(hc.calendars);
    c.key("har_updates");
    c.u64(hc.har_updates);
    c.key("restored");
    c.u64(hc.restored);
    c.key("positions");
    c.i64(hc.positions);
    c.key("vega_abs_usd_1e6");
    c.i64(hc.vega_abs_usd_1e6);
    c.key("pnl_usd_1e6");
    c.i64(hc.pnl_usd_1e6);
    c.key("day_pnl_usd_1e6");
    c.i64(hc.day_pnl_usd_1e6);
    c.key("orphans");
    c.i64(hc.orphans);
    c.key("book_stale");
    c.i64(hc.book_stale);
    c.key("marks_unknown");
    c.i64(hc.marks_unknown);
    c.put(b"}");

    // --- pine (PVM impl-08 T17: slot 8, PAPER ONLY) ---
    //
    // Flat: `configured` is `scripts_loaded > 0`; every `PineCounters` field by its own name, in
    // declaration order. An unconfigured member reads all zeros.
    let pc = &s.pine.counters;
    c.key("pine");
    c.put(b"{\"configured\":");
    c.u64(u64::from(pc.scripts_loaded > 0));
    for (k, v) in pine_fields(pc) {
        c.key(k);
        c.u64(v);
    }
    c.put(b"}");

    // --- exec (E6 c4) ---
    //
    // Additive. `halted` is an ARRAY of reason words rather than a
    // count, because "slot 3 stopped on ws-gap" is the whole answer
    // and a number would send the reader to a table.
    let ex = &s.exec;
    c.key("exec");
    c.put(b"{\"configured\":");
    c.u64(u64::from(ex.configured));
    c.key("seeded");
    c.u64(u64::from(ex.seeded));
    c.key("adopted_from_file");
    c.u64(u64::from(ex.adopted));
    c.key("halt_file_present");
    c.u64(u64::from(ex.file_present));
    c.key("halts");
    c.u64(ex.halts);
    c.key("refused_halted");
    c.u64(ex.refused_halted);
    c.key("refused_unseeded");
    c.u64(ex.refused_unseeded);
    c.key("cancel_all_failures");
    c.u64(ex.cancel_all_failures);
    c.key("cancel_all_stranded");
    c.u64(ex.cancel_all_stranded);
    // E7: the ledger's alarms and the live arm's numbers. Additive.
    c.key("ledger_fills_unbound");
    c.u64(ex.ledger_fills_unbound);
    c.key("ledger_sells_below_zero");
    c.u64(ex.ledger_sells_below_zero);
    c.key("ledger_resting_full");
    c.u64(ex.ledger_resting_full);
    c.key("ledger_resting_ambiguous");
    c.u64(ex.ledger_resting_ambiguous);
    c.key("arm_fills_booked");
    c.u64(ex.arm_fills_booked);
    c.key("arm_fills_dropped");
    c.u64(ex.arm_fills_dropped);
    c.key("arm_fills_unresolved");
    c.u64(ex.arm_fills_unresolved);
    c.key("arm_sent_unanswered");
    c.u64(ex.arm_sent_unanswered);
    c.key("arm_recon_ok");
    c.u64(ex.arm_recon_ok);
    c.key("arm_recon_failed");
    c.u64(ex.arm_recon_failed);
    c.key("arm_recon_drift_legs");
    c.u64(ex.arm_recon_drift_legs);
    c.key("arm_recon_unseen_legs");
    c.u64(ex.arm_recon_unseen_legs);
    c.key("arm_sweep_left");
    c.u64(ex.arm_sweep_left);
    c.key("arm_budget_remaining");
    c.i64(ex.arm_budget_remaining);
    c.key("arm_pnl_anchor_usd_1e6");
    c.i64(ex.arm_pnl_anchor_usd_1e6);
    c.key("arm_session_pnl_usd_1e6");
    c.i64(ex.arm_session_pnl_usd_1e6);
    // BX3: the instrument laws' two refusals and the retirements by
    // `why`, spelled. Additive.
    c.key("refused_short");
    c.u64(ex.refused_short);
    c.key("refused_unpriced");
    c.u64(ex.refused_unpriced);
    c.key("retired");
    c.byte(b'{');
    let mut i = 0usize;
    while i < crate::RETIRED_WHY_WORDS.len() {
        if i > 0 {
            c.byte(b',');
        }
        c.quoted(crate::RETIRED_WHY_WORDS[i].as_bytes());
        c.byte(b':');
        c.u64(ex.retired[i]);
        i += 1;
    }
    c.key("unknown");
    c.u64(ex.retired[crate::RETIRED_WHY_UNKNOWN]);
    c.byte(b'}');
    // BX6: the mark law's two counters, and each venue arm that exists.
    c.key("ledger_marks_refused");
    c.u64(ex.ledger_marks_refused);
    c.key("ledger_marks_expired");
    c.u64(ex.ledger_marks_expired);
    // XMM XH4f (D11): and slot 6's gateway arm, beside it; BX11: and the
    // Binance arm's own words.
    let bn = ex.arms_binance.present != 0;
    let gw = ex.arms_hyperliquid_gw.present != 0;
    let bngw = ex.arms_binance_gw.present != 0;
    if bn || gw || bngw {
        c.key("arms");
        c.byte(b'{');
        let mut first = true;
        if bn {
            member(&mut c, &mut first, b"binance");
            arm_json(&mut c, &ex.arms_binance);
        }
        if bngw {
            member(&mut c, &mut first, b"binance_gw");
            binance_gw_json(&mut c, &ex.arms_binance_gw);
        }
        if gw {
            member(&mut c, &mut first, b"hyperliquid_gw");
            gateway_arm_json(&mut c, &ex.arms_hyperliquid_gw);
        }
        c.byte(b'}');
    }
    c.key("halted");
    c.put(b"[");
    let mut i = 0usize;
    while i < crate::SNAPSHOT_SLOTS {
        if i > 0 {
            c.put(b",");
        }
        c.quoted(crate::halt_reason_word(ex.halted[i]).as_bytes());
        i += 1;
    }
    // O-WSG1: the hold beside the halt — an array of words like it, and
    // its two counters. Additive, after `halted`.
    c.put(b"]");
    c.key("held");
    c.put(b"[");
    let mut i = 0usize;
    while i < crate::SNAPSHOT_SLOTS {
        if i > 0 {
            c.put(b",");
        }
        c.quoted(crate::hold_word(ex.held[i]).as_bytes());
        i += 1;
    }
    c.put(b"]");
    c.key("holds");
    c.u64(ex.holds);
    c.key("refused_held");
    c.u64(ex.refused_held);
    c.put(b"}");

    // --- vrp (P6) ---
    //
    // Additive: `"v":1` stays. The campaign object is what the counters
    // never said — WHICH contract, at what strike, with what on each
    // leg. A naked hedge reads as `opt_qty_1e6 == 0` with
    // `perp_qty_1e6 != 0`; a stuck leg as a non-zero `opt_oid`/
    // `hedge_oid` that does not clear.
    let vr = &s.vrp;
    let vv = &vr.view;
    let vc = &vr.counters;
    c.key("vrp");
    c.put(b"{\"configured\":");
    c.u64(u64::from(vv.configured));
    c.key("hash");
    c.hex(&vv.hash);
    c.key("state_epoch");
    c.u64(vv.state_epoch);
    c.key("regime_offset_1e9");
    c.i64(vv.regime_offset_1e9);
    c.key("last_settle_value_1e6");
    c.i64(vv.last_settle_value_1e6);
    c.key("campaign");
    c.put(b"{\"expiry_ns\":");
    c.u64_str(vv.expiry_ns);
    c.key("sym");
    c.u64(u64::from(vv.selected_sym));
    c.key("strike_1e6");
    c.i64(vv.strike_1e6);
    c.key("right");
    c.u64(u64::from(vv.right));
    c.key("side");
    c.i64(i64::from(vv.side));
    c.key("opt_qty_1e6");
    c.i64(vv.opt_qty_1e6);
    c.key("perp_qty_1e6");
    c.i64(vv.perp_qty_1e6);
    c.key("entry_done");
    c.u64(u64::from(vv.entry_done));
    c.put(b"}");
    c.key("pending");
    c.put(b"{\"opt_oid\":");
    c.u64_str(vv.opt_oid);
    c.key("hedge_oid");
    c.u64_str(vv.hedge_oid);
    c.put(b"}");
    c.key("decisions");
    c.u64(vc.decisions);
    c.key("decisions_late");
    c.u64(vc.decisions_late);
    c.key("holds");
    c.u64(vc.holds);
    c.key("holds_side");
    c.u64(vc.holds_side);
    c.key("holds_cost");
    c.u64(vc.holds_cost);
    c.key("entries_submitted");
    c.u64(vc.entries_submitted);
    c.key("entries");
    c.u64(vc.entries);
    c.key("entries_unfilled");
    c.u64(vc.entries_unfilled);
    c.key("entry_maker_submitted");
    c.u64(vc.entry_maker_submitted);
    c.key("entry_crossed");
    c.u64(vc.entry_crossed);
    c.key("entry_cost_refused");
    c.u64(vc.entry_cost_refused);
    c.key("hedges");
    c.u64(vc.hedges);
    c.key("hedge_unfilled");
    c.u64(vc.hedge_unfilled);
    c.key("hedge_crossed");
    c.u64(vc.hedge_crossed);
    c.key("hedge_abandoned");
    c.u64(vc.hedge_abandoned);
    c.key("fills");
    c.u64(vc.fills);
    c.key("fills_ignored");
    c.u64(vc.fills_ignored);
    c.key("settlements");
    c.u64(vc.settlements);
    c.key("settled_itm");
    c.u64(vc.settled_itm);
    c.key("settled_otm");
    c.u64(vc.settled_otm);
    c.key("settled_unpriced");
    c.u64(vc.settled_unpriced);
    c.key("settle_index_fallback");
    c.u64(vc.settle_index_fallback);
    c.key("iv_median_fallback");
    c.u64(vc.iv_median_fallback);
    c.key("records_ignored");
    c.u64(vc.records_ignored);
    c.key("stale_skips");
    c.u64(vc.stale_skips);
    c.key("no_bounds");
    c.u64(vc.no_bounds);
    c.key("no_selection");
    c.u64(vc.no_selection);
    c.key("select_scans");
    c.u64(vc.select_scans);
    c.key("caps_rejected");
    c.u64(vc.caps_rejected);
    c.key("regime_blocked");
    c.u64(vc.regime_blocked);
    c.key("regime_exits");
    c.u64(vc.regime_exits);
    c.key("killed");
    c.u64(vc.killed);
    c.key("qlike_iv_1e6");
    c.i64(vc.qlike_iv_1e6);
    c.key("qlike_har_1e6");
    c.i64(vc.qlike_har_1e6);
    c.key("qlike_har_beats_iv");
    c.u64(vc.qlike_har_beats_iv);
    c.put(b"}");

    // --- ai ---
    let a = &s.ai;
    c.key("ai");
    c.put(b"{\"cmds\":");
    c.u64(a.cmds);
    c.key("hmac_fail");
    c.u64(a.hmac_fail);
    c.key("protocol_err");
    c.u64(a.protocol_err);
    c.key("malformed");
    c.u64(a.malformed);
    c.key("seq_gap");
    c.u64(a.seq_gap);
    c.key("seq_regress");
    c.u64(a.seq_regress);
    c.key("ring_drops");
    c.u64(a.ring_drops);
    c.key("expired");
    c.u64(a.expired);
    c.key("rejected_conns");
    c.u64(a.rejected_conns);
    c.key("drain_malformed");
    c.u64(a.drain_malformed);
    c.key("enable_refused");
    c.u64(a.enable_refused);
    c.key("ruleset_staged");
    c.u64(a.ruleset_staged);
    c.key("ruleset_committed");
    c.u64(a.ruleset_committed);
    c.key("ruleset_rejected");
    c.u64(a.ruleset_rejected);
    c.key("table_push_fail");
    c.u64(a.table_push_fail);
    c.key("heartbeat_age_s");
    c.age_s(s.mono_ns, a.last_heartbeat_ns);
    c.put(b"}");

    // --- ingress ---
    c.key("ingress");
    c.put(b"[");
    let mut i = 0usize;
    while i < SNAPSHOT_VENUES {
        if i > 0 {
            c.put(b",");
        }
        ingress(&mut c, VENUE_NAMES[i].as_bytes(), &s.ingress[i], s.mono_ns);
        i += 1;
    }
    c.put(b"]");

    // --- capture ---
    let cp = &s.capture;
    c.key("capture");
    c.put(b"{\"fills_records\":");
    c.u64(cp.fills_records);
    c.key("fills_io_errors");
    c.u64(cp.fills_io_errors);
    c.key("orders_records");
    c.u64(cp.orders_records);
    c.key("orders_io_errors");
    c.u64(cp.orders_io_errors);
    c.put(b"}");

    // --- trend ---
    //
    // Additive. The account in USD ×1e6 and the member's tallies, under the
    // names the metrics carry.
    c.key("trend");
    let (levels, tallies) = (s.trend.levels(), s.trend.tallies());
    let mut i = 0;
    while i < levels.len() {
        if i == 0 {
            c.put(b"{\"equity_1e6\":");
        } else {
            c.key(strategy_core::TREND_LEVELS[i]);
        }
        c.i64(levels[i]);
        i += 1;
    }
    let mut i = 0;
    while i < tallies.len() {
        c.key(strategy_core::TREND_TALLIES[i]);
        c.u64(tallies[i]);
        i += 1;
    }
    c.put(b"}");

    // --- book ---
    c.key("book");
    let f = s.book.fields();
    let mut i = 0;
    while i < f.len() {
        if i == 0 {
            c.put(b"{\"on\":");
        } else {
            c.key(f[i].0);
        }
        c.i64(f[i].1);
        i += 1;
    }
    c.put(b"}");

    // --- hyparb (HYPARB H6) ---
    //
    // Additive: `"v":1` stays. The side balance, the basis per pool and
    // the hedge books per coin are read together because the disputed
    // quantities are relationships between them (plan §10).
    let hy = &s.hyparb;
    let hc = &hy.counters;
    c.key("hyparb");
    c.put(b"{\"configured\":");
    c.u64(u64::from(hy.n_pools > 0));
    c.key("n_pools");
    c.u64(u64::from(hy.n_pools));
    c.key("n_coins");
    c.u64(u64::from(hy.n_coins));
    c.key("halted");
    c.u64(hc.halted);
    // The session's marked P&L (go-live 2026-09-24): a level, paper's
    // evidence for gate G1 — the P&L stop is live-only (O-HL5).
    c.key("pnl_session_usd_1e6");
    c.i64(hc.pnl_session_usd_1e6);
    // The counters sit flat in the object (a nested `counters` key would
    // shadow the top-level section of that name).
    c.key("pool_events");
    c.u64(hc.pool_events);
    c.key("pool_refused");
    c.u64(hc.pool_refused);
    c.key("maps_loaded");
    c.u64(hc.maps_loaded);
    c.key("maps_refused");
    c.u64(hc.maps_refused);
    c.key("evaluations");
    c.u64(hc.evaluations);
    c.key("arbs_submitted");
    c.u64(hc.arbs_submitted);
    c.key("arbs_buy");
    c.u64(hc.arbs_buy);
    c.key("arbs_sell");
    c.u64(hc.arbs_sell);
    c.key("skipped_below_min");
    c.u64(hc.skipped_below_min);
    c.key("skipped_not_live");
    c.u64(hc.skipped_not_live);
    c.key("skipped_no_hedge");
    c.u64(hc.skipped_no_hedge);
    c.key("skipped_inflight");
    c.u64(hc.skipped_inflight);
    c.key("skipped_cooldown");
    c.u64(hc.skipped_cooldown);
    c.key("skipped_halted");
    c.u64(hc.skipped_halted);
    c.key("size_capped");
    c.u64(hc.size_capped);
    c.key("amm_fills");
    c.u64(hc.amm_fills);
    c.key("hedges_submitted");
    c.u64(hc.hedges_submitted);
    c.key("hedges_perp");
    c.u64(hc.hedges_perp);
    c.key("hedges_spot");
    c.u64(hc.hedges_spot);
    c.key("hedge_fills");
    c.u64(hc.hedge_fills);
    c.key("hedges_missed");
    c.u64(hc.hedges_missed);
    c.key("flattens_submitted");
    c.u64(hc.flattens_submitted);
    c.key("inventory_breaches");
    c.u64(hc.inventory_breaches);
    c.key("orders_dropped");
    c.u64(hc.orders_dropped);
    c.key("gas_charged_usd_1e6");
    c.i64(hc.gas_charged_usd_1e6);
    c.key("pnl_predicted_usd_1e6");
    c.i64(hc.pnl_predicted_usd_1e6);
    c.key("amm_notional_usd_1e6");
    c.i64(hc.amm_notional_usd_1e6);
    c.key("funding_earned_usd_1e6");
    c.i64(hc.funding_earned_usd_1e6);
    c.key("pools");
    c.put(b"[");
    let np = (hy.n_pools as usize).min(crate::SNAPSHOT_HYPARB_POOLS);
    let mut i = 0usize;
    while i < np {
        let r = &hy.pools[i];
        if i > 0 {
            c.put(b",");
        }
        c.put(b"{\"sym\":");
        c.u64(u64::from(r.sym));
        c.key("live");
        c.u64(u64::from(r.live));
        c.key("map_ok");
        c.u64(u64::from(r.map_ok));
        c.key("hedge_venue");
        c.u64(u64::from(r.hedge_venue));
        c.key("fee_pips");
        c.u64(u64::from(r.fee_pips));
        c.key("mid_1e6");
        c.i64(r.mid_1e6);
        c.key("basis_bps_1e6");
        c.i64(r.basis_bps_1e6);
        c.key("arbs");
        c.u64(r.arbs);
        c.key("pnl_predicted_usd_1e6");
        c.i64(r.pnl_predicted_usd_1e6);
        c.put(b"}");
        i += 1;
    }
    c.put(b"]");
    c.key("coins");
    c.put(b"[");
    let nc = (hy.n_coins as usize).min(crate::SNAPSHOT_HYPARB_COINS);
    let mut i = 0usize;
    while i < nc {
        let r = &hy.coins[i];
        if i > 0 {
            c.put(b",");
        }
        c.put(b"{\"perp_sym\":");
        c.u64(u64::from(r.perp_sym));
        c.key("spot_sym");
        c.u64(u64::from(r.spot_sym));
        c.key("perp_depth_usd_1e6");
        c.i64(r.perp_depth_usd_1e6);
        c.key("spot_depth_usd_1e6");
        c.i64(r.spot_depth_usd_1e6);
        c.key("perp_cost_bps_1e6");
        c.i64(r.perp_cost_bps_1e6);
        c.key("spot_cost_bps_1e6");
        c.i64(r.spot_cost_bps_1e6);
        c.key("inventory_1e6");
        c.i64(r.inventory_1e6);
        c.key("perp_pos_1e6");
        c.i64(r.perp_pos_1e6);
        c.key("funding_1e9");
        c.i64(r.funding_1e9);
        c.put(b"}");
        i += 1;
    }
    c.put(b"]}");

    // --- har (HAR H3.5) ---
    //
    // Additive (`"v"` does not move). One row per long-tenor series: at the
    // nine panel tenors the raw fold AND the fit (plan law L2 — neither
    // hides the other), the pairs behind the fit, and the day census
    // that says whether any of it is current (`day_age_s` > 26 h =
    // "not recalibrating").
    c.key("har");
    har(&mut c, &s.har, s.wall_ns);

    // --- recent ---
    c.key("recent");
    c.put(b"{\"orders_total\":");
    c.u64(s.recent_orders.total);
    c.key("orders");
    recent_orders(&mut c, &s.recent_orders, s.mono_ns);
    c.key("fills_total");
    c.u64(s.recent_fills.total);
    c.key("fills");
    recent_fills(&mut c, &s.recent_fills, s.mono_ns);
    c.put(b"}}");

    c.finish()
}

fn regime(c: &mut Cursor<'_>, r: &RegimeCounters, rel: &RegimeRelView, mono_ns: u64) {
    c.put(b"{\"configured\":");
    c.u64(u64::from(r.configured));
    c.key("minutes_judged");
    c.u64(r.minutes_judged);
    c.key("seed_rows");
    c.u64(r.seed_rows);
    c.key("declared_total");
    c.u64(r.declared_total);
    c.key("gate_changes");
    c.u64(r.gate_changes);
    c.key("gates");
    c.put(b"[");
    let mut slot = 0usize;
    while slot < SNAPSHOT_SLOTS {
        if slot > 0 {
            c.put(b",");
        }
        c.u64(u64::from(r.gates[slot]));
        slot += 1;
    }
    c.put(b"]");
    c.key("profiles");
    c.put(b"[");
    let mut p = 0usize;
    while p < REGIME_PROFILES {
        if p > 0 {
            c.put(b",");
        }
        c.put(b"{\"name\":");
        c.text(PROFILE_NAMES[p].as_bytes());
        c.key("measured");
        word(c, r.measured[p]);
        c.key("declared");
        word(c, r.declared[p]);
        c.key("effective");
        word(c, r.effective[p]);
        c.key("declared_age_s");
        c.age_s(mono_ns, r.declared_ts_ns[p]);
        c.key("declared_ttl_s");
        c.u64(r.declared_ttl_ns[p] / 1_000_000_000);
        c.key("disagree");
        c.u64(r.disagree[p]);
        c.key("flips");
        c.put(b"[");
        let mut d = 0usize;
        while d < 8 {
            if d > 0 {
                c.put(b",");
            }
            c.u64(r.flips[p][d]);
            d += 1;
        }
        c.put(b"]");
        c.key("raw");
        c.put(b"{\"present\":");
        c.u64(u64::from(r.raw_present[p]));
        c.key("ret_bps_1e9");
        c.i64(r.raw[p][0]);
        c.key("er_1e9");
        c.i64(r.raw[p][1]);
        c.key("rv_bps_1e9");
        c.i64(r.raw[p][2]);
        c.key("stretch_1e9");
        c.i64(r.raw[p][3]);
        c.put(b"}}");
        p += 1;
    }
    c.put(b"]");
    c.key("rel");
    c.put(b"{\"syms\":[");
    let n = (rel.n as usize).min(rel.syms.len());
    let mut i = 0usize;
    while i < n {
        if i > 0 {
            c.put(b",");
        }
        c.u64(u64::from(rel.syms[i]));
        i += 1;
    }
    c.put(b"]");
    let mut p = 0usize;
    while p < REGIME_PROFILES {
        c.put(b",");
        c.quoted(PROFILE_NAMES[p].as_bytes());
        c.put(b":[");
        let mut i = 0usize;
        while i < n {
            if i > 0 {
                c.put(b",");
            }
            c.u64(u64::from(rel.rel[p][i]));
            i += 1;
        }
        c.put(b"]");
        p += 1;
    }
    c.put(b"}}");
}

/// The `har` object. `day_age_s` is WALL-derived — a UTC day is wall
/// time — against the snapshot's own `wall_ns`: whole seconds since the
/// newest closed day ended (its next midnight); `-1` = no closed day.
fn har(c: &mut Cursor<'_>, h: &HarSnapshot, wall_ns: u64) {
    let k = &h.counters;
    c.put(b"{\"configured\":");
    c.u64(u64::from(h.n));
    c.key("hash");
    c.hex(&h.hash);
    c.key("dropped");
    c.u64(u64::from(h.dropped));
    // Flat, like `hyparb`'s: a nested `counters` key would shadow the
    // top-level section of that name.
    c.key("minutes_rolled");
    c.u64(k.minutes_rolled);
    c.key("closes");
    c.u64(k.closes);
    c.key("day_closes");
    c.u64(k.day_closes);
    c.key("held");
    c.u64(k.held);
    c.key("forced");
    c.u64(k.forced);
    c.key("day_close_ns_max");
    c.u64(k.day_close_ns_max);
    c.key("day_close_ns_last");
    c.u64(k.day_close_ns_last);
    c.key("epoch");
    c.u64(k.epoch);
    c.key("tenors_d");
    c.put(b"[");
    let mut t = 0usize;
    while t < HAR_VIEW_TENORS {
        if t > 0 {
            c.put(b",");
        }
        c.u64(u64::from(HAR_VIEW_TENORS_D[t]));
        t += 1;
    }
    c.put(b"]");
    c.key("series");
    c.put(b"[");
    let n = (h.n as usize).min(HAR_VIEW_SERIES);
    let wall_ms = wall_ns / 1_000_000;
    let mut i = 0usize;
    while i < n {
        if i > 0 {
            c.put(b",");
        }
        har_series(c, &h.series[i], wall_ms);
        i += 1;
    }
    c.put(b"]}");
}

fn har_series(c: &mut Cursor<'_>, v: &HarSeriesView, wall_ms: u64) {
    c.put(b"{\"name\":");
    c.text(v.name());
    c.key("feed");
    c.u64(u64::from(v.feed));
    c.key("warm");
    c.u64(u64::from(v.warm));
    c.key("days");
    c.u64(u64::from(v.days));
    c.key("empty_days");
    c.u64(u64::from(v.empty_days));
    c.key("gaps");
    c.u64(v.gaps);
    c.key("newest_day_ms");
    c.u64(v.newest_day_ms);
    c.key("day_age_s");
    if v.newest_day_ms == 0 {
        c.put(b"-1");
    } else {
        let closed_ms = v.newest_day_ms.saturating_add(86_400_000);
        c.u64(wall_ms.saturating_sub(closed_ms) / 1_000);
    }
    c.key("last_min_ms");
    c.u64(v.last_min_ms);
    c.key("open_minutes");
    c.u64(u64::from(v.open_minutes));
    c.key("epoch");
    c.u64(v.epoch);
    c.key("raw_1e6");
    i32_array(c, &v.raw_1e6);
    c.key("fit_1e6");
    i32_array(c, &v.fit_1e6);
    c.key("pairs");
    c.put(b"[");
    let mut t = 0usize;
    while t < HAR_VIEW_TENORS {
        if t > 0 {
            c.put(b",");
        }
        c.u64(u64::from(v.pairs[t]));
        t += 1;
    }
    c.put(b"]");
    c.key("fitted");
    bits(c, v.fitted);
    c.key("fit_beats_raw");
    bits(c, v.fit_beats_raw);
    c.key("weekday_1e6");
    i32_array(c, &v.weekday_1e6);
    c.key("weekday_n");
    c.put(b"[");
    let mut w = 0usize;
    while w < HAR_VIEW_WEEKDAYS {
        if w > 0 {
            c.put(b",");
        }
        c.u64(u64::from(v.weekday_n[w]));
        w += 1;
    }
    c.put(b"]}");
}

/// `[a,b,…]` of signed values.
fn i32_array(c: &mut Cursor<'_>, a: &[i32]) {
    c.put(b"[");
    let mut i = 0usize;
    while i < a.len() {
        if i > 0 {
            c.put(b",");
        }
        c.i64(i64::from(a[i]));
        i += 1;
    }
    c.put(b"]");
}

/// A weight pool as `,"<key>":{"used":…,"max":…}` (the gateway's three:
/// the futures', options' and, BX13, spot's).
fn used_max(c: &mut Cursor<'_>, key: &str, used: u64, max: u64) {
    c.key(key);
    c.put(b"{\"used\":");
    c.u64(used);
    c.key("max");
    c.u64(max);
    c.byte(b'}');
}

/// A per-tenor bit mask as `[0|1, …]`, tenor order.
fn bits(c: &mut Cursor<'_>, mask: u16) {
    c.put(b"[");
    let mut t = 0usize;
    while t < HAR_VIEW_TENORS {
        if t > 0 {
            c.put(b",");
        }
        c.byte(b'0' + ((mask >> t) & 1) as u8);
        t += 1;
    }
    c.put(b"]");
}

/// A regime word: its raw hex plus the seven dimension bytes (the
/// page decodes names with the `core_types::regime` byte map).
fn word(c: &mut Cursor<'_>, w: RegimeWord) {
    c.put(b"{\"hex\":");
    c.hex(&w.0.to_be_bytes());
    c.key("dims");
    c.put(b"[");
    let mut d = 0u8;
    while d < 7 {
        if d > 0 {
            c.put(b",");
        }
        c.u64(u64::from(w.dim(d)));
        d += 1;
    }
    c.put(b"]}");
}

fn vm_row(c: &mut Cursor<'_>, idx: usize, r: &VmRowView, mono_ns: u64) {
    c.put(b"{\"i\":");
    c.u64(idx as u64);
    c.key("name_h");
    c.hex(&r.name_h.to_be_bytes());
    c.key("sym");
    c.u64(u64::from(r.sym));
    c.key("ref_sym");
    c.u64(u64::from(r.ref_sym));
    c.key("flags");
    c.u64(u64::from(r.flags));
    c.key("family");
    c.u64(u64::from(r.family));
    c.key("gate");
    c.u64(u64::from(r.gate));
    c.key("regime_off");
    c.u64(u64::from(r.regime_off));
    c.key("state");
    c.u64(u64::from(r.state));
    c.key("side");
    c.u64(u64::from(r.side));
    c.key("entry_sign");
    c.i64(i64::from(r.entry_sign));
    c.key("entry_px_1e6");
    c.i64(r.entry_px_1e6);
    c.key("qty_sym_1e6");
    c.i64(r.qty_sym_1e6);
    c.key("entry_ts_ns");
    c.u64_str(r.entry_ts_ns);
    c.key("age_s");
    c.age_s(mono_ns, r.entry_ts_ns);
    c.put(b"}");
}

fn ingress(c: &mut Cursor<'_>, name: &[u8], g: &IngressSnapshot, mono_ns: u64) {
    c.put(b"{\"venue\":");
    c.text(name);
    c.key("state");
    c.u64(u64::from(g.state));
    c.key("last_tick_age_s");
    c.age_s(mono_ns, g.last_tick_ns);
    c.key("ticks");
    c.u64(g.ticks);
    c.key("msgs");
    c.u64(g.msgs);
    c.key("reconnects");
    c.u64(g.reconnects);
    c.key("ring_drops");
    c.u64(g.ring_drops);
    c.key("stale_ticks");
    c.u64(g.stale_ticks);
    c.key("parse_errors");
    c.u64(g.parse_errors);
    c.key("gaps");
    c.u64(g.gaps);
    c.key("sub_drops");
    c.u64(g.sub_drops);
    c.key("feed_delay_ema_ms");
    c.u64(u64::from(g.feed_delay_ema_ms));
    c.put(b"}");
}

/// BX6: one venue arm's object in `exec.arms`.
fn arm_json(c: &mut Cursor<'_>, a: &crate::ArmSnapshot) {
    c.put(b"{\"submitted\":");
    c.u64(a.submitted);
    c.key("rejected");
    c.u64(a.rejected);
    c.key("ioc_missed");
    c.u64(a.ioc_missed);
    c.key("refused_local");
    c.u64(a.refused_local);
    c.key("refused_stale");
    c.u64(a.refused_stale);
    c.key("sent_unanswered");
    c.u64(a.sent_unanswered);
    c.key("fills_booked");
    c.u64(a.fills_booked);
    c.key("fills_unresolved");
    c.u64(a.fills_unresolved);
    c.key("fills_foreign");
    c.u64(a.fills_foreign);
    c.key("fills_dropped");
    c.u64(a.fills_dropped);
    c.key("fills_unowned");
    c.u64(a.fills_unowned);
    c.key("recon_ok");
    c.u64(a.recon_ok);
    c.key("recon_failed");
    c.u64(a.recon_failed);
    c.key("recon_drift_legs");
    c.u64(a.recon_drift_legs);
    c.key("recon_unseen_legs");
    c.u64(a.recon_unseen_legs);
    c.key("sweep_left");
    c.u64(a.sweep_left);
    c.key("sweep_stalled");
    c.u64(a.sweep_stalled);
    c.key("cancel_all_unqueued");
    c.u64(a.cancel_all_unqueued);
    c.key("ws_reconnects");
    c.u64(a.ws_reconnects);
    c.key("ws_connect_failures");
    c.u64(a.ws_connect_failures);
    c.key("pnl_anchor_usd_1e6");
    c.i64(a.pnl_anchor_usd_1e6);
    c.key("session_pnl_usd_1e6");
    c.i64(a.session_pnl_usd_1e6);
    c.put(b"}");
}

/// One member's key in an object whose members are optional: a comma
/// before every one but the first.
fn member(c: &mut Cursor<'_>, first: &mut bool, name: &[u8]) {
    if !*first {
        c.byte(b',');
    }
    *first = false;
    c.quoted(name);
    c.byte(b':');
}

/// BX11: the Binance arm's own words — the words spelled, a heartbeat not
/// yet seen as `-1`, the refusals by reason as one object.
fn binance_gw_json(c: &mut Cursor<'_>, b: &crate::BinanceGwSnapshot) {
    c.put(b"{\"slot\":");
    c.u64(u64::from(b.slot));
    c.key("ready");
    c.u64(u64::from(b.ready));
    c.key("order_up");
    c.u64(u64::from(b.order_up));
    c.key("user_up");
    c.u64(u64::from(b.user_up));
    c.key("deadman_ok");
    c.u64(u64::from(b.deadman_ok));
    c.key("clock_ok");
    c.u64(u64::from(b.clock_ok));
    c.key("anchor_unsaved");
    c.u64(u64::from(b.anchor_unsaved));
    c.key("mode");
    c.quoted(crate::bn_mode_word(b.account_mode).as_bytes());
    c.key("demo");
    c.u64(u64::from(b.demo));
    c.key("congestion");
    c.quoted(crate::congestion_word(b.congestion).as_bytes());
    c.key("halt_reason");
    c.u64(b.halt_reason);
    c.key("sweep");
    c.quoted(crate::sweep_word(b.sweep).as_bytes());
    c.key("in_flight");
    c.u64(b.in_flight);
    c.key("in_doubt");
    c.u64(b.in_doubt);
    c.key("in_doubt_raised");
    c.u64(b.in_doubt_raised);
    c.key("jobs_dropped");
    c.u64(b.jobs_dropped);
    c.key("fills_deferred");
    c.u64(b.fills_deferred);
    c.key("journal_dropped");
    c.u64(b.journal_dropped);
    c.key("cancels_owed");
    c.u64(b.cancels_owed);
    c.key("quiet");
    c.u64(b.quiet);
    c.key("quiet_left_ms");
    c.u64(b.quiet_left_ms);
    c.key("dns_reresolved");
    c.u64(b.dns_reresolved);
    c.key("events_other");
    c.u64(b.events_other);
    c.key("budget_obs");
    c.u64(b.budget_obs);
    c.key("locks");
    c.u64(b.locks);
    c.key("scan_failed");
    c.u64(b.scan_failed);
    c.key("evt_unknown");
    c.u64(b.evt_unknown);
    c.key("cancels_refused");
    c.u64(b.cancels_refused);
    c.key("modifies_refused");
    c.u64(b.modifies_refused);
    c.key("sweeps_stranded");
    c.u64(b.sweeps_stranded);
    c.key("heartbeat_age_ms");
    c.i64(i64::try_from(b.heartbeat_age_ms).unwrap_or(-1));
    c.key("clock_offset_ms");
    c.i64(b.clock_offset_ms);
    used_max(c, "weight", b.weight_used, b.weight_max);
    used_max(c, "opt_weight", b.opt_weight_used, b.opt_weight_max);
    // BX13 (R2-4, R2-2, R3-1): spot's own pool, spot's day, held cycles.
    used_max(c, "spot_weight", b.spot_weight_used, b.spot_weight_max);
    c.key("spot_day");
    c.put(b"{\"unfilled\":");
    c.u64(b.spot_day_unfilled);
    c.key("cap");
    c.u64(b.spot_day_cap);
    c.key("sell_cap");
    c.u64(b.spot_sell_cap);
    c.key("seeded");
    c.u64(b.spot_day_seeded);
    c.byte(b'}');
    c.key("recon_held");
    c.u64(b.recon_held);
    c.key("orders_10s");
    c.put(b"{\"used\":");
    c.u64(b.orders_10s_used);
    c.key("cap");
    c.u64(b.orders_10s_cap);
    c.byte(b'}');
    c.key("orders_1m");
    c.put(b"{\"used\":");
    c.u64(b.orders_1m_used);
    c.key("cap");
    c.u64(b.orders_1m_cap);
    c.byte(b'}');
    c.key("margin_usdm_1e6");
    c.i64(b.margin_usdm_1e6);
    c.key("margin_coinm_1e6");
    c.i64(b.margin_coinm_1e6);
    c.key("margin_options_1e6");
    c.i64(b.margin_options_1e6);
    c.key("owned_rows");
    c.u64(b.owned_rows);
    c.key("post_rtt_p99_ns");
    c.u64(b.post_rtt_p99_ns);
    c.key("refused");
    c.byte(b'{');
    let mut i = 0;
    while i < b.refused.len() {
        if i > 0 {
            c.byte(b',');
        }
        c.quoted(crate::BN_REFUSAL_WORDS[i].as_bytes());
        c.byte(b':');
        c.u64(u64::from(b.refused[i]));
        i += 1;
    }
    c.byte(b'}');
    c.byte(b'}');
}

/// XMM XH4f (D11): slot 6's gateway arm — its words spelled, a heartbeat
/// not yet seen as `-1`.
fn gateway_arm_json(c: &mut Cursor<'_>, g: &crate::GatewayArmSnapshot) {
    c.put(b"{\"slot\":");
    c.u64(u64::from(g.slot));
    c.key("ready");
    c.u64(u64::from(g.ready));
    c.key("ws_up");
    c.u64(u64::from(g.ws_up));
    c.key("congestion");
    c.quoted(crate::congestion_word(g.congestion).as_bytes());
    c.key("health_blocked");
    c.u64(g.health_blocked);
    c.key("halt_reason");
    c.u64(g.halt_reason);
    c.key("open_orders");
    c.u64(g.open_orders);
    c.key("in_flight");
    c.u64(g.in_flight);
    c.key("heartbeat_age_ms");
    c.i64(i64::try_from(g.heartbeat_age_ms).unwrap_or(-1));
    c.key("rtt_worst_ns");
    c.u64(g.rtt_worst_ns);
    c.key("pushed");
    c.u64(g.pushed);
    c.key("rejects");
    c.u64(g.rejects);
    c.key("alo_rejects");
    c.u64(g.alo_rejects);
    c.key("refused_local");
    c.u64(g.refused_local);
    c.key("refused_budget");
    c.u64(g.refused_budget);
    c.key("refused_leverage");
    c.u64(g.refused_leverage);
    c.key("throttled");
    c.u64(g.throttled);
    c.key("fills");
    c.u64(g.fills);
    c.key("fills_crossed");
    c.u64(g.fills_crossed);
    c.key("fees_1e8");
    c.i64(g.fees_1e8);
    c.key("unknown_orders");
    c.u64(g.unknown_orders);
    c.key("day_unreadable");
    c.u64(g.day_unreadable);
    c.key("post_timeouts");
    c.u64(g.post_timeouts);
    c.key("reconnects");
    c.u64(g.reconnects);
    c.key("ttl_cancels");
    c.u64(g.ttl_cancels);
    c.key("budget_known");
    c.u64(u64::from(g.budget_known));
    c.key("budget_remaining");
    c.i64(g.budget_remaining);
    c.key("leverage_dark");
    c.u64(u64::from(g.leverage_dark));
    c.key("deadman");
    c.put(b"{\"availability\":");
    c.quoted(crate::deadman_availability_word(g.dm_availability).as_bytes());
    c.key("deadline_ms");
    c.u64(g.dm_deadline_ms);
    c.byte(b'}');
    c.key("shutdown_unconfirmed");
    c.u64(g.shutdown_unconfirmed);
    c.byte(b'}');
}

fn recent_orders<const N: usize>(c: &mut Cursor<'_>, r: &RecentRing<Order, N>, mono_ns: u64) {
    c.put(b"[");
    let n = r.len();
    let mut k = 0usize;
    while k < n {
        if k > 0 {
            c.put(b",");
        }
        // `oldest_first(k)` is `Some` for every `k < len()`.
        if let Some(o) = r.oldest_first(k) {
            c.put(b"{\"ts_ns\":");
            c.u64_str(o.ts_ns);
            c.key("age_s");
            c.age_s(mono_ns, o.ts_ns);
            c.key("slot");
            c.u64(u64::from(o.strategy_id));
            c.key("venue");
            c.u64(u64::from(o.venue));
            c.key("sym");
            c.u64(u64::from(o.sym));
            c.key("side");
            c.u64(o.side as u64);
            c.key("kind");
            c.u64(u64::from(o.kind));
            c.key("px_1e6");
            c.i64(o.px.raw());
            c.key("qty_1e6");
            c.i64(o.qty.raw());
            c.key("oid");
            c.u64_str(o.client_oid);
            c.key("ttl_ns");
            c.u64_str(o.ttl_ns);
            c.put(b"}");
        }
        k += 1;
    }
    c.put(b"]");
}

fn recent_fills<const N: usize>(c: &mut Cursor<'_>, r: &RecentRing<Fill, N>, mono_ns: u64) {
    c.put(b"[");
    let n = r.len();
    let mut k = 0usize;
    while k < n {
        if k > 0 {
            c.put(b",");
        }
        if let Some(f) = r.oldest_first(k) {
            c.put(b"{\"ts_ns\":");
            c.u64_str(f.ts_ns);
            c.key("age_s");
            c.age_s(mono_ns, f.ts_ns);
            c.key("sym");
            c.u64(u64::from(f.sym));
            c.key("side");
            c.u64(f.side as u64);
            c.key("px_1e6");
            c.i64(f.px.raw());
            c.key("qty_1e6");
            c.i64(f.qty.raw());
            c.key("oid");
            c.u64_str(f.order_id);
            c.put(b"}");
        }
        k += 1;
    }
    c.put(b"]");
}

// -----------------------------------------------------------------
// Cursor — sticky-overflow byte writer
// -----------------------------------------------------------------

struct Cursor<'a> {
    buf: &'a mut [u8],
    pos: usize,
    overflow: bool,
}

impl<'a> Cursor<'a> {
    #[inline]
    fn new(buf: &'a mut [u8]) -> Self {
        Self {
            buf,
            pos: 0,
            overflow: false,
        }
    }

    #[inline]
    fn put(&mut self, src: &[u8]) {
        let end = self.pos.saturating_add(src.len());
        if end > self.buf.len() {
            self.overflow = true;
            return;
        }
        self.buf[self.pos..end].copy_from_slice(src);
        self.pos = end;
    }

    #[inline]
    fn byte(&mut self, b: u8) {
        if self.pos >= self.buf.len() {
            self.overflow = true;
            return;
        }
        self.buf[self.pos] = b;
        self.pos += 1;
    }

    /// `,"key":` — every key but the first of an object.
    #[inline]
    fn key(&mut self, k: &str) {
        self.put(b",\"");
        self.put(k.as_bytes());
        self.put(b"\":");
    }

    /// `"bytes"` — a key or a name that needs no escaping (ASCII
    /// identifiers only).
    #[inline]
    fn quoted(&mut self, s: &[u8]) {
        self.byte(b'"');
        self.put(s);
        self.byte(b'"');
    }

    /// A JSON string with `"`, `\` and control bytes escaped (paths
    /// and free text; ASCII-safe — non-ASCII bytes pass through, which
    /// is valid when the source was UTF-8, as every text field is).
    fn text(&mut self, s: &[u8]) {
        self.byte(b'"');
        let mut i = 0usize;
        while i < s.len() {
            let b = s[i];
            match b {
                b'"' => self.put(b"\\\""),
                b'\\' => self.put(b"\\\\"),
                b'\n' => self.put(b"\\n"),
                b'\r' => self.put(b"\\r"),
                b'\t' => self.put(b"\\t"),
                0..=0x1F => {
                    self.put(b"\\u00");
                    self.byte(HEX[(b >> 4) as usize]);
                    self.byte(HEX[(b & 0xF) as usize]);
                }
                _ => self.byte(b),
            }
            i += 1;
        }
        self.byte(b'"');
    }

    /// Decimal u64, max 20 chars.
    fn u64(&mut self, mut v: u64) {
        if v == 0 {
            self.byte(b'0');
            return;
        }
        let mut tmp = [0u8; 20];
        let mut i = tmp.len();
        while v > 0 {
            i -= 1;
            tmp[i] = b'0' + (v % 10) as u8;
            v /= 10;
        }
        self.put(&tmp[i..]);
    }

    /// Decimal i64.
    fn i64(&mut self, v: i64) {
        if v < 0 {
            self.byte(b'-');
        }
        self.u64(v.unsigned_abs());
    }

    /// Decimal u64 as a JSON string (the > 2^53 law).
    #[inline]
    fn u64_str(&mut self, v: u64) {
        self.byte(b'"');
        self.u64(v);
        self.byte(b'"');
    }

    /// Lower-hex string of `bytes`.
    fn hex(&mut self, bytes: &[u8]) {
        self.byte(b'"');
        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            self.byte(HEX[(b >> 4) as usize]);
            self.byte(HEX[(b & 0xF) as usize]);
            i += 1;
        }
        self.byte(b'"');
    }

    /// Whole seconds from `stamp` to `now` as a number; `-1` when
    /// `stamp == 0` (never).
    #[inline]
    fn age_s(&mut self, now: u64, stamp: u64) {
        if stamp == 0 {
            self.put(b"-1");
        } else {
            self.u64(now.saturating_sub(stamp) / 1_000_000_000);
        }
    }

    /// Whole milliseconds from `stamp` to `now`; `-1` when `stamp == 0`
    /// (never) — the maker's feeds go stale in hundreds of ms.
    #[inline]
    fn age_ms(&mut self, now: u64, stamp: u64) {
        if stamp == 0 {
            self.put(b"-1");
        } else {
            self.u64(now.saturating_sub(stamp) / 1_000_000);
        }
    }

    #[inline]
    fn finish(self) -> Result<usize, JsonOverflow> {
        if self.overflow {
            Err(JsonOverflow)
        } else {
            Ok(self.pos)
        }
    }
}

const HEX: &[u8; 16] = b"0123456789abcdef";

/// `PineCounters` as `(name, value)` rows, declaration order (the `/state` `pine` section).
fn pine_fields(p: &strategy_core::PineCounters) -> [(&'static str, u64); 44] {
    [
        ("scripts_loaded", p.scripts_loaded),
        ("scripts_enabled", p.scripts_enabled),
        ("scripts_armed", p.scripts_armed),
        ("scripts_faulted", p.scripts_faulted),
        ("scripts_cold", p.scripts_cold),
        ("bars_confirmed", p.bars_confirmed),
        ("bars_gapped", p.bars_gapped),
        ("bars_partial_boot", p.bars_partial_boot),
        ("prints_late", p.prints_late),
        ("event_ts_regressions", p.event_ts_regressions),
        ("bar_evals", p.bar_evals),
        ("tick_evals", p.tick_evals),
        ("ticks_coalesced", p.ticks_coalesced),
        ("ticks_budgeted", p.ticks_budgeted),
        ("cof_evals", p.cof_evals),
        ("intents_discarded", p.intents_discarded),
        ("submits", p.submits),
        ("modifies", p.modifies),
        ("cancels", p.cancels),
        ("submit_errors", p.submit_errors),
        ("cancel_errors", p.cancel_errors),
        ("acks", p.acks),
        ("cancelled_reported", p.cancelled_reported),
        ("settle_points", p.settle_points),
        ("fills", p.fills),
        ("fills_prior_boot", p.fills_prior_boot),
        ("fills_foreign", p.fills_foreign),
        ("fills_adopted", p.fills_adopted),
        ("fills_venue_originated", p.fills_venue_originated),
        ("late_fills_after_cancel", p.late_fills_after_cancel),
        ("late_reducer_flips", p.late_reducer_flips),
        ("fee_modelled_live", p.fee_modelled_live),
        ("refusal_trips", p.refusal_trips),
        ("entries_suppressed", p.entries_suppressed),
        ("flattens_started", p.flattens_started),
        ("flatten_attempts", p.flatten_attempts),
        ("flatten_stuck", p.flatten_stuck),
        ("boot_guard_flattens", p.boot_guard_flattens),
        ("incidents", p.incidents),
        ("seq_records", p.seq_records),
        ("seq_dropped", p.seq_dropped),
        ("tape_records", p.tape_records),
        ("tape_dropped", p.tape_dropped),
        ("callbacks_ignored", p.callbacks_ignored),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_primitives_render_exactly() {
        let mut buf = [0u8; 256];
        let mut c = Cursor::new(&mut buf);
        c.u64(0);
        c.byte(b' ');
        c.u64(u64::MAX);
        c.byte(b' ');
        c.i64(-42);
        c.byte(b' ');
        c.u64_str(7);
        c.byte(b' ');
        c.hex(&[0x00, 0xAB, 0xFF]);
        c.byte(b' ');
        c.text(b"a\"b\\c\nd\x01");
        c.byte(b' ');
        c.age_s(5_000_000_000, 0);
        c.byte(b' ');
        c.age_s(5_000_000_000, 2_000_000_000);
        let n = c.finish().unwrap();
        assert_eq!(
            core::str::from_utf8(&buf[..n]).unwrap(),
            "0 18446744073709551615 -42 \"7\" \"00abff\" \"a\\\"b\\\\c\\nd\\u0001\" -1 3"
        );
    }

    #[test]
    fn cursor_overflow_is_sticky_and_refuses() {
        let mut buf = [0u8; 4];
        let mut c = Cursor::new(&mut buf);
        c.put(b"abc");
        c.put(b"de"); // does not fit
        c.put(b"f"); // would fit alone — still refused: the body is not truncated
        assert_eq!(c.finish(), Err(JsonOverflow));
    }

    #[test]
    fn empty_snapshot_encodes_and_starts_with_schema() {
        let s = EngineSnapshot::empty();
        let mut buf = vec![0u8; STATE_JSON_MAX];
        let n = encode_state_json(&s, &mut buf).unwrap();
        let body = core::str::from_utf8(&buf[..n]).unwrap();
        assert!(body.starts_with("{\"v\":3,\"seq\":0,"), "{body}");
        assert!(body.ends_with("\"fills\":[]}}"), "{body}");
        assert!(body.contains("\"slots\":[{\"slot\":0,\"name\":\"hyparb\""));
        // S16-5 (schema 3): sixteen rows, the reserved last.
        assert!(body.contains("{\"slot\":15,\"name\":\"term-hc\","));
        assert!(body.contains("\"venue\":\"rpc\""));
        // MX2: MEXC is appended after rpc — the array order is the
        // `/state` contract, so it must render LAST.
        let rpc = body.find("\"venue\":\"rpc\"").unwrap();
        let mexc = body.find("\"venue\":\"mexc\"").expect("mexc ingress row");
        assert!(rpc < mexc, "mexc must follow rpc (append, never reorder)");
        let hev = body
            .find("\"venue\":\"hyperevm\"")
            .expect("hyperevm ingress row");
        assert!(
            mexc < hev,
            "hyperevm must follow mexc (append, never reorder)"
        );
        let hc = body
            .find("\"venue\":\"hypercall\"")
            .expect("hypercall ingress row");
        assert!(hev < hc, "hypercall must follow hyperevm (append, never reorder)");
        assert!(body.contains("\"heartbeat_age_s\":-1"));
    }

    /// BX3: the exec object carries the two instrument-law refusals and
    /// every retirement `why` by word — `unknown` from its own bucket.
    #[test]
    fn the_exec_object_spells_the_retirements() {
        let mut s = EngineSnapshot::empty();
        s.exec.refused_short = 3;
        s.exec.refused_unpriced = 4;
        s.exec.retired = [10, 11, 12, 13, 14, 15, 0, 17];
        let mut buf = vec![0u8; STATE_JSON_MAX];
        let n = encode_state_json(&s, &mut buf).unwrap();
        let body = core::str::from_utf8(&buf[..n]).unwrap();
        assert!(
            body.contains(
                "\"refused_short\":3,\"refused_unpriced\":4,\"retired\":{\"rejected\":10,\
                 \"expired\":11,\"canceled_venue\":12,\"canceled_ttl\":13,\
                 \"canceled_member\":14,\"filled\":15,\"unknown\":17},\
                 \"ledger_marks_refused\":0,\"ledger_marks_expired\":0,\"halted\":["
            ),
            "{body}"
        );
        assert!(!body.contains("\"arms\""), "no Binance arm, no arms object");
    }

    /// BX6: a boot with a Binance arm publishes `exec.arms.binance`,
    /// before `halted`; the mark law's counters ride beside the ledger's.
    #[test]
    fn the_exec_object_carries_the_binance_arm() {
        let mut s = EngineSnapshot::empty();
        s.exec.ledger_marks_refused = 2;
        s.exec.ledger_marks_expired = 1;
        s.exec.arms_binance.present = 1;
        s.exec.arms_binance.submitted = 7;
        s.exec.arms_binance.fills_booked = 5;
        s.exec.arms_binance.pnl_anchor_usd_1e6 = 1_000_000_000;
        s.exec.arms_binance.session_pnl_usd_1e6 = -2_500_000;
        let mut buf = vec![0u8; STATE_JSON_MAX];
        let n = encode_state_json(&s, &mut buf).unwrap();
        let body = core::str::from_utf8(&buf[..n]).unwrap();
        assert!(
            body.contains("\"ledger_marks_refused\":2,\"ledger_marks_expired\":1,\"arms\":{\"binance\":{\"submitted\":7,"),
            "{body}"
        );
        assert!(body.contains("\"fills_booked\":5,"), "{body}");
        assert!(
            body.contains("\"pnl_anchor_usd_1e6\":1000000000,\"session_pnl_usd_1e6\":-2500000}},\"halted\":["),
            "{body}"
        );
    }

    /// XMM XH4f (D11): slot 6's gateway arm rides in `exec.arms` — alone,
    /// or after the Binance arm — its words spelled and a heartbeat not yet
    /// seen as `-1`.
    #[test]
    fn the_exec_object_carries_the_gateway_arm() {
        let mut s = EngineSnapshot::empty();
        let g = &mut s.exec.arms_hyperliquid_gw;
        g.present = 1;
        g.slot = 6;
        g.ready = 1;
        g.congestion = 2;
        g.heartbeat_age_ms = u64::MAX;
        g.budget_remaining = -4;
        g.dm_availability = 1;
        g.dm_deadline_ms = 1_790_000_000_000;
        let mut buf = vec![0u8; STATE_JSON_MAX];
        let n = encode_state_json(&s, &mut buf).unwrap();
        let body = core::str::from_utf8(&buf[..n]).unwrap();
        assert!(
            body.contains(
                "\"arms\":{\"hyperliquid_gw\":{\"slot\":6,\"ready\":1,\"ws_up\":0,\
                 \"congestion\":\"throttled\","
            ),
            "{body}"
        );
        assert!(body.contains("\"heartbeat_age_ms\":-1,"), "{body}");
        assert!(body.contains("\"budget_remaining\":-4,"), "{body}");
        assert!(
            body.contains(
                "\"deadman\":{\"availability\":\"eligible\",\"deadline_ms\":1790000000000},\
                 \"shutdown_unconfirmed\":0}},\"halted\":["
            ),
            "{body}"
        );
        s.exec.arms_binance.present = 1;
        let n = encode_state_json(&s, &mut buf).unwrap();
        let body = core::str::from_utf8(&buf[..n]).unwrap();
        assert!(
            body.contains("\"session_pnl_usd_1e6\":0},\"hyperliquid_gw\":{\"slot\":6,"),
            "both arms: {body}"
        );
        assert_eq!(crate::congestion_word(9), "unknown");
        assert_eq!(crate::deadman_availability_word(3), "exhausted");
    }

    /// BX11: the Binance arm's own words ride in `exec.arms.binance_gw` —
    /// alone, or between `binance` and `hyperliquid_gw` (one comma each) —
    /// its words spelled, a heartbeat not yet seen as `-1`, the refusals by
    /// reason as one object in `Refusal` order. Break-and-watch: a comma
    /// placed for two members only doubles or drops one here.
    #[test]
    fn the_exec_object_carries_the_binance_gateway_words() {
        let mut s = EngineSnapshot::empty();
        let b = &mut s.exec.arms_binance_gw;
        b.present = 1;
        b.slot = 2;
        b.ready = 1;
        b.order_up = 1;
        b.account_mode = 1;
        b.sweep = 2;
        b.congestion = 1;
        b.in_doubt = 3;
        b.heartbeat_age_ms = u64::MAX;
        b.clock_offset_ms = -12;
        b.weight_used = 100;
        b.weight_max = 1_200;
        b.refused[0] = 4;
        b.refused[19] = 9;
        b.refused[20] = 7;
        let mut buf = vec![0u8; STATE_JSON_MAX];
        let n = encode_state_json(&s, &mut buf).unwrap();
        let body = core::str::from_utf8(&buf[..n]).unwrap();
        assert!(
            body.contains(
                "\"arms\":{\"binance_gw\":{\"slot\":2,\"ready\":1,\"order_up\":1,\"user_up\":0,\
                 \"deadman_ok\":0,\"clock_ok\":0,\"anchor_unsaved\":0,\"mode\":\"pm\",\"demo\":0,\
                 \"congestion\":\"busy\",\"halt_reason\":0,\"sweep\":\"stranded\",\"in_flight\":0,\
                 \"in_doubt\":3,"
            ),
            "{body}"
        );
        assert!(body.contains("\"heartbeat_age_ms\":-1,\"clock_offset_ms\":-12,\"weight\":{\"used\":100,\"max\":1200},\"opt_weight\":{\"used\":0,\"max\":0},"), "{body}");
        // BX13: spot's pool, spot's day and the held cycles, after eapi's.
        assert!(
            body.contains("\"opt_weight\":{\"used\":0,\"max\":0},\"spot_weight\":{\"used\":0,\"max\":0},\"spot_day\":{\"unfilled\":0,\"cap\":0,\"sell_cap\":0,\"seeded\":0},\"recon_held\":0,\"orders_10s\":"),
            "{body}"
        );
        assert!(
            body.contains("\"refused\":{\"unbound\":4,\"not_live\":0,") && body.contains("\"deadman_down\":0,\"flags\":9,\"not_writable\":7,\"off_grid\":0}}},\"halted\":["),
            "{body}"
        );
        // Between the other two: one comma each.
        s.exec.arms_binance.present = 1;
        s.exec.arms_hyperliquid_gw.present = 1;
        let n = encode_state_json(&s, &mut buf).unwrap();
        let body = core::str::from_utf8(&buf[..n]).unwrap();
        assert!(body.contains("\"session_pnl_usd_1e6\":0},\"binance_gw\":{\"slot\":2,"), "{body}");
        assert!(body.contains("\"not_writable\":7,\"off_grid\":0}},\"hyperliquid_gw\":{\"slot\":0,"), "{body}");
        assert_eq!(crate::bn_mode_word(2), "pm_pro");
        assert_eq!(crate::sweep_word(0), "clear");
        assert_eq!(crate::sweep_word(7), "unknown");
    }

    #[test]
    fn too_small_buffer_is_refused_not_truncated() {
        let s = EngineSnapshot::empty();
        let mut buf = [0u8; 512];
        assert_eq!(encode_state_json(&s, &mut buf), Err(JsonOverflow));
    }
}

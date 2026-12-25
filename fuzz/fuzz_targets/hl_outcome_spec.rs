// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Anton (darkcite)

//! Fuzz target: arbitrary bytes → the HIP-4 outcome description
//! grammar (`ingress_hyperliquid::discovery::parse_outcome_spec`,
//! `parse_hl_time_ns`) and the `outcomeMetaUpdates` lifecycle pair
//! (`parse_outcome_meta`, `outcome_meta_description`) — BIN15 O1,
//! §21.4 law (every ingress parser has a property test AND a fuzz
//! target).
//!
//! These four run on the ingress thread against venue bytes, so the
//! bar is the WS parsers' bar: no panic, no out-of-bounds read, no
//! allocation, on any input.
//!
//! Input layout: the whole buffer is fed to each entry point, and the
//! same buffer is also treated as a bare `description` value (the
//! grammar's real input is the VALUE of a JSON string, which the
//! accessor hands over borrowed — so the two must both survive
//! arbitrary bytes).
//!
//! Invariants checked beyond "does not panic":
//!
//! * `parse_outcome_spec` is TOTAL — it always returns a spec, whose
//!   `outcome` is the one passed in and whose `underlying_len` never
//!   exceeds the fixed field.
//! * A resolved grammar always carries an underlying (the key sets all
//!   require one), so a half-parsed row can never read as confident.
//! * `outcome_meta_description` returns a slice that lies INSIDE the
//!   input buffer — the zero-copy contract.
//! * `parse_hl_time_ns` accepts only whole minutes.
//! * ROLLPAIR: the element walk of a push's `data` array
//!   (`HlOutcomeMetaElems`) terminates within `len + 1` steps, hands out
//!   only non-empty, in-bounds, ordered, non-overlapping slices, never
//!   steps past `Malformed`/`End`, and every element obeys the lifecycle
//!   pair's own invariants as if it were a push.

#![no_main]

use libfuzzer_sys::fuzz_target;

#[path = "common/poison.rs"]
mod poison;

fuzz_target!(|data: &[u8]| {
    use ingress_hyperliquid::discovery;

    // The grammar, on the raw buffer as a description value.
    let spec = discovery::parse_outcome_spec(7, data);
    assert_eq!(spec.outcome, 7);
    assert!(spec.underlying_len as usize <= discovery::HL_OUTCOME_UNDERLYING_MAX);
    assert_eq!(
        spec.underlying_bytes().len(),
        spec.underlying_len as usize
    );
    if spec.grammar != discovery::HlOutcomeGrammar::Unknown {
        assert!(spec.underlying_len > 0, "a resolved grammar has an underlying");
    }

    // The civil-date scanner.
    if let Some(ns) = discovery::parse_hl_time_ns(data) {
        assert_eq!(ns % (60 * 1_000_000_000), 0, "whole minutes only");
    }

    // The lifecycle pair, on the buffer as a WS frame.
    let mut f: ingress_hyperliquid::HlOutcomeMetaFrame = poison::poisoned();
    if !ingress_hyperliquid::parse_outcome_meta(data, &mut f) {
        assert_eq!(f, poison::poisoned::<ingress_hyperliquid::HlOutcomeMetaFrame>(), "a failed parse wrote the frame");
    }
    if let Some((id, desc)) = ingress_hyperliquid::outcome_meta_description(data) {
        // Zero copy: the description borrows from the input.
        let base = data.as_ptr() as usize;
        let at = desc.as_ptr() as usize;
        assert!(at >= base && at + desc.len() <= base + data.len());
        // And it parses without panicking under the same grammar.
        let s = discovery::parse_outcome_spec(id, desc);
        assert_eq!(s.outcome, id);
    }

    // ROLLPAIR: every element of the `data` array, as its own push.
    if let Some(mut c) = ingress_hyperliquid::HlOutcomeMetaElems::new(data) {
        let mut steps = 0usize;
        let mut last_end = 0usize;
        loop {
            steps += 1;
            assert!(steps <= data.len() + 1, "the element walk must terminate");
            match c.next(data) {
                ingress_hyperliquid::HlMetaElem::Elem { start, end } => {
                    assert!(
                        start < end && end <= data.len(),
                        "an element is a non-empty in-bounds slice"
                    );
                    assert!(
                        start >= last_end,
                        "elements come in order and never overlap"
                    );
                    last_end = end;
                    let e = &data[start..end];
                    let mut f: ingress_hyperliquid::HlOutcomeMetaFrame = poison::poisoned();
                    if !ingress_hyperliquid::parse_outcome_meta(e, &mut f) {
                        assert_eq!(
                            f,
                            poison::poisoned::<ingress_hyperliquid::HlOutcomeMetaFrame>(),
                            "a failed element parse wrote the frame"
                        );
                    }
                    if let Some((id, desc)) = ingress_hyperliquid::outcome_meta_description(e) {
                        let base = e.as_ptr() as usize;
                        let at = desc.as_ptr() as usize;
                        assert!(at >= base && at + desc.len() <= base + e.len());
                        assert_eq!(discovery::parse_outcome_spec(id, desc).outcome, id);
                    }
                    if let Some(v) = ingress_hyperliquid::outcome_meta_venue(e) {
                        let base = e.as_ptr() as usize;
                        let at = v.as_ptr() as usize;
                        assert!(at >= base && at + v.len() <= base + e.len());
                    }
                }
                ingress_hyperliquid::HlMetaElem::Malformed { start } => {
                    assert!(start <= data.len());
                    assert_eq!(
                        c.next(data),
                        ingress_hyperliquid::HlMetaElem::End,
                        "Malformed ends the walk"
                    );
                    break;
                }
                ingress_hyperliquid::HlMetaElem::End => {
                    assert_eq!(
                        c.next(data),
                        ingress_hyperliquid::HlMetaElem::End,
                        "End is sticky"
                    );
                    break;
                }
            }
        }
    }
});

// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Anton (darkcite)

//! Build profiles: what stands in for an order arm this binary was built
//! without (`cli/Cargo.toml` `[features]`, `arm-*`).
//!
//! Each file here has the boot-facing surface of the module it replaces —
//! the names `multivenue-engine run` and `paper` call — and nothing behind
//! it: a boot function returns a refusal that names the missing feature,
//! and an arm's type is [`exec_router::NullLiveDispatcher`], the refusing
//! stub LAW E-1 already relies on. So the run path carries no conditional
//! code, a full build is unchanged, and a live slot on a venue whose arm is
//! absent cannot boot: `exec_boot` refuses it first ([`refuse_live`]), the
//! stub's boot second.

#[cfg(any(not(feature = "arm-polymarket"), not(feature = "arm-jupiter")))]
/// The empty Polymarket / Jupiter metric family.
pub mod pm_stats;

/// The refusal every absent arm gives.
#[must_use]
pub fn refusal(arm: &str, feature: &str) -> String {
    format!(
        "this build has no {arm} (built without the cargo feature `{feature}`): use the full \
         build, or a profile that includes it"
    )
}

/// The venue arms linked into this binary, by feature name.
pub const LINKED: &[(&str, bool)] = &[
    ("arm-binance", cfg!(feature = "arm-binance")),
    ("arm-polymarket", cfg!(feature = "arm-polymarket")),
    ("arm-jupiter", cfg!(feature = "arm-jupiter")),
    ("arm-hypercall", cfg!(feature = "arm-hypercall")),
    ("arm-hyperevm", cfg!(feature = "arm-hyperevm")),
];

/// The linked arms' feature names, `+`-joined, for the boot log.
#[must_use]
pub fn linked_names() -> String {
    let on: Vec<&str> = LINKED.iter().filter(|(_, l)| *l).map(|(n, _)| *n).collect();
    if on.is_empty() {
        "none".into()
    } else {
        on.join("+")
    }
}

/// The live venues of `slot` against the arms linked here: `Err` names the
/// first one missing. Asked by `exec_boot::resolve` before anything boots.
///
/// # Errors
/// The missing arm's [`refusal`].
pub fn refuse_live(slot: usize, venues: &[u8]) -> Result<(), String> {
    use core_types::VenueId;
    let need = [
        (VenueId::Binance, cfg!(feature = "arm-binance"), "Binance order arm", "arm-binance"),
        (VenueId::Polymarket, cfg!(feature = "arm-polymarket"), "Polymarket order arm", "arm-polymarket"),
        (VenueId::Jupiter, cfg!(feature = "arm-jupiter"), "Jupiter order arm", "arm-jupiter"),
        (VenueId::Hypercall, cfg!(feature = "arm-hypercall"), "Hypercall order arm", "arm-hypercall"),
        (VenueId::HyperEvm, cfg!(feature = "arm-hyperevm"), "HyperEVM swap arm", "arm-hyperevm"),
    ];
    for (venue, linked, arm, feature) in need {
        if !linked && venues.contains(&(venue as u8)) {
            return Err(format!("exec: slot {slot} is live, but {}", refusal(arm, feature)));
        }
    }
    Ok(())
}

#[cfg(all(feature = "profile-bin15", feature = "full"))]
compile_error!("profile-bin15 with the default features is the full engine: add --no-default-features");

#[cfg(test)]
mod tests {
    use core_types::VenueId;

    #[test]
    fn a_live_slot_is_refused_exactly_when_its_arm_is_absent() {
        let r = super::refuse_live(3, &[VenueId::Hyperliquid as u8]);
        assert_eq!(r, Ok(()), "Hyperliquid's arm is in every trading build");
        let bn = super::refuse_live(8, &[VenueId::Hyperliquid as u8, VenueId::Binance as u8]);
        assert_eq!(bn.is_ok(), cfg!(feature = "arm-binance"));
        if let Err(e) = bn {
            assert!(e.contains("slot 8") && e.contains("arm-binance"), "{e}");
        }
        assert_eq!(
            super::refuse_live(0, &[VenueId::HyperEvm as u8]).is_ok(),
            cfg!(feature = "arm-hyperevm")
        );
    }

    #[test]
    fn a_paper_slot_is_never_refused() {
        assert_eq!(super::refuse_live(9, &[]), Ok(()));
    }
}

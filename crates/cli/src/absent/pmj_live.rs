// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Anton (darkcite)

//! Built without `arm-jupiter`: `pmj_live`'s boot surface, refusing
//! (see `absent`).

use std::sync::Arc;
use std::thread::JoinHandle;

use core_ring::{Consumer, Producer, Ring};
use exec_router::NullLiveDispatcher;
use ingress_polymarket::gamma15::PmWindowSpec;
use ingress_polymarket::pm15_loop::PM15_SPEC_RING;
use rustls::ClientConfig;

use crate::exec_boot::ExecBoot;
use crate::pmj_boot::PmjBoot;
use crate::xmm_live::GatewayStop;

/// `pmj_live::PmjLive`, never built.
pub struct PmjLive {
    /// The refusing stub.
    pub arm: NullLiveDispatcher,
    /// Never spawned.
    pub handle: JoinHandle<()>,
    /// Its owner.
    pub stop: GatewayStop,
    /// Never told.
    pub tell: String,
}

/// The tee's two ends (the ingress takes the producer either way).
#[must_use]
pub fn spec_tee() -> (
    Producer<PmWindowSpec, PM15_SPEC_RING>,
    Consumer<PmWindowSpec, PM15_SPEC_RING>,
) {
    Ring::new().split()
}

/// Refuses.
///
/// # Errors
/// Always: the arm is not in this build.
pub fn boot_pmj_arm<S>(
    _eb: &ExecBoot,
    _member: Option<&PmjBoot>,
    _tls: Arc<ClientConfig>,
    _specs: Consumer<PmWindowSpec, PM15_SPEC_RING>,
    _stats: Arc<S>,
) -> Result<PmjLive, String> {
    Err(crate::absent::refusal("Jupiter order arm", "arm-jupiter"))
}

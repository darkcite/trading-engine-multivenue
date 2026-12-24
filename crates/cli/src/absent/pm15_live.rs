// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Anton (darkcite)

//! Built without `arm-polymarket`: `pm15_live`'s boot surface, refusing
//! (see `absent`).

use std::sync::Arc;
use std::thread::JoinHandle;

use core_ring::{Consumer, Producer, Ring};
use exec_router::NullLiveDispatcher;
use ingress_polymarket::gamma15::PmWindowSpec;
use ingress_polymarket::pm15_loop::PM15_SPEC_RING;
use rustls::ClientConfig;

use crate::exec_boot::ExecBoot;
use crate::pm15_boot::Pm15Boot;
use crate::xmm_live::GatewayStop;

fn no() -> String {
    crate::absent::refusal("Polymarket order arm", "arm-polymarket")
}

/// `pm15_live::Pm15Live`, never built.
pub struct Pm15Live {
    /// The refusing stub.
    pub arm: NullLiveDispatcher,
    /// None.
    pub handles: Vec<JoinHandle<()>>,
    /// Their owner.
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
pub fn boot_pm15_arm<S>(
    _eb: &ExecBoot,
    _member: Option<&Pm15Boot>,
    _tls: Arc<ClientConfig>,
    _specs: Consumer<PmWindowSpec, PM15_SPEC_RING>,
    _stats: Arc<S>,
) -> Result<Pm15Live, String> {
    Err(no())
}

/// Refuses.
///
/// # Errors
/// Always.
pub fn key_check(_tls: Arc<ClientConfig>) -> Result<String, String> {
    Err(no())
}

/// Refuses.
///
/// # Errors
/// Always.
pub fn miss_probe(_tls: Arc<ClientConfig>) -> Result<String, String> {
    Err(no())
}

/// Refuses.
///
/// # Errors
/// Always.
pub fn self_test() -> Result<String, String> {
    Err(no())
}

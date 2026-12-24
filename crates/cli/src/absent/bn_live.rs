// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Anton (darkcite)

//! Built without `arm-binance`: `bn_live`'s boot surface, refusing
//! (see `absent`).

use std::path::Path;
use std::sync::Arc;

use core_config::universe::Instrument;
use core_ring::Producer;
use core_types::{Fill, SymbolId};
use exec_router::{InstrumentSpec, NullLiveDispatcher};
use ingress_binance::discovery::BnSymbolRow;
use ingress_binance::eapi::EapiOptionRow;

use crate::exec_boot::ExecBoot;

fn no() -> String {
    crate::absent::refusal("Binance order arm", "arm-binance")
}

/// No configuration exists without the arm.
pub enum BnConfig {}

/// `bn_live::BnSpec`, unread.
pub struct BnSpec<'a> {
    /// The resolved artifact.
    pub eb: &'a ExecBoot,
    /// USDⓈ-M discovery rows.
    pub rows: &'a [(String, BnSymbolRow)],
    /// The universe's USDⓈ-M instruments.
    pub usdm: &'a [Instrument],
    /// COIN-M discovery rows.
    pub cm_rows: &'a [(String, BnSymbolRow)],
    /// The universe's COIN-M instruments.
    pub coinm: &'a [Instrument],
    /// Spot discovery rows.
    pub spot_rows: &'a [(String, BnSymbolRow)],
    /// The universe's spot instruments.
    pub spot: &'a [Instrument],
    /// The options chain.
    pub opt_chain: &'a [(String, SymbolId)],
    /// Its rows.
    pub opt_rows: &'a [EapiOptionRow],
    /// The route alias.
    pub alias: SymbolId,
    /// The market-data hosts.
    pub md_hosts: &'a [&'a str],
    /// The run directory.
    pub run_dir: &'a Path,
}

/// No bound row exists without the arm.
pub enum InstTable {}

/// No D19 row exists without the arm.
pub enum BnBootRow {}

/// `bn_live::BnBoot`, never built.
pub struct BnBoot {
    /// The refusing stub.
    pub arm: NullLiveDispatcher,
    /// Never spawned.
    pub handle: std::thread::JoinHandle<()>,
    /// Empty.
    pub specs: Vec<InstrumentSpec>,
    /// Never told.
    pub tell: String,
    /// Empty.
    pub boot_rows: Vec<BnBootRow>,
    /// No value.
    pub inst: InstTable,
}

impl BnBoot {
    /// Unreachable.
    #[must_use]
    pub const fn inst(&self) -> &InstTable {
        &self.inst
    }
}

/// Refuses.
///
/// # Errors
/// Always: the arm is not in this build.
pub fn arm_config(_b: &core_config::exec::ExecBinance) -> Result<BnConfig, String> {
    Err(no())
}

/// Unreachable without a [`BnConfig`].
///
/// # Errors
/// Never returns: `BnConfig` has no value.
// The real one appends to both vectors; the call site is one for both builds.
#[allow(clippy::ptr_arg)]
pub fn options_held_outside(
    _eb: &ExecBoot,
    cfg: &BnConfig,
    _chain: &mut Vec<(String, SymbolId)>,
    _rows: &mut Vec<EapiOptionRow>,
    _universe: &[EapiOptionRow],
    _tls: Arc<rustls::ClientConfig>,
) -> Result<usize, String> {
    match *cfg {}
}

/// Unreachable without a [`BnConfig`].
///
/// # Errors
/// Never returns: `BnConfig` has no value.
pub fn boot_binance_arm<const N: usize>(
    _spec: &BnSpec<'_>,
    cfg: BnConfig,
    _tls: Arc<rustls::ClientConfig>,
    _fills: Producer<Fill, N>,
) -> Result<BnBoot, String> {
    match cfg {}
}

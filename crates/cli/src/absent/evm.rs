// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Anton (darkcite)

//! Built without `arm-hyperevm`: what `paper` and the engine's boot read of
//! `evm_testnet`, `evm_live` and `hyparb_live`, refusing (see `absent`).

/// `evm_testnet`'s surface.
pub mod evm_testnet {
    use std::sync::Arc;
    use std::thread::JoinHandle;

    use core_config::hyparb::HyparbTestnet;
    use core_config::SecretKeyBytes;
    use rustls::ClientConfig;
    use strategy_core::StrategyCounters;

    /// The env name slot 6 refuses to share a key with.
    pub const KEY_ENV: &str = "HYPEREVM_TESTNET_KEY";
    /// No shadow, no family.
    pub const SHADOW_COUNTER_NAMES: [&str; 0] = [];
    /// No shadow, no family.
    pub const SHADOW_GAUGE_NAMES: [&str; 0] = [];

    /// The shadow's status: nothing to read.
    #[derive(Default)]
    pub struct ShadowStatus;

    impl ShadowStatus {
        /// Zero.
        #[must_use]
        pub const fn counter(&self, _i: usize) -> u64 {
            0
        }
        /// Zero.
        #[must_use]
        pub const fn gauge(&self, _i: usize) -> u64 {
            0
        }
    }

    /// No tap exists without the shadow.
    pub enum ShadowTap {}

    impl ShadowTap {
        /// Unreachable.
        pub fn drain<S: StrategyCounters + ?Sized>(&mut self, _strat: &S) {
            match *self {}
        }
        /// Unreachable.
        #[must_use]
        pub fn status(&self) -> &ShadowStatus {
            match *self {}
        }
    }

    /// `evm_testnet::ShadowBoot`, never built.
    pub struct ShadowBoot {
        /// No value.
        pub tap: ShadowTap,
        /// Never spawned.
        pub handle: JoinHandle<()>,
        /// Never told.
        pub tell: String,
    }

    /// Why the shadow did not boot.
    pub enum ShadowBootErr {
        /// The boot is refused.
        Refuse(String),
        /// The paper member runs, the shadow does not.
        Dark(String),
    }

    /// The wallets, never read here.
    pub struct WalletKeys {
        /// Empty.
        pub keys: Vec<SecretKeyBytes>,
        /// The env variable's name.
        pub source: &'static str,
    }

    /// Refuses before any key is read.
    ///
    /// # Errors
    /// Always: the arm is not in this build.
    pub fn wallet_keys_from_env(_n: u8) -> Result<WalletKeys, String> {
        Err(crate::absent::refusal("HyperEVM swap arm", "arm-hyperevm"))
    }

    /// Refuses.
    ///
    /// # Errors
    /// Always: the arm is not in this build.
    pub fn boot_shadow(
        _t: &HyparbTestnet,
        _keys: &[SecretKeyBytes],
        _key_source: &str,
        _gas_p99_usd_1e6: i64,
        _read_url: &str,
        _hybrid: bool,
        _tls: Arc<ClientConfig>,
    ) -> Result<ShadowBoot, ShadowBootErr> {
        Err(ShadowBootErr::Refuse(crate::absent::refusal(
            "HyperEVM swap arm",
            "arm-hyperevm",
        )))
    }
}

/// `evm_live`'s two env names: slot 6 refuses to share slot 0's wallet or
/// key, whether or not slot 0's arm is in the build.
pub mod evm_live {
    /// Slot 0's master address.
    pub const ADDR_ENV: &str = "HYPERLIQUID_HYPARB_MASTER_ADDR";
    /// Slot 0's key.
    pub const KEY_ENV: &str = "HYPEREVM_MAINNET_KEY";
}

/// `hyparb_live`'s surface.
pub mod hyparb_live {
    use std::sync::Arc;
    use std::thread::JoinHandle;

    use exec_router::NullLiveDispatcher;

    use super::evm_testnet::ShadowStatus;

    /// Slot 0.
    pub const SLOT: u8 = 0;

    /// Slot 0's status, never shared.
    #[derive(Default)]
    pub struct LiveShared {
        /// Nothing to read.
        pub status: ShadowStatus,
    }

    /// `hyparb_live::LiveBoot`, never built.
    pub struct LiveBoot {
        /// The refusing stub.
        pub arm: NullLiveDispatcher,
        /// Never spawned.
        pub handle: JoinHandle<()>,
        /// Never told.
        pub tell: String,
    }

    impl LiveBoot {
        /// Never called: no boot is ever built.
        #[must_use]
        pub fn shared(&self) -> Arc<LiveShared> {
            Arc::new(LiveShared::default())
        }
    }
}

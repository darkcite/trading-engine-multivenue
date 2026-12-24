// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Anton (darkcite)

//! Built without a Polymarket or Jupiter arm: its metric family, empty
//! (see `absent`). Included once per absent arm.

/// No arm words.
pub const ARM_WORDS: usize = 0;
/// No gateway words.
pub const GW_WORDS: usize = 0;
/// No arm names.
pub const ARM_NAMES: [&str; ARM_WORDS] = [];
/// No gateway names.
pub const GW_NAMES: [&str; GW_WORDS] = [];
/// No arm levels.
pub const ARM_LEVELS: usize = 0;
/// No gateway levels.
pub const GW_LEVELS: usize = 0;

/// The empty family's status.
#[derive(Default)]
pub struct Stats;

impl Stats {
    /// Nothing.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
    /// Zero.
    #[must_use]
    pub const fn arm(&self, _i: usize) -> i64 {
        0
    }
    /// Zero.
    #[must_use]
    pub const fn gw(&self, _i: usize) -> i64 {
        0
    }
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Anton (darkcite)

//! # universe — boot-universe config file (Stage 2.5, M1)
//!
//! Parses `~/multivenue/universe.toml` (or `--universe <path>`) into
//! the per-venue instrument lists the engine boots with, and owns the
//! M1 SymbolId allocation law (`docs/mvp-progress.md`, M1a design).
//!
//! **BOOT/OFFLINE DOCTRINE:** this module runs exactly once at process
//! boot, before any ingress thread spawns. Allocations are permitted —
//! nothing here is on the hot path.
//!
//! The grammar is a deliberate TOML SUBSET, parsed by hand (no serde,
//! no external toml crate — house rule: we own every parser):
//!
//! - `# comment` lines and trailing `# comments` (quote-aware: a `#`
//!   inside a quoted string — e.g. the Hyperliquid HIP-4 coin
//!   `"#330"` — never starts a comment);
//! - `[section]` headers — known sections only;
//! - `key = value` where value is a quoted string array (single-line
//!   or multiline, trailing comma allowed), a bare `true`/`false`, or
//!   a bare non-negative decimal integer (M2.1 grammar extension for
//!   the options-policy knobs: no sign, no `_` separators, no leading
//!   zeros, ≤ 7 digits);
//! - strings are plain `"…"` with NO escape sequences (a `\` inside a
//!   string is an error — token ids and venue symbols never need one).
//!
//! Anything else — unknown sections, unknown keys, dotted keys, inline
//! tables, floats, dates — is a FATAL parse error: fail-fast beats a
//! silently ignored typo'd venue list.

use std::path::Path;

use core_types::pm_roll::{
    pm5_slot_sym, pm_slot_sym, PM5_ROLLING_MAX, PM5_ROLLING_STRIDE, PM5_SLOT_TAGS, PM_ROLLING_MAX,
    PM_ROLLING_STRIDE, PM_SLOT_TAGS,
};
use core_types::{make_symbol_id, SymbolId, VenueId};

// ---------------------------------------------------------------
// Public constants (M1 allocation law + caps)
// ---------------------------------------------------------------

/// Maximum Polymarket MARKET entries per boot (a YES/NO pair is one
/// entry). Bounds the single market-channel subscribe frame.
pub const PM_MARKETS_MAX: usize = 64;

/// Maximum instruments per venue list. Keeps per-venue ordinals well
/// inside their blocks (Binance USDM base 512) with room to spare.
pub const VENUE_LIST_MAX: usize = 500;

/// Ordinal base for Binance USDS-M futures ids:
/// `make_symbol_id(Binance, BN_USDM_ORDINAL_BASE + j + 1)`. Keeps
/// futures ordinals disjoint from spot ordinals by construction.
pub const BN_USDM_ORDINAL_BASE: u32 = 512;

/// Ordinal base for boot-DISCOVERED capped-chain options instruments
/// (M2.1 design entry, `docs/m2-progress.md` 2026-08-22):
/// `make_symbol_id(venue, OPT_ORDINAL_BASE + k + 1)` on Deribit (and
/// OKX at M2.2). Static lists cap at [`VENUE_LIST_MAX`] = 500 < 512,
/// so discovered options ordinals are disjoint from file-order
/// ordinals by construction — the [`BN_USDM_ORDINAL_BASE`] precedent.
/// Binance eapi (M2.4) uses [`BN_OPT_ORDINAL_BASE`] instead: its
/// 512-block already belongs to usdm.
pub const OPT_ORDINAL_BASE: u32 = 512;

/// Binance-only options ordinal base (M2.4 eapi): spot ordinals stay
/// ≤ 500 < 512, the usdm block ends at 512 + 500 + 1 = 1013 < 1024.
pub const BN_OPT_ORDINAL_BASE: u32 = 1024;

/// WS5: ordinal base for `[binance] usdm_dated` delivery-future ids:
/// `make_symbol_id(Binance, BN_DATED_ORDINAL_BASE + j + 1)`.
/// Disjoint from every other Binance block by construction: spot
/// ≤ 500, usdm ends at 1013, eapi options end well under 2048.
pub const BN_DATED_ORDINAL_BASE: u32 = 2048;

/// BX2 (O-BX3): ordinal base for `[binance] coinm` COIN-M perpetual
/// ids: `make_symbol_id(Binance, BN_COINM_ORDINAL_BASE + j + 1)`.
/// Disjoint by construction: the dated block ends at 2048 + 500 + 1 =
/// 2549 < 3072, and [`VENUE_LIST_MAX`] = 500 keeps this block under
/// [`BN_COINM_DATED_ORDINAL_BASE`].
pub const BN_COINM_ORDINAL_BASE: u32 = 3072;

/// BX2 (O-BX3): ordinal base for `[binance] coinm_dated` COIN-M
/// delivery-future ids: `make_symbol_id(Binance,
/// BN_COINM_DATED_ORDINAL_BASE + j + 1)`; ends at 3584 + 500 + 1 = 4085,
/// under the equity block the plan reserves at 4096 (§3.6).
pub const BN_COINM_DATED_ORDINAL_BASE: u32 = 3584;

/// WS6: ordinal base for `[deribit] combos` option-combo ids:
/// `make_symbol_id(Deribit, DERIBIT_COMBO_ORDINAL_BASE + j + 1)`.
/// Disjoint from statics (≤ 500) and discovered options
/// ([`OPT_ORDINAL_BASE`] 512..~576) by construction.
pub const DERIBIT_COMBO_ORDINAL_BASE: u32 = 1024;

/// WS6: config cap for `[deribit] combos`. Combos SHARE the venue's
/// 64-row option-block capacity with the discovered chain — the
/// boot table insert refuses when `options + combos > 64`, so a
/// large combo list needs smaller options E/K knobs.
pub const DERIBIT_COMBOS_MAX: usize = 64;

/// WS9: ordinal base for `[bybit] linear` ids:
/// `make_symbol_id(Bybit, BYBIT_LINEAR_ORDINAL_BASE + j + 1)` — the
/// Binance spot/usdm split applied to the sixth venue (spot ordinals
/// are file-order from 1).
pub const BYBIT_LINEAR_ORDINAL_BASE: u32 = 512;

/// MX2/MX5 (plan §4 D9): ordinal base for `[mexc] perp` ids:
/// `make_symbol_id(Mexc, MEXC_PERP_ORDINAL_BASE + j + 1)`; spot ids
/// are file-order from 1. [`VENUE_LIST_MAX`] = 500 < 512 keeps the two
/// blocks disjoint by construction (the Binance spot/usdm split,
/// reused verbatim). Append, never reorder: `SymbolId`s are file-order
/// ordinals, and a reordered `[mexc]` list silently re-keys history.
pub const MEXC_PERP_ORDINAL_BASE: u32 = 512;

/// MX2/MX5: cap on each `[mexc]` list (spot, perp). The venue forces
/// the connection count, not the engine: spot rides 15 symbols per
/// socket at the measured 30-subscription cap (2 channels/symbol),
/// futures ~13 per socket (plan §4 D1) — 128 per list is ≤ 9 spot +
/// ≤ 10 futures sockets.
pub const MEXC_LIST_MAX: usize = 128;

/// HC4: cap on the Hypercall universe, `underlyings × expiries ×
/// strikes × 2`. MIRRORS `ingress_hypercall::HC_MAX_INSTRUMENTS` (the
/// symbol table the ONE indicative subscribe frame names — the venue's
/// D3 law); this crate cannot depend on an ingress crate, so the number
/// lives twice and the boot's own table insert refuses anything this
/// check let through.
pub const HC_INSTRUMENTS_MAX: u32 = 1024;

/// HC4: longest Hypercall underlying name (`SP500`, `SNDK`, …). MIRRORS
/// `ingress_hypercall::HC_UNDERLYING_MAX`.
pub const HC_UNDERLYING_LEN_MAX: usize = 12;

/// HC4: default `[hypercall] summary_every_s` — each underlying's REST
/// `/options-summary` refresh period. MIRRORS
/// `ingress_hypercall::rest::DEFAULT_SUMMARY_EVERY_S`.
pub const HC_SUMMARY_EVERY_S_DEFAULT: u32 = 300;

/// HC4: bounds on `summary_every_s`. The bodies are large (SNDK's was
/// 4.8 MB on 2026-09-25): below a minute the poller would spend its
/// life downloading; above an hour the mark row is too stale to judge
/// the WS quotes against.
pub const HC_SUMMARY_EVERY_S_MIN: u32 = 60;
/// Upper bound on `summary_every_s`.
pub const HC_SUMMARY_EVERY_S_MAX: u32 = 3600;

/// HYPARB H3b: cap on `[hyperevm] pools` — the HyperEVM ingress's pool
/// table (`ingress_hyperevm::HYPEREVM_MAX_POOLS`) and the AMM book
/// (`core_fill::AMM_MAX_POOLS`); the cli const-asserts all three agree.
pub const HYPEREVM_POOLS_MAX: usize = 128;

/// HYPARB H3b: largest token `decimals()` a pool entry may carry —
/// `core_amm::payload::MAX_TOKEN_DECIMALS` (10^36 fits `u128`).
pub const HYPEREVM_DECIMALS_MAX: u8 = 36;

/// HYPARB H3b: a HyperEVM pool's contract family — decides its
/// discovery reads, its log decoders and its swap loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum HyperEvmFamily {
    /// Uniswap V3 ABI (`v3`) — Hyperswap V3 included: the same reads,
    /// events and word counts; only its swap callback is renamed (the
    /// executor answers it, H9d).
    V3 = 0,
    /// Aerodrome Slipstream fork (`slipstream`).
    Slipstream = 1,
    /// Algebra Integral v1.0 / v1.2 (`algebra`).
    Algebra = 2,
}

/// HYPARB H3b: one `[hyperevm] pools` entry,
/// `"0x<40 lowercase hex>:<v3|slipstream|algebra>:<dec0>:<dec1>"`.
///
/// The decimals are the operator's claim; the ingress checks them
/// against `decimals()` on chain before a pool's first snapshot, so a
/// typo is a refused pool, never a price off by 10^12.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HyperEvmPool {
    /// Pool contract address.
    pub address: [u8; 20],
    /// Contract family.
    pub family: HyperEvmFamily,
    /// token0 decimals.
    pub dec0: u8,
    /// token1 decimals.
    pub dec1: u8,
}

/// Parse one `[hyperevm] pools` entry (grammar on [`HyperEvmPool`]).
/// `None` for anything else — including UPPERCASE hex: the address is
/// the pool's identity (and its descriptor), so it has one spelling.
#[must_use]
pub fn parse_hyperevm_pool(s: &str) -> Option<HyperEvmPool> {
    let mut parts = s.split(':');
    let addr = parts.next()?;
    let fam = parts.next()?;
    let d0 = parts.next()?;
    let d1 = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let hex = addr.strip_prefix("0x")?;
    let hb = hex.as_bytes();
    if hb.len() != 40 {
        return None;
    }
    let mut address = [0u8; 20];
    let mut i = 0usize;
    while i < 20 {
        let hi = lower_hex_nibble(hb[2 * i])?;
        let lo = lower_hex_nibble(hb[2 * i + 1])?;
        address[i] = (hi << 4) | lo;
        i += 1;
    }
    let family = match fam {
        "v3" => HyperEvmFamily::V3,
        "slipstream" => HyperEvmFamily::Slipstream,
        "algebra" => HyperEvmFamily::Algebra,
        _ => return None,
    };
    let dec = |t: &str| -> Option<u8> {
        if t.is_empty() || t.len() > 2 || !t.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let v: u8 = t.parse().ok()?;
        (v <= HYPEREVM_DECIMALS_MAX).then_some(v)
    };
    Some(HyperEvmPool {
        address,
        family,
        dec0: dec(d0)?,
        dec1: dec(d1)?,
    })
}

const fn lower_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

/// Default E — nearest expiries per options underlying (mvp-plan §8
/// proposal, adopted in the M2 design entry).
pub const OPT_EXPIRIES_DEFAULT: u32 = 2;

/// Default K — strikes nearest ATM per expiry (K/2 at-or-below + K/2
/// above the venue index price; mvp-plan §8 "ATM±4").
pub const OPT_STRIKES_DEFAULT: u32 = 8;

/// Backstop cap for `options_expiries` (config-rejected above).
pub const OPT_EXPIRIES_MAX: u32 = 4;

/// Backstop cap for `options_strikes`; K must also be EVEN (the
/// K/2 + K/2 split around ATM). Worst-case per-underlying working set
/// at the caps: E × K × 2 = 256 instruments.
pub const OPT_STRIKES_MAX: u32 = 32;

/// Max configured options underlyings per venue.
pub const OPT_UNDERLYINGS_MAX: usize = 16;

/// Legacy flat id for the FIRST Polymarket token (pre-8e convention;
/// preserves the H6 demo lineage, worker-map seeds and latency-arb
/// defaults). Every later PM token gets a namespaced id.
pub const LEGACY_PM_ANCHOR_SYM: SymbolId = 42;

/// Legacy flat id for the FIRST Binance spot symbol (the clap-default
/// mirror `binance:btcusdt ↔ 7` the worker knows). Every later spot
/// symbol gets a namespaced id.
pub const LEGACY_BN_ANCHOR_SYM: SymbolId = 7;

const PM_TOKEN_LEN_MIN: usize = 10;
const PM_TOKEN_LEN_MAX: usize = 80;
const BN_SYMBOL_LEN_MAX: usize = 32;
const INSTRUMENT_LEN_MAX: usize = 48;
const HL_COIN_LEN_MAX: usize = 32;

/// BIN15 O2: cap on `[hyperliquid] rolling` entries.
///
/// MIRRORS `ingress_hyperliquid::family::HL_MAX_FAMILIES` — this
/// crate cannot depend on an ingress crate, so the number lives twice
/// and the boot's own `HlFamilyTable::push` refuses anything this
/// check let through (the same split as `coins`, whose real cap is
/// `HL_MAX_COINS`, enforced in the cli's coin-table build).
const HL_ROLLING_MAX: usize = 8;

/// BIN15 O2: ordinal base of the rolling slot pool.
///
/// MIRRORS `ingress_hyperliquid::family::HL_ROLLING_ORDINAL_BASE`.
/// Above every `coins` ordinal (1-based, capped by
/// [`VENUE_LIST_MAX`]), so a family slot can never alias a
/// configured perp.
const HL_ROLLING_ORDINAL_BASE: u32 = 4096;
const OPT_UNDERLYING_LEN_MAX: usize = 24;

// ---------------------------------------------------------------
// Error type
// ---------------------------------------------------------------

/// Parse/validation error with a 1-based source line (0 = not tied to
/// a source line, e.g. an allocation collision or an IO failure).
/// Surfaced once at boot, then fatal — the message is the product.
#[derive(Debug, PartialEq, Eq)]
pub struct UniverseError {
    /// 1-based line number in the config file; 0 when not line-tied.
    pub line: usize,
    /// Human-readable cause, including the offending token where safe.
    pub msg: String,
}

impl ::core::fmt::Display for UniverseError {
    fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
        if self.line > 0 {
            write!(f, "universe config line {}: {}", self.line, self.msg)
        } else {
            write!(f, "universe config: {}", self.msg)
        }
    }
}

impl std::error::Error for UniverseError {}

fn err(line: usize, msg: impl Into<String>) -> UniverseError {
    UniverseError {
        line,
        msg: msg.into(),
    }
}

// ---------------------------------------------------------------
// Parsed model
// ---------------------------------------------------------------

/// One Polymarket market entry (M1-R1: crypto up/down binaries only —
/// enforced editorially by the operator-curated list, not by code).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PmMarket {
    /// A single CLOB token id (decimal string).
    Single(String),
    /// A YES/NO token-id pair (`"<yes>:<no>"` in the file).
    YesNo {
        /// YES-side token id — the tradable leg pairs reference.
        yes: String,
        /// NO-side token id.
        no: String,
    },
}

impl PmMarket {
    /// The market's tradable leg: the single token, or the YES side.
    pub fn yes_token(&self) -> &str {
        match self {
            Self::Single(t) => t,
            Self::YesNo { yes, .. } => yes,
        }
    }
}

/// Capped-universe options policy for ONE venue (M2 design entry,
/// `docs/m2-progress.md` 2026-08-22; mvp-plan §4-M2/§8): the nearest
/// `expiries` expiries × the `strikes` strikes nearest ATM (K/2
/// at-or-below + K/2 above the venue index price), calls AND puts ⇒
/// at most `E × K × 2` instruments per underlying. Instruments are
/// boot-DISCOVERED under the 8e snapshot doctrine — never listed in
/// the file; a chain roll enters at the next boot (M3's daily
/// restart). Empty `underlyings` = options lane OFF for the venue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OptionsPolicy {
    /// Venue-native underlying families exactly as configured
    /// (Deribit currency `"BTC"`; OKX uly `"BTC-USD"` at M2.2).
    pub underlyings: Vec<String>,
    /// E — nearest expiries (1..=[`OPT_EXPIRIES_MAX`]).
    pub expiries: u32,
    /// K — strikes nearest ATM per expiry (EVEN,
    /// 2..=[`OPT_STRIKES_MAX`]).
    pub strikes: u32,
}

impl Default for OptionsPolicy {
    fn default() -> Self {
        Self {
            underlyings: Vec::new(),
            expiries: OPT_EXPIRIES_DEFAULT,
            strikes: OPT_STRIKES_DEFAULT,
        }
    }
}

impl OptionsPolicy {
    /// The lane is ON iff at least one underlying is configured.
    pub fn enabled(&self) -> bool {
        !self.underlyings.is_empty()
    }

    /// Hard per-underlying instrument cap: `E × K × 2` (calls+puts).
    pub fn per_underlying_cap(&self) -> u32 {
        self.expiries * self.strikes * 2
    }
}

/// PMJ (ruling R-PMJ-S15): the default spacing of a rolling leg's depth
/// records, ms — at most one `<label>-depth.pmlr` record per leg per second.
pub const ROLLING_DEPTH_MS_DEFAULT: u32 = 1_000;

/// The widest spacing `[polymarket] rolling_depth_ms` admits, ms.
pub const ROLLING_DEPTH_MS_MAX: u32 = 60_000;

/// PMJ (R-PMJ-S15): the rolling families' depth capture —
/// `[polymarket] rolling_depth` (`false` = no depth record) and
/// `rolling_depth_ms` (the least spacing of one leg's records; `0` = every
/// change, as J1b shipped). Capture only: no lane carries depth, so no
/// member sees a difference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RollingDepth {
    /// Whether the rolling legs' depth is captured at all.
    pub on: bool,
    /// The least spacing of one leg's depth records, ms (0 = every change).
    pub min_ms: u32,
}

impl Default for RollingDepth {
    fn default() -> Self {
        Self {
            on: true,
            min_ms: ROLLING_DEPTH_MS_DEFAULT,
        }
    }
}

/// PMJ J7 (rulings R-PMJ-S17..S19): the most market sockets one rolling
/// pipeline (one period) spreads its families over — one per family.
pub const ROLLING_MARKET_SOCKETS_MAX: u32 = PM_ROLLING_MAX as u32;

/// PMJ J7: the default — one market socket per family (the family cap,
/// so every configured family rides its own socket; 7 families open 7).
pub const ROLLING_MARKET_SOCKETS_DEFAULT: u32 = ROLLING_MARKET_SOCKETS_MAX;

/// PMJ J7 (R-PMJ-S17..S19): `[polymarket] rolling_market_sockets` — how
/// many market sockets each rolling pipeline (15 m, 5 m) spreads its
/// families over: family `f` rides socket `f % n`. `1` is one socket per
/// period, the stream as it was before J7, bit for bit. The venue closes a
/// socket that carries too much (1013 "slow consumer"); a close then
/// withdraws only that socket's families.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RollingMarketSockets {
    /// How many sockets, `1..=`[`ROLLING_MARKET_SOCKETS_MAX`].
    pub n: u32,
}

impl Default for RollingMarketSockets {
    fn default() -> Self {
        Self {
            n: ROLLING_MARKET_SOCKETS_DEFAULT,
        }
    }
}

/// The parsed universe file. Empty lists are valid at PARSE level —
/// the boot refusal law (`assert_bootable`) is applied by the caller
/// after allocation, so tests and tooling can parse partial files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Universe {
    /// `[polymarket] markets` — market entries in file order.
    pub pm_markets: Vec<PmMarket>,
    /// PM15: `[polymarket] rolling` — ROLLING up/down families as
    /// `updown:<asset>:15m` or (PMJ J1b) `updown:<asset>:5m` (lowercase
    /// asset, the slug's own spelling), in file order. Absent or empty is
    /// the pre-PM15 boot, bit for bit.
    ///
    /// A family is not an instrument: it is reserved `SymbolId` slots —
    /// token pairs and `[mark]` (`core_types::pm_roll`) — whose venue
    /// tokens are rebound at every window. A family's index is its rank
    /// among the keys OF ITS PERIOD ([`pm_rolling_15m`],
    /// [`pm_rolling_5m`]): a 5-minute key, wherever it stands, moves no
    /// 15-minute family.
    pub pm_rolling: Vec<String>,
    /// PMJ (R-PMJ-S15): `[polymarket] rolling_depth` / `rolling_depth_ms` —
    /// the rolling legs' depth capture ([`RollingDepth`]; absent = on, one
    /// record per leg per second at most).
    pub pm_rolling_depth: RollingDepth,
    /// PMJ J7 (R-PMJ-S17..S19): `[polymarket] rolling_market_sockets` —
    /// the market sockets per rolling pipeline ([`RollingMarketSockets`];
    /// absent = one per family).
    pub pm_rolling_market_sockets: RollingMarketSockets,
    /// `[binance] spot` — lowercase stream symbols in file order.
    pub binance_spot: Vec<String>,
    /// `[binance] usdm` — USDS-M futures stream symbols in file order.
    pub binance_usdm: Vec<String>,
    /// WS5: `[binance] usdm_dated` — USDS-M DELIVERY (dated) future
    /// stream symbols (`btcusdt_260327` forms) in file order. Same
    /// host + streams as `usdm`; named as a distinct class so the
    /// discovery audit can enforce dated-ness and ordinals get their
    /// own block ([`BN_DATED_ORDINAL_BASE`]).
    pub binance_usdm_dated: Vec<String>,
    /// BX2: `[binance] coinm` — COIN-M perpetual stream symbols
    /// (`btcusd_perp`: `<base>usd_perp`) in file order, own ordinal
    /// block ([`BN_COINM_ORDINAL_BASE`]).
    pub binance_coinm: Vec<String>,
    /// BX2: `[binance] coinm_dated` — COIN-M delivery stream symbols
    /// (`btcusd_261225`: `<base>usd_<yymmdd>`) in file order, own
    /// ordinal block ([`BN_COINM_DATED_ORDINAL_BASE`]).
    pub binance_coinm_dated: Vec<String>,
    /// `[binance] options_underlyings` / `options_expiries` /
    /// `options_strikes` — the M2.4 capped options-chain policy
    /// (underlyings are eapi names, e.g. `"BTCUSDT"`; see
    /// [`OptionsPolicy`]; instruments are boot-discovered on the eapi
    /// lane).
    pub bn_options: OptionsPolicy,
    /// `[okx] instruments` — instIds in file order.
    pub okx_instruments: Vec<String>,
    /// `[okx] depth` — subscribe the 400-level books channel (§4.5).
    pub okx_depth: bool,
    /// `[okx] options_underlyings` / `options_expiries` /
    /// `options_strikes` — the M2.2 capped options-chain policy
    /// (underlyings are OKX `uly` families, e.g. `"BTC-USD"`; see
    /// [`OptionsPolicy`]; instruments are boot-discovered).
    pub okx_options: OptionsPolicy,
    /// `[deribit] instruments` — instrument names in file order.
    pub deribit_instruments: Vec<String>,
    /// WS6: `[deribit] combos` — option-COMBO instrument names in
    /// file order (quote-only BBO capture; combo ORDERS stay
    /// Stage-3). No boot REST validation — the WS2 subscribe
    /// verification is the validator (a misspelled combo never
    /// echoes ⇒ boot fail-fast).
    pub deribit_combos: Vec<String>,
    /// `[deribit] depth` — subscribe the change_id-chained book (§4.5).
    pub deribit_depth: bool,
    /// `[deribit] options_underlyings` / `options_expiries` /
    /// `options_strikes` — the M2.1 capped options-chain policy
    /// (see [`OptionsPolicy`]; instruments are boot-discovered).
    pub deribit_options: OptionsPolicy,
    /// `[hyperliquid] coins` — coin names (HIP-4 `#<enc>` and spot
    /// `@<idx>` forms are ordinary items) in file order.
    pub hl_coins: Vec<String>,
    /// BIN15 O2: `[hyperliquid] rolling` — ROLLING HIP-4 families as
    /// `<out|native>:<COIN>:<15m|1d>`, in file order. Absent or empty
    /// is the pre-BIN15 boot, bit for bit.
    ///
    /// A family is not an instrument: it is a pair of reserved
    /// `SymbolId` slots whose venue coin is rebound as instances are
    /// created and settle (`ingress_hyperliquid::family`). Each entry
    /// therefore allocates TWO manifest rows — `[yes]` and `[no]` —
    /// from the rolling ordinal pool, above every `coins` ordinal.
    pub hl_rolling: Vec<String>,
    /// WS9: `[bybit] spot` — UPPERCASE venue symbols in file order.
    pub bybit_spot: Vec<String>,
    /// WS9: `[bybit] linear` — UPPERCASE linear-perp symbols in file
    /// order (own ordinal block, [`BYBIT_LINEAR_ORDINAL_BASE`]).
    pub bybit_linear: Vec<String>,
    /// MX2/MX5: `[mexc] spot` — UPPERCASE spot symbols (`BTCUSDT`,
    /// tokenized xStocks such as `AAPLXUSDT` are ordinary rows) in file
    /// order.
    pub mexc_spot: Vec<String>,
    /// MX2/MX5: `[mexc] perp` — `BASE_QUOTE` contract symbols
    /// (`BTC_USDT`, TradFi `XAU_USDT` / `AAPLSTOCK_USDT` are ordinary
    /// rows) in file order (own ordinal block,
    /// [`MEXC_PERP_ORDINAL_BASE`]).
    pub mexc_perp: Vec<String>,
    /// HYPARB H3b: `[hyperevm] pools` — pool entries in file order
    /// (grammar on [`HyperEvmPool`]); ordinal `i + 1` of venue byte 8.
    pub hyperevm_pools: Vec<String>,
    /// HC4: `[hypercall] underlyings` / `expiries` / `strikes` — the
    /// O-HC2 capped chain per underlying, boot-DISCOVERED from `/markets`
    /// (see [`OptionsPolicy`]; underlyings are Hypercall's names, e.g.
    /// `"SP500"`, `"BTC"`). Each underlying also names its settlement
    /// index, `hypercall-idx:<U>` at ordinal `i + 1`.
    pub hypercall: OptionsPolicy,
    /// HC4: `[hypercall] summary_every_s` — the REST poller's refresh
    /// period per underlying ([`HC_SUMMARY_EVERY_S_DEFAULT`] when the
    /// key is absent; 0 while the lane is off).
    pub hypercall_summary_every_s: u32,
    /// `[pairs] map` — latency-arb pairs as
    /// `(pm market index, binance spot index)`, both 0-based file
    /// order. Empty = the default pair (0,0) is injected at
    /// allocation when both sides exist.
    pub pairs: Vec<(u32, u32)>,
}

// ---------------------------------------------------------------
// Allocated model (the M1 SymbolId law, applied)
// ---------------------------------------------------------------

/// One allocated Polymarket token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PmToken {
    /// Allocated SymbolId (token[0] → [`LEGACY_PM_ANCHOR_SYM`]).
    pub sym: SymbolId,
    /// The CLOB token id (decimal string) — also the §9.4 descriptor.
    pub token_id: String,
    /// 0-based index of the market entry this token belongs to.
    pub market_index: u32,
    /// True for a `Single` token and for the YES side of a pair.
    pub is_yes: bool,
}

/// One allocated non-PM instrument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instrument {
    /// Allocated SymbolId.
    pub sym: SymbolId,
    /// The venue-native name exactly as configured.
    pub name: String,
    /// §9.4 descriptor (`binance:<sym>`, `binance-usdm:<sym>`,
    /// `okx:<instId>`, `deribit:<name>`, `hyperliquid:<coin>`).
    pub descriptor: String,
}

/// The full allocated universe: every configured instrument with its
/// SymbolId + descriptor, duplicate-checked, plus resolved
/// latency-arb pairs. Consumed by cli boot (venue tables, symbol
/// maps, `build_ai_universe`, `EngineConfig::pairs`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AllocatedUniverse {
    /// Flattened PM tokens (a YES/NO entry contributes YES then NO).
    pub pm_tokens: Vec<PmToken>,
    /// PM15: the rolling slots, FIVE rows per `[polymarket] rolling`
    /// family — `[up0]`, `[down0]`, `[up1]`, `[down1]`, `[mark]` — from the
    /// `core_types::pm_roll` pool (`polymarket-rolling:<key>[<slot>]`).
    pub pm_rolling: Vec<Instrument>,
    /// Binance spot instruments.
    pub bn_spot: Vec<Instrument>,
    /// Binance USDS-M futures instruments.
    pub bn_usdm: Vec<Instrument>,
    /// WS5: Binance USDS-M DATED (delivery) futures instruments —
    /// same `binance-usdm:` descriptor prefix (one fapi lane for
    /// every offline consumer), own ordinal block.
    pub bn_dated: Vec<Instrument>,
    /// BX2: Binance COIN-M perpetuals (`binance-coinm:` descriptors,
    /// own ordinal block).
    pub bn_coinm: Vec<Instrument>,
    /// BX2: Binance COIN-M delivery futures — the same `binance-coinm:`
    /// namespace (the class law reads the suffix), own ordinal block.
    pub bn_coinm_dated: Vec<Instrument>,
    /// OKX instruments.
    pub okx: Vec<Instrument>,
    /// Deribit instruments.
    pub deribit: Vec<Instrument>,
    /// WS6: Deribit option combos (quote-only; own ordinal block).
    pub deribit_combos: Vec<Instrument>,
    /// Hyperliquid coins.
    pub hl: Vec<Instrument>,
    /// WS9: Bybit spot instruments (`bybit:<sym>` descriptors).
    pub bybit_spot: Vec<Instrument>,
    /// WS9: Bybit linear-perp instruments (`bybit-linear:<sym>`).
    pub bybit_linear: Vec<Instrument>,
    /// MX2/MX5: MEXC spot instruments (`mexc:<SYM>` descriptors).
    pub mexc_spot: Vec<Instrument>,
    /// MX2/MX5: MEXC perp instruments (`mexc-perp:<SYM>` — MEXC lists
    /// no dated futures, so this prefix is always `Perp`).
    pub mexc_perp: Vec<Instrument>,
    /// HYPARB H3b: HyperEVM pools (`hyperevm:0x<address>` descriptors,
    /// `Spot` class), file order.
    pub hyperevm: Vec<Instrument>,
    /// HYPARB H3b: the parsed pool entries, index-parallel to
    /// [`Self::hyperevm`].
    pub hyperevm_pools: Vec<HyperEvmPool>,
    /// HC4: the Hypercall settlement indices (`hypercall-idx:<U>`,
    /// `Spot` class, capture-only), ordinal `i + 1` in `underlyings`
    /// order. The options are boot-discovered and allocated by the cli
    /// from [`OPT_ORDINAL_BASE`].
    pub hypercall_idx: Vec<Instrument>,
    /// Latency-arb pairs as `(pm YES-token sym, bn spot sym)`.
    pub pairs: Vec<(SymbolId, SymbolId)>,
}

// ---------------------------------------------------------------
// Default path
// ---------------------------------------------------------------

/// The M1-R2 default config location, `~/multivenue/universe.toml`,
/// tilde-expanded against `$HOME` (same rule as the crate's other
/// home-anchored defaults).
pub fn default_universe_path() -> Result<String, super::ConfigError> {
    super::expand_tilde("~/multivenue/universe.toml")
}

/// Read + parse a universe file. IO failures surface as a line-0
/// [`UniverseError`] naming the path.
pub fn load(path: &Path) -> Result<Universe, UniverseError> {
    let src = std::fs::read_to_string(path)
        .map_err(|e| err(0, format!("cannot read {}: {e}", path.display())))?;
    parse(&src)
}

// ---------------------------------------------------------------
// Parser
// ---------------------------------------------------------------

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum Section {
    None,
    Polymarket,
    Binance,
    Okx,
    Deribit,
    Hyperliquid,
    Bybit,
    Mexc,
    HyperEvm,
    Hypercall,
    Pairs,
}

/// Which typed slot a `key = …` line targets.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum Slot {
    PmMarkets,
    PmRolling,
    PmRollingDepth,
    PmRollingDepthMs,
    PmRollingMarketSockets,
    BnSpot,
    BnUsdm,
    BnUsdmDated,
    BnCoinm,
    BnCoinmDated,
    BnOptUnderlyings,
    BnOptExpiries,
    BnOptStrikes,
    OkxInstr,
    OkxDepth,
    OkxOptUnderlyings,
    OkxOptExpiries,
    OkxOptStrikes,
    DeribitInstr,
    DeribitCombos,
    DeribitDepth,
    DeribitOptUnderlyings,
    DeribitOptExpiries,
    DeribitOptStrikes,
    HlCoins,
    HlRolling,
    BybitSpot,
    BybitLinear,
    MexcSpot,
    MexcPerp,
    HyperEvmPools,
    HcUnderlyings,
    HcExpiries,
    HcStrikes,
    HcSummaryEveryS,
    PairsMap,
}

/// Per-slot element validator for array slots.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum ElemKind {
    PmMarket,
    /// PM15: a rolling-family key, `updown:<asset>:15m`.
    PmRolling,
    BnSymbol,
    /// WS5: dated-future stream symbols (`btcusdt_260327`) — the
    /// spot/usdm alphabet plus the delivery-name underscore.
    BnDatedSymbol,
    /// BX2: COIN-M perpetual stream symbols (`btcusd_perp`).
    BnCoinmSymbol,
    /// BX2: COIN-M delivery stream symbols (`btcusd_261225`).
    BnCoinmDatedSymbol,
    /// WS9: Bybit venue symbols (`BTCUSDT` — uppercase [A-Z0-9]).
    BybitSymbol,
    /// MX2/MX5: MEXC spot symbols (`BTCUSDT` — uppercase [A-Z0-9]).
    MexcSpotSymbol,
    /// MX2/MX5: MEXC contract symbols (`BTC_USDT` — uppercase
    /// [A-Z0-9_], at least one `_`).
    MexcPerpSymbol,
    /// HYPARB H3b: `"0x<addr>:<family>:<dec0>:<dec1>"`.
    HyperEvmPool,
    Instrument,
    HlCoin,
    /// BIN15 O2: a rolling-family key, `<out|native>:<COIN>:<15m|1d>`.
    HlRolling,
    OptUnderlying,
    /// HC4: a Hypercall underlying (`SP500`, `BTC` — UPPERCASE
    /// `[A-Z0-9]`, 1..=[`HC_UNDERLYING_LEN_MAX`]).
    HcUnderlying,
    PairRef,
}

struct PendingArray {
    slot: Slot,
    kind: ElemKind,
    items: Vec<String>,
    /// True when the next non-`]` token must be a comma (an element
    /// was just completed). Carried across lines for multiline arrays.
    need_comma: bool,
    /// Line where the array opened — for the unterminated-array error.
    opened_at: usize,
}

#[derive(Default)]
struct Builder {
    pm_markets: Option<Vec<String>>,
    pm_rolling: Option<Vec<String>>,
    pm_rolling_depth: Option<bool>,
    pm_rolling_depth_ms: Option<u32>,
    pm_rolling_market_sockets: Option<u32>,
    bn_spot: Option<Vec<String>>,
    bn_usdm: Option<Vec<String>>,
    bn_usdm_dated: Option<Vec<String>>,
    bn_coinm: Option<Vec<String>>,
    bn_coinm_dated: Option<Vec<String>>,
    bn_opt_underlyings: Option<Vec<String>>,
    bn_opt_expiries: Option<u32>,
    bn_opt_strikes: Option<u32>,
    okx_instr: Option<Vec<String>>,
    okx_depth: Option<bool>,
    okx_opt_underlyings: Option<Vec<String>>,
    okx_opt_expiries: Option<u32>,
    okx_opt_strikes: Option<u32>,
    deribit_instr: Option<Vec<String>>,
    deribit_combos: Option<Vec<String>>,
    deribit_depth: Option<bool>,
    deribit_opt_underlyings: Option<Vec<String>>,
    deribit_opt_expiries: Option<u32>,
    deribit_opt_strikes: Option<u32>,
    hl_coins: Option<Vec<String>>,
    hl_rolling: Option<Vec<String>>,
    bybit_spot: Option<Vec<String>>,
    bybit_linear: Option<Vec<String>>,
    mexc_spot: Option<Vec<String>>,
    mexc_perp: Option<Vec<String>>,
    hyperevm_pools: Option<Vec<String>>,
    hc_underlyings: Option<Vec<String>>,
    hc_expiries: Option<u32>,
    hc_strikes: Option<u32>,
    hc_summary_every_s: Option<u32>,
    pairs_map: Option<Vec<String>>,
}

/// Parse universe-file source text. See the module docs for the
/// grammar. Returns the first error encountered (fail-fast).
pub fn parse(src: &str) -> Result<Universe, UniverseError> {
    let mut section = Section::None;
    let mut b = Builder::default();
    let mut pending: Option<PendingArray> = None;

    let mut line_no = 0usize;
    for raw in src.lines() {
        line_no += 1;
        let cut = comment_cut(raw);
        let line = raw[..cut].trim();
        if line.is_empty() {
            continue;
        }

        // Continuation of a multiline array.
        if let Some(p) = pending.as_mut() {
            let closed = scan_array_fragment(line, line_no, p)?;
            if closed {
                let done = pending.take().expect("pending checked above");
                store_array(&mut b, done.slot, done.items, line_no)?;
            }
            continue;
        }

        // Section header.
        if let Some(rest) = line.strip_prefix('[') {
            let Some(name) = rest.strip_suffix(']') else {
                return Err(err(line_no, format!("malformed section header `{line}`")));
            };
            section = match name.trim() {
                "polymarket" => Section::Polymarket,
                "binance" => Section::Binance,
                "okx" => Section::Okx,
                "deribit" => Section::Deribit,
                "hyperliquid" => Section::Hyperliquid,
                "bybit" => Section::Bybit,
                "mexc" => Section::Mexc,
                "hyperevm" => Section::HyperEvm,
                "hypercall" => Section::Hypercall,
                "pairs" => Section::Pairs,
                other => {
                    return Err(err(line_no, format!("unknown section `[{other}]`")));
                }
            };
            continue;
        }

        // key = value
        let Some(eq) = line.find('=') else {
            return Err(err(
                line_no,
                format!("expected `key = value`, got `{line}`"),
            ));
        };
        let key = line[..eq].trim();
        let value = line[eq + 1..].trim();
        if key.is_empty() {
            return Err(err(line_no, "empty key before `=`"));
        }
        let slot =
            slot_for(section, key).ok_or_else(|| err(line_no, unknown_key_msg(section, key)))?;

        match slot {
            Slot::OkxDepth | Slot::DeribitDepth | Slot::PmRollingDepth => {
                let v = match value {
                    "true" => true,
                    "false" => false,
                    other => {
                        return Err(err(
                            line_no,
                            format!("`{key}` expects `true` or `false`, got `{other}`"),
                        ));
                    }
                };
                store_bool(&mut b, slot, v, line_no)?;
            }
            Slot::BnOptExpiries
            | Slot::BnOptStrikes
            | Slot::OkxOptExpiries
            | Slot::OkxOptStrikes
            | Slot::DeribitOptExpiries
            | Slot::DeribitOptStrikes
            | Slot::HcExpiries
            | Slot::HcStrikes
            | Slot::HcSummaryEveryS
            | Slot::PmRollingDepthMs
            | Slot::PmRollingMarketSockets => {
                let v = parse_uint(key, value, line_no)?;
                store_int(&mut b, slot, v, line_no)?;
            }
            _ => {
                let Some(after_bracket) = value.strip_prefix('[') else {
                    return Err(err(
                        line_no,
                        format!("`{key}` expects a `[\"…\", …]` string array"),
                    ));
                };
                let mut p = PendingArray {
                    slot,
                    kind: elem_kind(slot),
                    items: Vec::new(),
                    need_comma: false,
                    opened_at: line_no,
                };
                let closed = scan_array_fragment(after_bracket.trim_start(), line_no, &mut p)?;
                if closed {
                    store_array(&mut b, p.slot, p.items, line_no)?;
                } else {
                    pending = Some(p);
                }
            }
        }
    }

    if let Some(p) = pending {
        return Err(err(p.opened_at, "array `[` is never closed with `]`"));
    }

    finalize(b)
}

/// Byte index where a quote-aware trailing comment starts (or the
/// full length when there is none). A `#` inside a `"…"` string —
/// e.g. the HIP-4 coin `"#330"` — never starts a comment.
fn comment_cut(raw: &str) -> usize {
    let bytes = raw.as_bytes();
    let mut in_str = false;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => in_str = !in_str,
            b'#' if !in_str => return i,
            _ => {}
        }
        i += 1;
    }
    bytes.len()
}

fn slot_for(section: Section, key: &str) -> Option<Slot> {
    match (section, key) {
        (Section::Polymarket, "markets") => Some(Slot::PmMarkets),
        (Section::Polymarket, "rolling") => Some(Slot::PmRolling),
        (Section::Polymarket, "rolling_depth") => Some(Slot::PmRollingDepth),
        (Section::Polymarket, "rolling_depth_ms") => Some(Slot::PmRollingDepthMs),
        (Section::Polymarket, "rolling_market_sockets") => Some(Slot::PmRollingMarketSockets),
        (Section::Binance, "spot") => Some(Slot::BnSpot),
        (Section::Binance, "usdm") => Some(Slot::BnUsdm),
        (Section::Binance, "usdm_dated") => Some(Slot::BnUsdmDated),
        (Section::Binance, "coinm") => Some(Slot::BnCoinm),
        (Section::Binance, "coinm_dated") => Some(Slot::BnCoinmDated),
        (Section::Binance, "options_underlyings") => Some(Slot::BnOptUnderlyings),
        (Section::Binance, "options_expiries") => Some(Slot::BnOptExpiries),
        (Section::Binance, "options_strikes") => Some(Slot::BnOptStrikes),
        (Section::Okx, "instruments") => Some(Slot::OkxInstr),
        (Section::Okx, "depth") => Some(Slot::OkxDepth),
        (Section::Okx, "options_underlyings") => Some(Slot::OkxOptUnderlyings),
        (Section::Okx, "options_expiries") => Some(Slot::OkxOptExpiries),
        (Section::Okx, "options_strikes") => Some(Slot::OkxOptStrikes),
        (Section::Deribit, "instruments") => Some(Slot::DeribitInstr),
        (Section::Deribit, "combos") => Some(Slot::DeribitCombos),
        (Section::Deribit, "depth") => Some(Slot::DeribitDepth),
        (Section::Deribit, "options_underlyings") => Some(Slot::DeribitOptUnderlyings),
        (Section::Deribit, "options_expiries") => Some(Slot::DeribitOptExpiries),
        (Section::Deribit, "options_strikes") => Some(Slot::DeribitOptStrikes),
        (Section::Hyperliquid, "coins") => Some(Slot::HlCoins),
        (Section::Hyperliquid, "rolling") => Some(Slot::HlRolling),
        (Section::Bybit, "spot") => Some(Slot::BybitSpot),
        (Section::Bybit, "linear") => Some(Slot::BybitLinear),
        (Section::Mexc, "spot") => Some(Slot::MexcSpot),
        (Section::Mexc, "perp") => Some(Slot::MexcPerp),
        (Section::HyperEvm, "pools") => Some(Slot::HyperEvmPools),
        (Section::Hypercall, "underlyings") => Some(Slot::HcUnderlyings),
        (Section::Hypercall, "expiries") => Some(Slot::HcExpiries),
        (Section::Hypercall, "strikes") => Some(Slot::HcStrikes),
        (Section::Hypercall, "summary_every_s") => Some(Slot::HcSummaryEveryS),
        (Section::Pairs, "map") => Some(Slot::PairsMap),
        _ => None,
    }
}

fn unknown_key_msg(section: Section, key: &str) -> String {
    match section {
        Section::None => format!("`{key}` appears before any [section] header"),
        _ => format!("unknown key `{key}` in {section:?} section"),
    }
}

fn elem_kind(slot: Slot) -> ElemKind {
    match slot {
        Slot::PmMarkets => ElemKind::PmMarket,
        Slot::PmRolling => ElemKind::PmRolling,
        Slot::BnSpot | Slot::BnUsdm => ElemKind::BnSymbol,
        Slot::BnUsdmDated => ElemKind::BnDatedSymbol,
        Slot::BnCoinm => ElemKind::BnCoinmSymbol,
        Slot::BnCoinmDated => ElemKind::BnCoinmDatedSymbol,
        Slot::BybitSpot | Slot::BybitLinear => ElemKind::BybitSymbol,
        Slot::MexcSpot => ElemKind::MexcSpotSymbol,
        Slot::MexcPerp => ElemKind::MexcPerpSymbol,
        Slot::HyperEvmPools => ElemKind::HyperEvmPool,
        Slot::OkxInstr | Slot::DeribitInstr | Slot::DeribitCombos => ElemKind::Instrument,
        Slot::HlCoins => ElemKind::HlCoin,
        Slot::HlRolling => ElemKind::HlRolling,
        Slot::BnOptUnderlyings | Slot::OkxOptUnderlyings | Slot::DeribitOptUnderlyings => {
            ElemKind::OptUnderlying
        }
        Slot::HcUnderlyings => ElemKind::HcUnderlying,
        Slot::PairsMap => ElemKind::PairRef,
        Slot::OkxDepth
        | Slot::DeribitDepth
        | Slot::BnOptExpiries
        | Slot::BnOptStrikes
        | Slot::OkxOptExpiries
        | Slot::OkxOptStrikes
        | Slot::DeribitOptExpiries
        | Slot::DeribitOptStrikes
        | Slot::HcExpiries
        | Slot::HcStrikes
        | Slot::HcSummaryEveryS
        | Slot::PmRollingDepth
        | Slot::PmRollingDepthMs
        | Slot::PmRollingMarketSockets => {
            unreachable!("bool/int slots have no elements")
        }
    }
}

/// Scan one (comment-stripped, trimmed) fragment of an array body.
/// Returns `Ok(true)` when the closing `]` was consumed. The fragment
/// may be empty (a blank continuation line).
fn scan_array_fragment(
    fragment: &str,
    line_no: usize,
    p: &mut PendingArray,
) -> Result<bool, UniverseError> {
    let bytes = fragment.as_bytes();
    let mut i = 0usize;
    loop {
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
            i += 1;
        }
        if i >= bytes.len() {
            return Ok(false); // continue on the next line
        }
        match bytes[i] {
            b']' => {
                let rest = fragment[i + 1..].trim();
                if !rest.is_empty() {
                    return Err(err(line_no, format!("unexpected `{rest}` after `]`")));
                }
                return Ok(true);
            }
            b',' => {
                if !p.need_comma {
                    return Err(err(line_no, "unexpected `,` in array"));
                }
                p.need_comma = false;
                i += 1;
            }
            b'"' => {
                if p.need_comma {
                    return Err(err(line_no, "missing `,` between array elements"));
                }
                let (s, next) = scan_string(fragment, i, line_no)?;
                validate_elem(p.kind, &s, line_no)?;
                p.items.push(s);
                p.need_comma = true;
                i = next;
            }
            other => {
                return Err(err(
                    line_no,
                    format!(
                        "unexpected `{}` in array (elements are quoted strings)",
                        other as char
                    ),
                ));
            }
        }
    }
}

/// Scan a `"…"` string starting at `start` (which must index a `"`).
/// No escape sequences: a `\` inside the string is an error. Returns
/// the string contents and the index just past the closing quote.
fn scan_string(
    fragment: &str,
    start: usize,
    line_no: usize,
) -> Result<(String, usize), UniverseError> {
    let bytes = fragment.as_bytes();
    debug_assert_eq!(bytes[start], b'"');
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                let s = &fragment[start + 1..i];
                return Ok((s.to_string(), i + 1));
            }
            b'\\' => {
                return Err(err(
                    line_no,
                    "escape sequences are not supported inside strings",
                ));
            }
            b if b < 0x20 => {
                return Err(err(line_no, "control character inside string"));
            }
            _ => i += 1,
        }
    }
    Err(err(
        line_no,
        "unterminated string (strings cannot span lines)",
    ))
}

// ---------------------------------------------------------------
// Element validation
// ---------------------------------------------------------------

fn validate_elem(kind: ElemKind, s: &str, line_no: usize) -> Result<(), UniverseError> {
    match kind {
        ElemKind::PmMarket => validate_pm_entry(s, line_no),
        ElemKind::PmRolling => validate_pm_rolling(s, line_no),
        ElemKind::BnSymbol => validate_bn_symbol(s, line_no),
        ElemKind::BnDatedSymbol => validate_bn_dated_symbol(s, line_no),
        ElemKind::BnCoinmSymbol => validate_bn_coinm_symbol(s, false, line_no),
        ElemKind::BnCoinmDatedSymbol => validate_bn_coinm_symbol(s, true, line_no),
        ElemKind::BybitSymbol => validate_bybit_symbol(s, line_no),
        ElemKind::MexcSpotSymbol => validate_mexc_spot_symbol(s, line_no),
        ElemKind::MexcPerpSymbol => validate_mexc_perp_symbol(s, line_no),
        ElemKind::HyperEvmPool => {
            if parse_hyperevm_pool(s).is_some() {
                Ok(())
            } else {
                Err(err(
                    line_no,
                    format!(
                        "bad HyperEVM pool `{s}` (want \"0x<40 lowercase hex>:\
                         <v3|slipstream|algebra>:<dec0>:<dec1>\", decimals 0..={HYPEREVM_DECIMALS_MAX})"
                    ),
                ))
            }
        }
        ElemKind::Instrument => validate_name(s, INSTRUMENT_LEN_MAX, "instrument", line_no),
        ElemKind::HlCoin => validate_name(s, HL_COIN_LEN_MAX, "coin", line_no),
        ElemKind::HlRolling => validate_hl_rolling(s, line_no),
        ElemKind::OptUnderlying => {
            validate_name(s, OPT_UNDERLYING_LEN_MAX, "options underlying", line_no)
        }
        ElemKind::HcUnderlying => validate_hc_underlying(s, line_no),
        ElemKind::PairRef => validate_pair_ref(s, line_no).map(|_| ()),
    }
}

fn is_pm_token(s: &str) -> bool {
    (PM_TOKEN_LEN_MIN..=PM_TOKEN_LEN_MAX).contains(&s.len())
        && s.bytes().all(|b| b.is_ascii_digit())
}

fn validate_pm_entry(s: &str, line_no: usize) -> Result<(), UniverseError> {
    let mut parts = s.split(':');
    let first = parts.next().unwrap_or("");
    match (parts.next(), parts.next()) {
        (None, _) => {
            if is_pm_token(first) {
                Ok(())
            } else {
                Err(err(
                    line_no,
                    format!(
                        "bad PM token id `{s}` (want {PM_TOKEN_LEN_MIN}..={PM_TOKEN_LEN_MAX} \
                         decimal digits, or `yes:no`)"
                    ),
                ))
            }
        }
        (Some(second), None) => {
            if !is_pm_token(first) || !is_pm_token(second) {
                return Err(err(
                    line_no,
                    format!("bad PM `yes:no` entry `{s}` (both sides must be token ids)"),
                ));
            }
            if first == second {
                return Err(err(
                    line_no,
                    "PM `yes:no` entry has identical sides".to_string(),
                ));
            }
            Ok(())
        }
        (Some(_), Some(_)) => Err(err(
            line_no,
            format!("bad PM entry `{s}` (more than one `:`)"),
        )),
    }
}

/// PM15: the asset of a validated 15-minute `[polymarket] rolling` key
/// (`updown:<asset>:15m` → `<asset>`, the slug's spelling); `None` for a
/// 5-minute key ([`pm5_rolling_asset`]).
#[must_use]
pub fn pm_rolling_asset(key: &str) -> Option<&str> {
    let rest = key.strip_prefix("updown:")?;
    let asset = rest.strip_suffix(":15m")?;
    if asset.is_empty() || asset.contains(':') {
        return None;
    }
    Some(asset)
}

/// PMJ J1b: the asset of a validated 5-minute `[polymarket] rolling` key
/// (`updown:<asset>:5m` → `<asset>`); `None` for a 15-minute key.
#[must_use]
pub fn pm5_rolling_asset(key: &str) -> Option<&str> {
    let rest = key.strip_prefix("updown:")?;
    let asset = rest.strip_suffix(":5m")?;
    if asset.is_empty() || asset.contains(':') {
        return None;
    }
    Some(asset)
}

/// PMJ J1b: the 15-minute keys of `[polymarket] rolling`, in file order —
/// what slot 9 and the 15-minute ingress index as families. Boot-only.
#[must_use]
pub fn pm_rolling_15m(keys: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(keys.len());
    for k in keys {
        if pm_rolling_asset(k).is_some() {
            out.push(k.clone());
        }
    }
    out
}

/// PMJ J1b: the 5-minute keys of `[polymarket] rolling`, in file order —
/// the 5-minute ingress's families. Boot-only.
#[must_use]
pub fn pm_rolling_5m(keys: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(keys.len());
    for k in keys {
        if pm5_rolling_asset(k).is_some() {
            out.push(k.clone());
        }
    }
    out
}

/// PM15: `updown:<asset>:15m` — the slug's own spelling: `<asset>` is
/// 1..=15 bytes of `[a-z0-9]` (`btc-updown-15m-<open epoch>`). PMJ J1b:
/// `updown:<asset>:5m` too (`btc-updown-5m-<open epoch>`).
fn validate_pm_rolling(s: &str, line_no: usize) -> Result<(), UniverseError> {
    let mut it = s.split(':');
    let kind = it.next().unwrap_or("");
    let asset = it.next().unwrap_or("");
    let period = it.next().unwrap_or("");
    if it.next().is_some() || kind != "updown" {
        return Err(err(
            line_no,
            format!("rolling family `{s}`: want updown:<asset>:<15m|5m>"),
        ));
    }
    if period != "15m" && period != "5m" {
        return Err(err(
            line_no,
            format!("rolling family `{s}`: only the 15m and 5m periods exist"),
        ));
    }
    if asset.is_empty()
        || asset.len() > 15
        || !asset
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    {
        return Err(err(
            line_no,
            format!("rolling family `{s}`: asset must be 1..=15 bytes of [a-z0-9]"),
        ));
    }
    Ok(())
}

fn validate_bn_symbol(s: &str, line_no: usize) -> Result<(), UniverseError> {
    let ok = !s.is_empty()
        && s.len() <= BN_SYMBOL_LEN_MAX
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    if ok {
        Ok(())
    } else {
        Err(err(
            line_no,
            format!("bad Binance symbol `{s}` (want lowercase [a-z0-9], 1..={BN_SYMBOL_LEN_MAX})"),
        ))
    }
}

/// WS9: Bybit venue symbols are UPPERCASE `[A-Z0-9]` (`BTCUSDT`,
/// `1000PEPEUSDT`) — the venue takes them verbatim in topics and
/// REST queries, so the config carries the wire form directly.
fn validate_bybit_symbol(s: &str, line_no: usize) -> Result<(), UniverseError> {
    let ok = !s.is_empty()
        && s.len() <= BN_SYMBOL_LEN_MAX
        && s.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
    if ok {
        Ok(())
    } else {
        Err(err(
            line_no,
            format!("bad Bybit symbol `{s}` (want UPPERCASE [A-Z0-9], 1..={BN_SYMBOL_LEN_MAX})"),
        ))
    }
}

/// MX2/MX5: MEXC spot symbols are UPPERCASE `[A-Z0-9]`, no separator
/// (`BTCUSDT`, xStocks `AAPLXUSDT`) — the venue's `exchangeInfo` and
/// the PB channel suffix carry them verbatim.
fn validate_mexc_spot_symbol(s: &str, line_no: usize) -> Result<(), UniverseError> {
    let ok = !s.is_empty()
        && s.len() <= BN_SYMBOL_LEN_MAX
        && s.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
    if ok {
        Ok(())
    } else {
        Err(err(
            line_no,
            format!("bad MEXC spot symbol `{s}` (want UPPERCASE [A-Z0-9], 1..={BN_SYMBOL_LEN_MAX})"),
        ))
    }
}

/// MX2/MX5: MEXC contract symbols are `BASE_QUOTE` — UPPERCASE
/// `[A-Z0-9_]` with at least one `_` (`BTC_USDT`, `XAU_USDT`,
/// `AAPLSTOCK_USDT`). The underscore is REQUIRED: a separator-less
/// name here is almost certainly a misfiled `spot` entry.
fn validate_mexc_perp_symbol(s: &str, line_no: usize) -> Result<(), UniverseError> {
    let ok = !s.is_empty()
        && s.len() <= BN_SYMBOL_LEN_MAX
        && s.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && s.contains('_');
    if ok {
        Ok(())
    } else {
        Err(err(
            line_no,
            format!(
                "bad MEXC perp symbol `{s}` (want UPPERCASE [A-Z0-9_] with a `_`, \
                 1..={BN_SYMBOL_LEN_MAX})"
            ),
        ))
    }
}

/// WS5: dated delivery names are `<base>_<yymmdd>` — the usdm
/// alphabet plus exactly the underscore. The underscore is REQUIRED:
/// a plain perp symbol here is almost certainly a misfiled `usdm`
/// entry (the discovery audit would also refuse it as non-dated).
fn validate_bn_dated_symbol(s: &str, line_no: usize) -> Result<(), UniverseError> {
    let ok = !s.is_empty()
        && s.len() <= BN_SYMBOL_LEN_MAX
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && s.bytes().filter(|b| *b == b'_').count() == 1
        && !s.starts_with('_')
        && !s.ends_with('_');
    if ok {
        Ok(())
    } else {
        Err(err(
            line_no,
            format!(
                "bad Binance dated symbol `{s}` (want `<base>_<yymmdd>` lowercase, 1..={BN_SYMBOL_LEN_MAX})"
            ),
        ))
    }
}

/// BX2: COIN-M stream symbols are `<coin>usd_perp` (perpetual) or
/// `<coin>usd_<yymmdd>` (delivery) — lowercase `[a-z0-9]`, exactly one
/// `_`. The suffix is REQUIRED to match the list: a `_perp` name in
/// `coinm_dated` (or a dated one in `coinm`) is refused here, before
/// the discovery audit would refuse it as the wrong class — and the
/// `usd` quote keeps a USDⓈ-M name (`btcusdt_261225`) out of both.
fn validate_bn_coinm_symbol(s: &str, dated: bool, line_no: usize) -> Result<(), UniverseError> {
    let shape_ok = match s.split_once('_') {
        Some((base, tail)) => {
            let base_ok = base.len() > 3
                && base.ends_with("usd")
                && base
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
            let tail_ok = if dated {
                tail.len() == 6 && tail.bytes().all(|b| b.is_ascii_digit())
            } else {
                tail == "perp"
            };
            base_ok && tail_ok
        }
        None => false,
    };
    if shape_ok && s.len() <= BN_SYMBOL_LEN_MAX {
        Ok(())
    } else {
        let want = if dated {
            "`<coin>usd_<yymmdd>`"
        } else {
            "`<coin>usd_perp`"
        };
        Err(err(
            line_no,
            format!("bad Binance COIN-M symbol `{s}` (want {want} lowercase, 1..={BN_SYMBOL_LEN_MAX})"),
        ))
    }
}

/// BIN15 O2: `<out|native>:<COIN>:<15m|1d>`.
///
/// The crossed forms (`out:…:1d`, `native:…:15m`) are REFUSED: neither
/// exists on the venue, and accepting one would mean guessing which
/// settlement law it followed. Mirrors
/// `ingress_hyperliquid::family::HlFamilyTable::parse_key`, which
/// refuses the same set at boot.
fn validate_hl_rolling(s: &str, line_no: usize) -> Result<(), UniverseError> {
    let mut it = s.split(':');
    let deployer = it.next().unwrap_or("");
    let underlying = it.next().unwrap_or("");
    let period = it.next().unwrap_or("");
    if it.next().is_some() {
        return Err(err(
            line_no,
            format!("rolling family `{s}`: want <out|native>:<COIN>:<15m|1d>"),
        ));
    }
    let pairing_ok = matches!((deployer, period), ("out", "15m") | ("native", "1d"));
    if !pairing_ok {
        return Err(err(
            line_no,
            format!("rolling family `{s}`: only `out:<COIN>:15m` and `native:<COIN>:1d` exist"),
        ));
    }
    if underlying.is_empty() || underlying.len() > 15 {
        return Err(err(
            line_no,
            format!("rolling family `{s}`: underlying must be 1..=15 bytes"),
        ));
    }
    if !underlying
        .bytes()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return Err(err(
            line_no,
            format!("rolling family `{s}`: underlying must be [A-Z0-9]"),
        ));
    }
    Ok(())
}

/// HC4: Hypercall underlyings are its own UPPERCASE names (`SP500`,
/// `SPCX`, `BTC`) — the `/markets` `underlying` field and the instrument
/// names' first segment carry them verbatim, and `-` would split a name.
fn validate_hc_underlying(s: &str, line_no: usize) -> Result<(), UniverseError> {
    let ok = !s.is_empty()
        && s.len() <= HC_UNDERLYING_LEN_MAX
        && s.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
    if ok {
        Ok(())
    } else {
        Err(err(
            line_no,
            format!("bad Hypercall underlying `{s}` (want UPPERCASE [A-Z0-9], 1..={HC_UNDERLYING_LEN_MAX})"),
        ))
    }
}

fn validate_name(s: &str, max: usize, what: &str, line_no: usize) -> Result<(), UniverseError> {
    let ok = !s.is_empty()
        && s.len() <= max
        && s.bytes().all(|b| (0x21..=0x7E).contains(&b) && b != b'"');
    if ok {
        Ok(())
    } else {
        Err(err(
            line_no,
            format!("bad {what} `{s}` (want printable ASCII, no spaces, 1..={max})"),
        ))
    }
}

fn validate_pair_ref(s: &str, line_no: usize) -> Result<(u32, u32), UniverseError> {
    let bad = || {
        err(
            line_no,
            format!("bad pair `{s}` (want `P:B` with 0-based decimal indices)"),
        )
    };
    let mut parts = s.split(':');
    let p = parts.next().ok_or_else(bad)?;
    let bsym = parts.next().ok_or_else(bad)?;
    if parts.next().is_some() || p.is_empty() || bsym.is_empty() {
        return Err(bad());
    }
    let p: u32 = p.parse().map_err(|_| bad())?;
    let bsym: u32 = bsym.parse().map_err(|_| bad())?;
    Ok((p, bsym))
}

// ---------------------------------------------------------------
// Builder storage + finalize
// ---------------------------------------------------------------

fn store_array(
    b: &mut Builder,
    slot: Slot,
    items: Vec<String>,
    line_no: usize,
) -> Result<(), UniverseError> {
    let dup = |name: &str| err(line_no, format!("duplicate key `{name}`"));
    match slot {
        Slot::PmMarkets => {
            if b.pm_markets.replace(items).is_some() {
                return Err(dup("markets"));
            }
        }
        Slot::PmRolling => {
            if b.pm_rolling.replace(items).is_some() {
                return Err(dup("rolling"));
            }
        }
        Slot::BnSpot => {
            if b.bn_spot.replace(items).is_some() {
                return Err(dup("spot"));
            }
        }
        Slot::BnUsdm => {
            if b.bn_usdm.replace(items).is_some() {
                return Err(dup("usdm"));
            }
        }
        Slot::BnUsdmDated => {
            if b.bn_usdm_dated.replace(items).is_some() {
                return Err(dup("usdm_dated"));
            }
        }
        Slot::BnCoinm => {
            if b.bn_coinm.replace(items).is_some() {
                return Err(dup("coinm"));
            }
        }
        Slot::BnCoinmDated => {
            if b.bn_coinm_dated.replace(items).is_some() {
                return Err(dup("coinm_dated"));
            }
        }
        Slot::OkxInstr => {
            if b.okx_instr.replace(items).is_some() {
                return Err(dup("instruments"));
            }
        }
        Slot::DeribitInstr => {
            if b.deribit_instr.replace(items).is_some() {
                return Err(dup("instruments"));
            }
        }
        Slot::DeribitCombos => {
            if b.deribit_combos.replace(items).is_some() {
                return Err(dup("combos"));
            }
        }
        Slot::DeribitOptUnderlyings => {
            if b.deribit_opt_underlyings.replace(items).is_some() {
                return Err(dup("options_underlyings"));
            }
        }
        Slot::OkxOptUnderlyings => {
            if b.okx_opt_underlyings.replace(items).is_some() {
                return Err(dup("options_underlyings"));
            }
        }
        Slot::BnOptUnderlyings => {
            if b.bn_opt_underlyings.replace(items).is_some() {
                return Err(dup("options_underlyings"));
            }
        }
        Slot::HlCoins => {
            if b.hl_coins.replace(items).is_some() {
                return Err(dup("coins"));
            }
        }
        Slot::HlRolling => {
            if b.hl_rolling.replace(items).is_some() {
                return Err(dup("rolling"));
            }
        }
        Slot::BybitSpot => {
            if b.bybit_spot.replace(items).is_some() {
                return Err(dup("spot"));
            }
        }
        Slot::BybitLinear => {
            if b.bybit_linear.replace(items).is_some() {
                return Err(dup("linear"));
            }
        }
        Slot::MexcSpot => {
            if b.mexc_spot.replace(items).is_some() {
                return Err(dup("spot"));
            }
        }
        Slot::MexcPerp => {
            if b.mexc_perp.replace(items).is_some() {
                return Err(dup("perp"));
            }
        }
        Slot::HyperEvmPools => {
            if b.hyperevm_pools.replace(items).is_some() {
                return Err(dup("pools"));
            }
        }
        Slot::HcUnderlyings => {
            if b.hc_underlyings.replace(items).is_some() {
                return Err(dup("underlyings"));
            }
        }
        Slot::PairsMap => {
            if b.pairs_map.replace(items).is_some() {
                return Err(dup("map"));
            }
        }
        Slot::OkxDepth
        | Slot::DeribitDepth
        | Slot::BnOptExpiries
        | Slot::BnOptStrikes
        | Slot::OkxOptExpiries
        | Slot::OkxOptStrikes
        | Slot::DeribitOptExpiries
        | Slot::DeribitOptStrikes
        | Slot::HcExpiries
        | Slot::HcStrikes
        | Slot::HcSummaryEveryS
        | Slot::PmRollingDepth
        | Slot::PmRollingDepthMs
        | Slot::PmRollingMarketSockets => {
            unreachable!("bool/int slots never store arrays")
        }
    }
    Ok(())
}

fn store_bool(b: &mut Builder, slot: Slot, v: bool, line_no: usize) -> Result<(), UniverseError> {
    match slot {
        Slot::OkxDepth => {
            if b.okx_depth.replace(v).is_some() {
                return Err(err(line_no, "duplicate key `depth`"));
            }
        }
        Slot::DeribitDepth => {
            if b.deribit_depth.replace(v).is_some() {
                return Err(err(line_no, "duplicate key `depth`"));
            }
        }
        Slot::PmRollingDepth => {
            if b.pm_rolling_depth.replace(v).is_some() {
                return Err(err(line_no, "duplicate key `rolling_depth`"));
            }
        }
        _ => unreachable!("array slots never store bools"),
    }
    Ok(())
}

/// Parse a bare non-negative decimal integer value (M2.1 grammar
/// extension): ASCII digits only — no sign, no `_` separators, no
/// leading zeros (except `0` itself), at most 7 digits (always fits
/// `u32`).
fn parse_uint(key: &str, value: &str, line_no: usize) -> Result<u32, UniverseError> {
    let bytes = value.as_bytes();
    let ok = !bytes.is_empty()
        && bytes.len() <= 7
        && bytes.iter().all(|b| b.is_ascii_digit())
        && !(bytes.len() > 1 && bytes[0] == b'0');
    if !ok {
        return Err(err(
            line_no,
            format!(
                "`{key}` expects a bare decimal integer (no sign/`_`/leading zeros), got `{value}`"
            ),
        ));
    }
    value
        .parse::<u32>()
        .map_err(|_| err(line_no, format!("`{key}` integer `{value}` out of range")))
}

fn store_int(b: &mut Builder, slot: Slot, v: u32, line_no: usize) -> Result<(), UniverseError> {
    match slot {
        Slot::DeribitOptExpiries => {
            if b.deribit_opt_expiries.replace(v).is_some() {
                return Err(err(line_no, "duplicate key `options_expiries`"));
            }
        }
        Slot::DeribitOptStrikes => {
            if b.deribit_opt_strikes.replace(v).is_some() {
                return Err(err(line_no, "duplicate key `options_strikes`"));
            }
        }
        Slot::OkxOptExpiries => {
            if b.okx_opt_expiries.replace(v).is_some() {
                return Err(err(line_no, "duplicate key `options_expiries`"));
            }
        }
        Slot::OkxOptStrikes => {
            if b.okx_opt_strikes.replace(v).is_some() {
                return Err(err(line_no, "duplicate key `options_strikes`"));
            }
        }
        Slot::BnOptExpiries => {
            if b.bn_opt_expiries.replace(v).is_some() {
                return Err(err(line_no, "duplicate key `options_expiries`"));
            }
        }
        Slot::BnOptStrikes => {
            if b.bn_opt_strikes.replace(v).is_some() {
                return Err(err(line_no, "duplicate key `options_strikes`"));
            }
        }
        Slot::HcExpiries => {
            if b.hc_expiries.replace(v).is_some() {
                return Err(err(line_no, "duplicate key `expiries`"));
            }
        }
        Slot::HcStrikes => {
            if b.hc_strikes.replace(v).is_some() {
                return Err(err(line_no, "duplicate key `strikes`"));
            }
        }
        Slot::HcSummaryEveryS => {
            if b.hc_summary_every_s.replace(v).is_some() {
                return Err(err(line_no, "duplicate key `summary_every_s`"));
            }
        }
        Slot::PmRollingDepthMs => {
            if b.pm_rolling_depth_ms.replace(v).is_some() {
                return Err(err(line_no, "duplicate key `rolling_depth_ms`"));
            }
        }
        Slot::PmRollingMarketSockets => {
            if b.pm_rolling_market_sockets.replace(v).is_some() {
                return Err(err(line_no, "duplicate key `rolling_market_sockets`"));
            }
        }
        _ => unreachable!("non-integer slots never store integers"),
    }
    Ok(())
}

fn check_unique(list: &[String], what: &str) -> Result<(), UniverseError> {
    for i in 1..list.len() {
        for j in 0..i {
            if list[i] == list[j] {
                return Err(err(0, format!("duplicate {what} `{}`", list[i])));
            }
        }
    }
    Ok(())
}

fn check_cap(len: usize, cap: usize, what: &str) -> Result<(), UniverseError> {
    if len > cap {
        return Err(err(0, format!("too many {what} ({len} > cap {cap})")));
    }
    Ok(())
}

fn finalize(b: Builder) -> Result<Universe, UniverseError> {
    // PM entries: parse the string forms into the typed model.
    let mut pm_markets: Vec<PmMarket> = Vec::new();
    let raw_pm = b.pm_markets.unwrap_or_default();
    for raw in &raw_pm {
        let s = raw.as_str();
        match s.split_once(':') {
            None => pm_markets.push(PmMarket::Single(s.to_string())),
            Some((yes, no)) => pm_markets.push(PmMarket::YesNo {
                yes: yes.to_string(),
                no: no.to_string(),
            }),
        }
    }
    let pm_rolling = b.pm_rolling.unwrap_or_default();
    let binance_spot = b.bn_spot.unwrap_or_default();
    let binance_usdm = b.bn_usdm.unwrap_or_default();
    let binance_usdm_dated = b.bn_usdm_dated.unwrap_or_default();
    let binance_coinm = b.bn_coinm.unwrap_or_default();
    let binance_coinm_dated = b.bn_coinm_dated.unwrap_or_default();
    let okx_instruments = b.okx_instr.unwrap_or_default();
    let deribit_instruments = b.deribit_instr.unwrap_or_default();
    let deribit_combos = b.deribit_combos.unwrap_or_default();
    let hl_coins = b.hl_coins.unwrap_or_default();
    let hl_rolling = b.hl_rolling.unwrap_or_default();
    let bybit_spot = b.bybit_spot.unwrap_or_default();
    let bybit_linear = b.bybit_linear.unwrap_or_default();
    let mexc_spot = b.mexc_spot.unwrap_or_default();
    let mexc_perp = b.mexc_perp.unwrap_or_default();
    let hyperevm_pools = b.hyperevm_pools.unwrap_or_default();

    // Caps.
    check_cap(pm_markets.len(), PM_MARKETS_MAX, "PM markets")?;
    check_cap(
        pm_rolling_15m(&pm_rolling).len(),
        PM_ROLLING_MAX,
        "Polymarket rolling families",
    )?;
    check_cap(
        pm_rolling_5m(&pm_rolling).len(),
        PM5_ROLLING_MAX,
        "Polymarket 5m rolling families",
    )?;
    check_cap(binance_spot.len(), VENUE_LIST_MAX, "Binance spot symbols")?;
    check_cap(binance_usdm.len(), VENUE_LIST_MAX, "Binance usdm symbols")?;
    check_cap(
        binance_usdm_dated.len(),
        VENUE_LIST_MAX,
        "Binance usdm_dated symbols",
    )?;
    check_cap(binance_coinm.len(), VENUE_LIST_MAX, "Binance coinm symbols")?;
    check_cap(
        binance_coinm_dated.len(),
        VENUE_LIST_MAX,
        "Binance coinm_dated symbols",
    )?;
    check_cap(okx_instruments.len(), VENUE_LIST_MAX, "OKX instruments")?;
    check_cap(
        deribit_instruments.len(),
        VENUE_LIST_MAX,
        "Deribit instruments",
    )?;
    check_cap(deribit_combos.len(), DERIBIT_COMBOS_MAX, "Deribit combos")?;
    check_cap(hl_coins.len(), VENUE_LIST_MAX, "Hyperliquid coins")?;
    check_cap(
        hl_rolling.len(),
        HL_ROLLING_MAX,
        "Hyperliquid rolling families",
    )?;
    // WS9: per-CONNECTION table capacity, tighter than the shared
    // list max (crates/ingress-bybit BYBIT_MAX_SYMBOLS = 64).
    check_cap(bybit_spot.len(), 64, "Bybit spot symbols")?;
    check_cap(bybit_linear.len(), 64, "Bybit linear symbols")?;
    // MX2/MX5: see [`MEXC_LIST_MAX`] (spot 15 symbols/socket at the
    // measured 30-sub cap, futures ~13/socket — plan §4 D1).
    check_cap(mexc_spot.len(), MEXC_LIST_MAX, "MEXC spot symbols")?;
    check_cap(mexc_perp.len(), MEXC_LIST_MAX, "MEXC perp symbols")?;
    check_cap(hyperevm_pools.len(), HYPEREVM_POOLS_MAX, "HyperEVM pools")?;

    // Within-list duplicates (a duplicate = double subscribe + two
    // ids for one stream — always a config mistake).
    let mut pm_tokens_flat: Vec<String> = Vec::new();
    for m in &pm_markets {
        match m {
            PmMarket::Single(t) => pm_tokens_flat.push(t.clone()),
            PmMarket::YesNo { yes, no } => {
                pm_tokens_flat.push(yes.clone());
                pm_tokens_flat.push(no.clone());
            }
        }
    }
    check_unique(&pm_tokens_flat, "PM token id")?;
    check_unique(&binance_spot, "Binance spot symbol")?;
    check_unique(&binance_usdm, "Binance usdm symbol")?;
    check_unique(&binance_usdm_dated, "Binance usdm_dated symbol")?;
    check_unique(&binance_coinm, "Binance coinm symbol")?;
    check_unique(&binance_coinm_dated, "Binance coinm_dated symbol")?;
    check_unique(&okx_instruments, "OKX instrument")?;
    check_unique(&deribit_instruments, "Deribit instrument")?;
    check_unique(&deribit_combos, "Deribit combo")?;
    // WS6: a combo listed as a plain instrument too would double-
    // subscribe its quote channel and mint two ids for one name.
    for s in &deribit_combos {
        if deribit_instruments.contains(s) {
            return Err(err(
                0,
                format!("`{s}` appears in both `instruments` and `combos` — pick one"),
            ));
        }
    }
    check_unique(&hl_coins, "Hyperliquid coin")?;
    check_unique(&hl_rolling, "Hyperliquid rolling family")?;
    check_unique(&pm_rolling, "Polymarket rolling family")?;
    check_unique(&bybit_spot, "Bybit spot symbol")?;
    check_unique(&bybit_linear, "Bybit linear symbol")?;
    check_unique(&mexc_spot, "MEXC spot symbol")?;
    check_unique(&mexc_perp, "MEXC perp symbol")?;
    // HYPARB H3b: one pool, one entry — keyed on the ADDRESS, so the
    // same pool listed twice with different decimals is still refused.
    let pool_addrs: Vec<String> = hyperevm_pools
        .iter()
        .map(|p| p.split(':').next().unwrap_or_default().to_owned())
        .collect();
    check_unique(&pool_addrs, "HyperEVM pool address")?;
    // MX2: `spot` and `perp` cannot overlap BY ALPHABET — spot rejects
    // `_`, perp requires one — so no cross-list check is needed.
    // WS5 note: `usdm` and `usdm_dated` cannot overlap BY ALPHABET —
    // plain usdm symbols reject `_`, dated symbols require exactly
    // one — so no cross-list check is needed here.
    // BX2: `coinm` and `coinm_dated` cannot overlap each other (`_perp`
    // against six digits) or `usdm` (no `_`) — but both fit
    // `usdm_dated`'s wider alphabet (`btcusd_261225` has its one `_`),
    // and one name in two lists would mint two ids for one stream.
    for s in binance_coinm.iter().chain(binance_coinm_dated.iter()) {
        if binance_usdm_dated.contains(s) {
            return Err(err(
                0,
                format!("`{s}` appears in both `usdm_dated` and a COIN-M list — pick one"),
            ));
        }
    }

    // Options policies (M2.1 deribit, M2.2 okx) — one law, per venue.
    let deribit_options = finalize_options_policy(
        "Deribit",
        "options_",
        b.deribit_opt_underlyings.unwrap_or_default(),
        b.deribit_opt_expiries,
        b.deribit_opt_strikes,
    )?;
    let okx_options = finalize_options_policy(
        "OKX",
        "options_",
        b.okx_opt_underlyings.unwrap_or_default(),
        b.okx_opt_expiries,
        b.okx_opt_strikes,
    )?;
    let bn_options = finalize_options_policy(
        "Binance",
        "options_",
        b.bn_opt_underlyings.unwrap_or_default(),
        b.bn_opt_expiries,
        b.bn_opt_strikes,
    )?;
    // HC4: the same law under the section's own key names, plus the
    // one-frame subscribe's table cap and the poller cadence.
    let hypercall = finalize_options_policy(
        "Hypercall",
        "",
        b.hc_underlyings.unwrap_or_default(),
        b.hc_expiries,
        b.hc_strikes,
    )?;
    let hc_rows = hypercall.underlyings.len() as u32 * hypercall.per_underlying_cap();
    if hc_rows > HC_INSTRUMENTS_MAX {
        return Err(err(
            0,
            format!(
                "Hypercall universe {} underlyings × {} expiries × {} strikes × 2 = {hc_rows} \
                 instruments exceeds the one-frame subscribe cap {HC_INSTRUMENTS_MAX}",
                hypercall.underlyings.len(),
                hypercall.expiries,
                hypercall.strikes
            ),
        ));
    }
    if hypercall.underlyings.is_empty() && b.hc_summary_every_s.is_some() {
        return Err(err(
            0,
            "Hypercall `summary_every_s` set but `underlyings` is empty — remove the knob or \
             configure underlyings",
        ));
    }
    // 0 while the lane is off, so a file without `[hypercall]` parses to
    // the pre-HC4 universe bit for bit.
    let hypercall_summary_every_s = if hypercall.enabled() {
        b.hc_summary_every_s.unwrap_or(HC_SUMMARY_EVERY_S_DEFAULT)
    } else {
        0
    };
    if hypercall.enabled()
        && !(HC_SUMMARY_EVERY_S_MIN..=HC_SUMMARY_EVERY_S_MAX).contains(&hypercall_summary_every_s)
    {
        return Err(err(
            0,
            format!(
                "Hypercall `summary_every_s` {hypercall_summary_every_s} out of range \
                 {HC_SUMMARY_EVERY_S_MIN}..={HC_SUMMARY_EVERY_S_MAX}"
            ),
        ));
    }

    // PMJ (R-PMJ-S15): the rolling depth capture's policy.
    let pm_rolling_depth_ms = b.pm_rolling_depth_ms.unwrap_or(ROLLING_DEPTH_MS_DEFAULT);
    if pm_rolling_depth_ms > ROLLING_DEPTH_MS_MAX {
        return Err(err(
            0,
            format!(
                "Polymarket `rolling_depth_ms` {pm_rolling_depth_ms} out of range \
                 0..={ROLLING_DEPTH_MS_MAX} (0 = every change)"
            ),
        ));
    }
    let pm_rolling_depth = RollingDepth {
        on: b.pm_rolling_depth.unwrap_or(true),
        min_ms: pm_rolling_depth_ms,
    };

    // PMJ J7 (R-PMJ-S17..S19): the market sockets per rolling pipeline.
    let n = b
        .pm_rolling_market_sockets
        .unwrap_or(ROLLING_MARKET_SOCKETS_DEFAULT);
    if !(1..=ROLLING_MARKET_SOCKETS_MAX).contains(&n) {
        return Err(err(
            0,
            format!(
                "Polymarket `rolling_market_sockets` {n} out of range \
                 1..={ROLLING_MARKET_SOCKETS_MAX} (1 = one socket per period)"
            ),
        ));
    }
    let pm_rolling_market_sockets = RollingMarketSockets { n };

    // Pairs: re-parse (validated per element already), range-check.
    let mut pairs: Vec<(u32, u32)> = Vec::new();
    let raw_pairs = b.pairs_map.unwrap_or_default();
    for raw in &raw_pairs {
        let (p, bsym) = validate_pair_ref(raw, 0)?;
        if p as usize >= pm_markets.len() {
            return Err(err(
                0,
                format!(
                    "pair `{raw}` references PM market {p} but only {} configured",
                    pm_markets.len()
                ),
            ));
        }
        if bsym as usize >= binance_spot.len() {
            return Err(err(
                0,
                format!(
                    "pair `{raw}` references Binance spot {bsym} but only {} configured",
                    binance_spot.len()
                ),
            ));
        }
        if pairs.contains(&(p, bsym)) {
            return Err(err(0, format!("duplicate pair `{raw}`")));
        }
        pairs.push((p, bsym));
    }

    Ok(Universe {
        pm_markets,
        pm_rolling,
        pm_rolling_depth,
        pm_rolling_market_sockets,
        binance_spot,
        binance_usdm,
        binance_usdm_dated,
        binance_coinm,
        binance_coinm_dated,
        okx_instruments,
        okx_depth: b.okx_depth.unwrap_or(false),
        deribit_instruments,
        deribit_combos,
        deribit_depth: b.deribit_depth.unwrap_or(false),
        deribit_options,
        okx_options,
        bn_options,
        hl_coins,
        hl_rolling,
        bybit_spot,
        bybit_linear,
        mexc_spot,
        mexc_perp,
        hyperevm_pools,
        hypercall,
        hypercall_summary_every_s,
        pairs,
    })
}

/// Validate one venue's options-policy keys (M2 shared law): the
/// integer knobs are meaningless without underlyings (fail-fast);
/// underlyings dup-checked and capped; E 1..=[`OPT_EXPIRIES_MAX`];
/// K EVEN, 2..=[`OPT_STRIKES_MAX`]. Defaults apply when the integer
/// keys are absent. `key` is the section's key prefix — `options_` in
/// a mixed venue's section, empty in `[hypercall]` (options-only) — so
/// every message names the key the operator actually wrote.
fn finalize_options_policy(
    venue: &str,
    key: &str,
    underlyings: Vec<String>,
    expiries_key: Option<u32>,
    strikes_key: Option<u32>,
) -> Result<OptionsPolicy, UniverseError> {
    check_cap(
        underlyings.len(),
        OPT_UNDERLYINGS_MAX,
        &format!("{venue} options underlyings"),
    )?;
    check_unique(&underlyings, &format!("{venue} options underlying"))?;
    if underlyings.is_empty() && (expiries_key.is_some() || strikes_key.is_some()) {
        return Err(err(
            0,
            format!(
                "{venue} `{key}expiries`/`{key}strikes` set but \
                 `{key}underlyings` is empty — remove the knobs or configure underlyings"
            ),
        ));
    }
    let expiries = expiries_key.unwrap_or(OPT_EXPIRIES_DEFAULT);
    let strikes = strikes_key.unwrap_or(OPT_STRIKES_DEFAULT);
    if expiries == 0 || expiries > OPT_EXPIRIES_MAX {
        return Err(err(
            0,
            format!("{venue} `{key}expiries` {expiries} out of range 1..={OPT_EXPIRIES_MAX}"),
        ));
    }
    if !(2..=OPT_STRIKES_MAX).contains(&strikes) || strikes % 2 != 0 {
        return Err(err(
            0,
            format!(
                "{venue} `{key}strikes` {strikes} must be EVEN and in 2..={OPT_STRIKES_MAX} \
                 (K/2 strikes each side of ATM)"
            ),
        ));
    }
    Ok(OptionsPolicy {
        underlyings,
        expiries,
        strikes,
    })
}

// ---------------------------------------------------------------
// Allocation (the M1 SymbolId law)
// ---------------------------------------------------------------

/// Apply the M1 allocation law to a parsed universe (see the module
/// docs and `docs/mvp-progress.md` M1a design):
///
/// - PM tokens flatten in file order (YES then NO per pair entry);
///   token\[0\] → [`LEGACY_PM_ANCHOR_SYM`], token\[i≥1\] →
///   `make_symbol_id(Polymarket, i+1)`.
/// - Binance spot\[0\] → [`LEGACY_BN_ANCHOR_SYM`], spot\[i≥1\] →
///   `make_symbol_id(Binance, i+1)`; usdm\[j\] →
///   `make_symbol_id(Binance, BN_USDM_ORDINAL_BASE + j + 1)`.
/// - OKX/Deribit/HL: `make_symbol_id(venue, i+1)` (the standing 8e
///   flag-order convention, now file-order).
/// - Any duplicate id across the whole universe is a fatal error
///   (the flat legacy anchors could only collide at absurd list
///   sizes — the check makes it impossible SILENTLY).
/// - Empty `[pairs]` with both sides non-empty injects the default
///   pair (market 0 × spot 0).
/// - Boot-DISCOVERED options instruments are NOT allocated here — the
///   cli allocates them post-discovery from [`OPT_ORDINAL_BASE`]
///   (M2.1c), disjoint from every file-order ordinal by construction.
pub fn allocate(u: &Universe) -> Result<AllocatedUniverse, UniverseError> {
    allocate_with_anchors(u, LEGACY_PM_ANCHOR_SYM, LEGACY_BN_ANCHOR_SYM)
}

/// [`allocate`] with explicit anchor ids for PM token\[0\] and
/// Binance spot\[0\] — the cli's legacy `--polymarket-sym-id` /
/// `--binance-sym-id` single-market override lane. The universe-wide
/// duplicate check covers custom anchors like any other id.
pub fn allocate_with_anchors(
    u: &Universe,
    pm_anchor: SymbolId,
    bn_anchor: SymbolId,
) -> Result<AllocatedUniverse, UniverseError> {
    let mut out = AllocatedUniverse::default();

    // PM tokens.
    let mut flat = 0u32;
    for m in 0..u.pm_markets.len() {
        let midx = m as u32;
        let push_token =
            |token: &str, is_yes: bool, flat: &mut u32, out: &mut AllocatedUniverse| {
                let sym = if *flat == 0 {
                    pm_anchor
                } else {
                    make_symbol_id(VenueId::Polymarket, *flat + 1)
                };
                out.pm_tokens.push(PmToken {
                    sym,
                    token_id: token.to_string(),
                    market_index: midx,
                    is_yes,
                });
                *flat += 1;
            };
        match &u.pm_markets[m] {
            PmMarket::Single(t) => push_token(t, true, &mut flat, &mut out),
            PmMarket::YesNo { yes, no } => {
                push_token(yes, true, &mut flat, &mut out);
                push_token(no, false, &mut flat, &mut out);
            }
        }
    }

    // PM15: five rows per 15-minute ROLLING family — the two Up/Down
    // pairs (window parity) and the mark (`core_types::pm_roll::PM_SLOT_TAGS`);
    // PMJ J1b: seven per 5-minute family — three pairs and the mark
    // (`PM5_SLOT_TAGS`). A family's index is its rank among its period's
    // keys. Which window a slot means at a time is a
    // `ChannelId::InstrumentRoll` event, never a manifest column.
    let mut f15 = 0usize;
    let mut f5 = 0usize;
    for key in &u.pm_rolling {
        if pm5_rolling_asset(key).is_some() {
            for off in 0..PM5_ROLLING_STRIDE {
                let name = format!("{key}[{}]", PM5_SLOT_TAGS[off as usize]);
                out.pm_rolling.push(Instrument {
                    sym: pm5_slot_sym(f5, off),
                    descriptor: format!("polymarket-rolling:{name}"),
                    name,
                });
            }
            f5 += 1;
        } else {
            for off in 0..PM_ROLLING_STRIDE {
                let name = format!("{key}[{}]", PM_SLOT_TAGS[off as usize]);
                out.pm_rolling.push(Instrument {
                    sym: pm_slot_sym(f15, off),
                    descriptor: format!("polymarket-rolling:{name}"),
                    name,
                });
            }
            f15 += 1;
        }
    }

    // Binance spot + usdm.
    for i in 0..u.binance_spot.len() {
        let sym = if i == 0 {
            bn_anchor
        } else {
            make_symbol_id(VenueId::Binance, i as u32 + 1)
        };
        let name = u.binance_spot[i].clone();
        out.bn_spot.push(Instrument {
            sym,
            descriptor: format!("binance:{name}"),
            name,
        });
    }
    for j in 0..u.binance_usdm.len() {
        let sym = make_symbol_id(VenueId::Binance, BN_USDM_ORDINAL_BASE + j as u32 + 1);
        let name = u.binance_usdm[j].clone();
        out.bn_usdm.push(Instrument {
            sym,
            descriptor: format!("binance-usdm:{name}"),
            name,
        });
    }
    // WS5: dated (delivery) futures — own ordinal block, shared
    // `binance-usdm:` descriptor namespace (one fapi lane offline).
    for j in 0..u.binance_usdm_dated.len() {
        let sym = make_symbol_id(VenueId::Binance, BN_DATED_ORDINAL_BASE + j as u32 + 1);
        let name = u.binance_usdm_dated[j].clone();
        out.bn_dated.push(Instrument {
            sym,
            descriptor: format!("binance-usdm:{name}"),
            name,
        });
    }
    // BX2 (O-BX3): COIN-M perpetuals and delivery futures — two
    // blocks, one `binance-coinm:` namespace (the class law reads the
    // `_perp` / `_yymmdd` suffix; inverse is a discovery-row flag,
    // never a class).
    for j in 0..u.binance_coinm.len() {
        let sym = make_symbol_id(VenueId::Binance, BN_COINM_ORDINAL_BASE + j as u32 + 1);
        let name = u.binance_coinm[j].clone();
        out.bn_coinm.push(Instrument {
            sym,
            descriptor: format!("binance-coinm:{name}"),
            name,
        });
    }
    for j in 0..u.binance_coinm_dated.len() {
        let sym = make_symbol_id(VenueId::Binance, BN_COINM_DATED_ORDINAL_BASE + j as u32 + 1);
        let name = u.binance_coinm_dated[j].clone();
        out.bn_coinm_dated.push(Instrument {
            sym,
            descriptor: format!("binance-coinm:{name}"),
            name,
        });
    }

    // OKX / Deribit / HL — the standing per-venue convention.
    for i in 0..u.okx_instruments.len() {
        let name = u.okx_instruments[i].clone();
        out.okx.push(Instrument {
            sym: make_symbol_id(VenueId::Okx, i as u32 + 1),
            descriptor: format!("okx:{name}"),
            name,
        });
    }
    for i in 0..u.deribit_instruments.len() {
        let name = u.deribit_instruments[i].clone();
        out.deribit.push(Instrument {
            sym: make_symbol_id(VenueId::Deribit, i as u32 + 1),
            descriptor: format!("deribit:{name}"),
            name,
        });
    }
    // WS6: option combos — own ordinal block, same descriptor
    // namespace (offline consumers resolve by name).
    for i in 0..u.deribit_combos.len() {
        let name = u.deribit_combos[i].clone();
        out.deribit_combos.push(Instrument {
            sym: make_symbol_id(VenueId::Deribit, DERIBIT_COMBO_ORDINAL_BASE + i as u32 + 1),
            descriptor: format!("deribit:{name}"),
            name,
        });
    }
    for i in 0..u.hl_coins.len() {
        let name = u.hl_coins[i].clone();
        out.hl.push(Instrument {
            sym: make_symbol_id(VenueId::Hyperliquid, i as u32 + 1),
            descriptor: format!("hyperliquid:{name}"),
            name,
        });
    }
    // BIN15 O2: two rows per ROLLING family — the reserved Yes/No
    // slots. The manifest stays TWO COLUMNS: which instance a slot
    // means at a time is a `ChannelId::InstrumentRoll` event, never a
    // third column here.
    for i in 0..u.hl_rolling.len() {
        let key = &u.hl_rolling[i];
        for (side, tag) in ["yes", "no"].iter().enumerate() {
            let name = format!("{key}[{tag}]");
            out.hl.push(Instrument {
                sym: make_symbol_id(
                    VenueId::Hyperliquid,
                    HL_ROLLING_ORDINAL_BASE + (2 * i + side) as u32,
                ),
                descriptor: format!("hyperliquid:{name}"),
                name,
            });
        }
    }
    // WS9: Bybit — spot from ordinal 1, linear from its own block
    // (the Binance spot/usdm split; venue byte 6).
    for i in 0..u.bybit_spot.len() {
        let name = u.bybit_spot[i].clone();
        out.bybit_spot.push(Instrument {
            sym: make_symbol_id(VenueId::Bybit, i as u32 + 1),
            descriptor: format!("bybit:{name}"),
            name,
        });
    }
    for j in 0..u.bybit_linear.len() {
        let name = u.bybit_linear[j].clone();
        out.bybit_linear.push(Instrument {
            sym: make_symbol_id(VenueId::Bybit, BYBIT_LINEAR_ORDINAL_BASE + j as u32 + 1),
            descriptor: format!("bybit-linear:{name}"),
            name,
        });
    }
    // MX2/MX5 (plan §4 D9): MEXC — spot from ordinal 1, perp from its
    // own block (venue byte 7). `mexc-perp:` is always Perp: MEXC lists
    // no dated futures.
    for i in 0..u.mexc_spot.len() {
        let name = u.mexc_spot[i].clone();
        out.mexc_spot.push(Instrument {
            sym: make_symbol_id(VenueId::Mexc, i as u32 + 1),
            descriptor: format!("mexc:{name}"),
            name,
        });
    }
    for j in 0..u.mexc_perp.len() {
        let name = u.mexc_perp[j].clone();
        out.mexc_perp.push(Instrument {
            sym: make_symbol_id(VenueId::Mexc, MEXC_PERP_ORDINAL_BASE + j as u32 + 1),
            descriptor: format!("mexc-perp:{name}"),
            name,
        });
    }
    // HYPARB H3b: HyperEVM pools — ordinal i + 1 of venue byte 8, the
    // pool's book slot (`core_fill::amm_pool_index`). Append, never
    // reorder: a reordered list re-keys every pool on the tape.
    for i in 0..u.hyperevm_pools.len() {
        let entry = &u.hyperevm_pools[i];
        let Some(pool) = parse_hyperevm_pool(entry) else {
            return Err(err(0, format!("bad HyperEVM pool `{entry}`")));
        };
        let name = entry.split(':').next().unwrap_or_default().to_owned();
        out.hyperevm.push(Instrument {
            sym: make_symbol_id(VenueId::HyperEvm, i as u32 + 1),
            descriptor: format!("hyperevm:{name}"),
            name,
        });
        out.hyperevm_pools.push(pool);
    }
    // HC4: one settlement-index sym per Hypercall underlying, ordinal
    // i + 1 of venue byte 9 (the options sit above, from
    // OPT_ORDINAL_BASE, allocated by the cli after discovery).
    for i in 0..u.hypercall.underlyings.len() {
        let name = u.hypercall.underlyings[i].clone();
        out.hypercall_idx.push(Instrument {
            sym: make_symbol_id(VenueId::Hypercall, i as u32 + 1),
            descriptor: format!("hypercall-idx:{name}"),
            name,
        });
    }

    // Universe-wide duplicate-id check (fail fast, name both sides).
    let mut all: Vec<(SymbolId, &str)> = Vec::new();
    for t in &out.pm_tokens {
        all.push((t.sym, t.token_id.as_str()));
    }
    for group in [
        &out.pm_rolling,
        &out.bn_spot,
        &out.bn_usdm,
        &out.bn_dated,
        &out.bn_coinm,
        &out.bn_coinm_dated,
        &out.okx,
        &out.deribit,
        &out.deribit_combos,
        &out.hl,
        &out.bybit_spot,
        &out.bybit_linear,
        &out.mexc_spot,
        &out.mexc_perp,
        &out.hyperevm,
        &out.hypercall_idx,
    ] {
        for inst in group {
            all.push((inst.sym, inst.descriptor.as_str()));
        }
    }
    for i in 1..all.len() {
        for j in 0..i {
            if all[i].0 == all[j].0 {
                return Err(err(
                    0,
                    format!(
                        "SymbolId collision: {} and {} both allocate id {} — \
                         shrink the colliding list (legacy anchors 42/7 reserve those ids)",
                        all[j].1, all[i].1, all[i].0
                    ),
                ));
            }
        }
    }

    // Pairs: explicit refs, or the default (0,0) when both sides exist.
    if u.pairs.is_empty() {
        if !u.pm_markets.is_empty() && !u.binance_spot.is_empty() {
            out.pairs
                .push((pm_market_yes_sym(&out, 0), out.bn_spot[0].sym));
        }
    } else {
        for k in 0..u.pairs.len() {
            let (p, bsym) = u.pairs[k];
            out.pairs
                .push((pm_market_yes_sym(&out, p), out.bn_spot[bsym as usize].sym));
        }
    }

    Ok(out)
}

/// The YES-token sym of market entry `market_index` (first flattened
/// token of that entry). Callers pass range-checked indices (parse
/// enforced them); debug-asserted here.
fn pm_market_yes_sym(a: &AllocatedUniverse, market_index: u32) -> SymbolId {
    for t in &a.pm_tokens {
        if t.market_index == market_index && t.is_yes {
            return t.sym;
        }
    }
    debug_assert!(false, "pair references a market with no YES token");
    SymbolId::MAX
}

/// The M1 boot refusal law for config-driven boots: at least one PM
/// market (venue-blind refusal, extended) and at least one Binance
/// spot symbol (the latency-arb pair anchor; relaxing this is
/// deliberately deferred past M1), which together guarantee at least
/// one pair.
pub fn assert_bootable(a: &AllocatedUniverse) -> Result<(), UniverseError> {
    if a.pm_tokens.is_empty() {
        return Err(err(
            0,
            "no Polymarket markets configured — boot refuses to run venue-blind",
        ));
    }
    if a.bn_spot.is_empty() {
        return Err(err(
            0,
            "no Binance spot symbols configured — the latency-arb pair anchor is required in M1",
        ));
    }
    debug_assert!(
        !a.pairs.is_empty(),
        "both sides exist ⇒ default pair injected"
    );
    Ok(())
}

/// [`assert_bootable`] for the recorder build, which trades nothing, and for
/// `trend` alone, which trades Binance on paper: a Polymarket market is optional
/// there (some networks do not resolve the venue at all). The Binance spot anchor
/// stays required.
pub fn assert_recordable(a: &AllocatedUniverse) -> Result<(), UniverseError> {
    if a.bn_spot.is_empty() {
        return Err(err(
            0,
            "no Binance spot symbols configured — the latency-arb pair anchor is required in the recorder too",
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------
// Tests
// ---------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const T1: &str =
        "57748138085022719760345772310040703848567377822400132842014290209986511882046";
    const T2: &str = "1234567890123456789";
    const T3: &str = "9876543210987654321";

    fn full_src() -> String {
        format!(
            r##"
# full example (mirrors universe.toml.example)
[polymarket]
markets = [
  "{T1}",
  "{T2}:{T3}",   # a YES/NO pair
]

[binance]
spot = ["btcusdt", "ethusdt"]
usdm = ["btcusdt"]

[okx]
instruments = ["BTC-USDT", "ETH-USDT-SWAP"]
depth = false
options_underlyings = ["BTC-USD"]
options_expiries = 1
options_strikes = 4

[deribit]
instruments = ["BTC-PERPETUAL"]
depth = true
options_underlyings = ["BTC", "ETH"]
options_expiries = 2
options_strikes = 8

[hyperliquid]
coins = ["BTC", "#330"]
rolling = ["out:BTC:15m", "native:ETH:1d"]

[pairs]
map = ["0:0", "1:1"]
"##
        )
    }

    #[test]
    fn a_recorder_needs_no_polymarket_market_and_an_engine_does() {
        let alloc = |src: &str| {
            allocate_with_anchors(&parse(src).unwrap(), LEGACY_PM_ANCHOR_SYM, LEGACY_BN_ANCHOR_SYM)
                .unwrap()
        };
        for src in [
            "[binance]\nspot = [\"btcusdt\"]\n",
            "[polymarket]\nmarkets = []\n[binance]\nspot = [\"btcusdt\"]\n",
        ] {
            let a = alloc(src);
            assert!(assert_recordable(&a).is_ok());
            assert!(assert_bootable(&a).unwrap_err().to_string().contains("venue-blind"));
        }
        let a = alloc(&format!("[polymarket]\nmarkets = [\"{T1}\"]\n"));
        assert!(assert_recordable(&a).is_err(), "the Binance anchor stays");
    }

    #[test]
    fn full_example_parses() {
        let u = parse(&full_src()).expect("full example must parse");
        assert_eq!(u.pm_markets.len(), 2);
        assert_eq!(u.pm_markets[0], PmMarket::Single(T1.to_string()));
        assert_eq!(
            u.pm_markets[1],
            PmMarket::YesNo {
                yes: T2.to_string(),
                no: T3.to_string()
            }
        );
        assert_eq!(u.binance_spot, vec!["btcusdt", "ethusdt"]);
        assert_eq!(u.binance_usdm, vec!["btcusdt"]);
        assert_eq!(u.okx_instruments, vec!["BTC-USDT", "ETH-USDT-SWAP"]);
        assert!(!u.okx_depth);
        assert_eq!(u.okx_options.underlyings, vec!["BTC-USD"]);
        assert_eq!(u.okx_options.expiries, 1);
        assert_eq!(u.okx_options.strikes, 4);
        assert_eq!(u.okx_options.per_underlying_cap(), 8);
        assert_eq!(u.deribit_instruments, vec!["BTC-PERPETUAL"]);
        assert!(u.deribit_depth);
        assert_eq!(u.deribit_options.underlyings, vec!["BTC", "ETH"]);
        assert_eq!(u.deribit_options.expiries, 2);
        assert_eq!(u.deribit_options.strikes, 8);
        assert!(u.deribit_options.enabled());
        assert_eq!(u.deribit_options.per_underlying_cap(), 32);
        assert_eq!(u.hl_coins, vec!["BTC", "#330"]);
        assert_eq!(u.hl_rolling, vec!["out:BTC:15m", "native:ETH:1d"]);
        assert_eq!(u.pairs, vec![(0, 0), (1, 1)]);
    }

    #[test]
    fn full_example_allocates_per_the_law() {
        let a = allocate(&parse(&full_src()).unwrap()).expect("allocates");
        // PM: token[0] = legacy 42; then namespaced ordinals 2, 3.
        assert_eq!(a.pm_tokens[0].sym, 42);
        assert!(a.pm_tokens[0].is_yes);
        assert_eq!(a.pm_tokens[1].sym, make_symbol_id(VenueId::Polymarket, 2));
        assert_eq!(a.pm_tokens[2].sym, make_symbol_id(VenueId::Polymarket, 3));
        assert!(!a.pm_tokens[2].is_yes);
        assert_eq!(a.pm_tokens[2].market_index, 1);
        // BN: spot[0] = legacy 7; spot[1] namespaced; usdm block base.
        assert_eq!(a.bn_spot[0].sym, 7);
        assert_eq!(a.bn_spot[0].descriptor, "binance:btcusdt");
        assert_eq!(a.bn_spot[1].sym, make_symbol_id(VenueId::Binance, 2));
        assert_eq!(
            a.bn_usdm[0].sym,
            make_symbol_id(VenueId::Binance, BN_USDM_ORDINAL_BASE + 1)
        );
        assert_eq!(a.bn_usdm[0].descriptor, "binance-usdm:btcusdt");
        // Standing convention venues.
        assert_eq!(a.okx[0].sym, make_symbol_id(VenueId::Okx, 1));
        assert_eq!(a.okx[1].descriptor, "okx:ETH-USDT-SWAP");
        assert_eq!(a.deribit[0].sym, make_symbol_id(VenueId::Deribit, 1));
        assert_eq!(a.hl[1].descriptor, "hyperliquid:#330");
        // BIN15 O2: two reserved rows per rolling family, from the
        // pool base, after every configured coin.
        assert_eq!(a.hl.len(), 2 + 4);
        assert_eq!(a.hl[2].descriptor, "hyperliquid:out:BTC:15m[yes]");
        assert_eq!(a.hl[2].name, "out:BTC:15m[yes]");
        assert_eq!(
            a.hl[2].sym,
            make_symbol_id(VenueId::Hyperliquid, HL_ROLLING_ORDINAL_BASE)
        );
        assert_eq!(a.hl[3].descriptor, "hyperliquid:out:BTC:15m[no]");
        assert_eq!(
            a.hl[3].sym,
            make_symbol_id(VenueId::Hyperliquid, HL_ROLLING_ORDINAL_BASE + 1)
        );
        assert_eq!(a.hl[5].descriptor, "hyperliquid:native:ETH:1d[no]");
        assert_eq!(
            a.hl[5].sym,
            make_symbol_id(VenueId::Hyperliquid, HL_ROLLING_ORDINAL_BASE + 3)
        );
        // Pairs resolve to (yes sym, spot sym).
        assert_eq!(
            a.pairs,
            vec![
                (42, 7),
                (
                    make_symbol_id(VenueId::Polymarket, 2),
                    make_symbol_id(VenueId::Binance, 2)
                )
            ]
        );
        assert_bootable(&a).expect("bootable");
    }

    #[test]
    fn usdm_dated_parses_allocates_own_block_and_rejects_overlap() {
        // WS5: the dated class is named in the grammar; ordinals come
        // from BN_DATED_ORDINAL_BASE; descriptors share the
        // `binance-usdm:` namespace (one fapi lane offline).
        let src = "[binance]\nspot=[\"btcusdt\"]\nusdm=[\"btcusdt\"]\nusdm_dated=[\"btcusdt_260327\",\"btcusdt_261225\"]\n";
        let u = parse(src).unwrap();
        assert_eq!(
            u.binance_usdm_dated,
            vec!["btcusdt_260327", "btcusdt_261225"]
        );
        let a = allocate(&u).unwrap();
        assert_eq!(a.bn_dated.len(), 2);
        assert_eq!(
            a.bn_dated[0].sym,
            make_symbol_id(VenueId::Binance, BN_DATED_ORDINAL_BASE + 1)
        );
        assert_eq!(a.bn_dated[0].descriptor, "binance-usdm:btcusdt_260327");
        assert_eq!(
            a.bn_dated[1].sym,
            make_symbol_id(VenueId::Binance, BN_DATED_ORDINAL_BASE + 2)
        );
        // A dated name cannot hide in plain `usdm` — the spot/usdm
        // alphabet rejects the underscore (class disjointness is
        // enforced by construction).
        let misfiled = "[binance]\nusdm=[\"btcusdt_260327\"]\n";
        assert!(parse(misfiled)
            .unwrap_err()
            .msg
            .contains("bad Binance symbol"));
        // Duplicate key law applies to the new key too.
        let dup = "[binance]\nusdm_dated=[\"a_1\"]\nusdm_dated=[\"b_2\"]\n";
        assert!(parse(dup).unwrap_err().msg.contains("duplicate key"));
        // The dated validator wants exactly one interior underscore —
        // a plain perp symbol here is a misfiled `usdm` entry.
        for bad in ["btcusdt", "btc__usdt", "_x", "x_", "BTCUSDT_260327"] {
            let src = format!("[binance]\nusdm_dated=[\"{bad}\"]\n");
            assert!(
                parse(&src).unwrap_err().msg.contains("dated symbol"),
                "`{bad}` must be rejected"
            );
        }
    }

    #[test]
    fn coinm_lists_parse_allocate_own_blocks_and_share_one_namespace() {
        // BX2 (O-BX3): perps from 3072, delivery from 3584, one
        // `binance-coinm:` namespace for both (the class law reads the
        // suffix).
        let src = "[binance]\nspot=[\"btcusdt\"]\nusdm=[\"btcusdt\"]\n\
                   coinm=[\"btcusd_perp\",\"ethusd_perp\"]\ncoinm_dated=[\"btcusd_261225\"]\n";
        let u = parse(src).unwrap();
        assert_eq!(u.binance_coinm, vec!["btcusd_perp", "ethusd_perp"]);
        assert_eq!(u.binance_coinm_dated, vec!["btcusd_261225"]);
        let a = allocate(&u).unwrap();
        assert_eq!(
            a.bn_coinm[0].sym,
            make_symbol_id(VenueId::Binance, BN_COINM_ORDINAL_BASE + 1)
        );
        assert_eq!(
            a.bn_coinm[1].sym,
            make_symbol_id(VenueId::Binance, BN_COINM_ORDINAL_BASE + 2)
        );
        assert_eq!(a.bn_coinm[1].descriptor, "binance-coinm:ethusd_perp");
        assert_eq!(
            a.bn_coinm_dated[0].sym,
            make_symbol_id(VenueId::Binance, BN_COINM_DATED_ORDINAL_BASE + 1)
        );
        assert_eq!(a.bn_coinm_dated[0].descriptor, "binance-coinm:btcusd_261225");
        // The blocks stay disjoint at the list cap: the last dated USDⓈ-M
        // ordinal sits under the first COIN-M one, the last COIN-M perp
        // under the first COIN-M delivery, and that block under 4096.
        let cap = VENUE_LIST_MAX as u32;
        assert!(BN_DATED_ORDINAL_BASE + cap + 1 < BN_COINM_ORDINAL_BASE);
        assert!(BN_COINM_ORDINAL_BASE + cap + 1 < BN_COINM_DATED_ORDINAL_BASE);
        assert!(BN_COINM_DATED_ORDINAL_BASE + cap + 1 < 4096);
        // Duplicate key law, per key.
        for key in ["coinm", "coinm_dated"] {
            let item = if key == "coinm" { "btcusd_perp" } else { "btcusd_261225" };
            let dup = format!("[binance]\n{key}=[\"{item}\"]\n{key}=[\"{item}\"]\n");
            assert!(parse(&dup).unwrap_err().msg.contains("duplicate key"), "{key}");
            let twice = format!("[binance]\n{key}=[\"{item}\",\"{item}\"]\n");
            assert!(parse(&twice).unwrap_err().msg.contains("duplicate"), "{key}");
        }
    }

    #[test]
    fn coinm_symbols_must_match_their_list() {
        // A perp list wants `_perp`; a delivery list wants six digits;
        // both want the `usd` quote and the lowercase alphabet.
        for bad in [
            "btcusd_261225",
            "btcusdt_perp",
            "btcusd",
            "usd_perp",
            "btcusd_perp_x",
            "BTCUSD_PERP",
            "btc-usd_perp",
            "btcusd_",
        ] {
            let src = format!("[binance]\ncoinm=[\"{bad}\"]\n");
            assert!(
                parse(&src).unwrap_err().msg.contains("COIN-M symbol"),
                "coinm `{bad}` must be rejected"
            );
        }
        for bad in [
            "btcusd_perp",
            "btcusdt_261225",
            "btcusd_2612",
            "btcusd_2612251",
            "btcusd_26122a",
            "BTCUSD_261225",
        ] {
            let src = format!("[binance]\ncoinm_dated=[\"{bad}\"]\n");
            assert!(
                parse(&src).unwrap_err().msg.contains("COIN-M symbol"),
                "coinm_dated `{bad}` must be rejected"
            );
        }
        // Digits in the coin are fine (`1000shibusd` is a shape the
        // venue could list).
        parse("[binance]\ncoinm=[\"1000shibusd_perp\"]\n").unwrap();
        // A COIN-M name also fits `usdm_dated`'s wider alphabet: one
        // name in both lists is refused, naming it.
        for list in ["coinm=[\"btcusd_perp\"]", "coinm_dated=[\"btcusd_261225\"]"] {
            let name = if list.starts_with("coinm=") { "btcusd_perp" } else { "btcusd_261225" };
            let src = format!("[binance]\nusdm_dated=[\"{name}\"]\n{list}\n");
            let msg = parse(&src).unwrap_err().msg;
            assert!(msg.contains("both `usdm_dated` and a COIN-M list"), "{msg}");
            assert!(msg.contains(name), "{msg}");
        }
    }

    #[test]
    fn bybit_section_parses_allocates_and_validates() {
        // WS9: the sixth venue's grammar + the venue-byte-6 blocks.
        let src = "[binance]\nspot=[\"btcusdt\"]\n[bybit]\nspot=[\"BTCUSDT\"]\nlinear=[\"BTCUSDT\",\"ETHUSDT\"]\n";
        let u = parse(src).unwrap();
        assert_eq!(u.bybit_spot, vec!["BTCUSDT"]);
        assert_eq!(u.bybit_linear, vec!["BTCUSDT", "ETHUSDT"]);
        let a = allocate(&u).unwrap();
        assert_eq!(a.bybit_spot[0].sym, make_symbol_id(VenueId::Bybit, 1));
        assert_eq!(a.bybit_spot[0].descriptor, "bybit:BTCUSDT");
        assert_eq!(
            a.bybit_linear[0].sym,
            make_symbol_id(VenueId::Bybit, BYBIT_LINEAR_ORDINAL_BASE + 1)
        );
        assert_eq!(a.bybit_linear[1].descriptor, "bybit-linear:ETHUSDT");
        // Same TEXT in spot and linear is legal (different ids/
        // classes) — the collision check passes.
        // Lowercase rejects (the venue takes topics verbatim).
        let bad = "[bybit]\nspot=[\"btcusdt\"]\n";
        assert!(parse(bad).unwrap_err().msg.contains("bad Bybit symbol"));
        // Unknown key law holds for the new section.
        let unk = "[bybit]\nusdm=[\"BTCUSDT\"]\n";
        assert!(parse(unk).unwrap_err().msg.contains("unknown key"));
    }

    #[test]
    fn hyperevm_section_parses_allocates_and_validates() {
        // HYPARB H3b: pools are ordinals of venue byte 8 in file order;
        // the address is the descriptor and the identity.
        const A: &str = "0x6c9a33e3b592c0d65b3ba59355d5be0d38259285";
        const B: &str = "0x3e8b6fcdbc5f23b1b35a8c6b6ab0c5f8f2d1e4a7";
        let src = format!("[hyperevm]\npools=[\"{A}:v3:18:6\",\"{B}:algebra:6:18\"]\n");
        let u = parse(&src).unwrap();
        assert_eq!(u.hyperevm_pools.len(), 2);
        let a = allocate(&u).unwrap();
        assert_eq!(a.hyperevm[0].sym, make_symbol_id(VenueId::HyperEvm, 1));
        assert_eq!(a.hyperevm[0].descriptor, format!("hyperevm:{A}"));
        assert_eq!(a.hyperevm[1].sym, make_symbol_id(VenueId::HyperEvm, 2));
        assert_eq!(a.hyperevm_pools[0].family, HyperEvmFamily::V3);
        assert_eq!(
            (a.hyperevm_pools[0].dec0, a.hyperevm_pools[0].dec1),
            (18, 6)
        );
        assert_eq!(a.hyperevm_pools[1].family, HyperEvmFamily::Algebra);
        assert_eq!(a.hyperevm_pools[0].address[0], 0x6c);
        assert_eq!(a.hyperevm_pools[0].address[19], 0x85);
        // The same pool twice — even with other decimals — is refused.
        let dup = format!("[hyperevm]\npools=[\"{A}:v3:18:6\",\"{A}:v3:6:6\"]\n");
        assert!(parse(&dup)
            .unwrap_err()
            .msg
            .contains("HyperEVM pool address"));
        // One spelling: uppercase hex, a short address, an unknown family,
        // decimals past 36, a missing field — each refused at the grammar.
        for bad in [
            "0x6C9A33E3B592C0D65B3BA59355D5BE0D38259285:v3:18:6",
            "0x6c9a33e3b592c0d65b3ba59355d5be0d3825928:v3:18:6",
            "6c9a33e3b592c0d65b3ba59355d5be0d38259285:v3:18:6",
            "0x6c9a33e3b592c0d65b3ba59355d5be0d38259285:v2:18:6",
            "0x6c9a33e3b592c0d65b3ba59355d5be0d38259285:v3:37:6",
            "0x6c9a33e3b592c0d65b3ba59355d5be0d38259285:v3:18",
            "0x6c9a33e3b592c0d65b3ba59355d5be0d38259285:v3:18:6:1",
        ] {
            let src = format!("[hyperevm]\npools=[\"{bad}\"]\n");
            assert!(
                parse(&src).unwrap_err().msg.contains("bad HyperEVM pool"),
                "{bad}"
            );
        }
        assert!(parse("[hyperevm]\ncoins=[\"x\"]\n")
            .unwrap_err()
            .msg
            .contains("unknown key"));
    }

    #[test]
    fn mexc_section_parses_allocates_and_validates() {
        // MX2/MX5: the seventh venue's grammar + the venue-byte-7
        // blocks. xStocks and TradFi perps are ordinary rows.
        let src = "[binance]\nspot=[\"btcusdt\"]\n[mexc]\nspot=[\"BTCUSDT\",\"AAPLXUSDT\"]\n\
                   perp=[\"BTC_USDT\",\"XAU_USDT\",\"AAPLSTOCK_USDT\"]\n";
        let u = parse(src).unwrap();
        assert_eq!(u.mexc_spot, vec!["BTCUSDT", "AAPLXUSDT"]);
        assert_eq!(u.mexc_perp, vec!["BTC_USDT", "XAU_USDT", "AAPLSTOCK_USDT"]);
        let a = allocate(&u).unwrap();
        assert_eq!(a.mexc_spot[0].sym, make_symbol_id(VenueId::Mexc, 1));
        assert_eq!(a.mexc_spot[0].descriptor, "mexc:BTCUSDT");
        assert_eq!(a.mexc_spot[1].sym, make_symbol_id(VenueId::Mexc, 2));
        assert_eq!(a.mexc_spot[1].descriptor, "mexc:AAPLXUSDT");
        assert_eq!(
            a.mexc_perp[0].sym,
            make_symbol_id(VenueId::Mexc, MEXC_PERP_ORDINAL_BASE + 1)
        );
        assert_eq!(a.mexc_perp[0].descriptor, "mexc-perp:BTC_USDT");
        assert_eq!(a.mexc_perp[2].name, "AAPLSTOCK_USDT");
        assert_eq!(
            a.mexc_perp[2].sym,
            make_symbol_id(VenueId::Mexc, MEXC_PERP_ORDINAL_BASE + 3)
        );
        // Venue namespacing: MEXC `BTCUSDT` never collides with
        // Bybit's or Binance's (plan §6 R9).
        let both = "[bybit]\nspot=[\"BTCUSDT\"]\n[mexc]\nspot=[\"BTCUSDT\"]\n";
        let a2 = allocate(&parse(both).unwrap()).unwrap();
        assert_ne!(a2.bybit_spot[0].sym, a2.mexc_spot[0].sym);
        // Lowercase rejects on both keys (the venue takes the wire form).
        let bad = "[mexc]\nspot=[\"btcusdt\"]\n";
        assert!(parse(bad).unwrap_err().msg.contains("bad MEXC spot symbol"));
        let bad = "[mexc]\nperp=[\"btc_usdt\"]\n";
        assert!(parse(bad).unwrap_err().msg.contains("bad MEXC perp symbol"));
        // Spot rejects the separator; perp REQUIRES one (a misfiled
        // spot row is caught by alphabet, so the lists cannot overlap).
        let bad = "[mexc]\nspot=[\"BTC_USDT\"]\n";
        assert!(parse(bad).unwrap_err().msg.contains("bad MEXC spot symbol"));
        let bad = "[mexc]\nperp=[\"BTCUSDT\"]\n";
        assert!(parse(bad).unwrap_err().msg.contains("bad MEXC perp symbol"));
        // Unknown key law holds for the new section (`linear` is Bybit's).
        let unk = "[mexc]\nlinear=[\"BTC_USDT\"]\n";
        assert!(parse(unk).unwrap_err().msg.contains("unknown key"));
        // Duplicate key is fatal, per key.
        let dup = "[mexc]\nspot=[\"BTCUSDT\"]\nspot=[\"ETHUSDT\"]\n";
        assert!(parse(dup).unwrap_err().msg.contains("duplicate key `spot`"));
        let dup = "[mexc]\nperp=[\"BTC_USDT\"]\nperp=[\"ETH_USDT\"]\n";
        assert!(parse(dup).unwrap_err().msg.contains("duplicate key `perp`"));
        // Duplicate symbol within a list is fatal.
        let dup = "[mexc]\nperp=[\"BTC_USDT\",\"BTC_USDT\"]\n";
        assert!(parse(dup).unwrap_err().msg.contains("duplicate MEXC perp symbol"));
        // An empty section is the pre-MX2 universe, bit for bit.
        let empty = parse("[mexc]\nspot = []\nperp = []\n").unwrap();
        assert_eq!(empty, Universe::default());
        assert_eq!(allocate(&empty).unwrap(), AllocatedUniverse::default());
    }

    #[test]
    fn mexc_lists_cap_at_128_and_blocks_stay_disjoint() {
        let mut spot = String::from("[mexc]\nspot=[");
        let mut perp = String::from("perp=[");
        for i in 0..MEXC_LIST_MAX {
            if i > 0 {
                spot.push(',');
                perp.push(',');
            }
            spot.push_str(&format!("\"S{i}USDT\""));
            perp.push_str(&format!("\"P{i}_USDT\""));
        }
        let at_cap = format!("{spot}]\n{perp}]\n");
        let a = allocate(&parse(&at_cap).expect("at cap parses")).unwrap();
        // The last spot ordinal stays below the perp block's first.
        assert!(a.mexc_spot[MEXC_LIST_MAX - 1].sym < a.mexc_perp[0].sym);
        assert_eq!(
            a.mexc_spot[MEXC_LIST_MAX - 1].sym,
            make_symbol_id(VenueId::Mexc, MEXC_LIST_MAX as u32)
        );
        let over_spot = format!("{spot},\"EXTRAUSDT\"]\n");
        let e = parse(&over_spot).unwrap_err();
        assert!(e.msg.contains("too many MEXC spot symbols"), "{e}");
        let over_perp = format!("[mexc]\n{perp},\"EXTRA_USDT\"]\n");
        let e = parse(&over_perp).unwrap_err();
        assert!(e.msg.contains("too many MEXC perp symbols"), "{e}");
        // The D9 law: any list is ≤ VENUE_LIST_MAX < the perp base.
        const { assert!(VENUE_LIST_MAX < MEXC_PERP_ORDINAL_BASE as usize) };
        const { assert!(MEXC_LIST_MAX <= VENUE_LIST_MAX) };
    }

    #[test]
    fn hypercall_section_parses_allocates_and_validates() {
        // HC4 (O-HC2): all twelve underlyings, E3 × K8 — 576 options,
        // discovered at boot; the file allocates only the indices.
        let src = "[hypercall]\nunderlyings = [\"SP500\", \"SPCX\", \"MU\", \"NVDA\", \"MSFT\", \"META\", \
                   \"AAPL\", \"BABA\", \"SNDK\", \"BOT\", \"BTC\", \"ETH\"]\nexpiries = 3\nstrikes = 8\n\
                   summary_every_s = 600\n";
        let u = parse(src).unwrap();
        assert!(u.hypercall.enabled());
        assert_eq!(u.hypercall.underlyings.len(), 12);
        assert_eq!((u.hypercall.expiries, u.hypercall.strikes), (3, 8));
        assert_eq!(u.hypercall.underlyings.len() as u32 * u.hypercall.per_underlying_cap(), 576);
        assert_eq!(u.hypercall_summary_every_s, 600);
        let a = allocate(&u).unwrap();
        assert_eq!(a.hypercall_idx.len(), 12);
        assert_eq!(a.hypercall_idx[0].sym, make_symbol_id(VenueId::Hypercall, 1));
        assert_eq!(a.hypercall_idx[0].descriptor, "hypercall-idx:SP500");
        assert_eq!(a.hypercall_idx[11].sym, make_symbol_id(VenueId::Hypercall, 12));
        assert_eq!(a.hypercall_idx[11].name, "ETH");
        // The index block stays below the options' ordinal base.
        const { assert!((HC_INSTRUMENTS_MAX as usize) <= 1024 && OPT_UNDERLYINGS_MAX < OPT_ORDINAL_BASE as usize) };
        // Defaults: the shared law's E/K, the poller's period.
        let d = parse("[hypercall]\nunderlyings = [\"BTC\"]\n").unwrap();
        assert_eq!((d.hypercall.expiries, d.hypercall.strikes), (OPT_EXPIRIES_DEFAULT, OPT_STRIKES_DEFAULT));
        assert_eq!(d.hypercall_summary_every_s, HC_SUMMARY_EVERY_S_DEFAULT);
        // Venue namespacing: Hypercall `BTC` never collides with HL's.
        let both = "[hyperliquid]\ncoins = [\"BTC\"]\n[hypercall]\nunderlyings = [\"BTC\"]\n";
        let a2 = allocate(&parse(both).unwrap()).unwrap();
        assert_ne!(a2.hl[0].sym, a2.hypercall_idx[0].sym);
        // Names are the venue's own: UPPERCASE [A-Z0-9], ≤ 12 bytes.
        for bad in ["btc", "SP-500", "ABCDEFGHIJKLM", ""] {
            let e = parse(&format!("[hypercall]\nunderlyings = [\"{bad}\"]\n")).unwrap_err();
            assert!(e.msg.contains("bad Hypercall underlying"), "{bad}: {e}");
        }
        // The shared policy law, under THIS section's key names.
        let e = parse("[hypercall]\nexpiries = 2\n").unwrap_err();
        assert!(e.msg.contains("Hypercall") && e.msg.contains("`underlyings`"), "{e}");
        assert!(!e.msg.contains("options_"), "{e}");
        let e = parse("[hypercall]\nunderlyings = [\"BTC\"]\nstrikes = 7\n").unwrap_err();
        assert!(e.msg.contains("`strikes` 7 must be EVEN"), "{e}");
        let e = parse("[hypercall]\nunderlyings = [\"BTC\"]\nexpiries = 5\n").unwrap_err();
        assert!(e.msg.contains("`expiries` 5 out of range"), "{e}");
        let e = parse("[hypercall]\nunderlyings = [\"BTC\", \"BTC\"]\n").unwrap_err();
        assert!(e.msg.contains("duplicate Hypercall options underlying"), "{e}");
        // The poller cadence: bounded, and meaningless without the lane.
        for (v, ok) in [(59u32, false), (60, true), (3600, true), (3601, false)] {
            let r = parse(&format!("[hypercall]\nunderlyings = [\"BTC\"]\nsummary_every_s = {v}\n"));
            assert_eq!(r.is_ok(), ok, "summary_every_s = {v}: {r:?}");
        }
        let e = parse("[hypercall]\nsummary_every_s = 300\n").unwrap_err();
        assert!(e.msg.contains("`summary_every_s` set but `underlyings` is empty"), "{e}");
        // The one-frame subscribe cap: 16 × 4 × 8 × 2 = 1024 fits, one
        // more strike pair does not.
        let mut sixteen = String::from("[hypercall]\nunderlyings = [");
        for i in 0..16 {
            if i > 0 {
                sixteen.push(',');
            }
            sixteen.push_str(&format!("\"U{i}\""));
        }
        sixteen.push_str("]\nexpiries = 4\n");
        assert!(parse(&format!("{sixteen}strikes = 8\n")).is_ok());
        let e = parse(&format!("{sixteen}strikes = 10\n")).unwrap_err();
        assert!(e.msg.contains("exceeds the one-frame subscribe cap 1024"), "{e}");
        // Other sections' key names are unknown here.
        let e = parse("[hypercall]\noptions_underlyings = [\"BTC\"]\n").unwrap_err();
        assert!(e.msg.contains("unknown key"), "{e}");
        let e = parse("[hypercall]\nunderlyings = [\"BTC\"]\nunderlyings = [\"ETH\"]\n").unwrap_err();
        assert!(e.msg.contains("duplicate key `underlyings`"), "{e}");
        // An empty section is the pre-HC4 universe, bit for bit.
        let empty = parse("[hypercall]\nunderlyings = []\n").unwrap();
        assert_eq!(empty, Universe::default());
        assert_eq!(allocate(&empty).unwrap(), AllocatedUniverse::default());
    }

    #[test]
    fn empty_source_parses_empty_and_refuses_boot() {
        let u = parse("").expect("empty parses");
        assert_eq!(u, Universe::default());
        let a = allocate(&u).expect("empty allocates");
        assert!(a.pairs.is_empty());
        let e = assert_bootable(&a).unwrap_err();
        assert!(e.msg.contains("venue-blind"), "{e}");
    }

    #[test]
    fn custom_anchors_flow_through() {
        let src = format!("[polymarket]\nmarkets=[\"{T1}\"]\n[binance]\nspot=[\"btcusdt\"]\n");
        let u = parse(&src).unwrap();
        let a = allocate_with_anchors(&u, 99, 1234).unwrap();
        assert_eq!(a.pm_tokens[0].sym, 99);
        assert_eq!(a.bn_spot[0].sym, 1234);
        assert_eq!(a.pairs, vec![(99, 1234)]);
    }

    #[test]
    fn default_pair_injected_when_map_absent() {
        let src = format!("[polymarket]\nmarkets=[\"{T1}\"]\n[binance]\nspot=[\"btcusdt\"]\n");
        let a = allocate(&parse(&src).unwrap()).unwrap();
        assert_eq!(a.pairs, vec![(42, 7)]);
    }

    #[test]
    fn hash_inside_string_is_not_a_comment() {
        let src = "[hyperliquid]\ncoins = [\"#330\"] # trailing comment\n";
        let u = parse(src).unwrap();
        assert_eq!(u.hl_coins, vec!["#330"]);
    }

    #[test]
    fn multiline_array_with_trailing_comma_and_comments() {
        let src = "[binance]\nspot = [\n  \"btcusdt\",  # main\n\n  \"ethusdt\",\n]\n";
        let u = parse(src).unwrap();
        assert_eq!(u.binance_spot, vec!["btcusdt", "ethusdt"]);
    }

    /// BIN15 O2: the `rolling` key's grammar. Absent is the pre-BIN15
    /// boot; only the two pairings the venue actually deploys are
    /// accepted; duplicates and over-capacity refuse.
    #[test]
    fn rolling_families_parse_and_refuse_every_other_shape() {
        let u = parse("[hyperliquid]\ncoins = [\"BTC\"]\n").unwrap();
        assert!(u.hl_rolling.is_empty(), "absent = empty = bit-identical");
        let a = allocate(&u).unwrap();
        assert_eq!(a.hl.len(), 1, "no rolling rows without the key");

        let u = parse(
            "[hyperliquid]\nrolling = [\"out:BTC:15m\", \"native:HYPE:1d\"]\n",
        )
        .unwrap();
        assert_eq!(u.hl_rolling, vec!["out:BTC:15m", "native:HYPE:1d"]);
        // Families alone (no coins) still allocate their slots.
        let a = allocate(&u).unwrap();
        assert_eq!(a.hl.len(), 4);
        assert_eq!(
            a.hl[0].sym,
            make_symbol_id(VenueId::Hyperliquid, HL_ROLLING_ORDINAL_BASE)
        );

        for bad in [
            "rolling = [\"out:BTC:1d\"]",
            "rolling = [\"native:BTC:15m\"]",
            "rolling = [\"out:BTC\"]",
            "rolling = [\"out:BTC:15m:x\"]",
            "rolling = [\"out::15m\"]",
            "rolling = [\"out:btc:15m\"]",
            "rolling = [\"out:BTC:1h\"]",
            "rolling = [\"someone:BTC:15m\"]",
            "rolling = [\"out:SIXTEENCHARCOINX:15m\"]",
        ] {
            let src = format!("[hyperliquid]\n{bad}\n");
            assert!(parse(&src).is_err(), "{bad}");
        }
        assert!(parse(
            "[hyperliquid]\nrolling = [\"out:BTC:15m\", \"out:BTC:15m\"]\n"
        )
        .is_err());
        let mut many = String::from("[hyperliquid]\nrolling = [");
        for i in 0..=HL_ROLLING_MAX {
            many.push_str(&format!("\"out:C{i}:15m\","));
        }
        many.push_str("]\n");
        assert!(parse(&many).is_err(), "over HL_ROLLING_MAX");
        assert!(parse(
            "[hyperliquid]\nrolling = [\"out:BTC:15m\"]\nrolling = [\"native:ETH:1d\"]\n"
        )
        .is_err());
    }

    /// PM15: the `[polymarket] rolling` key. Absent is the pre-PM15 boot;
    /// each family allocates five slots from the `core_types::pm_roll`
    /// pool, clear of the static tokens and the legacy anchors.
    #[test]
    fn pm_rolling_families_parse_allocate_and_refuse_every_other_shape() {
        let u = parse(&format!("[polymarket]\nmarkets = [\"{T1}\"]\n")).unwrap();
        assert!(u.pm_rolling.is_empty(), "absent = empty = bit-identical");
        let a = allocate(&u).unwrap();
        assert!(a.pm_rolling.is_empty(), "no rolling rows without the key");

        let u = parse(&format!(
            "[polymarket]\nmarkets = [\"{T1}\", \"{T2}:{T3}\"]\nrolling = [\"updown:btc:15m\", \"updown:eth:15m\"]\n"
        ))
        .unwrap();
        assert_eq!(u.pm_rolling, vec!["updown:btc:15m", "updown:eth:15m"]);
        assert_eq!(pm_rolling_asset(&u.pm_rolling[1]), Some("eth"));
        assert_eq!(pm_rolling_asset("updown:btc:5m"), None);
        assert_eq!(pm_rolling_asset("updown::15m"), None);
        let a = allocate(&u).unwrap();
        assert_eq!(a.pm_rolling.len(), 10, "five slots per family");
        let mut k = 0usize;
        for (f, key) in ["updown:btc:15m", "updown:eth:15m"].iter().enumerate() {
            for (off, tag) in ["up0", "down0", "up1", "down1", "mark"].iter().enumerate() {
                let row = &a.pm_rolling[k];
                assert_eq!(row.descriptor, format!("polymarket-rolling:{key}[{tag}]"));
                assert_eq!(row.sym, pm_slot_sym(f, off as u32));
                assert_eq!(
                    core_types::pm_roll::pm_rolling_of(row.sym),
                    Some((f, off as u32))
                );
                k += 1;
            }
        }
        // The static tokens keep their ids: the anchor and flat + 1.
        assert_eq!(a.pm_tokens[0].sym, LEGACY_PM_ANCHOR_SYM);
        assert_eq!(a.pm_tokens[1].sym, make_symbol_id(VenueId::Polymarket, 2));

        for bad in [
            "rolling = [\"updown:BTC:15m\"]",
            "rolling = [\"updown:btc:1h\"]",
            "rolling = [\"updown:btc:5M\"]",
            "rolling = [\"updown:btc\"]",
            "rolling = [\"updown:btc:15m:x\"]",
            "rolling = [\"updown::15m\"]",
            "rolling = [\"up-or-down:btc:15m\"]",
            "rolling = [\"updown:sixteencharsassetx:15m\"]",
            "rolling = [\"updown:b-c:15m\"]",
        ] {
            let src = format!("[polymarket]\n{bad}\n");
            assert!(parse(&src).is_err(), "{bad}");
        }
        assert!(
            parse("[polymarket]\nrolling = [\"updown:btc:15m\", \"updown:btc:15m\"]\n").is_err()
        );
        let mut many = String::from("[polymarket]\nrolling = [");
        for i in 0..=PM_ROLLING_MAX {
            many.push_str(&format!("\"updown:a{i}:15m\","));
        }
        many.push_str("]\n");
        assert!(parse(&many).is_err(), "over PM_ROLLING_MAX");
        // Eight 15 m families and eight 5 m ones are each at their cap.
        let mut both = String::from("[polymarket]\nrolling = [");
        for i in 0..PM_ROLLING_MAX {
            both.push_str(&format!("\"updown:a{i}:15m\",\"updown:a{i}:5m\","));
        }
        both.push_str("]\n");
        assert!(parse(&both).is_ok(), "each period has its own cap");
        let mut many5 = String::from("[polymarket]\nrolling = [");
        for i in 0..=PM5_ROLLING_MAX {
            many5.push_str(&format!("\"updown:a{i}:5m\","));
        }
        many5.push_str("]\n");
        assert!(parse(&many5).is_err(), "over PM5_ROLLING_MAX");
        assert!(parse(
            "[polymarket]\nrolling = [\"updown:btc:15m\"]\nrolling = [\"updown:eth:15m\"]\n"
        )
        .is_err());
    }

    /// PMJ (R-PMJ-S15): the rolling depth capture's policy — absent is on at
    /// one record per leg per second; `rolling_depth = false` turns it off;
    /// `rolling_depth_ms = 0` keeps every change; the bounds refuse.
    #[test]
    fn the_rolling_depth_policy_defaults_to_one_record_per_leg_per_second() {
        let base = format!("[polymarket]\nmarkets = [\"{T1}\"]\nrolling = [\"updown:btc:5m\"]\n");
        let d = parse(&base).unwrap();
        assert_eq!(d.pm_rolling_depth, RollingDepth { on: true, min_ms: 1_000 });
        assert_eq!(Universe::default().pm_rolling_depth, d.pm_rolling_depth, "Default is the parse default");
        let off = parse(&format!("{base}rolling_depth = false\n")).unwrap();
        assert!(!off.pm_rolling_depth.on);
        let every = parse(&format!("{base}rolling_depth_ms = 0\n")).unwrap();
        assert_eq!(every.pm_rolling_depth, RollingDepth { on: true, min_ms: 0 });
        let slow = parse(&format!("{base}rolling_depth = true\nrolling_depth_ms = 60000\n")).unwrap();
        assert_eq!(slow.pm_rolling_depth.min_ms, ROLLING_DEPTH_MS_MAX);
        for bad in [
            "rolling_depth_ms = 60001\n",
            "rolling_depth_ms = -1\n",
            "rolling_depth = maybe\n",
            "rolling_depth = false\nrolling_depth = true\n",
            "rolling_depth_ms = 5\nrolling_depth_ms = 6\n",
        ] {
            assert!(parse(&format!("{base}{bad}")).is_err(), "{bad}");
        }
        // The keys live in [polymarket] only.
        assert!(parse(&format!("{base}[okx]\nrolling_depth = false\n")).is_err());
    }

    /// PMJ J7 (R-PMJ-S17..S19): the market sockets per rolling pipeline —
    /// absent is one per family (the family cap); `1` is one socket per
    /// period; the bounds refuse.
    #[test]
    fn the_rolling_market_sockets_default_to_one_per_family() {
        let base = format!("[polymarket]\nmarkets = [\"{T1}\"]\nrolling = [\"updown:btc:5m\"]\n");
        let d = parse(&base).unwrap();
        assert_eq!(d.pm_rolling_market_sockets, RollingMarketSockets { n: PM_ROLLING_MAX as u32 });
        assert_eq!(
            Universe::default().pm_rolling_market_sockets,
            d.pm_rolling_market_sockets,
            "Default is the parse default"
        );
        let one = parse(&format!("{base}rolling_market_sockets = 1\n")).unwrap();
        assert_eq!(one.pm_rolling_market_sockets.n, 1);
        let seven = parse(&format!("{base}rolling_market_sockets = 7\n")).unwrap();
        assert_eq!(seven.pm_rolling_market_sockets.n, 7);
        for bad in [
            "rolling_market_sockets = 0\n",
            "rolling_market_sockets = 9\n",
            "rolling_market_sockets = -1\n",
            "rolling_market_sockets = two\n",
            "rolling_market_sockets = 2\nrolling_market_sockets = 3\n",
        ] {
            assert!(parse(&format!("{base}{bad}")).is_err(), "{bad}");
        }
        assert!(parse(&format!("{base}[okx]\nrolling_market_sockets = 2\n")).is_err());
    }

    /// PMJ J1b: 5-minute families. Each period numbers its own families,
    /// so a 5 m key anywhere in the list leaves every 15 m family's index,
    /// syms and manifest rows as they were (R-PMJ-S1).
    #[test]
    fn pm_rolling_5m_families_allocate_their_own_pool_and_move_no_15m_family() {
        let only15 = parse(&format!(
            "[polymarket]\nmarkets = [\"{T1}\"]\nrolling = [\"updown:btc:15m\", \"updown:eth:15m\"]\n"
        ))
        .unwrap();
        let mixed = parse(&format!(
            "[polymarket]\nmarkets = [\"{T1}\"]\nrolling = [\"updown:btc:5m\", \"updown:btc:15m\", \"updown:eth:5m\", \"updown:eth:15m\"]\n"
        ))
        .unwrap();
        assert_eq!(pm5_rolling_asset("updown:btc:5m"), Some("btc"));
        assert_eq!(pm5_rolling_asset("updown:btc:15m"), None);
        assert_eq!(pm_rolling_asset("updown:btc:5m"), None);
        assert_eq!(pm_rolling_15m(&mixed.pm_rolling), only15.pm_rolling);
        assert_eq!(
            pm_rolling_5m(&mixed.pm_rolling),
            vec!["updown:btc:5m".to_string(), "updown:eth:5m".to_string()]
        );
        assert!(pm_rolling_5m(&only15.pm_rolling).is_empty());

        let a15 = allocate(&only15).unwrap();
        let am = allocate(&mixed).unwrap();
        assert_eq!(am.pm_rolling.len(), 2 * 5 + 2 * 7, "five rows per 15 m, seven per 5 m");
        // Every 15 m row of the mixed universe is the 15 m-only row, sym
        // and descriptor alike.
        let fifteen: Vec<&Instrument> = am
            .pm_rolling
            .iter()
            .filter(|r| core_types::pm_roll::pm_rolling_of(r.sym).is_some())
            .collect();
        assert_eq!(fifteen.len(), a15.pm_rolling.len());
        for (m, o) in fifteen.iter().zip(a15.pm_rolling.iter()) {
            assert_eq!(m.sym, o.sym);
            assert_eq!(m.descriptor, o.descriptor);
            assert_eq!(m.name, o.name);
        }
        // The 5 m rows: their own pool, in their own order.
        let mut k = 0usize;
        for (g, key) in ["updown:btc:5m", "updown:eth:5m"].iter().enumerate() {
            for (off, tag) in PM5_SLOT_TAGS.iter().enumerate() {
                let row = am
                    .pm_rolling
                    .iter()
                    .find(|r| r.descriptor == format!("polymarket-rolling:{key}[{tag}]"))
                    .expect("the row exists");
                assert_eq!(row.sym, pm5_slot_sym(g, off as u32));
                assert_eq!(
                    core_types::pm_roll::pm5_rolling_of(row.sym),
                    Some((g, off as u32))
                );
                k += 1;
            }
        }
        assert_eq!(k, 14);
        // At both caps — eight 15 m and eight 5 m families — every slot of
        // both pools is allocated and the universe-wide duplicate-id check
        // passes: the pools never meet each other or a static token.
        let mut full = format!("[polymarket]\nmarkets = [\"{T1}\"]\nrolling = [");
        for i in 0..PM_ROLLING_MAX.max(PM5_ROLLING_MAX) {
            if i < PM_ROLLING_MAX {
                full.push_str(&format!("\"updown:a{i}:15m\","));
            }
            if i < PM5_ROLLING_MAX {
                full.push_str(&format!("\"updown:a{i}:5m\","));
            }
        }
        full.push_str("]\n");
        let af = allocate(&parse(&full).unwrap()).expect("both pools at their caps");
        assert_eq!(
            af.pm_rolling.len(),
            PM_ROLLING_MAX * PM_ROLLING_STRIDE as usize + PM5_ROLLING_MAX * PM5_ROLLING_STRIDE as usize
        );
        let mut syms: Vec<u32> = af.pm_rolling.iter().map(|r| r.sym).collect();
        syms.extend(af.pm_tokens.iter().map(|t| t.sym));
        let n = syms.len();
        syms.sort_unstable();
        syms.dedup();
        assert_eq!(syms.len(), n, "a rolling sym collides");
        // One asset in both periods is two families, not a duplicate.
        assert!(parse("[polymarket]\nrolling = [\"updown:btc:15m\", \"updown:btc:5m\"]\n").is_ok());
        assert!(parse("[polymarket]\nrolling = [\"updown:btc:5m\", \"updown:btc:5m\"]\n").is_err());
    }

    #[test]
    fn unknown_section_is_fatal() {
        let e = parse("[binanse]\n").unwrap_err();
        assert_eq!(e.line, 1);
        assert!(e.msg.contains("unknown section"), "{e}");
    }

    #[test]
    fn unknown_key_is_fatal() {
        let e = parse("[binance]\nspots = [\"btcusdt\"]\n").unwrap_err();
        assert_eq!(e.line, 2);
        assert!(e.msg.contains("unknown key"), "{e}");
    }

    #[test]
    fn key_outside_section_is_fatal() {
        let e = parse("spot = [\"btcusdt\"]\n").unwrap_err();
        assert!(e.msg.contains("before any [section]"), "{e}");
    }

    #[test]
    fn duplicate_key_is_fatal() {
        let e = parse("[binance]\nspot=[\"a1\"]\nspot=[\"b2\"]\n").unwrap_err();
        assert_eq!(e.line, 3);
        assert!(e.msg.contains("duplicate key"), "{e}");
    }

    #[test]
    fn bad_bool_is_fatal() {
        let e = parse("[okx]\ndepth = yes\n").unwrap_err();
        assert!(e.msg.contains("expects `true` or `false`"), "{e}");
    }

    #[test]
    fn missing_equals_is_fatal() {
        let e = parse("[okx]\ndepth true\n").unwrap_err();
        assert!(e.msg.contains("expected `key = value`"), "{e}");
    }

    #[test]
    fn unterminated_string_is_fatal() {
        let e = parse("[binance]\nspot = [\"btcusdt\n").unwrap_err();
        assert!(e.msg.contains("unterminated string"), "{e}");
    }

    #[test]
    fn escape_in_string_is_fatal() {
        let e = parse("[binance]\nspot = [\"btc\\usdt\"]\n").unwrap_err();
        assert!(e.msg.contains("escape sequences"), "{e}");
    }

    #[test]
    fn unclosed_array_is_fatal_at_open_line() {
        let e = parse("[binance]\nspot = [\n  \"btcusdt\",\n").unwrap_err();
        assert_eq!(e.line, 2);
        assert!(e.msg.contains("never closed"), "{e}");
    }

    #[test]
    fn content_after_close_bracket_is_fatal() {
        let e = parse("[binance]\nspot = [\"a1\"] junk\n").unwrap_err();
        assert!(e.msg.contains("after `]`"), "{e}");
    }

    #[test]
    fn missing_comma_between_elements_is_fatal() {
        let e = parse("[binance]\nspot = [\"a1\" \"b2\"]\n").unwrap_err();
        assert!(e.msg.contains("missing `,`"), "{e}");
    }

    #[test]
    fn double_comma_is_fatal() {
        let e = parse("[binance]\nspot = [\"a1\",, \"b2\"]\n").unwrap_err();
        assert!(e.msg.contains("unexpected `,`"), "{e}");
    }

    #[test]
    fn uppercase_bn_symbol_rejected() {
        let e = parse("[binance]\nspot = [\"BTCUSDT\"]\n").unwrap_err();
        assert!(e.msg.contains("bad Binance symbol"), "{e}");
    }

    #[test]
    fn pm_entry_shapes_rejected() {
        let cases: Vec<String> = vec![
            "123".into(),              // too short
            "a2345678901".into(),      // non-digit
            "1:2".into(),              // pair sides too short
            format!("{T1}:{T1}"),      // identical sides
            format!("{T1}:{T2}:{T3}"), // two colons
        ];
        for bad in &cases {
            let src = format!("[polymarket]\nmarkets=[\"{bad}\"]\n");
            let e = parse(&src).unwrap_err();
            assert!(
                e.msg.contains("PM"),
                "entry `{bad}` should be rejected with a PM message, got: {e}"
            );
        }
    }

    #[test]
    fn duplicate_pm_token_across_entries_rejected() {
        let src = format!("[polymarket]\nmarkets=[\"{T1}\", \"{T1}:{T2}\"]\n");
        let e = parse(&src).unwrap_err();
        assert!(e.msg.contains("duplicate PM token"), "{e}");
    }

    #[test]
    fn pair_out_of_range_rejected() {
        let src = format!(
            "[polymarket]\nmarkets=[\"{T1}\"]\n[binance]\nspot=[\"btcusdt\"]\n[pairs]\nmap=[\"1:0\"]\n"
        );
        let e = parse(&src).unwrap_err();
        assert!(e.msg.contains("references PM market 1"), "{e}");
    }

    #[test]
    fn duplicate_pair_rejected() {
        let src = format!(
            "[polymarket]\nmarkets=[\"{T1}\"]\n[binance]\nspot=[\"btcusdt\"]\n[pairs]\nmap=[\"0:0\",\"0:0\"]\n"
        );
        let e = parse(&src).unwrap_err();
        assert!(e.msg.contains("duplicate pair"), "{e}");
    }

    #[test]
    fn pm_markets_cap_enforced() {
        let mut src = String::from("[polymarket]\nmarkets=[\n");
        for i in 0..(PM_MARKETS_MAX + 1) {
            src.push_str(&format!("\"{i:010}1234567890\",\n"));
        }
        src.push_str("]\n");
        let e = parse(&src).unwrap_err();
        assert!(e.msg.contains("too many PM markets"), "{e}");
    }

    #[test]
    fn anchor_collision_caught_by_dup_check() {
        // 42 PM tokens: token[41] would take namespaced ordinal 42 =
        // flat 42 (venue byte 0) — colliding with the anchor.
        let mut src = String::from("[polymarket]\nmarkets=[\n");
        for i in 0..42 {
            src.push_str(&format!("\"{i:010}9876543210\",\n"));
        }
        src.push_str("]\n");
        let u = parse(&src).expect("parses (under the entries cap)");
        let e = allocate(&u).unwrap_err();
        assert!(e.msg.contains("SymbolId collision"), "{e}");
        assert!(e.msg.contains("42"), "{e}");
    }

    #[test]
    fn load_missing_file_is_line0_error() {
        let e = load(Path::new("/nonexistent/universe-m1-test.toml")).unwrap_err();
        assert_eq!(e.line, 0);
        assert!(e.msg.contains("cannot read"), "{e}");
    }

    #[test]
    fn error_display_includes_line() {
        let e = err(3, "boom");
        assert_eq!(e.to_string(), "universe config line 3: boom");
        let e0 = err(0, "boom");
        assert_eq!(e0.to_string(), "universe config: boom");
    }

    // -----------------------------------------------------------
    // M2.1 options-policy keys (integer grammar + validation)
    // -----------------------------------------------------------

    #[test]
    fn opt_defaults_apply_when_int_keys_absent() {
        let u = parse("[deribit]\noptions_underlyings = [\"BTC\"]\n").expect("parses");
        assert_eq!(u.deribit_options.underlyings, vec!["BTC"]);
        assert_eq!(u.deribit_options.expiries, OPT_EXPIRIES_DEFAULT);
        assert_eq!(u.deribit_options.strikes, OPT_STRIKES_DEFAULT);
        assert!(u.deribit_options.enabled());
        assert_eq!(u.deribit_options.per_underlying_cap(), 32);
    }

    #[test]
    fn opt_lane_off_when_keys_absent() {
        let u = parse("[deribit]\ninstruments = [\"BTC-PERPETUAL\"]\n").expect("parses");
        assert!(!u.deribit_options.enabled());
        assert_eq!(u.deribit_options, OptionsPolicy::default());
    }

    #[test]
    fn opt_int_keys_without_underlyings_fatal() {
        for src in [
            "[deribit]\noptions_expiries = 2\n",
            "[deribit]\noptions_strikes = 8\n",
            "[deribit]\noptions_underlyings = []\noptions_expiries = 2\n",
        ] {
            let e = parse(src).unwrap_err();
            assert!(e.msg.contains("options_underlyings"), "{src} → {e}");
        }
    }

    #[test]
    fn opt_expiries_range_enforced() {
        for bad in ["0", "5", "4000000"] {
            let src =
                format!("[deribit]\noptions_underlyings = [\"BTC\"]\noptions_expiries = {bad}\n");
            let e = parse(&src).unwrap_err();
            assert!(e.msg.contains("options_expiries"), "{bad} → {e}");
        }
        let src = "[deribit]\noptions_underlyings = [\"BTC\"]\noptions_expiries = 4\n";
        assert_eq!(
            parse(src).expect("max is valid").deribit_options.expiries,
            4
        );
    }

    #[test]
    fn opt_strikes_even_and_range_enforced() {
        for bad in ["0", "1", "7", "33", "34"] {
            let src =
                format!("[deribit]\noptions_underlyings = [\"BTC\"]\noptions_strikes = {bad}\n");
            let e = parse(&src).unwrap_err();
            assert!(e.msg.contains("options_strikes"), "{bad} → {e}");
        }
        let src = "[deribit]\noptions_underlyings = [\"BTC\"]\noptions_strikes = 32\n";
        assert_eq!(
            parse(src)
                .expect("max even is valid")
                .deribit_options
                .strikes,
            32
        );
    }

    #[test]
    fn opt_bad_int_literals_rejected() {
        for bad in [
            "2.5", "-1", "+2", "007", "2_000", "abc", "12345678", "\"2\"", "true",
        ] {
            let src =
                format!("[deribit]\noptions_underlyings = [\"BTC\"]\noptions_expiries = {bad}\n");
            let e = parse(&src).unwrap_err();
            assert!(
                e.msg.contains("bare decimal integer"),
                "literal `{bad}` must be rejected as a bad integer, got: {e}"
            );
        }
    }

    #[test]
    fn opt_int_with_trailing_comment_parses() {
        let src = "[deribit]\noptions_underlyings = [\"BTC\"]\noptions_expiries = 3 # E\n";
        assert_eq!(
            parse(src)
                .expect("comment after int")
                .deribit_options
                .expiries,
            3
        );
    }

    #[test]
    fn opt_duplicate_keys_rejected() {
        let e = parse(
            "[deribit]\noptions_underlyings = [\"BTC\"]\noptions_expiries = 2\noptions_expiries = 3\n",
        )
        .unwrap_err();
        assert!(e.msg.contains("duplicate key `options_expiries`"), "{e}");
        let e =
            parse("[deribit]\noptions_underlyings = [\"BTC\"]\noptions_underlyings = [\"ETH\"]\n")
                .unwrap_err();
        assert!(e.msg.contains("duplicate key `options_underlyings`"), "{e}");
    }

    #[test]
    fn opt_underlyings_dup_and_cap_enforced() {
        let e = parse("[deribit]\noptions_underlyings = [\"BTC\", \"BTC\"]\n").unwrap_err();
        assert!(
            e.msg.contains("duplicate Deribit options underlying"),
            "{e}"
        );
        let mut src = String::from("[deribit]\noptions_underlyings = [\n");
        for i in 0..(OPT_UNDERLYINGS_MAX + 1) {
            src.push_str(&format!("\"U{i}\",\n"));
        }
        src.push_str("]\n");
        let e = parse(&src).unwrap_err();
        assert!(
            e.msg.contains("too many Deribit options underlyings"),
            "{e}"
        );
    }

    #[test]
    fn opt_keys_scope_options_venues_only() {
        // The M2 scope pin, final form: options keys exist under
        // [deribit] (M2.1), [okx] (M2.2) and [binance] (M2.4);
        // non-options venues always reject (options-plan §1: HL/PM
        // have no options instrument class).
        for src in [
            "[polymarket]\noptions_strikes = 8\n",
            "[hyperliquid]\noptions_underlyings = [\"BTC\"]\n",
        ] {
            let e = parse(src).unwrap_err();
            assert!(e.msg.contains("unknown key"), "{src} → {e}");
        }
        let u = parse("[okx]\noptions_underlyings = [\"BTC-USD\"]\n").expect("okx accepts");
        assert!(u.okx_options.enabled());
        assert_eq!(u.okx_options.expiries, OPT_EXPIRIES_DEFAULT);
        assert_eq!(u.okx_options.strikes, OPT_STRIKES_DEFAULT);
        assert!(!u.deribit_options.enabled());
        assert!(!u.bn_options.enabled());
    }

    #[test]
    fn bn_options_policy_same_law() {
        let u = parse(
            "[binance]\nspot = [\"btcusdt\"]\noptions_underlyings = [\"BTCUSDT\", \"ETHUSDT\"]\n\
             options_expiries = 1\noptions_strikes = 4\n",
        )
        .expect("parses");
        assert!(u.bn_options.enabled());
        assert_eq!(u.bn_options.underlyings, vec!["BTCUSDT", "ETHUSDT"]);
        assert_eq!(u.bn_options.expiries, 1);
        assert_eq!(u.bn_options.strikes, 4);
        // Venue-labeled errors from the shared law.
        let e = parse("[binance]\noptions_expiries = 2\n").unwrap_err();
        assert!(
            e.msg.contains("Binance") && e.msg.contains("options_underlyings"),
            "{e}"
        );
        let e = parse("[binance]\noptions_underlyings = [\"BTCUSDT\"]\noptions_strikes = 5\n")
            .unwrap_err();
        assert!(
            e.msg.contains("Binance") && e.msg.contains("options_strikes"),
            "{e}"
        );
    }

    #[test]
    fn okx_options_policy_same_law_as_deribit() {
        // The shared finalize_options_policy law, venue-labeled.
        let e = parse("[okx]\noptions_expiries = 2\n").unwrap_err();
        assert!(
            e.msg.contains("OKX") && e.msg.contains("options_underlyings"),
            "{e}"
        );
        let e =
            parse("[okx]\noptions_underlyings = [\"BTC-USD\"]\noptions_strikes = 7\n").unwrap_err();
        assert!(
            e.msg.contains("OKX") && e.msg.contains("options_strikes"),
            "{e}"
        );
        let e = parse("[okx]\noptions_underlyings = [\"BTC-USD\"]\noptions_expiries = 5\n")
            .unwrap_err();
        assert!(
            e.msg.contains("OKX") && e.msg.contains("options_expiries"),
            "{e}"
        );
        let e = parse("[okx]\noptions_underlyings = [\"BTC-USD\", \"BTC-USD\"]\n").unwrap_err();
        assert!(e.msg.contains("duplicate OKX options underlying"), "{e}");
        // Both venues' policies coexist independently.
        let u = parse(
            "[okx]\noptions_underlyings = [\"BTC-USD\"]\noptions_expiries = 1\n\
             [deribit]\noptions_underlyings = [\"ETH\"]\noptions_strikes = 4\n",
        )
        .expect("both parse");
        assert_eq!(u.okx_options.expiries, 1);
        assert_eq!(u.okx_options.strikes, OPT_STRIKES_DEFAULT);
        assert_eq!(u.deribit_options.strikes, 4);
        assert_eq!(u.deribit_options.expiries, OPT_EXPIRIES_DEFAULT);
    }

    #[test]
    fn opt_type_mismatches_rejected() {
        // Integer on an array key.
        let e = parse("[deribit]\ninstruments = 2\n").unwrap_err();
        assert!(e.msg.contains("string array"), "{e}");
        // Array on an integer key.
        let e = parse("[deribit]\noptions_underlyings = [\"BTC\"]\noptions_expiries = [\"2\"]\n")
            .unwrap_err();
        assert!(e.msg.contains("bare decimal integer"), "{e}");
        // Bad underlying element (embedded space).
        let e = parse("[deribit]\noptions_underlyings = [\"B TC\"]\n").unwrap_err();
        assert!(e.msg.contains("bad options underlying"), "{e}");
    }

    #[test]
    fn opt_policy_does_not_touch_allocation() {
        // Options are boot-discovered and cli-allocated (base 512) —
        // file allocation must be byte-identical with the policy set.
        let a = allocate(&parse(&full_src()).unwrap()).expect("allocates");
        assert_eq!(a.deribit.len(), 1);
        assert_eq!(a.deribit[0].sym, make_symbol_id(VenueId::Deribit, 1));
        let mut no_opt = parse(&full_src()).unwrap();
        no_opt.deribit_options = OptionsPolicy::default();
        assert_eq!(allocate(&no_opt).expect("allocates"), a);
    }

    // -----------------------------------------------------------
    // Property tests (house rule §21.3: every parser gets one)
    // -----------------------------------------------------------

    mod props {
        use super::*;
        use proptest::prelude::*;

        fn dedup(v: Vec<String>) -> Vec<String> {
            let mut out: Vec<String> = Vec::new();
            for s in v {
                if !out.contains(&s) {
                    out.push(s);
                }
            }
            out
        }

        proptest! {
            /// Generated well-formed configs parse back to exactly the
            /// generated lists, and allocation yields unique ids.
            #[test]
            fn generated_configs_round_trip(
                pm in proptest::collection::vec("[0-9]{12,40}", 0..6),
                spot in proptest::collection::vec("[a-z0-9]{3,12}", 0..6),
                usdm in proptest::collection::vec("[a-z0-9]{3,12}", 0..6),
                okx in proptest::collection::vec("[A-Z0-9-]{3,20}", 0..6),
                depth in proptest::bool::ANY,
                ulys in proptest::collection::vec("[A-Z]{2,6}", 0..3),
                e in 1..=4u32,
                k_half in 1..=16u32,
            ) {
                let pm = dedup(pm);
                let spot = dedup(spot);
                let usdm = dedup(usdm);
                let okx = dedup(okx);
                let ulys = dedup(ulys);
                let mut src = String::new();
                src.push_str("[polymarket]\nmarkets = [\n");
                for t in &pm { src.push_str(&format!("  \"{t}\", # id\n")); }
                src.push_str("]\n[binance]\n");
                src.push_str(&format!("spot = [{}]\n",
                    spot.iter().map(|s| format!("\"{s}\"")).collect::<Vec<_>>().join(", ")));
                src.push_str(&format!("usdm = [{}]\n",
                    usdm.iter().map(|s| format!("\"{s}\"")).collect::<Vec<_>>().join(", ")));
                src.push_str(&format!("[okx]\ninstruments = [{}]\ndepth = {depth}\n",
                    okx.iter().map(|s| format!("\"{s}\"")).collect::<Vec<_>>().join(", ")));
                if !ulys.is_empty() {
                    src.push_str(&format!("[deribit]\noptions_underlyings = [{}]\n",
                        ulys.iter().map(|s| format!("\"{s}\"")).collect::<Vec<_>>().join(", ")));
                    src.push_str(&format!(
                        "options_expiries = {e}\noptions_strikes = {}\n", k_half * 2));
                }
                let u = parse(&src).expect("generated config must parse");
                if ulys.is_empty() {
                    prop_assert!(!u.deribit_options.enabled());
                } else {
                    prop_assert_eq!(u.deribit_options.underlyings.clone(), ulys);
                    prop_assert_eq!(u.deribit_options.expiries, e);
                    prop_assert_eq!(u.deribit_options.strikes, k_half * 2);
                }
                prop_assert_eq!(u.binance_spot.clone(), spot);
                prop_assert_eq!(u.binance_usdm.clone(), usdm);
                prop_assert_eq!(u.okx_instruments.clone(), okx);
                prop_assert_eq!(u.okx_depth, depth);
                prop_assert_eq!(u.pm_markets.len(), pm.len());
                let a = allocate(&u).expect("generated config must allocate");
                let mut ids: Vec<SymbolId> = Vec::new();
                for t in &a.pm_tokens { ids.push(t.sym); }
                for g in [&a.bn_spot, &a.bn_usdm, &a.okx] {
                    for i in g { ids.push(i.sym); }
                }
                let n = ids.len();
                ids.sort_unstable();
                ids.dedup();
                prop_assert_eq!(ids.len(), n, "allocation must be duplicate-free");
            }

            /// The parser never panics on printable-ASCII noise — every
            /// outcome is Ok or a structured UniverseError.
            #[test]
            fn parse_never_panics_on_noise(s in "[ -~\\n\\t]{0,512}") {
                let _ = parse(&s);
            }
        }
    }
}

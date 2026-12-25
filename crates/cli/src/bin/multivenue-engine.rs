// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Anton (darkcite)

//! # multivenue-engine — main entrypoint
//!
//! Thin dispatch shim. All orchestration logic lives in the `cli`
//! library so that it can be unit-tested without spawning a real
//! binary.
//!
//! Subcommands:
//! * `run --paper` — spawn the ingress threads (Polymarket, Binance,
//!   OKX when `--okx-symbols` is set, Deribit when
//!   `--deribit-symbols` is set, Hyperliquid when `--hl-coins` is
//!   set, Polygon RPC), boot the
//!   real `Engine` with the composed strategy set + paper dispatcher,
//!   drain consumers on the main thread until SIGINT.
//! * `print-config` — load `.env` + env and print the resolved
//!   (non-secret) config.
//! * `strategy-mask <STRATEGY>` — S16-1c: resolve a `--strategy` value
//!   as `run` does and print `<mask>\t<members>`; the launchd wrapper's
//!   check. No `.env`, no tracing.
//! * `exec-smoke` — the E3 TESTNET-ONLY signature gate. Proves this
//!   binary can produce a signature the venue verifies AND that the
//!   venue rejects a corrupted one. It cannot reach mainnet: it reads
//!   its own `HYPERLIQUID_TESTNET_*` variables and refuses any
//!   configuration that is not the testnet host + testnet source.

// The recorder build drops the live-order branch and the signing verbs at
// their call sites; what only they reach is dead there, by design.
#![cfg_attr(
    feature = "profile-recorder",
    allow(dead_code, unused_imports, unused_variables, unused_mut, unused_macros, unused_assignments)
)]

use std::path::PathBuf;
use std::process::ExitCode;

use std::sync::atomic::AtomicBool;

use clap::Parser;
use cli::{
    boot_info, engine_loop_ev_full, engine_loop_rule_tree_full, engine_loop_set_full,
    install_sigint_handler, join_reverse, spawn_binance, spawn_deribit, spawn_hyperliquid,
    spawn_okx, spawn_polymarket, spawn_rpc, state_writer, Consumers, EngineConfig,
    EngineLoopResult, LatencyDump, Observability, Rings, StrategyPair, WssEndpoint,
    SHUTDOWN,
};
use core_config::Config;
use core_net::TlsTransport;
#[cfg(feature = "arm-polymarket")]
use cli::LiveDispatcher;
#[cfg(not(feature = "profile-recorder"))]
use core_config::Secrets;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

/// BX11 (the parser review's P-2): every `exec-smoke` flag that is not the
/// account tools' own. clap waives a `requires` whose target conflicts with
/// an argument present — every battery flag `requires = "binance"`, and the
/// tools conflict with `--binance` — so a battery flag beside a tool parsed
/// and was ignored (`--bn-um-symbol ETHUSDT` beside a flatten closed every
/// position). Each tool names all of these as conflicts instead; a test
/// keeps the list whole for the flags to come.
const BN_TOOL_CONFLICTS: [&str; 61] = [
    "asset",
    "offline",
    "lifecycle",
    "px",
    "px2",
    "sz",
    "sell",
    "hl_perp",
    "coins",
    "cycles",
    "fill_pairs",
    "usd",
    "rest_bps",
    "cross_bps",
    "ttl_ms",
    "sweep_every",
    "stall",
    "sweep_first",
    "hl_outcome",
    "outcome",
    "outcome_usd",
    "dry_run",
    "fill",
    "fill_px",
    "fill_sz",
    "fill_slot",
    "fill_cloid",
    "fill_repeat",
    "sweep",
    "requote",
    "recon",
    "recon_secs",
    "watch",
    "binance_probe",
    "binance",
    "bn_rest",
    "bn_hmac",
    "bn_um_symbol",
    "bn_cm_symbol",
    "bn_cycles",
    "bn_fill_pairs",
    "bn_usd",
    "bn_rest_bps",
    "bn_cross_bps",
    "bn_ttl_ms",
    "bn_rotate_s",
    "bn_drill",
    "bn_spot_symbol",
    "bn_adopt_usd",
    "bn_stream_confirm",
    "bn_eq_symbol",
    "bn_eq_session",
    "bn_eq_tokenize",
    "bn_eq_quote",
    "bn_eq_ttl_ms",
    "bn_confirm_mainnet",
    "bn_mainnet",
    "perp_probe",
    "perp_coins",
    "perp_leverage",
    "perp_out",
];

/// Top-level CLI.
#[derive(Debug, Parser)]
#[command(name = "multivenue-engine", version)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Debug, Parser)]
// The CLI dispatch enum is parsed once at boot. The size delta
// between `Run` and `PrintConfig` is irrelevant — the value lives
// on the stack of `main` for the whole process. Boxing would
// fight clap's Parser derive for no runtime benefit.
#[allow(clippy::large_enum_variant)]
enum Cmd {
    /// Launch the engine.
    Run(RunArgs),
    /// Print resolved configuration and exit — smoke-tests the `.env` loader.
    PrintConfig(ConfigArgs),
    /// Offline §6.5 capture audit: per-symbol rates, cadence-band
    /// checks, integrity re-derivations and the venue×channel coverage
    /// matrix over one capture run directory.
    AuditReplay(AuditReplayArgs),
    /// Offline (TREND): run the slot-10 member over a file of daily bars, one
    /// restart a day, and print its fills and daily equity (`cli::trend_replay`
    /// describes both formats).
    TrendReplay(TrendReplayArgs),
    /// Offline 8h backtest harness (docs/phase-8h-design.md §3–§5):
    /// deterministic replay of PMLR capture through the real
    /// strategy-vm against a candidate ruleset. schema-1 JSON on
    /// stdout (the frozen claude-worker contract), human summary on
    /// stderr; exit 0 only when a trustworthy report was printed.
    /// H1 slice: hold-model accounting — the §4 fill model lands in H2.
    Backtest(BacktestArgs),
    /// impl-07: the tier-1 Pine Script screener's operator verbs (`pine prepare` …) — offline,
    /// over bar files; exit codes per impl-07 §3.11.
    Pine(cli::pine::PineArgs),
    /// PVM impl-08 T21 (§4.9.6): the 8g determinism gate over slot 8's `--pine-tape` windows,
    /// or `--check <manifest>` (8a offline). Exit 0 green, 1 a difference, 2 unusable.
    PineVerify(cli::pine_verify::PineVerifyArgs),
    /// XMM XH2 parity gate (plan §7.3): replay ONE window of one capture
    /// run through the xmm member on the queue law, on the XMM
    /// simulator's venue clock and S1 latencies, and write one TSV row
    /// per (perp, side) beside the simulator's for the comparison.
    /// Research only; the frozen `backtest` argv is untouched.
    XmmParity(XmmParityArgs),
    /// Offline M3 capture catalog (mvp-plan §4-M3): walks a replay
    /// root (or one `run-<epoch_ns>` dir) and reports per-run wall
    /// spans, per-venue tick coverage, UTC-day continuity (gap map,
    /// gap-free-day streaks), run-dir sizes, the backtest view
    /// (harness §3.1 acceptance + §4.5 day arithmetic) and the
    /// monitor view (§8.3 trailing-window coverage). JSON on stdout,
    /// human summary on stderr; an EMPTY root is a valid zero-run
    /// report (init-if-empty visibility).
    CaptureCatalog(CaptureCatalogArgs),
    /// M4.2 shadow-P&L: replay LOGGED order intents
    /// (engine-orders.pmlr) through the §4 strict-cross fill model —
    /// per-strategy / per-ruleset-hash modeled P&L beside the paper
    /// view. JSON on stdout, human summary on stderr.
    AuditPnl(AuditPnlArgs),
    /// BX11 (BX-14): the Binance commission measured from the arm's
    /// journals (`binance-exec.pmlr` in each run directory, or in every
    /// `run-*` under a root) — per class (product × perpetual/dated/TradFi ×
    /// maker/taker) the trades, the rate, whether it reached N; the
    /// `fees.toml` rows it supports, rounded up. Read-only: it never writes
    /// `fees.toml`. JSON lines on stdout.
    BnFees(BnFeesArgs),
    /// E3 execution gate: sign a probe action against Hyperliquid
    /// TESTNET and assert the venue verifies it — then assert it
    /// REJECTS a deliberately corrupted one.
    ///
    /// Costs nothing and needs no balance, because the probe is a
    /// CANCEL, and a cancel can only ever reduce exposure — never
    /// open a position. What is under test is the signature, not the
    /// order.
    ///
    /// TESTNET ONLY, by construction. There is no flag that points
    /// this at production.
    ExecSmoke(ExecSmokeArgs),
    /// HYPARB H8: the HyperEVM write path's operator verbs, TESTNET
    /// (chain 998) ONLY by construction — `status`, `fund` (derived
    /// wallets from wallet 0), `deploy` (the O-H18 executor), `mint` (a
    /// testnet token's public faucet, to the executor), `battery`
    /// (DONE(H8): a swap lands and reconciles; three wallets without a
    /// nonce collision; an underbid observed losing). Reads the wallet
    /// key from the environment and never opens `.env` —
    /// `scripts/evm-testnet.sh` sources it. Report on stdout.
    EvmTestnet(EvmTestnetArgs),
    /// HYPARB L1 (ruling O-HL1): the HyperEVM MAINNET operator verbs —
    /// `status` (read-only), `deploy` (the H9d executor, bytes checked
    /// on chain), `wrap` (HYPE → WHYPE → the executor), `swap` (one
    /// executor swap on an artifact pool), `sweep` (executor → the
    /// wallet). Every mainnet WRITE needs `--confirm`; `--network
    /// testnet` runs the same verb on chain 998 against `[testnet]`.
    /// Reads keys from the environment and never opens `.env` —
    /// `scripts/evm-live.sh` sources it. Report on stdout.
    EvmLive(EvmLiveArgs),
    /// HC9 (ruling O-HC19): the Hypercall order arm's MAINNET operator
    /// verbs — `status`, `simulate` (`POST /risk/simulate/orders`, never
    /// mutates), `recon` (read-only), `dust` (one `book_only` bid of
    /// `--size` at `--price` on `--symbol`, its cancel by client id and
    /// a reconcile) and `cancel-all` (every order of ours the venue
    /// lists). There is no testnet: the two writes need `--confirm`.
    /// Reads `HYPERCALL_WALLET` / `HYPERCALL_AGENT_KEY` from the
    /// environment and never opens `.env` — `scripts/hypercall-live.sh`
    /// sources it. Report on stdout.
    HypercallLive(HypercallLiveArgs),
    /// XMM XH5e: slot 6's PREFLIGHT — its boot's checks on the exact
    /// `exec.toml`, `--arm-live` and `xmm.toml` a flip installs, up to the
    /// boot's first network read: it opens no socket and sends nothing.
    /// Loads `.env` as `run` does; run it in the wrapper's environment (from
    /// the repo, with the wrapper's exports — `scripts/xmm-flip.sh` does):
    /// the identities it checks are those its environment states. Exit 0
    /// PASS (the report on stdout), 1 refused (the reason on stderr).
    XmmPreflight(XmmPreflightArgs),
    /// BIN15 H90 L4 (ruling O-H90-3): the late window's LIVE dust test on
    /// the `out:BTC:15m` instance — at each `--offsets` second before its
    /// expiry, buy the favourite leg at its ask, ⌈$1 / ask⌉ whole contracts,
    /// IoC (`expiresAfter` 2 s); then the account's fills and the
    /// settlement read back. $10 total per invocation (a constant). Mainnet
    /// sends need `--confirm`; `--dry-run` signs nothing; `--network
    /// testnet` rehearses on the smoke's account. Reads keys from the
    /// environment and never opens `.env` — `scripts/bin15-late-dust.sh`
    /// sources it. JSON lines on stdout.
    HlOutcomeProbe(HlOutcomeProbeArgs),
    /// S16-1c (ruling S16-R3): resolve a `--strategy` value exactly as
    /// `run` does (`strategy_set::parse_strategy`) and print
    /// `<mask>\t<members>`, the members `+`-joined in slot order. The
    /// launchd wrapper's check: it reads no `.env`, starts no tracing and
    /// touches nothing but stdout and stderr. Exit 0, or 78 (EX_CONFIG,
    /// the wrapper's refusal code) with the refusal and the valid names
    /// on stderr.
    StrategyMask(StrategyMaskArgs),
    /// PM15: run the rolling 15-minute ingress (Gamma discovery, the
    /// market and RTDS sockets) on its own for `--seconds`, draining its
    /// lane here and printing a JSON line every 10 s and a final one. No
    /// account, no order, no capture: safe beside the live engine.
    Pm15Probe(Pm15ProbeArgs),
    /// PM15-8: the deploy's dry check — parse the universe file and
    /// `pm15.toml` and resolve slot 9's families and nowcast venues
    /// exactly as `run` would, then print the boot tell. No socket, no
    /// thread, no `.env`: exit 0, or 78 with the refusal on stderr.
    Pm15Check(Pm15CheckArgs),
    /// PMJ J4: the deploy's dry check for slot 11 — parse the universe file
    /// and `pmj.toml` and resolve slot 11's 5-minute families and nowcast
    /// venues exactly as `run` would, then print the boot tell. No socket,
    /// no thread, no `.env`: exit 0, or 78 with the refusal on stderr.
    PmjCheck(PmjCheckArgs),
    /// PM15-6c: slot 9's arm, checked. `--self-test` (offline) runs every
    /// pinned signing vector; `--key-check` (online, read-only; the
    /// wrapper sources slot 9's account) adds CLOB V2, the account open,
    /// the pUSD balance, the exchange's allowance and the relayer key;
    /// `--miss-probe` (PM15-6e, ONE order) sends a $1 FAK priced to miss.
    /// Exit 0, or 78 with the refusal on stderr. Never prints a secret.
    PmExec(PmExecArgs),
    /// PMJ J16: slot 11's arm, checked. `--self-test` (offline) runs RFC
    /// 8032, the guard's known answers on the public Jupiter Predict
    /// fixtures and the keypair parser's vector; `--key-check` (online,
    /// READ-ONLY; the wrapper sources slot 11's wallet) adds `pmj.toml`'s
    /// guard keys, the 0600 keypair file, the wallet's balances (amounts
    /// only), one authenticated read (the API key, the region) and, from
    /// public Solana RPC, the Predict program's deploy slot, the vault's
    /// lookup-table entry and the deposit mint's decimals against their
    /// pins; and (PMJ J17) the wallet's positions against the legs
    /// `pmj-held.state` holds — any other refuses. `--dust-probe`
    /// (offline, PMJ J17) refuses while a dust battery's `pmj-dust.HALT`
    /// stands or its `pmj-dust.lock` is held. No order, no transaction.
    /// Exit 0; 77 a REVIEW TRIGGER (the deploy, the vault entry or the mint
    /// is not what was reviewed — `daily-restart.sh` halts a running slot
    /// 11 on it); 78 any other refusal. The refusal on stderr; never
    /// prints a secret.
    PmjExec(PmjExecArgs),
    /// PMJ J17: the dust battery (plan-J5) — small real $5 Limit BUYs on
    /// Jupiter Predict from slot 11's own wallet (the wrapper sources it),
    /// BTC 5-minute only, each recorded in full under
    /// ~/multivenue/research/pmj/dust/<battery>.jsonl. Refused unless this
    /// binary was built with the `PMJ-DUST-GATE` line, slot 11 is live
    /// nowhere on the host, no `exec.HALT` names 11 and no
    /// `pmj-dust.HALT` stands. Its own interlock: $5 an order, $50 of
    /// deposits a UTC day (the ledger beside exec.toml, reserved before
    /// each signature), 40 orders a battery, 2 h a run. `--dry-run`
    /// builds, guards and records, never signs or lands. Claims are never
    /// sent. Exit 0; 75 stopped; 77 a sticky stop (`pmj-dust.HALT`
    /// written); 78 refused. Never prints a secret.
    PmjDust(PmjDustArgs),
    /// PM15-7: PolyBolt's `price.crypto` and `price.crypto.twap` for the
    /// assets, on the account's CLOB API credentials (the wrapper sources
    /// them; never printed), for `--seconds`: the first frames raw, a JSON
    /// line every 10 s and a final one. No order, no engine.
    Pm15PolyboltProbe(Pm15ProbeArgs),
}

#[derive(Debug, Parser)]
#[command(group(
    clap::ArgGroup::new("check")
        .required(true)
        .args(["self_test", "key_check", "miss_probe"])
))]
struct PmExecArgs {
    /// Offline: the boot self-test's vectors.
    #[arg(long)]
    self_test: bool,
    /// Online, read-only: the self-test, then the venue gate.
    #[arg(long)]
    key_check: bool,
    /// Online, ONE order: a $1 FAK BUY priced at the tick, which cannot
    /// fill — the venue's "no match" proves the order path.
    #[arg(long)]
    miss_probe: bool,
}

#[derive(Debug, Parser)]
#[command(group(
    clap::ArgGroup::new("check")
        .required(true)
        .args(["self_test", "key_check", "dust_probe"])
))]
struct PmjExecArgs {
    /// Offline: the self-test's vectors.
    #[arg(long)]
    self_test: bool,
    /// Online, read-only: the self-test, the wallet, the reads.
    #[arg(long)]
    key_check: bool,
    /// Offline (PMJ J17): refuse while a dust battery's pmj-dust.HALT
    /// stands or its pmj-dust.lock is held beside the exec artifact or in
    /// ~/multivenue (the flip runs it first).
    #[arg(long)]
    dust_probe: bool,
    /// The exec artifact the next boot reads (default: strategy.conf's
    /// EXEC_TOML, else ~/multivenue/exec.toml): pmj-held.state beside it
    /// for --key-check, the dust traces beside it for --dust-probe.
    #[arg(long)]
    exec: Option<PathBuf>,
    /// slot 11's artifact (default ~/multivenue/pmj.toml).
    #[arg(long)]
    pmj: Option<PathBuf>,
    /// Refuse when the wallet's deposit balance is over this day cap,
    /// ×1e6 USD (the flip passes the dust frame's).
    #[arg(long)]
    cap_day_usd_1e6: Option<i64>,
}

#[derive(Debug, Parser)]
struct PmjDustArgs {
    /// The battery id, [A-Za-z0-9][A-Za-z0-9_.-]{0,63}: its record is
    /// ~/multivenue/research/pmj/dust/<battery>.jsonl.
    #[arg(long)]
    battery: String,
    /// Orders this run, 1 ..= 40 (with the battery's earlier ones, at most 40).
    #[arg(long)]
    orders: u32,
    /// The landing path: `execute` (POST /execute); `rpc` refuses (R-PMJ-S79).
    #[arg(long)]
    path: String,
    /// Build, guard and record only: never sign, never land (still
    /// networked: run it from an allowed region).
    #[arg(long)]
    dry_run: bool,
    /// The τ jitter's seed (default: from the clock); recorded.
    #[arg(long)]
    seed: Option<u64>,
    /// slot 11's artifact (default ~/multivenue/pmj.toml).
    #[arg(long)]
    pmj: Option<PathBuf>,
}

#[derive(Debug, Parser)]
struct Pm15CheckArgs {
    /// The universe file (default: the boot's own, ~/multivenue/universe.toml).
    #[arg(long)]
    universe: Option<PathBuf>,
    /// slot 9's artifact (default ~/multivenue/pm15.toml).
    #[arg(long)]
    pm15: Option<PathBuf>,
}

#[derive(Debug, Parser)]
struct PmjCheckArgs {
    /// The universe file (default: the boot's own, ~/multivenue/universe.toml).
    #[arg(long)]
    universe: Option<PathBuf>,
    /// slot 11's artifact (default ~/multivenue/pmj.toml).
    #[arg(long)]
    pmj: Option<PathBuf>,
}

#[derive(Debug, Parser)]
struct Pm15ProbeArgs {
    /// The families' assets, comma-separated (the slug's spelling).
    #[arg(long, default_value = "btc,eth")]
    assets: String,
    /// How long to run, 1 ..= 3600 s.
    #[arg(long, default_value_t = 120)]
    seconds: u64,
}

/// `hl-outcome-probe --network`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum ProbeNet {
    /// Slot 3's account (`HYPERLIQUID_*`, `Scope::Live`).
    Mainnet,
    /// The smoke's account (`HYPERLIQUID_TESTNET_*`, `Scope::Testnet`).
    Testnet,
}

#[derive(Debug, Parser)]
struct HlOutcomeProbeArgs {
    /// Which account and venue.
    #[arg(long, value_enum, default_value = "mainnet")]
    network: ProbeNet,
    /// Seconds before expiry, a comma list, each 1 ..= 60.
    #[arg(long, default_value = "25,15,8,3")]
    offsets: String,
    /// At most this many orders (1 ..= 8); the $10 total cap binds as well.
    #[arg(long, default_value_t = 4)]
    max_orders: u32,
    /// Consecutive instances to probe (1 ..= 3).
    #[arg(long, default_value_t = 1)]
    instances: u32,
    /// Read the account, the instance and the books; sign and send nothing.
    #[arg(long)]
    dry_run: bool,
    /// Required for a MAINNET run that sends.
    #[arg(long)]
    confirm: bool,
}

/// `hypercall-live` verbs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum HcVerb {
    /// Who signs for which wallet; the private socket; balance, orders.
    Status,
    /// The venue's margin check of the dust leg (never mutates).
    Simulate,
    /// One reconciliation.
    Recon,
    /// The mainnet dust smoke (a WRITE: `--confirm`).
    Dust,
    /// Cancel every order of ours (a WRITE: `--confirm`).
    CancelAll,
}

#[derive(Debug, Parser)]
struct XmmPreflightArgs {
    /// Path to a .env file; defaults to `./.env` via dotenvy (as `run`).
    #[arg(long)]
    env_file: Option<PathBuf>,
    /// The `exec.toml` the boot will read.
    #[arg(long)]
    exec: PathBuf,
    /// The slots the boot will arm (`--arm-live`); they must arm slot 6.
    #[arg(long)]
    arm_live: String,
    /// The member's artifact (`--xmm`); `~/multivenue/xmm.toml` if absent.
    #[arg(long)]
    xmm: Option<PathBuf>,
    /// The `--strategy` the boot will run: a bootable set holding xmm.
    #[arg(long)]
    strategy: String,
}

#[derive(Debug, Parser)]
struct HypercallLiveArgs {
    /// The verb.
    #[arg(value_enum)]
    verb: HcVerb,
    /// The instrument, the venue's own spelling
    /// (`<UND>-<YYYYMMDD>-<STRIKE>-<C|P>`); `simulate` and `dust` need it.
    #[arg(long)]
    symbol: Option<String>,
    /// `dust` / `simulate`: the bid, USD per contract.
    #[arg(long, default_value = "0.0005")]
    price: String,
    /// `dust` / `simulate`: contracts.
    #[arg(long, default_value = "0.000001")]
    size: String,
    /// Required by every write: this is mainnet.
    #[arg(long, default_value_t = false)]
    confirm: bool,
}

/// `evm-live` verbs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum LiveVerb {
    /// Chain, wallet X, and the executor's code, owner and balances.
    Status,
    /// Deploy the H9d executor from X.
    Deploy,
    /// Wrap `--amount-wei` HYPE into WHYPE and hand it to the executor.
    Wrap,
    /// One executor swap: `--pool`, `--zero-for-one`, `--amount-raw`,
    /// `--min-out-raw`.
    Swap,
    /// The executor returns `--amount-raw` of `--token` to X.
    Sweep,
    /// HYPARB L5: slot 0's live arm end to end — boot, reconcile, a
    /// refused unfundable swap, one AMM swap, one `--coin` hedge round
    /// trip, retirements, the settled equity. `--network testnet` is
    /// the rehearsal; mainnet trades a few dollars and needs `--confirm`.
    ArmSmoke,
}

/// `evm-live --network`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum LiveNetArg {
    /// Chain 999 — real money.
    Mainnet,
    /// Chain 998 — the dry run.
    Testnet,
}

#[derive(Debug, Parser)]
struct EvmLiveArgs {
    /// The verb.
    #[arg(value_enum)]
    verb: LiveVerb,
    /// The chain. MAINNET unless stated.
    #[arg(long, value_enum, default_value = "mainnet")]
    network: LiveNetArg,
    /// The artifact whose `[mainnet]` / `[testnet]` block to use
    /// (default `~/multivenue/hyparb.toml`).
    #[arg(long)]
    hyparb: Option<PathBuf>,
    /// Required by every mainnet write: this send spends real money.
    #[arg(long, default_value_t = false)]
    confirm: bool,
    /// `wrap`: HYPE to wrap and hand to the executor, wei.
    #[arg(long)]
    amount_wei: Option<u128>,
    /// `swap`: exact input; `sweep`: the amount returned. Raw units.
    #[arg(long)]
    amount_raw: Option<u128>,
    /// `swap`: the least output accepted, raw units (> 0).
    #[arg(long)]
    min_out_raw: Option<u128>,
    /// `swap`: the pool (one of the artifact's `[[pool]]`s).
    #[arg(long)]
    pool: Option<String>,
    /// `swap`: token0 in (true) or token1 in (false).
    #[arg(long)]
    zero_for_one: Option<bool>,
    /// `sweep`: the token; `status`: extra executor balances (repeatable).
    #[arg(long)]
    token: Vec<String>,
    /// `arm-smoke`: the hedge coin (one of the artifact's `[[coin]]`s).
    #[arg(long, default_value = "HYPE")]
    coin: String,
    /// `arm-smoke`: the PREFLIGHT — boot, reconcile and the refused
    /// unfundable swap only; nothing is sent to either venue.
    #[arg(long, default_value_t = false)]
    no_trade: bool,
    /// `arm-smoke` (XMM XH4h-3): X's hedges through the Hyperliquid
    /// WebSocket gateway instead of the blocking arm — TESTNET only.
    #[arg(long, default_value_t = false)]
    gateway: bool,
    /// `arm-smoke`: also check this exec.toml arms slot 0 with
    /// `--arm-live` (the engine's own interlock, run without the engine).
    #[arg(long)]
    exec: Option<PathBuf>,
    /// `arm-smoke --exec`: the slots the engine would be armed with.
    #[arg(long)]
    arm_live: Option<String>,
}

/// `evm-testnet` verbs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum EvmVerb {
    /// Chain check; every wallet's address, nonces and balance.
    Status,
    /// Top every derived wallet up to `--amount-wei` from wallet 0.
    Fund,
    /// Deploy the executor from wallet 0 (its owner).
    Deploy,
    /// `--token`'s public `mint(executor, --amount-raw)`.
    Mint,
    /// The DONE(H8) battery.
    Battery,
    /// The engine's shadow (boot, hybrid chain checks, ring, thread) end
    /// to end on synthetic decisions — without stopping the live engine.
    ShadowSmoke,
}

#[derive(Debug, Parser)]
struct EvmTestnetArgs {
    /// The verb.
    #[arg(value_enum)]
    verb: EvmVerb,
    /// The artifact whose `[testnet]` block to use (default
    /// `~/multivenue/hyparb.toml`).
    #[arg(long)]
    hyparb: Option<PathBuf>,
    /// `fund`: each derived wallet's target balance, wei.
    #[arg(long)]
    amount_wei: Option<u128>,
    /// `mint`: the testnet token (0x + 40 hex).
    #[arg(long)]
    token: Option<String>,
    /// `mint`: raw units to mint to the executor.
    #[arg(long)]
    amount_raw: Option<u128>,
    /// `shadow-smoke`: synthetic decisions to shadow.
    #[arg(long, default_value_t = 3)]
    decisions: u64,
    /// `shadow-smoke`: the READ endpoint (the pool ingress's) — default
    /// `https://$HYPEREVM_WS_HOST/`, else the O-H15 archive endpoint.
    #[arg(long)]
    read_url: Option<String>,
}

#[derive(Debug, Parser)]
struct ExecSmokeArgs {
    /// Venue asset id. For the signature probe the cancel is expected
    /// to fail on the ORDER rather than the signature, so the default
    /// is fine; for `--lifecycle` this is the market the order is
    /// placed in and you must state it (LAW E-4: an asset id is bound,
    /// never derived).
    #[arg(long, default_value_t = 0u32)]
    asset: u32,
    /// Run ONLY the offline self-test: reproduce the 25 SDK
    /// known-answer vectors and rebuild one action per type from
    /// inputs, asserting the venue's exact msgpack.
    ///
    /// No network, no credentials, no venue. This is the form CI runs
    /// on every commit touching `exec-hyperliquid` / `signer-eip712`,
    /// because CI has no testnet key and should not have one — and it
    /// is the half that catches LAW E-3 across ALL action types, which
    /// the network probe structurally cannot (it sends one action).
    #[arg(long, default_value_t = false)]
    offline: bool,

    /// Also run PHASE C: place -> modify -> cancel-by-cloid -> verify
    /// the order is really gone (plan §5.1).
    ///
    /// Opt-in and run by a person, never by the restart gate: it costs
    /// balance and creates state on the account. Needs a FUNDED
    /// testnet account with a registered agent wallet.
    ///
    /// The order is post-only, so a price that would cross is REFUSED
    /// by the venue rather than filled. Nothing is derived: you state
    /// the market and both prices, because LAW E-4 forbids deriving an
    /// asset id and a price this code guessed would be the one number
    /// able to turn a test into a trade.
    #[arg(long, default_value_t = false, conflicts_with = "offline")]
    lifecycle: bool,

    /// Phase C resting price, 1e8-scaled (5000000 = 0.05). Put it far
    /// enough from the book that a post-only order rests.
    #[arg(long, requires = "lifecycle")]
    px: Option<i64>,

    /// Phase C price to modify to, 1e8-scaled.
    #[arg(long, requires = "lifecycle")]
    px2: Option<i64>,

    /// Phase C size, 1e8-scaled (1000000000 = 10).
    #[arg(long, requires = "lifecycle")]
    sz: Option<i64>,

    /// Sell instead of buy. For `--lifecycle` this rests on the ask
    /// rather than the bid (the default BID is the side that rests
    /// safely BELOW the market); for `--fill` it crosses the bid.
    #[arg(long, default_value_t = false)]
    sell: bool,

    /// **XMM XH4g — the testnet battery.** With `--lifecycle`: slot 6's
    /// Hyperliquid gateway arm and its gateway, composed in-process as the
    /// engine composes them, driven through ALO places, modifies (a price,
    /// a size, a crossing one), cancels, `BadAloPx`, gateway TTLs, sweeps,
    /// IoC round trips and reconciliations on the PERPS of `--coins` —
    /// after phases A and B, on the testnet host only. Prices come from
    /// the venue's mids at `--rest-bps` / `--cross-bps`; each order's
    /// notional is `--usd` (≤ $80). Exit codes 30–39 (`xmm_battery`).
    #[arg(
        long,
        default_value_t = false,
        requires = "lifecycle",
        conflicts_with_all = ["dry_run", "offline", "watch", "recon", "fill", "requote", "sweep"]
    )]
    hl_perp: bool,

    /// XH4g: the perps (comma-separated venue names).
    #[arg(long, default_value = "BTC,ETH,SOL,XRP", requires = "hl_perp")]
    coins: String,

    /// XH4g: lifecycle cycles (the bar: 20).
    #[arg(long, default_value_t = 20, requires = "hl_perp")]
    cycles: u32,

    /// XH4g: IoC round trips (an open and its reduce-only close).
    #[arg(long, default_value_t = 3, requires = "hl_perp")]
    fill_pairs: u32,

    /// XH4g: each order's notional, USD (12 ..= 80).
    #[arg(long, default_value_t = 15, requires = "hl_perp")]
    usd: i64,

    /// XH4g: a resting quote's distance behind the mid, bps.
    #[arg(long, default_value_t = 500, requires = "hl_perp")]
    rest_bps: i64,

    /// XH4g: a crossing order's distance through the mid, bps.
    #[arg(long, default_value_t = 300, requires = "hl_perp")]
    cross_bps: i64,

    /// XH4g: the TTL phase's lifetime, ms.
    #[arg(long, default_value_t = 2_000, requires = "hl_perp")]
    ttl_ms: u64,

    /// XH4g: a sweep every this many cycles.
    #[arg(long, default_value_t = 5, requires = "hl_perp")]
    sweep_every: u32,

    /// XH4g: stall past the dead man's deadline once (spends one of the
    /// venue's ten daily `scheduleCancel` triggers).
    #[arg(long, default_value_t = false, requires = "hl_perp")]
    stall: bool,

    /// XH4g: slot-6 orders resting at the start are a run that did not
    /// end — let the arm's boot cancel them, on the run's perps only (one on
    /// another coin holds the boot, and the flat read then finds it: exit
    /// 38). Without this they refuse the run: they could be another slot-6
    /// signer's.
    #[arg(long, default_value_t = false, requires = "hl_perp")]
    sweep_first: bool,

    /// **XMM XH4i-8 — the outcome battery.** With `--lifecycle`: slot 3's
    /// Hyperliquid gateway arm in its outcome mode and its gateway, composed
    /// in-process as the engine composes them, rolled onto `--outcome` and
    /// driven through an ALO place, a reprice, `BadAloPx` refusals, a quote
    /// on the NO leg, IoCs (a miss, a take and its sale), reconciliations of
    /// the legs and the cancel-all word on its HIP-4 legs — after phases A
    /// and B, on the testnet host only. Prices come from the outcome's book;
    /// each order's notional is `--outcome-usd` (≤ $25). Exit codes 40–48
    /// (`outcome_battery`).
    #[arg(
        long,
        default_value_t = false,
        requires_all = ["lifecycle", "outcome"],
        conflicts_with_all = [
            "dry_run", "hl_perp", "binance", "offline", "watch", "recon", "fill", "requote",
            "sweep"
        ]
    )]
    hl_outcome: bool,

    /// XH4i-8: the outcome the battery rolls onto — its id, NOT `enc` (the
    /// YES leg is `#<id × 10>`). The operator states it (LAW E-4).
    #[arg(long, requires = "hl_outcome")]
    outcome: Option<u32>,

    /// XH4i-8: each order's notional, USD (2 ..= 25).
    #[arg(long, default_value_t = 5, requires = "hl_outcome")]
    outcome_usd: i64,

    /// **B'4 T27 — the perp limits probe** (`cli::hl_perp_probe`, impl-Bp
    /// §4.13): after phases A and B, on the TESTNET host only, per coin of
    /// `--perp-coins`: a post-only BUY just under $10 (refused), one at the
    /// minimum (rests, then cancelled by cloid), a six-figure price and a
    /// `szDecimals + 1` size (both refused), `updateLeverage` isolated at
    /// `--perp-leverage`; writes `--perp-out`, the file the perp boot
    /// requires (a coin absent from it cannot arm). With `--offline`: the
    /// probe's offline self-test (a scripted venue; nothing sent, nothing
    /// written). Exit 67: a coin's answers did not match (left out of the
    /// file); 68: something may be LEFT ON THE ACCOUNT.
    #[arg(
        long,
        default_value_t = false,
        conflicts_with_all = [
            "lifecycle", "dry_run", "fill", "sweep", "requote", "recon", "watch",
            "binance", "binance_probe"
        ]
    )]
    perp_probe: bool,

    /// T27: the perps to probe (comma-separated venue names, ≤ 8).
    #[arg(long, default_value = "BTC,ETH", requires = "perp_probe")]
    perp_coins: String,

    /// T27: the isolated leverage the probe sets (exec.toml's
    /// `[exec.hl_perp] leverage`).
    #[arg(long, default_value_t = 1, requires = "perp_probe")]
    perp_leverage: u16,

    /// T27: the probe file (a runtime artifact, never in git).
    #[arg(long, default_value = cli::hl_perp_probe::DEFAULT_OUT, requires = "perp_probe")]
    perp_out: String,

    /// Show exactly what phase C WOULD send, and send nothing.
    ///
    /// Phase C is the only thing here that can create state on a
    /// funded account, and its inputs are four numbers typed on a
    /// command line — a transposed price or a size off by a decimal is
    /// a plausible mistake and an expensive one. This prints the three
    /// actions, with every number rendered the way the VENUE will read
    /// it rather than the way it was typed.
    ///
    /// Needs no key, no network and no account.
    ///
    /// Works for `--fill` too, and matters MORE there: a post-only
    /// order with a mistyped price is refused by the venue, while an
    /// IoC with a mistyped price trades. The fill preview prints the
    /// NOTIONAL, which is the number a misplaced decimal corrupts.
    #[arg(long, default_value_t = false)]
    dry_run: bool,

    /// PHASE D: place IoCs that are meant to TRADE — one by default,
    /// up to `--fill-repeat 32` — and report what the venue ACKED.
    ///
    /// **This spends testnet balance on purpose.** It is the only
    /// thing here that proves our own cloid survives the round trip
    /// and comes back down `userFills` — LAW E-9's attribution rests
    /// on that, and without this probe it rests on source code.
    ///
    /// An IoC either trades or is gone, so unlike `--lifecycle` this
    /// carries no cleanup path — a property of the ORDER TYPE, not one
    /// this code enforces. If the venue rests one anyway, the exit is
    /// nonzero and both ends of the cloid range are printed, because
    /// every cloid is deterministic from `--fill-slot` and
    /// `--fill-cloid`. A batch that STOPS still reports everything it
    /// did: a refusal never hides a fill, or a rest, behind it.
    ///
    /// You state the market, the price and the size: the price must
    /// CROSS the book, and this code does not read the book and will
    /// not guess it. Capped at $100 notional PER ORDER and 32 orders
    /// per invocation — typo limits, not risk limits. Rehearse with
    /// `--dry-run` first; it prints both the per-order and the batch
    /// total.
    ///
    /// Per LAW E-5 the ACK is not the fill. Read `userFills` (or run
    /// `--watch` in another shell) for that.
    #[arg(long, default_value_t = false, conflicts_with_all = ["offline", "lifecycle"])]
    fill: bool,

    /// Phase D crossing price, 1e8-scaled. Must cross the book.
    #[arg(long, requires = "fill")]
    fill_px: Option<i64>,

    /// Phase D size, 1e8-scaled.
    #[arg(long, requires = "fill")]
    fill_sz: Option<i64>,

    /// Phase D slot the cloid names (LAW E-9), so the echo decodes the
    /// way a live fill would.
    #[arg(long, default_value_t = 3, requires = "fill")]
    fill_slot: u8,

    /// Phase D client order id — what `Fill::order_id` must carry when
    /// the fill is booked. With `--fill-repeat` this is the FIRST id;
    /// each order gets the next one.
    #[arg(long, default_value_t = 1, requires = "fill")]
    fill_cloid: u64,

    /// Phase D: place this many IoCs, back to back.
    ///
    /// E4's exit gate wants reconciliation agreeing over >= 20 fills,
    /// and one invocation per fill is twenty chances to mistype a
    /// number. The per-order notional ceiling still applies to EACH
    /// order, so twenty small fills stay twenty small fills — and the
    /// batch has its own bound. Each order carries its own cloid, so
    /// every fill is distinguishable in `userFills`.
    ///
    /// The first refusal ENDS the batch: a venue refusing one order
    /// will likely refuse the rest for the same reason.
    #[arg(long, default_value_t = 1, requires = "fill")]
    fill_repeat: u32,

    /// PHASE G: prove the ROLL SWEEP against the venue (LAW E-8).
    ///
    /// On a roll the arm must take back every order it placed on the
    /// leg that just ended. It asks the VENUE what is resting rather
    /// than trusting a table it keeps, because a local record
    /// disagrees INVISIBLY — which is exactly how a restart or a
    /// missed ACK leaves a quote on a dead instance.
    ///
    /// That path lives in `HlExchange` and E7 gates constructing one,
    /// so this probe drives the same pieces: `frontendOpenOrders`, and
    /// `recon::ours_on_leg` — **the arm's own selection, not a copy**.
    ///
    /// Five requests, post-only: place with our magic cloid, enumerate
    /// (must LIST it, with the cloid, and the selection must PICK it),
    /// cancel by oid as the sweep does, enumerate again (must be GONE).
    /// The leg's name is taken from the venue's own row, never derived
    /// from the asset id.
    #[arg(long, default_value_t = false, conflicts_with_all = ["offline", "lifecycle", "fill", "recon", "requote"])]
    sweep: bool,

    /// PHASE F: prove a requote is a MODIFY that may CHANGE the cloid.
    ///
    /// LAW E-7 makes a live requote a modify rather than a cancel plus
    /// a place — two requests instead of one, at 333 reprices per
    /// instance. The 2026-09-16 ruling added the second half: the
    /// replacement carries a FRESH client id, so every `userFills` row
    /// maps to exactly one quote.
    ///
    /// **Neither half has been measured.** `--lifecycle` targets the
    /// resting order by its VENUE oid and reuses the cloid, so nothing
    /// here has ever asked the venue whether a modify addressed BY
    /// CLOID can also change it. If it cannot, the ruling cannot be
    /// implemented as written.
    ///
    /// Four requests, post-only throughout, and the last two ARE the
    /// assertion: cancelling the old id must be REFUSED and cancelling
    /// the new one must SUCCEED. Neither half proves it alone — a
    /// refusal on the old is equally explained by a modify that created
    /// nothing, and a success on the new by one that left BOTH resting.
    ///
    /// Self-cleaning: the verification is the cleanup. Uses the same
    /// `--px` / `--px2` / `--sz` as `--lifecycle`.
    #[arg(long, default_value_t = false, conflicts_with_all = ["offline", "lifecycle", "fill", "recon"])]
    requote: bool,

    /// PHASE E: run the RECONCILIATION against the live venue.
    ///
    /// §6.2 calls reconciliation "the single most valuable safety net
    /// in the plan", and until this existed it could only run inside a
    /// live `HlExchange` — which E7 gates. So the check meant to catch
    /// a lost fill, a double-counted fill and a wrong asset id had
    /// never once run against a socket.
    ///
    /// **Reads only.** It takes the `userFills` snapshot, rebuilds this
    /// arm's ledger from OUR OWN cloids, asks the venue what it holds,
    /// and compares. No order, no signature, no balance spent — so
    /// unlike every other phase here it needs no A/B probe first.
    ///
    /// Exits nonzero on ANY drift. The worst disagreement is reported
    /// twice: as a contract quantity, and in USD through the settle
    /// ceiling, because a halt threshold is written in money.
    #[arg(long, default_value_t = false, conflicts_with_all = ["offline", "lifecycle", "fill"])]
    recon: bool,

    /// How long to wait for the `userFills` SNAPSHOT, seconds.
    ///
    /// A snapshot that never arrives is an ERROR, never an empty
    /// ledger: an empty ledger would make the comparison pass by
    /// having nothing to compare.
    #[arg(long, default_value_t = 20, requires = "recon")]
    recon_secs: u64,

    /// Subscribe to the USER-EVENT stream (userFills + orderUpdates)
    /// for this many seconds and report what arrives.
    ///
    /// Read-only: it opens a second socket, subscribes for the MASTER
    /// address and prints. It places nothing. Run it alongside
    /// `--lifecycle` or `--fill` in ANOTHER SHELL to watch an order
    /// appear on the venue's own stream — it conflicts with them here,
    /// because `--watch` returns before either runs and a combined
    /// invocation would silently place nothing.
    #[arg(long, conflicts_with_all = ["lifecycle", "fill"])]
    watch: Option<u64>,

    /// **BX7b — the K-probes on Binance DEMO** (`cli::bn_probe`): K19,
    /// K11, K20, K16, K5, the account mode, the body-form DELETEs and K4,
    /// asked with the Demo keys (`BINANCE_DEMO_*`, exported by the wrapper)
    /// and the gateway's own requests. Demo only: no flag points it at
    /// mainnet. Its orders are post-only far behind the touch, or IoCs that
    /// cannot fill, each cancelled by the probe. Exit 58: something of the
    /// probe's is left on the Demo account; 59: a precondition probe failed
    /// or a probe could not run. BX8: `--binance-probe spot` probes spot
    /// instead (K1's Demo half): Demo's spot WS API, `session.logon` then
    /// `userDataStream.subscribe` on the one socket — the logon's result
    /// keys (never a value) and the subscription's id printed — then the
    /// socket closes; it places nothing (0, or 59). BX9: `--binance-probe
    /// options` probes eapi on Demo (K3, K18, K19): which host serves it,
    /// an Ed25519-signed read, the listenKey and the `/private` stream, one
    /// IoC BUY under the book and one IoC SELL over it with the arm's own
    /// 32-character id (neither can fill), the countdown (`-6005`), and the
    /// reconciliation's read shapes (0, 58 or 59). BX10 (the operator's
    /// ruling S-1): `--binance-probe equity` READS the live Binance Stocks
    /// account on MAINNET with the engine's own key — Stocks has no Demo —
    /// and places nothing: its client holds no order, cancel or disclaimer
    /// template; the account's rows are reported by their shapes, never
    /// their values; with `--bn-stream-confirm` also the listenKey and a
    /// minute of the order stream (0, or 59).
    #[arg(
        long,
        value_name = "futures|spot|options|equity",
        num_args = 0..=1,
        default_missing_value = "futures",
        value_parser = ["futures", "spot", "options", "equity"],
        conflicts_with_all = ["offline", "lifecycle", "fill", "sweep", "requote", "recon", "watch", "dry_run"]
    )]
    binance_probe: Option<String>,

    /// **BX7b — the Binance DEMO battery** (`cli::bn_battery`), with
    /// `--lifecycle`: the engine's own composition (router → venue split →
    /// `BnArm` → `BnGateway`) on the named products — `um`, `cm`, `spot`,
    /// comma-separated — on Demo's hosts with the Demo keys: maker cycles
    /// (place, two modifies, cancel), a post-only refusal and a TTL on
    /// USDⓈ-M; IoC round trips on each futures product, each leg proven by
    /// a reconciliation that agrees; BX8: spot's IoC cycles (a BUY across
    /// the ask, a SELL of it less the base-asset fee across the bid) on the
    /// M1 anchor's id 7 routed by its alias, each cycle proven by a
    /// reconciliation (spot rides the WS API: no `--bn-rest`); a halt's
    /// sweep last; the end reads the account flat. Demo — BX13: on MAINNET
    /// with `--bn-mainnet` (the R0 ramp). Exit codes
    /// 50–58; 66: the permission check refused the boot (a spot row's group
    /// the account lacks — the bStock check's verdict; nothing placed); 0
    /// only when the plan's bar is met. BX10: `equity`, alone — the Binance
    /// Stocks battery (`cli::bn_equity_battery`, ruling S-3), on MAINNET
    /// (Stocks has no Demo: REAL MONEY), the operator's to run: the D5 keys
    /// (`--bn-eq-session`, `--bn-eq-tokenize`, `--bn-eq-quote`) and
    /// `--bn-confirm-mainnet`, without which it reads, prints its plan and
    /// sends nothing (exit 64).
    #[arg(
        long,
        value_name = "um,cm,spot|equity",
        requires = "lifecycle",
        conflicts_with_all = ["hl_perp", "binance_probe", "offline", "fill", "sweep", "requote", "recon", "watch", "dry_run"]
    )]
    binance: Option<String>,

    /// BX7b: the REST order route (`order_transport = "rest"`) instead of
    /// the WS API.
    #[arg(long, default_value_t = false, requires = "binance")]
    bn_rest: bool,

    /// BX7b: the HMAC key (`BINANCE_DEMO_HMAC_*`) — REST only (R22).
    #[arg(long, default_value_t = false, requires = "bn_rest")]
    bn_hmac: bool,

    /// BX7b: the USDⓈ-M symbol.
    #[arg(long, default_value = "BTCUSDT", requires = "binance")]
    bn_um_symbol: String,

    /// BX7b: the COIN-M symbol (Demo's coin wallet holds BNB, not BTC).
    #[arg(long, default_value = "BNBUSD_PERP", requires = "binance")]
    bn_cm_symbol: String,

    /// BX8: the spot symbol (`--binance spot`): the battery's one spot
    /// symbol is the universe's first, the M1 anchor — bound under its flat
    /// id 7 whatever its name, as the universe binds its first spot symbol,
    /// and routed to Binance by its alias. A bStock (e.g. TSLABUSDT) puts
    /// the permission check to the account: exit 66 when the account lacks
    /// the row's group.
    #[arg(long, default_value = "BTCUSDT", requires = "binance")]
    bn_spot_symbol: String,

    /// BX8: the most venue inventory the boot adopts, USD (at the ticker):
    /// a Demo spot account is seeded with balances (e.g. 1 BTC) and the
    /// boot adopts the held base balance as the slot's starting inventory
    /// (the slot's instance cap carries it too). 0..=10000000 (default
    /// 250000 on Demo); 0 adopts nothing — a held base balance then refuses
    /// the boot (exit 51, naming this flag). BX13: on MAINNET
    /// (`--bn-mainnet`) the default is 0 — the live account's balance is
    /// adopted only as far as the operator names it.
    #[arg(long, requires = "binance")]
    bn_adopt_usd: Option<i64>,

    /// BX7b: maker cycles on USDⓈ-M (the bar: 10 — fewer runs short of it
    /// and exits non-zero). BX8: spot's IoC cycles too (a BUY and its SELL
    /// each; spot's bar: 4 fills, 2 agreeing reconciliations).
    #[arg(long, default_value_t = 10, requires = "binance")]
    bn_cycles: u32,

    /// BX7b: IoC round trips per futures product, an open and its
    /// reduce-only close (the bar: 3 on USDⓈ-M, 2 on COIN-M).
    #[arg(long, default_value_t = 3, requires = "binance")]
    bn_fill_pairs: u32,

    /// BX7b: each order's requested notional, USD (at most 200; a row's
    /// minimum can raise it — the router's 600 USD clamp bounds the order).
    #[arg(long, default_value_t = 60, requires = "binance")]
    bn_usd: i64,

    /// BX7b: a resting quote's distance behind the touch, bps (50..=450).
    #[arg(long, default_value_t = 300, requires = "binance")]
    bn_rest_bps: i64,

    /// BX7b: an IoC's distance through the touch, bps.
    #[arg(long, default_value_t = 50, requires = "binance")]
    bn_cross_bps: i64,

    /// BX7b: the TTL phase's lifetime, ms (5000..=20000: the arm's
    /// shortest maker TTL is 5 s).
    #[arg(long, default_value_t = 5_000, requires = "binance")]
    bn_ttl_ms: u64,

    /// BX7b: replace the order session make-before-break after this many
    /// seconds (the WS API); 0 = the production 23 h.
    #[arg(long, default_value_t = 0, requires = "binance")]
    bn_rotate_s: u64,

    /// BX11: a drill instead of the battery's phases — `gap`: two makers
    /// rest under the dead-man, the gateway dies without its sweep, and the
    /// venue's countdown must cancel them within 40 s (exit 65 if not; the
    /// end then cancels them by id and reads the account flat); `flatten`:
    /// one IoC opens a position, the gateway stops, and the operator's
    /// flatten must close it (its exit code, 60–63, if not).
    #[arg(long, value_name = "gap|flatten", requires = "binance")]
    bn_drill: Option<String>,

    /// **BX11 — the Binance account setup** (`cli::bn_ops::setup`): read
    /// the settings the engine asserts at boot (BX-19), then change only
    /// what differs — the one-way position mode, the single-asset mode
    /// (USDⓈ-M), each `--bn-symbol` CROSSED within the leverage cap — and,
    /// with `--bn-sign-tradfi`, the TradFi agreement. Demo unless
    /// `--bn-network mainnet`, whose changes need `--confirm`. Exit codes
    /// 60–64.
    #[arg(
        long,
        value_name = "um|cm",
        group = "binance_tool",
        conflicts_with_all = BN_TOOL_CONFLICTS
    )]
    binance_setup: Option<String>,

    /// **BX11 — the Binance flatten** (`cli::bn_ops::flatten`, O-BX9):
    /// close every position (or `--bn-symbol`'s) with reduce-only IoCs
    /// through the touch, up to three tries each; refused while an order of
    /// the arm's rests unless `--bn-cancel-first`. Never clears a halt.
    /// Demo unless `--bn-network mainnet`, whose orders need `--confirm`.
    #[arg(
        long,
        value_name = "um|cm",
        group = "binance_tool",
        conflicts_with_all = BN_TOOL_CONFLICTS
    )]
    binance_flatten: Option<String>,

    /// BX11: where the account tools reach — `demo` (the default) or
    /// `mainnet` (the engine's own key; read freely, changed only with
    /// `--confirm`).
    #[arg(long, default_value = "demo", value_parser = ["demo", "mainnet"], requires = "binance_tool")]
    bn_network: String,

    /// BX11: the operator's word for a MAINNET change (`--bn-network
    /// mainnet`): without it the tool reads, prints what it would send,
    /// and sends nothing (exit 64).
    #[arg(long, default_value_t = false, requires = "binance_tool")]
    confirm: bool,

    /// BX10 (ruling S-3): `--binance equity`'s ticker — Binance Stocks on
    /// MAINNET (real money: no Demo exists).
    #[arg(long, default_value = "AAPL", requires = "binance")]
    bn_eq_symbol: String,

    /// BX10: `tradingSession` (D5 — required with `--binance equity`, no
    /// default): RTH, EXTENDED or 24H.
    #[arg(long, value_parser = ["RTH", "EXTENDED", "24H"], requires = "binance")]
    bn_eq_session: Option<String>,

    /// BX10: `tokenize` (D5 — required, no default): 1 settles the fill as
    /// the tokenized bStock, 0 as the equity in the broker's custody.
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=1), requires = "binance")]
    bn_eq_tokenize: Option<u8>,

    /// BX10: `quoteAsset` (D5 — required, no default), e.g. USDC.
    #[arg(long, requires = "binance")]
    bn_eq_quote: Option<String>,

    /// BX10: the arm's TTL on every equity order, ms (5000..=300000): the
    /// gateway cancels a DAY order still resting at it (BX-17's one
    /// exception).
    #[arg(long, default_value_t = 60_000, requires = "binance")]
    bn_eq_ttl_ms: u64,

    /// BX10: the operator's word for the Binance Stocks battery's orders on
    /// MAINNET — real money. Without it `--binance equity` reads, prints
    /// its plan and sends nothing (exit 64). BX13: the word for the R0
    /// ramp too (`--bn-mainnet`).
    #[arg(long = "bn-confirm-mainnet", default_value_t = false, requires = "binance")]
    bn_confirm_mainnet: bool,

    /// **BX13 — the R0 ramp on MAINNET** (`cli::bn_battery`, `--binance
    /// um,cm,spot | options --lifecycle --bn-mainnet`): the battery on the
    /// LIVE account with the engine's own key (`BINANCE_*`) — REAL MONEY,
    /// the operator's to run. R0's counts are fixed (no `--bn-cycles`, no
    /// `--bn-fill-pairs`); every R0 bar is one `phase:"r0"` line. Without
    /// `--bn-confirm-mainnet` it reads the account, prints its plan and
    /// sends nothing (exit 64).
    #[arg(long, default_value_t = false, requires = "binance", conflicts_with_all = ["bn_cycles", "bn_fill_pairs"])]
    bn_mainnet: bool,

    /// BX10 (the operator's ruling S-1): the operator's word for the
    /// Binance Stocks probe's one POST on MAINNET — the listenKey, which
    /// changes nothing tradable — and a minute of the order stream. Without
    /// it `--binance-probe equity` reads alone.
    #[arg(long = "bn-stream-confirm", default_value_t = false, requires = "binance_probe")]
    bn_stream_confirm: bool,

    /// BX11: a symbol (repeatable): the setup's to set, the flatten's one
    /// to close.
    #[arg(long = "bn-symbol", value_name = "SYMBOL", requires = "binance_tool")]
    bn_symbol: Vec<String>,

    /// BX11 (setup): the leverage to set on each symbol (at most the cap);
    /// none: a leverage within the cap is left as it is.
    #[arg(long, requires = "binance_setup", requires = "binance_tool", conflicts_with = "binance_flatten")]
    bn_leverage: Option<u8>,

    /// BX11 (setup): the leverage cap (`exec.toml` `max_leverage`).
    #[arg(
        long,
        default_value_t = cli::bn_ops::DEFAULT_LEVERAGE_CAP,
        requires = "binance_setup",
        requires = "binance_tool",
        conflicts_with = "binance_flatten"
    )]
    bn_leverage_cap: u8,

    /// BX11 (setup): sign the TradFi Perps agreement (USDⓈ-M).
    #[arg(long, default_value_t = false, requires = "binance_setup", requires = "binance_tool", conflicts_with = "binance_flatten")]
    bn_sign_tradfi: bool,

    /// BX11 (setup): send every change even where the read says it holds
    /// (the venue's "no need to change" answers count as held).
    #[arg(long, default_value_t = false, requires = "binance_setup", requires = "binance_tool", conflicts_with = "binance_flatten")]
    bn_reassert: bool,

    /// BX11 (flatten): cancel the arm's resting orders by id first.
    #[arg(long, default_value_t = false, requires = "binance_flatten", requires = "binance_tool", conflicts_with = "binance_setup")]
    bn_cancel_first: bool,

    /// BX11 (flatten): the first try's distance through the touch, bps
    /// (doubling each try, at most 300; inside the row's band).
    #[arg(long, default_value_t = 20, requires = "binance_flatten", requires = "binance_tool", conflicts_with = "binance_setup")]
    bn_close_bps: i64,

    /// BX11: the account tools sign with the HMAC key (`BINANCE_*HMAC*`).
    #[arg(long, default_value_t = false, requires = "binance_tool")]
    bn_ops_hmac: bool,
}

/// `bn-fees` (BX11, BX-14).
#[derive(Debug, Parser)]
struct BnFeesArgs {
    /// Run directories (`run-<ns>`), or roots holding them.
    #[arg(required = true)]
    dirs: Vec<PathBuf>,
    /// BX-14's N: commission-bearing trades per class before its row is
    /// measured.
    #[arg(long, default_value_t = cli::bn_fees::FEE_N)]
    n: u64,
}

#[cfg(feature = "arm-binance")]
fn bn_fees(args: &BnFeesArgs) -> ExitCode {
    match cli::bn_fees::run(&args.dirs, args.n) {
        Ok(m) => {
            info!(journal_records = m.records, fees = m.fees, classes = m.classes.len(), "bn-fees: measured (fees.toml untouched)");
            ExitCode::SUCCESS
        }
        Err(e) => {
            error!("bn-fees: {e}");
            ExitCode::from(1)
        }
    }
}

/// Built without `arm-binance`: the verb refuses.
#[cfg(not(feature = "arm-binance"))]
fn bn_fees(_args: &BnFeesArgs) -> ExitCode {
    not_in_build("Binance order arm", "arm-binance")
}

/// `trend-replay` flags.
#[derive(clap::Args, Debug)]
struct TrendReplayArgs {
    /// The daily bars (`B` and `U` rows).
    #[arg(long)]
    bars: PathBuf,
    /// The account's parameters.
    #[arg(long)]
    trend: PathBuf,
    /// First day traded, days since the epoch.
    #[arg(long)]
    from: i64,
    /// Last day traded.
    #[arg(long)]
    to: i64,
}

#[derive(Debug, Parser)]
struct AuditReplayArgs {
    /// Capture run directory (`<MULTIVENUE_LOG_DIR>/run-<ns>`).
    #[arg(long)]
    dir: PathBuf,
}

#[derive(Debug, Parser)]
struct CaptureCatalogArgs {
    /// Replay root (`MULTIVENUE_LOG_DIR`) or one `run-<epoch_ns>`
    /// directory — the same §3.1 resolution as `backtest
    /// --replay-dir`.
    #[arg(long)]
    dir: PathBuf,
    /// Max dark ns a UTC day may carry and still count gap-free
    /// (default 300 s — the daily-restart drain allowance).
    #[arg(long, default_value_t = cli::capture_catalog::DEFAULT_GAP_TOLERANCE_NS)]
    gap_tolerance_ns: u64,
}

#[derive(Debug, Parser)]
struct AuditPnlArgs {
    /// Replay root (`MULTIVENUE_LOG_DIR`) or one `run-<epoch_ns>`
    /// directory — the same §3.1 resolution as `backtest
    /// --replay-dir`.
    #[arg(long)]
    dir: PathBuf,
    /// Repeatable `--fee-bps <venue>[.<class>[.open|.settle]]:<maker>:<taker>`
    /// overrides (same grammar as the backtest arm; XSD-F: a bare venue
    /// sets every class, `<venue>.<class>` one of
    /// spot|perp|dated|option|prediction; BIN15 `.open` = the
    /// charge-once opening pair; E7 `.settle` = the pair charged on a
    /// binary settlement's payout).
    #[arg(long)]
    fee_bps: Vec<String>,
    /// Global activation-Δ override, ns (same as backtest).
    #[arg(long)]
    latency_ns: Option<u64>,
    /// Repeatable `--latency-ns-venue <venue>:<ns>` overrides.
    #[arg(long)]
    latency_ns_venue: Vec<String>,
    /// VT4: repeatable `--stale-after-ms <venue>:<ms>` — the harness
    /// re-judges every v3 tick from its venue stamp against this table
    /// (defaults = the venue table; 0 = never stale).
    #[arg(long)]
    stale_after_ms: Vec<String>,
    /// VRP V2b: repeatable `--opt-fee <venue>:<index_bps>:<prem_bps>`
    /// — the venue's CAPPED option trade fee, `min(index_bps of the
    /// index notional, prem_bps of the premium)`. `<venue>:off` takes
    /// the flat `--fee-bps` path. Absent = Deribit 3:1250, all others
    /// off.
    #[arg(long)]
    opt_fee: Vec<String>,
    /// VRP V3: `--option-spread-frac <ppm>` — the ASSUMED crossed
    /// option spread, parts-per-million of premium (`50000` = 5 %),
    /// charged as half on each side of the D-7 synthetic mark tick.
    /// Absent = 0 = the D-7 floor alone, the optimistic rung. The
    /// option spread is ASSUMED, never measured: the capture carries a
    /// top-of-book quote and a mark, never depth, so there is no size
    /// behind the touch to cross. Max 1000000 (100 %).
    #[arg(long)]
    option_spread_frac: Option<u32>,
    /// RG3: `<path>` = a `regime.toml` artifact to replay the regime
    /// detector from (refusals fatal); `off` = regime-blind; absent =
    /// the default artifact when it exists and resolves on this root.
    #[arg(long)]
    regime: Option<String>,
    /// RG3: `regime-seed.tsv` for the detector's warm-up (default:
    /// the first run directory's own `regime-seed.tsv`, else warm live).
    #[arg(long)]
    regime_seed: Option<PathBuf>,
}

#[derive(Debug, Parser)]
struct XmmParityArgs {
    /// The `run-<epoch_ns>` directory holding the window.
    #[arg(long)]
    replay_dir: PathBuf,
    /// The parity artifact (`xmm.toml` shape, production pulls off).
    #[arg(long)]
    xmm: PathBuf,
    /// Window start, venue-clock ns (the simulator's `utc_lo_ns`).
    #[arg(long)]
    lo_ns: u64,
    /// Window end, venue-clock ns (`utc_hi_ns`).
    #[arg(long)]
    hi_ns: u64,
    /// The window's label (`W01`, …), echoed into the rows.
    #[arg(long)]
    win: String,
    /// Output TSV path.
    #[arg(long)]
    out: PathBuf,
    /// Seconds of both feeds watched before the window (the gate's
    /// history).
    #[arg(long, default_value_t = 60)]
    preroll_s: u64,
    /// The simulator's tail: no decision in the window's last seconds.
    #[arg(long, default_value_t = 90)]
    tail_s: u64,
}

/// pin:Bp-8g-report-out-shared (risk r22 C4): `--report-out` belongs to the Pine arms only —
/// `--strategy pine` or `--replay-from-boot` (the group `pine_report_arm`); the legacy ruleset /
/// member arm refuses it at parse.
#[derive(Debug, Parser)]
#[command(group(clap::ArgGroup::new("pine_report_arm").args(["strategy", "replay_from_boot"])))]
struct BacktestArgs {
    /// Candidate ruleset JSON artifact (8g §4.1 grammar). Required
    /// unless `--member` names a coded member (Tier 3).
    /// PVM B'3: `--strategy pine` replaces it (impl-Bp §3.6).
    #[arg(
        long,
        required_unless_present_any = ["member", "strategy", "replay_from_boot"],
        conflicts_with = "member"
    )]
    ruleset: Option<PathBuf>,
    /// Tier 3 (statarb doc 08 §6.2): drive a CODED member through the
    /// harness instead of the ruleset VM — `icdp` (with `--icdp <toml>`;
    /// default `~/multivenue/icdp.toml` — unlinked from the set at XMM
    /// XH1, still driven here), `xsd`, `vrp`, `bin15`, `hyparb`, `xmm`.
    /// Additive: the frozen worker argv never passes it.
    #[arg(long)]
    member: Option<String>,
    /// `--member icdp`: the parameter artifact (`icdp.toml`).
    #[arg(long, requires = "member")]
    icdp: Option<PathBuf>,
    /// `--member xsd`: the parameter artifact (`xsd.toml`; default
    /// `~/multivenue/xsd.toml`).
    #[arg(long, requires = "member")]
    xsd: Option<PathBuf>,
    /// `--member xsd`: the target / partner / β table (default
    /// `~/multivenue/xsd-table.tsv`); descriptors resolve against the
    /// capture's newest manifest.
    #[arg(long, requires = "member")]
    xsd_table: Option<PathBuf>,
    /// `--member xsd`: hourly closes that warm the z rings (default
    /// `~/multivenue/xsd-seed.tsv`; absent = the member warms from the
    /// replay alone — rows at or after the replay's first hour drop).
    #[arg(long, requires = "member")]
    xsd_seed: Option<PathBuf>,
    /// `--member bin15`: the parameter artifact (`bin15.toml`; default
    /// `~/multivenue/bin15.toml`).
    #[arg(long, requires = "member")]
    bin15: Option<PathBuf>,
    /// `--member bin15`: the directory holding `bin15-seed-<COIN>.tsv`
    /// and `bin15-seed-<COIN>-1d.tsv`. Default = the FIRST run
    /// directory, so a replay is a closed world; pass
    /// `~/multivenue` to fold the live cut in deliberately.
    #[arg(long, requires = "member")]
    bin15_seed_dir: Option<PathBuf>,
    /// `--member hyparb`: the parameter artifact (`hyparb.toml`; default
    /// `~/multivenue/hyparb.toml`).
    #[arg(long, requires = "member")]
    hyparb: Option<PathBuf>,
    /// `--member xmm`: the parameter artifact (`xmm.toml`; default
    /// `~/multivenue/xmm.toml`); descriptors resolve against the
    /// capture's newest manifest.
    #[arg(long, requires = "member")]
    xmm: Option<PathBuf>,
    /// `--member hyparb`: the `universe.toml` whose `[hyperevm] pools`
    /// names the pools (default `~/multivenue/universe.toml` — the list
    /// is append-only, so the live file names every pool an older
    /// capture carries).
    #[arg(long, requires = "member")]
    hyparb_universe: Option<PathBuf>,
    /// Capture source: a single `run-<epoch_ns>` directory or a log
    /// root (`MULTIVENUE_LOG_DIR`) containing `run-*` children.
    /// PVM B'3: `--cut-plan` replaces it under `--strategy pine`.
    #[arg(long, required_unless_present_any = ["cut_plan", "replay_from_boot"])]
    replay_dir: Option<PathBuf>,
    /// IS/OOS split `N/M`: integers, `N + M == 100`, both >= 10 — or
    /// the carved all-OOS monitor form `0/100` (design §3.4). Echoed
    /// verbatim into the schema-1 report.
    /// PVM B'3: `--split-at-ms` replaces it under `--strategy pine`.
    #[arg(long, required_unless_present_any = ["split_at_ms", "replay_from_boot"])]
    split: Option<String>,
    /// §4.3 fee override `<venue>[.<class>[.open|.settle]]:<maker_bps>:<taker_bps>`,
    /// repeatable (venues: pm|bn|okx|deribit|hl|bybit; XSD-F classes:
    /// spot|perp|dated|option|prediction — a bare venue sets all five;
    /// `.open` the charge-once opening pair, `.settle` the pair charged
    /// on a binary settlement's payout). Defaults all 0/0.
    #[arg(long)]
    fee_bps: Vec<String>,
    /// §4.4 global latency-penalty override in ns (default per-venue:
    /// pm 200 ms, bn/okx/deribit 100 ms, hl 600 ms). Parsed but
    /// UNUSED by the H1 hold model (consumed from H2).
    #[arg(long)]
    latency_ns: Option<u64>,
    /// §4.4 per-venue latency override `<venue>:<ns>`, repeatable;
    /// wins over `--latency-ns`. Parsed but UNUSED by the H1 hold
    /// model (consumed from H2).
    #[arg(long)]
    latency_ns_venue: Vec<String>,
    /// VT4: repeatable `--stale-after-ms <venue>:<ms>` — the harness
    /// re-judges every v3 tick from its venue stamp against this table
    /// (defaults = the venue table; 0 = never stale). v2 roots are
    /// stale-blind and say so on stderr.
    #[arg(long)]
    stale_after_ms: Vec<String>,
    /// VRP V2b: repeatable `--opt-fee <venue>:<index_bps>:<prem_bps>`
    /// — the venue's CAPPED option trade fee, `min(index_bps of the
    /// index notional, prem_bps of the premium)`. `<venue>:off` takes
    /// the flat `--fee-bps` path. Absent = Deribit 3:1250, all others
    /// off.
    #[arg(long)]
    opt_fee: Vec<String>,
    /// VRP V3: `--option-spread-frac <ppm>` — the ASSUMED crossed
    /// option spread, parts-per-million of premium (`50000` = 5 %),
    /// charged as half on each side of the D-7 synthetic mark tick.
    /// Absent = 0 = the D-7 floor alone, the optimistic rung. The
    /// option spread is ASSUMED, never measured: the capture carries a
    /// top-of-book quote and a mark, never depth, so there is no size
    /// behind the touch to cross. Max 1000000 (100 %).
    #[arg(long)]
    option_spread_frac: Option<u32>,
    /// §5 rich-detail sidecar path (per-symbol/IS metrics). Declared
    /// now; the sidecar is written starting H2.
    #[arg(long)]
    emit_detail: Option<PathBuf>,
    /// RG3: `<path>` = a `regime.toml` artifact to replay the regime
    /// detector from (refusals fatal); `off` = every row evaluates as
    /// ANY (the on/off delta); absent = the default artifact when it
    /// exists and resolves on this root, else regime-blind (labelled
    /// rows fail closed, stderr says so).
    #[arg(long)]
    regime: Option<String>,
    /// RG3: `regime-seed.tsv` for the detector's warm-up (default:
    /// the first run directory's own `regime-seed.tsv`, else warm live).
    #[arg(long)]
    regime_seed: Option<PathBuf>,
    /// `--member vrp`: the parameter artifact (`vrp.toml`; default
    /// `~/multivenue/vrp.toml`).
    #[arg(long)]
    vrp: Option<PathBuf>,
    /// `--member vrp`: the worker-written boot seed — the settled
    /// `(x, y)` pairs the member's forecast is fitted from. Default =
    /// the FIRST run directory's own `vrp-seed.tsv` when it exists (the
    /// window cut writes one), else a cold boot: LEGAL, and the member
    /// holds until it has 60 pairs. An explicit path that does not
    /// exist, or any file that does not parse exactly, refuses the run.
    #[arg(long)]
    vrp_seed: Option<PathBuf>,
    /// `funding-seed.tsv` replayed through the vm's live `FundingSeed`
    /// path before the first record (default: the first run directory's
    /// own `funding-seed.tsv` when it exists, else none — the funding
    /// features then warm from the window's own prints).
    #[arg(long)]
    funding_seed: Option<PathBuf>,
    /// PVM B'3 (impl-Bp §3.6): run the Pine arm (slot 8, tier 2). Paper only.
    #[arg(long, value_parser = ["pine"], conflicts_with_all = ["ruleset", "member"],
          requires_all = ["pine_manifest", "trial_id_src"])]
    strategy: Option<String>,
    /// B'3: the 00-INDEX §3.14 manifest the arm boots from.
    /// pin:Bp-8g-manifest-flag — shared with `--replay-from-boot` (8g, which requires it),
    /// so its `requires = "strategy"` is dropped; the legacy arm never reads it.
    #[arg(long)]
    pine_manifest: Option<PathBuf>,
    /// B'3: directory the manifest's `file` entries resolve against.
    #[arg(long, requires = "pine_manifest")]
    pine_dir: Option<PathBuf>,
    /// B'3 (pin:Bp-screen-universe-flag): the facts' screen universe
    /// (default `~/multivenue/pine/screen-universe.tsv`; missing = exit 6).
    #[arg(long, requires = "strategy")]
    screen_universe: Option<PathBuf>,
    /// B'3: a `pvm-cutplan-1` file (§3.7).
    #[arg(long, requires = "strategy", conflicts_with = "replay_dir")]
    cut_plan: Option<PathBuf>,
    /// B'3: the spool directory of the READY/DONE handshake.
    #[arg(long, requires = "cut_plan")]
    cut_spool: Option<PathBuf>,
    /// B'3: seconds to wait for one cut's READY marker.
    #[arg(long, default_value_t = 900, requires = "cut_spool")]
    cut_wait_s: u64,
    /// B'3: null arms, comma-separated, in row order. REQUIRED with --strategy.
    #[arg(long, value_delimiter = ',',
          value_parser = ["sign-flip", "phase-random", "cadence-match"],
          required_if_eq("strategy", "pine"), requires = "null_seed_src")]
    null_arm: Vec<String>,
    /// B'3: one seed for every null replicate …
    #[arg(long, group = "null_seed_src")]
    null_seed: Option<u64>,
    /// B'3: … or one seed per replicate, one u64 per line.
    #[arg(long, group = "null_seed_src")]
    null_seeds: Option<PathBuf>,
    /// B'3: replicates per null mode.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=128))]
    null_replicates: u32,
    /// B'3: the signal trial's id, 64 hex …
    #[arg(long, group = "trial_id_src")]
    trial_id: Option<String>,
    /// B'3: … or every trial id, one 64-hex line each.
    #[arg(long, group = "trial_id_src")]
    trial_ids: Option<PathBuf>,
    /// B'3: research artifact directory (refused inside a git tree).
    #[arg(long, requires = "strategy")]
    out_dir: Option<PathBuf>,
    /// B'3: the tier-2 rows file (default `<out-dir>/rows.t2`).
    #[arg(long, requires = "strategy")]
    rows_out: Option<PathBuf>,
    /// B'3: the daily return series directory (default `<out-dir>/ret`).
    #[arg(long, requires = "strategy")]
    ret_dir: Option<PathBuf>,
    /// B'3: also write the `pvm-t2-1` report line here; 8g: the `pvm-8g-1` lines (default
    /// `~/multivenue/pine/8g/<run-id>.jsonl`). pin:Bp-8g-report-out-shared — shared with
    /// `--replay-from-boot`: it requires `--strategy` or `--replay-from-boot` (risk r22 C4), so
    /// the legacy arm refuses it.
    #[arg(long, requires = "pine_report_arm")]
    report_out: Option<PathBuf>,
    /// B'3: the scoring window `<from_ms>:<to_ms>`.
    #[arg(long, requires = "strategy")]
    window_ms: Option<String>,
    /// B'3: the hold horizon H in ms (the spread rule).
    #[arg(long, requires = "window_ms")]
    hold_ms: Option<i64>,
    /// B'3: declare a fee row MEASURED, repeatable.
    #[arg(long, requires = "strategy")]
    fee_measured: Vec<String>,
    /// B'3: refuse unless every chart symbol's fee rows are declared measured.
    #[arg(long, requires = "strategy")]
    require_measured_fees: bool,
    /// B'3: OOS begins at this UTC ms (pin:Bp-split-at-ms-pine-only: requires --strategy, so
    /// the legacy argv keeps its required --split).
    #[arg(long, conflicts_with = "split", requires = "strategy")]
    split_at_ms: Option<i64>,
    /// 8g (impl-Bp §3.10, §4.12): replay the first ≤ 2 h window of a run from its boot.
    #[arg(long, requires = "pine_manifest",
          conflicts_with_all = ["ruleset", "member", "strategy", "null_arm", "cut_plan",
                                "replay_dir", "split", "split_at_ms", "latency_ns",
                                "latency_ns_venue", "stale_after_ms"])]
    replay_from_boot: Option<PathBuf>,
    /// 8g: the boot record (default `<window-root>/pine-boot.tsv`).
    #[arg(long, requires = "replay_from_boot")]
    boot_record: Option<PathBuf>,
    /// 8g: `recorded` (the delivery journal's order, fills from engine-fills.pmlr; needs
    /// --delivery-journal) or `judged` (the model judges slot 8's orders; a diagnostic).
    #[arg(long, value_parser = ["recorded", "judged"], default_value = "recorded",
          requires = "replay_from_boot")]
    fills: String,
    /// 8g: impl-08's input journal (`<run>/pine-delivery.bin`).
    #[arg(long, requires = "replay_from_boot")]
    delivery_journal: Option<PathBuf>,
    /// 8g (impl-08 §4.9, 8g-B): write the replay's decision tapes to
    /// `<dir>/<boot_utc_ms>/` (seq.bin, decisions.bin, set.tsv) for `pine-verify --cross`.
    /// Refused inside git.
    #[arg(long, requires = "replay_from_boot")]
    tape_out: Option<PathBuf>,
    /// 8g: the warm-up bar root the paper boot read (its `--pine-bars`); the replay warms from
    /// it as the boot did. Absent: no bar file is read (a warm-booted record refuses, exit 6).
    #[arg(long, requires = "replay_from_boot")]
    pine_bars: Option<PathBuf>,
}

#[derive(Debug, Parser)]
struct RunArgs {
    /// Path to a .env file; defaults to `./.env` via dotenvy.
    #[arg(long)]
    env_file: Option<PathBuf>,
    /// Paper mode — do not actually submit orders. Default ON.
    /// Mutually exclusive with `--live`.
    #[arg(long, default_value_t = true, conflicts_with = "live")]
    paper: bool,
    /// Live mode — sign + POST orders to Polymarket's CLOB. Requires
    /// a valid `.env` with `POLYMARKET_EIP712_KEY`. Default OFF.
    ///
    /// DEPRECATED (E1): this is the legacy PROCESS-WIDE switch and it
    /// can only arm every member or none. Per-strategy routing lives in
    /// `--exec`, which this conflicts with — mixing a global live flag
    /// with a per-slot route table is ambiguous by construction.
    #[arg(long, default_value_t = false, conflicts_with = "exec")]
    live: bool,
    /// E1: per-strategy execution artifact (`exec.toml`; grammar in
    /// `exec.toml.example`). ABSENT = every slot paper = the engine's
    /// behaviour before E1, bit for bit.
    ///
    /// This is one of TWO switches; it arms nothing on its own. See
    /// `--arm-live`.
    #[arg(long)]
    exec: Option<PathBuf>,
    /// E1: the slots this command line agrees to arm, e.g.
    /// `--arm-live 3` or `--arm-live 3,5`.
    ///
    /// Must name EXACTLY the set of slots `--exec`'s artifact marks
    /// live. Artifact says live and this omits the slot -> boot
    /// refusal; this names a slot the artifact calls paper -> boot
    /// refusal. Neither switch alone can arm anything, which is the
    /// point: no single edit reaches real money.
    #[arg(long, requires = "exec")]
    arm_live: Option<String>,
    /// E6: boot with these slots already HALTED, e.g. `--halt-slot 3`
    /// or `--halt-slot 3,5`.
    ///
    /// The operator's kill switch, applied before the first tick: a
    /// halted slot refuses every submit and modify, cancels whatever
    /// the arm is holding, and nothing in the process clears it.
    ///
    /// Unlike `--arm-live` this does NOT require `--exec`, and it is
    /// deliberately not half of a two-switch interlock. Arming needs
    /// two deliberate edits because it reaches real money; halting
    /// needs one, because it is the direction that cannot.
    #[arg(long)]
    halt_slot: Option<String>,
    /// PVM impl-08 T19: the slot-8 Pine manifest (`--pine <manifest.toml>`). F19 both ways: a
    /// `--strategy` naming `pine` needs it, and it needs `pine` in `--strategy`. PAPER ONLY.
    #[arg(long)]
    pine: Option<PathBuf>,
    /// PVM impl-08 T18/T19: write slot 8's 8g tapes under `~/multivenue/pine/tape/<boot_ms>/`.
    #[arg(long, default_value_t = false, requires = "pine")]
    pine_tape: bool,
    /// PVM impl-08 T19: the warm-up bar files' root (default `~/multivenue/pine/bars`).
    #[arg(long, requires = "pine")]
    pine_bars: Option<PathBuf>,
    /// Universe config file (M1; TOML subset — see
    /// `universe.toml.example`). Explicit path must exist. Absent:
    /// `~/multivenue/universe.toml` is used IF present, else the
    /// legacy flag-driven boot. Per-venue flags override the file.
    #[arg(long)]
    universe: Option<PathBuf>,
    /// Binance spot symbol (lowercase, no separator), e.g. `btcusdt`.
    /// Legacy default `btcusdt`; with a universe config this flag
    /// OVERRIDES the config's spot list with the one symbol.
    #[arg(long)]
    binance_symbol: Option<String>,
    /// Internal SymbolId for the Binance spot symbol (legacy anchor 7
    /// when unset). With a universe config, requires
    /// `--binance-symbol`.
    #[arg(long)]
    binance_sym_id: Option<u32>,
    /// Internal SymbolId for the first Polymarket market (legacy
    /// anchor 42 when unset). With a universe config, requires
    /// `--polymarket-asset-id`.
    #[arg(long)]
    polymarket_sym_id: Option<u32>,
    /// Comma-separated OKX instIds (e.g. `BTC-USDT,ETH-USD-SWAP`).
    /// The i-th entry (0-based) is allocated SymbolId
    /// `make_symbol_id(Okx, i+1)` — flag order is id order. Empty /
    /// absent = the OKX ingress thread is not started.
    #[arg(long)]
    okx_symbols: Option<String>,
    /// Also subscribe the OKX 400-level `books` channel per
    /// instrument (capture + integrity only, §4.5). Default OFF —
    /// `bbo-tbt` alone feeds the tick lane.
    #[arg(long, default_value_t = false)]
    okx_depth: bool,
    /// Comma-separated Deribit instruments (e.g.
    /// `BTC-PERPETUAL,ETH-PERPETUAL`). The i-th entry (0-based) is
    /// allocated SymbolId `make_symbol_id(Deribit, i+1)` — flag
    /// order is id order. Empty / absent = the Deribit ingress
    /// thread is not started.
    #[arg(long)]
    deribit_symbols: Option<String>,
    /// Also subscribe the Deribit change_id-chained
    /// `book.{instr}.100ms` channel per instrument (capture +
    /// integrity only, §4.5). Default OFF — `quote` alone feeds
    /// the tick lane.
    #[arg(long, default_value_t = false)]
    deribit_depth: bool,
    /// Comma-separated Hyperliquid coins (e.g. `BTC,ETH,#330`;
    /// HIP-4 `#<enc>` outcome coins and spot `@<idx>` pairs are
    /// ordinary items). The i-th entry (0-based) is allocated
    /// SymbolId `make_symbol_id(Hyperliquid, i+1)` — flag order is
    /// id order. Empty / absent = the Hyperliquid ingress thread is
    /// not started. There is no depth flag: `l2Book` is always
    /// subscribed — it feeds the §6.2 staleness monitor.
    #[arg(long)]
    hl_coins: Option<String>,
    /// FASTBOOK (2026-12-24): subscribe Hyperliquid's `l2Book` with the
    /// venue's `"fast":true` — five levels a side about every 0.5 s,
    /// against the whole book every ~18 s. Undocumented by the venue, so
    /// off by default; on a refusal or a silent book the ingress returns to
    /// the normal feed for ten minutes and says so
    /// (`engine_ingress_hyperliquid_fast_book_{on,fallbacks_total}`).
    #[arg(long)]
    hl_fast_book: bool,
    /// VT2: repeatable `--stale-after-ms <venue>:<ms>` — per-venue
    /// tick staleness threshold overriding the measured defaults
    /// (`VenueId::default_stale_after_ms`: pm 1000, bn 1000, okx 400,
    /// deribit 600, hl 700, bybit 500). `0` = measure only, never
    /// flag. Consumed by the venues that stamp venue time (OKX since
    /// VT2; the rest as their extraction lands).
    #[arg(long)]
    stale_after_ms: Vec<String>,
    /// Polymarket CLOB asset id (token id) — the decimal string from
    /// the market's `clobTokenIds`. REQUIRED in legacy mode (no
    /// universe config): without it the PM symbol map is empty and
    /// every Polymarket frame fails lookup (defect D1 — zero PM
    /// ticks); boot refuses to start rather than run venue-blind.
    /// With a universe config, this flag OVERRIDES the config's
    /// market list with the one market.
    #[arg(long)]
    polymarket_asset_id: Option<String>,
    /// Trigger threshold in 1e6 fixed-point units (e.g. `20000` is
    /// $0.02).
    #[arg(long, default_value_t = 20_000i64)]
    threshold_1e6: i64,
    /// Order quantity in 1e6 fixed-point units.
    #[arg(long, default_value_t = 10_000_000i64)]
    qty_1e6: i64,
    /// Cooldown between emits per market, in nanoseconds.
    #[arg(long, default_value_t = 250_000_000u64)]
    cooldown_ns: u64,
    /// Polygon RPC path (e.g. `/v2/<KEY>`). If absent, the RPC ingress
    /// thread is not started.
    #[arg(long)]
    polygon_path: Option<String>,
    /// HYPARB H3b: HyperEVM JSON-RPC WebSocket path on
    /// `HYPEREVM_WS_HOST` (e.g. `/`). Absent ⇒ the pool-event ingress is
    /// not started; present with an empty `[hyperevm] pools` ⇒ warned and
    /// not started.
    #[arg(long)]
    hyperevm_path: Option<String>,
    /// Bind `127.0.0.1:9191` and expose `/metrics` (Prometheus text),
    /// `/healthz` and `/state` (RG6: the 1 s engine snapshot as
    /// JSON — boot identity, regime words, slots, vm rows, recent
    /// orders/fills). Default ON.
    #[arg(long, default_value_t = true)]
    metrics: bool,
    /// Render a live ratatui dashboard over the same 1 s snapshot
    /// `/state` serves. Implies `--metrics`.
    #[arg(long, default_value_t = false)]
    tui: bool,
    /// Strategy selector. A set is `+`-joined member names in any order,
    /// or `all` alone (S16-1c: `strategy_set::parse_strategy`, whose
    /// refusal lists the names; `strategy-mask` resolves one). `ai`
    /// (default since HYPARB H0 retired the standalone `latency-arb` arm)
    /// composes ai-exec + vm through the set path. `ev` uses Strategy A:
    /// model-vs-market mispricing against claude-worker artifacts.
    /// `ai-exec` (Phase 8f item 8) runs the AI-driven fair-value/
    /// intent strategy alone via the set path (no boot symbol
    /// config — the AI publishes the universe over UDS); paper-only
    /// until 8i. `vm` (Phase 8g) runs the ruleset-VM strategy alone
    /// via the set path (no boot config — it boots inert and trades
    /// only after a ruleset table is staged + committed over UDS,
    /// design §7.3); paper-only until 8i. `all` (Phase 8f) runs the
    /// composed StrategySet: every built member whose config flags
    /// are present (ai-exec and vm need none and are always
    /// included), AI-toggleable at runtime; paper-only until 8i.
    #[arg(long, default_value = "ai")]
    strategy: String,
    /// Path to claude-worker NDJSON tag artifacts. Required when
    /// `--strategy ev`.
    #[arg(long)]
    artifacts_path: Option<PathBuf>,
    /// Path to claude-worker rule JSON. Required for
    /// `--strategy rule-tree`.
    ///
    /// The STANDALONE rule-tree loop only. Slot 3 of the strategy set
    /// is `strategy-bin15` since BIN15 O4b — `strategy-rule-tree` is
    /// unlinked from the set, though the crate still builds and this
    /// bare loop still runs.
    #[arg(long)]
    rules_path: Option<PathBuf>,
    /// BIN15 O4b: the slot-3 parameter artifact
    /// (`~/multivenue/bin15.toml` by default). Read only when the
    /// requested mask carries the bin15 bit (`--strategy bin15` /
    /// `ai+bin15` / … / `all`); an absent or unresolvable artifact
    /// refuses the boot with the bit set — never a silent no-op.
    #[arg(long)]
    bin15: Option<PathBuf>,
    /// BIN15 O4b: directory holding `bin15-seed-<COIN>.tsv`
    /// (`~/multivenue/` by default). An ABSENT seed is legal — a cold
    /// boot must be — and the member holds until its HAR window warms.
    #[arg(long)]
    bin15_seed_dir: Option<PathBuf>,
    /// PM15-5: the slot-9 parameter artifact (`~/multivenue/pm15.toml` by
    /// default). Read only when the requested mask carries the pm15 bit
    /// (`--strategy …+pm15`; `all` does not name it); an absent or
    /// unresolvable artifact refuses the boot with the bit set.
    #[arg(long)]
    pm15: Option<PathBuf>,
    /// PMJ J4: the slot-11 parameter artifact (`~/multivenue/pmj.toml` by
    /// default). Read only when the requested mask carries the pmj bit
    /// (`--strategy …+pmj`; `all` does not name it); an absent or
    /// unresolvable artifact refuses the boot with the bit set. Slot 11 is
    /// PAPER: its `paper_delay_ms` sets the paper law's keeper delay.
    #[arg(long)]
    pmj: Option<PathBuf>,
    /// BOOK: the two limits over every strategy together
    /// (`~/multivenue/book.toml` by default). No file at the default path = no
    /// such limit; a named or present file that does not parse refuses the
    /// boot. `book-state.tsv` is kept beside it.
    #[arg(long)]
    book: Option<PathBuf>,
    /// TREND: how the slot-10 paper account runs (`~/multivenue/trend.toml` by
    /// default); `trend-table.tsv`, `trend-seed.tsv` and `trend-state.tsv` are
    /// looked for beside it. Read only when the requested mask carries the
    /// trend bit (`--strategy …+trend`; `all` does not name it); absent or
    /// unresolvable refuses the boot with the bit set.
    #[arg(long)]
    trend: Option<PathBuf>,
    /// HYPARB H5: the slot-0 parameter artifact
    /// (`~/multivenue/hyparb.toml` by default). Read only when the
    /// requested mask carries slot 0 (`--strategy hyparb` / `ai+hyparb`
    /// / … / `all`); absent or unresolvable with the bit set REFUSES the
    /// boot — never a silent no-op. The member also needs its pools:
    /// `--hyperevm-path` and a non-empty `[hyperevm] pools`.
    #[arg(long)]
    hyparb: Option<PathBuf>,
    /// HYPARB O-H5: the second switch of the EVM write path, TESTNET
    /// ONLY (chain 998; the crate refuses 999 regardless). Must agree
    /// with the artifact's `mode = "testnet"` — both or neither.
    #[arg(long, default_value_t = false)]
    evm_testnet: bool,
    /// HYPARB O-H12: the third switch — the pool ingress may read chain
    /// 999 (mainnet signal) while the write path writes chain 998. Only
    /// with `--evm-testnet`; never the inverse. Shouted in the ARMED tell.
    #[arg(long, default_value_t = false, requires = "evm_testnet")]
    evm_hybrid: bool,
    /// XMM XH1: the slot-6 parameter artifact (`~/multivenue/xmm.toml`
    /// by default). Read only when the requested mask carries the xmm
    /// bit (`--strategy xmm` / `ai+xmm` / … / `all`); an absent or
    /// unresolvable artifact refuses the boot with the bit set — never
    /// a silent no-op (the icdp/F19 law). `--icdp` left with the unlink
    /// (O-XH1): `backtest --member icdp` keeps its own `--icdp`.
    #[arg(long)]
    xmm: Option<PathBuf>,
    /// HC11: the slot-7 parameter artifact (`~/multivenue/hcv.toml` by
    /// default; `hcv.toml.example`). Read only when the requested mask
    /// carries the hcv bit (`--strategy hcv` / `ai+hcv` / … / `all`); an
    /// absent or unresolvable artifact refuses the boot with the bit set
    /// (the icdp/F19 law). Paper only: a live slot 7 refuses (O-HC18).
    #[arg(long)]
    hcv: Option<PathBuf>,
    /// HC11: the calendar slot 7's event law reads — the news lane's
    /// `scheduled-events.json` (`~/multivenue/worker/news/…` by default;
    /// name it when the worker runs with `CLAUDE_WORKER_NEWS_DIR`). Read
    /// only when the requested mask carries the hcv bit.
    #[arg(long)]
    hcv_events: Option<PathBuf>,
    /// HC11b: slot 7's book — the engine's OWN persisted positions (by
    /// contract), hedges, cash, day mark and open settlement windows.
    /// Default: `hcv-state.tsv` beside an explicit `--hcv`, else
    /// `~/multivenue/hcv-state.tsv` (the F22 law: a smoke boot never reads or
    /// rewrites the standing engine's book). A file the member cannot read
    /// exactly refuses the boot.
    #[arg(long)]
    hcv_state: Option<PathBuf>,
    /// RG2: the regime detector's parameter artifact
    /// (`~/multivenue/regime.toml` by default; `docs/regime-and-dashboard-plan.md`
    /// §4.6). Set boots only. An ABSENT default file boots the detector
    /// UNCONFIGURED (every word UNKNOWN, unconstrained members open —
    /// today's behaviour, boot tell `regime: no artifact`); an explicit
    /// `--regime <path>` or a present-but-invalid default refuses the
    /// boot — never a silent no-op.
    #[arg(long)]
    regime: Option<PathBuf>,
    /// RG2: the worker-written minute-close seed (`~/multivenue/regime-seed.tsv`
    /// by default, plan §4.3) — read only when the detector configured;
    /// absent = warm live (boot tell `regime: seed absent`).
    #[arg(long)]
    regime_seed: Option<PathBuf>,
    /// HAR H3.4: the long-tenor HAR series list (`~/multivenue/har.toml`
    /// by default). Set boots only; no member reads the forecasts. An
    /// ABSENT default file boots without the service (the pre-H3 engine,
    /// bit for bit); a file that does not parse turns the service OFF with
    /// a named error and never refuses the boot; a series whose feed the
    /// boot universe does not carry is dropped. Only an explicit
    /// `--har <path>` that cannot be read refuses the boot.
    #[arg(long)]
    har: Option<PathBuf>,
    /// HAR H3.4: where the per-series seeds (`seed-<NAME>.tsv`, cut hourly
    /// by `candles-cycle.sh`) and the engine's own state (`state-<NAME>.tsv`)
    /// live. Default `~/multivenue/har`.
    #[arg(long)]
    har_dir: Option<PathBuf>,
    /// VRP V5: the worker-written boot seed
    /// (`~/multivenue/vrp-seed.tsv` by default) — the settled `(x, y)`
    /// pairs the VRP member's forecast is fitted from. Absent is LEGAL
    /// (cold boot; the member holds until it has 60 pairs); an explicit
    /// path that does not exist, or any file that does not parse
    /// exactly, refuses the boot.
    #[arg(long)]
    vrp_seed: Option<PathBuf>,
    /// VRP V7: `vrp.toml` — the VRP member's parameter artifact
    /// (`~/multivenue/vrp.toml` by default). ABSENT at the default
    /// location = the member is not configured and its enable bit is
    /// never set (the `icdp.toml` law); an explicit path that does not
    /// exist, or any file that does not parse, refuses the boot.
    #[arg(long)]
    vrp: Option<PathBuf>,
    /// F22: `vrp-state.tsv` — the VRP member's OWN persisted state (the
    /// pairs it formed, the QLIKE window, an open campaign). Default:
    /// beside the `--vrp` artifact when that was explicit, else
    /// `~/multivenue/vrp-state.tsv`. The path used to be hard-wired, so
    /// any `--vrp <other.toml>` smoke boot read AND REWROTE the standing
    /// engine's state.
    #[arg(long)]
    vrp_state: Option<PathBuf>,
    /// XSD-3: `xsd.toml` — the cross-sectional member's parameter
    /// artifact (`~/multivenue/xsd.toml` by default). ABSENT at the
    /// default location = the member is not configured and its enable
    /// bit is never set (the `icdp.toml` law); an explicit path that
    /// does not exist, or a file that does not parse, refuses the boot.
    #[arg(long)]
    xsd: Option<PathBuf>,
    /// XSD-3: `xsd-table.tsv` — the worker's monthly target / partner /
    /// β table (`~/multivenue/xsd-table.tsv` by default). Absent at the
    /// default location = not configured (same as no `xsd.toml`); rows
    /// whose descriptors are not in the boot universe are dropped and
    /// counted; the file's sha256 is the table identity the state file
    /// must match.
    #[arg(long)]
    xsd_table: Option<PathBuf>,
    /// XSD-3: `xsd-seed.tsv` — hourly closes that warm the z rings
    /// (`~/multivenue/xsd-seed.tsv` by default). Absent is LEGAL (the
    /// member warms live); rows at or after the boot hour are dropped.
    #[arg(long)]
    xsd_seed: Option<PathBuf>,
    /// XSD-3: `xsd-state.tsv` — the engine's own persisted positions
    /// (`~/multivenue/xsd-state.tsv` by default), restored under the
    /// same table hash, flattened under a changed one; a row the boot
    /// universe cannot name refuses the boot.
    #[arg(long)]
    xsd_state: Option<PathBuf>,
    /// Cadence in seconds for periodic HdrHistogram dumps. `0`
    /// disables dumping (default). When >0, the engine writes the
    /// three latency histograms (ingest→strategy, strategy→submit,
    /// submit→ack) into `--latency-dump-dir` every N seconds.
    #[arg(long, default_value_t = 0u64)]
    latency_dump_secs: u64,
    /// Destination directory for HdrHistogram dumps. Defaults to
    /// `<MULTIVENUE_LOG_DIR>/latency`. Only consulted when
    /// `--latency-dump-secs` is non-zero.
    #[arg(long)]
    latency_dump_dir: Option<PathBuf>,
    /// Comma-separated venue labels (`pm,bn,okx,rpc,deribit,hl`) or
    /// the literal `all` — enables the §6.5 bounded raw-payload tap
    /// for those ingress threads. Default: none (tap off everywhere).
    #[arg(long)]
    raw_tap: Option<String>,
    /// Raw-tap recording mode: `rejects` (only parser-rejected
    /// payloads) or `all` (every inbound payload, rejects included).
    /// Only meaningful when `--raw-tap` names at least one venue.
    #[arg(long, default_value = "rejects")]
    raw_tap_mode: String,
    /// Raw-tap file budget per venue, in MiB. Once exhausted, further
    /// tap records are dropped and counted
    /// (`PmlrCapture::tap_dropped`) rather than growing the file.
    #[arg(long, default_value_t = 64u64)]
    raw_tap_budget_mb: u64,
}

#[derive(Debug, Parser)]
// No help flag: `-h` / `--help` must reach the parser and its exit 78, or
// the wrapper would read clap's help text (exit 0) as a resolved set.
#[command(disable_help_flag = true)]
struct StrategyMaskArgs {
    /// The `--strategy` value: `+`-joined member names in any order (`ai`
    /// = ai-exec + vm), or `all` alone. Hyphen-led values reach the
    /// parser (and its refusal) instead of clap's.
    #[arg(allow_hyphen_values = true)]
    strategy: String,
}

/// sysexits `EX_CONFIG`: the launchd wrapper's refusal code, which
/// `strategy-mask` shares so a refusal reads the same from either.
const EX_CONFIG: u8 = 78;

#[derive(Debug, Parser)]
struct ConfigArgs {
    /// Path to a .env file; defaults to `./.env` via dotenvy.
    #[arg(long)]
    env_file: Option<PathBuf>,
}

fn main() -> ExitCode {
    // Parse BEFORE installing tracing: the backtest arm must route
    // every log line to stderr — its stdout is the schema-1 JSON the
    // worker `json.loads`es, and one stray fmt-layer line (default
    // writer: stdout) would corrupt the frozen contract. The other
    // arms keep their historical stdout logging unchanged.
    let cli = Cli::parse();
    match cli.cmd {
        // No tracing: stdout is the wrapper's `<mask>\t<members>` line.
        Cmd::StrategyMask(args) => strategy_mask(&args),
        Cmd::Run(args) => {
            init_tracing();
            if let Some(code) = recorder_refusal(&args) {
                return code;
            }
            if let Some(code) = pine_refusal(&args.strategy, args.pine.is_some()) {
                return code;
            }
            run(args)
        }
        Cmd::PrintConfig(args) => {
            init_tracing();
            print_config(args)
        }
        Cmd::TrendReplay(args) => {
            let r = core_config::trend::load(&args.trend).map_err(|e| e.to_string()).and_then(|(file, _)| {
                let text = std::fs::read_to_string(&args.bars).map_err(|e| format!("{}: {e}", args.bars.display()))?;
                cli::trend_replay::run(&cli::trend_replay::parse(&text)?, &file, args.from, args.to)
            });
            match r {
                Ok(text) => {
                    print!("{text}");
                    ExitCode::SUCCESS
                }
                Err(reason) => {
                    eprintln!("trend-replay: {reason}");
                    ExitCode::from(1)
                }
            }
        }
        Cmd::AuditReplay(args) => {
            init_tracing();
            audit_replay(args)
        }
        Cmd::Backtest(args) => {
            init_tracing_stderr();
            backtest(args)
        }
        Cmd::Pine(args) => {
            init_tracing_stderr();
            ExitCode::from(cli::pine::main(&args))
        }
        Cmd::PineVerify(args) => {
            // stdout carries the window lines and the `8g` line only.
            init_tracing_stderr();
            ExitCode::from(cli::pine_verify::main(&args))
        }
        Cmd::XmmParity(args) => {
            init_tracing_stderr();
            xmm_parity(args)
        }
        Cmd::CaptureCatalog(args) => {
            // stderr tracing for the same reason as the backtest arm:
            // stdout carries the catalog JSON and nothing else.
            init_tracing_stderr();
            capture_catalog(args)
        }
        Cmd::AuditPnl(args) => {
            // Same stdout-purity law: JSON only on stdout.
            init_tracing_stderr();
            audit_pnl(args)
        }
        #[cfg(not(feature = "profile-recorder"))]
        Cmd::BnFees(args) => {
            // JSON lines only on stdout.
            init_tracing_stderr();
            bn_fees(&args)
        }
        #[cfg(not(feature = "profile-recorder"))]
        Cmd::ExecSmoke(args) => {
            // Same law again: one line of JSON on stdout for CI, the
            // human report on stderr.
            init_tracing_stderr();
            exec_smoke(args)
        }
        #[cfg(not(feature = "profile-recorder"))]
        Cmd::EvmTestnet(args) => {
            init_tracing_stderr();
            evm_testnet(args)
        }
        #[cfg(not(feature = "profile-recorder"))]
        Cmd::EvmLive(args) => {
            init_tracing_stderr();
            evm_live(args)
        }
        #[cfg(not(feature = "profile-recorder"))]
        Cmd::HypercallLive(args) => {
            init_tracing_stderr();
            hypercall_live(args)
        }
        #[cfg(not(feature = "profile-recorder"))]
        Cmd::XmmPreflight(args) => {
            init_tracing_stderr();
            xmm_preflight(args)
        }
        #[cfg(not(feature = "profile-recorder"))]
        Cmd::HlOutcomeProbe(args) => {
            // JSON lines only on stdout.
            init_tracing_stderr();
            hl_outcome_probe(&args)
        }
        Cmd::Pm15Check(args) => {
            match cli::pm15_boot::check(args.universe.as_deref(), args.pm15.as_deref()) {
                Ok(tell) => {
                    println!("{tell}");
                    ExitCode::SUCCESS
                }
                Err(reason) => {
                    eprintln!("pm15-check: {reason}");
                    ExitCode::from(78)
                }
            }
        }
        Cmd::PmjCheck(args) => {
            match cli::pmj_boot::check(args.universe.as_deref(), args.pmj.as_deref()) {
                Ok(tell) => {
                    println!("{tell}");
                    ExitCode::SUCCESS
                }
                Err(reason) => {
                    eprintln!("pmj-check: {reason}");
                    ExitCode::from(78)
                }
            }
        }
        #[cfg(not(feature = "profile-recorder"))]
        Cmd::PmExec(args) => {
            let r = if args.key_check {
                cli::pm15_live::key_check(TlsTransport::default_client_config())
            } else if args.miss_probe {
                cli::pm15_live::miss_probe(TlsTransport::default_client_config())
            } else {
                cli::pm15_live::self_test()
            };
            match r {
                Ok(tell) => {
                    println!("{tell}");
                    ExitCode::SUCCESS
                }
                Err(reason) => {
                    eprintln!("pm-exec: {reason}");
                    ExitCode::from(78)
                }
            }
        }
        #[cfg(not(feature = "profile-recorder"))]
        Cmd::PmjExec(args) => pmj_exec_verb(args),
        #[cfg(not(feature = "profile-recorder"))]
        Cmd::PmjDust(args) => pmj_dust_verb(args),
        #[cfg(not(feature = "profile-recorder"))]
        Cmd::Pm15PolyboltProbe(args) => pm15_polybolt_verb(args),
        // The recorder build: every verb that signs or needs an account.
        #[cfg(feature = "profile-recorder")]
        Cmd::BnFees(_)
        | Cmd::ExecSmoke(_)
        | Cmd::EvmTestnet(_)
        | Cmd::EvmLive(_)
        | Cmd::HypercallLive(_)
        | Cmd::XmmPreflight(_)
        | Cmd::HlOutcomeProbe(_)
        | Cmd::PmExec(_)
        | Cmd::PmjExec(_)
        | Cmd::PmjDust(_)
        | Cmd::Pm15PolyboltProbe(_) => {
            eprintln!("{}", cli::absent::refusal("order path at all (recorder)", "full"));
            ExitCode::from(78)
        }
        Cmd::Pm15Probe(args) => {
            // JSON lines only on stdout.
            init_tracing_stderr();
            let assets: Vec<String> = args
                .assets
                .split(',')
                .map(|a| a.trim().to_string())
                .filter(|a| !a.is_empty())
                .collect();
            match cli::pm15_probe::run(&assets, args.seconds) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("pm15-probe: {e}");
                    ExitCode::from(1)
                }
            }
        }
    }
}

#[cfg(feature = "arm-jupiter")]
fn pmj_exec_verb(args: PmjExecArgs) -> ExitCode {
    // `HOME`, read once (PMJ J17: `~/multivenue`; empty is unset).
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
    let r = if args.key_check {
        cli::pmj_exec::key_check(
            TlsTransport::default_client_config(),
            args.pmj.as_deref(),
            args.cap_day_usd_1e6,
            args.exec.as_deref(),
            home.as_deref(),
        )
        .map_err(|e| (e.exit_code(), e.to_string()))
    } else if args.dust_probe {
        cli::pmj_exec::dust_probe(args.exec.as_deref(), home.as_deref())
            .map_err(|e| (cli::pmj_exec::EXIT_REFUSED, e))
    } else {
        cli::pmj_exec::self_test().map_err(|e| (cli::pmj_exec::EXIT_REFUSED, e))
    };
    match r {
        Ok(tell) => {
            println!("{tell}");
            ExitCode::SUCCESS
        }
        Err((code, reason)) => {
            eprintln!("pmj-exec: {reason}");
            ExitCode::from(code)
        }
    }
}

/// Built without `arm-jupiter`: the verb refuses.
#[cfg(not(feature = "arm-jupiter"))]
fn pmj_exec_verb(_args: PmjExecArgs) -> ExitCode {
    not_in_build("Jupiter order arm", "arm-jupiter")
}

#[cfg(feature = "arm-jupiter")]
fn pmj_dust_verb(args: PmjDustArgs) -> ExitCode {
    let a = cli::pmj_dust::DustArgs {
        battery: args.battery.clone(),
        orders: args.orders,
        path: args.path.clone(),
        dry_run: args.dry_run,
        seed: args.seed,
        pmj: args.pmj.clone(),
    };
    match cli::pmj_dust::run(&a, TlsTransport::default_client_config()) {
        Ok(tell) => {
            println!("{tell}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("pmj-dust: {e}");
            ExitCode::from(e.exit_code())
        }
    }
}

/// Built without `arm-jupiter`: the verb refuses.
#[cfg(not(feature = "arm-jupiter"))]
fn pmj_dust_verb(_args: PmjDustArgs) -> ExitCode {
    not_in_build("Jupiter order arm", "arm-jupiter")
}

#[cfg(feature = "arm-polymarket")]
fn pm15_polybolt_verb(args: Pm15ProbeArgs) -> ExitCode {
    // JSON lines only on stdout.
    init_tracing_stderr();
    let assets: Vec<String> = args
        .assets
        .split(',')
        .map(|a| a.trim().to_string())
        .filter(|a| !a.is_empty())
        .collect();
    match cli::pm15_polybolt::run(&assets, args.seconds) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("pm15-polybolt-probe: {e}");
            ExitCode::from(78)
        }
    }
}

/// Built without `arm-polymarket`: the verb refuses.
#[cfg(not(feature = "arm-polymarket"))]
fn pm15_polybolt_verb(_args: Pm15ProbeArgs) -> ExitCode {
    not_in_build("Polymarket order arm", "arm-polymarket")
}

/// `exec-smoke --binance-probe <which>`.
#[cfg(feature = "arm-binance")]
fn exec_binance_probe(which: &str, args: &ExecSmokeArgs) -> ExitCode {
    // A SIGINT/SIGTERM stops the probes and still runs their end (the
    // probe's orders cancelled, the account read; spot's places none).
    if let Err(e) = cli::sigint::install_sigint_handler() {
        error!("exec-smoke --binance-probe: the signal handler: {e}");
        return ExitCode::from(1);
    }
    let tls = TlsTransport::default_client_config();
    let code = match which {
        "spot" => cli::bn_probe::run_spot(tls),
        "options" => cli::bn_probe::run_options(tls),
        "equity" => cli::bn_probe::run_equity(tls, args.bn_stream_confirm),
        _ => cli::bn_probe::run(tls),
    };
    ExitCode::from(code)
}

/// Built without `arm-binance`: the verb refuses.
#[cfg(not(feature = "arm-binance"))]
fn exec_binance_probe(_which: &str, _args: &ExecSmokeArgs) -> ExitCode {
    not_in_build("Binance order arm", "arm-binance")
}

/// Build profiles: an operator verb whose order arm is not in this binary.
/// Exit 78, the refusal code of every arming check.
#[cfg(any(
    not(feature = "arm-binance"),
    not(feature = "arm-hypercall"),
    not(feature = "arm-hyperevm"),
    not(feature = "arm-jupiter"),
    not(feature = "arm-polymarket")
))]
fn not_in_build(arm: &str, feature: &str) -> ExitCode {
    eprintln!("{}", cli::absent::refusal(arm, feature));
    ExitCode::from(78)
}

/// PVM impl-08 (F19 both ways, risk-policy "PVM — slot 8, paper only"):
/// slot 8 (pine) is configured only from T19's `--pine <manifest>`, and the
/// set arm would otherwise DROP it silently (`engine_loop_set_full` boots
/// `requested & configured`, so `ai+pine` would boot as `ai`). So a
/// `--strategy` naming `pine` without `--pine`, `--pine` without `pine` in
/// the mask, and `--pine` beside a legacy standalone arm (`ev`,
/// `rule-tree`) are refused in the `Cmd::Run` arm, before `run` is entered —
/// before the config load, the ingress threads, the exec artifact and every
/// live or gateway arm — so there is nothing started to join.
/// `Some(exit 1)` when refused.
fn pine_refusal(strategy: &str, pine: bool) -> Option<ExitCode> {
    // Risk review r15 (pin:08-run-legacy-strategy-refused): `--pine` beside a `--strategy` the
    // set parser refuses (`ev`, `rule-tree`, a typo) refuses too — `check_run`, not `.ok()?`.
    match cli::pine_boot::check_run(strategy, pine) {
        Ok(()) => None,
        Err(reason) => {
            error!("{reason}");
            Some(ExitCode::from(1))
        }
    }
}

/// S16-1c: `strategy-mask` — `strategy_set::parse_strategy` for the
/// launchd wrapper (the `Cmd` variant's docs).
fn strategy_mask(args: &StrategyMaskArgs) -> ExitCode {
    // The recorder build knows one name; the full grammar refuses it, so
    // the wrapper tells the two builds apart by this line alone.
    if cli::recorder::BUILD {
        return match cli::recorder::check_flags(&args.strategy, &[]) {
            Ok(()) => {
                println!("0\t{}", cli::recorder::STRATEGY);
                ExitCode::SUCCESS
            }
            Err(reason) => {
                eprintln!("strategy-mask: {reason}");
                ExitCode::from(78)
            }
        };
    }
    match strategy_set::parse_strategy(&args.strategy) {
        Ok(mask) => {
            println!("{mask}\t{}", strategy_set::MaskNames(mask));
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("strategy-mask: refusing `{}`: {e}", args.strategy);
            ExitCode::from(EX_CONFIG)
        }
    }
}

/// BIN15 H90 L4: `hl-outcome-probe` — the statement checked, `--confirm`
/// enforced for a mainnet send, then `cli::hl_outcome_probe::run`.
fn hl_outcome_probe(args: &HlOutcomeProbeArgs) -> ExitCode {
    use cli::hl_outcome_probe::{run, ProbeSpec, EXIT_REFUSED};
    let scope = match args.network {
        ProbeNet::Mainnet => exec_hyperliquid::Scope::Live,
        ProbeNet::Testnet => exec_hyperliquid::Scope::Testnet,
    };
    let cfg = match exec_hyperliquid::HlConfig::from_env(scope) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("hl-outcome-probe: the {scope:?} configuration: {e:?}");
            return ExitCode::from(EXIT_REFUSED);
        }
    };
    let offsets_s = match ProbeSpec::parse_offsets(&args.offsets) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("hl-outcome-probe: {e}");
            return ExitCode::from(EXIT_REFUSED);
        }
    };
    let mut spec = ProbeSpec {
        offsets_s,
        max_orders: args.max_orders,
        instances: args.instances,
        dry_run: args.dry_run,
    };
    if let Err(e) = spec.validate() {
        eprintln!("hl-outcome-probe: {e}");
        return ExitCode::from(EXIT_REFUSED);
    }
    if !cfg.is_testnet() && !spec.dry_run && !args.confirm {
        eprintln!(
            "hl-outcome-probe: a MAINNET send ({}) needs --confirm (or --dry-run to read only)",
            cfg.host
        );
        return ExitCode::from(EXIT_REFUSED);
    }
    ExitCode::from(run(&cfg, TlsTransport::default_client_config(), &spec))
}

/// XMM XH5e: a `--strategy` the boot accepts (`strategy_set::parse_strategy`)
/// whose mask boots the xmm member — the boot's own test (`xmm_wanted`).
fn holds_xmm(strategy: &str) -> bool {
    strategy_set::parse_strategy(strategy).is_ok_and(cli::xmm_boot::xmm_wanted)
}

/// XMM XH5e: `xmm-preflight` — slot 6's boot checks, nothing sent: the
/// environment as `run` loads it (`.env` under the process's own), a
/// `--strategy` the boot accepts with xmm in it, then
/// `cli::xmm_preflight::preflight`.
fn xmm_preflight(args: XmmPreflightArgs) -> ExitCode {
    let cfg = match Config::load(args.env_file.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("xmm-preflight: REFUSED — the config does not load: {e:?}");
            return ExitCode::from(1);
        }
    };
    if !holds_xmm(&args.strategy) {
        eprintln!(
            "xmm-preflight: REFUSED — --strategy {} is not a bootable set holding xmm",
            args.strategy
        );
        return ExitCode::from(1);
    }
    match cli::xmm_preflight::preflight(
        &args.exec,
        &args.arm_live,
        args.xmm.as_deref(),
        &cfg.hyperliquid_ws_host,
    ) {
        Ok(report) => {
            print!("{report}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("xmm-preflight: REFUSED — {e}");
            ExitCode::from(1)
        }
    }
}

/// HC9: the `hypercall-live` verbs (`exec_hypercall::smoke`). Exit 0
/// PASS, 1 FAIL, 2 refused (no `--confirm`, or a configuration that
/// does not build).
#[cfg(feature = "arm-hypercall")]
fn hypercall_live(args: HypercallLiveArgs) -> ExitCode {
    use exec_hypercall::smoke;
    let cfg = match exec_hypercall::HcExecConfig::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("hypercall-live: {e}");
            return ExitCode::from(2);
        }
    };
    println!(
        "hypercall-live: wallet {} · signer {} ({}) · host {}",
        exec_hypercall::config::hex20(cfg.wallet()),
        exec_hypercall::config::hex20(cfg.signer()),
        if cfg.owner_signs() {
            "the owner's own key"
        } else {
            "an agent — the owner must have approved it"
        },
        cfg.rest_host()
    );
    let (Some(px), Some(qty)) = (
        exec_hypercall::num::scan_1e6_exact(args.price.as_bytes()),
        exec_hypercall::num::scan_1e6_exact(args.size.as_bytes()),
    ) else {
        eprintln!("hypercall-live: --price and --size are plain decimals");
        return ExitCode::from(2);
    };
    let mut table = exec_hypercall::HcInstruments::new();
    if let Some(sym) = args.symbol.as_deref() {
        let id = core_types::make_symbol_id(
            core_types::VenueId::Hypercall,
            core_config::universe::OPT_ORDINAL_BASE + 1,
        );
        if let Err(e) = table.insert(id, sym.as_bytes()) {
            eprintln!("hypercall-live: --symbol {sym:?} refused: {e:?}");
            return ExitCode::from(2);
        }
    } else if matches!(args.verb, HcVerb::Simulate | HcVerb::Dust) {
        eprintln!("hypercall-live: this verb needs --symbol");
        return ExitCode::from(2);
    }
    let mut arm = match exec_hypercall::HcExchange::new(
        &cfg,
        TlsTransport::default_client_config(),
        table,
        exec_hypercall::HC_SLOT,
        443,
    ) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("hypercall-live: {e}");
            return ExitCode::from(2);
        }
    };
    let mut out = std::io::stdout();
    let v = match args.verb {
        HcVerb::Status => smoke::status(&mut arm, &mut out),
        HcVerb::Simulate => smoke::simulate(&mut arm, px, qty, &mut out),
        HcVerb::Recon => smoke::recon(&mut arm, &mut out),
        HcVerb::Dust => smoke::dust(&mut arm, px, qty, args.confirm, &mut out),
        HcVerb::CancelAll => smoke::cancel_all(&mut arm, args.confirm, &mut out),
    };
    println!("hypercall-live: counters {:?}", arm.counters());
    ExitCode::from(v.code())
}

/// Built without `arm-hypercall`: the verb refuses.
#[cfg(not(feature = "arm-hypercall"))]
fn hypercall_live(_args: HypercallLiveArgs) -> ExitCode {
    not_in_build("Hypercall order arm", "arm-hypercall")
}

/// HYPARB L1: the `evm-live` verbs. Exit 0 only when the verb did what
/// it says (`status`: every check held; `swap`: mined without a revert).
#[cfg(feature = "arm-hyperevm")]
fn evm_live(args: EvmLiveArgs) -> ExitCode {
    use cli::evm_live as el;
    let net = match args.network {
        LiveNetArg::Mainnet => el::LiveNet::Mainnet,
        LiveNetArg::Testnet => el::LiveNet::Testnet,
    };
    let write = args.verb != LiveVerb::Status;
    // O-HL1: a mainnet write's authority is the operator's --confirm.
    let auth = if write && net == el::LiveNet::Mainnet {
        match exec_hyperevm::MainnetAuthority::operator_verb(args.confirm) {
            Ok(a) => Some(a),
            Err(e) => {
                eprintln!("evm-live: {e}");
                return ExitCode::from(2);
            }
        }
    } else {
        None
    };
    let path = match args.hyparb.clone() {
        Some(p) => p,
        None => match core_config::hyparb::default_hyparb_path() {
            Ok(p) => PathBuf::from(p),
            Err(e) => {
                eprintln!("evm-live: {e}");
                return ExitCode::from(2);
            }
        },
    };
    let (file, target) = match core_config::hyparb::load(&path)
        .map_err(|e| e.to_string())
        .and_then(|(f, _)| el::Target::from_file(&f, net).map(|t| (f, t)))
    {
        Ok(ft) => ft,
        Err(e) => {
            eprintln!("evm-live: {}: {e}", path.display());
            return ExitCode::from(2);
        }
    };
    let mut tokens = Vec::with_capacity(args.token.len());
    let mut i = 0usize;
    while i < args.token.len() {
        match cli::evm_testnet::parse_addr(&args.token[i]) {
            Ok(a) => tokens.push(a),
            Err(e) => {
                eprintln!("evm-live: --token {e}");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }
    let tls = TlsTransport::default_client_config();
    let a = auth.as_ref();
    let out = match args.verb {
        LiveVerb::Status => el::verb_status(&target, &tokens, tls),
        LiveVerb::Deploy => el::verb_deploy(&target, a, tls).map(|r| (r, true)),
        LiveVerb::Wrap => match args.amount_wei {
            Some(w) => el::verb_wrap(&target, a, w, tls).map(|r| (r, true)),
            None => Err("wrap needs --amount-wei".to_owned()),
        },
        LiveVerb::Swap => match (
            args.pool.as_deref().map(cli::evm_testnet::parse_addr),
            args.zero_for_one,
            args.amount_raw,
            args.min_out_raw,
        ) {
            (Some(Ok(pool)), Some(z), Some(amt), Some(min)) => {
                el::verb_swap(&target, a, pool, z, amt, min, tls)
            }
            (Some(Err(e)), ..) => Err(format!("--pool {e}")),
            _ => Err(
                "swap needs --pool, --zero-for-one, --amount-raw and --min-out-raw".to_owned(),
            ),
        },
        LiveVerb::Sweep => match (tokens.as_slice(), args.amount_raw) {
            ([tok], Some(amt)) => el::verb_sweep(&target, a, *tok, amt, tls).map(|r| (r, true)),
            _ => Err("sweep needs exactly one --token and --amount-raw".to_owned()),
        },
        LiveVerb::ArmSmoke => {
            let interlock = match args.exec.as_deref() {
                None => Ok(String::new()),
                Some(x) => match cli::exec_boot::resolve(Some(x), args.arm_live.as_deref()) {
                    Ok(Some(eb)) if eb.hyparb_live() => Ok(format!(
                        "interlock: {} + --arm-live {} arms slot 0 — OK\n",
                        x.display(),
                        args.arm_live.as_deref().unwrap_or("")
                    )),
                    Ok(_) => Err(format!(
                        "{} with --arm-live {:?} does not arm slot 0",
                        x.display(),
                        args.arm_live
                    )),
                    Err(e) => Err(format!("{}: {e}", x.display())),
                },
            };
            let pool = args.pool.as_deref().map(cli::evm_testnet::parse_addr).transpose();
            match (interlock, pool) {
                (Err(e), _) => Err(e),
                (_, Err(e)) => Err(format!("--pool {e}")),
                (Ok(head), Ok(p)) => cli::hyparb_rehearsal::verb_arm_smoke(
                    &target,
                    &file,
                    a,
                    &args.coin,
                    p,
                    args.no_trade,
                    args.gateway,
                    tls,
                )
                .map(|(r, ok)| (head + &r, ok)),
            }
        }
    };
    match out {
        Ok((report, ok)) => {
            print!("{report}");
            if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        Err(e) => {
            eprintln!("evm-live: {e}");
            ExitCode::from(1)
        }
    }
}

/// Built without `arm-hyperevm`: the verb refuses.
#[cfg(not(feature = "arm-hyperevm"))]
fn evm_live(_args: EvmLiveArgs) -> ExitCode {
    not_in_build("HyperEVM swap arm", "arm-hyperevm")
}

/// HYPARB H8: the `evm-testnet` verbs. Exit 0 only when the verb did
/// what it says (the battery: only when DONE(H8) held).
#[cfg(feature = "arm-hyperevm")]
fn evm_testnet(args: EvmTestnetArgs) -> ExitCode {
    use cli::evm_testnet as et;
    let path = match args.hyparb.clone() {
        Some(p) => p,
        None => match core_config::hyparb::default_hyparb_path() {
            Ok(p) => PathBuf::from(p),
            Err(e) => {
                eprintln!("evm-testnet: {e}");
                return ExitCode::from(2);
            }
        },
    };
    let file = match core_config::hyparb::load(&path) {
        Ok((f, _)) => f,
        Err(e) => {
            eprintln!("evm-testnet: {e}");
            return ExitCode::from(2);
        }
    };
    let Some(t) = file.testnet.as_ref() else {
        eprintln!("evm-testnet: {} has no [testnet] block", path.display());
        return ExitCode::from(2);
    };
    let tls = TlsTransport::default_client_config();
    let out = match args.verb {
        EvmVerb::Status => et::verb_status(t, tls).map(|r| (r, true)),
        EvmVerb::Fund => match args.amount_wei {
            Some(a) => et::verb_fund(t, a, tls).map(|r| (r, true)),
            None => Err("fund needs --amount-wei".to_owned()),
        },
        EvmVerb::Deploy => et::verb_deploy(t, tls).map(|r| (r, true)),
        EvmVerb::Mint => match (args.token.as_deref(), args.amount_raw) {
            (Some(tok), Some(a)) => et::verb_mint(t, tok, a, tls).map(|r| (r, true)),
            _ => Err("mint needs --token and --amount-raw".to_owned()),
        },
        EvmVerb::Battery => et::verb_battery(t, tls),
        EvmVerb::ShadowSmoke => {
            let read_url = args.read_url.clone().unwrap_or_else(|| {
                let host = std::env::var("HYPEREVM_WS_HOST")
                    .unwrap_or_else(|_| "rpc.purroofgroup.com".to_owned());
                format!("https://{host}/")
            });
            et::verb_shadow_smoke(t, file.gas_p99_usd_1e6, &read_url, args.decisions, tls)
        }
    };
    match out {
        Ok((report, ok)) => {
            print!("{report}");
            if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        Err(e) => {
            eprintln!("evm-testnet: {e}");
            ExitCode::from(1)
        }
    }
}

/// Built without `arm-hyperevm`: the verb refuses.
#[cfg(not(feature = "arm-hyperevm"))]
fn evm_testnet(_args: EvmTestnetArgs) -> ExitCode {
    not_in_build("HyperEVM swap arm", "arm-hyperevm")
}

/// BX13: Stocks is mainnet by nature — the reach flag is the R0 battery's;
/// beside equity it would be read as nothing: refused, with why.
#[cfg(any(test, feature = "arm-binance"))]
fn equity_reach_refused(args: &ExecSmokeArgs) -> Option<&'static str> {
    args.bn_mainnet.then_some(
        "exec-smoke --binance equity: --bn-mainnet is the R0 battery's (um, cm, spot, options); the Stocks battery is MAINNET by nature",
    )
}

/// BX7b: the Binance Demo battery (`exec-smoke --binance … --lifecycle`);
/// BX10: `--binance equity`, the Binance Stocks battery on MAINNET.
#[cfg(feature = "arm-binance")]
fn exec_binance_battery(products: &str, args: &ExecSmokeArgs) -> ExitCode {
    if products.trim() == "equity" {
        if let Some(why) = equity_reach_refused(args) {
            error!("{why}");
            return ExitCode::from(1);
        }
        let spec = cli::bn_equity_battery::EquitySpec {
            symbol: args.bn_eq_symbol.to_ascii_uppercase(),
            session: args.bn_eq_session.clone().unwrap_or_default(),
            tokenize: args.bn_eq_tokenize,
            quote: args.bn_eq_quote.clone().unwrap_or_default(),
            ttl_ms: args.bn_eq_ttl_ms,
            usd: args.bn_usd,
            rest_bps: args.bn_rest_bps,
            cross_bps: args.bn_cross_bps,
            confirm: args.bn_confirm_mainnet,
        };
        info!(?spec, "exec-smoke: BX10 — the Binance Stocks battery (MAINNET)");
        // SIGINT/SIGTERM end it through its end — the sweep and the read.
        if let Err(e) = cli::sigint::install_sigint_handler() {
            error!("exec-smoke --binance equity: the signal handler: {e}");
            return ExitCode::from(1);
        }
        return ExitCode::from(cli::bn_equity_battery::run(&spec, TlsTransport::default_client_config()));
    }
    let (um, cm, spot, options) = match cli::bn_battery::parse_products(products) {
        Ok(p) => p,
        Err(e) => {
            error!("exec-smoke --binance: {e}");
            return ExitCode::from(1);
        }
    };
    let spec = cli::bn_battery::BatterySpec {
        um,
        cm,
        spot,
        options,
        rest: args.bn_rest,
        hmac: args.bn_hmac,
        um_symbol: args.bn_um_symbol.clone(),
        cm_symbol: args.bn_cm_symbol.clone(),
        spot_symbol: args.bn_spot_symbol.clone(),
        adopt_usd: args.bn_adopt_usd.unwrap_or(if args.bn_mainnet { 0 } else { cli::bn_battery::DEFAULT_ADOPT_USD }),
        cycles: args.bn_cycles,
        fill_pairs: args.bn_fill_pairs,
        usd: args.bn_usd,
        rest_bps: args.bn_rest_bps,
        cross_bps: args.bn_cross_bps,
        ttl_ms: args.bn_ttl_ms,
        rotate_s: args.bn_rotate_s,
        drill: match args.bn_drill.as_deref() {
            None => None,
            Some("gap") => Some(cli::bn_battery::Drill::Gap),
            Some("flatten") => Some(cli::bn_battery::Drill::Flatten),
            Some(other) => {
                error!("exec-smoke --bn-drill: `{other}` is not a drill (gap, flatten)");
                return ExitCode::from(1);
            }
        },
        mainnet: args.bn_mainnet,
        confirm: args.bn_confirm_mainnet,
    };
    if spec.mainnet {
        info!(?spec, "exec-smoke: BX13 — the R0 ramp battery (MAINNET)");
    } else {
        info!(?spec, "exec-smoke: BX7b — the Binance Demo battery");
    }
    // SIGINT/SIGTERM end the battery through its end — the cancel-all, the
    // closes and the flat read — never mid-run with orders left.
    if let Err(e) = cli::sigint::install_sigint_handler() {
        error!("exec-smoke --binance: the signal handler: {e}");
        return ExitCode::from(1);
    }
    ExitCode::from(cli::bn_battery::run(&spec, TlsTransport::default_client_config()))
}

/// Built without `arm-binance`: the verb refuses.
#[cfg(not(feature = "arm-binance"))]
fn exec_binance_battery(_products: &str, _args: &ExecSmokeArgs) -> ExitCode {
    not_in_build("Binance order arm", "arm-binance")
}

/// BX11: the Binance account tools (`--binance-setup`, `--binance-flatten`).
#[cfg(feature = "arm-binance")]
fn exec_binance_ops(product: &str, args: &ExecSmokeArgs) -> ExitCode {
    let product = match product {
        "um" => exec_binance::inst::PRODUCT_USDM,
        "cm" => exec_binance::inst::PRODUCT_COINM,
        other => {
            error!("exec-smoke: `{other}` is not a product (um, cm)");
            return ExitCode::from(1);
        }
    };
    let spec = cli::bn_ops::OpsSpec {
        reach: if args.bn_network == "mainnet" { cli::bn_ops::Reach::Mainnet } else { cli::bn_ops::Reach::Demo },
        confirm: args.confirm,
        hmac: args.bn_ops_hmac,
        product,
        symbols: args.bn_symbol.clone(),
        leverage: args.bn_leverage,
        cap: args.bn_leverage_cap,
        sign_tradfi: args.bn_sign_tradfi,
        reassert: args.bn_reassert,
        cancel_first: args.bn_cancel_first,
        close_bps: args.bn_close_bps,
    };
    info!(?spec, "exec-smoke: BX11 — the Binance account tool");
    let tls = TlsTransport::default_client_config();
    let code = if args.binance_setup.is_some() { cli::bn_ops::setup(&spec, tls) } else { cli::bn_ops::flatten(&spec, tls) };
    ExitCode::from(code)
}

/// Built without `arm-binance`: the verb refuses.
#[cfg(not(feature = "arm-binance"))]
fn exec_binance_ops(_product: &str, _args: &ExecSmokeArgs) -> ExitCode {
    not_in_build("Binance order arm", "arm-binance")
}

/// E3 arm: the TESTNET-ONLY signature gate.
///
/// Exit codes are `exec_hyperliquid::EXIT_*` and `scripts/exec-smoke.sh`
/// branches on them. Any non-zero code refuses an armed restart — a
/// relinked binary that cannot sign a testnet order must never be
/// allowed to sign a mainnet one.
///
/// It reads the process environment and never opens `.env` itself:
/// the wrapper sources it. Code that opened the operator's secrets
/// file would be one refactor away from logging it.
fn exec_smoke(args: ExecSmokeArgs) -> ExitCode {
    use exec_hyperliquid::{HlConfig, Scope};

    // BX7b: the Binance Demo tools read their own variables and need none
    // of Hyperliquid's phases; BX11: nor do the account tools.
    if let Some(product) = args.binance_setup.as_deref().or(args.binance_flatten.as_deref()) {
        return exec_binance_ops(product, &args);
    }
    if let Some(which) = args.binance_probe.as_deref() {
        return exec_binance_probe(which, &args);
    }
    if let Some(products) = args.binance.as_deref() {
        return exec_binance_battery(products, &args);
    }

    // The offline half needs nothing: not a key, not a host, not a
    // socket. Do it before anything can fail for a reason that has
    // nothing to do with this binary's signing.
    if args.offline {
        // T27: `--perp-probe --offline` adds the probe's own self-test (a
        // scripted venue: nothing sent, nothing written).
        if args.perp_probe {
            if let Err(e) = cli::hl_perp_probe::self_test() {
                error!("exec-smoke --perp-probe: the probe's OFFLINE SELF-TEST FAILED: {e}");
                return ExitCode::from(exec_hyperliquid::EXIT_SELFTEST as u8);
            }
            info!("exec-smoke --perp-probe: the probe's offline self-test passed");
        }
        return match exec_hyperliquid::smoke::self_test_only() {
            Ok(r) => {
                println!(
                    "{{\"selftest_rows\":{},\"selftest_encoders\":{},\"passed\":true}}",
                    r.rows, r.encoders
                );
                info!(
                    rows = r.rows,
                    encoders = r.encoders,
                    "exec-smoke: OFFLINE SELF-TEST PASSED — this binary reproduces the venue \
                     SDK's bytes for every action type"
                );
                ExitCode::SUCCESS
            }
            Err(e) => {
                error!("{e}");
                ExitCode::from(e.code() as u8)
            }
        };
    }

    // Validate phase C's arguments BEFORE any network work. An
    // operator who forgot --px should learn that now, not after two
    // venue round-trips have already run.
    if args.lifecycle
        && !args.hl_perp
        && !args.hl_outcome
        && (args.px.is_none() || args.px2.is_none() || args.sz.is_none())
    {
        error!("exec-smoke: --lifecycle needs --px, --px2 and --sz (all 1e8-scaled)");
        eprintln!(
            "exec-smoke: e.g. --lifecycle --asset 100032530 --px 1000000 --px2 2000000 --sz 1000000000\n\
             exec-smoke: (0.01 -> 0.02, size 10). Post-only, so a price that would cross is \
             refused by the venue rather than filled — but choose one that rests."
        );
        return ExitCode::from(exec_hyperliquid::EXIT_FAILED as u8);
    }

    if args.fill && (args.fill_px.is_none() || args.fill_sz.is_none()) {
        error!("exec-smoke: --fill needs --fill-px and --fill-sz (both 1e8-scaled)");
        eprintln!(
            "exec-smoke: e.g. --fill --asset 100102180 --fill-px 99000000 --fill-sz 100000000\n\
             exec-smoke: (cross at 0.99, size 1). This TRADES — the price must cross the book."
        );
        return ExitCode::from(exec_hyperliquid::EXIT_FAILED as u8);
    }

    // A dry run reaches no venue and needs no credentials, so it
    // happens before anything that could fail for an unrelated reason.
    if args.dry_run && args.fill {
        let spec = exec_hyperliquid::lifecycle::FillSpec {
            asset: args.asset,
            px_1e8: args.fill_px.unwrap_or(0),
            sz_1e8: args.fill_sz.unwrap_or(0),
            is_buy: !args.sell,
            strategy_id: args.fill_slot,
            client_oid: args.fill_cloid,
            repeat: args.fill_repeat,
        };
        return match exec_hyperliquid::lifecycle::preview_fill(spec) {
            Ok(p) => {
                eprintln!(
                    "exec-smoke DRY RUN (phase D) — nothing was sent.\n\
                     \x20 asset {asset}\n\
                     \x20 {side} {sz} @ {px}  =  {notional} USDC per order\n\
                     \x20 x{repeat} orders  =  {batch} USDC total\n\
                     \x20 IoC: this is MEANT TO TRADE, and an IoC is not meant to rest \
                     — so there is nothing to cancel afterwards. Check the totals above \
                     before running it for real\n\
                     \x20 cloids {cloid} .. {last} — look for these in userFills",
                    asset = args.asset,
                    side = if args.sell { "SELL" } else { "BUY" },
                    sz = p.sz,
                    px = p.px,
                    notional = p.notional,
                    repeat = p.repeat,
                    batch = p.batch_notional,
                    cloid = p.cloid,
                    last = p.last_cloid,
                );
                println!("{}", p.place);
                ExitCode::SUCCESS
            }
            Err(e) => {
                error!("{e}");
                ExitCode::from(exec_hyperliquid::EXIT_FAILED as u8)
            }
        };
    }
    if args.dry_run {
        let spec = exec_hyperliquid::LifecycleSpec {
            asset: args.asset,
            px_1e8: args.px.unwrap_or(0),
            px2_1e8: args.px2.unwrap_or(0),
            sz_1e8: args.sz.unwrap_or(0),
            is_buy: !args.sell,
        };
        return match exec_hyperliquid::lifecycle::preview(spec) {
            Ok(p) => {
                eprintln!(
                    "exec-smoke DRY RUN — nothing was sent.\n\
                     \x20 asset {asset}\n\
                     \x20 {side} {sz} @ {px}, then modified to {px2}\n\
                     \x20 post-only (ALO): a price that would cross is REFUSED by the venue, \
                     not filled\n\
                     \x20 the cancel goes by CLOID, so a modify issuing a new oid cannot strand it",
                    asset = args.asset,
                    side = if args.sell { "SELL" } else { "BUY" },
                    sz = p.sz,
                    px = p.px,
                    px2 = p.px2,
                );
                println!("{}", p.place);
                println!("{}", p.modify);
                println!("{}", p.cancel);
                ExitCode::SUCCESS
            }
            Err(e) => {
                error!("{e}");
                ExitCode::from(exec_hyperliquid::EXIT_FAILED as u8)
            }
        };
    }

    let scope = Scope::Testnet;
    if let Some(secs) = args.watch {
        return exec_watch(scope, secs);
    }
    // Beside `--watch`, and before the A/B probe on purpose: this
    // phase signs nothing, so requiring a signature probe to run it
    // would be ceremony rather than a guard.
    if args.recon {
        return exec_recon(scope, args.recon_secs);
    }
    let cfg = match HlConfig::from_env(scope) {
        Ok(c) => c,
        Err(e) => {
            error!("exec-smoke: {e}");
            eprintln!(
                "exec-smoke: this gate reads its OWN variables, disjoint from the live arm's:\n\
                 \x20 {key}   (required) the TESTNET agent/API wallet private key\n\
                 \x20 {addr}  (required) the TESTNET master account address\n\
                 \x20 {host}  (optional, defaults to the testnet host)\n\
                 \x20 {src}   (optional, defaults to \"b\")",
                key = scope.agent_key_var(),
                addr = scope.master_addr_var(),
                host = scope.host_var(),
                src = scope.source_var(),
            );
            return ExitCode::from(exec_hyperliquid::EXIT_FAILED as u8);
        }
    };
    // Debug redacts the key and shows the derived agent address —
    // which is the thing to check against the venue's API page.
    info!(?cfg, "exec-smoke: testnet configuration");

    let tls = TlsTransport::default_client_config();
    match exec_hyperliquid::smoke::run(&cfg, tls, args.asset) {
        Ok(report) => {
            println!("{}", report.to_json());
            if !report.passed() {
                error!("exec-smoke: report did not pass; refusing");
                return ExitCode::from(exec_hyperliquid::EXIT_FAILED as u8);
            }
            info!(
                host = %report.host,
                agent = %report.agent,
                selftest_rows = report.selftest_rows,
                rejected_with = %report.corruption_message,
                "exec-smoke: PASSED — the venue verified this binary's signature and rejected a \
                 corrupted one"
            );
            if args.perp_probe {
                return exec_perp_probe(&cfg, &args);
            }
            if args.lifecycle && args.hl_perp {
                return exec_hl_perp(&cfg, &args);
            }
            if args.lifecycle && args.hl_outcome {
                return exec_hl_outcome(&cfg, &args);
            }
            if args.lifecycle {
                return exec_lifecycle(&cfg, &args);
            }
            if args.fill {
                return exec_fill(&cfg, &args);
            }
            if args.requote {
                return exec_requote(&cfg, &args);
            }
            if args.sweep {
                return exec_sweep(&cfg, &args);
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            error!("{e}");
            ExitCode::from(e.code() as u8)
        }
    }
}

/// Watch the user-event stream. Read-only; places nothing.
fn exec_recon(scope: exec_hyperliquid::Scope, secs: u64) -> ExitCode {
    let cfg = match exec_hyperliquid::HlConfig::from_env(scope) {
        Ok(c) => c,
        Err(e) => {
            error!("exec-smoke: {e}");
            return ExitCode::from(exec_hyperliquid::EXIT_FAILED as u8);
        }
    };
    info!(
        host = %cfg.host,
        secs,
        "exec-recon: PHASE E — reading userFills + spotClearinghouseState. Places nothing."
    );
    let tls = TlsTransport::default_client_config();
    let wait = std::time::Duration::from_secs(secs);
    match exec_hyperliquid::lifecycle::run_recon(&cfg, tls, wait) {
        Ok(r) => {
            let l = r.ledger;
            println!(
                "{{\"rows\":{},\"ours\":{},\"foreign\":{},\"settlements\":{},\
                 \"settlements_unowned\":{},\"legs\":{},\"refused\":{},\"balances\":{},\
                 \"drift_legs\":{},\"legs_nonzero\":{},\"venue_legs_unreconciled\":{},\
                 \"worst_qty_1e6\":{},\"worst_usd_1e6\":{},\
                 \"agreed\":{}}}",
                l.rows,
                l.ours,
                l.foreign,
                l.settlements,
                l.settlements_unowned,
                l.legs,
                l.refused,
                r.balances,
                r.drift_legs,
                r.legs_nonzero,
                r.venue_legs_unreconciled,
                r.worst_qty_1e6,
                r.worst_usd_1e6,
                r.agreed(),
            );
            if l.refused > 0 {
                error!(
                    refused = l.refused,
                    "exec-recon: rows the ledger could not place. A reconciliation missing \
                     rows agrees by having less to disagree with — this is NOT a pass."
                );
                return ExitCode::from(exec_hyperliquid::EXIT_LIFECYCLE as u8);
            }
            // Distinguishable from a real disagreement on purpose. Both
            // exit nonzero, but "the ledger and the venue differ" and
            // "there was no ledger" need different things done about
            // them, and folding them into one message is how the second
            // gets read as the first.
            if l.ours == 0 {
                error!(
                    rows = l.rows,
                    foreign = l.foreign,
                    settlements = l.settlements,
                    "exec-recon: the snapshot carried NO fills of ours. Nothing was compared, \
                     so this is not a pass — check HYPERLIQUID_TESTNET_MASTER_ADDR, or that \
                     this account has traded at all."
                );
                return ExitCode::from(exec_hyperliquid::EXIT_LIFECYCLE as u8);
            }
            // A run that agreed on every leg it LOOKED AT, while the
            // venue holds a leg it never looked at, has not reconciled
            // the account. Its own message, because "the ledger and
            // the venue differ" and "this run did not cover everything
            // the account holds" need different things done about them.
            if r.venue_legs_unreconciled > 0 {
                error!(
                    venue_legs_unreconciled = r.venue_legs_unreconciled,
                    legs = l.legs,
                    balances = r.balances,
                    "exec-recon: the venue holds outcome legs this run NEVER COMPARED. Phase E \
                     reaches only the intersection of the userFills snapshot window and our own \
                     fills, so a position whose trades aged out of that window reads as \
                     agreement by absence. This is not a pass."
                );
                return ExitCode::from(exec_hyperliquid::EXIT_LIFECYCLE as u8);
            }
            if !r.agreed() {
                error!(
                    legs = l.legs,
                    drift_legs = r.drift_legs,
                    worst_qty_1e6 = r.worst_qty_1e6,
                    worst_usd_1e6 = r.worst_usd_1e6,
                    "exec-recon: the venue and this arm's ledger DISAGREE. That is a lost \
                     fill, a double-counted fill, a wrong asset id or a stale view — the four \
                     things this check exists to find."
                );
                return ExitCode::from(exec_hyperliquid::EXIT_LIFECYCLE as u8);
            }
            info!(
                legs = l.legs,
                legs_nonzero = r.legs_nonzero,
                ours = l.ours,
                settlements = l.settlements,
                foreign = l.foreign,
                balances = r.balances,
                "exec-recon: AGREED on every leg, and the venue holds no outcome leg this run \
                 did not compare."
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            error!("{e}");
            ExitCode::from(e.code() as u8)
        }
    }
}

fn exec_watch(scope: exec_hyperliquid::Scope, secs: u64) -> ExitCode {
    use exec_hyperliquid::userws::{scan_user_fills, UserFill};
    use exec_hyperliquid::{HlConfig, UserWs};

    let cfg = match HlConfig::from_env(scope) {
        Ok(c) => c,
        Err(e) => {
            error!("exec-smoke: {e}");
            return ExitCode::from(exec_hyperliquid::EXIT_FAILED as u8);
        }
    };
    let tls = TlsTransport::default_client_config();
    let mut ws = match UserWs::new(&cfg.host, cfg.port(), tls, &cfg.master_addr) {
        Ok(w) => w,
        Err(e) => {
            error!("{e}");
            return ExitCode::from(exec_hyperliquid::EXIT_UNREACHABLE as u8);
        }
    };
    info!(
        host = %cfg.host,
        master = %ws.master_hex(),
        "exec-watch: subscribing userFills + orderUpdates (the MASTER address, not the agent)"
    );
    if let Err(e) = ws.connect() {
        error!("{e}");
        return ExitCode::from(exec_hyperliquid::EXIT_UNREACHABLE as u8);
    }
    info!("exec-watch: connected and subscribed");

    let end = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    let mut msgs = 0usize;
    let mut fills = [UserFill::default(); exec_hyperliquid::recon::MAX_SPOT_BALANCES];
    while std::time::Instant::now() < end {
        let r = ws.pump(std::time::Duration::from_millis(500), |payload| {
            msgs += 1;
            let ch = channel_of(payload).unwrap_or("?");
            match ch {
                "userFills" => match scan_user_fills(payload, &mut fills) {
                    Ok((n, snap)) => {
                        info!(count = n, snapshot = snap, "exec-watch: userFills");
                        for f in &fills[..n] {
                            info!(
                                tid = f.tid,
                                oid = f.oid,
                                coin = %String::from_utf8_lossy(f.coin.of(payload)),
                                px_1e8 = f.px_1e8,
                                sz_1e8 = f.sz_1e8,
                                ours = ?exec_hyperliquid::userws::owner_of(f),
                                "  fill"
                            );
                        }
                    }
                    Err(e) => error!(?e, "exec-watch: userFills did not scan"),
                },
                other => info!(
                    channel = other,
                    bytes = payload.len(),
                    body = %String::from_utf8_lossy(&payload[..payload.len().min(220)]),
                    "exec-watch: message"
                ),
            }
        });
        if let Err(e) = r {
            error!("{e}");
            return ExitCode::from(exec_hyperliquid::EXIT_UNREACHABLE as u8);
        }
    }
    info!(messages = msgs, "exec-watch: done");
    ExitCode::SUCCESS
}

/// `"channel":"<name>"` out of a venue frame, for the log line.
fn channel_of(p: &[u8]) -> Option<&str> {
    let k = b"\"channel\"";
    let i = (0..p.len().saturating_sub(k.len())).find(|&i| &p[i..i + k.len()] == k)?;
    let rest = &p[i + k.len()..];
    let c = rest.iter().position(|&b| b == b':')?;
    let q1 = rest[c..].iter().position(|&b| b == b'"')? + c + 1;
    let q2 = rest[q1..].iter().position(|&b| b == b'"')? + q1;
    core::str::from_utf8(&rest[q1..q2]).ok()
}

/// Phase D: place ONE IoC meant to TRADE, and report the ACK.
///
/// Runs only after phases A and B, for the same reason phase C does: a
/// trade placed through a signature the venue cannot verify proves
/// nothing about the signature and costs balance to learn it.
fn exec_fill(cfg: &exec_hyperliquid::HlConfig, args: &ExecSmokeArgs) -> ExitCode {
    let (Some(px), Some(sz)) = (args.fill_px, args.fill_sz) else {
        error!("exec-smoke: --fill needs --fill-px and --fill-sz (both 1e8-scaled)");
        return ExitCode::from(exec_hyperliquid::EXIT_FAILED as u8);
    };
    let spec = exec_hyperliquid::lifecycle::FillSpec {
        asset: args.asset,
        px_1e8: px,
        sz_1e8: sz,
        is_buy: !args.sell,
        strategy_id: args.fill_slot,
        client_oid: args.fill_cloid,
        repeat: args.fill_repeat,
    };
    info!(?spec, "exec-smoke: phase D — placing IoCs that are MEANT TO TRADE on testnet");
    let tls = TlsTransport::default_client_config();
    match exec_hyperliquid::lifecycle::run_fill(cfg, tls, spec) {
        Ok(run) => {
            let r = run.report;
            let mut hex = [0u8; 34];
            let n = exec_hyperliquid::cloid::to_hex(&r.cloid, &mut hex);
            let cloid = String::from_utf8_lossy(&hex[..n]).to_string();
            // UNCONDITIONAL, and before every verdict below. A batch
            // that stopped has state on the venue; a caller parsing
            // stdout must see it whatever the exit code turns out to
            // be, and the shape this replaced printed nothing at all
            // on exactly that path.
            println!(
                "{{\"cloid\":\"{cloid}\",\"oid\":{},\"attempted\":{},\"sent\":{},\"filled\":{},\
                 \"any_resting\":{},\"in_doubt\":{},\"stopped\":{}}}",
                r.oid,
                r.attempted,
                r.sent,
                r.filled,
                r.any_resting,
                r.in_doubt,
                run.stopped.is_some()
            );
            // Something MAY be on the book: the venue rested one, or a
            // request went out whose answer we never read. NOT a venue
            // refusal — that IS an answer, and it says nothing was
            // placed. A non-crossing price is the most common outcome
            // of this command, and an alarm that fires on it is an
            // alarm nobody reads by the twentieth run.
            if r.any_resting || r.in_doubt {
                error!(
                    first = %fill_cloid_hex(args.fill_slot, args.fill_cloid),
                    last = %fill_cloid_hex(
                        args.fill_slot,
                        args.fill_cloid
                            .saturating_add(u64::from(r.attempted.saturating_sub(1))),
                    ),
                    "exec-smoke: an order may be ON THE BOOK. Cancel by cloid across the range \
                     above before doing anything else."
                );
            }
            // A DIFFERENT fact with a different trigger: the venue has
            // seen these ids, whether or not it placed anything, and it
            // refuses a duplicate cloid. True of the benign refusal
            // too, which is why it is not folded into the alarm above.
            if r.attempted > 0 && run.stopped.is_some() {
                warn!(
                    "exec-smoke: the venue has already seen client ids {}..={}. Re-run with \
                     --fill-cloid {} or higher, or it will refuse them as duplicates.",
                    args.fill_cloid,
                    args.fill_cloid
                        .saturating_add(u64::from(r.attempted.saturating_sub(1))),
                    args.fill_cloid.saturating_add(u64::from(r.attempted)),
                );
            }
            if r.any_resting {
                error!(?r, "exec-smoke: an IoC RESTED — the venue did what the order type forbids");
                return ExitCode::from(exec_hyperliquid::EXIT_LIFECYCLE as u8);
            }
            if let Some(e) = run.stopped.as_ref() {
                error!(
                    ?r,
                    "exec-smoke: the batch STOPPED at order {} of {} — {e}. The most common \
                     cause is the price not crossing, which the venue refuses outright and \
                     which costs nothing but a retry. What printed above is what actually \
                     happened; this run is NOT >= N fills and must not be counted as one.",
                    r.attempted,
                    args.fill_repeat,
                );
                return ExitCode::from(e.code() as u8);
            }
            if r.filled == 0 {
                // Reached only when the venue ACKED every order with no
                // error, yet none filled and none rested — a status the
                // scanner recognises as neither. The ordinary
                // did-not-cross case never gets here: the venue REFUSES
                // it, so it arrives as `stopped` above, carrying the
                // venue's own words. Fail-closed catch-all.
                error!(
                    ?r,
                    "exec-smoke: every order was ACKED with no error, yet nothing filled and \
                     nothing rested. The venue returned a status this binary does not \
                     recognise — do not count this run, and read the raw answer."
                );
                return ExitCode::from(exec_hyperliquid::EXIT_LIFECYCLE as u8);
            }
            if r.filled != r.sent {
                error!(
                    ?r,
                    "exec-smoke: only some of the batch traded. Nothing was left resting, but \
                     the run is NOT >= N fills and must not be counted as one."
                );
                return ExitCode::from(exec_hyperliquid::EXIT_LIFECYCLE as u8);
            }
            // The next free id, on the SUCCESS path too. The E4 gate
            // wants >= 20 fills, so the natural workflow is run twenty,
            // check reconciliation, run twenty more — and a clean run
            // consumes its ids just as surely as a stopped one. Not an
            // alarm, so it rides with the ACK rather than as a warning.
            info!(
                oid = r.oid,
                filled = r.filled,
                cloid = %cloid,
                next_fill_cloid = args.fill_cloid.saturating_add(u64::from(r.attempted)),
                "exec-smoke: PHASE D ACK — the venue says filled. Per LAW E-5 that is the ACK, \
                 NOT the fill: look for these cloids in userFills. A re-run must pass \
                 --fill-cloid next_fill_cloid or the venue refuses the ids as duplicates."
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            // `run_fill` reserves `Err` for the cases where NOTHING was
            // sent, so there is nothing on the venue to report here.
            error!("{e}");
            ExitCode::from(e.code() as u8)
        }
    }
}

/// One cloid, rendered the way the venue prints it.
///
/// A batch's recovery range is two of these. An operator handed only
/// its head cannot sweep it, which is why both ends are printed.
/// The same, for a cloid this code did not build from a slot and an
/// id — the phase F probe's own, which are a marker plus a timestamp.
fn fill_cloid_hex_raw(c: &[u8; 16]) -> String {
    let mut hex = [0u8; 34];
    let n = exec_hyperliquid::cloid::to_hex(c, &mut hex);
    String::from_utf8_lossy(&hex[..n]).to_string()
}

fn fill_cloid_hex(slot: u8, client_oid: u64) -> String {
    let c = exec_hyperliquid::cloid::encode(slot, client_oid);
    let mut hex = [0u8; 34];
    let n = exec_hyperliquid::cloid::to_hex(&c, &mut hex);
    String::from_utf8_lossy(&hex[..n]).to_string()
}

/// Phase C: the order lifecycle round trip. Runs only AFTER phases A
/// and B, because a lifecycle measured through a signature the venue
/// cannot verify measures nothing.
fn exec_sweep(cfg: &exec_hyperliquid::HlConfig, args: &ExecSmokeArgs) -> ExitCode {
    let (Some(px), Some(sz)) = (args.px, args.sz) else {
        error!("exec-smoke: --sweep needs --px and --sz (both 1e8-scaled)");
        return ExitCode::from(exec_hyperliquid::EXIT_FAILED as u8);
    };
    let spec = exec_hyperliquid::lifecycle::SweepSpec {
        asset: args.asset,
        px_1e8: px,
        sz_1e8: sz,
        is_buy: !args.sell,
        strategy_id: args.fill_slot,
        client_oid: args.fill_cloid,
    };
    info!(
        ?spec,
        "exec-smoke: phase G — proving the ROLL SWEEP against the venue. POST-ONLY."
    );
    let tls = TlsTransport::default_client_config();
    match exec_hyperliquid::lifecycle::run_sweep(cfg, tls, spec) {
        Ok(r) => {
            let cloid = fill_cloid_hex_raw(&r.cloid);
            let coin = String::from_utf8_lossy(&r.coin[..r.coin_len as usize]).to_string();
            // UNCONDITIONAL, before every verdict: a post-only order may
            // be on the book and this line is how it is found.
            println!(
                "{{\"cloid\":\"{cloid}\",\"placed_oid\":{},\"coin\":\"{coin}\",\
                 \"listed\":{},\"selected\":{},\"cancelled\":{},\"gone_after\":{},\
                 \"unswept\":{},\"stopped\":{},\"passed\":{}}}",
                r.placed_oid,
                r.listed,
                r.selected,
                r.cancelled,
                r.gone_after,
                r.unswept,
                r.stopped.is_some(),
                r.passed()
            );
            if r.unswept {
                error!(
                    cloid = %cloid,
                    "exec-smoke: PHASE G — a POST-ONLY order may still be resting under the \
                     cloid above. Cancel it by cloid before running this again."
                );
                return ExitCode::from(exec_hyperliquid::EXIT_LIFECYCLE as u8);
            }
            if let Some(e) = r.stopped.as_ref() {
                error!(cloid = %cloid, "exec-smoke: PHASE G stopped — {e}");
                return ExitCode::from(e.code() as u8);
            }
            if !r.listed {
                error!(
                    cloid = %cloid,
                    "exec-smoke: PHASE G — the venue did NOT list our order with its cloid. A \
                     sweep cannot tell our orders from a stranger's without it, which is the \
                     whole reason it asks for frontendOpenOrders rather than openOrders."
                );
                return ExitCode::from(exec_hyperliquid::EXIT_LIFECYCLE as u8);
            }
            if !r.selected {
                error!(
                    cloid = %cloid,
                    coin = %coin,
                    "exec-smoke: PHASE G — the venue listed it but recon::ours_on_leg did NOT \
                     select it. The arm would walk past this order on every roll."
                );
                return ExitCode::from(exec_hyperliquid::EXIT_LIFECYCLE as u8);
            }
            if !r.gone_after {
                error!(
                    cloid = %cloid,
                    "exec-smoke: PHASE G — the cancel was ACKED and the order is STILL LISTED. \
                     Acked and gone are different claims, which is why this probe asks twice."
                );
                return ExitCode::from(exec_hyperliquid::EXIT_LIFECYCLE as u8);
            }
            if !r.passed() {
                error!(cloid = %cloid, "exec-smoke: PHASE G did not pass");
                return ExitCode::from(exec_hyperliquid::EXIT_LIFECYCLE as u8);
            }
            info!(
                placed_oid = r.placed_oid,
                coin = %coin,
                cloid = %cloid,
                "exec-smoke: PHASE G PASSED — the venue lists our order WITH its cloid, the \
                 arm's own selection picks it out of the whole account, the cancel takes it \
                 off, and a second enumerate confirms it is gone. LAW E-8's sweep is measured."
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            error!("{e}");
            ExitCode::from(e.code() as u8)
        }
    }
}

fn exec_requote(cfg: &exec_hyperliquid::HlConfig, args: &ExecSmokeArgs) -> ExitCode {
    let (Some(px), Some(px2), Some(sz)) = (args.px, args.px2, args.sz) else {
        error!("exec-smoke: --requote needs --px, --px2 and --sz (all 1e8-scaled)");
        return ExitCode::from(exec_hyperliquid::EXIT_FAILED as u8);
    };
    let spec = exec_hyperliquid::LifecycleSpec {
        asset: args.asset,
        px_1e8: px,
        px2_1e8: px2,
        sz_1e8: sz,
        is_buy: !args.sell,
    };
    info!(
        ?spec,
        "exec-smoke: phase F — can a modify BY cloid also CHANGE the cloid? POST-ONLY throughout."
    );
    let tls = TlsTransport::default_client_config();
    match exec_hyperliquid::lifecycle::run_requote(cfg, tls, spec) {
        Ok(r) => {
            let old = fill_cloid_hex_raw(&r.old_cloid);
            let new = fill_cloid_hex_raw(&r.new_cloid);
            // UNCONDITIONAL, and before every verdict. Both ids are
            // derived from a millisecond nobody typed, so a run that
            // printed neither left any stranded order unrecoverable by
            // hand.
            println!(
                "{{\"old_cloid\":\"{old}\",\"new_cloid\":\"{new}\",\"placed_oid\":{},\
                 \"modified_oid\":{},\"old_cancel_refused\":{},\"new_cancel_succeeded\":{},\
                 \"unswept_old\":{},\"unswept_new\":{},\"new_resting\":{},\"old_resting\":{},\
                 \"readback_failed\":{},\"stopped\":{},\"passed\":{}}}",
                r.placed_oid,
                r.modified_oid,
                r.old_cancel_refused,
                r.new_cancel_succeeded,
                r.unswept_old,
                r.unswept_new,
                r.new_resting,
                r.old_resting,
                r.readback_failed,
                r.stopped.is_some(),
                r.passed() && r.confirmed_by_venue()
            );
            if r.has_unswept() {
                error!(
                    old = %old,
                    new = %new,
                    unswept_old = r.unswept_old,
                    unswept_new = r.unswept_new,
                    "exec-smoke: PHASE F — a cancel was never answered. A POST-ONLY order may \
                     be on the book under the id(s) above. Cancel it by cloid before running \
                     this again."
                );
                return ExitCode::from(exec_hyperliquid::EXIT_LIFECYCLE as u8);
            }
            if let Some(e) = r.stopped.as_ref() {
                error!(old = %old, new = %new, "exec-smoke: PHASE F stopped — {e}");
                return ExitCode::from(e.code() as u8);
            }
            if !r.old_cancel_refused && r.new_cancel_succeeded {
                error!(
                    old = %old,
                    "exec-smoke: PHASE F — the modify left BOTH orders resting. That is a LEAK \
                     at the VENUE, not a residue here (both were cancelled): two quotes on the \
                     book under one intent. LAW E-7 cannot be implemented this way."
                );
                return ExitCode::from(exec_hyperliquid::EXIT_LIFECYCLE as u8);
            }
            if r.old_cancel_refused && !r.new_cancel_succeeded {
                error!(
                    new = %new,
                    "exec-smoke: PHASE F — the modify consumed the old order and left NOTHING \
                     under the new id. A requote that can lose the quote is worse than a cancel \
                     plus a place."
                );
                return ExitCode::from(exec_hyperliquid::EXIT_LIFECYCLE as u8);
            }
            // §7.1's own evidence, ahead of the catch-all: the two
            // cancel outcomes above are INFERENCES about what was
            // resting, and this is what the venue actually said.
            if r.readback_failed {
                error!(
                    old = %old,
                    new = %new,
                    "exec-smoke: PHASE F — the orders were swept, but `frontendOpenOrders` \
                     could not be read, so nothing observed the resting state directly. \
                     Fail-closed: an unreadable answer is not a pass."
                );
                return ExitCode::from(exec_hyperliquid::EXIT_LIFECYCLE as u8);
            }
            if !r.new_resting || r.old_resting {
                error!(
                    old = %old,
                    new = %new,
                    new_resting = r.new_resting,
                    old_resting = r.old_resting,
                    "exec-smoke: PHASE F — the venue's own book disagrees with the cancels. \
                     Exactly one order must rest, under the NEW id."
                );
                return ExitCode::from(exec_hyperliquid::EXIT_LIFECYCLE as u8);
            }
            if !r.confirmed_by_venue() {
                error!(
                    old = %old,
                    new = %new,
                    new_resting = r.new_resting,
                    old_resting = r.old_resting,
                    "exec-smoke: PHASE F — the cancels agree but the venue's own book does \
                     not confirm it"
                );
                return ExitCode::from(exec_hyperliquid::EXIT_LIFECYCLE as u8);
            }
            if !r.passed() {
                error!(old = %old, new = %new, "exec-smoke: PHASE F did not pass");
                return ExitCode::from(exec_hyperliquid::EXIT_LIFECYCLE as u8);
            }
            info!(
                placed_oid = r.placed_oid,
                modified_oid = r.modified_oid,
                old = %old,
                new = %new,
                "exec-smoke: PHASE F PASSED — the venue accepts a modify addressed BY cloid that \
                 gives the replacement a DIFFERENT one. The order MOVED: the old id was refused \
                 and the new id was really resting. LAW E-7 with a fresh cloid per requote is \
                 implementable."
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            error!("{e}");
            ExitCode::from(e.code() as u8)
        }
    }
}

/// XMM XH4g: the testnet battery on slot 6's gateway arm
/// (`cli::xmm_battery`). Runs only after phases A and B, like phase C,
/// and only against the testnet host.
/// B'4 T27: the perp limits probe (`cli::hl_perp_probe::run`), TESTNET only.
fn exec_perp_probe(cfg: &exec_hyperliquid::HlConfig, args: &ExecSmokeArgs) -> ExitCode {
    if !cfg.is_testnet() {
        error!("exec-smoke --perp-probe: the probe runs on TESTNET only");
        return ExitCode::from(exec_hyperliquid::EXIT_FAILED as u8);
    }
    let run_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u32::try_from(d.as_secs()).unwrap_or(u32::MAX));
    let spec = match cli::hl_perp_probe::ProbeSpec::new(&args.perp_coins, args.perp_leverage, run_s)
    {
        Ok(s) => s,
        Err(e) => {
            error!("exec-smoke --perp-probe: {e}");
            return ExitCode::from(exec_hyperliquid::EXIT_FAILED as u8);
        }
    };
    let tls = TlsTransport::default_client_config();
    ExitCode::from(cli::hl_perp_probe::run(cfg, tls, &spec, &args.perp_out))
}

fn exec_hl_perp(cfg: &exec_hyperliquid::HlConfig, args: &ExecSmokeArgs) -> ExitCode {
    if !cfg.is_testnet() {
        error!("exec-smoke --hl-perp: the battery runs on TESTNET only");
        return ExitCode::from(exec_hyperliquid::EXIT_FAILED as u8);
    }
    let spec = cli::xmm_battery::BatterySpec {
        coins: args
            .coins
            .split(',')
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty())
            .collect(),
        cycles: args.cycles,
        fill_pairs: args.fill_pairs,
        usd: args.usd,
        rest_bps: args.rest_bps,
        cross_bps: args.cross_bps,
        ttl_ms: args.ttl_ms,
        sweep_every: args.sweep_every,
        recon_ms: cli::xmm_live::RECON_MS,
        stall: args.stall,
        sweep_first: args.sweep_first,
    };
    if let Err(e) = spec.validate() {
        error!("exec-smoke --hl-perp: {e}");
        return ExitCode::from(exec_hyperliquid::EXIT_FAILED as u8);
    }
    let sk = match cfg.secret_key() {
        Ok(k) => k,
        Err(e) => {
            error!("exec-smoke --hl-perp: {e}");
            return ExitCode::from(exec_hyperliquid::EXIT_FAILED as u8);
        }
    };
    let gcfg = exec_hyperliquid::GatewayCfg::production(
        cfg.host.clone(),
        TlsTransport::default_client_config(),
        cfg.network,
        cfg.master_addr,
        cli::exec_boot::XMM_SLOT as u8,
    );
    info!(
        host = %cfg.host,
        coins = %args.coins,
        cycles = args.cycles,
        fill_pairs = args.fill_pairs,
        usd = args.usd,
        stall = args.stall,
        "exec-smoke: XH4g — the testnet battery on slot 6's gateway arm"
    );
    // SIGINT/SIGTERM end the battery through its end — the cancel-all and
    // the flat read — never mid-run with quotes left resting.
    if let Err(e) = cli::sigint::install_sigint_handler() {
        error!("exec-smoke --hl-perp: the signal handler: {e}");
        return ExitCode::from(exec_hyperliquid::EXIT_FAILED as u8);
    }
    let report = cli::xmm_battery::run(&spec, gcfg, sk);
    cli::xmm_battery::log_report(&report);
    println!("{}", report.to_json());
    ExitCode::from(report.exit)
}

/// XMM XH4i-8: the outcome battery on slot 3's gateway arm
/// (`cli::outcome_battery`). Runs only after phases A and B, like phase C,
/// and only against the testnet host.
fn exec_hl_outcome(cfg: &exec_hyperliquid::HlConfig, args: &ExecSmokeArgs) -> ExitCode {
    if !cfg.is_testnet() {
        error!("exec-smoke --hl-outcome: the battery runs on TESTNET only");
        return ExitCode::from(exec_hyperliquid::EXIT_FAILED as u8);
    }
    let Some(outcome) = args.outcome else {
        error!("exec-smoke --hl-outcome needs --outcome <id> (the outcome id, not enc)");
        return ExitCode::from(exec_hyperliquid::EXIT_FAILED as u8);
    };
    let spec = cli::outcome_battery::OutcomeSpec {
        outcome,
        usd: args.outcome_usd,
        recon_ms: cli::xmm_live::RECON_MS,
    };
    if let Err(e) = spec.validate() {
        error!("exec-smoke --hl-outcome: {e}");
        return ExitCode::from(exec_hyperliquid::EXIT_FAILED as u8);
    }
    let sk = match cfg.secret_key() {
        Ok(k) => k,
        Err(e) => {
            error!("exec-smoke --hl-outcome: {e}");
            return ExitCode::from(exec_hyperliquid::EXIT_FAILED as u8);
        }
    };
    let gcfg = exec_hyperliquid::GatewayCfg::production(
        cfg.host.clone(),
        TlsTransport::default_client_config(),
        cfg.network,
        cfg.master_addr,
        cli::exec_boot::BIN15_SLOT as u8,
    );
    info!(
        host = %cfg.host,
        outcome,
        usd = args.outcome_usd,
        "exec-smoke: XH4i-8 — the outcome battery on slot 3's gateway arm"
    );
    // SIGINT/SIGTERM end the battery through its end — the cancel-all and
    // the account read — never mid-run with quotes left resting.
    if let Err(e) = cli::sigint::install_sigint_handler() {
        error!("exec-smoke --hl-outcome: the signal handler: {e}");
        return ExitCode::from(exec_hyperliquid::EXIT_FAILED as u8);
    }
    let report = cli::outcome_battery::run(&spec, gcfg, sk);
    cli::outcome_battery::log_report(&report);
    println!("{}", report.to_json());
    ExitCode::from(report.exit)
}

fn exec_lifecycle(cfg: &exec_hyperliquid::HlConfig, args: &ExecSmokeArgs) -> ExitCode {
    // Checked at entry, before any network work; this is the
    // unwrap-free restatement of that.
    let (Some(px), Some(px2), Some(sz)) = (args.px, args.px2, args.sz) else {
        error!("exec-smoke: --lifecycle needs --px, --px2 and --sz (all 1e8-scaled)");
        return ExitCode::from(exec_hyperliquid::EXIT_FAILED as u8);
    };
    let spec = exec_hyperliquid::LifecycleSpec {
        asset: args.asset,
        px_1e8: px,
        px2_1e8: px2,
        sz_1e8: sz,
        is_buy: !args.sell,
    };
    info!(?spec, "exec-smoke: phase C — placing a POST-ONLY order on testnet");
    let tls = TlsTransport::default_client_config();
    match exec_hyperliquid::lifecycle::run(cfg, tls, spec) {
        Ok(r) => {
            println!(
                "{{\"placed_oid\":{},\"modified_oid\":{},\"cancelled\":{},\"verified_gone\":{},\"passed\":{}}}",
                r.placed_oid, r.modified_oid, r.cancelled, r.verified_gone, r.passed()
            );
            if !r.passed() {
                error!(?r, "exec-smoke: PHASE C did not pass");
                return ExitCode::from(exec_hyperliquid::EXIT_LIFECYCLE as u8);
            }
            info!(
                placed_oid = r.placed_oid,
                modified_oid = r.modified_oid,
                "exec-smoke: PHASE C PASSED — placed, modified, cancelled by cloid, and confirmed \
                 gone"
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            error!("{e}");
            ExitCode::from(e.code() as u8)
        }
    }
}

/// M4.2 arm: JSON on stdout + human summary on stderr, exit 0 iff a
/// report was produced; any failure prints its reason to stderr only
/// and exits nonzero.
fn audit_pnl(args: AuditPnlArgs) -> ExitCode {
    let cfg = cli::audit_pnl::AuditPnlConfig {
        replay_dir: args.dir,
        fee_bps: args.fee_bps,
        latency_ns: args.latency_ns,
        latency_ns_venue: args.latency_ns_venue,
        stale_after_ms: args.stale_after_ms,
        opt_fee: args.opt_fee,
        option_spread_frac_1e6: args.option_spread_frac,
        regime: cli::backtest::regime::RegimeMode::parse(args.regime.as_deref()),
        regime_seed: args.regime_seed,
    };
    let mut report = |line: &str| eprintln!("{line}");
    match cli::audit_pnl::run(&cfg, &mut report) {
        Ok(json) => {
            println!("{json}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("audit-pnl: {e}");
            ExitCode::from(1)
        }
    }
}

/// XMM XH2 parity arm: one JSON line on stdout (the replay's own tally
/// and the member's, its must-stay-0 counters included), the rows in
/// `--out`; any failure prints its reason to stderr and exits nonzero.
fn xmm_parity(args: XmmParityArgs) -> ExitCode {
    let spec = cli::backtest::xmm_parity::ParitySpec {
        run_dir: args.replay_dir,
        xmm: args.xmm,
        lo_ns: args.lo_ns,
        hi_ns: args.hi_ns,
        win: args.win,
        out: args.out,
        preroll_ns: args.preroll_s.saturating_mul(1_000_000_000),
        tail_ns: args.tail_s.saturating_mul(1_000_000_000),
        lat: cli::backtest::xmm_parity::ParityLatency::S1,
    };
    match cli::backtest::xmm_parity::run(&spec) {
        Ok(s) => {
            let m = s.member;
            println!(
                "{{\"win\":\"{}\",\"records\":{},\"no_venue_time\":{},\"placed\":{},\"fills\":{},\"rows\":{},\
                 \"member\":{{\"placed\":{},\"modifies\":{},\"lead_cancels\":{},\"requote_cancels\":{},\
                 \"pull_cancels\":{},\"expiry_cancels\":{},\"gated\":{},\"gate_overflow\":{},\"capped\":{},\
                 \"rejected_alo\":{},\"rejected_other\":{},\"canceled\":{},\"filled\":{},\"fills\":{},\
                 \"unmatched\":{},\"ctx_refused\":{},\"stuck\":{}}}}}",
                spec.win, s.records, s.no_venue_time, s.placed, s.fills, s.rows,
                m.placed, m.modifies, m.lead_cancels, m.requote_cancels, m.pull_cancels, m.expiry_cancels,
                m.gated, m.gate_overflow, m.capped, m.rejected_alo, m.rejected_other, m.canceled, m.filled,
                m.fills, m.unmatched, m.ctx_refused, m.stuck
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("xmm-parity: {e}");
            ExitCode::from(1)
        }
    }
}

/// M3 catalog arm: JSON on stdout + summary on stderr, exit 0 iff a
/// report was produced (an empty root IS a report); any failure
/// prints its reason to stderr only and exits nonzero.
fn capture_catalog(args: CaptureCatalogArgs) -> ExitCode {
    let cfg = cli::capture_catalog::CatalogConfig {
        dir: args.dir,
        gap_tolerance_ns: args.gap_tolerance_ns,
    };
    match cli::capture_catalog::run_catalog(&cfg) {
        Ok(out) => {
            eprint!("{}", out.summary);
            println!("{}", out.json);
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("capture-catalog: {e}");
            ExitCode::from(1)
        }
    }
}

/// The §5 exit-code contract: schema-1 on stdout + summary on stderr
/// and exit 0 iff the report is trustworthy; ANY failure prints its
/// reason to stderr only and exits nonzero (the worker maps every
/// nonzero to `BacktestError` — "harness output untrusted").
fn backtest(args: BacktestArgs) -> ExitCode {
    // PVM B'3 T13 (impl-Bp §3.6): the Pine arm, its own exit codes.
    if args.strategy.is_some() {
        return backtest_pine(args);
    }
    // PVM B'3 T19 (impl-Bp §4.12): 8g replay from boot.
    if let Some(window_root) = args.replay_from_boot {
        let x = cli::backtest::replay_from_boot_main(&cli::backtest::ReplayArgv {
            window_root,
            manifest: args.pine_manifest.unwrap_or_default(),
            boot_record: args.boot_record,
            fills: args.fills,
            delivery_journal: args.delivery_journal,
            pine_dir: args.pine_dir,
            report_out: args.report_out,
            tape_out: args.tape_out,
            pine_bars: args.pine_bars,
        });
        if !x.stdout.is_empty() {
            println!("{}", x.stdout);
        }
        if !x.stderr.is_empty() {
            eprintln!("{}", x.stderr);
        }
        return ExitCode::from(x.code);
    }
    // Tier 3: `--member <kind>` selects the coded-member arm; the
    // parameter file is the member's own boot artifact.
    let member = match args.member.as_deref() {
        None => None,
        Some(name) => {
            let Some(kind) = cli::backtest::member::MemberKind::parse(name) else {
                eprintln!(
                    "backtest: unknown --member {name:?} (known: icdp, xsd, vrp, bin15, hyparb, xmm)"
                );
                return ExitCode::from(1);
            };
            let params = match kind {
                cli::backtest::member::MemberKind::Icdp => match args.icdp.clone() {
                    Some(p) => p,
                    None => match core_config::icdp::default_icdp_path() {
                        Ok(p) => PathBuf::from(p),
                        Err(e) => {
                            eprintln!("backtest: --member icdp needs --icdp <toml>: {e}");
                            return ExitCode::from(1);
                        }
                    },
                },
                cli::backtest::member::MemberKind::Xsd => match args.xsd.clone() {
                    Some(p) => p,
                    None => match core_config::xsd::default_xsd_path() {
                        Ok(p) => PathBuf::from(p),
                        Err(e) => {
                            eprintln!("backtest: --member xsd needs --xsd <toml>: {e}");
                            return ExitCode::from(1);
                        }
                    },
                },
                cli::backtest::member::MemberKind::Vrp => match args.vrp.clone() {
                    Some(p) => p,
                    None => match core_config::vrp::default_vrp_path() {
                        Ok(p) => PathBuf::from(p),
                        Err(e) => {
                            eprintln!("backtest: --member vrp needs --vrp <toml>: {e}");
                            return ExitCode::from(1);
                        }
                    },
                },
                cli::backtest::member::MemberKind::Bin15 => match args.bin15.clone() {
                    Some(p) => p,
                    None => match core_config::bin15::default_bin15_path() {
                        Ok(p) => PathBuf::from(p),
                        Err(e) => {
                            eprintln!("backtest: --member bin15 needs --bin15 <toml>: {e}");
                            return ExitCode::from(1);
                        }
                    },
                },
                cli::backtest::member::MemberKind::Hyparb => match args.hyparb.clone() {
                    Some(p) => p,
                    None => match core_config::hyparb::default_hyparb_path() {
                        Ok(p) => PathBuf::from(p),
                        Err(e) => {
                            eprintln!("backtest: --member hyparb needs --hyparb <toml>: {e}");
                            return ExitCode::from(1);
                        }
                    },
                },
                cli::backtest::member::MemberKind::Xmm => match args.xmm.clone() {
                    Some(p) => p,
                    None => match core_config::xmm::default_xmm_path() {
                        Ok(p) => PathBuf::from(p),
                        Err(e) => {
                            eprintln!("backtest: --member xmm needs --xmm <toml>: {e}");
                            return ExitCode::from(1);
                        }
                    },
                },
            };
            Some(cli::backtest::member::MemberSpec {
                kind,
                params,
                table: args.xsd_table.clone(),
                seed: args.xsd_seed.clone(),
                vrp_seed: args.vrp_seed.clone(),
                bin15_seed_dir: args.bin15_seed_dir.clone(),
                hyparb_universe: args.hyparb_universe.clone(),
            })
        }
    };
    let cfg = cli::backtest::BacktestConfig {
        ruleset: args.ruleset.unwrap_or_default(),
        // clap: both are required without `--strategy` (which returned above).
        replay_dir: args.replay_dir.unwrap_or_default(),
        split: args.split.unwrap_or_default(),
        fee_bps: args.fee_bps,
        latency_ns: args.latency_ns,
        latency_ns_venue: args.latency_ns_venue,
        stale_after_ms: args.stale_after_ms,
        opt_fee: args.opt_fee,
        option_spread_frac_1e6: args.option_spread_frac,
        emit_detail: args.emit_detail,
        regime: cli::backtest::regime::RegimeMode::parse(args.regime.as_deref()),
        regime_seed: args.regime_seed,
        funding_seed: args.funding_seed,
        member,
    };
    let result = match cfg.member.as_ref() {
        Some(spec) => cli::backtest::member::run_member(&cfg, spec),
        None => cli::backtest::run(&cfg),
    };
    match result {
        Ok(out) => {
            eprint!("{}", out.summary);
            println!("{}", out.schema1);
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("backtest: {e}");
            ExitCode::from(1)
        }
    }
}

/// PVM B'3 T13: `backtest --strategy pine` — the `pvm-t2-1` report on
/// stdout, the reason on stderr, the §3.6 exit code.
fn backtest_pine(args: BacktestArgs) -> ExitCode {
    let argv = cli::backtest::PineArgv {
        manifest: args.pine_manifest.unwrap_or_default(),
        pine_dir: args.pine_dir,
        screen_universe: args.screen_universe,
        replay_dir: args.replay_dir,
        cut_plan: args.cut_plan,
        cut_spool: args.cut_spool,
        cut_wait_s: args.cut_wait_s,
        split: args.split,
        split_at_ms: args.split_at_ms,
        window_ms: args.window_ms,
        hold_ms: args.hold_ms,
        fee_bps: args.fee_bps,
        latency_ns: args.latency_ns,
        latency_ns_venue: args.latency_ns_venue,
        stale_after_ms: args.stale_after_ms,
        fee_measured: args.fee_measured,
        require_measured_fees: args.require_measured_fees,
        null_arm: args.null_arm,
        null_seed: args.null_seed,
        null_seeds: args.null_seeds,
        null_replicates: args.null_replicates,
        trial_id: args.trial_id,
        trial_ids: args.trial_ids,
        out_dir: args.out_dir,
        rows_out: args.rows_out,
        ret_dir: args.ret_dir,
        report_out: args.report_out,
    };
    let x = cli::backtest::run_pine_main(&argv);
    if !x.stderr.is_empty() {
        eprintln!("{}", x.stderr);
    }
    if !x.stdout.is_empty() {
        println!("{}", x.stdout);
    }
    ExitCode::from(x.code)
}

fn audit_replay(args: AuditReplayArgs) -> ExitCode {
    match cli::audit_replay::run_audit(&args.dir) {
        Ok(report) => {
            println!("{report}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            error!(error = ?e, dir = %args.dir.display(), "audit-replay failed");
            ExitCode::from(1)
        }
    }
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

/// Backtest-arm tracing: identical filter, writer pinned to stderr so
/// stdout carries schema-1 bytes and nothing else.
fn init_tracing_stderr() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .try_init();
}

fn print_config(args: ConfigArgs) -> ExitCode {
    let cfg = match Config::load(args.env_file.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            error!(error = ?e, "config load failed");
            return ExitCode::from(1);
        }
    };
    info!(?cfg, "resolved non-secret config");
    // The recorder build reads no key, not even to say it is there.
    #[cfg(not(feature = "profile-recorder"))]
    match Secrets::load() {
        Ok(_) => info!("secrets loaded (redacted)"),
        Err(e) => info!(error=?e, "secrets not present — that's fine for PrintConfig"),
    }
    ExitCode::SUCCESS
}

/// Boot a [`LiveDispatcher`] from the loaded config + secrets.
/// Returns a static error message on any boot-time failure so the
/// caller can surface a clean `EngineLoopResult::Failed`.
/// **E7 — the operator's Hyperliquid arm**, for every live slot on
/// Hyperliquid except slot 0 (which hedges from its own account). Fed by
/// fill lane 3; configured from the `HYPERLIQUID_*` variables.
fn boot_operator_hl_arm(
    eb: &cli::exec_boot::ExecBoot,
    md_ws_host: &str,
    f3p: core_ring::Producer<core_types::Fill, { engine::FILL_RING_SIZE }>,
    nonces: &mut exec_hyperliquid::NonceStreams,
) -> Result<exec_hyperliquid::HlExchange<{ engine::FILL_RING_SIZE }>, String> {
    let hl_cfg = exec_hyperliquid::HlConfig::from_env(exec_hyperliquid::Scope::Live).map_err(|e| {
        format!("slot(s) LIVE on hyperliquid but the arm cannot be configured: {e}")
    })?;
    // **LAW E-4's precondition.** The asset ids the arm binds come from
    // the MARKET-DATA ingress's roll events; the orders go to the
    // EXCHANGE host. A testnet id is a mainnet stranger's market and vice
    // versa, so both hosts must be on the same network or the boot
    // refuses.
    let md_testnet = md_ws_host.contains("testnet");
    let ex_testnet = hl_cfg.network == exec_hyperliquid::Network::Testnet;
    if md_testnet != ex_testnet {
        return Err(format!(
            "HYPERLIQUID_WS_HOST ({md_ws_host}) and HYPERLIQUID_EXCHANGE_HOST ({}) are on \
             different networks — the roll events that bind asset ids would name another \
             network's markets (LAW E-4). Point both at testnet or both at mainnet.",
            hl_cfg.host
        ));
    }
    // The address's numbers, from the live slots THIS arm trades
    // (`ExecBoot::hl_address_numbers`: the highest floor, O-BX27; the
    // lowest top-up weight and day ceiling, S7-L1).
    let (floor, topup_weight, topup_day_max) = eb.hl_address_numbers();
    let budget_path = eb
        .path
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default()
        .join(exec_hyperliquid::budget::DEFAULT_STATE_PATH);
    let mut arm = exec_hyperliquid::HlExchange::new(
        &hl_cfg,
        TlsTransport::default_client_config(),
        f3p,
        budget_path.clone(),
        floor,
    )
    .map_err(|e| e.to_string())?;
    // XMM XH4h S3: the agent's one nonce stream in this process, before the
    // first signed action (the boot sweep below).
    arm.share_nonce(nonces.stream(&hl_cfg.agent_addr).ok_or_else(|| {
        String::from("the operator's arm: more agent addresses than the nonce streams hold")
    })?);
    // E7-F1: the address budget is the venue's number, read once here;
    // the cold assumption halted the first mainnet boot before its first
    // order (2026-09-19).
    arm.seed_budget_from_venue();
    // S7-L1 (gap E): the request-weight top-up is a property of the
    // ADDRESS, like the floor (numbers above).
    arm.set_topup(topup_weight, topup_day_max);
    // S7-L1 (gaps A, C): this arm's seeding waits for the venue's day
    // spend and for a read of the account that finds nothing of ours
    // resting.
    arm.enable_restart_safety();
    // S7-L1 (gap C): this process starts every member flat, so every
    // order of ours still resting at the venue is a previous process's
    // orphan — a crash, a `kill -9`, a drain that ran out of time. Taken
    // off before anything trades.
    let (boot_swept, boot_sweep_left) = arm.cancel_ours_everywhere();
    if boot_sweep_left != 0 {
        warn!(
            left = boot_sweep_left,
            "exec: the boot sweep could not confirm every resting order of ours cancelled \
             (u32::MAX = the venue's open orders could not be read) — while any cancellable \
             one may rest, the live slots stay unseeded and each reconciliation retries the \
             sweep"
        );
    }
    info!(
        host = %hl_cfg.host,
        network = if ex_testnet { "testnet" } else { "MAINNET" },
        agent = %exec_hyperliquid::config::hex20(&hl_cfg.agent_addr),
        master = %exec_hyperliquid::config::hex20(&hl_cfg.master_addr),
        budget_floor = floor,
        budget_source = ?arm.budget_source(),
        budget_remaining = arm.budget_remaining(),
        budget_state = %budget_path.display(),
        topup_weight,
        topup_day_max,
        boot_swept,
        boot_sweep_left,
        // E7 session bound: 0 = not anchored yet — the first
        // reconciliation sets it (equity at cost, S7-L1) and writes the
        // file; a restart restores it.
        pnl_anchor_usd_1e6 = arm.pnl_anchor_usd_1e6(),
        pnl_anchor_state = %arm.pnl_state_path().display(),
        "exec: hyperliquid arm ARMED"
    );
    Ok(arm)
}

/// **HYPARB L5 — slot 0's live arm** from the booted artifact, the
/// exec interlock and the universe. The engine's `MainnetAuthority` door
/// opens only on all three switches.
#[cfg(feature = "arm-hyperevm")]
fn boot_hyparb_live_arm(
    eb: &cli::exec_boot::ExecBoot,
    hb: Option<&cli::hyparb_boot::HyparbBoot>,
    universe: &core_config::universe::AllocatedUniverse,
    nonces: &mut exec_hyperliquid::NonceStreams,
) -> Result<
    cli::hyparb_live::LiveBoot<cli::hyparb_live::BlockingHedge<{ engine::FILL_RING_SIZE }>>,
    String,
> {
    let hb = hb.ok_or("slot 0 is armed live but no hyparb artifact is booted")?;
    let authority = exec_hyperevm::MainnetAuthority::armed_engine(
        hb.mode == core_config::hyparb::HyparbMode::Live,
        eb.hyparb_live(),
    )
    .map_err(|e| e.to_string())?;
    let m = hb
        .mainnet
        .as_ref()
        .ok_or("hyparb.toml has no [mainnet] block")?;
    let executor = cli::evm_testnet::parse_addr(
        m.executor
            .as_deref()
            .ok_or("hyparb.toml [mainnet] `executor` is not set")?,
    )?;
    let (pools, coins) =
        cli::hyparb_live::pools_and_coins(hb, &universe.hyperevm, &universe.hyperevm_pools)?;
    let floor = eb
        .slots
        .get(cli::exec_boot::HYPEREVM_SLOT)
        .and_then(|s| u64::try_from(s.request_budget_floor).ok())
        .unwrap_or(0);
    let spec = cli::hyparb_live::LiveSpec {
        net: cli::evm_live::LiveNet::Mainnet,
        authority: Some(&authority),
        evm_endpoint: &m.endpoint,
        executor,
        pools,
        coins,
        gas_coin: hb.params.gas_coin,
        state_dir: cli::hyparb_live::state_dir(&eb.path),
        budget_floor: floor,
    };
    cli::hyparb_live::boot_hyparb_live(&spec, TlsTransport::default_client_config(), nonces)
}

/// Built without `arm-hyperevm`: slot 0 cannot go live.
#[cfg(not(feature = "arm-hyperevm"))]
fn boot_hyparb_live_arm(
    _eb: &cli::exec_boot::ExecBoot,
    _hb: Option<&cli::hyparb_boot::HyparbBoot>,
    _universe: &core_config::universe::AllocatedUniverse,
    _nonces: &mut exec_hyperliquid::NonceStreams,
) -> Result<cli::hyparb_live::LiveBoot, String> {
    Err(cli::absent::refusal("HyperEVM swap arm", "arm-hyperevm"))
}

/// **E6 commit 3/4 — the halt machine, wired.** Shared by both
/// `--exec` arms (the real Hyperliquid arm and the refusing stub), so
/// the halt file, the boot read-back and `--halt-slot` behave the same
/// whatever sits behind the router.
///
/// `set_halt_path` before any halt can fire: the writer is a no-op
/// without it, and a halt that leaves no file is cleared by the 00:10Z
/// restart and resumes trading into whatever tripped it, unattended.
///
/// **BX3** — the route aliases are set here too, before the first order
/// can exist, so every boot shape routes the Binance anchor the same way
/// (`cli::exec_boot::route_aliases`).
fn wire_exec_halts<L: clob_dispatcher::OrderDispatch>(
    exec_dispatcher: &mut exec_router::RoutedDispatcher<clob_dispatcher::PaperDispatcher, L>,
    eb: &cli::exec_boot::ExecBoot,
    halt_mask: core_types::SlotMask,
    aliases: clob_dispatcher::RouteAliases,
) {
    exec_dispatcher.set_route_aliases(aliases);
    exec_dispatcher.set_halt_path(cli::exec_boot::halt_file_path(&eb.path));
    // **E6 commit 4 — read back what the last run halted.** Before
    // anything else touches the table: a slot the last run stopped
    // must not quote once while the boot is still talking.
    let adopted = exec_dispatcher.adopt_halt_file();
    if adopted == 0 && exec_dispatcher.halt_file_present() {
        // **A halt file that halted nothing.** A mistyped slot, a slot
        // that is not live, a line this binary could not parse — or,
        // since the E7 review, a file that exists and could not be
        // READ (permissions, over `HALT_FILE_MAX` — 640 B since S16-3 —, not a regular file). Silence
        // here would be the inverse of the failure below and strictly
        // worse: an operator who asked for a halt, got a clean boot
        // log, and an engine that trades.
        error!(
            file = %cli::exec_boot::halt_file_path(&eb.path).display(),
            "exec: exec.HALT IS PRESENT BUT HALTED NOTHING — check that it is a plain \
             file under 640 B this process can read, that the slot numbers are right \
             (a line is `slot=<n> reason=<word>`, or a bare number) and that those \
             slots are LIVE. The engine is trading."
        );
    }
    if adopted > 0 {
        // Deliberately loud, and deliberately an error rather than a
        // warning. The failure this guards against is an operator
        // reading a clean boot log, assuming the halt cleared, and
        // waiting for quotes that are never coming.
        error!(
            slots = adopted,
            file = %cli::exec_boot::halt_file_path(&eb.path).display(),
            "exec: STARTED HALTED — a previous run left exec.HALT and those slots will \
             refuse every order. Investigate the recorded reason, then DELETE the file \
             and restart to clear."
        );
        for slot in 0..exec_router::EXEC_SLOTS {
            let why = exec_dispatcher.halt().reason(slot);
            if why.is_halted() {
                error!(slot, reason = why.as_str(), "exec: slot halted");
            }
        }
    }
    if halt_mask != 0 {
        // Live slots only — `halt_slot` refuses the rest, and says so
        // here rather than claiming a paper slot will refuse orders it
        // never routes through the latch.
        // Bit `s` is slot `s` alone (S16-3, `exec_boot::apply_halt_mask`'s
        // tests): a halt of slot 11 never lands on slot 3.
        let (halted, not_live) = cli::exec_boot::apply_halt_mask(exec_dispatcher, halt_mask);
        for slot in 0..exec_router::EXEC_SLOTS {
            if cli::exec_boot::slot_in(not_live, slot) {
                warn!(slot, "--halt-slot: slot is not LIVE — nothing to halt, flag ignored for it");
            }
        }
        if halted != 0 {
            warn!(
                halted = %cli::exec_boot::render_slot_mask(halted),
                "--halt-slot: booting with LIVE slots already HALTED — they will refuse \
                 every submit and modify until restarted without the flag"
            );
        }
    }
}

/// **BX6 — a Binance shape's last boot steps**, after `wire_exec_halts`:
/// the ledger binds every instrument the arm bound, under the same engine
/// ids (obligation 7), and the venue split routes by the router's own
/// alias table (obligation 4: `split_aliases` is what the split holds).
fn finish_bn_boot<L: clob_dispatcher::OrderDispatch>(
    d: &mut exec_router::RoutedDispatcher<clob_dispatcher::PaperDispatcher, L>,
    split_aliases: clob_dispatcher::RouteAliases,
    specs: &[exec_router::InstrumentSpec],
) -> Result<(), String> {
    if split_aliases != *d.route_aliases() {
        return Err(String::from(
            "the venue split's alias table is not the router's (obligation 4) — an order could \
             be allowed for one venue and reach another arm",
        ));
    }
    bind_ledger_rows(d, specs, "Binance instrument")?;
    info!(
        instruments = specs.len(),
        "exec: binance instruments bound in the ledger"
    );
    Ok(())
}

/// **XMM XH5b-3** — the loop's line for a shape with slot 6 outermost: the
/// gateway's network and the arms beside it.
fn xmm_line(net: exec_hyperliquid::Network, beside: &str) -> String {
    let n = cli::xmm_live::network_name(net);
    format!(
        "running strategy-set with slot 6 LIVE on the Hyperliquid gateway ({n}) beside {beside} \
         — real {n} orders will be submitted"
    )
}

/// **XMM XH4f — slot 6's last boot step**, after `wire_exec_halts`: the
/// ledger binds the gateway arm's perps as `LAW_LINEAR` rows under the
/// member's engine ids — the rows the router's perp clamps price (XH2-C,
/// `CapPerp`, `MaxResting`).
fn finish_xmm_boot<L: clob_dispatcher::OrderDispatch>(
    d: &mut exec_router::RoutedDispatcher<clob_dispatcher::PaperDispatcher, L>,
    specs: &[exec_router::InstrumentSpec],
) -> Result<(), String> {
    bind_ledger_rows(d, specs, "xmm perp")?;
    info!(
        instruments = specs.len(),
        "exec: xmm perps bound in the ledger"
    );
    Ok(())
}

/// Bind an arm's instrument rows in the ledger, every one or the boot
/// stops (BX6 obligation 7; XMM XH4f).
fn bind_ledger_rows<L: clob_dispatcher::OrderDispatch>(
    d: &mut exec_router::RoutedDispatcher<clob_dispatcher::PaperDispatcher, L>,
    specs: &[exec_router::InstrumentSpec],
    what: &str,
) -> Result<(), String> {
    for spec in specs {
        d.bind_instrument(spec)
            .map_err(|e| format!("the ledger refused {what} {}: {e:?}", spec.sym))?;
    }
    Ok(())
}

#[cfg(feature = "arm-polymarket")]
fn boot_live_dispatcher(
    cfg: &Config,
    tls_config: std::sync::Arc<rustls::ClientConfig>,
) -> Result<LiveDispatcher, &'static str> {
    // Surface the actual ConfigError variant instead of a one-size
    // "missing key?" string. Each branch logs the precise cause so
    // an operator can fix the right thing.
    let secrets = match Secrets::load() {
        Ok(s) => s,
        Err(core_config::ConfigError::Missing(k)) => {
            error!(key = k, "Secrets::load: required env var missing");
            return Err("Secrets::load: required env var missing");
        }
        Err(core_config::ConfigError::Invalid(k)) => {
            error!(
                key = k,
                "Secrets::load: env var present but not parseable (hex length / nibble)"
            );
            return Err("Secrets::load: env var unparseable");
        }
        Err(core_config::ConfigError::Mlock(errno)) => {
            error!(
                errno,
                "Secrets::load: mlock failed — raise RLIMIT_MEMLOCK or run with CAP_IPC_LOCK"
            );
            return Err("Secrets::load: mlock failed");
        }
        Err(core_config::ConfigError::DotenvMissing(path)) => {
            error!(path, "Secrets::load: .env file not found / unreadable");
            return Err("Secrets::load: .env file not found");
        }
    };
    let mut key = [0u8; 32];
    key.copy_from_slice(secrets.signing_key());
    let port = 443u16;
    LiveDispatcher::connect(&cfg.polymarket_clob_host, "/order", port, key, tls_config).map_err(
        |e| {
            error!(error = ?e, "LiveDispatcher::connect failed");
            "LiveDispatcher::connect failed (DNS / cert / key)"
        },
    )
}

/// Boot a [`LiveDispatcher`] wrapped in a [`QueuedDispatcher`].
/// Spawns the worker thread; returns the producer-side handle and
/// the worker's `JoinHandle` so the caller can keep it alive
/// until shutdown.
///
/// **Why queue?** `LiveDispatcher::submit` blocks for one TCP+TLS
/// POST round-trip (~50–100 ms over WAN). The queued path lets
/// the engine fire-and-forget — submits become a single SPSC
/// ring push (~ns) instead of a network round-trip.
#[cfg(feature = "arm-polymarket")]
fn boot_queued_live(
    cfg: &Config,
    tls_config: std::sync::Arc<rustls::ClientConfig>,
) -> Result<
    (
        clob_dispatcher::QueuedDispatcher,
        std::thread::JoinHandle<()>,
    ),
    &'static str,
> {
    let live = boot_live_dispatcher(cfg, tls_config)?;
    let (queued, worker) = clob_dispatcher::QueuedDispatcher::new(live);
    let stop_ref: &'static AtomicBool = &SHUTDOWN;
    let handle = std::thread::Builder::new()
        .name("clob-dispatcher".into())
        .spawn(move || {
            info!("clob-dispatcher worker thread up");
            worker.run(stop_ref);
            info!("clob-dispatcher worker thread exiting");
        })
        .map_err(|_| "spawn clob-dispatcher worker failed")?;
    Ok((queued, handle))
}

/// The recorder build's flag check: `Some(78)` when `run` was given anything
/// a recorder cannot take. `None` in every other build.
fn recorder_refusal(args: &RunArgs) -> Option<ExitCode> {
    if !cli::recorder::BUILD {
        return None;
    }
    let given = [
        ("--live", args.live),
        ("--exec", args.exec.is_some()),
        ("--arm-live", args.arm_live.is_some()),
        ("--pine", args.pine.is_some()),
        ("--artifacts-path", args.artifacts_path.is_some()),
        ("--rules-path", args.rules_path.is_some()),
        ("--hyparb", args.hyparb.is_some()),
        ("--evm-testnet", args.evm_testnet),
        ("--evm-hybrid", args.evm_hybrid),
        ("--xmm", args.xmm.is_some()),
        ("--hcv", args.hcv.is_some()),
        ("--vrp", args.vrp.is_some()),
        ("--xsd", args.xsd.is_some()),
        ("--bin15", args.bin15.is_some()),
        ("--pm15", args.pm15.is_some()),
        ("--pmj", args.pmj.is_some()),
        ("--trend", args.trend.is_some()),
        ("--book", args.book.is_some()),
    ];
    let reason = cli::recorder::check_flags(&args.strategy, &given).err()?;
    error!(reason, "recorder: refused");
    Some(ExitCode::from(78))
}

fn run(args: RunArgs) -> ExitCode {
    // S16-1c (ruling S16-R3): `--strategy` parsed ONCE, here, for every
    // reader below. `Err` is a legacy standalone arm (`rule-tree`, `ev`)
    // or the refusal at the arm match, which logs the error.
    // The recorder build enables no member ([`recorder_refusal`] ran first).
    let set_mask = if cli::recorder::BUILD {
        Ok(0)
    } else {
        strategy_set::parse_strategy(&args.strategy)
    };
    // PVM impl-08 (F19 both ways): a `--strategy` naming slot 8 (pine)
    // gets here only WITH `--pine` (T19), and `--pine` only with a set mask
    // naming pine — the `Cmd::Run` arm refused every other pairing first
    // ([`pine_refusal`]), a legacy `ev` / `rule-tree` with `--pine` included.
    let cfg = match Config::load(args.env_file.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            error!(error = ?e, "config load failed");
            return ExitCode::from(1);
        }
    };

    if cli::recorder::BUILD {
        if let Err(reason) = cli::recorder::check_env(cli::recorder::env_set) {
            error!(reason, "recorder: refused");
            return ExitCode::from(78);
        }
        info!("RECORDER build — feeds and capture only: no strategy, no order path, no key");
    }

    info!(
        build = if cli::recorder::BUILD { "recorder" } else { "trading" },
        arms = %cli::absent::linked_names(),
        "order arms linked beside Hyperliquid's (none at all in the recorder)"
    );
    info!(
        paper = args.paper,
        polymarket = %cfg.polymarket_clob_host,
        binance = %cfg.binance_ws_host,
        alchemy = %cfg.alchemy_host,
        "starting engine"
    );

    if let Err(e) = install_sigint_handler() {
        error!(error = ?e, "SIGINT handler install failed");
        return ExitCode::from(1);
    }

    let tls_config = TlsTransport::default_client_config();

    // -- M1 universe resolution (config file + flag overrides) --
    // Pure precedence law in cli::universe_boot; any failure is a
    // fatal boot error BEFORE side effects (no capture dir, no
    // discovery, no threads).
    let config_src = match cli::universe_boot::read_universe_source(args.universe.as_deref()) {
        Ok(v) => v,
        Err(reason) => {
            error!(reason, "universe config read failed");
            return ExitCode::from(1);
        }
    };
    let boot = match cli::universe_boot::resolve_boot_universe(&cli::universe_boot::UniverseFlags {
        config_src: config_src.as_deref(),
        pm_asset_id: args.polymarket_asset_id.as_deref(),
        pm_sym_id: args.polymarket_sym_id,
        bn_symbol: args.binance_symbol.as_deref(),
        bn_sym_id: args.binance_sym_id,
        okx_symbols: args.okx_symbols.as_deref(),
        deribit_symbols: args.deribit_symbols.as_deref(),
        hl_coins: args.hl_coins.as_deref(),
        okx_depth: args.okx_depth,
        deribit_depth: args.deribit_depth,
        pm_optional: set_mask.as_ref().is_ok_and(|m| cli::universe_boot::polymarket_optional(*m)),
    }) {
        Ok(b) => b,
        Err(reason) => {
            error!(reason, "universe resolution failed");
            return ExitCode::from(1);
        }
    };
    info!(
        from_config = boot.from_config,
        pm_tokens = boot.allocated.pm_tokens.len(),
        bn_spot = boot.allocated.bn_spot.len(),
        bn_usdm = boot.allocated.bn_usdm.len(),
        bn_dated = boot.allocated.bn_dated.len(),
        bn_coinm = boot.allocated.bn_coinm.len(),
        bn_coinm_dated = boot.allocated.bn_coinm_dated.len(),
        pairs = boot.allocated.pairs.len(),
        "universe resolved"
    );
    let pm_ids: Vec<String> = boot
        .allocated
        .pm_tokens
        .iter()
        .map(|t| t.token_id.clone())
        .collect();

    // -- Raw-tap flags (Phase 8e §6.5; fail-fast on a bad spec) --
    let raw_tap_cfg = match cli::parse_raw_tap_flags(
        args.raw_tap.as_deref(),
        &args.raw_tap_mode,
        args.raw_tap_budget_mb,
    ) {
        Ok(c) => c,
        Err(reason) => {
            error!(reason, "bad --raw-tap flags");
            return ExitCode::from(1);
        }
    };
    // VT2: per-venue staleness thresholds (defaults + overrides).
    let stale_after_ms = match cli::parse_stale_after_ms(&args.stale_after_ms) {
        Ok(t) => t,
        Err(reason) => {
            error!(reason, "bad --stale-after-ms flags");
            return ExitCode::from(1);
        }
    };

    // -- Capture run directory (Phase 8e §6.5) --
    // Every spawned ingress's PmlrCapture files land under here; the
    // directory is created now so the first `PmlrCapture::open` below
    // never races its own `create_dir_all`.
    let (run_dir, epoch_ns) = match cli::new_capture_run_dir(&cfg.log_dir) {
        Ok(v) => v,
        Err(e) => {
            error!(error = ?e, dir = %cfg.log_dir, "capture: run directory create failed");
            return ExitCode::from(1);
        }
    };
    info!(dir = %run_dir.display(), "capture: run directory");
    // HK6: a boot that fails before the engine loop removes the directory
    // again if it is still empty (`remove_dir`, never `remove_dir_all`).
    let mut run_dir_guard = cli::RunDirGuard::new(&run_dir);

    // -- Phase-8e boot REST discovery (plan §6.1) --
    // Runs BEFORE any ingress thread spawns: validates every
    // configured symbol against the venue's live universe and (OKX
    // only) builds the discovery-gated symbol table. Any fetch/parse
    // failure is a fatal boot error in both paper and live mode — a
    // venue whose REST is down now would fail its WS subscribe anyway.
    // M1: config-driven boots get the Binance exchangeInfo audit;
    // legacy flag boots keep their historical zero-REST BN behavior.
    let bn_spot_names: Vec<String> = boot
        .allocated
        .bn_spot
        .iter()
        .map(|i| i.name.clone())
        .collect();
    let bn_usdm_names: Vec<String> = boot
        .allocated
        .bn_usdm
        .iter()
        .map(|i| i.name.clone())
        .collect();
    let bn_dated_names: Vec<String> = boot
        .allocated
        .bn_dated
        .iter()
        .map(|i| i.name.clone())
        .collect();
    let bn_coinm_names: Vec<String> = boot
        .allocated
        .bn_coinm
        .iter()
        .map(|i| i.name.clone())
        .collect();
    let bn_coinm_dated_names: Vec<String> = boot
        .allocated
        .bn_coinm_dated
        .iter()
        .map(|i| i.name.clone())
        .collect();
    let bn_discovery_arg = if boot.from_config {
        Some(cli::boot_discovery::BnLists {
            spot: &bn_spot_names,
            usdm: &bn_usdm_names,
            dated: &bn_dated_names,
            coinm: &bn_coinm_names,
            coinm_dated: &bn_coinm_dated_names,
        })
    } else {
        None
    };
    // M2.1: an explicit --deribit-symbols override replaced the whole
    // [deribit] section — an enabled config options policy was dropped
    // with it (M1a override law). Say so loudly.
    if boot.deribit_options_dropped {
        warn!(
            "--deribit-symbols override active — the universe config's deribit options \
             policy is DROPPED for this boot (flag replaces the venue section)"
        );
    }
    if boot.okx_options_dropped {
        warn!(
            "--okx-symbols override active — the universe config's okx options \
             policy is DROPPED for this boot (flag replaces the venue section)"
        );
    }
    if boot.bn_options_dropped {
        warn!(
            "--binance-symbol override active — the universe config's binance options \
             policy is DROPPED for this boot (flag replaces the venue section)"
        );
    }
    // WS9: the Bybit audit runs whenever the section is configured
    // (both boot classes come from the universe file only — no
    // legacy flag lane for the sixth venue).
    let bybit_spot_names: Vec<String> = boot
        .allocated
        .bybit_spot
        .iter()
        .map(|i| i.name.clone())
        .collect();
    let bybit_linear_names: Vec<String> = boot
        .allocated
        .bybit_linear
        .iter()
        .map(|i| i.name.clone())
        .collect();
    let bybit_discovery_arg: Option<(&[String], &[String])> =
        if !bybit_spot_names.is_empty() || !bybit_linear_names.is_empty() {
            Some((&bybit_spot_names, &bybit_linear_names))
        } else {
            None
        };
    // MX6: the MEXC audit + funding seeds run whenever `[mexc]` is
    // configured (config-file only, like Bybit).
    let mexc_spot_names: Vec<String> = boot
        .allocated
        .mexc_spot
        .iter()
        .map(|i| i.name.clone())
        .collect();
    let mexc_perp_names: Vec<String> = boot
        .allocated
        .mexc_perp
        .iter()
        .map(|i| i.name.clone())
        .collect();
    let mexc_discovery_arg: Option<(&[String], &[String])> =
        if !mexc_spot_names.is_empty() || !mexc_perp_names.is_empty() {
            Some((&mexc_spot_names, &mexc_perp_names))
        } else {
            None
        };
    // E1: the execution route table. Resolved HERE — before the boot
    // discovery, the metric registry, before any socket opens — for two
    // reasons. (1) The registry is boot-only-insertion, and whether
    // the `engine_exec_*` family exists at all depends on this
    // artifact: no `--exec` registers NOTHING, which is what keeps
    // `/metrics` byte-identical to a pre-E1 binary. (2) A disagreement
    // between the two arming switches, or a live slot with no compiled
    // arm, should abort before the engine has done anything at all,
    // not after it is already streaming six venues.
    // E6: parsed HERE, beside the artifact, for the same reason — a
    // malformed kill switch must abort the boot, not be discovered at
    // the moment someone reaches for it.
    let halt_mask = match args
        .halt_slot
        .as_deref()
        .map_or(Ok(0), cli::exec_boot::parse_halt_slots)
    {
        Ok(m) => m,
        Err(reason) => {
            error!(reason, "exec: --halt-slot refused — boot aborted");
            return ExitCode::from(1);
        }
    };
    // Said out loud rather than refused. An operator reaching for the
    // kill switch on a boot that has no route table has asked for
    // something that is already true — every slot is paper and
    // nothing can reach a venue — and refusing to start would be
    // punishing them for asking for MORE safety. Staying silent would
    // be worse: it would let them believe a switch fired that did not.
    if halt_mask != 0 && args.exec.is_none() {
        warn!(
            halted = %cli::exec_boot::render_slot_mask(halt_mask),
            "--halt-slot named slots but there is no --exec artifact: \
             every slot is already paper and no order can reach a venue, \
             so this flag halted nothing"
        );
    }
    #[cfg(feature = "profile-recorder")]
    let exec_boot: Option<cli::exec_boot::ExecBoot> = None;
    #[cfg(not(feature = "profile-recorder"))]
    let exec_boot = match cli::exec_boot::resolve(args.exec.as_deref(), args.arm_live.as_deref()) {
        Ok(e) => e,
        Err(reason) => {
            error!(reason, "exec: artifact refused — boot aborted");
            return ExitCode::from(1);
        }
    };
    // PM15-6c: slot 9's gateway reads every window discovery finds — the
    // tee's two ends, when slot 9 is live (the producer into the PM15
    // ingress's spawn, the consumer into slot 9's arm).
    let (mut pm15_tee_tx, mut pm15_tee_rx) = if exec_boot
        .as_ref()
        .is_some_and(cli::exec_boot::ExecBoot::pm15_live)
    {
        let (t, r) = cli::pm15_live::spec_tee();
        (Some(t), Some(r))
    } else {
        (None, None)
    };
    // PMJ J16: slot 11's jup-gw reads every window the 5-minute discovery
    // finds — the tee's two ends, when slot 11 is live (none on paper).
    let (mut pmj_tee_tx, mut pmj_tee_rx) = if exec_boot
        .as_ref()
        .is_some_and(cli::exec_boot::ExecBoot::pmj_live)
    {
        let (t, r) = cli::pmj_live::spec_tee();
        (Some(t), Some(r))
    } else {
        (None, None)
    };
    // (BX9: before the discovery too — a live Binance arm's options held
    // outside the chain join it right after the discovery, before any
    // table is built from the chain: the R3 ruling.)
    // BX9 (the zero-copy review's ZC2-6): a live Binance arm's
    // configuration — its keys — built ONCE, here: lent to the held read
    // below, then owned by the arm's boot. A second build would stage the
    // secrets again, and its drop `munlock` their pages.
    let mut bn_arm_cfg = match exec_boot.as_ref().and_then(|b| b.binance_slot().and(b.binance.as_ref())) {
        Some(b) => match cli::bn_live::arm_config(b) {
            Ok(c) => Some(c),
            Err(reason) => {
                error!(reason, "binance: the arm cannot be configured — boot aborted");
                return ExitCode::from(1);
            }
        },
        None => None,
    };
    let discovery = match cli::boot_discovery::run_all(
        &cfg,
        &tls_config,
        boot.okx_spec.as_deref(),
        &boot.okx_options,
        boot.deribit_spec.as_deref(),
        &boot.deribit_options,
        boot.hl_spec.as_deref(),
        bn_discovery_arg,
        &boot.bn_options,
        bybit_discovery_arg,
        mexc_discovery_arg,
        &boot.hypercall_options,
        &pm_ids,
    ) {
        Ok(o) => o,
        Err(reason) => {
            error!(reason, "boot discovery failed");
            return ExitCode::from(1);
        }
    };
    if discovery.any_missing {
        if args.live {
            error!(
                "discovery: configured symbol(s) missing from venue universe — refusing to start live"
            );
            return ExitCode::from(1);
        }
        warn!(
            "discovery: configured symbol(s) missing from venue universe — continuing in paper mode"
        );
    }
    // PVM impl-08 T19 (pin:08-facts-from-discovery): slot 8's facts come from THIS discovery;
    // the member is configured at the engine loop. A missing fact refuses the boot here, before
    // any ingress thread exists.
    let pine_boot = match args.pine.as_deref() {
        None => None,
        Some(manifest) => {
            let home = std::env::var_os("HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| std::path::PathBuf::from("."));
            let pine_dir = home.join("multivenue").join("pine");
            let flags = cli::pine_boot::PineFlags {
                manifest: manifest.to_path_buf(),
                tape: args.pine_tape,
                bars_root: args
                    .pine_bars
                    .clone()
                    .unwrap_or_else(|| pine_dir.join("bars")),
                pine_dir,
            };
            let facts = cli::pine_boot::DiscoveredFacts {
                hl_sz_decimals: &discovery.hl_sz_decimals,
                bn_usdm: &discovery.bn_fapi_rows,
                bn_spot: &discovery.bn_spot_rows,
            };
            // impl-08 §3.6 (risk review r15): the RESOLVED artifact — no second read.
            match cli::pine_boot::build(
                &flags,
                exec_boot.as_ref(),
                |k| cli::pine_boot::resolve_key(&boot.allocated, k),
                &facts,
            ) {
                Ok(mut b) => {
                    // R5/R6: the boot record and the delivery journal live in the run dir.
                    b.run_dir = Some(run_dir.clone());
                    b.run_epoch_ns = epoch_ns;
                    Some(b)
                }
                Err(reason) => {
                    error!(reason, "pine: slot 8 refused — boot aborted");
                    return ExitCode::from(1);
                }
            }
        }
    };
    // PVM B'1 T5 (impl-Bp §4.1 item 3): the pine slot's Trade routes, resolved before any
    // ingress spawns. Without `--pine` (F19: pine not in the mask) every lane gets the empty
    // route and every spawn's mask is the head's bit for bit; a route symbol on a lane without
    // Trade capture refuses the boot with 6006.
    let trade_routes = match cli::trade_route::boot_routes(
        pine_boot.as_ref().map(|b| &b.cfg.manifest),
        &boot.allocated,
    ) {
        Ok(r) => r,
        Err(refusal) => {
            error!(%refusal, "pine: Trade route refused — boot aborted");
            return ExitCode::from(1);
        }
    };
    // BX9 (Q-5; the R3 ruling 2026-10-11): the options a live Binance
    // arm's account holds OUTSIDE the paper-selected chain join it here —
    // before the manifests, the descriptor table and the options lane's
    // mark table are built from the chain — so the lane prices them and
    // the arm binds them under the same ids. One signed read
    // (`GET /eapi/v1/position`, the options HMAC key); none without a live
    // options arm.
    let mut discovery = discovery;
    if let (Some(eb), Some(bn_cfg)) = (exec_boot.as_ref(), bn_arm_cfg.as_ref()) {
        let selected = discovery.bn_options.len();
        let universe = std::mem::take(&mut discovery.bn_option_universe);
        match cli::bn_live::options_held_outside(
            eb,
            bn_cfg,
            &mut discovery.bn_options,
            &mut discovery.bn_option_rows,
            &universe,
            std::sync::Arc::clone(&tls_config),
        ) {
            Ok(n) => {
                for (symbol, sym) in &discovery.bn_options[selected..] {
                    info!(symbol = %symbol, sym, "binance: an option held outside the chain joins it (Q-5)");
                }
                info!(joined = n, chain = discovery.bn_options.len(), "binance: the options chain with the options held");
            }
            Err(reason) => {
                error!(reason, "binance: the options held could not be read — boot aborted");
                return ExitCode::from(1);
            }
        }
    }
    // The universe's one use is the join above: dropped here, every boot.
    drop(std::mem::take(&mut discovery.bn_option_universe));

    // -- M2-close: options manifest (per-run sym → instrument-name
    // sidecar; docs/wire-format.md "Capture files"). Options ordinals
    // reshuffle per boot by design — offline venue+descriptor
    // consumers (§9.8 IV digest, M4 shadow-P&L) resolve through this
    // file. Written only when the boot selected ≥ 1 option; a write
    // failure is fatal like the run-dir create above (a boot that
    // cannot write its own capture dir must not trade on it).
    let options_manifest = cli::options_manifest::render(
        &discovery.deribit_options,
        &discovery.okx_options,
        &discovery.bn_options,
        &discovery.hypercall_options,
    );
    if !options_manifest.is_empty() {
        let manifest_path = run_dir.join(cli::options_manifest::OPTIONS_MANIFEST_FILE);
        if let Err(e) = std::fs::write(&manifest_path, &options_manifest) {
            error!(error = ?e, path = %manifest_path.display(), "capture: options-manifest write failed");
            return ExitCode::from(1);
        }
        info!(
            path = %manifest_path.display(),
            rows = discovery.deribit_options.len()
                + discovery.okx_options.len()
                + discovery.bn_options.len()
                + discovery.hypercall_options.len(),
            "capture: options manifest written"
        );
    }
    // M4.2 (D3): the FULL instrument manifest — every allocated
    // instrument, final §9.4 descriptors, written on EVERY boot (the
    // options file above stays one release for pre-D3 readers).
    let instrument_manifest = cli::options_manifest::render_instruments(
        &boot.allocated,
        &discovery.deribit_options,
        &discovery.okx_options,
        &discovery.bn_options,
        &discovery.hypercall_options,
    );
    {
        let manifest_path = run_dir.join(cli::options_manifest::INSTRUMENT_MANIFEST_FILE);
        if let Err(e) = std::fs::write(&manifest_path, &instrument_manifest) {
            error!(error = ?e, path = %manifest_path.display(), "capture: instrument-manifest write failed");
            return ExitCode::from(1);
        }
        info!(
            path = %manifest_path.display(),
            rows = instrument_manifest.lines().count(),
            "capture: instrument manifest written"
        );
    }

    // -- Resolve endpoints --
    // Path fixed 2026-08-14 (8d live test): the real-time host serves the
    // market channel at `/ws/market`; `/ws/` returns HTTP 404.
    // With no market (the recorder build) nothing connects, so nothing is
    // looked up: some networks refuse this name.
    let pm_ep = if boot.allocated.pm_tokens.is_empty() {
        None
    } else {
        match WssEndpoint::resolve(&cfg.polymarket_clob_host, 443, "/ws/market") {
            Ok(e) => Some(e),
            Err(e) => {
                error!(error = ?e, "polymarket DNS failed");
                return ExitCode::from(1);
            }
        }
    };
    // (Binance endpoint resolution happens at spawn below — the M1
    // multi lane resolves per slot inside its thread.)

    // -- OKX boot config (Phase 8b; venue is opt-in) --
    // Host (+ optional :port) is now `cfg.okx_ws_host` (Phase 8e §9 —
    // closes the 8b deferral); the WS path stays a cli const. The
    // symbol table comes straight from `discovery.okx_table` — it's
    // already discovery-gated (built above).
    const OKX_WS_PATH: &str = "/ws/v5/public";
    let okx_boot = match discovery.okx_table {
        Some(symbols) => {
            let (okx_host, okx_port) = match cli::split_host_port(&cfg.okx_ws_host, 8443) {
                Ok(v) => v,
                Err(reason) => {
                    error!(reason, host = %cfg.okx_ws_host, "bad okx_ws_host");
                    return ExitCode::from(1);
                }
            };
            let okx_ep = match WssEndpoint::resolve(okx_host, okx_port, OKX_WS_PATH) {
                Ok(e) => e,
                Err(e) => {
                    error!(error = ?e, "okx DNS failed");
                    return ExitCode::from(1);
                }
            };
            Some((symbols, okx_ep))
        }
        None => None,
    };

    // -- Deribit boot config (Phase 8c; venue is opt-in) --
    // Host is now `cfg.deribit_ws_host` (closes the 8c deferral); WS
    // path stays a cli const. Symbol table building is unaffected by
    // discovery (unlike OKX it needs no per-instrument `instType`).
    const DERIBIT_WS_PATH: &str = "/ws/api/v2";
    // M2.1/WS6: the venue boots when static instruments are
    // configured OR the discovered options chain is non-empty OR
    // combos are configured (each alone is a valid universe).
    let deribit_spec_trim = boot
        .deribit_spec
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if boot.deribit_combos_dropped {
        warn!(
            "--deribit-symbols override active — the universe config's [deribit] combos \
             list is DROPPED for this boot (flag replaces the venue section)"
        );
    }
    let deribit_boot = if deribit_spec_trim.is_some()
        || !discovery.deribit_options.is_empty()
        || !boot.allocated.deribit_combos.is_empty()
    {
        let mut symbols = match deribit_spec_trim {
            Some(spec) => match cli::build_deribit_symbol_table(spec) {
                Ok(t) => t,
                Err(reason) => {
                    error!(reason, spec, "bad --deribit-symbols");
                    return ExitCode::from(1);
                }
            },
            None => ingress_deribit::DeribitSymbolTable::new(),
        };
        // Discovered capped chain appends AFTER the static block
        // (quote + ticker rows; ordinals already allocated in
        // discovery).
        if let Err(reason) =
            cli::extend_deribit_table_with_options(&mut symbols, &discovery.deribit_options)
        {
            error!(
                reason,
                selected = discovery.deribit_options.len(),
                "deribit options chain table build failed"
            );
            return ExitCode::from(1);
        }
        // WS6: configured combos append LAST (quote-only rows; own
        // ordinal block from allocation). No REST validation — the
        // subscribe echo is the validator (a misspelled combo never
        // echoes ⇒ boot fail-fast at first verification).
        let combo_pairs: Vec<(String, core_types::SymbolId)> = boot
            .allocated
            .deribit_combos
            .iter()
            .map(|i| (i.name.clone(), i.sym))
            .collect();
        if let Err(reason) = cli::extend_deribit_table_with_combos(&mut symbols, &combo_pairs) {
            error!(
                reason,
                combos = combo_pairs.len(),
                "deribit combos table build failed"
            );
            return ExitCode::from(1);
        }
        if !combo_pairs.is_empty() {
            info!(
                combos = combo_pairs.len(),
                "deribit: option combos wired (quote-only BBO capture; WS6)"
            );
        }
        let (deribit_host, deribit_port) = match cli::split_host_port(&cfg.deribit_ws_host, 443) {
            Ok(v) => v,
            Err(reason) => {
                error!(reason, host = %cfg.deribit_ws_host, "bad deribit_ws_host");
                return ExitCode::from(1);
            }
        };
        let deribit_ep = match WssEndpoint::resolve(deribit_host, deribit_port, DERIBIT_WS_PATH) {
            Ok(e) => e,
            Err(e) => {
                error!(error = ?e, "deribit DNS failed");
                return ExitCode::from(1);
            }
        };
        Some((symbols, deribit_ep))
    } else {
        None
    };

    // -- Hyperliquid boot config (Phase 8d; venue is opt-in) --
    // Host is now `cfg.hyperliquid_ws_host` (closes the 8d deferral);
    // WS path stays a cli const. Coin table building is unaffected by
    // discovery (unlike OKX it needs no per-coin metadata).
    const HL_WS_PATH: &str = "/ws";
    let hl_boot = match boot.hl_spec.as_deref().map(str::trim) {
        Some(spec) if !spec.is_empty() => {
            let mut coins = match cli::build_hl_coin_table(spec) {
                Ok(t) => t,
                Err(reason) => {
                    error!(reason, spec, "bad --hl-coins");
                    return ExitCode::from(1);
                }
            };
            // BIN15 O2: reserve the rolling families' slots AFTER the
            // configured coins, so no configured sym moves.
            let families = match cli::build_hl_families(&boot.hl_rolling, &mut coins) {
                Ok(t) => t,
                Err(reason) => {
                    error!(reason, "bad [hyperliquid] rolling");
                    return ExitCode::from(1);
                }
            };
            let (hl_host, hl_port) = match cli::split_host_port(&cfg.hyperliquid_ws_host, 443) {
                Ok(v) => v,
                Err(reason) => {
                    error!(reason, host = %cfg.hyperliquid_ws_host, "bad hyperliquid_ws_host");
                    return ExitCode::from(1);
                }
            };
            let hl_ep = match WssEndpoint::resolve(hl_host, hl_port, HL_WS_PATH) {
                Ok(e) => e,
                Err(e) => {
                    error!(error = ?e, "hyperliquid DNS failed");
                    return ExitCode::from(1);
                }
            };
            // The `/info` endpoint a reconnect re-discovers retired
            // families' successors on (2026-09-26 reconnect-loop fix) —
            // resolved here, once, like the WS host: the ingress thread
            // never runs a DNS lookup.
            let (api_host, api_port) = match cli::split_host_port(&cfg.hyperliquid_api_host, 443) {
                Ok(v) => v,
                Err(reason) => {
                    error!(reason, host = %cfg.hyperliquid_api_host, "bad hyperliquid_api_host");
                    return ExitCode::from(1);
                }
            };
            let hl_info_ep = match WssEndpoint::resolve(api_host, api_port, "/info") {
                Ok(e) => e,
                Err(e) => {
                    error!(error = ?e, "hyperliquid /info DNS failed");
                    return ExitCode::from(1);
                }
            };
            Some((coins, families, hl_ep, hl_info_ep))
        }
        _ => None,
    };

    // -- 8g §4.3: boot-universe snapshot for the ruleset validator --
    // Built ONCE here — after 8e discovery gated the venue tables,
    // before any ingress thread spawns (the tables move into their
    // spawn calls below). Sorted strict-ascending, deduped; feeds
    // `spawn_ai` → `RulesetSidePath` (§4.2 rule-6 membership checks).
    // M1: spawn-aligned — every PM token + every Binance instrument
    // (spot + USDS-M, BX2: + COIN-M) this boot wires.
    let pm_syms: Vec<core_types::SymbolId> =
        boot.allocated.pm_tokens.iter().map(|t| t.sym).collect();
    let bn_syms: Vec<core_types::SymbolId> = boot
        .allocated
        .bn_spot
        .iter()
        .chain(boot.allocated.bn_usdm.iter())
        .chain(boot.allocated.bn_dated.iter())
        .chain(boot.allocated.bn_coinm.iter())
        .chain(boot.allocated.bn_coinm_dated.iter())
        .map(|i| i.sym)
        .collect();
    // MX6 (ruling Q-MX6): every MEXC instrument this boot allocates
    // is addressable by AI rulesets (spot + perp).
    let mexc_syms: Vec<core_types::SymbolId> = boot
        .allocated
        .mexc_spot
        .iter()
        .chain(boot.allocated.mexc_perp.iter())
        .map(|i| i.sym)
        .collect();
    // O-HC17: every Hypercall option the boot selected is addressable by
    // AI rulesets (signal / reference legs); the `hypercall-idx:<U>`
    // index syms stay out (caps 0). HK-R4: every Binance option the boot
    // selected too — signal legs only, an order on one unroutable
    // (`core_fill::signal_only_sym`).
    let option_syms: Vec<core_types::SymbolId> = discovery
        .hypercall_options
        .iter()
        .map(|o| o.1)
        .chain(discovery.bn_options.iter().map(|o| o.1))
        .collect();
    let ai_universe = cli::build_ai_universe(
        &pm_syms,
        &bn_syms,
        okx_boot.as_ref().map(|(t, _)| t),
        deribit_boot.as_ref().map(|(t, _)| t),
        hl_boot.as_ref().map(|(t, _f, _e, _i)| t),
        &mexc_syms,
        &option_syms,
    );
    // VM2 V4 (D-6): the live descriptor→(sym, caps) table for the v2
    // grammar's stage-time resolution — same allocation truth as the
    // instrument manifest.
    let descriptor_entries = cli::options_manifest::build_descriptor_entries(
        &boot.allocated,
        &discovery.deribit_options,
        &discovery.okx_options,
        &discovery.bn_options,
        &discovery.hypercall_options,
        boot.okx_depth,
        boot.deribit_depth,
    );
    // BOOK: what the guard over every strategy leaves alone.
    let not_usd: Vec<core_types::SymbolId> = descriptor_entries
        .iter()
        .filter(|e| cli::book_boot::not_usd(&e.0))
        .map(|e| e.1)
        .collect();
    let ai_descriptors = std::sync::Arc::new(ingress_ai::DescriptorTable::from_entries(descriptor_entries));
    info!(
        symbols = ai_universe.len(),
        "ai: ruleset boot-universe snapshot built"
    );

    // -- Allocate rings + split into producer/consumer halves --
    //
    // Phase 8a lane layout: rings.tick is indexed by VenueId
    // (0=PM, 1=BN, 2=OKX, 3=Deribit, 4=HL). Lane 2 gains its
    // producer below when `--okx-symbols` is set (Phase 8b),
    // lane 3 when `--deribit-symbols` is set (Phase 8c) and
    // lane 4 when `--hl-coins` is set (Phase 8d); an unspawned
    // venue's producer is deliberately dropped, leaving a
    // permanently-empty ring the engine drains for two atomic
    // loads per iteration (§3.3). Fill-lane producers arrive with
    // the venue dispatchers in 8j; paper fills flow through the
    // engine's dispatcher pump (D3).
    let rings = Rings::new();
    let (pm_prod, pm_lane_cons) = rings.tick[0].clone().split();
    let (bn_prod, bn_lane_cons) = rings.tick[1].clone().split();
    let (okx_prod, okx_lane_cons) = rings.tick[2].clone().split();
    let (deribit_prod, deribit_lane_cons) = rings.tick[3].clone().split();
    let (hl_prod, hl_lane_cons) = rings.tick[4].clone().split();
    // WS9: lane 5 = Bybit (VenueId 6 — lane≠venue past Ai, see
    // engine::tick_lane_of).
    let (bybit_prod, bybit_lane_cons) = rings.tick[5].clone().split();
    // MX2: lane 6 = MEXC (VenueId 7, engine::tick_lane_of).
    let (mexc_prod, mexc_lane_cons) = rings.tick[6].clone().split();
    // HC1: lane 7 = Hypercall (VenueId 9 — HyperEvm, 8, has no tick
    // lane; engine::tick_lane_of).
    let (hypercall_prod, hypercall_lane_cons) = rings.tick[7].clone().split();
    // PM15: lane 8 = the Polymarket rolling families (engine::PM15_LANE —
    // venue byte Polymarket, wired by index).
    let (pm15_prod, pm15_lane_cons) = rings.tick[engine::PM15_LANE].clone().split();
    // PMJ J1b: lane 9 = the Polymarket 5-minute families (engine::PM5_LANE).
    let (pm5_prod, pm5_lane_cons) = rings.tick[engine::PM5_LANE].clone().split();
    // WS10-A: venue-event lanes, tick-lane indexing. Producers ride
    // into the four funding-capable venue spawns; PM (0) and the
    // spare lane 4 producer for HL are dropped — HL carries premium
    // inside its AssetCtx capture events and gains a lane push only
    // when a funding-bearing channel exists for it.
    let (bn_event_prod, bn_event_cons) = rings.event[1].clone().split();
    let (okx_event_prod, okx_event_cons) = rings.event[2].clone().split();
    let (deribit_event_prod, deribit_event_cons) = rings.event[3].clone().split();
    let (bybit_event_prod, bybit_event_cons) = rings.event[5].clone().split();
    let (mexc_event_prod, mexc_event_cons) = rings.event[6].clone().split();
    let (hypercall_event_prod, hypercall_event_cons) = rings.event[7].clone().split();
    let (_pm_event_prod, pm_event_cons) = rings.event[0].clone().split();
    // VM2 V2: HL gained its event lane — funding rides AssetCtx.
    let (hl_event_prod, hl_event_cons) = rings.event[4].clone().split();
    // PM15: the rolling families' roll, order law and Chainlink mark.
    let (pm15_event_prod, pm15_event_cons) = rings.event[engine::PM15_LANE].clone().split();
    // PMJ J1b: the 5-minute families' roll, order law and Chainlink mark.
    let (pm5_event_prod, pm5_event_cons) = rings.event[engine::PM5_LANE].clone().split();
    let event_lane_cons = [
        pm_event_cons,
        bn_event_cons,
        okx_event_cons,
        deribit_event_cons,
        hl_event_cons,
        bybit_event_cons,
        mexc_event_cons,
        hypercall_event_cons,
        pm15_event_cons,
        pm5_event_cons,
    ];
    // WS10-B: depth lanes (engine::depth_lane_of order — okx 0,
    // deribit 1). Producers ride into the two depth-capable spawns.
    let (okx_depth_prod, okx_depth_cons) = rings.depth[0].clone().split();
    let (deribit_depth_prod, deribit_depth_cons) = rings.depth[1].clone().split();
    // PMJ J8: the rolling legs' depth lanes — the paper fill law's levels.
    let (pm15_depth_prod, pm15_depth_cons) = rings.depth[engine::PM15_DEPTH_LANE].clone().split();
    let (pm5_depth_prod, pm5_depth_cons) = rings.depth[engine::PM5_DEPTH_LANE].clone().split();
    let depth_lane_cons = [okx_depth_cons, deribit_depth_cons, pm15_depth_cons, pm5_depth_cons];
    // VM2 V2: options-summary lanes (engine::opt_lane_of order —
    // okx 0, deribit 1, binance 2, hypercall 3 — HC1). Producers ride
    // into the options-capable spawns.
    let (okx_opt_prod, okx_opt_cons) = rings.opt[0].clone().split();
    let (deribit_opt_prod, deribit_opt_cons) = rings.opt[1].clone().split();
    let (bn_opt_prod, bn_opt_cons) = rings.opt[2].clone().split();
    let (hypercall_opt_prod, hypercall_opt_cons) = rings.opt[3].clone().split();
    let opt_lane_cons = [
        okx_opt_cons,
        deribit_opt_cons,
        bn_opt_cons,
        hypercall_opt_cons,
    ];
    let (rpc_prod, rpc_cons) = rings.rpc_signal.clone().split();
    let (hyperevm_prod, hyperevm_cons) = rings.hyperevm_signal.clone().split();
    // XMM XH1: the trade lane — Hyperliquid prints, pushed by the HL
    // ingress thread after their capture. Dropped with the HL producers
    // when no coin is subscribed (the unspawned-venue shape, §3.3).
    let (trade_prod, trade_cons) = rings.trade.clone().split();
    // E7: lane 3 (`engine::fill_lane_of(Hyperliquid)`) finally has a
    // producer — the live arm's user-event pump. Until E7 every lane's
    // producer was dropped here, so the E6 exposure ledger and the
    // `on_fill_booked` ordering were reachable only from tests.
    let (mut hl_fill_prod, mut bn_fill_prod, fill_lane_cons) = {
        let (_f0p, f0) = rings.fill[0].clone().split();
        let (_f1p, f1) = rings.fill[1].clone().split();
        let (_f2p, f2) = rings.fill[2].clone().split();
        let (f3p, f3) = rings.fill[3].clone().split();
        // BX3/BX6: lane 4 is the Binance gateway's (plan §3.1). Its
        // producer goes to the gateway when a Binance slot is armed, and
        // is dropped (the engine reads the lane empty) otherwise.
        let (f4p, f4) = rings.fill[4].clone().split();
        (Some(f3p), Some(f4p), [f0, f1, f2, f3, f4])
    };
    // AI command lane (Phase 8f). The producer half feeds the
    // `ingress-ai` thread (spawned below, gated on
    // AI_INGRESS_HMAC_KEY); when the key is absent the producer is
    // dropped and the engine's AI lane reads permanently empty — the
    // §3.3 unspawned shape.
    let (ai_prod, ai_lane_cons) = rings.ai.clone().split();
    let ai_status = std::sync::Arc::new(cli::AiIngressStatus::new());
    // Ruleset-table handoff ring (Phase 8g §6, item 7): the producer
    // half rides with the AI lane into `spawn_ai`; the consumer half
    // rides in `Consumers` to the engine, which pops it immediately
    // before the AI-cmd drain each iteration and lends each slot in
    // place to the strategy's `on_ruleset_table` hook (→ the set's vm
    // member, whose copy into its staged buffer is documented copy #2).
    // Key-unset boots drop the producer and the lane reads empty
    // forever (§3.3 unspawned shape).
    let (ruleset_table_prod, ruleset_table_cons) = rings.ruleset_tables.clone().split();

    // -- Per-ingress status slots (D7) --
    let statuses = std::sync::Arc::new(cli::IngressStatusSet::new());
    let mut handles: Vec<std::thread::JoinHandle<()>> = Vec::new();

    // -- Build observability surfaces --
    // Built here (before any ingress thread spawns) rather than after
    // — Part B.4's two §6.5 capture gauges are set from inside each
    // spawn wrapper thread itself, so the registry + gauge ids must
    // already exist at spawn time.
    // XMM XH5b-3: slot 6's gateway beside a mainnet-only arm (slot 0, a live
    // Binance slot) on mainnet alone — its network is the market data's (LAW
    // E-4), which the artifact does not state: asked before any arm boots.
    if let Some(b) = &exec_boot {
        let md_mainnet = cli::xmm_live::md_network(&cfg.hyperliquid_ws_host)
            == Some(exec_hyperliquid::Network::Mainnet);
        if let Err(reason) = b.check_gateway_network(md_mainnet) {
            error!(reason, "exec: artifact refused — boot aborted");
            join_reverse(handles);
            return ExitCode::from(1);
        }
    }
    let exec_modes = exec_boot.as_ref().map(|b| {
        let mut m = [0u8; clob_dispatcher::EXEC_COUNTER_SLOTS];
        for (slot, dst) in m.iter_mut().enumerate() {
            *dst = b
                .route
                .mode_at(slot)
                .unwrap_or(exec_router::ExecMode::Paper)
                .as_u8();
        }
        cli::ExecObs {
            modes: m,
            binance: b.binance_slot().is_some(),
            gateway: b.gateway_live().is_some() || b.bin15_gateway_live(),
        }
    });
    // BX6: a live slot names binance — its arm reads the marks (O-BX29).
    let bn_armed = exec_boot
        .as_ref()
        .is_some_and(|b| b.binance_slot().is_some());
    let enable_metrics = args.metrics || args.tui;
    let obs = match Observability::build(enable_metrics, exec_modes) {
        // RG6: the `/state` boot identity (pid, anchor, binary link
        // time, git sha, run dir, `--strategy`); masks + regime hash
        // are stamped by the set arm below.
        Ok(o) => o
            .with_ingress_statuses(statuses.clone())
            // `boot.paper` feeds `/state`, the TUI and the 9292
            // dashboard, and is documented "1 = paper mode (no live
            // dispatcher)". `--exec` can arm a slot without ever
            // setting `--live`, so asking `!args.live` alone would
            // report PAPER on an engine that is routing real orders.
            .with_boot_info(boot_info(
                &run_dir,
                epoch_ns,
                &args.strategy,
                !args.live && !exec_boot.as_ref().is_some_and(cli::exec_boot::ExecBoot::any_live),
            )),
        Err(reason) => {
            error!(reason, "observability build failed");
            join_reverse(handles);
            return ExitCode::from(1);
        }
    };
    // PVM impl-08 T17: the `engine_pine_*` family, on a pine boot only.
    let obs = if pine_boot.is_some() {
        match obs.with_pine_metrics() {
            Ok(o) => o,
            Err(reason) => {
                error!(reason, "pine: metrics registration failed");
                join_reverse(handles);
                return ExitCode::from(1);
            }
        }
    } else {
        obs
    };
    // Resolve latency-dump destination. Defaults to
    // `<cfg.log_dir>/latency` so an operator who already set
    // `MULTIVENUE_LOG_DIR` doesn't need a second flag.
    let latency_dump_dir = args
        .latency_dump_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from(format!("{}/latency", cfg.log_dir)));
    let mut obs = obs.with_latency_dump(LatencyDump::from_secs(
        latency_dump_dir.clone(),
        args.latency_dump_secs,
    ));
    // XMM XH4f (D11): the gateway arm's tell — slot 6's when slot 6 is live
    // on its gateway, slot 3's when slot 3 is (XMM XH4i-5; never both).
    obs.xmm_gateway_tell = exec_boot.as_ref().and_then(|b| {
        if b.gateway_live().is_some() {
            Some(cli::xmm_live::shutdown_tell_path(&b.path))
        } else if b.bin15_gateway_live() {
            Some(cli::bin15_live::shutdown_tell_path(&b.path))
        } else {
            None
        }
    });
    if args.latency_dump_secs > 0 {
        info!(
            secs = args.latency_dump_secs,
            dir = %latency_dump_dir.display(),
            "latency dump enabled"
        );
    }

    // §6.1 boot-discovery coverage gauges — static boot-time counts,
    // set once (not mirrored on a cadence like the §6.4 counters).
    if let (Some(reg), Some(ids)) = (obs.metrics.as_ref(), obs.counter_ids.as_ref()) {
        reg.gauge(ids.coverage_pm)
            .set(discovery.pm.configured as i64);
        reg.gauge(ids.coverage_okx)
            .set(discovery.okx.map(|c| c.configured).unwrap_or(0) as i64);
        reg.gauge(ids.coverage_deribit)
            .set(discovery.deribit.map(|c| c.configured).unwrap_or(0) as i64);
        reg.gauge(ids.coverage_hyperliquid)
            .set(discovery.hl.map(|c| c.configured).unwrap_or(0) as i64);
        reg.gauge(ids.coverage_binance)
            .set(discovery.bn.map(|c| c.configured).unwrap_or(0) as i64);
        reg.gauge(ids.coverage_bybit)
            .set(discovery.bybit.map(|c| c.configured).unwrap_or(0) as i64);
        reg.gauge(ids.coverage_mexc)
            .set(discovery.mexc.map(|c| c.configured).unwrap_or(0) as i64);
        reg.gauge(ids.coverage_hypercall)
            .set(discovery.hypercall.map(|c| c.configured).unwrap_or(0) as i64);
        // M2.1/M2.2/M2.4: capped options chain sizes this boot
        // (0 = lane off).
        reg.gauge(ids.deribit_options_selected)
            .set(discovery.deribit_options.len() as i64);
        reg.gauge(ids.okx_options_selected)
            .set(discovery.okx_options.len() as i64);
        reg.gauge(ids.binance_options_selected)
            .set(discovery.bn_options.len() as i64);
        reg.gauge(ids.hypercall_options_selected)
            .set(discovery.hypercall_options.len() as i64);
    }

    // Per-venue (registry, gauge-ids) pair for the §6.5 capture
    // metrics — `None` end-to-end when `--metrics`/`--tui` are off.
    let capture_metrics_for = |ids: Option<cli::CaptureGaugeIds>| -> cli::CaptureMetrics {
        match (obs.metrics.as_ref(), ids) {
            (Some(reg), Some(ids)) => Some((reg.clone(), ids)),
            _ => None,
        }
    };

    // -- Spawn ingress threads --

    // D1 fix + M1 multi-market: the PM symbol map carries EVERY
    // configured token id → sym pair. Venue-wide REST discovery
    // (above) validated each against the live venue.
    if let (Some(first), Some(pm_ep)) = (boot.allocated.pm_tokens.first(), pm_ep) {
        let pm_map = ingress_polymarket::run_loop::SymbolMap::from_pairs(
            boot.allocated
                .pm_tokens
                .iter()
                .map(|t| (t.token_id.clone().into_bytes(), t.sym)),
        );
        info!(
            markets = boot.allocated.pm_tokens.len(),
            first_sym = first.sym,
            "polymarket: symbol map configured"
        );
        let pm_id_bytes: Vec<Vec<u8>> = boot
            .allocated
            .pm_tokens
            .iter()
            .map(|t| t.token_id.clone().into_bytes())
            .collect();
        let pm_handle = match spawn_polymarket(
            pm_ep,
            tls_config.clone(),
            pm_map,
            pm_id_bytes,
            stale_after_ms[core_types::VenueId::Polymarket as usize],
            pm_prod,
            statuses.polymarket.clone(),
            1,
            &run_dir,
            epoch_ns,
            raw_tap_cfg.pm,
            capture_metrics_for(obs.counter_ids.as_ref().map(|c| c.capture_pm)),
        ) {
            Ok(h) => h,
            Err(e) => {
                error!(error = ?e, "polymarket: capture open failed");
                join_reverse(handles);
                return ExitCode::from(1);
            }
        };
        handles.push(pm_handle);
    } else {
        // The recorder build, or `trend` alone (`universe::assert_recordable`):
        // the venue stays down and its ring stays empty.
        info!("polymarket: no market configured — the feed is not started");
    }

    // Binance: the legacy single-stream lane for one-symbol boots
    // (byte-identical pre-M1, soak-proven), the M1 multi-connection
    // lane whenever the universe wires more than one BN instrument —
    // or (M2.4) whenever the eapi options chain is on: the eapi slot
    // is a MultiConn slot, keeping the venue single-writer.
    // WS5: dated futures ride the fapi host beside the perps (their
    // own ordinal block); every USDS-M instrument (perp + dated) also
    // gets a `@markPrice` slot — the capture-only mark/index/funding
    // lane (dated frames carry no funding; the parser's has_funding
    // gate handles it). BX2: COIN-M perps and delivery futures take
    // the same two slots each on the COIN-M host (dstream).
    let bn_usdm_all = boot.allocated.bn_usdm.len() + boot.allocated.bn_dated.len();
    let bn_coinm_all = boot.allocated.bn_coinm.len() + boot.allocated.bn_coinm_dated.len();
    let bn_fut_all = bn_usdm_all + bn_coinm_all;
    let bn_total = boot.allocated.bn_spot.len() + bn_fut_all;
    let bn_eapi_on = !discovery.bn_options.is_empty();
    let bn_handle = if bn_total > 1 || bn_fut_all > 0 || bn_eapi_on {
        let mut specs: Vec<cli::BinanceConnSpec> =
            Vec::with_capacity(bn_total + bn_fut_all + usize::from(bn_eapi_on));
        for inst in &boot.allocated.bn_spot {
            specs.push(cli::BinanceConnSpec {
                host: cfg.binance_ws_host.clone(),
                path: format!("/ws/{}@bookTicker", inst.name),
                sym: inst.sym,
                eapi: None,
                mark_price: false,
                // VT2: spot bookTicker carries no venue stamp — the
                // aggTrade sentinel rides the same socket.
                spot_sentinel: true,
                usdm_trades: false,
            });
        }
        for inst in boot
            .allocated
            .bn_usdm
            .iter()
            .chain(boot.allocated.bn_dated.iter())
        {
            // BX0-F1: bookTicker on the legacy `/ws/` path (still
            // delivering), markPrice on the routed `/market/ws/` path —
            // one builder shared with the live smoke.
            let [mut book, mark] =
                cli::bn_usdm_specs(&cfg.binance_fut_ws_host, &inst.name, inst.sym);
            // PVM B'1 T8 (Q1 = (a)): a route symbol's bookTicker socket also
            // carries its `@aggTrade`; every other socket is unchanged.
            cli::bn_usdm_route_slot(&mut book, trade_routes.of(core_types::VenueId::Binance));
            specs.push(book);
            specs.push(mark);
        }
        for inst in boot
            .allocated
            .bn_coinm
            .iter()
            .chain(boot.allocated.bn_coinm_dated.iter())
        {
            let [book, mark] =
                cli::bn_coinm_specs(&cfg.binance_coinm_ws_host, &inst.name, inst.sym);
            specs.push(book);
            specs.push(mark);
        }
        if bn_eapi_on {
            // M2.4 / BX0-F2: ONE combined slot, one
            // `<uly>@optionMarkPrice` stream per underlying on
            // fstream's routed `/market` path; each push is the whole
            // chain of that underlying and the table keeps the
            // selected rows (no subscribe frames — the house
            // direct-URL pattern).
            let mut table = ingress_binance::eapi::EapiSymbolTable::new();
            for (symbol, sym) in &discovery.bn_options {
                if let Err(e) = table.insert(symbol.as_bytes(), *sym) {
                    error!(?e, symbol = %symbol, "binance: options table build failed");
                    join_reverse(handles);
                    return ExitCode::from(1);
                }
            }
            let path = cli::bn_options_path(&boot.bn_options.underlyings);
            // Loud endpoint provenance — the options WS base has
            // churned (nbstream `/eoptions` retired, fstream `/market`
            // since the 2025-12 migration); a host pinned in `.env`
            // shows here, and so does its 404.
            info!(
                host = %cfg.binance_eapi_ws_host,
                path = %path,
                underlyings = boot.bn_options.underlyings.len(),
                selected = discovery.bn_options.len(),
                "binance: options mark-array slot (override via BINANCE_EAPI_WS_HOST)"
            );
            specs.push(cli::BinanceConnSpec {
                host: cfg.binance_eapi_ws_host.clone(),
                path,
                sym: 0,
                eapi: Some(table),
                mark_price: false,
                spot_sentinel: false,
                usdm_trades: false,
            });
        }
        info!(
            conns = specs.len(),
            spot = boot.allocated.bn_spot.len(),
            usdm = boot.allocated.bn_usdm.len(),
            dated = boot.allocated.bn_dated.len(),
            coinm = boot.allocated.bn_coinm.len(),
            coinm_dated = boot.allocated.bn_coinm_dated.len(),
            mark_price = bn_fut_all,
            eapi_options = discovery.bn_options.len(),
            stale_after_ms = stale_after_ms[core_types::VenueId::Binance as usize],
            "binance: M1 multi-connection lane"
        );
        match cli::spawn_binance_multi(
            specs,
            tls_config.clone(),
            stale_after_ms[core_types::VenueId::Binance as usize],
            bn_prod,
            bn_event_prod,
            bn_opt_prod,
            statuses.binance.clone(),
            statuses.binance_options.clone(),
            2,
            &run_dir,
            epoch_ns,
            raw_tap_cfg.bn,
            capture_metrics_for(obs.counter_ids.as_ref().map(|c| c.capture_bn)),
            // BX6 (O-BX29): the marks ride the lane — flagged for the
            // dispatcher alone — only when a Binance arm will read them.
            if bn_armed {
                core_types::EVENT_LANE_FUNDING
                    | core_types::event_lane_bit(core_types::ChannelId::Mark)
            } else {
                core_types::EVENT_LANE_FUNDING
            },
            trade_routes.of(core_types::VenueId::Binance),
        ) {
            Ok(h) => h,
            Err(e) => {
                error!(error = ?e, "binance: capture open failed");
                join_reverse(handles);
                return ExitCode::from(1);
            }
        }
    } else {
        let bn_path = format!("/ws/{}@bookTicker", boot.allocated.bn_spot[0].name);
        let bn_ep = match WssEndpoint::resolve(&cfg.binance_ws_host, 443, &bn_path) {
            Ok(e) => e,
            Err(e) => {
                error!(error = ?e, "binance DNS failed");
                join_reverse(handles);
                return ExitCode::from(1);
            }
        };
        match spawn_binance(
            bn_ep,
            tls_config.clone(),
            boot.allocated.bn_spot[0].sym,
            stale_after_ms[core_types::VenueId::Binance as usize],
            bn_prod,
            bn_event_prod,
            bn_opt_prod,
            statuses.binance.clone(),
            2,
            &run_dir,
            epoch_ns,
            raw_tap_cfg.bn,
            capture_metrics_for(obs.counter_ids.as_ref().map(|c| c.capture_bn)),
            trade_routes.of(core_types::VenueId::Binance),
        ) {
            Ok(h) => h,
            Err(e) => {
                error!(error = ?e, "binance: capture open failed");
                join_reverse(handles);
                return ExitCode::from(1);
            }
        }
    };
    handles.push(bn_handle);

    // OKX rides core 5 per the §9 core map (rpc keeps 3, ai takes 4).
    if let Some((okx_symbols, okx_ep)) = okx_boot {
        info!(
            instruments = okx_symbols.len(),
            depth = boot.okx_depth,
            stale_after_ms = stale_after_ms[core_types::VenueId::Okx as usize],
            "okx: starting ingress thread"
        );
        let okx_handle = match spawn_okx(
            okx_ep,
            tls_config.clone(),
            okx_symbols,
            boot.okx_depth,
            // M2.3: family-keyed opt-summary subscription args.
            boot.okx_options.underlyings.clone(),
            stale_after_ms[core_types::VenueId::Okx as usize],
            okx_prod,
            okx_event_prod,
            okx_depth_prod,
            okx_opt_prod,
            statuses.okx.clone(),
            5,
            &run_dir,
            epoch_ns,
            raw_tap_cfg.okx,
            capture_metrics_for(obs.counter_ids.as_ref().map(|c| c.capture_okx)),
            trade_routes.of(core_types::VenueId::Okx),
        ) {
            Ok(h) => h,
            Err(e) => {
                error!(error = ?e, "okx: capture open failed");
                join_reverse(handles);
                return ExitCode::from(1);
            }
        };
        handles.push(okx_handle);
    } else {
        info!("--okx-symbols empty / unset; OKX ingress thread not started");
        // Drop the producer sides so the lanes stay permanently-
        // empty rings (the unspawned-venue shape, §3.3).
        drop(okx_prod);
        drop(okx_event_prod);
        drop(okx_depth_prod);
        drop(okx_opt_prod);
    }

    // Deribit rides core 6 per the §9 core map.
    if let Some((deribit_symbols, deribit_ep)) = deribit_boot {
        // WS6: DVOL index subscriptions derive from the configured
        // options underlyings (BTC → btc_usd) — no extra config key.
        // Outside the subscribe-verification mask: an index the venue
        // does not serve simply never echoes (missing capture series,
        // never a session verdict).
        let dvol_indices: Vec<String> = boot
            .deribit_options
            .underlyings
            .iter()
            .map(|u| format!("{}_usd", u.to_ascii_lowercase()))
            .collect();
        info!(
            instruments = deribit_symbols.len(),
            depth = boot.deribit_depth,
            dvol = dvol_indices.len(),
            stale_after_ms = stale_after_ms[core_types::VenueId::Deribit as usize],
            "deribit: starting ingress thread"
        );
        let deribit_handle = match spawn_deribit(
            deribit_ep,
            tls_config.clone(),
            deribit_symbols,
            boot.deribit_depth,
            dvol_indices,
            stale_after_ms[core_types::VenueId::Deribit as usize],
            deribit_prod,
            deribit_event_prod,
            deribit_depth_prod,
            deribit_opt_prod,
            statuses.deribit.clone(),
            6,
            &run_dir,
            epoch_ns,
            raw_tap_cfg.deribit,
            capture_metrics_for(obs.counter_ids.as_ref().map(|c| c.capture_deribit)),
            trade_routes.of(core_types::VenueId::Deribit),
        ) {
            Ok(h) => h,
            Err(e) => {
                error!(error = ?e, "deribit: capture open failed");
                join_reverse(handles);
                return ExitCode::from(1);
            }
        };
        handles.push(deribit_handle);
    } else {
        info!("--deribit-symbols empty / unset; Deribit ingress thread not started");
        // Drop the producer sides so the lanes stay permanently-
        // empty rings (the unspawned-venue shape, §3.3).
        drop(deribit_prod);
        drop(deribit_event_prod);
        drop(deribit_depth_prod);
        drop(deribit_opt_prod);
    }

    // Hyperliquid rides core 7 per the §9 core map.
    let hl_wall_anchor = core_time::WallAnchor::now();
    // T2T T1-b: the late law's hot window, published once slot 3's artifact
    // is read (below); the ingress never blocks inside it.
    let hl_hot = std::sync::Arc::new(core_time::HotCell::new());
    if let Some((mut hl_coins, mut hl_families, hl_ep, hl_info_ep)) = hl_boot {
        // BIN15 O2: adopt each family's LIVE instance out of the
        // discovery body, so the first `Steady` subscribes it instead
        // of waiting up to a whole period for the venue's next
        // lifecycle push. A family with no match boots dormant.
        if !hl_families.is_empty() {
            // WALL clock: a HIP-4 expiry is an epoch instant, and
            // this anchor is the one the ingress will judge rolls
            // against for the life of the process.
            let bound = hl_families.bind_live(
                &discovery.hl_outcome_specs,
                hl_wall_anchor.wall_ns,
                &mut hl_coins,
            );
            info!(
                families = hl_families.len(),
                bound,
                dormant = hl_families.dormant_count(),
                candidates = discovery.hl_outcome_specs.len(),
                "hyperliquid: rolling families bound"
            );
            cli::log_hl_families(&hl_families);
        }
        info!(
            coins = hl_coins.len(),
            families = hl_families.len(),
            stale_after_ms = stale_after_ms[core_types::VenueId::Hyperliquid as usize],
            "hyperliquid: starting ingress thread"
        );
        let hl_handle = match spawn_hyperliquid(
            hl_ep,
            hl_info_ep,
            tls_config.clone(),
            hl_coins,
            hl_families,
            statuses.hl_roll.clone(),
            hl_wall_anchor,
            // HC11: slot 7 reads each underlying's oracle off the MARK;
            // XMM XH4f: the router prices slot 6's perps off it (XH2-C).
            set_mask.is_ok_and(|m| m & strategy_set::BIT_HCV != 0)
                || exec_boot
                    .as_ref()
                    .is_some_and(|b| b.gateway_live().is_some()),
            stale_after_ms[core_types::VenueId::Hyperliquid as usize],
            args.hl_fast_book,
            hl_prod,
            hl_event_prod,
            trade_prod,
            statuses.hyperliquid.clone(),
            7,
            &run_dir,
            epoch_ns,
            raw_tap_cfg.hl,
            capture_metrics_for(obs.counter_ids.as_ref().map(|c| c.capture_hyperliquid)),
            trade_routes.of(core_types::VenueId::Hyperliquid),
            std::sync::Arc::clone(&hl_hot),
        ) {
            Ok(h) => h,
            Err(e) => {
                error!(error = ?e, "hyperliquid: capture open failed");
                join_reverse(handles);
                return ExitCode::from(1);
            }
        };
        handles.push(hl_handle);
    } else {
        info!("--hl-coins empty / unset; Hyperliquid ingress thread not started");
        // Drop the producer side so the lane stays a permanently-
        // empty ring (the unspawned-venue shape, §3.3).
        drop(hl_prod);
        drop(hl_event_prod);
        drop(trade_prod);
    }

    // WS9: Bybit — spot + linear connection slots on ONE thread
    // (core 8 per the §9 core-map extension). Config-file only.
    if !boot.allocated.bybit_spot.is_empty() || !boot.allocated.bybit_linear.is_empty() {
        let mut specs: Vec<cli::BybitConnSpec> = Vec::new();
        if !boot.allocated.bybit_spot.is_empty() {
            let mut table = ingress_bybit::BybitSymbolTable::new();
            for inst in &boot.allocated.bybit_spot {
                if let Err(e) = table.insert(inst.name.as_bytes(), inst.sym) {
                    error!(?e, symbol = %inst.name, "bybit: spot table build failed");
                    join_reverse(handles);
                    return ExitCode::from(1);
                }
            }
            specs.push(cli::BybitConnSpec {
                path: "/v5/public/spot".to_string(),
                table,
                want_tickers: false,
            });
        }
        if !boot.allocated.bybit_linear.is_empty() {
            let mut table = ingress_bybit::BybitSymbolTable::new();
            for inst in &boot.allocated.bybit_linear {
                if let Err(e) = table.insert(inst.name.as_bytes(), inst.sym) {
                    error!(?e, symbol = %inst.name, "bybit: linear table build failed");
                    join_reverse(handles);
                    return ExitCode::from(1);
                }
            }
            specs.push(cli::BybitConnSpec {
                path: "/v5/public/linear".to_string(),
                table,
                want_tickers: true,
            });
        }
        info!(
            spot = boot.allocated.bybit_spot.len(),
            linear = boot.allocated.bybit_linear.len(),
            conns = specs.len(),
            stale_after_ms = stale_after_ms[core_types::VenueId::Bybit as usize],
            "bybit: starting ingress thread"
        );
        let bybit_handle = match cli::spawn_bybit(
            cfg.bybit_ws_host.clone(),
            specs,
            tls_config.clone(),
            stale_after_ms[core_types::VenueId::Bybit as usize],
            bybit_prod,
            bybit_event_prod,
            statuses.bybit.clone(),
            8,
            &run_dir,
            epoch_ns,
            raw_tap_cfg.bybit,
            capture_metrics_for(obs.counter_ids.as_ref().map(|c| c.capture_bybit)),
            trade_routes.of(core_types::VenueId::Bybit),
        ) {
            Ok(h) => h,
            Err(e) => {
                error!(error = ?e, "bybit: capture open failed");
                join_reverse(handles);
                return ExitCode::from(1);
            }
        };
        handles.push(bybit_handle);
    } else {
        // Drop the producer sides so the lanes stay permanently-
        // empty rings (the unspawned-venue shape, §3.3).
        drop(bybit_prod);
        drop(bybit_event_prod);
    }

    // MX6: MEXC — spot (protobuf, `/ws`) + futures (JSON, `/edge`)
    // connection slots on ONE thread (core 9, the §9 core-map
    // extension past Bybit's 8). Config-file only. Each class is
    // chunked to its MEASURED per-socket cap (plan §4 D1: spot 30 subs
    // = 15 symbols × 2 channels, futures 13 symbols × 3 channels);
    // futures conns carry the boot REST funding seeds (Q-MX3).
    if !boot.allocated.mexc_spot.is_empty() || !boot.allocated.mexc_perp.is_empty() {
        let mut specs: Vec<cli::MexcConnSpec> = Vec::new();
        for (class, insts, host) in [
            (
                ingress_mexc::MexcClass::Spot,
                &boot.allocated.mexc_spot,
                &cfg.mexc_ws_host,
            ),
            (
                ingress_mexc::MexcClass::Futures,
                &boot.allocated.mexc_perp,
                &cfg.mexc_fut_ws_host,
            ),
        ] {
            let Ok(path) = std::str::from_utf8(class.ws_path()) else {
                error!(class = class.label(), "mexc: non-utf8 ws path");
                join_reverse(handles);
                return ExitCode::from(1);
            };
            for chunk in insts.chunks(class.symbols_per_conn()) {
                let mut table = ingress_mexc::MexcSymbolTable::new();
                let mut funding_seeds = Vec::new();
                for inst in chunk {
                    if let Err(e) = table.insert(inst.name.as_bytes(), inst.sym) {
                        error!(?e, symbol = %inst.name, class = class.label(), "mexc: table build failed");
                        join_reverse(handles);
                        return ExitCode::from(1);
                    }
                    if class == ingress_mexc::MexcClass::Futures {
                        match discovery.mexc_funding.iter().find(|(n, _)| *n == inst.name) {
                            Some((_, seed)) => funding_seeds.push((
                                inst.sym,
                                seed.next_settle_ms,
                                seed.collect_cycle_h,
                            )),
                            // Missing from the venue (discovery already
                            // flagged it): no seed, Funding v1 stays 0.
                            None => warn!(symbol = %inst.name, "mexc: no funding seed — Funding v1 = 0"),
                        }
                    }
                }
                specs.push(cli::MexcConnSpec {
                    class,
                    host: host.clone(),
                    path: path.to_string(),
                    table,
                    funding_seeds,
                });
            }
        }
        info!(
            spot = boot.allocated.mexc_spot.len(),
            perp = boot.allocated.mexc_perp.len(),
            conns = specs.len(),
            seeds = discovery.mexc_funding.len(),
            stale_after_ms = stale_after_ms[core_types::VenueId::Mexc as usize],
            "mexc: starting ingress thread"
        );
        let mexc_handle = match cli::spawn_mexc(
            specs,
            tls_config.clone(),
            stale_after_ms[core_types::VenueId::Mexc as usize],
            mexc_prod,
            mexc_event_prod,
            statuses.mexc.clone(),
            9,
            &run_dir,
            epoch_ns,
            raw_tap_cfg.mexc,
            capture_metrics_for(obs.counter_ids.as_ref().map(|c| c.capture_mexc)),
        ) {
            Ok(h) => h,
            Err(e) => {
                error!(error = ?e, "mexc: capture open failed");
                join_reverse(handles);
                return ExitCode::from(1);
            }
        };
        handles.push(mexc_handle);
    } else {
        // Drop the producer sides so the lanes stay permanently-
        // empty rings (the unspawned-venue shape, §3.3) — a boot with
        // no `[mexc]` section is the pre-MEXC boot, bit for bit.
        drop(mexc_prod);
        drop(mexc_event_prod);
    }

    // -- Hypercall (HC5; data-only, ruling O-HC1): ONE public socket on
    // its own thread (core 11, past HyperEVM's 10) + the REST poller
    // thread, whenever `[hypercall]` selected a chain at boot. The
    // universe is the HC4 discovery outcome; the index syms are the
    // config file's. --
    if !discovery.hypercall_options.is_empty() {
        let mut symbols = ingress_hypercall::HcSymbolTable::new();
        for (name, sym, ..) in &discovery.hypercall_options {
            if let Err(e) = symbols.insert(name.as_bytes(), *sym) {
                error!(?e, instrument = %name, "hypercall: table build failed");
                join_reverse(handles);
                return ExitCode::from(1);
            }
        }
        let mut underlyings = ingress_hypercall::HcUnderlyings::new();
        for inst in &boot.allocated.hypercall_idx {
            if let Err(e) = underlyings.insert(inst.name.as_bytes(), inst.sym) {
                error!(?e, underlying = %inst.name, "hypercall: index table build failed");
                join_reverse(handles);
                return ExitCode::from(1);
            }
        }
        let stale = stale_after_ms[core_types::VenueId::Hypercall as usize];
        info!(
            instruments = discovery.hypercall_options.len(),
            underlyings = boot.allocated.hypercall_idx.len(),
            summary_every_s = boot.hypercall_summary_every_s,
            stale_after_ms = stale,
            "hypercall: starting ingress + poller threads"
        );
        let spec = cli::HypercallSpec {
            ws_host: cfg.hypercall_ws_host.clone(),
            rest_host: cfg.hypercall_rest_host.clone(),
            symbols,
            underlyings,
            summary_underlyings: boot.hypercall_options.underlyings.clone(),
            summary_every_s: boot.hypercall_summary_every_s,
            stale_after_ms: stale,
        };
        match cli::spawn_hypercall(
            spec,
            tls_config.clone(),
            hypercall_prod,
            hypercall_event_prod,
            hypercall_opt_prod,
            statuses.hypercall.clone(),
            statuses.hc.clone(),
            11,
            &run_dir,
            epoch_ns,
            raw_tap_cfg.hypercall,
            capture_metrics_for(obs.counter_ids.as_ref().map(|c| c.capture_hypercall)),
        ) {
            Ok(hs) => handles.extend(hs),
            Err(e) => {
                error!(error = ?e, "hypercall: capture open failed");
                join_reverse(handles);
                return ExitCode::from(1);
            }
        }
    } else {
        // The unspawned-venue shape (§3.3): permanently-empty rings, so a
        // boot without `[hypercall]` is the pre-HC5 boot, bit for bit.
        drop(hypercall_prod);
        drop(hypercall_event_prod);
        drop(hypercall_opt_prod);
    }

    // PM15: the rolling 15-minute families (`[polymarket] rolling`'s
    // `:15m` keys; PMJ J1b: a `:5m` key is the 5-minute pipeline's, not
    // this one's). Absent = the unspawned shape: lane 8 reads empty, bit
    // for bit the pre-PM15 boot.
    let pm15_keys = core_config::universe::pm_rolling_15m(&boot.pm_rolling);
    if pm15_keys.is_empty() {
        drop(pm15_prod);
        drop(pm15_event_prod);
        drop(pm15_depth_prod);
    } else {
        let mut assets = Vec::with_capacity(pm15_keys.len());
        for key in &pm15_keys {
            match core_config::universe::pm_rolling_asset(key) {
                Some(a) => assets.push(a.to_string()),
                None => {
                    error!(key = %key, "pm15: a rolling key the universe let through has no asset");
                    join_reverse(handles);
                    return ExitCode::from(1);
                }
            }
        }
        info!(families = ?assets, depth = ?boot.pm_rolling_depth, "pm15: starting the rolling discovery + ingress threads");
        match cli::spawn_pm15(
            assets,
            boot.pm_rolling_depth,
            boot.pm_rolling_market_sockets,
            tls_config.clone(),
            core_time::WallAnchor::now(),
            stale_after_ms[core_types::VenueId::Polymarket as usize],
            pm15_prod,
            pm15_event_prod,
            pm15_depth_prod,
            statuses.pm15.clone(),
            statuses.pm15c.clone(),
            12,
            &run_dir,
            epoch_ns,
            raw_tap_cfg.pm15,
            capture_metrics_for(obs.counter_ids.as_ref().map(|c| c.capture_pm15)),
            pm15_tee_tx.take(),
        ) {
            Ok(hs) => handles.extend(hs),
            Err(e) => {
                error!(error = ?e, "pm15: boot failed");
                join_reverse(handles);
                return ExitCode::from(1);
            }
        }
    }

    // PMJ J1b: the rolling 5-minute families (`[polymarket] rolling`'s
    // `:5m` keys) — the same pipeline driven for `PmPeriod::M5`, on lane 9.
    // Absent = the unspawned shape: lane 9 reads empty.
    let pm5_keys = core_config::universe::pm_rolling_5m(&boot.pm_rolling);
    if pm5_keys.is_empty() {
        drop(pm5_prod);
        drop(pm5_event_prod);
        drop(pm5_depth_prod);
        // PMJ J16: no 5-minute discovery, no windows for jup-gw — a live
        // slot 11 refuses its boot (fail closed) rather than arm blind.
        pmj_tee_rx = None;
    } else {
        let mut assets = Vec::with_capacity(pm5_keys.len());
        for key in &pm5_keys {
            match core_config::universe::pm5_rolling_asset(key) {
                Some(a) => assets.push(a.to_string()),
                None => {
                    error!(key = %key, "pm5: a rolling key the universe let through has no asset");
                    join_reverse(handles);
                    return ExitCode::from(1);
                }
            }
        }
        info!(families = ?assets, depth = ?boot.pm_rolling_depth, "pm5: starting the 5-minute discovery + ingress threads");
        match cli::spawn_pm5(
            assets,
            boot.pm_rolling_depth,
            boot.pm_rolling_market_sockets,
            tls_config.clone(),
            core_time::WallAnchor::now(),
            stale_after_ms[core_types::VenueId::Polymarket as usize],
            pm5_prod,
            pm5_event_prod,
            pm5_depth_prod,
            statuses.pm5.clone(),
            statuses.pm5c.clone(),
            13,
            &run_dir,
            epoch_ns,
            raw_tap_cfg.pm5,
            capture_metrics_for(obs.counter_ids.as_ref().map(|c| c.capture_pm5)),
            pmj_tee_tx.take(),
        ) {
            Ok(hs) => handles.extend(hs),
            Err(e) => {
                error!(error = ?e, "pm5: boot failed");
                join_reverse(handles);
                return ExitCode::from(1);
            }
        }
    }

    if let Some(polygon_path) = args.polygon_path {
        match WssEndpoint::resolve(&cfg.alchemy_host, 443, &polygon_path) {
            Ok(rpc_ep) => {
                match spawn_rpc(
                    rpc_ep,
                    tls_config.clone(),
                    rpc_prod,
                    statuses.rpc.clone(),
                    3,
                    &run_dir,
                    epoch_ns,
                    raw_tap_cfg.rpc,
                    capture_metrics_for(obs.counter_ids.as_ref().map(|c| c.capture_rpc)),
                ) {
                    Ok(h) => handles.push(h),
                    Err(e) => {
                        error!(error = ?e, "rpc: capture open failed");
                        join_reverse(handles);
                        return ExitCode::from(1);
                    }
                }
            }
            Err(e) => {
                error!(error = ?e, "RPC DNS failed; skipping rpc ingress");
            }
        }
    } else {
        warn!("--polygon-path not provided; RPC ingress thread not started");
    }

    // -- HYPARB H3b: the HyperEVM pool-event ingress --
    // Both switches or nothing: the path flag AND a `[hyperevm] pools`
    // list. Anything else drops the producer, so the engine's pool lane
    // is a permanently-empty ring (the unspawned-venue shape, §3.3).
    // HYPARB H5: whether the operator CONFIGURED the ingress — slot 0
    // refuses a boot without it (a member that can never see a pool);
    // a runtime failure (DNS, a dishonest archive) only darkens the
    // member (O-H15), it never refuses the boot.
    let hyperevm_configured = args.hyperevm_path.is_some() && !boot.allocated.hyperevm.is_empty();
    match (
        args.hyperevm_path.as_deref(),
        boot.allocated.hyperevm.is_empty(),
    ) {
        (Some(path), false) => {
            let table = match cli::hyperevm_pool_table(&boot.allocated) {
                Ok(t) => t,
                Err(e) => {
                    error!(error = ?e, "hyperevm: pool table refused");
                    join_reverse(handles);
                    return ExitCode::from(1);
                }
            };
            match WssEndpoint::resolve(&cfg.hyperevm_ws_host, 443, path) {
                Ok(ep) => {
                    info!(
                        host = %cfg.hyperevm_ws_host,
                        pools = boot.allocated.hyperevm.len(),
                        "hyperevm: starting pool-event ingress"
                    );
                    match cli::spawn_hyperevm(
                        ep,
                        tls_config.clone(),
                        hyperevm_prod,
                        statuses.hyperevm.clone(),
                        10,
                        &run_dir,
                        epoch_ns,
                        raw_tap_cfg.hyperevm,
                        capture_metrics_for(obs.counter_ids.as_ref().map(|c| c.capture_hyperevm)),
                        table,
                        ingress_hyperevm::run_loop::DEFAULT_SNAPSHOT_RADIUS,
                    ) {
                        Ok(h) => handles.push(h),
                        Err(e) => {
                            error!(error = ?e, "hyperevm: capture open failed");
                            join_reverse(handles);
                            return ExitCode::from(1);
                        }
                    }
                }
                Err(e) => {
                    error!(error = ?e, "HyperEVM DNS failed; skipping the pool-event ingress");
                }
            }
        }
        (Some(_), true) => {
            warn!("--hyperevm-path given but [hyperevm] pools is empty; pool ingress not started");
            drop(hyperevm_prod);
        }
        (None, _) => drop(hyperevm_prod),
    }

    // -- AI-command ingress (Phase 8f; opt-in via AI_INGRESS_HMAC_KEY
    // in .env) --
    // Key semantics: ABSENT/empty ⇒ thread not started (back-compat
    // with pre-8f .env files); PRESENT but unparseable ⇒ fatal boot
    // error — a typo'd key must never silently disable the AI lane.
    // The parsed key is moved into the thread and never logged.
    match std::env::var("AI_INGRESS_HMAC_KEY") {
        Ok(hex) if !hex.trim().is_empty() => match cli::parse_ai_hmac_key(&hex) {
            Ok(key) => {
                info!(
                    sock = %cfg.ai_ingress_sock,
                    ruleset_dir = %cfg.ai_ruleset_dir,
                    "ingress-ai: starting thread"
                );
                let ai_handle = match cli::spawn_ai(
                    PathBuf::from(&cfg.ai_ingress_sock),
                    PathBuf::from(&cfg.ai_ruleset_dir),
                    key,
                    ai_prod,
                    ruleset_table_prod,
                    ai_universe,
                    ai_descriptors.clone(),
                    ai_status.clone(),
                    4,
                    &run_dir,
                    epoch_ns,
                    capture_metrics_for(obs.counter_ids.as_ref().map(|c| c.capture_ai)),
                ) {
                    Ok(h) => h,
                    Err(e) => {
                        error!(error = ?e, "ingress-ai: capture open failed");
                        join_reverse(handles);
                        return ExitCode::from(1);
                    }
                };
                handles.push(ai_handle);
            }
            Err(reason) => {
                // `reason` is a static description; no key material.
                error!(
                    reason,
                    "AI_INGRESS_HMAC_KEY present but invalid — refusing to boot"
                );
                join_reverse(handles);
                return ExitCode::from(1);
            }
        },
        _ => {
            info!("AI_INGRESS_HMAC_KEY unset; ingress-ai thread not started");
            drop(ai_prod);
            // Same unspawned shape for the table ring: no producer,
            // the parked consumer reads empty forever.
            drop(ruleset_table_prod);
        }
    }

    // -- Engine-thread fills capture (Phase 8f item 6) --
    // engine-fills.pmlr in the per-run capture directory: the
    // positions/P&L feed for the research loop. Open failure is a
    // fatal boot error (§6.5 stance: capture is the product).
    let obs = match cli::open_fills_capture(&run_dir, epoch_ns) {
        Ok(cap) => obs.with_fills_capture(cap),
        Err(e) => {
            error!(error = ?e, dir = %run_dir.display(), "fills capture open failed");
            join_reverse(handles);
            return ExitCode::from(1);
        }
    };
    // M4.1: the order-intent log opens beside the fills capture —
    // same §6.5 stance (capture is the product; open failure fatal).
    let obs = match cli::open_orders_capture(&run_dir, epoch_ns) {
        Ok(cap) => obs.with_orders_capture(cap),
        Err(e) => {
            error!(error = ?e, dir = %run_dir.display(), "orders capture open failed");
            join_reverse(handles);
            return ExitCode::from(1);
        }
    };
    // XMM XH5d: the order-event capture beside them — the same stance.
    let obs = match cli::open_events_capture(&run_dir, epoch_ns) {
        Ok(cap) => obs.with_events_capture(cap),
        Err(e) => {
            error!(error = ?e, dir = %run_dir.display(), "events capture open failed");
            join_reverse(handles);
            return ExitCode::from(1);
        }
    };
    // T2T T0: the per-order latency capture beside them — the same stance.
    let obs = match cli::open_latency_capture(&run_dir, epoch_ns) {
        Ok(cap) => obs.with_latency_capture(cap),
        Err(e) => {
            error!(error = ?e, dir = %run_dir.display(), "latency capture open failed");
            join_reverse(handles);
            return ExitCode::from(1);
        }
    };
    // T2T T1-b: the engine loop reads the same hot window as the ingress.
    let obs = obs.with_hot_cell(std::sync::Arc::clone(&hl_hot));

    // -- Main thread: real engine loop until SIGINT --
    // HK6: the captures are open — the run directory stays from here on.
    run_dir_guard.commit();
    let cons = Consumers {
        tick_lanes: [
            pm_lane_cons,
            bn_lane_cons,
            okx_lane_cons,
            deribit_lane_cons,
            hl_lane_cons,
            bybit_lane_cons,
            mexc_lane_cons,
            hypercall_lane_cons,
            pm15_lane_cons,
            pm5_lane_cons,
        ],
        event_lanes: event_lane_cons,
        depth_lanes: depth_lane_cons,
        opt_lanes: opt_lane_cons,
        rpc_signal: rpc_cons,
        hyperevm_signal: hyperevm_cons,
        trades: trade_cons,
        fill_lanes: fill_lane_cons,
        ai_cmds: ai_lane_cons,
        ai_status,
        ruleset_tables: ruleset_table_cons,
    };
    let engine_cfg = EngineConfig {
        // M1: pairs from the resolved universe ([pairs] map or the
        // default first-PM × first-BN-spot).
        pairs: boot
            .allocated
            .pairs
            .iter()
            .map(|&(pm, bn)| StrategyPair {
                polymarket: pm,
                binance: bn,
            })
            .collect(),
        threshold_1e6: args.threshold_1e6,
        qty_1e6: args.qty_1e6,
        cooldown_ns: args.cooldown_ns,
    };

    // Observability (`obs`) + latency-dump destination were already
    // built above, before the ingress spawns (Part B.4 needs the
    // registry at spawn time).

    // Boot the /metrics HTTP server if requested. Owns its own
    // thread; observes the same SHUTDOWN flag.
    let mut obs_handles: Vec<std::thread::JoinHandle<()>> = Vec::new();
    if let Some(reg) = obs.metrics.clone() {
        let bind: std::net::SocketAddr = cfg
            .metrics_bind
            .parse()
            .unwrap_or_else(|_| "127.0.0.1:9191".parse().unwrap());
        let stop_ref: &'static AtomicBool = &SHUTDOWN;
        // RG6: `/state` reads the snapshot cell through a writer that
        // owns its own boxed scratch (built inside the thread).
        let state_cell = obs.state.clone();
        obs_handles.push(
            std::thread::Builder::new()
                .name("metrics-http".into())
                .spawn(move || {
                    info!(%bind, state = state_cell.is_some(), "metrics: HTTP server starting");
                    let state = state_cell.map(state_writer);
                    // Non-fatal serve events land here so they carry
                    // the standard tracing timestamp (G1 remediation
                    // item 2 — the old in-crate eprintln had neither
                    // timestamp nor level). WARN, not ERROR: scrape
                    // clients retry; the soak "no ERROR" grep must not
                    // trip on a benign scrape hiccup.
                    let on_event = |ev: core_metrics::MetricsServeEvent<'_>| match ev {
                        core_metrics::MetricsServeEvent::ConnError(e) => {
                            warn!(error = %e, "metrics: connection error")
                        }
                        core_metrics::MetricsServeEvent::AcceptError(e) => {
                            warn!(error = %e, "metrics: accept error")
                        }
                    };
                    if let Err(e) =
                        core_metrics::serve_metrics(bind, reg, state, stop_ref, on_event)
                    {
                        error!(error = ?e, "metrics: serve_metrics returned error");
                    }
                })
                .expect("spawn metrics thread"),
        );
    }

    // Boot the TUI render thread if requested (RG6: it renders the
    // same `/state` snapshot the metrics server serves).
    if let Some(cell) = obs.state.clone().filter(|_| args.tui) {
        let stop_ref: &'static AtomicBool = &SHUTDOWN;
        obs_handles.push(
            std::thread::Builder::new()
                .name("tui-render".into())
                .spawn(move || {
                    if let Err(e) = tui::run_dashboard(&cell, stop_ref) {
                        error!(error = ?e, "tui: run_dashboard returned error");
                    }
                })
                .expect("spawn tui thread"),
        );
    }

    // `--exec` is honoured ONLY by the composed strategy-set arm — it
    // is the only arm that builds a `RoutedDispatcher`. Accepting the
    // flag for `rule-tree` / `ev` and then routing
    // nothing would be the worst kind of silent no-op: the operator
    // passed an arming artifact and the engine ignored it.
    if args.exec.is_some() && set_mask.is_err() {
        error!(
            strategy = %args.strategy,
            "exec: --exec is only supported by the composed strategy set \
             (the other arms have no routed dispatcher) — boot aborted"
        );
        join_reverse(handles);
        return ExitCode::from(1);
    }
    let strategy_choice = args.strategy.as_str();
    // XMM XH4f: slot 6's gateway thread's owner — set when its arm boots,
    // released after the loop (or on a boot abort past that point).
    let mut xmm_stop: Option<cli::xmm_live::GatewayStop> = None;
    // XMM XH4i-5: slot 3's gateway thread's owner, alike.
    let mut bin15_stop: Option<cli::xmm_live::GatewayStop> = None;
    // PM15-6c: slot 9's two threads' owner, alike.
    let mut pm15_stop: Option<cli::xmm_live::GatewayStop> = None;
    // PMJ J16: slot 11's jup-gw thread's owner, alike.
    let mut pmj_stop: Option<cli::xmm_live::GatewayStop> = None;
    let result = match (strategy_choice, args.live, set_mask) {
        // HYPARB H0 (O-H1): `latency-arb` has no arm any more — slot 0
        // is the hyparb set member and the old name falls through to
        // the "unknown --strategy" refusal below, on purpose.
        // XSD-S (2026-09-12): `cross-arb` has no arm any more — slot 2 is
        // vacant until `strategy-xsd` lands (XSD-3) and the name falls
        // through to the "unknown --strategy" refusal below, on purpose.
        ("rule-tree", _live, _) => {
            let rp = match args.rules_path.as_deref() {
                Some(p) => p,
                None => {
                    error!("--strategy rule-tree requires --rules-path <JSON>");
                    join_reverse(handles);
                    return ExitCode::from(1);
                }
            };
            // v1: map every loaded rule to `--polymarket-sym-id`
            // with the rule name's first 16 bytes as the keyword.
            let mut kw = [0u8; 16];
            let n = b"halving".len().min(16);
            kw[..n].copy_from_slice(&b"halving"[..n]);
            let mapping = vec![(boot.allocated.pm_tokens[0].sym, kw, n as u8)];
            info!("running rule-tree PAPER — no orders will be submitted");
            engine_loop_rule_tree_full(
                cons,
                engine_cfg,
                clob_dispatcher::PaperDispatcher::new(),
                obs,
                rp,
                &mapping,
            )
        }
        ("ev", live_flag, _) => {
            let path = match args.artifacts_path.as_deref() {
                Some(p) => p,
                None => {
                    error!("--strategy ev requires --artifacts-path <NDJSON>");
                    join_reverse(handles);
                    return ExitCode::from(1);
                }
            };
            if live_flag {
                // The Polymarket CLOB signer and its POST: the same venue as
                // `arm-polymarket`, so the same feature.
                #[cfg(not(feature = "arm-polymarket"))]
                let queued: Result<(clob_dispatcher::PaperDispatcher, std::thread::JoinHandle<()>), &'static str> =
                    Err("this build has no Polymarket order path (cargo feature `arm-polymarket`)");
                #[cfg(feature = "arm-polymarket")]
                let queued = boot_queued_live(&cfg, tls_config.clone());
                match queued {
                    Ok((queued, worker_handle)) => {
                        info!("running ev LIVE — orders queued to dispatcher thread");
                        obs_handles.push(worker_handle);
                        engine_loop_ev_full(cons, engine_cfg, queued, obs, path)
                    }
                    Err(reason) => EngineLoopResult::Failed(reason),
                }
            } else {
                info!("running ev PAPER — no orders will be submitted");
                engine_loop_ev_full(
                    cons,
                    engine_cfg,
                    clob_dispatcher::PaperDispatcher::new(),
                    obs,
                    path,
                )
            }
        }
        (_, _live, Ok(requested)) => {
            // Phase 8f item 7: the composed StrategySet. `all` means
            // "every built member the given flags can boot" —
            // hyparb only when `hyparb.toml` resolves (H5), bin15 only
            // when its artifact resolves, vrp only when
            // `vrp.toml` resolves (VRP V7: slot 1), xmm only when its
            // artifact resolves (slot 6 — XMM XH1),
            // ai-exec and vm unconditionally (neither has boot
            // config; items 8 / 8g-6) (members without config boot
            // inert; see engine_loop_set_full docs). `ai-exec` (item
            // 8b) and `vm` (8g item 6) are single-bit sets per §7
            // "single name = single bit" — no standalone path exists
            // for either; vm boots inert until a ruleset table is
            // staged + committed (8g §7.3 — normal, not an error).
            // PAPER-only until the 8i RiskGate lands — the set has no
            // live arm.
            // XMM XH1: slot 6's artifact, resolved against the SAME
            // descriptor table the ruleset validator uses (D-6 truth).
            // Only when the bit is requested — `--strategy ai` never
            // touches the file.
            let xmm_boot = if cli::xmm_boot::xmm_wanted(requested) {
                match cli::xmm_boot::load_xmm_boot(
                    args.xmm.as_deref(),
                    &|d: &str| ai_descriptors.resolve(d.as_bytes()).map(|(sym, _)| sym),
                ) {
                    Ok(b) => b,
                    Err(reason) => {
                        error!(reason, "xmm: artifact refused — boot aborted");
                        join_reverse(handles);
                        return ExitCode::from(1);
                    }
                }
            } else {
                None
            };
            // F19 / the icdp law: requested-but-absent REFUSES. Booting
            // `ai+xmm` silently as `ai` is how an operator comes to watch
            // a member that was never there.
            if cli::xmm_boot::xmm_wanted(requested) && xmm_boot.is_none() {
                error!(
                    "xmm: requested by --strategy but the artifact is absent \
                     (~/multivenue/xmm.toml or --xmm) — boot aborted"
                );
                join_reverse(handles);
                return ExitCode::from(1);
            }
            // HC11: slot 7's artifact — its hedges resolved against the
            // SAME descriptor table (D-6 truth), their szDecimals from this
            // boot's Hyperliquid discovery, its options this boot's
            // Hypercall chain. Only when the bit is requested.
            let hcv_boot = if cli::hcv_boot::hcv_wanted(requested) {
                match cli::hcv_boot::load_hcv_boot(
                    args.hcv.as_deref(),
                    args.hcv_events.as_deref(),
                    args.hcv_state.as_deref(),
                    &|d: &str| ai_descriptors.resolve(d.as_bytes()).map(|(sym, _)| sym),
                    &|coin: &str| {
                        discovery
                            .hl_sz_decimals
                            .iter()
                            .find(|(c, _)| c == coin)
                            .map(|(_, sz)| *sz)
                    },
                    &discovery.hypercall_options,
                    &boot.hypercall_options.underlyings,
                ) {
                    Ok(b) => b,
                    Err(reason) => {
                        error!(reason, "hcv: artifact refused — boot aborted");
                        join_reverse(handles);
                        return ExitCode::from(1);
                    }
                }
            } else {
                None
            };
            // The same law for slot 7.
            if cli::hcv_boot::hcv_wanted(requested) && hcv_boot.is_none() {
                error!(
                    "hcv: requested by --strategy but the artifact is absent \
                     (~/multivenue/hcv.toml or --hcv) — boot aborted"
                );
                join_reverse(handles);
                return ExitCode::from(1);
            }
            // RG2: the regime detector's artifact + seed, resolved
            // against the same descriptor table (D-6 truth). An absent
            // DEFAULT file is legal (unconfigured); an explicit path
            // or a present-but-invalid file refuses the boot.
            let regime_boot = match cli::regime_boot::load_regime_boot(
                args.regime.as_deref(),
                args.regime_seed.as_deref(),
                &ai_descriptors,
            ) {
                Ok(rb) => rb,
                Err(reason) => {
                    error!(reason, "regime: artifact refused — boot aborted");
                    join_reverse(handles);
                    return ExitCode::from(1);
                }
            };
            // HAR H3.4: the long-tenor HAR series, their feeds resolved
            // against the same descriptor table (D-6 truth), each engine's
            // seed and state read and merged. Only an EXPLICIT `--har`
            // that cannot be read refuses the boot; every other problem
            // turns the service (or one series) off with a named error.
            let har_boot = match cli::har_boot::load_har_boot(
                args.har.as_deref(),
                args.har_dir.as_deref(),
                &|d: &str| ai_descriptors.resolve(d.as_bytes()).map(|(sym, _)| sym),
            ) {
                Ok(hb) => hb,
                Err(reason) => {
                    error!(reason, "har: the explicit --har file is unreadable — boot aborted");
                    join_reverse(handles);
                    return ExitCode::from(1);
                }
            };
            // VRP V7: the member's artifact, its chain table and its
            // boot seed, all resolved against the same descriptor table
            // (D-6 truth). F19: ONLY when the bit is requested. This
            // ran for every set boot, so `STRATEGY=ai` with a
            // present-but-corrupt `vrp.toml` refused the boot — and the
            // wrapper's documented rollback IS "drop the mask back to
            // `ai`", which could therefore never escape a corrupt VRP
            // file while KeepAlive relaunched into the same refusal. It
            // also configured, seeded and restored a member whose bit
            // was clear, so a runtime `EnableStrategy(1)` would have
            // traded an armed member nobody enabled.
            //
            // An ABSENT seed is still legal — a cold boot must be, the
            // engine restarts about three times a day — and the member
            // simply holds. A file that is PRESENT and unreadable
            // refuses the boot: a seed the engine cannot read exactly is
            // a fit nobody measured.
            // Operator ruling 2026-09-15: an EMPTY VENUE CHAIN drops
            // slot 1 and lets the rest of the engine boot; an artifact
            // problem still refuses. `vrp_dropped_chain_empty` carries
            // that decision to the F19 check below and to `/metrics`.
            let mut vrp_dropped_chain_empty = false;
            let vrp_boot = if cli::vrp_boot::vrp_wanted(requested) {
                match cli::vrp_boot::load_vrp_boot(
                    args.vrp.as_deref(),
                    args.vrp_seed.as_deref(),
                    args.vrp_state.as_deref(),
                    &|d: &str| ai_descriptors.resolve(d.as_bytes()).map(|(sym, _)| sym),
                    &discovery.deribit_options,
                ) {
                    Ok(v) => v,
                    // Operator error. F19 stands: refuse.
                    Err(cli::vrp_boot::VrpBootError::Refused(reason)) => {
                        error!(reason, "vrp: artifact refused — boot aborted");
                        join_reverse(handles);
                        return ExitCode::from(1);
                    }
                    // Venue condition. Drop slot 1, boot the rest.
                    //
                    // This is a DELIBERATE, operator-ruled departure
                    // from F19, and the whole objection to it is that a
                    // silently-dropped member is one nobody notices. So
                    // it is not silent: ERROR level, the reason in
                    // full, what is being given up, and what will bring
                    // it back. `/state` shows it too — `requested_mask`
                    // keeps the vrp bit (it IS what was asked for)
                    // while `enabled_mask` does not, and that
                    // divergence is the machine-readable signal.
                    Err(cli::vrp_boot::VrpBootError::VenueChainEmpty(reason)) => {
                        error!(
                            reason,
                            "vrp: DROPPED from this boot — the venue supplied no options \
                             chain. Slot 1 will NOT trade for the life of this run (the \
                             chain is discovered once, at boot). Every other member boots \
                             normally. The next restart picks vrp up again if the venue \
                             has recovered by then."
                        );
                        vrp_dropped_chain_empty = true;
                        None
                    }
                }
            } else {
                None
            };
            // F19: requested-but-absent REFUSES (the icdp law). The old
            // shape booted `ai+vrp` silently as `ai` when the default
            // `vrp.toml` was missing — `configured` simply lacked the
            // bit, the composed mask was still non-zero, and nothing
            // said the strategy the operator asked for was not there.
            // `vrp_dropped_chain_empty` is the ONE exemption: the
            // artifact was there and was good, so "the artifact is
            // absent" would be a false statement, and the operator has
            // ruled that a venue outage must not take the engine down.
            if cli::vrp_boot::vrp_wanted(requested)
                && vrp_boot.is_none()
                && !vrp_dropped_chain_empty
            {
                error!(
                    "vrp: requested by --strategy but the artifact is absent \
                     (~/multivenue/vrp.toml or --vrp) — boot aborted"
                );
                join_reverse(handles);
                return ExitCode::from(1);
            }
            // XSD-3: the member's four artifacts, resolved against the
            // same descriptor table; only when the bit is requested
            // (`--strategy ai` never touches the files). An ABSENT
            // default `xsd.toml` or table leaves the member unconfigured
            // and its bit unset (the vrp law); a present-and-wrong file
            // refuses the boot.
            let xsd_boot = if requested & strategy_set::BIT_XSD != 0 {
                match cli::xsd_boot::load_xsd_boot(
                    args.xsd.as_deref(),
                    args.xsd_table.as_deref(),
                    args.xsd_seed.as_deref(),
                    args.xsd_state.as_deref(),
                    &|d: &str| ai_descriptors.resolve(d.as_bytes()).map(|(sym, _)| sym),
                    cli::xsd_boot::wall_hour_now(),
                ) {
                    Ok(b) => b,
                    Err(reason) => {
                        error!(reason, "xsd: artifact refused — boot aborted");
                        join_reverse(handles);
                        return ExitCode::from(1);
                    }
                }
            } else {
                None
            };
            // BIN15 O4b: slot 3's artifact, resolved against the same
            // descriptor table. The Yes slots come from the UNIVERSE
            // (the rolling ordinals it allocated), not from a
            // descriptor: a rolling slot's venue coin is rebound per
            // instance, so it has no stable descriptor to resolve.
            let rolling_syms: Vec<core_types::SymbolId> = (0..boot.hl_rolling.len())
                .map(|f| ingress_hyperliquid::family::rolling_sym(f, 0))
                .collect();
            let bin15_boot = if cli::bin15_boot::bin15_wanted(requested) {
                match cli::bin15_boot::load_bin15_boot(
                    args.bin15.as_deref(),
                    args.bin15_seed_dir.as_deref(),
                    &|d: &str| ai_descriptors.resolve(d.as_bytes()).map(|(sym, _)| sym),
                    &boot.hl_rolling,
                    &rolling_syms,
                ) {
                    Ok(b) => b,
                    Err(reason) => {
                        error!(reason, "bin15: artifact refused — boot aborted");
                        join_reverse(handles);
                        return ExitCode::from(1);
                    }
                }
            } else {
                None
            };
            // T2T T1-b: slot 3's late window keeps the HL ingress awake.
            if let Some((w, open_ms, close_ms)) = bin15_boot
                .as_ref()
                .and_then(|b| cli::bin15_boot::late_hot_window(&b.params.late))
            {
                hl_hot.set(w);
                info!(
                    open_ms,
                    close_ms,
                    duty_ppm = w.duty_ppm(),
                    "T2T T1-b: the Hyperliquid ingress never blocks inside the late window"
                );
            }
            // F19 / the icdp law: requested-but-absent REFUSES. Booting
            // `ai+bin15` silently as `ai` is how an operator comes to
            // watch a member that was never there.
            if cli::bin15_boot::bin15_wanted(requested) && bin15_boot.is_none() {
                error!(
                    "bin15: requested by --strategy but the artifact is absent \
                     (~/multivenue/bin15.toml or --bin15) — boot aborted"
                );
                join_reverse(handles);
                return ExitCode::from(1);
            }
            // PM15-5: slot 9's artifact, against the same descriptor table
            // and the universe's `[polymarket] rolling` order.
            let pm15_boot = if cli::pm15_boot::pm15_wanted(requested) {
                match cli::pm15_boot::load_pm15_boot(
                    args.pm15.as_deref(),
                    &|d: &str| ai_descriptors.resolve(d.as_bytes()).map(|(sym, _)| sym),
                    &core_config::universe::pm_rolling_15m(&boot.pm_rolling),
                ) {
                    Ok(b) => b,
                    Err(reason) => {
                        error!(reason, "pm15: artifact refused — boot aborted");
                        join_reverse(handles);
                        return ExitCode::from(1);
                    }
                }
            } else {
                None
            };
            if cli::pm15_boot::pm15_wanted(requested) && pm15_boot.is_none() {
                error!(
                    "pm15: requested by --strategy but the artifact is absent \
                     (~/multivenue/pm15.toml or --pm15) — boot aborted"
                );
                join_reverse(handles);
                return ExitCode::from(1);
            }
            // PMJ J4: slot 11's artifact, against the same descriptor table
            // and the universe's 5-minute `[polymarket] rolling` order.
            let pmj_boot = if cli::pmj_boot::pmj_wanted(requested) {
                match cli::pmj_boot::load_pmj_boot(
                    args.pmj.as_deref(),
                    &|d: &str| ai_descriptors.resolve(d.as_bytes()).map(|(sym, _)| sym),
                    &core_config::universe::pm_rolling_5m(&boot.pm_rolling),
                ) {
                    Ok(b) => b,
                    Err(reason) => {
                        error!(reason, "pmj: artifact refused — boot aborted");
                        join_reverse(handles);
                        return ExitCode::from(1);
                    }
                }
            } else {
                None
            };
            if cli::pmj_boot::pmj_wanted(requested) && pmj_boot.is_none() {
                error!(
                    "pmj: requested by --strategy but the artifact is absent \
                     (~/multivenue/pmj.toml or --pmj) — boot aborted"
                );
                join_reverse(handles);
                return ExitCode::from(1);
            }
            // TREND: slot 10's files, against the same descriptor table.
            let trend_boot = if cli::trend_boot::trend_wanted(requested) {
                let b = cli::trend_boot::load_trend_boot(
                    args.trend.as_deref(),
                    &|d: &str| ai_descriptors.resolve(d.as_bytes()).map(|(sym, _)| sym),
                    cli::trend_boot::today(),
                )
                .and_then(|b| b.ok_or_else(|| "no ~/multivenue/trend.toml and no --trend".to_owned()));
                match b {
                    Ok(b) => Some(b),
                    Err(reason) => {
                        error!(reason, "trend: requested by --strategy and refused — boot aborted");
                        join_reverse(handles);
                        return ExitCode::from(1);
                    }
                }
            } else {
                None
            };
            // The paper law's keeper delay for the 5-minute legs (slot 11's).
            let pm5_held_delay_ns = pmj_boot
                .as_ref()
                .map_or(core_fill::held::PMJ_PAPER_DELAY_NS_DEFAULT, |b| b.paper_delay_ns);
            // HYPARB H5: slot 0's artifact. Coins resolve against the
            // same descriptor table; pools against the universe's
            // `[hyperevm]` list (the universe allocates their symbols).
            let hyparb_boot = if cli::hyparb_boot::hyparb_wanted(requested) {
                match cli::hyparb_boot::load_hyparb_boot(
                    args.hyparb.as_deref(),
                    &|d: &str| ai_descriptors.resolve(d.as_bytes()).map(|(sym, _)| sym),
                    &boot.allocated.hyperevm,
                    args.evm_testnet,
                ) {
                    Ok(b) => b,
                    Err(reason) => {
                        error!(reason, "hyparb: artifact refused — boot aborted");
                        join_reverse(handles);
                        return ExitCode::from(1);
                    }
                }
            } else {
                if args.evm_testnet {
                    error!("--evm-testnet without slot 0 in --strategy — boot aborted");
                    join_reverse(handles);
                    return ExitCode::from(1);
                }
                None
            };
            // F19 / the icdp law: requested-but-absent REFUSES.
            if cli::hyparb_boot::hyparb_wanted(requested) && hyparb_boot.is_none() {
                error!(
                    "hyparb: requested by --strategy but the artifact is absent \
                     (~/multivenue/hyparb.toml or --hyparb) — boot aborted"
                );
                join_reverse(handles);
                return ExitCode::from(1);
            }
            if hyparb_boot.is_some() && !hyperevm_configured {
                error!(
                    "hyparb: the member needs the HyperEVM pool ingress — \
                     --hyperevm-path and a non-empty universe.toml `[hyperevm] pools` \
                     — boot aborted"
                );
                join_reverse(handles);
                return ExitCode::from(1);
            }
            // HYPARB L5 (O-HL1): live mode's three switches — the
            // artifact's `mode = "live"`, and the exec interlock's slot 0
            // (`exec.toml [exec.slot.0] mode = "live"` + `--arm-live 0`,
            // which `exec_boot::resolve` already made agree) — agree, or
            // no boot. Either side alone is a refusal, never a downgrade.
            let hyparb_live_mode = hyparb_boot
                .as_ref()
                .is_some_and(|b| b.mode == core_config::hyparb::HyparbMode::Live);
            let slot0_armed = exec_boot
                .as_ref()
                .is_some_and(cli::exec_boot::ExecBoot::hyparb_live);
            if hyparb_live_mode != slot0_armed {
                error!(
                    artifact_live = hyparb_live_mode,
                    exec_slot0_live = slot0_armed,
                    "hyparb: LIVE mode needs all three switches — hyparb.toml `mode = \"live\"`, \
                     exec.toml [exec.slot.0] `mode = \"live\"` and --arm-live 0 — and they \
                     disagree; boot aborted"
                );
                join_reverse(handles);
                return ExitCode::from(1);
            }
            // RG6: the `/state` `boot` section's regime identity.
            let mut obs = obs;
            // BOOK: read only where strategies trade.
            if !cli::recorder::BUILD {
                obs.book = match cli::book_boot::load_book_boot(args.book.as_deref(), not_usd, cli::trend_boot::today()) {
                    Ok(b) => b,
                    Err(reason) => {
                        error!(reason, "book: limits asked for and unreadable — boot aborted");
                        join_reverse(handles);
                        return ExitCode::from(1);
                    }
                };
            }
            if let Some(rb) = regime_boot.as_ref() {
                obs.boot.regime_hash = rb.hash;
                obs.boot.regime_configured = 1;
            }
            // HYPARB H8: the EVM write path, TESTNET ONLY (O-H5) — the
            // shadow of each paper AMM decision (O-H12). The chain checks
            // need the wire, so they run here. H9 R3: a misconfiguration
            // or a VERIFIED interlock failure refuses the boot; an
            // endpoint that cannot be reached (transport, rate limit) or
            // an unfunded wallet 0 leaves the shadow DARK — nothing is
            // sent, so an interlock that could not be verified is still
            // not passed, and the paper member (the P&L source) runs.
            match hyparb_boot
                .as_ref()
                .filter(|b| b.mode == core_config::hyparb::HyparbMode::Testnet)
            {
                Some(hb) => {
                    let Some(t) = hb.testnet.as_ref() else {
                        error!("hyparb: testnet mode without [testnet] — boot aborted");
                        join_reverse(handles);
                        return ExitCode::from(1);
                    };
                    let read_url = format!(
                        "https://{}{}",
                        cfg.hyperevm_ws_host,
                        args.hyperevm_path.as_deref().unwrap_or("/")
                    );
                    let booted = cli::evm_testnet::wallet_keys_from_env(t.wallets)
                        .map_err(cli::evm_testnet::ShadowBootErr::Refuse)
                        .and_then(|k| {
                            cli::evm_testnet::boot_shadow(
                                t,
                                &k.keys,
                                k.source,
                                hb.params.gas_p99_usd_1e6,
                                &read_url,
                                args.evm_hybrid,
                                tls_config.clone(),
                            )
                        });
                    match booted {
                        Ok(b) => {
                            warn!("{}", b.tell);
                            obs.hyparb_shadow = Some(b.tap);
                            handles.push(b.handle);
                        }
                        Err(cli::evm_testnet::ShadowBootErr::Dark(reason)) => {
                            obs.hyparb_shadow_dark = true;
                            error!(
                                reason,
                                "hyparb: the EVM write path is DARK — no testnet shadow swap \
                                 will be sent this run; the paper member runs (fix the reason \
                                 and restart to arm it)"
                            );
                        }
                        Err(cli::evm_testnet::ShadowBootErr::Refuse(reason)) => {
                            error!(reason, "hyparb: the EVM write path refused — boot aborted");
                            join_reverse(handles);
                            return ExitCode::from(1);
                        }
                    }
                }
                None if args.evm_hybrid => {
                    error!("--evm-hybrid without a testnet hyparb artifact — boot aborted");
                    join_reverse(handles);
                    return ExitCode::from(1);
                }
                None => {}
            }
            match exec_boot {
                // NO `--exec`: the pre-E1 path, untouched. Same
                // dispatcher type, same call, same everything.
                None => {
                    if cli::recorder::BUILD {
                        info!("recording — the loop drains the lanes, no member runs");
                    } else {
                        info!("running strategy-set PAPER — no orders will be submitted");
                    }
                    engine_loop_set_full(
                        cons,
                        clob_dispatcher::PaperDispatcher::new()
                            .with_pm5_held_delay_ns(pm5_held_delay_ns),
                        obs,
                        requested,
                        vrp_boot.as_ref(),
                        xsd_boot.as_ref(),
                        bin15_boot.as_ref(),
                        xmm_boot.as_ref(),
                        hcv_boot.as_ref(),
                        regime_boot.as_ref(),
                        hyparb_boot.as_ref(),
                        har_boot.as_ref(),
                        pine_boot,
                        pm15_boot.as_ref(),
                        pmj_boot.as_ref(),
                        trend_boot.as_ref(),
                    )
                }
                // WITH `--exec`: the same loop over the compositing
                // dispatcher. `engine_loop_set_full` is generic over
                // `D: OrderDispatch`, so the loop itself is unchanged —
                // `RoutedDispatcher` is just another concrete `D`.
                //
                // The live arm is `NullLiveDispatcher` in E1: it refuses
                // every order. That is unreachable on a booted engine
                // (a live slot with no compiled arm was already refused
                // above), and it is what makes LAW E-1 — a live slot
                // never falls back to paper — true by construction
                // rather than by care.
                #[cfg(feature = "profile-recorder")]
                Some(_) => EngineLoopResult::Failed("the recorder build has no exec artifact"),
                #[cfg(not(feature = "profile-recorder"))]
                Some(eb) => {
                    cli::exec_boot::log_boot_tell(&eb);
                    // **BX3 — the route alias** (plan §3.2 item 4): Binance
                    // spot[0]'s flat legacy id routes to Binance. Built
                    // before any arm boots, so a refusal opens no socket.
                    let bn_anchor = boot.allocated.bn_spot.first().map(|i| i.sym);
                    let aliases = match cli::exec_boot::route_aliases(bn_anchor) {
                        Ok(a) => a,
                        Err(reason) => {
                            error!(%reason, "exec: route alias refused — boot aborted");
                            join_reverse(handles);
                            return ExitCode::from(1);
                        }
                    };
                    if let Some(sym) = bn_anchor.filter(|_| !aliases.is_empty()) {
                        info!(
                            sym,
                            "exec: route alias — the Binance spot anchor routes to binance"
                        );
                    }
                    // **HYPARB L5 — slot 0's own live arm** (O-HL1/O-HL3):
                    // real swaps on HyperEVM mainnet and real hedges from
                    // the slot's own Hyperliquid account, authorised only
                    // by all three switches (checked above, and again by
                    // `MainnetAuthority::armed_engine`).
                    // **XMM XH4h S3 — one nonce stream per agent address**:
                    // every Hyperliquid signer below asks for its agent's
                    // stream before its first signed action.
                    let mut nonces = exec_hyperliquid::NonceStreams::new();
                    // **XMM XH4h-2 — the hedge-coin overlap rule**, before
                    // any arm boots: no perp slot 6's gateway binds may be
                    // another LIVE member's perp (a paper member is no
                    // claim; since XH5a a live one can sit beside slot 6).
                    if let (Some(_), Some(xb)) = (eb.gateway_live(), xmm_boot.as_ref()) {
                        let live = |slot: u8| eb.slot_live(usize::from(slot));
                        let n = usize::from(xb.params.n_perps).min(xb.coins.len());
                        let bound: Vec<(&str, core_types::SymbolId)> = xb.coins[..n]
                            .iter()
                            .zip(xb.params.perps[..n].iter())
                            .map(|(c, p)| (*c, p.hl_sym))
                            .collect();
                        let hyparb_perps: Vec<core_types::SymbolId> = hyparb_boot
                            .as_ref()
                            .filter(|_| live(strategy_set::SLOT_HYPARB))
                            .map(|b| {
                                b.params.coins[..b.params.n_coins]
                                    .iter()
                                    .map(|c| c.perp_sym)
                                    .filter(|s| *s != core_types::SYMBOL_ID_NONE)
                                    .collect()
                            })
                            .unwrap_or_default();
                        let hcv_perps: Vec<core_types::SymbolId> = hcv_boot
                            .as_ref()
                            .filter(|_| live(strategy_set::SLOT_HCV))
                            .map(|b| b.params.und.iter().map(|u| u.hedge_sym).collect())
                            .unwrap_or_default();
                        let vrp_hedge: Vec<core_types::SymbolId> = vrp_boot
                            .as_ref()
                            .filter(|_| live(strategy_set::SLOT_VRP))
                            .map(|b| vec![b.hedge_sym])
                            .unwrap_or_default();
                        if let Err(reason) = cli::xmm_live::check_perp_overlap(
                            &bound,
                            &[
                                (strategy_set::SLOT_HYPARB, "hyparb", &hyparb_perps),
                                (strategy_set::SLOT_VRP, "vrp", &vrp_hedge),
                                (strategy_set::SLOT_HCV, "hcv", &hcv_perps),
                            ],
                        ) {
                            error!(%reason, "xmm: the hedge-coin overlap rule refused the boot");
                            join_reverse(handles);
                            return ExitCode::from(1);
                        }
                    }
                    let hyparb_live = if eb.hyparb_live() {
                        match boot_hyparb_live_arm(
                            &eb,
                            hyparb_boot.as_ref(),
                            &boot.allocated,
                            &mut nonces,
                        ) {
                            Ok(b) => {
                                warn!("{}", b.tell);
                                obs.hyparb_live_status = Some(b.shared());
                                handles.push(b.handle);
                                Some(b.arm)
                            }
                            Err(reason) => {
                                error!(reason, "hyparb: the LIVE arm refused — boot aborted");
                                join_reverse(handles);
                                return ExitCode::from(1);
                            }
                        }
                    } else {
                        None
                    };
                    // **E7 — the operator's Hyperliquid arm**, for every
                    // live slot on Hyperliquid other than slot 0, fed by
                    // fill lane 3's producer and configured from the
                    // `HYPERLIQUID_*` variables the wrapper sourced.
                    let hl_arm = if eb.hl_arm_needed() {
                        let Some(f3p) = hl_fill_prod.take() else {
                            error!("exec: fill lane 3 producer already taken — boot aborted");
                            join_reverse(handles);
                            return ExitCode::from(1);
                        };
                        match boot_operator_hl_arm(&eb, &cfg.hyperliquid_ws_host, f3p, &mut nonces)
                        {
                            Ok(a) => Some(a),
                            Err(reason) => {
                                error!(reason, "exec: hyperliquid arm refused — boot aborted");
                                join_reverse(handles);
                                return ExitCode::from(1);
                            }
                        }
                    } else {
                        None
                    };
                    // **BX6 — the Binance arm** (obligations 4, 7, 9): the one
                    // live slot naming binance, fed by fill lane 4, its
                    // instruments bound from the boot discovery's rows, its
                    // gateway BOOTED (the BX-19 assertions held, the orphans
                    // swept, the day read) before any member can order.
                    // PB5 (D19 for Binance): the gateway's Ready snapshot for a
                    // LIVE slot 8 on the arm — never set while slot 8 is paper
                    // only (`exec_boot` refuses it live; arming is the operator's).
                    let mut pine_bn_rows: Option<Vec<cli::pine_boot::LiveBootRow>> = None;
                    let bn_arm = if eb.binance_slot().is_some() {
                        let Some(f4p) = bn_fill_prod.take() else {
                            error!("exec: fill lane 4 producer already taken — boot aborted");
                            join_reverse(handles);
                            return ExitCode::from(1);
                        };
                        let alias = bn_anchor
                            .filter(|_| !aliases.is_empty())
                            .unwrap_or(core_types::SYMBOL_ID_NONE);
                        if let Err(reason) =
                            cli::exec_boot::check_alias_unique(alias, &boot.allocated)
                        {
                            error!(%reason, "exec: binance arm refused — boot aborted");
                            join_reverse(handles);
                            return ExitCode::from(1);
                        }
                        let usdm: Vec<core_config::universe::Instrument> = boot
                            .allocated
                            .bn_usdm
                            .iter()
                            .chain(boot.allocated.bn_dated.iter())
                            .cloned()
                            .collect();
                        // BX7: COIN-M, when `products` arms it — its
                        // market data on the arm's network too (BX-16).
                        let coinm: Vec<core_config::universe::Instrument> = boot
                            .allocated
                            .bn_coinm
                            .iter()
                            .chain(boot.allocated.bn_coinm_dated.iter())
                            .cloned()
                            .collect();
                        let armed = |w: &str| {
                            eb.binance.as_ref().is_some_and(|b| b.products.iter().any(|p| p == w))
                        };
                        let mut md_hosts = vec![
                            cfg.binance_fut_ws_host.as_str(),
                            cfg.binance_fut_rest_host.as_str(),
                        ];
                        if armed("coinm") {
                            md_hosts.push(cfg.binance_coinm_ws_host.as_str());
                            md_hosts.push(cfg.binance_coinm_rest_host.as_str());
                        }
                        // BX8: spot's books and its discovery on the arm's
                        // network too (BX-16).
                        if armed("spot") {
                            md_hosts.push(cfg.binance_ws_host.as_str());
                            md_hosts.push(cfg.binance_rest_host.as_str());
                        }
                        // BX9: the options' marks and their discovery too.
                        if armed("options") {
                            md_hosts.push(cfg.binance_eapi_ws_host.as_str());
                            md_hosts.push(cfg.binance_eapi_rest_host.as_str());
                        }
                        let spec = cli::bn_live::BnSpec {
                            eb: &eb,
                            rows: &discovery.bn_fapi_rows,
                            usdm: &usdm,
                            cm_rows: &discovery.bn_dapi_rows,
                            coinm: &coinm,
                            spot_rows: &discovery.bn_spot_rows,
                            spot: &boot.allocated.bn_spot,
                            opt_chain: &discovery.bn_options,
                            opt_rows: &discovery.bn_option_rows,
                            alias,
                            md_hosts: &md_hosts,
                            run_dir: &run_dir,
                        };
                        let Some(bn_cfg) = bn_arm_cfg.take() else {
                            error!("exec: binance arm: its configuration was not built — boot aborted");
                            join_reverse(handles);
                            return ExitCode::from(1);
                        };
                        match cli::bn_live::boot_binance_arm(
                            &spec,
                            bn_cfg,
                            TlsTransport::default_client_config(),
                            f4p,
                        ) {
                            Ok(b) => {
                                warn!("{}", b.tell);
                                // PB1 (I-PB1) + PB5: slot 8 as the arm's owner —
                                // its facts must be the bound rows (6013), and
                                // its D19 rows are the gateway's snapshot. Read
                                // while `b` is whole; judged once its thread is
                                // among the handles a refusal joins.
                                let pine = if eb.binance_slot() == Some(core_config::pine::PINE_SLOT) {
                                    let facts = match pine_boot.as_ref() {
                                        Some(pb) => cli::pine_bn::check_facts_against_arm(
                                            &pb.cfg.symbols,
                                            b.inst(),
                                        ),
                                        None => Ok(()),
                                    };
                                    Some(facts.map(|()| {
                                        cli::pine_bn::live_rows_from_bn(&b.boot_rows, b.inst())
                                    }))
                                } else {
                                    None
                                };
                                handles.push(b.handle);
                                match pine {
                                    Some(Ok(rows)) => pine_bn_rows = Some(rows),
                                    Some(Err(reason)) => {
                                        error!(reason, "pine: slot 8's facts are not the arm's rows — boot aborted");
                                        join_reverse(handles);
                                        return ExitCode::from(1);
                                    }
                                    None => {}
                                }
                                Some((b.arm, b.specs))
                            }
                            Err(reason) => {
                                error!(%reason, "exec: binance arm refused — boot aborted");
                                join_reverse(handles);
                                return ExitCode::from(1);
                            }
                        }
                    } else {
                        None
                    };
                    // **XMM XH4f — slot 6's own arm, the Hyperliquid
                    // gateway** (on the market data's network, XH5b-3):
                    // the member's perps bound from the exchange host's
                    // meta, their leverage set before it takes orders, its
                    // thread released only after the loop (the arm's
                    // shutdown pumps it in the drain). Beside the
                    // operator's arm on either network (XH5a), beside
                    // slot 0 or a Binance slot on mainnet alone (asked
                    // right after `resolve`, XH5b-3); it draws from its
                    // agent's nonce stream (XH4h S3). Booted last: no
                    // refusal after it but the shapes' own.
                    // **XMM XH4i-5 — slot 3's own arm, the Hyperliquid
                    // gateway in its outcome mode**, when the artifact puts
                    // slot 3 there (`transport = "gateway"`; the default is
                    // the blocking arm): BIN15's legs off the engine thread,
                    // on the operator's account (`exec_boot` refused it
                    // beside the blocking arm and beside slot 6's gateway).
                    // Its thread is released after the loop, as slot 6's.
                    let bin15_gw = if eb.bin15_gateway_live() {
                        match cli::bin15_live::boot_bin15_arm(
                            &eb,
                            bin15_boot.as_ref(),
                            &cfg.hyperliquid_ws_host,
                            TlsTransport::default_client_config(),
                            &mut nonces,
                        ) {
                            Ok(b) => {
                                warn!("{}", b.tell);
                                bin15_stop = Some(b.stop);
                                handles.push(b.handle);
                                Some(b.arm)
                            }
                            Err(reason) => {
                                error!(%reason, "bin15: slot 3's gateway arm refused — boot aborted");
                                join_reverse(handles);
                                return ExitCode::from(1);
                            }
                        }
                    } else {
                        None
                    };
                    // The innermost split's slot: 3 with its arm; none
                    // (`NO_SLOT`) without — every verb to the shape's arms.
                    let bin15_slot = if bin15_gw.is_some() {
                        cli::exec_boot::BIN15_SLOT as u8
                    } else {
                        exec_router::NO_SLOT
                    };
                    // PM15-6c: **slot 9 on its own Polymarket arm**, when the
                    // artifact marks it live: `SlotSplit(9, …)` just outside
                    // slot 3's — none (`NO_SLOT`) without, so the
                    // compositions stay sixteen. Its two threads are
                    // released after the loop, as slot 3's.
                    let pm15_arm = if eb.pm15_live() {
                        let booted = match pm15_tee_rx.take() {
                            Some(rx) => cli::pm15_live::boot_pm15_arm(
                                &eb,
                                pm15_boot.as_ref(),
                                TlsTransport::default_client_config(),
                                rx,
                                statuses.pm15x.clone(),
                            ),
                            None => Err(String::from(
                                "slot 9 is live, but the PM15 ingress did not start (no \
                                 `[polymarket] rolling` families): its arm would have no tokens",
                            )),
                        };
                        match booted {
                            Ok(b) => {
                                warn!("{}", b.tell);
                                pm15_stop = Some(b.stop);
                                handles.extend(b.handles);
                                Some(b.arm)
                            }
                            Err(reason) => {
                                error!(%reason, "pm15: slot 9's arm refused — boot aborted");
                                if let Some(s) = &bin15_stop {
                                    s.release();
                                }
                                join_reverse(handles);
                                return ExitCode::from(1);
                            }
                        }
                    } else {
                        None
                    };
                    let pm15_slot = if pm15_arm.is_some() {
                        cli::exec_boot::PM15_SLOT as u8
                    } else {
                        exec_router::NO_SLOT
                    };
                    // PMJ J16: **slot 11 on its own Jupiter arm**, when the
                    // artifact marks it live (and the binary carries the
                    // PMJ-DUST-GATE line — `exec_boot` refused it otherwise):
                    // `SlotSplit(11, …)` just outside slot 9's — none
                    // (`NO_SLOT`) without. jup-gw is released after the
                    // loop, as slot 9's threads.
                    let pmj_arm = if eb.pmj_live() {
                        let booted = match pmj_tee_rx.take() {
                            Some(rx) => cli::pmj_live::boot_pmj_arm(
                                &eb,
                                pmj_boot.as_ref(),
                                TlsTransport::default_client_config(),
                                rx,
                                statuses.pmjx.clone(),
                            ),
                            None => Err(String::from(
                                "slot 11 is live, but the 5-minute ingress did not start (no \
                                 `[polymarket] rolling` :5m family): its arm would have no windows",
                            )),
                        };
                        match booted {
                            Ok(b) => {
                                warn!("{}", b.tell);
                                pmj_stop = Some(b.stop);
                                handles.push(b.handle);
                                Some(b.arm)
                            }
                            Err(reason) => {
                                error!(%reason, "pmj: slot 11's arm refused — boot aborted");
                                if let Some(s) = &bin15_stop {
                                    s.release();
                                }
                                if let Some(s) = &pm15_stop {
                                    s.release();
                                }
                                join_reverse(handles);
                                return ExitCode::from(1);
                            }
                        }
                    } else {
                        None
                    };
                    let pmj_slot = if pmj_arm.is_some() {
                        cli::exec_boot::PMJ_SLOT as u8
                    } else {
                        exec_router::NO_SLOT
                    };
                    let xmm_arm = if eb.gateway_live().is_some() {
                        let spec = cli::xmm_live::XmmSpec {
                            eb: &eb,
                            xmm: xmm_boot.as_ref(),
                            md_ws_host: &cfg.hyperliquid_ws_host,
                        };
                        match cli::xmm_live::boot_xmm_arm(
                            &spec,
                            TlsTransport::default_client_config(),
                            &mut nonces,
                        ) {
                            Ok(b) => {
                                warn!("{}", b.tell);
                                xmm_stop = Some(b.stop);
                                handles.push(b.handle);
                                Some((b.arm, b.specs, b.network))
                            }
                            Err(reason) => {
                                error!(%reason, "xmm: slot 6's gateway arm refused — boot aborted");
                                if let Some(s) = &bin15_stop {
                                    s.release();
                                }
                                if let Some(s) = &pm15_stop {
                                    s.release();
                                }
                                if let Some(s) = &pmj_stop {
                                    s.release();
                                }
                                join_reverse(handles);
                                return ExitCode::from(1);
                            }
                        }
                    } else {
                        None
                    };
                    if nonces.signers() != 0 {
                        info!(
                            agents = nonces.agents(),
                            signers = nonces.signers(),
                            "exec: Hyperliquid nonce streams — one per agent address (XMM XH4h \
                             S3): every signer of one agent draws from one stream"
                        );
                    }
                    // The dispatcher types cannot share one binding (the
                    // loop is monomorphised over `D`), so each shape enters
                    // the loop from its own arm — enumerated, eight (O-BX30),
                    // each alone or with slot 6 outermost (`SlotSplit`: XH4f,
                    // XH5a; XH5b-3's `shape!`, sixteen compositions); the
                    // halt wiring is one generic helper. Nothing armed
                    // keeps the refusing stub, so LAW E-1 stays true by
                    // construction. A Binance shape splits by route venue
                    // (`VenueSplit`), built from the router's own route.
                    //
                    // PVM PL3 (impl-08 §4.7.5, D19): the seam where the
                    // live arm's boot snapshot reaches slot 8's
                    // configuration — after the arms' venue reads, before
                    // the loop configures the member. Slot 8 is PAPER
                    // ONLY: no arm reads for it (`None`), so a paper boot
                    // passes untouched; the cli never sets the live permit
                    // (PL2), and arming is the operator's act.
                    let mut pine_boot = pine_boot;
                    if let Some(pb) = pine_boot.as_mut() {
                        if let Err(reason) =
                            cli::pine_boot::attach_live_boot(&mut pb.cfg, pine_bn_rows.as_deref())
                        {
                            error!(
                                reason,
                                "pine: slot 8's live boot state refused — boot aborted"
                            );
                            if let Some(s) = &xmm_stop {
                                s.release();
                            }
                            if let Some(s) = &bin15_stop {
                                s.release();
                            }
                            join_reverse(handles);
                            return ExitCode::from(1);
                        }
                    }
                    let anchor = core_time::WallAnchor::now();
                    let paper = clob_dispatcher::PaperDispatcher::new()
                        .with_pm5_held_delay_ns(pm5_held_delay_ns);
                    let live_line = cli::exec_boot::render_slot_mask(eb.live_mask);
                    let bn_venue = core_types::VenueId::Binance as u8;
                    macro_rules! enter_loop {
                        ($d:expr, $what:expr) => {{
                            info!(live = %live_line, "{}", $what);
                            engine_loop_set_full(
                                cons,
                                $d,
                                obs,
                                requested,
                                vrp_boot.as_ref(),
                                xsd_boot.as_ref(),
                                bin15_boot.as_ref(),
                                xmm_boot.as_ref(),
                                hcv_boot.as_ref(),
                                regime_boot.as_ref(),
                                hyparb_boot.as_ref(),
                                har_boot.as_ref(),
                                pine_boot,
                                pm15_boot.as_ref(),
                                pmj_boot.as_ref(),
                                trend_boot.as_ref(),
                            )
                        }};
                    }
                    // A refusal past the arms' boot: slot 3's or slot 6's
                    // gateway (if any; never both) is released first, so the
                    // join never waits out its grace.
                    macro_rules! abort_boot {
                        ($($log:tt)*) => {{
                            error!($($log)*);
                            if let Some(s) = &xmm_stop {
                                s.release();
                            }
                            if let Some(s) = &bin15_stop {
                                s.release();
                            }
                            if let Some(s) = &pm15_stop {
                                s.release();
                            }
                            if let Some(s) = &pmj_stop {
                                s.release();
                            }
                            join_reverse(handles);
                            return ExitCode::from(1);
                        }};
                    }
                    macro_rules! finish_bn {
                        ($d:expr, $split_aliases:expr, $specs:expr) => {
                            if let Err(reason) = finish_bn_boot(&mut $d, $split_aliases, &$specs) {
                                abort_boot!(%reason, "exec: binance arm refused — boot aborted");
                            }
                        };
                    }
                    macro_rules! finish_xmm {
                        ($d:expr, $specs:expr) => {
                            if let Err(reason) = finish_xmm_boot(&mut $d, &$specs) {
                                abort_boot!(%reason, "xmm: slot 6's gateway arm refused — boot aborted");
                            }
                        };
                    }
                    // XMM XH5b-3: every shape enters the loop through
                    // `shape!` — alone, or with slot 6 outermost when its
                    // gateway arm booted (`SlotSplit(6, <shape>, xmm)`):
                    // one macro over the shapes, sixteen compositions, no
                    // `dyn`. `bn(<specs>, <hops>)` names a shape's Binance
                    // symbols and the path from the shape to its
                    // `VenueSplit`, whose aliases the Binance arm finishes
                    // with; slot 6's split adds one `a()`, slot 3's one more
                    // (XMM XH4i-5: innermost, `SlotSplit(3, <shape>,
                    // Option<arm>)` — no slot, `NO_SLOT`, when its gateway
                    // arm is absent — so the compositions stay sixteen). A halt cancels
                    // the halted slot's orders alone (XH5a,
                    // `OrderDispatch::cancel_slot`), through every nesting.
                    macro_rules! shape {
                        (
                            $inner:expr,
                            $what:expr,
                            $beside:expr
                            $(, bn($specs:expr $(, $hop:ident)*))?
                        ) => {
                            // COPY: boot, once — the shape's arms move by
                            // value into their splits and the router (KiB;
                            // the gateway arms' 1 792 B noted at their
                            // boots). Rejected: boxing (every verb would
                            // chase a pointer).
                            match xmm_arm {
                                None => {
                                    let inner = exec_router::SlotSplit::new(
                                        pmj_slot,
                                        exec_router::SlotSplit::new(
                                            pm15_slot,
                                            exec_router::SlotSplit::new(bin15_slot, $inner, bin15_gw),
                                            pm15_arm,
                                        ),
                                        pmj_arm,
                                    );
                                    let mut d = exec_router::RoutedDispatcher::new(
                                        eb.route, paper, inner, anchor,
                                    );
                                    wire_exec_halts(&mut d, &eb, halt_mask, aliases);
                                    $(
                                        let split_aliases = *d.live().a().a().a()$(.$hop())*.aliases();
                                        finish_bn!(d, split_aliases, $specs);
                                    )?
                                    enter_loop!(d, $what)
                                }
                                Some((xmm, xspecs, net)) => {
                                    let split = exec_router::SlotSplit::new(
                                        cli::exec_boot::XMM_SLOT as u8,
                                        exec_router::SlotSplit::new(
                                            pmj_slot,
                                            exec_router::SlotSplit::new(
                                                pm15_slot,
                                                exec_router::SlotSplit::new(bin15_slot, $inner, bin15_gw),
                                                pm15_arm,
                                            ),
                                            pmj_arm,
                                        ),
                                        xmm,
                                    );
                                    let mut d = exec_router::RoutedDispatcher::new(
                                        eb.route, paper, split, anchor,
                                    );
                                    wire_exec_halts(&mut d, &eb, halt_mask, aliases);
                                    $(
                                        let split_aliases = *d.live().a().a().a().a()$(.$hop())*.aliases();
                                        finish_bn!(d, split_aliases, $specs);
                                    )?
                                    finish_xmm!(d, xspecs);
                                    enter_loop!(d, xmm_line(net, $beside))
                                }
                            }
                        };
                    }
                    const REAL: &str = "running strategy-set with LIVE slots — real orders will be \
                                        submitted";
                    match (hl_arm, bn_arm, hyparb_live) {
                        (Some(arm), None, None) => shape!(arm, REAL, "the operator's arm"),
                        (Some(arm), None, Some(live)) => shape!(
                            exec_router::SlotSplit::new(cli::hyparb_live::SLOT, arm, live),
                            "running strategy-set with LIVE slots on TWO arms (slot 0 on its own \
                             wallet) — real orders will be submitted",
                            "the operator's arm and slot 0's wallet"
                        ),
                        (None, None, Some(live)) => shape!(
                            exec_router::SlotSplit::new(
                                cli::hyparb_live::SLOT,
                                exec_router::NullLiveDispatcher::new(),
                                live,
                            ),
                            "running strategy-set with slot 0 LIVE on its own wallet — real \
                             orders will be submitted",
                            "slot 0's wallet"
                        ),
                        (None, None, None) => {
                            // Nothing armed (but slot 6, if it booted): the
                            // refusing stub, so a live slot on a venue with
                            // no arm cannot exist here (already refused by
                            // `exec_boot::resolve`).
                            //
                            // E6: `WallAnchor::now()` above is the anchor
                            // the venue-fill ledger's 00:00Z day epoch
                            // needs — an `Order`'s `ts_ns` is monotonic and
                            // the day cap is a wall-clock fact. The ledger
                            // is left UNSEEDED: every live PLACE is refused
                            // until the arm's reconciler reports success.
                            shape!(
                                exec_router::NullLiveDispatcher::new(),
                                "running strategy-set PAPER (exec artifact present, nothing \
                                 armed) — no orders will be submitted",
                                "no other arm"
                            )
                        }
                        (None, Some((bn, specs)), None) => shape!(
                            exec_router::VenueSplit::new(
                                bn_venue,
                                exec_router::NullLiveDispatcher::new(),
                                bn,
                                &eb.route,
                            ),
                            REAL,
                            "the Binance arm",
                            bn(specs)
                        ),
                        (Some(arm), Some((bn, specs)), None) => shape!(
                            exec_router::VenueSplit::new(bn_venue, arm, bn, &eb.route),
                            "running strategy-set with LIVE slots on TWO venue arms \
                             (hyperliquid, binance) — real orders will be submitted",
                            "the operator's arm and the Binance arm",
                            bn(specs)
                        ),
                        (None, Some((bn, specs)), Some(live)) => shape!(
                            exec_router::SlotSplit::new(
                                cli::hyparb_live::SLOT,
                                exec_router::VenueSplit::new(
                                    bn_venue,
                                    exec_router::NullLiveDispatcher::new(),
                                    bn,
                                    &eb.route,
                                ),
                                live,
                            ),
                            "running strategy-set with LIVE slots on TWO arms (binance; slot 0 \
                             on its own wallet) — real orders will be submitted",
                            "the Binance arm and slot 0's wallet",
                            bn(specs, a)
                        ),
                        (Some(arm), Some((bn, specs)), Some(live)) => shape!(
                            exec_router::SlotSplit::new(
                                cli::hyparb_live::SLOT,
                                exec_router::VenueSplit::new(bn_venue, arm, bn, &eb.route),
                                live,
                            ),
                            "running strategy-set with LIVE slots on THREE arms (hyperliquid, \
                             binance; slot 0 on its own wallet) — real orders will be submitted",
                            "the operator's arm, the Binance arm and slot 0's wallet",
                            bn(specs, a)
                        ),
                    }
                }
            }
        }
        (other, _, Err(e)) => {
            error!(strategy = other, error = %e, "unknown --strategy value");
            join_reverse(handles);
            return ExitCode::from(1);
        }
    };
    let exit_code = match result {
        EngineLoopResult::Done(stats) => {
            info!(?stats, "engine loop exited cleanly");
            ExitCode::SUCCESS
        }
        EngineLoopResult::Failed(reason) => {
            error!(reason, "engine loop failed at boot");
            ExitCode::from(1)
        }
    };

    // -- Reverse-order join (ingress threads first, then obs) --
    // XMM XH4f: the loop returned, so slot 6's arm is done with its
    // gateway (its shutdown ran in the drain): release the thread. XMM
    // XH4i-5: slot 3's, alike.
    if let Some(s) = &xmm_stop {
        s.release();
    }
    if let Some(s) = &bin15_stop {
        s.release();
    }
    if let Some(s) = &pm15_stop {
        s.release();
    }
    if let Some(s) = &pmj_stop {
        s.release();
    }
    join_reverse(handles);
    for h in obs_handles.into_iter().rev() {
        let name = h.thread().name().unwrap_or("<obs>").to_string();
        if let Err(e) = h.join() {
            tracing::error!(thread = %name, error = ?e, "obs thread join panicked");
        }
    }
    info!("clean shutdown");
    exit_code
}

#[cfg(test)]
mod strategy_name_pin {
    //! BIN15 O5: the regression pin for the arm/mask drift of 2026-09-12 —
    //! a name the mask table accepted that this binary would not boot.
    //! S16-1c retired both lists: the set arm boots whatever
    //! `strategy_set::parse_strategy` accepts (its tests carry the names
    //! and the legacy oracle), so what stays pinned here is this binary's
    //! own use of the parser.

    /// The legacy standalone arms match BEFORE the set arm, so neither
    /// name may parse as a set — it would shadow that set.
    #[test]
    fn the_legacy_arms_shadow_no_set() {
        for legacy in ["rule-tree", "ev"] {
            assert!(strategy_set::parse_strategy(legacy).is_err(), "{legacy}");
        }
    }

    /// XMM XH5e: the preflight's `--strategy` is a bootable set holding the
    /// xmm member — the engine-instance check's `bin15+xmm` among them, and
    /// since S16-1c in any order (`xmm+bin15` was refused before).
    #[test]
    fn the_preflight_takes_a_bootable_set_holding_xmm() {
        for ok in [
            "xmm",
            "ai+xmm",
            "bin15+xmm",
            "xmm+bin15",
            "ai+vrp+xsd+bin15+hyparb+xmm+hcv",
            "all",
        ] {
            assert!(super::holds_xmm(ok), "{ok}");
        }
        for no in [
            "bin15",
            "ai",
            "ai+vrp+xsd+bin15+hyparb",
            "xmmx",
            "XMM",
            "xmm+",
            "all+xmm",
            "",
        ] {
            assert!(!super::holds_xmm(no), "{no}");
        }
    }
}

#[cfg(test)]
mod exec_smoke_args {
    //! BX11 (the parser review's P-2): the account tools take their own
    //! flags and no other (`BN_TOOL_CONFLICTS`).
    use clap::{CommandFactory, Parser};

    /// The account tools' own flags.
    const TOOLS: [&str; 12] = [
        "binance_setup",
        "binance_flatten",
        "bn_network",
        "confirm",
        "bn_symbol",
        "bn_leverage",
        "bn_leverage_cap",
        "bn_sign_tradfi",
        "bn_reassert",
        "bn_cancel_first",
        "bn_close_bps",
        "bn_ops_hmac",
    ];

    /// Every `exec-smoke` flag that is not a tool's own conflicts with both
    /// tools — a flag added later without joining the list fails here.
    #[test]
    fn each_tool_conflicts_with_every_flag_not_its_own() {
        let cli = super::Cli::command();
        let smoke = cli.find_subcommand("exec-smoke").expect("exec-smoke");
        for tool in ["binance_setup", "binance_flatten"] {
            let t = smoke.get_arguments().find(|a| a.get_id() == tool).expect("the tool's flag");
            let conflicts = smoke.get_arg_conflicts_with(t);
            for a in smoke.get_arguments() {
                let id = a.get_id().as_str();
                if TOOLS.contains(&id) || id == "help" {
                    continue;
                }
                assert!(conflicts.iter().any(|c| c.get_id() == id), "`{id}` parses beside `{tool}`");
            }
        }
    }

    /// The reviewer's case and its kin are refused; the tools' own flags
    /// still parse.
    #[test]
    fn a_battery_flag_beside_a_tool_is_refused() {
        let refused: [&[&str]; 6] = [
            &["--binance-flatten", "um", "--bn-um-symbol", "ETHUSDT"],
            &["--binance-flatten", "um", "--bn-network", "mainnet", "--confirm", "--bn-um-symbol", "ETHUSDT"],
            &["--binance-setup", "um", "--bn-rest"],
            &["--binance-setup", "cm", "--bn-cm-symbol", "BTCUSD_PERP"],
            &["--binance-flatten", "um", "--bn-drill", "gap"],
            &["--binance-flatten", "um", "--px", "1"],
        ];
        for args in refused {
            let mut argv = vec!["multivenue-engine", "exec-smoke"];
            argv.extend_from_slice(args);
            assert!(super::Cli::try_parse_from(&argv).is_err(), "{argv:?} parsed");
        }
        // The parser review's P2-2: a tool's flag beside another mode, and
        // no tool, is refused too (clap waives a `requires` of a flag that
        // conflicts with one present; a group's, never).
        let modes: [&[&str]; 4] = [&["--lifecycle"], &["--offline"], &["--binance", "um", "--lifecycle"], &["--binance-probe"]];
        let owns: [&[&str]; 10] = [
            &["--bn-leverage", "5"],
            &["--bn-leverage-cap", "10"],
            &["--bn-sign-tradfi"],
            &["--bn-reassert"],
            &["--bn-cancel-first"],
            &["--bn-close-bps", "50"],
            &["--bn-network", "mainnet"],
            &["--confirm"],
            &["--bn-symbol", "BTCUSDT"],
            &["--bn-ops-hmac"],
        ];
        for mode in modes {
            for own in owns {
                let mut argv = vec!["multivenue-engine", "exec-smoke"];
                argv.extend_from_slice(mode);
                argv.extend_from_slice(own);
                assert!(super::Cli::try_parse_from(&argv).is_err(), "{argv:?} parsed");
            }
        }
        let ok: [&[&str]; 2] = [
            &["--binance-flatten", "um", "--bn-symbol", "BTCUSDT", "--bn-network", "mainnet", "--confirm", "--bn-cancel-first"],
            &["--binance-setup", "cm", "--bn-symbol", "BTCUSD_PERP", "--bn-leverage", "5", "--bn-reassert"],
        ];
        for args in ok {
            let mut argv = vec!["multivenue-engine", "exec-smoke"];
            argv.extend_from_slice(args);
            assert!(super::Cli::try_parse_from(&argv).is_ok(), "{argv:?} refused");
        }
    }

    /// `exec-smoke <args>`'s parse.
    fn smoke(args: &[&str]) -> Result<super::ExecSmokeArgs, clap::Error> {
        let mut argv = vec!["multivenue-engine", "exec-smoke"];
        argv.extend_from_slice(args);
        super::Cli::try_parse_from(&argv).map(|c| match c.cmd {
            super::Cmd::ExecSmoke(a) => a,
            _ => panic!("not exec-smoke"),
        })
    }

    /// BX8: the probe's word is `futures` — alone, the K-probes as before —
    /// or `spot`, nothing else; the battery's spot flags need `--binance`
    /// (alone, each is refused) and default to BTCUSDT and the Demo
    /// adoption cap; the product list's words are the battery's to judge.
    #[cfg(feature = "arm-binance")]
    #[test]
    fn spots_flags_parse_where_they_belong() {
        assert_eq!(smoke(&["--binance-probe"]).unwrap().binance_probe.as_deref(), Some("futures"));
        assert_eq!(smoke(&["--binance-probe", "spot"]).unwrap().binance_probe.as_deref(), Some("spot"));
        assert_eq!(smoke(&["--binance-probe", "options"]).unwrap().binance_probe.as_deref(), Some("options"));
        assert_eq!(smoke(&["--binance-probe", "equity"]).unwrap().binance_probe.as_deref(), Some("equity"), "BX10 (S-1)");
        assert!(smoke(&["--binance-probe", "equity", "--bn-stream-confirm"]).unwrap().bn_stream_confirm);
        assert!(smoke(&["--bn-stream-confirm"]).is_err(), "the probe's word, with the probe only");
        assert!(smoke(&["--binance-probe", "equity", "--confirm"]).is_err(), "the account tools' word is theirs");
        assert_eq!(smoke(&["--binance-probe=futures"]).unwrap().binance_probe.as_deref(), Some("futures"));
        assert_eq!(smoke(&["--offline"]).unwrap().binance_probe, None);
        assert!(smoke(&["--binance-probe", "coinm"]).is_err(), "an unknown probe word");
        assert!(smoke(&["--binance-probe", "spot", "--lifecycle"]).is_err());
        let a = smoke(&["--binance", "um,spot", "--lifecycle"]).unwrap();
        assert_eq!((a.binance.as_deref(), a.bn_spot_symbol.as_str(), a.bn_adopt_usd), (Some("um,spot"), "BTCUSDT", None), "Demo's default at the spec");
        let a = smoke(&["--binance", "spot", "--lifecycle", "--bn-spot-symbol", "TSLABUSDT", "--bn-adopt-usd", "0"]).unwrap();
        assert_eq!((a.bn_spot_symbol.as_str(), a.bn_adopt_usd), ("TSLABUSDT", Some(0)));
        for orphan in [&["--bn-spot-symbol", "BTCUSDT"][..], &["--bn-adopt-usd", "5"][..]] {
            assert!(smoke(orphan).is_err(), "{orphan:?} parsed without --binance");
        }
        assert_eq!(cli::bn_battery::parse_products("um,spot"), Ok((true, false, true, false)));
        assert_eq!(cli::bn_battery::parse_products("options"), Ok((false, false, false, true)), "BX9: the options battery");
        let a = smoke(&["--binance", "options", "--lifecycle"]).unwrap();
        assert_eq!(a.binance.as_deref(), Some("options"));
    }

    /// BX10 (S-3): the Binance Stocks battery's flags parse with
    /// `--binance` only; the D5 keys have no default; the session and
    /// tokenize take their words alone; equity runs alone.
    #[cfg(feature = "arm-binance")]
    #[test]
    fn the_equity_batterys_flags_parse_where_they_belong() {
        let a = smoke(&[
            "--binance", "equity", "--lifecycle", "--bn-eq-session", "RTH", "--bn-eq-tokenize", "0", "--bn-eq-quote", "USDC", "--bn-usd", "6",
            "--bn-confirm-mainnet",
        ])
        .unwrap();
        assert_eq!(
            (a.binance.as_deref(), a.bn_eq_symbol.as_str(), a.bn_eq_session.as_deref(), a.bn_eq_tokenize, a.bn_eq_quote.as_deref(), a.bn_eq_ttl_ms),
            (Some("equity"), "AAPL", Some("RTH"), Some(0), Some("USDC"), 60_000)
        );
        assert!(a.bn_confirm_mainnet);
        let a = smoke(&["--binance", "equity", "--lifecycle"]).unwrap();
        assert_eq!((a.bn_eq_session, a.bn_eq_tokenize, a.bn_eq_quote, a.bn_confirm_mainnet), (None, None, None, false), "no D5 default; no word");
        assert!(smoke(&["--binance", "equity", "--lifecycle", "--bn-eq-tokenize", "2"]).is_err());
        assert!(smoke(&["--binance", "equity", "--lifecycle", "--bn-eq-session", "rth"]).is_err());
        for orphan in [&["--bn-confirm-mainnet"][..], &["--bn-eq-session", "RTH"][..], &["--bn-eq-quote", "USDC"][..]] {
            assert!(smoke(orphan).is_err(), "{orphan:?} parsed without --binance");
        }
        assert!(cli::bn_battery::parse_products("um,equity").is_err(), "equity runs alone");
    }

    /// BX13: the R0 ramp's reach parses with `--binance` only, takes the
    /// battery's word, and refuses the counts R0 fixes (a count passed
    /// beside the reach would be read as nothing); the account tools'
    /// reach and word stay theirs.
    #[test]
    fn the_r0_reach_parses_where_it_belongs() {
        let a = smoke(&["--binance", "um,cm,spot", "--lifecycle", "--bn-mainnet", "--bn-confirm-mainnet"]).unwrap();
        assert!(a.bn_mainnet && a.bn_confirm_mainnet);
        let a = smoke(&["--binance", "options", "--lifecycle", "--bn-mainnet"]).unwrap();
        assert!(a.bn_mainnet && !a.bn_confirm_mainnet, "the plan only: no word");
        let a = smoke(&["--binance", "um", "--lifecycle", "--bn-mainnet", "--bn-drill", "gap", "--bn-confirm-mainnet"]).unwrap();
        assert_eq!(a.bn_drill.as_deref(), Some("gap"), "the dead-man's R0 bar is the gap drill's run");
        assert!(!smoke(&["--binance", "um", "--lifecycle"]).unwrap().bn_mainnet, "Demo by default");
        // The parser review's round 2: beside equity (mainnet by nature)
        // the reach is refused before anything runs.
        let eq = smoke(&["--binance", "equity", "--lifecycle", "--bn-mainnet"]).unwrap();
        assert!(super::equity_reach_refused(&eq).is_some(), "the R0 reach beside the Stocks battery");
        assert!(super::equity_reach_refused(&smoke(&["--binance", "equity", "--lifecycle"]).unwrap()).is_none());
        for refused in [
            &["--bn-mainnet"][..],
            &["--binance", "um", "--lifecycle", "--bn-mainnet", "--bn-cycles", "20"][..],
            &["--binance", "cm", "--lifecycle", "--bn-mainnet", "--bn-fill-pairs", "20"][..],
            &["--binance", "um", "--lifecycle", "--bn-network", "mainnet"][..],
            &["--binance", "um", "--lifecycle", "--bn-mainnet", "--confirm"][..],
            &["--binance-flatten", "um", "--bn-mainnet"][..],
        ] {
            assert!(smoke(refused).is_err(), "{refused:?} parsed");
        }
    }
}

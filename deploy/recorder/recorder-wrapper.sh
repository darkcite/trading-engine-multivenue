#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright 2026 Anton (darkcite)
#
# recorder-wrapper.sh — runs the RECORDER build of multivenue-engine
# (crates/cli/src/recorder.rs): the feeds and the PMLR capture, no strategy,
# no order path, no key. systemd's multivenue-recorder.service runs it; it
# execs the engine, so the unit's MainPID is the engine.
#
# It refuses (exit 78, the unit then ends FAILED instead of relaunching) when
# the binary is not the recorder build or a config file is missing. When the
# host already runs an engine it waits 30 s and exits 1, so the unit retries. The binary itself refuses a key in the
# environment and every trading flag.
#
# Files, all under $MULTIVENUE_DIR (default ~/multivenue):
#   recorder.env    the four feed hosts (public names, no secret)
#   universe.toml   what to record (the main repo's grammar)
set -u

SELF="$(readlink -f "$0")"
REPO="$(cd "${SELF%/*}/../.." && pwd -P)" || exit 78
BIN="${RECORDER_BIN:-$REPO/target/release/multivenue-engine}"
MV="${MULTIVENUE_DIR:-$HOME/multivenue}"

say() { echo "recorder-wrapper: $*" >&2; }
refuse() {
  say "refusing — $*"
  exit 78
}

[ -x "$BIN" ] || refuse "$BIN is missing"
[ -f "$MV/recorder.env" ] || refuse "$MV/recorder.env is missing (recorder.env.template)"
[ -f "$MV/universe.toml" ] || refuse "$MV/universe.toml is missing (universe.toml.recorder)"
if pgrep -f 'multivenue-engin[e] run' >/dev/null 2>&1; then
  say "another multivenue-engine run is live on this host — backing off (ONE ENGINE)"
  sleep 30
  exit 1
fi

set -a
# shellcheck disable=SC1091 # the operator's file, by design
. "$MV/recorder.env"
set +a
for k in POLYMARKET_CLOB_HOST POLYMARKET_GAMMA_HOST BINANCE_WS_HOST ALCHEMY_HOST; do
  [ -n "${!k:-}" ] || refuse "$k is empty or absent in recorder.env"
done

ulimit -S -n 8192 2>/dev/null || say "ulimit -n 8192 refused (hard $(ulimit -Hn))"

# Only the recorder build answers `0<TAB>record`; the full build does not know
# the name and exits 78. Nothing boots to ask.
[ "$("$BIN" strategy-mask record 2>/dev/null)" = $'0\trecord' ] ||
  refuse "$BIN is not the recorder build (cargo build --release -p cli --no-default-features --features profile-recorder)"

# shellcheck disable=SC2086 # RECORDER_ARGS is a flag list, split on purpose
exec "$BIN" run --paper --strategy record --env-file /dev/null \
  --universe "$MV/universe.toml" ${RECORDER_ARGS:-}

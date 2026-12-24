#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright 2026 Anton (darkcite)
#
# host-setup.sh — makes a fresh Ubuntu 24.04 host a recorder. Run as root from
# the release tree at /opt/multivenue/<name>:
#
#   deploy/recorder/host-setup.sh           install; starts nothing
#   deploy/recorder/host-setup.sh --start   install, then start the recorder
#   deploy/recorder/host-setup.sh --check   read-only: what is and is not there
#
# Safe to run again: it never overwrites recorder.env, universe.toml or
# keep.conf, and it deletes nothing. No key belongs on this host.
set -eu
export LC_ALL=C

SELF="$(readlink -f "$0")"
HERE="${SELF%/*}"
TREE="$(cd "$HERE/../.." && pwd -P)"
ROOT="${RECORDER_ROOT:-}" # a scratch prefix, for the tests
MV="$ROOT/home/mv/multivenue"
UNITS="$ROOT/etc/systemd/system"
mode="${1:-install}"
missing=0

say() { echo "host-setup: $*"; }
die() {
  echo "host-setup: $*" >&2
  exit 78
}
need() { # <what> <command...>
  local what="$1"
  shift
  if "$@" >/dev/null 2>&1; then say "ok       $what"; else
    say "MISSING  $what"
    missing=$((missing + 1))
  fi
}
run() { if [ -n "$ROOT" ]; then say "(would run) $*"; else "$@"; fi; }

systemd_ok() { [ "$(systemctl --version | awk 'NR == 1 { print $2 }')" -ge 254 ]; }
clock_ok() { chronyc tracking | awk '/^System time/ { ok = $4 < 0.1 } END { exit !ok }'; }
link_ok() { [ "$(readlink -f "$ROOT/opt/multivenue/current")" = "$TREE" ]; }
build_ok() { [ "$("$TREE/target/release/multivenue-engine" strategy-mask record)" = $'0\trecord' ]; }
disk_ok() { [ "$(df -P -BG / | awk 'NR == 2 { sub(/G/, "", $2); print $2 }')" -ge 110 ]; }

check() {
  need "CPU with AVX2 (the x86-64-v3 build)" grep -qw avx2 /proc/cpuinfo
  need "systemd 254 or newer" systemd_ok
  need "zstd" command -v zstd
  need "chrony, clock within 0.1 s" clock_ok
  need "user mv" id mv
  need "/opt/multivenue/current is this tree" link_ok
  need "the recorder build of the engine" build_ok
  need "a disk of 120 GB or more" disk_ok
  for f in recorder.env universe.toml keep.conf; do need "$MV/$f" test -s "$MV/$f"; done
  for u in multivenue-recorder.service multivenue-recorder-roll.timer multivenue-recorder-daily.timer; do
    need "$u" test -f "$UNITS/$u"
  done
  if [ "$missing" -eq 0 ]; then say "ready"; else say "$missing missing"; fi
}

case "$mode" in
  --check)
    check
    [ "$missing" -eq 0 ]
    exit
    ;;
  install | --start) ;;
  *) die "usage: host-setup.sh [--start | --check]" ;;
esac

[ -n "$ROOT" ] || [ "$(id -u)" -eq 0 ] || die "run it as root"
if env | grep -Eq '^[A-Z0-9_]*(_KEY|_SECRET|_SEED|_PASSPHRASE)='; then
  die "there is a key in this environment; a recorder host holds none"
fi

if ! command -v zstd >/dev/null || ! command -v chronyd >/dev/null; then
  export DEBIAN_FRONTEND=noninteractive
  run apt-get update -q
  run apt-get install -y -q zstd chrony
fi
id mv >/dev/null 2>&1 || run useradd --create-home --shell /usr/sbin/nologin mv
own=(-o mv -g mv)
[ -n "$ROOT" ] && own=()
for d in "$MV" "$MV/logs" "$MV/logs/systemd" "$MV/archive"; do
  install -d ${own[@]+"${own[@]}"} -m 0700 "$d"
done
# Made here because systemd would create them as root.
for f in recorder.out recorder.err daily.out daily.err; do
  [ -e "$MV/logs/systemd/$f.log" ] || install ${own[@]+"${own[@]}"} -m 0600 /dev/null "$MV/logs/systemd/$f.log"
done
keep() { # <from> <to>: only when there is none yet
  if [ -e "$2" ]; then say "kept $2"; else
    install ${own[@]+"${own[@]}"} -m 0600 "$1" "$2"
    say "wrote $2: read it before the start"
  fi
}
keep "$HERE/recorder.env.template" "$MV/recorder.env"
keep "$HERE/universe.toml.recorder" "$MV/universe.toml"
keep "$HERE/keep.conf.template" "$MV/keep.conf"
install -d "$UNITS" "$ROOT/opt/multivenue"
install -m 0644 "$HERE"/systemd/* "$UNITS/"
ln -sfn "$TREE" "$ROOT/opt/multivenue/current"
run systemctl daemon-reload
if [ "$mode" = --start ]; then
  check
  [ "$missing" -eq 0 ] || die "not started: see the lines marked MISSING"
  run systemctl enable --now multivenue-recorder.service multivenue-recorder-roll.timer multivenue-recorder-daily.timer
  say "started; /state answers on 127.0.0.1:9191"
else
  say "installed, nothing started; next: --check, then --start"
fi

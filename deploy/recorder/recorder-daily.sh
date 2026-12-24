#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright 2026 Anton (darkcite)
#
# recorder-daily.sh — packs a recorder host's closed run directories and keeps
# its disk from filling. multivenue-recorder-daily.timer runs it as `mv`, a
# quarter of an hour after the daily roll. Linux only (GNU tar, zstd).
#
#   1. Every closed run-* without an archive is packed to
#      archive/run-<ns>.tar.zst, compared with the directory byte by byte, and
#      only then named with its .sha256.
#   2. A raw run directory goes when it is RAW_HOURS old and its archive is
#      there and unchanged.
#   3. An archive goes when it is KEEP_DAYS old AND was pulled home: beside it
#      lies a .pulled file with the same sha256, which recorder-pull.sh writes
#      after it checked its own copy. Under MIN_FREE_GIB both waits are dropped;
#      the .sha256 and the .pulled file never are.
#
# The newest run-* is the live one and is never touched. Exit 1 when something
# needs the operator (the unit then shows as failed): a pack that does not
# match, or a disk still under MIN_FREE_GIB. Knobs: ~/multivenue/keep.conf.
set -u
export LC_ALL=C
shopt -s nullglob

MV="${MULTIVENUE_DIR:-$HOME/multivenue}"
LOGS="${MULTIVENUE_LOG_DIR:-$MV/logs}"
ARCH="$MV/archive"
RAW_HOURS=72 KEEP_DAYS=30 MIN_FREE_GIB=25 ZSTD_LEVEL=3
# shellcheck disable=SC1091 # the operator's KEY=VALUE file
[ -f "$MV/keep.conf" ] && . "$MV/keep.conf"

bad=0
say() { echo "$(date -u +%FT%TZ) recorder-daily: $*"; }
free_gib() { df -P -BG "$LOGS" | awk 'NR == 2 { sub(/G$/, "", $4); print $4 }'; }
hours_old() { echo $((($(date +%s) - ${1#run-} / 1000000000) / 3600)); }
sound() { (cd "$ARCH" && sha256sum --status -c "$1.tar.zst.sha256" 2>/dev/null); }
pulled() { [ -f "$ARCH/$1.tar.zst.pulled" ] && cmp -s "$ARCH/$1.tar.zst.pulled" "$ARCH/$1.tar.zst.sha256"; }
pack() { # <run>: to its .tmp, then read back against the directory
  set -o pipefail
  tar -C "$LOGS" -cf - "$1" | zstd -q -f "-$ZSTD_LEVEL" -T2 -o "$ARCH/$1.tar.zst.tmp" &&
    zstd -dcq "$ARCH/$1.tar.zst.tmp" | tar -C "$LOGS" -df - >/dev/null 2>&1
}

[ -d "$LOGS" ] || {
  say "no $LOGS"
  exit 1
}
mkdir -p "$ARCH" || exit 1
exec 9>"$ARCH/.lock"
flock -n 9 || {
  say "another pass is running"
  exit 0
}

runs=()
for d in "$LOGS"/run-*; do
  n="${d##*/}"
  [ -d "$d" ] && [[ "${n#run-}" =~ ^[0-9]+$ ]] && runs+=("$n")
done
# Equal-width ns stamps: name order is age order, and the newest is live.
[ "${#runs[@]}" -gt 0 ] && unset 'runs[${#runs[@]}-1]'

for n in ${runs[@]+"${runs[@]}"}; do
  [ -f "$ARCH/$n.tar.zst.sha256" ] && continue
  if rmdir "$LOGS/$n" 2>/dev/null; then
    say "$n was empty (a boot that died): removed"
    continue
  fi
  need=$(($(du -sBG "$LOGS/$n" | cut -f1 | tr -d G) / 2 + 1))
  if [ "$(free_gib)" -le "$need" ]; then
    say "$n: no room to pack it ($need GiB wanted)"
    bad=1
    break
  fi
  if (pack "$n"); then
    mv "$ARCH/$n.tar.zst.tmp" "$ARCH/$n.tar.zst" &&
      (cd "$ARCH" && sha256sum "$n.tar.zst" >.sum && mv .sum "$n.tar.zst.sha256")
    say "$n packed: $(du -sh "$LOGS/$n" | cut -f1) to $(du -h "$ARCH/$n.tar.zst" | cut -f1)"
  else
    say "$n: the pack does not match the directory; kept, not packed"
    bad=1
  fi
done

for n in ${runs[@]+"${runs[@]}"}; do
  [ -d "$LOGS/$n" ] || continue
  tight=0
  [ "$(free_gib)" -lt "$MIN_FREE_GIB" ] && tight=1
  [ "$(hours_old "$n")" -ge "$RAW_HOURS" ] || [ "$tight" = 1 ] || continue
  if sound "$n"; then
    rm -r "${LOGS:?}/${n:?}" && say "$n: raw directory removed, the archive stays"
  else
    say "$n: no sound archive, raw directory kept"
    bad=1
  fi
done

left=0
for a in "$ARCH"/run-*.tar.zst; do
  n="${a##*/}"
  n="${n%.tar.zst}"
  pulled "$n" || {
    left=$((left + 1))
    continue
  }
  tight=0
  [ "$(free_gib)" -lt "$MIN_FREE_GIB" ] && tight=1
  [ "$(hours_old "$n")" -ge $((KEEP_DAYS * 24)) ] || [ "$tight" = 1 ] || continue
  rm -f "$a" "$a.sha256" "$a.pulled" && say "$n: archive removed, it was pulled home"
done

if [ "$(free_gib)" -lt "$MIN_FREE_GIB" ]; then
  say "only $(free_gib) GiB free (floor $MIN_FREE_GIB); $left archive(s) not pulled home yet"
  bad=1
fi
exit "$bad"

#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright 2026 Anton (darkcite)
#
# recorder-pull.sh — brings a recorder host's packed days home and tells the
# host which ones arrived. Runs at home (macOS or Linux), over ssh:
#
#   recorder-pull.sh <ssh host> <local directory>
#
# A file is taken when the host has its .sha256 and the local copy is missing or
# different; a cut transfer goes on where it stopped. Only after the local copy
# matches does the host get a .pulled file, which lets recorder-daily.sh delete
# its own copy later. Nothing on the host is deleted from here.
#
#   MIN_FREE_GIB   stop under this much local room (default 20)
#   NOTIFY         a command that takes one text argument, called on failure
#                  (scripts/notify-send.sh)
# The ssh login needs `sudo -n -u mv`, or to be root.
set -u
export LC_ALL=C

[ $# -eq 2 ] || {
  echo "usage: recorder-pull.sh <ssh host> <local directory>" >&2
  exit 64
}
HOST="$1" TO="$2" FROM="${RECORDER_ARCHIVE:-/home/mv/multivenue/archive}"

say() { echo "$(date -u +%FT%TZ) recorder-pull: $*"; }
fail() {
  say "$*" >&2
  [ -n "${NOTIFY:-}" ] && "$NOTIFY" "recorder pull from $HOST: $*"
  exit 1
}
there() { ssh -o BatchMode=yes -o ConnectTimeout=15 -o ServerAliveInterval=15 "$HOST" "sudo -n -u mv sh -c '$1'" </dev/null; }
sum() { if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1; }
size() { wc -c <"$1" | tr -d ' '; }

mkdir -p "$TO" || exit 1
list="$(there "cd $FROM && for f in run-*.tar.zst.sha256; do [ -f \"\$f\" ] && echo \$(cat \"\$f\") \$(wc -c < \"\${f%.sha256}\"); done; true")" ||
  fail "the host does not answer, or $FROM is not readable there"
got=0 had=0
while read -r want name bytes; do
  [ -n "$want" ] || continue
  [[ "$name" =~ ^run-[0-9]+\.tar\.zst$ && "$want" =~ ^[0-9a-f]{64}$ && "$bytes" =~ ^[0-9]+$ ]] || fail "the host's list has a line that is no archive"
  if [ -f "$TO/$name" ] && [ "$(sum "$TO/$name")" = "$want" ]; then
    had=$((had + 1))
  else
    free=$(df -Pk "$TO" | awk 'NR == 2 { print int($4 / 1048576) }')
    [ "$free" -ge $((${MIN_FREE_GIB:-20} + bytes / 1073741824)) ] || fail "only $free GiB free here; $name not taken"
    part="$TO/.$name.part"
    have=0
    [ -f "$part" ] && have="$(size "$part")"
    there "tail -c +$((have + 1)) $FROM/$name" >>"$part" ||
      fail "$name was cut off at $(size "$part") of $bytes bytes; the next run goes on from there"
    if [ "$(sum "$part")" != "$want" ]; then
      rm -f "$part"
      fail "$name does not match its checksum; the next run takes it whole"
    fi
    mv "$part" "$TO/$name" || fail "cannot write $TO/$name"
    got=$((got + 1))
    say "$name: $bytes bytes"
  fi
  there "cp $FROM/$name.sha256 $FROM/$name.pulled" || fail "$name is home, but the host did not take the note"
done <<<"$list"
say "$got taken, $had already here"

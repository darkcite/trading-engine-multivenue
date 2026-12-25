# deploy/recorder — a market-data recorder on a Linux VM

The recorder build of `multivenue-engine`: every feed in `universe.toml`,
captured to PMLR run directories. No strategy runs, no order path is reachable,
no key is read — a key in the environment refuses the boot
(`crates/cli/src/recorder.rs`).

| File | Goes to |
|---|---|
| `recorder-wrapper.sh` | stays in the release tree |
| `recorder.env.template` | `~mv/multivenue/recorder.env` |
| `universe.toml.recorder` | `~mv/multivenue/universe.toml`, then edited |
| `keep.conf.template` | `~mv/multivenue/keep.conf` |
| `systemd/*` | `/etc/systemd/system/` |
| `host-setup.sh` | run once as root, from the release tree |
| `recorder-daily.sh` | stays in the release tree; the daily timer runs it |
| `recorder-pull.sh` | runs at home, over ssh |

## Build

    cargo build --release --locked -p cli \
      --no-default-features --features profile-recorder

Build with `RUSTFLAGS="-C target-cpu=x86-64-v3"`, or `native` on the host
itself: `.cargo/config.toml` asks for `znver3`, which an Intel host cannot run.
`multivenue-engine strategy-mask record` answers `0<TAB>record` on this build
and exits 78 on every other one; the wrapper asks it first.

## Host

Ubuntu 24.04 (systemd 254 or newer). Put the release tree at
`/opt/multivenue/<name>`, owned by root, then as root:

    deploy/recorder/host-setup.sh            # installs, starts nothing
    # read ~mv/multivenue/{recorder.env,universe.toml,keep.conf}
    deploy/recorder/host-setup.sh --check    # what is and is not there
    deploy/recorder/host-setup.sh --start

It makes the user `mv` (no login), its directories and the empty log files
(systemd would create those as root), installs zstd, chrony and the units, and
points `/opt/multivenue/current` at the tree. Run again it overwrites none of
the three files above. It refuses a key in its environment.

Do not run `deploy/ec2-pmj/host-setup.sh` here: it installs and, on a second
run, enables that host's timers, one of which archives and deletes old run
directories.

`/state` answers on `127.0.0.1:9191`. The roll timer restarts the recorder at
00:07 UTC, which closes the day's run directory; the gap is the boot time.

## Storage

`recorder-daily.sh` runs at 00:22 UTC. It packs every closed run directory with
zstd, reads the pack back against the directory, and writes its sha256. What it
deletes, and when (`keep.conf`):

| | Goes when | Never without |
|---|---|---|
| A raw run directory | 72 hours old | a pack whose checksum still holds |
| A packed day | 30 days old | the note that a checked copy is at home |

Under `MIN_FREE_GIB` both waits are dropped, but not the last column: a day that
was never pulled is never deleted, and the unit fails instead
(`systemctl --failed`).

At home, once a day:

    NOTIFY=scripts/notify-send.sh deploy/recorder/recorder-pull.sh <host> <dir>

It takes the packs that are not here yet, goes on after a cut, checks each one
and only then leaves the note on the host. The ssh login needs
`sudo -n -u mv`, or to be root. A host that is down makes it fail, so with
`NOTIFY` set it is also the daily sign of life.

## Checked, and not checked

- Checked offline: every refusal (a key, `--exec`, another strategy, the
  signing verbs), a failed boot leaving no run directory, the engine loop with
  no member draining 1,000 ticks and stopping on shutdown (a unit test), and
  no signing or order-encoding symbol in the release binary (`nm`).
- Checked by `claude-worker/tests/test_recorder_sh.py`: the three host scripts on
  a seeded tree, among them that a damaged pack, a wrong note and a full disk
  each delete nothing that has no second copy.
- Checked once by hand on Ubuntu 24.04 (24 December 2026, in a container, so
  systemd itself did not run): `host-setup.sh` as root, the daily pack as `mv`,
  the pull through `sudo`, and `systemd-analyze verify` over every unit.
- Checked once on live public feeds, on a Mac (25 December 2026, 20 minutes):
  Binance and Hyperliquid, no reconnect, no parse error, a clean stop;
  `capture-catalog` reads the run; every price change of three Hyperliquid coins
  equals an independent recorder's, in order. About 100 MB for three Binance
  symbols and four Hyperliquid coins.
- Checked on Linux (Ubuntu, aarch64, a virtual machine on the Mac, 25 December
  2026): three runs of 2.5 minutes, 1.28 million ticks, a clean stop each time.
  Against the independent recorder: in the quiet one every price change of BTC, ETH
  and SOL is the same, in the busy one the number of updates is (2,090 of 2,090;
  the venue's servers now and then send two sockets the same moment some 60 ms
  apart). The third crossed a quarter
  hour: both 15-minute markets rolled, with quotes 5 s after the expiry.
- NOT checked: a long run on the host that will be rented, under systemd. Do one of
  at most two hours before trusting it.

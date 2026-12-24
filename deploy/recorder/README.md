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
| `systemd/*` | `/etc/systemd/system/` |

## Build

    cargo build --release --locked -p cli \
      --no-default-features --features profile-recorder

Build with `RUSTFLAGS="-C target-cpu=x86-64-v3"`, or `native` on the host
itself: `.cargo/config.toml` asks for `znver3`, which an Intel host cannot run.
`multivenue-engine strategy-mask record` answers `0<TAB>record` on this build
and exits 78 on every other one; the wrapper asks it first.

## Host

Ubuntu 24.04 (systemd 254 or newer) with chrony. Do not run
`deploy/ec2-pmj/host-setup.sh` here: it installs and, on a second run, enables
that host's timers, one of which archives and deletes old run directories.

    useradd --create-home --shell /usr/sbin/nologin mv
    install -d -o mv -g mv -m 0700 /home/mv/multivenue \
      /home/mv/multivenue/logs /home/mv/multivenue/logs/systemd
    install -o mv -g mv -m 0600 /dev/null /home/mv/multivenue/logs/systemd/recorder.out.log
    install -o mv -g mv -m 0600 /dev/null /home/mv/multivenue/logs/systemd/recorder.err.log

The two empty logs come first on purpose: systemd would create them as root.
Put the release tree at `/opt/multivenue/<name>`, owned by root, and point the
link `/opt/multivenue/current` at it.

    systemctl enable --now multivenue-recorder.service
    systemctl enable --now multivenue-recorder-roll.timer

`/state` answers on `127.0.0.1:9191`. The roll timer restarts the recorder at
00:07 UTC, which closes the day's run directory; the gap is the boot time.

## Storage

Nothing here deletes or compresses data. `scripts/retention.sh` is written for
macOS (zsh, `df -g`); its Linux port is `retention_sweep` inside
`deploy/ec2-pmj/pmj-daily.sh`, tied to that host's daily lane. Before a long
run, lift that function into a script here, or size the disk for the whole
period and pull closed run directories off the host by hand.

## Checked, and not checked

- Checked offline: every refusal (a key, `--exec`, another strategy, the
  signing verbs), a failed boot leaving no run directory, the engine loop with
  no member draining 1,000 ticks and stopping on shutdown (a unit test), and
  no signing or order-encoding symbol in the release binary (`nm`).
- NOT checked: a complete boot and a run on live public feeds from Linux, and
  `capture-catalog` over what it writes. Do one of at most two
  hours before trusting a recorder host, and compare its tick counts with the
  Mac's run of the same window.

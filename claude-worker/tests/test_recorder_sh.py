# SPDX-License-Identifier: Apache-2.0
# Copyright 2026 Anton (darkcite)
"""deploy/recorder's three host scripts, run as scripts on a seeded tree.

`recorder-daily.sh` deletes capture data unattended, so the property under test
is always the same one: it deletes nothing that has no proven copy. Its raw
directories need a sound archive, its archives need the note that a checked copy
is at home. `recorder-pull.sh` writes that note, against a stand-in `ssh`.

Convention: full ``import x`` only. No ``from x import y``.
"""

import hashlib
import os
import pathlib
import shutil
import subprocess
import sys
import time

import pytest

HERE = pathlib.Path(__file__).resolve().parents[2] / "deploy" / "recorder"
LINUX = pytest.mark.skipif(
    sys.platform != "linux" or shutil.which("zstd") is None or shutil.which("flock") is None,
    reason="the host scripts are for Linux",
)


def run_name(hours_ago: float) -> str:
    return f"run-{int((time.time() - hours_ago * 3600) * 1e9)}"


class Host:
    """A recorder host's home, with a `df` that says what the test wants."""

    def __init__(self, tmp: pathlib.Path) -> None:
        self.mv = tmp / "mv"
        self.logs, self.arch = self.mv / "logs", self.mv / "archive"
        self.logs.mkdir(parents=True)
        self.bin = tmp / "bin"
        self.bin.mkdir()
        self.free(500)

    def tool(self, name: str, text: str) -> None:
        p = self.bin / name
        p.write_text("#!/bin/bash\n" + text)
        p.chmod(0o755)

    def free(self, gib: int) -> None:
        self.tool("df", f"echo h\necho '/dev/x 1000G 1G {gib}G 1% /'\n")

    def seed(self, hours_ago: float, body: bytes = b"PMLR" * 5000) -> str:
        n = run_name(hours_ago)
        (self.logs / n).mkdir()
        (self.logs / n / "hl-ticks.pmlr").write_bytes(body)
        (self.logs / n / ".meta").write_text("x")
        return n

    def daily(self) -> subprocess.CompletedProcess:
        env = dict(os.environ, PATH=f"{self.bin}:{os.environ['PATH']}", MULTIVENUE_DIR=str(self.mv))
        env.pop("MULTIVENUE_LOG_DIR", None)
        return subprocess.run(
            [HERE / "recorder-daily.sh"],
            env=env,
            check=False,
            capture_output=True,
            text=True,
            timeout=60,
        )

    def raw(self) -> set[str]:
        return {p.name for p in self.logs.glob("run-*")}

    def packed(self) -> set[str]:
        return {p.name.split(".")[0] for p in self.arch.glob("run-*.tar.zst")}

    def note(self, n: str) -> None:
        shutil.copy(self.arch / f"{n}.tar.zst.sha256", self.arch / f"{n}.tar.zst.pulled")


@LINUX
def test_packs_closed_runs_and_keeps_the_live_one(tmp_path: pathlib.Path) -> None:
    h = Host(tmp_path)
    old, young, live = h.seed(100), h.seed(20), h.seed(1)
    r = h.daily()
    assert r.returncode == 0, r.stdout + r.stderr
    assert h.packed() == {old, young}
    assert h.raw() == {young, live}, "only the packed run past RAW_HOURS goes"
    out = subprocess.run(
        ["tar", "--zstd", "-tf", h.arch / f"{old}.tar.zst"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    assert f"{old}/.meta" in out and f"{old}/hl-ticks.pmlr" in out
    before = {p: p.stat().st_mtime_ns for p in h.arch.iterdir() if p.name != ".lock"}
    assert h.daily().returncode == 0
    assert before == {p: p.stat().st_mtime_ns for p in h.arch.iterdir() if p.name != ".lock"}, (
        "a second pass repacks nothing"
    )


@LINUX
def test_a_damaged_archive_keeps_the_raw_run(tmp_path: pathlib.Path) -> None:
    h = Host(tmp_path)
    n = h.seed(50)
    h.seed(1)
    assert h.daily().returncode == 0
    a = h.arch / f"{n}.tar.zst"
    a.write_bytes(a.read_bytes()[:-1] + b"!")
    (h.mv / "keep.conf").write_text("RAW_HOURS=1\n")
    r = h.daily()
    assert r.returncode == 1 and "no sound archive" in r.stdout
    assert n in h.raw()


@LINUX
def test_a_pack_that_differs_is_not_named(tmp_path: pathlib.Path) -> None:
    h = Host(tmp_path)
    n = h.seed(100)
    h.seed(1)
    real = shutil.which("zstd")
    # The writer truncates: what is read back is not the directory.
    h.tool("zstd", f'if [ "$1" = -dcq ]; then exec {real} "$@"; fi\nhead -c 300 | {real} "$@"\n')
    r = h.daily()
    assert r.returncode == 1 and "does not match" in r.stdout
    assert h.packed() == set() and n in h.raw()


@LINUX
def test_archives_go_only_once_they_are_home(tmp_path: pathlib.Path) -> None:
    h = Host(tmp_path)
    a, b = h.seed(24 * 40), h.seed(24 * 39)
    h.seed(1)
    assert h.daily().returncode == 0
    assert h.packed() == {a, b}
    h.note(a)
    (h.arch / f"{b}.tar.zst.pulled").write_text(
        "0" * 64 + f"  {b}.tar.zst\n"
    )  # the note of another file
    assert h.daily().returncode == 0
    assert h.packed() == {b}


@LINUX
def test_a_full_disk_asks_for_the_operator_and_never_deletes_the_only_copy(
    tmp_path: pathlib.Path,
) -> None:
    h = Host(tmp_path)
    a, b = h.seed(30), h.seed(20)
    live = h.seed(1)
    assert h.daily().returncode == 0
    h.note(a)
    h.free(10)
    r = h.daily()
    assert r.returncode == 1 and "1 archive(s) not pulled home yet" in r.stdout
    assert h.raw() == {live}, "the raw runs have sound archives"
    assert h.packed() == {b}, "the one at home goes, the other stays"


class Home:
    """recorder-pull.sh against a directory that stands for the host."""

    def __init__(self, tmp: pathlib.Path) -> None:
        self.arch, self.to, self.bin = tmp / "archive", tmp / "home", tmp / "bin"
        self.arch.mkdir()
        self.bin.mkdir()
        self.said = tmp / "said"
        self.ssh('eval "${@: -1}"')
        self.tool("sudo", 'shift 3\nexec "$@"\n')
        self.tool("say", f'echo "$1" >> {self.said}\n')

    def tool(self, name: str, text: str) -> None:
        p = self.bin / name
        p.write_text("#!/bin/bash\n" + text)
        p.chmod(0o755)

    def ssh(self, body: str) -> None:
        self.tool("ssh", body + "\n")

    def put(self, n: int, body: bytes) -> str:
        name = f"run-{1790000000000000000 + n}.tar.zst"
        (self.arch / name).write_bytes(body)
        (self.arch / f"{name}.sha256").write_text(f"{hashlib.sha256(body).hexdigest()}  {name}\n")
        return name

    def pull(self) -> subprocess.CompletedProcess:
        env = dict(
            os.environ,
            PATH=f"{self.bin}:{os.environ['PATH']}",
            RECORDER_ARCHIVE=str(self.arch),
            MIN_FREE_GIB="0",
            NOTIFY=str(self.bin / "say"),
        )
        return subprocess.run(
            [HERE / "recorder-pull.sh", "box", self.to],
            env=env,
            check=False,
            capture_output=True,
            text=True,
            timeout=60,
        )


def test_pull_takes_checks_and_leaves_a_note(tmp_path: pathlib.Path) -> None:
    h = Home(tmp_path)
    a, b = h.put(1, b"one" * 9000), h.put(2, b"two" * 7000)
    r = h.pull()
    assert r.returncode == 0, r.stderr
    assert (h.to / a).read_bytes() == b"one" * 9000 and (h.to / b).read_bytes() == b"two" * 7000
    assert (h.arch / f"{a}.pulled").read_text() == (h.arch / f"{a}.sha256").read_text()
    assert "0 taken, 2 already here" in h.pull().stdout


def test_pull_goes_on_after_a_cut(tmp_path: pathlib.Path) -> None:
    h = Home(tmp_path)
    a = h.put(1, bytes(range(256)) * 100)
    h.ssh(
        'case "${@: -1}" in *tail*) eval "${@: -1}" | head -c 1000; exit 255;; '
        '*) eval "${@: -1}";; esac'
    )
    r = h.pull()
    assert r.returncode == 1 and "cut off at 1000 of 25600" in r.stderr
    assert "cut off" in h.said.read_text()
    assert not (h.arch / f"{a}.pulled").exists() and not (h.to / a).exists()
    h.ssh('eval "${@: -1}"')
    assert h.pull().returncode == 0
    assert (h.to / a).read_bytes() == bytes(range(256)) * 100


def test_pull_refuses_a_wrong_file_and_a_strange_name(tmp_path: pathlib.Path) -> None:
    h = Home(tmp_path)
    a = h.put(1, b"good" * 100)
    (h.arch / a).write_bytes(b"evil" * 100)
    r = h.pull()
    assert r.returncode == 1 and "does not match its checksum" in r.stderr
    assert not (h.arch / f"{a}.pulled").exists() and list(h.to.iterdir()) == []
    (h.arch / f"{a}.sha256").write_text("0" * 64 + "  ../../etc/passwd\n")
    r = h.pull()
    assert r.returncode == 1 and "no archive" in r.stderr
    h.ssh("exit 255")
    assert "does not answer" in h.pull().stderr


@LINUX
def test_host_setup_writes_once_and_refuses_a_key(tmp_path: pathlib.Path) -> None:
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.endswith(("_KEY", "_SECRET", "_SEED", "_PASSPHRASE"))
    }
    env["RECORDER_ROOT"] = str(tmp_path)

    def go(*a: str, **more: str) -> subprocess.CompletedProcess:
        return subprocess.run(
            [HERE / "host-setup.sh", *a],
            env=dict(env, **more),
            check=False,
            capture_output=True,
            text=True,
            timeout=60,
        )

    r = go(HYPERLIQUID_AGENT_KEY="x")
    assert r.returncode == 78 and list(tmp_path.iterdir()) == []
    r = go()
    assert r.returncode == 0, r.stderr
    mv = tmp_path / "home/mv/multivenue"
    assert {p.name for p in (tmp_path / "etc/systemd/system").iterdir()} == {
        p.name for p in (HERE / "systemd").iterdir()
    }
    assert os.readlink(tmp_path / "opt/multivenue/current") == str(HERE.parents[1])
    (mv / "universe.toml").write_text("mine")
    assert go().returncode == 0
    assert (mv / "universe.toml").read_text() == "mine"
    r = go("--start")
    assert r.returncode == 78 and "not started" in r.stderr, "no engine in this tree's place"
    assert go("--nonsense").returncode == 78

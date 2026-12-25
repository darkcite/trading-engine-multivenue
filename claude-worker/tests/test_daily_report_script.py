# SPDX-License-Identifier: Apache-2.0
# Copyright 2026 Anton (darkcite)
"""scripts/daily-report.py: every line from made-up files, and what a missing one does."""

import datetime
import http.server
import importlib.util
import json
import pathlib
import threading
import typing

import pytest

SCRIPT: pathlib.Path = pathlib.Path(__file__).resolve().parents[2] / "scripts" / "daily-report.py"
spec = importlib.util.spec_from_file_location("daily_report", SCRIPT)
assert spec is not None and spec.loader is not None
dr = importlib.util.module_from_spec(spec)
spec.loader.exec_module(dr)

DAY: datetime.date = datetime.date(2026, 12, 25)
NOON: int = (DAY - datetime.date(1970, 1, 1)).days * dr.DAY_NS + dr.DAY_NS // 2


def test_a_paper_pnl_line_counts_the_backtest_against_paper(tmp_path: pathlib.Path) -> None:
    body = {
        "day": "x",
        "source": "y",
        "since": {
            "since": "2026-11-12T08:54:15+00:00",
            "settled": 8,
            "won": 7,
            "fees_usd": 1.25,
            "net_usd": -49.5,
            "open_fills": 0,
            "by_day": {"2026-12-25": 3.5},
        },
    }
    (tmp_path / "pnl-2026-12-24.json").write_text("{}")
    (tmp_path / "pnl-2026-12-25.json").write_text(json.dumps(body))
    (tmp_path / "e.tsv").write_text(
        "%d\ta\n%d\tb\n%d\tc\nhead\n" % (NOON, NOON - 3 * dr.DAY_NS, NOON + dr.DAY_NS)
    )
    # Two partial fills in one market, one in the next.
    (tmp_path / "f.tsv").write_text(
        "r\t%d\nr\t%d\nr\t%d\n" % (NOON, NOON + 10**9, NOON + 900 * 10**9)
    )
    s = {
        "name": "B",
        "kind": "pnl",
        "reports": str(tmp_path),
        "entries": {"file": str(tmp_path / "e.tsv"), "ns_column": 0},
        "fills": {"file": str(tmp_path / "f.tsv"), "ns_column": 1, "bucket_s": 900},
    }
    assert dr.pnl_line(s, DAY) == [
        "B, paper: day +$3.50, since 12 Nov -$49.50 (7 of 8 won), costs $1.25, 0 open",
        "  markets entered: backtest 1, engine 2; in 30 days 2 and 2",
    ]


def test_an_account_line_has_profit_exposure_costs_and_the_gap(tmp_path: pathlib.Path) -> None:
    s = {"name": "T", "kind": "account", "dir": str(tmp_path), "model_bps": 10}
    assert dr.account_line(s, DAY) == ["T, paper: no trading day yet"]
    days = [
        {"day": "2026-12-25", "at_open": 10_000.0, "equity": 9_998.0, "gross": 0.3, "held": 20},
        {"day": "2026-12-26", "at_open": 10_098.0, "equity": 10_097.0, "gross": 0.31, "held": 21},
    ]
    fills = [
        {"usd": 100.0, "cost_bps": 6.0, "vs_open_bps": 8.0},
        {"usd": 300.0, "cost_bps": 10.0, "vs_open_bps": 4.0},
        {"gone": True},
    ]
    (tmp_path / "days.jsonl").write_text("".join(json.dumps(x) + "\n" for x in days))
    (tmp_path / "fills.jsonl").write_text("".join(json.dumps(x) + "\n" for x in fills))
    assert dr.account_line(s, DAY) == [
        "T, paper: $10,097.00, day +$100.00, since 25 Dec +0.97 %, exposure 31 % in 21 positions",
        "  costs 9.0 bps a dollar traded (2 trades); against the backtest's fills 5.0,"
        " where it allows 10",
    ]
    # A run half a day after the open says nothing about the fills.
    fills[1]["day"] = days[0]["day"]
    days[0]["late_s"] = 50_000
    (tmp_path / "days.jsonl").write_text("".join(json.dumps(x) + "\n" for x in days))
    (tmp_path / "fills.jsonl").write_text("".join(json.dumps(x) + "\n" for x in fills))
    assert dr.account_line(s, DAY)[1] == (
        "  costs 9.0 bps a dollar traded (2 trades); against the backtest's fills 8.0,"
        " where it allows 10; 1 late day not compared"
    )
    assert (
        dr.account_line(s, DAY + datetime.timedelta(days=1))[-1]
        == "  WARNING: last run was for 2026-12-26"
    )


def test_an_engine_line_with_the_trend_account_and_the_total_limit() -> None:
    state = {
        "now": {"uptime_s": 7_300},
        "boot": {"paper": 1, "halted": 0},
        "slots": [
            {"slot": 3, "name": "bin15", "enabled": 1, "orders_emitted": 4},
            {"slot": 10, "name": "trend", "enabled": 1, "orders_emitted": 5},
            {"slot": 1, "name": "vrp", "enabled": 0, "orders_emitted": 0},
        ],
        "trend": {
            "equity_1e6": 10_000_000_000,
            "gross_1e6": 3_000_000_000,
            "positions": 7,
            "funding_usd_1e6": -1_500_000,
            "fees_usd_1e6": 2_000_000,
            "stopped": 0,
        },
        "book": {
            "on": 1,
            "stopped": 1,
            "gross_1e6": 5_000_000,
            "max_gross_1e6": 9_000_000,
            "day_pnl_1e6": -4_000_000,
            "max_day_loss_1e6": 3_000_000,
        },
    }

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            self.send_response(200)
            self.end_headers()
            self.wfile.write(json.dumps(state).encode())

        def log_message(self, format: str, *args: typing.Any) -> None:
            pass

    server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        got = dr.engine_line(
            {"name": "E", "state": "http://127.0.0.1:%d/state" % server.server_port}, DAY
        )
    finally:
        server.shutdown()
        server.server_close()
    assert got == [
        "E: paper, up 2 h, running bin15 and trend, 9 orders since start",
        "  trend account $10,000.00, $3,000.00 in 7 positions, funding -$1.50, costs $2.00",
        "  all strategies: exposure $5.00 of $9.00 allowed, today -$4.00"
        " (stop at -$3.00). The loss stop holds",
    ]
    with pytest.raises(ValueError):
        dr.engine_line({"name": "E", "state": "http://example.com/state"}, DAY)


def test_one_broken_source_does_not_silence_the_others_and_a_day_is_sent_once(
    tmp_path: pathlib.Path,
) -> None:
    config = {
        "inbox": str(tmp_path / "in"),
        "keep": str(tmp_path / "keep"),
        "sources": [
            {"name": "Gone", "kind": "engine", "state": "http://127.0.0.1:1/state"},
            {"name": "Odd", "kind": "x"},
            {"name": "T", "kind": "account", "dir": str(tmp_path), "model_bps": 10},
        ],
    }
    path = tmp_path / "c.json"
    path.write_text(json.dumps(config))
    assert dr.main([str(path)]) == 0 and dr.main([str(path)]) == 0
    sent = list((tmp_path / "in").iterdir())
    assert len(sent) == 1 and sent[0].suffix == ".msg"
    text = sent[0].read_text()
    assert text.startswith("level=silent\nsource=report\n\nDaily report, ")
    assert (
        "Gone: could not be read" in text
        and "Odd: could not be read" in text
        and "T, paper: no trading day yet" in text
    )


def test_the_example_names_only_known_kinds() -> None:
    example = json.loads((SCRIPT.parents[1] / "daily-report.json.example").read_text())
    assert {s["kind"] for s in example["sources"]} == set(dr.KINDS)

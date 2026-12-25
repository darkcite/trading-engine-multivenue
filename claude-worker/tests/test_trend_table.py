# SPDX-License-Identifier: Apache-2.0
# Copyright 2026 Anton (darkcite)
"""trend_table: the month's coins, the closes, and what happens to a held coin."""

import datetime
import pathlib
import typing

import pytest

import claude_worker.trend_table as tt

TODAY: int = (datetime.date(2026, 12, 25) - datetime.date(1970, 1, 1)).days
FIRST: int = TODAY - 24


def info(names: list[str], **over: typing.Any) -> dict[str, typing.Any]:
    def one(n: str) -> dict[str, typing.Any]:
        return {
            "symbol": n,
            "contractType": "PERPETUAL",
            "underlyingType": "COIN",
            "quoteAsset": "USDT",
            "status": "TRADING",
            "filters": [
                {"filterType": "MARKET_LOT_SIZE", "stepSize": "0.001"},
                {"filterType": "MIN_NOTIONAL", "notional": "5"},
            ],
        } | over.get(n, {})

    return {"symbols": [one(n) for n in names]}


class Exchange:
    def __init__(self, names: list[str], **over: typing.Any) -> None:
        self.names, self.over, self.asked = names, over, []
        self.first_day: dict[str, int] = {}

    def __call__(self, path: str) -> typing.Any:
        if path == "exchangeInfo":
            return info(self.names, **self.over)
        name = path.split("symbol=", 1)[1].split("&", 1)[0]
        self.asked.append(name)
        n = self.names.index(name)
        start = self.first_day.get(name, 0)
        return [
            [k * tt.DAY_MS, "1", "1", "1", "%d.5" % (n + 1), "0", 0, str(1000.0 - n)]
            for k in range(TODAY - tt.KLINES, TODAY + 1)
            if k >= start
        ]


def names(n: int) -> list[str]:
    return ["C%02dUSDT" % i for i in range(n)]


def rows(text: str) -> dict[str, list[str]]:
    return {
        f[0]: f[1:] for f in (x.split("\t") for x in text.splitlines()) if not f[0].startswith("#")
    }


def test_thirty_by_volume_with_ninety_days_and_sixty_three_closes(tmp_path: pathlib.Path) -> None:
    x = Exchange(names(34))
    x.first_day["C03USDT"] = FIRST - 88  # 89 days on the 1st
    x.over = {"C05USDT": {"contractType": "TRADIFI_PERPETUAL"}, "C06USDT": {"status": "SETTLING"}}
    table, seed, word = tt.build(x, tmp_path, TODAY)
    got = rows(table)
    want = {tt.descriptor(n) for i, n in enumerate(names(34)) if i not in (3, 5, 6)}
    assert set(got) == set(sorted(want, key=lambda d: d)[:30])
    assert got["binance-usdm:c00usdt"] == ["1", "1000", "5000000"]
    closes = [f.split("\t") for f in seed.splitlines()[1:] if f.startswith("binance-usdm:c00usdt")]
    assert [int(f[1]) for f in closes] == list(range(TODAY - 63, TODAY)), (
        "today's open bar is not a close"
    )
    assert closes[0][2] == "1500000000"
    assert "30 coins" in word


def test_the_month_keeps_its_choice_and_asks_only_for_it(tmp_path: pathlib.Path) -> None:
    table, _, _ = tt.build(Exchange(names(40)), tmp_path, TODAY)
    (tmp_path / "trend-table.tsv").write_text(table)
    # C01 is delisted mid-month, C39 becomes the largest: neither changes the month.
    x = Exchange(names(40), C01USDT={"status": "SETTLING"})
    again, _, _ = tt.build(x, tmp_path, TODAY + 0)
    assert len(x.asked) == 29
    assert rows(again)["binance-usdm:c01usdt"] == ["-1", "1", "0"]
    assert again.splitlines()[1] == table.splitlines()[1]


def test_a_held_coin_stays_in_the_table_until_it_is_closed(tmp_path: pathlib.Path) -> None:
    (tmp_path / "trend-state.tsv").write_text(
        "# x\nV\t1\nA\t1\t1\t1\t0\nP\tbinance-usdm:c33usdt\t5\t1\t0\t0\n"
        "P\tbinance-usdm:c99usdt\t5\t1\t0\t0\n"
    )
    table, seed, _ = tt.build(Exchange(names(34)), tmp_path, TODAY)
    got = rows(table)
    assert got["binance-usdm:c33usdt"][0] == "0" and got["binance-usdm:c99usdt"][0] == "-1"
    assert "binance-usdm:c33usdt\t" in seed
    assert sum(r[0] == "1" for r in got.values()) == 30


def test_the_first_of_the_month_counts_from_its_own_close() -> None:
    def d(*a: int) -> int:
        return (datetime.date(*a) - datetime.date(1970, 1, 1)).days

    assert tt.first_of_month(d(2026, 12, 25)) == d(2026, 12, 1)
    assert tt.first_of_month(d(2026, 12, 2)) == d(2026, 12, 1)
    assert tt.first_of_month(d(2026, 12, 1)) == d(2026, 11, 1), "the 1st itself is not closed yet"


def test_decimals_are_exact() -> None:
    assert tt.to_int("0.00012345", 1_000_000_000) == 123_450
    assert tt.to_int("97234.10", 1_000_000_000) == 97_234_100_000_000
    assert tt.to_int("5", 1_000_000) == 5_000_000
    assert tt.to_int("0.0000001", 1_000_000) == 0


def test_a_failure_leaves_the_files_alone(
    tmp_path: pathlib.Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    (tmp_path / "trend-table.tsv").write_text("old")

    def down(path: str) -> typing.Any:
        raise OSError("down")

    monkeypatch.setattr(tt, "get", down)
    assert tt.main(["--dir", str(tmp_path)]) == 1
    assert (tmp_path / "trend-table.tsv").read_text() == "old" and not (
        tmp_path / "trend-seed.tsv"
    ).exists()
    with pytest.raises(ValueError):
        tt.build(Exchange(names(12)), tmp_path, TODAY)

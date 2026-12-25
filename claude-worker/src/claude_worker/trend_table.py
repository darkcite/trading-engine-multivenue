# SPDX-License-Identifier: Apache-2.0
# Copyright 2026 Anton (darkcite)
"""trend_table -- the slot-10 member's coins and closes, once a day.

``python -m claude_worker.trend_table [--dir ~/multivenue]`` writes, from
Binance's public futures API and nothing else (no key, no engine, no
database), the two files ``strategy-trend`` reads at boot:

* ``trend-table.tsv`` -- ``descriptor, status, lot_1e6, min_usd_1e6``. Status
  1: one of the 30 coins with the highest median daily dollar volume over the
  last 30 days, among coins with 90 days of history, chosen at the close of the
  1st of the month and kept until the next 1st. Status 0: held by the account
  (``trend-state.tsv``) and no longer chosen, so the member closes it. Status
  -1: held or chosen, and the exchange no longer trades it, so the member books
  it out. The month's choice is kept in the file's ``# chosen`` line: a coin
  that is delisted mid-month is not replaced, the rule the member was tested with.
* ``trend-seed.tsv`` -- ``descriptor, day, close_1e9``: the official daily closes
  of the last 63 finished UTC days of every coin in the table.

``scripts/daily-restart.sh`` runs it right before the 00:10 UTC restart. A
failure leaves yesterday's files: the member then holds every coin whose close
is missing, and trades nothing on half a picture. Both files are written only
after the last answer is in, each through a temporary file.
"""

import argparse
import concurrent.futures
import datetime
import json
import os
import pathlib
import statistics
import sys
import time
import typing
import urllib.request

API: str = "https://fapi.binance.com/fapi/v1/"
DAY_MS: int = 86_400_000
#: The rule: coins held, days of volume, days of history (strategy-trend COINS).
COINS: int = 30
VOLUME_DAYS: int = 30
HISTORY_DAYS: int = 90
#: Closes handed over: strategy-trend's ring, less the day that is open.
SEED_DAYS: int = 63
#: One request per coin reaches back over the 1st of the month and 90 days.
KLINES: int = 135
#: Perps on something that is not a floating coin.
NOT_A_COIN: frozenset[str] = frozenset({"PAXGUSDT", "XAUTUSDT", "USDCUSDT", "USTCUSDT"})
PREFIX: str = "binance-usdm:"

Getter = typing.Callable[[str], typing.Any]
#: day -> (close as printed, dollar volume)
Bars = dict[int, tuple[str, float]]


def get(path: str) -> typing.Any:
    """One public GET, tried three times."""
    for left in (2, 1, 0):
        try:
            with urllib.request.urlopen(API + path, timeout=20) as answer:
                return json.loads(answer.read())
        except OSError:
            if not left:
                raise
            time.sleep(3)
    raise AssertionError("unreachable")


def to_int(text: str, scale: int) -> int:
    """A decimal string in units of 1 / ``scale`` (a power of ten), cut, exact."""
    whole, _, part = text.partition(".")
    digits = len(str(scale)) - 1
    return int(whole) * scale + int((part + "0" * digits)[:digits] or "0")


def first_of_month(today: int) -> int:
    """The newest 1st of a month whose close is known on UTC day ``today``."""
    day = datetime.date(1970, 1, 1) + datetime.timedelta(days=today - 1)
    return today - 1 - (day.day - 1)


def choose(bars: dict[str, Bars], day: int) -> list[str]:
    """The rule's coins at the close of ``day``: volume first, then name."""
    volume: dict[str, float] = {}
    for coin, b in bars.items():
        if all(k in b for k in range(day - HISTORY_DAYS + 1, day + 1)):
            volume[coin] = statistics.median(b[k][1] for k in range(day - VOLUME_DAYS + 1, day + 1))
    ranked = sorted((c for c, v in volume.items() if v > 0), key=lambda c: (-volume[c], c))
    return ranked[:COINS]


def held(directory: pathlib.Path) -> list[str]:
    """Descriptors the account holds, from the engine's state file."""
    try:
        text = (directory / "trend-state.tsv").read_text(encoding="utf-8")
    except FileNotFoundError:
        return []
    return [f[1] for f in (line.split("\t") for line in text.splitlines()) if f[0] == "P"]


def chosen_before(directory: pathlib.Path, day: int) -> list[str] | None:
    """The coins already chosen at the close of ``day``, or None."""
    try:
        text = (directory / "trend-table.tsv").read_text(encoding="utf-8")
    except FileNotFoundError:
        return None
    for line in text.splitlines():
        f = line.split("\t")
        if f[0] == "# chosen" and len(f) == 3 and f[1] == str(day):
            return f[2].split(",")
    return None


def descriptor(symbol: str) -> str:
    return PREFIX + symbol.lower()


def build(ask: Getter, directory: pathlib.Path, today: int) -> tuple[str, str, str]:
    """(table, seed, one line about them)."""
    rules: dict[str, tuple[int, int]] = {}
    for s in ask("exchangeInfo")["symbols"]:
        if (
            s["contractType"] == "PERPETUAL"
            and s["underlyingType"] == "COIN"
            and s["quoteAsset"] == "USDT"
            and s["status"] == "TRADING"
            and s["symbol"] not in NOT_A_COIN
        ):
            f = {x["filterType"]: x for x in s["filters"]}
            # A step finer than a millionth of a coin is a millionth here.
            lot = max(1, to_int(f["MARKET_LOT_SIZE"]["stepSize"], 1_000_000))
            rules[s["symbol"]] = (lot, to_int(f["MIN_NOTIONAL"]["notional"], 1_000_000))
    since = (today - KLINES) * DAY_MS

    def bars_of(symbol: str) -> Bars:
        rows = ask(
            "klines?symbol=%s&interval=1d&startTime=%d&limit=%d"
            % (urllib.request.quote(symbol), since, KLINES + 1)
        )
        return {
            int(r[0]) // DAY_MS: (r[4], float(r[7]))
            for r in rows
            if int(r[0]) // DAY_MS < today and float(r[7]) > 0
        }

    day = first_of_month(today)
    old = [c for c in held(directory)]
    members = chosen_before(directory, day)
    symbols = (
        sorted(rules)
        if members is None
        else sorted(s for s in rules if s in members or descriptor(s) in old)
    )
    with concurrent.futures.ThreadPoolExecutor(6) as pool:
        bars = dict(zip(symbols, pool.map(bars_of, symbols)))
    if members is None:
        members = choose(bars, day)
    if len(members) < COINS:
        raise ValueError("only %d coins qualify on day %d" % (len(members), day))
    names = {descriptor(s): s for s in rules}
    table = [
        "# Written by claude_worker.trend_table; one choice a month."
        " descriptor, status, lot_1e6, min_usd_1e6",
        "# chosen\t%d\t%s" % (day, ",".join(members)),
    ]
    seed = ["# descriptor, day, close_1e9"]
    gone = 0
    for d in sorted({descriptor(s) for s in members} | set(old)):
        symbol = names.get(d)
        if symbol is None:
            table.append("%s\t-1\t1\t0" % d)
            gone += 1
            continue
        table.append("%s\t%d\t%d\t%d" % ((d, int(symbol in members)) + rules[symbol]))
        for k in range(today - SEED_DAYS, today):
            if k in bars[symbol]:
                seed.append("%s\t%d\t%d" % (d, k, to_int(bars[symbol][k][0], 1_000_000_000)))
    if len(seed) == 1 or not any(line.split("\t")[1] == str(today - 1) for line in seed[1:]):
        raise ValueError("no close of day %d yet" % (today - 1))
    word = "trend_table: %d coins chosen on day %d, %d held, %d gone, %d closes" % (
        len(members),
        day,
        len(old),
        gone,
        len(seed) - 1,
    )
    return "\n".join(table) + "\n", "\n".join(seed) + "\n", word


def write(path: pathlib.Path, text: str) -> None:
    temporary = path.with_name(path.name + ".tmp")
    with open(temporary, "w", encoding="utf-8") as f:
        f.write(text)
        f.flush()
        os.fsync(f.fileno())
    os.replace(temporary, path)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="python -m claude_worker.trend_table",
        description="Write trend-table.tsv and trend-seed.tsv.",
    )
    parser.add_argument("--dir", default="~/multivenue", help="where trend.toml lives")
    directory = pathlib.Path(parser.parse_args(argv).dir).expanduser()
    try:
        table, seed, word = build(get, directory, int(time.time()) // 86_400)
    except (OSError, ValueError, KeyError) as e:
        print("trend_table: failed, yesterday's files stay: %r" % e, file=sys.stderr)
        return 1
    write(directory / "trend-seed.tsv", seed)
    write(directory / "trend-table.tsv", table)
    print(word)
    return 0


if __name__ == "__main__":
    sys.exit(main())

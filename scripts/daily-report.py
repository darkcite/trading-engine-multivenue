#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# Copyright 2026 Anton (darkcite)
"""One message a day about every strategy: profit, costs, exposure, and how far
paper is from the backtest.

    daily-report.py CONFIG            queue it for the notifier (once per UTC day)
    daily-report.py CONFIG --print    show it, send nothing, remember nothing

It only reads: /state on loopback, and the report files the paper lanes already
write. It never talks to an engine, an exchange or Telegram: the message goes
into the notifier's inbox (docs/risk-policy.md, NOTIFY). The report covers the
UTC day that has just ended. A source that cannot be read gets a line saying so;
the others are still reported. Standard library only.

CONFIG is JSON (daily-report.json.example). Every source has a `name` and a
`kind`:

  engine   `state`: a loopback /state address
  pnl      `reports`: directory of pnl-YYYY-MM-DD.json files; optional `entries`
           (the backtest's entries) and `fills` (paper's), tab separated, with the
           column that holds the time in ns; with `bucket_s`, rows of one such
           stretch of time count once (one market, many partial fills)
  account  `dir`: days.jsonl, fills.jsonl and state.json of a paper account;
           `model_bps`: what the backtest charges per dollar traded
"""

import argparse
import datetime
import json
import os
import pathlib
import sys
import time
import typing
import urllib.request

Row = dict[str, typing.Any]
DAY_NS: int = 86_400_000_000_000
LATE_S: int = 3_600
LOOPBACK: tuple[str, ...] = ("http://127.0.0.1:", "http://localhost:")


def money(x: float, sign: bool = False) -> str:
    body = "$%s" % format(abs(x), ",.2f")
    return ("-" if x < 0 else "+" if sign else "") + body


def short(day: datetime.date) -> str:
    return "%d %s" % (day.day, day.strftime("%b"))


def path_of(x: str) -> pathlib.Path:
    return pathlib.Path(x).expanduser()


def engine_line(s: Row, day: datetime.date) -> list[str]:
    if not s["state"].startswith(LOOPBACK):
        raise ValueError("only a loopback address is read")
    with urllib.request.urlopen(s["state"], timeout=5) as answer:
        d = json.loads(answer.read())
    on = [x["name"] for x in d["slots"] if x["enabled"]]
    orders = sum(x["orders_emitted"] for x in d["slots"])
    hours = d["now"]["uptime_s"] / 3600
    out = [
        "%s: %s, up %.0f h, running %s, %d orders since start"
        % (
            s["name"],
            "HALTED" if d["boot"].get("halted") else "paper" if d["boot"]["paper"] else "LIVE",
            hours,
            " and ".join(on) or "nothing",
            orders,
        )
    ]
    t = d.get("trend", {})
    if t.get("equity_1e6"):
        out.append(
            "  trend account %s, %s in %d positions, funding %s, costs %s%s"
            % (
                money(t["equity_1e6"] / 1e6),
                money(t["gross_1e6"] / 1e6),
                t["positions"],
                money(t["funding_usd_1e6"] / 1e6, True),
                money(t["fees_usd_1e6"] / 1e6),
                ". STOPPED: it fell 25 % from its peak" if t["stopped"] else "",
            )
        )
    b = d.get("book", {})
    if b.get("on"):
        out.append(
            "  all strategies: exposure %s of %s allowed, today %s (stop at -%s)%s"
            % (
                money(b["gross_1e6"] / 1e6),
                money(b["max_gross_1e6"] / 1e6),
                money(b["day_pnl_1e6"] / 1e6, True),
                money(b["max_day_loss_1e6"] / 1e6),
                ". The loss stop holds" if b["stopped"] else "",
            )
        )
    return out


def count(spec: Row, first: datetime.date, last: datetime.date) -> int:
    """Rows of a tab-separated file whose time falls on the days first..last, those of
    one `bucket_s` counted once."""
    epoch = datetime.date(1970, 1, 1)
    lo, hi = (first - epoch).days * DAY_NS, ((last - epoch).days + 1) * DAY_NS
    n, seen = 0, set()
    with open(path_of(spec["file"]), encoding="utf-8") as f:
        for line in f:
            x = line.rstrip("\n").split("\t")
            if (
                len(x) > spec["ns_column"]
                and x[spec["ns_column"]].isdigit()
                and lo <= int(x[spec["ns_column"]]) < hi
            ):
                n += 1
                seen.add(int(x[spec["ns_column"]]) // (spec.get("bucket_s", 1) * 1_000_000_000))
    return len(seen) if "bucket_s" in spec else n


def pnl_line(s: Row, day: datetime.date) -> list[str]:
    names = sorted(p.name for p in path_of(s["reports"]).glob("pnl-*.json"))
    if not names:
        raise ValueError("no report yet")
    with open(path_of(s["reports"]) / names[-1], encoding="utf-8") as f:
        r = next(v for v in json.load(f).values() if isinstance(v, dict) and "net_usd" in v)
    since = datetime.date.fromisoformat(r["since"][:10])
    out = [
        "%s, paper: day %s, since %s %s (%d of %d won), costs %s, %d open"
        % (
            s["name"],
            money(r["by_day"].get(str(day), 0.0), True),
            short(since),
            money(r["net_usd"], True),
            r["won"],
            r["settled"],
            money(r["fees_usd"]),
            r["open_fills"],
        )
    ]
    if "entries" in s and "fills" in s:
        month = day - datetime.timedelta(days=29)
        a, b = (count(s[k], day, day) for k in ("entries", "fills"))
        c, d = (count(s[k], month, day) for k in ("entries", "fills"))
        out.append("  markets entered: backtest %d, engine %d; in 30 days %d and %d" % (a, b, c, d))
    return out


def account_line(s: Row, day: datetime.date) -> list[str]:
    rows: dict[str, list[Row]] = {}
    for name in ("days", "fills"):
        p = path_of(s["dir"]) / (name + ".jsonl")
        rows[name] = (
            [json.loads(x) for x in p.read_text(encoding="utf-8").splitlines()]
            if p.exists()
            else []
        )
    if not rows["days"]:
        return ["%s, paper: no trading day yet" % s["name"]]
    # A row is written just after the day's open: its `at_open` closes the day before.
    now, before = rows["days"][-1], rows["days"][-2] if len(rows["days"]) > 1 else None
    start = rows["days"][0]["at_open"]
    change = now["at_open"] - before["equity"] if before else 0.0
    out = [
        "%s, paper: %s, day %s, since %s %+.2f %%, exposure %.0f %% in %d positions"
        % (
            s["name"],
            money(now["equity"]),
            money(change, True),
            short(datetime.date.fromisoformat(rows["days"][0]["day"])),
            100 * (now["equity"] / start - 1),
            100 * now["gross"],
            now["held"],
        )
    ]
    fills = [x for x in rows["fills"] if not x.get("gone")]
    usd = sum(x["usd"] for x in fills)
    if usd:
        cost = sum(x["usd"] * x["cost_bps"] for x in fills) / usd
        out.append("  costs %.1f bps a dollar traded (%d trades)" % (cost, len(fills)))
        # A run long after the open measures the market's move, not the fill.
        late = {x["day"] for x in rows["days"] if x.get("late_s", 0) > LATE_S}
        timely = [x for x in fills if x.get("day") not in late]
        usd = sum(x["usd"] for x in timely)
        if usd:
            gap = sum(x["usd"] * x["vs_open_bps"] for x in timely) / usd
            out[-1] += "; against the backtest's fills %.1f, where it allows %.0f" % (
                gap,
                s["model_bps"],
            )
        if late:
            out[-1] += "; %d late day%s not compared" % (len(late), "s" if len(late) > 1 else "")
    if now["day"] != str(day + datetime.timedelta(days=1)):
        out.append("  WARNING: last run was for %s" % now["day"])
    return out


KINDS: dict[str, typing.Callable[[Row, datetime.date], list[str]]] = {
    "engine": engine_line,
    "pnl": pnl_line,
    "account": account_line,
}


def report(config: Row, day: datetime.date) -> str:
    out = ["Daily report, %s %s (UTC)" % (day.strftime("%a"), short(day))]
    for s in config["sources"]:
        try:
            out += KINDS[s["kind"]](s, day)
        except (OSError, ValueError, KeyError, StopIteration, TypeError) as e:
            out.append(
                "%s: could not be read (%s)"
                % (
                    s["name"],
                    type(e).__name__ if isinstance(e, (KeyError, StopIteration, TypeError)) else e,
                )
            )
    return "\n".join(out)


def queue(inbox: pathlib.Path, text: str) -> None:
    """The format of scripts/notify-send.sh, silent."""
    inbox.mkdir(parents=True, exist_ok=True)
    name = "%s-%d" % (time.strftime("%Y%m%dT%H%M%S", time.gmtime()), os.getpid())
    temporary = inbox / (".%s.msg.tmp" % name)
    temporary.write_text("level=silent\nsource=report\n\n%s\n" % text, encoding="utf-8")
    os.replace(temporary, inbox / (name + ".msg"))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="One message a day about every strategy.")
    parser.add_argument("config")
    parser.add_argument("--print", action="store_true", dest="show")
    args = parser.parse_args(argv)
    config = json.loads(pathlib.Path(args.config).expanduser().read_text(encoding="utf-8"))
    day = datetime.datetime.now(datetime.timezone.utc).date() - datetime.timedelta(days=1)
    if args.show:
        print(report(config, day))
        return 0
    keep = path_of(config["keep"])
    keep.mkdir(parents=True, exist_ok=True)
    done = keep / ("%s.txt" % day)
    if done.exists():
        return 0
    text = report(config, day)
    queue(path_of(config["inbox"]), text)
    done.write_text(text + "\n", encoding="utf-8")
    print(text)
    return 0


if __name__ == "__main__":
    sys.exit(main())

// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Anton (darkcite)

//! TREND parity: the slot-10 member, its boot code and its state file, driven
//! day by day by `trend_replay`, against the rule written a second time here in
//! floating point as a plain account of cash and coins. Same coins on the same
//! days, sizes and equity equal to the member's rounding.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;

const D0: i64 = 19_000;
const DAYS: i64 = 420;
const COINS: usize = 40;

/// A repeatable stream of numbers in `0..1`.
struct Rnd(u64);
impl Rnd {
    fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as f64 / (1u64 << 31) as f64
    }
    fn normal(&mut self) -> f64 {
        (0..12).map(|_| self.next()).sum::<f64>() - 6.0
    }
}

type Bars = Vec<BTreeMap<i64, (i64, i64, i64)>>;

fn market() -> (Bars, BTreeMap<i64, Vec<usize>>) {
    let mut r = Rnd(7);
    let mut bars: Bars = vec![BTreeMap::new(); COINS];
    for (j, b) in bars.iter_mut().enumerate() {
        let (mut p, mut drift) = (3f64.powi((j % 9) as i32) * 0.5, 0.0);
        for d in D0..D0 + DAYS {
            drift = 0.97 * drift + 0.004 * r.normal();
            let open = p * (1.0 + 0.002 * r.normal());
            p *= (drift + 0.035 * r.normal()).exp();
            let f = 0.0004 * r.normal();
            b.insert(d, ((open * 1e6).round() as i64 * 1_000, (p * 1e6).round() as i64 * 1_000, (f * 1e9) as i64));
        }
    }
    // One perp is delisted while the rule may hold it.
    for d in D0 + 260..D0 + DAYS {
        bars[4].remove(&d);
    }
    let mut members = BTreeMap::new();
    for d in (D0 + 60..D0 + DAYS).step_by(30) {
        let mut left: Vec<usize> = (0..COINS).filter(|j| bars[*j].contains_key(&d)).collect();
        while left.len() > 30 {
            let k = (r.next() * left.len() as f64) as usize;
            // The delisted coin stays a member until its last month.
            if left[k] != 4 {
                left.remove(k);
            }
        }
        members.insert(d, left);
    }
    (bars, members)
}

/// `(fills by (day, coin), equity at each day's open before trading)`.
fn reference(bars: &Bars, members: &BTreeMap<i64, Vec<usize>>, from: i64, capital: f64, fee: f64) -> (HashMap<(i64, usize), f64>, HashMap<i64, f64>) {
    let x = |j: usize, d: i64| bars[j].get(&d).map(|b| (b.0 as f64 / 1e9, b.1 as f64 / 1e9, b.2 as f64 / 1e9));
    let (mut cash, mut held): (f64, BTreeMap<usize, f64>) = (capital, BTreeMap::new());
    let (mut fills, mut equity) = (HashMap::new(), HashMap::new());
    for d in from..D0 + DAYS {
        for (j, q) in held.clone() {
            if x(j, d).is_none() {
                let v = q * x(j, d - 1).unwrap().1;
                cash += v - 0.10 * v.abs();
                held.remove(&j);
            }
        }
        let eq = cash + held.iter().map(|(j, q)| q * x(*j, d).unwrap().0).sum::<f64>();
        equity.insert(d, eq);
        let list = members.range(..d).next_back().unwrap().1;
        for j in list.iter().copied().chain(held.keys().copied()).collect::<BTreeSet<_>>() {
            let Some((open, _, _)) = x(j, d) else { continue };
            let c = |k: i64| x(j, d - 1 - k).unwrap().1;
            let (target, full) = if list.contains(&j) {
                let s: f64 = [7, 14, 28, 56].iter().map(|n| (c(0) - c(*n)).signum()).sum::<f64>() / 4.0;
                let r: Vec<f64> = (0..28).map(|k| c(k) / c(k + 1) - 1.0).collect();
                let m = r.iter().sum::<f64>() / 28.0;
                let vol = (r.iter().map(|y| (y - m).powi(2)).sum::<f64>() / 27.0 * 365.0).sqrt();
                let full = (0.4 / vol.max(0.2) / 30.0).min(0.10);
                (s * full, full)
            } else {
                (0.0, 0.0)
            };
            let q = held.get(&j).copied().unwrap_or(0.0);
            let w = q * open / eq;
            if (target - w).abs() > 0.25 * full || (target == 0.0 && q != 0.0) {
                let goal = target * eq / open;
                cash -= (goal - q) * open + fee * ((goal - q) * open).abs();
                fills.insert((d, j), goal - q);
                if goal == 0.0 {
                    held.remove(&j);
                } else {
                    held.insert(j, goal);
                }
            }
        }
        for (j, q) in &held {
            let (o, _, f) = x(*j, d).unwrap();
            cash -= q * o * f;
        }
    }
    (fills, equity)
}

#[test]
fn the_member_trades_what_the_rule_says_day_by_day() {
    let (bars, members) = market();
    let mut text = String::new();
    for (j, b) in bars.iter().enumerate() {
        for (d, (o, c, f)) in b {
            writeln!(text, "B\tC{j}\t{d}\t{o}\t{c}\t{f}").unwrap();
        }
    }
    for (d, l) in &members {
        let names: Vec<String> = l.iter().map(|j| format!("C{j}")).collect();
        writeln!(text, "U\t{d}\t{}", names.join("\t")).unwrap();
    }
    let file = core_config::trend::TrendFile {
        capital_usd: 20_000,
        max_gross_usd: 100_000,
        ttl_s: 5,
        slip_bps: 20,
        fee_tenth_bps: 100,
        decide_after_s: 900,
    };
    let from = D0 + 61;
    let out = cli::trend_replay::run(&cli::trend_replay::parse(&text).unwrap(), &file, from, D0 + DAYS - 1).unwrap();
    let (fills, equity) = reference(&bars, &members, from, 20_000.0, 0.0010);
    let (mut got, mut days) = (HashMap::new(), 0);
    for line in out.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        match f[0] {
            "D" => {
                let (d, e) = (f[1].parse::<i64>().unwrap(), f[2].parse::<f64>().unwrap() / 1e6);
                assert!((e / equity[&d] - 1.0).abs() < 1e-5, "day {d}: {e} against {}", equity[&d]);
                days += 1;
            }
            "F" => {
                *got.entry((f[1].parse::<i64>().unwrap(), f[2][1..].parse::<usize>().unwrap())).or_insert(0.0) += f[3].parse::<f64>().unwrap() / 1e6;
            }
            "H" => panic!("no close is missing here: {line}"),
            _ => {}
        }
    }
    assert_eq!(days, DAYS - 61);
    assert!(fills.len() > 1_000, "{} fills: the test must trade", fills.len());
    assert!(fills.values().any(|q| *q < 0.0) && bars[4].len() == 260);
    let (a, b): (BTreeSet<_>, BTreeSet<_>) = (fills.keys().collect(), got.keys().collect());
    assert_eq!(a.symmetric_difference(&b).collect::<Vec<_>>(), Vec::<&&(i64, usize)>::new(), "the same coins on the same days");
    for (k, q) in &fills {
        assert!((got[k] - q).abs() <= 1e-4 * q.abs() + 2e-6, "{k:?}: {} against {q}", got[k]);
    }
}

#[test]
fn malformed_bars_are_refused() {
    use cli::trend_replay::parse;
    assert!(parse("B\tX\t1\t2\t3\n").is_err());
    assert!(parse("B\tX\t1\t2\t3\tx\n").is_err());
    assert!(parse("U\t1\tY\n").is_err());
    assert!(parse("Z\n").is_err());
}

#!/usr/bin/env python3
"""Summarize CooperBench agent runs (results.jsonl files from run_coop.py).

Prints, per mode and per repository:
  - pair success with 95% Wilson CI and feature-pool clustered bootstrap 95% CI;
  - features passing;
  - merge conflicts with 95% Wilson CI;
  - cost;
  - paired exact McNemar test with Holm-Bonferroni correction across all mode pairs.

Usage:
    python3 eval/coop/summarize.py results1.jsonl [results2.jsonl ...]
"""

from __future__ import annotations

import argparse
import json
import math
import random
from collections import defaultdict
from itertools import combinations
from math import comb
from pathlib import Path

MODES = [
    "off",
    "fileleases",
    "overlaps",
    "enforce",
    "regions",
    "allcontracts",
    "nonotices",
    "nogate",
    "peeronly",
    "peer",
    "team",
]


def mcnemar_exact(b: int, c: int) -> float:
    """Two-sided exact McNemar p-value for b vs. c discordant pairs."""
    n = b + c
    if n == 0:
        return 1.0
    k = min(b, c)
    p = 2 * sum(comb(n, i) for i in range(k + 1)) / 2**n
    return min(1.0, p)


def wilson_ci(k: int, n: int, z: float = 1.959963984540054) -> tuple[float, float]:
    """95% Wilson score interval for proportion k/n."""
    if n <= 0:
        return (0.0, 0.0)
    p = k / n
    z2 = z * z
    denom = 1.0 + z2 / n
    center = (p + z2 / (2.0 * n)) / denom
    margin = (z * math.sqrt((p * (1.0 - p) + z2 / (4.0 * n)) / n)) / denom
    return (max(0.0, center - margin), min(1.0, center + margin))


def clustered_bootstrap_ci(
    rows: list[dict],
    key: str = "success",
    n_boot: int = 5_000,
    seed: int = 20261205,
) -> tuple[float, float]:
    """Clustered bootstrap 95% CI resampling `(repo, task_id)` feature pools with replacement."""
    clusters: dict[str, list[float]] = defaultdict(list)
    for r in rows:
        parts = r["pair"].split(":")
        pool = ":".join(parts[:2]) if len(parts) >= 2 else r["pair"]
        clusters[pool].append(1.0 if r.get(key) else 0.0)
    pools = list(clusters.values())
    if len(pools) < 2:
        k = sum(1 for r in rows if r.get(key))
        return wilson_ci(k, len(rows))
    rng = random.Random(seed)
    m = len(pools)
    ests = []
    for _ in range(n_boot):
        total = 0.0
        count = 0
        for _ in range(m):
            grp = pools[rng.randrange(m)]
            total += sum(grp)
            count += len(grp)
        ests.append(total / count if count else 0.0)
    ests.sort()
    return (ests[int(0.025 * n_boot)], ests[int(0.975 * n_boot)])


def holm_bonferroni(pvals: list[float]) -> list[float]:
    order = sorted(range(len(pvals)), key=lambda i: pvals[i])
    adj = [0.0] * len(pvals)
    running = 0.0
    m = len(pvals)
    for rank, i in enumerate(order):
        running = max(running, min(1.0, (m - rank) * pvals[i]))
        adj[i] = running
    return adj


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("jsonl", nargs="+", type=Path)
    args = ap.parse_args()
    rows = [json.loads(line) for p in args.jsonl for line in p.read_text().splitlines() if line.strip()]
    seen_modes = {r["mode"] for r in rows}
    modes = [m for m in MODES if m in seen_modes] + sorted(seen_modes - set(MODES))

    by_repo: dict[str, list[dict]] = defaultdict(list)
    for r in rows:
        by_repo[r["pair"].split(":")[0].removesuffix("_task")].append(r)
    by_repo["**all**"] = rows

    print(
        "| repo | mode | pairs | pair success (Wilson 95% CI) | clustered boot 95% CI | "
        "features passing | merge conflicts (Wilson 95% CI) | cost (USD) |"
    )
    print("|---|---|---|---|---|---|---|---|")
    for repo, rs in by_repo.items():
        for m in modes:
            x = [r for r in rs if r["mode"] == m]
            if not x:
                continue
            n = len(x)
            ok = sum(1 for r in x if r["success"])
            w_lo, w_hi = wilson_ci(ok, n)
            cb_lo, cb_hi = clustered_bootstrap_ci(x, "success")
            feats = sum(int(bool(r.get("f1_pass", False))) + int(bool(r.get("f2_pass", False))) for r in x)
            conf = sum(1 for r in x if r["merge_conflict"])
            cw_lo, cw_hi = wilson_ci(conf, n)
            cost = sum(r["cost_usd"] for r in x)
            print(
                f"| {repo} | {m} | {n} | {ok} ({100 * ok / n:.1f}%, [{100 * w_lo:.1f}–{100 * w_hi:.1f}%]) | "
                f"[{100 * cb_lo:.1f}–{100 * cb_hi:.1f}%] | {feats}/{2 * n} | "
                f"{conf} ({100 * conf / n:.1f}%, [{100 * cw_lo:.1f}–{100 * cw_hi:.1f}%]) | {cost:.2f} |"
            )

    # Paired comparison on pairs run under both modes, with Holm-Bonferroni correction.
    success = {(r["pair"], r["mode"]): r["success"] for r in rows}
    pairs = sorted({r["pair"] for r in rows})
    comps = []
    for a, b in combinations(modes, 2):
        both = [p for p in pairs if (p, a) in success and (p, b) in success]
        if not both:
            continue
        only_a = sum(success[(p, a)] and not success[(p, b)] for p in both)
        only_b = sum(success[(p, b)] and not success[(p, a)] for p in both)
        p = mcnemar_exact(only_a, only_b)
        comps.append((a, b, len(both), only_a, only_b, p))
    if comps:
        adj = holm_bonferroni([c[-1] for c in comps])
        print("\n| comparison | pairs | only A succeeds | only B succeeds | exact McNemar p | Holm-adjusted p |")
        print("|---|---|---|---|---|---|")
        for (a, b, n_both, only_a, only_b, p), pa in zip(comps, adj):
            print(f"| {a} vs {b} | {n_both} | {only_a} | {only_b} | {p:.4f} | {pa:.4f} |")


if __name__ == "__main__":
    main()

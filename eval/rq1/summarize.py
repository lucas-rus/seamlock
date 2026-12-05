#!/usr/bin/env python3
"""Turn rq1.jsonl (from run_rq1.py) into Markdown results tables per repo and per language,
including exact 95% Wilson score confidence intervals for proportions.
"""

from __future__ import annotations

import argparse
import json
import math
from collections import defaultdict
from pathlib import Path

REPO_LANG = {
    "dottxt_ai_outlines": "python",
    "dspy": "python",
    "huggingface_datasets": "python",
    "llama_index": "python",
    "openai_tiktoken": "python",
    "pallets_click": "python",
    "pallets_jinja": "python",
    "pillow": "python",
    "samuelcolvin_dirty_equals": "python",
    "go_chi": "go",
    "react_hook_form": "typescript",
    "typst": "rust",
}

COLUMNS = [
    ("pairs", "pairs", None),
    ("textual_conflict", "textual conflict", lambda r: bool(r["textual_conflict"])),
    ("same_symbol", "same symbol edited", lambda r: r["same_symbol"] > 0),
    (
        "symbol_disjoint",
        "file overlap, symbols disjoint",
        lambda r: r["shared_files"] > 0 and r["shared_files_symbol_disjoint"] == r["shared_files"],
    ),
    ("contract", "contract-coupled", lambda r: r["contract_deps"] > 0),
    ("breaking", "breaking-coupled", lambda r: r["breaking_deps"] > 0),
    ("violating", "call sites violate new contract", lambda r: r.get("violating_deps", 0) > 0),
    (
        "violating_clean",
        "violating, textually clean",
        lambda r: r.get("violating_deps", 0) > 0 and not r["textual_conflict"],
    ),
    (
        "breaking_clean",
        "breaking-coupled, textually clean",
        lambda r: r["breaking_deps"] > 0 and not r["textual_conflict"],
    ),
    (
        "contract_clean",
        "contract-coupled, textually clean",
        lambda r: r["contract_deps"] > 0 and not r["textual_conflict"],
    ),
]


def wilson_ci(k: int, n: int, z: float = 1.959963984540054) -> tuple[float, float]:
    """95% Wilson score interval for proportion k/n (returned in [0, 1])."""
    if n <= 0:
        return (0.0, 0.0)
    p = k / n
    z2 = z * z
    denom = 1.0 + z2 / n
    center = (p + z2 / (2.0 * n)) / denom
    margin = (z * math.sqrt((p * (1.0 - p) + z2 / (4.0 * n)) / n)) / denom
    return (max(0.0, center - margin), min(1.0, center + margin))


def pct(n: int, d: int, with_ci: bool = False) -> str:
    if not d:
        return "0"
    base = f"{n} ({100 * n / d:.1f}%)"
    if with_ci:
        lo, hi = wilson_ci(n, d)
        return f"{base} [{100 * lo:.1f}–{100 * hi:.1f}%]"
    return base


def print_table(label: str, groups: dict[str, list[dict]], show_ci_for_all: bool = True) -> None:
    header = f"| {label} | " + " | ".join(c[1] for c in COLUMNS) + " |"
    print(header)
    print("|" + "---|" * (len(COLUMNS) + 1))
    for name, rs in groups.items():
        n = len(rs)
        use_ci = show_ci_for_all and name.startswith("**")
        cells = []
        for _key, _, pred in COLUMNS:
            cells.append(str(n) if pred is None else pct(sum(1 for r in rs if pred(r)), n, with_ci=use_ci))
        print(f"| {name} | " + " | ".join(cells) + " |")


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("jsonl", nargs="+", type=Path)
    ap.add_argument("--ci", action="store_true", help="Include 95%% Wilson CIs on every row.")
    args = ap.parse_args()

    rows = [json.loads(line) for p in args.jsonl for line in p.read_text().splitlines() if line.strip()]
    by_repo: dict[str, list[dict]] = defaultdict(list)
    by_lang: dict[str, list[dict]] = defaultdict(list)
    for r in rows:
        repo = r["repo"].removesuffix("_task")
        lang = r.get("language") or REPO_LANG.get(repo, "unknown")
        by_repo[repo].append(r)
        by_lang[lang].append(r)

    repo_ordered = {k: by_repo[k] for k in sorted(by_repo)}
    repo_ordered["**all**"] = rows
    print("## Per-Repository Breakdown\n")
    print_table("repo", repo_ordered, show_ci_for_all=True)

    if len(by_lang) > 1 or args.ci:
        print("\n## Per-Language Breakdown (with 95% Wilson CIs)\n")
        lang_ordered = {k: by_lang[k] for k in ["python", "typescript", "go", "rust"] if k in by_lang}
        for k in sorted(by_lang):
            if k not in lang_ordered:
                lang_ordered[k] = by_lang[k]
        lang_ordered["**all**"] = rows
        header = "| language | " + " | ".join(c[1] for c in COLUMNS) + " |"
        print(header)
        print("|" + "---|" * (len(COLUMNS) + 1))
        for name, rs in lang_ordered.items():
            n = len(rs)
            cells = [
                str(n) if pred is None else pct(sum(1 for r in rs if pred(r)), n, with_ci=True)
                for _key, _, pred in COLUMNS
            ]
            print(f"| {name} | " + " | ".join(cells) + " |")


if __name__ == "__main__":
    main()

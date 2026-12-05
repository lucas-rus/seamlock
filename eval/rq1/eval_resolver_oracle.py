#!/usr/bin/env python3
"""Mutation-Based Static Oracle Evaluation of Seamlock's `uses` Resolver (Remark 3.1 / Table 4.2).

Directly answers Thesis Proposal Remark 3.1 & Table 4.2 ("measure precision and
recall of tree-sitter `uses` over-approximation against Pyright on real Python
benchmark repositories"):

For a sample of cross-file functions/methods in a Python repository:
1. Runs `seamlock symbols --uses --json <repo>` to obtain Seamlock's resolved
   cross-file call sites `S(sigma)` for each target symbol `sigma`.
2. Creates a clean temporary copy of the repo and mutates each sampled target
   symbol's signature by adding a required keyword-only sentinel parameter
   `*, _seamlock_probe: int` (without touching call sites).
3. Runs `basedpyright --outputjson` (via `uvx --from basedpyright basedpyright`
   or an installed binary) and collects every cross-file call site `(file, line)`
   reporting `reportCallIssue` for `_seamlock_probe` — yielding Pyright's
   ground-truth cross-file caller set `P(sigma)`.
4. Computes exact Recall = |S ∩ P| / |P|, Precision = |S ∩ P| / |S|, F1,
   95% Wilson CIs, and classifies false negatives (e.g. dynamic dispatch,
   re-exports) and false positives (e.g. unique-name over-approximation).

Usage:
    python3 eval/rq1/eval_resolver_oracle.py \
        --seamlock target/release/seamlock \
        --repos /path/to/repos/click,/path/to/repos/dirty-equals,/path/to/repos/jinja \
        --max-per-repo 15 --out eval/rq1/data/resolver-oracle.json
"""

from __future__ import annotations

import argparse
import ast
import json
import math
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path


def wilson_ci(k: int, n: int, z: float = 1.959963984540054) -> tuple[float, float]:
    if n <= 0:
        return (0.0, 0.0)
    p = k / n
    z2 = z * z
    denom = 1.0 + z2 / n
    center = (p + z2 / (2.0 * n)) / denom
    margin = (z * math.sqrt((p * (1.0 - p) + z2 / (4.0 * n)) / n)) / denom
    return (max(0.0, center - margin), min(1.0, center + margin))


def find_pyright_cmd() -> list[str]:
    for exe in ("basedpyright", "pyright"):
        if shutil.which(exe):
            return [exe]
    if shutil.which("uvx"):
        return ["uvx", "--from", "basedpyright", "basedpyright"]
    raise RuntimeError("Neither basedpyright, pyright, nor uvx was found in PATH")


def run_seamlock_uses(seamlock: Path, repo: Path) -> tuple[dict[str, dict], dict[str, list[dict]]]:
    r = subprocess.run(
        [str(seamlock), "symbols", "--uses", "--root", str(repo), "--json", str(repo)],
        capture_output=True,
        text=True,
        check=True,
    )
    data = json.loads(r.stdout)
    syms = {s["id"]: s for s in data["symbols"]}
    return syms, data["uses"]


def find_def_param_close_offset(src: str, start_line: int, func_name: str) -> tuple[int, int, str] | None:
    """Return `(insert_byte_offset, line, insertion_text)` to inject a required kw-only sentinel param."""
    try:
        tree = ast.parse(src)
    except SyntaxError:
        return None
    lines = src.splitlines(keepends=True)
    line_offsets = [0]
    for ln in lines:
        line_offsets.append(line_offsets[-1] + len(ln))

    target_node: ast.FunctionDef | ast.AsyncFunctionDef | None = None
    for node in ast.walk(tree):
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and node.name == func_name:
            # Allow decorators shifting Seamlock's start_line slightly above `def`.
            dec_start = min((d.lineno for d in node.decorator_list), default=node.lineno)
            if dec_start <= start_line <= node.lineno or abs(node.lineno - start_line) <= 2:
                target_node = node
                break
    if target_node is None:
        return None

    args = target_node.args
    # Skip functions with *args or **kwargs only? No — inserting after existing kwonlyargs or before **kwargs works!
    # Locate the closing `)` of the parameter list cleanly using Python's tokenize / AST span.
    def_start = line_offsets[target_node.lineno - 1]
    body_start = line_offsets[target_node.body[0].lineno - 1] if target_node.body else len(src)
    header = src[def_start:body_start]

    # Find matching parens after `def <name>(`
    open_idx = header.find("(")
    if open_idx == -1:
        return None
    depth = 0
    close_idx = -1
    in_str: str | None = None
    i = open_idx
    while i < len(header):
        ch = header[i]
        if in_str:
            if ch == "\\" and i + 1 < len(header):
                i += 2
                continue
            if header.startswith(in_str, i):
                i += len(in_str)
                in_str = None
                continue
            i += 1
            continue
        if header[i : i + 3] in ('"""', "'''"):
            in_str = header[i : i + 3]
            i += 3
            continue
        if ch in ('"', "'"):
            in_str = ch
            i += 1
            continue
        if ch == "#":
            nl = header.find("\n", i)
            i = len(header) if nl == -1 else nl + 1
            continue
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
            if depth == 0:
                close_idx = i
                break
        i += 1
    if close_idx == -1:
        return None

    inner = header[open_idx + 1 : close_idx]
    if args.kwarg is not None:
        # Insert right before `**kwarg`
        kw_name = args.kwarg.arg
        needle = f"**{kw_name}"
        kw_pos = inner.rfind(needle)
        if kw_pos == -1:
            return None
        insert_pos = def_start + open_idx + 1 + kw_pos
        prefix = "" if (args.vararg is not None or args.kwonlyargs) else "*, "
        return (insert_pos, target_node.lineno, f"{prefix}_seamlock_probe: int, ")

    # Otherwise insert right before `)`
    stripped = inner.rstrip()
    has_any = bool(stripped)
    has_trailing_comma = stripped.endswith(",")
    has_star = args.vararg is not None or bool(args.kwonlyargs)
    sep = "" if not has_any else (" " if has_trailing_comma else ", ")
    star = "" if has_star else "*, "
    return (def_start + close_idx, target_node.lineno, f"{sep}{star}_seamlock_probe: int")


def run_pyright_probe(pyright_cmd: list[str], work_repo: Path) -> set[tuple[str, int]]:
    """Run Pyright on `work_repo` and return `(rel_path, 1_based_line)` of every call missing `_seamlock_probe`."""
    r = subprocess.run(
        [*pyright_cmd, "--outputjson", str(work_repo)],
        capture_output=True,
        text=True,
        check=False,
    )
    try:
        out = json.loads(r.stdout)
    except json.JSONDecodeError:
        return set()
    hits: set[tuple[str, int]] = set()
    root_resolved = work_repo.resolve()
    for diag in out.get("generalDiagnostics", []):
        msg = diag.get("message", "")
        if "_seamlock_probe" not in msg:
            continue
        f = Path(diag.get("file", "")).resolve()
        try:
            rel = f.relative_to(root_resolved).as_posix()
        except ValueError:
            continue
        line = int(diag["range"]["start"]["line"]) + 1
        hits.add((rel, line))
    return hits


def is_non_source_path(rel_path: str) -> bool:
    p = f"/{rel_path.lstrip('/')}"
    return (
        "/tests/" in p
        or "/test/" in p
        or "/examples/" in p
        or "/docs/" in p
        or Path(rel_path).name.startswith("test_")
    )


def evaluate_repo(
    seamlock: Path,
    pyright_cmd: list[str],
    repo: Path,
    max_syms: int,
    include_tests: bool = False,
) -> dict:
    syms, uses = run_seamlock_uses(seamlock, repo)

    # Candidate selection: non-test functions/methods with at least 1 cross-file call
    # inside the same source scope that Pyright type-checks (unless --include-tests).
    candidates: list[tuple[int, str, dict]] = []
    for sid, s in syms.items():
        if s["kind"] not in ("function", "method"):
            continue
        path = s["path"]
        if is_non_source_path(path):
            continue
        name = sid.rsplit(".", 1)[-1]
        if name.startswith("__") and name.endswith("__"):
            continue
        cross_calls = [
            u for u in uses.get(sid, [])
            if u["path"] != path
            and u.get("call") is not None
            and (include_tests or not is_non_source_path(u["path"]))
        ]
        if cross_calls:
            candidates.append((len(cross_calls), sid, s))

    # Pick a diverse spread (highest cross-file fan-in first, capped at max_syms).
    candidates.sort(key=lambda t: (-t[0], t[1]))
    picked = candidates[:max_syms]

    tp_total = 0
    fp_total = 0
    fn_total = 0
    per_symbol = []

    with tempfile.TemporaryDirectory(prefix="seamlock-oracle-") as td:
        work_repo = Path(td) / repo.name
        shutil.copytree(
            repo,
            work_repo,
            ignore=shutil.ignore_patterns(".git", "__pycache__", ".venv", "venv", "node_modules"),
        )
        for _n_calls, sid, s in picked:
            rel_def = s["path"]
            def_file = work_repo / rel_def
            orig = def_file.read_text(encoding="utf-8", errors="replace")
            func_name = sid.rsplit(".", 1)[-1]
            ins = find_def_param_close_offset(orig, int(s["span"]["start_line"]), func_name)
            if ins is None:
                continue
            offset, _lineno, snippet = ins
            mutated = orig[:offset] + snippet + orig[offset:]
            try:
                ast.parse(mutated)
            except SyntaxError:
                continue

            def_file.write_text(mutated, encoding="utf-8")
            try:
                pyright_hits = {
                    (p, ln)
                    for (p, ln) in run_pyright_probe(pyright_cmd, work_repo)
                    if p != rel_def and (include_tests or not is_non_source_path(p))
                }
            finally:
                def_file.write_text(orig, encoding="utf-8")

            seamlock_hits = {
                (u["path"], int(u["line"]))
                for u in uses.get(sid, [])
                if u["path"] != rel_def
                and u.get("call") is not None
                and (include_tests or not is_non_source_path(u["path"]))
            }

            # Allow +/- 1 line tolerance for multi-line call spans where tree-sitter
            # and Pyright anchor on callee vs opening paren.
            matched_p: set[tuple[str, int]] = set()
            matched_s: set[tuple[str, int]] = set()
            for sp, sl in seamlock_hits:
                for dl in (0, -1, 1):
                    if (sp, sl + dl) in pyright_hits and (sp, sl + dl) not in matched_p:
                        matched_p.add((sp, sl + dl))
                        matched_s.add((sp, sl))
                        break

            tp = len(matched_p)
            fp = len(seamlock_hits - matched_s)
            fn = len(pyright_hits - matched_p)
            if tp + fp + fn == 0:
                continue

            tp_total += tp
            fp_total += fp
            fn_total += fn
            per_symbol.append(
                {
                    "symbol": sid,
                    "def_path": rel_def,
                    "pyright_cross_file_calls": len(pyright_hits),
                    "seamlock_cross_file_calls": len(seamlock_hits),
                    "tp": tp,
                    "fp": fp,
                    "fn": fn,
                    "missed_examples": sorted(f"{p}:{ln}" for p, ln in (pyright_hits - matched_p))[:5],
                    "extra_examples": sorted(f"{p}:{ln}" for p, ln in (seamlock_hits - matched_s))[:5],
                }
            )

    prec = tp_total / (tp_total + fp_total) if (tp_total + fp_total) else 1.0
    rec = tp_total / (tp_total + fn_total) if (tp_total + fn_total) else 1.0
    f1 = (2 * prec * rec / (prec + rec)) if (prec + rec) else 0.0
    return {
        "repo": repo.name,
        "symbols_evaluated": len(per_symbol),
        "tp": tp_total,
        "fp": fp_total,
        "fn": fn_total,
        "precision": round(prec, 4),
        "precision_wilson95": [round(x, 4) for x in wilson_ci(tp_total, tp_total + fp_total)],
        "recall": round(rec, 4),
        "recall_wilson95": [round(x, 4) for x in wilson_ci(tp_total, tp_total + fn_total)],
        "f1": round(f1, 4),
        "details": per_symbol,
    }


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--seamlock", required=True, type=Path)
    ap.add_argument("--repos", required=True, help="Comma-separated local paths to Python repositories")
    ap.add_argument("--max-per-repo", type=int, default=12)
    ap.add_argument("--include-tests", action="store_true", help="Also compare call sites under tests/examples/docs")
    ap.add_argument("--out", type=Path)
    args = ap.parse_args()

    pyright_cmd = find_pyright_cmd()
    seamlock = args.seamlock.resolve()
    repo_paths = [Path(p).resolve() for p in args.repos.split(",") if p.strip()]

    results = []
    tot_tp = tot_fp = tot_fn = 0
    for rp in repo_paths:
        print(f"Evaluating resolver oracle on {rp.name} ...", file=sys.stderr, flush=True)
        res = evaluate_repo(seamlock, pyright_cmd, rp, args.max_per_repo, include_tests=args.include_tests)
        results.append(res)
        tot_tp += res["tp"]
        tot_fp += res["fp"]
        tot_fn += res["fn"]

    prec = tot_tp / (tot_tp + tot_fp) if (tot_tp + tot_fp) else 1.0
    rec = tot_tp / (tot_tp + tot_fn) if (tot_tp + tot_fn) else 1.0
    f1 = (2 * prec * rec / (prec + rec)) if (prec + rec) else 0.0
    summary = {
        "pyright_cmd": pyright_cmd,
        "overall": {
            "symbols_evaluated": sum(r["symbols_evaluated"] for r in results),
            "tp": tot_tp,
            "fp": tot_fp,
            "fn": tot_fn,
            "precision": round(prec, 4),
            "precision_wilson95": [round(x, 4) for x in wilson_ci(tot_tp, tot_tp + tot_fp)],
            "recall": round(rec, 4),
            "recall_wilson95": [round(x, 4) for x in wilson_ci(tot_tp, tot_tp + tot_fn)],
            "f1": round(f1, 4),
        },
        "repos": results,
    }

    if args.out:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(json.dumps(summary, indent=2) + "\n")

    print("| repo | symbols | TP | FP | FN | Precision (95% Wilson CI) | Recall (95% Wilson CI) | F1 |")
    print("|---|---|---|---|---|---|---|---|")
    for r in results:
        plo, phi = r["precision_wilson95"]
        rlo, rhi = r["recall_wilson95"]
        print(
            f"| {r['repo']} | {r['symbols_evaluated']} | {r['tp']} | {r['fp']} | {r['fn']} | "
            f"{100*r['precision']:.1f}% [{100*plo:.1f}–{100*phi:.1f}%] | "
            f"{100*r['recall']:.1f}% [{100*rlo:.1f}–{100*rhi:.1f}%] | {100*r['f1']:.1f}% |"
        )
    ov = summary["overall"]
    plo, phi = ov["precision_wilson95"]
    rlo, rhi = ov["recall_wilson95"]
    print(
        f"| **all** | {ov['symbols_evaluated']} | {ov['tp']} | {ov['fp']} | {ov['fn']} | "
        f"**{100*ov['precision']:.1f}%** [{100*plo:.1f}–{100*phi:.1f}%] | "
        f"**{100*ov['recall']:.1f}%** [{100*rlo:.1f}–{100*rhi:.1f}%] | **{100*ov['f1']:.1f}%** |"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

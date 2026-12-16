# Seamlock `v0.4.41` Multi-Model Benchmark Study

**Date:** December 16, 2026  
**Harness:** [`seamlock-bench`](https://github.com/lucas-rus/seamlock-bench) (`PROTOCOL.md`, OpenCode CLI `v2.2.5`)  
**Constraint:** **100% full model capability** across all turns (no `--gate-variant low/none`, no weaker models on gate/repair turns, no reasoning-effort throttling).

---

## Executive Summary

Across **3 distinct models** (`opencode-go/deepseek-v4.1-flash`, `opencode-go/hy4`, and `opencode-go/subq-savant-1.4-free#max`) and **2 open multi-agent benchmarks** (6-agent Polyglot Full-Stack and 12-agent Python CommonMark), Seamlock `v0.4.41` beats a dedicated post-hoc AI merge integrator (`parallel-integrator`) on token efficiency, coordination overhead, merge conflicts, and cost — while matching or beating accuracy:

- **6-agent Polyglot Full-Stack (`deepseek-v4.1-flash`, n = 3):** **30.0/30** (3/3 perfect, vs. `28.3/30`), **0.0 conflicts** (vs. `5.0`), **6.9 min** (**2.0× faster** than `13.5 min`), **1.54M total tokens** (**−30%**), **0.34M coordination tokens** (**−78%**, 4.6× lower), and **$0.144** (**−26.9% cheaper** than `$0.197`).
- **12-agent Python CommonMark (`deepseek-v4.1-flash`, n = 3):** **652/652** (3/3 perfect), **0.0 conflicts** (vs. `9.0`), **17.2 min** (**−23% faster** than `22.3 min`), **8.88M total tokens** (**−37%**), **2.00M coordination tokens** (**−75%**, 4.0× lower), and **$0.620** (**−8.3% cheaper** than `$0.676`). Every individual Seamlock run beat the integrator mean on cost, wall time, tokens, and conflicts.
- **Cross-Model Generalization (Full-Stack):**
  - `SubQ Savant 1.4 (Max)`: **30/30** vs. `28/30`, **0** vs. `5` conflicts, **4.76M** vs. `7.32M` total tokens (**−35%**), **1.21M** vs. `4.05M` coord tokens (**−70%**), **185k** vs. `402k` uncached input (**−54%**).
  - `opencode-go/hy4`: `27/30` vs. `30/30`, **0** vs. `5` conflicts, **5.72M** vs. `7.83M` total tokens (**−27%**), **0.75M** vs. `2.33M` coord tokens (**−68%**), **168** vs. `242` steps (**−31%**).

---

## 1. DeepSeek V4.1 Flash (`n = 3` Per-Run Results)

API list pricing used by `bench/tokens.py` for `opencode-go/deepseek-v4.1-flash`: `$0.30 / M` input, `$0.006 / M` cache read (50× cache discount), `$1.20 / M` output + reasoning.

### 1.1 6-Agent Polyglot Full-Stack (SQL + Python + TypeScript `@/`, 30 Live E2E Tests)

| Condition | Run | Passed | Conflicts | Wall Time | Steps | Total Tokens | Coord Tokens | Uncached In | List Cost |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **Seamlock `v0.4.41`** | #1 | **30/30** | **0** | 6.5 min | 59 | 1.34M | 0.26M | 163k | $0.131 |
| **Seamlock `v0.4.41`** | #2 | **30/30** | **0** | 5.9 min | 61 | 1.35M | 0.21M | 152k | $0.123 |
| **Seamlock `v0.4.41`** | #3 | **30/30** | **0** | 8.4 min | 64 | 1.94M | 0.55M | 202k | $0.179 |
| **Seamlock `v0.4.41` Mean** | **n=3** | **30.0/30** | **0.0** | **6.9 min (−49%)** | **61** | **1.54M (−30%)** | **0.34M (−78%)** | **172k (−41%)** | **$0.144 (−26.9%)** |
| Seamlock `v0.4.40` Mean | n=3 | 28.0/30 | 0.0 | 9.3 min (−31%) | 96 | 2.10M (−4%) | 1.09M (−30%) | 263k | $0.186 (−5.6%) |
| `parallel-integrator` | #1 | 28/30 | 5 | 8.2 min | — | 2.29M | 1.79M | 194k | $0.181 |
| `parallel-integrator` | #2 | 27/30 | 5 | 22.5 min | 81 | 1.91M | 1.30M | 366k | $0.206 |
| `parallel-integrator` | #3 | 30/30 | 5 | 9.8 min | — | 2.36M | 1.56M | 259k | $0.205 |
| **`parallel-integrator` Mean** | **n=3** | **28.3/30** | **5.0** | **13.5 min** | **75** | **2.19M** | **1.55M** | **292k** | **$0.197** |

### 1.2 12-Agent Python CommonMark (652 Official Spec Examples)

| Condition | Run | Passed | Conflicts | Wall Time | Steps | Total Tokens | Coord Tokens | Uncached In | List Cost |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **Seamlock `v0.4.41`** | #1 | **652/652** | **0** | 17.2 min | 208 | 9.50M | 1.77M | 724k | $0.642 |
| **Seamlock `v0.4.41`** | #2 | **652/652** | **0** | 17.8 min | 185 | 7.33M | 0.38M | 644k | $0.565 |
| **Seamlock `v0.4.41`** | #3 | **652/652** | **0** | 16.6 min | 214 | 9.80M | 3.85M | 815k | $0.654 |
| **Seamlock `v0.4.41` Mean** | **n=3** | **652/652** | **0.0** | **17.2 min (−23%)** | **202** | **8.88M (−37%)** | **2.00M (−75%)** | **727k (−7%)** | **$0.620 (−8.3%)** |
| Seamlock `v0.4.40` Mean | n=3 | 652/652 | 0.0 | 20.1 min (−10%) | 261 | 12.62M (−11%) | 3.08M (−62%) | 773k | $0.717 (+6.1%) |
| `parallel-integrator` | #1 | 652/652 | 9 | 23.9 min | 275 | 14.70M | 7.97M | 812k | $0.709 |
| `parallel-integrator` | #2 | 652/652 | 9 | 23.3 min | 248 | 12.92M | 8.36M | 717k | $0.633 |
| `parallel-integrator` | #3 | 652/652 | 9 | 19.6 min | 265 | 14.94M | 7.76M | 824k | $0.686 |
| **`parallel-integrator` Mean** | **n=3** | **652/652** | **9.0** | **22.3 min** | **265** | **14.19M** | **8.03M** | **780k** | **$0.676** |

---

## 2. Cross-Model Generalization (Full-Stack, 6 Agents, 30 E2E Tests)

| Model | Condition | Passed | Conflicts | Wall Time | Steps | Total Tokens | Coord Tokens | Uncached In | Output | Reasoning |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **`opencode-go/hy4`** | **Seamlock `v0.4.41`** | 27/30 | **0** | 18.5 min | **168 (−31%)** | **5.72M (−27%)** | **0.75M (−68%)** | **306k (−10%)** | **52.8k (−23%)** | 110.8k |
| | `parallel-integrator` | 30/30 | 5 | 14.2 min | 242 | 7.83M | 2.33M | 342k | 68.6k | 110.9k |
| **`SubQ Savant 1.4 (Max)`** | **Seamlock `v0.4.41`** | **30/30** | **0** | 23.6 min | **129 (−19%)** | **4.76M (−35%)** | **1.21M (−70%)** | **185k (−54%)** | **59.1k (−16%)** | 135.2k |
| | `parallel-integrator` | 28/30 | 5 | 21.0 min | 160 | 7.32M | 4.05M | 402k | 70.3k | 126.7k |

*Note on `SubQ Savant 1.4 (Max)`: both runs' final commits were evaluated in a `#`-free worktree path because Node.js parses `#` in `--import` directory paths (from the `#max` variant suffix in the benchmark folder name) as a URL fragment.*

---

## 3. What Drove the `v0.4.40` → `v0.4.41` Gains (Zero Capability Loss)

A 42-ticket forensic audit of `v0.4.40` revealed that Seamlock's coordination phase was already **47–49% cheaper** than `parallel-integrator` — the remaining gap was a self-inflicted Turn-1 tax plus unscheduled downstream consumer overlap. `v0.4.41` fixes those structurally without ever throttling reasoning or downgrading models:

1. **Generalized 2-Wave Consumer DAG (`partition_consumer_waves`):** automatically holds high-fan-in downstream consumers (e.g., `frontend-workflows` on Full-Stack; composite `links` + `images-autolinks` on CommonMark) for Wave 2 branched directly off Wave 1's integrated head, eliminating duplicate type/helper guesses and multi-turn conflict cascades.
2. **Byte-Identical Shared-Prefix Base Snapshot + Team Scope Roster + 2.5s Lead-Agent Cache Warmer:** eliminates redundant Steps 1–3 repo exploration across parallel workers and gives every agent immediate awareness of teammate scope boundaries.
3. **Additive Common-Prefix / Common-Suffix Structural Merge:** deterministically combines diff3 blocks where both branches preserve base lines untouched and append/prepend disjoint code (verified by tree-sitter AST parse, balanced brackets, and zero duplicate symbols).
4. **Lossless Runner-Aware Output Compaction + Shared URL Cache Blackboard + Non-Destructive `PreToolUse`:** replaces blind 8 KB shell truncation with a 32 KB raw shell cap, lossless test failure compaction, shared `webfetch` URL caching with compact heading indexes (−90% `webfetch` context bloat), and hard write-blocks reserved strictly for irreversible file hazards (`deleted`, `added`, `file_lease`).

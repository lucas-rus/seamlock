# Roadmap

Aligned with the BSc thesis work plan and open-source product roadmap.

## M0: Symbol engine, protocol core, offline analyzer ✅

- [x] Rust workspace, CI (`cargo fmt`, `cargo clippy -- -D warnings`, `cargo test --all`)
- [x] `seamlock-lang`: Python symbols, normalised contracts, body digests, imports, reference resolution (tree-sitter)
- [x] `seamlock-core`: contract/body/rename classification; coherence directory (leases, heads-ups, read misses, duplicate-symbol detection, contract negotiation, notices, finish gate); pairwise conflict analysis
- [x] `seamlock-git`: tree reading (`cat-file --batch`), in-memory `merge-tree`, patience/diff3 verified insertion-union (`union_text`, `virtual_merge_union`), dirty-worktree snapshots, `list_worktrees`, `commit_if_dirty`
- [x] `seamlock analyze --notices` on the running example, with end-to-end tests

## M1: RQ1 analysis on CooperBench ✅

- [x] Breaking vs. compatible contract changes (structured signatures, `compat::classify`, `check_call`)
- [x] `eval/rq1/run_rq1.py`: turn every CooperBench feature pair (`feature<N>/feature.patch`) into branches on the task's base commit and run `seamlock analyze --json` (textual results match CooperBench's gold conflict report 560/560)
- [x] Report on all 560 Python gold pairs ([eval/rq1/results.md](../eval/rq1/results.md)): 24% symbol-disjoint file overlaps, 12% contract-coupled, 1% silent call-site violations
- [x] Test-based validation (`validate_pairs.py`): precision refinements (attribute resolution, call-site conformance, own call sites only) reduce false-positive silent flags from 15 to 1

## M2: Multi-language front-ends & live coordination engine ✅

- [x] **All 4 CooperBench languages implemented in `seamlock-lang`**:
  - [x] Python (`.py`, `.pyi`)
  - [x] TypeScript / JavaScript (`.ts`, `.tsx`, `.mts`, `.cts`, `.js`, `.jsx`, `.mjs`, `.cjs`)
  - [x] Rust (`.rs`: functions, structs, enums, traits, `impl` methods, `use` trees, field-init & call conformance)
  - [x] Go (`.go`: functions, receiver methods, structs, interfaces, cross-package imports & selector calls)
- [x] `seamlock run`: parallel Claude Code (`claude -p`) and OpenCode (`opencode run`) agents in isolated git worktrees, with automatic OpenCode server startup backoff and network transport session resume
- [x] Live daemon (`live.rs`): `PostToolUse` (`Read`, `Grep`, `Edit`, `Write`, `MultiEdit`, `Bash`), `Stop` finish gate, `Negotiate`, `Ack`, `Status`, publish debounce (`--publish-debounce-ms`), structural file-existence conflict alerts
- [x] Region coherence (`regions.rs`): after-edit `merge-tree` region ownership by task rank, AST-verified insertion-union merges (zero nested-closure false positives, zero duplicate symbol definitions), topological multi-peer hand-offs, and `merged_revs` footprint filtering
- [x] Baselines & ablations built into `seamlock run` and `seamlock-bench`:
  - [x] Baselines: `sequential`, `parallel-off`, `parallel-integrator`, B3 `--file-leases`, B4 `--overlap-warnings`
  - [x] Ablations: A1 `--all-contracts` (body-as-contract), A2 `--no-notices` (gate-only), A3 default vs. `--fails-together`, A4 `--no-gate` (notices-only), `--no-contracts` (peer-merge-only)

## M3: Speculative verification, Smart Merge, SASE MRPs & MCP Suite ✅

- [x] Symbol-graph affected-test selection (`RepoIndex::affected_tests`)
- [x] `fails-together` verification with $O(\log k)$ binary peer bisection (`together.rs`)
- [x] Continuous background speculative integration (`--speculative-secs`)
- [x] Standalone `seamlock worktrees`, `seamlock merge` (contract-ordered smart merge + verified union + post-merge AST conformance + test failure bisection), and `seamlock mrp`
- [x] Automatic SASE **Merge-Readiness Pack** (`mrp.json` + `mrp.md`) generation covering Functional Completeness, Sound Verification, SE Hygiene, Rationale, and Auditability
- [x] 11-tool MCP server (`seamlock mcp`): `seamlock_symbols`, `seamlock_diff_contracts`, `seamlock_analyze`, `seamlock_worktrees`, `seamlock_smart_merge`, `seamlock_negotiate`, `seamlock_ack`, `seamlock_run`, `seamlock_status`, `seamlock_result`, `seamlock_cancel`

## M4: Open-Source Product & Cross-Platform Distribution

- [x] **C/C++ front-end (`seamlock-lang::cpp_lang`)**: `.c`, `.h`, `.cc`, `.cpp`, `.cxx`, `.hh`, `.hpp`, `.hxx` with header prototypes, namespaces, class/out-of-line methods, `#include` bindings, and call conformance
- [x] **Cross-language HTTP route contracts (`seamlock-lang::routes`)**: links FastAPI/Flask, Express/Hono/Fastify, and Next.js App Router handlers (`http.<METHOD>.<path>`) directly to frontend `fetch()`/`axios` calls
- [x] **Compiler / Type-Checker Precision Layer (`seamlock typecheck` & `seamlock merge --type-check`)**: Auto-detect and run `tsc --noEmit`, `ty`/`basedpyright`/`pyright`, `cargo check`, or `go vet` both standalone and as a merge-readiness gate in `seamlock merge` / `seamlock_smart_merge` (optional LSP/SCIP sidecar remains future work)
- [x] **GitHub Cross-PR Action (`action.yml`)**: Reusable composite GitHub Action running `seamlock analyze` across all concurrently open PRs targeting `main`
- [x] **Schema & Pseudo-Symbol Contracts (`seamlock-lang::schema`)**: SQL DDL (`.sql`), Prisma (`.prisma`), Protocol Buffers (`.proto`), and OpenAPI/Swagger specs (`.json`/`.yaml`/`.yml`) indexed into the shared symbol graph (`db.*`, `prisma.*`, `proto.*`, `api.*`)
- [x] **Conflict-Aware Task Partitioner (`seamlock plan` + `seamlock_plan` MCP tool)**: Dependency-graph partitioner identifying shared contract hubs and recommending producer-first parallel ticket clusters
- [x] **Authenticated Remote / Container Daemon (`live::serve_with_auth` + `SEAMLOCK_AUTH_TOKEN`)**: Bearer-token authenticated TCP IPC for containerized/remote agent sandboxes (SQLite WAL persistence & mTLS remain future work)
- [x] **Native Windows support & multi-registry distribution (`v0.3.2`–`v0.3.4`)**: `x86_64-pc-windows-msvc` CI + binaries, PowerShell `install.ps1`, npm (`npx seamlock`), PyPI (`uvx seamlock`), crates.io (`cargo binstall seamlock-cli`), Homebrew, MCP Registry, and 8-client `seamlock setup` (OpenCode, Claude Code, Codex CLI, Cursor, Windsurf, Gemini CLI, VS Code/Copilot, Antigravity)
- [x] **Formal Protocol Verification (`crates/seamlock-core/tests/protocol_model_check.rs`)**: Bounded exhaustive BFS state-space model checking of Seamlock's Coherence Directory proving Lease Exclusivity, Finish-Gate Soundness, Duplicate-Symbol Safety, and Deadlock-Freedom across all reachable interleavings
- [ ] **Additional language front-ends**: Java, C#, Ruby, PHP tree-sitter contract extractors
- [ ] **Interactive IDE / Agentic Cockpit Extension**: VS Code / Cursor / Zed panel visualizing live symbol leases, contract diffs, and one-click MRP approval

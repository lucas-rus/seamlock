<p align="center">
  <a href="https://seamlock.io"><img src="docs/assets/banner.png" alt="Seamlock — Real-time contract coherence and smart merging for parallel AI coding agents" width="100%" /></a>
</p>

<p align="center">
  <a href="https://seamlock.io"><img src="https://img.shields.io/badge/website-seamlock.io-2f4bff" alt="Website: seamlock.io" /></a>
  <a href="https://github.com/lucas-rus/seamlock/actions/workflows/ci.yml"><img src="https://github.com/lucas-rus/seamlock/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
  <a href="https://github.com/lucas-rus/seamlock/releases/latest"><img src="https://img.shields.io/github/v/release/lucas-rus/seamlock?color=2f4bff&label=release" alt="Latest Release" /></a>
  <a href="https://www.npmjs.com/package/seamlock"><img src="https://img.shields.io/npm/v/seamlock?color=2f4bff&label=npm" alt="npm" /></a>
  <a href="https://pypi.org/project/seamlock/"><img src="https://img.shields.io/pypi/v/seamlock?color=37d67a&label=PyPI" alt="PyPI" /></a>
  <a href="https://crates.io/crates/seamlock-cli"><img src="https://img.shields.io/crates/v/seamlock-cli?color=f59e0b&label=crates.io" alt="crates.io" /></a>
  <a href="#license"><img src="https://img.shields.io/badge/license-MIT%20%7C%20Apache--2.0-818cf8.svg" alt="License" /></a>
</p>

<h3 align="center">Run multiple AI coding agents on the same repo—without merge conflicts or silent cross-file breakage.</h3>

<p align="center">
  Fast, 100% local Rust coordination engine, interactive CLI hub, and 16-tool <a href="https://modelcontextprotocol.io">MCP</a> server for<br/>
  <strong>Claude Code · OpenCode · Cursor · Antigravity · Codex CLI · Windsurf · Gemini CLI · VS Code</strong>
</p>

<p align="center">
  <a href="https://seamlock.io"><strong>seamlock.io</strong></a> ·
  <a href="#quick-start">Quick Start</a> ·
  <a href="#the-interactive-cli-hub">Interactive CLI</a> ·
  <a href="#how-engineers-use-seamlock-today">Use Cases</a> ·
  <a href="#benchmarks">Benchmarks</a> ·
  <a href="#mcp-integration">16 MCP Tools</a> ·
  <a href="#cli-reference">CLI Reference</a> ·
  <a href="#comparison">Comparison</a> ·
  <a href="CHANGELOG.md">Changelog</a>
</p>

<table align="center">
  <tr>
    <td align="center"><strong>0 Conflicts</strong><br/><sub>across all benchmark suites</sub></td>
    <td align="center"><strong>1-Command Setup</strong><br/><sub>works with any AI agent or IDE</sub></td>
    <td align="center"><strong>3.7× Faster</strong><br/><sub>than a single sequential agent</sub></td>
    <td align="center"><strong>11 Languages + 4 Schemas</strong><br/><sub>deterministic tree-sitter AST</sub></td>
    <td align="center"><strong>100% Local</strong><br/><sub>no account, no cloud, MIT/Apache</sub></td>
  </tr>
</table>

---

## Quick Start

Install Seamlock in one command on macOS, Linux, or Windows:

```bash
# npm (macOS, Linux, Windows)
npm install -g seamlock

# Homebrew (macOS & Linux)
brew install lucas-rus/tap/seamlock

# PyPI (pipx / uvx — macOS, Linux, Windows)
pipx install seamlock

# crates.io (prebuilt via cargo-binstall, or `cargo install seamlock-cli`)
cargo binstall seamlock-cli

# Shell (macOS / Linux) or PowerShell (Windows)
curl -fsSL https://raw.githubusercontent.com/lucas-rus/seamlock/main/install.sh | sh -s -- --setup
# irm https://raw.githubusercontent.com/lucas-rus/seamlock/main/install.ps1 | iex
```

Then just type:

```bash
seamlock
```

No YAML, no config files committed to your repo, no account required.

---

### No git? Also fine

Open a project that doesn't use git, and Seamlock offers to save versions of it itself, on your computer only. Several agents can then work at the same time, a run's result arrives in your folder once it is merged and its tests pass, and you can go back at any time:

```bash
seamlock history on   # start saving versions (seamlock asks by itself, too)
seamlock undo         # take the latest change back
seamlock history      # list the versions; `seamlock undo <id>` goes back to one
```

Projects that use git keep using it; nothing changes there. Git itself must be installed.

## The Interactive CLI Hub

Running bare `seamlock` opens a full-width, flicker-free interactive TUI (adaptive on both light and dark terminals, responsive to terminal resize across macOS, Linux, and Windows) with `/` slash-command autocomplete:

```text
┃¦┃ SEAMLOCK v0.4.17 · https://seamlock.io
────────────────────────────────────────────────────────────────────────────────
  repo    my-app (main)   daemon  ● running (127.0.0.1:63859 · 2 sessions)
  editors ✓ Claude Code · ✓ OpenCode · ○ Cursor · ✓ Antigravity · ○ Codex CLI

  ACTIONS (↑/↓ move · Enter run · / for commands · q quit)

  ❯ Open a repo                  Switch repo or launch an agent (/repos)
    Launch agent                 Pick a set-up agent (or auto-setup) to open (/open)
    Setup all detected editors   Wire MCP + hooks across every detected client (/setup)
    Choose editor to setup       Claude Code, OpenCode, Cursor, Antigravity, ... (/editors)
    Stop Seamlock                Stop Seamlock coordination for this repo (/down)
    Live Watch                   Watch live agent coordination in this terminal (/watch)
    Updates                      Check for updates / Upgrade Seamlock (/update)
```

### The 3-Step Workflow

1. **Pick a repo (`/repos`)** — Seamlock scans your current directory, previously used repos, and common dev folders (`~/Projects`, `~/dev`, `~/code`, `~/src`, `~/workspace`, etc.) in milliseconds and shows each repo's branch and live status.
2. **Launch your agent (`/open`)** — Immediately lists your **set-up agents first** (`✓`), followed by unconfigured ones (`○`). Picking an unconfigured agent runs its setup automatically, starts Seamlock for the repo, and launches **Claude Code, OpenCode, Codex CLI, Gemini CLI, or Antigravity CLI (`agy`) in a separate terminal window** (or opens **Cursor, Windsurf, VS Code, or Antigravity Desktop** directly)—leaving your `seamlock` window open.
3. **Monitor live (`/watch`)** — Watch active sessions, symbol contract edits, write guardrails, and merge hand-offs directly inside the terminal (or `/watch web` for the browser coordination graph). In Claude Code, a live 2-second status badge also appears right below your prompt:

```text
┃¦┃ seamlock ● on · 3 sessions
```

### Interactive Slash Commands

| Command | What It Does |
|---|---|
| `/repos` | Scan your machine for git repos, switch active repo, and jump straight to launching an agent |
| `/open [editor]` | Start Seamlock and launch Claude Code, OpenCode, Cursor, Antigravity, Codex, Windsurf, Gemini, or VS Code in this repo (auto-sets up unconfigured editors) |
| `/history` / `/save` / `/undo` | Projects without git: list the saved versions (or turn them on), save one, take the latest change back |
| `/up` / `/down` | Start or stop Seamlock's zero-footprint background daemon for the active repo |
| `/watch` | Open the native in-CLI Live Watch dashboard (`Esc` returns to Home; `/watch web` opens the browser view with auto-free-port fallback) |
| `/setup [editor]` | Wire MCP + ambient hooks + Claude Code `statusLine` for all detected editors or a specific one |
| `/editors` | Interactive 8-editor setup picker with live detected/configured status |
| `/status` | Refresh live repository, daemon, session count, and editor status |
| `/update` | Registry-verified self-upgrade (only advertises updates once your OS binary is live on npm/crates.io/GitHub Releases) with automatic in-place restart |
| `/help` / `/quit` | Show slash commands & CLI flags, or exit (`Esc` clears input or goes back and never accidentally quits) |

---

## How Engineers Use Seamlock Today

<table>
  <tr>
    <td width="50%">
      <strong>1. Multiple Interactive AI Sessions on One Repo</strong><br/>
      Run 2–6 standalone Claude Code, OpenCode, or Cursor sessions side by side in separate terminals or git worktrees. Seamlock's zero-footprint <strong>Ambient Daemon</strong> (<code>/up</code> + <code>/setup</code>) registers sessions on <code>SessionStart</code>, injects a Personalized PageRank task briefing on <code>UserPromptSubmit</code>, intercepts overlapping writes in microseconds at <code>PreToolUse</code>, and displays a live <code>┃¦┃ seamlock ● on</code> status badge in Claude Code.
    </td>
    <td width="50%">
      <strong>2. Autonomous Parallel Agent Swarms</strong><br/>
      Hand a sprint's tickets in <code>tasks.json</code> (or multi-wave <code>--milestones</code>) to <code>seamlock run</code>. Seamlock spawns isolated worktrees, coordinates live symbol contracts &amp; edit regions, holds agents at the finish gate until call sites conform and tests pass, and outputs an auditable <strong>Merge-Readiness Pack</strong> (<code>mrp.md</code> / <code>mrp.json</code>).
    </td>
  </tr>
  <tr>
    <td width="50%">
      <strong>3. Token-Efficient Symbol Navigation via MCP</strong><br/>
      Give any MCP client surgical codebase tools: <code>seamlock_brief</code> (PageRank-ranked task context), <code>seamlock_symbols</code> (~10× fewer tokens than reading whole files), <code>seamlock_read_symbol</code>, <code>seamlock_edit_symbol</code> (with tree-sitter syntax validation &amp; automatic rollback), <code>seamlock_blast_radius</code>, and live UP/DOWN status via <code>seamlock_status</code> &amp; <code>seamlock://status</code>.
    </td>
    <td width="50%">
      <strong>4. Cross-PR Contract CI &amp; Smart Merging</strong><br/>
      Catch silent cross-branch breaks before they hit <code>main</code>. Run <code>seamlock analyze</code> in GitHub Actions (via <code>action.yml</code>) to cross-check concurrently open PRs, or run <code>seamlock merge --type-check</code> for producer-first merging with AST-verified insertion union and <em>O</em>(log <em>k</em>) regression bisection.
    </td>
  </tr>
</table>

---

## Why Seamlock

Git worktrees stop parallel agents from overwriting each other's files, but they cannot stop agents from **silently breaking each other's code**:

- **28%** of AI-agent pull requests on GitHub hit merge conflicts ([AgenticFlict](https://arxiv.org/abs/2604.03551)).
- Two cooperating agents succeed **~30% less often** than one agent doing both tasks ([CooperBench](https://arxiv.org/abs/2601.13295)).
- The hardest failures are invisible to `git merge`: patches that **pass alone and crash together** ([arXiv:2609.25396](https://arxiv.org/abs/2609.25396)).

```python
# notify/email.py   (Agent A: add rate-limiting)      # auth/reset.py   (Agent B: password reset)
-def send_email(to, body):                            +def request_reset(user):
+def send_email(to, body, *, user_id):                +    token = tokens.issue(user)
     ...                                              +    send_email(user.email, reset_msg(token))
```

Both branches touch different files, merge cleanly in git, and pass their own unit tests—then explode at runtime with `TypeError: send_email() missing 1 required keyword-only argument: 'user_id'`. Meanwhile, a third agent editing only the *body* of another function in `notify/email.py` would be stalled unnecessarily by a whole-file lock.

### How It Works

Seamlock treats each agent's worktree like a CPU cache and each symbol like a cache line:

1. **Inferred footprints & PageRank briefings.** Hooks and worktree diffs map what each agent reads, writes, and calls onto a live symbol graph—no manual file claims. Turn-0 and `UserPromptSubmit` briefings rank the highest-impact symbols, signatures, and caller counts before the first edit.
2. **Contract vs. body separation.** Every symbol is split into its public *contract* (signature, types, schema, route) and its *body*. Body edits never block anyone. Contract edits are classified as **compatible** (informational notice) or **breaking** (short lease + targeted notice with exact before/after signatures and `file:line` callers).
3. **Span-aware write guardrails & region coherence.** `PreToolUse` intercepts true write hazards (exclusive file leases, file-existence races, active region collisions, span-overlapping contract leases) in microseconds with zero false alarms on disjoint same-file edits (CRLF-safe on Windows). Pure two-sided insertions combine automatically via AST-verified union.
4. **Finish gate, Tier-2 type checking & MRP.** An agent cannot finish while holding a stale contract, duplicate symbol, or clobbered peer hunk. Branches integrate in finish order, run diff-against-base Tier-2 checkers (`tsc`, `pyright`/`ty`, `cargo check`, `go vet`) and your test suite with $O(\log k)$ regression bisection, and emit a verified **Merge-Readiness Pack** (`mrp.md` / `mrp.json`).

---

## Live Watch Demo

<p align="center">
  <img src="docs/assets/seamlock-watch-demo.gif" alt="seamlock watch live terminal dashboard coordinating 12 parallel agents" width="100%" />
</p>

```bash
seamlock                                 # interactive TUI hub (/repos, /open, /setup, /watch, /update)
seamlock watch .seamlock/runs/           # live terminal dashboard for the latest run
seamlock watch .seamlock/runs/ --web     # live browser coordination graph (auto-free-port fallback)
seamlock statusline                      # compact live badge for editor/shell status bars
```

---

## Benchmarks

<p align="center">
  <img src="docs/assets/benchmarks.png" alt="Seamlock vs AI Merge Integrator across 4 multi-agent suites" width="100%" />
</p>

All suites are open and reproducible in [`seamlock-bench`](https://github.com/lucas-rus/seamlock-bench) ([protocol](https://github.com/lucas-rus/seamlock-bench/blob/main/PROTOCOL.md)). On 12-agent CommonMark (652 official spec examples), **uncoordinated parallel agents (`parallel-off`) collapse to 199/652** (~9 merge conflicts), while a **single sequential agent takes 60.1 min** on the same model (`hy4-flash`, n=3, `3.7×` slower than Seamlock).

### Head-to-Head Results (`v0.4.41` vs. AI Merge Integrator & Baselines)

Full per-run data and multi-model study: [`docs/research/benchmarks-v0.4.41.md`](docs/research/benchmarks-v0.4.41.md). All `v0.4.41` runs use **100% full model capability** (no reasoning throttling, no weaker gate/repair models).

| Benchmark Suite | Condition | Tests Passed | Conflicts | Wall Time | Total Tokens | Coord Tokens | List Cost |
|---|---|---:|---:|---:|---:|---:|---:|
| **6-agent Polyglot Full-Stack**<br/>*(SQL + Python + TS `@/`, 30 live E2E)* | **Seamlock `v0.4.41`** (`deepseek-v4.1-flash`, n=3) | **30.0/30** *(3/3)* | **0.0** | **6.9 min** *(2.0× faster)* | **1.54M** *(−30%)* | **0.34M** *(−78%)* | **$0.144** *(−27%)* |
| | `parallel-integrator` (`deepseek-v4.1-flash`, n=3) | 28.3/30 | 5.0 resolved | 13.5 min | 2.19M | 1.55M | $0.197 |
| | **Seamlock `v0.4.41`** (`subq-savant-1.4#max`) | **30/30** | **0** | 23.6 min | **4.76M** *(−35%)* | **1.21M** *(−70%)* | — |
| | `parallel-integrator` (`subq-savant-1.4#max`) | 28/30 | 5 resolved | 21.0 min | 7.32M | 4.05M | — |
| | **Seamlock `v0.4.41`** (`hy4`) | 27/30 | **0** | 18.5 min | **5.72M** *(−27%)* | **0.75M** *(−68%)* | — |
| | `parallel-integrator` (`hy4`) | 30/30 | 5 resolved | 14.2 min | 7.83M | 2.33M | — |
| **12-agent Python CommonMark**<br/>*(652 official spec examples)* | **Seamlock `v0.4.41`** (`deepseek-v4.1-flash`, n=3) | **652/652** *(3/3)* | **0.0** | **17.2 min** *(−23%)* | **8.88M** *(−37%)* | **2.00M** *(−75%)* | **$0.620** *(−8.3%)* |
| | `parallel-integrator` (`deepseek-v4.1-flash`, n=3) | 652/652 | 9.0 resolved | 22.3 min | 14.19M | 8.03M | $0.676 |
| | `sequential` (1 agent, `hy4-flash`, n=3) | 652/652 | 0 | 60.1 min *(3.5× slower)* | 32.0M | — | $0.28 |
| | `parallel-off` (uncoordinated, `hy4`, n=5) | 199/652 *(broken)* | ~9 unresolved | 13.7 min | 48.0M | — | — |
| **6-agent TypeScript Dispatch App**<br/>*(48 integration tests)* | **Seamlock** (n=2) | **48/48** | **0** | **3.7 min** | **2.1M** | — | **$0.16** |
| | `parallel-integrator` (n=2) | 48/48 | 2–3 resolved | 6.8 min | 4.0M | — | $0.21 |
| **5-agent Product Sprint**<br/>*(Next.js + Postgres)* | **Seamlock** (n=2) | Matched | **0** | **16.7 min** | **31.5M** | — | **$0.69** |
| | `parallel-integrator` (n=3) | Matched | 1–3 resolved | 19.1 min | 33.6M | — | $0.76 |

Across all 3 models tested in `v0.4.41`, Seamlock cuts total tokens by **27–37%** and coordination tokens by **68–78%** vs. an AI merge integrator with **0 merge conflicts**, hitting **30.0/30** (3/3) on Full-Stack (`6.9 min`, **$0.144**, **27% cheaper** and **2.0× faster**) and **652/652** (3/3) on 12-agent CommonMark (`17.2 min`, **$0.620**, **8.3% cheaper** and **23% faster**).

### Why Every Layer Matters (21-Run Controlled Ablation Study)

7 interleaved conditions across 3 rounds (**21 valid runs**, 12-agent CommonMark, `opencode-go/hy4-flash`; [full report](https://github.com/lucas-rus/seamlock-bench/blob/main/results/hy4-ablations/report.md)):

| Condition | What It Tests | Spec Passed | Conflicts | Wall Time | Total Tokens | Serialisation | Notice Prec. |
|---|---|---:|---:|---:|---:|---:|---:|
| **`parallel-regions`** | **Full Seamlock** (contracts + regions + gate + notices) | **652.0/652** | **0.0** | **16.3 min** | **55.3M** | **6.8%** | **98.9%** |
| `parallel-allcontracts` | No contract vs. body split (every edit = contract) | 652.0/652 | 0.0 | 23.5 min *(+44%)* | 64.0M | 25.1% | 97.2% |
| `parallel-no-notices` | Finish gate only (no live notices) | 605.7/652 | 0.7 | 25.8 min *(+58%)* | 71.3M | 22.9% | — |
| `parallel-no-gate` | Live notices only (no finish-gate enforcement) | 503.7/652 | 1.7 | 10.7 min | 34.6M | 0.0% | 93.5% |
| `parallel-contracts` | Contracts only (no live region coherence) | 367.7/652 | 4.7 | 10.4 min | 33.6M | 0.0% | 97.6% |
| `parallel-fileleases` | Whole-file exclusive locks | 309.7/652 | 6.3 | 12.8 min | 41.4M | 15.9% | — |
| `parallel-overlaps` | Passive overlap warnings (no gate/ownership) | 246.3/652 | 6.3 | 10.2 min | 35.0M | 0.0% | — |

<details>
<summary><strong>Pre-registered statistical studies &amp; CooperBench 560-pair static evaluation</strong></summary>

- **Lean Seamlock vs. AI Integrator (`hy4-flash-free`, n = 3 interleaved; [report](https://github.com/lucas-rus/seamlock-bench/blob/main/results/hy4-eff3/report.md)):** `652/652` and `0` conflicts in every run; `20.6 ± 6.3 min` vs. `35.5 ± 9.5 min`; `17.5M` vs. `27.6M` coordination tokens; `$0.41` vs. `$0.48` (Cliff's δ = −1.00 across all 9 pairings).
- **Main baseline study (`hy4-flash-free`, n = 5 interleaved; [report](https://github.com/lucas-rus/seamlock-bench/blob/main/results/hy4m/report/report.md)):** Seamlock vs. `parallel-off` (examples passed & integration loss) and vs. `sequential` (wall time, `3.1×` faster) all reached Cliff's δ = ±1.00, Holm-corrected p = 0.03.
- **CooperBench 560 gold patch pairs ([results](eval/rq1/results.md)):** 560/560 agreement with CooperBench's gold conflict report; 24% of pairs share files on disjoint symbols (file locks serialize them needlessly); 12% are contract-coupled.

</details>

---

## MCP Integration

[![Seamlock MCP server on Glama](https://glama.ai/mcp/servers/lucas-rus/seamlock/badges/score.svg)](https://glama.ai/mcp/servers/lucas-rus/seamlock)

Seamlock runs locally next to your repository as a **16-tool [MCP](https://modelcontextprotocol.io) server** with live **UP/DOWN** status surfaced in `initialize` instructions, `seamlock_status`, and the `seamlock://status` MCP resource.

### Connect Your Client in One Command

```bash
# Auto-detects Claude Code, OpenCode, Cursor, Antigravity, Codex CLI, Windsurf, Gemini CLI, VS Code
seamlock setup

# Also wire Ambient Mode hooks (Claude Code, OpenCode 2.x, Cursor) + Claude Code statusLine
seamlock setup --hooks
```

- **Claude Code plugin:** `/plugin marketplace add lucas-rus/seamlock` → `/plugin install seamlock@lucas-rus-seamlock`
- **Any other MCP client (Cline, Roo Code, Zed, Continue):** add stdio server `seamlock mcp` (or `npx -y seamlock mcp`).

### All 16 MCP Tools

| Category | Tool | Purpose |
|---|---|---|
| **Symbol Intelligence** | `seamlock_brief` | Personalized PageRank task briefing: top symbols, signatures, spans, caller counts |
| | `seamlock_symbols` | List symbol contracts and line spans without bodies (~10× fewer tokens) |
| | `seamlock_read_symbol` | Read a single symbol's exact source span by name |
| | `seamlock_edit_symbol` | Edit a symbol in place with tree-sitter syntax validation &amp; automatic rollback |
| | `seamlock_blast_radius` | List all callers and impacted files for a symbol before editing |
| **Planning &amp; Diffs** | `seamlock_plan` | Partition the symbol graph into shared contract hubs and producer-first clusters |
| | `seamlock_diff_contracts` | Contract-level diff between revisions or working tree with impacted callers |
| | `seamlock_worktrees` | Zero-mutation live coherence check across all active `git worktree` checkouts |
| | `seamlock_analyze` | Check concurrent branches for cross-file contract breaks, duplicates, and overlaps |
| **Merging &amp; Protocol** | `seamlock_smart_merge` | Producer-first merge with AST-verified insertion union, `--type-check`, and $O(\log k)$ bisection |
| | `seamlock_negotiate` | Propose a signature adjustment to a symbol's live lease holder |
| | `seamlock_ack` | Acknowledge a peer's contract change after adapting call sites |
| **Orchestration &amp; Status** | `seamlock_run` | Launch a coordinated parallel agent run (`tasks.json` or multi-wave `--milestones`) |
| | `seamlock_status` | Live daemon UP/DOWN status, active sessions, agent progress, holds, and runs |
| | `seamlock_result` | Fetch final run summary and Merge-Readiness Pack (`mrp.md` / `mrp.json`) |
| | `seamlock_cancel` | Stop an active run and clean up worktrees |

---

## CLI Reference

Requires git >= 2.38 (2.44+ recommended for `git merge-file --diff-algorithm`; Rust >= 1.90 if building from source).

```bash
seamlock                                         # interactive TUI hub (/repos, /open, /setup, /watch, /update)
seamlock setup [--client <name>] [--hooks]       # connect MCP + ambient hooks + Claude Code statusLine
seamlock daemon start|status|stop                # manage zero-footprint ambient background daemon
seamlock statusline                              # compact live status badge for editor/shell status bars
seamlock update [--check]                        # registry-verified self-update with auto-restart
seamlock plan --rev HEAD                         # identify shared hubs & producer-first parallel clusters
seamlock symbols src/                            # symbol contracts & spans across 11 languages + 4 schemas
seamlock diff old.py new.py                      # contract vs. body changes between two versions
seamlock worktrees --base main                   # inspect all active git worktrees (incl. uncommitted edits)
seamlock analyze --base main b1 b2 --json        # check branches for silent contract breaks (CI & scripts)
seamlock typecheck --repo . --base main          # diff-against-base Tier-2 check (tsc, pyright/ty, cargo, go vet)
seamlock merge --base main b1 b2 --type-check    # contract-ordered smart merge + verified union + type check
seamlock mrp .seamlock/runs/<run-id>             # render Merge-Readiness Pack (markdown or --json)
seamlock run --tasks tasks.json --mode enforce --regions --test-cmd "npm test"
seamlock run --milestones waves.json --mode enforce --regions --merge-driver auto --test-cmd "npm test"
```

> [!NOTE]
> **Zero-config acceptance gating:** `tasks.json` only needs `[{"name": "...", "prompt": "..."}]`. When per-ticket `check` commands are omitted, Seamlock automatically uses `--test-cmd` for finish-gate verification, regression checks, and $O(\log k)$ post-merge bisection.

<details>
<summary><strong>Try the built-in 10-second demo &amp; GitHub Cross-PR CI Action</strong></summary>

```bash
git clone https://github.com/lucas-rus/seamlock && cd seamlock
cargo build --release
examples/running-example/setup.sh /tmp/seamlock-demo
./target/release/seamlock analyze --repo /tmp/seamlock-demo --base main agent-a agent-b agent-c --notices
```

Cross-check concurrently open PRs in GitHub Actions with [`action.yml`](action.yml):

```yaml
- uses: lucas-rus/seamlock@main
  with:
    base: main
```

</details>

---

## Architecture &amp; Language Support

```mermaid
flowchart LR
  subgraph Agents
    A1["Agent 1 (worktree / session)"]
    A2["Agent 2 (worktree / session)"]
    An["Agent n (worktree / session)"]
  end
  subgraph Coherence layer
    FT["Footprint tracker & PreToolUse gate"]
    SG["Incremental Symbol Graph (11 langs + 4 schemas)"]
    CD["Coherence directory (leases, versions, notices)"]
  end
  SI["Speculative integrator (merge-tree, type-check, tests)"]
  IQ["Finish-order queue + MRP"]
  A1 & A2 & An -- "hooks, diffs" --> FT --> SG --> CD
  CD -. "briefs, notices, finish gate" .-> A1 & A2 & An
  FT --> SI --> CD
  CD --> IQ --> main[("main")]
```

- **11 Programming Languages:** Python (`.py`, `.pyi`), TypeScript / JavaScript (`.ts`, `.tsx`, `.mts`, `.cts`, `.js`, `.jsx`, `.mjs`, `.cjs`, with real `tsconfig.json` `paths` + `@/` & `~/`), Rust (`.rs`), Go (`.go`), C / C++ (`.c`, `.h`, `.cc`, `.cpp`, `.cxx`, `.hh`, `.hpp`, `.hxx`), Ruby (`.rb`), PHP (`.php`), Java (`.java`), C# (`.cs`), Kotlin (`.kt`, `.kts`), Swift (`.swift`).
- **4 Schema & API Contract Formats:** SQL (`.sql`), Prisma (`.prisma`), Protobuf (`.proto`), OpenAPI (`.json`/`.yaml`), plus cross-language HTTP routes (FastAPI / Flask / Express / Next.js App Router ↔ `fetch` / `axios`).
- **Formally Verified Protocol:** Bounded exhaustive BFS model checking in [`seamlock-core`](crates/seamlock-core) proves Lease Exclusivity, Finish-Gate Soundness, Duplicate-Symbol Safety, and Deadlock-Freedom across reachable agent interleavings.

| Crate | Role |
|---|---|
| [`seamlock-core`](crates/seamlock-core) | Symbol contracts, body digests, MESI-style coherence protocol, leases, duplicate-symbol guard, finish gate, exhaustive BFS model checker |
| [`seamlock-lang`](crates/seamlock-lang) | Tree-sitter &amp; schema front-ends (11 languages + 4 schemas), incremental `RepoIndex`, Personalized PageRank briefing, HTTP route linking |
| [`seamlock-git`](crates/seamlock-git) | Git plumbing, in-memory `merge-tree`, patience/diff3 AST-verified insertion union, worktree snapshots, optional `mergiraf` driver |
| [`seamlock-cli`](crates/seamlock-cli) | `seamlock` binary: interactive TUI hub, repo scanner &amp; agent launcher, ambient daemon, 16-tool MCP server, Live Watch (TUI + Web), smart merge, Tier-2 typecheck, MRP |

Docs: [Design](docs/design.md) · [Tech Stack](docs/tech-stack.md) · [Roadmap](docs/roadmap.md) · [Related Work](docs/research/related-work.md) · [Contributing](CONTRIBUTING.md) · [Security](SECURITY.md)

---

## Comparison

| Tool | Unit of coordination | Footprint | Cross-file contract dependencies | Proactive, targeted feedback |
|---|---|---|---|---|
| Claude Code agent teams | Tasks; files by convention | Declared by lead | No | Free-form messages |
| [Clash](https://github.com/clash-sh/clash) | File (textual merge) | Observed diffs | No | Pre-edit warning |
| [Grove](https://github.com/NathanDrake2406/grove) | File, hunk, symbol, import | Observed diffs | Imports/exports | Advisory score |
| [Weave](https://github.com/Ataraxy-Labs/weave) / [Aura](https://github.com/Naridon-Inc/aura) | AST entities | Declared MCP claims | No (same-file entity merge) | Entity claim conflict |
| [Claim Plane](https://github.com/SkeinRank/claim-plane) | Declared intents/regions | Declared by planner | Partially | Admission (96.7% serialized) |
| [Gas Town](https://github.com/gastownhall/gastown) Refinery | Merge queue | — | At merge time | No |
| **Seamlock** | **Symbols (contract vs. body) + regions + file existence** | **Inferred at runtime (zero-config local or worktrees)** | **Yes (11 langs + 4 schemas + HTTP + Tier-2 `--type-check`)** | **Span-aware `PreToolUse` + surgical notices + PageRank brief + finish gate + AST union + MRP** |

---

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.

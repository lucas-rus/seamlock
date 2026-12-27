# Changelog

All notable changes to **Seamlock** are documented in this file.

## [0.4.55] - 2026-12-27

- **No git on the computer? Seamlock offers to install it** from the system's own source (winget, Apple's developer tools, or the Linux package manager), and then goes on. It asks first and shows the command.
- **Your private files are safe from other people's versions.** Git writes over files it ignores without asking. If work that is put into your folder brings a `.env` or a local database of its own, yours is now copied to `.seamlock/replaced` first, and put back if the merge does not go through.
- **Very large files are not analysed.** Data dumps and bundled code over 4 MB could take gigabytes of memory. They are merged as always, only not read function by function.

## [0.4.54] - 2026-12-26

### Added
- **Projects without git:** Seamlock offers to keep a history itself, on this computer only. `seamlock undo` takes the latest change back, `seamlock history` lists the save points, `seamlock save` adds one, and changes are saved automatically while Seamlock is on. Secrets such as `.env`, downloaded packages and files over 25 MB are left out. Pictures and other files from 1 MB on are saved automatically at most every ten minutes, and `seamlock history` shows the space all saves take. Projects with their own git history are not changed.
- **The AIs' work arrives in your folder** in such a project: a run's result once it is merged and its tests pass, a paired agent's with `seamlock apply <name>`. Your own edits are kept.
- **Unity projects:** scripts, scenes and other text files are saved; art, sound and `Library` are not. Unity Version Control can stay in charge.

### Changed
- **Faster runs when agents depend on each other:** only an agent that needs the others' finished code waits for them. An agent whose work a waiting one builds on now starts at once.

### Fixed
- **Windows:** a program that started Seamlock and read its output waited until the background helper ended, and closing the terminal ended the helper.
- `seamlock pair` failed with "invalid reference" in a repository without a first commit.

## [0.4.53] - 2026-12-25

### Fixed
- **Windows:** the project list (`/repos`) missed projects outside a few folders with Mac-like names. It now also finds those right in your home folder, in the Desktop and Documents folders that OneDrive moved, and on the PC's other local drives, and shows their paths without `\\?\`.
- **Windows:** the start screen (`seamlock`) no longer flickers. Only lines that changed are drawn, on every system.
- **Windows:** a key pressed in the start screen counted twice.
- Many projects in one folder no longer keep those in the other folders off the list.

## [0.4.52] - 2026-12-24

### Added
- **Seamlock Teams on Windows:** `seamlock teams` installs the plugin on Windows (x64, and ARM through emulation) once a Windows build is published. A plugin that is running can be updated.
- **`SEAMLOCK_SHELL` (Windows):** the path of an `sh.exe`, such as the one of Git for Windows, to run test and check commands with instead of `cmd`.

### Changed
- **Whoever is ready first finishes first (`--lean`):** agents that changed the same lines no longer wait for one fixed agent, which could be the slowest. The later one combines both versions, and an agent that is already combining is not overtaken again.
- **One turn instead of several:** an agent whose work collides with several finished agents gets all of it in one merge, together with the calls it has to update.
- An agent is no longer told to update calls it does not have, nor sent notes about shared lines while it works.
- **Clearer MCP tools:** every tool now says when to use it and which tool to use instead, what it changes, what it returns and how it fails. All parameters are described, and tools carry the standard read-only and destructive annotations, so AI clients can tell safe calls from risky ones.

### Fixed
- **An OpenCode agent that used the project folder instead of its own worktree** changed your files and lost its own work. Such paths now lead to its worktree.
- Keeping a version that already contained the other agent's change was reported as dropped work.
- A Python test that checks a wrong call is refused (`pytest.raises(TypeError)`, `assertRaises(TypeError)`, or `try`/`except TypeError` in a test file) is no longer reported as a broken call.
- An agent whose files differ only in line endings, or only in left-out caches, no longer gets an empty commit that other agents are then told to take over.
- **Windows:** `seamlock.exe` runs on a PC without the Visual C++ runtime installed.
- **Windows:** a check that runs into its time limit, or leaves a program in the background, ends everything it started; its output is kept.
- When the test command itself cannot run (a program that is not installed), smart merge says so instead of blaming a branch.
- An agent that got only part of the finished work in a merge could spend its time rebuilding the rest. The merge now holds all of it.
- An OpenCode agent that was done but had left a command running in the background (a server, a search of the whole disk) held up the run for five minutes and was then treated as crashed. It now counts as finished after 30 seconds, and the command is stopped.
- Work that did not merge at its turn in the final integration is tried again at the end, before an agent is asked to resolve it.
- Files that a hand-over added were reported as "already created by another agent".
- `seamlock_brief` said it searched `HEAD` by default; it searches the files on disk, including uncommitted edits.
- `seamlock_cancel` on a run that has already finished no longer signals the run's old process id.

### Security
- `serde_json` 1.0.157 (RUSTSEC-2026-0649, -0650, -0659).

## [0.4.51] - 2026-12-23

### Changed
- **Seamlock Teams is in open early access:** `seamlock teams` and `/login` install the plugin on first use; `SEAMLOCK_TEAMS_BETA` is no longer needed. Available on macOS and Linux.

## [0.4.49] - 2026-12-22

### Fixed
- **Deterministic worktree snapshots:** `Repo::snapshot_worktree` now returns `HEAD` directly when the working tree matches `HEAD^{tree}` and uses fixed `GIT_AUTHOR_DATE`/`GIT_COMMITTER_DATE` timestamps on `commit-tree`, so repeated snapshots of an unchanged tree always hash to the same commit SHA across seconds and platforms (avoiding redundant loose commits and preserving unchanged-snapshot short-circuits and region-pair cache hits).

## [0.4.48] - 2026-12-22

### Changed
- **Lock-free finish gate & event-driven waits:** `regions::gate_unlocked`, `finish_unlocked`, `finish_pending_merge_unlocked`, `integrate_peers_unlocked`, `peer_check_gate`, `together`, and contract-handoff merges now release `State`'s mutex around all workspace operations and git subprocesses. Replaced 2-second finish-gate polling sleeps with a `Condvar` (`gate_notify`) signalled on finish, exit, takeover, and session removal.
- **Single-flight revision indexing & unchanged-snapshot short-circuit:** `State::revisions` now single-flights concurrent `build_snapshot` calls per commit SHA so simultaneous agent startups index the base repo once instead of stamping CPU, and unchanged `(base, snapshot, merged_revs)` refreshes (such as read-only shell commands) short-circuit without re-running AST diffs or pairwise merge-tree checks.
- **Memoised region-pair & peer-check baselines:** pairwise `(me, peer)` region checks are memoised by immutable commit SHA and parallelised for larger agent counts; `peer_check_gate` caches `peers_only` failure baselines.

### Fixed
- **Group commit ordering & clean-union silent hand-offs:** `regions::gate` / `gate_unlocked` now checks running lower-rank owners before leaving conflict markers from already-finished peers so overlapping agents wait and reconcile once, and clean verified insertion-union merges no longer mark the agent as having yielded lines, keeping `--lean` hand-offs silent when checks pass.

## [0.4.47] - 2026-12-22

### Changed
- **Parallel peer regression checks & workspace-aware verification:** `base_failures` and `lean_handoff` now execute check commands via `Workspace::run_at`, `lean_handoff` skips `diff_stat` on silent hand-offs, and `peer_check_gate` releases the global state lock and runs finished peer checks concurrently via `std::thread::scope`.
- **Ambient session autodetection:** automatically labels ambient sessions by detected client (`claude`, `opencode`, `cursor`, `codex`, `gemini`, `windsurf`) when available.

## [0.4.46] - 2026-12-18

### Fixed
- **The task that specifies a name owns it.** When two agents define the same new name, the first to write it used to keep it and the other was told to reuse it or rename. If the first was a consumer writing its own version of a function another ticket asks for (by its signature), the right agent renamed its function and the wrong one survived (seen in the 6-agent full-stack benchmark: `addComment` with the consumer's signature, 2 tests failed). Now a task that writes the name with its signature (`addComment(issueId, input)`) owns it, the first definer is told to reuse it, and when both or neither specify it the first definer keeps it as before. `State::set_task` lets embedders record a task they learn after adding the agent.

## [0.4.45] - 2026-12-18

### Fixed
- **A yielded change is never dropped silently.** With `--lean`, an agent that yielded lines to an owner (undid its own change to them while the owner worked) finished without a turn whenever its check passed after the hand-off, even though no test may cover the change it had to make again: its feature could be lost. It now always gets one turn to redo it on top of the owner's version.

### Changed
- **`run::build_shared_prefix` is public** so embedders can give their agents the same shared prefix as `seamlock run` (team scope roster and base snapshot or repo map).

## [0.4.44] - 2026-12-18

### Changed
- **TUI suggestions:** the `/` dropdown lists `/teams update` and `/teams integrate --push`.
- **Plugin subcommands pass `--help` through** to the plugin instead of printing an empty help.

## [0.4.43] - 2026-12-18

### Fixed
- **Ambient sessions: no false notices from history the session didn't write.** A session's base is now the newest commit it shares with the main checkout, so commits made on `main` after the daemon started are nobody's work (before: every such commit counted as the session's own changes, and sessions in separate worktrees flagged each other with duplicate symbols).
- **A file that briefly doesn't parse no longer removes its symbols.** Symbols missing from a partial parse are kept from the session's previous parse of the file (or the base), so a half-typed edit never publishes "symbol removed".
- **An undone contract change is withdrawn.** When a session goes back to the base contract, its published change is withdrawn; sessions that were told about it get a "contract change undone" notice instead of a stale one.
- **Rust lint, doc and hint attributes are not part of a contract.** `#[allow]`, `#[doc]`, `#[inline]`, `#[must_use]`, `#[deprecated]`, `clippy::*` and similar no longer count as breaking changes; `cfg`, `derive`, `repr` and others still do.
- **The daemon drops cached revisions nobody uses** when a session ends.

## [0.4.42] - 2026-12-16

### Changed
- **Strictly opt-in auto-swarm rule during setup (`--swarm-rule` + interactive TUI prompt):** `seamlock setup` now registers MCP and hooks only by default, leaving `CLAUDE.md`, `AGENTS.md`, and `.cursor/rules/seamlock.mdc` untouched unless you explicitly pass `--swarm-rule` on the CLI or confirm the interactive TUI setup prompt ("Do you want to tell your agent to automatically use Seamlock when running parallel agents?").
- **Updated README benchmark graphic (`docs/assets/benchmarks.png`):** refreshed with the full `v0.4.41` multi-model study results across DeepSeek V4.1 Flash (`n = 3`), `opencode-go/hy4`, and `SubQ Savant 1.4 (Max)`.

## [0.4.41] - 2026-12-16

### Added
- **Automatic 2-wave consumer DAG scheduling (`partition_consumer_waves` in `seamlock run`):** detects high-fan-in downstream consumers (such as frontend workflows/dashboards consuming backend CRUD/schema/metrics tickets) and composite parser/library modules referencing upstream producer tickets, branching Wave 2 worktrees directly off Wave 1's integrated head so consumers see finalized types, APIs, and helpers on Step 1 with zero duplicate symbols and zero handoff churn.
- **Byte-identical Shared-Prefix Base Snapshot + Team Scope Roster + 2.5s lead-agent cache warmer:** replaces per-agent Turn-1 briefings with a single byte-identical shared prefix (team scope roster + compact base repository snapshot or global PageRank RepoMap) placed before each agent's unique ticket prompt so parallel workers skip redundant Steps 1–3 repo exploration and align prefix caches.
- **Additive common-prefix / common-suffix structural merge (`seamlock-git`):** resolves diff3 conflicts where both branches preserve the base lines verbatim and only append or prepend disjoint code (such as new methods, routes, `elif` branches, TypeScript interfaces, or SQL tables), guarded by full `verify_union` AST parse, balanced-bracket, and zero-duplicate-symbol checks.
- **Lossless runner-aware output compaction & shared URL cache blackboard (`opencode_plugin.js`):** replaces blind 8 KB shell truncation (which sliced file reads and inflated diagnostic turns) with a 32 KB raw shell cap, lossless test/typecheck log compaction preserving 100% of failures and tracebacks, and a shared run-level `webfetch` URL cache returning compact heading indexes for large web pages.
- **Published `v0.4.41` multi-model benchmark study (`docs/research/benchmarks-v0.4.41.md`):** full `n = 3` DeepSeek V4.1 Flash results (Full-Stack + CommonMark) plus `opencode-go/hy4` and `SubQ Savant 1.4 (Max)` head-to-head evaluations against `parallel-integrator` at 100% max model capability.

### Changed
- **Non-destructive `PreToolUse` in OpenCode:** hard-block writes in `execute.before` only on irreversible file hazards (`deleted`, `added`, `file_lease`), delivering soft advisories cleanly without aborting valid edits mid-stream.
- **Worktree isolation fairness:** moved the `"never inspect sibling worktrees (../)"` guardrail into `COMMON_NOTE` so it applies uniformly across all run modes.

## [0.4.40] - 2026-12-15

### Added
- **Static behavioral fingerprinting & live bidirectional advisories (Tier 1 + Tier 2, zero false alarms):**
  - `seamlock-lang` (`behavior.rs`) extracts compact AST behavioral profiles for Python and TypeScript/JS functions/methods: closed returned dict/object literal keys (including 1-hop unmutated local variables with conservative mutation poisoning), newly nullable returns (ignoring void early-exit `return`), newly raised/thrown exception classes, and newly introduced `status`/`state`/`role`/`phase`/`stage` domain literals.
  - Caller-context guards (`null_guarded`, `try_guarded`, `accessed_keys`) suppress advisories for callers that already handle the shift or do not access the removed key.
  - Non-blocking `NoticeKind::BehavioralAdvisory` whispers once to affected callers (with branch-aware defensive guidance) and emits a reverse advisory back to the still-working producer when an affected caller has already finished, plus a dedicated behavioral advisories section in the Merge-Readiness Pack (`mrp.md` / `mrp.json`) that never triggers false `HOLD`s.
- **Additive Python & TypeScript/JS import-block union (`seamlock-git`):** deterministically merges additive import conflicts (including newly appended declarations right after an import hunk) while rejecting deleted base imports or conflicting local-name bindings, still verified by full tree-sitter AST parse and duplicate-definition checks (`verify_union`).

### Changed
- **Major token & coordination efficiency improvements:**
  - Per-file verified union filtering and multi-peer `region_conflict` coalescing per `(yielder, file)` eliminate redundant Turn-1 region conflict noise on cleanly unionable files while keeping 100% finish-gate validation.
  - Suppress non-actionable `contract_compatible` and finished-agent notices in `live.rs`, compact `DuplicateSymbol` notices and `ENFORCE_NOTE`, and use fresh compact sessions on deep conflict-marker handoffs (`turns >= 2`).
  - Single-owner fresh Round-1 post-merge reconciliation fixes shared cross-ticket root causes in one compact pass before fanning out in parallel on Round 2+ if independent per-ticket failures remain.

### Fixed
- **Peer-hunk survival check (`check_peer_hunk_survival`):** compare resolved files against an immutable captured `pre_merge_head` instead of mutable `HEAD` so agents that commit their own conflict resolutions no longer trigger false `peer_hunk_clobbered` loops, and ensure `Repo::record_merge_parent` / `commit_if_dirty` preserve merge parentage cleanly.
- **`PreToolUse` region warnings:** track `region_unioned` separately from `region_alerted` so auto-unioned files never trigger spurious pre-write warnings.
- **Relative `--out` path handling in `seamlock run`:** resolve relative `--out` paths against the caller's working directory before creating worktrees.
- **Claude CLI normal `end_turn` stop reason:** stop reporting normal `"stop_reason": "end_turn"` (and `stop_sequence`, `tool_use`, `stop`, `completed`) as provider refusals in `report.md`.

## [0.4.39] - 2026-12-14

### Added
- **Generalized multi-agent pairing (`seamlock pair` & interactive `View::Pair` builder):** pair any number of local agents (1, 2, 3, … including multiple instances of the same tool like `claude-1, claude-2, opencode, cursor`) with configurable settings:
  - **Workspace mode:** `Isolated worktrees` (one linked git worktree per agent) or `Shared repo folder` (`--shared`).
  - **Auto-launch windows:** open each agent in its own terminal/editor or create worktrees & start the daemon only (`--no-launch`).
  - **Open Live Watch after launch** toggle right in the TUI builder, plus optional `--prefix <NAME>` on the CLI.

### Fixed
- **Windows compatibility:** strip Windows `\\?\` verbatim canonical path prefixes and pass relative worktree paths to `git worktree add`, and run CLI dispatch on an 8 MiB stack to prevent Windows debug stack overflows.

## [0.4.38] - 2026-12-14

### Added
- **Local multi-agent pairing & messaging (`seamlock pair`, `seamlock say`):** pair two local agents in isolated linked worktrees sharing one Seamlock daemon (`/pair claude opencode`), and send live messages between local sessions (`seamlock say <agent|all> <message>`).
- **Upgraded interactive TUI hub (`hub.rs`):**
  - Priority-ordered, scrollable `/` slash-command dropdown (most useful commands first, prefix-first matching, adaptive viewport scrolling with `↑/↓ scroll (X–Y of N)`).
  - Expanded, scrollable Main Menu (`ACTIONS`) with Live Watch (Terminal), Live Watch (Browser), Open a repo, Launch agent, Pair two agents, Start/Stop Seamlock, Setup editors, Refresh status, Updates, and CLI Reference.
  - `/repos` now highlights repositories with active working agents (`✦ [N working]`), sorted to the top, and selecting a repo lets you jump straight into **Live Watch** or **Open in Seamlock** without forcing an agent launch.
- **Redesigned Live Watch web dashboard (`watch.html`):** dark-first `seamlock.io` palette with Light/Dark toggle, custom SVG seam mark, 4 live KPI cards, curved Bezier coordination graph with dot-grid and focus pill, filterable coordination feed, and upgraded agent cards.

### Fixed
- **Schema & HTTP route support (35/35 parallel-branch probes passing, 0 false alarms):**
  - **SQL:** extracts `CREATE [OR REPLACE] [TEMP|MATERIALIZED] VIEW` and `CREATE TYPE ... AS ENUM`; adds structured `Signature` on `CREATE TABLE` (nullable/default vs required `NOT NULL`) and `FROM`/`JOIN`/`INTO`/`UPDATE`/`REFERENCES` table references.
  - **Prisma & Protobuf:** adds structured `Signature` on models/messages (optional `?`/`[]`/`@default` vs required; proto3 optional vs proto2 `required`, plus `{type}#{tag}` wire-tag tracking) and cross-file field/RPC type references.
  - **OpenAPI (YAML & JSON) & HTTP routes:** extracts `components.schemas.<Name>` in YAML with required/optional property `Signature`s, resolves `$ref` schema links, normalizes OpenAPI path IDs (`api.<METHOD>.<norm>`) so `fetch()`/`axios` link to both code routes and OpenAPI specs without false duplicates, and normalizes HTTP route contract digests so renaming a path parameter (`{book_id}` -> `{id}`) is no longer a false breaking alarm.
  - **Cross-schema ref resolution (`seamlock-lang/src/lib.rs`):** `RepoIndex::resolve` now resolves direct `api.`, `db.`, `prisma.`, and `proto.` references alongside `http.`.

## [0.4.37] - 2026-12-14

### Fixed
Language support, found by probing 11 languages with parallel-branch scenarios (36 scenarios: overloads, default/optional parameters, variadics, partial/reopened classes, real breaks, real duplicates) and by checking real compiling codebases for false post-merge violations.

- **C#:** a static call through a type's name (`Greet.Hi(..)`, where same-namespace types need no import) is now verified; real breaks there went unreported. `params int[] xs` is one variadic parameter (it was read as two).
- **Rust:** calls inside macro arguments (`println!`, `format!`, `assert_eq!`, `vec!`, ...) are now calls with their argument count; real breaks there went unreported. No more false violations on compiling code (114 on Seamlock's own code, 74 on another repository, now 0): a call is checked only against the symbol it names (`Type::default()` from a derive resolved to the struct), `..base` struct update syntax leaves the fields open, and `self.field.method(..)` is not checked against the class's own method.
- **C:** `int sum(int n, ...)` is variadic (calls with more arguments were false violations).
- **Kotlin:** a default value (`factor: Int = 2`) makes its parameter optional (the value was read as an extra parameter); parameter names are read correctly (the type was taken as the name, hiding missing arguments); a call to a top-level function in another file of the same package is resolved, so real breaks there are reported.
- **Swift:** default values make parameters optional; a call to a top-level function in another file of the same module is resolved.
- **JavaScript:** plain `.js`/`.mjs`/`.cjs`/`.jsx` code has no arity violations (missing arguments are `undefined`), in the merge report and the live gate.

Go, Ruby, PHP, Java, C++ and TypeScript were already handled correctly.

## [0.4.36] - 2026-12-11

### Fixed
- **Interactive sessions in the same directory no longer warn each other (`live.rs`):** sessions sharing a checkout edit the same files, so contract and lease notices between them were never about the recipient's own work (an agent could start "fixing" unrelated call sites). They are no longer delivered; sessions in other worktrees still get them.
- **No false "completion is gated" in interactive sessions (`coherence.rs`):** interactive (ambient) sessions have no finish gate, so their notices now say plainly that nothing is blocked, and drop the note about merging the other branch before finishing.
- **Finished runs are recognised (`mcp.rs`):** a run whose process lingers as a zombie, or that already wrote its report, is no longer shown as running.

### Changed
- **READY TO MERGE is stricter and says exactly what it means (`run.rs`, `mrp.rs`):** it now also requires every ticket's own acceptance check (`check`) to pass on the merged code (not only on the agent's branch), at least one test to have run, no test removed compared with the base (matched by name, so moved tests do not count) or unconditionally skipped/disabled (`skip`, `xfail`, `it.skip`, `#[ignore]`, ...; conditional `skipIf`-style skips do not count), and no conflict markers in the merged code. The report shows how many tests ran and how many were skipped, and a "What this verdict covers" section lists only the checks that actually ran, plus what Seamlock does not verify (behaviour no test covers, such as UI flows; the agents wrote their own tests).

### Added
- **`seamlock clean` / `seamlock_clean` (`mcp.rs`):** frees the disk space of finished runs by removing their agent worktrees, keeping the most recent `--keep` runs (default 1). Reports and branches are kept; `--branches` also deletes the cleaned runs' per-agent branches (integration branches are always kept); `--dry-run` shows what would go. Worktrees with uncommitted changes are never removed (they are listed instead). `seamlock_result` mentions it.
- **Tokens in run reports (`run.rs`):** each OpenCode agent's processed tokens (input, output, reasoning, cache) are summed from its turns and shown per agent and in total, with a note when the provider reports a cost of $0 (subscription or free plans).

## [0.4.35] - 2026-12-10

### Fixed
- **Provider stops are reported, not retried (`run.rs`, `mcp.rs`, `mrp.rs`):** an agent whose model provider refuses to continue (usage quota or credits exhausted, not logged in, model unavailable) now stops immediately instead of being re-prompted turn after turn, and the run report, the Merge-Readiness Pack and `seamlock_status` state which agents stopped and why, marking their work incomplete.
- **Appends to the same file merge after hand-offs (`seamlock-git`):** the verified insertion union now (a) also tries aligning a shared closing line (`}`, closing tag) into both inserted blocks, (b) keeps identical leading blocks once, and (c) merges criss-cross histories, where both sides absorbed the same finished peers, against the merge bases' common ancestor instead of git's virtual base (which can itself contain conflict markers). Replayed on a real failing integration, the hot `types.ts`/`styles.css` files now merge with every block exactly once.
- **CSS and other unparsed files (`regions.rs`):** a union must keep `{}`/`()`/`[]` balanced, so a block that lost its closing brace is never accepted.
- **No false constructor violations for dataclass subclasses (`seamlock-lang`):** a Python class with a base class and no own `__init__` no longer gets a constructor signature built from its own fields only.
- **Clearer results (`run.rs`, `mrp.rs`):** "Integration FAIL" now says which branches could not be merged and whether the suite passed on the rest; branches that still contain committed conflict markers are flagged and block READY TO MERGE.
- **No `.DS_Store` file-existence conflicts (`live.rs`):** OS metadata files are ignored.

### Changed
- **Model shown and pinned (`mcp.rs`):** `seamlock_run` warns when no model is pinned (an unpinned OpenCode default can be a free model with a usage limit), and reports say so instead of showing a blank model.

## [0.4.34] - 2026-12-10

### Fixed
- **Merge-Readiness Pack after peer hand-offs (`mrp.rs`):** when an agent merged a finished peer's work during the run, the report counted that work as the agent's own. Per-branch file and symbol counts are now the branch's own changes, contract dependencies between branches that already merged each other are no longer listed (they are reconciled), the rationale states dependencies instead of claiming an order (lean integration follows finish order), and the breaking count says when all breaks were reconciled.
- **No false duplicate-symbol notices after a hand-off (`live.rs`):** an agent no longer gets a duplicate-symbol warning for every symbol it received by merging a peer's finished work, directly or through another peer (one run sent 115 such notices in one batch). The finish gate is unchanged.
- **Ambient sessions in the same directory (`live.rs`):** two interactive sessions on the same checkout no longer warn each other about duplicate symbols or files "already created" by the other; they share one workspace. Contract-change notices between them still flow.

## [0.4.33] - 2026-12-10
- **Automatic Swarm Pickup & Confirmation Rule (`setup.rs`, `mcp.rs`):** `seamlock setup` now idempotently installs a 3-line marker-fenced instruction block into global agent config files (`~/.claude/CLAUDE.md`, `~/.config/opencode/AGENTS.md`, `~/.cursor/rules/seamlock.mdc`, `~/.codex/AGENTS.md`, `~/.gemini/GEMINI.md`) and MCP `initialize` `instructions`—guiding agents to automatically prefer `seamlock_run` for parallel swarms and explicitly confirm in their reply whenever Seamlock is active.

## [0.4.32] - 2026-12-10

### Changed
- Package metadata: the npm and PyPI homepage links now point to https://seamlock.io (repository and issue links still point to GitHub). No code changes.

## [0.4.31] - 2026-12-10
- **Auto-Link Nested Dependencies Into Every Worktree (`scratch.rs`, `run.rs`):** `link_deps` now CoW-clones `node_modules` and symlinks `.venv`/`venv` at both the repo root and 1-level subdirectories (e.g. `web/node_modules`, `frontend/node_modules`, `backend/.venv`) into every agent worktree and `_integration` worktree—eliminating missing-dependency `npm ci` hacks during gates and typechecks.
- **Inherit Configured Agent Model by Default (`main.rs`, `mcp.rs`, `run.rs`):** removed the stale `"opencode/qwen4-max-free"` default model in `seamlock mcp` so `seamlock_run` inherits the user's configured OpenCode/Claude model unless `--model` / `model` is explicitly passed.
- **Release Stale Region & Symbol Leases on Ambient Session Exit (`live.rs`):** `remove_ambient_agent` now releases `dir` symbol leases and clears `region_alerted` / `region_yields` so finished or timed-out sessions never emit stale region-conflict warnings on the main working tree.
- **Custom Run Names & Clean Cancellation (`mcp.rs`):** added optional `name` parameter to `seamlock_run` (e.g. `"verdant-v2"`), and updated `seamlock_cancel` to remove `pid` and write a `cancelled` marker so `seamlock_status` reports `cancelled` cleanly instead of wedging as `running`.

## [0.4.30] - 2026-12-09
- **Stable Live Watch Focus (`hub.rs`):** stopped `/watch` from flipping between an active `seamlock_run` swarm and an idle ambient daemon by giving active runs (fresh heartbeat + no `report.md`) strict priority and sorting by `events.jsonl` mtime rather than ambient heartbeat mtime.

## [0.4.29] - 2026-12-09
- **Auto-Follow Active MCP & CLI Runs in `/watch` (`hub.rs`):** `resolve_watch_dir` and `refresh_watch` now scan `.seamlock/mcp/<run_id>/<inner>`, `.seamlock/runs/<run_id>`, and the ambient daemon directory, automatically locking onto the newest active run (such as a `seamlock_run` swarm launched from OpenCode or Claude Code) instead of staying stuck on an empty ambient daemon log.

## [0.4.28] - 2026-12-09
- **Full-Screen `v0.3.2`-Style Live Watch Inside the New TUI (`hub.rs`, `live.rs`, `watch.rs`, `ambient.rs`):** Ambient Mode now logs live tool & prompt actions (`Edit`, `Write`, `Read`, `Bash`, `Grep`, `Prompt`) so Live Watch renders the exact `⎿  4s ago  Edit src/...` detail lines and edit counters under every active session, uses compact readable session names (`<repo>-<4chars>` instead of full UUIDs), and hides the hub activity log while on `/watch` so Live Watch uses the full terminal height while keeping `Esc` back and the bottom `/` slash prompt.

## [0.4.27] - 2026-12-09
- **Fix Stale Zombie Sessions in Ambient Live Watch (`setup.rs`, `live.rs`, `watch.rs`, `web.rs`, `ambient.rs`):** wired Claude Code's `SessionEnd` hook (`session_end` event) so closed sessions disconnect immediately, added automatic 15-minute idle eviction for crashed/force-killed ambient sessions in both the daemon and Live Watch (TUI + Web), reset `events.jsonl` on fresh daemon startup so historical sessions from previous days are never replayed, and rendered quiet ambient sessions as muted `○ idle` instead of spinning `✳ working`.

## [0.4.26] - 2026-12-09
- **Auto-Open Browser for Live Watch (`web.rs`):** `seamlock watch --web` (and `/watch web` in the TUI) now automatically opens the Live Watch web dashboard in your default browser on macOS, Linux, and Windows (unless `CI` or `SEAMLOCK_NO_BROWSER=1` is set).
- **Fix OpenCode 2.x Ambient Plugin Repo Resolution (`opencode_ambient_plugin.js`):** resolve the active repository from `event.directory`/`ctx.directory`/`dirname(filePath)` instead of relying solely on the OpenCode background server's `process.cwd()`, plus case-insensitive tool matching and `apply_patch` support so OpenCode edits always appear in local Live Watch.

## [0.4.25] - 2026-12-09
- **Unified `/update` for Core + External Plugin (`hub.rs`, `plugin.rs`):** running `/update` (or `seamlock update`) now also checks and updates the installed external plugin binary by SHA-256 checksum whenever signed in, with zero extra network calls for non-signed-in users.

## [0.4.24] - 2026-12-09
- **Cleaner TUI Slash Menu (`hub.rs`, `plugin.rs`):** deduplicated plugin slash autocomplete entries and passed `SEAMLOCK_TUI=1` so plugin output hints match the TUI slash syntax.

## [0.4.23] - 2026-12-09
- **Simultaneous Signed-In Setup & `/login` Command (`hub.rs`):** `/setup` (and the interactive editor picker) now automatically runs external plugin editor setup alongside local Seamlock setup when signed in (while non-signed-in users stay strictly on local Seamlock), and `/login` is surfaced in the `/` menu (private-beta gated).

## [0.4.22] - 2026-12-09
- **Fix Multi-Word Plugin Slash Dispatch (`hub.rs`):** fixed subcommand extraction in `execute_command` so multi-word plugin slash commands (e.g. `/teams init`) split cleanly into separate argv tokens instead of passing the full line as one argument.

## [0.4.21] - 2026-12-09
- **Full Plugin Command Routing in TUI (`hub.rs`):** when an external plugin is active and signed in, typing `/` immediately displays plugin commands alongside core commands, and all subcommands (both captured and interactive) route cleanly from the interactive TUI.

## [0.4.20] - 2026-12-09
- **Signed-In Header Indicator (`hub.rs`, `plugin.rs`):** when an external plugin is active and signed in, the `seamlock` TUI header displays a live `● <username> (<plan>)` status pill next to the version string.

## [0.4.19] - 2026-12-09
- **Interactive TUI Plugin Slash Commands (`hub.rs`, `plugin.rs`):** when an external plugin is installed and signed in, the `seamlock` TUI automatically surfaces its slash commands in the `/` autocomplete menu and routes output directly into the live activity log.

## [0.4.18] - 2026-12-08
- **External Plugin Dispatcher & README Refresh (`plugin.rs`, `README.md`):** added checksum-verified external plugin loading under `~/.seamlock/plugins/` (gated behind opt-in beta flag) and refreshed `README.md` for `v0.4.x` (interactive TUI hub, ambient mode, 16 MCP tools, 11 languages).

## [0.4.17] - 2026-12-08
- **Immediate Update Detection in `seamlock` TUI (`hub.rs`):** opening `seamlock` now always runs a non-blocking, registry-verified background update check immediately on startup (and refreshes every 1h for subcommands), lighting up the header badge (`↑ vX.Y.Z available (/update)`), the `Updates` row, and an activity log notification as soon as a verified downloadable release is live.

## [0.4.16] - 2026-12-08
- **Live MCP UP/DOWN Status (`mcp.rs`):** `seamlock mcp` now reports whether Seamlock is UP or DOWN (with repo name, daemon address, PID, and active session count) in `initialize` `instructions`, in `seamlock_status` (no args), and as a live `seamlock://status` MCP resource across all MCP clients.
- **Antigravity CLI (`agy`) Terminal Launch (`hub.rs`):** launches `agy` in a separate terminal window directly inside the selected repo when installed, falling back to Antigravity Desktop with a clear hint otherwise.

## [0.4.15] - 2026-12-08
- **Launch CLI Agents in a Separate Terminal Window (`hub.rs`):** picking Claude Code, OpenCode, Codex CLI, or Gemini CLI from `/repos` or `/open` now opens a new terminal window (Terminal.app / iTerm2 on macOS, Windows Terminal / cmd on Windows, WezTerm/Kitty/Alacritty/GNOME Terminal/Konsole/xterm on Linux) directly inside the selected repo so `seamlock` stays open for `/watch` or launching parallel agents (falling back to the current terminal on headless/SSH sessions).

## [0.4.14] - 2026-12-08
- **Interactive Repo Scanner & Agent Launcher (`/repos` + `/open` in `hub.rs`):** scans your machine for git repositories (active repo, previously used repos, current folder, and common dev roots), lets you pick a repo, and immediately prompts which coding agent/editor to launch in that repo — listing set-up agents first and auto-running setup if you pick an unconfigured one before starting Seamlock and opening Claude Code, OpenCode, Cursor, Antigravity, Codex, Windsurf, Gemini CLI, or VS Code.
- **Windows CRLF Fix & Claude MCP Overwrite (`live.rs`, `setup.rs`):** normalized CRLF line endings in `PreToolUse` span matching (fixing Windows CI and CRLF repos) and made `/setup claude` remove stale `seamlock` MCP entries before re-adding.

## [0.4.13] - 2026-12-08
- **Live Editor Status Indicator (`seamlock statusline` + Claude Code `statusLine`):** added `seamlock statusline` showing a compact live badge (`┃¦┃ seamlock ● on · N sessions` / `┃¦┃ seamlock ○ off`) and wired it automatically into Claude Code's `statusLine` (2s refresh) during `/setup claude` without overwriting custom user statuslines.

## [0.4.12] - 2026-12-08
- **Claude Code Hook Format & Instant `SessionStart` Presence (`setup.rs`, `live.rs`, `watch.rs`, `ambient.rs`):** fixed Claude Code ambient hooks to pass the full command string (`"<seamlock>" hook --auto --event <Event>`) instead of an unsupported `"args"` array, added `SessionStart` hook registration so opening Claude Code immediately appears in Live Watch (`session_join`), and added a 5-second daemon `heartbeat` so idle ambient daemons always show as live instead of `stopped?`.

## [0.4.11] - 2026-12-08
- **Registry-Verified Update Checks (`hub.rs` + `release.yml`):** `seamlock` now checks the exact registry that installed it (npm `latest` + `HEAD`-verifying both the meta-package and platform-binary tarballs; crates.io for Cargo; GitHub Releases for Homebrew/standalone) so users are only notified of an update once it is actually downloadable, and `publish-npm` waits for platform packages before publishing the top-level `seamlock` package.

## [0.4.10] - 2026-12-08
- **Seamless Auto-Restart After `/update` (`hub.rs`):** running `/update` from inside the interactive TUI now automatically re-execs into the newly installed `seamlock` binary instead of returning to the old in-memory process.

## [0.4.9] - 2026-12-08
- **Native In-CLI Live Watch (`hub.rs`):** selecting **Live Watch** or typing `/watch` now renders the live coordination dashboard directly inside the `seamlock` TUI (live 500 ms event updates, full-width responsive layout, `press Esc to go back`, zero port binding); `/watch web` remains available for the browser view.

## [0.4.8] - 2026-12-08
- **Auto-Free-Port Fallback for Live Watch (`web.rs`):** `seamlock watch --web` and `/watch` now automatically pick the next available local port if `127.0.0.1:4747` is already in use instead of failing with `Address already in use`.

## [0.4.7] - 2026-12-08
- **Interactive Claude Code-style TUI (`hub.rs` + `crossterm`):** running bare `seamlock` in a TTY opens a full-width, flicker-free live TUI styled in the `seamlock.io` palette with adaptive light/dark terminal contrast, dynamic resize across macOS/Linux/Windows, animated status refresh (80 ms ticks), arrow-key navigation, an interactive 8-editor setup picker (`Claude Code`, `OpenCode`, `Cursor`, `Antigravity`, `Codex`, `Windsurf`, `Gemini CLI`, `VS Code / Copilot`), and a live `/` slash-command autocomplete dropdown (`/up`, `/down`, `/watch`, `/setup [editor]`, `/editors`, `/status`, `/update`, `/help`, `/quit`). Non-TTY/piped invocations print standard `--help`.
- **Non-Blocking 24-Hour Update Notifier & `seamlock update`:** checks GitHub Releases in a background thread once every 24 hours (`~/.seamlock/update-check.json`, skipped on `hook`, `mcp`, non-TTY, `CI`, or `SEAMLOCK_NO_UPDATE_CHECK=1`), prints a 1-line `stderr` banner when a newer release exists, and adds `seamlock update` (`--check`) with automatic npm / Homebrew / Cargo / standalone installer detection.
- **Polish:** fixed `seamlock daemon status` active session count when `live.agents` is an array and wired `homepage = "https://seamlock.io"` across all 4 crates with zero Cargo manifest warnings.

## [0.4.0] - 2026-12-06
- **Ambient Interactive Mode (`seamlock daemon` + `seamlock setup --hooks`):** zero-repo-footprint background daemon under `~/.seamlock/daemons/<repo_key>/` keyed by canonical `git-common-dir`, dynamically registering standalone Claude Code, OpenCode 2.x, and Cursor sessions across worktrees with fail-open `UserPromptSubmit` + `PreToolUse` + `PostToolUse` hooks.
- **Personalized PageRank Turn-0 Task Briefing:** `RepoIndex::task_briefing` ranks the most relevant symbols, signatures, line spans, and caller counts for each ticket and injects a compact briefing before turn 1 (`--no-briefing` to opt out), plus live `UserPromptSubmit` briefing in Ambient Mode.
- **Span-Aware Write-Time `PreToolUse` Guardrail:** microsecond in-memory pre-write check for Claude Code, OpenCode 2.x (`execute.before`), and Cursor (`preToolUse`) that intercepts true write-time hazards (exclusive file leases, file-existence races, active region conflicts, and span-overlapping peer contract leases) with zero false alarms on disjoint same-file edits.
- **4 New Symbol-Bounded MCP Tools (12 → 16 tools):** `seamlock_brief`, `seamlock_read_symbol`, `seamlock_edit_symbol` (with tree-sitter syntax validation & rollback), and `seamlock_blast_radius`.
- **6 New Tree-Sitter Language Front-Ends (11 languages + 4 schemas):** added **Ruby**, **PHP**, **Java**, **C#**, **Kotlin**, and **Swift** alongside Python, TypeScript/JavaScript, Rust, Go, C/C++, SQL, Prisma, Protobuf, and OpenAPI.
- **Real `tsconfig.json` `paths` Resolution & `--merge-driver auto`:** JSONC comment-stripping alias resolver (`load_tsconfig_paths`) and automatic `mergiraf` detection when `--merge-driver auto` is passed.
- **Benchmarks (DeepSeek V4.1 Flash):** 6-agent polyglot full-stack sprint cut total tokens by **60%** (`15.45M` → `6.18M`), LLM steps by **38%** (`269` → `167`), wall time by **34%** (`16.4 min` → `10.9 min`), cost by **24%** (`$0.521` → `$0.395`), and serialisation by **95%** (`18.8%` → `1.0%`) at `30/30` pass and `0` conflicts; 12-agent CommonMark hit `652/652`, `0` conflicts, `100.0%` notice precision (`161/161`), and `552` steps (`37.17M` tokens, `0.54s` deliver latency).

## [0.3.6] - 2026-12-05
- **Batched `peer_check_gate` regressions:** checks all finished peers in one pass (with a single lazy `peers_only` scratch checkout), batch-merges every regressed peer into the agent's worktree, and sends one combined fix turn instead of breaking on the first regressed peer.
- **Read-only bystander fast-path in `auto_ack`:** agents that only read or grepped a symbol (zero written references in `own_uses`) still receive live `PostToolUse` notices while working, but acknowledge immediately at `Stop` instead of waiting for the producer to finish.
- **Pre-existing-only silence in `lean_handoff`:** when a hand-off breaks zero tests and every remaining failure is already a pre-existing base failure, `lean_handoff` stays silent even when `yielded` is true.
- **Impact (DeepSeek V4.1 Flash CommonMark):** reduced serialisation ratio from `7.9%` to `2.8%` (`3.4×` less blocked time), total tokens from `44.7M` to `35.3M` (`-21%`), coordination tokens from `20.5M` to `13.5M` (`-34%`), and wall time from `30.5 min` to `24.2 min` (`0` conflicts, `652/652`).

## [0.3.5] - 2026-12-05
- **Mechanical Peer-Hunk Survival Gate:** after an agent removes conflict markers from a peer merge, `finish_pending_merge` now verifies zero AST syntax errors, blocks silent `git checkout --ours` resolutions that discard a peer's changes, and verifies every AST symbol newly added by the peer survives in the resolved file (`peer_hunk_clobbered`).
- **Diff-Against-Base Polyglot Tier-2 Typecheck:** `seamlock run --type-check`, `seamlock merge --type-check`, and `seamlock typecheck --base <rev>` run native checkers (`tsc`, `ty`/`basedpyright`/`pyright`, `cargo check`, `go vet`) across root and polyglot subdirectories (`frontend/`, `backend/`, etc.) with 120 s timeouts, subtracting pre-existing baseline diagnostics via line-normalized multiset diffing and embedding results in `mrp.json` / `mrp.md`.
- **Incremental `RepoIndex` & Lock-Free Daemon Refresh:** `RepoIndex::upsert`, `remove`, and `apply_updates` update lookup tables in `O(symbols_in_file)` instead of rebuilding the entire index per file; `PostToolUse` and `Stop` now run worktree snapshotting, base revision indexing, footprint indexing, and pairwise `regions::after_edit_unlocked` checks outside `State`'s mutex.
- **First-Class File-Existence Leases & Finish-Gate Enforcement:** persistent `file_deleted_by` and `file_added_by` leases track deletions and new creations across both code and non-code files, delivering live notices and enforcing modify/delete and add/add conflicts at the finish gate (`file_existence_gate`).
- **Multi-Language Contract & Resolver Hardening:** fixed early `Read`/`Grep` subscription before the first edit; added cycle-safe bounded wildcard re-export traversal (`typst` Rust resolution dropped from 4+ min hang to ~1 s); added MRO inherited `self.method()` resolution; fixed C++ pointer/reference parameter types, Rust `&self`/`&mut self`/`pub` visibility, Go pointer receivers, positional-only parameter matching, executable (`100755`) file mode preservation in union merges, and strict `ready_to_merge` / `--into` gating on `seamlock merge`.
- **Verification & Benchmarks:** expanded bounded model checking (3-agent protocol BFS + exhaustive 4,096-topology 4-agent wait-graph deadlock check + 3-agent live git concurrency test) and completed a 21-run controlled ablation & baseline study on 12-agent CommonMark (`652/652`, `0` conflicts, `16.3 min`, `55.3M` tokens, `$0.41` list cost, `98.9%` notice precision).

## [0.3.4] - 2026-12-02
- **Windows npm package (`seamlock-windows-x64`):** renamed from `seamlock-win32-x64` so `npx seamlock` and `npm install -g seamlock` publish cleanly on Windows without triggering npm's unscoped `win32` spam filter.

## [0.3.3] - 2026-12-02
- **Native Windows support (`x86_64-pc-windows-msvc`):** `cmd /C` with `CommandExt::raw_arg`, `taskkill /T /F` process-tree cleanup, `DETACHED_PROCESS` MCP background workers, NTFS directory junctions (`mklink /J`) + `robocopy` for scratch checkouts, `USERPROFILE` / `where` / `\\?\` path normalization, prebuilt Windows `.zip` binaries on GitHub Releases, npm (`seamlock-win32-x64`), PyPI (`win_amd64` wheel), `cargo-binstall`, and PowerShell `install.ps1`.
- **Universal 8-client `seamlock setup`:** added auto-detection and one-command MCP registration for **OpenAI Codex CLI** (`~/.codex/config.toml`), **Windsurf** (`~/.codeium/windsurf/mcp_config.json`), **Gemini CLI** (`~/.gemini/settings.json`), and **VS Code / GitHub Copilot** (`.vscode/mcp.json`) alongside OpenCode, Claude Code, Cursor, and Antigravity.

## [0.3.2] - 2026-12-02
- **Multi-registry distribution:** automated publishing to **npm** (`npm install -g seamlock` / `npx seamlock`), **PyPI** (`uvx seamlock` / `pipx install seamlock`), **crates.io** (`cargo install seamlock-cli` / `cargo binstall seamlock-cli`), and **Homebrew** (`brew install lucas-rus/tap/seamlock`) from GitHub Releases.

## [0.3.1] - 2026-12-02
- **OpenCode 2.x shell hook mapping:** `opencode_plugin.js` now maps `shell` and `execute` to `"Bash"` so `PostToolUse` hooks, peer-branch-merge guards, and worktree guards fire reliably on OpenCode 2.x.
- **Worktree isolation guard:** detects and warns against cross-worktree inspection, peer/run log reading, and manual trial merges outside an agent's own worktree.
- **Compact region-conflict notices:** moved repeated boilerplate into the one-time coordination note and tightened `regions::render` quote windows (`QUOTE_LINES = 6`), cutting notice overhead across multi-agent runs.
- **Fixed `silent_wait` busy-loop livelock:** `Stop` now returns `"wait": true` only when it actually waited on a running teammate (`!waitable.is_empty()` and, for `producer_running`, all blockers are `Stale`), with a 2 s defense-in-depth sleep in `run.rs`.
- **Benchmarks (DeepSeek V4.1 Flash):** 12-agent CommonMark reached `652/652`, `0` conflicts in `20.0 min` (`34.0M` tokens, `$0.99` list cost); 6-agent polyglot full-stack reached `30/30`, `0` conflicts in `8.8 min` (`7.7M` tokens, `$0.40` list cost — `-34%` wall time and `-31%` tokens vs `0.3.0`).

## [0.3.0] - 2026-12-01
- **Renamed from Concord to Seamlock.** Updated the CLI binary (`seamlock`), Cargo crates (`seamlock-core`, `seamlock-git`, `seamlock-lang`, `seamlock-cli`), MCP tool names (`seamlock_*`), environment variables (`SEAMLOCK_*`), GitHub Action, plugin packaging, and Homebrew formula (`seamlock`).

## [0.2.4] - 2026-12-01
- **The lean gate sends an agent back only for failures it caused.** A failing acceptance check whose failing tests all failed on the base commit too (a teammate's feature not built yet) no longer costs a turn; the repair pass after integration reruns every check with everyone's code. Measured on four DeepSeek runs of 12-agent CommonMark: such turns cost 3.6–13.5M tokens per run and reduced the agent's failures only 5 times out of 35.
- **A check's leftover processes can no longer stall a run.** When a check's shell exits (or times out), every process it started is stopped, and reading its output has a deadline. Before, a script whose child kept running (here `npm exec next typegen`) held the output open and the gate waited for it for 40 minutes, past the check timeout.
- **Scratch checkouts get a real `node_modules`** (a copy-on-write clone on macOS, hard links on Linux: no extra space) instead of a symlink, which Next.js refuses or hangs on. Virtual environments stay links.
- **Union merges on older git:** `git merge-file --diff-algorithm` needs git 2.44 or later. On older git (Ubuntu 24.04 ships 2.43) every union merge used to fail silently, falling back to conflict markers; Seamlock now checks once, warns at the start of a run, and merges with git's default alignment. A usage error from git is no longer mistaken for a clean merge.
- **TAP test output** (`node --test`, `tap`, `prove`) is understood: failing tests are named (`not ok N - name`; TODO and SKIP are not failures).

## [0.2.3] - 2026-12-01
- **Waiting for a teammate costs nothing.** An OpenCode agent that may only finish after a teammate still working on code it depends on is held without a turn until the teammate finishes (up to 45 min), instead of being handed a turn every `--max-wait-secs` with nothing to do. In a 12-agent DeepSeek run, such turns cost about 23M tokens (agents spent 40–60 steps "waiting"). Waits never count toward the gate's block limit under this mode, so a long wait never ends in an agent being let through uncoordinated.
- **Agents don't merge each other's branches.** The coordination note tells agents never to merge, cherry-pick, rebase onto or check out a teammate's branch; if one does, Seamlock notices the command and explains why to undo it. In the same run one agent merged finished teammates' branches by hand and spent about 18M tokens on the duplicate definitions it created.

## [0.2.2] - 2026-11-30
- **No false contract holds from method calls on a name that shadows an import.** A call like `read.push(x)`, on a local list named like an imported function `read`, was checked against `read`'s signature ("missing required argument") and held the agent; a call now counts as a call of a symbol only when the symbol covers the whole call chain. Applies to every language front-end.
- **Checks outside an agent's worktree run beside the agents' worktrees** (`<run>/wt/.scratch/`) instead of the system's temporary folder, with the project's dependency folders (`node_modules`, `.venv`, `venv`) linked in from the repository or an agent's worktree. A check now finds its tools as it does for the agents; before, a JavaScript project whose `tsc` lived in a parent `node_modules` reported false regressions at hand-offs and the finish gate.
- **Integration takes a branch's own tree when it already holds every branch integrated before it** and merging it again would conflict (region coherence): its agent received, combined and checked those branches during the run, so the integration no longer re-resolves them differently. Recorded as `adopted` in the report.

## [0.2.1] - 2026-11-30
- **Branches are integrated in the order agents finished** (lean gate). Each finishing agent already holds the earlier finishers' code, so integrating in that order replays the merges the agents saw; integrating in dependency order could create conflicts that no agent ever had. Agents that never finished follow in dependency order.
- **Conflicts with a finished owner and conflicting hand-offs are merged with git's conflict markers**, and the agent is held until they are resolved. The hold names each file with its conflict count, which side is whose, and the other agent's ticket.
- **Hand-off turns say what came in** (a diffstat of the merged change) and where the agent's own acceptance check stands.
- **Lean contract resumes ask the gate first:** a finished agent whose contracts changed is resumed only if the gate would hold it, with the gate's reason.
- **Progress rule for contract conformance:** an agent held again with exactly the same contracts and problems after a turn is not held a third time; the contracts are accepted with a `contract_unresolved` warning and the merged code is checked by the finished-peer check and the repair pass. `non_conforming` events now record the problems.
- **Network outages no longer use up resume attempts:** when a turn ends because the provider's host cannot be resolved, the runner waits for the network to return (polling every 5 s, up to 30 min) without counting the attempt.
- Opt-in, off by default: `--fresh-repairs` (repair turns start a fresh session) and `--gate-variant` (experimental gate turn variants).
- Benchmark (12-agent CommonMark, n = 3 each): efficient Seamlock (`--regions --trim-outputs`) passed 652/652 with 0 conflicts in every run, in 20.6 min against 35.5 min for an AI integrator agent, with 36% fewer coordination tokens and 14% lower list-price cost.

## [0.2.0] - 2026-11-28
- **Lean gate is the default** in enforce mode (`--no-lean` turns it off; `--lean` is still accepted). A hand-off whose merge breaks none of the agent's acceptance-check tests (run before and after the merge) needs no agent turn; the check sends an agent back at most once; the repair pass after integration covers the rest.
- **`--trim-outputs`** (OpenCode agents): command and search outputs above 8,000 characters keep their head and tail in the context; the full output is saved to a file the agent can search. File reads, edits and fetched web pages are never trimmed.
- **Conflicting region hand-offs leave git's conflict markers** in the agent's worktree and hold it until they are resolved (as peer merge does), instead of asking it to reconcile with a version it cannot see.
- **Repair pass after integration** re-evaluates every ticket's check each round and resumes every still-failing ticket at once (was: the first four of the initial list).
- **Agents that exit without finishing are never waited for**; OpenCode agents get enough turns for every block the gate may give.
- **Bounded checks**: acceptance checks and test commands run with a timeout in their own process group (`SEAMLOCK_CHECK_TIMEOUT_SECS`, default 120 s), so a hanging test cannot stall a run.
- **`seamlock watch`**: each agent's latest action from its own stream, a Claude Code–style terminal view sized to the terminal with start, now and elapsed time, `--web` for a browser view with a live coordination graph, and following the newest run under a parent directory.

## [0.1.7] - 2026-11-25
- `seamlock setup --client antigravity` registers the MCP server in Antigravity's global `~/.gemini/config/mcp_config.json`; `auto` detects an Antigravity installation.

## [0.1.6] - 2026-11-25
- **C / C++ front-end** (`tree-sitter-cpp`): `.c`, `.h`, `.cc`, `.cpp`, `.cxx`, `.hh`, `.hpp`, `.hxx` with header prototypes, namespaces, class/out-of-line methods, `#include` bindings, and call-conformance checks.
- **Cross-language HTTP route contracts**: links FastAPI/Flask, Express/Hono/Fastify, and Next.js App Router handlers (`http.<METHOD>.<path>`) directly to frontend `fetch()` and `axios` calls.
- **Multi-wave milestone runner**: `seamlock run --milestones waves.json` chains parallel agent waves automatically.
- **Tier-2 type-check merge gate**: `seamlock merge --type-check` and `seamlock_smart_merge` (`type_check: true`).
- **Authenticated container daemon IPC**: `serve_with_auth` + `SEAMLOCK_AUTH_TOKEN`.
- **Formal protocol verification**: bounded exhaustive BFS model checker verifying Lease Exclusivity, Soundness, Duplicate-Symbol Safety, and Deadlock-Freedom.

## [0.1.5] — 2026-11-25
- Added one-command `seamlock setup` auto-configurator for OpenCode, Claude Code, and Cursor, plus `install.sh --setup`.
- Fixed single-line SQL `CREATE TABLE (...)` inline column extraction.

## [0.1.4] — 2026-11-25
- Added **Schema & API contracts** (SQL DDL, Prisma, Protobuf, OpenAPI/Swagger).
- Added conflict-aware task partitioner (`seamlock plan` CLI + `seamlock_plan` 12th MCP tool).
- Added `seamlock typecheck` auto-detecting `tsc`, `ty`/`basedpyright`/`pyright`, `cargo check`, and `go vet`.
- Added reusable GitHub Cross-PR CI Action (`action.yml`).

## [0.1.3] — 2026-11-25
- Added Rust & Go front-ends, TypeScript `@/` & `~/` root path-alias resolution, zero-config `--test-cmd` fallback, SASE Merge-Readiness Packs (`seamlock mrp`), `seamlock worktrees`, `seamlock merge`, and 11-tool MCP server.
- Achieved **652/652 (100.0%)** on 12-agent Python CommonMark and **48/48 (100.0%)** on a private 6-agent TypeScript dispatch app (and `Orchestrator + Seamlock`).

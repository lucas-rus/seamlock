use anyhow::{Context, Result, bail};
use clap::{CommandFactory, Parser, Subcommand};
use seamlock_cli::live::{self, Mode};
use seamlock_cli::mrp::{
    MergeReadinessPack, SmartMergeConfig, analyze_worktrees, build_mrp_for_run, render_mrp_markdown,
    render_smart_merge, render_worktrees, smart_merge,
};
use seamlock_cli::run::{self, RunConfig, RunReport, Task};
use seamlock_cli::{analyze_branches, report, simulate};
use seamlock_core::diff_symbols;
use seamlock_git::Repo;
use seamlock_lang::python;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Seamlock: contract-level coherence and smart merging for parallel AI coding agents.
#[derive(Parser)]
#[command(name = "seamlock", version, about, long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
// Parsed once per invocation: the size of the `Run` variant does not matter.
#[allow(clippy::large_enum_variant)]
enum Command {
    /// List symbol contracts and digests of source files or directories (Python, TS/JS, Rust, Go, C/C++).
    Symbols {
        files: Vec<PathBuf>,
        /// Also build a cross-file `RepoIndex` and resolve symbol `uses` edges.
        #[arg(long)]
        uses: bool,
        /// Repository root used to compute relative module paths (with `--uses`).
        #[arg(long)]
        root: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Classify symbol changes between two versions of a source file (contract vs body).
    Diff {
        before: PathBuf,
        after: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Analyse branches developed concurrently from a common base: contract
    /// dependencies, duplicate definitions, file/symbol overlaps, textual merges,
    /// and protocol simulation.
    Analyze {
        /// Common base revision of the branches.
        #[arg(long)]
        base: String,
        /// Branches (or any revisions) to analyse.
        #[arg(required = true)]
        branches: Vec<String>,
        /// Repository path.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Skip pairwise `git merge-tree` checks.
        #[arg(long)]
        no_textual: bool,
        /// Also replay the branches through the coherence protocol.
        #[arg(long)]
        notices: bool,
        #[arg(long)]
        json: bool,
    },
    /// Inspect all active `git worktree` checkouts in memory (including uncommitted
    /// edits) for cross-worktree contract violations, duplicate definitions, and
    /// textual overlaps.
    Worktrees {
        /// Common base revision (default: HEAD).
        #[arg(long, default_value = "HEAD")]
        base: String,
        /// Repository path.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Include clean worktrees with no changes relative to base.
        #[arg(long)]
        include_clean: bool,
        #[arg(long)]
        json: bool,
    },
    /// Contract-verified smart merge: order branches producer-first, resolve
    /// verified pure two-sided insertions, check post-merge AST call conformance,
    /// and optionally run tests with binary failure bisection.
    Merge {
        /// Base revision to start integration from.
        #[arg(long, default_value = "HEAD")]
        base: String,
        /// Branches to merge.
        #[arg(required = true)]
        branches: Vec<String>,
        /// Repository path.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Optional branch name to create or update when merge succeeds cleanly.
        #[arg(long)]
        into: Option<String>,
        /// Optional test command to verify integrated code (bisects culprit on failure).
        #[arg(long)]
        test_cmd: Option<String>,
        /// Optional structured merge driver executable (e.g. `mergiraf`).
        #[arg(long)]
        merge_driver: Option<String>,
        /// Run Tier-2 native type checker (tsc, pyright/ty, cargo check, go vet) on the merged tree.
        #[arg(long)]
        type_check: bool,
        #[arg(long)]
        json: bool,
    },
    /// Render or export the SASE Merge-Readiness Pack (MRP) of a Seamlock run directory.
    Mrp {
        /// Run directory containing `mrp.json` or `report.json`.
        dir: PathBuf,
        /// Repository path (used only if `mrp.json` must be reconstructed from `report.json`).
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Remove the agent worktrees of finished Seamlock runs to free disk space (reports and branches are kept).
    Clean {
        /// Repository whose `.seamlock` runs to clean.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Most recent runs to leave untouched.
        #[arg(long, default_value_t = 1)]
        keep: usize,
        /// Also delete the cleaned runs' per-agent branches (integration branches are kept).
        #[arg(long)]
        branches: bool,
        /// Only report what would be removed.
        #[arg(long)]
        dry_run: bool,
    },
    /// Partition a repository into conflict-aware parallel ticket clusters and shared hubs.
    Plan {
        /// Git revision to analyse (default: HEAD).
        #[arg(long, default_value = "HEAD")]
        rev: String,
        /// Maximum parallel clusters to suggest.
        #[arg(long, default_value_t = 6)]
        max_clusters: usize,
        /// Repository path.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Auto-detect and run the repository's Tier-2 native type checker (tsc, pyright/ty, cargo check, go vet).
    Typecheck {
        /// Directory to check.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Optional git base revision: report only newly introduced errors relative to `--base`.
        #[arg(long)]
        base: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Automatically connect Seamlock's MCP server to OpenCode, Claude Code, and Cursor.
    Setup {
        /// Target client: auto (default), opencode, claude, cursor, or antigravity.
        #[arg(long, default_value = "auto")]
        client: String,
        /// Optional default model passed to `seamlock mcp --model`.
        #[arg(long)]
        model: Option<String>,
        /// Write project-local config instead of user global config.
        #[arg(long)]
        project: bool,
        /// Also install fail-open ambient PreToolUse + PostToolUse hooks for standalone
        /// Claude Code and OpenCode sessions (zero files written inside repositories).
        #[arg(long)]
        hooks: bool,
        /// Opt in to adding a concise auto-swarm instruction to CLAUDE.md / AGENTS.md /
        /// Cursor rules so agents automatically use `seamlock_run` for parallel tasks.
        #[arg(long)]
        swarm_rule: bool,
    },
    /// List the save points of a project without git, or turn its history on or off.
    History {
        #[command(subcommand)]
        action: Option<HistoryAction>,
    },
    /// Save the project as it is now (projects whose history Seamlock keeps).
    Save {
        /// What to call this save.
        note: Vec<String>,
    },
    /// Bring files back to before the latest change, or to a save point from `seamlock history`.
    Undo {
        /// The id of a save point. Without it: the one before the latest change.
        to: Option<String>,
    },
    /// Put the work of a paired agent (`claude`) or of a run into your folder.
    Apply {
        /// The agent's name, or the id of the run.
        name: String,
    },
    /// Manage the ambient repo-scoped coordination daemon (`~/.seamlock/daemons/`).
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
    /// Check for new Seamlock releases and upgrade using your package manager.
    Update {
        /// Only check whether a newer release exists without upgrading.
        #[arg(long)]
        check: bool,
    },
    /// Pair any number of local AI agents (1, 2, 3, ...) sharing the same local
    /// Seamlock daemon (e.g. `seamlock pair claude opencode cursor`).
    Pair {
        /// One or more agents/editors to pair (claude, opencode, cursor, antigravity, codex, windsurf, gemini, vscode).
        #[arg(required = true, num_args = 1..)]
        agents: Vec<String>,
        /// Repository path (defaults to current directory).
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Open all agents in the shared repository directory instead of isolated worktrees.
        #[arg(long)]
        shared: bool,
        /// Optional prefix for worktree slot & branch names (e.g. `--prefix feat`).
        #[arg(long)]
        prefix: Option<String>,
        /// Create the worktrees and start the daemon without launching terminals/editors.
        #[arg(long)]
        no_launch: bool,
    },
    /// List active and idle paired worktrees for this repository (auto-prunes clean idle pairs).
    Pairs {
        /// Repository path (defaults to current directory).
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Unpair (remove) a paired worktree cleanly (refuses active/dirty/unmerged unless `--force`).
    Unpair {
        /// Paired worktree name (e.g. `claude`, `opencode`). Omit with `--all`.
        target: Option<String>,
        /// Unpair all eligible idle worktrees (or all with `--force`).
        #[arg(long)]
        all: bool,
        /// Force removal even if active, dirty, or unmerged.
        #[arg(long)]
        force: bool,
        /// Remove the worktree folder but keep its `seamlock/pair/*` git branch.
        #[arg(long)]
        keep_branch: bool,
        /// Repository path (defaults to current directory).
        #[arg(long, default_value = ".")]
        repo: PathBuf,
    },
    /// Send a live message to another local agent sharing this repository (`all` for broadcast).
    Say {
        /// Target agent/session name, or `all`.
        to: String,
        /// Message text to send.
        #[arg(required = true, num_args = 1..)]
        message: Vec<String>,
        /// Optional sender label (defaults to the current worktree folder name).
        #[arg(long)]
        from: Option<String>,
        /// Repository path (defaults to current directory).
        #[arg(long, default_value = ".")]
        repo: PathBuf,
    },
    /// Launch several AI coding agents in parallel worktrees, coordinate them
    /// live, integrate their work and run the tests.
    Run {
        /// JSON file with `[{"name": "...", "prompt": "..."}, ...]`.
        #[arg(long)]
        tasks: Option<PathBuf>,
        /// JSON file with sequential waves of parallel tasks: `[{"name": "wave-1", "tasks": [...]}, ...]`.
        #[arg(long)]
        milestones: Option<PathBuf>,
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        #[arg(long, default_value = "HEAD")]
        base: String,
        /// Model override (empty = inherit the agent CLI's configured default model).
        #[arg(long, default_value = "")]
        model: String,
        /// off (no hooks) | observe (log only) | enforce (notices + finish gate).
        #[arg(long, default_value = "enforce")]
        mode: Mode,
        /// Spending cap per agent session, in USD.
        #[arg(long, default_value_t = 1.0)]
        budget_usd: f64,
        /// Test command run in each worktree and on the integrated result.
        #[arg(long, default_value = "python3 -m unittest discover -s tests -t .")]
        test_cmd: String,
        /// Do not use `--test-cmd` as an automatic per-ticket Stop-gate check or
        /// post-merge repair target when tasks omit `check` (use when `--test-cmd`
        /// runs a hidden evaluation suite).
        #[arg(long)]
        no_fallback_check: bool,
        /// Tools the agents may use without asking (besides file edits).
        #[arg(long, default_values_t = ["Bash(python3 -m unittest *)".to_string(), "Bash(python3 -m pytest *)".to_string()])]
        allow: Vec<String>,
        /// Where runs are stored (default: `<repo>/.seamlock/runs`).
        #[arg(long)]
        out: Option<PathBuf>,
        /// How long a finishing agent may wait for producers it depends on.
        #[arg(long, default_value_t = 900)]
        max_wait_secs: u64,
        /// Finish gate also merges finished peers whose work conflicts textually,
        /// so the finishing agent resolves the conflict (enforce mode).
        #[arg(long)]
        peer_merge: bool,
        /// Disable the contract layer (no notices, no contract gate, no resumes).
        #[arg(long)]
        no_contracts: bool,
        /// Region coherence (enforce mode): textual overlaps between agents are
        /// detected after every edit; overlapping edits are moved or handed off,
        /// and verified pure two-sided insertions are combined automatically.
        #[arg(long)]
        regions: bool,
        /// Baseline B3: exclusive whole-file leases (first writer locks the file).
        #[arg(long)]
        file_leases: bool,
        /// Baseline B4: Clash/Grove passive textual overlap warnings.
        #[arg(long)]
        overlap_warnings: bool,
        /// Ablation A1: treat every body change as a breaking contract change.
        #[arg(long)]
        all_contracts: bool,
        /// Ablation A2: suppress live PostToolUse notice delivery (gate only).
        #[arg(long)]
        no_notices: bool,
        /// Ablation A4: skip finish-gate blocking on Stop (notices only).
        #[arg(long)]
        no_gate: bool,
        /// Debounce window (milliseconds) before publishing contract changes.
        #[arg(long, default_value_t = 0)]
        publish_debounce_ms: u64,
        /// Optional interval (seconds) for continuous background speculative integration.
        #[arg(long)]
        speculative_secs: Option<u64>,
        /// Before an agent may finish, test its work merged with the finished
        /// agents' work (with --test-cmd) and block on tests that fail
        /// together but pass alone (with O(log k) peer bisection).
        #[arg(long)]
        fails_together: bool,
        /// Run Tier-2 diff-against-base native type checking (`tsc`, `ty`/`pyright`,
        /// `cargo check`, `go vet`) at the finish gate and in the Merge-Readiness Pack.
        #[arg(long)]
        type_check: bool,
        /// Disable automatic PageRank task pre-briefing injected into each
        /// agent's initial prompt.
        #[arg(long)]
        no_briefing: bool,
        /// Turn off the lean gate (on by default in enforce mode). The lean
        /// gate verifies hand-offs with the agent's acceptance check instead of
        /// an agent turn, and the check sends an agent back at most once; the
        /// repair pass after integration covers what is left.
        #[arg(long, conflicts_with = "lean")]
        no_lean: bool,
        /// Lean gate: the default since 0.2.0; kept so older scripts work.
        #[arg(long, hide = true)]
        lean: bool,
        /// Trim large outputs of commands and searches (OpenCode
        /// agents) to keep the agents' context small: the head and tail stay,
        /// the full output is saved to a file the agent can search.
        #[arg(long)]
        trim_outputs: bool,
        /// Repair-pass turns start a new session with the ticket and the
        /// failing tests, instead of resuming the agent's whole conversation.
        #[arg(long)]
        fresh_repairs: bool,
        /// OpenCode model variant for gate turns and repairs (e.g. `none` or
        /// `low` reasoning effort); the agents' main work keeps `--model`.
        #[arg(long)]
        gate_variant: Option<String>,
        /// Structured merge driver for merges and conflict checks, e.g. `mergiraf`.
        #[arg(long)]
        merge_driver: Option<String>,
        /// Rounds of resuming agents that became stale after finishing.
        #[arg(long, default_value_t = 2)]
        resume_rounds: u32,
        /// Claude Code executable.
        #[arg(long, default_value = "claude")]
        claude: String,
        /// Coding agent that runs the tasks: claude (Claude Code) or opencode.
        #[arg(long, value_enum, default_value = "claude")]
        agent_cli: run::AgentCli,
        /// OpenCode executable (with --agent-cli opencode).
        #[arg(long, default_value = "opencode")]
        opencode: String,
    },
    /// Serve Seamlock as an MCP server on stdin/stdout.
    Mcp {
        /// Coding agent for the team: opencode or claude.
        #[arg(long, default_value = "opencode")]
        agent_cli: String,
        /// Default model for the team's agents (empty = inherit the agent CLI's configured default model).
        #[arg(long, default_value = "")]
        model: String,
    },
    /// Live view of a coordinated run: each agent's state and latest action,
    /// and the coordination between agents. Given a parent directory, follows
    /// the newest run below it.
    Watch {
        /// A run directory, or a parent of runs (e.g. `.seamlock/runs`).
        dir: PathBuf,
        /// Print one frame and exit.
        #[arg(long)]
        once: bool,
        #[arg(long, default_value_t = 1000)]
        interval_ms: u64,
        /// Serve the live view in a browser (graph, agent cards, feed).
        #[arg(long)]
        web: bool,
        /// Port for `--web` (127.0.0.1 only).
        #[arg(long, default_value_t = 4747)]
        port: u16,
    },
    /// Hook entry point (configured by `seamlock run` or `seamlock setup --hooks`).
    Hook {
        /// Explicit daemon address (`127.0.0.1:<port>`). Omit with `--auto` for ambient mode.
        #[arg(long)]
        addr: Option<String>,
        /// Explicit agent name. Derived from `session_id` in `--auto` ambient mode.
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        event: String,
        /// Ambient mode: auto-discover (and lazily start) the repo's background daemon.
        #[arg(long)]
        auto: bool,
    },
    /// Compact status badge for editor status bars (e.g. Claude Code statusLine).
    #[command(hide = true)]
    Statusline,
    /// The help comes from the plugin, so `--help` is passed through to it.
    #[command(hide = true, disable_help_flag = true)]
    Teams {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

#[derive(Subcommand)]
enum HistoryAction {
    /// Keep a history of this project, on this computer only.
    On {
        /// Don't ask.
        #[arg(long, short)]
        yes: bool,
    },
    /// Delete the history. The project's files stay.
    Off {
        /// Don't ask.
        #[arg(long, short)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum DaemonAction {
    /// Start (or reuse) the background ambient daemon for a Git repository.
    Start {
        #[arg(long, default_value = ".")]
        repo: PathBuf,
    },
    /// Show ambient daemon status, active interactive sessions, and live leases.
    Status {
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Stop the background ambient daemon for a Git repository.
    Stop {
        #[arg(long, default_value = ".")]
        repo: PathBuf,
    },
    /// Run the ambient daemon in the foreground (internal entrypoint spawned by `start` / `hook --auto`).
    #[command(hide = true)]
    Serve {
        #[arg(long, default_value = ".")]
        repo: PathBuf,
    },
}

/// Index a file with the front-end for its extension; unknown extensions fall
/// back to Python (preserving legacy tempfile behaviour in CLI `diff`).
fn index_any(path: &str, src: &str) -> Result<seamlock_lang::FileIndex, seamlock_lang::LangError> {
    seamlock_lang::index_file(path, src).unwrap_or_else(|| python::index_file(path, src))
}

fn expand_paths(inputs: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for p in inputs {
        if p.is_dir() {
            collect_dir(p, &mut out);
        } else {
            out.push(p.clone());
        }
    }
    out
}

fn collect_dir(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|x| x.path())).collect();
    entries.sort();
    for p in entries {
        let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if name.starts_with('.') || matches!(name, "node_modules" | "target" | "vendor" | "__pycache__") {
            continue;
        }
        if p.is_dir() {
            collect_dir(&p, out);
        } else if seamlock_lang::is_supported_path(&p.to_string_lossy()) {
            out.push(p);
        }
    }
}

fn main() -> Result<()> {
    // Windows defaults the main thread to a 1 MiB stack, which debug builds of
    // clap + the large `Command` dispatch can overflow; run on an 8 MiB stack.
    let handle = std::thread::Builder::new()
        .name("seamlock-main".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(run_main)?;
    match handle.join() {
        Ok(res) => res,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

fn run_main() -> Result<()> {
    let Some(cmd) = Cli::parse().command else {
        if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
            let help = Cli::command().render_help().to_string();
            return seamlock_cli::hub::run_hub(&help);
        }
        Cli::command().print_help()?;
        println!();
        return Ok(());
    };
    if !matches!(
        cmd,
        Command::Hook { .. }
            | Command::Mcp { .. }
            | Command::Update { .. }
            | Command::Statusline
            | Command::Teams { .. }
    ) {
        seamlock_cli::hub::maybe_print_update_notice();
    }
    match cmd {
        Command::Symbols {
            files,
            uses,
            root,
            json,
        } => {
            let base_root = root.or_else(|| (files.len() == 1 && files[0].is_dir()).then(|| files[0].clone()));
            let mut all = Vec::new();
            for f in expand_paths(&files) {
                let src = std::fs::read_to_string(&f).with_context(|| format!("reading {}", f.display()))?;
                let rel_path = match &base_root {
                    Some(r) => f.strip_prefix(r).unwrap_or(&f).to_string_lossy().replace('\\', "/"),
                    None => f.to_string_lossy().replace('\\', "/"),
                };
                let idx = index_any(&rel_path, &src)?;
                if !uses && !json {
                    print!("{}", report::symbols(&idx.path, &idx.symbols));
                }
                all.push(idx);
            }
            if uses {
                let repo_idx = seamlock_lang::RepoIndex::new(all);
                let all_syms: std::collections::BTreeSet<_> = repo_idx.symbols().map(|s| s.id.clone()).collect();
                let all_files: std::collections::BTreeSet<_> = repo_idx.files().map(|f| f.path.clone()).collect();
                let resolved = repo_idx.uses_from(&all_syms, &all_files);
                if json {
                    let syms: Vec<_> = repo_idx.symbols().cloned().collect();
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "symbols": syms,
                            "uses": resolved,
                        }))?
                    );
                } else {
                    for (target, sites) in &resolved {
                        println!("{target} ({} uses):", sites.len());
                        for site in sites {
                            let tag = if site.call.is_some() { "call" } else { "ref " };
                            println!("  [{tag}] {}:{} ({}) {}", site.path, site.line, site.from, site.text);
                        }
                    }
                }
            } else if json {
                println!("{}", serde_json::to_string_pretty(&all)?);
            }
        }
        Command::Diff { before, after, json } => {
            let path = after.to_string_lossy().into_owned();
            let b = index_any(&path, &std::fs::read_to_string(&before)?)?;
            let a = index_any(&path, &std::fs::read_to_string(&after)?)?;
            let changes = diff_symbols(&b.symbols, &a.symbols);
            if json {
                println!("{}", serde_json::to_string_pretty(&changes)?);
            } else if changes.is_empty() {
                println!("no symbol changes");
            } else {
                for c in &changes {
                    let tag = if c.is_contract_change() { "CONTRACT" } else { "body    " };
                    println!("{tag} {:?} {}", c.kind, c.symbol);
                    if c.is_contract_change() {
                        println!(
                            "         before: {}\n         after : {}",
                            c.before.as_ref().map(|x| x.display.as_str()).unwrap_or("-"),
                            c.after.as_ref().map(|x| x.display.as_str()).unwrap_or("(removed)")
                        );
                    }
                }
            }
        }
        Command::Analyze {
            base,
            branches,
            repo,
            no_textual,
            notices,
            json,
        } => {
            if branches.len() < 2 && !notices {
                bail!("give at least two branches to compare");
            }
            let repo = Repo::open(&repo)?;
            let analysis = analyze_branches(&repo, &base, &branches, !no_textual)?;
            let sim = notices.then(|| simulate(&analysis.branches));
            if json {
                let v = serde_json::json!({ "analysis": analysis, "simulation": sim });
                println!("{}", serde_json::to_string_pretty(&v)?);
            } else {
                print!("{}", report::analysis(&analysis, sim.as_ref()));
            }
        }
        Command::Worktrees {
            base,
            repo,
            include_clean,
            json,
        } => {
            let repo = Repo::open(&repo)?;
            let res = analyze_worktrees(&repo, &base, include_clean)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                print!("{}", render_worktrees(&res));
            }
        }
        Command::Merge {
            base,
            branches,
            repo,
            into,
            test_cmd,
            merge_driver,
            type_check,
            json,
        } => {
            let res = smart_merge(&SmartMergeConfig {
                repo,
                base,
                branches,
                into_branch: into,
                test_cmd,
                merge_driver,
                type_check,
            })?;
            let tc_ok = res.type_check.as_ref().is_none_or(|t| !t.available || t.ok);
            let clean = res.conflicts.is_empty()
                && res.post_merge_violations.is_empty()
                && res.tests_passed.unwrap_or(true)
                && tc_ok;
            if json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                print!("{}", render_smart_merge(&res));
            }
            if !clean {
                std::process::exit(1);
            }
        }
        Command::Clean {
            repo,
            keep,
            branches,
            dry_run,
        } => {
            let root = seamlock_git::Repo::open(&repo)?.root().to_path_buf();
            println!("{}", seamlock_cli::mcp::clean(&root, keep, branches, dry_run)?);
        }
        Command::Mrp { dir, repo, json } => {
            let mrp_path = dir.join("mrp.json");
            let mrp: MergeReadinessPack = if mrp_path.exists() {
                serde_json::from_str(&std::fs::read_to_string(&mrp_path)?)?
            } else {
                let rep_val: serde_json::Value =
                    serde_json::from_str(&std::fs::read_to_string(dir.join("report.json"))?)?;
                let run_id = rep_val.get("run_id").and_then(|v| v.as_str()).unwrap_or("").to_owned();
                let r_repo = Repo::open(&repo)?;
                let ic = r_repo.rev_parse(&format!("seamlock/{run_id}/integration")).ok();
                // Reconstruct a minimal RunReport view if only report.json exists.
                let report_typed: RunReport = reconstruct_report(&rep_val, &dir);
                build_mrp_for_run(&r_repo, &report_typed, ic, None, None)
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&mrp)?);
            } else {
                print!("{}", render_mrp_markdown(&mrp));
            }
        }
        Command::Run {
            tasks,
            milestones,
            repo,
            base,
            model,
            mode,
            budget_usd,
            test_cmd,
            no_fallback_check,
            allow,
            out,
            max_wait_secs,
            peer_merge,
            no_contracts,
            regions,
            file_leases,
            overlap_warnings,
            all_contracts,
            no_notices,
            no_gate,
            publish_debounce_ms,
            speculative_secs,
            fails_together,
            type_check,
            no_briefing,
            no_lean,
            lean: _,
            trim_outputs,
            fresh_repairs,
            gate_variant,
            merge_driver,
            resume_rounds,
            claude,
            agent_cli,
            opencode,
        } => {
            #[derive(serde::Deserialize)]
            struct MilestoneWave {
                name: String,
                tasks: Vec<Task>,
                #[serde(default)]
                test_cmd: Option<String>,
            }
            seamlock_cli::history::ensure(&repo)?;
            seamlock_cli::history::save_before(&repo, "Before the AIs started")?;
            let repo_root = Repo::open(&repo)?.root().to_path_buf();
            let base_out = out.unwrap_or_else(|| repo_root.join(".seamlock").join("runs"));
            let seamlock_exe = std::env::current_exe()?;
            let waves: Vec<MilestoneWave> = match (tasks, milestones) {
                (Some(tpath), None) => vec![MilestoneWave {
                    name: String::new(),
                    tasks: serde_json::from_str(&std::fs::read_to_string(&tpath)?)?,
                    test_cmd: None,
                }],
                (None, Some(mpath)) => serde_json::from_str(&std::fs::read_to_string(&mpath)?)?,
                (Some(_), Some(_)) => bail!("pass either --tasks or --milestones, not both"),
                (None, None) => bail!("pass --tasks <file.json> or --milestones <file.json>"),
            };
            let mut cur_base = base;
            let n_waves = waves.len();
            for (idx, wave) in waves.into_iter().enumerate() {
                let wave_out = if wave.name.is_empty() {
                    base_out.clone()
                } else {
                    base_out.join(format!("{:02}-{}", idx + 1, wave.name))
                };
                if !wave.name.is_empty() {
                    eprintln!("=== Milestone wave {}: {} (base: {}) ===", idx + 1, wave.name, cur_base);
                }
                let cfg = RunConfig {
                    out_dir: wave_out,
                    repo: repo_root.clone(),
                    base: cur_base.clone(),
                    tasks: wave.tasks,
                    model: model.clone(),
                    mode,
                    budget_usd,
                    test_cmd: wave.test_cmd.unwrap_or_else(|| test_cmd.clone()),
                    no_fallback_check,
                    allowed_tools: allow.clone(),
                    max_wait: Duration::from_secs(max_wait_secs),
                    peer_merge,
                    contracts: !no_contracts,
                    regions,
                    file_leases,
                    overlap_warnings,
                    all_contracts,
                    deliver_notices: !no_notices,
                    enforce_gate: !no_gate,
                    publish_debounce: Duration::from_millis(publish_debounce_ms),
                    speculative_secs,
                    fails_together,
                    type_check,
                    no_briefing,
                    lean: !no_lean,
                    trim_outputs,
                    fresh_repairs,
                    gate_variant: gate_variant.clone(),
                    merge_driver: merge_driver.clone(),
                    resume_rounds,
                    claude: claude.clone(),
                    agent_cli,
                    opencode: opencode.clone(),
                    seamlock_exe: seamlock_exe.clone(),
                };
                let r = run::run(&cfg)?;
                print!("{}", run::render(&r));
                eprintln!("run directory: {}", r.run_dir.display());
                // Conflicts end a multi-wave run (the next wave would build on
                // a broken integration), but the last (or only) wave's
                // conflicts are a result, reported, not a failure of the run.
                if !r.integration.conflicts.is_empty() && idx + 1 < n_waves {
                    bail!(
                        "wave {} ended with {} merge conflict(s); stopping before next wave",
                        idx + 1,
                        r.integration.conflicts.len()
                    );
                }
                cur_base = format!("seamlock/{}/integration", r.run_id);
                if idx + 1 == n_waves {
                    let merged = r.integration.conflicts.is_empty();
                    seamlock_cli::history::finish_run(&repo_root, &r.run_id, merged, r.integration.tests_passed)?;
                }
            }
        }
        Command::Mcp { agent_cli, model } => {
            seamlock_cli::mcp::serve(seamlock_cli::mcp::McpConfig {
                agent_cli,
                model,
                seamlock_exe: std::env::current_exe()?,
            })?;
        }
        Command::Plan {
            rev,
            max_clusters,
            repo,
            json,
        } => {
            let repo = Repo::open(&repo)?;
            let plan = seamlock_cli::plan::build_plan(&repo, &rev, max_clusters)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&plan)?);
            } else {
                print!("{}", seamlock_cli::plan::render_plan(&plan));
            }
        }
        Command::Typecheck { repo, base, json } => {
            let res_opt = match base {
                Some(rev) => {
                    let r = Repo::open(&repo)?;
                    let base_sha = r.rev_parse(&rev)?;
                    seamlock_cli::typecheck::run_type_check_diff(&r, &base_sha, &repo)
                }
                None => seamlock_cli::typecheck::run_type_check(&repo),
            };
            match res_opt {
                Some(res) => {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&res)?);
                    } else if !res.available {
                        println!("{} not found on PATH; skipping Tier-2 type check.", res.tool);
                    } else if res.ok && res.preexisting_count > 0 {
                        println!(
                            "{} passed (0 new errors; {} pre-existing on base).",
                            res.tool, res.preexisting_count
                        );
                    } else if res.ok {
                        println!("{} passed (0 errors).", res.tool);
                    } else {
                        for d in &res.diagnostics {
                            println!("{d}");
                        }
                        std::process::exit(1);
                    }
                }
                None => {
                    if json {
                        println!("null");
                    } else {
                        println!("No native type checker detected.");
                    }
                }
            }
        }
        Command::Setup {
            client,
            model,
            project,
            hooks,
            swarm_rule,
        } => {
            let target = client.parse()?;
            let actions = seamlock_cli::setup::run_setup(&seamlock_cli::setup::SetupOptions {
                client: target,
                model,
                project_local: project,
                install_hooks: hooks,
                install_swarm_rule: swarm_rule,
                seamlock_exe: std::env::current_exe()?,
            })?;
            for a in actions {
                println!("{a}");
            }
        }
        Command::History { action } => {
            let here = std::env::current_dir()?;
            match action {
                None => seamlock_cli::history::cmd_list(&here)?,
                Some(HistoryAction::On { yes }) => seamlock_cli::history::cmd_on(&here, yes)?,
                Some(HistoryAction::Off { yes }) => seamlock_cli::history::cmd_off(&here, yes)?,
            }
        }
        Command::Save { note } => seamlock_cli::history::cmd_save(&std::env::current_dir()?, &note.join(" "))?,
        Command::Undo { to } => seamlock_cli::history::cmd_undo(&std::env::current_dir()?, to.as_deref())?,
        Command::Apply { name } => {
            let done = seamlock_cli::history::apply(&std::env::current_dir()?, &name)?;
            seamlock_cli::history::print_applied(&done, &name);
        }
        Command::Daemon { action } => match action {
            DaemonAction::Start { repo } => {
                seamlock_cli::history::ensure(&repo)?;
                let exe = std::env::current_exe()?;
                let info = seamlock_cli::ambient::start_daemon(&repo, &exe)?;
                println!(
                    "Seamlock ambient daemon running for {} at {} (pid {})",
                    info.repo_root, info.addr, info.pid
                );
            }
            DaemonAction::Status { repo, json } => {
                let st = seamlock_cli::ambient::status_daemon(&repo)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&st)?);
                } else if st.get("running").and_then(|v| v.as_bool()).unwrap_or(false) {
                    let addr = st.pointer("/daemon/addr").and_then(|v| v.as_str()).unwrap_or("?");
                    let pid = st.pointer("/daemon/pid").and_then(|v| v.as_u64()).unwrap_or(0);
                    let root = st.pointer("/daemon/repo_root").and_then(|v| v.as_str()).unwrap_or("?");
                    let agents = st
                        .pointer("/live/agents")
                        .and_then(|v| {
                            v.as_array()
                                .map(Vec::len)
                                .or_else(|| v.as_object().map(serde_json::Map::len))
                        })
                        .unwrap_or(0);
                    println!("running  pid={pid}  addr={addr}  sessions={agents}  repo={root}");
                } else {
                    println!("stopped  repo={}", repo.display());
                }
            }
            DaemonAction::Stop { repo } => {
                if seamlock_cli::ambient::stop_daemon(&repo)? {
                    println!("Stopped Seamlock ambient daemon for {}", repo.display());
                } else {
                    println!("No running Seamlock ambient daemon for {}", repo.display());
                }
            }
            DaemonAction::Serve { repo } => {
                seamlock_cli::ambient::serve_daemon(&repo)?;
            }
        },
        Command::Update { check } => {
            seamlock_cli::hub::run_update(check)?;
        }
        Command::Pair {
            agents,
            repo,
            shared,
            prefix,
            no_launch,
        } => {
            let mut targets = Vec::new();
            for raw in agents {
                let t: seamlock_cli::setup::ClientTarget = raw.parse()?;
                if t == seamlock_cli::setup::ClientTarget::All {
                    anyhow::bail!("pick concrete agents/editors (e.g. `seamlock pair claude opencode cursor`)");
                }
                targets.push(t);
            }
            seamlock_cli::history::ensure(&repo)?;
            let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("seamlock"));
            let opts = seamlock_cli::hub::PairOptions {
                mode: if shared {
                    seamlock_cli::hub::PairMode::SharedDirectory
                } else {
                    seamlock_cli::hub::PairMode::IsolatedWorktrees
                },
                no_launch,
                prefix,
            };
            let lines = seamlock_cli::hub::pair_local_agents_with_options(&repo, &exe, &targets, &opts)?;
            for line in lines {
                println!("{line}");
            }
        }
        Command::Pairs { repo, json } => {
            let pruned = seamlock_cli::ambient::auto_prune_idle_pairs(&repo, 1800);
            let pairs = seamlock_cli::ambient::list_pair_worktrees(&repo)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "pairs": pairs,
                        "auto_pruned": pruned,
                    }))?
                );
            } else {
                for note in &pruned {
                    println!("(auto-cleaned) {note}");
                }
                if pairs.is_empty() {
                    println!("No paired worktrees in this repo. Run `seamlock pair claude opencode` to start.");
                } else {
                    println!("{:<18} {:<10} {:<24} {:<18} INTENT", "NAME", "STATE", "BRANCH", "WORK");
                    for p in &pairs {
                        let work = match (p.commits_ahead, p.dirty_files) {
                            (0, 0) => "clean".to_owned(),
                            (c, 0) => format!("{c} commit(s)"),
                            (0, d) => format!("{d} uncommitted"),
                            (c, d) => format!("{c}c · {d} dirty"),
                        };
                        let intent = p.intent.as_deref().unwrap_or("-");
                        println!(
                            "{:<18} {:<10} {:<24} {:<18} {}",
                            p.slot,
                            p.state_label(),
                            p.branch,
                            work,
                            intent
                        );
                    }
                }
            }
        }
        Command::Unpair {
            target,
            all,
            force,
            keep_branch,
            repo,
        } => {
            if all {
                let pairs = seamlock_cli::ambient::list_pair_worktrees(&repo)?;
                if pairs.is_empty() {
                    println!("No paired worktrees to unpair.");
                } else {
                    for p in pairs {
                        match seamlock_cli::ambient::unpair_worktree(&repo, &p.slot, force, keep_branch) {
                            Ok(msg) => println!("✓ {msg}"),
                            Err(e) => println!("• skipped `{}`: {e}", p.slot),
                        }
                    }
                }
            } else {
                let name = target
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| anyhow::anyhow!("specify a pair name (e.g. `seamlock unpair claude`) or `--all`"))?;
                let msg = seamlock_cli::ambient::unpair_worktree(&repo, name, force, keep_branch)?;
                println!("✓ {msg}");
            }
        }
        Command::Say {
            to,
            message,
            from,
            repo,
        } => {
            let text = message.join(" ");
            let sender = from.unwrap_or_else(|| {
                std::fs::canonicalize(&repo)
                    .ok()
                    .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                    .unwrap_or_else(|| "local".into())
            });
            let res = seamlock_cli::ambient::daemon_event(
                &repo,
                &sender,
                "Say",
                &serde_json::json!({ "to": to, "message": text }),
            )?;
            let delivered = res["delivered_to"]
                .as_array()
                .map(|a| a.iter().filter_map(serde_json::Value::as_str).collect::<Vec<_>>())
                .unwrap_or_default();
            if delivered.is_empty() {
                println!(
                    "✓ queued message #{} for `{to}` (no active recipient sessions yet)",
                    res["id"]
                );
            } else {
                println!(
                    "✓ sent message #{} to {} (delivered to: {})",
                    res["id"],
                    to,
                    delivered.join(", ")
                );
            }
        }
        Command::Watch {
            dir,
            once,
            interval_ms,
            web,
            port,
        } => {
            if web {
                seamlock_cli::web::serve(&dir, port, Duration::from_millis(interval_ms))?;
            } else {
                seamlock_cli::watch::watch(&dir, once, Duration::from_millis(interval_ms))?;
            }
        }
        Command::Hook {
            addr,
            agent,
            event,
            auto,
        } => {
            if auto || addr.is_none() {
                std::process::exit(seamlock_cli::ambient::auto_hook_client(&event, agent.as_deref()));
            }
            let addr = addr.unwrap_or_default();
            let agent = agent.unwrap_or_else(|| "agent".into());
            std::process::exit(live::hook_client(&addr, &agent, &event));
        }
        Command::Statusline => {
            let line = seamlock_cli::ambient::render_statusline();
            if !line.is_empty() {
                println!("{line}");
            }
        }
        Command::Teams { args } => {
            std::process::exit(seamlock_cli::plugin::run_teams(&args)?);
        }
    }
    Ok(())
}

fn reconstruct_report(v: &serde_json::Value, dir: &Path) -> RunReport {
    if let Ok(mut r) = serde_json::from_value::<RunReport>(v.clone()) {
        r.run_dir = dir.to_path_buf();
        return r;
    }
    let mode = v
        .get("mode")
        .and_then(|m| m.as_str())
        .and_then(|m| m.parse().ok())
        .unwrap_or(Mode::Enforce);
    RunReport {
        run_id: v.get("run_id").and_then(|x| x.as_str()).unwrap_or("").to_owned(),
        mode,
        model: v.get("model").and_then(|x| x.as_str()).unwrap_or("").to_owned(),
        base: v.get("base").and_then(|x| x.as_str()).unwrap_or("").to_owned(),
        agents: Vec::new(),
        integration: run::Integration {
            order: v
                .pointer("/integration/order")
                .and_then(|x| x.as_array())
                .map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_owned)).collect())
                .unwrap_or_default(),
            conflicts: Default::default(),
            unions: Default::default(),
            adopted: Default::default(),
            absorbed: Default::default(),
            tests_passed: v
                .pointer("/integration/tests_passed")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
            suite_passed: None,
            ticket_checks: Default::default(),
            tests_output_tail: v
                .pointer("/integration/tests_output_tail")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_owned(),
            bisected_culprit: None,
        },
        total_cost_usd: v.get("total_cost_usd").and_then(|x| x.as_f64()).unwrap_or(0.0),
        wall_seconds: v.get("wall_seconds").and_then(|x| x.as_f64()).unwrap_or(0.0),
        run_dir: dir.to_path_buf(),
    }
}

//! `seamlock run`: launch several Claude Code agents in parallel worktrees,
//! coordinate them live, integrate their work and run the tests.

use crate::live::{self, Mode, Shared, State, Status};
use anyhow::{Context, Result, bail};
use seamlock_git::Repo;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Read;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Task {
    pub name: String,
    pub prompt: String,
    /// Acceptance check of the ticket (a shell command run in the agent's
    /// worktree), e.g. the tests of its own feature. The finish gate sends the
    /// agent back while it fails and the agent is still making progress.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
}

/// Files handed to the structured merge driver (languages Mergiraf supports
/// that occur in the benchmarks).
const STRUCTURED_MERGE_PATTERNS: &[&str] = &[
    "*.py", "*.js", "*.ts", "*.tsx", "*.rs", "*.go", "*.java", "*.json", "*.toml", "*.yaml", "*.yml",
];

#[derive(Clone, Debug)]
pub struct RunConfig {
    pub repo: PathBuf,
    pub base: String,
    pub tasks: Vec<Task>,
    pub model: String,
    pub mode: Mode,
    pub budget_usd: f64,
    pub test_cmd: String,
    /// Do not use `test_cmd` as an automatic fallback per-ticket acceptance check
    /// or post-merge repair target when tasks omit `check` (prevents leaking hidden
    /// evaluation test suites into agents).
    pub no_fallback_check: bool,
    pub allowed_tools: Vec<String>,
    pub out_dir: PathBuf,
    pub max_wait: Duration,
    pub peer_merge: bool,
    /// Contract layer on (default). Off with peer_merge = peer-merge-only ablation.
    pub contracts: bool,
    /// Region coherence (see `live::State::regions`).
    pub regions: bool,
    /// Baseline B3: exclusive whole-file leases.
    pub file_leases: bool,
    /// Baseline B4: Clash/Grove passive textual overlap warnings.
    pub overlap_warnings: bool,
    /// Ablation A1: treat every body modification as a contract change.
    pub all_contracts: bool,
    /// Ablation A2 (`false` = `--no-notices`): suppress live PostToolUse notices.
    pub deliver_notices: bool,
    /// Ablation A4 (`false` = `--no-gate`): skip finish-gate blocking on Stop.
    pub enforce_gate: bool,
    /// Debounce window before publishing contract changes.
    pub publish_debounce: Duration,
    /// Optional interval (seconds) for continuous background speculative integration.
    pub speculative_secs: Option<u64>,
    /// Fails-together check at the finish gate (see `together`), with `test_cmd`.
    pub fails_together: bool,
    /// Tier-2 diff-against-base native type check (`tsc`, `ty`/`pyright`, `cargo check`, `go vet`)
    /// at the finish gate and in the final Merge-Readiness Pack.
    pub type_check: bool,
    /// Disable automatic PageRank task pre-briefing injected into each agent's
    /// turn-0 prompt (enabled by default in enforce mode with contracts).
    pub no_briefing: bool,
    /// Lean gate (see `live::State::lean`).
    pub lean: bool,
    /// Trim large transient tool outputs (OpenCode plugin, `opencode_plugin.js`).
    pub trim_outputs: bool,
    /// Repair-pass turns start a new session (ticket plus failing tests)
    /// instead of resuming the agent's whole conversation.
    pub fresh_repairs: bool,
    /// Model variant for gate turns and repairs (OpenCode `model#variant`),
    /// e.g. a lower reasoning effort for short, focused fixes.
    pub gate_variant: Option<String>,
    /// Structured merge driver executable (Mergiraf-compatible CLI).
    pub merge_driver: Option<String>,
    pub resume_rounds: u32,
    pub claude: String,
    /// Which coding agent runs the tasks.
    pub agent_cli: AgentCli,
    /// OpenCode executable (for `AgentCli::Opencode`).
    pub opencode: String,
    pub seamlock_exe: PathBuf,
}

/// The coding agent that `seamlock run` drives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum AgentCli {
    /// Claude Code (`claude -p`), coordinated through its hooks.
    Claude,
    /// OpenCode (`opencode run`), coordinated through a plugin plus a
    /// controller loop that implements the finish gate.
    Opencode,
}

const OPENCODE_PLUGIN: &str = concat!(include_str!("opencode_plugin.js"), include_str!("own_paths.js"));

/// `seamlockOwnPaths(project, worktree)`, for any OpenCode plugin of Seamlock's.
pub const OWN_PATHS_JS: &str = include_str!("own_paths.js");
/// A turn producing no output for this long is considered hung.
/// Time allowed for a ticket's acceptance check (seconds).
pub const CHECK_TIMEOUT_SECS: u64 = 300;

/// Interval of the run's heartbeat file (read by `seamlock watch`).
pub const HEARTBEAT: Duration = Duration::from_secs(5);

const OPENCODE_IDLE: Duration = Duration::from_secs(300);
/// How long a command the AI left running may hold up a turn that is over.
pub const LEFTOVER_GRACE: Duration = Duration::from_secs(30);

/// The AI gave its final answer, and OpenCode only waits for a command it left
/// running in the background (a server, a search of the whole disk): its last
/// event is `background_wait`, right after a step that ended with `stop`.
pub fn only_waits_for_leftovers(events: &str) -> bool {
    let mut last = events
        .lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok());
    last.next().is_some_and(|v| v["type"] == "background_wait")
        && last
            .find(|v| v["type"] != "background_wait")
            .is_some_and(|v| v["type"] == "step_finish" && v["part"]["reason"] == "stop")
}
/// How often a turn is retried when OpenCode's server fails to start.
const OPENCODE_START_RETRIES: u64 = 4;
const OPENCODE_START_FAILURE: &str = "exited before reporting readiness";
/// Upper bound on turns (first prompt plus gate continuations) per agent.
const OPENCODE_MAX_TURNS: u32 = 10;

/// The longest an OpenCode agent waits for teammates without a turn (see `silent_waits`).
const SILENT_WAIT_MAX: Duration = Duration::from_secs(45 * 60);
/// Resumes of a session after its turn ended on a network error.
const OPENCODE_TRANSPORT_RETRIES: u32 = 5;
/// How long the finish gate may hold a waiting agent before giving it a turn.
/// (Longer lean waits, 30 min, raised hand-off conflicts in a pilot and were
/// reverted: a waiting agent gets a turn every `max_wait` as before.)
fn effective_max_wait(cfg: &RunConfig) -> Duration {
    cfg.max_wait
}

/// Raw fallback character cap for general shell/search outputs when trimming
/// (verbose test logs and large web pages use targeted lossless compactors).
const TRIM_OUTPUT_CHARS: usize = 32000;
/// Repair rounds after integration, and resumes per ticket across them.
const POST_MERGE_ROUNDS: u32 = 3;
const POST_MERGE_ATTEMPTS: u32 = 2;

const TRANSPORT_CONTINUE: &str = "The connection to the model provider was lost in the middle of your last step. \
Nothing you did was lost. Continue the task exactly where you left off.";

/// Markers of transport failures in an OpenCode error event.
/// How long agents may wait in total for the machine to come back online.
const NETWORK_WAIT_MAX: Duration = Duration::from_secs(30 * 60);
/// How often to check whether the network is back.
const NETWORK_POLL: Duration = Duration::from_secs(5);

const TRANSPORT_MARKERS: &[&str] = &[
    "provider.transport",
    "enotfound",
    "econnreset",
    "etimedout",
    "econnrefused",
    "socket",
    "fetch failed",
    "network",
];

/// Whether a turn's event stream ended on a transport error.
fn ended_on_transport_error(log: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(log) else {
        return false;
    };
    let Some(last) = text.lines().rev().find_map(|l| serde_json::from_str::<Value>(l).ok()) else {
        return false;
    };
    last.get("type").and_then(Value::as_str) == Some("error")
        && TRANSPORT_MARKERS
            .iter()
            .any(|m| last.to_string().to_lowercase().contains(m))
}

/// Provider errors that neither waiting a few minutes nor another prompt can
/// fix: the account is out of quota or credits, or not logged in.
const PROVIDER_STOP_MARKERS: &[(&str, &str)] = &[
    ("free-limit", "provider quota reached"),
    ("freeusagelimit", "provider quota reached"),
    ("free usage limit", "provider quota reached"),
    ("usage limit", "provider quota reached"),
    ("hour limit", "provider quota reached"),
    ("weekly limit", "provider quota reached"),
    ("quota", "provider quota reached"),
    ("insufficient credits", "provider out of credits"),
    ("requires more credits", "provider out of credits"),
    ("credit balance", "provider out of credits"),
    ("insufficient_quota", "provider out of credits"),
    ("invalid api key", "provider login failed"),
    ("invalid_api_key", "provider login failed"),
    ("unauthorized", "provider login failed"),
    ("not logged in", "provider login failed"),
    ("provider.no-route", "model unavailable"),
    ("model unavailable", "model unavailable"),
    ("model not found", "model unavailable"),
    ("unknown model", "model unavailable"),
];

/// The kind of unrecoverable provider error `text` describes, if any.
fn provider_stop_kind(text: &str) -> Option<&'static str> {
    let lower = text.to_lowercase();
    PROVIDER_STOP_MARKERS
        .iter()
        .find(|(m, _)| lower.contains(m))
        .map(|(_, reason)| *reason)
}

/// Why an agent's turn ended on a provider error it cannot recover from (see
/// [`PROVIDER_STOP_MARKERS`]), with the provider's own message.
fn provider_stop_reason(log: &Path) -> Option<String> {
    let text = std::fs::read_to_string(log).ok()?;
    let err = text
        .lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v.get("type").and_then(Value::as_str) == Some("error"))?;
    let reason = provider_stop_kind(&err.to_string())?;
    let message: String = err
        .pointer("/error/message")
        .or_else(|| err.pointer("/error/data/message"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(160)
        .collect();
    Some(reason_with_message(reason, &message))
}

/// `reason: message`, without repeating a reason the message already states.
fn reason_with_message(reason: &str, message: &str) -> String {
    if message.is_empty() {
        reason.to_owned()
    } else if message.to_lowercase().starts_with(reason) {
        message.to_owned()
    } else {
        format!("{reason}: {message}")
    }
}

/// The host a transport error could not reach, when its message names one
/// (`getaddrinfo ENOTFOUND opencode.ai`).
fn unreachable_host(log: &Path) -> Option<String> {
    let text = std::fs::read_to_string(log).ok()?;
    text.lines().rev().find_map(|l| {
        let i = l.find("ENOTFOUND ")?;
        let host: String = l[i + "ENOTFOUND ".len()..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
            .collect();
        (host.contains('.')).then_some(host)
    })
}

/// Wait until `host` resolves again (the machine is back online), checking
/// every few seconds, for at most `max`. Returns how long it waited.
fn wait_for_host(host: &str, max: Duration) -> Duration {
    use std::net::ToSocketAddrs;
    let start = Instant::now();
    while start.elapsed() < max {
        if (host, 443).to_socket_addrs().is_ok_and(|mut a| a.next().is_some()) {
            break;
        }
        std::thread::sleep(NETWORK_POLL);
    }
    start.elapsed()
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AgentResult {
    pub name: String,
    pub session_id: String,
    pub cost_usd: f64,
    pub turns: u64,
    pub seconds: f64,
    pub is_error: bool,
    pub result: String,
    pub resumed: u32,
    pub notices_delivered: u32,
    pub gate_blocks: u32,
    /// Times the acceptance check sent the agent back.
    #[serde(default)]
    pub check_blocks: u32,
    pub merges: Vec<String>,
    pub merge_conflicts: Vec<String>,
    pub tests_alone_passed: Option<bool>,
    /// Why the agent stopped before finishing, when its model provider
    /// refused to continue (out of quota or credits, not logged in).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    /// Tokens the agent's model processed (OpenCode agents; 0 if unknown).
    #[serde(default)]
    pub tokens: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Integration {
    pub order: Vec<String>,
    pub conflicts: BTreeMap<String, Vec<String>>,
    /// Branches integrated with a union merge of insert/insert collisions
    /// (region coherence), with the files.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unions: BTreeMap<String, Vec<String>>,
    /// Branches that already held every branch integrated before them and whose own tree was taken when merging
    /// them again would conflict (region coherence), with the files that conflicted.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub adopted: BTreeMap<String, Vec<String>>,
    /// Branches whose merge conflicted but whose whole finished work is in the
    /// integration anyway: a branch merged after them had received them during
    /// the run (hand-offs), so their head is in the integration's history.
    #[serde(default)]
    pub absorbed: BTreeMap<String, Vec<String>>,
    pub tests_passed: bool,
    /// Whether the test suite passed on the branches that did merge (it can
    /// pass while `tests_passed` is false because some branches conflicted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suite_passed: Option<bool>,
    /// Each ticket's own acceptance check (`check`), run on the final merged
    /// code: whether it passes there, not only on the agent's branch.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ticket_checks: BTreeMap<String, bool>,
    pub tests_output_tail: String,
    /// When `tests_passed` is false despite clean git merges, binary bisection
    /// identifies the first branch whose integration broke `test_cmd`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bisected_culprit: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunReport {
    pub run_id: String,
    pub mode: Mode,
    pub model: String,
    pub base: String,
    pub agents: Vec<AgentResult>,
    pub integration: Integration,
    pub total_cost_usd: f64,
    pub wall_seconds: f64,
    pub run_dir: PathBuf,
}

const COMMON_NOTE: &str = "You are one of several agents working on this repository at the same time. Each agent works \
on a different task in its own git worktree; your work will be merged with theirs afterwards. Stay within your task, \
never inspect sibling worktrees (../), keep existing behaviour working, and run the test suite before you finish.";

const ENFORCE_NOTE: &str = "Seamlock coordinates parallel worktrees here. Messages prefixed with [seamlock] report \
real teammate changes — follow them. Never sleep, poll, or run git merge/rebase/cherry-pick yourself: Seamlock's finish \
gate waits and merges teammates' finished work automatically. Batch independent file reads and edits into parallel \
tool calls.";

/// Only where the lower rank owns contested lines (not lean, see
/// `State::first_ready_goes_first`): agents are then told of a conflict while they work.
const REGION_NOTE: &str = " On a [seamlock] region conflict, restore the overlapping lines and move your code >=1 \
unchanged line away, or finish so Seamlock hands off their version.";

/// Tools that let an agent wait or loop outside the finish gate (they turned
/// a gate block into 20-minute self-scheduled polling loops).
pub const DENIED_TOOLS: &[&str] = &["ScheduleWakeup", "CronCreate", "CronDelete", "Monitor", "RemoteTrigger"];

pub fn uuid_v4() -> String {
    let mut b = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut b);
    } else {
        let n = live::now_millis().to_le_bytes();
        b.copy_from_slice(&n);
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

fn settings_json(cfg: &RunConfig, addr: &str, agent: &str, check: bool) -> Value {
    let mut settings = json!({ "permissions": { "allow": cfg.allowed_tools, "deny": DENIED_TOOLS } });
    if cfg.mode == Mode::Off && !check {
        return settings;
    }
    let exe = cfg.seamlock_exe.to_string_lossy().into_owned();
    let hook = |event: &str, timeout: u64| {
        json!({
            "type": "command",
            "command": exe,
            "args": ["hook", "--addr", addr, "--agent", agent, "--event", event],
            "timeout": timeout
        })
    };
    // Without coordination only the finish gate is installed, for the
    // ticket's acceptance check.
    settings["hooks"] = if cfg.mode == Mode::Off {
        json!({ "Stop": [{ "hooks": [hook("Stop", CHECK_TIMEOUT_SECS)] }] })
    } else {
        json!({
            "PreToolUse": [{ "matcher": "Edit|Write|MultiEdit|NotebookEdit", "hooks": [hook("PreToolUse", 15)] }],
            "PostToolUse": [{ "matcher": "*", "hooks": [hook("PostToolUse", 120)] }],
            "Stop": [{ "hooks": [hook("Stop", effective_max_wait(cfg).as_secs() + CHECK_TIMEOUT_SECS)] }]
        })
    };
    settings
}

struct Running {
    name: String,
    proc: Proc,
    started: Instant,
    out: PathBuf,
}

/// An agent is either a child process (Claude Code) or a controller thread
/// driving OpenCode turn by turn.
enum Proc {
    Child(Child),
    Thread(std::thread::JoinHandle<()>),
}

impl Proc {
    fn finished(&mut self) -> Result<bool> {
        Ok(match self {
            Proc::Child(c) => c.try_wait()?.is_some(),
            Proc::Thread(h) => h.is_finished(),
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_agent(
    cfg: &RunConfig,
    agent: AgentCtx<'_>,
    prompt: &str,
    session: SessionArg<'_>,
    out_dir: &Path,
    attempt: u32,
) -> Result<Running> {
    let AgentCtx {
        name,
        worktree,
        settings,
        shared,
        addr,
    } = agent;
    if cfg.agent_cli == AgentCli::Opencode {
        return spawn_opencode(cfg, agent, prompt, session, out_dir, attempt);
    }
    let _ = shared;
    let out = out_dir.join(format!("{name}.{attempt}.json"));
    let err = out_dir.join(format!("{name}.{attempt}.err"));
    let mut note = COMMON_NOTE.to_owned();
    if cfg.mode == Mode::Enforce {
        note.push(' ');
        note.push_str(ENFORCE_NOTE);
        if !cfg.lean {
            note.push_str(REGION_NOTE);
        }
    }
    let budget = format!("{:.2}", cfg.budget_usd);
    let settings_s = settings.to_string_lossy().into_owned();
    let mut args: Vec<String> = vec!["-p".into(), prompt.into()];
    match session {
        SessionArg::New(id) => args.extend(["--session-id".into(), id.into()]),
        SessionArg::Resume(id) => args.extend(["--resume".into(), id.into()]),
    }
    if !cfg.model.trim().is_empty() {
        args.extend(["--model".into(), cfg.model.clone()]);
    }
    args.extend(
        [
            "--settings",
            &settings_s,
            "--setting-sources",
            "project",
            "--permission-mode",
            "acceptEdits",
            "--max-budget-usd",
            &budget,
            "--output-format",
            "json",
            "--append-system-prompt",
            &note,
        ]
        .map(String::from),
    );
    let child = Command::new(&cfg.claude)
        .current_dir(worktree)
        .env("PWD", worktree)
        .env("SEAMLOCK_DAEMON_ADDR", addr)
        .env("SEAMLOCK_AGENT", name)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(std::fs::File::create(&out)?)
        .stderr(std::fs::File::create(&err)?)
        .spawn()
        .with_context(|| format!("starting {} for agent {name}", cfg.claude))?;
    // For `seamlock watch`: an agent thinking is alive; a vanished one crashed.
    let _ = std::fs::write(out.with_file_name(format!("{name}.pid")), child.id().to_string());
    Ok(Running {
        name: name.to_owned(),
        proc: Proc::Child(child),
        started: Instant::now(),
        out,
    })
}

/// Everything about one agent that spawning it needs.
#[derive(Clone, Copy)]
struct AgentCtx<'a> {
    name: &'a str,
    worktree: &'a Path,
    settings: &'a Path,
    shared: &'a Shared,
    addr: &'a str,
}

/// Start an OpenCode agent: a controller thread runs `opencode run` and, each
/// time the agent stops, asks Seamlock's finish gate (the equivalent of Claude
/// Code's Stop hook). A block continues the session with the gate's reason.
fn sanitize_isolated_key(key: &str) -> String {
    let clean: String = key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if clean.is_empty() { "agent".into() } else { clean }
}

fn default_opencode_data_root() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
        && !xdg.trim().is_empty()
    {
        return Some(PathBuf::from(xdg).join("opencode"));
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(PathBuf::from(home).join(".local").join("share").join("opencode"))
}

fn ensure_owner_only_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn link_or_copy_file(src: &Path, dst: &Path) {
    if !src.is_file() || dst.exists() {
        return;
    }
    #[cfg(unix)]
    {
        let _ = std::os::unix::fs::symlink(src, dst);
    }
    #[cfg(not(unix))]
    {
        let _ = std::fs::copy(src, dst);
    }
}

/// Seed a private per-agent `opencode.db` containing only OpenCode's schema
/// and tiny auth/config/migration tables (skipping historical session rows), so
/// many concurrent `opencode run --standalone` processes never contend on a
/// single shared SQLite database (`Failed to execute statement`).
fn seed_isolated_opencode_db(src_db: &Path, dst_db: &Path) -> bool {
    if dst_db.is_file() {
        return true;
    }
    let Some(src_str) = src_db.to_str() else { return false };
    if src_str.contains('\0') || src_str.contains('\n') || src_str.contains('\r') {
        return false;
    }
    let run_sqlite = |db: &Path, sql: &str| -> Option<String> {
        let mut child = Command::new("sqlite3")
            .arg(db)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = std::io::Write::write_all(&mut stdin, sql.as_bytes());
        }
        let out = child.wait_with_output().ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    };

    let schema = run_sqlite(
        src_db,
        "PRAGMA query_only=ON;\nPRAGMA busy_timeout=5000;\nSELECT sql || ';' FROM sqlite_master WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%';\n",
    );
    let Some(schema) = schema.filter(|s| !s.trim().is_empty()) else {
        return false;
    };
    let tables_raw = run_sqlite(
        src_db,
        "PRAGMA query_only=ON;\nPRAGMA busy_timeout=5000;\nSELECT name FROM sqlite_master WHERE type='table' AND name IN ('__drizzle_migrations','migration','account','account_state','control_account','credential','kv','permission');\n",
    );
    let Some(tables_raw) = tables_raw else {
        return false;
    };
    let tables: Vec<&str> = tables_raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .collect();

    let tmp_db = dst_db.with_extension(format!("db.tmp.{}", std::process::id()));
    // Pre-create owner-only before writing credentials.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        if std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&tmp_db)
            .is_err()
        {
            return false;
        }
    }
    let escaped_src = src_str.replace('\'', "''");
    let mut init_sql = String::with_capacity(schema.len() + 1024);
    init_sql.push_str("PRAGMA journal_mode=WAL;\nPRAGMA busy_timeout=5000;\n");
    init_sql.push_str(&schema);
    init_sql.push('\n');
    init_sql.push_str(&format!("ATTACH DATABASE '{escaped_src}' AS src;\n"));
    for t in &tables {
        init_sql.push_str(&format!(
            "INSERT OR IGNORE INTO main.\"{t}\" SELECT * FROM src.\"{t}\";\n"
        ));
    }
    init_sql.push_str("DETACH DATABASE src;\n");
    let ok = run_sqlite(&tmp_db, &init_sql).is_some();
    if !ok {
        let _ = std::fs::remove_file(&tmp_db);
        let _ = std::fs::remove_file(tmp_db.with_extension("db-wal"));
        let _ = std::fs::remove_file(tmp_db.with_extension("db-shm"));
        return false;
    }
    let _ = std::fs::remove_file(tmp_db.with_extension("db-wal"));
    let _ = std::fs::remove_file(tmp_db.with_extension("db-shm"));
    if std::fs::rename(&tmp_db, dst_db).is_err() {
        let _ = std::fs::remove_file(&tmp_db);
        return false;
    }
    true
}

/// Prepare an isolated `(XDG_DATA_HOME, XDG_STATE_HOME)` pair for an OpenCode
/// agent outside any repository directory (under the user's OpenCode data root
/// in `.seamlock-isolated/<key>`). Returns `None` if seeding fails so callers
/// transparently fall back to the default shared environment.
pub fn prepare_isolated_opencode_env(key: &str) -> Option<(PathBuf, PathBuf)> {
    let src_root = default_opencode_data_root()?;
    let isolated_root = src_root.join(".seamlock-isolated");
    ensure_owner_only_dir(&isolated_root).ok()?;
    // Best-effort sweep of stale isolated dirs older than 24h.
    if let Ok(entries) = std::fs::read_dir(&isolated_root) {
        let cutoff = Duration::from_secs(24 * 3600);
        for e in entries.flatten() {
            if let Ok(meta) = e.metadata()
                && meta.is_dir()
                && meta
                    .modified()
                    .ok()
                    .and_then(|m| m.elapsed().ok())
                    .is_some_and(|age| age > cutoff)
            {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
    let agent_root = isolated_root.join(sanitize_isolated_key(key));
    let data_home = agent_root.join("data");
    let data_oc = data_home.join("opencode");
    let state_home = agent_root.join("state");
    let state_oc = state_home.join("opencode");
    ensure_owner_only_dir(&agent_root).ok()?;
    ensure_owner_only_dir(&data_oc).ok()?;
    ensure_owner_only_dir(&state_oc).ok()?;

    for fname in ["auth.json", "antigravity-accounts.json"] {
        link_or_copy_file(&src_root.join(fname), &data_oc.join(fname));
    }
    let src_db = src_root.join("opencode.db");
    if src_db.is_file() && !seed_isolated_opencode_db(&src_db, &data_oc.join("opencode.db")) {
        return None;
    }
    Some((data_home, state_home))
}

/// Remove a previously created isolated OpenCode environment for `key`.
pub fn cleanup_isolated_opencode_env(key: &str) {
    if let Some(src_root) = default_opencode_data_root() {
        let dir = src_root.join(".seamlock-isolated").join(sanitize_isolated_key(key));
        let _ = std::fs::remove_dir_all(dir);
    }
}

fn opencode_startup_transient(events: &str, saw_progress: bool, session: Option<&str>) -> bool {
    if events.contains(OPENCODE_START_FAILURE) {
        return true;
    }
    if saw_progress || session.is_some() {
        return false;
    }
    let lower = events.to_ascii_lowercase();
    [
        "failed to execute statement",
        "database is locked",
        "unexpectedstatus: 500",
        "unexpectedstatus: 502",
        "unexpectedstatus: 503",
        "econnreset",
    ]
    .iter()
    .any(|m| lower.contains(m))
}

fn spawn_opencode(
    cfg: &RunConfig,
    agent: AgentCtx<'_>,
    prompt: &str,
    session: SessionArg<'_>,
    out_dir: &Path,
    attempt: u32,
) -> Result<Running> {
    let name = agent.name.to_owned();
    let out = out_dir.join(format!("{name}.{attempt}.json"));
    // Per-agent OpenCode config directory with the plugin and its settings.
    let cfg_dir = out_dir.join(format!("{name}.opencode"));
    std::fs::create_dir_all(cfg_dir.join("plugin"))?;
    let plugin = cfg_dir.join("plugin").join("seamlock.js");
    if std::fs::read_to_string(&plugin).ok().as_deref() != Some(OPENCODE_PLUGIN) {
        std::fs::write(&plugin, OPENCODE_PLUGIN)?;
    }
    std::fs::write(
        cfg_dir.join("seamlock.json"),
        serde_json::to_string_pretty(&json!({
            "enabled": cfg.mode != Mode::Off,
            "exe": cfg.seamlock_exe,
            "addr": agent.addr,
            "agent": name,
            "worktree": agent.worktree,
            "project": std::path::absolute(&cfg.repo).ok(),
            "trim": cfg.trim_outputs.then(|| json!({
                "output": TRIM_OUTPUT_CHARS,
                "dir": cfg_dir.join("trimmed"),
                "shared_cache": out_dir.join("_shared_cache"),
            })),
        }))?,
    )?;
    let first = match session {
        SessionArg::New(_) => {
            let mut note = COMMON_NOTE.to_owned();
            if cfg.mode == Mode::Enforce {
                note.push(' ');
                note.push_str(ENFORCE_NOTE);
                if !cfg.lean {
                    note.push_str(REGION_NOTE);
                }
            }
            format!("{note}\n\n{prompt}")
        }
        SessionArg::Resume(_) => prompt.to_owned(),
    };
    let resume = match session {
        SessionArg::Resume(id) => Some(id.to_owned()),
        SessionArg::New(_) => None,
    };
    let ticket_prompt = cfg
        .tasks
        .iter()
        .find(|t| t.name == name)
        .map(|t| t.prompt.clone())
        .unwrap_or_default();
    let isolated_key = format!(
        "{}-{name}",
        out_dir
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("run")
    );
    let isolated_xdg = prepare_isolated_opencode_env(&isolated_key);
    let job = OpencodeJob {
        exe: cfg.opencode.clone(),
        model: cfg.model.clone(),
        gate_model: match &cfg.gate_variant {
            Some(v) => format!("{}#{v}", cfg.model.split('#').next().unwrap_or(&cfg.model)),
            None => cfg.model.clone(),
        },
        first_is_gate: attempt > 0,
        // OpenCode has no hooks: the controller asks the gate after each turn
        // (in off mode it only runs the ticket's acceptance check, if any).
        gate: true,
        // Enough turns for every block the gate may give before it lets the
        // agent through: gate blocks, check blocks and one hand-off per peer.
        max_turns: 1 + live::MAX_GATE_BLOCKS + live::MAX_CHECK_BLOCKS + cfg.tasks.len() as u32,
        cfg_dir,
        isolated_xdg,
        worktree: agent.worktree.to_path_buf(),
        shared: agent.shared.clone(),
        addr: agent.addr.to_owned(),
        name: name.clone(),
        ticket_prompt,
        out: out.clone(),
        log_prefix: out_dir.join(format!("{name}.{attempt}")),
    };
    let handle = std::thread::spawn(move || job.run(first, resume));
    Ok(Running {
        name,
        proc: Proc::Thread(handle),
        started: Instant::now(),
        out,
    })
}

/// The model of an OpenCode turn: the agent's first piece of work uses the
/// main model; gate turns and repairs use the gate model (`--gate-variant`).
fn turn_model<'a>(model: &'a str, gate_model: &'a str, first_is_gate: bool, turn: u32) -> &'a str {
    if turn == 1 && !first_is_gate { model } else { gate_model }
}

struct OpencodeJob {
    exe: String,
    model: String,
    /// Model for turns after an agent's first piece of work (gate turns and
    /// repairs); the same as `model` unless `--gate-variant` is set.
    gate_model: String,
    /// The first turn is itself a gate turn (a resumed or repair attempt).
    first_is_gate: bool,
    gate: bool,
    max_turns: u32,
    cfg_dir: PathBuf,
    isolated_xdg: Option<(PathBuf, PathBuf)>,
    worktree: PathBuf,
    shared: Shared,
    addr: String,
    name: String,
    ticket_prompt: String,
    out: PathBuf,
    log_prefix: PathBuf,
}

impl OpencodeJob {
    fn run(self, first: String, mut session: Option<String>) {
        let mut message = first;
        let mut turns = 0u32;
        let mut cost = 0.0f64;
        let mut last_text = String::new();
        let mut error = false;
        let mut stop_reason: Option<String> = None;
        let mut transport_retries = 0u32;
        let mut network_waited = Duration::ZERO;
        while turns < self.max_turns.max(OPENCODE_MAX_TURNS) + transport_retries {
            turns += 1;
            let model = turn_model(&self.model, &self.gate_model, self.first_is_gate, turns).to_owned();
            let (sid, text, c, ok) = self.turn(turns, &model, &message, session.as_deref());
            cost += c;
            if sid.is_some() {
                session = sid;
            }
            if !text.is_empty() {
                last_text = text;
            }
            // Out of quota or credits, or not logged in: another prompt would
            // hit the same error. Stop and say why.
            if !ok
                && let Some(reason) = provider_stop_reason(&PathBuf::from(format!(
                    "{}.turn{turns}.jsonl",
                    self.log_prefix.display()
                )))
            {
                if let Ok(mut st) = self.shared.lock() {
                    st.log("provider_stop", json!({ "agent": self.name, "reason": reason }));
                }
                error = true;
                stop_reason = Some(reason);
                break;
            }
            // A dropped connection to the model provider (DNS, reset,
            // timeout) is not the agent's doing: wait and resume the same
            // session instead of ending the agent.
            if !ok
                && session.is_some()
                && transport_retries < OPENCODE_TRANSPORT_RETRIES
                && ended_on_transport_error(&PathBuf::from(format!(
                    "{}.turn{turns}.jsonl",
                    self.log_prefix.display()
                )))
            {
                let log = PathBuf::from(format!("{}.turn{turns}.jsonl", self.log_prefix.display()));
                // The machine went offline (the host does not resolve): wait
                // until it is back instead of spending resume attempts on it.
                if let Some(host) = unreachable_host(&log)
                    && network_waited < NETWORK_WAIT_MAX
                {
                    let waited = wait_for_host(&host, NETWORK_WAIT_MAX - network_waited);
                    network_waited += waited;
                    if let Ok(mut st) = self.shared.lock() {
                        st.log(
                            "network_wait",
                            json!({ "agent": self.name, "host": host, "seconds": waited.as_secs() }),
                        );
                    }
                    if waited > NETWORK_POLL {
                        // It was down and is back: resume without counting
                        // this attempt (turns are not used up either).
                        turns -= 1;
                        message = TRANSPORT_CONTINUE.to_owned();
                        continue;
                    }
                }
                transport_retries += 1;
                if let Ok(mut st) = self.shared.lock() {
                    st.log(
                        "transport_retry",
                        json!({ "agent": self.name, "attempt": transport_retries }),
                    );
                }
                std::thread::sleep(Duration::from_secs(20 * u64::from(transport_retries)));
                message = TRANSPORT_CONTINUE.to_owned();
                continue;
            }
            // The last turn decides: an agent that recovered from a failed
            // turn (and went on to finish) did not fail.
            error = !ok;
            if !self.gate {
                break;
            }
            // The agent stopped: ask the finish gate, as Claude Code's Stop hook would.
            let input = json!({ "session_id": session.clone().unwrap_or_default(), "hook_event_name": "Stop" });
            // A block that only means "wait for a teammate who is still working" gets no turn: the agent would have
            // nothing to do (agents that got one spent dozens of steps on it). The gate is asked again, which waits
            // up to `max_wait` each time, until it allows, hands over, or asks for real work; after
            // SILENT_WAIT_MAX the agent gets its turn as before.
            let waiting_since = Instant::now();
            let decision: Value = loop {
                let call_start = Instant::now();
                let (stdout, _) = live::handle(&self.shared, &self.name, "Stop", &input);
                let d: Value = serde_json::from_str(&stdout).unwrap_or(Value::Null);
                let wait = d.get("decision").and_then(Value::as_str) == Some("block")
                    && d.get("wait").and_then(Value::as_bool) == Some(true);
                if wait && self.shared.lock().expect("state").silent_waits && waiting_since.elapsed() < SILENT_WAIT_MAX
                {
                    self.shared
                        .lock()
                        .expect("state")
                        .log("silent_wait", json!({ "agent": self.name }));
                    if call_start.elapsed() < Duration::from_secs(1) {
                        std::thread::sleep(Duration::from_secs(2));
                    }
                    continue;
                }
                break d;
            };
            match decision.get("decision").and_then(Value::as_str) {
                Some("block") if session.is_some() => {
                    let reason = decision.get("reason").and_then(Value::as_str).unwrap_or("").to_owned();
                    // On deep turns (turns >= 2), self-contained conflict-marker handoffs
                    // already have both sides on disk: start a fresh compact session instead
                    // of replaying 60k-90k tokens of Turn-1 history on every tool call.
                    if turns >= 2 && reason.contains("left git's conflict markers") && !self.ticket_prompt.is_empty() {
                        session = None;
                        message = format!(
                            "You implemented ticket `{}` in this repository (your work is committed in this worktree):\n\n{}\n\n{reason}",
                            self.name, self.ticket_prompt
                        );
                    } else {
                        message = reason;
                    }
                }
                _ => break,
            }
        }
        let summary = json!({
            "session_id": session.unwrap_or_default(),
            "total_cost_usd": cost,
            "num_turns": turns,
            "result": last_text,
            "is_error": error,
            "stop_reason": stop_reason,
            "tokens": stream_tokens(&self.log_prefix),
        });
        let _ = std::fs::write(&self.out, summary.to_string());
    }

    /// One turn. Retries when OpenCode's server fails to start, which
    /// happens now and then when many agents start at the same moment.
    fn turn(&self, n: u32, model: &str, message: &str, session: Option<&str>) -> (Option<String>, String, f64, bool) {
        let mut attempt = 0u64;
        loop {
            let (r, startup_failed) = self.turn_once(n, model, message, session);
            if !startup_failed || attempt >= OPENCODE_START_RETRIES {
                return r;
            }
            attempt += 1;
            // Back off, spread over agents so they do not collide again.
            let spread = self.name.bytes().map(u64::from).sum::<u64>() % 1000;
            std::thread::sleep(Duration::from_millis(2000 * attempt + spread));
        }
    }

    /// One `opencode run` invocation. Returns ((session id, final text, cost,
    /// ok), whether OpenCode's server failed to start).
    fn turn_once(
        &self,
        n: u32,
        model: &str,
        message: &str,
        session: Option<&str>,
    ) -> ((Option<String>, String, f64, bool), bool) {
        let log = PathBuf::from(format!("{}.turn{n}.jsonl", self.log_prefix.display()));
        let err = PathBuf::from(format!("{}.turn{n}.err", self.log_prefix.display()));
        let (Ok(out_f), Ok(err_f)) = (std::fs::File::create(&log), std::fs::File::create(&err)) else {
            return ((None, String::new(), 0.0, false), false);
        };
        let mut cmd = Command::new(&self.exe);
        if let Some((data_home, state_home)) = &self.isolated_xdg {
            cmd.env("XDG_DATA_HOME", data_home).env("XDG_STATE_HOME", state_home);
        }
        cmd.current_dir(&self.worktree)
            // OpenCode takes its project directory from $PWD, which
            // current_dir() does not update: without this the agent works in
            // the directory `seamlock run` was started from.
            .env("PWD", &self.worktree)
            .env("OPENCODE_CONFIG_DIR", &self.cfg_dir)
            .env("SEAMLOCK_DAEMON_ADDR", &self.addr)
            .env("SEAMLOCK_AGENT", &self.name)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .args(["run", "--standalone", "--auto", "--format", "json"]);
        if !model.trim().is_empty() {
            cmd.args(["-m", model]);
        }
        if let Some(s) = session {
            cmd.args(["--session", s]);
        }
        cmd.arg(message).stdin(Stdio::null()).stdout(out_f).stderr(err_f);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let Ok(mut child) = cmd.spawn() else {
            return ((None, String::new(), 0.0, false), false);
        };
        let pid = child.id();
        let _ = std::fs::write(
            PathBuf::from(format!("{}.pid", self.log_prefix.display())),
            pid.to_string(),
        );
        // Watchdog: kill a turn (and any hung subprocesses it spawned) that
        // produces no output for OPENCODE_IDLE.
        let mut last_len = 0u64;
        let mut last_change = Instant::now();
        let ok = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.success(),
                Ok(None) => {}
                Err(_) => break false,
            }
            let len = std::fs::metadata(&log).map(|m| m.len()).unwrap_or(0);
            if len != last_len {
                last_len = len;
                last_change = Instant::now();
            } else {
                let over = last_change.elapsed() > LEFTOVER_GRACE
                    && std::fs::read_to_string(&log).is_ok_and(|e| only_waits_for_leftovers(&e));
                if over || last_change.elapsed() > OPENCODE_IDLE {
                    crate::shell::kill_process_group(pid);
                    let _ = child.kill();
                    let _ = child.wait();
                    break over;
                }
            }
            std::thread::sleep(Duration::from_millis(500));
        };
        let events = std::fs::read_to_string(&log).unwrap_or_default();
        let (sid, text, cost, saw_progress) = parse_opencode_events_ex(&events);
        let startup_failed = !ok && opencode_startup_transient(&events, saw_progress, session);
        // Never latch a dead 0-step session ID from a failed Turn 1.
        let effective_sid = if !ok && !saw_progress && session.is_none() {
            None
        } else {
            sid.or_else(|| session.map(str::to_owned))
        };
        ((effective_sid, text, cost, ok), startup_failed)
    }
}

/// Partition tasks into `(wave1, wave2)` when one or more downstream consumer
/// or composite tasks depend on upstream producer tasks in the same run.
///
/// Works generally across both layered full-stack apps (e.g., frontend
/// workflows consuming backend CRUD/schema/metrics tickets) and parser/library
/// suites (e.g., composite features like links/images consuming reference
/// definitions and emphasis/escape utilities). Wave 2 branches directly from
/// Wave 1's integrated head so downstream agents see finalized types, APIs,
/// and helper functions on Step 1 instead of duplicating them and colliding.
pub fn partition_consumer_waves(tasks: &[Task]) -> (Vec<Task>, Vec<Task>) {
    if tasks.len() < 4 {
        return (tasks.to_vec(), Vec::new());
    }
    const STOP: &[&str] = &[
        "and", "the", "for", "with", "from", "into", "api", "app", "src", "test", "tests", "crud", "new", "add", "fix",
        "all", "code", "html", "link", "links",
    ];
    const CONSUMER_HINTS: &[&str] = &[
        "workflow",
        "workflows",
        "frontend",
        "dashboard",
        "end-to-end",
        "e2e",
        "orchestrat",
        "store",
        "overview",
        "client",
    ];
    let name_tokens: Vec<Vec<String>> = tasks
        .iter()
        .map(|t| {
            t.name
                .to_ascii_lowercase()
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|w| w.len() >= 3 && !STOP.contains(w))
                .map(str::to_owned)
                .collect()
        })
        .collect();
    let expanded_tokens: Vec<Vec<String>> = name_tokens
        .iter()
        .map(|toks| {
            let mut out = toks.clone();
            for tok in toks {
                if tok == "refs" || tok == "ref" {
                    out.push("reference".into());
                } else if tok == "defs" || tok == "def" {
                    out.push("definition".into());
                } else if tok == "auth" {
                    out.push("authentication".into());
                }
            }
            out
        })
        .collect();

    let n = tasks.len();
    let lower_prompts: Vec<String> = tasks.iter().map(|t| t.prompt.to_ascii_lowercase()).collect();

    let mut refs = vec![vec![false; n]; n];
    for i in 0..n {
        for j in 0..n {
            if i == j || expanded_tokens[j].is_empty() {
                continue;
            }
            if expanded_tokens[j]
                .iter()
                .any(|tok| lower_prompts[i].contains(tok.as_str()))
            {
                refs[i][j] = true;
            }
        }
    }

    // Detect explicit producer-to-consumer handoff declarations in prompts
    // (e.g., "...so that <consumer> can use them" or "...used by <consumer>").
    let mut explicit_consumer = vec![false; n];
    for (p, lp) in lower_prompts.iter().enumerate() {
        for marker in ["so that ", "used by ", "consumed by "] {
            if let Some(pos) = lp.find(marker) {
                let tail = &lp[pos + marker.len()..];
                let window: String = tail.chars().take(60).collect();
                for (c, t) in tasks.iter().enumerate() {
                    if c == p {
                        continue;
                    }
                    let cname = t.name.to_ascii_lowercase();
                    let matches_name = cname
                        .split(|ch: char| !ch.is_ascii_alphanumeric())
                        .filter(|w| w.len() >= 4)
                        .any(|w| window.contains(w));
                    if matches_name {
                        explicit_consumer[c] = true;
                    }
                }
            }
        }
    }

    let max_wave2 = (n / 3).max(1);
    let has_explicit = explicit_consumer.iter().any(|&v| v);
    let mut waits = Vec::new();
    for (i, t) in tasks.iter().enumerate() {
        let lower_name = t.name.to_ascii_lowercase();
        let has_consumer_hint = CONSUMER_HINTS
            .iter()
            .any(|h| lower_name.contains(h) || lower_prompts[i].contains(h));
        let out_refs = (0..n).filter(|&j| refs[i][j]).count();
        let in_refs = (0..n).filter(|&j| refs[j][i]).count();
        let crit_a = has_consumer_hint && out_refs >= 3;
        let crit_b = (explicit_consumer[i] && in_refs == 0)
            || (out_refs >= 2 && in_refs == 0 && lower_prompts[i].contains("reference"));
        let crit_c = has_explicit && in_refs == 0 && out_refs >= 1 && lower_prompts[i].contains("reference");
        if (crit_a || crit_b || crit_c) && waits.len() < max_wave2 {
            waits.push(i);
        }
    }
    // One that another waiting agent builds on starts at once: held back, it
    // would still be missing when that agent starts, which then writes it
    // itself. (`comment` in a prompt also means the ticket named `comments`.)
    let builds_on = |i: usize, j: usize| {
        i != j
            && name_tokens[j].iter().any(|tok| {
                // "frontend" in a prompt is a part of the app, not a ticket.
                if CONSUMER_HINTS.contains(&tok.as_str()) {
                    return false;
                }
                let one = tok.strip_suffix('s').filter(|t| t.len() >= 4).unwrap_or(tok);
                lower_prompts[i].contains(one)
            })
    };
    let last: Vec<usize> = waits
        .iter()
        .copied()
        .filter(|&j| !waits.iter().any(|&i| builds_on(i, j) && !builds_on(j, i)))
        .collect();
    let (mut wave1, mut wave2) = (Vec::new(), Vec::new());
    for (i, t) in tasks.iter().enumerate() {
        if last.contains(&i) {
            wave2.push(t.clone());
        } else {
            wave1.push(t.clone());
        }
    }
    if wave1.len() < 2 {
        return (tasks.to_vec(), Vec::new());
    }
    (wave1, wave2)
}

/// Build one byte-identical shared prefix for all parallel agents:
/// 1) Team Scope Roster (prevents agents from duplicating peer-owned helpers/types),
/// 2) Shared Base Repo Snapshot (inlines small/medium starter codebases ≤16 KB once
///    so every agent skips Steps 1–3 exploration, or falls back to a shared global
///    PageRank RepoMap on larger repositories).
pub fn build_shared_prefix(repo: &Repo, base: &str, tasks: &[Task]) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    if tasks.len() > 1 {
        out.push_str("[seamlock] Parallel team scope (implement ONLY your own ticket; do not duplicate helpers/types owned by another ticket):\n");
        for t in tasks {
            let first_line = t.prompt.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
            let summary: String = first_line.chars().take(120).collect();
            let _ = writeln!(out, "  - {}: {summary}", t.name);
        }
    }

    let tracked: Vec<String> = repo
        .git(&["ls-tree", "-r", "--name-only", base])
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    if tracked.is_empty() {
        return out;
    }

    // Core non-test source/doc files eligible for inline snapshot.
    const MAX_INLINE_TOTAL: usize = 16_000;
    const MAX_INLINE_FILE: usize = 7_000;
    let is_core = |p: &str| -> bool {
        let lower = p.to_ascii_lowercase();
        if lower.contains("node_modules/")
            || lower.contains("lock")
            || lower.ends_with(".min.js")
            || lower.contains("spec.json")
            || lower.starts_with("tests/")
            || lower.contains("/tests/")
            || lower.contains("/test/")
        {
            return false;
        }
        lower == "readme.md"
            || lower.ends_with(".py")
            || lower.ends_with(".ts")
            || lower.ends_with(".tsx")
            || lower.ends_with(".js")
            || lower.ends_with(".jsx")
            || lower.ends_with(".rs")
            || lower.ends_with(".go")
            || lower.ends_with(".sql")
    };

    let core_paths: Vec<String> = tracked.iter().filter(|p| is_core(p)).cloned().collect();
    let files_map = repo.read_files(base, &core_paths).unwrap_or_default();
    let mut core_blobs: Vec<(String, String)> = Vec::new();
    let mut total_bytes = 0usize;
    let mut fits_inline = true;
    for path in &core_paths {
        let Some(content) = files_map.get(path) else {
            continue;
        };
        if content.len() > MAX_INLINE_FILE || total_bytes + content.len() > MAX_INLINE_TOTAL {
            fits_inline = false;
            break;
        }
        total_bytes += content.len();
        core_blobs.push((path.clone(), content.clone()));
    }

    if fits_inline && !core_blobs.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str("[seamlock] Base repository files (immutable starting snapshot — no need to re-read these unchanged files):\n");
        let _ = writeln!(
            out,
            "Tracked files: {}",
            tracked.iter().take(40).cloned().collect::<Vec<_>>().join(", ")
        );
        for (path, content) in &core_blobs {
            let _ = writeln!(out, "\n--- {path} ---\n{content}");
        }
    } else {
        let mut w = Vec::new();
        if let Ok(files) = crate::index_revision(repo, base, &mut w) {
            let mut ix = seamlock_lang::RepoIndex::new(files.values().cloned());
            ix.set_ts_paths(seamlock_lang::load_tsconfig_paths(repo.root()));
            let combined: String = tasks.iter().map(|t| t.prompt.as_str()).collect::<Vec<_>>().join("\n");
            let map = ix.task_briefing(&combined, 24);
            if !map.is_empty() {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&map);
            }
        }
    }
    out
}

/// Extract the session id, the agent's last text and the total cost from
/// Tokens an agent's model processed, summed over the `step_finish` events of
/// all its turn logs (`<prefix>.turnN.jsonl`): input, output, reasoning and
/// cache reads and writes. Subscription plans report a cost of 0, so this is
/// the measure of an agent's effort.
fn stream_tokens(prefix: &Path) -> u64 {
    let (Some(dir), Some(stem)) = (prefix.parent(), prefix.file_name().and_then(|n| n.to_str())) else {
        return 0;
    };
    let mut total = 0u64;
    for e in std::fs::read_dir(dir).into_iter().flatten().filter_map(|e| e.ok()) {
        let name = e.file_name().to_string_lossy().into_owned();
        if !(name.starts_with(&format!("{stem}.turn")) && name.ends_with(".jsonl")) {
            continue;
        }
        for line in std::fs::read_to_string(e.path()).unwrap_or_default().lines() {
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if v.get("type").and_then(Value::as_str) != Some("step_finish") {
                continue;
            }
            if let Some(t) = v.pointer("/part/tokens") {
                let n = |p: &str| t.pointer(p).and_then(Value::as_u64).unwrap_or(0);
                total += n("/input") + n("/output") + n("/reasoning") + n("/cache/read") + n("/cache/write");
            }
        }
    }
    total
}

/// `opencode run --format json` output (one JSON event per line).
#[cfg(test)]
fn parse_opencode_events(jsonl: &str) -> (Option<String>, String, f64) {
    let (sid, text, cost, _) = parse_opencode_events_ex(jsonl);
    (sid, text, cost)
}

fn parse_opencode_events_ex(jsonl: &str) -> (Option<String>, String, f64, bool) {
    let mut sid = None;
    let mut text = String::new();
    let mut cost = 0.0;
    let mut saw_progress = false;
    for line in jsonl.lines() {
        let Ok(e) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let part = e.get("part").unwrap_or(&Value::Null);
        if let Some(s) = e
            .get("sessionID")
            .or_else(|| part.get("sessionID"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            sid = Some(s.to_owned());
        }
        let etype = e.get("type").and_then(Value::as_str);
        if etype == Some("text")
            && let Some(t) = part.get("text").and_then(Value::as_str)
        {
            if !t.is_empty() {
                saw_progress = true;
            }
            text = t.to_owned();
        }
        if etype == Some("step_finish") {
            saw_progress = true;
        }
        if let Some(c) = part.get("cost").and_then(Value::as_f64) {
            cost += c;
        }
    }
    (sid, text, cost, saw_progress)
}

enum SessionArg<'a> {
    New(&'a str),
    Resume(&'a str),
}

fn wait_all(running: Vec<Running>, results: &mut BTreeMap<String, AgentResult>, shared: &Shared) -> Result<()> {
    // Poll all agents so each one's time is its own, not the time until the
    // agents before it in the list have finished.
    let mut pending = running;
    let mut done: Vec<(Running, f64)> = Vec::new();
    while !pending.is_empty() {
        let mut still = Vec::new();
        for mut r in pending {
            if r.proc.finished()? {
                let secs = r.started.elapsed().as_secs_f64();
                // Report the exit at once, so a crashed or failed agent is
                // visible while the others are still working.
                let v: Value = std::fs::read_to_string(&r.out)
                    .ok()
                    .and_then(|t| serde_json::from_str(&t).ok())
                    .unwrap_or(Value::Null);
                let error = v.get("is_error").and_then(Value::as_bool).unwrap_or(v.is_null());
                let result: String = v
                    .get("result")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .chars()
                    .take(200)
                    .collect();
                if let Ok(mut st) = shared.lock() {
                    // A process that ended without passing the gate will not
                    // change its work again: nobody should wait for it.
                    if let Some(a) = st.agents.get_mut(&r.name)
                        && a.status == Status::Running
                    {
                        a.status = Status::Exited;
                    }
                    st.log(
                        "agent_exit",
                        json!({ "agent": r.name, "error": error, "seconds": secs.round(), "result": result,
                                "stop_reason": v.get("stop_reason") }),
                    );
                }
                done.push((r, secs));
            } else {
                still.push(r);
            }
        }
        pending = still;
        if !pending.is_empty() {
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    }
    for (r, secs) in done {
        let text = std::fs::read_to_string(&r.out).unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let e = results.entry(r.name.clone()).or_default();
        e.name = r.name.clone();
        e.cost_usd += v.get("total_cost_usd").and_then(Value::as_f64).unwrap_or(0.0);
        e.turns += v.get("num_turns").and_then(Value::as_u64).unwrap_or(0);
        e.seconds += secs;
        e.is_error |= v.get("is_error").and_then(Value::as_bool).unwrap_or(v.is_null());
        e.tokens += v.get("tokens").and_then(Value::as_u64).unwrap_or(0);
        if let Some(s) = v.get("session_id").and_then(Value::as_str) {
            e.session_id = s.to_owned();
        }
        if let Some(s) = v.get("result").and_then(Value::as_str) {
            e.result = s.chars().take(600).collect();
        }
        if let Some(s) = v.get("stop_reason").and_then(Value::as_str)
            && !matches!(s, "end_turn" | "stop_sequence" | "tool_use" | "stop" | "completed")
        {
            e.stop_reason = Some(s.to_owned());
        } else if e.is_error
            && let Some(text) = v.get("result").and_then(Value::as_str)
            && let Some(kind) = provider_stop_kind(text)
        {
            // Claude Code reports these as the final result text.
            let msg: String = text.chars().take(160).collect();
            e.stop_reason = Some(reason_with_message(kind, &msg));
        }
    }
    Ok(())
}

fn run_tests(cmd: &str, dir: &Path) -> (bool, String) {
    match crate::shell::run_shell_timeout(cmd, dir, crate::shell::check_timeout()) {
        Ok(o) => {
            let lines: Vec<&str> = o.output.lines().collect();
            let tail = lines[lines.len().saturating_sub(25)..].join("\n");
            (o.ok, tail)
        }
        Err(e) => (false, e.to_string()),
    }
}

struct FailingTaskCheck {
    name: String,
    cmd: String,
    ids: Vec<String>,
    output: String,
}

/// Evaluate every task's `check` command on `dir`, returning `(unique_failure_count,
/// failing_tasks)`.
fn evaluate_task_checks(tasks: &[Task], dir: &Path) -> (usize, Vec<FailingTaskCheck>) {
    let mut all_unique: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut failing_tasks = Vec::new();
    let timeout = crate::shell::check_timeout();
    for t in tasks {
        let Some(cmd) = &t.check else { continue };
        let Ok(o) = crate::shell::run_shell_timeout(cmd, dir, timeout) else {
            continue;
        };
        if o.ok {
            continue;
        }
        let text = o.output;
        let ids: Vec<String> = crate::together::failing_tests(&text).into_iter().collect();
        if ids.is_empty() {
            all_unique.insert(format!("__task_failed__:{}", t.name));
        } else {
            all_unique.extend(ids.iter().cloned());
        }
        failing_tasks.push(FailingTaskCheck {
            name: t.name.clone(),
            cmd: cmd.clone(),
            ids,
            output: text,
        });
    }
    (all_unique.len(), failing_tasks)
}

/// Order in which branches are integrated. With --lean: the order agents
/// (last) finished. During the run each finishing agent receives the code of
/// agents that finished before it, theirs placed first; integrating in another
/// order re-combines the same insertions differently, and the branches that
/// already contain them then conflict (efficiency pilot hy4-effpilot4 run 11:
/// 3 conflicts in dependency order, one union-able overlap in finish order).
/// Agents that never finished follow, in dependency order.
/// `integrate_named_branches` for a `seamlock run`: each agent's branch is
/// `seamlock/{run_id}/{name}`.
pub fn integrate_branches(
    repo: &Repo,
    run_id: &str,
    iwt: &Path,
    integration: &mut Integration,
    allow_union: bool,
) -> Result<Vec<(String, String)>> {
    let branches: BTreeMap<String, String> = integration
        .order
        .iter()
        .map(|name| (name.clone(), format!("seamlock/{run_id}/{name}")))
        .collect();
    integrate_named_branches(repo, &branches, iwt, integration, allow_union)
}

/// Merges each agent's branch (`branch_refs`: agent -> git ref) into the integration worktree `iwt` in
/// `integration.order`, recording unions, adopted trees and conflicts. Returns the integration commit after each
/// clean merge.
pub fn integrate_named_branches(
    repo: &Repo,
    branch_refs: &BTreeMap<String, String>,
    iwt: &Path,
    integration: &mut Integration,
    allow_union: bool,
) -> Result<Vec<(String, String)>> {
    let mut prefix_commits: Vec<(String, String)> = Vec::new();
    // A branch that conflicts at its turn often merges cleanly once the later
    // ones are in (they combined the same places), so what was left out is
    // tried again on the result, as long as that brings another one in.
    let mut turns: std::collections::VecDeque<String> = integration.order.iter().cloned().collect();
    let (mut left_out, mut progress) = (Vec::new(), false);
    while let Some(name) = turns.pop_front().or_else(|| {
        if !std::mem::take(&mut progress) {
            return None;
        }
        turns.extend(left_out.drain(..));
        turns.pop_front()
    }) {
        let name = &name;
        let Some(ref_name) = branch_refs.get(name) else {
            continue;
        };
        let head = repo.rev_parse(ref_name)?;
        if integration.conflicts.contains_key(name)
            && Repo::open(iwt)?
                .rev_parse("HEAD")
                .is_ok_and(|now| repo.is_ancestor(&head, &now))
        {
            continue; // Came in with a later branch: absorbed, see below.
        }
        let msg = format!("integrate agent {name}");
        let mut m = Repo::merge_into(iwt, &head, &msg)?;
        if !m.clean && allow_union {
            // Validated two-sided insertion union: both insertions kept whole,
            // earlier agents first, AST-verified for syntax and zero duplicate defs.
            let files = m.conflicted_files.clone();
            let u = Repo::merge_into_union(iwt, &head, &msg, &files, false, &crate::regions::verify_union)?;
            if u.clean {
                integration.unions.insert(name.clone(), files);
                m = u;
            } else if prefix_commits.iter().all(|(done, _)| {
                branch_refs
                    .get(done)
                    .and_then(|r| repo.rev_parse(r).ok())
                    .is_some_and(|h| repo.is_ancestor(&h, &head))
            }) && adopt_tree(iwt, &head, &msg)?
            {
                // The branch already holds every branch integrated so far: its agent received them during the run
                // (hand-offs, peer merges), combined them and passed its check on that combination. Merging the
                // same branches again only conflicts where the integration combined them differently, so the
                // agent's own verified tree is taken.
                integration.adopted.insert(name.clone(), files);
                m = seamlock_git::MergeIntoOutcome {
                    clean: true,
                    conflicted_files: Vec::new(),
                };
            }
        }
        if m.clean {
            if let Ok(iwt_repo) = Repo::open(iwt)
                && let Ok(sha) = iwt_repo.rev_parse("HEAD")
            {
                prefix_commits.push((name.clone(), sha));
            }
            integration.conflicts.remove(name);
            progress |= !left_out.is_empty();
        } else {
            integration.conflicts.insert(name.clone(), m.conflicted_files);
            left_out.push(name.clone());
        }
    }
    // A conflicted branch whose head ended up in the integration's history
    // anyway (a later branch held it) lost nothing: not a conflict.
    if !integration.conflicts.is_empty()
        && let Ok(iwt_repo) = Repo::open(iwt)
        && let Ok(final_head) = iwt_repo.rev_parse("HEAD")
    {
        let absorbed: Vec<String> = integration
            .conflicts
            .keys()
            .filter(|n| {
                branch_refs
                    .get(*n)
                    .and_then(|r| repo.rev_parse(r).ok())
                    .is_some_and(|h| repo.is_ancestor(&h, &final_head))
            })
            .cloned()
            .collect();
        for n in absorbed {
            if let Some(files) = integration.conflicts.remove(&n) {
                integration.absorbed.insert(n, files);
            }
        }
    }
    Ok(prefix_commits)
}

/// Records `head` merged into the integration worktree with exactly `head`'s tree (both parents kept). Used only when
/// `head` already contains everything integrated before it.
fn adopt_tree(iwt: &Path, head: &str, msg: &str) -> Result<bool> {
    let wt = Repo::open(iwt)?;
    let id = ["-c", "user.name=seamlock", "-c", "user.email=seamlock@localhost"];
    let steps: [Vec<&str>; 3] = [
        [&id[..], &["merge", "--no-ff", "--no-commit", "-s", "ours", head]].concat(),
        vec!["read-tree", "-u", "--reset", head],
        [&id[..], &["commit", "--no-edit", "-m", msg]].concat(),
    ];
    for s in &steps {
        if wt.git(s).is_err() {
            let _ = wt.git(&["merge", "--abort"]);
            let _ = wt.git(&["reset", "--hard", "HEAD"]);
            return Ok(false);
        }
    }
    Ok(true)
}

pub fn integration_order(st: &State) -> Vec<String> {
    let mut order = merge_order(st);
    if st.lean {
        order.sort_by_key(|n| st.agents.get(n).and_then(|a| a.finish_seq).unwrap_or(u64::MAX));
    }
    order
}

/// Order agents so that producers merged into an agent (and contract producers
/// whose symbols an agent depends on) come before it, breaking ties by task rank.
pub fn merge_order(st: &State) -> Vec<String> {
    let mut deps: BTreeMap<String, std::collections::BTreeSet<String>> = BTreeMap::new();
    for (name, a) in &st.agents {
        let mut d = a.merged_producers.clone();
        if let Some(ix) = &a.index {
            for s in ix.symbols() {
                if let Some(p) = st.dir.published_by(&s.id)
                    && p.0 != *name
                    && !st.dir.uses_of(&seamlock_core::AgentId::new(name), &s.id).is_empty()
                {
                    d.insert(p.0.clone());
                }
            }
        }
        deps.insert(name.clone(), d);
    }
    let mut order: Vec<String> = Vec::new();
    let mut left: Vec<String> = st.agents.keys().cloned().collect();
    left.sort_by_key(|n| st.agents.get(n).map(|a| a.rank).unwrap_or(usize::MAX));
    while !left.is_empty() {
        let pos = left
            .iter()
            .position(|a| deps[a].iter().all(|p| order.contains(p) || !st.agents.contains_key(p)))
            .unwrap_or(0);
        order.push(left.remove(pos));
    }
    order
}

pub fn run(cfg: &RunConfig) -> Result<RunReport> {
    if cfg.tasks.is_empty() {
        bail!("no tasks");
    }
    let started = Instant::now();
    let repo = Repo::open(&cfg.repo)?;
    let base = repo.rev_parse(&cfg.base)?;
    let mode_s = format!("{:?}", cfg.mode).to_lowercase();
    let run_id = format!("{}-{mode_s}-{}", live::now_millis() / 1000, &uuid_v4()[..6]);
    let out_abs = if cfg.out_dir.is_absolute() {
        cfg.out_dir.clone()
    } else {
        std::env::current_dir()?.join(&cfg.out_dir)
    };
    let run_dir = out_abs.join(&run_id);
    crate::scratch::set_run_dir(&run_dir);
    if !seamlock_git::merge_file_patience() {
        eprintln!(
            "seamlock: warning: this git is too old for patience-aligned union merges (`git merge-file --diff-algorithm` \
             needs git 2.44 or later); union merges fall back to the default alignment and fail more often. Upgrade git."
        );
    }
    let agents_dir = run_dir.join("agents");
    std::fs::create_dir_all(&agents_dir)?;
    eprintln!(
        "seamlock run {run_id}: {} agents, mode {mode_s}, model {}",
        cfg.tasks.len(),
        cfg.model
    );

    let mut state = State::new(
        repo.clone(),
        base.clone(),
        cfg.mode,
        Some(&run_dir.join("events.jsonl")),
        // Lean: an agent at the finish gate has nothing left to do but wait,
        // so it waits for a live owner instead of taking a turn every
        // `max_wait`; owners that exit are never waited for.
        effective_max_wait(cfg),
    )?;
    let has_real_test_cmd = !cfg.test_cmd.trim().is_empty() && cfg.test_cmd.trim() != "true";
    let fallback_check = (!cfg.no_fallback_check && cfg.mode == Mode::Enforce && cfg.contracts && has_real_test_cmd)
        .then(|| cfg.test_cmd.clone());
    let (wave1_tasks, wave2_tasks) = if cfg.mode == Mode::Enforce && cfg.contracts {
        partition_consumer_waves(&cfg.tasks)
    } else {
        (cfg.tasks.clone(), Vec::new())
    };
    if !wave2_tasks.is_empty() {
        let w1: Vec<&str> = wave1_tasks.iter().map(|t| t.name.as_str()).collect();
        let w2: Vec<&str> = wave2_tasks.iter().map(|t| t.name.as_str()).collect();
        eprintln!(
            "  2-wave consumer DAG: wave 1 = [{}], wave 2 = [{}]",
            w1.join(", "),
            w2.join(", ")
        );
        state.log("wave_plan", json!({ "wave1": w1, "wave2": w2 }));
    }
    let mut worktrees = BTreeMap::new();
    for t in &wave1_tasks {
        let branch = format!("seamlock/{run_id}/{}", t.name);
        let wt = run_dir.join("wt").join(&t.name);
        repo.worktree_add(&wt, &branch, &base)?;
        let _ = crate::scratch::link_deps(&repo, &wt);
        state.add_agent(&t.name, wt.clone(), branch, &t.prompt);
        if let Some(a) = state.agents.get_mut(&t.name) {
            a.check = t.check.clone().or_else(|| fallback_check.clone());
        }
        worktrees.insert(t.name.clone(), wt);
    }
    state.peer_merge = cfg.peer_merge;
    state.contracts = cfg.contracts;
    state.regions = cfg.regions;
    state.file_leases = cfg.file_leases;
    state.overlap_warnings = cfg.overlap_warnings;
    state.all_contracts = cfg.all_contracts;
    state.deliver_notices = cfg.deliver_notices;
    state.enforce_gate = cfg.enforce_gate;
    state.publish_debounce = cfg.publish_debounce;
    state.together = cfg.fails_together.then(|| cfg.test_cmd.clone());
    state.type_check = cfg.type_check;
    state.lean = cfg.lean;
    state.silent_waits = cfg.agent_cli == AgentCli::Opencode;
    if let Some(cmd) = &cfg.merge_driver {
        let resolved = if cmd == "auto" {
            let locator = if cfg!(windows) { "where" } else { "which" };
            Command::new(locator)
                .arg("mergiraf")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
                .then(|| "mergiraf".to_owned())
        } else {
            Some(cmd.clone())
        };
        if let Some(bin) = resolved {
            let driver = format!("{bin} merge --git %O %A %B -s %S -x %X -y %Y -p %P -l %L");
            repo.set_merge_driver("seamlock-structured", &driver, STRUCTURED_MERGE_PATTERNS)?;
        }
    }
    let shared: Shared = Arc::new(Mutex::new(state));
    // Heartbeat: `seamlock watch` tells a live run from a dead one within
    // seconds, however long the agents think between events.
    let beating = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let heartbeat = run_dir.join("heartbeat");
    {
        let (beating, heartbeat) = (beating.clone(), heartbeat.clone());
        std::thread::spawn(move || {
            while beating.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = std::fs::write(&heartbeat, std::process::id().to_string());
                std::thread::sleep(HEARTBEAT);
            }
        });
    }
    // Optional continuous background speculative integration loop (`Alg. 2`).
    if let Some(secs) = cfg.speculative_secs.filter(|&s| s > 0) {
        let (beating_s, shared_s, repo_s, base_s) = (beating.clone(), shared.clone(), repo.clone(), base.clone());
        std::thread::spawn(move || {
            while beating_s.load(std::sync::atomic::Ordering::Relaxed) {
                std::thread::sleep(Duration::from_secs(secs));
                if !beating_s.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                let snaps: Vec<(String, String)> = {
                    let Ok(st) = shared_s.lock() else { continue };
                    merge_order(&st)
                        .into_iter()
                        .filter_map(|n| st.agents.get(&n).and_then(|a| a.snapshot.clone().map(|s| (n, s))))
                        .collect()
                };
                if snaps.len() < 2 {
                    continue;
                }
                let mut cur = base_s.clone();
                let mut unmergeable = Vec::new();
                for (name, snap) in &snaps {
                    match repo_s.virtual_merge_union(&cur, snap, &crate::regions::verify_union) {
                        Ok(Some(m)) => cur = m,
                        _ => unmergeable.push(name.clone()),
                    }
                }
                let (parse_errs, contract_viols) = crate::mrp::verify_merged_contracts(&repo_s, &base_s, &cur);
                if let Ok(mut st) = shared_s.lock() {
                    st.log(
                        "speculative_check",
                        json!({
                            "agents": snaps.len(),
                            "unmergeable": unmergeable,
                            "parse_errors": parse_errs.len(),
                            "contract_violations": contract_viols.len(),
                        }),
                    );
                }
            }
        });
    }
    let any_check = cfg.tasks.iter().any(|t| t.check.is_some()) || fallback_check.is_some();
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?.to_string();
    let _ = std::fs::write(run_dir.join("daemon.addr"), &addr);
    if cfg.mode != Mode::Off || any_check {
        let s = shared.clone();
        std::thread::spawn(move || live::serve(listener, s));
    } else {
        drop(listener);
    }

    // Compute ONE byte-identical shared prefix across Wave 1 parallel agents
    // (Team Scope Roster + Shared Base Repo Snapshot / Global PageRank Map)
    // placed BEFORE each agent's unique ticket prompt so cross-agent KV cache
    // prefixes align and workers skip redundant Steps 1–3 repo exploration.
    let shared_prefix = if cfg.mode == Mode::Enforce && cfg.contracts && !cfg.no_briefing {
        build_shared_prefix(&repo, &base, &wave1_tasks)
    } else {
        String::new()
    };

    // Spawn Wave 1 agents (with a brief 2.5s lead-agent cache warmer when
    // launching multiple OpenCode agents in enforce mode).
    let mut running = Vec::new();
    let mut settings_paths = BTreeMap::new();
    let warm_lead = cfg.mode == Mode::Enforce && cfg.agent_cli == AgentCli::Opencode && wave1_tasks.len() > 1;
    for (idx, t) in wave1_tasks.iter().enumerate() {
        let settings = agents_dir.join(format!("{}.settings.json", t.name));
        std::fs::write(
            &settings,
            serde_json::to_string_pretty(&settings_json(
                cfg,
                &addr,
                &t.name,
                t.check.is_some() || fallback_check.is_some(),
            ))?,
        )?;
        let sid = uuid_v4();
        let initial_prompt = if !shared_prefix.is_empty() {
            format!("{shared_prefix}\n\n---\n\nYour ticket (`{}`):\n\n{}", t.name, t.prompt)
        } else {
            t.prompt.clone()
        };
        running.push(spawn_agent(
            cfg,
            AgentCtx {
                name: &t.name,
                worktree: &worktrees[&t.name],
                settings: &settings,
                shared: &shared,
                addr: &addr,
            },
            &initial_prompt,
            SessionArg::New(&sid),
            &agents_dir,
            0,
        )?);
        settings_paths.insert(t.name.clone(), settings);
        eprintln!("  started agent {} (session {sid})", t.name);
        if warm_lead && idx == 0 {
            let lead_log = agents_dir.join(format!("{}.0.turn1.jsonl", t.name));
            let warm_start = Instant::now();
            while warm_start.elapsed() < Duration::from_millis(2500) {
                if std::fs::metadata(&lead_log).is_ok_and(|m| m.len() > 128) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    let mut results: BTreeMap<String, AgentResult> = BTreeMap::new();
    wait_all(running, &mut results, &shared)?;
    eprintln!("  all agents finished their first turn");

    // Coherence pass: resume agents that became stale after they finished.
    if cfg.mode == Mode::Enforce {
        for round in 1..=cfg.resume_rounds {
            let mut resumes = Vec::new();
            {
                let mut st = shared.lock().expect("state");
                let names: Vec<String> = st.agents.keys().cloned().collect();
                for n in names {
                    if let Some(msg) = st.needs_resume(&n) {
                        let sid = results.get(&n).map(|r| r.session_id.clone()).unwrap_or_default();
                        // Lean: first ask the finish gate on the agent's
                        // behalf. It merges the changed contract's finished
                        // code, re-checks the call sites and runs the
                        // acceptance check; the agent is resumed only if the
                        // gate holds it, with the gate's reason.
                        let msg = if cfg.lean {
                            drop(st);
                            let (out, _) = live::handle(&shared, &n, "Stop", &json!({ "session_id": sid }));
                            st = shared.lock().expect("state");
                            if out.trim().is_empty() {
                                st.log("contract_resume_skipped", json!({ "agent": n, "round": round }));
                                if let Some(a) = st.agents.get_mut(&n) {
                                    a.status = Status::Finished;
                                }
                                continue;
                            }
                            let reason = serde_json::from_str::<Value>(&out)
                                .ok()
                                .and_then(|v| v.get("reason").and_then(Value::as_str).map(str::to_owned))
                                .unwrap_or_default();
                            if reason.is_empty() {
                                msg
                            } else {
                                format!("{msg}\n{reason}")
                            }
                        } else {
                            msg
                        };
                        if !sid.is_empty() {
                            if let Some(a) = st.agents.get_mut(&n) {
                                a.status = Status::Running;
                            }
                            st.log("resume", json!({ "agent": n, "round": round }));
                            resumes.push((n, sid, msg));
                        }
                    }
                }
            }
            if resumes.is_empty() {
                break;
            }
            let mut running = Vec::new();
            for (n, sid, msg) in &resumes {
                eprintln!("  resuming agent {n} (round {round})");
                running.push(spawn_agent(
                    cfg,
                    AgentCtx {
                        name: n,
                        worktree: &worktrees[n],
                        settings: &settings_paths[n],
                        shared: &shared,
                        addr: &addr,
                    },
                    msg,
                    SessionArg::Resume(sid),
                    &agents_dir,
                    round,
                )?);
                results.entry(n.clone()).or_default().resumed += 1;
            }
            wait_all(running, &mut results, &shared)?;
        }
    }

    // Commit each agent's work (only if dirty).
    for (name, wt) in &worktrees {
        Repo::commit_if_dirty(wt, &format!("agent {name}: final work"))?;
    }

    // Integrate in dependency order with verified union merge and batch-and-bisect.
    let order = {
        let st = shared.lock().expect("state");
        integration_order(&st)
    };
    let mut integration = Integration {
        order,
        ..Default::default()
    };
    let iwt = run_dir.join("wt").join("_integration");
    repo.worktree_add(&iwt, &format!("seamlock/{run_id}/integration"), &base)?;
    let _ = crate::scratch::link_deps(&repo, &iwt);
    let allow_union = cfg.regions || (cfg.mode == Mode::Enforce && cfg.contracts);
    let mut prefix_commits = integrate_branches(&repo, &run_id, &iwt, &mut integration, allow_union)?;

    // Wave 2 (downstream consumer tickets): branch directly from Wave 1's
    // integrated head so consumers see every finalized Wave-1 type, API, and
    // schema on Step 1 with zero duplicate symbols and zero handoff churn.
    if !wave2_tasks.is_empty() {
        let wave1_clean = integration.conflicts.is_empty();
        let wave1_head = if wave1_clean {
            Repo::open(&iwt)?.rev_parse("HEAD")?
        } else {
            base.clone()
        };
        let wave1_revs: Vec<(String, String)> = if wave1_clean {
            wave1_tasks
                .iter()
                .filter_map(|t| {
                    repo.rev_parse(&format!("seamlock/{run_id}/{}", t.name))
                        .ok()
                        .map(|h| (t.name.clone(), h))
                })
                .collect()
        } else {
            Vec::new()
        };
        let wave2_prefix = if cfg.mode == Mode::Enforce && cfg.contracts && !cfg.no_briefing {
            build_shared_prefix(&repo, &wave1_head, &wave2_tasks)
        } else {
            String::new()
        };
        let mut wave2_running = Vec::new();
        for t in &wave2_tasks {
            let branch = format!("seamlock/{run_id}/{}", t.name);
            let wt = run_dir.join("wt").join(&t.name);
            repo.worktree_add(&wt, &branch, &wave1_head)?;
            let _ = crate::scratch::link_deps(&repo, &wt);
            {
                let mut st = shared.lock().expect("state");
                st.add_agent(&t.name, wt.clone(), branch, &t.prompt);
                if let Some(a) = st.agents.get_mut(&t.name) {
                    a.base = wave1_head.clone();
                    a.check = t.check.clone().or_else(|| fallback_check.clone());
                    for (pn, ph) in &wave1_revs {
                        a.merged_producers.insert(pn.clone());
                        a.merged_revs.insert(pn.clone(), ph.clone());
                    }
                }
            }
            worktrees.insert(t.name.clone(), wt);
            let settings = agents_dir.join(format!("{}.settings.json", t.name));
            std::fs::write(
                &settings,
                serde_json::to_string_pretty(&settings_json(
                    cfg,
                    &addr,
                    &t.name,
                    t.check.is_some() || fallback_check.is_some(),
                ))?,
            )?;
            let sid = uuid_v4();
            let initial_prompt = if !wave2_prefix.is_empty() {
                format!(
                    "{wave2_prefix}\n\n---\n\nAll upstream teammates' work is already merged in this worktree.\n\nYour ticket (`{}`):\n\n{}",
                    t.name, t.prompt
                )
            } else {
                format!(
                    "All upstream teammates' work is already merged in this worktree.\n\n{}",
                    t.prompt
                )
            };
            wave2_running.push(spawn_agent(
                cfg,
                AgentCtx {
                    name: &t.name,
                    worktree: &worktrees[&t.name],
                    settings: &settings,
                    shared: &shared,
                    addr: &addr,
                },
                &initial_prompt,
                SessionArg::New(&sid),
                &agents_dir,
                0,
            )?);
            settings_paths.insert(t.name.clone(), settings);
            eprintln!("  started wave-2 agent {} (session {sid})", t.name);
        }
        wait_all(wave2_running, &mut results, &shared)?;
        for t in &wave2_tasks {
            if let Some(wt) = worktrees.get(&t.name) {
                Repo::commit_if_dirty(wt, &format!("agent {}: final work", t.name))?;
            }
        }
        let mut wave2_int = Integration {
            order: wave2_tasks.iter().map(|t| t.name.clone()).collect(),
            ..Default::default()
        };
        let w2_commits = integrate_branches(&repo, &run_id, &iwt, &mut wave2_int, allow_union)?;
        integration.order.extend(wave2_int.order);
        integration.conflicts.extend(wave2_int.conflicts);
        integration.unions.extend(wave2_int.unions);
        integration.adopted.extend(wave2_int.adopted);
        prefix_commits.extend(w2_commits);
    }

    // Post-integration acceptance verification pass (enforce mode): once all
    // parallel features are merged together, cross-ticket dependencies are
    // satisfied. Works both with explicit per-ticket `t.check` commands AND
    // zero-config with a single project-wide `--test-cmd` (using O(log k)
    // prefix bisection to target the culprit agent), guarded by a strict
    // monotonic test-improvement ratchet.
    let explicit_checks = cfg.tasks.iter().any(|t| t.check.is_some());
    if cfg.mode == Mode::Enforce
        && cfg.contracts
        && cfg.enforce_gate
        && cfg.resume_rounds > 0
        && integration.conflicts.is_empty()
        && (explicit_checks || (!cfg.no_fallback_check && has_real_test_cmd))
    {
        let check_targets: Vec<Task> = if explicit_checks {
            cfg.tasks.clone()
        } else {
            let probe = vec![Task {
                name: prefix_commits
                    .last()
                    .map(|(n, _)| n.clone())
                    .unwrap_or_else(|| cfg.tasks[0].name.clone()),
                prompt: String::new(),
                check: Some(cfg.test_cmd.clone()),
            }];
            let (probe_fails, _) = evaluate_task_checks(&probe, &iwt);
            if probe_fails == 0 {
                Vec::new()
            } else {
                let culprit = crate::mrp::bisect_prefix_failure(&repo, &prefix_commits, &cfg.test_cmd)
                    .or_else(|| prefix_commits.last().map(|(n, _)| n.clone()))
                    .unwrap_or_else(|| cfg.tasks[0].name.clone());
                vec![Task {
                    name: culprit,
                    prompt: String::new(),
                    check: Some(cfg.test_cmd.clone()),
                }]
            }
        };
        // Repair rounds: Round 1 picks ONE primary failing ticket (most failures
        // first) in a fresh compact session with related failure summaries, so
        // shared cross-ticket root causes are fixed in a single cheap pass instead
        // of waking N sessions that discard N-1 repairs. If independent per-ticket
        // failures still remain in Round 2+, all remaining failing tickets run in
        // parallel in fresh compact sessions so every ticket gets repaired.
        let (mut cur_failures, mut failing) = evaluate_task_checks(&check_targets, &iwt);
        let mut attempts: BTreeMap<String, u32> = BTreeMap::new();
        for round in 1..=POST_MERGE_ROUNDS {
            if cur_failures == 0 {
                break;
            }
            let Ok(iwt_repo) = Repo::open(&iwt) else { break };
            let Ok(prev_iwt_head) = iwt_repo.rev_parse("HEAD") else {
                break;
            };
            failing.sort_by(|a, b| b.ids.len().cmp(&a.ids.len()).then_with(|| a.name.cmp(&b.name)));
            let (selected, other_failures) = if round == 1 && failing.len() > 1 {
                if let Some(pos) = failing.iter().position(|ft| {
                    attempts.get(&ft.name).copied().unwrap_or(0) < POST_MERGE_ATTEMPTS
                        && worktrees.contains_key(&ft.name)
                        && results.get(&ft.name).is_some_and(|r| !r.session_id.is_empty())
                }) {
                    let primary = failing.remove(pos);
                    (vec![primary], std::mem::take(&mut failing))
                } else {
                    break;
                }
            } else {
                (std::mem::take(&mut failing), Vec::new())
            };
            let mut repairs: Vec<(String, String)> = Vec::new();
            let mut running = Vec::new();
            for ft in selected {
                let task_name = ft.name;
                if attempts.get(&task_name).copied().unwrap_or(0) >= POST_MERGE_ATTEMPTS {
                    continue;
                }
                let Some(wt) = worktrees.get(&task_name) else {
                    continue;
                };
                if results.get(&task_name).is_none_or(|r| r.session_id.is_empty()) {
                    continue;
                }
                let Ok(prev_wt_head) = repo.rev_parse(&format!("seamlock/{run_id}/{task_name}")) else {
                    continue;
                };
                // The agent's branch is already in the integrated head, so this
                // brings in every teammate's code without conflicts.
                let Ok(m_in) = Repo::merge_into(
                    wt,
                    &prev_iwt_head,
                    &format!("seamlock: bring integrated codebase into {task_name} for final verification"),
                ) else {
                    continue;
                };
                if !m_in.clean {
                    continue;
                }
                let failing_ids = ft.ids;
                {
                    let mut st = shared.lock().expect("state");
                    let peer_revs: BTreeMap<String, String> = st
                        .agents
                        .iter()
                        .filter(|(n, _)| *n != &task_name)
                        .filter_map(|(n, a)| st.repo.rev_parse(&a.branch).ok().map(|h| (n.clone(), h)))
                        .collect();
                    if let Some(a) = st.agents.get_mut(&task_name) {
                        a.base = prev_iwt_head.clone();
                        a.status = Status::Running;
                        a.check_failures = None;
                        a.stats.check_blocks = 0;
                        a.peer_check_blocks = 0;
                        for (pn, ph) in peer_revs {
                            a.merged_producers.insert(pn.clone());
                            a.merged_revs.insert(pn, ph);
                        }
                    }
                    st.log(
                        "post_merge_resume",
                        json!({
                            "agent": task_name,
                            "round": round,
                            "failures": failing_ids.len().max(1),
                            "total_failures": cur_failures,
                        }),
                    );
                }
                let check_cmd = ft.cmd;
                let mut msg = format!(
                    "[seamlock] All parallel teammates' branches have now been integrated into your worktree, \
                     so every teammate's feature is present.\n\
                     Your ticket's check (`{check_cmd}`) still has {} failing test(s):\n",
                    failing_ids.len().max(1)
                );
                for id in failing_ids.iter().take(20) {
                    msg.push_str(&format!("  {id}\n"));
                }
                msg.push_str(&format!(
                    "Assertion details:\n{}\n",
                    live::assertion_excerpt(&ft.output, 30)
                ));
                if !other_failures.is_empty() {
                    msg.push_str("\nRelated failing checks on the integrated tree (often the same root cause):\n");
                    for of in other_failures.iter().take(4) {
                        let sample: Vec<&str> = of.ids.iter().take(5).map(String::as_str).collect();
                        msg.push_str(&format!(
                            "  - {} ({} failing, `{}`): {}\n",
                            of.name,
                            of.ids.len().max(1),
                            of.cmd,
                            sample.join(", ")
                        ));
                    }
                }
                let verify_cmd =
                    if !other_failures.is_empty() && !cfg.test_cmd.trim().is_empty() && cfg.test_cmd.trim() != "true" {
                        cfg.test_cmd.as_str()
                    } else {
                        check_cmd.as_str()
                    };
                msg.push_str(&format!(
                    "\nFix these remaining integration failure(s) carefully without breaking any teammate's tests, \
                     verify with `{verify_cmd}`, then finish."
                ));
                eprintln!("  reconciling integrated checks via {task_name} (round {round}, {cur_failures} failing)");
                let fresh_sid = uuid_v4();
                let ticket = cfg
                    .tasks
                    .iter()
                    .find(|t| t.name == task_name)
                    .map(|t| t.prompt.as_str())
                    .unwrap_or("");
                let prompt = format!(
                    "You implemented ticket `{task_name}` in this repository (all teammates' work is now merged in this worktree):\n\n{ticket}\n\n{msg}"
                );
                running.push(spawn_agent(
                    cfg,
                    AgentCtx {
                        name: &task_name,
                        worktree: wt,
                        settings: &settings_paths[&task_name],
                        shared: &shared,
                        addr: &addr,
                    },
                    &prompt,
                    SessionArg::New(&fresh_sid),
                    &agents_dir,
                    cfg.resume_rounds + round,
                )?);
                *attempts.entry(task_name.clone()).or_default() += 1;
                results.entry(task_name.clone()).or_default().resumed += 1;
                repairs.push((task_name, prev_wt_head));
            }
            if running.is_empty() {
                break;
            }
            wait_all(running, &mut results, &shared)?;

            for (task_name, prev_wt_head) in repairs {
                let wt = &worktrees[&task_name];
                let _ = Repo::commit_if_dirty(wt, &format!("agent {task_name}: post-integration reconciliation"));
                let Ok(new_wt_head) = repo.rev_parse(&format!("seamlock/{run_id}/{task_name}")) else {
                    continue;
                };
                let Ok(before) = iwt_repo.rev_parse("HEAD") else { break };
                let msg = format!("seamlock: integrate post-merge fix from {task_name}");
                let mut merged = Repo::merge_into(&iwt, &new_wt_head, &msg);
                if allow_union
                    && let Ok(o) = &merged
                    && !o.clean
                {
                    let files = o.conflicted_files.clone();
                    merged =
                        Repo::merge_into_union(&iwt, &new_wt_head, &msg, &files, false, &crate::regions::verify_union);
                }
                let (kept, next_failing) = match merged {
                    Ok(m) if m.clean => {
                        let (after, after_failing) = evaluate_task_checks(&check_targets, &iwt);
                        let better = after < cur_failures;
                        if better {
                            cur_failures = after;
                            (true, Some(after_failing))
                        } else {
                            (false, None)
                        }
                    }
                    _ => (false, None),
                };
                shared.lock().expect("state").log(
                    "post_merge_repair",
                    json!({ "agent": task_name, "round": round, "kept": kept, "failures": cur_failures }),
                );
                if kept {
                    if let Ok(sha) = iwt_repo.rev_parse("HEAD") {
                        prefix_commits.push((task_name, sha));
                    }
                    if let Some(nf) = next_failing {
                        failing = nf;
                    }
                } else {
                    let _ = iwt_repo.git(&["reset", "--hard", &before]);
                    if let Ok(wt_repo) = Repo::open(wt) {
                        let _ = wt_repo.git(&["reset", "--hard", &prev_wt_head]);
                    }
                    failing = evaluate_task_checks(&check_targets, &iwt).1;
                }
            }
        }
    }

    for (name, wt) in &worktrees {
        let (ok, _) = run_tests(&cfg.test_cmd, wt);
        results.entry(name.clone()).or_default().tests_alone_passed = Some(ok);
    }
    {
        let st = shared.lock().expect("state");
        for (name, r) in results.iter_mut() {
            if let Some(a) = st.agents.get(name) {
                r.notices_delivered = a.stats.notices_delivered;
                r.gate_blocks = a.stats.gate_blocks;
                r.check_blocks = a.stats.check_blocks;
                r.merges = a.stats.merges.clone();
                r.merge_conflicts = a.stats.merge_conflicts.clone();
            }
        }
    }
    let (ok, tail) = run_tests(&cfg.test_cmd, &iwt);
    integration.tests_passed = ok && integration.conflicts.is_empty();
    integration.suite_passed = Some(ok);
    // Every ticket's acceptance check must also hold on the merged code.
    let explicit: Vec<Task> = cfg.tasks.iter().filter(|t| t.check.is_some()).cloned().collect();
    if !explicit.is_empty() && integration.conflicts.is_empty() {
        let (_, failing) = evaluate_task_checks(&explicit, &iwt);
        integration.ticket_checks = explicit
            .iter()
            .map(|t| (t.name.clone(), !failing.iter().any(|f| f.name == t.name)))
            .collect();
    }
    integration.tests_output_tail = tail;
    if !ok && crate::mrp::fails_without_branches(&repo, &base, &cfg.test_cmd, &integration.tests_output_tail) {
        integration.tests_output_tail = format!(
            "{}\n{}",
            crate::mrp::FAILS_WITHOUT_BRANCHES,
            integration.tests_output_tail
        );
    } else if !ok && integration.conflicts.is_empty() && prefix_commits.len() > 1 {
        integration.bisected_culprit = crate::mrp::bisect_prefix_failure(&repo, &prefix_commits, &cfg.test_cmd);
    }
    let integrated_commit = Repo::open(&iwt).and_then(|r| r.rev_parse("HEAD")).ok();
    let mrp_type_check = if cfg.type_check && integration.conflicts.is_empty() {
        crate::typecheck::run_type_check_diff(&repo, &base, &iwt)
    } else {
        None
    };

    let agents: Vec<AgentResult> = results.into_values().collect();
    let report = RunReport {
        run_id,
        mode: cfg.mode,
        model: cfg.model.clone(),
        base,
        total_cost_usd: agents.iter().map(|a| a.cost_usd).sum(),
        agents,
        integration,
        wall_seconds: started.elapsed().as_secs_f64(),
        run_dir: run_dir.clone(),
    };
    if cfg.agent_cli == AgentCli::Opencode {
        for t in &cfg.tasks {
            cleanup_isolated_opencode_env(&format!("{}-{name}", report.run_id, name = t.name));
        }
    }
    beating.store(false, std::sync::atomic::Ordering::Relaxed);
    let _ = std::fs::remove_file(&heartbeat);
    let _ = std::fs::remove_file(run_dir.join("daemon.addr"));
    std::fs::write(run_dir.join("report.json"), serde_json::to_string_pretty(&report)?)?;
    std::fs::write(run_dir.join("report.md"), render(&report))?;
    let mrp = crate::mrp::build_mrp_for_run(
        &repo,
        &report,
        integrated_commit,
        report.integration.bisected_culprit.clone(),
        mrp_type_check,
    );
    std::fs::write(run_dir.join("mrp.json"), serde_json::to_string_pretty(&mrp)?)?;
    std::fs::write(run_dir.join("mrp.md"), crate::mrp::render_mrp_markdown(&mrp))?;
    Ok(report)
}

/// The run's model, or a plain statement that none was pinned.
pub fn model_label(model: &str) -> &str {
    if model.is_empty() {
        "agent CLI default (not pinned: pass a model to know and control which one runs)"
    } else {
        model
    }
}

/// A warning block listing agents whose provider stopped them, so a partial
/// result is never mistaken for a finished one. Empty when none stopped.
pub fn stopped_early_section(agents: &[AgentResult]) -> String {
    let stopped: Vec<&AgentResult> = agents.iter().filter(|a| a.stop_reason.is_some()).collect();
    if stopped.is_empty() {
        return String::new();
    }
    let mut s = format!(
        "> **{} of {} agents stopped before finishing: their model provider refused to continue. \
         Their work is incomplete.** Fix the provider (log in, add credits, or pass another `model`), \
         then resume or re-run them.\n>\n",
        stopped.len(),
        agents.len()
    );
    for a in stopped {
        s.push_str(&format!(
            "> - `{}`: {}\n",
            a.name,
            a.stop_reason.as_deref().unwrap_or_default()
        ));
    }
    s.push('\n');
    s
}

/// One line on the integration result that says why it failed.
pub fn integration_verdict(i: &Integration) -> String {
    if i.tests_passed {
        return "all tests PASS".into();
    }
    if !i.conflicts.is_empty() {
        let names: Vec<&str> = i.conflicts.keys().map(String::as_str).collect();
        let suite = match i.suite_passed {
            Some(true) => "the tests PASS on the branches that did merge",
            Some(false) => "the tests also FAIL on the branches that did merge",
            None => "the tests ran only on the branches that did merge",
        };
        return format!(
            "FAIL: {} branch(es) could not be merged ({}); {suite}",
            names.len(),
            names.join(", ")
        );
    }
    "FAIL: the tests fail on the merged code".into()
}

/// Token counts in a short human form (`12.3k`, `4.56M`).
fn fmt_tokens(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.2}M", n as f64 / 1e6),
    }
}

pub fn render(r: &RunReport) -> String {
    let tokens: u64 = r.agents.iter().map(|a| a.tokens).sum();
    let mut s = format!(
        "# Seamlock run {}\n\nmode **{:?}**, model `{}`, wall time {:.0}s, total cost ${:.4}{}\n\n",
        r.run_id,
        r.mode,
        model_label(&r.model),
        r.wall_seconds,
        r.total_cost_usd,
        if tokens > 0 {
            format!(
                ", {} tokens{}",
                fmt_tokens(tokens),
                if r.total_cost_usd == 0.0 {
                    " (cost $0: the provider reported no per-token cost, e.g. a subscription or free plan)"
                } else {
                    ""
                }
            )
        } else {
            String::new()
        }
    );
    s.push_str(&stopped_early_section(&r.agents));
    s.push_str("| agent | turns | time | cost | tokens | notices | gate blocks | merged | resumed | tests alone |\n|---|---|---|---|---|---|---|---|---|---|\n");
    for a in &r.agents {
        s.push_str(&format!(
            "| {} | {} | {:.0}s | ${:.4} | {} | {} | {} | {} | {} | {} |\n",
            a.name,
            a.turns,
            a.seconds,
            a.cost_usd,
            if a.tokens > 0 { fmt_tokens(a.tokens) } else { "-".into() },
            a.notices_delivered,
            a.gate_blocks,
            if a.merges.is_empty() {
                "-".into()
            } else {
                a.merges.join(", ")
            },
            a.resumed,
            match a.tests_alone_passed {
                Some(true) => "pass",
                Some(false) => "FAIL",
                None => "-",
            }
        ));
    }
    s.push_str(&format!(
        "\n**Integration** (order: {}): {}\n",
        r.integration.order.join(" -> "),
        integration_verdict(&r.integration)
    ));
    for (a, files) in &r.integration.conflicts {
        s.push_str(&format!("- merge conflict integrating {a}: {}\n", files.join(", ")));
    }
    s.push_str(&format!("\n```text\n{}\n```\n", r.integration.tests_output_tail));
    for a in &r.agents {
        s.push_str(&format!("\n### {} says\n\n{}\n", a.name, a.result.trim()));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_finished_turn_only_waiting_for_a_leftover_command_is_over() {
        let stop = r#"{"type":"step_finish","part":{"reason":"stop"}}"#;
        let tools = r#"{"type":"step_finish","part":{"reason":"tool-calls"}}"#;
        let wait = r#"{"type":"background_wait","jobs":[{"id":"sh_1","kind":"shell","title":"find /"}]}"#;
        let start = r#"{"type":"step_start","part":{}}"#;
        assert!(only_waits_for_leftovers(&format!("{start}\n{stop}\n{wait}\n")));
        assert!(only_waits_for_leftovers(&format!("{stop}\n{wait}\n{wait}\n")));
        // Still working: mid-turn, or the command ended and the AI goes on.
        assert!(!only_waits_for_leftovers(&format!("{tools}\n{wait}\n")));
        assert!(!only_waits_for_leftovers(&format!("{stop}\n{wait}\n{start}\n")));
        assert!(!only_waits_for_leftovers(&format!("{start}\n{stop}\n")));
        assert!(!only_waits_for_leftovers(""));
    }

    #[test]
    fn unreachable_host_is_read_from_the_error() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("a.0.turn1.jsonl");
        std::fs::write(
            &log,
            "{\"type\":\"step_start\"}\n{\"type\":\"error\",\"error\":{\"message\":\"getaddrinfo ENOTFOUND opencode.ai\"}}\n",
        )
        .unwrap();
        assert_eq!(unreachable_host(&log).as_deref(), Some("opencode.ai"));
        std::fs::write(&log, "{\"type\":\"error\",\"error\":{\"message\":\"ECONNRESET\"}}\n").unwrap();
        assert_eq!(unreachable_host(&log), None);
    }

    #[test]
    fn gate_turns_use_the_gate_model() {
        assert_eq!(turn_model("m", "m#none", false, 1), "m");
        assert_eq!(turn_model("m", "m#none", false, 2), "m#none");
        assert_eq!(turn_model("m", "m#none", true, 1), "m#none");
    }

    #[test]
    fn opencode_events_skip_empty_session_ids() {
        let startup_failure = r#"{"type":"error","sessionID":"","error":{"message":"Standalone server exited before reporting readiness"}}"#;
        let (sid, text, cost) = parse_opencode_events(startup_failure);
        assert_eq!(sid, None);
        assert!(text.is_empty());
        assert_eq!(cost, 0.0);
        assert!(startup_failure.contains(OPENCODE_START_FAILURE));

        let ok = concat!(
            r#"{"type":"text","sessionID":"ses_1","part":{"sessionID":"ses_1","text":"done"}}"#,
            "\n",
            r#"{"type":"step_finish","part":{"sessionID":"ses_1","cost":0.25}}"#,
        );
        assert_eq!(
            parse_opencode_events(ok),
            (Some("ses_1".to_owned()), "done".to_owned(), 0.25)
        );
    }
}

#[cfg(test)]
mod transport_tests {
    use super::*;

    #[test]
    fn detects_a_turn_that_ended_on_a_network_error() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.jsonl");
        std::fs::write(
            &p,
            "{\"type\":\"step_finish\"}\n{\"type\":\"error\",\"error\":{\"type\":\"provider.transport\",\"message\":\"getaddrinfo ENOTFOUND opencode.ai\"}}\n",
        )
        .unwrap();
        assert!(ended_on_transport_error(&p));
        // Recovered: progress after the error.
        std::fs::write(
            &p,
            "{\"type\":\"error\",\"error\":{\"message\":\"ECONNRESET\"}}\n{\"type\":\"step_finish\"}\n",
        )
        .unwrap();
        assert!(!ended_on_transport_error(&p));
        // Other errors are the agent's outcome.
        std::fs::write(
            &p,
            "{\"type\":\"error\",\"error\":{\"message\":\"context length exceeded\"}}\n",
        )
        .unwrap();
        assert!(!ended_on_transport_error(&p));
    }
}

#[cfg(test)]
mod provider_stop_tests {
    use super::*;

    #[test]
    fn quota_and_login_errors_are_recognised_with_the_provider_message() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("a.turn1.jsonl");
        std::fs::write(
            &log,
            concat!(
                r#"{"type":"text","part":{"text":"Now let's run the typecheck:"}}"#,
                "\n",
                r#"{"type":"error","error":{"type":"provider.free-limit","message":"Free usage limit reached. Connect a provider or subscribe to OpenCode Go to keep going, or switch models.","status":429}}"#,
                "\n"
            ),
        )
        .unwrap();
        let r = provider_stop_reason(&log).unwrap();
        assert!(
            r.starts_with("provider quota reached: Free usage limit reached."),
            "{r}"
        );

        assert_eq!(
            provider_stop_kind("Invalid API key · Please run /login"),
            Some("provider login failed")
        );
        assert_eq!(
            provider_stop_kind("Credit balance is too low"),
            Some("provider out of credits")
        );
    }

    #[test]
    fn tokens_are_summed_over_all_turn_logs() {
        let dir = tempfile::tempdir().unwrap();
        let step = |i, o, r, cr| {
            format!(
                r#"{{"type":"step_finish","part":{{"cost":0,"tokens":{{"input":{i},"output":{o},"reasoning":{r},"cache":{{"read":{cr},"write":0}}}}}}}}"#
            )
        };
        std::fs::write(
            dir.path().join("a.0.turn1.jsonl"),
            format!("{}\n{}\n", step(100, 10, 5, 1000), step(50, 5, 0, 0)),
        )
        .unwrap();
        std::fs::write(dir.path().join("a.0.turn2.jsonl"), step(7, 3, 0, 0)).unwrap();
        std::fs::write(dir.path().join("b.0.turn1.jsonl"), step(999, 0, 0, 0)).unwrap();
        assert_eq!(
            stream_tokens(&dir.path().join("a.0")),
            100 + 10 + 5 + 1000 + 50 + 5 + 7 + 3
        );
        assert_eq!(fmt_tokens(1180), "1.2k");
    }

    #[test]
    fn unavailable_models_are_provider_stops() {
        assert_eq!(
            provider_stop_kind(r#"{"type":"provider.no-route","message":"Model unavailable: opencode-go/x"}"#),
            Some("model unavailable")
        );
    }

    #[test]
    fn transport_and_ordinary_errors_are_not_provider_stops() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("a.turn1.jsonl");
        std::fs::write(
            &log,
            r#"{"type":"error","error":{"type":"provider.transport","message":"getaddrinfo ENOTFOUND opencode.ai"}}"#,
        )
        .unwrap();
        assert_eq!(provider_stop_reason(&log), None);
        assert_eq!(provider_stop_kind("tests failed: 3 errors"), None);
    }

    #[test]
    fn consumer_wave_partition_handles_fullstack_composite_parsers_and_disjoint_tasks() {
        let mk = |name: &str, prompt: &str| Task {
            name: name.into(),
            prompt: prompt.into(),
            check: None,
        };
        let fullstack = vec![
            mk("users-and-teams", "Add user and team endpoints and SQL tables."),
            mk("issues-crud", "Add issues CRUD endpoints and status transitions."),
            mk("comments-activity", "Add comments and activity log on issues."),
            mk("sla-escalation", "Add SLA policies and escalation alerts."),
            mk("search-metrics", "Add issue search and dashboard metrics."),
            mk(
                "frontend-workflows",
                "Build frontend store and workflows combining users, issues, comments, SLA alerts, and metrics overview.",
            ),
        ];
        let (w1, w2) = partition_consumer_waves(&fullstack);
        assert_eq!(w1.len(), 5);
        assert_eq!(w2.len(), 1);
        assert_eq!(w2[0].name, "frontend-workflows");

        // The frontend posts comments, so the comments ticket does not wait
        // with it, although it names three others and would have.
        let mut chained = fullstack.clone();
        chained[2].prompt = "Add comments and an activity log on issues, for the users of a team; show search metrics in the frontend and to API \
                             clients."
            .into();
        chained[5].prompt =
            "Build the frontend store and workflows: create an issue, post the first comment, show users, \
                             SLA alerts and metrics."
                .into();
        let (w1, w2) = partition_consumer_waves(&chained);
        assert!(w1.iter().any(|t| t.name == "comments-activity"));
        assert_eq!(w2.len(), 1);
        assert_eq!(w2[0].name, "frontend-workflows");

        let parser_suite = vec![
            mk("headings", "Implement ATX and setext headings."),
            mk("lists", "Implement bullet and ordered lists."),
            mk("blockquotes", "Implement block quotes."),
            mk(
                "link-refs",
                "Implement link reference definitions so that reference links can use them.",
            ),
            mk("emphasis", "Implement emphasis and strong emphasis."),
            mk("links", "Implement inline and reference links with nested emphasis."),
            mk(
                "images-autolinks",
                "Implement images (inline and reference forms) and autolinks.",
            ),
            mk("code-spans", "Implement inline code spans."),
        ];
        let (pw1, pw2) = partition_consumer_waves(&parser_suite);
        let pw2_names: Vec<&str> = pw2.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(pw1.len(), 6);
        assert_eq!(pw2_names, vec!["links", "images-autolinks"]);

        let disjoint = vec![
            mk("billing", "Add Stripe checkout endpoint."),
            mk("emails", "Add welcome email templates."),
            mk("avatars", "Add avatar upload to S3."),
            mk("logging", "Add structured JSON request logging."),
        ];
        let (dw1, dw2) = partition_consumer_waves(&disjoint);
        assert_eq!(dw1.len(), 4);
        assert!(dw2.is_empty());
    }

    #[test]
    fn zero_step_opencode_startup_errors_retry_fresh_without_latching_session() {
        let sqlite_err = r#"{"type":"error","sessionID":"ses_dead","error":{"type":"unknown","message":"Failed to execute statement"}}"#;
        let (sid, text, _, saw_progress) = parse_opencode_events_ex(sqlite_err);
        assert_eq!(sid.as_deref(), Some("ses_dead"));
        assert!(text.is_empty());
        assert!(!saw_progress);
        assert!(opencode_startup_transient(sqlite_err, saw_progress, None));
        assert!(!opencode_startup_transient(sqlite_err, saw_progress, Some("ses_prev")));

        let ok_turn = concat!(
            r#"{"type":"step_finish","sessionID":"ses_ok","part":{"cost":0.01}}"#,
            "\n",
            r#"{"type":"text","sessionID":"ses_ok","part":{"text":"done"}}"#
        );
        let (sid2, text2, _, saw_progress2) = parse_opencode_events_ex(ok_turn);
        assert_eq!(sid2.as_deref(), Some("ses_ok"));
        assert_eq!(text2, "done");
        assert!(saw_progress2);
        assert!(!opencode_startup_transient(ok_turn, saw_progress2, None));
    }
}

#[cfg(test)]
mod opencode_path_tests {
    /// An AI that takes the project folder for its workspace is led back into
    /// its own worktree; what is not its business stays as it is.
    #[test]
    fn paths_into_the_project_folder_are_led_back_into_the_worktree() {
        let node = std::process::Command::new("node").arg("--version").output();
        if !node.is_ok_and(|o| o.status.success()) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("p");
        let own = p.join(".seamlock").join("runs").join("r").join("wt").join("a");
        std::fs::create_dir_all(&own).unwrap();
        std::fs::create_dir_all(p.join("node_modules")).unwrap();
        for d in [&p, &own] {
            std::fs::write(d.join("a.py"), "").unwrap();
        }
        let plugin = tmp.path().join("cfg").join("plugin").join("seamlock.mjs");
        std::fs::create_dir_all(plugin.parent().unwrap()).unwrap();
        std::fs::write(&plugin, super::OPENCODE_PLUGIN).unwrap();
        let settings = serde_json::json!({ "enabled": true, "exe": "no-such-program", "worktree": own, "project": p });
        std::fs::write(tmp.path().join("cfg").join("seamlock.json"), settings.to_string()).unwrap();
        let at = |d: &std::path::Path, f: &str| d.join(f).to_string_lossy().into_owned();
        let (ps, os) = (p.to_string_lossy().into_owned(), own.to_string_lossy().into_owned());
        let cases = [
            ("edit", "path", at(&p, "a.py"), at(&own, "a.py")),
            ("write", "path", at(&p, "new.py"), at(&own, "new.py")),
            ("shell", "workdir", ps.clone(), os.clone()),
            (
                "shell",
                "command",
                format!("cd {ps} && ls {ps}-old"),
                format!("cd {os} && ls {ps}-old"),
            ),
            ("read", "path", at(&p, "node_modules"), at(&p, "node_modules")),
            (
                "shell",
                "command",
                format!("ls {}", at(&p, ".git")),
                format!("ls {}", at(&p, ".git")),
            ),
            ("edit", "path", at(&own, "a.py"), at(&own, "a.py")),
        ];
        let calls: Vec<_> = cases.iter().map(|(t, k, v, _)| [t, k, v.as_str()]).collect();
        let harness = tmp.path().join("cfg").join("plugin").join("harness.mjs");
        let js = r#"import plugin from "./seamlock.mjs";
const hooks = {};
plugin.setup({ tool: { hook: (name, f) => (hooks[name] = f) } });
const seen = [];
for (const [tool, name, text] of JSON.parse(process.argv[2])) {
  const call = { tool, input: { [name]: text } };
  await hooks["execute.before"](call);
  seen.push(call.input[name]);
}
console.log(JSON.stringify(seen));
"#;
        std::fs::write(&harness, js).unwrap();
        let run = std::process::Command::new("node")
            .arg(&harness)
            .arg(serde_json::json!(calls).to_string())
            .output()
            .unwrap();
        assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
        let got: Vec<String> = serde_json::from_slice(&run.stdout).unwrap();
        for ((tool, key, value, want), got) in cases.iter().zip(&got) {
            assert_eq!(got, want, "{tool} {key} {value}");
        }
    }
}

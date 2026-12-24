//! Ambient / interactive daemon mode (`seamlock daemon` + `seamlock hook --auto`).
//!
//! Coordinates standalone Claude Code, OpenCode, or other interactive agent
//! sessions working in the same Git repository (or across its worktrees) with
//! **zero files written inside the repository**: all state lives under
//! `~/.seamlock/daemons/<repo_key>/`.

use crate::live::{self, Mode, State};
use anyhow::{Context, Result};
use seamlock_git::Repo;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Metadata persisted in `~/.seamlock/daemons/<repo_key>/daemon.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DaemonInfo {
    pub repo_key: String,
    pub addr: String,
    pub pid: u32,
    pub repo_root: String,
    pub common_dir: String,
    pub base: String,
    pub started_at: u64,
}

/// Stable 64-bit FNV-1a hex key (16 hex chars) for a canonical path.
fn stable_key(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

/// Canonicalize a path while stripping Windows's `\\?\` verbatim prefix so
/// external tools like Git for Windows (`git worktree add`) accept it cleanly.
pub(crate) fn clean_canonical(path: &Path) -> PathBuf {
    let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        if let Some(s) = canon.to_str()
            && let Some(stripped) = s.strip_prefix(r"\\?\")
            && !stripped.starts_with("UNC\\")
        {
            return PathBuf::from(stripped);
        }
    }
    canon
}

/// Resolve `(repo_key, worktree_root, canonical_common_dir)` for any path
/// inside a Git repository or one of its linked worktrees.
pub fn repo_identity(path: &Path) -> Option<(String, PathBuf, PathBuf)> {
    let dir = if path.is_file() { path.parent()? } else { path };
    let out = Command::new("git")
        .args([
            "-C",
            &dir.to_string_lossy(),
            "rev-parse",
            "--show-toplevel",
            "--git-common-dir",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines = text.lines();
    let top = PathBuf::from(lines.next()?.trim());
    let common_raw = PathBuf::from(lines.next()?.trim());
    let common_abs = if common_raw.is_absolute() {
        common_raw
    } else {
        dir.join(common_raw)
    };
    let common_canon = clean_canonical(&common_abs);
    let top_canon = clean_canonical(&top);
    let key = stable_key(&common_canon.to_string_lossy());
    Some((key, top_canon, common_canon))
}

/// Base directory for Seamlock ambient daemon state (`$SEAMLOCK_HOME` or `~/.seamlock`).
pub fn seamlock_home() -> Result<PathBuf> {
    if let Some(custom) = std::env::var_os("SEAMLOCK_HOME")
        && !custom.is_empty()
    {
        return Ok(PathBuf::from(custom));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .context("neither HOME nor USERPROFILE environment variable is set")?;
    Ok(home.join(".seamlock"))
}

/// Directory holding `daemon.json`, `events.jsonl`, and `daemon.log` for `repo_key`.
pub fn daemon_dir(repo_key: &str) -> Result<PathBuf> {
    Ok(seamlock_home()?.join("daemons").join(repo_key))
}

fn daemon_json_path(repo_key: &str) -> Result<PathBuf> {
    Ok(daemon_dir(repo_key)?.join("daemon.json"))
}

fn tcp_alive(addr: &str) -> bool {
    let Ok(sock) = addr.parse::<SocketAddr>() else {
        return false;
    };
    TcpStream::connect_timeout(&sock, Duration::from_millis(120)).is_ok()
}

/// Return `DaemonInfo` if a daemon is registered for `repo_key` and reachable.
pub fn read_live_daemon(repo_key: &str) -> Option<DaemonInfo> {
    let path = daemon_json_path(repo_key).ok()?;
    let raw = std::fs::read_to_string(path).ok()?;
    let info: DaemonInfo = serde_json::from_str(&raw).ok()?;
    if tcp_alive(&info.addr) { Some(info) } else { None }
}

/// Run the ambient daemon in the foreground (used by `seamlock daemon serve`).
pub fn serve_daemon(repo_path: &Path) -> Result<()> {
    let (repo_key, worktree_root, common_dir) =
        repo_identity(repo_path).with_context(|| format!("{} is not inside a git repository", repo_path.display()))?;
    let dir = daemon_dir(&repo_key)?;
    std::fs::create_dir_all(&dir)?;

    let repo = Repo::open(&worktree_root)?;
    let base = repo.rev_parse("HEAD").unwrap_or_else(|_| "HEAD".into());
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?.to_string();

    let events_path = dir.join("events.jsonl");
    // Start each daemon lifecycle with a fresh event stream so previous days'
    // sessions are never replayed as active in Live Watch.
    let _ = std::fs::write(&events_path, "");

    let state = ambient_state(repo, base.clone(), Some(&events_path))?;
    let shared = Arc::new(Mutex::new(state));

    let started_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let info = DaemonInfo {
        repo_key: repo_key.clone(),
        addr: addr.clone(),
        pid: std::process::id(),
        repo_root: worktree_root.to_string_lossy().into_owned(),
        common_dir: common_dir.to_string_lossy().into_owned(),
        base,
        started_at,
    };
    let tmp_path = dir.join("daemon.json.tmp");
    let final_path = dir.join("daemon.json");
    std::fs::write(&tmp_path, serde_json::to_string_pretty(&info)? + "\n")?;
    std::fs::rename(&tmp_path, &final_path)?;

    // Keep `heartbeat` fresh so Live Watch knows the ambient daemon is alive even while idle.
    let hb_path = dir.join("heartbeat");
    let _ = std::fs::write(&hb_path, format!("{}\n", std::process::id()));
    std::thread::spawn(move || {
        let pid_s = format!("{}\n", std::process::id());
        loop {
            std::thread::sleep(Duration::from_secs(5));
            let _ = std::fs::write(&hb_path, &pid_s);
        }
    });

    live::serve(listener, shared);
    Ok(())
}

/// Spawn `seamlock daemon serve --repo <root>` detached in the background.
fn spawn_detached(exe: &Path, worktree_root: &Path, repo_key: &str) -> Result<()> {
    let dir = daemon_dir(repo_key)?;
    std::fs::create_dir_all(&dir)?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("daemon.log"))?;
    let log_err = log.try_clone()?;
    let mut cmd = Command::new(exe);
    cmd.args(["daemon", "serve", "--repo"])
        .arg(worktree_root)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Detach into its own session so closing the spawning hook/terminal
        // never kills the ambient daemon.
        unsafe {
            cmd.pre_exec(|| {
                libc_setsid();
                Ok(())
            });
        }
    }
    let _child = cmd.spawn().with_context(|| format!("spawning {}", exe.display()))?;
    Ok(())
}

#[cfg(unix)]
fn libc_setsid() {
    unsafe extern "C" {
        fn setsid() -> i32;
    }
    unsafe {
        let _ = setsid();
    }
}

/// Ensure an ambient daemon is running for `repo_path`, starting one if needed.
pub fn start_daemon(repo_path: &Path, exe: &Path) -> Result<DaemonInfo> {
    let (repo_key, worktree_root, _) =
        repo_identity(repo_path).with_context(|| format!("{} is not inside a git repository", repo_path.display()))?;
    if let Some(info) = read_live_daemon(&repo_key) {
        return Ok(info);
    }
    spawn_detached(exe, &worktree_root, &repo_key)?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Some(info) = read_live_daemon(&repo_key) {
            return Ok(info);
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    anyhow::bail!(
        "ambient daemon for {} did not become ready within 3s",
        worktree_root.display()
    )
}

/// Stop the ambient daemon for `repo_path` if running.
pub fn stop_daemon(repo_path: &Path) -> Result<bool> {
    let (repo_key, _, _) =
        repo_identity(repo_path).with_context(|| format!("{} is not inside a git repository", repo_path.display()))?;
    let path = daemon_json_path(&repo_key)?;
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Ok(false);
    };
    let Ok(info) = serde_json::from_str::<DaemonInfo>(&raw) else {
        let _ = std::fs::remove_file(&path);
        return Ok(false);
    };
    #[cfg(unix)]
    {
        let _ = Command::new("kill").args(["-TERM", &info.pid.to_string()]).status();
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &info.pid.to_string(), "/F"])
            .status();
    }
    let _ = std::fs::remove_file(&path);
    Ok(true)
}

/// Send a coordination event (`Say`, `Intent`, `Messages`, `Status`, etc.) to
/// the repository's local ambient daemon, starting it lazily if needed.
pub fn daemon_event(repo_path: &Path, agent: &str, event: &str, input: &Value) -> Result<Value> {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("seamlock"));
    let info = start_daemon(repo_path, &exe)?;
    let mut payload = input.clone();
    if let Some(obj) = payload.as_object_mut()
        && !obj.contains_key("cwd")
    {
        let cwd = repo_identity(repo_path)
            .map(|(_, root, _)| root)
            .unwrap_or_else(|| repo_path.to_path_buf());
        obj.insert("cwd".into(), json!(cwd.to_string_lossy()));
    }
    live::daemon_request(&info.addr, agent, event, &payload)
}

/// Sanitize a worktree/branch slot name (`a-z0-9-_`, max 32 chars).
pub fn sanitize_slot(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.trim().chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
        if out.len() >= 32 {
            break;
        }
    }
    out.trim_matches('-').to_owned()
}

/// Create or reuse an isolated linked git worktree at
/// `<repo>/.seamlock/worktrees/<slot>` on branch `seamlock/pair/<slot>`,
/// sharing the same `.git` common dir and local ambient daemon.
/// The engine state of a repository's ambient daemon: every interactive
/// session in any of the repository's worktrees joins it on its first hook.
pub fn ambient_state(repo: Repo, base: String, events: Option<&Path>) -> Result<State> {
    let mut state = State::new(repo, base, Mode::Enforce, events, Duration::from_secs(30))?;
    state.ambient = true;
    state.contracts = true;
    state.regions = true;
    state.enforce_gate = false;
    // Sessions in different worktrees of the repository share history beyond
    // the daemon's base (a branch that merged main, two branches off the same
    // commit): code they both inherited is nobody's new work, so it is never
    // reported as a duplicate or a contended change between them.
    state.shared_history = true;
    Ok(state)
}

pub fn ensure_pair_worktree(repo_path: &Path, raw_slot: &str) -> Result<(PathBuf, String)> {
    let (_, worktree_root, common_dir) =
        repo_identity(repo_path).with_context(|| format!("{} is not inside a git repository", repo_path.display()))?;
    // Anchor `.seamlock/worktrees/` at the primary repo root (parent of `.git` when possible).
    let primary_root = common_dir
        .parent()
        .filter(|p| p.is_dir())
        .map(Path::to_path_buf)
        .unwrap_or(worktree_root);
    let slot = sanitize_slot(raw_slot);
    if slot.is_empty() {
        anyhow::bail!("invalid worktree name `{raw_slot}`");
    }
    let rel_wt = PathBuf::from(".seamlock").join("worktrees").join(&slot);
    let wt_dir = primary_root.join(&rel_wt);
    let branch = format!("seamlock/pair/{slot}");
    if wt_dir.join(".git").exists() {
        return Ok((wt_dir, branch));
    }
    if let Some(parent) = wt_dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let repo = Repo::open(&primary_root)?;
    let head = repo.rev_parse("HEAD").unwrap_or_else(|_| "HEAD".into());
    // Pass relative worktree path so Git for Windows never trips on `\\?\` prefixes.
    let add_new = Command::new("git")
        .current_dir(&primary_root)
        .args(["worktree", "add", "-b", &branch])
        .arg(&rel_wt)
        .arg(&head)
        .output()?;
    if !add_new.status.success() {
        let add_existing = Command::new("git")
            .current_dir(&primary_root)
            .args(["worktree", "add"])
            .arg(&rel_wt)
            .arg(&branch)
            .output()?;
        if !add_existing.status.success() {
            anyhow::bail!(
                "git worktree add failed: {}",
                String::from_utf8_lossy(&add_existing.stderr).trim()
            );
        }
    }
    Ok((wt_dir, branch))
}

/// Live status of one paired local worktree (`.seamlock/worktrees/<slot>`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PairWorktreeInfo {
    pub slot: String,
    pub path: PathBuf,
    pub branch: String,
    pub active: bool,
    pub finished: bool,
    pub commits_ahead: usize,
    pub dirty_files: usize,
    pub idle_secs: u64,
    #[serde(default)]
    pub intent: Option<String>,
}

impl PairWorktreeInfo {
    /// Short human-readable state label (`active`, `finished`, or `idle`).
    pub fn state_label(&self) -> &'static str {
        if self.active {
            "active"
        } else if self.finished {
            "finished"
        } else {
            "idle"
        }
    }

    /// True when safe to unpair automatically without losing any work.
    pub fn is_safe_to_auto_unpair(&self) -> bool {
        !self.active && self.dirty_files == 0 && self.commits_ahead == 0
    }
}

fn primary_repo_root(repo_path: &Path) -> Result<(String, PathBuf)> {
    let (repo_key, worktree_root, common_dir) =
        repo_identity(repo_path).with_context(|| format!("{} is not inside a git repository", repo_path.display()))?;
    let primary_root = common_dir
        .parent()
        .filter(|p| p.is_dir())
        .map(Path::to_path_buf)
        .unwrap_or(worktree_root);
    Ok((repo_key, primary_root))
}

/// List all local paired worktrees under `<repo>/.seamlock/worktrees/`,
/// cross-referenced with the live ambient daemon (active sessions & intents)
/// and git state (commits ahead of primary HEAD + uncommitted dirty files).
pub fn list_pair_worktrees(repo_path: &Path) -> Result<Vec<PairWorktreeInfo>> {
    let (repo_key, primary_root) = primary_repo_root(repo_path)?;
    let wt_root = primary_root.join(".seamlock").join("worktrees");
    if !wt_root.is_dir() {
        return Ok(Vec::new());
    }

    // Query live daemon if running (fail-open).
    let live_state = read_live_daemon(&repo_key)
        .and_then(|info| live::daemon_request(&info.addr, "status", "Status", &json!({})).ok())
        .unwrap_or(Value::Null);
    let live_agents = live_state.get("agents").and_then(Value::as_array);
    let live_intents = live_state.get("intents").and_then(Value::as_array);

    let primary_head = Command::new("git")
        .current_dir(&primary_root)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_else(|| "HEAD".into());

    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(&wt_root) else {
        return Ok(out);
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_dir() || !path.join(".git").exists() {
            continue;
        }
        let Some(slot) = path.file_name().and_then(|s| s.to_str()).map(str::to_owned) else {
            continue;
        };
        let branch = Command::new("git")
            .current_dir(&path)
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("seamlock/pair/{slot}"));

        let commits_ahead = Command::new("git")
            .current_dir(&primary_root)
            .args(["rev-list", "--count", &format!("{primary_head}..{branch}")])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<usize>().ok())
            .unwrap_or(0);

        let dirty_files = Command::new("git")
            .current_dir(&path)
            .args(["status", "--porcelain"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                    .count()
            })
            .unwrap_or(0);

        let idle_secs = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let mut active = false;
        let mut finished = false;
        if let Some(arr) = live_agents {
            for a in arr {
                let ag_branch = a.get("branch").and_then(Value::as_str).unwrap_or("");
                let ag_name = a.get("name").and_then(Value::as_str).unwrap_or("");
                if ag_branch == branch || ag_name == slot || ag_name.contains(&slot) {
                    let st = a
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if st == "finished" {
                        finished = true;
                    } else if st != "exited" {
                        active = true;
                    }
                }
            }
        }
        let intent = live_intents.and_then(|arr| {
            arr.iter()
                .find(|i| {
                    let ag = i.get("agent").and_then(Value::as_str).unwrap_or("");
                    ag == slot || ag.contains(&slot)
                })
                .and_then(|i| i.get("summary").and_then(Value::as_str))
                .map(str::to_owned)
        });

        out.push(PairWorktreeInfo {
            slot,
            path,
            branch,
            active,
            finished,
            commits_ahead,
            dirty_files,
            idle_secs,
            intent,
        });
    }
    out.sort_by(|a, b| a.slot.cmp(&b.slot));
    Ok(out)
}

/// Unpair (remove) a local paired worktree safely.
///
/// Refuses to remove an active, dirty, or unmerged worktree unless `force` is
/// set (or `keep_branch` is set for clean unmerged commits).
pub fn unpair_worktree(repo_path: &Path, raw_slot: &str, force: bool, keep_branch: bool) -> Result<String> {
    let (_, primary_root) = primary_repo_root(repo_path)?;
    let slot = sanitize_slot(raw_slot);
    let pairs = list_pair_worktrees(&primary_root)?;
    let Some(info) = pairs.into_iter().find(|p| p.slot == slot || p.slot == raw_slot) else {
        anyhow::bail!("no paired worktree named `{raw_slot}` (run `seamlock pairs` to list)");
    };

    if info.active && !force {
        anyhow::bail!(
            "`{}` is currently active in the daemon — stop its session first or pass `--force`",
            info.slot
        );
    }
    if info.dirty_files > 0 && !force {
        anyhow::bail!(
            "`{}` is idle with {} uncommitted file(s) — check if it finished, commit/discard, or pass `--force`",
            info.slot,
            info.dirty_files
        );
    }
    if info.commits_ahead > 0 && !force && !keep_branch {
        anyhow::bail!(
            "`{}` is idle with {} unmerged commit(s) on `{}` — merge first, pass `--keep-branch`, or `--force`",
            info.slot,
            info.commits_ahead,
            info.branch
        );
    }

    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    let rm = Command::new("git")
        .current_dir(&primary_root)
        .args(&args)
        .arg(&info.path)
        .output()?;
    if !rm.status.success() {
        anyhow::bail!(
            "git worktree remove failed: {}",
            String::from_utf8_lossy(&rm.stderr).trim()
        );
    }

    let branch_note = if keep_branch {
        format!(" (kept branch `{}`)", info.branch)
    } else if info.branch.starts_with("seamlock/pair/") {
        let flag = if force { "-D" } else { "-d" };
        let del = Command::new("git")
            .current_dir(&primary_root)
            .args(["branch", flag, &info.branch])
            .output();
        if del.is_ok_and(|o| o.status.success()) {
            format!(" and deleted branch `{}`", info.branch)
        } else {
            format!(" (kept branch `{}`)", info.branch)
        }
    } else {
        String::new()
    };

    Ok(format!("Unpaired `{}`{branch_note}.", info.slot))
}

/// Automatically clean up paired worktrees that are idle (`idle_secs >= min_idle_secs`),
/// not active in the daemon, have 0 dirty files, and 0 unmerged commits.
pub fn auto_prune_idle_pairs(repo_path: &Path, min_idle_secs: u64) -> Vec<String> {
    let Ok(pairs) = list_pair_worktrees(repo_path) else {
        return Vec::new();
    };
    let mut removed = Vec::new();
    for p in pairs {
        if p.is_safe_to_auto_unpair()
            && p.idle_secs >= min_idle_secs
            && let Ok(msg) = unpair_worktree(repo_path, &p.slot, false, false)
        {
            removed.push(msg);
        }
    }
    removed
}

/// Return JSON status for the ambient daemon of `repo_path`.
pub fn status_daemon(repo_path: &Path) -> Result<Value> {
    let (repo_key, worktree_root, common_dir) =
        repo_identity(repo_path).with_context(|| format!("{} is not inside a git repository", repo_path.display()))?;
    let dir = daemon_dir(&repo_key)?;
    if let Some(info) = read_live_daemon(&repo_key) {
        let live_state = live::daemon_request(&info.addr, "status", "Status", &json!({})).unwrap_or(Value::Null);
        Ok(json!({
            "running": true,
            "daemon": info,
            "state_dir": dir.to_string_lossy(),
            "live": live_state,
        }))
    } else {
        Ok(json!({
            "running": false,
            "repo_key": repo_key,
            "repo_root": worktree_root.to_string_lossy(),
            "common_dir": common_dir.to_string_lossy(),
            "state_dir": dir.to_string_lossy(),
        }))
    }
}

/// Fail-open ambient hook client (`seamlock hook --auto --event <Event>`).
///
/// Discovers the repo's ambient daemon from `input.cwd` / `file_path` / process
/// cwd, auto-starts it lazily on first use (unless `SEAMLOCK_AMBIENT_AUTOSTART=0`),
/// and forwards the hook payload. Always exits `0` on any transport or setup error.
/// True when `worktree_root` belongs to a Seamlock Teams team (`seamlock teams
/// init`/`join` or a team swarm worktree wrote `.seamlock/team/team.json`).
pub(crate) fn coordinated_by_a_team(worktree_root: &Path) -> bool {
    worktree_root.join(".seamlock").join("team").join("team.json").is_file()
}

pub fn auto_hook_client(event: &str, explicit_agent: Option<&str>) -> i32 {
    let mut raw = String::new();
    let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut raw);
    let input: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);

    let cwd_hint = input
        .get("cwd")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .or_else(|| {
            input
                .pointer("/tool_input/file_path")
                .or_else(|| input.pointer("/tool_input/path"))
                .and_then(Value::as_str)
                .and_then(|p| Path::new(p).parent().map(Path::to_path_buf))
        })
        .or_else(|| std::env::current_dir().ok());
    let Some(cwd) = cwd_hint else {
        return 0;
    };
    let Some((repo_key, worktree_root, _)) = repo_identity(&cwd) else {
        return 0;
    };
    // A Seamlock Teams checkout is coordinated by its team's coordinator; a
    // second, local coordination would send the same agent conflicting notices.
    if coordinated_by_a_team(&worktree_root) {
        return 0;
    }

    let info = match read_live_daemon(&repo_key) {
        Some(i) => i,
        None => {
            if std::env::var("SEAMLOCK_AMBIENT_AUTOSTART").ok().as_deref() == Some("0") {
                return 0;
            }
            let Ok(exe) = std::env::current_exe() else {
                return 0;
            };
            if spawn_detached(&exe, &worktree_root, &repo_key).is_err() {
                return 0;
            }
            let deadline = Instant::now() + Duration::from_millis(500);
            let mut found = None;
            while Instant::now() < deadline {
                if let Some(i) = read_live_daemon(&repo_key) {
                    found = Some(i);
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            let Some(i) = found else {
                return 0;
            };
            i
        }
    };

    let wt_name = worktree_root.file_name().and_then(|s| s.to_str()).unwrap_or("repo");
    let agent = derive_ambient_agent_name(wt_name, &input, explicit_agent);

    let Ok(mut stream) = TcpStream::connect(&info.addr) else {
        return 0;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let token = std::env::var("SEAMLOCK_AUTH_TOKEN").ok();
    let req = json!({ "agent": agent, "event": event, "input": input, "token": token });
    if writeln!(stream, "{req}").is_err() {
        return 0;
    }
    let mut line = String::new();
    if BufReader::new(stream).read_line(&mut line).is_err() {
        return 0;
    }
    let resp: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
    if let Some(out) = resp.get("stdout").and_then(Value::as_str)
        && !out.is_empty()
    {
        println!("{out}");
    }
    resp.get("exit_code").and_then(Value::as_i64).unwrap_or(0) as i32
}

fn detect_ambient_client(input: &Value, session_id: Option<&str>) -> Option<&'static str> {
    if let Some(raw) = input
        .get("client")
        .or_else(|| input.get("tool"))
        .and_then(Value::as_str)
    {
        let lc = raw.to_ascii_lowercase();
        if lc.contains("opencode") {
            return Some("opencode");
        }
        if lc.contains("claude") {
            return Some("claude");
        }
        if lc.contains("cursor") {
            return Some("cursor");
        }
        if lc.contains("codex") {
            return Some("codex");
        }
        if lc.contains("gemini") {
            return Some("gemini");
        }
        if lc.contains("windsurf") {
            return Some("windsurf");
        }
    }
    if session_id.is_some_and(|s| s.starts_with("ses_")) || std::env::var_os("OPENCODE").is_some() {
        return Some("opencode");
    }
    if input
        .get("transcript_path")
        .and_then(Value::as_str)
        .is_some_and(|p| p.contains(".claude"))
        || input.get("hook_event_name").is_some()
        || std::env::var_os("CLAUDECODE").is_some()
        || std::env::var_os("CLAUDE_CODE_ENTRYPOINT").is_some()
    {
        return Some("claude");
    }
    if std::env::var_os("CURSOR_AGENT").is_some() || std::env::var_os("CURSOR_TRACE_ID").is_some() {
        return Some("cursor");
    }
    if std::env::var_os("CODEX_CI").is_some() || std::env::var_os("CODEX_SANDBOX").is_some() {
        return Some("codex");
    }
    if std::env::var_os("GEMINI_CLI").is_some() {
        return Some("gemini");
    }
    if std::env::var_os("WINDSURF").is_some() {
        return Some("windsurf");
    }
    None
}

pub(crate) fn derive_ambient_agent_name(wt_name: &str, input: &Value, explicit_agent: Option<&str>) -> String {
    if let Some(a) = explicit_agent.filter(|s| !s.is_empty()) {
        return a.to_owned();
    }
    let sid = input
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let prefix = detect_ambient_client(input, sid).unwrap_or(wt_name);
    match sid {
        Some(s) => {
            let trimmed = s.strip_prefix("ses_").unwrap_or(s);
            let short: String = trimmed.chars().filter(|c| c.is_ascii_alphanumeric()).take(4).collect();
            if short.is_empty() {
                format!("{prefix}-session")
            } else {
                format!("{prefix}-{short}")
            }
        }
        None => format!("{prefix}-session"),
    }
}

/// Compact 1-line status indicator for editor status bars (e.g. Claude Code `statusLine`).
///
/// Reads optional JSON from stdin when piped (`workspace.current_dir` / `cwd`),
/// checks whether the repo's Seamlock ambient daemon is live, and prints a
/// colored badge (`┃¦┃ seamlock ● on` or `┃¦┃ seamlock ○ off`).
pub fn render_statusline() -> String {
    let mut input = Value::Null;
    if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        let mut raw = String::new();
        if std::io::Read::read_to_string(&mut std::io::stdin(), &mut raw).is_ok() && !raw.trim().is_empty() {
            input = serde_json::from_str(&raw).unwrap_or(Value::Null);
        }
    }
    let cwd = input
        .pointer("/workspace/current_dir")
        .or_else(|| input.get("cwd"))
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok());
    let Some(cwd) = cwd else {
        return String::new();
    };
    let Some((repo_key, _, _)) = repo_identity(&cwd) else {
        return String::new();
    };
    if let Some(info) = read_live_daemon(&repo_key) {
        let sessions = live::daemon_request(&info.addr, "status", "Status", &json!({}))
            .ok()
            .and_then(|v| {
                v.get("agents").and_then(|a| {
                    a.as_array()
                        .map(Vec::len)
                        .or_else(|| a.as_object().map(serde_json::Map::len))
                })
            })
            .unwrap_or(0);
        if sessions > 0 {
            let noun = if sessions == 1 { "session" } else { "sessions" };
            format!(
                "\x1b[38;2;47;75;255m┃¦┃\x1b[0m \x1b[1mseamlock\x1b[0m \x1b[38;2;55;214;122m● on\x1b[0m \x1b[38;2;108;117;142m· {sessions} {noun}\x1b[0m"
            )
        } else {
            "\x1b[38;2;47;75;255m┃¦┃\x1b[0m \x1b[1mseamlock\x1b[0m \x1b[38;2;55;214;122m● on\x1b[0m".to_owned()
        }
    } else {
        "\x1b[38;2;108;117;142m┃¦┃ seamlock ○ off\x1b[0m".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn init_temp_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(
            Command::new("git")
                .current_dir(dir.path())
                .args(["init", "-q", "-b", "main"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .current_dir(dir.path())
                .args(["config", "user.email", "t@test.dev"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .current_dir(dir.path())
                .args(["config", "user.name", "Tester"])
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(dir.path().join("app.py"), "def hello():\n    return 1\n").unwrap();
        assert!(
            Command::new("git")
                .current_dir(dir.path())
                .args(["add", "."])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .current_dir(dir.path())
                .args(["commit", "-q", "-m", "init"])
                .status()
                .unwrap()
                .success()
        );
        dir
    }

    #[test]
    fn pair_worktree_shares_repo_key_and_is_idempotent() {
        let dir = init_temp_repo();
        let (k0, _, _) = repo_identity(dir.path()).expect("primary identity");
        let (wt1, b1) = ensure_pair_worktree(dir.path(), "Claude").expect("wt1");
        assert_eq!(b1, "seamlock/pair/claude");
        assert!(wt1.join(".git").exists());
        let (k1, _, _) = repo_identity(&wt1).expect("wt1 identity");
        assert_eq!(k0, k1, "linked pair worktree must share daemon repo_key");
        // Calling again reuses the same worktree cleanly.
        let (wt1_again, b1_again) = ensure_pair_worktree(dir.path(), "claude").expect("wt1 reuse");
        assert_eq!(wt1, wt1_again);
        assert_eq!(b1, b1_again);
    }

    #[test]
    fn local_say_intent_and_messages_coordinate_paired_agents() {
        let dir = init_temp_repo();
        let (wt_a, _) = ensure_pair_worktree(dir.path(), "claude").expect("wt_a");
        let (wt_b, _) = ensure_pair_worktree(dir.path(), "antigravity").expect("wt_b");
        let repo = Repo::open(dir.path()).unwrap();
        let base = repo.rev_parse("HEAD").unwrap();
        let mut st = State::new(repo, base, Mode::Enforce, None, Duration::from_secs(5)).unwrap();
        st.ambient = true;
        let shared = Arc::new(Mutex::new(st));

        // Agent A declares intent on app.py
        let (out_a, code_a) = live::handle(
            &shared,
            "claude",
            "Intent",
            &json!({ "cwd": wt_a, "summary": "Refactor hello()", "files": ["app.py"], "symbols": ["app.hello"] }),
        );
        assert_eq!(code_a, 0);
        let va: Value = serde_json::from_str(&out_a).unwrap();
        assert_eq!(va["ok"], true);
        assert!(va["overlaps"].as_array().unwrap().is_empty());

        // Agent B declares overlapping intent on app.py -> overlap detected immediately
        let (out_b, code_b) = live::handle(
            &shared,
            "antigravity",
            "Intent",
            &json!({ "cwd": wt_b, "summary": "Add greeting param", "files": ["app.py"], "symbols": ["app.hello"] }),
        );
        assert_eq!(code_b, 0);
        let vb: Value = serde_json::from_str(&out_b).unwrap();
        assert_eq!(vb["overlaps"].as_array().unwrap().len(), 1);
        assert_eq!(vb["overlaps"][0]["peer"], "claude");

        // Agent B sends a direct message to Agent A
        let (out_say, code_say) = live::handle(
            &shared,
            "antigravity",
            "Say",
            &json!({ "cwd": wt_b, "to": "claude", "message": "Please keep hello() signature backward-compatible" }),
        );
        assert_eq!(code_say, 0);
        let vs: Value = serde_json::from_str(&out_say).unwrap();
        assert_eq!(vs["ok"], true);
        assert_eq!(vs["delivered_to"][0], "claude");

        // Agent A reads its inbox and sees the message + both intents
        let (out_msg, code_msg) = live::handle(&shared, "claude", "Messages", &json!({}));
        assert_eq!(code_msg, 0);
        let vm: Value = serde_json::from_str(&out_msg).unwrap();
        assert_eq!(vm["messages"].as_array().unwrap().len(), 1);
        assert_eq!(vm["messages"][0]["from"], "antigravity");
        assert_eq!(vm["intents"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn list_unpair_and_auto_prune_protect_dirty_and_unmerged_worktrees() {
        let dir = init_temp_repo();
        let (wt_clean, _) = ensure_pair_worktree(dir.path(), "clean-slot").expect("wt_clean");
        let (wt_dirty, _) = ensure_pair_worktree(dir.path(), "dirty-slot").expect("wt_dirty");
        std::fs::write(wt_dirty.join("wip.py"), "x = 1\n").unwrap();

        let pairs = list_pair_worktrees(dir.path()).expect("list");
        assert_eq!(pairs.len(), 2);
        let c = pairs.iter().find(|p| p.slot == "clean-slot").unwrap();
        let d = pairs.iter().find(|p| p.slot == "dirty-slot").unwrap();
        assert!(c.is_safe_to_auto_unpair());
        assert!(!d.is_safe_to_auto_unpair());
        assert_eq!(d.dirty_files, 1);

        // Safe unpair refuses dirty worktree
        let err = unpair_worktree(dir.path(), "dirty-slot", false, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("uncommitted"), "{err}");

        // Auto-prune removes clean idle worktree, keeps dirty one
        let pruned = auto_prune_idle_pairs(dir.path(), 0);
        assert_eq!(pruned.len(), 1);
        assert!(!wt_clean.exists());
        assert!(wt_dirty.exists());

        // Force unpair removes the dirty worktree cleanly
        let forced = unpair_worktree(dir.path(), "dirty-slot", true, false).expect("force unpair");
        assert!(forced.contains("dirty-slot"), "{forced}");
        assert!(!wt_dirty.exists());
    }
}

#[cfg(test)]
mod team_checkout_tests {
    use super::coordinated_by_a_team;

    #[test]
    fn ambient_mode_stays_out_of_a_teams_checkout() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!coordinated_by_a_team(dir.path()));
        std::fs::create_dir_all(dir.path().join(".seamlock/team")).unwrap();
        assert!(!coordinated_by_a_team(dir.path()), "a bare folder is not a team");
        std::fs::write(dir.path().join(".seamlock/team/team.json"), "{}").unwrap();
        assert!(coordinated_by_a_team(dir.path()));
    }

    #[test]
    fn derives_opencode_and_claude_names_from_hook_payloads() {
        use super::derive_ambient_agent_name;
        use serde_json::json;

        let oc = json!({ "session_id": "ses_d4e1f9a2" });
        assert_eq!(derive_ambient_agent_name("Albert", &oc, None), "opencode-d4e1");

        let claude = json!({
            "session_id": "cb86a123-4567-89ab",
            "transcript_path": "/Users/a/.claude/projects/foo/cb86.jsonl"
        });
        assert_eq!(derive_ambient_agent_name("Albert", &claude, None), "claude-cb86");

        let fallback = json!({ "session_id": "abcd1234" });
        assert_eq!(derive_ambient_agent_name("Albert", &fallback, None), "Albert-abcd");

        assert_eq!(derive_ambient_agent_name("Albert", &oc, Some("custom")), "custom");
    }
}

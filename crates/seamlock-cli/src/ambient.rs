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
fn clean_canonical(path: &Path) -> PathBuf {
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

    let mut state = State::new(
        repo,
        base.clone(),
        Mode::Enforce,
        Some(&events_path),
        Duration::from_secs(30),
    )?;
    state.ambient = true;
    state.contracts = true;
    state.regions = true;
    state.enforce_gate = false;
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
    let agent = explicit_agent
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            input
                .get("session_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| {
                    let short: String = s.chars().filter(|c| c.is_ascii_alphanumeric()).take(4).collect();
                    format!("{wt_name}-{short}")
                })
        })
        .unwrap_or_else(|| format!("{wt_name}-session"));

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
}

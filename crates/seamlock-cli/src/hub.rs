//! Interactive Claude Code-style TUI hub (`seamlock`), cached 24h update
//! notifier, and self-updater (`seamlock update`).
//!
//! Styled with the `seamlock.io` brand palette (`#0b1020` canvas, `#2f4bff`
//! cobalt seam, `#a9bbff` periwinkle accent, `#f6f5f0` warm white, `#37d67a`
//! emerald, `#ff4b3a` coral, `#9aa3bd` muted slate). Refreshes live at ~80 ms
//! ticks with arrow-key navigation (`↑`/`↓`), a live slash-command prompt
//! (`/`), and a dedicated 8-editor setup view.

use crate::history::Keeper;
use crate::{ambient, setup};
use anyhow::{Context, Result};
use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::style::{Attribute, Color, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor};
use crossterm::terminal::{
    self, BeginSynchronizedUpdate, Clear, ClearType, DisableLineWrap, EnableLineWrap, EndSynchronizedUpdate,
    EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::{execute, queue};
use serde::{Deserialize, Serialize};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const UPDATE_CHECK_TTL_SECS: u64 = 60 * 60;
const RELEASES_API: &str = "https://api.github.com/repos/lucas-rus/seamlock/releases/latest";
const NPM_LATEST_API: &str = "https://registry.npmjs.org/seamlock/latest";
const CRATES_API: &str = "https://crates.io/api/v1/crates/seamlock-cli";
const TICK_MS: u64 = 80;
const STATUS_POLL_MS: u64 = 2000;

// Exact `seamlock.io` palette (from styles.css), adaptive for BOTH light and dark terminals:
// primary text uses `Color::Reset` (terminal's native high-contrast foreground), while the
// selected row uses Seamlock's `#161d36` navy bar with `#f6f5f0` warm-white + `#a9bbff` text.
const C_COBALT: Color = Color::Rgb { r: 47, g: 75, b: 255 }; // #2f4bff (high contrast on light & dark)
const C_PERIWINKLE: Color = Color::Rgb { r: 169, g: 187, b: 255 }; // #a9bbff (on dark C_ROW_BG bar)
const C_ON_DARK: Color = Color::Rgb { r: 246, g: 245, b: 240 }; // #f6f5f0 (on dark C_ROW_BG bar)
const C_TEXT: Color = Color::Reset; // native high-contrast foreground on light & dark terminals
const C_GREEN: Color = Color::Rgb { r: 29, g: 175, b: 92 }; // rich emerald (readable on light & dark)
const C_RED: Color = Color::Rgb { r: 235, g: 64, b: 52 }; // #eb4034
const C_MUTE: Color = Color::Rgb { r: 108, g: 117, b: 142 }; // balanced slate (readable on light & dark)
const C_BORDER: Color = Color::Rgb { r: 112, g: 122, b: 150 }; // subtle rule on light & dark
const C_ROW_BG: Color = Color::Rgb { r: 22, g: 29, b: 54 }; // #161d36 active selection bar

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

const SLASH_COMMANDS: &[(&str, &str)] = &[
    // Most used core commands first
    ("/watch", "Watch live agent coordination inside this terminal"),
    ("/watch web", "Open Live Watch web dashboard in your browser"),
    (
        "/repos",
        "Scan for git repos, see working agents, and open Live Watch or an agent",
    ),
    ("/undo", "Take back the latest change (projects without git)"),
    ("/save", "Save the project as it is now (`/save <note>`)"),
    ("/history", "List the save points, or turn the history on"),
    ("/apply", "Put an agent's work into your folder (`/apply claude`)"),
    ("/up", "Start Seamlock for this repo"),
    ("/down", "Stop Seamlock for this repo"),
    ("/open", "Choose an agent or editor to launch in the current repo"),
    (
        "/pair",
        "Open multi-agent pair builder or run `/pair claude opencode cursor [--shared]`",
    ),
    ("/pairs", "View active/idle paired worktrees and unpair safely"),
    (
        "/unpair",
        "Unpair an idle worktree (`/unpair <name>` or `/unpair <name> --force`)",
    ),
    ("/setup", "Configure MCP + ambient hooks for all detected editors"),
    ("/editors", "Open interactive 8-editor setup picker"),
    ("/status", "Refresh live repository, daemon, and editor status"),
    ("/update", "Check for new Seamlock releases and upgrade"),
    ("/help", "Show slash commands and CLI reference"),
    ("/quit", "Exit Seamlock interactive hub"),
    ("/login", "Sign in to Seamlock"),
    // Direct editor/agent launchers
    ("/open claude", "Start Seamlock and launch Claude Code in this repo"),
    ("/open opencode", "Start Seamlock and launch OpenCode in this repo"),
    ("/open cursor", "Start Seamlock and open Cursor in this repo"),
    ("/open antigravity", "Start Seamlock and open Antigravity in this repo"),
    ("/open codex", "Start Seamlock and launch Codex CLI in this repo"),
    ("/open windsurf", "Start Seamlock and open Windsurf in this repo"),
    ("/open gemini", "Start Seamlock and launch Gemini CLI in this repo"),
    ("/open vscode", "Start Seamlock and open VS Code in this repo"),
    // Direct per-editor setup commands
    (
        "/setup claude",
        "Configure Claude Code MCP + UserPromptSubmit/PreToolUse/PostToolUse hooks",
    ),
    (
        "/setup opencode",
        "Configure OpenCode MCP + execute.before/execute.after plugin",
    ),
    (
        "/setup cursor",
        "Configure Cursor MCP + beforeSubmitPrompt/preToolUse/postToolUse hooks",
    ),
    ("/setup antigravity", "Configure Antigravity MCP server (16 tools)"),
    ("/setup codex", "Configure OpenAI Codex CLI (~/.codex/config.toml)"),
    ("/setup windsurf", "Configure Windsurf MCP server"),
    ("/setup gemini", "Configure Gemini CLI MCP server"),
    ("/setup vscode", "Configure VS Code / Copilot (.vscode/mcp.json)"),
];

const PLUGIN_SLASH_COMMANDS: &[(&str, &str)] = &[
    ("/teams init", "Start a new multiplayer team in this repo"),
    (
        "/teams join",
        "Join a team with a 6-character code (`/teams join <CODE>`)",
    ),
    ("/teams up", "Connect this clone live to the team (interactive)"),
    ("/teams invite", "Mint a fresh 6-character expiring invite code"),
    ("/teams members", "List teammates and spawned agents in this team"),
    ("/teams say", "Message a teammate (`/teams say <name|team> <message>`)"),
    ("/teams kick", "Remove a teammate from this team (creator only)"),
    ("/teams spawn", "Spawn a concurrent local agent in its own worktree"),
    ("/teams swarm", "Spawn multiple concurrent agents from a JSON file"),
    ("/teams agents", "List local spawned agent worktrees"),
    ("/teams watch --web", "Open hosted Live Watch graph in your browser"),
    (
        "/teams integrate",
        "Integrate all teammates + print Merge-Readiness Pack",
    ),
    (
        "/teams integrate --push",
        "Push the tested integration to main (fast-forward only)",
    ),
    ("/teams update", "Merge the latest main from origin into your work"),
    ("/teams list", "List all your hosted teams"),
    ("/teams status", "Show live team status, members, and active seams"),
    ("/teams setup auto", "Configure IDE hooks & MCP for this team"),
    ("/teams leave", "Leave the team in this repo"),
    ("/teams delete", "Delete a team from the coordinator"),
    ("/teams p2p host", "Host a zero-cloud encrypted P2P team from this repo"),
    (
        "/teams p2p join",
        "Join a peer-to-peer team (`/teams p2p join <slp2p_...>`) ",
    ),
    ("/teams whoami", "Show your signed-in account and plan"),
];

fn matching_slash_commands(input: &str) -> Vec<(&'static str, &'static str)> {
    let q = input.trim().to_ascii_lowercase();
    if !q.starts_with('/') {
        return Vec::new();
    }
    let plugin_on = crate::plugin::is_teams_active();
    let all: Vec<(&'static str, &'static str)> = if plugin_on && q.starts_with("/team") {
        PLUGIN_SLASH_COMMANDS
            .iter()
            .chain(SLASH_COMMANDS.iter())
            .copied()
            .collect()
    } else if plugin_on && q == "/" {
        // Most important core commands first, then top teams commands, then the rest (all scrollable).
        let mut out: Vec<(&'static str, &'static str)> = SLASH_COMMANDS.iter().take(10).copied().collect();
        out.extend(PLUGIN_SLASH_COMMANDS.iter().take(6).copied());
        out.extend(SLASH_COMMANDS.iter().skip(10).copied());
        out.extend(PLUGIN_SLASH_COMMANDS.iter().skip(6).copied());
        return out;
    } else if plugin_on {
        SLASH_COMMANDS
            .iter()
            .chain(PLUGIN_SLASH_COMMANDS.iter())
            .copied()
            .collect()
    } else {
        SLASH_COMMANDS.to_vec()
    };

    if q == "/" {
        return all;
    }

    let needle = &q[1..];
    let mut prefix_hits = Vec::new();
    let mut other_hits = Vec::new();
    for (cmd, desc) in all {
        let cl = cmd.to_ascii_lowercase();
        if cl.starts_with(&q) {
            prefix_hits.push((cmd, desc));
        } else if cl.contains(needle) || desc.to_ascii_lowercase().contains(needle) {
            other_hits.push((cmd, desc));
        }
    }
    prefix_hits.extend(other_hits);
    prefix_hits
}

fn fit_str(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_owned()
    } else if max_chars <= 1 {
        "…".into()
    } else {
        let mut out: String = s.chars().take(max_chars - 1).collect();
        out.push('…');
        out
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct UpdateCache {
    latest: String,
    checked_at: u64,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Parse `"v0.4.1"` or `"0.4.1"` into `(major, minor, patch)`.
pub fn parse_semver(s: &str) -> Option<(u64, u64, u64)> {
    let trimmed = s.trim().trim_start_matches('v');
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let maj = parts.next()?.parse().ok()?;
    let min = parts.next()?.parse().ok()?;
    let pat = parts.next()?.parse().ok()?;
    Some((maj, min, pat))
}

/// True if `candidate` is strictly newer than `current`.
pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    match (parse_semver(current), parse_semver(candidate)) {
        (Some(c), Some(n)) => n > c,
        _ => false,
    }
}

fn update_cache_path() -> Option<PathBuf> {
    ambient::seamlock_home().ok().map(|h| h.join("update-check.json"))
}

fn read_update_cache() -> Option<UpdateCache> {
    let path = update_cache_path()?;
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_update_cache(latest: &str) {
    let Some(path) = update_cache_path() else { return };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let cache = UpdateCache {
        latest: latest.trim_start_matches('v').to_owned(),
        checked_at: now_secs(),
    };
    if let Ok(json) = serde_json::to_string_pretty(&cache) {
        let _ = std::fs::write(path, json + "\n");
    }
}

fn curl_json(url: &str, accept: Option<&str>) -> Option<serde_json::Value> {
    let mut cmd = Command::new("curl");
    cmd.args(["-fsSL", "--max-time", "3", "-H", "User-Agent: seamlock-cli"]);
    if let Some(a) = accept {
        cmd.args(["-H", a]);
    }
    let out = cmd.arg(url).output().ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

fn url_head_ok(url: &str) -> bool {
    Command::new("curl")
        .args(["-fsSI", "--max-time", "3", "-H", "User-Agent: seamlock-cli", url])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn npm_platform_pkg() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("seamlock-darwin-arm64"),
        ("macos", "x86_64") => Some("seamlock-darwin-x64"),
        ("linux", "aarch64") => Some("seamlock-linux-arm64"),
        ("linux", "x86_64") => Some("seamlock-linux-x64"),
        ("windows", "x86_64") => Some("seamlock-windows-x64"),
        _ => None,
    }
}

/// Query the package registry that matches how `seamlock` is installed, and only
/// advertise a newer version once its downloadable artifact is actually live.
pub fn fetch_latest_version() -> Option<String> {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("seamlock"));
    let clean = match detect_install_method(&exe) {
        InstallMethod::Npm => {
            let val = curl_json(NPM_LATEST_API, None)?;
            let ver = val.get("version").and_then(|v| v.as_str())?.trim_start_matches('v');
            if is_newer_version(CURRENT_VERSION, ver) {
                let tarball = val
                    .get("dist")
                    .and_then(|d| d.get("tarball"))
                    .and_then(|t| t.as_str())?;
                if !url_head_ok(tarball) {
                    return None;
                }
                if let Some(plat) = npm_platform_pkg() {
                    let plat_url = format!("https://registry.npmjs.org/{plat}/-/{plat}-{ver}.tgz");
                    if !url_head_ok(&plat_url) {
                        return None;
                    }
                }
            }
            ver.to_owned()
        }
        InstallMethod::Cargo => {
            let val = curl_json(CRATES_API, None)?;
            val.get("crate")
                .and_then(|c| c.get("max_stable_version"))
                .and_then(|v| v.as_str())?
                .trim_start_matches('v')
                .to_owned()
        }
        InstallMethod::Homebrew | InstallMethod::Standalone => {
            let val = curl_json(RELEASES_API, Some("Accept: application/vnd.github+json"))?;
            val.get("tag_name")
                .and_then(|v| v.as_str())?
                .trim_start_matches('v')
                .to_owned()
        }
    };
    write_update_cache(&clean);
    Some(clean)
}

fn update_checks_disabled() -> bool {
    std::env::var("SEAMLOCK_NO_UPDATE_CHECK").ok().as_deref() == Some("1")
        || std::env::var("CI").is_ok_and(|v| !v.is_empty() && v != "0" && v != "false")
}

static UPDATE_CHECK_IN_FLIGHT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn spawn_background_update_check() {
    use std::sync::atomic::Ordering;
    if UPDATE_CHECK_IN_FLIGHT
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        std::thread::spawn(|| {
            let _ = fetch_latest_version();
            UPDATE_CHECK_IN_FLIGHT.store(false, Ordering::SeqCst);
        });
    }
}

/// Return a newer version string if known from cache, refreshing asynchronously
/// in a background thread when the cache is stale.
pub fn cached_newer_version() -> Option<String> {
    if update_checks_disabled() {
        return None;
    }
    let cache = read_update_cache();
    let stale = cache
        .as_ref()
        .is_none_or(|c| now_secs().saturating_sub(c.checked_at) >= UPDATE_CHECK_TTL_SECS);
    if stale {
        spawn_background_update_check();
    }
    cache.and_then(|c| is_newer_version(CURRENT_VERSION, &c.latest).then_some(c.latest))
}

/// Print a 1-line stderr notice if a newer release is cached (only on interactive TTYs).
pub fn maybe_print_update_notice() {
    if !io::IsTerminal::is_terminal(&io::stderr()) {
        return;
    }
    if let Some(latest) = cached_newer_version() {
        eprintln!("[seamlock] Update available: v{CURRENT_VERSION} -> v{latest}  (run `seamlock update`)");
    }
}

/// Detect how `seamlock` was installed from its executable path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallMethod {
    Npm,
    Homebrew,
    Cargo,
    Standalone,
}

pub fn detect_install_method(exe: &Path) -> InstallMethod {
    let s = exe.to_string_lossy().to_ascii_lowercase();
    if s.contains("node_modules") || s.contains("npm") || s.contains("pnpm") || s.contains("bun") {
        InstallMethod::Npm
    } else if s.contains("homebrew") || s.contains("cellar") || s.contains("linuxbrew") {
        InstallMethod::Homebrew
    } else if s.contains(".cargo/bin") || s.contains(".cargo\\bin") {
        InstallMethod::Cargo
    } else {
        InstallMethod::Standalone
    }
}

/// Upgrade Seamlock using the package manager that installed it.
pub fn run_update(check_only: bool) -> Result<()> {
    let _ = run_update_inner(check_only)?;
    Ok(())
}

/// Returns `Ok(true)` if an upgrade was actually performed.
fn run_update_inner(check_only: bool) -> Result<bool> {
    println!("Checking for updates (current: v{CURRENT_VERSION})...");
    let latest = fetch_latest_version();
    match &latest {
        Some(ver) if is_newer_version(CURRENT_VERSION, ver) => {
            println!("New release available: v{CURRENT_VERSION} -> v{ver}");
        }
        Some(ver) => {
            println!("Seamlock v{CURRENT_VERSION} is up to date (latest: v{ver}).");
            let plugin_updated = crate::plugin::update_teams_plugin_if_needed(check_only).unwrap_or(false);
            return Ok(plugin_updated);
        }
        None => {
            println!("No downloadable update available right now (current: v{CURRENT_VERSION}).");
            let plugin_updated = crate::plugin::update_teams_plugin_if_needed(check_only).unwrap_or(false);
            return Ok(plugin_updated);
        }
    }
    if check_only {
        return Ok(false);
    }
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("seamlock"));
    let method = detect_install_method(&exe);
    let status = match method {
        InstallMethod::Npm => {
            println!("Detected npm install -> running `npm install -g seamlock@latest`...");
            Command::new(if cfg!(windows) { "npm.cmd" } else { "npm" })
                .args(["install", "-g", "seamlock@latest"])
                .status()
                .context("running npm install -g seamlock@latest")?
        }
        InstallMethod::Homebrew => {
            println!("Detected Homebrew install -> running `brew upgrade lucas-rus/tap/seamlock`...");
            Command::new("brew")
                .args(["upgrade", "lucas-rus/tap/seamlock"])
                .status()
                .context("running brew upgrade")?
        }
        InstallMethod::Cargo => {
            if Command::new("cargo-binstall")
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success())
            {
                println!("Detected Cargo install -> running `cargo binstall -y seamlock-cli`...");
                Command::new("cargo")
                    .args(["binstall", "-y", "seamlock-cli"])
                    .status()
                    .context("running cargo binstall")?
            } else {
                println!("Detected Cargo install -> running `cargo install seamlock-cli --locked`...");
                Command::new("cargo")
                    .args(["install", "seamlock-cli", "--locked"])
                    .status()
                    .context("running cargo install")?
            }
        }
        InstallMethod::Standalone => {
            if cfg!(windows) {
                println!(
                    "Run in PowerShell to upgrade:\n  irm https://raw.githubusercontent.com/lucas-rus/seamlock/main/install.ps1 | iex"
                );
                return Ok(false);
            }
            println!("Detected standalone binary -> running official installer...");
            Command::new("sh")
                .args([
                    "-c",
                    "curl -fsSL https://raw.githubusercontent.com/lucas-rus/seamlock/main/install.sh | sh",
                ])
                .status()
                .context("running standalone installer")?
        }
    };
    if !status.success() {
        anyhow::bail!("upgrade command exited with status {status}");
    }
    println!("Seamlock updated successfully.");
    let _ = crate::plugin::update_teams_plugin_if_needed(false);
    Ok(true)
}

fn has_cmd(name: &str) -> bool {
    let finder = if cfg!(windows) { "where" } else { "which" };
    Command::new(finder)
        .arg(name)
        .output()
        .is_ok_and(|o| o.status.success())
}

fn home_path() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn file_contains(path: &Path, needle: &str) -> bool {
    std::fs::read_to_string(path).is_ok_and(|s| s.contains(needle))
}

#[derive(Clone, Debug)]
struct EditorInfo {
    name: &'static str,
    target: setup::ClientTarget,
    detected: bool,
    configured: bool,
    detail: &'static str,
}

fn detect_editors() -> Vec<EditorInfo> {
    let home = home_path();
    let p = |segs: &[&str]| -> PathBuf {
        let mut b = home.clone().unwrap_or_default();
        for s in segs {
            b.push(s);
        }
        b
    };
    vec![
        EditorInfo {
            name: "Claude Code",
            target: setup::ClientTarget::Claude,
            detected: has_cmd("claude") || p(&[".claude"]).is_dir(),
            configured: file_contains(&p(&[".claude", "settings.json"]), "seamlock")
                || file_contains(&PathBuf::from(".claude/settings.local.json"), "seamlock"),
            detail: "MCP + UserPromptSubmit / PreToolUse / PostToolUse hooks",
        },
        EditorInfo {
            name: "OpenCode",
            target: setup::ClientTarget::Opencode,
            detected: has_cmd("opencode") || p(&[".config", "opencode"]).is_dir(),
            configured: file_contains(&p(&[".config", "opencode", "opencode.json"]), "seamlock")
                || p(&[".config", "opencode", "plugins", "seamlock-ambient.js"]).is_file(),
            detail: "MCP + ambient execute.before / execute.after plugin",
        },
        EditorInfo {
            name: "Cursor",
            target: setup::ClientTarget::Cursor,
            detected: p(&[".cursor"]).is_dir(),
            configured: file_contains(&p(&[".cursor", "mcp.json"]), "seamlock")
                || file_contains(&p(&[".cursor", "hooks.json"]), "seamlock"),
            detail: "MCP + beforeSubmitPrompt / preToolUse / postToolUse hooks",
        },
        EditorInfo {
            name: "Antigravity",
            target: setup::ClientTarget::Antigravity,
            detected: p(&[".gemini", "antigravity"]).is_dir() || p(&[".gemini", "config"]).is_dir(),
            configured: file_contains(&p(&[".gemini", "antigravity", "mcp_config.json"]), "seamlock")
                || file_contains(&p(&[".gemini", "config", "mcp_config.json"]), "seamlock"),
            detail: "MCP server (16 symbol, brief, blast-radius & merge tools)",
        },
        EditorInfo {
            name: "Codex CLI",
            target: setup::ClientTarget::Codex,
            detected: has_cmd("codex") || p(&[".codex"]).is_dir(),
            configured: file_contains(&p(&[".codex", "config.toml"]), "seamlock"),
            detail: "MCP server in ~/.codex/config.toml",
        },
        EditorInfo {
            name: "Windsurf",
            target: setup::ClientTarget::Windsurf,
            detected: p(&[".codeium", "windsurf"]).is_dir(),
            configured: file_contains(&p(&[".codeium", "windsurf", "mcp_config.json"]), "seamlock"),
            detail: "MCP server in ~/.codeium/windsurf/mcp_config.json",
        },
        EditorInfo {
            name: "Gemini CLI",
            target: setup::ClientTarget::GeminiCli,
            detected: has_cmd("gemini") || p(&[".gemini", "settings.json"]).is_file(),
            configured: file_contains(&p(&[".gemini", "settings.json"]), "seamlock"),
            detail: "MCP server in ~/.gemini/settings.json",
        },
        EditorInfo {
            name: "VS Code / Copilot",
            target: setup::ClientTarget::Vscode,
            detected: Path::new(".vscode").is_dir(),
            configured: file_contains(&PathBuf::from(".vscode/mcp.json"), "seamlock"),
            detail: "MCP server in .vscode/mcp.json",
        },
    ]
}

#[derive(Clone, Debug)]
struct LiveSnap {
    repo_key: Option<String>,
    repo_name: Option<String>,
    branch: Option<String>,
    history: Keeper,
    daemon: Option<ambient::DaemonInfo>,
    sessions: usize,
    newer: Option<String>,
    editors: Vec<EditorInfo>,
}

impl LiveSnap {
    fn poll(cwd: &Path) -> Self {
        let repo_id = ambient::repo_identity(cwd);
        let (repo_key, repo_name, branch, daemon, sessions) = if let Some((key, root, _)) = repo_id {
            let name = root.file_name().and_then(|s| s.to_str()).map(str::to_owned);
            let br = Command::new("git")
                .args(["-C", &root.to_string_lossy(), "rev-parse", "--abbrev-ref", "HEAD"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
                .filter(|s| !s.is_empty());
            let d = ambient::read_live_daemon(&key);
            let sess = d
                .as_ref()
                .and_then(|info| {
                    crate::live::daemon_request(&info.addr, "status", "Status", &serde_json::json!({})).ok()
                })
                .and_then(|v| {
                    v.get("agents").and_then(|a| {
                        a.as_array()
                            .map(Vec::len)
                            .or_else(|| a.as_object().map(serde_json::Map::len))
                    })
                })
                .unwrap_or(0);
            (Some(key), name, br, d, sess)
        } else {
            (None, None, None, None, 0)
        };
        Self {
            repo_key,
            repo_name,
            branch,
            history: crate::history::keeper(cwd),
            daemon,
            sessions,
            newer: cached_newer_version(),
            editors: detect_editors(),
        }
    }
}

#[derive(Clone, Debug)]
struct RepoEntry {
    name: String,
    /// The repository the hub was started in.
    active: bool,
    path: PathBuf,
    display_path: String,
    branch: Option<String>,
    running: bool,
    working_agents: usize,
}

/// Agents of swarm runs that are running right now in the working tree at `root`.
fn tree_swarm_agents(root: &Path) -> usize {
    let mut swarm_agents = 0usize;
    let is_fresh_run = |dir: &Path| -> bool {
        !dir.join("report.md").exists()
            && std::fs::metadata(dir.join("heartbeat"))
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| SystemTime::now().duration_since(t).ok())
                .is_some_and(|age| age.as_secs() <= 30)
    };
    let meta_agent_count = |dir: &Path| -> Option<usize> {
        let raw = std::fs::read_to_string(dir.join("meta.json")).ok()?;
        let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
        val.get("agents").and_then(|a| a.as_array()).map(Vec::len)
    };

    if let Ok(rd) = std::fs::read_dir(root.join(".seamlock").join("mcp")) {
        for run_entry in rd.flatten() {
            let rp = run_entry.path();
            if is_fresh_run(&rp) {
                swarm_agents += meta_agent_count(&rp).unwrap_or(1).max(1);
            } else if let Ok(inner_rd) = std::fs::read_dir(&rp) {
                for inner in inner_rd.flatten() {
                    let ip = inner.path();
                    if is_fresh_run(&ip) {
                        swarm_agents += meta_agent_count(&rp)
                            .or_else(|| meta_agent_count(&ip))
                            .unwrap_or(1)
                            .max(1);
                    }
                }
            }
        }
    }
    if let Ok(rd) = std::fs::read_dir(root.join(".seamlock").join("runs")) {
        for entry in rd.flatten() {
            let p = entry.path();
            if is_fresh_run(&p) {
                swarm_agents += meta_agent_count(&p).unwrap_or(1).max(1);
            }
        }
    }

    swarm_agents
}

/// Live ambient sessions of a repository's daemon (one daemon serves all of its worktrees).
fn daemon_sessions(daemon: Option<&ambient::DaemonInfo>) -> usize {
    daemon
        .and_then(|info| crate::live::daemon_request(&info.addr, "status", "Status", &serde_json::json!({})).ok())
        .and_then(|v| {
            v.get("agents").and_then(|a| {
                a.as_array()
                    .map(Vec::len)
                    .or_else(|| a.as_object().map(serde_json::Map::len))
            })
        })
        .unwrap_or(0)
}

pub(crate) fn user_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn shorten_home(path: &Path) -> String {
    if let Some(home) = user_home()
        && let Ok(rel) = path.strip_prefix(&home)
    {
        let rel = rel.display().to_string();
        return format!("~/{}", if cfg!(windows) { rel.replace('\\', "/") } else { rel });
    }
    path.display().to_string()
}

fn git_branch(root: &Path) -> Option<String> {
    let head = std::fs::read_to_string(root.join(".git").join("HEAD")).ok()?;
    let trimmed = head.trim();
    if let Some(r) = trimmed.strip_prefix("ref: refs/heads/") {
        Some(r.to_owned())
    } else if !trimmed.is_empty() {
        Some(trimmed.chars().take(7).collect())
    } else {
        None
    }
}

/// Folders that hold no projects: caches, media, and what the system owns.
fn never_holds_repos(name: &str) -> bool {
    const SKIP: &[&str] = &[
        "node_modules",
        "target",
        "vendor",
        "dist",
        "build",
        "library",
        "applications",
        "appdata",
        "windows",
        "program files",
        "program files (x86)",
        "programdata",
        "system volume information",
        "recovery",
        "perflogs",
        "users",
        "downloads",
        "pictures",
        "movies",
        "videos",
        "music",
        "public",
    ];
    name.starts_with(['.', '$']) || SKIP.contains(&name.to_ascii_lowercase().as_str())
}

/// Where projects usually are, with how deep to look: the usual folders of the
/// home folder (also where OneDrive moved them), the home folder itself, and
/// on Windows the local drives.
fn project_places(home: Option<&Path>) -> Vec<(PathBuf, usize)> {
    let mut places = Vec::new();
    if let Some(home) = home {
        for sub in [
            "Projects",
            "dev",
            "code",
            "src",
            "workspace",
            "repos",
            "git",
            "GitHub",
            "source",
            "BSc",
            "Desktop",
            "Documents",
        ] {
            // Case differs between systems; the same folder is found once.
            for name in [sub.to_owned(), sub.to_ascii_lowercase(), capitalised(sub)] {
                places.push((home.join(name), 2));
            }
        }
        for sub in ["Desktop", "Documents"] {
            places.push((home.join("OneDrive").join(sub), 2));
        }
        places.push((home.to_path_buf(), 1));
    }
    #[cfg(windows)]
    places.extend(local_drives().into_iter().map(|d| (d, 2)));
    let mut seen = std::collections::BTreeSet::new();
    places.retain(|(p, _)| std::fs::canonicalize(p).is_ok_and(|c| c.is_dir() && seen.insert(c)));
    places
}

fn capitalised(s: &str) -> String {
    s[..1].to_ascii_uppercase() + &s[1..]
}

/// The drives in this PC. Network drives (one that is gone blocks for a long
/// time) and removable ones are left out.
#[cfg(windows)]
fn local_drives() -> Vec<PathBuf> {
    const DRIVE_FIXED: u32 = 3;
    unsafe extern "system" {
        fn GetDriveTypeW(root: *const u16) -> u32;
    }
    (b'A'..=b'Z')
        .map(|l| format!("{}:\\", l as char))
        .filter(|root| {
            let wide: Vec<u16> = root.encode_utf16().chain([0]).collect();
            // SAFETY: a NUL-terminated string that outlives the call.
            unsafe { GetDriveTypeW(wide.as_ptr()) == DRIVE_FIXED }
        })
        .map(PathBuf::from)
        .collect()
}

fn scan_repos(cwd: &Path) -> Vec<RepoEntry> {
    use std::collections::BTreeSet;
    let mut seen = BTreeSet::<PathBuf>::new();
    let mut roots = Vec::<PathBuf>::new();

    let mut push_repo = |p: PathBuf| {
        if !p.join(".git").exists() {
            return;
        }
        let canon = ambient::clean_canonical(&p);
        if seen.insert(canon.clone()) {
            roots.push(canon);
        }
    };

    // 1. Current repo (if cwd is inside one)
    if let Some((_, root, _)) = ambient::repo_identity(cwd) {
        push_repo(root);
    }

    // 2. Previously seen repos from ~/.seamlock/daemons/*/daemon.json
    if let Ok(home) = ambient::seamlock_home()
        && let Ok(entries) = std::fs::read_dir(home.join("daemons"))
    {
        for entry in entries.flatten() {
            let dj = entry.path().join("daemon.json");
            if let Ok(raw) = std::fs::read_to_string(dj)
                && let Ok(info) = serde_json::from_str::<ambient::DaemonInfo>(&raw)
            {
                let p = PathBuf::from(&info.repo_root);
                if p.is_dir() {
                    push_repo(p);
                }
            }
        }
    }

    // 3. Scan a directory up to `depth` levels deep for `.git` repos (fast, bounded).
    fn walk_for_repos(dir: &Path, depth: usize, out: &mut impl FnMut(PathBuf), budget: &mut usize) {
        if *budget == 0 || depth == 0 {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for entry in rd.flatten() {
            if *budget == 0 {
                return;
            }
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if never_holds_repos(name) {
                continue;
            }
            if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                continue;
            }
            *budget = budget.saturating_sub(1);
            if path.join(".git").exists() {
                out(path);
            } else if depth > 1 {
                walk_for_repos(&path, depth - 1, out, budget);
            }
        }
    }

    // Each place has its own limit, so a full one does not hide the others.
    walk_for_repos(cwd, 2, &mut push_repo, &mut 250);
    for (place, depth) in project_places(user_home().as_deref()) {
        walk_for_repos(&place, depth, &mut push_repo, &mut 250);
    }

    let active_key = ambient::repo_identity(cwd).map(|(k, _, _)| k);

    // One row per repository: the worktrees of a repository share its git
    // directory (and its daemon), so they are grouped under the main checkout
    // and their running agents are counted together.
    struct Group {
        key: Option<String>,
        main: PathBuf,
        trees: Vec<PathBuf>,
    }
    let mut groups: Vec<Group> = Vec::new();
    for path in roots {
        let ident = ambient::repo_identity(&path);
        let key = ident.as_ref().map(|(k, _, _)| k.clone());
        let main = ident
            .as_ref()
            .and_then(|(_, _, common)| {
                let parent = common.parent()?;
                (common.file_name().is_some_and(|n| n == ".git") && parent.join(".git").is_dir())
                    .then(|| parent.to_path_buf())
            })
            .unwrap_or_else(|| path.clone());
        match groups.iter_mut().find(|g| key.is_some() && g.key == key) {
            Some(g) => g.trees.push(path),
            None => groups.push(Group {
                key,
                main,
                trees: vec![path],
            }),
        }
    }

    let mut items: Vec<RepoEntry> = groups
        .into_iter()
        .take(40)
        .map(|g| {
            let path = g.main;
            let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("repo").to_owned();
            let display_path = shorten_home(&path);
            let branch = git_branch(&path);
            let daemon = g.key.as_deref().and_then(ambient::read_live_daemon);
            let running = daemon.is_some();
            let swarm: usize = g.trees.iter().map(|t| tree_swarm_agents(t)).sum();
            let working_agents = if swarm > 0 {
                swarm
            } else {
                daemon_sessions(daemon.as_ref())
            };
            RepoEntry {
                name,
                active: active_key.is_some() && g.key == active_key,
                path,
                display_path,
                branch,
                running,
                working_agents,
            }
        })
        .collect();

    items.sort_by(|a, b| {
        b.active
            .cmp(&a.active)
            .then_with(|| (b.working_agents > 0).cmp(&(a.working_agents > 0)))
            .then_with(|| b.working_agents.cmp(&a.working_agents))
            .then_with(|| b.running.cmp(&a.running))
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    items
}

fn is_terminal_agent(target: setup::ClientTarget) -> bool {
    matches!(
        target,
        setup::ClientTarget::Claude
            | setup::ClientTarget::Opencode
            | setup::ClientTarget::Codex
            | setup::ClientTarget::GeminiCli
    )
}

fn launch_gui_editor(target: setup::ClientTarget, dir: &Path) -> Result<String> {
    let try_spawn = |bin: &str, args: &[&str]| -> bool {
        Command::new(bin)
            .args(args)
            .arg(dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .is_ok()
    };
    let (label, launched) = match target {
        setup::ClientTarget::Cursor => {
            let ok = try_spawn("cursor", &[]) || (cfg!(target_os = "macos") && try_spawn("open", &["-a", "Cursor"]));
            ("Cursor", ok)
        }
        setup::ClientTarget::Antigravity => {
            let ok = try_spawn("antigravity", &[])
                || (cfg!(target_os = "macos") && try_spawn("open", &["-a", "Antigravity"]));
            if ok {
                return Ok(format!(
                    "Opened Antigravity Desktop — select {} in Projects (or install `agy` CLI to open directly in the repo).",
                    shorten_home(dir)
                ));
            }
            ("Antigravity", false)
        }
        setup::ClientTarget::Windsurf => {
            let ok =
                try_spawn("windsurf", &[]) || (cfg!(target_os = "macos") && try_spawn("open", &["-a", "Windsurf"]));
            ("Windsurf", ok)
        }
        setup::ClientTarget::Vscode => {
            let ok = try_spawn("code", &[])
                || (cfg!(target_os = "macos") && try_spawn("open", &["-a", "Visual Studio Code"]));
            ("VS Code", ok)
        }
        _ => anyhow::bail!("not a GUI editor"),
    };
    if launched {
        Ok(format!("Opened {label} in {}", shorten_home(dir)))
    } else {
        anyhow::bail!("Could not launch {label} — make sure its CLI/app is installed on this machine.")
    }
}

fn cli_agent_spec(target: setup::ClientTarget) -> Option<(&'static str, &'static str, bool)> {
    match target {
        setup::ClientTarget::Claude => Some(("Claude Code", "claude", false)),
        setup::ClientTarget::Opencode => Some(("OpenCode", "opencode", true)),
        setup::ClientTarget::Codex => Some(("Codex CLI", "codex", false)),
        setup::ClientTarget::GeminiCli => Some(("Gemini CLI", "gemini", false)),
        setup::ClientTarget::Antigravity if has_cmd("agy") => Some(("Antigravity CLI (agy)", "agy", false)),
        _ => None,
    }
}

#[cfg(unix)]
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Try to open `target` (`claude`, `opencode`, `codex`, `gemini`) in a brand-new
/// OS terminal window pointed at `dir`, leaving the `seamlock` TUI open for `/watch`
/// or launching additional parallel agents. Returns `None` on headless/SSH environments.
fn launch_cli_in_new_terminal(target: setup::ClientTarget, dir: &Path) -> Option<String> {
    let (label, bin, pass_dir_arg) = cli_agent_spec(target)?;
    if !has_cmd(bin) {
        return None;
    }

    #[cfg(target_os = "macos")]
    {
        let dir_q = shell_quote(&dir.to_string_lossy());
        let shell_cmd = if pass_dir_arg {
            format!("cd {dir_q} && {bin} {dir_q}")
        } else {
            format!("cd {dir_q} && {bin}")
        };
        let as_escaped = shell_cmd.replace('\\', "\\\\").replace('"', "\\\"");
        let term = std::env::var("TERM_PROGRAM").unwrap_or_default();
        let script = if term == "iTerm.app" {
            format!(
                "tell application \"iTerm\"\n  activate\n  set newWin to (create window with default profile)\n  tell current session of newWin to write text \"{as_escaped}\"\nend tell"
            )
        } else {
            format!("tell application \"Terminal\"\n  activate\n  do script \"{as_escaped}\"\nend tell")
        };
        if Command::new("osascript")
            .args(["-e", &script])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
        {
            return Some(format!(
                "Opened {label} in a new terminal window ({}) — type /watch to monitor live.",
                shorten_home(dir)
            ));
        }
        None
    }

    #[cfg(target_os = "windows")]
    {
        let dir_s = dir.to_string_lossy().into_owned();
        let cmd_str = if pass_dir_arg {
            format!("{bin} \"{dir_s}\"")
        } else {
            bin.to_owned()
        };
        let spawned = Command::new("wt.exe")
            .args(["new-tab", "-d", &dir_s, "cmd", "/k", &cmd_str])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .is_ok()
            || Command::new("cmd")
                .args(["/C", "start", "", "/D", &dir_s, "cmd", "/k", &cmd_str])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .is_ok();
        if spawned {
            return Some(format!(
                "Opened {label} in a new terminal window ({}) — type /watch to monitor live.",
                shorten_home(dir)
            ));
        }
        None
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
            return None;
        }
        let dir_s = dir.to_string_lossy().into_owned();
        let dir_q = shell_quote(&dir_s);
        let shell_cmd = if pass_dir_arg {
            format!("cd {dir_q} && {bin} {dir_q}; exec ${{SHELL:-sh}}")
        } else {
            format!("cd {dir_q} && {bin}; exec ${{SHELL:-sh}}")
        };
        let try_term = |prog: &str, args: &[&str]| -> bool {
            has_cmd(prog)
                && Command::new(prog)
                    .args(args)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .is_ok()
        };
        let ok = try_term("wezterm", &["start", "--cwd", &dir_s, "--", "sh", "-lc", &shell_cmd])
            || try_term("kitty", &["--directory", &dir_s, "sh", "-lc", &shell_cmd])
            || try_term(
                "alacritty",
                &["--working-directory", &dir_s, "-e", "sh", "-lc", &shell_cmd],
            )
            || try_term(
                "gnome-terminal",
                &["--working-directory", &dir_s, "--", "sh", "-lc", &shell_cmd],
            )
            || try_term("konsole", &["--workdir", &dir_s, "-e", "sh", "-lc", &shell_cmd])
            || try_term("x-terminal-emulator", &["-e", "sh", "-lc", &shell_cmd])
            || try_term("xterm", &["-e", "sh", "-lc", &shell_cmd]);
        if ok {
            return Some(format!(
                "Opened {label} in a new terminal window ({}) — type /watch to monitor live.",
                shorten_home(dir)
            ));
        }
        None
    }
}

fn launch_cli_agent(target: setup::ClientTarget, dir: &Path) -> Result<()> {
    let (label, bin, pass_dir_arg) = cli_agent_spec(target).ok_or_else(|| anyhow::anyhow!("not a terminal agent"))?;
    println!(
        "Launching {label} in {} (exit {label} to return to Seamlock)...\n",
        shorten_home(dir)
    );
    let mut cmd = Command::new(bin);
    cmd.current_dir(dir);
    if pass_dir_arg {
        cmd.arg(dir);
    }
    let _ = cmd.status().with_context(|| format!("launching `{bin}`"))?;
    Ok(())
}

/// Launch a configured CLI agent or GUI editor pointed at an arbitrary directory
/// (such as a linked pair worktree).
pub fn launch_agent_in_dir(target: setup::ClientTarget, dir: &Path) -> Result<String> {
    if is_terminal_agent(target) || (target == setup::ClientTarget::Antigravity && has_cmd("agy")) {
        if let Some(msg) = launch_cli_in_new_terminal(target, dir) {
            return Ok(msg);
        }
        launch_cli_agent(target, dir)?;
        return Ok(format!("Finished {target:?} in {}.", shorten_home(dir)));
    }
    launch_gui_editor(target, dir)
}

fn target_slug(target: setup::ClientTarget) -> &'static str {
    match target {
        setup::ClientTarget::Claude => "claude",
        setup::ClientTarget::Opencode => "opencode",
        setup::ClientTarget::Cursor => "cursor",
        setup::ClientTarget::Antigravity => "antigravity",
        setup::ClientTarget::Codex => "codex",
        setup::ClientTarget::Windsurf => "windsurf",
        setup::ClientTarget::GeminiCli => "gemini",
        setup::ClientTarget::Vscode => "vscode",
        setup::ClientTarget::All => "agent",
    }
}

/// How paired agents share or isolate their working tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairMode {
    /// Each agent gets its own linked git worktree under `.seamlock/worktrees/<slot>`.
    IsolatedWorktrees,
    /// All agents open in the same repository directory, sharing one Seamlock daemon.
    SharedDirectory,
}

impl PairMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::IsolatedWorktrees => "Isolated worktrees (one linked worktree per agent)",
            Self::SharedDirectory => "Shared repo folder (same working tree, one daemon)",
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            Self::IsolatedWorktrees => Self::SharedDirectory,
            Self::SharedDirectory => Self::IsolatedWorktrees,
        }
    }
}

/// Configuration for pairing 1..N local agents.
#[derive(Clone, Debug)]
pub struct PairOptions {
    pub mode: PairMode,
    pub no_launch: bool,
    pub prefix: Option<String>,
}

impl Default for PairOptions {
    fn default() -> Self {
        Self {
            mode: PairMode::IsolatedWorktrees,
            no_launch: false,
            prefix: None,
        }
    }
}

/// Build deterministic slot names for an arbitrary list of agents (e.g.
/// `[Claude, Claude, Opencode]` -> `["claude-1", "claude-2", "opencode"]`).
pub fn assign_pair_slots(agents: &[setup::ClientTarget], prefix: Option<&str>) -> Vec<(setup::ClientTarget, String)> {
    let mut totals = std::collections::HashMap::<&'static str, usize>::new();
    for &t in agents {
        *totals.entry(target_slug(t)).or_insert(0) += 1;
    }
    let mut seen = std::collections::HashMap::<&'static str, usize>::new();
    let clean_prefix = prefix.map(ambient::sanitize_slot).filter(|p| !p.is_empty());
    agents
        .iter()
        .map(|&t| {
            let slug = target_slug(t);
            let count = totals.get(slug).copied().unwrap_or(1);
            let idx = seen.entry(slug).or_insert(0);
            *idx += 1;
            let base = if count > 1 {
                format!("{slug}-{}", *idx)
            } else {
                slug.to_owned()
            };
            let slot = match &clean_prefix {
                Some(p) => format!("{p}-{base}"),
                None => base,
            };
            (t, slot)
        })
        .collect()
}

/// Pair any number of local agents (1, 2, 3, ...) with configurable workspace
/// isolation and launch settings, all sharing one local ambient daemon.
pub fn pair_local_agents_with_options(
    repo_dir: &Path,
    exe: &Path,
    agents: &[setup::ClientTarget],
    opts: &PairOptions,
) -> Result<Vec<String>> {
    if agents.is_empty() {
        anyhow::bail!("pick at least one agent to pair (e.g. `seamlock pair claude opencode`)");
    }
    crate::history::save_before(repo_dir, "Before the AIs started")?;
    let info = ambient::start_daemon(repo_dir, exe)?;
    let mut notes = vec![format!(
        "Local Seamlock daemon active at {} (pid {}) · {}.",
        info.addr,
        info.pid,
        match opts.mode {
            PairMode::IsolatedWorktrees => "isolated worktrees",
            PairMode::SharedDirectory => "shared directory",
        }
    )];

    let slots = assign_pair_slots(agents, opts.prefix.as_deref());
    let mut setup_done = std::collections::HashSet::new();
    for (target, slot) in slots {
        if setup_done.insert(target) {
            let _ = setup::run_setup(&setup::SetupOptions {
                client: target,
                model: None,
                project_local: false,
                install_hooks: true,
                install_swarm_rule: false,
                seamlock_exe: exe.to_path_buf(),
            });
        }
        let launch_dir = match opts.mode {
            PairMode::IsolatedWorktrees => {
                let (wt_dir, branch) = ambient::ensure_pair_worktree(repo_dir, &slot)?;
                notes.push(format!(
                    "Worktree `{slot}` ready at {} (branch `{branch}`).",
                    shorten_home(&wt_dir)
                ));
                wt_dir
            }
            PairMode::SharedDirectory => {
                notes.push(format!(
                    "Agent `{slot}` targeting shared repo {}.",
                    shorten_home(repo_dir)
                ));
                repo_dir.to_path_buf()
            }
        };
        if !opts.no_launch {
            match launch_agent_in_dir(target, &launch_dir) {
                Ok(msg) => notes.push(msg),
                Err(e) => notes.push(format!("Could not auto-launch {slot}: {e}")),
            }
        }
    }
    Ok(notes)
}

/// Backwards-compatible wrapper for pairing one or two local agents.
pub fn pair_local_agents(
    repo_dir: &Path,
    exe: &Path,
    first: setup::ClientTarget,
    second: Option<setup::ClientTarget>,
    no_launch: bool,
) -> Result<Vec<String>> {
    let mut agents = vec![first];
    if let Some(s) = second {
        agents.push(s);
    }
    pair_local_agents_with_options(
        repo_dir,
        exe,
        &agents,
        &PairOptions {
            no_launch,
            ..PairOptions::default()
        },
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum View {
    Home,
    Repos,
    Launch,
    Pair,
    Pairs,
    Editors,
    SetupPrompt,
    Watch,
    Help,
}

#[derive(Clone, Debug)]
struct PairBuilder {
    /// Selected instance count per editor (can pick 1, 2, 3+ of any combination).
    counts: Vec<(setup::ClientTarget, usize)>,
    mode: PairMode,
    auto_launch: bool,
    open_watch: bool,
}

impl PairBuilder {
    fn from_editors(editors: &[EditorInfo]) -> Self {
        let mut counts: Vec<(setup::ClientTarget, usize)> = editors.iter().map(|e| (e.target, 0)).collect();
        // Pre-select up to 2 configured/detected editors so the user can launch immediately or tweak.
        let mut picked = 0usize;
        for (i, e) in editors.iter().enumerate() {
            if e.configured && picked < 2 {
                counts[i].1 = 1;
                picked += 1;
            }
        }
        if picked == 0 {
            for (i, e) in editors.iter().enumerate() {
                if e.detected && picked < 2 {
                    counts[i].1 = 1;
                    picked += 1;
                }
            }
        }
        Self {
            counts,
            mode: PairMode::IsolatedWorktrees,
            auto_launch: true,
            open_watch: true,
        }
    }

    fn selected_agents(&self) -> Vec<setup::ClientTarget> {
        let mut out = Vec::new();
        for &(t, n) in &self.counts {
            for _ in 0..n {
                out.push(t);
            }
        }
        out
    }

    fn count_for(&self, target: setup::ClientTarget) -> usize {
        self.counts
            .iter()
            .find(|(t, _)| *t == target)
            .map(|(_, n)| *n)
            .unwrap_or(0)
    }

    fn adjust(&mut self, target: setup::ClientTarget, delta: isize) {
        if let Some((_, n)) = self.counts.iter_mut().find(|(t, _)| *t == target) {
            if delta > 0 {
                *n = (*n + delta as usize).min(8);
            } else {
                *n = n.saturating_sub((-delta) as usize);
            }
        } else if delta > 0 {
            self.counts.push((target, (delta as usize).min(8)));
        }
    }
}

#[derive(Clone, Debug)]
struct LogLine {
    ok: bool,
    text: String,
}

struct TermGuard;

impl TermGuard {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode()?;
        // `Screen` places and wraps the lines itself.
        execute!(io::stdout(), EnterAlternateScreen, Hide, DisableLineWrap)?;
        Ok(Self)
    }
}

impl Drop for TermGuard {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), EnableLineWrap, Show, LeaveAlternateScreen, ResetColor);
        let _ = terminal::disable_raw_mode();
    }
}

/// What is on the screen, line by line. Only lines that changed are written:
/// erasing and redrawing everything flickers in terminals that show each step
/// (the Windows console).
#[derive(Default)]
struct Screen {
    size: (u16, u16),
    lines: Vec<String>,
}

impl Screen {
    /// The output that turns what is shown into `frame` (lines end in `\r\n`);
    /// empty when nothing changed.
    fn update(&mut self, frame: &str, size: (u16, u16)) -> Result<Vec<u8>> {
        // Each line starts with the colours still set at the end of the one
        // before; one too long for the window goes on in the next.
        let width = size.0.max(1) as usize;
        let mut colours = String::new();
        let mut lines: Vec<String> = Vec::new();
        for text in frame.split("\r\n") {
            let (mut line, mut used) = (colours.clone(), 0);
            let mut rest = text;
            while let Some(c) = rest.chars().next() {
                let code = rest
                    .strip_prefix("\x1b[")
                    .and_then(|r| r.find(|c: char| c.is_ascii_alphabetic()));
                if let Some(end) = code.map(|i| i + 3) {
                    match &rest[..end] {
                        "\x1b[0m" | "\x1b[m" => colours.clear(),
                        sgr if sgr.ends_with('m') => colours.push_str(sgr),
                        _ => {}
                    }
                    line.push_str(&rest[..end]);
                    rest = &rest[end..];
                    continue;
                }
                if used == width {
                    lines.push(std::mem::replace(&mut line, colours.clone()));
                    used = 0;
                }
                line.push(c);
                used += 1;
                rest = &rest[c.len_utf8()..];
            }
            lines.push(line);
        }
        // A frame higher than the window shows its end, where the prompt is.
        let hidden = lines.len().saturating_sub(size.1.max(1) as usize);
        lines.drain(..hidden);

        let mut out = Vec::new();
        let redraw = self.size != size;
        if redraw {
            queue!(out, ResetColor, Clear(ClearType::All))?;
            self.lines.clear();
        }
        for (i, line) in lines.iter().enumerate() {
            if self.lines.get(i) != Some(line) {
                queue!(out, MoveTo(0, i as u16), ResetColor)?;
                out.extend_from_slice(line.as_bytes());
                queue!(out, ResetColor, Clear(ClearType::UntilNewLine))?;
            }
        }
        if self.lines.len() > lines.len() {
            queue!(
                out,
                MoveTo(0, lines.len() as u16),
                ResetColor,
                Clear(ClearType::FromCursorDown)
            )?;
        }
        self.size = size;
        self.lines = lines;
        Ok(out)
    }
}

struct App {
    /// Emptied whenever another program may have written to the terminal.
    screen: std::cell::RefCell<Screen>,
    exe: PathBuf,
    cwd: PathBuf,
    help_text: String,
    view: View,
    selected: usize,
    slash_selected: usize,
    input: String,
    logs: Vec<LogLine>,
    snap: LiveSnap,
    repos: Vec<RepoEntry>,
    pair: PairBuilder,
    paired: Vec<ambient::PairWorktreeInfo>,
    pending_setup: Option<(setup::ClientTarget, View)>,
    last_poll: Instant,
    watch_dir: Option<PathBuf>,
    watch_follower: Option<crate::watch::Follower>,
    last_watch_poll: Instant,
    notified_update: Option<String>,
    tz_offset_s: i64,
    tick: usize,
    quit: bool,
    /// When set, temporarily leave alt-screen to run an interactive subprocess (e.g. update / watch --web / CLI agent).
    pending_external: Option<ExternalAction>,
}

enum ExternalAction {
    Update,
    WatchWeb(PathBuf),
    LaunchCli {
        target: setup::ClientTarget,
        dir: PathBuf,
    },
    Teams {
        args: Vec<String>,
        dir: PathBuf,
    },
    /// `seamlock history|save|undo|apply`, which may ask something.
    Own {
        args: Vec<String>,
        dir: PathBuf,
    },
}

impl App {
    fn new(exe: PathBuf, cwd: PathBuf, help_text: String) -> Self {
        let snap = LiveSnap::poll(&cwd);
        let pair = PairBuilder::from_editors(&snap.editors);
        Self {
            exe,
            cwd,
            help_text,
            view: View::Home,
            selected: 0,
            slash_selected: 0,
            input: String::new(),
            logs: vec![LogLine {
                ok: true,
                text: "Use ↑/↓ + Enter, or type / (/watch, /repos, /pair, /open, /up, /setup, /update, /help)".into(),
            }],
            snap,
            repos: Vec::new(),
            pair,
            paired: Vec::new(),
            pending_setup: None,
            last_poll: Instant::now(),
            watch_dir: None,
            watch_follower: None,
            last_watch_poll: Instant::now(),
            notified_update: None,
            tz_offset_s: crate::watch::local_offset(),
            tick: 0,
            screen: Default::default(),
            quit: false,
            pending_external: None,
        }
    }

    fn sorted_launch_editors(&self) -> Vec<EditorInfo> {
        let mut eds = self.snap.editors.clone();
        eds.sort_by(|a, b| {
            b.configured
                .cmp(&a.configured)
                .then_with(|| b.detected.cmp(&a.detected))
        });
        eds
    }

    fn open_pairs_view(&mut self) {
        if self.snap.repo_name.is_none() {
            self.push_log(false, "Pick a repository first (/repos) to inspect paired worktrees.");
            self.open_repos_view();
            return;
        }
        let pruned = ambient::auto_prune_idle_pairs(&self.cwd, 1800);
        for note in pruned {
            self.push_log(true, format!("Auto-unpaired: {note}"));
        }
        self.refresh_pairs();
        self.view = View::Pairs;
        self.selected = 0;
    }

    fn refresh_pairs(&mut self) {
        self.paired = ambient::list_pair_worktrees(&self.cwd).unwrap_or_default();
        if self.selected >= self.paired.len().max(1) {
            self.selected = self.paired.len().saturating_sub(1);
        }
    }

    fn unpair_selected(&mut self, force: bool) {
        let Some(item) = self.paired.get(self.selected).cloned() else {
            self.view = View::Home;
            self.selected = 0;
            return;
        };
        match ambient::unpair_worktree(&self.cwd, &item.slot, force, false) {
            Ok(msg) => {
                self.push_log(true, msg);
                self.refresh_pairs();
            }
            Err(e) => self.push_log(false, e.to_string()),
        }
    }

    fn open_repos_view(&mut self) {
        self.repos = scan_repos(&self.cwd);
        self.view = View::Repos;
        self.selected = 0;
        if self.repos.is_empty() {
            self.push_log(
                false,
                "No git repositories found in this directory or common dev folders.",
            );
        } else {
            self.push_log(true, format!("Found {} git repository(ies).", self.repos.len()));
        }
    }

    fn launch_or_setup_agent(&mut self, target: setup::ClientTarget) {
        if self.snap.repo_name.is_none() {
            self.push_log(false, "Pick a repository first (/repos) before launching an agent.");
            self.open_repos_view();
            return;
        }
        let mut ed = self.snap.editors.iter().find(|e| e.target == target).cloned();
        if ed.as_ref().is_some_and(|e| !e.configured) {
            self.push_log(true, format!("Setting up {} first...", ed.as_ref().unwrap().name));
            self.run_setup_client(target, false);
            ed = self.snap.editors.iter().find(|e| e.target == target).cloned();
        }
        // Ensure Seamlock is running for this repo before opening the agent.
        if self.snap.daemon.is_none() {
            match ambient::start_daemon(&self.cwd, &self.exe) {
                Ok(info) => {
                    self.push_log(true, format!("Started Seamlock ({}, pid {}).", info.addr, info.pid));
                    self.snap = LiveSnap::poll(&self.cwd);
                    self.last_poll = Instant::now();
                }
                Err(e) => self.push_log(false, format!("Could not start Seamlock: {e}")),
            }
        }
        let dir = self.cwd.clone();
        if is_terminal_agent(target) || (target == setup::ClientTarget::Antigravity && has_cmd("agy")) {
            if let Some(msg) = launch_cli_in_new_terminal(target, &dir) {
                self.push_log(true, msg);
            } else {
                self.pending_external = Some(ExternalAction::LaunchCli { target, dir });
            }
        } else {
            match launch_gui_editor(target, &dir) {
                Ok(msg) => self.push_log(true, msg),
                Err(e) => {
                    if let Some(info) = ed {
                        self.push_log(false, format!("{e} ({} is now configured.)", info.name));
                    } else {
                        self.push_log(false, e.to_string());
                    }
                }
            }
        }
    }

    fn push_log(&mut self, ok: bool, text: impl Into<String>) {
        self.logs.push(LogLine { ok, text: text.into() });
        if self.logs.len() > 6 {
            let drain = self.logs.len() - 6;
            self.logs.drain(0..drain);
        }
    }

    fn home_items(&self) -> Vec<(&'static str, String)> {
        let (daemon_title, daemon_label) = if self.snap.daemon.is_some() {
            (
                "Stop Seamlock",
                "Stop Seamlock coordination for this repo (/down)".into(),
            )
        } else {
            (
                "Start Seamlock",
                "Start Seamlock coordination for this repo (/up)".into(),
            )
        };
        let update_label = match &self.snap.newer {
            Some(v) => format!("Upgrade Seamlock (v{CURRENT_VERSION} -> v{v})"),
            None => "Check for updates / Upgrade Seamlock (/update)".into(),
        };
        let repo_label = match &self.snap.repo_name {
            Some(r) => format!("Switch repo, see working agents, or open Watch (current: {r}) (/repos)"),
            None => "Scan for git repos, see working agents, and open Watch or an agent (/repos)".into(),
        };
        let launch_label = match &self.snap.repo_name {
            Some(r) => format!("Open Live Watch or pick an agent in {r} (/open)"),
            None => "Pick a repo first, then launch Claude, OpenCode, Cursor, Antigravity... (/open)".into(),
        };
        let watch_label = if self.snap.sessions > 0 {
            format!(
                "{} active session(s) · watch live coordination in this terminal (/watch)",
                self.snap.sessions
            )
        } else {
            "Watch live agent coordination in this terminal (/watch)".into()
        };
        vec![
            ("Open a repo", repo_label),
            ("Live Watch (Terminal)", watch_label),
            (
                "Live Watch (Browser)",
                "Open the Live Watch graph & activity dashboard in your browser (/watch web)".into(),
            ),
            ("Launch agent", launch_label),
            (
                "Pair agents",
                "Pair 2, 3, or more local agents with custom worktree & launch settings (/pair)".into(),
            ),
            (daemon_title, daemon_label),
            (
                "Setup all detected editors",
                "Wire MCP + hooks across every detected client (/setup)".into(),
            ),
            (
                "Choose editor to setup",
                "Claude Code, OpenCode, Cursor, Antigravity, Codex, Windsurf, Gemini, VS Code (/editors)".into(),
            ),
            (
                "Refresh status",
                "Re-poll live repository, daemon, sessions, and editor status (/status)".into(),
            ),
            ("Updates", update_label),
            ("CLI Reference", "View slash commands and full CLI flags (/help)".into()),
        ]
    }

    fn current_list_len(&self) -> usize {
        match self.view {
            View::Home => self.home_items().len(),
            View::Repos => self.repos.len().max(1),
            View::Launch => self.snap.editors.len() + 2, // +2 for Live Watch & Switch to repo (Home)
            View::Pair => self.snap.editors.len() + 4,   // Launch + 3 settings + editors
            View::Pairs => self.paired.len().max(1),
            View::Editors => self.snap.editors.len() + 1, // +1 for "All detected editors"
            View::SetupPrompt => 2,
            View::Watch | View::Help => 1,
        }
    }

    fn supports_swarm_rule(client: setup::ClientTarget) -> bool {
        matches!(
            client,
            setup::ClientTarget::All
                | setup::ClientTarget::Claude
                | setup::ClientTarget::Opencode
                | setup::ClientTarget::Codex
                | setup::ClientTarget::Cursor
        )
    }

    fn setup_client_label(client: setup::ClientTarget) -> &'static str {
        match client {
            setup::ClientTarget::All => "ALL DETECTED EDITORS",
            setup::ClientTarget::Claude => "CLAUDE CODE",
            setup::ClientTarget::Opencode => "OPENCODE",
            setup::ClientTarget::Cursor => "CURSOR",
            setup::ClientTarget::Antigravity => "ANTIGRAVITY",
            setup::ClientTarget::Codex => "CODEX",
            setup::ClientTarget::Windsurf => "WINDSURF",
            setup::ClientTarget::GeminiCli => "GEMINI CLI",
            setup::ClientTarget::Vscode => "VS CODE",
        }
    }

    fn setup_rule_files_hint(client: setup::ClientTarget) -> &'static str {
        match client {
            setup::ClientTarget::All => "CLAUDE.md, AGENTS.md, and .cursor/rules/seamlock.mdc",
            setup::ClientTarget::Claude => "~/.claude/CLAUDE.md",
            setup::ClientTarget::Opencode => "~/.config/opencode/AGENTS.md",
            setup::ClientTarget::Codex => "~/.codex/AGENTS.md",
            setup::ClientTarget::Cursor => ".cursor/rules/seamlock.mdc",
            _ => "agent prompt files",
        }
    }

    fn begin_setup_client(&mut self, client: setup::ClientTarget) {
        if Self::supports_swarm_rule(client) {
            let return_to = match self.view {
                View::Editors => View::Editors,
                _ => View::Home,
            };
            self.pending_setup = Some((client, return_to));
            self.view = View::SetupPrompt;
            self.selected = 0;
        } else {
            self.run_setup_client(client, false);
        }
    }

    fn complete_setup_prompt(&mut self, install_swarm_rule: bool) {
        if let Some((client, return_to)) = self.pending_setup.take() {
            self.view = return_to;
            self.selected = 0;
            self.run_setup_client(client, install_swarm_rule);
        } else {
            self.view = View::Home;
            self.selected = 0;
        }
    }

    fn cancel_setup_prompt(&mut self) {
        if let Some((_, return_to)) = self.pending_setup.take() {
            self.view = return_to;
        } else {
            self.view = View::Home;
        }
        self.selected = 0;
    }

    fn run_setup_client(&mut self, client: setup::ClientTarget, install_swarm_rule: bool) {
        match setup::run_setup(&setup::SetupOptions {
            client,
            model: None,
            project_local: false,
            install_hooks: true,
            install_swarm_rule,
            seamlock_exe: self.exe.clone(),
        }) {
            Ok(actions) => {
                for a in actions {
                    self.push_log(true, a);
                }
            }
            Err(e) => self.push_log(false, format!("Setup failed: {e}")),
        }
        if crate::plugin::is_teams_active() && self.snap.repo_name.is_some() {
            let target = match client {
                setup::ClientTarget::All => "auto",
                setup::ClientTarget::Claude => "claude",
                setup::ClientTarget::Opencode => "opencode",
                setup::ClientTarget::Cursor => "cursor",
                setup::ClientTarget::Antigravity => "antigravity",
                setup::ClientTarget::Codex => "codex",
                setup::ClientTarget::Windsurf => "windsurf",
                setup::ClientTarget::GeminiCli => "gemini",
                setup::ClientTarget::Vscode => "vscode",
            };
            let args = vec!["setup".to_owned(), target.to_owned()];
            match crate::plugin::run_teams_capture(&self.cwd, &args) {
                Ok((ok, out)) => {
                    for line in out.lines().take(8) {
                        if !line.trim().is_empty() {
                            self.push_log(ok, line.to_owned());
                        }
                    }
                    if ok && let Some(badge) = crate::plugin::signed_in_badge() {
                        self.push_log(true, format!("Synced editor setup for signed-in account ({badge})."));
                    }
                }
                Err(e) => self.push_log(false, format!("Plugin setup failed: {e}")),
            }
        }
        self.snap = LiveSnap::poll(&self.cwd);
        self.last_poll = Instant::now();
    }

    fn toggle_daemon(&mut self) {
        if self.snap.repo_name.is_none() {
            self.push_log(false, "Not inside a git repository — cd into a repo first.");
            return;
        }
        if self.snap.daemon.is_some() {
            match ambient::stop_daemon(&self.cwd) {
                Ok(_) => self.push_log(true, "Stopped Seamlock for this repository."),
                Err(e) => self.push_log(false, format!("Stop failed: {e}")),
            }
        } else {
            match ambient::start_daemon(&self.cwd, &self.exe) {
                Ok(info) => self.push_log(
                    true,
                    format!("Seamlock started for this repo ({}, pid {}).", info.addr, info.pid),
                ),
                Err(e) => self.push_log(false, format!("Start failed: {e}")),
            }
        }
        self.snap = LiveSnap::poll(&self.cwd);
        self.last_poll = Instant::now();
    }

    fn execute_selected(&mut self) {
        match self.view {
            View::Home => match self.selected {
                0 => self.open_repos_view(),
                1 => self.trigger_watch(),
                2 => self.trigger_watch_web(),
                3 => {
                    if self.snap.repo_name.is_none() {
                        self.open_repos_view();
                    } else {
                        self.view = View::Launch;
                        self.selected = 0;
                    }
                }
                4 => {
                    if self.snap.repo_name.is_none() {
                        self.push_log(false, "Pick a repository first (/repos) before pairing agents.");
                        self.open_repos_view();
                    } else {
                        self.view = View::Pair;
                        self.selected = 0;
                    }
                }
                5 => self.toggle_daemon(),
                6 => self.begin_setup_client(setup::ClientTarget::All),
                7 => {
                    self.view = View::Editors;
                    self.selected = 0;
                }
                8 => {
                    self.snap = LiveSnap::poll(&self.cwd);
                    self.last_poll = Instant::now();
                    self.push_log(true, "Refreshed live repository, daemon, and editor status.");
                }
                9 => {
                    self.pending_external = Some(ExternalAction::Update);
                }
                10 => {
                    self.view = View::Help;
                    self.selected = 0;
                }
                _ => {}
            },
            View::Repos => {
                if let Some(repo) = self.repos.get(self.selected).cloned() {
                    self.cwd = repo.path.clone();
                    self.snap = LiveSnap::poll(&self.cwd);
                    self.last_poll = Instant::now();
                    self.push_log(true, format!("Selected repo {} ({}).", repo.name, repo.display_path));
                    self.view = View::Launch;
                    self.selected = 0;
                } else {
                    self.view = View::Home;
                    self.selected = 0;
                }
            }
            View::Launch => match self.selected {
                0 => self.trigger_watch(),
                1 => {
                    self.view = View::Home;
                    self.selected = 0;
                }
                idx => {
                    let eds = self.sorted_launch_editors();
                    if let Some(ed) = eds.get(idx - 2).cloned() {
                        self.launch_or_setup_agent(ed.target);
                    }
                }
            },
            View::Pair => self.pair_adjust_or_activate(1),
            View::Pairs => self.unpair_selected(false),
            View::Editors => {
                if self.selected == 0 {
                    self.begin_setup_client(setup::ClientTarget::All);
                } else if let Some(ed) = self.snap.editors.get(self.selected - 1).cloned() {
                    self.begin_setup_client(ed.target);
                }
            }
            View::SetupPrompt => {
                self.complete_setup_prompt(self.selected == 1);
            }
            View::Watch | View::Help => {
                self.view = View::Home;
                self.selected = 0;
            }
        }
    }

    fn pair_adjust_or_activate(&mut self, delta: isize) {
        match self.selected {
            0 if delta > 0 => {
                let agents = self.pair.selected_agents();
                if agents.is_empty() {
                    self.push_log(false, "Select at least one agent below (press Enter or → to add).");
                    return;
                }
                let opts = PairOptions {
                    mode: self.pair.mode,
                    no_launch: !self.pair.auto_launch,
                    prefix: None,
                };
                match pair_local_agents_with_options(&self.cwd, &self.exe, &agents, &opts) {
                    Ok(lines) => {
                        for l in lines {
                            self.push_log(true, l);
                        }
                        self.snap = LiveSnap::poll(&self.cwd);
                        self.last_poll = Instant::now();
                        if self.pair.open_watch {
                            self.trigger_watch();
                        } else {
                            self.view = View::Home;
                            self.selected = 0;
                        }
                    }
                    Err(e) => self.push_log(false, format!("Pair failed: {e}")),
                }
            }
            1 => self.pair.mode = self.pair.mode.toggle(),
            2 => self.pair.auto_launch = !self.pair.auto_launch,
            3 => self.pair.open_watch = !self.pair.open_watch,
            idx if idx >= 4 => {
                let eds = self.sorted_launch_editors();
                if let Some(ed) = eds.get(idx - 4) {
                    self.pair.adjust(ed.target, delta);
                }
            }
            _ => {}
        }
    }

    /// Resolve the best directory for Live Watch: checks active MCP runs
    /// (`.seamlock/mcp/<run_id>/<inner>`), CLI runs (`.seamlock/runs/<run_id>`),
    /// and the repo's ambient daemon dir (`~/.seamlock/daemons/<repo_key>`),
    /// preferring whichever has the newest non-empty `events.jsonl`.
    fn resolve_watch_dir(&self) -> Option<PathBuf> {
        let mut candidates: Vec<PathBuf> = Vec::new();
        let mcp_root = self.cwd.join(".seamlock/mcp");
        if let Ok(rd) = std::fs::read_dir(&mcp_root) {
            for run_entry in rd.flatten() {
                let rp = run_entry.path();
                if rp.join("events.jsonl").is_file() {
                    candidates.push(rp);
                } else if let Ok(inner_rd) = std::fs::read_dir(&rp) {
                    for inner in inner_rd.flatten() {
                        let ip = inner.path();
                        if ip.join("events.jsonl").is_file() {
                            candidates.push(ip);
                        }
                    }
                }
            }
        }
        let runs_root = self.cwd.join(".seamlock/runs");
        if let Ok(rd) = std::fs::read_dir(&runs_root) {
            for entry in rd.flatten() {
                let p = entry.path();
                if p.join("events.jsonl").is_file() {
                    candidates.push(p);
                }
            }
        }
        let ambient_dir = self.snap.repo_key.as_deref().and_then(|k| ambient::daemon_dir(k).ok());
        if let Some(ref ad) = ambient_dir
            && ad.join("events.jsonl").is_file()
        {
            candidates.push(ad.clone());
        }

        let ambient_ref = ambient_dir.clone();
        let score = |dir: &Path| -> (bool, bool, SystemTime) {
            let ev = dir.join("events.jsonl");
            let meta = std::fs::metadata(&ev).ok();
            let non_empty = meta.as_ref().is_some_and(|m| m.len() > 0);
            let ev_t = meta.and_then(|m| m.modified().ok()).unwrap_or(UNIX_EPOCH);
            let is_ambient = ambient_ref.as_deref() == Some(dir);
            let is_active_run = !is_ambient
                && !dir.join("report.md").exists()
                && std::fs::metadata(dir.join("heartbeat"))
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| SystemTime::now().duration_since(t).ok())
                    .is_some_and(|age| age.as_secs() <= 30);
            (is_active_run, non_empty, ev_t)
        };

        candidates
            .into_iter()
            .max_by_key(|d| score(d))
            .or(ambient_dir)
            .or_else(|| runs_root.exists().then_some(runs_root))
    }

    fn refresh_watch(&mut self) {
        if let Some(best) = self.resolve_watch_dir() {
            self.watch_dir = Some(best);
        }
        let Some(dir) = self.watch_dir.clone() else {
            return;
        };
        if let Ok(newest) = crate::watch::resolve(&dir)
            && self.watch_follower.as_ref().is_none_or(|f| f.run != newest)
        {
            self.watch_follower = Some(crate::watch::Follower::new(newest));
        }
        if let Some(f) = self.watch_follower.as_mut() {
            let _ = f.refresh();
        }
        self.last_watch_poll = Instant::now();
    }

    fn trigger_watch(&mut self) {
        if let Some(dir) = self.resolve_watch_dir() {
            self.watch_dir = Some(dir);
            self.watch_follower = None;
            self.view = View::Watch;
            self.selected = 0;
            self.refresh_watch();
        } else {
            self.push_log(
                false,
                "This folder doesn't use git: `/history` saves versions of it without git, `/repos` lists other projects.",
            );
        }
    }

    fn trigger_watch_web(&mut self) {
        if let Some(dir) = self.resolve_watch_dir() {
            self.pending_external = Some(ExternalAction::WatchWeb(dir));
        } else {
            self.push_log(
                false,
                "This folder doesn't use git: `/history` saves versions of it without git, `/repos` lists other projects.",
            );
        }
    }

    fn execute_command(&mut self, raw: &str) {
        let cmd = raw.trim();
        if cmd.is_empty() {
            return;
        }
        let cleaned = cmd.trim_start_matches('/');
        let parts: Vec<&str> = cleaned.split_whitespace().collect();
        let head = parts.first().copied().unwrap_or("");
        match head {
            "q" | "quit" | "exit" => self.quit = true,
            "home" | "back" => {
                self.view = View::Home;
                self.selected = 0;
            }
            "repos" | "repo" => self.open_repos_view(),
            "open" | "launch" => {
                if let Some(arg) = parts.get(1) {
                    match arg.parse::<setup::ClientTarget>() {
                        Ok(setup::ClientTarget::All) => {
                            if self.snap.repo_name.is_none() {
                                self.open_repos_view();
                            } else {
                                self.view = View::Launch;
                                self.selected = 0;
                            }
                        }
                        Ok(target) => self.launch_or_setup_agent(target),
                        Err(e) => self.push_log(false, e.to_string()),
                    }
                } else if self.snap.repo_name.is_none() {
                    self.open_repos_view();
                } else {
                    self.view = View::Launch;
                    self.selected = 0;
                }
            }
            "pair" => {
                if self.snap.repo_name.is_none() {
                    self.push_log(false, "Pick a repository first (/repos) before pairing agents.");
                    self.open_repos_view();
                } else if parts.len() <= 1 {
                    self.view = View::Pair;
                    self.selected = 0;
                } else {
                    let mut mode = PairMode::IsolatedWorktrees;
                    let mut no_launch = false;
                    let mut agents = Vec::new();
                    let mut bad: Option<String> = None;
                    for arg in parts.iter().skip(1) {
                        match *arg {
                            "--shared" | "shared" => mode = PairMode::SharedDirectory,
                            "--isolated" | "isolated" => mode = PairMode::IsolatedWorktrees,
                            "--no-launch" => no_launch = true,
                            other => match other.parse::<setup::ClientTarget>() {
                                Ok(t) if t != setup::ClientTarget::All => agents.push(t),
                                _ => {
                                    bad = Some((*other).to_owned());
                                    break;
                                }
                            },
                        }
                    }
                    if let Some(b) = bad {
                        self.push_log(
                            false,
                            format!(
                                "Unknown agent/flag `{b}`. Example: `/pair claude opencode cursor [--shared] [--no-launch]`"
                            ),
                        );
                    } else if agents.is_empty() {
                        self.view = View::Pair;
                        self.selected = 0;
                    } else {
                        let opts = PairOptions {
                            mode,
                            no_launch,
                            prefix: None,
                        };
                        match pair_local_agents_with_options(&self.cwd, &self.exe, &agents, &opts) {
                            Ok(lines) => {
                                for l in lines {
                                    self.push_log(true, l);
                                }
                                self.snap = LiveSnap::poll(&self.cwd);
                                self.last_poll = Instant::now();
                            }
                            Err(e) => self.push_log(false, format!("Pair failed: {e}")),
                        }
                    }
                }
            }
            "pairs" => self.open_pairs_view(),
            "unpair" => {
                if self.snap.repo_name.is_none() {
                    self.push_log(false, "Pick a repository first (/repos) before unpairing.");
                } else {
                    let force = parts.iter().any(|p| *p == "--force" || *p == "-f");
                    let keep_branch = parts.contains(&"--keep-branch");
                    let all = parts.contains(&"--all");
                    let target = parts.iter().skip(1).copied().find(|p| !p.starts_with('-'));
                    if all {
                        match ambient::list_pair_worktrees(&self.cwd) {
                            Ok(list) if list.is_empty() => self.push_log(true, "No paired worktrees to unpair."),
                            Ok(list) => {
                                for p in list {
                                    match ambient::unpair_worktree(&self.cwd, &p.slot, force, keep_branch) {
                                        Ok(msg) => self.push_log(true, msg),
                                        Err(e) => self.push_log(false, format!("Skipped `{}`: {e}", p.slot)),
                                    }
                                }
                            }
                            Err(e) => self.push_log(false, format!("Unpair failed: {e}")),
                        }
                    } else if let Some(name) = target {
                        match ambient::unpair_worktree(&self.cwd, name, force, keep_branch) {
                            Ok(msg) => self.push_log(true, msg),
                            Err(e) => self.push_log(false, format!("Unpair failed: {e}")),
                        }
                    } else {
                        self.open_pairs_view();
                    }
                    if self.view == View::Pairs {
                        self.refresh_pairs();
                    }
                }
            }
            "editors" => {
                self.view = View::Editors;
                self.selected = 0;
            }
            "setup" => {
                let explicit_swarm = parts.contains(&"--swarm-rule");
                let target_arg = parts.iter().skip(1).find(|p| !p.starts_with("--")).copied();
                let target = match target_arg {
                    Some(arg) => match arg.parse::<setup::ClientTarget>() {
                        Ok(t) => t,
                        Err(e) => {
                            self.push_log(false, e.to_string());
                            return;
                        }
                    },
                    None => setup::ClientTarget::All,
                };
                if explicit_swarm {
                    self.run_setup_client(target, true);
                } else {
                    self.begin_setup_client(target);
                }
            }
            "undo" | "save" | "history" | "apply" => {
                self.pending_external = Some(ExternalAction::Own {
                    args: parts.into_iter().map(str::to_owned).collect(),
                    dir: self.cwd.clone(),
                });
            }
            "up" | "start" => {
                if self.snap.daemon.is_some() {
                    self.push_log(true, "Ambient daemon is already running.");
                } else {
                    self.toggle_daemon();
                }
            }
            "down" | "stop" => {
                if self.snap.daemon.is_none() {
                    self.push_log(true, "Ambient daemon is already stopped.");
                } else {
                    self.toggle_daemon();
                }
            }
            "watch" => {
                if parts.get(1).copied() == Some("web") {
                    self.trigger_watch_web();
                } else {
                    self.trigger_watch();
                }
            }
            "daemon" => match parts.get(1).copied() {
                Some("start") => {
                    if self.snap.daemon.is_some() {
                        self.push_log(true, "Ambient daemon is already running.");
                    } else {
                        self.toggle_daemon();
                    }
                }
                Some("stop") => {
                    if self.snap.daemon.is_none() {
                        self.push_log(true, "Ambient daemon is already stopped.");
                    } else {
                        self.toggle_daemon();
                    }
                }
                Some("status") | None => {
                    self.snap = LiveSnap::poll(&self.cwd);
                    if let Some(d) = &self.snap.daemon {
                        self.push_log(
                            true,
                            format!(
                                "Daemon running at {} (pid {}, {} active session(s)).",
                                d.addr, d.pid, self.snap.sessions
                            ),
                        );
                    } else {
                        self.push_log(true, "Ambient daemon is stopped. Run `/up` to launch.");
                    }
                }
                Some(other) => self.push_log(
                    false,
                    format!("Unknown daemon subcommand `{other}` (start|stop|status)."),
                ),
            },
            "status" | "refresh" => {
                self.snap = LiveSnap::poll(&self.cwd);
                self.last_poll = Instant::now();
                self.push_log(true, "Refreshed live repository, daemon, and editor status.");
            }
            "update" | "upgrade" => {
                self.pending_external = Some(ExternalAction::Update);
            }
            "help" => {
                self.view = View::Help;
                self.selected = 0;
            }
            "login" => {
                let mut fwd = vec!["login".to_owned()];
                fwd.extend(parts.into_iter().skip(1).map(str::to_owned));
                self.pending_external = Some(ExternalAction::Teams {
                    args: fwd,
                    dir: self.cwd.clone(),
                });
            }
            "team" | "teams" | "init" | "join" | "invite" | "members" | "who" | "teammates" | "say" | "kick"
            | "spawn" | "swarm" | "agents" | "prune" | "handoff" | "takeover" | "integrate" | "sync" | "negotiate"
            | "ack" | "work" | "leave" | "delete" | "list" | "whoami" | "logout" | "doctor" | "p2p"
                if crate::plugin::is_teams_active() =>
            {
                let rest: Vec<String> = parts.into_iter().skip(1).map(str::to_owned).collect();
                let fwd: Vec<String> = if matches!(head, "team" | "teams") {
                    if rest.is_empty() { vec!["status".into()] } else { rest }
                } else {
                    let mut v = vec![head.to_owned()];
                    v.extend(rest);
                    v
                };
                let first = fwd.first().map(String::as_str).unwrap_or("");
                let interactive = matches!(first, "up" | "login" | "p2p")
                    || (first == "watch" && !fwd.iter().any(|a| a == "--web" || a == "--once"))
                    || (first == "delete" && !fwd.iter().any(|a| a == "--yes" || a == "-y"));
                if interactive {
                    self.pending_external = Some(ExternalAction::Teams {
                        args: fwd,
                        dir: self.cwd.clone(),
                    });
                } else {
                    match crate::plugin::run_teams_capture(&self.cwd, &fwd) {
                        Ok((ok, out)) => {
                            if out.is_empty() {
                                self.push_log(ok, format!("/{cmd} completed."));
                            } else {
                                for line in out.lines().take(16) {
                                    if !line.trim().is_empty() {
                                        self.push_log(ok, line.to_owned());
                                    }
                                }
                            }
                        }
                        Err(e) => self.push_log(false, format!("/{cmd} failed: {e}")),
                    }
                }
            }
            other => {
                self.push_log(
                    false,
                    format!("Unknown command `/{other}`. Try /up, /down, /watch, /setup, /editors, /status, /update, /help, /quit."),
                );
            }
        }
    }

    fn handle_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c' | 'd')) {
            self.quit = true;
            return;
        }
        let slash_matches = matching_slash_commands(&self.input);
        let in_slash = self.input.starts_with('/') && !slash_matches.is_empty();
        match key.code {
            KeyCode::Up => {
                if in_slash {
                    let len = slash_matches.len();
                    self.slash_selected = if self.slash_selected == 0 {
                        len - 1
                    } else {
                        self.slash_selected - 1
                    };
                } else {
                    let len = self.current_list_len();
                    if len > 0 {
                        self.selected = if self.selected == 0 { len - 1 } else { self.selected - 1 };
                    }
                }
            }
            KeyCode::Down => {
                if in_slash {
                    self.slash_selected = (self.slash_selected + 1) % slash_matches.len();
                } else {
                    let len = self.current_list_len();
                    if len > 0 {
                        self.selected = (self.selected + 1) % len;
                    }
                }
            }
            KeyCode::Left if self.input.is_empty() && self.view == View::Pair => {
                self.pair_adjust_or_activate(-1);
            }
            KeyCode::Right if self.input.is_empty() && self.view == View::Pair => {
                self.pair_adjust_or_activate(1);
            }
            KeyCode::Tab => {
                if in_slash {
                    let idx = self.slash_selected.min(slash_matches.len() - 1);
                    self.input = slash_matches[idx].0.to_owned();
                    self.slash_selected = 0;
                }
            }
            KeyCode::Esc => {
                if !self.input.is_empty() {
                    self.input.clear();
                    self.slash_selected = 0;
                } else if self.view == View::SetupPrompt {
                    self.cancel_setup_prompt();
                } else if self.view != View::Home {
                    self.view = View::Home;
                    self.selected = 0;
                }
            }
            KeyCode::Enter => {
                if !self.input.trim().is_empty() {
                    let cmd = if in_slash && !SLASH_COMMANDS.iter().any(|(c, _)| *c == self.input.trim()) {
                        let idx = self.slash_selected.min(slash_matches.len() - 1);
                        self.input.clear();
                        self.slash_selected = 0;
                        slash_matches[idx].0.to_owned()
                    } else {
                        self.slash_selected = 0;
                        std::mem::take(&mut self.input)
                    };
                    self.execute_command(&cmd);
                } else {
                    self.execute_selected();
                }
            }
            KeyCode::Backspace => {
                self.input.pop();
                self.slash_selected = 0;
            }
            KeyCode::Char(c) => {
                if self.input.is_empty() {
                    match c {
                        'q' => {
                            self.quit = true;
                            return;
                        }
                        '+' | '=' if self.view == View::Pair => {
                            self.pair_adjust_or_activate(1);
                            return;
                        }
                        '-' | '_' if self.view == View::Pair => {
                            self.pair_adjust_or_activate(-1);
                            return;
                        }
                        'u' if self.view == View::Pairs => {
                            self.unpair_selected(false);
                            return;
                        }
                        'F' if self.view == View::Pairs => {
                            self.unpair_selected(true);
                            return;
                        }
                        'y' | 'Y' if self.view == View::SetupPrompt => {
                            self.complete_setup_prompt(true);
                            return;
                        }
                        'n' | 'N' if self.view == View::SetupPrompt => {
                            self.complete_setup_prompt(false);
                            return;
                        }
                        'r' if self.view == View::Pairs => {
                            self.refresh_pairs();
                            self.push_log(true, "Refreshed paired worktrees.");
                            return;
                        }
                        'j' => {
                            let len = self.current_list_len();
                            if len > 0 {
                                self.selected = (self.selected + 1) % len;
                            }
                            return;
                        }
                        'k' => {
                            let len = self.current_list_len();
                            if len > 0 {
                                self.selected = if self.selected == 0 { len - 1 } else { self.selected - 1 };
                            }
                            return;
                        }
                        _ => {}
                    }
                }
                self.input.push(c);
                self.slash_selected = 0;
            }
            _ => {}
        }
    }

    fn render(&self) -> Result<()> {
        let mut out = Vec::<u8>::new();
        let (cols, rows) = terminal::size().unwrap_or((100, 30));
        // Scale dynamically with the full terminal width across macOS, Linux, and Windows.
        let width = (cols as usize).saturating_sub(4).max(24);
        let rule = "─".repeat(width);
        let spin = SPINNER[self.tick % SPINNER.len()];

        // Header bar (seamlock.io cobalt + native high-contrast foreground)
        queue!(
            out,
            SetForegroundColor(C_COBALT),
            SetAttribute(Attribute::Bold),
            crossterm::style::Print("  ▌┆▐ "),
            SetForegroundColor(C_TEXT),
            crossterm::style::Print("SEAMLOCK"),
            SetAttribute(Attribute::Reset),
            SetForegroundColor(C_MUTE),
            crossterm::style::Print(format!("  v{CURRENT_VERSION}  ·  https://seamlock.io")),
        )?;
        if let Some(badge) = crate::plugin::signed_in_badge() {
            queue!(
                out,
                SetForegroundColor(C_GREEN),
                SetAttribute(Attribute::Bold),
                crossterm::style::Print(format!("   ● {badge}")),
                SetAttribute(Attribute::Reset),
            )?;
        }
        if let Some(ref latest) = self.snap.newer {
            queue!(
                out,
                SetForegroundColor(C_GREEN),
                SetAttribute(Attribute::Bold),
                crossterm::style::Print(format!("   ↑ v{latest} available (/update)")),
                SetAttribute(Attribute::Reset),
            )?;
        }
        queue!(out, crossterm::style::Print("\r\n"))?;

        // Divider
        queue!(
            out,
            SetForegroundColor(C_BORDER),
            crossterm::style::Print(format!("  {rule}\r\n")),
            ResetColor,
        )?;

        // Live status strip
        let repo_str = match (&self.snap.repo_name, &self.snap.branch) {
            // The branch means nothing to someone who doesn't use git.
            (Some(r), Some(b)) if self.snap.history == Keeper::Yours => format!("{r} ({b})"),
            (Some(r), _) => r.clone(),
            _ => self
                .cwd
                .file_name()
                .map_or_else(|| "none".into(), |n| n.to_string_lossy().into_owned()),
        };
        queue!(
            out,
            SetForegroundColor(C_MUTE),
            crossterm::style::Print("  repo    "),
            SetForegroundColor(C_TEXT),
            crossterm::style::Print(format!("{repo_str}   ")),
            SetForegroundColor(C_MUTE),
            crossterm::style::Print("daemon  "),
        )?;
        if let Some(ref d) = self.snap.daemon {
            queue!(
                out,
                SetForegroundColor(C_GREEN),
                crossterm::style::Print(format!("{spin} running")),
                SetForegroundColor(C_MUTE),
                crossterm::style::Print(format!(" ({} · {} sessions)\r\n", d.addr, self.snap.sessions)),
            )?;
        } else {
            queue!(
                out,
                SetForegroundColor(C_MUTE),
                crossterm::style::Print("○ stopped\r\n"),
            )?;
        }

        // Who saves versions of this project, and since when.
        let auto = if self.snap.daemon.is_some() {
            "/undo takes the latest change back"
        } else {
            "/up saves while you edit"
        };
        let (color, line) = match &self.snap.history {
            Keeper::Nobody => (
                C_MUTE,
                "\u{25cb} off (/history turns it on, so you can undo)".to_owned(),
            ),
            Keeper::Yours => (C_TEXT, "your own git; Seamlock adds only its own branches".to_owned()),
            Keeper::Seamlock { saves, last } => (
                C_GREEN,
                format!(
                    "\u{2713} {saves} version{}, last {last} \u{b7} {auto}",
                    if *saves == 1 { "" } else { "s" }
                ),
            ),
        };
        queue!(
            out,
            SetForegroundColor(C_MUTE),
            crossterm::style::Print("  history "),
            SetForegroundColor(color),
            crossterm::style::Print(format!("{line}\r\n")),
        )?;

        // Connected editors pill strip
        queue!(out, SetForegroundColor(C_MUTE), crossterm::style::Print("  editors "),)?;
        let mut shown = 0usize;
        for ed in &self.snap.editors {
            if !ed.detected && !ed.configured {
                continue;
            }
            if shown > 0 {
                queue!(out, SetForegroundColor(C_BORDER), crossterm::style::Print(" · "))?;
            }
            if ed.configured {
                queue!(
                    out,
                    SetForegroundColor(C_GREEN),
                    crossterm::style::Print(format!("✓ {}", ed.name)),
                )?;
            } else {
                queue!(
                    out,
                    SetForegroundColor(C_COBALT),
                    crossterm::style::Print(format!("○ {}", ed.name)),
                )?;
            }
            shown += 1;
        }
        if shown == 0 {
            queue!(
                out,
                SetForegroundColor(C_MUTE),
                crossterm::style::Print("none detected yet (press Enter to configure)"),
            )?;
        }
        queue!(
            out,
            ResetColor,
            crossterm::style::Print("\r\n"),
            SetForegroundColor(C_BORDER),
            crossterm::style::Print(format!("  {rule}\r\n\r\n")),
            ResetColor,
        )?;

        // Main interactive view
        match self.view {
            View::Home => {
                let items = self.home_items();
                let total_items = items.len();
                let max_rows = (rows as usize).saturating_sub(18).max(5);
                let start = if self.selected >= max_rows {
                    self.selected + 1 - max_rows
                } else {
                    0
                };
                let end = (start + max_rows).min(total_items);
                let scroll_hint = if total_items > max_rows {
                    format!(
                        "(↑/↓ scroll {}-{} of {} · Enter run · / for commands · q quit)\r\n\r\n",
                        start + 1,
                        end,
                        total_items
                    )
                } else {
                    "(↑/↓ move · Enter run · / for commands · q quit)\r\n\r\n".to_owned()
                };
                queue!(
                    out,
                    SetForegroundColor(C_COBALT),
                    SetAttribute(Attribute::Bold),
                    crossterm::style::Print("  ACTIONS  "),
                    SetAttribute(Attribute::Reset),
                    SetForegroundColor(C_MUTE),
                    crossterm::style::Print(scroll_hint),
                )?;
                let list_focused = self.input.is_empty();
                let desc_max = width.saturating_sub(34).max(12);
                for (i, (title, desc)) in items.into_iter().enumerate().skip(start).take(max_rows) {
                    let active = list_focused && i == self.selected;
                    let d = fit_str(&desc, desc_max);
                    if active {
                        let pad = width.saturating_sub(32 + d.chars().count());
                        queue!(
                            out,
                            crossterm::style::Print("  "),
                            SetBackgroundColor(C_ROW_BG),
                            SetForegroundColor(C_PERIWINKLE),
                            SetAttribute(Attribute::Bold),
                            crossterm::style::Print(format!("❯ {title:<28}")),
                            SetAttribute(Attribute::Reset),
                            SetBackgroundColor(C_ROW_BG),
                            SetForegroundColor(C_ON_DARK),
                            crossterm::style::Print(format!("  {d}{}", " ".repeat(pad))),
                            ResetColor,
                            crossterm::style::Print("\r\n"),
                        )?;
                    } else {
                        queue!(
                            out,
                            SetForegroundColor(C_TEXT),
                            crossterm::style::Print(format!("    {title:<28}")),
                            SetForegroundColor(C_MUTE),
                            crossterm::style::Print(format!("  {d}\r\n")),
                        )?;
                    }
                }
            }
            View::Repos => {
                queue!(
                    out,
                    SetForegroundColor(C_COBALT),
                    SetAttribute(Attribute::Bold),
                    crossterm::style::Print("  REPOSITORIES  "),
                    SetAttribute(Attribute::Reset),
                    SetForegroundColor(C_MUTE),
                    crossterm::style::Print(
                        "(↑/↓ select · Enter open repo (Live Watch or agent) · Esc to go back)\r\n\r\n"
                    ),
                )?;
                let list_focused = self.input.is_empty();
                if self.repos.is_empty() {
                    queue!(
                        out,
                        SetForegroundColor(C_MUTE),
                        crossterm::style::Print(
                            "    No git repositories found. cd into a repo folder and re-run `seamlock`.\r\n"
                        ),
                    )?;
                } else {
                    let max_rows = (rows as usize).saturating_sub(18).max(5);
                    let start = if self.selected >= max_rows {
                        self.selected + 1 - max_rows
                    } else {
                        0
                    };
                    let path_max = width.saturating_sub(36).max(12);
                    for (i, repo) in self.repos.iter().enumerate().skip(start).take(max_rows) {
                        let active = list_focused && i == self.selected;
                        let (dot, dot_c) = if repo.working_agents > 0 {
                            ("✦", C_GREEN)
                        } else if repo.running {
                            ("●", C_GREEN)
                        } else {
                            ("○", C_MUTE)
                        };
                        let badge = if repo.working_agents > 0 {
                            format!("[{} working] ", repo.working_agents)
                        } else if repo.running {
                            "[up] ".to_owned()
                        } else {
                            String::new()
                        };
                        let br = repo.branch.as_deref().map(|b| format!("({b}) ")).unwrap_or_default();
                        let rest_max = path_max.saturating_sub(badge.chars().count()).max(6);
                        let meta = fit_str(&format!("{br}{}", repo.display_path), rest_max);
                        let name_s = fit_str(&repo.name, 24);
                        if active {
                            let pad = width.saturating_sub(32 + badge.chars().count() + meta.chars().count());
                            queue!(
                                out,
                                crossterm::style::Print("  "),
                                SetBackgroundColor(C_ROW_BG),
                                SetForegroundColor(C_PERIWINKLE),
                                SetAttribute(Attribute::Bold),
                                crossterm::style::Print("❯ "),
                                SetForegroundColor(dot_c),
                                crossterm::style::Print(format!("{dot} ")),
                                SetForegroundColor(C_ON_DARK),
                                crossterm::style::Print(format!("{name_s:<24}")),
                                SetAttribute(Attribute::Reset),
                                SetBackgroundColor(C_ROW_BG),
                                SetForegroundColor(if repo.working_agents > 0 { C_GREEN } else { C_PERIWINKLE }),
                                SetAttribute(if repo.working_agents > 0 {
                                    Attribute::Bold
                                } else {
                                    Attribute::Reset
                                }),
                                crossterm::style::Print(format!("  {badge}")),
                                SetAttribute(Attribute::Reset),
                                SetBackgroundColor(C_ROW_BG),
                                SetForegroundColor(C_PERIWINKLE),
                                crossterm::style::Print(format!("{meta}{}", " ".repeat(pad))),
                                ResetColor,
                                crossterm::style::Print("\r\n"),
                            )?;
                        } else {
                            queue!(
                                out,
                                crossterm::style::Print("    "),
                                SetForegroundColor(dot_c),
                                crossterm::style::Print(format!("{dot} ")),
                                SetForegroundColor(C_TEXT),
                                crossterm::style::Print(format!("{name_s:<24}")),
                                SetForegroundColor(if repo.working_agents > 0 { C_GREEN } else { C_MUTE }),
                                SetAttribute(if repo.working_agents > 0 {
                                    Attribute::Bold
                                } else {
                                    Attribute::Reset
                                }),
                                crossterm::style::Print(format!("  {badge}")),
                                SetAttribute(Attribute::Reset),
                                SetForegroundColor(C_MUTE),
                                crossterm::style::Print(format!("{meta}\r\n")),
                            )?;
                        }
                    }
                }
            }
            View::Launch => {
                let repo = self.snap.repo_name.as_deref().unwrap_or("this repo");
                queue!(
                    out,
                    SetForegroundColor(C_COBALT),
                    SetAttribute(Attribute::Bold),
                    crossterm::style::Print(format!("  OPEN {repo}  ")),
                    SetAttribute(Attribute::Reset),
                    SetForegroundColor(C_MUTE),
                    crossterm::style::Print(
                        "(↑/↓ select · Enter open Live Watch, switch repo, or launch agent · Esc to go back)\r\n\r\n"
                    ),
                )?;
                let list_focused = self.input.is_empty();
                let detail_max = width.saturating_sub(28).max(12);
                let render_launch_row = |out: &mut Vec<u8>,
                                         active: bool,
                                         badge: &str,
                                         col: Color,
                                         label: &str,
                                         detail: &str|
                 -> io::Result<()> {
                    let d = fit_str(detail, detail_max);
                    if active {
                        let pad = width.saturating_sub(26 + d.chars().count());
                        queue!(
                            out,
                            crossterm::style::Print("  "),
                            SetBackgroundColor(C_ROW_BG),
                            SetForegroundColor(C_PERIWINKLE),
                            SetAttribute(Attribute::Bold),
                            crossterm::style::Print("❯ "),
                            SetForegroundColor(col),
                            crossterm::style::Print(format!("{badge} ")),
                            SetForegroundColor(C_ON_DARK),
                            crossterm::style::Print(format!("{label:<20}")),
                            SetAttribute(Attribute::Reset),
                            SetBackgroundColor(C_ROW_BG),
                            SetForegroundColor(C_PERIWINKLE),
                            crossterm::style::Print(format!("  {d}{}", " ".repeat(pad))),
                            ResetColor,
                            crossterm::style::Print("\r\n"),
                        )
                    } else {
                        queue!(
                            out,
                            crossterm::style::Print("    "),
                            SetForegroundColor(col),
                            crossterm::style::Print(format!("{badge} ")),
                            SetForegroundColor(C_TEXT),
                            crossterm::style::Print(format!("{label:<20}")),
                            SetForegroundColor(C_MUTE),
                            crossterm::style::Print(format!("  {d}\r\n")),
                        )
                    }
                };
                let watch_detail = if self.snap.sessions > 0 {
                    format!(
                        "{} active · watch live coordination in {repo} (/watch)",
                        self.snap.sessions
                    )
                } else {
                    format!("watch live agent coordination in {repo} (/watch)")
                };
                render_launch_row(
                    &mut out,
                    list_focused && self.selected == 0,
                    "▶",
                    C_COBALT,
                    "Live Watch",
                    &watch_detail,
                )?;
                render_launch_row(
                    &mut out,
                    list_focused && self.selected == 1,
                    "↳",
                    C_MUTE,
                    "Open in Seamlock",
                    &format!("switch to {repo} without launching an agent"),
                )?;
                for (i, ed) in self.sorted_launch_editors().into_iter().enumerate() {
                    let active = list_focused && (i + 2) == self.selected;
                    let (badge, col, status_txt) = if ed.configured {
                        ("✓", C_GREEN, format!("set up · open in {repo}"))
                    } else if ed.detected {
                        ("○", C_COBALT, format!("not set up · Enter to setup & open in {repo}"))
                    } else {
                        ("·", C_MUTE, "not set up · Enter to setup".into())
                    };
                    render_launch_row(&mut out, active, badge, col, ed.name, &status_txt)?;
                }
            }
            View::Pair => {
                let repo = self.snap.repo_name.as_deref().unwrap_or("this repo");
                let picked = self.pair.selected_agents();
                let slots = assign_pair_slots(&picked, None);
                let roster = if slots.is_empty() {
                    "none yet (select agents below)".to_owned()
                } else {
                    slots.iter().map(|(_, s)| s.as_str()).collect::<Vec<_>>().join(", ")
                };
                queue!(
                    out,
                    SetForegroundColor(C_COBALT),
                    SetAttribute(Attribute::Bold),
                    crossterm::style::Print(format!("  PAIR AGENTS IN {repo}  ")),
                    SetAttribute(Attribute::Reset),
                    SetForegroundColor(C_MUTE),
                    crossterm::style::Print("(↑/↓ move · Enter/→/+ add or toggle · ←/- remove · Esc back)\r\n"),
                    SetForegroundColor(C_MUTE),
                    crossterm::style::Print("  roster  "),
                    SetForegroundColor(if slots.is_empty() { C_MUTE } else { C_GREEN }),
                    crossterm::style::Print(format!("{}\r\n\r\n", fit_str(&roster, width.saturating_sub(12)))),
                )?;

                let mut pair_rows: Vec<(String, Color, String, String)> = Vec::new();
                pair_rows.push((
                    "▶".into(),
                    if slots.is_empty() { C_MUTE } else { C_GREEN },
                    format!(
                        "Launch ({} agent{})",
                        slots.len(),
                        if slots.len() == 1 { "" } else { "s" }
                    ),
                    if slots.is_empty() {
                        "add at least one agent below first".into()
                    } else {
                        format!(
                            "{} · {}",
                            match self.pair.mode {
                                PairMode::IsolatedWorktrees => "isolated worktrees",
                                PairMode::SharedDirectory => "shared folder",
                            },
                            if self.pair.open_watch {
                                "then Live Watch"
                            } else {
                                "stay in hub"
                            }
                        )
                    },
                ));
                pair_rows.push((
                    "⚙".into(),
                    C_COBALT,
                    "Workspace mode".into(),
                    self.pair.mode.label().into(),
                ));
                pair_rows.push((
                    "⚙".into(),
                    C_COBALT,
                    "Auto-launch windows".into(),
                    if self.pair.auto_launch {
                        "On · open each agent in its own terminal/editor".into()
                    } else {
                        "Off · create worktrees & start daemon only".into()
                    },
                ));
                pair_rows.push((
                    "⚙".into(),
                    C_COBALT,
                    "Open Live Watch".into(),
                    if self.pair.open_watch {
                        "On · jump straight into Live Watch after launch".into()
                    } else {
                        "Off · return to main menu after launch".into()
                    },
                ));
                for ed in self.sorted_launch_editors() {
                    let n = self.pair.count_for(ed.target);
                    let badge = format!("[{n}]");
                    let col = if n > 0 { C_GREEN } else { C_MUTE };
                    let detail = if n > 0 {
                        format!(
                            "{n} instance{} selected · ←/- remove · →/+ add more",
                            if n == 1 { "" } else { "s" }
                        )
                    } else if ed.configured {
                        "set up · Enter or + to add to pair".into()
                    } else {
                        "not set up yet · auto-setup on launch · Enter or + to add".into()
                    };
                    pair_rows.push((badge, col, ed.name.to_owned(), detail));
                }

                let list_focused = self.input.is_empty();
                let max_rows = (rows as usize).saturating_sub(19).max(5);
                let start = if self.selected >= max_rows {
                    self.selected + 1 - max_rows
                } else {
                    0
                };
                let detail_max = width.saturating_sub(30).max(12);
                for (i, (badge, col, label, detail)) in pair_rows.into_iter().enumerate().skip(start).take(max_rows) {
                    let active = list_focused && i == self.selected;
                    let d = fit_str(&detail, detail_max);
                    if active {
                        let pad = width.saturating_sub(28 + d.chars().count());
                        queue!(
                            out,
                            crossterm::style::Print("  "),
                            SetBackgroundColor(C_ROW_BG),
                            SetForegroundColor(C_PERIWINKLE),
                            SetAttribute(Attribute::Bold),
                            crossterm::style::Print("❯ "),
                            SetForegroundColor(col),
                            crossterm::style::Print(format!("{badge:<3} ")),
                            SetForegroundColor(C_ON_DARK),
                            crossterm::style::Print(format!("{label:<20}")),
                            SetAttribute(Attribute::Reset),
                            SetBackgroundColor(C_ROW_BG),
                            SetForegroundColor(C_PERIWINKLE),
                            crossterm::style::Print(format!("  {d}{}", " ".repeat(pad))),
                            ResetColor,
                            crossterm::style::Print("\r\n"),
                        )?;
                    } else {
                        queue!(
                            out,
                            crossterm::style::Print("    "),
                            SetForegroundColor(col),
                            crossterm::style::Print(format!("{badge:<3} ")),
                            SetForegroundColor(C_TEXT),
                            crossterm::style::Print(format!("{label:<20}")),
                            SetForegroundColor(C_MUTE),
                            crossterm::style::Print(format!("  {d}\r\n")),
                        )?;
                    }
                }
            }
            View::Pairs => {
                let repo = self.snap.repo_name.as_deref().unwrap_or("this repo");
                queue!(
                    out,
                    SetForegroundColor(C_COBALT),
                    SetAttribute(Attribute::Bold),
                    crossterm::style::Print("  PAIRED WORKTREES  "),
                    SetAttribute(Attribute::Reset),
                    SetForegroundColor(C_MUTE),
                    crossterm::style::Print(format!(
                        "({repo} · u/Enter safe unpair · F force unpair · r refresh · Esc back)\r\n\r\n"
                    )),
                )?;
                if self.paired.is_empty() {
                    queue!(
                        out,
                        SetForegroundColor(C_MUTE),
                        crossterm::style::Print(
                            "  No paired worktrees right now — run `/pair claude opencode` to start.\r\n"
                        ),
                    )?;
                } else {
                    let detail_max = width.saturating_sub(27).max(12);
                    for (i, p) in self.paired.iter().enumerate() {
                        let active = self.input.is_empty() && i == self.selected;
                        let (badge, col) = if p.active {
                            ("●", C_GREEN)
                        } else if p.finished {
                            ("✓", C_COBALT)
                        } else {
                            ("○", C_MUTE)
                        };
                        let work = match (p.commits_ahead, p.dirty_files) {
                            (0, 0) => "clean (safe to unpair)".to_owned(),
                            (c, 0) => format!("{c} unmerged commit(s)"),
                            (0, d) => format!("{d} uncommitted file(s) — check if finished"),
                            (c, d) => format!("{c} commit(s) · {d} uncommitted"),
                        };
                        let detail = match &p.intent {
                            Some(intent) => format!("{} · {} · {work} · {intent}", p.state_label(), p.branch),
                            None => format!("{} · {} · {work}", p.state_label(), p.branch),
                        };
                        let d = fit_str(&detail, detail_max);
                        if active {
                            let pad = width.saturating_sub(25 + d.chars().count());
                            queue!(
                                out,
                                crossterm::style::Print("  "),
                                SetBackgroundColor(C_ROW_BG),
                                SetForegroundColor(C_PERIWINKLE),
                                SetAttribute(Attribute::Bold),
                                crossterm::style::Print("❯ "),
                                SetForegroundColor(col),
                                crossterm::style::Print(format!("{badge} ")),
                                SetForegroundColor(C_ON_DARK),
                                crossterm::style::Print(format!("{:<20}", p.slot)),
                                SetAttribute(Attribute::Reset),
                                SetBackgroundColor(C_ROW_BG),
                                SetForegroundColor(C_PERIWINKLE),
                                crossterm::style::Print(format!(" {d}{}", " ".repeat(pad))),
                                ResetColor,
                                crossterm::style::Print("\r\n"),
                            )?;
                        } else {
                            queue!(
                                out,
                                ResetColor,
                                crossterm::style::Print("    "),
                                SetForegroundColor(col),
                                crossterm::style::Print(format!("{badge} ")),
                                SetForegroundColor(C_TEXT),
                                crossterm::style::Print(format!("{:<20}", p.slot)),
                                SetForegroundColor(C_MUTE),
                                crossterm::style::Print(format!("  {d}\r\n")),
                            )?;
                        }
                    }
                }
            }
            View::Editors => {
                queue!(
                    out,
                    SetForegroundColor(C_COBALT),
                    SetAttribute(Attribute::Bold),
                    crossterm::style::Print("  SETUP EDITORS  "),
                    SetAttribute(Attribute::Reset),
                    SetForegroundColor(C_MUTE),
                    crossterm::style::Print("(↑/↓ select · Enter install · press Esc to go back)\r\n\r\n"),
                )?;
                let detail_max = width.saturating_sub(27).max(12);
                let render_row = |out: &mut Vec<u8>,
                                  active: bool,
                                  badge: &str,
                                  badge_c: Color,
                                  name: &str,
                                  detail: &str|
                 -> Result<()> {
                    let d = fit_str(detail, detail_max);
                    if active {
                        let pad = width.saturating_sub(25 + d.chars().count());
                        queue!(
                            out,
                            crossterm::style::Print("  "),
                            SetBackgroundColor(C_ROW_BG),
                            SetForegroundColor(C_PERIWINKLE),
                            SetAttribute(Attribute::Bold),
                            crossterm::style::Print("❯ "),
                            SetForegroundColor(badge_c),
                            crossterm::style::Print(format!("{badge} ")),
                            SetForegroundColor(C_ON_DARK),
                            crossterm::style::Print(format!("{name:<20}")),
                            SetAttribute(Attribute::Reset),
                            SetBackgroundColor(C_ROW_BG),
                            SetForegroundColor(C_PERIWINKLE),
                            crossterm::style::Print(format!(" {d}{}", " ".repeat(pad))),
                            ResetColor,
                            crossterm::style::Print("\r\n"),
                        )?;
                    } else {
                        queue!(
                            out,
                            crossterm::style::Print("    "),
                            SetForegroundColor(badge_c),
                            crossterm::style::Print(format!("{badge} ")),
                            SetForegroundColor(C_TEXT),
                            crossterm::style::Print(format!("{name:<20}")),
                            SetForegroundColor(C_MUTE),
                            crossterm::style::Print(format!(" {d}\r\n")),
                        )?;
                    }
                    Ok(())
                };
                let list_focused = self.input.is_empty();
                render_row(
                    &mut out,
                    list_focused && self.selected == 0,
                    "★",
                    C_COBALT,
                    "All detected",
                    "Configure every installed editor on this machine at once",
                )?;
                for (idx, ed) in self.snap.editors.iter().enumerate() {
                    let (badge, col) = if ed.configured {
                        ("✓", C_GREEN)
                    } else if ed.detected {
                        ("○", C_COBALT)
                    } else {
                        ("·", C_MUTE)
                    };
                    render_row(
                        &mut out,
                        list_focused && self.selected == idx + 1,
                        badge,
                        col,
                        ed.name,
                        ed.detail,
                    )?;
                }
            }
            View::SetupPrompt => {
                let client = self.pending_setup.map(|(c, _)| c).unwrap_or(setup::ClientTarget::All);
                let label = Self::setup_client_label(client);
                let hint = Self::setup_rule_files_hint(client);
                queue!(
                    out,
                    SetForegroundColor(C_COBALT),
                    SetAttribute(Attribute::Bold),
                    crossterm::style::Print(format!("  SETUP · {label}  ")),
                    SetAttribute(Attribute::Reset),
                    SetForegroundColor(C_MUTE),
                    crossterm::style::Print("(↑/↓ choose · Enter confirm · y/n · Esc cancel)\r\n\r\n"),
                    SetForegroundColor(C_TEXT),
                    SetAttribute(Attribute::Bold),
                    crossterm::style::Print("  Do you want to tell your agent to automatically use Seamlock\r\n"),
                    crossterm::style::Print("  when running parallel agents?\r\n"),
                    SetAttribute(Attribute::Reset),
                    SetForegroundColor(C_MUTE),
                    crossterm::style::Print(format!("  Optional: writes a short routing rule to {hint}.\r\n\r\n")),
                )?;
                let detail_max = width.saturating_sub(33).max(12);
                let choices: [(&str, Color, &str, &str); 2] = [
                    (
                        "○",
                        C_MUTE,
                        "No, MCP & hooks only",
                        "Prompt files untouched — ask your agent to use Seamlock manually",
                    ),
                    (
                        "●",
                        C_GREEN,
                        "Yes, auto-use Seamlock",
                        "Automatically use seamlock_run when you ask for parallel agents",
                    ),
                ];
                let list_focused = self.input.is_empty();
                for (idx, (badge, badge_c, title, detail)) in choices.iter().enumerate() {
                    let active = list_focused && self.selected == idx;
                    let d = fit_str(detail, detail_max);
                    if active {
                        let pad = width.saturating_sub(31 + d.chars().count());
                        queue!(
                            out,
                            crossterm::style::Print("  "),
                            SetBackgroundColor(C_ROW_BG),
                            SetForegroundColor(C_PERIWINKLE),
                            SetAttribute(Attribute::Bold),
                            crossterm::style::Print("❯ "),
                            SetForegroundColor(*badge_c),
                            crossterm::style::Print(format!("{badge} ")),
                            SetForegroundColor(C_ON_DARK),
                            crossterm::style::Print(format!("{title:<26}")),
                            SetAttribute(Attribute::Reset),
                            SetBackgroundColor(C_ROW_BG),
                            SetForegroundColor(C_PERIWINKLE),
                            crossterm::style::Print(format!(" {d}{}", " ".repeat(pad))),
                            ResetColor,
                            crossterm::style::Print("\r\n"),
                        )?;
                    } else {
                        queue!(
                            out,
                            crossterm::style::Print("    "),
                            SetForegroundColor(*badge_c),
                            crossterm::style::Print(format!("{badge} ")),
                            SetForegroundColor(C_TEXT),
                            crossterm::style::Print(format!("{title:<26}")),
                            SetForegroundColor(C_MUTE),
                            crossterm::style::Print(format!(" {d}\r\n")),
                        )?;
                    }
                }
            }
            View::Watch => {
                queue!(
                    out,
                    SetForegroundColor(C_COBALT),
                    SetAttribute(Attribute::Bold),
                    crossterm::style::Print("  LIVE WATCH  "),
                    SetAttribute(Attribute::Reset),
                    SetForegroundColor(C_MUTE),
                    crossterm::style::Print("(press Esc to go back · /watch web for browser view)\r\n\r\n"),
                )?;
                let watch_h = (rows as usize).saturating_sub(11).max(8);
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                if let Some(f) = &self.watch_follower {
                    let title = self.snap.repo_name.clone().unwrap_or_else(|| f.title.clone());
                    let frame = crate::watch::render_view(
                        &f.st,
                        &title,
                        &crate::watch::View {
                            width: width.max(40),
                            height: watch_h,
                            color: true,
                            now_ms,
                            tz_offset_s: self.tz_offset_s,
                            tick: self.tick / 2,
                        },
                    );
                    for line in frame.lines().take(watch_h) {
                        queue!(out, ResetColor, crossterm::style::Print(format!("{line}\r\n")))?;
                    }
                } else {
                    let repo = self.snap.repo_name.as_deref().unwrap_or("this repo");
                    let state_msg = if self.snap.daemon.is_some() {
                        format!(
                            "Seamlock is running for {repo} — waiting for Claude Code, OpenCode, or Cursor activity..."
                        )
                    } else {
                        format!(
                            "Seamlock is stopped for {repo} — type /up to start coordination, then open your editor."
                        )
                    };
                    queue!(
                        out,
                        SetForegroundColor(C_MUTE),
                        crossterm::style::Print(format!("    {}\r\n", fit_str(&state_msg, width.saturating_sub(4)))),
                    )?;
                }
            }
            View::Help => {
                queue!(
                    out,
                    SetForegroundColor(C_COBALT),
                    SetAttribute(Attribute::Bold),
                    crossterm::style::Print("  SLASH COMMANDS & CLI REFERENCE  "),
                    SetAttribute(Attribute::Reset),
                    SetForegroundColor(C_MUTE),
                    crossterm::style::Print("(press Esc or Enter to go back)\r\n\r\n"),
                    SetForegroundColor(C_TEXT),
                    crossterm::style::Print(
                        "    /repos            Scan for git repos, pick one, and launch an agent\r\n"
                    ),
                    crossterm::style::Print(
                        "    /open [editor]    Launch an agent/editor in the current repo (auto-setup if needed)\r\n"
                    ),
                    crossterm::style::Print("    /up               Start Seamlock for this repo\r\n"),
                    crossterm::style::Print("    /down             Stop Seamlock for this repo\r\n"),
                    crossterm::style::Print("    /watch            Watch live agent coordination in this terminal\r\n"),
                    crossterm::style::Print("    /watch web        Open Live Watch web dashboard in your browser\r\n"),
                    crossterm::style::Print(
                        "    /setup [editor]   Configure MCP + ambient hooks (claude|opencode|cursor|antigravity|codex|windsurf|gemini|vscode)\r\n"
                    ),
                    crossterm::style::Print("    /editors          Open interactive 8-editor setup picker\r\n"),
                    crossterm::style::Print("    /status           Refresh live status now\r\n"),
                    crossterm::style::Print("    /update           Check for updates and upgrade Seamlock\r\n"),
                    crossterm::style::Print("    /quit             Exit Seamlock hub\r\n\r\n"),
                )?;
                let max_help = rows.saturating_sub(22) as usize;
                for line in self.help_text.lines().take(max_help.max(4)) {
                    queue!(
                        out,
                        SetForegroundColor(C_MUTE),
                        crossterm::style::Print(format!("    {line}\r\n")),
                    )?;
                }
            }
        }

        // Recent activity log (hidden in Live Watch so the watch dashboard gets full terminal height)
        if self.view != View::Watch {
            let log_cap = if rows >= 34 {
                6
            } else if rows >= 26 {
                4
            } else {
                2
            };
            queue!(
                out,
                crossterm::style::Print("\r\n"),
                SetForegroundColor(C_BORDER),
                crossterm::style::Print(format!("  {rule}\r\n")),
            )?;
            for log in self.logs.iter().rev().take(log_cap).rev() {
                let (mark, col) = if log.ok { ("✓", C_GREEN) } else { ("✗", C_RED) };
                let txt = fit_str(&log.text, width.saturating_sub(4));
                queue!(
                    out,
                    SetForegroundColor(col),
                    crossterm::style::Print(format!("  {mark} ")),
                    SetForegroundColor(C_MUTE),
                    crossterm::style::Print(format!("{txt}\r\n")),
                )?;
            }
        }

        // Claude Code-style interactive command prompt bar at bottom
        queue!(
            out,
            SetForegroundColor(C_BORDER),
            crossterm::style::Print(format!("  {rule}\r\n")),
            SetForegroundColor(C_COBALT),
            SetAttribute(Attribute::Bold),
            crossterm::style::Print("  ❯ "),
            SetAttribute(Attribute::Reset),
        )?;
        if self.input.is_empty() {
            let hint = fit_str(
                "Type / for commands (/up, /down, /watch, /setup, /editors, /update, /help) — or ↑/↓ + Enter",
                width.saturating_sub(4),
            );
            queue!(out, SetForegroundColor(C_MUTE), crossterm::style::Print(hint))?;
        } else {
            queue!(
                out,
                SetForegroundColor(C_TEXT),
                crossterm::style::Print(&self.input),
                SetForegroundColor(C_COBALT),
                crossterm::style::Print("▏"),
            )?;
        }
        queue!(out, crossterm::style::Print("\r\n"))?;

        // Live `/` slash-command recommendations dropdown (scrollable, Claude Code style)
        if self.input.starts_with('/') {
            let matches = matching_slash_commands(&self.input);
            if matches.is_empty() {
                queue!(
                    out,
                    SetForegroundColor(C_MUTE),
                    crossterm::style::Print(
                        "    No matching slash command (try /watch, /repos, /up, /down, /open, /pair, /setup, /update — press Esc to go back)\r\n"
                    ),
                )?;
            } else {
                let total = matches.len();
                let active_idx = self.slash_selected.min(total - 1);
                let max_vis = (rows as usize).saturating_sub(19).clamp(5, 10);
                let start = if active_idx >= max_vis {
                    active_idx + 1 - max_vis
                } else {
                    0
                };
                let end = (start + max_vis).min(total);
                let desc_w = width.saturating_sub(26).max(10);
                for (i, (cmd, desc)) in matches.into_iter().enumerate().skip(start).take(max_vis) {
                    let d = fit_str(desc, desc_w);
                    if i == active_idx {
                        let pad = width.saturating_sub(24 + d.chars().count());
                        queue!(
                            out,
                            crossterm::style::Print("  "),
                            SetBackgroundColor(C_ROW_BG),
                            SetForegroundColor(C_PERIWINKLE),
                            SetAttribute(Attribute::Bold),
                            crossterm::style::Print(format!("❯ {cmd:<20}")),
                            SetAttribute(Attribute::Reset),
                            SetBackgroundColor(C_ROW_BG),
                            SetForegroundColor(C_ON_DARK),
                            crossterm::style::Print(format!("  {d}{}", " ".repeat(pad))),
                            ResetColor,
                            crossterm::style::Print("\r\n"),
                        )?;
                    } else {
                        queue!(
                            out,
                            SetForegroundColor(C_COBALT),
                            crossterm::style::Print(format!("    {cmd:<20}")),
                            SetForegroundColor(C_MUTE),
                            crossterm::style::Print(format!("  {d}\r\n")),
                        )?;
                    }
                }
                let footer = if total > max_vis {
                    format!(
                        "    ↑/↓ scroll ({}–{} of {}) · Tab autocomplete · Enter run · Esc back\r\n",
                        start + 1,
                        end,
                        total
                    )
                } else {
                    "    ↑/↓ select · Tab autocomplete · Enter run · press Esc to go back\r\n".to_owned()
                };
                queue!(out, SetForegroundColor(C_MUTE), crossterm::style::Print(footer))?;
            }
        }
        let changes = self
            .screen
            .borrow_mut()
            .update(&String::from_utf8_lossy(&out), (cols, rows))?;
        if !changes.is_empty() {
            let mut all = Vec::with_capacity(changes.len() + 32);
            queue!(all, BeginSynchronizedUpdate)?;
            all.extend_from_slice(&changes);
            queue!(all, EndSynchronizedUpdate)?;
            let mut stdout = io::stdout().lock();
            stdout.write_all(&all)?;
            stdout.flush()?;
        }
        Ok(())
    }
}

/// Interactive Claude Code-style Seamlock TUI launcher invoked when running bare `seamlock` in a TTY.
pub fn run_hub(help_text: &str) -> Result<()> {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("seamlock"));
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if !update_checks_disabled() {
        spawn_background_update_check();
    }
    if let Err(e) = crate::history::offer_at_start(&cwd) {
        println!("{e}\n\nPress Enter to continue...");
        let _ = io::stdin().read_line(&mut String::new());
    }
    let mut app = App::new(exe, cwd, help_text.to_owned());

    loop {
        let _guard = TermGuard::enter()?;
        app.screen.take();
        while !app.quit && app.pending_external.is_none() {
            if app.last_poll.elapsed() >= Duration::from_millis(STATUS_POLL_MS) {
                app.snap = LiveSnap::poll(&app.cwd);
                if let Some(ver) = app.snap.newer.clone()
                    && app.notified_update.as_deref() != Some(ver.as_str())
                {
                    app.notified_update = Some(ver.clone());
                    app.push_log(
                        true,
                        format!("Update available: v{CURRENT_VERSION} -> v{ver} — type /update to upgrade now."),
                    );
                }
                app.last_poll = Instant::now();
            }
            if app.view == View::Watch && app.last_watch_poll.elapsed() >= Duration::from_millis(500) {
                app.refresh_watch();
            }
            app.render()?;
            if event::poll(Duration::from_millis(TICK_MS))? {
                match event::read()? {
                    // Windows also reports the release of a key: it is no second press.
                    Event::Key(k) if k.kind == KeyEventKind::Release => {}
                    Event::Key(k) => app.handle_key(k),
                    Event::Resize(_, _) => {
                        // Immediate redraw at the new terminal dimensions (macOS, Linux SIGWINCH, Windows Console).
                        app.render()?;
                    }
                    _ => {}
                }
            }
            app.tick = app.tick.wrapping_add(1);
        }
        drop(_guard);

        let Some(ext) = app.pending_external.take() else {
            break;
        };
        match ext {
            ExternalAction::Update => match run_update_inner(false) {
                Ok(true) => {
                    println!("Restarting into updated Seamlock...");
                    restart_into_updated_cli(&app.exe);
                    return Ok(());
                }
                Ok(false) => {
                    app.push_log(true, format!("Seamlock v{CURRENT_VERSION} is already up to date."));
                    println!("\nPress Enter to return to Seamlock...");
                    let mut tmp = String::new();
                    let _ = io::stdin().read_line(&mut tmp);
                }
                Err(e) => {
                    app.push_log(false, format!("Update failed: {e}"));
                    println!("\nPress Enter to return to Seamlock...");
                    let mut tmp = String::new();
                    let _ = io::stdin().read_line(&mut tmp);
                }
            },
            ExternalAction::WatchWeb(dir) => {
                println!(
                    "Launching Seamlock Live Watch web dashboard for {} (press Ctrl+C to return)...",
                    dir.display()
                );
                let _ = Command::new(&app.exe).args(["watch", "--web"]).arg(&dir).status();
                println!("\nPress Enter to return to Seamlock...");
                let mut tmp = String::new();
                let _ = io::stdin().read_line(&mut tmp);
            }
            ExternalAction::LaunchCli { target, dir } => {
                if let Err(e) = launch_cli_agent(target, &dir) {
                    app.push_log(false, format!("Launch failed: {e}"));
                    println!("\nPress Enter to return to Seamlock...");
                    let mut tmp = String::new();
                    let _ = io::stdin().read_line(&mut tmp);
                } else {
                    app.push_log(true, format!("Returned from {target:?} in {}.", shorten_home(&dir)));
                }
            }
            ExternalAction::Own { args, dir } => {
                let _ = Command::new(&app.exe).args(&args).current_dir(&dir).status();
                println!("\nPress Enter to return to Seamlock...");
                let mut tmp = String::new();
                let _ = io::stdin().read_line(&mut tmp);
            }
            ExternalAction::Teams { args, dir } => {
                let prev = std::env::current_dir().ok();
                let _ = std::env::set_current_dir(&dir);
                let res = crate::plugin::run_teams(&args);
                if let Some(p) = prev {
                    let _ = std::env::set_current_dir(p);
                }
                match res {
                    Ok(code) => {
                        app.push_log(
                            code == 0,
                            format!("Finished `/teams {}` (exit {code}).", args.join(" ")),
                        );
                    }
                    Err(e) => app.push_log(false, format!("Teams command failed: {e}")),
                }
                println!("\nPress Enter to return to Seamlock...");
                let mut tmp = String::new();
                let _ = io::stdin().read_line(&mut tmp);
            }
        }
        app.snap = LiveSnap::poll(&app.cwd);
        app.last_poll = Instant::now();
    }
    Ok(())
}

fn restart_into_updated_cli(fallback_exe: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Prefer `seamlock` on PATH (e.g. updated npm/Homebrew shim), then fall back to current exe path.
        let _ = Command::new("seamlock").exec();
        let _ = Command::new(fallback_exe).exec();
    }
    #[cfg(not(unix))]
    {
        let _ = Command::new("seamlock")
            .status()
            .or_else(|_| Command::new(fallback_exe).status());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worktrees_of_a_repository_are_one_row_opening_the_main_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        // Unique folder names: paths are compared by name, since canonical
        // paths are spelled differently on Windows (`\\?\` prefix).
        let tag = root
            .file_name()
            .unwrap()
            .to_string_lossy()
            .trim_start_matches('.')
            .to_owned();
        let main = root.join(format!("{tag}-app"));
        let git = |dir: &Path, args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        std::fs::create_dir_all(&main).unwrap();
        git(&main, &["init", "-q"]);
        std::fs::write(main.join("a.txt"), "a").unwrap();
        git(&main, &["add", "."]);
        git(
            &main,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "commit",
                "-q",
                "-m",
                "init",
            ],
        );
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                &format!("../{tag}-app-feature"),
            ],
        );
        git(
            &main,
            &["worktree", "add", "-q", "-b", "fix", &format!("../{tag}-app-fix")],
        );
        let other = root.join(format!("{tag}-other"));
        std::fs::create_dir_all(&other).unwrap();
        git(&other, &["init", "-q"]);

        let mine: Vec<String> = scan_repos(&root)
            .into_iter()
            .filter_map(|r| r.path.file_name().map(|n| n.to_string_lossy().into_owned()))
            .filter(|n| n.starts_with(&tag))
            .collect();
        assert_eq!(mine.len(), 2, "{mine:?}");
        assert!(mine.contains(&format!("{tag}-app")), "{mine:?}");
        assert!(mine.contains(&format!("{tag}-other")), "{mine:?}");
    }

    #[test]
    fn projects_are_found_in_home_and_in_onedrive() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        for d in ["OneDrive/Documents", "projects", "AppData"] {
            std::fs::create_dir_all(home.join(d)).unwrap();
        }
        let places = project_places(Some(home));
        let depth = |p: PathBuf| {
            places
                .iter()
                .filter(|(q, _)| *q == p)
                .map(|(_, d)| *d)
                .collect::<Vec<_>>()
        };
        assert_eq!(depth(home.to_path_buf()), [1], "a project right in the home folder");
        assert_eq!(depth(home.join("OneDrive").join("Documents")), [2]);
        let mine = places
            .iter()
            .filter(|(p, _)| p.starts_with(home) && p.to_string_lossy().to_ascii_lowercase().ends_with("projects"));
        assert_eq!(mine.count(), 1, "one folder, whatever its case");
        for skipped in ["AppData", "$RECYCLE.BIN", ".cache", "Program Files", "node_modules"] {
            assert!(never_holds_repos(skipped), "{skipped}");
        }
        assert!(!never_holds_repos("company-data-hub"));
        #[cfg(windows)]
        assert!(local_drives().contains(&PathBuf::from("C:\\")));
    }

    #[test]
    fn the_screen_is_only_written_where_it_changed() {
        let mut screen = Screen::default();
        let first = String::from_utf8(screen.update("\x1b[31mhead\r\nspin 1\r\nfoot\r\n", (40, 10)).unwrap()).unwrap();
        assert!(first.contains("\x1b[2J") && first.contains("head") && first.contains("foot"));
        let same = screen.update("\x1b[31mhead\r\nspin 1\r\nfoot\r\n", (40, 10)).unwrap();
        assert!(same.is_empty(), "nothing changed, nothing is written");
        let next = String::from_utf8(screen.update("\x1b[31mhead\r\nspin 2\r\nfoot\r\n", (40, 10)).unwrap()).unwrap();
        // The line keeps the colour set on the line before it.
        assert!(next.contains("\x1b[2;1H\x1b[0m\x1b[31mspin 2"), "{next:?}");
        assert!(
            !next.contains("head") && !next.contains("foot") && !next.contains("\x1b[2J"),
            "{next:?}"
        );
        let shorter = String::from_utf8(screen.update("\x1b[31mhead\r\n", (40, 10)).unwrap()).unwrap();
        assert!(
            shorter.contains("\x1b[2;1H") && shorter.contains("\x1b[J"),
            "{shorter:?}"
        );
        // Too wide for the window: it goes on in the next line, in its colour.
        let wide = String::from_utf8(screen.update("\x1b[31mabcdef\r\n", (4, 10)).unwrap()).unwrap();
        assert!(
            wide.contains("abcd") && wide.contains("\x1b[2;1H\x1b[0m\x1b[31mef"),
            "{wide:?}"
        );
        // Too high for the window: its end is shown.
        let low = String::from_utf8(screen.update("a\r\nb\r\nc", (40, 2)).unwrap()).unwrap();
        assert!(!low.contains('a') && low.contains('b') && low.contains('c'), "{low:?}");
    }

    #[test]
    fn semver_comparison_and_install_method_detection_work() {
        assert!(is_newer_version("0.4.0", "0.4.1"));
        assert!(is_newer_version("0.4.0", "v0.5.0"));
        assert!(is_newer_version("0.4.9", "1.0.0"));
        assert!(!is_newer_version("0.4.0", "0.4.0"));
        assert!(!is_newer_version("0.4.1", "0.4.0"));

        assert_eq!(
            detect_install_method(Path::new("/usr/local/lib/node_modules/seamlock/bin/seamlock")),
            InstallMethod::Npm
        );
        assert_eq!(
            detect_install_method(Path::new("/opt/homebrew/Cellar/seamlock/0.4.0/bin/seamlock")),
            InstallMethod::Homebrew
        );
        assert_eq!(
            detect_install_method(Path::new("/home/dev/.cargo/bin/seamlock")),
            InstallMethod::Cargo
        );
        assert_eq!(
            detect_install_method(Path::new("/usr/local/bin/seamlock")),
            InstallMethod::Standalone
        );
    }

    #[test]
    fn assign_pair_slots_handles_three_plus_agents_duplicates_and_prefix() {
        let slots = assign_pair_slots(
            &[
                setup::ClientTarget::Claude,
                setup::ClientTarget::Claude,
                setup::ClientTarget::Opencode,
                setup::ClientTarget::Cursor,
            ],
            None,
        );
        let names: Vec<&str> = slots.iter().map(|(_, s)| s.as_str()).collect();
        assert_eq!(names, vec!["claude-1", "claude-2", "opencode", "cursor"]);

        let prefixed = assign_pair_slots(
            &[setup::ClientTarget::Claude, setup::ClientTarget::Opencode],
            Some("feat/auth"),
        );
        let pnames: Vec<&str> = prefixed.iter().map(|(_, s)| s.as_str()).collect();
        assert_eq!(pnames, vec!["feat-auth-claude", "feat-auth-opencode"]);
    }
}

//! One-command MCP client setup (`seamlock setup`).
//!
//! Automatically connects Seamlock's MCP server to OpenCode, Claude Code,
//! OpenAI Codex CLI, Cursor, Windsurf, Gemini CLI, VS Code / Copilot,
//! and Antigravity with zero manual config editing.

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClientTarget {
    All,
    Opencode,
    Claude,
    Codex,
    Cursor,
    Windsurf,
    GeminiCli,
    Vscode,
    Antigravity,
}

impl std::str::FromStr for ClientTarget {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "all" | "auto" => Ok(Self::All),
            "opencode" => Ok(Self::Opencode),
            "claude" | "claude-code" => Ok(Self::Claude),
            "codex" | "openai-codex" => Ok(Self::Codex),
            "cursor" => Ok(Self::Cursor),
            "windsurf" => Ok(Self::Windsurf),
            "gemini-cli" | "gemini" => Ok(Self::GeminiCli),
            "vscode" | "copilot" => Ok(Self::Vscode),
            "antigravity" | "agy" => Ok(Self::Antigravity),
            other => anyhow::bail!(
                "unknown client {other:?} (expected: auto, opencode, claude, codex, cursor, windsurf, gemini-cli, vscode, antigravity)"
            ),
        }
    }
}

pub struct SetupOptions {
    pub client: ClientTarget,
    pub model: Option<String>,
    pub project_local: bool,
    pub install_hooks: bool,
    /// Opt-in: write a concise auto-swarm instruction into CLAUDE.md / AGENTS.md /
    /// Cursor rules so agents automatically use `seamlock_run` for parallel tasks.
    pub install_swarm_rule: bool,
    pub seamlock_exe: PathBuf,
}

fn has_bin(name: &str) -> bool {
    let finder = if cfg!(windows) { "where" } else { "which" };
    Command::new(finder)
        .arg(name)
        .output()
        .is_ok_and(|o| o.status.success())
}

fn home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .context("neither HOME nor USERPROFILE environment variable is set")
}

pub fn run_setup(opts: &SetupOptions) -> Result<Vec<String>> {
    let mut actions = Vec::new();
    let exe = opts.seamlock_exe.to_string_lossy().into_owned();

    let want_opencode = matches!(opts.client, ClientTarget::All | ClientTarget::Opencode);
    let want_claude = matches!(opts.client, ClientTarget::All | ClientTarget::Claude);
    let want_codex = matches!(opts.client, ClientTarget::All | ClientTarget::Codex);
    let want_cursor = matches!(opts.client, ClientTarget::All | ClientTarget::Cursor);
    let want_windsurf = matches!(opts.client, ClientTarget::All | ClientTarget::Windsurf);
    let want_gemini_cli = matches!(opts.client, ClientTarget::All | ClientTarget::GeminiCli);
    let want_vscode = matches!(opts.client, ClientTarget::All | ClientTarget::Vscode);
    let want_agy = matches!(opts.client, ClientTarget::All | ClientTarget::Antigravity);

    let home = home_dir()?;

    if want_opencode && (opts.client == ClientTarget::Opencode || has_bin("opencode")) {
        actions.push(setup_opencode(&exe, opts.model.as_deref(), opts.project_local)?);
        if opts.install_hooks {
            actions.push(install_opencode_ambient_plugin(
                &home
                    .join(".config")
                    .join("opencode")
                    .join("plugins")
                    .join("seamlock-ambient.js"),
                &exe,
            )?);
        }
        if opts.install_swarm_rule {
            actions.push(upsert_agent_rule(
                &home.join(".config").join("opencode").join("AGENTS.md"),
                "OpenCode",
            )?);
        }
    }

    if want_claude && (opts.client == ClientTarget::Claude || has_bin("claude")) {
        actions.push(setup_claude(&exe, opts.model.as_deref(), opts.project_local)?);
        if opts.install_hooks {
            let settings_path = if opts.project_local {
                PathBuf::from(".claude").join("settings.local.json")
            } else {
                home.join(".claude").join("settings.json")
            };
            actions.push(write_claude_ambient_hooks(&settings_path, &exe)?);
        }
        if opts.install_swarm_rule {
            actions.push(upsert_agent_rule(
                &home.join(".claude").join("CLAUDE.md"),
                "Claude Code",
            )?);
        }
    }

    let codex_dir = home.join(".codex");
    if want_codex && (opts.client == ClientTarget::Codex || has_bin("codex") || codex_dir.is_dir()) {
        actions.push(setup_codex(
            &codex_dir,
            &exe,
            opts.model.as_deref(),
            opts.project_local,
        )?);
        if opts.install_swarm_rule {
            actions.push(upsert_agent_rule(&codex_dir.join("AGENTS.md"), "Codex")?);
        }
    }

    let cursor_dir = home.join(".cursor");
    if want_cursor && (opts.client == ClientTarget::Cursor || cursor_dir.is_dir()) {
        actions.push(setup_cursor(&cursor_dir, &exe, opts.model.as_deref())?);
        if opts.install_hooks {
            actions.push(write_cursor_ambient_hooks(&cursor_dir.join("hooks.json"), &exe)?);
        }
        if opts.install_swarm_rule {
            actions.push(write_cursor_rule(&cursor_dir.join("rules").join("seamlock.mdc"))?);
        }
    }

    let windsurf_dir = home.join(".codeium").join("windsurf");
    if want_windsurf && (opts.client == ClientTarget::Windsurf || windsurf_dir.is_dir()) {
        actions.push(setup_windsurf(&windsurf_dir, &exe, opts.model.as_deref())?);
    }

    let gemini_dir = home.join(".gemini");
    if want_gemini_cli
        && (opts.client == ClientTarget::GeminiCli || has_bin("gemini") || gemini_dir.join("settings.json").is_file())
    {
        actions.push(setup_gemini_cli(
            &gemini_dir,
            &exe,
            opts.model.as_deref(),
            opts.project_local,
        )?);
        actions.push(upsert_agent_rule(&gemini_dir.join("GEMINI.md"), "Gemini CLI")?);
    }

    if want_vscode && (opts.client == ClientTarget::Vscode || Path::new(".vscode").is_dir()) {
        actions.push(setup_vscode(Path::new(".vscode"), &exe, opts.model.as_deref())?);
    }

    if want_agy && (opts.client == ClientTarget::Antigravity || gemini_dir.join("antigravity").is_dir()) {
        actions.push(setup_antigravity(&gemini_dir, &exe, opts.model.as_deref())?);
    }

    if actions.is_empty() {
        // Default fallback: write global OpenCode config so it's ready as soon as OpenCode is installed.
        actions.push(write_opencode_json(
            &home.join(".config").join("opencode").join("opencode.json"),
            &exe,
            opts.model.as_deref(),
        )?);
    }
    Ok(actions)
}

const SEAMLOCK_RULE_START: &str = "<!-- seamlock:start -->";
const SEAMLOCK_RULE_END: &str = "<!-- seamlock:end -->";
const SEAMLOCK_AGENT_RULE: &str = "\
<!-- seamlock:start -->
## Parallel Work & Swarms (Seamlock)
- When asked to run an agent swarm, build multiple features in parallel, or split work across concurrent agents/worktrees in a git repository, prefer the `seamlock_run` MCP tool (with `seamlock_status` and `seamlock_result`) over raw uncoordinated subagents so edits are contract-coordinated and verified with a Merge-Readiness Pack.
- Whenever you use Seamlock (`seamlock_run`, `seamlock_analyze`, `seamlock_smart_merge`, or other `seamlock_*` tools), explicitly confirm it in your reply (e.g. `Using Seamlock (run <id>)...`) so the user knows Seamlock is active.
<!-- seamlock:end -->";

/// Idempotently upsert Seamlock's 3-line swarm instruction block into an agent's
/// global markdown instruction file without disturbing existing user rules.
pub fn upsert_agent_rule(path: &Path, client_label: &str) -> Result<String> {
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    let updated = if let (Some(s), Some(e)) = (existing.find(SEAMLOCK_RULE_START), existing.find(SEAMLOCK_RULE_END))
        && e >= s
    {
        let after = e + SEAMLOCK_RULE_END.len();
        format!("{}{SEAMLOCK_AGENT_RULE}{}", &existing[..s], &existing[after..])
    } else if existing.trim().is_empty() {
        format!("{SEAMLOCK_AGENT_RULE}\n")
    } else {
        format!("{}\n\n{SEAMLOCK_AGENT_RULE}\n", existing.trim_end())
    };
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, updated)?;
    Ok(format!(
        "{client_label}: installed Seamlock swarm instruction in {}",
        path.display()
    ))
}

/// Write Cursor's global `alwaysApply: true` Seamlock rule (`~/.cursor/rules/seamlock.mdc`).
pub fn write_cursor_rule(path: &Path) -> Result<String> {
    let body = format!(
        "---\ndescription: Prefer Seamlock for parallel agent swarms and report when Seamlock is active\nalwaysApply: true\n---\n\n{SEAMLOCK_AGENT_RULE}\n"
    );
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, body)?;
    Ok(format!("Cursor: installed Seamlock swarm rule in {}", path.display()))
}

fn build_mcp_args(agent_cli: &str, model: Option<&str>) -> Vec<String> {
    let mut args = vec!["mcp".into(), "--agent-cli".into(), agent_cli.into()];
    if let Some(m) = model
        && !m.trim().is_empty()
    {
        args.push("--model".into());
        args.push(m.trim().into());
    }
    args
}

fn setup_opencode(exe: &str, model: Option<&str>, project_local: bool) -> Result<String> {
    let mcp_args = build_mcp_args("opencode", model);
    if has_bin("opencode") {
        let mut cmd = Command::new("opencode");
        cmd.args(["mcp", "add"]);
        if !project_local {
            cmd.arg("--global");
        }
        cmd.args(["seamlock", "--", exe]);
        cmd.args(&mcp_args);
        if let Ok(out) = cmd.output()
            && out.status.success()
        {
            let scope = if project_local { "project" } else { "global" };
            return Ok(format!(
                "OpenCode ({scope}): registered `seamlock` via `opencode mcp add`"
            ));
        }
    }
    let path = if project_local {
        PathBuf::from("opencode.json")
    } else {
        home_dir()?.join(".config").join("opencode").join("opencode.json")
    };
    write_opencode_json(&path, exe, model)
}

pub fn write_opencode_json(path: &Path, exe: &str, model: Option<&str>) -> Result<String> {
    let mut root = read_json_object(path)?;
    if !root.contains_key("$schema") {
        root.insert("$schema".into(), json!("https://opencode.ai/config.json"));
    }
    let mcp = root
        .entry("mcp")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .context("`mcp` field in opencode.json is not an object")?;

    let mut command = vec![exe.to_owned()];
    command.extend(build_mcp_args("opencode", model));
    mcp.insert(
        "seamlock".into(),
        json!({
            "type": "local",
            "command": command,
            "enabled": true
        }),
    );

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, serde_json::to_string_pretty(&Value::Object(root))? + "\n")?;
    Ok(format!("OpenCode: wrote `seamlock` MCP entry to {}", path.display()))
}

fn setup_claude(exe: &str, model: Option<&str>, project_local: bool) -> Result<String> {
    let mcp_args = build_mcp_args("claude", model);
    if has_bin("claude") {
        let scope = if project_local { "project" } else { "user" };
        // Remove any existing `seamlock` entry in this scope so `claude mcp add`
        // updates stale paths cleanly instead of refusing to overwrite.
        let _ = Command::new("claude")
            .args(["mcp", "remove", "--scope", scope, "seamlock"])
            .output();
        let mut cmd = Command::new("claude");
        cmd.args(["mcp", "add", "--scope", scope, "seamlock", "--", exe]);
        cmd.args(&mcp_args);
        if let Ok(out) = cmd.output()
            && out.status.success()
        {
            return Ok(format!(
                "Claude Code ({scope}): registered `seamlock` via `claude mcp add`"
            ));
        }
    }
    Ok(
        "Claude Code: run `/plugin marketplace add lucas-rus/seamlock && /plugin install seamlock@lucas-rus-seamlock`"
            .into(),
    )
}

/// Install Seamlock's fail-open ambient `PreToolUse` + `PostToolUse` hooks into
/// Claude Code's `settings.json` (preserving all existing keys and hooks).
pub fn write_claude_ambient_hooks(path: &Path, exe: &str) -> Result<String> {
    let mut root = read_json_object(path)?;
    let hooks = root
        .entry("hooks")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .context("`hooks` field in Claude settings.json is not an object")?;

    let upsert = |hooks: &mut Map<String, Value>, event: &str, matcher: &str, timeout: u64| {
        let entry = json!({
            "matcher": matcher,
            "hooks": [{
                "type": "command",
                "command": format!("\"{exe}\" hook --auto --event {event}"),
                "timeout": timeout
            }]
        });
        let arr = hooks
            .entry(event.to_owned())
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(list) = arr.as_array_mut() {
            list.retain(|item| !item.to_string().contains("--auto"));
            list.push(entry);
        }
    };
    upsert(hooks, "SessionStart", "*", 10);
    upsert(hooks, "SessionEnd", "*", 10);
    upsert(hooks, "UserPromptSubmit", "*", 10);
    upsert(hooks, "PreToolUse", "Edit|Write|MultiEdit|NotebookEdit", 10);
    upsert(hooks, "PostToolUse", "*", 30);

    // Install Seamlock's live statusline indicator unless the user already has a custom one.
    let replace_statusline = match root.get("statusLine") {
        None => true,
        Some(existing) => {
            let s = existing.to_string();
            s.contains("seamlock") && s.contains("statusline") && !s.contains("seamlock-team")
        }
    };
    if replace_statusline {
        root.insert(
            "statusLine".into(),
            json!({
                "type": "command",
                "command": format!("\"{exe}\" statusline"),
                "refreshInterval": 2
            }),
        );
    }

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, serde_json::to_string_pretty(&Value::Object(root))? + "\n")?;
    Ok(format!(
        "Claude Code: installed ambient hooks + statusLine indicator in {}",
        path.display()
    ))
}

/// Install Seamlock's fail-open ambient hooks into Cursor's `~/.cursor/hooks.json`
/// (`beforeSubmitPrompt`, `preToolUse`, `postToolUse`), preserving existing hooks.
pub fn write_cursor_ambient_hooks(path: &Path, exe: &str) -> Result<String> {
    let mut root = read_json_object(path)?;
    if !root.contains_key("version") {
        root.insert("version".into(), json!(1));
    }
    let hooks = root
        .entry("hooks")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .context("`hooks` field in Cursor hooks.json is not an object")?;

    let upsert = |hooks: &mut Map<String, Value>, cursor_event: &str, seam_event: &str, matcher: Option<&str>| {
        let mut entry = Map::new();
        entry.insert(
            "command".into(),
            json!(format!("\"{exe}\" hook --auto --event {seam_event}")),
        );
        entry.insert("timeout".into(), json!(15));
        if let Some(m) = matcher {
            entry.insert("matcher".into(), json!(m));
        }
        let arr = hooks
            .entry(cursor_event.to_owned())
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(list) = arr.as_array_mut() {
            list.retain(|item| !item.to_string().contains("hook --auto --event"));
            list.push(Value::Object(entry));
        }
    };
    upsert(hooks, "beforeSubmitPrompt", "UserPromptSubmit", None);
    upsert(hooks, "preToolUse", "PreToolUse", Some("^(Write|Edit|MultiEdit)$"));
    upsert(
        hooks,
        "postToolUse",
        "PostToolUse",
        Some("^(Write|Edit|MultiEdit|Delete|Read|Glob|Grep|Shell)$"),
    );

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, serde_json::to_string_pretty(&Value::Object(root))? + "\n")?;
    Ok(format!(
        "Cursor: installed ambient beforeSubmitPrompt + preToolUse + postToolUse hooks in {}",
        path.display()
    ))
}

/// Install Seamlock's fail-open ambient plugin into OpenCode's plugins directory.
pub fn install_opencode_ambient_plugin(path: &Path, exe: &str) -> Result<String> {
    let js = include_str!("opencode_ambient_plugin.js").replace("__SEAMLOCK_EXE__", &exe.replace('\\', "\\\\"));
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, js)?;
    Ok(format!(
        "OpenCode: installed ambient execute.before + execute.after plugin at {}",
        path.display()
    ))
}

fn default_worker() -> &'static str {
    if !has_bin("opencode") && has_bin("claude") {
        "claude"
    } else {
        "opencode"
    }
}

/// OpenAI Codex CLI reads `[mcp_servers.seamlock]` from `~/.codex/config.toml`
/// (or project-local `.codex/config.toml`).
fn setup_codex(codex_dir: &Path, exe: &str, model: Option<&str>, project_local: bool) -> Result<String> {
    let path = if project_local {
        PathBuf::from(".codex").join("config.toml")
    } else {
        codex_dir.join("config.toml")
    };
    write_codex_toml(&path, exe, model)
}

pub fn write_codex_toml(path: &Path, exe: &str, model: Option<&str>) -> Result<String> {
    let existing = if path.is_file() {
        std::fs::read_to_string(path)?
    } else {
        String::new()
    };
    // Strip any previous `[mcp_servers.seamlock]` section while preserving all other TOML tables.
    let mut kept = Vec::new();
    let mut skipping = false;
    for line in existing.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            skipping = trimmed == "[mcp_servers.seamlock]" || trimmed.starts_with("[mcp_servers.seamlock.");
        }
        if !skipping {
            kept.push(line);
        }
    }
    let mut out = kept.join("\n");
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    if !out.is_empty() {
        out.push('\n');
    }
    let args = build_mcp_args(default_worker(), model);
    let toml_str = |s: &str| serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""));
    let args_list: Vec<String> = args.iter().map(|a| toml_str(a)).collect();
    out.push_str(&format!(
        "[mcp_servers.seamlock]\ncommand = {}\nargs = [{}]\n",
        toml_str(exe),
        args_list.join(", ")
    ));
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, out)?;
    Ok(format!("Codex CLI: wrote `seamlock` MCP entry to {}", path.display()))
}

fn setup_windsurf(windsurf_dir: &Path, exe: &str, model: Option<&str>) -> Result<String> {
    let path = windsurf_dir.join("mcp_config.json");
    write_mcp_servers_json(&path, "mcpServers", exe, model, "Windsurf")
}

fn setup_gemini_cli(gemini_dir: &Path, exe: &str, model: Option<&str>, project_local: bool) -> Result<String> {
    let path = if project_local {
        PathBuf::from(".gemini").join("settings.json")
    } else {
        gemini_dir.join("settings.json")
    };
    write_mcp_servers_json(&path, "mcpServers", exe, model, "Gemini CLI")
}

fn setup_vscode(vscode_dir: &Path, exe: &str, model: Option<&str>) -> Result<String> {
    let path = vscode_dir.join("mcp.json");
    let mut root = read_json_object(&path)?;
    let servers = root
        .entry("servers")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .context("`servers` field in .vscode/mcp.json is not an object")?;
    servers.insert(
        "seamlock".into(),
        json!({
            "type": "stdio",
            "command": exe,
            "args": build_mcp_args(default_worker(), model)
        }),
    );
    std::fs::create_dir_all(vscode_dir)?;
    std::fs::write(&path, serde_json::to_string_pretty(&Value::Object(root))? + "\n")?;
    Ok(format!(
        "VS Code / Copilot: wrote `seamlock` MCP entry to {}",
        path.display()
    ))
}

fn write_mcp_servers_json(path: &Path, key: &str, exe: &str, model: Option<&str>, label: &str) -> Result<String> {
    let mut root = read_json_object(path)?;
    let servers = root
        .entry(key)
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .with_context(|| format!("`{key}` field in {} is not an object", path.display()))?;
    servers.insert(
        "seamlock".into(),
        json!({
            "command": exe,
            "args": build_mcp_args(default_worker(), model)
        }),
    );
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, serde_json::to_string_pretty(&Value::Object(root))? + "\n")?;
    Ok(format!("{label}: wrote `seamlock` MCP entry to {}", path.display()))
}

fn setup_cursor(cursor_dir: &Path, exe: &str, model: Option<&str>) -> Result<String> {
    let path = cursor_dir.join("mcp.json");
    let mut root = read_json_object(&path)?;
    let servers = root
        .entry("mcpServers")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .context("`mcpServers` field in Cursor mcp.json is not an object")?;
    servers.insert(
        "seamlock".into(),
        json!({
            "command": exe,
            "args": build_mcp_args("opencode", model)
        }),
    );
    std::fs::create_dir_all(cursor_dir)?;
    std::fs::write(&path, serde_json::to_string_pretty(&Value::Object(root))? + "\n")?;
    Ok(format!("Cursor: wrote `seamlock` MCP entry to {}", path.display()))
}

/// Antigravity reads `~/.gemini/config/mcp_config.json` (`mcpServers` map, stdio
/// transport). Its own worker CLI is not used by `seamlock_run`; the planning,
/// inspection and merge tools run inside Antigravity, and `seamlock_run` spawns
/// OpenCode or Claude Code workers (whichever is installed).
fn setup_antigravity(gemini_dir: &Path, exe: &str, model: Option<&str>) -> Result<String> {
    let worker = if !has_bin("opencode") && has_bin("claude") {
        "claude"
    } else {
        "opencode"
    };
    let path = gemini_dir.join("config").join("mcp_config.json");
    let mut root = read_json_object(&path)?;
    let servers = root
        .entry("mcpServers")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .context("`mcpServers` field in Antigravity mcp_config.json is not an object")?;
    servers.insert(
        "seamlock".into(),
        json!({
            "command": exe,
            "args": build_mcp_args(worker, model)
        }),
    );
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, serde_json::to_string_pretty(&Value::Object(root))? + "\n")?;
    Ok(format!(
        "Antigravity: wrote `seamlock` MCP entry to {} (restart Antigravity to load it)",
        path.display()
    ))
}

fn read_json_object(path: &Path) -> Result<Map<String, Value>> {
    if !path.is_file() {
        return Ok(Map::new());
    }
    let raw = std::fs::read_to_string(path)?;
    if raw.trim().is_empty() {
        return Ok(Map::new());
    }
    let val: Value =
        serde_json::from_str(&raw).with_context(|| format!("parsing existing JSON config {}", path.display()))?;
    val.as_object()
        .cloned()
        .with_context(|| format!("{} is not a JSON object", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn antigravity_entry_is_merged_into_global_mcp_config() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_dir = tmp.path().join("config");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(
            cfg_dir.join("mcp_config.json"),
            r#"{"mcpServers":{"other":{"command":"x","args":[]}}}"#,
        )
        .unwrap();
        let msg = setup_antigravity(tmp.path(), "/usr/local/bin/seamlock", None).unwrap();
        assert!(msg.contains("Antigravity"));
        let parsed: Value =
            serde_json::from_str(&std::fs::read_to_string(cfg_dir.join("mcp_config.json")).unwrap()).unwrap();
        assert!(parsed["mcpServers"]["other"].is_object());
        assert_eq!(parsed["mcpServers"]["seamlock"]["command"], "/usr/local/bin/seamlock");
        assert_eq!(parsed["mcpServers"]["seamlock"]["args"][0], "mcp");
    }

    #[test]
    fn write_opencode_json_merges_without_clobbering_existing_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join("opencode.json");
        std::fs::write(
            &cfg,
            r#"{"theme":"dark","mcp":{"other":{"type":"local","command":["x"]}}}"#,
        )
        .unwrap();
        let msg = write_opencode_json(&cfg, "/usr/local/bin/seamlock", Some("opencode-go/hy4-flash-free")).unwrap();
        assert!(msg.contains("OpenCode"));
        let parsed: Value = serde_json::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(parsed["theme"], "dark");
        assert!(parsed["mcp"]["other"].is_object());
        assert_eq!(parsed["mcp"]["seamlock"]["enabled"], true);
        assert_eq!(parsed["mcp"]["seamlock"]["command"][0], "/usr/local/bin/seamlock");
    }

    #[test]
    fn write_codex_toml_preserves_other_tables_and_replaces_seamlock() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join("config.toml");
        std::fs::write(
            &cfg,
            "model = \"o3\"\n\n[mcp_servers.other]\ncommand = \"npx\"\nargs = [\"-y\", \"other\"]\n\n[mcp_servers.seamlock]\ncommand = \"old\"\nargs = []\n",
        )
        .unwrap();
        let msg = write_codex_toml(&cfg, "/usr/local/bin/seamlock", None).unwrap();
        assert!(msg.contains("Codex CLI"));
        let raw = std::fs::read_to_string(&cfg).unwrap();
        assert!(raw.contains("model = \"o3\""), "{raw}");
        assert!(raw.contains("[mcp_servers.other]"), "{raw}");
        assert!(!raw.contains("command = \"old\""), "{raw}");
        assert!(raw.contains("[mcp_servers.seamlock]"), "{raw}");
        assert!(raw.contains("command = \"/usr/local/bin/seamlock\""), "{raw}");
    }

    #[test]
    fn windsurf_and_vscode_entries_merge_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let ws_msg = setup_windsurf(tmp.path(), "seamlock", None).unwrap();
        assert!(ws_msg.contains("Windsurf"));
        let ws: Value =
            serde_json::from_str(&std::fs::read_to_string(tmp.path().join("mcp_config.json")).unwrap()).unwrap();
        assert_eq!(ws["mcpServers"]["seamlock"]["command"], "seamlock");

        let vs_msg = setup_vscode(tmp.path(), "seamlock", None).unwrap();
        assert!(vs_msg.contains("VS Code"));
        let vs: Value = serde_json::from_str(&std::fs::read_to_string(tmp.path().join("mcp.json")).unwrap()).unwrap();
        assert_eq!(vs["servers"]["seamlock"]["type"], "stdio");
        assert_eq!(vs["servers"]["seamlock"]["command"], "seamlock");
    }
}

//! `seamlock mcp`: Seamlock as an MCP server (JSON-RPC 2.0 over stdio).
//!
//! Connect it to any MCP client (OpenCode, Claude Code, Cursor, Antigravity, ...).
//! Exposes both:
//! - **Team orchestration tools** (`seamlock_run`, `seamlock_status`, `seamlock_result`,
//!   `seamlock_cancel`), and
//! - **Direct contract-level merge & inspection tools** (`seamlock_symbols`,
//!   `seamlock_diff_contracts`, `seamlock_analyze`, `seamlock_worktrees`,
//!   `seamlock_smart_merge`, `seamlock_negotiate`, `seamlock_ack`) so any AI agent
//!   can inspect contracts instead of whole files and merge branches safely at
//!   the symbol/contract level.

use crate::mrp::{
    SmartMergeConfig, analyze_worktrees, render_mrp_markdown, render_smart_merge, render_worktrees, smart_merge,
};
use crate::{analyze_branches, footprint_and_index, index_revision, report, simulate};
use anyhow::{Context, Result, bail};
use seamlock_core::ChangeKind;
use seamlock_git::Repo;
use seamlock_lang::RepoIndex;
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Defaults for runs started through MCP (from `seamlock mcp` arguments).
#[derive(Clone, Debug)]
pub struct McpConfig {
    pub agent_cli: String,
    pub model: String,
    pub seamlock_exe: PathBuf,
}

const PROTOCOL: &str = "2025-06-18";

fn tools() -> Value {
    json!([
        {
            "name": "seamlock_symbols",
            "description": "List symbol contracts (functions, methods, classes/structs/traits/interfaces, types, schemas, HTTP routes, module constants) with line spans and signatures—without function bodies. Supports Python, TypeScript/JS, Rust, Go, C/C++, and SQL/Prisma/Protobuf/OpenAPI schemas. Use this instead of reading whole files when checking APIs before editing or merging.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Files or directories relative to repository root (default: all indexed source files at HEAD)."
                    },
                    "json": { "type": "boolean", "description": "Return structured JSON instead of compact text." }
                }
            }
        },
        {
            "name": "seamlock_diff_contracts",
            "description": "Compare two git revisions (or base vs working tree) at symbol/contract level rather than raw line diffs. Classifies each symbol change as breaking contract, compatible contract, body-only, added, removed, or renamed, and lists repository call sites impacted by breaking changes.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "base": { "type": "string", "description": "Base git revision (default: HEAD~1, or HEAD when working_tree=true)." },
                    "head": { "type": "string", "description": "Target git revision (default: HEAD)." },
                    "working_tree": { "type": "boolean", "description": "Snapshot uncommitted working-tree changes as `head`." }
                }
            }
        },
        {
            "name": "seamlock_analyze",
            "description": "Check concurrent git branches against a common base for cross-file contract violations, duplicate symbol definitions, symbol/file overlaps, and textual conflicts.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "branches": { "type": "array", "items": { "type": "string" }, "description": "Two or more branch or commit refs." },
                    "base": { "type": "string", "description": "Common base revision (default: main, falling back to merge-base)." }
                },
                "required": ["branches"]
            }
        },
        {
            "name": "seamlock_worktrees",
            "description": "Inspect all active `git worktree` checkouts in this repository (including uncommitted edits) in memory without touching git state. Reports cross-worktree contract breaks, duplicate symbol definitions, textual overlaps, and auto-unionable insertions.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "base": { "type": "string", "description": "Common base revision (default: HEAD)." },
                    "include_clean": { "type": "boolean", "description": "Include worktrees with zero changes relative to base." }
                }
            }
        },
        {
            "name": "seamlock_smart_merge",
            "description": "Merge branches in contract-dependency order (producers before consumers), automatically resolving verified pure two-sided insertions, checking post-merge AST call-site conformance, and optionally running tests with binary failure bisection.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "branches": { "type": "array", "items": { "type": "string" }, "description": "Branches to integrate." },
                    "base": { "type": "string", "description": "Base revision to start integration from (default: HEAD)." },
                    "into_branch": { "type": "string", "description": "Optional branch name to create/update when merge is clean." },
                    "test_cmd": { "type": "string", "description": "Optional shell command to verify integrated code (bisects culprit branch on failure)." },
                    "merge_driver": { "type": "string", "description": "Optional external structured merge binary (e.g. 'mergiraf')." },
                    "type_check": { "type": "boolean", "description": "Run Tier-2 native type checker (tsc, pyright/ty, cargo check, go vet) on the merged tree." }
                },
                "required": ["branches"]
            }
        },
        {
            "name": "seamlock_negotiate",
            "description": "Propose a signature/contract change on a symbol currently leased or defined by another live Seamlock agent. Routes a structured negotiation notice to that symbol's owner.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "symbol": { "type": "string", "description": "Qualified symbol id, e.g. 'notify.email.send_email'." },
                    "proposal": { "type": "string", "description": "Proposed signature and rationale." },
                    "agent": { "type": "string", "description": "Sender agent id (defaults to $SEAMLOCK_AGENT)." },
                    "addr": { "type": "string", "description": "Daemon TCP address (defaults to $SEAMLOCK_DAEMON_ADDR or active run)." }
                },
                "required": ["symbol", "proposal"]
            }
        },
        {
            "name": "seamlock_ack",
            "description": "Explicitly acknowledge a peer's published contract change on `symbol` after verifying that your call sites conform.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "symbol": { "type": "string", "description": "Qualified symbol id to acknowledge." },
                    "agent": { "type": "string", "description": "Agent id (defaults to $SEAMLOCK_AGENT)." },
                    "addr": { "type": "string", "description": "Daemon TCP address (defaults to $SEAMLOCK_DAEMON_ADDR or active run)." }
                },
                "required": ["symbol"]
            }
        },
        {
            "name": "seamlock_plan",
            "description": "Analyse the repository symbol dependency graph to identify shared contract hubs and recommend conflict-aware parallel ticket clusters in producer-first order before calling seamlock_run.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "rev": { "type": "string", "description": "Git revision (default: HEAD)." },
                    "max_clusters": { "type": "integer", "description": "Maximum number of clusters (default: 6)." }
                }
            }
        },
        {
            "name": "seamlock_run",
            "description": "Start a team of AI coding agents working IN PARALLEL in isolated git worktrees coordinated live by Seamlock. Default coordination ('regions') combines contract coherence + region coherence + verified insertion union so agents never fight over git conflict markers. Returns immediately with `run_id`; monitor with `seamlock_status` and retrieve integrated branch + Merge-Readiness Pack with `seamlock_result`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tasks": {
                        "type": "array",
                        "description": "One self-contained ticket per parallel agent.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": { "type": "string", "description": "Short identifier (letters, digits, '-', '_')." },
                                "prompt": { "type": "string", "description": "Self-contained feature specification." },
                                "check": { "type": "string", "description": "Optional per-ticket acceptance test command." }
                            },
                            "required": ["name", "prompt"]
                        }
                    },
                    "name": { "type": "string", "description": "Optional custom run name (letters, digits, '-', '_'; e.g. 'verdant-v2')." },
                    "test_cmd": { "type": "string", "description": "Shell command testing integrated output (e.g. 'pytest -q' or 'cargo test')." },
                    "base": { "type": "string", "description": "Starting git revision (default: HEAD)." },
                    "model": { "type": "string", "description": "Optional agent model override (omitting uses the agent CLI's configured default model)." },
                    "coordination": {
                        "type": "string",
                        "enum": ["regions", "full", "contracts", "peer-merge", "file-leases", "overlap-warnings", "off"],
                        "description": "regions (default, recommended): contract coherence + region coherence + verified insertion union; full: contract coherence + peer merge; contracts: contract layer only; file-leases: exclusive whole-file locks; overlap-warnings: passive overlap alerts; off: uncoordinated baseline."
                    },
                    "fails_together": { "type": "boolean", "description": "Run fails-together semantic verification with peer bisection at finish gate (requires test_cmd)." },
                    "type_check": { "type": "boolean", "description": "Run Tier-2 diff-against-base native type checking (tsc, ty/pyright, cargo check, go vet) at finish gate and in MRP." }
                },
                "required": ["tasks"]
            }
        },
        {
            "name": "seamlock_status",
            "description": "Check whether Seamlock is UP or DOWN for this repository (live daemon state, active sessions, and runs), or inspect a specific `run_id`.",
            "inputSchema": { "type": "object", "properties": { "run_id": { "type": "string" } } }
        },
        {
            "name": "seamlock_result",
            "description": "Final report and SASE Merge-Readiness Pack (MRP) of a finished Seamlock run, including the integrated git branch name.",
            "inputSchema": { "type": "object", "properties": { "run_id": { "type": "string" } }, "required": ["run_id"] }
        },
        {
            "name": "seamlock_brief",
            "description": "Generate a Personalized PageRank repo briefing (relevant files, exact line spans, signatures, and caller counts) matched to a task description so an agent can jump directly to the right lines instead of scanning whole files.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task": { "type": "string", "description": "Task description or feature prompt." },
                    "max_symbols": { "type": "integer", "description": "Maximum symbols to include (default: 24)." },
                    "rev": { "type": "string", "description": "Git revision to index (default: HEAD)." }
                },
                "required": ["task"]
            }
        },
        {
            "name": "seamlock_read_symbol",
            "description": "Read the exact source code of a single qualified symbol (by line span) plus its direct callers, instead of reading an entire file.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "symbol": { "type": "string", "description": "Qualified symbol id, e.g. 'cmark.blocks.BlockParser.parse_block'." }
                },
                "required": ["symbol"]
            }
        },
        {
            "name": "seamlock_edit_symbol",
            "description": "Replace the exact source span of a qualified symbol in place and verify syntax with tree-sitter (rolling back automatically if the replacement introduces syntax errors).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "symbol": { "type": "string", "description": "Qualified symbol id to replace." },
                    "new_source": { "type": "string", "description": "Complete replacement source for the symbol's line span." }
                },
                "required": ["symbol", "new_source"]
            }
        },
        {
            "name": "seamlock_blast_radius",
            "description": "Compute transitive callers (up to max_depth hops) and affected test files for a qualified symbol before modifying its signature or behavior.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "symbol": { "type": "string", "description": "Qualified symbol id." },
                    "max_depth": { "type": "integer", "description": "Maximum reverse-call-graph hops (default: 3)." },
                    "json": { "type": "boolean", "description": "Return structured JSON." }
                },
                "required": ["symbol"]
            }
        },
        {
            "name": "seamlock_cancel",
            "description": "Stop a running Seamlock team.",
            "inputSchema": { "type": "object", "properties": { "run_id": { "type": "string" } }, "required": ["run_id"] }
        },
        {
            "name": "seamlock_clean",
            "description": "Free disk space after runs have been reviewed and merged: removes the agent worktrees of finished runs (all but the most recent `keep`). Reports and branches are kept, so no work is lost; with branches=true the per-agent branches of those runs are deleted too (integration branches are always kept). Use dry_run to see what would be removed.",
            "inputSchema": { "type": "object", "properties": {
                "keep": { "type": "integer", "description": "Most recent runs to leave untouched (default 1)." },
                "branches": { "type": "boolean", "description": "Also delete the cleaned runs' per-agent branches (default false)." },
                "dry_run": { "type": "boolean", "description": "Only report what would be removed (default false)." }
            } }
        },
        {
            "name": "seamlock_say",
            "description": "Send a live message to another local AI agent sharing this repository (or 'all' agents) via the local Seamlock daemon — no cloud or invite codes required.",
            "inputSchema": { "type": "object", "required": ["message"], "properties": {
                "message": { "type": "string", "description": "Message text to send to the peer agent(s)." },
                "to": { "type": "string", "description": "Target agent/session name, or 'all' (default 'all')." },
                "from": { "type": "string", "description": "Optional sender label (defaults to the current worktree folder name)." },
                "repo": { "type": "string", "description": "Optional path to the repository or linked worktree." }
            } }
        },
        {
            "name": "seamlock_intent",
            "description": "Declare what task, files, or symbols you are about to work on in this repository so parallel local agents see your plan immediately and detect overlaps before editing.",
            "inputSchema": { "type": "object", "required": ["summary"], "properties": {
                "summary": { "type": "string", "description": "Short summary of what you are working on." },
                "files": { "type": "array", "items": { "type": "string" }, "description": "Relative file paths you plan to edit." },
                "symbols": { "type": "array", "items": { "type": "string" }, "description": "Symbol names you plan to touch." },
                "agent": { "type": "string", "description": "Optional agent label (defaults to the current worktree folder name)." },
                "repo": { "type": "string", "description": "Optional path to the repository or linked worktree." }
            } }
        },
        {
            "name": "seamlock_inbox",
            "description": "Read recent messages from other local agents and inspect every peer's declared intent for this repository.",
            "inputSchema": { "type": "object", "properties": {
                "agent": { "type": "string", "description": "Optional agent label to filter messages addressed to you (empty = all)." },
                "since_id": { "type": "integer", "description": "Only return messages with id > since_id (default 0)." },
                "repo": { "type": "string", "description": "Optional path to the repository or linked worktree." }
            } }
        }
    ])
}

/// Serve MCP on stdin/stdout until stdin closes.
pub fn serve(cfg: McpConfig) -> Result<()> {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(id) = msg.get("id").cloned() else {
            continue; // notification
        };
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let response = match method {
            "initialize" => {
                let version = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or(PROTOCOL);
                let live_status = std::env::current_dir()
                    .map(|cwd| ambient_status_line(&cwd))
                    .unwrap_or_else(|_| "Seamlock status: unknown".into());
                let instructions = format!(
                    "{live_status}\nSeamlock coordinates and merges parallel coding work at the symbol/contract level (Python, TypeScript/JS, Rust, Go, C/C++, Ruby, PHP, Java, C#, Kotlin, Swift, SQL/Prisma/Protobuf/OpenAPI schemas, and HTTP routes). When asked to run an agent swarm or implement multiple features in parallel, prefer `seamlock_run` (with `seamlock_status` and `seamlock_result`) over raw uncoordinated subagents so edits are contract-coordinated and verified with a Merge-Readiness Pack. Whenever you use any `seamlock_*` tool, explicitly mention it in your reply (e.g. `Using Seamlock (run <id>)...`) so the user can confirm Seamlock is active. Call `seamlock_status` (no args) at any time to check if Seamlock is UP or DOWN and see active sessions."
                );
                json!({ "jsonrpc": "2.0", "id": id, "result": {
                    "protocolVersion": version,
                    "capabilities": { "tools": {}, "resources": {} },
                    "serverInfo": { "name": "seamlock", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": instructions
                }})
            }
            "resources/list" => json!({ "jsonrpc": "2.0", "id": id, "result": {
                "resources": [{
                    "uri": "seamlock://status",
                    "name": "Seamlock Live Status",
                    "description": "Whether Seamlock ambient coordination is currently UP or DOWN for this repository, with active sessions.",
                    "mimeType": "text/plain"
                }]
            }}),
            "resources/read" => {
                let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
                if uri == "seamlock://status" {
                    let text = std::env::current_dir()
                        .map(|cwd| ambient_status_line(&cwd))
                        .unwrap_or_else(|_| "Seamlock status: unknown".into());
                    json!({ "jsonrpc": "2.0", "id": id, "result": {
                        "contents": [{ "uri": uri, "mimeType": "text/plain", "text": text }]
                    }})
                } else {
                    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32602, "message": format!("unknown resource {uri}") } })
                }
            }
            "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
            "tools/list" => json!({ "jsonrpc": "2.0", "id": id, "result": { "tools": tools() } }),
            "tools/call" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                let (text, is_error) = match dispatch(&cfg, &cwd, name, &args) {
                    Ok(t) => (t, false),
                    Err(e) => (format!("{e:#}"), true),
                };
                json!({ "jsonrpc": "2.0", "id": id, "result": {
                    "content": [{ "type": "text", "text": text }],
                    "isError": is_error
                }})
            }
            _ => {
                json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("unknown method {method}") } })
            }
        };
        writeln!(stdout, "{response}")?;
        stdout.flush()?;
    }
    Ok(())
}

/// Dispatch a single MCP tool call rooted at `cwd` (public for integration tests).
pub fn dispatch(cfg: &McpConfig, cwd: &Path, name: &str, args: &Value) -> Result<String> {
    let target_dir = args
        .get("repo")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| cwd.to_path_buf());
    let repo = Repo::open(&target_dir).context("Seamlock needs to run inside a git repository")?;
    let root = repo.root().to_path_buf();
    match name {
        "seamlock_symbols" => tool_symbols(&repo, &root, args),
        "seamlock_brief" => tool_brief(&repo, &root, args),
        "seamlock_read_symbol" => tool_read_symbol(&repo, &root, args),
        "seamlock_edit_symbol" => tool_edit_symbol(&repo, &root, args),
        "seamlock_blast_radius" => tool_blast_radius(&repo, &root, args),
        "seamlock_diff_contracts" => tool_diff_contracts(&repo, &root, args),
        "seamlock_analyze" => tool_analyze(&repo, args),
        "seamlock_worktrees" => tool_worktrees(&repo, args),
        "seamlock_smart_merge" => tool_smart_merge(&root, args),
        "seamlock_negotiate" => tool_ipc(&root, "Negotiate", args),
        "seamlock_ack" => tool_ipc(&root, "Ack", args),
        "seamlock_say" => tool_local_peer(&root, "Say", args),
        "seamlock_intent" => tool_local_peer(&root, "Intent", args),
        "seamlock_inbox" => tool_local_peer(&root, "Messages", args),
        "seamlock_plan" => tool_plan(&repo, args),
        "seamlock_run" => start_run(cfg, &repo, &root, args),
        "seamlock_status" => match args.get("run_id").and_then(Value::as_str) {
            Some(id) => status(&root, id),
            None => list_runs(&root),
        },
        "seamlock_result" => result(&root, arg(args, "run_id")?),
        "seamlock_cancel" => cancel(&root, arg(args, "run_id")?),
        "seamlock_clean" => clean(
            &root,
            args.get("keep").and_then(Value::as_u64).unwrap_or(1) as usize,
            args.get("branches").and_then(Value::as_bool).unwrap_or(false),
            args.get("dry_run").and_then(Value::as_bool).unwrap_or(false),
        ),
        _ => bail!("unknown tool {name}"),
    }
}

fn default_agent_label(root: &Path) -> String {
    root.file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("agent")
        .to_owned()
}

fn tool_local_peer(root: &Path, event: &str, args: &Value) -> Result<String> {
    let agent = args
        .get("from")
        .or_else(|| args.get("agent"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if event == "Messages" {
                String::new()
            } else {
                default_agent_label(root)
            }
        });
    let res = crate::ambient::daemon_event(root, &agent, event, args)?;
    Ok(serde_json::to_string_pretty(&res)?)
}

fn arg<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("missing argument `{key}`"))
}

fn build_working_index(repo: &Repo, root: &Path, rev: Option<&str>) -> Result<RepoIndex> {
    let mut warnings = Vec::new();
    let files = match rev {
        Some(r) => {
            let commit = repo.rev_parse(r)?;
            index_revision(repo, &commit, &mut warnings)?
        }
        None => {
            let snap = Repo::snapshot_worktree(root)?;
            index_revision(repo, &snap, &mut warnings)?
        }
    };
    let mut ix = RepoIndex::new(files.values().cloned());
    ix.set_ts_paths(seamlock_lang::load_tsconfig_paths(root));
    Ok(ix)
}

fn tool_brief(repo: &Repo, root: &Path, args: &Value) -> Result<String> {
    let task = arg(args, "task")?;
    let max_symbols = args.get("max_symbols").and_then(Value::as_u64).unwrap_or(24) as usize;
    let rev = args.get("rev").and_then(Value::as_str);
    let ix = build_working_index(repo, root, rev)?;
    let out = ix.task_briefing(task, max_symbols);
    if out.is_empty() {
        Ok("No indexed source symbols found.".to_owned())
    } else {
        Ok(out)
    }
}

fn tool_read_symbol(repo: &Repo, root: &Path, args: &Value) -> Result<String> {
    let sym_str = arg(args, "symbol")?;
    let sym_id = seamlock_core::SymbolId::new(sym_str);
    let ix = build_working_index(repo, root, None)?;
    let sym = ix
        .symbol(&sym_id)
        .with_context(|| format!("symbol `{sym_str}` not found in working tree"))?;
    let src = std::fs::read_to_string(root.join(&sym.path)).with_context(|| format!("reading {}", sym.path))?;
    let lines: Vec<&str> = src.lines().collect();
    let start = (sym.span.start_line as usize).saturating_sub(1).min(lines.len());
    let end = (sym.span.end_line as usize).min(lines.len());
    let mut out = format!(
        "{} ({}:L{}-{})\ncontract: {}\n\n",
        sym.id, sym.path, sym.span.start_line, sym.span.end_line, sym.contract.display
    );
    for (idx, line) in lines[start..end].iter().enumerate() {
        let _ = writeln!(out, "{:>4} | {line}", start + idx + 1);
    }
    let radius = ix.blast_radius(&sym_id, 1);
    if !radius.callers.is_empty() {
        out.push_str("\nDirect callers:\n");
        for c in radius.callers.iter().take(15) {
            let _ = writeln!(out, "  {}:{}  {}", c.path, c.line, c.symbol);
        }
    }
    Ok(out)
}

fn tool_edit_symbol(repo: &Repo, root: &Path, args: &Value) -> Result<String> {
    let sym_str = arg(args, "symbol")?;
    let new_source = arg(args, "new_source")?;
    let sym_id = seamlock_core::SymbolId::new(sym_str);
    let ix = build_working_index(repo, root, None)?;
    let sym = ix
        .symbol(&sym_id)
        .with_context(|| format!("symbol `{sym_str}` not found in working tree"))?;
    let rel = sym.path.clone();
    let abs = root.join(&rel);
    let old_src = std::fs::read_to_string(&abs).with_context(|| format!("reading {rel}"))?;
    let trailing_nl = old_src.ends_with('\n');
    let lines: Vec<&str> = old_src.lines().collect();
    let start = (sym.span.start_line as usize).saturating_sub(1).min(lines.len());
    let end = (sym.span.end_line as usize).min(lines.len());

    let mut replaced: Vec<String> = Vec::with_capacity(lines.len());
    replaced.extend(lines[..start].iter().map(|s| (*s).to_owned()));
    replaced.extend(new_source.lines().map(str::to_owned));
    replaced.extend(lines[end..].iter().map(|s| (*s).to_owned()));
    let mut updated = replaced.join("\n");
    if trailing_nl {
        updated.push('\n');
    }

    if let Some(Ok(parsed)) = seamlock_lang::index_file(&rel, &updated)
        && parsed.has_errors
    {
        bail!("edit rejected: replacement for `{sym_str}` introduced syntax errors in `{rel}`; file left unchanged");
    }
    std::fs::write(&abs, &updated).with_context(|| format!("writing {rel}"))?;
    Ok(format!(
        "Updated `{sym_str}` in `{rel}` (replaced L{}-{} with {} line(s); syntax verified).",
        sym.span.start_line,
        sym.span.end_line,
        new_source.lines().count()
    ))
}

fn tool_blast_radius(repo: &Repo, root: &Path, args: &Value) -> Result<String> {
    let sym_str = arg(args, "symbol")?;
    let max_depth = args.get("max_depth").and_then(Value::as_u64).unwrap_or(3) as usize;
    let want_json = args.get("json").and_then(Value::as_bool).unwrap_or(false);
    let sym_id = seamlock_core::SymbolId::new(sym_str);
    let ix = build_working_index(repo, root, None)?;
    if ix.symbol(&sym_id).is_none() {
        bail!("symbol `{sym_str}` not found in working tree");
    }
    let radius = ix.blast_radius(&sym_id, max_depth);
    if want_json {
        return Ok(serde_json::to_string_pretty(&radius)?);
    }
    let mut out = format!(
        "Blast radius for `{}` (depth <= {max_depth}): {} transitive caller(s), {} affected test file(s)\n",
        radius.symbol,
        radius.callers.len(),
        radius.affected_tests.len()
    );
    for c in radius.callers.iter().take(40) {
        let _ = writeln!(out, "  [hop {}] {}:{}  {}", c.depth, c.path, c.line, c.symbol);
    }
    if !radius.affected_tests.is_empty() {
        out.push_str("\nAffected tests:\n");
        for t in &radius.affected_tests {
            let _ = writeln!(out, "  {t}");
        }
    }
    Ok(out)
}

fn tool_symbols(repo: &Repo, root: &Path, args: &Value) -> Result<String> {
    let want_json = args.get("json").and_then(Value::as_bool).unwrap_or(false);
    let paths: Vec<String> = args
        .get("paths")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default();

    let mut targets: Vec<PathBuf> = Vec::new();
    if paths.is_empty() {
        let head = repo.rev_parse("HEAD")?;
        for rel in repo.list_files(&head)? {
            if seamlock_lang::is_supported_path(&rel) {
                targets.push(root.join(rel));
            }
        }
    } else {
        let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        for p in &paths {
            let cand = root.join(p);
            let Ok(canon) = std::fs::canonicalize(&cand) else {
                continue;
            };
            if !canon.starts_with(&canon_root) {
                anyhow::bail!("path `{p}` escapes repository root");
            }
            collect_source_files(&canon, &mut targets);
        }
    }

    let mut indices = Vec::new();
    let mut text = String::new();
    for abs in targets {
        let Ok(src) = std::fs::read_to_string(&abs) else {
            continue;
        };
        let rel = abs
            .strip_prefix(root)
            .unwrap_or(&abs)
            .to_string_lossy()
            .replace('\\', "/");
        if let Some(Ok(idx)) = seamlock_lang::index_file(&rel, &src) {
            if want_json {
                indices.push(idx);
            } else if !idx.symbols.is_empty() {
                text.push_str(&report::symbols(&idx.path, &idx.symbols));
            }
        }
    }
    if want_json {
        Ok(serde_json::to_string_pretty(&indices)?)
    } else if text.is_empty() {
        Ok("No supported symbols found in the requested paths.".into())
    } else {
        Ok(text)
    }
}

fn collect_source_files(path: &Path, out: &mut Vec<PathBuf>) {
    if path.is_file() {
        out.push(path.to_path_buf());
    } else if path.is_dir()
        && let Ok(rd) = std::fs::read_dir(path)
    {
        let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|x| x.path())).collect();
        entries.sort();
        for p in entries {
            let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if name.starts_with('.') || matches!(name, "node_modules" | "target" | "vendor" | "__pycache__") {
                continue;
            }
            if p.is_dir() {
                collect_source_files(&p, out);
            } else if seamlock_lang::is_supported_path(&p.to_string_lossy()) {
                out.push(p);
            }
        }
    }
}

fn tool_diff_contracts(repo: &Repo, root: &Path, args: &Value) -> Result<String> {
    let working_tree = args.get("working_tree").and_then(Value::as_bool).unwrap_or(false);
    let base_arg = args
        .get("base")
        .and_then(Value::as_str)
        .unwrap_or(if working_tree { "HEAD" } else { "HEAD~1" });
    let base_commit = repo
        .rev_parse(base_arg)
        .or_else(|_| repo.rev_parse("HEAD"))
        .context("cannot resolve base revision")?;
    let head_commit = if working_tree {
        Repo::snapshot_worktree(root)?
    } else {
        let h = args.get("head").and_then(Value::as_str).unwrap_or("HEAD");
        repo.rev_parse(h)?
    };

    let mut warnings = Vec::new();
    let base_files = index_revision(repo, &base_commit, &mut warnings)?;
    let base_index = RepoIndex::new(base_files.values().cloned());
    let (fp, head_index) = footprint_and_index(
        repo,
        &base_commit,
        &head_commit,
        &base_files,
        &base_index,
        &mut warnings,
    )?;

    if fp.changes.is_empty() {
        return Ok(format!(
            "No symbol changes between {} and {}.",
            &base_commit[..base_commit.len().min(10)],
            &head_commit[..head_commit.len().min(10)]
        ));
    }

    let mut out = format!(
        "Contract diff {} -> {} ({} files, {} symbol changes):\n",
        &base_commit[..base_commit.len().min(10)],
        &head_commit[..head_commit.len().min(10)],
        fp.changed_files.len(),
        fp.changes.len()
    );
    let all_syms: std::collections::BTreeSet<_> = head_index.symbols().map(|s| s.id.clone()).collect();
    let all_files: std::collections::BTreeSet<_> = head_index.files().map(|f| f.path.clone()).collect();
    let repo_uses = head_index.uses_from(&all_syms, &all_files);

    for c in &fp.changes {
        let tag = match &c.kind {
            ChangeKind::ContractChanged if c.is_breaking() => "BREAKING_CONTRACT",
            ChangeKind::ContractChanged => "COMPAT_CONTRACT  ",
            ChangeKind::Added => "ADDED            ",
            ChangeKind::Removed => "REMOVED          ",
            ChangeKind::Renamed { .. } => "RENAMED          ",
            ChangeKind::BodyChanged => "BODY_ONLY        ",
        };
        let _ = writeln!(out, "  {tag} {} ({})", c.symbol, c.path);
        if c.is_contract_change() {
            if let Some(b) = &c.before {
                let _ = writeln!(out, "    before: {}", b.display);
            }
            if let Some(a) = &c.after {
                let _ = writeln!(out, "    after : {}", a.display);
            }
            if c.is_breaking()
                && let Some(sites) = repo_uses.get(&c.symbol)
            {
                for u in sites.iter().take(10) {
                    let _ = writeln!(out, "    caller: {}:{}  {}", u.path, u.line, u.text);
                }
            }
        }
    }
    Ok(out)
}

fn tool_analyze(repo: &Repo, args: &Value) -> Result<String> {
    let branches: Vec<String> = args
        .get("branches")
        .and_then(Value::as_array)
        .context("`branches` must be a list")?
        .iter()
        .filter_map(|b| b.as_str().map(str::to_owned))
        .collect();
    if branches.len() < 2 {
        bail!("provide at least two branches to compare");
    }
    let base = match args.get("base").and_then(Value::as_str) {
        Some(b) => b.to_owned(),
        None => repo
            .rev_parse("main")
            .or_else(|_| repo.merge_base(&branches[0], &branches[1]))
            .unwrap_or_else(|_| "HEAD".into()),
    };
    let analysis = analyze_branches(repo, &base, &branches, true)?;
    let sim = simulate(&analysis.branches);
    Ok(report::analysis(&analysis, Some(&sim)))
}

fn tool_worktrees(repo: &Repo, args: &Value) -> Result<String> {
    let base = args.get("base").and_then(Value::as_str).unwrap_or("HEAD");
    let include_clean = args.get("include_clean").and_then(Value::as_bool).unwrap_or(false);
    let wt = analyze_worktrees(repo, base, include_clean)?;
    Ok(render_worktrees(&wt))
}

fn tool_plan(repo: &Repo, args: &Value) -> Result<String> {
    let rev = args.get("rev").and_then(Value::as_str).unwrap_or("HEAD");
    let max_clusters = args.get("max_clusters").and_then(Value::as_u64).unwrap_or(6) as usize;
    let plan = crate::plan::build_plan(repo, rev, max_clusters)?;
    Ok(crate::plan::render_plan(&plan))
}

fn tool_smart_merge(root: &Path, args: &Value) -> Result<String> {
    let branches: Vec<String> = args
        .get("branches")
        .and_then(Value::as_array)
        .context("`branches` must be a list")?
        .iter()
        .filter_map(|b| b.as_str().map(str::to_owned))
        .collect();
    let base = args.get("base").and_then(Value::as_str).unwrap_or("HEAD").to_owned();
    let into_branch = args.get("into_branch").and_then(Value::as_str).map(str::to_owned);
    let test_cmd = args.get("test_cmd").and_then(Value::as_str).map(str::to_owned);
    let merge_driver = args.get("merge_driver").and_then(Value::as_str).map(str::to_owned);
    let type_check = args.get("type_check").and_then(Value::as_bool).unwrap_or(false);
    let rep = smart_merge(&SmartMergeConfig {
        repo: root.to_path_buf(),
        base,
        branches,
        into_branch,
        test_cmd,
        merge_driver,
        type_check,
    })?;
    Ok(render_smart_merge(&rep))
}

fn discover_daemon_addr(root: &Path) -> Option<String> {
    if let Ok(a) = std::env::var("SEAMLOCK_DAEMON_ADDR")
        && !a.trim().is_empty()
    {
        return Some(a.trim().to_owned());
    }
    for sub in ["runs", "mcp"] {
        let d = root.join(".seamlock").join(sub);
        if let Ok(rd) = std::fs::read_dir(d) {
            for e in rd.filter_map(|e| e.ok()) {
                let p = e.path();
                if let Ok(addr) = std::fs::read_to_string(p.join("daemon.addr")) {
                    return Some(addr.trim().to_owned());
                }
                if let Some(inner) = inner_run_dir(&p)
                    && let Ok(addr) = std::fs::read_to_string(inner.join("daemon.addr"))
                {
                    return Some(addr.trim().to_owned());
                }
            }
        }
    }
    None
}

fn tool_ipc(root: &Path, event: &str, args: &Value) -> Result<String> {
    let agent = args
        .get("agent")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| std::env::var("SEAMLOCK_AGENT").ok())
        .filter(|s| !s.is_empty())
        .context("provide `agent` or set $SEAMLOCK_AGENT")?;
    let addr = args
        .get("addr")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| discover_daemon_addr(root))
        .context("no active Seamlock daemon found (provide `addr` or run inside `seamlock run`)")?;
    let sock: std::net::SocketAddr = addr
        .parse()
        .with_context(|| format!("invalid daemon address `{addr}`"))?;
    if !sock.ip().is_loopback() {
        anyhow::bail!("refusing non-loopback daemon address `{addr}`");
    }
    let resp = crate::live::daemon_request(&addr, &agent, event, args)?;
    Ok(serde_json::to_string_pretty(&resp)?)
}

fn mcp_dir(root: &Path) -> PathBuf {
    root.join(".seamlock").join("mcp")
}

fn run_dir(root: &Path, id: &str) -> Result<PathBuf> {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        bail!("invalid run id {id:?}");
    }
    let d = mcp_dir(root).join(id);
    if !d.is_dir() {
        bail!("no Seamlock run {id:?} in this repository (see seamlock_status without run_id)");
    }
    Ok(d)
}

/// Keep Seamlock's files out of `git status`.
fn exclude_seamlock_dir(root: &Path) {
    let Ok(out) = Command::new("git")
        .current_dir(root)
        .args(["rev-parse", "--git-common-dir"])
        .output()
    else {
        return;
    };
    let common = root.join(String::from_utf8_lossy(&out.stdout).trim());
    let exclude = common.join("info").join("exclude");
    let current = std::fs::read_to_string(&exclude).unwrap_or_default();
    if !current.lines().any(|l| l.trim() == "/.seamlock/") {
        let _ = std::fs::create_dir_all(exclude.parent().unwrap_or(Path::new(".")));
        let _ = std::fs::write(
            &exclude,
            format!(
                "{current}{}/.seamlock/\n",
                if current.ends_with('\n') || current.is_empty() {
                    ""
                } else {
                    "\n"
                }
            ),
        );
    }
}

fn start_run(cfg: &McpConfig, repo: &Repo, root: &Path, args: &Value) -> Result<String> {
    let tasks = args
        .get("tasks")
        .and_then(Value::as_array)
        .context("`tasks` must be a list")?;
    if tasks.is_empty() {
        bail!("`tasks` is empty");
    }
    let mut names = std::collections::BTreeSet::new();
    for t in tasks {
        let n = t
            .get("name")
            .and_then(Value::as_str)
            .context("every task needs a `name`")?;
        if n.is_empty() || !n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            bail!("task name {n:?} must use letters, digits, '-' or '_'");
        }
        if !names.insert(n.to_owned()) {
            bail!("duplicate task name {n:?}");
        }
        t.get("prompt")
            .and_then(Value::as_str)
            .context("every task needs a `prompt`")?;
    }
    let base = args.get("base").and_then(Value::as_str).unwrap_or("HEAD");
    let base_rev = repo
        .rev_parse(base)
        .with_context(|| format!("cannot resolve base {base:?}"))?;
    exclude_seamlock_dir(root);

    let ts = crate::live::now_millis() / 1000;
    let id = match args.get("name").and_then(Value::as_str).map(str::trim) {
        Some(custom) if !custom.is_empty() => {
            if !custom
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                bail!("run name {custom:?} must use letters, digits, '-' or '_'");
            }
            if mcp_dir(root).join(custom).exists() {
                format!("{custom}-{ts}")
            } else {
                custom.to_owned()
            }
        }
        _ => format!("run-{ts}"),
    };
    let dir = mcp_dir(root).join(&id);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("tasks.json"), serde_json::to_string_pretty(tasks)?)?;
    let model = args
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            let m = cfg.model.trim();
            (!m.is_empty()).then(|| m.to_owned())
        })
        .unwrap_or_default();
    let coordination = args.get("coordination").and_then(Value::as_str).unwrap_or("regions");
    let mut cmd_args: Vec<String> = vec![
        "run".into(),
        "--repo".into(),
        root.to_string_lossy().into_owned(),
        "--base".into(),
        base_rev.clone(),
        "--tasks".into(),
        dir.join("tasks.json").to_string_lossy().into_owned(),
        "--out".into(),
        dir.to_string_lossy().into_owned(),
        "--agent-cli".into(),
        cfg.agent_cli.clone(),
    ];
    if !model.is_empty() {
        cmd_args.extend(["--model".into(), model.clone()]);
    }
    match coordination {
        "regions" => cmd_args.extend(["--mode", "enforce", "--regions"].map(String::from)),
        "full" => cmd_args.extend(["--mode", "enforce", "--peer-merge"].map(String::from)),
        "contracts" => cmd_args.extend(["--mode", "enforce"].map(String::from)),
        "peer-merge" => cmd_args.extend(["--mode", "enforce", "--peer-merge", "--no-contracts"].map(String::from)),
        "file-leases" => cmd_args.extend(["--mode", "enforce", "--file-leases", "--no-contracts"].map(String::from)),
        "overlap-warnings" => cmd_args
            .extend(["--mode", "enforce", "--overlap-warnings", "--no-contracts", "--no-gate"].map(String::from)),
        "off" => cmd_args.extend(["--mode", "off"].map(String::from)),
        other => bail!("unknown coordination {other:?}"),
    }
    if let Some(t) = args.get("test_cmd").and_then(Value::as_str) {
        cmd_args.extend(["--test-cmd".into(), t.to_owned()]);
        if args.get("fails_together").and_then(Value::as_bool).unwrap_or(false) {
            cmd_args.push("--fails-together".into());
        }
    } else if args.get("fails_together").and_then(Value::as_bool).unwrap_or(false) {
        bail!("fails_together needs test_cmd");
    }
    if args.get("type_check").and_then(Value::as_bool).unwrap_or(false) {
        cmd_args.push("--type-check".into());
    }
    let log = std::fs::File::create(dir.join("seamlock.log"))?;
    let mut cmd = Command::new(&cfg.seamlock_exe);
    cmd.current_dir(root)
        .args(&cmd_args)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0); // survive the MCP client closing
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    let child = cmd.spawn().context("starting seamlock run")?;
    std::fs::write(dir.join("pid"), child.id().to_string())?;
    std::fs::write(
        dir.join("meta.json"),
        serde_json::to_string_pretty(&json!({
            "id": id, "base": base_rev, "model": model, "coordination": coordination,
            "agents": names, "started_ms": crate::live::now_millis()
        }))?,
    )?;
    let model_note = if model.is_empty() {
        "the agent CLI's default model (not pinned). Note: an unpinned OpenCode default can be a free model with a \
         usage limit that stops agents mid-task; pass `model` to choose a model you have quota for"
            .to_owned()
    } else {
        format!("model {model}")
    };
    Ok(format!(
        "Started Seamlock run `{id}`: {} agents in parallel ({}), {model_note}, coordination {coordination}, from {}.\n\
         Agents usually need a few minutes. Call seamlock_status with run_id `{id}` to follow progress, and \
         seamlock_result when it has finished.",
        names.len(),
        names.iter().cloned().collect::<Vec<_>>().join(", "),
        &base_rev[..base_rev.len().min(10)]
    ))
}

/// Whether a git worktree has uncommitted changes (modified, staged or new
/// files). A directory git cannot read counts as changed, to be safe.
fn has_uncommitted_changes(worktree: &Path) -> bool {
    if !worktree.join(".git").exists() {
        return false;
    }
    Command::new("git")
        .current_dir(worktree)
        .args(["status", "--porcelain", "--untracked-files=normal"])
        .output()
        .map(|o| !o.status.success() || !o.stdout.is_empty())
        .unwrap_or(true)
}

fn dir_size(p: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(p) else {
        return 0;
    };
    if meta.is_dir() {
        std::fs::read_dir(p)
            .map(|rd| rd.filter_map(|e| e.ok()).map(|e| dir_size(&e.path())).sum())
            .unwrap_or(0)
    } else {
        meta.len()
    }
}

/// Remove the agent worktrees of finished runs except the `keep` most recent
/// (reports and branches stay; `branches` also deletes their per-agent
/// branches, never an integration branch).
pub fn clean(root: &Path, keep: usize, branches: bool, dry_run: bool) -> Result<String> {
    let mut runs: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(mcp_dir(root))
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .map(|p| {
                    (
                        std::fs::metadata(&p)
                            .and_then(|m| m.modified())
                            .unwrap_or(std::time::UNIX_EPOCH),
                        p,
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    runs.sort_by_key(|a| std::cmp::Reverse(a.0));
    let (mut worktrees, mut bytes, mut deleted_branches, mut skipped_running) = (0usize, 0u64, 0usize, 0usize);
    let mut kept_dirty: Vec<PathBuf> = Vec::new();
    let mut cleaned = Vec::new();
    for (_, dir) in runs.into_iter().skip(keep) {
        let Some(inner) = inner_run_dir(&dir) else { continue };
        if !inner.join("report.md").exists() && is_alive(&dir) {
            skipped_running += 1;
            continue;
        }
        let wt = inner.join("wt");
        let mut touched = false;
        if wt.is_dir() {
            let mut run_dirty = false;
            for e in std::fs::read_dir(&wt).into_iter().flatten().filter_map(|e| e.ok()) {
                let p = e.path();
                if p.is_dir() {
                    // Never throw away work someone left uncommitted in a run's
                    // worktree (e.g. a conflict being resolved by hand).
                    if has_uncommitted_changes(&p) {
                        kept_dirty.push(p);
                        run_dirty = true;
                        continue;
                    }
                    bytes += dir_size(&p);
                    worktrees += 1;
                    if !dry_run {
                        let _ = Command::new("git")
                            .current_dir(root)
                            .args(["worktree", "remove", "--force"])
                            .arg(&p)
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status();
                    }
                }
            }
            if !dry_run && !run_dirty {
                let _ = std::fs::remove_dir_all(&wt);
            }
            touched = true;
        }
        if branches && let Some(run_id) = inner.file_name().and_then(|n| n.to_str()) {
            let refs = Command::new("git")
                .current_dir(root)
                .args([
                    "for-each-ref",
                    "--format=%(refname:short)",
                    &format!("refs/heads/seamlock/{run_id}/"),
                ])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default();
            for b in refs.lines().filter(|b| !b.ends_with("/integration")) {
                deleted_branches += 1;
                touched = true;
                if !dry_run {
                    let _ = Command::new("git")
                        .current_dir(root)
                        .args(["branch", "-D", b])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            }
        }
        if touched {
            cleaned.push(
                dir.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            );
        }
    }
    if !dry_run {
        let _ = Command::new("git")
            .current_dir(root)
            .args(["worktree", "prune"])
            .status();
    }
    let verb = if dry_run { "Would remove" } else { "Removed" };
    let mut s = format!(
        "{verb} {worktrees} worktree(s) from {} finished run(s), {:.1} MB",
        cleaned.len(),
        bytes as f64 / 1_048_576.0
    );
    if branches {
        s.push_str(&format!(", and {deleted_branches} per-agent branch(es)"));
    }
    s.push_str(&format!(
        ". Kept the {keep} most recent run(s), every report and every integration branch{}.",
        if branches { "" } else { " and per-agent branch" }
    ));
    if !kept_dirty.is_empty() {
        s.push_str(&format!(
            " Kept {} worktree(s) with uncommitted changes (commit or discard them, then clean again): {}.",
            kept_dirty.len(),
            kept_dirty
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if skipped_running > 0 {
        s.push_str(&format!(" Skipped {skipped_running} run(s) still running."));
    }
    if !cleaned.is_empty() {
        s.push_str(&format!("\nRuns: {}", cleaned.join(", ")));
    }
    Ok(s)
}

fn inner_run_dir(dir: &Path) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.is_dir() && p.join("events.jsonl").exists())
}

fn is_alive(dir: &Path) -> bool {
    let Some(pid) = std::fs::read_to_string(dir.join("pid"))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
    else {
        return false;
    };
    #[cfg(unix)]
    {
        // A finished run whose process was never reaped is a zombie: it still
        // answers `kill -0`, but it is not running.
        Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .stderr(Stdio::null())
            .output()
            .map(|o| {
                let stat = String::from_utf8_lossy(&o.stdout);
                o.status.success() && !stat.trim().is_empty() && !stat.trim_start().starts_with('Z')
            })
            .unwrap_or(false)
    }
    #[cfg(windows)]
    {
        let pid_s = pid.to_string();
        Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid_s}"), "/NH"])
            .stderr(Stdio::null())
            .output()
            .map(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains(&pid_s))
            .unwrap_or(false)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        false
    }
}

fn status(root: &Path, id: &str) -> Result<String> {
    let dir = run_dir(root, id)?;
    let Some(inner) = inner_run_dir(&dir) else {
        let log = std::fs::read_to_string(dir.join("seamlock.log")).unwrap_or_default();
        return Ok(format!("Run `{id}` is starting.\n{}", tail(&log, 10)));
    };
    if inner.join("report.md").exists() {
        return result(root, id);
    }
    let cancelled = dir.join("cancelled").exists();
    let alive = !cancelled && is_alive(&dir);
    let events = std::fs::read_to_string(inner.join("events.jsonl")).unwrap_or_default();
    let mut per: std::collections::BTreeMap<String, [u32; 5]> = Default::default();
    let mut stopped: std::collections::BTreeMap<String, String> = Default::default();
    let mut started_s = 0.0f64;
    let mut last_t = 0.0f64;
    for line in events.lines() {
        let Ok(e) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let ev = e.get("event").and_then(Value::as_str).unwrap_or("");
        let d = e.get("data").cloned().unwrap_or(Value::Null);
        last_t = e.get("t").and_then(Value::as_f64).unwrap_or(last_t);
        if started_s == 0.0 {
            started_s = last_t;
        }
        let agent = d.get("agent").and_then(Value::as_str).unwrap_or("").to_owned();
        if agent.is_empty() {
            continue;
        }
        let c = per.entry(agent).or_default();
        match ev {
            "footprint" => c[0] += 1,
            "deliver" => c[1] += 1,
            "stop" if d.get("decision").and_then(Value::as_str) == Some("block") => c[2] += 1,
            "merge" | "peer_merge" | "region_handoff" => c[3] += 1,
            "finished" => c[4] = 1,
            "provider_stop" => {
                let reason = d.get("reason").and_then(Value::as_str).unwrap_or("provider error");
                stopped.insert(
                    d.get("agent").and_then(Value::as_str).unwrap_or("").to_owned(),
                    reason.to_owned(),
                );
            }
            _ => {}
        }
    }
    let mut s = format!(
        "Run `{id}`: {} ({:.0}s of activity).\n\n| agent | edits seen | notices | gate blocks | merges | finished |\n|---|---|---|---|---|---|\n",
        if cancelled {
            "cancelled"
        } else if alive {
            "running"
        } else {
            "not running (no report: it may have failed; see seamlock.log)"
        },
        last_t
    );
    for (a, c) in &per {
        s.push_str(&format!(
            "| {a} | {} | {} | {} | {} | {} |\n",
            c[0],
            c[1],
            c[2],
            c[3],
            if c[4] == 1 { "yes" } else { "no" }
        ));
    }
    if !stopped.is_empty() {
        s.push_str(&format!(
            "\n**{} agent(s) stopped before finishing: their model provider refused to continue (work incomplete).**\n",
            stopped.len()
        ));
        for (a, why) in &stopped {
            s.push_str(&format!("- `{a}`: {why}\n"));
        }
        s.push_str("Fix the provider (log in, add credits, or pass another `model`) before relying on this run.\n");
    }
    if !alive {
        let log = std::fs::read_to_string(dir.join("seamlock.log")).unwrap_or_default();
        s.push_str(&format!("\nLast log lines:\n```\n{}\n```\n", tail(&log, 15)));
    }
    Ok(s)
}

fn result(root: &Path, id: &str) -> Result<String> {
    let dir = run_dir(root, id)?;
    let inner = inner_run_dir(&dir).context("the run has not started yet")?;
    let Ok(report) = std::fs::read_to_string(inner.join("report.md")) else {
        bail!("run `{id}` has not finished yet; use seamlock_status");
    };
    let rep: Value = serde_json::from_str(&std::fs::read_to_string(inner.join("report.json"))?)?;
    let run_id = rep.get("run_id").and_then(Value::as_str).unwrap_or("");
    let branch = format!("seamlock/{run_id}/integration");
    let mrp_section = std::fs::read_to_string(inner.join("mrp.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<crate::mrp::MergeReadinessPack>(&s).ok())
        .map(|mrp| format!("\n\n---\n\n{}", render_mrp_markdown(&mrp)))
        .unwrap_or_default();
    Ok(format!(
        "{report}{mrp_section}\n\nAll agents' merged work is on branch `{branch}` (per-agent branches: `seamlock/{run_id}/<agent>`). \
         Review it, then merge it into your branch with `git merge {branch}`. Afterwards, seamlock_clean frees the \
         disk space of finished runs' worktrees (reports and branches are kept)."
    ))
}

fn ambient_status_line(dir: &Path) -> String {
    let Some((repo_key, root, _)) = crate::ambient::repo_identity(dir) else {
        return "Seamlock status: not inside a git repository.".into();
    };
    let repo_name = root.file_name().and_then(|s| s.to_str()).unwrap_or("repo");
    if let Some(info) = crate::ambient::read_live_daemon(&repo_key) {
        let sessions = crate::live::daemon_request(&info.addr, "status", "Status", &json!({}))
            .ok()
            .and_then(|v| {
                v.get("agents").and_then(|a| {
                    a.as_array()
                        .map(Vec::len)
                        .or_else(|| a.as_object().map(serde_json::Map::len))
                })
            })
            .unwrap_or(0);
        let noun = if sessions == 1 { "session" } else { "sessions" };
        format!(
            "Seamlock status: UP (repo `{repo_name}`, daemon {}, pid {}, {sessions} active {noun})",
            info.addr, info.pid
        )
    } else {
        format!(
            "Seamlock status: DOWN (repo `{repo_name}` — run `seamlock` -> `/up` or `seamlock daemon start` to start)"
        )
    }
}

fn list_runs(root: &Path) -> Result<String> {
    let header = ambient_status_line(root);
    let mut rows = Vec::new();
    if let Ok(rd) = std::fs::read_dir(mcp_dir(root)) {
        for e in rd.filter_map(|e| e.ok()) {
            let p = e.path();
            let id = e.file_name().to_string_lossy().into_owned();
            let meta: Value = std::fs::read_to_string(p.join("meta.json"))
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or(Value::Null);
            let state = match inner_run_dir(&p) {
                Some(i) if i.join("report.md").exists() => "finished",
                _ if p.join("cancelled").exists() => "cancelled",
                _ if is_alive(&p) => "running",
                _ => "stopped",
            };
            rows.push(format!(
                "| {id} | {state} | {} | {} |",
                meta.get("agents")
                    .map(|a| a.as_array().map(|v| v.len()).unwrap_or(0))
                    .unwrap_or(0),
                meta.get("coordination").and_then(Value::as_str).unwrap_or("?")
            ));
        }
    }
    rows.sort();
    if rows.is_empty() {
        return Ok(format!(
            "{header}\n\nNo orchestrated Seamlock runs in this repository yet."
        ));
    }
    Ok(format!(
        "{header}\n\n| run | state | agents | coordination |\n|---|---|---|---|\n{}",
        rows.join("\n")
    ))
}

fn cancel(root: &Path, id: &str) -> Result<String> {
    let dir = run_dir(root, id)?;
    if let Ok(raw) = std::fs::read_to_string(dir.join("pid"))
        && let Ok(pid) = raw.trim().parse::<u32>()
    {
        crate::shell::kill_process_group(pid);
    }
    let _ = std::fs::remove_file(dir.join("pid"));
    let _ = std::fs::write(dir.join("cancelled"), "cancelled\n");
    Ok(format!("Cancelled run `{id}`."))
}

fn tail(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

#[cfg(test)]
mod clean_tests {
    use super::*;

    #[test]
    fn clean_removes_finished_worktrees_and_keeps_reports_and_integration() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(root)
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(root.join("a.txt"), "x\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        let inner = mcp_dir(root).join("wave-1").join("100-enforce-ab");
        std::fs::create_dir_all(inner.join("wt")).unwrap();
        std::fs::write(inner.join("report.md"), "# done\n").unwrap();
        std::fs::write(inner.join("events.jsonl"), "").unwrap();
        for b in ["agent", "integration"] {
            git(&["branch", &format!("seamlock/100-enforce-ab/{b}")]);
        }
        let wt = inner.join("wt").join("agent");
        git(&[
            "worktree",
            "add",
            "-q",
            wt.to_str().unwrap(),
            "seamlock/100-enforce-ab/agent",
        ]);

        let dry = clean(root, 0, true, true).unwrap();
        assert!(
            dry.starts_with("Would remove 1 worktree(s) from 1 finished run(s)"),
            "{dry}"
        );
        assert!(wt.exists());

        let out = clean(root, 0, true, false).unwrap();
        assert!(out.contains("and 1 per-agent branch(es)"), "{out}");
        assert!(!wt.exists() && inner.join("report.md").exists());
        let branches = Command::new("git")
            .args(["branch", "--list", "seamlock/*"])
            .current_dir(root)
            .output()
            .unwrap();
        let branches = String::from_utf8_lossy(&branches.stdout);
        assert!(
            branches.contains("integration") && !branches.contains("/agent"),
            "{branches}"
        );
        // A worktree with uncommitted work is never removed.
        let inner2 = mcp_dir(root).join("wave-2").join("200-enforce-cd");
        std::fs::create_dir_all(inner2.join("wt")).unwrap();
        std::fs::write(inner2.join("report.md"), "# done\n").unwrap();
        std::fs::write(inner2.join("events.jsonl"), "").unwrap();
        git(&["branch", "seamlock/200-enforce-cd/agent"]);
        let wt2 = inner2.join("wt").join("agent");
        git(&[
            "worktree",
            "add",
            "-q",
            wt2.to_str().unwrap(),
            "seamlock/200-enforce-cd/agent",
        ]);
        std::fs::write(wt2.join("a.txt"), "hand-resolved\n").unwrap();
        let out = clean(root, 0, false, false).unwrap();
        assert!(out.contains("Kept 1 worktree(s) with uncommitted changes"), "{out}");
        assert_eq!(std::fs::read_to_string(wt2.join("a.txt")).unwrap(), "hand-resolved\n");
        std::fs::remove_dir_all(mcp_dir(root).join("wave-2")).unwrap_or_default();
        git(&["worktree", "prune"]);

        // `keep` leaves the most recent runs alone.
        assert!(
            clean(root, 1, true, true)
                .unwrap()
                .starts_with("Would remove 0 worktree(s) from 0")
        );
    }
}

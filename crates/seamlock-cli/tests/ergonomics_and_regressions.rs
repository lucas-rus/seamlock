//! Regressions and product-ergonomics tests covering:
//! 1. Multi-peer union hand-offs without `a.base` clobbering or phantom contract notices;
//! 2. Live detection and gating of duplicate symbol definitions across non-overlapping lines;
//! 3. `Grep` read tracking, live contract `Negotiate` + explicit `Ack`, and `--file-leases` (B3);
//! 4. MCP tools (`seamlock_symbols`, `seamlock_diff_contracts`, `seamlock_worktrees`, `seamlock_smart_merge`)
//!    and binary bisection of failing branches.

use seamlock_cli::live::{self, Mode, Shared, State};
use seamlock_cli::mcp::{self, McpConfig};
use seamlock_git::Repo;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn post_edit(shared: &Shared, agent: &str, file: &Path) -> String {
    live::handle(
        shared,
        agent,
        "PostToolUse",
        &json!({
            "session_id": format!("s-{agent}"),
            "tool_name": "Edit",
            "tool_input": { "file_path": file.to_string_lossy() }
        }),
    )
    .0
}

fn stop(shared: &Shared, agent: &str) -> Option<String> {
    let (out, _) = live::handle(shared, agent, "Stop", &json!({ "session_id": format!("s-{agent}") }));
    if out.is_empty() {
        return None;
    }
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["decision"], "block");
    Some(v["reason"].as_str().unwrap().to_owned())
}

#[test]
fn multi_peer_union_handoff_preserves_base_and_emits_zero_phantom_notices() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(
        root.join("notify.py"),
        "def send(to: str) -> bool:\n    return bool(to)\n",
    )
    .unwrap();
    fs::write(
        root.join("inlines.py"),
        "class Parser:\n    def base(self) -> int:\n        return 0\n",
    )
    .unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);

    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("HEAD").unwrap();
    let mut st = State::new(
        repo.clone(),
        base.clone(),
        Mode::Enforce,
        None,
        Duration::from_millis(200),
    )
    .unwrap();
    st.regions = true;

    let mut wts = std::collections::BTreeMap::new();
    for name in ["p1", "p2", "consumer", "observer"] {
        let wt = tmp.path().join("wt").join(name);
        repo.worktree_add(&wt, &format!("b/{name}"), &base).unwrap();
        st.add_agent(name, wt.clone(), format!("b/{name}"), "task");
        wts.insert(name, wt);
    }
    let shared: Shared = Arc::new(Mutex::new(st));

    // Observer reads `notify.py` so it subscribes to `notify.send`.
    live::handle(
        &shared,
        "observer",
        "PostToolUse",
        &json!({
            "session_id": "s-observer",
            "tool_name": "Read",
            "tool_input": { "file_path": wts["observer"].join("notify.py").to_string_lossy() }
        }),
    );

    // p1 changes `notify.send` compatibly AND appends `m1` to `inlines.py`, then finishes.
    fs::write(
        wts["p1"].join("notify.py"),
        "def send(to: str, urgent: bool = False) -> bool:\n    return bool(to)\n",
    )
    .unwrap();
    post_edit(&shared, "p1", &wts["p1"].join("notify.py"));
    fs::write(
        wts["p1"].join("inlines.py"),
        "class Parser:\n    def base(self) -> int:\n        return 0\n\n    def m1(self) -> int:\n        return 1\n",
    )
    .unwrap();
    post_edit(&shared, "p1", &wts["p1"].join("inlines.py"));
    assert_eq!(stop(&shared, "p1"), None);

    // Drain observer's initial notice from p1.
    let _ = live::handle(
        &shared,
        "observer",
        "PostToolUse",
        &json!({
            "session_id": "s-observer",
            "tool_name": "Read",
            "tool_input": { "file_path": wts["observer"].join("inlines.py").to_string_lossy() }
        }),
    );

    // p2 appends `m2` at the exact same end-of-file spot in `inlines.py`, then finishes
    // (receiving p1's `m1` via union hand-off).
    fs::write(
        wts["p2"].join("inlines.py"),
        "class Parser:\n    def base(self) -> int:\n        return 0\n\n    def m2(self) -> int:\n        return 2\n",
    )
    .unwrap();
    post_edit(&shared, "p2", &wts["p2"].join("inlines.py"));
    let p2_handoff = stop(&shared, "p2").expect("p2 receives p1 union hand-off");
    assert!(p2_handoff.contains("`p1`"), "{p2_handoff}");
    assert_eq!(stop(&shared, "p2"), None);

    // Now consumer appends `m3` at the exact same spot in `inlines.py` and stops:
    // Seamlock must merge p1 + p2 cleanly WITHOUT clobbering `a.base` or falsely
    // attributing `p1`'s `notify.send` contract change to `consumer`!
    fs::write(
        wts["consumer"].join("inlines.py"),
        "class Parser:\n    def base(self) -> int:\n        return 0\n\n    def m3(self) -> int:\n        return 3\n",
    )
    .unwrap();
    post_edit(&shared, "consumer", &wts["consumer"].join("inlines.py"));
    let c_handoff = stop(&shared, "consumer").expect("consumer receives union hand-off");
    assert!(c_handoff.contains("both additions are kept"), "{c_handoff}");
    assert_eq!(stop(&shared, "consumer"), None);

    let final_inlines = fs::read_to_string(wts["consumer"].join("inlines.py")).unwrap();
    assert!(
        final_inlines.contains("def m1") && final_inlines.contains("def m2") && final_inlines.contains("def m3"),
        "{final_inlines}"
    );

    // Observer must have ZERO phantom notices in its outbox!
    let obs_after = live::handle(
        &shared,
        "observer",
        "PostToolUse",
        &json!({
            "session_id": "s-observer",
            "tool_name": "Read",
            "tool_input": { "file_path": wts["observer"].join("inlines.py").to_string_lossy() }
        }),
    )
    .0;
    assert!(obs_after.is_empty(), "expected zero phantom notices, got: {obs_after}");
}

#[test]
fn duplicate_symbol_definitions_across_non_overlapping_lines_are_gated() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    let base_src = concat!(
        "class InlineParser:\n",
        "    def parse_text(self):\n",
        "        return 't'\n",
        "\n",
        "    def parse_Middle(self):\n",
        "        return 'm'\n",
        "\n",
        "    def parse_end(self):\n",
        "        return 'e'\n",
    );
    fs::write(root.join("inlines.py"), base_src).unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);

    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("HEAD").unwrap();
    let mut st = State::new(
        repo.clone(),
        base.clone(),
        Mode::Enforce,
        None,
        Duration::from_millis(100),
    )
    .unwrap();
    st.regions = true;

    let wt1 = tmp.path().join("wt/escapes");
    let wt2 = tmp.path().join("wt/images");
    repo.worktree_add(&wt1, "b/escapes", &base).unwrap();
    repo.worktree_add(&wt2, "b/images", &base).unwrap();
    st.add_agent("escapes", wt1.clone(), "b/escapes".into(), "escapes");
    st.add_agent("images", wt2.clone(), "b/images".into(), "images");
    let shared: Shared = Arc::new(Mutex::new(st));

    // `escapes` inserts `parse_backslash` near the top; `images` inserts `parse_backslash` at the bottom.
    // Textually, git merge-tree would merge these cleanly and produce duplicate methods!
    let src1 = base_src.replace(
        "    def parse_text(self):\n        return 't'\n",
        "    def parse_text(self):\n        return 't'\n\n    def parse_backslash(self):\n        return '\\\\'\n",
    );
    fs::write(wt1.join("inlines.py"), &src1).unwrap();
    assert!(post_edit(&shared, "escapes", &wt1.join("inlines.py")).is_empty());
    assert_eq!(stop(&shared, "escapes"), None);

    let src2 = format!("{base_src}\n    def parse_backslash(self):\n        return 'dup'\n");
    fs::write(wt2.join("inlines.py"), &src2).unwrap();
    let notice = post_edit(&shared, "images", &wt2.join("inlines.py"));
    assert!(
        notice.contains("duplicate symbol") && notice.contains("InlineParser.parse_backslash"),
        "expected immediate duplicate symbol notice, got: {notice}"
    );

    let block = stop(&shared, "images").expect("must block duplicate symbol at finish gate");
    assert!(block.contains("InlineParser.parse_backslash"), "{block}");

    // Renaming `images`'s helper clears the contention immediately.
    let src2_fixed = format!("{base_src}\n    def parse_image_escape(self):\n        return 'ok'\n");
    fs::write(wt2.join("inlines.py"), &src2_fixed).unwrap();
    post_edit(&shared, "images", &wt2.join("inlines.py"));
    assert_eq!(stop(&shared, "images"), None);
}

#[test]
fn grep_reads_negotiation_ack_and_file_leases_work_live() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(
        root.join("api.py"),
        "def charge_card(amount: int) -> bool:\n    return amount > 0\n",
    )
    .unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);

    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("HEAD").unwrap();
    let mut st = State::new(
        repo.clone(),
        base.clone(),
        Mode::Enforce,
        None,
        Duration::from_millis(50),
    )
    .unwrap();
    st.file_leases = true;
    let wt_a = tmp.path().join("wt/a");
    let wt_b = tmp.path().join("wt/b");
    repo.worktree_add(&wt_a, "b/a", &base).unwrap();
    repo.worktree_add(&wt_b, "b/b", &base).unwrap();
    st.add_agent("a", wt_a.clone(), "b/a".into(), "billing");
    st.add_agent("b", wt_b.clone(), "b/b".into(), "checkout");
    let shared: Shared = Arc::new(Mutex::new(st));

    // Agent `b` discovers `charge_card` via Grep (without Read!).
    live::handle(
        &shared,
        "b",
        "PostToolUse",
        &json!({
            "session_id": "s-b",
            "tool_name": "Grep",
            "tool_input": { "pattern": "charge_card" }
        }),
    );

    // Agent `a` modifies `charge_card` signature -> acquires contract lease + file lease on `api.py`.
    fs::write(
        wt_a.join("api.py"),
        "def charge_card(amount: int, currency: str) -> bool:\n    return amount > 0 and bool(currency)\n",
    )
    .unwrap();
    post_edit(&shared, "a", &wt_a.join("api.py"));

    // Agent `b` sends a contract negotiation proposal to `a` and gets routed cleanly.
    let (neg_out, code) = live::handle(
        &shared,
        "b",
        "Negotiate",
        &json!({ "symbol": "api.charge_card", "proposal": "default currency='USD' so callers stay compatible" }),
    );
    assert_eq!(code, 0);
    let neg_v: Value = serde_json::from_str(&neg_out).unwrap();
    assert_eq!(neg_v["routed_to"], "a");

    // Agent `a` receives `b`'s negotiation proposal on its next tool call!
    let a_ctx = live::handle(
        &shared,
        "a",
        "PostToolUse",
        &json!({
            "session_id": "s-a",
            "tool_name": "Read",
            "tool_input": { "file_path": wt_a.join("api.py").to_string_lossy() }
        }),
    )
    .0;
    assert!(
        a_ctx.contains("contract negotiation") && a_ctx.contains("currency='USD'"),
        "{a_ctx}"
    );

    // Because `file_leases` is enabled, if `b` also edits `api.py` while `a` holds the lease, `b` is warned & gated.
    fs::write(
        wt_b.join("api.py"),
        "def charge_card(amount: int) -> bool:\n    return amount >= 1\n",
    )
    .unwrap();
    let b_warn = post_edit(&shared, "b", &wt_b.join("api.py"));
    assert!(b_warn.contains("file lease held"), "{b_warn}");
    let b_block = stop(&shared, "b").expect("blocked by exclusive file lease");
    assert!(b_block.contains("Exclusive file leases"), "{b_block}");

    // Explicit Ack clears stale state on `b`.
    let (ack_out, ack_code) = live::handle(&shared, "b", "Ack", &json!({ "symbol": "api.charge_card" }));
    assert_eq!(ack_code, 0);
    assert!(ack_out.contains("acknowledged"));
}

#[test]
fn mcp_tools_worktrees_and_smart_merge_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(
        root.join("calc.py"),
        "def add(x: int, y: int) -> int:\n    return x + y\n",
    )
    .unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);

    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("HEAD").unwrap();

    // Create two worktrees that both append new functions to `calc.py`, where
    // `wt_b` breaks a test (`assert sub(5, 3) == 2`) so smart_merge bisects `b/sub`!
    let wt_mul = tmp.path().join("wt_mul");
    let wt_sub = tmp.path().join("wt_sub");
    repo.worktree_add(&wt_mul, "b/mul", &base).unwrap();
    repo.worktree_add(&wt_sub, "b/sub", &base).unwrap();

    fs::write(
        wt_mul.join("calc.py"),
        "def add(x: int, y: int) -> int:\n    return x + y\n\n\ndef mul(x: int, y: int) -> int:\n    return x * y\n",
    )
    .unwrap();
    fs::write(
        wt_sub.join("calc.py"),
        "def add(x: int, y: int) -> int:\n    return x + y\n\n\ndef sub(x: int, y: int) -> int:\n    return x + y\n",
    )
    .unwrap();

    let cfg = McpConfig {
        agent_cli: "opencode".into(),
        model: "test".into(),
        seamlock_exe: PathBuf::from("seamlock"),
    };

    // 1. `seamlock_symbols` inspects contracts concisely without bodies.
    let syms = mcp::dispatch(&cfg, &root, "seamlock_symbols", &json!({ "paths": ["calc.py"] })).unwrap();
    assert!(
        syms.contains("calc.add") && syms.contains("def add(x: int, y: int) -> int"),
        "{syms}"
    );

    // 2. `seamlock_worktrees` snapshots dirty uncommitted worktrees in memory and reports auto-unionability!
    let wts_out = mcp::dispatch(&cfg, &root, "seamlock_worktrees", &json!({ "base": "HEAD" })).unwrap();
    assert!(wts_out.contains("b/mul") && wts_out.contains("b/sub"), "{wts_out}");
    assert!(wts_out.contains("auto-unionable"), "{wts_out}");

    // Commit both worktrees and run `seamlock_diff_contracts` + `seamlock_smart_merge`.
    git(&wt_mul, &["commit", "-q", "-a", "-m", "mul"]);
    git(&wt_sub, &["commit", "-q", "-a", "-m", "sub"]);

    let diff_out = mcp::dispatch(
        &cfg,
        &root,
        "seamlock_diff_contracts",
        &json!({ "base": "main", "head": "b/mul" }),
    )
    .unwrap();
    assert!(
        diff_out.contains("ADDED") && diff_out.contains("calc.mul"),
        "{diff_out}"
    );

    // 3. `seamlock_smart_merge` union-merges `b/mul` and `b/sub` cleanly and bisects `b/sub` as the test culprit!
    let test_cmd = if cfg!(windows) {
        r#"python -c "import calc; assert calc.mul(2, 3) == 6; assert (not hasattr(calc, 'sub')) or calc.sub(5, 3) == 2""#
    } else {
        "python3 -c 'import calc; assert calc.mul(2, 3) == 6; assert (not hasattr(calc, \"sub\")) or calc.sub(5, 3) == 2'"
    };
    let merge_out = mcp::dispatch(
        &cfg,
        &root,
        "seamlock_smart_merge",
        &json!({
            "base": "main",
            "branches": ["b/mul", "b/sub"],
            "into_branch": "merged-out",
            "test_cmd": test_cmd
        }),
    )
    .unwrap();
    assert!(merge_out.contains("Verified insertion-union merges"), "{merge_out}");
    assert!(
        merge_out.contains("Post-merge contract conformance: PASS"),
        "{merge_out}"
    );
    assert!(merge_out.contains("Bisected culprit branch: `b/sub`"), "{merge_out}");
    assert!(
        !merge_out.contains("Updated branch: `merged-out`"),
        "failing test suite must not advance --into branch: {merge_out}"
    );
    let rev_ok = Command::new("git")
        .args(["rev-parse", "--verify", "merged-out"])
        .current_dir(&root)
        .status()
        .unwrap()
        .success();
    assert!(!rev_ok, "merged-out branch should not be created when tests fail");

    // A test command that cannot run at all is nobody's fault.
    let merge_out = mcp::dispatch(
        &cfg,
        &root,
        "seamlock_smart_merge",
        &json!({ "base": "main", "branches": ["b/mul", "b/sub"], "test_cmd": "no-such-program-here -q" }),
    )
    .unwrap();
    assert!(!merge_out.contains("Bisected culprit"), "{merge_out}");
    assert!(
        merge_out.contains("Test suite: FAIL") && merge_out.contains("without any of the branches"),
        "{merge_out}"
    );
}

#[test]
fn early_read_and_grep_before_any_edit_record_symbols_and_trigger_notices() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(
        root.join("email.py"),
        "def send_email(to: str, body: str) -> bool:\n    return True\n",
    )
    .unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);

    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("HEAD").unwrap();
    let wt_a = tmp.path().join("wt_a");
    let wt_b = tmp.path().join("wt_b");
    let wt_c = tmp.path().join("wt_c");
    repo.worktree_add(&wt_a, "b/a", &base).unwrap();
    repo.worktree_add(&wt_b, "b/b", &base).unwrap();
    repo.worktree_add(&wt_c, "b/c", &base).unwrap();

    let mut st = State::new(repo, base, Mode::Enforce, None, Duration::from_secs(5)).unwrap();
    st.add_agent("a", wt_a.clone(), "b/a".into(), "update send_email");
    st.add_agent("b", wt_b.clone(), "b/b".into(), "read email.py first");
    st.add_agent("c", wt_c.clone(), "b/c".into(), "grep send_email first");
    let shared: Shared = Arc::new(Mutex::new(st));

    // Both `b` (Read) and `c` (Grep) inspect `email.py` BEFORE anyone edits anything.
    live::handle(
        &shared,
        "b",
        "PostToolUse",
        &json!({
            "tool_name": "Read",
            "tool_input": { "file_path": wt_b.join("email.py").to_string_lossy() }
        }),
    );
    live::handle(
        &shared,
        "c",
        "PostToolUse",
        &json!({
            "tool_name": "Grep",
            "tool_input": { "pattern": "send_email", "path": wt_c.join("email.py").to_string_lossy() }
        }),
    );

    // Now `a` makes a breaking contract change to `send_email`.
    fs::write(
        wt_a.join("email.py"),
        "def send_email(to: str, body: str, *, user_id: int) -> bool:\n    return True\n",
    )
    .unwrap();
    live::handle(
        &shared,
        "a",
        "PostToolUse",
        &json!({
            "tool_name": "Edit",
            "tool_input": { "file_path": wt_a.join("email.py").to_string_lossy() }
        }),
    );

    // Both early reader `b` and early grepper `c` must receive notices on their next tool use.
    let (b_out, _) = live::handle(
        &shared,
        "b",
        "PostToolUse",
        &json!({ "tool_name": "Read", "tool_input": { "file_path": wt_b.join("email.py").to_string_lossy() } }),
    );
    let (c_out, _) = live::handle(
        &shared,
        "c",
        "PostToolUse",
        &json!({ "tool_name": "Read", "tool_input": { "file_path": wt_c.join("email.py").to_string_lossy() } }),
    );
    assert!(
        b_out.contains("send_email"),
        "early Read before first Edit must trigger notice: {b_out}"
    );
    assert!(
        c_out.contains("send_email"),
        "early Grep before first Edit must trigger notice: {c_out}"
    );
}

#[test]
fn render_smart_merge_never_prints_pass_when_contract_violations_exist() {
    use seamlock_cli::mrp::{SmartMergeReport, render_smart_merge};
    let report = SmartMergeReport {
        base: "main".into(),
        base_commit: "0123456789abcdef".into(),
        order: vec!["a".into(), "b".into()],
        merged_commit: Some("fedcba9876543210".into()),
        into_branch: Some("out".into()),
        clean_merges: vec!["a".into(), "b".into()],
        union_merges: Default::default(),
        conflicts: Default::default(),
        post_merge_violations: vec!["auth.py:3 calls email.send_email: missing required argument `user_id`".into()],
        parse_errors: Vec::new(),
        type_check: None,
        tests_passed: Some(true),
        tests_output_tail: String::new(),
        bisected_culprit: None,
        rationale: Vec::new(),
        analysis_summary: Default::default(),
    };
    let rendered = render_smart_merge(&report);
    assert!(rendered.contains("Post-merge contract violations:"), "{rendered}");
    assert!(
        !rendered.contains("Post-merge contract conformance: PASS"),
        "must not print PASS when violations exist: {rendered}"
    );
    assert!(
        !rendered.contains("Updated branch: `out`"),
        "must not claim branch updated when violations exist: {rendered}"
    );
}

#[test]
fn file_existence_leases_detect_and_gate_modify_delete_conflicts() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("legacy.py"), "def old():\n    return 1\n").unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);

    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("HEAD").unwrap();
    let wt_a = tmp.path().join("wt_a");
    let wt_b = tmp.path().join("wt_b");
    repo.worktree_add(&wt_a, "b/a", &base).unwrap();
    repo.worktree_add(&wt_b, "b/b", &base).unwrap();

    let mut st = State::new(repo, base, Mode::Enforce, None, Duration::from_millis(60)).unwrap();
    st.add_agent("a", wt_a.clone(), "b/a".into(), "delete legacy module");
    st.add_agent("b", wt_b.clone(), "b/b".into(), "patch legacy module");
    let shared: Shared = Arc::new(Mutex::new(st));

    // Agent `a` (rank 0) deletes `legacy.py`.
    fs::remove_file(wt_a.join("legacy.py")).unwrap();
    post_edit(&shared, "a", &wt_a.join("legacy.py"));

    // Agent `b` (rank 1) edits `legacy.py` -> gets immediate file-existence notice.
    fs::write(wt_b.join("legacy.py"), "def old():\n    return 2\n").unwrap();
    let b_notice = post_edit(&shared, "b", &wt_b.join("legacy.py"));
    assert!(
        b_notice.contains("file-existence conflict") && b_notice.contains("legacy.py"),
        "expected modify/delete notice, got: {b_notice}"
    );

    // While `a` is still running, `b` is held at the finish gate (waits, then blocks).
    let b_wait = stop(&shared, "b").expect("b must be blocked while deleter `a` is running");
    assert!(
        b_wait.contains("file-existence conflict") && b_wait.contains("legacy.py"),
        "{b_wait}"
    );

    // Owner `a` finishes unimpeded.
    assert_eq!(stop(&shared, "a"), None);

    // After `a` finishes, `b` (in contracts-only mode) is still blocked until it drops its edit to deleted `legacy.py`.
    let b_block = stop(&shared, "b").expect("b must be blocked against finished deleter `a`");
    assert!(
        b_block.contains("deleted by finished agent `a`") && b_block.contains("legacy.py"),
        "{b_block}"
    );

    // Once `b` removes its edit (restores base or deletes the file to align with `a`), `b` finishes cleanly.
    fs::remove_file(wt_b.join("legacy.py")).unwrap();
    post_edit(&shared, "b", &wt_b.join("legacy.py"));
    assert_eq!(stop(&shared, "b"), None);
}

#[test]
fn file_existence_leases_detect_and_gate_add_add_conflicts() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("README.md"), "# base\n").unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);

    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("HEAD").unwrap();
    let wt_a = tmp.path().join("wt_a");
    let wt_b = tmp.path().join("wt_b");
    repo.worktree_add(&wt_a, "b/a", &base).unwrap();
    repo.worktree_add(&wt_b, "b/b", &base).unwrap();

    let mut st = State::new(repo, base, Mode::Enforce, None, Duration::from_millis(60)).unwrap();
    st.add_agent("a", wt_a.clone(), "b/a".into(), "add config and helper");
    st.add_agent("b", wt_b.clone(), "b/b".into(), "also add config and helper");
    let shared: Shared = Arc::new(Mutex::new(st));

    // `a` claims first-creator leases for both non-code (`config.json`) and code (`helper.py`).
    fs::write(wt_a.join("config.json"), "{\"v\": 1}\n").unwrap();
    fs::write(wt_a.join("helper.py"), "def f1():\n    return 1\n").unwrap();
    post_edit(&shared, "a", &wt_a.join("config.json"));

    // `b` creates the exact same paths (even with disjoint symbol names in `helper.py`!).
    fs::write(wt_b.join("config.json"), "{\"v\": 2}\n").unwrap();
    fs::write(wt_b.join("helper.py"), "def f2():\n    return 2\n").unwrap();
    let b_notice = post_edit(&shared, "b", &wt_b.join("config.json"));
    assert!(
        b_notice.contains("config.json") && b_notice.contains("helper.py"),
        "expected add/add notices for both non-code and code files, got: {b_notice}"
    );

    // First creator `a` finishes cleanly.
    assert_eq!(stop(&shared, "a"), None);

    // Late creator `b` is gated until it renames both colliding paths.
    let b_block = stop(&shared, "b").expect("b must be blocked on add/add lease conflict");
    assert!(
        b_block.contains("config.json") && b_block.contains("helper.py"),
        "{b_block}"
    );

    // Rename `b`'s newly created files to distinct paths -> clears gate.
    fs::rename(wt_b.join("config.json"), wt_b.join("config_b.json")).unwrap();
    fs::rename(wt_b.join("helper.py"), wt_b.join("helper_b.py")).unwrap();
    post_edit(&shared, "b", &wt_b.join("config_b.json"));
    assert_eq!(stop(&shared, "b"), None);
}

#[test]
fn pre_tool_use_warns_before_conflicting_edits_and_symbol_mcp_tools_work() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(
        root.join("calc.py"),
        "def add(x: int, y: int) -> int:\n    return x + y\n\n\ndef mul(x: int, y: int) -> int:\n    return x * y\n",
    )
    .unwrap();
    fs::write(
        root.join("app.py"),
        "from calc import add\n\ndef run() -> int:\n    return add(1, 2)\n",
    )
    .unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);

    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("HEAD").unwrap();
    let wt_a = tmp.path().join("wt_a");
    let wt_b = tmp.path().join("wt_b");
    repo.worktree_add(&wt_a, "b/a", &base).unwrap();
    repo.worktree_add(&wt_b, "b/b", &base).unwrap();

    let mut st = State::new(repo, base, Mode::Enforce, None, Duration::from_millis(60)).unwrap();
    st.add_agent("a", wt_a.clone(), "b/a".into(), "update add signature");
    st.add_agent("b", wt_b.clone(), "b/b".into(), "edit calc");
    let shared: Shared = Arc::new(Mutex::new(st));

    // Agent `a` makes a breaking contract edit to `calc.add` -> holds active contract lease.
    fs::write(
        wt_a.join("calc.py"),
        "def add(x: int, y: int, z: int) -> int:\n    return x + y + z\n\n\ndef mul(x: int, y: int) -> int:\n    return x * y\n",
    )
    .unwrap();
    post_edit(&shared, "a", &wt_a.join("calc.py"));

    // Editing a *disjoint* symbol (`calc.mul`) in `calc.py` must NOT trigger a
    // spurious PreToolUse interruption!
    let (disjoint_out, code) = live::handle(
        &shared,
        "b",
        "PreToolUse",
        &json!({
            "tool_name": "Edit",
            "tool_input": {
                "file_path": wt_b.join("calc.py").to_string_lossy(),
                "old_string": "def mul(x: int, y: int) -> int:\n    return x * y"
            }
        }),
    );
    assert_eq!(code, 0);
    assert!(
        disjoint_out.is_empty(),
        "disjoint symbol edit must not trigger PreToolUse warning, got: {disjoint_out}"
    );

    // Before `b` edits `calc.add` in `calc.py`, `PreToolUse` warns immediately about `a`'s active lease!
    let (pre_out, code) = live::handle(
        &shared,
        "b",
        "PreToolUse",
        &json!({
            "tool_name": "Edit",
            "tool_input": {
                "file_path": wt_b.join("calc.py").to_string_lossy(),
                "old_string": "def add(x: int, y: int) -> int:\n    return x + y"
            }
        }),
    );
    assert_eq!(code, 0);
    assert!(
        pre_out.contains("seamlock pre-write") && pre_out.contains("calc.add") && pre_out.contains("`a`"),
        "expected PreToolUse lease warning, got: {pre_out}"
    );

    // Verify new MCP tools: `seamlock_brief`, `seamlock_read_symbol`, `seamlock_edit_symbol`, `seamlock_blast_radius`.
    let cfg = McpConfig {
        agent_cli: "opencode".into(),
        model: "test".into(),
        seamlock_exe: PathBuf::from("seamlock"),
    };
    let brief = mcp::dispatch(&cfg, &root, "seamlock_brief", &json!({ "task": "update add in calc" })).unwrap();
    assert!(brief.contains("calc.py") && brief.contains("def add"), "{brief}");

    let read_sym = mcp::dispatch(&cfg, &root, "seamlock_read_symbol", &json!({ "symbol": "calc.add" })).unwrap();
    assert!(
        read_sym.contains("return x + y") && read_sym.contains("app.run"),
        "{read_sym}"
    );

    let blast = mcp::dispatch(&cfg, &root, "seamlock_blast_radius", &json!({ "symbol": "calc.add" })).unwrap();
    assert!(blast.contains("app.run"), "{blast}");

    // Syntax-breaking symbol edit must be rejected without modifying the file.
    let bad_edit = mcp::dispatch(
        &cfg,
        &root,
        "seamlock_edit_symbol",
        &json!({ "symbol": "calc.mul", "new_source": "def mul(x: int, y: int -> int:\n    return x * y" }),
    );
    assert!(bad_edit.is_err(), "syntax-breaking edit must be rejected");

    // Valid symbol edit replaces ONLY `calc.mul` cleanly.
    let ok_edit = mcp::dispatch(
        &cfg,
        &root,
        "seamlock_edit_symbol",
        &json!({ "symbol": "calc.mul", "new_source": "def mul(x: int, y: int) -> int:\n    return x * y * 1" }),
    )
    .unwrap();
    assert!(ok_edit.contains("Updated `calc.mul`"), "{ok_edit}");
    let after_src = fs::read_to_string(root.join("calc.py")).unwrap();
    assert!(
        after_src.contains("return x * y * 1") && after_src.contains("return x + y"),
        "{after_src}"
    );
}

#[test]
fn ambient_mode_auto_registers_sessions_across_worktrees_and_installs_hooks() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(
        root.join("calc.py"),
        "def add(x: int, y: int) -> int:\n    return x + y\n",
    )
    .unwrap();
    fs::write(
        root.join("app.py"),
        "from calc import add\n\ndef run():\n    return add(1, 2)\n",
    )
    .unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);
    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("HEAD").unwrap();
    let wt_a = dir.path().join("wt_a");
    let wt_b = dir.path().join("wt_b");
    repo.worktree_add(&wt_a, "ambient-a", &base).unwrap();
    repo.worktree_add(&wt_b, "ambient-b", &base).unwrap();

    // Both linked worktrees and the main repo must resolve to the exact same `repo_key`.
    let (key_root, _, _) = seamlock_cli::ambient::repo_identity(&root).unwrap();
    let (key_a, _, _) = seamlock_cli::ambient::repo_identity(&wt_a).unwrap();
    let (key_b, _, _) = seamlock_cli::ambient::repo_identity(&wt_b).unwrap();
    assert_eq!(key_root, key_a);
    assert_eq!(key_root, key_b);

    // Ambient daemon with ZERO pre-registered agents dynamically registers
    // standalone sessions on their first hook event and warns peers before write.
    let mut st = State::new(repo, base, Mode::Enforce, None, Duration::from_secs(10)).unwrap();
    st.ambient = true;
    st.contracts = true;
    st.regions = true;
    st.enforce_gate = false;
    let shared = Arc::new(Mutex::new(st));

    fs::write(
        wt_a.join("calc.py"),
        "def add(x: int, y: int, z: int) -> int:\n    return x + y + z\n",
    )
    .unwrap();
    live::handle(
        &shared,
        "session-alpha",
        "PostToolUse",
        &json!({
            "cwd": wt_a.to_string_lossy(),
            "tool_name": "Edit",
            "tool_input": { "file_path": wt_a.join("calc.py").to_string_lossy() }
        }),
    );

    let (pre_out, code) = live::handle(
        &shared,
        "session-beta",
        "PreToolUse",
        &json!({
            "cwd": wt_b.to_string_lossy(),
            "tool_name": "Edit",
            "tool_input": { "file_path": wt_b.join("calc.py").to_string_lossy() }
        }),
    );
    assert_eq!(code, 0);
    assert!(
        pre_out.contains("seamlock pre-write") && pre_out.contains("calc.add") && pre_out.contains("`session-alpha`"),
        "expected ambient PreToolUse warning across worktrees, got: {pre_out}"
    );
    assert!(shared.lock().unwrap().agents.contains_key("session-alpha"));
    assert!(shared.lock().unwrap().agents.contains_key("session-beta"));

    // Ambient `UserPromptSubmit` returns a prompt-scoped PageRank briefing + active peer session.
    let (brief_out, brief_code) = live::handle(
        &shared,
        "session-beta",
        "UserPromptSubmit",
        &json!({
            "cwd": wt_b.to_string_lossy(),
            "prompt": "update add in calc.py"
        }),
    );
    assert_eq!(brief_code, 0);
    assert!(
        brief_out.contains("UserPromptSubmit") && brief_out.contains("calc.py") && brief_out.contains("session-alpha"),
        "expected ambient UserPromptSubmit briefing with peer list, got: {brief_out}"
    );

    // Hook installer writes idempotent Claude Code settings without clobbering existing keys,
    // Cursor hooks.json, and valid OpenCode ambient plugin JS.
    let claude_settings = dir.path().join("settings.json");
    fs::write(&claude_settings, r#"{"theme":"dark","hooks":{"Notification":[]}}"#).unwrap();
    seamlock_cli::setup::write_claude_ambient_hooks(&claude_settings, "/usr/local/bin/seamlock").unwrap();
    seamlock_cli::setup::write_claude_ambient_hooks(&claude_settings, "/usr/local/bin/seamlock").unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&fs::read_to_string(&claude_settings).unwrap()).unwrap();
    assert_eq!(parsed["theme"], "dark");
    assert_eq!(parsed["hooks"]["UserPromptSubmit"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["hooks"]["PreToolUse"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["hooks"]["PostToolUse"].as_array().unwrap().len(), 1);

    let cursor_hooks = dir.path().join("hooks.json");
    seamlock_cli::setup::write_cursor_ambient_hooks(&cursor_hooks, "/usr/local/bin/seamlock").unwrap();
    seamlock_cli::setup::write_cursor_ambient_hooks(&cursor_hooks, "/usr/local/bin/seamlock").unwrap();
    let cparsed: serde_json::Value = serde_json::from_str(&fs::read_to_string(&cursor_hooks).unwrap()).unwrap();
    assert_eq!(cparsed["hooks"]["beforeSubmitPrompt"].as_array().unwrap().len(), 1);
    assert_eq!(cparsed["hooks"]["preToolUse"].as_array().unwrap().len(), 1);
    assert_eq!(cparsed["hooks"]["postToolUse"].as_array().unwrap().len(), 1);

    let oc_plugin = dir.path().join("seamlock-ambient.js");
    seamlock_cli::setup::install_opencode_ambient_plugin(&oc_plugin, "/usr/local/bin/seamlock").unwrap();
    let oc_js = fs::read_to_string(&oc_plugin).unwrap();
    assert!(
        oc_js.contains("/usr/local/bin/seamlock")
            && oc_js.contains("execute.before")
            && oc_js.contains("UserPromptSubmit")
    );
}

#[test]
fn with_shared_history_an_identical_copy_of_a_peers_new_symbol_is_not_a_duplicate() {
    // After live hand-offs an agent's tree holds its peers' new code. A copy
    // identical to what the definer has is the definer's code, not a second
    // definition; a different definition under the same name still is one.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("app.py"), "def main():\n    return 0\n").unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);
    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("HEAD").unwrap();
    let mut st = State::new(
        repo.clone(),
        base.clone(),
        Mode::Enforce,
        None,
        Duration::from_millis(100),
    )
    .unwrap();
    st.shared_history = true;
    let shared: Shared = Arc::new(Mutex::new(st));
    let mut wts = Vec::new();
    for name in ["events", "admin", "other"] {
        let wt = tmp.path().join(format!("wt/{name}"));
        repo.worktree_add(&wt, &format!("b/{name}"), &base).unwrap();
        shared
            .lock()
            .unwrap()
            .add_agent(name, wt.clone(), format!("b/{name}"), name);
        wts.push(wt);
    }
    let events_src = "def add_event(title, date):\n    return {'title': title, 'date': date}\n";
    fs::write(wts[0].join("events.py"), events_src).unwrap();
    assert!(post_edit(&shared, "events", &wts[0].join("events.py")).is_empty());

    // `admin` received events.py through a hand-off: identical, no notice.
    fs::write(wts[1].join("events.py"), events_src).unwrap();
    let notice = post_edit(&shared, "admin", &wts[1].join("events.py"));
    assert!(
        !notice.contains("duplicate symbol"),
        "identical hand-off copy flagged: {notice}"
    );

    // `other` wrote its own, different add_event: a real duplicate.
    fs::write(wts[2].join("events.py"), "def add_event(title):\n    return title\n").unwrap();
    let notice = post_edit(&shared, "other", &wts[2].join("events.py"));
    assert!(
        notice.contains("duplicate symbol") && notice.contains("add_event"),
        "real duplicate missed: {notice}"
    );
}

/// Ambient sessions in two worktrees that both got the same new code from
/// `main` after the daemon started: that code is nobody's new work, so it is
/// not a duplicate between them (a different definition still is). A session
/// whose worktree is removed leaves the daemon.
#[test]
fn ambient_sessions_in_worktrees_do_not_flag_code_they_both_inherited() {
    let run = |shared_history: bool| -> (String, String, Shared, PathBuf) {
        let tmp = tempfile::tempdir().unwrap().keep();
        let root = tmp.join("repo");
        fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        fs::write(root.join("app.py"), "def main():\n    return 0\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "base"]);
        let repo = Repo::open(&root).unwrap();
        // The daemon starts here...
        let daemon_base = repo.rev_parse("HEAD").unwrap();
        let mut st = seamlock_cli::ambient::ambient_state(repo.clone(), daemon_base, None).unwrap();
        st.shared_history = shared_history;
        let shared: Shared = Arc::new(Mutex::new(st));
        // ...then a shared branch gains a helper, and two worktrees branch off
        // it (the main checkout stays put, so only shared history relates them).
        git(&root, &["checkout", "-q", "-b", "shared"]);
        fs::write(root.join("util.py"), "def helper(x):\n    return x * 2\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "helper"]);
        let head = repo.rev_parse("HEAD").unwrap();
        git(&root, &["checkout", "-q", "main"]);
        let wt_a = tmp.join("wt-a");
        let wt_b = tmp.join("wt-b");
        repo.worktree_add(&wt_a, "feat-a", &head).unwrap();
        repo.worktree_add(&wt_b, "feat-b", &head).unwrap();
        fs::write(wt_a.join("a.py"), "def alpha():\n    return 1\n").unwrap();
        let out_a = post_edit(&shared, "session-a", &wt_a.join("a.py"));
        fs::write(wt_b.join("b.py"), "def beta():\n    return 2\n").unwrap();
        let out_b = post_edit(&shared, "session-b", &wt_b.join("b.py"));
        (format!("{out_a}\n{out_b}"), head, shared, wt_b)
    };

    // Without the shared-history rule the inherited helper looks like both sessions' new code.
    let (without, _, _, _) = run(false);
    assert!(without.contains("duplicate symbol"), "control: {without}");

    let (with, _, shared, wt_b) = run(true);
    assert!(!with.contains("duplicate symbol"), "inherited code flagged: {with}");

    // Two sessions each writing their own new function of the same name is
    // still a real duplicate.
    let wt_a = wt_b.with_file_name("wt-a");
    fs::write(wt_a.join("c.py"), "def gamma():\n    return 'a'\n").unwrap();
    post_edit(&shared, "session-a", &wt_a.join("c.py"));
    fs::write(wt_b.join("c.py"), "def gamma(x):\n    return x\n").unwrap();
    let out = post_edit(&shared, "session-b", &wt_b.join("c.py"));
    assert!(
        out.contains("duplicate symbol") && out.contains("gamma"),
        "real duplicate missed: {out}"
    );
    let status = live::handle(&shared, "status", "Status", &json!({})).0;
    assert!(status.contains("session-b"), "{status}");

    // Removing a session's worktree ends the session.
    fs::remove_dir_all(&wt_b).unwrap();
    let status = live::handle(&shared, "status", "Status", &json!({})).0;
    assert!(!status.contains("session-b"), "{status}");
    assert!(status.contains("session-a"), "{status}");
}

/// A repository whose ambient daemon started at `daemon_base`, with the
/// engine's settings and contract changes published at once.
fn ambient_repo(files: &[(&str, &str)]) -> (PathBuf, Repo, Shared) {
    let tmp = tempfile::tempdir().unwrap().keep();
    let root = tmp.join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    for (p, s) in files {
        fs::create_dir_all(root.join(p).parent().unwrap()).unwrap();
        fs::write(root.join(p), s).unwrap();
    }
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);
    let repo = Repo::open(&root).unwrap();
    let daemon_base = repo.rev_parse("HEAD").unwrap();
    let mut st = seamlock_cli::ambient::ambient_state(repo.clone(), daemon_base, None).unwrap();
    st.publish_debounce = Duration::ZERO;
    (root, repo, Arc::new(Mutex::new(st)))
}

/// One-sided history: `main` changed a contract after the daemon started, and
/// only one session's branch has that commit. The change is main's, not the
/// session's work in progress, so the other session is not told that session
/// changed it (or is gated on it).
#[test]
fn ambient_main_commits_after_the_daemon_started_are_nobodys_work() {
    let (root, repo, shared) = ambient_repo(&[("app.py", "def run(x):\n    return x\n")]);
    let old = repo.rev_parse("HEAD").unwrap();
    fs::write(root.join("app.py"), "def run(x, y):\n    return x + y\n").unwrap();
    git(&root, &["commit", "-q", "-am", "main: run takes y"]);
    let new = repo.rev_parse("HEAD").unwrap();
    let tmp = root.parent().unwrap().to_path_buf();
    let (wt_a, wt_b) = (tmp.join("wt-a"), tmp.join("wt-b"));
    repo.worktree_add(&wt_a, "feat-a", &new).unwrap();
    repo.worktree_add(&wt_b, "feat-b", &old).unwrap();

    fs::write(
        wt_b.join("b.py"),
        "from app import run\n\n\ndef go():\n    return run(1)\n",
    )
    .unwrap();
    post_edit(&shared, "session-b", &wt_b.join("b.py"));
    fs::write(wt_a.join("a.py"), "def alpha():\n    return 1\n").unwrap();
    let out_a = post_edit(&shared, "session-a", &wt_a.join("a.py"));
    let out_b = post_edit(&shared, "session-b", &wt_b.join("b.py"));
    assert!(
        !out_a.contains("app.run"),
        "session-a told about main's change: {out_a}"
    );
    assert!(
        !out_b.contains("app.run"),
        "main's change attributed to session-a: {out_b}"
    );

    // A contract change session-a really makes is still announced.
    fs::write(wt_a.join("app.py"), "def run(x, y, z):\n    return x + y + z\n").unwrap();
    post_edit(&shared, "session-a", &wt_a.join("app.py"));
    let out_b = post_edit(&shared, "session-b", &wt_b.join("b.py"));
    assert!(
        out_b.contains("app.run") && out_b.contains("session-a"),
        "real change missed: {out_b}"
    );
}

/// A file that briefly does not parse (an agent mid-edit) does not make its
/// symbols look removed, so no false "removed" contract is published to peers
/// or to sessions that join later.
#[test]
fn ambient_a_file_that_briefly_does_not_parse_does_not_remove_its_symbols() {
    let net = "pub fn first() -> i32 {\n    1\n}\n\npub fn second(a: i32) -> i32 {\n    a\n}\n\npub fn third(a: i32) -> i32 {\n    a\n}\n";
    let (root, repo, shared) = ambient_repo(&[
        ("src/lib.rs", "pub mod net;\npub mod app;\n"),
        ("src/net.rs", net),
        ("src/app.rs", "pub fn idle() {}\n"),
    ]);
    let head = repo.rev_parse("HEAD").unwrap();
    let tmp = root.parent().unwrap().to_path_buf();
    let (wt_a, wt_b, wt_c) = (tmp.join("wt-a"), tmp.join("wt-b"), tmp.join("wt-c"));
    for (wt, br) in [(&wt_a, "feat-a"), (&wt_b, "feat-b"), (&wt_c, "feat-c")] {
        repo.worktree_add(wt, br, &head).unwrap();
    }
    let uses = "use crate::net::third;\n\npub fn go() -> i32 {\n    third(1)\n}\n";
    fs::write(wt_b.join("src/app.rs"), uses).unwrap();
    post_edit(&shared, "session-b", &wt_b.join("src/app.rs"));
    // Mid-edit: an unclosed block comment hides every symbol after it from the parser.
    let broken = net.replacen("    1\n", "    /* explain\n    1\n", 1);
    fs::write(wt_a.join("src/net.rs"), &broken).unwrap();
    let out_a = post_edit(&shared, "session-a", &wt_a.join("src/net.rs"));
    let out_b = post_edit(&shared, "session-b", &wt_b.join("src/app.rs"));
    assert!(
        !out_b.contains("net."),
        "half-written file removed its symbols: {out_b}"
    );
    assert!(!out_a.contains("net."), "{out_a}");

    // Fixed again: a session that starts using `third` later hears nothing stale.
    fs::write(wt_a.join("src/net.rs"), net.replace("    1\n", "    11\n")).unwrap();
    post_edit(&shared, "session-a", &wt_a.join("src/net.rs"));
    fs::write(wt_c.join("src/app.rs"), uses).unwrap();
    let out_c = post_edit(&shared, "session-c", &wt_c.join("src/app.rs"));
    assert!(!out_c.contains("net.third"), "stale contract for `third`: {out_c}");
}

/// A session that really removed a function and then put it back: peers told
/// of the removal hear it is back, and a session that starts using it later is
/// not told it was removed.
#[test]
fn ambient_a_contract_change_that_is_undone_is_withdrawn() {
    let lib = "def keep():\n    return 0\n\n\ndef third(a):\n    return a\n";
    let (root, repo, shared) = ambient_repo(&[("lib.py", lib)]);
    let head = repo.rev_parse("HEAD").unwrap();
    let tmp = root.parent().unwrap().to_path_buf();
    let (wt_a, wt_b, wt_c) = (tmp.join("wt-a"), tmp.join("wt-b"), tmp.join("wt-c"));
    for (wt, br) in [(&wt_a, "feat-a"), (&wt_b, "feat-b"), (&wt_c, "feat-c")] {
        repo.worktree_add(wt, br, &head).unwrap();
    }
    fs::write(
        wt_b.join("b.py"),
        "from lib import third\n\n\ndef go():\n    return third(1)\n",
    )
    .unwrap();
    post_edit(&shared, "session-b", &wt_b.join("b.py"));

    fs::write(wt_a.join("lib.py"), "def keep():\n    return 0\n").unwrap();
    post_edit(&shared, "session-a", &wt_a.join("lib.py"));
    let out_b = post_edit(&shared, "session-b", &wt_b.join("b.py"));
    assert!(out_b.contains("lib.third"), "the real removal is announced: {out_b}");

    // Put back (with a new body): b hears it is back; a newcomer hears nothing.
    fs::write(wt_a.join("lib.py"), lib.replace("return a\n", "return a  # back\n")).unwrap();
    post_edit(&shared, "session-a", &wt_a.join("lib.py"));
    let out_b = post_edit(&shared, "session-b", &wt_b.join("b.py"));
    assert!(
        out_b.contains("lib.third") && out_b.contains("def third(a)"),
        "b not told it is back: {out_b}"
    );
    fs::write(
        wt_c.join("c.py"),
        "from lib import third\n\n\ndef c():\n    return third(2)\n",
    )
    .unwrap();
    let out_c = post_edit(&shared, "session-c", &wt_c.join("c.py"));
    assert!(
        !out_c.contains("lib.third"),
        "newcomer told of a withdrawn change: {out_c}"
    );
}

/// Rust lint and documentation attributes do not change a function's contract
/// for callers; a parameter change still does.
#[test]
fn ambient_a_rust_lint_attribute_is_not_a_contract_change() {
    let net = "pub fn post(x: i32) -> i32 {\n    x\n}\n";
    let (root, repo, shared) = ambient_repo(&[
        ("src/lib.rs", "pub mod net;\npub mod app;\n"),
        ("src/net.rs", net),
        ("src/app.rs", "pub fn idle() {}\n"),
    ]);
    let head = repo.rev_parse("HEAD").unwrap();
    let tmp = root.parent().unwrap().to_path_buf();
    let (wt_a, wt_b) = (tmp.join("wt-a"), tmp.join("wt-b"));
    repo.worktree_add(&wt_a, "feat-a", &head).unwrap();
    repo.worktree_add(&wt_b, "feat-b", &head).unwrap();
    fs::write(
        wt_b.join("src/app.rs"),
        "use crate::net::post;\n\npub fn go() -> i32 {\n    post(1)\n}\n",
    )
    .unwrap();
    post_edit(&shared, "session-b", &wt_b.join("src/app.rs"));

    let attrs = "#[allow(clippy::result_large_err)]\n#[inline]\n#[must_use]\n/// Docs.\n#[doc = \"more\"]\n";
    fs::write(wt_a.join("src/net.rs"), format!("{attrs}{net}")).unwrap();
    let out_a = post_edit(&shared, "session-a", &wt_a.join("src/net.rs"));
    let out_b = post_edit(&shared, "session-b", &wt_b.join("src/app.rs"));
    assert!(
        !out_b.contains("contract change"),
        "lint attribute is breaking: {out_b}"
    );
    assert!(!out_a.contains("contract change"), "{out_a}");

    fs::write(
        wt_a.join("src/net.rs"),
        format!("{attrs}pub fn post(x: i64) -> i32 {{\n    x as i32\n}}\n"),
    )
    .unwrap();
    post_edit(&shared, "session-a", &wt_a.join("src/net.rs"));
    let out_b = post_edit(&shared, "session-b", &wt_b.join("src/app.rs"));
    assert!(
        out_b.contains("BREAKING") && out_b.contains("post"),
        "real change missed: {out_b}"
    );
}

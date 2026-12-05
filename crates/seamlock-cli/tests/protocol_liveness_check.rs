//! End-to-end 3-agent cross-layer (contract + region) deadlock-freedom test.
//!
//! Exercises a real 3-agent circular dependency across BOTH coherence layers
//! on a real git repository with zero mocked wait state:
//! - `a0` (rank 0) uses `mod_c.api` (broken by `a2`) -> contract dependency `a0 -> a2`
//! - `a2` (rank 2) edits overlapping lines in `shared_bc.py` owned by `a1` -> live `regions::gate` wait `a2 -> a1`
//! - `a1` (rank 1) edits overlapping lines in `shared_ab.py` owned by `a0` -> live `regions::gate` wait `a1 -> a0`
//!
//! Spawns real concurrent `Stop` calls for `a2` and `a1` (populating the real
//! cross-layer waits-for graph via `regions::gate`), then verifies that `a0`'s
//! `Stop` call detects the 3-agent cycle via `State::may_wait` and breaks it
//! immediately with `wait: false` instead of livelocking under `silent_waits`.

use seamlock_cli::live::{self, Mode, Shared, State};
use seamlock_git::Repo;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(ok.success(), "git {args:?}");
}

#[test]
fn three_agent_cross_layer_contract_and_region_cycle_breaks_at_lowest_rank() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    std::fs::write(root.join("mod_c.py"), "def api(x: int) -> int:\n    return x\n").unwrap();
    std::fs::write(
        root.join("use_c.py"),
        "from mod_c import api\n\ndef run() -> int:\n    return api(1)\n",
    )
    .unwrap();
    std::fs::write(root.join("shared_ab.py"), "VAL_AB = 0\n").unwrap();
    std::fs::write(root.join("shared_bc.py"), "VAL_BC = 0\n").unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);

    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("HEAD").unwrap();

    // 4s wait budget: long enough for a1/a2 to sit in `waiting` while a0 probes,
    // short enough for the test to finish cleanly in ~4s.
    let mut st = State::new(repo.clone(), base.clone(), Mode::Enforce, None, Duration::from_secs(4)).unwrap();
    st.regions = true;
    st.silent_waits = true;

    let mut wts: BTreeMap<&str, PathBuf> = BTreeMap::new();
    for name in ["a0", "a1", "a2"] {
        let wt = tmp.path().join(format!("wt_{name}"));
        repo.worktree_add(&wt, &format!("b/{name}"), &base).unwrap();
        st.add_agent(name, wt.clone(), format!("b/{name}"), "task");
        wts.insert(name, wt);
    }
    let shared: Shared = Arc::new(Mutex::new(st));

    let edit = |agent: &str, file: &str, content: &str| {
        let p = wts[agent].join(file);
        std::fs::write(&p, content).unwrap();
        live::handle(
            &shared,
            agent,
            "PostToolUse",
            &json!({ "tool_name": "Edit", "tool_input": { "file_path": p.to_string_lossy() } }),
        );
    };

    // a0 edits `use_c.py` (calling `mod_c.api`) and `shared_ab.py` (rank 0 owns it).
    edit(
        "a0",
        "use_c.py",
        "from mod_c import api\n\ndef run() -> int:\n    return api(42)\n",
    );
    edit("a0", "shared_ab.py", "VAL_AB = 10\n");

    // a1 collides with a0 on `shared_ab.py` (a1 yields to rank 0) and edits `shared_bc.py` (rank 1 owns it).
    edit("a1", "shared_ab.py", "VAL_AB = 11\n");
    edit("a1", "shared_bc.py", "VAL_BC = 20\n");

    // a2 breaks `mod_c.api` contract (making a0 stale on a2) and collides with a1 on `shared_bc.py`.
    edit("a2", "mod_c.py", "def api(x: int, y: int) -> int:\n    return x + y\n");
    edit("a2", "shared_bc.py", "VAL_BC = 22\n");

    // Start real `Stop` hooks for `a2` (waits on `a1` via regions::gate) and
    // `a1` (waits on `a0` via regions::gate).
    let s2 = shared.clone();
    let t2 = std::thread::spawn(move || live::handle(&s2, "a2", "Stop", &json!({ "session_id": "s-a2" })));
    let s1 = shared.clone();
    let t1 = std::thread::spawn(move || live::handle(&s1, "a1", "Stop", &json!({ "session_id": "s-a1" })));

    // Wait briefly until the daemon's live Status shows both `a2 -> a1` and `a1 -> a0` waiting.
    let start = Instant::now();
    loop {
        let (status_json, _) = live::handle(&shared, "a0", "Status", &json!({}));
        let sv: Value = serde_json::from_str(&status_json).unwrap();
        let w = &sv["waiting"];
        if w.get("a1").is_some() && w.get("a2").is_some() {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "expected a1 and a2 to enter live region waits, got status={sv}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    // Now a0 (rank 0) attempts to Stop while stale on a2 (rank 2).
    // Because the LIVE waits-for graph has `a2 -> a1 -> a0`, `State::may_wait("a0", "a2")`
    // MUST return false and break the cycle immediately (far faster than the 4s wait budget)
    // with `wait: false` (no silent livelock).
    let probe_start = Instant::now();
    let (out, _) = live::handle(&shared, "a0", "Stop", &json!({ "session_id": "s-a0" }));
    let probe_elapsed = probe_start.elapsed();
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["decision"], "block", "unexpected a0 stop response: {v}");
    assert_eq!(
        v["wait"], false,
        "3-agent live cross-layer cycle must break at rank-0 agent with wait:false: {v}"
    );
    assert!(
        probe_elapsed < Duration::from_secs(2),
        "a0 should break the cycle immediately rather than waiting out max_wait (took {probe_elapsed:?})"
    );

    let _ = t1.join().unwrap();
    let _ = t2.join().unwrap();
}

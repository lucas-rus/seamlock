//! Region coherence end to end, through the hook protocol: overlapping edits,
//! hand-offs, union hand-offs of insert/insert collisions, and the interaction
//! with the contract layer's waits.

use seamlock_cli::live::{self, Mode, Shared, State};
use seamlock_git::Repo;
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const BASE: &str = "def a():\n    return 1\n\n\ndef b():\n    return 2\n";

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

fn edit(shared: &Shared, agent: &str, wt: &Path, text: &str) -> String {
    fs::write(wt.join("m.py"), text).unwrap();
    let input = json!({
        "session_id": format!("s-{agent}"),
        "tool_name": "Edit",
        "tool_input": { "file_path": wt.join("m.py").to_string_lossy() },
    });
    live::handle(shared, agent, "PostToolUse", &input).0
}

/// The finish gate's decision: None = allowed, Some(reason) = blocked.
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
fn colliding_appends_are_combined_when_the_second_agent_finishes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("m.py"), BASE).unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);
    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("HEAD").unwrap();

    let mut st = State::new(
        repo.clone(),
        base.clone(),
        Mode::Enforce,
        None,
        Duration::from_millis(500),
    )
    .unwrap();
    st.regions = true;
    let mut wts = Vec::new();
    for name in ["owner", "yielder"] {
        let wt = tmp.path().join("wt").join(name);
        let branch = format!("b/{name}");
        repo.worktree_add(&wt, &branch, &base).unwrap();
        st.add_agent(name, wt.clone(), branch, "task");
        wts.push(wt);
    }
    let shared: Shared = Arc::new(Mutex::new(st));
    let (owner_wt, yielder_wt) = (&wts[0], &wts[1]);

    // Both append a function at the end of the module: an insert/insert
    // collision. Nobody is asked to move code.
    let owner_text = format!("{BASE}\n\ndef c():\n    return 3\n");
    assert!(edit(&shared, "owner", owner_wt, &owner_text).is_empty());
    let out = edit(
        &shared,
        "yielder",
        yielder_wt,
        &format!("{BASE}\n\ndef d():\n    return 4\n"),
    );
    assert!(!out.contains("region conflict"), "{out}");

    // Nobody waits: the yielder may finish at once.
    assert_eq!(stop(&shared, "yielder"), None);
    // The owner finishes second: Seamlock combines the finished yielder's
    // insertion into its worktree (the earlier finisher's first), verified.
    let reason = stop(&shared, "owner").expect("hand-off");
    assert!(reason.contains("both additions are kept"), "{reason}");
    let merged = fs::read_to_string(owner_wt.join("m.py")).unwrap();
    assert!(merged.contains("def c():") && merged.contains("def d():"), "{merged}");
    assert!(
        merged.find("def d():") < merged.find("def c():"),
        "earlier finisher first: {merged}"
    );
    assert!(!merged.contains("<<<<<<<"));
    assert_eq!(stop(&shared, "owner"), None);

    // The owner's branch contains the yielder's: integration is clean.
    git(yielder_wt, &["add", "-A"]);
    git(yielder_wt, &["commit", "-q", "-m", "yielder", "--allow-empty"]);
    git(owner_wt, &["add", "-A"]);
    git(owner_wt, &["commit", "-q", "-m", "owner", "--allow-empty"]);
    assert!(repo.merge_tree("b/yielder", "b/owner").unwrap().clean);
}

fn read(shared: &Shared, agent: &str, wt: &Path) {
    let input = json!({
        "session_id": format!("s-{agent}"),
        "tool_name": "Read",
        "tool_input": { "file_path": wt.join("m.py").to_string_lossy() },
    });
    live::handle(shared, agent, "PostToolUse", &input);
}

/// A contract wait (owner depends on the producer's new signature) and a region
/// wait (the producer yields a region to the owner) must not form a cycle: the
/// second wait is not entered, and the agent gets actionable instructions at
/// once instead of a timeout.
#[test]
fn contract_and_region_waits_never_form_a_cycle() {
    const BASE2: &str = "def g(x):\n    return x\n\n\ndef a():\n    return g(1)\n";
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("m.py"), BASE2).unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);
    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("HEAD").unwrap();
    let log = tmp.path().join("events.jsonl");
    let mut st = State::new(
        repo.clone(),
        base.clone(),
        Mode::Enforce,
        Some(&log),
        Duration::from_secs(4),
    )
    .unwrap();
    st.regions = true;
    let mut wts = Vec::new();
    for name in ["owner", "producer"] {
        let wt = tmp.path().join("wt").join(name);
        repo.worktree_add(&wt, &format!("b/{name}"), &base).unwrap();
        st.add_agent(name, wt.clone(), format!("b/{name}"), "task");
        wts.push(wt);
    }
    let shared: Shared = Arc::new(Mutex::new(st));
    let (owner_wt, producer_wt) = (wts[0].clone(), wts[1].clone());

    // The producer makes `g` take a required parameter and appends a function;
    // the owner appends another function at the same place.
    edit(
        &shared,
        "owner",
        &owner_wt,
        &format!(
            "{}\n\ndef c():\n    return g(3)\n",
            BASE2.replace("    return x\n", "    return x * 1\n")
        ),
    );
    read(&shared, "owner", &owner_wt);
    edit(
        &shared,
        "producer",
        &producer_wt,
        &BASE2
            .replace("def g(x):", "def g(x, y):")
            .replace("    return x\n", "    return x + y\n"),
    );

    // The producer waits for the owner of the region...
    let s2 = shared.clone();
    let waiter = std::thread::spawn(move || stop(&s2, "producer"));
    std::thread::sleep(Duration::from_millis(600));
    // ...so the owner must not wait for the producer's contract.
    let t0 = std::time::Instant::now();
    let reason = stop(&shared, "owner").unwrap_or_else(|| panic!("{}", fs::read_to_string(&log).unwrap()));
    assert!(t0.elapsed() < Duration::from_secs(8), "owner waited {:?}", t0.elapsed());
    assert!(
        reason.contains("adapt your own call sites"),
        "{reason}\n{}",
        fs::read_to_string(&log).unwrap()
    );
    assert!(reason.contains("g(x, y)") || reason.contains("g"), "{reason}");
    // Once its own call conforms, the owner may finish at once: holding a
    // conforming consumer for a producer that waits for it is a livelock.
    edit(
        &shared,
        "owner",
        &owner_wt,
        &format!(
            "{}\n\ndef c():\n    return g(3, 0)\n",
            BASE2.replace("    return x\n", "    return x * 1\n")
        ),
    );
    let t0 = std::time::Instant::now();
    assert_eq!(stop(&shared, "owner"), None, "{}", fs::read_to_string(&log).unwrap());
    assert!(t0.elapsed() < Duration::from_secs(8), "owner waited {:?}", t0.elapsed());
    let _ = waiter.join().unwrap();
}

/// A yielder that restored the contested lines may not finish before the
/// running owner: it must first receive the owner's version (the hand-off),
/// so that it can re-apply its own change to those lines on top.
#[test]
fn yielder_waits_for_the_hand_off_even_after_restoring() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("m.py"), BASE).unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);
    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("HEAD").unwrap();
    let mut st = State::new(
        repo.clone(),
        base.clone(),
        Mode::Enforce,
        None,
        Duration::from_millis(300),
    )
    .unwrap();
    st.regions = true;
    let mut wts = Vec::new();
    for name in ["owner", "yielder"] {
        let wt = tmp.path().join("wt").join(name);
        repo.worktree_add(&wt, &format!("b/{name}"), &base).unwrap();
        st.add_agent(name, wt.clone(), format!("b/{name}"), "task");
        wts.push(wt);
    }
    let shared: Shared = Arc::new(Mutex::new(st));
    let (owner_wt, yielder_wt) = (&wts[0], &wts[1]);
    // Both change the same line.
    edit(&shared, "owner", owner_wt, &BASE.replace("return 1", "return 10"));
    let out = edit(&shared, "yielder", yielder_wt, &BASE.replace("return 1", "return 11"));
    assert!(out.contains("region conflict"), "{out}");
    // The yielder restores the line and tries to finish while the owner runs.
    edit(&shared, "yielder", yielder_wt, BASE);
    let reason = stop(&shared, "yielder").expect("blocked");
    assert!(reason.contains("You yielded lines"), "{reason}");
    // The owner finishes; the yielder now gets the hand-off, then may finish.
    assert_eq!(stop(&shared, "owner"), None);
    let reason = stop(&shared, "yielder").expect("hand-off");
    assert!(reason.contains("merged their finished work"), "{reason}");
    assert!(
        fs::read_to_string(yielder_wt.join("m.py"))
            .unwrap()
            .contains("return 10")
    );
    assert_eq!(stop(&shared, "yielder"), None);
}

/// Contract obligations cover only the call sites an agent wrote: a consumer
/// that touched a function containing a pre-existing call is not blocked on
/// it when another agent changes the callee's signature (guards the base-ref
/// exclusion in `footprint_and_index` and its text fallback in `conformance`).
#[test]
fn pre_existing_call_sites_are_not_the_consumers_obligation() {
    const BASE3: &str = "def g(x):\n    return x\n\n\ndef a():\n    v = 1\n    return g(v)\n";
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("m.py"), BASE3).unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);
    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("HEAD").unwrap();
    let log = tmp.path().join("events.jsonl");
    let st = State::new(
        repo.clone(),
        base.clone(),
        Mode::Enforce,
        Some(&log),
        Duration::from_millis(500),
    )
    .unwrap();
    let shared: Shared = Arc::new(Mutex::new(st));
    let mut wts = Vec::new();
    for name in ["producer", "consumer"] {
        let wt = tmp.path().join("wt").join(name);
        repo.worktree_add(&wt, &format!("b/{name}"), &base).unwrap();
        shared
            .lock()
            .unwrap()
            .add_agent(name, wt.clone(), format!("b/{name}"), "task");
        wts.push(wt);
    }
    let (producer_wt, consumer_wt) = (&wts[0], &wts[1]);
    // The consumer edits `a` (not its call) and reads the module.
    edit(&shared, "consumer", consumer_wt, &BASE3.replace("v = 1", "v = 2"));
    read(&shared, "consumer", consumer_wt);
    // The producer gives `g` a required parameter and finishes.
    edit(
        &shared,
        "producer",
        producer_wt,
        &BASE3.replace("def g(x):", "def g(x, y):"),
    );
    assert_eq!(stop(&shared, "producer"), None);
    // The consumer receives the producer's work, is asked to verify once, and
    // may then finish: `g(v)` was already there, it is not the consumer's.
    let mut blocks = 0;
    while let Some(reason) = stop(&shared, "consumer") {
        assert!(!reason.contains("does not conform"), "{reason}");
        blocks += 1;
        assert!(blocks < 3, "{reason}");
    }
    assert!(fs::read_to_string(&log).unwrap().contains("\"ack\""));
}

/// Hand-offs are batched (group commit): while an owner the agent yielded to
/// is still running, Seamlock waits for it instead of handing over the owners
/// that have already finished, so the agent re-tests once.
#[test]
fn hand_offs_are_batched_while_owners_are_running() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("m.py"), BASE).unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);
    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("HEAD").unwrap();
    let mut st = State::new(repo.clone(), base.clone(), Mode::Enforce, None, Duration::from_secs(5)).unwrap();
    st.regions = true;
    let mut wts = Vec::new();
    for name in ["o1", "o2", "y"] {
        let wt = tmp.path().join("wt").join(name);
        repo.worktree_add(&wt, &format!("b/{name}"), &base).unwrap();
        st.add_agent(name, wt.clone(), format!("b/{name}"), "task");
        wts.push(wt);
    }
    let shared: Shared = Arc::new(Mutex::new(st));
    edit(&shared, "o1", &wts[0], &BASE.replace("return 1", "return 10"));
    edit(&shared, "o2", &wts[1], &BASE.replace("return 2", "return 20"));
    let both = BASE.replace("return 1", "return 11").replace("return 2", "return 22");
    assert!(edit(&shared, "y", &wts[2], &both).contains("region conflict"));
    // The yielder restores both lines; o1 finishes.
    edit(&shared, "y", &wts[2], BASE);
    assert_eq!(stop(&shared, "o1"), None);
    // The yielder tries to finish while o2 runs: Seamlock waits for o2...
    let s2 = shared.clone();
    let waiter = std::thread::spawn(move || stop(&s2, "y"));
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(stop(&shared, "o2"), None);
    // ...and then hands over both owners at once.
    let reason = waiter.join().unwrap().expect("hand-off");
    assert!(reason.contains("`o1`") && reason.contains("`o2`"), "{reason}");
    let merged = fs::read_to_string(wts[2].join("m.py")).unwrap();
    assert!(merged.contains("return 10") && merged.contains("return 20"), "{merged}");
    assert_eq!(stop(&shared, "y"), None);
}

/// After a consumer has finished, a contract change resumes it only if its
/// own call sites violate the new contract; a conforming consumer is left
/// alone (integration merges both sides).
#[test]
fn finished_consumers_are_resumed_only_for_real_violations() {
    for (call, expect_resume) in [("g(3)", true), ("g(3, 0)", false)] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        fs::write(root.join("m.py"), "def g(x, y=0):\n    return x\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "base"]);
        let repo = Repo::open(&root).unwrap();
        let base = repo.rev_parse("HEAD").unwrap();
        let st = State::new(
            repo.clone(),
            base.clone(),
            Mode::Enforce,
            None,
            Duration::from_millis(200),
        )
        .unwrap();
        let shared: Shared = Arc::new(Mutex::new(st));
        let mut wts = Vec::new();
        for name in ["producer", "consumer"] {
            let wt = tmp.path().join("wt").join(name);
            repo.worktree_add(&wt, &format!("b/{name}"), &base).unwrap();
            shared
                .lock()
                .unwrap()
                .add_agent(name, wt.clone(), format!("b/{name}"), "task");
            wts.push(wt);
        }
        // The consumer adds a caller in its own module and finishes.
        let user = wts[1].join("u.py");
        fs::write(&user, format!("from m import g\n\n\ndef c():\n    return {call}\n")).unwrap();
        live::handle(
            &shared,
            "consumer",
            "PostToolUse",
            &json!({ "session_id": "s-c", "tool_name": "Write", "tool_input": { "file_path": user.to_string_lossy() } }),
        );
        read(&shared, "consumer", &wts[1]);
        assert_eq!(stop(&shared, "consumer"), None);
        // The producer makes `y` required.
        edit(&shared, "producer", &wts[0], "def g(x, y):\n    return x\n");
        assert_eq!(stop(&shared, "producer"), None);
        let resume = shared.lock().unwrap().needs_resume("consumer");
        assert_eq!(resume.is_some(), expect_resume, "call {call}: {resume:?}");
    }
}

/// An owner whose process ended without passing the gate (out of turns,
/// crashed) is never waited for: its work is handed over like a finished
/// owner's (hy4m `parallel-regions` run 13 waited 24 min for such an owner).
#[test]
fn an_owner_that_exited_is_handed_over_not_waited_for() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("m.py"), BASE).unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);
    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("HEAD").unwrap();
    let mut st = State::new(repo.clone(), base.clone(), Mode::Enforce, None, Duration::from_secs(5)).unwrap();
    st.regions = true;
    let mut wts = Vec::new();
    for name in ["owner", "yielder"] {
        let wt = tmp.path().join("wt").join(name);
        repo.worktree_add(&wt, &format!("b/{name}"), &base).unwrap();
        st.add_agent(name, wt.clone(), format!("b/{name}"), "task");
        wts.push(wt);
    }
    let shared: Shared = Arc::new(Mutex::new(st));
    let (owner_wt, yielder_wt) = (&wts[0], &wts[1]);
    edit(&shared, "owner", owner_wt, &BASE.replace("return 1", "return 10"));
    let out = edit(&shared, "yielder", yielder_wt, &BASE.replace("return 1", "return 11"));
    assert!(out.contains("region conflict"), "{out}");
    edit(&shared, "yielder", yielder_wt, BASE);
    // The owner's process ends without finishing (as `seamlock run` records it).
    shared.lock().unwrap().agents.get_mut("owner").unwrap().status = live::Status::Exited;
    let t0 = std::time::Instant::now();
    let reason = stop(&shared, "yielder").expect("hand-off");
    assert!(t0.elapsed() < Duration::from_secs(8), "waited {:?}", t0.elapsed());
    assert!(reason.contains("merged their finished work"), "{reason}");
    assert!(
        fs::read_to_string(yielder_wt.join("m.py"))
            .unwrap()
            .contains("return 10")
    );
    assert_eq!(stop(&shared, "yielder"), None);
}

/// Two agents append at the same place; the yielder finishes first, so the
/// owner receives a combined hand-off. Returns the owner's gate decision and
/// its merged file.
fn lean_scenario(lean: bool, owner_check: &str) -> (Option<String>, String) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("m.py"), BASE).unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);
    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("HEAD").unwrap();
    let mut st = State::new(
        repo.clone(),
        base.clone(),
        Mode::Enforce,
        None,
        Duration::from_millis(500),
    )
    .unwrap();
    st.regions = true;
    st.lean = lean;
    let mut wts = Vec::new();
    for name in ["owner", "yielder"] {
        let wt = tmp.path().join("wt").join(name);
        repo.worktree_add(&wt, &format!("b/{name}"), &base).unwrap();
        st.add_agent(name, wt.clone(), format!("b/{name}"), "task");
        wts.push(wt);
    }
    st.agents.get_mut("owner").unwrap().check = Some(owner_check.to_owned());
    let shared: Shared = Arc::new(Mutex::new(st));
    let (owner_wt, yielder_wt) = (&wts[0], &wts[1]);
    edit(
        &shared,
        "owner",
        owner_wt,
        &format!("{BASE}\n\ndef c():\n    return 3\n"),
    );
    edit(
        &shared,
        "yielder",
        yielder_wt,
        &format!("{BASE}\n\ndef d():\n    return 4\n"),
    );
    assert_eq!(stop(&shared, "yielder"), None);
    let decision = stop(&shared, "owner");
    (decision, fs::read_to_string(owner_wt.join("m.py")).unwrap())
}

/// Lean gate: a hand-off that breaks none of the agent's checked tests is
/// merged and verified without an agent turn.
#[test]
fn lean_hand_off_that_breaks_nothing_needs_no_turn() {
    let check = if cfg!(windows) {
        r#"python -c "import sys; sys.exit(0 if 'def c' in open('m.py').read() else 1)""#
    } else {
        "grep -q 'def c' m.py"
    };
    let (decision, merged) = lean_scenario(true, check);
    assert_eq!(decision, None, "no turn expected");
    assert!(merged.contains("def c():") && merged.contains("def d():"), "{merged}");
    // Without lean, the same hand-off costs the agent a turn.
    let (decision, _) = lean_scenario(false, check);
    assert!(decision.expect("turn").contains("both additions are kept"));
}

/// Lean gate: a hand-off that breaks a test that passed before gives the
/// agent a turn, naming what broke.
#[test]
fn lean_hand_off_that_breaks_a_test_gets_a_turn() {
    let check = if cfg!(windows) {
        r#"python -c "import sys; sys.exit(1 if 'def d' in open('m.py').read() else 0)""#
    } else {
        "! grep -q 'def d' m.py"
    };
    let (decision, _) = lean_scenario(true, check);
    let reason = decision.expect("turn");
    assert!(reason.contains("passed before the merge and fail now"), "{reason}");
    // The message says what came in, so the agent need not look it up.
    assert!(reason.contains("What came in") && reason.contains("m.py"), "{reason}");
}

/// A region hand-off that left git's conflict markers in an agent's worktree
/// holds the agent until they are resolved, then the merge is committed and
/// the agent may finish (shared with peer merge).
#[test]
fn hand_off_with_conflict_markers_is_held_until_resolved() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("m.py"), BASE).unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);
    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("HEAD").unwrap();
    let mut st = State::new(
        repo.clone(),
        base.clone(),
        Mode::Enforce,
        None,
        Duration::from_millis(300),
    )
    .unwrap();
    st.regions = true;
    let mut wts = Vec::new();
    for name in ["owner", "yielder"] {
        let wt = tmp.path().join("wt").join(name);
        repo.worktree_add(&wt, &format!("b/{name}"), &base).unwrap();
        st.add_agent(name, wt.clone(), format!("b/{name}"), "task");
        wts.push(wt);
    }
    let (owner_wt, yielder_wt) = (wts[0].clone(), wts[1].clone());
    fs::write(owner_wt.join("m.py"), BASE.replace("return 1", "return 10")).unwrap();
    git(&owner_wt, &["commit", "-qam", "owner"]);
    fs::write(yielder_wt.join("m.py"), BASE.replace("return 1", "return 11")).unwrap();
    git(&yielder_wt, &["commit", "-qam", "yielder"]);
    let pre_merge = repo.rev_parse("b/yielder").unwrap();
    let head = repo.rev_parse("b/owner").unwrap();
    // The state a conflicting hand-off leaves behind.
    let out =
        Repo::merge_keep_conflicts(&yielder_wt, &head, "seamlock: hand-off of owner's regions to yielder").unwrap();
    assert!(!out.clean);
    {
        let a = st.agents.get_mut("yielder").unwrap();
        a.pending_conflicts = out.conflicted_files.clone();
        a.pending_peer = Some(("owner".into(), head.clone(), pre_merge));
        a.merged_producers.insert("owner".into());
    }
    st.agents.get_mut("owner").unwrap().status = live::Status::Finished;
    let shared: Shared = Arc::new(Mutex::new(st));
    let reason = stop(&shared, "yielder").expect("held");
    assert!(reason.contains("unresolved conflict markers"), "{reason}");
    fs::write(yielder_wt.join("m.py"), BASE.replace("return 1", "return 10 + 1")).unwrap();
    assert_eq!(stop(&shared, "yielder"), None);
    let mine = repo.rev_parse("b/yielder").unwrap();
    assert!(
        repo.is_ancestor(&head, &mine),
        "the owner's work is in the yielder's branch"
    );
}

/// An agent whose change still overlaps a finished owner's lines gets the
/// owner's work merged in with conflict markers (not only an instruction to
/// restore its lines), and may finish once it has resolved them.
#[test]
fn overlap_with_a_finished_owner_is_merged_with_markers() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("m.py"), BASE).unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);
    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("HEAD").unwrap();
    let mut st = State::new(
        repo.clone(),
        base.clone(),
        Mode::Enforce,
        None,
        Duration::from_millis(300),
    )
    .unwrap();
    st.regions = true;
    let mut wts = Vec::new();
    for name in ["owner", "yielder"] {
        let wt = tmp.path().join("wt").join(name);
        repo.worktree_add(&wt, &format!("b/{name}"), &base).unwrap();
        st.add_agent(name, wt.clone(), format!("b/{name}"), "task");
        wts.push(wt);
    }
    let shared: Shared = Arc::new(Mutex::new(st));
    let (owner_wt, yielder_wt) = (&wts[0], &wts[1]);
    edit(&shared, "owner", owner_wt, &BASE.replace("return 1", "return 10"));
    let out = edit(&shared, "yielder", yielder_wt, &BASE.replace("return 1", "return 11"));
    assert!(out.contains("region conflict"), "{out}");
    assert_eq!(stop(&shared, "owner"), None);
    // The yielder keeps its overlapping change and tries to finish.
    let reason = stop(&shared, "yielder").expect("markers to resolve");
    assert!(reason.contains("conflict markers"), "{reason}");
    assert!(reason.contains("m.py (1 conflict)"), "says where: {reason}");
    assert!(fs::read_to_string(yielder_wt.join("m.py")).unwrap().contains("<<<<<<<"));
    assert!(
        stop(&shared, "yielder")
            .expect("held")
            .contains("unresolved conflict markers")
    );
    fs::write(yielder_wt.join("m.py"), BASE.replace("return 1", "return 10 + 1")).unwrap();
    assert_eq!(stop(&shared, "yielder"), None);
    let head = repo.rev_parse("b/owner").unwrap();
    let mine = repo.rev_parse("b/yielder").unwrap();
    assert!(
        repo.is_ancestor(&head, &mine),
        "the owner's work is in the yielder's branch"
    );
}

/// Lean contract resumes: the gate is asked on a finished consumer's behalf
/// first, so the producer's change is merged before the consumer's turn.
/// The consumer then needs one turn to fix its call site, where the previous
/// gate cost two (adapt, then "verify after merge").
#[test]
fn lean_contract_resume_merges_before_the_turn() {
    for lean in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        fs::write(root.join("m.py"), "def g(x, y=0):\n    return x\n").unwrap();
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
        st.lean = lean;
        let shared: Shared = Arc::new(Mutex::new(st));
        let mut wts = Vec::new();
        for name in ["producer", "consumer"] {
            let wt = tmp.path().join("wt").join(name);
            repo.worktree_add(&wt, &format!("b/{name}"), &base).unwrap();
            shared
                .lock()
                .unwrap()
                .add_agent(name, wt.clone(), format!("b/{name}"), "task");
            wts.push(wt);
        }
        let user = wts[1].join("u.py");
        let write_user = |call: &str| {
            fs::write(&user, format!("from m import g\n\n\ndef c():\n    return {call}\n")).unwrap();
            live::handle(
                &shared,
                "consumer",
                "PostToolUse",
                &json!({ "session_id": "s-consumer", "tool_name": "Write", "tool_input": { "file_path": user.to_string_lossy() } }),
            );
        };
        write_user("g(3)");
        read(&shared, "consumer", &wts[1]);
        assert_eq!(stop(&shared, "consumer"), None);
        edit(&shared, "producer", &wts[0], "def g(x, y):\n    return x\n");
        assert_eq!(stop(&shared, "producer"), None);
        assert!(shared.lock().unwrap().needs_resume("consumer").is_some());
        if lean {
            // run.rs asks the gate first: it merges the producer and holds the
            // consumer for its call site only.
            let reason = stop(&shared, "consumer").expect("held for the call site");
            assert!(!reason.contains("once more"), "{reason}");
            assert!(
                fs::read_to_string(wts[1].join("m.py"))
                    .unwrap()
                    .contains("def g(x, y):")
            );
            write_user("g(3, 0)");
            assert_eq!(stop(&shared, "consumer"), None, "one turn suffices");
        } else {
            // The previous gate: the consumer adapts first, then is held once
            // more to verify after the merge.
            write_user("g(3, 0)");
            let reason = stop(&shared, "consumer").expect("verify after merge");
            assert!(reason.contains("once more"), "{reason}");
        }
    }
}

/// Lean progress rule for contracts: held again with exactly the same
/// problems after a turn, the agent is not held a third time; the contract is
/// accepted with a warning and the merged code is tested later.
#[test]
fn lean_non_conforming_without_progress_is_not_held_again() {
    for lean in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        fs::write(root.join("m.py"), "def g(x, y=0):\n    return x\n").unwrap();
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
        st.lean = lean;
        let shared: Shared = Arc::new(Mutex::new(st));
        let mut wts = Vec::new();
        for name in ["producer", "consumer"] {
            let wt = tmp.path().join("wt").join(name);
            repo.worktree_add(&wt, &format!("b/{name}"), &base).unwrap();
            shared
                .lock()
                .unwrap()
                .add_agent(name, wt.clone(), format!("b/{name}"), "task");
            wts.push(wt);
        }
        let user = wts[1].join("u.py");
        fs::write(&user, "from m import g\n\n\ndef c():\n    return g(3)\n").unwrap();
        live::handle(
            &shared,
            "consumer",
            "PostToolUse",
            &json!({ "session_id": "s-consumer", "tool_name": "Write", "tool_input": { "file_path": user.to_string_lossy() } }),
        );
        read(&shared, "consumer", &wts[1]);
        assert_eq!(stop(&shared, "consumer"), None);
        edit(&shared, "producer", &wts[0], "def g(x, y):\n    return x\n");
        assert_eq!(stop(&shared, "producer"), None);
        // Held for the call site; the agent changes nothing and tries again.
        assert!(stop(&shared, "consumer").is_some());
        let again = stop(&shared, "consumer");
        if lean {
            assert_eq!(again, None, "no third hold without progress");
        } else {
            assert!(again.is_some(), "the previous gate holds again");
        }
    }
}

/// With --lean, branches are integrated in the order the agents finished
/// (each finisher holds the earlier finishers' code), then the agents that
/// never finished.
#[test]
fn lean_integrates_in_finish_order() {
    for lean in [true] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        fs::write(root.join("m.py"), BASE).unwrap();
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
        st.lean = lean;
        for name in ["a", "b", "c"] {
            let wt = tmp.path().join("wt").join(name);
            repo.worktree_add(&wt, &format!("b/{name}"), &base).unwrap();
            st.add_agent(name, wt, format!("b/{name}"), "task");
        }
        let shared: Shared = Arc::new(Mutex::new(st));
        assert_eq!(stop(&shared, "c"), None);
        assert_eq!(stop(&shared, "a"), None);
        let order = seamlock_cli::run::integration_order(&shared.lock().unwrap());
        assert_eq!(order, ["c", "a", "b"]);
    }
}

/// Waiting for a teammate who is still working is not a hold: under a caller that waits silently (OpenCode agents
/// under `seamlock run`), a wait is flagged, gives no turn and never counts toward the block limit, so a long wait
/// never ends in being let through uncoordinated. Without silent waits, each wait counts as before.
#[test]
fn silent_waits_never_count_toward_the_block_limit() {
    for silent in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        fs::write(root.join("m.py"), BASE).unwrap();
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
        st.regions = true;
        st.silent_waits = silent;
        let mut wts = Vec::new();
        for name in ["owner", "y"] {
            let wt = tmp.path().join("wt").join(name);
            repo.worktree_add(&wt, &format!("b/{name}"), &base).unwrap();
            st.add_agent(name, wt.clone(), format!("b/{name}"), "task");
            wts.push(wt);
        }
        let shared: Shared = Arc::new(Mutex::new(st));
        edit(&shared, "owner", &wts[0], &BASE.replace("return 1", "return 10"));
        assert!(edit(&shared, "y", &wts[1], &BASE.replace("return 1", "return 11")).contains("region conflict"));
        edit(&shared, "y", &wts[1], BASE);
        // The owner keeps working; y asks to finish again and again.
        let mut let_through = false;
        for _ in 0..(live::MAX_GATE_BLOCKS + 3) {
            let (out, _) = live::handle(&shared, "y", "Stop", &json!({ "session_id": "s-y" }));
            if out.is_empty() {
                let_through = true;
                break;
            }
            let v: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(v["decision"], "block");
            assert_eq!(v["wait"], true, "a wait for a running owner is flagged: {v}");
        }
        let blocks = shared.lock().unwrap().agents["y"].stats.gate_blocks;
        if silent {
            assert!(!let_through, "a silent wait must never end in a let-through");
            assert_eq!(blocks, 0);
        } else {
            assert!(
                let_through,
                "without silent waits the block limit still lets the agent through"
            );
        }
        // The owner finishes: y gets its code (a hand-off), then may finish.
        assert_eq!(stop(&shared, "owner"), None);
        let reason = stop(&shared, "y");
        if silent {
            assert!(reason.is_some_and(|r| r.contains("`owner`")));
            assert!(fs::read_to_string(wts[1].join("m.py")).unwrap().contains("return 10"));
        }
    }
}

/// Bringing in a teammate's branch by hand (merge, cherry-pick, rebase, reset onto it) is noticed and the agent is
/// told why not; ordinary git commands and the agent's own branch are not.
#[test]
fn an_agent_merging_a_teammates_branch_itself_is_told_not_to() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("m.py"), BASE).unwrap();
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
    st.regions = true;
    let mut wts = Vec::new();
    for name in ["lists", "headings"] {
        let wt = tmp.path().join("wt").join(name);
        repo.worktree_add(&wt, &format!("seamlock/r1/{name}"), &base).unwrap();
        st.add_agent(name, wt.clone(), format!("seamlock/r1/{name}"), "task");
        wts.push(wt);
    }
    for (cmd, peer) in [
        (
            "git merge --no-edit seamlock/r1/headings && pytest -q",
            Some("headings"),
        ),
        ("cd /tmp && git cherry-pick seamlock/r1/headings", Some("headings")),
        ("git reset --hard 'seamlock/r1/headings'", Some("headings")),
        ("git log --oneline seamlock/r1/headings | head", None),
        ("git merge seamlock/r1/lists", None),
        ("git checkout -b scratch", None),
        ("git status && git diff", None),
    ] {
        assert_eq!(live::merged_peer_branch(&st, "lists", cmd).as_deref(), peer, "{cmd}");
    }
    let shared: Shared = Arc::new(Mutex::new(st));
    let input = json!({ "session_id": "s-lists", "tool_name": "Bash", "tool_input": { "command": "git merge seamlock/r1/headings" } });
    let (out, _) = live::handle(&shared, "lists", "PostToolUse", &input);
    assert!(out.contains("brought headings's branch into yours yourself"), "{out}");
    let quiet = json!({ "session_id": "s-lists", "tool_name": "Bash", "tool_input": { "command": "pytest -q" } });
    assert!(
        !live::handle(&shared, "lists", "PostToolUse", &quiet)
            .0
            .contains("yourself")
    );
}

/// Lean: a failing acceptance check sends the agent back only for tests it broke. Tests the check already failed on
/// the base commit (a teammate's feature, not built yet) let it finish; breaking a test that passed on the base does
/// not.
#[test]
fn lean_check_sends_an_agent_back_only_for_failures_it_caused() {
    for (breaks_base_test, expect_block) in [(false, false), (true, true)] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        fs::write(root.join("m.py"), BASE).unwrap();
        fs::write(root.join("base.txt"), "x").unwrap();
        // Fails `t_peer` until a teammate adds peer.txt; fails `t_base` if base.txt is gone.
        fs::write(
            root.join("check.sh"),
            "s=0\n[ -f peer.txt ] || { echo 'FAILED tests::t_peer - missing'; s=1; }\n[ -f base.txt ] || { echo 'FAILED tests::t_base - gone'; s=1; }\nexit $s\n",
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
        st.lean = true;
        let wt = tmp.path().join("wt").join("a");
        repo.worktree_add(&wt, "b/a", &base).unwrap();
        st.add_agent("a", wt.clone(), "b/a".into(), "task");
        st.agents.get_mut("a").unwrap().check = Some("sh check.sh".into());
        let shared: Shared = Arc::new(Mutex::new(st));
        edit(&shared, "a", &wt, &BASE.replace("return 1", "return 10"));
        if breaks_base_test {
            fs::remove_file(wt.join("base.txt")).unwrap();
        }
        let got = stop(&shared, "a");
        assert_eq!(
            got.is_some(),
            expect_block,
            "breaks a base test: {breaks_base_test}, gate: {got:?}"
        );
        if let Some(reason) = got {
            assert!(reason.contains("t_base"), "{reason}");
        }
    }
}

/// Mechanical Peer-Hunk Survival Gate (Campos Junior & Murta, SBES 2026):
/// resolving a merge conflict by keeping only our own side (`git checkout --ours`)
/// or dropping a peer's newly added symbol is mechanically blocked before commit.
#[test]
fn peer_hunk_survival_gate_blocks_keep_ours_and_dropped_peer_symbols() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("m.py"), BASE).unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);
    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("HEAD").unwrap();
    let mut st = State::new(
        repo.clone(),
        base.clone(),
        Mode::Enforce,
        None,
        Duration::from_millis(300),
    )
    .unwrap();
    st.regions = true;
    let mut wts = Vec::new();
    for name in ["owner", "yielder"] {
        let wt = tmp.path().join("wt").join(name);
        repo.worktree_add(&wt, &format!("b/{name}"), &base).unwrap();
        st.add_agent(name, wt.clone(), format!("b/{name}"), "task");
        wts.push(wt);
    }
    let (owner_wt, yielder_wt) = (wts[0].clone(), wts[1].clone());
    // Owner edits `a()` AND adds a new helper `peer_helper()`.
    let owner_src = format!(
        "{}\ndef peer_helper():\n    return 99\n",
        BASE.replace("return 1", "return 10")
    );
    fs::write(owner_wt.join("m.py"), &owner_src).unwrap();
    git(&owner_wt, &["commit", "-qam", "owner"]);
    let yielder_src = BASE.replace("return 1", "return 11");
    fs::write(yielder_wt.join("m.py"), &yielder_src).unwrap();
    git(&yielder_wt, &["commit", "-qam", "yielder"]);
    let pre_merge = repo.rev_parse("b/yielder").unwrap();
    let head = repo.rev_parse("b/owner").unwrap();

    let out =
        Repo::merge_keep_conflicts(&yielder_wt, &head, "seamlock: hand-off of owner's regions to yielder").unwrap();
    assert!(!out.clean);
    {
        let a = st.agents.get_mut("yielder").unwrap();
        a.pending_conflicts = out.conflicted_files.clone();
        a.pending_peer = Some(("owner".into(), head.clone(), pre_merge));
        a.merged_producers.insert("owner".into());
    }
    st.agents.get_mut("owner").unwrap().status = live::Status::Finished;
    let shared: Shared = Arc::new(Mutex::new(st));

    // 1. Keep-ours clobbering (restoring yielder's pre-merge text verbatim): MUST block!
    fs::write(yielder_wt.join("m.py"), &yielder_src).unwrap();
    let r1 = stop(&shared, "yielder").expect("keep-ours must be blocked");
    assert!(r1.contains("identical to your pre-merge version"), "{r1}");
    assert!(r1.contains("m.peer_helper"), "{r1}");

    // 2. Modifying `a()` so it differs from pre-merge HEAD, but still dropping `peer_helper`: MUST block!
    fs::write(yielder_wt.join("m.py"), BASE.replace("return 1", "return 10 + 1")).unwrap();
    let r2 = stop(&shared, "yielder").expect("dropped peer symbol must be blocked");
    assert!(r2.contains("m.peer_helper"), "{r2}");

    // 3. Combining both sides AND keeping `peer_helper`: passes cleanly!
    let combined = format!(
        "{}\ndef peer_helper():\n    return 99\n",
        BASE.replace("return 1", "return 10 + 1")
    );
    fs::write(yielder_wt.join("m.py"), &combined).unwrap();
    assert_eq!(stop(&shared, "yielder"), None);
}

/// Lean: a check that fails exactly as on the base commit because the tests it
/// runs do not exist (the agent wrote its tests under another name) is not a
/// teammate's unfinished feature: the agent gets a turn, and once its check
/// finds its tests it finishes.
#[test]
fn lean_check_that_finds_none_of_its_tests_gets_a_turn() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("m.py"), BASE).unwrap();
    fs::write(
        root.join("check.sh"),
        "[ -f test_rsvp.py ] && exit 0\necho 'ImportError: Failed to import test module: test_rsvp'\necho 'ERROR tests::test_rsvp - not found'\nexit 1\n",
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
    st.lean = true;
    let wt = tmp.path().join("wt").join("a");
    repo.worktree_add(&wt, "b/a", &base).unwrap();
    st.add_agent("a", wt.clone(), "b/a".into(), "task");
    st.agents.get_mut("a").unwrap().check = Some("sh check.sh".into());
    let shared: Shared = Arc::new(Mutex::new(st));
    // The agent's tests went into test_guests.py, not the test_rsvp.py its check runs.
    fs::write(wt.join("test_guests.py"), "def test_ok():\n    pass\n").unwrap();
    edit(&shared, "a", &wt, &BASE.replace("return 1", "return 10"));
    let reason = stop(&shared, "a").expect("a check that runs none of the agent's tests holds it");
    assert!(
        reason.contains("fails exactly as it did before you started"),
        "{reason}"
    );
    fs::rename(wt.join("test_guests.py"), wt.join("test_rsvp.py")).unwrap();
    assert_eq!(stop(&shared, "a"), None);
}

/// When an agent finishes, a teammate still working is told what its work adds
/// (public functions with their signatures, not private helpers) when it edits
/// a file that work changed, and only once. An agent working elsewhere is not
/// told: every line in an agent's context is re-read on each later step.
#[test]
fn a_finished_agents_work_is_announced_once_to_the_agents_editing_its_files() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("m.py"), BASE).unwrap();
    fs::write(root.join("other.py"), "def z():\n    return 0\n").unwrap();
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
    let mut wts = Vec::new();
    for name in ["ana", "bob", "cid"] {
        let wt = tmp.path().join("wt").join(name);
        repo.worktree_add(&wt, &format!("b/{name}"), &base).unwrap();
        st.add_agent(name, wt.clone(), format!("b/{name}"), "task");
        wts.push(wt);
    }
    let shared: Shared = Arc::new(Mutex::new(st));
    let ana_m = format!(
        "{BASE}\n\ndef total(items, tax=0.2):\n    return sum(items) * (1 + tax)\n\n\ndef _round(x):\n    return x\n"
    );
    edit(&shared, "ana", &wts[0], &ana_m);
    assert_eq!(stop(&shared, "ana"), None);
    assert!(
        shared.lock().unwrap().agents["ana"]
            .built
            .iter()
            .any(|l| l.contains("def total")),
        "kept for status and Live Watch"
    );
    // bob edits m.py, which ana's work changed: told, once.
    let out = edit(&shared, "bob", &wts[1], &BASE.replace("return 1", "return 10"));
    assert!(
        out.contains("Agent `ana` finished work in files you are editing"),
        "{out}"
    );
    assert!(out.contains("def total(items, tax=0.2)"), "{out}");
    assert!(!out.contains("_round"), "private helpers are not announced: {out}");
    let again = edit(&shared, "bob", &wts[1], &BASE.replace("return 1", "return 11"));
    assert!(!again.contains("Agent `ana`"), "told once: {again}");
    // cid works in another file: not told.
    fs::write(wts[2].join("other.py"), "def z():\n    return 1\n").unwrap();
    let cid = live::handle(
        &shared,
        "cid",
        "PostToolUse",
        &json!({ "session_id": "s-cid", "tool_name": "Edit", "tool_input": { "file_path": wts[2].join("other.py").to_string_lossy() } }),
    )
    .0;
    assert!(!cid.contains("Agent `ana`"), "{cid}");
}

/// A teammate whose work was handed to an agent and that then worked on and
/// finished again is handed over again: an agent is up to date with the
/// teammate's latest commits, not only with whatever it merged first. (In a
/// two-machine run an agent finished without a teammate's last 22 lines in
/// a shared file, and the integration had to drop them.)
#[test]
fn a_teammates_later_work_is_handed_over_again() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("m.py"), BASE).unwrap();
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
    st.regions = true;
    let mut wts = Vec::new();
    for name in ["a", "b"] {
        let wt = tmp.path().join("wt").join(name);
        repo.worktree_add(&wt, &format!("b/{name}"), &base).unwrap();
        st.add_agent(name, wt.clone(), format!("b/{name}"), "task");
        wts.push(wt);
    }
    let shared: Shared = Arc::new(Mutex::new(st));
    let (a_wt, b_wt) = (wts[0].clone(), wts[1].clone());
    edit(&shared, "a", &a_wt, &format!("{BASE}\n\ndef c():\n    return 3\n"));
    edit(&shared, "b", &b_wt, &format!("{BASE}\n\ndef d():\n    return 4\n"));
    assert_eq!(stop(&shared, "a"), None);
    // b finishes second: a's first version is handed over (both appends kept).
    let first = stop(&shared, "b").expect("hand-off of a's first version");
    assert!(first.contains("`a`"), "{first}");
    assert!(fs::read_to_string(b_wt.join("m.py")).unwrap().contains("def c()"));
    // a is reopened and adds more, then finishes again.
    shared.lock().unwrap().agents.get_mut("a").unwrap().status = live::Status::Running;
    edit(
        &shared,
        "a",
        &a_wt,
        &format!("{BASE}\n\ndef c():\n    return 3\n\n\ndef e():\n    return 5\n"),
    );
    assert_eq!(stop(&shared, "a"), None);
    // b's next finish brings a's newer work in.
    let mut reason = stop(&shared, "b");
    for _ in 0..3 {
        if reason.is_none() {
            break;
        }
        reason = stop(&shared, "b");
    }
    let b_m = fs::read_to_string(b_wt.join("m.py")).unwrap();
    assert!(b_m.contains("def e()"), "a's later work reached b: {b_m}");
    let a_head = repo.rev_parse("b/a").unwrap();
    let b_head = repo.rev_parse("b/b").unwrap();
    assert!(repo.is_ancestor(&a_head, &b_head), "a's latest commit is in b's branch");
}

/// `finish_without_waiting`: an agent is never held while its producer still runs:
/// one nudge (outside its turn budget), then it may finish.
#[test]
fn finish_without_waiting_nudges_once_for_a_running_producer() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("m.py"), "def g(x):\n    return x\n").unwrap();
    fs::write(root.join("u.py"), "from m import g\n\n\ndef c():\n    return g(1)\n").unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);
    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("HEAD").unwrap();
    let mut st = State::new(
        repo.clone(),
        base.clone(),
        Mode::Enforce,
        None,
        Duration::from_secs(300),
    )
    .unwrap();
    st.finish_without_waiting = true;
    let mut wts = Vec::new();
    for name in ["producer", "consumer"] {
        let wt = tmp.path().join("wt").join(name);
        repo.worktree_add(&wt, &format!("b/{name}"), &base).unwrap();
        st.add_agent(name, wt.clone(), format!("b/{name}"), "task");
        wts.push(wt);
    }
    let shared: Shared = Arc::new(Mutex::new(st));
    // The consumer reads and uses g; the producer (still working) makes y required.
    let input = |agent: &str, wt: &Path, f: &str, tool: &str| json!({ "session_id": format!("s-{agent}"), "tool_name": tool, "tool_input": { "file_path": wt.join(f).to_string_lossy() } });
    live::handle(
        &shared,
        "consumer",
        "PostToolUse",
        &input("consumer", &wts[1], "m.py", "Read"),
    );
    fs::write(wts[1].join("u.py"), "from m import g\n\n\ndef c():\n    return g(2)\n").unwrap();
    live::handle(
        &shared,
        "consumer",
        "PostToolUse",
        &input("consumer", &wts[1], "u.py", "Edit"),
    );
    fs::write(wts[0].join("m.py"), "def g(x, y):\n    return x + y\n").unwrap();
    live::handle(
        &shared,
        "producer",
        "PostToolUse",
        &input("producer", &wts[0], "m.py", "Edit"),
    );

    let t0 = std::time::Instant::now();
    let first = stop(&shared, "consumer");
    let second = stop(&shared, "consumer");
    assert!(t0.elapsed() < Duration::from_secs(10), "no waiting: {:?}", t0.elapsed());
    let r = first.expect("the consumer is nudged once to adapt to the published contract");
    assert!(r.contains("still working"), "{r}");
    assert_eq!(second, None, "nudged once, then it may finish");
    assert_eq!(
        shared.lock().unwrap().agents["consumer"].stats.gate_blocks,
        0,
        "the nudge does not use up the turn budget"
    );
}

/// Without a repair pass after integration, an agent whose own check fails is
/// sent back once at the finish gate even when a silent hand-off just ran that
/// check: the hand-off's result is not an attempt the agent already made. With
/// the repair pass (the default), the hand-off's result stays the reference.
#[test]
fn without_a_repair_pass_a_failing_check_after_a_silent_hand_off_gets_a_turn() {
    for repair in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        fs::write(root.join("m.py"), BASE).unwrap();
        fs::write(
            root.join("check.sh"),
            "[ -f test_details.py ] && exit 0\necho 'ImportError: Failed to import test module: test_details'\necho 'ERROR tests::test_details - not found'\nexit 1\n",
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
            Duration::from_millis(500),
        )
        .unwrap();
        st.regions = true;
        st.lean = true;
        st.repair_after_integration = repair;
        let mut wts = Vec::new();
        for name in ["owner", "yielder"] {
            let wt = tmp.path().join("wt").join(name);
            repo.worktree_add(&wt, &format!("b/{name}"), &base).unwrap();
            st.add_agent(name, wt.clone(), format!("b/{name}"), "task");
            wts.push(wt);
        }
        st.agents.get_mut("owner").unwrap().check = Some("sh check.sh".into());
        let shared: Shared = Arc::new(Mutex::new(st));
        let (owner_wt, yielder_wt) = (&wts[0], &wts[1]);
        edit(
            &shared,
            "owner",
            owner_wt,
            &format!("{BASE}\n\ndef c():\n    return 3\n"),
        );
        edit(
            &shared,
            "yielder",
            yielder_wt,
            &format!("{BASE}\n\ndef d():\n    return 4\n"),
        );
        assert_eq!(stop(&shared, "yielder"), None);
        // The owner wrote its tests under another name: its check finds none.
        fs::write(owner_wt.join("test_other.py"), "def test_ok():\n    pass\n").unwrap();
        let decision = stop(&shared, "owner");
        if repair {
            assert_eq!(
                decision, None,
                "with a repair pass the hand-off's result is the reference"
            );
        } else {
            assert!(
                decision.is_some(),
                "without a repair pass a failing check must give the agent its turn"
            );
            fs::rename(owner_wt.join("test_other.py"), owner_wt.join("test_details.py")).unwrap();
            assert_eq!(stop(&shared, "owner"), None, "fixed: it finishes");
        }
    }
}

/// Lean gate: an agent that yielded lines (undid its own change to them while
/// the owner worked) always gets a turn after the hand-off, even when its check
/// passes: no test may cover the change it has to make again. A silent finish
/// here dropped the yielding agent's feature in a two-agent run (2026-12-18).
#[test]
fn lean_hand_off_after_yielding_lines_always_gets_a_turn() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("m.py"), BASE).unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);
    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("HEAD").unwrap();
    let mut st = State::new(
        repo.clone(),
        base.clone(),
        Mode::Enforce,
        None,
        Duration::from_millis(500),
    )
    .unwrap();
    st.regions = true;
    st.lean = true;
    // The mode in which lean agents are still told to step back.
    st.finish_without_waiting = true;
    let mut wts = Vec::new();
    for name in ["owner", "yielder"] {
        let wt = tmp.path().join("wt").join(name);
        repo.worktree_add(&wt, &format!("b/{name}"), &base).unwrap();
        st.add_agent(name, wt.clone(), format!("b/{name}"), "task");
        wts.push(wt);
    }
    // A check that passes whatever the yielder does to those lines.
    st.agents.get_mut("yielder").unwrap().check = Some(if cfg!(windows) { "exit 0".into() } else { "true".into() });
    let shared: Shared = Arc::new(Mutex::new(st));
    let (owner_wt, yielder_wt) = (&wts[0], &wts[1]);
    edit(&shared, "owner", owner_wt, &BASE.replace("return 1", "return 10"));
    let out = edit(&shared, "yielder", yielder_wt, &BASE.replace("return 1", "return 11"));
    assert!(out.contains("region conflict"), "{out}");
    // The yielder steps back from the owner's lines, as told.
    edit(&shared, "yielder", yielder_wt, BASE);
    assert_eq!(stop(&shared, "owner"), None);
    let reason = stop(&shared, "yielder").expect("a turn to redo the yielded change, not a silent finish");
    assert!(reason.contains("make it again on top of theirs"), "{reason}");
    assert!(
        fs::read_to_string(yielder_wt.join("m.py"))
            .unwrap()
            .contains("return 10")
    );
}

/// Agents `names` (in this order of rank) working lean on `BASE`.
fn lean_agents(names: &[&str], max_wait: Duration) -> (tempfile::TempDir, Repo, Shared, Vec<std::path::PathBuf>) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("m.py"), BASE).unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);
    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("HEAD").unwrap();
    let mut st = State::new(repo.clone(), base.clone(), Mode::Enforce, None, max_wait).unwrap();
    st.regions = true;
    st.lean = true;
    st.silent_waits = true;
    let mut wts = Vec::new();
    for name in names {
        let wt = tmp.path().join("wt").join(name);
        repo.worktree_add(&wt, &format!("b/{name}"), &base).unwrap();
        st.add_agent(name, wt.clone(), format!("b/{name}"), "task");
        wts.push(wt);
    }
    (tmp, repo, Arc::new(Mutex::new(st)), wts)
}

/// The first agent ready goes first: it does not wait for a slower teammate
/// that changed the same lines, and that one gets its version once.
#[test]
fn the_first_agent_ready_does_not_wait_for_a_slow_owner() {
    let (_tmp, repo, shared, wts) = lean_agents(&["slow", "f1", "f2"], Duration::from_secs(150));
    let started = std::time::Instant::now();
    edit(&shared, "slow", &wts[0], &BASE.replace("return 1", "return 10"));
    // Nor is it asked to take its lines out, which would make it wait.
    let said = edit(&shared, "f1", &wts[1], &BASE.replace("return 1", "return 11"));
    assert!(said.is_empty(), "{said}");
    assert_eq!(stop(&shared, "f1"), None);
    edit(&shared, "f2", &wts[2], &BASE.replace("return 1", "return 12"));
    assert!(stop(&shared, "f2").expect("f1's version").contains("`f1`"));
    edit(&shared, "f2", &wts[2], &BASE.replace("return 1", "return 11 + 12"));
    assert_eq!(stop(&shared, "f2"), None);
    // Far below the wait limit, even where every git call is slow.
    assert!(started.elapsed() < Duration::from_secs(120), "nobody waited");
    // The slow one gets both in one go: f2's work already holds f1's.
    assert!(stop(&shared, "slow").expect("their version").contains("`f2`"));
    edit(
        &shared,
        "slow",
        &wts[0],
        &BASE.replace("return 1", "return 11 + 12 + 10"),
    );
    assert_eq!(stop(&shared, "slow"), None);
    for b in ["b/f1", "b/f2"] {
        assert!(repo.merge_tree(b, "b/slow").unwrap().clean);
    }
}

/// Several finished teammates collide with one agent but not with each other:
/// it resolves their combined work in one turn, not one turn for each.
#[test]
fn colliding_with_several_finished_teammates_takes_one_turn() {
    let (_tmp, repo, shared, wts) = lean_agents(&["x", "y", "last"], Duration::from_secs(5));
    let both = |a: &str, b: &str| {
        BASE.replace("return 1", &format!("return {a}"))
            .replace("return 2", &format!("return {b}"))
    };
    edit(&shared, "last", &wts[2], &both("100", "200"));
    edit(&shared, "x", &wts[0], &both("10", "2"));
    edit(&shared, "y", &wts[1], &both("1", "20"));
    assert_eq!(stop(&shared, "x"), None);
    assert_eq!(stop(&shared, "y"), None);
    let reason = stop(&shared, "last").expect("both versions");
    assert!(reason.contains("`x`, `y` finished"), "{reason}");
    // Windows checks files out with CRLF.
    let text = fs::read_to_string(wts[2].join("m.py")).unwrap().replace("\r\n", "\n");
    assert!(text.contains("return 10\n") && text.contains("return 20\n"), "{text}");
    edit(&shared, "last", &wts[2], &both("10 + 100", "20 + 200"));
    assert_eq!(stop(&shared, "last"), None);
    let st = shared.lock().unwrap();
    assert_eq!(
        st.agents["last"].merged_producers,
        ["x".to_owned(), "y".to_owned()].into()
    );
    assert!(repo.is_ancestor("b/x", "b/last") && repo.is_ancestor("b/y", "b/last"));
}

/// The one merge an agent gets holds all finished work, also what does not
/// collide with its own, and brings no warnings about the files it added.
#[test]
fn the_merge_to_resolve_holds_all_finished_work() {
    let (_tmp, _repo, shared, wts) = lean_agents(&["x", "helper", "last"], Duration::from_secs(5));
    edit(&shared, "last", &wts[2], &BASE.replace("return 1", "return 100"));
    edit(&shared, "x", &wts[0], &BASE.replace("return 1", "return 10"));
    let new_file = wts[1].join("helper.py");
    fs::write(&new_file, "def helper():\n    return 3\n").unwrap();
    let written = json!({
        "session_id": "s-helper",
        "tool_name": "Write",
        "tool_input": { "file_path": new_file.to_string_lossy() },
    });
    live::handle(&shared, "helper", "PostToolUse", &written);
    assert_eq!(stop(&shared, "x"), None);
    assert_eq!(stop(&shared, "helper"), None);
    let reason = stop(&shared, "last").expect("x's version");
    assert!(reason.contains("`x` finished"), "{reason}");
    assert!(wts[2].join("helper.py").is_file());
    let told = edit(&shared, "last", &wts[2], &BASE.replace("return 1", "return 10 + 100"));
    assert!(!format!("{told:?}").contains("file-existence"), "{told:?}");
    {
        let st = shared.lock().unwrap();
        assert!(st.agents["last"].merged_producers.contains("helper"));
        assert!(st.agents["last"].file_notes.is_empty());
    }
    assert_eq!(stop(&shared, "last"), None);
}

/// An agent that is resolving a conflict is not overtaken again by one that has
/// resolved none: that one waits the short while and then combines both.
#[test]
fn an_agent_resolving_a_conflict_is_not_overtaken_again() {
    let (_tmp, _repo, shared, wts) = lean_agents(&["late", "slow", "f"], Duration::from_secs(20));
    edit(&shared, "slow", &wts[1], &BASE.replace("return 1", "return 10"));
    edit(&shared, "f", &wts[2], &BASE.replace("return 1", "return 11"));
    assert_eq!(stop(&shared, "f"), None);
    assert!(stop(&shared, "slow").expect("f's version").contains("`f`"));
    // `slow` is at it when `late`, of whatever rank, is ready on the same line.
    edit(&shared, "late", &wts[0], &BASE.replace("return 1", "return 12"));
    let s2 = shared.clone();
    let late = std::thread::spawn(move || stop(&s2, "late"));
    std::thread::sleep(Duration::from_secs(2));
    assert!(!late.is_finished(), "waits for the short while");
    edit(&shared, "slow", &wts[1], &BASE.replace("return 1", "return 11 + 10"));
    assert_eq!(stop(&shared, "slow"), None, "one conflict turn only");
    let reason = late.join().unwrap().expect("both versions, in one turn");
    assert!(reason.contains("`slow`"), "{reason}");
    edit(
        &shared,
        "late",
        &wts[0],
        &BASE.replace("return 1", "return 11 + 10 + 12"),
    );
    assert_eq!(stop(&shared, "late"), None);
}

/// A teammate's finished work changes a function this agent calls and collides
/// with its code: one turn, with the merge to resolve and the calls to update.
#[test]
fn a_changed_contract_that_collides_comes_with_the_merge() {
    let (_tmp, _repo, shared, wts) = lean_agents(&["producer", "other", "user"], Duration::from_secs(5));
    let read = json!({
        "session_id": "s-user",
        "tool_name": "Read",
        "tool_input": { "file_path": wts[2].join("m.py").to_string_lossy() },
    });
    live::handle(&shared, "user", "PostToolUse", &read);
    // `user` calls a() in a file of its own, and changes b() as `other` does.
    fs::write(
        wts[2].join("u.py"),
        "from m import a\n\n\ndef mine():\n    return a()\n",
    )
    .unwrap();
    edit(&shared, "user", &wts[2], &BASE.replace("return 2", "return 200"));
    let theirs = BASE.replace("def a():\n    return 1", "def a(x):\n    return x");
    edit(&shared, "producer", &wts[0], &theirs);
    edit(&shared, "other", &wts[1], &BASE.replace("return 2", "return 20"));
    assert_eq!(stop(&shared, "producer"), None);
    assert_eq!(stop(&shared, "other"), None);
    let reason = stop(&shared, "user").expect("one turn for all of it");
    assert!(reason.contains("`other` finished"), "{reason}");
    assert!(reason.contains("m.a is now: def a(x)"), "{reason}");
    assert!(!reason.contains("by hand"), "{reason}");
    assert!(fs::read_to_string(wts[2].join("m.py")).unwrap().contains("<<<<<<<"));
    fs::write(
        wts[2].join("u.py"),
        "from m import a\n\n\ndef mine():\n    return a(1)\n",
    )
    .unwrap();
    edit(&shared, "user", &wts[2], &theirs.replace("return 2", "return 20 + 200"));
    assert_eq!(stop(&shared, "user"), None);
}

/// Two colliding agents that finish at the same moment never both pass
/// without one having the other's work.
#[test]
fn colliding_agents_finishing_together_never_miss_each_other() {
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| (0..3).for_each(|_| three_agents_finish_together()));
        }
    });
}

fn three_agents_finish_together() {
    const NAMES: [&str; 3] = ["a", "b", "c"];
    let (_tmp, repo, shared, wts) = lean_agents(&NAMES, Duration::from_secs(20));
    for (i, n) in NAMES.iter().enumerate() {
        shared.lock().unwrap().agents.get_mut(*n).unwrap().check = Some("sleep 0.05".into());
        edit(&shared, n, &wts[i], &BASE.replace("return 1", &format!("return 1{i}")));
    }
    std::thread::scope(|s| {
        for (i, n) in NAMES.iter().enumerate() {
            let (shared, wt) = (&shared, &wts[i]);
            s.spawn(move || {
                for turn in 0..5 {
                    if stop(shared, n).is_none() {
                        return;
                    }
                    edit(shared, n, wt, &BASE.replace("return 1", &format!("return 1{i}{turn}")));
                }
                panic!("{n} never finished");
            });
        }
    });
    for (x, y) in [("a", "b"), ("a", "c"), ("b", "c")] {
        assert!(
            repo.merge_tree(&format!("b/{x}"), &format!("b/{y}")).unwrap().clean,
            "{x} and {y} finished without each other's work"
        );
    }
}

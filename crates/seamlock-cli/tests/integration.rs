//! Integration of the agents' branches at the end of a run.

use std::fs;
use std::path::Path;
use std::process::Command;

use seamlock_cli::run::{Integration, integrate_branches};
use seamlock_git::Repo;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "merge.conflictstyle=diff3",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

const BASE: &str = "a = 1\nb = 2\nc = 3\nd = 4\ne = 5\n";

/// Two agents change the same line, so their branches can't both merge; a third agent received both during the run
/// and settled the line itself, so its branch holds both and its own resolution.
fn setup(root: &Path) {
    fs::create_dir_all(root).unwrap();
    git(root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("m.py"), BASE).unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "base"]);
    let branch = |name: &str, from: &str, text: &str| {
        git(root, &["checkout", "-q", "-b", &format!("seamlock/r1/{name}"), from]);
        fs::write(root.join("m.py"), text).unwrap();
        git(root, &["commit", "-qam", name]);
    };
    branch("p1", "main", "a = 1\nb = 2\nc = 30\nd = 4\ne = 5\n");
    branch("p2", "main", "a = 1\nb = 2\nc = 300\nd = 4\ne = 5\n");
    // x starts from p1, takes p2 with its conflict settled (both values kept), and adds its own line.
    git(root, &["checkout", "-q", "-b", "seamlock/r1/x", "seamlock/r1/p1"]);
    let _ = Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "merge",
            "-q",
            "seamlock/r1/p2",
        ])
        .current_dir(root)
        .output();
    fs::write(root.join("m.py"), "a = 1\nb = 2\nc = 30 + 300\nd = 4\ne = 5\nf = 6\n").unwrap();
    git(root, &["commit", "-qam", "x settles c"]);
    git(root, &["checkout", "-q", "main"]);
}

#[test]
fn a_branch_holding_everything_integrated_so_far_is_taken_as_its_agent_left_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    setup(&root);
    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("main").unwrap();
    let iwt = tmp.path().join("integration");
    repo.worktree_add(&iwt, "seamlock/r1/integration", &base).unwrap();

    // p1 merges; p2 conflicts with it (left out); x holds p1 (and p2), so re-merging it would conflict only where
    // the integration has p1's line and x settled the same line differently: x's tree is taken.
    let mut integration = Integration {
        order: vec!["p1".into(), "p2".into(), "x".into()],
        ..Default::default()
    };
    let done = integrate_branches(&repo, "r1", &iwt, &mut integration, true).unwrap();
    // p2's own merge conflicted, but x holds all of p2: nothing of p2 is lost,
    // so it is absorbed, not a conflict (no false NEEDS ATTENTION).
    assert!(integration.conflicts.is_empty(), "{:?}", integration.conflicts);
    assert_eq!(integration.absorbed.keys().collect::<Vec<_>>(), ["p2"]);
    assert_eq!(done.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["p1", "x"]);
    assert_eq!(
        fs::read_to_string(iwt.join("m.py")).unwrap().replace("\r\n", "\n"),
        "a = 1\nb = 2\nc = 30 + 300\nd = 4\ne = 5\nf = 6\n"
    );
    let head = repo.rev_parse("seamlock/r1/integration").unwrap();
    for b in ["p1", "p2", "x"] {
        assert!(
            repo.is_ancestor(&repo.rev_parse(&format!("seamlock/r1/{b}")).unwrap(), &head),
            "{b} not an ancestor"
        );
    }
}

#[test]
fn a_branch_missing_something_already_integrated_is_never_taken_whole() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    setup(&root);
    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("main").unwrap();
    let iwt = tmp.path().join("integration");
    repo.worktree_add(&iwt, "seamlock/r1/integration", &base).unwrap();

    // p2 first, then p1: p1 doesn't hold p2, so its conflict stays a conflict.
    let mut integration = Integration {
        order: vec!["p2".into(), "p1".into()],
        ..Default::default()
    };
    integrate_branches(&repo, "r1", &iwt, &mut integration, true).unwrap();
    assert_eq!(integration.conflicts.keys().collect::<Vec<_>>(), ["p1"]);
    assert!(integration.adopted.is_empty());
    assert_eq!(
        fs::read_to_string(iwt.join("m.py")).unwrap().replace("\r\n", "\n"),
        "a = 1\nb = 2\nc = 300\nd = 4\ne = 5\n"
    );
}

/// Two agents insert a function at the same place; the integration unites them with p1's first. A third agent
/// received them in the other order during the run (p2's first) and built on that, so merging its branch again
/// conflicts although it holds both: the integration takes its tree.
#[test]
fn branches_combined_differently_during_the_run_are_not_merged_again() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    let base = "class Backend:\n    def a(self):\n        return 1\n\n    def z(self):\n        return 26\n";
    fs::write(root.join("m.py"), base).unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);
    let insert = |extra: &str| base.replace("    def z(self):", &format!("{extra}    def z(self):"));
    let p1 = "    def p1(self):\n        return 'one'\n\n";
    let p2 = "    def p2(self):\n        return 'two'\n\n";
    for (name, text) in [("p1", insert(p1)), ("p2", insert(p2))] {
        git(&root, &["checkout", "-q", "-b", &format!("seamlock/r1/{name}"), "main"]);
        fs::write(root.join("m.py"), text).unwrap();
        git(&root, &["commit", "-qam", name]);
    }
    // x: from p2, takes p1 after p2's function (the hand-off's order), then uses both.
    git(&root, &["checkout", "-q", "-b", "seamlock/r1/x", "seamlock/r1/p2"]);
    let _ = Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "merge",
            "-q",
            "seamlock/r1/p1",
        ])
        .current_dir(&root)
        .output();
    let mut x = insert(&format!("{p2}{p1}"));
    x.push_str("\n    def both(self):\n        return self.p1() + self.p2()\n");
    fs::write(root.join("m.py"), &x).unwrap();
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "x uses both"]);
    git(&root, &["checkout", "-q", "main"]);

    let repo = Repo::open(&root).unwrap();
    let start = repo.rev_parse("main").unwrap();
    let iwt = tmp.path().join("integration");
    repo.worktree_add(&iwt, "seamlock/r1/integration", &start).unwrap();
    let mut integration = Integration {
        order: vec!["p1".into(), "p2".into(), "x".into()],
        ..Default::default()
    };
    let done = integrate_branches(&repo, "r1", &iwt, &mut integration, true).unwrap();
    assert!(
        integration.conflicts.is_empty(),
        "conflicts: {:?}",
        integration.conflicts
    );
    assert_eq!(
        integration.unions.keys().collect::<Vec<_>>(),
        ["p2"],
        "p2 is united with p1"
    );
    assert_eq!(
        integration.adopted.keys().collect::<Vec<_>>(),
        ["x"],
        "x's own tree is taken"
    );
    assert_eq!(done.len(), 3);
    assert_eq!(
        fs::read_to_string(iwt.join("m.py")).unwrap().replace("\r\n", "\n"),
        x,
        "unions {:?} adopted {:?}",
        integration.unions,
        integration.adopted
    );
}

#[test]
fn without_union_merges_nothing_is_ever_taken_whole() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    setup(&root);
    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("main").unwrap();
    let iwt = tmp.path().join("integration");
    repo.worktree_add(&iwt, "seamlock/r1/integration", &base).unwrap();
    let mut integration = Integration {
        order: vec!["p1".into(), "p2".into(), "x".into()],
        ..Default::default()
    };
    integrate_branches(&repo, "r1", &iwt, &mut integration, false).unwrap();
    assert!(integration.adopted.is_empty());
}
/// p2 conflicts with p1 at its turn; x, integrated later, holds both. p2 got one
/// more change since x took it: against the final result it merges cleanly.
#[test]
fn a_branch_left_out_at_its_turn_is_tried_again_at_the_end() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    setup(&root);
    git(&root, &["checkout", "-q", "seamlock/r1/p2"]);
    fs::write(root.join("extra.py"), "late = 1\n").unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "p2 goes on"]);
    git(&root, &["checkout", "-q", "main"]);
    let repo = Repo::open(&root).unwrap();
    let base = repo.rev_parse("main").unwrap();
    let iwt = tmp.path().join("integration");
    repo.worktree_add(&iwt, "seamlock/r1/integration", &base).unwrap();
    let mut integration = Integration {
        order: vec!["p1".into(), "p2".into(), "x".into()],
        ..Default::default()
    };
    integrate_branches(&repo, "r1", &iwt, &mut integration, true).unwrap();
    assert!(integration.conflicts.is_empty(), "{:?}", integration.conflicts);
    assert!(iwt.join("extra.py").is_file());
    assert!(fs::read_to_string(iwt.join("m.py")).unwrap().contains("c = 30 + 300"));
}

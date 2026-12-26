//! Projects without git: the history Seamlock keeps, undo, and putting the
//! AIs' work into the folder.

use seamlock_cli::history::{self, Applied};
use std::path::Path;
use std::process::{Command, Output};

fn write(root: &Path, file: &str, text: &str) {
    let p = root.join(file);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

fn read(root: &Path, file: &str) -> String {
    std::fs::read_to_string(root.join(file)).unwrap_or_else(|_| "<none>".into())
}

fn git(root: &Path, args: &[&str]) -> String {
    let o = Command::new("git").current_dir(root).args(args).output().unwrap();
    assert!(
        o.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).trim().to_owned()
}

fn seamlock(dir: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_seamlock"))
        .current_dir(dir)
        .args(args)
        .env("SEAMLOCK_HOME", home)
        .env("SEAMLOCK_AUTOSAVE_SECS", "1")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap()
}

fn said(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[test]
fn undo_goes_back_step_by_step_and_can_be_undone() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path();
    write(d, "app.js", "one\r\n");
    assert!(history::turn_on(d).unwrap().new);
    assert!(!history::save(d, "again").unwrap().new, "nothing changed");
    write(d, "app.js", "two\r\n");
    write(d, "src/new file.js", "new");
    history::save(d, "second").unwrap();
    write(d, "app.js", "three\r\n");

    // Not saved yet: the undo saves it, then goes back to the second save.
    let u = history::undo(d, None).unwrap();
    assert_eq!(u.files, ["app.js"]);
    assert_eq!(read(d, "app.js"), "two\r\n", "line endings stay");
    history::undo(d, None).unwrap();
    assert_eq!(read(d, "app.js"), "one\r\n");
    assert_eq!(read(d, "src/new file.js"), "<none>", "a file that came later is gone");
    assert!(
        history::undo(d, None)
            .unwrap_err()
            .to_string()
            .contains("nothing earlier")
    );

    // Everything is still there, also what was never saved by hand.
    let points = history::list(d, 20).unwrap();
    let before = points.iter().rfind(|p| p.note == "Before undo").unwrap();
    history::undo(d, Some(&before.id)).unwrap();
    assert_eq!(read(d, "app.js"), "three\r\n");
    assert_eq!(read(d, "src/new file.js"), "new");
    assert!(history::undo(d, Some("nonsense")).is_err());
    assert!(history::undo(d, Some("--all")).is_err());
    assert_eq!(read(d, "app.js"), "three\r\n");
}

#[test]
fn secrets_packages_and_big_files_are_left_out_and_survive_an_undo() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path();
    write(d, "app.js", "one");
    write(d, ".env", "KEY=1");
    write(d, "api/.env.local", "KEY=2");
    write(d, ".env.example", "KEY=");
    write(d, "server.pem", "x");
    write(d, "node_modules/x/i.js", "x");
    write(d, "data.sqlite", "x");
    write(d, "dist/index.html", "written by hand");
    std::fs::File::create(d.join("big [1] film.bin"))
        .unwrap()
        .set_len(26 << 20)
        .unwrap();
    write(d, "other/a.txt", "x");
    git(&d.join("other"), &["init", "-q"]);
    // A project with its own history right inside is refused, and nothing is left behind.
    assert!(history::turn_on(d).is_err());
    assert!(!d.join(".git").exists());
    std::fs::create_dir(d.join("lib")).unwrap();
    std::fs::rename(d.join("other"), d.join("lib/other")).unwrap();

    let mut left = history::turn_on(d).unwrap().left_out;
    left.sort();
    assert_eq!(left, ["big [1] film.bin", "lib/other/"]);
    let files = git(d, &["ls-files"]);
    assert_eq!(
        files.lines().collect::<Vec<_>>(),
        [".env.example", "app.js", "dist/index.html"]
    );
    assert!(history::save(d, "x").unwrap().left_out.is_empty(), "said once");

    write(d, "app.js", "two");
    write(d, ".env", "KEY=changed");
    history::undo(d, None).unwrap();
    assert_eq!(read(d, "app.js"), "one");
    assert_eq!(read(d, ".env"), "KEY=changed", "never touched");
    assert!(d.join("big [1] film.bin").exists() && d.join("node_modules/x/i.js").exists());
}

#[test]
fn build_folders_are_left_out_only_where_a_build_writes_them() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path();
    write(d, "package.json", r#"{"scripts":{"build":"vite build"}}"#);
    write(d, "dist/a.js", "x");
    history::turn_on(d).unwrap();
    assert_eq!(git(d, &["ls-files"]), "package.json");
}

#[test]
fn a_unity_project_keeps_its_text_and_leaves_art_to_its_own_version_control() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path();
    for f in [
        "Assets/Player.cs",
        "Assets/Player.cs.meta",
        "Assets/Main.unity",
        "Assets/Hero.png",
        "Assets/Hero.png.meta",
        "Assets/Hero.FBX",
        "Library/cache.bin",
        "Temp/x",
        "ProjectSettings/ProjectVersion.txt",
        ".plastic/plastic.workspace",
        "Game.sln",
        "UserSettings/x",
    ] {
        write(d, f, "x");
    }
    git(d, &["init", "-q"]); // so that `core.ignorecase` is what this disk needs
    history::turn_on(d).unwrap();
    let files = git(d, &["ls-files"]);
    for f in [
        "Assets/Player.cs",
        "Assets/Player.cs.meta",
        "Assets/Main.unity",
        "Assets/Hero.png.meta",
        "ProjectSettings/ProjectVersion.txt",
    ] {
        assert!(files.lines().any(|l| l == f), "{f} in {files}");
    }
    for f in ["Hero.png\n", "Library", "Temp", ".plastic", "Game.sln", "UserSettings"] {
        assert!(!format!("{files}\n").contains(f), "{f} in {files}");
    }
}

#[test]
fn an_own_git_project_is_never_saved_to_or_undone() {
    let t = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let d = t.path();
    write(d, "a.txt", "one");
    git(d, &["init", "-q"]);
    git(d, &["add", "."]);
    git(
        d,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            "mine",
        ],
    );
    let head = git(d, &["rev-parse", "HEAD"]);
    write(d, "a.txt", "two");
    history::save_before(d, "x").unwrap();
    for args in [
        &["undo"][..],
        &["save"],
        &["history", "on", "--yes"],
        &["history", "off", "--yes"],
        &["apply", "x"],
    ] {
        assert!(!seamlock(d, home.path(), args).status.success(), "{args:?}");
    }
    assert!(seamlock(d, home.path(), &["history"]).status.success());
    assert_eq!(git(d, &["rev-parse", "HEAD"]), head);
    assert_eq!(read(d, "a.txt"), "two");
    assert!(!d.join(".git/seamlock-history.lock").exists());
}

#[test]
fn without_a_history_commands_say_what_to_do_and_change_nothing() {
    let t = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let d = t.path();
    write(d, "a.txt", "one");
    for args in [
        &["pair", "claude", "--no-launch"][..],
        &["daemon", "start"],
        &["save"],
        &["history", "on"],
        &["history"],
    ] {
        let o = seamlock(d, home.path(), args);
        assert!(!o.status.success(), "{args:?}");
        assert!(!said(&o).contains("fatal:"), "{}", said(&o));
        assert!(!d.join(".git").exists(), "{args:?}");
    }
    let o = seamlock(d, home.path(), &["pair", "claude", "--no-launch"]);
    assert!(said(&o).contains("seamlock history on"), "{}", said(&o));
    // The home folder itself is not a project.
    let o = Command::new(env!("CARGO_BIN_EXE_seamlock"))
        .current_dir(d)
        .args(["history", "on", "--yes"])
        .env("HOME", d)
        .env("USERPROFILE", d)
        .env("SEAMLOCK_HOME", home.path())
        .output()
        .unwrap();
    assert!(!o.status.success() && !d.join(".git").exists(), "{}", said(&o));
}

#[test]
fn a_repository_without_a_first_commit_gets_one() {
    let t = tempfile::tempdir().unwrap();
    write(t.path(), "a.txt", "one");
    git(t.path(), &["init", "-q"]);
    assert!(history::turn_on(t.path()).unwrap().new);
    assert_eq!(history::list(t.path(), 5).unwrap().len(), 1);
    // And an empty folder works too.
    let e = tempfile::tempdir().unwrap();
    history::turn_on(e.path()).unwrap();
    assert!(history::undo(e.path(), None).is_err());
}

#[test]
fn an_agents_work_reaches_the_folder_next_to_the_persons_own_edits() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path();
    write(d, "a.txt", "1\n2\n3\n4\n5\n6\n7\n8\n");
    history::turn_on(d).unwrap();
    let (claude, _) = seamlock_cli::ambient::ensure_pair_worktree(d, "claude").unwrap();
    let (codex, _) = seamlock_cli::ambient::ensure_pair_worktree(d, "codex").unwrap();
    write(&claude, "a.txt", "1\n2\n3\n4\n5\n6\n7\nclaude\n");
    write(&claude, "b.txt", "new");
    write(&codex, "a.txt", "codex\n2\n3\n4\n5\n6\n7\n8\n");
    // Not saved, and in the same file.
    write(d, "a.txt", "me\n2\n3\n4\n5\n6\n7\n8\n");

    let Applied::Done(mut files) = history::apply(d, "claude").unwrap() else {
        panic!()
    };
    files.sort();
    assert_eq!(files, ["a.txt", "b.txt"]);
    assert_eq!(read(d, "a.txt"), "me\n2\n3\n4\n5\n6\n7\nclaude\n");
    assert_eq!(history::apply(d, "claude").unwrap(), Applied::Nothing);
    // The same line: nothing changes, and nothing is lost.
    assert_eq!(
        history::apply(d, "codex").unwrap(),
        Applied::Conflict(vec!["a.txt".into()])
    );
    assert_eq!(read(d, "a.txt"), "me\n2\n3\n4\n5\n6\n7\nclaude\n");
    assert_eq!(read(&codex, "a.txt"), "codex\n2\n3\n4\n5\n6\n7\n8\n");
    assert!(history::turn_off(d).is_err(), "codex's work is only in the history");
    // Taking the agent's work back leaves the person's edit.
    history::undo(d, None).unwrap();
    assert_eq!(read(d, "a.txt"), "me\n2\n3\n4\n5\n6\n7\n8\n");
    assert_eq!(read(d, "b.txt"), "<none>");
}

#[test]
fn a_runs_result_goes_into_the_folder_only_if_it_is_sound() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path();
    write(d, "a.txt", "one");
    history::turn_on(d).unwrap();
    git(d, &["checkout", "-qb", "seamlock/r1/integration"]);
    write(d, "a.txt", "from the run");
    history::save(d, "work").unwrap();
    git(d, &["checkout", "-q", "main"]);
    history::finish_run(d, "r1", true, false).unwrap();
    history::finish_run(d, "r1", false, true).unwrap();
    assert_eq!(read(d, "a.txt"), "one");
    history::finish_run(d, "r1", true, true).unwrap();
    assert_eq!(read(d, "a.txt"), "from the run");
}

#[test]
fn the_background_helper_saves_by_itself_and_the_history_can_be_deleted() {
    let t = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let d = t.path();
    write(d, "a.txt", "one");
    let o = seamlock(d, home.path(), &["history", "on", "--yes"]);
    assert!(o.status.success(), "{}", said(&o));
    let o = seamlock(d, home.path(), &["daemon", "start"]);
    assert!(o.status.success(), "{}", said(&o));
    write(d, "a.txt", "two");
    let saved = (0..100).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(200));
        history::list(d, 5).unwrap()[0].note == "Saved automatically"
    });
    let off = seamlock(d, home.path(), &["history", "off", "--yes"]);
    assert!(saved);
    assert!(off.status.success(), "{}", said(&off));
    assert!(!d.join(".git").exists());
    assert_eq!(read(d, "a.txt"), "two");
}

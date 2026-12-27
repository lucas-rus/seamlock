//! A history for projects without version control.
//!
//! Seamlock gives every agent its own copy of the project and merges the
//! results, which needs git. For a folder without it, Seamlock can keep the
//! history itself: a plain local repository that it sets up, saves to and
//! restores from, after asking once. The person sees save points and undo,
//! never git. Nothing leaves the computer.
//!
//! Only repositories made here (marked with `seamlock.history`) are ever saved
//! to or restored automatically; someone's own repository is never touched.

use crate::ambient;
use anyhow::{Context, Result, bail};
use seamlock_git::Repo;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Marks a repository whose history Seamlock keeps.
const MARK: &str = "seamlock.history";
const AUTO: &str = "Saved automatically";
/// Names, in a save made by an undo, the save whose files it brought back.
const RESTORED: &str = "Seamlock-Restored: ";
/// Larger files are left out: every version would stay on the disk.
const MAX_FILE: u64 = 25 * 1024 * 1024;
/// Every version of a picture or a model takes its full size again, unlike
/// code. From this size on, a file is saved by itself only now and then.
const BIG_FILE: u64 = 1024 * 1024;
const BIG_FILE_EVERY: std::time::Duration = std::time::Duration::from_secs(600);
/// More new files than any project has: a folder of projects, or a whole disk.
const MAX_FILES: usize = 50_000;

/// Never saved, in any project: secrets, downloaded packages, caches, local
/// databases (undoing the code must not undo the data).
const NEVER: &[&str] = &[
    ".seamlock/",
    ".env",
    ".env.*",
    "!.env.example",
    "!.env.sample",
    "!.env.template",
    "*.pem",
    "*.key",
    "*.p12",
    "*.pfx",
    "*.keystore",
    "*.jks",
    "id_rsa*",
    "id_ed25519*",
    "id_ecdsa*",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".aws/",
    "credentials.json",
    "client_secret*.json",
    "service-account*.json",
    "serviceAccount*.json",
    "secrets.json",
    "secrets.toml",
    "secrets.y*ml",
    "node_modules/",
    ".venv/",
    "venv/",
    "__pycache__/",
    "*.pyc",
    ".pytest_cache/",
    ".mypy_cache/",
    ".ruff_cache/",
    ".next/",
    ".nuxt/",
    ".svelte-kit/",
    ".turbo/",
    ".parcel-cache/",
    ".gradle/",
    ".DS_Store",
    "Thumbs.db",
    "desktop.ini",
    "*.log",
    "*.sqlite",
    "*.sqlite3",
    "*.db",
    "*.db-journal",
    "*.db-wal",
    "*.db-shm",
    // The bookkeeping of other version control.
    ".plastic/",
    ".svn/",
    ".hg/",
    ".p4/",
];

/// What a build writes, left out only where the project's own files say it is
/// a build: elsewhere a folder named `build` or `dist` can be the work itself.
fn build_output(root: &Path) -> Vec<&'static str> {
    let has = |f: &str| root.join(f).exists();
    let ends = |ext: &str| {
        std::fs::read_dir(root).is_ok_and(|rd| {
            rd.flatten()
                .any(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case(ext)))
        })
    };
    let mut out = Vec::new();
    let builds = std::fs::read_to_string(root.join("package.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .is_some_and(|v| v.pointer("/scripts/build").is_some());
    if builds {
        out.extend(["/dist/", "/build/", "/out/"]);
    }
    if has("Cargo.toml") || has("pom.xml") {
        out.push("target/");
    }
    if !is_unity(root) && (ends("sln") || ends("csproj")) {
        out.extend(["bin/", "obj/"]);
    }
    if is_unity(root) {
        out.extend([
            "/[Ll]ibrary/",
            "/[Tt]emp/",
            "/[Oo]bj/",
            "/[Ll]ogs/",
            "/[Uu]ser[Ss]ettings/",
            "/[Bb]uild/",
            "/[Bb]uilds/",
            "/[Mm]emory[Cc]aptures/",
            "/*.csproj",
            "/*.sln",
        ]);
        out.extend(UNITY_ART);
    }
    out
}

/// Art and sound of a Unity project: big, never edited by an agent, and kept
/// by the project's own version control if it has one.
const UNITY_ART: &[&str] = &[
    "*.png",
    "*.jpg",
    "*.jpeg",
    "*.psd",
    "*.psb",
    "*.tga",
    "*.tif",
    "*.tiff",
    "*.exr",
    "*.hdr",
    "*.bmp",
    "*.gif",
    "*.fbx",
    "*.obj",
    "*.blend",
    "*.blend1",
    "*.max",
    "*.ma",
    "*.mb",
    "*.wav",
    "*.mp3",
    "*.ogg",
    "*.aif",
    "*.aiff",
    "*.mp4",
    "*.mov",
    "*.webm",
    "*.ttf",
    "*.otf",
    "*.dll",
    "*.so",
    "*.a",
    "*.aar",
    "*.bundle",
    "*.unitypackage",
];

fn is_unity(root: &Path) -> bool {
    root.join("Assets").is_dir() && root.join("ProjectSettings").is_dir()
}

/// Other version control that looks after this folder.
fn other_version_control(root: &Path) -> Option<&'static str> {
    [
        (".plastic", "Unity Version Control"),
        (".svn", "Subversion"),
        (".hg", "Mercurial"),
        (".p4config", "Perforce"),
    ]
    .into_iter()
    .find(|(f, _)| root.join(f).exists())
    .map(|(_, name)| name)
}

fn git(root: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .context("running git")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_owned())
}

/// What to say where there is neither a repository nor a history.
pub fn needs_history(dir: &Path) -> String {
    format!(
        "{} has no history yet, which Seamlock needs to give each AI its own copy and to undo. Run `seamlock history on` \
         there: it is kept on this computer only, and you don't need to know git. (An AI agent should ask the person \
         first, then run `seamlock history on --yes`.)",
        ambient::clean_canonical(dir).display()
    )
}

/// The main folder of the project at `dir`, if Seamlock keeps its history.
pub fn managed_root(dir: &Path) -> Option<PathBuf> {
    let (_, _, common) = ambient::repo_identity(dir)?;
    let root = common.parent()?.to_path_buf();
    (common.file_name()? == ".git" && git(&root, &["config", "--local", "--get", MARK]).is_ok_and(|v| v == "true"))
        .then_some(root)
}

fn has_first_save(dir: &Path) -> bool {
    git(dir, &["rev-parse", "-q", "--verify", "HEAD^{commit}"]).is_ok()
}

/// Why `dir` cannot be one project, or `None` if it can.
fn unsuitable(dir: &Path, home: Option<&Path>) -> Option<String> {
    let dir = ambient::clean_canonical(dir);
    let open = "Open the folder of one project instead.";
    if dir.parent().is_none() {
        return Some(format!("This is a whole disk. {open}"));
    }
    if let Some(home) = home.map(ambient::clean_canonical) {
        if home.starts_with(&dir) {
            return Some(format!("This folder holds everything of yours. {open}"));
        }
        let shared = [
            "Desktop",
            "Documents",
            "Downloads",
            "OneDrive",
            "Dropbox",
            "Library",
            "AppData",
        ];
        let parent_is_home = dir.parent() == Some(&home) || dir.parent() == Some(&home.join("OneDrive"));
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if parent_is_home && shared.iter().any(|s| s.eq_ignore_ascii_case(&name)) {
            return Some(format!("{name} holds more than one project. {open}"));
        }
    }
    let inner = std::fs::read_dir(&dir)
        .ok()?
        .flatten()
        .find(|e| e.file_name() != ".git" && e.path().join(".git").exists())?;
    Some(format!(
        "There is a project with its own history in here ({}). {open}",
        inner.file_name().to_string_lossy()
    ))
}

fn git_runs() -> bool {
    // On a Mac without the developer tools `git` exists but only asks for them.
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

/// The command that installs git here, from the system's own source. The first
/// of Linux' package managers for which `has` is true; none is known otherwise.
fn git_installer(has: impl Fn(&str) -> bool, root: bool) -> Option<Vec<&'static str>> {
    if cfg!(windows) {
        return has("winget").then(|| "winget install --id Git.Git -e --source winget".split(' ').collect());
    }
    if cfg!(target_os = "macos") {
        return Some(vec!["xcode-select", "--install"]);
    }
    let install = [
        "apt-get install -y git",
        "dnf install -y git",
        "pacman -S --noconfirm git",
        "zypper --non-interactive install git",
        "apk add git",
    ]
    .into_iter()
    .find(|c| has(c.split(' ').next().unwrap_or_default()))?;
    let sudo = if root { None } else { Some("sudo") };
    Some(sudo.into_iter().chain(install.split(' ')).collect())
}

/// `winget` is an alias that can be started but not followed, so only the entry
/// itself is looked at.
fn on_path(program: &str) -> bool {
    let file = format!("{program}{}", std::env::consts::EXE_SUFFIX);
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(&file).symlink_metadata().is_ok()))
}

fn installer_here() -> Option<Vec<&'static str>> {
    let root = Command::new("id")
        .arg("-u")
        .output()
        .is_ok_and(|o| o.stdout.trim_ascii() == b"0");
    git_installer(on_path, root)
}

const NO_GIT: &str = "Seamlock works with a small free program called git, which is not on this computer.";

fn how_to_get_git(installer: Option<&[&str]>) -> String {
    let how = match installer {
        Some(c) => c.join(" "),
        None if cfg!(windows) => "https://git-scm.com/download/win".into(),
        None => "https://git-scm.com/downloads".into(),
    };
    format!("Install it once, open a new terminal and try again; you never have to use it yourself:\n\n    {how}\n")
}

/// `Ok` if git can be used. In a terminal it offers to install it; otherwise,
/// and after a no, it says how to get it.
pub fn git_available() -> Result<()> {
    if git_or_install()? {
        return Ok(());
    }
    bail!("{NO_GIT} {}", how_to_get_git(installer_here().as_deref()))
}

/// True if git can be used, by now at least; false if it is missing and the
/// person was not asked or said no.
fn git_or_install() -> Result<bool> {
    if git_runs() {
        return Ok(true);
    }
    let Some(installer) = installer_here().filter(|_| interactive()) else {
        return Ok(false);
    };
    println!(
        "\n{NO_GIT}\nIt is installed once, and you never have to use it yourself. This would run:\n\n    {}\n",
        installer.join(" ")
    );
    if !ask("Install git now?", true) {
        return Ok(false);
    }
    let ran = Command::new(installer[0]).args(&installer[1..]).status();
    if cfg!(target_os = "macos") {
        wait_for_developer_tools();
    }
    if git_runs() || (cfg!(windows) && use_fresh_git()) {
        println!("\u{2713} git is installed.");
        return Ok(true);
    }
    let what = match ran {
        Ok(s) if s.success() => "git was installed, but this terminal can't find it yet.",
        _ => "git was not installed.",
    };
    bail!("{what} {}", how_to_get_git(Some(&installer)))
}

/// Apple's installer runs in a window of its own; `git` itself must not be
/// called meanwhile, it would open that window again.
fn wait_for_developer_tools() {
    println!("Follow the window that opened. Seamlock goes on when it is done (Ctrl-C to stop waiting).");
    let end = std::time::Instant::now() + std::time::Duration::from_secs(45 * 60);
    while std::time::Instant::now() < end {
        let there = Command::new("xcode-select").arg("-p").output();
        if there.is_ok_and(|o| o.status.success()) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
}

/// A program that runs doesn't see the PATH an installer changed: look where
/// Git for Windows puts itself, and use it for this process and its children.
fn use_fresh_git() -> bool {
    let places = [("ProgramFiles", "Git/cmd"), ("LOCALAPPDATA", "Programs/Git/cmd")];
    let Some(dir) = places
        .iter()
        .filter_map(|(var, sub)| Some(PathBuf::from(std::env::var_os(var)?).join(sub)))
        .find(|d| d.join("git.exe").exists())
    else {
        return false;
    };
    let old = std::env::var_os("PATH").unwrap_or_default();
    let Ok(path) = std::env::join_paths(std::iter::once(dir).chain(std::env::split_paths(&old))) else {
        return false;
    };
    // SAFETY: Windows guards its environment itself; there it is always sound.
    unsafe { std::env::set_var("PATH", path) };
    git_runs()
}

/// What one save did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Saved {
    /// False when nothing had changed since the last one.
    pub new: bool,
    /// Files left out for their size, and folders with a history of their own.
    pub left_out: Vec<String>,
}

/// Start keeping the history of `dir`, with a first save.
pub fn turn_on(dir: &Path) -> Result<Saved> {
    git_available()?;
    let root = match ambient::repo_identity(dir) {
        Some((_, root, _)) if managed_root(dir).is_some() && has_first_save(&root) => {
            bail!("The history is already on.")
        }
        Some((_, root, _)) if has_first_save(&root) => {
            bail!("This project already has a git history, which Seamlock uses. There is nothing to turn on.")
        }
        // `git init` was run, but nothing was ever saved.
        Some((_, root, _)) => root,
        None => ambient::clean_canonical(dir),
    };
    if let Some(why) = unsuitable(&root, crate::hub::user_home().as_deref()) {
        bail!("{why}");
    }
    let made = !root.join(".git").exists();
    let first = (|| {
        if made {
            // Without a template: no hooks of the person's own setup.
            git(&root, &["init", "-q", "--template="])?;
            git(&root, &["symbolic-ref", "HEAD", "refs/heads/main"])?;
        }
        let set = |k: &str, v: &str| git(&root, &["config", "--local", k, v]);
        set(MARK, "true")?;
        // Files come back exactly as they were, whatever git is set to elsewhere.
        set("core.autocrlf", "false")?;
        set("core.safecrlf", "false")?;
        set("core.longpaths", "true")?;
        set("commit.gpgsign", "false")?;
        // Git packs saves together (a fifth of the space) on its own, but by
        // default only after thousands of them.
        set("gc.auto", "500")?;
        if git(&root, &["config", "user.email"]).is_err() {
            set("user.name", "Seamlock")?;
            set("user.email", "seamlock@localhost")?;
        }
        let mut rules = String::from("# What Seamlock leaves out of the history.\n");
        for r in NEVER.iter().copied().chain(build_output(&root)) {
            rules.push_str(r);
            rules.push('\n');
        }
        add_rules(&root, &rules)?;
        let _lock = lock(&root)?;
        let mut saved = save_locked(&root, "First save")?;
        if !has_first_save(&root) {
            // An empty folder: the AIs' copies need something to start from.
            Repo::commit_all(&root, "First save")?;
            saved.new = true;
        }
        Ok(saved)
    })();
    if first.is_err() && made {
        let _ = std::fs::remove_dir_all(root.join(".git"));
    }
    first
}

fn add_rules(root: &Path, rules: &str) -> Result<()> {
    let info = root.join(".git").join("info");
    std::fs::create_dir_all(&info)?;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(info.join("exclude"))?;
    f.write_all(rules.as_bytes())?;
    Ok(())
}

/// One save, undo or merge at a time: the background helper saves as well.
fn lock(root: &Path) -> Result<std::fs::File> {
    let f = std::fs::File::create(root.join(".git").join("seamlock-history.lock"))?;
    f.lock()?;
    Ok(f)
}

/// Save the project as it is now, if Seamlock keeps its history.
pub fn save(dir: &Path, note: &str) -> Result<Saved> {
    let root = managed_root(dir).context("Seamlock doesn't keep the history of this project")?;
    let _lock = lock(&root)?;
    save_locked(&root, note)
}

/// A save by itself. With `hold_big`, changes to big files wait for a later
/// save; without it, only files that have grown past the limit do. Every other
/// kind of save (yours, before a run, before an undo) takes all of them.
/// Returns the new save, if any, and whether a big file was in it.
pub fn save_auto(dir: &Path, hold_big: bool) -> Result<(bool, bool)> {
    let root = managed_root(dir).context("Seamlock doesn't keep the history of this project")?;
    let _lock = lock(&root)?;
    let (mut held, mut big) = (Vec::new(), false);
    let status = git(&root, &["status", "--porcelain", "-z", "-uall", "--no-renames"])?;
    for path in status.split('\0').filter(|e| e.len() > 3).map(|e| &e[3..]) {
        let size = std::fs::symlink_metadata(root.join(path)).map_or(0, |m| if m.is_file() { m.len() } else { 0 });
        if size > MAX_FILE || (hold_big && size >= BIG_FILE) {
            held.push(path.to_owned());
        } else if size >= BIG_FILE {
            big = true;
        }
    }
    if held.is_empty() {
        return Ok((save_locked(&root, AUTO)?.new, big));
    }
    if root.join(".git").join("MERGE_HEAD").exists() {
        return Ok((false, false));
    }
    let new = Repo::commit_except(&root, AUTO, &held)?;
    Ok((new, new && big))
}

/// Before the AIs start: their copies are made from the last save. Does
/// nothing in someone's own repository.
pub fn save_before(dir: &Path, note: &str) -> Result<()> {
    if managed_root(dir).is_some() {
        save(dir, note)?;
    }
    Ok(())
}

fn save_locked(root: &Path, note: &str) -> Result<Saved> {
    if root.join(".git").join("MERGE_HEAD").exists() {
        bail!("a merge is not finished in this folder");
    }
    let listed = git(root, &["ls-files", "-z", "--others", "--exclude-standard"])?;
    let new: Vec<&str> = listed.split('\0').filter(|p| !p.is_empty()).collect();
    if new.len() > MAX_FILES {
        bail!(
            "There are {} new files here, more than a project has. Open the folder of the project itself.",
            new.len()
        );
    }
    let mut saved = Saved::default();
    let mut rules = String::new();
    for p in new {
        // A folder is listed as one entry only if it has a history of its own.
        let too_big = || std::fs::symlink_metadata(root.join(p)).is_ok_and(|m| m.is_file() && m.len() > MAX_FILE);
        if p.ends_with('/') || too_big() {
            rules.push_str(&exact_rule(p));
            saved.left_out.push(p.to_owned());
        }
    }
    if !rules.is_empty() {
        add_rules(root, &rules)?;
    }
    let before = git(root, &["rev-parse", "-q", "--verify", "HEAD"]).unwrap_or_default();
    // Nothing to commit in a folder without files.
    if before.is_empty() && git(root, &["status", "--porcelain"])?.is_empty() {
        return Ok(saved);
    }
    saved.new = Repo::commit_if_dirty(root, note)? != before;
    Ok(saved)
}

/// The ignore rule for exactly this path.
fn exact_rule(path: &str) -> String {
    let mut r = String::from("/");
    for c in path.chars() {
        if matches!(c, '\\' | '*' | '?' | '[' | ' ') {
            r.push('\\');
        }
        r.push(c);
    }
    r.push('\n');
    r
}

/// One entry of the list of save points.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavePoint {
    pub id: String,
    pub when: String,
    pub note: String,
    pub files: usize,
}

/// The save points, newest first.
pub fn list(dir: &Path, max: usize) -> Result<Vec<SavePoint>> {
    let root = managed_root(dir).context("Seamlock doesn't keep the history of this project")?;
    let n = format!("-{max}");
    let log = git(
        &root,
        &[
            "log",
            "--first-parent",
            "-m",
            "--name-only",
            &n,
            "--format=%x01%h%x02%cr%x02%s",
        ],
    )?;
    Ok(log
        .split('\x01')
        .filter_map(|e| {
            let mut lines = e.lines();
            let mut head = lines.next()?.splitn(3, '\x02');
            Some(SavePoint {
                id: head.next().filter(|s| !s.is_empty())?.to_owned(),
                when: head.next()?.to_owned(),
                note: head.next()?.to_owned(),
                files: lines.filter(|l| !l.is_empty()).count(),
            })
        })
        .collect())
}

/// The save whose files `rev` holds: itself, or the one an undo brought back.
fn origin_of(root: &Path, rev: &str) -> Result<String> {
    let mut rev = git(root, &["rev-parse", "--verify", &format!("{rev}^{{commit}}")])?;
    while let Some(from) = git(root, &["log", "-1", "--format=%B", &rev])?
        .lines()
        .find_map(|l| l.strip_prefix(RESTORED).map(str::to_owned))
    {
        rev = from;
    }
    Ok(rev)
}

/// What an undo did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Undone {
    /// The note of the save point the files are back at, and its age.
    pub back_to: String,
    pub files: Vec<String>,
}

/// Bring the project back to save point `to`, or to the one before the latest
/// change. What is there now is saved first, so an undo can be undone.
pub fn undo(dir: &Path, to: Option<&str>) -> Result<Undone> {
    let root = managed_root(dir).with_context(
        || "This project has its own git history, so Seamlock doesn't undo in it. Use git, or your editor, for that.",
    )?;
    let _lock = lock(&root)?;
    let last = git(&root, &["rev-parse", "HEAD"])?;
    let changed = save_locked(&root, "Before undo")?.new;
    let target = match to {
        Some(t) if t.starts_with('-') => bail!("there is no save point {t}"),
        Some(t) => origin_of(&root, t).map_err(|_| anyhow::anyhow!("there is no save point {t}"))?,
        None if changed => origin_of(&root, &last)?,
        None => {
            let from = origin_of(&root, &last)?;
            let before = git(&root, &["rev-parse", "-q", "--verify", &format!("{from}^1")])
                .map_err(|_| anyhow::anyhow!("There is nothing earlier: this is the first save."))?;
            origin_of(&root, &before)?
        }
    };
    let list = git(&root, &["diff", "--name-only", "-z", "HEAD", &target])?;
    let files: Vec<String> = list.split('\0').filter(|f| !f.is_empty()).map(str::to_owned).collect();
    let note = git(&root, &["log", "-1", "--format=%s (%cr)", &target])?;
    if !files.is_empty() {
        // Refuses, before it changes anything, to write over a file that is
        // not in the history.
        git(&root, &["read-tree", "-m", "-u", "HEAD", &target]).context("The files could not be brought back")?;
        let short = git(&root, &["log", "-1", "--format=%s", &target])?;
        Repo::commit_all(&root, &format!("Undo: back to \"{short}\"\n\n{RESTORED}{target}"))?;
    }
    Ok(Undone { back_to: note, files })
}

/// How putting finished work into the project folder went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    Done(Vec<String>),
    Nothing,
    /// Both sides changed the same lines of these files; nothing was changed.
    Conflict(Vec<String>),
}

/// Files outside the history (`.env`, a local database) that a merge would
/// write over: git takes them for worthless and does not ask. They are moved
/// nowhere, only copied to `.seamlock/replaced`.
#[derive(Default)]
struct Aside {
    root: PathBuf,
    copies: PathBuf,
    files: Vec<String>,
}

impl Aside {
    /// A merge that git gave up on takes the other side's file away again, and
    /// the person's own was already gone.
    fn put_back(&self) {
        for f in &self.files {
            let there = self.root.join(f);
            let tracked =
                git(&self.root, &["--literal-pathspecs", "ls-files", "--", f]).map_or(true, |l| !l.is_empty());
            if std::fs::symlink_metadata(&there).is_err() && !tracked {
                if let Some(p) = there.parent() {
                    let _ = std::fs::create_dir_all(p);
                }
                let _ = std::fs::copy(self.copies.join(f), &there);
            }
        }
    }
}

/// Copy aside what merging `rev` would write over. If that fails, nothing may
/// be merged.
fn set_aside(root: &Path, rev: &str) -> Result<Aside> {
    let new = git(
        root,
        &[
            "diff",
            "--name-only",
            "--diff-filter=A",
            "--no-renames",
            "-z",
            "HEAD",
            rev,
        ],
    )?;
    let mut files = std::collections::BTreeSet::new();
    for path in new.split('\0').filter(|p| !p.is_empty()) {
        // The file itself, or a file where the new one needs a folder.
        for end in path.match_indices('/').map(|(i, _)| i).chain([path.len()]) {
            let Ok(meta) = std::fs::symlink_metadata(root.join(&path[..end])) else {
                break;
            };
            if meta.is_dir() && end < path.len() {
                continue;
            }
            if meta.is_file() || meta.is_dir() {
                // The name it really has here: `.ENV` can be `.env` too.
                let real = std::fs::canonicalize(root.join(&path[..end]))
                    .ok()
                    .zip(std::fs::canonicalize(root).ok())
                    .and_then(|(f, d)| Some(f.strip_prefix(d).ok()?.to_string_lossy().replace('\\', "/")))
                    .unwrap_or_else(|| path[..end].to_owned());
                let ignored = git(
                    root,
                    &[
                        "--literal-pathspecs",
                        "ls-files",
                        "-z",
                        "--others",
                        "--ignored",
                        "--exclude-standard",
                        "--",
                        &real,
                    ],
                )?;
                files.extend(ignored.split('\0').filter(|f| !f.is_empty()).map(str::to_owned));
            }
            break;
        }
    }
    let same = |f: &str| {
        let theirs = git(root, &["rev-parse", "-q", "--verify", &format!("{rev}:{f}")]);
        theirs.is_ok_and(|t| git(root, &["hash-object", "--", f]).is_ok_and(|o| o == t))
    };
    let files: Vec<String> = files
        .into_iter()
        .filter(|f| std::fs::symlink_metadata(root.join(f)).is_ok_and(|m| m.is_file()))
        .collect();
    if files.is_empty() {
        return Ok(Aside::default());
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let copies = root.join(".seamlock").join("replaced").join(now.to_string());
    for f in &files {
        let copy = copies.join(f);
        copy.parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::copy(root.join(f), &copy).map(|_| ()))
            .with_context(|| format!("{f} would be written over and could not be copied first"))?;
    }
    // The same content is only needed again if the merge is given up.
    let differ: Vec<&str> = files.iter().filter(|f| !same(f)).map(String::as_str).collect();
    if !differ.is_empty() {
        eprintln!(
            "! This version has its own {}: yours was copied to {} first",
            differ.join(", "),
            copies.display()
        );
    }
    Ok(Aside {
        root: root.to_path_buf(),
        copies,
        files,
    })
}

/// Merge `rev` into the project folder. The person's own edits are saved first
/// and kept; where both changed the same lines, nothing happens at all.
pub fn apply_rev(dir: &Path, rev: &str, note: &str) -> Result<Applied> {
    let root = managed_root(dir).context("Seamlock doesn't keep the history of this project")?;
    let _lock = lock(&root)?;
    save_locked(&root, &format!("Before: {note}"))?;
    let repo = Repo::open(&root)?;
    let before = repo.rev_parse("HEAD")?;
    let rev = repo.rev_parse(rev)?;
    if repo.is_ancestor(&rev, &before) {
        return Ok(Applied::Nothing);
    }
    let aside = set_aside(&root, &rev)?;
    let merged = Repo::merge_into(&root, &rev, note)?;
    aside.put_back();
    if !merged.clean {
        if merged.conflicted_files.is_empty() {
            bail!(
                "The result could not be put into the folder; nothing was changed. A file may be open in another program."
            );
        }
        return Ok(Applied::Conflict(merged.conflicted_files));
    }
    let list = git(&root, &["diff", "--name-only", "-z", &before, "HEAD"])?;
    Ok(Applied::Done(
        list.split('\0').filter(|f| !f.is_empty()).map(str::to_owned).collect(),
    ))
}

/// Put the work of a paired agent (`claude`) or of a run into the folder.
pub fn apply(dir: &Path, name: &str) -> Result<Applied> {
    let root = managed_root(dir).context(
        "This project has its own git history: merge the agent's branch with git, or with `seamlock merge`.",
    )?;
    let slot = ambient::sanitize_slot(name);
    if let Some(p) = ambient::list_pair_worktrees(&root)?
        .into_iter()
        .find(|p| p.slot == slot || p.slot == name)
    {
        Repo::commit_if_dirty(&p.path, &format!("Work of {}", p.slot))?;
        return apply_rev(&root, &p.branch, &format!("Work of {}", p.slot));
    }
    let branch = format!("seamlock/{name}/integration");
    if git(&root, &["rev-parse", "-q", "--verify", &format!("refs/heads/{branch}")]).is_err() {
        bail!("there is no agent or run named `{name}` (`seamlock pairs` lists the agents)");
    }
    apply_rev(&root, &branch, &format!("Result of run {name}"))
}

/// Stop keeping the history and delete it; the project's files stay.
pub fn turn_off(dir: &Path) -> Result<()> {
    let root = managed_root(dir).context("Seamlock doesn't keep the history of this project")?;
    if !git(&root, &["remote"])?.is_empty() {
        bail!("This history is also connected to another place (such as GitHub), so Seamlock leaves it alone.");
    }
    let busy: Vec<String> = ambient::list_pair_worktrees(&root)?
        .into_iter()
        .filter(|p| !p.is_safe_to_auto_unpair())
        .map(|p| p.slot)
        .collect();
    if !busy.is_empty() {
        bail!(
            "These agents have work that is not in your folder yet: {}. Use `seamlock apply <name>` or `seamlock unpair \
             <name> --force` first.",
            busy.join(", ")
        );
    }
    let _ = ambient::stop_daemon(&root);
    for d in ["worktrees", "runs"] {
        let _ = std::fs::remove_dir_all(root.join(".seamlock").join(d));
    }
    std::fs::remove_dir_all(root.join(".git")).context("deleting the history")
}

/// Who keeps the history of a project, for the start screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Keeper {
    /// Nobody yet.
    Nobody,
    /// The project's own git repository.
    Yours,
    /// Seamlock: how many saves, and when the last one was made.
    Seamlock { saves: usize, last: String },
}

pub fn keeper(dir: &Path) -> Keeper {
    let Some(root) = managed_root(dir) else {
        let own = ambient::repo_identity(dir).is_some_and(|(_, root, _)| has_first_save(&root));
        return if own { Keeper::Yours } else { Keeper::Nobody };
    };
    let count = git(&root, &["rev-list", "--count", "--first-parent", "HEAD"]).ok();
    Keeper::Seamlock {
        saves: count.and_then(|n| n.parse().ok()).unwrap_or(0),
        last: git(&root, &["log", "-1", "--format=%cr"]).unwrap_or_default(),
    }
}

/// The question, asked once per project.
fn ask(question: &str, default_yes: bool) -> bool {
    print!("{question} {} ", if default_yes { "[Y/n]" } else { "[y/N]" });
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).unwrap_or(0) == 0 {
        return false;
    }
    match line.trim().to_ascii_lowercase().as_str() {
        "" => default_yes,
        a => matches!(a, "y" | "yes" | "d" | "da"),
    }
}

fn interactive() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// Ask, and start the history. False if the person said no.
fn offer(dir: &Path) -> Result<bool> {
    let shown = ambient::clean_canonical(dir);
    println!(
        "\n{} doesn't use git, so nothing here can be undone yet.\n\nSeamlock can save versions of it: before AIs start, when \
         their work arrives, and while you edit.\nThen several AIs can work at the same time, and you can take back what \
         they do.\n\n  \u{2022} The versions stay on this computer, in the project folder. Nothing is uploaded.\n  \u{2022} \
         Left out: passwords and keys (.env files), downloaded packages, files over 25 MB.\n  \u{2022} You can turn it \
         off again: `seamlock history off`.\n",
        shown.display()
    );
    if !ask("Save versions of this project?", true) {
        return Ok(false);
    }
    print_turned_on(&shown, &turn_on(dir)?);
    Ok(true)
}

fn print_turned_on(dir: &Path, saved: &Saved) {
    println!(
        "\u{2713} On, and the first version is saved. `seamlock undo` takes the latest change back, `seamlock history` lists \
         the versions."
    );
    print_left_out(saved);
    if is_unity(dir) {
        println!(
            "  Unity project: scripts, scenes and other text files are saved; pictures, models and sounds are not."
        );
    }
    if let Some(name) = other_version_control(dir) {
        println!(
            "  {name} stays in charge of this project: check your changes in there as usual, but not `.git` and `.seamlock`."
        );
    }
}

fn print_left_out(saved: &Saved) {
    for f in saved.left_out.iter().take(5) {
        let why = if f.ends_with('/') {
            "has its own history"
        } else {
            "over 25 MB"
        };
        println!("  Left out ({why}): {f}");
    }
    if saved.left_out.len() > 5 {
        println!("  ... and {} more", saved.left_out.len() - 5);
    }
}

/// Before a command that needs a history: ask for it if there is none.
pub fn ensure(dir: &Path) -> Result<()> {
    git_available()?;
    let has = ambient::repo_identity(dir).is_some_and(|(_, root, _)| has_first_save(&root));
    if has || (interactive() && offer(dir)?) {
        return Ok(());
    }
    bail!("{}", needs_history(dir))
}

/// Where the projects are listed whose person said no in the start screen.
fn declined_file() -> Result<PathBuf> {
    Ok(ambient::seamlock_home()?.join("no-history"))
}

/// Once per project, when the start screen opens in one without a history.
pub fn offer_at_start(dir: &Path) -> Result<()> {
    let dir = ambient::clean_canonical(dir);
    let has = ambient::repo_identity(&dir).is_some_and(|(_, root, _)| has_first_save(&root));
    let empty = std::fs::read_dir(&dir).is_ok_and(|mut d| d.next().is_none());
    if has || empty || unsuitable(&dir, crate::hub::user_home().as_deref()).is_some() {
        return Ok(());
    }
    let file = declined_file()?;
    let line = dir.to_string_lossy().into_owned();
    if std::fs::read_to_string(&file).is_ok_and(|t| t.lines().any(|l| l == line)) {
        return Ok(());
    }
    if !git_or_install()? || !offer(&dir)? {
        println!("OK. You won't be asked again here; `/history` turns it on.");
        if let Some(p) = file.parent() {
            std::fs::create_dir_all(p)?;
        }
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(file)?;
        writeln!(f, "{line}")?;
    }
    Ok(())
}

pub fn cmd_on(dir: &Path, yes: bool) -> Result<()> {
    if yes || !interactive() {
        if !yes {
            bail!("Add --yes to turn the history on without a question.");
        }
        let saved = turn_on(dir)?;
        print_turned_on(&ambient::clean_canonical(dir), &saved);
        return Ok(());
    }
    if ambient::repo_identity(dir).is_some_and(|(_, root, _)| has_first_save(&root)) {
        turn_on(dir)?; // says why there is nothing to do
    }
    git_available()?;
    if let Some(why) = unsuitable(dir, crate::hub::user_home().as_deref()) {
        bail!("{why}");
    }
    offer(dir).map(|_| ())
}

pub fn cmd_off(dir: &Path, yes: bool) -> Result<()> {
    if managed_root(dir).is_none() {
        bail!("Seamlock doesn't keep the history of this project.");
    }
    if !yes
        && !(interactive()
            && ask(
                "Delete all save points? Your files stay, but undo will not work any more.",
                false,
            ))
    {
        bail!("Nothing was deleted.");
    }
    turn_off(dir)?;
    println!("The history is deleted. Your files are unchanged.");
    Ok(())
}

pub fn cmd_list(dir: &Path) -> Result<()> {
    if managed_root(dir).is_none() {
        return match ambient::repo_identity(dir) {
            Some((_, root, _)) if has_first_save(&root) => {
                println!("This project has its own git history, which Seamlock uses and doesn't change.");
                Ok(())
            }
            _ => ensure(dir),
        };
    }
    for s in list(dir, 20)? {
        println!(
            "{}  {:<16} {} ({} file{})",
            s.id,
            s.when,
            s.note,
            s.files,
            if s.files == 1 { "" } else { "s" }
        );
    }
    println!("\nGo back to one with `seamlock undo <id>`.");
    if let Some(root) = managed_root(dir) {
        println!("All saves together take {}.", size_text(size_on_disk(&root)?));
    }
    Ok(())
}

/// The space of everything saved, in bytes.
pub fn size_on_disk(root: &Path) -> Result<u64> {
    let out = git(root, &["count-objects", "-v"])?;
    let kib = |key: &str| -> u64 {
        out.lines()
            .find_map(|l| l.strip_prefix(key))
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0)
    };
    Ok((kib("size:") + kib("size-pack:")) * 1024)
}

fn size_text(bytes: u64) -> String {
    let mb = bytes as f64 / 1e6;
    if mb >= 1000.0 {
        format!("{:.1} GB", mb / 1000.0)
    } else if mb >= 10.0 {
        format!("{mb:.0} MB")
    } else {
        format!("{:.1} MB", mb.max(0.1))
    }
}

pub fn cmd_save(dir: &Path, note: &str) -> Result<()> {
    if managed_root(dir).is_none() && ambient::repo_identity(dir).is_some_and(|(_, root, _)| has_first_save(&root)) {
        bail!("This project has its own git history: commit with git there.");
    }
    ensure(dir)?;
    let saved = save(dir, if note.is_empty() { "Saved by you" } else { note })?;
    println!(
        "{}",
        if saved.new {
            "\u{2713} Saved."
        } else {
            "Nothing has changed since the last save."
        }
    );
    print_left_out(&saved);
    Ok(())
}

pub fn cmd_undo(dir: &Path, to: Option<&str>) -> Result<()> {
    let u = undo(dir, to)?;
    if u.files.is_empty() {
        println!("The files already are as in: {}", u.back_to);
        return Ok(());
    }
    println!("\u{2713} Back to: {}", u.back_to);
    print_files(&u.files);
    println!("  What was there is saved too: `seamlock history` lists it.");
    Ok(())
}

fn print_files(files: &[String]) {
    for f in files.iter().take(10) {
        println!("  {f}");
    }
    if files.len() > 10 {
        println!("  ... and {} more", files.len() - 10);
    }
}

pub fn print_applied(a: &Applied, name: &str) {
    match a {
        Applied::Done(files) => {
            println!(
                "\u{2713} The result is in your folder ({} file(s)). `seamlock undo` takes it back.",
                files.len()
            );
            print_files(files);
        }
        Applied::Nothing => println!("There is nothing new to put into your folder."),
        Applied::Conflict(files) => {
            println!("Your folder is unchanged: you and the AI both changed the same lines in");
            print_files(files);
            println!(
                "  The result is kept. Ask your AI agent: \"merge the branch of {name} and resolve the conflicts\"."
            );
        }
    }
}

/// After a run in a project whose history Seamlock keeps: the result goes into
/// the folder, unless something is wrong with it.
pub fn finish_run(dir: &Path, run_id: &str, merged: bool, tests_passed: bool) -> Result<()> {
    if managed_root(dir).is_none() {
        return Ok(());
    }
    if merged && tests_passed {
        print_applied(&apply(dir, run_id)?, run_id);
    } else {
        let why = if merged {
            "the tests fail"
        } else {
            "not all of it could be merged"
        };
        println!("The result is not in your folder yet, because {why}. To use it anyway: seamlock apply {run_id}");
    }
    Ok(())
}

/// Saves by itself, from the background helper: a change is saved once nothing
/// has moved for a while, so a save is not half of an edit.
pub fn autosave_forever(root: PathBuf) {
    if managed_root(&root).as_deref() != Some(&root) {
        return;
    }
    let every = std::env::var("SEAMLOCK_AUTOSAVE_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30u64)
        .max(1);
    std::thread::spawn(move || {
        let mut last = String::new();
        let mut big_saved: Option<std::time::Instant> = None;
        loop {
            std::thread::sleep(std::time::Duration::from_secs(every));
            let now = fingerprint(&root).unwrap_or_default();
            if !now.is_empty() && now == last {
                let hold_big = big_saved.is_some_and(|t| t.elapsed() < BIG_FILE_EVERY);
                if let Ok((_, true)) = save_auto(&root, hold_big) {
                    big_saved = Some(std::time::Instant::now());
                }
                last.clear();
            } else {
                last = now;
            }
        }
    });
}

/// What differs from the last save, with sizes and times; empty if nothing.
fn fingerprint(root: &Path) -> Result<String> {
    let status = git(root, &["--no-optional-locks", "status", "--porcelain", "-z", "-uall"])?;
    let mut out = String::new();
    for e in status.split('\0').filter(|e| e.len() > 3) {
        let meta = std::fs::symlink_metadata(root.join(&e[3..])).ok();
        let time = meta.as_ref().and_then(|m| m.modified().ok());
        out.push_str(&format!("{e}|{:?}|{time:?}\n", meta.map(|m| m.len())));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn git_comes_from_the_systems_own_package_manager() {
        let cmd = |m: &'static str, root| git_installer(move |p| p == m, root).map(|c| c.join(" "));
        assert_eq!(cmd("apt-get", false).unwrap(), "sudo apt-get install -y git");
        assert_eq!(cmd("apk", true).unwrap(), "apk add git");
        assert_eq!(cmd("none", false), None);
    }

    #[test]
    fn without_a_terminal_nothing_is_installed() {
        assert!(!interactive() || git_runs());
        assert!(how_to_get_git(None).contains("https://git-scm.com/"));
    }
}

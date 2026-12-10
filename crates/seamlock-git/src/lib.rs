//! # seamlock-git
//!
//! Thin, well-tested wrappers around the `git` CLI (>= 2.38).
//!
//! The CLI is used deliberately for the first milestone: it is the reference
//! implementation (`git merge-tree --write-tree` is what CooperBench-style
//! evaluations effectively do) and it handles dirty worktrees through a
//! temporary index. Moving hot paths to `gix` (gitoxide, which now supports
//! in-memory tree merges) is planned once profiling shows a need.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("failed to run git: {0}")]
    Io(#[from] std::io::Error),
    #[error("git {args} failed: {stderr}")]
    Command { args: String, stderr: String },
    #[error("unexpected git output: {0}")]
    Parse(String),
}

pub type Result<T> = std::result::Result<T, GitError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileStatus {
    Added,
    Modified,
    Deleted,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangedFile {
    pub status: FileStatus,
    pub path: String,
}

/// One active git worktree (`git worktree list --porcelain`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeEntry {
    pub path: PathBuf,
    pub head: String,
    /// Short branch name if checked out on a branch (`None` if detached).
    pub branch: Option<String>,
}

/// Result of an in-memory three-way merge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeOutcome {
    pub clean: bool,
    /// Tree object id of the merge result (with conflict markers if not clean).
    pub tree: String,
    pub conflicted_files: Vec<String>,
}

/// One change of a file between two revisions, in the coordinates of the
/// old (base) side: lines `old_start .. old_start + old_count` were replaced
/// by `new_lines`. `old_count == 0` is an insertion after line `old_start`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    pub old_start: u32,
    pub old_count: u32,
    pub new_lines: Vec<String>,
}

impl Hunk {
    /// The part of the base this hunk occupies, as a closed interval of
    /// "slots": line `n` is slot `2n`, the gap after line `n` is slot `2n + 1`.
    /// An insertion occupies only its gap; a modification occupies its lines
    /// and the gaps on both sides (git also conflicts on adjacent changes).
    fn slots(&self) -> (u32, u32) {
        if self.old_count == 0 {
            (2 * self.old_start + 1, 2 * self.old_start + 1)
        } else {
            (2 * self.old_start - 1, 2 * (self.old_start + self.old_count - 1) + 1)
        }
    }

    /// Whether git's three-way merge would see `self` and `other` (both
    /// against the same base) as one conflicting region: they overlap or touch
    /// without an unchanged base line between them, or insert at the same point.
    pub fn collides(&self, other: &Hunk) -> bool {
        let (a0, a1) = self.slots();
        let (b0, b1) = other.slots();
        a0 <= b1 && b0 <= a1
    }
}

/// Parse `git diff -U0` output for one file.
pub fn parse_hunks(diff: &str) -> Vec<Hunk> {
    let mut hunks: Vec<Hunk> = Vec::new();
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("@@ -") {
            let old = rest.split_whitespace().next().unwrap_or("0");
            let mut it = old.split(',');
            let start: u32 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
            let count: u32 = it.next().and_then(|x| x.parse().ok()).unwrap_or(1);
            hunks.push(Hunk {
                old_start: start,
                old_count: count,
                new_lines: Vec::new(),
            });
        } else if let Some(added) = line.strip_prefix('+')
            && !line.starts_with("+++")
            && let Some(h) = hunks.last_mut()
        {
            h.new_lines.push(added.to_owned());
        }
    }
    hunks
}

/// Resolve the conflict blocks of a file merged with diff3 markers when every
/// block is a pure insertion on both sides (an empty base section): both
/// blocks are kept whole, ours first (theirs first with `theirs_first`), and
/// identical blocks once. Returns None if any block changes base lines.
pub fn resolve_insertion_conflicts(text: &str, theirs_first: bool) -> Option<String> {
    resolve_insertion_conflicts_slid(text, theirs_first, 0)
}

/// Like [`resolve_insertion_conflicts`], but also repeats the `slide` lines
/// that follow each block between the two insertions. Two appends that end
/// the same way (a closing `}` or tag) are aligned by diff on that shared
/// ending, which then sits after the conflict and each side's block lacks it;
/// repeating it restores both blocks whole. Callers verify every candidate.
pub fn resolve_insertion_conflicts_slid(text: &str, theirs_first: bool, slide: usize) -> Option<String> {
    #[derive(PartialEq)]
    enum At {
        Out,
        Ours,
        Base,
        Theirs,
    }
    let is_marker = |bare: &str| {
        ["<<<<<<<", "|||||||", "=======", ">>>>>>>"]
            .iter()
            .any(|m| bare == *m || bare.starts_with(&format!("{m} ")))
    };
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut out = String::new();
    let (mut ours, mut base, mut theirs) = (String::new(), String::new(), String::new());
    let mut at = At::Out;
    for (i, line) in lines.iter().enumerate() {
        let bare = line.trim_end_matches(['\n', '\r']);
        match at {
            At::Out if bare.starts_with("<<<<<<< ") || bare == "<<<<<<<" => at = At::Ours,
            At::Out => out.push_str(line),
            At::Ours if bare.starts_with("||||||| ") || bare == "|||||||" => at = At::Base,
            At::Ours if bare == "=======" => return None, // no base section: not diff3
            At::Ours => ours.push_str(line),
            At::Base if bare == "=======" => at = At::Theirs,
            At::Base => base.push_str(line),
            At::Theirs if bare.starts_with(">>>>>>> ") || bare == ">>>>>>>" => {
                if !base.trim().is_empty() {
                    return None;
                }
                // Whole leading blocks (ending at a blank line) that both
                // sides inserted identically are kept once, like identical
                // insertions: both sides absorbed the same earlier work.
                let (ol, tl): (Vec<&str>, Vec<&str>) = (
                    ours.split_inclusive('\n').collect(),
                    theirs.split_inclusive('\n').collect(),
                );
                let mut shared = ol.iter().zip(&tl).take_while(|(a, b)| a == b).count();
                while shared > 0 && !ol[shared - 1].trim().is_empty() {
                    shared -= 1;
                }
                if shared < ol.len().min(tl.len()) {
                    out.push_str(&ol[..shared].concat());
                    ours = ol[shared..].concat();
                    theirs = tl[shared..].concat();
                }
                let (first, second) = if theirs_first {
                    (&theirs, &ours)
                } else {
                    (&ours, &theirs)
                };
                out.push_str(first);
                if theirs != ours {
                    if slide > 0 {
                        let after = &lines[i + 1..];
                        if after.len() < slide
                            || after[..slide]
                                .iter()
                                .any(|l| is_marker(l.trim_end_matches(['\n', '\r'])))
                        {
                            return None;
                        }
                        for l in &after[..slide] {
                            out.push_str(l);
                            if !l.ends_with('\n') {
                                out.push('\n');
                            }
                        }
                    }
                    out.push_str(second);
                }
                ours.clear();
                base.clear();
                theirs.clear();
                at = At::Out;
            }
            At::Theirs => theirs.push_str(line),
        }
    }
    (at == At::Out).then_some(out)
}

/// The first union of a diff3-merged file that `accept` takes: the plain
/// union, then with 1 to 3 shared trailing lines repeated (see
/// [`resolve_insertion_conflicts_slid`]).
pub fn first_accepted_union(text: &str, theirs_first: bool, accept: &dyn Fn(&str) -> bool) -> Option<String> {
    (0..=3).find_map(|k| resolve_insertion_conflicts_slid(text, theirs_first, k).filter(|m| accept(m)))
}

/// Whether this git's `merge-file` takes `--diff-algorithm` (git 2.44 and later), checked once. Union merges use
/// patience alignment, which keeps each side's insertion whole; older git falls back to its default alignment (the
/// union's verification still refuses an interleaved result).
pub fn merge_file_patience() -> bool {
    static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
        Command::new("git")
            .args(["merge-file", "-p", "--diff-algorithm=patience", null, null, null])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.code() == Some(0))
    })
}

/// Union of insertions of three versions of a file: `git merge-file` with
/// patience alignment (only unique lines anchor the merge, so equal lines
/// inside two insertions are not interleaved) and diff3 markers, then
/// [`resolve_insertion_conflicts`]. `Ok(None)`: not a union of insertions.
pub fn union_text(base: &str, ours: &str, theirs: &str) -> Result<Option<String>> {
    Ok(merge_file_diff3(base, ours, theirs)?.and_then(|t| resolve_insertion_conflicts(&t, false)))
}

/// [`union_text`], trying the aligned variants of
/// [`first_accepted_union`] until `accept` takes one.
pub fn union_text_accepted(
    base: &str,
    ours: &str,
    theirs: &str,
    accept: &dyn Fn(&str) -> bool,
) -> Result<Option<String>> {
    Ok(merge_file_diff3(base, ours, theirs)?.and_then(|t| first_accepted_union(&t, false, accept)))
}

/// Union of a file whose merge has several merge bases (criss-cross: both
/// sides absorbed the same earlier branches, in different orders). Git then
/// merges the bases into a virtual one, which can itself hold conflict markers
/// and makes every union fail. Merging against the bases' common ancestor
/// instead leaves the shared absorbed work identical on both sides, so only
/// the two sides' own insertions remain to unite.
fn criss_cross_union(
    worktree: &Path,
    rev: &str,
    path: &str,
    ours: &str,
    theirs: &str,
    theirs_first: bool,
    accept: &dyn Fn(&str) -> bool,
) -> Option<String> {
    let bases = run(worktree, &["merge-base", "--all", "HEAD", rev], None).ok()?;
    let bases: Vec<&str> = bases.split_whitespace().collect();
    if bases.len() < 2 {
        return None;
    }
    let mut args = vec!["merge-base", "--octopus"];
    args.extend(bases.iter().copied());
    let common = run(worktree, &args, None).ok()?;
    let common = common.split_whitespace().next()?;
    let base = run(worktree, &["show", &format!("{common}:{path}")], None).unwrap_or_default();
    let (first, second) = if theirs_first { (theirs, ours) } else { (ours, theirs) };
    let text = merge_file_diff3(&base, first, second).ok()??;
    first_accepted_union(&text, false, accept)
}

/// `git merge-file` of three versions with diff3 markers and patience
/// alignment (when this git supports it).
fn merge_file_diff3(base: &str, ours: &str, theirs: &str) -> Result<Option<String>> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "seamlock-union-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir)?;
    let (b, o, t) = (dir.join("base"), dir.join("ours"), dir.join("theirs"));
    std::fs::write(&b, base)?;
    std::fs::write(&o, ours)?;
    std::fs::write(&t, theirs)?;
    let mut cmd = Command::new("git");
    cmd.args(["merge-file", "-p", "--diff3"]);
    if merge_file_patience() {
        cmd.arg("--diff-algorithm=patience");
    }
    let out = cmd.arg(&o).arg(&b).arg(&t).output();
    let _ = std::fs::remove_dir_all(&dir);
    let out = out?;
    // Exit status: the number of conflicts (capped at 127); negative, or 128 and above (129: usage error), on error.
    if out.status.code().is_none_or(|c| !(0..128).contains(&c)) {
        return Err(GitError::Command {
            args: "merge-file".into(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        });
    }
    Ok(Some(String::from_utf8_lossy(&out.stdout).into_owned()))
}

#[derive(Clone, Debug)]
pub struct Repo {
    root: PathBuf,
}

impl Repo {
    /// Open the repository containing `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let out = run(path.as_ref(), &["rev-parse", "--show-toplevel"], None)?;
        Ok(Repo {
            root: PathBuf::from(out.trim()),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn git(&self, args: &[&str]) -> Result<String> {
        run(&self.root, args, None)
    }

    pub fn rev_parse(&self, rev: &str) -> Result<String> {
        Ok(self
            .git(&["rev-parse", "--verify", &format!("{rev}^{{commit}}")])?
            .trim()
            .to_owned())
    }

    pub fn merge_base(&self, a: &str, b: &str) -> Result<String> {
        Ok(self.git(&["merge-base", a, b])?.trim().to_owned())
    }

    /// Files changed between two revisions (no rename detection: a rename is a
    /// delete plus an add, which is what symbol-level analysis wants).
    pub fn changed_files(&self, base: &str, rev: &str) -> Result<Vec<ChangedFile>> {
        let out = self.git(&["diff", "--name-status", "--no-renames", "-z", base, rev])?;
        parse_name_status_z(&out)
    }

    /// All file paths in a revision.
    pub fn list_files(&self, rev: &str) -> Result<Vec<String>> {
        let out = self.git(&["ls-tree", "-r", "-z", "--name-only", rev])?;
        Ok(out.split('\0').filter(|s| !s.is_empty()).map(str::to_owned).collect())
    }

    /// Contents of the given paths at `rev` (missing paths are omitted), read in
    /// one `git cat-file --batch` process.
    pub fn read_files(&self, rev: &str, paths: &[String]) -> Result<BTreeMap<String, String>> {
        let mut child = Command::new("git")
            .current_dir(&self.root)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut stdin = child.stdin.take().expect("stdin");
        let requests: Vec<String> = paths.iter().map(|p| format!("{rev}:{p}\n")).collect();
        let writer = std::thread::spawn(move || -> std::io::Result<()> {
            for r in requests {
                stdin.write_all(r.as_bytes())?;
            }
            Ok(())
        });
        let mut reader = BufReader::new(child.stdout.take().expect("stdout"));
        let mut out = BTreeMap::new();
        for p in paths {
            let mut header = String::new();
            reader.read_line(&mut header)?;
            let header = header.trim_end();
            if header.ends_with(" missing") || header.is_empty() {
                continue;
            }
            let size: usize = header
                .rsplit(' ')
                .next()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| GitError::Parse(header.to_owned()))?;
            let mut buf = vec![0u8; size];
            reader.read_exact(&mut buf)?;
            let mut nl = [0u8; 1];
            reader.read_exact(&mut nl)?;
            if header.contains(" blob ") {
                out.insert(p.clone(), String::from_utf8_lossy(&buf).into_owned());
            }
        }
        writer.join().expect("writer thread")?;
        child.wait()?;
        Ok(out)
    }

    /// In-memory merge of two commits (`git merge-tree --write-tree`); never
    /// touches any worktree.
    pub fn merge_tree(&self, a: &str, b: &str) -> Result<MergeOutcome> {
        let out = Command::new("git")
            .current_dir(&self.root)
            .args(["merge-tree", "--write-tree", "--name-only", "--no-messages", "-z", a, b])
            .output()?;
        let code = out.status.code().unwrap_or(-1);
        if code != 0 && code != 1 {
            return Err(GitError::Command {
                args: format!("merge-tree {a} {b}"),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            });
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut parts = stdout.split('\0').filter(|s| !s.is_empty());
        let tree = parts
            .next()
            .ok_or_else(|| GitError::Parse("empty merge-tree output".into()))?
            .trim()
            .to_owned();
        let mut conflicted: Vec<String> = parts.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect();
        conflicted.dedup();
        Ok(MergeOutcome {
            clean: code == 0,
            tree,
            conflicted_files: conflicted,
        })
    }

    /// Snapshot a (possibly dirty) worktree as a commit whose parent is the
    /// worktree's HEAD, without touching its index or files. Untracked files
    /// that are not ignored are included.
    pub fn snapshot_worktree(worktree: impl AsRef<Path>) -> Result<String> {
        let wt = worktree.as_ref();
        // Unique per call: hook threads of one process snapshot concurrently,
        // and a clock-based name alone collided ("index.lock exists").
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let tmp_index = std::env::temp_dir().join(format!(
            "seamlock-index-{}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let env = [("GIT_INDEX_FILE", tmp_index.to_string_lossy().into_owned())];
        let result = (|| {
            run_env(wt, &["read-tree", "HEAD"], &env)?;
            run_env(
                wt,
                &[
                    "add",
                    "-A",
                    "--",
                    ".",
                    ":(exclude)**/__pycache__/**",
                    ":(exclude)**/*.pyc",
                    ":(exclude)**/*.pyo",
                    ":(exclude)**/.pytest_cache/**",
                    ":(exclude)**/.DS_Store",
                ],
                &env,
            )?;
            let tree = run_env(wt, &["write-tree"], &env)?.trim().to_owned();
            let head = run(wt, &["rev-parse", "HEAD"], None)?.trim().to_owned();
            let commit = run_env(
                wt,
                &[
                    "-c",
                    "user.name=seamlock",
                    "-c",
                    "user.email=seamlock@localhost",
                    "commit-tree",
                    &tree,
                    "-p",
                    &head,
                    "-m",
                    "seamlock snapshot",
                ],
                &env,
            )?;
            Ok(commit.trim().to_owned())
        })();
        let _ = std::fs::remove_file(&tmp_index);
        result
    }
}

/// Outcome of merging a revision into a worktree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeIntoOutcome {
    pub clean: bool,
    pub conflicted_files: Vec<String>,
}

const IDENTITY: [&str; 4] = ["-c", "user.name=seamlock", "-c", "user.email=seamlock@localhost"];

impl Repo {
    /// `git worktree add -b <branch> <path> <start>`.
    pub fn worktree_add(&self, path: &Path, branch: &str, start: &str) -> Result<()> {
        let p = path.to_string_lossy();
        self.git(&["worktree", "add", "-q", "-b", branch, &p, start])?;
        Ok(())
    }

    /// Commit everything in a worktree (including untracked files, excluding
    /// transient Python/OS bytecode caches); returns HEAD.
    pub fn commit_all(worktree: &Path, message: &str) -> Result<String> {
        run(
            worktree,
            &[
                "add",
                "-A",
                "--",
                ".",
                ":(exclude)**/__pycache__/**",
                ":(exclude)**/*.pyc",
                ":(exclude)**/*.pyo",
                ":(exclude)**/.pytest_cache/**",
                ":(exclude)**/.DS_Store",
            ],
            None,
        )?;
        let mut args: Vec<&str> = IDENTITY.to_vec();
        args.extend(["commit", "-q", "--allow-empty", "--no-verify", "-m", message]);
        run(worktree, &args, None)?;
        Ok(run(worktree, &["rev-parse", "HEAD"], None)?.trim().to_owned())
    }

    /// Commit everything in a worktree only if there are uncommitted or untracked
    /// changes; otherwise return HEAD without creating an empty commit.
    pub fn commit_if_dirty(worktree: &Path, message: &str) -> Result<String> {
        let status = run(worktree, &["status", "--porcelain"], None)?;
        if status.trim().is_empty() {
            return Ok(run(worktree, &["rev-parse", "HEAD"], None)?.trim().to_owned());
        }
        Self::commit_all(worktree, message)
    }

    /// True if `ancestor` is an ancestor of `descendant` (`git merge-base --is-ancestor`).
    pub fn is_ancestor(&self, ancestor: &str, descendant: &str) -> bool {
        Command::new("git")
            .current_dir(&self.root)
            .args(["merge-base", "--is-ancestor", ancestor, descendant])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// List all linked worktrees of this repository (`git worktree list --porcelain`).
    pub fn list_worktrees(&self) -> Result<Vec<WorktreeEntry>> {
        let out = self.git(&["worktree", "list", "--porcelain"])?;
        let mut entries = Vec::new();
        let mut path: Option<PathBuf> = None;
        let mut head = String::new();
        let mut branch: Option<String> = None;
        let flush = |entries: &mut Vec<WorktreeEntry>,
                     path: &mut Option<PathBuf>,
                     head: &mut String,
                     branch: &mut Option<String>| {
            if let Some(p) = path.take()
                && !head.is_empty()
            {
                entries.push(WorktreeEntry {
                    path: p,
                    head: std::mem::take(head),
                    branch: branch.take(),
                });
            }
            head.clear();
            *branch = None;
        };
        for line in out.lines() {
            if line.trim().is_empty() {
                flush(&mut entries, &mut path, &mut head, &mut branch);
            } else if let Some(p) = line.strip_prefix("worktree ") {
                path = Some(PathBuf::from(p.trim()));
            } else if let Some(h) = line.strip_prefix("HEAD ") {
                head = h.trim().to_owned();
            } else if let Some(b) = line.strip_prefix("branch ") {
                let short = b.trim().strip_prefix("refs/heads/").unwrap_or(b.trim());
                branch = Some(short.to_owned());
            } else if line.trim() == "bare" {
                path = None;
            }
        }
        flush(&mut entries, &mut path, &mut head, &mut branch);
        Ok(entries)
    }

    /// Merge `rev` into the worktree's current branch. On conflict the merge is
    /// aborted and the conflicted files are reported.
    pub fn merge_into(worktree: &Path, rev: &str, message: &str) -> Result<MergeIntoOutcome> {
        let mut args: Vec<&str> = IDENTITY.to_vec();
        args.extend(["merge", "--no-ff", "--no-edit", "-m", message, rev]);
        match run(worktree, &args, None) {
            Ok(_) => Ok(MergeIntoOutcome {
                clean: true,
                conflicted_files: vec![],
            }),
            Err(GitError::Command { .. }) => {
                let files = run(worktree, &["diff", "--name-only", "--diff-filter=U"], None).unwrap_or_default();
                let _ = run(worktree, &["merge", "--abort"], None);
                Ok(MergeIntoOutcome {
                    clean: false,
                    conflicted_files: files.lines().map(str::to_owned).collect(),
                })
            }
            Err(e) => Err(e),
        }
    }

    /// Merge `rev` into the worktree, leaving conflict markers in place for the
    /// agent to resolve (no abort). Returns the conflicted files.
    /// Merge `rev` into the worktree's branch like `merge_into` (patience
    /// alignment, diff3 markers), but resolve the conflicts in `union_files`
    /// whose blocks are pure insertions on both sides, keeping both whole, the
    /// worktree's (ours) first ([`resolve_insertion_conflicts`]). Each resolved
    /// file must pass `verify(path, merged, ours, theirs)`. Any other
    /// conflict, or a failed check, aborts the merge.
    pub fn merge_into_union(
        worktree: &Path,
        rev: &str,
        message: &str,
        union_files: &[String],
        theirs_first: bool,
        verify: &dyn Fn(&str, &str, &str, &str) -> bool,
    ) -> Result<MergeIntoOutcome> {
        let mut args: Vec<&str> = IDENTITY.to_vec();
        args.extend([
            "-c",
            "merge.conflictStyle=diff3",
            "merge",
            "--no-ff",
            "--no-commit",
            "-X",
            "diff-algorithm=patience",
            rev,
        ]);
        let merged = run(worktree, &args, None);
        if let Err(e) = &merged
            && !matches!(e, GitError::Command { .. })
        {
            return Err(merged.unwrap_err());
        }
        let abort = |files: Vec<String>| {
            let _ = run(worktree, &["merge", "--abort"], None);
            Ok(MergeIntoOutcome {
                clean: false,
                conflicted_files: files,
            })
        };
        let files: Vec<String> = run(worktree, &["diff", "--name-only", "--diff-filter=U"], None)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect();
        if merged.is_err() && files.is_empty() {
            return abort(files);
        }
        if files.iter().any(|f| !union_files.contains(f)) {
            return abort(files);
        }
        let result = (|| -> Result<()> {
            for f in &files {
                let stage = |n: u8| run(worktree, &["show", &format!(":{n}:{f}")], None).unwrap_or_default();
                let (ours, theirs) = (stage(2), stage(3));
                let text = std::fs::read_to_string(worktree.join(f))?;
                let accept = |m: &str| verify(f, m, &ours, &theirs);
                let merged = first_accepted_union(&text, theirs_first, &accept)
                    .or_else(|| criss_cross_union(worktree, rev, f, &ours, &theirs, theirs_first, &accept))
                    .ok_or_else(|| GitError::Parse(format!("{f}: not a clean union of insertions")))?;
                std::fs::write(worktree.join(f), merged)?;
                run(worktree, &["add", "--", f], None)?;
            }
            let mut args: Vec<&str> = IDENTITY.to_vec();
            args.extend(["commit", "--no-edit", "-m", message]);
            run(worktree, &args, None)?;
            Ok(())
        })();
        match result {
            Ok(()) => Ok(MergeIntoOutcome {
                clean: true,
                conflicted_files: vec![],
            }),
            Err(_) => abort(files),
        }
    }

    pub fn merge_keep_conflicts(worktree: &Path, rev: &str, message: &str) -> Result<MergeIntoOutcome> {
        let mut args: Vec<&str> = IDENTITY.to_vec();
        args.extend(["merge", "--no-ff", "--no-edit", "-m", message, rev]);
        match run(worktree, &args, None) {
            Ok(_) => Ok(MergeIntoOutcome {
                clean: true,
                conflicted_files: vec![],
            }),
            Err(GitError::Command { .. }) => {
                let files = run(worktree, &["diff", "--name-only", "--diff-filter=U"], None)?;
                Ok(MergeIntoOutcome {
                    clean: false,
                    conflicted_files: files.lines().map(str::to_owned).collect(),
                })
            }
            Err(e) => Err(e),
        }
    }

    /// The hunks of `path` between `base` and `rev` (`git diff -U0`).
    pub fn hunks(&self, base: &str, rev: &str, path: &str) -> Result<Vec<Hunk>> {
        let diff = self.git(&["diff", "-U0", "--no-color", "--no-ext-diff", base, rev, "--", path])?;
        Ok(parse_hunks(&diff))
    }

    /// Register a structured merge driver (e.g. Mergiraf) for the given file
    /// patterns, repository-wide (`.git/config` and `.git/info/attributes`,
    /// so it never shows up in agents' diffs). `git merge`, `git merge-tree`
    /// and every linked worktree then use it.
    pub fn set_merge_driver(&self, name: &str, command: &str, patterns: &[&str]) -> Result<()> {
        self.git(&[
            "config",
            &format!("merge.{name}.name"),
            &format!("{name} structured merge"),
        ])?;
        self.git(&["config", &format!("merge.{name}.driver"), command])?;
        let common = self.git(&["rev-parse", "--git-common-dir"])?;
        let common = self.root.join(common.trim());
        let info = common.join("info");
        std::fs::create_dir_all(&info)?;
        let path = info.join("attributes");
        let mut text = std::fs::read_to_string(&path).unwrap_or_default();
        for p in patterns {
            let line = format!("{p} merge={name}");
            if !text.lines().any(|l| l == line) {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(&line);
                text.push('\n');
            }
        }
        std::fs::write(&path, text)?;
        Ok(())
    }

    /// A commit whose tree is the clean merge of `a` and `b` (parents a, b),
    /// without touching any worktree. `None` if the merge conflicts.
    pub fn virtual_merge(&self, a: &str, b: &str) -> Result<Option<String>> {
        let m = self.merge_tree(a, b)?;
        if !m.clean {
            return Ok(None);
        }
        let mut args: Vec<&str> = IDENTITY.to_vec();
        args.extend(["commit-tree", &m.tree, "-p", a, "-p", b, "-m", "seamlock virtual base"]);
        Ok(Some(self.git(&args)?.trim().to_owned()))
    }

    /// Like [`Repo::virtual_merge`], also resolving conflict blocks that are pure
    /// two-sided insertions (via [`union_text`] + `verify`) completely in memory,
    /// without touching any worktree.
    pub fn virtual_merge_union(
        &self,
        a: &str,
        b: &str,
        verify: &dyn Fn(&str, &str, &str, &str) -> bool,
    ) -> Result<Option<String>> {
        if self.is_ancestor(b, a) {
            return Ok(Some(self.rev_parse(a)?));
        }
        if self.is_ancestor(a, b) {
            return Ok(Some(self.rev_parse(b)?));
        }
        let m = self.merge_tree(a, b)?;
        if m.clean {
            let mut args: Vec<&str> = IDENTITY.to_vec();
            args.extend(["commit-tree", &m.tree, "-p", a, "-p", b, "-m", "seamlock virtual base"]);
            return Ok(Some(self.git(&args)?.trim().to_owned()));
        }
        let Ok(mb) = self.merge_base(a, b) else {
            return Ok(None);
        };
        let base_files = self.read_files(&mb, &m.conflicted_files)?;
        let ours_files = self.read_files(a, &m.conflicted_files)?;
        let theirs_files = self.read_files(b, &m.conflicted_files)?;
        let mut resolved_blobs = Vec::new();
        for f in &m.conflicted_files {
            let (Some(ours), Some(theirs)) = (ours_files.get(f), theirs_files.get(f)) else {
                return Ok(None);
            };
            let base = base_files.get(f).map(String::as_str).unwrap_or("");
            let Some(merged) = union_text_accepted(base, ours, theirs, &|m| verify(f, m, ours, theirs))? else {
                return Ok(None);
            };
            let oid = run(&self.root, &["hash-object", "-w", "--stdin"], Some(&merged))?
                .trim()
                .to_owned();
            resolved_blobs.push((f.clone(), oid));
        }
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let tmp_index = std::env::temp_dir().join(format!(
            "seamlock-vunion-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let env = [("GIT_INDEX_FILE", tmp_index.to_string_lossy().into_owned())];
        let res = (|| -> Result<String> {
            run_env(&self.root, &["read-tree", &m.tree], &env)?;
            let ls = run_env(&self.root, &["ls-files", "-s", "-z"], &env).unwrap_or_default();
            let mut modes: BTreeMap<String, String> = BTreeMap::new();
            for entry in ls.split('\0') {
                if let Some((meta, path)) = entry.split_once('\t')
                    && let Some(mode) = meta.split_whitespace().next()
                {
                    modes.insert(path.to_owned(), mode.to_owned());
                }
            }
            for (f, oid) in &resolved_blobs {
                let mode = modes.get(f).map(String::as_str).unwrap_or("100644");
                let spec = format!("{mode},{oid},{f}");
                run_env(&self.root, &["update-index", "--cacheinfo", &spec], &env)?;
            }
            let tree = run_env(&self.root, &["write-tree"], &env)?.trim().to_owned();
            let mut args: Vec<&str> = IDENTITY.to_vec();
            args.extend([
                "commit-tree",
                &tree,
                "-p",
                a,
                "-p",
                b,
                "-m",
                "seamlock virtual union base",
            ]);
            Ok(self.git(&args)?.trim().to_owned())
        })();
        let _ = std::fs::remove_file(&tmp_index);
        Ok(res.ok())
    }
}

fn run(dir: &Path, args: &[&str], stdin: Option<&str>) -> Result<String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir).args(args);
    if stdin.is_some() {
        cmd.stdin(Stdio::piped());
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    if let Some(input) = stdin {
        child.stdin.take().expect("stdin").write_all(input.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Err(GitError::Command {
            args: args.join(" "),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn run_env(dir: &Path, args: &[&str], env: &[(&str, String)]) -> Result<String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir).args(args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output()?;
    if !out.status.success() {
        return Err(GitError::Command {
            args: args.join(" "),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn parse_name_status_z(out: &str) -> Result<Vec<ChangedFile>> {
    let mut items = out.split('\0').filter(|s| !s.is_empty());
    let mut files = Vec::new();
    while let Some(status) = items.next() {
        let path = items
            .next()
            .ok_or_else(|| GitError::Parse(format!("missing path after status {status}")))?;
        let status = match status.chars().next() {
            Some('A') => FileStatus::Added,
            Some('D') => FileStatus::Deleted,
            _ => FileStatus::Modified,
        };
        files.push(ChangedFile {
            status,
            path: path.to_owned(),
        });
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn sh(dir: &Path, args: &[&str]) -> String {
        run(dir, args, None).unwrap()
    }

    fn init_repo() -> (tempfile::TempDir, Repo) {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        sh(d, &["init", "-q", "-b", "main"]);
        sh(d, &["config", "user.email", "t@example.com"]);
        sh(d, &["config", "user.name", "t"]);
        fs::write(d.join("a.py"), "def f():\n    return 1\n").unwrap();
        fs::write(d.join("b.py"), "x = 1\n").unwrap();
        sh(d, &["add", "."]);
        sh(d, &["commit", "-q", "-m", "base"]);
        let repo = Repo::open(d).unwrap();
        (tmp, repo)
    }

    #[test]
    fn changed_files_read_files_and_merge_tree() {
        let (tmp, repo) = init_repo();
        let d = tmp.path();
        sh(d, &["checkout", "-q", "-b", "one"]);
        fs::write(d.join("a.py"), "def f():\n    return 2\n").unwrap();
        fs::write(d.join("c.py"), "y = 2\n").unwrap();
        sh(d, &["add", "."]);
        sh(d, &["commit", "-q", "-m", "one"]);
        sh(d, &["checkout", "-q", "main"]);
        sh(d, &["checkout", "-q", "-b", "two"]);
        fs::write(d.join("a.py"), "def f():\n    return 3\n").unwrap();
        sh(d, &["commit", "-q", "-am", "two"]);

        let changed = repo.changed_files("main", "one").unwrap();
        assert_eq!(changed.len(), 2);
        assert!(
            changed
                .iter()
                .any(|c| c.path == "c.py" && c.status == FileStatus::Added)
        );

        let files = repo
            .read_files("one", &["a.py".into(), "nope.py".into(), "c.py".into()])
            .unwrap();
        assert_eq!(files["a.py"], "def f():\n    return 2\n");
        assert!(!files.contains_key("nope.py"));

        let m = repo.merge_tree("one", "two").unwrap();
        assert!(!m.clean);
        assert_eq!(m.conflicted_files, vec!["a.py".to_string()]);

        let m = repo.merge_tree("one", "main").unwrap();
        assert!(m.clean);
    }

    #[test]
    fn merge_keep_conflicts_leaves_markers() {
        let (tmp, _repo) = init_repo();
        let d = tmp.path();
        sh(d, &["checkout", "-q", "-b", "other"]);
        fs::write(d.join("a.py"), "def f():\n    return 'other'\n").unwrap();
        sh(d, &["commit", "-q", "-am", "other"]);
        sh(d, &["checkout", "-q", "main"]);
        fs::write(d.join("a.py"), "def f():\n    return 'mine'\n").unwrap();
        sh(d, &["commit", "-q", "-am", "mine"]);
        let out = Repo::merge_keep_conflicts(d, "other", "merge").unwrap();
        assert!(!out.clean);
        assert_eq!(out.conflicted_files, vec!["a.py".to_string()]);
        assert!(fs::read_to_string(d.join("a.py")).unwrap().contains("<<<<<<<"));
        // Resolving and committing concludes the merge.
        fs::write(d.join("a.py"), "def f():\n    return 'both'\n").unwrap();
        Repo::commit_all(d, "resolved").unwrap();
        assert_eq!(
            sh(d, &["rev-list", "--parents", "-n", "1", "HEAD"])
                .split_whitespace()
                .count(),
            3
        );
    }

    #[test]
    fn union_keeps_each_insertion_whole() {
        // Two classes inserted at the same point with equal lines inside
        // them (blank lines, decorators, signatures): they must not be
        // interleaved, which once broke the syntax of a real run.
        let base = "class A:\n    pass\n";
        let ours = format!("{base}\n\nclass B(T):\n    @staticmethod\n    def f(x):\n        return 1\n");
        let theirs = format!("{base}\n\nclass C(T):\n    @staticmethod\n    def f(x):\n        return 2\n");
        let merged = union_text(base, &ours, &theirs).unwrap().unwrap();
        let b = merged.find("class B").unwrap();
        let c = merged.find("class C").unwrap();
        assert!(b < c, "{merged}");
        assert!(
            merged[b..c].contains("return 1") && !merged[b..c].contains("return 2"),
            "{merged}"
        );
        assert!(merged[c..].contains("return 2"), "{merged}");
        // A change to base lines is not a union.
        let modified = base.replace("pass", "x = 1");
        let theirs2 = base.replace("pass", "y = 2");
        assert_eq!(union_text(base, &modified, &theirs2).unwrap(), None);
    }

    #[test]
    fn union_order_is_chosen_by_the_caller() {
        let text = "<<<<<<< o\nO\n||||||| b\n=======\nT\n>>>>>>> t\n";
        assert_eq!(resolve_insertion_conflicts(text, false).unwrap(), "O\nT\n");
        assert_eq!(resolve_insertion_conflicts(text, true).unwrap(), "T\nO\n");
    }

    #[test]
    fn union_counts_identical_insertions_once() {
        let base = "a\nz\n";
        let ours = "a\nS1\nS2\nz\n";
        let theirs = "a\nS1\nS2\nz\nT\n";
        assert_eq!(union_text(base, ours, theirs).unwrap().unwrap(), "a\nS1\nS2\nz\nT\n");
        assert_eq!(
            resolve_insertion_conflicts("x\n<<<<<<< o\nA\n||||||| b\n=======\nA\n>>>>>>> t\ny\n", false).unwrap(),
            "x\nA\ny\n"
        );
    }

    #[test]
    fn hunk_collisions_follow_git() {
        // Base "a b c"; theirs inserts after b. Checked against git merge-tree.
        let (tmp, repo) = init_repo();
        let d = tmp.path();
        fs::write(d.join("f.txt"), "a\nb\nc\n").unwrap();
        sh(d, &["add", "."]);
        sh(d, &["commit", "-q", "-m", "f"]);
        let base = sh(d, &["rev-parse", "HEAD"]).trim().to_owned();
        let branch = |name: &str, text: &str| {
            sh(d, &["checkout", "-q", "-B", name, &base]);
            fs::write(d.join("f.txt"), text).unwrap();
            sh(d, &["commit", "-q", "-am", name]);
        };
        branch("theirs", "a\nb\nT\nc\n");
        let cases = [
            ("same_point", "a\nb\nM\nc\n", true),
            ("superset", "a\nb\nT\nM\nc\n", true),
            ("modify_next_line", "a\nb\nC\n", true),
            ("modify_prev_line", "a\nB\nc\n", true),
            ("one_line_away", "a\nb\nc\nM\n", false),
            ("elsewhere", "M\na\nb\nc\n", false),
        ];
        // Adjacent modifications conflict; one unchanged line between does not.
        branch("theirs_mod", "A\nb\nc\n");
        let tm = repo.hunks(&base, "theirs_mod", "f.txt").unwrap();
        for (name, text, expect) in [
            ("mod_adjacent", "a\nB\nc\n", true),
            ("insert_after_modified", "a\nX\nb\nc\n", true),
            ("mod_one_line_away", "a\nb\nC\n", false),
        ] {
            branch(name, text);
            let o = repo.hunks(&base, name, "f.txt").unwrap();
            assert_eq!(
                !repo.merge_tree("theirs_mod", name).unwrap().clean,
                expect,
                "git, case {name}"
            );
            assert_eq!(
                o.iter().any(|h| tm.iter().any(|x| x.collides(h))),
                expect,
                "prediction, case {name}"
            );
        }
        let t = repo.hunks(&base, "theirs", "f.txt").unwrap();
        assert_eq!(
            t,
            vec![Hunk {
                old_start: 2,
                old_count: 0,
                new_lines: vec!["T".into()]
            }]
        );
        for (name, text, expect) in cases {
            branch(name, text);
            let o = repo.hunks(&base, name, "f.txt").unwrap();
            let predicted = o.iter().any(|h| t.iter().any(|x| x.collides(h)));
            let actual = !repo.merge_tree("theirs", name).unwrap().clean;
            assert_eq!(actual, expect, "git, case {name}");
            assert_eq!(predicted, expect, "prediction, case {name}");
        }
    }

    #[test]
    fn merge_driver_is_used_by_merge_tree() {
        let (tmp, repo) = init_repo();
        let d = tmp.path();
        sh(d, &["checkout", "-q", "-b", "one"]);
        fs::write(d.join("b.py"), "x = 'one'\n").unwrap();
        sh(d, &["commit", "-q", "-am", "one"]);
        sh(d, &["checkout", "-q", "main"]);
        fs::write(d.join("b.py"), "x = 'two'\n").unwrap();
        sh(d, &["commit", "-q", "-am", "two"]);
        assert!(!repo.merge_tree("one", "main").unwrap().clean);
        // A "driver" that always succeeds by keeping our side.
        repo.set_merge_driver("keepours", "true", &["*.py"]).unwrap();
        repo.set_merge_driver("keepours", "true", &["*.py"]).unwrap(); // idempotent
        assert!(repo.merge_tree("one", "main").unwrap().clean);
        let attrs = fs::read_to_string(d.join(".git/info/attributes")).unwrap();
        assert_eq!(attrs.matches("*.py merge=keepours").count(), 1);
    }

    #[test]
    fn snapshot_of_dirty_worktree_includes_untracked_files() {
        let (tmp, repo) = init_repo();
        let d = tmp.path();
        fs::write(d.join("a.py"), "def f():\n    return 42\n").unwrap();
        fs::write(d.join("new.py"), "z = 3\n").unwrap();
        let snap = Repo::snapshot_worktree(d).unwrap();
        let changed = repo.changed_files("HEAD", &snap).unwrap();
        let paths: Vec<&str> = changed.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(paths, vec!["a.py", "new.py"]);
        // The real index is untouched.
        assert_eq!(sh(d, &["diff", "--cached", "--name-only"]).trim(), "");
    }

    #[test]
    fn slid_union_restores_a_shared_closing_line() {
        // Two appends that both end in `}`: diff aligns the shared `}` after
        // the conflict, so each block lacks its closing line.
        let text = "a {\n  x;\n}\n<<<<<<< o\nb {\n  y;\n||||||| b\n=======\nc {\n  z;\n>>>>>>> t\n}\n";
        let plain = resolve_insertion_conflicts(text, false).unwrap();
        assert_eq!(plain, "a {\n  x;\n}\nb {\n  y;\nc {\n  z;\n}\n");
        let balanced = |m: &str| m.matches('{').count() == m.matches('}').count();
        assert_eq!(
            first_accepted_union(text, false, &balanced).unwrap(),
            "a {\n  x;\n}\nb {\n  y;\n}\nc {\n  z;\n}\n"
        );
        // A plain union that is accepted is preferred: k = 0 comes first.
        assert_eq!(first_accepted_union(text, false, &|_| true).unwrap(), plain);
    }

    #[test]
    fn identical_leading_blocks_are_kept_once() {
        let text = "x\n<<<<<<< o\nF1\nF2\n\nQ\n||||||| b\n=======\nF1\nF2\n\nH\n>>>>>>> t\ny\n";
        assert_eq!(
            resolve_insertion_conflicts(text, false).unwrap(),
            "x\nF1\nF2\n\nQ\nH\ny\n"
        );
        // A shared first line that is not a whole block is not merged.
        let text =
            "<<<<<<< o\nexport interface A {\n  a: 1;\n||||||| b\n=======\nexport interface A {\n  b: 2;\n>>>>>>> t\n";
        assert_eq!(
            resolve_insertion_conflicts(text, false).unwrap(),
            "export interface A {\n  a: 1;\nexport interface A {\n  b: 2;\n"
        );
    }

    #[test]
    fn criss_cross_appends_merge_against_the_common_ancestor() {
        // Integration and a later branch both absorbed peers F and S (each
        // appending to the same file), then each appended its own block. The
        // two merge bases make git's virtual base hold conflict markers.
        let (tmp, _repo) = init_repo();
        let d = tmp.path();
        let file = "s.css";
        let block = |n: &str| format!("\n/* {n} */\n.{n} {{\n  color: red;\n}}\n");
        let append = |rev: &str, n: &str, branch: &str| {
            sh(d, &["checkout", "-q", "-B", branch, rev]);
            let cur = fs::read_to_string(d.join(file)).unwrap();
            fs::write(d.join(file), format!("{cur}{}", block(n))).unwrap();
            sh(d, &["commit", "-qam", n]);
        };
        fs::write(d.join(file), "/* base */\n.base {\n  color: blue;\n}\n").unwrap();
        sh(d, &["add", file]);
        sh(d, &["commit", "-qm", "css base"]);
        let base = sh(d, &["rev-parse", "HEAD"]).trim().to_owned();
        append(&base, "f", "F");
        append(&base, "s", "S");
        let ok = |_: &str, _: &str, _: &str, _: &str| true;
        // Integration: F, then S (union), then its own block Q.
        sh(d, &["checkout", "-q", "-B", "I", "F"]);
        assert!(
            Repo::merge_into_union(d, "S", "S into I", &[file.into()], false, &ok)
                .unwrap()
                .clean
        );
        append("I", "q", "I");
        // Branch H: F, then S, then its own block.
        sh(d, &["checkout", "-q", "-B", "H", "F"]);
        assert!(
            Repo::merge_into_union(d, "S", "S into H", &[file.into()], false, &ok)
                .unwrap()
                .clean
        );
        append("H", "h", "H");

        sh(d, &["checkout", "-q", "I"]);
        let out = Repo::merge_into_union(d, "H", "H into I", &[file.into()], false, &ok).unwrap();
        assert!(out.clean, "{:?}", out.conflicted_files);
        let merged = fs::read_to_string(d.join(file)).unwrap();
        for n in ["base", "f", "s", "q", "h"] {
            assert_eq!(merged.matches(&format!("/* {n} */")).count(), 1, "{n} once:\n{merged}");
        }
        assert_eq!(merged.matches('{').count(), merged.matches('}').count(), "{merged}");
    }

    #[test]
    fn commit_if_dirty_and_virtual_merge_union() {
        let (tmp, repo) = init_repo();
        let d = tmp.path();
        let h0 = Repo::commit_if_dirty(d, "noop").unwrap();
        let h1 = Repo::commit_if_dirty(d, "noop2").unwrap();
        assert_eq!(h0, h1, "clean worktree creates no empty commit");

        sh(d, &["checkout", "-q", "-b", "p1", &h0]);
        fs::write(d.join("a.py"), "def f():\n    return 1\n\ndef g():\n    return 2\n").unwrap();
        let p1 = Repo::commit_if_dirty(d, "p1").unwrap();
        sh(d, &["checkout", "-q", "-b", "p2", &h0]);
        fs::write(d.join("a.py"), "def f():\n    return 1\n\ndef h():\n    return 3\n").unwrap();
        let p2 = Repo::commit_if_dirty(d, "p2").unwrap();

        assert!(repo.virtual_merge(&p1, &p2).unwrap().is_none());
        let vu = repo
            .virtual_merge_union(&p1, &p2, &|_, _, _, _| true)
            .unwrap()
            .expect("union succeeds");
        assert!(repo.is_ancestor(&p1, &vu) && repo.is_ancestor(&p2, &vu));
        let merged = repo.read_files(&vu, &["a.py".into()]).unwrap()["a.py"].clone();
        assert!(merged.contains("def g():") && merged.contains("def h():"), "{merged}");
    }

    #[test]
    fn virtual_merge_union_preserves_executable_file_mode() {
        let (tmp, repo) = init_repo();
        let d = tmp.path();
        fs::write(d.join("run.sh"), "#!/bin/sh\necho base\n").unwrap();
        sh(d, &["add", "run.sh"]);
        sh(d, &["update-index", "--chmod=+x", "run.sh"]);
        sh(d, &["commit", "-q", "-m", "add executable script"]);
        let base = repo.rev_parse("HEAD").unwrap();

        sh(d, &["checkout", "-q", "-b", "s1", &base]);
        fs::write(d.join("run.sh"), "#!/bin/sh\necho base\necho one\n").unwrap();
        sh(d, &["add", "run.sh"]);
        sh(d, &["update-index", "--chmod=+x", "run.sh"]);
        sh(d, &["commit", "-q", "-m", "s1"]);
        let s1 = repo.rev_parse("HEAD").unwrap();

        sh(d, &["checkout", "-f", "-q", "-b", "s2", &base]);
        fs::write(d.join("run.sh"), "#!/bin/sh\necho base\necho two\n").unwrap();
        sh(d, &["add", "run.sh"]);
        sh(d, &["update-index", "--chmod=+x", "run.sh"]);
        sh(d, &["commit", "-q", "-m", "s2"]);
        let s2 = repo.rev_parse("HEAD").unwrap();

        let vu = repo
            .virtual_merge_union(&s1, &s2, &|_, _, _, _| true)
            .unwrap()
            .expect("union succeeds");
        let ls = sh(d, &["ls-tree", &vu, "--", "run.sh"]);
        assert!(
            ls.starts_with("100755 "),
            "virtual_merge_union must preserve 100755 executable bit, got: {ls}"
        );
    }
}

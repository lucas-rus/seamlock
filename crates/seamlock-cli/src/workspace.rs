//! An agent's working tree, as the live engine sees it.
//!
//! Everything the engine does to an agent's tree (snapshots, commits, merges,
//! checks, reading files) goes through [`Workspace`]. The `seamlock` CLI uses
//! [`LocalWorktree`], a `git worktree` of the run's repository. A program that
//! embeds the engine as a library can supply its own implementation.
//!
//! The contract every implementation keeps: a commit a method returns (a
//! snapshot, `HEAD`) is present in the engine's repository when it returns, and
//! after any method that moves the tree's `HEAD`, the agent's branch in the
//! engine's repository points at it. A revision the engine passes in (to
//! merge) is a commit of the engine's repository.

pub use seamlock_git::MergeIntoOutcome;
use seamlock_git::{Repo, Result};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::shell::ShellOutput;

/// `verify` argument of `Repo::merge_into_union` (`regions::verify_union`).
pub type VerifyUnion = dyn Fn(&str, &str, &str, &str) -> bool;

/// One agent's working tree. `repo` is always the engine's repository
/// (`State::repo`).
pub trait Workspace: Send + Sync + std::fmt::Debug {
    /// A commit of the current tree (dirty and untracked files included)
    /// whose parent is the tree's `HEAD`.
    fn snapshot(&self, repo: &Repo) -> Result<String>;
    /// Commit the tree if dirty, moving the agent's branch; returns `HEAD`.
    fn commit_if_dirty(&self, repo: &Repo, msg: &str) -> Result<String>;
    /// The tree's `HEAD`.
    fn head(&self, repo: &Repo) -> Result<String>;
    /// `Repo::record_merge_parent`: record `peer_head` as a second parent of
    /// `HEAD`, keeping the tree as it is. Returns the new head.
    fn record_merge_parent(&self, repo: &Repo, peer_head: &str, msg: &str) -> Result<String>;
    /// `Repo::merge_into`: merge `rev`, aborting on conflicts.
    fn merge_into(&self, repo: &Repo, rev: &str, msg: &str) -> Result<MergeIntoOutcome>;
    /// `Repo::merge_into_union`: merge `rev`, keeping both sides of the
    /// conflicted `union_files` when `verify` accepts the union.
    fn merge_into_union(
        &self,
        repo: &Repo,
        rev: &str,
        msg: &str,
        union_files: &[String],
        theirs_first: bool,
        verify: &VerifyUnion,
    ) -> Result<MergeIntoOutcome>;
    /// `Repo::merge_keep_conflicts`: merge `rev`, leaving conflict markers.
    fn merge_keep_conflicts(&self, repo: &Repo, rev: &str, msg: &str) -> Result<MergeIntoOutcome>;
    /// The text of `file` (relative to the tree).
    fn read_file(&self, file: &str) -> std::io::Result<String>;
    /// Whether `file` (relative to the tree) still has git conflict markers.
    fn has_conflict_markers(&self, file: &str) -> bool {
        self.read_file(file).map(|t| text_has_markers(&t)).unwrap_or(false)
    }
    /// `git diff --stat` of the tree against `rev` (a hand-off's summary).
    fn diff_stat(&self, rev: &str) -> Result<String>;
    /// Run a shell command in the tree (acceptance checks).
    fn run(&self, cmd: &str, timeout: Duration) -> std::io::Result<ShellOutput>;
    /// Run a shell command on commit `rev` of the engine's repository without
    /// touching the tree: in a scratch worktree of `repo`.
    fn run_at(&self, repo: &Repo, rev: &str, cmd: &str, timeout: Duration) -> std::io::Result<ShellOutput> {
        let scratch = crate::scratch::Scratch::add(repo, rev, "check").map_err(std::io::Error::other)?;
        crate::shell::run_shell_timeout(cmd, scratch.path(), timeout)
    }
    /// A path the agent's tool used, relative to the tree (`None` if outside).
    fn relative(&self, path: &Path) -> Option<String>;
    /// The tree's local path, where there is one.
    fn local_path(&self) -> Option<&Path> {
        None
    }
    /// For logs.
    fn describe(&self) -> String;
}

/// Whether `text` has a git conflict marker line.
pub fn text_has_markers(text: &str) -> bool {
    text.lines()
        .any(|l| l.starts_with("<<<<<<< ") || l.starts_with(">>>>>>> ") || l == "=======")
}

/// A `git worktree` (or any checkout) of the engine's repository on this
/// machine: what the `seamlock` CLI uses.
#[derive(Debug, Clone)]
pub struct LocalWorktree(pub PathBuf);

impl Workspace for LocalWorktree {
    fn snapshot(&self, _repo: &Repo) -> Result<String> {
        Repo::snapshot_worktree(&self.0)
    }
    fn commit_if_dirty(&self, _repo: &Repo, msg: &str) -> Result<String> {
        Repo::commit_if_dirty(&self.0, msg)
    }
    fn head(&self, _repo: &Repo) -> Result<String> {
        Repo::open(&self.0).and_then(|r| r.rev_parse("HEAD"))
    }
    fn record_merge_parent(&self, _repo: &Repo, peer_head: &str, msg: &str) -> Result<String> {
        Repo::record_merge_parent(&self.0, peer_head, msg)
    }
    fn merge_into(&self, _repo: &Repo, rev: &str, msg: &str) -> Result<MergeIntoOutcome> {
        Repo::merge_into(&self.0, rev, msg)
    }
    fn merge_into_union(
        &self,
        _repo: &Repo,
        rev: &str,
        msg: &str,
        union_files: &[String],
        theirs_first: bool,
        verify: &VerifyUnion,
    ) -> Result<MergeIntoOutcome> {
        Repo::merge_into_union(&self.0, rev, msg, union_files, theirs_first, verify)
    }
    fn merge_keep_conflicts(&self, _repo: &Repo, rev: &str, msg: &str) -> Result<MergeIntoOutcome> {
        Repo::merge_keep_conflicts(&self.0, rev, msg)
    }
    fn read_file(&self, file: &str) -> std::io::Result<String> {
        std::fs::read_to_string(self.0.join(file))
    }
    fn diff_stat(&self, rev: &str) -> Result<String> {
        Repo::open(&self.0).and_then(|r| r.git(&["diff", "--stat", "--stat-width=100", rev]))
    }
    fn run(&self, cmd: &str, timeout: Duration) -> std::io::Result<ShellOutput> {
        crate::shell::run_shell_timeout(cmd, &self.0, timeout)
    }
    fn relative(&self, path: &Path) -> Option<String> {
        crate::live::relative(&self.0, path)
    }
    fn local_path(&self) -> Option<&Path> {
        Some(&self.0)
    }
    fn describe(&self) -> String {
        format!("worktree {}", self.0.display())
    }
}

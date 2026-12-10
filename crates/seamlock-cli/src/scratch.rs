//! Scratch checkouts for running a check outside an agent's own worktree: a merge to verify before an agent gets it,
//! the finished peers' combined tree, a bisection step after integration.
//!
//! They are made next to the agents' worktrees (`<run>/wt/.scratch/`) rather than in the system's temporary folder,
//! so a check finds its tools exactly as it does for the agents: a `node_modules` or a virtual environment in a parent
//! folder, a version file, a config. The dependency folders git ignores (`node_modules`, `.venv`, `venv`) are linked
//! in from the repository's own checkout or from an agent's worktree that has them, since a fresh checkout has none
//! and a check that can't find its tools would report a regression nobody made.

use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};

use seamlock_git::Repo;

/// Folders a project's checks need that git never checks out.
pub const DEP_DIRS: &[&str] = &["node_modules", ".venv", "venv"];

static WT_ROOT: RwLock<Option<PathBuf>> = RwLock::new(None);

/// Places this process's scratch checkouts beside the agents' worktrees of `run_dir`.
pub fn set_run_dir(run_dir: &Path) {
    if let Ok(mut guard) = WT_ROOT.write() {
        *guard = Some(run_dir.join("wt"));
    }
}

fn current_wt_root() -> Option<PathBuf> {
    WT_ROOT.read().ok().and_then(|g| g.clone())
}

/// A detached checkout of one revision, removed when dropped.
pub struct Scratch {
    repo: Repo,
    path: PathBuf,
    links: Vec<PathBuf>,
}

impl Scratch {
    pub fn add(repo: &Repo, rev: &str, tag: &str) -> Result<Self, String> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let name = format!(
            "seamlock-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let path = match current_wt_root() {
            Some(wt) => wt.join(".scratch").join(name),
            None => std::env::temp_dir().join(name),
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let p = path.to_string_lossy().into_owned();
        repo.git(&["worktree", "add", "--detach", "--quiet", &p, rev])
            .map_err(|e| e.to_string())?;
        let links = link_deps(repo, &path);
        Ok(Scratch {
            repo: repo.clone(),
            path,
            links,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // Links and copies go first: a link/junction is removed without following; a copy is its own tree.
        for l in &self.links {
            if l.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
                #[cfg(windows)]
                let _ = std::fs::remove_dir(l).or_else(|_| std::fs::remove_file(l));
                #[cfg(not(windows))]
                let _ = std::fs::remove_file(l);
            } else {
                let _ = std::fs::remove_dir_all(l);
            }
        }
        let _ = self
            .repo
            .git(&["worktree", "remove", "--force", &self.path.to_string_lossy()]);
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Where a dependency folder can come from: the repository's own checkout first, then the agents' worktrees.
fn dep_sources(repo: &Repo) -> Vec<PathBuf> {
    let mut out = vec![repo.root().to_path_buf()];
    if let Some(wt) = current_wt_root()
        && let Ok(rd) = std::fs::read_dir(wt)
    {
        let mut dirs: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir() && p.file_name().is_some_and(|n| n != ".scratch"))
            .collect();
        dirs.sort();
        out.extend(dirs);
    }
    out
}

/// Copy-on-write clone (`node_modules`) or symlink (`.venv`, `venv`) existing
/// dependency folders from the repository (at the root and 1-level subdirs like
/// `web/node_modules`) into `checkout` so agents and gates never need `npm ci`.
pub fn link_deps(repo: &Repo, checkout: &Path) -> Vec<PathBuf> {
    let mut made = Vec::new();
    let sources = dep_sources(repo);
    let mut link_one = |rel: &Path, is_node_modules: bool| {
        let target = checkout.join(rel);
        if target.symlink_metadata().is_ok() {
            return; // tracked, or already there
        }
        let Some(src) = sources.iter().map(|s| s.join(rel)).find(|p| p.is_dir()) else {
            return;
        };
        if let Some(parent) = target.parent()
            && !parent.is_dir()
        {
            return; // parent subdir not present in this checkout
        }
        let src = std::fs::canonicalize(&src).unwrap_or(src);
        // `node_modules` must be a real folder inside the checkout: bundlers resolve a symlinked one to outside the
        // project and refuse it (Turbopack) or hang (`next typegen`). A copy-on-write clone (macOS) or a tree of hard
        // links (Linux) takes no space and a moment. Virtual environments work as links.
        if is_node_modules && copy_tree(&src, &target) {
            made.push(target);
            return;
        }
        #[cfg(unix)]
        if std::os::unix::fs::symlink(&src, &target).is_ok() {
            made.push(target);
        }
        #[cfg(windows)]
        {
            // NTFS directory junctions work without Administrator privileges.
            let src_clean = src.to_string_lossy();
            let src_clean = src_clean.strip_prefix(r"\\?\").unwrap_or(&src_clean);
            let ok = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&target)
                .arg(src_clean)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if ok {
                made.push(target);
            }
        }
        #[cfg(not(any(unix, windows)))]
        let _ = src;
    };

    for dir in DEP_DIRS {
        link_one(Path::new(dir), *dir == "node_modules");
    }
    // Also link 1-level nested dependency folders (e.g. `web/node_modules`, `frontend/node_modules`, `backend/.venv`).
    if let Ok(rd) = std::fs::read_dir(repo.root()) {
        for entry in rd.flatten() {
            let sub = entry.path();
            let Some(name) = sub.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if name.starts_with('.') || matches!(name, "node_modules" | "target" | "vendor" | "dist" | "build") {
                continue;
            }
            if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                continue;
            }
            for dir in DEP_DIRS {
                if sub.join(dir).is_dir() {
                    link_one(&Path::new(name).join(dir), *dir == "node_modules");
                }
            }
        }
    }
    made
}

/// A clone or a hard-link copy of `src` at `dst`; false (and nothing left behind) when neither works.
fn copy_tree(src: &Path, dst: &Path) -> bool {
    #[cfg(windows)]
    {
        let src_clean = src.to_string_lossy();
        let src_clean = src_clean.strip_prefix(r"\\?\").unwrap_or(&src_clean);
        // Robocopy returns 0..=7 for success, >= 8 for errors.
        let ok = std::process::Command::new("robocopy")
            .arg(src_clean)
            .arg(dst)
            .args(["/E", "/NFL", "/NDL", "/NJH", "/NJS", "/NC", "/NS", "/NP"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .ok()
            .and_then(|s| s.code())
            .is_some_and(|c| (0..8).contains(&c));
        if ok {
            return true;
        }
        let _ = std::fs::remove_dir_all(dst);
        false
    }
    #[cfg(not(windows))]
    {
        for flags in [["-cR"], ["-al"]] {
            let ok = std::process::Command::new("cp")
                .args(flags)
                .arg(src)
                .arg(dst)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if ok {
                return true;
            }
            let _ = std::fs::remove_dir_all(dst);
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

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
    fn a_scratch_checkout_links_the_repos_dependency_folders_and_leaves_them_alone_when_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        std::fs::write(root.join("node_modules/pkg/index.js"), "x").unwrap();
        std::fs::write(root.join(".gitignore"), "node_modules/\n").unwrap();
        std::fs::write(root.join("a.txt"), "a").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "init"]);
        let repo = Repo::open(&root).unwrap();
        let path;
        {
            let s = Scratch::add(&repo, "HEAD", "test").unwrap();
            path = s.path().to_path_buf();
            assert!(path.join("a.txt").exists());
            assert_eq!(
                std::fs::read_to_string(path.join("node_modules/pkg/index.js")).unwrap(),
                "x"
            );
            let nm = path.join("node_modules").symlink_metadata().unwrap();
            assert!(
                !nm.file_type().is_symlink(),
                "node_modules must be a real folder (bundlers refuse a symlinked one)"
            );
        }
        assert!(!path.exists(), "scratch checkout left behind");
        assert!(
            root.join("node_modules/pkg/index.js").exists(),
            "the linked folder was deleted"
        );
    }

    #[test]
    fn set_run_dir_updates_wt_root_across_waves() {
        let tmp = tempfile::tempdir().unwrap();
        let w1 = tmp.path().join("wave1");
        let w2 = tmp.path().join("wave2");
        set_run_dir(&w1);
        assert_eq!(current_wt_root(), Some(w1.join("wt")));
        set_run_dir(&w2);
        assert_eq!(current_wt_root(), Some(w2.join("wt")));
    }
}

//! Tier-2 compiler / type-checker precision layer (opt-in).
//!
//! Tree-sitter (`seamlock-lang`) runs in <50 ms on every edit, while native
//! type checkers (`tsc`, `ty`/`basedpyright`/`pyright`, `cargo check`, `go vet`)
//! catch duck-typed receivers, inferred return types, and polymorphic signature
//! breaks at the finish gate, smart merge, or Merge-Readiness Pack stage.
//!
//! Supports polyglot repositories (checking root + immediate project
//! subdirectories without short-circuiting on the first language) and
//! **diff-against-base** (`run_type_check_diff`) so pre-existing type errors on
//! the base commit never cause false positives (ADR-0002).

use crate::scratch::Scratch;
use seamlock_git::Repo;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const TYPECHECK_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_DIAGNOSTICS: usize = 40;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TypeCheckResult {
    pub tool: String,
    pub available: bool,
    pub ok: bool,
    pub diagnostics: Vec<String>,
    /// Number of diagnostics suppressed because they were already present on `base`.
    #[serde(default)]
    pub preexisting_count: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum CheckerKind {
    Tsc,
    Cargo,
    GoVet,
    Python,
}

fn find_executable(dir: &Path, local_rel: Option<&str>, names: &[&str]) -> Option<String> {
    if let Some(rel) = local_rel {
        let mut cur = Some(dir);
        while let Some(d) = cur {
            let cand = d.join(rel);
            if cand.is_file() {
                return Some(cand.to_string_lossy().into_owned());
            }
            #[cfg(windows)]
            {
                let cand_cmd = d.join(format!("{rel}.cmd"));
                if cand_cmd.is_file() {
                    return Some(cand_cmd.to_string_lossy().into_owned());
                }
            }
            cur = d.parent();
        }
    }
    let locator = if cfg!(windows) { "where" } else { "which" };
    for name in names {
        if Command::new(locator)
            .arg(name)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
        {
            return Some((*name).to_owned());
        }
    }
    None
}

/// Discover all type-check targets in `root` (repo root + immediate non-ignored subdirectories).
fn discover_targets(root: &Path) -> Vec<(CheckerKind, PathBuf, String)> {
    let mut dirs = vec![(root.to_path_buf(), String::new())];
    if let Ok(rd) = std::fs::read_dir(root) {
        let mut subs: Vec<(PathBuf, String)> = rd
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if !p.is_dir() {
                    return None;
                }
                let name = p.file_name()?.to_str()?.to_owned();
                if name.starts_with('.')
                    || matches!(
                        name.as_str(),
                        "node_modules" | "target" | "vendor" | "venv" | "dist" | "build" | "__pycache__" | "tests"
                    )
                {
                    return None;
                }
                Some((p, name))
            })
            .collect();
        subs.sort();
        dirs.extend(subs);
    }

    let mut seen: BTreeSet<(CheckerKind, PathBuf)> = BTreeSet::new();
    let mut targets = Vec::new();
    for (dir, rel) in dirs {
        if dir.join("tsconfig.json").is_file() && seen.insert((CheckerKind::Tsc, dir.clone())) {
            targets.push((CheckerKind::Tsc, dir.clone(), rel.clone()));
        }
        if dir.join("Cargo.toml").is_file() && seen.insert((CheckerKind::Cargo, dir.clone())) {
            targets.push((CheckerKind::Cargo, dir.clone(), rel.clone()));
        }
        if dir.join("go.mod").is_file() && seen.insert((CheckerKind::GoVet, dir.clone())) {
            targets.push((CheckerKind::GoVet, dir.clone(), rel.clone()));
        }
        if (dir.join("pyproject.toml").is_file() || dir.join("pyrightconfig.json").is_file())
            && seen.insert((CheckerKind::Python, dir.clone()))
        {
            targets.push((CheckerKind::Python, dir, rel));
        }
    }
    targets
}

fn run_single_target(kind: CheckerKind, dir: &Path, rel: &str) -> TypeCheckResult {
    let suffix = if rel.is_empty() {
        String::new()
    } else {
        format!(" ({rel})")
    };
    match kind {
        CheckerKind::Tsc => {
            let Some(bin) = find_executable(dir, Some("node_modules/.bin/tsc"), &["tsc"]) else {
                return TypeCheckResult {
                    tool: format!("tsc{suffix}"),
                    available: false,
                    ok: true,
                    diagnostics: vec![],
                    preexisting_count: 0,
                };
            };
            exec_checker(&bin, &["--noEmit"], dir, rel, &format!("tsc{suffix}"))
        }
        CheckerKind::Cargo => {
            let Some(bin) = find_executable(dir, None, &["cargo"]) else {
                return TypeCheckResult {
                    tool: format!("cargo check{suffix}"),
                    available: false,
                    ok: true,
                    diagnostics: vec![],
                    preexisting_count: 0,
                };
            };
            exec_checker(
                &bin,
                &["check", "--message-format=short"],
                dir,
                rel,
                &format!("cargo check{suffix}"),
            )
        }
        CheckerKind::GoVet => {
            let Some(bin) = find_executable(dir, None, &["go"]) else {
                return TypeCheckResult {
                    tool: format!("go vet{suffix}"),
                    available: false,
                    ok: true,
                    diagnostics: vec![],
                    preexisting_count: 0,
                };
            };
            exec_checker(&bin, &["vet", "./..."], dir, rel, &format!("go vet{suffix}"))
        }
        CheckerKind::Python => {
            if let Some(bin) = find_executable(dir, None, &["ty", "basedpyright", "pyright"]) {
                let exe_name = Path::new(&bin)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("pyright")
                    .to_owned();
                let args: Vec<&str> = if exe_name.starts_with("ty") {
                    vec!["check"]
                } else {
                    vec![]
                };
                exec_checker(&bin, &args, dir, rel, &format!("{exe_name}{suffix}"))
            } else {
                TypeCheckResult {
                    tool: format!("pyright/ty{suffix}"),
                    available: false,
                    ok: true,
                    diagnostics: vec![],
                    preexisting_count: 0,
                }
            }
        }
    }
}

/// Auto-detect and run all native type checkers in `dir` (`tsc`, `cargo check`,
/// `go vet`, `ty`/`basedpyright`/`pyright`), supporting polyglot monorepos.
pub fn run_type_check(dir: &Path) -> Option<TypeCheckResult> {
    let targets = discover_targets(dir);
    if targets.is_empty() {
        return None;
    }
    let results: Vec<TypeCheckResult> = targets
        .into_iter()
        .map(|(kind, tdir, rel)| run_single_target(kind, &tdir, &rel))
        .collect();
    if results.len() == 1 {
        return results.into_iter().next();
    }

    let tools: Vec<String> = results.iter().map(|r| r.tool.clone()).collect();
    let any_available = results.iter().any(|r| r.available);
    let ok = results.iter().all(|r| !r.available || r.ok);
    let diagnostics: Vec<String> = results
        .into_iter()
        .flat_map(|r| r.diagnostics)
        .take(MAX_DIAGNOSTICS)
        .collect();
    Some(TypeCheckResult {
        tool: tools.join(" + "),
        available: any_available,
        ok,
        diagnostics,
        preexisting_count: 0,
    })
}

/// Diff-against-base Tier-2 type check (ADR-0002): runs `run_type_check` on
/// `target_dir`, and only when diagnostics exist, checks `base_rev` in a
/// temporary [`Scratch`] checkout and subtracts pre-existing diagnostics so
/// repositories with baseline type warnings never fail spuriously.
pub fn run_type_check_diff(repo: &Repo, base_rev: &str, target_dir: &Path) -> Option<TypeCheckResult> {
    let mut target = run_type_check(target_dir)?;
    if !target.available || target.ok {
        return Some(target);
    }
    let Ok(base_scratch) = Scratch::add(repo, base_rev, "tcbase") else {
        return Some(target);
    };
    let Some(base_res) = run_type_check(base_scratch.path()) else {
        return Some(target);
    };
    if !base_res.available {
        return Some(target);
    }
    let (new_diags, preexisting) = diff_diagnostics(
        base_scratch.path(),
        &base_res.diagnostics,
        target_dir,
        &target.diagnostics,
    );
    target.diagnostics = new_diags;
    target.preexisting_count = preexisting;
    target.ok = target.diagnostics.is_empty();
    Some(target)
}

/// Subtract pre-existing `base_diags` from `target_diags` using a multiset of
/// path- and line-normalized keys so shifted line numbers cancel out cleanly
/// while newly introduced duplicates still surface.
pub fn diff_diagnostics(
    base_root: &Path,
    base_diags: &[String],
    target_root: &Path,
    target_diags: &[String],
) -> (Vec<String>, usize) {
    let mut base_counts: HashMap<String, usize> = HashMap::new();
    for d in base_diags {
        *base_counts.entry(normalize_diag_key(base_root, d)).or_insert(0) += 1;
    }
    let mut new_diags = Vec::new();
    let mut preexisting = 0usize;
    for d in target_diags {
        let key = normalize_diag_key(target_root, d);
        if let Some(cnt) = base_counts.get_mut(&key)
            && *cnt > 0
        {
            *cnt -= 1;
            preexisting += 1;
            continue;
        }
        new_diags.push(d.clone());
    }
    (new_diags, preexisting)
}

fn normalize_diag_key(root: &Path, line: &str) -> String {
    let mut s = line.trim().replace('\\', "/");
    for cand in [
        Some(root.to_string_lossy().replace('\\', "/")),
        std::fs::canonicalize(root)
            .ok()
            .map(|p| p.to_string_lossy().replace('\\', "/")),
    ]
    .into_iter()
    .flatten()
    {
        let clean = cand.strip_prefix("//?/").unwrap_or(&cand).trim_end_matches('/');
        if !clean.is_empty() {
            s = s.replace(&format!("{clean}/"), "");
            s = s.replace(clean, "");
        }
    }
    // Strip leading `./` and strip line/col coordinates from standard compiler formats:
    // - `file.ts(12,34): msg`  -> `file.ts: msg`
    // - `file.rs:12:34: msg`   -> `file.rs: msg`
    // - `file.py:12:34 - msg`  -> `file.py: msg`
    let s = s.strip_prefix("./").unwrap_or(&s);
    let normalized = strip_line_col_coords(s);
    normalized.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_line_col_coords(s: &str) -> String {
    // Pattern 1: `path(12,34): rest` (tsc)
    if let Some(open) = s.find('(')
        && let Some(rel_close) = s[open + 1..].find("):")
    {
        let inside = &s[open + 1..open + 1 + rel_close];
        if !inside.is_empty() && inside.chars().all(|c| c.is_ascii_digit() || c == ',') {
            let prefix = &s[..open];
            let rest = &s[open + 1 + rel_close + 2..];
            return format!("{prefix}:{rest}");
        }
    }
    // Pattern 2: `path:12:34: rest`, `path:12:34 - rest`, `path:12: rest` (rustc, go, pyright, ty)
    let mut parts = s.splitn(4, ':');
    if let (Some(head), Some(p2), Some(p3)) = (parts.next(), parts.next(), parts.next())
        && !head.is_empty()
        && p2.chars().all(|c| c.is_ascii_digit())
        && !p2.is_empty()
    {
        let p3_trim = p3.trim_start();
        let digits_len = p3_trim.chars().take_while(|c| c.is_ascii_digit()).count();
        if digits_len > 0 && digits_len == p3_trim.len() {
            if let Some(rest) = parts.next() {
                return format!("{head}:{rest}");
            }
        } else if digits_len > 0 && p3_trim[digits_len..].starts_with(" - ") {
            let tail = &p3_trim[digits_len + 3..];
            let rest = match parts.next() {
                Some(r) => format!("{tail}:{r}"),
                None => tail.to_owned(),
            };
            return format!("{head}: {rest}");
        } else {
            let rest = match parts.next() {
                Some(r) => format!("{p3}:{r}"),
                None => p3.to_owned(),
            };
            return format!("{head}:{rest}");
        }
    }
    s.to_owned()
}

fn is_noise_line(line: &str) -> bool {
    let t = line.trim();
    t.is_empty()
        || t.starts_with("Compiling ")
        || t.starts_with("Checking ")
        || t.starts_with("Finished ")
        || t.starts_with("Downloading ")
        || t.starts_with("Locking ")
        || t.starts_with("Updating ")
        || t.starts_with("error: could not compile ")
        || t.starts_with("warning: build failed,")
        || t.starts_with("Found ") && (t.contains(" error") || t.contains(" diagnostic"))
        || (t.contains(" error") && t.contains(" warning") && t.contains(" information"))
}

fn exec_checker(bin: &str, args: &[&str], dir: &Path, rel: &str, label: &str) -> TypeCheckResult {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return TypeCheckResult {
                tool: label.to_owned(),
                available: false,
                ok: false,
                diagnostics: vec![e.to_string()],
                preexisting_count: 0,
            };
        }
    };
    // Drain stdout/stderr on background threads so large outputs never deadlock the pipe.
    let stdout_h = child.stdout.take().map(|mut r| {
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = std::io::Read::read_to_string(&mut r, &mut s);
            s
        })
    });
    let stderr_h = child.stderr.take().map(|mut r| {
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = std::io::Read::read_to_string(&mut r, &mut s);
            s
        })
    });

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if start.elapsed() >= TYPECHECK_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => break None,
        }
    };
    let mut text = stdout_h.and_then(|h| h.join().ok()).unwrap_or_default();
    text.push_str(&stderr_h.and_then(|h| h.join().ok()).unwrap_or_default());

    let Some(st) = status else {
        return TypeCheckResult {
            tool: label.to_owned(),
            available: true,
            ok: false,
            diagnostics: vec![format!("{label} timed out after {}s", TYPECHECK_TIMEOUT.as_secs())],
            preexisting_count: 0,
        };
    };
    if st.success() {
        return TypeCheckResult {
            tool: label.to_owned(),
            available: true,
            ok: true,
            diagnostics: Vec::new(),
            preexisting_count: 0,
        };
    }
    let prefix = if rel.is_empty() {
        String::new()
    } else {
        format!("[{rel}] ")
    };
    let mut diagnostics: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|l| !is_noise_line(l))
        .take(MAX_DIAGNOSTICS)
        .map(|l| format!("{prefix}{l}"))
        .collect();
    if diagnostics.is_empty() {
        diagnostics = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .take(MAX_DIAGNOSTICS)
            .map(|l| format!("{prefix}{l}"))
            .collect();
    }
    if diagnostics.is_empty() {
        diagnostics.push(format!("{prefix}{label} exited with status {st}"));
    }
    TypeCheckResult {
        tool: label.to_owned(),
        available: true,
        ok: false,
        diagnostics,
        preexisting_count: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_python_checker_reports_unavailable_without_error() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(run_type_check(tmp.path()).is_none());
    }

    #[test]
    fn diff_diagnostics_cancels_shifted_preexisting_errors_and_keeps_new_ones() {
        let base_root = Path::new("/tmp/wt-base");
        let target_root = Path::new("/tmp/wt-agent");
        let base_diags = vec![
            "/tmp/wt-base/src/old.ts(10,5): error TS2322: Type 'string' is not assignable to type 'number'.".into(),
            "src/legacy.py:42:3 - error: Cannot access attribute \"foo\"".into(),
        ];
        let target_diags = vec![
            // Same pre-existing TS error shifted from line 10 -> line 18: MUST cancel out.
            "/tmp/wt-agent/src/old.ts(18,5): error TS2322: Type 'string' is not assignable to type 'number'.".into(),
            // Same pre-existing Python error shifted from line 42 -> line 50: MUST cancel out.
            "src/legacy.py:50:3 - error: Cannot access attribute \"foo\"".into(),
            // Brand-new error introduced by agent: MUST be reported.
            "/tmp/wt-agent/src/auth.ts(22,9): error TS2554: Expected 3 arguments, but got 2.".into(),
        ];
        let (new_diags, pre) = diff_diagnostics(base_root, &base_diags, target_root, &target_diags);
        assert_eq!(pre, 2);
        assert_eq!(new_diags.len(), 1);
        assert!(new_diags[0].contains("TS2554"), "{new_diags:?}");
    }

    #[test]
    fn discover_targets_finds_polyglot_subdirectories() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("frontend")).unwrap();
        std::fs::create_dir_all(tmp.path().join("backend")).unwrap();
        std::fs::write(tmp.path().join("frontend/tsconfig.json"), "{}").unwrap();
        std::fs::write(tmp.path().join("backend/pyproject.toml"), "[project]\nname='x'\n").unwrap();
        let targets = discover_targets(tmp.path());
        assert_eq!(targets.len(), 2, "{targets:?}");
        assert!(
            targets
                .iter()
                .any(|(k, _, r)| *k == CheckerKind::Tsc && r == "frontend")
        );
        assert!(
            targets
                .iter()
                .any(|(k, _, r)| *k == CheckerKind::Python && r == "backend")
        );
    }
}

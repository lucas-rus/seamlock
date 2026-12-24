//! Contract-verified Smart Merge, Live Worktree Coherence Inspection, and
//! SASE Merge-Readiness Pack (MRP) generation.
//!
//! Grounded in Hassan et al. (2025/2026, *Agentic Software Engineering*,
//! arXiv:2509.06216): an MRP elevates merge review from line-by-line git diffs
//! to structured evidence of (1) Functional Completeness, (2) Sound
//! Verification, (3) SE Hygiene, (4) Clear Rationale, and (5) Auditability.

use crate::run::RunReport;
use crate::{Analysis, TextualMerge, analyze_branches, index_revision};
use anyhow::{Context, Result, bail};
use seamlock_core::{ChangeKind, Finding, Summary, check_call};
use seamlock_git::{Repo, WorktreeEntry};
use seamlock_lang::RepoIndex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

/// Result of inspecting all active `git worktree` checkouts in a repository.
#[derive(Clone, Debug, Serialize)]
pub struct WorktreeAnalysis {
    pub base: String,
    pub base_commit: String,
    pub worktrees: Vec<WorktreeStatus>,
    pub analysis: Analysis,
    /// Conflicting pairs that Seamlock's verified insertion-union resolves cleanly.
    pub auto_union_pairs: Vec<(String, String)>,
}

#[derive(Clone, Debug, Serialize)]
pub struct WorktreeStatus {
    pub label: String,
    pub path: String,
    pub branch: Option<String>,
    pub head: String,
    pub snapshot: String,
    pub dirty: bool,
    pub changed_files: usize,
    pub symbol_changes: usize,
}

/// Discover all active worktrees in `repo`, snapshot their live working trees
/// in memory (without mutating git refs or working files), and analyse
/// cross-worktree contract dependencies, duplicate definitions, and textual
/// overlaps against `base`.
pub fn analyze_worktrees(repo: &Repo, base: &str, include_clean: bool) -> Result<WorktreeAnalysis> {
    let base_commit = repo
        .rev_parse(base)
        .with_context(|| format!("unknown base revision {base}"))?;
    let raw_wts: Vec<WorktreeEntry> = repo.list_worktrees()?;

    let mut snaps: Vec<String> = Vec::new();
    let mut label_by_snap: BTreeMap<String, String> = BTreeMap::new();
    let mut statuses: Vec<WorktreeStatus> = Vec::new();
    let mut used_labels: BTreeSet<String> = BTreeSet::new();

    for wt in raw_wts {
        let path_str = wt.path.to_string_lossy().into_owned();
        if path_str.contains("seamlock-together-")
            || path_str.contains("/.scratch/")
            || path_str.contains("\\.scratch\\")
            || path_str.ends_with("/_integration")
            || path_str.ends_with("\\_integration")
        {
            continue;
        }
        let Ok(snap) = Repo::snapshot_worktree(&wt.path) else {
            continue;
        };
        let dirty = snap != wt.head;
        let changed = repo.changed_files(&base_commit, &snap).unwrap_or_default();
        if !include_clean && changed.is_empty() {
            continue;
        }
        let base_label = wt.branch.clone().unwrap_or_else(|| {
            wt.path
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_else(|| wt.head[..wt.head.len().min(8)].to_owned())
        });
        let mut label = base_label.clone();
        let mut seq = 2usize;
        while !used_labels.insert(label.clone()) {
            label = format!("{base_label}-{seq}");
            seq += 1;
        }
        label_by_snap.insert(snap.clone(), label.clone());
        snaps.push(snap.clone());
        statuses.push(WorktreeStatus {
            label,
            path: path_str,
            branch: wt.branch,
            head: wt.head,
            snapshot: snap,
            dirty,
            changed_files: changed.len(),
            symbol_changes: 0,
        });
    }

    let mut analysis = analyze_branches(repo, &base_commit, &snaps, true)?;
    let map_name = |s: &str| label_by_snap.get(s).cloned().unwrap_or_else(|| s.to_owned());

    // Rewrite snapshot SHAs to human-readable worktree labels.
    for fp in &mut analysis.branches {
        fp.name = map_name(&fp.name);
        if let Some(ws) = statuses.iter_mut().find(|w| w.label == fp.name) {
            ws.symbol_changes = fp.changes.len();
        }
    }
    for f in &mut analysis.findings {
        match f {
            Finding::FileOverlap { a, b, .. }
            | Finding::SameSymbol { a, b, .. }
            | Finding::DuplicateDefinition { a, b, .. } => {
                *a = map_name(a);
                *b = map_name(b);
            }
            Finding::ContractDependency { producer, consumer, .. }
            | Finding::BehavioralDependency { producer, consumer, .. } => {
                *producer = map_name(producer);
                *consumer = map_name(consumer);
            }
        }
    }

    let mut auto_union_pairs = Vec::new();
    let mut mapped_textual = Vec::new();
    for tm in analysis.textual {
        let la = map_name(&tm.a);
        let lb = map_name(&tm.b);
        if !tm.clean
            && repo
                .virtual_merge_union(&tm.a, &tm.b, &crate::regions::verify_union)
                .ok()
                .flatten()
                .is_some()
        {
            auto_union_pairs.push((la.clone(), lb.clone()));
        }
        mapped_textual.push(TextualMerge {
            a: la,
            b: lb,
            clean: tm.clean,
            conflicted_files: tm.conflicted_files,
        });
    }
    analysis.textual = mapped_textual;

    Ok(WorktreeAnalysis {
        base: base.to_owned(),
        base_commit,
        worktrees: statuses,
        analysis,
        auto_union_pairs,
    })
}

pub fn render_worktrees(w: &WorktreeAnalysis) -> String {
    let mut s = format!(
        "Seamlock live worktree check against base {} ({})\n",
        w.base,
        &w.base_commit[..w.base_commit.len().min(10)]
    );
    if w.worktrees.is_empty() {
        s.push_str("  No active worktrees have changes relative to base.\n");
        return s;
    }
    s.push_str(&format!("  Active modified worktrees ({}):\n", w.worktrees.len()));
    for wt in &w.worktrees {
        let state = if wt.dirty { "uncommitted edits" } else { "committed" };
        let _ = writeln!(
            s,
            "    - {:<24} ({state}, {} files, {} symbol changes) [{}]",
            wt.label, wt.changed_files, wt.symbol_changes, wt.path
        );
    }
    s.push('\n');
    s.push_str(&crate::report::analysis(&w.analysis, None));
    if !w.auto_union_pairs.is_empty() {
        s.push_str("\nVerified auto-unionable insertion overlaps:\n");
        for (a, b) in &w.auto_union_pairs {
            let _ = writeln!(s, "  - {a} + {b}: pure two-sided insertions (Seamlock merges cleanly)");
        }
    }
    s
}

/// Configuration for standalone contract-verified `seamlock merge`.
#[derive(Clone, Debug)]
pub struct SmartMergeConfig {
    pub repo: std::path::PathBuf,
    pub base: String,
    pub branches: Vec<String>,
    /// Optional target branch name to create or update (if `None`, merges in a
    /// temporary detached worktree and returns the resulting commit SHA).
    pub into_branch: Option<String>,
    pub test_cmd: Option<String>,
    pub merge_driver: Option<String>,
    /// Run Tier-2 native type checker (`tsc`, `pyright`/`ty`, `cargo check`, `go vet`) on merged tree.
    pub type_check: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct SmartMergeReport {
    pub base: String,
    pub base_commit: String,
    pub order: Vec<String>,
    pub merged_commit: Option<String>,
    pub into_branch: Option<String>,
    pub clean_merges: Vec<String>,
    pub union_merges: BTreeMap<String, Vec<String>>,
    pub conflicts: BTreeMap<String, Vec<String>>,
    pub post_merge_violations: Vec<String>,
    pub parse_errors: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub type_check: Option<crate::typecheck::TypeCheckResult>,
    pub tests_passed: Option<bool>,
    pub tests_output_tail: String,
    /// If `tests_passed == Some(false)`, binary bisection identifies the first
    /// branch prefix where the test suite started failing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bisected_culprit: Option<String>,
    pub rationale: Vec<String>,
    pub analysis_summary: Summary,
}

/// Order branches so contract producers precede their consumers.
pub fn contract_merge_order(branches: &[String], findings: &[Finding]) -> (Vec<String>, Vec<String>) {
    let mut deps: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    // The first contract that makes `consumer` depend on `producer`.
    let mut why: BTreeMap<(String, String), String> = BTreeMap::new();
    for b in branches {
        deps.entry(b.clone()).or_default();
    }
    for f in findings {
        if let Finding::ContractDependency {
            producer,
            consumer,
            symbol,
            ..
        } = f
            && producer != consumer
            && deps.contains_key(consumer)
            && deps.contains_key(producer)
            && deps.entry(consumer.clone()).or_default().insert(producer.clone())
        {
            why.insert((producer.clone(), consumer.clone()), symbol.to_string());
        }
    }
    let mut order = Vec::new();
    let mut left: Vec<String> = branches.to_vec();
    while !left.is_empty() {
        let pos = left
            .iter()
            .position(|b| deps[b].iter().all(|p| order.contains(p)))
            .unwrap_or(0);
        order.push(left.remove(pos));
    }
    // Explain the order that was actually chosen: one line per dependency it
    // honours, and branches that depend on each other's contracts said once as
    // mutual (no order can put each before the other).
    let at = |b: &str| order.iter().position(|o| o == b).unwrap_or(usize::MAX);
    let mut rationale = Vec::new();
    for ((producer, consumer), symbol) in &why {
        let back = why.get(&(consumer.clone(), producer.clone()));
        if let Some(other) = back {
            // Mutual: report the pair once, from the branch merged first.
            if at(producer) < at(consumer) {
                rationale.push(format!(
                    "`{producer}` and `{consumer}` depend on each other's contracts (`{symbol}`, `{other}`): \
                     merged `{producer}` first, then `{consumer}`"
                ));
            }
        } else if at(producer) < at(consumer) {
            rationale.push(format!(
                "`{producer}` ordered before `{consumer}` (modifies contract of `{symbol}`)"
            ));
        } else {
            rationale.push(format!(
                "`{consumer}` merged before `{producer}` despite depending on its contract `{symbol}` \
                 (a dependency cycle through other branches)"
            ));
        }
    }
    (order, rationale)
}

/// Verify post-merge AST parse health and intra-repository call conformance on
/// all files changed between `base_commit` and `merged_commit`.
/// Whether `path` is plain JavaScript (not TypeScript).
pub(crate) fn is_plain_javascript(path: &str) -> bool {
    [".js", ".mjs", ".cjs", ".jsx"].iter().any(|e| path.ends_with(e))
}

pub fn verify_merged_contracts(repo: &Repo, base_commit: &str, merged_commit: &str) -> (Vec<String>, Vec<String>) {
    let mut parse_errors = Vec::new();
    let Ok(files) = index_revision(repo, merged_commit, &mut parse_errors) else {
        return (parse_errors, Vec::new());
    };
    let changed: BTreeSet<String> = repo
        .changed_files(base_commit, merged_commit)
        .unwrap_or_default()
        .into_iter()
        .map(|c| c.path)
        .collect();
    let index = RepoIndex::new(files.values().cloned());
    let mut violations = Vec::new();
    for path in &changed {
        let Some(f) = files.get(path) else { continue };
        for r in &f.refs {
            if !r.is_call {
                continue;
            }
            let Some(call) = &r.args else { continue };
            let Some(target) = index.resolve(f, r) else { continue };
            if target == r.from {
                continue;
            }
            // `Type::default()`, `Cli::command()`: a method the source does not
            // define (derived, from a trait) resolves to the type itself. Check a
            // call only against the symbol it names, never another one.
            if r.chain.last().is_some_and(|last| last != target.name()) {
                continue;
            }
            // `self.field.method(..)`: the method belongs to the field's type,
            // which is not known here, not to this class (whose own `method`,
            // if any, is a different symbol).
            if r.chain.len() > 2 && matches!(r.chain[0].as_str(), "self" | "this" | "cls" | "Self") {
                continue;
            }
            // Only flag hard post-merge violations when the receiver/callee is
            // deterministically bound (`self`/`this`/`cls`, an import, or a
            // top-level/class symbol of the current module), avoiding false
            // positives on untyped local receivers like `regex.match(s, pos)`.
            if r.chain.len() > 1 {
                let head = &r.chain[0];
                // A static call through a type's name (`Greet.Hi(..)` in C#/Java,
                // where same-namespace types need no import), when the call
                // already resolved to a member of a type with exactly that name.
                let via_type = r.chain.len() == 2
                    && target.parent().is_some_and(|p| {
                        let parent = seamlock_core::SymbolId::new(p);
                        parent.name() == head
                            && index
                                .symbol(&parent)
                                .is_some_and(|s| s.kind == seamlock_core::SymbolKind::Class)
                    });
                let bound = matches!(head.as_str(), "self" | "cls" | "this" | "Self")
                    || f.imports.iter().any(|b| &b.local == head)
                    || f.symbols.iter().any(|s| s.id.name() == head)
                    || via_type;
                if !bound {
                    continue;
                }
            }
            let Some(sym) = index.symbol(&target) else { continue };
            // Plain JavaScript checks no arity: a missing argument is
            // `undefined` and an extra one is ignored (TypeScript keeps it).
            if is_plain_javascript(&sym.path) {
                continue;
            }
            let Some(sig) = &sym.contract.signature else { continue };
            let is_static = sig.decorators.iter().any(|d| d.contains("staticmethod"));
            let bound = sym.kind == seamlock_core::SymbolKind::Method && !is_static;
            for p in check_call(sig, call, bound) {
                violations.push(format!("{}:{}  {}  -> `{}`: {p}", f.path, r.line, r.text, target));
            }
        }
    }
    violations.sort();
    violations.dedup();
    (parse_errors, violations)
}

fn run_shell(cmd: &str, dir: &Path) -> (bool, String) {
    match crate::shell::run_shell_timeout(cmd, dir, crate::shell::check_timeout()) {
        Ok(o) => {
            let lines: Vec<&str> = o.output.lines().collect();
            let tail = lines[lines.len().saturating_sub(25)..].join("\n");
            (o.ok, tail)
        }
        Err(e) => (false, e.to_string()),
    }
}

/// Starts the test output when no branch can be blamed for the failure.
pub const FAILS_WITHOUT_BRANCHES: &str = "[seamlock] The test command fails the same way without any of the branches, so none \
     of them is to blame. Check that the command runs on this computer.";

/// Whether `test_cmd` fails on `base` with the very message it gave after the
/// merge (`tail`), as a program that is not installed does. A real failure
/// says more than a few lines, so it does not cost another run of the tests.
pub fn fails_without_branches(repo: &Repo, base: &str, test_cmd: &str, tail: &str) -> bool {
    if tail.trim().is_empty() || tail.lines().count() > 3 {
        return false;
    }
    let Ok(scratch) = crate::scratch::Scratch::add(repo, base, "base-tests") else {
        return false;
    };
    let (ok, base_tail) = run_shell(test_cmd, scratch.path());
    !ok && base_tail.trim() == tail.trim()
}

/// Binary bisection over prefix commits `prefix_commits = [(branch_name, integrated_sha), ...]`
/// to find the first branch whose integration broke `test_cmd`.
pub fn bisect_prefix_failure(repo: &Repo, prefix_commits: &[(String, String)], test_cmd: &str) -> Option<String> {
    if prefix_commits.is_empty() || test_cmd.trim() == "true" {
        return None;
    }
    if prefix_commits.len() == 1 {
        return Some(prefix_commits[0].0.clone());
    }
    let mut lo = 0usize;
    let mut hi = prefix_commits.len() - 1;
    while lo < hi {
        let mid = (lo + hi) / 2;
        let rev = &prefix_commits[mid].1;
        let scratch = crate::scratch::Scratch::add(repo, rev, "bisect").ok()?;
        let (ok, _) = run_shell(test_cmd, scratch.path());
        drop(scratch);
        if ok {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    Some(prefix_commits[lo].0.clone())
}

pub fn smart_merge(cfg: &SmartMergeConfig) -> Result<SmartMergeReport> {
    if cfg.branches.is_empty() {
        bail!("at least one branch is required");
    }
    let repo = Repo::open(&cfg.repo)?;
    let base_commit = repo.rev_parse(&cfg.base)?;
    if let Some(cmd) = &cfg.merge_driver {
        let driver = format!("{cmd} merge --git %O %A %B -s %S -x %X -y %Y -p %P -l %L");
        repo.set_merge_driver(
            "seamlock-structured",
            &driver,
            &["*.py", "*.js", "*.ts", "*.tsx", "*.rs", "*.go", "*.json", "*.toml"],
        )?;
    }

    let analysis = analyze_branches(&repo, &base_commit, &cfg.branches, true)?;
    let (order, rationale) = contract_merge_order(&cfg.branches, &analysis.findings);

    let wt = std::env::temp_dir().join(format!(
        "seamlock-smart-merge-{}-{}",
        std::process::id(),
        crate::live::now_millis()
    ));
    let wt_s = wt.to_string_lossy().into_owned();
    repo.git(&["worktree", "add", "--detach", "--quiet", &wt_s, &base_commit])?;

    let mut clean_merges = Vec::new();
    let mut union_merges = BTreeMap::new();
    let mut conflicts = BTreeMap::new();
    let mut prefix_commits: Vec<(String, String)> = Vec::new();

    for b in &order {
        let head = repo.rev_parse(b)?;
        let msg = format!("seamlock merge: integrate {b}");
        let mut m = Repo::merge_into(&wt, &head, &msg)?;
        if !m.clean {
            let files = m.conflicted_files.clone();
            let u = Repo::merge_into_union(&wt, &head, &msg, &files, false, &crate::regions::verify_union)?;
            if u.clean {
                union_merges.insert(b.clone(), files);
                m = u;
            }
        } else {
            clean_merges.push(b.clone());
        }
        if m.clean {
            if let Ok(wt_repo) = Repo::open(&wt)
                && let Ok(sha) = wt_repo.rev_parse("HEAD")
            {
                prefix_commits.push((b.clone(), sha));
            }
        } else {
            conflicts.insert(b.clone(), m.conflicted_files);
        }
    }

    let merged_commit = Repo::open(&wt).and_then(|r| r.rev_parse("HEAD")).ok();
    let (parse_errors, post_merge_violations) = match &merged_commit {
        Some(mc) => verify_merged_contracts(&repo, &base_commit, mc),
        None => (Vec::new(), Vec::new()),
    };

    let type_check = if cfg.type_check && conflicts.is_empty() {
        crate::typecheck::run_type_check_diff(&repo, &base_commit, &wt)
    } else {
        None
    };

    let (tests_passed, tests_output_tail, bisected_culprit) = match &cfg.test_cmd {
        Some(cmd) => {
            let (ok, mut tail) = run_shell(cmd, &wt);
            let culprit = if !ok && fails_without_branches(&repo, &base_commit, cmd, &tail) {
                tail = format!("{FAILS_WITHOUT_BRANCHES}\n{tail}");
                None
            } else if !ok && conflicts.is_empty() && prefix_commits.len() > 1 {
                bisect_prefix_failure(&repo, &prefix_commits, cmd)
            } else if !ok && prefix_commits.len() == 1 {
                Some(prefix_commits[0].0.clone())
            } else {
                None
            };
            (Some(ok && conflicts.is_empty()), tail, culprit)
        }
        None => (None, String::new(), None),
    };

    let tc_ok = type_check.as_ref().is_none_or(|t| !t.available || t.ok);
    let tests_ok = tests_passed != Some(false);
    if let (Some(target), Some(mc)) = (&cfg.into_branch, &merged_commit)
        && conflicts.is_empty()
        && tc_ok
        && parse_errors.is_empty()
        && post_merge_violations.is_empty()
        && tests_ok
    {
        repo.git(&["branch", "-f", target, mc])?;
    }

    let _ = repo.git(&["worktree", "remove", "--force", &wt_s]);
    let _ = std::fs::remove_dir_all(&wt);

    Ok(SmartMergeReport {
        base: cfg.base.clone(),
        base_commit,
        order,
        merged_commit,
        into_branch: cfg.into_branch.clone(),
        clean_merges,
        union_merges,
        conflicts,
        post_merge_violations,
        parse_errors,
        type_check,
        tests_passed,
        tests_output_tail,
        bisected_culprit,
        rationale,
        analysis_summary: analysis.summary,
    })
}

pub fn render_smart_merge(r: &SmartMergeReport) -> String {
    let mut s = format!(
        "Seamlock Smart Merge against base {} ({})\n",
        r.base,
        &r.base_commit[..r.base_commit.len().min(10)]
    );
    let _ = writeln!(s, "  Order: {}", r.order.join(" -> "));
    if !r.rationale.is_empty() {
        s.push_str("  Contract ordering rationale:\n");
        for line in &r.rationale {
            let _ = writeln!(s, "    - {line}");
        }
    }
    if !r.union_merges.is_empty() {
        s.push_str("  Verified insertion-union merges:\n");
        for (b, files) in &r.union_merges {
            let _ = writeln!(s, "    - {b}: {}", files.join(", "));
        }
    }
    if !r.conflicts.is_empty() {
        s.push_str("  Unresolved conflicts:\n");
        for (b, files) in &r.conflicts {
            let _ = writeln!(s, "    - {b}: {}", files.join(", "));
        }
    }
    if !r.post_merge_violations.is_empty() {
        s.push_str("  Post-merge contract violations:\n");
        for v in &r.post_merge_violations {
            let _ = writeln!(s, "    - {v}");
        }
    } else if r.conflicts.is_empty() {
        s.push_str("  Post-merge contract conformance: PASS (0 broken call sites)\n");
    }
    if let Some(tc) = &r.type_check {
        let status = if !tc.available {
            "skipped (not installed)".to_owned()
        } else if tc.ok && tc.preexisting_count > 0 {
            format!("PASS (0 new errors; {} pre-existing on base)", tc.preexisting_count)
        } else if tc.ok {
            "PASS".to_owned()
        } else if tc.preexisting_count > 0 {
            format!(
                "FAIL ({} new error(s); {} pre-existing on base)",
                tc.diagnostics.len(),
                tc.preexisting_count
            )
        } else {
            "FAIL".to_owned()
        };
        let _ = writeln!(s, "  Tier-2 type check ({}): {status}", tc.tool);
        if tc.available && !tc.ok {
            for d in tc.diagnostics.iter().take(10) {
                let _ = writeln!(s, "    - {d}");
            }
        }
    }
    if let Some(ok) = r.tests_passed {
        let _ = writeln!(s, "  Test suite: {}", if ok { "PASS" } else { "FAIL" });
        if let Some(c) = &r.bisected_culprit {
            let _ = writeln!(s, "  Bisected culprit branch: `{c}`");
        }
        if r.tests_output_tail.starts_with(FAILS_WITHOUT_BRANCHES) {
            for line in r.tests_output_tail.lines() {
                let _ = writeln!(s, "    {line}");
            }
        }
    }
    if let Some(mc) = &r.merged_commit {
        let _ = writeln!(s, "  Merged commit: {mc}");
    }
    let tc_ok = r.type_check.as_ref().is_none_or(|t| !t.available || t.ok);
    if let Some(into) = &r.into_branch
        && r.conflicts.is_empty()
        && tc_ok
        && r.parse_errors.is_empty()
        && r.post_merge_violations.is_empty()
        && r.tests_passed != Some(false)
    {
        let _ = writeln!(s, "  Updated branch: `{into}`");
    }
    s
}

/// SASE Merge-Readiness Pack (MRP) covering all 5 structured evidence pillars.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MergeReadinessPack {
    pub schema_version: String,
    pub run_id: String,
    pub ready_to_merge: bool,
    pub functional_completeness: FunctionalCompleteness,
    pub sound_verification: SoundVerification,
    pub se_hygiene: SeHygiene,
    pub rationale: RationaleSection,
    pub auditability: AuditabilitySection,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FunctionalCompleteness {
    pub agents_total: usize,
    pub agents_succeeded: usize,
    pub branches: Vec<BranchSummary>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BranchSummary {
    pub name: String,
    pub changed_files: Vec<String>,
    pub symbols_added: usize,
    pub contracts_changed: usize,
    pub bodies_changed: usize,
    pub tests_alone_passed: Option<bool>,
    /// Why the agent stopped before finishing (its provider refused to continue).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    /// Files on the branch that still contain committed conflict markers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflict_markers: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SoundVerification {
    pub integration_order: Vec<String>,
    pub merge_clean: bool,
    pub union_merged_branches: BTreeMap<String, Vec<String>>,
    pub conflicted_branches: BTreeMap<String, Vec<String>>,
    /// Branches whose direct merge conflicted but whose whole work is in the
    /// integration through an agent that merged it during the run.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub absorbed_branches: BTreeMap<String, Vec<String>>,
    pub post_merge_contract_violations: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub type_check: Option<crate::typecheck::TypeCheckResult>,
    pub tests_passed: bool,
    /// Whether the suite passed on the branches that did merge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suite_passed: Option<bool>,
    /// Each ticket's acceptance check on the merged code.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ticket_checks: BTreeMap<String, bool>,
    /// How many tests the integrated run reported (None: not recognisable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tests_ran: Option<u64>,
    /// How many of them the run skipped (they verified nothing).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tests_skipped: Option<u64>,
    /// Tests the merged code removed compared with the base (`file: test`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tests_removed: Vec<String>,
    /// Lines the merged code added that skip or disable tests (`file: line`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tests_disabled: Vec<String>,
    /// Files of the merged code that contain conflict markers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflict_markers: Vec<String>,
    pub bisected_culprit: Option<String>,
    pub tests_output_tail: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SeHygiene {
    pub parse_errors: Vec<String>,
    pub duplicate_definitions: Vec<String>,
    pub breaking_contract_dependencies: usize,
    pub compatible_contract_dependencies: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub behavioral_advisories: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RationaleSection {
    pub ordering_edges: Vec<String>,
    pub handoffs_performed: BTreeMap<String, Vec<String>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AuditabilitySection {
    pub base_commit: String,
    pub integrated_commit: Option<String>,
    pub branch_commits: BTreeMap<String, String>,
    pub mode: String,
    pub model: String,
    pub wall_seconds: f64,
    pub total_cost_usd: f64,
    pub total_notices_delivered: u32,
    pub total_gate_blocks: u32,
}

/// Whether `path` holds tests (by the usual naming of Python, JS/TS, Go and
/// Rust projects).
fn is_test_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    path.split('/')
        .any(|d| matches!(d, "tests" | "test" | "__tests__" | "spec"))
        || name.starts_with("test_")
        || name.ends_with("_test.py")
        || name.ends_with("_test.go")
        || [".test.", ".spec."].iter().any(|m| name.contains(m))
}

/// A line that declares a test (Python, JS/TS, Go, Rust).
fn declares_test(line: &str) -> Option<String> {
    let t = line.trim_start();
    let name = |s: &str| {
        s.chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect::<String>()
    };
    if let Some(r) = t.strip_prefix("def test").or_else(|| t.strip_prefix("async def test")) {
        return Some(format!("test{}", name(r)));
    }
    if let Some(r) = t.strip_prefix("func Test") {
        return Some(format!("Test{}", name(r)));
    }
    if t.starts_with("#[test]") || t.starts_with("#[tokio::test]") {
        return Some("#[test]".into());
    }
    for p in ["it(", "test(", "it.only(", "test.only("] {
        if let Some(r) = t.strip_prefix(p) {
            return Some(r.chars().take(60).collect());
        }
    }
    None
}

/// A line that skips or disables tests unconditionally. Conditional skips
/// (on a missing dependency or platform) are not: whether they skipped shows in
/// the run's skipped count.
fn disables_test(line: &str) -> bool {
    let t = line.trim_start();
    if ["skipIf", "skipUnless", "skipif", "importorskip"]
        .iter()
        .any(|c| t.contains(c))
    {
        return false;
    }
    [
        "@unittest.skip",
        "@pytest.mark.skip",
        "pytest.skip(",
        "@pytest.mark.xfail",
        "self.skipTest(",
        "it.skip(",
        "test.skip(",
        "describe.skip(",
        "xit(",
        "xdescribe(",
        "it.todo(",
        "#[ignore",
        "t.Skip(",
    ]
    .iter()
    .any(|m| t.starts_with(m) || t.contains(&format!(" {m}")))
}

/// Tests the merged code removed and lines it added that disable tests,
/// compared with `base`: the suite passing then says less than it seems.
fn test_integrity(repo: &Repo, base: &str, merged: &str) -> (Vec<String>, Vec<String>) {
    let diff = repo
        .git(&["diff", "-U0", "--no-color", "--no-renames", base, merged])
        .unwrap_or_default();
    let (mut removed, mut added): (BTreeMap<String, i64>, BTreeMap<String, i64>) = Default::default();
    let mut removed_in: BTreeMap<String, String> = BTreeMap::new();
    let mut disabled = Vec::new();
    let mut file = String::new();
    for line in diff.lines() {
        if let Some(p) = line.strip_prefix("+++ ") {
            file = p.trim_start_matches("b/").to_owned();
            continue;
        }
        if line.starts_with("--- ") {
            if let Some(p) = line.strip_prefix("--- a/") {
                file = p.to_owned();
            }
            continue;
        }
        if !is_test_path(&file) {
            continue;
        }
        // Counted by test name across files, so a test moved to another
        // file is not reported as removed.
        if let Some(l) = line.strip_prefix('-') {
            if let Some(t) = declares_test(l) {
                *removed.entry(t.clone()).or_default() += 1;
                removed_in.entry(t).or_insert_with(|| file.clone());
            }
        } else if let Some(l) = line.strip_prefix('+') {
            if let Some(t) = declares_test(l) {
                *added.entry(t).or_default() += 1;
            }
            if disables_test(l) {
                disabled.push(format!("{file}: {}", l.trim()));
            }
        }
    }
    let removed = removed
        .into_iter()
        .filter(|(k, n)| added.get(k).copied().unwrap_or(0) < *n)
        .map(|(k, _)| format!("{}: {k}", removed_in.get(&k).map_or("", String::as_str)))
        .collect();
    (removed, disabled)
}

/// How many tests a run reported as skipped (unittest, pytest, Jest/Vitest).
pub fn tests_skipped_count(output: &str) -> Option<u64> {
    for line in output.lines().rev() {
        let l = line.to_lowercase();
        if let Some(i) = l.find("skipped=") {
            return l[i + "skipped=".len()..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
                .parse()
                .ok();
        }
        if let Some(i) = l.find(" skipped") {
            let n = l[..i].split(|c: char| !c.is_ascii_digit()).rfind(|s| !s.is_empty())?;
            return n.parse().ok();
        }
    }
    None
}

/// How many tests a test run reported, when its output says so (unittest,
/// pytest, Jest/Vitest, Mocha, Go, cargo).
pub fn tests_ran_count(output: &str) -> Option<u64> {
    let num_before = |s: &str, word: &str| -> Option<u64> {
        let i = s.find(word)?;
        s[..i]
            .split_whitespace()
            .last()?
            .trim_matches(|c: char| !c.is_ascii_digit())
            .parse()
            .ok()
    };
    let mut found = None;
    for line in output.lines().rev() {
        let l = line.trim();
        let lower = l.to_lowercase();
        if lower.contains("no tests ran") || lower.contains("collected 0 items") || lower.contains("no tests found") {
            return Some(0);
        }
        if let Some(r) = l.strip_prefix("Ran ") {
            return r.split_whitespace().next()?.parse().ok();
        }
        if lower.starts_with("tests:") || lower.starts_with("test files") {
            // Jest/Vitest: "Tests: 3 passed, 3 total"
            if let Some(n) = num_before(&lower, " total") {
                return Some(n);
            }
        }
        if lower.starts_with("test result:") {
            // cargo: "test result: ok. 12 passed; 0 failed; ..."
            let p = num_before(&lower, " passed").unwrap_or(0);
            let f = num_before(&lower, " failed").unwrap_or(0);
            found = Some(found.unwrap_or(0) + p + f);
            continue;
        }
        if found.is_none() && (lower.contains(" passed") || lower.contains(" passing")) {
            // pytest "5 passed in 0.1s", mocha "5 passing"
            if let Some(n) = num_before(&lower, " passed").or_else(|| num_before(&lower, " passing")) {
                return Some(n);
            }
        }
    }
    found
}

/// Files at `rev` that contain committed conflict markers (a conflict that was
/// handed to the agent and never resolved).
fn files_with_conflict_markers(repo: &Repo, rev: &str) -> Vec<String> {
    repo.git(&["grep", "-l", "-E", "^(<<<<<<<|>>>>>>>)( |$)", rev])
        .unwrap_or_default()
        .lines()
        .map(|l| l.split_once(':').map_or(l, |(_, p)| p).to_owned())
        .collect()
}

/// For every agent, the peers whose finished work it merged during the run,
/// directly or through a peer that had merged them first.
fn absorbed_peers<'a>(agents: impl IntoIterator<Item = (&'a str, &'a [String])>) -> BTreeMap<String, BTreeSet<String>> {
    let direct: BTreeMap<&str, &[String]> = agents.into_iter().collect();
    direct
        .keys()
        .map(|&agent| {
            let mut seen = BTreeSet::new();
            let mut stack: Vec<&str> = direct[agent].iter().map(String::as_str).collect();
            while let Some(p) = stack.pop() {
                if p != agent
                    && seen.insert(p.to_owned())
                    && let Some(next) = direct.get(p)
                {
                    stack.extend(next.iter().map(String::as_str));
                }
            }
            (agent.to_owned(), seen)
        })
        .collect()
}

fn agent_of<'a>(branch: &'a str, prefix: &str) -> &'a str {
    branch.strip_prefix(prefix).unwrap_or(branch)
}

/// Path -> blob id of every file at `rev`.
fn tree_blobs(repo: &Repo, rev: &str) -> BTreeMap<String, String> {
    repo.git(&["ls-tree", "-r", "-z", "--full-tree", rev])
        .unwrap_or_default()
        .split('\0')
        .filter_map(|e| {
            let (meta, path) = e.split_once('\t')?;
            Some((path.to_owned(), meta.split_whitespace().nth(2)?.to_owned()))
        })
        .collect()
}

/// Each branch's footprint without the work it merged from finished peers: a
/// symbol change is the peer's if the peer made the same change, and a file is
/// the peer's if the branch holds exactly the peer's version of it.
fn own_footprints(
    repo: &Repo,
    fps: &[seamlock_core::BranchFootprint],
    absorbed: &BTreeMap<String, BTreeSet<String>>,
    prefix: &str,
) -> Vec<seamlock_core::BranchFootprint> {
    if absorbed.values().all(BTreeSet::is_empty) {
        return fps.to_vec();
    }
    let blobs: BTreeMap<&str, BTreeMap<String, String>> = fps
        .iter()
        .map(|f| (f.name.as_str(), tree_blobs(repo, &f.name)))
        .collect();
    fps.iter()
        .map(|fp| {
            let peers: Vec<&seamlock_core::BranchFootprint> = match absorbed.get(agent_of(&fp.name, prefix)) {
                Some(set) if !set.is_empty() => {
                    fps.iter().filter(|p| set.contains(agent_of(&p.name, prefix))).collect()
                }
                _ => return fp.clone(),
            };
            let mut own = fp.clone();
            own.changes.retain(|c| {
                !peers.iter().any(|p| {
                    p.changes
                        .iter()
                        .any(|pc| pc.symbol == c.symbol && pc.kind == c.kind && pc.after == c.after)
                })
            });
            let mine = &blobs[fp.name.as_str()];
            own.changed_files.retain(|f| {
                !peers
                    .iter()
                    .any(|p| p.changed_files.contains(f) && blobs[p.name.as_str()].get(f) == mine.get(f))
            });
            own
        })
        .collect()
}

/// Whether a finding relates two branches where one merged the other's
/// finished work during the run (already reconciled in the merging branch).
fn between_absorbed(f: &Finding, absorbed: &BTreeMap<String, BTreeSet<String>>, prefix: &str) -> bool {
    let (a, b) = match f {
        Finding::FileOverlap { a, b, .. }
        | Finding::SameSymbol { a, b, .. }
        | Finding::DuplicateDefinition { a, b, .. } => (a, b),
        Finding::ContractDependency { producer, consumer, .. }
        | Finding::BehavioralDependency { producer, consumer, .. } => (producer, consumer),
    };
    let (a, b) = (agent_of(a, prefix), agent_of(b, prefix));
    absorbed.get(a).is_some_and(|s| s.contains(b)) || absorbed.get(b).is_some_and(|s| s.contains(a))
}

/// One line per cross-branch contract dependency that remained after hand-offs.
fn dependency_notes(findings: &[Finding], prefix: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for f in findings {
        if let Finding::ContractDependency {
            producer,
            consumer,
            symbol,
            breaking,
            ..
        } = f
        {
            let (p, c) = (agent_of(producer, prefix), agent_of(consumer, prefix));
            if p != c && seen.insert((p.to_owned(), c.to_owned(), symbol.0.clone())) {
                out.push(format!(
                    "`{p}` changed the contract of `{}`, which `{c}` uses ({})",
                    symbol.0,
                    if *breaking { "breaking" } else { "compatible" }
                ));
            }
        }
    }
    out
}

/// Build a complete SASE Merge-Readiness Pack at the end of `seamlock run`.
pub fn build_mrp_for_run(
    repo: &Repo,
    report: &RunReport,
    integrated_commit: Option<String>,
    bisected_culprit: Option<String>,
    type_check: Option<crate::typecheck::TypeCheckResult>,
) -> MergeReadinessPack {
    let branch_names: Vec<String> = report
        .agents
        .iter()
        .map(|a| format!("seamlock/{}/{}", report.run_id, a.name))
        .collect();
    let mut branch_commits = BTreeMap::new();
    for a in &report.agents {
        let br = format!("seamlock/{}/{}", report.run_id, a.name);
        if let Ok(sha) = repo.rev_parse(&br) {
            branch_commits.insert(a.name.clone(), sha);
        }
    }

    let analysis = analyze_branches(repo, &report.base, &branch_names, false).ok();
    // A branch that merged a finished peer during the run contains the peer's
    // work too. Attribute each change to the branch that made it, and drop
    // findings between branches that already merged each other.
    let prefix = format!("seamlock/{}/", report.run_id);
    let absorbed = absorbed_peers(report.agents.iter().map(|a| (a.name.as_str(), a.merges.as_slice())));
    let own = analysis
        .as_ref()
        .map(|an| own_footprints(repo, &an.branches, &absorbed, &prefix));
    let own_findings: Vec<Finding> = own
        .as_ref()
        .map(|fps| {
            seamlock_core::analyze(fps)
                .into_iter()
                .filter(|f| !between_absorbed(f, &absorbed, &prefix))
                .collect()
        })
        .unwrap_or_default();
    let ordering_edges = dependency_notes(&own_findings, &prefix);

    let mut branches = Vec::new();
    for a in &report.agents {
        let br_ref = format!("seamlock/{}/{}", report.run_id, a.name);
        let fp = own.as_ref().and_then(|fps| fps.iter().find(|b| b.name == br_ref));
        let (changed_files, symbols_added, contracts_changed, bodies_changed) = match fp {
            Some(f) => (
                f.changed_files.iter().cloned().collect(),
                f.changes.iter().filter(|c| c.kind == ChangeKind::Added).count(),
                f.changes
                    .iter()
                    .filter(|c| c.kind == ChangeKind::ContractChanged)
                    .count(),
                f.changes.iter().filter(|c| c.kind == ChangeKind::BodyChanged).count(),
            ),
            None => (Vec::new(), 0, 0, 0),
        };
        branches.push(BranchSummary {
            name: a.name.clone(),
            changed_files,
            symbols_added,
            contracts_changed,
            bodies_changed,
            tests_alone_passed: a.tests_alone_passed,
            stop_reason: a.stop_reason.clone(),
            conflict_markers: files_with_conflict_markers(repo, &br_ref),
        });
    }

    let (parse_errors, post_merge_contract_violations) = match &integrated_commit {
        Some(mc) => verify_merged_contracts(repo, &report.base, mc),
        None => (Vec::new(), Vec::new()),
    };

    // Check duplicate definitions directly on the integrated commit (against
    // `base`) rather than pairwise across post-handoff branches that legitimately
    // share merged producer commits!
    let duplicate_definitions = match &integrated_commit {
        Some(mc) => {
            let changed: Vec<String> = repo
                .changed_files(&report.base, mc)
                .unwrap_or_default()
                .into_iter()
                .map(|c| c.path)
                .filter(|p| seamlock_lang::is_supported_path(p))
                .collect();
            let base_contents = repo.read_files(&report.base, &changed).unwrap_or_default();
            let merged_contents = repo.read_files(mc, &changed).unwrap_or_default();
            let mut dups = Vec::new();
            for p in &changed {
                if let Some(m_src) = merged_contents.get(p) {
                    let b_src = base_contents.get(p).map(String::as_str).unwrap_or("");
                    dups.extend(crate::regions::duplicate_definitions(p, m_src, b_src, b_src));
                }
            }
            dups.sort();
            dups.dedup();
            dups
        }
        None => Vec::new(),
    };

    let mut seen_beh = BTreeSet::new();
    let behavioral_advisories: Vec<String> = own_findings
        .iter()
        .filter_map(|f| match f {
            Finding::BehavioralDependency {
                producer,
                consumer,
                symbol,
                shifts,
                ..
            } => {
                let shift_text = shifts.join("; ");
                if !seen_beh.insert((symbol.0.clone(), shift_text.clone())) {
                    return None;
                }
                let prod_name = producer.rsplit('/').next().unwrap_or(producer);
                let cons_name = consumer.rsplit('/').next().unwrap_or(consumer);
                Some(format!(
                    "`{prod_name}` -> `{cons_name}` on `{symbol}` (same signature): {shift_text}"
                ))
            }
            _ => None,
        })
        .collect();

    let (breaking_deps, compat_deps) = if analysis.is_some() {
        let s = seamlock_core::summarize(&own_findings);
        (
            s.breaking_contract_dependencies,
            s.contract_dependencies.saturating_sub(s.breaking_contract_dependencies),
        )
    } else {
        (0, 0)
    };

    let handoffs_performed: BTreeMap<String, Vec<String>> = report
        .agents
        .iter()
        .filter(|a| !a.merges.is_empty())
        .map(|a| (a.name.clone(), a.merges.clone()))
        .collect();

    let agents_succeeded = report.agents.iter().filter(|a| !a.is_error).count();
    let merge_clean = report.integration.conflicts.is_empty();
    let type_check_ok = type_check.as_ref().is_none_or(|t| !t.available || t.ok);
    let tests_ran = tests_ran_count(&report.integration.tests_output_tail);
    let (tests_removed, tests_disabled) = match &integrated_commit {
        Some(mc) => test_integrity(repo, &report.base, mc),
        None => (Vec::new(), Vec::new()),
    };
    let merged_markers = integrated_commit
        .as_deref()
        .map(|mc| files_with_conflict_markers(repo, mc))
        .unwrap_or_default();
    let ready_to_merge = report.integration.ticket_checks.values().all(|ok| *ok)
        && tests_ran != Some(0)
        && tests_removed.is_empty()
        && tests_disabled.is_empty()
        && merged_markers.is_empty()
        && merge_clean
        && report.integration.tests_passed
        && type_check_ok
        && agents_succeeded == report.agents.len()
        && parse_errors.is_empty()
        && duplicate_definitions.is_empty()
        && post_merge_contract_violations.is_empty()
        && branches.iter().all(|b: &BranchSummary| b.conflict_markers.is_empty());

    MergeReadinessPack {
        schema_version: "1.0".into(),
        run_id: report.run_id.clone(),
        ready_to_merge,
        functional_completeness: FunctionalCompleteness {
            agents_total: report.agents.len(),
            agents_succeeded,
            branches,
        },
        sound_verification: SoundVerification {
            integration_order: report.integration.order.clone(),
            merge_clean,
            union_merged_branches: report.integration.unions.clone(),
            conflicted_branches: report.integration.conflicts.clone(),
            absorbed_branches: report.integration.absorbed.clone(),
            post_merge_contract_violations,
            type_check,
            tests_passed: report.integration.tests_passed,
            suite_passed: report.integration.suite_passed,
            ticket_checks: report.integration.ticket_checks.clone(),
            tests_ran,
            tests_skipped: tests_skipped_count(&report.integration.tests_output_tail),
            tests_removed,
            tests_disabled,
            conflict_markers: merged_markers,
            bisected_culprit,
            tests_output_tail: report.integration.tests_output_tail.clone(),
        },
        se_hygiene: SeHygiene {
            parse_errors,
            duplicate_definitions,
            breaking_contract_dependencies: breaking_deps,
            compatible_contract_dependencies: compat_deps,
            behavioral_advisories,
        },
        rationale: RationaleSection {
            ordering_edges,
            handoffs_performed,
        },
        auditability: AuditabilitySection {
            base_commit: report.base.clone(),
            integrated_commit,
            branch_commits,
            mode: format!("{:?}", report.mode).to_lowercase(),
            model: report.model.clone(),
            wall_seconds: report.wall_seconds,
            total_cost_usd: report.total_cost_usd,
            total_notices_delivered: report.agents.iter().map(|a| a.notices_delivered).sum(),
            total_gate_blocks: report.agents.iter().map(|a| a.gate_blocks).sum(),
        },
    }
}

pub fn render_mrp_markdown(mrp: &MergeReadinessPack) -> String {
    let verdict = if mrp.ready_to_merge {
        "READY TO MERGE"
    } else {
        "NEEDS ATTENTION"
    };
    let mut s = format!("# Merge-Readiness Pack: `{}` — **{verdict}**\n\n", mrp.run_id);

    s.push_str("## 1. Functional Completeness\n\n");
    let _ = writeln!(
        s,
        "- Agents completed without terminal error: **{}/{}**",
        mrp.functional_completeness.agents_succeeded, mrp.functional_completeness.agents_total
    );
    for b in mrp
        .functional_completeness
        .branches
        .iter()
        .filter(|b| b.stop_reason.is_some())
    {
        let _ = writeln!(
            s,
            "  - `{}` **stopped before finishing, work incomplete**: {}",
            b.name,
            b.stop_reason.as_deref().unwrap_or_default()
        );
    }
    for b in mrp
        .functional_completeness
        .branches
        .iter()
        .filter(|b| !b.conflict_markers.is_empty())
    {
        let _ = writeln!(
            s,
            "  - `{}` **still contains unresolved conflict markers** in {}: a merge conflict was handed to the \
             agent and never resolved",
            b.name,
            b.conflict_markers.join(", ")
        );
    }
    s.push('\n');
    s.push_str(
        "| Branch / Agent | Files | +Symbols | Contract Δ | Body Δ | Tests Alone |\n|---|---|---|---|---|---|\n",
    );
    for b in &mrp.functional_completeness.branches {
        let alone = match b.tests_alone_passed {
            Some(true) => "pass",
            Some(false) => "FAIL",
            None => "-",
        };
        let _ = writeln!(
            s,
            "| `{}` | {} | {} | {} | {} | {} |",
            b.name,
            b.changed_files.len(),
            b.symbols_added,
            b.contracts_changed,
            b.bodies_changed,
            alone
        );
    }

    s.push_str("\n## 2. Sound Verification\n\n");
    let _ = writeln!(
        s,
        "- **Integration order**: `{}`",
        mrp.sound_verification.integration_order.join(" -> ")
    );
    let _ = writeln!(
        s,
        "- **Textual / verified-union merge clean**: `{}`",
        mrp.sound_verification.merge_clean
    );
    for (b, files) in &mrp.sound_verification.absorbed_branches {
        let _ = writeln!(
            s,
            "  - `{b}`: all of its work is in the integration through an agent that merged it during the run; \
             merging it again directly would only re-conflict in {}",
            files.join(", ")
        );
    }
    let _ = writeln!(
        s,
        "- **Post-merge contract violations**: **{}**",
        mrp.sound_verification.post_merge_contract_violations.len()
    );
    if let Some(tc) = &mrp.sound_verification.type_check {
        let status = if !tc.available {
            "SKIPPED (not installed)".to_owned()
        } else if tc.ok && tc.preexisting_count > 0 {
            format!("PASS (0 new errors; {} pre-existing on base)", tc.preexisting_count)
        } else if tc.ok {
            "PASS".to_owned()
        } else {
            format!("FAIL ({} new error(s))", tc.diagnostics.len())
        };
        let _ = writeln!(s, "- **Tier-2 type check (`{}`)**: **{status}**", tc.tool);
        if tc.available && !tc.ok {
            for d in tc.diagnostics.iter().take(10) {
                let _ = writeln!(s, "  - `{d}`");
            }
        }
    }
    let sv = &mrp.sound_verification;
    let suite = if sv.tests_passed {
        "PASS".to_owned()
    } else if !sv.conflicted_branches.is_empty() {
        let names: Vec<&str> = sv.conflicted_branches.keys().map(String::as_str).collect();
        format!(
            "FAIL (not merged: {}; {})",
            names.join(", "),
            match sv.suite_passed {
                Some(true) => "the suite PASSES on the branches that merged",
                Some(false) => "the suite also FAILS on the branches that merged",
                None => "the suite ran on the branches that merged",
            }
        )
    } else {
        "FAIL".to_owned()
    };
    let _ = writeln!(s, "- **Integrated test suite**: **{suite}**");
    match sv.tests_ran {
        Some(0) => {
            let _ = writeln!(
                s,
                "- **Tests that ran**: **0**: the suite passed without testing anything"
            );
        }
        Some(n) => match sv.tests_skipped.filter(|k| *k > 0) {
            Some(k) => {
                let _ = writeln!(
                    s,
                    "- **Tests that ran**: {n}, of which **{k} skipped** (a skipped test verified nothing)"
                );
            }
            None => {
                let _ = writeln!(s, "- **Tests that ran**: {n}, none skipped");
            }
        },
        None => {
            let _ = writeln!(s, "- **Tests that ran**: not recognisable from the test output");
        }
    }
    if !sv.ticket_checks.is_empty() {
        let failing: Vec<&str> = sv
            .ticket_checks
            .iter()
            .filter(|(_, ok)| !**ok)
            .map(|(n, _)| n.as_str())
            .collect();
        if failing.is_empty() {
            let _ = writeln!(
                s,
                "- **Ticket acceptance checks on the merged code**: **PASS** ({}/{})",
                sv.ticket_checks.len(),
                sv.ticket_checks.len()
            );
        } else {
            let _ = writeln!(
                s,
                "- **Ticket acceptance checks on the merged code**: **FAIL**: {} (they passed on the agent's branch \
                 but not after merging)",
                failing.join(", ")
            );
        }
    }
    if !sv.tests_removed.is_empty() {
        let _ = writeln!(
            s,
            "- **Tests removed compared with the base**: **{}**",
            sv.tests_removed.len()
        );
        for t in sv.tests_removed.iter().take(10) {
            let _ = writeln!(s, "  - `{t}`");
        }
    }
    if !sv.tests_disabled.is_empty() {
        let _ = writeln!(
            s,
            "- **Tests skipped or disabled by the merged code**: **{}**",
            sv.tests_disabled.len()
        );
        for t in sv.tests_disabled.iter().take(10) {
            let _ = writeln!(s, "  - `{t}`");
        }
    }
    if !sv.conflict_markers.is_empty() {
        let _ = writeln!(
            s,
            "- **Conflict markers in the merged code**: **{}**",
            sv.conflict_markers.join(", ")
        );
    }
    if let Some(c) = &mrp.sound_verification.bisected_culprit {
        let _ = writeln!(s, "- **Bisected culprit branch**: `{c}`");
    }
    for v in &mrp.sound_verification.post_merge_contract_violations {
        let _ = writeln!(s, "  - `{v}`");
    }

    s.push_str("\n## 3. Software Engineering Hygiene\n\n");
    let _ = writeln!(
        s,
        "- Syntax / AST parse errors: **{}**",
        mrp.se_hygiene.parse_errors.len()
    );
    let _ = writeln!(
        s,
        "- Unresolved duplicate symbol definitions: **{}**",
        mrp.se_hygiene.duplicate_definitions.len()
    );
    let reconciled = if mrp.se_hygiene.breaking_contract_dependencies > 0
        && mrp.sound_verification.post_merge_contract_violations.is_empty()
    {
        " (all reconciled: 0 post-merge violations)"
    } else {
        ""
    };
    let _ = writeln!(
        s,
        "- Cross-branch contract dependencies: **{} breaking**, **{} compatible**{reconciled}",
        mrp.se_hygiene.breaking_contract_dependencies, mrp.se_hygiene.compatible_contract_dependencies
    );
    if !mrp.se_hygiene.behavioral_advisories.is_empty() {
        let _ = writeln!(
            s,
            "- Behavioral seams (advisory, same signature): **{}**",
            mrp.se_hygiene.behavioral_advisories.len()
        );
        for adv in &mrp.se_hygiene.behavioral_advisories {
            let _ = writeln!(s, "  - {adv}");
        }
    }

    s.push_str("\n## 4. Integration Rationale\n\n");
    if mrp.rationale.ordering_edges.is_empty() && mrp.rationale.handoffs_performed.is_empty() {
        s.push_str("- No contract dependencies between branches; each branch changed only its own contracts.\n");
    } else {
        for e in &mrp.rationale.ordering_edges {
            let _ = writeln!(s, "- {e}");
        }
        for (agent, peers) in &mrp.rationale.handoffs_performed {
            let _ = writeln!(
                s,
                "- `{agent}` incorporated finished peer(s) live: {}",
                peers.join(", ")
            );
        }
    }

    s.push_str("\n## 5. Auditability\n\n");
    let _ = writeln!(s, "- **Base commit**: `{}`", mrp.auditability.base_commit);
    if let Some(ic) = &mrp.auditability.integrated_commit {
        let _ = writeln!(s, "- **Integrated commit**: `{ic}`");
    }
    let _ = writeln!(
        s,
        "- **Mode / Model**: `{}` / `{}`",
        mrp.auditability.mode,
        crate::run::model_label(&mrp.auditability.model)
    );
    let _ = writeln!(
        s,
        "- **Telemetry**: {:.1}s wall time, ${:.4} cost, {} notices delivered, {} finish-gate blocks",
        mrp.auditability.wall_seconds,
        mrp.auditability.total_cost_usd,
        mrp.auditability.total_notices_delivered,
        mrp.auditability.total_gate_blocks
    );
    s.push_str("\n## What this verdict covers\n\n");
    let sv = &mrp.sound_verification;
    // Only what actually ran is claimed.
    let mut checked = vec![
        "the branches merged without conflicts or leftover conflict markers".to_owned(),
        "no contract between the agents' code is broken, with no duplicate definitions or parse errors".to_owned(),
        "the test suite passes on the merged code".to_owned(),
    ];
    match sv.tests_ran {
        Some(n) if n > 0 => checked.push(format!(
            "{n} tests ran{}",
            match sv.tests_skipped.filter(|k| *k > 0) {
                Some(k) => format!(" ({k} skipped)"),
                None => String::new(),
            }
        )),
        _ => {}
    }
    checked.push("no test was removed or unconditionally disabled".to_owned());
    if !sv.ticket_checks.is_empty() {
        checked.push(format!(
            "all {} tickets' own acceptance checks pass on the merged code",
            sv.ticket_checks.len()
        ));
    }
    if sv.type_check.as_ref().is_some_and(|t| t.available) {
        checked.push("the type checker passes".to_owned());
    }
    if mrp.ready_to_merge {
        let _ = writeln!(
            s,
            "READY TO MERGE means these checks ran and passed: {}.\n",
            checked.join("; ")
        );
    } else {
        s.push_str(
            "NEEDS ATTENTION means at least one check above failed or could not run; the items in bold say which.\n\n",
        );
    }
    let mut not_checked = vec!["behaviour no test covers (UI and browser flows, failure paths, performance, security)"];
    if sv.ticket_checks.is_empty() {
        not_checked.push("each ticket's own acceptance criteria (the run had no per-ticket `check`)");
    }
    if sv.tests_ran.is_none() {
        not_checked.push("how many tests ran (not recognisable from the output)");
    }
    let _ = writeln!(
        s,
        "Not verified: {}. The agents wrote their own tests. Review the diff and try the product before merging.",
        not_checked.join("; ")
    );
    s
}

#[cfg(test)]
mod absorbed_tests {
    use super::*;
    use seamlock_core::SymbolId;

    fn absorbed() -> BTreeMap<String, BTreeSet<String>> {
        let none: Vec<String> = vec![];
        let review = vec!["postcode".to_owned(), "harvest".to_owned()];
        let news = vec!["review".to_owned()];
        absorbed_peers([
            ("cli", none.as_slice()),
            ("harvest", none.as_slice()),
            ("postcode", none.as_slice()),
            ("review", review.as_slice()),
            ("news", news.as_slice()),
        ])
    }

    #[test]
    fn peers_merged_through_another_peer_count_as_absorbed() {
        let a = absorbed();
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>();
        assert_eq!(a["news"], names(&["review", "postcode", "harvest"]));
        assert_eq!(a["review"], names(&["postcode", "harvest"]));
        assert!(a["cli"].is_empty());
    }

    fn dep(producer: &str, consumer: &str) -> Finding {
        Finding::ContractDependency {
            producer: format!("seamlock/r/{producer}"),
            consumer: format!("seamlock/r/{consumer}"),
            symbol: SymbolId("shop.orders.checkout".into()),
            before: None,
            after: None,
            sites: vec![],
            breaking: false,
            violations: vec![],
            reasons: vec![],
            file_disjoint: false,
        }
    }

    #[test]
    fn findings_between_merged_branches_are_dropped_and_others_kept() {
        let a = absorbed();
        // `news` already holds postcode's change: reconciled, not a dependency.
        assert!(between_absorbed(&dep("postcode", "news"), &a, "seamlock/r/"));
        assert!(between_absorbed(&dep("news", "postcode"), &a, "seamlock/r/"));
        // `cli` never merged postcode: a real dependency.
        assert!(!between_absorbed(&dep("postcode", "cli"), &a, "seamlock/r/"));
    }

    #[test]
    fn dependency_notes_state_the_dependency_once_without_claiming_an_order() {
        let notes = dependency_notes(&[dep("postcode", "cli"), dep("postcode", "cli")], "seamlock/r/");
        assert_eq!(
            notes,
            vec!["`postcode` changed the contract of `shop.orders.checkout`, which `cli` uses (compatible)".to_owned()]
        );
    }
}

#[cfg(test)]
mod gate_tests {
    use super::*;

    #[test]
    fn tests_ran_is_read_from_common_runners() {
        assert_eq!(tests_ran_count("....\n----\nRan 22 tests in 0.01s\n\nOK\n"), Some(22));
        assert_eq!(
            tests_ran_count("----\nRan 0 tests in 0.000s\n\nNO TESTS RAN\n"),
            Some(0)
        );
        assert_eq!(tests_ran_count("===== 5 passed, 1 warning in 0.12s ====="), Some(5));
        assert_eq!(
            tests_ran_count("collected 0 items\n\n==== no tests ran in 0.01s ===="),
            Some(0)
        );
        assert_eq!(
            tests_ran_count("Test Files  2 passed (2)\n     Tests  7 passed (7)\nTests:       7 passed, 7 total"),
            Some(7)
        );
        assert_eq!(
            tests_ran_count("test result: ok. 3 passed; 0 failed; 0 ignored\ntest result: ok. 2 passed; 1 failed;"),
            Some(6)
        );
        assert_eq!(tests_ran_count("ok  \texample.com/pkg\t0.01s"), None);
        assert_eq!(tests_skipped_count("Ran 9 tests in 0.1s\n\nOK (skipped=2)"), Some(2));
        assert_eq!(tests_skipped_count("==== 5 passed, 3 skipped in 0.2s ===="), Some(3));
        assert_eq!(tests_skipped_count("Ran 9 tests in 0.1s\n\nOK"), None);
        assert!(!disables_test(
            "@unittest.skipIf(TestClient is None, \"fastapi not installed\")"
        ));
        assert!(disables_test("    @unittest.skip(\"later\")"));
    }

    #[test]
    fn removed_and_disabled_tests_are_found_in_the_merged_diff() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        let git = |args: &[&str]| {
            let o = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(d)
                .output()
                .unwrap();
            assert!(o.status.success(), "git {args:?}");
            String::from_utf8_lossy(&o.stdout).trim().to_owned()
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::create_dir_all(d.join("tests")).unwrap();
        std::fs::write(
            d.join("tests/test_a.py"),
            "def test_one():\n    assert 1\n\ndef test_two():\n    assert 2\n",
        )
        .unwrap();
        std::fs::write(d.join("tests/test_b.py"), "def test_moved():\n    assert 3\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        let base = git(&["rev-parse", "HEAD"]);
        // test_two removed, test_moved moved to another file, test_one skipped.
        std::fs::write(
            d.join("tests/test_a.py"),
            "import pytest\n\n@pytest.mark.skip(reason=\"flaky\")\ndef test_one():\n    assert 1\n",
        )
        .unwrap();
        std::fs::remove_file(d.join("tests/test_b.py")).unwrap();
        std::fs::write(d.join("tests/test_c.py"), "def test_moved():\n    assert 3\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "merged"]);
        let repo = Repo::open(d).unwrap();
        let (removed, disabled) = test_integrity(&repo, &base, "HEAD");
        assert_eq!(removed, vec!["tests/test_a.py: test_two".to_owned()]);
        assert_eq!(
            disabled,
            vec!["tests/test_a.py: @pytest.mark.skip(reason=\"flaky\")".to_owned()]
        );
    }
}

#[cfg(test)]
mod language_verification_tests {
    use super::*;

    /// Post-merge verification across C#, Rust and JavaScript: real breaks are
    /// reported, valid code in each language's idioms is not.
    #[test]
    fn post_merge_verification_follows_each_languages_call_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        let git = |args: &[&str]| {
            let o = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(d)
                .output()
                .unwrap();
            assert!(o.status.success(), "git {args:?}");
            String::from_utf8_lossy(&o.stdout).trim().to_owned()
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(d.join("README.md"), "x\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        let base = git(&["rev-parse", "HEAD"]);
        let files = [
            // C#: a static call through the type name is checked (real break) ...
            (
                "Greet.cs",
                "namespace D;\npublic static class Greet\n{\n    public static string Hi(string name, string lang) => lang + name;\n}\n",
            ),
            (
                "Use.cs",
                "namespace D;\npublic static class Use\n{\n    public static string Ana() => Greet.Hi(\"ana\");\n    public static int Six() => Calc.Sum(1, 2, 3) + Calc.Sum();\n}\n",
            ),
            // ... and a `params` array takes any number of arguments.
            (
                "Calc.cs",
                "namespace D;\npublic static class Calc\n{\n    public static int Sum(params int[] xs) { return 0; }\n}\n",
            ),
            // Rust: a call inside a macro is checked (real break); derived
            // methods, struct update syntax and a field's own method are not.
            (
                "src/lib.rs",
                "pub fn greet(name: &str, lang: &str) -> String {\n    format!(\"{lang}{name}\")\n}\n\n#[derive(Default)]\npub struct S {\n    pub a: i32,\n    pub b: i32,\n    call: Box<dyn Fn(i32, i32) -> i32>,\n}\n\nimpl S {\n    pub fn call(&self) -> i32 {\n        0\n    }\n    pub fn run(&self) -> i32 {\n        (self.call)(1, 2)\n    }\n}\n\npub fn f() {\n    println!(\"{}\", greet(\"x\"));\n    let _s = S::default();\n    let _t = S { a: 1, ..Default::default() };\n}\n",
            ),
            // JavaScript: missing arguments are `undefined`, not a broken contract.
            (
                "web/loans.js",
                "export function loanCard(loan, book) {\n  return loan + book;\n}\n",
            ),
            (
                "web/use.js",
                "import { loanCard } from \"./loans.js\";\nexport const x = loanCard(1);\n",
            ),
            // C: `...` takes any number of further arguments.
            (
                "util.c",
                "int sum(int n, ...) { return n; }\nint use_sum(void) { return sum(3, 1, 2, 3); }\n",
            ),
            // Kotlin: a same-package function in another file is checked (real
            // break); a default value makes its parameter optional.
            (
                "kt/Greet.kt",
                "package d\n\nfun greet(name: String, lang: String): String = lang + name\n\nfun scale(x: Int, factor: Int = 2): Int = x * factor\n",
            ),
            (
                "kt/Use.kt",
                "package d\n\nfun ana(): String = greet(\"ana\")\n\nfun twice(): Int = scale(21)\n",
            ),
            // Swift: the same within a module.
            (
                "sw/Greet.swift",
                "func hello(_ name: String, lang: String) -> String { lang + name }\n\nfunc grow(_ x: Int, by: Int = 2) -> Int { x + by }\n",
            ),
            (
                "sw/Use.swift",
                "func ana() -> String { hello(\"ana\") }\n\nfunc more() -> Int { grow(1) }\n",
            ),
        ];
        for (p, t) in files {
            let path = d.join(p);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, t).unwrap();
        }
        git(&["add", "-A"]);
        git(&["commit", "-qm", "merged"]);
        let repo = Repo::open(d).unwrap();
        let (_, violations) = verify_merged_contracts(&repo, &base, "HEAD");
        let has = |needle: &str| violations.iter().any(|v| v.contains(needle));
        assert!(has("Greet.Hi(\"ana\")"), "C# break missed: {violations:#?}");
        assert!(has("greet(\"x\")"), "Rust macro call missed: {violations:#?}");
        assert!(has("greet(\"ana\")"), "Kotlin break missed: {violations:#?}");
        assert!(has("hello(\"ana\")"), "Swift break missed: {violations:#?}");
        assert_eq!(violations.len(), 4, "only the four real breaks: {violations:#?}");
    }
}

#[cfg(test)]
mod merge_order_rationale_tests {
    use super::contract_merge_order;
    use seamlock_core::{Finding, SymbolId};

    fn dep(producer: &str, consumer: &str, symbol: &str) -> Finding {
        Finding::ContractDependency {
            producer: producer.into(),
            consumer: consumer.into(),
            symbol: SymbolId::new(symbol),
            before: None,
            after: None,
            sites: Vec::new(),
            breaking: true,
            violations: Vec::new(),
            reasons: Vec::new(),
            file_disjoint: false,
        }
    }

    /// The rationale explains the order that was chosen: it never claims an
    /// order the result contradicts, and a mutual dependency is said once.
    #[test]
    fn the_rationale_never_contradicts_the_order() {
        let branches: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        let findings = vec![dep("a", "b", "m.f"), dep("b", "a", "m.g"), dep("a", "c", "m.f")];
        let (order, rationale) = contract_merge_order(&branches, &findings);
        let at = |b: &str| order.iter().position(|o| o == b).unwrap();
        for line in &rationale {
            if let Some(rest) = line.strip_prefix('`')
                && let Some((first, tail)) = rest.split_once("` ordered before `")
            {
                let second = tail.split('`').next().unwrap();
                assert!(at(first) < at(second), "{line} contradicts {order:?}");
            }
        }
        let mutual: Vec<&String> = rationale
            .iter()
            .filter(|l| l.contains("depend on each other"))
            .collect();
        assert_eq!(mutual.len(), 1, "{rationale:?}");
        assert!(
            rationale.iter().any(|l| l.contains("`a` ordered before `c`")),
            "{rationale:?}"
        );
    }
}

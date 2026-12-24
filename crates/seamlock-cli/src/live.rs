//! The live coordination daemon.
//!
//! Agents (Claude Code or OpenCode sessions) report every tool call through
//! hooks (`seamlock hook`), which forward the hook input to this daemon over a
//! local TCP connection. The daemon keeps each agent's symbol footprint up to
//! date, runs the coherence protocol, delivers notices through
//! `additionalContext`, and enforces the finish gate in the `Stop` hook.
//!
//! The finish gate makes notices *verifiable*: before an agent may finish
//! while depending on a contract another agent changed, Seamlock waits for that
//! producer to finish, merges the producer's branch into the agent's worktree
//! (so the agent can see the new code), and checks every call site of the
//! changed symbol against the new signature.

use crate::workspace::{LocalWorktree, Workspace};
use crate::{footprint_and_index_keeping, index_revision};
use anyhow::{Context, Result};
use seamlock_core::{
    AgentId, ChangeKind, Digest, Directory, Notice, NoticeKind, SymbolId, SymbolKind, check_call, diff_symbols,
};
use seamlock_git::{FileStatus, Repo};
use seamlock_lang::{FileIndex, RepoIndex};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// No hooks at all (baseline).
    Off,
    /// Hooks installed; Seamlock observes and logs but never intervenes.
    Observe,
    /// Full protocol: notices and finish gate.
    Enforce,
}

impl std::str::FromStr for Mode {
    type Err = String;
    fn from_str(s: &str) -> std::result::Result<Self, String> {
        match s {
            "off" => Ok(Mode::Off),
            "observe" => Ok(Mode::Observe),
            "enforce" => Ok(Mode::Enforce),
            _ => Err(format!("unknown mode {s} (off | observe | enforce)")),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Running,
    Finished,
    /// The agent's process ended without passing the finish gate (out of
    /// turns, crashed). Nobody waits for it; its work is handed over like a
    /// finished agent's.
    Exited,
}

impl Status {
    /// Finished, or ended without finishing: its work will not change.
    pub fn done(self) -> bool {
        matches!(self, Status::Finished | Status::Exited)
    }
}

/// Upper bound on finish-gate blocks per agent (liveness guarantee).
pub const MAX_GATE_BLOCKS: u32 = 6;

#[derive(Clone, Debug, Default, Serialize)]
pub struct AgentStats {
    pub tool_events: u32,
    pub footprint_refreshes: u32,
    pub notices_delivered: u32,
    pub gate_blocks: u32,
    pub merges: Vec<String>,
    pub merge_conflicts: Vec<String>,
    /// Region conflicts this agent was told to yield.
    pub region_conflicts: u32,
    /// Times the ticket's acceptance check sent the agent back.
    pub check_blocks: u32,
}

#[derive(Debug)]
pub struct AgentInfo {
    pub name: String,
    /// Where the agent's tree is and how the engine reaches it.
    pub workspace: Arc<dyn Workspace>,
    pub branch: String,
    /// Commit the agent's own changes are measured against (moves after merges).
    pub base: String,
    pub status: Status,
    pub session_id: Option<String>,
    pub outbox: Vec<Notice>,
    pub merged_producers: BTreeSet<String>,
    /// Exact peer commits merged into this agent's worktree, used to filter out
    /// peer-authored changes even when multi-peer virtual merges had conflicts.
    pub merged_revs: BTreeMap<String, String>,
    pub index: Option<RepoIndex>,
    pub stats: AgentStats,
    /// Files with conflict markers from a peer merge the agent must resolve.
    pub pending_conflicts: Vec<String>,
    /// Peer whose merge is in progress: `(peer_name, peer_head, agent_pre_merge_head)`.
    pub pending_peer: Option<(String, String, String)>,
    /// Turns spent on resolving conflicts with finished teammates' work.
    pub conflict_turns: u32,
    /// Position in the task list; the lower rank owns contested regions.
    pub rank: usize,
    /// Latest snapshot commit of the worktree (region coherence).
    pub snapshot: Option<String>,
    /// Region notices waiting to be delivered.
    pub region_notes: Vec<String>,
    /// File-level or structural notices waiting to be delivered.
    pub file_notes: Vec<String>,
    /// What this agent's finished work adds (tables, routes, code), for
    /// teammates and `seamlock status` / Live Watch (`built::Built::lines`).
    pub built: Vec<String>,
    /// Every item announced so far (only new ones are announced again).
    pub built_items: BTreeSet<String>,
    built_all: crate::built::Built,
    /// Announcements of this agent's finished work, one per finish that added
    /// something, and the files that work changed.
    pub built_notes: Vec<String>,
    pub built_files: BTreeSet<String>,
    /// Teammates' announcements already given to this agent.
    pub told_built: BTreeSet<String>,
    /// Files currently modified or read by this agent.
    pub touched_files: BTreeSet<String>,
    /// Files currently modified or renamed in `agent`'s diff (`base..snap`).
    pub modified_files: BTreeSet<String>,
    /// Files currently deleted in `agent`'s diff (`base..snap`).
    pub deleted_files: BTreeSet<String>,
    /// Files currently newly created (`FileStatus::Added`) in `agent`'s diff (`base..snap`).
    pub added_files: BTreeSet<String>,
    /// Timestamp of earliest unpublished contract edit (for publish debounce).
    pub unpublished_since: Option<Instant>,
    /// The ticket's acceptance check (shell command), if any.
    pub check: Option<String>,
    /// Failures of the last acceptance check that sent the agent back.
    pub check_failures: Option<usize>,
    /// The last non-conforming verdict (contracts and their problems), for
    /// the lean progress rule.
    pub last_nonconforming: Option<String>,
    /// The last `duplicate_symbol`/`contended` block and how many times in a
    /// row it repeated on the same snapshot (the loop breaker in `stop`).
    pub last_contended: Option<(String, u32)>,
    /// The agent whose work took this one's over (`State::take_over`).
    pub taken_over_by: Option<String>,
    /// When the agent last finished (a run-wide sequence number): branches are
    /// integrated in this order with --lean (see `run::integration_order`).
    pub finish_seq: Option<u64>,
    /// Baseline outcome `(passed_alone, failing_ids)` of this agent's `check`
    /// recorded when it finishes, used to protect finished peers from regressions.
    pub check_baseline: Option<(bool, BTreeSet<String>)>,
    /// Times `peer_check_gate` sent this agent back for regressing a finished peer.
    pub peer_check_blocks: u32,
    /// `(base, snapshot, merged_revs.len())` of the last completed refresh so
    /// unchanged snapshots (e.g. read-only Bash calls) short-circuit in O(1).
    last_indexed: Option<(String, String, usize)>,
    /// All paths changed in `base..snapshot` (including non-code files), used
    /// for lossless disjoint-file pre-filtering in region and peer-check gates.
    pub(crate) diff_files_from_base: BTreeSet<String>,
}

impl AgentInfo {
    /// The tree's local path, where there is one.
    pub fn worktree(&self) -> Option<&Path> {
        self.workspace.local_path()
    }
}

struct Snapshot {
    files: BTreeMap<String, FileIndex>,
    index: RepoIndex,
}

fn build_snapshot(repo: &Repo, rev: &str) -> Result<Arc<Snapshot>> {
    let mut warnings = Vec::new();
    let files = index_revision(repo, rev, &mut warnings)?;
    let mut index = RepoIndex::new(files.values().cloned());
    index.set_ts_paths(seamlock_lang::load_tsconfig_paths(repo.root()));
    Ok(Arc::new(Snapshot { files, index }))
}

/// Maximum commits scanned per snapshot when building the ancestry-disjointness
/// index for `shared_history` and region pre-filtering; deeper histories fall
/// back transparently to `git merge-base`.
const MAX_COMMITS_SINCE_BASE: usize = 64;
const MAX_COMMITS_SINCE_BASE_CACHE: usize = 2048;

pub(crate) fn compute_commits_since_base(repo: &Repo, orig_base: &str, snap: &str) -> Option<Arc<BTreeSet<String>>> {
    if snap == orig_base {
        return Some(Arc::new(BTreeSet::new()));
    }
    if !repo.is_ancestor(orig_base, snap) {
        return None;
    }
    let range = format!("{orig_base}..{snap}");
    let limit = (MAX_COMMITS_SINCE_BASE + 1).to_string();
    let out = repo.git(&["rev-list", "--max-count", &limit, &range]).ok()?;
    let mut set = BTreeSet::new();
    for line in out.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if set.len() >= MAX_COMMITS_SINCE_BASE {
            return None;
        }
        set.insert(line.to_owned());
    }
    Some(Arc::new(set))
}

struct RefreshInputs {
    repo: Repo,
    wt: Arc<dyn Workspace>,
    /// A snapshot of the tree already in the repository (taken by the
    /// embedder); `None` takes one through the workspace.
    precomputed_snap: Option<String>,
    base: String,
    orig_base: String,
    merged_revs: BTreeMap<String, String>,
    cached: HashMap<String, Arc<Snapshot>>,
    all_contracts: bool,
    contracts: bool,
    regions: bool,
    overlap_warnings: bool,
    overlap_peers: Vec<(String, String)>,
    /// Peers' latest snapshots (and cached commit sets since `orig_base`),
    /// when `State::shared_history` is on.
    #[allow(clippy::type_complexity)]
    history_peers: Vec<(String, String, Option<Option<Arc<BTreeSet<String>>>>)>,
    /// Cached commit set since `orig_base` for `precomputed_snap`, if known.
    my_cached_commits: Option<Option<Arc<BTreeSet<String>>>>,
    /// The agent's last parse of the files it changed, for files that stop parsing mid-edit.
    previous_files: BTreeMap<String, Vec<seamlock_core::Symbol>>,
}

struct ComputedRefresh {
    base: String,
    snap_commit: String,
    fp: seamlock_core::BranchFootprint,
    index: RepoIndex,
    warnings: Vec<String>,
    file_statuses: Option<Vec<seamlock_git::ChangedFile>>,
    overlap_hits: Vec<(String, String)>,
    new_revisions: Vec<(String, Arc<Snapshot>)>,
    /// Newly computed `commits_since_base` entries to insert into `State`.
    new_commits_since_base: Vec<(String, Option<Arc<BTreeSet<String>>>)>,
    /// `(peer, merge-base snapshot)` for peers this tree shares git history
    /// with beyond the run's base (`State::shared_history`).
    shared_ancestry_snaps: Vec<(String, Arc<Snapshot>)>,
    /// Peers whose latest snapshot is already an ancestor of this tree.
    merged_ancestor_peers: Vec<String>,
}

/// Pure read-only git + AST indexing work for [`State::refresh_inner`] and
/// [`refresh_unlocked`]. Runs without holding `State`'s mutex.
fn compute_refresh(inputs: RefreshInputs) -> Result<ComputedRefresh> {
    let RefreshInputs {
        repo,
        wt,
        precomputed_snap,
        base,
        orig_base,
        merged_revs,
        mut cached,
        all_contracts,
        contracts,
        regions,
        overlap_warnings,
        overlap_peers,
        history_peers,
        my_cached_commits,
        previous_files,
    } = inputs;

    let snap_commit = match precomputed_snap {
        Some(s) => s,
        None => wt.snapshot(&repo)?,
    };
    let mut new_revisions: Vec<(String, Arc<Snapshot>)> = Vec::new();
    let mut get_snap = |rev: &str| -> Result<Arc<Snapshot>> {
        if let Some(s) = cached.get(rev) {
            return Ok(s.clone());
        }
        let s = build_snapshot(&repo, rev)?;
        cached.insert(rev.to_owned(), s.clone());
        new_revisions.push((rev.to_owned(), s.clone()));
        Ok(s)
    };

    let base_snap = get_snap(&base)?;
    let orig_snap = get_snap(&orig_base)?;
    let mut peer_snaps: Vec<Arc<Snapshot>> = Vec::new();
    for rev in merged_revs.values() {
        if let Ok(ps) = get_snap(rev) {
            peer_snaps.push(ps);
        }
    }

    let mut warnings = Vec::new();
    let (mut fp, index) = footprint_and_index_keeping(
        &repo,
        &base,
        &snap_commit,
        &base_snap.files,
        &base_snap.index,
        &previous_files,
        &mut warnings,
    )?;

    // Filter out symbol changes and use sites that came verbatim from a
    // merged peer (prevents phantom contract notices when multi-peer bases
    // could not be virtual-merged cleanly).
    if !peer_snaps.is_empty() {
        let mut filtered = Vec::with_capacity(fp.changes.len());
        for mut c in fp.changes {
            let cur = index.symbol(&c.symbol);
            let mut drop_change = false;
            for ps in &peer_snaps {
                match (cur, ps.index.symbol(&c.symbol)) {
                    (Some(as_), Some(ps_)) => {
                        if as_.contract.digest == ps_.contract.digest && as_.body == ps_.body {
                            drop_change = true;
                            break;
                        }
                        if as_.contract.digest == ps_.contract.digest
                            && matches!(c.kind, ChangeKind::Added | ChangeKind::ContractChanged)
                        {
                            c.kind = ChangeKind::BodyChanged;
                            c.before = Some(ps_.contract.clone());
                        }
                    }
                    (None, None) if c.kind == ChangeKind::Removed && orig_snap.index.symbol(&c.symbol).is_some() => {
                        drop_change = true;
                        break;
                    }
                    _ => {}
                }
            }
            if !drop_change {
                filtered.push(c);
            }
        }
        fp.changes = filtered;

        for sites in fp.uses.values_mut() {
            sites.retain(|u| {
                let t = u.text.trim();
                t.is_empty()
                    || !peer_snaps.iter().any(|ps| {
                        ps.files
                            .get(&u.path)
                            .is_some_and(|f| f.refs.iter().any(|r| r.text.trim() == t))
                    })
            });
        }
        fp.uses.retain(|_, v| !v.is_empty());
    }

    // Ablation A1 (`--all-contracts`): treat every body change as a
    // breaking contract modification (no contract vs. body separation).
    if all_contracts {
        for c in &mut fp.changes {
            if c.kind == ChangeKind::BodyChanged {
                c.kind = ChangeKind::ContractChanged;
                let body_hex = index.symbol(&c.symbol).map(|s| s.body.0.as_str()).unwrap_or("body");
                if let Some(after) = &mut c.after {
                    after.digest = Digest::of(&format!("{}:{body_hex}", after.digest.0));
                    after.signature = None;
                }
            }
        }
    }

    let file_statuses = if contracts || regions {
        repo.changed_files(&base, &snap_commit).ok()
    } else {
        None
    };

    let mut overlap_hits = Vec::new();
    if overlap_warnings {
        for (peer, psnap) in overlap_peers {
            for fc in crate::regions::conflicts(&repo, &snap_commit, &psnap) {
                overlap_hits.push((peer.clone(), fc.file));
            }
        }
    }

    // Compute commits reachable from `snap_commit` beyond `orig_base` once per
    // immutable snapshot so both `shared_history` and `regions` can prove
    // merge-base == `orig_base` in O(1) memory without O(N) git subprocesses.
    let mut new_commits_since_base: Vec<(String, Option<Arc<BTreeSet<String>>>)> = Vec::new();
    let my_commits = if regions || !history_peers.is_empty() {
        match my_cached_commits {
            Some(c) => c,
            None => {
                let c = compute_commits_since_base(&repo, &orig_base, &snap_commit);
                new_commits_since_base.push((snap_commit.clone(), c.clone()));
                c
            }
        }
    } else {
        None
    };

    // Shared history: commits this tree got from a peer outside the engine's
    // hand-offs (a `git pull` or `git merge` of the peer's branch).
    let mut shared_ancestry_snaps = Vec::new();
    let mut merged_ancestor_peers = Vec::new();
    if contracts {
        for (peer, psnap, peer_cached_commits) in history_peers {
            if psnap == orig_base {
                continue;
            }
            let peer_commits = match peer_cached_commits {
                Some(c) => c,
                None => {
                    let c = compute_commits_since_base(&repo, &orig_base, &psnap);
                    new_commits_since_base.push((psnap.clone(), c.clone()));
                    c
                }
            };
            // Proof: if C(snap) ∩ C(psnap) == ∅ where C(x) = rev-list(orig_base..x),
            // every common ancestor of snap and psnap is an ancestor of orig_base,
            // so neither `is_ancestor(psnap, snap)` (for psnap not in orig_base) nor
            // `mb != orig_base && !is_ancestor(mb, orig_base)` can hold.
            if let (Some(mc), Some(pc)) = (&my_commits, &peer_commits)
                && mc.is_disjoint(pc)
            {
                continue;
            }
            // One `merge-base` call answers both `is_ancestor(psnap, snap)` (`mb == psnap`)
            // and shared-ancestry snapshot lookup instead of 3-4 separate git calls.
            if let Ok(mb) = repo.merge_base(&snap_commit, &psnap) {
                let mb_outside_orig = mb != orig_base && !repo.is_ancestor(&mb, &orig_base);
                if mb == psnap && psnap != base && mb_outside_orig {
                    merged_ancestor_peers.push(peer.clone());
                }
                if mb != base
                    && mb_outside_orig
                    && let Ok(mb_snap) = get_snap(&mb)
                {
                    shared_ancestry_snaps.push((peer, mb_snap));
                }
            }
        }
    }

    Ok(ComputedRefresh {
        base,
        snap_commit,
        fp,
        index,
        warnings,
        file_statuses,
        overlap_hits,
        new_revisions,
        new_commits_since_base,
        shared_ancestry_snaps,
        merged_ancestor_peers,
    })
}

struct InflightGuard<'a> {
    shared: &'a Shared,
    rev: String,
    gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
}

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut st) = self.shared.lock() {
            st.revisions_inflight.remove(&self.rev);
        }
        let mut done = self.gate.0.lock().unwrap_or_else(|e| e.into_inner());
        *done = true;
        self.gate.1.notify_all();
    }
}

/// Single-flight `build_snapshot(repo, rev)` across all concurrent hook threads:
/// when N agents start simultaneously on the same base revision, one thread
/// indexes the repo once while the others wait on its condvar instead of
/// triggering an N-way AST indexing stampede.
fn get_or_build_revision_unlocked(shared: &Shared, rev: &str) -> Result<Arc<Snapshot>> {
    loop {
        let (wait_gate, build_task) = {
            let mut st = shared.lock().expect("state");
            if let Some(s) = st.revisions.get(rev) {
                return Ok(s.clone());
            }
            if let Some(g) = st.revisions_inflight.get(rev) {
                (Some(g.clone()), None)
            } else {
                let g = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
                st.revisions_inflight.insert(rev.to_owned(), g.clone());
                (None, Some((st.repo.clone(), g)))
            }
        };
        if let Some(gate) = wait_gate {
            let mut done = gate.0.lock().unwrap_or_else(|e| e.into_inner());
            while !*done {
                done = gate.1.wait(done).unwrap_or_else(|e| e.into_inner());
            }
            continue;
        }
        let (repo, gate) = build_task.expect("build task");
        let _guard = InflightGuard {
            shared,
            rev: rev.to_owned(),
            gate,
        };
        let snap = build_snapshot(&repo, rev)?;
        let mut st = shared.lock().expect("state");
        st.revisions.insert(rev.to_owned(), snap.clone());
        return Ok(snap);
    }
}

fn ensure_revision_unlocked(shared: &Shared, rev: &str) {
    let _ = get_or_build_revision_unlocked(shared, rev);
}

/// Lock-free refresh of `agent`'s tree. Returns `Ok(true)` when the tree or
/// base changed since the last refresh (and was re-indexed), or `Ok(false)` on
/// an unchanged snapshot (e.g. a read-only shell command), where only debounced
/// contract publishes are flushed.
pub(crate) fn refresh_unlocked(shared: &Shared, agent: &str, force_publish: bool) -> Result<bool> {
    let (wt, repo, prev_indexed, needed_revs) = {
        let st = shared.lock().expect("state");
        let a = st.agents.get(agent).context("unknown agent")?;
        let mut revs = Vec::new();
        for rev in std::iter::once(a.base.as_str())
            .chain(std::iter::once(st.base.as_str()))
            .chain(a.merged_revs.values().map(String::as_str))
        {
            if !st.revisions.contains_key(rev) && !revs.iter().any(|r| r == rev) {
                revs.push(rev.to_owned());
            }
        }
        (
            a.workspace.clone(),
            st.repo.clone(),
            (a.last_indexed.clone(), a.base.clone(), a.merged_revs.len()),
            revs,
        )
    };
    let snap_commit = wt.snapshot(&repo)?;
    if prev_indexed.0.as_ref() == Some(&(prev_indexed.1, snap_commit.clone(), prev_indexed.2)) {
        if force_publish {
            let mut st = shared.lock().expect("state");
            st.flush_publish(agent);
        }
        return Ok(false);
    }
    for rev in needed_revs {
        let _ = get_or_build_revision_unlocked(shared, &rev);
    }
    let mut inputs = {
        let st = shared.lock().expect("state");
        let mut inp = st.collect_refresh_inputs(agent)?;
        inp.my_cached_commits = st.commits_since_base_cache.get(&snap_commit).cloned();
        inp
    };
    inputs.precomputed_snap = Some(snap_commit);
    let computed = compute_refresh(inputs)?;
    let mut st = shared.lock().expect("state");
    st.apply_computed_refresh(agent, force_publish, computed);
    Ok(true)
}

pub struct State {
    pub repo: Repo,
    pub base: String,
    pub mode: Mode,
    pub dir: Directory,
    pub agents: BTreeMap<String, AgentInfo>,
    pub max_wait: Duration,
    /// Before finishing, merge finished peers whose work conflicts textually
    /// with the agent's, so the agent resolves the conflicts itself.
    pub peer_merge: bool,
    /// Contract layer (notices, contract finish gate, resumes). Off = peer merge
    /// only (ablation).
    pub contracts: bool,
    /// Region coherence: textual overlaps are detected after every edit and
    /// resolved by the yielding agent (see `regions`).
    pub regions: bool,
    /// Baseline B3: exclusive whole-file leases (first writer locks the file).
    pub file_leases: bool,
    /// Baseline B4: Clash/Grove passive textual overlap warnings (no ownership/gate).
    pub overlap_warnings: bool,
    /// Ablation A1: treat every body modification as a contract change.
    pub all_contracts: bool,
    /// Ablation A2 (`false` = `--no-notices`): suppress live PostToolUse notices.
    pub deliver_notices: bool,
    /// Ablation A4 (`false` = `--no-gate`): skip finish-gate blocking on Stop.
    pub enforce_gate: bool,
    /// Debounce window before publishing contract changes (default 0 = immediate).
    pub publish_debounce: Duration,
    /// Region notices already sent: (yielder, owner, file).
    /// `(yielder, owner, file)` pairs already alerted for a genuine region conflict.
    pub(crate) region_alerted: BTreeSet<(String, String, String)>,
    /// `(yielder, owner, file)` pairs whose overlap was verified auto-unionable
    /// (kept separate from `region_alerted` so `PreToolUse` never false-warns on them).
    pub(crate) region_unioned: BTreeSet<(String, String, String)>,
    /// Pairs (yielder, owner) with a region yielded at some point: the owner's
    /// finished work is handed over to the yielder.
    pub(crate) region_yields: BTreeSet<(String, String)>,
    /// Agents past the shared-lines step of the finish gate, whose finish is
    /// being made final (checks, commit). Whoever collides with one waits.
    pub(crate) passing: BTreeSet<String>,
    /// Changes whenever an agent starts passing or has finished.
    pub(crate) passing_gen: u64,
    /// Counter for `AgentInfo::finish_seq`.
    pub(crate) finishes: u64,
    /// Waits-for graph of the finish gate, across the contract and region
    /// layers: agent -> agents it is currently waiting for. A wait that would
    /// close a cycle is never entered (no cross-layer deadlock).
    pub(crate) waiting: BTreeMap<String, BTreeSet<String>>,
    /// Active whole-file exclusive leases (`file -> owner`) for Baseline B3.
    pub(crate) file_owners: BTreeMap<String, String>,
    /// Persistent file-deletion leases (`file -> deleter agent`).
    pub(crate) file_deleted_by: BTreeMap<String, String>,
    /// Persistent file-creation leases (`file -> first creator agent`).
    pub(crate) file_added_by: BTreeMap<String, String>,
    /// Passive overlap alerts already sent (`(agent, peer, file)`) for Baseline B4.
    pub(crate) overlap_alerted: BTreeSet<(String, String, String)>,
    /// Structural file alerts already sent (`(agent, peer, file)`).
    pub(crate) structural_alerted: BTreeSet<(String, String, String)>,
    /// PreToolUse warnings already delivered (`(agent, file, kind)`) so an agent
    /// is never repeatedly interrupted on the same file/hazard.
    pub(crate) pre_warned: BTreeSet<(String, String, String)>,
    /// Fails-together check at the finish gate: the test command, if enabled.
    pub together: Option<String>,
    /// Tier-2 diff-against-base native type check (`--type-check`) at the finish gate.
    pub type_check: bool,
    /// Lean gate (enforce mode): silent hand-offs when the merge breaks none
    /// of the agent's acceptance-check tests, and at most one check block.
    pub lean: bool,
    /// The caller drives the agents' turns and waits silently: a block that only means "wait for a teammate who is
    /// still working" gets no turn (it would have nothing to do), so it does not count toward MAX_GATE_BLOCKS either.
    /// OpenCode agents under `seamlock run`.
    pub silent_waits: bool,
    /// Tests each acceptance check already fails on the base commit (lean): failures an agent did not cause, so the
    /// gate does not send it back for them. Keyed by the check command; None when the output names no tests.
    base_failures: HashMap<String, Option<BTreeSet<String>>>,
    /// The check's output on the base commit, normalised (`check_fingerprint`).
    base_outputs: HashMap<String, String>,
    /// Never hold an agent at the finish gate while a peer it waits for is
    /// still working: it finishes with what it has, and whoever finishes later
    /// reconciles (the hand-off when they finish; `resume_due` reopens an
    /// agent only once its producer has finished and only if that breaks it).
    /// For agents that may take very long, where waiting would stall others.
    pub finish_without_waiting: bool,
    /// Agents may bring each other's commits in themselves (`git pull`,
    /// `git merge`): symbols and added files that reached a tree through
    /// shared git history, or that are identical to their definer's current
    /// version, are not reported as second definitions, and a peer whose
    /// snapshot is already in the tree counts as merged.
    pub shared_history: bool,
    /// A repair pass after integration reruns every ticket's check (as
    /// `seamlock run` does). When on (the default), a check that still fails
    /// after a silent hand-off is the agent's new reference and does not send
    /// it back; when off, the agent gets its turn at the finish gate.
    pub repair_after_integration: bool,
    /// Agents told once to adapt to a producer that was still running
    /// (`finish_without_waiting`).
    pub(crate) producer_nudged: BTreeSet<String>,
    /// Region reopen attempts already made: `(agent, producer, producer head)`.
    pub(crate) region_resume_tried: BTreeSet<(String, String, String)>,
    /// Ambient interactive mode: dynamically register unknown agent sessions
    /// from hook payloads (`cwd` / `file_path`) so standalone terminals & IDE
    /// agents coordinate without `seamlock run`.
    pub ambient: bool,
    /// Last hook timestamp for each dynamically registered ambient session (used for idle eviction).
    ambient_last_seen: BTreeMap<String, Instant>,
    /// Local agent-to-agent messages (`seamlock_say` / `seamlock say`).
    messages: Vec<PeerMessage>,
    next_msg_id: u64,
    /// Declared working intents per local agent (`seamlock_intent`).
    intents: BTreeMap<String, PeerIntent>,
    /// Last fails-together verdict per agent, keyed by (snapshot, peers).
    together_cache: HashMap<String, (String, crate::together::Verdict)>,
    revisions: HashMap<String, Arc<Snapshot>>,
    log: Option<std::fs::File>,
    started: Instant,
    /// Called with every logged event (`set_event_hook`).
    on_event: Option<Arc<dyn Fn(Value) + Send + Sync>>,
    /// Event counter + condvar signalled whenever an agent finishes, exits, or
    /// is removed so waiting finish-gate threads wake immediately without polling.
    pub(crate) gate_notify: Arc<(Mutex<u64>, std::sync::Condvar)>,
    /// Memoised pairwise `(me_sha, peer_sha)` region checks (immutable per commit SHA).
    pub(crate) region_pair_cache: HashMap<(String, String), crate::regions::RegionPairCheck>,
    /// Single-flight gates for concurrent `build_snapshot` calls on the same rev.
    revisions_inflight: HashMap<String, Arc<(Mutex<bool>, std::sync::Condvar)>>,
    /// Memoised `peers_only` failing test IDs keyed by `(peer, peers_only_sha, cmd)`.
    peer_only_check_cache: HashMap<(String, String, String), Vec<String>>,
    /// Memoised `rev-list(orig_base..snap)` commit sets per immutable snapshot SHA
    /// (`Some(set)` when `orig_base` is an ancestor and `<= 64` commits ahead; `None`
    /// otherwise), eliminating O(N) `merge-base`/`merge-tree` calls for disjoint peers.
    pub(crate) commits_since_base_cache: HashMap<String, Option<Arc<BTreeSet<String>>>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PeerMessage {
    pub id: u64,
    pub t_ms: i64,
    pub from: String,
    pub to: String,
    pub text: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PeerIntent {
    pub agent: String,
    pub summary: String,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub symbols: Vec<String>,
    pub updated_ms: i64,
}

/// What the finish gate would say for an agent right now, without changing
/// anything (`State::inspect_gate`).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GateInspection {
    pub agent: String,
    pub ok: bool,
    pub stale: Vec<StaleDetail>,
    pub contended: Vec<ContendedDetail>,
    pub duplicates: Vec<DuplicateDetail>,
    pub region_conflicts: Vec<RegionOverlapDetail>,
    pub pending_conflicts: Vec<String>,
    pub available_handoffs: Vec<String>,
    pub summary: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StaleDetail {
    pub symbol: String,
    pub version: u64,
    pub by: Option<String>,
    pub producer_status: Option<String>,
    pub producer_merged: bool,
    pub after: Option<String>,
    pub problems: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ContendedDetail {
    pub symbol: String,
    pub owner: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DuplicateDetail {
    pub symbol: String,
    pub owner: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RegionOverlapDetail {
    pub peer: String,
    pub peer_status: String,
    pub owner: String,
    pub files: Vec<String>,
    pub auto_unionable: bool,
}

pub type Shared = Arc<Mutex<State>>;

/// The engine's switches (see the fields of [`State`] of the same names), set
/// together with [`State::apply`]. `Default` is what `State::new` sets.
#[derive(Clone, Debug)]
pub struct StateOptions {
    pub peer_merge: bool,
    pub contracts: bool,
    pub regions: bool,
    pub file_leases: bool,
    pub overlap_warnings: bool,
    pub all_contracts: bool,
    pub deliver_notices: bool,
    pub enforce_gate: bool,
    pub publish_debounce: Duration,
    pub together: Option<String>,
    pub type_check: bool,
    pub lean: bool,
    pub silent_waits: bool,
    pub finish_without_waiting: bool,
    pub shared_history: bool,
    pub repair_after_integration: bool,
}

impl Default for StateOptions {
    fn default() -> Self {
        StateOptions {
            peer_merge: false,
            contracts: true,
            regions: false,
            file_leases: false,
            overlap_warnings: false,
            all_contracts: false,
            deliver_notices: true,
            enforce_gate: true,
            publish_debounce: Duration::ZERO,
            together: None,
            type_check: false,
            lean: false,
            silent_waits: false,
            finish_without_waiting: false,
            shared_history: false,
            repair_after_integration: true,
        }
    }
}

impl State {
    pub fn new(repo: Repo, base: String, mode: Mode, log_path: Option<&Path>, max_wait: Duration) -> Result<Self> {
        let log = match log_path {
            Some(p) => Some(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)
                    .with_context(|| format!("opening {}", p.display()))?,
            ),
            None => None,
        };
        Ok(State {
            repo,
            base,
            mode,
            dir: Directory::new(),
            agents: BTreeMap::new(),
            max_wait,
            silent_waits: false,
            base_failures: HashMap::new(),
            base_outputs: HashMap::new(),
            peer_merge: false,
            contracts: true,
            regions: false,
            file_leases: false,
            overlap_warnings: false,
            all_contracts: false,
            deliver_notices: true,
            enforce_gate: true,
            publish_debounce: Duration::ZERO,
            region_alerted: BTreeSet::new(),
            region_unioned: BTreeSet::new(),
            region_yields: BTreeSet::new(),
            passing: BTreeSet::new(),
            passing_gen: 0,
            finishes: 0,
            waiting: BTreeMap::new(),
            file_owners: BTreeMap::new(),
            file_deleted_by: BTreeMap::new(),
            file_added_by: BTreeMap::new(),
            overlap_alerted: BTreeSet::new(),
            structural_alerted: BTreeSet::new(),
            pre_warned: BTreeSet::new(),
            together: None,
            type_check: false,
            lean: false,
            ambient: false,
            finish_without_waiting: false,
            shared_history: false,
            repair_after_integration: true,
            producer_nudged: BTreeSet::new(),
            region_resume_tried: BTreeSet::new(),
            ambient_last_seen: BTreeMap::new(),
            messages: Vec::new(),
            next_msg_id: 0,
            intents: BTreeMap::new(),
            together_cache: HashMap::new(),
            revisions: HashMap::new(),
            log,
            started: Instant::now(),
            on_event: None,
            gate_notify: Arc::new((Mutex::new(0), std::sync::Condvar::new())),
            region_pair_cache: HashMap::new(),
            revisions_inflight: HashMap::new(),
            peer_only_check_cache: HashMap::new(),
            commits_since_base_cache: HashMap::new(),
        })
    }

    /// Current generation counter of finish-gate wakeup events.
    pub(crate) fn gate_gen(&self) -> u64 {
        *self.gate_notify.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Wake every thread currently waiting at the finish gate (e.g. when an
    /// agent finishes, exits, is taken over, or disconnects).
    pub fn notify_gate_waiters(&self) {
        let mut g = self.gate_notify.0.lock().unwrap_or_else(|e| e.into_inner());
        *g = g.wrapping_add(1);
        self.gate_notify.1.notify_all();
    }

    /// Call `hook` with every event the engine logs (the same JSON as a line
    /// of the event log), for a program that embeds the engine.
    pub fn set_event_hook(&mut self, hook: Arc<dyn Fn(Value) + Send + Sync>) {
        self.on_event = Some(hook);
    }

    /// Replace the contract directory (one saved earlier by the embedder).
    pub fn restore_directory(&mut self, dir: Directory) {
        self.dir = dir;
    }

    /// The session to resume `agent` in (`resume_due` resumes only agents
    /// that have one). Hooks set it from their input; a caller that starts
    /// the agent itself sets it here.
    pub fn set_session(&mut self, agent: &str, session_id: Option<String>) {
        if let Some(a) = self.agents.get_mut(agent) {
            a.session_id = session_id.filter(|s| !s.is_empty());
        }
    }

    /// Mark `agent` finished without touching its tree: an agent whose
    /// session the caller ends itself (assigns its finish order, releases its
    /// leases, logs `finished`).
    pub fn mark_finished_without_commit(&mut self, agent: &str) {
        self.finishes += 1;
        let seq = self.finishes;
        if let Some(a) = self.agents.get_mut(agent) {
            a.status = Status::Finished;
            a.finish_seq = Some(seq);
        }
        self.dir.release(&AgentId::new(agent));
        let merged = self
            .agents
            .get(agent)
            .map(|a| a.merged_producers.clone())
            .unwrap_or_default();
        self.log(
            "finished",
            json!({ "agent": agent, "interactive": true, "seq": seq, "merged": merged }),
        );
        self.notify_gate_waiters();
    }

    /// Restore an agent's finish order and the peers merged into it, as the
    /// `finished` event logged them (when the engine's state is rebuilt from
    /// its log). The integration order follows them.
    pub fn restore_progress(&mut self, agent: &str, finish_seq: Option<u64>, merged: &[String]) {
        if let Some(a) = self.agents.get_mut(agent) {
            a.finish_seq = finish_seq;
            a.merged_producers.extend(merged.iter().cloned());
        }
        if let Some(s) = finish_seq {
            self.finishes = self.finishes.max(s);
        }
    }

    /// Refresh an agent from a snapshot commit of its tree that is already in
    /// `self.repo` (no call to its workspace), then run region detection if
    /// enabled.
    pub fn refresh_from_snapshot(&mut self, agent: &str, snap_commit: &str, force_publish: bool) -> Result<()> {
        let mut inputs = self.collect_refresh_inputs(agent)?;
        inputs.precomputed_snap = Some(snap_commit.to_owned());
        let computed = compute_refresh(inputs)?;
        self.apply_computed_refresh(agent, force_publish, computed);
        if self.regions && self.mode == Mode::Enforce {
            crate::regions::after_edit(self, agent);
        }
        Ok(())
    }

    /// Record read interest for a relative path and optional line range.
    pub fn observe_read_path(&mut self, agent: &str, rel_path: &str, offset: u32, limit: u32) {
        let Some(a) = self.agents.get(agent) else { return };
        let base = a.base.clone();
        let symbols = match &a.index {
            Some(ix) => ix.symbols_in_lines(rel_path, offset.max(1), offset.max(1).saturating_add(limit)),
            None => match self.revisions.get(&base) {
                Some(s) => s
                    .index
                    .symbols_in_lines(rel_path, offset.max(1), offset.max(1).saturating_add(limit)),
                None => match self.revision(&base) {
                    Ok(s) => s
                        .index
                        .symbols_in_lines(rel_path, offset.max(1), offset.max(1).saturating_add(limit)),
                    Err(_) => vec![],
                },
            },
        };
        if let Some(a) = self.agents.get_mut(agent) {
            a.touched_files.insert(rel_path.to_owned());
        }
        if symbols.is_empty() || !self.contracts {
            return;
        }
        let n = symbols.len();
        let notices = self.dir.observe_reads(&AgentId::new(agent), symbols);
        self.log("read", json!({ "agent": agent, "path": rel_path, "symbols": n }));
        self.route(notices);
    }

    /// Take all pending notices (contract, region and file-layer) for an
    /// agent, as text, for an embedder that delivers them itself.
    pub fn drain_notices(&mut self, agent: &str) -> Vec<String> {
        let mut parts = Vec::new();
        if self.contracts
            && let Some(t) = self.render_outbox(agent)
        {
            parts.push(t);
        }
        if self.regions
            && let Some(a) = self.agents.get_mut(agent)
        {
            parts.append(&mut a.region_notes);
        }
        if let Some(a) = self.agents.get_mut(agent)
            && !a.file_notes.is_empty()
        {
            let notes = std::mem::take(&mut a.file_notes);
            a.stats.notices_delivered += notes.len() as u32;
            parts.extend(notes);
        }
        parts
    }

    /// What the finish gate would say for `agent` now, without holding it or
    /// changing its tree.
    pub fn inspect_gate(&mut self, agent: &str) -> GateInspection {
        let id = AgentId::new(agent);
        let mut out = GateInspection {
            agent: agent.to_owned(),
            ok: true,
            ..Default::default()
        };
        let Some(a_snap) = self.agents.get(agent).and_then(|a| a.snapshot.clone()) else {
            out.summary = "no edits recorded yet".into();
            return out;
        };
        if let Some(a) = self.agents.get(agent) {
            out.pending_conflicts = a.pending_conflicts.clone();
        }
        let gate = self.dir.finish_gate(&id);
        for b in gate.blockers {
            match b {
                seamlock_core::Blocker::Stale { symbol, version } => {
                    let by = self.dir.published_by(&symbol).map(|x| x.0.clone());
                    let producer_status = by
                        .as_deref()
                        .and_then(|p| self.agents.get(p))
                        .map(|p| format!("{:?}", p.status).to_lowercase());
                    let producer_merged = by
                        .as_deref()
                        .is_none_or(|p| self.agents.get(agent).is_some_and(|a| a.merged_producers.contains(p)));
                    let problems = self.conformance(agent, &symbol);
                    let after = self
                        .dir
                        .published_contract(&symbol)
                        .and_then(|c| c.map(|x| x.display.clone()));
                    if !problems.is_empty() || !producer_merged {
                        if let Some(p) = &by
                            && !producer_merged
                            && self.agents.get(p).is_some_and(|x| x.status.done())
                            && !out.available_handoffs.contains(p)
                        {
                            out.available_handoffs.push(p.clone());
                        }
                        out.stale.push(StaleDetail {
                            symbol: symbol.0,
                            version,
                            by,
                            producer_status,
                            producer_merged,
                            after,
                            problems,
                        });
                    }
                }
                seamlock_core::Blocker::Contended { symbol, owner } => {
                    let is_dup = self.dir.defined_by(&symbol).is_some_and(|d| d.0 != agent);
                    if is_dup {
                        out.duplicates.push(DuplicateDetail {
                            symbol: symbol.0,
                            owner: owner.map(|o| o.0).unwrap_or_else(|| "?".into()),
                        });
                    } else {
                        out.contended.push(ContendedDetail {
                            symbol: symbol.0,
                            owner: owner.map(|o| o.0),
                        });
                    }
                }
            }
        }
        // Check region overlaps against every peer's latest snapshot.
        let peers: Vec<(String, String, Status, usize)> = self
            .agents
            .values()
            .filter(|p| p.name != agent)
            .filter_map(|p| p.snapshot.clone().map(|s| (p.name.clone(), s, p.status, p.rank)))
            .collect();
        let my_rank = self.agents.get(agent).map(|a| a.rank).unwrap_or(usize::MAX);
        let my_done = self.agents.get(agent).is_some_and(|a| a.status.done());
        for (peer, psnap, pstatus, prank) in peers {
            if self.repo.is_ancestor(&psnap, &a_snap) || self.repo.is_ancestor(&a_snap, &psnap) {
                continue;
            }
            let fc = crate::regions::conflicts(&self.repo, &a_snap, &psnap);
            if fc.is_empty() {
                continue;
            }
            let union_ok = fc.iter().all(crate::regions::insert_only)
                && self
                    .repo
                    .virtual_merge_union(&a_snap, &psnap, &crate::regions::verify_union)
                    .ok()
                    .flatten()
                    .is_some();
            let peer_owns = match (pstatus.done(), my_done) {
                (true, false) => true,
                (false, true) => false,
                _ => prank < my_rank,
            };
            let owner = if peer_owns { peer.clone() } else { agent.to_owned() };
            if !union_ok && pstatus.done() && !out.available_handoffs.contains(&peer) {
                out.available_handoffs.push(peer.clone());
            }
            out.region_conflicts.push(RegionOverlapDetail {
                peer,
                peer_status: format!("{pstatus:?}").to_lowercase(),
                owner,
                files: fc.into_iter().map(|c| c.file).collect(),
                auto_unionable: union_ok,
            });
        }

        let blocking_regions = out
            .region_conflicts
            .iter()
            .filter(|r| !r.auto_unionable && r.owner != agent)
            .count();
        let blocking_stale = out.stale.iter().filter(|s| !s.problems.is_empty()).count();
        out.ok = blocking_stale == 0
            && out.contended.is_empty()
            && out.duplicates.is_empty()
            && blocking_regions == 0
            && out.pending_conflicts.is_empty();

        if out.ok {
            if !out.stale.is_empty() {
                out.summary = format!(
                    "call sites conform; {} finished producer(s) ready for hand-off ({})",
                    out.available_handoffs.len(),
                    out.available_handoffs.join(", ")
                );
            } else if !out.region_conflicts.is_empty() {
                out.summary = "clean (overlaps are AST-verified auto-unionable insertions or owned by you)".into();
            } else {
                out.summary = "clean: no contract breaks, duplicate definitions, or blocking overlaps".into();
            }
        } else {
            let mut bits = Vec::new();
            if blocking_stale > 0 {
                bits.push(format!("{blocking_stale} breaking contract dependency(s)"));
            }
            if !out.contended.is_empty() {
                bits.push(format!("{} contended contract lease(s)", out.contended.len()));
            }
            if !out.duplicates.is_empty() {
                bits.push(format!("{} duplicate symbol(s)", out.duplicates.len()));
            }
            if blocking_regions > 0 {
                bits.push(format!("{blocking_regions} blocking region overlap(s)"));
            }
            if !out.pending_conflicts.is_empty() {
                bits.push(format!("{} unresolved conflict file(s)", out.pending_conflicts.len()));
            }
            out.summary = format!("blocked: {}", bits.join(", "));
        }
        out
    }

    /// The live coherence state (directory, agents, waits, region overlaps)
    /// as JSON.
    pub fn snapshot_graph(&self) -> Value {
        let dir_val = serde_json::to_value(&self.dir).unwrap_or(Value::Null);
        let agents: Vec<Value> = self
            .agents
            .values()
            .map(|a| {
                let id = AgentId::new(&a.name);
                json!({
                    "name": a.name,
                    "status": a.status,
                    "rank": a.rank,
                    "branch": a.branch,
                    "snapshot": a.snapshot,
                    "task": self.dir.task_of(&id),
                    "touched_files": a.touched_files,
                    "merged_producers": a.merged_producers,
                    "pending_conflicts": a.pending_conflicts,
                    "stale_symbols": self.dir.stale_symbols(&id),
                    "stats": a.stats,
                    "finish_seq": a.finish_seq,
                })
            })
            .collect();
        // Pairwise region overlaps across live snapshots.
        let names: Vec<String> = self.agents.keys().cloned().collect();
        let mut region_overlaps = Vec::new();
        for i in 0..names.len() {
            let Some(sa) = self.agents[&names[i]].snapshot.as_deref() else {
                continue;
            };
            for j in (i + 1)..names.len() {
                let Some(sb) = self.agents[&names[j]].snapshot.as_deref() else {
                    continue;
                };
                if sa == sb || self.repo.is_ancestor(sa, sb) || self.repo.is_ancestor(sb, sa) {
                    continue;
                }
                let fc = crate::regions::conflicts(&self.repo, sa, sb);
                if fc.is_empty() {
                    continue;
                }
                let union_ok = fc.iter().all(crate::regions::insert_only)
                    && self
                        .repo
                        .virtual_merge_union(sa, sb, &crate::regions::verify_union)
                        .ok()
                        .flatten()
                        .is_some();
                let a_info = &self.agents[&names[i]];
                let b_info = &self.agents[&names[j]];
                let a_owns = match (a_info.status.done(), b_info.status.done()) {
                    (true, false) => true,
                    (false, true) => false,
                    _ => a_info.rank < b_info.rank,
                };
                region_overlaps.push(json!({
                    "owner": if a_owns { &names[i] } else { &names[j] },
                    "yielder": if a_owns { &names[j] } else { &names[i] },
                    "files": fc.iter().map(|c| &c.file).collect::<Vec<_>>(),
                    "auto_unionable": union_ok,
                }));
            }
        }
        json!({
            "base": self.base,
            "mode": self.mode,
            "regions_enabled": self.regions,
            "directory": dir_val,
            "agents": agents,
            "waiting": self.waiting,
            "region_yields": self.region_yields,
            "region_overlaps": region_overlaps,
        })
    }

    /// Set every switch of `opts`.
    pub fn apply(&mut self, opts: &StateOptions) {
        self.peer_merge = opts.peer_merge;
        self.contracts = opts.contracts;
        self.regions = opts.regions;
        self.file_leases = opts.file_leases;
        self.overlap_warnings = opts.overlap_warnings;
        self.all_contracts = opts.all_contracts;
        self.deliver_notices = opts.deliver_notices;
        self.enforce_gate = opts.enforce_gate;
        self.publish_debounce = opts.publish_debounce;
        self.together = opts.together.clone();
        self.type_check = opts.type_check;
        self.lean = opts.lean;
        self.silent_waits = opts.silent_waits;
        self.finish_without_waiting = opts.finish_without_waiting;
        self.shared_history = opts.shared_history;
        self.repair_after_integration = opts.repair_after_integration;
    }

    /// Hand `from_agent`'s unfinished work and leases to `to_agent`: releases
    /// its symbol and file leases, marks it `Exited` with `taken_over_by`, and
    /// returns `(rev, check, touched_files)`: the commit to merge into
    /// `to_agent`'s tree (its latest snapshot, else its branch), its check and
    /// the files it touched.
    pub fn take_over(&mut self, from_agent: &str, to_agent: &str) -> Result<(String, Option<String>, Vec<String>)> {
        if from_agent == to_agent {
            anyhow::bail!("an agent cannot take over its own work");
        }
        if !self.agents.contains_key(to_agent) {
            anyhow::bail!("unknown agent `{to_agent}`");
        }
        let (rev, check, touched_files) = {
            let from = self
                .agents
                .get(from_agent)
                .with_context(|| format!("unknown agent `{from_agent}`"))?;
            let rev = from
                .snapshot
                .clone()
                .or_else(|| self.repo.rev_parse(&format!("refs/heads/{}", from.branch)).ok())
                .unwrap_or_else(|| self.base.clone());
            let touched: Vec<String> = from.touched_files.iter().cloned().collect();
            (rev, from.check.clone(), touched)
        };
        let _ = self
            .dir
            .observe_footprint(&AgentId::new(from_agent), &[], BTreeMap::new());
        self.file_owners.retain(|_, owner| owner != from_agent);
        self.file_deleted_by.retain(|_, owner| owner != from_agent);
        self.file_added_by.retain(|_, owner| owner != from_agent);
        if let Some(from) = self.agents.get_mut(from_agent) {
            from.status = Status::Exited;
            from.taken_over_by = Some(to_agent.to_owned());
        }
        self.log(
            "takeover",
            json!({ "from": from_agent, "to": to_agent, "rev": rev, "files": touched_files }),
        );
        self.notify_gate_waiters();
        Ok((rev, check, touched_files))
    }

    pub fn add_agent(&mut self, name: &str, worktree: PathBuf, branch: String, task: &str) {
        self.add_agent_with(name, Arc::new(LocalWorktree(worktree)), branch, task, None);
    }

    /// The agent's task changed (an embedder that learns it after adding the
    /// agent, e.g. a person's next task): its summary and the names it
    /// specifies, which decide who owns a name two agents define.
    pub fn set_task(&mut self, agent: &str, task: &str) {
        let id = AgentId::new(agent);
        self.dir.register_agent(&id, Some(first_line(task, 120)));
        self.dir.set_task_spec(&id, task);
    }

    /// Add an agent whose tree is any [`Workspace`], with its acceptance check.
    pub fn add_agent_with(
        &mut self,
        name: &str,
        workspace: Arc<dyn Workspace>,
        branch: String,
        task: &str,
        check: Option<String>,
    ) {
        let rank = self.agents.len();
        self.dir
            .register_agent(&AgentId::new(name), Some(first_line(task, 120)));
        self.dir.set_task_spec(&AgentId::new(name), task);
        self.agents.insert(
            name.to_owned(),
            AgentInfo {
                name: name.to_owned(),
                workspace,
                branch,
                base: self.base.clone(),
                status: Status::Running,
                session_id: None,
                outbox: Vec::new(),
                merged_producers: BTreeSet::new(),
                merged_revs: BTreeMap::new(),
                index: None,
                stats: AgentStats::default(),
                pending_conflicts: Vec::new(),
                pending_peer: None,
                conflict_turns: 0,
                rank,
                snapshot: None,
                region_notes: Vec::new(),
                file_notes: Vec::new(),
                built: Vec::new(),
                built_items: BTreeSet::new(),
                built_all: Default::default(),
                built_notes: Vec::new(),
                built_files: BTreeSet::new(),
                told_built: BTreeSet::new(),
                touched_files: BTreeSet::new(),
                modified_files: BTreeSet::new(),
                deleted_files: BTreeSet::new(),
                added_files: BTreeSet::new(),
                unpublished_since: None,
                check,
                check_failures: None,
                check_baseline: None,
                last_nonconforming: None,
                last_contended: None,
                finish_seq: None,
                peer_check_blocks: 0,
                taken_over_by: None,
                last_indexed: None,
                diff_files_from_base: BTreeSet::new(),
            },
        );
    }

    /// Advance an agent's diff baseline after merging `peer_head` into its
    /// worktree. Uses Seamlock's verified insertion-union virtual merge so
    /// multi-peer bases compose cleanly, and never overwrites a multi-peer
    /// `current_base` with `peer_head` alone (which previously forgot earlier
    /// merged peers and triggered phantom contract notices).
    pub fn advance_base(&self, current_base: &str, peer_head: &str) -> String {
        if self.repo.is_ancestor(peer_head, current_base) {
            return current_base.to_owned();
        }
        if self.repo.is_ancestor(current_base, peer_head) {
            return peer_head.to_owned();
        }
        if let Ok(Some(m)) = self
            .repo
            .virtual_merge_union(current_base, peer_head, &crate::regions::verify_union)
        {
            return m;
        }
        if current_base == self.base {
            peer_head.to_owned()
        } else {
            current_base.to_owned()
        }
    }

    /// Whether `agent` may wait for `target` in the finish gate. Waits that
    /// would close a cycle are resolved by rank: the wait toward the lower rank
    /// (CoAgent's order, which is also the region owner) is kept, and the
    /// lower-ranked agent stops waiting for a higher-ranked one that waits for
    /// it. Every cycle has an edge toward a higher rank, so none survives.
    pub(crate) fn may_wait(&self, agent: &str, target: &str) -> bool {
        let rank = |a: &str| self.agents.get(a).map(|x| x.rank).unwrap_or(usize::MAX);
        !(rank(target) > rank(agent) && self.waits_for(target, agent))
    }

    /// Of two agents that changed the same places, the first one ready goes
    /// first and the other combines both changes once, when it finishes (lean):
    /// nobody waits for a slow teammate, and nobody is asked to take lines out.
    /// Otherwise the lower rank owns the places and the other waits for it.
    pub(crate) fn first_ready_goes_first(&self) -> bool {
        self.lean && !self.finish_without_waiting
    }

    /// Whether `agent`, ready to finish, lets `peer`, which changed the same
    /// places, finish before it: `peer` is finishing right now, or it is
    /// resolving a conflict and has spent more turns on them (as many, if
    /// somebody waits for its work). Without this, the agent that changes what
    /// everybody else changes is overtaken again and again, one turn each time.
    pub(crate) fn lets_go_first(&self, agent: &str, peer: &str) -> bool {
        if self.passing.contains(peer) {
            return true;
        }
        let (Some(me), Some(p)) = (self.agents.get(agent), self.agents.get(peer)) else {
            return false;
        };
        let wanted = self.waiting.iter().any(|(w, on)| w != agent && on.contains(peer));
        p.pending_peer.is_some()
            && !self.waiting.contains_key(peer)
            && (p.conflict_turns > me.conflict_turns || wanted && p.conflict_turns == me.conflict_turns)
    }

    /// Whether `from` is (transitively) waiting for `to` in the finish gate.
    pub(crate) fn waits_for(&self, from: &str, to: &str) -> bool {
        let mut seen = BTreeSet::new();
        let mut stack = vec![from.to_owned()];
        while let Some(a) = stack.pop() {
            if a == to {
                return true;
            }
            if seen.insert(a.clone())
                && let Some(next) = self.waiting.get(&a)
            {
                stack.extend(next.iter().cloned());
            }
        }
        false
    }

    pub fn log(&mut self, event: &str, data: Value) {
        if self.log.is_none() && self.on_event.is_none() {
            return;
        }
        let t = (self.started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;
        let line = json!({ "t": t, "ms": now_millis(), "event": event, "data": data });
        if let Some(f) = self.log.as_mut() {
            let _ = writeln!(f, "{line}");
        }
        if let Some(cb) = &self.on_event {
            cb(line);
        }
    }

    fn revision(&mut self, rev: &str) -> Result<Arc<Snapshot>> {
        if let Some(s) = self.revisions.get(rev) {
            return Ok(s.clone());
        }
        let snap = build_snapshot(&self.repo, rev)?;
        self.revisions.insert(rev.to_owned(), snap.clone());
        Ok(snap)
    }

    /// Flush any debounced contract publications for `agent`.
    pub fn flush_publish(&mut self, agent: &str) {
        let id = AgentId::new(agent);
        let notices = self.dir.publish_all(&id);
        if let Some(a) = self.agents.get_mut(agent) {
            a.unpublished_since = None;
        }
        self.route(notices);
    }

    /// Recompute an agent's footprint from its worktree, filter out changes
    /// inherited verbatim from merged peers, run the protocol, and route
    /// resulting notices.
    pub fn refresh(&mut self, agent: &str) -> Result<()> {
        self.refresh_inner(agent, false)
    }

    fn collect_refresh_inputs(&self, agent: &str) -> Result<RefreshInputs> {
        let a = self.agents.get(agent).context("unknown agent")?;
        let mut cached = HashMap::new();
        for rev in std::iter::once(a.base.as_str())
            .chain(std::iter::once(self.base.as_str()))
            .chain(a.merged_revs.values().map(String::as_str))
        {
            if let Some(s) = self.revisions.get(rev) {
                cached.insert(rev.to_owned(), s.clone());
            }
        }
        let overlap_peers = if self.overlap_warnings {
            self.agents
                .values()
                .filter(|p| p.name != agent)
                .filter_map(|p| p.snapshot.clone().map(|s| (p.name.clone(), s)))
                .collect()
        } else {
            Vec::new()
        };
        let history_peers = if self.shared_history {
            self.agents
                .values()
                .filter(|p| p.name != agent)
                .filter_map(|p| {
                    p.snapshot.clone().map(|s| {
                        let cached_commits = self.commits_since_base_cache.get(&s).cloned();
                        (p.name.clone(), s, cached_commits)
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        let previous_files = a
            .index
            .as_ref()
            .map(|ix| {
                a.modified_files
                    .iter()
                    .chain(&a.added_files)
                    .filter_map(|p| ix.file(p).map(|f| (p.clone(), f.symbols.clone())))
                    .collect()
            })
            .unwrap_or_default();
        Ok(RefreshInputs {
            repo: self.repo.clone(),
            wt: a.workspace.clone(),
            precomputed_snap: None,
            base: a.base.clone(),
            orig_base: self.base.clone(),
            merged_revs: a.merged_revs.clone(),
            cached,
            all_contracts: self.all_contracts,
            contracts: self.contracts,
            regions: self.regions,
            overlap_warnings: self.overlap_warnings,
            overlap_peers,
            history_peers,
            my_cached_commits: None,
            previous_files,
        })
    }

    /// `shared_history`: drop from `fp` the changes that are not this agent's
    /// own new definitions: symbols it shares with their peer owner through
    /// git history, and new symbols identical (contract and body) to their
    /// definer's current version, which reached this tree through a hand-off.
    /// Identical definitions cannot conflict when merged, so nothing real is
    /// hidden; a copy this agent changed differs and is still reported.
    fn drop_shared_history(
        &mut self,
        agent: &str,
        fp: &mut seamlock_core::BranchFootprint,
        index: &RepoIndex,
        shared_ancestry_snaps: &[(String, Arc<Snapshot>)],
        merged_ancestor_peers: Vec<String>,
    ) {
        if let Some(a) = self.agents.get_mut(agent) {
            a.merged_producers.extend(merged_ancestor_peers);
        }
        if !self.contracts {
            return;
        }
        if !shared_ancestry_snaps.is_empty() {
            let mut filtered = Vec::with_capacity(fp.changes.len());
            for mut ch in std::mem::take(&mut fp.changes) {
                let peer_owner = self
                    .dir
                    .defined_by(&ch.symbol)
                    .or_else(|| self.dir.owner(&ch.symbol))
                    .filter(|o| o.0 != agent)
                    .map(|o| o.0.clone());
                let mut drop_change = false;
                if let Some(owner) = peer_owner {
                    let cur = index.symbol(&ch.symbol);
                    for (peer, mb_snap) in shared_ancestry_snaps {
                        if *peer != owner {
                            continue;
                        }
                        if let (Some(as_), Some(ms_)) = (cur, mb_snap.index.symbol(&ch.symbol)) {
                            if as_.contract.digest == ms_.contract.digest && as_.body == ms_.body {
                                drop_change = true;
                                break;
                            }
                            if as_.contract.digest == ms_.contract.digest
                                && matches!(ch.kind, ChangeKind::Added | ChangeKind::ContractChanged)
                            {
                                ch.kind = ChangeKind::BodyChanged;
                                ch.before = Some(ms_.contract.clone());
                            }
                        }
                    }
                }
                if !drop_change {
                    filtered.push(ch);
                }
            }
            fp.changes = filtered;
        }
        fp.changes.retain(|ch| {
            if !matches!(ch.kind, ChangeKind::Added) {
                return true;
            }
            let Some(owner) = self.dir.defined_by(&ch.symbol).filter(|o| o.0 != agent) else {
                return true;
            };
            let theirs = self
                .agents
                .get(&owner.0)
                .and_then(|a| a.index.as_ref())
                .and_then(|ix| ix.symbol(&ch.symbol));
            !matches!(
                (index.symbol(&ch.symbol), theirs),
                (Some(m), Some(t)) if m.contract.digest == t.contract.digest && m.body == t.body
            )
        });
    }

    fn apply_computed_refresh(&mut self, agent: &str, force_publish: bool, c: ComputedRefresh) {
        for (rev, snap) in c.new_revisions {
            self.revisions.entry(rev).or_insert(snap);
        }
        if self.commits_since_base_cache.len() + c.new_commits_since_base.len() > MAX_COMMITS_SINCE_BASE_CACHE {
            self.commits_since_base_cache.clear();
        }
        for (rev, commits) in c.new_commits_since_base {
            self.commits_since_base_cache.entry(rev).or_insert(commits);
        }
        if self.agents.get(agent).is_none_or(|a| a.base != c.base) {
            return;
        }
        let ComputedRefresh {
            base,
            snap_commit,
            mut fp,
            index,
            warnings,
            file_statuses,
            overlap_hits,
            shared_ancestry_snaps,
            merged_ancestor_peers,
            ..
        } = c;

        if self.shared_history {
            self.drop_shared_history(agent, &mut fp, &index, &shared_ancestry_snaps, merged_ancestor_peers);
        }

        let id = AgentId::new(agent);
        let mut notices = Vec::new();
        if self.contracts {
            // After a peer's finished work is merged into this worktree, its
            // symbols appear in this agent's footprint too. They are the peer's
            // definitions, not duplicates, so do not warn about them.
            let mut absorbed = self.merged_closure(agent);
            absorbed.extend(
                self.agents
                    .keys()
                    .filter(|other| self.same_workspace(agent, other))
                    .cloned(),
            );
            notices.extend(
                self.dir
                    .observe_footprint(&id, &fp.changes, fp.uses.clone())
                    .into_iter()
                    .filter(|n| {
                        !matches!(&n.kind, NoticeKind::DuplicateSymbol { owner, .. }
                            if n.to == id && absorbed.contains(&owner.0))
                            && !matches!(&n.kind, NoticeKind::BehavioralAdvisory { by, reverse: true, .. }
                            if n.to == id && absorbed.contains(&by.0))
                    }),
            );
            // A contract change this agent published and has since undone (its
            // code is back at the base contract) is withdrawn.
            for sym in self.dir.published_changes_by(&id) {
                if !fp.changes.iter().any(|ch| ch.symbol == sym && ch.is_contract_change()) {
                    let current = index.symbol(&sym).map(|x| &x.contract);
                    notices.extend(self.dir.withdraw(&id, &sym, current));
                }
            }
            let has_contract_edit = fp.changes.iter().any(|ch| ch.is_contract_change());
            if self.publish_debounce.is_zero() || force_publish {
                notices.extend(self.dir.publish_all(&id));
                if let Some(a) = self.agents.get_mut(agent) {
                    a.unpublished_since = None;
                }
            } else if has_contract_edit {
                let should_flush = self
                    .agents
                    .get(agent)
                    .and_then(|a| a.unpublished_since)
                    .is_some_and(|t| t.elapsed() >= self.publish_debounce);
                if should_flush {
                    notices.extend(self.dir.publish_all(&id));
                    if let Some(a) = self.agents.get_mut(agent) {
                        a.unpublished_since = None;
                    }
                } else if let Some(a) = self.agents.get_mut(agent)
                    && a.unpublished_since.is_none()
                {
                    a.unpublished_since = Some(Instant::now());
                }
            }
        }

        let summary: Vec<Value> = fp
            .changes
            .iter()
            .map(|ch| {
                json!({
                    "symbol": ch.symbol,
                    "kind": match &ch.kind {
                        ChangeKind::ContractChanged => if ch.is_breaking() { "contract_breaking" } else { "contract_compatible" },
                        ChangeKind::BodyChanged => "body",
                        ChangeKind::Added => "added",
                        ChangeKind::Removed => "removed",
                        ChangeKind::Renamed { .. } => "renamed",
                    }
                })
            })
            .collect();
        self.log(
            "footprint",
            json!({ "agent": agent, "changes": summary, "uses": fp.uses.len(), "warnings": warnings }),
        );
        if let Some(a) = self.agents.get_mut(agent) {
            a.index = Some(index);
            a.stats.footprint_refreshes += 1;
            a.last_indexed = Some((base.clone(), snap_commit.clone(), a.merged_revs.len()));
            a.snapshot = Some(snap_commit);
            a.touched_files.extend(fp.changed_files.iter().cloned());
            a.diff_files_from_base = match file_statuses.as_deref() {
                Some(statuses) => statuses
                    .iter()
                    .filter(|cf| !is_os_metadata(&cf.path))
                    .map(|cf| cf.path.clone())
                    .collect(),
                None => fp.changed_files.clone(),
            };
        }
        self.check_file_layers(
            agent,
            &fp.changed_files,
            file_statuses.as_deref(),
            &overlap_hits,
            &shared_ancestry_snaps,
        );
        self.route(notices);
    }

    fn refresh_inner(&mut self, agent: &str, force_publish: bool) -> Result<()> {
        let inputs = self.collect_refresh_inputs(agent)?;
        let computed = compute_refresh(inputs)?;
        self.apply_computed_refresh(agent, force_publish, computed);
        Ok(())
    }

    /// Peers whose finished work `agent` has merged, directly or through a
    /// peer that had merged them first.
    fn merged_closure(&self, agent: &str) -> BTreeSet<String> {
        let mut seen = BTreeSet::new();
        let mut stack: Vec<String> = self
            .agents
            .get(agent)
            .map(|a| a.merged_producers.iter().cloned().collect())
            .unwrap_or_default();
        while let Some(p) = stack.pop() {
            if p != agent
                && seen.insert(p.clone())
                && let Some(x) = self.agents.get(&p)
            {
                stack.extend(x.merged_producers.iter().cloned());
            }
        }
        seen
    }

    /// Whether `agent` already has `peer`'s work as of `peer_head`: merged it,
    /// and not from an older version (a peer keeps working after a merge, so
    /// its later commits must be merged again).
    pub(crate) fn has_latest(&self, agent: &str, peer: &str, peer_head: &str) -> bool {
        let Some(a) = self.agents.get(agent) else { return false };
        if !a.merged_producers.contains(peer) {
            return false;
        }
        match a.merged_revs.get(peer) {
            Some(m) => m == peer_head || self.repo.is_ancestor(peer_head, m),
            None => true,
        }
    }

    fn have_merged(&self, a: &str, b: &str) -> bool {
        self.agents.get(a).is_some_and(|x| x.merged_producers.contains(b))
            || self.agents.get(b).is_some_and(|x| x.merged_producers.contains(a))
            || self.same_workspace(a, b)
    }

    /// Two sessions working in the same directory (e.g. two interactive
    /// sessions on the same checkout) edit the very same files: one's files and
    /// symbols are the other's, never a separate copy that could conflict.
    fn same_workspace(&self, a: &str, b: &str) -> bool {
        a != b
            && matches!((self.agents.get(a), self.agents.get(b)),
                (Some(x), Some(y)) if same_tree(&x.workspace, &y.workspace))
    }

    /// Structural file-existence leases (modify/delete & add/add across code
    /// and non-code files), Baseline B3 (`--file-leases`), and Baseline B4
    /// (`--overlap-warnings`).
    fn check_file_layers(
        &mut self,
        agent: &str,
        changed_files: &BTreeSet<String>,
        file_statuses: Option<&[seamlock_git::ChangedFile]>,
        overlap_hits: &[(String, String)],
        shared_ancestry_snaps: &[(String, Arc<Snapshot>)],
    ) {
        // 1. Baseline B3: Exclusive whole-file leases.
        if self.file_leases {
            for f in changed_files {
                match self.file_owners.get(f).cloned() {
                    None => {
                        self.file_owners.insert(f.clone(), agent.to_owned());
                    }
                    Some(owner) if owner == agent => {}
                    Some(owner) => {
                        if self
                            .structural_alerted
                            .insert((agent.to_owned(), owner.clone(), f.clone()))
                            && let Some(a) = self.agents.get_mut(agent)
                        {
                            a.file_notes.push(format!(
                                "[seamlock] file lease held: `{f}` is currently locked by agent `{owner}`. \
                                 Leave `{f}` untouched until `{owner}` finishes, or Seamlock will hold you at the finish gate."
                            ));
                        }
                    }
                }
            }
        }

        // 2. Baseline B4: Clash/Grove passive textual overlap warnings.
        if self.overlap_warnings {
            for (peer, file) in overlap_hits {
                if self
                    .overlap_alerted
                    .insert((agent.to_owned(), peer.clone(), file.clone()))
                    && let Some(a) = self.agents.get_mut(agent)
                {
                    a.file_notes.push(format!(
                        "[seamlock] overlap warning: your changes in `{file}` overlap textually with agent `{peer}`."
                    ));
                }
            }
        }

        // 3. First-class file-existence leases (modify/delete & add/add across all files).
        if self.contracts
            && let Some(statuses) = file_statuses
        {
            let mut cur_deleted = BTreeSet::new();
            let mut cur_added = BTreeSet::new();
            let mut cur_modified = BTreeSet::new();
            for cf in statuses.iter().filter(|cf| !is_os_metadata(&cf.path)) {
                match cf.status {
                    FileStatus::Deleted => {
                        cur_deleted.insert(cf.path.clone());
                    }
                    FileStatus::Added => {
                        // A file the agent got from the peer that added it,
                        // through shared git history, is not its own addition.
                        let inherited = self.file_added_by.get(&cf.path).is_some_and(|owner| {
                            owner != agent
                                && shared_ancestry_snaps
                                    .iter()
                                    .any(|(peer, mb_snap)| peer == owner && mb_snap.files.contains_key(&cf.path))
                        });
                        if !inherited {
                            cur_added.insert(cf.path.clone());
                        }
                    }
                    FileStatus::Modified => {
                        cur_modified.insert(cf.path.clone());
                    }
                }
            }
            if let Some(a) = self.agents.get_mut(agent) {
                a.deleted_files = cur_deleted.clone();
                a.added_files = cur_added.clone();
                a.modified_files = cur_modified.clone();
            }

            // Release deletion leases if `agent` restored a previously deleted file.
            let released_deletes: Vec<String> = self
                .file_deleted_by
                .iter()
                .filter(|(p, owner)| owner.as_str() == agent && !cur_deleted.contains(*p))
                .map(|(p, _)| p.clone())
                .collect();
            for p in released_deletes {
                self.file_deleted_by.remove(&p);
                if let Some(next_owner) = self
                    .agents
                    .values()
                    .filter(|a| a.name != agent && a.deleted_files.contains(&p))
                    .min_by_key(|a| a.rank)
                    .map(|a| a.name.clone())
                {
                    self.file_deleted_by.insert(p.clone(), next_owner);
                }
                self.structural_alerted
                    .retain(|(a, b, f)| !(f == &p && (a == agent || b == agent)));
            }

            // Release creation leases if `agent` removed or renamed its newly created file.
            let released_adds: Vec<String> = self
                .file_added_by
                .iter()
                .filter(|(p, owner)| owner.as_str() == agent && !cur_added.contains(*p))
                .map(|(p, _)| p.clone())
                .collect();
            for p in released_adds {
                self.file_added_by.remove(&p);
                if let Some(next_owner) = self
                    .agents
                    .values()
                    .filter(|a| a.name != agent && a.added_files.contains(&p))
                    .min_by_key(|a| a.rank)
                    .map(|a| a.name.clone())
                {
                    self.file_added_by.insert(p.clone(), next_owner);
                }
                self.structural_alerted
                    .retain(|(a, b, f)| !(f == &p && (a == agent || b == agent)));
            }

            // Claim deletion leases & emit modify/delete (or read/delete) notices.
            for path in &cur_deleted {
                self.file_deleted_by
                    .entry(path.clone())
                    .or_insert_with(|| agent.to_owned());
                let peers: Vec<(String, bool)> = self
                    .agents
                    .values()
                    .filter(|p| {
                        p.name != agent
                            && !self.have_merged(agent, &p.name)
                            && (p.modified_files.contains(path) || p.touched_files.contains(path))
                    })
                    .map(|p| (p.name.clone(), p.modified_files.contains(path)))
                    .collect();
                for (peer, peer_modified) in peers {
                    if self
                        .structural_alerted
                        .insert((peer.clone(), agent.to_owned(), path.clone()))
                        && let Some(p) = self.agents.get_mut(&peer)
                    {
                        p.file_notes.push(format!(
                            "[seamlock] file-existence conflict: agent `{agent}` deleted `{path}` while you read or modified it."
                        ));
                    }
                    if peer_modified
                        && self
                            .structural_alerted
                            .insert((agent.to_owned(), peer.clone(), path.clone()))
                    {
                        self.log(
                            "file_existence_conflict",
                            json!({ "kind": "modify_delete", "agent": agent, "peer": peer, "path": path }),
                        );
                        if let Some(a) = self.agents.get_mut(agent) {
                            a.file_notes.push(format!(
                                "[seamlock] file-existence conflict: you deleted `{path}`, which agent `{peer}` has modified. \
                                 Coordinate or restore `{path}`, or Seamlock will hold conflicting modify/delete changes at the finish gate."
                            ));
                        }
                    }
                }
            }

            // Detect edits to files already deleted by another agent.
            for path in &cur_modified {
                if let Some(deleter) = self.file_deleted_by.get(path).cloned()
                    && deleter != agent
                    && !self.have_merged(agent, &deleter)
                    && self
                        .agents
                        .get(&deleter)
                        .is_some_and(|d| d.deleted_files.contains(path))
                {
                    if self
                        .structural_alerted
                        .insert((agent.to_owned(), deleter.clone(), path.clone()))
                    {
                        self.log(
                            "file_existence_conflict",
                            json!({ "kind": "modify_delete", "agent": agent, "peer": deleter, "path": path }),
                        );
                        if let Some(a) = self.agents.get_mut(agent) {
                            a.file_notes.push(format!(
                                "[seamlock] file-existence conflict: `{path}` was deleted by agent `{deleter}`. \
                                 Avoid modifying a deleted file; Seamlock will hold conflicting modify/delete changes at the finish gate."
                            ));
                        }
                    }
                    if self
                        .structural_alerted
                        .insert((deleter.clone(), agent.to_owned(), path.clone()))
                        && let Some(d) = self.agents.get_mut(&deleter)
                    {
                        d.file_notes.push(format!(
                            "[seamlock] file-existence conflict: agent `{agent}` modified `{path}`, which you deleted."
                        ));
                    }
                }
            }

            // Claim first-creator file-existence leases across both code and non-code files.
            for path in &cur_added {
                match self.file_added_by.get(path).cloned() {
                    None => {
                        self.file_added_by.insert(path.clone(), agent.to_owned());
                    }
                    Some(owner) if owner == agent => {}
                    Some(owner) if !self.have_merged(agent, &owner) => {
                        if self
                            .structural_alerted
                            .insert((agent.to_owned(), owner.clone(), path.clone()))
                        {
                            self.log(
                                "file_existence_conflict",
                                json!({ "kind": "add_add", "agent": agent, "peer": owner, "path": path }),
                            );
                            if let Some(a) = self.agents.get_mut(agent) {
                                a.file_notes.push(format!(
                                    "[seamlock] file-existence conflict: `{path}` was already created by agent `{owner}`. \
                                     Rename your new file to a distinct path, or wait for `{owner}` to finish so Seamlock can integrate it cleanly."
                                ));
                            }
                        }
                    }
                    Some(_) => {}
                }
            }
        }
    }

    /// Evaluate first-class file-existence leases (modify/delete and add/add)
    /// for `agent` at the finish gate.
    fn file_existence_gate(&self, agent: &str) -> FileExistenceGate {
        if !self.contracts {
            return FileExistenceGate::Clear;
        }
        let Some(me) = self.agents.get(agent) else {
            return FileExistenceGate::Clear;
        };
        let mut wait_owners: BTreeSet<String> = BTreeSet::new();
        let mut running_items: Vec<String> = Vec::new();
        let mut block_items: Vec<String> = Vec::new();
        let mut has_mod_del = false;
        let mut has_add_add = false;

        // 1a. `agent` modified a file that a peer deleted.
        for path in &me.modified_files {
            if let Some(deleter) = self.file_deleted_by.get(path)
                && deleter != agent
                && !self.have_merged(agent, deleter)
                && let Some(peer) = self.agents.get(deleter)
                && peer.deleted_files.contains(path)
            {
                let peer_owns = peer.status.done() || peer.rank < me.rank;
                if peer_owns {
                    has_mod_del = true;
                    if !peer.status.done() {
                        wait_owners.insert(deleter.clone());
                        running_items.push(format!(
                            "`{path}` was deleted by running agent `{deleter}` while you modified it"
                        ));
                    } else if !(self.regions || self.peer_merge) {
                        block_items.push(format!(
                            "`{path}` was deleted by finished agent `{deleter}` while you modified it \
                             (drop your edits to `{path}` or move your code to an active file)"
                        ));
                    }
                }
            }
        }

        // 1b. `agent` deleted a file that a peer modified.
        for path in &me.deleted_files {
            for peer in self.agents.values() {
                if peer.name == agent || self.have_merged(agent, &peer.name) || !peer.modified_files.contains(path) {
                    continue;
                }
                let peer_owns = peer.status.done() || peer.rank < me.rank;
                if peer_owns {
                    has_mod_del = true;
                    if !peer.status.done() {
                        wait_owners.insert(peer.name.clone());
                        running_items.push(format!(
                            "`{path}` was modified by running agent `{}` while you deleted it",
                            peer.name
                        ));
                    } else if !(self.regions || self.peer_merge) {
                        block_items.push(format!(
                            "`{path}` was modified by finished agent `{}` while you deleted it \
                             (restore `{path}` so their changes are not lost)",
                            peer.name
                        ));
                    }
                }
            }
        }

        // 2. `agent` created a new file whose creation lease belongs to an earlier creator.
        for path in &me.added_files {
            if let Some(owner) = self.file_added_by.get(path)
                && owner != agent
                && !self.have_merged(agent, owner)
                && let Some(peer) = self.agents.get(owner)
                && peer.added_files.contains(path)
            {
                has_add_add = true;
                if !peer.status.done() {
                    wait_owners.insert(owner.clone());
                    running_items.push(format!("`{path}` was already created by running agent `{owner}`"));
                } else if !(self.regions || self.peer_merge) {
                    block_items.push(format!(
                        "`{path}` was already created by finished agent `{owner}` \
                         (rename your new file to a distinct path to avoid an add/add conflict)"
                    ));
                }
            }
        }

        if !wait_owners.is_empty() {
            let reason = format!(
                "[seamlock] file-existence conflict: {} — wait for the owner to finish, or rename/restore the file so \
                 integration does not conflict.",
                running_items.join("; ")
            );
            return FileExistenceGate::Wait {
                owners: wait_owners.into_iter().collect(),
                reason,
            };
        }
        if !block_items.is_empty() {
            let kind = match (has_mod_del, has_add_add) {
                (true, true) => "file_existence_conflict",
                (true, false) => "modify_delete",
                (false, true) => "add_add",
                (false, false) => "file_existence_conflict",
            };
            let reason = format!(
                "[seamlock] file-existence conflict: {}. Resolve this before finishing.",
                block_items.join("; ")
            );
            return FileExistenceGate::Block { kind, reason };
        }
        FileExistenceGate::Clear
    }

    fn route(&mut self, notices: Vec<Notice>) {
        for n in notices {
            // Sessions in the same directory edit the same files: what one
            // changes is already in the other's files, and neither can be told
            // apart from the other. Notices between them are never about the
            // recipient's own work.
            if self.same_workspace(&n.to.0, &n.source().0) {
                continue;
            }
            // Never deliver notices into an already-finished or stopped agent's dead inbox.
            if self.agents.get(&n.to.0).is_some_and(|a| a.status.done()) {
                continue;
            }
            // Compatible (non-breaking) contract notices require no action from callers;
            // delivering them only invalidates the recipient's prompt cache and adds reasoning tokens.
            // (A change that was undone is the exception: the recipient was told of a breaking one.)
            let undone = matches!(&n.kind, NoticeKind::ContractChanged { reasons, .. }
                if reasons.iter().any(|r| r == seamlock_core::coherence::CHANGE_UNDONE));
            if !undone
                && matches!(
                    n.kind,
                    NoticeKind::ContractChanged { breaking: false, .. } | NoticeKind::HeadsUp { breaking: false, .. }
                )
            {
                continue;
            }
            self.log(
                "notice",
                json!({ "to": n.to, "symbol": n.symbol, "kind": notice_kind(&n), "sites": n.sites.len() }),
            );
            if let Some(a) = self.agents.get_mut(&n.to.0) {
                a.outbox.push(n);
            }
        }
    }

    fn observe_read(&mut self, agent: &str, input: &Value) {
        let Some(path) = input.pointer("/tool_input/file_path").and_then(Value::as_str) else {
            return;
        };
        let Some(a) = self.agents.get(agent) else { return };
        let Some(rel) = a.workspace.relative(Path::new(path)) else {
            return;
        };
        let base = a.base.clone();
        let has_index = a.index.is_some();
        let offset = input
            .pointer("/tool_input/offset")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .max(1) as u32;
        let limit = input
            .pointer("/tool_input/limit")
            .and_then(Value::as_u64)
            .unwrap_or(100_000) as u32;
        if !has_index && !self.revisions.contains_key(&base) {
            let _ = self.revision(&base);
        }
        let symbols = match self.agents.get(agent).and_then(|a| a.index.as_ref()) {
            Some(ix) => ix.symbols_in_lines(&rel, offset, offset.saturating_add(limit)),
            None => match self.revisions.get(&base) {
                Some(s) => s.index.symbols_in_lines(&rel, offset, offset.saturating_add(limit)),
                None => vec![],
            },
        };
        if let Some(a) = self.agents.get_mut(agent) {
            a.touched_files.insert(rel.clone());
        }
        if symbols.is_empty() || !self.contracts {
            return;
        }
        let n = symbols.len();
        let notices = self.dir.observe_reads(&AgentId::new(agent), symbols);
        self.log("read", json!({ "agent": agent, "path": rel, "symbols": n }));
        self.route(notices);
    }

    fn observe_grep(&mut self, agent: &str, input: &Value) {
        if !self.contracts {
            return;
        }
        let pattern = input
            .pointer("/tool_input/pattern")
            .and_then(Value::as_str)
            .unwrap_or("");
        let path_opt = input
            .pointer("/tool_input/file_path")
            .or_else(|| input.pointer("/tool_input/path"))
            .and_then(Value::as_str);
        let Some(a) = self.agents.get(agent) else { return };
        let rel_filter = path_opt.and_then(|p| a.workspace.relative(Path::new(p)));
        let base = a.base.clone();
        let has_index = a.index.is_some();

        // Extract a meaningful identifier token from the grep pattern (>= 3 chars).
        let ident: Option<String> = pattern
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .filter(|tok| tok.len() >= 3 && tok.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_'))
            .max_by_key(|tok| tok.len())
            .map(str::to_owned);

        if !has_index && !self.revisions.contains_key(&base) {
            let _ = self.revision(&base);
        }
        let ix_opt = self
            .agents
            .get(agent)
            .and_then(|a| a.index.as_ref())
            .or_else(|| self.revisions.get(&base).map(|s| &s.index));
        let Some(ix) = ix_opt else { return };

        let mut matched: Vec<SymbolId> = Vec::new();
        for s in ix.symbols() {
            if let Some(ref rel) = rel_filter
                && !rel.is_empty()
                && s.path != *rel
                && !s.path.starts_with(&format!("{rel}/"))
            {
                continue;
            }
            if let Some(ref tok) = ident {
                if s.id.name().contains(tok.as_str()) {
                    matched.push(s.id.clone());
                }
            } else if rel_filter.as_deref() == Some(s.path.as_str()) {
                matched.push(s.id.clone());
            }
        }
        if matched.is_empty() || matched.len() > 32 {
            return;
        }
        let n = matched.len();
        let notices = self.dir.observe_reads(&AgentId::new(agent), matched);
        self.log("grep", json!({ "agent": agent, "pattern": pattern, "symbols": n }));
        self.route(notices);
    }

    /// Use sites of `symbol` that `agent` itself introduced (excluding
    /// pre-existing lines already present in `agent`'s diff base).
    fn own_uses(&self, agent: &str, symbol: &SymbolId) -> Vec<seamlock_core::UseSite> {
        let id = AgentId::new(agent);
        let mut uses = self.dir.uses_of(&id, symbol);
        if uses.is_empty() {
            return vec![];
        }
        // Only call sites the agent wrote are its obligation. A use whose text
        // is already in the agent's base is pre-existing code: adapting it is
        // the job of the agent that changed the definition (as in any
        // refactoring), and blocking a bystander on it cannot make progress.
        let base = self.agents[agent].base.clone();
        let paths: Vec<String> = uses
            .iter()
            .map(|u| u.path.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if let Ok(files) = self.repo.read_files(&base, &paths) {
            uses.retain(|u| {
                let t = u.text.trim();
                t.is_empty() || !files.get(&u.path).is_some_and(|f| f.contains(t))
            });
        }
        uses
    }

    /// Problems of the agent's call sites of `symbol` against its latest
    /// published contract (empty = conforms).
    fn conformance(&self, agent: &str, symbol: &SymbolId) -> Vec<String> {
        let uses = self.own_uses(agent, symbol);
        if uses.is_empty() {
            return vec![];
        }
        let Some(published) = self.dir.published_contract(symbol) else {
            return vec![];
        };
        let Some(contract) = published else {
            return uses
                .iter()
                .map(|u| format!("{}:{}  {}  -> `{}` was removed", u.path, u.line, u.text, symbol))
                .collect();
        };
        let Some(sig) = &contract.signature else {
            return vec![];
        };
        let a = &self.agents[agent];
        let def = a.index.as_ref().and_then(|ix| ix.symbol(symbol));
        // Plain JavaScript checks no arity (missing arguments are `undefined`,
        // extra ones ignored): only a removed symbol breaks its callers there.
        if def.is_some_and(|s| crate::mrp::is_plain_javascript(&s.path)) {
            return vec![];
        }
        let kind = def.map(|s| s.kind);
        let is_static = sig.decorators.iter().any(|d| d.contains("staticmethod"));
        let bound = kind == Some(SymbolKind::Method) && !is_static;
        let mut out = Vec::new();
        for u in &uses {
            if let Some(call) = &u.call {
                for p in check_call(sig, call, bound) {
                    out.push(format!("{}:{}  {}  -> {p}", u.path, u.line, u.text));
                }
            }
        }
        out
    }

    /// Acknowledge every stale symbol whose call sites now conform. Returns the
    /// remaining problems per symbol.
    fn auto_ack(&mut self, agent: &str) -> BTreeMap<SymbolId, Vec<String>> {
        let id = AgentId::new(agent);
        let mut remaining = BTreeMap::new();
        for s in self.dir.stale_symbols(&id) {
            // The producer already merged this agent's work, so its contract is
            // built on ours: adapting is the producer's job, not ours. (Resuming
            // the agent here would make it diverge from what the producer merged.)
            let subsumed = self
                .dir
                .published_by(&s)
                .and_then(|p| self.agents.get(&p.0))
                .is_some_and(|p| p.merged_producers.contains(agent));
            if subsumed {
                self.dir.acknowledge(&id, &s);
                self.log("ack", json!({ "agent": agent, "symbol": s, "subsumed": true }));
                continue;
            }
            // A read-only bystander (subscribed via Read/Grep, never wrote a
            // new use of `s`) already received the live notice and has zero
            // call sites to verify against the producer's branch: acknowledge
            // immediately instead of stalling the finish gate for the producer.
            if self.own_uses(agent, &s).is_empty() {
                self.dir.acknowledge(&id, &s);
                self.log("ack", json!({ "agent": agent, "symbol": s, "read_only": true }));
                continue;
            }
            let problems = self.conformance(agent, &s);
            let producer_merged = self
                .dir
                .published_by(&s)
                .map(|p| self.agents[agent].merged_producers.contains(&p.0))
                .unwrap_or(true);
            if problems.is_empty() && producer_merged {
                self.dir.acknowledge(&id, &s);
                self.log("ack", json!({ "agent": agent, "symbol": s }));
            } else {
                remaining.insert(s, problems);
            }
        }
        remaining
    }

    fn take_outbox(&mut self, agent: &str) -> Vec<Notice> {
        self.agents
            .get_mut(agent)
            .map(|a| std::mem::take(&mut a.outbox))
            .unwrap_or_default()
    }

    /// Text injected after a tool result.
    fn render_outbox(&mut self, agent: &str) -> Option<String> {
        let notices = self.take_outbox(agent);
        if notices.is_empty() {
            return None;
        }
        if let Some(a) = self.agents.get_mut(agent) {
            a.stats.notices_delivered += notices.len() as u32;
        }
        Some(render_notices(&notices, !self.ambient))
    }

    pub fn needs_resume(&mut self, agent: &str) -> Option<String> {
        // Finish without waiting: lines this agent yielded to a teammate that has
        // finished since are due (the finish gate brings their version in).
        if self.finish_without_waiting && self.regions {
            let due: Vec<String> = self
                .region_yields
                .iter()
                .filter(|(y, _)| y == agent)
                .map(|(_, o)| o.clone())
                .filter(|o| {
                    let head = self
                        .agents
                        .get(o)
                        .and_then(|a| self.repo.rev_parse(&a.branch).ok())
                        .unwrap_or_default();
                    !self.region_resume_tried.contains(&(agent.to_owned(), o.clone(), head))
                })
                .filter(|o| {
                    // Due only if neither side has the other's work yet (an
                    // owner that finished later already reconciled ours).
                    self.agents
                        .get(o)
                        .is_some_and(|a| a.status == Status::Finished && !a.merged_producers.contains(agent))
                        && !self.agents.get(agent).is_some_and(|a| a.merged_producers.contains(o))
                })
                .collect();
            if !due.is_empty() {
                for o in &due {
                    let head = self
                        .agents
                        .get(o)
                        .and_then(|a| self.repo.rev_parse(&a.branch).ok())
                        .unwrap_or_default();
                    self.region_resume_tried.insert((agent.to_owned(), o.clone(), head));
                }
                return Some(format!(
                    "[seamlock] {} finished the lines you both changed. Seamlock merged their version into your \
                     worktree: put your feature's change on top of it where it is missing, run your check, then finish.",
                    due.iter().map(|o| format!("`{o}`")).collect::<Vec<_>>().join(", ")
                ));
            }
        }
        if !self.contracts || !self.enforce_gate {
            return None;
        }
        let mut remaining = self.auto_ack(agent);
        // A finished agent whose own call sites already satisfy the published
        // contract has nothing to do: integration merges both sides.
        let id = AgentId::new(agent);
        let satisfied: Vec<SymbolId> = remaining
            .iter()
            .filter(|(_, problems)| problems.is_empty())
            .map(|(s, _)| s.clone())
            .collect();
        for s in satisfied {
            self.dir.acknowledge(&id, &s);
            self.log("ack", json!({ "agent": agent, "symbol": s, "finished": true }));
            remaining.remove(&s);
        }
        if remaining.is_empty() {
            let _ = self.take_outbox(agent);
            return None;
        }
        // Finish without waiting: a finished agent is reopened for a teammate's
        // contract change only once that teammate has finished, so it adapts
        // to the final contract, once (not to a contract still moving, which
        // also left the merge of the final code waiting for another finish).
        if self.finish_without_waiting
            && remaining.keys().all(|s| {
                self.dir
                    .published_by(s)
                    .and_then(|p| self.agents.get(&p.0))
                    .is_some_and(|p| p.status == Status::Running)
            })
        {
            return None;
        }
        let mut msg = String::from(
            "[seamlock] After you finished, another agent changed a contract that your code depends on. \
             Seamlock will merge that change into your worktree when you finish this turn and check your call sites. \
             Review your work against the change below, update your code and tests if needed, run the test suite, then finish.\n",
        );
        if let Some(t) = self.render_outbox(agent) {
            msg.push_str(&t);
        }
        Some(msg)
    }
}

/// Handle one hook or IPC event. Returns (stdout, exit_code) for the caller.
/// Another agent whose branch `cmd` pulls into `agent`'s worktree (`git merge`, `cherry-pick`, `rebase`, `pull`,
/// `checkout` of a peer's branch), if any. Seamlock's branches are `seamlock/<run>/<agent>`; an agent's own name never
/// counts.
pub fn merged_peer_branch(st: &State, agent: &str, cmd: &str) -> Option<String> {
    let verbs = ["merge", "cherry-pick", "rebase", "pull", "checkout", "switch", "reset"];
    for part in cmd.split(['&', ';', '|', '\n']) {
        let words: Vec<&str> = part.split_whitespace().collect();
        let Some(g) = words.iter().position(|w| *w == "git") else {
            continue;
        };
        if !words
            .get(g + 1..)
            .is_some_and(|rest| rest.iter().any(|w| verbs.contains(w)))
        {
            continue;
        }
        for w in &words[g + 1..] {
            let w = w.trim_matches(|c| c == '\'' || c == '"');
            if let Some(rest) = w
                .strip_prefix("seamlock/")
                .or_else(|| w.split_once("/seamlock/").map(|(_, r)| r))
                && let Some(name) = rest.rsplit('/').next()
                && name != agent
                && st.agents.contains_key(name)
            {
                return Some(name.to_owned());
            }
        }
    }
    None
}

/// Detect when an agent inspects sibling worktrees (`../<peer>`), Seamlock run
/// logs (`events.jsonl`, `agents/`), or builds manual trial merges (`mergetest`)
/// instead of staying in its own worktree.
pub fn snooped_outside_worktree(st: &State, agent: &str, cmd: &str) -> Option<&'static str> {
    if cmd.contains("events.jsonl") || cmd.contains("/agents/") || cmd.contains("../agents") {
        return Some("peer/run logs");
    }
    if cmd.contains("mergetest") {
        return Some("manual trial merge");
    }
    for peer in st.agents.keys() {
        if peer == agent {
            continue;
        }
        let sib = format!("../{peer}");
        if cmd.contains(&sib) {
            return Some("sibling worktree");
        }
    }
    None
}

/// Ambient sessions with no hook activity for this long are automatically evicted
/// from daemon status and Live Watch (handles force-killed terminals or crashed sessions).
const AMBIENT_IDLE_TTL: Duration = Duration::from_secs(15 * 60);

fn remove_ambient_agent(st: &mut State, agent: &str, reason: Option<&str>) {
    if st.agents.remove(agent).is_none() {
        st.ambient_last_seen.remove(agent);
        return;
    }
    st.ambient_last_seen.remove(agent);
    st.dir.release(&AgentId::new(agent));
    st.waiting.remove(agent);
    st.region_alerted.retain(|(y, o, _)| y != agent && o != agent);
    st.region_unioned.retain(|(y, o, _)| y != agent && o != agent);
    st.region_yields.retain(|(y, o)| y != agent && o != agent);
    st.file_owners.retain(|_, owner| owner != agent);
    st.file_added_by.retain(|_, owner| owner != agent);
    st.file_deleted_by.retain(|_, owner| owner != agent);
    st.pre_warned.retain(|(a, _, _)| a != agent);
    // Indexed revisions no remaining session needs (its base, a peer revision it
    // merged) are dropped, so a long-running daemon does not keep one for every
    // base its sessions ever had; any that is needed again is indexed again.
    let keep: BTreeSet<String> = std::iter::once(st.base.clone())
        .chain(
            st.agents
                .values()
                .flat_map(|a| std::iter::once(a.base.clone()).chain(a.merged_revs.values().cloned())),
        )
        .collect();
    st.revisions.retain(|rev, _| keep.contains(rev));
    let mut payload = json!({ "agent": agent });
    if let Some(r) = reason {
        payload["reason"] = json!(r);
    }
    st.log("session_end", payload);
    st.notify_gate_waiters();
}

/// Files the operating system writes into folders on its own (Finder,
/// Explorer): nobody's work, so never a file-existence conflict.
fn is_os_metadata(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    matches!(name, ".DS_Store" | "Thumbs.db" | "desktop.ini" | "Icon\r") || name.starts_with("._")
}

fn prune_stale_ambient(st: &mut State) {
    if !st.ambient {
        return;
    }
    let now = Instant::now();
    let stale: Vec<String> = st
        .ambient_last_seen
        .iter()
        .filter(|(_, ts)| now.duration_since(**ts) >= AMBIENT_IDLE_TTL)
        .map(|(name, _)| name.clone())
        .collect();
    for name in stale {
        remove_ambient_agent(st, &name, Some("idle_timeout"));
    }
    // A session whose worktree was removed has ended, whatever its last hook.
    let removed: Vec<String> = st
        .agents
        .values()
        .filter(|a| st.ambient_last_seen.contains_key(&a.name))
        .filter(|a| a.worktree().is_some_and(|p| !p.exists()))
        .map(|a| a.name.clone())
        .collect();
    for name in removed {
        remove_ambient_agent(st, &name, Some("worktree_removed"));
    }
}

/// The base of an ambient session: the newest commit its worktree shares with
/// the repository's main checkout, when that is newer than the daemon's base.
/// Commits that reached `main` (and this session's branch) after the daemon
/// started are then nobody's new work, instead of looking like this session's.
fn ambient_session_base(repo: &Repo, daemon_base: &str, worktree: &Path) -> Option<String> {
    let head = std::process::Command::new("git")
        .args(["-C", &worktree.to_string_lossy(), "rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())?;
    let main_head = repo.rev_parse("HEAD").ok()?;
    let shared = repo.merge_base(&head, &main_head).ok()?;
    (shared != daemon_base && repo.is_ancestor(daemon_base, &shared)).then_some(shared)
}

fn ensure_ambient_agent(shared: &Shared, agent: &str, input: &Value) {
    if agent.is_empty() || agent == "status" {
        return;
    }
    let need_register = {
        let mut st = shared.lock().expect("state");
        if st.ambient {
            prune_stale_ambient(&mut st);
            if st.agents.contains_key(agent) {
                st.ambient_last_seen.insert(agent.to_owned(), Instant::now());
            }
        }
        st.ambient && !st.agents.contains_key(agent)
    };
    if !need_register {
        return;
    }
    let hint = input.get("cwd").and_then(Value::as_str).map(PathBuf::from).or_else(|| {
        input
            .pointer("/tool_input/file_path")
            .or_else(|| input.pointer("/tool_input/path"))
            .and_then(Value::as_str)
            .and_then(|p| Path::new(p).parent().map(Path::to_path_buf))
    });
    let worktree = hint
        .as_deref()
        .and_then(crate::ambient::repo_identity)
        .map(|(_, wt, _)| wt)
        .unwrap_or_else(|| {
            let st = shared.lock().expect("state");
            st.repo.root().to_path_buf()
        });
    let branch = std::process::Command::new("git")
        .args(["-C", &worktree.to_string_lossy(), "rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "HEAD".into());
    let session_base = {
        let (repo, daemon_base) = {
            let st = shared.lock().expect("state");
            (st.repo.clone(), st.base.clone())
        };
        ambient_session_base(&repo, &daemon_base, &worktree)
    };
    let mut st = shared.lock().expect("state");
    if st.ambient && !st.agents.contains_key(agent) {
        st.add_agent(agent, worktree.clone(), branch.clone(), "ambient interactive session");
        if let (Some(b), Some(a)) = (session_base, st.agents.get_mut(agent)) {
            a.base = b;
        }
        st.ambient_last_seen.insert(agent.to_owned(), Instant::now());
        st.log(
            "session_join",
            json!({
                "agent": agent,
                "worktree": worktree.to_string_lossy(),
                "branch": branch,
            }),
        );
    }
}

pub fn handle(shared: &Shared, agent: &str, event: &str, input: &Value) -> (String, i32) {
    if event == "SessionEnd" {
        let mut st = shared.lock().expect("state");
        if st.ambient {
            remove_ambient_agent(&mut st, agent, Some("session_end"));
        }
        return (String::new(), 0);
    }
    if matches!(
        event,
        "SessionStart"
            | "PreToolUse"
            | "PostToolUse"
            | "UserPromptSubmit"
            | "Stop"
            | "Negotiate"
            | "Ack"
            | "Say"
            | "Intent"
    ) {
        ensure_ambient_agent(shared, agent, input);
    }
    match event {
        "PreToolUse" => pre_tool_use(shared, agent, input),
        "PostToolUse" => post_tool_use(shared, agent, input),
        "UserPromptSubmit" => user_prompt_submit(shared, agent, input),
        "Stop" => stop(shared, agent, input),
        "Negotiate" => negotiate(shared, agent, input),
        "Ack" => explicit_ack(shared, agent, input),
        "Say" => peer_say(shared, agent, input),
        "Intent" => peer_intent(shared, agent, input),
        "Messages" => peer_messages(shared, agent, input),
        "Status" => live_status(shared),
        _ => (String::new(), 0),
    }
}

/// Prompt-scoped ambient briefing (`UserPromptSubmit` / `beforeSubmitPrompt`):
/// returns Personalized PageRank symbol signatures + active peer sessions and
/// contract leases in milliseconds so standalone interactive agents skip
/// blind turn-1 exploration.
fn user_prompt_submit(shared: &Shared, agent: &str, input: &Value) -> (String, i32) {
    let prompt = input.get("prompt").and_then(Value::as_str).unwrap_or("").trim();
    let base = {
        let st = shared.lock().expect("state");
        if st.mode != Mode::Enforce || !st.deliver_notices {
            return (String::new(), 0);
        }
        st.agents
            .get(agent)
            .map(|a| a.base.clone())
            .unwrap_or_else(|| st.base.clone())
    };
    ensure_revision_unlocked(shared, &base);
    let mut st = shared.lock().expect("state");
    if st.ambient && !prompt.is_empty() {
        let short: String = prompt.lines().next().unwrap_or("").trim().chars().take(64).collect();
        log_ambient_action(&mut st, agent, "say", format!("Prompt: {short}"));
    }
    let mut parts: Vec<String> = Vec::new();
    if !prompt.is_empty() {
        let brief = st
            .agents
            .get(agent)
            .and_then(|a| a.index.as_ref())
            .or_else(|| st.revisions.get(&base).map(|s| &s.index))
            .map(|ix| ix.task_briefing(prompt, 14))
            .unwrap_or_default();
        if !brief.is_empty() {
            parts.push(brief);
        }
    }
    let peers: Vec<String> = st
        .agents
        .iter()
        .filter(|(n, info)| n.as_str() != agent && info.status == Status::Running)
        .map(|(n, info)| format!("`{n}` ({})", info.branch))
        .collect();
    if !peers.is_empty() {
        parts.push(format!("[seamlock] Active peer session(s): {}", peers.join(", ")));
    }
    if parts.is_empty() {
        return (String::new(), 0);
    }
    let text = parts.join("\n\n");
    st.log(
        "user_prompt_brief",
        json!({ "agent": agent, "bytes": text.len(), "peers": peers.len() }),
    );
    let out = json!({
        "hookSpecificOutput": {
            "hookEventName": "UserPromptSubmit",
            "additionalContext": text
        }
    });
    (out.to_string(), 0)
}

/// Write-time (`PreToolUse`) guardrail (STORM / Cork Write Gate pattern):
/// runs in microseconds purely against in-memory daemon state (zero git
/// subprocesses) to warn an agent *before* it spends tokens writing into a
/// file with an active peer contract lease, file-existence lease, exclusive
/// whole-file lock, or owned region conflict.
fn pre_tool_use(shared: &Shared, agent: &str, input: &Value) -> (String, i32) {
    let tool = input.get("tool_name").and_then(Value::as_str).unwrap_or("");
    if !matches!(tool, "Edit" | "Write" | "MultiEdit" | "NotebookEdit") {
        return (String::new(), 0);
    }
    let Some(path) = input
        .pointer("/tool_input/file_path")
        .or_else(|| input.pointer("/tool_input/path"))
        .and_then(Value::as_str)
    else {
        return (String::new(), 0);
    };
    let mut st = shared.lock().expect("state");
    if st.mode != Mode::Enforce || !st.deliver_notices {
        return (String::new(), 0);
    }
    let Some(a) = st.agents.get(agent) else {
        return (String::new(), 0);
    };
    let Some(rel) = a.workspace.relative(Path::new(path)) else {
        return (String::new(), 0);
    };
    // If `old_string` is provided (Edit/MultiEdit), locate its exact 1-based line
    // span in the worktree file so we only warn when the edit actually overlaps a
    // peer-leased symbol — never for disjoint edits in the same shared file.
    let edit_span: Option<(u32, u32)> = input
        .pointer("/tool_input/old_string")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .and_then(|needle| {
            // A tree with no local path: the file as of the agent's latest
            // snapshot.
            let raw = if a.worktree().is_some() {
                std::fs::read_to_string(path).ok()?
            } else {
                let rev = a.snapshot.as_deref().unwrap_or(a.base.as_str());
                st.repo
                    .read_files(rev, std::slice::from_ref(&rel))
                    .ok()
                    .and_then(|mut m| m.remove(&rel))?
            };
            let content = raw.replace("\r\n", "\n");
            let norm_needle = needle.replace("\r\n", "\n");
            let byte_pos = content.find(&norm_needle)?;
            let start_line = content[..byte_pos].bytes().filter(|&b| b == b'\n').count() as u32 + 1;
            let extra_lines = norm_needle.bytes().filter(|&b| b == b'\n').count() as u32;
            Some((start_line, start_line + extra_lines))
        });

    let mut warnings: Vec<String> = Vec::new();
    let mut newly_warned: Vec<String> = Vec::new();

    // 1. Exclusive whole-file lease (Baseline B3).
    if st.file_leases
        && let Some(owner) = st.file_owners.get(&rel)
        && owner != agent
        && !st
            .pre_warned
            .contains(&(agent.to_owned(), rel.clone(), "file_lease".into()))
    {
        newly_warned.push("file_lease".into());
        warnings.push(format!(
            "[seamlock pre-write] `{rel}` is currently locked by agent `{owner}` (`--file-leases`). \
             Avoid editing `{rel}` until `{owner}` finishes."
        ));
    }

    // 2. First-class file-existence leases (modify/delete & add/add).
    if st.contracts {
        if let Some(deleter) = st.file_deleted_by.get(&rel)
            && deleter != agent
            && !st.have_merged(agent, deleter)
            && !st
                .pre_warned
                .contains(&(agent.to_owned(), rel.clone(), "deleted".into()))
        {
            newly_warned.push("deleted".into());
            warnings.push(format!(
                "[seamlock pre-write] `{rel}` was deleted by agent `{deleter}`. Editing a deleted file will \
                 trigger a modify/delete conflict at the finish gate."
            ));
        }
        if let Some(creator) = st.file_added_by.get(&rel)
            && creator != agent
            && !st.have_merged(agent, creator)
            && !st.pre_warned.contains(&(agent.to_owned(), rel.clone(), "added".into()))
        {
            newly_warned.push("added".into());
            warnings.push(format!(
                "[seamlock pre-write] `{rel}` was already created by agent `{creator}`. Choose a distinct path \
                 to avoid an add/add conflict."
            ));
        }
    }

    // 3. Active breaking-contract leases on symbols whose span actually overlaps
    // this edit (or all leased symbols in `rel` on full-file Write / unknown span).
    if st.contracts
        && !st
            .pre_warned
            .contains(&(agent.to_owned(), rel.clone(), "contract".into()))
    {
        let base = st.agents[agent].base.clone();
        let leased: Vec<(String, String)> = st
            .agents
            .get(agent)
            .and_then(|ag| ag.index.as_ref())
            .or_else(|| st.revisions.get(&base).map(|s| &s.index))
            .and_then(|ix| ix.file(&rel))
            .map(|fi| {
                fi.symbols
                    .iter()
                    .filter_map(|sym| {
                        let owner = st.dir.owner(&sym.id)?;
                        if owner.0 == agent || st.have_merged(agent, &owner.0) {
                            return None;
                        }
                        if let Some((es, ee)) = edit_span
                            && (ee < sym.span.start_line || es > sym.span.end_line)
                        {
                            return None;
                        }
                        Some((sym.id.0.clone(), owner.0.clone()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        if !leased.is_empty() {
            newly_warned.push("contract".into());
            let list: Vec<String> = leased
                .iter()
                .take(4)
                .map(|(s, o)| format!("`{s}` (leased by `{o}`)"))
                .collect();
            warnings.push(format!(
                "[seamlock pre-write] Active contract lease(s) in `{rel}`: {}. Do not modify those signatures; \
                 only edit disjoint symbols or adapt your call sites.",
                list.join(", ")
            ));
        }
    }

    // 4. Active region conflict already yielded on `rel` to a running owner (warn at most once per file).
    if st.regions
        && !st
            .pre_warned
            .contains(&(agent.to_owned(), rel.clone(), "region".into()))
    {
        let owners: Vec<String> = st
            .region_alerted
            .iter()
            .filter(|(y, o, f)| {
                y == agent && f == &rel && st.agents.get(o).is_some_and(|p| p.status == Status::Running)
            })
            .map(|(_, o, _)| o.clone())
            .collect();
        if !owners.is_empty() {
            newly_warned.push("region".into());
            warnings.push(format!(
                "[seamlock pre-write] `{rel}` has an active region conflict owned by running agent(s) {}. \
                 Keep your edit at least one unchanged line away from their lines.",
                owners.join(", ")
            ));
        }
    }

    if warnings.is_empty() {
        return (String::new(), 0);
    }
    for kind in newly_warned {
        st.pre_warned.insert((agent.to_owned(), rel.clone(), kind));
    }
    st.log(
        "pre_tool_warn",
        json!({ "agent": agent, "tool": tool, "path": rel, "count": warnings.len() }),
    );
    let out = json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "additionalContext": warnings.join("\n")
        }
    });
    (out.to_string(), 0)
}

fn negotiate(shared: &Shared, agent: &str, input: &Value) -> (String, i32) {
    let mut st = shared.lock().expect("state");
    let symbol = input.get("symbol").and_then(Value::as_str).unwrap_or("");
    let proposal = input.get("proposal").and_then(Value::as_str).unwrap_or("");
    if symbol.is_empty() || proposal.is_empty() {
        return (
            json!({ "ok": false, "error": "symbol and proposal are required" }).to_string(),
            1,
        );
    }
    let sym = SymbolId::new(symbol);
    match st.dir.negotiate(&AgentId::new(agent), &sym, proposal.to_owned()) {
        Some(notice) => {
            let owner = notice.to.0.clone();
            st.log(
                "negotiate",
                json!({ "from": agent, "to": owner, "symbol": sym, "proposal": proposal }),
            );
            st.route(vec![notice]);
            (json!({ "ok": true, "routed_to": owner, "symbol": sym }).to_string(), 0)
        }
        None => (
            json!({ "ok": false, "error": format!("no active peer lease or definition found for {symbol}") })
                .to_string(),
            0,
        ),
    }
}

fn explicit_ack(shared: &Shared, agent: &str, input: &Value) -> (String, i32) {
    let mut st = shared.lock().expect("state");
    let symbol = input.get("symbol").and_then(Value::as_str).unwrap_or("");
    if symbol.is_empty() {
        return (json!({ "ok": false, "error": "symbol is required" }).to_string(), 1);
    }
    let sym = SymbolId::new(symbol);
    st.dir.acknowledge(&AgentId::new(agent), &sym);
    st.log("ack", json!({ "agent": agent, "symbol": sym, "explicit": true }));
    (json!({ "ok": true, "acknowledged": sym }).to_string(), 0)
}

enum FileExistenceGate {
    Clear,
    Wait { owners: Vec<String>, reason: String },
    Block { kind: &'static str, reason: String },
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn peer_say(shared: &Shared, agent: &str, input: &Value) -> (String, i32) {
    let text = input
        .get("message")
        .or_else(|| input.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if text.is_empty() {
        return (json!({ "ok": false, "error": "message is required" }).to_string(), 1);
    }
    let to_raw = input.get("to").and_then(Value::as_str).unwrap_or("all").trim();
    let to = if to_raw.is_empty() || to_raw == "*" {
        "all".to_owned()
    } else {
        to_raw.to_owned()
    };
    let mut st = shared.lock().expect("state");
    st.next_msg_id += 1;
    let id = st.next_msg_id;
    let msg = PeerMessage {
        id,
        t_ms: now_ms(),
        from: agent.to_owned(),
        to: to.clone(),
        text: text.clone(),
    };
    st.messages.push(msg.clone());
    if st.messages.len() > 200 {
        let drop_n = st.messages.len() - 200;
        st.messages.drain(0..drop_n);
    }
    let note = format!("[seamlock] message from `{agent}` (to `{to}`): {text}");
    let mut delivered_to: Vec<String> = Vec::new();
    for (name, a) in st.agents.iter_mut() {
        if name == agent {
            continue;
        }
        if to == "all" || name == &to || name.contains(&to) {
            a.file_notes.push(note.clone());
            delivered_to.push(name.clone());
        }
    }
    let short: String = text.chars().take(72).collect();
    log_ambient_action(&mut st, agent, "say", format!("to {to}: {short}"));
    st.log(
        "say",
        json!({ "id": id, "from": agent, "to": to, "text": text, "delivered_to": delivered_to }),
    );
    (
        json!({
            "ok": true,
            "id": id,
            "from": agent,
            "to": to,
            "delivered_to": delivered_to,
        })
        .to_string(),
        0,
    )
}

fn peer_intent(shared: &Shared, agent: &str, input: &Value) -> (String, i32) {
    let summary = input
        .get("summary")
        .or_else(|| input.get("task"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let files: Vec<String> = input
        .get("files")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let symbols: Vec<String> = input
        .get("symbols")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if summary.is_empty() && files.is_empty() && symbols.is_empty() {
        return (
            json!({ "ok": false, "error": "summary, files, or symbols is required" }).to_string(),
            1,
        );
    }
    let mut st = shared.lock().expect("state");
    let intent = PeerIntent {
        agent: agent.to_owned(),
        summary: summary.clone(),
        files: files.clone(),
        symbols: symbols.clone(),
        updated_ms: now_ms(),
    };
    st.intents.insert(agent.to_owned(), intent.clone());

    let mut overlaps: Vec<Value> = Vec::new();
    let peer_intents: Vec<PeerIntent> = st.intents.values().filter(|p| p.agent != agent).cloned().collect();
    for p in &peer_intents {
        let shared_files: Vec<String> = files
            .iter()
            .filter(|f| p.files.iter().any(|pf| pf == *f))
            .cloned()
            .collect();
        let shared_syms: Vec<String> = symbols
            .iter()
            .filter(|s| p.symbols.iter().any(|ps| ps == *s))
            .cloned()
            .collect();
        if !shared_files.is_empty() || !shared_syms.is_empty() {
            overlaps.push(json!({
                "peer": p.agent,
                "summary": p.summary,
                "files": shared_files,
                "symbols": shared_syms,
            }));
        }
    }
    // Also check live touched_files of active peers without declared intents.
    for (name, a) in &st.agents {
        if name == agent {
            continue;
        }
        let shared_files: Vec<String> = files.iter().filter(|f| a.touched_files.contains(*f)).cloned().collect();
        if !shared_files.is_empty()
            && !overlaps
                .iter()
                .any(|o| o.get("peer").and_then(Value::as_str) == Some(name.as_str()))
        {
            overlaps.push(json!({
                "peer": name,
                "summary": "(actively editing)",
                "files": shared_files,
                "symbols": [],
            }));
        }
    }
    let short: String = summary.chars().take(72).collect();
    log_ambient_action(&mut st, agent, "intent", format!("Intent: {short}"));
    st.log(
        "intent",
        json!({ "agent": agent, "summary": summary, "files": files, "symbols": symbols }),
    );
    let recent_messages: Vec<PeerMessage> = st
        .messages
        .iter()
        .filter(|m| m.from != agent && (m.to == "all" || m.to == agent || agent.contains(&m.to)))
        .rev()
        .take(10)
        .cloned()
        .collect();
    (
        json!({
            "ok": true,
            "intent": intent,
            "overlaps": overlaps,
            "peer_intents": peer_intents,
            "recent_messages": recent_messages,
        })
        .to_string(),
        0,
    )
}

fn peer_messages(shared: &Shared, agent: &str, input: &Value) -> (String, i32) {
    let since_id = input.get("since_id").and_then(Value::as_u64).unwrap_or(0);
    let st = shared.lock().expect("state");
    let messages: Vec<&PeerMessage> = st
        .messages
        .iter()
        .filter(|m| {
            m.id > since_id
                && (agent.is_empty() || m.to == "all" || m.to == agent || m.from == agent || agent.contains(&m.to))
        })
        .collect();
    let intents: Vec<&PeerIntent> = st.intents.values().collect();
    (
        json!({
            "ok": true,
            "messages": messages,
            "intents": intents,
        })
        .to_string(),
        0,
    )
}

fn live_status(shared: &Shared) -> (String, i32) {
    let mut st = shared.lock().expect("state");
    prune_stale_ambient(&mut st);
    let agents: Vec<Value> = st
        .agents
        .values()
        .map(|a| {
            let id = AgentId::new(&a.name);
            json!({
                "name": a.name,
                "status": a.status,
                "branch": a.branch,
                "stale_symbols": st.dir.stale_symbols(&id),
                "notices_delivered": a.stats.notices_delivered,
                "gate_blocks": a.stats.gate_blocks,
                "merges": a.stats.merges,
            })
        })
        .collect();
    let recent_messages: Vec<&PeerMessage> = st.messages.iter().rev().take(20).collect();
    let intents: Vec<&PeerIntent> = st.intents.values().collect();
    (
        json!({
            "mode": st.mode,
            "agents": agents,
            "waiting": st.waiting,
            "file_owners": st.file_owners,
            "file_deleted_by": st.file_deleted_by,
            "file_added_by": st.file_added_by,
            "intents": intents,
            "messages": recent_messages,
        })
        .to_string(),
        0,
    )
}

fn log_ambient_action(st: &mut State, agent: &str, kind: &str, what: String) {
    if !st.ambient || what.is_empty() {
        return;
    }
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    st.log(
        "action",
        json!({ "agent": agent, "kind": kind, "what": what, "ms": ms }),
    );
}

fn summarize_tool_action(worktree: &dyn Workspace, tool: &str, input: &Value) -> Option<(&'static str, String)> {
    let rel_file = |ptr: &str| {
        input.pointer(ptr).and_then(Value::as_str).map(|p| {
            worktree.relative(Path::new(p)).unwrap_or_else(|| {
                Path::new(p)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(p)
                    .to_owned()
            })
        })
    };
    let file = rel_file("/tool_input/file_path").or_else(|| rel_file("/tool_input/path"));
    match tool {
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => {
            Some(("edit", format!("{tool} {}", file.unwrap_or_default()).trim().to_owned()))
        }
        "Read" => Some(("read", format!("Read {}", file.unwrap_or_default()).trim().to_owned())),
        "Bash" => {
            let cmd = input
                .pointer("/tool_input/command")
                .and_then(Value::as_str)
                .unwrap_or("")
                .lines()
                .next()
                .unwrap_or("")
                .trim();
            let short: String = cmd.chars().take(60).collect();
            Some(("shell", format!("$ {short}")))
        }
        "Grep" | "Glob" => {
            let pat = input
                .pointer("/tool_input/pattern")
                .and_then(Value::as_str)
                .unwrap_or("");
            Some(("search", format!("{tool} {pat}").trim().to_owned()))
        }
        other if !other.is_empty() => Some((
            "other",
            match file {
                Some(f) => format!("{other} {f}"),
                None => other.to_owned(),
            },
        )),
        _ => None,
    }
}

fn post_tool_use(shared: &Shared, agent: &str, input: &Value) -> (String, i32) {
    let tool = input.get("tool_name").and_then(Value::as_str).unwrap_or("");
    let (run_regions, warm_base) = {
        let mut st = shared.lock().expect("state");
        if !st.agents.contains_key(agent) {
            return (String::new(), 0);
        }
        if st.ambient {
            let wt = st.agents[agent].workspace.clone();
            if let Some((kind, what)) = summarize_tool_action(wt.as_ref(), tool, input) {
                log_ambient_action(&mut st, agent, kind, what);
            }
        }
        if let Some(sid) = input.get("session_id").and_then(Value::as_str)
            && let Some(a) = st.agents.get_mut(agent)
        {
            a.session_id = Some(sid.to_owned());
            a.stats.tool_events += 1;
            a.status = Status::Running;
        }
        if tool == "Bash"
            && let Some(cmd) = input.pointer("/tool_input/command").and_then(Value::as_str)
        {
            if let Some(peer) = merged_peer_branch(&st, agent, cmd) {
                st.log("manual_peer_merge", json!({ "agent": agent, "peer": peer }));
                if let Some(a) = st.agents.get_mut(agent) {
                    a.file_notes.push(format!(
                        "[seamlock] You just brought {peer}'s branch into yours yourself. Don't: Seamlock merges a \
                         teammate's finished code into your worktree when yours depends on it, and a copy you merge \
                         yourself duplicates their code (the gate then holds you for duplicate definitions). If that \
                         command changed your branch, undo it (`git reset --hard ORIG_HEAD` right after a merge) and \
                         keep to your own task."
                    ));
                }
            } else if let Some(kind) = snooped_outside_worktree(&st, agent, cmd) {
                st.log("worktree_snoop", json!({ "agent": agent, "kind": kind }));
                if let Some(a) = st.agents.get_mut(agent) {
                    a.file_notes.push(format!(
                        "[seamlock] Stay inside your own worktree (avoid inspecting {kind} or running manual trial \
                         merges). Seamlock tracks teammates and merges finished code automatically at the gate; \
                         focus on your own ticket and finish."
                    ));
                }
            }
        }
        let warm_base = if matches!(tool, "Read" | "Grep") {
            st.agents
                .get(agent)
                .filter(|a| a.index.is_none() && !st.revisions.contains_key(&a.base))
                .map(|a| a.base.clone())
        } else {
            None
        };
        (st.regions && st.mode == Mode::Enforce, warm_base)
    };

    match tool {
        "Read" => {
            if let Some(rev) = warm_base {
                ensure_revision_unlocked(shared, &rev);
            }
            let mut st = shared.lock().expect("state");
            st.observe_read(agent, input);
        }
        "Grep" => {
            if let Some(rev) = warm_base {
                ensure_revision_unlocked(shared, &rev);
            }
            let mut st = shared.lock().expect("state");
            st.observe_grep(agent, input);
        }
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" | "Bash" => {
            // Flush debounced contract publishes immediately on Bash (e.g. test runs).
            // All git snapshot/diff/tree-sitter/merge-tree work runs lock-free so
            // concurrent agents never serialize on the daemon mutex.
            let force_publish = tool == "Bash";
            match refresh_unlocked(shared, agent, force_publish) {
                Err(e) => {
                    let mut st = shared.lock().expect("state");
                    st.log("error", json!({ "agent": agent, "error": e.to_string() }));
                }
                Ok(true) if run_regions => {
                    crate::regions::after_edit_unlocked(shared, agent);
                }
                Ok(_) => {}
            }
        }
        _ => {}
    }

    let mut st = shared.lock().expect("state");
    if st.mode != Mode::Enforce || !st.deliver_notices {
        return (String::new(), 0);
    }
    let mut parts: Vec<String> = Vec::new();
    if st.contracts
        && let Some(t) = st.render_outbox(agent)
    {
        parts.push(t);
    }
    if st.regions
        && let Some(a) = st.agents.get_mut(agent)
    {
        parts.append(&mut a.region_notes);
    }
    st.due_built_notes(agent);
    if let Some(a) = st.agents.get_mut(agent)
        && !a.file_notes.is_empty()
    {
        let notes = std::mem::take(&mut a.file_notes);
        a.stats.notices_delivered += notes.len() as u32;
        parts.extend(notes);
    }
    match (!parts.is_empty()).then(|| parts.join("\n")) {
        Some(text) => {
            st.log("deliver", json!({ "agent": agent, "via": "additionalContext" }));
            let out = json!({
                "hookSpecificOutput": { "hookEventName": "PostToolUse", "additionalContext": text }
            });
            (out.to_string(), 0)
        }
        None => (String::new(), 0),
    }
}

/// Most times the acceptance check sends an agent back.
pub const MAX_CHECK_BLOCKS: u32 = 3;
/// Most times `peer_check_gate` sends an agent back for breaking a finished peer's check.
pub const MAX_PEER_CHECK_BLOCKS: u32 = 2;

/// Extract concise assertion failure diffs (`___`, `E `, `--- FAIL`, `AssertionError`,
/// `panicked at`) plus trailing summary lines so `pytest -q` summary tails never
/// scroll off the actual expected-vs-actual assertion diffs.
pub fn assertion_excerpt(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= max_lines {
        return lines.join("\n");
    }
    let mut picked: Vec<&str> = Vec::new();
    let detail_budget = max_lines.saturating_sub(10);
    for &l in &lines {
        if picked.len() >= detail_budget {
            break;
        }
        let t = l.trim_start();
        if (t.starts_with("___") && t.ends_with("___"))
            || t.starts_with("E   ")
            || t.starts_with("E       ")
            || t.starts_with("--- FAIL:")
            || t.starts_with("✖ ")
            || t.starts_with("× ")
            || t.starts_with("not ok ")
            || t.contains("error TS")
            || t.contains("AssertionError")
            || t.contains("panicked at")
        {
            picked.push(l);
        }
    }
    let tail_start = lines.len().saturating_sub(10);
    for &l in &lines[tail_start..] {
        if picked.last() != Some(&l) {
            picked.push(l);
        }
    }
    picked.into_iter().take(max_lines).collect::<Vec<_>>().join("\n")
}

/// What a lean hand-off needs from the agent.
enum LeanHandoff {
    /// The merge broke none of the agent's checked tests: no turn.
    Silent,
    /// The agent must look: the message to append to the hand-off text.
    Turn(String),
}

/// Lean hand-off: run the agent's acceptance check before and after the
/// merge. Silent when it passes, or when the merge broke nothing that passed
/// before and the agent has no yielded lines to rewrite.
fn lean_handoff<'a>(
    shared: &'a Shared,
    st: std::sync::MutexGuard<'a, State>,
    agent: &str,
    h: &crate::regions::Handoff,
) -> (std::sync::MutexGuard<'a, State>, LeanHandoff) {
    let Some(a) = st.agents.get(agent) else {
        return (st, LeanHandoff::Turn(String::new()));
    };
    let (Some(cmd), Some(before)) = (a.check.clone(), h.before.clone()) else {
        return (st, LeanHandoff::Turn(String::new()));
    };
    let (wt, repo) = (a.workspace.clone(), st.repo.clone());
    drop(st);
    let timeout = crate::shell::check_timeout();
    let after = wt.run(&cmd, timeout);
    // If the post-merge check passes outright, every test passed and `broken`
    // is empty — skip creating a temporary worktree to re-run `before`.
    let (after_ok, after_text, prior) = match after {
        Ok(o) if o.ok => (true, o.output, Ok((true, String::new()))),
        Ok(o) => {
            let p = wt
                .run_at(&repo, &before, &cmd, timeout)
                .map(|b| (b.ok, b.output))
                .map_err(|e| e.to_string());
            (false, o.output, p)
        }
        Err(_) => {
            let st = shared.lock().expect("state");
            return (st, LeanHandoff::Turn(String::new()));
        }
    };
    let mut st = shared.lock().expect("state");
    let Ok((before_ok, before_text)) = prior else {
        return (st, LeanHandoff::Turn(String::new()));
    };
    let after_fail = crate::together::failing_tests(&after_text);
    let before_fail = crate::together::failing_tests(&before_text);
    // Tests that passed before the merge and fail after it.
    let broken: Vec<String> = if after_ok {
        Vec::new()
    } else if after_fail.is_empty() || (!before_ok && before_fail.is_empty()) {
        // Unparseable output: compare pass/fail of the whole check.
        if before_ok {
            vec![format!("`{cmd}`")]
        } else {
            Vec::new()
        }
    } else {
        after_fail.difference(&before_fail).cloned().collect()
    };
    let all_preexisting = if !after_ok && broken.is_empty() && h.yielded && !after_fail.is_empty() {
        let (s2, base) = base_failures(shared, st, &wt, &cmd);
        st = s2;
        base.is_some_and(|b| after_fail.is_subset(&b))
    } else {
        false
    };
    // An agent that yielded lines left its own change to them out while the
    // owner worked: a passing check does not show that change was made again
    // (no test may cover it), so it always gets a turn to redo it on top.
    let silent = !h.yielded && (after_ok || broken.is_empty());
    let _ = all_preexisting;
    let st_repair_later = st.repair_after_integration;
    if let Some(a) = st.agents.get_mut(agent) {
        a.check_baseline = Some((after_ok, after_fail.clone()));
        if silent && st_repair_later {
            // The check result after the hand-off is the new reference; the
            // agent is not sent back for failures the merge did not cause
            // (the repair pass after integration covers them).
            a.check_failures = Some(after_fail.len().max(usize::from(!after_ok)));
        } else {
            a.check_failures = None;
        }
    }
    st.log(
        "region_handoff_verified",
        json!({ "agent": agent, "silent": silent, "check_passed": after_ok, "broken": broken.len(), "yielded": h.yielded }),
    );
    if silent {
        return (st, LeanHandoff::Silent);
    }
    // What the hand-off brought in, for the message: the agent would
    // otherwise spend its first steps on `git log` / `git diff`.
    drop(st);
    let incoming = wt.diff_stat(&before).unwrap_or_default();
    let st = shared.lock().expect("state");
    let mut extra = String::new();
    let stat: Vec<&str> = incoming.lines().collect();
    if !stat.is_empty() {
        extra.push_str("\nWhat came in (`git diff --stat` against your work before the merge):\n");
        for l in stat.iter().take(HANDOFF_STAT_LINES) {
            extra.push_str(&format!("  {}\n", l.trim()));
        }
        if stat.len() > HANDOFF_STAT_LINES {
            extra.push_str(&format!("  ... and {} more lines\n", stat.len() - HANDOFF_STAT_LINES));
        }
    }
    if h.yielded && after_ok {
        extra.push_str(
            "\nYou left lines to them while they worked, and their version of those lines is in now. If your own \
             change to those lines is not there any more, make it again on top of theirs, keeping what they added, \
             then run the tests and finish.\n",
        );
    }
    if broken.is_empty() && !after_ok {
        // Nothing broke, but the agent yielded lines it may have to rewrite:
        // give it the state of its check so it does not re-run it to find out.
        extra.push_str(&format!(
            "\nSeamlock ran your acceptance check (`{cmd}`) on the merged code: {} failing:\n",
            after_fail.len().max(1)
        ));
        for t in after_fail.iter().take(20) {
            extra.push_str(&format!("  {t}\n"));
        }
        if after_fail.len() > 20 {
            extra.push_str(&format!("  ... and {} more\n", after_fail.len() - 20));
        }
        extra.push_str(&format!(
            "Assertion details:\n{}\nThese also failed before the merge. Re-apply any change your feature needs \
             on top of their version, run the check, then finish.",
            assertion_excerpt(&after_text, 30)
        ));
    }
    if !broken.is_empty() {
        extra.push_str("\nSeamlock ran your acceptance check: these tests passed before the merge and fail now:\n");
        for t in broken.iter().take(20) {
            extra.push_str(&format!("  {t}\n"));
        }
        extra.push_str(&format!(
            "Assertion details:\n{}\nFix only these; the merge is otherwise verified.",
            assertion_excerpt(&after_text, 30)
        ));
    }
    (st, LeanHandoff::Turn(extra))
}

/// Lines of `git diff --stat` shown in a hand-off message.
const HANDOFF_STAT_LINES: usize = 15;

/// The ticket's acceptance check at the finish gate.
/// The tests `cmd` fails on the base commit, run once per command in a scratch checkout and cached.
fn base_failures<'a>(
    shared: &'a Shared,
    st: std::sync::MutexGuard<'a, State>,
    wt: &Arc<dyn Workspace>,
    cmd: &str,
) -> (std::sync::MutexGuard<'a, State>, Option<BTreeSet<String>>) {
    if let Some(v) = st.base_failures.get(cmd).cloned() {
        return (st, v);
    }
    let (repo, base) = (st.repo.clone(), st.base.clone());
    drop(st);
    let mut base_out = None;
    let v = match wt.run_at(&repo, &base, cmd, crate::shell::check_timeout()) {
        Ok(o) if o.ok => Some(BTreeSet::new()),
        Ok(o) => {
            base_out = Some(check_fingerprint(&o.output));
            Some(crate::together::failing_tests(&o.output)).filter(|f| !f.is_empty())
        }
        Err(_) => None,
    };
    let mut st = shared.lock().expect("state");
    if let Some(o) = base_out {
        st.base_outputs.insert(cmd.to_owned(), o);
    }
    st.log(
        "base_check",
        json!({ "check": cmd, "failing": v.as_ref().map(BTreeSet::len) }),
    );
    st.base_failures.insert(cmd.to_owned(), v.clone());
    (st, v)
}

fn check_gate<'a>(
    shared: &'a Shared,
    mut st: std::sync::MutexGuard<'a, State>,
    agent: &str,
) -> (std::sync::MutexGuard<'a, State>, Option<String>) {
    let Some(a) = st.agents.get(agent) else {
        return (st, None);
    };
    let Some(cmd) = a.check.clone() else { return (st, None) };
    let wt = a.workspace.clone();
    st.log("check_start", json!({ "agent": agent }));
    drop(st);
    let out = wt.run(&cmd, crate::shell::check_timeout());
    let mut st = shared.lock().expect("state");
    let (ok, timed_out, text) = match out {
        Ok(o) => (o.ok, o.timed_out, o.output),
        Err(e) => {
            st.log(
                "error",
                json!({ "agent": agent, "error": format!("acceptance check: {e}") }),
            );
            return (st, None);
        }
    };
    if ok {
        if let Some(a) = st.agents.get_mut(agent) {
            a.check_baseline = Some((true, BTreeSet::new()));
        }
        st.log("check", json!({ "agent": agent, "passed": true }));
        return (st, None);
    }
    let failing = crate::together::failing_tests(&text);
    let failures = failing.len().max(1);
    // The check fails exactly as it did on the base commit because the tests it
    // runs do not exist (the agent wrote its tests under other names, or none):
    // that is not a teammate's unfinished feature, so the exemption below does
    // not apply and the agent gets a turn to make its check test its work.
    let mut unchanged = false;
    // Lean: send an agent back only for failures it caused. Tests its check already failed on the base commit (a
    // feature a teammate is building, work not done yet anywhere) are no reason for a turn: the agent cannot fix
    // them now, and the repair pass after integration reruns every check with everyone's code. A timeout, or output
    // that names no tests, is handled as before.
    if st.lean && st.mode == Mode::Enforce && !timed_out && !failing.is_empty() {
        let (s2, base) = base_failures(shared, st, &wt, &cmd);
        st = s2;
        unchanged = check_found_no_tests(&text) && st.base_outputs.get(&cmd) == Some(&check_fingerprint(&text));
        if let Some(base) = base
            && failing.is_subset(&base)
            && !unchanged
        {
            if let Some(a) = st.agents.get_mut(agent) {
                a.check_baseline = Some((false, failing));
            }
            st.log(
                "check",
                json!({ "agent": agent, "passed": false, "failures": failures, "decision": "allow", "reason": "pre_existing" }),
            );
            return (st, None);
        }
    }
    let (blocks, prev) = st
        .agents
        .get(agent)
        .map(|a| (a.stats.check_blocks, a.check_failures))
        .unwrap_or((0, None));
    let progressing = prev.is_none_or(|p| failures < p);
    let max_blocks = if st.lean && st.mode == Mode::Enforce {
        1
    } else {
        MAX_CHECK_BLOCKS
    };
    if blocks >= max_blocks || !progressing {
        if let Some(a) = st.agents.get_mut(agent) {
            a.check_baseline = Some((false, failing));
        }
        st.log(
            "check",
            json!({ "agent": agent, "passed": false, "timed_out": timed_out, "failures": failures, "decision": "allow", "reason": if progressing { "check_limit" } else { "no_progress" } }),
        );
        return (st, None);
    }
    if let Some(a) = st.agents.get_mut(agent) {
        a.stats.check_blocks += 1;
        a.check_failures = Some(failures);
    }
    st.log(
        "check",
        json!({ "agent": agent, "passed": false, "timed_out": timed_out, "failures": failures, "decision": "block" }),
    );
    let mut reason = if unchanged {
        format!(
            "[seamlock] Your ticket's acceptance check (`{cmd}`) fails exactly as it did before you started, so it \
             does not test your work yet. Make sure the tests it runs exist under the names it expects (create \
             or rename them) and pass, then finish. Failing ({failures}):\n"
        )
    } else if timed_out {
        format!(
            "[seamlock] Your ticket's acceptance check (`{cmd}`) TIMED OUT after {}s — your implementation likely has an infinite loop or runaway recursion:\n",
            crate::shell::check_timeout().as_secs()
        )
    } else {
        format!("[seamlock] Your ticket's acceptance check (`{cmd}`) still fails ({failures} failing):\n")
    };
    for t in failing.iter().take(25) {
        reason.push_str(&format!("  {t}\n"));
    }
    if failing.len() > 25 {
        reason.push_str(&format!("  ... and {} more\n", failing.len() - 25));
    }
    reason.push_str(&format!(
        "Assertion details:\n{}\nFix your implementation so that these pass, run the check again, then finish. \
         If a failure depends on a feature that belongs to another ticket, leave it and finish.",
        assertion_excerpt(&text, 35)
    ));
    (st, Some(reason))
}

/// The table a column symbol belongs to (`db.dishes.diet` -> `db.dishes`).
fn table_of(id: &str) -> Option<&str> {
    let rest = id.strip_prefix("db.")?;
    let (table, col) = rest.split_once('.')?;
    (!table.is_empty() && !col.is_empty() && !col.contains('.')).then(|| &id[..3 + table.len()])
}

/// Render a batch of notices for an agent, compactly: every line is re-sent to
/// the model on each later step, so repetition costs on every turn. Heads-ups
/// (provisional, nothing to do yet) are one line per teammate; a column's
/// notice is folded into its table's notice of the same kind (which shows the
/// columns); identical notices are said once; the note on breaking changes is
/// said once per batch. Published contract changes keep their full detail.
pub(crate) fn render_notices(notices: &[Notice], gated: bool) -> String {
    let mut out = String::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut heads: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut any_breaking = false;
    for n in notices {
        if let NoticeKind::HeadsUp { by, .. } = &n.kind {
            heads.entry(by.0.clone()).or_default().push(n.symbol.0.clone());
            continue;
        }
        if let Some(table) = table_of(&n.symbol.0)
            && notices
                .iter()
                .any(|m| m.symbol.0 == table && std::mem::discriminant(&m.kind) == std::mem::discriminant(&n.kind))
        {
            continue;
        }
        let r = n.render_with(gated);
        if seen.insert(r.clone()) {
            out.push_str(&r);
        }
        any_breaking |= matches!(n.kind, NoticeKind::ContractChanged { breaking: true, .. }) && !n.sites.is_empty();
    }
    for (by, syms) in heads {
        // Fold columns into their table: `db.dishes (+7 columns)`.
        let mut cols: BTreeMap<String, usize> = BTreeMap::new();
        let mut plain: Vec<String> = Vec::new();
        for s in &syms {
            match table_of(s) {
                Some(t) => *cols.entry(t.to_owned()).or_default() += 1,
                None => {
                    if !plain.contains(s) {
                        plain.push(s.clone());
                    }
                }
            }
        }
        let mut parts: Vec<String> = Vec::new();
        for p in plain {
            match cols.remove(&p) {
                Some(n) => parts.push(format!("{p} (+{n} column{})", if n == 1 { "" } else { "s" })),
                None => parts.push(p),
            }
        }
        for (t, n) in cols {
            parts.push(format!("{t} ({n} column{})", if n == 1 { "" } else { "s" }));
        }
        let shown: Vec<String> = parts.iter().take(8).cloned().collect();
        let more = if parts.len() > 8 {
            format!(" and {} more", parts.len() - 8)
        } else {
            String::new()
        };
        out.push_str(&format!(
            "[seamlock] heads-up: {by} is changing {}{more}. Nothing to do yet: a notice with the final contract \
             follows when they publish it.\n",
            shown.join(", ")
        ));
    }
    if any_breaking && gated {
        out.push_str(
            "  note  : these changes are in the other agent's branch, not yet in your worktree. Seamlock merges them \
             into your worktree before you finish, so you can then verify them in the code.\n  \
             action: update your own call sites to the new contracts; do not edit the definitions themselves \
             (they belong to the other agent, and editing them would conflict with their change).\n",
        );
    }
    out
}

/// A check's output with what differs between runs of the same result removed
/// (paths, durations, counts of milliseconds), to tell "fails the same way as
/// on the base commit" from "fails differently".
pub(crate) fn check_fingerprint(out: &str) -> String {
    let mut lines = Vec::new();
    for line in out.lines() {
        let mut words = Vec::new();
        let toks: Vec<&str> = line.split_whitespace().collect();
        let mut i = 0;
        while i < toks.len() {
            let t = toks[i];
            let digits = t.trim_matches(|c: char| !c.is_ascii_digit() && c != '.');
            let is_num = !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit() || c == '.');
            let unit = |u: &str| {
                matches!(
                    u.trim_matches(|c: char| !c.is_ascii_alphabetic()),
                    "s" | "ms" | "sec" | "seconds"
                )
            };
            if t.contains('/') {
                words.push("<path>");
            } else if is_num && t.trim_start_matches(|c: char| !c.is_ascii_digit()).ends_with("ms")
                || is_num
                    && t.trim_end_matches(|c: char| !c.is_ascii_alphanumeric()).ends_with('s')
                    && t.chars().any(|c| c == '.')
            {
                words.push("<t>");
            } else if (is_num && toks.get(i + 1).is_some_and(|u| unit(u))) || t == "duration_ms" {
                words.push("<t>");
                i += 1;
            } else {
                words.push(t);
            }
            i += 1;
        }
        if !words.is_empty() {
            lines.push(words.join(" "));
        }
    }
    lines.join("\n")
}

/// The check's output says the tests it was asked to run do not exist (a test
/// module or file not found, nothing collected), as opposed to tests that ran
/// and failed.
pub(crate) fn check_found_no_tests(out: &str) -> bool {
    let o = out.to_ascii_lowercase();
    [
        "failed to import test module",
        "unittest.loader._failedtest",
        "could not find '",
        "cannot find module",
        "err_module_not_found",
        "file or directory not found",
        "no tests ran",
        "collected 0 items",
        "no test files",
        "no test target named",
        "0 tests, 0 assertions",
    ]
    .iter()
    .any(|p| o.contains(p))
}

/// Lock-free refresh from an already-landed snapshot commit in `repo`:
/// runs incremental AST indexing and pairwise region checks outside `shared.lock()`,
/// short-circuiting unchanged snapshots and single-flighting base revision indexing.
pub fn refresh_from_snapshot_unlocked(
    shared: &Shared,
    agent: &str,
    snap_commit: &str,
    force_publish: bool,
) -> Result<()> {
    let needed_revs = {
        let mut st = shared.lock().expect("state");
        let a = st.agents.get(agent).context("unknown agent")?;
        if a.last_indexed.as_ref() == Some(&(a.base.clone(), snap_commit.to_owned(), a.merged_revs.len())) {
            if force_publish {
                st.flush_publish(agent);
            }
            return Ok(());
        }
        let mut revs = Vec::new();
        for rev in std::iter::once(a.base.as_str())
            .chain(std::iter::once(st.base.as_str()))
            .chain(a.merged_revs.values().map(String::as_str))
        {
            if !st.revisions.contains_key(rev) && !revs.iter().any(|r| r == rev) {
                revs.push(rev.to_owned());
            }
        }
        revs
    };
    for rev in needed_revs {
        let _ = get_or_build_revision_unlocked(shared, &rev);
    }
    let mut inputs = {
        let st = shared.lock().expect("state");
        let mut inp = st.collect_refresh_inputs(agent)?;
        inp.my_cached_commits = st.commits_since_base_cache.get(snap_commit).cloned();
        inp
    };
    inputs.precomputed_snap = Some(snap_commit.to_owned());
    let computed = compute_refresh(inputs)?;
    let run_regions = {
        let mut st = shared.lock().expect("state");
        st.apply_computed_refresh(agent, force_publish, computed);
        st.regions && st.mode == Mode::Enforce
    };
    if run_regions {
        crate::regions::after_edit_unlocked(shared, agent);
    }
    Ok(())
}

/// One round of the coherence pass after agents finished (`run`'s resume
/// loop): each agent that something new concerns (`State::needs_resume`); in
/// lean mode the finish gate runs on its behalf first, and the agent is
/// resumed only if the gate holds it, with the gate's reason. Agents without
/// a session id are not resumed. Those returned are marked running again.
/// Agents still running are skipped. Enforce mode only.
pub fn resume_due(shared: &Shared, round: u32) -> Vec<Resume> {
    let mut resumes = Vec::new();
    let mut st = shared.lock().expect("state");
    if st.mode != Mode::Enforce {
        return resumes;
    }
    let lean = st.lean;
    // Only agents that are not working (others may still be).
    let names: Vec<String> = st
        .agents
        .values()
        .filter(|a| a.status != Status::Running)
        .map(|a| a.name.clone())
        .collect();
    for n in names {
        if let Some(msg) = st.needs_resume(&n) {
            let sid = st.agents.get(&n).and_then(|a| a.session_id.clone()).unwrap_or_default();
            // Lean: first ask the finish gate on the agent's
            // behalf. It merges the changed contract's finished
            // code, re-checks the call sites and runs the
            // acceptance check; the agent is resumed only if the
            // gate holds it, with the gate's reason.
            let msg = if lean {
                drop(st);
                let (out, _) = handle(shared, &n, "Stop", &json!({ "session_id": sid }));
                st = shared.lock().expect("state");
                if out.trim().is_empty() {
                    st.log("contract_resume_skipped", json!({ "agent": n, "round": round }));
                    if let Some(a) = st.agents.get_mut(&n) {
                        a.status = Status::Finished;
                    }
                    st.notify_gate_waiters();
                    continue;
                }
                let reason = serde_json::from_str::<Value>(&out)
                    .ok()
                    .and_then(|v| v.get("reason").and_then(Value::as_str).map(str::to_owned))
                    .unwrap_or_default();
                if reason.is_empty() {
                    msg
                } else {
                    format!("{msg}\n{reason}")
                }
            } else {
                msg
            };
            if !sid.is_empty() {
                if let Some(a) = st.agents.get_mut(&n) {
                    a.status = Status::Running;
                }
                st.log("resume", json!({ "agent": n, "round": round }));
                resumes.push(Resume {
                    agent: n,
                    session_id: sid,
                    message: msg,
                });
            }
        }
    }
    resumes
}

/// A finished agent to resume, and what to tell it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resume {
    pub agent: String,
    pub session_id: String,
    pub message: String,
}

#[cfg(test)]
mod fingerprint_tests {
    use super::check_fingerprint;

    #[test]
    fn same_failure_in_another_checkout_has_the_same_fingerprint() {
        let base = "ERROR: test_rsvp (unittest.loader._FailedTest.test_rsvp)\n  File \"/tmp/base-x1/tests/x.py\", line 3\nModuleNotFoundError: No module named 'tests.test_rsvp'\nRan 1 test in 0.000s\n# duration_ms 41.2\n";
        let mine = "ERROR: test_rsvp (unittest.loader._FailedTest.test_rsvp)\n  File \"/Users/a/wt/rsvp/tests/x.py\", line 3\nModuleNotFoundError: No module named 'tests.test_rsvp'\nRan 1 test in 0.002s\n# duration_ms 39.9\n";
        assert_eq!(check_fingerprint(base), check_fingerprint(mine));
    }

    #[test]
    fn a_different_failure_has_a_different_fingerprint() {
        let base = "ModuleNotFoundError: No module named 'tests.test_summary'\nRan 1 test in 0.000s\n";
        let mine = "ModuleNotFoundError: No module named 'server.guests'\nRan 1 test in 0.000s\n";
        assert_ne!(check_fingerprint(base), check_fingerprint(mine));
    }
}

struct PeerSpec {
    name: String,
    /// The check's owner's workspace: the check runs there.
    workspace: Arc<dyn Workspace>,
    head: String,
    cmd: String,
    passed_alone: bool,
    baseline_fails: BTreeSet<String>,
}

/// Module/package directory bucket for conservative peer-check filtering.
/// Returns `None` for root-level or shared config/manifest/test files (which
/// conservatively interact with every peer).
fn module_bucket(path: &str) -> Option<String> {
    let norm = path.replace('\\', "/");
    let parts: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() < 2 {
        return None;
    }
    let file_lower = parts.last()?.to_ascii_lowercase();
    if file_lower.contains("test")
        || file_lower.contains("spec")
        || file_lower == "makefile"
        || file_lower == "dockerfile"
        || [
            ".json", ".toml", ".yaml", ".yml", ".lock", ".cfg", ".ini", ".sh", ".mk", ".sql",
        ]
        .iter()
        .any(|ext| file_lower.ends_with(ext))
    {
        return None;
    }
    const CONTAINERS: &[&str] = &[
        "src", "packages", "apps", "services", "crates", "modules", "libs", "plugins", "internal", "cmd",
    ];
    if CONTAINERS.contains(&parts[0].to_ascii_lowercase().as_str()) && parts.len() >= 3 {
        Some(format!("{}/{}", parts[0], parts[1]))
    } else {
        Some(parts[0].to_owned())
    }
}

fn is_cross_stack_pair(a_buckets: &BTreeSet<String>, b_buckets: &BTreeSet<String>) -> bool {
    const FRONT: &[&str] = &["frontend", "client", "web", "ui", "app"];
    const BACK: &[&str] = &["backend", "server", "api", "service", "services"];
    let has = |buckets: &BTreeSet<String>, words: &[&str]| {
        buckets.iter().any(|b| {
            let l = b.to_ascii_lowercase();
            words
                .iter()
                .any(|w| l == *w || l.starts_with(&format!("{w}/")) || l.ends_with(&format!("/{w}")))
        })
    };
    (has(a_buckets, FRONT) && has(b_buckets, BACK)) || (has(a_buckets, BACK) && has(b_buckets, FRONT))
}

fn index_refs_any_file(
    ix: Option<&RepoIndex>,
    my_files: &BTreeSet<String>,
    other_files: &BTreeSet<String>,
    other_ix: Option<&RepoIndex>,
) -> bool {
    let (Some(ix), Some(other_ix)) = (ix, other_ix) else {
        return false;
    };
    let target_syms: BTreeSet<SymbolId> = other_files
        .iter()
        .filter_map(|p| other_ix.file(p))
        .flat_map(|fi| fi.symbols.iter().map(|s| s.id.clone()))
        .collect();
    if target_syms.is_empty() {
        return false;
    }
    for path in my_files {
        let Some(fi) = ix.file(path) else { continue };
        for r in &fi.refs {
            if let Some(sym) = ix.resolve(fi, r)
                && target_syms.contains(&sym)
            {
                return true;
            }
        }
    }
    false
}

/// Conservative check for whether `agent`'s diff could affect a finished peer's
/// distinct acceptance check. Returns `true` whenever there is any plausible
/// interaction (file overlap, shared module/package directory, root/config/test
/// edits, cross-stack frontend/backend pair, or cross-file symbol reference).
fn peers_may_interact(
    me_files: &BTreeSet<String>,
    me_ix: Option<&RepoIndex>,
    peer_files: &BTreeSet<String>,
    peer_ix: Option<&RepoIndex>,
) -> bool {
    if me_files.is_empty() || peer_files.is_empty() || !me_files.is_disjoint(peer_files) {
        return true;
    }
    let mut me_buckets = BTreeSet::new();
    for f in me_files {
        let Some(b) = module_bucket(f) else { return true };
        me_buckets.insert(b);
    }
    let mut peer_buckets = BTreeSet::new();
    for f in peer_files {
        let Some(b) = module_bucket(f) else { return true };
        peer_buckets.insert(b);
    }
    if !me_buckets.is_disjoint(&peer_buckets) || is_cross_stack_pair(&me_buckets, &peer_buckets) {
        return true;
    }
    index_refs_any_file(me_ix, me_files, peer_files, peer_ix)
        || index_refs_any_file(peer_ix, peer_files, me_files, me_ix)
}

/// Cross-agent acceptance regression gate (enforce mode): ensures that `agent`
/// does not break tests that already passed in a finished peer's `check`. When
/// a regression is detected, Seamlock merges that finished peer into `agent`'s
/// worktree so `agent` can see both features side-by-side and resolve the
/// semantic interference immediately.
fn peer_check_gate<'a>(
    shared: &'a Shared,
    mut st: std::sync::MutexGuard<'a, State>,
    agent: &str,
) -> (std::sync::MutexGuard<'a, State>, Option<String>) {
    if st.mode != Mode::Enforce || !st.contracts {
        return (st, None);
    }
    let Some(a) = st.agents.get(agent) else {
        return (st, None);
    };
    if a.peer_check_blocks >= MAX_PEER_CHECK_BLOCKS {
        return (st, None);
    }
    let wt = a.workspace.clone();
    let my_snap = a.snapshot.clone();
    let my_diff_files = if a.diff_files_from_base.is_empty() {
        a.touched_files.clone()
    } else {
        a.diff_files_from_base.clone()
    };
    let my_index = a.index.clone();
    let order = crate::run::merge_order(&st);
    #[allow(clippy::type_complexity)]
    let raw_candidates: Vec<(
        String,
        Arc<dyn Workspace>,
        String,
        Option<String>,
        String,
        bool,
        BTreeSet<String>,
        bool,
    )> = order
        .into_iter()
        .filter_map(|n| st.agents.get(&n))
        .filter(|p| p.name != agent && p.status == Status::Finished)
        .filter_map(|p| {
            let cmd = p.check.clone()?;
            let (passed_alone, baseline) = p.check_baseline.clone()?;
            let peer_diff = if p.diff_files_from_base.is_empty() {
                &p.touched_files
            } else {
                &p.diff_files_from_base
            };
            let interacts = peers_may_interact(&my_diff_files, my_index.as_ref(), peer_diff, p.index.as_ref());
            Some((
                p.name.clone(),
                p.workspace.clone(),
                p.branch.clone(),
                p.snapshot.clone(),
                cmd,
                passed_alone,
                baseline,
                interacts,
            ))
        })
        .collect();
    // On large multi-module repos (>4 finished peers with distinct checks), skip
    // running unrelated modules' distinct checks while still keeping every peer
    // whose check command is shared with an interacting peer.
    let interacting_cmds: BTreeSet<String> = raw_candidates.iter().filter(|c| c.7).map(|c| c.4.clone()).collect();
    let distinct_cmds: BTreeSet<&str> = raw_candidates.iter().map(|c| c.4.as_str()).collect();
    let filter_unrelated = raw_candidates.len() > 4 && distinct_cmds.len() > 1;
    let candidates: Vec<_> = raw_candidates
        .into_iter()
        .filter(|c| !filter_unrelated || c.7 || interacting_cmds.contains(&c.4))
        .map(|(n, w, b, s, cmd, pa, bl, _)| (n, w, b, s, cmd, pa, bl))
        .collect();
    if candidates.is_empty() {
        return (st, None);
    }
    let repo = st.repo.clone();
    let base_commit = st.base.clone();
    drop(st);

    let Ok(me) = (if wt.local_path().is_none() {
        my_snap.map(Ok).unwrap_or_else(|| wt.snapshot(&repo))
    } else {
        wt.snapshot(&repo)
    }) else {
        return (shared.lock().expect("state"), None);
    };
    let specs: Vec<PeerSpec> = std::thread::scope(|scope| {
        let handles: Vec<_> = candidates
            .into_iter()
            .map(|(name, p_wt, branch, snap, cmd, passed_alone, baseline_fails)| {
                let repo = &repo;
                scope.spawn(move || {
                    let existing = repo.rev_parse(&branch).ok();
                    let needs_commit =
                        p_wt.local_path().is_some() || existing.is_none() || (snap.is_some() && snap != existing);
                    if needs_commit {
                        let _ = p_wt.commit_if_dirty(repo, &format!("agent {name}: work committed by seamlock"));
                    }
                    repo.rev_parse(&branch).ok().map(|head| PeerSpec {
                        name,
                        workspace: p_wt,
                        head,
                        cmd,
                        passed_alone,
                        baseline_fails,
                    })
                })
            })
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok().flatten()).collect()
    });
    if specs.is_empty() {
        return (shared.lock().expect("state"), None);
    }

    // Build virtual union of finished peers (`peers_only`) and `peers_only + me` (`with_me`).
    let mut peers_only = base_commit;
    for sp in &specs {
        if let Ok(Some(m)) = repo.virtual_merge_union(&peers_only, &sp.head, &crate::regions::verify_union) {
            peers_only = m;
        }
    }
    let Some(with_me) = repo
        .virtual_merge_union(&peers_only, &me, &crate::regions::verify_union)
        .ok()
        .flatten()
    else {
        return (shared.lock().expect("state"), None);
    };

    // Group finished peers by identical check command so shared project-wide
    // test suites run ONCE on `with_me` (and at most once on `peers_only`)
    // instead of repeating N identical executions. Distinct commands still run
    // in parallel across peers' workspaces.
    let mut cmd_order: Vec<String> = Vec::new();
    let mut cmd_groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, sp) in specs.iter().enumerate() {
        let entry = cmd_groups.entry(sp.cmd.clone()).or_insert_with(|| {
            cmd_order.push(sp.cmd.clone());
            Vec::new()
        });
        entry.push(idx);
    }
    let groups: Vec<(String, Vec<usize>)> = cmd_order
        .into_iter()
        .filter_map(|cmd| cmd_groups.remove(&cmd).map(|idxs| (cmd, idxs)))
        .collect();

    let timeout = crate::shell::check_timeout();
    let culprits: Vec<(String, String, String, Vec<String>, String)> = std::thread::scope(|scope| {
        let handles: Vec<_> = groups
            .iter()
            .map(|(cmd, idxs)| {
                let repo = &repo;
                let with_me = &with_me;
                let peers_only = &peers_only;
                let specs = &specs;
                scope.spawn(move || {
                    let runner = &specs[idxs[0]];
                    let Ok(out) = runner.workspace.run_at(repo, with_me, cmd, timeout) else {
                        return Vec::new();
                    };
                    if out.ok {
                        return Vec::new();
                    }
                    let text = out.output;
                    let fails_merged = crate::together::failing_tests(&text);
                    let mut group_hits: Vec<(usize, BTreeSet<String>)> = Vec::new();
                    for &idx in idxs {
                        let sp = &specs[idx];
                        let regressed: BTreeSet<String> = if !fails_merged.is_empty() {
                            fails_merged.difference(&sp.baseline_fails).cloned().collect()
                        } else if sp.passed_alone {
                            ["(acceptance check failed when merged with your changes)".to_owned()].into()
                        } else {
                            BTreeSet::new()
                        };
                        if !regressed.is_empty() {
                            group_hits.push((idx, regressed));
                        }
                    }
                    if group_hits.is_empty() {
                        return Vec::new();
                    }
                    // Confirm `peers_only` (without `me`) did not already fail these tests,
                    // memoised per `(peers_only, cmd)` across all peers sharing `cmd`.
                    let cache_key = (String::new(), peers_only.to_owned(), cmd.clone());
                    let cached_pre = shared
                        .lock()
                        .expect("state")
                        .peer_only_check_cache
                        .get(&cache_key)
                        .cloned();
                    let pre_fails = match cached_pre {
                        Some(v) => v,
                        None => {
                            let computed: Vec<String> = match runner.workspace.run_at(repo, peers_only, cmd, timeout) {
                                Ok(p_out) if !p_out.ok => {
                                    crate::together::failing_tests(&p_out.output).into_iter().collect()
                                }
                                _ => Vec::new(),
                            };
                            let mut st = shared.lock().expect("state");
                            if st.peer_only_check_cache.len() >= 512 {
                                st.peer_only_check_cache.clear();
                            }
                            st.peer_only_check_cache.insert(cache_key, computed.clone());
                            computed
                        }
                    };
                    let mut out_culprits = Vec::new();
                    for (idx, mut regressed) in group_hits {
                        for pre in &pre_fails {
                            regressed.remove(pre);
                        }
                        if !regressed.is_empty() {
                            let sp = &specs[idx];
                            out_culprits.push((
                                sp.name.clone(),
                                sp.head.clone(),
                                sp.cmd.clone(),
                                regressed.into_iter().collect(),
                                text.clone(),
                            ));
                        }
                    }
                    out_culprits
                })
            })
            .collect();
        handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
    });

    if culprits.is_empty() {
        return (shared.lock().expect("state"), None);
    }

    // Batch-merge ALL regressed peers' finished branches into `agent`'s worktree
    // outside `State`'s mutex so other agents' hooks are never stalled.
    let mut merged_peers: Vec<String> = Vec::new();
    let mut merged_entries: Vec<(String, String)> = Vec::new();
    let mut any_merged = false;
    let mut current_me = me;
    for (peer_name, peer_head, _, _, _) in &culprits {
        if repo.is_ancestor(peer_head, &current_me) {
            merged_peers.push(peer_name.clone());
            continue;
        }
        let _ = wt.commit_if_dirty(
            &repo,
            &format!("seamlock: checkpoint of {agent} before peer-regression merge"),
        );
        let msg = format!("seamlock: merge {peer_name} into {agent} to resolve peer regression");
        let res = match wt.merge_into(&repo, peer_head, &msg) {
            Ok(m) if m.clean => Ok(m),
            Ok(m) => wt.merge_into_union(
                &repo,
                peer_head,
                &msg,
                &m.conflicted_files,
                true,
                &crate::regions::verify_union,
            ),
            Err(e) => Err(e),
        };
        if let Ok(m) = res
            && m.clean
        {
            any_merged = true;
            merged_peers.push(peer_name.clone());
            merged_entries.push((peer_name.clone(), peer_head.clone()));
            if let Ok(s) = wt.snapshot(&repo) {
                current_me = s;
            }
        }
    }

    st = shared.lock().expect("state");
    for (peer_name, peer_head) in &merged_entries {
        if let Some(cur_base) = st.agents.get(agent).map(|a| a.base.clone()) {
            let new_base = st.advance_base(&cur_base, peer_head);
            if let Some(a) = st.agents.get_mut(agent) {
                a.base = new_base;
                a.merged_producers.insert(peer_name.clone());
                a.merged_revs.insert(peer_name.clone(), peer_head.clone());
                a.stats.merges.push(peer_name.clone());
            }
        }
    }
    if any_merged {
        drop(st);
        let _ = refresh_unlocked(shared, agent, true);
        st = shared.lock().expect("state");
    }
    if let Some(a) = st.agents.get_mut(agent) {
        a.peer_check_blocks += 1;
        a.stats.gate_blocks += 1;
        a.check_failures = None;
    }
    let peer_names: Vec<&str> = culprits.iter().map(|(n, ..)| n.as_str()).collect();
    let total_regressed: usize = culprits.iter().map(|(_, _, _, r, _)| r.len()).sum();
    st.log(
        "stop",
        json!({
            "agent": agent,
            "decision": "block",
            "reason": "peer_check_regression",
            "peer": peer_names[0],
            "peers": peer_names,
            "regressed": total_regressed,
            "merged_peer": !merged_peers.is_empty(),
            "merged_peers": merged_peers,
        }),
    );

    let mut reason = if culprits.len() == 1 {
        let (peer_name, _, _, regressed, _) = &culprits[0];
        format!(
            "[seamlock] peer regression: finished agent `{peer_name}` passed these tests on its own branch, \
             but your changes break them when integrated ({} regressed):\n",
            regressed.len()
        )
    } else {
        format!(
            "[seamlock] peer regression: your changes break tests from {} finished peers when integrated \
             ({total_regressed} regressed total) — fix all of them in this turn:\n",
            culprits.len()
        )
    };
    let excerpt_lines = if culprits.len() == 1 { 30 } else { 15 };
    let mut peer_cmds: Vec<String> = Vec::new();
    for (peer_name, _, peer_cmd, regressed, out_text) in &culprits {
        if culprits.len() > 1 {
            reason.push_str(&format!(
                "\nPeer `{peer_name}` ({} regressed, check `{peer_cmd}`):\n",
                regressed.len()
            ));
        }
        for t in regressed.iter().take(15) {
            reason.push_str(&format!("  {t}\n"));
        }
        if regressed.len() > 15 {
            reason.push_str(&format!("  ... and {} more\n", regressed.len() - 15));
        }
        reason.push_str(&format!(
            "Assertion details:\n{}\n",
            assertion_excerpt(out_text, excerpt_lines)
        ));
        if !peer_cmds.contains(peer_cmd) {
            peer_cmds.push(peer_cmd.clone());
        }
    }
    let cmds_text = peer_cmds
        .iter()
        .map(|c| format!("`{c}`"))
        .collect::<Vec<_>>()
        .join(", ");
    if !merged_peers.is_empty() {
        reason.push_str(&format!(
            "Seamlock has merged {}'s finished code into your worktree so you can see how their feature(s) work \
             alongside yours. Adapt your code so you do not overwrite or break their handlers/state, run {cmds_text} \
             AND your own check to verify all pass, then finish.",
            merged_peers
                .iter()
                .map(|p| format!("`{p}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    } else {
        reason.push_str(&format!(
            "Adapt your code so {cmds_text} and your own check all pass together, then finish."
        ));
    }
    (st, Some(reason))
}

fn finish_unlocked(shared: &Shared, st: std::sync::MutexGuard<'_, State>, agent: &str) {
    let Some((wt, repo, branch)) = st
        .agents
        .get(agent)
        .map(|a| (a.workspace.clone(), st.repo.clone(), a.branch.clone()))
    else {
        return;
    };
    drop(st);
    let _ = wt.commit_if_dirty(&repo, &format!("agent {agent}: work committed by seamlock"));
    let new_head = repo.rev_parse(&branch).ok();

    let mut st = shared.lock().expect("state");
    st.finishes += 1;
    st.passing_gen += 1;
    let seq = st.finishes;
    if let Some(a) = st.agents.get_mut(agent) {
        a.finish_seq = Some(seq);
        if let Some(h) = new_head {
            a.snapshot = Some(h);
        }
        a.status = Status::Finished;
    }
    st.file_owners.retain(|_, owner| owner != agent);
    st.dir.release(&AgentId::new(agent));
    let merged = st
        .agents
        .get(agent)
        .map(|a| a.merged_producers.clone())
        .unwrap_or_default();
    st.log("finished", json!({ "agent": agent, "seq": seq, "merged": merged }));
    st.notify_gate_waiters();
    announce_built_unlocked(shared, st, agent);
}

/// Tell the other agents what `agent`'s finished work adds (tables, routes,
/// public functions with signatures), so they reuse it instead of writing
/// their own copies, and keep it for `seamlock status` and Live Watch. Only
/// what is new: not announced by this agent before (an interactive session
/// finishes every turn) and not built by a teammate that finished earlier
/// (combines bring their work into this tree).
fn announce_built_unlocked(shared: &Shared, st: std::sync::MutexGuard<'_, State>, agent: &str) {
    let Some(a) = st.agents.get(agent) else { return };
    let Some(head) = a.snapshot.clone() else { return };
    let base = a.base.clone();
    let repo = st.repo.clone();
    let earlier: BTreeSet<String> = st.agents.values().flat_map(|o| o.built_items.iter().cloned()).collect();
    drop(st);
    let built = crate::built::built_between(&repo, &base, &head).without(&earlier);
    if built.is_empty() {
        return;
    }
    let lines = built.lines(6);
    let note = format!(
        "[seamlock] Agent `{agent}` finished work in files you are editing. It adds:\n  {}\nUse these instead of \
         writing your own versions. Seamlock merges their code into your worktree after you finish: do not wait for it \
         or copy it. If your feature needs one changed, change it on top of theirs.",
        lines.join("\n  ")
    );
    let mut st = shared.lock().expect("state");
    if let Some(a) = st.agents.get_mut(agent) {
        a.built_items.extend(built.items());
        a.built_all.extend(&built);
        a.built = a.built_all.lines(12);
        a.built_notes.push(note);
        a.built_files.extend(built.files.iter().cloned());
    }
    st.log("built", json!({ "agent": agent, "built": lines }));
}

/// Wait until a gate wakeup event advances `gate_notify` past `seen_gen`,
/// `deadline` elapses, or the 15s safety re-check interval expires — without
/// holding `State`'s mutex.
fn wait_for_gate_event(notify: &Arc<(Mutex<u64>, std::sync::Condvar)>, seen_gen: u64, deadline: Instant) {
    let now = Instant::now();
    if now >= deadline {
        return;
    }
    let until = now + deadline.saturating_duration_since(now).min(Duration::from_secs(15));
    let mut g = notify.0.lock().unwrap_or_else(|e| e.into_inner());
    while *g == seen_gen {
        let rem = until.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        let (guard, timeout) = notify.1.wait_timeout(g, rem).unwrap_or_else(|e| e.into_inner());
        g = guard;
        if timeout.timed_out() {
            break;
        }
    }
}

impl State {
    /// Just in time: a teammate's announcement reaches an agent when the agent
    /// edits a file that teammate's finished work changed, once. Agents working
    /// elsewhere are not told (every line in an agent's context is re-read on
    /// each later step).
    fn due_built_notes(&mut self, agent: &str) {
        let Some(me) = self.agents.get(agent) else { return };
        if me.status != Status::Running {
            return;
        }
        let editing: BTreeSet<&String> = me.modified_files.iter().chain(&me.added_files).collect();
        if editing.is_empty() {
            return;
        }
        let due: Vec<String> = self
            .agents
            .values()
            .filter(|o| o.name != agent && !o.built_notes.is_empty() && !self.same_workspace(agent, &o.name))
            .filter(|o| o.built_files.iter().any(|f| editing.contains(f)))
            .flat_map(|o| o.built_notes.iter().cloned())
            .filter(|n| !me.told_built.contains(n))
            .collect();
        if let Some(a) = self.agents.get_mut(agent) {
            for n in due {
                a.told_built.insert(n.clone());
                a.file_notes.push(n);
            }
        }
    }
}

fn stop(shared: &Shared, agent: &str, input: &Value) -> (String, i32) {
    let out = stop_gate(shared, agent, input);
    // Finished or sent back: whoever waited for this finish looks again.
    let mut st = shared.lock().expect("state");
    if st.passing.remove(agent) {
        st.notify_gate_waiters();
    }
    out
}

fn stop_gate(shared: &Shared, agent: &str, input: &Value) -> (String, i32) {
    {
        let mut st = shared.lock().expect("state");
        if !st.agents.contains_key(agent) {
            return (String::new(), 0);
        }
        if let Some(sid) = input.get("session_id").and_then(Value::as_str)
            && let Some(a) = st.agents.get_mut(agent)
        {
            a.session_id = Some(sid.to_owned());
        }
    }
    if let Err(e) = refresh_unlocked(shared, agent, true) {
        let mut st = shared.lock().expect("state");
        st.log("error", json!({ "agent": agent, "error": e.to_string() }));
    }
    let (deadline, gate_notify) = {
        let mut st = shared.lock().expect("state");
        if st.mode != Mode::Enforce || !st.enforce_gate {
            let remaining = st.auto_ack(agent);
            st.log(
                "stop",
                json!({ "agent": agent, "would_block": !remaining.is_empty(), "stale": remaining.keys().collect::<Vec<_>>() }),
            );
            let (st, block) = check_gate(shared, st, agent);
            if let Some(reason) = block {
                return (json!({ "decision": "block", "reason": reason }).to_string(), 0);
            }
            finish_unlocked(shared, st, agent);
            return (String::new(), 0);
        }
        // Finish without waiting: no wait at all (the deadline has already passed).
        let dl = if st.finish_without_waiting {
            Instant::now()
        } else {
            Instant::now() + st.max_wait
        };
        (dl, st.gate_notify.clone())
    };

    loop {
        let mut st = shared.lock().expect("state");
        let seen_gen = st.gate_gen();
        // Re-established below only if this agent keeps waiting.
        st.waiting.remove(agent);
        // Liveness: Seamlock never holds an agent forever. After MAX_GATE_BLOCKS
        // blocks the agent may finish; the integration check reports the rest.
        if st
            .agents
            .get(agent)
            .is_some_and(|a| a.stats.gate_blocks >= MAX_GATE_BLOCKS)
        {
            st.log(
                "stop",
                json!({ "agent": agent, "decision": "allow", "reason": "block_limit" }),
            );
            finish_unlocked(shared, st, agent);
            return (String::new(), 0);
        }

        // Baseline B3 (`--file-leases`): wait for or block on active file locks.
        if st.file_leases
            && let Some(wt_snap) = st.agents.get(agent).and_then(|a| a.snapshot.clone())
        {
            let base = st.agents[agent].base.clone();
            let modified: Vec<String> = st
                .repo
                .changed_files(&base, &wt_snap)
                .unwrap_or_default()
                .into_iter()
                .map(|c| c.path)
                .collect();
            let locked: Vec<(String, String)> = modified
                .into_iter()
                .filter_map(|f| {
                    let owner = st.file_owners.get(&f)?;
                    (owner != agent).then(|| (f, owner.clone()))
                })
                .collect();
            if !locked.is_empty() {
                let owners: BTreeSet<String> = locked
                    .iter()
                    .map(|(_, o)| o.clone())
                    .filter(|o| st.may_wait(agent, o))
                    .collect();
                if !owners.is_empty() && Instant::now() < deadline {
                    st.waiting.insert(agent.to_owned(), owners.clone());
                    st.log("wait", json!({ "agent": agent, "for": owners, "reason": "file_lease" }));
                    drop(st);
                    wait_for_gate_event(&gate_notify, seen_gen, deadline);
                    continue;
                }
                if let Some(a) = st.agents.get_mut(agent) {
                    a.stats.gate_blocks += 1;
                }
                let list: Vec<String> = locked.iter().map(|(f, o)| format!("`{f}` (locked by `{o}`)")).collect();
                let reason = format!(
                    "[seamlock] Exclusive file leases are held on: {}. Restore those files or wait until their owner finishes.",
                    list.join(", ")
                );
                return (json!({ "decision": "block", "reason": reason }).to_string(), 0);
            }
        }

        // A merge with conflict markers is in progress: finish it first.
        if (st.peer_merge || st.regions) && st.agents.get(agent).is_some_and(|a| a.pending_peer.is_some()) {
            let (guard, maybe_reason) = finish_pending_merge_unlocked(shared, st, agent);
            st = guard;
            if let Some(reason) = maybe_reason {
                if let Some(a) = st.agents.get_mut(agent) {
                    a.stats.gate_blocks += 1;
                }
                return (json!({ "decision": "block", "reason": reason }).to_string(), 0);
            }
        }
        let (remaining, gate_open) = if st.contracts {
            let remaining = st.auto_ack(agent);
            let open = st.dir.finish_gate(&AgentId::new(agent)).is_open();
            (remaining, open)
        } else {
            (BTreeMap::new(), true)
        };
        if remaining.is_empty() && gate_open {
            match st.file_existence_gate(agent) {
                FileExistenceGate::Clear => {}
                FileExistenceGate::Wait { owners, reason } => {
                    let waitable: BTreeSet<String> = owners.iter().filter(|o| st.may_wait(agent, o)).cloned().collect();
                    let now = Instant::now();
                    if !waitable.is_empty() && now < deadline {
                        st.waiting.insert(agent.to_owned(), waitable);
                        st.log(
                            "wait",
                            json!({ "agent": agent, "for": owners, "reason": "file_existence" }),
                        );
                        drop(st);
                        wait_for_gate_event(&gate_notify, seen_gen, deadline);
                        continue;
                    }
                    let waited = !waitable.is_empty();
                    let can_silent_wait = st.silent_waits && waited;
                    if let Some(a) = st.agents.get_mut(agent)
                        && !can_silent_wait
                    {
                        a.stats.gate_blocks += 1;
                    }
                    st.log(
                        "stop",
                        json!({ "agent": agent, "decision": "block", "reason": "file_existence_owner_running", "owners": owners }),
                    );
                    return (
                        json!({ "decision": "block", "reason": reason, "wait": waited }).to_string(),
                        0,
                    );
                }
                FileExistenceGate::Block { kind, reason } => {
                    if let Some(a) = st.agents.get_mut(agent) {
                        a.stats.gate_blocks += 1;
                    }
                    st.log(
                        "stop",
                        json!({ "agent": agent, "decision": "block", "reason": "file_existence_conflict", "kind": kind }),
                    );
                    return (json!({ "decision": "block", "reason": reason }).to_string(), 0);
                }
            }
            if st.regions {
                let passing_gen = st.passing_gen;
                let (guard, gate_outcome) = crate::regions::gate_unlocked(shared, st, agent, Instant::now() < deadline);
                st = guard;
                match gate_outcome {
                    // A teammate started or completed its finish meanwhile, and
                    // was not compared with as such: look again, so that of two
                    // colliding agents one always sees the other's work.
                    crate::regions::Gate::Clear if st.passing_gen != passing_gen => continue,
                    crate::regions::Gate::Clear => {
                        st.passing.insert(agent.to_owned());
                        st.passing_gen += 1;
                    }
                    // Finish without waiting: the owner is still working; this agent
                    // finishes now and the owner's version reaches it when the
                    // owner finishes (`needs_resume` → `resume_due`).
                    crate::regions::Gate::Wait(owners, _) if st.finish_without_waiting => {
                        st.log("region_deferred", json!({ "agent": agent, "owners": owners }));
                    }
                    crate::regions::Gate::Wait(owners, text) => {
                        // Never wait for an owner that is itself waiting for us.
                        let waitable: BTreeSet<String> =
                            owners.iter().filter(|o| st.may_wait(agent, o)).cloned().collect();
                        if !waitable.is_empty() && Instant::now() < deadline {
                            st.waiting.insert(agent.to_owned(), waitable);
                            st.log("wait", json!({ "agent": agent, "for": owners, "reason": "region" }));
                            drop(st);
                            wait_for_gate_event(&gate_notify, seen_gen, deadline);
                            continue;
                        }
                        let waited = !waitable.is_empty();
                        let can_silent_wait = st.silent_waits && waited;
                        if let Some(a) = st.agents.get_mut(agent)
                            && !can_silent_wait
                        {
                            a.stats.gate_blocks += 1;
                        }
                        st.log(
                            "stop",
                            json!({ "agent": agent, "decision": "block", "reason": "region_owner_running", "owners": owners }),
                        );
                        return (
                            json!({ "decision": "block", "reason": text, "wait": waited }).to_string(),
                            0,
                        );
                    }
                    crate::regions::Gate::Block(text) => {
                        if let Some(a) = st.agents.get_mut(agent) {
                            a.stats.gate_blocks += 1;
                        }
                        return (json!({ "decision": "block", "reason": text }).to_string(), 0);
                    }
                    // Each finished owner hands over at most once: bounded
                    // progress, so it does not count toward MAX_GATE_BLOCKS.
                    // Reset `check_failures` because the worktree just received
                    // a peer's code, so the next check evaluates a new codebase.
                    crate::regions::Gate::Handoff(h) => {
                        let text = h.text.clone();
                        // Lean: the merge is verified by the agent's own
                        // acceptance check instead of an agent turn.
                        if st.lean {
                            let (guard, verdict) = lean_handoff(shared, st, agent, &h);
                            st = guard;
                            match verdict {
                                LeanHandoff::Silent => {
                                    drop(st);
                                    continue;
                                }
                                LeanHandoff::Turn(extra) => {
                                    st.log(
                                        "stop",
                                        json!({ "agent": agent, "decision": "block", "reason": "region_handoff" }),
                                    );
                                    return (
                                        json!({ "decision": "block", "reason": format!("{text}{extra}") }).to_string(),
                                        0,
                                    );
                                }
                            }
                        }
                        if let Some(a) = st.agents.get_mut(agent) {
                            a.check_failures = None;
                        }
                        st.log(
                            "stop",
                            json!({ "agent": agent, "decision": "block", "reason": "region_handoff" }),
                        );
                        return (json!({ "decision": "block", "reason": text }).to_string(), 0);
                    }
                }
            }
            if st.peer_merge {
                let (guard, maybe_reason) = integrate_peers_unlocked(shared, st, agent);
                st = guard;
                if let Some(reason) = maybe_reason {
                    if let Some(a) = st.agents.get_mut(agent) {
                        a.stats.gate_blocks += 1;
                        a.check_failures = None;
                    }
                    return (json!({ "decision": "block", "reason": reason }).to_string(), 0);
                }
            }
            let (guard, block) = check_gate(shared, st, agent);
            st = guard;
            if let Some(reason) = block {
                return (json!({ "decision": "block", "reason": reason }).to_string(), 0);
            }
            let (guard, block) = peer_check_gate(shared, st, agent);
            st = guard;
            if let Some(reason) = block {
                return (json!({ "decision": "block", "reason": reason }).to_string(), 0);
            }
            if st.type_check
                && let Some(wt) = st.agents[agent].worktree().map(Path::to_path_buf)
            {
                // Tier-2 diff-against-base native type check (outside the state mutex).
                let (repo, base_rev) = (st.repo.clone(), st.base.clone());
                drop(st);
                let tc = crate::typecheck::run_type_check_diff(&repo, &base_rev, &wt);
                st = shared.lock().expect("state");
                if let Some(res) = tc
                    && res.available
                    && !res.ok
                {
                    if let Some(a) = st.agents.get_mut(agent) {
                        a.stats.gate_blocks += 1;
                    }
                    let shown: Vec<String> = res.diagnostics.iter().take(15).cloned().collect();
                    st.log(
                        "type_check",
                        json!({
                            "agent": agent,
                            "tool": res.tool,
                            "new_errors": res.diagnostics.len(),
                            "preexisting": res.preexisting_count,
                        }),
                    );
                    st.log(
                        "stop",
                        json!({ "agent": agent, "decision": "block", "reason": "type_check", "tool": res.tool }),
                    );
                    let pre_note = if res.preexisting_count > 0 {
                        format!(" ({} pre-existing on base ignored)", res.preexisting_count)
                    } else {
                        String::new()
                    };
                    let reason = format!(
                        "[seamlock] Tier-2 type check (`{}`) found {} new error(s){pre_note}:\n{}\n\
                         Fix these type errors, re-run tests, then finish.",
                        res.tool,
                        res.diagnostics.len(),
                        shown.join("\n")
                    );
                    return (json!({ "decision": "block", "reason": reason }).to_string(), 0);
                }
            }
            if let Some(cmd) = st.together.clone() {
                // Fails together: snapshot, peer commit, and test check all run
                // outside the state lock so other agents' hooks are not delayed.
                let (wt, repo, my_snap) = (
                    st.agents[agent].workspace.clone(),
                    st.repo.clone(),
                    st.agents[agent].snapshot.clone(),
                );
                let affected = st.agents.get(agent).and_then(|a| {
                    a.index
                        .as_ref()
                        .map(|ix| ix.affected_tests(&BTreeSet::new(), &a.touched_files))
                });
                let order = crate::run::merge_order(&st);
                #[allow(clippy::type_complexity)]
                let finished: Vec<(String, Arc<dyn Workspace>, String, Option<String>)> = order
                    .into_iter()
                    .filter_map(|name| st.agents.get(&name))
                    .filter(|p| p.name != agent && p.status == Status::Finished)
                    .map(|p| {
                        (
                            p.name.clone(),
                            p.workspace.clone(),
                            p.branch.clone(),
                            p.snapshot.clone(),
                        )
                    })
                    .collect();
                drop(st);
                let me = if wt.local_path().is_none()
                    && let Some(s) = my_snap
                {
                    s
                } else {
                    wt.snapshot(&repo).unwrap_or_default()
                };
                let mut peers = Vec::new();
                for (name, p_wt, branch, p_snap) in finished {
                    let existing = repo.rev_parse(&branch).ok();
                    let needs_commit =
                        p_wt.local_path().is_some() || existing.is_none() || (p_snap.is_some() && p_snap != existing);
                    if needs_commit {
                        let _ = p_wt.commit_if_dirty(&repo, &format!("agent {name}: work committed by seamlock"));
                    }
                    if let Ok(h) = repo.rev_parse(&branch) {
                        peers.push((name, h));
                    }
                }
                let key = format!("{me}:{peers:?}");
                st = shared.lock().expect("state");
                let cached = st
                    .together_cache
                    .get(agent)
                    .filter(|(k, _)| *k == key)
                    .map(|(_, v)| v.clone());
                let verdict = match cached {
                    Some(v) => v,
                    None if me.is_empty() => crate::together::Verdict::Skipped("no snapshot".into()),
                    None => {
                        drop(st);
                        let v = crate::together::check_with_affected(&repo, &cmd, &me, &peers, affected.as_ref());
                        st = shared.lock().expect("state");
                        st.together_cache.insert(agent.to_owned(), (key, v.clone()));
                        v
                    }
                };
                match &verdict {
                    crate::together::Verdict::FailsTogether { tests, culprits, .. } => {
                        let text = crate::together::render(&st.repo, &st.base, &peers, &verdict);
                        if let Some(a) = st.agents.get_mut(agent) {
                            a.stats.gate_blocks += 1;
                        }
                        st.log(
                            "stop",
                            json!({ "agent": agent, "decision": "block", "reason": "fails_together", "tests": tests, "culprits": culprits }),
                        );
                        return (json!({ "decision": "block", "reason": text }).to_string(), 0);
                    }
                    crate::together::Verdict::Skipped(why) => {
                        st.log("together_skipped", json!({ "agent": agent, "why": why }));
                    }
                    crate::together::Verdict::Clean => {
                        st.log("together_clean", json!({ "agent": agent, "peers": peers.len() }));
                    }
                }
            }
            st.log("stop", json!({ "agent": agent, "decision": "allow" }));
            finish_unlocked(shared, st, agent);
            return (String::new(), 0);
        }

        // Producers of the contracts this agent is stale on, plus active
        // owners of contended/duplicate symbols.
        let gate_state = st.dir.finish_gate(&AgentId::new(agent));
        let mut producers: BTreeSet<String> = remaining
            .keys()
            .filter_map(|s| st.dir.published_by(s).map(|p| p.0.clone()))
            .filter(|p| p != agent)
            .collect();
        for b in &gate_state.blockers {
            if let seamlock_core::Blocker::Contended { owner: Some(o), .. } = b
                && o.0 != agent
            {
                producers.insert(o.0.clone());
            }
        }
        let unmerged: Vec<String> = producers
            .iter()
            .filter(|p| !st.agents[agent].merged_producers.contains(*p))
            .cloned()
            .collect();
        let running: Vec<String> = unmerged
            .iter()
            .filter(|p| st.agents.get(*p).is_some_and(|a| a.status == Status::Running))
            .cloned()
            .collect();

        if !running.is_empty() {
            // Never wait for a producer that is itself waiting for us: adapt to
            // the contract as published instead (below).
            let waitable: BTreeSet<String> = running.iter().filter(|p| st.may_wait(agent, p)).cloned().collect();
            let all_stale = gate_state
                .blockers
                .iter()
                .all(|b| matches!(b, seamlock_core::Blocker::Stale { .. }));
            if !waitable.is_empty() && Instant::now() < deadline && all_stale {
                st.log("wait", json!({ "agent": agent, "for": running }));
                st.waiting.insert(agent.to_owned(), waitable);
                drop(st);
                wait_for_gate_event(&gate_notify, seen_gen, deadline);
                continue;
            }
            let conforming: Vec<SymbolId> = remaining
                .iter()
                .filter(|(s, problems)| {
                    problems.is_empty() && st.dir.published_by(s).is_some_and(|p| running.contains(&p.0))
                })
                .map(|(s, _)| s.clone())
                .collect();
            if !conforming.is_empty() {
                for s in &conforming {
                    st.dir.acknowledge(&AgentId::new(agent), s);
                    st.log("ack", json!({ "agent": agent, "symbol": s, "producer_running": true }));
                }
                continue;
            }
            // Finish without waiting: one nudge to adapt to what the teammate published
            // so far; after that the agent finishes, and is reopened only if
            // the teammate's final contract breaks its code (`resume_due`).
            if !remaining.is_empty() && st.finish_without_waiting && st.producer_nudged.contains(agent) {
                let syms: Vec<SymbolId> = remaining.keys().cloned().collect();
                for s in &syms {
                    st.dir.acknowledge(&AgentId::new(agent), s);
                    st.log(
                        "ack",
                        json!({ "agent": agent, "symbol": s, "producer_running": true, "deferred": true }),
                    );
                }
                continue;
            }
            if !remaining.is_empty() {
                let mut reason = format!(
                    "[seamlock] {} changed contracts your code depends on and is still working, so Seamlock cannot merge \
                     their code yet. Do not wait, poll or schedule anything for them: adapt your own call sites to the \
                     contracts as published now, run the tests, and finish. Seamlock merges their code later.\n",
                    running.join(", ")
                );
                for (s, problems) in &remaining {
                    let now = st
                        .dir
                        .published_contract(s)
                        .map(|c| c.map(|c| c.display.clone()).unwrap_or_else(|| "(removed)".into()))
                        .unwrap_or_default();
                    reason.push_str(&format!("  {s} is now: {now}\n"));
                    for p in problems {
                        reason.push_str(&format!("    {p}\n"));
                    }
                }
                let waited = !waitable.is_empty() && all_stale;
                let can_silent_wait = st.silent_waits && waited;
                // The one nudge does not use up the agent's turn budget.
                let nudge = st.finish_without_waiting;
                if nudge {
                    st.producer_nudged.insert(agent.to_owned());
                }
                if let Some(a) = st.agents.get_mut(agent)
                    && !can_silent_wait
                    && !nudge
                {
                    a.stats.gate_blocks += 1;
                }
                st.log(
                    "stop",
                    json!({ "agent": agent, "decision": "block", "reason": "producer_running" }),
                );
                return (
                    json!({ "decision": "block", "reason": reason, "wait": waited }).to_string(),
                    0,
                );
            }
        }

        // Merge finished stale-contract producers (not duplicate-symbol owners
        // while we still define a duplicate copy!) into the agent's worktree.
        let stale_producers: Vec<String> = remaining
            .keys()
            .filter_map(|s| st.dir.published_by(s).map(|p| p.0.clone()))
            .filter(|p| {
                p != agent && {
                    let head = st
                        .agents
                        .get(p)
                        .and_then(|a| st.repo.rev_parse(&a.branch).ok())
                        .unwrap_or_default();
                    !st.has_latest(agent, p, &head)
                }
            })
            .filter(|p| st.agents.get(p).is_some_and(|a| a.status == Status::Finished))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

        let mut merge_notes = Vec::new();
        for p in &stale_producers {
            let Some((wt, base, repo, peer_merge)) = st
                .agents
                .get(agent)
                .map(|a| (a.workspace.clone(), a.base.clone(), st.repo.clone(), st.peer_merge))
            else {
                break;
            };
            let Some((p_branch, p_wt, p_snap)) = st
                .agents
                .get(p)
                .map(|x| (x.branch.clone(), x.workspace.clone(), x.snapshot.clone()))
            else {
                continue;
            };
            drop(st);
            let existing = repo.rev_parse(&p_branch).ok();
            let needs_commit =
                p_wt.local_path().is_some() || existing.is_none() || (p_snap.is_some() && p_snap != existing);
            let p_commit_err = if needs_commit {
                p_wt.commit_if_dirty(&repo, &format!("agent {p}: work committed by seamlock for merging"))
                    .err()
            } else {
                None
            };
            let p_head = match repo.rev_parse(&p_branch) {
                Ok(h) => h,
                Err(e) => {
                    st = shared.lock().expect("state");
                    if let Some(ce) = p_commit_err {
                        st.log("error", json!({ "agent": p, "error": ce.to_string() }));
                    }
                    st.log("error", json!({ "agent": agent, "error": e.to_string() }));
                    continue;
                }
            };
            if peer_merge {
                let result = wt
                    .commit_if_dirty(&repo, &format!("seamlock: checkpoint of {agent} before merging {p}"))
                    .and_then(|pmh| {
                        wt.merge_keep_conflicts(&repo, &p_head, &format!("seamlock: merge {p} into {agent}"))
                            .map(|out| (pmh, out))
                    });
                st = shared.lock().expect("state");
                if let Some(ce) = p_commit_err {
                    st.log("error", json!({ "agent": p, "error": ce.to_string() }));
                }
                match result {
                    Ok((pmh, out)) if !out.clean => {
                        if let Some(a) = st.agents.get_mut(agent) {
                            a.merged_producers.insert(p.clone());
                            a.merged_revs.insert(p.clone(), p_head.clone());
                            a.stats.merges.push(p.clone());
                            a.stats.gate_blocks += 1;
                            a.pending_conflicts = out.conflicted_files.clone();
                            a.pending_peer = Some((p.clone(), p_head.clone(), pmh));
                        }
                        st.log(
                            "merge",
                            json!({ "agent": agent, "producer": p, "clean": false, "files": out.conflicted_files, "kept_markers": true }),
                        );
                        let reason = format!(
                            "[seamlock] Agent `{p}` changed a contract your code depends on and has finished. Seamlock \
                             has merged their work into your worktree; it conflicts with yours in: {}. These files now \
                             contain git conflict markers (<<<<<<<, =======, >>>>>>>). Edit them so that both your \
                             feature and theirs are kept and work together (remove all markers), adapt your code to \
                             their new contracts, run the tests, then finish. Do not discard their changes.",
                            out.conflicted_files.join(", ")
                        );
                        return (json!({ "decision": "block", "reason": reason }).to_string(), 0);
                    }
                    Ok(_) => {
                        let new_base = st.advance_base(&base, &p_head);
                        if let Some(a) = st.agents.get_mut(agent) {
                            a.base = new_base;
                            a.merged_producers.insert(p.clone());
                            a.merged_revs.insert(p.clone(), p_head.clone());
                            a.stats.merges.push(p.clone());
                        }
                        merge_notes.push(format!(
                            "Seamlock merged agent `{p}`'s finished work into your worktree (commit {}).",
                            &p_head[..p_head.len().min(10)]
                        ));
                        st.log("merge", json!({ "agent": agent, "producer": p, "clean": true }));
                    }
                    Err(e) => st.log("error", json!({ "agent": agent, "error": e.to_string() })),
                }
                continue;
            }
            let result = wt
                .commit_if_dirty(&repo, &format!("seamlock: checkpoint of {agent} before merging {p}"))
                .and_then(
                    |_| match wt.merge_into(&repo, &p_head, &format!("seamlock: merge {p} into {agent}")) {
                        Ok(m) if m.clean => Ok(m),
                        Ok(m) => wt.merge_into_union(
                            &repo,
                            &p_head,
                            &format!("seamlock: merge {p} into {agent}"),
                            &m.conflicted_files,
                            true,
                            &crate::regions::verify_union,
                        ),
                        Err(e) => Err(e),
                    },
                );
            st = shared.lock().expect("state");
            if let Some(ce) = p_commit_err {
                st.log("error", json!({ "agent": p, "error": ce.to_string() }));
            }
            match result {
                Ok(m) if m.clean => {
                    let new_base = st.advance_base(&base, &p_head);
                    if let Some(a) = st.agents.get_mut(agent) {
                        a.base = new_base;
                        a.merged_producers.insert(p.clone());
                        a.merged_revs.insert(p.clone(), p_head.clone());
                        a.stats.merges.push(p.clone());
                    }
                    merge_notes.push(format!(
                        "Seamlock merged agent `{p}`'s finished work into your worktree (commit {}).",
                        &p_head[..p_head.len().min(10)]
                    ));
                    st.log("merge", json!({ "agent": agent, "producer": p, "clean": true }));
                }
                // Merged below with everything else that collides.
                Ok(m) if st.regions && st.first_ready_goes_first() => {
                    st.log(
                        "merge",
                        json!({ "agent": agent, "producer": p, "clean": false, "files": m.conflicted_files, "deferred": true }),
                    );
                }
                Ok(m) => {
                    if let Some(a) = st.agents.get_mut(agent) {
                        a.merged_producers.insert(p.clone());
                        a.stats.merge_conflicts.push(p.clone());
                    }
                    merge_notes.push(format!(
                        "Seamlock could not merge agent `{p}`'s work automatically (conflicts in {}). Adapt your code \
                         to the new contract described below by hand.",
                        m.conflicted_files.join(", ")
                    ));
                    st.log(
                        "merge",
                        json!({ "agent": agent, "producer": p, "clean": false, "files": m.conflicted_files }),
                    );
                }
                Err(e) => st.log("error", json!({ "agent": agent, "error": e.to_string() })),
            }
        }
        if !merge_notes.is_empty() {
            drop(st);
            let refresh_err = refresh_unlocked(shared, agent, true).err();
            st = shared.lock().expect("state");
            if let Some(e) = refresh_err {
                st.log("error", json!({ "agent": agent, "error": e.to_string() }));
            }
            let remaining = st.auto_ack(agent);
            let gate = st.dir.finish_gate(&AgentId::new(agent));
            if remaining.is_empty() && gate.is_open() && st.lean {
                // Lean: the call sites conform after the merge; the rest of
                // the gate (regions, the acceptance check) verifies the merged
                // code instead of an agent turn spent re-running the tests.
                st.log(
                    "stop",
                    json!({ "agent": agent, "decision": "verified", "reason": "merge_conforms" }),
                );
                drop(st);
                continue;
            }
            if remaining.is_empty() && gate.is_open() {
                let reason = format!(
                    "[seamlock] {} Your code already conforms to the changed contracts. Run the test suite once \
                     more on the merged code, then finish.",
                    merge_notes.join(" ")
                );
                if let Some(a) = st.agents.get_mut(agent) {
                    a.stats.gate_blocks += 1;
                }
                st.log(
                    "stop",
                    json!({ "agent": agent, "decision": "block", "reason": "verify_after_merge" }),
                );
                return (json!({ "decision": "block", "reason": reason }).to_string(), 0);
            }
        }

        // Still non-conforming: block with precise, verifiable instructions.
        let remaining = st.auto_ack(agent);
        let mut reason = String::from("[seamlock] ");
        if !merge_notes.is_empty() {
            reason.push_str(&merge_notes.join(" "));
            reason.push(' ');
        }
        if remaining.is_empty() {
            // Gated by contract lease contention or duplicate symbol definition.
            let gate = st.dir.finish_gate(&AgentId::new(agent));
            let mut dups = Vec::new();
            let mut leases = Vec::new();
            for b in &gate.blockers {
                if let seamlock_core::Blocker::Contended { symbol, owner } = b {
                    let who = owner.as_ref().map(|o| o.0.as_str()).unwrap_or("another agent");
                    if st.dir.defined_by(symbol).is_some_and(|d| d.0 == who && d.0 != agent) {
                        dups.push((symbol.clone(), who.to_owned()));
                    } else {
                        leases.push((symbol.clone(), who.to_owned()));
                    }
                }
            }
            if !dups.is_empty() {
                reason
                    .push_str("You defined symbols that another agent already defined with the same qualified name:\n");
                for (sym, who) in &dups {
                    reason.push_str(&format!("  {sym} (already defined by `{who}`)\n"));
                }
                reason.push_str(
                    "Rename your helper to a distinct name if it is internal to your feature, or remove your duplicate \
                     definition so Seamlock can bring in their finished implementation without duplicate definitions.",
                );
            } else {
                reason.push_str("You are changing the contract of symbols another agent is also changing:\n");
                for (sym, who) in &leases {
                    reason.push_str(&format!("  {sym} (lease held by {who})\n"));
                }
                reason.push_str(
                    "Keep its existing signature working (add new parameters as optional), then finish again.",
                );
            }
            // Circuit breaker: if the exact same duplicate-symbol or lease-contention
            // block repeats 3 times in a row (no resolution made), let the agent
            // finish with a log entry instead of trapping it in a loop.
            let fp = format!("dups={dups:?};leases={leases:?}");
            let count = st
                .agents
                .get_mut(agent)
                .map(|a| {
                    let next = match &a.last_contended {
                        Some((prev, n)) if *prev == fp => n + 1,
                        _ => 1,
                    };
                    a.last_contended = Some((fp.clone(), next));
                    next
                })
                .unwrap_or(1);
            if count >= 3 {
                if let Some(a) = st.agents.get_mut(agent) {
                    a.last_contended = None;
                }
                st.log(
                    "contended_circuit_breaker",
                    json!({
                        "agent": agent,
                        "reason": if !dups.is_empty() { "duplicate_symbol" } else { "contended" },
                        "dups": dups.iter().map(|(s, w)| json!({ "symbol": s.to_string(), "owner": w })).collect::<Vec<_>>(),
                        "leases": leases.iter().map(|(s, w)| json!({ "symbol": s.to_string(), "owner": w })).collect::<Vec<_>>(),
                    }),
                );
                return (String::new(), 0);
            }
            if let Some(a) = st.agents.get_mut(agent) {
                a.stats.gate_blocks += 1;
            }
            st.log(
                "stop",
                json!({ "agent": agent, "decision": "block", "reason": if !dups.is_empty() { "duplicate_symbol" } else { "contended" } }),
            );
            return (json!({ "decision": "block", "reason": reason }).to_string(), 0);
        }
        let mut changed = String::new();
        for (s, problems) in &remaining {
            let now = st
                .dir
                .published_contract(s)
                .map(|c| c.map(|c| c.display.clone()).unwrap_or_else(|| "(removed)".into()))
                .unwrap_or_default();
            changed.push_str(&format!("  {s} is now: {now}\n"));
            for p in problems {
                changed.push_str(&format!("    {p}\n"));
            }
        }
        // Finished work that collides with this agent's comes in the same turn:
        // told only of the contracts, an agent rewrote its teammates' functions
        // by hand, and got the merge two turns later (2026-12-24).
        if st.regions && st.first_ready_goes_first() {
            let (guard, outcome) = crate::regions::gate_unlocked(shared, st, agent, false);
            st = guard;
            if let crate::regions::Gate::Block(text) = outcome {
                if let Some(a) = st.agents.get_mut(agent) {
                    a.stats.gate_blocks += 1;
                }
                let _ = st.take_outbox(agent);
                let reason = format!(
                    "{text}\nIn the same turn, update your code to the contracts that finished work changed:\n{changed}"
                );
                return (json!({ "decision": "block", "reason": reason }).to_string(), 0);
            }
        }
        reason.push_str(
            "Another agent changed a contract your code depends on, and your code does not conform to it yet.\n",
        );
        reason.push_str(&changed);
        reason.push_str("Update these call sites (and any tests that use them), run the test suite, then finish.");
        // Lean progress rule (as for the acceptance check): held again with
        // exactly the same problems after a turn, the agent cannot fix them
        // (or the verdict is wrong). Accept the contracts with a warning; the
        // finished-peer check and the repair pass test the merged code.
        let fingerprint = format!("{remaining:?}");
        if st.lean
            && st
                .agents
                .get(agent)
                .and_then(|a| a.last_nonconforming.as_ref())
                .is_some_and(|f| *f == fingerprint)
        {
            for s in remaining.keys() {
                st.dir.acknowledge(&AgentId::new(agent), s);
            }
            st.log(
                "contract_unresolved",
                json!({ "agent": agent, "problems": remaining.iter().map(|(s, p)| (s.to_string(), p.clone())).collect::<BTreeMap<_, _>>() }),
            );
            if let Some(a) = st.agents.get_mut(agent) {
                a.last_nonconforming = None;
            }
            drop(st);
            continue;
        }
        if let Some(a) = st.agents.get_mut(agent) {
            a.stats.gate_blocks += 1;
            a.last_nonconforming = Some(fingerprint);
        }
        let _ = st.take_outbox(agent);
        st.log(
            "stop",
            json!({ "agent": agent, "decision": "block", "reason": "non_conforming", "symbols": remaining.keys().collect::<Vec<_>>(), "problems": remaining.values().map(|p| p.len()).sum::<usize>(), "detail": remaining.iter().map(|(s, p)| format!("{s}: {}", p.join("; "))).collect::<Vec<_>>() }),
        );
        return (json!({ "decision": "block", "reason": reason }).to_string(), 0);
    }
}

#[derive(Default, Debug)]
struct PeerSurvivalProblems {
    parse_error_files: Vec<String>,
    keep_ours_files: Vec<String>,
    missing_symbols: Vec<(String, String)>,
}

impl PeerSurvivalProblems {
    fn is_empty(&self) -> bool {
        self.parse_error_files.is_empty() && self.keep_ours_files.is_empty() && self.missing_symbols.is_empty()
    }
}

fn normalize_newlines(s: &str) -> String {
    s.replace("\r\n", "\n")
}

/// Whether `text` has everything `peer` made of `base`: all of `peer`'s lines in
/// their order, and no line more often than `peer` that `peer` took out. An
/// agent's own version can hold a teammate's change already (both merged the
/// same work before); keeping it then drops nothing.
fn holds_all_of(text: &str, peer: &str, base: &str) -> bool {
    let lines = |s: &str| -> Vec<String> {
        s.lines()
            .map(|l| l.trim_end().to_owned())
            .filter(|l| !l.is_empty())
            .collect()
    };
    let (text, peer, base) = (lines(text), lines(peer), lines(base));
    let mut rest = text.iter();
    if !peer.iter().all(|l| rest.any(|t| t == l)) {
        return false;
    }
    let count = |of: &[String], l: &String| of.iter().filter(|x| *x == l).count();
    base.iter()
        .filter(|l| count(&base, l) > count(&peer, l))
        .all(|l| count(&text, l) <= count(&peer, l))
}

/// Mechanical Peer-Hunk Survival Check (Campos Junior & Murta, SBES 2026:
/// agents resolving merge conflicts keep only their own side 79.7% of the time).
///
/// After conflict markers are removed from `conflicted_files` in `wt`, verifies:
/// 1. No conflicted code file has AST syntax/parse errors.
/// 2. No conflicted file where `peer` made changes was resolved identically to
///    `agent`'s pre-merge `HEAD` (`git checkout --ours` / discarding peer hunks).
/// 3. Every AST symbol newly added by `peer` (relative to `merge_base`) in a
///    conflicted code file still exists in the resolved file.
fn check_peer_hunk_survival(
    repo: &Repo,
    agent_base: &str,
    pre_merge_head: &str,
    peer_head: &str,
    wt: &dyn Workspace,
    conflicted_files: &[String],
) -> PeerSurvivalProblems {
    let mut problems = PeerSurvivalProblems::default();
    if conflicted_files.is_empty() {
        return problems;
    }
    let merge_base = repo
        .merge_base(agent_base, peer_head)
        .unwrap_or_else(|_| agent_base.to_owned());
    let base_files = repo.read_files(&merge_base, conflicted_files).unwrap_or_default();
    let peer_files = repo.read_files(peer_head, conflicted_files).unwrap_or_default();
    // Compare against the captured pre-merge commit (NOT mutable `HEAD`, which
    // advances if the agent itself ran `git commit` after resolving markers!).
    let ours_files = repo.read_files(pre_merge_head, conflicted_files).unwrap_or_default();

    for f in conflicted_files {
        let Some(peer_src) = peer_files.get(f) else {
            continue;
        };
        let base_src = base_files.get(f).map(String::as_str).unwrap_or("");
        if normalize_newlines(peer_src) == normalize_newlines(base_src) {
            continue;
        }
        let Ok(resolved_src) = wt.read_file(f) else {
            continue;
        };
        let resolved_norm = normalize_newlines(&resolved_src);

        // 1. Keep-ours check: resolved file is identical to pre-merge HEAD while
        //    peer genuinely modified it relative to merge-base.
        if let Some(ours_src) = ours_files.get(f)
            && normalize_newlines(ours_src) == resolved_norm
            && !holds_all_of(&resolved_norm, peer_src, base_src)
        {
            problems.keep_ours_files.push(f.clone());
        }

        // 2 & 3. AST syntax + peer-added symbol survival checks for supported code files.
        if let Some(Ok(res_idx)) = seamlock_lang::index_file(f, &resolved_src) {
            if res_idx.has_errors {
                problems.parse_error_files.push(f.clone());
                continue;
            }
            if let Some(Ok(peer_idx)) = seamlock_lang::index_file(f, peer_src) {
                let base_syms = if base_src.is_empty() {
                    Vec::new()
                } else {
                    seamlock_lang::index_file(f, base_src)
                        .and_then(Result::ok)
                        .map(|i| i.symbols)
                        .unwrap_or_default()
                };
                let peer_changes = diff_symbols(&base_syms, &peer_idx.symbols);
                let resolved_ids: BTreeSet<&str> = res_idx.symbols.iter().map(|s| s.id.as_str()).collect();
                for ch in peer_changes {
                    if matches!(ch.kind, ChangeKind::Added) && !resolved_ids.contains(ch.symbol.as_str()) {
                        problems.missing_symbols.push((f.clone(), ch.symbol.0));
                    }
                }
            }
        }
    }
    problems
}

/// Peer integration step of the finish gate. Returns a block reason, or None
/// if the agent may finish.
/// A merge left with conflict markers in `agent`'s worktree (peer merge or a
/// region hand-off): hold the agent until no markers remain and peer code
/// survives conflict resolution, then commit it — dropping `State`'s mutex
/// around every workspace RPC.
fn finish_pending_merge_unlocked<'a>(
    shared: &'a Shared,
    st: std::sync::MutexGuard<'a, State>,
    agent: &str,
) -> (std::sync::MutexGuard<'a, State>, Option<String>) {
    let Some((wt, repo, pending_peer, pending_files, agent_base)) = st.agents.get(agent).and_then(|a| {
        let p = a.pending_peer.clone()?;
        Some((
            a.workspace.clone(),
            st.repo.clone(),
            p,
            a.pending_conflicts.clone(),
            a.base.clone(),
        ))
    }) else {
        return (st, None);
    };
    let (peer, head, pre_merge_head) = pending_peer;
    drop(st);

    let unresolved: Vec<String> = pending_files
        .iter()
        .filter(|f| wt.has_conflict_markers(f))
        .cloned()
        .collect();
    if !unresolved.is_empty() {
        let mut st = shared.lock().expect("state");
        st.log(
            "stop",
            json!({ "agent": agent, "decision": "block", "reason": "unresolved_conflicts" }),
        );
        return (
            st,
            Some(format!(
                "[seamlock] The merge of agent `{peer}`'s work still has unresolved conflict markers in: {}. \
                 Resolve them so that both your feature and theirs work, run the tests, then finish.",
                unresolved.join(", ")
            )),
        );
    }
    let survival = check_peer_hunk_survival(&repo, &agent_base, &pre_merge_head, &head, wt.as_ref(), &pending_files);
    if !survival.is_empty() {
        let mut st = shared.lock().expect("state");
        st.log(
            "peer_hunk_clobbered",
            json!({
                "agent": agent,
                "peer": peer,
                "parse_error_files": survival.parse_error_files,
                "keep_ours_files": survival.keep_ours_files,
                "missing_symbols": survival.missing_symbols,
            }),
        );
        st.log(
            "stop",
            json!({ "agent": agent, "decision": "block", "reason": "peer_hunk_clobbered", "peer": peer }),
        );
        let mut details = Vec::new();
        if !survival.parse_error_files.is_empty() {
            details.push(format!(
                "syntax/parse errors remain in: {}",
                survival.parse_error_files.join(", ")
            ));
        }
        if !survival.keep_ours_files.is_empty() {
            details.push(format!(
                "these file(s) are identical to your pre-merge version (discarding `{peer}`'s changes): {}",
                survival.keep_ours_files.join(", ")
            ));
        }
        if !survival.missing_symbols.is_empty() {
            let syms: Vec<String> = survival
                .missing_symbols
                .iter()
                .take(8)
                .map(|(f, s)| format!("`{s}` ({f})"))
                .collect();
            details.push(format!(
                "newly added symbol(s) from `{peer}` were dropped: {}",
                syms.join(", ")
            ));
        }
        return (
            st,
            Some(format!(
                "[seamlock] Conflict resolution against finished agent `{peer}` appears to have dropped `{peer}`'s \
                 work ({}). Keep BOTH your changes and `{peer}`'s changes (inspect `git show {head}:<file>` if needed), \
                 re-run tests, then finish.",
                details.join("; ")
            )),
        );
    }
    let commit_msg = format!(
        "seamlock: merge {} into {agent} (conflicts resolved)",
        peer.replace('`', "")
    );
    let mut commit_err: Option<String> = None;
    match wt.commit_if_dirty(&repo, &commit_msg) {
        Ok(cur_head) => {
            // If the agent resolved markers and ran `git merge --abort` or a
            // single-parent commit, record `head` as a parent so git knows
            // `peer` is already merged and Seamlock never re-merges it twice.
            if !repo.is_ancestor(&head, &cur_head)
                && let Err(e) = wt.record_merge_parent(&repo, &head, &commit_msg)
            {
                commit_err = Some(e.to_string());
            }
        }
        Err(e) => {
            commit_err = Some(e.to_string());
        }
    }
    let mut st = shared.lock().expect("state");
    if let Some(e) = commit_err {
        st.log("error", json!({ "agent": agent, "error": e }));
    }
    if let Some(base) = st.agents.get(agent).map(|a| a.base.clone()) {
        let new_base = st.advance_base(&base, &head);
        if let Some(a) = st.agents.get_mut(agent) {
            a.base = new_base;
            // The combined work of several: the gate records each on its next pass.
            if !peer.contains('`') {
                a.merged_revs.insert(peer.clone(), head);
            }
            a.pending_conflicts.clear();
            a.pending_peer = None;
        }
    }
    st.log("peer_merge_resolved", json!({ "agent": agent, "peer": peer }));
    drop(st);
    let _ = refresh_unlocked(shared, agent, true);
    (shared.lock().expect("state"), None)
}

fn integrate_peers_unlocked<'a>(
    shared: &'a Shared,
    st: std::sync::MutexGuard<'a, State>,
    agent: &str,
) -> (std::sync::MutexGuard<'a, State>, Option<String>) {
    // 1. A merge is in progress: wait until all markers are gone, then commit it.
    let (mut st, pending_reason) = finish_pending_merge_unlocked(shared, st, agent);
    if pending_reason.is_some() {
        return (st, pending_reason);
    }

    // 2. Find a finished peer whose work conflicts textually with ours.
    let Some((wt, repo, my_snap)) = st
        .agents
        .get(agent)
        .map(|a| (a.workspace.clone(), st.repo.clone(), a.snapshot.clone()))
    else {
        return (st, None);
    };
    let order = crate::run::merge_order(&st);
    #[allow(clippy::type_complexity)]
    let peers: Vec<(String, Arc<dyn Workspace>, String, Option<String>)> = order
        .into_iter()
        .filter_map(|name| st.agents.get(&name))
        .filter(|p| p.name != agent && p.status == Status::Finished)
        .filter(|p| {
            let head = st.repo.rev_parse(&p.branch).unwrap_or_default();
            !st.has_latest(agent, &p.name, &head)
        })
        .map(|p| {
            (
                p.name.clone(),
                p.workspace.clone(),
                p.branch.clone(),
                p.snapshot.clone(),
            )
        })
        .collect();
    drop(st);

    let mut me = if wt.local_path().is_none()
        && let Some(s) = my_snap
    {
        s
    } else {
        match wt.snapshot(&repo) {
            Ok(c) => c,
            Err(e) => {
                let mut st = shared.lock().expect("state");
                st.log("error", json!({ "agent": agent, "error": e.to_string() }));
                return (st, None);
            }
        }
    };

    for (peer, p_wt, p_branch, p_snap) in peers {
        let existing = repo.rev_parse(&p_branch).ok();
        let needs_commit =
            p_wt.local_path().is_some() || existing.is_none() || (p_snap.is_some() && p_snap != existing);
        if needs_commit {
            let _ = p_wt.commit_if_dirty(&repo, &format!("agent {peer}: work committed by seamlock for merging"));
        }
        let Ok(head) = repo.rev_parse(&p_branch) else {
            continue;
        };
        if repo.is_ancestor(&head, &me) {
            let mut st = shared.lock().expect("state");
            if let Some(a) = st.agents.get_mut(agent) {
                a.merged_producers.insert(peer.clone());
                a.merged_revs.insert(peer, head);
            }
            continue;
        }
        let Ok(m) = repo.merge_tree(&me, &head) else {
            continue;
        };
        if m.clean {
            continue;
        }
        // If the collision is a verified pure two-sided insertion union, keep
        // both insertions cleanly instead of dumping conflict markers!
        let checkpoint = wt
            .commit_if_dirty(&repo, &format!("seamlock: checkpoint of {agent} before merging {peer}"))
            .ok();
        if let Ok(u) = wt.merge_into_union(
            &repo,
            &head,
            &format!("seamlock: union merge {peer} into {agent}"),
            &m.conflicted_files,
            true,
            &crate::regions::verify_union,
        ) && u.clean
        {
            {
                let mut st = shared.lock().expect("state");
                if let Some(base) = st.agents.get(agent).map(|a| a.base.clone()) {
                    let new_base = st.advance_base(&base, &head);
                    if let Some(a) = st.agents.get_mut(agent) {
                        a.base = new_base;
                        a.merged_producers.insert(peer.clone());
                        a.merged_revs.insert(peer.clone(), head);
                        a.stats.merges.push(peer.clone());
                    }
                }
                st.log(
                    "peer_merge",
                    json!({ "agent": agent, "peer": peer, "clean": true, "union": true }),
                );
            }
            let _ = refresh_unlocked(shared, agent, true);
            if let Some(s) = shared
                .lock()
                .expect("state")
                .agents
                .get(agent)
                .and_then(|a| a.snapshot.clone())
            {
                me = s;
            }
            continue;
        }
        let pre_merge_head = checkpoint.filter(|s| !s.is_empty()).unwrap_or_else(|| {
            wt.head(&repo).unwrap_or_else(|_| {
                shared
                    .lock()
                    .expect("state")
                    .agents
                    .get(agent)
                    .map(|a| a.base.clone())
                    .unwrap_or_default()
            })
        });
        match wt.merge_keep_conflicts(&repo, &head, &format!("seamlock: merge {peer} into {agent}")) {
            Ok(out) => {
                let mut st = shared.lock().expect("state");
                if let Some(a) = st.agents.get_mut(agent) {
                    a.merged_producers.insert(peer.clone());
                    a.merged_revs.insert(peer.clone(), head.clone());
                    a.stats.merges.push(peer.clone());
                }
                st.log(
                    "peer_merge",
                    json!({ "agent": agent, "peer": peer, "clean": out.clean, "files": out.conflicted_files }),
                );
                if out.clean {
                    if let Some(base) = st.agents.get(agent).map(|a| a.base.clone()) {
                        let new_base = st.advance_base(&base, &head);
                        if let Some(a) = st.agents.get_mut(agent) {
                            a.base = new_base;
                        }
                    }
                    drop(st);
                    let _ = refresh_unlocked(shared, agent, true);
                    st = shared.lock().expect("state");
                    return (
                        st,
                        Some(format!(
                            "[seamlock] Seamlock merged agent `{peer}`'s finished work into your worktree. Run the \
                             tests on the merged code and fix anything that broke, then finish."
                        )),
                    );
                }
                if let Some(a) = st.agents.get_mut(agent) {
                    a.pending_conflicts = out.conflicted_files.clone();
                    a.pending_peer = Some((peer.clone(), head, pre_merge_head));
                }
                return (
                    st,
                    Some(format!(
                        "[seamlock] Agent `{peer}` finished work that conflicts with yours in: {}. Seamlock has merged \
                         their work into your worktree; the files now contain git conflict markers (<<<<<<<, =======, \
                         >>>>>>>). Edit these files so that both your feature and theirs are kept and work together \
                         (remove all markers), run the tests, then finish. Do not discard their changes.",
                        out.conflicted_files.join(", ")
                    )),
                );
            }
            Err(e) => {
                let mut st = shared.lock().expect("state");
                st.log("error", json!({ "agent": agent, "error": e.to_string() }));
            }
        }
    }
    st = shared.lock().expect("state");
    (st, None)
}

/// Serve hook requests on `listener` until the process exits.
pub fn serve(listener: TcpListener, shared: Shared) {
    serve_with_auth(listener, shared, None);
}

/// Serve hook and IPC requests on `listener`, optionally requiring a shared
/// bearer token (`SEAMLOCK_AUTH_TOKEN`) for remote/containerized agent sandboxes.
pub fn serve_with_auth(listener: TcpListener, shared: Shared, auth_token: Option<String>) {
    let token = std::sync::Arc::new(auth_token);
    for conn in listener.incoming() {
        let Ok(stream) = conn else { continue };
        let shared = shared.clone();
        let token = token.clone();
        std::thread::spawn(move || {
            let _ = serve_one(stream, &shared, token.as_deref());
        });
    }
}

fn serve_one(stream: TcpStream, shared: &Shared, expected_token: Option<&str>) -> Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let req: Value = serde_json::from_str(&line)?;
    if let Some(expected) = expected_token {
        let provided = req.get("token").and_then(Value::as_str).unwrap_or("");
        if provided != expected {
            let mut w = stream;
            writeln!(
                w,
                "{}",
                json!({ "stdout": "{\"error\":\"unauthorized\"}", "exit_code": 1 })
            )?;
            return Ok(());
        }
    }
    let agent = req.get("agent").and_then(Value::as_str).unwrap_or("");
    let event = req.get("event").and_then(Value::as_str).unwrap_or("");
    let input = req.get("input").cloned().unwrap_or(Value::Null);
    let (stdout, code) = handle(shared, agent, event, &input);
    let mut w = stream;
    writeln!(w, "{}", json!({ "stdout": stdout, "exit_code": code }))?;
    Ok(())
}

/// Send an IPC request (`Negotiate`, `Ack`, `Status`, `PostToolUse`, `Stop`) to
/// a running Seamlock daemon at `addr` and parse the JSON `stdout` payload.
pub fn daemon_request(addr: &str, agent: &str, event: &str, input: &Value) -> Result<Value> {
    let mut stream = TcpStream::connect(addr).with_context(|| format!("connecting to seamlock daemon at {addr}"))?;
    let token = std::env::var("SEAMLOCK_AUTH_TOKEN").ok();
    let req = json!({ "agent": agent, "event": event, "input": input, "token": token });
    writeln!(stream, "{req}")?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    let resp: Value = serde_json::from_str(&line)?;
    let stdout = resp.get("stdout").and_then(Value::as_str).unwrap_or("{}");
    let parsed: Value = serde_json::from_str(stdout).unwrap_or_else(|_| json!({ "raw": stdout }));
    Ok(parsed)
}

/// The `seamlock hook` client: forward stdin to the daemon and print its answer.
/// Fails open: if the daemon is unreachable the agent is never disturbed.
pub fn hook_client(addr: &str, agent: &str, event: &str) -> i32 {
    let mut input = String::new();
    let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut input);
    let input: Value = serde_json::from_str(&input).unwrap_or(Value::Null);
    let Ok(mut stream) = TcpStream::connect(addr) else {
        return 0;
    };
    let token = std::env::var("SEAMLOCK_AUTH_TOKEN").ok();
    let req = json!({ "agent": agent, "event": event, "input": input, "token": token });
    if writeln!(stream, "{req}").is_err() {
        return 0;
    }
    let mut line = String::new();
    if BufReader::new(stream).read_line(&mut line).is_err() {
        return 0;
    }
    let resp: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
    if let Some(out) = resp.get("stdout").and_then(Value::as_str)
        && !out.is_empty()
    {
        println!("{out}");
    }
    resp.get("exit_code").and_then(Value::as_i64).unwrap_or(0) as i32
}

/// Whether two agents share one tree (same local path, or the same workspace).
fn same_tree(a: &Arc<dyn Workspace>, b: &Arc<dyn Workspace>) -> bool {
    match (a.local_path(), b.local_path()) {
        (Some(x), Some(y)) => x == y,
        _ => std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b)),
    }
}

pub(crate) fn relative(root: &Path, path: &Path) -> Option<String> {
    let canon = |p: &Path| {
        let p = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        #[cfg(windows)]
        {
            let s = p.to_string_lossy();
            if let Some(stripped) = s.strip_prefix(r"\\?\") {
                return PathBuf::from(stripped);
            }
        }
        p
    };
    let (root, path) = (canon(root), canon(path));
    path.strip_prefix(&root)
        .ok()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
}

fn notice_kind(n: &Notice) -> &'static str {
    match &n.kind {
        NoticeKind::HeadsUp { .. } => "heads_up",
        NoticeKind::ContractChanged { breaking: true, .. } => "contract_breaking",
        NoticeKind::ContractChanged { .. } => "contract_compatible",
        NoticeKind::LeaseHeld { .. } => "lease_held",
        NoticeKind::DuplicateSymbol { .. } => "duplicate_symbol",
        NoticeKind::Negotiation { .. } => "negotiation",
        NoticeKind::BehavioralAdvisory { .. } => "behavioral_advisory",
    }
}

fn first_line(s: &str, max: usize) -> String {
    let l = s.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    l.chars().take(max).collect()
}

pub fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_version_that_holds_the_teammates_change_drops_nothing() {
        let base = "a\nb\nc\n";
        // The teammate moved `c`; the own version has that and more.
        assert!(holds_all_of("c\na\nmine\nb\n", "c\na\nb\n", base));
        // Not moved, a line missing, a removed line still there.
        assert!(!holds_all_of("a\nmine\nb\nc\n", "c\na\nb\n", base));
        assert!(!holds_all_of("a\nb\nc\nmine\n", "a\nb\nc\ntheirs\n", base));
        assert!(!holds_all_of("a\nb\nc\nmine\n", "a\nc\n", base));
    }

    #[test]
    fn opencode_plugin_maps_shell_and_execute_to_bash() {
        let js = include_str!("opencode_plugin.js");
        assert!(
            js.contains("shell: \"Bash\""),
            "OpenCode 2.x shell tool must map to Bash"
        );
        assert!(js.contains("execute: \"Bash\""), "execute tool must map to Bash");
        assert!(
            js.contains("ctx.tool.hook(\"execute.before\"") && js.contains("\"PreToolUse\""),
            "OpenCode plugin must wire write-time PreToolUse via execute.before"
        );
    }

    #[test]
    fn detects_worktree_snooping_without_false_positives() {
        // Check log/trial-merge/sibling patterns directly via a minimal State helper.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::process::Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .current_dir(dir)
            .status()
            .unwrap();
        std::fs::write(dir.join("a.py"), "x = 1\n").unwrap();
        std::process::Command::new("git")
            .args(["add", "."])
            .current_dir(dir)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "-m",
                "init",
            ])
            .current_dir(dir)
            .status()
            .unwrap();
        let repo = Repo::open(dir).unwrap();
        let base = repo.rev_parse("HEAD").unwrap();
        let mut st = State::new(repo, base, Mode::Enforce, None, Duration::from_secs(5)).unwrap();
        st.add_agent("alpha", dir.to_path_buf(), "seamlock/test/alpha".into(), "task a");
        st.add_agent("beta", dir.to_path_buf(), "seamlock/test/beta".into(), "task b");

        assert_eq!(
            snooped_outside_worktree(&st, "alpha", "git -C ../beta diff"),
            Some("sibling worktree")
        );
        assert_eq!(
            snooped_outside_worktree(&st, "alpha", "cat ../events.jsonl"),
            Some("peer/run logs")
        );
        assert_eq!(
            snooped_outside_worktree(&st, "alpha", "grep foo ../../agents/beta.0.turn1.jsonl"),
            Some("peer/run logs")
        );
        assert_eq!(
            snooped_outside_worktree(&st, "alpha", "mkdir -p /tmp/opencode/mergetest"),
            Some("manual trial merge")
        );
        // Normal in-worktree commands must NOT trigger.
        assert_eq!(snooped_outside_worktree(&st, "alpha", "pytest -q"), None);
        assert_eq!(snooped_outside_worktree(&st, "alpha", "git diff --stat"), None);
        assert_eq!(snooped_outside_worktree(&st, "alpha", "git -C ../alpha diff"), None);
    }

    #[test]
    fn sessions_in_the_same_directory_share_one_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let sh = |args: &[&str]| {
            let s = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(&root)
                .status()
                .unwrap();
            assert!(s.success());
        };
        sh(&["init", "-q", "-b", "main"]);
        std::fs::write(root.join("a.py"), "x = 1\n").unwrap();
        sh(&["add", "."]);
        sh(&["commit", "-q", "-m", "base"]);
        let repo = Repo::open(&root).unwrap();
        let base = repo.rev_parse("HEAD").unwrap();
        let mut st = State::new(repo, base, Mode::Enforce, None, Duration::from_secs(1)).unwrap();
        st.add_agent("session-1", root.clone(), "main".into(), "ambient interactive session");
        st.add_agent("session-2", root.clone(), "main".into(), "ambient interactive session");
        st.add_agent("worker", tmp.path().join("wt/worker"), "b/worker".into(), "task");

        assert!(st.same_workspace("session-1", "session-2"));
        assert!(st.have_merged("session-1", "session-2"));
        assert!(!st.same_workspace("session-1", "session-1"));
        assert!(!st.same_workspace("session-1", "worker"));
        assert!(!st.have_merged("session-1", "worker"));

        // Notices between same-directory sessions are dropped; others delivered.
        let lease = |to: &str, owner: &str| Notice {
            to: AgentId::new(to),
            symbol: SymbolId::new("web.StatCard"),
            kind: NoticeKind::LeaseHeld {
                owner: AgentId::new(owner),
            },
            sites: vec![],
        };
        st.route(vec![lease("session-1", "session-2"), lease("session-1", "worker")]);
        let out = st.take_outbox("session-1");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].source().0, "worker");
    }

    #[test]
    fn non_waitable_cycle_never_returns_silent_wait() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let git = |args: &[&str]| {
            let st = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(root.join("lib.py"), "def f(a):\n    return a\n").unwrap();
        std::fs::write(
            root.join("use_f.py"),
            "from lib import f\n\ndef g():\n    return f(1)\n",
        )
        .unwrap();
        git(&["add", "."]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "-m",
            "base",
        ]);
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
        st.silent_waits = true;
        // `y` has lower rank (0) than `owner` (1), so when `owner` is already
        // waiting on `y`, `may_wait("y", "owner")` is false.
        let mut wts = std::collections::HashMap::new();
        for name in ["y", "owner"] {
            let wt = tmp.path().join("wt").join(name);
            repo.worktree_add(&wt, &format!("b/{name}"), &base).unwrap();
            st.add_agent(name, wt.clone(), format!("b/{name}"), "task");
            wts.insert(name, wt);
        }
        let shared: Shared = std::sync::Arc::new(std::sync::Mutex::new(st));
        let edit = |agent: &str, wt: &Path, file: &str, src: &str| {
            let p = wt.join(file);
            std::fs::write(&p, src).unwrap();
            let (out, _) = handle(
                &shared,
                agent,
                "PostToolUse",
                &json!({ "tool_name": "Edit", "tool_input": { "file_path": p.to_string_lossy() } }),
            );
            out
        };
        // `y` edits `use_f.py` (depends on `lib.f`), then `owner` makes a
        // breaking signature change to `lib.f` while still running.
        edit(
            "y",
            &wts["y"],
            "use_f.py",
            "from lib import f\n\ndef g():\n    return f(2)\n",
        );
        edit("owner", &wts["owner"], "lib.py", "def f(a, b):\n    return a + b\n");
        // Simulate a wait cycle: `owner` is already waiting on `y`.
        shared
            .lock()
            .unwrap()
            .waiting
            .insert("owner".into(), BTreeSet::from(["y".into()]));

        let (out, _) = handle(&shared, "y", "Stop", &json!({ "session_id": "s-y" }));
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["decision"], "block");
        assert_eq!(
            v["wait"], false,
            "a non-waitable cycle must not return wait:true under silent_waits: {v}"
        );
        assert_eq!(shared.lock().unwrap().agents["y"].stats.gate_blocks, 1);
    }

    #[test]
    fn exhaustive_4_agent_waits_for_topologies_are_deadlock_free_under_may_wait() {
        // Formal verification over ALL 2^12 = 4,096 directed waits-for graphs
        // among 4 ranked agents (ranks 0 < 1 < 2 < 3), invoking the production
        // `State::may_wait` and `State::waits_for` directly.
        //
        // Proves two theorems:
        // (1) For EVERY graph containing a cycle (length 2, 3, or 4), the
        //     minimum-rank agent `u` in that cycle ALWAYS has `may_wait(u, v) == false`
        //     for its cycle successor `v` when `u` polls (after `waiting.remove(u)`).
        // (2) Applying one round of `stop()`'s exact wait-edge filter over all
        //     agents converts EVERY ONE of the 4,096 graphs into a strictly
        //     acyclic waits-for graph.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let sh = |args: &[&str]| {
            let s = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(&root)
                .status()
                .unwrap();
            assert!(s.success());
        };
        sh(&["init", "-q", "-b", "main"]);
        std::fs::write(root.join("a.py"), "x = 1\n").unwrap();
        sh(&["add", "."]);
        sh(&["commit", "-q", "-m", "base"]);
        let repo = Repo::open(&root).unwrap();
        let base = repo.rev_parse("HEAD").unwrap();

        let names = ["a0", "a1", "a2", "a3"];
        let mut st = State::new(repo, base, Mode::Enforce, None, Duration::from_secs(1)).unwrap();
        for n in names {
            st.add_agent(n, root.clone(), format!("b/{n}"), "task");
        }

        // Enumerate all 12 ordered pairs (u, v) with u != v.
        let mut pairs = Vec::new();
        for u in 0..4 {
            for v in 0..4 {
                if u != v {
                    pairs.push((u, v));
                }
            }
        }
        assert_eq!(pairs.len(), 12);

        let has_cycle = |st: &State| -> bool {
            names.iter().any(|&u| {
                st.waiting
                    .get(u)
                    .is_some_and(|targets| targets.iter().any(|t| st.waits_for(t, u)))
            })
        };

        let mut cyclic_graphs = 0usize;
        for mask in 0usize..(1 << 12) {
            st.waiting.clear();
            for (bit, &(u, v)) in pairs.iter().enumerate() {
                if (mask & (1 << bit)) != 0 {
                    st.waiting
                        .entry(names[u].to_owned())
                        .or_default()
                        .insert(names[v].to_owned());
                }
            }

            if has_cycle(&st) {
                cyclic_graphs += 1;
                // Theorem 1: at least one cyclic agent MUST have a cycle edge rejected
                // by `may_wait` after clearing its own outgoing wait entry (as in `stop()`).
                let mut broke_at_least_one = false;
                for &u in &names {
                    let prev = st.waiting.remove(u);
                    if let Some(ref targets) = prev {
                        for t in targets {
                            if st.waits_for(t, u) && !st.may_wait(u, t) {
                                broke_at_least_one = true;
                            }
                        }
                    }
                    if let Some(p) = prev {
                        st.waiting.insert(u.to_owned(), p);
                    }
                }
                assert!(
                    broke_at_least_one,
                    "DEADLOCK: cyclic 4-agent wait graph mask={mask:#014b} has NO edge rejected by may_wait!"
                );
            }

            // Theorem 2: one polling sweep in rank order (`stop()` loop step)
            // eliminates ALL cycles across all 4,096 graphs.
            for &u in &names {
                let desired = st.waiting.remove(u).unwrap_or_default();
                let kept: BTreeSet<String> = desired.into_iter().filter(|t| st.may_wait(u, t)).collect();
                if !kept.is_empty() {
                    st.waiting.insert(u.to_owned(), kept);
                }
            }
            assert!(
                !has_cycle(&st),
                "cycle survived one may_wait sweep on mask={mask:#014b}: {:?}",
                st.waiting
            );
        }
        assert!(
            cyclic_graphs > 1_000,
            "expected >1000 cyclic 4-agent topologies tested, got {cyclic_graphs}"
        );
    }

    #[test]
    fn peer_hunk_survival_uses_pre_merge_head_even_after_agent_commits() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(d)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?}: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(d.join("app.py"), "def base():\n    return 0\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "base"]);
        let repo = Repo::open(d).unwrap();
        let base = repo.rev_parse("HEAD").unwrap();

        // Peer adds `peer_fn` modifying line 2.
        git(&["checkout", "-q", "-b", "peer", &base]);
        std::fs::write(
            d.join("app.py"),
            "def base():\n    return 1\n\ndef peer_fn():\n    return 2\n",
        )
        .unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "peer"]);
        let peer_head = repo.rev_parse("HEAD").unwrap();

        // Agent adds `agent_fn` modifying line 2 on its own branch.
        git(&["checkout", "-q", "-b", "agent", &base]);
        std::fs::write(
            d.join("app.py"),
            "def base():\n    return 3\n\ndef agent_fn():\n    return 4\n",
        )
        .unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "agent"]);
        let pre_merge_head = repo.rev_parse("HEAD").unwrap();

        // Agent merges peer, resolves keeping BOTH functions, and commits on its own!
        let _ = Repo::merge_keep_conflicts(d, &peer_head, "merge peer");
        std::fs::write(
            d.join("app.py"),
            "def base():\n    return 3\n\ndef peer_fn():\n    return 2\n\ndef agent_fn():\n    return 4\n",
        )
        .unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "agent resolved merge"]);

        // With `pre_merge_head`, survival check MUST pass (previously failed against mutable `HEAD`).
        let probs = check_peer_hunk_survival(
            &repo,
            &base,
            &pre_merge_head,
            &peer_head,
            &crate::workspace::LocalWorktree(d.to_path_buf()),
            &["app.py".into()],
        );
        assert!(
            probs.is_empty(),
            "expected clean survival after agent commit, got: {probs:?}"
        );
    }
}

#[cfg(test)]
mod compact_notice_tests {
    use super::render_notices;
    use seamlock_core::{AgentId, Notice, NoticeKind, SymbolId};

    fn heads_up(sym: &str) -> Notice {
        Notice {
            to: AgentId::new("ana"),
            symbol: SymbolId::new(sym),
            kind: NoticeKind::HeadsUp {
                by: AgentId::new("bob"),
                before: None,
                pending: None,
                breaking: true,
            },
            sites: Vec::new(),
        }
    }

    fn dup(sym: &str) -> Notice {
        Notice {
            to: AgentId::new("ana"),
            symbol: SymbolId::new(sym),
            kind: NoticeKind::DuplicateSymbol {
                owner: AgentId::new("bob"),
                existing: None,
            },
            sites: Vec::new(),
        }
    }

    /// An agent whose code does not call the changed function was told to update
    /// its call sites: it switched an existing caller to a function its tree did
    /// not have yet and spent four turns on the failing test (2026-12-24).
    #[test]
    fn an_agent_that_does_not_call_a_changed_function_has_nothing_to_do() {
        let notice = Notice {
            to: AgentId::new("ana"),
            symbol: SymbolId::new("store.close"),
            kind: NoticeKind::ContractChanged {
                by: AgentId::new("bob"),
                version: 1,
                before: None,
                after: None,
                rationale: None,
                breaking: true,
                reasons: Vec::new(),
            },
            sites: Vec::new(),
        };
        let text = render_notices(&[notice], true);
        assert!(text.contains("nothing to change"), "{text}");
        assert!(!text.contains("gated") && !text.contains("action:"), "{text}");
    }

    /// A teammate rewriting a table sent one four-line heads-up per column; it
    /// is one line now, and column notices fold into their table's.
    #[test]
    fn a_table_change_is_one_line_not_one_notice_per_column() {
        let mut batch = vec![heads_up("db.dishes")];
        for c in ["id", "event_id", "name", "category", "brought_by", "created_at", "diet"] {
            batch.push(heads_up(&format!("db.dishes.{c}")));
        }
        batch.push(heads_up("web.js.api.listDishes"));
        let text = render_notices(&batch, true);
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.contains("db.dishes (+7 columns)"), "{text}");
        assert!(text.contains("web.js.api.listDishes"), "{text}");

        let dups = vec![
            dup("db.dishes"),
            dup("db.dishes.name"),
            dup("db.dishes.diet"),
            dup("db.guests.email"),
        ];
        let text = render_notices(&dups, true);
        assert!(text.contains("db.dishes"), "{text}");
        assert!(
            !text.contains("db.dishes.name") && !text.contains("db.dishes.diet"),
            "{text}"
        );
        assert!(
            text.contains("db.guests.email"),
            "a column without its table's notice stays: {text}"
        );
        assert_eq!(
            render_notices(&[dup("m.f"), dup("m.f")], true)
                .matches("[seamlock]")
                .count(),
            1
        );
    }
}

#[cfg(test)]
mod gate_scaling_tests {
    use super::*;
    use crate::workspace::{LocalWorktree, MergeIntoOutcome, VerifyUnion, Workspace};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Wraps a local git worktree while reporting `local_path() == None` (like a
    /// remote workspace implementation) and counting `snapshot` / `commit_if_dirty`
    /// calls so tests can assert zero polling RPCs while agents wait at the gate.
    #[derive(Debug)]
    struct CountingRemoteWorkspace {
        inner: LocalWorktree,
        snapshots: Arc<AtomicUsize>,
        commits: Arc<AtomicUsize>,
    }

    impl CountingRemoteWorkspace {
        fn new(path: PathBuf) -> (Arc<Self>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
            let snapshots = Arc::new(AtomicUsize::new(0));
            let commits = Arc::new(AtomicUsize::new(0));
            (
                Arc::new(Self {
                    inner: LocalWorktree(path),
                    snapshots: snapshots.clone(),
                    commits: commits.clone(),
                }),
                snapshots,
                commits,
            )
        }
    }

    impl Workspace for CountingRemoteWorkspace {
        fn snapshot(&self, repo: &Repo) -> seamlock_git::Result<String> {
            self.snapshots.fetch_add(1, Ordering::Relaxed);
            self.inner.snapshot(repo)
        }
        fn commit_if_dirty(&self, repo: &Repo, msg: &str) -> seamlock_git::Result<String> {
            self.commits.fetch_add(1, Ordering::Relaxed);
            self.inner.commit_if_dirty(repo, msg)
        }
        fn head(&self, repo: &Repo) -> seamlock_git::Result<String> {
            self.inner.head(repo)
        }
        fn record_merge_parent(&self, repo: &Repo, peer_head: &str, msg: &str) -> seamlock_git::Result<String> {
            self.inner.record_merge_parent(repo, peer_head, msg)
        }
        fn merge_into(&self, repo: &Repo, rev: &str, msg: &str) -> seamlock_git::Result<MergeIntoOutcome> {
            self.inner.merge_into(repo, rev, msg)
        }
        fn merge_into_union(
            &self,
            repo: &Repo,
            rev: &str,
            msg: &str,
            union_files: &[String],
            theirs_first: bool,
            verify: &VerifyUnion,
        ) -> seamlock_git::Result<MergeIntoOutcome> {
            self.inner
                .merge_into_union(repo, rev, msg, union_files, theirs_first, verify)
        }
        fn merge_keep_conflicts(&self, repo: &Repo, rev: &str, msg: &str) -> seamlock_git::Result<MergeIntoOutcome> {
            self.inner.merge_keep_conflicts(repo, rev, msg)
        }
        fn read_file(&self, file: &str) -> std::io::Result<String> {
            self.inner.read_file(file)
        }
        fn diff_stat(&self, rev: &str) -> seamlock_git::Result<String> {
            self.inner.diff_stat(rev)
        }
        fn run(&self, cmd: &str, timeout: Duration) -> std::io::Result<crate::shell::ShellOutput> {
            self.inner.run(cmd, timeout)
        }
        fn relative(&self, path: &Path) -> Option<String> {
            self.inner.relative(path)
        }
        fn local_path(&self) -> Option<&Path> {
            None
        }
        fn describe(&self) -> String {
            format!("remote:{}", self.inner.describe())
        }
    }

    fn git(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap();
        assert!(ok.success(), "git {args:?}");
    }

    /// Waiting at the region finish gate wakes immediately via `gate_notify` when
    /// the running owner finishes (not on a 2s polling tick), and avoids
    /// repeatedly calling `snapshot()` or `commit_if_dirty()` on remote workspaces.
    #[test]
    fn region_gate_wait_wakes_immediately_without_polling_remote_workspaces() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("shared.py"), "X = 0\n").unwrap();
        std::fs::write(root.join("other.py"), "Y = 0\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "base"]);

        let repo = Repo::open(&root).unwrap();
        let base = repo.rev_parse("HEAD").unwrap();

        let mut st = State::new(repo.clone(), base.clone(), Mode::Enforce, None, Duration::from_secs(10)).unwrap();
        st.regions = true;

        let wt_done = tmp.path().join("wt_done");
        let wt_owner = tmp.path().join("wt_owner");
        let wt_waiter = tmp.path().join("wt_waiter");
        repo.worktree_add(&wt_done, "b/done", &base).unwrap();
        repo.worktree_add(&wt_owner, "b/owner", &base).unwrap();
        repo.worktree_add(&wt_waiter, "b/waiter", &base).unwrap();

        let (ws_done, _, done_commits) = CountingRemoteWorkspace::new(wt_done.clone());
        let (ws_owner, _, _) = CountingRemoteWorkspace::new(wt_owner.clone());
        let (ws_waiter, waiter_snaps, _) = CountingRemoteWorkspace::new(wt_waiter.clone());

        st.add_agent_with("done", ws_done, "b/done".into(), "edit other", None);
        st.add_agent_with("owner", ws_owner, "b/owner".into(), "edit shared", None);
        st.add_agent_with("waiter", ws_waiter, "b/waiter".into(), "also edit shared", None);
        let shared: Shared = Arc::new(Mutex::new(st));

        // 1. `done` edits an unrelated file and finishes cleanly.
        let p_done = wt_done.join("other.py");
        std::fs::write(&p_done, "Y = 1\n").unwrap();
        handle(
            &shared,
            "done",
            "PostToolUse",
            &json!({ "tool_name": "Edit", "tool_input": { "file_path": p_done.to_string_lossy() } }),
        );
        let (out, _) = handle(&shared, "done", "Stop", &json!({ "session_id": "s-done" }));
        assert!(out.is_empty(), "done should finish cleanly, got: {out}");
        let done_commits_after_finish = done_commits.load(Ordering::Relaxed);

        // 2. `owner` (rank 1) and `waiter` (rank 2) edit the same line in shared.py.
        let p_owner = wt_owner.join("shared.py");
        std::fs::write(&p_owner, "X = 1\n").unwrap();
        handle(
            &shared,
            "owner",
            "PostToolUse",
            &json!({ "tool_name": "Edit", "tool_input": { "file_path": p_owner.to_string_lossy() } }),
        );
        let p_waiter = wt_waiter.join("shared.py");
        std::fs::write(&p_waiter, "X = 2\n").unwrap();
        handle(
            &shared,
            "waiter",
            "PostToolUse",
            &json!({ "tool_name": "Edit", "tool_input": { "file_path": p_waiter.to_string_lossy() } }),
        );
        let snaps_before_stop = waiter_snaps.load(Ordering::Relaxed);

        // 3. `waiter` enters Stop and blocks waiting for `owner`.
        let s_wait = shared.clone();
        let t_wait = std::thread::spawn(move || handle(&s_wait, "waiter", "Stop", &json!({ "session_id": "s-w" })));

        // Wait until `waiter` is recorded in `waiting`.
        let wait_enter = Instant::now();
        loop {
            if shared.lock().unwrap().waiting.contains_key("waiter") {
                break;
            }
            assert!(
                wait_enter.elapsed() < Duration::from_secs(3),
                "waiter never entered waiting"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        // 4. `owner` finishes; `waiter` must wake via `gate_notify` well below `max_wait` (10s).
        let (owner_out, _) = handle(&shared, "owner", "Stop", &json!({ "session_id": "s-owner" }));
        assert!(owner_out.is_empty(), "owner should finish cleanly, got: {owner_out}");
        let wake_t0 = Instant::now();
        let (waiter_out, _) = t_wait.join().unwrap();
        let wake_elapsed = wake_t0.elapsed();

        let v: Value = serde_json::from_str(&waiter_out).unwrap();
        assert_eq!(
            v["decision"], "block",
            "waiter should receive conflict markers / handoff: {v}"
        );
        assert!(
            wake_elapsed < Duration::from_secs(5),
            "waiter took {wake_elapsed:?} to wake after owner finished (expected event-driven wakeup)"
        );
        assert_eq!(
            done_commits.load(Ordering::Relaxed),
            done_commits_after_finish,
            "finished remote peer `done` must not be polled with commit_if_dirty during gate checks"
        );
        let waiter_stop_snaps = waiter_snaps.load(Ordering::Relaxed) - snaps_before_stop;
        assert!(
            waiter_stop_snaps <= 1,
            "waiter Stop should reuse cached snapshot instead of polling snapshot() (got {waiter_stop_snaps} calls)"
        );
    }

    /// Read-only Bash PostToolUse hooks on an unchanged working tree short-circuit
    /// without re-running AST indexing or pairwise region merge-tree checks.
    #[test]
    fn unchanged_snapshot_post_tool_use_short_circuits_refresh() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("app.py"), "def f():\n    return 1\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "base"]);

        let repo = Repo::open(&root).unwrap();
        let base = repo.rev_parse("HEAD").unwrap();
        let mut st = State::new(repo.clone(), base.clone(), Mode::Enforce, None, Duration::from_secs(5)).unwrap();
        st.regions = true;
        let wt = tmp.path().join("wt_a");
        repo.worktree_add(&wt, "b/a", &base).unwrap();
        st.add_agent("a", wt.clone(), "b/a".into(), "edit app");
        let shared: Shared = Arc::new(Mutex::new(st));

        // 1. Real edit triggers refresh #1.
        let p = wt.join("app.py");
        std::fs::write(&p, "def f():\n    return 2\n").unwrap();
        handle(
            &shared,
            "a",
            "PostToolUse",
            &json!({ "tool_name": "Edit", "tool_input": { "file_path": p.to_string_lossy() } }),
        );
        let after_edit = shared.lock().unwrap().agents["a"].stats.footprint_refreshes;
        assert_eq!(after_edit, 1);

        // 2. Read-only Bash calls do not change the tree: must short-circuit.
        for cmd in ["pytest -q", "git diff", "sed -n '1,10p' app.py"] {
            handle(
                &shared,
                "a",
                "PostToolUse",
                &json!({ "tool_name": "Bash", "tool_input": { "command": cmd } }),
            );
        }
        let after_bash = shared.lock().unwrap().agents["a"].stats.footprint_refreshes;
        assert_eq!(
            after_bash, after_edit,
            "unchanged snapshot on Bash must not trigger redundant AST refreshes"
        );

        // 3. Another real edit changes the snapshot and triggers refresh #2.
        std::fs::write(&p, "def f():\n    return 3\n").unwrap();
        handle(
            &shared,
            "a",
            "PostToolUse",
            &json!({ "tool_name": "Edit", "tool_input": { "file_path": p.to_string_lossy() } }),
        );
        assert_eq!(shared.lock().unwrap().agents["a"].stats.footprint_refreshes, 2);
    }

    /// Group commit: when an agent conflicts with an already-finished peer AND
    /// a still-running lower-rank owner, it waits for the running owner first
    /// instead of immediately entering a conflict-marker turn for the finished peer.
    #[test]
    fn group_commit_waits_for_running_owner_before_merging_finished_conflict() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("a.py"), "A = 0\n").unwrap();
        std::fs::write(root.join("b.py"), "B = 0\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "base"]);

        let repo = Repo::open(&root).unwrap();
        let base = repo.rev_parse("HEAD").unwrap();
        let mut st = State::new(repo.clone(), base.clone(), Mode::Enforce, None, Duration::from_secs(8)).unwrap();
        st.regions = true;

        let wt_o1 = tmp.path().join("wt_o1");
        let wt_o2 = tmp.path().join("wt_o2");
        let wt_y = tmp.path().join("wt_y");
        repo.worktree_add(&wt_o1, "b/o1", &base).unwrap();
        repo.worktree_add(&wt_o2, "b/o2", &base).unwrap();
        repo.worktree_add(&wt_y, "b/y", &base).unwrap();
        st.add_agent("o1", wt_o1.clone(), "b/o1".into(), "edit a");
        st.add_agent("o2", wt_o2.clone(), "b/o2".into(), "edit b");
        st.add_agent("y", wt_y.clone(), "b/y".into(), "edit a and b");
        let shared: Shared = Arc::new(Mutex::new(st));

        // o1 (rank 0) edits a.py and finishes.
        std::fs::write(wt_o1.join("a.py"), "A = 1\n").unwrap();
        handle(
            &shared,
            "o1",
            "PostToolUse",
            &json!({ "tool_name": "Edit", "tool_input": { "file_path": wt_o1.join("a.py").to_string_lossy() } }),
        );
        assert!(
            handle(&shared, "o1", "Stop", &json!({ "session_id": "s1" }))
                .0
                .is_empty()
        );

        // o2 (rank 1) edits b.py and stays running.
        std::fs::write(wt_o2.join("b.py"), "B = 1\n").unwrap();
        handle(
            &shared,
            "o2",
            "PostToolUse",
            &json!({ "tool_name": "Edit", "tool_input": { "file_path": wt_o2.join("b.py").to_string_lossy() } }),
        );

        // y (rank 2) collides with BOTH finished o1 (a.py) and running o2 (b.py).
        std::fs::write(wt_y.join("a.py"), "A = 2\n").unwrap();
        std::fs::write(wt_y.join("b.py"), "B = 2\n").unwrap();
        handle(
            &shared,
            "y",
            "PostToolUse",
            &json!({ "tool_name": "Edit", "tool_input": { "file_path": wt_y.join("b.py").to_string_lossy() } }),
        );

        let s_y = shared.clone();
        let t_y = std::thread::spawn(move || handle(&s_y, "y", "Stop", &json!({ "session_id": "sy" })));

        // y must wait on running owner o2 BEFORE receiving conflict markers from o1.
        let t0 = Instant::now();
        loop {
            let st = shared.lock().unwrap();
            if st.waiting.get("y").is_some_and(|w| w.contains("o2")) {
                assert!(
                    st.agents["y"].pending_peer.is_none(),
                    "y must not have received o1 conflict markers while waiting on o2"
                );
                break;
            }
            assert!(t0.elapsed() < Duration::from_secs(3), "y did not wait on running o2");
            drop(st);
            std::thread::sleep(Duration::from_millis(20));
        }

        // Now o2 finishes -> y wakes immediately and proceeds to conflict resolution.
        assert!(
            handle(&shared, "o2", "Stop", &json!({ "session_id": "s2" }))
                .0
                .is_empty()
        );
        let (out, _) = t_y.join().unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            v["decision"], "block",
            "y should now get conflict resolution block: {v}"
        );
    }

    #[test]
    fn disjoint_files_skip_region_conflicts_while_overlapping_files_still_alert() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.name", "t"]);
        git(&root, &["config", "user.email", "t@t"]);
        std::fs::write(root.join("a.py"), "A = 1\n").unwrap();
        std::fs::write(root.join("b.py"), "B = 1\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "base"]);
        let repo = Repo::open(&root).unwrap();
        let base = repo.rev_parse("HEAD").unwrap();
        let wt_a = tmp.path().join("wt_a");
        let wt_b = tmp.path().join("wt_b");
        repo.worktree_add(&wt_a, "agent/a", &base).unwrap();
        repo.worktree_add(&wt_b, "agent/b", &base).unwrap();

        let mut st = State::new(repo.clone(), base.clone(), Mode::Enforce, None, Duration::from_secs(1)).unwrap();
        st.regions = true;
        st.shared_history = true;
        st.add_agent("a", wt_a.clone(), "agent/a".into(), "edit a");
        st.add_agent("b", wt_b.clone(), "agent/b".into(), "edit b");
        let shared = Arc::new(Mutex::new(st));

        // Disjoint files: a edits a.py, b edits b.py -> disjoint_from_base skips merge-tree with zero alerts.
        std::fs::write(wt_a.join("a.py"), "A = 2\n").unwrap();
        std::fs::write(wt_b.join("b.py"), "B = 2\n").unwrap();
        handle(
            &shared,
            "a",
            "PostToolUse",
            &json!({ "tool_name": "Edit", "tool_input": { "file_path": wt_a.join("a.py").to_string_lossy() } }),
        );
        handle(
            &shared,
            "b",
            "PostToolUse",
            &json!({ "tool_name": "Edit", "tool_input": { "file_path": wt_b.join("b.py").to_string_lossy() } }),
        );
        {
            let st = shared.lock().unwrap();
            assert!(st.region_alerted.is_empty(), "disjoint files must not alert");
            assert!(st.agents["a"].diff_files_from_base.contains("a.py"));
            assert!(st.agents["b"].diff_files_from_base.contains("b.py"));
            assert!(
                st.commits_since_base_cache
                    .contains_key(st.agents["a"].snapshot.as_deref().unwrap())
            );
            assert!(
                st.commits_since_base_cache
                    .contains_key(st.agents["b"].snapshot.as_deref().unwrap())
            );
        }

        // Now b also edits a.py on the same line -> overlapping files trigger region conflict!
        std::fs::write(wt_b.join("a.py"), "A = 99\n").unwrap();
        let (out, _) = handle(
            &shared,
            "b",
            "PostToolUse",
            &json!({ "tool_name": "Edit", "tool_input": { "file_path": wt_b.join("a.py").to_string_lossy() } }),
        );
        assert!(out.contains("region conflict"), "overlapping edit must alert: {out}");

        // Revert b's edit to a.py -> back to disjoint files, stale region alert clears!
        std::fs::write(wt_b.join("a.py"), "A = 1\n").unwrap();
        handle(
            &shared,
            "b",
            "PostToolUse",
            &json!({ "tool_name": "Edit", "tool_input": { "file_path": wt_b.join("a.py").to_string_lossy() } }),
        );
        assert!(
            shared.lock().unwrap().region_alerted.is_empty(),
            "reverting to disjoint files must clear stale region_alerted"
        );
    }

    #[test]
    fn peer_check_gate_deduplicates_identical_commands_and_filters_disjoint_modules() {
        // Module-disjoint helper checks.
        let s1: BTreeSet<String> = ["services/billing/invoice.ts".to_owned()].into();
        let s2: BTreeSet<String> = ["services/auth/login.ts".to_owned()].into();
        assert!(!peers_may_interact(&s1, None, &s2, None));

        // Same module directory (e.g. src/cmark/*) always interacts.
        let c1: BTreeSet<String> = ["src/cmark/blocks.py".to_owned()].into();
        let c2: BTreeSet<String> = ["src/cmark/inlines.py".to_owned()].into();
        assert!(peers_may_interact(&c1, None, &c2, None));

        // Cross-stack frontend/backend always interacts.
        let f1: BTreeSet<String> = ["frontend/src/App.tsx".to_owned()].into();
        let b1: BTreeSet<String> = ["backend/routes.py".to_owned()].into();
        assert!(peers_may_interact(&f1, None, &b1, None));

        // Root/config files always interact.
        let cfg: BTreeSet<String> = ["Cargo.toml".to_owned()].into();
        assert!(peers_may_interact(&s1, None, &cfg, None));

        // Identical check command deduplication in peer_check_gate:
        // Two finished peers share the same check script -> when agent c stops,
        // `with_me` runs the check command ONCE (not twice!).
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.name", "t"]);
        git(&root, &["config", "user.email", "t@t"]);
        std::fs::write(root.join("a.py"), "A = 1\n").unwrap();
        std::fs::write(root.join("b.py"), "B = 1\n").unwrap();
        std::fs::write(root.join("c.py"), "C = 1\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "base"]);
        let repo = Repo::open(&root).unwrap();
        let base = repo.rev_parse("HEAD").unwrap();
        let wt_a = tmp.path().join("wt_a");
        let wt_b = tmp.path().join("wt_b");
        let wt_c = tmp.path().join("wt_c");
        repo.worktree_add(&wt_a, "agent/a", &base).unwrap();
        repo.worktree_add(&wt_b, "agent/b", &base).unwrap();
        repo.worktree_add(&wt_c, "agent/c", &base).unwrap();

        let count_file = repo.root().join(".check_runs");
        let check_cmd = if cfg!(windows) {
            format!("echo x >> \"{}\"", count_file.display())
        } else {
            format!("echo x >> '{}'", count_file.display())
        };

        let mut st = State::new(repo.clone(), base.clone(), Mode::Enforce, None, Duration::from_secs(1)).unwrap();
        st.regions = true;
        st.lean = true;
        st.add_agent("a", wt_a.clone(), "agent/a".into(), "edit a");
        st.add_agent("b", wt_b.clone(), "agent/b".into(), "edit b");
        st.add_agent("c", wt_c.clone(), "agent/c".into(), "edit c");
        for name in ["a", "b", "c"] {
            st.agents.get_mut(name).unwrap().check = Some(check_cmd.clone());
        }
        let shared = Arc::new(Mutex::new(st));

        std::fs::write(wt_a.join("a.py"), "A = 2\n").unwrap();
        assert!(
            handle(&shared, "a", "Stop", &json!({ "session_id": "sa" }))
                .0
                .is_empty()
        );
        std::fs::write(wt_b.join("b.py"), "B = 2\n").unwrap();
        assert!(
            handle(&shared, "b", "Stop", &json!({ "session_id": "sb" }))
                .0
                .is_empty()
        );

        // Reset counter right before c stops; a and b are both finished with the same `check_cmd`.
        let _ = std::fs::remove_file(&count_file);
        std::fs::write(wt_c.join("c.py"), "C = 2\n").unwrap();
        assert!(
            handle(&shared, "c", "Stop", &json!({ "session_id": "sc" }))
                .0
                .is_empty()
        );

        // c ran its own check once + deduplicated peer_check_gate once = 2 total (NOT 3).
        let runs = std::fs::read_to_string(&count_file).unwrap_or_default().lines().count();
        assert_eq!(runs, 2, "expected 1 own check + 1 deduplicated peer check, got {runs}");
    }
}

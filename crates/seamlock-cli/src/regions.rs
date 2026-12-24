//! Region coherence: textual overlaps between agents, coordinated while they
//! work (see docs/research/region-coherence.md).
//!
//! The contract layer serialises only signature changes; bodies are free. Two
//! agents that change the same lines (or insert at the same point) then
//! collide when their branches are merged. Region coherence extends the
//! single-writer rule of MESI to such regions, without merging anybody's work
//! into anybody else's worktree:
//!
//! - After every edit, the agent's worktree snapshot is merged in memory
//!   (`git merge-tree`) with every peer's latest snapshot (Crystal / WeCode).
//! - For each colliding pair, one agent owns the region: a finished agent
//!   owns it over a running one; otherwise the lower rank (earlier in the task
//!   list) owns it (CoAgent's fixed order, no livelock). The other agent
//!   *yields* and gets a notice with the owner's lines and new code.
//! - Git conflicts even when one side copies the other's change, so the only
//!   remedies are to move the code at least one unchanged line away, or to
//!   leave the lines alone until the owner has finished and then build on the
//!   owner's version, which Seamlock merges in cleanly (a hand-off).
//! - The finish gate validates the write set (Kung-Robinson): an agent may
//!   not finish while its work conflicts with a finished peer or with a
//!   running lower-ranked one.

use crate::live::{Shared, State, Status};
use crate::workspace::Workspace;
use seamlock_core::SymbolKind;
use seamlock_git::{Hunk, Repo};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::{Arc, MutexGuard};

/// Maximum entries in [`State::region_pair_cache`] before clearing.
const MAX_REGION_PAIR_CACHE: usize = 4096;

/// Memoised result of checking two immutable commits `(me, peer)` in
/// [`gate_unlocked`]. Because git commits are content-addressed, ancestry and
/// merge-tree results for a given SHA pair never change.
#[derive(Clone)]
pub(crate) struct RegionPairCheck {
    pub peer_is_ancestor: bool,
    pub conflicts: Vec<FileConflict>,
    pub clean_union: bool,
}

/// Most lines of the owner's code quoted per hunk in a notice.
const QUOTE_LINES: usize = 6;

/// One file in which two snapshots conflict, with the colliding hunks.
#[derive(Clone)]
pub struct FileConflict {
    pub file: String,
    pub mine: Vec<Hunk>,
    pub theirs: Vec<Hunk>,
}

/// Conflicting files between two snapshots, with the hunks that collide.
pub fn conflicts(repo: &Repo, mine: &str, theirs: &str) -> Vec<FileConflict> {
    let Ok(m) = repo.merge_tree(mine, theirs) else {
        return vec![];
    };
    if m.clean {
        return vec![];
    }
    let base = repo.merge_base(mine, theirs).ok();
    m.conflicted_files
        .into_iter()
        .map(|file| {
            let (mut mh, mut th) = match &base {
                Some(b) => (
                    repo.hunks(b, mine, &file).unwrap_or_default(),
                    repo.hunks(b, theirs, &file).unwrap_or_default(),
                ),
                None => (vec![], vec![]),
            };
            let keep_m: Vec<bool> = mh.iter().map(|h| th.iter().any(|t| t.collides(h))).collect();
            let keep_t: Vec<bool> = th.iter().map(|t| mh.iter().any(|h| h.collides(t))).collect();
            if keep_m.iter().any(|k| *k) {
                let mut i = 0;
                mh.retain(|_| (keep_m[i], i += 1).0);
                let mut j = 0;
                th.retain(|_| (keep_t[j], j += 1).0);
            }
            FileConflict {
                file,
                mine: mh,
                theirs: th,
            }
        })
        .collect()
}

/// Whether the collision in this file is only two insertions at the same
/// point. Additions of members commute (Apel's semistructured merge), so
/// Seamlock resolves these by keeping both, the owner's first, instead of
/// asking anybody to move code: with many agents adding methods to one
/// class, free insertion points run out.
pub fn insert_only(f: &FileConflict) -> bool {
    !f.mine.is_empty()
        && !f.theirs.is_empty()
        && f.mine.iter().chain(&f.theirs).all(|h| h.old_count == 0)
        && f.mine
            .iter()
            .all(|m| f.theirs.iter().any(|t| t.old_start == m.old_start))
        && f.theirs
            .iter()
            .all(|t| f.mine.iter().any(|m| m.old_start == t.old_start))
}

fn symbol_def_count(display: &str) -> usize {
    if let Some((_, tail)) = display.rsplit_once("  (+")
        && let Some(num) = tail.strip_suffix(" more definitions)")
        && let Ok(extra) = num.parse::<usize>()
    {
        return 1 + extra;
    }
    1
}

/// AST-backed symbol definition counts per `(SymbolKind, SymbolId)` for any
/// supported language (Python, TypeScript/JavaScript, Rust, Go, C/C++). Nested helper
/// functions inside function bodies are ignored by the AST indexers, avoiding
/// false-positive collisions on local closures.
fn definitions(path: &str, text: &str) -> BTreeMap<(SymbolKind, String), usize> {
    let mut out = BTreeMap::new();
    let Some(Ok(idx)) = seamlock_lang::index_file(path, text) else {
        return out;
    };
    for s in idx.symbols {
        if matches!(s.kind, SymbolKind::Function | SymbolKind::Method | SymbolKind::Class) {
            out.insert((s.kind, s.id.0), symbol_def_count(&s.contract.display));
        }
    }
    out
}

/// Symbols newly defined more times in `merged` than in either `ours` or `theirs`.
pub fn duplicate_definitions(path: &str, merged: &str, ours: &str, theirs: &str) -> Vec<String> {
    let (m, o, t) = (
        definitions(path, merged),
        definitions(path, ours),
        definitions(path, theirs),
    );
    m.into_iter()
        .filter(|(k, n)| *n > 1 && *n > o.get(k).copied().unwrap_or(0).max(t.get(k).copied().unwrap_or(0)))
        .map(|((_, id), _)| id)
        .collect()
}

/// Verification of a union of insertions: the merged file parses, and it
/// does not define anything twice that neither side defined twice (two
/// agents implementing the same method at different places).
pub fn verify_union(path: &str, merged: &str, ours: &str, theirs: &str) -> bool {
    parses(path, merged)
        && keeps_brackets_balanced(merged, ours, theirs)
        && duplicate_definitions(path, merged, ours, theirs).is_empty()
}

/// Net depth of `{}`, `()` and `[]` over a text.
fn bracket_depths(text: &str) -> [i64; 3] {
    let mut d = [0i64; 3];
    for c in text.chars() {
        match c {
            '{' => d[0] += 1,
            '}' => d[0] -= 1,
            '(' => d[1] += 1,
            ')' => d[1] -= 1,
            '[' => d[2] += 1,
            ']' => d[2] -= 1,
            _ => {}
        }
    }
    d
}

/// A union of two versions whose brackets balance must balance too. This
/// catches a block that lost its closing brace in files Seamlock does not
/// parse (CSS, JSON, templates), where [`parses`] accepts anything.
fn keeps_brackets_balanced(merged: &str, ours: &str, theirs: &str) -> bool {
    let (m, o, t) = (bracket_depths(merged), bracket_depths(ours), bracket_depths(theirs));
    (0..3).all(|i| o[i] != 0 || t[i] != 0 || m[i] == 0)
}

/// Whether a file's content still parses (Python, TypeScript/JavaScript, Rust, Go, C/C++);
/// languages Seamlock does not parse are accepted.
pub fn parses(path: &str, content: &str) -> bool {
    match seamlock_lang::index_file(path, content) {
        None => true,
        Some(Ok(f)) => !f.has_errors,
        Some(Err(_)) => false,
    }
}

fn span(h: &Hunk) -> String {
    if h.old_count == 0 {
        format!("inserted after line {}", h.old_start)
    } else if h.old_count == 1 {
        format!("line {}", h.old_start)
    } else {
        format!("lines {}-{}", h.old_start, h.old_start + h.old_count - 1)
    }
}

/// Compact notice for the yielding agent (general conflict rules live once in
/// `ENFORCE_NOTE` so runtime notices stay small in the conversation context).
pub fn render(owner: &str, owner_finished: bool, files: &[FileConflict]) -> String {
    let mut t = format!("[seamlock] region conflict: `{owner}` owns these lines:\n");
    for f in files {
        let _ = writeln!(t, "  {}:", f.file);
        if f.mine.is_empty() && f.theirs.is_empty() {
            let _ = writeln!(t, "    both created/deleted this file");
            continue;
        }
        for h in &f.theirs {
            let _ = writeln!(t, "    `{owner}` changed {}:", span(h));
            for l in h.new_lines.iter().take(QUOTE_LINES) {
                let _ = writeln!(t, "      | {l}");
            }
            if h.new_lines.len() > QUOTE_LINES {
                let _ = writeln!(t, "      | ... (+{} lines)", h.new_lines.len() - QUOTE_LINES);
            }
        }
        let mine: Vec<String> = f.mine.iter().map(span).collect();
        let _ = writeln!(t, "    you changed {}", mine.join(", "));
    }
    if owner_finished {
        t.push_str(
            "  Restore these lines to the original text and move your code >=1 unchanged line away, or finish now so \
             Seamlock hands off their finished version.\n",
        );
    } else {
        t.push_str(
            "  Restore these lines to the original text and move your code >=1 unchanged line away, or leave them for \
             Seamlock to hand off when they finish.\n",
        );
    }
    t
}

/// Which of two agents owns a contested region: a finished agent over a
/// running one, otherwise the lower rank.
fn owner_of<'a>(st: &'a State, a: &'a str, b: &'a str) -> (&'a str, &'a str) {
    let (fa, fb) = (st.agents[a].status.done(), st.agents[b].status.done());
    let a_owns = match (fa, fb) {
        (true, false) => true,
        (false, true) => false,
        _ => st.agents[a].rank < st.agents[b].rank,
    };
    if a_owns { (a, b) } else { (b, a) }
}

/// Whether two snapshots can be combined cleanly via Seamlock's verified
/// insertion-union merge (including zero duplicate definitions).
fn can_union_cleanly(repo: &Repo, a: &str, b: &str) -> bool {
    repo.virtual_merge_union(a, b, &verify_union).ok().flatten().is_some()
}

fn cached_region_pair(shared: &Shared, repo: &Repo, me: &str, peer_rev: &str) -> RegionPairCheck {
    let key = (me.to_owned(), peer_rev.to_owned());
    {
        let st = shared.lock().expect("state");
        if let Some(hit) = st.region_pair_cache.get(&key) {
            return hit.clone();
        }
    }
    let check = if me == peer_rev || repo.is_ancestor(peer_rev, me) {
        RegionPairCheck {
            peer_is_ancestor: true,
            conflicts: Vec::new(),
            clean_union: true,
        }
    } else {
        let found = conflicts(repo, me, peer_rev);
        let clean_union = found.is_empty() || can_union_cleanly(repo, me, peer_rev);
        RegionPairCheck {
            peer_is_ancestor: false,
            conflicts: found,
            clean_union,
        }
    };
    {
        let mut st = shared.lock().expect("state");
        if st.region_pair_cache.len() >= MAX_REGION_PAIR_CACHE {
            st.region_pair_cache.clear();
        }
        st.region_pair_cache.insert(key, check.clone());
    }
    check
}

struct PeerEditCheck {
    peer: String,
    found: Vec<FileConflict>,
    unioned: BTreeSet<String>,
}

struct PeerEditTarget {
    peer: String,
    snap: String,
    /// True when both agents share `orig_base` with disjoint commit histories
    /// beyond `orig_base` and completely disjoint changed file sets: a 3-way
    /// merge cannot conflict, so `git merge-tree` can be skipped losslessly.
    disjoint_from_base: bool,
}

fn collect_peer_targets(st: &State, agent: &str) -> Option<(String, Vec<PeerEditTarget>)> {
    let a = st.agents.get(agent)?;
    let me = a.snapshot.clone()?;
    let orig_base = st.base.as_str();
    let me_at_orig = a.base == orig_base;
    let me_commits = if me_at_orig {
        st.commits_since_base_cache.get(&me).and_then(|c| c.as_ref())
    } else {
        None
    };
    let me_files = &a.diff_files_from_base;
    let peers: Vec<PeerEditTarget> = st
        .agents
        .values()
        .filter(|p| p.name != agent)
        .filter_map(|p| {
            let snap = p.snapshot.clone()?;
            let peer_commits = if p.base == orig_base {
                st.commits_since_base_cache.get(&snap).and_then(|c| c.as_ref())
            } else {
                None
            };
            let disjoint_from_base = me_at_orig
                && p.base == orig_base
                && !me_files.is_empty()
                && !p.diff_files_from_base.is_empty()
                && me_files.is_disjoint(&p.diff_files_from_base)
                && matches!((me_commits, peer_commits), (Some(mc), Some(pc)) if mc.is_disjoint(pc));
            Some(PeerEditTarget {
                peer: p.name.clone(),
                snap,
                disjoint_from_base,
            })
        })
        .collect();
    Some((me, peers))
}

fn check_one_peer(repo: &Repo, me: &str, target: &PeerEditTarget) -> Option<PeerEditCheck> {
    if target.disjoint_from_base {
        return Some(PeerEditCheck {
            peer: target.peer.clone(),
            found: Vec::new(),
            unioned: BTreeSet::new(),
        });
    }
    let peer = target.peer.as_str();
    let snap = target.snap.as_str();
    if me == snap || repo.is_ancestor(snap, me) || repo.is_ancestor(me, snap) {
        return None;
    }
    let found = conflicts(repo, me, snap);
    let unioned = if found.is_empty() {
        BTreeSet::new()
    } else {
        let paths: Vec<String> = found.iter().map(|f| f.file.clone()).collect();
        repo.unionable_files(me, snap, &paths, &verify_union)
            .unwrap_or_default()
    };
    Some(PeerEditCheck {
        peer: peer.to_owned(),
        found,
        unioned,
    })
}

fn compute_peer_checks(repo: &Repo, me: &str, peers: &[PeerEditTarget]) -> Vec<PeerEditCheck> {
    let mut results = Vec::with_capacity(peers.len());
    let mut need_git: Vec<&PeerEditTarget> = Vec::new();
    for target in peers {
        if target.disjoint_from_base {
            results.push(PeerEditCheck {
                peer: target.peer.clone(),
                found: Vec::new(),
                unioned: BTreeSet::new(),
            });
        } else {
            need_git.push(target);
        }
    }
    if need_git.len() < 4 {
        results.extend(need_git.into_iter().filter_map(|t| check_one_peer(repo, me, t)));
        return results;
    }
    let workers = need_git.len().min(6);
    let chunk_size = need_git.len().div_ceil(workers);
    let parallel: Vec<PeerEditCheck> = std::thread::scope(|scope| {
        let handles: Vec<_> = need_git
            .chunks(chunk_size)
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .iter()
                        .filter_map(|t| check_one_peer(repo, me, t))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
    });
    results.extend(parallel);
    results
}

fn apply_peer_checks(st: &mut State, agent: &str, checks: Vec<PeerEditCheck>) {
    for PeerEditCheck { peer, found, unioned } in checks {
        if !st.agents.contains_key(&peer) {
            continue;
        }
        let (owner, yielder) = owner_of(st, agent, &peer);
        let (owner, yielder) = (owner.to_owned(), yielder.to_owned());
        // Forget alerts of this pair that no longer conflict, so a new
        // collision in the same file is reported again.
        let live: Vec<&str> = found.iter().map(|f| f.file.as_str()).collect();
        st.region_alerted.retain(|(y, o, f)| {
            !(((y == agent && o == &peer) || (y == &peer && o == agent)) && !live.contains(&f.as_str()))
        });
        st.region_unioned.retain(|(y, o, f)| {
            !(((y == agent && o == &peer) || (y == &peer && o == agent)) && !live.contains(&f.as_str()))
        });
        let new: Vec<FileConflict> = found
            .into_iter()
            .filter(|f| {
                !st.region_alerted
                    .contains(&(yielder.clone(), owner.clone(), f.file.clone()))
                    && !st
                        .region_unioned
                        .contains(&(yielder.clone(), owner.clone(), f.file.clone()))
            })
            .collect();
        if new.is_empty() {
            continue;
        }
        // Per-file verified union filtering: files whose overlaps are pure
        // insertions or additive imports that pass `verify_union` (AST parse,
        // balanced brackets, zero duplicate definitions) need no live action.
        let (auto_unioned, remaining): (Vec<FileConflict>, Vec<FileConflict>) =
            new.into_iter().partition(|f| unioned.contains(&f.file));
        if !auto_unioned.is_empty() {
            for f in &auto_unioned {
                st.region_unioned
                    .insert((yielder.clone(), owner.clone(), f.file.clone()));
            }
            st.log(
                "region_union",
                json!({
                    "yielder": yielder,
                    "owner": owner,
                    "files": auto_unioned.iter().map(|f| &f.file).collect::<Vec<_>>()
                }),
            );
        }
        if remaining.is_empty() {
            continue;
        }
        // Hunks are oriented from `agent`'s side; flip them for the notice if
        // the peer is the one who yields.
        let new: Vec<FileConflict> = if yielder == agent {
            remaining
        } else {
            remaining
                .into_iter()
                .map(|f| FileConflict {
                    file: f.file,
                    mine: f.theirs,
                    theirs: f.mine,
                })
                .collect()
        };
        // Nothing to do about it before one of them finishes: asking an agent to
        // take its lines out now would only make it wait for the teammate.
        if st.first_ready_goes_first() {
            for f in &new {
                st.region_alerted
                    .insert((yielder.clone(), owner.clone(), f.file.clone()));
            }
            st.log(
                "region_overlap",
                json!({ "agents": [&yielder, &owner], "files": new.iter().map(|f| &f.file).collect::<Vec<_>>() }),
            );
            continue;
        }
        let already_alerted_files: BTreeSet<String> = st
            .region_alerted
            .iter()
            .filter(|(y, o, _)| y == &yielder && o != &owner)
            .map(|(_, _, f)| f.clone())
            .collect();
        for f in &new {
            st.region_alerted
                .insert((yielder.clone(), owner.clone(), f.file.clone()));
        }
        st.region_yields.insert((yielder.clone(), owner.clone()));
        let notice_files: Vec<FileConflict> = new
            .into_iter()
            .filter(|f| !already_alerted_files.contains(&f.file))
            .collect();
        if notice_files.is_empty() {
            continue;
        }
        let owner_finished = st.agents[&owner].status.done();
        let text = render(&owner, owner_finished, &notice_files);
        st.log(
            "region_conflict",
            json!({ "yielder": yielder, "owner": owner, "detected_by": agent, "files": notice_files.iter().map(|f| &f.file).collect::<Vec<_>>() }),
        );
        if let Some(a) = st.agents.get_mut(&yielder) {
            a.region_notes.push(text);
            a.stats.region_conflicts += 1;
        }
    }
}

/// After an edit of `agent`: check its latest snapshot against every peer's,
/// and queue a notice for the yielding side of every new collision.
pub fn after_edit(st: &mut State, agent: &str) {
    let Some((me, peers)) = collect_peer_targets(st, agent) else {
        return;
    };
    let checks = compute_peer_checks(&st.repo, &me, &peers);
    apply_peer_checks(st, agent, checks);
}

/// Lock-free variant of [`after_edit`] for live daemon `PostToolUse` hooks:
/// runs all pairwise `git merge-tree`, `git diff`, and `virtual_merge_union`
/// checks outside `shared.lock()`, holding the mutex only for metadata read/write.
pub fn after_edit_unlocked(shared: &Shared, agent: &str) {
    let (repo, me, peers) = {
        let st = shared.lock().expect("state");
        let Some((me, peers)) = collect_peer_targets(&st, agent) else {
            return;
        };
        (st.repo.clone(), me, peers)
    };
    if peers.is_empty() {
        return;
    }
    let checks = compute_peer_checks(&repo, &me, &peers);
    let mut st = shared.lock().expect("state");
    if st.agents.get(agent).and_then(|a| a.snapshot.as_deref()) != Some(me.as_str()) {
        return;
    }
    apply_peer_checks(&mut st, agent, checks);
}

/// A hand-off just merged into an agent's worktree.
pub struct Handoff {
    /// The message for the agent.
    pub text: String,
    /// The agent's commit just before the first merge of the batch.
    pub before: Option<String>,
    /// The agent had yielded lines to one of these owners, so it may still
    /// have to rewrite them on top of the owner's version.
    pub yielded: bool,
}

/// Merge a finished owner's work into `agent`'s worktree, leaving git's
/// conflict markers for the agent to resolve (held until they are gone, see
/// `live::finish_pending_merge`). `Some(block)` when there are conflicts;
/// `None` when the merge was clean (recorded as merged) or failed (logged).
fn merge_with_markers(
    st: &mut State,
    agent: &str,
    wt: &dyn Workspace,
    peer: &str,
    head: &str,
    msg: &str,
) -> Option<Gate> {
    let pre_merge_head = wt.head(&st.repo).unwrap_or_else(|_| st.agents[agent].base.clone());
    match wt.merge_keep_conflicts(&st.repo, head, msg) {
        Ok(out) if !out.clean => {
            if let Some(a) = st.agents.get_mut(agent) {
                a.pending_conflicts = out.conflicted_files.clone();
                a.pending_peer = Some((peer.to_owned(), head.to_owned(), pre_merge_head));
                a.merged_producers.insert(peer.to_owned());
                a.stats.merges.push(peer.to_owned());
            }
            st.log(
                "region_handoff_markers",
                json!({ "agent": agent, "owner": peer, "files": out.conflicted_files }),
            );
            // Say exactly where the conflicts are and what the other side was
            // for, so the agent resolves them instead of investigating.
            let mut places = Vec::new();
            for f in &out.conflicted_files {
                let n = wt
                    .read_file(f)
                    .map(|t| t.lines().filter(|l| l.starts_with("<<<<<<< ")).count())
                    .unwrap_or(0);
                places.push(format!("{f} ({n} conflict{})", if n == 1 { "" } else { "s" }));
            }
            let theirs = st
                .dir
                .task_of(&seamlock_core::AgentId::new(peer))
                .map(|t| format!(" Their ticket: \"{t}\"."))
                .unwrap_or_default();
            Some(Gate::Block(format!(
                "[seamlock] `{peer}` finished, and its work overlaps yours. Seamlock merged it into your worktree and \
                 left git's conflict markers in: {}. In each conflict, the part between `<<<<<<<` and `=======` is \
                 yours and the part between `=======` and `>>>>>>>` is `{peer}`'s finished code.{theirs} Keep their \
                 code working and add your change next to it or on top of it, remove all markers, do not run \
                 `git merge --abort` or `git reset` (Seamlock commits the merge for you), run your check, then finish. \
                 There is nothing else to investigate: the rest of their work merged cleanly.",
                places.join(", ")
            )))
        }
        Ok(_) => {
            let new_base = st.advance_base(&st.agents[agent].base.clone(), head);
            if let Some(a) = st.agents.get_mut(agent) {
                a.base = new_base;
                a.merged_producers.insert(peer.to_owned());
                a.merged_revs.insert(peer.to_owned(), head.to_owned());
            }
            None
        }
        Err(e) => {
            st.log("error", json!({ "agent": agent, "error": e.to_string() }));
            None
        }
    }
}

/// Outcome of the region part of the finish gate.
pub enum Gate {
    Clear,
    /// Conflicts with running owners: wait for them (names), or block with the text.
    Wait(Vec<String>, String),
    Block(String),
    /// Finished owners' work was handed over: progress, not a liveness block.
    Handoff(Handoff),
}

/// The region part of the finish gate for `agent` (write-set validation).
///
/// `may_wait`: the agent is still within its wait budget. Hand-offs are then
/// deferred while owners it yielded to are still running, so that all of them
/// are handed over in one batch (group commit, Gray): every hand-off costs the
/// agent a re-test turn on its whole context.
pub fn gate(st: &mut State, agent: &str, may_wait: bool) -> Gate {
    let wt = st.agents[agent].workspace.clone();
    let me = match wt.snapshot(&st.repo) {
        Ok(c) => c,
        Err(e) => {
            st.log("error", json!({ "agent": agent, "error": e.to_string() }));
            return Gate::Clear;
        }
    };
    let my_rank = st.agents[agent].rank;
    // Order finished peers topologically (producers before consumers) so
    // transitive hand-offs compose cleanly without ordering conflicts.
    let order = crate::run::merge_order(st);
    let finished: Vec<(String, Arc<dyn Workspace>, String)> = order
        .into_iter()
        .filter_map(|name| st.agents.get(&name))
        .filter(|p| p.name != agent && p.status.done())
        .map(|p| (p.name.clone(), p.workspace.clone(), p.branch.clone()))
        .collect();
    let mut heads = Vec::new();
    let mut first_conflict: Option<(String, String, Vec<FileConflict>)> = None;
    for (peer, p_wt, p_branch) in finished {
        let _ = p_wt.commit_if_dirty(&st.repo, &format!("agent {peer}: work committed by seamlock"));
        let Ok(head) = st.repo.rev_parse(&p_branch) else {
            continue;
        };
        if st.repo.is_ancestor(&head, &me) {
            if let Some(a) = st.agents.get_mut(agent) {
                a.merged_producers.insert(peer.clone());
                a.merged_revs.entry(peer).or_insert(head);
            }
            continue;
        }
        let found = conflicts(&st.repo, &me, &head);
        if !found.is_empty() && !can_union_cleanly(&st.repo, &me, &head) {
            first_conflict = Some((peer, head, found));
            break;
        }
        let union: Vec<String> = found.into_iter().map(|f| f.file).collect();
        heads.push((peer, head, union));
    }
    // Running owners (lower rank): check BEFORE handing off or leaving conflict
    // markers from already-finished peers so group commit batches all overlapping
    // owners into one reconciliation turn instead of one per peer.
    let running: Vec<(String, String)> = st
        .agents
        .values()
        .filter(|p| p.name != agent && p.status == Status::Running && p.rank < my_rank)
        .filter_map(|p| p.snapshot.clone().map(|s| (p.name.clone(), s)))
        .collect();
    let mut owners = Vec::new();
    let mut text = String::new();
    for (peer, snap) in running {
        if st.repo.is_ancestor(&snap, &me) {
            continue;
        }
        let found = conflicts(&st.repo, &me, &snap);
        if !found.is_empty() && can_union_cleanly(&st.repo, &me, &snap) {
            // Verified union (pure insertions / additive imports): integration combines them.
            continue;
        } else if !found.is_empty() {
            for f in &found {
                st.region_alerted
                    .insert((agent.to_owned(), peer.clone(), f.file.clone()));
            }
            st.region_yields.insert((agent.to_owned(), peer.clone()));
            text.push_str(&render(&peer, false, &found));
            owners.push(peer);
        } else if st.region_yields.contains(&(agent.to_owned(), peer.clone()))
            && !st.agents[agent].merged_producers.contains(&peer)
        {
            let _ = writeln!(
                text,
                "[seamlock] You yielded lines to agent `{peer}`, which is still working. Do not wait, poll or \
                 schedule anything: finish the rest of your work and try to finish again. When `{peer}` finishes, \
                 Seamlock merges their version into your worktree, and you then add any change your feature needs \
                 to those lines on top of it."
            );
            owners.push(peer);
        }
    }
    if may_wait && owners.iter().any(|o| st.may_wait(agent, o)) {
        return Gate::Wait(owners, text);
    }
    if let Some((peer, head, found)) = first_conflict {
        st.log(
            "stop",
            json!({ "agent": agent, "decision": "block", "reason": "region_conflict", "owner": peer, "files": found.iter().map(|f| &f.file).collect::<Vec<_>>() }),
        );
        st.region_yields.insert((agent.to_owned(), peer.clone()));
        let _ = wt.commit_if_dirty(
            &st.repo,
            &format!("seamlock: checkpoint of {agent} before {peer}'s finished work"),
        );
        let msg = format!("seamlock: hand-off of {peer}'s regions to {agent}");
        if let Some(g) = merge_with_markers(st, agent, wt.as_ref(), &peer, &head, &msg) {
            return g;
        }
        let real: Vec<FileConflict> = if found.iter().any(|f| !insert_only(f)) {
            found.into_iter().filter(|f| !insert_only(f)).collect()
        } else {
            found
        };
        return Gate::Block(render(&peer, true, &real));
    }
    if !owners.is_empty() && may_wait {
        return Gate::Wait(owners, text);
    }
    // Pending hand-offs: this agent yielded lines to these finished peers, or
    // shares insert-only points with them. Bring their versions in sequentially,
    // re-checking against the updated worktree at each step so multi-peer
    // unions never conflict or leak unmerged state.
    let mut handed = Vec::new();
    let mut combined = false;
    let mut before: Option<String> = None;
    let mut yielded_any = false;
    for (peer, head, initial_union) in heads {
        let yielded = st.region_yields.contains(&(agent.to_owned(), peer.clone()));
        // A teammate merged before but changed since must be merged again.
        if (!yielded && initial_union.is_empty()) || st.has_latest(agent, &peer, &head) {
            continue;
        }
        let _ = wt.commit_if_dirty(
            &st.repo,
            &format!("seamlock: checkpoint of {agent} before hand-off from {peer}"),
        );
        let cur_wt = wt.head(&st.repo).unwrap_or_default();
        if !cur_wt.is_empty() && st.repo.is_ancestor(&head, &cur_wt) {
            let new_base = st.advance_base(&st.agents[agent].base.clone(), &head);
            if let Some(a) = st.agents.get_mut(agent) {
                a.base = new_base;
                a.merged_producers.insert(peer.clone());
                a.merged_revs.insert(peer, head);
            }
            continue;
        }
        if before.is_none() && !cur_wt.is_empty() {
            before = Some(cur_wt.clone());
        }
        let msg = format!("seamlock: hand-off of {peer}'s regions to {agent}");
        let mut used_union = false;
        let merged = match wt.merge_into(&st.repo, &head, &msg) {
            Ok(m) if m.clean => Ok(m),
            Ok(m) => {
                used_union = true;
                wt.merge_into_union(&st.repo, &head, &msg, &m.conflicted_files, true, &verify_union)
            }
            Err(e) => Err(e),
        };
        match merged {
            Ok(m) if m.clean => {
                let new_base = st.advance_base(&st.agents[agent].base.clone(), &head);
                if let Some(a) = st.agents.get_mut(agent) {
                    a.base = new_base;
                    a.merged_producers.insert(peer.clone());
                    a.merged_revs.insert(peer.clone(), head.clone());
                    a.stats.merges.push(peer.clone());
                }
                st.log(
                    "region_handoff",
                    json!({ "agent": agent, "owner": peer, "combined": used_union }),
                );
                st.region_yields.remove(&(agent.to_owned(), peer.clone()));
                combined |= used_union;
                // When `merge_into_union` combined both sides' additions, the
                // agent kept its own change and did not leave lines out.
                yielded_any |= yielded && !used_union;
                handed.push(format!("`{peer}`"));
            }
            Ok(m) => {
                st.log(
                    "region_handoff_conflict",
                    json!({ "agent": agent, "owner": peer, "files": m.conflicted_files }),
                );
                // If earlier peers were already handed over in this batch, let
                // the agent digest and test those first; otherwise block on
                // this conflict directly (never fall through to Gate::Clear!).
                if !handed.is_empty() {
                    break;
                }
                // Put the conflict in front of the agent: merge again, this
                // time leaving git's conflict markers in its worktree, and
                // hold it until they are resolved (as peer merge does). Asked
                // only to "resolve against the finished version", agents
                // could not see what to reconcile and ran out of attempts.
                st.region_yields.insert((agent.to_owned(), peer.clone()));
                if let Some(g) = merge_with_markers(st, agent, wt.as_ref(), &peer, &head, &msg) {
                    return g;
                }
                // Merged cleanly after all (the worktree changed since).
                handed.push(format!("`{peer}`"));
                continue;
            }
            Err(e) => {
                st.log("error", json!({ "agent": agent, "error": e.to_string() }));
                if !handed.is_empty() {
                    break;
                }
                return Gate::Block(format!(
                    "[seamlock] Could not merge finished agent `{peer}` into your worktree ({e}). \
                     Check `git status`, ensure your worktree is clean, run tests, and finish again."
                ));
            }
        }
    }
    if !handed.is_empty() {
        let _ = st.refresh(agent);
        let how = if combined {
            "Where you and they added code at the same places, both additions are kept (theirs first)."
        } else {
            "The merges were clean: you had left their lines alone."
        };
        return Gate::Handoff(Handoff {
            text: format!(
                "[seamlock] {} finished, and Seamlock merged their finished work into your worktree. {how} If your \
                 feature needs to change the lines they own, do it now, on top of their version. Run the tests and \
                 finish.",
                handed.join(", ")
            ),
            before,
            yielded: yielded_any,
        });
    }
    if owners.is_empty() {
        Gate::Clear
    } else {
        Gate::Wait(owners, text)
    }
}

/// Lock-free variant of [`merge_with_markers`]: drops `State`'s mutex around
/// all workspace operations (`head`, `merge_keep_conflicts`, `read_file`).
#[allow(clippy::too_many_arguments)]
fn merge_with_markers_unlocked<'a>(
    shared: &'a Shared,
    st: MutexGuard<'a, State>,
    agent: &str,
    wt: &dyn Workspace,
    peer: &str,
    head: &str,
    msg: &str,
    known_pre_merge_head: Option<String>,
) -> (MutexGuard<'a, State>, Option<Gate>) {
    let repo = st.repo.clone();
    let fallback_base = st
        .agents
        .get(agent)
        .map(|a| a.base.clone())
        .unwrap_or_else(|| st.base.clone());
    let finished: Vec<(String, String)> = st
        .agents
        .values()
        .filter(|p| p.name != agent && p.status.done())
        .map(|p| (p.name.clone(), p.branch.clone()))
        .collect();
    drop(st);

    let pre_merge_head = known_pre_merge_head
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| wt.head(&repo).unwrap_or(fallback_base));
    let merge_res = wt.merge_keep_conflicts(&repo, head, msg);
    let places = match &merge_res {
        Ok(out) if !out.clean => out
            .conflicted_files
            .iter()
            .map(|f| {
                let n = wt
                    .read_file(f)
                    .map(|t| t.lines().filter(|l| l.starts_with("<<<<<<< ")).count())
                    .unwrap_or(0);
                format!("{f} ({n} conflict{})", if n == 1 { "" } else { "s" })
            })
            .collect::<Vec<_>>(),
        _ => Vec::new(),
    };

    // Everyone whose finished work came with it, also through another's.
    let brought: Vec<String> = finished
        .into_iter()
        .filter(|(_, branch)| repo.rev_parse(branch).is_ok_and(|h| repo.is_ancestor(&h, head)))
        .map(|(name, _)| name)
        .collect();

    let mut st = shared.lock().expect("state");
    match merge_res {
        Ok(out) if !out.clean => {
            if let Some(a) = st.agents.get_mut(agent) {
                a.pending_conflicts = out.conflicted_files.clone();
                a.pending_peer = Some((peer.to_owned(), head.to_owned(), pre_merge_head));
                a.conflict_turns += 1;
                for p in peer.split("`, `").map(str::to_owned).chain(brought) {
                    if a.merged_producers.insert(p.clone()) {
                        a.stats.merges.push(p);
                    }
                }
            }
            st.log(
                "region_handoff_markers",
                json!({ "agent": agent, "owner": peer, "files": out.conflicted_files }),
            );
            // `peer` names several (`a`, `b`) when their combined work came.
            let theirs: String = peer
                .split("`, `")
                .filter_map(|p| Some((p, st.dir.task_of(&seamlock_core::AgentId::new(p))?)))
                .map(|(p, t)| {
                    if p == peer {
                        format!(" Their ticket: \"{t}\".")
                    } else {
                        format!(" `{p}`'s ticket: \"{t}\".")
                    }
                })
                .collect();
            let block = Gate::Block(format!(
                "[seamlock] `{peer}` finished, and its work overlaps yours. Seamlock merged it into your worktree and \
                 left git's conflict markers in: {}. In each conflict, the part between `<<<<<<<` and `=======` is \
                 yours and the part between `=======` and `>>>>>>>` is `{peer}`'s finished code.{theirs} Keep their \
                 code working and add your change next to it or on top of it, remove all markers, do not run \
                 `git merge --abort` or `git reset` (Seamlock commits the merge for you), run your check, then finish. \
                 There is nothing else to investigate: the rest, and all other finished work, merged cleanly.",
                places.join(", ")
            ));
            (st, Some(block))
        }
        Ok(_) => {
            if let Some(cur_base) = st.agents.get(agent).map(|a| a.base.clone()) {
                let new_base = st.advance_base(&cur_base, head);
                if let Some(a) = st.agents.get_mut(agent) {
                    a.base = new_base;
                    // Several at once: the gate records their revisions on its next pass.
                    a.merged_producers.extend(peer.split("`, `").map(str::to_owned));
                    if !peer.contains('`') {
                        a.merged_revs.insert(peer.to_owned(), head.to_owned());
                    }
                }
            }
            (st, None)
        }
        Err(e) => {
            st.log("error", json!({ "agent": agent, "error": e.to_string() }));
            (st, None)
        }
    }
}

/// The finished teammates an agent collides with, as one merge to resolve
/// instead of one turn for each: finished work fits together (each finish was
/// checked against the earlier ones), so it is combined first. Whoever does not
/// combine cleanly is left for the next round. Names are joined as "a`, `b".
///
/// `others` finished without colliding. Their work comes along: without it the
/// merged code can miss what it calls, and an agent spent 90 seconds writing a
/// stand-in for a function a teammate had long finished (2026-12-24).
fn combine_colliding(
    repo: &Repo,
    me: &str,
    colliding: Vec<(String, String, Vec<FileConflict>)>,
    others: &[(String, String, Vec<String>)],
) -> Option<(String, String, Vec<FileConflict>)> {
    let mut all = colliding.into_iter();
    let (first, mut head, found) = all.next()?;
    let mut names = vec![first];
    for (peer, h, _) in all {
        if let Ok(Some(both)) = repo.virtual_merge_union(&head, &h, &verify_union) {
            head = both;
            names.push(peer);
        }
    }
    let alone = head.clone();
    for (_, h, _) in others {
        if let Ok(Some(both)) = repo.virtual_merge_union(&head, h, &verify_union) {
            head = both;
        }
    }
    let found = if names.len() > 1 || head != alone {
        conflicts(repo, me, &head)
    } else {
        found
    };
    Some((names.join("`, `"), head, found))
}

/// Lock-free variant of [`gate`] for live finish-gate handling:
/// - Drops `State`'s mutex around every workspace RPC and git operation so
///   concurrent hooks from other agents never stall behind a waiting peer.
/// - Reuses cached snapshots for non-local workspaces and skips redundant
///   `commit_if_dirty` calls on finished remote peers whose branch already
///   matches their latest snapshot.
/// - Memoises pairwise `(me, peer)` merge-tree / union checks by commit SHA.
pub fn gate_unlocked<'a>(
    shared: &'a Shared,
    mut st: MutexGuard<'a, State>,
    agent: &str,
    may_wait: bool,
) -> (MutexGuard<'a, State>, Gate) {
    let Some((wt, repo, cached_snap, my_rank)) = st
        .agents
        .get(agent)
        .map(|a| (a.workspace.clone(), st.repo.clone(), a.snapshot.clone(), a.rank))
    else {
        return (st, Gate::Clear);
    };

    let me = if wt.local_path().is_none()
        && let Some(s) = cached_snap
    {
        s
    } else {
        drop(st);
        let snap_res = wt.snapshot(&repo);
        st = shared.lock().expect("state");
        match snap_res {
            Ok(c) => {
                if let Some(a) = st.agents.get_mut(agent)
                    && a.snapshot.is_none()
                {
                    a.snapshot = Some(c.clone());
                }
                c
            }
            Err(e) => {
                st.log("error", json!({ "agent": agent, "error": e.to_string() }));
                return (st, Gate::Clear);
            }
        }
    };

    // Order finished peers topologically (producers before consumers) so
    // transitive hand-offs compose cleanly without ordering conflicts.
    let order = crate::run::merge_order(&st);
    #[allow(clippy::type_complexity)]
    let finished: Vec<(String, Arc<dyn Workspace>, String, Option<String>)> = order
        .into_iter()
        .filter_map(|name| st.agents.get(&name))
        .filter(|p| p.name != agent && p.status.done())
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

    // Resolve each finished peer's head and pair-check outside `State`'s mutex.
    let finished_checked: Vec<(String, String, RegionPairCheck)> = if finished.len() < 4 {
        finished
            .into_iter()
            .filter_map(|(peer, p_wt, p_branch, p_snap)| {
                let existing = repo.rev_parse(&p_branch).ok();
                let needs_commit =
                    p_wt.local_path().is_some() || existing.is_none() || (p_snap.is_some() && p_snap != existing);
                if needs_commit {
                    let _ = p_wt.commit_if_dirty(&repo, &format!("agent {peer}: work committed by seamlock"));
                }
                let head = repo.rev_parse(&p_branch).ok()?;
                let pair = cached_region_pair(shared, &repo, &me, &head);
                Some((peer, head, pair))
            })
            .collect()
    } else {
        let workers = finished.len().min(6);
        let chunk_size = finished.len().div_ceil(workers);
        std::thread::scope(|scope| {
            let handles: Vec<_> = finished
                .chunks(chunk_size)
                .map(|chunk| {
                    let repo = &repo;
                    let me = &me;
                    scope.spawn(move || {
                        chunk
                            .iter()
                            .filter_map(|(peer, p_wt, p_branch, p_snap)| {
                                let existing = repo.rev_parse(p_branch).ok();
                                let needs_commit = p_wt.local_path().is_some()
                                    || existing.is_none()
                                    || (p_snap.is_some() && p_snap != &existing);
                                if needs_commit {
                                    let _ = p_wt
                                        .commit_if_dirty(repo, &format!("agent {peer}: work committed by seamlock"));
                                }
                                let head = repo.rev_parse(p_branch).ok()?;
                                let pair = cached_region_pair(shared, repo, me, &head);
                                Some((peer.clone(), head, pair))
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
        })
    };

    let mut ancestors = Vec::new();
    let mut heads = Vec::new();
    let mut colliding: Vec<(String, String, Vec<FileConflict>)> = Vec::new();
    for (peer, head, pair) in finished_checked {
        if pair.peer_is_ancestor {
            ancestors.push((peer, head));
            continue;
        }
        if !pair.conflicts.is_empty() && !pair.clean_union {
            colliding.push((peer, head, pair.conflicts));
            continue;
        }
        let union: Vec<String> = pair.conflicts.into_iter().map(|f| f.file).collect();
        heads.push((peer, head, union));
    }

    let first_conflict = combine_colliding(&repo, &me, colliding, &heads);

    st = shared.lock().expect("state");
    if !st.agents.contains_key(agent) {
        return (st, Gate::Clear);
    }
    if let Some(a) = st.agents.get_mut(agent) {
        for (peer, head) in ancestors {
            a.merged_producers.insert(peer.clone());
            a.merged_revs.entry(peer).or_insert(head);
        }
    }

    // Running owners (lower rank): check BEFORE merging conflict markers from
    // already-finished peers so group commit waits silently for running owners
    // and reconciles once instead of taking one conflict turn per peer.
    let running: Vec<(String, String)> = st
        .agents
        .values()
        .filter(|p| {
            p.name != agent
                && p.status == Status::Running
                && (p.rank < my_rank || st.first_ready_goes_first() && st.lets_go_first(agent, &p.name))
        })
        .filter_map(|p| p.snapshot.clone().map(|s| (p.name.clone(), s)))
        .collect();
    drop(st);

    let running_checked: Vec<(String, RegionPairCheck)> = if running.len() < 4 {
        running
            .into_iter()
            .map(|(peer, snap)| {
                let pair = cached_region_pair(shared, &repo, &me, &snap);
                (peer, pair)
            })
            .collect()
    } else {
        let workers = running.len().min(6);
        let chunk_size = running.len().div_ceil(workers);
        std::thread::scope(|scope| {
            let handles: Vec<_> = running
                .chunks(chunk_size)
                .map(|chunk| {
                    let repo = &repo;
                    let me = &me;
                    scope.spawn(move || {
                        chunk
                            .iter()
                            .map(|(peer, snap)| (peer.clone(), cached_region_pair(shared, repo, me, snap)))
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
        })
    };

    st = shared.lock().expect("state");
    if !st.agents.contains_key(agent) {
        return (st, Gate::Clear);
    }
    let mut owners = Vec::new();
    let mut overtaken = Vec::new();
    let mut text = String::new();
    for (peer, pair) in running_checked {
        if !st.agents.get(&peer).is_some_and(|p| p.status == Status::Running) {
            continue;
        }
        if pair.peer_is_ancestor {
            continue;
        }
        if !pair.conflicts.is_empty() && pair.clean_union {
            // Verified union (pure insertions / additive imports): integration combines them.
            continue;
        } else if !pair.conflicts.is_empty() && st.first_ready_goes_first() {
            if st.lets_go_first(agent, &peer) {
                text.push_str(&render(&peer, false, &pair.conflicts));
                owners.push(peer);
            } else {
                overtaken.push(peer);
            }
        } else if !pair.conflicts.is_empty() {
            for f in &pair.conflicts {
                st.region_alerted
                    .insert((agent.to_owned(), peer.clone(), f.file.clone()));
            }
            st.region_yields.insert((agent.to_owned(), peer.clone()));
            text.push_str(&render(&peer, false, &pair.conflicts));
            owners.push(peer);
        } else if st.region_yields.contains(&(agent.to_owned(), peer.clone()))
            && !st.agents[agent].merged_producers.contains(&peer)
        {
            let _ = writeln!(
                text,
                "[seamlock] You yielded lines to agent `{peer}`, which is still working. Do not wait, poll or \
                 schedule anything: finish the rest of your work and try to finish again. When `{peer}` finishes, \
                 Seamlock merges their version into your worktree, and you then add any change your feature needs \
                 to those lines on top of it."
            );
            owners.push(peer);
        }
    }
    if owners.is_empty() && first_conflict.is_none() && !overtaken.is_empty() {
        st.log("region_first", json!({ "agent": agent, "before": overtaken }));
    }
    if may_wait && owners.iter().any(|o| st.may_wait(agent, o)) {
        return (st, Gate::Wait(owners, text));
    }
    if let Some((peer, head, found)) = first_conflict {
        st.log(
            "stop",
            json!({ "agent": agent, "decision": "block", "reason": "region_conflict", "owner": peer, "files": found.iter().map(|f| &f.file).collect::<Vec<_>>() }),
        );
        for p in peer.split("`, `") {
            st.region_yields.insert((agent.to_owned(), p.to_owned()));
        }
        drop(st);
        let pre_head = wt
            .commit_if_dirty(
                &repo,
                &format!("seamlock: checkpoint of {agent} before {peer}'s finished work"),
            )
            .ok();
        st = shared.lock().expect("state");
        let msg = format!("seamlock: hand-off of {peer}'s regions to {agent}");
        let (st2, maybe_gate) =
            merge_with_markers_unlocked(shared, st, agent, wt.as_ref(), &peer, &head, &msg, pre_head);
        if let Some(g) = maybe_gate {
            return (st2, g);
        }
        let real: Vec<FileConflict> = if found.iter().any(|f| !insert_only(f)) {
            found.into_iter().filter(|f| !insert_only(f)).collect()
        } else {
            found
        };
        return (st2, Gate::Block(render(&peer, true, &real)));
    }
    if !owners.is_empty() && may_wait {
        return (st, Gate::Wait(owners, text));
    }

    // Pending hand-offs: bring finished peers' versions in sequentially,
    // dropping `State`'s mutex around every workspace RPC.
    let mut handed = Vec::new();
    let mut combined = false;
    let mut before: Option<String> = None;
    let mut yielded_any = false;
    for (peer, head, initial_union) in heads {
        let yielded = st.region_yields.contains(&(agent.to_owned(), peer.clone()));
        if (!yielded && initial_union.is_empty()) || st.has_latest(agent, &peer, &head) {
            continue;
        }
        drop(st);
        let cur_wt = match wt.commit_if_dirty(
            &repo,
            &format!("seamlock: checkpoint of {agent} before hand-off from {peer}"),
        ) {
            Ok(h) if !h.is_empty() => h,
            _ => wt.head(&repo).unwrap_or_default(),
        };
        if !cur_wt.is_empty() && repo.is_ancestor(&head, &cur_wt) {
            st = shared.lock().expect("state");
            if let Some(cur_base) = st.agents.get(agent).map(|a| a.base.clone()) {
                let new_base = st.advance_base(&cur_base, &head);
                if let Some(a) = st.agents.get_mut(agent) {
                    a.base = new_base;
                    a.merged_producers.insert(peer.clone());
                    a.merged_revs.insert(peer, head);
                }
            }
            continue;
        }
        if before.is_none() && !cur_wt.is_empty() {
            before = Some(cur_wt.clone());
        }
        let msg = format!("seamlock: hand-off of {peer}'s regions to {agent}");
        let mut used_union = false;
        let merged = match wt.merge_into(&repo, &head, &msg) {
            Ok(m) if m.clean => Ok(m),
            Ok(m) => {
                used_union = true;
                wt.merge_into_union(&repo, &head, &msg, &m.conflicted_files, true, &verify_union)
            }
            Err(e) => Err(e),
        };
        st = shared.lock().expect("state");
        match merged {
            Ok(m) if m.clean => {
                if let Some(cur_base) = st.agents.get(agent).map(|a| a.base.clone()) {
                    let new_base = st.advance_base(&cur_base, &head);
                    if let Some(a) = st.agents.get_mut(agent) {
                        a.base = new_base;
                        a.merged_producers.insert(peer.clone());
                        a.merged_revs.insert(peer.clone(), head.clone());
                        a.stats.merges.push(peer.clone());
                    }
                }
                st.log(
                    "region_handoff",
                    json!({ "agent": agent, "owner": peer, "combined": used_union }),
                );
                st.region_yields.remove(&(agent.to_owned(), peer.clone()));
                combined |= used_union;
                // When `merge_into_union` combined both sides' additions, the
                // agent kept its own change and did not leave lines out.
                yielded_any |= yielded && !used_union;
                handed.push(format!("`{peer}`"));
            }
            Ok(m) => {
                st.log(
                    "region_handoff_conflict",
                    json!({ "agent": agent, "owner": peer, "files": m.conflicted_files }),
                );
                if !handed.is_empty() {
                    break;
                }
                st.region_yields.insert((agent.to_owned(), peer.clone()));
                let (st2, maybe_gate) = merge_with_markers_unlocked(
                    shared,
                    st,
                    agent,
                    wt.as_ref(),
                    &peer,
                    &head,
                    &msg,
                    (!cur_wt.is_empty()).then_some(cur_wt),
                );
                st = st2;
                if let Some(g) = maybe_gate {
                    return (st, g);
                }
                handed.push(format!("`{peer}`"));
                continue;
            }
            Err(e) => {
                st.log("error", json!({ "agent": agent, "error": e.to_string() }));
                if !handed.is_empty() {
                    break;
                }
                return (
                    st,
                    Gate::Block(format!(
                        "[seamlock] Could not merge finished agent `{peer}` into your worktree ({e}). \
                         Check `git status`, ensure your worktree is clean, run tests, and finish again."
                    )),
                );
            }
        }
    }
    if !handed.is_empty() {
        drop(st);
        let _ = crate::live::refresh_unlocked(shared, agent, false);
        st = shared.lock().expect("state");
        let how = if combined {
            "Where you and they added code at the same places, both additions are kept (theirs first)."
        } else {
            "The merges were clean: you had left their lines alone."
        };
        return (
            st,
            Gate::Handoff(Handoff {
                text: format!(
                    "[seamlock] {} finished, and Seamlock merged their finished work into your worktree. {how} If your \
                     feature needs to change the lines they own, do it now, on top of their version. Run the tests and \
                     finish.",
                    handed.join(", ")
                ),
                before,
                yielded: yielded_any,
            }),
        );
    }
    if owners.is_empty() {
        (st, Gate::Clear)
    } else {
        (st, Gate::Wait(owners, text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_definitions_are_counted_per_class_and_ignore_nested_closures() {
        let text = "class A:\n    def f(self):\n        pass\n\nclass B:\n    def f(self):\n        pass\n";
        let d = definitions("m.py", text);
        assert_eq!(d[&(SymbolKind::Method, "m.A.f".to_owned())], 1);
        assert_eq!(d[&(SymbolKind::Method, "m.B.f".to_owned())], 1);
        let twice = format!("{text}    def f(self):\n        return 2\n");
        assert!(!verify_union("m.py", &twice, text, text));
        assert_eq!(
            duplicate_definitions("m.py", &twice, text, text),
            vec!["m.B.f".to_owned()]
        );
        assert!(verify_union("m.py", text, text, text));

        // Two functions defining identically-named nested closures must NOT be
        // rejected as duplicate module-level definitions.
        let ours = "def alpha():\n    def helper():\n        return 1\n    return helper()\n";
        let theirs = "def beta():\n    def helper():\n        return 2\n    return helper()\n";
        let merged = format!("{ours}\n{theirs}");
        assert!(verify_union("m.py", &merged, ours, theirs));
    }

    #[test]
    fn unions_of_unparsed_files_must_keep_brackets_balanced() {
        let ours = ".a {\n  x: 1;\n}\n.q {\n  y: 1;\n}\n";
        let theirs = ".a {\n  x: 1;\n}\n.h {\n  y: 2;\n}\n";
        let lost_brace = ".a {\n  x: 1;\n}\n.q {\n  y: 1;\n.h {\n  y: 2;\n}\n";
        let whole = ".a {\n  x: 1;\n}\n.q {\n  y: 1;\n}\n.h {\n  y: 2;\n}\n";
        assert!(!verify_union("web/styles.css", lost_brace, ours, theirs));
        assert!(verify_union("web/styles.css", whole, ours, theirs));
    }

    #[test]
    fn verify_union_supports_rust_and_go() {
        let rs_a = "pub fn a() -> i32 { 1 }\n";
        let rs_b = "pub fn b() -> i32 { 2 }\n";
        let rs_dup = "pub fn a() -> i32 { 1 }\npub fn a() -> i32 { 2 }\n";
        assert!(verify_union("src/lib.rs", &format!("{rs_a}{rs_b}"), rs_a, rs_b));
        assert!(!verify_union("src/lib.rs", rs_dup, rs_a, rs_a));

        let go_a = "package p\nfunc A() int { return 1 }\n";
        let go_b = "package p\nfunc B() int { return 2 }\n";
        let go_dup = "package p\nfunc A() int { return 1 }\nfunc A() int { return 2 }\n";
        assert!(verify_union(
            "p/x.go",
            &format!("{go_a}\nfunc B() int {{ return 2 }}\n"),
            go_a,
            go_b
        ));
        assert!(!verify_union("p/x.go", go_dup, go_a, go_a));
    }
}

//! The contract-coherence protocol.
//!
//! Each agent's worktree is treated like a private cache and each program symbol
//! like a cache line. Only *contract* writes invalidate other agents, and only
//! the agents whose footprint (reads, uses, writes) includes the symbol.
//!
//! The [`Directory`] is a pure, deterministic state machine: it never performs
//! I/O. Callers (the daemon, tests, simulations) feed it observations and deliver
//! the returned [`Notice`]s to agents.

use crate::change::{BehaviorShift, ChangeKind, SymbolChange};
use crate::symbol::{Contract, SymbolId, UseSite};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AgentId(pub String);

impl AgentId {
    pub fn new(s: impl Into<String>) -> Self {
        AgentId(s.into())
    }
}

impl fmt::Display for AgentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for AgentId {
    fn from(s: &str) -> Self {
        AgentId(s.to_owned())
    }
}

/// Per-(agent, symbol) coherence state. An absent entry means "no interest" (I).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoherenceState {
    /// The agent reads or uses the symbol and has seen its latest contract.
    Shared,
    /// Another agent published a newer contract the agent has not acknowledged.
    Stale,
    /// The agent changed only the body of the symbol. Never blocks anyone.
    Body,
    /// The agent holds the contract lease of the symbol.
    Owner,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteKind {
    Contract,
    Body,
    Added,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NoticeKind {
    /// Another agent started changing the contract of a symbol you depend on.
    HeadsUp {
        by: AgentId,
        before: Option<Contract>,
        pending: Option<Contract>,
        breaking: bool,
    },
    /// Another agent published a new contract (`after == None` means removed).
    ContractChanged {
        by: AgentId,
        version: u64,
        before: Option<Contract>,
        after: Option<Contract>,
        rationale: Option<String>,
        /// Whether call sites written against `before` may break.
        breaking: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        reasons: Vec<String>,
    },
    /// You changed a contract whose lease is held by another agent.
    LeaseHeld { owner: AgentId },
    /// You added a new symbol with the same qualified name another agent already defined.
    DuplicateSymbol { owner: AgentId, existing: Option<Contract> },
    /// Another agent proposes an adjustment to a contract you own or published.
    Negotiation { from: AgentId, proposal: String },
    /// Non-blocking Tier-2 advisory: either another agent changed the body of a
    /// symbol you call (same signature) with a high-precision behavioral shift
    /// (`reverse == false`), or an already-finished peer (`by`) calls a symbol
    /// whose body you just shifted (`reverse == true`).
    BehavioralAdvisory {
        by: AgentId,
        shifts: Vec<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        reverse: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    pub to: AgentId,
    pub symbol: SymbolId,
    #[serde(flatten)]
    pub kind: NoticeKind,
    /// The recipient's own code that depends on the symbol.
    pub sites: Vec<UseSite>,
}

impl Notice {
    /// Render the notice as short, factual text suitable for injection into an
    /// agent's context (e.g. Claude Code hook `additionalContext`).
    pub fn render(&self) -> String {
        self.render_with(true)
    }

    /// The agent or session a notice is about (who changed, holds or defined
    /// the symbol, or proposes a change).
    pub fn source(&self) -> &AgentId {
        match &self.kind {
            NoticeKind::HeadsUp { by, .. }
            | NoticeKind::ContractChanged { by, .. }
            | NoticeKind::BehavioralAdvisory { by, .. } => by,
            NoticeKind::LeaseHeld { owner } | NoticeKind::DuplicateSymbol { owner, .. } => owner,
            NoticeKind::Negotiation { from, .. } => from,
        }
    }

    /// [`render`](Self::render), for a recipient whose completion is gated
    /// (`gated`) or not: interactive sessions have no finish gate, so their
    /// notices say plainly that nothing is blocked.
    pub fn render_with(&self, gated: bool) -> String {
        let contract = |c: &Option<Contract>| {
            c.as_ref()
                .map(|c| c.display.clone())
                .unwrap_or_else(|| "(symbol removed)".to_owned())
        };
        let mut out = String::new();
        match &self.kind {
            NoticeKind::ContractChanged {
                by,
                version,
                before,
                after,
                rationale,
                breaking,
                reasons,
            } => {
                out.push_str(&format!(
                    "[seamlock] {}: {}   v{} -> v{}   (by {})\n",
                    if *breaking {
                        "BREAKING contract change"
                    } else if reasons.iter().any(|r| r == CHANGE_UNDONE) {
                        "contract change undone"
                    } else {
                        "compatible contract change"
                    },
                    self.symbol,
                    version - 1,
                    version,
                    by
                ));
                out.push_str(&format!("  before: {}\n", contract(before)));
                out.push_str(&format!("  after : {}\n", contract(after)));
                if !reasons.is_empty() {
                    let shown: Vec<&str> = reasons.iter().take(3).map(String::as_str).collect();
                    out.push_str(&format!("  what  : {}\n", shown.join("; ")));
                }
                if let Some(r) = rationale {
                    out.push_str(&format!("  reason: {by}'s task is \"{r}\"\n"));
                }
                self.push_sites(&mut out);
                if *breaking && gated && self.sites.is_empty() {
                    // Its adapted calls would only fail until the change arrives.
                    out.push_str(&format!(
                        "  status: nothing to change: your code does not call it, and {by} updates the existing \
                         callers. Only a new call that your task needs has to use v{version}.\n"
                    ));
                } else if *breaking && gated {
                    out.push_str(&format!(
                        "  status: completion of your task is gated until your uses conform to v{version} \
                         or the change is negotiated with {by}.\n"
                    ));
                } else if *breaking {
                    out.push_str(&format!(
                        "  status: informational, nothing is blocked. If your own code calls it, make those calls \
                         conform to v{version}; leave other code alone.\n"
                    ));
                } else {
                    out.push_str("  status: existing call sites remain valid; informational only.\n");
                }
            }
            NoticeKind::HeadsUp {
                by, before, pending, ..
            } => {
                out.push_str(&format!(
                    "[seamlock] heads-up: {} is changing the contract of {}\n",
                    by, self.symbol
                ));
                out.push_str(&format!("  current: {}\n", contract(before)));
                out.push_str(&format!("  pending: {}\n", contract(pending)));
                self.push_sites(&mut out);
                out.push_str("  status: not yet published; a final notice follows when it is.\n");
            }
            NoticeKind::LeaseHeld { owner } => {
                out.push_str(&format!(
                    "[seamlock] lease conflict: the contract of {} is currently being changed by {}.\n",
                    self.symbol, owner
                ));
                if gated {
                    out.push_str(&format!(
                        "  status: two agents are changing the same contract; completion is gated until \
                         this is reconciled with {owner}.\n"
                    ));
                } else {
                    out.push_str(&format!(
                        "  status: informational, nothing is blocked. If you are changing it too, coordinate \
                         with {owner} first.\n"
                    ));
                }
            }
            NoticeKind::DuplicateSymbol { owner, existing } => {
                let sig = existing
                    .as_ref()
                    .map(|c| format!(" ({})", c.display))
                    .unwrap_or_default();
                out.push_str(&format!(
                    "[seamlock] duplicate symbol: {} already defined by {owner}{sig}\n",
                    self.symbol
                ));
                if gated {
                    out.push_str(&format!(
                        "  action: gated — reuse {owner}'s symbol or rename yours if private.\n"
                    ));
                } else {
                    out.push_str("  action: informational — rename yours if private to avoid merge conflict.\n");
                }
            }
            NoticeKind::Negotiation { from, proposal } => {
                out.push_str(&format!(
                    "[seamlock] contract negotiation: {} (from {from})\n",
                    self.symbol
                ));
                out.push_str(&format!("  proposal: {proposal}\n"));
                self.push_sites(&mut out);
                out.push_str(
                    "  action: if compatible with your task, adjust the signature (e.g. add a default value) \
                     so both tasks work smoothly; otherwise keep your contract.\n",
                );
            }
            NoticeKind::BehavioralAdvisory {
                by,
                shifts,
                reverse: false,
            } => {
                out.push_str(&format!(
                    "[seamlock behavioral advisory] {by} changed the implementation of {} (same signature):\n",
                    self.symbol
                ));
                for sh in shifts {
                    out.push_str(&format!("  - {sh}\n"));
                }
                self.push_sites(&mut out);
                out.push_str(&format!(
                    "  note  : this change is on {by}'s branch (not yet in your worktree), so your local tests \
                     still see the old behavior. Handle both the current and new behavior defensively (e.g. \
                     check a new key first with fallback to the old key, guard None/null, catch new errors) \
                     so your code passes both now and after merge.\n"
                ));
                out.push_str("  status: non-blocking advisory (finish is not gated).\n");
            }
            NoticeKind::BehavioralAdvisory {
                by,
                shifts,
                reverse: true,
            } => {
                out.push_str(&format!(
                    "[seamlock behavioral advisory] finished peer {by} already calls {} (same signature), \
                     and your body change introduced:\n",
                    self.symbol
                ));
                for sh in shifts {
                    out.push_str(&format!("  - {sh}\n"));
                }
                if !self.sites.is_empty() {
                    out.push_str(&format!("  {by}'s call sites that may break at merge:\n"));
                    for s in &self.sites {
                        out.push_str(&format!("    {}:{}  {}: {}\n", s.path, s.line, s.from.name(), s.text));
                    }
                }
                out.push_str(&format!(
                    "  note  : {by} has already finished and will not see this change. Keep backwards \
                     compatibility (e.g. retain/alias the old key or default) or update {by}'s call sites \
                     when branches merge.\n"
                ));
                out.push_str("  status: non-blocking advisory (finish is not gated).\n");
            }
        }
        out
    }

    fn push_sites(&self, out: &mut String) {
        if self.sites.is_empty() {
            return;
        }
        out.push_str("  your code that depends on it:\n");
        for s in &self.sites {
            out.push_str(&format!("    {}:{}  {}: {}\n", s.path, s.line, s.from.name(), s.text));
        }
    }
}

/// Why an agent may not complete yet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum Blocker {
    Stale { symbol: SymbolId, version: u64 },
    Contended { symbol: SymbolId, owner: Option<AgentId> },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gate {
    pub blockers: Vec<Blocker>,
}

impl Gate {
    pub fn is_open(&self) -> bool {
        self.blockers.is_empty()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Published {
    version: u64,
    contract: Option<Contract>,
    by: Option<AgentId>,
    rationale: Option<String>,
    /// Breaking relative to the base revision (any breaking step since).
    breaking_since_base: bool,
    reasons_since_base: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Pending {
    before: Option<Contract>,
    after: Option<Contract>,
    breaking: bool,
    reasons: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct SymbolEntry {
    /// Contract at the common base revision (None if the symbol did not exist).
    base: Option<Contract>,
    base_known: bool,
    published: Option<Published>,
    owner: Option<AgentId>,
    pending: Option<Pending>,
    /// First agent that added a brand-new symbol (persists after release, cleared if reverted).
    defined_by: Option<(AgentId, Option<Contract>)>,
    /// Latest high-precision behavioral shift reported on a body-only edit (non-blocking).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    behavioral: Option<(AgentId, Vec<BehaviorShift>)>,
}

/// The reason given when an agent undid a contract change it had published.
/// Such a notice is delivered even though it is not breaking: the recipient
/// was told of a breaking change that no longer exists.
pub const CHANGE_UNDONE: &str = "change undone: back to the base contract";

/// Whether two contracts (`None`: the symbol does not exist) are the same.
fn same_contract(a: Option<&Contract>, b: Option<&Contract>) -> bool {
    a.map(|c| &c.digest) == b.map(|c| &c.digest)
}

/// Names a task writes with a signature: an identifier directly followed by
/// `(` (`addComment(issueId: number, ...)`, `def place_order(...)`). A name
/// mentioned without one (`posts it via addComment`) is one it uses.
pub fn specified_names(task: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let b = task.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_alphabetic() || b[i] == b'_' {
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            if i < b.len() && b[i] == b'(' && i - start > 1 {
                out.insert(task[start..i].to_owned());
            }
        } else {
            i += 1;
        }
    }
    out
}

impl SymbolEntry {
    fn version(&self) -> u64 {
        self.published.as_ref().map_or(0, |p| p.version)
    }
    fn current_contract(&self) -> Option<Contract> {
        match &self.published {
            Some(p) => p.contract.clone(),
            None => self.base.clone(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct AgentEntry {
    task: Option<String>,
    reads: BTreeSet<SymbolId>,
    uses: BTreeMap<SymbolId, Vec<UseSite>>,
    writes: BTreeMap<SymbolId, WriteKind>,
    seen: BTreeMap<SymbolId, u64>,
    stale: BTreeSet<SymbolId>,
    contended: BTreeSet<SymbolId>,
    duplicates: BTreeMap<SymbolId, AgentId>,
    warned: BTreeSet<SymbolId>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    behavioral_warned: BTreeSet<(SymbolId, Vec<String>)>,
    /// True after [`Directory::release`] has been called for this agent (finished/stopped).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    finished: bool,
    /// Names the agent's task writes with a signature (`name(`): the ones it is
    /// asked to define, as opposed to names it only mentions to use.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    specified: BTreeSet<String>,
}

impl AgentEntry {
    fn interested_in(&self, s: &SymbolId) -> bool {
        self.reads.contains(s) || self.uses.contains_key(s) || self.writes.contains_key(s)
    }
    fn depends_on(&self, s: &SymbolId) -> bool {
        self.uses.contains_key(s) || self.writes.contains_key(s)
    }
}

/// The coherence directory: protocol state for all agents and symbols.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Directory {
    symbols: BTreeMap<SymbolId, SymbolEntry>,
    agents: BTreeMap<AgentId, AgentEntry>,
}

impl Directory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_agent(&mut self, agent: &AgentId, task: Option<String>) {
        let e = self.agents.entry(agent.clone()).or_default();
        if task.is_some() {
            e.task = task;
        }
    }

    pub fn agents(&self) -> impl Iterator<Item = &AgentId> {
        self.agents.keys()
    }

    /// Record the agent's whole task text: the names it specifies with a
    /// signature are the ones it owns when another agent defines them too.
    pub fn set_task_spec(&mut self, agent: &AgentId, task: &str) {
        let e = self.agents.entry(agent.clone()).or_default();
        e.specified = specified_names(task);
    }

    /// Whether `agent`'s task specifies the symbol's name with a signature.
    fn specifies(&self, agent: &AgentId, symbol: &SymbolId) -> bool {
        let name = symbol.0.rsplit(['.', ':']).next().unwrap_or(&symbol.0);
        self.agents.get(agent).is_some_and(|e| e.specified.contains(name))
    }

    /// The task an agent registered with (first line of its ticket).
    pub fn task_of(&self, agent: &AgentId) -> Option<&str> {
        self.agents.get(agent).and_then(|e| e.task.as_deref())
    }

    /// Current published version of a symbol's contract (0 = base revision).
    pub fn version(&self, symbol: &SymbolId) -> u64 {
        self.symbols.get(symbol).map_or(0, |e| e.version())
    }

    pub fn owner(&self, symbol: &SymbolId) -> Option<&AgentId> {
        self.symbols.get(symbol).and_then(|e| e.owner.as_ref())
    }

    pub fn state(&self, agent: &AgentId, symbol: &SymbolId) -> Option<CoherenceState> {
        let a = self.agents.get(agent)?;
        if self.owner(symbol) == Some(agent) {
            Some(CoherenceState::Owner)
        } else if a.stale.contains(symbol) {
            Some(CoherenceState::Stale)
        } else if matches!(a.writes.get(symbol), Some(WriteKind::Body | WriteKind::Added)) {
            Some(CoherenceState::Body)
        } else if a.interested_in(symbol) {
            Some(CoherenceState::Shared)
        } else {
            None
        }
    }

    /// Latest published contract of a symbol (`Some(None)` = published as removed).
    pub fn published_contract(&self, symbol: &SymbolId) -> Option<Option<&Contract>> {
        self.symbols
            .get(symbol)
            .and_then(|e| e.published.as_ref())
            .map(|p| p.contract.as_ref())
    }

    /// The agent that published the latest contract of a symbol.
    pub fn published_by(&self, symbol: &SymbolId) -> Option<&AgentId> {
        self.symbols
            .get(symbol)
            .and_then(|e| e.published.as_ref())
            .and_then(|p| p.by.as_ref())
    }

    /// Symbols for which the agent has an unacknowledged newer contract.
    pub fn stale_symbols(&self, agent: &AgentId) -> Vec<SymbolId> {
        self.agents
            .get(agent)
            .map(|a| a.stale.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// The agent's own use sites of a symbol.
    pub fn uses_of(&self, agent: &AgentId, symbol: &SymbolId) -> Vec<UseSite> {
        self.agents
            .get(agent)
            .and_then(|a| a.uses.get(symbol).cloned())
            .unwrap_or_default()
    }

    /// The agent observed the definitions of these symbols (read, search, navigation).
    pub fn observe_reads(&mut self, agent: &AgentId, symbols: impl IntoIterator<Item = SymbolId>) -> Vec<Notice> {
        let entry = self.agents.entry(agent.clone()).or_default();
        entry.finished = false;
        let mut notices = Vec::new();
        for s in symbols {
            let a = self.agents.get_mut(agent).expect("registered");
            let newly = !a.interested_in(&s);
            a.reads.insert(s.clone());
            if newly {
                notices.extend(self.miss_check(agent, &s));
            }
        }
        notices
    }

    /// Replace the agent's write/use footprint with its current state, computed
    /// from its worktree relative to the common base (Algorithm 1 in the thesis).
    pub fn observe_footprint(
        &mut self,
        agent: &AgentId,
        changes: &[SymbolChange],
        uses: BTreeMap<SymbolId, Vec<UseSite>>,
    ) -> Vec<Notice> {
        let entry = self.agents.entry(agent.clone()).or_default();
        entry.finished = false;
        let mut notices = Vec::new();

        let new_writes: BTreeMap<SymbolId, WriteKind> = changes
            .iter()
            .map(|c| {
                let k = if c.is_contract_change() {
                    WriteKind::Contract
                } else if matches!(c.kind, ChangeKind::Added) {
                    WriteKind::Added
                } else {
                    WriteKind::Body
                };
                (c.symbol.clone(), k)
            })
            .collect();

        // Release leases on contracts (or newly added symbols) the agent no longer writes.
        let old_writes = self.agents[agent].writes.clone();
        for (s, k) in &old_writes {
            if *k == WriteKind::Contract && new_writes.get(s) != Some(&WriteKind::Contract) {
                if let Some(e) = self.symbols.get_mut(s)
                    && e.owner.as_ref() == Some(agent)
                {
                    e.owner = None;
                    e.pending = None;
                }
                self.agents.get_mut(agent).unwrap().contended.remove(s);
            }
            if *k == WriteKind::Added && new_writes.get(s) != Some(&WriteKind::Added) {
                if let Some(e) = self.symbols.get_mut(s)
                    && e.defined_by.as_ref().is_some_and(|(who, _)| who == agent)
                {
                    e.defined_by = None;
                }
                self.agents.get_mut(agent).unwrap().duplicates.remove(s);
            }
        }

        // Brand-new symbols: track first definer and report duplicate definitions.
        for c in changes.iter().filter(|c| matches!(c.kind, ChangeKind::Added)) {
            // The task that specifies a name owns it, even when another agent
            // defined it first: a consumer writing its own version of a
            // producer's function must not make the producer rename the one
            // its task asked for (seen in the 6-agent full-stack benchmark:
            // the consumer's `addComment` had the wrong signature).
            if let Some((first, _)) = self.symbols.get(&c.symbol).and_then(|e| e.defined_by.clone())
                && &first != agent
                && self.specifies(agent, &c.symbol)
                && !self.specifies(&first, &c.symbol)
            {
                let entry = self.symbols.get_mut(&c.symbol).expect("present");
                entry.defined_by = Some((agent.clone(), c.after.clone()));
                self.agents.get_mut(agent).unwrap().duplicates.remove(&c.symbol);
                if let Some(f) = self.agents.get_mut(&first)
                    && f.duplicates.insert(c.symbol.clone(), agent.clone()).is_none()
                {
                    notices.push(Notice {
                        to: first.clone(),
                        symbol: c.symbol.clone(),
                        kind: NoticeKind::DuplicateSymbol {
                            owner: agent.clone(),
                            existing: c.after.clone(),
                        },
                        sites: vec![],
                    });
                }
                continue;
            }
            let entry = self.symbols.entry(c.symbol.clone()).or_default();
            if !entry.base_known {
                entry.base = None;
                entry.base_known = true;
            }
            match entry.defined_by.clone() {
                Some((owner, existing)) if &owner != agent => {
                    let a = self.agents.get_mut(agent).unwrap();
                    if a.duplicates.insert(c.symbol.clone(), owner.clone()).is_none() {
                        notices.push(Notice {
                            to: agent.clone(),
                            symbol: c.symbol.clone(),
                            kind: NoticeKind::DuplicateSymbol { owner, existing },
                            sites: vec![],
                        });
                    }
                }
                _ => {
                    entry.defined_by = Some((agent.clone(), c.after.clone()));
                    self.agents.get_mut(agent).unwrap().duplicates.remove(&c.symbol);
                }
            }
        }

        // Contract changes: take the lease or report contention.
        for c in changes.iter().filter(|c| c.is_contract_change()) {
            let entry = self.symbols.entry(c.symbol.clone()).or_default();
            if !entry.base_known {
                entry.base = c.before.clone();
                entry.base_known = true;
            }
            match entry.owner.clone() {
                Some(owner) if &owner != agent => {
                    let a = self.agents.get_mut(agent).unwrap();
                    if a.contended.insert(c.symbol.clone()) {
                        notices.push(Notice {
                            to: agent.clone(),
                            symbol: c.symbol.clone(),
                            kind: NoticeKind::LeaseHeld { owner },
                            sites: vec![],
                        });
                    }
                }
                _ if entry.published.as_ref().is_some_and(|p| {
                    p.by.as_ref() == Some(agent)
                        && p.contract.as_ref().map(|x| &x.digest) == c.after.as_ref().map(|x| &x.digest)
                }) =>
                {
                    // Already published exactly this contract: nothing new to announce.
                    entry.owner = Some(agent.clone());
                    entry.pending = None;
                    self.agents.get_mut(agent).unwrap().contended.remove(&c.symbol);
                }
                _ => {
                    let first = entry.owner.is_none();
                    entry.owner = Some(agent.clone());
                    self.agents.get_mut(agent).unwrap().contended.remove(&c.symbol);
                    let breaking = c.is_breaking();
                    entry.pending = Some(Pending {
                        before: entry.current_contract(),
                        after: c.after.clone(),
                        breaking,
                        reasons: c.compat.as_ref().map(|x| x.reasons.clone()).unwrap_or_default(),
                    });
                    // Heads-ups are only worth an interruption for breaking changes.
                    if first && breaking {
                        let before = entry.current_contract();
                        let pending = c.after.clone();
                        for (b, be) in self.agents.iter_mut().filter(|(b, _)| *b != agent) {
                            if be.depends_on(&c.symbol) && be.warned.insert(c.symbol.clone()) {
                                notices.push(Notice {
                                    to: b.clone(),
                                    symbol: c.symbol.clone(),
                                    kind: NoticeKind::HeadsUp {
                                        by: agent.clone(),
                                        before: before.clone(),
                                        pending: pending.clone(),
                                        breaking,
                                    },
                                    sites: be.uses.get(&c.symbol).cloned().unwrap_or_default(),
                                });
                            }
                        }
                    }
                }
            }
        }

        // Tier-2 non-blocking behavioral advisories on `BodyChanged` symbols.
        for c in changes.iter().filter(|c| c.is_body_change()) {
            if c.behavioral_shifts.is_empty() {
                if let Some(entry) = self.symbols.get_mut(&c.symbol)
                    && entry.behavioral.as_ref().is_some_and(|(who, _)| who == agent)
                {
                    entry.behavioral = None;
                }
                continue;
            }
            let entry = self.symbols.entry(c.symbol.clone()).or_default();
            entry.behavioral = Some((agent.clone(), c.behavioral_shifts.clone()));
            for (b, be) in self.agents.iter_mut().filter(|(b, _)| *b != agent) {
                if let Some(sites) = be.uses.get(&c.symbol) {
                    let call_sites: Vec<UseSite> = sites.iter().filter(|s| s.call.is_some()).cloned().collect();
                    if call_sites.is_empty() {
                        continue;
                    }
                    let matched: Vec<String> = c
                        .behavioral_shifts
                        .iter()
                        .filter(|sh| call_sites.iter().any(|s| sh.applies_to_site(s)))
                        .map(|sh| sh.describe())
                        .collect();
                    if !matched.is_empty() && be.behavioral_warned.insert((c.symbol.clone(), matched.clone())) {
                        if be.finished {
                            // Peer already finished before this shift: warn the still-working producer
                            // so it can keep backwards compatibility or expect to fix peer call sites at merge.
                            notices.push(Notice {
                                to: agent.clone(),
                                symbol: c.symbol.clone(),
                                kind: NoticeKind::BehavioralAdvisory {
                                    by: b.clone(),
                                    shifts: matched,
                                    reverse: true,
                                },
                                sites: call_sites,
                            });
                        } else {
                            notices.push(Notice {
                                to: b.clone(),
                                symbol: c.symbol.clone(),
                                kind: NoticeKind::BehavioralAdvisory {
                                    by: agent.clone(),
                                    shifts: matched,
                                    reverse: false,
                                },
                                sites: call_sites,
                            });
                        }
                    }
                }
            }
        }

        // Update the footprint and handle "read misses" for newly depended-on symbols.
        let newly: Vec<SymbolId> = {
            let a = &self.agents[agent];
            uses.keys()
                .chain(new_writes.keys())
                .filter(|s| !a.interested_in(s))
                .cloned()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect()
        };
        {
            let a = self.agents.get_mut(agent).unwrap();
            a.uses = uses;
            a.writes = new_writes;
        }
        for s in newly {
            notices.extend(self.miss_check(agent, &s));
        }
        notices
    }

    /// Publish the agent's pending contract change of `symbol` to all interested agents.
    pub fn publish(&mut self, agent: &AgentId, symbol: &SymbolId) -> Vec<Notice> {
        let task = self.agents.get(agent).and_then(|a| a.task.clone());
        let Some(entry) = self.symbols.get_mut(symbol) else {
            return vec![];
        };
        if entry.owner.as_ref() != Some(agent) {
            return vec![];
        }
        let Some(pending) = entry.pending.take() else {
            return vec![];
        };
        let version = entry.version() + 1;
        let (prev_breaking, mut reasons_since_base) = entry
            .published
            .as_ref()
            .map(|p| (p.breaking_since_base, p.reasons_since_base.clone()))
            .unwrap_or((false, Vec::new()));
        reasons_since_base.extend(pending.reasons.iter().cloned());
        entry.published = Some(Published {
            version,
            contract: pending.after.clone(),
            by: Some(agent.clone()),
            rationale: task.clone(),
            breaking_since_base: prev_breaking || pending.breaking,
            reasons_since_base,
        });

        if let Some(a) = self.agents.get_mut(agent) {
            a.seen.insert(symbol.clone(), version);
            // The publisher's version supersedes any version it was stale on.
            // Both agents edited the same definition, so the overlap surfaces
            // as a textual conflict at merge time (or via peer merge).
            a.stale.remove(symbol);
        }
        let mut notices = Vec::new();
        for (b, be) in self.agents.iter_mut().filter(|(b, _)| *b != agent) {
            if be.interested_in(symbol) {
                if pending.breaking {
                    be.stale.insert(symbol.clone());
                } else {
                    be.seen.insert(symbol.clone(), version);
                }
                notices.push(Notice {
                    to: b.clone(),
                    symbol: symbol.clone(),
                    kind: NoticeKind::ContractChanged {
                        by: agent.clone(),
                        version,
                        before: pending.before.clone(),
                        after: pending.after.clone(),
                        rationale: task.clone(),
                        breaking: pending.breaking,
                        reasons: pending.reasons.clone(),
                    },
                    sites: be.uses.get(symbol).cloned().unwrap_or_default(),
                });
            }
        }
        notices
    }

    /// Symbols whose latest published contract `agent` wrote and that differ
    /// from the base.
    pub fn published_changes_by(&self, agent: &AgentId) -> Vec<SymbolId> {
        self.symbols
            .iter()
            .filter(|(_, e)| {
                e.published.as_ref().is_some_and(|p| {
                    p.by.as_ref() == Some(agent) && !same_contract(p.contract.as_ref(), e.base.as_ref())
                })
            })
            .map(|(s, _)| s.clone())
            .collect()
    }

    /// `agent` published a contract change to `symbol` and its code is back at
    /// the base contract (`current`): the change is withdrawn. The base contract
    /// is published as a new version, peers that were told of the change hear
    /// it is undone, and agents that start using the symbol later are told
    /// nothing. Returns no notices if `current` is not the base contract.
    pub fn withdraw(&mut self, agent: &AgentId, symbol: &SymbolId, current: Option<&Contract>) -> Vec<Notice> {
        let Some(e) = self.symbols.get_mut(symbol) else {
            return vec![];
        };
        let Some(p) = e.published.as_ref().filter(|p| p.by.as_ref() == Some(agent)) else {
            return vec![];
        };
        if !e.base_known
            || !same_contract(current, e.base.as_ref())
            || same_contract(p.contract.as_ref(), e.base.as_ref())
        {
            return vec![];
        }
        let (before, version) = (p.contract.clone(), p.version + 1);
        let reason = CHANGE_UNDONE.to_owned();
        e.published = Some(Published {
            version,
            contract: e.base.clone(),
            by: Some(agent.clone()),
            rationale: None,
            breaking_since_base: false,
            reasons_since_base: Vec::new(),
        });
        if e.owner.as_ref() == Some(agent) {
            e.owner = None;
            e.pending = None;
        }
        let after = e.base.clone();
        let mut notices = Vec::new();
        for (b, be) in self.agents.iter_mut() {
            if b == agent {
                be.seen.insert(symbol.clone(), version);
                continue;
            }
            let told = be.stale.remove(symbol) | be.seen.get(symbol).is_some_and(|v| *v > 0);
            if !told {
                continue;
            }
            be.seen.insert(symbol.clone(), version);
            if be.interested_in(symbol) {
                notices.push(Notice {
                    to: b.clone(),
                    symbol: symbol.clone(),
                    kind: NoticeKind::ContractChanged {
                        by: agent.clone(),
                        version,
                        before: before.clone(),
                        after: after.clone(),
                        rationale: None,
                        breaking: false,
                        reasons: vec![reason.clone()],
                    },
                    sites: be.uses.get(symbol).cloned().unwrap_or_default(),
                });
            }
        }
        notices
    }

    /// Publish every pending contract change the agent owns.
    pub fn publish_all(&mut self, agent: &AgentId) -> Vec<Notice> {
        let owned: Vec<SymbolId> = self
            .symbols
            .iter()
            .filter(|(_, e)| e.owner.as_ref() == Some(agent) && e.pending.is_some())
            .map(|(s, _)| s.clone())
            .collect();
        owned.iter().flat_map(|s| self.publish(agent, s)).collect()
    }

    /// The agent that first defined a newly added symbol, if any.
    pub fn defined_by(&self, symbol: &SymbolId) -> Option<&AgentId> {
        self.symbols
            .get(symbol)
            .and_then(|e| e.defined_by.as_ref())
            .map(|(a, _)| a)
    }

    /// Propose a contract adjustment on `symbol` to its current owner or latest publisher.
    pub fn negotiate(&mut self, from: &AgentId, symbol: &SymbolId, proposal: String) -> Option<Notice> {
        let target = self
            .owner(symbol)
            .or_else(|| self.published_by(symbol))
            .or_else(|| self.defined_by(symbol))
            .filter(|t| *t != from)?
            .clone();
        let sites = self.uses_of(from, symbol);
        Some(Notice {
            to: target,
            symbol: symbol.clone(),
            kind: NoticeKind::Negotiation {
                from: from.clone(),
                proposal,
            },
            sites,
        })
    }

    /// The agent has incorporated the latest contract of `symbol`.
    pub fn acknowledge(&mut self, agent: &AgentId, symbol: &SymbolId) {
        let v = self.version(symbol);
        if let Some(a) = self.agents.get_mut(agent) {
            a.seen.insert(symbol.clone(), v);
            a.stale.remove(symbol);
            a.contended.remove(symbol);
            a.duplicates.remove(symbol);
        }
    }

    /// May the agent complete its task? (The "finish gate".)
    pub fn finish_gate(&self, agent: &AgentId) -> Gate {
        let Some(a) = self.agents.get(agent) else {
            return Gate::default();
        };
        let mut blockers = Vec::new();
        for s in &a.stale {
            if a.depends_on(s) {
                blockers.push(Blocker::Stale {
                    symbol: s.clone(),
                    version: self.version(s),
                });
            }
        }
        for s in &a.contended {
            blockers.push(Blocker::Contended {
                symbol: s.clone(),
                owner: self.owner(s).cloned(),
            });
        }
        for (s, owner) in &a.duplicates {
            blockers.push(Blocker::Contended {
                symbol: s.clone(),
                owner: Some(owner.clone()),
            });
        }
        Gate { blockers }
    }

    /// Release all leases held by the agent (after it finished or was stopped).
    pub fn release(&mut self, agent: &AgentId) {
        let mut freed = BTreeSet::new();
        for (s, e) in self.symbols.iter_mut() {
            if e.owner.as_ref() == Some(agent) {
                e.owner = None;
                e.pending = None;
                freed.insert(s.clone());
            }
        }
        // Mark the agent finished so subsequent behavioral shifts by still-running
        // peers emit a reverse advisory back to the producer instead of into a dead inbox.
        if let Some(a) = self.agents.get_mut(agent) {
            a.finished = true;
        }
        // Contention on a released lease is over; the waiting agent takes the
        // lease on its next observation and is stale on the published version.
        for a in self.agents.values_mut() {
            a.contended.retain(|s| !freed.contains(s));
        }
    }

    fn miss_check(&mut self, agent: &AgentId, s: &SymbolId) -> Vec<Notice> {
        let Some(entry) = self.symbols.get(s) else {
            return vec![];
        };
        let a = self.agents.get_mut(agent).expect("registered");
        let seen = a.seen.get(s).copied().unwrap_or(0);
        let mut out = Vec::new();
        if let Some(p) = &entry.published
            && p.by.as_ref() != Some(agent)
            && p.version > seen
            && same_contract(p.contract.as_ref(), entry.base.as_ref())
        {
            // The published contract is the base one (a change that was undone):
            // nothing changed for this agent.
            a.seen.insert(s.clone(), p.version);
            return out;
        }
        if let Some(p) = &entry.published
            && p.by.as_ref() != Some(agent)
            && p.version > seen
        {
            if p.breaking_since_base {
                a.stale.insert(s.clone());
            } else {
                a.seen.insert(s.clone(), p.version);
            }
            out.push(Notice {
                to: agent.clone(),
                symbol: s.clone(),
                kind: NoticeKind::ContractChanged {
                    by: p.by.clone().unwrap_or_else(|| AgentId::new("?")),
                    version: p.version,
                    before: entry.base.clone(),
                    after: p.contract.clone(),
                    rationale: p.rationale.clone(),
                    breaking: p.breaking_since_base,
                    reasons: p.reasons_since_base.clone(),
                },
                sites: a.uses.get(s).cloned().unwrap_or_default(),
            });
            return out;
        }
        if let (Some(owner), Some(pending)) = (&entry.owner, &entry.pending) {
            // A contending agent already received a LeaseHeld notice.
            if owner != agent && pending.breaking && !a.contended.contains(s) && a.warned.insert(s.clone()) {
                out.push(Notice {
                    to: agent.clone(),
                    symbol: s.clone(),
                    kind: NoticeKind::HeadsUp {
                        by: owner.clone(),
                        before: pending.before.clone(),
                        pending: pending.after.clone(),
                        breaking: pending.breaking,
                    },
                    sites: a.uses.get(s).cloned().unwrap_or_default(),
                });
            }
        }
        if let Some((by, shifts)) = &entry.behavioral
            && by != agent
            && let Some(sites) = a.uses.get(s)
        {
            let call_sites: Vec<UseSite> = sites.iter().filter(|u| u.call.is_some()).cloned().collect();
            if !call_sites.is_empty() {
                let matched: Vec<String> = shifts
                    .iter()
                    .filter(|sh| call_sites.iter().any(|u| sh.applies_to_site(u)))
                    .map(|sh| sh.describe())
                    .collect();
                if !matched.is_empty() && a.behavioral_warned.insert((s.clone(), matched.clone())) {
                    out.push(Notice {
                        to: agent.clone(),
                        symbol: s.clone(),
                        kind: NoticeKind::BehavioralAdvisory {
                            by: by.clone(),
                            shifts: matched,
                            reverse: false,
                        },
                        sites: call_sites,
                    });
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::symbol::SymbolKind;

    fn contract(s: &str) -> Contract {
        Contract::new(s, s)
    }

    fn change(sym: &str, kind: ChangeKind, before: Option<&str>, after: Option<&str>) -> SymbolChange {
        SymbolChange {
            symbol: SymbolId::new(sym),
            symbol_kind: SymbolKind::Function,
            path: "x.py".into(),
            kind,
            before: before.map(contract),
            after: after.map(contract),
            compat: None,
            behavioral_shifts: Vec::new(),
        }
    }

    fn uses(sym: &str, path: &str, line: u32, from: &str, text: &str) -> BTreeMap<SymbolId, Vec<UseSite>> {
        BTreeMap::from([(
            SymbolId::new(sym),
            vec![UseSite {
                path: path.into(),
                line,
                from: SymbolId::new(from),
                text: text.into(),
                call: None,
                caller_ctx: None,
            }],
        )])
    }

    const SEND: &str = "notify.email.send_email";

    /// The running example of the thesis: A changes the contract of `send_email`,
    /// B (in another file) calls it, C only edits a body in A's file.
    #[test]
    fn running_example() {
        let (a, b, c) = (AgentId::new("A"), AgentId::new("B"), AgentId::new("C"));
        let mut d = Directory::new();
        d.register_agent(&a, Some("rate-limit outgoing e-mails per user".into()));
        d.register_agent(&b, Some("add password-reset flow".into()));
        d.register_agent(&c, Some("improve e-mail subjects".into()));

        // B writes new code that calls send_email.
        let n = d.observe_footprint(
            &b,
            &[change(
                "auth.reset.request_reset",
                ChangeKind::Added,
                None,
                Some("def request_reset(user)"),
            )],
            uses(
                SEND,
                "auth/reset.py",
                4,
                "auth.reset.request_reset",
                "send_email(user.email, reset_msg(token))",
            ),
        );
        assert!(n.is_empty());

        // A changes the contract of send_email: lease + heads-up to B only.
        let n = d.observe_footprint(
            &a,
            &[change(
                SEND,
                ChangeKind::ContractChanged,
                Some("def send_email(to, body)"),
                Some("def send_email(to, body, *, user_id)"),
            )],
            BTreeMap::new(),
        );
        assert_eq!(n.len(), 1);
        assert_eq!(n[0].to, b);
        assert!(matches!(n[0].kind, NoticeKind::HeadsUp { .. }));
        assert_eq!(d.state(&a, &SymbolId::new(SEND)), Some(CoherenceState::Owner));

        // C changes only a body in the same file: nobody is notified or blocked.
        let n = d.observe_footprint(
            &c,
            &[change(
                "notify.email.format_subject",
                ChangeKind::BodyChanged,
                Some("def format_subject(s)"),
                Some("def format_subject(s)"),
            )],
            BTreeMap::new(),
        );
        assert!(n.is_empty());
        assert_eq!(
            d.state(&c, &SymbolId::new("notify.email.format_subject")),
            Some(CoherenceState::Body)
        );

        // A publishes: B gets a precise notice with its own call site and becomes stale.
        let n = d.publish_all(&a);
        assert_eq!(n.len(), 1);
        assert_eq!(n[0].to, b);
        assert_eq!(n[0].sites.len(), 1);
        let text = n[0].render();
        assert!(text.contains("def send_email(to, body, *, user_id)"));
        assert!(text.contains("auth/reset.py:4"));
        assert_eq!(d.state(&b, &SymbolId::new(SEND)), Some(CoherenceState::Stale));

        // Finish gate: B blocked, A and C free.
        assert!(!d.finish_gate(&b).is_open());
        assert!(d.finish_gate(&a).is_open());
        assert!(d.finish_gate(&c).is_open());

        // B adapts its call site and acknowledges.
        d.acknowledge(&b, &SymbolId::new(SEND));
        assert!(d.finish_gate(&b).is_open());
        assert_eq!(d.state(&b, &SymbolId::new(SEND)), Some(CoherenceState::Shared));
    }

    #[test]
    fn read_miss_delivers_latest_contract() {
        let (a, d_agent) = (AgentId::new("A"), AgentId::new("D"));
        let mut d = Directory::new();
        d.observe_footprint(
            &a,
            &[change(
                SEND,
                ChangeKind::ContractChanged,
                Some("def send_email(to, body)"),
                Some("def send_email(to, body, *, user_id)"),
            )],
            BTreeMap::new(),
        );
        assert!(d.publish_all(&a).is_empty()); // nobody interested yet
        assert_eq!(d.version(&SymbolId::new(SEND)), 1);

        // D starts depending on send_email later: it is told immediately.
        let n = d.observe_footprint(
            &d_agent,
            &[change(
                "billing.invoice",
                ChangeKind::Added,
                None,
                Some("def invoice()"),
            )],
            uses(SEND, "billing.py", 9, "billing.invoice", "send_email(addr, pdf)"),
        );
        assert_eq!(n.len(), 1);
        match &n[0].kind {
            NoticeKind::ContractChanged {
                version, before, after, ..
            } => {
                assert_eq!(*version, 1);
                assert_eq!(before.as_ref().unwrap().display, "def send_email(to, body)");
                assert_eq!(after.as_ref().unwrap().display, "def send_email(to, body, *, user_id)");
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(!d.finish_gate(&d_agent).is_open());
    }

    #[test]
    fn concurrent_contract_edits_are_serialised() {
        let (a, e) = (AgentId::new("A"), AgentId::new("E"));
        let mut d = Directory::new();
        let ch = change(
            SEND,
            ChangeKind::ContractChanged,
            Some("def send_email(to, body)"),
            Some("def send_email(to, body, *, user_id)"),
        );
        d.observe_footprint(&a, std::slice::from_ref(&ch), BTreeMap::new());
        let n = d.observe_footprint(&e, &[ch], BTreeMap::new());
        assert_eq!(n.len(), 1);
        assert!(matches!(n[0].kind, NoticeKind::LeaseHeld { .. }));
        assert!(!d.finish_gate(&e).is_open());
        assert!(d.finish_gate(&a).is_open());
    }

    #[test]
    fn reverting_a_contract_change_releases_the_lease() {
        let a = AgentId::new("A");
        let mut d = Directory::new();
        let ch = change(
            SEND,
            ChangeKind::ContractChanged,
            Some("def send_email(to, body)"),
            Some("def send_email(to)"),
        );
        d.observe_footprint(&a, &[ch], BTreeMap::new());
        assert_eq!(d.owner(&SymbolId::new(SEND)), Some(&a));
        d.observe_footprint(&a, &[], BTreeMap::new());
        assert_eq!(d.owner(&SymbolId::new(SEND)), None);
    }

    /// Regression (CooperBench pilot): after the lease owner finishes, the
    /// contending agent must not stay gated on a lease nobody holds.
    #[test]
    fn contention_ends_when_the_owner_releases() {
        let (a, b) = (AgentId::new("A"), AgentId::new("B"));
        let mut d = Directory::new();
        let ca = change(
            SEND,
            ChangeKind::ContractChanged,
            Some("def send_email(to, body)"),
            Some("def send_email(to, body, ctx)"),
        );
        let cb = change(
            SEND,
            ChangeKind::ContractChanged,
            Some("def send_email(to, body)"),
            Some("def send_email(to, body, *, html)"),
        );
        d.observe_footprint(&a, std::slice::from_ref(&ca), BTreeMap::new());
        let n = d.observe_footprint(&b, std::slice::from_ref(&cb), BTreeMap::new());
        assert!(matches!(n[0].kind, NoticeKind::LeaseHeld { .. }));
        assert!(!d.finish_gate(&b).is_open());
        d.publish_all(&a);
        d.release(&a);
        assert!(
            d.finish_gate(&b)
                .blockers
                .iter()
                .all(|x| !matches!(x, Blocker::Contended { .. })),
            "release ends contention"
        );
        // B's next observation takes the lease; it is still contended-free.
        d.observe_footprint(&b, &[cb], BTreeMap::new());
        assert!(
            d.finish_gate(&b)
                .blockers
                .iter()
                .all(|x| !matches!(x, Blocker::Contended { .. }))
        );
        assert_eq!(d.owner(&SymbolId::new(SEND)), Some(&b));
        // Regression: once B publishes its own version it is not stale on the symbol.
        d.publish_all(&b);
        assert!(!d.stale_symbols(&b).contains(&SymbolId::new(SEND)));
        assert!(d.finish_gate(&b).is_open());
    }

    #[test]
    fn compatible_changes_inform_but_never_gate() {
        let (a, b) = (AgentId::new("A"), AgentId::new("B"));
        let mut d = Directory::new();
        d.observe_footprint(
            &b,
            &[change(
                "auth.reset.request_reset",
                ChangeKind::Added,
                None,
                Some("def request_reset(user)"),
            )],
            uses(
                SEND,
                "auth/reset.py",
                4,
                "auth.reset.request_reset",
                "send_email(user.email, msg)",
            ),
        );
        let mut ch = change(
            SEND,
            ChangeKind::ContractChanged,
            Some("def send_email(to, body)"),
            Some("def send_email(to, body, retries=3)"),
        );
        ch.compat = Some(crate::compat::Compat {
            breaking: false,
            reasons: vec!["new optional parameter `retries`".into()],
        });
        let n = d.observe_footprint(&a, &[ch], BTreeMap::new());
        assert!(n.is_empty(), "no heads-up for compatible changes");
        let n = d.publish_all(&a);
        assert_eq!(n.len(), 1);
        assert!(n[0].render().contains("compatible contract change"));
        assert!(n[0].render().contains("informational only"));
        assert!(d.finish_gate(&b).is_open());
        assert_eq!(d.state(&b, &SymbolId::new(SEND)), Some(CoherenceState::Shared));
    }

    #[test]
    fn read_only_interest_is_notified_but_not_gated() {
        let (a, r) = (AgentId::new("A"), AgentId::new("R"));
        let mut d = Directory::new();
        d.observe_reads(&r, [SymbolId::new(SEND)]);
        d.observe_footprint(
            &a,
            &[change(
                SEND,
                ChangeKind::ContractChanged,
                Some("def send_email(to, body)"),
                Some("def send_email(to)"),
            )],
            BTreeMap::new(),
        );
        let n = d.publish_all(&a);
        assert_eq!(n.len(), 1);
        assert_eq!(n[0].to, r);
        assert!(d.finish_gate(&r).is_open());
    }

    #[test]
    fn ungated_rendering_never_claims_a_block() {
        let n = Notice {
            to: AgentId::new("a"),
            symbol: SymbolId::new("m.f"),
            kind: NoticeKind::LeaseHeld {
                owner: AgentId::new("b"),
            },
            sites: vec![],
        };
        assert!(n.render().contains("gated"));
        let free = n.render_with(false);
        assert!(!free.contains("gated") && free.contains("nothing is blocked"), "{free}");
        assert_eq!(n.source().0, "b");
    }

    #[test]
    fn duplicate_symbol_definitions_are_detected_and_gated() {
        let (a, b) = (AgentId::new("A"), AgentId::new("B"));
        let mut d = Directory::new();
        let add = change("m.helper", ChangeKind::Added, None, Some("def helper(x)"));
        assert!(
            d.observe_footprint(&a, std::slice::from_ref(&add), BTreeMap::new())
                .is_empty()
        );
        // Even if A finishes, its added symbol remains defined in A's branch.
        d.release(&a);
        let n = d.observe_footprint(&b, &[add], BTreeMap::new());
        assert_eq!(n.len(), 1);
        assert!(matches!(&n[0].kind, NoticeKind::DuplicateSymbol { owner, .. } if owner == &a));
        assert!(!d.finish_gate(&b).is_open());
        // B renames its private helper: duplicate contention clears.
        let renamed = change("m._b_helper", ChangeKind::Added, None, Some("def _b_helper(x)"));
        d.observe_footprint(&b, &[renamed], BTreeMap::new());
        assert!(d.finish_gate(&b).is_open());
    }

    #[test]
    fn a_task_specifies_the_names_it_writes_with_a_signature() {
        let n = specified_names(
            "In `frontend/src/api.ts`, export `listComments(issueId: number)` and \
             `addComment(issueId: number, input)`; post the note via `addComment`.",
        );
        assert!(n.contains("listComments") && n.contains("addComment"), "{n:?}");
        let uses = specified_names("Posts the initial comment via `addComment` if given.");
        assert!(!uses.contains("addComment"), "{uses:?}");
    }

    /// The task that specifies a name owns it, even when another agent defined
    /// it first: the first definer is told to reuse it, not the owner.
    #[test]
    fn the_task_that_specifies_a_name_owns_it() {
        let (consumer, owner) = (AgentId::new("frontend"), AgentId::new("comments"));
        let mut d = Directory::new();
        d.set_task_spec(&consumer, "Post the note via `addComment`.");
        d.set_task_spec(&owner, "Export `addComment(issueId: number, input)`.");
        let add = change(
            "web.api.addComment",
            ChangeKind::Added,
            None,
            Some("function addComment(id, body)"),
        );
        assert!(
            d.observe_footprint(&consumer, std::slice::from_ref(&add), BTreeMap::new())
                .is_empty()
        );
        let n = d.observe_footprint(&owner, &[add], BTreeMap::new());
        assert_eq!(n.len(), 1, "{n:?}");
        assert_eq!(n[0].to, consumer, "the consumer is told, not the owner");
        assert!(matches!(&n[0].kind, NoticeKind::DuplicateSymbol { owner: o, .. } if o == &owner));
        assert!(d.finish_gate(&owner).is_open(), "the owner is not held");
        assert!(
            !d.finish_gate(&consumer).is_open(),
            "the consumer must reuse the owner's"
        );
        assert_eq!(d.defined_by(&SymbolId::new("web.api.addComment")), Some(&owner));
    }

    /// Without a task that specifies the name (or when both do), the first
    /// definer keeps it, as before.
    #[test]
    fn without_a_specifying_task_the_first_definer_keeps_a_name() {
        for (ta, tb) in [("", ""), ("make `helper(x)`", "make `helper(x)` too")] {
            let (a, b) = (AgentId::new("A"), AgentId::new("B"));
            let mut d = Directory::new();
            d.set_task_spec(&a, ta);
            d.set_task_spec(&b, tb);
            let add = change("m.helper", ChangeKind::Added, None, Some("def helper(x)"));
            d.observe_footprint(&a, std::slice::from_ref(&add), BTreeMap::new());
            let n = d.observe_footprint(&b, &[add], BTreeMap::new());
            assert_eq!(n.len(), 1);
            assert_eq!(n[0].to, b);
            assert!(!d.finish_gate(&b).is_open());
        }
    }

    #[test]
    fn contract_negotiation_routes_to_owner() {
        let (a, b) = (AgentId::new("A"), AgentId::new("B"));
        let mut d = Directory::new();
        d.observe_footprint(
            &b,
            &[change("auth.reset.f", ChangeKind::Added, None, Some("def f()"))],
            uses(SEND, "auth/reset.py", 4, "auth.reset.f", "send_email(a, b)"),
        );
        d.observe_footprint(
            &a,
            &[change(
                SEND,
                ChangeKind::ContractChanged,
                Some("def send_email(to, body)"),
                Some("def send_email(to, body, *, user_id)"),
            )],
            BTreeMap::new(),
        );
        let n = d
            .negotiate(&b, &SymbolId::new(SEND), "make user_id=None optional".into())
            .expect("negotiation notice");
        assert_eq!(n.to, a);
        assert!(n.render().contains("make user_id=None optional"));
    }

    #[test]
    fn behavioral_advisory_whispers_once_without_gating_and_respects_caller_guards() {
        use crate::symbol::{CallArgs, CallerContext};
        let (a, b, c) = (AgentId::new("A"), AgentId::new("B"), AgentId::new("C"));
        let mut d = Directory::new();

        // B calls `pricing.get_product` unguarded and reads `sale_price`.
        let b_uses = BTreeMap::from([(
            SymbolId::new("pricing.get_product"),
            vec![UseSite {
                path: "cart.py".into(),
                line: 5,
                from: SymbolId::new("cart.total"),
                text: "get_product(pid)".into(),
                call: Some(CallArgs {
                    positional: 1,
                    ..CallArgs::default()
                }),
                caller_ctx: Some(CallerContext {
                    null_guarded: false,
                    try_guarded: false,
                    accessed_keys: vec!["sale_price".into()],
                }),
            }],
        )]);
        d.observe_footprint(&b, &[], b_uses);

        // C calls `pricing.get_product` with a null guard and only reads `price` (not `sale_price`).
        let c_uses = BTreeMap::from([(
            SymbolId::new("pricing.get_product"),
            vec![UseSite {
                path: "catalog.py".into(),
                line: 9,
                from: SymbolId::new("catalog.render"),
                text: "get_product(pid)".into(),
                call: Some(CallArgs {
                    positional: 1,
                    ..CallArgs::default()
                }),
                caller_ctx: Some(CallerContext {
                    null_guarded: true,
                    try_guarded: true,
                    accessed_keys: vec!["price".into()],
                }),
            }],
        )]);
        d.observe_footprint(&c, &[], c_uses);

        // A changes only the body of `pricing.get_product`: removes `sale_price` & may now return None.
        let mut body_ch = change(
            "pricing.get_product",
            ChangeKind::BodyChanged,
            Some("def get_product(pid)"),
            Some("def get_product(pid)"),
        );
        body_ch.behavioral_shifts = vec![
            BehaviorShift::RemovedReturnKey {
                key: "sale_price".into(),
                added_keys: vec!["discount_price".into()],
            },
            BehaviorShift::NowNullable,
        ];

        let notices = d.observe_footprint(&a, std::slice::from_ref(&body_ch), BTreeMap::new());
        // Only B receives the non-blocking advisory; guarded C stays completely silent.
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].to, b);
        assert!(matches!(notices[0].kind, NoticeKind::BehavioralAdvisory { .. }));
        assert!(notices[0].render().contains("non-blocking advisory"));
        assert!(
            d.finish_gate(&b).is_open(),
            "behavioral advisory must never gate finish"
        );

        // Re-observing the same shift does not duplicate the whisper.
        let again = d.observe_footprint(&a, &[body_ch], BTreeMap::new());
        assert!(again.is_empty());
    }

    #[test]
    fn reverse_behavioral_advisory_notifies_producer_when_caller_already_finished() {
        use crate::symbol::{CallArgs, CallerContext};
        let (a, b) = (AgentId::new("orders-agent"), AgentId::new("revenue-agent"));
        let mut d = Directory::new();

        // B calls `orders.list_orders`, does not handle `cancelled`, and finishes FIRST.
        let b_uses = BTreeMap::from([(
            SymbolId::new("orders.list_orders"),
            vec![UseSite {
                path: "reports.py".into(),
                line: 12,
                from: SymbolId::new("reports.total_revenue"),
                text: "list_orders()".into(),
                call: Some(CallArgs::default()),
                caller_ctx: Some(CallerContext {
                    null_guarded: false,
                    try_guarded: false,
                    accessed_keys: vec!["total".into()],
                }),
            }],
        )]);
        d.observe_footprint(&b, &[], b_uses);
        d.release(&b);

        // Now A introduces a new status literal `cancelled` in `orders.list_orders`.
        let mut body_ch = change(
            "orders.list_orders",
            ChangeKind::BodyChanged,
            Some("def list_orders()"),
            Some("def list_orders()"),
        );
        body_ch.behavioral_shifts = vec![BehaviorShift::NewDomainLiteral {
            field: "status".into(),
            value: "cancelled".into(),
        }];

        let notices = d.observe_footprint(&a, std::slice::from_ref(&body_ch), BTreeMap::new());
        // Producer A gets the reverse advisory pointing at finished peer B's call site.
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].to, a);
        assert!(matches!(
            notices[0].kind,
            NoticeKind::BehavioralAdvisory {
                ref by,
                reverse: true,
                ..
            } if by == &b
        ));
        let rendered = notices[0].render();
        assert!(rendered.contains("finished peer revenue-agent already calls"));
        assert!(rendered.contains("reports.py:12"));
        assert!(d.finish_gate(&a).is_open());

        // Deduplicated on subsequent edits.
        assert!(d.observe_footprint(&a, &[body_ch], BTreeMap::new()).is_empty());
    }
}

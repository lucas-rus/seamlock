//! Classifying symbol-level changes between two versions of a program.

use crate::compat::{Compat, classify};
use crate::symbol::{Contract, Symbol, SymbolId, SymbolKind, UseSite};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// High-precision behavioral shift on a `BodyChanged` symbol (same signature).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BehaviorShift {
    RemovedReturnKey {
        key: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        added_keys: Vec<String>,
    },
    NowNullable,
    NewException {
        name: String,
    },
    NewDomainLiteral {
        field: String,
        value: String,
    },
}

impl BehaviorShift {
    pub fn describe(&self) -> String {
        match self {
            Self::RemovedReturnKey { key, added_keys } => {
                if added_keys.is_empty() {
                    format!("returned key `{key}` removed")
                } else {
                    format!(
                        "returned key `{key}` removed (new key(s): {})",
                        added_keys
                            .iter()
                            .map(|k| format!("`{k}`"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                }
            }
            Self::NowNullable => "may now return null/None (previously always returned a value)".into(),
            Self::NewException { name } => format!("may now raise/throw `{name}`"),
            Self::NewDomainLiteral { field, value } => format!("introduced new `{field}` value \"{value}\""),
        }
    }

    /// Caller-side precision filter: returns `false` if the caller is already
    /// guarded or does not touch the affected key/value.
    pub fn applies_to_site(&self, site: &UseSite) -> bool {
        let Some(ctx) = &site.caller_ctx else {
            return true;
        };
        match self {
            Self::RemovedReturnKey { key, .. } => ctx.accessed_keys.iter().any(|k| k == key),
            Self::NowNullable => !ctx.null_guarded,
            Self::NewException { .. } => !ctx.try_guarded,
            Self::NewDomainLiteral { value, .. } => !ctx.accessed_keys.iter().any(|k| k == value),
        }
    }
}

/// Compare two versions of a symbol whose contract is unchanged and body changed.
/// Returns only high-precision shifts (empty for safe refactors & additive changes).
pub fn diff_behavior(old: &Symbol, new: &Symbol) -> Vec<BehaviorShift> {
    let Some(nb) = &new.behavior else {
        return Vec::new();
    };
    let empty = crate::symbol::BehaviorProfile::default();
    let ob = old.behavior.as_ref().unwrap_or(&empty);
    let mut out = Vec::new();
    if let (Some(ok), Some(nk)) = (&ob.return_keys, &nb.return_keys) {
        let old_set: BTreeSet<&str> = ok.iter().map(String::as_str).collect();
        let new_set: BTreeSet<&str> = nk.iter().map(String::as_str).collect();
        let added_keys: Vec<String> = nk.iter().filter(|k| !old_set.contains(k.as_str())).cloned().collect();
        for k in ok {
            if !new_set.contains(k.as_str()) {
                out.push(BehaviorShift::RemovedReturnKey {
                    key: k.clone(),
                    added_keys: added_keys.clone(),
                });
            }
        }
    }
    let ret_declares_nullable = new
        .contract
        .signature
        .as_ref()
        .and_then(|s| s.returns.as_deref())
        .is_some_and(|r| r.contains("Optional") || r.contains("None") || r.contains("null") || r.contains("undefined"));
    if !ob.returns_null && nb.returns_null && !ret_declares_nullable {
        out.push(BehaviorShift::NowNullable);
    }
    let old_throws: BTreeSet<&str> = ob.throws.iter().map(String::as_str).collect();
    for exc in &nb.throws {
        if !old_throws.contains(exc.as_str()) {
            out.push(BehaviorShift::NewException { name: exc.clone() });
        }
    }
    let old_lits: BTreeSet<&str> = ob.domain_literals.iter().map(String::as_str).collect();
    for lit in &nb.domain_literals {
        if !old_lits.contains(lit.as_str())
            && let Some((field, value)) = lit.split_once('=')
        {
            out.push(BehaviorShift::NewDomainLiteral {
                field: field.to_owned(),
                value: value.to_owned(),
            });
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ChangeKind {
    /// A new symbol. Never breaks existing users (but may collide with a concurrent addition).
    Added,
    /// The symbol disappeared. Breaks every user.
    Removed,
    /// The symbol disappeared and an identical body reappeared under a new name.
    Renamed { to: SymbolId },
    /// The contract (signature, annotations, decorators, bases, ...) changed.
    ContractChanged,
    /// Only the implementation changed; the contract is identical.
    BodyChanged,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolChange {
    pub symbol: SymbolId,
    pub symbol_kind: SymbolKind,
    pub path: String,
    #[serde(flatten)]
    pub kind: ChangeKind,
    pub before: Option<Contract>,
    pub after: Option<Contract>,
    /// For `ContractChanged` with structured signatures on both sides: whether
    /// existing call sites may break.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<Compat>,
    /// For `BodyChanged`: high-precision behavioral shifts (removed return keys,
    /// new nullability, new thrown exceptions, new status-domain values).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub behavioral_shifts: Vec<BehaviorShift>,
}

impl SymbolChange {
    /// True if other code that uses this symbol may stop working.
    pub fn is_contract_change(&self) -> bool {
        matches!(
            self.kind,
            ChangeKind::Removed | ChangeKind::Renamed { .. } | ChangeKind::ContractChanged
        )
    }

    /// True if call sites written against the old contract may stop working.
    /// Without a structured signature every contract change counts as breaking.
    pub fn is_breaking(&self) -> bool {
        match self.kind {
            ChangeKind::Removed | ChangeKind::Renamed { .. } => true,
            ChangeKind::ContractChanged => self.compat.as_ref().is_none_or(|c| c.breaking),
            _ => false,
        }
    }

    pub fn is_body_change(&self) -> bool {
        matches!(self.kind, ChangeKind::BodyChanged)
    }
}

/// Compare two symbol tables (e.g. the base version and an agent's worktree).
///
/// Output order is deterministic (sorted by symbol id).
pub fn diff_symbols<'a>(
    before: impl IntoIterator<Item = &'a Symbol>,
    after: impl IntoIterator<Item = &'a Symbol>,
) -> Vec<SymbolChange> {
    let before: BTreeMap<&SymbolId, &Symbol> = before.into_iter().map(|s| (&s.id, s)).collect();
    let after: BTreeMap<&SymbolId, &Symbol> = after.into_iter().map(|s| (&s.id, s)).collect();

    let mut changes = Vec::new();
    let mut removed: Vec<&Symbol> = Vec::new();
    let mut added: Vec<&Symbol> = Vec::new();

    for (id, old) in &before {
        match after.get(id) {
            Some(new) => {
                if old.contract.digest != new.contract.digest {
                    changes.push(SymbolChange {
                        symbol: (*id).clone(),
                        symbol_kind: new.kind,
                        path: new.path.clone(),
                        kind: ChangeKind::ContractChanged,
                        before: Some(old.contract.clone()),
                        after: Some(new.contract.clone()),
                        compat: match (&old.contract.signature, &new.contract.signature) {
                            (Some(a), Some(b)) => {
                                let mut c = classify(a, b);
                                // Conservative soundness fallback: if the canonical
                                // contract digest changed (e.g. visibility, receiver
                                // mutability, `export`, `unsafe`, `const`, or generic
                                // bounds) yet `Signature` captured no difference, mark
                                // the change breaking rather than silently compatible.
                                if !c.breaking && c.reasons.is_empty() {
                                    c.breaking = true;
                                    c.reasons.push(
                                        "declaration contract changed (modifiers, visibility, receiver, or generics)"
                                            .into(),
                                    );
                                }
                                Some(c)
                            }
                            _ => None,
                        },
                        behavioral_shifts: Vec::new(),
                    });
                } else if old.body != new.body {
                    changes.push(SymbolChange {
                        symbol: (*id).clone(),
                        symbol_kind: new.kind,
                        path: new.path.clone(),
                        kind: ChangeKind::BodyChanged,
                        before: Some(old.contract.clone()),
                        after: Some(new.contract.clone()),
                        compat: None,
                        behavioral_shifts: diff_behavior(old, new),
                    });
                }
            }
            None => removed.push(old),
        }
    }
    for (id, new) in &after {
        if !before.contains_key(id) {
            added.push(new);
        }
    }

    // Rename detection: a removed and an added symbol of the same kind in the same
    // file with an identical, unambiguous body digest.
    let mut added_by_body: HashMap<(&str, SymbolKind, &str), Vec<usize>> = HashMap::new();
    for (i, s) in added.iter().enumerate() {
        added_by_body
            .entry((s.path.as_str(), s.kind, s.body.0.as_str()))
            .or_default()
            .push(i);
    }
    let mut consumed = vec![false; added.len()];
    for old in removed {
        let key = (old.path.as_str(), old.kind, old.body.0.as_str());
        let candidate = added_by_body
            .get(&key)
            .filter(|v| v.len() == 1)
            .map(|v| v[0])
            .filter(|&i| !consumed[i]);
        match candidate {
            Some(i) => {
                consumed[i] = true;
                changes.push(SymbolChange {
                    symbol: old.id.clone(),
                    symbol_kind: old.kind,
                    path: old.path.clone(),
                    kind: ChangeKind::Renamed {
                        to: added[i].id.clone(),
                    },
                    before: Some(old.contract.clone()),
                    after: Some(added[i].contract.clone()),
                    compat: None,
                    behavioral_shifts: Vec::new(),
                });
            }
            None => changes.push(SymbolChange {
                symbol: old.id.clone(),
                symbol_kind: old.kind,
                path: old.path.clone(),
                kind: ChangeKind::Removed,
                before: Some(old.contract.clone()),
                after: None,
                compat: None,
                behavioral_shifts: Vec::new(),
            }),
        }
    }
    for (i, new) in added.iter().enumerate() {
        if !consumed[i] {
            changes.push(SymbolChange {
                symbol: new.id.clone(),
                symbol_kind: new.kind,
                path: new.path.clone(),
                kind: ChangeKind::Added,
                before: None,
                after: Some(new.contract.clone()),
                compat: None,
                behavioral_shifts: Vec::new(),
            });
        }
    }

    changes.sort_by(|a, b| a.symbol.cmp(&b.symbol));
    changes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::symbol::{Digest, Span};

    fn sym(id: &str, contract: &str, body: &str) -> Symbol {
        Symbol {
            id: SymbolId::new(id),
            kind: SymbolKind::Function,
            path: "m.py".into(),
            span: Span {
                start_line: 1,
                end_line: 2,
            },
            contract: Contract::new(contract, contract),
            body: Digest::of(body),
            behavior: None,
        }
    }

    #[test]
    fn classifies_contract_body_add_remove() {
        let before = [
            sym("m.a", "def a(x)", "1"),
            sym("m.b", "def b()", "2"),
            sym("m.c", "def c()", "3"),
        ];
        let after = [
            sym("m.a", "def a(x, y)", "1"),
            sym("m.b", "def b()", "2'"),
            sym("m.d", "def d()", "4"),
        ];
        let changes = diff_symbols(&before, &after);
        let kinds: Vec<(&str, &ChangeKind)> = changes.iter().map(|c| (c.symbol.as_str(), &c.kind)).collect();
        assert_eq!(
            kinds,
            vec![
                ("m.a", &ChangeKind::ContractChanged),
                ("m.b", &ChangeKind::BodyChanged),
                ("m.c", &ChangeKind::Removed),
                ("m.d", &ChangeKind::Added),
            ]
        );
        assert!(changes[0].is_contract_change());
        assert!(!changes[1].is_contract_change());
    }

    #[test]
    fn detects_rename_by_identical_body() {
        let before = [sym("m.old", "def old(x)", "body")];
        let after = [sym("m.new", "def new(x)", "body")];
        let changes = diff_symbols(&before, &after);
        assert_eq!(changes.len(), 1);
        assert_eq!(
            changes[0].kind,
            ChangeKind::Renamed {
                to: SymbolId::new("m.new")
            }
        );
        assert!(changes[0].is_contract_change());
    }

    #[test]
    fn unchanged_symbols_produce_nothing() {
        let s = [sym("m.a", "def a()", "x")];
        assert!(diff_symbols(&s, &s).is_empty());
    }

    #[test]
    fn digest_change_with_identical_signature_falls_back_to_breaking() {
        use crate::symbol::{Param, ParamKind, Signature};
        let sig = Signature {
            params: vec![Param {
                name: "x".into(),
                kind: ParamKind::PositionalOnly,
                annotation: Some("i32".into()),
                default: None,
            }],
            ..Default::default()
        };
        let mut before = sym("m.f", "pub fn f(x: i32)", "1");
        before.contract = before.contract.with_signature(sig.clone());
        let mut after = sym("m.f", "fn f(x: i32)", "1");
        after.contract = after.contract.with_signature(sig);
        let changes = diff_symbols(&[before], &[after]);
        assert_eq!(changes.len(), 1);
        assert!(changes[0].is_contract_change());
        assert!(
            changes[0].is_breaking(),
            "visibility/modifier change with identical Signature must be conservatively breaking: {changes:#?}"
        );
    }
}

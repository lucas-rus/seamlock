//! Call compatibility of contract changes.
//!
//! A contract change is **breaking** if some call site that was valid against
//! the old contract may be invalid against the new one (e.g. a removed or newly
//! required parameter). It is **compatible** if every old call site stays valid
//! (e.g. a new parameter with a default, a new `**kwargs`). Compatible changes
//! still produce informational notices but never close the finish gate.
//!
//! The rules are deliberately conservative: anything whose effect on call sites
//! cannot be decided syntactically (decorator changes, changed annotations or
//! return types) counts as breaking. The speculative type-check catches what
//! the rules approve wrongly in the other direction.

use crate::symbol::{CallArgs, Param, ParamKind, Signature};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Compat {
    pub breaking: bool,
    /// Human-readable reasons, breaking ones first.
    pub reasons: Vec<String>,
}

fn is_positional(k: ParamKind) -> bool {
    matches!(k, ParamKind::PositionalOnly | ParamKind::PositionalOrKeyword)
}

/// Classify the change from `old` to `new` for existing call sites.
pub fn classify(old: &Signature, new: &Signature) -> Compat {
    let mut breaking = Vec::new();
    let mut compatible = Vec::new();

    if old.is_async != new.is_async {
        breaking.push(format!("became {}", if new.is_async { "async" } else { "sync" }));
    }

    for d in old.decorators.iter().filter(|d| !new.decorators.contains(d)) {
        breaking.push(format!("decorator removed: {d}"));
    }
    for d in new.decorators.iter().filter(|d| !old.decorators.contains(d)) {
        breaking.push(format!("decorator added: {d}"));
    }

    for b in old.bases.iter().filter(|b| !new.bases.contains(b)) {
        breaking.push(format!("base removed: {b}"));
    }
    for b in new.bases.iter().filter(|b| !old.bases.contains(b)) {
        compatible.push(format!("base added: {b}"));
    }

    match (&old.returns, &new.returns) {
        (Some(a), Some(b)) if a != b => breaking.push(format!("return type changed: {a} -> {b}")),
        (Some(a), None) => compatible.push(format!("return annotation removed: {a}")),
        (None, Some(b)) => compatible.push(format!("return annotation added: {b}")),
        _ => {}
    }

    let old_pos: Vec<usize> = old
        .params
        .iter()
        .enumerate()
        .filter_map(|(i, p)| is_positional(p.kind).then_some(i))
        .collect();
    let new_pos: Vec<usize> = new
        .params
        .iter()
        .enumerate()
        .filter_map(|(i, p)| is_positional(p.kind).then_some(i))
        .collect();
    let new_has_var_kw = new.params.iter().any(|p| p.kind == ParamKind::VarKeyword);
    let new_has_var_pos = new.params.iter().any(|p| p.kind == ParamKind::VarPositional);
    let mut matched_new = vec![false; new.params.len()];

    let compare_pair = |p: &Param, q: &Param, breaking: &mut Vec<String>, compatible: &mut Vec<String>| {
        match (p.kind, q.kind) {
            (a, b) if a == b => {}
            (ParamKind::PositionalOrKeyword, ParamKind::KeywordOnly) => {
                breaking.push(format!("parameter `{}` became keyword-only", p.name))
            }
            (ParamKind::PositionalOrKeyword, ParamKind::PositionalOnly) => {
                breaking.push(format!("parameter `{}` became positional-only", p.name))
            }
            (ParamKind::KeywordOnly | ParamKind::PositionalOnly, ParamKind::PositionalOrKeyword) => {
                compatible.push(format!("parameter `{}` accepts more call forms", p.name))
            }
            (a, b) => breaking.push(format!("parameter `{}` kind changed: {a:?} -> {b:?}", p.name)),
        }
        if p.has_default() && !q.has_default() {
            breaking.push(format!("parameter `{}` is now required", p.name));
        } else if !p.has_default() && q.has_default() {
            compatible.push(format!("parameter `{}` is now optional", p.name));
        } else if p.default != q.default {
            compatible.push(format!("default of `{}` changed (behavioural)", p.name));
        }
        match (&p.annotation, &q.annotation) {
            (Some(a), Some(b)) if a != b => breaking.push(format!("type of `{}` changed: {a} -> {b}", p.name)),
            (None, Some(b)) => compatible.push(format!("`{}` annotated as {b}", p.name)),
            (Some(a), None) => compatible.push(format!("annotation of `{}` removed: {a}", p.name)),
            _ => {}
        }
    };

    for (oi, p) in old.params.iter().enumerate() {
        if p.kind == ParamKind::PositionalOnly {
            let pos_i = old_pos
                .iter()
                .position(|&idx| idx == oi)
                .expect("positional-only in old_pos");
            // If this positional-only parameter's name moved to a different positional slot,
            // treat that as a breaking reorder (catches untyped JS/TS/Python swaps like `(a, b) -> (b, a)`).
            if let Some(moved_slot) = new_pos
                .iter()
                .position(|&ni| !matched_new[ni] && new.params[ni].name == p.name)
                && moved_slot != pos_i
            {
                let ni = new_pos[moved_slot];
                matched_new[ni] = true;
                breaking.push(format!(
                    "positional parameter `{}` moved from #{} to #{}",
                    p.name,
                    pos_i + 1,
                    moved_slot + 1
                ));
                compare_pair(p, &new.params[ni], &mut breaking, &mut compatible);
                continue;
            }
            // Otherwise positional-only parameters bind strictly by position: renaming them is compatible.
            if let Some(&ni) = new_pos.get(pos_i)
                && !matched_new[ni]
            {
                matched_new[ni] = true;
                let q = &new.params[ni];
                if p.name != q.name {
                    compatible.push(format!(
                        "positional-only parameter #{} renamed: `{}` -> `{}`",
                        pos_i + 1,
                        p.name,
                        q.name
                    ));
                }
                compare_pair(p, q, &mut breaking, &mut compatible);
                continue;
            }
            // Slot vanished: check if the parameter moved to keyword-only or was removed.
            if let Some(ni) = new
                .params
                .iter()
                .enumerate()
                .find_map(|(ni, q)| (!matched_new[ni] && q.name == p.name).then_some(ni))
            {
                matched_new[ni] = true;
                compare_pair(p, &new.params[ni], &mut breaking, &mut compatible);
            } else {
                breaking.push(format!("parameter `{}` removed", p.name));
            }
            continue;
        }

        let Some(ni) = new
            .params
            .iter()
            .enumerate()
            .find_map(|(ni, q)| (!matched_new[ni] && q.name == p.name).then_some(ni))
        else {
            match p.kind {
                ParamKind::VarPositional if new_has_var_pos => {
                    if let Some(vi) = new
                        .params
                        .iter()
                        .enumerate()
                        .find_map(|(ni, q)| (!matched_new[ni] && q.kind == ParamKind::VarPositional).then_some(ni))
                    {
                        matched_new[vi] = true;
                    }
                    compatible.push(format!("*{} renamed", p.name));
                }
                ParamKind::VarKeyword if new_has_var_kw => {
                    if let Some(vi) = new
                        .params
                        .iter()
                        .enumerate()
                        .find_map(|(ni, q)| (!matched_new[ni] && q.kind == ParamKind::VarKeyword).then_some(ni))
                    {
                        matched_new[vi] = true;
                    }
                    compatible.push(format!("**{} renamed", p.name));
                }
                ParamKind::KeywordOnly if new_has_var_kw => {
                    compatible.push(format!("parameter `{}` absorbed by **kwargs", p.name))
                }
                _ => breaking.push(format!("parameter `{}` removed or renamed", p.name)),
            }
            continue;
        };
        matched_new[ni] = true;
        let q = &new.params[ni];
        compare_pair(p, q, &mut breaking, &mut compatible);

        // Positional-or-keyword callers depend on the positional slot as well as the name.
        if is_positional(p.kind)
            && is_positional(q.kind)
            && let (Some(i), Some(j)) = (
                old_pos.iter().position(|&idx| idx == oi),
                new_pos.iter().position(|&idx| idx == ni),
            )
            && i != j
        {
            breaking.push(format!(
                "positional parameter `{}` moved from #{} to #{}",
                p.name,
                i + 1,
                j + 1
            ));
        }
    }

    for (ni, q) in new.params.iter().enumerate() {
        if matched_new[ni] {
            continue;
        }
        match q.kind {
            ParamKind::VarPositional | ParamKind::VarKeyword => compatible.push(format!(
                "accepts {}{}",
                if q.kind == ParamKind::VarPositional { "*" } else { "**" },
                q.name
            )),
            _ if q.has_default() => compatible.push(format!("new optional parameter `{}`", q.name)),
            _ => breaking.push(format!("new required parameter `{}`", q.name)),
        }
    }

    let is_breaking = !breaking.is_empty();
    breaking.extend(compatible);
    Compat {
        breaking: is_breaking,
        reasons: breaking,
    }
}

/// Problems a call site would have against `sig` (empty = it conforms).
/// `bound`: the first parameter (`self`/`cls`) is supplied implicitly.
pub fn check_call(sig: &Signature, call: &CallArgs, bound: bool) -> Vec<String> {
    let params: Vec<&Param> = sig.params.iter().skip(usize::from(bound)).collect();
    let positional: Vec<&Param> = params.iter().copied().filter(|p| is_positional(p.kind)).collect();
    let has_var_pos = params.iter().any(|p| p.kind == ParamKind::VarPositional);
    let has_var_kw = params.iter().any(|p| p.kind == ParamKind::VarKeyword);
    let mut problems = Vec::new();
    let mut filled: Vec<&str> = Vec::new();

    let n = call.positional as usize;
    if n > positional.len() && !has_var_pos {
        problems.push(format!(
            "takes {} positional argument(s) but {n} were given",
            positional.len()
        ));
    }
    filled.extend(positional.iter().take(n).map(|p| p.name.as_str()));

    for k in &call.keywords {
        match params.iter().find(|p| &p.name == k) {
            Some(p) if p.kind == ParamKind::PositionalOnly => problems.push(format!("`{k}` is positional-only")),
            Some(p) if matches!(p.kind, ParamKind::PositionalOrKeyword | ParamKind::KeywordOnly) => {
                if filled.contains(&p.name.as_str()) {
                    problems.push(format!("multiple values for argument `{k}`"));
                }
                filled.push(&p.name);
            }
            _ if has_var_kw => {}
            _ => problems.push(format!("unexpected keyword argument `{k}`")),
        }
    }

    if !(call.star || call.double_star) {
        for p in &params {
            let required = !p.has_default()
                && matches!(
                    p.kind,
                    ParamKind::PositionalOnly | ParamKind::PositionalOrKeyword | ParamKind::KeywordOnly
                );
            if required && !filled.contains(&p.name.as_str()) {
                problems.push(format!("missing required argument `{}`", p.name));
            }
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(name: &str, kind: ParamKind, default: Option<&str>) -> Param {
        Param {
            name: name.into(),
            kind,
            annotation: None,
            default: default.map(str::to_owned),
        }
    }
    use ParamKind::*;

    fn sig(params: Vec<Param>) -> Signature {
        Signature {
            params,
            ..Default::default()
        }
    }

    #[test]
    fn new_required_keyword_only_is_breaking() {
        // send_email(to, body) -> send_email(to, body, *, user_id)
        let old = sig(vec![
            p("to", PositionalOrKeyword, None),
            p("body", PositionalOrKeyword, None),
        ]);
        let new = sig(vec![
            p("to", PositionalOrKeyword, None),
            p("body", PositionalOrKeyword, None),
            p("user_id", KeywordOnly, None),
        ]);
        let c = classify(&old, &new);
        assert!(c.breaking);
        assert!(c.reasons[0].contains("user_id"));
    }

    fn call(positional: u32, keywords: &[&str]) -> CallArgs {
        CallArgs {
            positional,
            keywords: keywords.iter().map(|s| s.to_string()).collect(),
            star: false,
            double_star: false,
        }
    }

    #[test]
    fn call_conformance() {
        // def send_email(to, body, *, user_id)
        let s = sig(vec![
            p("to", PositionalOrKeyword, None),
            p("body", PositionalOrKeyword, None),
            p("user_id", KeywordOnly, None),
        ]);
        assert_eq!(
            check_call(&s, &call(2, &[]), false),
            vec!["missing required argument `user_id`".to_string()]
        );
        assert!(check_call(&s, &call(2, &["user_id"]), false).is_empty());
        assert!(!check_call(&s, &call(3, &["user_id"]), false).is_empty());
        assert!(!check_call(&s, &call(2, &["user_id", "cc"]), false).is_empty());
        // Bound method: self is implicit.
        let m = sig(vec![
            p("self", PositionalOrKeyword, None),
            p("x", PositionalOrKeyword, None),
        ]);
        assert!(check_call(&m, &call(1, &[]), true).is_empty());
        // Splats make missing arguments unknowable.
        let mut c = call(0, &[]);
        c.double_star = true;
        assert!(check_call(&s, &c, false).is_empty());
    }

    #[test]
    fn new_optional_parameter_is_compatible() {
        let old = sig(vec![p("to", PositionalOrKeyword, None)]);
        let new = sig(vec![
            p("to", PositionalOrKeyword, None),
            p("retries", KeywordOnly, Some("3")),
        ]);
        assert!(!classify(&old, &new).breaking);
    }

    #[test]
    fn removed_renamed_reordered_or_required_parameters_are_breaking() {
        let old = sig(vec![
            p("a", PositionalOrKeyword, None),
            p("b", PositionalOrKeyword, Some("1")),
        ]);
        assert!(classify(&old, &sig(vec![p("a", PositionalOrKeyword, None)])).breaking);
        assert!(
            classify(
                &old,
                &sig(vec![
                    p("a", PositionalOrKeyword, None),
                    p("c", PositionalOrKeyword, Some("1"))
                ])
            )
            .breaking
        );
        assert!(
            classify(
                &old,
                &sig(vec![
                    p("b", PositionalOrKeyword, Some("1")),
                    p("a", PositionalOrKeyword, None)
                ])
            )
            .breaking
        );
        assert!(
            classify(
                &old,
                &sig(vec![
                    p("a", PositionalOrKeyword, None),
                    p("b", PositionalOrKeyword, None)
                ])
            )
            .breaking
        );
    }

    #[test]
    fn adding_kwargs_and_relaxing_is_compatible() {
        let old = sig(vec![p("a", KeywordOnly, None)]);
        let new = sig(vec![p("a", PositionalOrKeyword, Some("0")), p("kw", VarKeyword, None)]);
        let c = classify(&old, &new);
        assert!(!c.breaking, "{:?}", c.reasons);
    }

    #[test]
    fn decorator_and_return_type_changes_are_conservatively_breaking() {
        let old = sig(vec![]);
        let mut new = sig(vec![]);
        new.decorators = vec!["@ staticmethod".into()];
        assert!(classify(&old, &new).breaking);
        let mut a = sig(vec![]);
        a.returns = Some("int".into());
        let mut b = sig(vec![]);
        b.returns = Some("str".into());
        assert!(classify(&a, &b).breaking);
    }

    #[test]
    fn positional_only_rename_is_compatible_while_swap_or_type_change_is_breaking() {
        let p_typed = |name: &str, ty: &str| Param {
            name: name.into(),
            kind: PositionalOnly,
            annotation: Some(ty.into()),
            default: None,
        };
        let old = sig(vec![p_typed("a", "i32"), p_typed("b", "i32")]);
        // Pure rename in TS/Rust/Go/C++/Python positional-only is compatible.
        let renamed = sig(vec![p_typed("lhs", "i32"), p_typed("rhs", "i32")]);
        let c = classify(&old, &renamed);
        assert!(!c.breaking, "{:?}", c.reasons);

        // Swapping positional parameter names is breaking (catches untyped swaps).
        let swapped = sig(vec![p_typed("b", "i32"), p_typed("a", "i32")]);
        assert!(classify(&old, &swapped).breaking);

        // Renaming AND changing type is breaking.
        let retyped = sig(vec![p_typed("lhs", "String"), p_typed("rhs", "i32")]);
        assert!(classify(&old, &retyped).breaking);

        // Removing a positional-only parameter is breaking.
        let shorter = sig(vec![p_typed("a", "i32")]);
        assert!(classify(&old, &shorter).breaking);

        // Adding a new required positional-only parameter is breaking; optional is compatible.
        let longer_req = sig(vec![p_typed("a", "i32"), p_typed("b", "i32"), p_typed("c", "i32")]);
        assert!(classify(&old, &longer_req).breaking);
        let mut opt = p_typed("c", "i32");
        opt.default = Some("0".into());
        let longer_opt = sig(vec![p_typed("a", "i32"), p_typed("b", "i32"), opt]);
        assert!(!classify(&old, &longer_opt).breaking);
    }
}

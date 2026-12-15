//! Tier-1 high-precision static behavioral profiling for Python and TypeScript/JS.
//!
//! Extracts compact, unambiguous AST signals from function/method bodies:
//! - closed returned dict/object literal key sets (detects removed/renamed keys;
//!   additive keys and dynamic returns never alarm),
//! - newly introduced null/None returns (ignoring void early-exit `return`),
//! - newly raised/thrown exception classes,
//! - newly introduced status/state domain literals (`status="cancelled"`, etc.).
//!
//! Also extracts enclosing caller guards (`null_guarded`, `try_guarded`, `accessed_keys`)
//! so guarded callers and clean refactors stay 100% silent.

use seamlock_core::{BehaviorProfile, CallerContext};
use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use tree_sitter::Node;

const DOMAIN_FIELDS: &[&str] = &["status", "state", "role", "phase", "stage"];

fn unquote_str(raw: &str) -> Option<String> {
    let t = raw.trim();
    // Strip optional Python string prefix like `r"..."`, `u"..."`, `b"..."`
    let t = t.trim_start_matches(['r', 'R', 'u', 'U', 'b', 'B']);
    if t.len() >= 2 {
        let bytes = t.as_bytes();
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') || (first == b'`' && last == b'`') {
            let inner = &t[1..t.len() - 1];
            if !inner.contains("${") {
                return Some(inner.to_owned());
            }
        }
    }
    None
}

fn is_short_domain_literal(s: &str) -> bool {
    (2..=24).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        && s.bytes().any(|b| b.is_ascii_lowercase())
}

fn is_domain_field(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    DOMAIN_FIELDS.contains(&lower.as_str())
}

fn text<'a>(node: Node, src: &'a [u8]) -> &'a str {
    node.utf8_text(src).unwrap_or("")
}

// ============================================================================
// Python
// ============================================================================

fn extract_py_closed_dict(e: Node, src: &[u8]) -> Option<BTreeSet<String>> {
    if e.kind() != "dictionary" {
        return None;
    }
    let mut keys = BTreeSet::new();
    let mut cur = e.walk();
    for ch in e.named_children(&mut cur) {
        match ch.kind() {
            "pair" => {
                if let Some(k) = ch.child_by_field_name("key")
                    && k.kind() == "string"
                    && let Some(ks) = unquote_str(text(k, src))
                {
                    keys.insert(ks);
                } else {
                    return None;
                }
            }
            "dictionary_splat" => return None,
            _ => {}
        }
    }
    (!keys.is_empty()).then_some(keys)
}

/// Collect single-assignment, unmutated local dict bindings (`res = {"a": 1, ...}`)
/// inside a Python function body. Any reassignment, subscript/attribute write,
/// method call, `del`, or passing the variable to another call poisons the binding
/// (`None`) so dynamic mutations never produce false alarms.
fn collect_py_local_dicts(body: Node, src: &[u8]) -> BTreeMap<String, Option<BTreeSet<String>>> {
    let mut bindings: BTreeMap<String, Option<BTreeSet<String>>> = BTreeMap::new();

    fn walk(n: Node, src: &[u8], bindings: &mut BTreeMap<String, Option<BTreeSet<String>>>) {
        match n.kind() {
            "function_definition" | "lambda" | "class_definition" => return,
            "assignment" => {
                if let (Some(left), Some(right)) = (n.child_by_field_name("left"), n.child_by_field_name("right")) {
                    match left.kind() {
                        "identifier" => {
                            let name = text(left, src).trim().to_owned();
                            if !name.is_empty() {
                                match bindings.entry(name) {
                                    Entry::Occupied(mut e) => {
                                        // Reassigned -> poison so we don't guess control-flow shape.
                                        e.insert(None);
                                    }
                                    Entry::Vacant(e) => {
                                        e.insert(extract_py_closed_dict(right, src));
                                    }
                                }
                            }
                        }
                        "subscript" => {
                            if let Some(obj) = left.child_by_field_name("value")
                                && obj.kind() == "identifier"
                            {
                                bindings.insert(text(obj, src).trim().to_owned(), None);
                            }
                        }
                        "attribute" => {
                            if let Some(obj) = left.child_by_field_name("object")
                                && obj.kind() == "identifier"
                            {
                                bindings.insert(text(obj, src).trim().to_owned(), None);
                            }
                        }
                        _ => {}
                    }
                }
            }
            "delete_statement" => {
                let mut cur = n.walk();
                for ch in n.named_children(&mut cur) {
                    if ch.kind() == "subscript"
                        && let Some(obj) = ch.child_by_field_name("value")
                        && obj.kind() == "identifier"
                    {
                        bindings.insert(text(obj, src).trim().to_owned(), None);
                    }
                }
            }
            "call" => {
                // Method calls like `res.update(...)` or `res.pop(...)` mutate `res`.
                if let Some(func) = n.child_by_field_name("function")
                    && func.kind() == "attribute"
                    && let Some(obj) = func.child_by_field_name("object")
                    && obj.kind() == "identifier"
                {
                    bindings.insert(text(obj, src).trim().to_owned(), None);
                }
                // Passing `res` into any helper (`enrich(res)`) may mutate it in-place.
                if let Some(args) = n.child_by_field_name("arguments") {
                    let mut cur = args.walk();
                    for arg in args.named_children(&mut cur) {
                        if arg.kind() == "identifier" {
                            bindings.insert(text(arg, src).trim().to_owned(), None);
                        } else if arg.kind() == "keyword_argument"
                            && let Some(v) = arg.child_by_field_name("value")
                            && v.kind() == "identifier"
                        {
                            bindings.insert(text(v, src).trim().to_owned(), None);
                        }
                    }
                }
            }
            _ => {}
        }
        let mut cur = n.walk();
        for ch in n.named_children(&mut cur) {
            walk(ch, src, bindings);
        }
    }

    let mut cur = body.walk();
    for ch in body.named_children(&mut cur) {
        walk(ch, src, &mut bindings);
    }
    bindings
}

pub fn extract_python_behavior(body: Node, src: &[u8], skip_domain: bool) -> Option<BehaviorProfile> {
    let local_dicts = collect_py_local_dicts(body, src);
    let mut dict_sets: Vec<BTreeSet<String>> = Vec::new();
    let mut all_closed_dict = true;
    let mut has_value_return = false;
    let mut has_null_return = false;
    let mut throws = BTreeSet::new();
    let mut domain_lits = BTreeSet::new();

    #[allow(clippy::too_many_arguments)]
    fn walk(
        n: Node,
        src: &[u8],
        skip_domain: bool,
        local_dicts: &BTreeMap<String, Option<BTreeSet<String>>>,
        dict_sets: &mut Vec<BTreeSet<String>>,
        all_closed_dict: &mut bool,
        has_value_return: &mut bool,
        has_null_return: &mut bool,
        throws: &mut BTreeSet<String>,
        domain_lits: &mut BTreeSet<String>,
    ) {
        match n.kind() {
            "function_definition" | "lambda" | "class_definition" => return,
            "return_statement" => {
                let expr = n.named_child(0);
                match expr {
                    None => *has_null_return = true,
                    Some(e) if e.kind() == "none" => *has_null_return = true,
                    Some(e) if e.kind() == "dictionary" => {
                        *has_value_return = true;
                        if let Some(keys) = extract_py_closed_dict(e, src) {
                            dict_sets.push(keys);
                        } else {
                            *all_closed_dict = false;
                        }
                    }
                    Some(e) if e.kind() == "identifier" => {
                        *has_value_return = true;
                        let name = text(e, src).trim();
                        if let Some(Some(keys)) = local_dicts.get(name) {
                            dict_sets.push(keys.clone());
                        } else {
                            *all_closed_dict = false;
                        }
                    }
                    Some(_) => {
                        *has_value_return = true;
                        *all_closed_dict = false;
                    }
                }
            }
            "raise_statement" => {
                if let Some(e) = n.named_child(0) {
                    let target = if e.kind() == "call" {
                        e.child_by_field_name("function").unwrap_or(e)
                    } else {
                        e
                    };
                    let raw = text(target, src).trim();
                    let name = raw.rsplit('.').next().unwrap_or(raw).trim();
                    if !name.is_empty()
                        && name.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    {
                        throws.insert(name.to_owned());
                    }
                }
            }
            "pair" if !skip_domain => {
                if let (Some(k), Some(v)) = (n.child_by_field_name("key"), n.child_by_field_name("value"))
                    && k.kind() == "string"
                    && v.kind() == "string"
                    && let (Some(ks), Some(vs)) = (unquote_str(text(k, src)), unquote_str(text(v, src)))
                    && is_domain_field(&ks)
                    && is_short_domain_literal(&vs)
                {
                    domain_lits.insert(format!("{}={vs}", ks.to_ascii_lowercase()));
                }
            }
            "assignment" if !skip_domain => {
                if let (Some(left), Some(right)) = (n.child_by_field_name("left"), n.child_by_field_name("right"))
                    && right.kind() == "string"
                    && let Some(vs) = unquote_str(text(right, src))
                    && is_short_domain_literal(&vs)
                {
                    let field = match left.kind() {
                        "attribute" => left.child_by_field_name("attribute").map(|a| text(a, src).to_owned()),
                        "subscript" => left
                            .child_by_field_name("subscript")
                            .and_then(|s| unquote_str(text(s, src))),
                        _ => None,
                    };
                    if let Some(f) = field
                        && is_domain_field(&f)
                    {
                        domain_lits.insert(format!("{}={vs}", f.to_ascii_lowercase()));
                    }
                }
            }
            "keyword_argument" if !skip_domain => {
                if let (Some(k), Some(v)) = (n.child_by_field_name("name"), n.child_by_field_name("value"))
                    && v.kind() == "string"
                    && let Some(vs) = unquote_str(text(v, src))
                    && is_short_domain_literal(&vs)
                {
                    let ks = text(k, src).trim();
                    if is_domain_field(ks) {
                        domain_lits.insert(format!("{}={vs}", ks.to_ascii_lowercase()));
                    }
                }
            }
            _ => {}
        }

        let mut cur = n.walk();
        for ch in n.named_children(&mut cur) {
            walk(
                ch,
                src,
                skip_domain,
                local_dicts,
                dict_sets,
                all_closed_dict,
                has_value_return,
                has_null_return,
                throws,
                domain_lits,
            );
        }
    }

    let mut cur = body.walk();
    for ch in body.named_children(&mut cur) {
        walk(
            ch,
            src,
            skip_domain,
            &local_dicts,
            &mut dict_sets,
            &mut all_closed_dict,
            &mut has_value_return,
            &mut has_null_return,
            &mut throws,
            &mut domain_lits,
        );
    }

    let return_keys = if all_closed_dict && !dict_sets.is_empty() {
        let mut inter = dict_sets[0].clone();
        for s in &dict_sets[1..] {
            inter.retain(|k| s.contains(k));
        }
        (!inter.is_empty()).then(|| inter.into_iter().collect())
    } else {
        None
    };

    let prof = BehaviorProfile {
        return_keys,
        returns_null: has_null_return && has_value_return,
        throws: throws.into_iter().collect(),
        domain_literals: domain_lits.into_iter().collect(),
    };
    (!prof.is_empty()).then_some(prof)
}

pub fn extract_python_caller_ctx(fn_node: Node, src: &[u8]) -> CallerContext {
    let mut null_guarded = false;
    let mut try_guarded = false;
    let mut keys = BTreeSet::new();

    fn walk(
        n: Node,
        src: &[u8],
        is_root: bool,
        null_guarded: &mut bool,
        try_guarded: &mut bool,
        keys: &mut BTreeSet<String>,
    ) {
        if !is_root && matches!(n.kind(), "function_definition" | "class_definition") {
            return;
        }
        match n.kind() {
            "try_statement" => *try_guarded = true,
            "comparison_operator" => {
                let mut cur = n.walk();
                if n.named_children(&mut cur).any(|c| c.kind() == "none") {
                    *null_guarded = true;
                }
            }
            "if_statement" | "conditional_expression" => {
                if let Some(cond) = n.child_by_field_name("condition") {
                    let ct = text(cond, src);
                    if cond.kind() == "identifier" || cond.kind() == "not_operator" || ct.contains("None") {
                        *null_guarded = true;
                    }
                }
            }
            "boolean_operator" => {
                if text(n, src).contains(" or ") {
                    *null_guarded = true;
                }
            }
            "subscript" => {
                if let Some(sub) = n.child_by_field_name("subscript")
                    && let Some(s) = unquote_str(text(sub, src))
                {
                    keys.insert(s);
                }
            }
            "attribute" => {
                if let Some(a) = n.child_by_field_name("attribute") {
                    let name = text(a, src).trim();
                    if !name.is_empty() {
                        keys.insert(name.to_owned());
                    }
                }
            }
            "string" => {
                if let Some(s) = unquote_str(text(n, src))
                    && (1..=32).contains(&s.len())
                {
                    keys.insert(s);
                }
            }
            _ => {}
        }
        let mut cur = n.walk();
        for ch in n.named_children(&mut cur) {
            walk(ch, src, false, null_guarded, try_guarded, keys);
        }
    }

    walk(fn_node, src, true, &mut null_guarded, &mut try_guarded, &mut keys);
    CallerContext {
        null_guarded,
        try_guarded,
        accessed_keys: keys.into_iter().collect(),
    }
}

// ============================================================================
// TypeScript / JavaScript
// ============================================================================

fn unwrap_ts_expr(mut e: Node) -> Node {
    loop {
        match e.kind() {
            "parenthesized_expression" | "as_expression" | "satisfies_expression" => {
                if let Some(inner) = e.named_child(0) {
                    e = inner;
                } else {
                    return e;
                }
            }
            _ => return e,
        }
    }
}

fn extract_ts_closed_obj(e: Node, src: &[u8]) -> Option<BTreeSet<String>> {
    let e = unwrap_ts_expr(e);
    if e.kind() != "object" {
        return None;
    }
    let mut keys = BTreeSet::new();
    let mut cur = e.walk();
    for ch in e.named_children(&mut cur) {
        match ch.kind() {
            "pair" => {
                let k = ch.child_by_field_name("key")?;
                let kt = text(k, src).trim();
                let name = unquote_str(kt).unwrap_or_else(|| kt.to_owned());
                if !name.is_empty() && k.kind() != "computed_property_name" {
                    keys.insert(name);
                } else {
                    return None;
                }
            }
            "shorthand_property_identifier" => {
                let name = text(ch, src).trim();
                if !name.is_empty() {
                    keys.insert(name.to_owned());
                }
            }
            "spread_element" => return None,
            _ => {}
        }
    }
    (!keys.is_empty()).then_some(keys)
}

/// Collect single-declaration, unmutated local object bindings (`const res = { ... }`)
/// inside a TypeScript/JS function body. Any reassignment, property mutation, `delete`,
/// or passing the variable to another call poisons the binding (`None`).
fn collect_ts_local_objs(body: Node, src: &[u8]) -> BTreeMap<String, Option<BTreeSet<String>>> {
    let mut bindings: BTreeMap<String, Option<BTreeSet<String>>> = BTreeMap::new();

    fn walk(n: Node, src: &[u8], bindings: &mut BTreeMap<String, Option<BTreeSet<String>>>) {
        match n.kind() {
            "function_declaration"
            | "function_expression"
            | "arrow_function"
            | "method_definition"
            | "class_declaration" => return,
            "variable_declarator" => {
                if let Some(name_node) = n.child_by_field_name("name")
                    && name_node.kind() == "identifier"
                {
                    let name = text(name_node, src).trim().to_owned();
                    if !name.is_empty() {
                        let init = n
                            .child_by_field_name("value")
                            .and_then(|v| extract_ts_closed_obj(v, src));
                        match bindings.entry(name) {
                            Entry::Occupied(mut e) => {
                                e.insert(None);
                            }
                            Entry::Vacant(e) => {
                                e.insert(init);
                            }
                        }
                    }
                }
            }
            "assignment_expression" => {
                if let Some(left) = n.child_by_field_name("left") {
                    match left.kind() {
                        "identifier" => {
                            bindings.insert(text(left, src).trim().to_owned(), None);
                        }
                        "member_expression" | "subscript_expression" => {
                            if let Some(obj) = left.child_by_field_name("object")
                                && obj.kind() == "identifier"
                            {
                                bindings.insert(text(obj, src).trim().to_owned(), None);
                            }
                        }
                        _ => {}
                    }
                }
            }
            "unary_expression" => {
                if text(n, src).trim_start().starts_with("delete")
                    && let Some(arg) = n.child_by_field_name("argument")
                    && matches!(arg.kind(), "member_expression" | "subscript_expression")
                    && let Some(obj) = arg.child_by_field_name("object")
                    && obj.kind() == "identifier"
                {
                    bindings.insert(text(obj, src).trim().to_owned(), None);
                }
            }
            "call_expression" => {
                if let Some(args) = n.child_by_field_name("arguments") {
                    let mut cur = args.walk();
                    for arg in args.named_children(&mut cur) {
                        if arg.kind() == "identifier" {
                            bindings.insert(text(arg, src).trim().to_owned(), None);
                        }
                    }
                }
            }
            _ => {}
        }
        let mut cur = n.walk();
        for ch in n.named_children(&mut cur) {
            walk(ch, src, bindings);
        }
    }

    let mut cur = body.walk();
    for ch in body.named_children(&mut cur) {
        walk(ch, src, &mut bindings);
    }
    bindings
}

pub fn extract_ts_behavior(body: Node, src: &[u8], skip_domain: bool) -> Option<BehaviorProfile> {
    let local_objs = collect_ts_local_objs(body, src);
    let mut obj_sets: Vec<BTreeSet<String>> = Vec::new();
    let mut all_closed_obj = true;
    let mut has_value_return = false;
    let mut has_null_return = false;
    let mut throws = BTreeSet::new();
    let mut domain_lits = BTreeSet::new();

    #[allow(clippy::too_many_arguments)]
    fn walk(
        n: Node,
        src: &[u8],
        skip_domain: bool,
        local_objs: &BTreeMap<String, Option<BTreeSet<String>>>,
        obj_sets: &mut Vec<BTreeSet<String>>,
        all_closed_obj: &mut bool,
        has_value_return: &mut bool,
        has_null_return: &mut bool,
        throws: &mut BTreeSet<String>,
        domain_lits: &mut BTreeSet<String>,
    ) {
        match n.kind() {
            "function_declaration"
            | "function_expression"
            | "arrow_function"
            | "method_definition"
            | "class_declaration" => return,
            "return_statement" => {
                let expr = n.named_child(0).map(unwrap_ts_expr);
                match expr {
                    None => *has_null_return = true,
                    Some(e) if matches!(e.kind(), "null" | "undefined") => *has_null_return = true,
                    Some(e) if e.kind() == "object" => {
                        *has_value_return = true;
                        if let Some(keys) = extract_ts_closed_obj(e, src) {
                            obj_sets.push(keys);
                        } else {
                            *all_closed_obj = false;
                        }
                    }
                    Some(e) if e.kind() == "identifier" => {
                        *has_value_return = true;
                        let name = text(e, src).trim();
                        if let Some(Some(keys)) = local_objs.get(name) {
                            obj_sets.push(keys.clone());
                        } else {
                            *all_closed_obj = false;
                        }
                    }
                    Some(_) => {
                        *has_value_return = true;
                        *all_closed_obj = false;
                    }
                }
            }
            "throw_statement" => {
                if let Some(e) = n.named_child(0) {
                    let target = match e.kind() {
                        "new_expression" => e.child_by_field_name("constructor").unwrap_or(e),
                        "call_expression" => e.child_by_field_name("function").unwrap_or(e),
                        _ => e,
                    };
                    let raw = text(target, src).trim();
                    let name = raw.rsplit('.').next().unwrap_or(raw).trim();
                    if !name.is_empty()
                        && name.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    {
                        throws.insert(name.to_owned());
                    }
                }
            }
            "pair" if !skip_domain => {
                if let (Some(k), Some(v)) = (n.child_by_field_name("key"), n.child_by_field_name("value"))
                    && v.kind() == "string"
                    && let Some(vs) = unquote_str(text(v, src))
                    && is_short_domain_literal(&vs)
                {
                    let kt = text(k, src).trim();
                    let ks = unquote_str(kt).unwrap_or_else(|| kt.to_owned());
                    if is_domain_field(&ks) {
                        domain_lits.insert(format!("{}={vs}", ks.to_ascii_lowercase()));
                    }
                }
            }
            "assignment_expression" if !skip_domain => {
                if let (Some(left), Some(right)) = (n.child_by_field_name("left"), n.child_by_field_name("right"))
                    && right.kind() == "string"
                    && let Some(vs) = unquote_str(text(right, src))
                    && is_short_domain_literal(&vs)
                {
                    let field = match left.kind() {
                        "member_expression" => left.child_by_field_name("property").map(|p| text(p, src).to_owned()),
                        "subscript_expression" => left
                            .child_by_field_name("index")
                            .and_then(|s| unquote_str(text(s, src))),
                        _ => None,
                    };
                    if let Some(f) = field
                        && is_domain_field(&f)
                    {
                        domain_lits.insert(format!("{}={vs}", f.to_ascii_lowercase()));
                    }
                }
            }
            _ => {}
        }

        let mut cur = n.walk();
        for ch in n.named_children(&mut cur) {
            walk(
                ch,
                src,
                skip_domain,
                local_objs,
                obj_sets,
                all_closed_obj,
                has_value_return,
                has_null_return,
                throws,
                domain_lits,
            );
        }
    }

    let mut cur = body.walk();
    for ch in body.named_children(&mut cur) {
        walk(
            ch,
            src,
            skip_domain,
            &local_objs,
            &mut obj_sets,
            &mut all_closed_obj,
            &mut has_value_return,
            &mut has_null_return,
            &mut throws,
            &mut domain_lits,
        );
    }

    let return_keys = if all_closed_obj && !obj_sets.is_empty() {
        let mut inter = obj_sets[0].clone();
        for s in &obj_sets[1..] {
            inter.retain(|k| s.contains(k));
        }
        (!inter.is_empty()).then(|| inter.into_iter().collect())
    } else {
        None
    };

    let prof = BehaviorProfile {
        return_keys,
        returns_null: has_null_return && has_value_return,
        throws: throws.into_iter().collect(),
        domain_literals: domain_lits.into_iter().collect(),
    };
    (!prof.is_empty()).then_some(prof)
}

pub fn extract_ts_caller_ctx(fn_node: Node, src: &[u8]) -> CallerContext {
    let mut null_guarded = false;
    let mut try_guarded = false;
    let mut keys = BTreeSet::new();

    fn walk(
        n: Node,
        src: &[u8],
        is_root: bool,
        null_guarded: &mut bool,
        try_guarded: &mut bool,
        keys: &mut BTreeSet<String>,
    ) {
        if !is_root
            && matches!(
                n.kind(),
                "function_declaration" | "method_definition" | "class_declaration"
            )
        {
            return;
        }
        match n.kind() {
            "try_statement" => *try_guarded = true,
            "optional_chain" => *null_guarded = true,
            "binary_expression" => {
                let raw = text(n, src);
                if raw.contains("??") || raw.contains("null") || raw.contains("undefined") {
                    *null_guarded = true;
                }
            }
            "if_statement" => {
                if let Some(cond) = n.child_by_field_name("condition") {
                    let ct = text(cond, src);
                    if ct.contains("null") || ct.contains("undefined") || ct.trim_start_matches('(').starts_with('!') {
                        *null_guarded = true;
                    }
                }
            }
            "member_expression" => {
                if let Some(p) = n.child_by_field_name("property") {
                    let name = text(p, src).trim();
                    if !name.is_empty() {
                        keys.insert(name.to_owned());
                    }
                }
            }
            "subscript_expression" => {
                if let Some(idx) = n.child_by_field_name("index")
                    && let Some(s) = unquote_str(text(idx, src))
                {
                    keys.insert(s);
                }
            }
            "string" => {
                if let Some(s) = unquote_str(text(n, src))
                    && (1..=32).contains(&s.len())
                {
                    keys.insert(s);
                }
            }
            _ => {}
        }
        let mut cur = n.walk();
        for ch in n.named_children(&mut cur) {
            walk(ch, src, false, null_guarded, try_guarded, keys);
        }
    }

    walk(fn_node, src, true, &mut null_guarded, &mut try_guarded, &mut keys);
    CallerContext {
        null_guarded,
        try_guarded,
        accessed_keys: keys.into_iter().collect(),
    }
}

//! # seamlock-lang
//!
//! Language front-ends that turn source files into Seamlock symbols (with
//! contract and body digests), import bindings and resolved references.
//! Supported: Python ([`python`]), TypeScript/JavaScript ([`typescript`]),
//! Rust ([`rust_lang`]), Go ([`go_lang`]), C/C++ ([`cpp_lang`]), schema/API
//! contracts ([`schema`]: SQL, Prisma, Protobuf, OpenAPI), and cross-language
//! HTTP routes ([`routes`]); [`index_file`] picks the front-end by file extension.

pub mod cpp_lang;
pub mod go_lang;
pub mod python;
pub mod routes;
pub mod rust_lang;
pub mod schema;
pub mod typescript;

use seamlock_core::{CallArgs, Symbol, SymbolId, SymbolKind, UseSite};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

#[derive(Debug, thiserror::Error)]
pub enum LangError {
    #[error("cannot load grammar: {0}")]
    Grammar(String),
    #[error("cannot parse {0}")]
    Parse(String),
}

/// `local` name bound in a file to a dotted `target` (module or module attribute).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportBinding {
    pub local: String,
    pub target: String,
    pub line: u32,
}

/// An unresolved reference: a name or attribute chain used inside `from`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawRef {
    pub from: SymbolId,
    pub chain: Vec<String>,
    pub line: u32,
    pub text: String,
    pub is_call: bool,
    /// Argument shape for calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<CallArgs>,
}

/// Everything Seamlock knows about one source file.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FileIndex {
    pub path: String,
    pub module: String,
    pub symbols: Vec<Symbol>,
    pub imports: Vec<ImportBinding>,
    /// Names this module re-exports (`local` = exported name, `*` for
    /// `export * from`; `target` = dotted symbol or module). TypeScript only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exports: Vec<ImportBinding>,
    pub refs: Vec<RawRef>,
    /// The parser recovered from syntax errors (results may be partial).
    pub has_errors: bool,
}

/// True if some front-end handles this path (by extension).
pub fn is_supported_path(path: &str) -> bool {
    python::is_python_path(path)
        || typescript::is_typescript_path(path)
        || rust_lang::is_rust_path(path)
        || go_lang::is_go_path(path)
        || cpp_lang::is_cpp_path(path)
        || schema::is_schema_path(path)
}

/// True if `path` follows standard test-file naming conventions across
/// Python, TypeScript/JavaScript, Rust, Go, or C/C++.
pub fn is_test_path(path: &str) -> bool {
    let p = path.trim_start_matches("./");
    let parts: Vec<&str> = p.split('/').filter(|s| !s.is_empty()).collect();
    let Some(&file) = parts.last() else {
        return false;
    };
    if parts[..parts.len() - 1]
        .iter()
        .any(|&d| matches!(d, "tests" | "test" | "__tests__" | "spec" | "specs"))
    {
        return true;
    }
    file.starts_with("test_")
        || file.ends_with("_test.py")
        || file.ends_with("_test.go")
        || file.ends_with("_test.rs")
        || file.ends_with("_test.cpp")
        || file.ends_with("_test.cc")
        || file.contains(".test.")
        || file.contains(".spec.")
}

/// Index a file if its language is supported.
pub fn index_file(path: &str, source: &str) -> Option<Result<FileIndex, LangError>> {
    let mut res = if python::is_python_path(path) {
        Some(python::index_file(path, source))
    } else if typescript::is_typescript_path(path) {
        Some(typescript::index_file(path, source))
    } else if rust_lang::is_rust_path(path) {
        Some(rust_lang::index_file(path, source))
    } else if go_lang::is_go_path(path) {
        Some(go_lang::index_file(path, source))
    } else if cpp_lang::is_cpp_path(path) {
        Some(cpp_lang::index_file(path, source))
    } else if schema::is_schema_path(path) {
        Some(schema::index_file(path, source))
    } else {
        None
    };
    if let Some(Ok(ref mut fi)) = res {
        routes::enrich_http_contracts(fi, source);
    }
    res
}

/// A repository-wide index used to resolve references to symbols.
#[derive(Clone, Debug, Default)]
pub struct RepoIndex {
    files: BTreeMap<String, FileIndex>,
    by_id: HashMap<SymbolId, (String, usize)>,
    /// Secondary entries when multiple files define the same `SymbolId`
    /// (e.g., C++ header/source pairs or duplicate definitions).
    by_id_dups: HashMap<SymbolId, Vec<(String, usize)>>,
    callables_by_name: HashMap<String, Vec<SymbolId>>,
    /// Module name -> its re-exports (exported name or `*`, target).
    reexports: HashMap<String, Vec<(String, String)>>,
    /// Distinct Go package module names present in the repository.
    go_modules: BTreeSet<String>,
    /// Reference counts backing `go_modules` for O(1) incremental updates.
    go_module_counts: HashMap<String, usize>,
}

impl RepoIndex {
    pub fn new(files: impl IntoIterator<Item = FileIndex>) -> Self {
        let mut idx = RepoIndex::default();
        for f in files {
            idx.upsert(f);
        }
        idx
    }

    /// Replace (or add) a file and incrementally update lookup tables in
    /// `O(symbols_in_file)` instead of rebuilding the entire repository index.
    pub fn upsert(&mut self, file: FileIndex) {
        let path = file.path.clone();
        if let Some(old) = self.files.remove(&path) {
            self.unindex_file_entries(&path, &old);
        }
        self.index_file_entries(&path, &file);
        self.files.insert(path, file);
    }

    /// Remove a file and incrementally drop its entries from lookup tables.
    pub fn remove(&mut self, path: &str) {
        if let Some(old) = self.files.remove(path) {
            self.unindex_file_entries(path, &old);
        }
    }

    /// Apply a batch of file deletions and additions/modifications incrementally.
    pub fn apply_updates(&mut self, removed: &[String], upserted: impl IntoIterator<Item = FileIndex>) {
        for p in removed {
            self.remove(p);
        }
        for f in upserted {
            self.upsert(f);
        }
    }

    fn insert_by_id(&mut self, id: SymbolId, path: &str, idx: usize) {
        match self.by_id.get_mut(&id) {
            None => {
                self.by_id.insert(id, (path.to_owned(), idx));
            }
            Some(cur) if cur.0 == path => {
                cur.1 = idx;
            }
            Some(cur) => {
                // Match deterministic BTreeMap path order: the lexicographically
                // greater path wins `by_id`, and the other is retained in `by_id_dups`.
                if path > cur.0.as_str() {
                    let old = std::mem::replace(cur, (path.to_owned(), idx));
                    let dups = self.by_id_dups.entry(id).or_default();
                    if let Some(existing) = dups.iter_mut().find(|(p, _)| *p == old.0) {
                        existing.1 = old.1;
                    } else {
                        dups.push(old);
                    }
                } else {
                    let dups = self.by_id_dups.entry(id).or_default();
                    if let Some(existing) = dups.iter_mut().find(|(p, _)| p == path) {
                        existing.1 = idx;
                    } else {
                        dups.push((path.to_owned(), idx));
                    }
                }
            }
        }
    }

    fn remove_by_id(&mut self, id: &SymbolId, path: &str) {
        if let Some(dups) = self.by_id_dups.get_mut(id) {
            dups.retain(|(p, _)| p != path);
            if dups.is_empty() {
                self.by_id_dups.remove(id);
            }
        }
        let mut promoted = None;
        if self.by_id.get(id).is_some_and(|(p, _)| p == path) {
            self.by_id.remove(id);
            if let Some(dups) = self.by_id_dups.get_mut(id) {
                if let Some((best_pos, _)) = dups.iter().enumerate().max_by(|(_, a), (_, b)| a.0.cmp(&b.0)) {
                    promoted = Some(dups.swap_remove(best_pos));
                }
                if dups.is_empty() {
                    self.by_id_dups.remove(id);
                }
            }
        }
        if let Some(entry) = promoted {
            self.by_id.insert(id.clone(), entry);
        }
    }

    fn index_file_entries(&mut self, path: &str, f: &FileIndex) {
        if go_lang::is_go_path(path) && !f.module.is_empty() {
            *self.go_module_counts.entry(f.module.clone()).or_insert(0) += 1;
            self.go_modules.insert(f.module.clone());
        }
        for e in &f.exports {
            self.reexports
                .entry(f.module.clone())
                .or_default()
                .push((e.local.clone(), e.target.clone()));
        }
        for (i, s) in f.symbols.iter().enumerate() {
            self.insert_by_id(s.id.clone(), path, i);
            if matches!(s.kind, SymbolKind::Method | SymbolKind::Function) {
                self.callables_by_name
                    .entry(s.id.name().to_owned())
                    .or_default()
                    .push(s.id.clone());
            }
        }
    }

    fn unindex_file_entries(&mut self, path: &str, f: &FileIndex) {
        if go_lang::is_go_path(path)
            && !f.module.is_empty()
            && let Some(cnt) = self.go_module_counts.get_mut(&f.module)
        {
            *cnt = cnt.saturating_sub(1);
            if *cnt == 0 {
                self.go_module_counts.remove(&f.module);
                self.go_modules.remove(&f.module);
            }
        }
        if !f.exports.is_empty()
            && let Some(list) = self.reexports.get_mut(&f.module)
        {
            for e in &f.exports {
                if let Some(pos) = list.iter().position(|(l, t)| l == &e.local && t == &e.target) {
                    list.swap_remove(pos);
                }
            }
            if list.is_empty() {
                self.reexports.remove(&f.module);
            }
        }
        for s in &f.symbols {
            self.remove_by_id(&s.id, path);
            if matches!(s.kind, SymbolKind::Method | SymbolKind::Function) {
                let name = s.id.name();
                if let Some(list) = self.callables_by_name.get_mut(name) {
                    if let Some(pos) = list.iter().position(|id| id == &s.id) {
                        list.swap_remove(pos);
                    }
                    if list.is_empty() {
                        self.callables_by_name.remove(name);
                    }
                }
            }
        }
    }

    fn resolve_go_import(&self, target: &str) -> Option<String> {
        let imp = target.strip_prefix("go:")?;
        self.go_modules
            .iter()
            .filter(|m| imp == m.as_str() || imp.ends_with(&format!(".{m}")))
            .max_by_key(|m| m.len())
            .cloned()
    }

    pub fn files(&self) -> impl Iterator<Item = &FileIndex> {
        self.files.values()
    }

    pub fn file(&self, path: &str) -> Option<&FileIndex> {
        self.files.get(path)
    }

    pub fn symbol(&self, id: &SymbolId) -> Option<&Symbol> {
        self.by_id.get(id).map(|(p, i)| &self.files[p].symbols[*i])
    }

    pub fn symbols(&self) -> impl Iterator<Item = &Symbol> {
        self.files.values().flat_map(|f| f.symbols.iter())
    }

    /// Symbols whose definitions overlap the given 1-based line range of a file
    /// (used to map `Read(file, offset, limit)` tool calls to symbol reads).
    pub fn symbols_in_lines(&self, path: &str, start: u32, end: u32) -> Vec<SymbolId> {
        self.files
            .get(path)
            .map(|f| {
                f.symbols
                    .iter()
                    .filter(|s| s.span.overlaps(start, end))
                    .map(|s| s.id.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Resolve a raw reference made in `file` to a known symbol.
    ///
    /// Strategy (sound-ish over-approximation, see docs/design.md):
    /// 1. `self.x` / `cls.x` (`this.x` in TypeScript) inside a method -> member
    ///    of the enclosing class;
    /// 2. names bound by imports (incl. `import a.b` chains and `*` imports);
    /// 3. module-level names of the same module;
    /// 4. for attribute *calls* on unknown receivers, a method/function with
    ///    that name if it is unique in the repository (in TypeScript, not for
    ///    names of built-in methods such as `map` or `get`).
    ///
    /// Lookups follow TypeScript re-exports (`export ... from`, barrels).
    pub fn resolve(&self, file: &FileIndex, r: &RawRef) -> Option<SymbolId> {
        let head = r.chain.first()?;
        let rest = &r.chain[1..];

        // Direct cross-language HTTP route reference (`http.<METHOD>.<path>`).
        if rest.is_empty() && head.starts_with("http.") {
            let sym = SymbolId::new(head);
            if self.by_id.contains_key(&sym) {
                return Some(sym);
            }
        }

        let is_py = python::is_python_path(&file.path);
        let is_ts = typescript::is_typescript_path(&file.path);
        let is_rs = rust_lang::is_rust_path(&file.path);
        let is_go = go_lang::is_go_path(&file.path);
        let is_cpp = cpp_lang::is_cpp_path(&file.path);
        let is_receiver = if is_ts || is_cpp {
            head == "this"
        } else if is_rs {
            head == "self" || head == "Self"
        } else {
            head == "self" || head == "cls"
        };
        if is_receiver
            && !rest.is_empty()
            && let Some(class) = self.enclosing_class(&r.from)
        {
            // `self.x.y`: check the enclosing class first, then inherited base
            // classes (MRO BFS up to depth 4). Reading an instance attribute
            // is not a use of the class (its constructor contract).
            if let Some(found) = self.longest_prefix(class.as_str(), rest).filter(|s| s != &class) {
                return Some(found);
            }
            return self.resolve_inherited_member(&class, rest);
        }

        // Later bindings shadow earlier ones.
        if let Some(b) = file.imports.iter().rev().find(|b| &b.local == head) {
            let target = self.resolve_go_import(&b.target);
            let eff = target.as_deref().unwrap_or(&b.target);
            if let Some(s) = self.longest_prefix(eff, rest) {
                return Some(s);
            }
            // Support tsconfig `@/* -> ./src/*` layout when `eff` has no `src.` prefix.
            if is_ts
                && !eff.starts_with(typescript::EXTERNAL_PREFIX)
                && !eff.starts_with("src.")
                && let Some(s) = self.longest_prefix(&format!("src.{eff}"), rest)
            {
                return Some(s);
            }
        }

        if let Some(s) = self.longest_prefix(&format!("{}.{}", file.module, head), rest)
            && !file.module.is_empty()
        {
            return Some(s);
        }
        if file.module.is_empty()
            && let Some(s) = self.longest_prefix(head, rest)
        {
            return Some(s);
        }

        for b in file.imports.iter().filter(|b| b.local == "*") {
            let target = self.resolve_go_import(&b.target);
            let eff = target.as_deref().unwrap_or(&b.target);
            if let Some(s) = self.longest_prefix(&format!("{eff}.{head}"), rest) {
                return Some(s);
            }
        }

        // A receiver bound by an import that did not resolve above is a
        // module outside the repository (`import re; re.match(...)`): never
        // guess a repository method for it.
        if file.imports.iter().any(|b| &b.local == head) {
            return None;
        }
        if r.is_call && !rest.is_empty() {
            let name = r.chain.last()?;
            if (is_py && python::is_builtin_method(name))
                || (is_ts && typescript::is_builtin_method(name))
                || (is_rs && rust_lang::is_builtin_method(name))
                || (is_go && go_lang::is_builtin_method(name))
            {
                return None;
            }
            if let Some(c) = self.callables_by_name.get(name)
                && c.len() == 1
            {
                return Some(c[0].clone());
            }
        }
        None
    }

    /// Resolved uses made from the given symbols (and, optionally, from the
    /// module-level code of the given files).
    pub fn uses_from(
        &self,
        from: &BTreeSet<SymbolId>,
        module_level_files: &BTreeSet<String>,
    ) -> BTreeMap<SymbolId, Vec<UseSite>> {
        let mut out: BTreeMap<SymbolId, Vec<UseSite>> = BTreeMap::new();
        for f in self.files.values() {
            let module_level = module_level_files.contains(&f.path);
            for r in &f.refs {
                let is_module_ref = r.from.as_str() == f.module;
                if !(from.contains(&r.from) || (module_level && is_module_ref)) {
                    continue;
                }
                let Some(target) = self.resolve(f, r) else { continue };
                if target == r.from {
                    continue;
                }
                // A call is a call *of* the symbol only when the symbol covers the whole chain: `read.push(x)`
                // resolves to an imported `read` (the longest known prefix) but calls `push`, so its arguments
                // say nothing about `read`'s signature. It stays a use of `read`, without a call shape.
                let whole = match r.chain.get(1..) {
                    None | Some([]) => true,
                    Some(rest) => {
                        let tail = rest.join(".");
                        target.as_str() == tail || target.as_str().ends_with(&format!(".{tail}"))
                    }
                };
                let site = UseSite {
                    path: f.path.clone(),
                    line: r.line,
                    from: r.from.clone(),
                    text: r.text.clone(),
                    call: if whole { r.args.clone() } else { None },
                };
                let v = out.entry(target).or_default();
                if !v.contains(&site) {
                    v.push(site);
                }
            }
        }
        for v in out.values_mut() {
            v.sort();
        }
        out
    }

    fn enclosing_class(&self, from: &SymbolId) -> Option<SymbolId> {
        let mut cur = from.parent().map(SymbolId::new);
        while let Some(c) = cur {
            if self.symbol(&c).is_some_and(|s| s.kind == SymbolKind::Class) {
                return Some(c);
            }
            cur = c.parent().map(SymbolId::new);
        }
        if self.symbol(from).is_some_and(|s| s.kind == SymbolKind::Method) {
            return from.parent().map(SymbolId::new);
        }
        None
    }

    /// Resolve a member access `self.<rest>` / `this.<rest>` through inherited
    /// base classes (BFS up to depth 4, cycle-safe).
    fn resolve_inherited_member(&self, class: &SymbolId, rest: &[String]) -> Option<SymbolId> {
        let mut seen: BTreeSet<SymbolId> = BTreeSet::from([class.clone()]);
        let mut queue: VecDeque<(SymbolId, usize)> = VecDeque::from([(class.clone(), 0)]);
        while let Some((cur, depth)) = queue.pop_front() {
            if depth >= 4 {
                continue;
            }
            for base in self.direct_bases(&cur) {
                if !seen.insert(base.clone()) {
                    continue;
                }
                if let Some(found) = self.longest_prefix(base.as_str(), rest).filter(|s| s != &base) {
                    return Some(found);
                }
                queue.push_back((base, depth + 1));
            }
        }
        None
    }

    /// Direct resolved base-class symbol IDs of `class`.
    fn direct_bases(&self, class: &SymbolId) -> Vec<SymbolId> {
        let Some(sym) = self.symbol(class) else {
            return Vec::new();
        };
        let Some(file) = self.file(&sym.path) else {
            return Vec::new();
        };
        let mut raw_bases: Vec<String> = sym
            .contract
            .signature
            .as_ref()
            .map(|s| s.bases.clone())
            .unwrap_or_default();
        if raw_bases.is_empty() {
            // Fallback for classes without a constructor signature (e.g. Python subclasses
            // that inherit `__init__` without defining one): parse base list from display.
            let header = sym.contract.display.split(':').next().unwrap_or("");
            if let Some(open) = header.find('(')
                && let Some(close) = header.rfind(')')
                && close > open + 1
            {
                raw_bases.extend(header[open + 1..close].split(',').map(|s| s.trim().to_owned()));
            } else if let Some((_, rhs)) = header.split_once(" extends ") {
                let rhs = rhs.split(" implements ").next().unwrap_or(rhs);
                raw_bases.extend(rhs.split(',').map(|s| s.trim().to_owned()));
            }
        }

        let mut out = Vec::new();
        for raw in raw_bases {
            // Strip generic arguments (`Generic[T]`, `Base<T>`) and whitespace around dots.
            let stripped = raw.split(['[', '<']).next().unwrap_or(&raw).replace(' ', "");
            let parts: Vec<String> = stripped
                .split('.')
                .filter(|p| !p.is_empty())
                .map(str::to_owned)
                .collect();
            let Some((head, tail)) = parts.split_first() else {
                continue;
            };
            let resolved = file
                .imports
                .iter()
                .rev()
                .find(|b| &b.local == head)
                .and_then(|b| self.longest_prefix(&b.target, tail))
                .or_else(|| {
                    (!file.module.is_empty())
                        .then(|| self.longest_prefix(&format!("{}.{head}", file.module), tail))
                        .flatten()
                })
                .or_else(|| {
                    file.module
                        .is_empty()
                        .then(|| self.longest_prefix(head, tail))
                        .flatten()
                })
                .or_else(|| {
                    file.imports
                        .iter()
                        .rev()
                        .filter(|b| b.local == "*")
                        .find_map(|b| self.longest_prefix(&format!("{}.{head}", b.target), tail))
                });
            if let Some(id) = resolved
                && self.symbol(&id).is_some_and(|s| s.kind == SymbolKind::Class)
                && !out.contains(&id)
            {
                out.push(id);
            }
        }
        out
    }

    /// Test files transitively affected by `changed_symbols` or `changed_files`
    /// (`AffectedTests(G, W)` in the Seamlock verification loop).
    pub fn affected_tests(
        &self,
        changed_symbols: &BTreeSet<SymbolId>,
        changed_files: &BTreeSet<String>,
    ) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for f in changed_files {
            if is_test_path(f) {
                out.insert(f.clone());
            }
        }

        // Build reverse reference graph: target -> Vec<(caller_symbol, caller_path)>.
        let mut rev: HashMap<SymbolId, Vec<(SymbolId, String)>> = HashMap::new();
        for f in self.files.values() {
            for r in &f.refs {
                let Some(target) = self.resolve(f, r) else {
                    continue;
                };
                if target != r.from {
                    rev.entry(target).or_default().push((r.from.clone(), f.path.clone()));
                }
            }
        }

        let mut visited: BTreeSet<SymbolId> = BTreeSet::new();
        let mut queue: VecDeque<(SymbolId, usize)> = VecDeque::new();
        for s in changed_symbols {
            if visited.insert(s.clone()) {
                queue.push_back((s.clone(), 0));
            }
        }
        // If a file changed at module level without symbol edits, seed with its symbols.
        for path in changed_files {
            if let Some(f) = self.files.get(path) {
                for s in &f.symbols {
                    if visited.insert(s.id.clone()) {
                        queue.push_back((s.id.clone(), 0));
                    }
                }
            }
        }

        while let Some((sym, depth)) = queue.pop_front() {
            if let Some(callers) = rev.get(&sym) {
                for (caller, caller_path) in callers {
                    if is_test_path(caller_path) || caller.as_str().contains(".tests.") {
                        out.insert(caller_path.clone());
                    }
                    if depth < 4 && visited.insert(caller.clone()) {
                        queue.push_back((caller.clone(), depth + 1));
                    }
                }
            }
        }

        // Stem-based fallback (`src/cmark/inlines.py` -> `tests/test_inlines.py`).
        let stems: BTreeSet<String> = changed_files
            .iter()
            .filter_map(|p| p.rsplit('/').next())
            .map(|f| {
                f.split('.')
                    .next()
                    .unwrap_or(f)
                    .trim_start_matches("test_")
                    .trim_end_matches("_test")
                    .to_lowercase()
            })
            .filter(|s| !s.is_empty() && !matches!(s.as_str(), "init" | "__init__" | "index" | "mod" | "lib" | "main"))
            .collect();
        if !stems.is_empty() {
            for p in self.files.keys() {
                if is_test_path(p) {
                    let fname = p.rsplit('/').next().unwrap_or(p).to_lowercase();
                    if stems.iter().any(|st| fname.contains(st)) {
                        out.insert(p.clone());
                    }
                }
            }
        }

        out
    }

    /// Longest known symbol among `base`, `base.rest[0]`, `base.rest[0].rest[1]`, ...
    fn longest_prefix(&self, base: &str, rest: &[String]) -> Option<SymbolId> {
        let mut candidates = vec![base.to_owned()];
        let mut cur = base.to_owned();
        for part in rest {
            cur.push('.');
            cur.push_str(part);
            candidates.push(cur.clone());
        }
        let direct = candidates
            .into_iter()
            .rev()
            .map(SymbolId::new)
            .find(|c| self.by_id.contains_key(c));
        if direct.is_some() || self.reexports.is_empty() {
            return direct;
        }
        let mut visited = HashSet::new();
        self.via_reexports(base, rest, 0, &mut visited)
    }

    /// Follow re-exports: `m.x.rest` where module `m` re-exports `x` (or `*`)
    /// from a target. A visited set + node budget eliminates exponential blowup
    /// on cyclic or diamond wildcard (`pub use *` / `export *`) barrel graphs.
    fn via_reexports(
        &self,
        base: &str,
        rest: &[String],
        depth: usize,
        visited: &mut HashSet<String>,
    ) -> Option<SymbolId> {
        if depth > 8 || visited.len() >= 128 {
            return None;
        }
        let mut key = base.to_owned();
        for r in rest {
            key.push('.');
            key.push_str(r);
        }
        if !visited.insert(key) {
            return None;
        }
        let mut segs: Vec<String> = base.split('.').filter(|s| !s.is_empty()).map(str::to_owned).collect();
        segs.extend(rest.iter().cloned());
        for i in (0..segs.len()).rev() {
            let Some(exports) = self.reexports.get(&segs[..i].join(".")) else {
                continue;
            };
            let name = &segs[i];
            let tail = &segs[i + 1..];
            for (exported, target) in exports {
                let next_base = if exported == name {
                    target.clone()
                } else if exported == "*" {
                    format!("{target}.{name}")
                } else {
                    continue;
                };
                let found = self
                    .lookup(&next_base, tail)
                    .or_else(|| self.via_reexports(&next_base, tail, depth + 1, visited));
                if found.is_some() {
                    return found;
                }
            }
        }
        None
    }

    /// Longest known symbol among `base`, `base.rest[0]`, ... (no re-exports).
    fn lookup(&self, base: &str, rest: &[String]) -> Option<SymbolId> {
        let mut cur = base.to_owned();
        let mut best = self
            .by_id
            .contains_key(&SymbolId::new(cur.clone()))
            .then(|| SymbolId::new(cur.clone()));
        for part in rest {
            cur.push('.');
            cur.push_str(part);
            let id = SymbolId::new(cur.clone());
            if self.by_id.contains_key(&id) {
                best = Some(id);
            }
        }
        best
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idx(files: &[(&str, &str)]) -> RepoIndex {
        RepoIndex::new(files.iter().map(|(p, s)| python::index_file(p, s).unwrap()))
    }

    /// Every call site of `target` in the uses of `from`, as (text, has a call shape).
    fn call_sites(files: &[(&str, &str)], from: &[&str], target: &str) -> Vec<(String, bool)> {
        let r = RepoIndex::new(files.iter().map(|(p, s)| crate::index_file(p, s).unwrap().unwrap()));
        let from: BTreeSet<SymbolId> = from.iter().map(|f| SymbolId::new(*f)).collect();
        let uses = r.uses_from(&from, &BTreeSet::new());
        let mut out: Vec<(String, bool)> = uses
            .get(&SymbolId::new(target))
            .into_iter()
            .flatten()
            .map(|u| (u.text.clone(), u.call.is_some()))
            .collect();
        out.sort();
        out
    }

    #[test]
    fn python_a_method_called_on_a_shadowing_name_is_not_a_call_of_the_import() {
        // A local list named like the imported function.
        let py = call_sites(
            &[
                ("notify/email.py", "def send(to, body, user_id):\n    pass\n"),
                (
                    "jobs.py",
                    "from notify.email import send\n\ndef run(x):\n    send = []\n    send.append(x)\n    send.extend([x, x])\n",
                ),
            ],
            &["jobs.run"],
            "notify.email.send",
        );
        assert!(!py.is_empty() && py.iter().all(|(_, call)| !call), "{py:?}");
    }

    #[test]
    fn typescript_a_method_called_on_a_shadowing_name_is_not_a_call_of_the_import() {
        // Another name and other methods: a local map named like an imported function.
        let ts = call_sites(
            &[
                (
                    "lib/cache.ts",
                    "export function lookup(key: string, fallback: string): string { return key; }\n",
                ),
                (
                    "lib/use.ts",
                    "import { lookup } from './cache';\nexport function f(k: string) {\n  const lookup = new Map<string, string>();\n  lookup.set(k, 'v');\n  lookup.get(k);\n}\n",
                ),
            ],
            &["lib.use.f"],
            "lib.cache.lookup",
        );
        assert!(!ts.is_empty() && ts.iter().all(|(_, call)| !call), "{ts:?}");
    }

    #[test]
    fn rust_a_method_called_on_a_shadowing_name_is_not_a_call_of_the_import() {
        // A local Vec named like an imported function.
        let rs = call_sites(
            &[
                (
                    "src/notify/email.rs",
                    "pub fn send(to: &str, body: &str) -> bool { true }\n",
                ),
                (
                    "src/jobs.rs",
                    "use crate::notify::email::send;\npub fn run(x: &str) {\n    let mut send: Vec<&str> = Vec::new();\n    send.push(x);\n}\n",
                ),
            ],
            &["jobs.run"],
            "notify.email.send",
        );
        assert!(!rs.is_empty() && rs.iter().all(|(_, call)| !call), "{rs:?}");
    }

    #[test]
    fn real_calls_through_modules_namespaces_and_classes_are_still_checked() {
        // Python: a call through the module, and a direct call.
        let py = call_sites(
            &[
                ("notify/__init__.py", ""),
                ("notify/email.py", "def send(to, body):\n    pass\n"),
                (
                    "a.py",
                    "import notify.email\nfrom notify.email import send\n\ndef go():\n    notify.email.send('a', 'b')\n    send('c', 'd')\n",
                ),
            ],
            &["a.go"],
            "notify.email.send",
        );
        assert_eq!(py.len(), 2, "{py:?}");
        assert!(py.iter().all(|(_, call)| *call), "{py:?}");
        // TypeScript: a namespace import and a static method.
        let ts = call_sites(
            &[
                (
                    "lib/m.ts",
                    "export function send(to: string, body: string) {}\nexport class Box {\n  static open(id: string) {}\n}\n",
                ),
                (
                    "lib/u.ts",
                    "import * as m from './m';\nimport { Box } from './m';\nexport function go() {\n  m.send('a', 'b');\n  Box.open('x');\n}\n",
                ),
            ],
            &["lib.u.go"],
            "lib.m.send",
        );
        assert!(ts.len() == 1 && ts[0].1, "{ts:?}");
        let open = call_sites(
            &[
                ("lib/m.ts", "export class Box {\n  static open(id: string) {}\n}\n"),
                (
                    "lib/u.ts",
                    "import { Box } from './m';\nexport function go() {\n  Box.open('x');\n}\n",
                ),
            ],
            &["lib.u.go"],
            "lib.m.Box.open",
        );
        assert!(open.len() == 1 && open[0].1, "{open:?}");
    }

    #[test]
    fn resolves_cross_file_calls() {
        let r = idx(&[
            ("notify/__init__.py", ""),
            ("notify/email.py", "def send_email(to, body):\n    pass\n"),
            (
                "auth/reset.py",
                "from notify.email import send_email\n\ndef request_reset(user):\n    send_email(user.email, 'x')\n",
            ),
            (
                "app.py",
                "import notify.email\n\ndef main():\n    notify.email.send_email('a', 'b')\n",
            ),
        ]);
        let from: BTreeSet<SymbolId> = ["auth.reset.request_reset".into(), "app.main".into()].into();
        let uses = r.uses_from(&from, &BTreeSet::new());
        let sites = &uses[&SymbolId::new("notify.email.send_email")];
        assert_eq!(sites.len(), 2);
        assert!(sites.iter().any(|s| s.path == "auth/reset.py" && s.line == 4));
        assert!(sites.iter().any(|s| s.path == "app.py"));
    }

    #[test]
    fn resolves_self_methods_and_unique_method_names() {
        let r = idx(&[
            (
                "shop/cart.py",
                "class Cart:\n    def add(self, x):\n        self.check(x)\n    def check(self, x):\n        pass\n",
            ),
            ("shop/api.py", "def handler(cart):\n    cart.add(1)\n"),
        ]);
        let from: BTreeSet<SymbolId> = ["shop.cart.Cart.add".into(), "shop.api.handler".into()].into();
        let uses = r.uses_from(&from, &BTreeSet::new());
        assert!(uses.contains_key(&SymbolId::new("shop.cart.Cart.check")));
        assert!(uses.contains_key(&SymbolId::new("shop.cart.Cart.add")));
    }

    #[test]
    fn calls_on_external_modules_are_not_unique_name_matches() {
        let ix = idx(&[
            (
                "p/parser.py",
                "class InlineParser:\n    def match(self, s):\n        return s\n",
            ),
            (
                "p/blocks.py",
                "import re\n\ndef f(start, s):\n    return re.match(start, s)\n\ndef g(p, s):\n    return p.match(s)\n",
            ),
        ]);
        let from: BTreeSet<SymbolId> = [SymbolId::new("p.blocks.f"), SymbolId::new("p.blocks.g")].into();
        let uses = ix.uses_from(&from, &BTreeSet::new());
        let sites = &uses[&SymbolId::new("p.parser.InlineParser.match")];
        // Only `p.match(s)` (unknown receiver) is a candidate, not `re.match`.
        assert_eq!(sites.len(), 1, "{sites:?}");
        assert!(sites[0].text.contains("p.match"));
    }

    #[test]
    fn instance_attributes_are_not_uses_of_the_class() {
        let r = idx(&[(
            "m.py",
            "class L:\n    def __init__(self, p):\n        self.p = p\n    def f(self):\n        return self.p\n",
        )]);
        let uses = r.uses_from(&["m.L.f".into()].into(), &BTreeSet::new());
        assert!(!uses.contains_key(&SymbolId::new("m.L")), "{uses:?}");
    }

    #[test]
    fn module_level_imports_count_as_uses() {
        let r = idx(&[
            ("notify/email.py", "def send_email(to, body):\n    pass\n"),
            ("auth/reset.py", "from notify.email import send_email\n"),
        ]);
        let uses = r.uses_from(&BTreeSet::new(), &["auth/reset.py".to_string()].into());
        assert!(uses.contains_key(&SymbolId::new("notify.email.send_email")));
    }

    #[test]
    fn maps_line_ranges_to_symbols() {
        let r = idx(&[("m.py", "def a():\n    pass\n\ndef b():\n    pass\n")]);
        assert_eq!(r.symbols_in_lines("m.py", 4, 5), vec![SymbolId::new("m.b")]);
        assert_eq!(r.symbols_in_lines("m.py", 1, 5).len(), 2);
    }

    #[test]
    fn resolves_rust_cross_file_calls_and_methods() {
        let files = [
            (
                "src/notify/email.rs",
                "pub struct Mailer { pub host: String }\nimpl Mailer {\n    pub fn send(&self, to: &str, body: &str) -> bool { self.validate(to) && !body.is_empty() }\n    fn validate(&self, to: &str) -> bool { !to.is_empty() }\n}\npub fn send_email(to: &str, body: &str) -> bool { !to.is_empty() && !body.is_empty() }\n",
            ),
            (
                "src/auth/reset.rs",
                "use crate::notify::email::{Mailer, send_email};\npub fn reset_pw(addr: &str) -> bool {\n    let m = Mailer { host: \"smtp\".into() };\n    m.send(addr, \"tok\") && send_email(addr, \"tok\")\n}\n",
            ),
        ];
        let r = RepoIndex::new(files.iter().map(|(p, s)| crate::index_file(p, s).unwrap().unwrap()));
        let from: BTreeSet<SymbolId> = [
            SymbolId::new("auth.reset.reset_pw"),
            SymbolId::new("notify.email.Mailer.send"),
        ]
        .into();
        let uses = r.uses_from(&from, &BTreeSet::new());
        assert!(uses.contains_key(&SymbolId::new("notify.email.send_email")), "{uses:?}");
        assert!(uses.contains_key(&SymbolId::new("notify.email.Mailer")), "{uses:?}");
        assert!(
            uses.contains_key(&SymbolId::new("notify.email.Mailer.send")),
            "{uses:?}"
        );
        assert!(
            uses.contains_key(&SymbolId::new("notify.email.Mailer.validate")),
            "{uses:?}"
        );
    }

    #[test]
    fn resolves_go_cross_package_calls_and_receiver_methods() {
        let files = [
            (
                "pkg/notify/email.go",
                "package notify\n\ntype Client struct{}\nfunc (c *Client) Send(to string, body string) error { return c.check(to) }\nfunc (c *Client) check(to string) error { return nil }\nfunc SendEmail(to string, body string) error { return nil }\n",
            ),
            (
                "pkg/auth/reset.go",
                "package auth\n\nimport (\n\t\"fmt\"\n\t\"github.com/acme/app/pkg/notify\"\n)\n\nfunc Reset(c *notify.Client, addr string) error {\n\tfmt.Println(addr)\n\t_ = c.Send(addr, \"tok\")\n\treturn notify.SendEmail(addr, \"tok\")\n}\n",
            ),
        ];
        let r = RepoIndex::new(files.iter().map(|(p, s)| crate::index_file(p, s).unwrap().unwrap()));
        let from: BTreeSet<SymbolId> =
            [SymbolId::new("pkg.auth.Reset"), SymbolId::new("pkg.notify.Client.Send")].into();
        let uses = r.uses_from(&from, &BTreeSet::new());
        assert!(uses.contains_key(&SymbolId::new("pkg.notify.SendEmail")), "{uses:?}");
        assert!(uses.contains_key(&SymbolId::new("pkg.notify.Client.Send")), "{uses:?}");
        assert!(uses.contains_key(&SymbolId::new("pkg.notify.Client.check")), "{uses:?}");
    }

    #[test]
    fn affected_tests_traces_transitive_callers() {
        let r = idx(&[
            ("notify/email.py", "def send_email(to, body):\n    return True\n"),
            (
                "auth/reset.py",
                "from notify.email import send_email\ndef request_reset(u):\n    return send_email(u, 'x')\n",
            ),
            (
                "tests/test_reset.py",
                "from auth.reset import request_reset\ndef test_pw():\n    assert request_reset('a@b')\n",
            ),
            ("tests/test_unrelated.py", "def test_other():\n    assert 1 + 1 == 2\n"),
        ]);
        let changed_syms: BTreeSet<SymbolId> = [SymbolId::new("notify.email.send_email")].into();
        let changed_files: BTreeSet<String> = ["notify/email.py".to_owned()].into();
        let affected = r.affected_tests(&changed_syms, &changed_files);
        assert!(affected.contains("tests/test_reset.py"), "{affected:?}");
        assert!(!affected.contains("tests/test_unrelated.py"), "{affected:?}");
    }

    #[test]
    fn resolves_inherited_self_method_calls_across_files() {
        let r = idx(&[
            (
                "pkg/visitor.py",
                "class NodeVisitor:\n    def visit(self, node):\n        return node\n",
            ),
            (
                "pkg/compiler.py",
                "from pkg.visitor import NodeVisitor\n\nclass CodeGenerator(NodeVisitor):\n    def emit(self, node):\n        return self.visit(node)\n",
            ),
        ]);
        let from: BTreeSet<SymbolId> = [SymbolId::new("pkg.compiler.CodeGenerator.emit")].into();
        let uses = r.uses_from(&from, &BTreeSet::new());
        assert!(
            uses.contains_key(&SymbolId::new("pkg.visitor.NodeVisitor.visit")),
            "subclass self.visit(node) must resolve to inherited base method: {uses:?}"
        );
    }

    #[test]
    fn cyclic_wildcard_reexports_terminate_immediately() {
        let files = [
            ("src/a.rs", "pub use crate::b::*;\npub use crate::c::*;\n"),
            ("src/b.rs", "pub use crate::a::*;\npub use crate::c::*;\n"),
            (
                "src/c.rs",
                "pub use crate::a::*;\npub use crate::b::*;\npub fn real() {}\n",
            ),
            (
                "src/app.rs",
                "use crate::a::missing_fn;\nuse crate::a::real;\npub fn run() { missing_fn(); real(); }\n",
            ),
        ];
        let r = RepoIndex::new(files.iter().map(|(p, s)| crate::index_file(p, s).unwrap().unwrap()));
        let from: BTreeSet<SymbolId> = [SymbolId::new("app.run")].into();
        let uses = r.uses_from(&from, &BTreeSet::new());
        assert!(uses.contains_key(&SymbolId::new("c.real")), "{uses:?}");
    }

    #[test]
    fn incremental_updates_match_fresh_rebuild_across_languages() {
        let initial = [
            (
                "pkg/notify/email.go",
                "package notify\nfunc Send(to string) error { return nil }\n",
            ),
            (
                "pkg/notify/sms.go",
                "package notify\nfunc SendSms(to string) error { return nil }\n",
            ),
            (
                "pkg/app/main.go",
                "package app\nimport \"acme/pkg/notify\"\nfunc Run() { _ = notify.Send(\"a\") }\n",
            ),
            (
                "lib/core.ts",
                "export function helper(x: number): number { return x; }\n",
            ),
            ("lib/index.ts", "export { helper } from './core';\n"),
            (
                "lib/use.ts",
                "import { helper } from './index';\nexport function go() { return helper(1); }\n",
            ),
            ("m.py", "def unique_fn(x):\n    return x\n"),
            ("caller.py", "def run(obj):\n    return obj.unique_fn(1)\n"),
        ];
        let mut inc = RepoIndex::new(initial.iter().map(|(p, s)| crate::index_file(p, s).unwrap().unwrap()));

        // Modify Go + TS files, remove one Go file (leaving pkg.notify still present via sms.go),
        // add a second `unique_fn` (breaking uniqueness) then remove it (restoring uniqueness).
        let updated_core = crate::index_file(
            "lib/core.ts",
            "export function helper(x: number, y: number): number { return x + y; }\nexport function extra() {}\n",
        )
        .unwrap()
        .unwrap();
        let updated_barrel = crate::index_file("lib/index.ts", "export * from './core';\n")
            .unwrap()
            .unwrap();
        let dup_py = crate::index_file("other.py", "def unique_fn(x, y):\n    return x + y\n")
            .unwrap()
            .unwrap();
        inc.apply_updates(
            &["pkg/notify/email.go".to_owned()],
            vec![updated_core.clone(), updated_barrel.clone(), dup_py],
        );
        // With two `unique_fn` definitions, unique-name fallback must NOT match.
        let uses_dup = inc.uses_from(&[SymbolId::new("caller.run")].into(), &BTreeSet::new());
        assert!(!uses_dup.contains_key(&SymbolId::new("m.unique_fn")), "{uses_dup:?}");

        // Now remove `other.py` and `pkg/notify/sms.go` (last Go file in `pkg.notify`).
        inc.apply_updates(&["other.py".to_owned(), "pkg/notify/sms.go".to_owned()], Vec::new());

        let fresh = RepoIndex::new(inc.files().cloned());
        let all_from: BTreeSet<SymbolId> = fresh.symbols().map(|s| s.id.clone()).collect();
        let all_paths: BTreeSet<String> = fresh.files().map(|f| f.path.clone()).collect();
        assert_eq!(
            inc.uses_from(&all_from, &all_paths),
            fresh.uses_from(&all_from, &all_paths),
            "incremental uses_from must match fresh RepoIndex::new"
        );
        assert_eq!(inc.go_modules, fresh.go_modules);
        assert!(!inc.go_modules.contains("pkg.notify"));
        assert!(inc.go_modules.contains("pkg.app"));
        assert!(inc.symbol(&SymbolId::new("lib.core.extra")).is_some());
        assert!(inc.symbol(&SymbolId::new("pkg.notify.Send")).is_none());
        let uses_restored = inc.uses_from(&[SymbolId::new("caller.run")].into(), &BTreeSet::new());
        assert!(uses_restored.contains_key(&SymbolId::new("m.unique_fn")));
    }
}

//! Polyglot tree-sitter front-ends for **Ruby**, **PHP**, **Java**, **C#**,
//! **Kotlin**, and **Swift**.
//!
//! Each language extracts:
//! - top-level & member symbols (classes/structs/interfaces/traits/protocols/enums,
//!   functions/methods/constructors) with normalised *contract* & *body* digests;
//! - structured [`Signature`] metadata (parameters, defaults, variadics, return
//!   types) so Seamlock classifies breaking vs. compatible signature changes;
//! - import/require/use bindings;
//! - call references (`fn(...)`, `obj.m(...)`, `new C(...)`) with [`CallArgs`].

use crate::python::{collapse_ws, span_of, tidy_params, truncate};
use crate::{FileIndex, ImportBinding, LangError, RawRef};
use seamlock_core::{CallArgs, Contract, Digest, Param, ParamKind, Signature, Span, Symbol, SymbolId, SymbolKind};
use std::collections::BTreeMap;
use tree_sitter::{Language, Node, Parser};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolyLang {
    Ruby,
    Php,
    Java,
    CSharp,
    Kotlin,
    Swift,
}

impl PolyLang {
    pub fn detect(path: &str) -> Option<Self> {
        if path.split('/').any(|seg| {
            matches!(
                seg,
                "vendor" | "node_modules" | "target" | "build" | "bin" | "obj" | ".build" | "Pods"
            )
        }) {
            return None;
        }
        if path.ends_with(".rb") || path.ends_with(".rake") || path.ends_with(".gemspec") {
            Some(Self::Ruby)
        } else if path.ends_with(".php") {
            Some(Self::Php)
        } else if path.ends_with(".java") {
            Some(Self::Java)
        } else if path.ends_with(".cs") {
            Some(Self::CSharp)
        } else if path.ends_with(".kt") || path.ends_with(".kts") {
            Some(Self::Kotlin)
        } else if path.ends_with(".swift") {
            Some(Self::Swift)
        } else {
            None
        }
    }

    fn language(self) -> Language {
        match self {
            Self::Ruby => tree_sitter_ruby::LANGUAGE.into(),
            Self::Php => tree_sitter_php::LANGUAGE_PHP.into(),
            Self::Java => tree_sitter_java::LANGUAGE.into(),
            Self::CSharp => tree_sitter_c_sharp::LANGUAGE.into(),
            Self::Kotlin => tree_sitter_kotlin_ng::LANGUAGE.into(),
            Self::Swift => tree_sitter_swift::LANGUAGE.into(),
        }
    }

    fn strip_ext(path: &str) -> &str {
        for ext in [
            ".gemspec", ".swift", ".rake", ".java", ".php", ".kts", ".rb", ".cs", ".kt",
        ] {
            if let Some(s) = path.strip_suffix(ext) {
                return s;
            }
        }
        path
    }
}

pub fn is_polyglot_path(path: &str) -> bool {
    PolyLang::detect(path).is_some()
}

pub fn module_name(path: &str) -> String {
    let p = path.trim_start_matches("./");
    PolyLang::strip_ext(p)
        .split('/')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(".")
}

pub fn index_file(path: &str, source: &str) -> Result<FileIndex, LangError> {
    let Some(lang) = PolyLang::detect(path) else {
        return Err(LangError::Parse(path.to_owned()));
    };
    let mut parser = Parser::new();
    parser
        .set_language(&lang.language())
        .map_err(|e| LangError::Grammar(e.to_string()))?;
    let tree = parser
        .parse(source, None)
        .ok_or_else(|| LangError::Parse(path.to_owned()))?;
    let root = tree.root_node();
    let module = module_name(path);

    let mut ex = Extractor {
        lang,
        path,
        src: source,
        symbols: BTreeMap::new(),
        imports: Vec::new(),
        refs: Vec::new(),
    };
    ex.walk(root, &SymbolId::new(&module), false);
    let symbols: Vec<Symbol> = ex.symbols.into_values().map(|b| b.finish(path)).collect();

    Ok(FileIndex {
        path: path.to_owned(),
        module,
        symbols,
        imports: ex.imports,
        exports: Vec::new(),
        refs: ex.refs,
        caller_contexts: BTreeMap::new(),
        has_errors: root.has_error(),
    })
}

struct Builder {
    id: SymbolId,
    kind: SymbolKind,
    span: Span,
    display: String,
    contract_canon: String,
    body_canon: String,
    signature: Option<Signature>,
    defs: usize,
}

impl Builder {
    fn finish(self, path: &str) -> Symbol {
        let display = if self.defs > 1 {
            format!("{}  (+{} more definitions)", self.display, self.defs - 1)
        } else {
            self.display
        };
        Symbol {
            id: self.id,
            kind: self.kind,
            path: path.to_owned(),
            span: self.span,
            contract: Contract {
                display,
                digest: Digest::of(&self.contract_canon),
                signature: self.signature,
            },
            body: Digest::of(&self.body_canon),
            behavior: None,
        }
    }
}

struct Extractor<'a> {
    lang: PolyLang,
    path: &'a str,
    src: &'a str,
    symbols: BTreeMap<SymbolId, Builder>,
    imports: Vec<ImportBinding>,
    refs: Vec<RawRef>,
}

impl<'a> Extractor<'a> {
    fn text(&self, n: Node<'_>) -> &'a str {
        n.utf8_text(self.src.as_bytes()).unwrap_or("")
    }

    #[allow(clippy::too_many_arguments)]
    fn record(
        &mut self,
        id: SymbolId,
        kind: SymbolKind,
        span: Span,
        display: String,
        contract_canon: String,
        body_canon: String,
        signature: Option<Signature>,
    ) {
        self.symbols
            .entry(id.clone())
            .and_modify(|b| {
                b.defs += 1;
                b.span.end_line = b.span.end_line.max(span.end_line);
                b.contract_canon.push('\n');
                b.contract_canon.push_str(&contract_canon);
                b.body_canon.push('\n');
                b.body_canon.push_str(&body_canon);
            })
            .or_insert(Builder {
                id,
                kind,
                span,
                display,
                contract_canon,
                body_canon,
                signature,
                defs: 1,
            });
    }

    fn walk(&mut self, node: Node<'_>, scope: &SymbolId, in_class: bool) {
        let kind = node.kind();
        if self.try_import(node) {
            return;
        }
        if self.is_type_decl(kind) {
            if let Some(name) = self.decl_name(node) {
                let id = scope.child(&name);
                let header = self.type_header(node);
                let body_node = self.body_child(node);
                let body_canon = body_node.map(|b| self.canon_tokens(b)).unwrap_or_default();
                self.record(
                    id.clone(),
                    SymbolKind::Class,
                    span_of(node),
                    truncate(&collapse_ws(&header), 140),
                    collapse_ws(&header),
                    body_canon,
                    None,
                );
                if let Some(b) = body_node {
                    let mut cur = b.walk();
                    for ch in b.named_children(&mut cur) {
                        self.walk(ch, &id, true);
                    }
                }
                return;
            }
        } else if self.is_func_decl(kind) {
            if let Some(name) = self.decl_name(node) {
                let id = scope.child(&name);
                let sym_kind = if in_class {
                    SymbolKind::Method
                } else {
                    SymbolKind::Function
                };
                let (display, contract_canon, sig) = self.func_contract(node, &name, in_class);
                let body_node = self.body_child(node);
                let body_canon = body_node.map(|b| self.canon_tokens(b)).unwrap_or_default();
                self.record(
                    id.clone(),
                    sym_kind,
                    span_of(node),
                    display,
                    contract_canon,
                    body_canon,
                    Some(sig),
                );
                if let Some(b) = body_node {
                    self.collect_calls(b, &id);
                }
                return;
            }
        } else if self.is_call_node(kind) {
            self.record_call(node, scope);
        }

        let mut cur = node.walk();
        for ch in node.named_children(&mut cur) {
            self.walk(ch, scope, in_class);
        }
    }

    fn is_type_decl(&self, kind: &str) -> bool {
        match self.lang {
            PolyLang::Ruby => matches!(kind, "class" | "module"),
            PolyLang::Php => matches!(
                kind,
                "class_declaration" | "interface_declaration" | "trait_declaration" | "enum_declaration"
            ),
            PolyLang::Java => matches!(
                kind,
                "class_declaration" | "interface_declaration" | "enum_declaration" | "record_declaration"
            ),
            PolyLang::CSharp => matches!(
                kind,
                "class_declaration"
                    | "interface_declaration"
                    | "struct_declaration"
                    | "record_declaration"
                    | "enum_declaration"
            ),
            PolyLang::Kotlin => matches!(
                kind,
                "class_declaration" | "object_declaration" | "interface_declaration"
            ),
            PolyLang::Swift => matches!(kind, "class_declaration" | "protocol_declaration"),
        }
    }

    fn is_func_decl(&self, kind: &str) -> bool {
        match self.lang {
            PolyLang::Ruby => matches!(kind, "method" | "singleton_method"),
            PolyLang::Php => matches!(kind, "function_definition" | "method_declaration"),
            PolyLang::Java => matches!(kind, "method_declaration" | "constructor_declaration"),
            PolyLang::CSharp => matches!(kind, "method_declaration" | "constructor_declaration"),
            PolyLang::Kotlin => matches!(kind, "function_declaration"),
            PolyLang::Swift => matches!(kind, "function_declaration" | "init_declaration"),
        }
    }

    fn is_call_node(&self, kind: &str) -> bool {
        match self.lang {
            PolyLang::Ruby => kind == "call",
            PolyLang::Php => matches!(
                kind,
                "function_call_expression"
                    | "member_call_expression"
                    | "scoped_call_expression"
                    | "object_creation_expression"
            ),
            PolyLang::Java => matches!(kind, "method_invocation" | "object_creation_expression"),
            PolyLang::CSharp => matches!(kind, "invocation_expression" | "object_creation_expression"),
            PolyLang::Kotlin => kind == "call_expression",
            PolyLang::Swift => kind == "call_expression",
        }
    }

    fn decl_name(&self, node: Node<'_>) -> Option<String> {
        if node.kind() == "init_declaration" {
            return Some("init".into());
        }
        if let Some(n) = node.child_by_field_name("name") {
            let t = self.text(n).trim();
            if !t.is_empty() {
                return Some(t.to_owned());
            }
        }
        let mut cur = node.walk();
        for ch in node.named_children(&mut cur) {
            if matches!(
                ch.kind(),
                "identifier" | "simple_identifier" | "type_identifier" | "constant" | "name" | "scope_resolution"
            ) {
                let t = self.text(ch).trim();
                if !t.is_empty() {
                    return Some(t.rsplit("::").next().unwrap_or(t).to_owned());
                }
            }
        }
        None
    }

    fn body_child<'b>(&self, node: Node<'b>) -> Option<Node<'b>> {
        if let Some(b) = node.child_by_field_name("body") {
            return Some(b);
        }
        let mut cur = node.walk();
        node.named_children(&mut cur).find(|ch| {
            matches!(
                ch.kind(),
                "body_statement"
                    | "compound_statement"
                    | "declaration_list"
                    | "block"
                    | "class_body"
                    | "interface_body"
                    | "enum_body"
                    | "function_body"
                    | "protocol_body"
                    | "enum_class_body"
            )
        })
    }

    fn type_header(&self, node: Node<'_>) -> String {
        let start = node.start_byte();
        let end = self
            .body_child(node)
            .map(|b| b.start_byte())
            .unwrap_or_else(|| node.end_byte());
        self.src.get(start..end).unwrap_or("").trim().to_owned()
    }

    fn params_child<'b>(&self, node: Node<'b>) -> Option<Node<'b>> {
        if let Some(p) = node.child_by_field_name("parameters") {
            return Some(p);
        }
        let mut cur = node.walk();
        node.named_children(&mut cur).find(|ch| {
            matches!(
                ch.kind(),
                "method_parameters" | "formal_parameters" | "parameter_list" | "function_value_parameters"
            )
        })
    }

    fn func_contract(&self, node: Node<'_>, name: &str, in_class: bool) -> (String, String, Signature) {
        let header_end = self
            .body_child(node)
            .map(|b| b.start_byte())
            .unwrap_or_else(|| node.end_byte());
        let raw_header = self.src.get(node.start_byte()..header_end).unwrap_or(name).trim();
        let header_clean = collapse_ws(raw_header);

        let mut params = Vec::new();
        if in_class {
            params.push(Param {
                name: "this".into(),
                kind: ParamKind::PositionalOnly,
                default: None,
                annotation: None,
            });
        }
        if let Some(plist) = self.params_child(node) {
            let mut cur = plist.walk();
            // C#'s `params int[] xs` has no `parameter` node: the `params`
            // keyword, the type and the name sit directly in the list. Read
            // them as one variadic parameter, not as two.
            let mut after_params: Option<Option<String>> = None;
            // Kotlin puts a default value next to its parameter
            // (`parameter`, `=`, value), not inside it.
            let mut default_next = false;
            for ch in plist.children(&mut cur) {
                if self.lang == PolyLang::CSharp && !ch.is_named() && ch.kind() == "params" {
                    after_params = Some(None);
                    continue;
                }
                if !ch.is_named() {
                    default_next = ch.kind() == "=";
                    continue;
                }
                if default_next {
                    default_next = false;
                    if let Some(last) = params.last_mut() {
                        last.default = Some("...".into());
                    }
                    continue;
                }
                if let Some(ty) = after_params.as_mut() {
                    if ch.kind() == "identifier" {
                        params.push(Param {
                            name: self.text(ch).trim().to_owned(),
                            kind: ParamKind::VarPositional,
                            default: None,
                            annotation: ty.take(),
                        });
                        after_params = None;
                    } else {
                        *ty = Some(collapse_ws(self.text(ch)));
                    }
                    continue;
                }
                if let Some(p) = self.extract_param(ch) {
                    params.push(p);
                }
            }
        } else if self.lang == PolyLang::Swift {
            // Swift puts `parameter` nodes directly under `function_declaration` / `init_declaration`,
            // each optionally followed by `=` and its default value.
            let mut cur = node.walk();
            let mut default_next = false;
            for ch in node.children(&mut cur) {
                if !ch.is_named() {
                    default_next = ch.kind() == "=" && params.len() > usize::from(in_class);
                    continue;
                }
                if default_next {
                    default_next = false;
                    if let Some(last) = params.last_mut() {
                        last.default = Some("...".into());
                    }
                    continue;
                }
                if ch.kind() == "parameter"
                    && let Some(p) = self.extract_param(ch)
                {
                    params.push(p);
                }
            }
        }

        let display_params: Vec<String> = params
            .iter()
            .skip(usize::from(in_class))
            .map(|p| {
                let mut s = p.name.clone();
                if let Some(ann) = &p.annotation {
                    s.push_str(": ");
                    s.push_str(ann);
                }
                if p.default.is_some() {
                    s.push_str(" = ...");
                }
                s
            })
            .collect();
        let display = if header_clean.is_empty() {
            format!("{name}({})", tidy_params(&display_params.join(", ")))
        } else {
            truncate(&header_clean, 140)
        };
        let sig = Signature {
            params,
            returns: None,
            is_async: header_clean.contains("async "),
            decorators: Vec::new(),
            bases: Vec::new(),
        };
        (display, header_clean, sig)
    }

    fn extract_param(&self, node: Node<'_>) -> Option<Param> {
        let k = node.kind();
        if matches!(k, "comment" | "line_comment" | "block_comment") {
            return None;
        }
        let raw = collapse_ws(self.text(node));
        if raw.is_empty() {
            return None;
        }
        let is_varargs = matches!(
            k,
            "splat_parameter" | "hash_splat_parameter" | "variadic_parameter" | "spread_parameter"
        ) || raw.contains("...")
            || raw.starts_with('*')
            || raw.starts_with("params ")
            || raw.starts_with("vararg ");
        let has_default = matches!(k, "optional_parameter" | "keyword_parameter")
            || raw.contains('=')
            || (self.lang == PolyLang::Ruby && raw.ends_with(':'));
        // Kotlin's `name: Type` has no `name` field: the name is the first
        // identifier (the last word would be the type).
        let kotlin_name = (self.lang == PolyLang::Kotlin)
            .then(|| {
                let mut c = node.walk();
                node.named_children(&mut c)
                    .find(|ch| matches!(ch.kind(), "identifier" | "simple_identifier"))
                    .map(|ch| self.text(ch).trim().to_owned())
            })
            .flatten();
        let name = node
            .child_by_field_name("name")
            .map(|n| self.text(n).trim().trim_start_matches('$').to_owned())
            .or(kotlin_name.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                raw.split(['=', ':', ' '])
                    .rfind(|t| !t.is_empty())
                    .unwrap_or(&raw)
                    .trim_start_matches(['$', '*', '&'])
                    .to_owned()
            });
        let kind = if is_varargs {
            if raw.starts_with("**") {
                ParamKind::VarKeyword
            } else {
                ParamKind::VarPositional
            }
        } else if matches!(k, "keyword_parameter") {
            ParamKind::KeywordOnly
        } else {
            ParamKind::PositionalOnly
        };
        let ann = node
            .child_by_field_name("type")
            .map(|t| collapse_ws(self.text(t)))
            .or_else(|| {
                kotlin_name
                    .as_ref()
                    .and_then(|_| raw.split_once(':'))
                    .map(|(_, ty)| ty.split('=').next().unwrap_or(ty).trim().to_owned())
            })
            .filter(|s| !s.is_empty());
        Some(Param {
            name,
            kind,
            default: has_default.then(|| "...".into()),
            annotation: ann,
        })
    }

    fn try_import(&mut self, node: Node<'_>) -> bool {
        let k = node.kind();
        let line = node.start_position().row as u32 + 1;
        let text = collapse_ws(self.text(node));
        match self.lang {
            PolyLang::Ruby if k == "call" => {
                let is_req = text.starts_with("require_relative ") || text.starts_with("require ");
                if !is_req {
                    return false;
                }
                if let Some(arg) = text.split(['\'', '"']).nth(1) {
                    let target = self.resolve_ruby_require(arg);
                    let local = target.rsplit('.').next().unwrap_or(&target).to_owned();
                    self.imports.push(ImportBinding { local, target, line });
                    return true;
                }
                false
            }
            PolyLang::Php if k == "namespace_use_declaration" => {
                for part in text.trim_start_matches("use ").trim_end_matches(';').split(',') {
                    let cleaned = part.trim().trim_start_matches('\\').replace('\\', ".");
                    let (target, local) = if let Some((lhs, rhs)) = cleaned.split_once(" as ") {
                        (lhs.trim().to_owned(), rhs.trim().to_owned())
                    } else {
                        let l = cleaned.rsplit('.').next().unwrap_or(&cleaned).to_owned();
                        (cleaned, l)
                    };
                    if !local.is_empty() {
                        self.imports.push(ImportBinding { local, target, line });
                    }
                }
                true
            }
            PolyLang::Java if k == "import_declaration" => {
                let cleaned = text
                    .trim_start_matches("import ")
                    .trim_start_matches("static ")
                    .trim_end_matches(';')
                    .trim()
                    .to_owned();
                let local = cleaned.rsplit('.').next().unwrap_or(&cleaned).to_owned();
                if !local.is_empty() {
                    self.imports.push(ImportBinding {
                        local,
                        target: cleaned,
                        line,
                    });
                }
                true
            }
            PolyLang::CSharp if k == "using_directive" => {
                let cleaned = text
                    .trim_start_matches("global ")
                    .trim_start_matches("using ")
                    .trim_start_matches("static ")
                    .trim_end_matches(';')
                    .trim()
                    .to_owned();
                if let Some((lhs, rhs)) = cleaned.split_once('=') {
                    self.imports.push(ImportBinding {
                        local: lhs.trim().to_owned(),
                        target: rhs.trim().to_owned(),
                        line,
                    });
                } else {
                    self.imports.push(ImportBinding {
                        local: "*".into(),
                        target: cleaned,
                        line,
                    });
                }
                true
            }
            PolyLang::Kotlin if k == "import" || k == "import_header" => {
                let cleaned = text.trim_start_matches("import ").trim().to_owned();
                let (target, local) = if let Some((lhs, rhs)) = cleaned.split_once(" as ") {
                    (lhs.trim().to_owned(), rhs.trim().to_owned())
                } else {
                    let l = cleaned.rsplit('.').next().unwrap_or(&cleaned).to_owned();
                    (cleaned, l)
                };
                if !local.is_empty() {
                    self.imports.push(ImportBinding { local, target, line });
                }
                true
            }
            PolyLang::Swift if k == "import_declaration" => {
                let cleaned = text.trim_start_matches("import ").trim().to_owned();
                let local = cleaned.rsplit('.').next().unwrap_or(&cleaned).to_owned();
                if !local.is_empty() {
                    self.imports.push(ImportBinding {
                        local,
                        target: cleaned,
                        line,
                    });
                }
                true
            }
            _ => false,
        }
    }

    fn resolve_ruby_require(&self, spec: &str) -> String {
        let stripped = spec.trim_end_matches(".rb");
        if stripped.starts_with("./") || stripped.starts_with("../") {
            let mut parts: Vec<&str> = self
                .path
                .trim_start_matches("./")
                .split('/')
                .filter(|s| !s.is_empty())
                .collect();
            parts.pop();
            for seg in stripped.split('/') {
                match seg {
                    "" | "." => {}
                    ".." => {
                        parts.pop();
                    }
                    s => parts.push(s),
                }
            }
            parts.join(".")
        } else {
            stripped.replace('/', ".")
        }
    }

    fn collect_calls(&mut self, node: Node<'_>, scope: &SymbolId) {
        if self.is_call_node(node.kind()) {
            self.record_call(node, scope);
        }
        let mut cur = node.walk();
        for ch in node.named_children(&mut cur) {
            if !self.is_type_decl(ch.kind()) && !self.is_func_decl(ch.kind()) {
                self.collect_calls(ch, scope);
            }
        }
    }

    fn record_call(&mut self, node: Node<'_>, scope: &SymbolId) {
        let raw = collapse_ws(self.text(node));
        // Extract callee chain before the first `(`.
        let head = raw.split('(').next().unwrap_or("").trim();
        let head = head.strip_prefix("new ").unwrap_or(head).trim();
        let chain: Vec<String> = head
            .replace("->", ".")
            .replace("::", ".")
            .split('.')
            .map(|s| s.trim().trim_start_matches('$').to_owned())
            .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_'))
            .collect();
        if chain.is_empty() {
            return;
        }
        let call_args = self.extract_call_args(node);
        self.refs.push(RawRef {
            from: scope.clone(),
            line: node.start_position().row as u32 + 1,
            chain,
            text: truncate(&raw, 120),
            is_call: true,
            args: Some(call_args),
        });
    }

    fn extract_call_args(&self, node: Node<'_>) -> CallArgs {
        let mut cur = node.walk();
        let args_node = node.child_by_field_name("arguments").or_else(|| {
            node.named_children(&mut cur).find(|ch| {
                matches!(
                    ch.kind(),
                    "argument_list" | "arguments" | "value_arguments" | "call_suffix"
                )
            })
        });
        let Some(an) = args_node else {
            return CallArgs::default();
        };
        let mut out = CallArgs::default();
        let mut c2 = an.walk();
        for ch in an.named_children(&mut c2) {
            let k = ch.kind();
            if matches!(k, "comment" | "line_comment" | "block_comment") {
                continue;
            }
            let txt = self.text(ch).trim();
            if txt.starts_with("...") || txt.starts_with('*') {
                out.star = true;
            } else {
                out.positional += 1;
            }
        }
        out
    }

    fn canon_tokens(&self, node: Node<'_>) -> String {
        let mut out = Vec::new();
        let mut stack = vec![node];
        while let Some(n) = stack.pop() {
            if matches!(n.kind(), "comment" | "line_comment" | "block_comment") {
                continue;
            }
            if n.child_count() == 0 {
                let t = self.text(n).trim();
                if !t.is_empty() {
                    out.push(t.to_owned());
                }
            } else {
                let mut cur = n.walk();
                let children: Vec<_> = n.children(&mut cur).collect();
                for ch in children.into_iter().rev() {
                    stack.push(ch);
                }
            }
        }
        out.join(" ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexes_ruby_php_java_csharp_kotlin_and_swift() {
        let rb = index_file(
            "lib/calc.rb",
            "require_relative './math'\nclass Calc\n  def add(x, y = 0)\n    x + y\n  end\nend\n",
        )
        .unwrap();
        assert!(!rb.has_errors);
        assert!(rb.symbols.iter().any(|s| s.id.0 == "lib.calc.Calc.add"));
        assert!(!rb.imports.is_empty());

        let php = index_file(
            "src/Calc.php",
            "<?php\nuse App\\Math;\nclass Calc {\n  public function add(int $x, int $y): int { return $x + $y; }\n}\n",
        )
        .unwrap();
        assert!(!php.has_errors);
        assert!(php.symbols.iter().any(|s| s.id.0 == "src.Calc.Calc.add"));
        assert!(!php.imports.is_empty());

        let java = index_file(
            "src/Calc.java",
            "import app.Math;\npublic class Calc {\n  public int add(int x, int y) { return x + y; }\n}\n",
        )
        .unwrap();
        assert!(!java.has_errors);
        assert!(java.symbols.iter().any(|s| s.id.0 == "src.Calc.Calc.add"));
        assert!(!java.imports.is_empty());

        let cs = index_file(
            "src/Calc.cs",
            "using App.Math;\npublic class Calc {\n  public int Add(int x, int y = 0) { return x + y; }\n}\n",
        )
        .unwrap();
        assert!(!cs.has_errors);
        assert!(cs.symbols.iter().any(|s| s.id.0 == "src.Calc.Calc.Add"));
        assert!(!cs.imports.is_empty());

        let kt = index_file(
            "src/Calc.kt",
            "import app.Math\nclass Calc {\n  fun add(x: Int, y: Int = 0): Int { return x + y }\n}\n",
        )
        .unwrap();
        assert!(!kt.has_errors);
        assert!(kt.symbols.iter().any(|s| s.id.0 == "src.Calc.Calc.add"));
        assert!(!kt.imports.is_empty());

        let sw = index_file(
            "Sources/Calc.swift",
            "import Foundation\nclass Calc {\n  func add(x: Int, y: Int = 0) -> Int { return x + y }\n}\n",
        )
        .unwrap();
        assert!(!sw.has_errors);
        assert!(sw.symbols.iter().any(|s| s.id.0 == "Sources.Calc.Calc.add"));
        assert!(!sw.imports.is_empty());
    }
    #[test]
    fn csharp_params_array_is_one_variadic_parameter() {
        let src = "namespace D;\npublic static class Calc\n{\n    public static int Sum(params int[] xs) { return 0; }\n    public static int Pad(string s, int n = 2, params string[] rest) { return n; }\n}\n";
        let f = index_file("Calc.cs", src).expect("csharp");
        let sig = |name: &str| {
            f.symbols
                .iter()
                .find(|s| s.id.name() == name)
                .and_then(|s| s.contract.signature.clone())
                .expect(name)
        };
        // Methods carry the implicit receiver first.
        let kinds = |name: &str| {
            sig(name)
                .params
                .iter()
                .filter(|p| p.name != "this")
                .map(|p| (p.name.clone(), p.kind))
                .collect::<Vec<_>>()
        };
        assert_eq!(kinds("Sum"), vec![("xs".to_owned(), ParamKind::VarPositional)]);
        let pad = kinds("Pad");
        assert_eq!(
            pad.last(),
            Some(&("rest".to_owned(), ParamKind::VarPositional)),
            "{pad:?}"
        );
        assert_eq!(pad.len(), 3, "{pad:?}");
    }
}

//! Schema & cross-service API contract front-end.
//!
//! Extracts normalised Seamlock symbols, structured field `Signature`s (so
//! additive optional/nullable changes stay compatible while removals, renames,
//! tag changes, and newly-required fields are classified as breaking), and
//! cross-file `RawRef`s from:
//! - SQL DDL & queries (`.sql`: `CREATE TABLE`, `CREATE VIEW`, `CREATE TYPE ... AS ENUM`,
//!   plus `FROM`/`JOIN`/`INTO`/`UPDATE`/`REFERENCES` table references)
//! - Prisma schemas (`.prisma`: `model`, `enum`, `type` + model/enum type references)
//! - Protocol Buffers (`.proto`: `message`, `enum`, `service`, `rpc` + message/enum references)
//! - OpenAPI / Swagger specs (`.json`, `.yaml`, `.yml` with `openapi`/`swagger` root key:
//!   normalized `api.<METHOD>.<path>` operations, `components.schemas.<Name>`, and `$ref` links)
//!
//! Keeping schema definitions in the same symbol graph lets backend, database,
//! and frontend agents coordinate API & data-model changes through Seamlock.

use crate::python::{collapse_ws, truncate};
use crate::routes::{api_route_symbol_id, normalize_route_path, route_symbol_id};
use crate::{FileIndex, LangError, RawRef};
use seamlock_core::{Contract, Digest, Param, ParamKind, Signature, Span, Symbol, SymbolId, SymbolKind};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// True if `path` is a schema / IDL file handled by this module.
pub fn is_schema_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".sql") || lower.ends_with(".prisma") || lower.ends_with(".proto") || is_openapi_candidate(&lower)
}

fn is_openapi_candidate(lower: &str) -> bool {
    let is_doc = lower.ends_with(".json") || lower.ends_with(".yaml") || lower.ends_with(".yml");
    if !is_doc {
        return false;
    }
    let file = lower.rsplit('/').next().unwrap_or(lower);
    file.contains("openapi") || file.contains("swagger")
}

fn make_symbol(
    id: String,
    kind: SymbolKind,
    path: &str,
    start_line: u32,
    end_line: u32,
    contract_text: &str,
    body_text: &str,
) -> Symbol {
    make_symbol_with_sig(id, kind, path, start_line, end_line, contract_text, body_text, None)
}

#[allow(clippy::too_many_arguments)]
fn make_symbol_with_sig(
    id: String,
    kind: SymbolKind,
    path: &str,
    start_line: u32,
    end_line: u32,
    contract_text: &str,
    body_text: &str,
    signature: Option<Signature>,
) -> Symbol {
    let canon = collapse_ws(contract_text);
    Symbol {
        id: SymbolId::new(id),
        kind,
        path: path.to_owned(),
        span: Span { start_line, end_line },
        contract: Contract {
            display: truncate(&canon, 120),
            digest: Digest::of(&canon),
            signature,
        },
        body: Digest::of(&collapse_ws(body_text)),
        behavior: None,
    }
}

fn strip_ident(raw: &str) -> String {
    raw.trim()
        .trim_matches(|c| matches!(c, '"' | '`' | '\'' | '[' | ']' | ';' | ',' | '(' | ')'))
        .to_owned()
}

fn push_ref(refs: &mut Vec<RawRef>, from: &str, target: String, line: u32, text: &str) {
    refs.push(RawRef {
        from: SymbolId::new(from),
        chain: vec![target],
        line,
        text: truncate(text.trim(), 120),
        is_call: false,
        args: None,
    });
}

pub fn index_file(path: &str, source: &str) -> Result<FileIndex, LangError> {
    let lower = path.to_ascii_lowercase();
    let module = path
        .trim_start_matches("./")
        .rsplit_once('.')
        .map(|(stem, _)| stem.replace('/', "."))
        .unwrap_or_else(|| path.replace('/', "."));

    let (symbols, refs) = if lower.ends_with(".sql") {
        extract_sql(path, &module, source)
    } else if lower.ends_with(".prisma") {
        extract_brace_blocks(path, &module, source, "prisma", &["model", "enum", "type"])
    } else if lower.ends_with(".proto") {
        extract_brace_blocks(path, &module, source, "proto", &["message", "enum", "service"])
    } else if lower.ends_with(".json") {
        extract_openapi_json(path, &module, source)
    } else if lower.ends_with(".yaml") || lower.ends_with(".yml") {
        extract_openapi_yaml(path, &module, source)
    } else {
        (Vec::new(), Vec::new())
    };

    Ok(FileIndex {
        path: path.to_owned(),
        module,
        symbols,
        imports: Vec::new(),
        exports: Vec::new(),
        refs,
        caller_contexts: BTreeMap::new(),
        has_errors: false,
    })
}

fn is_sql_keyword(tok: &str) -> bool {
    matches!(
        tok.to_ascii_uppercase().as_str(),
        "SELECT"
            | "WHERE"
            | "SET"
            | "VALUES"
            | "AS"
            | "ON"
            | "USING"
            | "LATERAL"
            | "ONLY"
            | "TABLE"
            | "VIEW"
            | "INDEX"
            | "DATABASE"
            | "SCHEMA"
            | "TEMP"
            | "TEMPORARY"
            | "IF"
            | "NOT"
            | "EXISTS"
            | "UNNEST"
            | "GENERATE_SERIES"
            | "DUAL"
    )
}

fn extract_sql_refs_in_line(line: &str, ln: u32, from: &str, skip_table: Option<&str>, refs: &mut Vec<RawRef>) {
    let clean = line.split("--").next().unwrap_or("");
    let tokens: Vec<&str> = clean.split_whitespace().collect();
    for pair in tokens.windows(2) {
        let kw = pair[0].to_ascii_uppercase();
        if matches!(kw.as_str(), "FROM" | "JOIN" | "INTO" | "UPDATE" | "REFERENCES") {
            let raw = pair[1].split('(').next().unwrap_or(pair[1]);
            let name = strip_ident(raw.rsplit('.').next().unwrap_or(raw));
            if !name.is_empty()
                && !is_sql_keyword(&name)
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && skip_table != Some(name.as_str())
            {
                push_ref(refs, from, format!("db.{name}"), ln, clean);
            }
        }
    }
}

fn strip_sql_prefix<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        let rest = &s[prefix.len()..];
        if rest.is_empty() || rest.starts_with(char::is_whitespace) {
            return Some(rest.trim_start());
        }
    }
    None
}

fn extract_sql(path: &str, module: &str, source: &str) -> (Vec<Symbol>, Vec<RawRef>) {
    let lines: Vec<&str> = source.lines().collect();
    let mut symbols = Vec::new();
    let mut refs = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        let clean = trimmed.split("--").next().unwrap_or("").trim();
        let upper = clean.to_ascii_uppercase();
        if upper.starts_with("CREATE TABLE") {
            let after = clean["CREATE TABLE".len()..].trim();
            let after = strip_sql_prefix(after, "IF NOT EXISTS").unwrap_or(after).trim();
            let raw_name = after
                .split(|c: char| c.is_whitespace() || c == '(')
                .next()
                .unwrap_or("");
            let table_name = strip_ident(raw_name.rsplit('.').next().unwrap_or(raw_name));
            if !table_name.is_empty() {
                let start_line = (i + 1) as u32;
                let mut end = i;
                let mut depth = 0i32;
                let mut opened = false;
                let mut block = String::new();
                while end < lines.len() {
                    let l = lines[end];
                    block.push_str(l);
                    block.push('\n');
                    for ch in l.chars() {
                        if ch == '(' {
                            depth += 1;
                            opened = true;
                        } else if ch == ')' {
                            depth -= 1;
                        }
                    }
                    if opened && depth <= 0 {
                        break;
                    }
                    end += 1;
                }
                let end_line = (end.min(lines.len().saturating_sub(1)) + 1) as u32;
                let table_id = format!("db.{table_name}");
                let mut col_summaries = Vec::new();
                let mut sig_params = Vec::new();
                // Handle both multi-line and single-line `CREATE TABLE foo (a INT, b TEXT);`
                let body_lines: Vec<(u32, String)> = if i == end {
                    if let (Some(lp), Some(rp)) = (lines[i].find('('), lines[i].rfind(')'))
                        && rp > lp + 1
                    {
                        lines[i][lp + 1..rp]
                            .split(',')
                            .map(|s| (start_line, s.trim().to_owned()))
                            .collect()
                    } else {
                        Vec::new()
                    }
                } else {
                    lines[i + 1..=end.min(lines.len().saturating_sub(1))]
                        .iter()
                        .enumerate()
                        .map(|(offset, text)| ((i + offset + 2) as u32, (*text).to_owned()))
                        .collect()
                };
                for (ln, line_text) in body_lines {
                    extract_sql_refs_in_line(&line_text, ln, &table_id, Some(&table_name), &mut refs);
                    let col_raw = line_text.split("--").next().unwrap_or("").trim().trim_end_matches(',');
                    if col_raw.is_empty() || col_raw.starts_with(')') {
                        continue;
                    }
                    let cu = col_raw.to_ascii_uppercase();
                    if cu.starts_with("PRIMARY KEY")
                        || cu.starts_with("FOREIGN KEY")
                        || cu.starts_with("CONSTRAINT")
                        || cu.starts_with("UNIQUE")
                        || cu.starts_with("CHECK")
                        || cu.starts_with("INDEX")
                    {
                        col_summaries.push(collapse_ws(col_raw));
                        continue;
                    }
                    if let Some((col_tok, rest)) = col_raw.split_once(char::is_whitespace) {
                        let col_name = strip_ident(col_tok);
                        if !col_name.is_empty() {
                            let rest_norm = collapse_ws(rest);
                            let col_sig = format!("{col_name} {rest_norm}");
                            col_summaries.push(col_sig.clone());

                            let rest_upper = rest_norm.to_ascii_uppercase();
                            let col_type = rest_upper.split_whitespace().next().unwrap_or("").to_owned();
                            let is_not_null = rest_upper.contains("NOT NULL") || rest_upper.contains("PRIMARY KEY");
                            let has_default = rest_upper.contains("DEFAULT")
                                || rest_upper.contains("SERIAL")
                                || rest_upper.contains("AUTOINCREMENT")
                                || rest_upper.contains("GENERATED");
                            let default = if !is_not_null || has_default {
                                Some("optional".to_owned())
                            } else {
                                None
                            };
                            sig_params.push(Param {
                                name: col_name.clone(),
                                kind: ParamKind::KeywordOnly,
                                annotation: Some(col_type),
                                default,
                            });

                            symbols.push(make_symbol(
                                format!("{table_id}.{col_name}"),
                                SymbolKind::Variable,
                                path,
                                ln,
                                ln,
                                &col_sig,
                                &col_sig,
                            ));
                        }
                    }
                }
                let table_contract = format!("table {table_name} ({})", col_summaries.join(", "));
                let sig = (!sig_params.is_empty()).then_some(Signature {
                    params: sig_params,
                    ..Signature::default()
                });
                symbols.push(make_symbol_with_sig(
                    table_id,
                    SymbolKind::Class,
                    path,
                    start_line,
                    end_line,
                    &table_contract,
                    &block,
                    sig,
                ));
                i = end + 1;
                continue;
            }
        }

        // `CREATE [OR REPLACE] [TEMP|TEMPORARY] [MATERIALIZED] VIEW [IF NOT EXISTS] <name> AS ...;`
        if let Some(after_create) = strip_sql_prefix(clean, "CREATE") {
            let mut rest = after_create;
            if let Some(r) = strip_sql_prefix(rest, "OR REPLACE") {
                rest = r;
            }
            if let Some(r) = strip_sql_prefix(rest, "TEMPORARY").or_else(|| strip_sql_prefix(rest, "TEMP")) {
                rest = r;
            }
            if let Some(r) = strip_sql_prefix(rest, "MATERIALIZED") {
                rest = r;
            }
            if let Some(after_view) = strip_sql_prefix(rest, "VIEW") {
                let after_view = strip_sql_prefix(after_view, "IF NOT EXISTS").unwrap_or(after_view);
                let raw_name = after_view
                    .split(|c: char| c.is_whitespace() || c == '(')
                    .next()
                    .unwrap_or("");
                let view_name = strip_ident(raw_name.rsplit('.').next().unwrap_or(raw_name));
                if !view_name.is_empty() {
                    let start_line = (i + 1) as u32;
                    let mut end = i;
                    let mut block = String::new();
                    let view_id = format!("db.{view_name}");
                    while end < lines.len() {
                        let l = lines[end];
                        extract_sql_refs_in_line(l, (end + 1) as u32, &view_id, Some(&view_name), &mut refs);
                        block.push_str(l);
                        block.push('\n');
                        if l.split("--").next().unwrap_or("").contains(';') {
                            break;
                        }
                        end += 1;
                    }
                    let end_line = (end.min(lines.len().saturating_sub(1)) + 1) as u32;
                    let contract = format!("view {view_name} {}", collapse_ws(&block));
                    symbols.push(make_symbol(
                        view_id,
                        SymbolKind::Class,
                        path,
                        start_line,
                        end_line,
                        &contract,
                        &block,
                    ));
                    i = end + 1;
                    continue;
                }
            }

            // `CREATE TYPE [IF NOT EXISTS] <name> AS ENUM (...)`
            if let Some(after_type) = strip_sql_prefix(rest, "TYPE") {
                let after_type = strip_sql_prefix(after_type, "IF NOT EXISTS").unwrap_or(after_type);
                let raw_name = after_type
                    .split(|c: char| c.is_whitespace() || c == '(')
                    .next()
                    .unwrap_or("");
                let type_name = strip_ident(raw_name.rsplit('.').next().unwrap_or(raw_name));
                if !type_name.is_empty() && after_type.to_ascii_uppercase().contains("AS ENUM") {
                    let start_line = (i + 1) as u32;
                    let mut end = i;
                    let mut block = String::new();
                    while end < lines.len() {
                        let l = lines[end];
                        block.push_str(l);
                        block.push('\n');
                        let c = l.split("--").next().unwrap_or("");
                        if c.contains(';') || c.contains(')') {
                            break;
                        }
                        end += 1;
                    }
                    let end_line = (end.min(lines.len().saturating_sub(1)) + 1) as u32;
                    let contract = format!("enum {type_name} {}", collapse_ws(&block));
                    symbols.push(make_symbol(
                        format!("db.{type_name}"),
                        SymbolKind::Class,
                        path,
                        start_line,
                        end_line,
                        &contract,
                        &block,
                    ));
                    i = end + 1;
                    continue;
                }
            }
        }

        // Plain SQL statement line (`SELECT ... FROM events`, `INSERT INTO events`, etc.)
        extract_sql_refs_in_line(clean, (i + 1) as u32, module, None, &mut refs);
        i += 1;
    }
    (symbols, refs)
}

fn is_prisma_scalar(ty: &str) -> bool {
    matches!(
        ty,
        "String" | "Int" | "BigInt" | "Float" | "Decimal" | "Boolean" | "DateTime" | "Json" | "Bytes" | "Unsupported"
    )
}

fn is_proto_scalar(ty: &str) -> bool {
    matches!(
        ty,
        "double"
            | "float"
            | "int32"
            | "int64"
            | "uint32"
            | "uint64"
            | "sint32"
            | "sint64"
            | "fixed32"
            | "fixed64"
            | "sfixed32"
            | "sfixed64"
            | "bool"
            | "string"
            | "bytes"
    )
}

fn extract_proto_rpc_types(member: &str) -> Vec<String> {
    // e.g. `rpc GetBook (stream BookReq) returns (BookResp);`
    let mut out = Vec::new();
    let mut rest = member;
    while let Some(lp) = rest.find('(') {
        let after = &rest[lp + 1..];
        let Some(rp) = after.find(')') else { break };
        let inside = after[..rp].trim();
        let ty = inside
            .strip_prefix("stream ")
            .unwrap_or(inside)
            .trim()
            .rsplit('.')
            .next()
            .unwrap_or("")
            .trim();
        if !ty.is_empty() && !is_proto_scalar(ty) {
            out.push(ty.to_owned());
        }
        rest = &after[rp + 1..];
    }
    out
}

fn extract_brace_blocks(
    path: &str,
    _module: &str,
    source: &str,
    prefix: &str,
    keywords: &[&str],
) -> (Vec<Symbol>, Vec<RawRef>) {
    let lines: Vec<&str> = source.lines().collect();
    let is_proto2 = prefix == "proto" && source.contains("\"proto2\"");
    let mut symbols = Vec::new();
    let mut refs = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i].split("//").next().unwrap_or("").trim();
        let mut matched: Option<(&str, &str)> = None;
        for &kw in keywords {
            if let Some(rest) = line.strip_prefix(kw)
                && rest.starts_with(char::is_whitespace)
            {
                let name = rest
                    .trim()
                    .split(|c: char| c.is_whitespace() || c == '{')
                    .next()
                    .unwrap_or("");
                if !name.is_empty() {
                    matched = Some((kw, name));
                    break;
                }
            }
        }
        if let Some((kw, name)) = matched {
            let start_line = (i + 1) as u32;
            let mut end = i;
            let mut depth = 0i32;
            let mut opened = false;
            let mut block = String::new();
            while end < lines.len() {
                let l = lines[end];
                block.push_str(l);
                block.push('\n');
                for ch in l.chars() {
                    if ch == '{' {
                        depth += 1;
                        opened = true;
                    } else if ch == '}' {
                        depth -= 1;
                    }
                }
                if opened && depth <= 0 {
                    break;
                }
                end += 1;
            }
            let end_line = (end.min(lines.len().saturating_sub(1)) + 1) as u32;
            let parent_id = format!("{prefix}.{name}");
            let mut member_contracts = Vec::new();
            let mut sig_params = Vec::new();
            for (offset, raw_line) in lines[i..=end.min(lines.len().saturating_sub(1))].iter().enumerate() {
                if offset == 0 {
                    continue;
                }
                let member = raw_line.split("//").next().unwrap_or("").trim();
                if member.is_empty() || member.starts_with('}') || member.starts_with("@@") {
                    continue;
                }
                let ln = (i + offset + 1) as u32;
                let (member_name, kind, sig_text) = if kw == "service" && member.starts_with("rpc ") {
                    let after = member["rpc ".len()..].trim();
                    let rpc_name = after
                        .split(|c: char| c.is_whitespace() || c == '(')
                        .next()
                        .unwrap_or("");
                    let rpc_from = format!("{parent_id}.{rpc_name}");
                    for ty in extract_proto_rpc_types(member) {
                        push_ref(&mut refs, &rpc_from, format!("proto.{ty}"), ln, member);
                    }
                    (rpc_name.to_owned(), SymbolKind::Method, collapse_ws(member))
                } else if kw == "enum" {
                    let val = member
                        .split(|c: char| c.is_whitespace() || c == '=' || c == ';')
                        .next()
                        .unwrap_or("");
                    (val.to_owned(), SymbolKind::Variable, collapse_ws(member))
                } else if prefix == "proto" {
                    // e.g. `optional string subtitle = 3;` or `repeated Book items = 2;`
                    let (lhs, rhs) = member.split_once('=').unwrap_or((member, ""));
                    let tag = rhs.trim().split(|c: char| !c.is_ascii_digit()).next().unwrap_or("");
                    let lhs_toks: Vec<&str> = lhs.split_whitespace().collect();
                    let fname = lhs_toks.last().copied().unwrap_or("");
                    let is_required = is_proto2 && lhs_toks.first().copied() == Some("required");
                    let ty_toks: Vec<&str> = lhs_toks
                        .iter()
                        .take(lhs_toks.len().saturating_sub(1))
                        .copied()
                        .filter(|t| !matches!(*t, "optional" | "required" | "repeated"))
                        .collect();
                    let raw_ty = ty_toks.join(" ");
                    let base_ty = raw_ty.rsplit('.').next().unwrap_or(&raw_ty).trim();
                    if !base_ty.is_empty()
                        && !is_proto_scalar(base_ty)
                        && !base_ty.starts_with("map<")
                        && base_ty.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                    {
                        push_ref(&mut refs, &parent_id, format!("proto.{base_ty}"), ln, member);
                    }
                    if !fname.is_empty() && kw == "message" {
                        let ann = if tag.is_empty() {
                            raw_ty.clone()
                        } else {
                            format!("{raw_ty}#{tag}")
                        };
                        sig_params.push(Param {
                            name: fname.to_owned(),
                            kind: ParamKind::KeywordOnly,
                            annotation: Some(ann),
                            default: if is_required { None } else { Some("optional".into()) },
                        });
                    }
                    (fname.to_owned(), SymbolKind::Variable, collapse_ws(member))
                } else {
                    // Prisma field: `email String @unique` or `author User @relation(...)`
                    let mut toks = member.split_whitespace();
                    let fname = toks.next().unwrap_or("");
                    let ftype = toks.next().unwrap_or("");
                    let base_ty = ftype.trim_end_matches('?').trim_end_matches("[]");
                    if !base_ty.is_empty()
                        && !is_prisma_scalar(base_ty)
                        && base_ty.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                        && base_ty != name
                    {
                        push_ref(&mut refs, &parent_id, format!("prisma.{base_ty}"), ln, member);
                    }
                    if !fname.is_empty() && !ftype.is_empty() && matches!(kw, "model" | "type") {
                        let is_opt = ftype.ends_with('?')
                            || ftype.ends_with("[]")
                            || member.contains("@default(")
                            || member.contains("@updatedAt")
                            || member.contains("@relation(");
                        sig_params.push(Param {
                            name: fname.to_owned(),
                            kind: ParamKind::KeywordOnly,
                            annotation: Some(ftype.to_owned()),
                            default: if is_opt { Some("optional".into()) } else { None },
                        });
                    }
                    (fname.to_owned(), SymbolKind::Variable, collapse_ws(member))
                };
                if !member_name.is_empty() {
                    member_contracts.push(sig_text.clone());
                    symbols.push(make_symbol(
                        format!("{parent_id}.{member_name}"),
                        kind,
                        path,
                        ln,
                        ln,
                        &sig_text,
                        &sig_text,
                    ));
                }
            }
            let contract = format!("{kw} {name} {{ {} }}", member_contracts.join("; "));
            let sig = (!sig_params.is_empty()).then_some(Signature {
                params: sig_params,
                ..Signature::default()
            });
            symbols.push(make_symbol_with_sig(
                parent_id,
                SymbolKind::Class,
                path,
                start_line,
                end_line,
                &contract,
                &block,
                sig,
            ));
            i = end + 1;
            continue;
        }
        i += 1;
    }
    (symbols, refs)
}

fn extract_schema_refs_in_text(source: &str, module: &str, refs: &mut Vec<RawRef>) {
    const NEEDLE: &str = "#/components/schemas/";
    for (idx, line) in source.lines().enumerate() {
        let mut rest = line;
        while let Some(pos) = rest.find(NEEDLE) {
            let after = &rest[pos + NEEDLE.len()..];
            let name: String = after
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .collect();
            if !name.is_empty() {
                push_ref(refs, module, format!("api.schema.{name}"), (idx + 1) as u32, line);
            }
            rest = after;
        }
    }
}

fn extract_openapi_json(path: &str, module: &str, source: &str) -> (Vec<Symbol>, Vec<RawRef>) {
    let Ok(val) = serde_json::from_str::<Value>(source) else {
        return (Vec::new(), Vec::new());
    };
    if val.get("openapi").is_none() && val.get("swagger").is_none() {
        return (Vec::new(), Vec::new());
    }
    let mut symbols = Vec::new();
    let mut refs = Vec::new();
    let lines: Vec<&str> = source.lines().collect();
    let find_line = |needle: &str| -> u32 {
        lines
            .iter()
            .position(|l| l.contains(needle))
            .map(|idx| (idx + 1) as u32)
            .unwrap_or(1)
    };
    if let Some(paths) = val.get("paths").and_then(Value::as_object) {
        for (route, methods) in paths {
            let Some(mobj) = methods.as_object() else { continue };
            for (method, spec) in mobj {
                let upper = method.to_ascii_uppercase();
                if !matches!(
                    upper.as_str(),
                    "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "OPTIONS" | "HEAD"
                ) {
                    continue;
                }
                let Some(id) = api_route_symbol_id(&upper, route) else {
                    continue;
                };
                let ln = find_line(&format!("\"{route}\""));
                let body = serde_json::to_string(spec).unwrap_or_default();
                let params = spec
                    .get("parameters")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|p| p.get("name").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                let norm = normalize_route_path(route).unwrap_or_else(|| "root".into());
                let norm_path = if norm == "root" {
                    "/".to_owned()
                } else {
                    format!("/{}", norm.replace('.', "/"))
                };
                let sig = format!("{upper} {norm_path} ({params})");
                if let Some(http_id) = route_symbol_id(&upper, route) {
                    push_ref(&mut refs, &id.0, http_id.0, ln, &sig);
                }
                symbols.push(make_symbol(id.0, SymbolKind::Function, path, ln, ln, &sig, &body));
            }
        }
    }
    if let Some(schemas) = val
        .get("components")
        .and_then(|c| c.get("schemas"))
        .and_then(Value::as_object)
    {
        for (name, schema) in schemas {
            let ln = find_line(&format!("\"{name}\""));
            let required: BTreeSet<&str> = schema
                .get("required")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let mut prop_names = Vec::new();
            let mut sig_params = Vec::new();
            if let Some(props) = schema.get("properties").and_then(Value::as_object) {
                for (pname, pspec) in props {
                    prop_names.push(pname.clone());
                    let ptype = pspec
                        .get("type")
                        .and_then(Value::as_str)
                        .or_else(|| pspec.get("$ref").and_then(Value::as_str))
                        .unwrap_or("any")
                        .to_owned();
                    sig_params.push(Param {
                        name: pname.clone(),
                        kind: ParamKind::KeywordOnly,
                        annotation: Some(ptype),
                        default: if required.contains(pname.as_str()) {
                            None
                        } else {
                            Some("optional".into())
                        },
                    });
                }
            }
            let sig_text = format!("schema {name} ({}; req: {:?})", prop_names.join(", "), required);
            let body = serde_json::to_string(schema).unwrap_or_default();
            let sig = (!sig_params.is_empty()).then_some(Signature {
                params: sig_params,
                ..Signature::default()
            });
            symbols.push(make_symbol_with_sig(
                format!("api.schema.{name}"),
                SymbolKind::Class,
                path,
                ln,
                ln,
                &sig_text,
                &body,
                sig,
            ));
        }
    }
    extract_schema_refs_in_text(source, module, &mut refs);
    (symbols, refs)
}

#[derive(Default)]
struct YamlSchemaAccum {
    start_line: u32,
    end_line: u32,
    required: BTreeSet<String>,
    props: BTreeMap<String, String>,
    raw_lines: Vec<String>,
}

fn flush_yaml_schema(path: &str, name: &str, acc: &YamlSchemaAccum, symbols: &mut Vec<Symbol>) {
    let prop_names: Vec<String> = acc.props.keys().cloned().collect();
    let sig_params: Vec<Param> = acc
        .props
        .iter()
        .map(|(pname, ptype)| Param {
            name: pname.clone(),
            kind: ParamKind::KeywordOnly,
            annotation: Some(ptype.clone()),
            default: if acc.required.contains(pname) {
                None
            } else {
                Some("optional".into())
            },
        })
        .collect();
    let sig_text = format!("schema {name} ({}; req: {:?})", prop_names.join(", "), acc.required);
    let body = acc.raw_lines.join("\n");
    let sig = (!sig_params.is_empty()).then_some(Signature {
        params: sig_params,
        ..Signature::default()
    });
    symbols.push(make_symbol_with_sig(
        format!("api.schema.{name}"),
        SymbolKind::Class,
        path,
        acc.start_line,
        acc.end_line.max(acc.start_line),
        &sig_text,
        &body,
        sig,
    ));
}

fn extract_openapi_yaml(path: &str, module: &str, source: &str) -> (Vec<Symbol>, Vec<RawRef>) {
    if !source.contains("openapi:") && !source.contains("swagger:") {
        return (Vec::new(), Vec::new());
    }
    let mut symbols = Vec::new();
    let mut refs = Vec::new();
    let mut section: Option<&str> = None;
    let mut cur_route: Option<String> = None;

    // `components.schemas.<Name>` state
    let mut in_schemas = false;
    let mut cur_schema: Option<(String, YamlSchemaAccum)> = None;
    let mut schema_sub: Option<&str> = None; // "required" | "properties"
    let mut cur_prop: Option<String> = None;

    for (idx, raw) in source.lines().enumerate() {
        let ln = (idx + 1) as u32;
        let line = raw.split('#').next().unwrap_or("");
        if line.trim().is_empty() {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        let trimmed = line.trim();
        if indent == 0 {
            if let Some((sname, acc)) = cur_schema.take() {
                flush_yaml_schema(path, &sname, &acc, &mut symbols);
            }
            section = match trimmed {
                "paths:" => Some("paths"),
                "components:" => Some("components"),
                _ => None,
            };
            cur_route = None;
            in_schemas = false;
            schema_sub = None;
            cur_prop = None;
            continue;
        }

        match section {
            Some("paths") => {
                if indent == 2 && trimmed.starts_with('/') && trimmed.ends_with(':') {
                    cur_route = Some(trimmed.trim_end_matches(':').to_owned());
                } else if indent == 4
                    && let Some(route) = &cur_route
                    && let Some(m) = trimmed.strip_suffix(':')
                {
                    let upper = m.to_ascii_uppercase();
                    if matches!(
                        upper.as_str(),
                        "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "OPTIONS" | "HEAD"
                    ) && let Some(id) = api_route_symbol_id(&upper, route)
                    {
                        let norm = normalize_route_path(route).unwrap_or_else(|| "root".into());
                        let norm_path = if norm == "root" {
                            "/".to_owned()
                        } else {
                            format!("/{}", norm.replace('.', "/"))
                        };
                        let sig = format!("{upper} {norm_path}");
                        if let Some(http_id) = route_symbol_id(&upper, route) {
                            push_ref(&mut refs, &id.0, http_id.0, ln, &sig);
                        }
                        symbols.push(make_symbol(id.0, SymbolKind::Function, path, ln, ln, &sig, &sig));
                    }
                }
            }
            Some("components") => {
                if indent == 2 {
                    if let Some((sname, acc)) = cur_schema.take() {
                        flush_yaml_schema(path, &sname, &acc, &mut symbols);
                    }
                    in_schemas = trimmed == "schemas:";
                    schema_sub = None;
                    cur_prop = None;
                } else if in_schemas && indent == 4 && trimmed.ends_with(':') {
                    if let Some((sname, acc)) = cur_schema.take() {
                        flush_yaml_schema(path, &sname, &acc, &mut symbols);
                    }
                    let sname = trimmed
                        .trim_end_matches(':')
                        .trim_matches('"')
                        .trim_matches('\'')
                        .to_owned();
                    cur_schema = Some((
                        sname,
                        YamlSchemaAccum {
                            start_line: ln,
                            end_line: ln,
                            raw_lines: vec![trimmed.to_owned()],
                            ..YamlSchemaAccum::default()
                        },
                    ));
                    schema_sub = None;
                    cur_prop = None;
                } else if let Some((_, ref mut acc)) = cur_schema {
                    acc.end_line = ln;
                    acc.raw_lines.push(trimmed.to_owned());
                    if indent == 6 {
                        cur_prop = None;
                        if trimmed == "required:" {
                            schema_sub = Some("required");
                        } else if trimmed == "properties:" {
                            schema_sub = Some("properties");
                        } else if let Some(rest) = trimmed.strip_prefix("required:") {
                            // Inline array: `required: [id, title]`
                            for item in rest.trim().trim_matches(|c| c == '[' || c == ']').split(',') {
                                let k = strip_ident(item);
                                if !k.is_empty() {
                                    acc.required.insert(k);
                                }
                            }
                            schema_sub = None;
                        } else {
                            schema_sub = None;
                        }
                    } else if indent == 8 {
                        if schema_sub == Some("required")
                            && let Some(item) = trimmed.strip_prefix("- ")
                        {
                            let k = strip_ident(item);
                            if !k.is_empty() {
                                acc.required.insert(k);
                            }
                        } else if schema_sub == Some("properties") && trimmed.ends_with(':') {
                            let pname = trimmed
                                .trim_end_matches(':')
                                .trim_matches('"')
                                .trim_matches('\'')
                                .to_owned();
                            acc.props.entry(pname.clone()).or_insert_with(|| "any".into());
                            cur_prop = Some(pname);
                        }
                    } else if indent >= 10
                        && schema_sub == Some("properties")
                        && let Some(ref pname) = cur_prop
                    {
                        if let Some(ty) = trimmed.strip_prefix("type:") {
                            acc.props.insert(pname.clone(), ty.trim().to_owned());
                        } else if let Some(r) = trimmed.strip_prefix("$ref:") {
                            acc.props.insert(pname.clone(), r.trim().to_owned());
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if let Some((sname, acc)) = cur_schema.take() {
        flush_yaml_schema(path, &sname, &acc, &mut symbols);
    }
    extract_schema_refs_in_text(source, module, &mut refs);
    (symbols, refs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_sql_prisma_proto_and_openapi_contracts() {
        let sql = r#"
CREATE TABLE users (
  id UUID PRIMARY KEY,
  email TEXT NOT NULL UNIQUE,
  role VARCHAR(32) NOT NULL DEFAULT 'member'
);
CREATE VIEW active_users AS SELECT id, email FROM users;
CREATE TYPE user_role AS ENUM ('member', 'admin');
"#;
        let idx_sql = index_file("migrations/001_init.sql", sql).unwrap();
        assert!(idx_sql.symbols.iter().any(|s| s.id.0 == "db.users"));
        assert!(idx_sql.symbols.iter().any(|s| s.id.0 == "db.users.email"));
        assert!(idx_sql.symbols.iter().any(|s| s.id.0 == "db.active_users"));
        assert!(idx_sql.symbols.iter().any(|s| s.id.0 == "db.user_role"));
        assert!(idx_sql.refs.iter().any(|r| r.chain == vec!["db.users"]));

        let prisma = r#"
model Task {
  id        String @id
  clientId  String?
  priority  String
  owner     User @relation(fields: [ownerId], references: [id])
  ownerId   Int
}
"#;
        let idx_prisma = index_file("prisma/schema.prisma", prisma).unwrap();
        assert!(idx_prisma.symbols.iter().any(|s| s.id.0 == "prisma.Task"));
        assert!(idx_prisma.symbols.iter().any(|s| s.id.0 == "prisma.Task.clientId"));
        assert!(idx_prisma.refs.iter().any(|r| r.chain == vec!["prisma.User"]));

        let proto = r#"
message DispatchRequest {
  string task_id = 1;
  int32 eta_minutes = 2;
}
service Dispatcher {
  rpc Assign (DispatchRequest) returns (DispatchReply);
}
"#;
        let idx_proto = index_file("proto/dispatch.proto", proto).unwrap();
        assert!(
            idx_proto
                .symbols
                .iter()
                .any(|s| s.id.0 == "proto.DispatchRequest.eta_minutes")
        );
        assert!(idx_proto.symbols.iter().any(|s| s.id.0 == "proto.Dispatcher.Assign"));
        assert!(idx_proto.refs.iter().any(|r| r.chain == vec!["proto.DispatchRequest"]));

        let openapi = r#"{
  "openapi": "3.1.0",
  "paths": {
    "/tasks/{id}": {
      "post": { "parameters": [{ "name": "id" }] }
    }
  },
  "components": {
    "schemas": {
      "Task": { "properties": { "id": {"type": "string"}, "title": {"type": "string"} }, "required": ["id"] }
    }
  }
}"#;
        let idx_api = index_file("api/openapi.json", openapi).unwrap();
        assert!(idx_api.symbols.iter().any(|s| s.id.0 == "api.POST.tasks.{}"));
        assert!(idx_api.symbols.iter().any(|s| s.id.0 == "api.schema.Task"));
    }

    #[test]
    fn extracts_openapi_yaml_schemas_and_refs() {
        let yaml = r#"openapi: 3.0.3
paths:
  /api/books/{id}:
    get:
      responses:
        '200':
          content:
            application/json:
              schema:
                $ref: '#/components/schemas/Book'
components:
  schemas:
    Book:
      type: object
      required:
        - id
      properties:
        id:
          type: integer
        subtitle:
          type: string
"#;
        let idx = index_file("openapi.yaml", yaml).unwrap();
        assert!(idx.symbols.iter().any(|s| s.id.0 == "api.GET.api.books.{}"));
        let book = idx.symbols.iter().find(|s| s.id.0 == "api.schema.Book").unwrap();
        let sig = book.contract.signature.as_ref().unwrap();
        assert_eq!(sig.params.len(), 2);
        assert!(idx.refs.iter().any(|r| r.chain == vec!["api.schema.Book"]));
    }
}

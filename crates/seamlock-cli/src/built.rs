//! What an agent built, in the terms a teammate cares about: the tables and
//! columns, HTTP routes and public functions/classes its finished work adds or
//! changes, with their signatures. Computed from the code itself (the files
//! its branch changed, indexed at the base and at its head), so it is exact
//! and needs nothing from the agent.

use std::collections::{BTreeMap, BTreeSet};

use seamlock_git::Repo;
use seamlock_lang::FileIndex;

/// The new or changed things one agent's work adds.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Built {
    /// `dishes (new)`, `events (+capacity, +location)`.
    pub tables: Vec<String>,
    /// `POST /api/events/{}/dishes`.
    pub routes: Vec<String>,
    /// Public functions and classes with their signatures; changed ones say so.
    pub code: Vec<String>,
    /// The non-test files the work changed (to tell the agents editing them).
    pub files: Vec<String>,
}

impl Built {
    /// Every item, for telling one agent's work from another's.
    pub fn items(&self) -> Vec<String> {
        self.tables
            .iter()
            .chain(&self.routes)
            .chain(&self.code)
            .cloned()
            .collect()
    }

    /// Without what `earlier` (teammates who finished before) already built:
    /// their work reaches this agent's tree through combines and hand-offs.
    pub fn without(mut self, earlier: &std::collections::BTreeSet<String>) -> Built {
        for v in [&mut self.tables, &mut self.routes, &mut self.code] {
            v.retain(|i| !earlier.contains(i));
        }
        self
    }

    /// Add `other`'s items (an interactive session finishes every turn).
    pub fn extend(&mut self, other: &Built) {
        for (mine, theirs) in [
            (&mut self.tables, &other.tables),
            (&mut self.routes, &other.routes),
            (&mut self.code, &other.code),
        ] {
            for i in theirs {
                if !mine.contains(i) {
                    mine.push(i.clone());
                }
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.tables.is_empty() && self.routes.is_empty() && self.code.is_empty()
    }

    /// One line per kind, each list cut to `max` items.
    pub fn lines(&self, max: usize) -> Vec<String> {
        let cut = |v: &[String]| {
            let mut s = v.iter().take(max).cloned().collect::<Vec<_>>().join(" · ");
            if v.len() > max {
                s.push_str(&format!(" · +{} more", v.len() - max));
            }
            s
        };
        let mut out = Vec::new();
        if !self.tables.is_empty() {
            out.push(format!("tables: {}", cut(&self.tables)));
        }
        if !self.routes.is_empty() {
            out.push(format!("routes: {}", cut(&self.routes)));
        }
        if !self.code.is_empty() {
            out.push(format!("code: {}", cut(&self.code)));
        }
        out
    }
}

/// What `head` adds or changes relative to `base`, from the files it changed.
pub fn built_between(repo: &Repo, base: &str, head: &str) -> Built {
    if base == head {
        return Built::default();
    }
    let files: Vec<String> = repo
        .changed_files(base, head)
        .unwrap_or_default()
        .into_iter()
        .map(|c| c.path)
        .filter(|p| seamlock_lang::is_supported_path(p) && !is_test_path(p))
        .collect();
    // Nothing, or too much to summarise cheaply (a long session's whole history).
    if files.is_empty() || files.len() > 300 {
        return Built::default();
    }
    let index = |rev: &str| -> BTreeMap<String, FileIndex> {
        let present: Vec<String> = repo
            .list_files(rev)
            .unwrap_or_default()
            .into_iter()
            .filter(|p| files.contains(p))
            .collect();
        repo.read_files(rev, &present)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(p, src)| crate::index_source(&p, &src).ok().map(|f| (p, f)))
            .collect()
    };
    let mut b = built_from(&index(base), &index(head));
    b.files = files;
    b
}

/// The digest from two indexes of the same files (before and after).
pub fn built_from(before: &BTreeMap<String, FileIndex>, after: &BTreeMap<String, FileIndex>) -> Built {
    let old: BTreeMap<String, (String, String)> = before
        .values()
        .flat_map(|f| f.symbols.iter())
        .map(|s| {
            (
                s.id.0.clone(),
                (s.contract.digest.0.clone(), s.contract.display.clone()),
            )
        })
        .collect();
    let mut b = Built::default();
    let mut columns: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut new_tables: BTreeSet<String> = BTreeSet::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for s in after.values().flat_map(|f| f.symbols.iter()) {
        let id = s.id.0.as_str();
        if !seen.insert(id.to_owned()) {
            continue;
        }
        let changed = match old.get(id) {
            None => Some(false),
            Some((digest, _)) if *digest != s.contract.digest.0 => Some(true),
            Some(_) => None,
        };
        let Some(changed) = changed else { continue };
        if let Some(rest) = id.strip_prefix("db.") {
            let parts: Vec<&str> = rest.split('.').collect();
            match parts.as_slice() {
                [table] if is_name(table) => {
                    if !changed {
                        new_tables.insert((*table).to_owned());
                    }
                    columns.entry((*table).to_owned()).or_default();
                }
                [table, col] if is_name(table) && is_name(col) && !changed => {
                    columns
                        .entry((*table).to_owned())
                        .or_default()
                        .insert((*col).to_owned());
                }
                _ => {}
            }
        } else if let Some(rest) = id.strip_prefix("http.") {
            if let Some((method, path)) = rest.split_once('.')
                && method.chars().all(|c| c.is_ascii_uppercase())
            {
                let route = format!("{method} /{}", path.replace('.', "/"));
                b.routes
                    .push(if changed { format!("{route} (changed)") } else { route });
            }
        } else if is_public(id) && !s.contract.display.is_empty() && !is_test_path(&s.path) {
            let sig = one_line(&s.contract.display, 90);
            b.code.push(if changed { format!("{sig} (changed)") } else { sig });
        }
    }
    for (table, cols) in columns {
        if new_tables.contains(&table) {
            b.tables.push(format!("{table} (new)"));
        } else if !cols.is_empty() {
            let added: Vec<String> = cols.iter().map(|c| format!("+{c}")).collect();
            b.tables.push(format!("{table} ({})", added.join(", ")));
        }
    }
    b
}

fn is_name(s: &str) -> bool {
    !s.is_empty()
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !s.starts_with(|c: char| c.is_ascii_digit())
}

/// Not private (`_helper`) and not a constant (`DIET_TAGS`): what a teammate
/// would call.
fn is_public(id: &str) -> bool {
    let last = id.rsplit('.').next().unwrap_or(id);
    is_name(last) && !last.starts_with('_') && last.chars().any(|c| c.is_ascii_lowercase())
}

fn is_test_path(p: &str) -> bool {
    let p = p.to_ascii_lowercase();
    let file = p.rsplit('/').next().unwrap_or(&p);
    p.starts_with("tests/")
        || p.contains("/tests/")
        || p.contains("/test/")
        || p.contains("__tests__")
        || file.starts_with("test_")
        || file.contains(".test.")
        || file.contains(".spec.")
        || file.ends_with("_test.go")
}

fn one_line(s: &str, max: usize) -> String {
    let s: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let s = s
        .trim_start_matches("export ")
        .trim_start_matches("async ")
        .trim_end_matches(':')
        .to_owned();
    if s.chars().count() > max {
        format!("{}…", s.chars().take(max).collect::<String>())
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idx(files: &[(&str, &str)]) -> BTreeMap<String, FileIndex> {
        files
            .iter()
            .map(|(p, src)| ((*p).to_owned(), crate::index_source(p, src).unwrap()))
            .collect()
    }

    #[test]
    fn a_feature_reads_as_its_tables_routes_and_functions() {
        let before = idx(&[
            (
                "db/schema.sql",
                "CREATE TABLE events (id INTEGER PRIMARY KEY, title TEXT);\n",
            ),
            ("server/dishes.py", ""),
            (
                "web/js/api.js",
                "export function listEvents() { return fetch('/api/events'); }\n",
            ),
        ]);
        let after = idx(&[
            (
                "db/schema.sql",
                "CREATE TABLE events (id INTEGER PRIMARY KEY, title TEXT, capacity INTEGER);\n\
                 CREATE TABLE dishes (id INTEGER PRIMARY KEY, event_id INTEGER, name TEXT);\n",
            ),
            (
                "server/dishes.py",
                "def register(app, conn):\n    @app.post(\"/api/events/{event_id}/dishes\")\n    def add(req, event_id):\n        return 1\n\n\ndef _helper():\n    pass\n\n\nCATEGORIES = 1\n",
            ),
            (
                "web/js/api.js",
                "export function listEvents(params = {}) { return fetch('/api/events'); }\n\
                 export function addDish(eventId, dish) { return fetch(`/api/events/${eventId}/dishes`); }\n",
            ),
        ]);
        let b = built_from(&before, &after);
        assert!(b.tables.contains(&"dishes (new)".to_owned()), "{b:?}");
        assert!(b.tables.contains(&"events (+capacity)".to_owned()), "{b:?}");
        assert!(b.routes.iter().any(|r| r.starts_with("POST /api/events/")), "{b:?}");
        assert!(b.code.iter().any(|c| c.contains("addDish(eventId, dish)")), "{b:?}");
        assert!(
            b.code
                .iter()
                .any(|c| c.contains("listEvents(params") && c.ends_with("(changed)")),
            "{b:?}"
        );
        assert!(
            !b.code.iter().any(|c| c.contains("_helper") || c.contains("CATEGORIES")),
            "{b:?}"
        );
        let lines = b.lines(8);
        assert!(lines[0].starts_with("tables: "), "{lines:?}");
    }

    #[test]
    fn tests_are_not_part_of_what_was_built() {
        assert!(is_test_path("tests/test_dishes.py"));
        assert!(is_test_path("web/tests/dishes.test.mjs"));
        assert!(!is_test_path("server/dishes.py"));
    }
}

#[cfg(test)]
mod attribution_tests {
    use super::Built;

    #[test]
    fn a_teammates_earlier_work_is_not_claimed_again() {
        let b = Built {
            tables: vec!["guests (new)".into(), "dishes (+diet)".into()],
            routes: vec!["POST /api/events/{}/rsvp".into()],
            code: vec!["def parse_diet(value)".into()],
            ..Default::default()
        };
        let earlier = ["guests (new)", "POST /api/events/{}/rsvp"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let mine = b.without(&earlier);
        assert_eq!(
            mine.items(),
            vec!["dishes (+diet)".to_owned(), "def parse_diet(value)".to_owned()]
        );
    }
}

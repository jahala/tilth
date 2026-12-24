//! Sibling members: the fields and methods of a definition's parent type
//! that the definition reaches through `self`, `this` or its Go receiver.

use streaming_iterator::StreamingIterator;

use crate::lang::outline_language;
use crate::lang::spec::OwnObject;
use crate::lang::table::spec;
use crate::lang::treesitter::compiled_query;
use crate::outline::outline_entries;
use crate::parsed::Parsed;
use crate::types::{OutlineEntry, OutlineKind};

/// A sibling field or method resolved from the same parent struct/class/impl.
#[derive(Debug, Clone)]
pub struct ResolvedSibling {
    /// The name it is declared with.
    pub name: String,
    pub(crate) kind: OutlineKind,
    /// Its signature, or its name when it has none.
    pub signature: String,
    /// The 1-based line its definition starts on.
    pub start_line: u32,
    /// The 1-based line its definition ends on, inclusive.
    pub end_line: u32,
}

/// The members of the parent of the definition starting on `line` that the
/// lines `range` (1-indexed, inclusive) reference, methods first, then by
/// name. Empty when the definition has no parent.
#[must_use]
pub fn resolve_siblings(parsed: &Parsed, line: u32, range: (u32, u32)) -> Vec<ResolvedSibling> {
    let entries = outline_entries(parsed);
    let Some(parent) = entries
        .iter()
        .find(|entry| entry.children.iter().any(|c| c.start_line == line))
    else {
        return Vec::new();
    };
    resolve(&references(parsed, range), &parent.children)
}

/// The member names accessed through the language's own object within
/// `range`, sorted and deduplicated.
fn references(parsed: &Parsed, (start, end): (u32, u32)) -> Vec<String> {
    let lang = parsed.lang();
    let (Some(grammar), Some(rules)) = (outline_language(lang), &spec(lang).siblings) else {
        return Vec::new();
    };
    let Some(query) = compiled_query(&grammar, rules.query) else {
        return Vec::new();
    };
    let Some(ref_idx) = query.capture_index_for_name("ref") else {
        return Vec::new();
    };
    // Where the query captures the `@obj` a member is accessed on, only the
    // language's own object counts: `self.x`, not `other.x`.
    let own = match rules.own {
        OwnObject::InQuery => None,
        OwnObject::Named(name) => Some(name.to_owned()),
        OwnObject::Receiver(name) => match name(parsed.root(), parsed.text()) {
            // A file with no method has no receiver to reach a member through.
            None => return Vec::new(),
            receiver => receiver,
        },
    };
    let obj_idx = query.capture_index_for_name("obj");

    let bytes = parsed.text().as_bytes();
    let mut cursor = tree_sitter::QueryCursor::new();
    let mut matches = cursor.matches(query, parsed.root(), bytes);
    let mut names = Vec::new();
    while let Some(m) = matches.next() {
        if let (Some(own), Some(obj_idx)) = (&own, obj_idx) {
            let on_own = m
                .captures()
                .iter()
                .any(|c| c.index == obj_idx && c.node.utf8_text(bytes).is_ok_and(|t| t == own));
            if !on_own {
                continue;
            }
        }
        for cap in m.captures().iter().filter(|c| c.index == ref_idx) {
            let line = cap.node.start_position().row as u32 + 1;
            if (start..=end).contains(&line) {
                if let Ok(text) = cap.node.utf8_text(bytes) {
                    names.push(text.to_owned());
                }
            }
        }
    }
    names.sort();
    names.dedup();
    names
}

/// The first child of the parent named by each of `names`, methods first,
/// then by name.
fn resolve(names: &[String], children: &[OutlineEntry]) -> Vec<ResolvedSibling> {
    let mut resolved: Vec<ResolvedSibling> = names
        .iter()
        .filter_map(|name| children.iter().find(|child| child.name == *name))
        .map(|child| ResolvedSibling {
            name: child.name.clone(),
            kind: child.kind,
            signature: child
                .signature
                .clone()
                .unwrap_or_else(|| child.name.clone()),
            start_line: child.start_line,
            end_line: child.end_line,
        })
        .collect();
    resolved.sort_by(|a, b| {
        let a_is_fn = matches!(a.kind, OutlineKind::Function);
        let b_is_fn = matches!(b.kind, OutlineKind::Function);
        b_is_fn.cmp(&a_is_fn).then_with(|| a.name.cmp(&b.name))
    });
    resolved
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Lang;

    fn child(kind: OutlineKind, name: &str, sig: Option<&str>, line: u32) -> OutlineEntry {
        OutlineEntry {
            kind,
            name: name.to_string(),
            start_line: line,
            end_line: line,
            signature: sig.map(str::to_string),
            children: Vec::new(),
            doc: None,
            bodiless: false,
            local_name: None,
        }
    }

    /// The sibling names of the method `method` in `src`, found as a search
    /// hit finds them: by the method's first line and its range.
    fn siblings_of(src: &str, lang: Lang, method: &str) -> Vec<String> {
        let parsed = Parsed::new(src.to_owned(), lang).unwrap();
        let entries = outline_entries(&parsed);
        let def = entries
            .iter()
            .flat_map(|e| std::iter::once(e).chain(&e.children))
            .find(|e| e.name == method)
            .unwrap();
        resolve_siblings(&parsed, def.start_line, (def.start_line, def.end_line))
            .into_iter()
            .map(|s| s.name)
            .collect()
    }

    #[test]
    fn rust_siblings_are_the_self_members_a_method_uses() {
        let src = "struct S { a: u32, b: u32 }\n\nimpl S {\n    fn get(&self) -> u32 {\n        self.a + self.helper()\n    }\n\n    fn helper(&self) -> u32 {\n        self.b\n    }\n}\n";
        assert_eq!(siblings_of(src, Lang::Rust, "get"), ["helper"]);
    }

    #[test]
    fn python_siblings_count_self_and_not_another_object() {
        let src = "class C:\n    def run(self, other):\n        self.step()\n        other.halt()\n\n    def step(self):\n        pass\n\n    def halt(self):\n        pass\n";
        assert_eq!(siblings_of(src, Lang::Python, "run"), ["step"]);
    }

    /// `this` is no keyword to the Scala grammar, so the rule compares it.
    #[test]
    fn scala_siblings_count_this_and_not_another_object() {
        let src = "class C {\n  def run(other: C): Unit = {\n    this.step()\n    other.halt()\n  }\n\n  def step(): Unit = {}\n\n  def halt(): Unit = {}\n}\n";
        assert_eq!(siblings_of(src, Lang::Scala, "run"), ["step"]);
    }

    #[test]
    fn go_member_references_go_through_the_receiver() {
        let src = "package p\n\ntype S struct{}\n\nfunc (s *S) Run(o *S) {\n\ts.step()\n\to.halt()\n}\n\nfunc (s *S) step() {}\n\nfunc (s *S) halt() {}\n";
        let parsed = Parsed::new(src.to_owned(), Lang::Go).unwrap();
        assert_eq!(references(&parsed, (5, 8)), ["step"]);
    }

    #[test]
    fn a_top_level_function_has_no_siblings() {
        let src = "fn free() -> u32 {\n    1\n}\n\nstruct S;\n\nimpl S {\n    fn m(&self) -> u32 {\n        free()\n    }\n}\n";
        assert_eq!(siblings_of(src, Lang::Rust, "free"), Vec::<String>::new());
    }

    #[test]
    fn a_method_resolves_against_its_own_parent_only() {
        let src = "struct A;\nstruct B;\n\nimpl A {\n    fn shared(&self) {}\n}\n\nimpl B {\n    fn run(&self) {\n        self.shared();\n    }\n}\n";
        assert_eq!(siblings_of(src, Lang::Rust, "run"), Vec::<String>::new());
    }

    #[test]
    fn resolve_copies_matched_child_fields() {
        let children = vec![child(
            OutlineKind::Function,
            "helper",
            Some("fn helper(&self)"),
            42,
        )];
        let resolved = resolve(&["helper".to_string()], &children);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].name, "helper");
        assert_eq!(resolved[0].kind, OutlineKind::Function);
        assert_eq!(resolved[0].signature, "fn helper(&self)");
        assert_eq!(resolved[0].start_line, 42);
        assert_eq!(resolved[0].end_line, 42);
    }

    #[test]
    fn resolve_falls_back_to_name_when_signature_missing() {
        let children = vec![child(OutlineKind::Property, "count", None, 10)];
        let resolved = resolve(&["count".to_string()], &children);
        assert_eq!(resolved[0].signature, "count");
    }

    #[test]
    fn resolve_skips_names_with_no_matching_child() {
        let children = vec![child(OutlineKind::Function, "known", None, 5)];
        let resolved = resolve(&["known".to_string(), "unknown".to_string()], &children);
        assert_eq!(
            resolved.len(),
            1,
            "unmatched name must not appear: {resolved:?}"
        );
        assert_eq!(resolved[0].name, "known");
    }

    #[test]
    fn resolve_orders_functions_before_fields() {
        // Fields listed first in the input; functions must still sort first.
        let children = vec![
            child(OutlineKind::Property, "z_field", None, 1),
            child(OutlineKind::Function, "a_method", None, 2),
        ];
        let resolved = resolve(&["z_field".to_string(), "a_method".to_string()], &children);
        let names: Vec<&str> = resolved.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["a_method", "z_field"]);
    }

    #[test]
    fn resolve_breaks_ties_alphabetically_within_kind() {
        let children = vec![
            child(OutlineKind::Function, "zeta", None, 1),
            child(OutlineKind::Function, "alpha", None, 2),
            child(OutlineKind::Function, "mid", None, 3),
        ];
        let resolved = resolve(
            &["zeta".to_string(), "alpha".to_string(), "mid".to_string()],
            &children,
        );
        let names: Vec<&str> = resolved.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "mid", "zeta"]);
    }

    #[test]
    fn resolve_keeps_every_match_for_the_footer_to_count() {
        let children: Vec<OutlineEntry> = (0..9)
            .map(|i| child(OutlineKind::Function, &format!("m{i}"), None, i))
            .collect();
        let names: Vec<String> = children.iter().map(|c| c.name.clone()).collect();
        assert_eq!(resolve(&names, &children).len(), 9);
    }
}

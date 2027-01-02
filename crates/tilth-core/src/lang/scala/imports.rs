//! How Scala names other modules: `import` paths and selectors, and package
//! clauses.

use tree_sitter::Node;

use crate::lang::import_rules::{
    Binding, Import, ImportRules, Members, Package, Reference, Statements, ancestors, compact,
    is_under, join_path, last_name, module_by_stem, text,
};

pub(crate) const IMPORTS: ImportRules = ImportRules {
    statements: Statements::Tree {
        outlined: &["import_declaration"],
        query: "(import_declaration) @statement",
        max_depth: None,
        read,
    },
    is_external: |_| true,
    resolver: None,
    module_name: module_by_stem,
    around: None,
    opens: &["package", "package object"],
    package: Some(Package {
        around: chained_packages,
        members: Members::Jvm,
        root: None,
        continues: |_, _| false,
        // Only a definition in the same file is.
        is_before_globs: false,
    }),
    names_type: Some(names_type),
    program_wide: None,
    reexports: None,
    private_names: None,
    unexported: None,
    prototypes: None,
};

/// `import a.b, c.d` gives two paths; `import a.{b, c => d}` gives `a.b` and
/// `a.c`; a wildcard keeps its `_`.
fn read(node: Node, src: &str, out: &mut Vec<Reference>) {
    /// Close the path read so far; a path that ended in selectors or a
    /// wildcard has already given its imports.
    fn flush(
        statement: Node,
        start: Node,
        path: &mut String,
        selected: &mut bool,
        out: &mut Vec<Reference>,
    ) {
        let stem = path.trim_end_matches('.');
        if !*selected && !stem.is_empty() {
            let bindings = vec![last_name(stem, ".")];
            out.push(Import::new(statement, start, stem.to_string(), bindings).into());
        }
        path.clear();
        *selected = false;
    }

    let mut path = String::new();
    let mut start = node;
    let mut selected = false;
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "import" => {}
            "," => flush(node, start, &mut path, &mut selected, out),
            "namespace_selectors" => {
                let stem = path.trim_end_matches('.');
                let mut members = child.walk();
                for member in child.named_children(&mut members) {
                    if !member.kind().ends_with("comment") {
                        out.push(selector(node, stem, member, src).into());
                    }
                }
                selected = true;
            }
            "namespace_wildcard" | "as_renamed_identifier" => {
                out.push(selector(node, path.trim_end_matches('.'), child, src).into());
                selected = true;
            }
            kind if kind.ends_with("comment") => {}
            _ => {
                if path.is_empty() {
                    start = child;
                }
                path.push_str(&compact(child, src));
            }
        }
    }
    flush(node, start, &mut path, &mut selected, out);
}

/// The import of one selector of `statement` under `stem`: `b` binds `b`, a
/// rename `b => c` or `b as c` binds `c` and a hiding `b => _` nothing, and
/// a wildcard (`_`, `*`, `given`) every name.
fn selector(statement: Node, stem: &str, member: Node, src: &str) -> Import {
    let (name, bindings) = match member.kind() {
        "namespace_wildcard" => ("_".to_string(), vec![Binding::Glob]),
        "arrow_renamed_identifier" | "as_renamed_identifier" => {
            let name = member
                .child_by_field_name("name")
                .map(|name| compact(name, src))
                .unwrap_or_default();
            let bindings = member
                .child_by_field_name("alias")
                .filter(|alias| alias.kind() != "wildcard")
                .map(|alias| Binding::source(text(alias, src)))
                .into_iter()
                .collect();
            (name, bindings)
        }
        _ => {
            let name = compact(member, src);
            let bindings = vec![last_name(&name, ".")];
            (name, bindings)
        }
    };
    Import::new(statement, member, join_path(stem, &name, "."), bindings)
}

/// The packages of the clauses around `node`, which chain: after `package a`
/// and `package b`, code is in `a.b` and uses the names of `a` too, where
/// `package a.b` alone gives it those of `a.b`. A clause with a body is around
/// that alone, and any other around all that follows it.
fn chained_packages(node: Node, src: &str) -> Vec<String> {
    let mut around = vec![String::new()];
    let mut path: Vec<Node> = ancestors(node).collect();
    path.reverse();
    let inside = path.iter().skip(1).copied().chain([node]);
    for (outer, inner) in path.iter().zip(inside) {
        let mut cursor = outer.walk();
        let clauses = outer.named_children(&mut cursor).filter(|clause| {
            clause.kind() == "package_clause"
                && if clause.child_by_field_name("body").is_some() {
                    *clause == inner
                } else {
                    clause.start_byte() < inner.start_byte()
                }
        });
        for clause in clauses {
            if let Some(name) = clause.child_by_field_name("name") {
                around.insert(0, join_path(&around[0], &compact(name, src), "."));
            }
        }
    }
    if around.len() > 1 {
        // Code in a package does not see the names outside of any.
        around.pop();
    }
    around
}

/// A type has a kind of its own where only a type can stand. An `object` is a
/// value too, so every other name that declares nothing may be a type's.
fn names_type(node: Node, _: &str) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    match (node.kind(), parent.kind()) {
        ("type_identifier", around) => {
            around != "type_definition" || !is_under(parent, "name", node)
        }
        ("identifier", "identifiers" | "package_identifier" | "self_type") => false,
        ("identifier", "val_definition" | "var_definition") => !is_under(parent, "pattern", node),
        // `f(name = 1)`
        ("identifier", "assignment_expression") => !is_under(parent, "left", node),
        ("identifier", _) => !is_under(parent, "name", node),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsed::parse;
    use crate::test_imports::{assert_binds, whole};
    use crate::types::Lang;

    #[test]
    fn scala_imports_bind_selectors_renames_and_wildcards() {
        let scala = "import a.b, c.d\n\
                     import e.{f, g => h, i => _, _}\n\
                     import j.*\n\
                     import k.l as m\n";
        assert_binds(
            scala,
            Lang::Scala,
            &[
                ("a.b", vec![whole("b")]),
                ("c.d", vec![whole("d")]),
                ("e.f", vec![whole("f")]),
                ("e.g", vec![whole("h")]),
                ("e.i", vec![]),
                ("e._", vec![Binding::Glob]),
                ("j._", vec![Binding::Glob]),
                ("k.l", vec![whole("m")]),
            ],
        );
    }

    /// A package block is around what it holds, inside those around it.
    #[test]
    fn a_scala_definition_is_in_the_packages_around_it() {
        for (content, packages) in [
            ("package a.b {\n  object X\n}\n", &["a.b"][..]),
            ("package a\npackage b\nobject X\n", &["a.b", "a"]),
            ("package a { object Y }\npackage b { object X }\n", &["b"]),
            ("package a { object X }\npackage b { object Y }\n", &["a"]),
            ("object X\n", &[""]),
        ] {
            let parsed = parse(content, Lang::Scala);
            let at = content.find('X').unwrap();
            let node = parsed.root().descendant_for_byte_range(at, at).unwrap();
            assert_eq!(chained_packages(node, content), packages, "{content:?}");
        }
    }
}

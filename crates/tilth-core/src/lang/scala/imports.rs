//! How Scala names other modules: `import` paths and selectors, and package
//! clauses.

use tree_sitter::Node;

use crate::lang::import_rules::{
    compact, join_path, last_name, module_by_stem, source_by_shape, text, Binding, Import,
    ImportRules, Members, Package, Reference, Statements,
};

pub(crate) const IMPORTS: ImportRules = ImportRules {
    statements: Statements::Tree {
        outlined: &["import_declaration"],
        query: "(import_declaration) @statement",
        max_depth: None,
        read,
    },
    is_line: |line| line.starts_with("import "),
    is_external: |_| true,
    source_in: source_by_shape,
    resolver: None,
    module_name: module_by_stem,
    package: Some(Package {
        declared: chained_package,
        members: Members::Jvm,
    }),
    reexports: None,
    private_names: None,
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

/// The package a file's clauses declare, which chain: `package a` then
/// `package b` is `a.b`. `None` for a file that holds more than one package
/// block.
fn chained_package(root: Node, src: &str) -> Option<String> {
    let mut cursor = root.walk();
    let clauses = root
        .named_children(&mut cursor)
        .filter(|n| n.kind() == "package_clause");
    let mut package = String::new();
    let mut closed = false;
    for clause in clauses {
        // A clause with a body holds its package; a clause after it
        // opens another one.
        if closed {
            return None;
        }
        let name = clause.child_by_field_name("name")?;
        package = join_path(&package, &compact(name, src), ".");
        closed = clause.child_by_field_name("body").is_some();
    }
    (!package.is_empty()).then_some(package)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::imports::declared_package;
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

    /// A package block holds its package, and a file of two blocks is in no
    /// one package.
    #[test]
    fn a_scala_file_declares_at_most_one_package() {
        let package = |content: &str| declared_package(&parse(content, Lang::Scala));
        assert_eq!(
            package("package a.b {\n  object X\n}\n").as_deref(),
            Some("a.b")
        );
        assert_eq!(
            package("package a\npackage b\nobject X\n").as_deref(),
            Some("a.b")
        );
        assert_eq!(
            package("package a { object X }\npackage b { object Y }\n"),
            None
        );
    }
}

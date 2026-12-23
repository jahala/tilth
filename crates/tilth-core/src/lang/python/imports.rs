//! How Python names other modules: `import` and `from … import`.

use tree_sitter::Node;

use crate::lang::import_rules::{
    compact, text, Binding, Import, ImportRules, Reference, Statements,
};

pub(crate) const IMPORTS: ImportRules = ImportRules {
    statements: Statements::Tree {
        query: "[(import_statement) (import_from_statement) (future_import_statement)] @statement",
        max_depth: None,
        read,
    },
    is_line: |line| line.starts_with("import ") || line.starts_with("from "),
    is_external: |source| !source.starts_with('.'),
    package: None,
};

fn read(node: Node, src: &str, out: &mut Vec<Reference>) {
    match node.kind() {
        "import_from_statement" => {
            if let Some(module) = node.child_by_field_name("module_name") {
                let bindings = from_bindings(node, src);
                out.push(Import::new(node, module, compact(module, src), bindings).into());
            }
        }
        "future_import_statement" => {
            let bindings = from_bindings(node, src);
            out.push(Import::new(node, node, "__future__".to_string(), bindings).into());
        }
        _ => import_modules(node, src, out),
    }
}

/// `import a.b, c as d` names `a.b` and `c`, and binds `a`, the package the
/// file reaches `a.b` through, and `d`.
fn import_modules(node: Node, src: &str, out: &mut Vec<Reference>) {
    let mut cursor = node.walk();
    for name in node.children_by_field_name("name", &mut cursor) {
        let module = name.child_by_field_name("name").unwrap_or(name);
        let source = compact(module, src);
        let bound = name.child_by_field_name("alias").map_or_else(
            || source.split('.').next().unwrap_or_default(),
            |alias| text(alias, src),
        );
        let bindings = vec![Binding::source(bound)];
        out.push(Import::new(node, module, source, bindings).into());
    }
}

/// The names a `from m import a, b as c` binds: `a` and `c`, for the members
/// `a` and `b` of `m`. `from m import *` binds every name.
fn from_bindings(node: Node, src: &str) -> Vec<Binding> {
    let mut cursor = node.walk();
    let mut bindings: Vec<Binding> = node
        .children_by_field_name("name", &mut cursor)
        .map(|name| {
            let member = compact(name.child_by_field_name("name").unwrap_or(name), src);
            let alias = name
                .child_by_field_name("alias")
                .map(|alias| text(alias, src));
            Binding::member(alias.unwrap_or(&member), &member)
        })
        .collect();
    let mut cursor = node.walk();
    if node
        .children(&mut cursor)
        .any(|c| c.kind() == "wildcard_import")
    {
        bindings.push(Binding::Glob);
    }
    bindings
}

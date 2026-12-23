//! How Go names packages: `import` specs and the `package` clause.

use tree_sitter::Node;

use crate::lang::import_rules::{
    declared_name, text, unquote, Binding, Import, ImportRules, Reference, Statements,
};

pub(crate) const IMPORTS: ImportRules = ImportRules {
    statements: Statements::Tree {
        query: "(import_declaration) @statement",
        max_depth: Some(1),
        read: |node, src, out| specs(node, node, src, out),
    },
    is_line: |line| line.starts_with("import "),
    is_external: |_| true,
    package: Some(|root, src| declared_name(root, "package_clause", src)),
};

/// `import "m"` and `import ( "a"; x "b" )`, one module per spec.
fn specs(node: Node, statement: Node, src: &str, out: &mut Vec<Reference>) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "import_spec" => {
                if let Some(path) = child.child_by_field_name("path") {
                    let source = unquote(path, src);
                    let bindings = child.child_by_field_name("name").map_or_else(
                        || vec![Binding::source(package_name(&source))],
                        |name| match name.kind() {
                            "dot" => vec![Binding::Glob],
                            "blank_identifier" => Vec::new(),
                            _ => vec![Binding::source(text(name, src))],
                        },
                    );
                    out.push(Import::new(statement, path, source, bindings).into());
                }
            }
            "import_spec_list" => specs(child, statement, src, out),
            _ => {}
        }
    }
}

/// The name an import without an alias binds, by the rule `goimports` writes
/// an alias by: the path's last element, or the one before it when that is a
/// major version (`v2`), without a `go-` prefix and cut at the first
/// character no identifier holds (`yaml.v3`). Where the package declares
/// another name, `goimports` has written the alias.
fn package_name(path: &str) -> &str {
    let mut elements = path.rsplit('/');
    let last = elements.next().unwrap_or(path);
    let is_version = last
        .strip_prefix('v')
        .is_some_and(|number| number.parse::<u32>().is_ok());
    let base = match elements.next() {
        Some(parent) if is_version => parent,
        _ => last,
    };
    let base = base.strip_prefix("go-").unwrap_or(base);
    base.find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .map_or(base, |end| &base[..end])
}

//! How Rust names other modules: `use` paths and `mod` declarations.

use tree_sitter::Node;

use crate::lang::import_rules::{
    compact, join_path, last_name, line_of, text, unquote, Binding, Import, ImportRules, ModDecl,
    Reference, Statements,
};

pub(crate) const IMPORTS: ImportRules = ImportRules {
    statements: Statements::Tree {
        query: "[(use_declaration) (mod_item)] @statement",
        max_depth: None,
        read,
    },
    is_line: |line| line.starts_with("use "),
    is_external: |source| {
        !(source.starts_with("crate::")
            || source.starts_with("self::")
            || source.starts_with("super::"))
    },
    package: None,
};

/// Read a `use` declaration or a `mod` item, with the inline modules it
/// sits in.
fn read(node: Node, src: &str, out: &mut Vec<Reference>) {
    if node.kind() == "mod_item" {
        out.extend(mod_declaration(node, src).map(Reference::Mod));
        return;
    }
    let Some(tree) = node.child_by_field_name("argument") else {
        return;
    };
    let mut imports = Vec::new();
    use_tree(tree, "", node, src, &mut imports);
    let within = inline_modules(node, src);
    out.extend(imports.into_iter().map(|import| Reference::Import {
        import,
        within: within.clone(),
        exports: None,
    }));
}

/// Expand a use tree into one path per leaf. `crate::{core, seams::git}`
/// gives `crate::core` and `crate::seams::git`; `foo::{self, bar as baz}`
/// gives `foo` and `foo::bar`; a glob keeps its `*`. A leaf binds its last
/// name or its alias, a glob every public name, and `as _` none.
fn use_tree(node: Node, prefix: &str, statement: Node, src: &str, out: &mut Vec<Import>) {
    match node.kind() {
        "scoped_use_list" => {
            let path = node
                .child_by_field_name("path")
                .map(|p| compact(p, src))
                .unwrap_or_default();
            if let Some(list) = node.child_by_field_name("list") {
                use_tree(list, &join_path(prefix, &path, "::"), statement, src, out);
            }
        }
        "use_list" => {
            let mut cursor = node.walk();
            for member in node.named_children(&mut cursor) {
                use_tree(member, prefix, statement, src, out);
            }
        }
        "use_as_clause" => {
            if let Some(path) = node.child_by_field_name("path") {
                let bindings = node
                    .child_by_field_name("alias")
                    .map(|alias| text(alias, src))
                    .filter(|&alias| alias != "_")
                    .map(Binding::source)
                    .into_iter()
                    .collect();
                let source = join_path(prefix, &compact(path, src), "::");
                out.push(Import::new(statement, node, source, bindings));
            }
        }
        kind if kind.ends_with("comment") => {}
        kind => {
            let source = if kind == "self" && !prefix.is_empty() {
                prefix.to_string()
            } else {
                join_path(prefix, &compact(node, src), "::")
            };
            let binding = if kind == "use_wildcard" {
                Binding::Glob
            } else {
                last_name(&source, "::")
            };
            out.push(Import::new(statement, node, source, vec![binding]));
        }
    }
}

/// The declaration a `mod_item` is when it has no body. `mod foo { … }`
/// holds its module inline and declares no file.
fn mod_declaration(item: Node, src: &str) -> Option<ModDecl> {
    if item.child_by_field_name("body").is_some() {
        return None;
    }
    let name = item.child_by_field_name("name")?;
    Some(ModDecl {
        name: text(name, src).to_string(),
        path_attr: path_attribute(item, src),
        within: inline_modules(item, src),
        line: line_of(name),
    })
}

/// The file a `#[path = "…"]` attribute above `item` names. The attributes
/// are the item's preceding siblings in tree-sitter-rust, and doc comments
/// may sit between them.
fn path_attribute(item: Node, src: &str) -> Option<String> {
    let mut sibling = item.prev_sibling();
    while let Some(node) = sibling {
        match node.kind() {
            "attribute_item" => {
                let value = node
                    .named_child(0)
                    .filter(|attribute| {
                        attribute
                            .named_child(0)
                            .is_some_and(|name| text(name, src) == "path")
                    })
                    .and_then(|attribute| attribute.child_by_field_name("value"))
                    .filter(|value| value.kind() == "string_literal");
                if let Some(value) = value {
                    return Some(unquote(value, src));
                }
            }
            kind if kind.ends_with("comment") => {}
            _ => return None,
        }
        sibling = node.prev_sibling();
    }
    None
}

/// The names of the inline modules `node` sits in, outermost first.
fn inline_modules(node: Node, src: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut ancestor = node.parent();
    while let Some(module) = ancestor {
        if module.kind() == "mod_item" {
            if let Some(name) = module.child_by_field_name("name") {
                names.push(text(name, src).to_string());
            }
        }
        ancestor = module.parent();
    }
    names.reverse();
    names
}

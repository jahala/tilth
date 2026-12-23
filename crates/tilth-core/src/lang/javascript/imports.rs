//! How JavaScript, TypeScript and TSX name other modules: ES imports and
//! re-exports, `require` calls, and what a file exports of what it requires.

use tree_sitter::Node;

use crate::lang::import_rules::{
    text, unquote, Binding, CommonJsExport, Import, ImportRules, Reference, Statements,
};

pub(crate) const IMPORTS: ImportRules = ImportRules {
    statements: Statements::Tree {
        // ES statements are at the top of a module; a `require` call of
        // one string literal is wherever the code runs it.
        query: "(program [(import_statement) (export_statement source: (_))] @statement)
                (call_expression
                  function: (identifier)
                  arguments: (arguments . (string) .)) @statement",
        max_depth: None,
        read,
    },
    is_line: |line| line.starts_with("import ") || line.starts_with("import{"),
    is_external,
    package: None,
};

fn is_external(source: &str) -> bool {
    !(source.starts_with('.') || source.starts_with("@/") || source.starts_with("~/"))
}

/// Read an `import` or a re-export, or a call when it is Node's `require`.
fn read(node: Node, src: &str, out: &mut Vec<Reference>) {
    match node.kind() {
        // Only a re-export names a module: `export { x } from "m"`,
        // `export * from "m"`, `export * as ns from "m"`. It binds no name
        // in the file.
        "export_statement" => {
            if let Some(source) = node.child_by_field_name("source") {
                out.push(Import::new(node, source, unquote(source, src), Vec::new()).into());
            }
        }
        "import_statement" => {
            // `import x from "m"` and `import "m"` carry the source on the
            // statement; `import x = require("m")` on its require clause.
            let source = node.child_by_field_name("source").or_else(|| {
                let mut cursor = node.walk();
                let clause = node
                    .children(&mut cursor)
                    .find(|c| c.kind() == "import_require_clause");
                clause.and_then(|c| c.child_by_field_name("source"))
            });
            if let Some(source) = source {
                let bindings = es_import_bindings(node, src);
                out.push(Import::new(node, source, unquote(source, src), bindings).into());
            }
        }
        _ => {
            if let Some(source) = required_module(node, src) {
                let bindings = required_bindings(node, src);
                let statement = require_statement(node);
                out.push(Reference::Import {
                    import: Import::new(statement, source, unquote(source, src), bindings),
                    within: Vec::new(),
                    exports: commonjs_export(node, src),
                });
            }
        }
    }
}

/// The string literal a `require("m")` call names its module by, when the
/// call is Node's. The query matched a call of a bare name with one string
/// argument; a call of any other name, or of a `require` the file declares
/// as a function in a scope around the call, is no import. A `require` bound
/// any other way (a parameter, a variable) is taken as Node's: a bundle's
/// module wrapper and `createRequire` both bind one that is.
fn required_module<'tree>(call: Node<'tree>, src: &str) -> Option<Node<'tree>> {
    let callee = call.child_by_field_name("function")?;
    if text(callee, src) != "require" || declares_require_around(call, src) {
        return None;
    }
    call.child_by_field_name("arguments")?
        .named_child(0)
        .filter(|argument| argument.kind() == "string")
}

/// Whether a block or the module around `node` declares a function named
/// `require`, which a call in it reaches instead of Node's.
fn declares_require_around(node: Node, src: &str) -> bool {
    std::iter::successors(node.parent(), Node::parent)
        .filter(|scope| matches!(scope.kind(), "program" | "statement_block"))
        .any(|scope| {
            let mut cursor = scope.walk();
            let declares = scope.named_children(&mut cursor).any(|declaration| {
                declaration.kind() == "function_declaration"
                    && declaration
                        .child_by_field_name("name")
                        .is_some_and(|name| text(name, src) == "require")
            });
            declares
        })
}

/// The statement a `require` call's value flows into through property reads,
/// calls, and an assignment or declaration: `const { a } = require("m");`,
/// `var b = require("m").b;`, `exports.c = require("m");`, `require("m");`.
/// It names what the file takes. A call whose value goes anywhere else, such
/// as an argument or an arrow function's body, is its own statement.
fn require_statement(call: Node) -> Node {
    let mut node = call;
    while let Some(parent) = node.parent() {
        match parent.kind() {
            "lexical_declaration" | "variable_declaration" | "expression_statement" => {
                return parent;
            }
            "member_expression"
            | "call_expression"
            | "variable_declarator"
            | "assignment_expression" => node = parent,
            _ => break,
        }
    }
    node
}

/// What the file exports of the module a `require` call loads. The call's
/// value is followed up the tree while it becomes part of a larger value: a
/// property read off it (`require("m").x`, one name), an object spreading it
/// (`{ ...require("m") }`, every name, among the object's own), an object
/// holding it as a property's value (`{ x: require("m") }`, one name), or an
/// `Object.assign` call merging it into the call's first argument, which the
/// call returns (every name). Where that value is written into the exports,
/// the file exports it: assigned to `module.exports` or by TypeScript's
/// `export =`, or merged into `module.exports` or `exports`, as much as the
/// value holds; assigned or merged into a property of the exports, one name.
/// Node exports what `module.exports` holds; `exports` starts as the same
/// object, so a name set or merged on either is exported, but assigning
/// `exports` itself exports nothing. Where the value is written more than
/// once, as in `exports = module.exports = require("m")`, the most exported
/// counts.
fn commonjs_export(call: Node, src: &str) -> Option<CommonJsExport> {
    let mut value = call;
    let mut export = CommonJsExport::Module;
    let mut most = None;
    while let Some(parent) = value.parent() {
        match parent.kind() {
            "member_expression" if parent.child_by_field_name("object") == Some(value) => {
                export = export.min(CommonJsExport::OneName);
                value = parent;
            }
            "spread_element" | "pair"
                if parent.kind() == "spread_element"
                    || parent.child_by_field_name("value") == Some(value) =>
            {
                let Some(object) = parent.parent().filter(|o| o.kind() == "object") else {
                    break;
                };
                let held = if parent.kind() == "pair" {
                    CommonJsExport::OneName
                } else {
                    CommonJsExport::EveryName
                };
                export = export.min(held);
                value = object;
            }
            "arguments" => {
                let Some(assign) = parent.parent().filter(|c| is_object_assign(*c, src)) else {
                    break;
                };
                // The first argument is the object merged into, not merged.
                let Some(into) = parent.named_child(0).filter(|&first| first != value) else {
                    break;
                };
                export = export.min(CommonJsExport::EveryName);
                most = most.max(written_into(into, export, true, src));
                value = assign;
            }
            "assignment_expression" if parent.child_by_field_name("right") == Some(value) => {
                let Some(target) = parent.child_by_field_name("left") else {
                    break;
                };
                most = most.max(written_into(target, export, false, src));
                value = parent;
            }
            // TypeScript's `export = value`.
            "export_statement" if parent.child(1).is_some_and(|c| c.kind() == "=") => {
                most = most.max(Some(export));
                break;
            }
            _ => break,
        }
    }
    most
}

/// What the file exports when a value holding `export` of a module is
/// written into `target`: assigned or, with `merged`, merged by
/// `Object.assign`. Into `module.exports`, or merged into `exports`, the
/// file exports what the value holds; into a property of the exports, one
/// name; into anything else, nothing.
fn written_into(
    target: Node,
    export: CommonJsExport,
    merged: bool,
    src: &str,
) -> Option<CommonJsExport> {
    let into_exports = is_module_exports(target, src)
        || (merged && target.kind() == "identifier" && text(target, src) == "exports");
    if into_exports {
        Some(export)
    } else if is_exports_property(target, src) {
        Some(CommonJsExport::OneName)
    } else {
        None
    }
}

/// Whether `call` is a call of `Object.assign`.
fn is_object_assign(call: Node, src: &str) -> bool {
    call.kind() == "call_expression"
        && call
            .child_by_field_name("function")
            .filter(|f| f.kind() == "member_expression")
            .is_some_and(|f| {
                f.child_by_field_name("object")
                    .is_some_and(|o| o.kind() == "identifier" && text(o, src) == "Object")
                    && f.child_by_field_name("property")
                        .is_some_and(|p| text(p, src) == "assign")
            })
}

/// Whether `node` is `module.exports`.
fn is_module_exports(node: Node, src: &str) -> bool {
    node.kind() == "member_expression"
        && node
            .child_by_field_name("object")
            .is_some_and(|o| o.kind() == "identifier" && text(o, src) == "module")
        && node
            .child_by_field_name("property")
            .is_some_and(|p| text(p, src) == "exports")
}

/// Whether `node` is a property of the exports: `exports.x`,
/// `module.exports.x`, `exports["x"]`.
fn is_exports_property(node: Node, src: &str) -> bool {
    matches!(node.kind(), "member_expression" | "subscript_expression")
        && node.child_by_field_name("object").is_some_and(|o| {
            (o.kind() == "identifier" && text(o, src) == "exports") || is_module_exports(o, src)
        })
}

/// The names an `import` statement binds. `import d from "m"` binds the
/// member `default`, `import { a as b }` the member `a`, and
/// `import * as ns` and `import x = require("m")` the module.
fn es_import_bindings(statement: Node, src: &str) -> Vec<Binding> {
    let mut bindings = Vec::new();
    let mut cursor = statement.walk();
    for clause in statement.named_children(&mut cursor) {
        let mut parts = clause.walk();
        for part in clause.named_children(&mut parts) {
            match (clause.kind(), part.kind()) {
                ("import_clause", "identifier") => {
                    bindings.push(Binding::member(text(part, src), "default"));
                }
                ("import_clause", "namespace_import") => {
                    bindings.extend(
                        part.named_child(0)
                            .map(|name| Binding::source(text(name, src))),
                    );
                }
                ("import_clause", "named_imports") => {
                    let mut specifiers = part.walk();
                    for specifier in part.named_children(&mut specifiers) {
                        let Some(name) = specifier
                            .child_by_field_name("name")
                            .filter(|_| specifier.kind() == "import_specifier")
                        else {
                            continue;
                        };
                        // `import { "a-b" as c }` names its member by a string.
                        let member = if name.kind() == "string" {
                            unquote(name, src)
                        } else {
                            text(name, src).to_string()
                        };
                        let alias = specifier.child_by_field_name("alias");
                        let local = alias.map_or(member.as_str(), |alias| text(alias, src));
                        bindings.push(Binding::member(local, &member));
                    }
                }
                ("import_require_clause", "identifier") => {
                    bindings.push(Binding::source(text(part, src)));
                }
                _ => {}
            }
        }
    }
    bindings
}

/// The names a `require("m")` call's value is declared under.
/// `const m = require("m")` binds the module;
/// `const { a, b: c } = require("m")` and `const a = require("m").a` bind
/// members of it. A value put anywhere else binds no name.
fn required_bindings(call: Node, src: &str) -> Vec<Binding> {
    let read = call.parent().filter(|p| {
        p.kind() == "member_expression" && p.child_by_field_name("object") == Some(call)
    });
    let value = read.unwrap_or(call);
    let Some(pattern) = value
        .parent()
        .filter(|d| {
            d.kind() == "variable_declarator" && d.child_by_field_name("value") == Some(value)
        })
        .and_then(|declarator| declarator.child_by_field_name("name"))
    else {
        return Vec::new();
    };
    let member = read.and_then(|r| r.child_by_field_name("property"));
    match (pattern.kind(), member) {
        ("identifier", None) => vec![Binding::source(text(pattern, src))],
        ("identifier", Some(member)) => {
            vec![Binding::member(text(pattern, src), text(member, src))]
        }
        ("object_pattern", None) => {
            let mut cursor = pattern.walk();
            pattern
                .named_children(&mut cursor)
                .filter_map(|property| match property.kind() {
                    "shorthand_property_identifier_pattern" => {
                        Some(Binding::member(text(property, src), text(property, src)))
                    }
                    "pair_pattern" => {
                        let key = property.child_by_field_name("key")?;
                        let local = property
                            .child_by_field_name("value")
                            .filter(|v| v.kind() == "identifier")?;
                        Some(Binding::member(text(local, src), text(key, src)))
                    }
                    _ => None,
                })
                .collect()
        }
        _ => Vec::new(),
    }
}

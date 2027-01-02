//! How JavaScript, TypeScript and TSX name other modules: ES imports and
//! re-exports, `require` and `import()` calls, and what a file exports of what
//! it requires.

use std::path::{Path, PathBuf};

use tree_sitter::Node;

use crate::lang::import_rules::{
    Around, Binding, BindingScope, CommonJsExport, Import, ImportRules, Origin, Outside, Passes,
    ReExports, Reference, Resolver, Statements, Target, module_by_directory, text, unquote,
};
use crate::manifests::Manifests;

pub(crate) const IMPORTS: ImportRules = ImportRules {
    statements: Statements::Tree {
        // A file that does not parse can hold an `import` alone.
        outlined: &["import_statement", "import"],
        // ES statements are at the top of a module; a `require` call of
        // one string literal, and an `import()`, whose module a comment for
        // the bundler or the options of the import can stand beside, is
        // wherever the code runs it.
        query: "(program [(import_statement) (export_statement source: (_))] @statement)
                (call_expression
                  function: (identifier)
                  arguments: (arguments . (string) .)) @statement
                (call_expression function: (import)) @statement",
        max_depth: None,
        read,
    },
    is_external,
    resolver: Some(Resolver {
        target,
        reached_by_import: |_, _| true,
        written_out: None,
        outside: Some(Outside {
            // A package of the workspace, or what a compiler's settings name,
            // is spelled as a package from outside is.
            origin: |source, _, _| {
                if source.starts_with("node:") {
                    Origin::Language
                } else {
                    Origin::Unknown
                }
            },
            held_at: |_, _| Vec::new(),
            is_value: true,
        }),
    }),
    module_name,
    around: Some(Around {
        holds: |file, _| {
            file.parent()
                .filter(|_| is_index(file))
                .map(Path::to_path_buf)
        },
        words: &["'.'", "\".\"", "..'", "..\"", "./'", "./\""],
    }),
    opens: &[],
    package: None,
    names_type: None,
    program_wide: None,
    reexports: Some(ReExports {
        passes_imports: |_, _| false,
        // `Object.assign(exports, require("m"))`, TypeScript's
        // `export = require("m")`.
        may_pass_all: |_, text, _| {
            let words = ["export *", "exports", "export ="];
            words.iter().any(|word| text.contains(word))
        },
        exported,
    }),
    private_names: None,
    prototypes: None,
};

fn is_external(source: &str) -> bool {
    !(source.starts_with('.') || source.starts_with("@/") || source.starts_with("~/"))
}

/// Read an `import` or a re-export, or a call when it loads a module.
fn read(node: Node, src: &str, out: &mut Vec<Reference>) {
    match node.kind() {
        // Only a re-export names a module: `export { x } from "m"`,
        // `export * from "m"`, `export * as ns from "m"`. It binds no name
        // in the file.
        "export_statement" => {
            if let Some(source) = node.child_by_field_name("source") {
                out.push(Reference::Import {
                    import: Import::new(node, source, unquote(source, src), Vec::new()),
                    within: Vec::new(),
                    modules: Vec::new(),
                    passes: Passes::Names(re_exported(node, src)),
                    binding_scope: None,
                });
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
            if let Some(source) = loaded_module(node, src) {
                let module = module_value(node);
                let bound = module.map_or_else(
                    || then_callback_bindings(node, src),
                    |m| required_bindings(m, src),
                );
                let statement = module.map_or(node, require_statement);
                let exported = module.and_then(|module| commonjs_export(module, src));
                out.push(Reference::Import {
                    import: Import::new(statement, source, unquote(source, src), bound.bindings),
                    within: Vec::new(),
                    modules: Vec::new(),
                    passes: exported.map_or(Passes::Nothing, Passes::CommonJs),
                    binding_scope: bound.scope,
                });
            }
        }
    }
}

/// The string literal that an `import("m")` names its module by, or a
/// `require("m")` call that is Node's. The query matched a call of a bare name
/// with one string argument; a call of any other name, or of a `require` the
/// file declares as a function in a scope around the call, is no import. A
/// `require` bound any other way (a parameter, a variable) is taken as Node's:
/// a bundle's module wrapper and `createRequire` both bind one that is.
fn loaded_module<'tree>(call: Node<'tree>, src: &str) -> Option<Node<'tree>> {
    let is_nodes = |callee| text(callee, src) == "require" && !declares_require_around(call, src);
    if !is_dynamic_import(call) && !is_nodes(call.child_by_field_name("function")?) {
        return None;
    }
    let arguments = call.child_by_field_name("arguments")?;
    let mut cursor = arguments.walk();
    let first = arguments
        .named_children(&mut cursor)
        .find(|argument| argument.kind() != "comment");
    first.filter(|argument| argument.kind() == "string")
}

/// Whether `call` is `import("m")`, which a type can be read off too.
fn is_dynamic_import(call: Node) -> bool {
    let callee = call.child_by_field_name("function");
    callee.is_some_and(|callee| callee.kind() == "import")
}

fn unparenthesize(mut node: Node) -> Node {
    while let Some(parent) = node
        .parent()
        .filter(|p| p.kind() == "parenthesized_expression")
    {
        node = parent;
    }
    node
}

/// The expression that has the module a call loads for its value: the call
/// itself, but for an `import()`, which gives a promise, the `await` of it.
/// `None` where nothing awaits it there.
fn module_value(call: Node) -> Option<Node> {
    if !is_dynamic_import(call) {
        return Some(unparenthesize(call));
    }
    let awaited = unparenthesize(call)
        .parent()
        .filter(|p| p.kind() == "await_expression")?;
    Some(unparenthesize(awaited))
}

/// Whether a block or the module around `node` declares a function named
/// `require`, which a call in it reaches instead of Node's.
fn declares_require_around(node: Node, src: &str) -> bool {
    std::iter::successors(node.parent(), Node::parent)
        .filter(|scope| matches!(scope.kind(), "program" | "statement_block"))
        .any(|scope| {
            let mut cursor = scope.walk();
            scope.named_children(&mut cursor).any(|declaration| {
                declaration.kind() == "function_declaration"
                    && declaration
                        .child_by_field_name("name")
                        .is_some_and(|name| text(name, src) == "require")
            })
        })
}

/// The statement that a module loaded by a call, the value of `module`, flows
/// into through property reads, calls, and an assignment or declaration:
/// `const { a } = require("m");`, `var b = require("m").b;`,
/// `exports.c = require("m");`, `require("m");`. It names what the file takes.
/// One that goes anywhere else, such as an argument or an arrow function's
/// body, is its own statement.
fn require_statement(module: Node) -> Node {
    let mut node = module;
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
                    bindings.extend(specified(part, src));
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

/// The members of `{ a, b as c }` in an `import` or an `export`, each by the
/// name it is given.
fn specified(list: Node, src: &str) -> Vec<Binding> {
    let mut cursor = list.walk();
    let specifiers = list.named_children(&mut cursor);
    let bindings = specifiers.filter_map(|specifier| {
        let member = name_at(specifier.child_by_field_name("name")?, src);
        let alias = specifier.child_by_field_name("alias");
        let name = alias.map_or_else(|| member.clone(), |alias| name_at(alias, src));
        Some(Binding::member(&name, &member))
    });
    bindings.collect()
}

/// The name at `node`, which can be a string: `import { "a-b" as c }`.
fn name_at(node: Node, src: &str) -> String {
    if node.kind() == "string" {
        unquote(node, src)
    } else {
        text(node, src).to_owned()
    }
}

/// What an `export` statement names in braces or by its `*`.
fn re_exported(statement: Node, src: &str) -> Vec<Binding> {
    let mut cursor = statement.walk();
    let parts = statement.children(&mut cursor);
    let named = parts.flat_map(|part| match part.kind() {
        "export_clause" => specified(part, src),
        "namespace_export" => {
            let name = part.named_child(0);
            name.map(|name| Binding::source(&name_at(name, src)))
                .into_iter()
                .collect()
        }
        "*" => vec![Binding::Glob],
        _ => Vec::new(),
    });
    named.collect()
}

struct ModuleBindings {
    bindings: Vec<Binding>,
    scope: Option<BindingScope>,
}

/// A property or string-subscript read directly off `object`, and the member
/// name read.
fn member_read<'t>(object: Node<'t>, src: &str) -> Option<(Node<'t>, String)> {
    let parent = object.parent()?;
    match parent.kind() {
        "member_expression" if parent.child_by_field_name("object") == Some(object) => {
            let property = parent.child_by_field_name("property")?;
            Some((parent, text(property, src).to_owned()))
        }
        "subscript_expression" if parent.child_by_field_name("object") == Some(object) => {
            let index = parent
                .child_by_field_name("index")
                .filter(|n| n.kind() == "string")?;
            let name = unquote(index, src);
            (!name.is_empty()).then_some((parent, name))
        }
        _ => None,
    }
}

/// Extends `node` through chained property or subscript reads without crossing
/// calls (`(await import("./l")).Till.open`).
fn member_chain(mut node: Node) -> Node {
    loop {
        let outer = unparenthesize(node);
        let next = outer.parent().filter(|p| {
            matches!(p.kind(), "member_expression" | "subscript_expression")
                && p.child_by_field_name("object") == Some(outer)
        });
        match next {
            Some(parent) => node = parent,
            None => return node,
        }
    }
}

/// The names that the module a call loads, the value of `module`, is declared
/// under or read through:
/// `const m = require("m")` binds the module;
/// `const { a, b: c } = require("m")` and `const a = require("m").a` bind
/// members of it in the enclosing scope;
/// `(await import("m")).load()` and `require("m").load()` read a member inline.
fn required_bindings(module: Node, src: &str) -> ModuleBindings {
    let empty = || ModuleBindings {
        bindings: Vec::new(),
        scope: None,
    };
    if let Some((read, member)) = member_read(module, src) {
        let read_outer = unparenthesize(read);
        let assigned = read_outer
            .parent()
            .filter(|d| {
                d.kind() == "variable_declarator"
                    && d.child_by_field_name("value") == Some(read_outer)
            })
            .and_then(|d| d.child_by_field_name("name"))
            .filter(|n| n.kind() == "identifier");
        if let Some(local) = assigned {
            return ModuleBindings {
                bindings: vec![Binding::member(text(local, src), &member)],
                scope: None,
            };
        }
        let chain = member_chain(read);
        return ModuleBindings {
            bindings: vec![Binding::member(&member, &member)],
            scope: Some(BindingScope {
                range: chain.byte_range(),
                declares: None,
                inline: true,
            }),
        };
    }
    let outer = unparenthesize(module);
    let Some(pattern) = outer
        .parent()
        .filter(|d| {
            d.kind() == "variable_declarator" && d.child_by_field_name("value") == Some(outer)
        })
        .and_then(|declarator| declarator.child_by_field_name("name"))
    else {
        return empty();
    };
    ModuleBindings {
        bindings: pattern_bindings(pattern, src),
        scope: None,
    }
}

/// The names bound by an `import("m").then(callback)` where `callback` is an
/// arrow or function expression whose first parameter binds the module or its
/// destructured members.
fn then_callback_bindings(call: Node, src: &str) -> ModuleBindings {
    let empty = || ModuleBindings {
        bindings: Vec::new(),
        scope: None,
    };
    let call_outer = unparenthesize(call);
    let Some((then_member, prop)) = member_read(call_outer, src) else {
        return empty();
    };
    if prop != "then" {
        return empty();
    }
    let then_outer = unparenthesize(then_member);
    let Some(then_call) = then_outer.parent().filter(|p| {
        p.kind() == "call_expression" && p.child_by_field_name("function") == Some(then_outer)
    }) else {
        return empty();
    };
    let Some(arguments) = then_call.child_by_field_name("arguments") else {
        return empty();
    };
    let mut cursor = arguments.walk();
    let Some(arg0) = arguments
        .named_children(&mut cursor)
        .find(|arg| arg.kind() != "comment")
    else {
        return empty();
    };
    let callback = unparenthesize_down(arg0);
    if !matches!(
        callback.kind(),
        "arrow_function" | "function_expression" | "generator_function"
    ) {
        return empty();
    }
    let Some((param, pattern)) = first_param_pattern(callback) else {
        return empty();
    };
    let bindings = pattern_bindings(pattern, src);
    if bindings.is_empty() {
        return empty();
    }
    ModuleBindings {
        bindings,
        scope: Some(BindingScope {
            range: callback.byte_range(),
            declares: Some(param.byte_range()),
            inline: false,
        }),
    }
}

fn unparenthesize_down(mut node: Node) -> Node {
    while node.kind() == "parenthesized_expression" {
        let mut cursor = node.walk();
        let inner = node
            .named_children(&mut cursor)
            .find(|c| c.kind() != "comment");
        match inner {
            Some(child) => node = child,
            None => break,
        }
    }
    node
}

fn first_param_pattern(callback: Node) -> Option<(Node, Node)> {
    if let Some(param) = callback.child_by_field_name("parameter") {
        return Some((param, param));
    }
    let params = callback.child_by_field_name("parameters")?;
    let mut cursor = params.walk();
    let param = params
        .named_children(&mut cursor)
        .find(|p| p.kind() != "comment")?;
    let pattern = match param.kind() {
        "required_parameter" | "optional_parameter" => param.child_by_field_name("pattern")?,
        _ => param,
    };
    Some((param, pattern))
}

fn pattern_bindings(pattern: Node, src: &str) -> Vec<Binding> {
    let pattern = unwrap_assignment_pattern(pattern);
    match pattern.kind() {
        "identifier" => vec![Binding::source(text(pattern, src))],
        "object_pattern" => {
            let mut cursor = pattern.walk();
            pattern
                .named_children(&mut cursor)
                .filter_map(|property| object_pattern_binding(property, src))
                .collect()
        }
        _ => Vec::new(),
    }
}

fn unwrap_assignment_pattern(mut node: Node) -> Node {
    while node.kind() == "assignment_pattern" {
        match node.child_by_field_name("left") {
            Some(left) => node = left,
            None => break,
        }
    }
    node
}

fn object_pattern_binding(property: Node, src: &str) -> Option<Binding> {
    match property.kind() {
        "shorthand_property_identifier_pattern" => {
            Some(Binding::member(text(property, src), text(property, src)))
        }
        "object_assignment_pattern" => {
            let left = property.child_by_field_name("left")?;
            (left.kind() == "shorthand_property_identifier_pattern")
                .then(|| Binding::member(text(left, src), text(left, src)))
        }
        "pair_pattern" => {
            let key = property.child_by_field_name("key")?;
            let local = property
                .child_by_field_name("value")
                .map(unwrap_assignment_pattern)
                .filter(|v| v.kind() == "identifier")?;
            Some(Binding::member(text(local, src), &name_at(key, src)))
        }
        _ => None,
    }
}

/// What a local import in `file` names: a file, and where that is JavaScript,
/// the declarations beside it too, which the compiler reads in its place.
fn target(reference: &Reference, file: &Path, _: &Manifests) -> Option<Target> {
    let source = &reference.import()?.source;
    if is_external(source) {
        return None;
    }
    let mut files = vec![module_file(file, source)?];
    if files[0]
        .extension()
        .is_some_and(|e| e == "js" || e == "jsx")
    {
        let declarations = files[0].with_extension("d.ts");
        files.extend(declarations.is_file().then_some(declarations));
    }
    Some(Target::Files(files))
}

/// The file `source` names in `file`: with an extension added, as written, by
/// the source it is the output of, or as a directory's index. The TypeScript
/// compiler reads that source though its output is there.
fn module_file(file: &Path, source: &str) -> Option<PathBuf> {
    let base = file.parent()?.join(source);
    // Try with extensions
    for ext in &[".ts", ".tsx", ".js", ".jsx", ".d.ts"] {
        let mut candidate = base.clone().into_os_string();
        candidate.push(ext);
        let candidate = PathBuf::from(candidate);
        if candidate.exists() {
            return Some(candidate);
        }
    }
    // Already has extension
    let is_there = base.is_file();
    let is_read = |source: &PathBuf| !is_there || is_typescript(file) && !is_declaration(source);
    if let Some(source) = typescript_source(&base).filter(is_read) {
        return Some(source);
    }
    if is_there {
        return Some(base);
    }
    // Index files
    for name in &[
        "index.ts",
        "index.tsx",
        "index.js",
        "index.jsx",
        "index.d.ts",
    ] {
        let candidate = base.join(name);
        if candidate.exists() {
            return Some(candidate);
        }
    }
    None
}

/// The TypeScript source that `base`, a JavaScript file, is the output of.
/// TypeScript keeps a relative specifier as written, so an ES module source
/// names `./types.js` for `types.ts`. By the compiler's resolution rule, `.js`
/// is looked for as `.ts`, `.tsx` and `.d.ts`; `.jsx` as `.tsx`, `.ts` and
/// `.d.ts`; `.mjs` as `.mts` and `.d.mts`; `.cjs` as `.cts` and `.d.cts`.
fn typescript_source(base: &Path) -> Option<PathBuf> {
    let sources: &[&str] = match base.extension()?.to_str()? {
        "js" => &["ts", "tsx", "d.ts"],
        "jsx" => &["tsx", "ts", "d.ts"],
        "mjs" => &["mts", "d.mts"],
        "cjs" => &["cts", "d.cts"],
        _ => return None,
    };
    sources
        .iter()
        .map(|extension| base.with_extension(extension))
        .find(|candidate| candidate.is_file())
}

fn is_typescript(file: &Path) -> bool {
    let extension = file.extension().and_then(|extension| extension.to_str());
    matches!(extension, Some("ts" | "tsx" | "mts" | "cts"))
}

/// Whether `file` is declarations alone: `types.d.ts`.
fn is_declaration(file: &Path) -> bool {
    file.file_stem()
        .is_some_and(|stem| Path::new(stem).extension() == Some("d".as_ref()))
}

/// Whether `file` is its directory's index, or the declarations of one, which
/// an import of the directory names.
fn is_index(file: &Path) -> bool {
    module_stem(file) == Some("index")
}

/// The name an import gives `file`'s module.
fn module_name(file: &Path, _: &Manifests) -> Option<String> {
    if is_index(file) {
        return module_by_directory(file);
    }
    module_stem(file).map(str::to_string)
}

/// `file`'s name without its extension: `types` for the declarations
/// `types.d.ts` too, which `./types.js` names.
fn module_stem(file: &Path) -> Option<&str> {
    let stem = file.file_stem()?.to_str()?;
    Some(stem.strip_suffix(".d").unwrap_or(stem))
}

/// What a file exports by `export { a, b as c }`, `export default a`,
/// `export = a` and an assignment to `module.exports` or to a property of the
/// exports, by names or by an object that holds them.
fn exported(root: Node, src: &str) -> Vec<Binding> {
    let mut cursor = root.walk();
    let statements = root.named_children(&mut cursor);
    let exported = statements.flat_map(|statement| match statement.kind() {
        "export_statement" if statement.child_by_field_name("source").is_none() => {
            let assigned = || statement.child(1).filter(|sign| sign.kind() == "=");
            let value = statement
                .child_by_field_name("value")
                .or_else(|| assigned()?.next_named_sibling());
            let held = value.map_or_else(Vec::new, |value| held_by_exports(value, src));
            [re_exported(statement, src), held].concat()
        }
        "expression_statement" => set_on_exports(statement, src),
        _ => Vec::new(),
    });
    exported.collect()
}

/// What `statement` sets as the exports of its file, or as one of them:
/// `exports = module.exports = a`, `exports.b = a`.
fn set_on_exports(statement: Node, src: &str) -> Vec<Binding> {
    fn set(node: Node) -> Option<(Node, Node)> {
        let (left, right) = (
            node.child_by_field_name("left")?,
            node.child_by_field_name("right")?,
        );
        (node.kind() == "assignment_expression").then_some((left, right))
    }
    let first = statement.named_child(0).and_then(set);
    let sets = std::iter::successors(first, |&(_, value)| set(value));
    let exported = sets.flat_map(|(left, value)| {
        if is_module_exports(left, src) {
            return held_by_exports(value, src);
        }
        let name = left
            .child_by_field_name("property")
            .or_else(|| left.child_by_field_name("index"))
            .filter(|_| is_exports_property(left, src) && value.kind() == "identifier");
        let export = name.map(|name| Binding::member(&name_at(name, src), text(value, src)));
        export.into_iter().collect()
    });
    exported.collect()
}

/// What a file exports by exporting `value` as a whole: the name it is, or
/// those an object holds.
fn held_by_exports(value: Node, src: &str) -> Vec<Binding> {
    if value.kind() == "identifier" {
        return vec![Binding::member("default", text(value, src))];
    }
    let mut cursor = value.walk();
    let held = value.named_children(&mut cursor).filter_map(|one| {
        if one.kind() == "shorthand_property_identifier" {
            return Some(Binding::member(text(one, src), text(one, src)));
        }
        let key = one.child_by_field_name("key")?;
        let value = one.child_by_field_name("value")?;
        (value.kind() == "identifier")
            .then(|| Binding::member(&name_at(key, src), text(value, src)))
    });
    let is_object = value.kind() == "object";
    held.filter(|_| is_object).collect()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::imports::{extract_imports, references, resolve_related_files};
    use crate::parsed::parse;
    use crate::test_imports::{assert_binds, member, related, sources, whole, write_tree};
    use crate::types::Lang;

    /// An import written across several lines names its module on the last
    /// one. Read off the first line alone, the source was `{`.
    #[test]
    fn multi_line_js_import_resolves() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("util.ts"), "").unwrap();
        let content = "import {\n  first,\n  second,\n} from \"./util\";\n";
        let related = resolve_related_files(
            &tmp.path().join("main.ts"),
            &parse(content, Lang::TypeScript),
        );
        assert_eq!(related, [tmp.path().join("util.ts")]);
    }

    /// The compiler reads the declarations, and the program the JavaScript
    /// they describe: one specifier names both.
    #[test]
    fn a_specifier_names_the_declarations_of_what_it_names() {
        for (specifier, files, named) in [
            ("./a", &["a.d.ts"][..], &["a.d.ts"][..]),
            ("./a", &["a.d.ts", "a.ts"], &["a.ts"]),
            ("./a", &["a.d.ts", "a.js"], &["a.js", "a.d.ts"]),
            ("./a.js", &["a.d.ts", "a.js"], &["a.js", "a.d.ts"]),
            ("./a", &["a/index.d.ts"], &["a/index.d.ts"]),
            ("./a", &["a/index.d.ts", "a.d.ts"], &["a.d.ts"]),
            (
                "./a",
                &["a/index.d.ts", "a/index.js"],
                &["a/index.js", "a/index.d.ts"],
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let import = format!("import type {{ A }} from \"{specifier}\";\n");
            write_tree(tmp.path(), &[("main.ts", &import)]);
            for file in files {
                write_tree(tmp.path(), &[(file, "")]);
            }
            assert_eq!(
                related(tmp.path(), "main.ts"),
                named,
                "{specifier} {files:?}"
            );
        }
    }

    /// Built beside its source, a file is one to the program that runs and the
    /// other to the compiler.
    #[test]
    fn a_file_with_its_output_beside_it_is_named_by_language() {
        for (importer, specifier, files, named) in [
            ("main.ts", "./a.js", ["a.js", "a.ts"], "a.ts"),
            ("main.tsx", "./a.jsx", ["a.jsx", "a.tsx"], "a.tsx"),
            ("main.mts", "./a.mjs", ["a.mjs", "a.mts"], "a.mts"),
            ("main.js", "./a.js", ["a.js", "a.ts"], "a.js"),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let import = format!("import {{ a }} from \"{specifier}\";\n");
            write_tree(tmp.path(), &[(importer, &import)]);
            for file in files {
                write_tree(tmp.path(), &[(file, "")]);
            }
            assert_eq!(related(tmp.path(), importer), [named], "{importer}");
        }
    }

    /// A re-export imports the module it names. Matching only `import`, a
    /// barrel that re-exports had no imports at all.
    #[test]
    fn js_re_exports_are_imports() {
        let ts = "export { y } from \"./y\";\nexport * from './all';\nexport * as ns from \"./ns\";\nimport { z } from \"./z\";\nexport { local };\nexport const k = 1;\n";
        for lang in [Lang::TypeScript, Lang::Tsx, Lang::JavaScript] {
            assert_eq!(
                sources(ts, lang),
                ["./y", "./all", "./ns", "./z"],
                "{lang:?}"
            );
        }
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("y.ts"), "").unwrap();
        fs::write(tmp.path().join("z.ts"), "").unwrap();
        let index = "export { y } from \"./y\";\nimport { z } from \"./z\";\n";
        let related = resolve_related_files(
            &tmp.path().join("index.ts"),
            &parse(index, Lang::TypeScript),
        );
        assert_eq!(related, [tmp.path().join("y.ts"), tmp.path().join("z.ts")]);
    }

    /// `(source, line, start_line, end_line)` of each import in `content`,
    /// read as each of JavaScript, TypeScript and TSX, which must agree.
    fn script_imports(content: &str) -> Vec<(String, u32, u32, u32)> {
        let read = |lang| -> Vec<(String, u32, u32, u32)> {
            extract_imports(&parse(content, lang))
                .into_iter()
                .map(|i| (i.source, i.line, i.start_line, i.end_line))
                .collect()
        };
        let javascript = read(Lang::JavaScript);
        assert_eq!(read(Lang::TypeScript), javascript, "TypeScript");
        assert_eq!(read(Lang::Tsx), javascript, "TSX");
        javascript
    }

    fn spans(expected: &[(&str, u32, u32, u32)]) -> Vec<(String, u32, u32, u32)> {
        expected
            .iter()
            .map(|&(s, l, a, b)| (s.to_string(), l, a, b))
            .collect()
    }

    /// A `require` bound to a name imports its module (#440).
    /// Matching ES statements alone, the file imported nothing.
    #[test]
    fn a_require_bound_to_a_name_is_an_import() {
        let js = "const x = require(\"./x\");\nlet y = require('y'), z = require('node:events');\n";
        assert_eq!(
            script_imports(js),
            spans(&[("./x", 1, 1, 1), ("y", 2, 2, 2), ("node:events", 2, 2, 2)])
        );
    }

    /// A destructured `require` imports its module, and its statement is the
    /// whole declaration, which names what the file takes.
    #[test]
    fn a_destructured_require_is_an_import() {
        let js = "const {\n  tally,\n  Ledger,\n} = require(\"./ledger\");\n";
        assert_eq!(script_imports(js), spans(&[("./ledger", 4, 1, 4)]));
    }

    /// A `require` whose value is read through a property or called, or is
    /// assigned to an export, imports its module.
    #[test]
    fn a_require_read_through_a_member_or_a_call_is_an_import() {
        let js = "var normalize = require('./utils').normalize;\nvar debug = require('debug')('app');\nexports.serve = require('serve-static');\n";
        assert_eq!(
            script_imports(js),
            spans(&[
                ("./utils", 1, 1, 1),
                ("debug", 2, 2, 2),
                ("serve-static", 3, 3, 3)
            ])
        );
    }

    /// A `require` run for its side effects alone imports its module.
    #[test]
    fn a_bare_require_statement_is_an_import() {
        let js = "require(\"./polyfill\");\n";
        assert_eq!(script_imports(js), spans(&[("./polyfill", 1, 1, 1)]));
    }

    /// TypeScript's `import x = require("m")` imports `m`.
    #[test]
    fn typescript_import_equals_require_is_an_import() {
        let ts = "import ledger = require(\"./ledger\");\n";
        for lang in [Lang::TypeScript, Lang::Tsx] {
            assert_eq!(sources(ts, lang), ["./ledger"], "{lang:?}");
        }
    }

    /// A `require` inside a function loads its module as surely as one at
    /// the top, only later, so it is an import too. Its statement is the one
    /// it sits in, or the call itself where its value goes into an expression.
    #[test]
    fn a_require_inside_a_function_is_an_import() {
        let js = "function load() {\n  const heavy = require(\"./heavy\");\n  return heavy;\n}\nconst lazy = () =>\n  require(\"./lazy\");\n";
        assert_eq!(
            script_imports(js),
            spans(&[("./heavy", 2, 2, 2), ("./lazy", 6, 6, 6)])
        );
    }

    /// A call is no import when its module is not a string literal, when it
    /// is a method named `require`, or when the file declares a function
    /// `require` in a scope around it, so the call is not Node's.
    #[test]
    fn a_require_that_names_no_module_or_is_not_nodes_is_no_import() {
        let js = "require(name);\nrequire(`./tpl`);\nloader.require(\"./method\");\nconst s = \"require('./text')\";\nfunction outer() {\n  function require(m) { return m; }\n  require(\"./shadowed\");\n}\nrequire(\"./real\");\n";
        assert_eq!(script_imports(js), spans(&[("./real", 9, 9, 9)]));
        let shadowed = "function require(m) { return m; }\nrequire(\"./local\");\n";
        assert_eq!(script_imports(shadowed), spans(&[]));
    }

    /// An `import()` loads its module when it runs, and in a type names it. Its
    /// statement is the one that takes the module, or the call itself where
    /// nothing awaits it, as what follows is the code's own.
    #[test]
    fn a_dynamic_import_is_an_import() {
        let js = "const Page = lazy(() => import(\"./Page\"));\nconst {\n  tally,\n} = await import(/* chunk: x */ \"./ledger\");\nimport(\"./data.json\", { with: { type: \"json\" } })\n  .then((data) => show(data));\n";
        assert_eq!(
            script_imports(js),
            spans(&[
                ("./Page", 1, 1, 1),
                ("./ledger", 4, 2, 4),
                ("./data.json", 5, 5, 5)
            ])
        );
        let ts = "type Till = import(\"./till\").Till;\nlet tax: typeof import(\"./tax\");\n";
        for lang in [Lang::TypeScript, Lang::Tsx] {
            assert_eq!(sources(ts, lang), ["./till", "./tax"], "{lang:?}");
        }
        let unnamed = "import(name);\nimport(`./tpl/${name}`);\nimport.meta.url;\n";
        assert_eq!(script_imports(unnamed), spans(&[]));
    }

    /// What a file exports of each module it requires (#446).
    /// Assigning `module.exports` the module makes its exports the file's;
    /// a spread passes every name on beside the file's own; a property of
    /// the exports, or one property read off the module, passes one name.
    /// Assigning `exports` itself, or any other name, exports nothing.
    #[test]
    fn a_require_assigned_to_the_exports_is_a_commonjs_export() {
        let js = "module.exports = require(\"./whole\");\n\
                  exports = module.exports = require(\"./chained\");\n\
                  module.exports = { ...require(\"./spread\"), own: 1 };\n\
                  exports.one = require(\"./property\");\n\
                  module.exports.two = require(\"./deep-property\");\n\
                  exports[\"three\"] = require(\"./subscript\");\n\
                  module.exports = require(\"./member\").four;\n\
                  exports = require(\"./rebound\");\n\
                  exportsCache = require(\"./other\");\n\
                  const taken = require(\"./taken\");\n\
                  module.exports = require(\"./called\")();\n";
        let expected = [
            ("./whole", Some(CommonJsExport::Module)),
            ("./chained", Some(CommonJsExport::Module)),
            ("./spread", Some(CommonJsExport::EveryName)),
            ("./property", Some(CommonJsExport::OneName)),
            ("./deep-property", Some(CommonJsExport::OneName)),
            ("./subscript", Some(CommonJsExport::OneName)),
            ("./member", Some(CommonJsExport::OneName)),
            ("./rebound", None),
            ("./other", None),
            ("./taken", None),
            ("./called", None),
        ]
        .map(|(source, export)| (source.to_string(), export));
        for lang in [Lang::JavaScript, Lang::TypeScript, Lang::Tsx] {
            assert_eq!(commonjs_exports(js, lang), expected, "{lang:?}");
        }
    }

    /// Each module `content` imports, with what the file exports of it.
    fn commonjs_exports(content: &str, lang: Lang) -> Vec<(String, Option<CommonJsExport>)> {
        references(&parse(content, lang))
            .into_iter()
            .filter_map(|reference| match reference {
                Reference::Import { import, passes, .. } => {
                    let export = match passes {
                        Passes::CommonJs(export) => Some(export),
                        _ => None,
                    };
                    Some((import.source, export))
                }
                Reference::Mod(_) => None,
            })
            .collect()
    }

    /// `Object.assign` merges every name of each source after the first
    /// argument into it, and returns it (#479). Merged into `module.exports`
    /// or `exports` (the same object until `exports` is reassigned), the
    /// names are exported; merged into a property of the exports, they are
    /// one name; merged into a new object, they are exported when that
    /// object is. A property of an exported object set from a `require`
    /// exports one name at any depth, as `exports.x = require("m")` does.
    #[test]
    fn object_assign_and_object_properties_carry_a_commonjs_export() {
        let js = "Object.assign(module.exports, require(\"./assign\"));\n\
                  Object.assign(exports, require(\"./into-exports\"));\n\
                  Object.assign(module.exports, require(\"./first\"), require(\"./second\"));\n\
                  module.exports = Object.assign({}, require(\"./fresh\"), { own: 1 });\n\
                  Object.assign(exports.tools, require(\"./into-property\"));\n\
                  Object.assign(local, require(\"./into-local\"));\n\
                  Other.assign(module.exports, require(\"./other-assign\"));\n\
                  module.exports = { one: require(\"./pair\").one, own: 1 };\n\
                  module.exports = { inner: { two: require(\"./nested\").two } };\n\
                  const o = { three: require(\"./unexported\") };\n";
        let expected = [
            ("./assign", Some(CommonJsExport::EveryName)),
            ("./into-exports", Some(CommonJsExport::EveryName)),
            ("./first", Some(CommonJsExport::EveryName)),
            ("./second", Some(CommonJsExport::EveryName)),
            ("./fresh", Some(CommonJsExport::EveryName)),
            ("./into-property", Some(CommonJsExport::OneName)),
            ("./into-local", None),
            ("./other-assign", None),
            ("./pair", Some(CommonJsExport::OneName)),
            ("./nested", Some(CommonJsExport::OneName)),
            ("./unexported", None),
        ]
        .map(|(source, export)| (source.to_string(), export));
        for lang in [Lang::JavaScript, Lang::TypeScript, Lang::Tsx] {
            assert_eq!(commonjs_exports(js, lang), expected, "{lang:?}");
        }
    }

    /// TypeScript's `export = value` is its spelling of
    /// `module.exports = value` (#479). `import a = require("m")` imports
    /// and exports nothing.
    #[test]
    fn a_typescript_export_assignment_is_a_commonjs_export() {
        let ts = "export = require(\"./whole\");\n\
                  export = require(\"./member\").one;\n\
                  export = { ...require(\"./spread\") };\n\
                  import taken = require(\"./taken\");\n";
        let expected = [
            ("./whole", Some(CommonJsExport::Module)),
            ("./member", Some(CommonJsExport::OneName)),
            ("./spread", Some(CommonJsExport::EveryName)),
            ("./taken", None),
        ]
        .map(|(source, export)| (source.to_string(), export));
        for lang in [Lang::TypeScript, Lang::Tsx] {
            assert_eq!(commonjs_exports(ts, lang), expected, "{lang:?}");
        }
    }

    /// A local `require` resolves through the resolver ES imports use.
    #[test]
    fn a_local_require_resolves_to_its_file() {
        let tmp = tempfile::tempdir().unwrap();
        write_tree(
            tmp.path(),
            &[
                ("ledger.js", "module.exports = {};\n"),
                ("lib/index.js", "module.exports = {};\n"),
                (
                    "app.js",
                    "const ledger = require(\"./ledger\");\nconst lib = require(\"./lib\");\nconst fs = require(\"node:fs\");\n",
                ),
            ],
        );
        assert_eq!(related(tmp.path(), "app.js"), ["ledger.js", "lib/index.js"]);
    }

    #[test]
    fn es_imports_bind_members_defaults_and_namespaces_and_re_exports_bind_nothing() {
        let js = "import React, { useState, useEffect as effect } from \"react\";\n\
                  import * as path from \"path\";\n\
                  import \"./side.css\";\n\
                  import { default as d, \"a-b\" as ab } from \"./d\";\n\
                  export { x } from \"./x\";\n\
                  export * from \"./y\";\n\
                  export * as z from \"./z\";\n";
        let expected = [
            (
                "react",
                vec![
                    member("React", "default"),
                    member("useState", "useState"),
                    member("effect", "useEffect"),
                ],
            ),
            ("path", vec![whole("path")]),
            ("./side.css", vec![]),
            ("./d", vec![member("d", "default"), member("ab", "a-b")]),
            ("./x", vec![]),
            ("./y", vec![]),
            ("./z", vec![]),
        ];
        for lang in [Lang::JavaScript, Lang::TypeScript, Lang::Tsx] {
            assert_binds(js, lang, &expected);
        }
    }

    #[test]
    fn a_require_binds_the_names_it_is_declared_under() {
        let js = "const fs = require(\"fs\");\n\
                  const { join, resolve: r } = require(\"path\");\n\
                  const g = require(\"./g\").g;\n\
                  require(\"./effect\");\n\
                  exports.h = require(\"./h\");\n";
        assert_binds(
            js,
            Lang::JavaScript,
            &[
                ("fs", vec![whole("fs")]),
                ("path", vec![member("join", "join"), member("r", "resolve")]),
                ("./g", vec![member("g", "g")]),
                ("./effect", vec![]),
                ("./h", vec![]),
            ],
        );
    }

    /// What an `import()` gives is a promise, and the module once it is awaited.
    #[test]
    fn an_awaited_import_binds_the_names_it_is_declared_under() {
        let js = "const fs = await import(\"fs\");\n\
                  const { join, resolve: r } = await import(\"path\");\n\
                  const g = (await import(\"./g\")).g;\n\
                  const later = import(\"./later\");\n";
        assert_binds(
            js,
            Lang::JavaScript,
            &[
                ("fs", vec![whole("fs")]),
                ("path", vec![member("join", "join"), member("r", "resolve")]),
                ("./g", vec![member("g", "g")]),
                ("./later", vec![]),
            ],
        );
    }

    /// An inline member read off `await import()` or `require()`, and a
    /// `.then(...)` callback on `import()`, bind the names they take (#755).
    /// Wrapping the promise or using `.catch` binds nothing.
    #[test]
    fn dynamic_import_calls_and_then_callbacks_bind_their_names() {
        let js = "(await import(\"./a\")).load();\n\
                  (await import(\"./b\"))?.open();\n\
                  (await import(\"./c\"))[\"run\"]();\n\
                  require(\"./d\").serve();\n\
                  import(\"./e\").then(({ load, go: run }) => load() + run());\n\
                  import(\"./f\").then(m => m.load());\n\
                  import(\"./g\").then(function ({ load = fallback }) { load(); });\n\
                  await import(\"./h\").then(({ load }) => load());\n\
                  wrap(import(\"./i\")).then(({ load }) => load());\n\
                  import(\"./j\").catch(({ load }) => load());\n\
                  import(\"./k\").then(handle);\n\
                  import(\"./m\").then(() => load());\n\
                  const { load } = await wrap(import(\"./n\"));\n";
        let expected = [
            ("./a", vec![member("load", "load")]),
            ("./b", vec![member("open", "open")]),
            ("./c", vec![member("run", "run")]),
            ("./d", vec![member("serve", "serve")]),
            ("./e", vec![member("load", "load"), member("run", "go")]),
            ("./f", vec![whole("m")]),
            ("./g", vec![member("load", "load")]),
            ("./h", vec![member("load", "load")]),
            ("./i", vec![]),
            ("./j", vec![]),
            ("./k", vec![]),
            ("./m", vec![]),
            ("./n", vec![]),
        ];
        for lang in [Lang::JavaScript, Lang::TypeScript, Lang::Tsx] {
            assert_binds(js, lang, &expected);
        }
        let ts = "import(\"./t\").then(({ load }: Mod) => load());\n";
        for lang in [Lang::TypeScript, Lang::Tsx] {
            assert_binds(ts, lang, &[("./t", vec![member("load", "load")])]);
        }
    }

    #[test]
    fn typescript_type_imports_and_import_require_bind_their_names() {
        let ts = "import type { T } from \"./t\";\nimport x = require(\"./x\");\n";
        assert_binds(
            ts,
            Lang::TypeScript,
            &[("./t", vec![member("T", "T")]), ("./x", vec![whole("x")])],
        );
    }

    /// Node adds only `.js` to a specifier, and TypeScript never supports
    /// omitting `.mts` or `.cts`.
    #[test]
    fn only_a_written_extension_names_an_mts_or_cts_file() {
        let tmp = tempfile::tempdir().unwrap();
        write_tree(
            tmp.path(),
            &[
                ("m.mts", ""),
                ("c.cts", ""),
                ("bare.ts", "import \"./m\";\nimport \"./c\";\n"),
                ("full.ts", "import \"./m.mjs\";\nimport \"./c.cjs\";\n"),
            ],
        );
        assert_eq!(related(tmp.path(), "bare.ts"), [""; 0]);
        assert_eq!(related(tmp.path(), "full.ts"), ["m.mts", "c.cts"]);
    }

    /// A bare specifier names an installed package, never the file of that
    /// name beside the importer.
    #[test]
    fn a_bare_specifier_names_no_file_beside_it() {
        let tmp = tempfile::tempdir().unwrap();
        write_tree(
            tmp.path(),
            &[("ledger.js", ""), ("app.js", "import \"ledger\";\n")],
        );
        assert_eq!(related(tmp.path(), "app.js"), [""; 0]);
    }

    #[test]
    fn a_statement_passes_on_the_names_it_exports() {
        for (statement, expected) in [
            ("import * as ns from \"m\"", vec![]),
            ("import { a } from \"m\"", vec![]),
            ("import a from \"m\"", vec![]),
            ("export * from \"m\"", vec![Binding::Glob]),
            ("export * as ns from \"m\"", vec![whole("ns")]),
            ("export { a } from \"m\"", vec![member("a", "a")]),
            (
                "export{ a as b, default as c } from \"m\"",
                vec![member("b", "a"), member("c", "default")],
            ),
            ("  export * from \"m\"", vec![Binding::Glob]),
            ("const a = require(\"m\")", vec![]),
        ] {
            for lang in [Lang::JavaScript, Lang::TypeScript] {
                let references = references(&parse(statement, lang));
                let passed = match references[0].passes() {
                    Passes::Names(names) => names.clone(),
                    _ => Vec::new(),
                };
                assert_eq!(passed, expected, "{lang:?} {statement}");
            }
        }
    }

    #[test]
    fn a_file_exports_names_by_statements_that_name_no_module() {
        for (content, expected) in [
            (
                "export { a, b as c };\n",
                vec![member("a", "a"), member("c", "b")],
            ),
            ("export default a;\n", vec![member("default", "a")]),
            (
                "export default { a, b: c, d: 1 };\n",
                vec![member("a", "a"), member("b", "c")],
            ),
            ("export { a } from \"m\";\nexport const b = a;\n", vec![]),
            ("module.exports = a;\n", vec![member("default", "a")]),
            (
                "exports = module.exports = { a, 'b-c': d };\n",
                vec![member("a", "a"), member("b-c", "d")],
            ),
            (
                "exports.a = b;\nmodule.exports['c'] = d;\nother.a = b;\nexports.e = 1;\n",
                vec![member("a", "b"), member("c", "d")],
            ),
            ("function f() { module.exports = a; }\n", vec![]),
        ] {
            let parsed = parse(content, Lang::JavaScript);
            assert_eq!(exported(parsed.root(), content), expected, "{content}");
        }
        let assigned = "export = a;\n";
        let parsed = parse(assigned, Lang::TypeScript);
        assert_eq!(exported(parsed.root(), assigned), [member("default", "a")]);
    }
}

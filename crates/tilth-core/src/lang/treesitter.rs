//! Shared tree-sitter utilities used by symbol search and caller search.

use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

/// Definition node kinds across tree-sitter grammars.
pub(crate) const DEFINITION_KINDS: &[&str] = &[
    // Functions
    "function_declaration",
    "function_definition",
    "function_item",
    "method_definition",
    "method_declaration",
    "generator_function_declaration",
    // Members declared without a body: every kind in `BODILESS_MEMBER_KINDS`
    // but Go's `method_elem`, which Go's own list holds. Each is the
    // declaration of its member, as a bodiless Java or C# `method_declaration` is.
    "function_signature_item",
    "method_signature",
    "abstract_method_signature",
    "function_signature",
    "protocol_function_declaration",
    // Classes, structs & Kotlin objects
    "class_declaration",
    "class_definition",
    "abstract_class_declaration",
    "struct_item",
    "union_item",
    "struct_declaration",
    "record_declaration",
    "annotation_type_declaration",
    "object_declaration",
    "object_definition",
    // Interfaces & types (TS)
    "interface_declaration",
    "trait_declaration",
    "trait_definition",
    "protocol_declaration",
    "type_alias_declaration",
    "type_item",
    // Enums
    "enum_item",
    "enum_declaration",
    // Variables, constants & properties (Kotlin, C#, Swift, Scala)
    "lexical_declaration",
    "variable_declaration",
    "variable_assignment", // Bash top-level assignments (bash-only today; a future grammar reusing this node kind would inherit definition_weight 60)
    "const_item",
    "const_declaration",
    "static_item",
    "property_declaration",
    "val_definition",
    "var_definition",
    // Rust-specific
    "trait_item",
    "impl_item",
    "mod_item",
    "macro_definition",
    // Namespaces and modules (C++, PHP, C#, TS, Ruby)
    "namespace_definition",
    "namespace_declaration",
    "file_scoped_namespace_declaration",
    "internal_module",
    "module",
    // Ruby. `class` is also a JS/TS class expression, which defines its name
    // the same way.
    "class",
    "method",
    "singleton_method",
    // Python
    "decorated_definition",
    // Go
    "type_declaration",
    // Exports
    "export_statement",
];

/// Nodes that wrap a declaration to add a modifier: `export`, Python
/// decorators, a TS `declare`, Bash's `export`, `local` and `declare`. The
/// declaration inside is the definition. The wrapper is not a second one,
/// and it adds no nesting.
pub const WRAPPER_KINDS: &[&str] = &[
    "export_statement",
    "decorated_definition",
    "ambient_declaration",
    "declaration_command",
];

/// Type-like nodes whose body holds members: classes, structs, traits,
/// interfaces, impls, objects and modules. Their body adds no nesting of its
/// own, and a member's enclosing scope is qualified by the nearest one.
pub const TYPE_KINDS: &[&str] = &[
    "class_declaration",
    "class_definition",
    "abstract_class_declaration",
    "class",
    "class_specifier",
    "struct_specifier",
    "union_specifier",
    "struct_item",
    "struct_declaration",
    "record_declaration",
    "impl_item",
    "interface_declaration",
    "trait_item",
    "trait_declaration",
    "trait_definition",
    "protocol_declaration",
    "object_declaration",
    "object_definition",
    "companion_object",
    "type_declaration",
    "enum_item",
    "enum_declaration",
    "module",
    "mod_item",
    "internal_module",
    "namespace_definition",
    "namespace_declaration",
];

/// Nodes that decorate the definition after them and sit beside it in the
/// tree: Python and TypeScript-member decorators, Rust attributes. (A Java
/// annotation or a TypeScript class decorator is inside its declaration.)
const DECORATOR_KINDS: &[&str] = &["decorator", "attribute_item"];

/// When `line` (1-based) holds a decorator or attribute, the line the
/// definition it decorates starts on. A decorator line belongs to its
/// definition, though the definition's own node may start below it. `None`
/// when the line holds no decorator or the file does not parse.
#[must_use]
pub fn decorated_definition_line(
    content: &str,
    lang: crate::types::Lang,
    line: u32,
) -> Option<u32> {
    let row = (line as usize).checked_sub(1)?;
    let text = content.lines().nth(row)?;
    let column = text.len() - text.trim_start().len();
    let language = crate::lang::outline::outline_language(lang)?;
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&language).ok()?;
    let tree = parser.parse(content, None)?;
    let point = tree_sitter::Point { row, column };
    let mut node = tree.root_node().descendant_for_point_range(point, point);
    while let Some(n) = node {
        if DECORATOR_KINDS.contains(&n.kind()) {
            let mut next = n.next_named_sibling();
            while let Some(sibling) = next {
                if DECORATOR_KINDS.contains(&sibling.kind()) || sibling.kind().contains("comment") {
                    next = sibling.next_named_sibling();
                } else {
                    break;
                }
            }
            return next.map(|d| d.start_position().row as u32 + 1);
        }
        node = n.parent();
    }
    None
}

/// The first row of the decorators or attributes beside definition `node`
/// (the decorators of a Python `decorated_definition`, a TypeScript
/// member's, a Rust item's attributes), with comments between them. `None`
/// when no decorator sits right before it.
#[must_use]
pub fn decorators_start(node: tree_sitter::Node) -> Option<usize> {
    let mut first = None;
    let mut prev = node.prev_named_sibling();
    while let Some(sibling) = prev {
        if DECORATOR_KINDS.contains(&sibling.kind()) {
            first = Some(sibling.start_position().row);
        } else if !sibling.kind().contains("comment") {
            break;
        }
        prev = sibling.prev_named_sibling();
    }
    first
}

/// Nodes whose body opens a local scope: functions, methods, constructors,
/// closures and accessors, across every grammar. A variable declared inside
/// one is local, so it is not a definition.
pub const FUNCTION_KINDS: &[&str] = &[
    "function_declaration",
    "function_definition",
    "function_item",
    "method_definition",
    "method_declaration",
    "method",
    "singleton_method",
    "constructor_declaration",
    "compact_constructor_declaration",
    "secondary_constructor",
    "init_declaration",
    "deinit_declaration",
    "arrow_function",
    "function_expression",
    "function",
    "generator_function",
    "generator_function_declaration",
    "func_literal",
    "closure_expression",
    "lambda",
    "lambda_expression",
    "lambda_literal",
    "anonymous_function",
    "anonymous_method_expression",
    "local_function_statement",
    "accessor_declaration",
    "getter",
    "setter",
    "computed_getter",
    "computed_setter",
    "class_static_block",
    "static_initializer",
    "anonymous_initializer",
];

/// Definition and declaration kinds that bind a variable, constant,
/// property or field. Declared inside a function body they are locals: a
/// Python assignment, or a property of a type written in a TypeScript
/// function's signature.
const BINDING_KINDS: &[&str] = &[
    "lexical_declaration",
    "variable_declaration",
    "variable_assignment",
    "const_item",
    "static_item",
    "property_declaration",
    "val_definition",
    "var_definition",
    "var_spec",
    "const_spec",
    "assignment",
    "property_signature",
];

/// Whether definition `node` binds a variable local to a function: a binding
/// declared in a function (see [`binds_in_function`]) that the language
/// scopes to it. A Bash assignment is local only when `local`, `declare` or
/// `typeset` declares it (`declare -g` makes it global): a plain `VAR=1` in
/// a function sets a global.
#[must_use]
pub fn is_local_binding(node: tree_sitter::Node, lines: &[&str]) -> bool {
    if node.kind() == "variable_assignment" && !is_bash_local_declaration(node.parent(), lines) {
        return false;
    }
    binds_in_function(node)
}

/// Whether definition `node` is a binding kind whose nearest enclosing
/// function or type is a function. Code in its initializer runs when the
/// function runs, so a caller label names the function, whether or not the
/// binding outlives it.
#[must_use]
pub fn binds_in_function(node: tree_sitter::Node) -> bool {
    if !BINDING_KINDS.contains(&node.kind()) {
        return false;
    }
    let mut parent = node.parent();
    while let Some(p) = parent {
        if FUNCTION_KINDS.contains(&p.kind()) {
            return true;
        }
        if TYPE_KINDS.contains(&p.kind()) {
            return false;
        }
        parent = p.parent();
    }
    false
}

/// Whether `node` is a Bash `local`, `declare` or `typeset` command, without
/// the `-g` that makes `declare` global. Flags combine in one word: `-gA`.
fn is_bash_local_declaration(node: Option<tree_sitter::Node>, lines: &[&str]) -> bool {
    let Some(node) = node.filter(|n| n.kind() == "declaration_command") else {
        return false;
    };
    let mut cursor = node.walk();
    let mut children = node.children(&mut cursor);
    let local = children
        .next()
        .is_some_and(|k| matches!(k.kind(), "local" | "declare" | "typeset"));
    let global = |c: tree_sitter::Node| {
        c.kind() == "word"
            && node_text_simple(c, lines, NodeTextMode::Full)
                .strip_prefix('-')
                .is_some_and(|flags| flags.contains('g'))
    };
    local && !children.any(global)
}

/// C and C++ type specifiers. With a body they define a type; without one
/// (`struct point *p`, `class Forward;`) they name a type defined elsewhere.
const C_TYPE_SPECIFIERS: &[&str] = &[
    "class_specifier",
    "struct_specifier",
    "union_specifier",
    "enum_specifier",
];

/// Whether `node` is a C/C++ type specifier that names an existing type rather
/// than defining one: `struct point` with no `{ ... }` body.
pub(crate) fn is_type_reference(node: tree_sitter::Node) -> bool {
    C_TYPE_SPECIFIERS.contains(&node.kind()) && node.child_by_field_name("body").is_none()
}

/// Nodes that group definitions without adding a scope of their own: C
/// preprocessor conditionals (an include guard wraps a whole header), C++
/// `extern "C" { ... }` blocks and `template <...>` prefixes. The definitions
/// inside count as if the wrapper were not there.
pub const PASS_THROUGH_KINDS: &[&str] = &[
    "preproc_if",
    "preproc_ifdef",
    "preproc_elif",
    "preproc_elifdef",
    "preproc_else",
    "linkage_specification",
    "template_declaration",
];

/// Namespace nodes (C++, C#, PHP, Rust `mod`, TS `namespace`, Ruby and TS
/// `module`). A namespace is a definition with a name, but it does not nest
/// its members the way a class does. Python's root node is also a `module`;
/// a root is never a namespace, so callers judge only nodes with a parent.
pub const NAMESPACE_KINDS: &[&str] = &[
    "namespace_declaration",
    "namespace_definition",
    "file_scoped_namespace_declaration",
    "mod_item",
    "internal_module",
    "module",
];

/// Whether `node` is one of `kinds`, or the body of one: its `body` field or
/// its `declaration_list` (`namespace geo { ... }`, `extern "C" { ... }`,
/// `module Shop ... end`). A body that is itself a definition is not a
/// container: `extern "C" int f(void) { ... }` holds the function `f`.
/// `parent` is `node`'s parent; a caller walking down the tree passes the
/// one it holds, since `Node::parent` walks from the root.
#[must_use]
pub fn is_or_body_of(
    node: tree_sitter::Node,
    parent: Option<tree_sitter::Node>,
    kinds: &[&str],
) -> bool {
    kinds.contains(&node.kind())
        || parent.is_some_and(|p| {
            kinds.contains(&p.kind())
                && (node.kind() == "declaration_list"
                    || (p.child_by_field_name("body") == Some(node)
                        && !DEFINITION_KINDS.contains(&node.kind())))
        })
}

/// Follow a declarator chain down to the node that holds the declared name.
///
/// A C/C++ declaration keeps its name at the bottom of a chain of declarators:
/// `int *make(void)` is a pointer declarator around a function declarator
/// around `make`. Reference and parenthesised declarators hold their inner
/// declarator as an unnamed child. In C++ the name can also sit behind a scope
/// (`Shape::sides`) or template arguments (`biggest<int>`); the declared name
/// is the last segment. JS, TS and Java `variable_declarator`s keep theirs in
/// a `name` field.
#[must_use]
pub fn declared_name(mut node: tree_sitter::Node) -> tree_sitter::Node {
    loop {
        let kind = node.kind();
        let inner = if kind == "qualified_identifier" || kind == "template_function" {
            node.child_by_field_name("name")
        } else if kind == "pattern" {
            // A Swift pattern: `var size` in a protocol holds its name.
            node.child_by_field_name("bound_identifier")
        } else if kind == "variable_name" {
            // A PHP `$count` holds the name without its `$`.
            node.named_child(0)
        } else if kind.ends_with("declarator") {
            node.child_by_field_name("declarator")
                .or_else(|| node.child_by_field_name("name"))
                .or_else(|| node.named_child(0))
        } else {
            None
        };
        match inner {
            Some(next) => node = next,
            None => return node,
        }
    }
}

/// The text of a declared-name node. A C++ conversion operator
/// (`operator bool() const`) carries its parameter list as a declarator of its
/// own; its name is the text before that declarator.
fn name_text(node: tree_sitter::Node, lines: &[&str]) -> String {
    if node.kind() == "operator_cast" {
        if let Some(params) = node.child_by_field_name("declarator") {
            let start = node.start_position();
            let end = params.start_position();
            if start.row == end.row && start.row < lines.len() {
                if let Some(text) = lines[start.row].get(start.column..end.column) {
                    return text.trim_end().to_string();
                }
            }
        }
    }
    node_text_simple(node, lines, NodeTextMode::Full)
}

/// The weight of a member declared without a body: below the body that
/// implements it.
pub(crate) const BODILESS_MEMBER_WEIGHT: u16 = 50;

/// The node kinds of a member declared without a body, in every grammar:
/// a Rust trait method, a TS interface method, abstract method, overload or
/// `declare function`, a Swift protocol method and a Go interface method.
/// Each names a member but holds no code a call could run. A Java or C#
/// `method_declaration` without a body is one too, though its kind is not
/// here: the same kind has a body on a class.
pub(crate) const BODILESS_MEMBER_KINDS: &[&str] = &[
    "function_signature_item",
    "method_signature",
    "abstract_method_signature",
    "function_signature",
    "protocol_function_declaration",
    "method_elem",
];

/// A member declared without a body: one of [`BODILESS_MEMBER_KINDS`], a
/// bodiless Java or C# `method_declaration`, or a C or C++ declaration of a
/// function (`int run();` in a class, a prototype outside one).
#[must_use]
pub fn is_bodiless_declaration(node: tree_sitter::Node) -> bool {
    match node.kind() {
        "method_declaration" => node.child_by_field_name("body").is_none(),
        "field_declaration" | "declaration" => declares_function(node),
        kind => BODILESS_MEMBER_KINDS.contains(&kind),
    }
}

/// Whether a C or C++ declaration declares a function: its declarator is a
/// function declarator, behind any pointer or reference to the return type
/// (`int *make();`, `T& get();`). A pointer to a function (`void (*cb)(int)`)
/// is a function declarator around a parenthesised one, and declares data.
fn declares_function(node: tree_sitter::Node) -> bool {
    let mut declarator = node.child_by_field_name("declarator");
    while let Some(d) = declarator {
        match d.kind() {
            "function_declarator" => {
                return d
                    .child_by_field_name("declarator")
                    .is_some_and(|name| name.kind() != "parenthesized_declarator");
            }
            "pointer_declarator" | "reference_declarator" => {
                declarator = d
                    .child_by_field_name("declarator")
                    .or_else(|| d.named_child(0));
            }
            _ => return false,
        }
    }
    false
}

/// The name assignment `node` binds when its target is a `target` node:
/// Python's `identifier`, Ruby's `constant`. `None` for any other target
/// (an attribute, a subscript, a tuple to unpack).
#[must_use]
pub fn assigned_name(node: tree_sitter::Node, lines: &[&str], target: &str) -> Option<String> {
    node.child_by_field_name("left")
        .filter(|left| left.kind() == target)
        .map(|left| node_text_simple(left, lines, NodeTextMode::Full))
}

/// Whether assignment `node`, which binds `name`, rebinds it: an earlier
/// statement of the same scope bound it already, by an assignment, a `def`
/// or a `class` (`binds` gives the name a node binds), or a Python import
/// (`import ujson` before `ujson = None`). Python and Ruby
/// declare a name by assigning it, so its first binding in a scope is its
/// definition and a later one is a use. The scope is the nearest enclosing
/// function or type, else the file; a nested function or type is a scope of
/// its own and is not searched. Only an assignment rebinds.
#[must_use]
pub fn rebinds(
    node: tree_sitter::Node,
    name: &str,
    lines: &[&str],
    binds: impl Fn(tree_sitter::Node) -> Option<String>,
) -> bool {
    if node.kind() != "assignment" {
        return false;
    }
    let opens_scope =
        |n: tree_sitter::Node| FUNCTION_KINDS.contains(&n.kind()) || TYPE_KINDS.contains(&n.kind());
    let mut scope = node;
    while let Some(parent) = scope.parent() {
        scope = parent;
        if opens_scope(parent) {
            break;
        }
    }
    // A preorder walk meets every earlier statement before `node`, and
    // `node` before anything after it.
    let mut cursor = scope.walk();
    if !cursor.goto_first_child() {
        return false;
    }
    loop {
        let n = cursor.node();
        if n.start_byte() >= node.start_byte() {
            return false;
        }
        if binds(n).is_some_and(|bound| bound == name) || imports(n, lines, name) {
            return true;
        }
        if opens_scope(n) || !cursor.goto_first_child() {
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    return false;
                }
            }
        }
    }
}

/// Whether Python import `node` binds `name`: `import a.b` binds `a`,
/// `from m import a` binds `a`, and `import a as b` or `from m import a as b`
/// binds `b`.
fn imports(node: tree_sitter::Node, lines: &[&str], name: &str) -> bool {
    let from = match node.kind() {
        "import_statement" => false,
        "import_from_statement" => true,
        _ => return false,
    };
    let mut cursor = node.walk();
    let bound = node
        .children_by_field_name("name", &mut cursor)
        .filter_map(|imported| match imported.kind() {
            "aliased_import" => imported.child_by_field_name("alias"),
            "dotted_name" if from => Some(imported),
            "dotted_name" => imported.named_child(0),
            _ => None,
        })
        .any(|n| node_text_simple(n, lines, NodeTextMode::Full) == name);
    bound
}

/// Extract the name defined by a tree-sitter definition node.
///
/// Walks standard field names (`name`, `identifier`, `declarator`), follows
/// declarator chains to the declared identifier, and handles export
/// statements and JS/TS/C# variable declarations. A C/C++ type specifier
/// without a body defines nothing, so it has no name.
#[must_use]
pub fn extract_definition_name(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    if is_type_reference(node) {
        return None;
    }

    // Try standard field names. A JavaScript class field names itself in
    // `property`.
    for field in &["name", "identifier", "declarator", "property"] {
        if let Some(child) = node.child_by_field_name(field) {
            let text = name_text(declared_name(child), lines);
            if !text.is_empty() {
                return Some(text);
            }
        }
    }

    // For export_statement, check the declaration child
    if node.kind() == "export_statement" {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if DEFINITION_KINDS.contains(&child.kind()) {
                return extract_definition_name(child, lines);
            }
        }
    }

    // JS/TS `lexical_declaration` and C# `variable_declaration` store the
    // identifier inside a `variable_declarator` child (field "declarations" /
    // unnamed children), not as a direct named field on the declaration node.
    // Walk children to find the first `variable_declarator` and pull its `name`.
    if node.kind() == "lexical_declaration" || node.kind() == "variable_declaration" {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() == "variable_declarator" {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let text = node_text_simple(name_node, lines, NodeTextMode::Full);
                    if !text.is_empty() {
                        return Some(text);
                    }
                }
            }
        }
    }

    // A Scala `val x = 1` binds a pattern; only a plain identifier names one
    // symbol (`val (a, b) = ...` binds a tuple).
    if let Some(pattern) = node.child_by_field_name("pattern") {
        if pattern.kind() == "identifier" {
            return Some(node_text_simple(pattern, lines, NodeTextMode::Full));
        }
    }

    // A Kotlin `property_declaration` and a PHP `const_declaration` or
    // `property_declaration` name their symbol in a child: a
    // `variable_declaration`, a `const_element` or a `property_element`,
    // whose first named child is the name (a PHP `$count`, without its `$`).
    if node.kind() == "property_declaration" || node.kind() == "const_declaration" {
        let mut cursor = node.walk();
        let holder = node.children(&mut cursor).find(|c| {
            matches!(
                c.kind(),
                "variable_declaration" | "const_element" | "property_element"
            )
        });
        if let Some(name_node) = holder.and_then(|h| h.named_child(0)) {
            let text = node_text_simple(declared_name(name_node), lines, NodeTextMode::Full);
            if !text.is_empty() {
                return Some(text);
            }
        }
    }

    None
}

/// Controls how [`node_text_simple`] renders a node that spans multiple lines.
#[derive(Clone, Copy)]
pub enum NodeTextMode {
    /// Return the node's start line untruncated.
    Full,
    /// Truncate the node's start line to roughly 80 characters.
    Truncated,
}

/// Returns a node's text from pre-split source lines.
///
/// For a single-line node, returns its exact slice. For a multi-line node,
/// returns only the start line (start column to end-of-line) — never the full
/// multi-line span; `mode` then decides whether that start line is returned in
/// full or truncated.
#[must_use]
pub fn node_text_simple(node: tree_sitter::Node, lines: &[&str], mode: NodeTextMode) -> String {
    let row = node.start_position().row;
    let col_start = node.start_position().column;
    let end_row = node.end_position().row;
    if row < lines.len() && row == end_row {
        let col_end = node.end_position().column.min(lines[row].len());
        lines[row][col_start..col_end].to_string()
    } else if row < lines.len() {
        let text = &lines[row][col_start..];
        match mode {
            NodeTextMode::Full => text.to_string(),
            NodeTextMode::Truncated => {
                if text.len() > 80 {
                    format!("{}...", crate::types::truncate_str(text, 77))
                } else {
                    text.to_string()
                }
            }
        }
    } else {
        String::new()
    }
}

/// Extract trait name from Rust `impl Trait for Type` node.
/// Returns None for inherent impls (no trait).
#[must_use]
pub fn extract_impl_trait(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    let trait_node = node.child_by_field_name("trait")?;
    Some(node_text_simple(trait_node, lines, NodeTextMode::Full))
}

/// Extract implementing type from Rust `impl ... for Type` node.
#[must_use]
pub fn extract_impl_type(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    let type_node = node.child_by_field_name("type")?;
    Some(node_text_simple(type_node, lines, NodeTextMode::Full))
}

/// Extract implemented interface names from TS/Java class declaration.
/// Walks `implements_clause` (TS) and `super_interfaces` (Java) children.
#[must_use]
pub fn extract_implemented_interfaces(node: tree_sitter::Node, lines: &[&str]) -> Vec<String> {
    let mut interfaces = Vec::new();
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "implements_clause" || child.kind() == "super_interfaces" {
            let mut inner = child.walk();
            for ident in child.children(&mut inner) {
                if ident.kind().contains("identifier") {
                    let text = node_text_simple(ident, lines, NodeTextMode::Full);
                    if !text.is_empty() {
                        interfaces.push(text);
                    }
                }
            }
        }
    }
    interfaces
}

// ---------------------------------------------------------------------------
// Elixir-specific definition helpers
// ---------------------------------------------------------------------------

/// Find the `arguments` child of an Elixir `call` node.
/// In tree-sitter-elixir, `arguments` is a node kind, not a named field,
/// so `child_by_field_name("arguments")` doesn't work.
pub(crate) fn elixir_arguments(node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let mut cursor = node.walk();
    // Node is Copy (arena index) — the returned node survives cursor drop.
    let result = node.children(&mut cursor).find(|c| c.kind() == "arguments");
    result
}

/// Extract function name from the first argument of a `def`/`defp`/`defmacro` call.
///
/// The first argument can be:
/// - `call` node: `def greet(name)` → target is `greet`
/// - `identifier` node: `def bar, do: :ok` → text is `bar`
/// - `binary_operator` with `when`: `def foo(x) when x > 0` → unwrap left, then recurse
pub(crate) fn elixir_extract_func_head_name(
    node: tree_sitter::Node,
    lines: &[&str],
) -> Option<String> {
    match node.kind() {
        "call" => node
            .child_by_field_name("target")
            .map(|t| node_text_simple(t, lines, NodeTextMode::Full)),
        "identifier" => Some(node_text_simple(node, lines, NodeTextMode::Full)),
        "binary_operator" => {
            // Guard clause: `foo(x) when x > 0` → left is the function head
            let left = node.child_by_field_name("left")?;
            elixir_extract_func_head_name(left, lines)
        }
        _ => None,
    }
}

/// Semantic weight for definition kinds. Primary declarations rank highest.
pub(crate) fn definition_weight(kind: &str) -> u16 {
    match kind {
        "function_declaration"
        | "function_definition"
        | "function_item"
        | "generator_function_declaration"
        | "method_definition"
        | "method_declaration"
        | "method"
        | "singleton_method"
        | "class_declaration"
        | "class_definition"
        | "abstract_class_declaration"
        | "class"
        | "struct_item"
        | "union_item"
        | "struct_declaration"
        | "record_declaration"
        | "annotation_type_declaration"
        | "interface_declaration"
        | "trait_declaration"
        | "trait_definition"
        | "protocol_declaration"
        | "trait_item"
        | "enum_item"
        | "enum_declaration"
        | "type_item"
        | "type_declaration"
        | "type_spec"
        | "type_alias"
        | "class_specifier"
        | "struct_specifier"
        | "union_specifier"
        | "enum_specifier"
        | "type_definition"
        | "alias_declaration" => 100,
        "impl_item" | "object_declaration" | "object_definition" => 90,
        "const_item"
        | "const_declaration"
        | "constant_declaration"
        | "const_spec"
        | "static_item"
        | "macro_definition"
        | "preproc_def"
        | "preproc_function_def" => 80,
        // Fields rank with properties, below the functions and types that
        // may share their name.
        "mod_item"
        | "namespace_definition"
        | "namespace_declaration"
        | "file_scoped_namespace_declaration"
        | "internal_module"
        | "module"
        | "property_declaration"
        | "protocol_property_declaration"
        | "property_signature"
        | "field_declaration"
        | "field_definition"
        | "public_field_definition"
        | "val_definition"
        | "var_definition" => 70,
        "variable_assignment" => 60,
        // A Python or Ruby assignment binds a name as a JS `const` does.
        "lexical_declaration" | "variable_declaration" | "var_spec" | "assignment" => 40,
        // Bodiless member declarations (trait, interface and abstract
        // methods) rank below the bodies that implement them.
        _ => BODILESS_MEMBER_WEIGHT,
    }
}

/// A stable key for a grammar: `(node_kind_count, field_count)`, which
/// differs for every grammar tilth ships. `Language::name()` would not do,
/// because grammars older than ABI 15 (tree-sitter-kotlin-ng) return `None`.
fn grammar_key(ts_lang: &tree_sitter::Language) -> (usize, usize) {
    (ts_lang.node_kind_count(), ts_lang.field_count())
}

/// `query_str` compiled for `ts_lang`, compiled on first use and kept for
/// the life of the process. Returns `None` if it does not compile.
///
/// The lock is held only to look the query up, or to compile it once, so
/// threads matching files in parallel run their matches side by side.
/// Each query is leaked to get the `'static` borrow that lets matching run
/// without the lock. The leak is bounded: one query per grammar and query
/// text, and tilth passes only the fixed query strings in its source.
pub fn compiled_query(
    ts_lang: &tree_sitter::Language,
    query_str: &'static str,
) -> Option<&'static tree_sitter::Query> {
    #[expect(
        clippy::type_complexity,
        reason = "by design: a key tuple and a map under a lock; a type alias would only rename it"
    )]
    static COMPILED: LazyLock<Mutex<HashMap<((usize, usize), &str), &tree_sitter::Query>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    let mut compiled = COMPILED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match compiled.entry((grammar_key(ts_lang), query_str)) {
        Entry::Occupied(e) => Some(*e.get()),
        Entry::Vacant(e) => {
            let query = tree_sitter::Query::new(ts_lang, query_str).ok()?;
            Some(*e.insert(Box::leak(Box::new(query))))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The outline lists a bodiless member because symbol search counts it
    /// as a definition: each kind is one in some language.
    #[test]
    fn every_bodiless_member_kind_is_a_definition_kind() {
        for kind in BODILESS_MEMBER_KINDS {
            assert!(
                crate::lang::mod_all_langs_for_test()
                    .iter()
                    .any(|&lang| crate::lang::spec::spec(lang)
                        .definition_kinds
                        .contains(kind)),
                "{kind} is no definition kind in any language"
            );
        }
    }

    #[test]
    fn node_text_mode_controls_multiline_truncation() {
        let first_line =
            "pub fn very_long_function_name_with_enough_characters_to_force_truncation_for_outline_test() {";
        let source = format!("{first_line}\n}}\n");
        let lines: Vec<&str> = source.lines().collect();
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .expect("rust parser should load");
        let tree = parser
            .parse(&source, None)
            .expect("rust source should parse");
        let node = tree
            .root_node()
            .named_child(0)
            .expect("source should contain a function node");

        assert_eq!(
            node_text_simple(node, &lines, NodeTextMode::Full),
            first_line
        );
        assert_eq!(
            node_text_simple(node, &lines, NodeTextMode::Truncated),
            format!("{}...", &first_line[..77])
        );
    }
    use crate::lang::outline::outline_language;
    use crate::types::Lang;

    #[test]
    fn definition_weight_covers_every_tier() {
        // 100 — primary declarations, one per source language shape
        // (Rust function_item/enum_item, TS class_declaration/interface_declaration,
        // TS abstract classes, Ruby methods and classes).
        assert_eq!(definition_weight("function_item"), 100);
        assert_eq!(definition_weight("class_declaration"), 100);
        assert_eq!(definition_weight("interface_declaration"), 100);
        assert_eq!(definition_weight("enum_item"), 100);
        assert_eq!(definition_weight("abstract_class_declaration"), 100);
        assert_eq!(definition_weight("method"), 100);
        assert_eq!(definition_weight("singleton_method"), 100);
        assert_eq!(definition_weight("generator_function_declaration"), 100);
        assert_eq!(definition_weight("class"), 100);
        // C/C++ types rank with the other languages' types.
        for kind in [
            "class_specifier",
            "struct_specifier",
            "union_specifier",
            "enum_specifier",
            "type_definition",
            "alias_declaration",
        ] {
            assert_eq!(definition_weight(kind), 100, "{kind}");
        }
        // Go specs rank with their counterparts: types, constants, variables.
        assert_eq!(definition_weight("type_spec"), 100);
        assert_eq!(definition_weight("type_alias"), 100);
        assert_eq!(definition_weight("const_spec"), 80);
        assert_eq!(definition_weight("var_spec"), 40);
        // 90 — impls / object-like declarations (Rust impl_item, Kotlin object_declaration).
        assert_eq!(definition_weight("impl_item"), 90);
        assert_eq!(definition_weight("object_declaration"), 90);
        // 80 — const/static.
        assert_eq!(definition_weight("const_item"), 80);
        assert_eq!(definition_weight("static_item"), 80);
        // 70 — module/namespace/property.
        assert_eq!(definition_weight("mod_item"), 70);
        assert_eq!(definition_weight("property_declaration"), 70);
        // 60 — Bash top-level assignment (special-cased above the 40 tier).
        assert_eq!(definition_weight("variable_assignment"), 60);
        // 40 — plain variable declarations (JS/TS lexical_declaration, C#/Kotlin variable_declaration).
        assert_eq!(definition_weight("lexical_declaration"), 40);
        assert_eq!(definition_weight("variable_declaration"), 40);
        // 80 — macros rank with constants.
        assert_eq!(definition_weight("macro_definition"), 80);
        assert_eq!(definition_weight("preproc_def"), 80);
        assert_eq!(definition_weight("constant_declaration"), 80);
        // 70 — fields and the properties a type declares rank with
        // properties, below functions and types.
        for kind in [
            "field_declaration",
            "field_definition",
            "public_field_definition",
            "property_signature",
            "protocol_property_declaration",
        ] {
            assert_eq!(definition_weight(kind), 70, "{kind}");
        }
        // 40 — a Python or Ruby assignment ranks with a JS `const`.
        assert_eq!(definition_weight("assignment"), 40);
        // 50 — unrecognized kind falls to the default tier, not 0.
        assert_eq!(definition_weight("comment"), 50);
    }

    /// Parse `src` with `lang`'s grammar and return the owned tree.
    fn parse(src: &str, lang: Lang) -> tree_sitter::Tree {
        let language = outline_language(lang).expect("grammar available for test language");
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).expect("grammar loads");
        parser.parse(src, None).expect("parse succeeds")
    }

    /// Depth-first search for the first descendant node of the given kind.
    fn find_by_kind<'a>(root: tree_sitter::Node<'a>, kind: &str) -> tree_sitter::Node<'a> {
        let mut cursor = root.walk();
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            if node.kind() == kind {
                return node;
            }
            stack.extend(node.children(&mut cursor));
        }
        panic!("no {kind} node found in parsed tree");
    }

    #[test]
    fn extract_definition_name_rust_function_item() {
        let src = "fn greet(name: &str) -> String { name.to_string() }\n";
        let tree = parse(src, Lang::Rust);
        let lines: Vec<&str> = src.lines().collect();
        let node = find_by_kind(tree.root_node(), "function_item");
        assert_eq!(
            extract_definition_name(node, &lines),
            Some("greet".to_string())
        );
    }

    #[test]
    fn extract_definition_name_python_class_definition() {
        let src = "class Widget:\n    pass\n";
        let tree = parse(src, Lang::Python);
        let lines: Vec<&str> = src.lines().collect();
        let node = find_by_kind(tree.root_node(), "class_definition");
        assert_eq!(
            extract_definition_name(node, &lines),
            Some("Widget".to_string())
        );
    }

    #[test]
    fn extract_definition_name_unwraps_export_statement() {
        // export_statement has no "name"/"identifier"/"declarator" field of its
        // own — extract_definition_name must recurse into the wrapped
        // function_declaration to find the name (the node.kind() == "export_statement"
        // branch).
        let src = "export function handler() {}\n";
        let tree = parse(src, Lang::TypeScript);
        let lines: Vec<&str> = src.lines().collect();
        let node = find_by_kind(tree.root_node(), "export_statement");
        assert_eq!(
            extract_definition_name(node, &lines),
            Some("handler".to_string())
        );
    }

    #[test]
    fn extract_definition_name_walks_lexical_declaration_declarator() {
        // lexical_declaration stores its identifier inside a child
        // variable_declarator, not as a direct field on the declaration node —
        // exercises the dedicated child-walk branch.
        let src = "const total = 42;\n";
        let tree = parse(src, Lang::TypeScript);
        let lines: Vec<&str> = src.lines().collect();
        let node = find_by_kind(tree.root_node(), "lexical_declaration");
        assert_eq!(
            extract_definition_name(node, &lines),
            Some("total".to_string())
        );
    }

    #[test]
    fn extract_definition_name_returns_none_when_no_name_field_present() {
        // impl_item has no "name"/"identifier"/"declarator" field and isn't
        // handled by any of the special-cased branches — must fall through to
        // None rather than panic or return an empty string.
        let src = "impl Widget {}\n";
        let tree = parse(src, Lang::Rust);
        let lines: Vec<&str> = src.lines().collect();
        let node = find_by_kind(tree.root_node(), "impl_item");
        assert_eq!(extract_definition_name(node, &lines), None);
    }

    #[test]
    fn extract_definition_name_follows_c_family_declarators_to_the_name() {
        // A C/C++ function's name sits at the bottom of its declarator chain:
        // inside a function declarator, wrapped by pointer, reference or
        // parenthesised declarators, and in C++ behind a scope or template
        // arguments. The defined name is that bottom identifier, never the
        // declarator text with its parameter list.
        let cases = [
            (Lang::C, "int add(int a, int b) { return a + b; }\n", "add"),
            (Lang::C, "int *make(void) { return 0; }\n", "make"),
            (Lang::C, "int (*pick(void))(int) { return 0; }\n", "pick"),
            (Lang::Cpp, "int &ref(int &x) { return x; }\n", "ref"),
            (Lang::Cpp, "int Shape::sides() { return 4; }\n", "sides"),
            (Lang::Cpp, "void a::b::deep() {}\n", "deep"),
            (Lang::Cpp, "Shape::~Shape() {}\n", "~Shape"),
            (
                Lang::Cpp,
                "bool operator==(int a, int b) { return true; }\n",
                "operator==",
            ),
            (
                Lang::Cpp,
                "Shape::operator bool() const { return true; }\n",
                "operator bool",
            ),
            (
                Lang::Cpp,
                "template <> int biggest<int>(int a) { return a; }\n",
                "biggest",
            ),
        ];
        for (lang, src, expected) in cases {
            let tree = parse(src, lang);
            let lines: Vec<&str> = src.lines().collect();
            let node = find_by_kind(tree.root_node(), "function_definition");
            assert_eq!(
                extract_definition_name(node, &lines).as_deref(),
                Some(expected),
                "{src}"
            );
        }
    }

    #[test]
    fn extract_definition_name_skips_c_type_references() {
        // `struct point { ... }` defines `point`; a bare `struct point` names
        // an existing type and defines nothing. A typedef defines the name in
        // its declarator, even behind a function-pointer declarator.
        let src = "struct point { int x; };\nstruct point *p;\ntypedef int (*cmp_fn)(int);\n";
        let tree = parse(src, Lang::C);
        let lines: Vec<&str> = src.lines().collect();
        let root = tree.root_node();
        let definition = root.named_child(0).expect("struct definition");
        let reference = root
            .named_child(1)
            .and_then(|d| d.child_by_field_name("type"))
            .expect("struct reference");
        let typedef = root.named_child(2).expect("typedef");
        assert_eq!(
            extract_definition_name(definition, &lines).as_deref(),
            Some("point")
        );
        assert_eq!(extract_definition_name(reference, &lines), None);
        assert_eq!(
            extract_definition_name(typedef, &lines).as_deref(),
            Some("cmp_fn")
        );
    }

    /// Python and Ruby bind a name at its first assignment in a scope; a
    /// later assignment, or one after a `def`, rebinds it. A nested function
    /// or class is a scope of its own.
    #[test]
    fn rebinds_finds_an_earlier_binding_in_the_same_scope() {
        let src = "MAX = 1\nMAX = 2\ndef f(): pass\nf = wrap(f)\nclass C:\n    MAX = 3\n    def m(self):\n        MAX = 4\ny = z = 5\nimport os.path, c as d\nfrom m import e, f as g\nos = d = e = g = h = 6\n";
        let tree = parse(src, Lang::Python);
        let lines: Vec<&str> = src.lines().collect();
        let binds = |n: tree_sitter::Node| match n.kind() {
            "assignment" => assigned_name(n, &lines, "identifier"),
            "function_definition" | "class_definition" => extract_definition_name(n, &lines),
            _ => None,
        };
        let mut assignments = Vec::new();
        let mut cursor = tree.root_node().walk();
        let mut stack = vec![tree.root_node()];
        while let Some(node) = stack.pop() {
            if node.kind() == "assignment" {
                assignments.push(node);
            }
            stack.extend(node.children(&mut cursor));
        }
        assignments.sort_by_key(tree_sitter::Node::start_byte);
        let verdicts: Vec<(usize, String, bool)> = assignments
            .iter()
            .map(|&a| {
                let name = binds(a).expect("a plain name");
                let rebound = rebinds(a, &name, &lines, binds);
                (a.start_position().row + 1, name, rebound)
            })
            .collect();
        let expect = |row, name: &str, rebound| (row, name.to_string(), rebound);
        assert_eq!(
            verdicts,
            [
                expect(1, "MAX", false),
                expect(2, "MAX", true),
                expect(4, "f", true),
                expect(6, "MAX", false),
                expect(8, "MAX", false),
                expect(9, "y", false),
                expect(9, "z", false),
                expect(12, "os", true),
                expect(12, "d", true),
                expect(12, "e", true),
                expect(12, "g", true),
                expect(12, "h", false),
            ]
        );
    }

    /// An assignment binds a name only when its target is a plain name of
    /// the kind asked for.
    #[test]
    fn assigned_name_reads_only_a_plain_target() {
        let src = "MAX = 1\nself.x = 2\na, b = 3, 4\n";
        let tree = parse(src, Lang::Python);
        let lines: Vec<&str> = src.lines().collect();
        let root = tree.root_node();
        let names: Vec<Option<String>> = (0..3)
            .map(|i| {
                let statement = root.named_child(i).expect("statement");
                let assignment = statement.named_child(0).expect("assignment");
                assigned_name(assignment, &lines, "identifier")
            })
            .collect();
        assert_eq!(names, [Some("MAX".to_string()), None, None]);

        let src = "LIMIT = 1\nlocal = 2\n";
        let tree = parse(src, Lang::Ruby);
        let lines: Vec<&str> = src.lines().collect();
        let root = tree.root_node();
        let constant = root.named_child(0).expect("assignment");
        let local = root.named_child(1).expect("assignment");
        assert_eq!(
            assigned_name(constant, &lines, "constant").as_deref(),
            Some("LIMIT")
        );
        assert_eq!(assigned_name(local, &lines, "constant"), None);
    }

    /// A C or C++ declaration declares a function when its declarator is a
    /// function declarator, behind any pointer or reference to the return
    /// type. A field that points to a function declares data.
    #[test]
    fn a_c_family_function_declaration_is_bodiless() {
        let src = "struct S {\n  int run();\n  int *make();\n  int &get();\n  void (*cb)(int);\n  int count;\n  S();\n};\nint add(int a);\nint total;\n";
        let tree = parse(src, Lang::Cpp);
        let lines: Vec<&str> = src.lines().collect();
        let body = find_by_kind(tree.root_node(), "field_declaration_list");
        let mut cursor = body.walk();
        let members: Vec<(String, bool)> = body
            .named_children(&mut cursor)
            .map(|m| {
                let name = extract_definition_name(m, &lines).expect("a member name");
                (name, is_bodiless_declaration(m))
            })
            .collect();
        let member = |name: &str, bodiless| (name.to_string(), bodiless);
        assert_eq!(
            members,
            [
                member("run", true),
                member("make", true),
                member("get", true),
                member("cb", false),
                member("count", false),
                member("S", true),
            ]
        );
        let root = tree.root_node();
        let prototype = root.named_child(1).expect("prototype");
        let variable = root.named_child(2).expect("variable");
        assert!(is_bodiless_declaration(prototype));
        assert!(!is_bodiless_declaration(variable));
    }

    /// A field names itself in its grammar's own way: a JavaScript class
    /// field in `property`, a PHP property as `$count` without its `$`, a
    /// Swift protocol property behind its `var`.
    #[test]
    fn extract_definition_name_reads_field_names() {
        let cases = [
            (
                Lang::JavaScript,
                "class A { count = 1; }\n",
                "field_definition",
                "count",
            ),
            (
                Lang::Php,
                "<?php\nclass A { private $count = 1; }\n",
                "property_declaration",
                "count",
            ),
            (
                Lang::Swift,
                "protocol P { var size: Int { get } }\n",
                "protocol_property_declaration",
                "size",
            ),
            (
                Lang::Swift,
                "let limit = 1\n",
                "property_declaration",
                "limit",
            ),
            (
                Lang::Rust,
                "struct S { depth: u8 }\n",
                "field_declaration",
                "depth",
            ),
            (
                Lang::Java,
                "class A { int a, b; }\n",
                "field_declaration",
                "a",
            ),
        ];
        for (lang, src, kind, expected) in cases {
            let tree = parse(src, lang);
            let lines: Vec<&str> = src.lines().collect();
            let node = find_by_kind(tree.root_node(), kind);
            assert_eq!(
                extract_definition_name(node, &lines).as_deref(),
                Some(expected),
                "{src}"
            );
        }
    }

    #[test]
    fn grammar_keys_are_unique() {
        // A collision would make one language's queries serve another's.
        let grammars: Vec<(&str, tree_sitter::Language)> = vec![
            ("rust", tree_sitter_rust::LANGUAGE.into()),
            (
                "typescript",
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            ),
            ("tsx", tree_sitter_typescript::LANGUAGE_TSX.into()),
            ("javascript", tree_sitter_javascript::LANGUAGE.into()),
            ("python", tree_sitter_python::LANGUAGE.into()),
            ("go", tree_sitter_go::LANGUAGE.into()),
            ("java", tree_sitter_java::LANGUAGE.into()),
            ("c", tree_sitter_c::LANGUAGE.into()),
            ("cpp", tree_sitter_cpp::LANGUAGE.into()),
            ("ruby", tree_sitter_ruby::LANGUAGE.into()),
            ("php", tree_sitter_php::LANGUAGE_PHP.into()),
            ("scala", tree_sitter_scala::LANGUAGE.into()),
            ("csharp", tree_sitter_c_sharp::LANGUAGE.into()),
            ("swift", tree_sitter_swift::LANGUAGE.into()),
            ("kotlin", tree_sitter_kotlin_ng::LANGUAGE.into()),
            ("elixir", tree_sitter_elixir::LANGUAGE.into()),
            ("bash", tree_sitter_bash::LANGUAGE.into()),
        ];
        let mut seen = HashMap::new();
        for (name, lang) in &grammars {
            let key = grammar_key(lang);
            if let Some(prev) = seen.insert(key, name) {
                panic!("grammar key collision: {prev} and {name} both produce {key:?}");
            }
        }
    }

    /// The leak in `compiled_query` stays bounded only if a second call
    /// returns the query the first one compiled.
    #[test]
    fn compiled_query_compiles_once_per_grammar_and_text() {
        const QUERY: &str = "(identifier) @name";
        let rust = outline_language(Lang::Rust).expect("rust grammar");
        let go = outline_language(Lang::Go).expect("go grammar");
        let first = compiled_query(&rust, QUERY).expect("query compiles for rust");
        // The same text at another address is the same query.
        let copy: &'static str = String::from(QUERY).leak();
        let again = compiled_query(&rust, copy).expect("query compiles for rust");
        assert!(std::ptr::eq(first, again));
        let other = compiled_query(&go, QUERY).expect("query compiles for go");
        assert!(!std::ptr::eq(first, other));
        assert!(compiled_query(&rust, "(no_such_node) @x").is_none());
    }
}

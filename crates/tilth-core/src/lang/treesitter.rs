//! What a syntax tree's nodes say in every language: the name a definition
//! gives, the names in a pattern, a node's text on one line. Queries are
//! compiled here too, each once.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{LazyLock, Mutex};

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

/// Nodes that decorate the definition after them and sit beside it in the
/// tree: Python and TypeScript-member decorators, Rust attributes. (A Java
/// annotation or a TypeScript class decorator is inside its declaration.)
pub(crate) const DECORATOR_KINDS: &[&str] = &["decorator", "attribute_item"];

/// `root` and every node under it, in the order of the source.
pub(crate) fn nodes(root: tree_sitter::Node) -> impl Iterator<Item = tree_sitter::Node> {
    let mut cursor = root.walk();
    std::iter::successors(Some(root), move |_| {
        let mut moved = cursor.goto_first_child() || cursor.goto_next_sibling();
        while !moved && cursor.goto_parent() {
            moved = cursor.goto_next_sibling();
        }
        moved.then(|| cursor.node())
    })
}

/// Where the decorators or attributes beside definition `node` start
/// (the decorators of a Python `decorated_definition`, a TypeScript
/// member's, a Rust item's attributes), with comments between them. `None`
/// when no decorator sits right before it.
#[must_use]
pub fn decorators_start(node: tree_sitter::Node) -> Option<tree_sitter::Point> {
    let mut first = None;
    let mut prev = node.prev_named_sibling();
    while let Some(sibling) = prev {
        if DECORATOR_KINDS.contains(&sibling.kind()) {
            first = Some(sibling.start_position());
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
pub(crate) const FUNCTION_KINDS: &[&str] = &[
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
    "destructor_declaration",
    "operator_declaration",
    "conversion_operator_declaration",
    "subscript_declaration",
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

/// Whether the nearest function or type around `node` is a function.
pub(crate) fn in_function(
    node: tree_sitter::Node,
    is_type: impl Fn(tree_sitter::Node) -> bool,
) -> bool {
    let mut parent = node.parent();
    while let Some(p) = parent {
        if FUNCTION_KINDS.contains(&p.kind()) {
            return true;
        }
        if is_type(p) {
            return false;
        }
        parent = p.parent();
    }
    false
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
/// `extern "C" { ... }` blocks and `template <...>` prefixes, and an error,
/// which holds a whole header where one `#if` in it opens a brace twice. The
/// definitions inside count as if the wrapper were not there.
pub const PASS_THROUGH_KINDS: &[&str] = &[
    "ERROR",
    "preproc_if",
    "preproc_ifdef",
    "preproc_elif",
    "preproc_elifdef",
    "preproc_else",
    "linkage_specification",
    "template_declaration",
];

/// Whether `node` is one of `kinds`, or the body of one (see [`is_body_of`]).
/// `parent` is `node`'s parent; a caller walking down the tree passes the
/// one it holds, since `Node::parent` walks from the root.
#[must_use]
pub fn is_or_body_of(
    node: tree_sitter::Node,
    parent: Option<tree_sitter::Node>,
    kinds: &[&str],
) -> bool {
    kinds.contains(&node.kind())
        || parent.is_some_and(|p| kinds.contains(&p.kind()) && is_body_of(node, p))
}

/// Whether `node` is the body of its `parent`: its `body` field, its
/// `declaration_list` or its `do_block` (`namespace geo { ... }`,
/// `extern "C" { ... }`, `module Shop ... end`). A body that is itself a
/// function is none: `extern "C" int f(void) { ... }` holds `f`.
#[must_use]
pub fn is_body_of(node: tree_sitter::Node, parent: tree_sitter::Node) -> bool {
    matches!(node.kind(), "declaration_list" | "do_block")
        || (parent.child_by_field_name("body") == Some(node)
            && !FUNCTION_KINDS.contains(&node.kind()))
}

/// Follow a declarator chain down to the node that holds the declared name.
///
/// A C/C++ declaration keeps its name at the bottom of a chain of declarators:
/// `int *make(void)` is a pointer declarator around a function declarator
/// around `make`. Reference and parenthesised declarators hold their inner
/// declarator as an unnamed child. In C++ the name can also sit behind a scope
/// (`Shape::sides`) or template arguments (`biggest<int>`); the declared name
/// is the last segment. JS, TS and Java `variable_declarator`s keep theirs in
/// a `name` field, and so does the `subscript` of a Bash `arr[0]=x`, which
/// binds `arr`.
#[must_use]
pub(crate) fn declared_name(mut node: tree_sitter::Node) -> tree_sitter::Node {
    loop {
        let kind = node.kind();
        let inner = if matches!(
            kind,
            "qualified_identifier" | "template_function" | "subscript"
        ) {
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

/// The text of a declared-name node, on one line where a C++ template's
/// arguments wrap. A C++ conversion operator (`operator bool() const`) carries
/// its parameter list as a declarator of its own; its name is the text before
/// that declarator.
pub(crate) fn name_text(node: tree_sitter::Node, lines: &[&str]) -> String {
    let parameters = (node.kind() == "operator_cast")
        .then(|| node.child_by_field_name("declarator"))
        .flatten();
    let end = parameters.map_or_else(|| node.end_position(), |p| p.start_position());
    elide_middle(one_line(node, node.start_position(), end, lines))
}

/// The names `node` declares, one in each of its declarators: `a` and `b` in
/// C's and Java's `int a, b[2];`.
pub(crate) fn declarators(node: tree_sitter::Node) -> Vec<tree_sitter::Node> {
    let mut cursor = node.walk();
    let declarators = node.children_by_field_name("declarator", &mut cursor);
    declarators.map(declared_name).collect()
}

/// The nodes in the `name` fields of `node`, which can be several: `a` and `b`
/// in Go's `var a, b int`, the pattern of each value of Swift's `let a = 1, b =
/// 2`.
pub(crate) fn name_fields(node: tree_sitter::Node) -> Vec<tree_sitter::Node> {
    let mut cursor = node.walk();
    let names = node.children_by_field_name("name", &mut cursor);
    names.filter(tree_sitter::Node::is_named).collect()
}

/// The nodes that bind names in `target`, a name or a pattern: `target`
/// itself, or the parts the pattern takes its value apart into, in source
/// order. What a grammar puts beside them in a pattern, such as a type, is
/// among them.
pub(crate) fn bound_parts(target: tree_sitter::Node) -> Vec<tree_sitter::Node> {
    let mut parts = Vec::new();
    let mut pending = vec![target];
    while let Some(node) = pending.pop() {
        match node.kind() {
            // JavaScript's `{ key: value }` and `{ name = 1 }`.
            "pair_pattern" => pending.extend(node.child_by_field_name("value")),
            "object_assignment_pattern" | "assignment_pattern" => {
                pending.extend(node.child_by_field_name("left"));
            }
            kind if is_pattern(kind) => {
                let mut cursor = node.walk();
                let first = pending.len();
                pending.extend(node.named_children(&mut cursor).filter(|c| !c.is_extra()));
                pending[first..].reverse();
            }
            _ => parts.push(node),
        }
    }
    parts
}

/// Whether a node of `kind` takes a value apart, in any grammar.
pub(crate) fn is_pattern(kind: &str) -> bool {
    match kind {
        // Python's, Ruby's, Scala's and Kotlin's.
        "pattern_list"
        | "left_assignment_list"
        | "destructured_left_assignment"
        | "rest_assignment"
        | "identifiers"
        | "multi_variable_declaration"
        | "variable_declaration" => true,
        // The `a` of JavaScript's `{ a }`.
        "shorthand_property_identifier_pattern" => false,
        _ => kind.ends_with("pattern"),
    }
}

/// Whether a C or C++ declaration declares a function: its declarator is a
/// function declarator, behind any pointer or reference to the return type
/// (`int *make();`, `T& get();`). A pointer to a function (`void (*cb)(int)`)
/// is a function declarator around a parenthesised one, and declares data.
pub(crate) fn declares_function(node: tree_sitter::Node) -> bool {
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

/// What a Python or Ruby assignment sets, in source order: `y` and `z` in
/// `y = z = 5`, whose value is an assignment of its own.
pub(crate) fn assigned(node: tree_sitter::Node) -> Vec<tree_sitter::Node> {
    let assignments = std::iter::successors(Some(node), |assignment| {
        assignment
            .child_by_field_name("right")
            .filter(|value| value.kind() == "assignment")
    });
    let targets = assignments.filter_map(|assignment| assignment.child_by_field_name("left"));
    targets.collect()
}

/// Whether assignment `node` is the first of its statement, which sets what
/// the others in it do (see [`assigned`]).
pub(crate) fn opens_assignment(node: tree_sitter::Node) -> bool {
    node.parent().is_none_or(|p| p.kind() != "assignment")
}

/// Whether assignment `node`, which binds `name`, rebinds it: an earlier
/// statement of the same scope bound it already, by an assignment, a `def`
/// or a `class` (`binds` says whether a node binds it), or a Python import
/// (`import ujson` before `ujson = None`). Python and Ruby
/// declare a name by assigning it, so its first binding in a scope is its
/// definition and a later one is a use. The scope is the nearest enclosing
/// function or type, else the file; a nested function or type is a scope of
/// its own and is not searched. Only an assignment rebinds. `is_type` says
/// whether a node is a type.
#[must_use]
pub fn rebinds(
    node: tree_sitter::Node,
    name: &str,
    lines: &[&str],
    binds: impl Fn(tree_sitter::Node) -> bool,
    is_type: impl Fn(tree_sitter::Node) -> bool,
) -> bool {
    if node.kind() != "assignment" {
        return false;
    }
    let opens_scope = |n: tree_sitter::Node| FUNCTION_KINDS.contains(&n.kind()) || is_type(n);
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
        if binds(n) || imports(n, lines, name) {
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
    node.children_by_field_name("name", &mut cursor)
        .filter_map(|imported| match imported.kind() {
            "aliased_import" => imported.child_by_field_name("alias"),
            "dotted_name" if from => Some(imported),
            "dotted_name" => imported.named_child(0),
            _ => None,
        })
        .any(|n| node_text_simple(n, lines, NodeTextMode::Full) == name)
}

/// The name defined by a tree-sitter definition node: the text of its
/// [`name_node`].
#[must_use]
pub(crate) fn extract_definition_name(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    name_node(node).map(|name| name_text(name, lines))
}

/// The node of the name in a definition node, in a field most grammars keep it
/// in, behind any declarators. A C/C++ type specifier without a body defines
/// nothing, so it has no name.
pub(crate) fn name_node(node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    if is_type_reference(node) {
        return None;
    }
    // A JavaScript class field names itself in `property`.
    ["name", "identifier", "declarator", "property"]
        .iter()
        .filter_map(|field| node.child_by_field_name(field))
        .map(declared_name)
        // A syntax error can leave the field empty.
        .find(|name| !name.byte_range().is_empty())
}

/// Whether function `node` is declared without a body. Kotlin's grammar gives
/// the body no field.
pub(crate) fn is_bodiless(node: tree_sitter::Node) -> bool {
    node.child_by_field_name("body").is_none() && !has_child(node, "function_body")
}

/// Whether `node` holds a node or a token of `kind`.
pub(crate) fn has_child(node: tree_sitter::Node, kind: &str) -> bool {
    let mut cursor = node.walk();
    node.children(&mut cursor).any(|c| c.kind() == kind)
}

/// Controls how [`node_text_simple`] renders a node that spans multiple lines.
#[derive(Clone, Copy)]
pub(crate) enum NodeTextMode {
    /// Return the node's start line untruncated.
    Full,
    /// Truncate the node's start line to roughly 80 characters.
    Truncated,
}

/// The text of `node` on the line it starts on, from pre-split source lines:
/// all of a single-line node.
pub(crate) fn first_line<'a>(node: tree_sitter::Node, lines: &[&'a str]) -> &'a str {
    let (start, end) = (node.start_position(), node.end_position());
    let Some(line) = lines.get(start.row) else {
        return "";
    };
    if start.row == end.row {
        &line[start.column..end.column.min(line.len())]
    } else {
        &line[start.column..]
    }
}

/// The text from `start` to `end`, line by line.
pub(crate) fn rows<'a>(
    start: tree_sitter::Point,
    end: tree_sitter::Point,
    lines: &'a [&'a str],
) -> impl Iterator<Item = &'a str> {
    let rows = (start.row..=end.row).filter_map(|row| Some((row, lines.get(row)?)));
    rows.map(move |(row, line)| {
        let from = if row == start.row { start.column } else { 0 };
        let to = if row == end.row {
            end.column
        } else {
            line.len()
        };
        line.get(from..to.min(line.len())).unwrap_or("")
    })
}

/// Joins `rows` to `text` on one line: no space inside brackets or before a
/// comma, and the trailing comma a formatter puts before a closing bracket
/// dropped, so a signature reads the same however it is wrapped. A `\` that
/// ends a row continues its line.
fn join_rows<'a>(text: &mut String, rows: impl Iterator<Item = &'a str>) {
    for row in rows {
        let row = row.trim_end().trim_end_matches('\\').trim();
        if row.is_empty() {
            continue;
        }
        let closes = row.starts_with([')', ']', '>', '}']);
        if closes && text.ends_with(',') {
            text.pop();
        }
        let is_tight = closes || row.starts_with(',') || text.ends_with(['(', '[', '<', '{']);
        if !text.is_empty() && !is_tight {
            text.push(' ');
        }
        text.push_str(row);
    }
}

/// The text of `node` from `start`, which can be before it, to `end`, on one
/// line and without its comments.
pub(crate) fn one_line(
    node: tree_sitter::Node,
    start: tree_sitter::Point,
    end: tree_sitter::Point,
    lines: &[&str],
) -> String {
    let mut text = String::new();
    let mut from = start;
    // A comment opens with one of these in every language. Without one there
    // is no comment to find in the tree, which would cost as much as the rest
    // of the outline.
    if rows(from, end, lines).any(|row| row.contains(['/', '#'])) {
        for comment in comments(node, end) {
            join_rows(&mut text, rows(from, comment.start_position(), lines));
            from = comment.end_position();
        }
    }
    join_rows(&mut text, rows(from, end, lines));
    text
}

/// The comments in `node` that start before `end`, in source order.
fn comments(node: tree_sitter::Node, end: tree_sitter::Point) -> Vec<tree_sitter::Node> {
    let mut found = Vec::new();
    let mut cursor = node.walk();
    while cursor.node().start_position() < end {
        if is_comment(cursor.node()) {
            found.push(cursor.node());
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return found;
            }
        }
    }
    found
}

pub(crate) fn is_comment(node: tree_sitter::Node) -> bool {
    node.is_extra() && node.kind().contains("comment")
}

/// Longest signature or name printed whole. fastapi's `APIRouter.get`
/// header runs to 14,000 characters of documented parameters.
pub(crate) const MAX_SIGNATURE: usize = 120;

/// `text` with its middle replaced by `…` when it is longer than
/// `MAX_SIGNATURE`: three quarters of the room for its start, the rest for
/// its end, which holds a signature's return type.
pub(crate) fn elide_middle(text: String) -> String {
    if text.len() <= MAX_SIGNATURE {
        return text;
    }
    let head = text.floor_char_boundary(MAX_SIGNATURE * 3 / 4);
    let tail = text.ceil_char_boundary(text.len() - MAX_SIGNATURE / 4);
    format!(
        "{} … {}",
        text[..head].trim_end(),
        text[tail..].trim_start()
    )
}

/// Returns a node's text from pre-split source lines.
///
/// For a single-line node, returns its exact slice. For a multi-line node,
/// returns only the start line (start column to end-of-line) — never the full
/// multi-line span; `mode` then decides whether that start line is returned in
/// full or truncated.
#[must_use]
pub(crate) fn node_text_simple(
    node: tree_sitter::Node,
    lines: &[&str],
    mode: NodeTextMode,
) -> String {
    let text = first_line(node, lines);
    let cut = match mode {
        NodeTextMode::Full => false,
        NodeTextMode::Truncated => {
            text.len() > 80 && node.start_position().row != node.end_position().row
        }
    };
    if cut {
        format!("{}...", crate::types::truncate_str(text, 77))
    } else {
        text.to_owned()
    }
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
pub(crate) fn compiled_query(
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
    use crate::lines::line_of;

    #[test]
    fn node_text_mode_controls_multiline_truncation() {
        let first_line = "pub fn very_long_function_name_with_enough_characters_to_force_truncation_for_outline_test() {";
        let source = format!("{first_line}\n}}\n");
        let lines: Vec<&str> = source.lines().collect();
        let parsed = Parsed::new(source.clone(), Lang::Rust).expect("rust source should parse");
        let node = parsed
            .root()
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
    use crate::lang::outline_language;
    use crate::parsed::{Parsed, parse};
    use crate::types::Lang;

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
        let node = find_by_kind(tree.root(), "function_item");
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
        let node = find_by_kind(tree.root(), "class_definition");
        assert_eq!(
            extract_definition_name(node, &lines),
            Some("Widget".to_string())
        );
    }

    #[test]
    fn extract_definition_name_returns_none_when_no_name_field_present() {
        // impl_item has no "name"/"identifier"/"declarator" field.
        let src = "impl Widget {}\n";
        let tree = parse(src, Lang::Rust);
        let lines: Vec<&str> = src.lines().collect();
        let node = find_by_kind(tree.root(), "impl_item");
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
            let node = find_by_kind(tree.root(), "function_definition");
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
        let root = tree.root();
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
            "assignment" => {
                let left = n.child_by_field_name("left").expect("a target");
                Some(name_text(left, &lines))
            }
            "function_definition" | "class_definition" => extract_definition_name(n, &lines),
            _ => None,
        };
        let mut assignments = Vec::new();
        let mut cursor = tree.root().walk();
        let mut stack = vec![tree.root()];
        while let Some(node) = stack.pop() {
            if node.kind() == "assignment" {
                assignments.push(node);
            }
            stack.extend(node.children(&mut cursor));
        }
        assignments.sort_by_key(tree_sitter::Node::start_byte);
        let verdicts: Vec<(u32, String, bool)> = assignments
            .iter()
            .map(|&a| {
                let name = binds(a).expect("a plain name");
                let rebound = rebinds(
                    a,
                    &name,
                    &lines,
                    |n| binds(n).is_some_and(|bound| bound == name),
                    |n| n.kind() == "class_definition",
                );
                (line_of(a), name, rebound)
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

    /// A C or C++ declaration declares a function when its declarator is a
    /// function declarator, behind any pointer or reference to the return
    /// type. A field that points to a function declares data.
    #[test]
    fn a_c_family_declaration_tells_a_function_from_data() {
        let src = "struct S {\n  int run();\n  int *make();\n  int &get();\n  void (*cb)(int);\n  int count;\n  S();\n};\nint add(int a);\nint total;\n";
        let tree = parse(src, Lang::Cpp);
        let lines: Vec<&str> = src.lines().collect();
        let body = find_by_kind(tree.root(), "field_declaration_list");
        let mut cursor = body.walk();
        let members: Vec<(String, bool)> = body
            .named_children(&mut cursor)
            .map(|m| {
                let name = extract_definition_name(m, &lines).expect("a member name");
                (name, declares_function(m))
            })
            .collect();
        let member = |name: &str, function| (name.to_string(), function);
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
        let root = tree.root();
        let prototype = root.named_child(1).expect("prototype");
        let variable = root.named_child(2).expect("variable");
        assert!(declares_function(prototype));
        assert!(!declares_function(variable));
    }

    /// A field names itself in its grammar's own way: a JavaScript class
    /// field in `property`, a Swift protocol property behind its `var`. A Bash
    /// element assignment binds the array.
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
                Lang::Swift,
                "protocol P { var size: Int { get } }\n",
                "protocol_property_declaration",
                "size",
            ),
            (
                Lang::Rust,
                "struct S { depth: u8 }\n",
                "field_declaration",
                "depth",
            ),
            (Lang::Bash, "arr[0]=x\n", "variable_assignment", "arr"),
        ];
        for (lang, src, kind, expected) in cases {
            let tree = parse(src, lang);
            let lines: Vec<&str> = src.lines().collect();
            let node = find_by_kind(tree.root(), kind);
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

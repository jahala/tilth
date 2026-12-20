//! JavaScript language spec. Shares callee/sibling queries with TS/TSX.

use crate::lang::spec::{
    modifier_words, LangSpec, NameRule, ReachRule, StdlibRule, StripFamily, DEFAULT_DEFS,
    DEFAULT_DEF_KINDS,
};
use crate::lang::treesitter::{node_text_simple, NodeTextMode};
use crate::types::{OutlineEntry, OutlineKind, Reach};

/// Callee query shared by JavaScript, TypeScript, and TSX.
pub(crate) const CALLEE_QUERY: &str = concat!(
    "(call_expression function: (identifier) @callee)\n",
    "(call_expression function: (member_expression property: (property_identifier) @callee))\n",
);

/// Sibling (`this.x`) query shared by JavaScript, TypeScript, and TSX.
pub(crate) const SIBLING_QUERY: &str =
    "(member_expression object: (this) property: (property_identifier) @ref)\n";

/// Name rule shared by JavaScript, TypeScript, and TSX: `$` is a letter.
pub(crate) const NAMES: NameRule = NameRule {
    letters: &['$'],
    marks: &[],
};

/// JavaScript declarations: a class field (`maxItems = 10`, `static count = 0`).
const JS_DECLARATION_KINDS: &[&str] = &["field_definition"];

/// The visibility rule of JavaScript and TypeScript: a module's top-level
/// declaration reaches other files only when the module exports it, by an
/// `export` in front of it, an export clause or `export default name`. A
/// file with no `import` or `export` statement is a script, or a `CommonJS`
/// module whose exports are values the outline does not read: every
/// top-level name in it stays public. A class member is public unless
/// TypeScript marks it `private` or its name starts with `#`.
pub(crate) const REACH: ReachRule = ReachRule {
    declared: declared_reach,
    file: Some(exported_by_the_module),
};

fn declared_reach(node: tree_sitter::Node, lines: &[&str], _name: &str) -> Reach {
    match node.parent().map(|parent| parent.kind()) {
        Some("class_body") => {
            let private = modifier_words(node, lines)
                .iter()
                .any(|word| word == "private")
                || node
                    .child_by_field_name("name")
                    .is_some_and(|name| name.kind() == "private_property_identifier");
            if private {
                Reach::File
            } else {
                Reach::Public
            }
        }
        // A declaration of a module or of a namespace's body, which no
        // `export` wraps.
        Some("program" | "statement_block") => Reach::File,
        // An exported declaration, or a member of an interface or type.
        _ => Reach::Public,
    }
}

/// Makes public each top-level entry the module exports by name, and every
/// top-level entry of a file that is no module.
fn exported_by_the_module(entries: &mut [OutlineEntry], root: tree_sitter::Node, lines: &[&str]) {
    let mut cursor = root.walk();
    let statements: Vec<tree_sitter::Node> = root.named_children(&mut cursor).collect();
    let module = statements
        .iter()
        .any(|s| matches!(s.kind(), "import_statement" | "export_statement"));
    let mut exported: Vec<String> = statements
        .iter()
        .filter(|s| s.kind() == "export_statement")
        .filter_map(|s| s.child_by_field_name("value"))
        .filter(|value| value.kind() == "identifier")
        .map(|value| node_text_simple(value, lines, NodeTextMode::Full))
        .collect();
    exported.extend(
        entries
            .iter()
            .filter(|e| e.kind == OutlineKind::Export)
            .map(|e| e.local_name.clone().unwrap_or_else(|| e.name.clone())),
    );
    for entry in entries {
        if entry.reach == Reach::File && (!module || exported.contains(&entry.name)) {
            entry.reach = Reach::Public;
        }
    }
}

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "JavaScript",
    extensions: &["js", "jsx"],
    filenames: &[],
    grammar: Some(tree_sitter_javascript::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    sibling_query: Some(SIBLING_QUERY),
    stdlib: StdlibRule::None,
    manifests: &["package.json"],
    definition_kinds: DEFAULT_DEF_KINDS,
    declaration_kinds: JS_DECLARATION_KINDS,
    names: NAMES,
    strip_family: Some(StripFamily::JsTs),
    extract_receiver: None,
    callee_filter: None,
    test_site: None,
    definitions: DEFAULT_DEFS,
    reach: Some(REACH),
};

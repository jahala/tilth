//! JavaScript language spec. Shares callee/sibling queries with TS/TSX.

pub(crate) mod imports;

use tree_sitter::Node;

use crate::lang::definitions::{Definitions, Difference, Row, Thing};
use crate::lang::spec::{
    EntryRules, LangSpec, NameRule, OutlineWords, OwnObject, SiblingRules, StdlibRule, StripFamily,
    TestRules,
};
use crate::lang::test_calls::called_tests;
use crate::lang::treesitter::{extract_definition_name, node_text_simple, NodeTextMode};

/// Callee query shared by JavaScript, TypeScript, and TSX.
pub(crate) const CALLEE_QUERY: &str = concat!(
    "(call_expression function: (identifier) @callee)\n",
    "(call_expression function: (member_expression property: (property_identifier) @callee))\n",
);

/// Sibling (`this.x`) rules shared by JavaScript, TypeScript, and TSX.
pub(crate) const SIBLINGS: SiblingRules = SiblingRules {
    query: "(member_expression object: (this) property: (property_identifier) @ref)\n",
    own: OwnObject::InQuery,
};

/// Name rule shared by JavaScript, TypeScript, and TSX: `$` is a letter.
pub(crate) const NAMES: NameRule = NameRule {
    letters: &['$'],
    marks: &[],
};

/// The outline words of JavaScript, TypeScript, and TSX: `let` for each of
/// `const`, `let` and `var`.
pub(crate) const WORDS: OutlineWords = OutlineWords {
    variable: "let",
    ..OutlineWords::COMMON
};

/// The entry rules of JavaScript: an assignment is in a statement of its own.
const ENTRIES: EntryRules = EntryRules {
    groups: &["expression_statement"],
    ..EntryRules::COMMON
};

/// Test rules shared by JavaScript, TypeScript, and TSX.
pub(crate) const TESTS: TestRules = TestRules {
    file_name: |stem, _| match stem {
        "test" => Some("test.*"),
        "spec" => Some("spec.*"),
        _ => [
            (".test", "*.test.*"),
            (".spec", "*.spec.*"),
            ("_test", "*_test.*"),
            ("_spec", "*_spec.*"),
        ]
        .into_iter()
        .find_map(|(end, convention)| stem.ends_with(end).then_some(convention)),
    },
    in_source: None,
    entries: called_tests,
};

const DEFINES: Definitions = Definitions::by_kind(&[
    Row::new("function_declaration", Thing::Function),
    Row::new("generator_function_declaration", Thing::Function),
    Row::new("method_definition", Thing::Function),
    Row::new("class_declaration", Thing::Class),
    Row::new("class", Thing::Class),
    Row::new("lexical_declaration", Thing::Variable),
    Row::new("variable_declaration", Thing::Variable),
    Row::new("field_definition", Thing::Field),
    Row::new("export_statement", Thing::Export).named(exported),
    MEMBER_FUNCTION,
    function_value("arrow_function"),
    function_value("function_expression"),
    function_value("generator_function"),
]);

/// A function set as a member of an object, `res.send = function () {}`: how
/// a module that `require` reads defines what it exports. The function names
/// the scope.
pub(crate) const MEMBER_FUNCTION: Row = Row::new("assignment_expression", Thing::Function)
    .when(sets_function)
    .named(member_set)
    .differs(&[Difference::NotInScope]);

/// Whether an assignment sets a function, through a chain of them too:
/// `req.get = req.header = function () {}`.
fn sets_function(assignment: Node) -> bool {
    let mut value = Some(assignment);
    while let Some(chained) = value.filter(|node| node.kind() == "assignment_expression") {
        value = chained.child_by_field_name("right");
    }
    value.is_some_and(|value| {
        matches!(
            value.kind(),
            "arrow_function" | "function_expression" | "generator_function"
        )
    })
}

/// The member an assignment sets. `module.exports` is the module itself, and
/// no name in it.
fn member_set(assignment: Node, lines: &[&str]) -> Option<String> {
    let member = assignment
        .child_by_field_name("left")?
        .child_by_field_name("property")?;
    Some(node_text_simple(member, lines, NodeTextMode::Full)).filter(|name| name != "exports")
}

/// A function written as a value. The declaration, class field or assignment
/// that binds it is a definition by its own row, so this one is a scope alone.
pub(crate) const fn function_value(kind: &'static str) -> Row {
    Row::new(kind, Thing::Function)
        .named(function_value_name)
        .differs(&[Difference::NotInSearch, Difference::NotInOutline])
}

/// The name of the definition an `export` holds: a declaration, or a class
/// given as a value.
pub(crate) fn exported(node: Node, lines: &[&str]) -> Option<String> {
    let mut cursor = node.walk();
    let exported = node.child_by_field_name("declaration").or_else(|| {
        node.children(&mut cursor)
            .find(|child| child.kind() == "class")
    })?;
    extract_definition_name(exported, lines)
}

/// The name a function value goes by: its own (`function send() {}`), or
/// the name it is bound to (`const send = () => {}`, `res.send = function
/// () {}`, `{ send() {} }`'s key, a class field). `None` for an anonymous
/// callback.
fn function_value_name(node: Node, lines: &[&str]) -> Option<String> {
    let text = |n: Node| Some(node_text_simple(n, lines, NodeTextMode::Full));
    if let Some(name) = node.child_by_field_name("name") {
        return text(name);
    }
    let parent = node.parent()?;
    let bound = match parent.kind() {
        "variable_declarator" => parent.child_by_field_name("name"),
        "assignment_expression" => parent.child_by_field_name("left").and_then(|left| {
            if left.kind() == "member_expression" {
                left.child_by_field_name("property")
            } else {
                Some(left)
            }
        }),
        "pair" => parent.child_by_field_name("key"),
        "public_field_definition" | "field_definition" => parent
            .child_by_field_name("name")
            .or_else(|| parent.child_by_field_name("property")),
        _ => None,
    }?;
    matches!(
        bound.kind(),
        "identifier" | "property_identifier" | "private_property_identifier"
    )
    .then(|| text(bound))
    .flatten()
}

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "JavaScript",
    // Node's, and `.es6`, which Babel compiles by default.
    extensions: &["js", "jsx", "mjs", "cjs", "es6"],
    filenames: &[],
    by_content: None,
    compile_target: true,
    grammar: Some(tree_sitter_javascript::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    siblings: Some(SIBLINGS),
    stdlib: StdlibRule::None,
    manifests: &["package.json"],
    defines: DEFINES,
    entries: ENTRIES,
    imports: imports::IMPORTS,
    names: NAMES,
    strip_family: Some(StripFamily::JsTs),
    callee_filter: None,
    is_callee_keyword: |_| false,
    tests: TESTS,
    words: WORDS,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsed::parse;
    use crate::types::Lang;

    /// An `export` goes by the declaration it wraps, or by the class it is
    /// given as a value. Any other value has no name an export could go by.
    #[test]
    fn an_export_is_named_by_the_definition_it_holds() {
        for (source, name) in [
            ("export function handler() {}\n", Some("handler")),
            ("export const total = 42;\n", Some("total")),
            ("export default class Till {}\n", Some("Till")),
            ("export = class Rack {};\n", Some("Rack")),
            ("export default () => {};\n", None),
            ("export { handler };\n", None),
        ] {
            let parsed = parse(source, Lang::TypeScript);
            let export = parsed.root().named_child(0).expect("a statement");
            assert_eq!(export.kind(), "export_statement", "{source}");
            let lines: Vec<&str> = source.lines().collect();
            assert_eq!(exported(export, &lines).as_deref(), name, "{source}");
        }
    }
}

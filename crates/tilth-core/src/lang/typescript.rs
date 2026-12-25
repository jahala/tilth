//! TypeScript language spec. Shares callee/sibling queries with JS/TSX.

use crate::lang::definitions::{Definitions, Row, Thing};
use crate::lang::entries::DocMarks;
use crate::lang::javascript::{
    CALLEE_QUERY, CONSTANT, EXPORT, MEMBER_FUNCTION, SIBLINGS, declaration, function_value,
};
use crate::lang::spec::{Bases, CallForms, EntryRules, LangSpec, StdlibRule, StripFamily};
use crate::types::Lang;

/// What a TypeScript or a TSX node defines. A property of a type written in a
/// function's signature is local to it.
pub(crate) const DEFINES: Definitions = Definitions::by_kind(&[
    Row::new("function_declaration", Thing::Function),
    Row::new("generator_function_declaration", Thing::Function),
    Row::new("method_definition", Thing::Function),
    Row::new("function_signature", Thing::Signature),
    Row::new("method_signature", Thing::Signature),
    Row::new("abstract_method_signature", Thing::Signature),
    Row::new("class_declaration", Thing::Class),
    Row::new("abstract_class_declaration", Thing::Class),
    Row::new("class", Thing::Class),
    Row::new("interface_declaration", Thing::Interface),
    Row::new("enum_declaration", Thing::Enum),
    Row::new("type_alias_declaration", Thing::Type),
    Row::new("internal_module", Thing::Module),
    Row::new("module", Thing::Module),
    CONSTANT,
    declaration("lexical_declaration", Thing::Variable),
    declaration("variable_declaration", Thing::Variable),
    Row::new("property_signature", Thing::Property),
    Row::new("public_field_definition", Thing::Field),
    // `enum Side { Left, Right = 2 }`: one without a value is its name alone.
    Row::new("enum_assignment", Thing::Field),
    Row::new("property_identifier", Thing::Field)
        .when(|node| {
            node.parent()
                .is_some_and(|parent| parent.kind() == "enum_body")
        })
        .named_at(|node, _| Some(node)),
    EXPORT,
    MEMBER_FUNCTION,
    function_value("arrow_function"),
    function_value("function_expression"),
    function_value("generator_function"),
]);

/// The entry rules of TypeScript. A `namespace` and an assignment are each in
/// a statement of their own, and a `declare` stands before what it declares.
pub(crate) const ENTRIES: EntryRules = EntryRules {
    // `declare global` holds its members in a block.
    groups: &[
        "ambient_declaration",
        "statement_block",
        "expression_statement",
        "assignment_expression",
    ],
    doc_marks: DocMarks::BLOCK,
    ..EntryRules::COMMON
};

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "TypeScript",
    extensions: &["ts", "mts", "cts"],
    filenames: &[],
    by_content: None,
    compile_target: false,
    grammar: Some(tree_sitter_typescript::LANGUAGE_TYPESCRIPT),
    callee_query: Some(CALLEE_QUERY),
    siblings: Some(SIBLINGS),
    stdlib: StdlibRule::None,
    manifests: &[],
    defines: DEFINES,
    entries: ENTRIES,
    imports: crate::lang::javascript::imports::IMPORTS,
    names: crate::lang::javascript::NAMES,
    line_comment: "//",
    strip_family: Some(StripFamily::JsTs),
    callee_filter: None,
    calls_into: &[Lang::JavaScript, Lang::Tsx],
    call_forms: CallForms {
        own: &["this"],
        bases: Bases::Typed(&["class_heritage"]),
        ..CallForms::PLAIN
    },
    tests: crate::lang::javascript::TESTS,
    words: crate::lang::javascript::WORDS,
};

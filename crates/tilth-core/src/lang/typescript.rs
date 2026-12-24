//! TypeScript language spec. Shares callee/sibling queries with JS/TSX.

use crate::lang::definitions::{Definitions, Difference, Row, Thing};
use crate::lang::javascript::{exported, function_value, CALLEE_QUERY, SIBLINGS};
use crate::lang::spec::{EntryRules, LangSpec, OutlineWords, StdlibRule, StripFamily};
use crate::types::OutlineKind;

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
    Row::new("type_alias_declaration", Thing::Type).differs(&[
        Difference::Weight(50),
        Difference::OutlinedAs(OutlineKind::Interface),
    ]),
    Row::new("internal_module", Thing::Module),
    Row::new("module", Thing::Module),
    Row::new("lexical_declaration", Thing::Variable),
    Row::new("variable_declaration", Thing::Variable),
    Row::new("property_signature", Thing::Property),
    Row::new("public_field_definition", Thing::Field),
    Row::new("export_statement", Thing::Export).named(exported),
    function_value("arrow_function"),
    function_value("function_expression"),
    function_value("generator_function"),
]);

/// The entry rules of TypeScript. A `namespace` is read as an expression, a
/// statement of its own, and a `declare` stands before what it declares.
pub(crate) const ENTRIES: EntryRules = EntryRules {
    groups: &["ambient_declaration", "expression_statement"],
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
    strip_family: Some(StripFamily::JsTs),
    callee_filter: None,
    is_callee_keyword: |_| false,
    tests: crate::lang::javascript::TESTS,
    words: OutlineWords::COMMON,
};

//! TypeScript language spec. Shares callee/sibling queries with JS/TSX.

use crate::lang::definitions::{Definitions, Difference, Row, Thing};
use crate::lang::javascript::{exported, function_value, CALLEE_QUERY, SIBLINGS};
use crate::lang::spec::{
    LangSpec, OutlineWords, StdlibRule, StripFamily, DEFAULT_DEFS, DEFAULT_DEF_KINDS,
};

/// TypeScript and TSX declarations: a class field (`maxItems = 10`,
/// `abstract size: number`, `declare tag: string`) and a property of an
/// interface or object type (`timeout: number`). A property of a type written
/// in a function's signature is local to it.
pub(crate) const TS_DECLARATION_KINDS: &[&str] = &["public_field_definition", "property_signature"];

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
    Row::new("type_alias_declaration", Thing::Type).differs(&[Difference::Weight(50)]),
    Row::new("internal_module", Thing::Module),
    Row::new("module", Thing::Module),
    Row::new("lexical_declaration", Thing::Variable),
    Row::new("variable_declaration", Thing::Variable),
    Row::new("property_signature", Thing::Property).differs(&[Difference::NotInScope]),
    Row::new("public_field_definition", Thing::Field),
    Row::new("export_statement", Thing::Export).named(exported),
    function_value("arrow_function"),
    function_value("function_expression"),
    function_value("generator_function"),
]);

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "TypeScript",
    extensions: &["ts"],
    filenames: &[],
    by_content: None,
    grammar: Some(tree_sitter_typescript::LANGUAGE_TYPESCRIPT),
    callee_query: Some(CALLEE_QUERY),
    siblings: Some(SIBLINGS),
    stdlib: StdlibRule::None,
    manifests: &[],
    definition_kinds: DEFAULT_DEF_KINDS,
    declaration_kinds: TS_DECLARATION_KINDS,
    defines: DEFINES,
    imports: crate::lang::javascript::imports::IMPORTS,
    names: crate::lang::javascript::NAMES,
    strip_family: Some(StripFamily::JsTs),
    callee_filter: None,
    is_callee_keyword: |_| false,
    tests: crate::lang::javascript::TESTS,
    words: OutlineWords::COMMON,
    definitions: DEFAULT_DEFS,
};

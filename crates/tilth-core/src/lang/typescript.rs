//! TypeScript language spec. Shares callee/sibling queries with JS/TSX.

use crate::lang::javascript::{CALLEE_QUERY, SIBLING_QUERY};
use crate::lang::spec::{LangSpec, StdlibRule, StripFamily, DEFAULT_DEFS, DEFAULT_DEF_KINDS};

/// TypeScript and TSX declarations: a class field (`maxItems = 10`,
/// `abstract size: number`, `declare tag: string`) and a property of an
/// interface or object type (`timeout: number`). A property of a type written
/// in a function's signature is local to it.
pub(crate) const TS_DECLARATION_KINDS: &[&str] = &["public_field_definition", "property_signature"];

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "TypeScript",
    extensions: &["ts"],
    filenames: &[],
    grammar: Some(tree_sitter_typescript::LANGUAGE_TYPESCRIPT),
    callee_query: Some(CALLEE_QUERY),
    sibling_query: Some(SIBLING_QUERY),
    stdlib: StdlibRule::None,
    manifests: &[],
    definition_kinds: DEFAULT_DEF_KINDS,
    declaration_kinds: TS_DECLARATION_KINDS,
    imports: crate::lang::javascript::imports::IMPORTS,
    names: crate::lang::javascript::NAMES,
    strip_family: Some(StripFamily::JsTs),
    extract_receiver: None,
    callee_filter: None,
    tests: crate::lang::javascript::TESTS,
    definitions: DEFAULT_DEFS,
};

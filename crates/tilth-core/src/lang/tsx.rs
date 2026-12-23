//! TSX language spec. Shares callee/sibling queries with JS/TS.

use crate::lang::javascript::{CALLEE_QUERY, SIBLING_QUERY};
use crate::lang::spec::{LangSpec, StdlibRule, StripFamily, DEFAULT_DEFS, DEFAULT_DEF_KINDS};

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "TSX",
    extensions: &["tsx"],
    filenames: &[],
    grammar: Some(tree_sitter_typescript::LANGUAGE_TSX),
    callee_query: Some(CALLEE_QUERY),
    sibling_query: Some(SIBLING_QUERY),
    stdlib: StdlibRule::None,
    manifests: &[],
    definition_kinds: DEFAULT_DEF_KINDS,
    declaration_kinds: crate::lang::typescript::TS_DECLARATION_KINDS,
    imports: crate::lang::javascript::imports::IMPORTS,
    names: crate::lang::javascript::NAMES,
    strip_family: Some(StripFamily::JsTs),
    extract_receiver: None,
    callee_filter: None,
    tests: crate::lang::javascript::TESTS,
    definitions: DEFAULT_DEFS,
};

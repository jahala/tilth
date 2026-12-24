//! TSX language spec. Shares callee/sibling queries with JS/TS.

use crate::lang::javascript::{CALLEE_QUERY, SIBLINGS};
use crate::lang::spec::{
    LangSpec, OutlineWords, StdlibRule, StripFamily, DEFAULT_DEFS, DEFAULT_DEF_KINDS,
};

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "TSX",
    extensions: &["tsx"],
    filenames: &[],
    by_content: None,
    grammar: Some(tree_sitter_typescript::LANGUAGE_TSX),
    callee_query: Some(CALLEE_QUERY),
    siblings: Some(SIBLINGS),
    stdlib: StdlibRule::None,
    manifests: &[],
    definition_kinds: DEFAULT_DEF_KINDS,
    declaration_kinds: crate::lang::typescript::TS_DECLARATION_KINDS,
    defines: crate::lang::typescript::DEFINES,
    imports: crate::lang::javascript::imports::IMPORTS,
    names: crate::lang::javascript::NAMES,
    strip_family: Some(StripFamily::JsTs),
    callee_filter: None,
    is_callee_keyword: |_| false,
    tests: crate::lang::javascript::TESTS,
    words: OutlineWords::COMMON,
    definitions: DEFAULT_DEFS,
};

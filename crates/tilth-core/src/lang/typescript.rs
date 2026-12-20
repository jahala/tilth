//! TypeScript language spec. Shares callee/sibling queries with JS/TSX.

use crate::lang::javascript::{CALLEE_QUERY, SIBLING_QUERY};
use crate::lang::spec::{
    Comments, LangSpec, StdlibRule, StripFamily, DEFAULT_DEFS, DEFAULT_DEF_KINDS,
};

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
    has_lifetimes: false,
    triple_quoted_strings: false,
    comments: Comments::SLASH,
    names: crate::lang::javascript::NAMES,
    interpolation: Some(crate::lang::javascript::INTERPOLATION),
    delimited_literals: Some(crate::lang::javascript::DELIMITED_LITERALS),
    strip_family: Some(StripFamily::JsTs),
    extract_receiver: None,
    callee_filter: None,
    test_site: None,
    definitions: DEFAULT_DEFS,
};

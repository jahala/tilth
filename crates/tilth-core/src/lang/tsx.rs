//! TSX language spec. Shares callee/sibling queries with JS/TS.

use crate::lang::javascript::{JSX_CALLEE_QUERY, SIBLINGS};
use crate::lang::spec::{Bases, CallForms, LangSpec, StdlibRule, StripFamily};
use crate::types::Lang;

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "TSX",
    extensions: &["tsx"],
    filenames: &[],
    by_content: None,
    compile_target: false,
    grammar: Some(tree_sitter_typescript::LANGUAGE_TSX),
    callee_query: Some(JSX_CALLEE_QUERY),
    siblings: Some(SIBLINGS),
    stdlib: StdlibRule::None,
    manifests: &[],
    defines: crate::lang::typescript::DEFINES,
    entries: crate::lang::typescript::ENTRIES,
    imports: crate::lang::javascript::imports::IMPORTS,
    names: crate::lang::javascript::NAMES,
    line_comment: "//",
    strip_family: Some(StripFamily::JsTs),
    callee_filter: None,
    calls_into: &[Lang::JavaScript, Lang::TypeScript],
    call_forms: CallForms {
        own: &["this"],
        bases: Bases::Typed(&["class_heritage"]),
        ..CallForms::PLAIN
    },
    tests: crate::lang::javascript::TESTS,
    words: crate::lang::javascript::WORDS,
};

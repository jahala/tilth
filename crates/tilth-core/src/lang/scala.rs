//! Scala language spec.

use crate::lang::spec::{
    LangSpec, NameRule, StdlibRule, StripFamily, DEFAULT_DEFS, DEFAULT_DEF_KINDS,
};

const CALLEE_QUERY: &str = concat!(
    "(call_expression function: (identifier) @callee)\n",
    "(call_expression function: (field_expression field: (identifier) @callee))\n",
    // Type arguments (`f[T]()`, `x.f[T]()`) wrap either shape above in a
    // `generic_function`.
    "(call_expression function: (generic_function function: (identifier) @callee))\n",
    "(call_expression function: (generic_function function: (field_expression field: (identifier) @callee)))\n",
    "(infix_expression operator: (identifier) @callee)\n",
);

const SIBLING_QUERY: &str = concat!(
    "(field_expression (identifier) @obj (identifier) @ref)\n",
    "(call_expression function: (field_expression (identifier) @obj (identifier) @ref))\n",
);

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "Scala",
    extensions: &["scala", "sc"],
    filenames: &[],
    grammar: Some(tree_sitter_scala::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    sibling_query: Some(SIBLING_QUERY),
    stdlib: StdlibRule::None,
    manifests: &["build.sbt"],
    definition_kinds: DEFAULT_DEF_KINDS,
    names: NameRule {
        letters: &['$'],
        marks: &[],
    },
    strip_family: Some(StripFamily::JavaKotlinCSharp),
    extract_receiver: None,
    callee_filter: None,
    test_site: None,
    definitions: DEFAULT_DEFS,
};

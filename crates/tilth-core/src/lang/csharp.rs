//! C# language spec.

use crate::lang::spec::{
    LangSpec, NameRule, StdlibRule, StripFamily, DEFAULT_DEFS, DEFAULT_DEF_KINDS,
};

/// The name a call calls, bare or with type arguments (`F<T>()`, a
/// `generic_name`): free, through a member access, or through a
/// null-conditional access (`x?.F()`, whose name sits in a
/// `member_binding_expression`).
const CALLEE_QUERY: &str = concat!(
    "(invocation_expression function: [(identifier) @callee (generic_name (identifier) @callee)])\n",
    "(invocation_expression function: (member_access_expression name: [(identifier) @callee (generic_name (identifier) @callee)]))\n",
    "(invocation_expression function: (conditional_access_expression (member_binding_expression name: [(identifier) @callee (generic_name (identifier) @callee)])))\n",
);

const SIBLING_QUERY: &str = concat!(
    "(member_access_expression expression: (this_expression) name: (identifier) @ref)\n",
    "(invocation_expression function: (member_access_expression expression: (this_expression) name: (identifier) @ref))\n",
);

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "C#",
    extensions: &["cs"],
    filenames: &[],
    grammar: Some(tree_sitter_c_sharp::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    sibling_query: Some(SIBLING_QUERY),
    stdlib: StdlibRule::None,
    manifests: &[],
    definition_kinds: DEFAULT_DEF_KINDS,
    declaration_kinds: &[],
    names: NameRule::PLAIN,
    strip_family: Some(StripFamily::JavaKotlinCSharp),
    extract_receiver: None,
    callee_filter: None,
    test_site: None,
    definitions: DEFAULT_DEFS,
};

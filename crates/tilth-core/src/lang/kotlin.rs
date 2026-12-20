//! Kotlin language spec.

use crate::lang::spec::{
    modifier_words, LangSpec, NameRule, ReachRule, StdlibRule, StripFamily, DEFAULT_DEFS,
    DEFAULT_DEF_KINDS,
};
use crate::types::Reach;

const CALLEE_QUERY: &str = concat!(
    "(call_expression (identifier) @callee)\n",
    "(call_expression (navigation_expression (identifier) @callee .))\n",
);

/// Kotlin's visibility rule: `private` reaches only its own file, and
/// every other declaration further (`internal` reaches its module, whose
/// bounds are in the build files tilth does not read).
const REACH: ReachRule = ReachRule {
    declared: declared_reach,
    file: None,
};

fn declared_reach(node: tree_sitter::Node, lines: &[&str], _name: &str) -> Reach {
    if modifier_words(node, lines)
        .iter()
        .any(|word| word == "private")
    {
        Reach::File
    } else {
        Reach::Public
    }
}

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "Kotlin",
    extensions: &["kt", "kts"],
    filenames: &[],
    grammar: Some(tree_sitter_kotlin_ng::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    sibling_query: None,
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
    reach: Some(REACH),
};

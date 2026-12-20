//! PHP language spec.

use crate::lang::spec::{
    modifier_words, LangSpec, NameRule, ReachRule, StdlibRule, DEFAULT_DEFS, DEFAULT_DEF_KINDS,
};
use crate::types::Reach;

const CALLEE_QUERY: &str = concat!(
    "(function_call_expression function: (name) @callee)\n",
    "(function_call_expression function: (qualified_name) @callee)\n",
    "(function_call_expression function: (relative_name) @callee)\n",
    "(member_call_expression name: (name) @callee)\n",
    "(nullsafe_member_call_expression name: (name) @callee)\n",
    "(scoped_call_expression name: (name) @callee)\n",
);

/// PHP's visibility rule: a `private` member reaches only its class, and so
/// its file; any other declaration is public.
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
    display: "PHP",
    extensions: &["php", "phtml"],
    filenames: &[],
    grammar: Some(tree_sitter_php::LANGUAGE_PHP),
    callee_query: Some(CALLEE_QUERY),
    sibling_query: None,
    stdlib: StdlibRule::None,
    manifests: &["composer.json"],
    definition_kinds: DEFAULT_DEF_KINDS,
    declaration_kinds: &[],
    names: NameRule::PLAIN,
    strip_family: None,
    extract_receiver: None,
    callee_filter: None,
    test_site: None,
    definitions: DEFAULT_DEFS,
    reach: Some(REACH),
};

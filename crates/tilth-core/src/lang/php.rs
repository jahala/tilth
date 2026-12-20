//! PHP language spec.

use crate::lang::spec::{
    Comments, Hole, Interpolation, LangSpec, NameRule, StdlibRule, DEFAULT_DEFS, DEFAULT_DEF_KINDS,
};

const CALLEE_QUERY: &str = concat!(
    "(function_call_expression function: (name) @callee)\n",
    "(function_call_expression function: (qualified_name) @callee)\n",
    "(function_call_expression function: (relative_name) @callee)\n",
    "(member_call_expression name: (name) @callee)\n",
    "(nullsafe_member_call_expression name: (name) @callee)\n",
    "(scoped_call_expression name: (name) @callee)\n",
);

/// `{$…}` in a double-quoted string and in a backtick command, where a
/// method call can stand. `$name` and `${name}` name a variable.
const INTERPOLATION: Interpolation = Interpolation {
    quotes: b"\"`",
    marked: None,
    holes: &[Hole {
        opens: b"{$",
        closes: b'}',
    }],
};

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
    has_lifetimes: false,
    triple_quoted_strings: false,
    comments: Comments {
        hash: true,
        slash: true,
    },
    names: NameRule::PLAIN,
    interpolation: Some(INTERPOLATION),
    delimited_literals: None,
    strip_family: None,
    extract_receiver: None,
    callee_filter: None,
    test_site: None,
    definitions: DEFAULT_DEFS,
};

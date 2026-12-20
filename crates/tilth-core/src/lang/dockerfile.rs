//! Dockerfile spec. No tree-sitter grammar shipped — outline returns `None`.

use crate::lang::spec::{
    Comments, LangSpec, NameRule, StdlibRule, DEFAULT_DEFS, DEFAULT_DEF_KINDS,
};

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "Docker",
    extensions: &[],
    filenames: &["Dockerfile", "Containerfile"],
    grammar: None,
    callee_query: None,
    sibling_query: None,
    stdlib: StdlibRule::None,
    manifests: &[],
    definition_kinds: DEFAULT_DEF_KINDS,
    has_lifetimes: false,
    triple_quoted_strings: false,
    comments: Comments::HASH,
    names: NameRule::PLAIN,
    interpolation: None,
    delimited_literals: None,
    strip_family: None,
    extract_receiver: None,
    callee_filter: None,
    test_site: None,
    definitions: DEFAULT_DEFS,
};

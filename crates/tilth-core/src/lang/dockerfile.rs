//! Dockerfile spec. No tree-sitter grammar shipped — outline returns `None`.

use crate::lang::import_rules::ImportRules;
use crate::lang::spec::{
    LangSpec, NameRule, StdlibRule, TestRules, DEFAULT_DEFS, DEFAULT_DEF_KINDS,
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
    declaration_kinds: &[],
    imports: ImportRules::NONE,
    names: NameRule::PLAIN,
    strip_family: None,
    extract_receiver: None,
    callee_filter: None,
    tests: TestRules::BY_DIRECTORY,
    definitions: DEFAULT_DEFS,
};

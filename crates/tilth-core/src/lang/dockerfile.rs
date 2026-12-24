//! Dockerfile spec. No tree-sitter grammar shipped — outline returns `None`.

use crate::lang::definitions::Definitions;
use crate::lang::import_rules::ImportRules;
use crate::lang::spec::{
    LangSpec, NameRule, OutlineWords, StdlibRule, TestRules, DEFAULT_DEFS, DEFAULT_DEF_KINDS,
};

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "Docker",
    extensions: &[],
    filenames: &["Dockerfile", "Containerfile"],
    by_content: None,
    grammar: None,
    callee_query: None,
    siblings: None,
    stdlib: StdlibRule::None,
    manifests: &[],
    definition_kinds: DEFAULT_DEF_KINDS,
    declaration_kinds: &[],
    defines: Definitions::by_kind(&[]),
    imports: ImportRules::NONE,
    names: NameRule::PLAIN,
    strip_family: None,
    callee_filter: None,
    is_callee_keyword: |_| false,
    tests: TestRules::BY_DIRECTORY,
    words: OutlineWords::COMMON,
    definitions: DEFAULT_DEFS,
};

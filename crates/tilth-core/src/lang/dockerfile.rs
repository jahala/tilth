//! Dockerfile spec. No tree-sitter grammar shipped — outline returns `None`.

use crate::lang::definitions::Definitions;
use crate::lang::import_rules::ImportRules;
use crate::lang::spec::{
    CallForms, EntryRules, LangSpec, NameRule, OutlineWords, StdlibRule, TestRules,
};

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "Docker",
    extensions: &["Dockerfile"],
    filenames: &["Dockerfile", "Containerfile"],
    by_content: None,
    compile_target: false,
    grammar: None,
    callee_query: None,
    siblings: None,
    stdlib: StdlibRule::None,
    manifests: &[],
    defines: Definitions::by_kind(&[]),
    entries: EntryRules::COMMON,
    imports: ImportRules::NONE,
    names: NameRule::PLAIN,
    line_comment: "#",
    strip_family: None,
    callee_filter: None,
    is_callee_keyword: |_| false,
    call_forms: CallForms::PLAIN,
    tests: TestRules::BY_DIRECTORY,
    words: OutlineWords::COMMON,
};

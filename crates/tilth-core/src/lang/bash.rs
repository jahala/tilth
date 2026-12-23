//! Bash language spec.

use crate::lang::import_rules::{ImportRules, Statements};
use crate::lang::spec::{
    LangSpec, NameRule, StdlibRule, StripFamily, DEFAULT_DEFS, DEFAULT_DEF_KINDS,
};

const CALLEE_QUERY: &str = "(command name: (command_name) @callee)\n";

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "Bash",
    extensions: &["sh", "bash", "bats"],
    filenames: &[".bashrc", ".bash_profile", ".bash_aliases", ".profile"],
    grammar: Some(tree_sitter_bash::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    sibling_query: None,
    stdlib: StdlibRule::None,
    manifests: &[],
    definition_kinds: DEFAULT_DEF_KINDS,
    declaration_kinds: &[],
    imports: IMPORTS,
    names: NameRule {
        letters: &['-'],
        marks: &[],
    },
    strip_family: Some(StripFamily::Bash),
    extract_receiver: None,
    callee_filter: None,
    test_site: None,
    definitions: DEFAULT_DEFS,
};

const IMPORTS: ImportRules = ImportRules {
    statements: Statements::Lines,
    is_line: |line| {
        line.strip_prefix("source")
            .or_else(|| line.strip_prefix('.'))
            .is_some_and(|rest| rest.starts_with(char::is_whitespace))
    },
    // A path relative to the script is local; a bare name, which the shell
    // looks up on its `PATH`, and an absolute path are not.
    is_external: |source| !source.starts_with('.'),
    package: None,
};

//! Kotlin language spec.

use crate::lang::import_rules::{declared_name, ImportRules, Statements};
use crate::lang::java::dotted_import;
use crate::lang::spec::{
    LangSpec, NameRule, OutlineWords, StdlibRule, StripFamily, TestRules, DEFAULT_DEFS,
    DEFAULT_DEF_KINDS,
};

const CALLEE_QUERY: &str = concat!(
    "(call_expression (identifier) @callee)\n",
    "(call_expression (navigation_expression (identifier) @callee .))\n",
);

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "Kotlin",
    extensions: &["kt", "kts"],
    filenames: &[],
    grammar: Some(tree_sitter_kotlin_ng::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    siblings: None,
    stdlib: StdlibRule::None,
    manifests: &[],
    definition_kinds: DEFAULT_DEF_KINDS,
    declaration_kinds: &[],
    imports: IMPORTS,
    names: NameRule::PLAIN,
    strip_family: Some(StripFamily::JavaKotlinCSharp),
    callee_filter: None,
    is_callee_keyword: |_| false,
    tests: TestRules::BY_DIRECTORY,
    words: OutlineWords {
        function: "fun",
        interface: "interface",
        variable: "let",
        module: "object",
    },
    definitions: DEFAULT_DEFS,
};

const IMPORTS: ImportRules = ImportRules {
    statements: Statements::Tree {
        query: "(import) @statement",
        max_depth: Some(1),
        read: dotted_import,
    },
    is_line: |line| line.starts_with("import "),
    is_external: |_| true,
    resolver: None,
    package: Some(|root, src| declared_name(root, "package_header", src)),
};

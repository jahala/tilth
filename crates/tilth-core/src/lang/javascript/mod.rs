//! JavaScript language spec. Shares callee/sibling queries with TS/TSX.

pub(crate) mod imports;

use crate::lang::spec::{
    LangSpec, NameRule, OutlineWords, OwnObject, SiblingRules, StdlibRule, StripFamily, TestRules,
    DEFAULT_DEFS, DEFAULT_DEF_KINDS,
};
use crate::test_structure::called_tests;

/// Callee query shared by JavaScript, TypeScript, and TSX.
pub(crate) const CALLEE_QUERY: &str = concat!(
    "(call_expression function: (identifier) @callee)\n",
    "(call_expression function: (member_expression property: (property_identifier) @callee))\n",
);

/// Sibling (`this.x`) rules shared by JavaScript, TypeScript, and TSX.
pub(crate) const SIBLINGS: SiblingRules = SiblingRules {
    query: "(member_expression object: (this) property: (property_identifier) @ref)\n",
    own: OwnObject::InQuery,
};

/// Name rule shared by JavaScript, TypeScript, and TSX: `$` is a letter.
pub(crate) const NAMES: NameRule = NameRule {
    letters: &['$'],
    marks: &[],
};

/// JavaScript declarations: a class field (`maxItems = 10`, `static count = 0`).
const JS_DECLARATION_KINDS: &[&str] = &["field_definition"];

/// Test rules shared by JavaScript, TypeScript, and TSX.
pub(crate) const TESTS: TestRules = TestRules {
    file_name: |stem, _| match stem {
        "test" => Some("test.*"),
        "spec" => Some("spec.*"),
        _ => [
            (".test", "*.test.*"),
            (".spec", "*.spec.*"),
            ("_test", "*_test.*"),
            ("_spec", "*_spec.*"),
        ]
        .into_iter()
        .find_map(|(end, convention)| stem.ends_with(end).then_some(convention)),
    },
    in_source: None,
    entries: called_tests,
};

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "JavaScript",
    extensions: &["js", "jsx"],
    filenames: &[],
    by_content: None,
    grammar: Some(tree_sitter_javascript::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    siblings: Some(SIBLINGS),
    stdlib: StdlibRule::None,
    manifests: &["package.json"],
    definition_kinds: DEFAULT_DEF_KINDS,
    declaration_kinds: JS_DECLARATION_KINDS,
    imports: imports::IMPORTS,
    names: NAMES,
    strip_family: Some(StripFamily::JsTs),
    callee_filter: None,
    is_callee_keyword: |_| false,
    tests: TESTS,
    words: OutlineWords::COMMON,
    definitions: DEFAULT_DEFS,
};

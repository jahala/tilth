//! JavaScript language spec. Shares callee/sibling queries with TS/TSX.

use crate::lang::spec::{
    Comments, DelimitedLiterals, Hole, Interpolation, LangSpec, NameRule, StdlibRule, StripFamily,
    DEFAULT_DEFS, DEFAULT_DEF_KINDS,
};

/// Callee query shared by JavaScript, TypeScript, and TSX.
pub(crate) const CALLEE_QUERY: &str = concat!(
    "(call_expression function: (identifier) @callee)\n",
    "(call_expression function: (member_expression property: (property_identifier) @callee))\n",
);

/// Sibling (`this.x`) query shared by JavaScript, TypeScript, and TSX.
pub(crate) const SIBLING_QUERY: &str =
    "(member_expression object: (this) property: (property_identifier) @ref)\n";

/// Name rule shared by JavaScript, TypeScript, and TSX: `$` is a letter.
pub(crate) const NAMES: NameRule = NameRule {
    letters: &['$'],
    marks: &[],
};

/// Interpolation shared by JavaScript, TypeScript, and TSX: a template
/// literal's `${…}`.
pub(crate) const INTERPOLATION: Interpolation = Interpolation {
    quotes: b"`",
    marked: None,
    holes: &[Hole {
        opens: b"${",
        closes: b'}',
    }],
};

/// Regex literals shared by JavaScript, TypeScript, and TSX: `/…/flags`.
pub(crate) const DELIMITED_LITERALS: DelimitedLiterals = DelimitedLiterals {
    slash: true,
    operand_words: &[
        "await",
        "case",
        "delete",
        "do",
        "else",
        "in",
        "instanceof",
        "new",
        "of",
        "return",
        "throw",
        "typeof",
        "void",
        "yield",
    ],
    line_ends_expression: false,
    hashes: false,
    sigils: None,
};

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "JavaScript",
    extensions: &["js", "jsx"],
    filenames: &[],
    grammar: Some(tree_sitter_javascript::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    sibling_query: Some(SIBLING_QUERY),
    stdlib: StdlibRule::None,
    manifests: &["package.json"],
    definition_kinds: DEFAULT_DEF_KINDS,
    has_lifetimes: false,
    triple_quoted_strings: false,
    comments: Comments::SLASH,
    names: NAMES,
    interpolation: Some(INTERPOLATION),
    delimited_literals: Some(DELIMITED_LITERALS),
    strip_family: Some(StripFamily::JsTs),
    extract_receiver: None,
    callee_filter: None,
    test_site: None,
    definitions: DEFAULT_DEFS,
};

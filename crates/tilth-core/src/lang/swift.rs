//! Swift language spec.

use crate::lang::spec::{
    Comments, DelimitedLiterals, Hole, Interpolation, LangSpec, NameRule, StdlibRule, DEFAULT_DEFS,
    DEFAULT_DEF_KINDS,
};

/// Every name; `callee_is_call` keeps the ones a call calls.
const CALLEE_QUERY: &str = "(simple_identifier) @callee\n";

/// Keep a name that ends the expression a call applies its arguments to.
/// The grammar ranks a call below every binary and prefix operator, so
/// `tally(1) + book.settle()` parses as `(tally(1) + book.settle)()` and
/// `!ready()` as `(!ready)()`; the called name is then the last token of
/// the operator expression, at any depth, rather than a direct child of the
/// call. Walking up from the name while it closes each enclosing node finds
/// that shape and the plain ones alike: `f()`, `book.f()`, `Ledger.f()`,
/// `self.f()` and the implicit member `.f()`. A name followed by anything
/// before the call's suffix (`book` in `book.f()`) is not the callee.
fn callee_is_call(node: &tree_sitter::Node, _content: &[u8]) -> bool {
    let mut tail = *node;
    while let Some(parent) = tail.parent() {
        if parent.kind() == "call_expression" {
            return tail
                .next_sibling()
                .is_some_and(|suffix| suffix.kind() == "call_suffix");
        }
        if tail.next_sibling().is_some() {
            return false;
        }
        tail = parent;
    }
    false
}

const SIBLING_QUERY: &str =
    "(navigation_expression target: (self_expression) suffix: (navigation_suffix suffix: (simple_identifier) @ref))\n";

/// `/…/` and the extended `#/…/#`.
const DELIMITED_LITERALS: DelimitedLiterals = DelimitedLiterals {
    slash: true,
    operand_words: &[
        "await", "case", "else", "in", "return", "throw", "try", "where",
    ],
    line_ends_expression: false,
    hashes: true,
    sigils: None,
};

/// `\(…)` in a string, single-line or multi-line.
const INTERPOLATION: Interpolation = Interpolation {
    quotes: b"\"",
    marked: None,
    holes: &[Hole {
        opens: b"\\(",
        closes: b')',
    }],
};

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "Swift",
    extensions: &["swift"],
    filenames: &[],
    grammar: Some(tree_sitter_swift::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    sibling_query: Some(SIBLING_QUERY),
    stdlib: StdlibRule::None,
    manifests: &[],
    definition_kinds: DEFAULT_DEF_KINDS,
    has_lifetimes: false,
    triple_quoted_strings: true,
    comments: Comments::SLASH,
    names: NameRule::PLAIN,
    interpolation: Some(INTERPOLATION),
    delimited_literals: Some(DELIMITED_LITERALS),
    strip_family: None,
    extract_receiver: None,
    callee_filter: Some(callee_is_call),
    test_site: None,
    definitions: DEFAULT_DEFS,
};

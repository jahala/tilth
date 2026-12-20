//! Swift language spec.

use crate::lang::spec::{
    modifier_words, LangSpec, NameRule, ReachRule, StdlibRule, DEFAULT_DEFS, DEFAULT_DEF_KINDS,
};
use crate::types::Reach;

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

/// Swift declarations: a property a protocol requires. A property of a type
/// or a file is a `property_declaration`, which is a definition kind.
const SWIFT_DECLARATION_KINDS: &[&str] = &["protocol_property_declaration"];

/// Swift's visibility rule: `private` and `fileprivate` reach only their
/// own file, and every other declaration further (the default `internal`
/// reaches its module, whose bounds are in the build files tilth does not
/// read).
const REACH: ReachRule = ReachRule {
    declared: declared_reach,
    file: None,
};

fn declared_reach(node: tree_sitter::Node, lines: &[&str], _name: &str) -> Reach {
    let private = modifier_words(node, lines)
        .iter()
        .any(|word| word == "private" || word == "fileprivate");
    if private {
        Reach::File
    } else {
        Reach::Public
    }
}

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
    declaration_kinds: SWIFT_DECLARATION_KINDS,
    names: NameRule::PLAIN,
    strip_family: None,
    extract_receiver: None,
    callee_filter: Some(callee_is_call),
    test_site: None,
    definitions: DEFAULT_DEFS,
    reach: Some(REACH),
};

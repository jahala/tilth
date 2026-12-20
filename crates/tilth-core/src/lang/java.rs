//! Java language spec.

use crate::lang::spec::{
    modifier_words, LangSpec, NameRule, ReachRule, StdlibRule, StripFamily, DEFAULT_DEFS,
    DEFAULT_DEF_KINDS,
};
use crate::types::Reach;

const CALLEE_QUERY: &str = "(method_invocation name: (identifier) @callee)\n";

const SIBLING_QUERY: &str = concat!(
    "(field_access object: (this) field: (identifier) @ref)\n",
    "(method_invocation object: (this) name: (identifier) @ref)\n",
);

/// Java declarations: a field of a class, enum or record (`int a, b;`
/// declares two), and a constant of an interface.
const JAVA_DECLARATION_KINDS: &[&str] = &["field_declaration", "constant_declaration"];

/// Java's visibility rule: `public` and `protected` reach every file (a
/// subclass may sit in any package), `private` only its own, and no
/// modifier its package. An interface's members are public without one.
const REACH: ReachRule = ReachRule {
    declared: declared_reach,
    file: None,
};

fn declared_reach(node: tree_sitter::Node, lines: &[&str], _name: &str) -> Reach {
    let words = modifier_words(node, lines);
    let has = |modifier: &str| words.iter().any(|word| word == modifier);
    let in_interface = node
        .parent()
        .is_some_and(|body| matches!(body.kind(), "interface_body" | "annotation_type_body"));
    if has("private") {
        Reach::File
    } else if has("public") || has("protected") || in_interface {
        Reach::Public
    } else {
        Reach::Package
    }
}

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "Java",
    extensions: &["java"],
    filenames: &[],
    grammar: Some(tree_sitter_java::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    sibling_query: Some(SIBLING_QUERY),
    stdlib: StdlibRule::None,
    manifests: &["pom.xml", "build.gradle"],
    definition_kinds: DEFAULT_DEF_KINDS,
    declaration_kinds: JAVA_DECLARATION_KINDS,
    names: NameRule {
        letters: &['$'],
        marks: &[],
    },
    strip_family: Some(StripFamily::JavaKotlinCSharp),
    extract_receiver: None,
    callee_filter: None,
    test_site: None,
    definitions: DEFAULT_DEFS,
    reach: Some(REACH),
};

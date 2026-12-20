//! C# language spec.

use crate::lang::spec::{
    modifier_words, LangSpec, NameRule, ReachRule, StdlibRule, StripFamily, DEFAULT_DEFS,
    DEFAULT_DEF_KINDS,
};
use crate::types::Reach;

/// The name a call calls, bare or with type arguments (`F<T>()`, a
/// `generic_name`): free, through a member access, or through a
/// null-conditional access (`x?.F()`, whose name sits in a
/// `member_binding_expression`).
const CALLEE_QUERY: &str = concat!(
    "(invocation_expression function: [(identifier) @callee (generic_name (identifier) @callee)])\n",
    "(invocation_expression function: (member_access_expression name: [(identifier) @callee (generic_name (identifier) @callee)]))\n",
    "(invocation_expression function: (conditional_access_expression (member_binding_expression name: [(identifier) @callee (generic_name (identifier) @callee)])))\n",
);

const SIBLING_QUERY: &str = concat!(
    "(member_access_expression expression: (this_expression) name: (identifier) @ref)\n",
    "(invocation_expression function: (member_access_expression expression: (this_expression) name: (identifier) @ref))\n",
);

/// C#'s visibility rule: `public`, `protected` and `internal` reach other
/// files (an assembly's bounds are in its project file, which tilth does
/// not read), and `private` only its own. Without a modifier, a member of
/// a class, struct or record is private, while a type and an interface's
/// member are not.
const REACH: ReachRule = ReachRule {
    declared: declared_reach,
    file: None,
};

fn declared_reach(node: tree_sitter::Node, lines: &[&str], _name: &str) -> Reach {
    let words = modifier_words(node, lines);
    let has = |modifier: &str| words.iter().any(|word| word == modifier);
    if has("public") || has("protected") || has("internal") {
        return Reach::Public;
    }
    let owner = node
        .parent()
        .filter(|list| list.kind() == "declaration_list")
        .and_then(|list| list.parent());
    let member_of_a_type = owner.is_some_and(|owner| {
        matches!(
            owner.kind(),
            "class_declaration"
                | "struct_declaration"
                | "record_declaration"
                | "record_struct_declaration"
        )
    });
    if has("private") || member_of_a_type {
        Reach::File
    } else {
        Reach::Public
    }
}

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "C#",
    extensions: &["cs"],
    filenames: &[],
    grammar: Some(tree_sitter_c_sharp::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    sibling_query: Some(SIBLING_QUERY),
    stdlib: StdlibRule::None,
    manifests: &[],
    definition_kinds: DEFAULT_DEF_KINDS,
    declaration_kinds: &[],
    names: NameRule::PLAIN,
    strip_family: Some(StripFamily::JavaKotlinCSharp),
    extract_receiver: None,
    callee_filter: None,
    test_site: None,
    definitions: DEFAULT_DEFS,
    reach: Some(REACH),
};

//! Rust language spec. Diverges on: stdlib prefix rule, lifetime ticks,
//! callee filtering, tests in application files, names private to a crate.

mod imports;

use tree_sitter::Node;

use crate::lang::definitions::{Definitions, Difference, Row, Thing};
use crate::lang::entries::{DocMarks, header_end};
use crate::lang::spec::{
    Bases, CallForms, EntryRules, InSourceTests, LangSpec, ModuleAround, NameRule, OutlineWords,
    OwnObject, SiblingRules, StdlibRule, StripFamily, TestRules,
};
use crate::types::Lang;

const CALLEE_QUERY: &str = concat!(
    "(call_expression function: (identifier) @callee)\n",
    "(call_expression function: (field_expression field: (field_identifier) @callee))\n",
    "(call_expression function: (scoped_identifier name: (identifier) @callee))\n",
    // A turbofish (`f::<T>()`, `x.f::<T>()`, `T::f::<U>()`) wraps each of the
    // three shapes above in a `generic_function`.
    "(call_expression function: (generic_function function: (identifier) @callee))\n",
    "(call_expression function: (generic_function function: (field_expression field: (field_identifier) @callee)))\n",
    "(call_expression function: (generic_function function: (scoped_identifier name: (identifier) @callee)))\n",
    "(macro_invocation macro: [(identifier) @callee (scoped_identifier name: (identifier) @callee)])\n",
    // A macro's arguments are a `token_tree` of raw tokens, so a call written
    // inside `write!(..)` has no `call_expression` node. Which of these are
    // calls is `callee_filter`'s job.
    "(token_tree (identifier) @callee . (token_tree))\n",
);

const SIBLING_QUERY: &str = concat!(
    "(field_expression value: (self) field: (field_identifier) @ref)\n",
    "(call_expression function: (field_expression value: (self) field: (field_identifier) @ref))\n",
);

/// Drop token-tree captures that the loose half of the query picked up. The
/// `.` between the identifier and the tree skips anonymous nodes, so the
/// pattern also matches the `x` in `assert_eq!(x, (a, b))`: a call has the tree
/// as its *immediate* next sibling, opened by a `(`, which `x[i]` and
/// `Foo { .. }` are not, or a macro's `!` alone between them. Captures from
/// every other pattern hang off a call or a macro invocation, never a token
/// tree, so they pass.
///
/// Raw tokens are all this can go on, so it neither over- nor under-matches
/// perfectly: `matches!(x, Foo(_))` and `#[cfg(not(unix))]` still look like
/// calls, and a turbofish (`m!(parse::<u32>(s))`) still looks like none.
fn callee_is_call(node: &Node, _content: &[u8]) -> bool {
    if node.parent().is_none_or(|p| p.kind() != "token_tree") {
        return true;
    }
    let is_tree = |node: Node| node.kind() == "token_tree";
    node.next_sibling().is_some_and(|next| match next.kind() {
        "!" => next.next_sibling().is_some_and(is_tree),
        _ => is_tree(next) && next.child(0).is_some_and(|open| open.kind() == "("),
    })
}

/// Whether a node of a Rust file is test code by its source: it sits in a
/// `#[test]` or `#[<path>::test]` function, or in a `#[cfg(test)]` module or
/// `use`.
fn is_test_site(node: &Node, content: &[u8]) -> bool {
    let mut current = Some(*node);
    while let Some(n) = current {
        let can_be_marked = matches!(n.kind(), "function_item" | "mod_item" | "use_declaration");
        if can_be_marked && has_test_attribute(n, content) {
            return true;
        }
        current = n.parent();
    }
    false
}

/// The attributes above a Rust item — its preceding siblings in
/// tree-sitter-rust — include `#[test]`, a `#[<path>::test]` such as
/// `#[tokio::test]`, or `#[cfg(test)]`.
fn has_test_attribute(item: Node, content: &[u8]) -> bool {
    let mut sibling = item.prev_sibling();
    while let Some(s) = sibling {
        match s.kind() {
            "attribute_item" => {
                let text = s.utf8_text(content).unwrap_or_default();
                let inner: String = text
                    .trim_start_matches("#[")
                    .trim_end_matches(']')
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .collect();
                let attr_path = inner.split('(').next().unwrap_or_default();
                if attr_path == "test" || attr_path.ends_with("::test") || inner == "cfg(test)" {
                    return true;
                }
            }
            "line_comment" | "block_comment" => {}
            _ => return false,
        }
        sibling = s.prev_sibling();
    }
    false
}

const TESTS: TestRules = TestRules {
    in_source: Some(InSourceTests {
        marker: "#[cfg(test)]",
        holds: is_test_site,
    }),
    ..TestRules::BY_DIRECTORY
};

/// The module that `words` name before the call of `callee`, where they are
/// `self` and `super` alone: `super::run()`.
fn module_around<'t>(words: &str, callee: Node, text: &'t str) -> Option<ModuleAround<'t>> {
    if !text[..callee.start_byte()].trim_end().ends_with("::") {
        return None;
    }
    let mut up = 0;
    for word in words.split("::") {
        match word.trim() {
            "self" => {}
            "super" => up += 1,
            _ => return None,
        }
    }
    let around = std::iter::successors(callee.parent(), Node::parent);
    let mut inline = around.filter(|node| node.kind() == "mod_item");
    let skipped = inline.by_ref().take(up).count();
    Some(match inline.next() {
        Some(module) => {
            ModuleAround::Inline(&text[module.child_by_field_name("name")?.byte_range()])
        }
        None if skipped == up => ModuleAround::File(imports::file_module),
        None => ModuleAround::Outside,
    })
}

/// Whether `#[proc_macro]` stands above `function`, which makes a macro of it:
/// it is called with a `!` alone.
fn is_proc_macro(function: Node, lines: &[&str]) -> bool {
    let above = std::iter::successors(function.prev_sibling(), Node::prev_sibling);
    let mut attributes =
        above.take_while(|above| matches!(above.kind(), "attribute_item" | "line_comment"));
    attributes.any(|attribute| {
        let line = lines.get(attribute.start_position().row);
        line.is_some_and(|line| line.trim() == "#[proc_macro]")
    })
}

const DEFINES: Definitions = Definitions::by_kind(&[
    Row::new("function_item", Thing::Macro).when_marked(is_proc_macro),
    Row::new("function_item", Thing::Function),
    Row::new("function_signature_item", Thing::Signature),
    Row::new("struct_item", Thing::Struct),
    Row::new("union_item", Thing::Union),
    Row::new("enum_item", Thing::Enum),
    Row::new("trait_item", Thing::Trait),
    Row::new("type_item", Thing::Type),
    Row::new("associated_type", Thing::Type),
    // An `impl` defines no name. It adds to a type defined elsewhere, and
    // search lists it by its trait.
    Row::new("impl_item", Thing::Impl)
        .named_at(|node, _| node.child_by_field_name("type"))
        .differs(Difference::ONLY_IN_OUTLINE),
    Row::new("mod_item", Thing::Module).differs(&[Difference::Closed]),
    Row::new("const_item", Thing::Constant),
    Row::new("static_item", Thing::Static),
    Row::new("macro_definition", Thing::Macro),
    Row::new("field_declaration", Thing::Field),
    Row::new("enum_variant", Thing::Field).differs(&[Difference::NestsAsModule]),
]);

const ENTRIES: EntryRules = EntryRules {
    doc_marks: DocMarks {
        around: &["//!", "/*!"],
        ..DocMarks::BLOCK_OR_LINE
    },
    // A macro reads by its name: its rules are its code.
    header_end: |node, kind, bodies, lines| match node.kind() {
        "macro_definition" => Some(node.child_by_field_name("name")?.end_position()),
        _ => header_end(node, kind, bodies, lines),
    },
    ..EntryRules::COMMON
};

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "Rust",
    extensions: &["rs"],
    filenames: &[],
    by_content: None,
    compile_target: false,
    grammar: Some(tree_sitter_rust::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    siblings: Some(SiblingRules {
        query: SIBLING_QUERY,
        own: OwnObject::InQuery,
    }),
    stdlib: StdlibRule::Prefixes(&["std::", "core::", "alloc::"]),
    manifests: &["Cargo.toml"],
    defines: DEFINES,
    entries: ENTRIES,
    imports: imports::IMPORTS,
    names: NameRule::PLAIN,
    line_comment: "//",
    strip_family: Some(StripFamily::Rust),
    callee_filter: Some(callee_is_call),
    calls_into: &[Lang::C],
    call_forms: CallForms {
        own: &["self", "Self"],
        around: Some(module_around),
        dot_follows_value: true,
        bases: Bases::Typed(&["for"]),
        macro_mark: Some('!'),
        ..CallForms::PLAIN
    },
    tests: TESTS,
    words: OutlineWords::COMMON,
};

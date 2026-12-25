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
use crate::lang::treesitter::is_comment;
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

/// Whether a node of a Rust file is test code by its source: it, or an item
/// around it, has an attribute that only a test build takes it with.
fn is_test_site(node: &Node, content: &[u8]) -> bool {
    let around = std::iter::successors(Some(*node), Node::parent);
    let mut attributes = around.flat_map(|node| {
        let above = std::iter::successors(node.prev_sibling(), Node::prev_sibling);
        let above = above.take_while(|n| n.kind() == "attribute_item" || is_comment(*n));
        // `#![cfg(test)]` at the top of a file or a module is of all of it.
        let first = std::iter::successors(node.named_child(0), Node::next_named_sibling);
        let within = first.take_while(|n| n.kind() == "inner_attribute_item" || is_comment(*n));
        above.chain(within)
    });
    attributes.any(|attribute| marks_test(attribute, content))
}

/// Whether `item`, an attribute or a comment, is `#[test]`, a `#[<path>::test]`
/// such as `#[tokio::test]`, or a `#[cfg(…)]` that holds for a test build alone.
fn marks_test(item: Node, content: &[u8]) -> bool {
    let attribute = item.named_child(0).filter(|a| a.kind() == "attribute");
    let Some((attribute, path)) = attribute.and_then(|a| Some((a, a.named_child(0)?))) else {
        return false;
    };
    let name = path.child_by_field_name("name").unwrap_or(path);
    match name.utf8_text(content) {
        Ok("test") => true,
        Ok("cfg") => attribute
            .child_by_field_name("arguments")
            .is_some_and(|predicate| are_of_tests(predicate, content).contains(&true)),
        _ => false,
    }
}

/// Whether each predicate in `list`, the tokens in the brackets of a `cfg`,
/// `all`, `any` or `not`, holds for a test build alone.
fn are_of_tests(list: Node, content: &[u8]) -> Vec<bool> {
    let mut cursor = list.walk();
    let tokens: Vec<Node> = list.children(&mut cursor).collect();
    let predicates = tokens.split(|token| token.kind() == ",");
    let predicates = predicates.map(|tokens| tokens.iter().filter(|token| token.is_named()));
    predicates
        .filter_map(|mut parts| {
            let name = parts.next()?.utf8_text(content).ok()?;
            let inner = parts.next().map(|list| are_of_tests(*list, content));
            Some(match (name, inner) {
                ("test", None) => true,
                ("all", Some(inner)) => inner.contains(&true),
                ("any", Some(inner)) => !inner.is_empty() && !inner.contains(&false),
                _ => false,
            })
        })
        .collect()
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsed::parse;

    /// A `cfg` that holds for a test build alone marks test code, on any item
    /// and inside a module or a file for the whole of it.
    #[test]
    fn code_that_only_a_test_build_has_is_test_code() {
        for (source, is_test) in [
            ("#[test]\nfn f() { settle(); }", true),
            ("#[tokio::test(flavor = \"x\")]\nfn f() { settle(); }", true),
            ("#[cfg(test)]\nmod m { fn f() { settle(); } }", true),
            (
                "#[cfg(all(test, unix))]\nmod m { fn f() { settle(); } }",
                true,
            ),
            (
                "#[cfg(all(feature = \"a\", all(not(unix), test)))]\nuse settle;",
                true,
            ),
            (
                "#[cfg(any(all(test, unix), all(test, windows)))]\nmod m { fn f() { settle(); } }",
                true,
            ),
            ("#[cfg(test)]\nimpl Till { fn f() { settle(); } }", true),
            ("fn f() {\n    #[cfg(test)]\n    settle();\n}", true),
            ("//! Heading.\n#![cfg(test)]\nfn f() { settle(); }", true),
            (
                "mod m {\n    #![cfg(test)]\n    fn f() { settle(); }\n}",
                true,
            ),
            ("#[cfg(not(test))]\nmod m { fn f() { settle(); } }", false),
            (
                "#[cfg(any(test, feature = \"a\"))]\nmod m { fn f() { settle(); } }",
                false,
            ),
            (
                "#[cfg(all(unix, not(test)))]\nmod m { fn f() { settle(); } }",
                false,
            ),
            ("#[cfg(feature = \"test\")]\nfn f() { settle(); }", false),
            ("#[cfg_attr(test, inline)]\nfn f() { settle(); }", false),
            ("#[cfg(test)]\nmod m {}\nfn f() { settle(); }", false),
            ("fn f() { settle(); }", false),
        ] {
            let parsed = parse(source, Lang::Rust);
            let at = source.find("settle").expect("a use");
            let node = parsed.root().descendant_for_byte_range(at, at + 6);
            let found = is_test_site(&node.expect("a node"), source.as_bytes());
            assert_eq!(found, is_test, "{source}");
        }
    }
}

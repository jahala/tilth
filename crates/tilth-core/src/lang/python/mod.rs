//! Python language spec. Diverges on: stdlib first-segment rule (`.` separator),
//! `self` as a name like any other.

mod imports;

use crate::lang::definitions::{Definitions, Row, Thing};
use crate::lang::spec::{
    Bases, CallForms, EntryRules, LangSpec, NameRule, OutlineWords, OwnObject, SiblingRules,
    StdlibRule, StripFamily, TestRules,
};
use crate::lang::treesitter::{assigned, opens_assignment};

const CALLEE_QUERY: &str = concat!(
    "(call function: (identifier) @callee)\n",
    "(call function: (attribute attribute: (identifier) @callee))\n",
);

const SIBLING_QUERY: &str = "(attribute object: (identifier) @obj attribute: (identifier) @ref)\n";

/// Common stdlib modules — not exhaustive, but covers the noisy ones.
const STDLIB_MODULES: &[&str] = &[
    "os",
    "sys",
    "re",
    "json",
    "math",
    "time",
    "datetime",
    "pathlib",
    "typing",
    "collections",
    "functools",
    "itertools",
    "abc",
    "io",
    "logging",
    "unittest",
    "dataclasses",
    "enum",
    "copy",
    "hashlib",
    "subprocess",
    "threading",
    "asyncio",
];

const TESTS: TestRules = TestRules {
    file_name: |stem, _| {
        if stem.starts_with("test_") {
            Some("test_*.py")
        } else if stem.ends_with("_test") {
            Some("*_test.py")
        } else {
            (stem == "conftest").then_some("conftest.py")
        }
    },
    ..TestRules::BY_DIRECTORY
};

/// A name is bound by assignment, at its first binding in a module or a
/// class.
const DEFINES: Definitions = Definitions::by_kind(&[
    Row::new("function_definition", Thing::Function),
    Row::new("class_definition", Thing::Class),
    Row::new("assignment", Thing::Field)
        .when(in_class)
        .binding(assigned, is_plain),
    Row::new("assignment", Thing::Variable)
        .when(opens_assignment)
        .binding(assigned, is_plain),
]);

/// Whether an assignment is a statement of a class's own body.
fn in_class(assignment: tree_sitter::Node) -> bool {
    let block = assignment.parent().and_then(|statement| statement.parent());
    let holder = block.and_then(|block| block.parent());
    holder.is_some_and(|holder| holder.kind() == "class_definition")
}

/// Whether an assignment binds what it sets: `self.x = 1` sets an attribute.
fn is_plain(target: tree_sitter::Node, _: &str) -> bool {
    target.kind() == "identifier"
}

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "Python",
    extensions: &["py", "pyi", "pyw"],
    filenames: &[],
    by_content: None,
    compile_target: false,
    grammar: Some(tree_sitter_python::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    siblings: Some(SiblingRules {
        query: SIBLING_QUERY,
        own: OwnObject::Named("self"),
    }),
    stdlib: StdlibRule::PythonSegment(STDLIB_MODULES),
    manifests: &["pyproject.toml", "setup.py"],
    defines: DEFINES,
    entries: EntryRules {
        // An assignment is a statement of its own, read as an expression.
        groups: &["expression_statement"],
        ..EntryRules::COMMON
    },
    imports: imports::IMPORTS,
    names: NameRule::PLAIN,
    line_comment: "#",
    strip_family: Some(StripFamily::Python),
    callee_filter: None,
    calls_into: &[],
    call_forms: CallForms {
        own: &["self", "cls"],
        bases: Bases::Untyped(&["argument_list"]),
        ..CallForms::PLAIN
    },
    tests: TESTS,
    words: OutlineWords::COMMON,
};

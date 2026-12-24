//! Python language spec. Diverges on: stdlib first-segment rule (`.` separator),
//! `self` as a name like any other.

mod imports;

use crate::lang::definitions::{Definitions, Difference, Row, Thing};
use crate::lang::spec::{
    DefinitionOps, LangSpec, NameRule, OutlineWords, OwnObject, SiblingRules, StdlibRule,
    StripFamily, TestRules, DEFAULT_DEFS, DEFAULT_DEF_KINDS,
};
use crate::lang::treesitter::{assigned_name, extract_definition_name};
use crate::test_structure::called_tests;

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

/// Python declarations: a name bound by assignment at module or class level
/// (`MAX = 10`, `y = z = 3`, `timeout: int = 5`, a dataclass's `name: str`),
/// at its first binding in that scope. In a function it is a local.
const PYTHON_DECLARATION_KINDS: &[&str] = &["assignment"];

/// The name a Python definition binds. An assignment binds one only to a
/// plain name: `self.x = 1` sets an attribute, and `a, b = pair` unpacks.
fn definition_name(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    if node.kind() == "assignment" {
        assigned_name(node, lines, "identifier")
    } else {
        extract_definition_name(node, lines)
    }
}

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
    in_source: None,
    entries: called_tests,
};

/// A name is bound by assignment, at its first binding in a module or a
/// class.
const DEFINES: Definitions = Definitions::by_kind(&[
    Row::new("function_definition", Thing::Function),
    Row::new("class_definition", Thing::Class),
    Row::new("assignment", Thing::Variable)
        .named(assigned)
        .differs(&[Difference::NotInScope]),
]);

/// The plain name an assignment binds: `self.x = 1` sets an attribute, and
/// `a, b = pair` unpacks.
fn assigned(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    assigned_name(node, lines, "identifier")
}

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "Python",
    extensions: &["py", "pyi"],
    filenames: &[],
    by_content: None,
    grammar: Some(tree_sitter_python::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    siblings: Some(SiblingRules {
        query: SIBLING_QUERY,
        own: OwnObject::Named("self"),
    }),
    stdlib: StdlibRule::PythonSegment(STDLIB_MODULES),
    manifests: &["pyproject.toml", "setup.py"],
    definition_kinds: DEFAULT_DEF_KINDS,
    declaration_kinds: PYTHON_DECLARATION_KINDS,
    defines: DEFINES,
    imports: imports::IMPORTS,
    names: NameRule::PLAIN,
    strip_family: Some(StripFamily::Python),
    callee_filter: None,
    is_callee_keyword: |_| false,
    tests: TESTS,
    words: OutlineWords::COMMON,
    definitions: DefinitionOps {
        extract_name: definition_name,
        weight: DEFAULT_DEFS.weight,
    },
};

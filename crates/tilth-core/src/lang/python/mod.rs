//! Python language spec. Diverges on: stdlib first-segment rule (`.` separator).

mod imports;

use crate::lang::spec::{
    DefinitionOps, LangSpec, NameRule, StdlibRule, StripFamily, DEFAULT_DEFS, DEFAULT_DEF_KINDS,
};
use crate::lang::treesitter::{assigned_name, extract_definition_name};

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

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "Python",
    extensions: &["py", "pyi"],
    filenames: &[],
    grammar: Some(tree_sitter_python::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    sibling_query: Some(SIBLING_QUERY),
    stdlib: StdlibRule::PythonSegment(STDLIB_MODULES),
    manifests: &["pyproject.toml", "setup.py"],
    definition_kinds: DEFAULT_DEF_KINDS,
    declaration_kinds: PYTHON_DECLARATION_KINDS,
    imports: imports::IMPORTS,
    names: NameRule::PLAIN,
    strip_family: Some(StripFamily::Python),
    extract_receiver: None,
    callee_filter: None,
    test_site: None,
    definitions: DefinitionOps {
        extract_name: definition_name,
        weight: DEFAULT_DEFS.weight,
    },
};

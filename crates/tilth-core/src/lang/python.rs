//! Python language spec. Diverges on: stdlib first-segment rule (`.` separator).

use crate::lang::spec::{
    DefinitionOps, LangSpec, NameRule, ReachRule, StdlibRule, StripFamily, DEFAULT_DEFS,
    DEFAULT_DEF_KINDS,
};
use crate::lang::treesitter::{
    assigned_name, extract_definition_name, node_text_simple, NodeTextMode,
};
use crate::types::{OutlineEntry, Reach};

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

/// Python's convention: a module-level name that starts with `_` is its
/// module's own, unless the module's `__all__` lists it. In a class, the
/// language itself hides only a name it mangles, one that starts with
/// `__` and does not end with it; a member that starts with one `_` is
/// private by convention alone, and tests call it, so it stays public.
const REACH: ReachRule = ReachRule {
    declared: declared_reach,
    file: Some(listed_in_all),
};

fn declared_reach(node: tree_sitter::Node, _lines: &[&str], name: &str) -> Reach {
    // A decorated definition sits in its decorators' node.
    let holder = node
        .parent()
        .filter(|parent| parent.kind() == "decorated_definition")
        .map_or_else(|| node.parent(), |decorated| decorated.parent());
    let in_class = holder.is_some_and(|body| body.kind() == "block");
    let private = if in_class {
        name.starts_with("__") && !name.ends_with("__")
    } else {
        name.starts_with('_') && !(name.len() > 4 && name.starts_with("__") && name.ends_with("__"))
    };
    if private {
        Reach::File
    } else {
        Reach::Public
    }
}

/// Makes public each top-level entry that the module's `__all__` lists,
/// by assignment (`__all__ = [...]`) or by extension (`__all__ += (...)`).
fn listed_in_all(entries: &mut [OutlineEntry], root: tree_sitter::Node, lines: &[&str]) {
    let mut listed: Vec<String> = Vec::new();
    let mut cursor = root.walk();
    for statement in root.named_children(&mut cursor) {
        let Some(assignment) = statement
            .named_child(0)
            .filter(|a| matches!(a.kind(), "assignment" | "augmented_assignment"))
        else {
            continue;
        };
        let names_all = assignment
            .child_by_field_name("left")
            .is_some_and(|left| node_text_simple(left, lines, NodeTextMode::Full) == "__all__");
        let Some(value) = assignment
            .child_by_field_name("right")
            .filter(|v| names_all && matches!(v.kind(), "list" | "tuple"))
        else {
            continue;
        };
        let mut items = value.walk();
        for item in value.named_children(&mut items) {
            let mut parts = item.walk();
            let content = item
                .named_children(&mut parts)
                .find(|part| part.kind() == "string_content");
            if let Some(content) = content {
                listed.push(node_text_simple(content, lines, NodeTextMode::Full));
            }
        }
    }
    for entry in entries {
        if listed.contains(&entry.name) {
            entry.reach = Reach::Public;
        }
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
    names: NameRule::PLAIN,
    strip_family: Some(StripFamily::Python),
    extract_receiver: None,
    callee_filter: None,
    test_site: None,
    definitions: DefinitionOps {
        extract_name: definition_name,
        weight: DEFAULT_DEFS.weight,
    },
    reach: Some(REACH),
};

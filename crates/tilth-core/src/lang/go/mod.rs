//! Go language spec. Diverges on: stdlib rule, definition kinds, packages of
//! one directory, and methods that name their object by a receiver.

mod imports;

use tree_sitter::Node;

use crate::lang::definitions::{Definitions, Row, Thing};
use crate::lang::entries::{DocMarks, doc_comment};
use crate::lang::spec::{
    CallForms, EntryRules, LangSpec, NameRule, OutlineWords, OwnObject, SiblingRules, StdlibRule,
    StripFamily, TestRules,
};
use crate::lang::treesitter::{has_child, is_bodiless, name_fields};
use crate::types::Lang;

const CALLEE_QUERY: &str = concat!(
    "(call_expression function: (identifier) @callee)\n",
    "(call_expression function: (selector_expression field: (field_identifier) @callee))\n",
    // One type argument that reads as an expression too (`f[T]()`, `f[*T]()`)
    // parses as an index, and with one argument after it (`f[T](x)`) the call
    // parses as a conversion to a generic type: without the types the grammar
    // cannot tell them apart, just as it reads `MyInt(x)` as a call. An index
    // no type could be (`fns[0]()`, `fns[*new(int)]()`) calls an element, so
    // it is left out; `fns[i]()` looks exactly like `f[T]()` and still counts.
    // Other type arguments (`f[[]T]()`, `f[pkg.T]()`, `f[A, B]()`) parse as
    // `type_arguments` beside a plain `function`, which the two patterns above
    // already match.
    "(call_expression function: (index_expression operand: [(identifier) @callee (selector_expression field: (field_identifier) @callee)] index: [(identifier) (unary_expression operator: \"*\") (parenthesized_expression)]))\n",
    "(type_conversion_expression type: (generic_type type: [(type_identifier) @callee (qualified_type name: (type_identifier) @callee)]))\n",
);

fn callee_is_call(node: &Node, _content: &[u8]) -> bool {
    let holder = node.parent().and_then(|parent| {
        if parent.kind() == "selector_expression" {
            parent.parent()
        } else {
            Some(parent)
        }
    });
    holder
        .filter(|holder| holder.kind() == "index_expression")
        .and_then(|index| index.child_by_field_name("index"))
        .is_none_or(index_could_be_type)
}

/// In an index parsed as an expression, only type-shaped syntax is ambiguous.
fn index_could_be_type(index: Node) -> bool {
    let mut next = Some(index);
    while let Some(node) = next {
        next = match node.kind() {
            "selector_expression" => {
                return node
                    .child_by_field_name("operand")
                    .is_some_and(|operand| could_name_type(operand.kind()));
            }
            "unary_expression" if has_child(node, "*") => node.child_by_field_name("operand"),
            "parenthesized_expression" => {
                let mut cursor = node.walk();
                node.named_children(&mut cursor)
                    .find(|child| !child.is_extra())
            }
            kind => return could_name_type(kind),
        };
    }
    false
}

fn could_name_type(kind: &str) -> bool {
    // A declaration can shadow a predeclared name the grammar treats specially.
    matches!(kind, "identifier" | "nil" | "true" | "false" | "iota")
}

const SIBLING_QUERY: &str =
    "(selector_expression operand: (identifier) @obj field: (field_identifier) @ref)\n";

/// Root (first `/`-segment) of each Go stdlib package. A Go import is stdlib
/// when its first path segment is one of these — covering both single-segment
/// (`fmt`) and multi-segment (`net/http`, `encoding/json`) forms. Matching the
/// root (not the whole path) avoids misclassifying a local package like
/// `mypackage` while still suppressing the noisy multi-segment stdlib paths.
const GO_STDLIB_ROOTS: &[&str] = &[
    "archive",
    "bufio",
    "bytes",
    "cmp",
    "compress",
    "container",
    "context",
    "crypto",
    "database",
    "debug",
    "embed",
    "encoding",
    "errors",
    "flag",
    "fmt",
    "go",
    "hash",
    "html",
    "image",
    "index",
    "io",
    "log",
    "maps",
    "math",
    "mime",
    "net",
    "os",
    "path",
    "plugin",
    "reflect",
    "regexp",
    "runtime",
    "slices",
    "sort",
    "strconv",
    "strings",
    "sync",
    "syscall",
    "testing",
    "text",
    "time",
    "unicode",
    "unsafe",
    // Go 1.23+ additions
    "iter",
    "unique",
];

const TESTS: TestRules = TestRules {
    file_name: |stem, _| stem.ends_with("_test").then_some("*_test.go"),
    ..TestRules::BY_DIRECTORY
};

/// A `type`, `const` or `var` declaration has no name of its own: each name
/// sits on a spec inside it, and a grouped block (`const ( ... )`) holds one
/// spec per member.
const DEFINES: Definitions = Definitions::by_kind(&[
    // A body in assembly is not in the file.
    Row::new("function_declaration", Thing::Signature).when(is_bodiless),
    Row::new("function_declaration", Thing::Function),
    Row::new("method_declaration", Thing::Signature).when(is_bodiless),
    Row::new("method_declaration", Thing::Function),
    Row::new("method_elem", Thing::Signature),
    spec_of("type_spec", Thing::Struct).when(|node| defines_type(node, "struct_type")),
    spec_of("type_spec", Thing::Interface).when(|node| defines_type(node, "interface_type")),
    spec_of("type_spec", Thing::Type),
    spec_of("type_alias", Thing::Type),
    spec_of("const_spec", Thing::Constant),
    spec_of("var_spec", Thing::Variable),
    spec_of("field_declaration", Thing::Field),
]);

/// A spec or a field, which can bind several names. The blank `_` binds none.
const fn spec_of(kind: &'static str, thing: Thing) -> Row {
    Row::new(kind, thing).binding(name_fields, |_, name| name != "_")
}

/// Whether a `type` spec defines a type of `kind`.
fn defines_type(spec: Node, kind: &str) -> bool {
    spec.child_by_field_name("type")
        .is_some_and(|defined| defined.kind() == kind)
}

const ENTRIES: EntryRules = EntryRules {
    groups: &[
        "type_declaration",
        "const_declaration",
        "var_declaration",
        "var_spec_list",
    ],
    is_entry: is_declared,
    doc: spec_doc,
    ..EntryRules::COMMON
};

/// Whether a definition stands where one can: a syntax error leaves a spec
/// behind outside any declaration.
fn is_declared(node: Node) -> bool {
    if !matches!(
        node.kind(),
        "type_spec" | "type_alias" | "const_spec" | "var_spec"
    ) {
        return true;
    }
    let holder = node.parent();
    let declaration = holder.and_then(|holder| match holder.kind() {
        "var_spec_list" => holder.parent(),
        _ => Some(holder),
    });
    declaration.is_some_and(|declaration| ENTRIES.groups.contains(&declaration.kind()))
}

/// The comment above a member of a group documents the member. A declaration
/// of one spec has its comment above the keyword.
fn spec_doc(node: Node, lines: &[&str], marks: &DocMarks) -> Option<String> {
    let alone = node.parent().filter(|declaration| {
        ENTRIES.groups.contains(&declaration.kind()) && !has_child(*declaration, "(")
    });
    doc_comment(alone.unwrap_or(node), lines, marks)
}

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "Go",
    extensions: &["go"],
    filenames: &[],
    by_content: None,
    compile_target: false,
    grammar: Some(tree_sitter_go::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    siblings: Some(SiblingRules {
        query: SIBLING_QUERY,
        own: OwnObject::Receiver(method_receiver),
    }),
    stdlib: StdlibRule::Paths(GO_STDLIB_ROOTS),
    manifests: &["go.mod"],
    defines: DEFINES,
    entries: ENTRIES,
    imports: imports::IMPORTS,
    names: NameRule::PLAIN,
    line_comment: "//",
    strip_family: Some(StripFamily::Go),
    callee_filter: Some(callee_is_call),
    calls_into: &[Lang::C],
    call_forms: CallForms::PLAIN,
    tests: TESTS,
    words: OutlineWords::COMMON,
};

/// The name `method` gives its receiver: the `r` of `func (r *Type) Name()`.
fn method_receiver(method: Node) -> Option<Node> {
    let receiver = method.child_by_field_name("receiver")?.named_child(0)?;
    receiver.child_by_field_name("name")
}

/// Package-level Go declarations of every kind the outline, symbol search and
/// grok must see: a grouped `const` block, a single `const`, a `var`, a struct
/// `type` and a function. Shared by the Go tests in `outline`,
/// `search::symbol` and `search::grok` so they pin one source.
#[cfg(any(test, feature = "test-fixtures"))]
pub const GO_DECLARATIONS_FIXTURE: &str = "package main

const (
    StatusActive   = \"active\"
    StatusInactive = \"inactive\"
)
const Version = \"1.0.0\"
var GlobalCounter int
type Server struct{ Addr string }
func NewServer(addr string) *Server { return &Server{Addr: addr} }
";

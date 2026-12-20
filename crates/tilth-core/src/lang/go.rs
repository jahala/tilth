//! Go language spec. Diverges on: stdlib rule, method-receiver extraction and
//! definition kinds.

use streaming_iterator::StreamingIterator;

use crate::lang::spec::{LangSpec, NameRule, ReachRule, StdlibRule, StripFamily, DEFAULT_DEFS};
use crate::types::Reach;

const CALLEE_QUERY: &str = concat!(
    "(call_expression function: (identifier) @callee)\n",
    "(call_expression function: (selector_expression field: (field_identifier) @callee))\n",
    // One type argument that reads as an expression too (`f[T]()`, `f[*T]()`)
    // parses as an index, and with one argument after it (`f[T](x)`) the call
    // parses as a conversion to a generic type: without the types the grammar
    // cannot tell them apart, just as it reads `MyInt(x)` as a call. An index
    // no type could be (`fns[0]()`) calls an element, so it is left out;
    // `fns[i]()` looks exactly like `f[T]()` and still counts. Every other
    // type argument (`f[[]T]()`, `f[pkg.T]()`, `f[A, B]()`) parses as
    // `type_arguments` beside a plain `function`, which the two patterns above
    // already match.
    "(call_expression function: (index_expression operand: [(identifier) @callee (selector_expression field: (field_identifier) @callee)] index: [(identifier) (unary_expression operator: \"*\")]))\n",
    "(type_conversion_expression type: (generic_type type: [(type_identifier) @callee (qualified_type name: (type_identifier) @callee)]))\n",
);

const SIBLING_QUERY: &str =
    "(selector_expression operand: (identifier) @recv field: (field_identifier) @ref)\n";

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

/// Go definition node kinds. A `type`, `const` or `var` declaration has no
/// name of its own: each name sits on a spec inside it, and a grouped block
/// (`const ( ... )`) holds one spec per member. The specs are therefore the
/// definitions, as is each method an interface declares. Function-local
/// declarations sit deeper than the definition walker descends, so only
/// package-level ones count.
const GO_DEFINITION_KINDS: &[&str] = &[
    "function_declaration",
    "method_declaration",
    "method_elem",
    "type_spec",
    "type_alias",
    "const_spec",
    "var_spec",
];

/// Go declarations: a named field of a struct (`A, B string` declares two).
/// An embedded field names a type defined elsewhere, so it declares nothing.
const GO_DECLARATION_KINDS: &[&str] = &["field_declaration"];

/// Go's visibility rule: a name that starts with an upper-case letter is
/// exported, and any other is its package's. A spec that binds several
/// names (`var a, B int`) is one entry, which reaches as far as its widest.
const REACH: ReachRule = ReachRule {
    declared: declared_reach,
    file: None,
};

fn declared_reach(_node: tree_sitter::Node, _lines: &[&str], name: &str) -> Reach {
    let exported = name
        .split(", ")
        .any(|name| name.chars().next().is_some_and(char::is_uppercase));
    if exported {
        Reach::Public
    } else {
        Reach::Package
    }
}

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "Go",
    extensions: &["go"],
    filenames: &[],
    grammar: Some(tree_sitter_go::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    sibling_query: Some(SIBLING_QUERY),
    stdlib: StdlibRule::GoRoots(GO_STDLIB_ROOTS),
    manifests: &["go.mod"],
    definition_kinds: GO_DEFINITION_KINDS,
    declaration_kinds: GO_DECLARATION_KINDS,
    names: NameRule::PLAIN,
    strip_family: Some(StripFamily::Go),
    extract_receiver: Some(extract_go_receiver_name),
    callee_filter: None,
    test_site: None,
    definitions: DEFAULT_DEFS,
    reach: Some(REACH),
};

/// For Go methods, extract the receiver parameter name from the first method
/// in the file. Go receiver is the first parameter in `func (r *Type) Name()`.
pub(crate) fn extract_go_receiver_name(
    content: &str,
    ts_lang: &tree_sitter::Language,
) -> Option<String> {
    const GO_RECV_QUERY: &str = "(method_declaration receiver: (parameter_list (parameter_declaration name: (identifier) @recv)))";

    let mut parser = tree_sitter::Parser::new();
    parser.set_language(ts_lang).ok()?;
    let tree = parser.parse(content, None)?;

    let bytes = content.as_bytes();

    let query = crate::lang::treesitter::compiled_query(ts_lang, GO_RECV_QUERY)?;
    let recv_idx = query.capture_index_for_name("recv")?;
    let mut cursor = tree_sitter::QueryCursor::new();
    let mut matches = cursor.matches(query, tree.root_node(), bytes);

    if let Some(m) = matches.next() {
        for cap in m.captures() {
            if cap.index == recv_idx {
                return cap.node.utf8_text(bytes).ok().map(String::from);
            }
        }
    }

    None
}

/// Package-level Go declarations of every kind the outline, symbol search and
/// grok must see: a grouped `const` block, a single `const`, a `var`, a struct
/// `type` and a function. Shared by the Go tests in `lang::outline`,
/// `search::symbol` and `search::grok` so they pin one source.
#[cfg(any(test, feature = "test-fixtures"))]
#[doc(hidden)]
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

//! Go language spec. Diverges on: stdlib rule, definition kinds, packages of
//! one directory, and methods that name their object by a receiver.

mod imports;

use streaming_iterator::StreamingIterator;

use crate::lang::definitions::{Definitions, Difference, Row, Thing};
use crate::lang::outline::outline_language;
use crate::lang::spec::{
    LangSpec, NameRule, OutlineWords, OwnObject, SiblingRules, StdlibRule, StripFamily, TestRules,
    DEFAULT_DEFS,
};
use crate::lang::treesitter::compiled_query;
use crate::parsed::Parsed;
use crate::test_structure::called_tests;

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

const TESTS: TestRules = TestRules {
    file_name: |stem, _| stem.ends_with("_test").then_some("*_test.go"),
    in_source: None,
    entries: called_tests,
};

/// A `type`, `const` or `var` declaration has no name of its own: each name
/// sits on a spec inside it, and a grouped block (`const ( ... )`) holds one
/// spec per member.
const DEFINES: Definitions = Definitions::by_kind(&[
    Row::new("function_declaration", Thing::Function),
    Row::new("method_declaration", Thing::Function),
    Row::new("method_elem", Thing::Signature).differs(&[Difference::NotInScope]),
    Row::new("type_spec", Thing::Type).differs(&[Difference::NotInScope]),
    Row::new("type_alias", Thing::Type).differs(&[Difference::NotInScope]),
    Row::new("const_spec", Thing::Constant).differs(&[Difference::NotInScope]),
    Row::new("var_spec", Thing::Variable).differs(&[Difference::NotInScope]),
    Row::new("field_declaration", Thing::Field),
]);

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "Go",
    extensions: &["go"],
    filenames: &[],
    by_content: None,
    grammar: Some(tree_sitter_go::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    siblings: Some(SiblingRules {
        query: SIBLING_QUERY,
        own: OwnObject::Receiver(method_receiver),
    }),
    stdlib: StdlibRule::GoRoots(GO_STDLIB_ROOTS),
    manifests: &["go.mod"],
    definition_kinds: GO_DEFINITION_KINDS,
    declaration_kinds: GO_DECLARATION_KINDS,
    defines: DEFINES,
    imports: imports::IMPORTS,
    names: NameRule::PLAIN,
    strip_family: Some(StripFamily::Go),
    callee_filter: None,
    is_callee_keyword: |_| false,
    tests: TESTS,
    words: OutlineWords {
        variable: "var",
        ..OutlineWords::COMMON
    },
    definitions: DEFAULT_DEFS,
};

/// The receiver name of the first method in the file: the `r` of
/// `func (r *Type) Name()`.
fn method_receiver(parsed: &Parsed) -> Option<String> {
    const GO_RECV_QUERY: &str = "(method_declaration receiver: (parameter_list (parameter_declaration name: (identifier) @recv)))";

    let grammar = outline_language(parsed.lang())?;
    let query = compiled_query(&grammar, GO_RECV_QUERY)?;
    let recv_idx = query.capture_index_for_name("recv")?;
    let bytes = parsed.text().as_bytes();
    let mut cursor = tree_sitter::QueryCursor::new();
    let mut matches = cursor.matches(query, parsed.root(), bytes);
    let m = matches.next()?;
    let recv = m.captures().iter().find(|cap| cap.index == recv_idx)?;
    recv.node.utf8_text(bytes).ok().map(String::from)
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

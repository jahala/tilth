//! C++ language spec.

use crate::lang::definitions::{Definitions, Difference, Row, Thing};
use crate::lang::spec::{
    DefinitionOps, LangSpec, NameRule, OutlineWords, StdlibRule, StripFamily, TestRules,
    DEFAULT_DEFS,
};
use crate::lang::treesitter::{
    extract_definition_name, is_bodiless_declaration, BODILESS_MEMBER_WEIGHT, PASS_THROUGH_KINDS,
};

/// Every plain and member name; `callee_is_call` keeps the ones a call calls.
const CALLEE_QUERY: &str = concat!("(identifier) @callee\n", "(field_identifier) @callee\n");

/// Keep a name that is what a call's `function` names. C++ wraps that name
/// in a node per way of reaching it: `Ledger::forge()` and `a::b::f()` in
/// `qualified_identifier`s (nested once per scope), `f<int>()` in a
/// `template_function`, `book.settle()` and `p->settle()` in a
/// `field_expression`, `book.template f<int>()` in a `dependent_name` over a
/// `template_method`. Walking up through each wrapper, by the child that
/// holds the name, reaches the call from all of them, at any depth; a name in
/// any other place (the `book` of `book.settle()`, an argument) is not the
/// callee.
fn callee_is_call(node: &tree_sitter::Node, _content: &[u8]) -> bool {
    let mut name = *node;
    while let Some(parent) = name.parent() {
        let holds_name = match parent.kind() {
            "call_expression" => return parent.child_by_field_name("function") == Some(name),
            "field_expression" => parent.child_by_field_name("field"),
            "qualified_identifier" | "template_function" | "template_method" => {
                parent.child_by_field_name("name")
            }
            "dependent_name" => parent.named_child(0),
            _ => return false,
        };
        if holds_name != Some(name) {
            return false;
        }
        name = parent;
    }
    false
}

/// C++ definition node kinds: the C kinds (macros included) plus classes, namespaces and
/// `using X = ...` aliases. A method defined out of class
/// (`int Shape::sides() { ... }`) is a `function_definition`; one declared in
/// its class is a declaration (see [`CPP_DECLARATION_KINDS`]).
const CPP_DEFINITION_KINDS: &[&str] = &[
    "function_definition",
    "struct_specifier",
    "union_specifier",
    "enum_specifier",
    "type_definition",
    "class_specifier",
    "namespace_definition",
    "alias_declaration",
    "preproc_def",
    "preproc_function_def",
];

/// C++ declarations: a member of a class, struct or union declared in its
/// body, data (`int count, other;`, `static constexpr int N = 5;`) or a
/// member function without a body (`int run();`, `virtual void f() = 0;`).
/// The grammar makes a constructor, a destructor and a member template
/// declared there a `declaration`, the kind of a prototype or a variable
/// outside a class, so [`definition_name`] keeps only the ones a class body
/// holds.
const CPP_DECLARATION_KINDS: &[&str] = &["field_declaration", "declaration"];

/// The name a C++ definition binds. A `declaration` binds a member only in
/// a class body: elsewhere it is a prototype of a function defined apart, a
/// variable, or a `friend` that names a function of another scope.
fn definition_name(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    if node.kind() == "declaration" && !is_member(node) {
        return None;
    }
    extract_definition_name(node, lines)
}

/// Whether `node` sits in a class body, through any `template <...>` or
/// preprocessor conditional around it.
fn is_member(node: tree_sitter::Node) -> bool {
    let mut parent = node.parent();
    while let Some(p) = parent.filter(|p| PASS_THROUGH_KINDS.contains(&p.kind())) {
        parent = p.parent();
    }
    parent.is_some_and(|p| p.kind() == "field_declaration_list")
}

/// A member function declared in its class ranks with the other members
/// declared without a body, below the definition that gives it one.
fn definition_weight(node: tree_sitter::Node, lines: &[&str]) -> u16 {
    if is_bodiless_declaration(node) {
        BODILESS_MEMBER_WEIGHT
    } else {
        (DEFAULT_DEFS.weight)(node, lines)
    }
}

const DEFINES: Definitions = Definitions::by_kind(&[
    Row::new("function_definition", Thing::Function),
    Row::new("class_specifier", Thing::Class).differs(&[Difference::NotInScope]),
    Row::new("struct_specifier", Thing::Struct).differs(&[Difference::NotInScope]),
    Row::new("union_specifier", Thing::Struct).differs(&[Difference::NotInScope]),
    Row::new("enum_specifier", Thing::Enum).differs(&[Difference::NotInScope]),
    Row::new("type_definition", Thing::Type).differs(&[Difference::NotInScope]),
    Row::new("alias_declaration", Thing::Type).differs(&[Difference::NotInScope]),
    Row::new("namespace_definition", Thing::Module),
    Row::new("preproc_def", Thing::Macro).differs(&[Difference::NotInScope]),
    Row::new("preproc_function_def", Thing::Macro).differs(&[Difference::NotInScope]),
    Row::new("field_declaration", Thing::Signature)
        .named(member_function)
        .differs(&[Difference::NotInScope]),
    Row::new("field_declaration", Thing::Field),
    Row::new("declaration", Thing::Signature)
        .named(member)
        .differs(&[Difference::NotInScope, Difference::FreeAtTop]),
]);

/// The name of a member function declared in its class (`int run();`), whose
/// kind is a data member's too.
fn member_function(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    is_bodiless_declaration(node)
        .then(|| extract_definition_name(node, lines))
        .flatten()
}

/// The name of a constructor, a destructor or a member template declared in
/// its class. Elsewhere a `declaration` is a prototype of a function defined
/// apart, a variable, or a `friend` that names a function of another scope.
fn member(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    is_member(node)
        .then(|| extract_definition_name(node, lines))
        .flatten()
}

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "C++",
    extensions: &["cpp", "hpp", "cc", "cxx"],
    filenames: &[],
    by_content: None,
    grammar: Some(tree_sitter_cpp::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    siblings: None,
    stdlib: StdlibRule::None,
    manifests: &[],
    definition_kinds: CPP_DEFINITION_KINDS,
    declaration_kinds: CPP_DECLARATION_KINDS,
    defines: DEFINES,
    imports: crate::lang::c::IMPORTS,
    names: NameRule::PLAIN,
    strip_family: Some(StripFamily::CppC),
    callee_filter: Some(callee_is_call),
    is_callee_keyword: |_| false,
    tests: TestRules::BY_DIRECTORY,
    words: OutlineWords::COMMON,
    definitions: DefinitionOps {
        extract_name: definition_name,
        weight: definition_weight,
    },
};

/// A token of C or C++ source, as far as [`has_cpp_syntax`] needs one.
#[derive(Clone, Copy, PartialEq)]
enum Token<'a> {
    Ident(&'a str),
    /// A string literal, so its words are not read as code.
    Str,
    Punct(u8),
}

/// Split C/C++ source into tokens, skipping comments and the insides of
/// character literals. Each token carries whether it starts its line.
fn tokens(src: &str) -> Vec<(Token<'_>, bool)> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut line_start = true;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            line_start = true;
            i += 1;
        } else if b.is_ascii_whitespace() {
            i += 1;
        } else if bytes[i..].starts_with(b"//") {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if bytes[i..].starts_with(b"/*") {
            i += 2;
            while i < bytes.len() && !bytes[i..].starts_with(b"*/") {
                i += 1;
            }
            i += 2;
        } else if b == b'"' || b == b'\'' {
            i += 1;
            while i < bytes.len() && bytes[i] != b && bytes[i] != b'\n' {
                i += if bytes[i] == b'\\' { 2 } else { 1 };
            }
            if b == b'"' {
                out.push((Token::Str, line_start));
            }
            line_start = false;
            i += 1;
        } else if b.is_ascii_alphanumeric() || b == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            out.push((Token::Ident(&src[start..i]), line_start));
            line_start = false;
        } else {
            if b.is_ascii() {
                out.push((Token::Punct(b), line_start));
            }
            line_start = false;
            i += 1;
        }
    }
    out
}

/// Whether C/C++ source holds syntax only C++ has: a class with a body or a
/// base list, a namespace, a template, an access specifier, or a `::` scope
/// outside a C23 attribute list (`[[gnu::cold, gnu::unused]]`). C++ keywords
/// used as C identifiers (`struct list *new`) and words in comments or
/// strings do not count. Neither does `extern "C" { ... }`: a portable C
/// header wraps itself in one for C++ includers, and the code inside is C.
pub(crate) fn has_cpp_syntax(src: &str) -> bool {
    use Token::{Ident, Punct};
    let toks = tokens(src);
    let at = |i: usize| toks.get(i).map(|t| t.0);
    // How deep the walk is inside `[[ ... ]]`, by bracket.
    let mut attribute_depth = 0usize;
    for (i, &(tok, line_start)) in toks.iter().enumerate() {
        match tok {
            Punct(b'[') if attribute_depth > 0 => attribute_depth += 1,
            Punct(b'[') if at(i + 1) == Some(Punct(b'[')) => attribute_depth = 1,
            Punct(b']') if attribute_depth > 0 => attribute_depth -= 1,
            _ => {}
        }
        let Ident(word) = tok else { continue };
        let cpp = match word {
            "class" => {
                matches!(at(i + 1), Some(Ident(_)))
                    && toks[i + 2..]
                        .iter()
                        .map(|t| t.0)
                        .find(|t| {
                            matches!(t, Punct(b'{' | b':' | b';' | b'(' | b')' | b'=' | b'}'))
                        })
                        .is_some_and(|t| matches!(t, Punct(b'{' | b':')))
            }
            "namespace" => {
                at(i + 1) == Some(Punct(b'{'))
                    || (matches!(at(i + 1), Some(Ident(_))) && at(i + 2) == Some(Punct(b'{')))
            }
            "template" => at(i + 1) == Some(Punct(b'<')),
            "public" | "private" | "protected" => {
                line_start && at(i + 1) == Some(Punct(b':')) && at(i + 2) != Some(Punct(b':'))
            }
            // `a::b`, but not a C23 attribute `[[gnu::unused]]`.
            _ => {
                attribute_depth == 0
                    && at(i + 1) == Some(Punct(b':'))
                    && at(i + 2) == Some(Punct(b':'))
                    && matches!(at(i + 3), Some(Ident(_) | Punct(b'~')))
            }
        };
        if cpp {
            return true;
        }
    }
    false
}

/// C++ definitions of every shape the outline and symbol search must see:
/// a reference return type, in-class methods (destructor, operator), out-of-class
/// `Type::name` definitions, nested namespaces, templates, an `extern "C"`
/// block, a type alias and a scoped enum. The in-class declarations (lines 4
/// and 8), the namespace-level prototype (line 14) and the forward
/// `class Forward;` (line 12) must not count as definitions. Shared by the
/// C++ tests in `lang::outline`, `search::symbol` and `search::scope`.
#[cfg(any(test, feature = "test-fixtures"))]
#[doc(hidden)]
pub const CPP_DEFINITIONS_FIXTURE: &str = "int &ref(int &x) { return x; }
class Shape {
 public:
  Shape();
  ~Shape() {}
  int area() const { return 0; }
  bool operator==(const Shape &) const { return true; }
  int sides();
};
Shape::Shape() {}
int Shape::sides() { return 4; }
class Forward;
namespace geo {
namespace detail { int helper(); }
int detail::helper() { return 1; }
template <typename T> T biggest(T a, T b) { return a; }
struct Box {
  int volume() { return 1; }
};
}
template <> int geo::biggest<int>(int a, int b) { return a; }
extern \"C\" { int c_entry(void) { return 0; } }
using Size = unsigned long;
enum class Mode { On, Off };
";

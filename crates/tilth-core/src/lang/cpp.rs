//! C++ language spec.

use crate::lang::definitions::{Definitions, Difference, Row, Thing};
use crate::lang::spec::{
    EntryRules, LangSpec, NameRule, OutlineWords, StdlibRule, StripFamily, TestRules,
};
use crate::lang::treesitter::{
    declared_name, declares_function, extract_definition_name, PASS_THROUGH_KINDS,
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

/// Whether `node` sits in a class body, through any `template <...>` or
/// preprocessor conditional around it.
fn is_member(node: tree_sitter::Node) -> bool {
    let mut parent = node.parent();
    while let Some(p) = parent.filter(|p| PASS_THROUGH_KINDS.contains(&p.kind())) {
        parent = p.parent();
    }
    parent.is_some_and(|p| p.kind() == "field_declaration_list")
}

const DEFINES: Definitions = Definitions::by_kind(&[
    Row::new("function_definition", Thing::Constructor).named(constructor),
    Row::new("function_definition", Thing::Function),
    Row::new("class_specifier", Thing::Class),
    Row::new("struct_specifier", Thing::Struct),
    Row::new("union_specifier", Thing::Struct),
    Row::new("enum_specifier", Thing::Enum),
    Row::new("type_definition", Thing::Type),
    Row::new("alias_declaration", Thing::Type),
    Row::new("namespace_definition", Thing::Module),
    Row::new("preproc_def", Thing::Macro),
    Row::new("preproc_function_def", Thing::Macro),
    Row::new("field_declaration", Thing::Signature)
        .named(member_function)
        .differs(&[Difference::NotInOutline]),
    Row::new("field_declaration", Thing::Field),
    Row::new("declaration", Thing::Signature)
        .named(member)
        .differs(&[Difference::NotInOutline, Difference::FreeAtTop]),
]);

/// The name of a constructor. A destructor and a conversion have no return
/// type either, and a name of another kind; a macro such as `TEST(a, b) {}`
/// reads as one outside any class.
fn constructor(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    if node.child_by_field_name("type").is_some() {
        return None;
    }
    let name = node
        .child_by_field_name("declarator")
        .filter(|declarator| declarator.kind() == "function_declarator")?
        .child_by_field_name("declarator")?;
    let of_a_class = name.kind() == "qualified_identifier" || is_member(node);
    (of_a_class && declared_name(name).kind() == "identifier")
        .then(|| extract_definition_name(node, lines))
        .flatten()
}

/// The name of a member function declared in its class (`int run();`), whose
/// kind is a data member's too.
fn member_function(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    declares_function(node)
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
    defines: DEFINES,
    entries: EntryRules::COMMON,
    imports: crate::lang::c::IMPORTS,
    names: NameRule::PLAIN,
    strip_family: Some(StripFamily::CppC),
    callee_filter: Some(callee_is_call),
    is_callee_keyword: |_| false,
    tests: TestRules::BY_DIRECTORY,
    words: OutlineWords::COMMON,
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

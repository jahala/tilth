//! C++ language spec.

use crate::lang::definitions::{Definitions, Difference, Row, Thing};
use crate::lang::spec::{LangSpec, NameRule, OutlineWords, StdlibRule, StripFamily, TestRules};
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
    Row::new("preproc_def", Thing::Define),
    Row::new("preproc_function_def", Thing::Macro),
    Row::new("field_declaration", Thing::Signature).named(member_function),
    Row::new("field_declaration", Thing::Field),
    Row::new("declaration", Thing::Signature)
        .named(member)
        .differs(&[Difference::FreeAtTop]),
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
    // The endings the documentation of GCC ("Options Controlling the Kind of
    // Output"), Clang ("Standard C++ Modules", and the driver's table of
    // types) and MSVC (`/interface`) gives C++.
    extensions: &[
        "cpp", "hpp", "cc", "cxx", "hh", "hxx", "h++", "hp", "tcc", "c++", "cp", "ccm", "cppm",
        "cxxm", "c++m", "ixx", "C", "CC", "CPP", "CXX", "C++", "H", "HPP",
    ],
    filenames: &[],
    by_content: None,
    compile_target: false,
    grammar: Some(tree_sitter_cpp::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    siblings: None,
    stdlib: StdlibRule::None,
    manifests: &[],
    defines: DEFINES,
    entries: crate::lang::c::ENTRIES,
    imports: crate::lang::c::IMPORTS,
    names: NameRule::PLAIN,
    strip_family: Some(StripFamily::CppC),
    callee_filter: Some(callee_is_call),
    is_callee_keyword: |_| false,
    tests: TestRules::BY_DIRECTORY,
    words: OutlineWords::COMMON,
};

/// C++ definitions of every shape the outline and symbol search must see:
/// a reference return type, in-class methods (destructor, operator), out-of-class
/// `Type::name` definitions, nested namespaces, templates, an `extern "C"`
/// block, a type alias and a scoped enum. The in-class declarations (lines 4
/// and 8), the namespace-level prototype (line 14) and the forward
/// `class Forward;` (line 12) must not count as definitions. Shared by the
/// C++ tests in `outline`, `search::symbol` and `search::scope`.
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

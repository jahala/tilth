//! C++ language spec.

use tree_sitter::Node;

use crate::lang::c::{STANDARD_HEADERS, defines_variables, variables};
use crate::lang::definitions::{Definitions, Difference, Row, Thing};
use crate::lang::spec::{
    Bases, CallForms, EntryRules, LangSpec, NameRule, OutlineWords, OwnObject, SiblingRules,
    StdlibRule, StripFamily, TestRules,
};
use crate::lang::treesitter::{
    PASS_THROUGH_KINDS, declarators, declared_name, declares_function, extract_definition_name,
    first_line,
};
use crate::types::Lang;

/// Every plain and member name; `callee_is_call` keeps the ones a call calls.
const CALLEE_QUERY: &str = concat!("(identifier) @callee\n", "(field_identifier) @callee\n");

const SIBLING_QUERY: &str = "(field_expression argument: (this) field: (field_identifier) @ref)\n";

/// Keep a name that is what a call's `function` names. C++ wraps that name
/// in a node per way of reaching it: `Ledger::forge()` and `a::b::f()` in
/// `qualified_identifier`s (nested once per scope), `f<int>()` in a
/// `template_function`, `book.settle()` and `p->settle()` in a
/// `field_expression`, `book.template f<int>()` in a `dependent_name` over a
/// `template_method`. Walking up through each wrapper, by the child that
/// holds the name, reaches the call from all of them, at any depth; a name in
/// any other place (the `book` of `book.settle()`, an argument) is not the
/// callee.
fn callee_is_call(node: &Node, _content: &[u8]) -> bool {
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

/// The class whose body `node` sits in, through any `template <...>` or
/// preprocessor conditional around it.
fn class_around(node: Node) -> Option<Node> {
    let mut parent = node.parent();
    while let Some(p) = parent.filter(|p| PASS_THROUGH_KINDS.contains(&p.kind())) {
        parent = p.parent();
    }
    parent
        .filter(|p| p.kind() == "field_declaration_list")?
        .parent()
}

fn is_member(node: Node) -> bool {
    class_around(node).is_some()
}

/// The name of a constructor, a destructor or a member template declared in
/// its class. With no type and a plain name it is a constructor if the name
/// is the class's, and else a macro call: `DECLARE_CALL(run, int());`.
fn member_name(node: Node, lines: &[&str]) -> Option<String> {
    let name = extract_definition_name(node, lines)?;
    let is_plain = declared_name(node.child_by_field_name("declarator")?).kind() == "identifier";
    if !is_plain || node.child_by_field_name("type").is_some() {
        return Some(name);
    }
    // Behind a scope (`a::B`) and before template arguments (`B<int>`).
    let mut class = class_around(node)?.child_by_field_name("name")?;
    while let Some(inner) = class.child_by_field_name("name") {
        class = inner;
    }
    (first_line(class, lines) == name).then_some(name)
}

const DEFINES: Definitions = Definitions::by_kind(&[
    Row::new("function_definition", Thing::Constructor).when(is_constructor),
    Row::new("function_definition", Thing::Function),
    Row::new("class_specifier", Thing::Class),
    Row::new("struct_specifier", Thing::Struct),
    Row::new("union_specifier", Thing::Union),
    Row::new("enum_specifier", Thing::Enum),
    Row::new("type_definition", Thing::Type).binding(declarators, |_, _| true),
    Row::new("alias_declaration", Thing::Type),
    Row::new("namespace_definition", Thing::Module),
    Row::new("preproc_def", Thing::Define),
    Row::new("preproc_function_def", Thing::Macro),
    Row::new("field_declaration", Thing::Signature).when(declares_function),
    Row::new("field_declaration", Thing::Field).binding(declarators, |_, _| true),
    Row::new("enumerator", Thing::Field),
    Row::new("declaration", Thing::Signature)
        .when(is_member)
        .named(member_name)
        .differs(&[Difference::FreeAtTop]),
    // Elsewhere it can also be a prototype of a function defined apart, or a
    // `friend` that names a function of another scope.
    Row::new("declaration", Thing::Variable)
        .when(defines_variables)
        .binding(variables, |_, _| true)
        .differs(&[Difference::FreeAtTop]),
]);

/// Whether function `node` is a constructor. A destructor and a conversion
/// have no return type either, and a name of another kind; a macro such as
/// `TEST(a, b) {}` reads as one outside any class.
fn is_constructor(node: Node) -> bool {
    let name = node
        .child_by_field_name("declarator")
        .filter(|declarator| declarator.kind() == "function_declarator")
        .and_then(|declarator| declarator.child_by_field_name("declarator"));
    node.child_by_field_name("type").is_none()
        && name.is_some_and(|name| {
            (name.kind() == "qualified_identifier" || is_member(node))
                && declared_name(name).kind() == "identifier"
        })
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
    siblings: Some(SiblingRules {
        query: SIBLING_QUERY,
        own: OwnObject::InQuery,
    }),
    stdlib: StdlibRule::Paths(STANDARD_HEADERS),
    manifests: &[],
    defines: DEFINES,
    entries: EntryRules {
        // A constructor's code starts at its initializers.
        bodies: &["field_initializer_list"],
        ..crate::lang::c::ENTRIES
    },
    imports: crate::lang::c::IMPORTS,
    names: NameRule::PLAIN,
    line_comment: "//",
    strip_family: Some(StripFamily::CppC),
    callee_filter: Some(callee_is_call),
    calls_into: &[Lang::C],
    call_forms: CallForms {
        own: &["this"],
        members_bare: true,
        dot_follows_value: true,
        macros_open_scopes: true,
        bases: Bases::Typed(&["base_class_clause"]),
        ..CallForms::PLAIN
    },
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

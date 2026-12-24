//! C language spec, and when a header it claims is C++.

use std::path::Path;

use crate::lang::cpp::has_cpp_syntax;
use crate::lang::definitions::{Definitions, Difference, Row, Thing};
use crate::lang::import_rules::{
    module_by_stem, source_by_shape, ImportRules, Reference, Resolver, Statements, Target,
};
use crate::lang::spec::{
    LangSpec, NameRule, OutlineWords, StdlibRule, StripFamily, TestRules, DEFAULT_DEFS,
};
use crate::manifests::Manifests;
use crate::types::Lang;

const CALLEE_QUERY: &str = concat!(
    "(call_expression function: (identifier) @callee)\n",
    "(call_expression function: (field_expression field: (field_identifier) @callee))\n",
);

/// C definition node kinds: functions with a body, the types a
/// `struct`/`union`/`enum` body or a `typedef` defines, and `#define` macros.
/// A prototype is a
/// `declaration`, so it is not a definition; neither is a `struct point` with
/// no body, which `extract_definition_name` gives no name.
const C_DEFINITION_KINDS: &[&str] = &[
    "function_definition",
    "struct_specifier",
    "union_specifier",
    "enum_specifier",
    "type_definition",
    "preproc_def",
    "preproc_function_def",
];

/// C declarations: a field of a struct or union (`int y, z;` declares two).
const C_DECLARATION_KINDS: &[&str] = &["field_declaration"];

/// A prototype is a `declaration`, so it defines nothing; neither does a
/// `struct point` with no body.
const DEFINES: Definitions = Definitions::by_kind(&[
    Row::new("function_definition", Thing::Function),
    Row::new("struct_specifier", Thing::Struct).differs(&[Difference::NotInScope]),
    Row::new("union_specifier", Thing::Struct).differs(&[Difference::NotInScope]),
    Row::new("enum_specifier", Thing::Enum).differs(&[Difference::NotInScope]),
    Row::new("type_definition", Thing::Type).differs(&[Difference::NotInScope]),
    Row::new("preproc_def", Thing::Macro).differs(&[Difference::NotInScope]),
    Row::new("preproc_function_def", Thing::Macro).differs(&[Difference::NotInScope]),
    Row::new("field_declaration", Thing::Field),
]);

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "C",
    extensions: &["c", "h"],
    filenames: &[],
    by_content: Some(header_lang),
    grammar: Some(tree_sitter_c::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    siblings: None,
    stdlib: StdlibRule::None,
    manifests: &[],
    definition_kinds: C_DEFINITION_KINDS,
    declaration_kinds: C_DECLARATION_KINDS,
    defines: DEFINES,
    imports: IMPORTS,
    names: NameRule::PLAIN,
    strip_family: Some(StripFamily::CppC),
    callee_filter: None,
    is_callee_keyword: |_| false,
    tests: TestRules::BY_DIRECTORY,
    words: OutlineWords::COMMON,
    definitions: DEFAULT_DEFS,
};

/// The import rules of C and C++: one `#include` per line.
pub(crate) const IMPORTS: ImportRules = ImportRules {
    statements: Statements::Lines,
    is_line: |line| line.starts_with("#include"),
    is_external,
    source_in: source_by_shape,
    resolver: Some(Resolver {
        target: included_file,
        // An include names a header, never a source file.
        can_name: |file, _| file.extension().is_some_and(|e| e == "h" || e == "hpp"),
    }),
    module_name: module_by_stem,
    package: None,
    reexports: None,
    private_names: None,
};

/// `.h` names C's headers and C++'s: one that holds C++ syntax is C++.
fn header_lang(path: &Path, content: &str) -> Lang {
    if path.extension().is_some_and(|e| e == "h") && has_cpp_syntax(content) {
        Lang::Cpp
    } else {
        Lang::C
    }
}

fn is_external(source: &str) -> bool {
    !source.starts_with('"')
}

/// The file a quoted include in `file` names.
fn included_file(reference: &Reference, file: &Path, _: &Manifests) -> Option<Target> {
    let source = &reference.import()?.source;
    let candidate = file.parent()?.join(source.trim_matches('"'));
    (!is_external(source) && candidate.exists()).then(|| candidate.into())
}

/// C definitions of every shape the outline, symbol search and grok must see,
/// next to the declarations that must not count as definitions: a forward
/// `struct point;` (line 3), a prototype (line 9) and a bodiless
/// `struct point` used as a return type (line 17). The include guard wraps the
/// type definitions, as it does in a header. Shared by the C tests in
/// `lang::outline`, `search::symbol` and `search::scope`.
#[cfg(any(test, feature = "test-fixtures"))]
#[doc(hidden)]
pub const C_DEFINITIONS_FIXTURE: &str = "#ifndef SHAPES_H
#define SHAPES_H
struct point;
struct point { int x; int y; };
union number { int i; float f; };
enum color { RED, GREEN };
typedef struct point point_t;
typedef int (*compare_fn)(const void *, const void *);
int add(int a, int b);
#endif
int add(int a, int b) {
  return a + b;
}
int *make(void) { return 0; }
static inline const char *label(int x) { return 0; }
int (*pick(void))(int) { return 0; }
struct point *origin(void) { return 0; }
int main(void) { return add(1, 2); }
";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::detect_file_type_with_content;
    use crate::types::FileType;

    fn header(content: &str) -> FileType {
        detect_file_type_with_content(Path::new("x.h"), content)
    }

    #[test]
    fn a_header_holding_cpp_syntax_is_cpp() {
        for src in [
            "class Widget {\n};\n",
            "class EXPORT Widget : public Base {\n};\n",
            "namespace geo {\nint area();\n}\n",
            "namespace {\nint hidden;\n}\n",
            "template <typename T> T id(T x);\n",
            "struct S {\n public:\n  int x;\n};\n",
            "int geo::area() { return 1; }\n",
        ] {
            assert_eq!(header(src), FileType::Code(Lang::Cpp), "{src:?}");
        }
    }

    #[test]
    fn a_header_without_cpp_syntax_stays_c() {
        for src in [
            C_DEFINITIONS_FIXTURE,
            // C++ words in comments, strings and as plain C identifiers.
            "/* class Widget { namespace x { template <T> */\nint f(void);\n",
            "// std::vector<int> and class Foo {\nint g(void);\n",
            "const char *s = \"namespace x { a::b }\";\n",
            "struct list *new, *class;\nint private;\n",
            "extern int count;\n",
            // A portable C header guards `extern "C"` for C++ includers; the
            // rest of it is C, and C identifiers such as `new` must stay C.
            "#ifdef __cplusplus\nextern \"C\" {\n#endif\nint f(void);\nstruct node *new;\n",
            "extern \"C\" {\nint f(void);\n}\n",
            // Each attribute in a C23 attribute list.
            "[[gnu::unused, gnu::cold]] int g(void);\n",
            "[[deprecated, gnu::cold]] int h(void);\n",
        ] {
            assert_eq!(header(src), FileType::Code(Lang::C), "{src:?}");
        }
    }

    #[test]
    fn only_headers_are_judged_by_content() {
        let cpp = "class Widget {\n};\n";
        assert_eq!(
            detect_file_type_with_content(Path::new("x.c"), cpp),
            FileType::Code(Lang::C)
        );
        assert_eq!(
            detect_file_type_with_content(Path::new("x.hpp"), "int f(void);\n"),
            FileType::Code(Lang::Cpp)
        );
        assert_eq!(
            detect_file_type_with_content(Path::new("x.rs"), cpp),
            FileType::Code(Lang::Rust)
        );
    }
}

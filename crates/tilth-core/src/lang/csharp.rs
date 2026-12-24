//! C# language spec.

use tree_sitter::Node;

use crate::lang::definitions::{Definitions, Row, Thing};
use crate::lang::import_rules::{
    compact, module_by_stem, source_by_shape, text, Binding, Import, ImportRules, Reference,
    Statements,
};
use crate::lang::spec::{
    EntryRules, LangSpec, NameRule, OutlineWords, OwnObject, SiblingRules, StdlibRule, StripFamily,
    TestRules,
};
use crate::lang::treesitter::{declared_without_body, extract_definition_name, first_line};

/// The name a call calls, bare or with type arguments (`F<T>()`, a
/// `generic_name`): free, through a member access, or through a
/// null-conditional access (`x?.F()`, whose name sits in a
/// `member_binding_expression`).
const CALLEE_QUERY: &str = concat!(
    "(invocation_expression function: [(identifier) @callee (generic_name (identifier) @callee)])\n",
    "(invocation_expression function: (member_access_expression name: [(identifier) @callee (generic_name (identifier) @callee)]))\n",
    "(invocation_expression function: (conditional_access_expression (member_binding_expression name: [(identifier) @callee (generic_name (identifier) @callee)])))\n",
);

const SIBLING_QUERY: &str = concat!(
    "(member_access_expression expression: (this_expression) name: (identifier) @ref)\n",
    "(invocation_expression function: (member_access_expression expression: (this_expression) name: (identifier) @ref))\n",
);

const DEFINES: Definitions = Definitions::by_kind(&[
    Row::new("method_declaration", Thing::Signature).named(declared_without_body),
    Row::new("method_declaration", Thing::Function),
    Row::new("constructor_declaration", Thing::Constructor),
    Row::new("class_declaration", Thing::Class),
    Row::new("record_declaration", Thing::Struct).named(record_struct),
    Row::new("record_declaration", Thing::Class),
    Row::new("struct_declaration", Thing::Struct),
    Row::new("interface_declaration", Thing::Interface),
    Row::new("enum_declaration", Thing::Enum),
    Row::new("namespace_declaration", Thing::Module),
    Row::new("file_scoped_namespace_declaration", Thing::Module),
    Row::new("property_declaration", Thing::Property),
    Row::new("variable_declaration", Thing::Constant).named(constant),
    Row::new("variable_declaration", Thing::Field).named(field),
    Row::new("variable_declaration", Thing::Variable),
]);

/// The name of a `record struct`. A `record` alone is a class.
fn record_struct(node: Node, lines: &[&str]) -> Option<String> {
    let mut cursor = node.walk();
    let is_struct = node.children(&mut cursor).any(|c| c.kind() == "struct");
    is_struct
        .then(|| extract_definition_name(node, lines))
        .flatten()
}

/// The first name a `const` declares.
fn constant(node: Node, lines: &[&str]) -> Option<String> {
    let declaration = node.parent()?;
    let mut cursor = declaration.walk();
    let is_const = declaration
        .children(&mut cursor)
        .any(|c| c.kind() == "modifier" && first_line(c, lines) == "const");
    is_const
        .then(|| extract_definition_name(node, lines))
        .flatten()
}

/// The first name a field or an event declares. The variables of a function
/// and of a file's own statements are of the same kind.
fn field(node: Node, lines: &[&str]) -> Option<String> {
    matches!(
        node.parent()?.kind(),
        "field_declaration" | "event_field_declaration"
    )
    .then(|| extract_definition_name(node, lines))
    .flatten()
}

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "C#",
    extensions: &["cs"],
    filenames: &[],
    by_content: None,
    grammar: Some(tree_sitter_c_sharp::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    siblings: Some(SiblingRules {
        query: SIBLING_QUERY,
        own: OwnObject::InQuery,
    }),
    stdlib: StdlibRule::None,
    manifests: &[],
    defines: DEFINES,
    entries: EntryRules::COMMON,
    imports: IMPORTS,
    names: NameRule::PLAIN,
    strip_family: Some(StripFamily::JavaKotlinCSharp),
    callee_filter: None,
    is_callee_keyword: |_| false,
    tests: TestRules::BY_DIRECTORY,
    words: OutlineWords::COMMON,
};

const IMPORTS: ImportRules = ImportRules {
    statements: Statements::Tree {
        outlined: &["using_directive"],
        query: "(using_directive) @statement",
        max_depth: None,
        read: read_using,
    },
    is_line,
    is_external: |_| true,
    source_in: source_by_shape,
    resolver: None,
    module_name: module_by_stem,
    package: None,
    reexports: None,
    private_names: None,
};

/// Whether `line` opens a using directive. A `using` statement disposes of a
/// value: it opens with a parenthesis or declares a variable after its type.
fn is_line(line: &str) -> bool {
    let line = line.strip_prefix("global ").unwrap_or(line);
    line.strip_prefix("using ").is_some_and(|rest| {
        let rest = rest.strip_prefix("static ").unwrap_or(rest);
        let name = rest.split(['=', ';']).next().unwrap_or_default().trim();
        !name.contains(['(', ' '])
    })
}

/// `using A.B;`, `using static A.B;` and the alias `using X = A.B;` name the
/// namespace or type `A.B`. The alias binds `X`; the others make every type,
/// or every static member, of `A.B` visible.
fn read_using(node: Node, src: &str, out: &mut Vec<Reference>) {
    let alias = node.child_by_field_name("name");
    let mut cursor = node.walk();
    let target = node
        .named_children(&mut cursor)
        .find(|c| Some(*c) != alias && !c.kind().ends_with("comment"));
    if let Some(target) = target {
        let binding = alias.map_or(Binding::Glob, |alias| Binding::source(text(alias, src)));
        out.push(Import::new(node, target, compact(target, src), vec![binding]).into());
    }
}

#[cfg(test)]
mod tests {
    use crate::lang::import_rules::Binding;
    use crate::test_imports::{assert_binds, sources, whole};
    use crate::types::Lang;

    #[test]
    fn csharp_imports_name_each_module_without_aliases() {
        let csharp = "using System;\nusing Json = Newtonsoft.Json;\nusing static System.Math;\nnamespace N {\n  using Inner.Thing;\n  class A {}\n}\n";
        assert_eq!(
            sources(csharp, Lang::CSharp),
            ["System", "Newtonsoft.Json", "System.Math", "Inner.Thing"]
        );
    }

    #[test]
    fn csharp_using_binds_everything_or_its_alias() {
        let csharp = "using A.B;\nusing static A.C;\nusing D = A.E;\nglobal using F;\n";
        assert_binds(
            csharp,
            Lang::CSharp,
            &[
                ("A.B", vec![Binding::Glob]),
                ("A.C", vec![Binding::Glob]),
                ("A.E", vec![whole("D")]),
                ("F", vec![Binding::Glob]),
            ],
        );
    }
}

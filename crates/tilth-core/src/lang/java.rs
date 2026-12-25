//! Java language spec.

use tree_sitter::Node;

use crate::lang::definitions::{Definitions, Difference, Row, Thing};
use crate::lang::entries::DocMarks;
use crate::lang::import_rules::{
    Binding, Import, ImportRules, Members, Package, Reference, Statements, compact, is_under,
    last_name, module_by_stem, one_package, source_by_shape, text,
};
use crate::lang::spec::{
    Bases, CallForms, EntryRules, LangSpec, NameRule, OutlineWords, OwnObject, SiblingRules,
    StdlibRule, StripFamily, TestRules,
};
use crate::lang::treesitter::{declarators, is_bodiless};
use crate::types::Lang;

const CALLEE_QUERY: &str = concat!(
    "(method_invocation name: (identifier) @callee)\n",
    // `new Till()`, `new books.Till()`, and each with type arguments.
    "(object_creation_expression type: [\n",
    "  (type_identifier) @callee\n",
    "  (scoped_type_identifier (type_identifier) @callee .)\n",
    "  (generic_type [(type_identifier) @callee (scoped_type_identifier (type_identifier) @callee .)])\n",
    "])\n",
);

const SIBLING_QUERY: &str = concat!(
    "(field_access object: (this) field: (identifier) @ref)\n",
    "(method_invocation object: (this) name: (identifier) @ref)\n",
);

const DEFINES: Definitions = Definitions::by_kind(&[
    Row::new("method_declaration", Thing::Signature).when(is_bodiless),
    Row::new("method_declaration", Thing::Function),
    Row::new("constructor_declaration", Thing::Constructor),
    Row::new("compact_constructor_declaration", Thing::Constructor),
    // `String value();` in an annotation.
    Row::new("annotation_type_element_declaration", Thing::Signature),
    Row::new("class_declaration", Thing::Class),
    Row::new("record_declaration", Thing::Class),
    Row::new("annotation_type_declaration", Thing::Interface),
    Row::new("interface_declaration", Thing::Interface),
    Row::new("enum_declaration", Thing::Enum),
    Row::new("constant_declaration", Thing::Constant).binding(declarators, |_, _| true),
    Row::new("field_declaration", Thing::Field).binding(declarators, |_, _| true),
    Row::new("enum_constant", Thing::Field).differs(&[Difference::NestsAsModule]),
]);

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "Java",
    extensions: &["java"],
    filenames: &[],
    by_content: None,
    compile_target: false,
    grammar: Some(tree_sitter_java::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    siblings: Some(SiblingRules {
        query: SIBLING_QUERY,
        own: OwnObject::InQuery,
    }),
    stdlib: StdlibRule::None,
    manifests: &["pom.xml", "build.gradle"],
    defines: DEFINES,
    entries: EntryRules {
        // The members of an enum, after its constants.
        groups: &["enum_body_declarations"],
        doc_marks: DocMarks::BLOCK,
        ..EntryRules::COMMON
    },
    imports: IMPORTS,
    names: NameRule {
        signs: &[],
        letters: &['$'],
        marks: &[],
    },
    line_comment: "//",
    strip_family: Some(StripFamily::JavaKotlinCSharp),
    callee_filter: None,
    calls_into: &[Lang::Kotlin, Lang::Scala],
    call_forms: CallForms {
        own: &["this"],
        members_bare: true,
        bases: Bases::Typed(&["superclass", "super_interfaces"]),
        type_mark: Some("new"),
        ..CallForms::PLAIN
    },
    tests: TestRules::BY_SOURCE_SET,
    words: OutlineWords::COMMON,
};

const IMPORTS: ImportRules = ImportRules {
    statements: Statements::Tree {
        outlined: &["import_declaration"],
        query: "(import_declaration) @statement",
        max_depth: Some(1),
        read: dotted_import,
    },
    is_external: |_| true,
    source_in: source_by_shape,
    resolver: None,
    module_name: module_by_stem,
    around: None,
    package: Some(Package {
        around: |node, src| one_package(node, "package_declaration", src),
        members: Members::Jvm,
        root: None,
        continues: |_, _| false,
        is_before_globs: true,
    }),
    names_type: Some(names_type),
    program_wide: None,
    reexports: None,
    private_names: None,
    prototypes: None,
};

/// A type has a kind of its own where only a type can stand. Before a member,
/// after `@` and in a path an identifier may name one.
fn names_type(node: Node, _: &str) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    match (node.kind(), parent.kind()) {
        ("type_identifier", around) => around != "type_parameter",
        (
            "identifier",
            "annotation" | "field_access" | "marker_annotation" | "method_reference"
            | "scoped_identifier",
        ) => true,
        ("identifier", "method_invocation") => is_under(parent, "object", node),
        _ => false,
    }
}

/// Java and Kotlin: one dotted path per statement, a wildcard kept as `.*`.
/// `static` and an `as` alias are not part of the module. The import binds
/// the path's last name or Kotlin's alias, and a wildcard every name.
pub(crate) fn dotted_import(node: Node, src: &str, out: &mut Vec<Reference>) {
    let mut cursor = node.walk();
    let children: Vec<Node> = node.children(&mut cursor).collect();
    let Some(path) = children.iter().find(|c| {
        matches!(
            c.kind(),
            "scoped_identifier" | "qualified_identifier" | "identifier"
        )
    }) else {
        return;
    };
    let mut source = compact(*path, src);
    let binding = if children
        .iter()
        .any(|c| matches!(c.kind(), "asterisk" | "*"))
    {
        source.push_str(".*");
        Binding::Glob
    } else {
        let alias = children.iter().skip_while(|c| c.kind() != "as").nth(1);
        alias.map_or_else(
            || last_name(&source, "."),
            |alias| Binding::source(text(*alias, src)),
        )
    };
    out.push(Import::new(node, *path, source, vec![binding]).into());
}

#[cfg(test)]
mod tests {
    use crate::lang::import_rules::Binding;
    use crate::test_imports::{assert_binds, sources, whole};
    use crate::types::Lang;

    /// Java's `static` and Kotlin's `as` are not part of the module. Read off
    /// the line, the source was `static a.b.D.e` or `a.b.D as E`.
    #[test]
    fn java_and_kotlin_imports_name_the_module_alone() {
        let java = "import a.b.C;\nimport static a.b.D.e;\nimport a.*;\nclass X {}\n";
        assert_eq!(sources(java, Lang::Java), ["a.b.C", "a.b.D.e", "a.*"]);
        let kotlin = "import a.b.C\nimport a.b.*\nimport a.b.D as E\n";
        assert_eq!(sources(kotlin, Lang::Kotlin), ["a.b.C", "a.b.*", "a.b.D"]);
    }

    #[test]
    fn java_and_kotlin_imports_bind_the_last_name_or_everything() {
        assert_binds(
            "import a.b.C;\nimport static a.b.C.m;\nimport a.b.*;\n",
            Lang::Java,
            &[
                ("a.b.C", vec![whole("C")]),
                ("a.b.C.m", vec![whole("m")]),
                ("a.b.*", vec![Binding::Glob]),
            ],
        );
        assert_binds(
            "import a.b.C\nimport a.b.D as E\nimport a.b.*\n",
            Lang::Kotlin,
            &[
                ("a.b.C", vec![whole("C")]),
                ("a.b.D", vec![whole("E")]),
                ("a.b.*", vec![Binding::Glob]),
            ],
        );
    }
}

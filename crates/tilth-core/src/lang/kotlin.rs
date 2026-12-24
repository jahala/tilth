//! Kotlin language spec.

use tree_sitter::Node;

use crate::lang::definitions::{Definitions, Difference, Row, Thing};
use crate::lang::import_rules::{
    declared_name, module_by_stem, source_by_shape, ImportRules, Members, Package, Statements,
};
use crate::lang::java::dotted_import;
use crate::lang::spec::{
    EntryRules, LangSpec, NameRule, OutlineWords, StdlibRule, StripFamily, TestRules,
};
use crate::lang::treesitter::{declared_without_body, extract_definition_name, first_line};

const CALLEE_QUERY: &str = concat!(
    "(call_expression (identifier) @callee)\n",
    "(call_expression (navigation_expression (identifier) @callee .))\n",
);

const DEFINES: Definitions = Definitions::by_kind(&[
    Row::new("function_declaration", Thing::Signature).named(declared_without_body),
    Row::new("function_declaration", Thing::Function),
    Row::new("class_declaration", Thing::Interface).named(interface),
    Row::new("class_declaration", Thing::Enum).named(enum_class),
    Row::new("class_declaration", Thing::Class),
    Row::new("object_declaration", Thing::Object),
    Row::new("property_declaration", Thing::Property),
    // Each property holds one, and the property defines the name. A syntax
    // error after `val x` can leave the `x` alone at the root.
    Row::new("variable_declaration", Thing::Variable).differs(Difference::ONLY_IN_OUTLINE),
]);

/// The name of an interface, whose kind is a class's too.
fn interface(node: Node, lines: &[&str]) -> Option<String> {
    let mut cursor = node.walk();
    let is_interface = node.children(&mut cursor).any(|c| c.kind() == "interface");
    is_interface
        .then(|| extract_definition_name(node, lines))
        .flatten()
}

/// The name of an `enum class`: a class with a modifier.
fn enum_class(node: Node, lines: &[&str]) -> Option<String> {
    let modifiers = node.child(0).filter(|c| c.kind() == "modifiers")?;
    let mut cursor = modifiers.walk();
    let is_enum = modifiers
        .children(&mut cursor)
        .any(|c| c.kind() == "class_modifier" && first_line(c, lines) == "enum");
    is_enum
        .then(|| extract_definition_name(node, lines))
        .flatten()
}

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "Kotlin",
    extensions: &["kt", "kts"],
    filenames: &[],
    by_content: None,
    grammar: Some(tree_sitter_kotlin_ng::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    siblings: None,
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
    words: OutlineWords {
        function: "fun",
        module: "object",
        ..OutlineWords::COMMON
    },
};

const IMPORTS: ImportRules = ImportRules {
    statements: Statements::Tree {
        outlined: &["import"],
        query: "(import) @statement",
        max_depth: Some(1),
        read: dotted_import,
    },
    is_line: |line| line.starts_with("import "),
    is_external: |_| true,
    source_in: source_by_shape,
    resolver: None,
    module_name: module_by_stem,
    package: Some(Package {
        declared: |root, src| declared_name(root, "package_header", src),
        members: Members::Jvm,
    }),
    reexports: None,
    private_names: None,
};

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
use crate::lang::treesitter::{extract_definition_name, has_child, is_bodiless};

const CALLEE_QUERY: &str = concat!(
    "(call_expression (identifier) @callee)\n",
    "(call_expression (navigation_expression (identifier) @callee .))\n",
);

const DEFINES: Definitions = Definitions::by_kind(&[
    Row::new("function_declaration", Thing::Signature).when(is_bodiless),
    Row::new("function_declaration", Thing::Function),
    Row::new("class_declaration", Thing::Interface).when(|node| has_child(node, "interface")),
    Row::new("class_declaration", Thing::Enum).when(is_enum),
    Row::new("class_declaration", Thing::Class),
    Row::new("object_declaration", Thing::Object),
    // A companion without a name is the class's own.
    Row::new("companion_object", Thing::Object).named(extract_definition_name),
    Row::new("property_declaration", Thing::Property),
    // Each property holds one, and the property defines the name. A syntax
    // error after `val x` can leave the `x` alone at the root.
    Row::new("variable_declaration", Thing::Variable).differs(Difference::ONLY_IN_OUTLINE),
]);

/// Whether class `node` is an `enum class`: a class with a modifier.
fn is_enum(node: Node) -> bool {
    let modifiers = node.child(0).filter(|c| c.kind() == "modifiers");
    modifiers.is_some_and(|modifiers| {
        let mut cursor = modifiers.walk();
        let found = modifiers
            .children(&mut cursor)
            .any(|modifier| has_child(modifier, "enum"));
        found
    })
}

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "Kotlin",
    extensions: &["kt", "kts"],
    filenames: &[],
    by_content: None,
    compile_target: false,
    grammar: Some(tree_sitter_kotlin_ng::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    siblings: None,
    stdlib: StdlibRule::None,
    manifests: &[],
    defines: DEFINES,
    entries: EntryRules {
        bodies: &["function_body", "getter", "setter"],
        ..EntryRules::COMMON
    },
    imports: IMPORTS,
    names: NameRule::PLAIN,
    strip_family: Some(StripFamily::JavaKotlinCSharp),
    callee_filter: None,
    is_callee_keyword: |_| false,
    tests: TestRules::BY_SOURCE_SET,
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

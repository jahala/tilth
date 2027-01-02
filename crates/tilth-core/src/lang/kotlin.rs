//! Kotlin language spec.

use tree_sitter::Node;

use crate::lang::definitions::{Definitions, Difference, Row, Thing};
use crate::lang::entries::DocMarks;
use crate::lang::import_rules::{
    ImportRules, Members, Package, Statements, is_under, module_by_stem, one_package,
};
use crate::lang::java::dotted_import;
use crate::lang::spec::{
    Bases, CallForms, EntryRules, LangSpec, NameRule, OutlineWords, OwnObject, SiblingRules,
    StdlibRule, StripFamily, TestRules,
};
use crate::lang::treesitter::{bound_parts, extract_definition_name, has_child, is_bodiless};
use crate::types::Lang;

const CALLEE_QUERY: &str = concat!(
    "(call_expression (identifier) @callee)\n",
    "(call_expression (navigation_expression (identifier) @callee .))\n",
);

const SIBLING_QUERY: &str = "(navigation_expression (this_expression) (identifier) @ref)\n";

const DEFINES: Definitions = Definitions::by_kind(&[
    Row::new("function_declaration", Thing::Signature).when(is_bodiless),
    Row::new("function_declaration", Thing::Function),
    Row::new("secondary_constructor", Thing::Function).named(|_, _| Some("constructor".to_owned())),
    Row::new("class_declaration", Thing::Interface).when(|node| has_child(node, "interface")),
    Row::new("class_declaration", Thing::Enum).when(is_enum),
    Row::new("class_declaration", Thing::Class),
    Row::new("type_alias", Thing::Type).named_at(|node, _| node.child_by_field_name("type")),
    Row::new("object_declaration", Thing::Object),
    // A companion without a name is the class's own.
    Row::new("companion_object", Thing::Object).named(extract_definition_name),
    Row::new("property_declaration", Thing::Property).binding(declared, |part, name| {
        part.kind() == "identifier" && name != "_"
    }),
    Row::new("enum_entry", Thing::Field)
        .named_at(|entry, _| {
            let mut children = entry.walk();
            entry
                .children(&mut children)
                .find(|child| child.kind() == "identifier")
        })
        .differs(&[Difference::NestsAsModule]),
    // Each property holds one, and the property defines the name. A syntax
    // error after `val x` can leave the `x` alone at the root.
    Row::new("variable_declaration", Thing::Variable).differs(Difference::ONLY_IN_OUTLINE),
]);

/// What a property declares: a name, or the names a `val (left, right)` takes
/// its value apart into.
fn declared(property: Node) -> Vec<Node> {
    let mut cursor = property.walk();
    property
        .named_children(&mut cursor)
        .filter_map(|child| match child.kind() {
            "variable_declaration" => {
                let mut parts = bound_parts(child).into_iter();
                parts.find(|part| part.kind() == "identifier")
            }
            "multi_variable_declaration" => Some(child),
            _ => None,
        })
        .collect()
}

/// Whether class `node` is an `enum class`: a class with a modifier.
fn is_enum(node: Node) -> bool {
    let modifiers = node.child(0).filter(|c| c.kind() == "modifiers");
    modifiers.is_some_and(|modifiers| {
        let mut cursor = modifiers.walk();
        modifiers
            .children(&mut cursor)
            .any(|modifier| has_child(modifier, "enum"))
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
    siblings: Some(SiblingRules {
        query: SIBLING_QUERY,
        own: OwnObject::InQuery,
    }),
    stdlib: StdlibRule::None,
    manifests: &[],
    defines: DEFINES,
    entries: EntryRules {
        // The members of a companion are the class's own.
        groups: &["companion_object", "class_body"],
        bodies: &[
            "function_body",
            "getter",
            "setter",
            "constructor_delegation_call",
            "block",
        ],
        doc_marks: DocMarks::BLOCK,
        ..EntryRules::COMMON
    },
    imports: IMPORTS,
    names: NameRule::PLAIN,
    line_comment: "//",
    strip_family: Some(StripFamily::JavaKotlinCSharp),
    callee_filter: None,
    calls_into: &[Lang::Java, Lang::Scala],
    call_forms: CallForms {
        own: &["this"],
        members_bare: true,
        extended_type: Some(extended_type),
        bases: Bases::Typed(&["delegation_specifiers"]),
        ..CallForms::PLAIN
    },
    tests: TestRules::BY_SOURCE_SET,
    words: OutlineWords {
        function: "fun",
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
    is_external: |_| true,
    resolver: None,
    module_name: module_by_stem,
    around: None,
    opens: &["package"],
    package: Some(Package {
        around: |node, src| one_package(node, "package_header", src),
        members: Members::Jvm,
        root: None,
        continues: is_in_two_source_sets,
        is_before_globs: true,
    }),
    names_type: Some(names_type),
    program_wide: None,
    reexports: None,
    private_names: None,
    unexported: None,
    prototypes: None,
};

/// Whether `definition` is an `expect` one, or the `actual` one it stands for.
fn is_in_two_source_sets(definition: Node, _: &str) -> bool {
    let mut cursor = definition.walk();
    let modifiers = definition
        .named_children(&mut cursor)
        .find(|child| child.kind() == "modifiers");
    modifiers.is_some_and(|modifiers| {
        let mut cursor = modifiers.walk();
        let mut kinds = modifiers.named_children(&mut cursor);
        kinds.any(|modifier| modifier.kind() == "platform_modifier")
    })
}

/// `Path` of `fun Path.open()`.
fn extended_type<'t>(definition: Node, text: &'t str) -> Option<&'t str> {
    let name = definition.child_by_field_name("name")?;
    let dot = name.prev_sibling().filter(|dot| dot.kind() == ".")?;
    let receiver = dot.prev_sibling()?;
    text[receiver.byte_range()].split(['<', '?']).next()
}

/// The grammar has one kind of name, and an `object` is a value too, so every
/// name that declares nothing may be a type's.
fn names_type(node: Node, _: &str) -> bool {
    let Some(parent) = node.parent().filter(|_| node.kind() == "identifier") else {
        return false;
    };
    match parent.kind() {
        "catch_block"
        | "class_parameter"
        | "enum_entry"
        | "import"
        | "label"
        | "parameter"
        | "qualified_identifier"
        | "setter"
        | "super_expression"
        | "this_expression"
        | "type_parameter"
        | "variable_declaration" => false,
        "type_alias" => !is_under(parent, "type", node),
        // `f(name = 1)`
        "value_argument" => node.next_sibling().is_none_or(|next| next.kind() != "="),
        _ => !is_under(parent, "name", node),
    }
}

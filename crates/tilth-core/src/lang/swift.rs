//! Swift language spec.

use tree_sitter::Node;

use crate::lang::definitions::{Definitions, Row, Thing};
use crate::lang::entries::DocMarks;
use crate::lang::import_rules::{
    Binding, Import, ImportRules, Members, Package, Reference, Statements, compact, last_name,
    module_by_stem, source_by_shape,
};
use crate::lang::spec::{
    Bases, CallForms, EntryRules, LangSpec, NameRule, OutlineWords, OwnObject, SiblingRules,
    StdlibRule, TestRules,
};
use crate::lang::treesitter::{is_bodiless, name_fields};
use crate::types::Lang;

/// Every name; `callee_is_call` keeps the ones a call calls.
const CALLEE_QUERY: &str = "(simple_identifier) @callee\n";

/// Keep a name that ends the expression a call applies its arguments to.
/// The grammar ranks a call below every binary and prefix operator, so
/// `tally(1) + book.settle()` parses as `(tally(1) + book.settle)()` and
/// `!ready()` as `(!ready)()`; the called name is then the last token of
/// the operator expression, at any depth, rather than a direct child of the
/// call. Walking up from the name while it closes each enclosing node finds
/// that shape and the plain ones alike: `f()`, `book.f()`, `Ledger.f()`,
/// `self.f()` and the implicit member `.f()`. A name followed by anything
/// before the call's suffix (`book` in `book.f()`) is not the callee.
fn callee_is_call(node: &Node, _content: &[u8]) -> bool {
    let mut tail = *node;
    while let Some(parent) = tail.parent() {
        if parent.kind() == "call_expression" {
            return tail
                .next_sibling()
                .is_some_and(|suffix| suffix.kind() == "call_suffix");
        }
        if tail.next_sibling().is_some() {
            return false;
        }
        tail = parent;
    }
    false
}

const SIBLING_QUERY: &str = "(navigation_expression target: (self_expression) suffix: (navigation_suffix suffix: (simple_identifier) @ref))\n";

const DEFINES: Definitions = Definitions::by_kind(&[
    Row::new("function_declaration", Thing::Function),
    Row::new("protocol_function_declaration", Thing::Signature),
    Row::new("init_declaration", Thing::Signature).when(is_bodiless),
    Row::new("init_declaration", Thing::Function),
    Row::new("deinit_declaration", Thing::Function).named(|_, _| Some("deinit".to_owned())),
    Row::new("class_declaration", Thing::Struct).when(|node| is_declared_as(node, "struct")),
    Row::new("class_declaration", Thing::Enum).when(|node| is_declared_as(node, "enum")),
    Row::new("class_declaration", Thing::Actor).when(|node| is_declared_as(node, "actor")),
    Row::new("class_declaration", Thing::Extension).when(|node| is_declared_as(node, "extension")),
    Row::new("class_declaration", Thing::Class),
    Row::new("protocol_declaration", Thing::Protocol),
    Row::new("typealias_declaration", Thing::Type),
    Row::new("associatedtype_declaration", Thing::Type),
    // One declares what `shelf[at]` does, and has no name but its keyword.
    Row::new("subscript_declaration", Thing::Signature)
        .when(in_protocol)
        .named(|_, _| Some("subscript".to_owned())),
    Row::new("subscript_declaration", Thing::Function).named(|_, _| Some("subscript".to_owned())),
    // `case cash, card(number: Int)`.
    Row::new("enum_entry", Thing::Field).binding(name_fields, is_name),
    Row::new("property_declaration", Thing::Property).binding(name_fields, is_name),
    Row::new("protocol_property_declaration", Thing::Property),
]);

/// Whether a target is a name. The grammar puts the type a `subscript` or a
/// case gives in a `name` field too.
fn is_name(part: Node, _: &str) -> bool {
    part.kind() == "simple_identifier"
}

/// Whether member `node` is one a protocol asks for.
fn in_protocol(node: Node) -> bool {
    node.parent()
        .is_some_and(|body| body.kind() == "protocol_body")
}

/// Whether `node` is declared with `keyword`. The grammar gives a class, a
/// struct, an enum, an actor and an extension one node kind.
fn is_declared_as(node: Node, keyword: &str) -> bool {
    node.child_by_field_name("declaration_kind")
        .is_some_and(|kind| kind.kind() == keyword)
}

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "Swift",
    extensions: &["swift"],
    filenames: &[],
    by_content: None,
    compile_target: false,
    grammar: Some(tree_sitter_swift::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    siblings: Some(SiblingRules {
        query: SIBLING_QUERY,
        own: OwnObject::InQuery,
    }),
    stdlib: StdlibRule::None,
    manifests: &[],
    defines: DEFINES,
    entries: EntryRules {
        bodies: &[
            "computed_property",
            "willset_didset_block",
            "protocol_property_requirements",
        ],
        doc_marks: DocMarks::BLOCK_OR_LINE,
        ..EntryRules::COMMON
    },
    imports: IMPORTS,
    names: NameRule::PLAIN,
    line_comment: "//",
    strip_family: None,
    callee_filter: Some(callee_is_call),
    calls_into: &[Lang::C],
    call_forms: CallForms {
        own: &["self", "Self"],
        members_bare: true,
        bases: Bases::Typed(&["inheritance_specifier"]),
        ..CallForms::PLAIN
    },
    tests: TestRules::BY_TARGET,
    words: OutlineWords::COMMON,
};

const IMPORTS: ImportRules = ImportRules {
    statements: Statements::Tree {
        outlined: &["import_declaration"],
        query: "(import_declaration) @statement",
        max_depth: None,
        read: read_import,
    },
    is_external: |_| true,
    source_in: source_by_shape,
    resolver: None,
    module_name: module_by_stem,
    // A module's files share its names, and only the build says which they are.
    around: None,
    package: Some(Package {
        around: |_, _| vec![String::new()],
        members: Members::Program,
        root: None,
        continues: |_, _| false,
        is_before_globs: false,
    }),
    names_type: Some(names_type),
    program_wide: None,
    reexports: None,
    private_names: None,
    prototypes: None,
};

/// A type has a kind of its own where only a type can stand, and a
/// declaration's own name has it too. A name that is called, or stands before
/// a member or in brackets (`[T]()`), may be a type's.
fn names_type(node: Node, src: &str) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    match node.kind() {
        "type_identifier" => matches!(
            parent.kind(),
            "bracket_qualified_type"
                | "key_path_expression"
                | "suppressed_constraint"
                | "user_type"
        ),
        "simple_identifier" => {
            matches!(
                parent.kind(),
                "array_literal"
                    | "dictionary_literal"
                    | "navigation_expression"
                    | "navigation_suffix"
            ) || callee_is_call(&node, src.as_bytes())
        }
        _ => false,
    }
}

/// `import A` binds the module and every public name in it;
/// `import struct A.B` binds `B` alone.
fn read_import(node: Node, src: &str, out: &mut Vec<Reference>) {
    let mut cursor = node.walk();
    let Some(path) = node
        .named_children(&mut cursor)
        .find(|c| c.kind() == "identifier")
    else {
        return;
    };
    let source = compact(path, src);
    let mut cursor = node.walk();
    let one_symbol = node
        .children(&mut cursor)
        .any(|c| !c.is_named() && c.kind() != "import");
    let bindings = if one_symbol {
        vec![last_name(&source, ".")]
    } else {
        let module = source.split('.').next().unwrap_or_default();
        vec![Binding::source(module), Binding::Glob]
    };
    out.push(Import::new(node, path, source, bindings).into());
}

#[cfg(test)]
mod tests {
    use crate::lang::import_rules::Binding;
    use crate::test_imports::{assert_binds, sources, whole};
    use crate::types::Lang;

    #[test]
    fn swift_imports_name_each_module_without_attributes() {
        let swift =
            "import Foundation\nimport struct Foo.Bar\n@testable import MyApp\nclass A {}\n";
        assert_eq!(
            sources(swift, Lang::Swift),
            ["Foundation", "Foo.Bar", "MyApp"]
        );
    }

    #[test]
    fn swift_import_binds_its_module_and_everything_in_it() {
        let swift = "import Foo\nimport struct Bar.Baz\n@testable import Qux\n";
        assert_binds(
            swift,
            Lang::Swift,
            &[
                ("Foo", vec![whole("Foo"), Binding::Glob]),
                ("Bar.Baz", vec![whole("Baz")]),
                ("Qux", vec![whole("Qux"), Binding::Glob]),
            ],
        );
    }
}

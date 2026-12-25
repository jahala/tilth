//! C# language spec.

use tree_sitter::Node;

use crate::lang::definitions::{Definitions, Row, Thing};
use crate::lang::entries::DocMarks;
use crate::lang::import_rules::{
    Binding, Import, ImportRules, Members, Package, Reference, Statements, ancestors, compact,
    is_under, module_by_stem, source_by_shape, text,
};
use crate::lang::spec::{
    Bases, CallForms, EntryRules, LangSpec, NameRule, OutlineWords, OwnObject, SiblingRules,
    StdlibRule, StripFamily, TestRules,
};
use crate::lang::treesitter::{extract_definition_name, has_child, is_bodiless, one_line};

/// The name a call calls, bare or with type arguments (`F<T>()`, a
/// `generic_name`): free, through a member access, or through a
/// null-conditional access (`x?.F()`, whose name sits in a
/// `member_binding_expression`).
const CALLEE_QUERY: &str = concat!(
    "(invocation_expression function: [(identifier) @callee (generic_name (identifier) @callee)])\n",
    "(invocation_expression function: (member_access_expression name: [(identifier) @callee (generic_name (identifier) @callee)]))\n",
    "(invocation_expression function: (conditional_access_expression (member_binding_expression name: [(identifier) @callee (generic_name (identifier) @callee)])))\n",
    // `new Till()`, `new Books.Till()`, and each with type arguments.
    "(object_creation_expression type: [\n",
    "  (identifier) @callee\n",
    "  (generic_name (identifier) @callee)\n",
    "  (qualified_name name: [(identifier) @callee (generic_name (identifier) @callee)])\n",
    "])\n",
);

const SIBLING_QUERY: &str = concat!(
    "(member_access_expression expression: \"this\" name: (identifier) @ref)\n",
    "(invocation_expression function: (member_access_expression expression: \"this\" name: (identifier) @ref))\n",
);

const DEFINES: Definitions = Definitions::by_kind(&[
    Row::new("method_declaration", Thing::Signature).when(is_bodiless),
    Row::new("method_declaration", Thing::Function),
    Row::new("constructor_declaration", Thing::Constructor),
    Row::new("destructor_declaration", Thing::Function)
        .named(|node, lines| Some(format!("~{}", extract_definition_name(node, lines)?))),
    Row::new("operator_declaration", Thing::Function).named(operator),
    Row::new("conversion_operator_declaration", Thing::Function).named(operator),
    Row::new("delegate_declaration", Thing::Type),
    // `public int this[int at]`.
    Row::new("indexer_declaration", Thing::Property).named(|_, _| Some("this".to_owned())),
    Row::new("class_declaration", Thing::Class),
    Row::new("record_declaration", Thing::Struct).when(|node| has_child(node, "struct")),
    Row::new("record_declaration", Thing::Class),
    Row::new("struct_declaration", Thing::Struct),
    Row::new("interface_declaration", Thing::Interface),
    Row::new("enum_declaration", Thing::Enum),
    Row::new("namespace_declaration", Thing::Module),
    Row::new("file_scoped_namespace_declaration", Thing::Module),
    Row::new("property_declaration", Thing::Property),
    variable(Thing::Constant).when(is_constant),
    variable(Thing::Field).when(is_field),
    variable(Thing::Variable),
    Row::new("enum_member_declaration", Thing::Field),
]);

const fn variable(thing: Thing) -> Row {
    Row::new("variable_declaration", thing).binding(declared, |part, _| part.kind() == "identifier")
}

/// What each declarator of a variable declares: a name, or the pattern of
/// `var (left, right) = pair;`.
fn declared(declaration: Node) -> Vec<Node> {
    let mut cursor = declaration.walk();
    declaration
        .named_children(&mut cursor)
        .filter(|child| child.kind() == "variable_declarator")
        .filter_map(|declarator| {
            let name = declarator.child_by_field_name("name");
            name.or_else(|| declarator.named_child(0))
        })
        .collect()
}

/// The name of an operator, from its keyword to its parameters: `operator +`,
/// `operator int`.
fn operator(node: Node, lines: &[&str]) -> Option<String> {
    let mut cursor = node.walk();
    let keyword = node
        .children(&mut cursor)
        .find(|c| c.kind() == "operator")?;
    let end = node.child_by_field_name("parameters")?.start_position();
    Some(one_line(node, keyword.start_position(), end, lines))
}

/// Whether variable `node` is a `const`.
fn is_constant(node: Node) -> bool {
    node.parent().is_some_and(|declaration| {
        let mut cursor = declaration.walk();
        declaration
            .children(&mut cursor)
            .any(|c| c.kind() == "modifier" && has_child(c, "const"))
    })
}

/// Whether variable `node` is a field or an event. A variable of a function
/// and one of a file's own statements are of the same kind.
fn is_field(node: Node) -> bool {
    node.parent().is_some_and(|declaration| {
        matches!(
            declaration.kind(),
            "field_declaration" | "event_field_declaration"
        )
    })
}

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "C#",
    extensions: &["cs"],
    filenames: &[],
    by_content: None,
    compile_target: false,
    grammar: Some(tree_sitter_c_sharp::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    siblings: Some(SiblingRules {
        query: SIBLING_QUERY,
        own: OwnObject::InQuery,
    }),
    stdlib: StdlibRule::None,
    manifests: &[],
    defines: DEFINES,
    entries: EntryRules {
        bodies: &["accessor_list", "arrow_expression_clause"],
        doc_marks: DocMarks::BLOCK_OR_LINE,
        ..EntryRules::COMMON
    },
    imports: IMPORTS,
    names: NameRule::PLAIN,
    line_comment: "//",
    strip_family: Some(StripFamily::JavaKotlinCSharp),
    callee_filter: None,
    calls_into: &[],
    call_forms: CallForms {
        own: &["this"],
        members_bare: true,
        extended_type: Some(extended_type),
        bases: Bases::Typed(&["base_list"]),
        type_mark: Some("new"),
        ..CallForms::PLAIN
    },
    tests: TestRules::BY_TARGET,
    words: OutlineWords::COMMON,
};

const IMPORTS: ImportRules = ImportRules {
    statements: Statements::Tree {
        outlined: &["using_directive"],
        query: "(using_directive) @statement",
        max_depth: None,
        read: read_using,
    },
    is_external: |_| true,
    source_in: source_by_shape,
    resolver: None,
    module_name: module_by_stem,
    around: None,
    package: Some(Package {
        around: namespaces,
        members: Members::Namespace,
        root: Some("global::"),
        continues: is_partial,
        is_before_globs: true,
    }),
    names_type: Some(names_type),
    program_wide: Some("global"),
    reexports: None,
    private_names: None,
    prototypes: None,
};

/// The namespaces around `node`, each of which gives it its names:
/// `namespace A.B` those of `A.B`, of `A` and of no namespace. One without a
/// body is around the whole file.
fn namespaces(node: Node, src: &str) -> Vec<String> {
    let mut names: Vec<String> = ancestors(node)
        .filter_map(|around| match around.kind() {
            "namespace_declaration" => around.child_by_field_name("name"),
            "compilation_unit" => {
                let mut cursor = around.walk();
                let mut children = around.named_children(&mut cursor);
                children
                    .find(|child| child.kind() == "file_scoped_namespace_declaration")?
                    .child_by_field_name("name")
            }
            _ => None,
        })
        .map(|name| compact(name, src))
        .collect();
    names.reverse();
    let whole = names.join(".");
    let mut around: Vec<String> = whole
        .match_indices('.')
        .map(|(end, _)| whole[..end].into())
        .collect();
    around.push(whole);
    around.reverse();
    if !around[0].is_empty() {
        around.push(String::new());
    }
    around
}

fn is_partial(definition: Node, src: &str) -> bool {
    let mut cursor = definition.walk();
    let mut children = definition.named_children(&mut cursor);
    children.any(|child| child.kind() == "modifier" && text(child, src) == "partial")
}

/// The grammar has one kind of name, so its place says what it names. Before
/// a member, one name may be a type's and a property's at once.
fn names_type(node: Node, src: &str) -> bool {
    let Some(parent) = node.parent().filter(|_| node.kind() == "identifier") else {
        return false;
    };
    let is_function = |callee: Node| {
        let call = callee.parent();
        call.is_some_and(|call| {
            call.kind() == "invocation_expression" && is_under(call, "function", callee)
        })
    };
    match parent.kind() {
        "alias_qualified_name"
        | "attribute"
        | "base_list"
        | "constant_pattern"
        | "explicit_interface_specifier"
        | "member_access_expression"
        | "qualified_name"
        | "type_argument_list" => true,
        "as_expression" => is_under(parent, "right", node),
        // `F<T>()` calls `F`.
        "generic_name" => !is_function(parent),
        "argument" => names_operand_of_nameof(parent, src),
        _ => ["type", "returns"]
            .iter()
            .any(|field| is_under(parent, field, node)),
    }
}

/// Whether `argument` is that of a `nameof(...)`, which takes a type's name
/// where a call takes a value.
fn names_operand_of_nameof(argument: Node, src: &str) -> bool {
    let call = argument.parent().and_then(|arguments| arguments.parent());
    let function = call.and_then(|call| call.child_by_field_name("function"));
    function.is_some_and(|function| text(function, src) == "nameof")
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

/// `Path` of `static void Open(this Path path)`.
fn extended_type<'t>(definition: Node, text: &'t str) -> Option<&'t str> {
    let parameters = definition.child_by_field_name("parameters")?;
    let first = parameters.named_child(0)?;
    if !text[first.byte_range()].starts_with("this ") {
        return None;
    }
    let extended = first.child_by_field_name("type")?;
    text[extended.byte_range()].split(['<', '?']).next()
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

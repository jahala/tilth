//! Java language spec.

use tree_sitter::Node;

use crate::lang::import_rules::{
    compact, declared_name, last_name, text, Binding, Import, ImportRules, Reference, Statements,
};
use crate::lang::spec::{
    LangSpec, NameRule, StdlibRule, StripFamily, DEFAULT_DEFS, DEFAULT_DEF_KINDS,
};

const CALLEE_QUERY: &str = "(method_invocation name: (identifier) @callee)\n";

const SIBLING_QUERY: &str = concat!(
    "(field_access object: (this) field: (identifier) @ref)\n",
    "(method_invocation object: (this) name: (identifier) @ref)\n",
);

/// Java declarations: a field of a class, enum or record (`int a, b;`
/// declares two), and a constant of an interface.
const JAVA_DECLARATION_KINDS: &[&str] = &["field_declaration", "constant_declaration"];

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "Java",
    extensions: &["java"],
    filenames: &[],
    grammar: Some(tree_sitter_java::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    sibling_query: Some(SIBLING_QUERY),
    stdlib: StdlibRule::None,
    manifests: &["pom.xml", "build.gradle"],
    definition_kinds: DEFAULT_DEF_KINDS,
    declaration_kinds: JAVA_DECLARATION_KINDS,
    imports: IMPORTS,
    names: NameRule {
        letters: &['$'],
        marks: &[],
    },
    strip_family: Some(StripFamily::JavaKotlinCSharp),
    extract_receiver: None,
    callee_filter: None,
    test_site: None,
    definitions: DEFAULT_DEFS,
};

const IMPORTS: ImportRules = ImportRules {
    statements: Statements::Tree {
        query: "(import_declaration) @statement",
        max_depth: Some(1),
        read: dotted_import,
    },
    is_line: |line| line.starts_with("import "),
    is_external: |_| true,
    package: Some(|root, src| declared_name(root, "package_declaration", src)),
};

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

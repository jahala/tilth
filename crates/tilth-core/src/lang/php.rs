//! PHP language spec.

use tree_sitter::Node;

use crate::lang::definitions::{Definitions, Row, Thing};
use crate::lang::import_rules::{
    compact, join_path, last_name, module_by_stem, source_by_shape, text, Binding, Import,
    ImportRules, Reference, Statements,
};
use crate::lang::spec::{EntryRules, LangSpec, NameRule, OutlineWords, StdlibRule, TestRules};
use crate::lang::treesitter::is_bodiless;

const CALLEE_QUERY: &str = concat!(
    "(function_call_expression function: (name) @callee)\n",
    "(function_call_expression function: (qualified_name) @callee)\n",
    "(function_call_expression function: (relative_name) @callee)\n",
    "(member_call_expression name: (name) @callee)\n",
    "(nullsafe_member_call_expression name: (name) @callee)\n",
    "(scoped_call_expression name: (name) @callee)\n",
);

const DEFINES: Definitions = Definitions::by_kind(&[
    Row::new("function_definition", Thing::Function),
    Row::new("method_declaration", Thing::Signature).when(is_bodiless),
    Row::new("method_declaration", Thing::Function),
    Row::new("class_declaration", Thing::Class),
    Row::new("interface_declaration", Thing::Interface),
    Row::new("trait_declaration", Thing::Trait),
    Row::new("enum_declaration", Thing::Enum),
    Row::new("namespace_definition", Thing::Module),
    Row::new("const_declaration", Thing::Constant),
    Row::new("property_declaration", Thing::Property),
]);

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "PHP",
    // `.phpt` is a test of PHP's own runner, its script between two tags.
    extensions: &["php", "phtml", "phpt"],
    filenames: &[],
    by_content: None,
    compile_target: false,
    grammar: Some(tree_sitter_php::LANGUAGE_PHP),
    callee_query: Some(CALLEE_QUERY),
    siblings: None,
    stdlib: StdlibRule::None,
    manifests: &["composer.json"],
    defines: DEFINES,
    entries: EntryRules {
        bodies: &["property_hook_list"],
        ..EntryRules::COMMON
    },
    imports: IMPORTS,
    names: NameRule::PLAIN,
    strip_family: None,
    callee_filter: None,
    is_callee_keyword: |_| false,
    tests: TestRules {
        file_name: |_, extension| (extension == "phpt").then_some("*.phpt"),
        ..TestRules::BY_DIRECTORY
    },
    words: OutlineWords::COMMON,
};

const IMPORTS: ImportRules = ImportRules {
    statements: Statements::Tree {
        // The `use` of a trait in a class names no module.
        outlined: &["namespace_use_declaration", "use_declaration"],
        query: "(namespace_use_declaration) @statement",
        max_depth: None,
        read: read_use,
    },
    // A closure's `use ($x)` takes variables.
    is_line: |line| {
        line.strip_prefix("use ")
            .is_some_and(|rest| !rest.starts_with('('))
    },
    is_external: |_| true,
    source_in: source_by_shape,
    resolver: None,
    module_name: module_by_stem,
    package: None,
    reexports: None,
    private_names: None,
};

/// `use A\B;`, `use A\B as C, D\E;` and the group `use A\{B, C as D};`, one
/// module per clause, its alias left out. A group's members sit under its
/// prefix. `use function` and `use const` import a function or a constant by
/// its qualified name, which is read the same way. A clause binds its alias
/// or the name's last segment.
fn read_use(node: Node, src: &str, out: &mut Vec<Reference>) {
    fn clause_name(clause: Node) -> Option<Node> {
        let mut cursor = clause.walk();
        let found = clause
            .named_children(&mut cursor)
            .find(|c| matches!(c.kind(), "qualified_name" | "name"));
        // `use A\B as C`: the alias is a `name` too, after the module.
        found.filter(|n| clause.child_by_field_name("alias") != Some(*n))
    }

    let prefix = {
        let mut cursor = node.walk();
        let found = node
            .named_children(&mut cursor)
            .find(|c| c.kind() == "namespace_name");
        found.map(|p| compact(p, src))
    };
    // A group's clauses sit in its body; plain clauses on the statement.
    let holder = node.child_by_field_name("body").unwrap_or(node);
    let mut cursor = holder.walk();
    let clauses: Vec<Node> = holder.named_children(&mut cursor).collect();
    for clause in clauses {
        if clause.kind() != "namespace_use_clause" {
            continue;
        }
        let Some(name) = clause_name(clause) else {
            continue;
        };
        let name = compact(name, src);
        let name = name.trim_start_matches('\\');
        let source = prefix.as_deref().map_or_else(
            || name.to_string(),
            |prefix| join_path(prefix.trim_start_matches('\\'), name, "\\"),
        );
        let binding = clause.child_by_field_name("alias").map_or_else(
            || last_name(&source, "\\"),
            |alias| Binding::source(text(alias, src)),
        );
        out.push(Import::new(node, clause, source, vec![binding]).into());
    }
}

#[cfg(test)]
mod tests {
    use crate::test_imports::{assert_binds, sources, whole};
    use crate::types::Lang;

    /// A group names each member under its prefix, and no alias is part of a
    /// source. Read off the line, the group was `App\Models\` and the alias
    /// stayed on.
    #[test]
    fn php_imports_name_each_module_without_aliases() {
        let php = "<?php\nuse App\\Models\\{User, Post as P};\nuse Foo\\Bar as Baz, Qux;\nuse function Foo\\helper;\n$s = 'use Not\\Real;';\nclass A {}\n";
        assert_eq!(
            sources(php, Lang::Php),
            [
                "App\\Models\\User",
                "App\\Models\\Post",
                "Foo\\Bar",
                "Qux",
                "Foo\\helper"
            ]
        );
    }

    #[test]
    fn php_use_binds_its_last_name_or_alias() {
        let php =
            "<?php\nuse A\\B;\nuse A\\C as D, E\\F;\nuse G\\{H, I as J};\nuse function K\\f;\n";
        assert_binds(
            php,
            Lang::Php,
            &[
                ("A\\B", vec![whole("B")]),
                ("A\\C", vec![whole("D")]),
                ("E\\F", vec![whole("F")]),
                ("G\\H", vec![whole("H")]),
                ("G\\I", vec![whole("J")]),
                ("K\\f", vec![whole("f")]),
            ],
        );
    }
}

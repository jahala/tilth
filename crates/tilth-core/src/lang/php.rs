//! PHP language spec.

use std::path::Path;

use tree_sitter::Node;

use crate::lang::definitions::{Definitions, Row, Thing};
use crate::lang::entries::DocMarks;
use crate::lang::import_rules::{
    Binding, Import, ImportRules, Members, Package, Reference, Resolver, Statements, Target,
    ancestors, compact, is_under, join_path, last_name, module_by_stem, source_by_shape, text,
};
use crate::lang::spec::{
    Bases, CallForms, EntryRules, LangSpec, NameRule, OutlineWords, OwnObject, SiblingRules,
    StdlibRule, TestRules,
};
use crate::lang::treesitter::{declared_name, is_bodiless};
use crate::manifests::Manifests;
use crate::parser::{self, plain_text};

const CALLEE_QUERY: &str = concat!(
    "(function_call_expression function: [\n",
    "  (name) @callee (qualified_name (name) @callee) (relative_name (name) @callee)\n",
    "])\n",
    "(object_creation_expression [\n",
    "  (name) @callee (qualified_name (name) @callee) (relative_name (name) @callee)\n",
    "])\n",
    "(member_call_expression name: (name) @callee)\n",
    "(nullsafe_member_call_expression name: (name) @callee)\n",
    "(scoped_call_expression name: (name) @callee)\n",
);

const SIBLING_QUERY: &str = concat!(
    "(member_access_expression object: (variable_name (name) @obj) name: (name) @ref)\n",
    "(member_call_expression object: (variable_name (name) @obj) name: (name) @ref)\n",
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
    Row::new("const_declaration", Thing::Constant).binding(elements, |_, _| true),
    Row::new("property_declaration", Thing::Property).binding(elements, |_, _| true),
    Row::new("enum_case", Thing::Field),
]);

/// The name in each element of `const LEFT = 1, RIGHT = 2;` or of
/// `private $coins, $notes;`.
fn elements(declaration: Node) -> Vec<Node> {
    let mut cursor = declaration.walk();
    declaration
        .named_children(&mut cursor)
        .filter(|child| matches!(child.kind(), "const_element" | "property_element"))
        .filter_map(|element| element.named_child(0))
        .map(declared_name)
        .collect()
}

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "PHP",
    // `.phpt` is a test of PHP's own runner, its script between two tags.
    extensions: &["php", "phtml", "phpt"],
    filenames: &[],
    by_content: None,
    compile_target: false,
    grammar: Some(tree_sitter_php::LANGUAGE_PHP),
    callee_query: Some(CALLEE_QUERY),
    siblings: Some(SiblingRules {
        query: SIBLING_QUERY,
        own: OwnObject::Named("this"),
    }),
    stdlib: StdlibRule::None,
    manifests: &["composer.json"],
    defines: DEFINES,
    entries: EntryRules {
        bodies: &["property_hook_list"],
        doc_marks: DocMarks::BLOCK,
        ..EntryRules::COMMON
    },
    imports: IMPORTS,
    names: NameRule::PLAIN,
    // `#` opens one too, and an attribute: `#[Route]`.
    line_comment: "//",
    strip_family: None,
    callee_filter: None,
    calls_into: &[],
    call_forms: CallForms {
        own: &["$this", "self", "static"],
        bases: Bases::Typed(&["base_clause", "class_interface_clause"]),
        type_mark: Some("new"),
        ..CallForms::PLAIN
    },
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
        query: "[(namespace_use_declaration)
                 (include_expression) (include_once_expression)
                 (require_expression) (require_once_expression)] @statement",
        max_depth: None,
        read: |node, src, out| match node.kind() {
            "namespace_use_declaration" => read_use(node, src, out),
            _ => read_include(node, src, out),
        },
    },
    is_external: |source| !source.starts_with('.'),
    source_in: |statement| {
        if opens_include(statement) {
            included_path(statement).unwrap_or_default()
        } else {
            source_by_shape(statement)
        }
    },
    resolver: Some(Resolver {
        target: included_file,
        // An autoloader finds most classes, and no statement names their file.
        reached_by_import: |_, _| false,
        outside: None,
    }),
    module_name: module_by_stem,
    around: None,
    package: Some(Package {
        around: |node, src| vec![namespace(node, src)],
        members: Members::Namespace,
        root: Some("\\"),
        continues: |_, _| false,
        is_before_globs: false,
    }),
    names_type: Some(names_type),
    program_wide: None,
    reexports: None,
    private_names: None,
    prototypes: None,
};

/// The namespace `node` is in: the one whose body holds it, or the last one
/// declared before it without a body.
fn namespace(node: Node, src: &str) -> String {
    let mut inner = node;
    for outer in ancestors(node) {
        let mut cursor = outer.walk();
        let declared = outer.named_children(&mut cursor).filter(|child| {
            child.kind() == "namespace_definition"
                && child.child_by_field_name("body").is_none()
                && child.start_byte() < inner.start_byte()
        });
        let around = (outer.kind() == "namespace_definition").then_some(outer);
        if let Some(namespace) = around.or_else(|| declared.last()) {
            let name = namespace.child_by_field_name("name");
            return name.map(|name| compact(name, src)).unwrap_or_default();
        }
        inner = outer;
    }
    String::new()
}

/// The grammar has one kind of name, so its place, or that of the qualified
/// name it ends, says what it names.
fn names_type(node: Node, src: &str) -> bool {
    let Some(parent) = node.parent().filter(|_| node.kind() == "name") else {
        return false;
    };
    let is_qualified = matches!(parent.kind(), "qualified_name" | "relative_name");
    let (node, parent) = match parent.parent() {
        Some(around) if is_qualified => (parent, around),
        _ => (node, parent),
    };
    match parent.kind() {
        "attribute"
        | "base_clause"
        | "class_interface_clause"
        | "named_type"
        | "object_creation_expression"
        | "use_as_clause"
        | "use_declaration"
        | "use_instead_of_clause" => true,
        "scoped_call_expression" | "scoped_property_access_expression" => {
            is_under(parent, "scope", node)
        }
        "class_constant_access_expression" => parent.named_child(0) == Some(node),
        "binary_expression" => {
            let operator = parent.child_by_field_name("operator");
            is_under(parent, "right", node)
                && operator.is_some_and(|o| text(o, src).eq_ignore_ascii_case("instanceof"))
        }
        _ => false,
    }
}

/// Whether `line` opens with one of the four expressions that include a file.
fn opens_include(line: &str) -> bool {
    let word = line.split(|c| !SPEC.names.continues(c)).next();
    matches!(
        word,
        Some("include" | "include_once" | "require" | "require_once")
    )
}

/// The path that `statement`, the text of an `include`, names.
fn included_path(statement: &str) -> Option<String> {
    let code = format!("<?php {statement};");
    let tree = parser::tree(&tree_sitter_php::LANGUAGE_PHP.into(), &code)?;
    let include = tree.root_node().named_child(1)?.named_child(0)?;
    spelled_path(include.named_child(0)?, &code)
}

/// Read an `include` or a `require`, which declares in the file all that the
/// file it names declares.
fn read_include(include: Node, src: &str, out: &mut Vec<Reference>) {
    let named = || {
        let path = include.named_child(0)?;
        let source = spelled_path(path, src)?;
        Some(Import::new(include, path, source, vec![Binding::Glob]))
    };
    out.extend(named().map(Reference::from));
}

/// The path an expression spells: a string, a directory above the file, or
/// several of them joined. A directory reads as `.` and `..`, from the file's.
fn spelled_path(expression: Node, src: &str) -> Option<String> {
    let part = |field| spelled_path(expression.child_by_field_name(field)?, src);
    match expression.kind() {
        "string" | "encapsed_string" => Some(text(plain_text(expression)?, src).to_string()),
        "parenthesized_expression" => spelled_path(expression.named_child(0)?, src),
        "binary_expression" if text(expression.child_by_field_name("operator")?, src) == "." => {
            Some(part("left")? + &part("right")?)
        }
        "name" if text(expression, src) == "DIRECTORY_SEPARATOR" => Some("/".to_string()),
        _ => Some(match levels_up(expression, src)? {
            0 => ".".to_string(),
            levels => vec![".."; levels.into()].join("/"),
        }),
    }
}

/// How far above the file's directory the one that `__DIR__`, or a `dirname`
/// of it or of `__FILE__`, stands for is.
fn levels_up(directory: Node, src: &str) -> Option<u8> {
    if directory.kind() == "name" && text(directory, src) == "__DIR__" {
        return Some(0);
    }
    let function = directory.child_by_field_name("function")?;
    if text(function, src).trim_start_matches('\\') != "dirname" {
        return None;
    }
    let arguments = directory.child_by_field_name("arguments")?;
    let argument = |index| arguments.named_child(index)?.named_child(0);
    let up = match argument(1) {
        Some(levels) => text(levels, src).parse::<u8>().ok()?,
        None => 1,
    };
    let of = argument(0)?;
    if of.kind() == "name" && text(of, src) == "__FILE__" {
        up.checked_sub(1)
    } else {
        up.checked_add(levels_up(of, src)?)
    }
}

/// The file an `include` in `file` names, looked for from the file's
/// directory. PHP looks a name without a leading dot up on the include path,
/// which the installation sets, and then there; one with a dot starts where
/// the process runs, which no file says. What a `use` names has no file by any
/// rule of PHP's.
fn included_file(reference: &Reference, file: &Path, _: &Manifests) -> Option<Target> {
    let import = reference.import()?;
    let path = Path::new(&import.source);
    if import.bindings != [Binding::Glob] || path.has_root() {
        return None;
    }
    let candidate = file.parent()?.join(path);
    candidate.is_file().then(|| candidate.into())
}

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
    use crate::lang::import_rules::Binding;
    use crate::test_imports::{assert_binds, related, sources, whole, write_tree};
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
    fn a_file_is_included_wherever_an_expression_can_stand() {
        for (statement, source) in [
            ("require __DIR__ . '/u.php';", "./u.php"),
            ("require_once __DIR__.\"/../u.php\";", "./../u.php"),
            ("include 'u.php';", "u.php"),
            ("include_once('lib/u.php');", "lib/u.php"),
            ("require './u.php';", "./u.php"),
            ("$c = require dirname(__FILE__) . '/u.php';", "./u.php"),
            ("return include dirname(__DIR__) . '/u.php';", "../u.php"),
            ("require \\dirname(__DIR__, 2) . '/u.php';", "../../u.php"),
            ("require dirname(dirname(__FILE__)) . '/u.php';", "../u.php"),
            (
                "require(__DIR__ . DIRECTORY_SEPARATOR . 'u' . '.php');",
                "./u.php",
            ),
            ("function f() { if (x()) { @include 'u.php'; } }", "u.php"),
        ] {
            let content = format!("<?php\n{statement}\n");
            assert_eq!(sources(&content, Lang::Php), [source], "{statement}");
        }
    }

    #[test]
    fn a_path_the_file_does_not_spell_out_is_no_import() {
        for statement in [
            "require \"$dir/u.php\";",
            "require \"{$dir}/u.php\";",
            "require $dir . '/u.php';",
            "require ROOT . '/u.php';",
            "require dirname($dir) . '/u.php';",
            "require dirname(__DIR__, $n) . '/u.php';",
            "require basename(__DIR__) . '/u.php';",
            "require __DIR__ + '/u.php';",
            "require dirname(__DIR__, 4000000000) . '/u.php';",
            "$x->require('u.php');",
            "// require 'u.php';",
            "$s = \"require 'u.php';\";",
        ] {
            let content = format!("<?php\n{statement}\n");
            assert!(sources(&content, Lang::Php).is_empty(), "{statement}");
        }
    }

    #[test]
    fn an_included_file_gives_every_name_it_declares() {
        assert_binds(
            "<?php\nrequire 'u.php';\n",
            Lang::Php,
            &[("u.php", vec![Binding::Glob])],
        );
    }

    /// A bare name is looked up on the include path, which only the
    /// installation knows, and then beside the script.
    #[test]
    fn an_included_path_is_one_from_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let main = "<?php\nuse Plain;\nrequire __DIR__ . '/u.php';\ninclude 'v.phtml';\n\
                    include 'b/w.php';\nrequire dirname(__DIR__) . '/u.php';\n\
                    include 'PEAR.php';\ninclude '/u.php';\n";
        write_tree(
            tmp.path(),
            &[
                ("u.php", ""),
                ("a/Plain", ""),
                ("a/u.php", ""),
                ("a/v.phtml", ""),
                ("a/b/w.php", ""),
                ("a/main.php", main),
            ],
        );
        assert_eq!(
            related(tmp.path(), "a/main.php"),
            ["a/u.php", "a/v.phtml", "a/b/w.php", "u.php"]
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

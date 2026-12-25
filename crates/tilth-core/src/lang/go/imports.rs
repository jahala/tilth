//! How Go names packages: `import` specs and the `package` clause.

use std::path::{Path, PathBuf};

use tree_sitter::Node;

use crate::canonical::normalize_path;
use crate::lang::import_rules::{
    Binding, Import, ImportRules, Members, Origin, Outside, Package, Reference, Resolver,
    Statements, Target, ancestors, is_under, module_by_directory, module_by_stem, one_package,
    source_by_shape, text, unquote,
};
use crate::manifests::Manifests;

pub(crate) const IMPORTS: ImportRules = ImportRules {
    statements: Statements::Tree {
        outlined: &["import_declaration"],
        query: "(import_declaration) @statement",
        max_depth: Some(1),
        read: |node, src, out| specs(node, node, src, out),
    },
    is_external: |_| true,
    source_in: source_by_shape,
    resolver: Some(Resolver {
        target,
        reached_by_import,
        outside: Some(Outside {
            origin,
            held_at,
            is_value: false,
        }),
    }),
    module_name,
    around: None,
    package: Some(Package {
        around: |node, src| one_package(node, "package_clause", src),
        members: Members::Directory {
            // It takes a name that starts with `_` or `.` too, which the go
            // tool ignores and `is_package_file` leaves out.
            built: |name| {
                let name = name.as_encoded_bytes();
                name.ends_with(b".go") && !name.ends_with(b"_test.go")
            },
        },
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

/// A type has a kind of its own where only a type can stand. A conversion
/// (`T(x)`, `(*T)(nil)`, `(*p.T)(nil)`) and a method's own value (`T.Method`)
/// name one by a word that may be a variable's too.
fn names_type(node: Node, src: &str) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    let may_be = match (node.kind(), parent.kind()) {
        ("type_identifier", "type_spec" | "type_alias") => return !is_under(parent, "name", node),
        ("type_identifier", _) => return true,
        ("identifier", "call_expression") => is_under(parent, "function", node),
        ("identifier", "selector_expression" | "unary_expression") => {
            is_under(parent, "operand", node)
        }
        ("field_identifier", "selector_expression") => {
            let around = parent.parent();
            return around.is_some_and(|around| around.kind() == "unary_expression");
        }
        _ => false,
    };
    may_be && !is_variable(node, src)
}

/// Whether the word at `node` is a variable's or a constant's there: a scope
/// around it, up to its function, declares one before it.
fn is_variable(node: Node, src: &str) -> bool {
    let name = text(node, src);
    let mut inner = node;
    for outer in ancestors(node).take_while(|outer| outer.kind() != "source_file") {
        let is_alias = |child| is_under(outer, "alias", child) && lists(child, name, src);
        let mut cursor = outer.walk();
        let mut before = outer
            .named_children(&mut cursor)
            .take_while(|child| *child != inner);
        if before.any(|child| declares(child, name, src) || is_alias(child)) {
            return true;
        }
        inner = outer;
    }
    false
}

/// Whether `node` declares the variable or constant `name` for the code after
/// it.
fn declares(node: Node, name: &str, src: &str) -> bool {
    let mut cursor = node.walk();
    match node.kind() {
        "range_clause" | "receive_statement" | "short_var_declaration" => {
            let left = node.child_by_field_name("left");
            left.is_some_and(|left| lists(left, name, src))
        }
        "const_spec" | "parameter_declaration" | "var_spec" | "variadic_parameter_declaration" => {
            let mut names = node.children_by_field_name("name", &mut cursor);
            names.any(|declared| text(declared, src) == name)
        }
        "const_declaration" | "for_clause" | "parameter_list" | "var_declaration"
        | "var_spec_list" => {
            let mut inside = node.named_children(&mut cursor);
            inside.any(|child| declares(child, name, src))
        }
        _ => false,
    }
}

/// Whether `name` is one of the expressions `list` holds.
fn lists(list: Node, name: &str, src: &str) -> bool {
    let mut cursor = list.walk();
    let mut listed = list.named_children(&mut cursor);
    listed.any(|one| text(one, src) == name)
}

/// `import "m"` and `import ( "a"; x "b" )`, one module per spec.
fn specs(node: Node, statement: Node, src: &str, out: &mut Vec<Reference>) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "import_spec" => {
                if let Some(path) = child.child_by_field_name("path") {
                    let source = unquote(path, src);
                    let bindings = child.child_by_field_name("name").map_or_else(
                        || vec![Binding::source(package_name(&source))],
                        |name| match name.kind() {
                            "dot" => vec![Binding::Glob],
                            "blank_identifier" => Vec::new(),
                            _ => vec![Binding::source(text(name, src))],
                        },
                    );
                    out.push(Import::new(statement, path, source, bindings).into());
                }
            }
            "import_spec_list" => specs(child, statement, src, out),
            _ => {}
        }
    }
}

/// The name an import without an alias binds, by the rule `goimports` writes
/// an alias by: the path's last element, or the one before it when that is a
/// major version (`v2`), without a `go-` prefix and cut at the first
/// character no identifier holds (`yaml.v3`). Where the package declares
/// another name, `goimports` has written the alias.
fn package_name(path: &str) -> &str {
    let mut elements = path.rsplit('/');
    let last = elements.next().unwrap_or(path);
    let is_version = last
        .strip_prefix('v')
        .is_some_and(|number| number.parse::<u32>().is_ok());
    let base = match elements.next() {
        Some(parent) if is_version => parent,
        _ => last,
    };
    let base = base.strip_prefix("go-").unwrap_or(base);
    base.find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .map_or(base, |end| &base[..end])
}

/// The package an import in `file` names, when the project's module holds it
/// (see `package_dir`). A package with no file the go tool builds is none.
fn target(reference: &Reference, file: &Path, manifests: &Manifests) -> Option<Target> {
    let source = &reference.import()?.source;
    let dir = package_dir(file.parent()?, source, manifests)?;
    let files = package_files(&dir);
    (!files.is_empty()).then_some(Target::Package { dir, files })
}

/// Whether an import names the package `file` is part of: a package of a
/// module, which holds no test file.
fn reached_by_import(file: &Path, manifests: &Manifests) -> bool {
    file.file_name().is_some_and(is_package_file)
        && file
            .parent()
            .is_some_and(|dir| manifests.go_module(dir).is_some())
}

/// Whose package the import path `source` names in `file`. A path of the
/// file's own module, or of a package under a `vendor` directory, may be the
/// project's.
fn origin(source: &str, file: &Path, manifests: &Manifests) -> Origin {
    let dir = file.parent().unwrap_or(file);
    let module = manifests.go_module(dir);
    // The standard library is two modules of its own.
    let is_own = module.as_ref().is_some_and(|module| {
        matches!(module.path.as_str(), "std" | "cmd") || is_in(source, &module.path)
    });
    let is_vendored = || {
        let mut around = dir.ancestors();
        around.any(|dir| dir.join("vendor").join(source).is_dir())
    };
    if is_own {
        Origin::Unknown
    } else if super::SPEC.stdlib.matches(source) {
        Origin::Language
    } else if module.is_none() || is_vendored() {
        Origin::Unknown
    } else {
        Origin::Package(source.to_owned())
    }
}

/// Whether the import path `source` names `module` or a package of it.
fn is_in(source: &str, module: &str) -> bool {
    let rest = source.strip_prefix(module);
    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The module a `go.mod` declares.
fn held_at(file: &Path, manifests: &Manifests) -> Vec<String> {
    let is_manifest = file.file_name().is_some_and(|name| name == "go.mod");
    let dir = file.parent().filter(|_| is_manifest);
    let module = dir.and_then(|dir| manifests.go_module(dir));
    module.iter().map(|module| module.path.clone()).collect()
}

/// The directory of the package a Go import names, from a file in `dir`:
/// when the import path is the path of the module `dir` belongs to, or
/// starts with it and a `/`, the package is the rest of the path under the
/// module's root. Any other import names another module's package.
fn package_dir(dir: &Path, source: &str, manifests: &Manifests) -> Option<PathBuf> {
    let module = manifests.go_module(dir)?;
    let package = match source.strip_prefix(module.path.as_str())? {
        "" => module.root.clone(),
        rest => module.root.join(rest.strip_prefix('/')?),
    };
    Some(normalize_path(&package))
}

/// The files the go tool builds into the package in `dir`, sorted: each
/// `.go` file but the tests (see `is_package_file`).
fn package_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| is_package_file(&entry.file_name()))
        .map(|entry| normalize_path(&entry.path()))
        .filter(|path| path.is_file())
        .collect();
    files.sort();
    files
}

/// Whether a file named `name` is part of its directory's package when
/// another package imports it: a `.go` file that is no test (`_test.go`),
/// and whose name starts with neither `_` nor `.`, which the go tool
/// ignores.
fn is_package_file(name: &std::ffi::OsStr) -> bool {
    Path::new(name).extension().is_some_and(|e| e == "go")
        && name
            .to_str()
            .is_some_and(|name| !name.ends_with("_test.go") && !name.starts_with(['_', '.']))
}

/// The name an import gives `file`'s module: its package, by the last part
/// of the package's import path.
fn module_name(file: &Path, manifests: &Manifests) -> Option<String> {
    let dir = file.parent()?;
    let Some(module) = manifests.go_module(dir) else {
        return module_by_stem(file, manifests);
    };
    if dir == module.root {
        module.path.rsplit('/').next().map(str::to_string)
    } else {
        module_by_directory(file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canonical;
    use crate::imports::{Unit, resolve_units};
    use crate::parsed::parse;
    use crate::test_imports::{assert_binds, related, whole, write_tree};
    use crate::types::Lang;

    #[test]
    fn go_import_binds_its_package_name_its_alias_or_everything() {
        let go = "package m\n\nimport \"errors\"\n\nimport (\n\
                  \t\"fmt\"\n\
                  \tx \"example.com/m/core\"\n\
                  \t. \"example.com/m/dot\"\n\
                  \t_ \"example.com/m/seams\"\n\
                  \t\"gopkg.in/yaml.v3\"\n\
                  \t\"github.com/a/b/v2\"\n\
                  \t\"github.com/mattn/go-isatty\"\n\
                  )\n";
        assert_binds(
            go,
            Lang::Go,
            &[
                ("errors", vec![whole("errors")]),
                ("fmt", vec![whole("fmt")]),
                ("example.com/m/core", vec![whole("x")]),
                ("example.com/m/dot", vec![Binding::Glob]),
                ("example.com/m/seams", vec![]),
                ("gopkg.in/yaml.v3", vec![whole("yaml")]),
                ("github.com/a/b/v2", vec![whole("b")]),
                ("github.com/mattn/go-isatty", vec![whole("isatty")]),
            ],
        );
    }
    /// A package is the files the go tool builds, so its tests and the files
    /// it ignores are none of it, and a directory of those alone is no
    /// package.
    #[test]
    fn a_go_package_holds_only_the_files_the_go_tool_builds() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        let main = "package main\n\nimport (\n\t\"example.com/m/a\"\n\t\"example.com/m/b\"\n)\n";
        write_tree(
            &root,
            &[
                ("go.mod", "module example.com/m\n"),
                ("main.go", main),
                ("a/z.go", ""),
                ("a/a.go", ""),
                ("a/a_test.go", ""),
                ("a/_old.go", ""),
                ("a/.a.go", ""),
                ("b/b_test.go", ""),
            ],
        );
        assert_eq!(related(&root, "main.go"), ["a/a.go", "a/z.go"]);
        assert_eq!(
            resolve_units(&root.join("main.go"), &parse(main, Lang::Go)),
            [Unit::Package(root.join("a"))]
        );
    }

    /// An import path ends in the package's directory, or at the module's
    /// root in the last part of the module's path. No import reaches a file
    /// outside a module, whose name is all there is.
    #[test]
    fn a_go_file_is_known_by_its_package() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        let name = |file: &str| module_name(&root.join(file), &Manifests::default());
        assert_eq!(name("a.go").as_deref(), Some("a"));
        assert_eq!(name("core/a.go").as_deref(), Some("a"));
        write_tree(&root, &[("go.mod", "module example.com/kit\n")]);
        assert_eq!(name("a.go").as_deref(), Some("kit"));
        assert_eq!(name("core/a.go").as_deref(), Some("core"));
    }
}

//! How Python names other modules: `import` and `from … import`.

use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tree_sitter::Node;

use crate::lang::import_rules::{
    Around, Binding, Import, ImportRules, Origin, Outside, Passes, ReExports, Reference, Resolver,
    Statements, Target, compact, module_by_directory, module_by_stem, source_by_shape,
    spelled_exactly, text,
};
use crate::manifests::Manifests;
use crate::source::read_source;

/// What marks the root of a project.
const ROOT_MARKERS: [&str; 4] = [".git", "pyproject.toml", "setup.py", "setup.cfg"];

pub(crate) const IMPORTS: ImportRules = ImportRules {
    statements: Statements::Tree {
        outlined: &[
            "import_statement",
            "import_from_statement",
            "future_import_statement",
        ],
        query: "[(import_statement) (import_from_statement) (future_import_statement)] @statement",
        max_depth: None,
        read,
    },
    is_external: |source| !source.starts_with('.'),
    source_in: source_by_shape,
    resolver: Some(Resolver {
        target,
        reached_by_import: |_, _| true,
        outside: Some(Outside {
            origin,
            held_at,
            is_value: true,
        }),
    }),
    module_name: |file, manifests| {
        if is_init(file) {
            module_by_directory(file)
        } else {
            module_by_stem(file, manifests)
        }
    },
    around: Some(Around {
        holds: |file, _| {
            file.parent()
                .filter(|_| is_init(file))
                .map(Path::to_path_buf)
        },
        words: &["from ."],
    }),
    package: None,
    names_type: None,
    program_wide: None,
    reexports: Some(ReExports {
        // A name an import binds is the module's as one it defines is.
        passes_imports: |_, _| true,
        may_pass_all: |_, text, _| text.contains("import *"),
        exported: |_, _| Vec::new(),
    }),
    private_names: None,
    prototypes: None,
};

fn read(node: Node, src: &str, out: &mut Vec<Reference>) {
    match node.kind() {
        "import_from_statement" => {
            if let Some(module) = node.child_by_field_name("module_name") {
                let source = compact(module, src);
                // An import of a submodule sets it on its package, whose names
                // are those of `__init__.py`: `from .errors import Failure`.
                let below = source.strip_prefix('.').filter(|name| !name.is_empty());
                let submodule = below.filter(|name| !name.starts_with('.'));
                out.push(Reference::Import {
                    import: Import::new(node, module, source.clone(), from_bindings(node, src)),
                    within: Vec::new(),
                    modules: Vec::new(),
                    passes: submodule.map_or(Passes::Nothing, |name| {
                        Passes::Names(vec![Binding::source(name)])
                    }),
                });
            }
        }
        "future_import_statement" => {
            let bindings = from_bindings(node, src);
            out.push(Import::new(node, node, "__future__".to_string(), bindings).into());
        }
        _ => import_modules(node, src, out),
    }
}

/// `import a.b, c as d` names `a.b` and `c`, and binds `a`, the package the
/// file reaches `a.b` through, and `d`.
fn import_modules(node: Node, src: &str, out: &mut Vec<Reference>) {
    let mut cursor = node.walk();
    for name in node.children_by_field_name("name", &mut cursor) {
        let module = name.child_by_field_name("name").unwrap_or(name);
        let source = compact(module, src);
        let bound = name.child_by_field_name("alias").map_or_else(
            || source.split('.').next().unwrap_or_default(),
            |alias| text(alias, src),
        );
        let bindings = vec![Binding::source(bound)];
        out.push(Import::new(node, module, source, bindings).into());
    }
}

/// The names a `from m import a, b as c` binds: `a` and `c`, for the members
/// `a` and `b` of `m`. `from m import *` binds every name.
fn from_bindings(node: Node, src: &str) -> Vec<Binding> {
    let mut cursor = node.walk();
    let mut bindings: Vec<Binding> = node
        .children_by_field_name("name", &mut cursor)
        .map(|name| {
            let member = compact(name.child_by_field_name("name").unwrap_or(name), src);
            let alias = name
                .child_by_field_name("alias")
                .map(|alias| text(alias, src));
            Binding::member(alias.unwrap_or(&member), &member)
        })
        .collect();
    let mut cursor = node.walk();
    if node
        .children(&mut cursor)
        .any(|c| c.kind() == "wildcard_import")
    {
        bindings.push(Binding::Glob);
    }
    bindings
}

/// The files an import in `file` names. `from pkg import a, b` names the
/// submodule `pkg/a.py` when there is one, and `pkg` itself for a name that
/// is no submodule. An absolute import (`from pkg.mod import x`), which
/// reads as external, is the project's own when `absolute_module_file` finds
/// it.
fn target(reference: &Reference, file: &Path, _: &Manifests) -> Option<Target> {
    let import = reference.import()?;
    let dir = file.parent()?;
    let (mut submodules, mut members) = (Vec::new(), Vec::new());
    for binding in &import.bindings {
        let Binding::Member { name, member } = binding else {
            members.push(match binding {
                // `import a.b` binds `a`, and the file is reached as `a.b`.
                Binding::Source { name } if import.source.starts_with(&format!("{name}.")) => {
                    Binding::source(&import.source)
                }
                _ => binding.clone(),
            });
            continue;
        };
        // `from . import x` names `.x`; `from pkg import x` names `pkg.x`.
        let submodule = if import.source.ends_with('.') {
            format!("{}{member}", import.source)
        } else {
            format!("{}.{member}", import.source)
        };
        match module_file(dir, &submodule) {
            Some(file) => submodules.push((file, Binding::source(name))),
            None => members.push(binding.clone()),
        }
    }
    let mut named = submodules;
    if !members.is_empty()
        && let Some(module) = module_file(dir, &import.source)
    {
        named.extend(members.into_iter().map(|binding| (module.clone(), binding)));
    }
    (!named.is_empty()).then_some(Target::ByName(named))
}

/// The file of the module `source` names from a file in `dir`. A leading
/// dot is `dir`, and each dot after it one directory up.
fn module_file(dir: &Path, source: &str) -> Option<PathBuf> {
    let dots = source.bytes().take_while(|&b| b == b'.').count();
    if dots == 0 {
        return absolute_module_file(dir, source);
    }
    let mut base = dir.to_path_buf();
    for _ in 1..dots {
        base = base.parent()?.to_path_buf();
    }
    let module_part = &source[dots..];
    if module_part.is_empty() {
        // Bare `from . import X`
        let init = base.join("__init__.py");
        return if init.exists() { Some(init) } else { None };
    }
    file_under(&base, &module_part.split('.').collect::<PathBuf>())
}

/// The file of the module at `rel` below `base`: `rel.py` or
/// `rel/__init__.py`. Python takes a module's name as it is spelled, on a file
/// system that ignores case too: `from app import Security` is no import of
/// `app/security/`.
fn file_under(base: &Path, rel: &Path) -> Option<PathBuf> {
    let module = base.join(rel);
    let mut files = [module.with_extension("py"), module.join("__init__.py")].into_iter();
    files.find(|file| file.is_file() && spelled_exactly(base, file))
}

/// `a.b.c` as Python finds it from a file in `dir`: `a/b/c.py` or
/// `a/b/c/__init__.py` under a directory on Python's path, or under that
/// directory's `src/` (the src layout). Python 3 puts a script's own
/// directory on its path, and for a module in a package the directory
/// above its top package; the directory of a package is never on it, so a
/// `json.py` inside a package does not hide the standard library's `json`.
/// When a project root is marked (`.git`, `pyproject.toml`, `setup.py` or
/// `setup.cfg`), every directory from `dir` up to it that is not a package
/// is searched, nearest first, as running a test or script from the root
/// puts them on the path. Without one, only the nearest such directory is.
fn absolute_module_file(dir: &Path, source: &str) -> Option<PathBuf> {
    let first = source.split('.').next().filter(|p| !p.is_empty())?;
    let rel: PathBuf = source.split('.').collect();
    let root = dir
        .ancestors()
        .find(|a| ROOT_MARKERS.iter().any(|m| a.join(m).exists()));
    // The directories on the path, nearest first.
    let mut on_path = Vec::new();
    for ancestor in dir.ancestors() {
        let at_root = Some(ancestor) == root;
        if at_root || !ancestor.join("__init__.py").is_file() {
            on_path.push(ancestor);
            if root.is_none() {
                break;
            }
        }
        if at_root {
            break;
        }
    }
    on_path
        .into_iter()
        .flat_map(|dir| [dir.to_path_buf(), dir.join("src")])
        .find_map(|base| {
            // One stat rules out most bases: the top-level package or module.
            let top = base.join(first);
            if !top.is_dir() && !top.with_extension("py").is_file() {
                return None;
            }
            file_under(&base, &rel)
        })
}

/// Whose module `source` names in `file`: another project's, unless the
/// project holds a file or a directory of its first name, or may hold it
/// under another name.
fn origin(source: &str, file: &Path, manifests: &Manifests) -> Origin {
    let dir = file.parent().unwrap_or(file);
    let first = source.split('.').next().unwrap_or_default();
    if first.is_empty() || manifests.renames_packages(dir, read_renames) {
        Origin::Unknown
    } else {
        Origin::Package(first.to_owned())
    }
}

/// Every name an import can start with to reach the Python file `file`, from
/// any directory of the project.
fn held_at(file: &Path, _: &Manifests) -> Vec<String> {
    if file.extension().is_none_or(|ending| ending != "py") {
        return Vec::new();
    }
    let names = file.with_extension("");
    let names = names.iter().filter_map(|name| name.to_str());
    names.map(str::to_owned).collect()
}

/// Whether the project whose root is `dir` gives setuptools a directory for a
/// package, which can have another name than the package.
fn read_renames(dir: &Path) -> ControlFlow<Option<Arc<()>>> {
    if !ROOT_MARKERS.iter().any(|marker| dir.join(marker).exists()) {
        return ControlFlow::Continue(());
    }
    let mut manifests = ROOT_MARKERS.iter().filter_map(|marker| {
        let manifest = dir.join(marker);
        read_source(&manifest).ok().flatten()
    });
    let renames =
        manifests.any(|text| text.contains("package_dir") || text.contains("package-dir"));
    ControlFlow::Break(renames.then(|| Arc::new(())))
}

/// Whether `file` is its package's `__init__.py`.
fn is_init(file: &Path) -> bool {
    file.file_name().is_some_and(|name| name == "__init__.py")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canonical;
    use crate::imports::extract_imports;
    use crate::parsed::parse;
    use crate::test_imports::{assert_binds, member, related, whole, write_tree};
    use crate::types::Lang;

    /// `from pkg import mod` imports the submodule `pkg/mod.py` when there
    /// is one, and a name from `pkg/__init__.py` otherwise.
    #[test]
    fn python_from_import_resolves_submodules() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write_tree(
            &root,
            &[
                ("pyproject.toml", ""),
                ("pkg/__init__.py", ""),
                ("pkg/other.py", ""),
                ("pkg/sub/__init__.py", "def helper():\n    pass\n"),
                ("pkg/sub/mod.py", ""),
                ("pkg/a.py", "from pkg.sub import mod\nfrom . import other\n"),
                (
                    "pkg/b.py",
                    "from pkg.sub import (\n    mod as m,\n    helper,\n)\n",
                ),
            ],
        );
        assert_eq!(
            related(&root, "pkg/a.py"),
            ["pkg/sub/mod.py", "pkg/other.py"]
        );
        assert_eq!(
            related(&root, "pkg/b.py"),
            ["pkg/sub/mod.py", "pkg/sub/__init__.py"]
        );
    }

    /// `from pkg import Security` is the class the package passes on, and not
    /// the folder `security` beside it, which a file system that ignores case
    /// finds by either spelling.
    #[test]
    fn a_python_import_names_a_module_by_its_exact_spelling() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write_tree(
            &root,
            &[
                (
                    "pkg/__init__.py",
                    "from .params import Security\nfrom .Params import Security\n",
                ),
                ("pkg/params.py", "class Security: pass\n"),
                ("pkg/security/__init__.py", ""),
                (
                    "app.py",
                    "from pkg import Security\nfrom pkg import security\nimport Pkg\n",
                ),
            ],
        );
        assert_eq!(
            related(&root, "app.py"),
            ["pkg/__init__.py", "pkg/security/__init__.py"]
        );
        assert_eq!(related(&root, "pkg/__init__.py"), ["pkg/params.py"]);
    }

    /// Python 3 puts a script's directory on the path, and for a module in
    /// a package the directory above its top package; a package's own
    /// directory is never on it. So `import json` in a package module is the
    /// standard library even beside a `json.py`, while a script imports its
    /// neighbour. Without a project root, the search stops there instead of
    /// climbing to `/`.
    #[test]
    fn python_absolute_imports_search_where_python_does() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write_tree(
            &root,
            &[
                ("proj/pyproject.toml", ""),
                ("proj/pkg/__init__.py", ""),
                ("proj/pkg/json.py", ""),
                ("proj/pkg/util.py", ""),
                ("proj/pkg/a.py", "import json\nimport pkg.util\n"),
                ("proj/scripts/helper.py", ""),
                ("proj/scripts/run.py", "import helper\nimport json\n"),
                ("loose/util.py", ""),
                ("loose/inner/pkg2/__init__.py", ""),
                ("loose/inner/pkg2/a.py", "import util\nimport pkg2\n"),
            ],
        );
        assert_eq!(related(&root.join("proj"), "pkg/a.py"), ["pkg/util.py"]);
        assert_eq!(
            related(&root.join("proj"), "scripts/run.py"),
            ["scripts/helper.py"]
        );
        assert_eq!(
            related(&root.join("loose"), "inner/pkg2/a.py"),
            ["inner/pkg2/__init__.py"]
        );
    }

    #[test]
    fn python_import_binds_its_top_package_and_from_import_its_members() {
        let python = "import os.path, json as j\n\
                      from . import util\n\
                      from m import (a, b as c)\n\
                      from n import *\n\
                      from __future__ import annotations\n";
        assert_binds(
            python,
            Lang::Python,
            &[
                ("os.path", vec![whole("os")]),
                ("json", vec![whole("j")]),
                (".", vec![member("util", "util")]),
                ("m", vec![member("a", "a"), member("c", "b")]),
                ("n", vec![Binding::Glob]),
                ("__future__", vec![member("annotations", "annotations")]),
            ],
        );
    }

    #[test]
    fn only_a_star_binds_every_name() {
        for (statement, every_name) in [
            ("from .m import *", true),
            ("from .m import  * ", true),
            ("from .m import a", false),
            ("from .m import a, b", false),
            ("import m", false),
        ] {
            let import = extract_imports(&parse(statement, Lang::Python)).remove(0);
            let binds_all = import.bindings == [Binding::Glob];
            assert_eq!(binds_all, every_name, "{statement}");
        }
    }
}

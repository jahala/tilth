//! Which calls can reach a definition, by what each call's own syntax names.
//!
//! A call site is found by the name it calls, so a name that many
//! definitions share finds the calls of all of them. The call's syntax can
//! still rule a definition out: `binding.Default()` in a Go file that
//! imports `.../binding` calls that package's `Default`, never package
//! `gin`'s. [`Target::reach`] reads what a call is written through against
//! the definition's holder, by its language's rules, and answers with a
//! [`Reach`]. It proves only what the text shows: `x.new()` through a
//! local variable tells nothing, and stays a call by name only.
//!
//! The rule per language:
//!
//! - Go. A package is one directory, and a package-level function is called
//!   by its bare name inside its package, or as `p.F()` where `p` is the
//!   name the calling file imports the package by (a dot import makes it
//!   bare). Anything else (`binding.Default()`, `x().F()`, a bare `F()` in
//!   another directory) is another definition. A method is never called by
//!   its bare name, nor through a name the file imports a package by.
//! - Rust, Python, JavaScript, TypeScript and PHP have no implicit
//!   receiver: a bare call never reaches a method or an associated
//!   function of a type. In Rust, `Q::f()` reaches a function of an
//!   inherent `impl T` only when `Q` is `T`, `Self` inside an `impl T`, or
//!   a name the calling file may have bound to `T` (a `use` of the
//!   project's own code, a glob of it, or a `type` alias); `Vec::new()`
//!   or `Other::new()` is another type's.
//! - Every language: a call through the holder's own name, or through
//!   `self`, `Self`, `this` or `cls` inside the holder, names the
//!   definition. Other calls through a name or an expression are by name
//!   only. In C, C++, Java, C#, Kotlin, Swift, Scala, Ruby, Elixir and
//!   Bash a bare call may reach an inherited or enclosing member, so it
//!   is judged as before: by name for a member, named for a top-level
//!   definition.

use std::path::{Path, PathBuf};

use super::scope::{
    definition_at, definition_owner, module_names, package_clause, parse, split_qualified, CallForm,
};
use crate::lang::treesitter::{node_text_simple, NodeTextMode, TYPE_KINDS};
use crate::manifests::Manifests;
use crate::types::Lang;

/// What a call's syntax says about one definition of the name it calls.
/// Ordered from least to most, so the best answer over several
/// definitions of a name is the greatest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reach {
    /// The call names another holder: it cannot call the definition.
    Other,
    /// Nothing in the call tells which definition of the name it calls.
    ByName,
    /// The call names the definition's holder.
    Named,
}

/// What a call's syntax must name to be sure of calling a definition: the
/// owner of a member, or the module of a top-level definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Holder {
    /// The type or module that holds a member, as a caller label names it
    /// (see [`definition_owner`]): `Engine` for a method in `impl Engine`.
    Owner(String),
    /// The names a top-level definition's module goes by (see
    /// [`module_names`]): `m` for `func New()` in `m.go` or `package m`.
    Module(Vec<String>),
}

/// A definition, with what its language says about the calls that can
/// reach it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    holder: Holder,
    rule: Rule,
    lang: Lang,
}

/// The languages whose code calls each other's definitions by the same
/// rules: JavaScript and TypeScript, C and C++. Any other language is a
/// family of its own.
fn family(lang: Lang) -> Lang {
    match lang {
        Lang::TypeScript | Lang::Tsx => Lang::JavaScript,
        Lang::Cpp => Lang::C,
        other => other,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Rule {
    /// A Go function or method, with the package it is in.
    Go(GoPackage),
    /// A member of a type in a language with no implicit receiver: Rust,
    /// Python, JavaScript, TypeScript, PHP. `inherent` is a Rust `impl`
    /// that names no trait.
    Receiver { inherent: bool },
    /// Any other definition, judged by its holder alone.
    Holder,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GoPackage {
    /// The package's directory, canonical.
    dir: PathBuf,
    /// The name its `package` clause gives it.
    name: String,
    /// Its import path, when a `go.mod` above it declares a module.
    import_path: Option<String>,
}

impl Target {
    /// The definition named `name` around `line` of `content`, the text of
    /// `path`. `None` when no definition of that name is there.
    #[must_use]
    pub fn at(content: &str, lang: Lang, path: &Path, line: u32, name: &str) -> Option<Self> {
        let tree = parse(content, lang)?;
        let lines: Vec<&str> = content.lines().collect();
        let def = definition_at(&tree, &lines, lang, line, name)?;
        Some(Self::of(def, &lines, lang, path, &Manifests::default()))
    }

    /// The target `def`, a definition node of the file at `path` whose
    /// text is `lines`.
    pub(super) fn of(
        def: tree_sitter::Node,
        lines: &[&str],
        lang: Lang,
        path: &Path,
        manifests: &Manifests,
    ) -> Self {
        let mut root = def;
        while let Some(parent) = root.parent() {
            root = parent;
        }
        let owner = definition_owner(def, lines, lang);
        let rule = match (lang, enclosing_type(def)) {
            (Lang::Go, _) => package_clause(root, lines).map_or(Rule::Holder, |name| {
                let dir = canonical_dir(path);
                let import_path = import_path(&dir, manifests);
                Rule::Go(GoPackage {
                    dir,
                    name,
                    import_path,
                })
            }),
            (
                Lang::Rust
                | Lang::Python
                | Lang::JavaScript
                | Lang::TypeScript
                | Lang::Tsx
                | Lang::Php,
                Some(holder),
            ) if !MODULE_KINDS.contains(&holder.kind()) => Rule::Receiver {
                inherent: holder.kind() == "impl_item"
                    && holder.child_by_field_name("trait").is_none(),
            },
            _ => Rule::Holder,
        };
        let holder = owner.map_or_else(
            || Holder::Module(module_names(path, root, lines)),
            Holder::Owner,
        );
        Self { holder, rule, lang }
    }

    /// The definition's holder.
    #[must_use]
    pub fn holder(&self) -> &Holder {
        &self.holder
    }

    /// What a call written as `form`, on `line` inside the function
    /// labelled `calling_function` of `file`, can be of this definition. A
    /// call from another language is judged by the holder alone: the rules
    /// of one language say nothing of how another binds a name.
    #[must_use]
    pub fn reach(
        &self,
        form: &CallForm,
        calling_function: &str,
        line: u32,
        file: &CallingFile,
    ) -> Reach {
        let named = form.named_owner(calling_function);
        let rule = if family(self.lang) == family(file.lang) {
            &self.rule
        } else {
            &Rule::Holder
        };
        match (rule, &self.holder) {
            (Rule::Go(package), Holder::Module(_)) => go_function(package, form, file),
            (Rule::Go(_), Holder::Owner(owner)) => match form {
                CallForm::Bare => Reach::Other,
                CallForm::Path(q) | CallForm::Member(q) if file.imports_package_as(q) => {
                    Reach::Other
                }
                _ => by_owner(owner, named),
            },
            (Rule::Receiver { inherent }, Holder::Owner(owner)) => match form {
                // A bare call in the body of the type itself, as a Python
                // class body runs, reaches a function defined above it.
                CallForm::Bare if split_qualified(calling_function).1 == bare(owner) => {
                    Reach::ByName
                }
                CallForm::Bare => Reach::Other,
                // `Self` and `self` in another type's `impl` are that type.
                CallForm::Receiver if *inherent && named != Some(bare(owner)) => Reach::Other,
                CallForm::Path(q)
                    if *inherent && named != Some(bare(owner)) && !file.may_alias(q, line) =>
                {
                    Reach::Other
                }
                _ => by_owner(owner, named),
            },
            (_, Holder::Owner(owner)) => by_owner(owner, named),
            (_, Holder::Module(names)) => match form {
                CallForm::Bare => Reach::Named,
                CallForm::Expression => Reach::ByName,
                CallForm::Receiver | CallForm::Path(_) | CallForm::Member(_) => match named {
                    Some(named) if !names.iter().any(|m| m == named) => Reach::ByName,
                    _ => Reach::Named,
                },
            },
        }
    }
}

/// A member is named when the call names its owner, by the owner's last
/// segment (`Order` for `Shop.Order`), the one a call names.
fn by_owner(owner: &str, named: Option<&str>) -> Reach {
    if named == Some(bare(owner)) {
        Reach::Named
    } else {
        Reach::ByName
    }
}

/// The last segment of a qualified owner: `Order` for `Shop.Order`.
fn bare(owner: &str) -> &str {
    split_qualified(owner).1
}

/// A Go package-level function (see the module docs).
fn go_function(package: &GoPackage, form: &CallForm, file: &CallingFile) -> Reach {
    let Facts::Go {
        package: calling_package,
        imports,
    } = &file.facts
    else {
        return Reach::ByName;
    };
    // The file imports the target's package by `name`: its alias, or the
    // package's own name when the import gives none.
    let imports_target_as = |name: &str| {
        package.import_path.as_ref().is_some_and(|path| {
            imports
                .iter()
                .any(|i| i.path == *path && i.alias.as_deref().unwrap_or(&package.name) == name)
        })
    };
    let in_package = file.dir == package.dir && calling_package.as_deref() == Some(&package.name);
    match form {
        CallForm::Bare => {
            if in_package || imports_target_as(".") {
                Reach::Named
            } else if package.import_path.is_none()
                && imports.iter().any(|i| i.alias.as_deref() == Some("."))
            {
                Reach::ByName
            } else {
                Reach::Other
            }
        }
        // A package never imports itself: inside it, its functions are
        // called bare.
        CallForm::Path(_) | CallForm::Member(_) if in_package => Reach::Other,
        CallForm::Path(q) | CallForm::Member(q) => {
            if package.import_path.is_some() {
                if imports_target_as(q) {
                    Reach::Named
                } else {
                    Reach::Other
                }
            } else if *q == package.name {
                Reach::Named
            } else {
                Reach::ByName
            }
        }
        // A value: a package-level function is never selected from one.
        CallForm::Receiver | CallForm::Expression => Reach::Other,
    }
}

/// The type or module `def` is a member of: the nearest one around it, when
/// no function stands between them. A function defined inside another
/// function is a local of that function, whatever type holds the outer one,
/// and a bare call in its scope reaches it.
fn enclosing_type(def: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let mut parent = def.parent();
    while let Some(p) = parent {
        if TYPE_KINDS.contains(&p.kind()) {
            return Some(p);
        }
        if FUNCTION_KINDS.contains(&p.kind()) {
            return None;
        }
        parent = p.parent();
    }
    None
}

/// The nodes of a function body, in the languages with no implicit
/// receiver: a definition inside one is local to it.
const FUNCTION_KINDS: &[&str] = &[
    "function_item",
    "closure_expression",
    "function_definition",
    "lambda",
    "function_declaration",
    "function_expression",
    "function",
    "generator_function",
    "generator_function_declaration",
    "arrow_function",
    "method_definition",
    "method_declaration",
    "anonymous_function",
    "anonymous_function_creation_expression",
];

/// The holders in [`TYPE_KINDS`] that are modules or namespaces: a bare
/// call inside them reaches what they hold.
const MODULE_KINDS: &[&str] = &[
    "module",
    "mod_item",
    "internal_module",
    "namespace_definition",
    "namespace_declaration",
];

/// The directory holding `path`, canonical when it exists, so two
/// spellings of one directory compare equal.
fn canonical_dir(path: &Path) -> PathBuf {
    let dir = path.parent().unwrap_or(path);
    dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf())
}

/// The import path of the Go package in `dir`: its module's path, then the
/// directory below the module's root.
fn import_path(dir: &Path, manifests: &Manifests) -> Option<String> {
    let module = manifests.go_module(dir)?;
    let below = dir.strip_prefix(&module.root).ok()?;
    let mut path = module.path.clone();
    for part in below.components() {
        path.push('/');
        path.push_str(part.as_os_str().to_str()?);
    }
    Some(path)
}

/// What a calling file's own text says about the names its calls are
/// written through. Read once per file, from the parse that found its
/// call sites.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallingFile {
    lang: Lang,
    /// The file's directory, canonical.
    dir: PathBuf,
    facts: Facts,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Facts {
    Go {
        /// The file's `package` clause.
        package: Option<String>,
        imports: Vec<GoImport>,
    },
    /// The names that may stand for one of the project's own types: the
    /// ones its `use` declarations of the project's own code bind, and its
    /// `type` aliases, each where it binds.
    Rust(Vec<Local>),
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GoImport {
    path: String,
    alias: Option<String>,
}

/// A name a Rust file may have bound to one of the project's own types, and
/// the lines of the module or block it binds in.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Local {
    /// `None` for a glob `use`, which may bind any name.
    name: Option<String>,
    lines: (u32, u32),
}

impl GoImport {
    /// The name the file calls this package by: its alias, or else the last
    /// element of its path. `goimports` writes an alias for every import
    /// whose package name is not that element. `None` for a blank or a dot
    /// import, which binds no name.
    fn binding(&self) -> Option<&str> {
        match self.alias.as_deref() {
            Some("_" | ".") => None,
            Some(alias) => Some(alias),
            None => self.path.rsplit('/').next(),
        }
    }
}

impl CallingFile {
    /// The facts of the file at `path`, parsed as `root` from `content`.
    pub(super) fn read(
        root: tree_sitter::Node,
        content: &str,
        lang: Lang,
        path: &Path,
        manifests: &Manifests,
    ) -> Self {
        let lines: Vec<&str> = content.lines().collect();
        let facts = match lang {
            Lang::Go => Facts::Go {
                package: package_clause(root, &lines),
                imports: crate::imports::imports_in_tree(root, content, lang)
                    .into_iter()
                    .map(|i| GoImport {
                        path: i.source,
                        alias: i.alias,
                    })
                    .collect(),
            },
            Lang::Rust => Facts::Rust(rust_locals(root, content, &lines, path, manifests)),
            _ => Facts::Other,
        };
        Self {
            lang,
            dir: canonical_dir(path),
            facts,
        }
    }

    /// Go: whether the file imports a package by the name `name`.
    fn imports_package_as(&self, name: &str) -> bool {
        match &self.facts {
            Facts::Go { imports, .. } => imports.iter().any(|i| i.binding() == Some(name)),
            _ => false,
        }
    }

    /// Rust: whether `name` may stand for one of the project's own types on
    /// `line` (see [`Facts::Rust`]). Any other name is a type of another
    /// crate, one the file defines, a prelude type or a generic parameter.
    fn may_alias(&self, name: &str, line: u32) -> bool {
        match &self.facts {
            Facts::Rust(locals) => locals.iter().any(|l| {
                (l.lines.0..=l.lines.1).contains(&line)
                    && l.name.as_deref().is_none_or(|n| n == name)
            }),
            _ => true,
        }
    }
}

/// Rust: whether the `use` path `source`, in the file at `path`, names the
/// project's own code: a path from `crate`, `self` or `super`, or into one
/// of the workspace's libraries.
fn is_project_path(source: &str, path: &Path, manifests: &Manifests) -> bool {
    let first = source.split("::").next().unwrap_or_default();
    matches!(first, "crate" | "self" | "super")
        || path
            .parent()
            .and_then(|dir| manifests.rust_library(dir, first))
            .is_some()
}

/// Rust: the names a file may have bound to one of the project's own
/// types (see [`Local`]): what each `use` of the project's own code binds,
/// and each `type` alias, in the module or block the item sits in.
fn rust_locals(
    root: tree_sitter::Node,
    content: &str,
    lines: &[&str],
    path: &Path,
    manifests: &Manifests,
) -> Vec<Local> {
    let mut locals = Vec::new();
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        let scope = node.parent().map(|p| {
            (
                p.start_position().row as u32 + 1,
                p.end_position().row as u32 + 1,
            )
        });
        match (node.kind(), scope) {
            ("use_declaration", Some(scope)) => {
                let imports = crate::imports::imports_in_tree(node, content, Lang::Rust);
                for import in imports {
                    if !is_project_path(&import.source, path, manifests) {
                        continue;
                    }
                    let name = if import.source.ends_with('*') {
                        None
                    } else {
                        import
                            .alias
                            .or_else(|| import.source.rsplit("::").next().map(str::to_string))
                    };
                    locals.push(Local { name, lines: scope });
                }
            }
            ("type_item", Some(scope)) => {
                if let Some(name) = node.child_by_field_name("name") {
                    locals.push(Local {
                        name: Some(node_text_simple(name, lines, NodeTextMode::Full)),
                        lines: scope,
                    });
                }
            }
            _ => {}
        }
        if cursor.goto_first_child() || cursor.goto_next_sibling() {
            continue;
        }
        loop {
            if !cursor.goto_parent() {
                return locals;
            }
            if cursor.goto_next_sibling() {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::callers::find_callers_batch;
    use crate::search::walk::{Walk, WalkConfig};
    use std::collections::HashSet;
    use Reach::{ByName, Named, Other};

    /// Every call site of the definition named `name` at `line` of `file`,
    /// among `files`, as (file, line, reach), sorted.
    fn reaches(
        files: &[(&str, &str)],
        file: &str,
        line: u32,
        name: &str,
    ) -> Vec<(String, u32, Reach)> {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for (path, source) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, source).unwrap();
        }
        let path = root.join(file);
        let content = files.iter().find(|(p, _)| *p == file).unwrap().1;
        let lang = match crate::lang::detect_file_type(&path) {
            crate::types::FileType::Code(lang) => lang,
            other => panic!("{file} is {other:?}"),
        };
        let target = Target::at(content, lang, &path, line, name)
            .unwrap_or_else(|| panic!("no {name} at {file}:{line}"));
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let names: HashSet<String> = std::iter::once(name.to_string()).collect();
        let walk = find_callers_batch(
            &names,
            Walk::new(&root, WalkConfig::default()),
            &bloom,
            None,
            |sites| {
                sites
                    .into_iter()
                    .map(|(_, m)| {
                        let file = crate::test_paths::relative(&m.path, &root);
                        (file, m.line, m.reach(&target))
                    })
                    .collect::<Vec<_>>()
            },
        )
        .unwrap();
        let mut found: Vec<(String, u32, Reach)> = walk.per_file.into_iter().flatten().collect();
        found.sort();
        found
    }

    fn rows(want: &[(&str, u32, Reach)]) -> Vec<(String, u32, Reach)> {
        let mut rows: Vec<(String, u32, Reach)> = want
            .iter()
            .map(|&(file, line, reach)| (file.to_string(), line, reach))
            .collect();
        rows.sort();
        rows
    }

    const GO_MOD: (&str, &str) = ("go.mod", "module example.com/app\n");

    /// A Go package-level function is called by its bare name in its own
    /// package, and as `p.F()` where `p` is the name the file imports its
    /// package by. A call through another package, a value or an
    /// expression, and a bare call in another package, is another `F`.
    #[test]
    fn a_go_function_is_reached_through_its_package_alone() {
        let files = [
            GO_MOD,
            ("app.go", "package app\n\nfunc New() int { return 1 }\n"),
            (
                "use.go",
                "package app\n\nimport (\n\t\"errors\"\n\tb \"example.com/app/binding\"\n)\n\n\
                 func use(v T) {\n\tNew()\n\terrors.New(\"x\")\n\tb.New()\n\tv.New()\n\tmake().New()\n}\n",
            ),
            (
                "app_test.go",
                "package app_test\n\nimport \"example.com/app\"\n\nfunc t() {\n\tapp.New()\n\tNew()\n}\n",
            ),
            (
                "binding/binding.go",
                "package binding\n\nfunc New() int { return 2 }\n\nfunc use() { New() }\n",
            ),
            (
                "cmd/plain.go",
                "package main\n\nimport \"example.com/app\"\n\nfunc a() { app.New() }\n",
            ),
            (
                "cmd/alias.go",
                "package main\n\nimport g \"example.com/app\"\n\nfunc b() { g.New(); app.New() }\n",
            ),
            (
                "cmd/dot.go",
                "package main\n\nimport . \"example.com/app\"\n\nfunc c() { New() }\n",
            ),
        ];
        assert_eq!(
            reaches(&files, "app.go", 3, "New"),
            rows(&[
                ("app_test.go", 6, Named),
                ("app_test.go", 7, Other),
                ("binding/binding.go", 5, Other),
                ("cmd/alias.go", 5, Named),
                ("cmd/alias.go", 5, Other),
                ("cmd/dot.go", 5, Named),
                ("cmd/plain.go", 5, Named),
                ("use.go", 9, Named),
                ("use.go", 10, Other),
                ("use.go", 11, Other),
                ("use.go", 12, Other),
                ("use.go", 13, Other),
            ])
        );
    }

    /// Without a `go.mod` the import path of the package is unknown, so a
    /// call through a name other than the package's own is by name only.
    /// The directory still tells a bare call in another package apart.
    #[test]
    fn a_go_function_outside_a_module_is_judged_by_its_package_name() {
        let files = [
            ("app.go", "package app\n\nfunc New() int { return 1 }\n"),
            (
                "cmd/main.go",
                "package main\n\nimport \"x/app\"\n\nfunc a() {\n\tapp.New()\n\terrors.New()\n\tNew()\n}\n",
            ),
        ];
        assert_eq!(
            reaches(&files, "app.go", 3, "New"),
            rows(&[
                ("cmd/main.go", 6, Named),
                ("cmd/main.go", 7, ByName),
                ("cmd/main.go", 8, Other),
            ])
        );
    }

    /// A Go method is never called by its bare name, nor through the name a
    /// file imports a package by. A call through the receiver of one of its
    /// type's methods names it; one through another value is by name only.
    #[test]
    fn a_go_method_is_not_reached_through_a_package() {
        let files = [
            GO_MOD,
            (
                "ctx.go",
                "package app\n\ntype Context struct{}\n\nfunc (c *Context) Set() {}\n",
            ),
            (
                "use.go",
                "package app\n\nimport \"os\"\n\nfunc (c *Context) use(h H) {\n\
                 \tc.Set()\n\th.Header().Set()\n\tos.Set()\n\tSet()\n\tContext.Set(c)\n}\n",
            ),
        ];
        assert_eq!(
            reaches(&files, "ctx.go", 5, "Set"),
            rows(&[
                ("use.go", 6, Named),
                ("use.go", 7, ByName),
                ("use.go", 8, Other),
                ("use.go", 9, Other),
                ("use.go", 10, Named),
            ])
        );
    }

    /// A function of an inherent Rust `impl T` is reached through `T`,
    /// through `Self` inside an `impl T`, or through a name the file may
    /// have bound to `T` where the call is: a `use` binds in its module or
    /// block alone. A bare call never reaches it; `Vec::new()`,
    /// `HashMap::new()` and `Other::new()` are other types'. A call through
    /// a value is by name only.
    #[test]
    fn a_rust_associated_function_is_reached_through_its_type() {
        let files = [
            (
                "src/lib.rs",
                "pub struct Engine;\nimpl Engine {\n    pub fn new() -> Self { Engine }\n}\n\
                 pub struct Other;\nimpl Other {\n    pub fn new() -> Self { Self::new() }\n}\n",
            ),
            (
                "src/a.rs",
                "use crate::Engine as Motor;\nuse std::collections::HashMap;\n\
                 fn f(x: Engine) {\n    Engine::new();\n    Other::new();\n    Vec::new();\n    \
                 HashMap::new();\n    Motor::new();\n    x.new();\n    new();\n}\n\
                 impl Engine {\n    fn g() { Self::new(); }\n}\n",
            ),
            ("src/b.rs", "use super::*;\nfn f() { Thing::new(); }\n"),
            (
                "src/c.rs",
                "type Alias = crate::Engine;\nfn f() { Alias::new(); Vec::new(); }\n",
            ),
            (
                "src/d.rs",
                "fn f() { Vec::new(); }\n#[cfg(test)]\nmod tests {\n    use super::*;\n    \
                 fn t() { Thing::new(); }\n}\n",
            ),
        ];
        assert_eq!(
            reaches(&files, "src/lib.rs", 3, "new"),
            rows(&[
                ("src/a.rs", 4, Named),
                ("src/a.rs", 5, Other),
                ("src/a.rs", 6, Other),
                ("src/a.rs", 7, Other),
                ("src/a.rs", 8, ByName),
                ("src/a.rs", 9, ByName),
                ("src/a.rs", 10, Other),
                ("src/a.rs", 13, Named),
                ("src/b.rs", 2, ByName),
                ("src/c.rs", 2, ByName),
                ("src/c.rs", 2, Other),
                ("src/d.rs", 1, Other),
                ("src/d.rs", 5, ByName),
                ("src/lib.rs", 7, Other),
            ])
        );
    }

    /// A trait's path reaches the function of a trait `impl`, so a call
    /// through another name than the type is by name only there.
    #[test]
    fn a_rust_trait_impl_function_is_reached_through_any_path() {
        let files = [(
            "src/lib.rs",
            "pub struct E;\nimpl Default for E {\n    fn default() -> Self { E }\n}\n\
             fn f() -> E { Default::default() }\nfn g() -> E { default() }\n",
        )];
        assert_eq!(
            reaches(&files, "src/lib.rs", 3, "default"),
            rows(&[("src/lib.rs", 5, ByName), ("src/lib.rs", 6, Other)])
        );
    }

    /// Python, JavaScript, TypeScript and PHP reach a method only through a
    /// receiver: a bare call is another function, except one in the class
    /// body itself, where Python runs it. A function defined inside a
    /// method is local to it, and a bare call may reach it.
    #[test]
    fn a_bare_call_never_reaches_a_method_without_an_implicit_receiver() {
        let python = [(
            "cache.py",
            "class Cache:\n    def get(self, k):\n        return k\n\n    \
             def other(self, c):\n        get(1)\n        c.get(1)\n        return self.get(1)\n\n    \
             X = get(None, 1)\n",
        )];
        assert_eq!(
            reaches(&python, "cache.py", 2, "get"),
            rows(&[
                ("cache.py", 6, Other),
                ("cache.py", 7, ByName),
                ("cache.py", 8, Named),
                ("cache.py", 10, ByName),
            ])
        );
        let nested = [(
            "nested.py",
            "class Cache:\n    def outer(self):\n        def helper():\n            return 1\n\
             \n        return helper()\n",
        )];
        assert_eq!(
            reaches(&nested, "nested.py", 3, "helper"),
            rows(&[("nested.py", 6, ByName)])
        );
        let nested_rust = [(
            "src/lib.rs",
            "pub struct S;\nimpl S {\n    pub fn outer() -> u8 {\n        fn helper() -> u8 { 1 }\n        \
             helper()\n    }\n}\n",
        )];
        assert_eq!(
            reaches(&nested_rust, "src/lib.rs", 4, "helper"),
            rows(&[("src/lib.rs", 5, ByName)])
        );
        let typescript = [(
            "e.ts",
            "class Engine {\n  run() {}\n  go(e: Engine) {\n    run();\n    e.run();\n    this.run();\n  }\n}\n",
        )];
        assert_eq!(
            reaches(&typescript, "e.ts", 2, "run"),
            rows(&[("e.ts", 4, Other), ("e.ts", 5, ByName), ("e.ts", 6, Named)])
        );
        let php = [(
            "e.php",
            "<?php\nclass Engine {\n  function run() {}\n  function go($e) {\n    run();\n    $e->run();\n    $this->run();\n  }\n}\n",
        )];
        assert_eq!(
            reaches(&php, "e.php", 3, "run"),
            rows(&[
                ("e.php", 5, Other),
                ("e.php", 6, ByName),
                ("e.php", 7, Named)
            ])
        );
    }

    /// Where a bare call may reach an inherited or enclosing member, a
    /// member is named only through its owner, compared by the owner's
    /// last segment, or through `this` inside it; every other call is by
    /// name only.
    #[test]
    fn a_member_with_an_implicit_receiver_is_named_only_through_its_owner() {
        let java = [(
            "Engine.java",
            "class Engine {\n  static void run() {}\n  void go(Engine e) {\n    run();\n    e.run();\n    \
             Engine.run();\n    this.run();\n  }\n}\n",
        )];
        assert_eq!(
            reaches(&java, "Engine.java", 2, "run"),
            rows(&[
                ("Engine.java", 4, ByName),
                ("Engine.java", 5, ByName),
                ("Engine.java", 6, Named),
                ("Engine.java", 7, Named),
            ])
        );
        let elixir = [(
            "order.ex",
            "defmodule Shop.Order do\n  def show(id), do: id\nend\n\
             defmodule Web do\n  def page(id) do\n    Order.show(id)\n    Repo.show(id)\n  end\nend\n",
        )];
        assert_eq!(
            reaches(&elixir, "order.ex", 2, "show"),
            rows(&[("order.ex", 6, Named), ("order.ex", 7, ByName)])
        );
    }

    /// A top-level definition is named by its bare name or through its
    /// module (the file's stem or directory); a call through another name
    /// or an expression is by name only.
    #[test]
    fn a_top_level_definition_is_named_bare_or_through_its_module() {
        let files = [
            ("pkg/cache.py", "def lookup(key):\n    return key\n"),
            (
                "use.py",
                "from pkg import cache\n\ndef f(o):\n    lookup(1)\n    cache.lookup(1)\n    \
                 pkg.lookup(1)\n    o.lookup(1)\n    make().lookup(1)\n",
            ),
        ];
        assert_eq!(
            reaches(&files, "pkg/cache.py", 1, "lookup"),
            rows(&[
                ("use.py", 4, Named),
                ("use.py", 5, Named),
                ("use.py", 6, Named),
                ("use.py", 7, ByName),
                ("use.py", 8, ByName),
            ])
        );
    }

    /// A call from another language is judged by the holder alone: a bare
    /// JavaScript `run()` says nothing of a Python method's receiver.
    #[test]
    fn a_call_from_another_language_is_judged_by_the_holder_alone() {
        let files = [
            ("e.py", "class Engine:\n    def run(self):\n        pass\n"),
            ("e.js", "function go() {\n  run();\n}\n"),
        ];
        assert_eq!(
            reaches(&files, "e.py", 2, "run"),
            rows(&[("e.js", 2, ByName)])
        );
    }

    /// A definition's holder is its owner, or else its module: the file's
    /// stem, its directory, and a Go package clause.
    #[test]
    fn a_target_is_held_by_its_owner_or_else_its_module() {
        let owner = |o: &str| Some(Holder::Owner(o.to_string()));
        let module = |names: &[&str]| {
            Some(Holder::Module(
                names.iter().map(|n| (*n).to_string()).collect(),
            ))
        };
        for (path, source, lang, line, name, holder) in [
            (
                "src/lib.rs",
                "pub struct E;\nimpl E { pub fn run(&self) -> u32 { 1 } }\n",
                Lang::Rust,
                2,
                "run",
                owner("E"),
            ),
            (
                "src/util.rs",
                "pub fn helper() -> u32 { 1 }\n",
                Lang::Rust,
                1,
                "helper",
                module(&["util", "src"]),
            ),
            (
                "lib/core.go",
                "package m\n\nfunc New() int { return 1 }\n",
                Lang::Go,
                3,
                "New",
                module(&["core", "lib", "m"]),
            ),
            (
                "pkg/cache.py",
                "def lookup(key):\n    return key\n",
                Lang::Python,
                1,
                "lookup",
                module(&["cache", "pkg"]),
            ),
            (
                "src/util.rs",
                "pub fn helper() -> u32 { 1 }\n",
                Lang::Rust,
                1,
                "walk",
                None,
            ),
        ] {
            assert_eq!(
                Target::at(source, lang, Path::new(path), line, name).map(|t| t.holder().clone()),
                holder,
                "{name} in {path}"
            );
        }
    }
}

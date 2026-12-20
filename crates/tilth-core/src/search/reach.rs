//! Which calls can reach a definition, by what each call's own syntax names.
//!
//! A call site is found by the name it calls, so a name that many
//! definitions share finds the calls of all of them. [`Target::reach`]
//! answers [`Reach::Other`] only where the language's lookup rules make the
//! definition unreachable from the call's text, and [`Reach::ByName`]
//! wherever they leave it open. The rules, each with the exceptions that
//! keep a call:
//!
//! - A bare call `f()`. Rust, Go, Python, JavaScript, TypeScript and PHP
//!   have no implicit receiver, so it reaches a method only through a
//!   binding of the name `f`: a Rust `use Trait::f` or `let f = T::f`, a Go
//!   method value `f := x.f`, a Python `f = x.f`, a JavaScript
//!   `const { f } = x`, a parameter. A file that mentions `f` other than as
//!   a call or a function definition keeps its bare calls, and so do a
//!   JavaScript file with a `with` statement and a Python file with a star
//!   import. In JavaScript and Python a name the file does not define is a
//!   global, which any file may set, so a bare call is ruled out only where
//!   the file defines `f` outside any type or function. PHP looks functions
//!   and methods up apart, so there a bare call never reaches a method. A
//!   Python class body runs in its class's scope: a bare call there may
//!   reach a method defined above it.
//! - Rust. A method call (`x.f()`, `self.f()`) looks through `Deref` and
//!   auto-ref, so it names no type. A path call does not deref: `Q::f()`
//!   reaches a function of an inherent `impl T` only where `Q` may be `T`.
//!   `Q` cannot be `T` when it is `Self` in another type's `impl`, a type or
//!   generic parameter the file declares, a prelude or primitive type, or a
//!   name a `use` binds to another crate; a `use` of the project's own
//!   code, a glob of it or a `type` alias may bind any name to `T`. In
//!   `a::Q::f()`, `Q` may be an associated type (`Self::Output`,
//!   `C::Builder`) or any item of `a`, so only a head outside the project
//!   (`std`, `core`, `alloc`, a `use` of another crate) rules it out. The
//!   rule holds only for an `impl` beside its type's definition: an `impl`
//!   elsewhere may name the type through an alias.
//! - Go. A package is a directory. Its import path is the module path of
//!   the nearest `go.mod` and the directory below it, or the directory
//!   below a `vendor` directory; a `replace` to a directory and a `go.work`
//!   member hold their own `go.mod`. A package-level function is reached
//!   bare in its own package or through a dot import, and as `p.F()` only
//!   where `p` is the name the file imports its package by. A method is
//!   never reached through a package: `p.M()` is ruled out where the file
//!   imports a package as `p` and uses `p` for nothing else, as a variable
//!   may shadow the import.
//! - Every other call, and a call from another language, is judged by the
//!   holder alone: named through it or the receiver inside it, by name only
//!   otherwise.

use std::collections::HashSet;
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
    name: String,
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
    /// that names no trait, beside the definition of its type.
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
        Some(Self::of(
            name,
            def,
            &lines,
            lang,
            path,
            &Manifests::default(),
        ))
    }

    /// The target `def`, a definition of `name` in the file at `path`
    /// whose text is `lines`.
    pub(super) fn of(
        name: &str,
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
                    && holder.child_by_field_name("trait").is_none()
                    && owner
                        .as_deref()
                        .is_some_and(|owner| defines_type_beside(holder, lines, owner)),
            },
            _ => Rule::Holder,
        };
        let holder = owner.map_or_else(
            || Holder::Module(module_names(path, root, lines)),
            Holder::Owner,
        );
        Self {
            name: name.to_string(),
            holder,
            rule,
            lang,
        }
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
            (Rule::Go(package), Holder::Module(_)) => self.go_function(package, form, file),
            (Rule::Go(_), Holder::Owner(owner)) => match form {
                CallForm::Bare if !file.may_bind(&self.name) => Reach::Other,
                CallForm::Member(q) if q.is_lone() && file.imports_package_as(q.head()) => {
                    Reach::Other
                }
                _ => by_owner(owner, named),
            },
            (Rule::Receiver { inherent }, Holder::Owner(owner)) => {
                if named == Some(bare(owner)) {
                    return Reach::Named;
                }
                match form {
                    // A Python class body runs in its class's scope.
                    CallForm::Bare if split_qualified(calling_function).1 == bare(owner) => {
                        Reach::ByName
                    }
                    CallForm::Bare if file.bare_call_is_local(&self.name) => Reach::Other,
                    CallForm::Receiver { path: true } | CallForm::Path(_) if *inherent => {
                        file.rust_path(form, named, line)
                    }
                    _ => Reach::ByName,
                }
            }
            (_, Holder::Owner(owner)) => by_owner(owner, named),
            (_, Holder::Module(names)) => match form {
                CallForm::Bare => Reach::Named,
                CallForm::Expression => Reach::ByName,
                CallForm::Receiver { .. } | CallForm::Path(_) | CallForm::Member(_) => {
                    match named {
                        Some(named) if !names.iter().any(|m| m == named) => Reach::ByName,
                        _ => Reach::Named,
                    }
                }
            },
        }
    }

    /// A Go package-level function (see the module docs).
    fn go_function(&self, package: &GoPackage, form: &CallForm, file: &CallingFile) -> Reach {
        let Facts::Go {
            package: calling_package,
            imports,
            ..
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
        let in_package =
            file.dir == package.dir && calling_package.as_deref() == Some(&package.name);
        match form {
            CallForm::Bare => {
                if in_package || imports_target_as(".") {
                    Reach::Named
                } else if file.may_bind(&self.name)
                    || package.import_path.is_none()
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
            CallForm::Path(q) | CallForm::Member(q) if q.is_lone() => {
                if package.import_path.is_some() {
                    if imports_target_as(q.head()) {
                        Reach::Named
                    } else {
                        Reach::Other
                    }
                } else if q.head() == package.name {
                    Reach::Named
                } else {
                    Reach::ByName
                }
            }
            // A value, a name selected from one, or an expression: a
            // package-level function is never selected from any of them.
            _ => Reach::Other,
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

/// Rust: whether the module around `item` defines a struct, enum or union
/// called `name`, so that `name` is the type's own name and no alias.
fn defines_type_beside(item: tree_sitter::Node, lines: &[&str], name: &str) -> bool {
    let Some(module) = item.parent() else {
        return false;
    };
    let mut cursor = module.walk();
    let defined = module.named_children(&mut cursor).any(|node| {
        matches!(node.kind(), "struct_item" | "enum_item" | "union_item")
            && node
                .child_by_field_name("name")
                .is_some_and(|n| node_text_simple(n, lines, NodeTextMode::Full) == name)
    });
    defined
}

/// The nodes of a function body, in the languages with no implicit
/// receiver: a definition inside one is local to it.
const FUNCTION_KINDS: &[&str] = &[
    "function_item",
    "function_signature_item",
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
    "method_signature",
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

/// The import path of the Go package in `dir`: the directory below the
/// last `vendor` directory, or else its module's path and the directory
/// below the module's root.
fn import_path(dir: &Path, manifests: &Manifests) -> Option<String> {
    let module = manifests.go_module(dir)?;
    let below: Vec<&str> = dir
        .strip_prefix(&module.root)
        .ok()?
        .components()
        .map(|part| part.as_os_str().to_str())
        .collect::<Option<_>>()?;
    Some(match below.iter().rposition(|part| *part == "vendor") {
        Some(vendor) => below[vendor + 1..].join("/"),
        None => std::iter::once(module.path.as_str())
            .chain(below)
            .collect::<Vec<_>>()
            .join("/"),
    })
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
    /// Of the names looked for, those the file mentions only as the name of
    /// a call or of a function it defines: no binding of the file may hold
    /// another holder's member under that name.
    unbound: HashSet<String>,
    /// Of the names looked for, those the file defines as a function
    /// outside any type or function.
    free: HashSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Facts {
    Go {
        /// The file's `package` clause.
        package: Option<String>,
        imports: Vec<GoImport>,
        /// The names the file imports a package by that it also uses as a
        /// value: a variable that may shadow the import.
        values: HashSet<String>,
    },
    Rust(RustNames),
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GoImport {
    path: String,
    alias: Option<String>,
}

impl GoImport {
    /// The name the file calls this package by: its alias, or else the name
    /// `goimports` assumes from the path, which it aliases every import
    /// whose package name differs from: `yaml` for `gopkg.in/yaml.v3`,
    /// `foo` for `x/go-foo/v2`. `None` for a blank or a dot import, which
    /// binds no name.
    fn binding(&self) -> Option<&str> {
        match self.alias.as_deref() {
            Some("_" | ".") => None,
            Some(alias) => Some(alias),
            None => {
                let mut parts = self.path.rsplit('/');
                let mut base = parts.next()?;
                if base
                    .strip_prefix('v')
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                {
                    base = parts.next().unwrap_or(base);
                }
                let base = base.strip_prefix("go-").unwrap_or(base);
                let end = base
                    .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .unwrap_or(base.len());
                Some(&base[..end])
            }
        }
    }
}

/// What a Rust file binds the names of types to, each where it binds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct RustNames {
    /// Names that may stand for one of the project's own types: what a
    /// `use` of the project's own code binds (any name, for a glob), and
    /// `type` aliases.
    project: Vec<Local>,
    /// Names a `use` binds to another crate's code.
    foreign: Vec<Local>,
    /// The structs, enums, unions, traits and generic parameters the file
    /// declares.
    types: HashSet<String>,
}

/// A name a Rust file binds, and the lines of the module or block it binds
/// in.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Local {
    /// `None` for a glob `use`, which may bind any name.
    name: Option<String>,
    lines: (u32, u32),
}

impl Local {
    fn binds(&self, name: &str, line: u32) -> bool {
        self.covers(line) && self.name.as_deref().is_none_or(|n| n == name)
    }

    fn names(&self, name: &str, line: u32) -> bool {
        self.covers(line) && self.name.as_deref() == Some(name)
    }

    fn covers(&self, line: u32) -> bool {
        (self.lines.0..=self.lines.1).contains(&line)
    }
}

impl RustNames {
    /// Whether `name` may stand for one of the project's own types on
    /// `line`: a `use` of the project's code or a `type` alias binds it, or
    /// a glob of the project's code may.
    fn may_be_project(&self, name: &str, line: u32) -> bool {
        self.project.iter().any(|l| l.binds(name, line))
    }

    /// Whether the type `name` on `line` is none of the project's own: a
    /// `use` binds it to another crate, the file declares it, or it is a
    /// prelude or primitive type no `use` or glob rebinds. A name bound by
    /// name shadows a glob, and a glob shadows the prelude.
    fn is_foreign_type(&self, name: &str, line: u32) -> bool {
        if self.project.iter().any(|l| l.names(name, line)) {
            return false;
        }
        self.foreign.iter().any(|l| l.names(name, line))
            || self.types.contains(name)
            || !self.may_be_project(name, line) && RUST_PRELUDE.contains(&name)
    }

    /// Whether the path head `name` on `line` leads only to code outside
    /// the project: a `use` binds it to another crate, or it is a crate of
    /// the standard library.
    fn is_foreign_module(&self, name: &str, line: u32) -> bool {
        !self.project.iter().any(|l| l.names(name, line))
            && (self.foreign.iter().any(|l| l.names(name, line)) || RUST_STD.contains(&name))
    }
}
/// The names in Rust's prelude and its primitive types: a path through one
/// that the file does not rebind is never the project's own type.
const RUST_PRELUDE: &[&str] = &[
    "Box",
    "String",
    "Vec",
    "Option",
    "Result",
    "Some",
    "None",
    "Ok",
    "Err",
    "Clone",
    "Copy",
    "Default",
    "Drop",
    "Eq",
    "Ord",
    "PartialEq",
    "PartialOrd",
    "Fn",
    "FnMut",
    "FnOnce",
    "From",
    "Into",
    "TryFrom",
    "TryInto",
    "FromIterator",
    "Iterator",
    "IntoIterator",
    "Extend",
    "DoubleEndedIterator",
    "ExactSizeIterator",
    "AsRef",
    "AsMut",
    "ToOwned",
    "ToString",
    "Send",
    "Sync",
    "Sized",
    "Unpin",
    "bool",
    "char",
    "str",
    "f32",
    "f64",
    "i8",
    "i16",
    "i32",
    "i64",
    "i128",
    "isize",
    "u8",
    "u16",
    "u32",
    "u64",
    "u128",
    "usize",
];

/// The crates of Rust's standard library, which hold no project code.
const RUST_STD: &[&str] = &["std", "core", "alloc"];

impl CallingFile {
    /// The facts of the file at `path`, parsed as `root` from `content`,
    /// about the names in `names`. `calls` holds the start byte of every
    /// called name the call query found in the file.
    pub(super) fn read(
        root: tree_sitter::Node,
        content: &str,
        lang: Lang,
        path: &Path,
        manifests: &Manifests,
        names: &HashSet<&str>,
        calls: &HashSet<usize>,
    ) -> Self {
        let lines: Vec<&str> = content.lines().collect();
        let mut facts = match lang {
            Lang::Go => Facts::Go {
                package: package_clause(root, &lines),
                imports: crate::imports::imports_in_tree(root, content, lang)
                    .into_iter()
                    .map(|i| GoImport {
                        path: i.source,
                        alias: i.alias,
                    })
                    .collect(),
                values: HashSet::new(),
            },
            Lang::Rust => Facts::Rust(RustNames::default()),
            _ => Facts::Other,
        };
        let mut scan = Scan {
            content,
            lines: &lines,
            lang,
            path,
            manifests,
            names,
            calls,
            mentioned: HashSet::new(),
            free: HashSet::new(),
            binds_any: false,
        };
        scan.run(root, &mut facts);
        let unbound = if scan.binds_any {
            HashSet::new()
        } else {
            names
                .iter()
                .filter(|n| !scan.mentioned.contains(**n))
                .map(|n| (*n).to_string())
                .collect()
        };
        Self {
            lang,
            dir: canonical_dir(path),
            facts,
            unbound,
            free: scan.free,
        }
    }

    /// Whether a binding of the file may hold a definition under `name`
    /// (see [`CallingFile::unbound`]).
    fn may_bind(&self, name: &str) -> bool {
        !self.unbound.contains(name)
    }

    /// Whether a bare call of `name` reaches a definition of the file's own
    /// scope, and so no member of a type (see the module docs).
    fn bare_call_is_local(&self, name: &str) -> bool {
        match family(self.lang) {
            Lang::Php => true,
            Lang::JavaScript | Lang::Python => !self.may_bind(name) && self.free.contains(name),
            _ => !self.may_bind(name),
        }
    }

    /// Go: whether the file imports a package by the name `name`, and uses
    /// `name` for nothing else.
    fn imports_package_as(&self, name: &str) -> bool {
        match &self.facts {
            Facts::Go {
                imports, values, ..
            } => !values.contains(name) && imports.iter().any(|i| i.binding() == Some(name)),
            _ => false,
        }
    }

    /// Rust: what a path call on `line` can be of a function of an
    /// inherent `impl` whose type it does not name: `Q::f()`, `a::Q::f()`,
    /// or `Self::f()` in the `impl` of the type `named` (see the module
    /// docs).
    fn rust_path(&self, form: &CallForm, named: Option<&str>, line: u32) -> Reach {
        let Facts::Rust(names) = &self.facts else {
            return Reach::ByName;
        };
        let foreign = match form {
            CallForm::Path(q) if q.is_lone() => names.is_foreign_type(q.head(), line),
            CallForm::Path(q) => names.is_foreign_module(q.head(), line),
            // The `impl` may name its type through an alias.
            _ => named.is_some_and(|ty| !names.may_be_project(ty, line)),
        };
        if foreign {
            Reach::Other
        } else {
            Reach::ByName
        }
    }
}

/// One pass over a calling file's tree, gathering what [`CallingFile`]
/// holds.
struct Scan<'a> {
    content: &'a str,
    lines: &'a [&'a str],
    lang: Lang,
    path: &'a Path,
    manifests: &'a Manifests,
    names: &'a HashSet<&'a str>,
    calls: &'a HashSet<usize>,
    /// The names looked for that the file mentions otherwise than as the
    /// name of a call or of a function it defines.
    mentioned: HashSet<String>,
    free: HashSet<String>,
    /// A JavaScript `with` statement or a Python star import: either may
    /// bind any name.
    binds_any: bool,
}

impl Scan<'_> {
    fn run(&mut self, root: tree_sitter::Node, facts: &mut Facts) {
        let packages: HashSet<String> = match facts {
            Facts::Go { imports, .. } => imports
                .iter()
                .filter_map(GoImport::binding)
                .map(str::to_string)
                .collect(),
            _ => HashSet::new(),
        };
        let mut cursor = root.walk();
        loop {
            let node = cursor.node();
            match facts {
                Facts::Go { values, .. } => {
                    if let Some(name) = self.go_value(node, &packages) {
                        values.insert(name);
                    }
                }
                Facts::Rust(names) => self.rust_item(node, names),
                Facts::Other => {}
            }
            match (family(self.lang), node.kind()) {
                (Lang::JavaScript, "with_statement") | (Lang::Python, "wildcard_import") => {
                    self.binds_any = true;
                }
                _ if node.child_count() == 0 => self.leaf(node),
                _ => {}
            }
            if cursor.goto_first_child() || cursor.goto_next_sibling() {
                continue;
            }
            loop {
                if !cursor.goto_parent() {
                    return;
                }
                if cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    fn text(&self, node: tree_sitter::Node) -> &str {
        self.content.get(node.byte_range()).unwrap_or_default()
    }

    /// A leaf that spells one of the names looked for: the name of a call,
    /// of a function the file defines, or else a mention.
    fn leaf(&mut self, node: tree_sitter::Node) {
        let text = self.text(node);
        if !self.names.contains(text) || self.calls.contains(&node.start_byte()) {
            return;
        }
        let text = text.to_string();
        let defined = node.parent().filter(|def| {
            FUNCTION_KINDS.contains(&def.kind()) && def.child_by_field_name("name") == Some(node)
        });
        match defined {
            Some(def) if is_free(def) => {
                self.free.insert(text);
            }
            Some(_) => {}
            None => {
                self.mentioned.insert(text);
            }
        }
    }

    /// Go: the name of a package the file imports, where `node` uses it as
    /// a value: anywhere but before `.` in a selector.
    fn go_value(&self, node: tree_sitter::Node, packages: &HashSet<String>) -> Option<String> {
        if node.kind() != "identifier" || !packages.contains(self.text(node)) {
            return None;
        }
        let selects = node.parent().is_some_and(|p| {
            p.kind() == "selector_expression" && p.child_by_field_name("operand") == Some(node)
        });
        (!selects).then(|| self.text(node).to_string())
    }

    /// Rust: what an item binds a type's name to (see [`RustNames`]).
    fn rust_item(&self, node: tree_sitter::Node, names: &mut RustNames) {
        // The lines of the module or block an item binds in.
        let scope = || {
            node.parent().map_or((0, 0), |p| {
                (
                    p.start_position().row as u32 + 1,
                    p.end_position().row as u32 + 1,
                )
            })
        };
        let named = |node: tree_sitter::Node| {
            node.child_by_field_name("name")
                .map(|n| node_text_simple(n, self.lines, NodeTextMode::Full))
        };
        match node.kind() {
            "use_declaration" => {
                let lines = scope();
                for import in crate::imports::imports_in_tree(node, self.content, Lang::Rust) {
                    let name = if import.source.ends_with('*') {
                        None
                    } else {
                        import
                            .alias
                            .or_else(|| import.source.rsplit("::").next().map(str::to_string))
                    };
                    if is_project_path(&import.source, self.path, self.manifests) {
                        names.project.push(Local { name, lines });
                    } else if name.is_some() {
                        names.foreign.push(Local { name, lines });
                    }
                }
            }
            "type_item" => names.project.push(Local {
                name: named(node),
                lines: scope(),
            }),
            "struct_item" | "enum_item" | "union_item" | "trait_item" => {
                names.types.extend(named(node));
            }
            "type_parameters" => {
                let mut cursor = node.walk();
                for param in node.named_children(&mut cursor) {
                    let name = if param.kind() == "type_identifier" {
                        Some(param)
                    } else {
                        param
                            .child_by_field_name("name")
                            .or_else(|| param.child_by_field_name("left"))
                    };
                    names
                        .types
                        .extend(name.map(|n| node_text_simple(n, self.lines, NodeTextMode::Full)));
                }
            }
            _ => {}
        }
    }
}

/// Whether the function `def` sits outside any type and any other
/// function, where a bare call anywhere in its file can reach it.
fn is_free(def: tree_sitter::Node) -> bool {
    let mut parent = def.parent();
    while let Some(p) = parent {
        let kind = p.kind();
        if FUNCTION_KINDS.contains(&kind)
            || TYPE_KINDS.contains(&kind) && !MODULE_KINDS.contains(&kind)
        {
            return false;
        }
        parent = p.parent();
    }
    true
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
    /// `HashMap::new()` and `Local::new()` are other types'. A call through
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
                 fn f(x: Engine) {\n    Engine::new();\n    Local::new();\n    Vec::new();\n    \
                 HashMap::new();\n    Motor::new();\n    x.new();\n    new();\n}\n\
                 impl Engine {\n    fn g() { Self::new(); }\n}\nstruct Local;\n",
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

    /// The project of the three callers the first rule lost: `Wrapper`
    /// derefs to `Inner`, and `Short` aliases it in another module.
    const INNER: [(&str, &str); 4] = [
        (
            "src/inner.rs",
            "pub struct Inner;\nimpl Inner {\n    pub fn fetch(&self) -> u8 { 1 }\n    \
             pub fn make() -> Inner { Inner }\n}\n",
        ),
        (
            "src/wrap.rs",
            "use std::ops::Deref;\nuse crate::inner::Inner;\npub struct Wrapper(Inner);\n\
             impl Deref for Wrapper {\n    type Target = Inner;\n    \
             fn deref(&self) -> &Inner { &self.0 }\n}\nimpl Wrapper {\n    \
             pub fn through_deref(&self) -> u8 { self.fetch() }\n    \
             pub fn by_path(&self) -> u8 { Self::fetch(self) }\n}\n",
        ),
        ("src/alias.rs", "pub type Short = crate::inner::Inner;\n"),
        (
            "src/user.rs",
            "use crate::alias;\npub fn f() -> u8 {\n    alias::Short::make().fetch()\n}\n\
             pub fn g() -> String { std::string::String::make() }\n",
        ),
    ];

    /// A method call looks through `Deref` and auto-ref, so `self.f()` and
    /// `x.f()` never name a type: `self.fetch()` in `impl Wrapper` may be
    /// `Inner`'s. A path call does not deref: `Self::fetch` there is
    /// `Wrapper`'s.
    #[test]
    fn a_rust_method_call_may_reach_another_type_by_auto_deref() {
        assert_eq!(
            reaches(&INNER, "src/inner.rs", 3, "fetch"),
            rows(&[
                ("src/user.rs", 3, ByName),
                ("src/wrap.rs", 9, ByName),
                ("src/wrap.rs", 10, Other),
            ])
        );
    }

    /// The head of `a::Q::f()` decides what `Q` can be. A head the file
    /// binds to the project's own code may lead to any of its types, an
    /// alias among them; a head in `std` leads to no project code.
    #[test]
    fn a_rust_path_through_a_project_module_may_reach_an_alias() {
        assert_eq!(
            reaches(&INNER, "src/inner.rs", 4, "make"),
            rows(&[("src/user.rs", 3, ByName), ("src/user.rs", 5, Other)])
        );
    }

    /// `Self::Output::new()` and `C::Builder::new()` go through an
    /// associated type, which may be any type; so does a path through a
    /// `mod` of the file itself. A generic parameter alone has no inherent
    /// functions, and neither has a type the file defines.
    #[test]
    fn a_rust_path_through_an_associated_type_or_own_module_may_reach_any_type() {
        let files = [
            (
                "src/lib.rs",
                "mod m;\npub struct Engine;\nimpl Engine {\n    pub fn new() -> Self { Engine }\n}\n",
            ),
            (
                "src/m.rs",
                "pub mod inner { pub use crate::Engine as Motor; }\n\
                 pub trait Make { type Output; type Builder; }\n\
                 struct Local;\n\
                 impl Make for Local {\n    type Output = crate::Engine;\n    type Builder = Local;\n    \
                 fn go() { Self::Output::new(); Self::new(); }\n}\n\
                 fn f<C: Make>() {\n    C::Builder::new();\n    C::new();\n    inner::Motor::new();\n    \
                 Local::new();\n}\n",
            ),
        ];
        assert_eq!(
            reaches(&files, "src/lib.rs", 4, "new"),
            rows(&[
                ("src/m.rs", 7, ByName),
                ("src/m.rs", 7, Other),
                ("src/m.rs", 10, ByName),
                ("src/m.rs", 11, Other),
                ("src/m.rs", 12, ByName),
                ("src/m.rs", 13, Other),
            ])
        );
    }

    /// An inherent `impl` may name its type through an alias, so `Self`
    /// there may be another type's name for the target's. A target whose
    /// own `impl` names its type through an alias is judged by its holder:
    /// its type's true name is not in the text.
    #[test]
    fn a_rust_impl_through_an_alias_may_be_the_targets_type() {
        let files = [
            (
                "src/lib.rs",
                "pub struct Engine;\nimpl Engine {\n    pub fn new() -> Self { Engine }\n}\n",
            ),
            (
                "src/a.rs",
                "type Motor = crate::Engine;\nimpl Motor {\n    fn g() -> Motor { Self::new() }\n}\n",
            ),
            (
                "src/b.rs",
                "use crate::Engine as Car;\nimpl Car {\n    pub fn build() -> u8 { 1 }\n}\n",
            ),
            ("src/c.rs", "struct Local;\nfn f() { Local::build(); }\n"),
        ];
        assert_eq!(
            reaches(&files, "src/lib.rs", 3, "new"),
            rows(&[("src/a.rs", 3, ByName)])
        );
        assert_eq!(
            reaches(&files, "src/b.rs", 3, "build"),
            rows(&[("src/c.rs", 2, ByName)])
        );
    }

    /// A bare call reaches whatever its name is bound to. Where the file
    /// binds the name otherwise than by defining it (an import, an
    /// assignment, destructuring, a parameter), the binding may hold
    /// another holder's member, so the call is by name only.
    #[test]
    fn a_bare_call_through_a_binding_may_reach_a_method() {
        let rust = [
            (
                "src/lib.rs",
                "pub struct Engine;\nimpl Engine {\n    pub fn fetch(&self) -> u8 { 1 }\n}\n\
                 impl Default for Engine {\n    fn default() -> Self { Engine }\n}\n",
            ),
            (
                "src/a.rs",
                "fn f(e: &crate::Engine) -> u8 {\n    let fetch = crate::Engine::fetch;\n    fetch(e)\n}\n",
            ),
            ("src/b.rs", "fn f() -> u8 {\n    fetch()\n}\n"),
        ];
        assert_eq!(
            reaches(&rust, "src/lib.rs", 3, "fetch"),
            rows(&[("src/a.rs", 3, ByName), ("src/b.rs", 2, Other)])
        );
        let python = [
            (
                "cache.py",
                "class Cache:\n    def get(self, k):\n        return k\n",
            ),
            (
                "use.py",
                "from cache import Cache\nget = Cache().get\n\ndef get_one():\n    return get(1)\n",
            ),
            (
                "star.py",
                "from cache import *\n\ndef get():\n    pass\n\nget()\n",
            ),
            ("own.py", "def get():\n    pass\n\nget()\n"),
            ("global.py", "def f():\n    return get(1)\n"),
        ];
        assert_eq!(
            reaches(&python, "cache.py", 2, "get"),
            rows(&[
                ("global.py", 2, ByName),
                ("own.py", 4, Other),
                ("star.py", 6, ByName),
                ("use.py", 5, ByName),
            ])
        );
        let javascript = [
            (
                "e.js",
                "class Engine {\n  run() {}\n}\nmodule.exports = Engine;\n",
            ),
            (
                "a.js",
                "function go(e) {\n  const { run } = e;\n  run();\n}\nfunction run() {}\nrun();\n",
            ),
            (
                "b.js",
                "function run() {}\nfunction go(o) {\n  with (o) {\n    run();\n  }\n}\n",
            ),
            ("c.js", "function run() {}\nrun();\n"),
        ];
        assert_eq!(
            reaches(&javascript, "e.js", 2, "run"),
            rows(&[
                ("a.js", 3, ByName),
                ("a.js", 6, ByName),
                ("b.js", 4, ByName),
                ("c.js", 2, Other),
            ])
        );
    }

    /// Go resolves an import path through the module's `vendor` directory,
    /// a nested module's own `go.mod`, or a `replace` to a directory that
    /// holds one. A package's name is its clause, whatever its directory.
    #[test]
    fn a_go_import_path_resolves_through_vendor_and_nested_modules() {
        let files = [
            GO_MOD,
            (
                "vendor/example.com/dep/dep.go",
                "package dep\n\nfunc Open() int { return 1 }\n",
            ),
            ("sub/go.mod", "module example.com/sub\n"),
            ("sub/s.go", "package s\n\nfunc Open() int { return 2 }\n"),
            (
                "lib/util.go",
                "package util\n\nfunc Open() int { return 3 }\n",
            ),
            (
                "app/app.go",
                "package app\n\nimport (\n\t\"example.com/dep\"\n\t\"example.com/sub\"\n\t\
                 \"example.com/app/lib\"\n)\n\nfunc Run() int {\n\treturn dep.Open() + s.Open() + \
                 util.Open() + lib.Open()\n}\n",
            ),
        ];
        let line = |file| reaches(&files, file, 3, "Open");
        assert_eq!(
            line("vendor/example.com/dep/dep.go"),
            rows(&[
                ("app/app.go", 10, Named),
                ("app/app.go", 10, Other),
                ("app/app.go", 10, Other),
                ("app/app.go", 10, Other),
            ])
        );
        assert_eq!(
            line("sub/s.go"),
            rows(&[
                ("app/app.go", 10, Named),
                ("app/app.go", 10, Other),
                ("app/app.go", 10, Other),
                ("app/app.go", 10, Other),
            ])
        );
        assert_eq!(
            line("lib/util.go"),
            rows(&[
                ("app/app.go", 10, Named),
                ("app/app.go", 10, Other),
                ("app/app.go", 10, Other),
                ("app/app.go", 10, Other),
            ])
        );
    }

    /// A Go method value bound to a name is called bare, and a name a file
    /// imports a package by may be shadowed by a variable, or be a field
    /// further down a selector: a method is ruled out through a package
    /// only when the name is that package in the whole file.
    #[test]
    fn a_go_method_through_a_shadowed_package_name_is_by_name() {
        let files = [
            GO_MOD,
            (
                "ctx.go",
                "package app\n\ntype Context struct{}\n\nfunc (c *Context) Set() {}\n",
            ),
            (
                "a.go",
                "package app\n\nimport \"net/http\"\n\nfunc a(c *Context) {\n\tSet := c.Set\n\tSet()\n\thttp.Set()\n}\n",
            ),
            (
                "b.go",
                "package app\n\nimport \"net/http\"\n\nfunc b(http *Context, x X) {\n\thttp.Set()\n\tx.http.Set()\n}\n",
            ),
        ];
        assert_eq!(
            reaches(&files, "ctx.go", 5, "Set"),
            rows(&[
                ("a.go", 7, ByName),
                ("a.go", 8, Other),
                ("b.go", 6, ByName),
                ("b.go", 7, ByName),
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
    /// receiver or a binding: a bare call of a name the file defines as a
    /// function outside any type is that function, except in the class
    /// body itself, where Python runs it. A function defined inside a
    /// method is local to it, and a bare call may reach it.
    #[test]
    fn a_bare_call_of_a_free_function_never_reaches_a_method() {
        let python = [(
            "cache.py",
            "class Cache:\n    def get(self, k):\n        return k\n\n    \
             def other(self, c):\n        get(1)\n        c.get(1)\n        return self.get(1)\n\n    \
             X = get(None, 1)\n\ndef get(k):\n    return k\n",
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
            "class Engine {\n  run() {}\n  go(e: Engine) {\n    run();\n    e.run();\n    this.run();\n  }\n}\n\
             function run() {}\n",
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

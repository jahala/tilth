//! How a language's files name other modules: the record each language's
//! spec holds, the references its reader gives, and the node helpers the
//! readers share.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use tree_sitter::Node;

use crate::lines::{LineRange, line_of, lines_of};
use crate::manifests::Manifests;

/// How a language's files name other modules, and which files those are.
pub(crate) struct ImportRules {
    /// How its import statements are found and read.
    pub(crate) statements: Statements,
    /// Whether an import's source, read alone, names code outside the
    /// project (`imports::is_external`). Some imports it calls external are
    /// the project's own, which only the disk tells the `resolver`.
    pub(crate) is_external: fn(&str) -> bool,
    /// The module a statement names, read from its text without the space
    /// around it and a closing `;` (`imports::extract_import_source`).
    pub(crate) source_in: fn(&str) -> String,
    /// How an import finds what it names on disk. `None` where only a build
    /// system knows.
    pub(crate) resolver: Option<Resolver>,
    /// The name an import gives a file's module, which nearly every import
    /// of the file spells.
    pub(crate) module_name: fn(&Path, &Manifests) -> Option<String>,
    /// How an import names the module around its file without the module's
    /// name. `None` for a language where every import spells one.
    pub(crate) around: Option<Around>,
    /// The packages its names are in. `None` for a language where a name
    /// says all of it (Elixir), or where only a path leads to a name.
    pub(crate) package: Option<Package>,
    /// Whether the identifier at a node, given its file's text, stands where
    /// the name of a type can: in a signature, after `extends`, before a
    /// static member. `None` for a language that reaches another file's types
    /// only by an import of that file.
    pub(crate) names_type: Option<fn(Node, &str) -> bool>,
    /// The word before an import that holds for every file of its program:
    /// C#'s `global using`.
    pub(crate) program_wide: Option<&'static str>,
    /// How a file passes on names it takes from another. `None` for a
    /// language that has no statement for it, or where tilth reads none.
    pub(crate) reexports: Option<ReExports>,
    /// The names a file, given its root and its text, gives only to items no
    /// other build package can name: one with a manifest of its own. `None`
    /// for a language whose files do not say.
    pub(crate) private_names: Option<fn(Node, &str) -> HashSet<String>>,
    /// The names, below a file's root, of the functions it declares for
    /// another file to define. An outline lists none of them. `None` for a
    /// language that has no such declaration.
    pub(crate) prototypes: Option<fn(Node) -> Vec<Node>>,
}

impl ImportRules {
    /// The rules of a language whose imports tilth does not read.
    pub(crate) const NONE: Self = Self {
        statements: Statements::None,
        is_external: |_| true,
        source_in: source_by_shape,
        resolver: None,
        module_name: module_by_stem,
        around: None,
        package: None,
        names_type: None,
        program_wide: None,
        reexports: None,
        private_names: None,
        prototypes: None,
    };
}

/// How an import names the module around its file: Rust's `super::Till`,
/// Python's `from . import till`.
pub(crate) struct Around {
    /// The directory of the files that are in the module of the file at this
    /// path. `None` for one that no file is in.
    pub(crate) holds: fn(&Path, &Manifests) -> Option<PathBuf>,
    /// Such an import has one of these in its text.
    pub(crate) words: &'static [&'static str],
}

/// The packages the names of a language are in.
pub(crate) struct Package {
    /// Those whose names the code at a node, given its file's text, can use
    /// as they stand: the one it is in, then those around that where the
    /// language looks there too. The one without a name is empty.
    pub(crate) around: fn(Node, &str) -> Vec<String>,
    /// Where the files that share one are.
    pub(crate) members: Members,
    /// What a name written out from the outermost package starts with.
    /// `None` where any name of several parts can be one.
    pub(crate) root: Option<&'static str>,
    /// Whether the definition at a node, given its file's text, may be one
    /// part of a type that other files hold the rest of.
    pub(crate) continues: fn(Node, &str) -> bool,
    /// Whether a name means a type of the package before one that an import of
    /// all of another package gives.
    pub(crate) is_before_globs: bool,
}

/// Where the files of one package are.
pub(crate) enum Members {
    /// In one directory, all of one language. An import names the package,
    /// never a file of it.
    Directory {
        /// Whether a file of the directory, by its name, holds definitions
        /// that a call in another of its files can reach.
        built: fn(&OsStr) -> bool,
    },
    /// Anywhere, in any language of the Java virtual machine.
    Jvm,
    /// Anywhere, in files of the language: a namespace, whose definition in
    /// the language's table is a `Thing::Module`.
    Namespace,
    /// Every file of the program, and nothing in a file says of which.
    Program,
}

/// How a language's files pass on names they take from others.
pub(crate) struct ReExports {
    /// Whether the file at this path passes on every name its imports bind,
    /// with no statement that says so.
    pub(crate) passes_imports: fn(&Path, &Manifests) -> bool,
    /// Whether the file at this path, with this text, can hold a statement that
    /// passes on names it does not spell. Such a file is read for any name.
    pub(crate) may_pass_all: fn(&Path, &str, &Manifests) -> bool,
    /// The names a file, given its root and its text, exports by statements
    /// that name no module, each as the `member` that is its name in the file.
    /// The one that is all the file exports is `default`.
    pub(crate) exported: fn(Node, &str) -> Vec<Binding>,
}

/// What an import statement passes on to the importers of its file.
pub(crate) enum Passes {
    Nothing,
    /// Every name it binds: Rust's `pub use`.
    Bound,
    /// These, which it binds in no other way: `export { till } from "m"`.
    Names(Vec<Binding>),
    /// What `module.exports` holds of the module.
    CommonJs(CommonJsExport),
}

/// How a language's import statements are found and read.
pub(crate) enum Statements {
    /// tilth reads none.
    None,
    /// The syntax tree holds them.
    Tree {
        /// The node kinds, or in Elixir and Ruby the words, an outline lists
        /// as imports. An include or a sourced script is none.
        outlined: &'static [&'static str],
        /// Matches the nodes that can be a statement.
        query: &'static str,
        /// The deepest level below the root a match may start at, for a
        /// grammar that allows imports only at the top of a file. `None`
        /// looks at every level.
        max_depth: Option<u32>,
        /// Adds each module a matched node names to the references. A node
        /// that is no import after all adds none.
        read: fn(Node, &str, &mut Vec<Reference>),
    },
}

impl Statements {
    /// What an outline lists as an import.
    pub(crate) fn outlined(&self) -> &'static [&'static str] {
        match self {
            Self::Tree { outlined, .. } => outlined,
            Self::None => &[],
        }
    }
}

/// How a language's imports find what they name on disk.
pub(crate) struct Resolver {
    /// What a reference in the file at this path names. `None` when that is
    /// not the project's, or not there.
    pub(crate) target: fn(&Reference, &Path, &Manifests) -> Option<Target>,
    /// Whether what uses the file of the language at this path imports it.
    pub(crate) reached_by_import: fn(&Path, &Manifests) -> bool,
    /// How an import that `target` finds nothing for is told to lead out of
    /// the project. `None` for a language where nothing tells it.
    pub(crate) outside: Option<Outside>,
}

/// How a language tells an import of another project's code from one of the
/// project's own that no file was found for.
pub(crate) struct Outside {
    /// Whose the module is that an import in the file at this path names.
    pub(crate) origin: fn(&str, &Path, &Manifests) -> Origin,
    /// The modules that the file at this path, one of any kind, shows the
    /// project to hold, as `Origin::Package` names them.
    pub(crate) held_at: fn(&Path, &Manifests) -> Vec<String>,
    /// A module is a value, which a name that no import binds can hold.
    pub(crate) is_value: bool,
}

/// Whose the module is that an import names.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Origin {
    /// It may be the project's own.
    Unknown,
    /// It comes with the language.
    Language,
    /// Another project's, unless a file shows the project to hold this module
    /// or one around it, whose name goes on with a `/`.
    Package(String),
}

/// What a reference names on disk.
pub(crate) enum Target {
    /// Files, in the order the statement names them, each for all that the
    /// import binds.
    Files(Vec<PathBuf>),
    /// Each name the import binds, with the file it is taken from: the
    /// file's module, or a name in it, which the import's words leave open.
    /// `Binding::Source` holds the names the module is reached through, with
    /// their separators.
    ByName(Vec<(PathBuf, Binding)>),
    /// A directory whose files the language builds as one, and those files,
    /// of which there is at least one.
    Package { dir: PathBuf, files: Vec<PathBuf> },
}

impl From<PathBuf> for Target {
    fn from(file: PathBuf) -> Self {
        Self::Files(vec![file])
    }
}

/// One module an import statement names.
///
/// A statement can name several modules: a Go `import ( … )` block, a Rust
/// `use a::{b, c}` group, Python's `import os, json`, a Scala
/// `import a.{b, c}`, an Elixir `alias A.{B, C}`. Each module is its own
/// `Import`, on the line that names it, and carries the lines of the
/// statement it sits in.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Import {
    /// The module as the file spells it, without an alias: `example.com/m/core`,
    /// `crate::seams::git`, `json`, `./core`, `"util.h"`. A path that starts at
    /// the file's directory by the statement's own words starts with a dot:
    /// `./u` for Ruby's `require_relative "u"`, `../u.php` for PHP's
    /// `require dirname(__DIR__) . '/u.php'`. `is_external` reads it.
    pub source: String,
    /// The 1-based line on which the statement names this module.
    pub line: u32,
    /// The 1-based first line of the statement.
    pub start_line: u32,
    /// The 1-based last line of the statement, inclusive.
    pub end_line: u32,
    /// The names the import binds in the file, in source order. Empty for an
    /// import that binds none: a side-effect `import "./x"`, Go's
    /// `import _ "m"`, a re-export `export { a } from "m"`.
    pub bindings: Vec<Binding>,
}

impl Import {
    /// The import of `source`, which `statement` names at its node `at`.
    pub(crate) fn new(statement: Node, at: Node, source: String, bindings: Vec<Binding>) -> Self {
        let lines = lines_of(statement);
        Self {
            source,
            line: line_of(at),
            start_line: lines.first(),
            end_line: lines.last(),
            bindings,
        }
    }

    /// The lines of its statement, from `start_line` to `end_line`.
    #[must_use]
    pub fn lines(&self) -> LineRange {
        LineRange::one(self.start_line).joined(LineRange::one(self.end_line))
    }
}

/// A name an import binds in the importing file, and what it stands for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Binding {
    /// `name` stands for what the import's source names: a module
    /// (`import json`, Go's `import "a/b"`, `import * as m from "m"`), or
    /// the item a path ends in (Rust's `use a::B as C` binds `C`). Python's
    /// `import a.b` binds `a`, the package the file reaches `a.b` through.
    Source {
        /// The name in the importing file.
        name: String,
    },
    /// `name` stands for `member`, a name the source module exports:
    /// `from m import a as b`, `import { a as b } from "m"`. A default
    /// import binds the member `default`.
    Member {
        /// The name in the importing file.
        name: String,
        /// Its name in the source module.
        member: String,
    },
    /// Every public name of what the source names: `from m import *`,
    /// `use m::*`, Go's `import . "m"`, a C `#include`.
    Glob,
}

impl Binding {
    pub(crate) fn source(name: &str) -> Self {
        Self::Source {
            name: name.to_string(),
        }
    }

    pub(crate) fn member(name: &str, member: &str) -> Self {
        Self::Member {
            name: name.to_string(),
            member: member.to_string(),
        }
    }

    /// Its name in the importing file. A glob spells none.
    pub(crate) fn name(&self) -> Option<&str> {
        match self {
            Self::Source { name } | Self::Member { name, .. } => Some(name),
            Self::Glob => None,
        }
    }
}

/// A Rust `mod name;`: a module whose code is in a file of its own, which
/// the declaring file makes part of its crate. By Rust's rules the file is
/// `name.rs` or `name/mod.rs` in the declaring module's directory, or the
/// one a `#[path = "…"]` attribute names. An inline `mod name { … }` is no
/// declaration of this kind.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ModDecl {
    /// The module's name as the file spells it: `engine`, `r#type`.
    pub name: String,
    /// The file a `#[path = "…"]` attribute on the declaration names, as
    /// written.
    pub path_attr: Option<String>,
    /// The inline modules (`mod a { … }`) the declaration sits in,
    /// outermost first. Empty at a file's top level.
    pub within: Vec<String>,
    /// The 1-based line on which the declaration names the module.
    pub line: u32,
}

/// One module a file names, with what resolving it to a file needs.
pub(crate) enum Reference {
    /// An import, with the Rust inline modules its statement sits in,
    /// outermost first (empty at a file's top level and in other
    /// languages), the Rust `mod` declarations beside it of the module its
    /// path starts at (one for each `#[cfg]`), and what the statement passes on.
    Import {
        import: Import,
        within: Vec<String>,
        modules: Vec<ModDecl>,
        passes: Passes,
    },
    /// A Rust `mod` declaration.
    Mod(ModDecl),
}

impl From<Import> for Reference {
    /// An import at its file's top level that passes nothing on.
    fn from(import: Import) -> Self {
        Self::Import {
            import,
            within: Vec::new(),
            modules: Vec::new(),
            passes: Passes::Nothing,
        }
    }
}

impl Reference {
    /// The import, unless this is a `mod` declaration.
    pub(crate) fn import(&self) -> Option<&Import> {
        match self {
            Self::Import { import, .. } => Some(import),
            Self::Mod(_) => None,
        }
    }

    /// The names it binds in the file.
    pub(crate) fn bound(&self) -> impl Iterator<Item = &str> {
        let (bindings, module) = match self {
            Self::Import { import, .. } => (import.bindings.as_slice(), None),
            Self::Mod(module) => (&[][..], Some(module.name.as_str())),
        };
        bindings.iter().filter_map(Binding::name).chain(module)
    }

    /// Whether it takes every name of the module around an inline one, which
    /// is in the same file: Rust's `mod tests { use super::*; }`.
    pub(crate) fn takes_all_around(&self) -> bool {
        matches!(self, Self::Import { import, within, .. }
            if !within.is_empty() && import.source == "super::*")
    }

    /// The lines of the statement or declaration.
    pub(crate) fn lines(&self) -> LineRange {
        match self {
            Self::Import { import, .. } => import.lines(),
            Self::Mod(decl) => LineRange::one(decl.line),
        }
    }

    pub(crate) fn passes(&self) -> &Passes {
        match self {
            Self::Import { passes, .. } => passes,
            Self::Mod(_) => &Passes::Nothing,
        }
    }

    pub(crate) fn into_passes(self) -> Passes {
        match self {
            Self::Import { passes, .. } => passes,
            Self::Mod(_) => Passes::Nothing,
        }
    }
}

/// What a file exports, through `module.exports`, of a module it
/// requires, ordered from least to most.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum CommonJsExport {
    /// One name: `exports.x = require("m")`, `module.exports = require("m").x`,
    /// `module.exports = { x: require("m").x }`.
    OneName,
    /// Every name the module exports, among the file's own:
    /// `module.exports = { ...require("m"), x }`,
    /// `Object.assign(module.exports, require("m"))`.
    EveryName,
    /// The module itself, so the file's exports are the module's:
    /// `module.exports = require("m")`, TypeScript's `export = require("m")`.
    Module,
}

/// The module a statement names, by the form of the statement: a Rust or PHP
/// `use`, an `import` with or without a `from`, an `export … from`, a Python
/// `from`, and a C `#include`, whose quotes or angle brackets `is_external`
/// reads. The last word of any other.
pub(crate) fn source_by_shape(statement: &str) -> String {
    if let Some(path) = after_use(statement) {
        let stem = path.split_once('{').map_or(path, |(stem, _)| stem);
        return stem.trim().trim_end_matches("::").to_string();
    }
    let source = if statement.starts_with("import") || statement.starts_with("export") {
        statement
            .split_once("from ")
            .map(|(_, source)| source)
            .or_else(|| statement.strip_prefix("import "))
            .unwrap_or_default()
            .trim()
            .trim_matches(['"', '\'', ';'])
    } else if let Some(module) = statement.strip_prefix("from ") {
        module.split_whitespace().next().unwrap_or_default()
    } else if let Some(rest) = after_include(statement) {
        header_name(rest)
    } else {
        statement.split_whitespace().last().unwrap_or(statement)
    };
    source.to_string()
}

/// What follows the `use` that `line` opens, under any visibility of Rust's:
/// `pub`, `pub(crate)`, `pub(in a::b)`.
fn after_use(line: &str) -> Option<&str> {
    let item = line.strip_prefix("pub").map_or(line, |rest| {
        let scope = rest.strip_prefix('(').and_then(|rest| rest.split_once(')'));
        scope.map_or(rest, |(_, item)| item).trim_start()
    });
    item.strip_prefix("use ")
}

/// What follows the directive when `line` opens a C `#include` or `#import`,
/// which includes a file once. `#include_next` is neither: the header it
/// names comes after this file in the build's search path, so it is never the
/// one beside it.
pub(crate) fn after_include(line: &str) -> Option<&str> {
    let directive = line.strip_prefix('#')?.trim_start_matches([' ', '\t']);
    let rest = directive
        .strip_prefix("include")
        .or_else(|| directive.strip_prefix("import"))?;
    let word_goes_on = rest.starts_with(|c: char| c == '_' || c.is_alphanumeric());
    (!word_goes_on).then_some(rest)
}

/// The header a C include names, in its quotes or angle brackets, from the
/// text after the directive. Empty for a macro, which spells none.
pub(crate) fn header_name(text: &str) -> &str {
    let line = text.trim_start().lines().next().unwrap_or_default();
    let close = match line.chars().next() {
        Some('"') => '"',
        Some('<') => '>',
        _ => return "",
    };
    line[1..]
        .find(close)
        .map_or("", |length| &line[..length + 2])
}

/// The name of a file's module where that is the file's stem.
pub(crate) fn module_by_stem(file: &Path, _: &Manifests) -> Option<String> {
    file.file_stem()?.to_str().map(str::to_string)
}

/// The name of a file's module where the file stands for its directory. Its
/// own stem (`mod`, `index`) names no one module, and nearly every big file
/// holds it as a word.
pub(crate) fn module_by_directory(file: &Path) -> Option<String> {
    file.parent()?.file_name()?.to_str().map(str::to_string)
}
/// Whether each component of `path` below `base` is the name of an entry
/// of its directory as spelled, which `exists` does not tell on a file
/// system that ignores case.
pub(crate) fn spelled_exactly(base: &Path, path: &Path) -> bool {
    path.ancestors()
        .take_while(|ancestor| *ancestor != base)
        .all(|entry| {
            let (Some(dir), Some(name)) = (entry.parent(), entry.file_name()) else {
                return false;
            };
            std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .any(|found| found.file_name() == name)
        })
}

pub(crate) fn text<'a>(node: Node, src: &'a str) -> &'a str {
    &src[node.byte_range()]
}

/// A path's text with the whitespace a formatter may put inside it removed.
pub(crate) fn compact(node: Node, src: &str) -> String {
    text(node, src).split_whitespace().collect()
}

/// A string literal's content.
pub(crate) fn unquote(node: Node, src: &str) -> String {
    text(node, src)
        .trim_matches(|c| c == '"' || c == '\'' || c == '`')
        .to_string()
}

pub(crate) fn join_path(prefix: &str, rest: &str, separator: &str) -> String {
    if prefix.is_empty() {
        rest.to_string()
    } else if rest.is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix}{separator}{rest}")
    }
}

/// The binding of the last name of a `separator`-joined path, which an
/// import of the path binds without an alias.
pub(crate) fn last_name(path: &str, separator: &str) -> Binding {
    Binding::source(path.rsplit(separator).next().unwrap_or(path))
}

/// The nodes around `node`, the nearest first.
pub(crate) fn ancestors(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    std::iter::successors(node.parent(), Node::parent)
}

/// Whether `node` is the child `parent` holds under `field`.
pub(crate) fn is_under(parent: Node, field: &str, node: Node) -> bool {
    parent.child_by_field_name(field) == Some(node)
}

/// The package of a file that declares one at most, by the first
/// `declaration` at its top: its one child that is not an annotation.
pub(crate) fn one_package(node: Node, declaration: &str, src: &str) -> Vec<String> {
    let name = declared_name(node, declaration, src);
    vec![name.unwrap_or_default()]
}

fn declared_name(node: Node, declaration: &str, src: &str) -> Option<String> {
    let root = ancestors(node).last().unwrap_or(node);
    let mut cursor = root.walk();
    let clause = root
        .named_children(&mut cursor)
        .find(|n| n.kind() == declaration)?;
    let mut cursor = clause.walk();
    let name = clause
        .named_children(&mut cursor)
        .find(|n| !n.kind().ends_with("annotation"))?;
    Some(compact(name, src))
}

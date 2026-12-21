//! Imports as data, one per module a statement names, and their resolution
//! to local file paths (the MCP layer's related-file hint, deps, callees).

use std::path::{Path, PathBuf};

use streaming_iterator::StreamingIterator;

use crate::lang::detect_file_type_with_content;
use crate::lang::outline::outline_language;
use crate::lang::treesitter::compiled_query;
use crate::manifests::Manifests;
use crate::types::{FileType, Lang};

/// The local units a code file's imports name (see
/// [`resolve_units_with_content`]), read through `cache`'s parsed tree so
/// an outlined read does not parse the file a second time. A Rust file's
/// `mod` declarations count as imports of their files. Returns empty for
/// non-code files, files with no imports, or when all imports are
/// external.
#[must_use]
pub fn resolve_related_units(file_path: &Path, cache: &crate::cache::OutlineCache) -> Vec<Unit> {
    // The path alone says whether a file is code, so a log or data file of
    // any size is never read just to find it names no imports.
    if !matches!(crate::lang::detect_file_type(file_path), FileType::Code(_)) {
        return Vec::new();
    }
    if let Some(parsed) = cache.get_or_parse(file_path) {
        let references = references_in_tree(parsed.tree.root_node(), &parsed.content, parsed.lang);
        return resolve_reference_units(file_path, parsed.lang, &references);
    }
    // The cache holds no tree for this file (no grammar, or over its size
    // cap): read it and parse here.
    let Ok(Some(content)) = crate::source::read_source(file_path) else {
        return Vec::new();
    };
    resolve_units_with_content(file_path, &content)
}

/// The local files the imports of the file at `file_path`, holding
/// `content`, resolve to, each once, in the order they are named. A Rust
/// file's `mod` declarations count as imports of their files.
#[must_use]
pub fn resolve_related_files_with_content(file_path: &Path, content: &str) -> Vec<PathBuf> {
    let FileType::Code(lang) = detect_file_type_with_content(file_path, content) else {
        return Vec::new();
    };
    resolve_references(
        file_path,
        lang,
        &references(content, lang),
        &Manifests::default(),
    )
}

/// The local units the imports of the file at `file_path`, holding
/// `content`, name, each once, in the order they are named: the same
/// imports [`resolve_related_files_with_content`] gives as files, with a
/// package named as one [`Unit`].
#[must_use]
pub fn resolve_units_with_content(file_path: &Path, content: &str) -> Vec<Unit> {
    let FileType::Code(lang) = detect_file_type_with_content(file_path, content) else {
        return Vec::new();
    };
    resolve_reference_units(file_path, lang, &references(content, lang))
}

/// The units `references` of the file at `file_path` name, each once, in
/// the order they are named.
fn resolve_reference_units(file_path: &Path, lang: Lang, references: &[Reference]) -> Vec<Unit> {
    let manifests = Manifests::default();
    first_of_each(
        references
            .iter()
            .flat_map(|reference| reference.resolve_units(file_path, lang, &manifests)),
    )
}

/// What a reader opens a local dependency as: a file, or a package, the
/// directory whose files the language builds as one. A Go import names a
/// package; every other import tilth resolves names files.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Unit {
    File(PathBuf),
    /// The package's directory.
    Package(PathBuf),
}

impl Unit {
    /// The file, or the package's directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        match self {
            Self::File(path) | Self::Package(path) => path,
        }
    }
}

/// Resolve the local imports of the file at `file_path` to existing files,
/// each once, in import order. For a caller that already holds the file's
/// imports.
#[must_use]
pub fn resolve_imports(file_path: &Path, lang: Lang, imports: &[Import]) -> Vec<PathBuf> {
    let manifests = Manifests::default();
    first_of_each(
        imports
            .iter()
            .flat_map(|import| resolve_import_within(file_path, lang, import, &[], &manifests)),
    )
}

/// The files `references` of the file at `file_path` name, each once, in
/// the order they are named.
fn resolve_references(
    file_path: &Path,
    lang: Lang,
    references: &[Reference],
    manifests: &Manifests,
) -> Vec<PathBuf> {
    first_of_each(
        references
            .iter()
            .flat_map(|reference| reference.resolve(file_path, lang, manifests)),
    )
}

/// `items` without repeats, each where it first appears.
fn first_of_each<T: PartialEq>(items: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut out = Vec::new();
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

/// The local files one import of the file at `file_path` names, empty when
/// it names none. `is_external` reads the import alone, and some imports
/// it calls external are the project's own, which only the disk tells:
/// a Python absolute import (`from pkg.mod import x`) is local when
/// `pkg/mod.py` sits where Python would look for it (see
/// `resolve_python_absolute`), a Go import when it names a package of the
/// module `go.mod` declares (see `resolve_go`), and a Rust path when it
/// starts with the name of a library of the Cargo workspace. `from pkg
/// import a, b` names the submodule `pkg/a.py` when there is one, and `pkg`
/// itself for a name that is no submodule. A Rust import resolves by the
/// module tree (see `resolve_rust_use`), read as a statement at the file's
/// top level: the inline modules around a statement are in the syntax
/// tree, which `resolve_related_files_with_content` reads.
#[must_use]
pub fn resolve_import(file_path: &Path, lang: Lang, import: &Import) -> Vec<PathBuf> {
    resolve_import_within(file_path, lang, import, &[], &Manifests::default())
}

/// [`resolve_import`] for a statement inside the Rust inline modules
/// `within`, outermost first, reading project manifests through
/// `manifests`.
fn resolve_import_within(
    file_path: &Path,
    lang: Lang,
    import: &Import,
    within: &[String],
    manifests: &Manifests,
) -> Vec<PathBuf> {
    let Some(dir) = file_path.parent() else {
        return Vec::new();
    };
    match lang {
        Lang::Rust => {
            return resolve_rust_use(file_path, &import.source, within, manifests)
                .map(|p| normalize_path(&p))
                .into_iter()
                .collect();
        }
        Lang::Go => return resolve_go(dir, &import.source, manifests),
        Lang::Python => {}
        _ if is_external(&import.source, lang) => return Vec::new(),
        _ => {}
    }
    let members: Vec<&str> = import
        .bindings
        .iter()
        .filter_map(|binding| match binding {
            Binding::Member { member, .. } if lang == Lang::Python => Some(member.as_str()),
            _ => None,
        })
        .collect();
    if members.is_empty() {
        return resolve(dir, &import.source, lang).into_iter().collect();
    }
    let mut files = Vec::new();
    let mut names_the_module = false;
    for name in members {
        // `from . import x` names `.x`; `from pkg import x` names `pkg.x`.
        let submodule = if import.source.ends_with('.') {
            format!("{}{name}", import.source)
        } else {
            format!("{}.{name}", import.source)
        };
        match resolve(dir, &submodule, lang) {
            Some(file) if !files.contains(&file) => files.push(file),
            Some(_) => {}
            None => names_the_module = true,
        }
    }
    if names_the_module {
        if let Some(file) = resolve(dir, &import.source, lang) {
            if !files.contains(&file) {
                files.push(file);
            }
        }
    }
    files
}

/// One module an import statement names.
///
/// A statement can name several modules: a Go `import ( … )` block, a Rust
/// `use a::{b, c}` group, Python's `import os, json`, a Scala
/// `import a.{b, c}`, an Elixir `alias A.{B, C}`. Each module is its own
/// `Import`, on the line that names it, and carries the lines of the
/// statement it sits in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Import {
    /// The module as the file spells it, without an alias: `example.com/m/core`,
    /// `crate::seams::git`, `json`, `./core`, `"util.h"`. `is_external` reads it.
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

/// A name an import binds in the importing file, and what it stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Binding {
    /// `name` stands for what the import's source names: a module
    /// (`import json`, Go's `import "a/b"`, `import * as m from "m"`), or
    /// the item a path ends in (Rust's `use a::B as C` binds `C`). Python's
    /// `import a.b` binds `a`, the package the file reaches `a.b` through.
    Source { name: String },
    /// `name` stands for `member`, a name the source module exports:
    /// `from m import a as b`, `import { a as b } from "m"`. A default
    /// import binds the member `default`.
    Member { name: String, member: String },
    /// Every public name of what the source names: `from m import *`,
    /// `use m::*`, Go's `import . "m"`, a C `#include`.
    Glob,
}

impl Binding {
    fn source(name: &str) -> Self {
        Self::Source {
            name: name.to_string(),
        }
    }

    fn member(name: &str, member: &str) -> Self {
        Self::Member {
            name: name.to_string(),
            member: member.to_string(),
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

/// Every `mod name;` declaration in the Rust source `content`, in source
/// order. [`extract_imports`] gives the `use` statements;
/// [`resolve_related_files_with_content`] resolves both kinds.
#[must_use]
pub fn rust_mod_declarations(content: &str) -> Vec<ModDecl> {
    references(content, Lang::Rust)
        .into_iter()
        .filter_map(|reference| match reference {
            Reference::Mod(decl) => Some(decl),
            Reference::Import { .. } => None,
        })
        .collect()
}

/// One module a file names, with what resolving it to a file needs.
pub(crate) enum Reference {
    /// An import, with the Rust inline modules its statement sits in,
    /// outermost first (empty at a file's top level and in other
    /// languages), and what the file exports of the module through
    /// `module.exports`.
    Import {
        import: Import,
        within: Vec<String>,
        exports: Option<CommonJsExport>,
    },
    /// A Rust `mod` declaration.
    Mod(ModDecl),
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

impl Reference {
    /// The local files this reference of the file at `file_path` names,
    /// reading project manifests through `manifests`.
    pub(crate) fn resolve(
        &self,
        file_path: &Path,
        lang: Lang,
        manifests: &Manifests,
    ) -> Vec<PathBuf> {
        match self {
            Self::Import { import, within, .. } => {
                resolve_import_within(file_path, lang, import, within, manifests)
            }
            Self::Mod(decl) => resolve_rust_mod(file_path, decl)
                .map(|p| normalize_path(&p))
                .into_iter()
                .collect(),
        }
    }

    /// What this reference of the file at `file_path` names, as the units
    /// a reader opens: the package a Go import names, or the files any
    /// other reference names. A package with no file the go tool builds
    /// names nothing.
    pub(crate) fn resolve_units(
        &self,
        file_path: &Path,
        lang: Lang,
        manifests: &Manifests,
    ) -> Vec<Unit> {
        if let (Self::Import { import, .. }, Lang::Go) = (self, lang) {
            return file_path
                .parent()
                .and_then(|dir| go_package(dir, &import.source, manifests))
                .filter(|package| !go_package_files(package).is_empty())
                .map(Unit::Package)
                .into_iter()
                .collect();
        }
        self.resolve(file_path, lang, manifests)
            .into_iter()
            .map(Unit::File)
            .collect()
    }

    /// The 1-based first and last lines of the statement or declaration.
    pub(crate) fn lines(&self) -> (u32, u32) {
        match self {
            Self::Import { import, .. } => (import.start_line, import.end_line),
            Self::Mod(decl) => (decl.line, decl.line),
        }
    }

    /// The names the reference binds in the file: an import's bindings, and
    /// for `mod name;` the module's name.
    pub(crate) fn bindings(&self) -> Vec<Binding> {
        match self {
            Self::Import { import, .. } => import.bindings.clone(),
            Self::Mod(decl) => vec![Binding::source(&decl.name)],
        }
    }

    /// What the file exports of the module, when it assigns the module's
    /// `require` to `module.exports` or to a property of the exports.
    pub(crate) fn commonjs_export(&self) -> Option<CommonJsExport> {
        match self {
            Self::Import { exports, .. } => *exports,
            Self::Mod(_) => None,
        }
    }
}

/// Every module `content` imports, one [`Import`] per module, in source order.
///
/// In Go, Rust, Python, JavaScript, TypeScript, Scala, Elixir, Java,
/// Kotlin, PHP, C# and Swift, statements come from the syntax tree, so an
/// import-shaped line inside a string is not one and an alias is not part
/// of a source. A JavaScript or TypeScript re-export (`export … from "m"`)
/// imports `m` too, and so does a `require("m")` call anywhere in the
/// file, unless the file declares a function `require` in a scope around
/// the call. A Rust `mod m;` is no statement; see
/// [`rust_mod_declarations`]. In C,
/// C++ and Bash, where an import is one line naming one file, each line
/// `is_import_line` accepts gives one import, its source read by
/// `extract_import_source`. A statement that does not spell its module
/// out, such as a shell `source "$dir/lib.sh"`, gives none. Languages without
/// imports tilth reads give none.
#[must_use]
pub fn extract_imports(content: &str, lang: Lang) -> Vec<Import> {
    only_imports(references(content, lang))
}

/// [`extract_imports`] over a tree the caller has already parsed from
/// `content` with `lang`'s grammar, so a caller that has one parses once.
#[must_use]
pub fn imports_in_tree(root: tree_sitter::Node, content: &str, lang: Lang) -> Vec<Import> {
    only_imports(references_in_tree(root, content, lang))
}

/// The imports among `references`.
fn only_imports(references: Vec<Reference>) -> Vec<Import> {
    references
        .into_iter()
        .filter_map(|reference| match reference {
            Reference::Import { import, .. } => Some(import),
            Reference::Mod(_) => None,
        })
        .collect()
}

/// Every module `content` names, in source order: its imports, as
/// [`extract_imports`] reads them, and in Rust its `mod` declarations.
pub(crate) fn references(content: &str, lang: Lang) -> Vec<Reference> {
    if !reads_statements_from_tree(lang) {
        return top_level(line_imports(content, lang));
    }
    let Some(language) = outline_language(lang) else {
        return Vec::new();
    };
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&language).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(content, None) else {
        return Vec::new();
    };
    references_in_tree(tree.root_node(), content, lang)
}

/// [`references`] over a tree already parsed from `content`.
fn references_in_tree(root: tree_sitter::Node, content: &str, lang: Lang) -> Vec<Reference> {
    if !reads_statements_from_tree(lang) {
        return top_level(line_imports(content, lang));
    }
    let Some(query) = statement_query(lang) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut cursor = tree_sitter::QueryCursor::new();
    // These grammars allow imports only at the top of a file, so the match
    // need not look below the root's children. A JavaScript or TypeScript
    // `require` is a call, which can sit at any depth.
    if matches!(lang, Lang::Go | Lang::Java | Lang::Kotlin) {
        cursor.set_max_start_depth(Some(1));
    }
    let mut matches = cursor.matches(query, root, content.as_bytes());
    while let Some(found) = matches.next() {
        for capture in found.captures() {
            let node = capture.node;
            if lang == Lang::Rust && node.kind() == "mod_item" {
                out.extend(rust_mod_declaration(node, content).map(Reference::Mod));
                continue;
            }
            let within = if lang == Lang::Rust {
                rust_inline_modules(node, content)
            } else {
                Vec::new()
            };
            // A `require` call's statement is the one its value flows into.
            let (statement, exports) = if node.kind() == "call_expression" {
                (require_statement(node), commonjs_export(node, content))
            } else {
                (node, None)
            };
            for (source, line, bindings) in
                statement_modules(node, content, lang).into_iter().flatten()
            {
                if source.is_empty() {
                    continue;
                }
                let import = Import {
                    source,
                    line,
                    start_line: line_of(statement),
                    end_line: last_line_of(statement),
                    bindings,
                };
                out.push(Reference::Import {
                    import,
                    within: within.clone(),
                    exports,
                });
            }
        }
    }
    out
}

/// `imports`, each at the top level of its file.
fn top_level(imports: Vec<Import>) -> Vec<Reference> {
    imports
        .into_iter()
        .map(|import| Reference::Import {
            import,
            within: Vec::new(),
            exports: None,
        })
        .collect()
}

/// The query matching the node kinds that can be an import statement in
/// `lang`, compiled on first use and kept for the life of the process.
/// Matching runs inside tree-sitter, which is faster than stepping a cursor
/// over every node from Rust. `statement_modules` then reads each candidate,
/// and drops the Elixir and JavaScript calls that are not imports. Each
/// language compiles only when a file of it is read, since compiling costs a
/// few milliseconds.
fn statement_query(lang: Lang) -> Option<&'static tree_sitter::Query> {
    let pattern = match lang {
        Lang::Go | Lang::Scala | Lang::Java | Lang::Swift => "(import_declaration) @statement",
        Lang::Rust => "[(use_declaration) (mod_item)] @statement",
        Lang::Python => {
            "[(import_statement) (import_from_statement) (future_import_statement)] @statement"
        }
        // ES statements are at the top of a module; a `require` call of
        // one string literal is wherever the code runs it.
        Lang::TypeScript | Lang::Tsx | Lang::JavaScript => {
            "(program [(import_statement) (export_statement source: (_))] @statement)
             (call_expression
               function: (identifier)
               arguments: (arguments . (string) .)) @statement"
        }
        Lang::Elixir => "(call target: (identifier)) @statement",
        Lang::Kotlin => "(import) @statement",
        Lang::Php => "(namespace_use_declaration) @statement",
        Lang::CSharp => "(using_directive) @statement",
        _ => return None,
    };
    compiled_query(&outline_language(lang)?, pattern)
}

/// Languages whose import statements are read from the syntax tree: one
/// statement can name several modules, span lines, or carry an alias or
/// modifier that is not part of the module.
fn reads_statements_from_tree(lang: Lang) -> bool {
    matches!(
        lang,
        Lang::Go
            | Lang::Rust
            | Lang::Python
            | Lang::TypeScript
            | Lang::Tsx
            | Lang::JavaScript
            | Lang::Scala
            | Lang::Elixir
            | Lang::Java
            | Lang::Kotlin
            | Lang::Php
            | Lang::CSharp
            | Lang::Swift
    )
}

/// One import per line `is_import_line` accepts.
fn line_imports(content: &str, lang: Lang) -> Vec<Import> {
    let mut out = Vec::new();
    for (index, line) in content.lines().enumerate() {
        if !is_import_line(line, lang) {
            continue;
        }
        let source = crate::lang::outline::extract_import_source(line, Some(lang));
        if source.is_empty() {
            continue;
        }
        let line = index as u32 + 1;
        out.push(Import {
            source,
            line,
            start_line: line,
            end_line: line,
            // An include, and a sourced script, make every name the file
            // declares visible.
            bindings: vec![Binding::Glob],
        });
    }
    out
}

/// One module an import statement names: its source, the line that names
/// it, and what it binds.
type Named = (String, u32, Vec<Binding>);

/// The modules an import statement names. `None` when `node` is not an
/// import statement.
fn statement_modules(node: tree_sitter::Node, src: &str, lang: Lang) -> Option<Vec<Named>> {
    let mut out = Vec::new();
    match (lang, node.kind()) {
        (Lang::Go, "import_declaration") => go_specs(node, src, &mut out),
        (Lang::Rust, "use_declaration") => {
            if let Some(tree) = node.child_by_field_name("argument") {
                rust_use_tree(tree, "", src, &mut out);
            }
        }
        (Lang::Python, "import_statement") => python_import(node, src, &mut out),
        (Lang::Python, "import_from_statement") => {
            if let Some(module) = node.child_by_field_name("module_name") {
                out.push((
                    compact(module, src),
                    line_of(module),
                    python_from_bindings(node, src),
                ));
            }
        }
        (Lang::Python, "future_import_statement") => out.push((
            "__future__".to_string(),
            line_of(node),
            python_from_bindings(node, src),
        )),
        (Lang::TypeScript | Lang::Tsx | Lang::JavaScript, "export_statement") => {
            // Only a re-export names a module: `export { x } from "m"`,
            // `export * from "m"`, `export * as ns from "m"`. It binds no
            // name in the file.
            if let Some(source) = node.child_by_field_name("source") {
                out.push((unquote(source, src), line_of(source), Vec::new()));
            }
        }
        (Lang::TypeScript | Lang::Tsx | Lang::JavaScript, "import_statement") => {
            // `import x from "m"` and `import "m"` carry the source on the
            // statement; `import x = require("m")` on its require clause.
            let source = node.child_by_field_name("source").or_else(|| {
                let mut cursor = node.walk();
                let clause = node
                    .children(&mut cursor)
                    .find(|c| c.kind() == "import_require_clause");
                clause.and_then(|c| c.child_by_field_name("source"))
            });
            if let Some(source) = source {
                out.push((
                    unquote(source, src),
                    line_of(source),
                    es_import_bindings(node, src),
                ));
            }
        }
        (Lang::TypeScript | Lang::Tsx | Lang::JavaScript, "call_expression") => {
            let source = required_module(node, src)?;
            out.push((
                unquote(source, src),
                line_of(source),
                required_bindings(node, src),
            ));
        }
        (Lang::Scala, "import_declaration") => scala_paths(node, src, &mut out),
        (Lang::Java, "import_declaration") | (Lang::Kotlin, "import") => {
            dotted_import(node, src, &mut out);
        }
        (Lang::Elixir, "call") => elixir_directive(node, src, &mut out)?,
        (Lang::Php, "namespace_use_declaration") => php_use(node, src, &mut out),
        (Lang::CSharp, "using_directive") => csharp_using(node, src, &mut out),
        (Lang::Swift, "import_declaration") => swift_import(node, src, &mut out),
        _ => return None,
    }
    Some(out)
}

/// JavaScript and TypeScript: the string literal a `require("m")` call names
/// its module by, when the call is Node's. The query matched a call of a bare
/// name with one string argument; a call of any other name, or of a
/// `require` the file declares as a function in a scope around the call, is
/// no import. A `require` bound any other way (a parameter, a variable) is
/// taken as Node's: a bundle's module wrapper and `createRequire` both bind
/// one that is.
fn required_module<'tree>(
    call: tree_sitter::Node<'tree>,
    src: &str,
) -> Option<tree_sitter::Node<'tree>> {
    let callee = call.child_by_field_name("function")?;
    if text(callee, src) != "require" || declares_require_around(call, src) {
        return None;
    }
    call.child_by_field_name("arguments")?
        .named_child(0)
        .filter(|argument| argument.kind() == "string")
}

/// Whether a block or the module around `node` declares a function named
/// `require`, which a call in it reaches instead of Node's.
fn declares_require_around(node: tree_sitter::Node, src: &str) -> bool {
    std::iter::successors(node.parent(), tree_sitter::Node::parent)
        .filter(|scope| matches!(scope.kind(), "program" | "statement_block"))
        .any(|scope| {
            let mut cursor = scope.walk();
            let declares = scope.named_children(&mut cursor).any(|declaration| {
                declaration.kind() == "function_declaration"
                    && declaration
                        .child_by_field_name("name")
                        .is_some_and(|name| text(name, src) == "require")
            });
            declares
        })
}

/// JavaScript and TypeScript: the statement a `require` call's value flows
/// into through property reads, calls, and an assignment or declaration:
/// `const { a } = require("m");`, `var b = require("m").b;`,
/// `exports.c = require("m");`, `require("m");`. It names what the file
/// takes. A call whose value goes anywhere else, such as an argument or an
/// arrow function's body, is its own statement.
fn require_statement(call: tree_sitter::Node) -> tree_sitter::Node {
    let mut node = call;
    while let Some(parent) = node.parent() {
        match parent.kind() {
            "lexical_declaration" | "variable_declaration" | "expression_statement" => {
                return parent;
            }
            "member_expression"
            | "call_expression"
            | "variable_declarator"
            | "assignment_expression" => node = parent,
            _ => break,
        }
    }
    node
}

/// JavaScript and TypeScript: what the file exports of the module a
/// `require` call loads. The call's value is followed up the tree while it
/// becomes part of a larger value: a property read off it
/// (`require("m").x`, one name), an object spreading it
/// (`{ ...require("m") }`, every name, among the object's own), an object
/// holding it as a property's value (`{ x: require("m") }`, one name), or
/// an `Object.assign` call merging it into the call's first argument, which
/// the call returns (every name). Where that value is written into the
/// exports, the file exports it: assigned to `module.exports` or by
/// TypeScript's `export =`, or merged into `module.exports` or `exports`,
/// as much as the value holds; assigned or merged into a property of the
/// exports, one name. Node exports what `module.exports` holds; `exports`
/// starts as the same object, so a name set or merged on either is
/// exported, but assigning `exports` itself exports nothing. Where the
/// value is written more than once, as in
/// `exports = module.exports = require("m")`, the most exported counts.
fn commonjs_export(call: tree_sitter::Node, src: &str) -> Option<CommonJsExport> {
    let mut value = call;
    let mut export = CommonJsExport::Module;
    let mut most = None;
    while let Some(parent) = value.parent() {
        match parent.kind() {
            "member_expression" if parent.child_by_field_name("object") == Some(value) => {
                export = export.min(CommonJsExport::OneName);
                value = parent;
            }
            "spread_element" | "pair"
                if parent.kind() == "spread_element"
                    || parent.child_by_field_name("value") == Some(value) =>
            {
                let Some(object) = parent.parent().filter(|o| o.kind() == "object") else {
                    break;
                };
                let held = if parent.kind() == "pair" {
                    CommonJsExport::OneName
                } else {
                    CommonJsExport::EveryName
                };
                export = export.min(held);
                value = object;
            }
            "arguments" => {
                let Some(assign) = parent.parent().filter(|c| is_object_assign(*c, src)) else {
                    break;
                };
                // The first argument is the object merged into, not merged.
                let Some(into) = parent.named_child(0).filter(|&first| first != value) else {
                    break;
                };
                export = export.min(CommonJsExport::EveryName);
                most = most.max(written_into(into, export, true, src));
                value = assign;
            }
            "assignment_expression" if parent.child_by_field_name("right") == Some(value) => {
                let Some(target) = parent.child_by_field_name("left") else {
                    break;
                };
                most = most.max(written_into(target, export, false, src));
                value = parent;
            }
            // TypeScript's `export = value`.
            "export_statement" if parent.child(1).is_some_and(|c| c.kind() == "=") => {
                most = most.max(Some(export));
                break;
            }
            _ => break,
        }
    }
    most
}

/// What the file exports when a value holding `export` of a module is
/// written into `target`: assigned or, with `merged`, merged by
/// `Object.assign`. Into `module.exports`, or merged into `exports`, the
/// file exports what the value holds; into a property of the exports, one
/// name; into anything else, nothing.
fn written_into(
    target: tree_sitter::Node,
    export: CommonJsExport,
    merged: bool,
    src: &str,
) -> Option<CommonJsExport> {
    let into_exports = is_module_exports(target, src)
        || (merged && target.kind() == "identifier" && text(target, src) == "exports");
    if into_exports {
        Some(export)
    } else if is_exports_property(target, src) {
        Some(CommonJsExport::OneName)
    } else {
        None
    }
}

/// Whether `call` is a call of `Object.assign`.
fn is_object_assign(call: tree_sitter::Node, src: &str) -> bool {
    call.kind() == "call_expression"
        && call
            .child_by_field_name("function")
            .filter(|f| f.kind() == "member_expression")
            .is_some_and(|f| {
                f.child_by_field_name("object")
                    .is_some_and(|o| o.kind() == "identifier" && text(o, src) == "Object")
                    && f.child_by_field_name("property")
                        .is_some_and(|p| text(p, src) == "assign")
            })
}

/// Whether `node` is `module.exports`.
fn is_module_exports(node: tree_sitter::Node, src: &str) -> bool {
    node.kind() == "member_expression"
        && node
            .child_by_field_name("object")
            .is_some_and(|o| o.kind() == "identifier" && text(o, src) == "module")
        && node
            .child_by_field_name("property")
            .is_some_and(|p| text(p, src) == "exports")
}

/// Whether `node` is a property of the exports: `exports.x`,
/// `module.exports.x`, `exports["x"]`.
fn is_exports_property(node: tree_sitter::Node, src: &str) -> bool {
    matches!(node.kind(), "member_expression" | "subscript_expression")
        && node.child_by_field_name("object").is_some_and(|o| {
            (o.kind() == "identifier" && text(o, src) == "exports") || is_module_exports(o, src)
        })
}

/// Python: `import a.b, c as d` names `a.b` and `c`, and binds `a`, the
/// package the file reaches `a.b` through, and `d`.
fn python_import(node: tree_sitter::Node, src: &str, out: &mut Vec<Named>) {
    let mut cursor = node.walk();
    for name in node.children_by_field_name("name", &mut cursor) {
        let module = name.child_by_field_name("name").unwrap_or(name);
        let source = compact(module, src);
        let bound = name.child_by_field_name("alias").map_or_else(
            || source.split('.').next().unwrap_or_default(),
            |alias| text(alias, src),
        );
        let bindings = vec![Binding::source(bound)];
        out.push((source, line_of(module), bindings));
    }
}

/// The names a Python `from m import a, b as c` binds: `a` and `c`, for
/// the members `a` and `b` of `m`. `from m import *` binds every name.
fn python_from_bindings(node: tree_sitter::Node, src: &str) -> Vec<Binding> {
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

/// JavaScript and TypeScript: the names an `import` statement binds.
/// `import d from "m"` binds the member `default`, `import { a as b }` the
/// member `a`, and `import * as ns` and `import x = require("m")` the
/// module.
fn es_import_bindings(statement: tree_sitter::Node, src: &str) -> Vec<Binding> {
    let mut bindings = Vec::new();
    let mut cursor = statement.walk();
    for clause in statement.named_children(&mut cursor) {
        let mut parts = clause.walk();
        for part in clause.named_children(&mut parts) {
            match (clause.kind(), part.kind()) {
                ("import_clause", "identifier") => {
                    bindings.push(Binding::member(text(part, src), "default"));
                }
                ("import_clause", "namespace_import") => {
                    bindings.extend(
                        part.named_child(0)
                            .map(|name| Binding::source(text(name, src))),
                    );
                }
                ("import_clause", "named_imports") => {
                    let mut specifiers = part.walk();
                    for specifier in part.named_children(&mut specifiers) {
                        let Some(name) = specifier
                            .child_by_field_name("name")
                            .filter(|_| specifier.kind() == "import_specifier")
                        else {
                            continue;
                        };
                        // `import { "a-b" as c }` names its member by a string.
                        let member = if name.kind() == "string" {
                            unquote(name, src)
                        } else {
                            text(name, src).to_string()
                        };
                        let alias = specifier.child_by_field_name("alias");
                        let local = alias.map_or(member.as_str(), |alias| text(alias, src));
                        bindings.push(Binding::member(local, &member));
                    }
                }
                ("import_require_clause", "identifier") => {
                    bindings.push(Binding::source(text(part, src)));
                }
                _ => {}
            }
        }
    }
    bindings
}

/// JavaScript and TypeScript: the names a `require("m")` call's value is
/// declared under. `const m = require("m")` binds the module;
/// `const { a, b: c } = require("m")` and `const a = require("m").a` bind
/// members of it. A value put anywhere else binds no name.
fn required_bindings(call: tree_sitter::Node, src: &str) -> Vec<Binding> {
    let read = call.parent().filter(|p| {
        p.kind() == "member_expression" && p.child_by_field_name("object") == Some(call)
    });
    let value = read.unwrap_or(call);
    let Some(pattern) = value
        .parent()
        .filter(|d| {
            d.kind() == "variable_declarator" && d.child_by_field_name("value") == Some(value)
        })
        .and_then(|declarator| declarator.child_by_field_name("name"))
    else {
        return Vec::new();
    };
    let member = read.and_then(|r| r.child_by_field_name("property"));
    match (pattern.kind(), member) {
        ("identifier", None) => vec![Binding::source(text(pattern, src))],
        ("identifier", Some(member)) => {
            vec![Binding::member(text(pattern, src), text(member, src))]
        }
        ("object_pattern", None) => {
            let mut cursor = pattern.walk();
            pattern
                .named_children(&mut cursor)
                .filter_map(|property| match property.kind() {
                    "shorthand_property_identifier_pattern" => {
                        Some(Binding::member(text(property, src), text(property, src)))
                    }
                    "pair_pattern" => {
                        let key = property.child_by_field_name("key")?;
                        let local = property
                            .child_by_field_name("value")
                            .filter(|v| v.kind() == "identifier")?;
                        Some(Binding::member(text(local, src), text(key, src)))
                    }
                    _ => None,
                })
                .collect()
        }
        _ => Vec::new(),
    }
}

/// Swift: `import A` binds the module and every public name in it;
/// `import struct A.B` binds `B` alone.
fn swift_import(node: tree_sitter::Node, src: &str, out: &mut Vec<Named>) {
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
    out.push((source, line_of(path), bindings));
}

/// Go: `import "m"` and `import ( "a"; x "b" )`, one module per spec.
fn go_specs(node: tree_sitter::Node, src: &str, out: &mut Vec<Named>) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "import_spec" => {
                if let Some(path) = child.child_by_field_name("path") {
                    let source = unquote(path, src);
                    let bindings = child.child_by_field_name("name").map_or_else(
                        || vec![Binding::source(go_package_name(&source))],
                        |name| match name.kind() {
                            "dot" => vec![Binding::Glob],
                            "blank_identifier" => Vec::new(),
                            _ => vec![Binding::source(text(name, src))],
                        },
                    );
                    out.push((source, line_of(path), bindings));
                }
            }
            "import_spec_list" => go_specs(child, src, out),
            _ => {}
        }
    }
}

/// Go: the name an import without an alias binds, by the rule `goimports`
/// writes an alias by: the path's last element, or the one before it when
/// that is a major version (`v2`), without a `go-` prefix and cut at the
/// first character no identifier holds (`yaml.v3`). Where the package
/// declares another name, `goimports` has written the alias.
fn go_package_name(path: &str) -> &str {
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

/// The binding of the last name of a `separator`-joined path, which an
/// import of the path binds without an alias.
fn last_name(path: &str, separator: &str) -> Binding {
    Binding::source(path.rsplit(separator).next().unwrap_or(path))
}

/// Rust: expand a use tree into one path per leaf. `crate::{core, seams::git}`
/// gives `crate::core` and `crate::seams::git`; `foo::{self, bar as baz}`
/// gives `foo` and `foo::bar`; a glob keeps its `*`. A leaf binds its last
/// name or its alias, a glob every public name, and `as _` none.
fn rust_use_tree(node: tree_sitter::Node, prefix: &str, src: &str, out: &mut Vec<Named>) {
    match node.kind() {
        "scoped_use_list" => {
            let path = node
                .child_by_field_name("path")
                .map(|p| compact(p, src))
                .unwrap_or_default();
            if let Some(list) = node.child_by_field_name("list") {
                rust_use_tree(list, &join_path(prefix, &path, "::"), src, out);
            }
        }
        "use_list" => {
            let mut cursor = node.walk();
            for member in node.named_children(&mut cursor) {
                rust_use_tree(member, prefix, src, out);
            }
        }
        "use_as_clause" => {
            if let Some(path) = node.child_by_field_name("path") {
                let bindings = node
                    .child_by_field_name("alias")
                    .map(|alias| text(alias, src))
                    .filter(|&alias| alias != "_")
                    .map(Binding::source)
                    .into_iter()
                    .collect();
                out.push((
                    join_path(prefix, &compact(path, src), "::"),
                    line_of(node),
                    bindings,
                ));
            }
        }
        kind if kind.ends_with("comment") => {}
        kind => {
            let source = if kind == "self" && !prefix.is_empty() {
                prefix.to_string()
            } else {
                join_path(prefix, &compact(node, src), "::")
            };
            let binding = if kind == "use_wildcard" {
                Binding::Glob
            } else {
                last_name(&source, "::")
            };
            out.push((source, line_of(node), vec![binding]));
        }
    }
}

/// Rust: the declaration a `mod_item` is when it has no body. `mod foo { … }`
/// holds its module inline and declares no file.
fn rust_mod_declaration(item: tree_sitter::Node, src: &str) -> Option<ModDecl> {
    if item.child_by_field_name("body").is_some() {
        return None;
    }
    let name = item.child_by_field_name("name")?;
    Some(ModDecl {
        name: text(name, src).to_string(),
        path_attr: rust_path_attribute(item, src),
        within: rust_inline_modules(item, src),
        line: line_of(name),
    })
}

/// Rust: the file a `#[path = "…"]` attribute above `item` names. The
/// attributes are the item's preceding siblings in tree-sitter-rust, and
/// doc comments may sit between them.
fn rust_path_attribute(item: tree_sitter::Node, src: &str) -> Option<String> {
    let mut sibling = item.prev_sibling();
    while let Some(node) = sibling {
        match node.kind() {
            "attribute_item" => {
                let value = node
                    .named_child(0)
                    .filter(|attribute| {
                        attribute
                            .named_child(0)
                            .is_some_and(|name| text(name, src) == "path")
                    })
                    .and_then(|attribute| attribute.child_by_field_name("value"))
                    .filter(|value| value.kind() == "string_literal");
                if let Some(value) = value {
                    return Some(unquote(value, src));
                }
            }
            kind if kind.ends_with("comment") => {}
            _ => return None,
        }
        sibling = node.prev_sibling();
    }
    None
}

/// Rust: the names of the inline modules `node` sits in, outermost first.
fn rust_inline_modules(node: tree_sitter::Node, src: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut ancestor = node.parent();
    while let Some(module) = ancestor {
        if module.kind() == "mod_item" {
            if let Some(name) = module.child_by_field_name("name") {
                names.push(text(name, src).to_string());
            }
        }
        ancestor = module.parent();
    }
    names.reverse();
    names
}

/// Scala: `import a.b, c.d` gives two paths; `import a.{b, c => d}` gives
/// `a.b` and `a.c`; a wildcard keeps its `_`.
fn scala_paths(node: tree_sitter::Node, src: &str, out: &mut Vec<Named>) {
    /// Close the path read so far; a path that ended in selectors or a
    /// wildcard has already given its imports.
    fn flush(path: &mut String, line: u32, selected: &mut bool, out: &mut Vec<Named>) {
        let stem = path.trim_end_matches('.');
        if !*selected && !stem.is_empty() {
            out.push((stem.to_string(), line, vec![last_name(stem, ".")]));
        }
        path.clear();
        *selected = false;
    }

    let mut path = String::new();
    let mut path_line = line_of(node);
    let mut selected = false;
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "import" => {}
            "," => flush(&mut path, path_line, &mut selected, out),
            "namespace_selectors" => {
                let stem = path.trim_end_matches('.');
                let mut members = child.walk();
                for member in child.named_children(&mut members) {
                    if !member.kind().ends_with("comment") {
                        out.push(scala_selector(stem, member, src));
                    }
                }
                selected = true;
            }
            "namespace_wildcard" | "as_renamed_identifier" => {
                out.push(scala_selector(path.trim_end_matches('.'), child, src));
                selected = true;
            }
            kind if kind.ends_with("comment") => {}
            _ => {
                if path.is_empty() {
                    path_line = line_of(child);
                }
                path.push_str(&compact(child, src));
            }
        }
    }
    flush(&mut path, path_line, &mut selected, out);
}

/// Scala: the import of one selector under `stem`: `b` binds `b`, a rename
/// `b => c` or `b as c` binds `c` and a hiding `b => _` nothing, and a
/// wildcard (`_`, `*`, `given`) every name.
fn scala_selector(stem: &str, member: tree_sitter::Node, src: &str) -> Named {
    let (name, bindings) = match member.kind() {
        "namespace_wildcard" => ("_".to_string(), vec![Binding::Glob]),
        "arrow_renamed_identifier" | "as_renamed_identifier" => {
            let name = member
                .child_by_field_name("name")
                .map(|name| compact(name, src))
                .unwrap_or_default();
            let bindings = member
                .child_by_field_name("alias")
                .filter(|alias| alias.kind() != "wildcard")
                .map(|alias| Binding::source(text(alias, src)))
                .into_iter()
                .collect();
            (name, bindings)
        }
        _ => {
            let name = compact(member, src);
            let bindings = vec![last_name(&name, ".")];
            (name, bindings)
        }
    };
    (join_path(stem, &name, "."), line_of(member), bindings)
}

/// Java and Kotlin: one dotted path per statement, a wildcard kept as `.*`.
/// `static` and an `as` alias are not part of the module. The import binds
/// the path's last name or Kotlin's alias, and a wildcard every name.
fn dotted_import(node: tree_sitter::Node, src: &str, out: &mut Vec<Named>) {
    let mut cursor = node.walk();
    let children: Vec<tree_sitter::Node> = node.children(&mut cursor).collect();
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
    out.push((source, line_of(*path), vec![binding]));
}

/// Elixir: `alias`, `import`, `use` and `require` name the module in their
/// first argument; `alias A.{B, C}` names `A.B` and `A.C`. `None` when the
/// call is none of the four. An `alias` binds the module's last name or its
/// `as:`, and an `import` every public function, unless `only:` or
/// `except:` picks some; `require` and `use` bind no name.
fn elixir_directive(node: tree_sitter::Node, src: &str, out: &mut Vec<Named>) -> Option<()> {
    let target = node.child_by_field_name("target")?;
    let directive = text(target, src);
    if target.kind() != "identifier" || !matches!(directive, "alias" | "import" | "use" | "require")
    {
        return None;
    }
    let mut cursor = node.walk();
    let arguments = node
        .children(&mut cursor)
        .find(|c| c.kind() == "arguments")?;
    let mut args = arguments.walk();
    let Some(first) = arguments
        .named_children(&mut args)
        .find(|c| !c.kind().ends_with("comment"))
    else {
        return Some(());
    };
    let option = |key: &str| {
        let mut args = arguments.walk();
        let keywords = arguments
            .named_children(&mut args)
            .find(|c| c.kind() == "keywords")?;
        let mut pairs = keywords.walk();
        let pair = keywords.named_children(&mut pairs).find(|pair| {
            pair.child_by_field_name("key")
                .is_some_and(|k| text(k, src).trim_end().trim_end_matches(':') == key)
        })?;
        pair.child_by_field_name("value")
    };
    let bindings = |module: &str| match directive {
        "alias" => vec![option("as").map_or_else(
            || last_name(module, "."),
            |alias| Binding::source(text(alias, src)),
        )],
        "import" if option("only").is_none() && option("except").is_none() => {
            vec![Binding::Glob]
        }
        _ => Vec::new(),
    };
    let group = (first.kind() == "dot")
        .then(|| first.child_by_field_name("right"))
        .flatten()
        .filter(|right| right.kind() == "tuple");
    let modules: Vec<(String, u32)> =
        if let (Some(tuple), Some(left)) = (group, first.child_by_field_name("left")) {
            let stem = compact(left, src);
            let mut members = tuple.walk();
            tuple
                .named_children(&mut members)
                .filter(|member| !member.kind().ends_with("comment"))
                .map(|member| {
                    (
                        join_path(&stem, &compact(member, src), "."),
                        line_of(member),
                    )
                })
                .collect()
        } else {
            vec![(compact(first, src), line_of(first))]
        };
    out.extend(modules.into_iter().map(|(source, line)| {
        let bound = bindings(&source);
        (source, line, bound)
    }));
    Some(())
}

/// PHP: `use A\B;`, `use A\B as C, D\E;` and the group `use A\{B, C as D};`,
/// one module per clause, its alias left out. A group's members sit under
/// its prefix. `use function` and `use const` import a function or a
/// constant by its qualified name, which is read the same way. A clause
/// binds its alias or the name's last segment.
fn php_use(node: tree_sitter::Node, src: &str, out: &mut Vec<Named>) {
    fn clause_name(clause: tree_sitter::Node) -> Option<tree_sitter::Node> {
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
    let clauses: Vec<tree_sitter::Node> = holder.named_children(&mut cursor).collect();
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
        out.push((source, line_of(clause), vec![binding]));
    }
}

/// C#: `using A.B;`, `using static A.B;` and the alias `using X = A.B;`
/// name the namespace or type `A.B`. The alias binds `X`; the others make
/// every type, or every static member, of `A.B` visible.
fn csharp_using(node: tree_sitter::Node, src: &str, out: &mut Vec<Named>) {
    let alias = node.child_by_field_name("name");
    let mut cursor = node.walk();
    let target = node
        .named_children(&mut cursor)
        .find(|c| Some(*c) != alias && !c.kind().ends_with("comment"));
    if let Some(target) = target {
        out.push((
            compact(target, src),
            line_of(target),
            vec![alias.map_or(Binding::Glob, |alias| Binding::source(text(alias, src)))],
        ));
    }
}

fn text<'a>(node: tree_sitter::Node, src: &'a str) -> &'a str {
    &src[node.byte_range()]
}

/// A path's text with the whitespace a formatter may put inside it removed.
fn compact(node: tree_sitter::Node, src: &str) -> String {
    text(node, src).split_whitespace().collect()
}

/// A string literal's content.
fn unquote(node: tree_sitter::Node, src: &str) -> String {
    text(node, src)
        .trim_matches(|c| c == '"' || c == '\'' || c == '`')
        .to_string()
}

fn join_path(prefix: &str, rest: &str, separator: &str) -> String {
    if prefix.is_empty() {
        rest.to_string()
    } else if rest.is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix}{separator}{rest}")
    }
}

fn line_of(node: tree_sitter::Node) -> u32 {
    node.start_position().row as u32 + 1
}

/// The last line a node covers; a node that ends at the start of a line
/// (after its newline) ends on the line before.
fn last_line_of(node: tree_sitter::Node) -> u32 {
    let end = node.end_position();
    if end.column == 0 && end.row > node.start_position().row {
        end.row as u32
    } else {
        end.row as u32 + 1
    }
}

#[must_use]
pub fn is_import_line(line: &str, lang: Lang) -> bool {
    let trimmed = line.trim_start();
    match lang {
        Lang::Rust => trimmed.starts_with("use "),
        Lang::TypeScript | Lang::Tsx | Lang::JavaScript => {
            trimmed.starts_with("import ") || trimmed.starts_with("import{")
        }
        Lang::Python => trimmed.starts_with("import ") || trimmed.starts_with("from "),
        Lang::Go | Lang::Java | Lang::Scala | Lang::Kotlin => trimmed.starts_with("import "),
        Lang::C | Lang::Cpp => trimmed.starts_with("#include"),
        Lang::Elixir => {
            trimmed.starts_with("alias ")
                || trimmed.starts_with("import ")
                || trimmed.starts_with("use ")
                || trimmed.starts_with("require ")
        }
        Lang::Bash => trimmed
            .strip_prefix("source")
            .or_else(|| trimmed.strip_prefix('.'))
            .is_some_and(|rest| rest.starts_with(char::is_whitespace)),
        _ => false,
    }
}

#[must_use]
pub fn is_external(source: &str, lang: Lang) -> bool {
    match lang {
        Lang::Rust => {
            !(source.starts_with("crate::")
                || source.starts_with("self::")
                || source.starts_with("super::"))
        }
        Lang::TypeScript | Lang::Tsx | Lang::JavaScript => {
            !(source.starts_with('.') || source.starts_with("@/") || source.starts_with("~/"))
        }
        // Bash: dot-relative paths are local; anything else (bare name, /abs/path) is external.
        Lang::Python | Lang::Bash => !source.starts_with('.'),
        Lang::C | Lang::Cpp => !source.starts_with('"'),
        // Elixir, Go, Java, Scala, Kotlin — can't resolve without build system knowledge.
        _ => true,
    }
}

fn resolve(dir: &Path, source: &str, lang: Lang) -> Option<PathBuf> {
    let raw = match lang {
        Lang::TypeScript | Lang::Tsx | Lang::JavaScript => resolve_js(dir, source),
        Lang::Python => resolve_python(dir, source),
        Lang::C | Lang::Cpp => resolve_c_include(dir, source),
        Lang::Bash => resolve_bash(dir, source),
        // Rust resolves by its module tree, in `resolve_rust_use` and
        // `resolve_rust_mod`, and Go by its module, in `resolve_go`.
        // Elixir, Java, etc. — module-to-file mapping requires build system
        // conventions.
        _ => None,
    };
    raw.map(|p| normalize_path(&p))
}

/// Whether `lang`'s imports resolve to local files, by `resolve`, by
/// Rust's module tree, or by Go's module. Elsewhere the mapping from a
/// module to its files lives in build-system conventions tilth does not
/// read.
pub(crate) fn resolves_imports(lang: Lang) -> bool {
    matches!(
        lang,
        Lang::Rust
            | Lang::Go
            | Lang::TypeScript
            | Lang::Tsx
            | Lang::JavaScript
            | Lang::Python
            | Lang::C
            | Lang::Cpp
            | Lang::Bash
    )
}

/// Whether an import that tilth resolves can name `file`, of `lang`. An
/// include names a C or C++ header, never a source file. A Go import names
/// a package of a module, which holds no test file.
pub(crate) fn can_be_imported(file: &Path, lang: Lang, manifests: &Manifests) -> bool {
    match lang {
        Lang::C | Lang::Cpp => file.extension().is_some_and(|e| e == "h" || e == "hpp"),
        Lang::Go => {
            file.file_name().is_some_and(is_go_package_file)
                && file
                    .parent()
                    .is_some_and(|dir| manifests.go_module(dir).is_some())
        }
        _ => resolves_imports(lang),
    }
}

/// The package `content`, of `lang`, declares, read from its syntax tree:
/// Go's `package` clause, Java's `package` declaration, Kotlin's package
/// header, or Scala's package clauses, which chain (`package a` then
/// `package b` is `a.b`). `None` when the file declares none, when a Scala
/// file holds more than one package block, or for any other language.
pub(crate) fn declared_package(content: &str, lang: Lang) -> Option<String> {
    let declaration = match lang {
        Lang::Go | Lang::Scala => "package_clause",
        Lang::Java => "package_declaration",
        Lang::Kotlin => "package_header",
        _ => return None,
    };
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&outline_language(lang)?).ok()?;
    let tree = parser.parse(content, None)?;
    let root = tree.root_node();
    let mut cursor = root.walk();
    let mut clauses = root
        .named_children(&mut cursor)
        .filter(|n| n.kind() == declaration);
    if lang != Lang::Scala {
        // The name is the declaration's one child that is not an annotation.
        let clause = clauses.next()?;
        let mut cursor = clause.walk();
        let name = clause
            .named_children(&mut cursor)
            .find(|n| !n.kind().ends_with("annotation"))?;
        return Some(compact(name, content));
    }
    let mut package = String::new();
    let mut closed = false;
    for clause in clauses {
        // A clause with a body holds its package; a clause after it
        // opens another one.
        if closed {
            return None;
        }
        let name = clause.child_by_field_name("name")?;
        package = join_path(&package, &compact(name, content), ".");
        closed = clause.child_by_field_name("body").is_some();
    }
    (!package.is_empty()).then_some(package)
}

/// Lexically collapse `.` and `..` components without touching the filesystem.
/// `dir.join("../foo")` returns a `PathBuf` containing literal `..`; without this,
/// distinct spellings of the same target file produce distinct `PathBuf`s and
/// downstream callers (dedup loops, `HashMap` keys) treat them as different files.
pub(crate) fn normalize_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                let pop_ok = matches!(
                    out.components().next_back(),
                    Some(Component::Normal(_) | Component::Prefix(_))
                );
                if pop_ok {
                    out.pop();
                } else {
                    out.push(comp);
                }
            }
            _ => out.push(comp),
        }
    }
    out
}

// --- Rust ---

/// The file a Rust `use` path in `file` names, by Rust's module tree, for
/// a statement inside the inline modules `within`. `self` is the module the
/// statement sits in, whose child modules live in its `module_scope`, and
/// each `super` is one directory up. `crate::` paths start at the nearest
/// `src/`. Any other path names another crate: one of the project's own
/// libraries (see `resolve_rust_library`), or another project's.
fn resolve_rust_use(
    file: &Path,
    source: &str,
    within: &[String],
    manifests: &Manifests,
) -> Option<PathBuf> {
    if let Some(rest) = source.strip_prefix("crate::") {
        return try_rust_path(find_src_ancestor(file.parent()?)?, rest);
    }
    if !(source.starts_with("self::") || source.starts_with("super::")) {
        return resolve_rust_library(file, source, manifests);
    }
    let mut base = module_scope(file, within)?;
    let mut rest = source.strip_prefix("self::").unwrap_or(source);
    while let Some(after) = rest.strip_prefix("super::") {
        base = base.parent()?.to_path_buf();
        rest = after;
    }
    try_rust_path(&base, rest)
}

/// The file a path into one of the project's own libraries names, from
/// `file`: `app_core::error::Failure` in a workspace whose member `app-core`
/// has a library. Its modules hang off the library's root file as a crate
/// root's do; a name that is no module, such as an item the root defines or
/// re-exports, is the root file's.
fn resolve_rust_library(file: &Path, source: &str, manifests: &Manifests) -> Option<PathBuf> {
    let (name, rest) = source.split_once("::").unwrap_or((source, ""));
    let root = manifests.rust_library(file.parent()?, name)?;
    let module = root
        .parent()
        .filter(|_| !rest.is_empty())
        .and_then(|dir| try_rust_path(dir, rest));
    Some(module.unwrap_or(root))
}

/// The file a `mod` declaration in `file` names: `name.rs` or
/// `name/mod.rs` in the declaring module's `module_scope`. A `#[path]`
/// names its file relative to the declaring file's directory, or, inside
/// inline modules, relative to theirs.
fn resolve_rust_mod(file: &Path, decl: &ModDecl) -> Option<PathBuf> {
    let scope = module_scope(file, &decl.within)?;
    match &decl.path_attr {
        Some(path) => {
            let base = if decl.within.is_empty() {
                file.parent()?
            } else {
                &scope
            };
            let file = base.join(path);
            file.is_file().then_some(file)
        }
        None => try_rust_module(&scope.join(decl.name.trim_start_matches("r#"))),
    }
}

/// The directory holding the files of the child modules of the module
/// that the inline modules `within` (outermost first) make inside `file`:
/// `file`'s `module_dir`, one level down for each inline module.
fn module_scope(file: &Path, within: &[String]) -> Option<PathBuf> {
    Some(
        within
            .iter()
            .fold(module_dir(file)?, |dir, module| dir.join(module)),
    )
}

/// The directory holding the files of the modules `file` declares: a
/// crate root's or a `mod.rs`'s own directory, and for any other `x.rs`
/// the directory `x/` beside it.
fn module_dir(file: &Path) -> Option<PathBuf> {
    let dir = file.parent()?;
    if file.file_name().is_some_and(|name| name == "mod.rs") || is_crate_root(file) {
        Some(dir.to_path_buf())
    } else {
        Some(dir.join(file.file_stem()?))
    }
}

/// Whether `file` is a crate root by Cargo's conventions: a `main.rs` or
/// `lib.rs`, a package's `build.rs`, or a file directly in a package's
/// `src/bin`, `tests`, `examples` or `benches`.
fn is_crate_root(file: &Path) -> bool {
    let (Some(name), Some(dir)) = (file.file_name(), file.parent()) else {
        return false;
    };
    if name == "main.rs" || name == "lib.rs" {
        return true;
    }
    let package = if name == "build.rs" {
        Some(dir)
    } else {
        match dir.file_name().and_then(|n| n.to_str()) {
            Some("tests" | "examples" | "benches") => dir.parent(),
            Some("bin") => dir
                .parent()
                .filter(|src| src.file_name().is_some_and(|n| n == "src"))
                .and_then(Path::parent),
            _ => None,
        }
    };
    package.is_some_and(|package| package.join("Cargo.toml").is_file())
}

/// Try progressively shorter paths until one resolves.
/// `cache::OutlineCache` → try cache/OutlineCache.rs (no) → cache.rs (yes).
/// `read::imports` → try read/imports.rs (yes) → stop.
/// A module's name is spelled exactly: on a file system that ignores case,
/// `OutlineCache.rs` would otherwise find `outlinecache.rs`.
fn try_rust_path(base: &Path, rest: &str) -> Option<PathBuf> {
    let segments: Vec<&str> = rest.split("::").collect();
    for len in (1..=segments.len()).rev() {
        let rel: PathBuf = segments[..len].iter().collect();
        if let Some(found) = try_rust_module(&base.join(&rel)) {
            if spelled_exactly(base, &found) {
                return Some(found);
            }
        }
    }
    None
}

/// Whether each component of `path` below `base` is the name of an entry
/// of its directory as spelled, which `exists` does not tell on a file
/// system that ignores case.
fn spelled_exactly(base: &Path, path: &Path) -> bool {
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

fn try_rust_module(base: &Path) -> Option<PathBuf> {
    let with_rs = base.with_extension("rs");
    if with_rs.exists() {
        return Some(with_rs);
    }
    let mod_rs = base.join("mod.rs");
    if mod_rs.exists() {
        return Some(mod_rs);
    }
    None
}

fn find_src_ancestor(start: &Path) -> Option<&Path> {
    let mut current = start;
    loop {
        if current.file_name().and_then(|n| n.to_str()) == Some("src") {
            return Some(current);
        }
        current = current.parent()?;
    }
}

// --- JS/TS ---

fn resolve_js(dir: &Path, source: &str) -> Option<PathBuf> {
    let base = dir.join(source);
    // Try with extensions
    for ext in &[".ts", ".tsx", ".js", ".jsx"] {
        let mut candidate = base.clone().into_os_string();
        candidate.push(ext);
        let candidate = PathBuf::from(candidate);
        if candidate.exists() {
            return Some(candidate);
        }
    }
    // Already has extension
    if base.exists() && base.is_file() {
        return Some(base);
    }
    if let Some(source) = typescript_source(&base) {
        return Some(source);
    }
    // Index files
    for name in &["index.ts", "index.tsx", "index.js", "index.jsx"] {
        let candidate = base.join(name);
        if candidate.exists() {
            return Some(candidate);
        }
    }
    None
}

/// The TypeScript source that `base`, a JavaScript file that is not there,
/// is the output of. TypeScript keeps a relative specifier as written, so
/// an ES module source names `./types.js` for `types.ts`. By the
/// compiler's resolution rule, `.js` is looked for as `.ts`, `.tsx` and
/// `.d.ts`; `.jsx` as `.tsx`, `.ts` and `.d.ts`; `.mjs` as `.mts` and
/// `.d.mts`; `.cjs` as `.cts` and `.d.cts`.
fn typescript_source(base: &Path) -> Option<PathBuf> {
    let sources: &[&str] = match base.extension()?.to_str()? {
        "js" => &["ts", "tsx", "d.ts"],
        "jsx" => &["tsx", "ts", "d.ts"],
        "mjs" => &["mts", "d.mts"],
        "cjs" => &["cts", "d.cts"],
        _ => return None,
    };
    sources
        .iter()
        .map(|extension| base.with_extension(extension))
        .find(|candidate| candidate.is_file())
}

// --- Go ---

/// The files of the package a Go import names, from a file in `dir` (see
/// `go_package`).
fn resolve_go(dir: &Path, source: &str, manifests: &Manifests) -> Vec<PathBuf> {
    go_package(dir, source, manifests).map_or_else(Vec::new, |package| go_package_files(&package))
}

/// The directory of the package a Go import names, from a file in `dir`:
/// when the import path is the path of the module `dir` belongs to, or
/// starts with it and a `/`, the package is the rest of the path under the
/// module's root. Any other import names another module's package.
fn go_package(dir: &Path, source: &str, manifests: &Manifests) -> Option<PathBuf> {
    let module = manifests.go_module(dir)?;
    let package = match source.strip_prefix(module.path.as_str())? {
        "" => module.root.clone(),
        rest => module.root.join(rest.strip_prefix('/')?),
    };
    Some(normalize_path(&package))
}

/// The files the go tool builds into the package in `dir`, sorted: each
/// `.go` file but the tests (see `is_go_package_file`).
fn go_package_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| is_go_package_file(&entry.file_name()))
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
fn is_go_package_file(name: &std::ffi::OsStr) -> bool {
    Path::new(name).extension().is_some_and(|e| e == "go")
        && name
            .to_str()
            .is_some_and(|name| !name.ends_with("_test.go") && !name.starts_with(['_', '.']))
}

// --- Python ---

fn resolve_python(dir: &Path, source: &str) -> Option<PathBuf> {
    let dots = source.bytes().take_while(|&b| b == b'.').count();
    if dots == 0 {
        return resolve_python_absolute(dir, source);
    }
    // Each dot beyond the first goes up one directory.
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
    let rel = module_part.replace('.', "/");
    let as_file = base.join(format!("{rel}.py"));
    if as_file.exists() {
        return Some(as_file);
    }
    let as_pkg = base.join(&rel).join("__init__.py");
    if as_pkg.exists() {
        return Some(as_pkg);
    }
    None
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
fn resolve_python_absolute(dir: &Path, source: &str) -> Option<PathBuf> {
    const ROOT_MARKERS: [&str; 4] = [".git", "pyproject.toml", "setup.py", "setup.cfg"];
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
            let as_file = base.join(&rel).with_extension("py");
            if as_file.is_file() {
                return Some(as_file);
            }
            let as_pkg = base.join(&rel).join("__init__.py");
            as_pkg.is_file().then_some(as_pkg)
        })
}

// --- C/C++ ---

fn resolve_c_include(dir: &Path, source: &str) -> Option<PathBuf> {
    let clean = source.trim_matches('"');
    let candidate = dir.join(clean);
    if candidate.exists() {
        Some(candidate)
    } else {
        None
    }
}

// --- Bash ---

fn resolve_bash(dir: &Path, source: &str) -> Option<PathBuf> {
    // Only resolve literal relative paths — no extension inference. A single
    // metadata() stat avoids the exists()+is_file() two-call TOCTOU; resolution
    // is best-effort, so a stale result only ever costs a related-file hint.
    let candidate = dir.join(source);
    std::fs::metadata(&candidate)
        .is_ok_and(|m| m.is_file())
        .then_some(candidate)
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: tests read the files they check directly"
)]
mod tests {
    use super::*;
    use std::fs;

    /// A pipe names no imports, and looking for them never blocks on one
    /// that has no writer, whether its name says code or not.
    #[cfg(unix)]
    #[test]
    fn a_pipe_never_blocks_the_imports_lookup() {
        use crate::test_readers::{make_pipe, unless_blocked_on};
        let dir = tempfile::tempdir().unwrap();
        for name in ["main.rs", "server.log"] {
            let pipe = dir.path().join(name);
            make_pipe(&pipe);
            let cache = crate::cache::OutlineCache::new();
            let related = unless_blocked_on(&pipe, || resolve_related_units(&pipe, &cache));
            assert_eq!(
                related.expect("the imports lookup blocked on a pipe"),
                Vec::<Unit>::new(),
                "{name}"
            );
        }
    }

    /// A Scala package block holds its package, and a file of two blocks
    /// is in no one package. A file that declares none is in none.
    #[test]
    fn a_file_declares_at_most_one_package() {
        let package = |content: &str, lang| declared_package(content, lang);
        assert_eq!(
            package("package a.b {\n  object X\n}\n", Lang::Scala).as_deref(),
            Some("a.b")
        );
        assert_eq!(
            package(
                "package a { object X }\npackage b { object Y }\n",
                Lang::Scala
            ),
            None
        );
        assert_eq!(package("class X {}\n", Lang::Java), None);
        assert_eq!(package("fun x() = 1\n", Lang::Kotlin), None);
        assert_eq!(package("pub mod a {}\n", Lang::Rust), None);
    }

    #[test]
    fn every_tree_read_language_has_a_compiled_statement_query() {
        for lang in [
            Lang::Go,
            Lang::Rust,
            Lang::Python,
            Lang::TypeScript,
            Lang::Tsx,
            Lang::JavaScript,
            Lang::Scala,
            Lang::Elixir,
            Lang::Java,
            Lang::Kotlin,
            Lang::Php,
            Lang::CSharp,
            Lang::Swift,
        ] {
            assert!(reads_statements_from_tree(lang), "{lang:?}");
            assert!(statement_query(lang).is_some(), "{lang:?}");
        }
    }

    /// The files `rel` (a file under `root`) imports, relative to `root`.
    fn related(root: &Path, rel: &str) -> Vec<String> {
        let file = root.join(rel);
        let content = fs::read_to_string(&file).unwrap();
        resolve_related_files_with_content(&file, &content)
            .iter()
            .map(|p| crate::test_paths::relative(p, root))
            .collect()
    }

    fn write_tree(root: &Path, files: &[(&str, &str)]) {
        for (rel, content) in files {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
    }

    /// `from pkg import mod` imports the submodule `pkg/mod.py` when there
    /// is one, and a name from `pkg/__init__.py` otherwise.
    #[test]
    fn python_from_import_resolves_submodules() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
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

    /// Python 3 puts a script's directory on the path, and for a module in
    /// a package the directory above its top package; a package's own
    /// directory is never on it. So `import json` in a package module is the
    /// standard library even beside a `json.py`, while a script imports its
    /// neighbour. Without a project root, the search stops there instead of
    /// climbing to `/`.
    #[test]
    fn python_absolute_imports_search_where_python_does() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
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

    fn sources(content: &str, lang: Lang) -> Vec<String> {
        extract_imports(content, lang)
            .into_iter()
            .map(|i| i.source)
            .collect()
    }

    #[test]
    fn import_shaped_text_in_a_string_is_not_an_import() {
        let python = "DOC = \"\"\"\nimport not_a_module\n\"\"\"\nimport real\n";
        assert_eq!(sources(python, Lang::Python), ["real"]);
    }

    #[test]
    fn rust_use_trees_expand_to_leaf_paths() {
        let rust = "use foo::{self, bar as baz, *};\nuse x::*;\nfn f() {\n    use inner::q;\n}\n";
        assert_eq!(
            sources(rust, Lang::Rust),
            ["foo", "foo::bar", "foo::*", "x::*", "inner::q"]
        );
    }

    #[test]
    fn line_languages_give_one_import_per_line() {
        let bash = "source ./lib.sh\nsource \"$DIR/x.sh\"\n";
        assert_eq!(sources(bash, Lang::Bash), ["./lib.sh"]);
        let c = "#include \"util.h\"\n#include <stdio.h>\n";
        assert_eq!(sources(c, Lang::C), ["\"util.h\"", "<stdio.h>"]);
    }

    /// Java's `static` and Kotlin's `as` are not part of the module. Read off
    /// the line, the source was `static a.b.D.e` or `a.b.D as E`.
    #[test]
    fn java_and_kotlin_imports_name_the_module_alone() {
        let java = "import a.b.C;\nimport static a.b.D.e;\nimport a.*;\nclass X {}\n";
        assert_eq!(sources(java, Lang::Java), ["a.b.C", "a.b.D.e", "a.*"]);
        let kotlin = "import a.b.C\nimport a.b.*\nimport a.b.D as E\n";
        assert_eq!(sources(kotlin, Lang::Kotlin), ["a.b.C", "a.b.*", "a.b.D"]);
    }

    /// A Rust `use` group names one module per member, and each one that is
    /// local resolves to its own file. Read off the line as one source, the
    /// group was `crate` and resolved to nothing.
    #[test]
    fn rust_use_group_resolves_every_member() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(src.join("seams")).unwrap();
        fs::write(src.join("core.rs"), "").unwrap();
        fs::write(src.join("seams/git.rs"), "").unwrap();
        let content = "use crate::{core, seams::git};\nuse std::fs;\n";
        let related = resolve_related_files_with_content(&src.join("main.rs"), content);
        assert_eq!(related, [src.join("core.rs"), src.join("seams/git.rs")]);
    }

    /// A bodiless `mod` declares a module whose code is in a file of its
    /// own, so it imports that file. A crate root (`main.rs`, `lib.rs`, a
    /// target Cargo finds by its place in a package) and a `mod.rs` hold
    /// their modules beside them; any other `x.rs` holds them under `x/`.
    /// `#[path]` names the file, and an inline module adds its name to the
    /// directory. Matching `use` alone, a crate that reaches its modules by
    /// `mod` and paths imported nothing.
    #[test]
    fn rust_mod_declarations_import_their_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write_tree(
            &root,
            &[
                ("Cargo.toml", "[package]\nname = \"m\"\n"),
                (
                    "src/main.rs",
                    "mod foo;\npub mod bar;\n/// Doc.\n#[cfg(unix)]\n#[path = \"sys/unix.rs\"]\nmod sys;\nmod inline {\n    fn f() {}\n}\nmod outer {\n    pub(crate) mod nested;\n}\nmod missing;\nfn main() {}\n",
                ),
                ("src/foo.rs", "mod child;\n"),
                ("src/foo/child.rs", ""),
                ("src/child.rs", ""),
                ("src/bar/mod.rs", "mod baz;\n"),
                ("src/bar/baz.rs", ""),
                ("src/sys/unix.rs", ""),
                ("src/sys.rs", ""),
                ("src/inline.rs", ""),
                ("src/outer/nested.rs", ""),
                ("tests/it.rs", "mod common;\n"),
                ("tests/common/mod.rs", ""),
            ],
        );
        assert_eq!(
            related(&root, "src/main.rs"),
            [
                "src/foo.rs",
                "src/bar/mod.rs",
                "src/sys/unix.rs",
                "src/outer/nested.rs"
            ]
        );
        assert_eq!(related(&root, "src/foo.rs"), ["src/foo/child.rs"]);
        assert_eq!(related(&root, "src/bar/mod.rs"), ["src/bar/baz.rs"]);
        assert_eq!(related(&root, "tests/it.rs"), ["tests/common/mod.rs"]);
    }

    /// A bodiless `mod` declares its module's file, with the `#[path]` and
    /// the inline modules it sits in; an inline module declares none. Both
    /// stay out of the import statements.
    #[test]
    fn rust_mod_declarations_carry_their_path_and_scope() {
        let rust = "use a::b;\n#[path = \"x.rs\"]\nmod c;\nmod d { mod e; }\nmod f {}\n";
        let decls: Vec<(String, Option<String>, Vec<String>, u32)> = rust_mod_declarations(rust)
            .into_iter()
            .map(|d| (d.name, d.path_attr, d.within, d.line))
            .collect();
        assert_eq!(
            decls,
            [
                ("c".to_string(), Some("x.rs".to_string()), vec![], 3),
                ("e".to_string(), None, vec!["d".to_string()], 4),
            ]
        );
        let sources: Vec<String> = extract_imports(rust, Lang::Rust)
            .into_iter()
            .map(|i| i.source)
            .collect();
        assert_eq!(sources, ["a::b"]);
    }

    /// `self` and `super` are the module a statement sits in and its
    /// parent. A file `a.rs` is the module `a`, whose children are under
    /// `a/`; read from the file's own directory, `self::b` named `src/b.rs`
    /// and `super::c` looked above `src/`.
    #[test]
    fn rust_self_and_super_follow_the_module_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write_tree(
            &root,
            &[
                (
                    "src/a.rs",
                    "mod b;\nuse self::b::X;\nuse super::c::Y;\nmod tests {\n    use super::b::Z;\n    use super::super::d::W;\n}\n",
                ),
                ("src/a/b.rs", ""),
                ("src/b.rs", ""),
                ("src/c.rs", ""),
                ("src/d.rs", ""),
                ("src/lib.rs", "mod a;\nmod tests {\n    use super::c::Y;\n}\n"),
                ("src/x/mod.rs", "use super::d::W;\nuse self::e::V;\n"),
                ("src/x/e.rs", ""),
            ],
        );
        assert_eq!(
            related(&root, "src/a.rs"),
            ["src/a/b.rs", "src/c.rs", "src/d.rs"]
        );
        assert_eq!(related(&root, "src/lib.rs"), ["src/a.rs", "src/c.rs"]);
        assert_eq!(related(&root, "src/x/mod.rs"), ["src/d.rs", "src/x/e.rs"]);
    }

    /// A Rust path names a module by its exact spelling: `crate::Engine`
    /// is the type the crate root re-exports, not the module in
    /// `engine.rs`. On a file system that ignores case, the lookup found
    /// `src/Engine.rs` and `src/Searcher/mod.rs`, files that are not there
    /// by those names.
    #[test]
    fn a_rust_path_names_a_module_by_its_exact_spelling() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write_tree(
            &root,
            &[
                (
                    "src/lib.rs",
                    "mod engine;
mod searcher;
pub use engine::Engine;
",
                ),
                (
                    "src/engine.rs",
                    "pub struct Engine;
",
                ),
                (
                    "src/searcher/mod.rs",
                    "pub struct Searcher;
",
                ),
                (
                    "src/other.rs",
                    "use crate::Engine;
use crate::Searcher;
use crate::engine::Engine as E;
",
                ),
            ],
        );
        assert_eq!(related(&root, "src/other.rs"), ["src/engine.rs"]);
    }

    /// An import written across several lines names its module on the last
    /// one. Read off the first line alone, the source was `{`.
    #[test]
    fn multi_line_js_import_resolves() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("util.ts"), "").unwrap();
        let content = "import {\n  first,\n  second,\n} from \"./util\";\n";
        let related = resolve_related_files_with_content(&tmp.path().join("main.ts"), content);
        assert_eq!(related, [tmp.path().join("util.ts")]);
    }

    /// PHP, C# and Swift statements come from the tree: a PHP group names
    /// each member under its prefix, and no alias is part of a source. Read
    /// off the line, the group was `App\\Models\\` and the alias stayed on.
    #[test]
    fn php_csharp_and_swift_imports_name_each_module_without_aliases() {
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
        let csharp = "using System;\nusing Json = Newtonsoft.Json;\nusing static System.Math;\nnamespace N {\n  using Inner.Thing;\n  class A {}\n}\n";
        assert_eq!(
            sources(csharp, Lang::CSharp),
            ["System", "Newtonsoft.Json", "System.Math", "Inner.Thing"]
        );
        let swift =
            "import Foundation\nimport struct Foo.Bar\n@testable import MyApp\nclass A {}\n";
        assert_eq!(
            sources(swift, Lang::Swift),
            ["Foundation", "Foo.Bar", "MyApp"]
        );
    }

    /// A re-export imports the module it names. Matching only `import`, a
    /// barrel that re-exports had no imports at all.
    #[test]
    fn js_re_exports_are_imports() {
        let ts = "export { y } from \"./y\";\nexport * from './all';\nexport * as ns from \"./ns\";\nimport { z } from \"./z\";\nexport { local };\nexport const k = 1;\n";
        for lang in [Lang::TypeScript, Lang::Tsx, Lang::JavaScript] {
            assert_eq!(
                sources(ts, lang),
                ["./y", "./all", "./ns", "./z"],
                "{lang:?}"
            );
        }
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("y.ts"), "").unwrap();
        fs::write(tmp.path().join("z.ts"), "").unwrap();
        let related = resolve_related_files_with_content(
            &tmp.path().join("index.ts"),
            "export { y } from \"./y\";\nimport { z } from \"./z\";\n",
        );
        assert_eq!(related, [tmp.path().join("y.ts"), tmp.path().join("z.ts")]);
    }

    #[test]
    fn normalize_collapses_dot_and_parent_components() {
        let p = Path::new("temporal/workflows/../utils/activityProxies.ts");
        assert_eq!(
            normalize_path(p),
            PathBuf::from("temporal/utils/activityProxies.ts")
        );
        let p = Path::new("app/db/./db.ts");
        assert_eq!(normalize_path(p), PathBuf::from("app/db/db.ts"));
    }

    #[test]
    fn normalize_preserves_leading_parent_when_unresolvable() {
        // No prior Normal component to pop, so ".." is kept.
        let p = Path::new("../outside.ts");
        assert_eq!(normalize_path(p), PathBuf::from("../outside.ts"));
    }

    #[test]
    fn js_resolve_returns_normalized_path_for_parent_import() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("temporal/workflows")).unwrap();
        fs::create_dir_all(root.join("temporal/utils")).unwrap();
        fs::write(root.join("temporal/utils/activityProxies.ts"), "").unwrap();

        let resolved = resolve_js(&root.join("temporal/workflows"), "../utils/activityProxies")
            .expect("should resolve");
        let normalized = normalize_path(&resolved);
        assert_eq!(normalized, root.join("temporal/utils/activityProxies.ts"));
        // No "../" component should survive normalization.
        assert!(
            !normalized
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir)),
            "normalized path still contains '..': {normalized:?}"
        );
    }

    #[test]
    fn js_resolve_dedups_different_spellings_of_same_file() {
        // Two importers of the same file via different relative paths must
        // produce the same PathBuf so that hot-file counting aggregates them.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::create_dir_all(root.join("a/c")).unwrap();
        fs::write(root.join("a/b/target.ts"), "").unwrap();

        let from_sibling =
            resolve(&root.join("a/b"), "./target", Lang::TypeScript).expect("sibling");
        let from_cousin =
            resolve(&root.join("a/c"), "../b/target", Lang::TypeScript).expect("cousin");

        assert_eq!(
            from_sibling, from_cousin,
            "different spellings should normalize to the same PathBuf"
        );
    }

    #[test]
    fn bash_is_import_line_tab_separated() {
        // Tab between `source` and path is valid bash and must be detected.
        assert!(
            is_import_line("source\t./lib.sh", Lang::Bash),
            "source<TAB>./lib.sh should be detected as an import line"
        );
        // False positives: `sourcefile=1` looks like it starts with `source` but
        // has no whitespace separator.
        assert!(
            !is_import_line("sourcefile=1", Lang::Bash),
            "sourcefile=1 must not be detected as an import line"
        );
        // `./script.sh` is a script execution, not a source directive.
        assert!(
            !is_import_line("./script.sh", Lang::Bash),
            "./script.sh must not be detected as an import line"
        );
        // `.bashrc` — dot followed by non-whitespace, not a source directive.
        assert!(
            !is_import_line(".bashrc", Lang::Bash),
            ".bashrc must not be detected as an import line"
        );
    }

    /// `(source, line, start_line, end_line)` of each import in `content`,
    /// read as each of JavaScript, TypeScript and TSX, which must agree.
    fn script_imports(content: &str) -> Vec<(String, u32, u32, u32)> {
        let read = |lang| -> Vec<(String, u32, u32, u32)> {
            extract_imports(content, lang)
                .into_iter()
                .map(|i| (i.source, i.line, i.start_line, i.end_line))
                .collect()
        };
        let javascript = read(Lang::JavaScript);
        assert_eq!(read(Lang::TypeScript), javascript, "TypeScript");
        assert_eq!(read(Lang::Tsx), javascript, "TSX");
        javascript
    }

    fn spans(expected: &[(&str, u32, u32, u32)]) -> Vec<(String, u32, u32, u32)> {
        expected
            .iter()
            .map(|&(s, l, a, b)| (s.to_string(), l, a, b))
            .collect()
    }

    /// A `require` bound to a name imports its module (#440).
    /// Matching ES statements alone, the file imported nothing.
    #[test]
    fn a_require_bound_to_a_name_is_an_import() {
        let js = "const x = require(\"./x\");\nlet y = require('y'), z = require('node:events');\n";
        assert_eq!(
            script_imports(js),
            spans(&[("./x", 1, 1, 1), ("y", 2, 2, 2), ("node:events", 2, 2, 2)])
        );
    }

    /// A destructured `require` imports its module, and its statement is the
    /// whole declaration, which names what the file takes.
    #[test]
    fn a_destructured_require_is_an_import() {
        let js = "const {\n  tally,\n  Ledger,\n} = require(\"./ledger\");\n";
        assert_eq!(script_imports(js), spans(&[("./ledger", 4, 1, 4)]));
    }

    /// A `require` whose value is read through a property or called, or is
    /// assigned to an export, imports its module.
    #[test]
    fn a_require_read_through_a_member_or_a_call_is_an_import() {
        let js = "var normalize = require('./utils').normalize;\nvar debug = require('debug')('app');\nexports.serve = require('serve-static');\n";
        assert_eq!(
            script_imports(js),
            spans(&[
                ("./utils", 1, 1, 1),
                ("debug", 2, 2, 2),
                ("serve-static", 3, 3, 3)
            ])
        );
    }

    /// A `require` run for its side effects alone imports its module.
    #[test]
    fn a_bare_require_statement_is_an_import() {
        let js = "require(\"./polyfill\");\n";
        assert_eq!(script_imports(js), spans(&[("./polyfill", 1, 1, 1)]));
    }

    /// TypeScript's `import x = require("m")` imports `m`.
    #[test]
    fn typescript_import_equals_require_is_an_import() {
        let ts = "import ledger = require(\"./ledger\");\n";
        for lang in [Lang::TypeScript, Lang::Tsx] {
            assert_eq!(sources(ts, lang), ["./ledger"], "{lang:?}");
        }
    }

    /// A `require` inside a function loads its module as surely as one at
    /// the top, only later, so it is an import too. Its statement is the one
    /// it sits in, or the call itself where its value goes into an expression.
    #[test]
    fn a_require_inside_a_function_is_an_import() {
        let js = "function load() {\n  const heavy = require(\"./heavy\");\n  return heavy;\n}\nconst lazy = () =>\n  require(\"./lazy\");\n";
        assert_eq!(
            script_imports(js),
            spans(&[("./heavy", 2, 2, 2), ("./lazy", 6, 6, 6)])
        );
    }

    /// A call is no import when its module is not a string literal, when it
    /// is a method named `require`, or when the file declares a function
    /// `require` in a scope around it, so the call is not Node's.
    #[test]
    fn a_require_that_names_no_module_or_is_not_nodes_is_no_import() {
        let js = "require(name);\nrequire(`./tpl`);\nloader.require(\"./method\");\nconst s = \"require('./text')\";\nfunction outer() {\n  function require(m) { return m; }\n  require(\"./shadowed\");\n}\nrequire(\"./real\");\n";
        assert_eq!(script_imports(js), spans(&[("./real", 9, 9, 9)]));
        let shadowed = "function require(m) { return m; }\nrequire(\"./local\");\n";
        assert_eq!(script_imports(shadowed), spans(&[]));
    }

    /// What a file exports of each module it requires (#446).
    /// Assigning `module.exports` the module makes its exports the file's;
    /// a spread passes every name on beside the file's own; a property of
    /// the exports, or one property read off the module, passes one name.
    /// Assigning `exports` itself, or any other name, exports nothing.
    #[test]
    fn a_require_assigned_to_the_exports_is_a_commonjs_export() {
        let js = "module.exports = require(\"./whole\");\n\
                  exports = module.exports = require(\"./chained\");\n\
                  module.exports = { ...require(\"./spread\"), own: 1 };\n\
                  exports.one = require(\"./property\");\n\
                  module.exports.two = require(\"./deep-property\");\n\
                  exports[\"three\"] = require(\"./subscript\");\n\
                  module.exports = require(\"./member\").four;\n\
                  exports = require(\"./rebound\");\n\
                  exportsCache = require(\"./other\");\n\
                  const taken = require(\"./taken\");\n\
                  module.exports = require(\"./called\")();\n";
        let expected = [
            ("./whole", Some(CommonJsExport::Module)),
            ("./chained", Some(CommonJsExport::Module)),
            ("./spread", Some(CommonJsExport::EveryName)),
            ("./property", Some(CommonJsExport::OneName)),
            ("./deep-property", Some(CommonJsExport::OneName)),
            ("./subscript", Some(CommonJsExport::OneName)),
            ("./member", Some(CommonJsExport::OneName)),
            ("./rebound", None),
            ("./other", None),
            ("./taken", None),
            ("./called", None),
        ]
        .map(|(source, export)| (source.to_string(), export));
        for lang in [Lang::JavaScript, Lang::TypeScript, Lang::Tsx] {
            assert_eq!(commonjs_exports(js, lang), expected, "{lang:?}");
        }
    }

    /// Each module `content` imports, with what the file exports of it.
    fn commonjs_exports(content: &str, lang: Lang) -> Vec<(String, Option<CommonJsExport>)> {
        references(content, lang)
            .into_iter()
            .filter_map(|reference| match reference {
                Reference::Import {
                    import, exports, ..
                } => Some((import.source, exports)),
                Reference::Mod(_) => None,
            })
            .collect()
    }

    /// `Object.assign` merges every name of each source after the first
    /// argument into it, and returns it (#479). Merged into `module.exports`
    /// or `exports` (the same object until `exports` is reassigned), the
    /// names are exported; merged into a property of the exports, they are
    /// one name; merged into a new object, they are exported when that
    /// object is. A property of an exported object set from a `require`
    /// exports one name at any depth, as `exports.x = require("m")` does.
    #[test]
    fn object_assign_and_object_properties_carry_a_commonjs_export() {
        let js = "Object.assign(module.exports, require(\"./assign\"));\n\
                  Object.assign(exports, require(\"./into-exports\"));\n\
                  Object.assign(module.exports, require(\"./first\"), require(\"./second\"));\n\
                  module.exports = Object.assign({}, require(\"./fresh\"), { own: 1 });\n\
                  Object.assign(exports.tools, require(\"./into-property\"));\n\
                  Object.assign(local, require(\"./into-local\"));\n\
                  Other.assign(module.exports, require(\"./other-assign\"));\n\
                  module.exports = { one: require(\"./pair\").one, own: 1 };\n\
                  module.exports = { inner: { two: require(\"./nested\").two } };\n\
                  const o = { three: require(\"./unexported\") };\n";
        let expected = [
            ("./assign", Some(CommonJsExport::EveryName)),
            ("./into-exports", Some(CommonJsExport::EveryName)),
            ("./first", Some(CommonJsExport::EveryName)),
            ("./second", Some(CommonJsExport::EveryName)),
            ("./fresh", Some(CommonJsExport::EveryName)),
            ("./into-property", Some(CommonJsExport::OneName)),
            ("./into-local", None),
            ("./other-assign", None),
            ("./pair", Some(CommonJsExport::OneName)),
            ("./nested", Some(CommonJsExport::OneName)),
            ("./unexported", None),
        ]
        .map(|(source, export)| (source.to_string(), export));
        for lang in [Lang::JavaScript, Lang::TypeScript, Lang::Tsx] {
            assert_eq!(commonjs_exports(js, lang), expected, "{lang:?}");
        }
    }

    /// TypeScript's `export = value` is its spelling of
    /// `module.exports = value` (#479). `import a = require("m")` imports
    /// and exports nothing.
    #[test]
    fn a_typescript_export_assignment_is_a_commonjs_export() {
        let ts = "export = require(\"./whole\");\n\
                  export = require(\"./member\").one;\n\
                  export = { ...require(\"./spread\") };\n\
                  import taken = require(\"./taken\");\n";
        let expected = [
            ("./whole", Some(CommonJsExport::Module)),
            ("./member", Some(CommonJsExport::OneName)),
            ("./spread", Some(CommonJsExport::EveryName)),
            ("./taken", None),
        ]
        .map(|(source, export)| (source.to_string(), export));
        for lang in [Lang::TypeScript, Lang::Tsx] {
            assert_eq!(commonjs_exports(ts, lang), expected, "{lang:?}");
        }
    }

    /// A local `require` resolves through the resolver ES imports use.
    #[test]
    fn a_local_require_resolves_to_its_file() {
        let tmp = tempfile::tempdir().unwrap();
        write_tree(
            tmp.path(),
            &[
                ("ledger.js", "module.exports = {};\n"),
                ("lib/index.js", "module.exports = {};\n"),
                (
                    "app.js",
                    "const ledger = require(\"./ledger\");\nconst lib = require(\"./lib\");\nconst fs = require(\"node:fs\");\n",
                ),
            ],
        );
        assert_eq!(related(tmp.path(), "app.js"), ["ledger.js", "lib/index.js"]);
    }

    /// `name` stands for what the import's source names.
    fn whole(name: &str) -> Binding {
        Binding::Source {
            name: name.to_string(),
        }
    }

    /// `name` stands for `member` of the source module.
    fn member(name: &str, member: &str) -> Binding {
        Binding::Member {
            name: name.to_string(),
            member: member.to_string(),
        }
    }

    /// Each import `content` gives, as its source and its bindings, against
    /// `expected`.
    fn assert_binds(content: &str, lang: Lang, expected: &[(&str, Vec<Binding>)]) {
        let found: Vec<(String, Vec<Binding>)> = extract_imports(content, lang)
            .into_iter()
            .map(|import| (import.source, import.bindings))
            .collect();
        let expected: Vec<(String, Vec<Binding>)> = expected
            .iter()
            .map(|(source, bindings)| ((*source).to_string(), bindings.clone()))
            .collect();
        assert_eq!(found, expected, "{lang:?}");
    }

    #[test]
    fn rust_use_binds_the_last_name_of_each_path() {
        let rust = "use crate::{color::ColorSpecs, util::PrinterPath};\n\
                    use std::fmt::{self, Display as Show};\n\
                    use std::io::*;\n\
                    pub use crate::a::b;\n\
                    use std::fmt::Write as _;\n";
        assert_binds(
            rust,
            Lang::Rust,
            &[
                ("crate::color::ColorSpecs", vec![whole("ColorSpecs")]),
                ("crate::util::PrinterPath", vec![whole("PrinterPath")]),
                ("std::fmt", vec![whole("fmt")]),
                ("std::fmt::Display", vec![whole("Show")]),
                ("std::io::*", vec![Binding::Glob]),
                ("crate::a::b", vec![whole("b")]),
                ("std::fmt::Write", vec![]),
            ],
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
    fn es_imports_bind_members_defaults_and_namespaces_and_re_exports_bind_nothing() {
        let js = "import React, { useState, useEffect as effect } from \"react\";\n\
                  import * as path from \"path\";\n\
                  import \"./side.css\";\n\
                  import { default as d, \"a-b\" as ab } from \"./d\";\n\
                  export { x } from \"./x\";\n\
                  export * from \"./y\";\n\
                  export * as z from \"./z\";\n";
        let expected = [
            (
                "react",
                vec![
                    member("React", "default"),
                    member("useState", "useState"),
                    member("effect", "useEffect"),
                ],
            ),
            ("path", vec![whole("path")]),
            ("./side.css", vec![]),
            ("./d", vec![member("d", "default"), member("ab", "a-b")]),
            ("./x", vec![]),
            ("./y", vec![]),
            ("./z", vec![]),
        ];
        for lang in [Lang::JavaScript, Lang::TypeScript, Lang::Tsx] {
            assert_binds(js, lang, &expected);
        }
    }

    #[test]
    fn a_require_binds_the_names_it_is_declared_under() {
        let js = "const fs = require(\"fs\");\n\
                  const { join, resolve: r } = require(\"path\");\n\
                  const g = require(\"./g\").g;\n\
                  require(\"./effect\");\n\
                  exports.h = require(\"./h\");\n";
        assert_binds(
            js,
            Lang::JavaScript,
            &[
                ("fs", vec![whole("fs")]),
                ("path", vec![member("join", "join"), member("r", "resolve")]),
                ("./g", vec![member("g", "g")]),
                ("./effect", vec![]),
                ("./h", vec![]),
            ],
        );
    }

    #[test]
    fn typescript_type_imports_and_import_require_bind_their_names() {
        let ts = "import type { T } from \"./t\";\nimport x = require(\"./x\");\n";
        assert_binds(
            ts,
            Lang::TypeScript,
            &[("./t", vec![member("T", "T")]), ("./x", vec![whole("x")])],
        );
    }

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

    #[test]
    fn java_and_kotlin_imports_bind_the_last_name_or_everything() {
        assert_binds(
            "import a.b.C;\nimport static a.b.C.m;\nimport a.b.*;\n",
            Lang::Java,
            &[
                ("a.b.C", vec![whole("C")]),
                ("a.b.C.m", vec![whole("m")]),
                ("a.b.*", vec![Binding::Glob]),
            ],
        );
        assert_binds(
            "import a.b.C\nimport a.b.D as E\nimport a.b.*\n",
            Lang::Kotlin,
            &[
                ("a.b.C", vec![whole("C")]),
                ("a.b.D", vec![whole("E")]),
                ("a.b.*", vec![Binding::Glob]),
            ],
        );
    }

    #[test]
    fn scala_imports_bind_selectors_renames_and_wildcards() {
        let scala = "import a.b, c.d\n\
                     import e.{f, g => h, i => _, _}\n\
                     import j.*\n\
                     import k.l as m\n";
        assert_binds(
            scala,
            Lang::Scala,
            &[
                ("a.b", vec![whole("b")]),
                ("c.d", vec![whole("d")]),
                ("e.f", vec![whole("f")]),
                ("e.g", vec![whole("h")]),
                ("e.i", vec![]),
                ("e._", vec![Binding::Glob]),
                ("j._", vec![Binding::Glob]),
                ("k.l", vec![whole("m")]),
            ],
        );
    }

    #[test]
    fn elixir_alias_binds_its_last_name_and_import_everything() {
        let elixir = "alias A.B\nalias A.C, as: D\nalias A.{E, F}\nimport G\n\
                      import H, only: [f: 1]\nrequire I\nuse J\n";
        assert_binds(
            elixir,
            Lang::Elixir,
            &[
                ("A.B", vec![whole("B")]),
                ("A.C", vec![whole("D")]),
                ("A.E", vec![whole("E")]),
                ("A.F", vec![whole("F")]),
                ("G", vec![Binding::Glob]),
                ("H", vec![]),
                ("I", vec![]),
                ("J", vec![]),
            ],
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

    #[test]
    fn an_include_or_a_sourced_script_binds_everything_it_declares() {
        for lang in [Lang::C, Lang::Cpp] {
            assert_binds(
                "#include \"util.h\"\n#include <stdio.h>\n",
                lang,
                &[
                    ("\"util.h\"", vec![Binding::Glob]),
                    ("<stdio.h>", vec![Binding::Glob]),
                ],
            );
        }
        assert_binds(
            "source ./lib.sh\n",
            Lang::Bash,
            &[("./lib.sh", vec![Binding::Glob])],
        );
    }
}

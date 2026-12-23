//! Imports as data, one per module a statement names, and their resolution
//! to local file paths (the MCP layer's related-file hint, deps, callees).

use std::path::{Path, PathBuf};

use streaming_iterator::StreamingIterator;

use crate::canonical::normalize_path;
use crate::lang::import_rules::{Binding, Import, ModDecl, Reference, Statements};
use crate::lang::outline::outline_language;
use crate::lang::spec::spec;
use crate::lang::treesitter::compiled_query;
use crate::lang::{detect_file_type, refine_lang};
use crate::manifests::Manifests;
use crate::parsed::Parsed;
use crate::types::{FileType, Lang};

/// The local units a code file's imports name (see [`resolve_units`]),
/// read through `cache`'s parsed tree so an outlined read does not parse
/// the file a second time. A Rust file's `mod` declarations count as
/// imports of their files. Returns empty for non-code files, files with no
/// imports, or when all imports are external.
#[must_use]
pub fn resolve_related_units(file_path: &Path, cache: &crate::cache::OutlineCache) -> Vec<Unit> {
    // The path alone says whether a file is code, so a log or data file of
    // any size is never read just to find it names no imports.
    let FileType::Code(lang) = detect_file_type(file_path) else {
        return Vec::new();
    };
    if let Some(parsed) = cache.parsed(file_path) {
        return resolve_units(file_path, &parsed);
    }
    // The cache holds no tree for this file (no grammar, or over its size
    // cap): read it and parse here.
    let Ok(Some(content)) = crate::source::read_source(file_path) else {
        return Vec::new();
    };
    let lang = refine_lang(lang, file_path, &content);
    Parsed::new(content, lang).map_or_else(Vec::new, |parsed| resolve_units(file_path, &parsed))
}

/// The local files the imports of `parsed`, the text of `file_path`,
/// resolve to, each once, in the order they are named. A Rust file's `mod`
/// declarations count as imports of their files.
#[must_use]
pub fn resolve_related_files(file_path: &Path, parsed: &Parsed) -> Vec<PathBuf> {
    resolve_references(
        file_path,
        parsed.lang(),
        &references(parsed),
        &Manifests::default(),
    )
}

/// The local units the imports of `parsed`, the text of `file_path`, name,
/// each once, in the order they are named: the same imports
/// [`resolve_related_files`] gives as files, with a package named as one
/// [`Unit`].
#[must_use]
pub fn resolve_units(file_path: &Path, parsed: &Parsed) -> Vec<Unit> {
    let manifests = Manifests::default();
    first_of_each(
        references(parsed)
            .iter()
            .flat_map(|reference| reference.resolve_units(file_path, parsed.lang(), &manifests)),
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
/// tree, which `resolve_related_files` reads.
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

/// Every `mod name;` declaration in `parsed`, in source order; none
/// outside Rust. [`extract_imports`] gives the `use` statements;
/// [`resolve_related_files`] resolves both kinds.
#[must_use]
pub fn rust_mod_declarations(parsed: &Parsed) -> Vec<ModDecl> {
    references(parsed)
        .into_iter()
        .filter_map(|reference| match reference {
            Reference::Mod(decl) => Some(decl),
            Reference::Import { .. } => None,
        })
        .collect()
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
}

/// Every module `parsed` imports, one [`Import`] per module, in source order.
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
pub fn extract_imports(parsed: &Parsed) -> Vec<Import> {
    only_imports(references(parsed))
}

/// [`extract_imports`] under `root`, a node of a tree parsed from
/// `content` with `lang`'s grammar.
#[must_use]
pub(crate) fn imports_in_tree(root: tree_sitter::Node, content: &str, lang: Lang) -> Vec<Import> {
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

/// Every module `parsed` names, in source order: its imports, as
/// [`extract_imports`] reads them, and in Rust its `mod` declarations.
pub(crate) fn references(parsed: &Parsed) -> Vec<Reference> {
    references_in_tree(parsed.root(), parsed.text(), parsed.lang())
}

/// [`references`] under `root`, a node of a tree parsed from `content`.
fn references_in_tree(root: tree_sitter::Node, content: &str, lang: Lang) -> Vec<Reference> {
    let mut out = Vec::new();
    match spec(lang).imports.statements {
        Statements::None => {}
        Statements::Lines => out.extend(line_imports(content, lang)),
        Statements::Tree {
            query,
            max_depth,
            read,
        } => {
            let grammar = outline_language(lang);
            if let Some(query) = grammar.and_then(|grammar| compiled_query(&grammar, query)) {
                let mut cursor = tree_sitter::QueryCursor::new();
                cursor.set_max_start_depth(max_depth);
                let mut matches = cursor.matches(query, root, content.as_bytes());
                while let Some(found) = matches.next() {
                    for capture in found.captures() {
                        read(capture.node, content, &mut out);
                    }
                }
            }
        }
    }
    // A statement that does not spell its module out names none.
    out.retain(|reference| match reference {
        Reference::Import { import, .. } => !import.source.is_empty(),
        Reference::Mod(_) => true,
    });
    out
}

/// One import per line `is_import_line` accepts.
fn line_imports(content: &str, lang: Lang) -> impl Iterator<Item = Reference> + '_ {
    content
        .lines()
        .zip(1..)
        .filter(move |(line, _)| is_import_line(line, lang))
        .map(move |(text, line)| {
            Reference::from(Import {
                source: crate::lang::outline::extract_import_source(text, Some(lang)),
                line,
                start_line: line,
                end_line: line,
                // An include, and a sourced script, make every name the file
                // declares visible.
                bindings: vec![Binding::Glob],
            })
        })
}

/// Whether `line` opens an import statement of `lang`.
#[must_use]
pub fn is_import_line(line: &str, lang: Lang) -> bool {
    (spec(lang).imports.is_line)(line.trim_start())
}

/// Whether `source`, an import of `lang` read alone, names code outside the
/// project.
#[must_use]
pub fn is_external(source: &str, lang: Lang) -> bool {
    (spec(lang).imports.is_external)(source)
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

/// The package `parsed` declares, where its language's files declare one.
pub(crate) fn declared_package(parsed: &Parsed) -> Option<String> {
    let package = spec(parsed.lang()).imports.package?;
    package(parsed.root(), parsed.text())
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
    use crate::canonical;
    use crate::lang::import_rules::CommonJsExport;
    use crate::parsed::parse;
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
        let package = |content: &str, lang| declared_package(&parse(content, lang));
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

    /// A query that does not compile would find no import and fail silently.
    #[test]
    fn every_statement_query_compiles_for_its_grammar() {
        for &lang in Lang::ALL {
            let Statements::Tree { query, .. } = spec(lang).imports.statements else {
                continue;
            };
            let grammar = outline_language(lang).expect("a grammar");
            assert!(compiled_query(&grammar, query).is_some(), "{lang:?}");
        }
    }

    /// The files `rel` (a file under `root`) imports, relative to `root`.
    fn related(root: &Path, rel: &str) -> Vec<String> {
        let file = root.join(rel);
        let content = fs::read_to_string(&file).unwrap();
        let FileType::Code(lang) = crate::lang::detect_file_type_with_content(&file, &content)
        else {
            panic!("{rel} is not code");
        };
        resolve_related_files(&file, &parse(&content, lang))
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

    fn sources(content: &str, lang: Lang) -> Vec<String> {
        extract_imports(&parse(content, lang))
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
        let related = resolve_related_files(&src.join("main.rs"), &parse(content, Lang::Rust));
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
        let root = canonical::path(tmp.path()).unwrap();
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
        let decls: Vec<(String, Option<String>, Vec<String>, u32)> =
            rust_mod_declarations(&parse(rust, Lang::Rust))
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
        let sources: Vec<String> = extract_imports(&parse(rust, Lang::Rust))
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
        let root = canonical::path(tmp.path()).unwrap();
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
        let root = canonical::path(tmp.path()).unwrap();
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
        let related = resolve_related_files(
            &tmp.path().join("main.ts"),
            &parse(content, Lang::TypeScript),
        );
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
        let index = "export { y } from \"./y\";\nimport { z } from \"./z\";\n";
        let related = resolve_related_files(
            &tmp.path().join("index.ts"),
            &parse(index, Lang::TypeScript),
        );
        assert_eq!(related, [tmp.path().join("y.ts"), tmp.path().join("z.ts")]);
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
            extract_imports(&parse(content, lang))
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
        references(&parse(content, lang))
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
        let found: Vec<(String, Vec<Binding>)> = extract_imports(&parse(content, lang))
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

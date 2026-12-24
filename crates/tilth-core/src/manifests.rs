//! The project manifests that name a project's own modules: a Go module's
//! `go.mod`, the `Cargo.toml` files of a Cargo workspace, and the gemspecs
//! and `Gemfile` of Ruby gems. Import resolution reads them to tell an import
//! of the project's own code from an import of another project's.

use std::ops::ControlFlow;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use dashmap::DashMap;
use tree_sitter::Node;

use crate::canonical::normalize_path;
use crate::parser::plain_text;

/// A Go module: the directory holding its `go.mod`, and the module path
/// that file declares.
#[derive(Debug)]
pub(crate) struct GoModule {
    pub(crate) root: PathBuf,
    pub(crate) path: String,
}

/// The library of a Cargo package: the name Rust paths call it by, and its
/// root file.
#[derive(Debug)]
pub(crate) struct RustLibrary {
    pub(crate) name: String,
    pub(crate) root: PathBuf,
}

/// What the `Gemfile` of a Ruby project gives the programs Bundler starts.
#[derive(Debug)]
pub(crate) struct Bundle {
    /// The directory holding it.
    pub(crate) root: PathBuf,
    /// The directories of the project it puts on the load path.
    pub(crate) load_path: Vec<PathBuf>,
}

/// The manifests above the directories asked about, each found and read
/// once for the life of the value. One value serves every resolution of a
/// call, across threads: a deps call makes one and resolves every import
/// it reads through it, so a thousand imports cost one `go.mod` read.
#[derive(Debug, Default)]
pub(crate) struct Manifests {
    /// Per directory, the module of the nearest `go.mod` at or above it.
    go: DashMap<PathBuf, Option<Arc<GoModule>>>,
    /// Per directory, the libraries of the members of the nearest Cargo
    /// workspace at or above it.
    workspaces: DashMap<PathBuf, Option<Arc<[RustLibrary]>>>,
    /// Per directory, the library of the nearest Cargo package at or above
    /// it, for a package no workspace above claims.
    packages: DashMap<PathBuf, Option<Arc<[RustLibrary]>>>,
    /// Per directory, the load path of the Ruby gem whose gemspec is the
    /// nearest at or above it.
    gems: DashMap<PathBuf, Option<Arc<[PathBuf]>>>,
    /// Per directory, what the nearest `Gemfile` at or above it gives.
    bundles: DashMap<PathBuf, Option<Arc<Bundle>>>,
}

impl Manifests {
    /// The Go module `dir` belongs to: the one the nearest `go.mod` at or
    /// above it declares. `None` outside any module, or when that `go.mod`
    /// declares no module path.
    pub(crate) fn go_module(&self, dir: &Path) -> Option<Arc<GoModule>> {
        nearest(&self.go, dir, read_go_module)
    }

    /// The root file of the library called `name` in Rust paths from code
    /// in `dir`, when one of the project's own packages has it.
    pub(crate) fn rust_library(&self, dir: &Path, name: &str) -> Option<PathBuf> {
        self.rust_libraries(dir)?
            .iter()
            .find(|library| library.name == name)
            .map(|library| library.root.clone())
    }

    /// The name Rust paths call the library whose root file is `root`, when
    /// `root` is the root of one of the project's own libraries.
    pub(crate) fn rust_library_name(&self, root: &Path) -> Option<String> {
        self.rust_libraries(root.parent()?)?
            .iter()
            .find(|library| library.root == root)
            .map(|library| library.name.clone())
    }

    /// The directories that the Ruby gem `dir` belongs to puts on the load
    /// path. `None` outside any gem.
    pub(crate) fn gem_load_path(&self, dir: &Path) -> Option<Arc<[PathBuf]>> {
        nearest(&self.gems, dir, read_gem)
    }

    /// What the `Gemfile` for `dir` gives: the nearest at or above it, as
    /// Bundler looks for one.
    pub(crate) fn bundle(&self, dir: &Path) -> Option<Arc<Bundle>> {
        nearest(&self.bundles, dir, read_bundle)
    }

    /// The libraries code in `dir` can name: those of the members of its
    /// workspace. By Cargo's rule a package that no workspace above claims
    /// is the root of its own, with itself as the one member.
    fn rust_libraries(&self, dir: &Path) -> Option<Arc<[RustLibrary]>> {
        nearest(&self.workspaces, dir, read_workspace)
            .or_else(|| nearest(&self.packages, dir, read_package))
    }
}

/// What `read` finds in the nearest directory at or above `dir` where it
/// stops the climb, `None` when it stops nowhere. Each directory climbed
/// through keeps the answer in `memo`, so no directory is read twice.
fn nearest<T: ?Sized>(
    memo: &DashMap<PathBuf, Option<Arc<T>>>,
    dir: &Path,
    read: fn(&Path) -> ControlFlow<Option<Arc<T>>>,
) -> Option<Arc<T>> {
    let mut climbed = Vec::new();
    let mut found = None;
    for ancestor in dir.ancestors() {
        if let Some(known) = memo.get(ancestor) {
            found.clone_from(known.value());
            break;
        }
        climbed.push(ancestor);
        if let ControlFlow::Break(value) = read(ancestor) {
            found = value;
            break;
        }
    }
    for dir in climbed {
        memo.insert(dir.to_path_buf(), found.clone());
    }
    found
}

/// The module `dir/go.mod` declares. A `go.mod` ends the climb whether or
/// not it names a module: a nested module is a module of its own.
fn read_go_module(dir: &Path) -> ControlFlow<Option<Arc<GoModule>>> {
    let manifest = dir.join("go.mod");
    if !manifest.is_file() {
        return ControlFlow::Continue(());
    }
    let path = crate::source::read_source(&manifest)
        .ok()
        .flatten()
        .and_then(|text| module_directive(&text));
    ControlFlow::Break(path.map(|path| {
        Arc::new(GoModule {
            root: dir.to_path_buf(),
            path,
        })
    }))
}

/// The module path of a `go.mod`'s `module` directive, which may be quoted
/// and followed by a comment.
fn module_directive(go_mod: &str) -> Option<String> {
    go_mod.lines().find_map(|line| {
        let line = line.split_once("//").map_or(line, |(code, _)| code);
        let path = line
            .trim()
            .strip_prefix("module")
            .filter(|rest| rest.starts_with(char::is_whitespace))?
            .trim()
            .trim_matches(['"', '`']);
        (!path.is_empty()).then(|| path.to_string())
    })
}

/// The libraries of the workspace `dir/Cargo.toml` roots, when it has a
/// `[workspace]` table: each member's, and the root package's if it is one.
fn read_workspace(dir: &Path) -> ControlFlow<Option<Arc<[RustLibrary]>>> {
    let Some(manifest) = read_manifest(dir) else {
        return ControlFlow::Continue(());
    };
    let Some(workspace) = manifest.get("workspace").and_then(toml::Value::as_table) else {
        return ControlFlow::Continue(());
    };
    let excluded: Vec<PathBuf> = strings(workspace, "exclude")
        .map(|path| normalize_path(&dir.join(path)))
        .collect();
    let mut libraries: Vec<RustLibrary> = strings(workspace, "members")
        .flat_map(|pattern| members(dir, pattern, &excluded))
        .filter_map(|member| library(&member, &read_manifest(&member)?))
        .collect();
    libraries.extend(library(dir, &manifest));
    ControlFlow::Break(Some(libraries.into()))
}

/// The library of the package `dir/Cargo.toml` describes, when it has a
/// `[package]` table.
fn read_package(dir: &Path) -> ControlFlow<Option<Arc<[RustLibrary]>>> {
    match read_manifest(dir) {
        Some(manifest) if manifest.contains_key("package") => {
            ControlFlow::Break(Some(library(dir, &manifest).into_iter().collect()))
        }
        _ => ControlFlow::Continue(()),
    }
}

/// `dir/Cargo.toml`, parsed. `None` when there is none or it is no TOML.
fn read_manifest(dir: &Path) -> Option<toml::Table> {
    let path = dir.join("Cargo.toml");
    if !path.is_file() {
        return None;
    }
    toml::from_str(&crate::source::read_source(&path).ok()??).ok()
}

/// The strings of the array at `key` in `table`.
fn strings<'a>(table: &'a toml::Table, key: &str) -> impl Iterator<Item = &'a str> {
    table
        .get(key)
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_str)
}

/// The package directories a workspace at `root` lists as members by
/// `pattern`: the directory it names, or each directory its glob matches
/// that holds a `Cargo.toml` and lies in none of `excluded`.
fn members(root: &Path, pattern: &str, excluded: &[PathBuf]) -> Vec<PathBuf> {
    let mut dirs = vec![root.to_path_buf()];
    let mut globbed = false;
    for component in Path::new(pattern).components() {
        let Component::Normal(part) = component else {
            dirs = dirs.iter().map(|dir| dir.join(component)).collect();
            continue;
        };
        let Some(glob) = part
            .to_str()
            .filter(|part| part.contains(['*', '?', '[']))
            .and_then(|part| globset::Glob::new(part).ok())
        else {
            dirs = dirs.iter().map(|dir| dir.join(part)).collect();
            continue;
        };
        globbed = true;
        let matcher = glob.compile_matcher();
        dirs = dirs
            .iter()
            .flat_map(|dir| subdirectories(dir))
            .filter(|dir| dir.file_name().is_some_and(|name| matcher.is_match(name)))
            .collect();
    }
    // Cargo excludes a member only when a glob found it.
    dirs.into_iter()
        .map(|dir| normalize_path(&dir))
        .filter(|dir| !globbed || !excluded.iter().any(|ex| dir.starts_with(ex)))
        .filter(|dir| dir.join("Cargo.toml").is_file())
        .collect()
}

/// The directories in `dir`, sorted.
fn subdirectories(dir: &Path) -> Vec<PathBuf> {
    entries(dir, Path::is_dir)
}

/// The paths in `dir` that `keep` accepts, sorted.
fn entries(dir: &Path, keep: fn(&Path) -> bool) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| keep(path))
        .collect();
    found.sort();
    found
}

/// The library of the package in `dir`, whose manifest is `manifest`: the
/// `[lib]` table's name, else the package's with each `-` a `_`, and the
/// `[lib]` table's path, else `src/lib.rs`. `None` for a package with no
/// library.
fn library(dir: &Path, manifest: &toml::Table) -> Option<RustLibrary> {
    let package = manifest.get("package")?.get("name")?.as_str()?;
    let lib = manifest.get("lib");
    let setting = |key: &str| {
        lib.and_then(|lib| lib.get(key))
            .and_then(toml::Value::as_str)
    };
    let root = normalize_path(&dir.join(setting("path").unwrap_or("src/lib.rs")));
    root.is_file().then(|| RustLibrary {
        name: setting("name").map_or_else(|| package.replace('-', "_"), str::to_string),
        root,
    })
}

/// The load path of the gem `dir` holds the gemspec of.
fn read_gem(dir: &Path) -> ControlFlow<Option<Arc<[PathBuf]>>> {
    let load_path: Vec<PathBuf> = gemspecs(dir).iter().flat_map(|g| gem_paths(g)).collect();
    if load_path.is_empty() {
        ControlFlow::Continue(())
    } else {
        ControlFlow::Break(Some(load_path.into()))
    }
}

/// What `dir/Gemfile` gives: the load paths of the gems it takes from a path,
/// and its own `lib`, where a project that is no gem keeps the code that
/// Rails and the runners of its tests put on the load path.
fn read_bundle(dir: &Path) -> ControlFlow<Option<Arc<Bundle>>> {
    let Some(sources) = read_ruby(&dir.join("Gemfile"), path_source) else {
        return ControlFlow::Continue(());
    };
    let mut load_path = vec![dir.join("lib")];
    for source in sources {
        // Bundler's `{,*,*/*}.gemspec`.
        let root = normalize_path(&dir.join(source));
        let below = subdirectories(&root);
        let further: Vec<PathBuf> = below.iter().flat_map(|dir| subdirectories(dir)).collect();
        for dir in std::iter::once(&root).chain(&below).chain(&further) {
            load_path.extend(gemspecs(dir).iter().flat_map(|g| gem_paths(g)));
        }
    }
    ControlFlow::Break(Some(Arc::new(Bundle {
        root: dir.to_path_buf(),
        load_path,
    })))
}

/// The gemspecs in `dir`, sorted.
fn gemspecs(dir: &Path) -> Vec<PathBuf> {
    entries(dir, |path| {
        path.extension().is_some_and(|e| e == "gemspec") && path.is_file()
    })
}

/// The directories a gemspec puts on the load path: its `require_paths`, by
/// default `lib`.
fn gem_paths(gemspec: &Path) -> Vec<PathBuf> {
    let mut paths = read_ruby(gemspec, require_path).unwrap_or_default();
    if paths.is_empty() {
        paths.push("lib".to_string());
    }
    let dir = gemspec.parent().unwrap_or(gemspec);
    paths
        .iter()
        .map(|path| normalize_path(&dir.join(path)))
        .collect()
}

/// What `value_of` gives for the nodes of the Ruby file at `path`, from its
/// text. `None` when there is no such file, or it does not parse.
fn read_ruby(path: &Path, value_of: fn(Node, &str) -> Option<String>) -> Option<Vec<String>> {
    if !path.is_file() {
        return None;
    }
    let text = crate::source::read_source(path).ok()??;
    let tree = crate::parser::tree(&tree_sitter_ruby::LANGUAGE.into(), &text)?;
    let mut values = Vec::new();
    let mut nodes = vec![tree.root_node()];
    while let Some(node) = nodes.pop() {
        values.extend(value_of(node, &text));
        nodes.extend(node.named_children(&mut node.walk()));
    }
    // The last node goes first.
    values.reverse();
    Some(values)
}

/// The path of a gem source that `node` of a `Gemfile` names: a `path:`
/// option, the argument of a `path` block, or the `Gemfile`'s own directory,
/// for `gemspec`.
fn path_source(node: Node, text: &str) -> Option<String> {
    let is = |node: Node, words: &[&str]| words.contains(&&text[node.byte_range()]);
    let plain = |literal| Some(&text[plain_text(literal)?.byte_range()]);
    let path = match node.kind() {
        "identifier" if is(node, &["gemspec"]) => ".",
        "pair" if is(node.child_by_field_name("key")?, &["path", ":path"]) => {
            plain(node.child_by_field_name("value")?)?
        }
        "call" if is(node.child_by_field_name("method")?, &["path"]) => {
            let arguments = node.child_by_field_name("arguments")?;
            plain(arguments.named_child(0)?)?
        }
        _ => return None,
    };
    Some(path.to_string())
}

/// The directory that `node` of a gemspec, a string, adds to its
/// `require_paths`: alone (`require_path`) or in the list assigned to them.
fn require_path(node: Node, text: &str) -> Option<String> {
    let path = plain_text(node)?;
    let assigned = std::iter::successors(node.parent(), Node::parent)
        .find(|around| !around.kind().ends_with("array"))
        .filter(|around| around.kind() == "assignment")?;
    let attribute = assigned
        .child_by_field_name("left")?
        .child_by_field_name("method")?;
    matches!(
        &text[attribute.byte_range()],
        "require_paths" | "require_path"
    )
    .then(|| text[path.byte_range()].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_module_directive_may_be_quoted_and_commented() {
        assert_eq!(
            module_directive("// header\nmodule example.com/m // the module\n\ngo 1.22\n"),
            Some("example.com/m".to_string())
        );
        assert_eq!(
            module_directive("module \"example.com/q\"\n"),
            Some("example.com/q".to_string())
        );
        assert_eq!(module_directive("modules x\ngo 1.22\n"), None);
    }
}

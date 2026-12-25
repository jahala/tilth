//! The project manifests that name a project's own modules: a Go module's
//! `go.mod`, the `Cargo.toml` files of a Cargo workspace, and the gemspecs
//! and `Gemfile` of Ruby gems. Import resolution reads them to tell an import
//! of the project's own code from an import of another project's. A
//! workspace's list of members, Cargo's, npm's or pnpm's, is read here too.

use std::collections::{HashSet, VecDeque};
use std::ops::ControlFlow;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use dashmap::DashMap;

use crate::canonical::normalize_path;
use crate::data::{DataEntry, DataFormat, DataKey, DataOutline, unquoted};
use crate::source::{SKIP_DIRS, read_source};

const CARGO_MANIFEST: &str = "Cargo.toml";
const NPM_MANIFEST: &str = "package.json";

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

/// A Cargo package.
#[derive(Debug)]
struct RustPackage {
    dir: PathBuf,
    library: Option<RustLibrary>,
    /// The libraries of the packages it takes from a directory.
    taken: Vec<RustLibrary>,
}

/// A Cargo workspace.
#[derive(Debug)]
struct RustWorkspace {
    /// The directories of its packages, and its own.
    members: HashSet<PathBuf>,
    /// The libraries of its packages.
    libraries: Vec<RustLibrary>,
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
    /// Per directory, the nearest Cargo workspace at or above it, whether or
    /// not the package there is a member.
    workspaces: DashMap<PathBuf, Option<Arc<RustWorkspace>>>,
    /// Per directory, the nearest Cargo package at or above it.
    packages: DashMap<PathBuf, Option<Arc<RustPackage>>>,
    /// Per directory, the root files the nearest Cargo package at or above it
    /// names for its targets.
    roots: DashMap<PathBuf, Option<Arc<[PathBuf]>>>,
    /// Per directory, the load path of the Ruby gem whose gemspec is the
    /// nearest at or above it.
    gems: DashMap<PathBuf, Option<Arc<[PathBuf]>>>,
    /// Per directory, what the nearest `Gemfile` at or above it gives.
    bundles: DashMap<PathBuf, Option<Arc<Bundle>>>,
    /// Per directory, the crates from outside the project that the nearest
    /// Cargo package at or above it depends on, by their names in its code.
    dependencies: DashMap<PathBuf, Option<Arc<HashSet<String>>>>,
    /// Per directory, whether the Python project around it can give a package
    /// another name than its directory's.
    renames: DashMap<PathBuf, Option<Arc<()>>>,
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
        self.find_library(dir, |library| {
            (library.name == name).then(|| library.root.clone())
        })
    }

    /// The name Rust paths call the library whose root file is `root`, when
    /// `root` is the root of one of the project's own libraries.
    pub(crate) fn rust_library_name(&self, root: &Path) -> Option<String> {
        self.find_library(root.parent()?, |library| {
            (library.root == root).then(|| library.name.clone())
        })
    }

    /// The name Rust paths call the library of the package in `dir` by.
    pub(crate) fn rust_package_library(&self, dir: &Path) -> Option<String> {
        let package = nearest(&self.packages, dir, read_package)?;
        package.library.as_ref().map(|library| library.name.clone())
    }

    /// The files the package `dir` belongs to names as the roots of its
    /// library, programs, tests, examples and benches. Cargo finds those it
    /// does not name by convention.
    pub(crate) fn rust_roots(&self, dir: &Path) -> Arc<[PathBuf]> {
        nearest(&self.roots, dir, read_roots).unwrap_or_default()
    }

    /// Whether the Rust package `dir` belongs to depends on a crate from
    /// outside the project that its code calls `name`.
    pub(crate) fn depends_on(&self, dir: &Path, name: &str) -> bool {
        let dependencies = nearest(&self.dependencies, dir, read_dependencies);
        dependencies.is_some_and(|dependencies| dependencies.contains(name))
    }

    /// Whether the Python project `dir` belongs to can give a package another
    /// name than its directory's.
    pub(crate) fn renames_packages(&self, dir: &Path, read: Read<()>) -> bool {
        nearest(&self.renames, dir, read).is_some()
    }

    /// The directories that the Ruby gem `dir` belongs to puts on the load
    /// path. `None` outside any gem.
    pub(crate) fn gem_load_path(
        &self,
        dir: &Path,
        read: Read<[PathBuf]>,
    ) -> Option<Arc<[PathBuf]>> {
        nearest(&self.gems, dir, read)
    }

    /// What the `Gemfile` for `dir` gives: the nearest at or above it, as
    /// Bundler looks for one.
    pub(crate) fn bundle(&self, dir: &Path, read: Read<Bundle>) -> Option<Arc<Bundle>> {
        nearest(&self.bundles, dir, read)
    }

    /// What `pick` takes of the first library it wants, among those code in
    /// `dir` can name: its package's, those that package takes from a
    /// directory, and those of the workspace the package is a member of. By
    /// Cargo's rule one that no workspace above claims is the root of its own.
    fn find_library<T>(&self, dir: &Path, pick: impl Fn(&RustLibrary) -> Option<T>) -> Option<T> {
        let package = nearest(&self.packages, dir, read_package);
        let package = package.as_deref();
        let own = package.and_then(|package| {
            let mut libraries = package.library.iter().chain(&package.taken);
            libraries.find_map(&pick)
        });
        own.or_else(|| {
            let workspace = nearest(&self.workspaces, dir, read_workspace)?;
            let is_member = package.is_none_or(|package| workspace.members.contains(&package.dir));
            is_member.then(|| workspace.libraries.iter().find_map(&pick))?
        })
    }
}

/// Reads the manifest in a directory: stops the climb with what it says, or
/// goes on to the directory above. Ruby's own file reads Ruby's.
pub(crate) type Read<T> = fn(&Path) -> ControlFlow<Option<Arc<T>>>;

/// What `read` finds in the nearest directory at or above `dir` where it
/// stops the climb, `None` when it stops nowhere. Each directory climbed
/// through keeps the answer in `memo`, so no directory is read twice.
fn nearest<T: ?Sized>(
    memo: &DashMap<PathBuf, Option<Arc<T>>>,
    dir: &Path,
    read: Read<T>,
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
    let path = read_source(&manifest)
        .ok()
        .flatten()
        .and_then(|text| go_module_path(&text));
    ControlFlow::Break(path.map(|path| {
        Arc::new(GoModule {
            root: dir.to_path_buf(),
            path,
        })
    }))
}

/// The module path of a `go.mod`'s `module` directive, which may be quoted
/// and followed by a comment.
#[must_use]
pub fn go_module_path(go_mod: &str) -> Option<String> {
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

/// The workspace `dir/Cargo.toml` roots, when it has a `[workspace]` table.
fn read_workspace(dir: &Path) -> ControlFlow<Option<Arc<RustWorkspace>>> {
    let Some(manifest) = read_manifest(dir) else {
        return ControlFlow::Continue(());
    };
    let Some(members) = cargo_packages(dir, &manifest) else {
        return ControlFlow::Continue(());
    };
    let packages = || {
        let members = members
            .iter()
            .map(|(dir, manifest)| (dir.as_path(), manifest));
        members.chain([(dir, &manifest)])
    };
    ControlFlow::Break(Some(Arc::new(RustWorkspace {
        members: packages().map(|(dir, _)| dir.to_path_buf()).collect(),
        libraries: packages()
            .filter_map(|(dir, manifest)| library(dir, manifest))
            .collect(),
    })))
}

/// The directories of the packages that are members of the workspace
/// `manifest`, the `Cargo.toml` in `dir`, roots, but for the one in `dir`.
/// `None` without a `[workspace]` table.
#[must_use]
pub fn cargo_members(dir: &Path, manifest: &toml::Table) -> Option<Vec<PathBuf>> {
    let packages = cargo_packages(dir, manifest)?.into_iter();
    Some(packages.map(|(dir, _)| dir).collect())
}

/// The members [`cargo_members`] gives, each with its manifest: those the
/// table lists, and by Cargo's rule each package below `root` that one of them
/// or the root takes from a directory.
fn cargo_packages(root: &Path, manifest: &toml::Table) -> Option<Vec<(PathBuf, toml::Table)>> {
    let workspace = manifest.get("workspace")?.as_table()?;
    let own_dir = normalize_path(root);
    let excluded: Vec<PathBuf> = strings(workspace, "exclude")
        .map(|path| normalize_path(&root.join(path)))
        .collect();
    let taken_by = |dir: &Path, manifest: &toml::Table| -> Vec<PathBuf> {
        let dirs = dependencies(manifest).filter_map(|(name, dependency)| {
            let (dir, dependency) = if dependency.get("workspace").is_some() {
                (root, workspace.get("dependencies")?.get(name)?)
            } else {
                (dir, dependency)
            };
            let path = dependency.get("path")?.as_str()?;
            Some(normalize_path(&dir.join(path)))
        });
        dirs.filter(|dir| dir.starts_with(&own_dir))
            .filter(|dir| !excluded.iter().any(|ex| dir.starts_with(ex)))
            .filter(|dir| dir.join(CARGO_MANIFEST).is_file())
            .collect()
    };
    let mut found: VecDeque<PathBuf> = strings(workspace, "members")
        .flat_map(|pattern| members(root, pattern, CARGO_MANIFEST, &excluded))
        .chain(taken_by(root, manifest))
        .collect();
    let mut known = HashSet::from([own_dir.clone()]);
    let mut packages = Vec::new();
    while let Some(dir) = found.pop_front() {
        if known.insert(dir.clone()) {
            let manifest = read_manifest(&dir).unwrap_or_default();
            found.extend(taken_by(&dir, &manifest));
            packages.push((dir, manifest));
        }
    }
    Some(packages)
}

/// The directories of the packages that the `pnpm-workspace.yaml` in `dir`
/// lists, as [`npm_members`] reads its patterns. `None` without that file.
#[must_use]
pub fn pnpm_members(dir: &Path) -> Option<Vec<PathBuf>> {
    let manifest = read_source(&dir.join("pnpm-workspace.yaml")).ok()??;
    let outline = DataOutline::of(&manifest, DataFormat::Yaml)?;
    let is_list = |entry: &&DataEntry| entry.key == DataKey::Name("packages".to_owned());
    let list = outline.entries.iter().find(is_list);
    let items = list.into_iter().flat_map(|list| &list.entries);
    let patterns = items.filter_map(|item| Some(unquoted(item.value.as_deref()?)));
    Some(npm_members(dir, &patterns.collect::<Vec<_>>()))
}

/// The directories of the packages that `patterns`, the `workspaces` of the
/// `package.json` in `dir`, list. One that starts with `!` takes a package
/// out of what the globs list, wherever it stands among them.
#[must_use]
pub fn npm_members(dir: &Path, patterns: &[&str]) -> Vec<PathBuf> {
    let excluded: Vec<PathBuf> = patterns
        .iter()
        .filter_map(|pattern| pattern.strip_prefix('!'))
        .flat_map(|pattern| members(dir, pattern, NPM_MANIFEST, &[]))
        .collect();
    patterns
        .iter()
        .filter(|pattern| !pattern.starts_with('!'))
        .flat_map(|pattern| members(dir, pattern, NPM_MANIFEST, &excluded))
        .collect()
}

/// The package `dir/Cargo.toml` describes, when it has a `[package]` table.
fn read_package(dir: &Path) -> ControlFlow<Option<Arc<RustPackage>>> {
    let manifest = read_manifest(dir).filter(|manifest| manifest.contains_key("package"));
    let Some(manifest) = manifest else {
        return ControlFlow::Continue(());
    };
    let dirs =
        dependencies(&manifest).filter_map(|(_, dependency)| dependency.get("path")?.as_str());
    let taken = dirs.filter_map(|path| {
        let dir = normalize_path(&dir.join(path));
        library(&dir, &read_manifest(&dir)?)
    });
    ControlFlow::Break(Some(Arc::new(RustPackage {
        dir: dir.to_path_buf(),
        library: library(dir, &manifest),
        taken: taken.collect(),
    })))
}

/// The root files the package `dir/Cargo.toml` describes names.
fn read_roots(dir: &Path) -> ControlFlow<Option<Arc<[PathBuf]>>> {
    let manifest = read_manifest(dir).filter(|manifest| manifest.contains_key("package"));
    let Some(manifest) = manifest else {
        return ControlFlow::Continue(());
    };
    let lists = ["bin", "test", "example", "bench"].into_iter();
    let lists = lists.filter_map(|kind| manifest.get(kind)?.as_array());
    let targets = manifest.get("lib").into_iter().chain(lists.flatten());
    let roots = targets.filter_map(|target| target.get("path")?.as_str());
    let roots = roots.map(|root| normalize_path(&dir.join(root)));
    ControlFlow::Break(Some(roots.collect()))
}

/// The names, in the code of the package `dir/Cargo.toml` describes, of the
/// crates it depends on but for those it takes from a directory.
fn read_dependencies(dir: &Path) -> ControlFlow<Option<Arc<HashSet<String>>>> {
    let manifest = read_manifest(dir).filter(|manifest| manifest.contains_key("package"));
    let Some(manifest) = manifest else {
        return ControlFlow::Continue(());
    };
    let shared = dir.ancestors().find_map(|dir| {
        let mut root = read_manifest(dir)?;
        Some(
            root.get_mut("workspace")?
                .as_table_mut()?
                .remove("dependencies"),
        )
    });
    let shared = shared.flatten();
    let has = |dependency: &toml::Value, key| dependency.get(key).is_some();
    let (mut outside, mut inside) = (HashSet::new(), HashSet::new());
    for (name, dependency) in dependencies(&manifest) {
        let is_outside = if has(dependency, "workspace") {
            let shared = shared.as_ref().and_then(|shared| shared.get(name));
            shared.is_some_and(|dependency| !has(dependency, "path"))
        } else {
            !has(dependency, "path")
        };
        let names = if is_outside {
            &mut outside
        } else {
            &mut inside
        };
        names.insert(name.replace('-', "_"));
    }
    outside.retain(|name| !inside.contains(name));
    ControlFlow::Break(Some(Arc::new(outside)))
}

/// The dependencies of the package `manifest` describes, of every kind and for
/// every platform, each with the name its code has for it.
fn dependencies(manifest: &toml::Table) -> impl Iterator<Item = (&String, &toml::Value)> {
    let targets = manifest.get("target").and_then(toml::Value::as_table);
    let targets = targets.into_iter().flat_map(toml::Table::values);
    let packages = std::iter::once(manifest).chain(targets.filter_map(toml::Value::as_table));
    packages.flat_map(|package| {
        let kinds = ["dependencies", "dev-dependencies", "build-dependencies"];
        kinds
            .into_iter()
            .filter_map(|kind| package.get(kind)?.as_table())
            .flatten()
    })
}

/// `dir/Cargo.toml`, parsed. `None` when there is none or it is no TOML.
fn read_manifest(dir: &Path) -> Option<toml::Table> {
    let path = dir.join(CARGO_MANIFEST);
    if !path.is_file() {
        return None;
    }
    toml::from_str(&read_source(&path).ok()??).ok()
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
/// that lies in none of `excluded`, when it holds a `manifest`. The package at
/// `root` is in its workspace without being listed.
fn members(root: &Path, pattern: &str, manifest: &str, excluded: &[PathBuf]) -> Vec<PathBuf> {
    let mut dirs = vec![root.to_path_buf()];
    let mut globbed = false;
    for component in Path::new(pattern).components() {
        let Component::Normal(part) = component else {
            dirs = dirs.iter().map(|dir| dir.join(component)).collect();
            continue;
        };
        if part == "**" {
            globbed = true;
            dirs = dirs.into_iter().flat_map(with_subdirectories).collect();
            continue;
        }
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
    // Only a member a glob found is excluded: one listed by name is meant.
    dirs.into_iter()
        .map(|dir| normalize_path(&dir))
        .filter(|dir| *dir != normalize_path(root))
        .filter(|dir| !globbed || !excluded.iter().any(|ex| dir.starts_with(ex)))
        .filter(|dir| dir.join(manifest).is_file())
        .collect()
}

/// `dir` and every directory below it that a walk visits, by no symbolic link.
fn with_subdirectories(dir: PathBuf) -> Vec<PathBuf> {
    let is_visited = |dir: &Path| {
        let name = dir.file_name().and_then(|name| name.to_str());
        !dir.is_symlink() && dir.is_dir() && name.is_none_or(|name| !SKIP_DIRS.contains(&name))
    };
    let mut found = vec![dir];
    let mut at = 0;
    while let Some(dir) = found.get(at) {
        found.extend(entries(dir, is_visited));
        at += 1;
    }
    found
}

/// The directories in `dir`, sorted.
pub(crate) fn subdirectories(dir: &Path) -> Vec<PathBuf> {
    entries(dir, Path::is_dir)
}

/// The paths in `dir` that `keep` accepts, sorted.
pub(crate) fn entries(dir: &Path, keep: fn(&Path) -> bool) -> Vec<PathBuf> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_module_directive_may_be_quoted_and_commented() {
        assert_eq!(
            go_module_path("// header\nmodule example.com/m // the module\n\ngo 1.22\n"),
            Some("example.com/m".to_string())
        );
        assert_eq!(
            go_module_path("module \"example.com/q\"\n"),
            Some("example.com/q".to_string())
        );
        assert_eq!(go_module_path("modules x\ngo 1.22\n"), None);
    }
}

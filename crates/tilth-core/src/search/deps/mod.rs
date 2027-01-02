//! File-level dependency analysis: what a file imports and what imports it.
//! `analyze_deps` returns the data; the `tilth` binary renders it for
//! `tilth_deps`.

pub(super) mod bound;
mod definers;
mod dependents;
mod importers;
mod names;
mod offers;
mod reached;
pub(super) mod taken;
#[cfg(test)]
mod tests;

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use dashmap::DashMap;

use crate::bloom::BloomFilterCache;
use crate::canonical;
use crate::error::TilthError;
use crate::imports::{Unit, is_external, reached_by_import};
use crate::lang::import_rules::Import;
use crate::lang::table::spec;
use crate::lang::{detect_file_type, refine_lang};
use crate::manifests::Manifests;
use crate::outline::outline_entries;
use crate::parsed::Parsed;
use crate::search::scope::Caller;
use crate::search::walk::{Walk, WalkConfig};
use crate::types::{FileType, Lang};
use dependents::{Target, Wide, add_importers, callers_of, in_order};
use importers::{PassesOn, Search, importers_of, with_reexport_importers};
use names::Exports;
pub use offers::MAX_EXPORTED_SYMBOLS;
use offers::Offers;
use reached::reached;
use taken::{User, Uses};

/// Result of a full dependency analysis for a single file.
#[derive(Debug)]
pub struct DepsResult {
    /// The file analysed.
    pub target: PathBuf,
    /// What it uses of the project, sorted by path: the units that its
    /// imports name, those that a path or a name in its code leads to without
    /// one, and the files of its package whose names it uses. Where an import
    /// names a package, they are the files that define what it uses of it.
    pub uses_local: Vec<LocalDep>,
    /// The modules it imports that lead to no file of the project, sorted,
    /// without those of its language's standard library where tilth knows
    /// them. See [`Self::looks_up_imports`].
    pub uses_external: Vec<String>,
    /// Every file that calls one of the target's symbols, uses one of its
    /// types or imports it: those an import or the package ties, then those
    /// only a name does, by their `other_definers`. Among equals the target's
    /// directory comes first, then test code after the rest, then the path.
    pub used_by: Vec<Dependent>,
    /// Code files skipped for size although they name one of the target's
    /// symbols or its module, so they may be dependents nobody checked.
    pub skipped_large: Vec<PathBuf>,
    /// How many names it defines that another file can use.
    pub exported_count: usize,
    /// The names left out of the call-site search in the files that do not
    /// import this one, because it has more than one search takes. Empty when
    /// every name was searched.
    pub unsearched: Vec<String>,
    /// Whether what uses the target imports it, by an import tilth resolves,
    /// so a dependent no import confirms is one found by name only. Where it
    /// does not (Java, Ruby, a Go test file, a C source file, whose header is what
    /// others include), a call on a value (`till.open()`) is by name in every
    /// file, a real dependent's too.
    pub importable: bool,
}

impl DepsResult {
    /// Whether the target's types are the first of its names to be searched
    /// for: its language uses another file's types without an import of the
    /// file.
    #[must_use]
    pub fn searches_types_first(&self) -> bool {
        match detect_file_type(&self.target) {
            FileType::Code(lang) => spec(lang).imports.names_type.is_some(),
            _ => false,
        }
    }

    /// Whether tilth looks for the files that the target's imports name. In a
    /// language whose files do not say what module they are in (Swift), one of
    /// the project's own is among `uses_external`.
    #[must_use]
    pub fn looks_up_imports(&self) -> bool {
        let FileType::Code(lang) = detect_file_type(&self.target) else {
            return true;
        };
        let imports = &spec(lang).imports;
        imports.resolver.is_some() || !imports.opens.is_empty()
    }
}

/// A local file or package the target uses, with the names it uses from it.
#[derive(Debug)]
pub struct LocalDep {
    /// A file, or the package a Go import names.
    pub unit: Unit,
    /// The names it takes from the unit, sorted: those an import binds, those
    /// it reaches through them, and those it uses of a file beside it in its
    /// package. Empty when an import takes no name.
    pub symbols: Vec<String>,
}

/// A file that depends on the target: it calls one of the target's names,
/// uses one of its types, or imports it.
#[derive(Debug)]
pub struct Dependent {
    /// The file.
    pub path: PathBuf,
    /// Its calls of the target's names and uses of its types, sorted.
    pub calls: Vec<Call>,
    /// Whether it is a test file, by its path. A file that is none can hold
    /// test code: see `Call::in_test`.
    pub is_test: bool,
    /// This file's import statements that name the target, a thing it
    /// defines or `via`, or that give a name in the file the target's
    /// meaning, sorted. Empty when none does.
    pub import_lines: Vec<ImportLine>,
    /// The file this one imports the target through: a file that
    /// re-exports it (`index.ts`, `__init__.py`, `export … from`). `None`
    /// when the file imports the target itself, or does not import it.
    pub via: Option<PathBuf>,
    /// The file is in the target's package, so it reaches the target's
    /// names without an import: in Go, a file of the same directory with
    /// the same `package` clause; in Java, Kotlin and Scala, a file of any
    /// of the three that declares the same package; in C# and PHP, one with
    /// code in the same namespace.
    pub same_package: bool,
    /// Of the names that alone tie it to the target, how many other files in
    /// the scope define the rarest. The more there are, the likelier it means
    /// one of them. 0 where no name alone ties it.
    pub other_definers: usize,
}

impl Dependent {
    /// How the file is tied to the target: by the surest tie of its imports,
    /// its package and its calls.
    #[must_use]
    pub fn link(&self) -> Link {
        let of_file = if !self.import_lines.is_empty() {
            Link::Imports
        } else if self.same_package {
            Link::SamePackage
        } else {
            Link::ByName
        };
        let of_calls = self.calls.iter().map(|call| call.link);
        of_calls.fold(of_file, Link::min)
    }

    /// Whether test code alone ties it to the target.
    fn is_all_tests(&self) -> bool {
        self.is_test
            || self.calls.iter().all(|call| call.in_test)
                && self.import_lines.iter().all(|import| import.in_test)
    }
}

/// An import statement of a dependent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ImportLine {
    /// Its first line, 1-based.
    pub line: u32,
    /// It sits in test code inside the file, as `Call::in_test` says.
    pub in_test: bool,
}

impl ImportLine {
    /// One outside test code, as every import is in a language that keeps its
    /// tests in files of their own.
    const fn outside_tests(line: u32) -> Self {
        Self {
            line,
            in_test: false,
        }
    }
}

/// One call of a target's name in a dependent, or a use of one of its types
/// that is no call: in a signature, after `extends`, before a static member.
/// Such a use is there once for each scope that has one, by its first line.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Call {
    /// Where the call or the use sits.
    pub caller: Caller,
    /// The target's name it is of.
    pub name: String,
    /// The 1-based line of the call or the use.
    pub line: u32,
    /// What ties it to the target.
    pub link: Link,
    /// It sits in test code inside a file that need not be a test file, as
    /// `CallerMatch::in_test` says.
    pub in_test: bool,
}

/// How a dependent, or one call in it, is tied to the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Link {
    /// An import of the target ties it: for a call, an import binds the
    /// first name the call is written with, or the name says its package
    /// (`com.example.Engine.start()`), which needs none.
    Imports,
    /// It is in the target's package, which needs no import.
    SamePackage,
    /// It uses a name the target defines, which another definition may own.
    ByName,
}

/// Analyse the dependency graph for `path`, a file of any kind, within
/// `scope`, walking it as `config` says. A file in no language is not read:
/// it has only the files that import it. The paths in the result are
/// canonical.
pub fn analyze_deps(
    path: &Path,
    scope: &Path,
    bloom: &BloomFilterCache,
    config: WalkConfig,
) -> Result<DepsResult, TilthError> {
    // Canonicalize both, so the walk names files the way import resolution
    // and the target do: through a symlinked scope (any path under `/tmp`
    // on macOS) they would never compare equal. Every path returned is
    // canonical.
    let resolved = |path: &Path| {
        canonical::path(path).map_err(|source| TilthError::IoError {
            path: path.to_path_buf(),
            source,
        })
    };
    let (path, scope) = (&resolved(path)?, &resolved(scope)?);
    let walk = Walk::new(scope, config);
    // Every resolution of this call reads `go.mod` and `Cargo.toml` through
    // this one value, so each is found and read once.
    let manifests = &Manifests::default();

    let lang = match detect_file_type(path) {
        FileType::Code(lang) => Some(lang),
        _ => None,
    };
    let parsed = read_target(path, lang)?;
    let entries = parsed.as_ref().map_or_else(Vec::new, outline_entries);
    let importable = lang.is_none_or(|lang| reached_by_import(path, lang, manifests));
    let offers = Offers::of(parsed.as_ref(), &entries, importable);
    let exported_count = offers.count();

    // The files that import this one. What their import statements name
    // is what other files use, so past the cap those names are searched
    // first.
    let mut skipped_large = Vec::new();
    let known = &DashMap::new();
    let direct = importers_of(
        &[(path.clone(), PassesOn::Module)],
        Search {
            walk,
            manifests,
            names: &[],
            known,
            through: false,
        },
        &mut skipped_large,
    )?;
    let mut exports = parsed.as_ref().and_then(|parsed| Exports::of(path, parsed));
    let types: HashSet<&str> = exports.iter().flat_map(Exports::types).collect();
    let unexported = offers.unexported().clone();
    let (searched, unsearched) = offers.chosen(&direct, &types);

    let (uses_local, uses_external) = parsed
        .as_ref()
        .map(|parsed| uses(path, parsed, walk, manifests))
        .transpose()?
        .unwrap_or_default();

    // Files that import the target, whether or not they call it, and the
    // files that import it through a re-exporting file. The names keep the
    // second kind honest: a file that imports the other for something else
    // does not depend on the target.
    let every_name = searched.iter().chain(&unsearched).chain(&unexported);
    let every_name: Vec<String> = every_name.cloned().collect();
    let importers = with_reexport_importers(
        path,
        direct,
        Search {
            walk,
            manifests,
            names: &every_name,
            known,
            through: true,
        },
        &mut skipped_large,
    )?;

    let searched: HashSet<String> = searched.into_iter().collect();
    if let Some(exports) = &mut exports {
        exports.retain(&searched);
    }
    let names = Wide {
        searched,
        unexported,
        every: every_name.into_iter().collect(),
    };
    let target = Target::new(
        path,
        lang,
        parsed.as_ref(),
        &entries,
        names,
        exports,
        importable,
    );
    let mut found = callers_of(
        &target,
        &importers,
        walk,
        manifests,
        bloom,
        &mut skipped_large,
    )?;
    add_importers(&mut found, importers, scope);

    // The target is no dependent of its own, whatever it holds.
    skipped_large.retain(|file| file != path);
    skipped_large.sort();
    skipped_large.dedup();
    Ok(DepsResult {
        target: path.clone(),
        uses_local,
        uses_external,
        used_by: in_order(found, path),
        skipped_large,
        exported_count,
        unsearched,
        importable,
    })
}

/// The target at `path`, parsed. Any file can be imported, but only one in a
/// language is read, for its own imports and the names it defines: another
/// may be a picture or an archive.
fn read_target(path: &Path, lang: Option<Lang>) -> Result<Option<Parsed>, TilthError> {
    let unreadable = |source| TilthError::IoError {
        path: path.to_path_buf(),
        source,
    };
    if path.is_dir() {
        return Err(unreadable(std::io::ErrorKind::IsADirectory.into()));
    }
    let Some(lang) = lang else {
        return Ok(None);
    };
    let text = crate::source::read_source(path).map_err(unreadable)?;
    Ok(text.and_then(|text| {
        let lang = refine_lang(lang, path, &text);
        Parsed::new(text, lang)
    }))
}

/// The code file at `path`, parsed. `None` when it cannot be read.
pub(super) fn read_code(path: &Path) -> Option<Parsed> {
    let FileType::Code(lang) = detect_file_type(path) else {
        return None;
    };
    read_target(path, Some(lang)).ok().flatten()
}

/// What the file at `path` uses: the local files and packages, by path, each
/// with the names taken from it, and the external modules, sorted.
fn uses(
    path: &Path,
    parsed: &Parsed,
    walk: Walk<'_>,
    manifests: &Manifests,
) -> Result<(Vec<LocalDep>, Vec<String>), TilthError> {
    let lang = parsed.lang();
    let user = User::new(path, parsed);
    // What the imports name, whether or not a name is used from it: a file,
    // or the package a Go import names.
    let mut used = user.uses(manifests);
    for written in user.paths() {
        for taken in written.takes(path, lang, manifests) {
            used.add(taken);
        }
    }
    let Uses { local, elsewhere } = used;
    // A path can lead back to the file it stands in.
    let local = local.into_iter().filter(|taken| taken.unit.path() != path);
    let imported = local.map(|taken| {
        let names = user.takes(&taken);
        (taken.unit, names)
    });
    let beside = user.takes_from_package().into_iter();
    let beside = beside
        .filter(|(_, names)| !names.is_empty())
        .map(|(file, names)| (Unit::File(file), names));
    let mut units: Vec<(Unit, BTreeSet<String>)> = imported.chain(beside).collect();
    let reached = reached(path, parsed, walk.scope, walk.config)?;
    for (file, names) in reached.files {
        match units.iter_mut().find(|(unit, _)| unit.path() == file) {
            Some((_, known)) => known.extend(names),
            None => units.push((Unit::File(file), names)),
        }
    }
    units.sort_by(|(a, _), (b, _)| a.path().cmp(b.path()));
    let uses_local = units.into_iter().map(|(unit, names)| LocalDep {
        unit,
        symbols: names.into_iter().collect(),
    });

    // Rust's `use shop::Till` can name what the file's own `mod shop` holds.
    let is_own = |import: &Import| {
        let first = import.source.split_once("::").map(|(first, _)| first);
        first.is_some_and(|first| user.own().is_module(first) || user.own().holds(first))
    };
    // External deps: one per module the imports name that is not local
    let external = elsewhere.into_iter().filter(|import| {
        is_external(&import.source, lang)
            && !is_own(import)
            && !reached.led.contains(&import.source)
            && !is_stdlib(&import.source, lang)
    });
    let mut uses_external: Vec<String> = external.map(|import| import.source.clone()).collect();
    uses_external.sort();
    uses_external.dedup();
    Ok((uses_local.collect(), uses_external))
}

/// Returns true if the import source is a standard library module.
/// Agents can't navigate into stdlib — showing these is noise.
fn is_stdlib(source: &str, lang: Lang) -> bool {
    spec(lang).stdlib.matches(source)
}

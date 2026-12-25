//! File-level dependency analysis: what a file imports and what imports it.
//! `analyze_deps` returns the data; the `tilth` binary renders it for
//! `tilth_deps`.

pub(super) mod bound;
mod names;
pub(super) mod taken;

use crate::canonical;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dashmap::DashMap;
use tree_sitter::Node;

use crate::error::TilthError;
use crate::imports::{Taken, Unit, is_external, reached_by_import, resolves_imports, written_out};
use crate::lang::import_rules::{
    Binding, CommonJsExport, Import, ImportRules, Members, Passes, Reference,
};
use crate::lang::table::spec;
use crate::lang::{
    detect_file_type, detect_file_type_with_content, is_test_file, manifest_root, refine_lang,
};
use crate::lines::LineRange;
use crate::manifests::Manifests;
use crate::outline::outline_entries;
use crate::parsed::Parsed;
use crate::search::callers::{CallerMatch, Scan, call_sites_at, split_scans, walk_naming};
use crate::search::scope::{Caller, after_qualifier, is_word_char, receiver};
use crate::search::walk::{Walk, WalkConfig};
use crate::source::{file_mentions, mentions, mentions_of};
use crate::types::{FileType, Lang, OutlineEntry, OutlineKind};
use bound::Names;
use names::{Exports, Meaning, Nearer, Parts, parts};
use taken::{User, Uses};

/// How many of a file's names the call-site search looks for in the files
/// that do not import it. Each name widens the walk's pre-filter, and a file
/// with hundreds of names would parse most of the tree. A file that imports it
/// is searched for every name. Past this many, the file's types come first in a
/// language that names another file's types without an import of the file;
/// then the names other files import by name, the most imported first; then
/// the longest, with the methods an interface only declares last. A short
/// name (`new`, `fmt`) is one other files define too, so its calls say least
/// about this file.
pub const MAX_EXPORTED_SYMBOLS: usize = 25;

/// Result of a full dependency analysis for a single file.
#[derive(Debug)]
pub struct DepsResult {
    /// The file analysed.
    pub target: PathBuf,
    /// What it uses of the project, sorted by path: the units its imports
    /// name, and the files that define what it calls.
    pub uses_local: Vec<LocalDep>,
    /// The modules it imports from outside the project and its language's
    /// standard library, sorted.
    pub uses_external: Vec<String>,
    /// Every file that calls one of the target's symbols, uses one of its
    /// types or imports it, same directory first, then non-tests before
    /// tests, then by path.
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
    /// Whether it is a test file, by its path.
    pub is_test: bool,
    /// The first lines of this file's import statements that name the
    /// target, a thing it defines or `via`, or that give a name in the file
    /// the target's meaning. Empty when none does.
    pub import_lines: Vec<u32>,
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
    bloom: &crate::index::bloom::BloomFilterCache,
    config: WalkConfig,
) -> Result<DepsResult, TilthError> {
    // Canonicalize both, so the walk names files the way import resolution
    // and the target do: through a symlinked scope (any path under `/tmp`
    // on macOS) they would never compare equal. Every path returned is
    // canonical.
    let path = &canonical::path(path).map_err(|e| TilthError::IoError {
        path: path.to_path_buf(),
        source: e,
    })?;
    let scope = &canonical::path(scope).map_err(|e| TilthError::IoError {
        path: scope.to_path_buf(),
        source: e,
    })?;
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
    // A source file's prototypes are of what it calls itself.
    let header = parsed.as_ref().filter(|_| importable);
    let prototypes = header.map_or_else(Vec::new, prototypes);
    let names = parsed.as_ref().map_or_else(Vec::new, |parsed| {
        exported_names(&entries, &prototypes, parsed.lang())
    });
    let exported_count = names.len();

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
    let declared = [declared_only(&entries), prototypes.into_iter().collect()];
    let (searched, unsearched) = choose_names(names, &direct, &types, &declared);

    let (uses_local, uses_external) = parsed
        .as_ref()
        .map(|parsed| uses(path, parsed, manifests))
        .unwrap_or_default();

    // Files that import the target, whether or not they call it, and the
    // files that import it through a re-exporting file. The names keep the
    // second kind honest: a file that imports the other for something else
    // does not depend on the target.
    let every_name: Vec<String> = searched.iter().chain(&unsearched).cloned().collect();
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

/// The names `entries` and their members only declare, without a body: an
/// interface's or a trait's methods.
fn declared_only(entries: &[OutlineEntry]) -> HashSet<&str> {
    let with_members = entries
        .iter()
        .chain(entries.iter().flat_map(|e| &e.children));
    let (declared, bodied): (Vec<_>, Vec<_>) = with_members.partition(|entry| entry.bodiless);
    let bodied: HashSet<&str> = bodied.iter().flat_map(|entry| entry.names()).collect();
    let declared = declared.iter().flat_map(|entry| entry.names());
    declared.filter(|name| !bodied.contains(name)).collect()
}

/// The names of the target that calls are looked for of.
struct Wide {
    /// In any file.
    searched: HashSet<String>,
    /// In a file that imports the target, where a call that the import ties
    /// says enough of any name.
    every: HashSet<String>,
}

/// The file whose dependents are looked for, as the files that use it see it.
struct Target<'a> {
    path: &'a Path,
    lang: Option<Lang>,
    names: Wide,
    /// The names only its own build package can use.
    private_names: HashSet<String>,
    /// The nearest directory above it with a manifest of its language.
    /// Files under it count as the target's build package, which keeps every
    /// call its other crates (tests, binaries) may make.
    build_package: Option<&'a Path>,
    /// The names it declares at its top level, which an import of all of
    /// them binds: a call can be written through one, `Engine.start(e)`.
    top_level: HashSet<&'a str>,
    /// What its names mean in another file, in a language that needs no
    /// import of the file for them.
    exports: Option<Exports<'a>>,
    /// What uses it imports it, by an import that `Importer`s hold.
    is_importable: bool,
}

impl<'a> Target<'a> {
    fn new(
        path: &'a Path,
        lang: Option<Lang>,
        parsed: Option<&Parsed>,
        entries: &'a [OutlineEntry],
        names: Wide,
        exports: Option<Exports<'a>>,
        is_importable: bool,
    ) -> Self {
        let private_names = parsed.and_then(|parsed| {
            let names = spec(parsed.lang()).imports.private_names?;
            Some(names(parsed.root(), parsed.text()))
        });
        let top_level = entries.iter().filter(|e| e.kind != OutlineKind::Import);
        Self {
            path,
            lang,
            names,
            private_names: private_names.unwrap_or_default(),
            build_package: manifest_root(path, lang.as_slice()),
            top_level: top_level.flat_map(OutlineEntry::names).collect(),
            exports,
            is_importable,
        }
    }

    /// `parsed`, the file at `path`, as a dependent, for its use of the names
    /// of the target. `None` for the target itself, whose
    /// calls are references to itself, and for a file with nothing that can
    /// reach it.
    fn dependent(
        &self,
        path: &Path,
        parsed: &Parsed,
        importer: Option<&Importer>,
        manifests: &Manifests,
        scope: &Path,
    ) -> Option<Found> {
        if path == self.path {
            return None;
        }
        let Wide { searched, every } = &self.names;
        let looked_for = if importer.is_some() { every } else { searched };
        let (names, sites): (Vec<_>, Vec<_>) = call_sites_at(path, looked_for, parsed)
            .into_iter()
            .map(|(node, name, site)| (node, (name, site)))
            .unzip();
        let bindings = importer.map_or(&[][..], |importer| &importer.bindings);
        let imports = &spec(parsed.lang()).imports;
        let members = imports.package.as_ref().map(|package| &package.members);
        let is_by_directory = matches!(members, Some(Members::Directory { .. }));
        let of_file = (importer.is_some() || is_by_directory).then(|| Names::new(parsed));
        let imported = importer.zip(of_file.as_ref());
        let exports = self.exports.as_ref();
        let reading = exports.and_then(|exports| exports.read(path, parsed, &sites, bindings));
        // A file that declares the target as its module (through `#[path]`)
        // is of its build package, whatever its place.
        let declares_target = importer.is_some_and(|i| i.via.is_none() && i.declares);
        let other_package = !self.private_names.is_empty()
            && !declares_target
            && manifest_root(path, self.lang.as_slice()) != self.build_package;
        let reading = reading.unwrap_or_default();
        let meanings = reading.calls.into_iter().map(Some);
        // `os.Open()`: a package that is a directory passes on no function of
        // another.
        let is_elsewhere = |callee: Node| {
            let through = receiver(callee, parsed.text()).unwrap_or_default();
            let module = Binding::source(through);
            let names = of_file.as_ref().filter(|_| is_by_directory);
            let first = first_name(callee, parsed).unwrap_or(callee);
            !bindings.contains(&module)
                && names.is_some_and(|names| names.binds(&module) && !names.is_own(first, false))
        };
        let calls = names
            .into_iter()
            .zip(sites)
            .zip(meanings.chain(std::iter::repeat(None)))
            .filter(|((_, (name, _)), _)| !(other_package && self.private_names.contains(name)))
            .filter_map(|((node, (name, m)), meaning)| {
                let is_elsewhere = is_elsewhere(node);
                if is_elsewhere && self.is_importable {
                    return None;
                }
                let mut link = link(node, parsed, &m, imported, &self.top_level);
                if link != Link::Imports && self.is_at_the_path_of(node, path, parsed, manifests) {
                    link = Link::Imports;
                }
                if let Some(Meaning::Target(said) | Meaning::UnlessNearer(said, _)) = meaning {
                    link = link.min(said);
                }
                if reading.same_package && !is_elsewhere {
                    link = link.min(Link::SamePackage);
                }
                let call = Call {
                    link,
                    caller: m.caller,
                    name,
                    line: m.line,
                };
                let is_looked_for = call.link == Link::Imports || searched.contains(&call.name);
                (is_looked_for && meaning != Some(Meaning::Another)).then_some((call, meaning))
            });
        let uses = reading.uses.into_iter();
        let mut found = Found {
            dependent: Dependent {
                import_lines: reading.import_lines,
                same_package: reading.same_package,
                ..Dependent::new(path.to_path_buf(), scope)
            },
            if_program_wide: Vec::new(),
            is_program_wide: reading.is_program_wide,
            unless_nearer: reading
                .nearer
                .into_iter()
                .map(|n| (n, Vec::new()))
                .collect(),
            defines: reading.defines,
        };
        for (call, meaning) in calls.chain(uses.map(|(call, meaning)| (call, Some(meaning)))) {
            let calls = match meaning {
                Some(Meaning::IfProgramWide) => &mut found.if_program_wide,
                Some(Meaning::UnlessNearer(_, place)) => &mut found.unless_nearer[place].1,
                _ => &mut found.dependent.calls,
            };
            calls.push(call);
        }
        Some(found)
    }

    /// Whether the call of `callee` in `parsed`, the file at `path`, says by a
    /// path from a word of the language's own that this file defines what it
    /// calls: Rust's `crate::classify::classify()`.
    fn is_at_the_path_of(
        &self,
        callee: Node,
        path: &Path,
        parsed: &Parsed,
        manifests: &Manifests,
    ) -> bool {
        let (text, lang) = (parsed.text(), parsed.lang());
        let start = first_name(callee, parsed);
        let written = start.map_or_else(Vec::new, |start| written_out(start, text, lang));
        let mut files = written
            .iter()
            .flat_map(|reference| reference.resolve(path, lang, manifests));
        files.any(|file| canonical::path(&file).is_ok_and(|file| file == self.path))
    }
}

/// What one file's own text says of its use of the target.
struct Found {
    dependent: Dependent,
    /// Its calls of the target's names, and uses of its types, if some file
    /// `is_program_wide`.
    if_program_wide: Vec<Call>,
    /// It imports a package of the target for every file of its program.
    is_program_wide: bool,
    /// Its calls, and uses, that mean the target unless a nearer package has a
    /// type of the name.
    unless_nearer: Vec<(Nearer, Vec<Call>)>,
    /// The types it defines by a name of one of the target's, each with its
    /// package.
    defines: Vec<(Parts, String)>,
}

impl Found {
    /// What it is once every file is read: whether one `is_program_wide`, and
    /// the packages that hold a type of each name the target has one of.
    fn settled(
        self,
        is_program_wide: bool,
        holding: &HashMap<String, HashSet<Parts>>,
    ) -> Dependent {
        let mut dependent = self.dependent;
        if is_program_wide {
            dependent.calls.extend(self.if_program_wide);
        }
        for (nearer, calls) in self.unless_nearer {
            let holding = holding.get(&nearer.word);
            let mut packages = nearer.packages.iter();
            if holding.is_none_or(|holding| !packages.any(|package| holding.contains(package))) {
                dependent.import_lines.extend(nearer.import_line);
                dependent.calls.extend(calls);
            }
        }
        dependent.import_lines.sort_unstable();
        dependent.import_lines.dedup();
        dependent.calls.sort();
        dependent.calls.dedup();
        dependent
    }
}

impl Dependent {
    /// The file at `path` before anything is known of its use of the target.
    fn new(path: PathBuf, scope: &Path) -> Self {
        Self {
            is_test: is_test_file(&path, scope),
            path,
            calls: Vec::new(),
            import_lines: Vec::new(),
            via: None,
            same_package: false,
        }
    }
}

/// The files `walk` finds that use one of the names of `target`, by path. A file it does not read for its size is added to `skipped_large`
/// when its text holds one.
fn callers_of(
    target: &Target<'_>,
    importers: &[Importer],
    walk: Walk<'_>,
    manifests: &Manifests,
    bloom: &crate::index::bloom::BloomFilterCache,
    skipped_large: &mut Vec<PathBuf>,
) -> Result<HashMap<PathBuf, Dependent>, TilthError> {
    let Wide { searched, every } = &target.names;
    if searched.is_empty() {
        return Ok(HashMap::new());
    }
    let importer_of: HashMap<&Path, &Importer> =
        importers.iter().map(|i| (i.path.as_path(), i)).collect();
    let exports = target.exports.as_ref();
    let word = |name| {
        exports
            .map_or(name, |exports| exports.word(name))
            .to_string()
    };
    let mut words: HashSet<String> = searched.iter().map(|name| word(name)).collect();
    let program_wide = exports.and_then(Exports::program_wide);
    let is_only_that = program_wide.is_some_and(|word| words.insert(word.to_string()));
    let (found, mut skipped) = walk_naming(
        |path| {
            let is_importer = every.len() > searched.len() && importer_of.contains_key(path);
            Cow::Borrowed(if is_importer { every } else { &words })
        },
        walk,
        |_| {},
        bloom,
        |path, parsed, _| {
            let importer = importer_of.get(path).copied();
            target.dependent(path, parsed, importer, manifests, walk.scope)
        },
    )?;
    if let Some(word) = program_wide.filter(|_| is_only_that) {
        words.remove(word);
        let names: Vec<&str> = words.iter().map(String::as_str).collect();
        skipped.retain(|file| file_mentions(file, &names));
    }
    skipped_large.extend(skipped);
    let is_program_wide = found.iter().any(|found| found.is_program_wide);
    let mut holding: HashMap<String, HashSet<Parts>> = HashMap::new();
    for (package, word) in found.iter().flat_map(|found| &found.defines) {
        holding
            .entry(word.clone())
            .or_default()
            .insert(package.clone());
    }
    let dependents = found
        .into_iter()
        .map(|found| found.settled(is_program_wide, &holding));
    Ok(dependents
        .filter(|d| !d.calls.is_empty() || !d.import_lines.is_empty())
        .map(|d| (d.path.clone(), d))
        .collect())
}

/// Adds what each of `importers` imports to the dependents `found`, among
/// them the files that import the target and call nothing of it.
fn add_importers(found: &mut HashMap<PathBuf, Dependent>, importers: Vec<Importer>, scope: &Path) {
    for importer in importers {
        let dependent = found
            .entry(importer.path.clone())
            .or_insert_with(|| Dependent::new(importer.path, scope));
        dependent.import_lines.extend(importer.lines);
        dependent.import_lines.sort_unstable();
        dependent.import_lines.dedup();
        dependent.via = importer.via;
    }
}

/// The dependents `found` of `target`: those in its directory first, then
/// non-tests before tests, then by path.
fn in_order(found: HashMap<PathBuf, Dependent>, target: &Path) -> Vec<Dependent> {
    let mut used_by: Vec<Dependent> = found.into_values().collect();
    used_by.sort_by(|a, b| {
        let elsewhere = |d: &Dependent| d.path.parent() != target.parent();
        elsewhere(a)
            .cmp(&elsewhere(b))
            .then_with(|| a.is_test.cmp(&b.is_test))
            .then_with(|| a.path.cmp(&b.path))
    });
    used_by
}

/// The names of the functions `parsed` declares for another file to define.
fn prototypes(parsed: &Parsed) -> Vec<&str> {
    let read = spec(parsed.lang()).imports.prototypes;
    let names = read.map(|read| read(parsed.root())).into_iter().flatten();
    names
        .map(|name| &parsed.text()[name.byte_range()])
        .collect()
}

/// The names other files can use the target by, from its outline `entries`
/// in `lang` and those it only `declared`, as a use spells them: sorted, each
/// once.
fn exported_names<'a>(
    entries: &'a [OutlineEntry],
    declared: &[&'a str],
    lang: Lang,
) -> Vec<String> {
    let mut names = declared.to_vec();
    for entry in entries {
        match entry.kind {
            OutlineKind::Import => {}
            // A clause specifier is a name other files import from here,
            // under its exported name: `export { readPlan as parsePlan }`
            // is used as `parsePlan`. Other export entries (`export * from`,
            // `export default <expr>`) name nothing.
            OutlineKind::Export => {
                if entry.signature.is_some() && spec(lang).names.is_name(&entry.name) {
                    names.push(&entry.name);
                }
            }
            _ => collect_symbol_names(entry, &mut names),
        }
    }
    let mut names: Vec<String> = names
        .into_iter()
        .filter_map(|name| spelled(name, lang))
        .map(str::to_owned)
        .collect();
    names.sort();
    names.dedup();
    names
}

/// What the file at `path` uses: the local files and packages, by path, each
/// with the names taken from it, and the external modules, sorted.
fn uses(path: &Path, parsed: &Parsed, manifests: &Manifests) -> (Vec<LocalDep>, Vec<String>) {
    let lang = parsed.lang();
    let user = User::new(path, parsed);
    // What the imports name, whether or not a name is used from it: a file,
    // or the package a Go import names.
    let Uses {
        mut local,
        elsewhere,
    } = user.uses(manifests);
    // A path in the code can lead to an imported file by another way.
    for taken in user
        .paths()
        .flat_map(|written| written.takes(path, lang, manifests))
    {
        if let Some(known) = local.iter_mut().find(|known| known.unit == taken.unit) {
            known.bindings.extend(taken.bindings);
        }
    }
    let imported = local.into_iter().map(|taken| {
        let names = user.takes(&taken);
        (taken.unit, names)
    });
    let beside = user.takes_from_package().into_iter();
    let beside = beside
        .filter(|(_, names)| !names.is_empty())
        .map(|(file, names)| (Unit::File(file), names));
    let mut uses_local: Vec<LocalDep> = imported
        .chain(beside)
        .map(|(unit, names)| LocalDep {
            unit,
            symbols: names.into_iter().collect(),
        })
        .collect();
    uses_local.sort_by(|a, b| a.unit.path().cmp(b.unit.path()));

    // Rust's `use shop::Till` can name what the file's own `mod shop` holds.
    let is_own = |import: &Import| {
        let first = import.source.split_once("::").map(|(first, _)| first);
        first.is_some_and(|first| user.own().is_module(first) || user.own().holds(first))
    };
    // External deps: one per module the imports name that is not local
    let external = elsewhere.into_iter().filter(|import| {
        is_external(&import.source, lang)
            && !is_own(import)
            && !is_stdlib(&import.source, lang)
            && is_valid_module_path(&import.source)
    });
    let mut uses_external: Vec<String> = external.map(|import| import.source.clone()).collect();
    uses_external.sort();
    uses_external.dedup();
    (uses_local, uses_external)
}

/// How the file's imports of the target, as `importer` found them, tie its
/// call `m` of `callee` in `parsed`: an import binds the first name the call is
/// written with (the called name, in a bare call) or the module it is written
/// through, or an import binds every name of the target and the call is bare or
/// written through one of its `top_level` names. None does where the file gives
/// the first name a meaning of its own. Where a dot follows a value alone, as
/// in Rust, a call is written through a module by `::`.
fn link(
    callee: Node,
    parsed: &Parsed,
    m: &CallerMatch,
    importer: Option<(&Importer, &Names)>,
    top_level: &HashSet<&str>,
) -> Link {
    let (Some((importer, names)), Some(head)) = (importer, m.head.as_deref()) else {
        return Link::ByName;
    };
    let text = parsed.text();
    let is_scoped = text[..callee.start_byte()].trim_end().ends_with("::");
    let can_name_module = is_scoped || !spec(parsed.lang()).call_forms.dot_follows_value;
    let mut written = parts(receiver(callee, text).unwrap_or_default());
    written.push(text[callee.byte_range()].to_string());
    let bound = importer.bindings.iter().any(|binding| match binding {
        Binding::Source { name } => {
            let module = parts(name);
            can_name_module && !module.is_empty() && written.starts_with(&module)
        }
        Binding::Member { name, .. } => name == head,
        Binding::Glob => m.qualifier.is_none() || top_level.contains(head),
    });
    let first = first_name(callee, parsed).unwrap_or(callee);
    if bound && !names.is_own(first, is_scoped) {
        Link::Imports
    } else {
        Link::ByName
    }
}

/// The node of the first name of what the call of `callee` is written through.
/// `None` for a bare call, and where that starts with no name.
fn first_name<'t>(callee: Node, parsed: &'t Parsed) -> Option<Node<'t>> {
    let through = receiver(callee, parsed.text())?;
    let first = through.split(|c| !is_word_char(c)).next()?;
    let first = (!first.is_empty()).then_some(first)?;
    parsed.node_of(first)
}

/// A file found to import one of the files it was searched for.
struct Importer {
    path: PathBuf,
    /// First lines of the statements that name the file.
    lines: Vec<u32>,
    /// The text of those statements, which names what the file imports.
    statements: String,
    /// What those statements take from it.
    bindings: Vec<Binding>,
    /// A Rust `mod name;` among them declares it.
    declares: bool,
    /// The re-exporting file the import goes through, `None` for the target.
    via: Option<PathBuf>,
    /// What the file passes on of what it imports to its own importers.
    passes_on: PassesOn,
}

/// What a file passes on of the target, to the files that import it.
#[derive(Clone, PartialEq, Eq)]
enum PassesOn {
    /// All the target exports, as all the file exports: the target itself, and
    /// a file with `module.exports = require("./target")`.
    Module,
    /// These, each by the name the file exports it under. None in a file that
    /// only uses the target.
    Names(Vec<Binding>),
}

impl Default for PassesOn {
    fn default() -> Self {
        Self::Names(Vec::new())
    }
}

impl PassesOn {
    /// Takes in what else the file passes on, and gives what of it is new.
    fn add(&mut self, other: Self) -> Self {
        let new = match (&mut *self, other) {
            (Self::Module, _) => return Self::default(),
            (Self::Names(known), Self::Names(mut names)) => {
                names.retain(|name| {
                    let is_new = !known.contains(name);
                    if is_new {
                        known.push(name.clone());
                    }
                    is_new
                });
                return Self::Names(names);
            }
            (Self::Names(_), Self::Module) => Self::Module,
        };
        *self = new.clone();
        new
    }

    /// What it is of the target, whose names are `names`, where it is of a file
    /// that `given` is passed on by.
    fn through(self, given: &Self, names: &[String]) -> Self {
        let Self::Names(own) = self else {
            return given.clone();
        };
        let of_target = |binding| given.of_target(binding, names, &|_, _| true);
        Self::Names(own.iter().flat_map(of_target).collect())
    }

    fn is_nothing(&self) -> bool {
        matches!(self, Self::Names(names) if names.is_empty())
    }

    /// The words one of which spells something of the target in a file that
    /// imports this one, where `names` are the target's.
    fn spelled<'a>(&'a self, names: &'a [String]) -> HashSet<&'a str> {
        let Self::Names(given) = self else {
            return HashSet::new();
        };
        let spelled = given.iter().flat_map(|given| match given {
            Binding::Source { name } | Binding::Member { name, .. } => vec![name.as_str()],
            Binding::Glob => names.iter().map(String::as_str).collect(),
        });
        spelled.collect()
    }

    /// What `binding`, by which a file imports this one, is of the target,
    /// where `names` are the target's. `uses` says whether the file spells a
    /// name, after that of a module where one is given.
    fn of_target(
        &self,
        binding: &Binding,
        names: &[String],
        uses: &dyn Fn(Option<&str>, &str) -> bool,
    ) -> Vec<Binding> {
        let Self::Names(given) = self else {
            return vec![binding.clone()];
        };
        let whole = match binding {
            Binding::Source { name } => Some(name),
            Binding::Member { name, member } if member == DEFAULT => Some(name),
            _ => None,
        };
        let is_whole = |of: &str| matches!(binding, Binding::Source { .. }) && of == DEFAULT;
        let of_one = |given: &Binding| match (binding, given) {
            (
                Binding::Member { name, member },
                Binding::Member {
                    name: by,
                    member: of,
                },
            ) if member == by => Some(Binding::member(name, of)),
            (Binding::Source { name }, Binding::Member { name: by, member }) if is_whole(by) => {
                Some(Binding::member(name, member))
            }
            (Binding::Member { name, member: of }, Binding::Source { name: by }) if of == by => {
                Some(Binding::source(name))
            }
            (Binding::Source { name }, Binding::Source { name: by }) if is_whole(by) => {
                Some(Binding::source(name))
            }
            (Binding::Member { member, .. }, Binding::Glob) if names.contains(member) => {
                Some(binding.clone())
            }
            (Binding::Glob, Binding::Glob) => names
                .iter()
                .any(|name| uses(None, name))
                .then_some(Binding::Glob),
            (Binding::Glob, Binding::Source { name } | Binding::Member { name, .. }) => {
                uses(None, name).then(|| given.clone())
            }
            (_, Binding::Glob) => whole
                .filter(|whole| names.iter().any(|name| uses(Some(whole), name)))
                .map(|whole| Binding::source(whole)),
            (_, Binding::Member { name, .. }) => whole
                .filter(|whole| uses(Some(whole), name))
                .map(|whole| Binding::source(whole)),
            (_, Binding::Source { name }) => whole
                .filter(|whole| uses(Some(whole), name))
                .map(|whole| Binding::source(&format!("{whole}.{name}"))),
        };
        given.iter().filter_map(of_one).collect()
    }
}

/// What a file exports as a whole is a member of this name.
const DEFAULT: &str = "default";

/// Whether `text` spells `name` after `module`, or takes the module apart by
/// names: `const { till } = shop`.
fn is_reached_through(text: &str, module: &str, name: &str) -> bool {
    mentions_of(text, module).any(|at| {
        let after = text[at.end..].trim_start();
        let member = ["?.", "::", "."]
            .iter()
            .find_map(|on| after.strip_prefix(on));
        match member {
            Some(member) => {
                let rest = member.trim_start().strip_prefix(name);
                rest.is_some_and(|rest| !rest.starts_with(is_word_char))
            }
            None => {
                let before = text[..at.start].trim_end().strip_suffix('=');
                let names = before.and_then(|before| before.trim_end().strip_suffix('}'));
                let names = names.and_then(|names| Some(names.rsplit_once('{')?.1));
                names.is_some_and(|names| mentions(names.as_bytes(), name))
            }
        }
    })
}

/// The names to search for call sites, and the ones left out: all of
/// them up to `MAX_EXPORTED_SYMBOLS`; past it, the `types` that files use
/// without an import that names this one, then the names the most
/// `importers` name in their import statements, then the names defined
/// with a body before those only `declared` without one, in its order, then
/// the longest.
/// Ranked by how many files mention a name, in the whole tree or in the
/// importers' text, the generic names won: `new`, `default` and `build`
/// took ripgrep's searcher from 14 dependents to 68, nearly all of them
/// false. An import statement names what a file takes from this one. A
/// call of an interface method by name may run any implementation, so it
/// is weaker evidence of a dependent than a call of a function.
fn choose_names(
    names: Vec<String>,
    importers: &[Importer],
    types: &HashSet<&str>,
    declared: &[HashSet<&str>],
) -> (Vec<String>, Vec<String>) {
    if names.len() <= MAX_EXPORTED_SYMBOLS {
        return (names, Vec::new());
    }
    let mut ranked: Vec<(bool, usize, Option<usize>, String)> = names
        .into_iter()
        .map(|name| {
            let imported_by = importers
                .iter()
                .filter(|i| mentions(i.statements.as_bytes(), &name))
                .count();
            let is_type = types.contains(name.as_str());
            // `None`, a name with a body, comes first.
            let declared = declared.iter().position(|names| names.contains(&*name));
            (is_type, imported_by, declared, name)
        })
        .collect();
    ranked.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| b.3.len().cmp(&a.3.len()))
            .then_with(|| a.3.cmp(&b.3))
    });
    let mut searched: Vec<String> = ranked.into_iter().map(|(.., name)| name).collect();
    let unsearched = searched.split_off(MAX_EXPORTED_SYMBOLS);
    (searched, unsearched)
}

/// `direct`, the files that import `target`, followed by every file that
/// imports what one of them passes on of it, as `search` finds them, and so on
/// up the chain. Each file once, with what all its imports of the target
/// and of the files that pass it on bind.
fn with_reexport_importers(
    target: &Path,
    direct: Vec<Importer>,
    search: Search<'_>,
    skipped_large: &mut Vec<PathBuf>,
) -> Result<Vec<Importer>, TilthError> {
    let mut chain = Chain {
        places: HashMap::from([(target.to_path_buf(), None)]),
        importers: Vec::new(),
        next: Vec::new(),
    };
    chain.admit(direct);
    while !chain.next.is_empty() {
        let passing = std::mem::take(&mut chain.next);
        chain.admit(importers_of(&passing, search, skipped_large)?);
    }
    Ok(chain.importers)
}

/// The files that import the target, itself or through one another.
struct Chain {
    /// Where in `importers` each file is, by its canonical path. `None` for
    /// the target.
    places: HashMap<PathBuf, Option<usize>>,
    importers: Vec<Importer>,
    /// The files whose importers are looked up next, and what they pass on.
    next: Vec<(PathBuf, PassesOn)>,
}

impl Chain {
    /// Adds each of `found`. One already known gains what its newly found
    /// import binds, and what that passes on is followed in its turn.
    fn admit(&mut self, found: Vec<Importer>) {
        for mut importer in found {
            let path = canonical::path(&importer.path).unwrap_or_else(|_| importer.path.clone());
            let passes_on = std::mem::take(&mut importer.passes_on);
            let place = match self.places.get(&path) {
                Some(None) => continue,
                Some(&Some(place)) => {
                    self.importers[place].bindings.extend(importer.bindings);
                    place
                }
                None => {
                    self.places.insert(path.clone(), Some(self.importers.len()));
                    self.importers.push(importer);
                    self.importers.len() - 1
                }
            };
            let new = self.importers[place].passes_on.add(passes_on);
            if !new.is_nothing() {
                self.next.push((path, new));
            }
        }
    }
}

/// How an importer walk looks for importers.
#[derive(Clone, Copy)]
struct Search<'a> {
    walk: Walk<'a>,
    /// The project manifests every resolution of the call reads.
    manifests: &'a Manifests,
    /// The names of the file whose importers are looked for.
    names: &'a [String],
    /// The imports of the files read so far: a file is parsed once, however
    /// many files pass the target on.
    known: &'a DashMap<PathBuf, Arc<FileImports>>,
    /// The targets are files that pass it on, and each importer records the
    /// one it imports as its `via`.
    through: bool,
}

/// The files `search` walks that import what one of `targets` (canonical
/// paths) passes on, sorted by path. A file is parsed only when its text names
/// a target's module and can name what it passes on, so the walk parses few
/// files. Files over the size cap whose text holds a target's `module_name` as
/// a word are added to `skipped_large`.
fn importers_of(
    targets: &[(PathBuf, PassesOn)],
    search: Search<'_>,
    skipped_large: &mut Vec<PathBuf>,
) -> Result<Vec<Importer>, TilthError> {
    let wanted = targets.iter();
    let wanted: Vec<Wanted> = wanted
        .map(|(path, passes_on)| Wanted::new(path, passes_on, search))
        .collect();
    let files = super::walk::walker(search.walk)?
        .collect(|| |file: &Path| ControlFlow::Continue(imports_one_of(file, &wanted, search)));
    let (found, too_large) = split_scans(files);
    skipped_large.extend(too_large);
    Ok(found)
}

/// A file whose importers a walk looks for, and the words that pre-filter it.
struct Wanted<'a> {
    /// Its canonical path.
    path: &'a Path,
    passes_on: &'a PassesOn,
    module_name: Option<String>,
    module_stems: Vec<String>,
    /// The directory of the files in its module, and what one's import of it
    /// says in place of a stem.
    around: Option<(PathBuf, &'static [&'static str])>,
    /// What a file that takes something of it spells one of, but for a file
    /// that passes everything on. `None` where it need spell none.
    spelled: Option<HashSet<&'a str>>,
}

impl<'a> Wanted<'a> {
    fn new(path: &'a Path, passes_on: &'a PassesOn, search: Search<'a>) -> Self {
        let spelled = match passes_on {
            PassesOn::Module => None,
            PassesOn::Names(_) => Some(passes_on.spelled(search.names)),
        };
        let around = import_rules_of(path).and_then(|rules| rules.around.as_ref());
        Self {
            path,
            passes_on,
            module_name: module_name(path, search.manifests),
            module_stems: module_stems(path, search.manifests),
            around: around.and_then(|around| Some(((around.holds)(path)?, around.words))),
            // An importer gives a default a name of its own.
            spelled: spelled.filter(|spelled| !spelled.contains(DEFAULT)),
        }
    }

    /// Whether `file`, with the text `content`, can import it.
    fn can_be_taken_by(&self, file: &Path, content: &str) -> bool {
        let holds =
            |word: &str| memchr::memmem::find(content.as_bytes(), word.as_bytes()).is_some();
        let around = self.around.iter().filter(|(dir, _)| file.starts_with(dir));
        let mut words = around.flat_map(|(_, words)| words.iter());
        let is_named =
            self.module_stems.iter().any(|stem| holds(stem)) || words.any(|word| holds(word));
        is_named
            && self.spelled.as_ref().is_none_or(|spelled| {
                let mut spelled = spelled.iter();
                spelled.any(|name| mentions(content.as_bytes(), name))
                    || import_rules_of(file)
                        .and_then(|rules| rules.reexports.as_ref())
                        .is_some_and(|rules| (rules.may_pass_all)(file, content))
            })
    }
}

/// `file` as an `Importer` of one of the `wanted` targets, if its imports
/// name one.
fn imports_one_of(
    file: &Path,
    wanted: &[Wanted<'_>],
    search: Search<'_>,
) -> Option<Scan<Importer>> {
    let resolvable = matches!(
        detect_file_type(file),
        FileType::Code(lang) if resolves_imports(lang)
    );
    if !resolvable {
        return None;
    }
    let meta = std::fs::metadata(file).ok()?;
    if meta.len() > crate::source::MAX_FILE_SIZE {
        let modules = wanted.iter().filter_map(|w| w.module_name.as_deref());
        let modules: Vec<&str> = modules.collect();
        return crate::source::file_mentions(file, &modules).then_some(Scan::TooLarge);
    }
    importer_from(file, wanted, search).map(Scan::Read)
}

/// `file`, under the size cap, as an `Importer` of one of the `wanted`
/// targets.
fn importer_from(file: &Path, wanted: &[Wanted<'_>], search: Search<'_>) -> Option<Importer> {
    let content = crate::source::read_source(file).ok().flatten()?;
    let wanted = wanted.iter();
    let wanted: Vec<&Wanted> = wanted
        .filter(|wanted| wanted.can_be_taken_by(file, &content))
        .collect();
    if wanted.is_empty() {
        return None;
    }
    let known = search.known.get(file).map(|known| Arc::clone(&known));
    let read = known.or_else(|| {
        let read = Arc::new(FileImports::read(file, &content, search.manifests)?);
        search.known.insert(file.to_path_buf(), Arc::clone(&read));
        Some(read)
    })?;
    let text: Vec<&str> = content.lines().collect();
    let uses = |module: Option<&str>, name: &str| match module {
        Some(module) => is_reached_through(&content, module, name),
        None => mentions(content.as_bytes(), name),
    };
    let mut importer = Importer {
        path: file.to_path_buf(),
        lines: Vec::new(),
        statements: String::new(),
        bindings: Vec::new(),
        declares: false,
        via: None,
        passes_on: PassesOn::default(),
    };
    let own_path = canonical::path(file).ok()?;
    for import in &read.imports {
        let named_by = |taken: &Taken| {
            let files = taken.files.iter();
            let mut files = files
                .filter(|file| {
                    wanted
                        .iter()
                        .any(|w| w.path.file_name() == file.file_name())
                })
                .map(|file| canonical::path(file).unwrap_or_else(|_| file.clone()))
                .filter(|file| *file != own_path);
            files.find_map(|file| wanted.iter().find(|wanted| wanted.path == file).copied())
        };
        let Some(from) = import.taken.iter().find_map(named_by) else {
            continue;
        };
        let taken = import.taken.iter();
        let bound = taken.filter(|taken| named_by(taken).is_some_and(|w| w.path == from.path));
        let bound: Vec<&Binding> = bound.flat_map(|taken| &taken.bindings).collect();
        let of_target = |binding| from.passes_on.of_target(binding, search.names, &uses);
        let bindings: Vec<Binding> = bound.iter().copied().flat_map(of_target).collect();
        let exports = read.exports_of(import, &bound);
        let mut passes_on = exports.through(from.passes_on, search.names);
        if read.passes_imports && import.is_of_file {
            let given = bound.iter().copied();
            let given = given.filter(|binding| import.gives(binding));
            passes_on.add(PassesOn::Names(given.flat_map(of_target).collect()));
        }
        let statement = import.lines.of(&text).join("\n");
        // `require("./target").till()` binds nothing.
        let is_named = || {
            let mut spelled = from.passes_on.spelled(search.names).into_iter();
            bound.is_empty() && spelled.any(|name| mentions(statement.as_bytes(), name))
        };
        let takes_any = *from.passes_on == PassesOn::Module || !bindings.is_empty();
        if !takes_any && passes_on.is_nothing() && !is_named() {
            continue;
        }
        importer.lines.push(import.lines.first());
        if search.through {
            importer.via.get_or_insert_with(|| from.path.to_path_buf());
        }
        importer.passes_on.add(passes_on);
        importer.statements.push_str(&statement);
        importer.statements.push('\n');
        importer.bindings.extend(bindings);
        importer.declares |= import.declares;
    }
    if importer.lines.is_empty() {
        return None;
    }
    importer.lines.sort_unstable();
    importer.lines.dedup();
    Some(importer)
}

/// What the imports of a file take, whatever is looked for in them.
struct FileImports {
    imports: Vec<FileImport>,
    /// It passes on every name its imports bind.
    passes_imports: bool,
    /// What it exports by statements that name no module.
    exported: Vec<Binding>,
}

/// A module an import of a file names.
struct FileImport {
    lines: LineRange,
    /// The names it gives the file.
    names: Vec<String>,
    taken: Vec<Taken>,
    passes: Passes,
    /// The names it binds are the file's.
    is_of_file: bool,
    /// It is a Rust `mod name;`.
    declares: bool,
}

impl FileImports {
    /// Those of `file`, whose text is `content`.
    fn read(file: &Path, content: &str, manifests: &Manifests) -> Option<Self> {
        let FileType::Code(lang) = detect_file_type_with_content(file, content) else {
            return None;
        };
        let parsed = Parsed::new(content.to_owned(), lang)?;
        let reexports = spec(lang).imports.reexports.as_ref();
        let exported = reexports.map(|rules| (rules.exported)(parsed.root(), content));
        let statements = Names::new(&parsed).into_imports().into_iter();
        let imports = statements.flat_map(|statement| {
            let is_of_file = statement.is_of_file();
            statement
                .names
                .into_iter()
                .map(move |reference| FileImport {
                    lines: reference.lines(),
                    names: reference.bound().map(str::to_owned).collect(),
                    taken: reference.takes(file, lang, manifests),
                    is_of_file,
                    declares: matches!(reference, Reference::Mod(_)),
                    passes: reference.into_passes(),
                })
        });
        Some(Self {
            imports: imports.collect(),
            passes_imports: reexports.is_some_and(|rules| (rules.passes_imports)(file)),
            exported: exported.unwrap_or_default(),
        })
    }

    /// What `import`, one of these, passes on of its module by a statement that
    /// says so, where it has `bound` these names of it.
    fn exports_of(&self, import: &FileImport, bound: &[&Binding]) -> PassesOn {
        let mut passed = match &import.passes {
            Passes::CommonJs(CommonJsExport::Module) => return PassesOn::Module,
            Passes::Names(names) => names.clone(),
            // Which name of the exports it is, is not read.
            Passes::CommonJs(_) => vec![Binding::Glob],
            Passes::Bound | Passes::Nothing => Vec::new(),
        };
        let bound = bound.iter().copied();
        // An inline module passes on too: `pub mod shop { pub use crate::Till; }`.
        if matches!(import.passes, Passes::Bound) {
            passed.extend(bound.clone().filter(|one| import.gives(one)).cloned());
        }
        if import.is_of_file {
            let exported = self.exported.iter();
            passed.extend(exported.flat_map(|one| bound.clone().filter_map(|b| given_as(one, b))));
        }
        PassesOn::Names(passed)
    }
}

impl FileImport {
    /// Whether `binding` is by a name the import gives the file, not by the
    /// path to it as code can write it out: Rust's `use a::b` gives `b` and
    /// not `a`.
    fn gives(&self, binding: &Binding) -> bool {
        let is_given = |name: &str| self.names.iter().any(|given| given == name);
        binding.name().is_none_or(is_given)
    }
}

/// What `exported`, a name of a file with the `member` it is there, passes on
/// where that member is the name `bound` binds.
fn given_as(exported: &Binding, bound: &Binding) -> Option<Binding> {
    let Binding::Member {
        name,
        member: local,
    } = exported
    else {
        return None;
    };
    match bound {
        Binding::Member { name: by, member } if by == local => Some(Binding::member(name, member)),
        Binding::Source { name: by } if by == local => Some(Binding::source(name)),
        _ => None,
    }
}

/// The words an import of `path` contains one of: its module's name, and
/// what an import that names the file itself spells of it. That is its name
/// up to the first dot, as TypeScript names `types.d.ts` by `./types.js`. A
/// file of a language whose imports name packages is named by the others,
/// which spell all of it.
fn module_stems(path: &Path, manifests: &Manifests) -> Vec<String> {
    let names_packages = import_rules_of(path)
        .and_then(|rules| rules.package.as_ref())
        .is_some_and(|package| matches!(package.members, Members::Directory { .. }));
    let spelled = if names_packages {
        path.file_name()
    } else {
        path.file_prefix()
    };
    let mut stems: Vec<String> = module_name(path, manifests)
        .into_iter()
        .chain(spelled.and_then(|s| s.to_str()).map(str::to_string))
        .collect();
    stems.dedup();
    stems
}

/// The name an import gives `path`'s module (`ImportRules::module_name`), and
/// the whole name of a file in no language.
fn module_name(path: &Path, manifests: &Manifests) -> Option<String> {
    match import_rules_of(path) {
        Some(rules) => (rules.module_name)(path, manifests),
        None => path.file_name()?.to_str().map(str::to_string),
    }
}

/// The import rules of the language `path` names.
fn import_rules_of(path: &Path) -> Option<&'static ImportRules> {
    match detect_file_type(path) {
        FileType::Code(lang) => Some(&spec(lang).imports),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// Collect symbol names from an outline entry and its children.
fn collect_symbol_names<'a>(entry: &'a OutlineEntry, out: &mut Vec<&'a str>) {
    out.extend(entry.names());
    for child in &entry.children {
        // Include public methods of classes/structs/impls
        if !matches!(child.kind, OutlineKind::Import | OutlineKind::Export) {
            out.extend(child.names());
        }
    }
}

/// What a use in another file spells of `name`, which an entry has in `lang`:
/// the name itself, or the template of a specialisation, `Shelf` of
/// `Shelf<int>`. `None` for a name that is no word, so no search finds it: an
/// operator's or a destructor's, an unnamed entry's, an `impl` block's, a
/// pattern. A name of one character (`T`, `f`) is too generic to search for.
fn spelled(name: &str, lang: Lang) -> Option<&str> {
    // `operator<=>` holds no arguments.
    let specialised = name
        .strip_suffix('>')
        .and_then(|open| open.split_once('<'))
        .filter(|(_, arguments)| !arguments.starts_with('='));
    let name = specialised.map_or(name, |(template, _)| template.trim_end());
    let is_quoted = QUOTES.iter().any(|quote| name.starts_with(quote));
    let is_word = is_quoted || spec(lang).names.is_name(after_qualifier(name));
    (is_word && name.chars().count() > 1).then_some(name)
}

/// What a name opens with that may be a keyword or hold any character: Kotlin's,
/// Scala's and Swift's `` `in` ``, Rust's `r#type`, C#'s `@class`.
const QUOTES: [&str; 3] = ["`", "r#", "@"];

/// Returns true if the import source is a standard library module.
/// Agents can't navigate into stdlib — showing these is noise.
fn is_stdlib(source: &str, lang: crate::types::Lang) -> bool {
    spec(lang).stdlib.matches(source)
}

/// Returns true if the string looks like a valid module/package path.
/// Filters out what a line-read import yields that names no module.
fn is_valid_module_path(source: &str) -> bool {
    // Must not contain spaces (real module paths don't)
    if source.contains(' ') {
        return false;
    }
    // Must start with an alphanumeric, @, or dot
    source
        .chars()
        .next()
        .is_some_and(|c| c.is_alphanumeric() || c == '@' || c == '.')
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;
    use std::fs;

    /// The external modules `analyze_deps` reports for one file.
    fn externals_of(file: &str, content: &str) -> Vec<String> {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(file);
        fs::write(&path, content).unwrap();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        analyze_deps(&path, tmp.path(), &bloom, WalkConfig::default())
            .unwrap()
            .uses_external
    }

    /// A UTF-8 byte-order mark sits in front of line 1, so a file that opens
    /// with an import lost it: `\u{feff}#include "b.h"` is not an include.
    #[test]
    fn a_byte_order_mark_keeps_the_first_import() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("b.h"), "int b(void);\n").unwrap();
        fs::write(tmp.path().join("c.h"), "int c(void);\n").unwrap();
        let a = tmp.path().join("a.cpp");
        fs::write(
            &a,
            "\u{feff}#include \"b.h\"\n#include \"c.h\"\nint a() { return b() + c(); }\n",
        )
        .unwrap();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let deps = analyze_deps(&a, tmp.path(), &bloom, WalkConfig::default()).unwrap();
        let mut local: Vec<String> = deps
            .uses_local
            .iter()
            .map(|d| {
                d.unit
                    .path()
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        local.sort();
        assert_eq!(local, ["b.h", "c.h"]);

        let py = tmp.path().join("m.py");
        fs::write(&py, "\u{feff}import requests\nimport numpy\n").unwrap();
        assert_eq!(
            analyze_deps(&py, tmp.path(), &bloom, WalkConfig::default())
                .unwrap()
                .uses_external,
            ["numpy", "requests"]
        );
    }

    /// Each spec of a Go import block is its own module. Read line by line,
    /// the block's first line was `import (` and the specs were not imports
    /// at all, so a file importing only through a block used nothing.
    #[test]
    fn go_import_block_names_each_module() {
        let content = "package m\n\nimport (\n\t\"fmt\"\n\tx \"example.com/m/core\"\n\t_ \"example.com/m/seams\"\n)\n";
        assert_eq!(
            externals_of("main.go", content),
            ["example.com/m/core", "example.com/m/seams"]
        );
    }

    /// `import requests, numpy` names two modules. Read as one, the source
    /// was `requests, numpy`, which is no module path, so both were dropped,
    /// and so was the aliased `yaml as y`.
    #[test]
    fn python_import_list_names_each_module() {
        let content = "import requests, numpy\nimport yaml as y\n";
        assert_eq!(
            externals_of("main.py", content),
            ["numpy", "requests", "yaml"]
        );
    }

    /// A Rust `use` group names one module per member. Read as one, the
    /// source was `serde` and the members were gone; an alias kept its
    /// `as` clause and was then dropped as not a module path.
    #[test]
    fn rust_use_group_names_each_member() {
        let content = "use serde::{Deserialize, de::Visitor};\nuse serde_json::Value as Json;\n";
        assert_eq!(
            externals_of("lib.rs", content),
            [
                "serde::Deserialize",
                "serde::de::Visitor",
                "serde_json::Value"
            ]
        );
    }

    /// Scala's `import cats.{Functor, Monad}` names two modules. Read as one,
    /// the source held a space and was dropped.
    #[test]
    fn scala_import_selectors_name_each_module() {
        let content = "import cats.{Functor, Monad => M}\nimport akka.actor._\n";
        assert_eq!(
            externals_of("Main.scala", content),
            ["akka.actor._", "cats.Functor", "cats.Monad"]
        );
    }

    /// Elixir's `alias Foo.{Bar, Baz}` names two modules. Read as one, the
    /// source was `Foo.{Bar`.
    #[test]
    fn elixir_alias_group_names_each_module() {
        let content =
            "defmodule M do\n  alias Foo.{Bar, Baz}\n  import Ecto.Query, only: [from: 2]\nend\n";
        assert_eq!(
            externals_of("m.ex", content),
            ["Ecto.Query", "Foo.Bar", "Foo.Baz"]
        );
    }

    #[test]
    fn a_ruby_file_uses_the_gems_it_requires_and_no_standard_library() {
        let content = "require 'json'\nrequire 'net/http'\nrequire 'net/ssh'\nrequire 'rack/test'\n\
                       require './gone'\nrequire 'set'\nrequire 'settings'\n";
        assert_eq!(
            externals_of("a.rb", content),
            ["net/ssh", "rack/test", "settings"]
        );
    }

    pub(super) fn write(root: &Path, rel: &str, content: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn dependents_of(root: &Path, rel: &str) -> Vec<(String, Vec<String>, Option<String>)> {
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let result = analyze_deps(&root.join(rel), root, &bloom, WalkConfig::default()).unwrap();
        let root = &canonical::path(root).unwrap();
        result
            .used_by
            .into_iter()
            .map(|d| {
                let rel = |p: &Path| crate::test_paths::relative(p, root);
                (
                    rel(&d.path),
                    d.calls.into_iter().map(|c| c.name).collect(),
                    d.via.as_deref().map(rel),
                )
            })
            .collect()
    }

    /// One deps answer parses its target's file once, and the caller walk,
    /// which parses every file that names the target's symbols, once more
    /// (#487).
    #[test]
    fn a_deps_answer_parses_its_target_file_once_beside_the_caller_walk() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        let engine = "// deps parses this once\nuse crate::util::helper;\npub fn start() -> u32 {\n    helper()\n}\n";
        write(&root, "src/engine.rs", engine);
        write(&root, "src/util.rs", "pub fn helper() -> u32 { 1 }\n");
        write(
            &root,
            "src/main.rs",
            "mod engine;\nmod util;\nfn main() {\n    engine::start();\n}\n",
        );
        assert_eq!(dependents_of(&root, "src/engine.rs").len(), 1);
        assert_eq!(crate::parsed::parses::of(engine), 2);
    }

    /// Each name a declaration binds is one other files use it by.
    #[test]
    fn a_file_depends_on_each_name_of_a_declaration() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        let target = "export const width = 1, height = () => 2;\nexport const { depth } = pair;\n";
        write(&root, "size.ts", target);
        write(
            &root,
            "a.ts",
            "import { height, depth } from './size';\nheight();\ndepth();\n",
        );
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let config = WalkConfig::default();
        let result = analyze_deps(&root.join("size.ts"), &root, &bloom, config).unwrap();
        assert_eq!(result.exported_count, 3);
        assert_eq!(
            dependents_of(&root, "size.ts"),
            [(
                "a.ts".to_string(),
                vec!["depth".to_string(), "height".to_string()],
                None
            )]
        );
    }

    /// A name exported under an alias is used under the alias. Searching
    /// only the local name, `plan.ts` had no dependents (#272).
    #[test]
    fn an_export_used_under_its_alias_has_dependents() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write(
            &root,
            "plan.ts",
            "function readPlan() { return 1; }\nexport { readPlan as parsePlan };\n",
        );
        write(
            &root,
            "use.ts",
            "import { parsePlan } from \"./plan\";\nparsePlan();\n",
        );
        let found = dependents_of(&root, "plan.ts");
        assert_eq!(
            found,
            [("use.ts".to_string(), vec!["parsePlan".to_string()], None)]
        );
    }

    /// A name with a non-ASCII letter is found both ways: the file that
    /// calls it is a dependent, and the file it comes from is a local use
    /// that names it (#375). An export clause names it too.
    #[test]
    fn a_name_with_a_non_ascii_letter_is_a_dependency_both_ways() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write(&root, "lib.py", "def größe():\n    return 1\n");
        write(
            &root,
            "main.py",
            "from lib import größe\n\n\ndef main():\n    return größe()\n",
        );
        assert_eq!(
            dependents_of(&root, "lib.py"),
            [("main.py".to_string(), vec!["größe".to_string()], None)]
        );
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let result =
            analyze_deps(&root.join("main.py"), &root, &bloom, WalkConfig::default()).unwrap();
        let local: Vec<(&Path, &[String])> = result
            .uses_local
            .iter()
            .map(|d| (d.unit.path(), d.symbols.as_slice()))
            .collect();
        assert_eq!(
            local,
            [(root.join("lib.py").as_path(), &["größe".to_string()][..])]
        );

        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write(
            &root,
            "plan.ts",
            "function readPlan() { return 1; }\nexport { readPlan as größe };\n",
        );
        write(
            &root,
            "use.ts",
            "import { größe } from \"./plan\";\ngröße();\n",
        );
        assert_eq!(
            dependents_of(&root, "plan.ts"),
            [("use.ts".to_string(), vec!["größe".to_string()], None)]
        );
    }

    /// A shell has no `/*` comment: `${p%/*}` is a glob. Read as a comment's
    /// opening, it hid the call that follows from the bloom pre-filter, and
    /// the script that sources the library and calls it named no symbol
    /// (#418).
    #[test]
    fn a_call_after_a_shell_glob_names_the_symbol_it_depends_on() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write(&root, "lib.sh", "fmtx() {\n  echo \"$1\"\n}\n");
        write(
            &root,
            "main.sh",
            ". ./lib.sh\nmain() {\n  d=${p%/*}\n  fmtx 1\n}\n",
        );
        assert_eq!(
            dependents_of(&root, "lib.sh"),
            [("main.sh".to_string(), vec!["fmtx".to_string()], None)]
        );
    }

    /// A re-export is a use of the module it names (#271): a barrel that
    /// only re-exports used nothing.
    #[test]
    fn a_re_export_is_a_local_use() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write(&root, "y.ts", "export const y = 1;\n");
        write(&root, "z.ts", "export const z = 1;\n");
        write(
            &root,
            "index.ts",
            "export { y } from \"./y\";\nimport { z } from \"./z\";\n",
        );
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let result =
            analyze_deps(&root.join("index.ts"), &root, &bloom, WalkConfig::default()).unwrap();
        let local: Vec<&Path> = result.uses_local.iter().map(|d| d.unit.path()).collect();
        assert_eq!(local, [root.join("y.ts"), root.join("z.ts")]);
    }

    /// A Python file that imports a module and never calls into it still
    /// depends on it, and so does a file that imports it through its
    /// package's `__init__.py`. Found only through calls, the src-layout
    /// package below listed one of its four dependents.
    #[test]
    fn python_import_only_dependents_are_found() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write(&root, "pyproject.toml", "[project]\nname = \"pkg\"\n");
        write(&root, "src/pkg/__init__.py", "");
        write(&root, "src/pkg/sub/mod.py", "class Thing:\n    pass\n");
        write(&root, "src/pkg/sub/__init__.py", "from .mod import Thing\n");
        write(
            &root,
            "src/pkg/direct.py",
            "from pkg.sub.mod import Thing\n\nx: Thing = None\n",
        );
        write(
            &root,
            "src/pkg/caller.py",
            "from pkg.sub.mod import Thing\n\ndef make():\n    return Thing()\n",
        );
        write(
            &root,
            "tests/test_barrel.py",
            "from pkg.sub import Thing\n\ndef test_thing():\n    assert Thing\n",
        );
        // Imports the package for something else: no dependent.
        write(
            &root,
            "tests/test_other.py",
            "from pkg.sub import Other\n\ndef test_other():\n    assert Other\n",
        );
        let found = dependents_of(&root, "src/pkg/sub/mod.py");
        assert_eq!(
            found,
            [
                ("src/pkg/sub/__init__.py".to_string(), vec![], None),
                (
                    "src/pkg/caller.py".to_string(),
                    vec!["Thing".to_string()],
                    None
                ),
                ("src/pkg/direct.py".to_string(), vec![], None),
                (
                    "tests/test_barrel.py".to_string(),
                    vec![],
                    Some("src/pkg/sub/__init__.py".to_string())
                ),
            ]
        );
    }

    /// A scope reached through a symlink (on macOS, any path under `/tmp`)
    /// names its files by the link, while the target is canonical. The
    /// target's own calls must still not make it its own dependent, and a
    /// dependent's `via` must sit under the scope like its path.
    #[cfg(unix)]
    #[test]
    fn a_scope_through_a_symlink_gives_the_same_dependents() {
        let tmp = tempfile::tempdir().unwrap();
        let real = canonical::path(tmp.path()).unwrap().join("real");
        write(
            &real,
            "src/service.ts",
            "export function serve() { return 1; }\nexport function twice() { return serve() + serve(); }\n",
        );
        write(&real, "src/index.ts", "export * from \"./service\";\n");
        write(
            &real,
            "c.ts",
            "import { serve } from \"./src\";\nexport const s = serve;\n",
        );
        write(
            &real,
            "d.ts",
            "import { serve } from \"./src/service\";\nexport const t = 1;\n",
        );
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let found = dependents_of(&link, "src/service.ts");
        assert_eq!(found, dependents_of(&real, "src/service.ts"));
        assert_eq!(
            found,
            [
                ("src/index.ts".to_string(), vec![], None),
                ("c.ts".to_string(), vec![], Some("src/index.ts".to_string())),
                ("d.ts".to_string(), vec![], None),
            ]
        );
    }

    /// A TS barrel passes its module on: a file that imports a name from
    /// the barrel depends on the module that defines it.
    #[test]
    fn ts_importers_through_a_barrel_are_dependents() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write(
            &root,
            "src/service.ts",
            "export function serve() { return 1; }\n",
        );
        write(&root, "src/index.ts", "export * from \"./service\";\n");
        write(
            &root,
            "src/barrel2.ts",
            "export { serve } from \"./service\";\n",
        );
        write(
            &root,
            "c.ts",
            "import { serve } from \"./src\";\nexport const s = serve;\n",
        );
        write(
            &root,
            "d.ts",
            "import { serve } from \"./src/barrel2\";\nconst handler = serve;\n",
        );
        write(
            &root,
            "e.ts",
            "import { other } from \"./src\";\nother();\n",
        );
        let found = dependents_of(&root, "src/service.ts");
        assert_eq!(
            found,
            [
                ("src/barrel2.ts".to_string(), vec![], None),
                ("src/index.ts".to_string(), vec![], None),
                ("c.ts".to_string(), vec![], Some("src/index.ts".to_string())),
                (
                    "d.ts".to_string(),
                    vec![],
                    Some("src/barrel2.ts".to_string())
                ),
            ]
        );
    }

    /// `export * from` passes every name on, however many barrels deep, and
    /// a namespace import takes them all. Neither statement names `serve`,
    /// so a filter on names broke the chain at the second barrel and lost
    /// the namespace importer. A namespace importer that never uses the
    /// name still does not depend on the target.
    #[test]
    fn star_re_exports_chain_and_namespace_imports_are_dependents() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write(
            &root,
            "src/core/service.ts",
            "export function serve() { return 1; }\n",
        );
        write(&root, "src/core/index.ts", "export * from \"./service\";\n");
        write(&root, "src/index.ts", "export * from \"./core\";\n");
        write(
            &root,
            "app.ts",
            "import { serve } from \"./src\";\nexport const a = serve;\n",
        );
        write(
            &root,
            "ns.ts",
            "import * as core from \"./src/core\";\nexport const n = core.serve;\n",
        );
        write(
            &root,
            "unused.ts",
            "import * as core from \"./src/core\";\nexport const u = core.other;\n",
        );
        let found = dependents_of(&root, "src/core/service.ts");
        assert_eq!(
            found,
            [
                ("src/core/index.ts".to_string(), vec![], None),
                (
                    "app.ts".to_string(),
                    vec![],
                    Some("src/index.ts".to_string())
                ),
                (
                    "ns.ts".to_string(),
                    vec![],
                    Some("src/core/index.ts".to_string())
                ),
                (
                    "src/index.ts".to_string(),
                    vec![],
                    Some("src/core/index.ts".to_string())
                ),
            ]
        );
    }

    /// An `index` file passes on what it imports, also when a later statement
    /// than the import exports it.
    #[test]
    fn an_index_passes_on_what_it_imports() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write(
            &root,
            "lib/impl.ts",
            "export function alpha() { return 1; }\n",
        );
        write(
            &root,
            "lib/index.ts",
            "import { alpha } from \"./impl\";\nexport { alpha };\n",
        );
        write(
            &root,
            "app.ts",
            "import { alpha } from \"./lib\";\nexport const a = alpha;\n",
        );
        assert_eq!(
            dependents_of(&root, "lib/impl.ts"),
            [
                ("lib/index.ts".to_string(), vec![], None),
                (
                    "app.ts".to_string(),
                    vec![],
                    Some("lib/index.ts".to_string())
                ),
            ]
        );
    }

    /// The dependents of the first of `files`, as `links_of` gives them.
    fn links_in(files: &[(&str, &str)]) -> Vec<(String, bool, Option<String>)> {
        let tmp = tempfile::tempdir().unwrap();
        for (rel, content) in files {
            write(tmp.path(), rel, content);
        }
        links_of(tmp.path(), files[0].0)
    }

    /// Any file can export what it imports by a later statement, under another
    /// name too. What a file takes of it that is not the target's makes it no
    /// dependent.
    #[test]
    fn a_name_exported_after_its_import_is_passed_on() {
        let target = (
            "impl.ts",
            "export function alpha() {}\nexport function gamma() {}\n",
        );
        for (barrel, takes, others) in [
            (
                "import { alpha } from \"./impl\";\nexport { alpha };\nexport const other = 1;\n",
                "import { alpha } from \"./mid\";\nalpha();\n",
                "import { other } from \"./mid\";\nconst gamma = other;\n",
            ),
            (
                "import { alpha as a } from \"./impl\";\nexport { a as beta };\n",
                "import { beta } from \"./mid\";\nbeta();\n",
                "import { a } from \"./mid\";\na();\n",
            ),
            (
                "import { alpha } from \"./impl\";\nexport default alpha;\n",
                "import run from \"./mid\";\nrun();\n",
                "import { run } from \"./mid\";\nrun();\n",
            ),
            (
                "import * as impl from \"./impl\";\nexport { impl };\n",
                "import * as mid from \"./mid\";\nmid.impl.alpha();\n",
                "import * as mid from \"./mid\";\nmid.other();\n",
            ),
            (
                "export { alpha as beta } from \"./impl\";\n",
                "import { beta } from \"./mid\";\nbeta();\n",
                "import { delta } from \"./mid\";\ndelta();\n",
            ),
            (
                "const { alpha } = require(\"./impl\");\nmodule.exports = { beta: alpha };\n",
                "const mid = require(\"./mid\");\nmid.beta();\n",
                "const mid = require(\"./mid\");\nmid.other();\n",
            ),
            (
                "exports.alpha = require(\"./impl\").alpha;\n",
                "const mid = require(\"./mid\");\nconst { alpha } = mid;\n",
                "const mid = require(\"./mid\");\nconst alpha = 1;\nconst app = mid();\n",
            ),
        ] {
            let files = [
                target,
                ("mid.ts", barrel),
                ("app.ts", takes),
                ("no.ts", others),
            ];
            let expected = [
                ("app.ts".to_owned(), true, Some("mid.ts".to_owned())),
                ("mid.ts".to_owned(), true, None),
            ];
            assert_eq!(links_in(&files), expected, "{barrel}");
        }
    }

    /// A file can pass on one name at once and another through more files.
    #[test]
    fn a_name_that_comes_by_a_longer_way_is_passed_on() {
        let files = [
            (
                "impl.ts",
                "export function alpha() {}\nexport function gamma() {}\n",
            ),
            (
                "all.ts",
                "export { alpha } from \"./impl\";\nexport { gamma } from \"./far\";\n",
            ),
            ("far.ts", "export { gamma } from \"./near\";\n"),
            ("near.ts", "export { gamma } from \"./impl\";\n"),
            ("app.ts", "import { gamma } from \"./all\";\ngamma();\n"),
        ];
        let app = ("app.ts".to_owned(), true, Some("all.ts".to_owned()));
        assert!(links_in(&files).contains(&app));
    }

    /// A Rust module gives its names on by `pub use`, and to the modules in it
    /// by any `use`.
    #[test]
    fn a_rust_name_is_passed_on_by_the_module_that_uses_it() {
        let found = links_in(&[
            ("src/till.rs", "pub struct Till;\npub fn open_it() {}\n"),
            (
                "src/lib.rs",
                "mod till;\nmod shop;\nmod tax;\npub use till::Till;\nuse till::open_it as ring;\npub struct Safe;\npub mod door { pub use crate::till::open_it; }\n",
            ),
            (
                "src/shop.rs",
                "use crate::Till;\nuse crate::ring;\nmod rack;\n",
            ),
            ("src/shop/rack.rs", "use super::*;\nfn f(till: Till) {}\n"),
            ("src/shop/none.rs", "use super::*;\nfn f() {}\n"),
            ("src/tax.rs", "use crate::shop;\nstruct Own;\n"),
            ("src/hall.rs", "use crate::door::open_it;\n"),
            (
                "Cargo.toml",
                "[package]\nname = \"mall\"\nversion = \"0.1.0\"\n",
            ),
            ("examples/none.rs", "use mall::Safe;\nfn main() {}\n"),
        ]);
        let through = |file: &str, via: &str| (file.to_owned(), true, Some(via.to_owned()));
        assert_eq!(
            found,
            [
                through("src/hall.rs", "src/lib.rs"),
                ("src/lib.rs".to_owned(), true, None),
                through("src/shop.rs", "src/lib.rs"),
                through("src/shop/rack.rs", "src/shop.rs"),
            ]
        );
    }

    /// Any module of Python has the names it imports, but those a function
    /// does.
    #[test]
    fn a_python_module_passes_on_what_it_imports() {
        let found = links_in(&[
            (
                "till.py",
                "def open_it():\n    pass\n\ndef close_it():\n    pass\n",
            ),
            (
                "compat.py",
                "from till import open_it\n\ndef f():\n    from till import close_it\n",
            ),
            ("app.py", "import compat\n\ncompat.open_it()\n"),
            ("late.py", "from compat import close_it\n"),
        ]);
        assert_eq!(
            found,
            [
                ("app.py".to_owned(), true, Some("compat.py".to_owned())),
                ("compat.py".to_owned(), true, None),
            ]
        );
    }

    /// A file over the size cap is not read for its imports. When it names
    /// the target's module, the result lists it as skipped, as the call
    /// search does for a file that names one of the target's names.
    #[test]
    fn a_big_importer_is_listed_as_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write(&root, "service.py", "def serve():\n    return 1\n");
        let limit = usize::try_from(crate::source::MAX_FILE_SIZE).unwrap();
        let pad = "# padding line to push the file over the size limit\n".repeat(limit / 50 + 1);
        write(&root, "big.py", &format!("import service\n{pad}"));
        write(&root, "other_big.py", &pad);
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let result = analyze_deps(
            &root.join("service.py"),
            &root,
            &bloom,
            WalkConfig::default(),
        )
        .unwrap();
        assert_eq!(result.skipped_large, [root.join("big.py")]);
    }

    #[test]
    fn a_big_target_is_not_listed_as_skipped_itself() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        let limit = usize::try_from(crate::source::MAX_FILE_SIZE).unwrap();
        let pad = "x = 1\n".repeat(limit / 5);
        write(
            &root,
            "service.py",
            &format!("def place_order():\n    place_order()\n{pad}"),
        );
        write(&root, "big.py", &format!("place_order()\n{pad}"));
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let result = analyze_deps(
            &root.join("service.py"),
            &root,
            &bloom,
            WalkConfig::default(),
        )
        .unwrap();
        assert_eq!(result.skipped_large, [root.join("big.py")]);
    }

    /// A package's entry file is named in imports by its directory. The
    /// entry stem itself (`mod`, `index`, `__init__`) is a word nearly every
    /// big file holds, as in `mod tests {}`, so it made every big file a
    /// skipped importer. So is the stem of a file that is not code: an import
    /// spells its whole name.
    #[test]
    fn a_big_file_is_listed_only_when_it_names_the_target() {
        let limit = usize::try_from(crate::source::MAX_FILE_SIZE).unwrap();
        let pad = |line: &str| format!("{line}\n").repeat(limit / line.len() + 1);
        let cases = [
            (
                "src/foo/mod.rs",
                "pub fn target() {}\n",
                "big.rs",
                "mod tests {}",
                "mod foo;",
            ),
            (
                "lib/index.js",
                "export function target() {}\n",
                "big.js",
                "// index",
                "import * as lib from './lib';",
            ),
            (
                "pkg/__init__.py",
                "def target():\n    pass\n",
                "big.py",
                "# __init__",
                "import pkg",
            ),
            (
                "conf/data.json",
                "{}",
                "big.js",
                "// data",
                "import data from './conf/data.json';",
            ),
            (
                "lib/table.inc",
                "1, 2, 3,\n",
                "big.c",
                "// table",
                "#include \"lib/table.inc\"",
            ),
            (
                "lib/types.d.ts",
                "export declare function target(): void;\n",
                "big.ts",
                "// d",
                "import { target as t } from './lib/types.js';",
            ),
        ];
        for (entry, source, big, entry_word, import) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let root = canonical::path(tmp.path()).unwrap();
            write(&root, entry, source);
            write(&root, big, &pad(entry_word));
            write(
                &root,
                &format!("named_{big}"),
                &format!("{import}\n{}", pad(entry_word)),
            );
            let bloom = crate::index::bloom::BloomFilterCache::new();
            let result =
                analyze_deps(&root.join(entry), &root, &bloom, WalkConfig::default()).unwrap();
            assert_eq!(
                result.skipped_large,
                [root.join(format!("named_{big}"))],
                "{entry}"
            );
        }
    }

    #[test]
    fn an_entry_no_file_can_name_is_no_export() {
        let cases = [
            (
                "a.js",
                "export const { x, y } = value;\nexport const [z, w] = value;\nexport default class {}\nexport function run() {}\n",
            ),
            (
                "a.cpp",
                "enum { limit = 4 };\nnamespace {}\nint run() { return limit; }\n",
            ),
            ("a.swift", "let (x, y) = pair\nfunc run() {}\n"),
            ("a.rb", "def <<(item)\nend\n\ndef run\nend\n"),
        ];
        for (file, source) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let root = canonical::path(tmp.path()).unwrap();
            write(&root, file, source);
            let bloom = crate::index::bloom::BloomFilterCache::new();
            let result =
                analyze_deps(&root.join(file), &root, &bloom, WalkConfig::default()).unwrap();
            assert_eq!(result.exported_count, 1, "{file}");
        }
    }

    /// The search looks for words, so a name that is none stands for the word a
    /// use of it is spelled with, once, or for nothing.
    #[test]
    fn a_name_is_exported_as_the_word_that_spells_it() {
        let cases: [(Lang, &str, &[&str]); 5] = [
            (
                Lang::Cpp,
                "template <typename T> struct Shelf {};\ntemplate <> struct Shelf<int> {};\ntemplate <> struct Shelf<a::Book> {};\nstruct Till {\n  ~Till() {}\n  bool operator==(int o) { return o; }\n  auto operator<=>(int o) { return o; }\n  operator bool() { return true; }\n};\n",
                &["Shelf", "Till"],
            ),
            (Lang::Bash, "till::open() {\n  :\n}\n", &["till::open"]),
            (
                Lang::Php,
                "<?php\nnamespace Books\\Till {\nfunction open() {}\n}\n",
                &["Books\\Till", "open"],
            ),
            (
                Lang::Ruby,
                "def open?\nend\ndef name=(name)\nend\n",
                &["open?"],
            ),
            (
                Lang::Kotlin,
                "fun `opens at nine`() {}\nfun open() {}\n",
                &["`opens at nine`", "open"],
            ),
        ];
        for (lang, source, names) in cases {
            let parsed = crate::parsed::parse(source, lang);
            let entries = outline_entries(&parsed);
            assert_eq!(exported_names(&entries, &[], lang), names);
        }
    }

    /// A name no search can find takes no place of one it can.
    #[test]
    fn past_the_cap_only_words_are_counted() {
        let mut target = String::from("inline int open() { return 1; }\n");
        for i in 0..MAX_EXPORTED_SYMBOLS + 4 {
            let _ = writeln!(target, "template <> struct Shelf<Book{i:02}> {{}};");
        }
        let files = [
            ("till.h", target.as_str()),
            ("a.cpp", "int run() { return open(); }\n"),
        ];
        assert_eq!(
            calls_of(&files, "till.h"),
            owned(&[("a.cpp", 1, "open", Link::ByName)])
        );
    }

    /// The cap is on what is looked for by name alone: a file that imports the
    /// target is searched for every name, and has each call its import ties.
    #[test]
    fn past_the_cap_an_importer_is_searched_for_every_name() {
        let mut target = String::from("def go():\n    pass\n\ndef at():\n    pass\n");
        for i in 0..MAX_EXPORTED_SYMBOLS {
            let _ = writeln!(target, "def a_longer_name_{i:02}():\n    pass\n");
        }
        let files = [
            ("lib.py", target.as_str()),
            ("app.py", "import lib\n\nlib.go()\nx.at()\n"),
            ("other.py", "go()\na_longer_name_01()\n"),
        ];
        assert_eq!(
            calls_of(&files, "lib.py"),
            owned(&[
                ("app.py", 3, "go", Link::Imports),
                ("other.py", 2, "a_longer_name_01", Link::ByName),
            ])
        );
    }

    /// What includes a header calls the functions it declares, which a source
    /// file defines. A prototype in a source file is of what that file calls.
    #[test]
    fn a_header_has_the_names_it_only_declares() {
        let files = [
            ("till.h", "int ring(int n);\nstruct till *find(void);\n"),
            (
                "till.c",
                "#include \"till.h\"\nint log_it(void);\nint ring(int n) { return log_it(); }\n",
            ),
            ("log.c", "int log_it(void) { return 0; }\n"),
            (
                "app.c",
                "#include \"till.h\"\nint run(void) { find(); return ring(1); }\n",
            ),
            ("other.c", "int run(void) { return log_it(); }\n"),
        ];
        assert_eq!(
            calls_of(&files, "till.h"),
            owned(&[
                ("app.c", 2, "find", Link::Imports),
                ("app.c", 2, "ring", Link::Imports),
            ])
        );
        assert_eq!(
            calls_of(&files, "till.c"),
            owned(&[("app.c", 2, "ring", Link::ByName)])
        );
    }

    /// An import of the module around a file spells no name of it.
    #[test]
    fn an_import_of_the_module_around_is_found_without_its_name() {
        let cases: [(&str, &[(&str, &str)]); 4] = [
            (
                "zed/__init__.py",
                &[
                    ("zed/__init__.py", "def open_it():\n    pass\n"),
                    ("zed/a.py", "from . import open_it\n\nopen_it()\n"),
                    ("zed/sub/b.py", "from .. import open_it\n\nopen_it()\n"),
                ],
            ),
            (
                "zed/index.ts",
                &[
                    ("zed/index.ts", "export function open_it() {}\n"),
                    ("zed/a.ts", "import { open_it } from \".\";\n\nopen_it();\n"),
                    (
                        "zed/sub/b.ts",
                        "import { open_it } from '../';\n\nopen_it();\n",
                    ),
                ],
            ),
            (
                "src/zed.rs",
                &[
                    ("src/zed.rs", "mod a;\nmod sub;\npub fn open_it() {}\n"),
                    (
                        "src/zed/a.rs",
                        "use super::open_it;\n\nfn f() { open_it() }\n",
                    ),
                    (
                        "src/zed/sub/b.rs",
                        "use super::super::*;\n\nfn f() { open_it() }\n",
                    ),
                ],
            ),
            (
                "src/lib.rs",
                &[
                    ("src/lib.rs", "mod zed;\npub fn open_it() {}\n"),
                    (
                        "src/zed.rs",
                        "use crate::open_it;\n\nfn f() { open_it() }\n",
                    ),
                    ("src/tax/b.rs", "fn f() {\n\n    crate::open_it() }\n"),
                ],
            ),
        ];
        for (target, files) in cases {
            let expected: Vec<_> = files[1..]
                .iter()
                .map(|(file, _)| (*file, 3, "open_it", Link::Imports))
                .collect();
            assert_eq!(calls_of(files, target), owned(&expected), "{target}");
        }
    }

    /// Past the cap, the names other files import are searched first, and
    /// the rest are reported. By length alone, the short and central `run`
    /// was the one left out (#285).
    /// Past the cap, a function's name is searched before the methods an
    /// interface declares: a call of those by name may run any
    /// implementation.
    #[test]
    fn past_the_cap_declared_methods_are_searched_last() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        let mut target = String::from("package p\n\nfunc Run() {}\n\ntype Big interface {\n");
        for i in 0..MAX_EXPORTED_SYMBOLS + 4 {
            let _ = writeln!(target, "\tARatherLongMethodName{i:02}()");
        }
        target.push_str("}\n");
        write(&root, "lib.go", &target);
        write(&root, "app.go", "package p\n\nfunc main() {\n\tRun()\n}\n");
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let result =
            analyze_deps(&root.join("lib.go"), &root, &bloom, WalkConfig::default()).unwrap();
        assert_eq!(result.exported_count, MAX_EXPORTED_SYMBOLS + 6);
        assert!(!result.unsearched.contains(&"Run".to_string()));
        assert!(result.used_by.iter().any(|d| d.path.ends_with("app.go")));
    }

    /// A use of a type is found by its name alone, so past the cap a file's
    /// types are searched before its longer method names.
    #[test]
    fn past_the_cap_types_are_searched_first() {
        let mut target = String::from("package x;\nclass Till {\n");
        for i in 0..MAX_EXPORTED_SYMBOLS + 4 {
            let _ = writeln!(target, "  void aRatherLongMethodName{i:02}() {{}}");
        }
        target.push_str("}\n");
        let files = [
            ("Till.java", target.as_str()),
            ("A.java", "package x;\nclass A { Till t; }\n"),
        ];
        assert_eq!(
            calls_of(&files, "Till.java"),
            owned(&[("A.java", 2, "Till", Link::SamePackage)])
        );
    }

    /// An import that names a type of the target, or a member of one, ties the
    /// file to it, whether or not a call or a type's name shows the use.
    #[test]
    fn a_file_that_imports_a_name_of_the_target_is_its_dependent() {
        let till = "package x;\npublic class Till {\n  public static int MAX;\n}\n";
        let max = "package a;\nimport static x.Till.MAX;\nclass A { int a = MAX; }\n";
        let other = "package a;\nimport static x.Bell.MAX;\nclass B { int a = MAX; }\n";
        let files = [("Till.java", till), ("A.java", max), ("B.java", other)];
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        for (rel, content) in files {
            write(&root, rel, content);
        }
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let result = analyze_deps(
            &root.join("Till.java"),
            &root,
            &bloom,
            WalkConfig::default(),
        )
        .unwrap();
        let found: Vec<(PathBuf, &[u32], Link)> = result
            .used_by
            .iter()
            .map(|d| (d.path.clone(), d.import_lines.as_slice(), d.link()))
            .collect();
        assert_eq!(found, [(root.join("A.java"), &[2][..], Link::Imports)]);
    }

    #[test]
    fn past_the_cap_the_names_importers_use_are_searched() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        let mut target = String::from("def run():\n    pass\n");
        for i in 0..MAX_EXPORTED_SYMBOLS + 4 {
            let _ = write!(
                target,
                "\ndef a_rather_long_helper_name_{i:02}():\n    pass\n"
            );
        }
        write(&root, "lib.py", &target);
        write(
            &root,
            "app.py",
            "from lib import run\n\ndef main():\n    run()\n",
        );
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let result =
            analyze_deps(&root.join("lib.py"), &root, &bloom, WalkConfig::default()).unwrap();
        assert_eq!(result.exported_count, MAX_EXPORTED_SYMBOLS + 5);
        assert_eq!(result.unsearched.len(), 5, "{:?}", result.unsearched);
        assert!(!result.unsearched.contains(&"run".to_string()));
        let app = result
            .used_by
            .iter()
            .find(|d| d.path.ends_with("app.py"))
            .unwrap();
        assert_eq!(
            app.calls
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            ["run"]
        );
    }

    #[test]
    fn go_stdlib_fmt_is_stdlib() {
        assert!(is_stdlib("fmt", crate::types::Lang::Go));
    }

    #[test]
    fn go_stdlib_fmtlib_is_not_stdlib() {
        // "fmtlib" is not a Go stdlib package—previously matched via starts_with("fmt")
        assert!(!is_stdlib("fmtlib", crate::types::Lang::Go));
    }

    #[test]
    fn go_stdlib_fmtutil_is_not_stdlib() {
        assert!(!is_stdlib("fmtutil", crate::types::Lang::Go));
    }

    #[test]
    fn go_stdlib_multi_segment_paths_are_stdlib() {
        // Regression: multi-segment stdlib imports (single-line form
        // `import "net/http"`) must classify as stdlib via their root segment.
        // The exact-match allowlist briefly regressed these to "external".
        for path in [
            "net/http",
            "encoding/json",
            "path/filepath",
            "crypto/sha256",
            "text/template",
            "container/list",
            "database/sql",
        ] {
            assert!(
                is_stdlib(path, crate::types::Lang::Go),
                "{path} should be classified as Go stdlib"
            );
        }
    }

    #[test]
    fn go_local_multi_segment_path_is_not_stdlib() {
        // A local/third-party multi-segment package whose root isn't stdlib.
        assert!(!is_stdlib("mypackage/sub", crate::types::Lang::Go));
    }

    #[test]
    fn go_local_package_without_dot_is_not_stdlib() {
        // A local package like "mypackage" has no dot but is NOT stdlib—
        // the old !source.contains('.') rule wrongly classified it as stdlib.
        assert!(!is_stdlib("mypackage", crate::types::Lang::Go));
    }

    #[test]
    fn go_external_dotted_path_is_not_stdlib() {
        assert!(!is_stdlib(
            "github.com/gin-gonic/gin",
            crate::types::Lang::Go
        ));
    }

    #[test]
    fn go_stdlib_cmp_and_maps_are_stdlib() {
        // Go 1.21+ added `cmp` and `maps` to the standard library.
        assert!(is_stdlib("cmp", crate::types::Lang::Go));
        assert!(is_stdlib("maps", crate::types::Lang::Go));
    }

    /// The import resolver stopped at eight files, a limit meant for the
    /// read hint, so a file importing twelve local modules reported
    /// "8 local". Sixty importers are also more than the old caller walk
    /// read before it quit on its shared counter.
    #[test]
    fn deps_counts_every_local_import_and_every_dependent() {
        let dir = tempfile::tempdir().unwrap();
        let mut target = String::new();
        for i in 0..12 {
            let _ = writeln!(target, "import {{ m{i} }} from './m{i}';");
            fs::write(
                dir.path().join(format!("m{i}.ts")),
                format!("export function m{i}() {{ return {i}; }}\n"),
            )
            .unwrap();
        }
        target.push_str("export function useAll() { return m0() + m11(); }\n");
        fs::write(dir.path().join("target.ts"), target).unwrap();
        for i in 0..60 {
            fs::write(
                dir.path().join(format!("user{i:02}.ts")),
                format!(
                    "import {{ useAll }} from './target';\nexport function u{i}() {{ return useAll(); }}\n"
                ),
            )
            .unwrap();
        }
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let result = analyze_deps(
            &dir.path().join("target.ts"),
            dir.path(),
            &bloom,
            WalkConfig::default(),
        )
        .unwrap();
        assert_eq!(result.uses_local.len(), 12, "{:?}", result.uses_local);
        assert_eq!(result.used_by.len(), 60);
        assert!(result.used_by[0].path.ends_with("user00.ts"));
    }

    /// A crate root reaches its modules by `mod` and paths, which is an
    /// import of each module's file (#378). Matching `use` alone, `main.rs`
    /// used nothing and was a dependent of `foo.rs` by name only. A `mod`
    /// whose file is missing is no external crate.
    #[test]
    fn rust_mod_declarations_are_local_dependencies() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write(
            &root,
            "src/main.rs",
            "mod foo;\nmod bar;\nmod gone;\n\nfn main() {\n    foo::run_engine();\n}\n",
        );
        write(&root, "src/foo.rs", "pub fn run_engine() {}\n");
        write(&root, "src/bar.rs", "pub fn build() {}\n");
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let main = analyze_deps(
            &root.join("src/main.rs"),
            &root,
            &bloom,
            WalkConfig::default(),
        )
        .unwrap();
        let local: Vec<(&Path, &[String])> = main
            .uses_local
            .iter()
            .map(|d| (d.unit.path(), d.symbols.as_slice()))
            .collect();
        assert_eq!(
            local,
            [
                (root.join("src/bar.rs").as_path(), &[][..]),
                (
                    root.join("src/foo.rs").as_path(),
                    &["run_engine".to_string()][..]
                ),
            ]
        );
        assert_eq!(main.uses_external, Vec::<String>::new());

        let foo = analyze_deps(
            &root.join("src/foo.rs"),
            &root,
            &bloom,
            WalkConfig::default(),
        )
        .unwrap();
        let used_by: Vec<(&Path, &[u32])> = foo
            .used_by
            .iter()
            .map(|d| (d.path.as_path(), d.import_lines.as_slice()))
            .collect();
        assert_eq!(used_by, [(root.join("src/main.rs").as_path(), &[1][..])]);
    }

    /// A Node module imports its neighbours with `require` (#440). Matching
    /// ES statements alone, `app.js` used nothing and was a dependent of
    /// `ledger.js` by name only, and its packages were not external.
    #[test]
    fn commonjs_requires_are_local_uses_and_importers() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write(
            &root,
            "ledger.js",
            "function tally(n) { return n + 1; }\nclass Ledger {\n  static forge() { return new Ledger(); }\n  settle() { return 0; }\n}\nmodule.exports = { tally, Ledger };\n",
        );
        write(
            &root,
            "app.js",
            "const { tally, Ledger } = require(\"./ledger\");\nconst EventEmitter = require(\"node:events\").EventEmitter;\nconst parser = require(\"body-parser\");\nfunction main() {\n  const book = Ledger.forge();\n  return tally(1) + book.settle();\n}\nmodule.exports = { main };\n",
        );
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let app = analyze_deps(&root.join("app.js"), &root, &bloom, WalkConfig::default()).unwrap();
        let local: Vec<(&Path, &[String])> = app
            .uses_local
            .iter()
            .map(|d| (d.unit.path(), d.symbols.as_slice()))
            .collect();
        // `book.settle()` is a call on a value, of a type no import gives.
        let taken = ["Ledger", "forge", "tally"].map(String::from);
        assert_eq!(local, [(root.join("ledger.js").as_path(), &taken[..])]);
        assert_eq!(app.uses_external, ["body-parser", "node:events"]);

        let ledger = analyze_deps(
            &root.join("ledger.js"),
            &root,
            &bloom,
            WalkConfig::default(),
        )
        .unwrap();
        let used_by: Vec<(&Path, &[u32])> = ledger
            .used_by
            .iter()
            .map(|d| (d.path.as_path(), d.import_lines.as_slice()))
            .collect();
        assert_eq!(used_by, [(root.join("app.js").as_path(), &[1][..])]);
    }

    /// `module.exports = require("./b")` makes a file's exports those of
    /// `b.js`, so a file that requires it imports `b.js` (#446). Read as a
    /// plain import, it left `c.js` a dependent by name only.
    #[test]
    fn a_commonjs_re_export_passes_its_importers_on() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write(
            &root,
            "b.js",
            "function deep() { return 1; }\nmodule.exports = { deep };\n",
        );
        write(&root, "a.js", "module.exports = require(\"./b\");\n");
        write(
            &root,
            "c.js",
            "const { deep } = require(\"./a\");\nfunction main() { return deep(); }\n",
        );
        let found = dependents_of(&root, "b.js");
        assert_eq!(
            found,
            [
                ("a.js".to_string(), vec![], None),
                (
                    "c.js".to_string(),
                    vec!["deep".to_string()],
                    Some("a.js".to_string())
                ),
            ]
        );
    }

    /// A file whose exports are another's passes on every importer, however
    /// many such files deep, whether or not the importer names what it
    /// takes: `c.js` takes the whole module under its own name.
    #[test]
    fn commonjs_re_exports_chain() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write(
            &root,
            "t.js",
            "function deep() { return 1; }\nmodule.exports = { deep };\n",
        );
        write(&root, "a.js", "module.exports = require(\"./t\");\n");
        write(
            &root,
            "a2.js",
            "exports = module.exports = require(\"./a\");\n",
        );
        write(
            &root,
            "c.js",
            "const lib = require(\"./a2\");\nmodule.exports = lib.deep;\n",
        );
        let found = dependents_of(&root, "t.js");
        assert_eq!(
            found,
            [
                ("a.js".to_string(), vec![], None),
                ("a2.js".to_string(), vec![], Some("a.js".to_string())),
                ("c.js".to_string(), vec![], Some("a2.js".to_string())),
            ]
        );
    }

    /// A spread (`{ ...require("./t"), extra }`) passes on every name of
    /// `t.js` among others of its own, and `exports.x = require("./t")`
    /// passes on one name, so their importers import `t.js` when they name
    /// one of its names. A file whose exports are such a file's inherits
    /// that rule. `exportsCache = …` is no export at all.
    #[test]
    fn commonjs_re_exports_of_some_names_pass_on_the_importers_that_name_one() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write(
            &root,
            "t.js",
            "function deep() { return 1; }\nmodule.exports = { deep };\n",
        );
        write(
            &root,
            "s.js",
            "module.exports = { ...require(\"./t\"), extra: 1 };\n",
        );
        write(&root, "d.js", "const { deep } = require(\"./s\");\n");
        write(&root, "e.js", "const { extra } = require(\"./s\");\n");
        write(&root, "s2.js", "module.exports = require(\"./s\");\n");
        write(&root, "k.js", "const { deep } = require(\"./s2\");\n");
        write(&root, "j.js", "const { extra } = require(\"./s2\");\n");
        write(&root, "o.js", "exports.deep = require(\"./t\").deep;\n");
        write(&root, "f.js", "const { deep } = require(\"./o\");\n");
        write(&root, "n.js", "exports.tools = require(\"./t\");\n");
        write(&root, "g.js", "const { tools } = require(\"./n\");\n");
        write(&root, "h.js", "exportsCache = require(\"./t\");\n");
        write(&root, "i.js", "const { deep } = require(\"./h\");\n");
        let found = dependents_of(&root, "t.js");
        let via = |file: &str, through: Option<&str>| {
            (file.to_string(), vec![], through.map(str::to_string))
        };
        assert_eq!(
            found,
            [
                via("d.js", Some("s.js")),
                via("f.js", Some("o.js")),
                via("h.js", None),
                via("k.js", Some("s2.js")),
                via("n.js", None),
                via("o.js", None),
                via("s.js", None),
                via("s2.js", Some("s.js")),
            ]
        );
    }

    /// Two files that re-export each other end the chain once each is seen.
    #[test]
    fn a_cycle_of_commonjs_re_exports_ends() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write(
            &root,
            "t.js",
            "function deep() { return 1; }\nmodule.exports = { deep };\n",
        );
        write(
            &root,
            "a.js",
            "module.exports = { ...require(\"./t\"), ...require(\"./b\") };\n",
        );
        write(&root, "b.js", "module.exports = require(\"./a\");\n");
        write(
            &root,
            "c.js",
            "const { deep } = require(\"./b\");\ndeep();\n",
        );
        let found = dependents_of(&root, "t.js");
        assert_eq!(
            found,
            [
                ("a.js".to_string(), vec![], None),
                ("b.js".to_string(), vec![], Some("a.js".to_string())),
                (
                    "c.js".to_string(),
                    vec!["deep".to_string()],
                    Some("b.js".to_string())
                ),
            ]
        );
    }

    /// Each dependent of `rel`, sorted, with whether an import of the target
    /// confirms it (`false`: found by name only) and the file it goes through.
    fn links_of(root: &Path, rel: &str) -> Vec<(String, bool, Option<String>)> {
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let result = analyze_deps(&root.join(rel), root, &bloom, WalkConfig::default()).unwrap();
        let root = &canonical::path(root).unwrap();
        let rel = |p: &Path| crate::test_paths::relative(p, root);
        let mut links: Vec<_> = result
            .used_by
            .into_iter()
            .map(|d| {
                (
                    rel(&d.path),
                    !d.import_lines.is_empty(),
                    d.via.as_deref().map(rel),
                )
            })
            .collect();
        links.sort();
        links
    }

    /// `a.js`, exporting `alpha`, for the re-export tests of #479.
    const ALPHA: &str = "function alpha() {}\nmodule.exports = { alpha };\n";

    /// `Object.assign(module.exports, require("./a"))` merges every name of
    /// `a.js` into the file's exports, as a spread does, whether the target
    /// is `module.exports` or `exports`, among other sources, or an object
    /// that is then assigned to `module.exports` (#479). An importer that
    /// names one of a's names imports a through the file. Merging into a
    /// local object exports nothing, so its importer stays by name.
    #[test]
    fn object_assign_into_the_exports_passes_every_name_on() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write(&root, "a.js", ALPHA);
        write(&root, "b.js", "module.exports = { beta: 1 };\n");
        let barrels = [
            ("assign", "Object.assign(module.exports, require('./a'));\n"),
            ("exports", "Object.assign(exports, require('./a'));\n"),
            (
                "many",
                "Object.assign(module.exports, require('./b'), require('./a'));\n",
            ),
            (
                "fresh",
                "module.exports = Object.assign({}, require('./a'), { extra: 1 });\n",
            ),
            ("chain", "Object.assign(exports, require('./assign'));\n"),
            (
                "local",
                "const o = {};\nObject.assign(o, require('./a'));\n",
            ),
        ];
        for (barrel, content) in barrels {
            write(&root, &format!("{barrel}.js"), content);
            write(
                &root,
                &format!("use_{barrel}.js"),
                &format!("const {{ alpha }} = require('./{barrel}');\nalpha();\n"),
            );
        }
        write(&root, "extra.js", "const { extra } = require('./fresh');\n");
        let link = |file: &str, imports: bool, through: Option<&str>| {
            (file.to_string(), imports, through.map(str::to_string))
        };
        assert_eq!(
            links_of(&root, "a.js"),
            [
                link("assign.js", true, None),
                link("chain.js", true, Some("assign.js")),
                link("exports.js", true, None),
                link("fresh.js", true, None),
                link("local.js", true, None),
                link("many.js", true, None),
                link("use_assign.js", true, Some("assign.js")),
                link("use_chain.js", true, Some("chain.js")),
                link("use_exports.js", true, Some("exports.js")),
                link("use_fresh.js", true, Some("fresh.js")),
                link("use_local.js", false, None),
                link("use_many.js", true, Some("many.js")),
            ]
        );
    }

    /// A property of an exported object set from a `require` passes one
    /// name on, as `exports.alpha = require("./a").alpha` does (#479): an
    /// importer that names it imports `a.js` through the file. Reaching the
    /// name through properties of what the importer took
    /// (`n.inner.alpha()`) would mean tracking the object's shape in the
    /// importer, so that importer stays by name.
    #[test]
    fn an_exported_object_property_set_from_a_require_passes_one_name_on() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write(&root, "a.js", ALPHA);
        write(
            &root,
            "flat.js",
            "module.exports = { alpha: require('./a').alpha, own: 1 };\n",
        );
        write(
            &root,
            "use_flat.js",
            "const { alpha } = require('./flat');\nalpha();\n",
        );
        write(
            &root,
            "nested.js",
            "module.exports = { inner: { alpha: require('./a').alpha } };\n",
        );
        write(
            &root,
            "use_nested.js",
            "const n = require('./nested');\nn.inner.alpha();\n",
        );
        let link = |file: &str, imports: bool, through: Option<&str>| {
            (file.to_string(), imports, through.map(str::to_string))
        };
        assert_eq!(
            links_of(&root, "a.js"),
            [
                link("flat.js", true, None),
                link("nested.js", true, None),
                link("use_flat.js", true, Some("flat.js")),
                link("use_nested.js", false, None),
            ]
        );
    }

    /// TypeScript's `export = require("./a")` is `module.exports =` in
    /// TypeScript's syntax: the file's exports are a's, so every importer
    /// imports `a.ts`, whether or not its statement names one of a's names
    /// (#479). A file that so re-exports a barrel of a's names is one of
    /// its importers, though it names none of them. `import a =
    /// require("./a")` imports `a.ts` directly.
    #[test]
    fn a_typescript_export_assignment_passes_every_importer_on() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write(&root, "a.ts", "export function alpha() {}\n");
        write(&root, "eq.ts", "export = require('./a');\n");
        write(&root, "eq2.ts", "export = require('./eq');\n");
        write(
            &root,
            "use_eq.ts",
            "import e = require('./eq');\ne.alpha();\n",
        );
        write(
            &root,
            "use_eq2.ts",
            "import * as m from './eq2';\nexport const z = m;\n",
        );
        write(
            &root,
            "imp.ts",
            "import a = require('./a');\nexport const y = a;\n",
        );
        write(&root, "star.ts", "export * from './a';\n");
        write(&root, "eq_star.ts", "export = require('./star');\n");
        let link = |file: &str, imports: bool, through: Option<&str>| {
            (file.to_string(), imports, through.map(str::to_string))
        };
        assert_eq!(
            links_of(&root, "a.ts"),
            [
                link("eq.ts", true, None),
                link("eq2.ts", true, Some("eq.ts")),
                link("eq_star.ts", true, Some("star.ts")),
                link("imp.ts", true, None),
                link("star.ts", true, None),
                link("use_eq.ts", true, Some("eq.ts")),
                link("use_eq2.ts", true, Some("eq2.ts")),
            ]
        );
    }

    /// Each dependent of `target` under a tree of `files`, with whether it is
    /// in the target's package, and whether the target is `importable`.
    fn packages_of(files: &[(&str, &str)], target: &str) -> (Vec<(String, bool)>, bool) {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        for (rel, content) in files {
            write(&root, rel, content);
        }
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let result =
            analyze_deps(&root.join(target), &root, &bloom, WalkConfig::default()).unwrap();
        let mut dependents: Vec<(String, bool)> = result
            .used_by
            .iter()
            .map(|d| (crate::test_paths::relative(&d.path, &root), d.same_package))
            .collect();
        dependents.sort();
        (dependents, result.importable)
    }

    fn pairs(expected: &[(&str, bool)]) -> Vec<(String, bool)> {
        expected.iter().map(|&(p, s)| (p.to_string(), s)).collect()
    }

    /// #379: a Go file calls the functions of its own package with no
    /// import, so every one was a dependent by name only. A package is one
    /// directory: `other/` declaring `package pkg` is another package, and so
    /// is the external test package `pkg_test` beside the target.
    #[test]
    fn go_files_of_the_target_package_are_in_it() {
        let (found, importable) = packages_of(
            &[
                (
                    "pkg/target.go",
                    "package pkg\n\nfunc Helper() int { return 1 }\n",
                ),
                (
                    "pkg/same.go",
                    "package pkg\n\nfunc useIt() int { return Helper() }\n",
                ),
                (
                    "pkg/ext_test.go",
                    "package pkg_test\n\nfunc TestIt() { Helper() }\n",
                ),
                (
                    "other/far.go",
                    "package pkg\n\nfunc far() int { return Helper() }\n",
                ),
            ],
            "pkg/target.go",
        );
        assert_eq!(
            found,
            pairs(&[
                ("other/far.go", false),
                ("pkg/ext_test.go", false),
                ("pkg/same.go", true),
            ])
        );
        assert!(!importable);
    }

    /// Java, Kotlin and Scala files in one package reach each other without
    /// an import, in any directory and across the three languages.
    #[test]
    fn java_files_that_declare_the_target_package_are_in_it() {
        let (found, importable) = packages_of(
            &[
                (
                    "src/com/ex/Target.java",
                    "package com.ex;\n\npublic class Target {\n    public static int helperCall() { return 1; }\n}\n",
                ),
                (
                    "test/com/ex/Same.java",
                    "@Deprecated\npackage com . ex;\n\nclass Same {\n    int run() { return Target.helperCall(); }\n}\n",
                ),
                (
                    "src/com/ex/Use.kt",
                    "package com.ex\n\nfun use(): Int = Target.helperCall()\n",
                ),
                (
                    "src/com/other/Far.java",
                    "package com.other;\n\nimport com.ex.Target;\n\nclass Far {\n    int run() { return Target.helperCall(); }\n}\n",
                ),
            ],
            "src/com/ex/Target.java",
        );
        assert_eq!(
            found,
            pairs(&[
                ("src/com/ex/Use.kt", true),
                ("src/com/other/Far.java", false),
                ("test/com/ex/Same.java", true),
            ])
        );
        assert!(!importable);
    }

    #[test]
    fn kotlin_files_that_declare_the_target_package_are_in_it() {
        let (found, _) = packages_of(
            &[
                (
                    "a/Target.kt",
                    "package com.ex\n\nfun helperCall(): Int = 1\n",
                ),
                (
                    "b/Same.kt",
                    "package com.ex\n\nfun same(): Int = helperCall()\n",
                ),
                (
                    "c/Far.kt",
                    "package com.other\n\nfun far(): Int = helperCall()\n",
                ),
            ],
            "a/Target.kt",
        );
        assert_eq!(found, pairs(&[("b/Same.kt", true), ("c/Far.kt", false)]));
    }

    /// Scala's package clauses chain: `package com` then `package ex` is
    /// the package `com.ex`. A Java file in another directory shares it.
    #[test]
    fn scala_files_that_declare_the_target_package_are_in_it() {
        let (found, _) = packages_of(
            &[
                (
                    "Target.scala",
                    "package com.ex\n\nobject Target {\n  def helperCall(): Int = 1\n}\n",
                ),
                (
                    "Same.scala",
                    "package com\npackage ex\n\nobject Same {\n  def run(): Int = Target.helperCall()\n}\n",
                ),
                (
                    "java/Use.java",
                    "package com.ex;\n\nclass Use {\n    int run() { return Target.helperCall(); }\n}\n",
                ),
                (
                    "Far.scala",
                    "package com.other\n\nimport com.ex.Target\n\nobject Far {\n  def run(): Int = Target.helperCall()\n}\n",
                ),
            ],
            "Target.scala",
        );
        assert_eq!(
            found,
            pairs(&[
                ("Far.scala", false),
                ("Same.scala", true),
                ("java/Use.java", true),
            ])
        );
    }

    /// `unit` relative to `root`: a file as its path, a package as its
    /// directory and a `/`, the root's as `./`.
    fn shown_unit(unit: &Unit, root: &Path) -> String {
        let path = crate::test_paths::relative(unit.path(), root);
        match unit {
            Unit::File(_) => path,
            Unit::Package(_) if path.is_empty() => "./".to_string(),
            Unit::Package(_) => format!("{path}/"),
        }
    }

    /// The local units `rel` uses, relative to `root` (see `shown_unit`),
    /// and the external modules it uses.
    fn uses_of(root: &Path, rel: &str) -> (Vec<String>, Vec<String>) {
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let result = analyze_deps(&root.join(rel), root, &bloom, WalkConfig::default()).unwrap();
        let root = &canonical::path(root).unwrap();
        let local = result
            .uses_local
            .iter()
            .map(|d| shown_unit(&d.unit, root))
            .collect();
        (local, result.uses_external)
    }

    #[test]
    fn a_file_of_any_kind_has_the_files_that_import_it() {
        for (target, content, importer, import) in [
            (
                "data.json",
                "{}",
                "use.js",
                "import d from \"./data.json\";",
            ),
            ("style.css", "a {}", "use.js", "import \"./style.css\";"),
            (
                "logo.png",
                "\0PNG",
                "use.tsx",
                "import l from \"./logo.png\";",
            ),
            ("shape.hh", "struct S {};", "m.cc", "#include \"shape.hh\""),
            ("table.inc", "1, 2,", "m.cpp", "#include \"table.inc\""),
            ("part.c", "int a;", "all.c", "#include \"part.c\""),
            // A Go import names a package, and any other the file.
            ("main.go", "package main", "use.js", "import \"./main.go\";"),
            ("defaults", "a=1", "run.sh", ". ./defaults"),
            (".env", "a=1", "run.sh", "source ./.env"),
            ("gen.in", "", "lib.rs", "#[path = \"gen.in\"]\nmod gen;"),
            // A JavaScript specifier names the TypeScript it is built from.
            ("esm.mts", "", "use.ts", "import \"./esm.mjs\";"),
            ("types.d.ts", "", "use.ts", "import \"./types.js\";"),
            ("types.d.mts", "", "use.ts", "import \"./types.mjs\";"),
            (
                "types.d.ts",
                "",
                "use.ts",
                "import type { A } from \"./types\";",
            ),
            ("lib/index.d.ts", "", "use.ts", "export * from \"./lib\";"),
            (
                "base.rb",
                "class Base; end",
                "use.rb",
                "require_relative \"base\"",
            ),
            ("u.php", "<?php", "use.php", "<?php require 'u.php';"),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            write(tmp.path(), target, content);
            write(tmp.path(), importer, &format!("{import}\n"));
            write(tmp.path(), "go.mod", "module example.com/widget\n");
            write(tmp.path(), "other.js", "import \"./elsewhere.json\";\n");
            assert_eq!(uses_of(tmp.path(), importer).0, [target]);
            assert_eq!(
                links_of(tmp.path(), target),
                [(importer.to_string(), true, None)],
                "{target}"
            );
        }
    }

    #[test]
    fn a_module_file_that_imports_and_calls_a_file_is_its_dependent() {
        let export = "export function alpha() {}\n";
        let import = "import { alpha } from \"./u.js\";\nalpha();\n";
        let require = "const { alpha } = require(\"./u.js\");\nalpha();\n";
        for (importer, target, exports, takes) in [
            ("e.mjs", "u.js", export, import),
            ("e.cjs", "u.js", ALPHA, require),
            ("e.mts", "u.ts", export, import),
            ("e.cts", "u.ts", export, require),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            write(tmp.path(), target, exports);
            write(tmp.path(), importer, takes);
            assert_eq!(
                dependents_of(tmp.path(), target),
                [(importer.to_string(), vec!["alpha".to_string()], None)]
            );
            assert_eq!(uses_of(tmp.path(), importer).0, [target]);
        }
    }

    #[test]
    fn a_target_over_the_size_cap_has_the_files_that_import_it() {
        let limit = usize::try_from(crate::source::MAX_FILE_SIZE).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "data.json", &" ".repeat(limit + 1));
        write(tmp.path(), "use.js", "import \"./data.json\";\n");
        assert_eq!(
            links_of(tmp.path(), "data.json"),
            [("use.js".to_string(), true, None)]
        );
    }

    #[test]
    fn a_file_that_is_not_code_has_the_files_that_import_it_through_another() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "data.json", "{}");
        write(
            tmp.path(),
            "a.js",
            "module.exports = require('./data.json');\n",
        );
        write(tmp.path(), "b.js", "const data = require('./a');\n");
        assert_eq!(
            links_of(tmp.path(), "data.json"),
            [
                ("a.js".to_string(), true, None),
                ("b.js".to_string(), true, Some("a.js".to_string())),
            ]
        );
    }

    /// A file in `lang` that imports, its text, and the other files of its
    /// tree, for a language whose imports tilth resolves. Where an import
    /// spells a file's path, it names one of every language and of none.
    fn importing(lang: Lang) -> Option<(&'static str, String, Vec<String>)> {
        let owned = |files: &[&str]| files.iter().map(|&f| f.to_owned()).collect();
        let endings = Lang::ALL.iter().filter_map(|&l| spec(l).extensions.first());
        let endings = endings.chain(&["json", "min.css", "d.ts"]).enumerate();
        // A name of its own each, so no other line spells it.
        let mut every: Vec<String> = endings.map(|(i, e)| format!("f{i}x.{e}")).collect();
        every.extend(["Makefile", "defaults", ".env"].map(str::to_owned));
        let by_path = |file, line: fn(&str) -> String| {
            let text = every.iter().map(|path| line(path)).collect();
            Some((file, text, every.clone()))
        };
        match lang {
            Lang::JavaScript => by_path("main.js", |path| format!("import \"./{path}\";\n")),
            Lang::TypeScript => by_path("main.ts", |path| format!("import \"./{path}\";\n")),
            Lang::Tsx => by_path("main.tsx", |path| format!("import \"./{path}\";\n")),
            Lang::C => by_path("main.c", |path| format!("#include \"{path}\"\n")),
            Lang::Cpp => by_path("main.cpp", |path| format!("#include \"{path}\"\n")),
            Lang::Bash => by_path("main.sh", |path| format!(". ./{path}\n")),
            Lang::Ruby => by_path("main.rb", |path| format!("load \"./{path}\"\n")),
            Lang::Php => by_path("main.php", |path| {
                format!("<?php include __DIR__ . '/{path}'; ?>\n")
            }),
            Lang::Rust => by_path("main.rs", |path| format!("#[path = \"{path}\"]\nmod m;\n")),
            Lang::Python => Some((
                "main.py",
                "import a\nfrom pkg import b, c\n".to_owned(),
                owned(&["a.py", "pkg/__init__.py", "pkg/b.py"]),
            )),
            Lang::Go => Some((
                "main.go",
                "package main\n\nimport \"example.com/widget/pkg\"\n".to_owned(),
                owned(&["pkg/a.go", "pkg/b.go"]),
            )),
            _ => None,
        }
    }

    /// The two answers never contradict each other: a file that one says it
    /// uses has that one among its dependents.
    #[test]
    fn a_file_another_uses_has_that_one_as_a_dependent() {
        for &lang in Lang::ALL {
            let case = importing(lang);
            assert_eq!(case.is_some(), resolves_imports(lang), "{lang:?}");
            let Some((importer, text, named)) = case else {
                continue;
            };
            let tmp = tempfile::tempdir().unwrap();
            write(tmp.path(), "go.mod", "module example.com/widget\n");
            write(tmp.path(), importer, &text);
            for file in &named {
                write(tmp.path(), file, "");
            }
            let uses = uses_of(tmp.path(), importer).0;
            for file in &named {
                let used = uses
                    .iter()
                    .any(|unit| unit == file || (unit.ends_with('/') && file.starts_with(unit)));
                assert!(used, "{importer} does not use {file}: {uses:?}");
                assert_eq!(
                    links_of(tmp.path(), file),
                    [(importer.to_owned(), true, None)],
                    "{file}"
                );
            }
        }
    }

    #[test]
    fn a_directory_is_no_target() {
        let tmp = tempfile::tempdir().unwrap();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        assert!(analyze_deps(tmp.path(), tmp.path(), &bloom, WalkConfig::default()).is_err());
    }

    /// #314: TypeScript's ESM output keeps the specifier it was given, so
    /// a source imports `./types.js` and the compiler finds `types.ts`
    /// (`.jsx` → `.tsx`, `.mjs` → `.mts`, `.cjs` → `.cts`). Read as a path
    /// on disk, the import named no file: `main.ts` used nothing local and
    /// `types.ts` had no importer.
    #[test]
    fn a_js_specifier_resolves_to_its_typescript_source() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write(&root, "types.ts", "export function makeT() { return 1; }\n");
        write(
            &root,
            "lib/index.ts",
            "export function libFn() { return 2; }\n",
        );
        write(&root, "view.tsx", "export function View() { return 3; }\n");
        write(&root, "esm.mts", "export function esm() { return 4; }\n");
        write(&root, "plain.js", "export function plain() { return 5; }\n");
        write(
            &root,
            "plain.ts",
            "export function plainTs() { return 6; }\n",
        );
        write(
            &root,
            "main.ts",
            "import { makeT } from \"./types.js\";\n\
             import { libFn } from \"./lib/index.js\";\n\
             import { View } from \"./view.jsx\";\n\
             import { esm } from \"./esm.mjs\";\n\
             import { plain } from \"./plain.js\";\n\
             export function run() { return makeT() + libFn() + View() + esm() + plain(); }\n",
        );
        let (local, external) = uses_of(&root, "main.ts");
        assert_eq!(
            local,
            [
                "esm.mts",
                "lib/index.ts",
                "plain.js",
                "types.ts",
                "view.tsx"
            ]
        );
        assert_eq!(external, Vec::<String>::new());
        assert_eq!(
            links_of(&root, "types.ts"),
            [("main.ts".to_string(), true, None)]
        );
        assert_eq!(
            links_of(&root, "lib/index.ts"),
            [("main.ts".to_string(), true, None)]
        );
    }

    /// #314: a Go import names a package by its import path, which for the
    /// module's own packages is the path `go.mod` declares followed by the
    /// package's directory. Read without `go.mod`, every such import was
    /// external, and a file of the package had no importer. A package is
    /// every `.go` file of its directory but the tests.
    #[test]
    fn a_go_import_of_the_modules_own_path_is_local() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write(&root, "go.mod", "module example.com/shop\n\ngo 1.22\n");
        write(
            &root,
            "cart/cart.go",
            "package cart\n\nfunc Total() int { return 1 }\n",
        );
        write(
            &root,
            "cart/item.go",
            "package cart\n\ntype Item struct{}\n",
        );
        write(
            &root,
            "cart/cart_test.go",
            "package cart\n\nfunc TestTotal() { Total() }\n",
        );
        write(
            &root,
            "shop.go",
            "package shop\n\nfunc Open() int { return 2 }\n",
        );
        write(
            &root,
            "cmd/main.go",
            "package main\n\nimport (\n\t\"fmt\"\n\n\t\"example.com/shop\"\n\t\"example.com/shop/cart\"\n\t\"example.com/shopping/other\"\n)\n\nfunc main() { fmt.Println(cart.Total() + shop.Open()) }\n",
        );
        let (local, external) = uses_of(&root, "cmd/main.go");
        assert_eq!(local, ["./", "cart/"]);
        assert_eq!(external, ["example.com/shopping/other"]);
        assert_eq!(
            links_of(&root, "cart/cart.go"),
            [
                ("cart/cart_test.go".to_string(), false, None),
                ("cmd/main.go".to_string(), true, None),
            ]
        );
        assert_eq!(
            links_of(&root, "shop.go"),
            [("cmd/main.go".to_string(), true, None)]
        );
    }

    /// The local units `rel` uses (see `shown_unit`), each with the names
    /// it uses from the unit.
    pub(super) fn units_used_by(root: &Path, rel: &str) -> Vec<(String, Vec<String>)> {
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let result = analyze_deps(&root.join(rel), root, &bloom, WalkConfig::default()).unwrap();
        let root = &canonical::path(root).unwrap();
        result
            .uses_local
            .into_iter()
            .map(|d| (shown_unit(&d.unit, root), d.symbols))
            .collect()
    }

    /// #314: a Go import names a package, a directory, and the reader opens
    /// it as one. Resolved to each file of the package, `cmd/main.go` used
    /// four files of `store/`, two of them with no name beside them, and
    /// counted each. A file of its own package is still a file it uses.
    #[test]
    fn a_go_package_is_used_as_one_package() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write(&root, "go.mod", "module example.com/shop\n\ngo 1.22\n");
        write(
            &root,
            "store/cart.go",
            "package store\n\nfunc Total() int { return 1 }\n",
        );
        write(
            &root,
            "store/item.go",
            "package store\n\nfunc NewItem() int { return 2 }\n",
        );
        write(
            &root,
            "store/tax.go",
            "package store\n\nfunc Rate() int { return 3 }\n",
        );
        write(
            &root,
            "store/doc.go",
            "// Package store keeps carts.\npackage store\n",
        );
        write(
            &root,
            "store/cart_test.go",
            "package store\n\nfunc TestTotal() { Total() }\n",
        );
        write(
            &root,
            "cmd/flags.go",
            "package main\n\nfunc parseFlags() int { return 4 }\n",
        );
        write(
            &root,
            "cmd/main.go",
            "package main\n\nimport \"example.com/shop/store\"\n\nfunc main() { _ = store.Total() + store.NewItem() + parseFlags() }\n",
        );
        assert_eq!(
            units_used_by(&root, "cmd/main.go"),
            [
                ("cmd/flags.go".to_string(), vec!["parseFlags".to_string()]),
                (
                    "store/".to_string(),
                    vec!["NewItem".to_string(), "Total".to_string()]
                ),
            ]
        );
    }

    /// #314: a crate of a Cargo workspace names another member by its
    /// library's name (`app_core` for the package `app-core`, or the name
    /// its `[lib]` table gives). Read as another crate, `app_core::…` was
    /// external, and the member's files had no importer. A crate that is
    /// no member stays external.
    #[test]
    fn a_rust_path_into_a_workspace_member_is_local() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write(
            &root,
            "Cargo.toml",
            "[package]\nname = \"app\"\n\n[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"crates/outside\"]\n",
        );
        write(
            &root,
            "crates/app-core/Cargo.toml",
            "[package]\nname = \"app-core\"\n",
        );
        write(
            &root,
            "crates/app-core/src/lib.rs",
            "pub mod error;\npub use error::Failure;\n",
        );
        write(
            &root,
            "crates/app-core/src/error.rs",
            "pub struct Failure;\npub fn fail_now() -> Failure { Failure }\n",
        );
        write(
            &root,
            "crates/util/Cargo.toml",
            "[package]\nname = \"util\"\n\n[lib]\nname = \"helpers\"\npath = \"lib/root.rs\"\n",
        );
        write(&root, "crates/util/lib/root.rs", "pub fn help_out() {}\n");
        write(
            &root,
            "crates/outside/Cargo.toml",
            "[package]\nname = \"outside\"\n",
        );
        write(&root, "crates/outside/src/lib.rs", "pub fn away() {}\n");
        write(
            &root,
            "src/main.rs",
            "use app_core::error::fail_now;\nuse app_core::Failure;\nuse helpers::help_out;\nuse outside::away;\nuse serde::Serialize;\n\nfn main() {\n    fail_now();\n    help_out();\n}\n",
        );
        let (local, external) = uses_of(&root, "src/main.rs");
        assert_eq!(
            local,
            [
                "crates/app-core/src/error.rs",
                "crates/app-core/src/lib.rs",
                "crates/util/lib/root.rs",
            ]
        );
        assert_eq!(external, ["outside::away", "serde::Serialize"]);
        assert_eq!(
            links_of(&root, "crates/app-core/src/error.rs"),
            [
                ("crates/app-core/src/lib.rs".to_string(), true, None),
                ("src/main.rs".to_string(), true, None),
            ]
        );
        assert_eq!(
            links_of(&root, "crates/app-core/src/lib.rs"),
            [("src/main.rs".to_string(), true, None)]
        );
    }

    /// What calls a C source file's functions includes its header, so the
    /// file that includes the source tells nothing of the others.
    #[test]
    fn only_a_target_reached_by_import_is_importable() {
        let importable =
            |file: &str| packages_of(&[(file, "int helper_call(void) { return 1; }\n")], file).1;
        assert!(importable("lib.h"));
        assert!(importable("lib.rs"));
        assert!(importable("lib.py"));
        assert!(importable("lib.json"));
        assert!(!importable("lib.c"));
        assert!(!importable("lib.cpp"));
        assert!(!importable("lib.rb"));
    }

    /// Each call of `target`'s names under a tree of `files`: the calling
    /// file, the line, the name and how the call is tied to the target,
    /// sorted.
    pub(super) fn calls_of(
        files: &[(&str, &str)],
        target: &str,
    ) -> Vec<(String, u32, String, Link)> {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        for (rel, content) in files {
            write(&root, rel, content);
        }
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let result =
            analyze_deps(&root.join(target), &root, &bloom, WalkConfig::default()).unwrap();
        let mut calls: Vec<(String, u32, String, Link)> = result
            .used_by
            .iter()
            .flat_map(|d| {
                let file = crate::test_paths::relative(&d.path, &root);
                d.calls
                    .iter()
                    .map(move |c| (file.clone(), c.line, c.name.clone(), c.link))
            })
            .collect();
        calls.sort();
        calls
    }

    fn owned(expected: &[(&str, u32, &str, Link)]) -> Vec<(String, u32, String, Link)> {
        let mut owned: Vec<(String, u32, String, Link)> = expected
            .iter()
            .map(|&(file, line, name, link)| (file.to_string(), line, name.to_string(), link))
            .collect();
        owned.sort();
        owned
    }

    /// A Cargo workspace of two member crates, `grep-searcher` and
    /// `grep-printer`, with the searcher's root file given.
    fn two_crates<'a>(searcher: &'a str, printer: &'a str) -> [(&'a str, &'a str); 5] {
        [
            ("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n"),
            (
                "crates/searcher/Cargo.toml",
                "[package]\nname = \"grep-searcher\"\n",
            ),
            ("crates/searcher/src/lib.rs", searcher),
            (
                "crates/printer/Cargo.toml",
                "[package]\nname = \"grep-printer\"\n",
            ),
            ("crates/printer/src/standard.rs", printer),
        ]
    }

    /// #526: a file that imports the target had every call of a name the
    /// target declares marked as importing it, so the printer's own
    /// `self.sink()` read as a use of the searcher's `sink`. Only the call
    /// the import accounts for, here through the imported `Searcher`, is.
    #[test]
    fn a_call_the_import_does_not_account_for_is_by_name() {
        let files = two_crates(
            "pub struct Searcher;\nimpl Searcher {\n    pub fn new() -> Searcher { Searcher }\n}\npub fn sink() {}\n",
            "use grep_searcher::Searcher;\n\nstruct Standard;\n\nimpl Standard {\n    fn sink(&self) {}\n    fn sink_with_path(&self) {\n        let _ = Searcher::new();\n        self.sink();\n    }\n}\n",
        );
        assert_eq!(
            calls_of(&files, "crates/searcher/src/lib.rs"),
            owned(&[
                ("crates/printer/src/standard.rs", 8, "new", Link::Imports),
                ("crates/printer/src/standard.rs", 9, "sink", Link::ByName),
            ])
        );
    }

    /// #526: a Rust name that is not `pub` (a private `mod`, a `pub(crate)`
    /// function, an inherent method without `pub`) is no name another crate
    /// can use, so its calls there are not the target's. Its own crate keeps
    /// them. A trait's methods are as public as the trait, and a `pub use`
    /// makes public the name of a private `mod` it re-exports a function of.
    #[test]
    fn a_rust_name_short_of_pub_is_not_searched_in_other_packages() {
        let mut files = two_crates(
            "mod hostname;\nmod sink;\npub use crate::hostname::{hostname};\npub(crate) fn helper() {}\npub fn search() {}\npub struct Searcher;\nimpl Searcher {\n    fn tune(&self) {}\n    pub fn run(&self) {}\n}\npub trait Sink {\n    fn matched(&self);\n}\n",
            "fn go(s: &Searcher, k: &dyn Sink) {\n    sink();\n    helper();\n    hostname();\n    search();\n    s.tune();\n    s.run();\n    k.matched();\n}\n",
        )
        .to_vec();
        files.push((
            "crates/searcher/src/glue.rs",
            "fn glue(s: &Searcher) {\n    helper();\n    sink();\n    s.tune();\n}\n",
        ));
        assert_eq!(
            calls_of(&files, "crates/searcher/src/lib.rs"),
            owned(&[
                (
                    "crates/printer/src/standard.rs",
                    4,
                    "hostname",
                    Link::ByName
                ),
                ("crates/printer/src/standard.rs", 8, "matched", Link::ByName),
                ("crates/printer/src/standard.rs", 7, "run", Link::ByName),
                ("crates/printer/src/standard.rs", 5, "search", Link::ByName),
                ("crates/searcher/src/glue.rs", 2, "helper", Link::ByName),
                ("crates/searcher/src/glue.rs", 3, "sink", Link::ByName),
                ("crates/searcher/src/glue.rs", 4, "tune", Link::ByName),
            ])
        );
    }

    /// A public function reached through a crate that re-exports its crate
    /// (`grep::cli::hostname()`) keeps its caller in another crate. The call
    /// reads `ByName`, a known gap: a path from a crate name is #314.
    #[test]
    fn a_pub_rust_function_through_a_re_exporting_crate_keeps_its_caller() {
        let files = [
            (
                "Cargo.toml",
                "[package]\nname = \"rg\"\n\n[workspace]\nmembers = [\"crates/*\"]\n",
            ),
            ("crates/cli/Cargo.toml", "[package]\nname = \"grep-cli\"\n"),
            ("crates/cli/src/lib.rs", "pub fn hostname() -> u32 { 1 }\n"),
            ("crates/grep/Cargo.toml", "[package]\nname = \"grep\"\n"),
            ("crates/grep/src/lib.rs", "pub use grep_cli as cli;\n"),
            (
                "crates/core/flags/hiargs.rs",
                "fn platform_hostname() -> u32 {\n    grep::cli::hostname()\n}\n",
            ),
        ];
        assert_eq!(
            calls_of(&files, "crates/cli/src/lib.rs"),
            owned(&[("crates/core/flags/hiargs.rs", 2, "hostname", Link::ByName)])
        );
    }

    /// A file of another package that declares the target as a `#[path]`
    /// module compiles it into its own crate, so its calls of the target's
    /// names short of `pub` are kept.
    #[test]
    fn a_path_module_of_the_target_keeps_its_calls_of_crate_private_names() {
        let mut files = two_crates("pub(crate) fn helper() {}\npub fn search() {}\n", "").to_vec();
        files.push((
            "crates/printer/src/lib.rs",
            "#[path = \"../../searcher/src/lib.rs\"]\nmod searcher;\nfn go() {\n    searcher::helper();\n    searcher::search();\n}\n",
        ));
        assert_eq!(
            calls_of(&files, "crates/searcher/src/lib.rs"),
            owned(&[
                ("crates/printer/src/lib.rs", 4, "helper", Link::Imports),
                ("crates/printer/src/lib.rs", 5, "search", Link::Imports),
            ])
        );
    }

    /// The members of a C# `partial class` share one scope across its files,
    /// so a private member is called from the class's other file.
    #[test]
    fn a_csharp_partial_class_keeps_its_other_file() {
        let files = [
            (
                "Form1.Designer.cs",
                "partial class Form1 {\n    private void InitializeComponent() {}\n}\n",
            ),
            (
                "Form1.cs",
                "partial class Form1 {\n    public Form1() {\n        InitializeComponent();\n    }\n}\n",
            ),
        ];
        assert_eq!(
            calls_of(&files, "Form1.Designer.cs"),
            owned(&[("Form1.cs", 3, "InitializeComponent", Link::ByName)])
        );
    }

    /// A PHP trait's private method is called by each class that uses it.
    #[test]
    fn a_php_trait_keeps_the_class_that_uses_it() {
        let files = [
            (
                "Helper.php",
                "<?php\ntrait Helper {\n    private function assist() {}\n}\n",
            ),
            (
                "Svc.php",
                "<?php\nclass Svc {\n    use Helper;\n    function run() {\n        $this->assist();\n    }\n}\n",
            ),
        ];
        assert_eq!(
            calls_of(&files, "Helper.php"),
            owned(&[
                ("Svc.php", 3, "Helper", Link::ByName),
                ("Svc.php", 5, "assist", Link::ByName),
            ])
        );
    }

    /// `export default { alpha, beta }` exports names no `export` keyword
    /// marks; a call through the default import is the import's.
    #[test]
    fn calls_through_a_default_export_object_are_imported() {
        let files = [
            (
                "lib.ts",
                "function alpha() { return 1; }\nfunction beta() { return 2; }\nexport default { alpha, beta };\n",
            ),
            (
                "obj.ts",
                "import api from \"./lib\";\nexport function main() {\n  return api.alpha() + api.beta();\n}\n",
            ),
        ];
        assert_eq!(
            calls_of(&files, "lib.ts"),
            owned(&[
                ("obj.ts", 3, "alpha", Link::Imports),
                ("obj.ts", 3, "beta", Link::Imports),
            ])
        );
    }

    /// A module with an ES `import` that exports through `module.exports`:
    /// a call through the `require` binding is the import's.
    #[test]
    fn calls_through_a_require_of_a_mixed_module_are_imported() {
        let files = [
            (
                "lib.js",
                "import fs from \"fs\";\nfunction helperOne() {}\nfunction helperTwo() {}\nmodule.exports = { helperOne, helperTwo };\n",
            ),
            (
                "user.js",
                "const lib = require(\"./lib\");\nfunction main() {\n  lib.helperOne();\n  lib.helperTwo();\n}\n",
            ),
        ];
        assert_eq!(
            calls_of(&files, "lib.js"),
            owned(&[
                ("user.js", 3, "helperOne", Link::Imports),
                ("user.js", 4, "helperTwo", Link::Imports),
            ])
        );
    }

    /// A method of a class the module does not export, called on the value
    /// an imported factory returns, stays a row, by name: nothing the
    /// import binds is what it is called through.
    #[test]
    fn a_method_of_a_returned_private_class_stays_by_name() {
        let ts = [
            (
                "lib.ts",
                "class Impl {\n  execute() {}\n}\nexport function make() {\n  return new Impl();\n}\n",
            ),
            (
                "inst.ts",
                "import { make } from \"./lib\";\nexport function main() {\n  make().execute();\n}\n",
            ),
        ];
        let python = [
            (
                "lib.py",
                "class _Impl:\n    def execute(self):\n        pass\n\ndef make():\n    return _Impl()\n",
            ),
            (
                "inst.py",
                "from lib import make\n\ndef main():\n    make().execute()\n",
            ),
        ];
        for (files, target, caller, line) in [
            (ts, "lib.ts", "inst.ts", 3),
            (python, "lib.py", "inst.py", 4),
        ] {
            assert_eq!(
                calls_of(&files, target),
                owned(&[
                    (caller, line, "execute", Link::ByName),
                    (caller, line, "make", Link::Imports),
                ])
            );
        }
    }

    /// A Python name with a leading underscore, called through its module
    /// (`lib._helper()`), is the import's as any other name is.
    #[test]
    fn a_private_python_name_through_its_module_is_imported() {
        let files = [
            (
                "lib.py",
                "def _helper():\n    pass\n\ndef run():\n    pass\n",
            ),
            (
                "whole.py",
                "import lib\n\ndef main():\n    lib._helper()\n    lib.run()\n",
            ),
        ];
        assert_eq!(
            calls_of(&files, "lib.py"),
            owned(&[
                ("whole.py", 4, "_helper", Link::Imports),
                ("whole.py", 5, "run", Link::Imports),
            ])
        );
    }

    /// A file that imports the target directly and also through a file
    /// that re-exports it: a call either import binds is the import's.
    #[test]
    fn a_call_bound_through_a_re_export_is_imported_beside_a_direct_import() {
        let python = [
            (
                "pkg/__init__.py",
                "from .mod import Route, Router, helper\n",
            ),
            (
                "pkg/mod.py",
                "class Route:\n    pass\n\nclass Router:\n    pass\n\ndef helper():\n    pass\n",
            ),
            (
                "both.py",
                "from pkg import Router, helper\nfrom pkg.mod import Route\n\ndef main():\n    Router()\n    helper()\n    Route()\n",
            ),
        ];
        assert_eq!(
            calls_of(&python, "pkg/mod.py"),
            owned(&[
                ("both.py", 5, "Router", Link::Imports),
                ("both.py", 6, "helper", Link::Imports),
                ("both.py", 7, "Route", Link::Imports),
            ])
        );
        let typescript = [
            ("lib/index.ts", "export { alpha } from \"./impl\";\n"),
            (
                "lib/impl.ts",
                "export function alpha() { return 1; }\nexport function open() { return 2; }\n",
            ),
            (
                "app.ts",
                "import { alpha } from \"./lib\";\nimport * as L from \"./lib/impl\";\nexport function main() {\n  alpha();\n  L.alpha();\n}\n",
            ),
        ];
        assert_eq!(
            calls_of(&typescript, "lib/impl.ts"),
            owned(&[
                ("app.ts", 4, "alpha", Link::Imports),
                ("app.ts", 5, "alpha", Link::Imports),
            ])
        );
    }

    /// One statement can import several modules: a Go `import ( … )` block,
    /// a Rust grouped `use`. Only a call that the target's own import binds
    /// is the import's.
    #[test]
    fn only_the_calls_a_grouped_import_binds_are_imported() {
        let go = [
            ("go.mod", "module example.com/m\n\ngo 1.21\n"),
            (
                "codec/codec.go",
                "package codec\n\nfunc Marshal(v any) ([]byte, error) { return nil, nil }\n",
            ),
            (
                "proto/proto.go",
                "package proto\n\nfunc Marshal(v any) ([]byte, error) { return nil, nil }\n",
            ),
            (
                "user/user.go",
                "package user\n\nimport (\n\t\"example.com/m/codec\"\n\t\"example.com/m/proto\"\n)\n\nfunc Go() {\n\t_, _ = codec.Marshal(1)\n\t_, _ = proto.Marshal(1)\n}\n",
            ),
        ];
        assert_eq!(
            calls_of(&go, "codec/codec.go"),
            owned(&[("user/user.go", 9, "Marshal", Link::Imports)])
        );
        let rust = [
            ("Cargo.toml", "[package]\nname = \"r\"\n"),
            ("src/lib.rs", "mod color;\nmod user;\nmod util;\n"),
            (
                "src/color.rs",
                "pub struct Color;\nimpl Color {\n    pub fn new() -> Self { Color }\n}\n",
            ),
            (
                "src/util.rs",
                "pub struct Path;\nimpl Path {\n    pub fn new() -> Self { Path }\n}\n",
            ),
            (
                "src/user.rs",
                "use crate::{color::Color, util::Path};\nfn go() {\n    Color::new();\n    Path::new();\n}\n",
            ),
        ];
        assert_eq!(
            calls_of(&rust, "src/color.rs"),
            owned(&[
                ("src/user.rs", 3, "new", Link::Imports),
                ("src/user.rs", 4, "new", Link::ByName),
            ])
        );
    }

    /// `os.Open()` is no call of the `Open` a file beside it defines, by an
    /// alias neither. A value that has the package's name can be of a type of
    /// the target, and without a `go.mod` no import says where it leads.
    #[test]
    fn a_call_through_another_package_is_not_of_the_same_package() {
        let files = [
            (
                "a.go",
                "package m\n\ntype File struct{}\n\nfunc (File) Open(s string) {}\n",
            ),
            (
                "b.go",
                "package m\n\nimport (\n\t\"os\"\n\tzip \"archive/zip\"\n)\n\nfunc f() { os.Open(\"\") }\nfunc g() { zip.Open(\"\") }\nfunc h(os File) { os.Open(\"\") }\nfunc i() { zip.Default.Open(\"\") }\n",
            ),
        ];
        let kept = [
            ("b.go", 10, "File", Link::SamePackage),
            ("b.go", 10, "Open", Link::SamePackage),
            ("b.go", 11, "Open", Link::SamePackage),
        ];
        let module = [("go.mod", "module example.com/m\n"), files[0], files[1]];
        assert_eq!(calls_of(&module, "a.go"), owned(&kept));
        let by_name = [
            ("b.go", 8, "Open", Link::ByName),
            ("b.go", 9, "Open", Link::ByName),
        ];
        let expected: Vec<_> = by_name.into_iter().chain(kept).collect();
        assert_eq!(calls_of(&files, "a.go"), owned(&expected));
    }

    /// `json.API.Marshal()` is written through `json`, the name the import
    /// of the target's package binds, and then through `API`, which the
    /// target declares.
    #[test]
    fn a_call_through_the_imported_package_and_a_member_is_imported() {
        let files = [
            ("go.mod", "module example.com/m\n\ngo 1.21\n"),
            (
                "codec/json/api.go",
                "package json\n\ntype Core struct{}\n\nfunc (Core) Marshal(v any) ([]byte, error) { return nil, nil }\n\nvar API Core\n",
            ),
            (
                "render.go",
                "package render\n\nimport \"example.com/m/codec/json\"\n\nfunc Render() {\n\t_, _ = json.API.Marshal(1)\n}\n",
            ),
        ];
        assert_eq!(
            calls_of(&files, "codec/json/api.go"),
            owned(&[("render.go", 6, "Marshal", Link::Imports)])
        );
    }

    /// An import binds the first name a call is written with, never a name
    /// further along: `Kind::Searcher(1)` is the file's own enum variant.
    /// A Rust `mod search;` binds a module, which a path goes through and a
    /// bare call never calls: `search(1)` is the file's own function.
    #[test]
    fn an_import_binds_the_first_name_of_a_call_and_a_mod_only_a_path() {
        let files = [
            (
                "src/main.rs",
                "mod search;\nuse crate::search::Searcher;\nenum Kind { Searcher(u8) }\nfn search(n: u32) {}\nfn main() {\n    search(1);\n    search::run();\n    let _ = Kind::Searcher(1);\n    Searcher.search();\n}\n",
            ),
            (
                "src/search.rs",
                "pub struct Searcher;\nimpl Searcher {\n    pub fn search(&self) {}\n}\npub fn run() {}\n",
            ),
        ];
        assert_eq!(
            calls_of(&files, "src/search.rs"),
            owned(&[
                ("src/main.rs", 6, "search", Link::ByName),
                ("src/main.rs", 7, "run", Link::Imports),
                ("src/main.rs", 8, "Searcher", Link::ByName),
                ("src/main.rs", 9, "search", Link::Imports),
            ])
        );
    }

    /// What a dot follows in Rust is a value, and a module is none: `search`
    /// in `search.run()` is the variable, whatever brings the module in. An
    /// imported static is a value.
    #[test]
    fn a_rust_module_is_reached_by_a_path_and_never_by_a_dot() {
        let files = [
            (
                "src/lib.rs",
                "mod search;\nmod user;\nfn go() {\n    let search = make();\n    search.run();\n    search::run();\n}\n",
            ),
            (
                "src/search.rs",
                "pub static ALL: All = All;\npub fn run() {}\n",
            ),
            (
                "src/user.rs",
                "use crate::search::{self, ALL};\nuse crate::search as find;\nfn go(search: S, find: S) {\n    search.run();\n    find.run();\n    find::run();\n    ALL.run();\n}\n",
            ),
        ];
        assert_eq!(
            calls_of(&files, "src/search.rs"),
            owned(&[
                ("src/lib.rs", 5, "run", Link::ByName),
                ("src/lib.rs", 6, "run", Link::Imports),
                ("src/user.rs", 4, "run", Link::ByName),
                ("src/user.rs", 5, "run", Link::ByName),
                ("src/user.rs", 6, "run", Link::Imports),
                ("src/user.rs", 7, "run", Link::Imports),
            ])
        );
    }

    /// `import shop.cart` binds `shop`, and only a call through `shop.cart` is
    /// one of the module it names.
    #[test]
    fn a_python_call_is_tied_by_the_whole_module_it_is_written_through() {
        let files = [
            ("shop/__init__.py", ""),
            ("shop/cart.py", "def add():\n    pass\n"),
            ("shop/till.py", "def add():\n    pass\n"),
            (
                "app.py",
                "import shop.cart\nimport shop.till\n\ndef go():\n    shop.cart.add()\n    shop.till.add()\n",
            ),
        ];
        assert_eq!(
            calls_of(&files, "shop/cart.py"),
            owned(&[
                ("app.py", 5, "add", Link::Imports),
                ("app.py", 6, "add", Link::ByName),
            ])
        );
    }

    /// A Rust path from `crate`, `self` or `super` says its file without an
    /// import. One to another file's definition of the name does not say this
    /// one's.
    #[test]
    fn a_rust_call_by_its_whole_path_needs_no_import() {
        let files = [
            ("src/lib.rs", "mod classify;\nmod other;\nmod user;\n"),
            (
                "src/classify.rs",
                "pub fn classify() {}\npub struct Kind;\nimpl Kind {\n    pub fn all() {}\n}\n",
            ),
            ("src/other.rs", "pub fn classify() {}\n"),
            (
                "src/user.rs",
                "fn go() {\n    crate::classify::classify();\n    super::classify::Kind::all();\n    crate::other::classify();\n    self::classify();\n}\nfn classify() {}\n",
            ),
        ];
        assert_eq!(
            calls_of(&files, "src/classify.rs"),
            owned(&[
                ("src/user.rs", 2, "classify", Link::Imports),
                ("src/user.rs", 3, "all", Link::Imports),
                ("src/user.rs", 4, "classify", Link::ByName),
                ("src/user.rs", 5, "classify", Link::ByName),
            ])
        );
    }

    /// A path that starts at a module of the file's own leads to its file, and
    /// to the file of a module inside it.
    #[test]
    fn a_use_through_a_child_module_binds_its_names() {
        let files = [
            (
                "src/lib.rs",
                "use till::ring;\nmod till;\nuse till::drawer::open;\nuse other::weigh;\nfn run() {\n    ring();\n    open();\n    weigh();\n}\n",
            ),
            (
                "src/till/mod.rs",
                "pub mod drawer;\npub fn ring() {}\npub fn open() {}\npub fn weigh() {}\n",
            ),
            ("src/till/drawer.rs", "pub fn open() {}\n"),
        ];
        assert_eq!(
            calls_of(&files, "src/till/mod.rs"),
            owned(&[
                ("src/lib.rs", 6, "ring", Link::Imports),
                ("src/lib.rs", 7, "open", Link::ByName),
                ("src/lib.rs", 8, "weigh", Link::ByName),
            ])
        );
        assert_eq!(
            calls_of(&files, "src/till/drawer.rs"),
            owned(&[("src/lib.rs", 7, "open", Link::Imports)])
        );
    }

    /// A `#[path]` says which file the module is, wherever that lies, and each
    /// platform can have its own.
    #[test]
    fn a_use_through_a_module_with_a_path_binds_its_names() {
        let files = [
            (
                "src/lib.rs",
                "#[cfg(unix)]\n#[path = \"unix.rs\"]\nmod sys;\n#[cfg(windows)]\n#[path = \"windows.rs\"]\nmod sys;\nuse sys::open;\nmod inner {\n    fn run() {\n        open();\n    }\n}\nfn run() {\n    open();\n}\n",
            ),
            ("src/unix.rs", "pub fn open() {}\n"),
            ("src/windows.rs", "pub fn open() {}\n"),
            ("src/sys.rs", "pub fn open() {}\n"),
        ];
        for (module, link) in [
            ("src/unix.rs", Link::Imports),
            ("src/windows.rs", Link::Imports),
            ("src/sys.rs", Link::ByName),
        ] {
            assert_eq!(
                calls_of(&files, module),
                owned(&[
                    ("src/lib.rs", 10, "open", link),
                    ("src/lib.rs", 14, "open", link),
                ]),
                "{module}"
            );
        }
    }

    /// A call among a macro's tokens is bare unless a path stands right
    /// before it, and then that path's first name is the one an import binds.
    #[test]
    fn a_call_inside_a_macro_is_tied_by_the_name_it_is_written_with() {
        let files = [
            ("src/lib.rs", "mod format;\nmod user;\n"),
            ("src/format.rs", "pub fn noun(n: u32) -> u32 { n }\n"),
            (
                "src/user.rs",
                "use crate::format;\nuse crate::format::noun;\nfn show(n: u32) {\n    let _ = format!(\"{} {}\", n, noun(n));\n    assert_eq!(format::noun(n), 1);\n    let _ = vec![make().noun(n), other::noun(n)];\n}\n",
            ),
        ];
        assert_eq!(
            calls_of(&files, "src/format.rs"),
            owned(&[
                ("src/user.rs", 4, "noun", Link::Imports),
                ("src/user.rs", 5, "noun", Link::Imports),
                ("src/user.rs", 6, "noun", Link::ByName),
            ])
        );
    }

    /// An import of every name (`from lib import *`) binds the target's
    /// names and its types, and nothing a call through a value reaches.
    #[test]
    fn a_glob_import_binds_bare_calls_and_the_targets_own_types() {
        let files = [
            (
                "lib.py",
                "class Engine:\n    def start(self):\n        pass\n\ndef make():\n    return Engine()\n",
            ),
            (
                "user.py",
                "from lib import *\n\ndef main(e):\n    make()\n    Engine.start(e)\n    e.start()\n",
            ),
        ];
        assert_eq!(
            calls_of(&files, "lib.py"),
            owned(&[
                ("user.py", 4, "make", Link::Imports),
                ("user.py", 5, "start", Link::Imports),
                ("user.py", 6, "start", Link::ByName),
            ])
        );
    }

    /// A name the calling file gives a meaning of its own is not the import's
    /// there: a function beside an import of every name, or a parameter named as
    /// an imported module.
    #[test]
    fn an_import_ties_no_call_of_a_name_the_file_binds_again() {
        for (till, user, tied) in [
            (
                ("src/till.rs", "pub fn open() {}\npub fn shut() {}\n"),
                (
                    "src/user.rs",
                    "use crate::till::*;\nfn open() {}\nfn a() { open(); }\nfn b() { shut(); }\n",
                ),
                [(3, "open", Link::ByName), (4, "shut", Link::Imports)],
            ),
            (
                ("till.py", "def open_it():\n    pass\n"),
                (
                    "user.py",
                    "import till\ndef a(till):\n    till.open_it()\ndef b():\n    till.open_it()\n",
                ),
                [(3, "open_it", Link::ByName), (5, "open_it", Link::Imports)],
            ),
            (
                ("till.js", "export function open() {}\n"),
                (
                    "user.js",
                    "import * as till from './till';\nfunction a(till) {\n  till.open();\n}\ntill.open();\n",
                ),
                [(3, "open", Link::ByName), (5, "open", Link::Imports)],
            ),
            (
                ("till/till.go", "package till\n\nfunc Open() {}\n"),
                (
                    "user.go",
                    "package m\n\nimport \"example.com/m/till\"\n\nfunc a(till T) { till.Open() }\nfunc b() { till.Open() }\n",
                ),
                [(5, "Open", Link::ByName), (6, "Open", Link::Imports)],
            ),
        ] {
            let files = [
                ("go.mod", "module example.com/m\n"),
                ("src/lib.rs", "mod till;\nmod user;\n"),
                till,
                user,
            ];
            let tied = tied.map(|(line, name, link)| (user.0, line, name, link));
            assert_eq!(calls_of(&files, till.0), owned(&tied), "{}", user.0);
        }
    }
}

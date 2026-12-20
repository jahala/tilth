//! File-level dependency analysis: what a file imports and what imports it.
//! `analyze_deps` returns the data; the `tilth` binary renders it for
//! `tilth_deps`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use std::sync::Mutex;

use crate::error::TilthError;
use crate::imports::{
    can_be_imported, declared_package, is_external, references, resolves_imports, rust_reexports,
    CommonJsExport, Reference, Unit,
};
use crate::lang::detect_file_type_with_content;
use crate::lang::outline::get_outline_entries;
use crate::manifests::Manifests;
use crate::search::callees::{extract_callee_names, resolve_callees};
use crate::search::callers::find_callers_batch;
use crate::search::walk::{Walk, WalkConfig};
use crate::source::mentions;
use crate::types::{is_test_file, FileType, Lang, OutlineEntry, OutlineKind, Reach};

/// How many of a file's names the call-site search looks for. Each name
/// widens the walk's pre-filter, and a file with hundreds of names would
/// parse most of the tree. Past this many, the names other files import
/// by name come first, the most imported first; then the longest, with the
/// methods an interface only declares last. A short name (`new`, `fmt`) is
/// one other files define too, so its calls say least about this file.
pub const MAX_EXPORTED_SYMBOLS: usize = 25;

/// Result of a full dependency analysis for a single file.
#[derive(Debug)]
pub struct DepsResult {
    pub target: PathBuf,
    pub uses_local: Vec<LocalDep>,
    pub uses_external: Vec<String>,
    /// Every file that calls one of the target's symbols, same directory
    /// first, then non-tests before tests, then by path.
    pub used_by: Vec<Dependent>,
    /// Code files skipped for size although they name one of the target's
    /// symbols or its module, so they may be dependents nobody checked.
    pub skipped_large: Vec<PathBuf>,
    pub exported_count: usize,
    /// The names left out of the call-site search, because the file has
    /// more than `MAX_EXPORTED_SYMBOLS` (see there for the order). Empty
    /// when every name was searched.
    pub unsearched: Vec<String>,
    /// Whether an import tilth resolves can name the target, so a
    /// dependent no import confirms is one found by name only. Where none
    /// can (Go, Java, a C source file), nothing tells a dependent found by
    /// name from a real one.
    pub importable: bool,
}

/// A local file or package the target uses, with the names it uses from it.
#[derive(Debug)]
pub struct LocalDep {
    /// A file, or the package a Go import names.
    pub unit: Unit,
    pub symbols: Vec<String>,
}

/// A file that depends on the target: it calls one of the target's names,
/// imports the target, or both.
#[derive(Debug)]
pub struct Dependent {
    pub path: PathBuf,
    /// (`calling_function`, `called_symbol`, `line`) triples.
    pub symbols: Vec<(String, String, u32)>,
    pub is_test: bool,
    /// The first lines of this file's import statements that name the
    /// target, or name `via`. Empty when the file only calls the target.
    pub import_lines: Vec<u32>,
    /// The file this one imports the target through: a file that
    /// re-exports it (`index.ts`, `__init__.py`, `export … from`). `None`
    /// when the file imports the target itself, or only calls it.
    pub via: Option<PathBuf>,
    /// The file is in the target's package, so it reaches the target's
    /// names without an import: in Go, a file of the same directory with
    /// the same `package` clause; in Java, Kotlin and Scala, a file of any
    /// of the three that declares the same package.
    pub same_package: bool,
}

/// Analyse the dependency graph for `path` within `scope`, walking it as
/// `config` says. The paths in the result are canonical.
///
/// Phase 1: Extract exported symbols from the outline.
/// Phase 2: Forward dependencies — what this file uses.
/// Phase 3: Reverse dependencies — what uses this file.
#[expect(clippy::too_many_lines, reason = "split by responsibility in #315")]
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
    let path = &path.canonicalize().map_err(|e| TilthError::IoError {
        path: path.to_path_buf(),
        source: e,
    })?;
    let scope = &scope.canonicalize().map_err(|e| TilthError::IoError {
        path: scope.to_path_buf(),
        source: e,
    })?;
    let walk = Walk::new(scope, config);
    // Every resolution of this call reads `go.mod` and `Cargo.toml` through
    // this one value, so each is found and read once.
    let manifests = &Manifests::default();

    let text = crate::source::read_source(path).map_err(|e| TilthError::IoError {
        path: path.clone(),
        source: e,
    })?;
    let code = text.and_then(
        |content| match detect_file_type_with_content(path, &content) {
            FileType::Code(lang) => Some((content, lang)),
            _ => None,
        },
    );

    let Some((content, lang)) = code else {
        // A file that is not code, a binary one included, has no deps.
        return Ok(DepsResult {
            target: path.clone(),
            uses_local: Vec::new(),
            uses_external: Vec::new(),
            used_by: Vec::new(),
            skipped_large: Vec::new(),
            exported_count: 0,
            unsearched: Vec::new(),
            importable: false,
        });
    };

    // ── Phase 1: The names other files can use ───────────────────────────────

    let entries = get_outline_entries(&content, lang);
    let names = TargetNames::of(&entries, &content, lang);

    // The names only declared here, without a body: an interface's or a
    // trait's methods. Past the cap they are searched last.
    let mut bodied: HashSet<&str> = HashSet::new();
    let mut declared: HashSet<&str> = HashSet::new();
    for entry in entries
        .iter()
        .chain(entries.iter().flat_map(|e| &e.children))
    {
        if entry.bodiless {
            declared.insert(&entry.name);
        } else {
            bodied.insert(&entry.name);
        }
    }
    let declared_only: HashSet<&str> = declared.difference(&bodied).copied().collect();

    // The files that import this one. What their import statements name
    // is what other files use, so past the cap those names are searched
    // first.
    let mut skipped_importers = Vec::new();
    let direct = importers_of(
        std::slice::from_ref(path),
        Search {
            walk,
            manifests,
            keep: &|_| true,
            through: false,
        },
        &mut skipped_importers,
    )?;

    // A name the language keeps to its own file is searched only when an
    // importer's statement names it, as Python lets a file import
    // `_helper`, and only that importer's calls of it count.
    let mut all_names: Vec<String> = names
        .all()
        .into_iter()
        .filter(|&(name, reach)| {
            reach > Reach::File
                || direct
                    .iter()
                    .any(|importer| mentions(importer.statements.as_bytes(), name))
        })
        .map(|(name, _)| name.to_string())
        .collect();
    all_names.sort();
    let exported_count = all_names.len();
    let (searched, unsearched) = choose_names(all_names, &direct, &declared_only);

    // ── Phase 2: Forward dependencies ────────────────────────────────────────

    // What the imports name, whether or not a name is used from it: a file,
    // or the package a Go import names.
    let mut local: HashMap<Unit, Vec<String>> = HashMap::new();
    let mut external_set: HashSet<String> = HashSet::new();
    for reference in references(&content, lang) {
        let units = reference.resolve_units(path, lang, manifests);
        if !units.is_empty() {
            for unit in units {
                local.entry(unit).or_default();
            }
        } else if let Reference::Import { import, .. } = reference {
            if is_external(&import.source, lang)
                && !is_stdlib(&import.source, lang)
                && is_valid_module_path(&import.source)
            {
                external_set.insert(import.source);
            }
        }
    }

    // The names used from them, by callee resolution. A name defined in a
    // file of an imported package is used from the package; any other is
    // used from its file, as one of the target's own package is.
    let callee_names = extract_callee_names(&content, lang, None);
    for callee in resolve_callees(&callee_names, path, &content, bloom) {
        if callee.file == *path {
            continue;
        }
        let package = callee
            .file
            .parent()
            .map(|dir| Unit::Package(dir.to_path_buf()))
            .filter(|package| local.contains_key(package));
        let unit = package.unwrap_or(Unit::File(callee.file));
        local.entry(unit).or_default().push(callee.name);
    }

    // Sort symbols within each dep, then build the list sorted by path
    let mut uses_local: Vec<LocalDep> = local
        .into_iter()
        .map(|(unit, mut symbols)| {
            symbols.sort();
            symbols.dedup();
            LocalDep { unit, symbols }
        })
        .collect();
    uses_local.sort_by(|a, b| a.unit.path().cmp(b.unit.path()));

    // External deps: one per module the imports name that is not local
    let mut uses_external: Vec<String> = external_set.into_iter().collect();
    uses_external.sort();

    // ── Phase 3: Reverse dependencies ────────────────────────────────────────

    // A call written through the target's module needs no import of the
    // name it calls: Python's `fastapi.exceptions.FastAPIError()`, Rust's
    // `types::truncate_str()`, `super::anchor_path()`, `crate::run()`.
    let module = module_name(path, manifests);
    let through_module = |qualifier: Option<&str>| {
        qualifier.is_some_and(|q| {
            Some(q) == module.as_deref() || (lang == Lang::Rust && matches!(q, "super" | "crate"))
        })
    };
    let (calls, skipped_large) = if searched.is_empty() {
        (HashMap::new(), Vec::new())
    } else {
        let symbols_set: HashSet<String> = searched.iter().cloned().collect();
        // The calls of the target's names, by file. Calls from within the
        // target file itself are self-references, not dependents.
        let found = find_callers_batch(&symbols_set, walk, bloom, None, |sites| {
            let dep_path = sites.first().map(|(_, m)| m.path.clone())?;
            if dep_path == *path {
                return None;
            }
            let calls: Vec<Call> = sites
                .into_iter()
                .map(|(name, m)| Call {
                    by_path: through_module(m.qualifier.as_deref()),
                    caller: m.calling_function,
                    name,
                    line: m.line,
                })
                .collect();
            Some((dep_path, calls))
        })?;
        let by_path: HashMap<PathBuf, Vec<Call>> = found.per_file.into_iter().flatten().collect();
        (by_path, found.skipped_large)
    };

    // Files that import the target, whether or not they call it, and the
    // files that import it through a re-exporting file. The names keep the
    // second kind honest: a file that imports a barrel for something else
    // does not depend on the target.
    let mut every_name = searched;
    every_name.extend(unsearched.iter().cloned());
    let importers = with_reexport_importers(
        path,
        direct,
        walk,
        manifests,
        &every_name,
        &mut skipped_importers,
    )?;
    // A big file that names the target's module was not read for imports.
    let mut skipped_large = skipped_large;
    skipped_large.extend(skipped_importers);
    skipped_large.sort();
    skipped_large.dedup();
    let mut importers: HashMap<PathBuf, Importer> = importers
        .into_iter()
        .map(|importer| (importer.path.clone(), importer))
        .collect();

    // A dependent's rows are its calls of names it reaches: through its
    // imports of the target, or by the language's rule. A file left with
    // no row and no import of the target does not depend on it.
    let package = declared_package(&content, lang);
    let target_crate = cargo_package(path);
    let mut candidates: Vec<PathBuf> = calls.keys().chain(importers.keys()).cloned().collect();
    candidates.sort();
    candidates.dedup();
    let mut calls = calls;
    let mut used_by: Vec<Dependent> = Vec::new();
    for dep_path in candidates {
        let same_package = package
            .as_deref()
            .is_some_and(|package| in_package(&dep_path, path, lang, package));
        // Where the target's package cannot be told, a name of the package
        // is taken to reach every file, as before.
        let shares_package = match lang {
            Lang::Rust => cargo_package(&dep_path) == target_crate,
            _ => package.is_none() || same_package,
        };
        let importer = importers.remove(&dep_path);
        let takes = importer.as_ref().map(|importer| &importer.takes);
        let mut symbols: Vec<(String, String, u32)> = calls
            .remove(&dep_path)
            .unwrap_or_default()
            .into_iter()
            .filter(|call| names.reaches(&call.name, takes, call.by_path, shares_package))
            .map(|call| (call.caller, call.name, call.line))
            .collect();
        symbols.sort();
        symbols.dedup();
        let (import_lines, via) = importer.map_or((Vec::new(), None), |importer| {
            (importer.lines, importer.via)
        });
        if symbols.is_empty() && import_lines.is_empty() {
            continue;
        }
        used_by.push(Dependent {
            is_test: is_test_file(&dep_path),
            path: dep_path,
            symbols,
            import_lines,
            via,
            same_package,
        });
    }

    let target_dir = path.parent();
    // Sort: same directory first, non-tests before tests, then alphabetical
    used_by.sort_by(|a, b| {
        let a_same_dir = target_dir.is_some_and(|d| a.path.parent() == Some(d));
        let b_same_dir = target_dir.is_some_and(|d| b.path.parent() == Some(d));
        b_same_dir
            .cmp(&a_same_dir)
            .then_with(|| a.is_test.cmp(&b.is_test))
            .then_with(|| a.path.cmp(&b.path))
    });

    Ok(DepsResult {
        target: path.clone(),
        uses_local,
        uses_external,
        used_by,
        skipped_large,
        exported_count,
        unsearched,
        importable: can_be_imported(path, lang, manifests),
    })
}

/// Whether `file` is in `package`, the one `target`, of `lang`, declares:
/// for Go, in the target's directory; for Java, Kotlin and Scala, anywhere,
/// since the three share packages on the JVM.
fn in_package(file: &Path, target: &Path, lang: Lang, package: &str) -> bool {
    let jvm = |l: Lang| matches!(l, Lang::Java | Lang::Kotlin | Lang::Scala);
    let Ok(Some(content)) = crate::source::read_source(file) else {
        return false;
    };
    let FileType::Code(file_lang) = detect_file_type_with_content(file, &content) else {
        return false;
    };
    let shares = match lang {
        Lang::Go => file_lang == Lang::Go && file.parent() == target.parent(),
        _ => jvm(lang) && jvm(file_lang),
    };
    shares && declared_package(&content, file_lang).as_deref() == Some(package)
}

/// The directory of the Cargo package `file` belongs to: the nearest one at
/// or above it that holds a `Cargo.toml`. A crate's items short of `pub`
/// reach the files of its package at most.
fn cargo_package(file: &Path) -> Option<&Path> {
    file.ancestors()
        .skip(1)
        .find(|dir| dir.join("Cargo.toml").is_file())
}

/// The names of a target file that other files may use, by its language's
/// visibility rules, each with the widest reach a declaration of it has.
struct TargetNames {
    /// The names of the file's own top-level declarations and re-exports,
    /// which another file reaches through an import, or by the rule where
    /// the language needs none.
    top: HashMap<String, Reach>,
    /// The names of members of its types and modules. A value of a type
    /// carries its methods into files that never name the type, so a
    /// member is reached by the rule alone.
    members: HashMap<String, Reach>,
}

impl TargetNames {
    /// The names of the outline `entries` of a file of `lang` holding
    /// `content`, and the names a Rust file re-exports.
    fn of(entries: &[OutlineEntry], content: &str, lang: Lang) -> Self {
        let mut names = Self {
            top: HashMap::new(),
            members: HashMap::new(),
        };
        for entry in entries {
            match entry.kind {
                OutlineKind::Import => {}
                // A clause specifier is a name other files import from here,
                // under its exported name: `export { readPlan as parsePlan }`
                // is used as `parsePlan`. Other export entries (`export * from`,
                // `export default <expr>`) name nothing.
                OutlineKind::Export => {
                    if entry.signature.is_some() && lang.names().is_name(&entry.name) {
                        admit(&mut names.top, &entry.name, entry.reach);
                    }
                }
                _ => {
                    admit(&mut names.top, &entry.name, entry.reach);
                    for child in &entry.children {
                        if !matches!(child.kind, OutlineKind::Import | OutlineKind::Export) {
                            // A member is used through its type, so it
                            // reaches no further than the type.
                            let reach = child.reach.min(entry.reach);
                            admit(&mut names.members, &child.name, reach);
                        }
                    }
                }
            }
        }
        if lang == Lang::Rust {
            for (name, reach) in rust_reexports(content) {
                admit(&mut names.top, &name, reach);
            }
        }
        names
    }

    /// Every name, with the widest reach it has as either kind.
    fn all(&self) -> HashMap<&str, Reach> {
        let mut all: HashMap<&str, Reach> = HashMap::new();
        for (name, &reach) in self.top.iter().chain(&self.members) {
            let widest = all.entry(name).or_insert(reach);
            *widest = (*widest).max(reach);
        }
        all
    }

    /// Whether a call of the target's `name`, in a file whose imports of
    /// the target take `takes` (`None`: it imports none) and which
    /// `shares_package` with it or not, can reach it. A top-level name its
    /// statements name it reaches. One they do not name it reaches as far
    /// as the language lets when they take every name, when the call is
    /// written through the target's module (`by_path`), or when it imports
    /// none. A member it reaches as far as the language lets.
    fn reaches(
        &self,
        name: &str,
        takes: Option<&Takes>,
        by_path: bool,
        shares_package: bool,
    ) -> bool {
        let lets = |reach: Option<&Reach>| match reach {
            Some(Reach::Public) => true,
            Some(Reach::Package) => shares_package,
            Some(Reach::File) | None => false,
        };
        let by_rule = lets(self.top.get(name));
        let top = takes.map_or(by_rule, |takes| {
            takes.named.contains(name) || ((takes.every || by_path) && by_rule)
        });
        top || lets(self.members.get(name))
    }
}

/// Records `name` in `names` with `reach`, or widens the reach it has,
/// unless it is a placeholder.
fn admit(names: &mut HashMap<String, Reach>, name: &str, reach: Reach) {
    if is_placeholder_name(name) {
        return;
    }
    let widest = names.entry(name.to_string()).or_insert(reach);
    *widest = (*widest).max(reach);
}

/// What a file's import statements take of the file they import.
#[derive(Default)]
struct Takes {
    /// Every name the imported file lets other files use: a glob, a whole
    /// module or a namespace.
    every: bool,
    /// The names the statements name: `use t::{A, B}`, `from t import a`,
    /// `import { a } from "./t"`.
    named: HashSet<String>,
}

impl Takes {
    /// Adds what `reference`, an import of the `lang` file `resolved`,
    /// takes of it. A Rust path that ends in the module's own name, or in
    /// a glob, takes the module whole; any other names an item of it. A
    /// Python name that is the module's own name imports the module.
    fn add(&mut self, reference: &Reference, resolved: &Path, lang: Lang, manifests: &Manifests) {
        let Reference::Import { import, .. } = reference else {
            // A Rust `mod` declaration makes the whole module the file's.
            self.every = true;
            return;
        };
        let module = module_name(resolved, manifests);
        match lang {
            Lang::Rust => match import.source.rsplit("::").next() {
                Some(item) if item != "*" && Some(item) != module.as_deref() => {
                    self.named.insert(item.to_string());
                }
                _ => self.every = true,
            },
            Lang::Python | Lang::TypeScript | Lang::Tsx | Lang::JavaScript => {
                let names_the_module =
                    lang == Lang::Python && import.names.iter().any(|n| Some(n) == module.as_ref());
                if import.names.is_empty() || names_the_module {
                    self.every = true;
                } else {
                    self.named.extend(import.names.iter().cloned());
                }
            }
            _ => self.every = true,
        }
    }

    fn extend(&mut self, other: Self) {
        self.every |= other.every;
        self.named.extend(other.named);
    }
}

/// A call of one of the target's names, found by the call-site search.
struct Call {
    /// The function the call sits in.
    caller: String,
    name: String,
    line: u32,
    /// Written through a path that may name the target's module:
    /// `module.name()`, and Rust's `module::name()`, `super::name()` and
    /// `crate::name()`.
    by_path: bool,
}

/// A file found to import one of the files it was searched for.
struct Importer {
    path: PathBuf,
    /// First lines of the statements that name the file.
    lines: Vec<u32>,
    /// The text of those statements, which names what the file imports.
    statements: String,
    /// The re-exporting file the import goes through, `None` for the target.
    via: Option<PathBuf>,
    /// What the file passes on of what it imports to its own importers.
    passes_on: PassesOn,
    /// What its statements take of the file they import.
    takes: Takes,
}

/// What a file passes on, to its own importers, of a file it imports.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PassesOn {
    /// Nothing: the file only uses it.
    Nothing,
    /// Some or all of its names, among the file's own: the file is a
    /// barrel, and an importer that names one of them depends on it.
    Names,
    /// The whole module, as the file's exports
    /// (`module.exports = require("./target")`): an importer of the file
    /// imports it as surely as an importer of it does.
    Module,
}

/// The names to search for call sites, and the ones left out: all of
/// them up to `MAX_EXPORTED_SYMBOLS`; past it, the names the most
/// `importers` name in their import statements, then the names defined
/// with a body before those only `declared` without one, then the longest.
/// Ranked by how many files mention a name, in the whole tree or in the
/// importers' text, the generic names won: `new`, `default` and `build`
/// took ripgrep's searcher from 14 dependents to 68, nearly all of them
/// false. An import statement names what a file takes from this one. A
/// call of an interface method by name may run any implementation, so it
/// is weaker evidence of a dependent than a call of a function.
fn choose_names(
    names: Vec<String>,
    importers: &[Importer],
    declared: &HashSet<&str>,
) -> (Vec<String>, Vec<String>) {
    if names.len() <= MAX_EXPORTED_SYMBOLS {
        return (names, Vec::new());
    }
    let mut ranked: Vec<(usize, bool, String)> = names
        .into_iter()
        .map(|name| {
            let imported_by = importers
                .iter()
                .filter(|i| mentions(i.statements.as_bytes(), &name))
                .count();
            (imported_by, declared.contains(name.as_str()), name)
        })
        .collect();
    ranked.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| b.2.len().cmp(&a.2.len()))
            .then_with(|| a.2.cmp(&b.2))
    });
    let mut searched: Vec<String> = ranked.into_iter().map(|(_, _, name)| name).collect();
    let unsearched = searched.split_off(MAX_EXPORTED_SYMBOLS);
    (searched, unsearched)
}

/// `direct`, the files that import `target`, followed by every file that
/// imports one of those that pass it on, and so on up the chain. Every
/// importer of a file whose exports are the target's (or whose exports are
/// another such file's) is followed; an importer of a barrel is followed
/// when its statement names one of `names`. Each file once, with what all
/// its statements found take of the target.
fn with_reexport_importers(
    target: &Path,
    direct: Vec<Importer>,
    walk: Walk<'_>,
    manifests: &Manifests,
    names: &[String],
    skipped_large: &mut Vec<PathBuf>,
) -> Result<Vec<Importer>, TilthError> {
    let mut seen: Seen = HashMap::from([(target.to_path_buf(), None)]);
    let mut out = Vec::new();
    let mut next = Barrels::default();
    next.admit(direct, true, &mut seen, &mut out);
    let names_one = |text: &str| names.iter().any(|n| mentions(text.as_bytes(), n));
    let through = |keep| Search {
        walk,
        manifests,
        keep,
        through: true,
    };
    while !next.is_empty() {
        let Barrels { whole, named } = std::mem::take(&mut next);
        if !whole.is_empty() {
            let found = importers_of(&whole, through(&|_| true), skipped_large)?;
            next.admit(found, true, &mut seen, &mut out);
        }
        if !named.is_empty() {
            let found = importers_of(&named, through(&names_one), skipped_large)?;
            next.admit(found, false, &mut seen, &mut out);
        }
    }
    Ok(out)
}

/// The files an importer walk has met, canonical: each importer with its
/// place in the walk's result, and the target with none.
type Seen = HashMap<PathBuf, Option<usize>>;

/// The files that pass the target on, whose importers are looked up next.
#[derive(Default)]
struct Barrels {
    /// Files whose exports are the target's: each importer imports it.
    whole: Vec<PathBuf>,
    /// Files that pass on some of the target's names: an importer imports
    /// it when its statement names one of them.
    named: Vec<PathBuf>,
}

impl Barrels {
    fn is_empty(&self) -> bool {
        self.whole.is_empty() && self.named.is_empty()
    }

    /// Adds each of `found` not yet `seen` to `out`, and to the barrels
    /// when it passes the target on. With `whole`, `found` import files
    /// whose exports are the target's, so a file whose exports are its
    /// import's has the target's too. A file met again, other than the
    /// target, imports the target by one more statement, which may take
    /// other names of it: `from fastapi.routing import APIRoute` and
    /// `from fastapi import APIRouter` in one file.
    fn admit(
        &mut self,
        found: Vec<Importer>,
        whole: bool,
        seen: &mut Seen,
        out: &mut Vec<Importer>,
    ) {
        for importer in found {
            let canonical = importer
                .path
                .canonicalize()
                .unwrap_or_else(|_| importer.path.clone());
            if let Some(&met) = seen.get(&canonical) {
                if let Some(at) = met {
                    out[at].takes.extend(importer.takes);
                }
                continue;
            }
            seen.insert(canonical.clone(), Some(out.len()));
            match importer.passes_on {
                PassesOn::Module if whole => self.whole.push(canonical),
                PassesOn::Module | PassesOn::Names => self.named.push(canonical),
                PassesOn::Nothing => {}
            }
            out.push(importer);
        }
    }
}

/// How an importer walk looks for importers.
#[derive(Clone, Copy)]
struct Search<'a> {
    walk: Walk<'a>,
    /// The project manifests every resolution of the call reads.
    manifests: &'a Manifests,
    /// Whether an import statement's text counts.
    keep: &'a (dyn Fn(&str) -> bool + Sync),
    /// The targets are re-exporting files, and each importer records the
    /// one it imports as its `via`.
    through: bool,
}

/// The files `search` walks whose imports resolve to one of `targets`
/// (canonical paths) by a statement whose text its `keep` accepts, sorted
/// by path. A file is parsed only when its text names a target's module
/// and passes `keep`, so the walk parses few files. Files over the size
/// cap whose text holds a target's `module_name` as a word are added to
/// `skipped_large`.
fn importers_of(
    targets: &[PathBuf],
    search: Search<'_>,
    skipped_large: &mut Vec<PathBuf>,
) -> Result<Vec<Importer>, TilthError> {
    let modules: Vec<String> = targets
        .iter()
        .filter_map(|t| module_name(t, search.manifests))
        .collect();
    let stems: Vec<String> = targets
        .iter()
        .flat_map(|t| module_stems(t, search.manifests))
        .collect();
    let names: HashSet<&std::ffi::OsStr> = targets.iter().filter_map(|t| t.file_name()).collect();
    let found: Mutex<Vec<Importer>> = Mutex::new(Vec::new());
    let too_large: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    let walker = super::walk::walker(search.walk)?;
    walker.run(|| {
        let found = &found;
        let too_large = &too_large;
        let wanted = Wanted {
            targets,
            modules: &modules,
            stems: &stems,
            names: &names,
        };
        Box::new(move |entry| {
            let Ok(entry) = entry else {
                return ignore::WalkState::Continue;
            };
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                return ignore::WalkState::Continue;
            }
            let file = entry.path();
            match imports_one_of(file, &wanted, search) {
                ImportScan::Importer(importer) => found
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(importer),
                ImportScan::TooLarge => too_large
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(file.to_path_buf()),
                ImportScan::No => {}
            }
            ignore::WalkState::Continue
        })
    });
    let mut found = found
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    found.sort_by(|a, b| a.path.cmp(&b.path));
    skipped_large.extend(
        too_large
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    Ok(found)
}

/// What one file of an importer walk is.
enum ImportScan {
    Importer(Importer),
    /// Over the size cap, with a target's module named in its text.
    TooLarge,
    No,
}

/// The files an importer walk looks for, and the words that pre-filter it.
struct Wanted<'a> {
    /// Canonical paths.
    targets: &'a [PathBuf],
    /// Each target's `module_name`.
    modules: &'a [String],
    /// Each target's `module_stems`.
    stems: &'a [String],
    /// Each target's file name.
    names: &'a HashSet<&'a std::ffi::OsStr>,
}

/// `file` as an `Importer` of one of the `wanted` targets, if its imports
/// name one.
fn imports_one_of(file: &Path, wanted: &Wanted<'_>, search: Search<'_>) -> ImportScan {
    let resolvable = matches!(
        crate::lang::detect_file_type(file),
        FileType::Code(lang) if resolves_imports(lang)
    );
    if !resolvable {
        return ImportScan::No;
    }
    let Ok(meta) = std::fs::metadata(file) else {
        return ImportScan::No;
    };
    if meta.len() > crate::source::MAX_FILE_SIZE {
        let modules: Vec<&str> = wanted.modules.iter().map(String::as_str).collect();
        return if crate::source::file_mentions(file, &modules) {
            ImportScan::TooLarge
        } else {
            ImportScan::No
        };
    }
    importer_from(file, wanted, search).map_or(ImportScan::No, ImportScan::Importer)
}

/// `file`, under the size cap, as an `Importer` of one of the `wanted`
/// targets.
fn importer_from(file: &Path, wanted: &Wanted<'_>, search: Search<'_>) -> Option<Importer> {
    let Search {
        manifests,
        keep,
        through,
        ..
    } = search;
    let Wanted {
        targets,
        stems,
        names,
        ..
    } = *wanted;
    let content = crate::source::read_source(file).ok().flatten()?;
    if !stems
        .iter()
        .any(|s| memchr::memmem::find(content.as_bytes(), s.as_bytes()).is_some())
    {
        return None;
    }
    // A file that names none of what `keep` wants can still pass it all on
    // with a statement that spells no name: `export * from`,
    // `module.exports = require("./target")`,
    // `Object.assign(exports, require("./target"))` or TypeScript's
    // `export = require("./target")`. Any `*` would not do as a pre-filter:
    // most Python files hold `*args`.
    let mentions_wanted = keep(&content);
    let may_take_all = ["import *", "export *", "exports", "export ="]
        .iter()
        .any(|all| memchr::memmem::find(content.as_bytes(), all.as_bytes()).is_some());
    if !mentions_wanted && !may_take_all {
        return None;
    }
    let FileType::Code(lang) = detect_file_type_with_content(file, &content) else {
        return None;
    };
    let mut lines = Vec::new();
    let mut statements = String::new();
    let mut takes = Takes::default();
    let mut via = None;
    let barrel_file = is_reexporting_file(file);
    let mut passes_on = if barrel_file {
        PassesOn::Names
    } else {
        PassesOn::Nothing
    };
    let own_path = file.canonicalize().ok()?;
    for reference in references(&content, lang) {
        let target = reference
            .resolve(file, lang, manifests)
            .into_iter()
            .filter(|r| r.file_name().is_some_and(|n| names.contains(n)))
            .map(|r| r.canonicalize().unwrap_or(r))
            .find(|r| targets.contains(r) && *r != own_path);
        let Some(resolved) = target else {
            continue;
        };
        let (start_line, end_line) = reference.lines();
        let statement = content
            .lines()
            .skip(start_line as usize - 1)
            .take((end_line - start_line) as usize + 1)
            .collect::<Vec<_>>()
            .join("\n");
        // A star statement takes every name without spelling one. Passing
        // them on (`export *`, a star import in a package's entry file, or
        // a CommonJS file's exports) carries the target to the file's own
        // importers; taking them (`import * as ns`) uses the target when
        // the file names it.
        let star = star_statement(&statement, lang);
        let commonjs = reference.commonjs_export();
        let passes_every_name = star.is_some_and(|reexport| reexport || barrel_file)
            || commonjs.is_some_and(|export| export >= CommonJsExport::EveryName);
        if !(keep(&statement) || passes_every_name || (star.is_some() && mentions_wanted)) {
            continue;
        }
        lines.push(start_line);
        takes.add(&reference, &resolved, lang, manifests);
        if through {
            via.get_or_insert(resolved);
        }
        let passes = match commonjs {
            Some(CommonJsExport::Module) => PassesOn::Module,
            Some(CommonJsExport::EveryName | CommonJsExport::OneName) => PassesOn::Names,
            // `export { x } from "./target"` passes the target on.
            None if is_es_export(&statement, lang) => PassesOn::Names,
            None => PassesOn::Nothing,
        };
        passes_on = passes_on.max(passes);
        statements.push_str(&statement);
        statements.push('\n');
    }
    if lines.is_empty() {
        return None;
    }
    lines.sort_unstable();
    lines.dedup();
    Some(Importer {
        path: file.to_path_buf(),
        lines,
        statements,
        via,
        passes_on,
        takes,
    })
}

/// Whether `statement` is a JavaScript or TypeScript `export` statement.
/// The keyword is a word: `exports.x = …` and `exporter = …` are not one.
fn is_es_export(statement: &str, lang: Lang) -> bool {
    matches!(lang, Lang::TypeScript | Lang::Tsx | Lang::JavaScript)
        && statement
            .trim_start()
            .strip_prefix("export")
            .is_some_and(|rest| {
                !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_' || c == '$')
            })
}

/// Whether `statement` takes every name a module exports: `Some(true)` for
/// a JavaScript or TypeScript `export * from`, which passes them on, and
/// `Some(false)` for `import * as ns from` or Python's `from m import *`.
fn star_statement(statement: &str, lang: Lang) -> Option<bool> {
    let text = statement.trim_start();
    match lang {
        Lang::TypeScript | Lang::Tsx | Lang::JavaScript => {
            let rest = |keyword: &str| {
                text.strip_prefix(keyword)
                    .is_some_and(|r| r.trim_start().starts_with('*'))
            };
            if rest("export") {
                Some(true)
            } else if rest("import") {
                Some(false)
            } else {
                None
            }
        }
        Lang::Python => text
            .split_once(" import ")
            .is_some_and(|(_, names)| names.trim() == "*")
            .then_some(false),
        _ => None,
    }
}

/// A file whose role is to re-export its package: `index.ts`, `__init__.py`.
fn is_reexporting_file(file: &Path) -> bool {
    let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
    name == "__init__.py"
        || matches!(
            name.rsplit_once('.'),
            Some(("index", "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs"))
        )
}

/// The words an import of `path` contains one of: its module's name, and
/// its file stem, by which a file beside a package's entry file can import
/// it (`./index`). A Go import names a package, never a file.
fn module_stems(path: &Path, manifests: &Manifests) -> Vec<String> {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|_| path.extension().is_none_or(|e| e != "go"));
    let mut stems: Vec<String> = module_name(path, manifests)
        .into_iter()
        .chain(stem.map(str::to_string))
        .collect();
    stems.dedup();
    stems
}

/// The name an import gives `path`'s module: its file stem, or for a
/// package's entry file (`mod.rs`, `index.ts`, `__init__.py`) its
/// directory's name. The entry's own stem names no one package, and
/// nearly every big file holds it as a word, as in `mod tests`. A Go file's
/// module is its package, named by the last part of its import path, and
/// a Rust library's root file is named by the library's name.
fn module_name(path: &Path, manifests: &Manifests) -> Option<String> {
    let dir = path.parent()?;
    match path.extension().and_then(|e| e.to_str()) {
        Some("go") => {
            if let Some(module) = manifests.go_module(dir) {
                return if dir == module.root {
                    module.path.rsplit('/').next().map(str::to_string)
                } else {
                    dir.file_name()?.to_str().map(str::to_string)
                };
            }
        }
        Some("rs") => {
            if let Some(library) = manifests.rust_library_name(path) {
                return Some(library);
            }
        }
        _ => {}
    }
    let is_package_entry =
        is_reexporting_file(path) || path.file_name().is_some_and(|n| n == "mod.rs");
    let name = if is_package_entry {
        dir.file_name()
    } else {
        path.file_stem()
    };
    name?.to_str().map(str::to_string)
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// Returns true if the name is a noise/placeholder that should be excluded
/// from the reverse-dependency search.
fn is_placeholder_name(name: &str) -> bool {
    if name == "<anonymous>" {
        return true;
    }
    if name.starts_with('<') {
        return true;
    }
    if name.starts_with("impl ") {
        return true;
    }
    // Single-character names are too generic (e.g. `T`, `E`, `f`)
    if name.chars().count() == 1 {
        return true;
    }
    false
}

/// Returns true if the import source is a standard library module.
/// Agents can't navigate into stdlib — showing these is noise.
fn is_stdlib(source: &str, lang: crate::types::Lang) -> bool {
    crate::lang::spec::spec(lang).stdlib.matches(source)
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
                    .to_string_lossy()
                    .into_owned()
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

    fn write(root: &Path, rel: &str, content: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn dependents_of(root: &Path, rel: &str) -> Vec<(String, Vec<String>, Option<String>)> {
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let result = analyze_deps(&root.join(rel), root, &bloom, WalkConfig::default()).unwrap();
        let root = &root.canonicalize().unwrap();
        result
            .used_by
            .into_iter()
            .map(|d| {
                let rel = |p: &Path| crate::test_paths::relative(p, root);
                (
                    rel(&d.path),
                    d.symbols.into_iter().map(|(_, s, _)| s).collect(),
                    d.via.as_deref().map(rel),
                )
            })
            .collect()
    }

    /// A name exported under an alias is used under the alias. Searching
    /// only the local name, `plan.ts` had no dependents (#272).
    #[test]
    fn an_export_used_under_its_alias_has_dependents() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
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
        let root = tmp.path().canonicalize().unwrap();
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
        let root = tmp.path().canonicalize().unwrap();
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
        let root = tmp.path().canonicalize().unwrap();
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
        let root = tmp.path().canonicalize().unwrap();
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
        let root = tmp.path().canonicalize().unwrap();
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
        let real = tmp.path().canonicalize().unwrap().join("real");
        write(&real, "src/service.ts", "export function serve() { return 1; }\nexport function twice() { return serve() + serve(); }\n");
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
        let root = tmp.path().canonicalize().unwrap();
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
        let root = tmp.path().canonicalize().unwrap();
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

    /// A file over the size cap is not read for its imports. When it names
    /// the target's module, the result lists it as skipped, as the call
    /// search does for a file that names one of the target's names.
    #[test]
    fn a_big_importer_is_listed_as_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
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

    /// A package's entry file is named in imports by its directory. The
    /// entry stem itself (`mod`, `index`, `__init__`) is a word nearly every
    /// big file holds, as in `mod tests {}`, so it made every big file a
    /// skipped importer.
    #[test]
    fn a_big_file_is_listed_only_when_it_names_the_package() {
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
        ];
        for (entry, source, big, entry_word, import) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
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

    /// Past the cap, the names other files import are searched first, and
    /// the rest are reported. By length alone, the short and central `run`
    /// was the one left out (#285).
    /// Past the cap, a function's name is searched before the methods an
    /// interface declares: a call of those by name may run any
    /// implementation.
    #[test]
    fn past_the_cap_declared_methods_are_searched_last() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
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

    #[test]
    fn past_the_cap_the_names_importers_use_are_searched() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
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
            app.symbols.iter().map(|s| s.1.as_str()).collect::<Vec<_>>(),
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
        let root = tmp.path().canonicalize().unwrap();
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
        let root = tmp.path().canonicalize().unwrap();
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
        let taken = ["forge", "settle", "tally"].map(String::from);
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
        let root = tmp.path().canonicalize().unwrap();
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
        let root = tmp.path().canonicalize().unwrap();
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
        let root = tmp.path().canonicalize().unwrap();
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
        let root = tmp.path().canonicalize().unwrap();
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
        let root = &root.canonicalize().unwrap();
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
        let root = tmp.path().canonicalize().unwrap();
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
        let root = tmp.path().canonicalize().unwrap();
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
        let root = tmp.path().canonicalize().unwrap();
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
    /// in the target's package, and whether an import can name the target.
    fn packages_of(files: &[(&str, &str)], target: &str) -> (Vec<(String, bool)>, bool) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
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
                    "package com.other;\n\nclass Far {\n    int run() { return Target.helperCall(); }\n}\n",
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
    /// the package `com.ex`.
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
                    "Far.scala",
                    "package com.other\n\nobject Far {\n  def run(): Int = Target.helperCall()\n}\n",
                ),
            ],
            "Target.scala",
        );
        assert_eq!(found, pairs(&[("Far.scala", false), ("Same.scala", true)]));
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
        let root = &root.canonicalize().unwrap();
        let local = result
            .uses_local
            .iter()
            .map(|d| shown_unit(&d.unit, root))
            .collect();
        (local, result.uses_external)
    }

    /// #314: TypeScript's ESM output keeps the specifier it was given, so
    /// a source imports `./types.js` and the compiler finds `types.ts`
    /// (`.jsx` → `.tsx`, `.mjs` → `.mts`, `.cjs` → `.cts`). Read as a path
    /// on disk, the import named no file: `main.ts` used nothing local and
    /// `types.ts` had no importer.
    #[test]
    fn a_js_specifier_resolves_to_its_typescript_source() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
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
        let root = tmp.path().canonicalize().unwrap();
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
    fn units_used_by(root: &Path, rel: &str) -> Vec<(String, Vec<String>)> {
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let result = analyze_deps(&root.join(rel), root, &bloom, WalkConfig::default()).unwrap();
        let root = &root.canonicalize().unwrap();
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
        let root = tmp.path().canonicalize().unwrap();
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
        let root = tmp.path().canonicalize().unwrap();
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

    /// Each dependent of `rel`, sorted: its path, the names its rows call,
    /// and whether an import of the target confirms it.
    fn rows_of(root: &Path, rel: &str) -> Vec<(String, Vec<String>, bool)> {
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let result = analyze_deps(&root.join(rel), root, &bloom, WalkConfig::default()).unwrap();
        let root = &root.canonicalize().unwrap();
        let mut rows: Vec<_> = result
            .used_by
            .into_iter()
            .map(|d| {
                let mut names: Vec<String> = d.symbols.into_iter().map(|(_, s, _)| s).collect();
                names.dedup();
                (
                    crate::test_paths::relative(&d.path, root),
                    names,
                    !d.import_lines.is_empty(),
                )
            })
            .collect();
        rows.sort();
        rows
    }

    /// One dependent row: its path, the names it calls, and whether an
    /// import confirms it.
    fn row(path: &str, names: &[&str], imports: bool) -> (String, Vec<String>, bool) {
        (
            path.to_string(),
            names.iter().map(|n| (*n).to_string()).collect(),
            imports,
        )
    }

    /// #526: a crate's root declares a private `mod sink;`, and another
    /// crate of the workspace imports the first and calls its own method
    /// `sink`. Taking every outline name of the target as usable from
    /// outside, the method call was a confirmed use of the root. Only what
    /// the root makes public is: its `pub fn` and its `pub use`.
    #[test]
    fn a_private_module_name_is_no_use_across_crates() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write(
            &root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\n",
        );
        write(
            &root,
            "crates/searcher/Cargo.toml",
            "[package]\nname = \"grep-searcher\"\n",
        );
        write(
            &root,
            "crates/searcher/src/lib.rs",
            "pub use crate::sink::SinkError;\n\nmod sink;\n\npub fn search_slice() {}\n",
        );
        write(
            &root,
            "crates/searcher/src/sink.rs",
            "pub struct SinkError;\n",
        );
        write(
            &root,
            "crates/printer/Cargo.toml",
            "[package]\nname = \"grep-printer\"\n",
        );
        write(&root, "crates/printer/src/lib.rs", "mod standard;\n");
        write(
            &root,
            "crates/printer/src/standard.rs",
            "use grep_searcher::search_slice;\n\npub struct Standard;\n\nimpl Standard {\n    pub fn sink(&self) {}\n\n    pub fn sink_with_path(&self) {\n        self.sink();\n        search_slice();\n    }\n}\n",
        );
        assert_eq!(
            rows_of(&root, "crates/searcher/src/lib.rs"),
            [row(
                "crates/printer/src/standard.rs",
                &["search_slice"],
                true
            )]
        );
    }

    /// `rows_of` the `target` of a tree of `files`.
    fn rows_in(files: &[(&str, &str)], target: &str) -> Vec<(String, Vec<String>, bool)> {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        for (rel, content) in files {
            write(&root, rel, content);
        }
        rows_of(&root, target)
    }

    /// A Rust item short of `pub` reaches its own crate: a file of the
    /// crate that calls it by name may use it, a file of another crate
    /// may not. An import that names an item confirms it; a call of a
    /// public item the import does not name is no use of the target, unless
    /// the call names it by its path. A public method is used wherever a
    /// value of its type goes.
    #[test]
    fn rust_items_short_of_pub_reach_their_own_crate() {
        let files = [
            ("Cargo.toml", "[workspace]\nmembers = [\"core\", \"app\"]\n"),
            ("core/Cargo.toml", "[package]\nname = \"core-lib\"\n"),
            (
                "core/src/lib.rs",
                "pub struct Engine;\n\nimpl Engine {\n    pub fn start_engine(&self) {}\n    fn tune_engine(&self) {}\n}\n\npub fn other_public() {}\n\npub(crate) fn crate_helper() {}\n",
            ),
            (
                "core/src/inner.rs",
                "fn inner() {\n    crate::crate_helper();\n}\n",
            ),
            ("app/Cargo.toml", "[package]\nname = \"app\"\n"),
            (
                "app/src/main.rs",
                "use core_lib::Engine;\n\nfn main() {\n    let engine = Engine;\n    engine.start_engine();\n    engine.tune_engine();\n    other_public();\n    crate_helper();\n}\n",
            ),
            (
                "app/src/far.rs",
                "fn far() {\n    other_public();\n    crate_helper();\n}\n",
            ),
            (
                "app/src/paths.rs",
                "use core_lib::Engine;\n\nfn by_path(_: Engine) {\n    core_lib::other_public();\n}\n",
            ),
        ];
        assert_eq!(
            rows_in(&files, "core/src/lib.rs"),
            [
                row("app/src/far.rs", &["other_public"], false),
                row("app/src/main.rs", &["start_engine"], true),
                row("app/src/paths.rs", &["other_public"], true),
                row("core/src/inner.rs", &["crate_helper"], false),
            ]
        );
    }

    /// A Go name that starts in lower case is its package's: a file of the
    /// package calls it, a file of another package cannot.
    #[test]
    fn a_lower_case_go_name_is_no_use_outside_its_package() {
        let files = [
            (
                "pkg/target.go",
                "package pkg\n\nfunc Exported() int { return helper() }\n\nfunc helper() int { return 1 }\n",
            ),
            (
                "pkg/same.go",
                "package pkg\n\nfunc useIt() int { return helper() + Exported() }\n",
            ),
            (
                "other/far.go",
                "package other\n\nfunc far() int { return helper() + Exported() }\n",
            ),
        ];
        assert_eq!(
            rows_in(&files, "pkg/target.go"),
            [
                row("other/far.go", &["Exported"], false),
                row("pkg/same.go", &["Exported", "helper"], false),
            ]
        );
    }

    /// A module-level Python name that starts with `_` is its module's,
    /// unless `__all__` lists it. A file that imports it by name may use
    /// it; a call by name alone is no use. An import that names some names
    /// confirms those, and a call written through the module. In a class,
    /// only a mangled `__name` is private.
    #[test]
    fn an_underscored_python_name_is_used_only_where_imported() {
        let files = [
            (
                "lib.py",
                "__all__ = [\"run\", \"_listed\"]\n\n\ndef run():\n    pass\n\n\ndef _helper():\n    pass\n\n\ndef _listed():\n    pass\n\n\nclass Box:\n    def _peek(self):\n        pass\n\n    @property\n    def __hide(self):\n        pass\n",
            ),
            (
                "by_name.py",
                "def main(b):\n    run()\n    _helper()\n    _listed()\n    b._peek()\n    b.__hide()\n",
            ),
            (
                "named.py",
                "from lib import _helper\n\n\ndef main():\n    _helper()\n    run()\n",
            ),
            (
                "qualified.py",
                "import pkg\nfrom lib import _helper\n\n\ndef main():\n    _helper()\n    pkg.lib.run()\n",
            ),
        ];
        assert_eq!(
            rows_in(&files, "lib.py"),
            [
                row("by_name.py", &["_listed", "_peek", "run"], false),
                row("named.py", &["_helper"], true),
                row("qualified.py", &["_helper", "run"], true),
            ]
        );
    }

    /// An ES module's declaration reaches other files only when exported,
    /// and a class member unless TypeScript marks it `private`. An import
    /// that names its names confirms those of the module's own names, and
    /// a member wherever a value of its class may go. A file with no
    /// `import` or `export` is a script, whose every name is public.
    #[test]
    fn an_es_module_lets_other_files_use_what_it_exports() {
        let files = [
            (
                "lib.ts",
                "export function serve() { return helper(); }\nfunction helper() { return 1; }\nexport class Box {\n  open() { return 1; }\n  private seal() { return 2; }\n}\n",
            ),
            (
                "caller.ts",
                "function main(b: any) { serve(); helper(); b.open(); b.seal(); }\n",
            ),
            (
                "named.ts",
                "import { serve } from \"./lib\";\nexport function main(b: any) { serve(); helper(); b.open(); b.seal(); }\n",
            ),
            ("script.js", "function legacy() { return 1; }\n"),
            ("old.js", "function main() { return legacy(); }\n"),
        ];
        assert_eq!(
            rows_in(&files, "lib.ts"),
            [
                row("caller.ts", &["open", "serve"], false),
                row("named.ts", &["open", "serve"], true),
            ]
        );
        assert_eq!(
            rows_in(&files, "script.js"),
            [row("old.js", &["legacy"], false)]
        );
    }

    /// A file that imports the target directly for one name and through
    /// its package for another uses both. Admitted once, by the first
    /// statement found, it confirmed only that statement's name.
    #[test]
    fn every_statement_of_an_importer_adds_the_names_it_takes() {
        let files = [
            (
                "pkg/__init__.py",
                "from .routing import APIRoute, APIRouter\n",
            ),
            (
                "pkg/routing.py",
                "class APIRoute:\n    pass\n\n\nclass APIRouter:\n    pass\n",
            ),
            (
                "test_routes.py",
                "from pkg import APIRouter\nfrom pkg.routing import APIRoute\n\n\ndef test_both():\n    APIRouter()\n    APIRoute()\n",
            ),
        ];
        assert_eq!(
            rows_in(&files, "pkg/routing.py"),
            [
                row("pkg/__init__.py", &[], true),
                row("test_routes.py", &["APIRoute", "APIRouter"], true),
            ]
        );
    }

    /// `const { a } = require("./t")` takes `a` alone, as `import { a }`
    /// does; `const t = require("./t")` takes the module whole.
    #[test]
    fn a_destructured_require_confirms_the_names_it_takes() {
        let files = [
            (
                "lib.js",
                "export function alpha() { return 1; }\nexport function beta() { return 2; }\n",
            ),
            (
                "some.js",
                "const { alpha } = require(\"./lib\");\nfunction main() { return alpha() + beta(); }\n",
            ),
            (
                "whole.js",
                "const lib = require(\"./lib\");\nfunction main() { return lib.alpha() + lib.beta(); }\n",
            ),
        ];
        assert_eq!(
            rows_in(&files, "lib.js"),
            [
                row("some.js", &["alpha"], true),
                row("whole.js", &["alpha", "beta"], true),
            ]
        );
    }

    /// Java: `private` reaches its own file, no modifier its package, and
    /// `public` every file.
    #[test]
    fn java_access_modifiers_decide_who_uses_a_name() {
        let files = [
            (
                "src/com/ex/Target.java",
                "package com.ex;\n\npublic class Target {\n    public static int open() { return 1; }\n    static int near() { return 2; }\n    private static int hidden() { return 3; }\n}\n",
            ),
            (
                "src/com/ex/Same.java",
                "package com.ex;\n\nclass Same {\n    int run() { return Target.open() + Target.near() + Target.hidden(); }\n}\n",
            ),
            (
                "src/com/far/Far.java",
                "package com.far;\n\nclass Far {\n    int run() { return Target.open() + Target.near() + Target.hidden(); }\n}\n",
            ),
        ];
        assert_eq!(
            rows_in(&files, "src/com/ex/Target.java"),
            [
                row("src/com/ex/Same.java", &["near", "open"], false),
                row("src/com/far/Far.java", &["open"], false),
            ]
        );
    }

    /// C#: a class member without a modifier is private, as is one marked
    /// `private`; `public` and `internal` reach other files.
    #[test]
    fn csharp_members_are_private_unless_marked() {
        let files = [
            (
                "Target.cs",
                "public class Target {\n    public static int Open() { return 1; }\n    static int Plain() { return 2; }\n    private static int Hidden() { return 3; }\n    internal static int Near() { return 4; }\n}\n",
            ),
            (
                "Far.cs",
                "class Far {\n    int Run() { return Target.Open() + Target.Plain() + Target.Hidden() + Target.Near(); }\n}\n",
            ),
        ];
        assert_eq!(
            rows_in(&files, "Target.cs"),
            [row("Far.cs", &["Near", "Open"], false)]
        );
    }

    /// Kotlin: a `private` top-level function reaches its own file only.
    #[test]
    fn a_private_kotlin_function_is_no_use_elsewhere() {
        let files = [
            (
                "a/Target.kt",
                "package a\n\nfun open(): Int = 1\n\nprivate fun hidden(): Int = 2\n",
            ),
            (
                "b/Far.kt",
                "package b\n\nfun far(): Int = open() + hidden()\n",
            ),
        ];
        assert_eq!(
            rows_in(&files, "a/Target.kt"),
            [row("b/Far.kt", &["open"], false)]
        );
    }

    /// Swift: `private` and `fileprivate` reach their own file only.
    #[test]
    fn a_private_swift_function_is_no_use_elsewhere() {
        let files = [
            (
                "Target.swift",
                "func open() -> Int { return 1 }\n\nprivate func hidden() -> Int { return 2 }\n\nfileprivate func near() -> Int { return 3 }\n",
            ),
            (
                "Far.swift",
                "func far() -> Int { return open() + hidden() + near() }\n",
            ),
        ];
        assert_eq!(
            rows_in(&files, "Target.swift"),
            [row("Far.swift", &["open"], false)]
        );
    }

    /// PHP: a `private` method reaches its class only; a method without a
    /// modifier is public.
    #[test]
    fn a_private_php_method_is_no_use_elsewhere() {
        let files = [
            (
                "Target.php",
                "<?php\nclass Target {\n    public function open() { return 1; }\n    private function hidden() { return 2; }\n    function plain() { return 3; }\n}\n",
            ),
            (
                "far.php",
                "<?php\nfunction far($t) { return $t->open() + $t->hidden() + $t->plain(); }\n",
            ),
        ];
        assert_eq!(
            rows_in(&files, "Target.php"),
            [row("far.php", &["open", "plain"], false)]
        );
    }

    /// Scala: `private` and `private[this]` reach their own class; a
    /// qualified `private[ex]` reaches the package `ex`.
    #[test]
    fn a_private_scala_member_is_no_use_elsewhere() {
        let files = [
            (
                "Target.scala",
                "object Target {\n  def open(): Int = 1\n  private def hidden(): Int = 2\n  private[this] def mine(): Int = 3\n  private[ex] def near(): Int = 4\n}\n",
            ),
            (
                "Far.scala",
                "object Far {\n  def run(): Int = Target.open() + Target.hidden() + Target.mine() + Target.near()\n}\n",
            ),
        ];
        assert_eq!(
            rows_in(&files, "Target.scala"),
            [row("Far.scala", &["near", "open"], false)]
        );
    }

    /// Elixir: a `defp` function is its module's own.
    #[test]
    fn an_elixir_defp_is_no_use_elsewhere() {
        let files = [
            (
                "lib/target.ex",
                "defmodule Target do\n  def open(x), do: x\n  defp hidden(x), do: x\nend\n",
            ),
            (
                "lib/far.ex",
                "defmodule Far do\n  def run(x), do: Target.open(x) + Target.hidden(x)\nend\n",
            ),
        ];
        assert_eq!(
            rows_in(&files, "lib/target.ex"),
            [row("lib/far.ex", &["open"], false)]
        );
    }

    /// An include names a header, so a C source file is one no import can
    /// name, and its dependents can be told apart only through its header.
    #[test]
    fn only_a_target_an_import_can_name_is_importable() {
        let importable =
            |file: &str| packages_of(&[(file, "int helper_call(void) { return 1; }\n")], file).1;
        assert!(importable("lib.h"));
        assert!(importable("lib.rs"));
        assert!(importable("lib.py"));
        assert!(!importable("lib.c"));
        assert!(!importable("lib.cpp"));
        assert!(!importable("lib.rb"));
    }
}

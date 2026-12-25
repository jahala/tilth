//! Who depends on a file: every file that uses one of its names, what ties
//! each use to it, and the order they are told in.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use tree_sitter::Node;

use super::bound::Names;
use super::definers::{Definers, defined_in};
use super::importers::Importer;
use super::names::{Exports, Meaning, Nearer, Parts, parts};
use super::{Call, Dependent, ImportLine, Link};
use crate::bloom::BloomFilterCache;
use crate::canonical;
use crate::error::TilthError;
use crate::imports::written_out;
use crate::lang::import_rules::{Binding, Members};
use crate::lang::table::spec;
use crate::lang::{is_test_file, manifest_root};
use crate::manifests::Manifests;
use crate::parsed::Parsed;
use crate::search::callers::{CallerMatch, call_sites_at, walk_naming};
use crate::search::scope::{is_word_char, receiver};
use crate::search::walk::Walk;
use crate::source::file_mentions;
use crate::types::{Lang, OutlineEntry, OutlineKind};

/// The names of the target that calls are looked for of.
pub(super) struct Wide {
    /// In any file.
    pub(super) searched: HashSet<String>,
    /// In a file that imports the target, where a call that the import ties
    /// says enough of any name.
    pub(super) every: HashSet<String>,
}

/// The file whose dependents are looked for, as the files that use it see it.
pub(super) struct Target<'a> {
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
    pub(super) fn new(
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
    ) -> Option<Found<'_>> {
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
                    in_test: m.in_test,
                    caller: m.caller,
                    name,
                    line: m.line,
                };
                let is_looked_for = call.link == Link::Imports || searched.contains(&call.name);
                (is_looked_for && meaning != Some(Meaning::Another)).then_some((call, meaning))
            });
        let uses = reading.uses.into_iter();
        let import_lines = reading.import_lines.into_iter();
        let mut found = Found {
            dependent: Dependent {
                import_lines: import_lines.map(ImportLine::outside_tests).collect(),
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
            own_names: defined_in(parsed, searched),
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
struct Found<'a> {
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
    /// The target's names that it defines too.
    own_names: Vec<&'a str>,
}

impl Found<'_> {
    /// What it is once every file is read: whether one `is_program_wide`, the
    /// packages that hold a type of each name the target has one of, and how
    /// many files define each name.
    fn settled(
        self,
        is_program_wide: bool,
        holding: &HashMap<String, HashSet<Parts>>,
        definers: &Definers,
    ) -> Dependent {
        let mut dependent = self.dependent;
        if is_program_wide {
            dependent.calls.extend(self.if_program_wide);
        }
        for (nearer, calls) in self.unless_nearer {
            let holding = holding.get(&nearer.word);
            let mut packages = nearer.packages.iter();
            if holding.is_none_or(|holding| !packages.any(|package| holding.contains(package))) {
                let import = nearer.import_line.map(ImportLine::outside_tests);
                dependent.import_lines.extend(import);
                dependent.calls.extend(calls);
            }
        }
        dependent.import_lines.sort_unstable();
        dependent.import_lines.dedup();
        dependent.calls.sort();
        dependent.calls.dedup();
        dependent.other_definers = definers.of_rarest(&dependent.calls);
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
            other_definers: 0,
        }
    }
}

/// The files `walk` finds that use one of the names of `target`, by path. A
/// file it does not read for its size is added to `skipped_large` when its
/// text holds one.
pub(super) fn callers_of(
    target: &Target<'_>,
    importers: &[Importer],
    walk: Walk<'_>,
    manifests: &Manifests,
    bloom: &BloomFilterCache,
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
            if is_importer { every } else { &words }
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
    let definers = Definers::count(found.iter().flat_map(|found| &found.own_names));
    let dependents = found
        .into_iter()
        .map(|found| found.settled(is_program_wide, &holding, &definers));
    Ok(dependents
        .filter(|d| !d.calls.is_empty() || !d.import_lines.is_empty())
        .map(|d| (d.path.clone(), d))
        .collect())
}

/// Adds what each of `importers` imports to the dependents `found`, among
/// them the files that import the target and call nothing of it.
pub(super) fn add_importers(
    found: &mut HashMap<PathBuf, Dependent>,
    importers: Vec<Importer>,
    scope: &Path,
) {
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

/// The dependents `found` of `target`, in the order of `DepsResult::used_by`.
pub(super) fn in_order(found: HashMap<PathBuf, Dependent>, target: &Path) -> Vec<Dependent> {
    let mut used_by: Vec<Dependent> = found.into_values().collect();
    let rank = |d: &Dependent| {
        let by_name = (d.link() == Link::ByName).then_some(d.other_definers);
        let is_elsewhere = d.path.parent() != target.parent();
        (by_name, is_elsewhere, d.is_all_tests())
    };
    used_by.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.path.cmp(&b.path)));
    used_by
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

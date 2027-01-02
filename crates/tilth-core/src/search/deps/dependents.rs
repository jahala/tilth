//! Who depends on a file: every file that uses one of its names, what ties
//! each use to it, and the order they are told in.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use tree_sitter::Node;

use super::bound::Names;
use super::definers::{Definers, defined_in};
use super::importers::Importer;
use super::names::{Exports, Meaning, Nearer, Parts, parts};
use super::taken::things_named;
use super::{Call, Dependent, ImportLine, Link};
use crate::bloom::BloomFilterCache;
use crate::canonical;
use crate::error::TilthError;
use crate::imports::written_out;
use crate::lang::definitions::Thing;
use crate::lang::import_rules::{Binding, Members};
use crate::lang::table::spec;
use crate::lang::{is_test_file, manifest_root};
use crate::manifests::Manifests;
use crate::parsed::Parsed;
use crate::search::callers::{CallerMatch, call_sites_at, walk_naming};
use crate::search::form::{Form, first_name};
use crate::search::scope::receiver;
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
    /// What each of the names is defined as. None for a name it only passes on.
    things: HashMap<String, Vec<Thing>>,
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
        let things = parsed.map(|parsed| things_named(&names.every, path, parsed));
        Self {
            path,
            lang,
            names,
            things: things.unwrap_or_default(),
            private_names: private_names.unwrap_or_default(),
            build_package: manifest_root(path, lang.as_slice()),
            top_level: top_level.flat_map(OutlineEntry::names).collect(),
            exports,
            is_importable,
        }
    }

    /// `parsed`, the file at `path`, as a dependent, for its use of the names
    /// of the target. `None` for the target itself, whose calls are references
    /// to itself.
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
        let file = Calling::new(path, parsed, importer);
        let exports = self.exports.as_ref();
        let named: Vec<_> = sites
            .iter()
            .map(|(name, site)| (name.as_str(), site))
            .collect();
        let reading =
            exports.and_then(|exports| exports.read(path, parsed, &named, file.bindings()));
        let reading = reading.unwrap_or_default();
        let is_apart = self.is_apart_from(path, importer);
        let meanings = reading.calls.into_iter();
        let meanings = meanings.chain(std::iter::repeat(Meaning::Unsaid));
        let sites = names.into_iter().zip(sites).zip(meanings);
        let calls = sites.filter_map(|((node, (name, site)), meaning)| {
            let is_elsewhere = file.is_elsewhere(node);
            let form = Form::of(node, parsed);
            let mut things = self.things.get(&name).into_iter().flatten().peekable();
            let is_of_another =
                things.peek().is_some() && !things.any(|thing| form.can_mean(*thing));
            if meaning == Meaning::Another
                || is_of_another
                || is_apart && self.private_names.contains(&name)
                || is_elsewhere && self.is_importable
            {
                return None;
            }
            let mut link = file.link(node, &site, self, manifests);
            if let Meaning::Target(said) | Meaning::UnlessNearer(said, _) = meaning {
                link = link.min(said);
            }
            if reading.same_package && !is_elsewhere {
                link = link.min(Link::SamePackage);
            }
            let is_looked_for = link == Link::Imports || searched.contains(&name);
            let call = Call {
                caller: site.caller,
                name,
                line: site.line,
                link,
                in_test: site.in_test,
            };
            is_looked_for.then_some((call, meaning))
        });
        let import_lines = reading.import_lines.into_iter();
        let nearer = reading.nearer.into_iter();
        let mut found = Found {
            dependent: Dependent {
                import_lines: import_lines.map(ImportLine::outside_tests).collect(),
                same_package: reading.same_package,
                ..Dependent::new(path.to_path_buf(), scope)
            },
            if_program_wide: Vec::new(),
            is_program_wide: reading.is_program_wide,
            unless_nearer: nearer.map(|nearer| (nearer, Vec::new())).collect(),
            defines: reading.defines,
            own_names: defined_in(parsed, searched),
        };
        for (call, meaning) in calls.chain(reading.uses) {
            found.add(call, meaning);
        }
        Some(found)
    }

    /// Whether the file at `path` is of another build package, and so cannot
    /// use the private names. One that declares the target as its module
    /// (through `#[path]`) is of the target's, whatever its place.
    fn is_apart_from(&self, path: &Path, importer: Option<&Importer>) -> bool {
        let declares_target = importer.is_some_and(|i| i.via.is_none() && i.declares);
        !self.private_names.is_empty()
            && !declares_target
            && manifest_root(path, self.lang.as_slice()) != self.build_package
    }
}

/// A file that calls names the target has, as those calls are judged.
struct Calling<'f> {
    path: &'f Path,
    parsed: &'f Parsed,
    /// What it imports of the target.
    importer: Option<&'f Importer>,
    /// What its own text gives a meaning, read when first asked for.
    names: OnceCell<Names<'f>>,
    /// A package of its language is a directory.
    is_by_directory: bool,
}

impl<'f> Calling<'f> {
    fn new(path: &'f Path, parsed: &'f Parsed, importer: Option<&'f Importer>) -> Self {
        let package = spec(parsed.lang()).imports.package.as_ref();
        let is_by_directory =
            package.is_some_and(|package| matches!(package.members, Members::Directory { .. }));
        Self {
            path,
            parsed,
            importer,
            names: OnceCell::new(),
            is_by_directory,
        }
    }

    fn names(&self) -> &Names<'f> {
        self.names.get_or_init(|| Names::new(self.parsed))
    }

    /// What its imports of the target bind.
    fn bindings(&self) -> &'f [Binding] {
        self.importer
            .map_or(&[], |importer| importer.bindings.as_slice())
    }

    /// Whether the call of `callee` is written through a package it imports
    /// that is not the target's, as `os.Open()` is: a package that is a
    /// directory passes on no function of another.
    fn is_elsewhere(&self, callee: Node) -> bool {
        if !self.is_by_directory {
            return false;
        }
        let names = self.names();
        let module = Binding::source(receiver(callee, self.parsed.text()).unwrap_or_default());
        let first = first_name(callee, self.parsed).unwrap_or(callee);
        !self.bindings().contains(&module) && names.binds(&module) && !names.is_own(first, false)
    }

    /// How the way the call `site` of `callee` is written ties it to `target`.
    fn link(
        &self,
        callee: Node,
        site: &CallerMatch,
        target: &Target<'_>,
        manifests: &Manifests,
    ) -> Link {
        let is_tied = self.binds(callee, site, &target.top_level)
            || self.on_import(target.path, callee, manifests)
            || self.leads_to(target.path, callee, manifests);
        if is_tied { Link::Imports } else { Link::ByName }
    }

    /// Whether an import of the target ties the call `site` of `callee`: it
    /// binds the first name the call is written with (the called name, in a
    /// bare call) or the module it is written through, or it binds every name
    /// of the target and the call is bare or written through one of its
    /// `top_level` names. None does where the file gives the first name a
    /// meaning of its own. Where a dot follows a value alone, as in Rust, a
    /// call is written through a module by `::`.
    fn binds(&self, callee: Node, site: &CallerMatch, top_level: &HashSet<&str>) -> bool {
        let Some(head) = site.head.as_deref() else {
            return false;
        };
        let text = self.parsed.text();
        let is_scoped = text[..callee.start_byte()].trim_end().ends_with("::");
        let dot_follows_value = spec(self.parsed.lang()).call_forms.dot_follows_value;
        let can_name_module = is_scoped || !dot_follows_value;
        let mut written = parts(receiver(callee, text).unwrap_or_default());
        written.push(text[callee.byte_range()].to_string());
        let first = first_name(callee, self.parsed).unwrap_or(callee);
        let at = first.byte_range();
        let is_bound = self.bindings().iter().any(|binding| {
            let matches = match binding {
                Binding::Source { name } => {
                    let module = parts(name);
                    can_name_module && !module.is_empty() && written.starts_with(&module)
                }
                Binding::Member { name, .. } => name == head,
                Binding::Glob => site.qualifier.is_none() || top_level.contains(head),
            };
            matches && self.names().is_binding_in_scope(&at, binding)
        });
        is_bound && !self.names().is_own(first, is_scoped)
    }

    /// Whether `callee` is a property called directly on an imported module
    /// value, such as `(await import("./l")).load()` or `require("./l").load()`.
    fn on_import(&self, target: &Path, callee: Node, manifests: &Manifests) -> bool {
        let Some(member) = callee.parent().filter(|p| {
            p.kind() == "member_expression" && p.child_by_field_name("property") == Some(callee)
        }) else {
            return false;
        };
        let Some(mut inner) = member.child_by_field_name("object") else {
            return false;
        };
        while inner.kind() == "parenthesized_expression" {
            let Some(child) = inner.named_child(0) else {
                return false;
            };
            inner = child;
        }
        if inner.kind() == "await_expression" {
            let Some(child) = inner.named_child(0) else {
                return false;
            };
            inner = child;
        }
        let at = inner.byte_range();
        let lang = self.parsed.lang();
        let target_or_via = self
            .importer
            .and_then(|importer| importer.via.as_deref())
            .unwrap_or(target);
        let matched = self
            .names()
            .imports()
            .iter()
            .filter(|stmt| stmt.at == at)
            .flat_map(|stmt| &stmt.names)
            .any(|reference| {
                reference
                    .resolve(self.path, lang, manifests)
                    .into_iter()
                    .any(|file| canonical::path(&file).is_ok_and(|file| file == target_or_via))
            });
        if !matched {
            return false;
        }
        let called = &self.parsed.text()[callee.byte_range()];
        self.importer.is_none_or(|i| i.via.is_none())
            || self.bindings().iter().any(|binding| match binding {
                Binding::Member { member, .. } => member == called,
                Binding::Source { .. } | Binding::Glob => true,
            })
    }

    /// Whether the call of `callee` says by a path from a word of the
    /// language's own, or from a library's name, that the file at `target`
    /// defines what it calls: Rust's `crate::classify::classify()`.
    fn leads_to(&self, target: &Path, callee: Node, manifests: &Manifests) -> bool {
        let (text, lang) = (self.parsed.text(), self.parsed.lang());
        let Some(start) = first_name(callee, self.parsed) else {
            return false;
        };
        let written = written_out(start, text, lang);
        let mut files = written
            .iter()
            .flat_map(|reference| reference.resolve(self.path, lang, manifests));
        files.any(|file| canonical::path(&file).is_ok_and(|file| file == target))
            && !self.names().gives(start)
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
    /// Takes in a call, or a use of a type, by what the file says it means.
    fn add(&mut self, call: Call, meaning: Meaning) {
        let calls = match meaning {
            Meaning::IfProgramWide => &mut self.if_program_wide,
            Meaning::UnlessNearer(_, place) => &mut self.unless_nearer[place].1,
            _ => &mut self.dependent.calls,
        };
        calls.push(call);
    }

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

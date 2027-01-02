//! The names a file takes from the files it uses: those its imports bind,
//! and those it reaches through what they bind.

use std::cell::OnceCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use tree_sitter::Node;

use super::bound::{Names, is_in};
use super::names::{Exports, Written, parts};
use super::read_code;
use crate::bloom::BloomFilterCache;
use crate::imports::{Taken, written_out};
use crate::lang::definitions::{Reader, Thing};
use crate::lang::detect_file_type_with_content;
use crate::lang::import_rules::{Binding, Import, Members, Reference, is_under};
use crate::lang::spec::{Bases, LangSpec};
use crate::lang::table::spec;
use crate::lang::treesitter::{FUNCTION_KINDS, has_child};
use crate::lines::{LineRange, lines_of};
use crate::manifests::Manifests;
use crate::parsed::Parsed;
use crate::search::bloom_walk::read_with_bloom_check;
use crate::search::scope::{
    definition_owner, is_word_char, names_in, object_set, owner_it_names, owner_name,
};
use crate::source::MAX_FILE_SIZE;
use crate::types::FileType;

/// The file whose names are looked up in the files it uses.
pub(crate) struct User<'t> {
    path: &'t Path,
    parsed: &'t Parsed,
    names: Names<'t>,
    /// What it writes outside its imports, by the first name of each path.
    words: OnceCell<HashMap<&'t str, Vec<Word<'t>>>>,
    own: OnceCell<Defined>,
}

/// What the imports of a file lead to.
pub(crate) struct Uses<'u> {
    /// What it takes of each unit of the project, in the order of the imports.
    pub(crate) local: Vec<Taken>,
    /// The imports that lead to nothing of the project.
    pub(crate) elsewhere: Vec<&'u Import>,
}

/// One place where a path of names starts.
pub(crate) struct Word<'t> {
    pub(crate) node: Node<'t>,
    /// The names of the path: `view`, `render`.
    pub(crate) path: Vec<&'t str>,
}

impl Uses<'_> {
    /// Adds what a reference takes to what is known of its unit.
    pub(crate) fn add(&mut self, taken: Taken) {
        match self.local.iter_mut().find(|known| known.unit == taken.unit) {
            Some(known) => {
                known.bindings.extend(taken.bindings);
                known.scopes.extend(taken.scopes);
                known.passes.extend(taken.passes);
            }
            None => self.local.push(taken),
        }
    }
}

/// The files that hold what an import takes, read when first asked for.
pub(crate) struct Files<'a> {
    paths: &'a [PathBuf],
    read: OnceCell<Vec<(&'a Path, Parsed)>>,
    defined: OnceCell<Defined>,
    /// The types of theirs that the user names.
    types: OnceCell<Vec<String>>,
}

impl<'a> Files<'a> {
    fn new(paths: &'a [PathBuf]) -> Self {
        Self {
            paths,
            read: OnceCell::new(),
            defined: OnceCell::new(),
            types: OnceCell::new(),
        }
    }

    /// Those of `paths` that hold one of `words`.
    pub(crate) fn holding(paths: &'a [PathBuf], words: &[&str], bloom: &BloomFilterCache) -> Self {
        let files = paths.iter().filter_map(|path| {
            let text = read_with_bloom_check(path, words, bloom, MAX_FILE_SIZE)?;
            let FileType::Code(lang) = detect_file_type_with_content(path, &text) else {
                return None;
            };
            Some((path.as_path(), Parsed::new(text, lang)?))
        });
        Self {
            read: OnceCell::from(files.collect::<Vec<_>>()),
            ..Self::new(paths)
        }
    }

    /// Leaves out the files read that `is_wanted` does not hold for.
    pub(crate) fn retain(&mut self, is_wanted: impl Fn(&Parsed) -> bool) {
        if let Some(read) = self.read.get_mut() {
            read.retain(|(_, parsed)| is_wanted(parsed));
        }
    }

    pub(crate) fn read(&self) -> &[(&'a Path, Parsed)] {
        self.read.get_or_init(|| {
            let files = self.paths.iter();
            files
                .filter_map(|file| Some((file.as_path(), read_code(file)?)))
                .collect()
        })
    }

    pub(crate) fn defined(&self) -> &Defined {
        let of_all = || Defined::of(self.read().iter().map(|(_, parsed)| parsed));
        self.defined.get_or_init(of_all)
    }
}

/// What `parsed`, the file at `path`, defines each of `names` as. A name that
/// nothing but a function of it holds has none.
pub(crate) fn things_named(
    names: &HashSet<String>,
    path: &Path,
    parsed: &Parsed,
) -> HashMap<String, Vec<Thing>> {
    let user = User::new(path, parsed);
    let things = |name: &String| {
        let places = user.own().places(name).iter();
        (name.clone(), places.map(|place| place.thing).collect())
    };
    names.iter().map(things).collect()
}

/// What some files define, but for what their functions hold.
#[derive(Default)]
pub(crate) struct Defined {
    names: HashMap<String, Vec<Place>>,
    modules: HashSet<String>,
    /// The functions they declare for another file to define, each with the
    /// modules that hold one of the name. `None` is no module.
    declared: HashMap<String, Vec<Option<String>>>,
}

/// Where a file defines a name.
#[derive(Clone)]
pub(crate) struct Place {
    /// Which of the files it is.
    pub(crate) file: usize,
    /// The lines of the definition.
    pub(crate) lines: LineRange,
    pub(crate) thing: Thing,
    /// The outline lists it, as it does no field that only holds data.
    pub(crate) is_outlined: bool,
    /// How it is reached there.
    pub(crate) held: Held,
    /// The type it is called on, where that is not the one it is a member
    /// of: `Path` of Kotlin's `fun Path.open()`.
    pub(crate) extends: Option<String>,
    /// The type it is a member of builds on another, whose member it can be
    /// too.
    pub(crate) has_base: bool,
}

/// What a name is reached through where it is defined, by the last name of
/// each.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Held {
    /// Nothing, but for the module that holds it.
    Alone(Option<String>),
    /// An object it is set on, which can be what the file exports:
    /// `res.send = function () {}`.
    Object(Option<String>),
    /// The type it is a member of. `None` for a type without a name.
    Type(Option<String>),
}

impl Held {
    /// The name it is reached through, if any.
    pub(crate) fn by(&self) -> Option<&str> {
        match self {
            Self::Alone(name) | Self::Object(name) | Self::Type(name) => name.as_deref(),
        }
    }
}

impl<'t> User<'t> {
    pub(crate) fn new(path: &'t Path, parsed: &'t Parsed) -> Self {
        Self {
            path,
            parsed,
            names: Names::new(parsed),
            words: OnceCell::new(),
            own: OnceCell::new(),
        }
    }

    pub(crate) fn names(&self) -> &Names<'t> {
        &self.names
    }

    /// What its imports lead to, reading project manifests through
    /// `manifests`.
    pub(crate) fn uses(&self, manifests: &Manifests) -> Uses<'_> {
        let mut uses = Uses {
            local: Vec::new(),
            elsewhere: Vec::new(),
        };
        for reference in self.names.references() {
            let taken = reference.takes(self.path, self.parsed.lang(), manifests);
            if taken.is_empty() {
                uses.elsewhere.extend(reference.import());
            }
            for taken in taken {
                uses.add(taken);
            }
        }
        uses
    }

    /// The paths in its code that lead to a file without an import: those
    /// that start with a word of the language's own, such as Rust's `crate`, or
    /// with the name of a library.
    pub(super) fn paths(&self) -> impl Iterator<Item = Reference> + use<'_, 't> {
        let words = self.words().values().flatten();
        let words = words.filter(|word| word.path.len() > 1 && !self.names.gives(word.node));
        words.filter_map(|word| written_out(word.node, self.parsed.text(), self.parsed.lang()))
    }

    fn words(&self) -> &HashMap<&'t str, Vec<Word<'t>>> {
        let read = || words(self.parsed, &self.names);
        self.words.get_or_init(read)
    }

    /// The names it takes from `taken.files`.
    pub(super) fn takes(&self, taken: &Taken) -> BTreeSet<String> {
        let files = Files::new(&taken.files);
        let mut names = BTreeSet::new();
        let words = self.words().values().flatten();
        let words: Vec<&Word> = words.filter(|word| !self.is_own(word)).collect();
        for binding in taken.bindings.iter().chain(&taken.passes) {
            match binding {
                // Only the file that imports it has a name for a default.
                Binding::Member { name, member } if member == "default" => {
                    names.insert(name.clone());
                }
                Binding::Member { member, .. } => {
                    names.insert(member.clone());
                }
                Binding::Glob if spec(self.parsed.lang()).imports.names_type.is_some() => {
                    names.extend(self.types_of(&files).iter().cloned());
                }
                Binding::Source { .. } | Binding::Glob => {}
            }
        }
        for (binding, scope) in taken.bindings.iter().zip(&taken.scopes) {
            for word in &words {
                if scope
                    .as_ref()
                    .is_some_and(|range| !is_in(&word.node.byte_range(), range))
                {
                    continue;
                }
                let led = self.led(word, binding, &files).unwrap_or_default();
                names.extend(word.path[led].iter().map(ToString::to_string));
            }
        }
        names
    }

    /// Whether the file itself gives the first name of `word` its meaning there.
    fn is_own(&self, word: &Word<'t>) -> bool {
        let is_scoped = self.parsed.text()[word.node.end_byte()..].starts_with("::");
        self.names.is_own(word.node, is_scoped)
    }

    pub(crate) fn own(&self) -> &Defined {
        self.own.get_or_init(|| Defined::of([self.parsed]))
    }

    /// Which names of the path at `word` are of `files`, by a `binding` of an
    /// import of them, but for the name of a `Binding::Member`, which is one.
    /// `None` when the binding does not lead the path there.
    fn led(&self, word: &Word<'t>, binding: &Binding, files: &Files) -> Option<Range<usize>> {
        let path = word.path.as_slice();
        // The path goes on up to the first name that is another file's.
        let on = |from: usize| {
            let known = path[from..].iter();
            from..from + known.take_while(|name| files.defined().has(name)).count()
        };
        match binding {
            Binding::Member { name, .. } => (path[0] == name).then(|| on(1)),
            Binding::Source { name } => {
                let module = names_in(name);
                let length = module.clone().count();
                if length == 0 || !module.eq(path.iter().copied().take(length)) {
                    None
                } else if path.len() > length {
                    Some(length..on(length + 1).end)
                } else {
                    // The module is used by itself, as what
                    // `module.exports = View` makes of it.
                    let is_own_name = files.defined().has_alone(path[length - 1]);
                    is_own_name.then(|| length - 1..length)
                }
            }
            Binding::Glob => {
                let names_type = spec(self.parsed.lang()).imports.names_type;
                let start = names_type.map_or_else(
                    || self.start_in_included(path, files.defined()),
                    |names_type| self.start_in_loaded(word, files, names_type),
                );
                start.map(on)
            }
        }
    }

    /// The definitions in `files` that the path at `word` leads to by a
    /// `binding` of an import of them. `None` when the binding does not lead
    /// the path there; empty when the files do not define what it names.
    pub(crate) fn reached<'f>(
        &self,
        word: &Word<'t>,
        binding: &Binding,
        files: &'f Files,
    ) -> Option<Vec<&'f Place>> {
        let led = self.led(word, binding, files)?;
        let mut path = word.path.clone();
        let last = path.len() - 1;
        // The first name of `files`, and whether a type stands before it.
        let (first, in_type) = match binding {
            Binding::Member { name, member } => {
                path[0] = if member == "default" { name } else { member };
                (0, false)
            }
            Binding::Source { .. } => (led.start, false),
            Binding::Glob => {
                let loads = spec(self.parsed.lang()).imports.names_type.is_some();
                (led.start, loads && led.start > 0)
            }
        };
        if led.end <= last {
            return Some(Vec::new());
        }
        let holder = (last > first || in_type).then(|| path[last - 1]);
        let places = files.defined().places(path[last]).iter();
        Some(places.filter(|place| place.is_held_by(holder)).collect())
    }

    /// Where the names of `path` start to be of files that define `defined`,
    /// and whose names all stand in this one as its own do.
    fn start_in_included(&self, path: &[&str], defined: &Defined) -> Option<usize> {
        let is_module = |name: &&&str| defined.modules.contains(**name);
        let modules = path.iter().take_while(is_module).count();
        let first = path.get(modules)?;
        let is_taken = path[..modules].last().map_or_else(
            || {
                let is_theirs = defined.has_alone(first) || defined.declared.contains_key(*first);
                is_theirs && !self.own().names(first)
            },
            |module| {
                let mut places = defined.places(first).iter();
                let mut declared = defined.declared.get(*first).into_iter().flatten();
                places.any(|place| matches!(&place.held, Held::Alone(Some(of)) if of == module))
                    || declared.any(|of| of.as_deref() == Some(module))
            },
        );
        is_taken.then_some(modules)
    }

    /// Where the names of the path at `word` start to be of `files`, which
    /// this one loads by their paths, in a language that tells the name of a
    /// type from that of a function.
    fn start_in_loaded(
        &self,
        word: &Word<'t>,
        files: &Files,
        names_type: fn(Node, &str) -> bool,
    ) -> Option<usize> {
        let text = self.parsed.text();
        let head = word.path[0];
        let is_function = files.defined().has(head) && !self.own().has(head);
        if is_function
            && !names_type(word.node, text)
            && spec(self.parsed.lang()).is_call(&word.node, text)
        {
            return Some(0);
        }
        let types = self.types_of(files);
        let is_type = |name: &&str| {
            let mut types = types.iter();
            types.any(|of| of.rsplit(|c| !is_word_char(c)).next() == Some(name))
        };
        word.path.iter().rposition(is_type).map(|at| at + 1)
    }

    /// The types of `files` it names, by its language's rule for what a name
    /// means.
    fn types_of<'f>(&self, files: &'f Files) -> &'f [String] {
        files.types.get_or_init(|| {
            let readings = files.read().iter().filter_map(|(file, parsed)| {
                Exports::of(file, parsed)?.read(self.path, self.parsed, &[], &[Binding::Glob])
            });
            let uses = readings.flat_map(|reading| reading.uses);
            uses.map(|(call, _)| call.name).collect()
        })
    }

    /// The other files its package is built from, where a package is a
    /// directory, so that it needs no import of them.
    pub(crate) fn beside(&self) -> Vec<PathBuf> {
        let package = spec(self.parsed.lang()).imports.package.as_ref();
        let Some(Members::Directory { built }) = package.map(|package| &package.members) else {
            return Vec::new();
        };
        let files = self
            .path
            .parent()
            .and_then(|dir| std::fs::read_dir(dir).ok());
        let files = files.into_iter().flatten().filter_map(Result::ok);
        let files = files.filter(|file| built(&file.file_name()) && file.path() != self.path);
        let mut files: Vec<PathBuf> = files.map(|file| file.path()).collect();
        files.sort_unstable();
        files
    }

    /// Whether `parsed`, a file beside it, says it is of the same package.
    pub(crate) fn is_beside(&self, parsed: &Parsed) -> bool {
        let package = spec(self.parsed.lang()).imports.package.as_ref();
        package.is_some_and(|package| {
            let of = |parsed: &Parsed| (package.around)(parsed.root(), parsed.text());
            of(parsed) == of(self.parsed)
        })
    }

    /// The names it uses of each other file of its package. A name its
    /// imports bind stands for what they name.
    pub(super) fn takes_from_package(&self) -> Vec<(PathBuf, BTreeSet<String>)> {
        let Some(names_type) = spec(self.parsed.lang()).imports.names_type else {
            return Vec::new();
        };
        // `go-json` can bind `json`: which name it does is in no file here.
        let bound: HashSet<String> = self
            .names
            .references()
            .filter_map(Reference::import)
            .flat_map(|import| &import.bindings)
            .filter_map(|binding| match binding {
                Binding::Source { name } => Some(parts(name)),
                _ => None,
            })
            .flatten()
            .collect();
        let is_used = |name: &&String| {
            let words = self.words().get(name.as_str()).into_iter().flatten();
            let mut words = words.filter(|_| !bound.contains(*name));
            words.any(|word| names_type(word.node, self.parsed.text()))
        };
        let beside = self.beside().into_iter().filter_map(|file| {
            let parsed = read_code(&file).filter(|parsed| self.is_beside(parsed))?;
            let defined = Defined::of([&parsed]);
            let names = defined.names.keys().filter(|name| defined.has_alone(name));
            let names = names.filter(is_used).cloned().collect();
            Some((file, names))
        });
        beside.collect()
    }
}

/// Where the definition stands that the path at `word` leads to by a
/// `binding` of an import of `files` which only pass the name on, as a
/// package's `__init__.py` or an `index.ts` does: the file, and the first
/// line there.
pub(crate) fn passed_on(
    word: &Word,
    binding: &Binding,
    files: &[PathBuf],
    manifests: &Manifests,
) -> Option<(PathBuf, u32)> {
    let path = word.path.iter().map(ToString::to_string).collect();
    let path = beyond(binding, path).filter(|_| !matches!(binding, Binding::Glob))?;
    let mut open: Vec<(PathBuf, Vec<String>)> = files
        .iter()
        .map(|file| (file.clone(), path.clone()))
        .collect();
    let mut seen = HashSet::new();
    while let Some((file, path)) = open.pop() {
        if seen.len() == MAX_PASSING_FILES || !seen.insert(file.clone()) {
            continue;
        }
        let is_small = std::fs::metadata(&file).is_ok_and(|data| data.len() <= MAX_FILE_SIZE);
        let Some(parsed) = is_small.then(|| read_code(&file)).flatten() else {
            continue;
        };
        let user = User::new(&file, &parsed);
        let (name, around) = path.split_last()?;
        let holder = around.last().map(String::as_str);
        let mut places = user.own().places(name).iter();
        if let Some(place) = places.find(|place| place.is_held_by(holder)) {
            return Some((file.clone(), place.lines.first()));
        }
        let reexports = spec(parsed.lang()).imports.reexports.as_ref();
        let exported = reexports.map(|rules| (rules.exported)(parsed.root(), parsed.text()));
        let mut exported = exported.iter().flatten();
        let within = exported.find_map(|export| beyond(export, path.clone()));
        let within = within.unwrap_or_else(|| path.clone());
        for taken in user.uses(manifests).local {
            let on = |bindings: &[Binding], path: &[String]| {
                let mut bindings = bindings.iter();
                bindings.find_map(|binding| beyond(binding, path.to_vec()))
            };
            let further = on(&taken.passes, &path).or_else(|| on(&taken.bindings, &within));
            if let Some(path) = further {
                open.extend(taken.files.into_iter().map(|file| (file, path.clone())));
            }
        }
    }
    None
}

/// How many files [`passed_on`] reads for one name, as each can export
/// all of many others.
const MAX_PASSING_FILES: usize = 32;

/// What is left of `path`, as the file that `binding` binds spells it. `None`
/// where the binding does not lead there.
fn beyond(binding: &Binding, mut path: Vec<String>) -> Option<Vec<String>> {
    match binding {
        Binding::Member { name, member } => {
            (path[0] == *name).then(|| path[0].clone_from(member))?;
        }
        Binding::Source { name } => {
            let module = parts(name);
            if path.len() <= module.len() || !path.starts_with(&module) {
                return None;
            }
            path.drain(..module.len());
        }
        Binding::Glob => {}
    }
    Some(path)
}

impl Place {
    /// Whether it is what a path gives by its name after `holder`, or alone.
    pub(crate) fn is_held_by(&self, holder: Option<&str>) -> bool {
        if holder.is_none() {
            return !matches!(self.held, Held::Type(_));
        }
        self.held.by() == holder
    }
}

/// What is around a node.
#[derive(Clone, Default)]
struct Around {
    /// The nearest type or module, as [`owner_name`] has it.
    owner: Option<Rc<str>>,
    /// The nearest module.
    module: Option<Rc<str>>,
    in_type: bool,
    /// Whether the nearest type has a base.
    in_derived: bool,
}

impl Defined {
    /// The names `files` define, but for what their functions hold.
    pub(super) fn of<'p>(files: impl IntoIterator<Item = &'p Parsed>) -> Self {
        let mut defined = Self::default();
        for (file, parsed) in files.into_iter().enumerate() {
            let (lang, lines) = (parsed.lang(), parsed.lines());
            let LangSpec {
                defines,
                call_forms,
                imports,
                ..
            } = spec(lang);
            let mut nodes = vec![(parsed.root(), Around::default())];
            while let Some((node, around)) = nodes.pop() {
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    let mut within = around.clone();
                    match defines.read(child, &lines, Reader::Search) {
                        Some(definition) if definition.thing() == Thing::Module => {
                            defined.modules.extend(parts(definition.name()));
                            within.module = Some(definition.name().into());
                        }
                        definition => {
                            if let Some(definition) = definition {
                                // As `definition_owner` has it, which climbs.
                                let owner = owner_it_names(child, &lines)
                                    .map(Rc::from)
                                    .or_else(|| around.owner.clone());
                                let is_member = around.in_type
                                    || definition.thing() == Thing::Field
                                    || owner != around.module;
                                let last = owner.and_then(|name| parts(&name).pop());
                                let thing = definition.thing();
                                let is_outlined = definition.outlined().is_some();
                                let held = if child.kind() == "assignment_expression" {
                                    Held::Object(object_set(child, &lines))
                                } else if is_member {
                                    Held::Type(last)
                                } else {
                                    Held::Alone(last)
                                };
                                let extends = call_forms
                                    .extended_type
                                    .and_then(|read| read(child, parsed.text()))
                                    .and_then(|name| parts(name).pop());
                                let place = Place {
                                    file,
                                    lines: lines_of(child),
                                    thing,
                                    is_outlined,
                                    held,
                                    extends,
                                    has_base: around.in_derived,
                                };
                                for name in definition.names() {
                                    let places = defined.names.entry(name.text.clone());
                                    places.or_default().push(place.clone());
                                }
                            }
                            // One without a name, as C's can be, has fields.
                            let is_type = defines.is_type(child, &lines);
                            within.in_type |= is_type;
                            if is_type {
                                within.in_derived = match call_forms.bases {
                                    Bases::Typed(kinds) => {
                                        kinds.iter().any(|kind| has_child(child, kind))
                                    }
                                    Bases::Untyped(_) => false,
                                };
                            }
                        }
                    }
                    if !FUNCTION_KINDS.contains(&child.kind()) {
                        if let Some(owner) = owner_name(child, &lines, lang) {
                            within.owner = Some(owner.into());
                        }
                        nodes.push((child, within));
                    }
                }
            }
            let prototypes = imports.prototypes.map(|read| read(parsed.root()));
            for name in prototypes.into_iter().flatten() {
                let module = definition_owner(name, &lines, lang);
                let module = module.and_then(|module| parts(&module).pop());
                let name = parsed.text()[name.byte_range()].to_owned();
                defined.declared.entry(name).or_default().push(module);
            }
        }
        defined
    }

    /// The definitions of `name`, in no order.
    pub(crate) fn places(&self, name: &str) -> &[Place] {
        self.names.get(name).map_or(&[], Vec::as_slice)
    }

    /// Whether something of the files is reached through `name`.
    pub(crate) fn holds(&self, name: &str) -> bool {
        let mut places = self.names.values().flatten();
        places.any(|place| place.held.by() == Some(name))
    }

    /// What the function around the 1-based `line` is reached through.
    pub(crate) fn holder_around(&self, line: u32) -> Option<&str> {
        let places = self.names.values().flatten();
        let around = places.filter(|place| place.lines.holds(line));
        let nearest = around.max_by_key(|place| place.lines.first());
        nearest.and_then(|place| place.held.by())
    }

    /// Whether the files define `name` outside any type.
    fn has_alone(&self, name: &str) -> bool {
        let mut places = self.places(name).iter();
        places.any(|place| !matches!(place.held, Held::Type(_)))
    }

    /// Whether `name` stands by itself for something of the files.
    pub(crate) fn names(&self, name: &str) -> bool {
        self.has_alone(name) || self.is_module(name)
    }

    /// Whether `name` is a module that the files hold.
    pub(crate) fn is_module(&self, name: &str) -> bool {
        self.modules.contains(name)
    }

    /// Whether the files define or declare `name`, in a type or outside any.
    pub(super) fn has(&self, name: &str) -> bool {
        self.names.contains_key(name) || self.declared.contains_key(name)
    }
}

/// Where each path of names starts that `parsed` writes outside its imports,
/// but for the variables its functions declare.
fn words<'t>(parsed: &'t Parsed, names: &Names) -> HashMap<&'t str, Vec<Word<'t>>> {
    let text = parsed.text();
    let mut found = Vec::new();
    let mut variables = HashSet::new();
    let mut nodes = vec![(parsed.root(), None, None)];
    while let Some((node, parent, function)) = nodes.pop() {
        let is_function = FUNCTION_KINDS.contains(&node.kind());
        let function = function.or_else(|| is_function.then(|| node.id()));
        let mut cursor = node.walk();
        let children = node.named_children(&mut cursor);
        nodes.extend(children.map(|child| (child, Some(node), function)));
        if names.is_of_an_import(&node.byte_range()) || !is_name(node) {
            continue;
        }
        let name = &text[node.byte_range()];
        if parent.is_some_and(|parent| is_under(parent, "declarator", node)) {
            variables.insert((name, function));
        } else if let Some(path) = path_from(node, text) {
            found.push((name, function, Word { node, path }));
        }
    }
    let mut words: HashMap<&str, Vec<Word>> = HashMap::new();
    for (name, function, word) in found {
        let is_variable = function.is_some() && variables.contains(&(name, function));
        // A variable has no `::` after it, and the module of its name has.
        if !is_variable || text[word.node.end_byte()..].starts_with("::") {
            words.entry(name).or_default().push(word);
        }
    }
    words
}

/// The names of the path that starts at `node`. `None` where `node` is further
/// along a path, or a member of an expression.
fn path_from<'t>(node: Node, text: &'t str) -> Option<Vec<&'t str>> {
    let written = Written::read(text, &node.byte_range(), Some("::"))?;
    let is_member = written.from_root && {
        let before = text[..node.start_byte()].trim_end().trim_end_matches("::");
        before.ends_with(['>', ')', ']'])
    };
    if is_member || !written.before.is_empty() {
        return None;
    }
    let mut path = vec![&text[node.byte_range()]];
    if !is_value(node, text) {
        path.extend(written.after);
    }
    Some(path)
}

/// Whether `node` is a word that can name something defined elsewhere: no
/// field, label or name of an argument.
pub(crate) fn is_name(node: Node) -> bool {
    let is_name = match node.kind() {
        "field_identifier"
        | "private_property_identifier"
        | "property_identifier"
        | "shorthand_property_identifier_pattern"
        | "statement_identifier" => false,
        "constant" | "crate" | "name" | "self" | "super" | "variable_name" => true,
        // Any other word of a shell command is what it is given.
        "word" => node
            .parent()
            .is_some_and(|parent| parent.kind() == "command_name"),
        kind => kind.ends_with("identifier") && node.child_count() == 0,
    };
    let names_a_part = |parent: Node| {
        let has_parts = matches!(
            parent.kind(),
            "argument"
                | "keyword_argument"
                | "member_access_expression"
                | "member_call_expression"
                | "nullsafe_member_access_expression"
                | "nullsafe_member_call_expression"
        );
        has_parts && is_under(parent, "name", node)
    };
    is_name && !node.parent().is_some_and(names_a_part)
}

/// Whether `node` is a value in a language that parts the names of a module
/// or a type by `::`. What its members are, only its type says.
fn is_value(node: Node, text: &str) -> bool {
    let holder = node.parent().map(|parent| parent.kind());
    matches!(holder, Some("field_expression" | "token_tree"))
        && text[node.end_byte()..].trim_start().starts_with('.')
}

#[cfg(test)]
mod tests {
    use crate::search::deps::tests::{units_used_by, write};

    /// The names `target` takes from each unit it uses, in a tree of `files`:
    /// `shop.py: Till till`.
    fn takes(target: &str, files: &[(&str, &str)]) -> Vec<String> {
        let tmp = tempfile::tempdir().unwrap();
        for (rel, content) in files {
            write(tmp.path(), rel, content);
        }
        let units = units_used_by(tmp.path(), target).into_iter();
        let rows = units.map(|(unit, names)| format!("{unit}: {}", names.join(" ")));
        rows.map(|row| row.trim_end().to_owned()).collect()
    }

    /// `other.rs` defines names the target writes for something else: the
    /// macro `format!`, a method of a value and `Vec::new`.
    #[test]
    fn rust_names_are_those_a_path_leads_to() {
        let files = [
            (
                "src/main.rs",
                "mod other;\nmod shop;\nmod tax;\nuse shop::Till;\nuse tax::rate as vat;\n\nfn main() {\n    let other = Till::open(vat());\n    let all: Vec<String> = Vec::new();\n    println!(\"{}\", format!(\"{}\", other.ring()));\n    shop::close(other);\n    crate::tax::file(all);\n}\n",
            ),
            (
                "src/other.rs",
                "pub fn format() {}\npub fn ring() {}\npub fn new() {}\npub fn close() {}\n",
            ),
            (
                "src/shop.rs",
                "pub struct Till;\nimpl Till {\n    pub fn open(n: u32) -> Till { Till }\n    pub fn ring(&self) -> u32 { 1 }\n}\npub fn close(till: Till) {}\n",
            ),
            (
                "src/tax.rs",
                "pub fn rate() -> u32 { 2 }\npub fn file(all: Vec<String>) {}\n",
            ),
        ];
        assert_eq!(
            takes("src/main.rs", &files),
            [
                "src/other.rs:",
                "src/shop.rs: Till close open",
                "src/tax.rs: file rate"
            ]
        );
    }

    /// One module by all the paths that lead to it: a grouped import, an item
    /// of an item, a wildcard, and the parent's modules by `super`.
    #[test]
    fn a_rust_module_is_reached_by_every_path_to_it() {
        let files = [
            ("src/lib.rs", "mod kind;\nmod shop;\nmod user;\n"),
            (
                "src/user.rs",
                "use crate::kind::{self, Kind::Cash, *};\nuse super::shop::Till;\n\nfn go(till: Till) -> Kind {\n    super::shop::open();\n    kind::count();\n    walk(Cash)\n}\n",
            ),
            (
                "src/kind.rs",
                "pub enum Kind { Cash }\npub fn count() {}\npub fn walk(k: Kind) -> Kind { k }\npub fn unused() {}\n",
            ),
            ("src/shop.rs", "pub struct Till;\npub fn open() {}\n"),
        ];
        assert_eq!(
            takes("src/user.rs", &files),
            [
                "src/kind.rs: Cash Kind count walk",
                "src/shop.rs: Till open"
            ]
        );
    }

    /// The names a statement passes on are taken as those one binds.
    #[test]
    fn a_re_export_takes_the_names_it_passes_on() {
        let files = [
            ("a.ts", "export function open_it() {}\nexport default 1;\n"),
            ("b.ts", "export const rate = 1;\n"),
            ("c.ts", "export const own = 1;\n"),
            (
                "main.ts",
                "export { open_it as ring, default as one } from \"./a\";\nexport * from \"./b\";\nexport * as c from \"./c\";\n",
            ),
        ];
        assert_eq!(
            takes("main.ts", &files),
            ["a.ts: one open_it", "b.ts:", "c.ts:"]
        );
    }

    /// What a parameter of the module's name holds, no file says.
    #[test]
    fn a_name_the_file_binds_again_leads_to_no_file() {
        let files = [
            ("shop.py", "def ring():\n    pass\ndef close():\n    pass\n"),
            (
                "app.py",
                "import shop\n\ndef a(shop):\n    shop.ring()\n\ndef b():\n    shop.close()\n",
            ),
        ];
        assert_eq!(takes("app.py", &files), ["shop.py: close"]);
    }

    #[test]
    fn python_names_are_those_the_import_binds_or_leads_to() {
        let files = [
            (
                "main.py",
                "import view\nimport lib.net\nfrom shop import Till as Drawer\nfrom lib import tax\nfrom stock import *\n\ndef main(view_name):\n    drawer = Drawer.open(size=1)\n    drawer.render()\n    view.render(count(), name=view_name)\n    lib.net.send(tax.RATE)\n    size = weigh\n",
            ),
            (
                "view.py",
                "def render(what, name): pass\ndef open(): pass\ndef size(): pass\n",
            ),
            (
                "shop.py",
                "class Till:\n    @staticmethod\n    def open(size): pass\n    def render(self): pass\ndef count(): pass\n",
            ),
            (
                "stock.py",
                "def count(): pass\ndef weigh(): pass\ndef name(): pass\ndef unused(): pass\n",
            ),
            ("lib/__init__.py", "def send(): pass\n"),
            ("lib/net.py", "def send(what): pass\n"),
            ("lib/tax.py", "RATE = 2\n"),
        ];
        assert_eq!(
            takes("main.py", &files),
            [
                "lib/net.py: send",
                "lib/tax.py: RATE",
                "shop.py: Till open",
                "stock.py: count weigh",
                "view.py: render",
            ]
        );
    }

    /// A TypeScript name can be a type, a value, or a component's tag.
    #[test]
    fn typescript_names_are_those_the_import_binds_or_leads_to() {
        let shop = (
            "shop.ts",
            "export class Till {\n  static open() {}\n  ring() {}\n}\nexport default function sell() {}\nexport interface Coin {}\n",
        );
        let view = (
            "view.ts",
            "export function render() {}\nexport function ring() {}\nexport function Row() {}\nexport function map() {}\n",
        );
        let files = [
            (
                "main.ts",
                "import sale, { Till as Drawer, type Coin } from \"./shop\";\nimport * as view from \"./view\";\n\nconst coins: Coin[] = [];\nconst drawer = Drawer.open();\ndrawer.ring(coins.map(sale));\nview.render(drawer);\n",
            ),
            (
                "main.tsx",
                "import { Till } from \"./shop\";\nimport { Row } from \"./view\";\n\nexport const App = () => <Row till={Till.open()} map={1} />;\n",
            ),
            shop,
            view,
        ];
        assert_eq!(
            takes("main.ts", &files),
            ["shop.ts: Coin Till open sale", "view.ts: render"]
        );
        assert_eq!(
            takes("main.tsx", &files),
            ["shop.ts: Till open", "view.ts: Row"]
        );
    }

    /// A `require` gives a module whole or by some of its names,
    /// and a class as the module itself.
    #[test]
    fn javascript_names_are_those_the_import_binds_or_leads_to() {
        let files = [
            (
                "main.js",
                "const view = require(\"./view\");\nconst { till: drawer } = require(\"./shop\");\nconst Page = require(\"./page\");\nimport { close } from \"./door.mjs\";\n\nview.render(drawer(), [1].map(String));\nnew Page().open();\nclose();\n",
            ),
            (
                "view.js",
                "exports.render = function render() {};\nexports.open = function open() {};\n",
            ),
            (
                "shop.js",
                "function till() {}\nfunction map() {}\nfunction close() {}\nmodule.exports = { till, map, close };\n",
            ),
            (
                "page.js",
                "class Page {\n  open() {}\n}\nmodule.exports = Page;\n",
            ),
            ("door.mjs", "export function close() {}\n"),
        ];
        assert_eq!(
            takes("main.js", &files),
            [
                "door.mjs: close",
                "page.js: Page",
                "shop.js: till",
                "view.js: render"
            ]
        );
    }

    /// The names of a package stay beside it, and a file beside the target
    /// lists what the target names of it: no method of a value, no variable
    /// of its name and no package an import binds to it.
    #[test]
    fn go_names_are_those_of_the_package_and_of_the_files_beside() {
        let files = [
            ("go.mod", "module example.com/shop\n\ngo 1.22\n"),
            (
                "main.go",
                "package main\n\nimport (\n\t\"os\"\n\n\t\"example.com/shop/store\"\n\t\"github.com/fast/go-json\"\n)\n\nfunc main() {\n\tfile, _ := os.Open(\"a\")\n\tvar till store.Till = store.New(parse(file))\n\ttill.Ring()\n\tjson.Marshal(Flags{})\n}\n",
            ),
            (
                "flags.go",
                "package main\n\ntype Flags struct{}\n\nfunc parse(n any) int { return 1 }\nfunc till() {}\nfunc file() {}\nfunc New() {}\n",
            ),
            (
                "other.go",
                "package main\n\nvar json = 1\n\nfunc Open() {}\nfunc Ring() {}\n",
            ),
            ("main_other.go", "package other\n\nfunc parse() {}\n"),
            (
                "store/till.go",
                "package store\n\ntype Till struct{}\n\nfunc (t Till) Ring() {}\n",
            ),
            (
                "store/new.go",
                "package store\n\nfunc New(n int) Till { return Till{} }\n",
            ),
        ];
        assert_eq!(
            takes("main.go", &files),
            ["flags.go: Flags parse", "store/: New Till"]
        );
    }

    /// An include gives every name, and a variable of the target hides the
    /// one it has the name of.
    #[test]
    fn c_names_are_those_the_included_file_defines() {
        let files = [
            (
                "main.c",
                "#include \"shop.h\"\n#include \"tax.h\"\n\nstatic int own(void) { return 1; }\n\nint main(void) {\n    till_t *till = 0;\n    int rate = MAX + own();\n    till->count = add(rate, 1);\n    return rate;\n}\n",
            ),
            (
                "shop.h",
                "#define MAX 3\ntypedef struct { int count; } till_t;\nstatic inline int add(int a, int b) { return a + b; }\nstatic inline int count(void) { return 0; }\n",
            ),
            (
                "tax.h",
                "static inline int rate(void) { return 2; }\nstatic inline int own(void) { return 0; }\nstatic inline int main_loop(void) { return 0; }\n",
            ),
        ];
        assert_eq!(
            takes("main.c", &files),
            ["shop.h: MAX add till_t", "tax.h:"]
        );
    }

    /// A name a namespace holds is reached through it: `string` of `tax.hpp`,
    /// which adds to `std`, is not `std::string`, and `rate` is not what
    /// `Limits<int>` holds. A method is its value's, also where its type has no name.
    #[test]
    fn cpp_names_are_those_the_included_file_defines() {
        let files = [
            (
                "main.cpp",
                "#include \"shop.hpp\"\n#include \"tax.hpp\"\n\nnamespace detail { void own(); }\n\nint main() {\n    shop::Till till;\n    till.ring(std::string(\"a\"));\n    return shop::detail::size() + Limits<int>::rate + shop::Till::open() + total();\n}\n",
            ),
            (
                "shop.hpp",
                "namespace shop {\nclass Till {\npublic:\n    static int open() { return 1; }\n    void ring(int n) {}\n};\nnamespace detail {\ninline int size() { return 1; }\n}\n}\ntypedef struct { int total() { return 1; } } Sum;\n",
            ),
            (
                "tax.hpp",
                "inline int rate() { return 2; }\ninline void ring() {}\ninline void string() {}\nnamespace std { struct tax_hash {}; }\n",
            ),
        ];
        assert_eq!(
            takes("main.cpp", &files),
            ["shop.hpp: Till open size", "tax.hpp:"]
        );
    }

    /// A header can hold a function's prototype alone. A file that defines the
    /// function itself takes none.
    #[test]
    fn c_names_are_also_those_the_included_file_declares() {
        let files = [
            (
                "main.c",
                "#include \"shop.h\"\n\nint own(void) { return ring(1); }\n\nint main(void) {\n    return own() + *find(\"a\") + later();\n}\n",
            ),
            (
                "main.cpp",
                "#include \"shop.hpp\"\n\nint main() { return shop::ring(1) + tax::rate() + shop::rate(); }\n",
            ),
            (
                "shop.h",
                "#ifdef __cplusplus\nextern \"C\" {\n#endif\nint ring(int n), *find(const char *name);\nint own(void);\nextern int later;\n#ifdef __cplusplus\n}\n#endif\n",
            ),
            (
                "shop.hpp",
                "namespace shop { int ring(int n); }\nnamespace tax { int rate(); }\n",
            ),
        ];
        assert_eq!(takes("main.c", &files), ["shop.h: find ring"]);
        assert_eq!(takes("main.cpp", &files), ["shop.hpp: rate ring"]);
    }

    #[test]
    fn bash_names_are_the_functions_run_and_the_variables_read() {
        let files = [
            (
                "main.sh",
                ". ./lib.sh\n. ./log.sh\n\nstart() { echo \"$1\"; }\n\nstart \"$(build all)\"\necho warn \"$RATE\"\n",
            ),
            (
                "lib.sh",
                "build() { :; }\nstart() { :; }\nunused() { :; }\n",
            ),
            ("log.sh", "warn() { :; }\nRATE=2\n"),
        ];
        assert_eq!(takes("main.sh", &files), ["lib.sh: build", "log.sh: RATE"]);
    }

    /// `each`, which the target defines, and `ring`, a method of a value, are
    /// no names of `helper.rb`.
    #[test]
    fn ruby_names_are_the_types_and_the_bare_calls() {
        let files = [
            (
                "main.rb",
                "require_relative \"shop\"\nrequire_relative \"helper\"\n\nclass Main < Shop::Till\n  def each; end\n\n  def run\n    each { |x| x.ring }\n    announce Shop::Till.open(1)\n    Shop.close\n  end\nend\n",
            ),
            (
                "shop.rb",
                "module Shop\n  def self.close; end\n\n  class Till\n    def self.open(n); end\n    def ring; end\n  end\nend\n",
            ),
            (
                "helper.rb",
                "def announce(what); end\ndef each; end\ndef ring; end\ndef open(n); end\n",
            ),
        ];
        assert_eq!(
            takes("main.rb", &files),
            ["helper.rb: announce", "shop.rb: Shop Till close open"]
        );
    }

    #[test]
    fn php_names_are_the_types_and_the_functions_called() {
        let files = [
            (
                "main.php",
                "<?php\nrequire __DIR__ . '/shop.php';\nrequire __DIR__ . '/helper.php';\n\n$till = Till::open(1);\n$till->ring();\nannounce(ring: new Coin());\n",
            ),
            (
                "shop.php",
                "<?php\nclass Till {\n    static function open($n) {}\n    function ring() {}\n}\nclass Coin {}\n",
            ),
            (
                "helper.php",
                "<?php\nfunction announce($what) {}\nfunction ring() {}\nfunction open($n) {}\n",
            ),
        ];
        assert_eq!(
            takes("main.php", &files),
            ["helper.php: announce", "shop.php: Coin Till open"]
        );
    }

    /// A file of the same package is used without an import. Swift's files do
    /// not say which module they are in, so none of its is listed.
    #[test]
    fn a_language_whose_files_name_no_module_lists_no_file() {
        let files = [
            (
                "a/Main.java",
                "package a;\nclass Main { Till t = new Till(); }\n",
            ),
            ("a/Till.java", "package a;\nclass Till {}\n"),
            ("a/Main.scala", "package b\nobject Main { new Till }\n"),
            ("a/Till.scala", "package b\nclass Till\n"),
            ("a/Main.swift", "import Shop\nlet till = Till()\n"),
            ("a/Till.swift", "class Till {}\n"),
        ];
        assert_eq!(takes("a/Main.java", &files), ["a/Till.java: Till"]);
        assert_eq!(takes("a/Main.scala", &files), ["a/Till.scala: Till"]);
        assert_eq!(takes("a/Main.swift", &files), Vec::<String>::new());
    }
}

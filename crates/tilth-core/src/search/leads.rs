//! The call sites of a name, each with where the imports of its file lead it.
//!
//! A call site is found by the name it calls. Where the file imports the name
//! the call is written through (`errors` in `errors.New()`), the import says
//! whose `New` it is, and that can rule out every definition looked for.

use std::cell::{OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use dashmap::DashMap;
use tree_sitter::Node;

use super::callees::Call;
use super::callers::{
    CallerMatch, CallerWalk, FileCalls, Tally, call_sites_at, owners_in_file, walk_until_spent,
};
use super::deps::bound::{Names, Statement, is_in};
use super::deps::taken::{Files, Place, User, Word, is_name, things_named};
use super::form::{Form, is_after};
use super::scope::{Caller, SymbolPath, after_qualifier, base_type_name};
use super::walk::Walk;
use crate::bloom::BloomFilterCache;
use crate::canonical;
use crate::error::TilthError;
use crate::imports::{Taken, Unit};
use crate::lang::definitions::{Reader, Thing};
use crate::lang::detect_file_type;
use crate::lang::import_rules::{Binding, Import, Origin, Reference, ancestors, is_under};
use crate::lang::table::spec;
use crate::manifests::Manifests;
use crate::parsed::Parsed;
use crate::source::{mentions, mentions_of};
use crate::types::{FileType, Lang};

/// The definitions whose call sites [`find_callers`] looks for.
#[derive(Clone, Copy)]
pub struct Sought<'a> {
    /// Their names.
    pub names: &'a HashSet<String>,
    /// What is known of them. A call that means none of those of its name is
    /// left out, and so is an owner that no such call reaches. When empty,
    /// nothing is known.
    pub known: &'a HashSet<Callable>,
    /// Those of `names` whose owners are asked for too.
    pub owners_of: &'a HashSet<String>,
    /// As [`find_callers_batch`](crate::find_callers_batch) takes them. A call
    /// that the imports of its file lead away does not count.
    pub limits: Option<&'a HashMap<String, usize>>,
    /// The files that define each, by their canonical paths. A name that is
    /// not here is sought for every definition of it.
    pub defined_in: &'a HashMap<String, HashSet<PathBuf>>,
    /// One of those files with the text it had when it defined them, which
    /// the one on disk may do no more.
    pub before: Option<(&'a Path, &'a Parsed)>,
}

impl Sought<'_> {
    /// What is known of `name` that code in `lang` may call. `None` when
    /// nothing is known of any name.
    fn known_in(&self, name: &str, lang: Lang) -> Option<impl Iterator<Item = &Callable>> {
        let into = spec(lang).calls_into;
        let of_name = self.known.iter().filter(move |callable| {
            callable.path.name == name && (callable.lang == lang || into.contains(&callable.lang))
        });
        (!self.known.is_empty()).then_some(of_name)
    }

    /// Whether code in `lang` may call a definition of `name`.
    fn is_in_reach(&self, name: &str, lang: Lang) -> bool {
        let known = self.known_in(name, lang);
        known.is_none_or(|mut known| known.next().is_some())
    }

    /// What each name that only one file defines is there. Nothing where that
    /// file is not at hand.
    fn things(&self) -> HashMap<String, Vec<Thing>> {
        let Some((path, parsed)) = self.before else {
            return HashMap::new();
        };
        let mut things = things_named(self.names, path, parsed);
        let is_alone = |name: &String| {
            self.defined_in
                .get(name)
                .is_some_and(|files| files.len() == 1)
        };
        things.retain(|name, things| !things.is_empty() && is_alone(name));
        things
    }

    /// Whether `site`, the call of `name` at `node` of `file`, may call one. A
    /// call on a value calls a member, never a type of that name.
    fn may_be_called<'t>(
        &self,
        name: &str,
        site: &CallerMatch,
        node: Node<'t>,
        file: &CallingFile<'_, 't>,
    ) -> bool {
        let through_owner = |callable: &Callable| {
            let owner = callable.path.owner.as_deref();
            owner.is_some_and(|owner| site.qualifier.as_deref() == Some(after_qualifier(owner)))
        };
        self.known_in(name, site.lang).is_none_or(|mut known| {
            known.any(|callable| {
                !callable.is_type || through_owner(callable) || !file.is_on_value(node)
            })
        })
    }
}

/// A definition that code calls by its name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Callable {
    /// Its owner and name.
    pub path: SymbolPath,
    /// The language it is written in.
    pub lang: Lang,
    /// It is a type or a module.
    pub is_type: bool,
}

impl Callable {
    /// The definition that `site` is in, when code may call it.
    #[must_use]
    pub fn around(site: &CallerMatch) -> Option<Self> {
        match &site.caller {
            Caller::Definition(path) if site.caller_is_callable => Some(Self {
                path: path.clone(),
                lang: site.lang,
                is_type: site.caller_is_type,
            }),
            _ => None,
        }
    }
}

/// Where the imports of its file lead a call.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Lead {
    /// Nowhere that rules out a definition of the project.
    Open,
    /// To a definition in another file than the one that is sought.
    Another,
    /// Out of the project.
    Outside {
        /// What it names there.
        item: Item,
        /// The package it leads to, when only what the project holds tells
        /// that it is not the project's.
        package: Option<String>,
    },
}

/// What a call names in the code its imports lead to.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Item {
    /// What a module has under the name called: `errors.New`.
    OfModule,
    /// What `Path` has under it in `Path::new`: a type, a trait or a module.
    Of(String),
}

/// What a walk tells of where the calls it found lead.
pub struct Leads {
    openings: HashMap<String, Openings>,
    /// The modules the project holds, as `Origin::Package` names them. `None`
    /// when the walk did not come by every file.
    held: Option<HashSet<String>>,
    /// Files that name a definition and were too large to read.
    has_unread: bool,
    retired: HashSet<String>,
}

impl Leads {
    /// Whether no definition sought is what a call of `name` with this `lead`
    /// reaches.
    #[must_use]
    pub fn lead_away(&self, name: &str, lead: &Lead) -> bool {
        // Without a definition the calls are all that is known of the name,
        // and a walk that stopped looking for it does not know them all.
        let openings = self.openings.get(name);
        let openings = openings.filter(|openings| openings.is_defined);
        let Some(openings) = openings.filter(|_| !self.retired.contains(name)) else {
            return false;
        };
        match lead {
            Lead::Open => false,
            Lead::Another => !openings.is_set,
            Lead::Outside { item, package } => {
                let is_closed = match item {
                    Item::OfModule => !openings.is_set,
                    Item::Of(holder) => {
                        // Another project can have the type by another name.
                        let is_given = match package {
                            Some(_) => !openings.of_types.is_empty(),
                            None => openings.of_types.contains(holder),
                        };
                        !is_given
                            && !openings.in_any_type
                            && !openings.of_traits.contains(holder)
                            && !self.has_unread
                    }
                };
                is_closed && package.as_ref().is_none_or(|package| self.lacks(package))
            }
        }
    }

    /// Whether the walk stopped looking for `name` too soon to say if a call
    /// with this `lead` reaches what is sought.
    #[must_use]
    pub fn is_unknown(&self, name: &str, lead: &Lead) -> bool {
        *lead != Lead::Open && self.retired.contains(name)
    }

    /// Whether the project is known to hold neither `package` nor a module
    /// around it.
    fn lacks(&self, package: &str) -> bool {
        self.held.as_ref().is_some_and(|held| {
            let around = package.match_indices('/').map(|(end, _)| &package[..end]);
            !around.chain([package]).any(|module| held.contains(module))
        })
    }
}

/// How code from outside a project can reach what the project defines under a
/// name.
#[derive(Debug, Default)]
struct Openings {
    /// The project defines the name.
    is_defined: bool,
    /// Code sets a member of this name, which can be a module's that is not
    /// the project's: `flag.Usage = Usage`.
    is_set: bool,
    /// A trait has it, or one gives it to a type that may be any.
    in_any_type: bool,
    /// The types of the language's own library that a trait gives it to.
    of_types: HashSet<String>,
    /// The traits that give it to a type.
    of_traits: HashSet<String>,
}

impl Openings {
    fn add(&mut self, other: Self) {
        self.is_defined |= other.is_defined;
        self.is_set |= other.is_set;
        self.in_any_type |= other.in_any_type;
        self.of_types.extend(other.of_types);
        self.of_traits.extend(other.of_traits);
    }

    /// What `file` tells of `name`, by where it names it other than in a call,
    /// whose names start at the bytes `called`.
    fn read(file: &CallingFile, lines: &[&str], name: &str, called: &HashSet<usize>) -> Self {
        let parsed = file.parsed;
        let (text, defines) = (parsed.text(), &spec(parsed.lang()).defines);
        let mut openings = Self::default();
        for mention in mentions_of(text, name).filter(|at| !called.contains(&at.start)) {
            let found = parsed
                .root()
                .descendant_for_byte_range(mention.start, mention.end);
            let Some(node) = found.filter(|node| node.byte_range() == mention) else {
                continue;
            };
            let before = text[..mention.start].trim_end();
            openings.is_set |=
                before.ends_with('.') && is_assigned(node) && file.may_be_of_a_module(node);
            // What a macro writes stands in its rules as words.
            let is_written = node.parent().is_some_and(|p| p.kind() == "token_tree");
            if is_written && before.ends_with("fn") {
                openings.is_defined = true;
                openings.in_any_type = true;
            }
            let definition = ancestors(node).take(3).find(|around| {
                let definition = defines.read(*around, lines, Reader::Search);
                definition.is_some_and(|definition| definition.defines(name))
            });
            // An import gives the name to its file alone.
            let definition = definition.filter(|_| !file.names().is_of_an_import(&mention));
            if let Some(definition) = definition {
                openings.is_defined = true;
                openings.open_by_trait(definition, file, lines);
            }
        }
        openings
    }

    /// Adds the trait that `definition` is in, or the type and the trait it is
    /// given by.
    fn open_by_trait<'t>(
        &mut self,
        definition: Node<'t>,
        file: &CallingFile<'_, 't>,
        lines: &[&str],
    ) {
        let text = file.parsed.text();
        let holder = ancestors(definition).find(|n| matches!(n.kind(), "impl_item" | "trait_item"));
        let Some(holder) = holder else {
            return;
        };
        if holder.kind() == "trait_item" {
            self.in_any_type = true;
            return;
        }
        let Some(of_trait) = holder.child_by_field_name("trait") else {
            return;
        };
        let declares = |name: &str| {
            ["struct", "enum", "union"]
                .iter()
                .any(|kind| follows(text, name, kind))
        };
        let owner = holder.child_by_field_name("type");
        let is_own = owner
            .filter(|owner| matches!(owner.kind(), "type_identifier" | "generic_type"))
            .and_then(|owner| base_type_name(owner, lines))
            .is_some_and(|owner| declares(&owner));
        if !is_own {
            match owner.and_then(|owner| file.type_of_the_language(owner)) {
                Some(given) => drop(self.of_types.insert(given)),
                None => self.in_any_type = true,
            }
        }
        match base_type_name(of_trait, lines) {
            Some(name) if !follows(text, &name, "as") => drop(self.of_traits.insert(name)),
            _ => self.in_any_type = true,
        }
    }
}

/// Whether `text` has `name` after the word `before`.
fn follows(text: &str, name: &str, before: &str) -> bool {
    mentions_of(text, name).any(|at| text[..at.start].trim_end().ends_with(before))
}

/// Whether `node` is in what an assignment sets.
fn is_assigned(node: Node) -> bool {
    let mut inner = node;
    ancestors(node).take(4).any(|outer| {
        let is_set = outer.kind().contains("assignment") && is_under(outer, "left", inner);
        inner = outer;
        is_set
    })
}

/// Finds the call sites of the names `sought` in the files `walk` visits, as
/// [`find_callers_batch`](crate::find_callers_batch) does, each with where the
/// imports of its file lead it. What that rules out is known when the walk
/// ends, so `per_file` keeps the sites of each lead apart until it can ask
/// `Leads::lead_away`.
///
/// `per_file` also receives, from the same parse, the types that define each
/// of `sought.owners_of` in the file, as (name, owner) pairs: the owners a
/// caller label would name for an owned definition with a body. A plain
/// function adds no owner, and neither does a property, or a member declared
/// without a body (a trait or interface method): a call through it runs an
/// implementor's body, whose type is counted. It runs for each file with a
/// call site or an owned definition.
///
/// A call site names a method without its type (`x.run()`), so a name that
/// several types define cannot be traced to one of them by name alone; one
/// walk tells both where the name is called and how many types define it.
pub fn find_callers<T, F>(
    sought: Sought<'_>,
    walk: Walk<'_>,
    bloom: &BloomFilterCache,
    per_file: F,
) -> Result<(CallerWalk<T>, Leads), TilthError>
where
    T: Send,
    F: Fn(Vec<(String, Lead, CallerMatch)>, Vec<(String, String)>) -> T + Sync,
{
    let tally = Tally::new(sought.names, sought.limits);
    let project = Project {
        manifests: Manifests::default(),
        bloom,
        defined_in: sought.defined_in,
        leads_on: DashMap::new(),
    };
    let things = sought.things();
    let openings = Mutex::new(HashMap::new());
    let note = |file: &CallingFile, names: &HashSet<String>, called: &HashSet<usize>| {
        let lines = file.parsed.lines();
        for name in names {
            let read = Openings::read(file, &lines, name, called);
            let mut openings = openings.lock().unwrap_or_else(PoisonError::into_inner);
            let known: &mut Openings = openings.entry(name.clone()).or_default();
            known.add(read);
        }
    };
    if let Some((path, parsed)) = sought.before {
        let file = CallingFile::new(path, parsed, &project);
        note(&file, sought.names, &HashSet::new());
    }
    let held = Mutex::new(HashSet::new());
    let visit = |path: &Path| {
        let rules = Lang::ALL.iter().map(|lang| &spec(*lang).imports);
        let outside = rules.filter_map(|rules| rules.resolver.as_ref()?.outside.as_ref());
        for outside in outside {
            let modules = (outside.held_at)(path, &project.manifests);
            if !modules.is_empty() {
                let mut held = held.lock().unwrap_or_else(PoisonError::into_inner);
                held.extend(modules);
            }
        }
    };
    let named = walk_until_spent(&tally, walk, visit, bloom, |path, parsed, live| {
        let sites = call_sites_at(path, live, parsed);
        let mut owners = owners_in_file(parsed, sought.owners_of);
        owners.retain(|(name, _)| sought.is_in_reach(name, parsed.lang()));
        let file = CallingFile::new(path, parsed, &project);
        let resolver = spec(parsed.lang()).imports.resolver.as_ref();
        if resolver.is_some_and(|resolver| resolver.outside.is_some()) {
            let called = sites.iter().map(|(node, ..)| node.start_byte()).collect();
            note(&file, live, &called);
        }
        let sites = sites.into_iter().filter_map(|(node, name, site)| {
            let form = Form::of(node, parsed);
            let can_mean = |things: &Vec<Thing>| things.iter().any(|thing| form.can_mean(*thing));
            if !things.get(&name).is_none_or(can_mean)
                || !sought.may_be_called(&name, &site, node, &file)
            {
                return None;
            }
            let lead = file.lead(node);
            if lead == Lead::Open {
                tally.add(&name);
            }
            Some((name, lead, site))
        });
        let sites: Vec<_> = sites.collect();
        let found = (!sites.is_empty() || !owners.is_empty()).then(|| per_file(sites, owners));
        FileCalls::new(path, parsed, live, found)
    })?;
    let mut walked = CallerWalk::from(named);
    let is_in_reach = |file: &Path, name: &str| match detect_file_type(file) {
        FileType::Code(lang) => sought.is_in_reach(name, lang),
        _ => true,
    };
    let unread = &mut walked.unread_sides;
    unread.retain(|side| is_in_reach(&side.path, &side.name));
    let large = &mut walked.skipped_large;
    large.retain(|file| sought.names.iter().any(|name| is_in_reach(file, name)));
    let is_whole = walk.file.is_none()
        && walk.glob.is_none_or(str::is_empty)
        && walked.retired.len() < sought.names.len();
    let leads = Leads {
        openings: openings
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner),
        held: is_whole.then(|| held.into_inner().unwrap_or_else(PoisonError::into_inner)),
        has_unread: !walked.skipped_large.is_empty(),
        retired: walked.retired.clone(),
    };
    Ok((walked, leads))
}

/// What the files of one walk share.
struct Project<'a> {
    manifests: Manifests,
    bloom: &'a BloomFilterCache,
    /// As in [`Sought`].
    defined_in: &'a HashMap<String, HashSet<PathBuf>>,
    /// Whether a path of names, through a binding of an import of a unit,
    /// leads to a definition there that is not the one sought.
    leads_on: DashMap<(Unit, Binding, Vec<String>), bool>,
}

/// A path of names in a file: where the scope starts whose import binds the
/// first, whether `::` parts them, and the names.
type Written<'t> = (usize, bool, Vec<&'t str>);

/// A file that names what is sought, read for where its imports lead.
struct CallingFile<'a, 't> {
    path: &'t Path,
    parsed: &'t Parsed,
    project: &'a Project<'a>,
    user: OnceCell<User<'t>>,
    leads: RefCell<HashMap<Written<'t>, Option<Lead>>>,
}

impl<'a, 't> CallingFile<'a, 't> {
    fn new(path: &'t Path, parsed: &'t Parsed, project: &'a Project<'a>) -> Self {
        Self {
            path,
            parsed,
            project,
            user: OnceCell::new(),
            leads: RefCell::default(),
        }
    }

    /// Where the call of the name at `callee` leads.
    fn lead(&self, callee: Node<'t>) -> Lead {
        if spec(self.parsed.lang()).imports.resolver.is_none() {
            return Lead::Open;
        }
        let call = Call::at(callee, self.parsed);
        let word = call.word();
        let lead = word.and_then(|word| self.read(&word, call.is_scoped()));
        lead.unwrap_or(Lead::Open)
    }

    /// Whether the call of the name at `callee` is on a value, as far as the
    /// file says: not bare, nor through a name one of its imports binds, nor
    /// after `new`, which a type stands behind whatever holds it.
    fn is_on_value(&self, callee: Node<'t>) -> bool {
        let call = Call::at(callee, self.parsed);
        let is_named = |word: Word<'t>| {
            let head = word.path[0];
            let mut references = self.references();
            word.path.len() == 1
                || call.is_scoped()
                || is_after(callee, self.parsed, "new")
                || references.any(|(_, reference)| reference.bound().any(|name| name == head))
        };
        !call.word().is_some_and(is_named)
    }

    fn user(&self) -> &User<'t> {
        let user = || User::new(self.path, self.parsed);
        self.user.get_or_init(user)
    }

    fn names(&self) -> &Names<'t> {
        self.user().names()
    }

    /// The modules its imports name, each with its statement.
    fn references(&self) -> impl Iterator<Item = (&Statement, &Reference)> {
        let imports = self.names().imports().iter();
        imports.flat_map(|import| import.names.iter().map(move |name| (import, name)))
    }

    /// Where every import that binds the first name of `word` leads it. `None`
    /// where they do not agree, or where the name may stand for something else.
    fn read(&self, word: &Word<'t>, is_scoped: bool) -> Option<Lead> {
        let (head, at) = (word.path[0], word.node.byte_range());
        let binders = self
            .references()
            .filter(|(_, reference)| reference.bound().any(|name| name == head));
        let binders: Vec<(&Statement, &Reference)> = binders.collect();
        let around = binders.iter().map(|(import, _)| &import.scope);
        let nearest = around
            .filter(|scope| is_in(&at, scope))
            .min_by_key(|scope| scope.len())?;
        if self.may_be_of_a_glob(&at, nearest) {
            return None;
        }
        let key = (nearest.start, is_scoped, word.path.clone());
        if let Some(lead) = self.leads.borrow().get(&key) {
            return lead.clone();
        }
        let lead = || {
            if self.names().may_be_bound_again(head, is_scoped) {
                return None;
            }
            let mut leads = binders
                .iter()
                .map(|(_, reference)| self.lead_by(reference, word, is_scoped));
            let lead = leads.next()??;
            leads
                .all(|other| other.as_ref() == Some(&lead))
                .then_some(lead)
        };
        let lead = lead();
        self.leads.borrow_mut().insert(key, lead.clone());
        lead
    }

    /// Whether an import of every name of a module can give the code at the
    /// bytes `at` a name that an import in the scope `named` binds.
    fn may_be_of_a_glob(&self, at: &Range<usize>, named: &Range<usize>) -> bool {
        let lang = self.parsed.lang();
        // Where `::` parts names, an import that spells the name comes before
        // one of its scope that does not.
        let named_first = spec(lang).call_forms.dot_follows_value;
        self.references()
            .any(|(Statement { scope, .. }, reference)| {
                let import = reference.import();
                let is_glob = import.is_some_and(|import| import.bindings.contains(&Binding::Glob));
                is_glob
                    && is_in(at, scope)
                    && !(named_first && is_in(named, scope))
                    && !reference.takes_all_around()
            })
    }

    /// Where one import leads `word`, whose first name it binds.
    fn lead_by(&self, reference: &Reference, word: &Word<'t>, is_scoped: bool) -> Option<Lead> {
        let lang = self.parsed.lang();
        let taken = reference.takes(self.path, lang, &self.project.manifests);
        if !taken.is_empty() {
            return self.leads_to_another(word, &taken).then_some(Lead::Another);
        }
        let import = reference.import()?;
        let outside = spec(lang).imports.resolver.as_ref()?.outside.as_ref()?;
        // The path of the import can itself start at a name of the file.
        let (first, _) = import.source.split_once("::").unwrap_or_default();
        let mut names = self
            .references()
            .flat_map(|(_, reference)| reference.bound());
        let is_own = || self.names().may_be_bound_again(first, true);
        if !first.is_empty() && (names.any(|n| n == first) || is_own()) {
            return None;
        }
        let origin = (outside.origin)(&import.source, self.path, &self.project.manifests);
        let package = match origin {
            Origin::Unknown => return None,
            Origin::Language => None,
            Origin::Package(package) => Some(package),
        };
        let item = item(&word.path, import, is_scoped)?;
        Some(Lead::Outside { item, package })
    }

    /// Whether `word` leads to definitions in the files `taken` that are not
    /// the ones sought, and leads on from there to no other.
    fn leads_to_another(&self, word: &Word<'t>, taken: &[Taken]) -> bool {
        let name = word.path[word.path.len() - 1];
        let Some(sought) = self.project.defined_in.get(name) else {
            return false;
        };
        let mut leads = taken.iter().flat_map(|taken| {
            let names: Vec<String> = word.path.iter().map(ToString::to_string).collect();
            let of_unit =
                move |binding: &Binding| (taken.unit.clone(), binding.clone(), names.clone());
            let bindings = taken.bindings.iter();
            bindings.filter_map(move |binding| {
                if !binds(binding, word.path[0]) {
                    return None;
                }
                let known = &self.project.leads_on;
                let key = of_unit(binding);
                let found = known.get(&key).map(|known| *known);
                Some(found.unwrap_or_else(|| {
                    let leads_on = self.leads_on(word, binding, &taken.files, sought);
                    known.insert(key, leads_on);
                    leads_on
                }))
            })
        });
        leads
            .next()
            .is_some_and(|first| first && leads.all(|leads| leads))
    }

    fn leads_on(
        &self,
        word: &Word<'t>,
        binding: &Binding,
        files: &[PathBuf],
        sought: &HashSet<PathBuf>,
    ) -> bool {
        let is_sought =
            |file: &PathBuf| canonical::path(file).map_or(true, |file| sought.contains(&file));
        // Only the file it is in says what its default is.
        let is_default = matches!(binding, Binding::Member { member, .. } if member == "default");
        if is_default || files.iter().any(is_sought) {
            return false;
        }
        let name = word.path[word.path.len() - 1];
        let files = Files::holding(files, &[name], self.project.bloom);
        let reached = self
            .user()
            .reached(word, binding, &files)
            .unwrap_or_default();
        !reached.is_empty()
            && reached.iter().all(|place| {
                let (path, parsed) = &files.read()[place.file];
                CallingFile::new(path, parsed, self.project).has_only(place, name)
            })
    }

    /// Whether `place`, a definition of `name` in this file, is what other
    /// files mean by the name there.
    fn has_only(&self, place: &Place, name: &str) -> bool {
        let (text, lines) = (self.parsed.text(), self.parsed.lines());
        // Another module's can take its place, or join it as another trait's.
        let imports = self.names().imports().iter();
        let mut imports = imports.map(|import| &text.as_bytes()[import.at.clone()]);
        let openings = Openings::read(self, &lines, name, &HashSet::new());
        let is_alone = !imports.any(|import| mentions(import, name))
            && !openings.in_any_type
            && openings.of_traits.is_empty();
        // Where a file says which names it exports, one not marked as such can
        // stand for another there.
        let mut rows = spec(self.parsed.lang()).defines.rows.iter();
        let is_exported = !rows.any(|row| row.thing == Thing::Export)
            || lines[place.lines.first() as usize - 1]
                .trim_start()
                .starts_with("export");
        place.thing == Thing::Function && is_alone && is_exported
    }

    /// Whether what `member` is a member of can be a module.
    fn may_be_of_a_module(&self, member: Node) -> bool {
        let resolver = spec(self.parsed.lang()).imports.resolver.as_ref();
        let outside = resolver.and_then(|resolver| resolver.outside.as_ref());
        let holder = member.parent().and_then(|parent| parent.child(0));
        outside.is_none_or(|outside| outside.is_value) || holder.is_some_and(is_name)
    }

    /// The name of the type written at `node` when it is one of the library
    /// that comes with the language.
    fn type_of_the_language(&self, node: Node<'t>) -> Option<String> {
        if !matches!(node.kind(), "type_identifier" | "scoped_type_identifier") {
            return None;
        }
        let written = &self.parsed.text()[node.byte_range()];
        let mut path: Vec<&str> = written.split("::").collect();
        let (first, last) = (path[0], path[path.len() - 1]);
        if self
            .references()
            .any(|(_, reference)| reference.bound().any(|name| name == first))
        {
            // As a call of what it holds is led.
            path.push(last);
            let Lead::Outside {
                item: Item::Of(name),
                package: None,
            } = self.read(&Word { node, path }, true)?
            else {
                return None;
            };
            return Some(name);
        }
        let outside = spec(self.parsed.lang())
            .imports
            .resolver
            .as_ref()?
            .outside
            .as_ref()?;
        let origin = (outside.origin)(written, self.path, &self.project.manifests);
        (origin == Origin::Language && !self.names().may_be_bound_again(first, true))
            .then(|| last.to_owned())
    }
}

fn binds(binding: &Binding, name: &str) -> bool {
    match binding {
        Binding::Source { name: bound } | Binding::Member { name: bound, .. } => bound == name,
        Binding::Glob => false,
    }
}

/// What the path of names `path` names of what `import` binds its first to.
/// `None` for a member of a value, which can be anything.
fn item(path: &[&str], import: &Import, is_scoped: bool) -> Option<Item> {
    let source = import.source.as_str();
    if path.len() == 1 {
        return Some(Item::OfModule);
    }
    if is_scoped {
        let holder = match path {
            [_, _] => source.rsplit("::").next(),
            _ => path.get(path.len() - 2).copied(),
        };
        return holder.map(|holder| Item::Of(holder.to_owned()));
    }
    let binding = import.bindings.iter().find(|b| binds(b, path[0]))?;
    // `import a.b` binds `a`, and the module is reached as `a.b`.
    let is_dotted = source.split_once('.').is_some_and(|(a, _)| a == path[0]);
    let module: Vec<&str> = if is_dotted {
        source.split('.').collect()
    } else {
        vec![path[0]]
    };
    let is_of_module = matches!(binding, Binding::Source { .. })
        && path.len() == module.len() + 1
        && path.starts_with(&module);
    is_of_module.then_some(Item::OfModule)
}

#[cfg(test)]
mod tests;

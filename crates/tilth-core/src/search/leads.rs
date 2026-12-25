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
    CallerMatch, CallerWalk, FileCalls, Tally, call_sites_at, owners_in_file, walk_naming,
};
use super::deps::taken::{Files, Place, User, Word, is_name};
use super::scope::{Caller, SymbolPath, after_qualifier, base_type_name};
use super::walk::Walk;
use crate::canonical;
use crate::error::TilthError;
use crate::imports::{Taken, Unit, statements};
use crate::index::bloom::BloomFilterCache;
use crate::lang::definitions::{Reader, Thing};
use crate::lang::detect_file_type;
use crate::lang::import_rules::{Binding, Import, Origin, Reference, ancestors, is_under};
use crate::lang::table::spec;
use crate::lang::treesitter::FUNCTION_KINDS;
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
            let definition = definition.filter(|_| !file.is_of_an_import(&mention));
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
    let named = walk_naming(&tally, walk, visit, bloom, |path, parsed, live| {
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
            if !sought.may_be_called(&name, &site, node, &file) {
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

/// A statement that imports, by the bytes it takes in its file.
struct Statement {
    at: Range<usize>,
    /// The name that is declared to be what a `require` gives.
    declares: Option<Range<usize>>,
    /// The function or inline module around it, or the file: where the names
    /// it binds stand.
    scope: Range<usize>,
    names: Vec<Reference>,
}

impl Statement {
    fn new((at, names): (Node, Vec<Reference>)) -> Self {
        let mut around = ancestors(at);
        let declarator = around.find(|around| around.kind() == "variable_declarator");
        let declares = declarator.and_then(|declarator| declarator.child_by_field_name("name"));
        let scope = ancestors(at)
            .find(|around| FUNCTION_KINDS.contains(&around.kind()) || around.kind() == "mod_item");
        Self {
            at: at.byte_range(),
            declares: declares.map(|name| name.byte_range()),
            scope: scope.map_or(0..usize::MAX, |scope| scope.byte_range()),
            names,
        }
    }
}

fn is_in(inner: &Range<usize>, outer: &Range<usize>) -> bool {
    outer.start <= inner.start && inner.end <= outer.end
}

/// A path of names in a file: where the scope starts whose import binds the
/// first, whether `::` parts them, and the names.
type Written<'t> = (usize, bool, Vec<&'t str>);

/// A file that names what is sought, read for where its imports lead.
struct CallingFile<'a, 't> {
    path: &'t Path,
    parsed: &'t Parsed,
    project: &'a Project<'a>,
    imports: OnceCell<Vec<Statement>>,
    user: OnceCell<User<'t>>,
    leads: RefCell<HashMap<Written<'t>, Option<Lead>>>,
    /// The answers of `is_bound_again`.
    bound_again: RefCell<HashMap<(String, bool), bool>>,
}

impl<'a, 't> CallingFile<'a, 't> {
    fn new(path: &'t Path, parsed: &'t Parsed, project: &'a Project<'a>) -> Self {
        Self {
            path,
            parsed,
            project,
            imports: OnceCell::new(),
            user: OnceCell::new(),
            leads: RefCell::default(),
            bound_again: RefCell::default(),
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
    /// file says: not bare, nor through a name one of its imports binds.
    fn is_on_value(&self, callee: Node<'t>) -> bool {
        let call = Call::at(callee, self.parsed);
        let is_named = |word: Word<'t>| {
            let head = word.path[0];
            let mut references = self.references();
            word.path.len() == 1
                || call.is_scoped()
                || references.any(|(_, reference)| reference.bound().any(|name| name == head))
        };
        !call.word().is_some_and(is_named)
    }

    fn imports(&self) -> &[Statement] {
        self.imports.get_or_init(|| {
            let imports = statements(self.parsed).into_iter();
            // An inline module names no other, and is around code.
            let imports = imports.filter(|(_, names)| !names.is_empty());
            imports.map(Statement::new).collect()
        })
    }

    /// The modules its imports name, each with its statement.
    fn references(&self) -> impl Iterator<Item = (&Statement, &Reference)> {
        let imports = self.imports().iter();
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
            if self.is_bound_again(head, is_scoped) {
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

    /// Whether the file gives `name` a meaning of its own next to that of an
    /// import: by a definition, or where it stands by itself, as what is
    /// assigned and a parameter do. In a path parted by `::`, where
    /// `is_scoped`, only a definition does. What is unclear counts.
    fn is_bound_again(&self, name: &str, is_scoped: bool) -> bool {
        let key = (name.to_owned(), is_scoped);
        if let Some(is_bound) = self.bound_again.borrow().get(&key) {
            return *is_bound;
        }
        let (text, lang) = (self.parsed.text(), self.parsed.lang());
        let lines = OnceCell::new();
        let is_definition = |node: Node| {
            let Some(parent) = node.parent().filter(|p| is_under(*p, "name", node)) else {
                return false;
            };
            let lines = lines.get_or_init(|| self.parsed.lines());
            let definition = spec(lang).defines.read(parent, lines, Reader::Search);
            !is_scoped
                || definition.is_none_or(|definition| definition.thing().is_type())
                    && parent.kind() != "enum_variant"
        };
        let mut found = mentions_of(text, name).filter_map(|at| {
            // What another name holds.
            if text[..at.start].trim_end().ends_with("::") {
                return None;
            }
            let node = self
                .parsed
                .root()
                .descendant_for_byte_range(at.start, at.end)?;
            let can_bind = is_name(node) || node.kind() == "shorthand_property_identifier_pattern";
            (can_bind && !self.is_of_an_import(&at)).then_some(node)
        });
        let is_bound = found.any(|node| {
            let after = text[node.end_byte()..].trim_start();
            let is_used = ["(", ".", "?.", "::"]
                .iter()
                .any(|on| after.starts_with(on));
            is_definition(node) || (!is_scoped && !is_used)
        });
        self.bound_again.borrow_mut().insert(key, is_bound);
        is_bound
    }

    /// Whether the name at the bytes `at` is an import's own.
    fn is_of_an_import(&self, at: &Range<usize>) -> bool {
        self.imports().iter().any(|import| {
            is_in(at, &import.at) || import.declares.as_ref().is_some_and(|name| is_in(at, name))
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
        if !first.is_empty() && (names.any(|n| n == first) || self.is_bound_again(first, true)) {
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
        let user = self.user.get_or_init(|| User::new(self.path, self.parsed));
        let reached = user.reached(word, binding, &files).unwrap_or_default();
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
        let imports = self.imports().iter();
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
        (origin == Origin::Language && !self.is_bound_again(first, true)).then(|| last.to_owned())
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
mod tests {
    use super::*;
    use crate::lang::detect_file_type;
    use crate::search::walk::ROUND;
    use crate::search::walk::WalkConfig;
    use crate::test_paths::relative;
    use crate::types::FileType;
    use std::collections::BTreeSet;

    /// The calls of `name` in `files` that lead to none of its definitions,
    /// as `file:line`, sorted: those in `defined_in`, or all there are.
    fn lead_away(files: &[(&str, &str)], name: &str, defined_in: Option<&str>) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let root = canonical::path(dir.path()).unwrap();
        for (path, text) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let target = defined_in.map(|file| {
            let (_, text) = files.iter().find(|(path, _)| *path == file).unwrap();
            let file = root.join(file);
            let FileType::Code(lang) = detect_file_type(&file) else {
                panic!("no code");
            };
            (file, Parsed::new((*text).to_owned(), lang).unwrap())
        });
        let sought = Sought {
            names: &HashSet::from([name.to_owned()]),
            known: &HashSet::new(),
            owners_of: &HashSet::new(),
            limits: None,
            defined_in: &target
                .iter()
                .map(|(file, _)| (name.to_owned(), HashSet::from([file.clone()])))
                .collect(),
            before: target
                .as_ref()
                .map(|(file, parsed)| (file.as_path(), parsed)),
        };
        let bloom = BloomFilterCache::new();
        let walk = Walk::new(&root, WalkConfig::default());
        let (walked, leads) = find_callers(sought, walk, &bloom, |sites, _| sites).unwrap();
        let sites = walked.per_file.into_iter().flatten();
        let away = sites.filter(|(name, lead, _)| leads.lead_away(name, lead));
        away.map(|(_, _, site)| format!("{}:{}", relative(&site.path, &root), site.line))
            .collect()
    }

    const GO_MOD: (&str, &str) = ("go.mod", "module example.com/app\n");

    /// A function of a Go package is called bare in it and through the name of
    /// an import elsewhere. `errors.New` and `binding.New` are other
    /// packages'; a call through a value may be anything's.
    #[test]
    fn a_go_call_through_another_package_leads_away() {
        let files = [
            GO_MOD,
            ("app.go", "package app\n\nfunc New() int { return 1 }\n"),
            (
                "use.go",
                "package app\n\nimport (\n\t\"errors\"\n\tb \"example.com/app/binding\"\n\t\"github.com/x/require\"\n)\n\n\
                 func use(v T) {\n\tNew()\n\terrors.New(\"x\")\n\tb.New()\n\trequire.New()\n\tv.New()\n\tmake().New()\n\trequire.V.New()\n}\n",
            ),
            (
                "app_test.go",
                "package app_test\n\nimport \"example.com/app\"\n\nfunc t() {\n\tapp.New()\n\tNew()\n}\n",
            ),
            (
                "binding/binding.go",
                "package binding\n\nfunc New() int { return 2 }\n\nfunc use() { New() }\n",
            ),
            (
                "cmd/dot.go",
                "package main\n\nimport . \"example.com/app\"\nimport g \"example.com/app\"\n\nfunc c() { New(); g.New() }\n",
            ),
        ];
        assert_eq!(lead_away(&files, "New", None), ["use.go:11", "use.go:13"]);
        assert_eq!(
            lead_away(&files, "New", Some("app.go")),
            ["use.go:11", "use.go:12", "use.go:13"]
        );
    }

    /// Without a `go.mod` only the standard library is known for another's.
    #[test]
    fn a_go_import_outside_a_module_may_be_the_projects() {
        let files = [
            ("app.go", "package app\n\nfunc New() int { return 1 }\n"),
            (
                "cmd/main.go",
                "package main\n\nimport (\n\t\"errors\"\n\t\"x/app\"\n)\n\nfunc a() {\n\tapp.New()\n\terrors.New()\n\tNew()\n}\n",
            ),
        ];
        assert_eq!(lead_away(&files, "New", None), ["cmd/main.go:10"]);
    }

    /// A package under `vendor`, one of another module of the project, which
    /// a `replace` or a `go.work` can name, and one by another name than its
    /// directory's.
    #[test]
    fn a_go_package_the_project_holds_is_no_other_projects() {
        let files = [
            (
                "app/go.mod",
                "module example.com/app\n\nrequire example.com/sub v1.0.0\n\nreplace example.com/sub => ../sub\n",
            ),
            (
                "app/vendor/example.com/dep/dep.go",
                "package dep\n\nfunc Open() int { return 1 }\n",
            ),
            ("sub/go.mod", "module example.com/sub\n"),
            ("sub/s.go", "package s\n\nfunc Open() int { return 2 }\n"),
            (
                "app/lib/util.go",
                "package util\n\nfunc Open() int { return 3 }\n",
            ),
            (
                "app/app.go",
                "package app\n\nimport (\n\t\"example.com/dep\"\n\t\"example.com/sub\"\n\t\"example.com/sub/in\"\n\t\
                 \"example.com/app/lib\"\n\t\"example.com/other\"\n)\n\nfunc Run() {\n\tdep.Open()\n\ts.Open()\n\tsub.Open()\n\tin.Open()\n\tutil.Open()\n\tother.Open()\n}\n",
            ),
        ];
        assert_eq!(lead_away(&files, "Open", None), ["app/app.go:17"]);
        for file in [
            "app/vendor/example.com/dep/dep.go",
            "sub/s.go",
            "app/lib/util.go",
        ] {
            assert_eq!(
                lead_away(&files, "Open", Some(file)),
                ["app/app.go:17"],
                "{file}"
            );
        }
    }

    /// A parameter, a variable, the last of many arguments and a field have
    /// the name of a package.
    #[test]
    fn a_go_call_through_a_name_bound_again_is_kept() {
        let used = |code: &str| format!("package app\n\nimport \"net/http\"\n\n{code}\n");
        let shadowed = [
            "func b(http *Context) { http.Set() }",
            "func b() { http := c(); http.Set() }",
            "func b() { var http Context; http.Set() }",
            "func b(http ...Context) { http.Set() }",
            "func (http *Context) b() { http.Set() }",
            "func b() { for _, http := range all { http.Set() } }",
            "func b(x X) { x.http.Set() }",
        ];
        let context = "package app\n\ntype Context struct{}\n\nfunc (c *Context) Set() {}\n";
        for code in shadowed {
            let code = used(code);
            let files = [GO_MOD, ("ctx.go", context), ("b.go", code.as_str())];
            assert_eq!(lead_away(&files, "Set", None), [""; 0], "{code}");
        }
        let code = used("func b() { Set := c.Set; Set(); http.Set() }");
        let files = [GO_MOD, ("ctx.go", context), ("b.go", code.as_str())];
        assert_eq!(lead_away(&files, "Set", None), ["b.go:5"]);
    }

    /// `flag.Usage = Usage` makes a call of the package's member one of the
    /// project's function.
    #[test]
    fn a_member_the_project_sets_on_another_projects_module_leads_back() {
        let go = [
            GO_MOD,
            (
                "main.go",
                "package main\n\nimport \"flag\"\n\nfunc Usage() {}\n\nfunc main() {\n\tflag.Usage = Usage\n\tflag.Usage()\n}\n",
            ),
        ];
        assert_eq!(lead_away(&go, "Usage", None), [""; 0]);
        // A member of a value is no package's.
        let value = go[1]
            .1
            .replace("flag.Usage = Usage", "s.flag.Usage = Usage");
        let files = [GO_MOD, ("main.go", value.as_str())];
        assert_eq!(lead_away(&files, "Usage", None), ["main.go:9"]);
        let javascript = [(
            "a.js",
            "const fs = require('node:fs');\nfs.sync = function () {};\nfs.sync();\n",
        )];
        assert_eq!(lead_away(&javascript, "sync", None), [""; 0]);
    }

    const CARGO: (&str, &str) = (
        "Cargo.toml",
        "[package]\nname = \"app\"\n\n[dependencies]\nregex = \"1\"\n",
    );

    /// A function of a Rust type is called through the type, through `Self`,
    /// through another name for it, or on a value.
    #[test]
    fn a_rust_call_through_an_imported_type_leads_away() {
        let files = [
            CARGO,
            (
                "src/lib.rs",
                "pub struct Engine;\nimpl Engine {\n    pub fn new() -> Self { Engine }\n}\n\
                 pub struct Other;\nimpl Other {\n    pub fn new() -> Self { Self::new() }\n}\n",
            ),
            (
                "src/a.rs",
                "use crate::Engine as Motor;\nuse std::collections::{self, HashMap};\nuse regex::Regex as Re;\nuse unknown::Thing;\n\
                 fn f(x: Engine) {\n    Engine::new();\n    HashMap::new();\n    collections::HashSet::new();\n    Re::new();\n    \
                 Thing::new();\n    Motor::new();\n    x.new();\n    new();\n}\n\
                 impl Engine {\n    fn g() { Self::new(); }\n}\n",
            ),
            ("src/b.rs", "use super::*;\nfn f() { Thing::new(); }\n"),
        ];
        assert_eq!(
            lead_away(&files, "new", None),
            ["src/a.rs:7", "src/a.rs:8", "src/a.rs:9"]
        );
    }

    /// An import binds its names in its own module. Another module of the file
    /// has them by `use super::*` alone, and can have others of the name.
    #[test]
    fn a_rust_import_holds_where_it_stands() {
        let lib = (
            "src/lib.rs",
            "pub mod a;\npub struct Path;\nimpl Path {\n    pub fn new() -> Self { Path }\n}\n",
        );
        let kept = [
            "use std::path::Path;\nmod inner {\n    use crate::*;\n    fn f() { Path::new(); }\n}\n",
            "use crate::*;\nfn f() { Path::new(); }\nmod tests {\n    use std::path::Path;\n}\n",
            "use std::path::Path;\nfn f() {\n    use crate::*;\n    Path::new();\n}\n",
            "use std::path::Path;\nmod inner {\n    use crate::Path;\n    fn f() { Path::new(); }\n}\n",
            "use std::path::Path;\nmod inner {\n    pub struct Path;\n    fn f() { Path::new(); }\n}\n",
            "mod std { pub mod path { pub use crate::Path; } }\nuse self::std as other;\nuse std::path::Path;\nfn f() { Path::new(); }\n",
        ];
        for code in kept {
            assert_eq!(
                lead_away(&[lib, ("src/a.rs", code)], "new", None),
                [""; 0],
                "{code}"
            );
        }
        let away = [
            (
                "use std::path::Path;\nmod tests {\n    use super::*;\n    fn f() { Path::new(); }\n}\n",
                4,
            ),
            (
                "use std::path::Path;\nuse crate::*;\nfn f(Path: u8) { Path::new(); }\n",
                3,
            ),
            (
                "fn f() {\n    use std::path::Path;\n    Path::new();\n}\n",
                3,
            ),
            (
                "use std::path;\nfn f() { E::path(); path::Path::new(); }\n",
                2,
            ),
        ];
        for (code, line) in away {
            let found = lead_away(&[lib, ("src/a.rs", code)], "new", None);
            assert_eq!(found, [format!("src/a.rs:{line}")], "{code}");
        }
    }

    /// A crate the package takes from a directory, by its own manifest or its
    /// workspace's, and one of the workspace that another name stands for.
    #[test]
    fn a_rust_crate_the_project_holds_is_no_other_projects() {
        let engine = "pub struct Engine;\nimpl Engine {\n    pub fn new() -> Self { Engine }\n}\n";
        let files = |dependency: &'static str| {
            [
                (
                    "Cargo.toml",
                    "[workspace]\nmembers = [\"app\"]\n\n[workspace.dependencies]\nmotor = { path = \"engine\", package = \"engine\" }\nregex = \"1\"\n",
                ),
                ("app/Cargo.toml", dependency),
                ("engine/Cargo.toml", "[package]\nname = \"engine\"\n"),
                ("engine/src/lib.rs", engine),
                (
                    "app/src/main.rs",
                    "use engine::Engine;\nuse motor::Engine as Motor;\nuse regex::Regex;\nfn main() {\n    Engine::new();\n    Motor::new();\n    Regex::new();\n}\n",
                ),
            ]
        };
        let by_path = "[package]\nname = \"app\"\n\n[dependencies]\nengine = { path = \"../engine\" }\nmotor = { path = \"../engine\", package = \"engine\" }\n\n[target.x.dependencies]\nregex = \"1\"\n";
        let by_version = "[package]\nname = \"app\"\n\n[dependencies]\nengine = \"1\"\nmotor = { workspace = true }\nregex = { workspace = true }\n";
        for manifest in [by_path, by_version] {
            let found = lead_away(&files(manifest), "new", None);
            assert_eq!(found, ["app/src/main.rs:7"], "{manifest}");
        }
    }

    /// `Wrapper` derefs to `Inner`, `Short` is another name for it in another
    /// module, and an associated type can be any type.
    #[test]
    fn a_rust_call_through_the_projects_own_code_is_kept() {
        let files = [
            (
                "src/inner.rs",
                "pub struct Inner;\nimpl Inner {\n    pub fn make() -> Inner { Inner }\n}\n",
            ),
            (
                "src/wrap.rs",
                "use std::ops::Deref;\nuse crate::inner::Inner;\npub struct Wrapper(Inner);\n\
                 impl Deref for Wrapper {\n    type Target = Inner;\n    \
                 fn deref(&self) -> &Inner { &self.0 }\n}\nimpl Wrapper {\n    \
                 pub fn on_value(&self) { self.make() }\n    pub fn by_path() { Self::make() }\n}\n",
            ),
            ("src/alias.rs", "pub type Short = crate::inner::Inner;\n"),
            (
                "src/user.rs",
                "use crate::alias;\nuse crate::alias::Short;\nuse crate::wrap::Wrapper;\nuse crate::made::Made;\n\
                 fn f<C: Make>() {\n    alias::Short::make();\n    Short::make();\n    Wrapper::make();\n    \
                 C::Output::make();\n    Self::Output::make();\n    Made::make();\n}\n",
            ),
            (
                "src/made.rs",
                "pub struct Made;\nimpl Made {\n    pub fn make() -> Made { Made }\n}\n",
            ),
        ];
        assert_eq!(lead_away(&files, "make", None), [""; 0]);
        // `Made` has a `make` of its own.
        assert_eq!(
            lead_away(&files, "make", Some("src/inner.rs")),
            ["src/user.rs:11"]
        );
    }

    /// A trait of the project gives its functions to types that are not, and a
    /// trait that is not gives them to types of the project.
    #[test]
    fn a_rust_call_through_a_trait_is_kept() {
        let user = (
            "src/user.rs",
            "use std::path::PathBuf;\nuse std::default::Default;\nfn f() {\n    PathBuf::from_engine();\n    PathBuf::default();\n    Default::default();\n}\n",
        );
        let own_trait = [
            (
                "src/lib.rs",
                "pub trait FromEngine { fn from_engine() -> Self; }\nimpl FromEngine for std::path::PathBuf {\n    fn from_engine() -> Self { todo!() }\n}\n",
            ),
            user,
        ];
        assert_eq!(lead_away(&own_trait, "from_engine", None), [""; 0]);
        let types = |code: &'static str| [("src/lib.rs", code), user];
        let of_own =
            types("pub struct E;\nimpl Default for E {\n    fn default() -> Self { E }\n}\n");
        assert_eq!(lead_away(&of_own, "default", None), ["src/user.rs:5"]);
        let of_any = [
            "use other::PathBuf as E;\nimpl Default for E {\n    fn default() -> Self { E }\n}\n",
            "impl<T: Any> Default for T {\n    fn default() -> Self { todo!() }\n}\n",
            "use other::Tr as Default;\npub struct E;\nimpl Default for E {\n    fn default() -> Self { E }\n}\n",
            "macro_rules! defaults {\n    ($t:ty) => { impl Default for $t { fn default() -> Self { todo!() } } }\n}\n",
        ];
        for code in of_any {
            assert_eq!(lead_away(&types(code), "default", None), [""; 0], "{code}");
        }
    }

    /// A trait that gives its function to a type of the standard library makes
    /// a call through that type, or the trait, one of the project's.
    #[test]
    fn a_rust_call_through_the_type_a_trait_is_given_to_is_kept() {
        let user = (
            "src/user.rs",
            "use std::convert::From;\nuse std::io::Error as IoError;\nuse std::path::PathBuf;\nuse regex::Error;\nfn f() {\n    From::from(1);\n    IoError::from(1);\n    PathBuf::from(1);\n    Error::from(1);\n}\n",
        );
        let away = |owner: &str| {
            let code = format!("{owner} {{\n    fn from(_: E) -> Self {{ todo!() }}\n}}\n");
            lead_away(&[CARGO, ("src/lib.rs", &code), user], "from", None)
        };
        let to_error = [
            "impl From<E> for std::io::Error",
            "use std::io;\nimpl From<E> for io::Error",
            "use std::io::Error as Failure;\nimpl From<E> for Failure",
        ];
        for code in to_error {
            assert_eq!(away(code), ["src/user.rs:8"], "{code}");
        }
        let to_any = [
            "impl From<E> for Error",
            "use crate::Error;\nimpl From<E> for Error",
            "use regex::Error;\nimpl From<E> for Error",
            "type Failure = std::io::Error;\nimpl From<E> for Failure",
            "mod std { pub use crate::io; }\nimpl From<E> for std::io::Error",
            "impl From<E> for u8",
        ];
        for code in to_any {
            assert_eq!(away(code), [""; 0], "{code}");
        }
    }

    /// A bare call reaches what its name is bound to: by an import, or again
    /// by the file.
    #[test]
    fn a_bare_call_of_an_imported_name_leads_where_the_import_does() {
        let engine = "pub struct Engine;\nimpl Engine {\n    pub fn take(&self) -> u8 { 1 }\n}\n";
        let rust = [
            ("src/lib.rs", engine),
            (
                "src/a.rs",
                "use std::mem::take;\nfn f(e: &mut u8) {\n    take(e);\n}\n",
            ),
            (
                "src/b.rs",
                "use std::mem::take;\nfn f(e: &crate::Engine) {\n    let take = crate::Engine::take;\n    take(e);\n}\n",
            ),
            ("src/c.rs", "fn f() {\n    take();\n}\n"),
        ];
        assert_eq!(lead_away(&rust, "take", None), ["src/a.rs:3"]);
        let python = [
            (
                "cache.py",
                "class Cache:\n    def get(self, k):\n        return k\n",
            ),
            ("a.py", "from httpx import get\nget(1)\n"),
            (
                "b.py",
                "from httpx import get\nfrom cache import Cache\nget = Cache().get\nget(1)\n",
            ),
            (
                "c.py",
                "from httpx import get\nfrom cache import *\nget(1)\n",
            ),
            ("d.py", "def f():\n    return get(1)\n"),
        ];
        assert_eq!(lead_away(&python, "get", None), ["a.py:2"]);
    }

    /// A module by another name, by its dotted name and through one it holds,
    /// and a value a module holds, which can be of any type.
    #[test]
    fn a_python_call_through_another_projects_module_leads_away() {
        let files = [
            ("app/shape.py", "def array(x):\n    return x\n"),
            (
                "app/use.py",
                "import numpy as np\nimport os.path\nfrom flask import current\nfrom . import shape\nimport shared\n\
                 np.array(1)\nos.path.array(1)\nos.array(1)\ncurrent.array(1)\nshape.array(1)\nshared.array(1)\nnp.lib.array(1)\n",
            ),
            ("app/__init__.py", ""),
            (
                "libs/shared/src/shared/__init__.py",
                "from app.shape import array\n",
            ),
        ];
        assert_eq!(
            lead_away(&files, "array", None),
            ["app/use.py:6", "app/use.py:7"]
        );
    }

    /// Two imports in a `try` can lead to two places, and setuptools gives a
    /// package another directory.
    #[test]
    fn a_python_module_that_may_be_the_projects_is_kept() {
        let shape = ("lib/shape.py", "def array(x):\n    return x\n");
        let either = "try:\n    import fast as np\nexcept ImportError:\n    from lib import shape as np\nnp.array(1)\n";
        assert_eq!(
            lead_away(&[shape, ("use.py", either)], "array", None),
            [""; 0]
        );
        let renamed = [
            shape,
            ("setup.py", "setup(package_dir={\"mine\": \"lib\"})\n"),
            ("tests/use.py", "import mine\nmine.array(1)\n"),
        ];
        assert_eq!(lead_away(&renamed, "array", None), [""; 0]);
    }

    /// What a walk of a part of the tree does not come by, it cannot rule out.
    #[test]
    fn a_walk_of_some_files_rules_out_the_language_alone() {
        let files = [
            GO_MOD,
            (
                "a.go",
                "package app\n\nimport (\n\t\"errors\"\n\t\"github.com/x/y\"\n)\n\nfunc New() {}\n\nfunc a() {\n\terrors.New()\n\ty.New()\n}\n",
            ),
        ];
        assert_eq!(lead_away(&files, "New", None), ["a.go:11", "a.go:12"]);
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in files {
            std::fs::write(dir.path().join(path), text).unwrap();
        }
        let sought = Sought {
            names: &HashSet::from(["New".to_owned()]),
            known: &HashSet::new(),
            owners_of: &HashSet::new(),
            limits: None,
            defined_in: &HashMap::new(),
            before: None,
        };
        let walk = Walk {
            glob: Some("*.go"),
            ..Walk::new(dir.path(), WalkConfig::default())
        };
        let bloom = BloomFilterCache::new();
        let (walked, leads) = find_callers(sought, walk, &bloom, |sites, _| sites).unwrap();
        let sites = walked.per_file.into_iter().flatten();
        let away = sites.filter(|(name, lead, _)| leads.lead_away(name, lead));
        let lines: Vec<u32> = away.map(|(_, _, site)| site.line).collect();
        assert_eq!(lines, [11]);
    }

    /// Past its limit of calls a name is not looked for, and a file too large
    /// to read can give a type a function by a trait.
    #[test]
    fn what_the_walk_did_not_read_keeps_the_calls() {
        let file = (
            "a.go",
            "package app\n\nimport \"errors\"\n\nfunc New() {}\n\nfunc a() {\n\terrors.New()\n\tNew()\n}\n",
        );
        assert_eq!(lead_away(&[file], "New", None), ["a.go:8"]);
        let dir = tempfile::tempdir().unwrap();
        for n in 0..=ROUND {
            std::fs::write(dir.path().join(format!("{n}.go")), file.1).unwrap();
        }
        let sought = Sought {
            names: &HashSet::from(["New".to_owned()]),
            known: &HashSet::new(),
            owners_of: &HashSet::new(),
            limits: Some(&HashMap::from([("New".to_owned(), 1)])),
            defined_in: &HashMap::new(),
            before: None,
        };
        let walk = Walk::new(dir.path(), WalkConfig::default());
        let (walked, leads) =
            find_callers(sought, walk, &BloomFilterCache::new(), |sites, _| sites).unwrap();
        for (name, lead, _) in walked.per_file.into_iter().flatten() {
            assert!(!leads.lead_away(&name, &lead));
            assert_eq!(leads.is_unknown(&name, &lead), lead != Lead::Open);
        }

        let limit = usize::try_from(crate::source::MAX_FILE_SIZE).unwrap();
        let large = "impl Open for std::path::Path { fn open() {} }\n".repeat(limit / 40);
        let files = [
            ("src/lib.rs", "pub struct E;\nimpl E { fn open() {} }\n"),
            (
                "src/a.rs",
                "use std::path::Path;\nfn f() { Path::open(); }\n",
            ),
            ("src/large.rs", large.as_str()),
        ];
        assert_eq!(lead_away(&files[..2], "open", None), ["src/a.rs:2"]);
        assert_eq!(lead_away(&files, "open", None), [""; 0]);
    }

    /// The calls are all that is known of a name nothing defines.
    #[test]
    fn a_name_the_project_does_not_define_keeps_its_calls() {
        let files = [
            GO_MOD,
            (
                "a.go",
                "package app\n\nimport \"os\"\n\nfunc a() { os.Getenv(\"x\") }\n",
            ),
        ];
        assert_eq!(lead_away(&files, "Getenv", None), [""; 0]);
        // An import gives the name to a file, and defines nothing.
        let user = (
            "a.test.js",
            "var assert = require('node:assert');\nassert(true);\n",
        );
        let other = ("b.test.js", user.1);
        assert_eq!(lead_away(&[user, other], "assert", None), [""; 0]);
        let target = Some("a.test.js");
        assert_eq!(lead_away(&[user, other], "assert", target), [""; 0]);
        let own = ("own.js", "export function assert(x) {}\n");
        assert_eq!(lead_away(&[user, own], "assert", None), ["a.test.js:2"]);
    }

    /// A module of the project that defines the name leads there, unless it
    /// can pass on another file's.
    #[test]
    fn a_call_through_another_file_of_the_project_leads_away_from_a_definition() {
        let target = ("t.py", "def get():\n    pass\n");
        let user = ("use.py", "from a import get\nget()\n");
        let cases = [
            ("def get():\n    pass\n", true),
            ("from t import get\ndef get():\n    pass\n", false),
            ("from t import get\n", false),
            ("import t\ndef get():\n    pass\nget = t.get\n", false),
        ];
        for (code, leads_away) in cases {
            let found = lead_away(&[target, ("a.py", code), user], "get", Some("t.py"));
            assert_eq!(!found.is_empty(), leads_away, "{code}");
        }
        let files = [
            target,
            ("a.py", "def get():\n    pass\n"),
            ("use.py", "import a\na.get()\n"),
            ("patch.py", "import a\nimport t\na.get = t.get\n"),
        ];
        let found = lead_away(&files[..3], "get", Some("t.py"));
        assert_eq!(found, ["use.py:2"]);
        assert_eq!(lead_away(&files, "get", Some("t.py")), [""; 0]);
        // A trait's function is that of every type it is given to.
        let files = [
            ("src/a.rs", "pub trait Make { fn make() {} }\n"),
            (
                "src/b.rs",
                "use crate::a::Make;\npub struct B;\nimpl Make for B { fn make() {} }\n",
            ),
            (
                "src/user.rs",
                "use crate::a::Make;\nfn f() { Make::make(); }\n",
            ),
        ];
        assert_eq!(lead_away(&files, "make", Some("src/b.rs")), [""; 0]);
        let target = ("t.js", "export function get() {}\n");
        let user = ("use.js", "import { get } from './a';\nget();\n");
        let cases = [
            ("export function get() {}\n", true),
            ("export const get = () => {};\n", false),
            (
                "import * as t from './t';\nfunction get() {}\nconst g = t.get;\nexport { g as get };\n",
                false,
            ),
        ];
        for (code, leads_away) in cases {
            let found = lead_away(&[target, ("a.js", code), user], "get", Some("t.js"));
            assert_eq!(!found.is_empty(), leads_away, "{code}");
        }
    }

    /// No import of these languages says surely whose code it names, so each
    /// call is kept: a method of an extension, of a class opened again, of a
    /// package's class, and one by an alias.
    #[test]
    fn a_language_whose_imports_do_not_say_keeps_every_call() {
        let cases = [
            (
                "open",
                ("a.kt", "package a\n\nfun java.nio.file.Path.open() = 1\n"),
                (
                    "b.kt",
                    "package b\n\nimport java.nio.file.Path\nimport a.open\n\nfun f(p: Path) {\n    p.open()\n    Path.open()\n}\n",
                ),
            ),
            (
                "open",
                (
                    "a.swift",
                    "import Foundation\nextension URL { static func open() {} }\n",
                ),
                (
                    "b.swift",
                    "import Foundation\nfunc f(u: URL) { URL.open(); u.open() }\n",
                ),
            ),
            (
                "open",
                (
                    "a.rb",
                    "require 'json'\nmodule JSON\n  def self.open\n  end\nend\n",
                ),
                ("b.rb", "require 'json'\nJSON.open()\n"),
            ),
            (
                "open",
                (
                    "a.js",
                    "const lib = require('lib');\nlib.prototype.open = function () {};\n",
                ),
                ("b.js", "const lib = require('lib');\nlib.open();\n"),
            ),
            (
                "run",
                (
                    "Engine.java",
                    "class Engine {\n  static void run() {}\n  void go(Engine e) { run(); e.run(); this.run(); }\n}\n",
                ),
                (
                    "Use.java",
                    "import x.Engine;\nclass Use { void f() { Engine.run(); } }\n",
                ),
            ),
            (
                "show",
                (
                    "order.ex",
                    "defmodule Shop.Order do\n  def show(id), do: id\nend\n",
                ),
                (
                    "web.ex",
                    "defmodule Web do\n  alias Shop.Order\n  alias Other.Repo\n  def page(id) do\n    Order.show(id)\n    Repo.show(id)\n  end\nend\n",
                ),
            ),
            (
                "run",
                (
                    "e.php",
                    "<?php\nclass Engine {\n  static function run() {}\n}\n",
                ),
                ("f.php", "<?php\nuse Lib\\Engine;\nEngine::run();\n"),
            ),
            (
                "Run",
                ("E.cs", "class Engine { public static void Run() {} }\n"),
                (
                    "F.cs",
                    "using Engine = Other.Engine;\nclass F { void G() { Engine.Run(); } }\n",
                ),
            ),
            (
                "run",
                ("E.scala", "object Engine { def run() = 1 }\n"),
                (
                    "F.scala",
                    "import x.Engine\nobject F { val a = Engine.run() }\n",
                ),
            ),
        ];
        for (name, target, user) in cases {
            let files = [target, user];
            assert_eq!(lead_away(&files, name, None), [""; 0], "{}", target.0);
            assert_eq!(
                lead_away(&files, name, Some(target.0)),
                [""; 0],
                "{}",
                target.0
            );
        }
    }

    /// Each name maps to the types whose definitions of it a caller label
    /// would name. A plain function of the same name adds no type, and
    /// neither does a trait method declared without a body.
    #[test]
    fn the_caller_walk_lists_the_types_that_define_a_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("m.rs"),
            "struct A;\nstruct B;\nimpl A { fn new() -> A { A } }\n\
             impl B { fn new() -> B { B } fn only() {} }\nfn new() {}\nfn free() {}\n\
             trait Run { fn only(&self); }\n",
        )
        .unwrap();
        let names: HashSet<String> = ["new", "only", "free"].map(String::from).into();
        let sought = Sought {
            names: &names,
            known: &HashSet::new(),
            owners_of: &names,
            limits: None,
            defined_in: &HashMap::new(),
            before: None,
        };
        let walk = Walk::new(dir.path(), WalkConfig::default());
        let (walked, _) =
            find_callers(sought, walk, &BloomFilterCache::new(), |_, owners| owners).unwrap();
        let mut owners: HashMap<String, BTreeSet<String>> = HashMap::new();
        for (name, owner) in walked.per_file.into_iter().flatten() {
            owners.entry(name).or_default().insert(owner);
        }
        let of = |n: &str| owners.get(n).map(|o| o.iter().cloned().collect::<Vec<_>>());
        assert_eq!(of("new"), Some(vec!["A".to_string(), "B".to_string()]));
        assert_eq!(of("only"), Some(vec!["B".to_string()]));
        assert_eq!(of("free"), None);
    }

    /// What is known of a definition leaves out the calls that cannot mean it:
    /// those of a language that calls none of its own, and, for a type, those
    /// on a value, which call a member of that name.
    #[test]
    fn a_call_that_cannot_mean_what_is_known_is_left_out() {
        let dir = tempfile::tempdir().unwrap();
        for (file, text) in [
            ("a.rb", "data()\nx.data()\n"),
            (
                "b.ex",
                "defmodule M do\n  def data(), do: 1\n  def go(), do: data()\nend\n",
            ),
            ("c.c", "int c() { return data(); }\n"),
            ("d.cpp", "void d(V v) { data(1); v.data(); a::data(1); }\n"),
            (
                "e.py",
                "import lib\nlib.data()\nx.data()\nOuter.data()\nself.data()\n",
            ),
        ] {
            std::fs::write(dir.path().join(file), text).unwrap();
        }
        let calls = |lang, is_type| {
            let path = SymbolPath {
                owner: Some("m.Outer".to_owned()),
                name: "data".to_owned(),
            };
            let known = Callable {
                path,
                lang,
                is_type,
            };
            let names = HashSet::from(["data".to_owned()]);
            let sought = Sought {
                names: &names,
                known: &HashSet::from([known]),
                owners_of: &names,
                limits: None,
                defined_in: &HashMap::new(),
                before: None,
            };
            let walk = Walk::new(dir.path(), WalkConfig::default());
            let bloom = BloomFilterCache::new();
            let (walked, _) = find_callers(sought, walk, &bloom, |sites, owners| {
                let file = |site: &CallerMatch| relative(&site.path, dir.path());
                let sites = sites.iter();
                let sites = sites.map(|(.., site)| format!("{}:{}", file(site), site.line));
                let owners = owners.into_iter().map(|(_, owner)| owner);
                sites.chain(owners).collect::<Vec<_>>()
            })
            .unwrap();
            walked.per_file.concat()
        };
        assert_eq!(calls(Lang::Ruby, false), ["a.rb:1", "a.rb:2"]);
        assert_eq!(calls(Lang::Elixir, false), ["b.ex:3", "M"]);
        let in_c = ["c.c:1", "d.cpp:1", "d.cpp:1", "d.cpp:1"];
        assert_eq!(calls(Lang::C, false), in_c);
        assert_eq!(calls(Lang::Cpp, true), in_c[..3]);
        assert_eq!(calls(Lang::Python, true), ["e.py:2", "e.py:4"]);
    }
}

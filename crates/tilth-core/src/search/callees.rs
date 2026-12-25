//! What a definition calls: each call inside it, tied to the definitions
//! it can mean by how it is written. A call on a value is tied by its name
//! alone, and marked so.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use tree_sitter::Node;

use super::callee_query::each_callee;
use super::deps::read_code;
use super::deps::taken::{Files, Held, Place, User, Uses, Word, passed_on};
use super::form::Form;
use super::scope::{is_own, is_word_char, owners_around, receiver};
use crate::bloom::BloomFilterCache;
use crate::imports::written_out;
use crate::lang::definitions::Thing;
use crate::lang::import_rules::Binding;
use crate::lang::table::spec;
use crate::lines::{LineRange, line_of};
use crate::manifests::Manifests;
use crate::outline::outline_entries;
use crate::parsed::Parsed;
use crate::source::mentions;
use crate::types::OutlineEntry;

/// A resolved callee: a function/method called from within an expanded definition.
#[derive(Debug, Clone)]
pub struct ResolvedCallee {
    /// The name it is called by.
    pub name: String,
    /// The file that defines it.
    pub file: PathBuf,
    /// The lines of its definition.
    pub lines: LineRange,
    /// Its outline entry's signature.
    pub signature: Option<String>,
    /// It is called on a value whose type nothing here tells, and is the only
    /// member of that name in reach.
    pub by_name: bool,
}

/// A resolved callee with its own callees (2nd hop).
#[derive(Debug, Clone)]
pub struct ResolvedCalleeNode {
    /// The callee.
    pub callee: ResolvedCallee,
    /// 2nd-hop callees resolved from within this callee's body, as many as
    /// the shared budget had left.
    pub children: Vec<ResolvedCallee>,
    /// How many 2nd-hop callees this callee has. More than `children.len()`
    /// when the budget cut some.
    pub children_found: usize,
}

/// What a definition calls.
#[derive(Debug, Default)]
pub struct Callees {
    /// The definitions its calls can mean, in the order of their lines: those
    /// of its own file first, then those of the files it imports, in the order
    /// of the imports, and those found by name last.
    pub resolved: Vec<ResolvedCallee>,
    /// How many of the called names are left out, as only members have them
    /// that such a call seldom means.
    pub by_name_only: usize,
    /// The called names that nothing in reach defines, sorted.
    pub unresolved: Vec<String>,
}

/// A call, as the code writes it.
pub(super) struct Call<'t> {
    /// The called name.
    node: Node<'t>,
    name: &'t str,
    through: Through<'t>,
    form: Form,
}

/// What a call is written through.
enum Through<'t> {
    /// `run()`.
    Nothing,
    /// The object or the type the call is in: `self.run()`, `Self::new()`.
    Own,
    /// A path of names: `lib.run()`, `Till::open()`.
    Path {
        start: Node<'t>,
        names: Vec<&'t str>,
        /// What parts the called name from them is `::`, or PHP's `\`.
        is_scoped: bool,
    },
    /// Any other value: `make().run()`.
    Value,
}

impl<'t> Call<'t> {
    /// The call of the name at `node` of `parsed`.
    pub(super) fn at(node: Node<'t>, parsed: &'t Parsed) -> Self {
        Self {
            node,
            name: &parsed.text()[node.byte_range()],
            through: through(node, parsed),
            form: Form::of(node, parsed),
        }
    }

    /// Whether what parts the called name from what it is called on is `::`.
    pub(super) fn is_scoped(&self) -> bool {
        matches!(self.through, Through::Path { is_scoped, .. } if is_scoped)
    }

    /// The path of names it is written as.
    pub(super) fn word(&self) -> Option<Word<'t>> {
        let (node, mut path) = match &self.through {
            Through::Nothing => (self.node, Vec::new()),
            Through::Path { start, names, .. } => (*start, names.clone()),
            Through::Own | Through::Value => return None,
        };
        path.push(self.name);
        Some(Word { node, path })
    }
}

/// The calls on the lines of `range` in `parsed`, each way of
/// writing one once, in the order of the names.
fn calls(parsed: &Parsed, range: LineRange) -> Vec<Call<'_>> {
    let text = parsed.text();
    let mut seen = HashSet::new();
    let mut calls = Vec::new();
    each_callee(parsed, Some(range), |node, name| {
        let way = (name, receiver_of(node, text));
        if !seen.contains(&way) && spec(parsed.lang()).is_call(&node, text) {
            seen.insert(way);
            calls.push(Call::at(node, parsed));
        }
    });
    calls.sort_by_key(|call| call.name);
    calls
}

/// The text the call of `callee` is written through.
fn receiver_of<'t>(callee: Node, text: &'t str) -> Option<&'t str> {
    receiver(callee, text).filter(|receiver| !receiver.is_empty())
}

/// What the call of `callee` is written through.
fn through<'t>(callee: Node<'t>, parsed: &'t Parsed) -> Through<'t> {
    let text = parsed.text();
    let Some(receiver) = receiver_of(callee, text) else {
        return Through::Nothing;
    };
    if is_own(receiver, callee, parsed) {
        return Through::Own;
    }
    // Kotlin's `this@Till` and Java's `Till.this` name the type they are of.
    let outer = receiver.strip_prefix("this@");
    let outer = outer.or_else(|| receiver.strip_suffix(".this"));
    let receiver = outer.unwrap_or(receiver);
    let before = text[..callee.start_byte()].trim_end();
    let on_value = before.ends_with("->")
        || (spec(parsed.lang()).call_forms.dot_follows_value && before.ends_with('.'));
    let is_path = |c| is_word_char(c) || c.is_whitespace() || matches!(c, '.' | ':' | '\\');
    if on_value || !receiver.chars().all(is_path) {
        return Through::Value;
    }
    let names = receiver.split(|c| !is_word_char(c));
    let names: Vec<&str> = names.filter(|name| !name.is_empty()).collect();
    let Some(first) = names.first() else {
        return Through::Nothing;
    };
    parsed
        .node_of(first)
        .map_or(Through::Value, |start| Through::Path {
            start,
            names,
            is_scoped: before.ends_with("::") || before.ends_with('\\'),
        })
}

/// What the calls on some lines of a file can reach.
struct Reach<'r, 't> {
    path: &'r Path,
    source: &'t Parsed,
    text: Vec<&'t str>,
    lines: LineRange,
    manifests: &'r Manifests,
    user: &'r User<'t>,
    uses: &'r Uses<'r>,
    /// The names its imports bind.
    bound: HashSet<&'r str>,
    /// Those of `bound` that stand for what is not in the project.
    foreign: HashSet<&'r str>,
    /// The files each of `uses.local` leads to.
    imported: Vec<Files<'r>>,
    /// The other files of its package, where that needs no import.
    beside: Files<'r>,
}

/// Which of the files in reach a definition is in, the nearest first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum FoundIn {
    /// The file of the call.
    Own,
    /// What the import at this place among `Uses::local` leads to.
    Imported(usize),
    /// Another file of the package.
    Beside,
}

/// Definitions of the name of `call` in one file, which the call can mean.
struct Found<'r> {
    within: FoundIn,
    path: &'r Path,
    parsed: &'r Parsed,
    name: &'r str,
    places: Vec<&'r Place>,
    by_name: bool,
}

/// What the name alone says of a call.
enum ByName<'r> {
    /// One type in reach has a member the call can mean.
    One(Found<'r>),
    /// The call more often means none of the members in reach than one.
    Unclear,
    Nothing,
}

impl<'r, 't: 'r> Reach<'r, 't> {
    /// The definitions `call` means by how it is written.
    fn meant(&'r self, call: &Call<'t>) -> Option<Found<'r>> {
        let own = self.own(call);
        if !own.is_empty() {
            return Some(self.found(call, FoundIn::Own, own, false));
        }
        if let Some(word) = call.word() {
            for (at, (taken, files)) in self.uses.local.iter().zip(&self.imported).enumerate() {
                let bindings = taken.bindings.iter();
                let reached =
                    bindings.filter_map(|binding| self.user.reached(&word, binding, files));
                let reached = reached
                    .flatten()
                    .filter(|place| call.form.can_mean(place.thing));
                let reached: Vec<&Place> = reached.collect();
                if !reached.is_empty() {
                    return Some(self.found(call, FoundIn::Imported(at), reached, false));
                }
            }
        }
        let beside = self.of_package(call);
        (!beside.is_empty()).then(|| self.found(call, FoundIn::Beside, beside, false))
    }

    /// The definition `call` means that a file it imports only passes on.
    fn passed_on(&self, call: &Call<'t>) -> Option<(FoundIn, ResolvedCallee)> {
        let word = call.word()?;
        self.uses.local.iter().enumerate().find_map(|(at, taken)| {
            let mut bindings = taken.bindings.iter();
            let (file, line) = bindings
                .find_map(|binding| passed_on(&word, binding, &taken.files, self.manifests))?;
            let entries = outline_entries(&read_code(&file)?);
            Some((
                FoundIn::Imported(at),
                row(&entries, &file, call.name, &[LineRange::one(line)], false),
            ))
        })
    }

    /// Those of its own file.
    fn own(&'r self, call: &Call<'t>) -> Vec<&'r Place> {
        let own = self.user.own();
        let places = own.places(call.name).iter();
        let places = places.filter(|place| call.form.can_mean(place.thing));
        match &call.through {
            Through::Nothing => self.own_by_bare_name(call, &places.collect::<Vec<_>>()),
            Through::Own => {
                let holder = self.holder(call);
                let is_member =
                    |place: &&Place| holder.is_some() && place.held.by() == holder.as_deref();
                places.filter(is_member).collect()
            }
            Through::Path {
                names, is_scoped, ..
            } => {
                if *is_scoped && matches!(names[0], "self" | "super") {
                    return places
                        .filter(|place| self.leads_from_here(call, names, place))
                        .collect();
                }
                let (head, last) = (names[0], names.last().copied());
                let is_known = own.names(head) || own.holds(head);
                if self.foreign.contains(head) && !own.names(head) {
                    return Vec::new();
                }
                // `crate::shop::open()` in `shop.rs`.
                let is_own_module = *is_scoped && {
                    let module = spec(self.source.lang()).imports.module_name;
                    module(self.path, self.manifests).as_deref() == last
                };
                let is_led_to = |place: &&Place| {
                    (is_known && place.held.by() == last)
                        || (is_own_module && matches!(place.held, Held::Alone(None)))
                };
                places.filter(is_led_to).collect()
            }
            Through::Value => Vec::new(),
        }
    }

    /// Whether a path of `names` that starts at the module around `call`, as
    /// Rust's `super::Till` does, leads to what holds `place`.
    fn leads_from_here(&self, call: &Call<'t>, names: &[&str], place: &Place) -> bool {
        let mut modules = self.owners(call);
        modules.retain(|owner| self.user.own().is_module(owner));
        let up = names.iter().take_while(|name| **name == "super").count();
        let holder = match names[names.len() - 1] {
            "self" | "super" => modules.get(up).map(String::as_str),
            holder => Some(holder),
        };
        up <= modules.len() && place.held.by() == holder && place.held != Held::Type(None)
    }

    /// Those of `places`, the definitions of its name in its own file, that a
    /// call by its bare name means: a member of a type around it in a language
    /// that calls one so, or what stands in the nearest module around it.
    fn own_by_bare_name(&self, call: &Call<'t>, places: &[&'r Place]) -> Vec<&'r Place> {
        let owners = self.owners(call);
        if spec(self.source.lang()).call_forms.members_bare {
            let members = owners.iter().map(|owner| {
                let held_by =
                    |place: &&&Place| matches!(&place.held, Held::Type(Some(by)) if by == owner);
                places.iter().filter(held_by).copied().collect::<Vec<_>>()
            });
            if let Some(members) = members.into_iter().find(|members| !members.is_empty()) {
                return members;
            }
        }
        let alone = places
            .iter()
            .filter(|place| matches!(place.held, Held::Alone(_)));
        // How far out the module is that holds it, if the call is in it. What
        // is there to be called on a value comes last.
        let distance = |place: &Place| {
            let out = match place.held.by() {
                Some(module) => owners.iter().position(|owner| owner == module)?,
                None => owners.len(),
            };
            Some((place.extends.is_some(), out))
        };
        let nearest = alone.clone().filter_map(|place| distance(place)).min();
        // An import can bring in what a module of the same file holds.
        let is_brought_in = || self.bound.contains(call.name) || self.takes_all();
        let is_meant = |place: &&&Place| {
            nearest.map_or_else(is_brought_in, |nearest| distance(place) == Some(nearest))
        };
        alone.filter(is_meant).copied().collect()
    }

    /// Those of the other files of its package.
    fn of_package(&'r self, call: &Call<'t>) -> Vec<&'r Place> {
        let holder = match &call.through {
            Through::Nothing => None,
            Through::Own => match self.holder(call) {
                Some(holder) => Some(holder),
                None => return Vec::new(),
            },
            Through::Path { names, .. } if names.len() == 1 && !self.bound.contains(names[0]) => {
                Some(names[0].to_owned())
            }
            Through::Path { .. } | Through::Value => return Vec::new(),
        };
        let places = self.beside.defined().places(call.name).iter();
        let places = places.filter(|place| call.form.can_mean(place.thing));
        places
            .filter(|place| place.is_held_by(holder.as_deref()))
            .collect()
    }

    /// What the name of `call` says, where nothing in reach is what it means
    /// by how it is written.
    fn by_name(&'r self, call: &Call<'t>) -> ByName<'r> {
        let forms = &spec(self.source.lang()).call_forms;
        let (is_scoped, head, last) = match &call.through {
            Through::Path {
                names, is_scoped, ..
            } => (*is_scoped, Some(names[0]), names.last().copied()),
            _ => (false, None, None),
        };
        let is_on_own = matches!(call.through, Through::Own);
        // The type a definition is called on, if its name can be all that ties
        // the call to it.
        let called_on = |place: &'r Place| -> Option<Option<&'r str>> {
            match &place.held {
                _ if call.form.is_macro() => (place.thing == Thing::Macro).then_some(None),
                Held::Alone(None) if forms.macros_open_scopes && (is_scoped || is_on_own) => {
                    Some(None)
                }
                _ if is_scoped => None,
                _ if place.thing == Thing::Field && !place.is_outlined => None,
                _ if place.extends.is_some() => Some(place.extends.as_deref()),
                Held::Type(by) => Some(by.as_deref()),
                // An object is called by its own name.
                Held::Object(by) => {
                    let is_it = by
                        .as_deref()
                        .zip(last)
                        .is_none_or(|(by, last)| by.eq_ignore_ascii_case(last));
                    is_it.then_some(by.as_deref())
                }
                Held::Alone(_) => None,
            }
        };
        let is_other = head.is_some_and(|head| self.bound.contains(head))
            || (matches!(call.through, Through::Nothing)
                && !forms.members_bare
                && !call.form.is_macro());
        if is_other {
            return ByName::Nothing;
        }
        let imported = self.imported.iter().enumerate();
        let in_reach = std::iter::once((FoundIn::Own, self.user.own()))
            .chain(imported.map(|(at, files)| (FoundIn::Imported(at), files.defined())))
            .chain([(FoundIn::Beside, self.beside.defined())]);
        let members = in_reach.flat_map(|(within, defined)| {
            let places = defined.places(call.name).iter();
            places.filter_map(move |place| Some((within, place, called_on(place)?)))
        });
        let mut members: Vec<(FoundIn, &Place, Option<&str>)> = members.collect();
        if members.is_empty() {
            return ByName::Nothing;
        }
        let is_on_value =
            matches!(call.through, Through::Path { .. } | Through::Value) && !is_scoped;
        if is_on_value {
            self.leave_out_own_type(call, &mut members);
        }
        // A call runs a body. What a type with a base does, the other types of
        // the base do too, so the code around the call has to name one.
        let has_body = |place: &Place| place.thing != Thing::Signature;
        let may_be_another = |(_, place, on): &(FoundIn, &Place, Option<&str>)| {
            (place.has_base || !has_body(place))
                && place.extends.is_none()
                && !on.is_some_and(|on| self.is_named_around(on))
        };
        if is_on_value
            && members.iter().any(|(_, place, _)| has_body(place))
            && members.iter().all(may_be_another)
        {
            return ByName::Unclear;
        }
        if !are_of_one_type(&members) && members.iter().any(|(_, place, _)| has_body(place)) {
            members.retain(|(_, place, _)| has_body(place));
        }
        // The file may name only one of the types.
        let text = self.source.text().as_bytes();
        let is_named = |on: Option<&str>| on.is_some_and(|on| mentions(text, on));
        if !are_of_one_type(&members) && members.iter().any(|(.., on)| is_named(*on)) {
            members.retain(|(.., on)| is_named(*on));
        }
        match members.first() {
            Some(&(within, ..)) if are_of_one_type(&members) => {
                let places = members.iter().filter(|(of, ..)| *of == within);
                let places = places.map(|(_, place, _)| *place).collect();
                ByName::One(self.found(call, within, places, true))
            }
            _ => ByName::Unclear,
        }
    }

    /// Leaves out the members of the type around `call`, on a value that is
    /// not known to be of it, unless the code around the call names the type:
    /// a member that calls its own name hands the call on to another type,
    /// and so does most of what is called on the fields of a value.
    fn leave_out_own_type(
        &self,
        call: &Call<'t>,
        members: &mut Vec<(FoundIn, &Place, Option<&str>)>,
    ) {
        let Some(own) = self.holder(call) else {
            return;
        };
        let line = line_of(call.node);
        let mut same = self.user.own().places(call.name).iter();
        let calls_itself =
            same.any(|place| place.held.by() == Some(&own) && place.lines.holds(line));
        let is_named = self.is_named_around(&own) || self.is_named_around("Self");
        if calls_itself || !is_named {
            members.retain(|(.., on)| *on != Some(&own));
        }
    }

    /// Whether the definition whose calls these are mentions `name`.
    fn is_named_around(&self, name: &str) -> bool {
        let mut around = self.lines.of(&self.text).iter();
        around.any(|line| mentions(line.as_bytes(), name))
    }

    /// The types and modules around `call`, the nearest first, each by the
    /// last of its names.
    fn owners(&self, call: &Call<'t>) -> Vec<String> {
        let last = |name: String| {
            let mut names = name.rsplit(|c| !is_word_char(c));
            names.find(|name| !name.is_empty()).map(str::to_owned)
        };
        let owners = owners_around(call.node, &self.text, self.source.lang());
        owners.filter_map(last).collect()
    }

    /// What holds the function around `call`: a type, a module, or the object
    /// it is set on.
    fn holder(&self, call: &Call<'t>) -> Option<String> {
        let owner = self.owners(call).into_iter().next();
        owner.or_else(|| {
            let line = line_of(call.node);
            self.user.own().holder_around(line).map(str::to_owned)
        })
    }

    /// Whether an import takes all the names of what it leads to.
    fn takes_all(&self) -> bool {
        let local = self.uses.local.iter().flat_map(|taken| &taken.bindings);
        let elsewhere = self
            .uses
            .elsewhere
            .iter()
            .flat_map(|import| &import.bindings);
        local
            .chain(elsewhere)
            .any(|binding| *binding == Binding::Glob)
    }

    /// The first of the files that `within` names with any of `places`, and
    /// those it has.
    fn found(
        &'r self,
        call: &Call<'t>,
        within: FoundIn,
        mut places: Vec<&'r Place>,
        by_name: bool,
    ) -> Found<'r> {
        let file = places.iter().map(|place| place.file).min().unwrap_or(0);
        places.retain(|place| place.file == file);
        let read = |files: &'r Files<'r>| {
            let (path, parsed) = &files.read()[file];
            (*path, parsed)
        };
        let (path, parsed) = match within {
            FoundIn::Own => (self.path, self.source),
            FoundIn::Imported(at) => read(&self.imported[at]),
            FoundIn::Beside => read(&self.beside),
        };
        Found {
            within,
            path,
            parsed,
            name: call.name,
            places,
            by_name,
        }
    }
}

fn are_of_one_type(members: &[(FoundIn, &Place, Option<&str>)]) -> bool {
    members.windows(2).all(|pair| pair[0].2 == pair[1].2)
}

/// The definitions that the calls on the `lines` of `source`, the text of
/// `source_path`, can mean.
#[must_use]
pub fn resolve_callees(
    source_path: &Path,
    source: &Parsed,
    lines: LineRange,
    bloom: &BloomFilterCache,
) -> Callees {
    let calls = calls(source, lines);
    if calls.is_empty() {
        return Callees::default();
    }
    let manifests = Manifests::default();
    let user = User::new(source_path, source);
    let mut uses = user.uses(&manifests);
    let lang = source.lang();
    for word in calls.iter().filter_map(Call::word) {
        // A path that starts with a word of the language's own, such as
        // Rust's `crate`, needs no import.
        if word.path.len() > 1 {
            let written = written_out(word.node, source.text(), lang);
            let taken = written
                .iter()
                .flat_map(|path| path.takes(source_path, lang, &manifests));
            taken.for_each(|taken| uses.add(taken));
        }
    }

    let mut names: Vec<&str> = calls.iter().map(|call| call.name).collect();
    names.dedup();
    let local = uses.local.iter().flat_map(|taken| &taken.bindings);
    let foreign = uses.elsewhere.iter().flat_map(|import| &import.bindings);
    let foreign: HashSet<&str> = foreign.flat_map(bound_names).collect();
    let beside = user.beside();
    let mut package = Files::holding(&beside, &names, bloom);
    package.retain(|parsed| user.is_beside(parsed));
    let reach = Reach {
        path: source_path,
        source,
        text: source.lines(),
        lines,
        manifests: &manifests,
        user: &user,
        uses: &uses,
        bound: local
            .flat_map(bound_names)
            .chain(foreign.iter().copied())
            .collect(),
        foreign,
        imported: uses
            .local
            .iter()
            .map(|taken| Files::holding(&taken.files, &names, bloom))
            .collect(),
        beside: package,
    };
    let mut found = Vec::new();
    let mut passed_on = Vec::new();
    let mut unclear = HashSet::new();
    for call in &calls {
        if let Some(meant) = reach.meant(call) {
            found.push(meant);
        } else if let Some(row) = reach.passed_on(call) {
            passed_on.push(row);
        } else {
            match reach.by_name(call) {
                ByName::One(member) => found.push(member),
                ByName::Unclear => {
                    unclear.insert(call.name);
                }
                ByName::Nothing => {}
            }
        }
    }
    let mut rows = rows(&found);
    rows.extend(passed_on);
    rows.sort_by_key(|(within, row)| (row.by_name, *within, row.lines.first()));
    let mut seen = HashSet::new();
    let resolved = rows.into_iter().map(|(_, row)| row);
    let resolved = resolved.filter(|row| seen.insert((row.file.clone(), row.lines.first())));
    let resolved: Vec<ResolvedCallee> = resolved.collect();
    names.retain(|name| !resolved.iter().any(|row| row.name == *name));
    let (unclear, unresolved): (Vec<&str>, Vec<&str>) =
        names.into_iter().partition(|name| unclear.contains(name));
    Callees {
        resolved,
        by_name_only: unclear.len(),
        unresolved: unresolved.into_iter().map(str::to_owned).collect(),
    }
}

/// The names `binding` binds, or may: Go's `go-json` can be `json`.
fn bound_names(binding: &Binding) -> impl Iterator<Item = &str> {
    let names = binding.name().unwrap_or_default();
    names
        .split(|c| !is_word_char(c))
        .filter(|name| !name.is_empty())
}

/// The row of each of `found`, with which of the files in reach it is in.
fn rows(found: &[Found]) -> Vec<(FoundIn, ResolvedCallee)> {
    let mut outlines: HashMap<&Path, Vec<OutlineEntry>> = HashMap::new();
    let rows = found.iter().map(|found| {
        let outline = outlines.entry(found.path);
        let entries = outline.or_insert_with(|| outline_entries(found.parsed));
        let lines: Vec<LineRange> = found.places.iter().map(|place| place.lines).collect();
        let row = row(entries, found.path, found.name, &lines, found.by_name);
        (found.within, row)
    });
    rows.collect()
}

/// The row of what `file` defines as `name` on `lines`: the first of them with
/// a body, or else the first. `entries` is the outline of the file, which
/// leaves some definitions out.
fn row(
    entries: &[OutlineEntry],
    file: &Path,
    name: &str,
    lines: &[LineRange],
    by_name: bool,
) -> ResolvedCallee {
    fn entry_at<'e>(
        entries: &'e [OutlineEntry],
        name: &str,
        line: u32,
    ) -> Option<&'e OutlineEntry> {
        let around = entries.iter().filter(|e| e.lines().holds(line));
        around.into_iter().find_map(|entry| {
            let inner = entry_at(&entry.children, name, line);
            inner.or_else(|| entry.defines(name).then_some(entry))
        })
    }
    let mut lines = lines.to_vec();
    lines.sort_unstable();
    let listed: Vec<&OutlineEntry> = lines
        .iter()
        .filter_map(|lines| entry_at(entries, name, lines.first()))
        .collect();
    let entry = listed
        .iter()
        .find(|entry| !entry.bodiless)
        .or_else(|| listed.first());
    ResolvedCallee {
        name: name.to_owned(),
        file: file.to_owned(),
        lines: entry.map_or(lines[0], |entry| entry.lines()),
        signature: entry.and_then(|entry| entry.signature.clone()),
        by_name,
    }
}

/// The 2nd hop under each of `parents`: the callees its body calls.
///
/// `parents` are the callees the caller shows, in the order it shows them,
/// and `first_hop` is every callee the definition in `source`, the text of
/// `source_path`, calls; a parent in that file is read from `source`.
/// `budget` caps the 2nd-hop callees kept across all parents, in that order. Each parent still
/// resolves all of its own, so its node counts what the budget cut. A 2nd-hop
/// callee is left out when it is in `first_hop` or kept under an earlier
/// parent, which also stops cycles.
#[must_use]
pub fn resolve_second_hops(
    parents: Vec<ResolvedCallee>,
    first_hop: &[ResolvedCallee],
    (source_path, source): (&Path, &Parsed),
    bloom: &crate::bloom::BloomFilterCache,
    budget: usize,
) -> Vec<ResolvedCalleeNode> {
    let mut visited: HashSet<(PathBuf, u32)> = first_hop
        .iter()
        .map(|c| (c.file.clone(), c.lines.first()))
        .collect();
    let mut budget_remaining = budget;
    let mut nodes = Vec::with_capacity(parents.len());

    for parent in parents {
        let mut children = if parent.file == source_path {
            resolve_second_hop(&parent, source, bloom, &visited)
        } else {
            parse_file(&parent.file).map_or_else(Vec::new, |parsed| {
                resolve_second_hop(&parent, &parsed, bloom, &visited)
            })
        };
        let children_found = children.len();
        children.truncate(budget_remaining);
        budget_remaining -= children.len();
        visited.extend(children.iter().map(|c| (c.file.clone(), c.lines.first())));
        nodes.push(ResolvedCalleeNode {
            callee: parent,
            children,
            children_found,
        });
    }

    nodes
}

/// The code file at `path`, parsed. `None` when it cannot be read or is
/// not code with a grammar.
fn parse_file(path: &Path) -> Option<Parsed> {
    let content = crate::source::read_source(path).ok().flatten()?;
    let crate::types::FileType::Code(lang) =
        crate::lang::detect_file_type_with_content(path, &content)
    else {
        return None;
    };
    Parsed::new(content, lang)
}

/// Resolve 2nd-hop callees for a single parent callee, defined in `parsed`,
/// leaving out the parent itself and every callee already `visited`.
fn resolve_second_hop(
    parent: &ResolvedCallee,
    parsed: &Parsed,
    bloom: &crate::bloom::BloomFilterCache,
    visited: &HashSet<(PathBuf, u32)>,
) -> Vec<ResolvedCallee> {
    let mut resolved = resolve_callees(&parent.file, parsed, parent.lines, bloom).resolved;

    // Filter: skip self-recursive calls and already-visited callees
    resolved.retain(|c| {
        let key = (c.file.clone(), c.lines.first());
        // Skip if same definition as parent
        if c.file == parent.file && c.lines.first() == parent.lines.first() {
            return false;
        }
        // Skip if already visited (cycle detection)
        if visited.contains(&key) {
            return false;
        }
        true
    });

    resolved
}

#[cfg(test)]
mod tests;

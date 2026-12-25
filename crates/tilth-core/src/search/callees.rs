use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use streaming_iterator::StreamingIterator;
use tree_sitter::{Node, Point, QueryCursor};

use super::deps::read_code;
use super::deps::taken::{Files, Held, Place, User, Uses, Word, passed_on};
use super::scope::{is_own, is_word_char, owners_around, receiver};
use crate::imports::written_out;
use crate::index::bloom::BloomFilterCache;
use crate::lang::definitions::Thing;
use crate::lang::import_rules::Binding;
use crate::lang::outline_language;
use crate::lang::spec::LangSpec;
use crate::lang::table::spec;
use crate::lang::treesitter::compiled_query;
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
    /// The 1-based line its definition starts on.
    pub start_line: u32,
    /// The 1-based line its definition ends on, inclusive.
    pub end_line: u32,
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
        /// What parts the called name from them is `::`.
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

    fn is_macro(&self) -> bool {
        let parent = self.node.parent();
        parent.is_some_and(|parent| parent.kind() == "macro_invocation")
    }
}

/// The calls on the lines `start..=end` (1-based) of `parsed`, each way of
/// writing one once, in the order of the names.
fn calls(parsed: &Parsed, (start, end): (u32, u32)) -> Vec<Call<'_>> {
    let LangSpec {
        callee_query,
        callee_filter,
        is_callee_keyword,
        ..
    } = *spec(parsed.lang());
    let grammar = outline_language(parsed.lang());
    let query = grammar.zip(callee_query);
    let Some(query) = query.and_then(|(grammar, query)| compiled_query(&grammar, query)) else {
        return Vec::new();
    };
    let Some(callee) = query.capture_index_for_name("callee") else {
        return Vec::new();
    };

    let text = parsed.text();
    let row = |line: u32| Point::new(line.saturating_sub(1) as usize, 0);
    let mut cursor = QueryCursor::new();
    cursor.set_point_range(row(start)..row(end + 1));
    let mut matches = cursor.matches(query, parsed.root(), text.as_bytes());
    let mut seen = HashSet::new();
    let mut calls = Vec::new();
    while let Some(found) = matches.next() {
        for capture in found.captures().iter().filter(|c| c.index == callee) {
            let node = capture.node;
            let line = node.start_position().row as u32 + 1;
            let name = &text[node.byte_range()];
            if !(start..=end).contains(&line) || is_callee_keyword(name) {
                continue;
            }
            let way = (name, receiver_of(node, text));
            // Some patterns match more than a call (see `callee_filter`),
            // and the filter's look is not free (Ruby's walks back through
            // the scope).
            if !seen.contains(&way)
                && callee_filter.is_none_or(|is_call| is_call(&node, text.as_bytes()))
            {
                seen.insert(way);
                calls.push(Call::at(node, parsed));
            }
        }
    }
    calls.sort_by_key(|call| call.name);
    calls
}

/// The text the call of `callee` is written through.
fn receiver_of<'t>(callee: Node, text: &'t str) -> Option<&'t str> {
    // C#'s `lib.Run<int>()` has the name in a node of its own.
    let generic = callee.parent().filter(|p| p.kind() == "generic_name");
    receiver(generic.unwrap_or(callee), text).filter(|receiver| !receiver.is_empty())
}

/// What the call of `callee` is written through.
fn through<'t>(callee: Node<'t>, parsed: &'t Parsed) -> Through<'t> {
    let text = parsed.text();
    let Some(receiver) = receiver_of(callee, text) else {
        return Through::Nothing;
    };
    // Rust's `self::` is the module around the call.
    let is_module = receiver == "self"
        && callee
            .parent()
            .is_some_and(|path| path.kind() == "scoped_identifier");
    if !is_module && is_own(receiver, callee, text) {
        return Through::Own;
    }
    // Kotlin's `this@Till` and Java's `Till.this` name the type they are of.
    let outer = receiver.strip_prefix("this@");
    let outer = outer.or_else(|| receiver.strip_suffix(".this"));
    let receiver = outer.unwrap_or(receiver);
    let before = text[..callee.start_byte()].trim_end();
    let on_value = before.ends_with("->")
        || (spec(parsed.lang()).call_forms.dot_follows_value && before.ends_with('.'));
    let is_path = |c| is_word_char(c) || c.is_whitespace() || matches!(c, '.' | ':');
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
            is_scoped: before.ends_with("::"),
        })
}

/// What the calls on some lines of a file can reach.
struct Reach<'r, 't> {
    path: &'r Path,
    source: &'t Parsed,
    text: Vec<&'t str>,
    lines: (u32, u32),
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

/// Definitions of the name of `call` in one file, which the call can mean.
struct Found<'r> {
    /// Where the file stands among those in reach.
    unit: usize,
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
            return Some(self.found(call, 0, own, false));
        }
        if let Some(word) = call.word() {
            for (at, (taken, files)) in self.uses.local.iter().zip(&self.imported).enumerate() {
                let bindings = taken.bindings.iter();
                let reached =
                    bindings.filter_map(|binding| self.user.reached(&word, binding, files));
                let reached = reached.flatten().filter(|place| can_call(call, place));
                let reached: Vec<&Place> = reached.collect();
                if !reached.is_empty() {
                    return Some(self.found(call, at + 1, reached, false));
                }
            }
        }
        let beside = self.of_package(call);
        (!beside.is_empty()).then(|| self.found(call, self.imported.len() + 1, beside, false))
    }

    /// The definition `call` means that a file it imports only passes on.
    fn passed_on(&self, call: &Call<'t>) -> Option<(usize, ResolvedCallee)> {
        let word = call.word()?;
        self.uses.local.iter().enumerate().find_map(|(at, taken)| {
            let mut bindings = taken.bindings.iter();
            let (file, line) = bindings
                .find_map(|binding| passed_on(&word, binding, &taken.files, self.manifests))?;
            let entries = outline_entries(&read_code(&file)?);
            Some((
                at + 1,
                row(&entries, &file, call.name, &[(line, line)], false),
            ))
        })
    }

    /// Those of its own file.
    fn own(&'r self, call: &Call<'t>) -> Vec<&'r Place> {
        let own = self.user.own();
        let places = own.places(call.name).iter();
        let places = places.filter(|place| can_call(call, place));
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
        let places = places.filter(|place| can_call(call, place));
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
                _ if call.is_macro() => (place.thing == Thing::Macro).then_some(None),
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
                && !call.is_macro());
        if is_other {
            return ByName::Nothing;
        }
        let units = std::iter::once(self.user.own())
            .chain(self.imported.iter().map(Files::defined))
            .chain([self.beside.defined()]);
        let members = units.enumerate().flat_map(|(unit, defined)| {
            let places = defined.places(call.name).iter();
            places.filter_map(move |place| Some((unit, place, called_on(place)?)))
        });
        let mut members: Vec<(usize, &Place, Option<&str>)> = members.collect();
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
        let may_be_another = |(_, place, on): &(usize, &Place, Option<&str>)| {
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
            Some(&(unit, ..)) if are_of_one_type(&members) => {
                let places = members.iter().filter(|(of, ..)| *of == unit);
                let places = places.map(|(_, place, _)| *place).collect();
                ByName::One(self.found(call, unit, places, true))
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
        members: &mut Vec<(usize, &Place, Option<&str>)>,
    ) {
        let Some(own) = self.holder(call) else {
            return;
        };
        let line = call.node.start_position().row as u32 + 1;
        let mut same = self.user.own().places(call.name).iter();
        let calls_itself = same.any(|place| {
            place.held.by() == Some(&own) && (place.lines.0..=place.lines.1).contains(&line)
        });
        let is_named = self.is_named_around(&own) || self.is_named_around("Self");
        if calls_itself || !is_named {
            members.retain(|(.., on)| *on != Some(&own));
        }
    }

    /// Whether the definition whose calls these are mentions `name`.
    fn is_named_around(&self, name: &str) -> bool {
        let (start, end) = (self.lines.0 as usize - 1, self.lines.1 as usize);
        let mut around = self.text[start..end.min(self.text.len())].iter();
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
            let line = call.node.start_position().row as u32 + 1;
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

    /// The first file of `unit` with any of `places`, and those it has.
    fn found(
        &'r self,
        call: &Call<'t>,
        unit: usize,
        mut places: Vec<&'r Place>,
        by_name: bool,
    ) -> Found<'r> {
        let files = unit.checked_sub(1);
        let files = files.map(|at| self.imported.get(at).unwrap_or(&self.beside));
        let file = places.iter().map(|place| place.file).min().unwrap_or(0);
        places.retain(|place| place.file == file);
        let (path, parsed) = files.map_or((self.path, self.source), |files| {
            let (path, parsed) = &files.read()[file];
            (*path, parsed)
        });
        Found {
            unit,
            path,
            parsed,
            name: call.name,
            places,
            by_name,
        }
    }
}

/// A macro is called by a syntax of its own where Rust has one.
fn can_call(call: &Call, place: &Place) -> bool {
    !call.is_macro() || place.thing == Thing::Macro
}

fn are_of_one_type(members: &[(usize, &Place, Option<&str>)]) -> bool {
    members.windows(2).all(|pair| pair[0].2 == pair[1].2)
}

/// The definitions that the calls on the `lines` of `source`, the text of
/// `source_path`, can mean.
#[must_use]
pub fn resolve_callees(
    source_path: &Path,
    source: &Parsed,
    lines: (u32, u32),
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
    rows.sort_by_key(|(unit, row)| (row.by_name, *unit, row.start_line));
    let mut seen = HashSet::new();
    let resolved = rows.into_iter().map(|(_, row)| row);
    let resolved = resolved.filter(|row| seen.insert((row.file.clone(), row.start_line)));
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
    let names = match binding {
        Binding::Source { name } | Binding::Member { name, .. } => name.as_str(),
        Binding::Glob => "",
    };
    names
        .split(|c| !is_word_char(c))
        .filter(|name| !name.is_empty())
}

/// The row of each of `found`, with where its file stands among those in reach.
fn rows(found: &[Found]) -> Vec<(usize, ResolvedCallee)> {
    let mut outlines: HashMap<&Path, Vec<OutlineEntry>> = HashMap::new();
    let rows = found.iter().map(|found| {
        let outline = outlines.entry(found.path);
        let entries = outline.or_insert_with(|| outline_entries(found.parsed));
        let lines: Vec<(u32, u32)> = found.places.iter().map(|place| place.lines).collect();
        let row = row(entries, found.path, found.name, &lines, found.by_name);
        (found.unit, row)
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
    lines: &[(u32, u32)],
    by_name: bool,
) -> ResolvedCallee {
    fn entry_at<'e>(
        entries: &'e [OutlineEntry],
        name: &str,
        line: u32,
    ) -> Option<&'e OutlineEntry> {
        let around = entries
            .iter()
            .filter(|e| (e.start_line..=e.end_line).contains(&line));
        around.into_iter().find_map(|entry| {
            let inner = entry_at(&entry.children, name, line);
            inner.or_else(|| (entry.name == name).then_some(entry))
        })
    }
    let mut lines = lines.to_vec();
    lines.sort_unstable();
    let listed: Vec<&OutlineEntry> = lines
        .iter()
        .filter_map(|(start, _)| entry_at(entries, name, *start))
        .collect();
    let entry = listed
        .iter()
        .find(|entry| !entry.bodiless)
        .or_else(|| listed.first());
    let (start_line, end_line) = entry.map_or(lines[0], |entry| (entry.start_line, entry.end_line));
    ResolvedCallee {
        name: name.to_owned(),
        file: file.to_owned(),
        start_line,
        end_line,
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
    bloom: &crate::index::bloom::BloomFilterCache,
    budget: usize,
) -> Vec<ResolvedCalleeNode> {
    let mut visited: HashSet<(PathBuf, u32)> = first_hop
        .iter()
        .map(|c| (c.file.clone(), c.start_line))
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
        visited.extend(children.iter().map(|c| (c.file.clone(), c.start_line)));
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
    bloom: &crate::index::bloom::BloomFilterCache,
    visited: &HashSet<(PathBuf, u32)>,
) -> Vec<ResolvedCallee> {
    let lines = (parent.start_line, parent.end_line);
    let mut resolved = resolve_callees(&parent.file, parsed, lines, bloom).resolved;

    // Filter: skip self-recursive calls and already-visited callees
    resolved.retain(|c| {
        let key = (c.file.clone(), c.start_line);
        // Skip if same definition as parent
        if c.file == parent.file && c.start_line == parent.start_line {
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
mod tests {
    use super::*;
    use crate::parsed::parse;
    use crate::types::Lang;

    /// The names called on the lines of `range`, or in all of `parsed`.
    fn extract_callee_names(parsed: &Parsed, range: Option<(u32, u32)>) -> Vec<String> {
        let last = parsed.lines().len() as u32 + 1;
        let calls = calls(parsed, range.unwrap_or((1, last)));
        let mut names: Vec<String> = calls.iter().map(|call| call.name.to_owned()).collect();
        names.dedup();
        names
    }

    /// [`callees_of`] the function `run`.
    fn callees_of_run(files: &[(&str, &str)]) -> Vec<String> {
        callees_of("run", files)
    }

    /// The callees of `function` in the first of `files`, a row each as
    /// `name file:line`, with those found by name marked, then how many names
    /// are left out, and the names nothing defines.
    fn callees_of(function: &str, files: &[(&str, &str)]) -> Vec<String> {
        fn lines_of(function: &str, entries: &[OutlineEntry]) -> Option<(u32, u32)> {
            entries.iter().find_map(|entry| {
                if entry.name == function {
                    Some((entry.start_line, entry.end_line))
                } else {
                    lines_of(function, &entry.children)
                }
            })
        }
        let tmp = tempfile::tempdir().unwrap();
        for (path, text) in files {
            let path = tmp.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let path = tmp.path().join(files[0].0);
        let source = read_code(&path).unwrap();
        let lines = lines_of(function, &outline_entries(&source)).unwrap();
        let callees = resolve_callees(&path, &source, lines, &BloomFilterCache::new());
        let rows = callees.resolved.iter().map(|row| {
            let file = row.file.strip_prefix(tmp.path()).unwrap();
            let file = file.to_str().unwrap().replace('\\', "/");
            let mark = if row.by_name { " by name" } else { "" };
            format!("{} {file}:{}{mark}", row.name, row.start_line)
        });
        let left_out = callees.by_name_only;
        let left_out = (left_out > 0).then(|| format!("{left_out} left out"));
        let unresolved = callees.unresolved.iter();
        let unresolved = unresolved.map(|name| format!("{name} extern"));
        rows.chain(left_out).chain(unresolved).collect()
    }

    /// `c.writer.Header().Set()` and `engine.pool.Get()` are on values of no
    /// type here (#514), which only their marks can say: one type that the file
    /// names has members of the names.
    #[test]
    fn a_go_call_is_tied_to_what_it_can_mean() {
        let files = [
            (
                "engine.go",
                r#"package shop

import (
	"net/http"

	"example.com/shop/tax"
)

type Engine struct{ pool sync.Pool }

func (engine *Engine) run(w http.ResponseWriter) {
	c := engine.pool.Get().(*Context)
	c.writer.Header().Set("Allow", "GET")
	c.reset()
	engine.serve(c)
	engine.close()
	helper(tax.Rate())
	http.Error(w)
}

func (engine *Engine) serve(c *Context) {}
func serve() {}
"#,
            ),
            (
                "context.go",
                "package shop\n\ntype Context struct{}\n\nfunc (c *Context) Set(k, v any) {}\nfunc (c *Context) Get(k any) any { return nil }\nfunc (c *Context) reset() {}\nfunc (c *Context) Error() {}\nfunc (c *Context) Rate() {}\nfunc (c *Context) helper() {}\n",
            ),
            (
                "params.go",
                "package shop\n\nfunc (p Params) Get(k string) string { return \"\" }\nfunc (p Params) Set(k string) {}\nfunc (e *Engine) close() {}\nfunc close() {}\nfunc helper(rate int) {}\ntype Context_ struct{}\ntype Params []string\n",
            ),
            (
                "other_test.go",
                "package shop\n\nfunc helper(rate int) {}\n",
            ),
            ("go.mod", "module example.com/shop\n"),
            (
                "tax/tax.go",
                "package tax\n\nfunc Rate() int { return 1 }\n",
            ),
        ];
        assert_eq!(
            callees_of_run(&files),
            [
                "serve engine.go:21",
                "Rate tax/tax.go:3",
                "close params.go:5",
                "helper params.go:7",
                "Set context.go:5 by name",
                "Get context.go:6 by name",
                "reset context.go:7 by name",
                "Error extern",
                "Header extern"
            ]
        );
    }

    /// `other.rs`, which the file declares, defines a function for the macro
    /// `format!` and for `Vec::new` and `all.len()` (#314).
    #[test]
    fn a_rust_call_is_tied_to_what_it_can_mean() {
        let files = [
            (
                "src/main.rs",
                r#"mod other;
mod shop;
use other::weigh;
use shop::{pay, Till};
struct App;
impl App {
    fn run(&self, till: Till) {
        let all: Vec<String> = Vec::new();
        format!("{}", all.len());
        self.start(weigh());
        Self::new();
        start();
        shop::close(Till::open());
        till.ring();
        crate::other::tax();
        std::mem::drop(till);
        all.push(1);
        pay();
        ring!();
    }
    fn start(&self) {}
    fn new() {}
}
fn start() {}
macro_rules! ring { () => {} }
"#,
            ),
            (
                "src/other.rs",
                "pub fn format() {}\npub fn len() {}\npub fn new() {}\npub fn drop() {}\npub fn weigh() {}\npub fn tax() {}\npub struct Stack;\nimpl Stack {\n    fn push(&self) {}\n    fn new() {}\n}\n",
            ),
            (
                "src/shop.rs",
                "pub struct Till;\nimpl Till {\n    pub fn open() {}\n    pub fn ring(&self) {}\n    fn pay() {}\n}\npub fn close() {}\npub fn open() {}\npub fn pay() {}\nstruct Heap;\nimpl Heap {\n    fn push(&self) {}\n}\n",
            ),
        ];
        assert_eq!(
            callees_of_run(&files),
            [
                "start src/main.rs:21",
                "new src/main.rs:22",
                "start src/main.rs:24",
                "ring src/main.rs:25",
                "weigh src/other.rs:5",
                "tax src/other.rs:6",
                "open src/shop.rs:3",
                "close src/shop.rs:7",
                "pay src/shop.rs:9",
                "ring src/shop.rs:4 by name",
                "1 left out",
                "drop extern",
                "format extern",
                "len extern"
            ]
        );
    }

    #[test]
    fn a_python_call_is_tied_to_what_it_can_mean() {
        let files = [
            (
                "main.py",
                r"import json
import view
from lib import Till, weigh as size
from shop import pay

class App(Base):
    def run(self, till: Till):
        self.start(size())
        self.stop()
        super().run()
        view.render(Till.open())
        till.ring()
        json.dumps(till)
        pay()
        start()
        print(till.name.get())
        till.send()

    def start(self): pass

class Base:
    def run(self): pass
    def stop(self): pass

def start(): pass
",
            ),
            (
                "view.py",
                "def render(): pass\ndef print(): pass\ndef dumps(): pass\ndef get(): pass\n",
            ),
            (
                "shop.py",
                "class Shop:\n    def pay(self): pass\n    def send(self): pass\n\ndef pay(): pass\ndef open(): pass\n",
            ),
            (
                "lib/__init__.py",
                "from .drawer import Till\nfrom .scale import weigh\n",
            ),
            (
                "lib/drawer.py",
                "class Till:\n    def open(): pass\n    def ring(self): pass\n",
            ),
            (
                "lib/scale.py",
                "class Scale:\n    def weigh(self): pass\n    def send(self): pass\n\ndef weigh(): pass\n",
            ),
        ];
        assert_eq!(
            callees_of_run(&files),
            [
                "start main.py:19",
                "start main.py:25",
                "render view.py:1",
                "open lib/drawer.py:2",
                "size lib/scale.py:5",
                "pay shop.py:5",
                "run main.py:22 by name",
                "stop main.py:23 by name",
                "send shop.py:3 by name",
                "dumps extern",
                "get extern",
                "print extern",
                "ring extern",
                "super extern"
            ]
        );
    }

    #[test]
    fn a_typescript_call_is_tied_to_what_it_can_mean() {
        let files = [
            (
                "main.ts",
                r#"import * as view from "./view";
import { Till, weigh as size } from "./lib";
import { readFile } from "node:fs";

class App {
  run(till: Till) {
    this.start(size());
    view.render(Till.open());
    till.ring();
    readFile();
    start();
    JSON.stringify(till);
    log.send();
  }
  start() {}
}
function start() {}
"#,
            ),
            (
                "view.ts",
                "export function render() {}\nexport function readFile() {}\nexport function stringify() {}\nclass Mail { send() {} }\n",
            ),
            (
                "lib/index.ts",
                "export { Till } from \"./till\";\nexport * from \"./scale\";\n",
            ),
            (
                "lib/till.ts",
                "export class Till {\n  static open() {}\n  ring() {}\n}\n",
            ),
            (
                "lib/scale.ts",
                "class Scale { weigh() {} }\nexport function weigh() {}\n",
            ),
        ];
        assert_eq!(
            callees_of_run(&files),
            [
                "start main.ts:15",
                "start main.ts:17",
                "render view.ts:1",
                "open lib/till.ts:2",
                "size lib/scale.ts:2",
                "send view.ts:4 by name",
                "readFile extern",
                "ring extern",
                "stringify extern"
            ]
        );
    }

    #[test]
    fn a_java_call_is_tied_to_what_it_can_mean() {
        let files = [(
            "App.java",
            r"import java.util.Objects;

class App {
  void run(Till till, App other) {
    start();
    this.stop();
    App.make();
    Objects.hash(till);
    till.ring();
    other.stop();
    till.items.size();
    till.start();
    new Till().ring();
  }
  void start() {}
  void stop() {}
  static void make() {}
}
class Till {
  void ring() {}
  void hash() {}
  void start() {}
  void size() {}
}
class Shop {
  int size() { return 0; }
}
",
        )];
        assert_eq!(
            callees_of_run(&files),
            [
                "start App.java:15",
                "stop App.java:16",
                "make App.java:17",
                "ring App.java:20 by name",
                "1 left out",
                "hash extern"
            ]
        );
    }

    /// An object's member is called through the object's name or `this`.
    #[test]
    fn a_javascript_call_is_tied_to_the_object_it_is_written_on() {
        let files = [
            (
                "res.js",
                r#"var app = require("./app");
var res = {};
res.run = function run() {
  this.send();
  app.init();
  this.app.get();
  names.slice();
};
res.send = function () {};
res.get = function () {};
var slice = Array.prototype.slice;
"#,
            ),
            (
                "app.js",
                "var app = module.exports = {};\napp.init = function () {};\n",
            ),
        ];
        assert_eq!(
            callees_of_run(&files),
            [
                "send res.js:9",
                "init app.js:2",
                "get extern",
                "slice extern"
            ]
        );
    }

    /// Kotlin and C# define functions outside the type they are called on.
    #[test]
    fn an_extension_is_called_on_the_type_it_extends() {
        let kotlin = [(
            "Main.kt",
            r"class Till {
    fun ring() {}
}

fun run(path: Path, till: Till) {
    path.open()
    till.ring()
    path.weigh()
    close()
}
fun Path.open() {}
fun Path.close() {}
fun close() {}
fun weigh() {}
",
        )];
        assert_eq!(
            callees_of_run(&kotlin),
            [
                "close Main.kt:13",
                "ring Main.kt:2 by name",
                "open Main.kt:11 by name",
                "weigh extern"
            ]
        );
        let csharp = [(
            "Main.cs",
            "static class Paths {\n  static void run(Path path) {\n    path.Open();\n    Close(path);\n    path.Weigh();\n  }\n  static void Open(this Path path) {}\n  static void Close(Path path) {}\n  static void Weigh(Path path) {}\n}\n",
        )];
        assert_eq!(
            callees_of_run(&csharp),
            ["Close Main.cs:8", "Open Main.cs:7 by name", "1 left out"]
        );
    }

    /// `super` and `self` start at the module around the call, which a file can
    /// hold as well as be.
    #[test]
    fn a_path_from_the_module_around_the_call_stays_in_the_file() {
        let files = [(
            "till.rs",
            "fn open() {}\nstruct Till;\nimpl Till {\n    fn new() -> Till { Till }\n}\nmod tests {\n    fn open() {}\n    fn run() {\n        super::open();\n        super::Till::new();\n        self::open();\n        super::super::shut();\n        super::tests::open();\n        super::ring();\n    }\n    fn ring() {}\n}\nfn shut() {}\n",
        )];
        assert_eq!(
            callees_of_run(&files),
            [
                "open till.rs:1",
                "new till.rs:4",
                "open till.rs:7",
                "ring extern",
                "shut extern"
            ]
        );
    }

    /// The object around an inner class is called by the name of its type.
    #[test]
    fn an_outer_object_is_of_the_type_it_names() {
        let java = "class Till {\n  Bell run() {\n    return new Bell() {\n      public void ring() { Till.this.ring(); }\n    };\n  }\n  void ring() {}\n}\n";
        let kotlin = "class Till {\n    fun run(): Bell = object : Bell {\n        override fun ring() = this@Till.ring()\n    }\n    fun ring() {}\n}\n";
        assert_eq!(callees_of_run(&[("Till.java", java)]), ["ring Till.java:7"]);
        assert_eq!(callees_of_run(&[("Till.kt", kotlin)]), ["ring Till.kt:5"]);
    }

    /// What a derived type does, the other types of its base do too, so its
    /// name has to stand around the call. Python writes no types for its
    /// values, so there a missing name says nothing.
    #[test]
    fn a_member_of_a_derived_type_is_a_row_where_the_code_names_the_type() {
        let sources = [
            (
                "App.java",
                "class App {\n  void run(Shape shape) {\n    shape.draw();\n  }\n  void test() {\n    Shape shape = new Disc();\n    shape.draw();\n  }\n}\nclass Disc extends Shape {\n  void draw() {}\n}\n",
                ["1 left out", "draw App.java:11 by name"],
            ),
            (
                "App.cs",
                "class App {\n  void run(IShape shape) {\n    shape.Draw();\n  }\n  void test() {\n    IShape shape = new Disc();\n    shape.Draw();\n  }\n}\nclass Disc : IShape {\n  void Draw() {}\n}\n",
                ["1 left out", "Draw App.cs:11 by name"],
            ),
            (
                "main.rs",
                "use shapes::Shape;\nfn run(shape: &dyn Shape) {\n    shape.draw();\n}\nfn test() {\n    let shape = Disc;\n    shape.draw();\n}\nstruct Disc;\nimpl Shape for Disc {\n    fn draw(&self) {}\n}\n",
                ["1 left out", "draw main.rs:11 by name"],
            ),
            (
                "main.ts",
                "function run(shape: Shape) {\n  shape.draw();\n}\nfunction test() {\n  const shape = new Disc();\n  shape.draw();\n}\nclass Disc extends Shape {\n  draw() {}\n}\n",
                ["1 left out", "draw main.ts:9 by name"],
            ),
            (
                "main.py",
                "def run(shape):\n    shape.draw()\n\ndef test():\n    shape = Disc()\n    shape.draw()\n\nclass Disc(Shape):\n    def draw(self):\n        pass\n",
                [
                    "draw main.py:9 by name",
                    "Disc main.py:8, draw main.py:9 by name",
                ],
            ),
        ];
        for (file, source, expected) in sources {
            let of = |name| callees_of(name, &[(file, source)]).join(", ");
            assert_eq!([of("run"), of("test")], expected, "{file}");
        }
    }

    /// Nothing shows that a macro opened a namespace around `format`.
    #[test]
    fn a_cpp_call_by_a_namespace_finds_what_a_macro_puts_there() {
        let files = [
            (
                "main.cc",
                "#include \"fmt.h\"\nvoid run() {\n  fmt::format(1);\n  detail::grow();\n  detail::write();\n  std::sort();\n}\n",
            ),
            (
                "fmt.h",
                "BEGIN_NAMESPACE\nvoid format(int n) {}\nnamespace detail {\nvoid grow() {}\nstruct Buffer {\n  void write() {}\n  void sort() {}\n};\n}\nEND_NAMESPACE\n",
            ),
        ];
        assert_eq!(
            callees_of_run(&files),
            [
                "grow fmt.h:4",
                "format fmt.h:1 by name",
                "sort extern",
                "write extern"
            ]
        );
    }

    /// Nothing shows that a macro opened a class around `grow`, and what is
    /// called on `this` is always a member of one. On another value it is not
    /// said to be the member.
    #[test]
    fn a_cpp_call_on_this_finds_a_member_whose_class_a_macro_hides() {
        let files = [
            (
                "main.cc",
                "#include \"buffer.h\"\nclass Memory : public Buffer {\n  void run() {\n    this->grow(1);\n    other.shrink(1);\n  }\n};\n",
            ),
            (
                "buffer.h",
                "BEGIN_CLASS(Buffer)\nvoid grow(int n) {}\nvoid shrink(int n) {}\nEND_CLASS\n",
            ),
        ];
        assert_eq!(
            callees_of_run(&files),
            ["grow buffer.h:1 by name", "shrink extern"]
        );
    }

    /// Of definitions that a call can mean alike, the first is the row, and
    /// of the modules around a call the nearest holds what it means.
    #[test]
    fn the_nearest_and_then_the_first_definition_is_the_row() {
        let files = [(
            "lib.rs",
            "mod a {\n    fn run() {\n        open();\n        shut();\n        weigh();\n    }\n    #[cfg(unix)]\n    fn open() {}\n    #[cfg(windows)]\n    fn open() {}\n}\nfn open() {}\nfn shut() {}\nmod b {\n    fn weigh() {}\n}\n",
        )];
        assert_eq!(
            callees_of_run(&files),
            ["open lib.rs:8", "shut lib.rs:13", "weigh extern"]
        );
    }

    /// A call runs a body: a name an interface declares and a class defines
    /// resolves to the class's method, though the interface comes first. A
    /// name only declared resolves to its declaration.
    #[test]
    fn a_callee_resolves_to_a_body_before_a_declaration() {
        let ts = "interface Store {
  save(): void;
}
interface Log {
  write(): void;
}
class Mem implements Store {
  save(): void {}
}
function run(s: Store, l: Log) {
  s.save();
  l.write();
}
";
        let ts = parse(ts, Lang::TypeScript);
        let bloom = BloomFilterCache::new();
        let callees = resolve_callees(Path::new("store.ts"), &ts, (10, 13), &bloom);
        let resolved: Vec<(String, u32)> = callees
            .resolved
            .into_iter()
            .map(|c| (c.name, c.start_line))
            .collect();
        assert_eq!(
            resolved,
            [("write".to_string(), 5), ("save".to_string(), 8)]
        );
    }

    #[test]
    fn extract_kotlin_callee_names() {
        let kotlin = r#"fun example() {
    println("hello")
    val x = listOf(1, 2, 3)
    x.forEach { it.toString() }
}
"#;
        let names = extract_callee_names(&parse(kotlin, crate::types::Lang::Kotlin), None);

        assert!(
            names.contains(&"println".to_string()),
            "expected println, got: {names:?}"
        );
        assert!(
            names.contains(&"listOf".to_string()),
            "expected listOf, got: {names:?}"
        );
        assert!(
            names.contains(&"forEach".to_string()),
            "expected forEach, got: {names:?}"
        );
        assert!(
            names.contains(&"toString".to_string()),
            "expected toString, got: {names:?}"
        );
    }

    /// tree-sitter parses a macro invocation's arguments as a `token_tree` of
    /// raw tokens, so `alpha` has no `call_expression` node. The three names
    /// that must NOT appear pin the two halves that keep the pattern honest:
    /// `beta` needs `callee_filter` (only an anonymous comma stands between it
    /// and the tuple), `idx` and `Lit` need the `"("` child, their trees being
    /// `[..]` and `{..}`.
    #[test]
    fn extract_rust_callee_names_inside_macro_arguments() {
        let rust = r#"fn uses(v: u32, out: &mut String) {
    let _ = write!(out, "{}", alpha(1));
    assert_eq!(beta, (1, 2));
    println!("{:?}", idx[1]);
    let _ = vec![Lit { a: 1 }];
    gamma(v);
}
"#;
        let names = extract_callee_names(&parse(rust, Lang::Rust), None);

        assert!(
            names.contains(&"alpha".to_string()),
            "expected alpha called inside a macro argument, got: {names:?}"
        );
        assert!(
            names.contains(&"gamma".to_string()),
            "plain calls must still be found, got: {names:?}"
        );
        assert!(
            !names.contains(&"beta".to_string()),
            "a bare token before a tuple is not a call, got: {names:?}"
        );
        assert!(
            !names.contains(&"idx".to_string()),
            "indexing is not a call, got: {names:?}"
        );
        assert!(
            !names.contains(&"Lit".to_string()),
            "a braced literal is not a call, got: {names:?}"
        );
    }

    /// A call that passes type arguments calls its function as plainly as one
    /// without them (#444), and a generic function named without a call
    /// (`held`) is a value, not a callee. Go's `fns[0]()` calls an element of
    /// `fns`, not `fns`.
    #[test]
    fn calls_with_type_arguments_are_callees() {
        for (lang, source, want) in [
            (
                Lang::Rust,
                "fn run(b: L) { fzz::<u8>(); b.gzz::<u8>(); L::make::<u8>(); let f = held::<u8>; }",
                &["fzz", "gzz", "make"][..],
            ),
            (
                Lang::Go,
                "package main\nfunc run() { fzz[int](); pkg.Gzz[int](1); fns[0](); f := held[int] }",
                &["Gzz", "fzz"],
            ),
            (
                Lang::CSharp,
                "class L { void Run(L b) { Fzz<int>(); b.Gzz<int>(); b?.Hzz(); System.Action f = Held; } }",
                &["Fzz", "Gzz", "Hzz"],
            ),
            (
                Lang::Scala,
                "object M { def run() = { fzz[Int](); o.gzz[Int](); val f = held } }",
                &["fzz", "gzz"],
            ),
        ] {
            assert_eq!(
                extract_callee_names(&parse(source, lang), None),
                want,
                "{lang:?}"
            );
        }
    }

    /// A definition's head is a `call` node to tree-sitter-elixir, so the
    /// function a range defines once counted among the functions it calls
    /// (#377). A recursive call in the body still counts.
    #[test]
    fn an_elixir_definition_head_is_not_its_own_callee() {
        let elixir = "defmodule M do\n\
                      \x20 def run(x) when is_map(x) do\n\
                      \x20   x |> build() |> run()\n\
                      \x20 end\n\
                      \x20 def build(x), do: x\n\
                      end\n";
        assert_eq!(
            extract_callee_names(&parse(elixir, Lang::Elixir), Some((2, 4))),
            ["build", "is_map", "run"]
        );
        assert_eq!(
            extract_callee_names(&parse(elixir, Lang::Elixir), Some((5, 5))),
            Vec::<String>::new()
        );
    }

    /// An attribute's argument list is a `token_tree` as well, and the
    /// expressions in one do run — thiserror compiles `#[error(..)]` arguments
    /// into `Display`. Reaching them is deliberate; the cost is that `cfg`
    /// predicates, which are not calls, have the same shape.
    #[test]
    fn extract_rust_callee_names_inside_attribute_arguments() {
        let rust = r#"#[derive(Debug)]
#[cfg(not(any(unix, windows)))]
#[error("{}: {reason}", path.display())]
struct Failure;
"#;
        let names = extract_callee_names(&parse(rust, Lang::Rust), None);

        assert!(
            names.contains(&"display".to_string()),
            "an expression inside an attribute is a real call, got: {names:?}"
        );
    }

    #[test]
    fn extract_php_callee_names() {
        let php = r"<?php
function run($svc): void {
    local_helper();
    Foo\Bar::staticCall();
    $svc->methodCall();
    $svc?->nullableCall();
}
";

        let names = extract_callee_names(&parse(php, Lang::Php), None);

        assert!(names.contains(&"local_helper".to_string()));
        assert!(names.contains(&"staticCall".to_string()));
        assert!(names.contains(&"methodCall".to_string()));
        assert!(names.contains(&"nullableCall".to_string()));
    }

    #[test]
    fn extract_elixir_callee_names() {
        let elixir = r#"defmodule Example do
  def run(conn) do
    result = query(conn, "SELECT 1")
    Enum.map(result, &to_string/1)
    IO.puts("done")
    local_func()
  end
end
"#;
        let names = extract_callee_names(&parse(elixir, Lang::Elixir), None);

        assert!(
            names.contains(&"query".to_string()),
            "expected query, got: {names:?}"
        );
        assert!(
            names.contains(&"map".to_string()),
            "expected map (from Enum.map), got: {names:?}"
        );
        assert!(
            names.contains(&"puts".to_string()),
            "expected puts (from IO.puts), got: {names:?}"
        );
        assert!(
            names.contains(&"local_func".to_string()),
            "expected local_func, got: {names:?}"
        );

        // Definition keywords must NOT appear as callees
        assert!(
            !names.contains(&"def".to_string()),
            "definition keyword 'def' should be filtered, got: {names:?}"
        );
        assert!(
            !names.contains(&"defmodule".to_string()),
            "definition keyword 'defmodule' should be filtered, got: {names:?}"
        );
    }

    /// What defines something or names a module in Elixir is a `call` too,
    /// and no callee of the code around it.
    #[test]
    fn an_elixir_keyword_is_not_a_callee() {
        let elixir = "defmodule A do\n  use B\n  import C\n  alias D.E\n  require F\n  defoverridable run: 1\n  defstruct [:a]\n  setup()\nend\n";
        let names = extract_callee_names(&parse(elixir, Lang::Elixir), None);
        assert_eq!(names, ["setup"]);
    }

    /// A Go file reaches the functions of the other files of its directory
    /// without an import. The package is not built from its tests, nor from
    /// a file of another kind.
    #[test]
    fn go_callees_are_found_in_the_files_the_package_is_built_from() {
        let tmp = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| std::fs::write(tmp.path().join(name), text).unwrap();
        let source = "package p\n\nfunc run() {\n\tbuilt()\n\ttested()\n\tnoted()\n}\n";
        write("a.go", source);
        write("b.go", "package p\n\nfunc built() {}\n");
        write("b_test.go", "package p\n\nfunc tested() {}\n");
        write("b.txt", "package p\n\nfunc noted() {}\n");
        let parsed = parse(source, Lang::Go);
        let bloom = BloomFilterCache::new();
        let found = resolve_callees(&tmp.path().join("a.go"), &parsed, (1, 7), &bloom);
        let built: Vec<&str> = found.resolved.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(built, ["built"]);
        assert_eq!(found.unresolved, ["noted", "tested"]);
    }

    #[test]
    fn extract_elixir_callee_names_pipes() {
        let elixir = r#"defmodule Pipes do
  def run(conn) do
    conn
    |> prepare("sql")
    |> execute()
    |> Enum.map(&transform/1)
  end
end
"#;
        let names = extract_callee_names(&parse(elixir, Lang::Elixir), None);

        // Pipe targets are regular call nodes — the callee query should find them
        assert!(
            names.contains(&"prepare".to_string()),
            "expected prepare from pipe, got: {names:?}"
        );
        assert!(
            names.contains(&"execute".to_string()),
            "expected execute from pipe, got: {names:?}"
        );
        assert!(
            names.contains(&"map".to_string()),
            "expected map from Enum.map pipe, got: {names:?}"
        );
    }

    /// A bare Ruby name calls a method unless something earlier in its scope
    /// binds it, in any of the ways Ruby binds a local. A block's own
    /// bindings end with the block, a name read before its assignment is
    /// still a call, and a block's implicit `it` and `_1` are not (#376).
    #[test]
    fn extract_ruby_callee_names_without_parentheses() {
        let ruby = r"def report(rows, limit = page_size, *rest, key:, **opts, &blk)
  title = heading
  rows.each { |row; seen| seen = row; format row }
  fmt = ->(cell) { cell.to_s + suffix }
  first, (second, third) = rows
  begin
    risky
  rescue => error
    log error
  end
  for item in rows do item end
  case rows
  in [head, *tail] then head
  in {name:} then name
  in Integer => count then count
  end
  rows => {size:}
  total = total
  rows.map { it.to_s + _1 }
  it
  [title, limit, rest, key, opts, blk, fmt, first, second, third, tail, size, seen, row, cell, later]
  later = 1
end
";
        assert_eq!(
            extract_callee_names(&parse(ruby, Lang::Ruby), None),
            [
                "cell",
                "each",
                "format",
                "heading",
                "it",
                "later",
                "log",
                "map",
                "page_size",
                "risky",
                "row",
                "seen",
                "suffix",
                "to_s"
            ]
        );
    }

    /// A Scala method declared without a parameter list, or with only a
    /// `using` clause, is called by its bare name and through `this`. A class
    /// parameter, a local `val` and a lambda's parameter are read, not
    /// called, and a method that takes arguments, named without them, is a
    /// function value (#406).
    #[test]
    fn extract_scala_callee_names_without_parentheses() {
        let scala = "class Order(price: Int) {
  def subtotal: Int = price
  def tax(using rate: Rate): Int = rate.of(subtotal)
  def scaled(k: Int): Int = k
  def total: Int = {
    val local = 1
    val f = scaled
    List(1).map(n => n + local) ; subtotal + tax + price + this.subtotal
  }
}
";
        assert_eq!(
            extract_callee_names(&parse(scala, Lang::Scala), Some((5, 9))),
            ["List", "map", "subtotal", "tax"]
        );
    }
}

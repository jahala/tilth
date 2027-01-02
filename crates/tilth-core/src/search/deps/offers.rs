//! The names a file offers others, and which of them the search for its
//! dependents looks for.

use std::cmp::Reverse;
use std::collections::HashSet;

use super::importers::Importer;
use crate::lang::table::spec;
use crate::parsed::Parsed;
use crate::search::scope::after_qualifier;
use crate::source::mentions;
use crate::types::{Lang, OutlineEntry, OutlineKind};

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

/// The names a file offers.
pub(super) struct Offers<'a> {
    /// Each as a use spells it, sorted.
    names: Vec<String>,
    /// Those no other file can name. One that imports it can still get a value
    /// there, and call a method of the value by such a name.
    unexported: HashSet<String>,
    /// Those whose calls say less of the file, the least telling last: an
    /// interface's methods, since a call by name may run any implementation;
    /// what the file only declares; and what a class in a namespace holds.
    weaker: [HashSet<&'a str>; 3],
}

impl<'a> Offers<'a> {
    /// What the file whose outline is `entries` offers: nothing where it has
    /// no tree, `parsed`. What another file imports of it, if it
    /// `is_importable`, may be a prototype; a source file's are of what it
    /// calls itself.
    pub(super) fn of(
        parsed: Option<&'a Parsed>,
        entries: &'a [OutlineEntry],
        is_importable: bool,
    ) -> Self {
        let header = parsed.filter(|_| is_importable);
        let prototypes = header.map_or_else(Vec::new, prototypes);
        let names = parsed.map_or_else(Vec::new, |parsed| {
            exported_names(entries, &prototypes, parsed.lang())
        });
        let kept = parsed.map_or_else(HashSet::new, |parsed| unexported(parsed, entries));
        let (unexported, names): (Vec<_>, Vec<_>) =
            names.into_iter().partition(|name| kept.contains(name));
        Self {
            names: names.into_iter().map(str::to_owned).collect(),
            unexported: unexported.into_iter().map(str::to_owned).collect(),
            weaker: [
                declared_only(entries),
                prototypes.into_iter().collect(),
                held_by_members(entries),
            ],
        }
    }

    /// How many there are.
    pub(super) fn count(&self) -> usize {
        self.names.len()
    }

    /// The names it defines and no other file can name.
    pub(super) fn unexported(&self) -> &HashSet<String> {
        &self.unexported
    }

    /// The names to search for call sites, and the ones left out: all of them
    /// up to `MAX_EXPORTED_SYMBOLS`; past it, the `types` that files use
    /// without an import that names this one, then the names the most
    /// `importers` name in their import statements, then those that are not
    /// `weaker`, then the longest.
    ///
    /// Ranked by how many files mention a name, in the whole tree or in the
    /// importers' text, the generic names won: `new`, `default` and `build`
    /// took ripgrep's searcher from 14 dependents to 68, nearly all of them
    /// false. An import statement names what a file takes from this one.
    pub(super) fn chosen(
        self,
        importers: &[Importer],
        types: &HashSet<&str>,
    ) -> (Vec<String>, Vec<String>) {
        if self.names.len() <= MAX_EXPORTED_SYMBOLS {
            return (self.names, Vec::new());
        }
        let imported_by = |name: &str| {
            let statements = importers.iter().map(|i| i.statements.as_bytes());
            statements.filter(|text| mentions(text, name)).count()
        };
        let mut searched = self.names;
        searched.sort_by_cached_key(|name| {
            let is_type = types.contains(name.as_str());
            // `None`, a name in no set, comes first.
            let mut weaker = self.weaker.iter();
            let weaker = weaker.position(|names| names.contains(name.as_str()));
            (
                Reverse(is_type),
                Reverse(imported_by(name)),
                weaker,
                Reverse(name.len()),
                name.clone(),
            )
        });
        let unsearched = searched.split_off(MAX_EXPORTED_SYMBOLS);
        (searched, unsearched)
    }
}

/// The names that nothing `parsed` shares with other files has, by its outline
/// `entries`: those it keeps at its top level, and the members of those.
fn unexported<'a>(parsed: &Parsed, entries: &'a [OutlineEntry]) -> HashSet<&'a str> {
    let read = spec(parsed.lang()).imports.unexported;
    let unexported = read.map(|read| read(parsed.root(), parsed.text()));
    let unexported = unexported.unwrap_or_default();
    let (mut kept, mut shared) = (HashSet::new(), HashSet::new());
    for entry in entries {
        let (own, others): (Vec<_>, Vec<_>) =
            entry.names().partition(|name| unexported.contains(*name));
        let members = with_members(&entry.children).into_iter();
        let with = if own.is_empty() {
            &mut shared
        } else {
            &mut kept
        };
        with.extend(members.flat_map(OutlineEntry::names));
        kept.extend(own);
        shared.extend(others);
    }
    kept.retain(|name| !shared.contains(name));
    kept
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
pub(super) fn exported_names<'a>(
    entries: &'a [OutlineEntry],
    declared: &[&'a str],
    lang: Lang,
) -> Vec<&'a str> {
    let mut names = declared.to_vec();
    for entry in with_members(entries) {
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
            _ => names.extend(entry.names()),
        }
    }
    let names = names.into_iter().filter_map(|name| spelled(name, lang));
    let mut names: Vec<&str> = names.collect();
    names.sort_unstable();
    names.dedup();
    names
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

/// The names that only what the members of `entries` hold has: a method of a
/// class in a namespace.
fn held_by_members(entries: &[OutlineEntry]) -> HashSet<&str> {
    let members = entries.iter().flat_map(|entry| &entry.children);
    let nearer = entries.iter().chain(members);
    let nearer: HashSet<&str> = nearer.flat_map(OutlineEntry::names).collect();
    let names = with_members(entries).into_iter();
    let names = names.flat_map(OutlineEntry::names);
    names.filter(|name| !nearer.contains(name)).collect()
}

/// `entries` and all they hold, each before what it holds. The outline lists the
/// members of a type in a module, as of one in a file, and none of a type in
/// another.
fn with_members<'a>(entries: &'a [OutlineEntry]) -> Vec<&'a OutlineEntry> {
    let members =
        |entry: &'a OutlineEntry| std::iter::once(entry).chain(with_members(&entry.children));
    entries.iter().flat_map(members).collect()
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

//! The names a file offers others, and which of them the search for its
//! dependents looks for.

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

/// The names of the functions `parsed` declares for another file to define.
pub(super) fn prototypes(parsed: &Parsed) -> Vec<&str> {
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
pub(super) fn declared_only(entries: &[OutlineEntry]) -> HashSet<&str> {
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
pub(super) fn held_by_members(entries: &[OutlineEntry]) -> HashSet<&str> {
    let members = entries.iter().flat_map(|entry| &entry.children);
    let nearer = entries.iter().chain(members);
    let nearer: HashSet<&str> = nearer.flat_map(OutlineEntry::names).collect();
    let names = with_members(entries).into_iter();
    let names = names.flat_map(OutlineEntry::names);
    names.filter(|name| !nearer.contains(name)).collect()
}

/// The names to search for call sites, and the ones left out: all of
/// them up to `MAX_EXPORTED_SYMBOLS`; past it, the `types` that files use
/// without an import that names this one, then the names the most
/// `importers` name in their import statements, then the names in none of the
/// `weaker` sets before those of the first, and so on, then the longest.
/// Ranked by how many files mention a name, in the whole tree or in the
/// importers' text, the generic names won: `new`, `default` and `build`
/// took ripgrep's searcher from 14 dependents to 68, nearly all of them
/// false. An import statement names what a file takes from this one. A
/// call of an interface method by name may run any implementation, so it
/// is weaker evidence of a dependent than a call of a function. What a class
/// in a namespace holds is weaker than the class and the functions beside it.
pub(super) fn choose_names(
    names: Vec<String>,
    importers: &[Importer],
    types: &HashSet<&str>,
    weaker: &[HashSet<&str>],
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
            // `None`, a name in no set, comes first.
            let weaker = weaker.iter().position(|names| names.contains(&*name));
            (is_type, imported_by, weaker, name)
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

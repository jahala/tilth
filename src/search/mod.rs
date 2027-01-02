//! Search: one [`Query`], as either door asks it, and the [`answer`] to it
//! as text. Here a query's kind is chosen, a guess tries one kind after
//! another, and an answer that found nothing gets the reading that would
//! find something.

mod answer;
pub mod callers;
pub mod content;
mod enrich;
pub mod facets;
mod fit;
mod locations;
pub(crate) mod print;
pub mod rank;
pub(crate) mod shape;
#[cfg(test)]
pub(crate) mod spec_tests;
pub mod symbol;
pub mod truncate;
pub(crate) mod window;

use std::borrow::Cow;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::error::{Error, QueryFault, meant, suggest_similar};
use crate::format::{
    self, FILES_SHOWN, names_phrase, rel, skipped_files_note, skipped_notes,
    unread_definitions_note,
};
use crate::scope::{Fallback, is_denied};
use crate::types::{SearchResult, Skip};
use answer::{OtherReading, Reading};
use tilth_core::program::cache::OutlineCache;
use tilth_core::program::walk::walk_builder;
use tilth_core::{BloomFilterCache, Walk};

/// A definition whose body a response shows: its file and the first line of
/// its range.
type ShownBody = (PathBuf, u32);

/// Parse `/pattern/` regex syntax. Returns (pattern, `is_regex`). Only the CLI's
/// cascade takes it: there an unknown path such as `/week/` is searched as a regex.
fn parse_pattern(query: &str) -> (&str, bool) {
    if query.starts_with('/') && query.ends_with('/') && query.len() > 2 {
        (&query[1..query.len() - 1], true)
    } else {
        (query, false)
    }
}

/// The notes on what a search did not read: the files the walk skipped
/// although they hold what it looked for, the sides of merge conflicts that
/// define it, and the files with a hit past the
/// part of a line a text search reads. Empty when there are none.
fn unsearched_note(result: &SearchResult) -> String {
    let held = names_phrase(result.held.iter().map(String::as_str));
    let (skipped, scope) = (&result.skipped, &result.scope);
    let skipped: Vec<String> = if result.total_found == 0 {
        skipped_notes(skipped, &held, scope)
    } else {
        let large = skipped_files_note(Skip::TooLarge, &skipped.too_large, &held, scope);
        let sides = unread_definitions_note(&skipped.unread_sides, scope);
        large.into_iter().chain(sides).collect()
    };
    let mut note = String::new();
    for sentence in skipped {
        let _ = write!(note, "\n\n> {sentence}");
    }
    let past = &result.past_line_bound;
    if !past.is_empty() {
        let _ = write!(
            note,
            "\n\n> {} {} {} {held} past the first {} of a line, which a text search does not read: {}",
            past.len(),
            format::noun(past.len(), "file", "files"),
            format::noun(past.len(), "holds", "hold"),
            tilth_core::program::source::max_file_size_label(),
            format::capped_list(past.iter().map(|p| rel(p, &result.scope)), FILES_SHOWN),
        );
    }
    note
}

/// The note for a qualified query whose owner holds no definition of the
/// name: where the name is defined instead. Empty when there is nothing to
/// say.
fn other_owners_note(result: &SearchResult) -> String {
    let (Some(owner), name) = tilth_core::program::scope::split_qualified(&result.query) else {
        return String::new();
    };
    // Only free definitions of the name: the qualifier is no type that holds
    // the wrong one (`res` in `res.send` is a variable), so there is no
    // owner to correct.
    if result.other_owners.iter().all(|o| o.owner.is_none()) {
        return String::new();
    }
    let searched = if result.skipped.is_empty() {
        ""
    } else {
        " in the files searched"
    };
    format!(
        "\n\n> No `{name}` is defined in `{owner}`{searched}. Definitions of `{name}`: {}",
        owner_candidates(&result.query, &result.other_owners, &result.scope)
    )
}

/// The definitions in `others`, each written as the qualified name the
/// query's own separator would give it, with its place: `A::run (m.rs:3)`,
/// or `run (m.rs:5)` for one at the top level. The first five are listed.
pub(crate) fn owner_candidates(
    query: &str,
    others: &[crate::types::OtherOwner],
    scope: &Path,
) -> String {
    const SHOWN: usize = 5;
    let name = tilth_core::program::scope::split_qualified(query).1;
    let sep = if query.ends_with(&format!("::{name}")) {
        "::"
    } else {
        "."
    };
    let listed = others.iter().map(|o| {
        let place = format!("{}:{}", rel(&o.path, scope), o.line);
        o.owner.as_ref().map_or_else(
            || format!("{name} ({place})"),
            |owner| format!("{owner}{sep}{name} ({place})"),
        )
    });
    format::capped_list(listed, SHOWN)
}

/// Get `file_lines` estimate and mtime from metadata. One `stat()` per file.
pub(crate) fn file_metadata(path: &Path) -> (u32, SystemTime) {
    std::fs::metadata(path).map_or((0, SystemTime::UNIX_EPOCH), |meta| {
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let est_lines = (meta.len() / 40).max(1) as u32;
        (est_lines, mtime)
    })
}

/// How many matches a search of any kind lists.
pub(crate) const MAX_MATCHES: usize = 10;

/// How many it lists with `full`. Generous but bounded, so a `tilth foo
/// --full` on a huge repo can't blow up output.
pub(crate) const FULL_MAX_MATCHES: usize = 100;

/// How many matches of each name or pattern a search lists.
const fn match_cap(full: bool) -> usize {
    if full { FULL_MAX_MATCHES } else { MAX_MATCHES }
}

/// One search, as either door asks for it.
pub(crate) struct Query<'a> {
    pub find: Find<'a>,
    pub door: Door,
    pub walk: Walk<'a>,
    /// The file the caller works in: hits near it rank first.
    pub context: Option<&'a Path>,
    /// Raise the match cap from [`MAX_MATCHES`] to [`FULL_MAX_MATCHES`]. The
    /// totals are exact either way.
    pub full: bool,
    /// How many hits may show their source.
    pub expand: usize,
    /// Tokens the answer may take. Each door supplies its default, and
    /// `u64::MAX` sets no cap.
    pub budget: u64,
    /// Set when an MCP call's `scope` did not exist and its `root` is
    /// searched instead; the answer opens with it.
    pub fallback: Option<Fallback>,
}

impl Query<'_> {
    /// What the answer opens with.
    fn note(&self) -> String {
        self.fallback
            .as_ref()
            .map_or_else(String::new, ToString::to_string)
    }

    /// The bytes the budget leaves below the note.
    fn room(&self) -> usize {
        crate::fit::bytes(self.budget).saturating_sub(self.note().len())
    }
}

/// The door a search came through. An answer that says how to ask again says
/// it in that door's words.
#[derive(Clone, Copy)]
pub(crate) enum Door {
    Cli,
    Mcp,
}

/// What a search is asked to look for, in the words of both doors: the MCP
/// tool's `kind` and the command line's `--kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Symbol,
    Content,
    Regex,
    Callers,
}

impl Kind {
    /// Every kind, by its name.
    pub const NAMED: [(&'static str, Self); 4] = [
        ("symbol", Self::Symbol),
        ("content", Self::Content),
        ("regex", Self::Regex),
        ("callers", Self::Callers),
    ];

    /// `query` as this kind reads it.
    pub(crate) fn find(self, query: &str) -> Result<Find<'_>, Error> {
        Ok(match self {
            Self::Symbol => Find::Symbol(Names::parse(query)?),
            Self::Content => Find::Text(query),
            Self::Regex => Find::Regex(query.into()),
            Self::Callers => Find::Callers(Names::parse(called(query)?)?),
        })
    }
}

/// `query`, unless it is names joined as a regex joins them: no call is made
/// by such a name, and an answer of no callers would read as a real one.
fn called(query: &str) -> Result<&str, Error> {
    let names: Vec<_> = query.split('|').map(str::trim).collect();
    if names.len() > 1 && names.iter().copied().all(shape::is_symbol_name) {
        return Err(Error::InvalidQuery {
            query: query.to_owned(),
            reason: QueryFault::NamesAsPattern {
                names: names.join(","),
            },
        });
    }
    Ok(query)
}

/// What a search looks for.
#[derive(Debug)]
pub(crate) enum Find<'a> {
    Symbol(Names<'a>),
    Text(&'a str),
    /// Owned when the CLI writes a `/pattern/flags` query's flags into it.
    Regex(Cow<'a, str>),
    Callers(Names<'a>),
    /// A CLI query of no declared kind. MCP never builds one.
    Guess(Guess<'a>),
}

/// A CLI query of no declared kind, by its shape.
#[derive(Debug)]
pub(crate) enum Guess<'a> {
    /// A word: a symbol with a definition, read or on an unread side of a
    /// merge conflict, else text, else any symbol hit.
    Word(&'a str),
    /// A phrase: the phrase, else its words near each other.
    Phrase(&'a str),
    /// A path that names no file: any symbol hit, else text, else not found.
    Path(&'a str),
    /// A file's name that names no file: any symbol hit, else text.
    File(&'a str),
}

/// The answer to `query`, as both doors print it.
pub(crate) fn answer(
    query: &Query<'_>,
    cache: &OutlineCache,
    bloom: &BloomFilterCache,
) -> Result<String, Error> {
    found(query, cache, bloom).map(|answer| query.note() + &answer)
}

/// What `query` finds, in the room below its note.
fn found(
    query: &Query<'_>,
    cache: &OutlineCache,
    bloom: &BloomFilterCache,
) -> Result<String, Error> {
    let Query {
        walk,
        context,
        full,
        ..
    } = *query;
    let show = |found: &SearchResult| Ok(single(found, query, cache, bloom));
    match &query.find {
        Find::Guess(guess) => guessed(guess, query, cache, bloom),
        Find::Symbol(names) => match names[..] {
            [name] => show(&symbol::search(name, walk, context, full)?),
            _ => several_symbols(names, query, cache, bloom),
        },
        Find::Text(text) => show(&content::search(text, walk, false, context, full)?),
        Find::Regex(pattern) => show(&content::search(pattern, walk, true, context, full)?),
        Find::Callers(names) => {
            let answer = callers::answer(names, query, bloom)?;
            Ok(print::callers(&fit::callers(
                answer,
                query.room(),
                query.budget,
            )))
        }
    }
}

/// The CLI's cascade for a guess: each stage searches only when the one
/// before found nothing it takes.
fn guessed(
    guess: &Guess<'_>,
    query: &Query<'_>,
    cache: &OutlineCache,
    bloom: &BloomFilterCache,
) -> Result<String, Error> {
    let Query {
        walk,
        context,
        full,
        ..
    } = *query;
    let show = |found: &SearchResult| Ok(single(found, query, cache, bloom));
    // A word or phrase that matched nothing is an empty result, with a
    // did-you-mean when a file in scope has a close name.
    let nothing = |found: &SearchResult, name: &str| {
        let out = single(found, query, cache, bloom);
        Ok(match suggest_similar(&walk.scope.join(name)) {
            Some(file) => format!("{out}\n\n> A file has a similar name: {file}"),
            None => out,
        })
    };
    match *guess {
        Guess::File(name) => {
            let symbols = shape::is_symbol_name(name)
                .then(|| symbol::search(name, walk, context, full))
                .transpose()?;
            if let Some(symbols) = symbols.as_ref().filter(|s| s.total_found > 0) {
                return show(symbols);
            }
            let text = content::search(name, walk, false, context, full)?;
            // `Store.json` may be a member of another type, which only the
            // symbol search says.
            match &symbols {
                Some(symbols) if text.total_found == 0 => show(symbols),
                _ => show(&text),
            }
        }
        Guess::Word(word) => {
            let symbols = symbol::search(word, walk, context, full)?;
            if symbols.definitions > 0 || !symbols.skipped.unread_sides.is_empty() {
                return show(&symbols);
            }
            let text = content::search(word, walk, false, context, full)?;
            if text.total_found > 0 {
                return show(&text);
            }
            if symbols.total_found > 0 {
                return show(&symbols);
            }
            nothing(&text, word)
        }
        Guess::Path(path) => {
            let symbols = symbol::search(path, walk, context, full)?;
            if symbols.total_found > 0 {
                return show(&symbols);
            }
            let (pattern, is_regex) = parse_pattern(path);
            let text = content::search(pattern, walk, is_regex, context, full)?;
            let other = other_reading(&text, query);
            let is_search = matches!(other, Some(OtherReading::Search { .. }));
            if text.total_found > 0 || !text.past_line_bound.is_empty() || is_search {
                return Ok(fitted(&text, other.as_ref(), query, cache, bloom));
            }
            Err(missing(path, other, walk.scope))
        }
        Guess::Phrase(phrase) => {
            let exact = content::search(phrase, walk, false, context, full)?;
            if exact.total_found > 0 {
                return show(&exact);
            }
            let words: Vec<&str> = phrase.split_whitespace().collect();
            let mut relaxed = content::search(&near(&words), walk, true, context, full)?;
            phrase.clone_into(&mut relaxed.query);
            relaxed.held = words.iter().map(ToString::to_string).collect();
            if relaxed.total_found > 0 {
                return show(&relaxed);
            }
            // Both are empty: show the one that names a file it read in part.
            let empty = if exact.past_line_bound.is_empty() {
                &relaxed
            } else {
                &exact
            };
            nothing(empty, words.first().copied().unwrap_or(phrase))
        }
    }
}

/// Why the `path` a query names under `scope` has no answer: it may not be
/// read, or nothing is there, where `other` may hold the files of its name.
fn missing(path: &str, other: Option<OtherReading>, scope: &Path) -> Error {
    let path = scope.join(path);
    if is_denied(&path) {
        return Error::PermissionDenied { path };
    }
    let suggestion = match other {
        Some(OtherReading::File { named, .. }) if !named.is_empty() => {
            let named = named.iter().map(|file| rel(file, scope));
            Some(format::capped_list(named, FILES_SHOWN))
        }
        _ => meant(&path),
    };
    Error::NotFound { path, suggestion }
}

/// The pattern for a line that holds two `words` in either order, or any of
/// more, which ranking orders by how many of them a line holds.
fn near(words: &[&str]) -> String {
    let words: Vec<_> = words.iter().copied().map(regex_syntax::escape).collect();
    match &words[..] {
        [a, b] => format!("{a}.*{b}|{b}.*{a}"),
        words => words.join("|"),
    }
}

/// Another way to read a query that `found` nothing: as a search that finds
/// something, else as the path of a file that is not there.
fn other_reading(found: &SearchResult, query: &Query<'_>) -> Option<OtherReading> {
    if found.total_found > 0 {
        return None;
    }
    other_search(found, query).or_else(|| match query.find {
        Find::Guess(Guess::Path(path) | Guess::File(path)) => {
            let missing = query.walk.scope.join(path);
            let named = files_named_as(&missing, query.walk);
            let similar = named.is_empty().then(|| suggest_similar(&missing));
            Some(OtherReading::File {
                path: path.to_owned(),
                named,
                similar: similar.flatten(),
            })
        }
        _ => None,
    })
}

/// The files `walk` visits that have the name of the one at `path`, in path
/// order.
fn files_named_as(path: &Path, walk: Walk<'_>) -> Vec<PathBuf> {
    // The search already ran this walk, so its glob is valid.
    let Ok(builder) = walk_builder(walk) else {
        return Vec::new();
    };
    let mut files: Vec<_> = builder
        .build()
        .flatten()
        .map(ignore::DirEntry::into_path)
        .filter(|file| file.file_name() == path.file_name() && file.is_file())
        .collect();
    files.sort_unstable();
    files
}

/// The text search a query that found nothing may have meant, when it finds
/// something over the same walk: a pattern between slashes as what stands
/// between them, a pattern as the literal text it is written with, a text or
/// name with a sign of a pattern as that pattern, a text or pattern that
/// lists names as any of them, and a text as the same text in any case.
fn other_search(found: &SearchResult, query: &Query<'_>) -> Option<OtherReading> {
    let text = found.query.as_str();
    let list = || {
        let names: Vec<_> = Names::split(text).map(regex_syntax::escape).collect();
        shape::lists_names(text).then(|| (Reading::List, names.join("|")))
    };
    let readings = if let Find::Regex(_) = query.find {
        let (inner, is_slashed) = parse_pattern(text);
        let slashless = is_slashed.then(|| (Reading::Slashes, inner.to_owned()));
        // A pattern without syntax is the literal text it was searched for.
        let literal = (regex_syntax::escape(text) != text && !is_slashed)
            .then(|| (Reading::Literal, text.to_owned()));
        [slashless.or_else(list), literal]
    } else {
        let pattern = shape::has_pattern_sign(text).then(|| (Reading::Pattern, text.to_owned()));
        let any_case = matches!(query.find, Find::Text(_)).then(|| {
            (
                Reading::AnyCase,
                format!("(?i){}", regex_syntax::escape(text)),
            )
        });
        [pattern.or_else(list), any_case]
    };
    readings.into_iter().flatten().find_map(|(reading, other)| {
        // A text that is no valid pattern cannot be read as one.
        let is_regex = !matches!(reading, Reading::Literal);
        let matches = content::search(&other, query.walk, is_regex, None, false)
            .ok()?
            .total_found;
        (matches > 0).then_some(OtherReading::Search {
            reading,
            query: other,
            matches,
            door: query.door,
        })
    })
}

/// One to five distinct names, trimmed, in the order given.
#[derive(Debug)]
pub(crate) struct Names<'a>(Vec<&'a str>);

impl<'a> Names<'a> {
    const MAX: usize = 5;

    /// The one comma rule for both doors and both kinds: a repeated name
    /// counts once, and an empty one not at all.
    pub(crate) fn parse(query: &'a str) -> Result<Self, Error> {
        let mut names = Vec::new();
        for name in Self::split(query) {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        let reason = match names.len() {
            1..=Self::MAX => return Ok(Self(names)),
            0 => QueryFault::NoName,
            given => QueryFault::TooManyNames {
                most: Self::MAX,
                given,
            },
        };
        Err(Error::InvalidQuery {
            query: query.to_owned(),
            reason,
        })
    }

    /// The names `query` lists, repeats included.
    pub(crate) fn split(query: &str) -> impl Iterator<Item = &str> {
        query
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
    }
}

impl<'a> std::ops::Deref for Names<'a> {
    type Target = [&'a str];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Several names, each in a section of its own under its own header, fitted
/// together to the budget. The names share the `expand` slots, at least one
/// each, and a body shown in one section points the later ones up at it.
fn several_symbols(
    names: &Names<'_>,
    query: &Query<'_>,
    cache: &OutlineCache,
    bloom: &BloomFilterCache,
) -> Result<String, Error> {
    let Query {
        walk,
        context,
        full,
        expand,
        budget,
        ..
    } = *query;
    let slots = if expand == 0 {
        0
    } else {
        expand.max(names.len())
    };
    let found = names
        .iter()
        .map(|name| symbol::search(name, walk, context, full))
        .collect::<Result<Vec<_>, _>>()?;
    let mut reader = enrich::Reader::new(slots, cache, bloom);
    let mut parts: Vec<_> = found.iter().map(|result| reader.several(result)).collect();
    locations::add(&mut parts);
    let room = query
        .room()
        .saturating_sub(SEPARATOR.len() * (names.len() - 1));
    let parts = fit::parts(parts, room, budget, |part| printed(part).len());
    Ok(parts
        .iter()
        .map(printed)
        .collect::<Vec<_>>()
        .join(SEPARATOR))
}

/// What sets the sections of a several-name answer apart.
const SEPARATOR: &str = "\n\n---\n";

/// `part` as text.
fn printed(part: &answer::Part<'_>) -> String {
    let mut out = String::new();
    print::part(&mut out, part);
    out
}

/// The answer to one search, with another way to read a query that found
/// nothing.
fn single(
    found: &SearchResult,
    query: &Query<'_>,
    cache: &OutlineCache,
    bloom: &BloomFilterCache,
) -> String {
    let other = other_reading(found, query);
    fitted(found, other.as_ref(), query, cache, bloom)
}

/// One search's part, fitted to the budget, and the token footer.
fn fitted(
    found: &SearchResult,
    other_reading: Option<&OtherReading>,
    query: &Query<'_>,
    cache: &OutlineCache,
    bloom: &BloomFilterCache,
) -> String {
    let with_footer = |part: &answer::Part<'_>| {
        let mut out = printed(part);
        print::footer(&mut out);
        out
    };
    let mut parts = vec![answer::Part {
        other_reading,
        ..enrich::enrich(found, query, cache, bloom)
    }];
    locations::add(&mut parts);
    fit::parts(parts, query.room(), query.budget, |part| {
        with_footer(part).len()
    })
    .iter()
    .map(with_footer)
    .collect()
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: tests read the files they check directly"
)]
mod tests;

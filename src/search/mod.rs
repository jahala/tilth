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

/// One search, as either door asks for it.
pub(crate) struct Query<'a> {
    pub find: Find<'a>,
    pub door: Door,
    pub walk: Walk<'a>,
    /// The file the caller works in: hits near it rank first.
    pub context: Option<&'a Path>,
    /// Raise the match cap from 10 to 100. The totals are exact either way.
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
/// something over the same walk: a pattern as the literal text it is written
/// with, a text or name with a sign of a pattern as that pattern, and a text
/// that lists names as any of them.
fn other_search(found: &SearchResult, query: &Query<'_>) -> Option<OtherReading> {
    let text = found.query.as_str();
    let (reading, other) = if let Find::Regex(_) = query.find {
        // A pattern without syntax is the literal text it was searched for.
        if regex_syntax::escape(text) == text {
            return None;
        }
        (Reading::Literal, text.to_owned())
    } else if shape::has_pattern_sign(text) {
        (Reading::Pattern, text.to_owned())
    } else if shape::lists_names(text) {
        let names: Vec<_> = Names::split(text).map(regex_syntax::escape).collect();
        (Reading::List, names.join("|"))
    } else {
        return None;
    };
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
mod tests {
    use super::spec_tests::lines;
    use super::*;
    use crate::fit::DEFAULT_BUDGET;
    use tilth_core::WalkConfig;
    use tilth_core::program::fixtures::UNREAD_THEIRS_FIXTURE;

    /// The answer to `find` over `walk`, the first `expand` hits with their
    /// source, at `budget`, with no context and the default match cap.
    fn answer_to(find: Find<'_>, walk: Walk<'_>, expand: usize, budget: u64) -> String {
        let query = Query {
            find,
            door: Door::Mcp,
            walk,
            context: None,
            full: false,
            expand,
            budget,
            fallback: None,
        };
        answer(&query, &OutlineCache::new(), &BloomFilterCache::new()).unwrap()
    }

    /// A symbol search for the names `query` lists.
    fn symbols(query: &str) -> Find<'_> {
        Find::Symbol(Names::parse(query).unwrap())
    }

    #[test]
    fn names_are_trimmed_kept_in_order_and_counted_once() {
        let names = Names::parse(" b, a ,,b,A::run ").unwrap();
        assert_eq!(*names, ["b", "a", "A::run"]);
        assert_eq!(*Names::parse("a,a,a,a,a,a").unwrap(), ["a"]);
    }

    #[test]
    fn names_refuse_none_and_more_than_five() {
        for query in [",", " , ", "a,b,c,d,e,f"] {
            assert!(
                matches!(Names::parse(query), Err(Error::InvalidQuery { .. })),
                "{query:?}"
            );
        }
    }

    /// An expanded definition hit parses its file once, and the definition
    /// search, which parses every file that holds the name, once more.
    #[test]
    fn an_expanded_hit_parses_its_file_once_beside_the_search() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = "// an expanded hit parses this once\npub fn helper() -> u32 { 1 }\npub fn start() -> u32 {\n    helper()\n}\n";
        std::fs::write(tmp.path().join("engine.rs"), engine).unwrap();
        std::fs::write(tmp.path().join("main.rs"), "fn main() {\n    start();\n}\n").unwrap();
        let walk = Walk::new(tmp.path(), WalkConfig::default());
        let answer = answer_to(symbols("start"), walk, 2, DEFAULT_BUDGET);
        assert!(answer.contains("helper"), "{answer}");
        assert_eq!(tilth_core::program::parses::of(engine), 2);
    }

    #[test]
    fn content_search_glob_restricts_results() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let all = content::search(
            "TilthError",
            Walk::new(&scope, WalkConfig::default()),
            false,
            None,
            false,
        )
        .expect("search failed");
        let rs_only = content::search(
            "TilthError",
            Walk {
                scope: &scope,
                file: None,
                glob: Some("*.rs"),
                config: WalkConfig::default(),
            },
            false,
            None,
            false,
        )
        .expect("search with glob failed");
        let toml_only = content::search(
            "TilthError",
            Walk {
                scope: &scope,
                file: None,
                glob: Some("*.toml"),
                config: WalkConfig::default(),
            },
            false,
            None,
            false,
        )
        .expect("search with toml glob failed");

        assert!(all.total_found > 0, "unfiltered should find TilthError");
        assert!(rs_only.total_found > 0, "*.rs should find TilthError");
        assert_eq!(
            toml_only.total_found, 0,
            "*.toml should not find TilthError in Rust source"
        );
        for m in &rs_only.matches {
            assert_eq!(
                m.path.extension().and_then(|e| e.to_str()),
                Some("rs"),
                "non-.rs match leaked: {}",
                m.path.display()
            );
        }
    }

    #[test]
    fn symbol_search_glob_restricts_results() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let rs_result = symbol::search(
            "walker",
            Walk {
                scope: &scope,
                file: None,
                glob: Some("*.rs"),
                config: WalkConfig::default(),
            },
            None,
            false,
        )
        .expect("symbol search failed");
        let toml_result = symbol::search(
            "walker",
            Walk {
                scope: &scope,
                file: None,
                glob: Some("*.toml"),
                config: WalkConfig::default(),
            },
            None,
            false,
        )
        .expect("symbol search with toml failed");

        assert!(rs_result.total_found > 0, "*.rs should find 'walker'");
        assert_eq!(
            toml_result.total_found, 0,
            "*.toml should not find 'walker'"
        );
        for m in &rs_result.matches {
            assert_eq!(
                m.path.extension().and_then(|e| e.to_str()),
                Some("rs"),
                "non-.rs match in symbol search: {}",
                m.path.display()
            );
        }
    }

    #[test]
    fn callers_search_glob_restricts_results() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let bloom = tilth_core::BloomFilterCache::new();
        let single: std::collections::HashSet<String> =
            std::iter::once("walker".to_string()).collect();
        let rs_callers = tilth_core::find_callers_batch(
            &single,
            Walk {
                scope: &scope,
                file: None,
                glob: Some("*.rs"),
                config: WalkConfig::default(),
            },
            &bloom,
            None,
            |sites| sites,
        )
        .expect("callers failed");
        let toml_callers = tilth_core::find_callers_batch(
            &single,
            Walk {
                scope: &scope,
                file: None,
                glob: Some("*.toml"),
                config: WalkConfig::default(),
            },
            &bloom,
            None,
            |sites| sites,
        )
        .expect("callers toml failed");
        let rs_callers: Vec<_> = rs_callers.per_file.into_iter().flatten().collect();
        let toml_has_callers = toml_callers.per_file.into_iter().flatten().next().is_some();

        assert!(
            !rs_callers.is_empty(),
            "*.rs should find callers of 'walker'"
        );
        assert!(
            !toml_has_callers,
            "*.toml should not find callers of 'walker'"
        );
        for (_, c) in &rs_callers {
            assert_eq!(
                c.path.extension().and_then(|e| e.to_str()),
                Some("rs"),
                "non-.rs caller leaked: {}",
                c.path.display()
            );
        }
    }

    #[test]
    fn content_search_finds_symbol_through_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let real_dir = tmp.path().join("real");
        std::fs::create_dir(&real_dir).unwrap();
        std::fs::write(
            real_dir.join("api.rs"),
            "pub fn unique_symlink_test_symbol() {}",
        )
        .unwrap();

        // Symlink the directory into the search scope
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_dir, tmp.path().join("linked")).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(&real_dir, tmp.path().join("linked")).unwrap();

        let result = content::search(
            "unique_symlink_test_symbol",
            Walk::new(tmp.path(), WalkConfig::default()),
            false,
            None,
            false,
        )
        .unwrap();
        // Should find the symbol in both real/api.rs and linked/api.rs
        assert!(
            result.total_found >= 2,
            "expected symbol found via both real and symlinked paths, got {}",
            result.total_found
        );
    }

    /// The fit receives the caller's budget, not `DEFAULT_BUDGET`: at 400
    /// tokens the definition keeps its body, the usage in a file named for
    /// the query keeps its line and loses its long fence, and one line says
    /// so. A positional cut would have ended the answer mid-fence.
    #[test]
    fn a_symbol_search_fits_to_the_real_budget() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("definition.rs"),
            "pub fn budget_probe_target() {\n    let _ = 1;\n}\n",
        )
        .unwrap();
        // Padded so that budget 400 holds one of the two fences.
        let mut usage_body = String::from("fn calls_it() {\n    budget_probe_target();\n");
        for i in 0..60 {
            let _ = writeln!(usage_body, "    let filler_{i} = {i};");
        }
        usage_body.push_str("}\n");
        std::fs::write(tmp.path().join("budget_probe_target.rs"), &usage_body).unwrap();

        let out = answer_to(
            symbols("budget_probe_target"),
            Walk::new(tmp.path(), WalkConfig::default()),
            2,
            400,
        );

        assert!(out.contains("```definition.rs:1-3"), "{out}");
        assert!(
            out.contains("### budget_probe_target.rs:2 [usage in function calls_it]"),
            "{out}"
        );
        assert!(!out.contains("filler_0"), "{out}");
        assert!(
            out.contains("\n\n... truncated: 1 expansion left out (budget: 400)."),
            "{out}"
        );
        assert!(!out.contains("... truncated ("), "{out}");
    }

    /// A definition whose body alone overruns the budget keeps its
    /// location and loses only its body.
    #[test]
    fn a_tight_budget_keeps_the_definition_without_its_body() {
        let tmp = tempfile::tempdir().unwrap();
        let mut body = String::from("pub fn big_target() {\n");
        for i in 0..400 {
            let _ = writeln!(body, "    let v{i} = {i} + 1;");
        }
        body.push_str("}\n\nfn user() {\n    big_target();\n}\n");
        std::fs::write(tmp.path().join("big.rs"), body).unwrap();

        let out = answer_to(
            symbols("big_target"),
            Walk::new(tmp.path(), WalkConfig::default()),
            1,
            300,
        );

        assert!(out.contains("### big.rs:1-402 [definition]"), "{out}");
        assert!(out.contains("[usage in function user]"), "{out}");
        assert!(out.contains("... truncated: 1 expansion left out"), "{out}");
        assert!(!out.contains("let v399"), "{out}");
    }

    /// Regression guard: a CLI search given no `--budget` must produce
    /// byte-identical output to one given `DEFAULT_BUDGET`, the default
    /// both doors pass.
    #[test]
    fn a_cli_search_without_a_budget_matches_the_default_budget() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("definition.rs"),
            "pub fn budget_probe_target() {\n    let _ = 1;\n}\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("budget_probe_target.rs"),
            "fn calls_it() {\n    budget_probe_target();\n}\n",
        )
        .unwrap();

        let run = |budget| {
            let flags = crate::Flags {
                expand: Some(2),
                budget,
                ..crate::Flags::default()
            };
            let walk = Walk::new(tmp.path(), WalkConfig::default());
            crate::run("budget_probe_target", walk, flags, &OutlineCache::new()).unwrap()
        };

        assert_eq!(
            run(None),
            run(Some(DEFAULT_BUDGET)),
            "omitting budget must be identical to explicitly passing DEFAULT_BUDGET"
        );
    }

    /// A several-name answer that fits its budget whole is returned whole,
    /// though one name alone takes more than an equal share of it.
    #[test]
    fn a_several_name_answer_that_fits_its_budget_is_returned_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let mut big = String::from("pub fn big_probe() {\n");
        for i in 0..120 {
            let _ = writeln!(big, "    let line_{i} = {i};");
        }
        big.push_str("}\n");
        std::fs::write(tmp.path().join("big.rs"), big).unwrap();
        std::fs::write(tmp.path().join("small.rs"), "pub fn small_probe() {}\n").unwrap();
        let at = |budget| {
            let walk = Walk::new(tmp.path(), WalkConfig::default());
            answer_to(symbols("big_probe,small_probe"), walk, 2, budget)
        };

        let whole = at(DEFAULT_BUDGET);
        let budget = crate::types::estimate_tokens(whole.len() as u64) + 10;
        assert!(crate::types::estimate_tokens(whole.len() as u64) > budget / 2 + 100);
        assert_eq!(at(budget), whole);
    }

    /// A CLI caller search with no `--budget` is fitted to the default
    /// budget, as one given it is.
    #[test]
    fn a_cli_caller_search_without_a_budget_is_fitted_to_the_default() {
        let tmp = tempfile::tempdir().unwrap();
        let mut code = String::from("pub fn callee_probe() {}\n");
        for i in 0..100 {
            let _ = write!(code, "\nfn caller_{i}() {{\n    callee_probe();\n");
            for j in 0..40 {
                let _ = writeln!(code, "    let caller_{i}_line_{j} = {j};");
            }
            code.push_str("}\n");
        }
        std::fs::write(tmp.path().join("calls.rs"), code).unwrap();
        let run = |budget| {
            let flags = crate::Flags {
                kind: Some(Kind::Callers),
                expand: Some(100),
                full: true,
                budget,
                ..crate::Flags::default()
            };
            let walk = Walk::new(tmp.path(), WalkConfig::default());
            crate::run("callee_probe", walk, flags, &OutlineCache::new()).unwrap()
        };

        let unbudgeted = run(None);
        assert!(crate::fit::fits(&unbudgeted, DEFAULT_BUDGET));
        assert!(unbudgeted.contains("... truncated: "));
        assert_eq!(unbudgeted, run(Some(DEFAULT_BUDGET)));
    }

    /// A CLI search of several names with no `--budget` is fitted to the
    /// default budget as one answer: four names that pass it together are
    /// cut to it, each name keeping its header.
    #[test]
    fn a_cli_search_of_several_names_is_fitted_to_one_default_budget() {
        const NAMES: [&str; 4] = ["alpha_probe", "beta_probe", "gamma_probe", "delta_probe"];
        let tmp = tempfile::tempdir().unwrap();
        for name in NAMES {
            let mut code = format!("pub fn {name}() {{}}\n");
            for i in 0..100 {
                let _ = write!(
                    code,
                    "\nfn {name}_user_{i}() {{\n    {name}(); // Why this caller makes the call, in a line that is not short.\n"
                );
                for j in 0..30 {
                    let _ = writeln!(
                        code,
                        "    let {name}_user_{i}_line_{j}_of_a_long_caller_body = {j} + {i} * 1_000;"
                    );
                }
                code.push_str("}\n");
            }
            std::fs::write(tmp.path().join(format!("{name}.rs")), code).unwrap();
        }
        let run = |budget| {
            let flags = crate::Flags {
                full: true,
                expand: Some(50),
                budget,
                ..crate::Flags::default()
            };
            let walk = Walk::new(tmp.path(), WalkConfig::default());
            crate::run(&NAMES.join(","), walk, flags, &OutlineCache::new()).unwrap()
        };

        let unbudgeted = run(None);
        assert!(crate::fit::fits(&unbudgeted, DEFAULT_BUDGET));
        assert!(unbudgeted.contains("... truncated: "));
        assert!(
            NAMES
                .iter()
                .all(|name| unbudgeted.contains(&format!("# Search: \"{name}\"")))
        );
        assert_eq!(unbudgeted, run(Some(DEFAULT_BUDGET)));
    }

    /// Content/regex results carry no per-facet totals, so on the faceted
    /// path (>5 matches) the facet headings cannot disclose the display cap.
    /// 15 hits must render as "10 of 15 matches" plus the list of all 15 —
    /// not a bare "10" that reads as the whole truth.
    #[test]
    fn content_search_discloses_the_display_cap() {
        let tmp = tempfile::tempdir().unwrap();
        for name in ["a.rs", "b.rs", "c.rs"] {
            let mut body = String::new();
            for i in 0..5 {
                let _ = writeln!(body, "let v{i} = needle_alpha;");
            }
            std::fs::write(tmp.path().join(name), body).unwrap();
        }

        let out = answer_to(
            Find::Text("needle_alpha"),
            Walk::new(tmp.path(), WalkConfig::default()),
            0,
            DEFAULT_BUDGET,
        );

        assert!(
            out.contains("10 of 15 matches"),
            "header must disclose the display cap: {out}"
        );
        assert!(
            out.contains("\n\n## Every location\na.rs:1-5\nb.rs:1-5\nc.rs:1-5\n"),
            "faceted content results must say where the hidden ones are: {out}"
        );
    }

    /// A match in the middle of a 6,011-character line shows as a window
    /// around the match with the line's length, both in its own row and
    /// where it is context for a neighbour's match. A short line prints
    /// whole, once.
    #[test]
    fn a_long_matched_line_shows_as_a_window_in_every_block() {
        let tmp = tempfile::tempdir().unwrap();
        let x = "x".repeat(3000);
        std::fs::write(
            tmp.path().join("long.md"),
            format!("# A\nshort needle_qq here\n# B\n{x} needle_qq {x}\n"),
        )
        .unwrap();

        let out = answer_to(
            Find::Text("needle_qq"),
            Walk::new(tmp.path(), WalkConfig::default()),
            2,
            DEFAULT_BUDGET,
        );

        let shown: Vec<&str> = out.lines().filter(|l| l.contains("[6011 chars]")).collect();
        assert_eq!(shown.len(), 2, "the long line is cut in both places: {out}");
        for line in shown {
            assert!(
                line.contains(" needle_qq "),
                "the window holds the match: {line}"
            );
            assert!(line.chars().count() < 2 * window::LINE_WIDTH, "{line}");
        }
        assert_eq!(
            out.matches("   2 | short needle_qq here\n").count(),
            1,
            "a short line prints whole: {out}"
        );
        assert!(out.len() < 3 * window::LINE_WIDTH, "{}", out.len());
    }
    /// Two things the disclosure must get right on the SYMBOL path, which
    /// carries real per-facet totals: every per-query section header states its
    /// own cap (including the multi-symbol one), and the truncated facet says
    /// how many it holds. One list says where they are, and no line counts
    /// the hidden matches a second time.
    #[test]
    fn capped_symbol_results_disclose_in_the_header_the_facet_and_one_list() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("def.rs"),
            "pub fn alpha_target() {}\npub fn beta_target() {}\n",
        )
        .unwrap();
        for i in 0..14 {
            std::fs::write(
                tmp.path().join(format!("c{i:02}.rs")),
                format!("fn caller{i}() {{\n    alpha_target();\n    beta_target();\n}}\n"),
            )
            .unwrap();
        }

        let single = answer_to(
            symbols("alpha_target"),
            Walk::new(tmp.path(), WalkConfig::default()),
            0,
            DEFAULT_BUDGET,
        );

        assert!(
            single.contains("10 of 15 matches"),
            "capped symbol header must disclose the cap: {single}"
        );
        assert!(
            single.contains("## Usages — other (9/14)"),
            "the truncated facet must still carry its own count: {single}"
        );
        assert_eq!(single.matches("## Every location").count(), 1, "{single}");
        assert!(
            !single.contains(" more "),
            "the list replaces the line that counts what is hidden: {single}"
        );

        let multi = answer_to(
            symbols("alpha_target,beta_target"),
            Walk::new(tmp.path(), WalkConfig::default()),
            0,
            DEFAULT_BUDGET,
        );
        let headers: Vec<&str> = multi
            .split("\n\n---\n")
            .map(|section| section.lines().next().unwrap_or_default())
            .collect();
        assert_eq!(headers.len(), 2, "one section per name: {multi}");
        for (header, name) in headers.into_iter().zip(["alpha_target", "beta_target"]) {
            assert!(
                header.contains(name) && header.contains("10 of 15 matches"),
                "each section header must disclose its own cap: {multi}"
            );
        }
    }

    /// A byte-order mark must not reach search output: a match on line 1
    /// printed a stray U+FEFF in front of the code, and a definition there
    /// carried it in its signature.
    #[test]
    fn a_byte_order_mark_stays_out_of_search_output() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("m.py"),
            "\u{feff}def bom_func():\n    return 1\n\nbom_func()\n",
        )
        .unwrap();
        for out in [
            answer_to(
                symbols("bom_func"),
                Walk::new(tmp.path(), WalkConfig::default()),
                0,
                DEFAULT_BUDGET,
            ),
            answer_to(
                Find::Text("bom_func"),
                Walk::new(tmp.path(), WalkConfig::default()),
                0,
                DEFAULT_BUDGET,
            ),
            answer_to(
                Find::Regex("bom_f.nc".into()),
                Walk::new(tmp.path(), WalkConfig::default()),
                0,
                DEFAULT_BUDGET,
            ),
        ] {
            assert!(out.contains("bom_func"), "{out}");
            assert!(!out.contains('\u{feff}'), "stray BOM in: {out}");
        }
    }

    /// The size limit is for parsing. Text and regex search stream a file,
    /// so they search one over the limit and find its line; symbol search
    /// parses, so it still skips the file and names it in `skipped_large`.
    #[test]
    fn text_search_reads_a_file_over_the_parse_limit_and_symbol_search_skips_it() {
        let tmp = tempfile::tempdir().unwrap();
        let filler = "2026-12-20 09:00:00 INFO an ordinary log line\n";
        let pad = filler.repeat(2_000_000 / filler.len());
        let big = tmp.path().join("big.log");
        std::fs::write(&big, format!("{pad}needle_target_fn failed\n")).unwrap();
        let needle_line = u32::try_from(pad.lines().count() + 1).unwrap();
        let walk = || Walk::new(tmp.path(), WalkConfig::default());

        for (pattern, is_regex) in [("needle_target_fn", false), ("needle_t.rget_fn", true)] {
            let result = content::search(pattern, walk(), is_regex, None, false).unwrap();
            let found: Vec<_> = result
                .matches
                .iter()
                .map(|m| (m.path.clone(), m.line, m.text.clone()))
                .collect();
            assert_eq!(
                found,
                [(
                    big.clone(),
                    needle_line,
                    "needle_target_fn failed".to_string()
                )],
                "{pattern}"
            );
            assert_eq!(result.total_found, 1, "{pattern}");
            assert!(result.skipped.is_empty(), "{pattern}");
        }

        let symbol = symbol::search("needle_target_fn", walk(), None, false).unwrap();
        assert!(symbol.matches.is_empty());
        assert_eq!(symbol.skipped.too_large, [big]);
    }

    /// Text search finds a match in a file over the parse limit, and the
    /// renderer must not read that file whole: no expansion, no markdown
    /// section label and no file overview, which all read and parse the
    /// whole file. The match line itself is shown.
    #[test]
    fn a_match_in_a_file_over_the_parse_limit_is_shown_without_reading_the_file_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let filler = "An ordinary line of prose in a long guide.\n";
        let pad = filler.repeat(2_000_000 / filler.len());
        std::fs::write(
            tmp.path().join("needle_target.md"),
            format!("# Guide\n\n{pad}needle_target here\n"),
        )
        .unwrap();
        let line = pad.lines().count() + 3;
        let out = answer_to(
            Find::Text("needle_target"),
            Walk::new(tmp.path(), WalkConfig::default()),
            2,
            DEFAULT_BUDGET,
        );
        assert!(
            out.contains(&format!(
                "### needle_target.md:{line} [match]\n-> [{line}]   needle_target here"
            )),
            "{out}"
        );
        assert!(!out.contains("```"), "{out}");
        assert!(!out.contains("File overview"), "{out}");
    }

    /// A file over the size limit that contains the query used to vanish:
    /// "0 matches" and no word about the file. Symbol search names it now,
    /// and stays quiet about big files that do not contain the query. Text
    /// and regex search read the file, so they show the match and no note.
    #[test]
    fn a_file_over_the_size_limit_is_named_when_it_holds_the_query() {
        let tmp = tempfile::tempdir().unwrap();
        let limit = usize::try_from(tilth_core::program::source::MAX_FILE_SIZE).unwrap();
        let filler = "// padding line to push the file over the size limit\n";
        let pad = filler.repeat(limit / filler.len() + 1);
        std::fs::write(
            tmp.path().join("big.rs"),
            format!("{pad}pub fn needle_target_fn() {{}}\n"),
        )
        .unwrap();
        std::fs::write(tmp.path().join("other_big.rs"), &pad).unwrap();
        std::fs::write(tmp.path().join("small.rs"), "fn unrelated() {}\n").unwrap();
        let symbol = answer_to(
            symbols("needle_target_fn"),
            Walk::new(tmp.path(), WalkConfig::default()),
            0,
            DEFAULT_BUDGET,
        );
        let note =
            "\n> 1 file over 500 KB contains `needle_target_fn` and was not searched: big.rs";
        assert!(
            symbol.contains(note),
            "the skipped file must be named: {symbol}"
        );
        assert!(!symbol.contains("other_big.rs"), "{symbol}");
        for out in [
            answer_to(
                Find::Text("needle_target_fn"),
                Walk::new(tmp.path(), WalkConfig::default()),
                0,
                DEFAULT_BUDGET,
            ),
            answer_to(
                Find::Regex("needle_t.rget_fn".into()),
                Walk::new(tmp.path(), WalkConfig::default()),
                0,
                DEFAULT_BUDGET,
            ),
        ] {
            assert!(out.contains("pub fn needle_target_fn() {}"), "{out}");
            assert!(!out.contains("not searched"), "{out}");
        }
        let quiet = answer_to(
            symbols("unrelated"),
            Walk::new(tmp.path(), WalkConfig::default()),
            0,
            DEFAULT_BUDGET,
        );
        assert!(!quiet.contains("not searched"), "{quiet}");
    }

    /// A big binary file (a database, an archive) was read whole on every
    /// search to look for the query in it, and was named when its bytes
    /// happened to spell it. Search never reads binary files, so the note
    /// must not name one either.
    #[test]
    fn a_big_binary_file_is_not_named_as_holding_the_query() {
        let tmp = tempfile::tempdir().unwrap();
        let limit = usize::try_from(tilth_core::program::source::MAX_FILE_SIZE).unwrap();
        let mut bytes = b"SQLite format 3\0".to_vec();
        bytes.resize(limit + 1, 0);
        bytes.extend_from_slice(b"\nneedle_target_fn\n");
        std::fs::write(tmp.path().join("data.db"), bytes).unwrap();
        for out in [
            answer_to(
                symbols("needle_target_fn"),
                Walk::new(tmp.path(), WalkConfig::default()),
                0,
                DEFAULT_BUDGET,
            ),
            answer_to(
                Find::Text("needle_target_fn"),
                Walk::new(tmp.path(), WalkConfig::default()),
                0,
                DEFAULT_BUDGET,
            ),
        ] {
            assert!(!out.contains("not searched"), "{out}");
        }
    }

    /// A minified bundle is one line. The check held a line of at most
    /// 1 MiB, so a 2 MB one-line file that holds the query near its start
    /// errored, the error was dropped, and the file was no longer named.
    /// Text and regex search read a minified file like any other and find
    /// the query on its one line.
    #[test]
    fn a_big_one_line_file_is_named_when_it_holds_the_query() {
        let tmp = tempfile::tempdir().unwrap();
        let mut bytes = b"var a=1;function needle_target_fn(){return a};".to_vec();
        bytes.resize(2_000_000, b'a');
        std::fs::write(tmp.path().join("bundle.js"), bytes).unwrap();
        let symbol = answer_to(
            symbols("needle_target_fn"),
            Walk::new(tmp.path(), WalkConfig::default()),
            0,
            DEFAULT_BUDGET,
        );
        assert!(symbol.contains("not searched: bundle.js"), "{symbol}");
        for (pattern, is_regex) in [("needle_target_fn", false), ("needle_t.rget_fn", true)] {
            let walk = Walk::new(tmp.path(), WalkConfig::default());
            let result = content::search(pattern, walk, is_regex, None, false).unwrap();
            let found: Vec<_> = result.matches.iter().map(|m| m.line).collect();
            assert_eq!(found, [1], "{pattern}");
            assert!(result.skipped.is_empty(), "{pattern}");
        }
    }

    /// A one-line file of 4 MB holds half a million hits, and a search
    /// prints one window of its one line, which counts the other hits on
    /// the part of the line it read. A file whose only hit lies past the
    /// first 500 KB of a line is named instead of answering "0 matches".
    #[test]
    fn a_long_line_prints_one_window_and_a_hit_past_its_bound_is_named() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("big.js"), "var a=1;".repeat(500_000)).unwrap();
        let walk = || Walk::new(tmp.path(), WalkConfig::default());
        let out = answer_to(Find::Text("var a=1"), walk(), 0, DEFAULT_BUDGET);
        assert_eq!(out.matches("### big.js:1 ").count(), 1, "{out}");
        assert!(out.contains(" more matches]"), "{out}");
        assert!(out.len() < 1000, "{} bytes: {out}", out.len());

        let pad = "x".repeat(2 * tilth_core::program::source::MAX_LINE_LEN);
        std::fs::write(tmp.path().join("past.js"), format!("{pad}needle_past")).unwrap();
        let out = answer_to(Find::Text("needle_past"), walk(), 0, DEFAULT_BUDGET);
        assert!(
            out.contains(
                "\n> 1 file holds `needle_past` past the first 500 KB of a line, \
                 which a text search does not read: past.js"
            ),
            "{out}"
        );
    }

    /// A text file is binary to tilth only when a NUL byte sits in its
    /// first 512 bytes, the rule the read path uses. The check stopped at
    /// any NUL, so a big log with one stray NUL in the middle was not named.
    /// Text search reads the log as text and finds the line past the NUL.
    #[test]
    fn a_big_log_with_a_stray_nul_is_named_when_it_holds_the_query() {
        let tmp = tempfile::tempdir().unwrap();
        let limit = usize::try_from(tilth_core::program::source::MAX_FILE_SIZE).unwrap();
        let filler = "2026-11-11 12:00:00 INFO a log line\n";
        let pad = filler.repeat(limit / filler.len() + 1);
        std::fs::write(
            tmp.path().join("app.log"),
            format!("{pad}\0stray\n{pad}needle_target_fn failed\n"),
        )
        .unwrap();
        let symbol = answer_to(
            symbols("needle_target_fn"),
            Walk::new(tmp.path(), WalkConfig::default()),
            0,
            DEFAULT_BUDGET,
        );
        assert!(symbol.contains("not searched: app.log"), "{symbol}");
        let walk = Walk::new(tmp.path(), WalkConfig::default());
        let content = content::search("needle_target_fn", walk, false, None, false).unwrap();
        let lines: Vec<_> = content.matches.iter().map(|m| m.line).collect();
        assert_eq!(lines, [2 * u32::try_from(pad.lines().count()).unwrap() + 2]);
        assert!(content.skipped.is_empty(), "{:?}", content.skipped);
    }

    /// The caller walk skipped big files with no word, so callers, grok and
    /// deps answered as if the big file did not exist. They name it now.
    #[test]
    fn caller_walks_name_a_big_file_that_holds_the_target() {
        let tmp = tempfile::tempdir().unwrap();
        let limit = usize::try_from(tilth_core::program::source::MAX_FILE_SIZE).unwrap();
        let filler = "// padding line to push the file over the size limit\n";
        let pad = filler.repeat(limit / filler.len() + 1);
        std::fs::write(
            tmp.path().join("lib.rs"),
            "pub fn big_callee() {}\nfn small_caller() { big_callee(); }\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("big.rs"),
            format!("{pad}fn big_caller() {{ crate::big_callee(); }}\n"),
        )
        .unwrap();
        std::fs::write(tmp.path().join("other_big.rs"), &pad).unwrap();

        let callers = answer_to(
            Find::Callers(Names::parse("big_callee").unwrap()),
            Walk::new(tmp.path(), WalkConfig::default()),
            0,
            DEFAULT_BUDGET,
        );
        let multi = answer_to(
            Find::Callers(Names::parse("big_callee,small_caller").unwrap()),
            Walk::new(tmp.path(), WalkConfig::default()),
            0,
            DEFAULT_BUDGET,
        );
        let request = crate::grok::Request {
            target: "big_callee".to_owned(),
            scope: crate::scope::Scope::Dir(tmp.path().to_path_buf()),
            fallback: None,
            full: false,
            budget: None,
        };
        let grok = crate::grok::grok(
            &request,
            &BloomFilterCache::new(),
            WalkConfig::default(),
            &crate::config::Config::default(),
        )
        .unwrap();
        let request = crate::deps::Request {
            path: tmp.path().join("lib.rs"),
            scope: tmp.path().to_path_buf(),
            fallback: None,
            full: false,
            budget: None,
        };
        let deps =
            crate::deps::deps(&request, &BloomFilterCache::new(), WalkConfig::default()).unwrap();
        for (held, out) in [
            ("`big_callee`", callers),
            ("`big_callee`", multi),
            ("`big_callee`", grok),
            ("a name from `lib.rs`", deps),
        ] {
            let note =
                format!("\n> 1 file over 500 KB contains {held} and was not searched: big.rs");
            assert!(out.contains(&note), "the skipped file must be named: {out}");
            assert!(!out.contains("other_big.rs"), "{out}");
        }
    }

    /// A qualified query's notes say what they know. A big file was named as
    /// holding "the query" when it held only the bare name, and dotted text
    /// such as `res.send` got "No `send` is defined in `res`" when nothing
    /// but free definitions of `send` exist: `res` is a variable, not an
    /// owner. The owner note stays for a qualifier that names the wrong type.
    #[test]
    fn a_qualified_query_notes_only_what_holds() {
        let tmp = tempfile::tempdir().unwrap();
        let limit = usize::try_from(tilth_core::program::source::MAX_FILE_SIZE).unwrap();
        let filler = "// padding line to push the file over the size limit\n";
        let pad = filler.repeat(limit / filler.len() + 1);
        std::fs::write(tmp.path().join("big.rs"), format!("{pad}fn run() {{}}\n")).unwrap();
        std::fs::write(
            tmp.path().join("m.rs"),
            "pub struct A;\nimpl A {\n    pub fn run(&self) {}\n}\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("response.js"),
            "var send = require('send');\nfunction reply(res) {\n  res.send('ok');\n}\n",
        )
        .unwrap();

        let out = answer_to(
            symbols("B::run"),
            Walk::new(tmp.path(), WalkConfig::default()),
            0,
            DEFAULT_BUDGET,
        );
        assert!(out.contains("not searched: big.rs"), "{out}");
        assert!(out.contains("contains `run` and was"), "{out}");
        assert!(out.contains("No `run` is defined in `B`"), "{out}");

        let out = answer_to(
            symbols("res.send"),
            Walk::new(tmp.path(), WalkConfig::default()),
            0,
            DEFAULT_BUDGET,
        );
        assert!(out.contains("response.js:3"), "{out}");
        assert!(!out.contains("is defined in"), "{out}");

        // Each target of a caller search is looked for by its bare name.
        let out = answer_to(
            Find::Callers(Names::parse("A.run,start,B::run").unwrap()),
            Walk::new(tmp.path(), WalkConfig::default()),
            0,
            DEFAULT_BUDGET,
        );
        let note = "contains `run` and was not searched: big.rs";
        assert_eq!(out.matches(note).count(), 2, "{out}");
        assert_eq!(out.matches("not searched").count(), 2, "{out}");
    }

    /// A qualified symbol query counts the usages that spell its text, and
    /// its header says so on the line below. `Engine::run` called as
    /// `e.run()` read "1 definition, 0 usages", a zero that was never
    /// counted. The CLI, MCP and comma paths carry the same line.
    #[test]
    fn a_qualified_query_says_its_usages_are_its_text() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("engine.rs"),
            "pub struct Engine;\nimpl Engine {\n    pub fn run(&self) {}\n}\n\
             pub fn drive(e: Engine) {\n    e.run();\n}\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("svc.py"),
            "class Cache:\n    def get(self, key):\n        return key\n\n\
             def use(c):\n    return c.get(\"a\")\n",
        )
        .unwrap();
        let walk = Walk::new(tmp.path(), WalkConfig::default());
        let note = |query: &str, name: &str| {
            format!(
                "> Usages match the text `{query}`, not calls through a receiver; callers \
                 finds those by the name `{name}`."
            )
        };
        let second_line = |out: &str| out.lines().nth(1).unwrap_or_default().to_string();

        for (query, name) in [("Engine::run", "run"), ("Cache.get", "get")] {
            let out = answer_to(symbols(query), walk, 0, DEFAULT_BUDGET);
            assert!(out.contains("(1 definition, 0 usages)"), "{out}");
            assert_eq!(second_line(&out), note(query, name), "{out}");
        }

        let multi = answer_to(symbols("Engine::run,Cache.get"), walk, 0, DEFAULT_BUDGET);
        for (section, (query, name)) in multi
            .split("\n\n---\n")
            .zip([("Engine::run", "run"), ("Cache.get", "get")])
        {
            assert_eq!(second_line(section), note(query, name), "{multi}");
        }

        // What counts its own claim carries no such line: a bare query, a
        // content search, and a header with no definition, which states no
        // usage count.
        let no_owner = answer_to(symbols("Gamma::run"), walk, 0, DEFAULT_BUDGET);
        assert!(no_owner.contains("0 matches"), "{no_owner}");
        assert_eq!(second_line(&no_owner), "", "{no_owner}");
        let bare = answer_to(symbols("run"), walk, 0, DEFAULT_BUDGET);
        assert_eq!(second_line(&bare), "", "{bare}");
        let content = answer_to(Find::Text("Engine::run"), walk, 0, DEFAULT_BUDGET);
        assert!(!content.contains("Usages match"), "{content}");
    }

    /// The footer block under `heading` in `out`, up to the next blank line.
    fn footer_block<'a>(out: &'a str, heading: &str) -> &'a str {
        let start = out
            .find(heading)
            .unwrap_or_else(|| panic!("no {heading} block: {out}"));
        let block = &out[start..];
        block.find("\n\n").map_or(block, |end| &block[..end])
    }

    /// An expanded `target` whose body calls `free` free functions and
    /// reads `fields` fields of its own type.
    fn expand_target(free: usize, fields: usize) -> String {
        let tmp = tempfile::tempdir().unwrap();
        let mut src = String::new();
        for i in 0..free {
            let _ = writeln!(src, "fn f{i}() {{}}");
        }
        src.push_str("struct S {\n");
        for i in 0..fields {
            let _ = writeln!(src, "    m{i}: u8,");
        }
        src.push_str("}\nimpl S {\n    fn target(&self) {\n");
        for i in 0..free {
            let _ = writeln!(src, "        f{i}();");
        }
        for i in 0..fields {
            let _ = writeln!(src, "        self.m{i};");
        }
        src.push_str("    }\n}\n");
        std::fs::write(tmp.path().join("lib.rs"), src).unwrap();
        answer_to(
            symbols("target"),
            Walk::new(tmp.path(), WalkConfig::default()),
            1,
            DEFAULT_BUDGET,
        )
    }

    /// The `-- calls --` footer stopped at eight callees and said nothing
    /// of the rest (#330).
    #[test]
    fn the_calls_footer_counts_the_callees_it_leaves_out() {
        let out = expand_target(enrich::CALLS_SHOWN + 1, 0);
        let calls = footer_block(&out, "-- calls --");
        assert_eq!(
            calls.lines().count(),
            1 + enrich::CALLS_SHOWN + 1,
            "{calls}"
        );
        assert!(calls.ends_with("\n  ... and 1 more"), "{calls}");

        let out = expand_target(enrich::CALLS_SHOWN, 0);
        let calls = footer_block(&out, "-- calls --");
        assert_eq!(calls.lines().count(), 1 + enrich::CALLS_SHOWN, "{calls}");
        assert!(!calls.contains("more"), "{calls}");
    }

    /// A callee that only its name ties to the call says so, on both hops, and
    /// one whose name two types share is counted. A call of the same name on
    /// another type is no call of the definition itself.
    #[test]
    fn the_calls_footer_marks_the_callees_found_by_name() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("till.rs"),
            "struct Till;\nimpl Till {\n    fn ring(&self, book: &Book) { book.note(); }\n    fn close(&self) {}\n    fn target(&self) {}\n}\nstruct Book;\nimpl Book {\n    fn note(&self) {}\n    fn close(&self) {}\n}\nfn target(a: Till) {\n    a.ring();\n    a.close();\n    a.target();\n}\n",
        )
        .unwrap();
        let out = answer_to(
            symbols("target"),
            Walk::new(tmp.path(), WalkConfig::default()),
            2,
            DEFAULT_BUDGET,
        );
        assert_eq!(
            footer_block(&out, "-- calls --"),
            "-- calls --\n  \
             ring  till.rs:3-3  fn ring(&self, book: &Book) (by name)\n    \
             -> note  till.rs:9-9  fn note(&self) (by name)\n  \
             target  till.rs:5-5  fn target(&self) (by name)\n  \
             ... and 1 more by name only"
        );
    }

    /// An expanded `target` that calls one function per entry of `hubs`,
    /// each of which calls as many leaf functions as its entry says.
    fn expand_hubs(hubs: &[usize]) -> String {
        let tmp = tempfile::tempdir().unwrap();
        let mut src = String::new();
        for (h, &leaves) in hubs.iter().enumerate() {
            let _ = writeln!(src, "fn hub{h}() {{");
            for l in 0..leaves {
                let _ = writeln!(src, "    leaf{h}_{l}();");
            }
            src.push_str("}\n");
            for l in 0..leaves {
                let _ = writeln!(src, "fn leaf{h}_{l}() {{}}");
            }
        }
        src.push_str("fn target() {\n");
        for h in 0..hubs.len() {
            let _ = writeln!(src, "    hub{h}();");
        }
        src.push_str("}\n");
        std::fs::write(tmp.path().join("lib.rs"), src).unwrap();
        answer_to(
            symbols("target"),
            Walk::new(tmp.path(), WalkConfig::default()),
            1,
            DEFAULT_BUDGET,
        )
    }

    /// The second-hop `->` lines share one budget, and a callee it cut
    /// lost its calls without a word (#343).
    #[test]
    fn the_calls_footer_counts_the_second_hop_calls_it_leaves_out() {
        let out = expand_hubs(&[enrich::CHILDREN_SHOWN + 1]);
        let calls = footer_block(&out, "-- calls --");
        assert_eq!(
            calls.lines().count(),
            2 + enrich::CHILDREN_SHOWN + 1,
            "{calls}"
        );
        assert!(calls.ends_with("\n    ... and 1 more"), "{calls}");

        let out = expand_hubs(&[enrich::CHILDREN_SHOWN]);
        let calls = footer_block(&out, "-- calls --");
        assert_eq!(calls.lines().count(), 2 + enrich::CHILDREN_SHOWN, "{calls}");
        assert!(!calls.contains("more"), "{calls}");

        // The budget runs out at the first hub, and the second still counts
        // the calls it no longer shows.
        let out = expand_hubs(&[enrich::CHILDREN_SHOWN, 2]);
        let calls = footer_block(&out, "-- calls --");
        assert!(
            calls.ends_with("\n  hub1  lib.rs:33-36  fn hub1()\n    ... and 2 more"),
            "{calls}"
        );
    }

    /// A callee the footer hides spent the second-hop budget, so the
    /// callees it shows had none left (#343). Here `target` calls a local
    /// `hub` with a full budget's worth of calls and `enrich::CALLS_SHOWN` imported
    /// functions, which the footer lists first and so leaves `hub` out.
    #[test]
    fn the_second_hop_budget_goes_to_the_callees_the_footer_shows() {
        let tmp = tempfile::tempdir().unwrap();
        let mut b = String::new();
        for i in 0..enrich::CALLS_SHOWN {
            let _ = writeln!(b, "def f{i}():\n    g{i}()\n\ndef g{i}():\n    pass\n");
        }
        std::fs::write(tmp.path().join("b.py"), b).unwrap();
        let imported: Vec<String> = (0..enrich::CALLS_SHOWN).map(|i| format!("f{i}")).collect();
        let mut a = format!("from b import {}\n\ndef hub():\n", imported.join(", "));
        for l in 0..enrich::CHILDREN_SHOWN {
            let _ = writeln!(a, "    leaf{l}()");
        }
        for l in 0..enrich::CHILDREN_SHOWN {
            let _ = writeln!(a, "\ndef leaf{l}():\n    pass");
        }
        a.push_str("\ndef target():\n    hub()\n");
        for f in &imported {
            let _ = writeln!(a, "    {f}()");
        }
        std::fs::write(tmp.path().join("a.py"), a).unwrap();
        let out = answer_to(
            symbols("target"),
            Walk::new(tmp.path(), WalkConfig::default()),
            1,
            DEFAULT_BUDGET,
        );
        let calls = footer_block(&out, "-- calls --");
        for i in 0..enrich::CALLS_SHOWN {
            assert!(calls.contains(&format!("\n    -> g{i}  b.py:")), "{calls}");
        }
        assert!(calls.ends_with("\n  ... and 1 more"), "{calls}");
    }

    /// The `-- siblings --` footer stopped at six and said nothing of the
    /// rest (#330).
    #[test]
    fn the_siblings_footer_counts_the_siblings_it_leaves_out() {
        let out = expand_target(0, enrich::SIBLINGS_SHOWN + 1);
        let siblings = footer_block(&out, "-- siblings --");
        assert_eq!(
            siblings.lines().count(),
            1 + enrich::SIBLINGS_SHOWN + 1,
            "{siblings}"
        );
        assert!(siblings.ends_with("\n  ... and 1 more"), "{siblings}");

        let out = expand_target(0, enrich::SIBLINGS_SHOWN);
        let siblings = footer_block(&out, "-- siblings --");
        assert_eq!(
            siblings.lines().count(),
            1 + enrich::SIBLINGS_SHOWN,
            "{siblings}"
        );
        assert!(!siblings.contains("more"), "{siblings}");
    }

    /// A method called through `self` stood in both footers, on the same line
    /// of the same file.
    #[test]
    fn a_sibling_that_is_called_is_listed_among_the_calls_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let src = "struct S { kept: u8 }\nimpl S {\n    fn step(&self, n: u8) {}\n    \
                   fn target(&self) {\n        self.step(self.kept);\n    }\n}\n";
        std::fs::write(tmp.path().join("lib.rs"), src).unwrap();
        let walk = Walk::new(tmp.path(), WalkConfig::default());
        let out = answer_to(symbols("target"), walk, 1, DEFAULT_BUDGET);
        let calls = footer_block(&out, "-- calls --");
        assert!(calls.contains("step  lib.rs:3-3"), "{calls}");
        let siblings = footer_block(&out, "-- siblings --");
        assert_eq!(siblings, "-- siblings --\n  kept  lib.rs:1-1  kept: u8");
    }

    /// The "File overview" a search adds for a file named after the query
    /// came from a walk of its own, which saw files the search walk hides:
    /// `SKIP_DIRS`, `.tilthignore`, and gitignore whichever way the call set
    /// it (#347). It must visit what the search walk visits.
    #[test]
    fn basename_overview_visits_only_what_the_search_walk_visits() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir(root.join(".git")).unwrap();
        for dir in ["node_modules/pkg", "tilthignored", "gitignored", "src"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join(".tilthignore"), "tilthignored/\n").unwrap();
        std::fs::write(root.join(".gitignore"), "gitignored/\n").unwrap();
        // Each file is named after its query and holds no match for it, so
        // only the fallback walk can find it.
        for file in [
            "node_modules/pkg/skipped.rs",
            "tilthignored/tilthhidden.rs",
            "gitignored/githidden.rs",
            "src/visible.rs",
        ] {
            std::fs::write(root.join(file), "fn other() {}\n").unwrap();
        }

        let gitignore = |respect_gitignore| WalkConfig {
            respect_gitignore,
            ..WalkConfig::default()
        };
        let cases = [
            ("visible", None, gitignore(false), Some("src/visible.rs")),
            ("skipped", None, gitignore(false), None),
            ("tilthhidden", None, gitignore(false), None),
            ("githidden", None, gitignore(true), None),
            (
                "githidden",
                None,
                gitignore(false),
                Some("gitignored/githidden.rs"),
            ),
            ("visible", Some("*.py"), gitignore(false), None),
        ];
        for (query, glob, config, want) in cases {
            let walk = Walk {
                scope: root,
                file: None,
                glob,
                config,
            };
            let out = answer_to(symbols(query), walk, 0, DEFAULT_BUDGET);
            let shown = out
                .lines()
                .find_map(|line| line.strip_prefix("## File overview: "))
                .and_then(|rest| rest.split(" (").next());
            assert_eq!(shown, want, "{query:?} with {walk:?}: {out}");
        }
    }

    /// Of the files the query names, the overview shows code before what is
    /// none, and a source before what is compiled from it, whether the names
    /// come from the hits or from the walk.
    #[test]
    fn the_overview_shows_the_source_of_the_files_its_query_names() {
        for text in ["class Ledger {};\n", "class Other {};\n"] {
            for (files, want) in [
                (["ledger.adoc", "ledger.cc"], "ledger.cc"),
                (["ledger.adoc", "ledger.mjs"], "ledger.mjs"),
                (["ledger.js", "ledger.ts"], "ledger.ts"),
                (["ledger.cjs", "ledger.cts"], "ledger.cts"),
                (["ledger.js", "ledger.kts"], "ledger.kts"),
            ] {
                let dir = folder(&files.map(|file| (file, text)));
                let walk = Walk::new(dir.path(), WalkConfig::default());
                let out = answer_to(symbols("ledger"), walk, 0, DEFAULT_BUDGET);
                let shown = format!("## File overview: {want} (");
                assert!(out.contains(&shown), "{files:?} holding {text:?}: {out}");
            }
        }
    }

    /// `text` after enough comment lines to put the file over the parse limit.
    fn over_limit(text: &str) -> String {
        let filler = "// padding line to push the file over the size limit\n";
        let limit = usize::try_from(tilth_core::program::source::MAX_FILE_SIZE).unwrap();
        filler.repeat(limit / filler.len() + 1) + text
    }

    /// A folder holding `files`, each a name and its text.
    fn folder(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        dir
    }

    /// What the CLI answers `query` in `dir`, with no flags.
    fn cli(query: &str, dir: &Path) -> Result<String, Error> {
        asked(None, query, dir)
    }

    /// What the CLI answers `query` in `dir`, with no flag but `--kind`.
    fn asked(kind: Option<Kind>, query: &str, dir: &Path) -> Result<String, Error> {
        let walk = Walk::new(dir, WalkConfig::default());
        let flags = crate::Flags {
            kind,
            ..crate::Flags::default()
        };
        crate::run(query, walk, flags, &OutlineCache::new())
    }

    /// The caller search of `names` in `dir`.
    fn callers_in(names: &str, dir: &Path, budget: u64) -> String {
        let find = Find::Callers(Names::parse(names).unwrap());
        answer_to(find, Walk::new(dir, WalkConfig::default()), 0, budget)
    }

    /// A module of 60 lines and more: `helper` calls `probe` twice, and each
    /// of two test functions once.
    fn probe_module() -> tempfile::TempDir {
        let filler = lines(50, |i| format!("    let filler_{i} = {i};\n"));
        folder(&[(
            "a.rs",
            &format!(
                "mod tests {{\n    fn helper() {{\n        probe(1);\n        probe(2);\n    {filler}    }}\n\n    \
                 fn first() {{\n        probe(3);\n    }}\n\n    fn second() {{\n        probe(4);\n    }}\n}}\n"
            ),
        )])
    }

    /// Hits joined into one entry each print their line, with no slot for
    /// source.
    #[test]
    fn a_group_shows_the_line_of_each_hit() {
        let dir = probe_module();
        for find in [Find::Text("probe("), symbols("probe")] {
            let walk = Walk::new(dir.path(), WalkConfig::default());
            let out = answer_to(find, walk, 0, DEFAULT_BUDGET);
            for line in [
                "-> [3]           probe(1);",
                "-> [4]           probe(2);",
                "-> [58]           probe(3);",
                "-> [62]           probe(4);",
            ] {
                assert!(out.contains(line), "{line} is missing: {out}");
            }
        }
    }

    /// Usages share an entry only in the same innermost scope: not in two
    /// functions of a module, and not in two functions of one name.
    #[test]
    fn usages_are_grouped_by_their_innermost_scope() {
        let dir = probe_module();
        let walk = Walk::new(dir.path(), WalkConfig::default());
        let out = answer_to(symbols("probe"), walk, 0, DEFAULT_BUDGET);
        for heading in [
            "### a.rs:3,4 [2 usages in function tests.helper]",
            "### a.rs:58 [usage in function tests.first]",
            "### a.rs:62 [usage in function tests.second]",
        ] {
            assert!(out.contains(heading), "{heading} is missing: {out}");
        }

        let dir = folder(&[
            (
                "A.java",
                "class A {\n    void run(int a) {\n        probe(a);\n    }\n    void run(long a) {\n        probe(a);\n    }\n}\n",
            ),
            (
                "a.md",
                "# Use\n\n## Notes\n\nCall probe.\n\n## Notes\n\nCall probe.\n",
            ),
        ]);
        let walk = Walk::new(dir.path(), WalkConfig::default());
        let out = answer_to(symbols("probe"), walk, 0, DEFAULT_BUDGET);
        assert_eq!(out.matches("[usage in function A.run]").count(), 2, "{out}");
        assert_eq!(out.matches("[usage in §Notes]").count(), 2, "{out}");
    }

    /// A definition's heading names the type or module that holds it, which
    /// its own lines do not show.
    #[test]
    fn a_definition_names_its_owner() {
        let dir = folder(&[
            ("a.rs", "impl<T> Store<T> {\n    fn probe(&self) {}\n}\n"),
            ("b.py", "class Shop:\n    def probe(self):\n        pass\n"),
            ("c.ex", "defmodule My.App do\n  def probe(x), do: x\nend\n"),
            ("d.go", "package d\n\nfunc (s *Server) probe() {}\n"),
            ("e.js", "function probe() {}\n"),
        ]);
        let walk = Walk::new(dir.path(), WalkConfig::default());
        let out = answer_to(symbols("probe"), walk, 0, DEFAULT_BUDGET);
        for heading in [
            "### a.rs:2-2 [definition in Store]",
            "### b.py:2-3 [definition in Shop]",
            "### c.ex:2-2 [definition in My.App]",
            "### d.go:3-3 [definition in Server]",
            "### e.js:1-1 [definition]",
        ] {
            assert!(out.contains(heading), "{heading} is missing: {out}");
        }
        let walk = Walk::new(dir.path(), WalkConfig::default());
        let out = answer_to(symbols("Store::probe"), walk, 0, DEFAULT_BUDGET);
        assert!(out.contains("[definition in Store]"), "{out}");
    }

    /// A line a text or regex search finds may define the function it is in,
    /// so it is no usage of it: the answer calls it a match.
    #[test]
    fn a_text_hit_on_a_definition_is_a_match_and_no_usage() {
        let dir = folder(&[("a.rs", "fn probe() {\n    probe();\n}\n")]);
        for find in [Find::Text("probe("), Find::Regex(r"probe\(".into())] {
            let walk = Walk::new(dir.path(), WalkConfig::default());
            let out = answer_to(find, walk, 0, DEFAULT_BUDGET);
            assert!(
                out.contains("### a.rs:1,2 [2 matches in function probe]"),
                "{out}"
            );
        }
    }

    /// A group shows ten lines either side of its hits, as single hits do: a
    /// slot for each hit that the lines around an earlier one do not hold.
    #[test]
    fn a_group_shows_source_while_slots_are_left() {
        let far = lines(100, |i| format!("    let far_{i} = {i};\n"));
        let text = format!(
            "fn f() {{\n    probe(1);\n    probe(2);\n{far}    probe(3);\n{far}    probe(4);\n}}\n"
        );
        let dir = folder(&[("a.rs", &text)]);
        let at = |expand| {
            let walk = Walk::new(dir.path(), WalkConfig::default());
            answer_to(Find::Text("probe("), walk, expand, DEFAULT_BUDGET)
        };
        let one = at(1);
        assert!(one.contains("```a.rs:1-13\n"), "{one}");
        assert!(one.contains("   3 |     probe(2);"), "{one}");
        assert!(one.contains("-> [104]       probe(3);"), "{one}");
        let two = at(2);
        assert!(two.contains("```a.rs:1-114\n"), "{two}");
        assert!(two.contains("lines omitted)"), "{two}");
        assert!(two.contains(" 104 |     probe(3);"), "{two}");
        assert!(two.contains("-> [205]       probe(4);"), "{two}");
        for out in [one, two] {
            let shown = |line: &str| out.matches(line).count();
            for call in ["probe(1);", "probe(2);", "probe(3);", "probe(4);"] {
                assert_eq!(shown(call), 1, "{call} prints once: {out}");
            }
        }
    }

    /// A match in a code file of one long line shows the window around it,
    /// not the start of the line.
    #[test]
    fn a_hit_in_a_long_line_of_code_shows_the_window_around_it() {
        let line = lines(3000, |i| format!("let v{i}=probe{i}();"));
        let dir = folder(&[("a.js", &line)]);
        for expand in [0, 2] {
            let walk = Walk::new(dir.path(), WalkConfig::default());
            let out = answer_to(Find::Text("probe2000("), walk, expand, DEFAULT_BUDGET);
            assert!(out.contains("let v2000=probe2000();"), "{out}");
        }
    }

    /// Two names called in one function: its body prints under the first,
    /// and the second points up at it.
    #[test]
    fn a_caller_search_prints_a_body_once_across_its_names() {
        let dir = folder(&[(
            "a.rs",
            "fn both() {\n    alpha();\n    beta();\n    beta();\n}\n\nfn other() {\n    beta();\n}\n",
        )]);
        let find = Find::Callers(Names::parse("alpha,beta").unwrap());
        let walk = Walk::new(dir.path(), WalkConfig::default());
        let out = answer_to(find, walk, 2, DEFAULT_BUDGET);
        assert_eq!(out.matches("fn both()").count(), 1, "{out}");
        assert_eq!(out.matches("[shown above] a.rs:1-5").count(), 2, "{out}");
        assert!(out.contains(">    8 |     beta();"), "{out}");
    }

    #[test]
    fn a_name_only_a_skipped_file_calls_gets_that_file_and_no_other_cause() {
        let big = over_limit("fn f99() { f100(); }\nfn f100() {}\n");
        let dir = folder(&[("huge.rs", &big), ("small.rs", "fn small() {}\n")]);
        for budget in [1, DEFAULT_BUDGET] {
            assert_eq!(
                callers_in("f100", dir.path(), budget),
                format!(
                    "# Callers of \"f100\" in {} — no call site found in the files searched\n\n\
                     > 1 file over 500 KB contains `f100` and was not searched: huge.rs\n\
                     > A text search reads a file of any size: `tilth_search` with query \"f100\" \
                     and kind \"content\", or `tilth '/\\bf100\\b/'` on the command line.",
                    tilth_core::program::shown::path(dir.path())
                )
            );
        }
        let walk = Walk::new(dir.path(), WalkConfig::default());
        let call = "fn f99() { f100(); }";
        let mcp = answer_to(Find::Text("f100"), walk, 0, DEFAULT_BUDGET);
        assert!(mcp.contains(call), "{mcp}");
        let command = cli(r"/\bf100\b/", dir.path()).unwrap();
        assert!(command.contains(call), "{command}");
    }

    #[test]
    fn each_name_of_a_caller_search_speaks_only_of_the_files_that_hold_it() {
        let dir = folder(&[
            ("one.rs", &over_limit("fn a() { only_one(); called(); }\n")),
            ("two.rs", &over_limit("fn b() { only_two(); }\n")),
            (
                "small.rs",
                "fn called() {}\nfn c() { called(); }\nfn quiet() {}\n",
            ),
        ]);
        for budget in [1, DEFAULT_BUDGET] {
            let out = callers_in("only_one,called,quiet,only_two,absent", dir.path(), budget);
            let parts: Vec<&str> = out.split("# Callers of ").skip(1).collect();
            let [only_one, called, quiet, only_two, absent] = parts[..] else {
                panic!("five parts: {out}");
            };
            for (part, name, file) in [
                (only_one, "only_one", "one.rs"),
                (called, "called", "one.rs"),
                (only_two, "only_two", "two.rs"),
            ] {
                let note = format!(
                    "\n> 1 file over 500 KB contains `{name}` and was not searched: {file}\n"
                );
                assert!(part.contains(&note), "{part}");
                assert!(!part.contains("reachable via"), "{part}");
            }
            assert!(called.contains("1 call site"), "{called}");
            assert!(quiet.contains("reachable via"), "{quiet}");
            assert!(absent.contains("does not appear anywhere"), "{absent}");
            for part in [quiet, absent] {
                assert!(!part.contains("not searched"), "{part}");
            }
        }
    }

    #[test]
    fn the_second_hop_counts_at_least_what_it_found_when_it_skipped_a_file() {
        let small = "fn target() {}\nfn mid() { target(); }\nfn top() { mid(); }\n";
        let whole = folder(&[("small.rs", small)]);
        let out = callers_in("target", whole.path(), DEFAULT_BUDGET);
        assert!(out.contains("\n2 functions affected"), "{out}");
        let part = folder(&[
            ("small.rs", small),
            ("big.rs", &over_limit("fn far() { mid(); }\n")),
        ]);
        let out = callers_in("target", part.path(), DEFAULT_BUDGET);
        assert!(out.contains("\nat least 2 functions affected"), "{out}");
    }

    #[test]
    fn a_minified_file_is_named_when_nothing_else_holds_the_name() {
        // Skipped by its content: over 100 KB with its first lines unbroken.
        let bundle = format!("function packed_sym(){{}}{}", "var a=1;".repeat(15_000));
        let dir = folder(&[
            ("x.min.js", "function needle_sym(){}\nfunction shared(){}"),
            ("bundle.js", &bundle),
            ("other.min.js", "function my_needle_sym(){}"),
            ("a.js", "function shared(){}\n"),
        ]);
        for (name, file) in [("needle_sym", "x.min.js"), ("packed_sym", "bundle.js")] {
            let note =
                format!("\n\n> 1 minified file contains `{name}` and was not searched: {file}\n");
            for budget in [1, DEFAULT_BUDGET] {
                let walk = Walk::new(dir.path(), WalkConfig::default());
                let out = answer_to(symbols(name), walk, 0, budget);
                assert!(out.contains(&note), "{out}");
            }
            let out = cli(name, dir.path()).unwrap();
            assert!(out.contains(&note), "{out}");
        }
        for name in ["shared", "sym"] {
            let walk = Walk::new(dir.path(), WalkConfig::default());
            let out = answer_to(symbols(name), walk, 0, DEFAULT_BUDGET);
            assert!(!out.contains("minified"), "{out}");
        }
    }

    /// A search for a definition on the side of a merge conflict that a parse
    /// leaves out names the side: the hits call its line a usage, or, for a
    /// qualified name, there are none.
    #[test]
    fn a_search_names_the_unread_side_of_a_conflict_that_defines_the_name() {
        let method = "struct S;\nimpl S {\n<<<<<<< HEAD\n    fn one(&self) {\n        1;\n=======\n    \
                      fn two(&self) {\n        2;\n>>>>>>> topic\n    }\n}\n";
        let of_trait =
            "trait T {}\n<<<<<<< HEAD\nimpl T for A {\n=======\nimpl T for B {\n>>>>>>> topic\n}\n";
        let dir = folder(&[
            ("a.rs", UNREAD_THEIRS_FIXTURE),
            ("m.rs", method),
            ("impls.rs", of_trait),
        ]);
        let walk = Walk::new(dir.path(), WalkConfig::default());
        for (query, name, side) in [
            ("theirs", "theirs", "a.rs:7-8"),
            ("two", "two", "m.rs:7-8"),
            ("S::two", "two", "m.rs:7-8"),
        ] {
            let note = format!(
                "\n\n> 1 side of a merge conflict holds a definition of `{name}` and was not read: {side}\n"
            );
            for out in [
                answer_to(symbols(query), walk, 2, 1),
                answer_to(symbols(query), walk, 0, DEFAULT_BUDGET),
                cli(query, dir.path()).unwrap(),
            ] {
                assert!(out.contains(&note), "{query}: {out}");
            }
        }
        // A name the side only uses is found where it is defined.
        for query in ["shared", "ours", "one", "S", "T", "absent"] {
            let out = answer_to(symbols(query), walk, 0, DEFAULT_BUDGET);
            assert!(!out.contains("conflict"), "{query}: {out}");
        }
    }

    /// An empty answer says what was not searched before it shows the file
    /// the query names or the definitions other owners hold.
    #[test]
    fn an_empty_answer_leads_with_what_was_not_searched() {
        let past = "x".repeat(2 * tilth_core::program::source::MAX_LINE_LEN) + " gadget";
        let dir = folder(&[
            ("gadget.rs", "fn unrelated() {}\n"),
            ("big.rs", &over_limit("fn gadget() {}\nfn run() {}\n")),
            ("m.rs", "struct A;\nimpl A { fn run(&self) {} }\n"),
        ]);
        let answers = |find| {
            let walk = Walk::new(dir.path(), WalkConfig::default());
            answer_to(find, walk, 0, DEFAULT_BUDGET)
        };
        let leads = |out: &str, note: &str, rest: &str| {
            let (header, after) = out.split_once("\n\n").unwrap();
            assert!(header.ends_with("0 matches"), "{out}");
            assert!(after.starts_with(note), "{out}");
            assert!(after.contains(rest), "{out}");
        };
        let symbol = "> 1 file over 500 KB contains";
        leads(&answers(symbols("gadget")), symbol, "## File overview");
        leads(
            &answers(symbols("B::run")),
            symbol,
            "\n\n> No `run` is defined in `B` in the files searched. Definitions of `run`: A::run",
        );
        std::fs::remove_file(dir.path().join("big.rs")).unwrap();
        std::fs::write(dir.path().join("past.js"), past).unwrap();
        leads(
            &answers(Find::Text("gadget")),
            "> 1 file holds `gadget` past the first 500 KB of a line",
            "## File overview",
        );
    }

    /// The CLI's guess at a path or a phrase ended in "not found", or in a
    /// bare "0 matches", though a file holds it past the part of a line a
    /// text search reads.
    #[test]
    fn a_guess_names_the_file_that_holds_it_past_the_line_bound() {
        let pad = "x".repeat(2 * tilth_core::program::source::MAX_LINE_LEN);
        let dir = folder(&[("past.js", &format!("{pad} lib/gadget beta or alpha"))]);
        for (query, held) in [
            ("lib/gadget", "`lib/gadget`"),
            ("alpha beta", "`alpha` or `beta`"),
        ] {
            let out = cli(query, dir.path()).unwrap();
            let note = format!("0 matches\n\n> 1 file holds {held} past the first 500 KB");
            assert!(out.contains(&note), "{out}");
        }
    }

    /// Every way the CLI reads a query as text or a name says how to ask for
    /// the pattern, when the pattern finds something, and so does a declared
    /// kind.
    #[test]
    fn an_empty_cli_answer_names_the_pattern_that_finds_something() {
        let dir = folder(&[("m.rs", "use a/b;\nfn probe() {}\nfn other() {}\n")]);
        for (query, matches) in [
            ("^use ", "1 match"),
            ("probe()|other()", "2 matches"),
            ("^use$|^fn", "2 matches"),
            ("b;$", "1 match"),
            ("absent|a/b", "1 match"),
        ] {
            let note = format!(
                "0 matches\n\n> Read as literal text. `--kind regex` reads it as a pattern: {matches}."
            );
            for kind in [None, Some(Kind::Content), Some(Kind::Symbol)] {
                let out = asked(kind, query, dir.path()).unwrap();
                assert!(out.contains(&note), "{kind:?}: {out}");
            }
            let found = asked(Some(Kind::Regex), query, dir.path()).unwrap();
            assert!(found.contains(&format!("— {matches}\n")), "{found}");
        }
        let nothing = cli("^absent ", dir.path()).unwrap();
        assert!(nothing.contains("0 matches\n\n("), "{nothing}");
        assert!(matches!(
            cli("absent|a/c", dir.path()),
            Err(Error::NotFound { .. })
        ));
    }

    /// The CLI guesses that names with commas between them are a list, and
    /// each name's header says so. Anything else with a comma is one text.
    #[test]
    fn a_cli_comma_splits_names_and_no_text() {
        let dir = folder(&[("m.rs", "call(res, req);\n// TODO, FIXME: both\n")]);
        for (query, read) in [
            ("TODO, FIXME", &["TODO", "FIXME"][..]),
            ("(res, req)", &["(res, req)"]),
            ("FIXME: a, b", &["FIXME: a, b"]),
        ] {
            let out = cli(query, dir.path()).unwrap();
            let headers = out.lines().filter(|line| line.starts_with("# Search: "));
            let names: Vec<_> = headers.map(|h| h.split('"').nth(1).unwrap()).collect();
            assert_eq!(names, read, "{out}");
        }
        let out = asked(Some(Kind::Callers), "call, res", dir.path()).unwrap();
        assert_eq!(out.matches("# Callers of ").count(), 2, "{out}");
    }

    #[test]
    fn a_line_cut_at_the_read_bound_counts_at_least_what_it_read() {
        let bound = tilth_core::program::source::MAX_LINE_LEN;
        let whole = format!("{}{}", "hit ".repeat(3), "x".repeat(bound - 12));
        let dir = folder(&[("cut.txt", &"hit ".repeat(bound))]);
        let search = |dir: &Path| {
            let walk = Walk::new(dir, WalkConfig::default());
            answer_to(Find::Text("hit"), walk, 0, DEFAULT_BUDGET)
        };
        let out = search(dir.path());
        assert!(
            out.contains("… [at least 499999 chars, at least 124999 more matches]"),
            "{out}"
        );
        let dir = folder(&[("whole.txt", &whole)]);
        let out = search(dir.path());
        assert!(out.contains("… [500000 chars, 2 more matches]"), "{out}");
    }
}

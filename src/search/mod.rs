mod answer;
pub mod blast;
pub mod callers;
pub mod content;
pub mod deps;
mod enrich;
pub mod facets;
mod fit;
pub mod glob;
pub(crate) mod print;
pub mod rank;
#[cfg(test)]
pub(crate) mod spec_tests;
pub mod strip;
pub mod symbol;
pub mod truncate;
pub(crate) mod window;

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::format;
use crate::read;
use crate::types::SearchResult;
use tilth_core::cache::OutlineCache;
use tilth_core::error::TilthError;
use tilth_core::index::bloom::BloomFilterCache;
use tilth_core::search::walk::Walk;
use tilth_core::shown;

use crate::format::rel;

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

/// The notes under a result: where else a qualified name is defined, the
/// files the walk skipped for size although they hold what it looked for,
/// and the files with a hit past the part of a line a text search reads.
/// Empty when there is nothing to say.
fn skipped_large_note(result: &SearchResult) -> String {
    let mut note = other_owners_note(result);
    let held = names_phrase([result.skipped_for.as_str()]);
    if let Some(skipped) = skipped_files_note(&result.skipped_large, &held, &result.scope) {
        note.push_str("\n\n> ");
        note.push_str(&skipped);
    }
    let past = &result.past_line_bound;
    if !past.is_empty() {
        let _ = write!(
            note,
            "\n\n> {} {} {} {} past the first {} of a line, which a text search does not read: {}",
            past.len(),
            format::noun(past.len(), "file", "files"),
            format::noun(past.len(), "holds", "hold"),
            names_phrase([result.query.as_str()]),
            tilth_core::source::max_file_size_label(),
            format::capped_list(past.iter().map(|p| rel(p, &result.scope)), FILES_SHOWN),
        );
    }
    note
}

/// The note for a qualified query whose owner holds no definition of the
/// name: where the name is defined instead. Empty when there is nothing to
/// say.
fn other_owners_note(result: &SearchResult) -> String {
    let (Some(owner), name) = tilth_core::search::scope::split_qualified(&result.query) else {
        return String::new();
    };
    // Only free definitions of the name: the qualifier is no type that holds
    // the wrong one (`res` in `res.send` is a variable), so there is no
    // owner to correct.
    if result.other_owners.iter().all(|o| o.owner.is_none()) {
        return String::new();
    }
    format!(
        "\n\n> No `{name}` is defined in `{owner}`. Definitions of `{name}`: {}",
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
    let name = tilth_core::search::scope::split_qualified(query).1;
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

/// How many files a note names before it counts the rest.
const FILES_SHOWN: usize = 5;

/// The sentence that names the files a walk skipped for size although they
/// contain `held`, relative to `scope`: "1 file over 500 KB contains `run`
/// and was not searched: big.rs". `None` when there are none. Each caller
/// sets the sentence in its own output.
pub(crate) fn skipped_files_note(skipped: &[PathBuf], held: &str, scope: &Path) -> Option<String> {
    if skipped.is_empty() {
        return None;
    }
    let files = format::capped_list(skipped.iter().map(|p| rel(p, scope)), FILES_SHOWN);
    let (count, contains, was) = match skipped.len() {
        1 => ("1 file".to_string(), "contains", "was"),
        n => (format!("{n} files"), "contain", "were"),
    };
    Some(format!(
        "{count} over {} {contains} {held} and {was} not searched: {files}",
        tilth_core::source::max_file_size_label(),
    ))
}

/// `names`, sorted, as a phrase in backticks: "`a`", "`a` or `b`",
/// "`a`, `b` or `c`", and past three, "`a`, `b`, `c` or 2 other names".
pub(crate) fn names_phrase<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    const SHOWN: usize = 3;
    let mut names: Vec<&str> = names.into_iter().collect();
    names.sort_unstable();
    names.dedup();
    let mut quoted: Vec<String> = names.iter().take(SHOWN).map(|n| format!("`{n}`")).collect();
    let last = match names.len().saturating_sub(SHOWN) {
        0 => quoted.pop(),
        1 => Some("1 other name".to_string()),
        others => Some(format!("{others} other names")),
    };
    match last {
        Some(last) if quoted.is_empty() => last,
        Some(last) => format!("{} or {last}", quoted.join(", ")),
        None => String::new(),
    }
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
    /// A word: a symbol with a definition, else text, else any symbol hit.
    Word(&'a str),
    /// A phrase: the phrase, else its words near each other.
    Phrase(&'a str),
    /// A path that names no file: any symbol hit, else text, else not found.
    Path(&'a str),
}

/// The answer to `query`, as both doors print it.
pub(crate) fn answer(
    query: &Query<'_>,
    cache: &OutlineCache,
    bloom: &BloomFilterCache,
) -> Result<String, TilthError> {
    let Query {
        walk,
        context,
        full,
        expand,
        ..
    } = *query;
    let show = |found: &SearchResult| Ok(single(found, query, cache, bloom));
    match &query.find {
        Find::Guess(guess) if expand == 0 => guessed(guess, query, cache, bloom),
        Find::Symbol(names) => match names[..] {
            [name] => show(&symbol::search(name, walk, context, full)?),
            _ => several_symbols(names, query, cache, bloom),
        },
        // A guess that shows source is searched as what it most likely is.
        Find::Text(text) | Find::Guess(Guess::Phrase(text)) => {
            show(&content::search(text, walk, false, context, full)?)
        }
        Find::Guess(Guess::Word(name) | Guess::Path(name)) => {
            show(&symbol::search(name, walk, context, full)?)
        }
        Find::Regex(pattern) => show(&content::search(pattern, walk, true, context, full)?),
        Find::Callers(names) => {
            let answer = callers::answer(names, query, bloom)?;
            Ok(print::callers(&fit::callers(answer, query.budget)))
        }
    }
}

/// The CLI's cascade for a guess that shows no source: each stage searches
/// only when the one before found nothing it takes.
fn guessed(
    guess: &Guess<'_>,
    query: &Query<'_>,
    cache: &OutlineCache,
    bloom: &BloomFilterCache,
) -> Result<String, TilthError> {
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
        Ok(match read::suggest_similar_file(walk.scope, name) {
            Some(file) => format!("{out}\n\n> A file has a similar name: {file}"),
            None => out,
        })
    };
    match *guess {
        Guess::Word(word) => {
            let symbols = symbol::search(word, walk, context, full)?;
            if symbols.definitions > 0 {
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
            if text.total_found > 0 {
                return show(&text);
            }
            Err(TilthError::NotFound {
                path: walk.scope.join(path),
                suggestion: read::suggest_similar_file(walk.scope, path),
            })
        }
        Guess::Phrase(phrase) => {
            let exact = content::search(phrase, walk, false, context, full)?;
            if exact.total_found > 0 {
                return show(&exact);
            }
            // Two words in either order; past two, any word, which ranking
            // orders by how many of them a line holds.
            let words: Vec<&str> = phrase.split_whitespace().collect();
            let near = match words[..] {
                [a, b] => {
                    let (a, b) = (regex_syntax::escape(a), regex_syntax::escape(b));
                    format!("{a}.*{b}|{b}.*{a}")
                }
                _ => words
                    .iter()
                    .map(|w| regex_syntax::escape(w))
                    .collect::<Vec<_>>()
                    .join("|"),
            };
            let mut relaxed = content::search(&near, walk, true, context, full)?;
            phrase.clone_into(&mut relaxed.query);
            if relaxed.total_found > 0 {
                return show(&relaxed);
            }
            nothing(&exact, words.first().copied().unwrap_or(phrase))
        }
    }
}

/// One to five distinct names, trimmed, in the order given.
#[derive(Debug)]
pub(crate) struct Names<'a>(Vec<&'a str>);

impl<'a> Names<'a> {
    const MAX: usize = 5;

    /// The one comma rule for both doors and both kinds: a repeated name
    /// counts once, and an empty one not at all.
    pub(crate) fn parse(query: &'a str) -> Result<Self, TilthError> {
        let mut names = Vec::new();
        for name in Self::split(query) {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        let reason = match names.len() {
            1..=Self::MAX => return Ok(Self(names)),
            0 => "names no symbol".to_owned(),
            n => format!("a search takes at most {} names, got {n}", Self::MAX),
        };
        Err(TilthError::InvalidQuery {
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

/// Several names, each in a section of its own under its own header. An
/// answer over the budget fits each name on its own to an equal share of
/// it. The names share the `expand` slots, at least one each, and a body
/// shown in one section points the later ones up at it.
fn several_symbols(
    names: &Names<'_>,
    query: &Query<'_>,
    cache: &OutlineCache,
    bloom: &BloomFilterCache,
) -> Result<String, TilthError> {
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
    let whole = found
        .iter()
        .map(|result| printed(&reader.several(result)))
        .collect::<Vec<_>>()
        .join(SEPARATOR);
    let separators = SEPARATOR.len() * (names.len() - 1);
    let Some(share) = fit::share(&whole, separators, names.len(), budget) else {
        return Ok(whole);
    };
    let mut reader = enrich::Reader::new(slots, cache, bloom);
    // The bodies earlier sections' fits kept. A later section may say "shown
    // above" only of one of these.
    let mut fitted = HashSet::new();
    let parts: Vec<String> = found
        .iter()
        .map(|result| {
            reader.keep_only(&fitted);
            let part = fit::part(reader.several(result), share, budget, |part| {
                printed(part).len()
            });
            fitted.extend(part.bodies());
            printed(&part)
        })
        .collect();
    Ok(parts.join(SEPARATOR))
}

/// What sets the sections of a several-name answer apart.
const SEPARATOR: &str = "\n\n---\n";

/// `part` as text.
fn printed(part: &answer::Part<'_>) -> String {
    let mut out = String::new();
    print::part(&mut out, part);
    out
}

/// The answer to one search: its part, fitted to the budget, and the token
/// footer.
fn single(
    found: &SearchResult,
    query: &Query<'_>,
    cache: &OutlineCache,
    bloom: &BloomFilterCache,
) -> String {
    let with_footer = |part: &answer::Part<'_>| {
        let mut out = printed(part);
        print::footer(&mut out);
        out
    };
    let part = enrich::enrich(found, query, cache, bloom);
    let whole = with_footer(&part);
    fit::share(&whole, 0, 1, query.budget).map_or(whole, |room| {
        with_footer(&fit::part(part, room, query.budget, |part| {
            with_footer(part).len()
        }))
    })
}

/// A glob query: the files under the walk whose path matches `pattern`.
/// The query is the pattern, so the walk's own `glob` is not applied.
pub(crate) fn search_glob(pattern: &str, walk: Walk<'_>) -> Result<String, TilthError> {
    let walk = Walk { glob: None, ..walk };
    let result = glob::search(pattern, walk)?;
    format_glob_result(&result, walk)
}

/// Format a token count into a human-readable string (e.g. "~1.2k" or "~743").
pub(crate) fn format_token_count(tokens: u64) -> String {
    if tokens >= 1000 {
        format!("~{}.{}k", tokens / 1000, (tokens % 1000) / 100)
    } else {
        format!("~{tokens}")
    }
}

/// Format glob search results (file list with previews).
#[expect(
    clippy::unnecessary_wraps,
    reason = "renderers become functions of a result model in #311"
)]
fn format_glob_result(result: &glob::GlobResult, walk: Walk<'_>) -> Result<String, TilthError> {
    let header = format!(
        "# Glob: \"{}\" in {} — {} {}",
        result.pattern,
        shown::path(walk.searched()),
        result.files.len(),
        format::noun(result.files.len(), "file", "files")
    );

    let mut out = header;
    for file in &result.files {
        let _ = write!(out, "\n  {}", rel(&file.path, walk.scope));
        if let Some(ref preview) = file.preview {
            let _ = write!(out, "  ({preview})");
        }
    }

    if result.total_found > result.files.len() {
        let omitted = result.total_found - result.files.len();
        let files = format::noun(omitted, "file", "files");
        let _ = write!(
            out,
            "\n\n... and {omitted} more {files}. Narrow with scope."
        );
    }

    if result.files.is_empty() && !result.available_extensions.is_empty() {
        const SHOWN: usize = 10;
        let _ = write!(
            out,
            "\n\nNo matches. Available extensions in scope: {}",
            format::capped_list(result.available_extensions.iter(), SHOWN)
        );
    }

    Ok(out)
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: tests read the files they check directly"
)]
mod tests {
    use super::*;
    use crate::budget::DEFAULT_BUDGET;
    use tilth_core::search::walk::WalkConfig;

    /// The answer to `find` over `walk`, the first `expand` hits with their
    /// source, at `budget`, with no context and the default match cap.
    fn answer_to(find: Find<'_>, walk: Walk<'_>, expand: usize, budget: u64) -> String {
        let query = Query {
            find,
            walk,
            context: None,
            full: false,
            expand,
            budget,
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
                matches!(Names::parse(query), Err(TilthError::InvalidQuery { .. })),
                "{query:?}"
            );
        }
    }

    /// An expanded definition hit parses its file once.
    #[test]
    fn an_expanded_hit_parses_its_file_once() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = "// an expanded hit parses this once\npub fn helper() -> u32 { 1 }\npub fn start() -> u32 {\n    helper()\n}\n";
        std::fs::write(tmp.path().join("engine.rs"), engine).unwrap();
        std::fs::write(tmp.path().join("main.rs"), "fn main() {\n    start();\n}\n").unwrap();
        let walk = Walk::new(tmp.path(), WalkConfig::default());
        let answer = answer_to(symbols("start"), walk, 2, DEFAULT_BUDGET);
        assert!(answer.contains("helper"), "{answer}");
        assert_eq!(tilth_core::parsed::parses::of(engine), 1);
    }

    // ── end-to-end through search functions ──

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
        let bloom = tilth_core::index::bloom::BloomFilterCache::new();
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

    /// The CLI caps no caller search it was given no `--budget` for; an
    /// explicit one is fitted.
    #[test]
    fn a_cli_caller_search_is_cut_only_to_a_budget_it_was_given() {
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
                callers: true,
                expand: Some(100),
                full: true,
                budget,
                ..crate::Flags::default()
            };
            let walk = Walk::new(tmp.path(), WalkConfig::default());
            crate::run("callee_probe", walk, flags, &OutlineCache::new()).unwrap()
        };

        let whole = run(None);
        assert!(!crate::budget::fits(&whole, DEFAULT_BUDGET));
        assert!(whole.contains("caller_99_line_39"));
        assert!(!whole.contains("... truncated"));
        assert!(run(Some(DEFAULT_BUDGET)).contains("... truncated: "));
    }

    /// With no `--budget`, each name of a CLI search has the default budget
    /// to itself, as it had before one fit covered every name: four names
    /// that pass it together, each within it, print whole. A budget that
    /// was given covers them together.
    #[test]
    fn a_cli_search_of_several_names_gives_each_the_default_budget() {
        const NAMES: [&str; 4] = ["alpha_probe", "beta_probe", "gamma_probe", "delta_probe"];
        let tmp = tempfile::tempdir().unwrap();
        for name in NAMES {
            let mut code = format!("pub fn {name}() {{}}\n");
            for i in 0..60 {
                let _ = write!(code, "\nfn {name}_user_{i}() {{\n    {name}();\n");
                for j in 0..30 {
                    let _ = writeln!(code, "    let {name}_user_{i}_line_{j}_of_a_long_caller_body = {j} + {i} * 1_000;");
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

        let whole = run(None);
        assert!(
            !crate::budget::fits(&whole, DEFAULT_BUDGET),
            "{} bytes",
            whole.len()
        );
        assert!(!whole.contains("... truncated"));
        assert!(run(Some(DEFAULT_BUDGET)).contains("... truncated: "));
    }

    /// Content/regex results carry no per-facet totals, so on the faceted
    /// path (>5 matches) neither the facet headings nor their per-facet
    /// hidden tails can disclose the display cap. 15 hits must render as
    /// "10 of 15 matches" plus the global tail — not a bare "10" that reads
    /// as the whole truth.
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
            out.contains("... and 5 more matches"),
            "faceted content results must emit the global hidden tail: {out}"
        );
    }

    /// A match in the middle of a 6,011-character line shows as a window
    /// around the match with the line's length, both in its own block and
    /// where it is context for a neighbour's match. A short line prints
    /// whole.
    #[test]
    fn a_long_matched_line_shows_as_a_window_in_every_block() {
        let tmp = tempfile::tempdir().unwrap();
        let x = "x".repeat(3000);
        std::fs::write(
            tmp.path().join("long.txt"),
            format!("short needle_qq here\n{x} needle_qq {x}\n"),
        )
        .unwrap();

        let out = answer_to(
            Find::Text("needle_qq"),
            Walk::new(tmp.path(), WalkConfig::default()),
            2,
            DEFAULT_BUDGET,
        );

        let shown: Vec<&str> = out.lines().filter(|l| l.contains("[6011 chars]")).collect();
        assert_eq!(shown.len(), 2, "the long line is cut in both blocks: {out}");
        for line in shown {
            assert!(
                line.contains(" needle_qq "),
                "the window holds the match: {line}"
            );
            assert!(line.chars().count() < 2 * window::LINE_WIDTH, "{line}");
        }
        assert_eq!(
            out.matches("   1 | short needle_qq here\n").count(),
            2,
            "a short line prints whole: {out}"
        );
        assert!(out.len() < 3 * window::LINE_WIDTH, "{}", out.len());
    }
    /// Two things the disclosure must get right on the SYMBOL path, which
    /// carries real per-facet totals: every per-query section header states its
    /// own cap (including the multi-symbol one), and the global "more matches"
    /// tail stays off — a symbol facet already says "more usages", and printing
    /// both would count the same hidden matches twice.
    #[test]
    fn capped_symbol_results_disclose_in_the_header_and_never_globally() {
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
            single.contains("more usages. Narrow with scope."),
            "the truncated facet must still carry its own tail: {single}"
        );
        assert!(
            !single.contains("more matches."),
            "the global tail belongs to content/regex results only: {single}"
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
            assert_eq!(result.skipped_large, Vec::<PathBuf>::new(), "{pattern}");
        }

        let symbol = symbol::search("needle_target_fn", walk(), None, false).unwrap();
        assert!(symbol.matches.is_empty());
        assert_eq!(symbol.skipped_large, [big]);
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
                "### needle_target.md:{line} [usage]\n-> [{line}]   needle_target here"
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
        let limit = usize::try_from(tilth_core::source::MAX_FILE_SIZE).unwrap();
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
        let limit = usize::try_from(tilth_core::source::MAX_FILE_SIZE).unwrap();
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
            assert_eq!(result.skipped_large, Vec::<PathBuf>::new(), "{pattern}");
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

        let pad = "x".repeat(2 * tilth_core::source::MAX_LINE_LEN);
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
        let limit = usize::try_from(tilth_core::source::MAX_FILE_SIZE).unwrap();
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
        assert_eq!(content.skipped_large, Vec::<PathBuf>::new());
    }

    /// The caller walk skipped big files with no word, so callers, grok and
    /// deps answered as if the big file did not exist. They name it now.
    #[test]
    fn caller_walks_name_a_big_file_that_holds_the_target() {
        let tmp = tempfile::tempdir().unwrap();
        let limit = usize::try_from(tilth_core::source::MAX_FILE_SIZE).unwrap();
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
        let deps = crate::run_deps(
            &tmp.path().join("lib.rs"),
            tmp.path(),
            None,
            false,
            WalkConfig::default(),
        )
        .unwrap();
        for (held, out) in [
            ("`big_callee`", callers),
            ("`big_callee` or `small_caller`", multi),
            ("`big_callee`", grok),
            ("a name from `lib.rs`", deps),
        ] {
            let note =
                format!("\n> 1 file over 500 KB contains {held} and was not searched: big.rs");
            assert!(out.contains(&note), "the skipped file must be named: {out}");
            assert!(!out.contains("other_big.rs"), "{out}");
        }
    }

    /// The names a skipped file was checked for read as one phrase, and a
    /// long list ends in a count.
    #[test]
    fn names_read_as_one_phrase() {
        assert_eq!(names_phrase([]), "");
        assert_eq!(names_phrase(["a"]), "`a`");
        assert_eq!(names_phrase(["b", "a", "b"]), "`a` or `b`");
        assert_eq!(names_phrase(["c", "a", "b"]), "`a`, `b` or `c`");
        assert_eq!(
            names_phrase(["a", "b", "c", "d"]),
            "`a`, `b`, `c` or 1 other name"
        );
        assert_eq!(
            names_phrase(["a", "b", "c", "d", "e"]),
            "`a`, `b`, `c` or 2 other names"
        );
    }

    /// A qualified query's notes say what they know. A big file was named as
    /// holding "the query" when it held only the bare name, and dotted text
    /// such as `res.send` got "No `send` is defined in `res`" when nothing
    /// but free definitions of `send` exist: `res` is a variable, not an
    /// owner. The owner note stays for a qualifier that names the wrong type.
    #[test]
    fn a_qualified_query_notes_only_what_holds() {
        let tmp = tempfile::tempdir().unwrap();
        let limit = usize::try_from(tilth_core::source::MAX_FILE_SIZE).unwrap();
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

        // A multi-target walk looks for each target's bare name, once.
        let out = answer_to(
            Find::Callers(Names::parse("A.run,start,B::run").unwrap()),
            Walk::new(tmp.path(), WalkConfig::default()),
            0,
            DEFAULT_BUDGET,
        );
        assert!(out.contains("not searched: big.rs"), "{out}");
        assert!(out.contains("contains `run` or `start` and was"), "{out}");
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
    /// `methods` methods of its own type through `self`.
    fn expand_target(free: usize, methods: usize) -> String {
        let tmp = tempfile::tempdir().unwrap();
        let mut src = String::new();
        for i in 0..free {
            let _ = writeln!(src, "fn f{i}() {{}}");
        }
        src.push_str("struct S;\nimpl S {\n");
        for i in 0..methods {
            let _ = writeln!(src, "    fn m{i}(&self) {{}}");
        }
        src.push_str("    fn target(&self) {\n");
        for i in 0..free {
            let _ = writeln!(src, "        f{i}();");
        }
        for i in 0..methods {
            let _ = writeln!(src, "        self.m{i}();");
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

    /// A glob that matched nothing named the first ten extensions in scope
    /// and said nothing of the rest (#330).
    #[test]
    fn a_glob_with_no_match_counts_the_extensions_it_leaves_out() {
        let names = |n: usize| (0..n).map(|i| format!("e{i:02}")).collect::<Vec<_>>();
        for (count, tail) in [(11, ", and 1 more"), (10, "")] {
            let tmp = tempfile::tempdir().unwrap();
            for ext in names(count) {
                std::fs::write(tmp.path().join(format!("a.{ext}")), "x\n").unwrap();
            }
            let out =
                search_glob("*.nomatch", Walk::new(tmp.path(), WalkConfig::default())).unwrap();
            let shown = names(10).join(", ");
            assert!(
                out.ends_with(&format!("Available extensions in scope: {shown}{tail}")),
                "{out}"
            );
        }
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
}

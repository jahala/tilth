mod alloc;
mod answer;
pub mod blast;
pub mod callers;
pub mod content;
pub mod deps;
mod enrich;
pub mod facets;
pub mod glob;
pub mod grok;
mod print;
pub mod rank;
pub mod siblings;
#[cfg(test)]
pub(crate) mod spec_tests;
pub mod strip;
pub mod symbol;
pub mod truncate;
mod window;

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::format;
use crate::read;
use crate::types::{estimate_tokens, Hit, SearchResult};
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

/// A result's header, by the one rule both renderers share.
fn result_header(result: &SearchResult) -> String {
    format::search_header(
        &result.query,
        &result.searched,
        result.matches.len(),
        result.total_found,
        result.definitions,
        result.usages,
        result.usages_by_qualified_text,
    )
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
    /// Tokens the answer may take. Each door supplies its default.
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
    let show = |found: &SearchResult| format_search_result(found, query, cache, bloom);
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
        Find::Callers(names) => match names[..] {
            [target] => callers::one_target(target, query, bloom),
            _ => callers::several_targets(names, query, bloom),
        },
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
    let show = |found: &SearchResult| format_search_result(found, query, cache, bloom);
    // A word or phrase that matched nothing is an empty result, with a
    // did-you-mean when a file in scope has a close name.
    let nothing = |found: &SearchResult, name: &str| {
        let out = show(found)?;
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

/// Several names, each in a section of its own under its own header, fitted
/// to the budget on its own. The names share the `expand` slots, at least
/// one each, and a body shown in one section points the later ones up at it.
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
    let mut reader = enrich::Reader::new(slots, cache, bloom);
    // The bodies earlier sections' fits kept. A later section may say "shown
    // above" only of one of these: the final cut keeps a prefix, so a body
    // above a line that survives it survives too.
    let mut fitted = HashSet::new();
    let mut combined = String::new();

    for name in names.iter() {
        let result = symbol::search(name, walk, context, full)?;
        reader.shown.clone_from(&fitted);
        let hits: Vec<&Hit> = result.matches.iter().collect();
        let entries = reader.entries(&hits);
        let mut out = result_header(&result);
        let mut segments: Vec<alloc::Block> = Vec::new();
        print::entries(&mut out, &entries, &result, &mut segments);
        if result.total_found > result.matches.len() {
            let omitted = result.total_found - result.matches.len();
            let matches = format::noun(omitted, "match", "matches");
            let _ = write!(
                out,
                "\n\n... and {omitted} more {matches}. Narrow with scope."
            );
        }
        out.push_str(&skipped_large_note(&result));
        out = alloc::fit_to_budget(&out, &mut segments, budget);
        if !combined.is_empty() {
            combined.push_str("\n\n---\n");
        }
        fitted.extend(segments.into_iter().filter_map(|block| block.shown));
        combined.push_str(&out);
    }

    Ok(combined)
}

/// A glob query: the files under the walk whose path matches `pattern`.
/// The query is the pattern, so the walk's own `glob` is not applied.
pub(crate) fn search_glob(pattern: &str, walk: Walk<'_>) -> Result<String, TilthError> {
    let walk = Walk { glob: None, ..walk };
    let result = glob::search(pattern, walk)?;
    format_glob_result(&result, walk)
}

/// Render the count for a facet section heading. Returns the bare displayed
/// count when nothing was hidden (`shown == total`), or `displayed/total`
/// when the cap dropped some entries — so a reader sees at a glance whether
/// the facet was truncated.
fn count_label(shown: usize, total: usize) -> String {
    if shown >= total {
        format!("{shown}")
    } else {
        format!("{shown}/{total}")
    }
}

/// Emit a per-facet hidden-count tail line after a truncated facet's entries.
/// Wording mirrors the linear-path global tail so a reader sees a single
/// consistent shape — only the noun changes per facet kind.
fn write_hidden_tail(out: &mut String, shown: usize, total: usize, (one, many): (&str, &str)) {
    if shown < total {
        let hidden = total - shown;
        let kind = format::noun(hidden, one, many);
        let _ = write!(out, "\n\n... and {hidden} more {kind}. Narrow with scope.");
    }
}

/// Prefer source languages over their compiled equivalents.
/// Higher value = more likely to be the original source.
fn source_priority(path: &Path) -> u8 {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "ts" | "tsx" => 10,
        "rs" | "go" | "py" | "rb" | "java" | "kt" | "scala" | "swift" | "c" | "cpp" | "h"
        | "cs" | "php" => 9,
        "js" | "jsx" | "mjs" | "cjs" => 7,
        _ => 3,
    }
}

/// Find a basename-matching candidate among already-collected search matches.
fn find_basename_candidate(matches: &[Hit], query_lower: &str) -> Option<PathBuf> {
    let mut candidate: Option<&Path> = None;
    let mut best_priority: u8 = 0;

    for m in matches {
        let Some(stem) = m.path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if stem.to_ascii_lowercase() != query_lower {
            continue;
        }
        let ext = m.path.extension().and_then(|e| e.to_str()).unwrap_or("");
        let is_code = matches!(
            ext,
            "rs" | "ts"
                | "tsx"
                | "js"
                | "jsx"
                | "go"
                | "py"
                | "rb"
                | "java"
                | "c"
                | "cpp"
                | "h"
                | "cs"
                | "swift"
                | "kt"
                | "scala"
                | "php"
        );
        if !is_code {
            if candidate.is_none() {
                candidate = Some(&m.path);
            }
            continue;
        }
        let prio = source_priority(&m.path);
        if prio > best_priority {
            best_priority = prio;
            candidate = Some(&m.path);
        }
    }

    candidate.map(Path::to_path_buf)
}

/// Format a token count into a human-readable string (e.g. "~1.2k" or "~743").
pub(crate) fn format_token_count(tokens: u64) -> String {
    if tokens >= 1000 {
        format!("~{}.{}k", tokens / 1000, (tokens % 1000) / 100)
    } else {
        format!("~{tokens}")
    }
}

/// Fallback: lightweight directory walk to find a basename-matching file
/// when it didn't survive ranking/truncation in the match set. It visits the
/// files the search's own walk visits, down to six levels below the scope.
fn find_basename_fallback(walk: Walk<'_>, query_lower: &str) -> Option<PathBuf> {
    let mut candidate: Option<PathBuf> = None;
    let mut best_priority: u8 = 0;

    // The search already ran this walk, so its glob is valid.
    let walker = tilth_core::search::walk::walk_builder(walk)
        .ok()?
        .max_depth(Some(6))
        .build();

    for entry in walker.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if stem.to_ascii_lowercase() != *query_lower {
            continue;
        }
        let prio = source_priority(path);
        if prio > best_priority {
            best_priority = prio;
            candidate = Some(path.to_path_buf());
        }
    }

    candidate
}

/// When a file's basename (without extension) matches the query exactly,
/// return a compact outline of that file. Helps concept queries like `cli`
/// surface the file `cli.ts` with structural context instead of scattered text matches.
///
/// Scans the already-collected search results first (fast path), falls back to
/// a lightweight directory walk when the basename file didn't survive truncation.
fn basename_file_outline(
    query: &str,
    matches: &[Hit],
    walk: Walk<'_>,
    cache: &OutlineCache,
) -> Option<String> {
    let query_lower = query.to_ascii_lowercase();

    // Only trigger for short single-word queries (concept/file-level intent)
    if query_lower.is_empty() || query.contains(' ') || query.contains("::") {
        return None;
    }

    // Find the best candidate among existing matches whose basename matches the query
    let matched_path = find_basename_candidate(matches, &query_lower)
        .or_else(|| find_basename_fallback(walk, &query_lower))
        .filter(|path| enrich::within_parse_limit(path))?;

    // Read file and generate outline
    let content = tilth_core::source::read_source(&matched_path)
        .ok()
        .flatten()?;
    let file_type = tilth_core::lang::detect_file_type_with_content(&matched_path, &content);
    let mtime = std::fs::metadata(&matched_path)
        .and_then(|m| m.modified())
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);

    let outline = cache.get_or_compute(&matched_path, mtime, || {
        crate::read::outline::generate(&matched_path, file_type, &content, false)
    });

    if outline.trim().is_empty() {
        return None;
    }

    let rel_path = rel(&matched_path, walk.scope);
    let line_count = content.lines().count();
    Some(format!(
        "## File overview: {rel_path} ({line_count} {})\n{outline}",
        format::noun(line_count, "line", "lines")
    ))
}

#[expect(
    clippy::too_many_lines,
    clippy::unnecessary_wraps,
    reason = "renderers become functions of a result model in #311"
)]
fn format_search_result(
    result: &SearchResult,
    query: &Query<'_>,
    cache: &OutlineCache,
    bloom: &BloomFilterCache,
) -> Result<String, TilthError> {
    let Query {
        walk,
        expand,
        budget,
        ..
    } = *query;
    let mut out = result_header(result);
    let mut reader = enrich::Reader::new(expand, cache, bloom);
    let mut segments: Vec<alloc::Block> = Vec::new();

    // File-level retrieval: when a file basename matches the query exactly,
    // prepend a compact outline so the agent gets file-level context first.
    if let Some(file_outline) = basename_file_outline(&result.query, &result.matches, walk, cache) {
        let _ = write!(out, "\n\n{file_outline}");
    }

    // Apply faceting when there are many matches (>5)
    if result.matches.len() > 5 {
        let faceted = facets::facet_matches(result.matches.clone(), &result.scope);
        let totals = &result.facet_totals;

        // Format each non-empty facet with section headers. After a truncated
        // facet's entries, emit a per-facet hidden-count line (`write_hidden_tail`)
        // so the reader sees which facet got cut. The global tail used to live
        // at the end of `format_search_result`; on the facet path we suppress
        // it to avoid double-counting hidden matches across two surfaces —
        // unless there are no per-facet totals to disclose (see below).
        if !faceted.definitions.is_empty() {
            let _ = write!(
                out,
                "\n\n## Definitions ({})",
                count_label(faceted.definitions.len(), totals.definitions)
            );
            print::entries(
                &mut out,
                &reader.entries(&faceted.definitions.iter().collect::<Vec<_>>()),
                result,
                &mut segments,
            );
            write_hidden_tail(
                &mut out,
                faceted.definitions.len(),
                totals.definitions,
                ("definition", "definitions"),
            );
        }

        if !faceted.implementations.is_empty() {
            let _ = write!(
                out,
                "\n\n## Implementations ({})",
                count_label(faceted.implementations.len(), totals.implementations)
            );
            print::entries(
                &mut out,
                &reader.entries(&faceted.implementations.iter().collect::<Vec<_>>()),
                result,
                &mut segments,
            );
            write_hidden_tail(
                &mut out,
                faceted.implementations.len(),
                totals.implementations,
                ("implementation", "implementations"),
            );
        }

        if !faceted.tests.is_empty() {
            let _ = write!(
                out,
                "\n\n## Tests ({})",
                count_label(faceted.tests.len(), totals.tests)
            );
            // Compact test format — one line per match, no expand budget consumed
            for m in &faceted.tests {
                let _ = write!(
                    out,
                    "\n  {}:{} — {}",
                    rel(&m.path, &result.scope),
                    m.line,
                    window::line(m.text.trim(), Some(&result.hits))
                );
            }
            write_hidden_tail(
                &mut out,
                faceted.tests.len(),
                totals.tests,
                ("test", "tests"),
            );
        }

        if !faceted.usages_local.is_empty() {
            let _ = write!(
                out,
                "\n\n## Usages — same package ({})",
                count_label(faceted.usages_local.len(), totals.usages_local)
            );
            print::entries(
                &mut out,
                &reader.entries(&faceted.usages_local.iter().collect::<Vec<_>>()),
                result,
                &mut segments,
            );
            write_hidden_tail(
                &mut out,
                faceted.usages_local.len(),
                totals.usages_local,
                ("usage", "usages"),
            );
        }

        if !faceted.usages_cross.is_empty() {
            let _ = write!(
                out,
                "\n\n## Usages — other ({})",
                count_label(faceted.usages_cross.len(), totals.usages_cross)
            );
            print::entries(
                &mut out,
                &reader.entries(&faceted.usages_cross.iter().collect::<Vec<_>>()),
                result,
                &mut segments,
            );
            write_hidden_tail(
                &mut out,
                faceted.usages_cross.len(),
                totals.usages_cross,
                ("usage", "usages"),
            );
        }

        // Content/regex results carry no per-facet totals (all-zero), so the
        // per-facet hidden tails above cannot disclose the display cap — emit
        // the global tail for them. Faceted symbol results disclose per-facet.
        let facet_totals_present = totals.definitions
            + totals.implementations
            + totals.tests
            + totals.usages_local
            + totals.usages_cross
            > 0;
        if !facet_totals_present && result.total_found > result.matches.len() {
            let omitted = result.total_found - result.matches.len();
            let matches = format::noun(omitted, "match", "matches");
            let _ = write!(
                out,
                "\n\n... and {omitted} more {matches}. Narrow with scope."
            );
        }
    } else {
        // Linear display for ≤5 matches
        print::entries(
            &mut out,
            &reader.entries(&result.matches.iter().collect::<Vec<_>>()),
            result,
            &mut segments,
        );

        // The faceted path emits a per-facet line for each truncated facet
        // above; printing both there would double-count the same hidden
        // matches.
        if result.total_found > result.matches.len() {
            let omitted = result.total_found - result.matches.len();
            let matches = format::noun(omitted, "match", "matches");
            let _ = write!(
                out,
                "\n\n... and {omitted} more {matches}. Narrow with scope."
            );
        }
    }

    out.push_str(&skipped_large_note(result));

    // Value-based allocation before the token footer: under budget the text
    // is untouched; over it, the lowest-value match blocks go first.
    out = alloc::fit_to_budget(&out, &mut segments, budget);

    let tokens = estimate_tokens(out.len() as u64);
    let token_str = format_token_count(tokens);
    let _ = write!(out, "\n\n({token_str} tokens)");

    Ok(out)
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

    #[test]
    fn write_hidden_tail_emits_only_when_truncated() {
        let mut out = String::new();
        let definitions = ("definition", "definitions");
        write_hidden_tail(&mut out, 3, 3, definitions);
        assert!(out.is_empty(), "no truncation → no tail line, got {out:?}");

        let mut out = String::new();
        write_hidden_tail(&mut out, 10, 14, definitions);
        assert_eq!(out, "\n\n... and 4 more definitions. Narrow with scope.");

        let mut out = String::new();
        write_hidden_tail(&mut out, 3, 4, definitions);
        assert_eq!(out, "\n\n... and 1 more definition. Narrow with scope.");

        let mut out = String::new();
        write_hidden_tail(&mut out, 3, 27, ("usage", "usages"));
        assert_eq!(out, "\n\n... and 24 more usages. Narrow with scope.");
    }

    #[test]
    fn count_label_renders_displayed_over_total_only_when_truncated() {
        // No truncation — bare count.
        assert_eq!(count_label(3, 3), "3");
        // Defensive: shown > total (shouldn't happen in practice) — bare count.
        assert_eq!(count_label(4, 3), "4");
        // Truncated — displayed/total form.
        assert_eq!(count_label(10, 14), "10/14");
        // Zero / zero — still bare (no header is emitted at zero anyway).
        assert_eq!(count_label(0, 0), "0");
    }

    /// Regression for the hardcoded-`DEFAULT_BUDGET` bug: `fit_to_budget` must
    /// receive the caller's real `budget` instead of always being called with
    /// `crate::budget::DEFAULT_BUDGET` (`24_000`). Fixture: one real definition
    /// (`budget_probe_target`, high weight) plus a usage in a file named
    /// after the query, so `rank::sort`'s `basename_boost` (+500) renders the
    /// usage FIRST despite it being lower-value — this decouples render order
    /// from value order exactly like the audit's live repro. At a small
    /// explicit budget, the positional tail-cut (`budget::apply`) keeps
    /// whatever rendered first (the low-value usage) and severs the
    /// definition; value-based selection (`fit_to_budget`) keeps the
    /// definition (highest value) and cuts the usage's expansion instead.
    #[test]
    fn a_symbol_search_threads_the_real_budget_into_value_selection() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("definition.rs"),
            "pub fn budget_probe_target() {\n    let _ = 1;\n}\n",
        )
        .unwrap();
        // File stem == query triggers basename_boost(+500), outscoring the
        // definition's own boosts (weight*10 + definition_name_boost) so
        // this usage renders FIRST in the linear (<=5 match) format path.
        // Padded with filler lines so its expanded block is large enough that
        // budget 400 must cut ONE of the two blocks — proving which one a
        // real budget cuts (positional: whichever renders last; value-based:
        // the lower-value one, regardless of render order).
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

        assert!(
            out.contains("fn budget_probe_target"),
            "value-based selection must keep the highest-value block (the \
             definition) even though it rendered last: {out}"
        );
        // The lower-value usage keeps its location and loses its expansion.
        assert!(
            out.contains("### budget_probe_target.rs:2 [usage in function calls_it]")
                && out.contains("expansion omitted to fit budget"),
            "must show fit_to_budget's value-based cut, not \
             budget::apply's positional \"... truncated\" marker: {out}"
        );
        assert!(
            !out.contains("... truncated ("),
            "positional tail-cut marker must not appear — the real budget \
             was supposed to reach fit_to_budget directly: {out}"
        );
    }

    /// A block was kept or dropped whole, so a definition whose expanded
    /// body alone overran the budget vanished, and the note called it the
    /// "lower-value" match while the usage stayed. The definition must keep
    /// its location and lose only its body.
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
        assert!(out.contains("expansion omitted to fit budget"), "{out}");
        assert!(out.contains("[usage in function user]"), "{out}");
        assert!(!out.contains("lower-value match(es) omitted"), "{out}");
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
        let grok = crate::run_grok(
            "big_callee",
            Walk::new(tmp.path(), WalkConfig::default()),
            false,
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

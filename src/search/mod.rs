mod alloc;
pub mod blast;
pub mod callers;
pub mod content;
pub mod deps;
pub mod facets;
pub mod glob;
pub mod grok;
pub mod locations;
pub mod rank;
pub mod siblings;
pub mod strip;
pub mod symbol;
pub mod truncate;
mod window;

use std::collections::HashSet;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::format;
use crate::read;
use crate::types::{estimate_tokens, Match, SearchResult};
use grep_regex::RegexMatcher;
use tilth_core::cache::OutlineCache;
use tilth_core::error::TilthError;
use tilth_core::search::walk::Walk;
use tilth_core::shown;
use tilth_core::types::FileType;

use crate::format::rel;

const EXPAND_FULL_FILE_THRESHOLD: u64 = 800;
/// How many callees the `-- calls --` footer under an expanded definition
/// lists before it counts the rest.
const CALLS_SHOWN: usize = 8;
/// How many second-hop `->` callees the `-- calls --` footer lists across
/// all its callees before each one counts the rest.
const CHILDREN_SHOWN: usize = 15;
/// How many sibling members the `-- siblings --` footer lists before it
/// counts the rest.
const SIBLINGS_SHOWN: usize = 6;

/// A definition whose body a response shows: its file and the first line of
/// its range.
type ShownBody = (PathBuf, u32);

/// The definition bodies one response has shown so far. A later match of the
/// same definition, in the same response, points up at the body instead of
/// repeating it.
///
/// Nothing here outlives the response. The server cannot know what a reader
/// still holds from an earlier call: one process answers every client of a
/// host, and a reader's context can drop what it was sent (#434).
#[derive(Default)]
struct ShownBodies {
    /// Shown in the section being rendered, which its budget has yet to fit.
    staged: HashSet<ShownBody>,
    /// Shown in an earlier section, in a body that section's fit kept.
    fitted: HashSet<ShownBody>,
}

impl ShownBodies {
    fn holds(&self, body: &ShownBody) -> bool {
        self.staged.contains(body) || self.fitted.contains(body)
    }
}

/// Cap for inlined markdown section bodies in the default preview slot.
/// Long sections get a tail "… (N more lines — pass --expand to see the full
/// section)" so the user knows to expand for the rest.
const MARKDOWN_PREVIEW_MAX_LINES: usize = 40;

/// Parse `/pattern/` regex syntax. Returns (pattern, `is_regex`).
fn parse_pattern(query: &str) -> (&str, bool) {
    if query.starts_with('/') && query.ends_with('/') && query.len() > 2 {
        (&query[1..query.len() - 1], true)
    } else {
        (query, false)
    }
}

/// A result's header, by the one rule both renderers share, as its first
/// line and the lines under it.
fn result_header(result: &SearchResult) -> (String, String) {
    format::search_header(
        &result.query,
        &result.searched,
        result.total_found,
        result.definitions,
        result.usages,
        result.usages_by_qualified_text,
    )
}

/// The notes under a result: where else a qualified name is defined, and
/// the files the walk skipped for size although they hold what it looked
/// for. Empty when there is nothing to say.
fn skipped_large_note(result: &SearchResult) -> String {
    let mut note = other_owners_note(result);
    let held = names_phrase([result.skipped_for.as_str()]);
    if let Some(skipped) = skipped_files_note(&result.skipped_large, &held, &result.scope) {
        note.push_str("\n\n> ");
        note.push_str(&skipped);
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

/// The sentence that names the files a walk skipped for size although they
/// contain `held`, relative to `scope`: "1 file over 500 KB contains `run`
/// and was not searched: big.rs". `None` when there are none. Each caller
/// sets the sentence in its own output.
pub(crate) fn skipped_files_note(skipped: &[PathBuf], held: &str, scope: &Path) -> Option<String> {
    const SHOWN: usize = 5;
    if skipped.is_empty() {
        return None;
    }
    let files = format::capped_list(skipped.iter().map(|p| rel(p, scope)), SHOWN);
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

/// Dispatch search by query type. `full` is the caller's `--full`, with the
/// same meaning here and in the five siblings below: it raises the match cap.
/// The totals are exact either way.
pub fn search_symbol(
    query: &str,
    walk: Walk<'_>,
    cache: &OutlineCache,
    full: bool,
) -> Result<String, TilthError> {
    let result = symbol::search(query, walk, None, full)?;
    let bloom = tilth_core::index::bloom::BloomFilterCache::new();
    format_search_result(&result, walk, cache, &bloom, 0, None)
}

/// How one expanded search shows its matches. The options travel together
/// from the caller to the renderer.
#[derive(Clone, Copy, Debug, Default)]
pub struct Options<'a> {
    /// How many of the top matches show their source.
    pub expand: usize,
    /// The file the caller works in: matches near it rank first.
    pub context: Option<&'a Path>,
    /// Raise the match cap from 10 to 100.
    pub full: bool,
    /// The response's token budget. `None` fits it to `DEFAULT_BUDGET`.
    pub budget: Option<u64>,
}

pub fn search_symbol_expanded(
    query: &str,
    walk: Walk<'_>,
    cache: &OutlineCache,
    bloom: &tilth_core::index::bloom::BloomFilterCache,
    options: Options<'_>,
) -> Result<String, TilthError> {
    let result = symbol::search(query, walk, options.context, options.full)?;
    format_search_result(&result, walk, cache, bloom, options.expand, options.budget)
}

pub fn search_multi_symbol_expanded(
    queries: &[&str],
    walk: Walk<'_>,
    cache: &OutlineCache,
    bloom: &tilth_core::index::bloom::BloomFilterCache,
    options: Options<'_>,
) -> Result<String, TilthError> {
    let Options {
        expand,
        context,
        full,
        budget,
    } = options;
    // Shared expand budget: at least 1 slot per query, or explicit expand if higher.
    // expand=0 means no expansion at all.
    let mut expand_remaining = if expand == 0 {
        0
    } else {
        expand.max(queries.len())
    };
    let mut expanded_files = HashSet::new();
    let mut shown = ShownBodies::default();
    let mut combined = String::new();

    for query in queries {
        let result = symbol::search(query, walk, context, full)?;
        let mut body = String::new();
        let mut segments: Vec<alloc::Block> = Vec::new();
        format_matches(
            &result.matches,
            &result.hits,
            &result.scope,
            cache,
            &mut shown,
            bloom,
            &mut expand_remaining,
            &mut expanded_files,
            &mut body,
            &mut segments,
        );
        body.push_str(&skipped_large_note(&result));
        let budget_tokens = budget.unwrap_or(crate::budget::DEFAULT_BUDGET);
        // Each answer gets its share of the budget, so a later one keeps its
        // list through the cut too.
        let share = budget_tokens / queries.len() as u64;
        let header = result_header(&result);
        let out = fit_answer(&result_parts(&result, &header), &body, &mut segments, share);
        if !combined.is_empty() {
            combined.push_str("\n\n---\n");
        }
        // A later section may say "shown above" only of a body this
        // section's fit kept. The final cut keeps a prefix, so a body above
        // a line that survives it survives too.
        shown.staged.clear();
        shown
            .fitted
            .extend(segments.into_iter().filter_map(|block| block.shown));
        combined.push_str(&out);
    }

    Ok(combined)
}

pub fn search_content(
    query: &str,
    walk: Walk<'_>,
    cache: &OutlineCache,
    full: bool,
) -> Result<String, TilthError> {
    let (pattern, is_regex) = parse_pattern(query);
    let result = content::search(pattern, walk, is_regex, None, full)?;
    let bloom = tilth_core::index::bloom::BloomFilterCache::new();
    format_search_result(&result, walk, cache, &bloom, 0, None)
}

pub fn search_regex(
    pattern: &str,
    walk: Walk<'_>,
    cache: &OutlineCache,
    full: bool,
) -> Result<String, TilthError> {
    let result = content::search(pattern, walk, true, None, full)?;
    let bloom = tilth_core::index::bloom::BloomFilterCache::new();
    format_search_result(&result, walk, cache, &bloom, 0, None)
}

pub fn search_content_expanded(
    query: &str,
    walk: Walk<'_>,
    cache: &OutlineCache,
    options: Options<'_>,
) -> Result<String, TilthError> {
    let (pattern, is_regex) = parse_pattern(query);
    let result = content::search(pattern, walk, is_regex, options.context, options.full)?;
    let bloom = tilth_core::index::bloom::BloomFilterCache::new();
    format_search_result(&result, walk, cache, &bloom, options.expand, options.budget)
}

/// Expanded regex search — takes raw pattern, no slash wrapping needed.
pub fn search_regex_expanded(
    pattern: &str,
    walk: Walk<'_>,
    cache: &OutlineCache,
    options: Options<'_>,
) -> Result<String, TilthError> {
    let result = content::search(pattern, walk, true, options.context, options.full)?;
    let bloom = tilth_core::index::bloom::BloomFilterCache::new();
    format_search_result(&result, walk, cache, &bloom, options.expand, options.budget)
}

/// Raw symbol search — returns structured result for programmatic inspection.
pub fn search_symbol_raw(
    query: &str,
    walk: Walk<'_>,
    full: bool,
) -> Result<SearchResult, TilthError> {
    symbol::search(query, walk, None, full)
}

/// Raw content search — returns structured result for programmatic inspection.
pub fn search_content_raw(
    query: &str,
    walk: Walk<'_>,
    full: bool,
) -> Result<SearchResult, TilthError> {
    let (pattern, is_regex) = parse_pattern(query);
    content::search(pattern, walk, is_regex, None, full)
}

/// Raw regex search — returns structured result for programmatic inspection.
pub fn search_regex_raw(
    pattern: &str,
    walk: Walk<'_>,
    full: bool,
) -> Result<SearchResult, TilthError> {
    content::search(pattern, walk, true, None, full)
}

/// Format a raw search result (symbol or content — both use the same pipeline).
/// `walk` is the walk that found it.
pub fn format_raw_result(
    result: &SearchResult,
    walk: Walk<'_>,
    cache: &OutlineCache,
) -> Result<String, TilthError> {
    let bloom = tilth_core::index::bloom::BloomFilterCache::new();
    format_search_result(result, walk, cache, &bloom, 0, None)
}

/// A glob query: the files under the walk whose path matches `pattern`.
/// The query is the pattern, so the walk's own `glob` is not applied.
pub fn search_glob(pattern: &str, walk: Walk<'_>) -> Result<String, TilthError> {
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

/// Format match entries with optional expansion.
/// Groups consecutive usage matches in the same enclosing function to reduce token noise.
/// Shared expand state enables cross-query dedup in multi-symbol search.
#[expect(
    clippy::too_many_arguments,
    reason = "renderers become functions of a result model in #311"
)]
fn format_matches(
    matches: &[Match],
    hits: &RegexMatcher,
    scope: &Path,
    cache: &OutlineCache,
    shown: &mut ShownBodies,
    bloom: &tilth_core::index::bloom::BloomFilterCache,
    expand_remaining: &mut usize,
    expanded_files: &mut HashSet<PathBuf>,
    out: &mut String,
    segments: &mut Vec<alloc::Block>,
) {
    // Multi-file: one expand per unique file. Single-file: sequential per-match.
    // expanded_files may contain entries from prior queries (cross-query dedup).
    let multi_file = matches
        .first()
        .is_some_and(|first| matches.iter().any(|m| m.path != first.path));

    // Group consecutive non-definition matches by (path, enclosing_outline_idx).
    // Definitions are never grouped — they need individual expand with callees/siblings.
    let groups = group_matches(matches, cache);

    for group in &groups {
        if group.len() == 1 {
            // Single match — format as before
            let start = out.len();
            let (body_start, shown_body) = format_single_match(
                group[0],
                hits,
                scope,
                cache,
                shown,
                bloom,
                expand_remaining,
                expanded_files,
                multi_file,
                out,
            );
            segments.push(alloc::Block {
                value: i64::from(group[0].def_weight),
                start,
                body_start,
                end: out.len(),
                shown: shown_body,
                matches: 1,
            });
        } else {
            // Multiple usages collapsed into one entry
            let start = out.len();
            format_grouped_usages(group, scope, cache, out);
            let value = group
                .iter()
                .map(|m| i64::from(m.def_weight))
                .max()
                .unwrap_or(0);
            segments.push(alloc::Block {
                value,
                start,
                body_start: out.len(),
                end: out.len(),
                shown: None,
                matches: group.len(),
            });
        }
    }
}

/// Group consecutive non-definition matches by (path, enclosing outline entry).
/// Dedup key for definition matches: (path, line, `def_range`, `def_name`, `impl_target`).
type DefKey<'a> = (
    &'a Path,
    u32,
    Option<(u32, u32)>,
    Option<&'a str>,
    Option<&'a str>,
);

/// Returns a Vec of groups, where each group is a slice of matches.
/// Definitions and impl matches are always singleton groups.
fn group_matches<'a>(matches: &'a [Match], cache: &OutlineCache) -> Vec<Vec<&'a Match>> {
    let mut groups: Vec<Vec<&Match>> = Vec::new();
    let mut seen_defs: HashSet<DefKey<'_>> = HashSet::new();

    for m in matches {
        if m.is_definition || m.impl_target.is_some() {
            let key = (
                m.path.as_path(),
                m.line,
                m.def_range,
                m.def_name.as_deref(),
                m.impl_target.as_deref(),
            );
            if !seen_defs.insert(key) {
                continue;
            }
        }
        // Definitions and impls are never grouped
        if m.is_definition || m.impl_target.is_some() {
            groups.push(vec![m]);
            continue;
        }

        // For usages: try to merge with previous group if same (path, outline_idx)
        if let Some(last_group) = groups.last_mut() {
            let prev = last_group[0];
            // Only merge usages (previous must also be a usage in the same file)
            if !prev.is_definition
                && prev.impl_target.is_none()
                && prev.path == m.path
                && m.file_lines >= 50
            {
                let prev_idx = find_enclosing_outline_idx(&prev.path, prev.line, cache);
                let curr_idx = find_enclosing_outline_idx(&m.path, m.line, cache);
                if prev_idx.is_some() && prev_idx == curr_idx {
                    last_group.push(m);
                    continue;
                }
            }
        }
        groups.push(vec![m]);
    }
    groups
}

/// Format a group of usages collapsed into a single entry.
fn format_grouped_usages(group: &[&Match], scope: &Path, cache: &OutlineCache, out: &mut String) {
    let first = group[0];
    let path_str = rel(&first.path, scope);

    // Build comma-separated line list, collapsing consecutive runs (e.g. 55,56,57 → 55-57)
    let lines: Vec<u32> = group.iter().map(|m| m.line).collect();
    let line_str = locations::line_list(&lines);

    let scope_label = enclosing_scope_label(&first.path, first.line, cache);

    let _ = write!(out, "\n\n### {path_str}:{line_str} [{} usages", group.len());
    if let Some(ref label) = scope_label {
        let _ = write!(out, " in {label}");
    }
    out.push(']');

    // Show outline context once for the group
    if let Some(context) = outline_context_for_match(&first.path, first.line, cache) {
        out.push_str(&context);
    }
}

/// The symbol to feed query-aware truncation when expanding a match's body.
///
/// For `impl`/`implements` matches the user searched for the trait or interface,
/// which is held in `impl_target` — `def_name` is the rendered label
/// (`"impl Trait for Type"` / `"Type implements Trait"`) and never appears
/// verbatim in the body, so boosting on it is a no-op. For plain definitions
/// `impl_target` is `None` and the searched token is the symbol name in
/// `def_name`. Preferring `impl_target` routes the real query into the boost for
/// both shapes.
fn boost_query(m: &Match) -> Option<&str> {
    m.impl_target.as_deref().or(m.def_name.as_deref())
}

/// Format a single match entry (unchanged from original behavior).
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "renderers become functions of a result model in #311"
)]
fn format_single_match(
    m: &Match,
    hits: &RegexMatcher,
    scope: &Path,
    cache: &OutlineCache,
    shown: &mut ShownBodies,
    bloom: &tilth_core::index::bloom::BloomFilterCache,
    expand_remaining: &mut usize,
    expanded_files: &mut HashSet<PathBuf>,
    multi_file: bool,
    out: &mut String,
) -> (usize, Option<ShownBody>) {
    let kind = if m.impl_target.is_some() {
        "impl"
    } else if m.is_definition {
        "definition"
    } else {
        "usage"
    };

    // For usages, append the enclosing function/section if we can recover one.
    // Definitions and impls already are the named scope.
    let scope_suffix = if m.is_definition || m.impl_target.is_some() {
        String::new()
    } else {
        enclosing_scope_label(&m.path, m.line, cache)
            .map(|s| format!(" in {s}"))
            .unwrap_or_default()
    };

    // Show line range for definitions with def_range, otherwise just the line
    if m.is_definition {
        if let Some((start, end)) = m.def_range {
            let _ = write!(
                out,
                "\n\n### {}:{}-{} [{kind}]",
                rel(&m.path, scope),
                start,
                end
            );
        } else {
            let _ = write!(out, "\n\n### {}:{} [{kind}]", rel(&m.path, scope), m.line);
        }
    } else {
        let _ = write!(
            out,
            "\n\n### {}:{} [{kind}{scope_suffix}]",
            rel(&m.path, scope),
            m.line
        );
    }

    // Markdown-heading defs (`def_weight == 30`): the heading text alone is
    // just the query, so the default preview slot would carry no information.
    // Inline the section body directly. Bypasses the --expand budget — this
    // is a fixed-cost preview, not the on-demand expand — and short-circuits
    // the rest of the function (no callees / siblings etc. apply to a
    // markdown section). On any read failure or empty body, fall through to
    // the existing outline / single-line preview branches.
    if m.is_definition && m.def_weight == 30 {
        if let Some((heading_line_1, section_end_1)) = m.def_range {
            if let Ok(Some(content)) = tilth_core::source::read_source(&m.path) {
                let lines: Vec<&str> = content.lines().collect();
                // def_range is `(heading_line, section_end)` in 1-indexed
                // inclusive form (see `find_defs_markdown_buf`). The body
                // starts at the line *after* the heading. In 0-indexed
                // half-open form: `[heading_line_1 .. section_end_1)`.
                let body_start = heading_line_1 as usize;
                let body_end = (section_end_1 as usize).min(lines.len());
                if body_start < body_end {
                    let total_body_lines = body_end - body_start;
                    let take_n = total_body_lines.min(MARKDOWN_PREVIEW_MAX_LINES);
                    out.push('\n');
                    for line in &lines[body_start..body_start + take_n] {
                        let _ = writeln!(out, "{}", window::line(line, Some(hits)));
                    }
                    if total_body_lines > take_n {
                        let truncated = total_body_lines - take_n;
                        let _ = write!(
                            out,
                            "… ({truncated} more {} — pass --expand to see the full section)",
                            format::noun(truncated, "line", "lines")
                        );
                    }
                    return (out.len(), None);
                }
            }
        }
    }

    // A definition whose body this response already shows points up at it
    // instead of repeating it. Only an expansion can repeat a body, so
    // nothing is looked up when none is left.
    let body = m
        .def_range
        .filter(|_| m.is_definition && *expand_remaining > 0)
        .map(|(start, _)| (m.path.clone(), start));
    let deduped = body.as_ref().is_some_and(|body| shown.holds(body));
    // expand_match always prints a range containing m.line (a definition's
    // def_range holds its name line; the ±10 fallback for def_range: None /
    // usages trivially contains it), so the raw "-> [line] text" preview would
    // reprint m.text byte-for-byte inside the fence below. Only the
    // structural outline_context (neighboring entries' signatures, not the
    // matched line's own source) survives alongside an expansion.
    let read_whole = within_parse_limit(&m.path);
    let fence_will_follow = *expand_remaining > 0
        && read_whole
        && !deduped
        && !(multi_file && expanded_files.contains(&m.path));

    // Skip outline for small files — the expanded code speaks for itself
    if m.file_lines < 50 {
        if !fence_will_follow {
            let _ = write!(
                out,
                "\n-> [{}]   {}",
                m.line,
                window::line(&m.text, Some(hits))
            );
        }
    } else if let Some(context) = outline_context_for_match(&m.path, m.line, cache) {
        out.push_str(&context);
    } else if !fence_will_follow {
        let _ = write!(
            out,
            "\n-> [{}]   {}",
            m.line,
            window::line(&m.text, Some(hits))
        );
    }

    // Everything from here on is the expansion, which a tight budget can
    // drop while keeping the lines above.
    let body_start = out.len();
    let mut shown_body = None;

    if *expand_remaining > 0 {
        if deduped {
            if let Some((start, end)) = m.def_range {
                let _ = write!(
                    out,
                    "\n\n[shown above] {}:{}-{} {}",
                    rel(&m.path, scope),
                    start,
                    end,
                    window::line(&m.text, Some(hits))
                );
            }
        } else {
            let skip = multi_file && expanded_files.contains(&m.path);
            if read_whole && !skip {
                if let Some((code, content)) = expand_match(m, hits, scope) {
                    let file_type =
                        tilth_core::lang::detect_file_type_with_content(&m.path, &content);
                    let mut skip_lines = strip::strip_noise(&content, &m.path, m.def_range);

                    if let Some((def_start, def_end)) = m.def_range {
                        if let tilth_core::types::FileType::Code(_) = file_type {
                            if let Some(keep) = truncate::select_diverse_lines(
                                &content,
                                def_start,
                                def_end,
                                boost_query(m),
                            ) {
                                let keep_set: HashSet<u32> = keep.into_iter().collect();
                                for ln in def_start..=def_end {
                                    if !keep_set.contains(&ln) {
                                        skip_lines.insert(ln);
                                    }
                                }
                            }
                        }
                    }

                    let stripped_code = if skip_lines.is_empty() {
                        code
                    } else {
                        filter_code_lines(&code, &skip_lines)
                    };

                    out.push('\n');
                    out.push_str(&stripped_code);

                    if m.is_definition && m.def_range.is_some() {
                        if let Some(body) = body {
                            shown.staged.insert(body.clone());
                            shown_body = Some(body);
                        }
                        if let tilth_core::types::FileType::Code(lang) = file_type {
                            let callee_names = tilth_core::search::callees::extract_callee_names(
                                &content,
                                lang,
                                m.def_range,
                            );
                            if !callee_names.is_empty() {
                                let first_hop = tilth_core::search::callees::resolve_callees(
                                    &callee_names,
                                    &m.path,
                                    &content,
                                    bloom,
                                );
                                let mut shown: Vec<_> = first_hop
                                    .iter()
                                    .filter(|c| m.def_name.as_ref() != Some(&c.name))
                                    .cloned()
                                    .collect();
                                let total = shown.len();
                                if total > CALLS_SHOWN {
                                    shown.sort_by_key(|c| i32::from(c.file == m.path));
                                    shown.truncate(CALLS_SHOWN);
                                }
                                // The second hop only under the callees shown,
                                // so a hidden one spends none of the budget.
                                let nodes = tilth_core::search::callees::resolve_second_hops(
                                    shown,
                                    &first_hop,
                                    bloom,
                                    CHILDREN_SHOWN,
                                );

                                if !nodes.is_empty() {
                                    out.push_str("\n\n-- calls --");
                                    for n in &nodes {
                                        let c = &n.callee;
                                        let _ = write!(
                                            out,
                                            "\n  {}  {}:{}-{}",
                                            c.name,
                                            rel(&c.file, scope),
                                            c.start_line,
                                            c.end_line
                                        );
                                        if let Some(ref sig) = c.signature {
                                            let _ = write!(out, "  {sig}");
                                        }
                                        for child in &n.children {
                                            let _ = write!(
                                                out,
                                                "\n    -> {}  {}:{}-{}",
                                                child.name,
                                                rel(&child.file, scope),
                                                child.start_line,
                                                child.end_line
                                            );
                                            if let Some(ref sig) = child.signature {
                                                let _ = write!(out, "  {sig}");
                                            }
                                        }
                                        if let Some(more) =
                                            format::and_more(n.children_found, n.children.len())
                                        {
                                            let _ = write!(out, "\n    ... {more}");
                                        }
                                    }
                                    if let Some(more) = format::and_more(total, CALLS_SHOWN) {
                                        let _ = write!(out, "\n  ... {more}");
                                    }
                                }
                            }

                            if let Some(def_range) = m.def_range {
                                let entries =
                                    tilth_core::lang::outline::get_outline_entries(&content, lang);
                                if let Some(parent) = siblings::find_parent_entry(&entries, m.line)
                                {
                                    let refs = siblings::extract_sibling_references(
                                        &content, lang, def_range,
                                    );
                                    if !refs.is_empty() {
                                        let filtered: Vec<String> =
                                            if let Some(ref name) = m.def_name {
                                                refs.into_iter().filter(|r| r != name).collect()
                                            } else {
                                                refs
                                            };

                                        let resolved =
                                            siblings::resolve_siblings(&filtered, &parent.children);
                                        if !resolved.is_empty() {
                                            out.push_str("\n\n-- siblings --");
                                            for s in resolved.iter().take(SIBLINGS_SHOWN) {
                                                let _ = write!(
                                                    out,
                                                    "\n  {}  {}:{}-{}  {}",
                                                    s.name,
                                                    rel(&m.path, scope),
                                                    s.start_line,
                                                    s.end_line,
                                                    s.signature,
                                                );
                                            }
                                            if let Some(more) =
                                                format::and_more(resolved.len(), SIBLINGS_SHOWN)
                                            {
                                                let _ = write!(out, "\n  ... {more}");
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }

                    *expand_remaining -= 1;
                    expanded_files.insert(m.path.clone());
                }
            }
        }
    }
    (body_start, shown_body)
}

/// Format a symbol/content search result.
/// When an outline cache is available, wraps each match in the file's outline context.
/// When `expand > 0`, the top N matches inline actual code (def body or ±10 lines).
/// When there are >5 matches, groups them into facets for easier navigation.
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
fn find_basename_candidate(matches: &[Match], query_lower: &str) -> Option<PathBuf> {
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
    matches: &[Match],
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
        .filter(|path| within_parse_limit(path))?;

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
    walk: Walk<'_>,
    cache: &OutlineCache,
    bloom: &tilth_core::index::bloom::BloomFilterCache,
    expand: usize,
    budget: Option<u64>,
) -> Result<String, TilthError> {
    // The shown matches; `fit_answer` puts the header and the location list
    // above them.
    let mut out = String::new();
    let mut shown = ShownBodies::default();
    let mut expand_remaining = expand;
    let mut expanded_files = HashSet::new();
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

        // Format each non-empty facet with a heading that counts what it
        // shows of its total. The location list holds the rest.
        if !faceted.definitions.is_empty() {
            let _ = write!(
                out,
                "\n\n## Definitions ({})",
                count_label(faceted.definitions.len(), totals.definitions)
            );
            format_matches(
                &faceted.definitions,
                &result.hits,
                &result.scope,
                cache,
                &mut shown,
                bloom,
                &mut expand_remaining,
                &mut expanded_files,
                &mut out,
                &mut segments,
            );
        }

        if !faceted.implementations.is_empty() {
            let _ = write!(
                out,
                "\n\n## Implementations ({})",
                count_label(faceted.implementations.len(), totals.implementations)
            );
            format_matches(
                &faceted.implementations,
                &result.hits,
                &result.scope,
                cache,
                &mut shown,
                bloom,
                &mut expand_remaining,
                &mut expanded_files,
                &mut out,
                &mut segments,
            );
        }

        if !faceted.tests.is_empty() {
            let _ = write!(
                out,
                "\n\n## Tests ({})",
                count_label(faceted.tests.len(), totals.tests)
            );
            // Compact test format — one line per match, no expand budget
            // consumed. The lines are one block, as a group of usages is.
            let start = out.len();
            for m in &faceted.tests {
                let _ = write!(
                    out,
                    "\n  {}:{} — {}",
                    rel(&m.path, &result.scope),
                    m.line,
                    window::line(m.text.trim(), Some(&result.hits))
                );
            }
            segments.push(alloc::Block {
                value: faceted
                    .tests
                    .iter()
                    .map(|m| i64::from(m.def_weight))
                    .max()
                    .unwrap_or(0),
                start,
                body_start: out.len(),
                end: out.len(),
                shown: None,
                matches: faceted.tests.len(),
            });
        }

        if !faceted.usages_local.is_empty() {
            let _ = write!(
                out,
                "\n\n## Usages — same package ({})",
                count_label(faceted.usages_local.len(), totals.usages_local)
            );
            format_matches(
                &faceted.usages_local,
                &result.hits,
                &result.scope,
                cache,
                &mut shown,
                bloom,
                &mut expand_remaining,
                &mut expanded_files,
                &mut out,
                &mut segments,
            );
        }

        if !faceted.usages_cross.is_empty() {
            let _ = write!(
                out,
                "\n\n## Usages — other ({})",
                count_label(faceted.usages_cross.len(), totals.usages_cross)
            );
            format_matches(
                &faceted.usages_cross,
                &result.hits,
                &result.scope,
                cache,
                &mut shown,
                bloom,
                &mut expand_remaining,
                &mut expanded_files,
                &mut out,
                &mut segments,
            );
        }
    } else {
        // Linear display for ≤5 matches
        format_matches(
            &result.matches,
            &result.hits,
            &result.scope,
            cache,
            &mut shown,
            bloom,
            &mut expand_remaining,
            &mut expanded_files,
            &mut out,
            &mut segments,
        );
    }

    out.push_str(&skipped_large_note(result));

    let budget_tokens = budget.unwrap_or(crate::budget::DEFAULT_BUDGET);
    let header = result_header(result);
    let mut out = fit_answer(
        &result_parts(result, &header),
        &out,
        &mut segments,
        budget_tokens,
    );

    let tokens = estimate_tokens(out.len() as u64);
    let token_str = format_token_count(tokens);
    let _ = write!(out, "\n\n({token_str} tokens)");

    Ok(out)
}

/// What one answer holds besides its shown matches: how it heads itself
/// and what it can list.
struct Parts<'a> {
    /// The header's first line. It ends on the count of every match, and
    /// the answer adds what it lists and shows of them.
    title: &'a str,
    /// The header's lines under the first, each after a `\n`, or `""`.
    note: &'a str,
    /// Every match, counted.
    total: usize,
    /// The matches the body shows before any fit.
    shown: usize,
    locations: &'a locations::Locations,
    /// What the list's paths are relative to.
    scope: &'a Path,
}

/// Tokens an answer leaves of its budget for what follows its last cut:
/// the header's clause, the line that says what the cut left out, and the
/// token count, so no later cut of the response takes more.
const CUT_RESERVE: u64 = 20;

/// An answer within `budget` tokens: its header, the first shown match, its
/// location list when it does not show every match whole, then the other
/// shown matches. `body` holds the shown matches as `segments`. Symbol,
/// text and caller search answer through it, each answer of a several-name
/// search with its share of the response's budget.
///
/// The body is fitted to the budget first, so the first match keeps what
/// the answer gave it without a list. The list takes the room after it,
/// in the first form that fits; the other matches take what is left, cut
/// at a block boundary as `budget::apply` cuts. The header counts the
/// matches that are left.
fn fit_answer(parts: &Parts<'_>, body: &str, segments: &mut [alloc::Block], budget: u64) -> String {
    let (title, note) = (parts.title, parts.note);
    let whole = format!("{title}{note}{body}");
    if parts.total <= parts.shown && crate::budget::fits(&whole, budget) {
        return whole;
    }
    let header_tokens = estimate_tokens((title.len() + note.len()) as u64);
    let body = alloc::fit_to_budget(body, segments, budget.saturating_sub(header_tokens));
    let first_end = segments
        .iter()
        .find(|block| block.start < block.end)
        .map_or(body.len(), |block| block.end);
    let cut_budget = budget.saturating_sub(CUT_RESERVE);
    // Four bytes more for the `\n\n##` the cut ends on after the list.
    let room =
        crate::budget::kept_after_first_line(cut_budget).saturating_sub(note.len() + first_end + 4);
    let listing = locations::list(parts.locations, parts.scope, room, budget);
    let (first, rest) = body.split_at(first_end);
    let answer = format!("{title}{note}{first}{}{rest}", listing.text);
    let kept = crate::budget::retained_prefix_len(&answer, cut_budget);

    let mut shown = 0;
    for block in segments.iter_mut() {
        // How far the block moved from `body` into `answer`.
        let shift = title.len()
            + note.len()
            + if block.start < first_end {
                0
            } else {
                listing.text.len()
            };
        if block.start < block.end && shift + block.start < kept {
            shown += block.matches;
        }
        if shift + block.end > kept {
            block.shown = None;
        }
    }
    let mut out = format!(
        "{title}{}{}",
        listing.form.coverage(shown),
        &answer[title.len()..kept]
    );
    if kept < answer.len() {
        out.push_str(&crate::budget::truncation_line(answer.len() - kept, budget));
    }
    out
}

/// The parts of a symbol or text search's answer.
fn result_parts<'a>(result: &'a SearchResult, header: &'a (String, String)) -> Parts<'a> {
    Parts {
        title: &header.0,
        note: &header.1,
        total: result.total_found,
        shown: result.matches.len(),
        locations: &result.locations,
        scope: &result.scope,
    }
}

/// Whether the file at `path` is within the parse limit, so the renderer
/// may read and parse it whole: to expand a match, label the markdown
/// section around it, or outline the file. Text search also finds matches
/// in bigger files, and those show only their matched line.
fn within_parse_limit(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.len() <= tilth_core::source::MAX_FILE_SIZE)
}

/// Inline the actual code for a match. Returns `(formatted_block, raw_content)`.
/// The raw content is returned so the caller can reuse it (e.g. for related-file hints)
/// without a redundant file read.
///
/// For definitions: use tree-sitter node range (`def_range`).
/// For usages: ±10 lines around the match.
fn expand_match(m: &Match, hits: &RegexMatcher, scope: &Path) -> Option<(String, String)> {
    let content = tilth_core::source::read_source(&m.path).ok().flatten()?;
    let lines: Vec<&str> = content.lines().collect();
    let total = lines.len() as u32;

    let (mut start, end) = if estimate_tokens(content.len() as u64) < EXPAND_FULL_FILE_THRESHOLD {
        (1, total)
    } else {
        let (s, e) = m
            .def_range
            .unwrap_or_else(|| (m.line.saturating_sub(10), m.line.saturating_add(10)));
        (s.max(1), e.min(total))
    };

    // Skip leading import blocks in expanded definitions near top of file
    if m.is_definition && start <= 5 {
        let mut first_non_import = start;
        for i in start..=end {
            let idx = (i - 1) as usize;
            if idx >= lines.len() {
                break;
            }
            let trimmed = lines[idx].trim();
            let is_import = trimmed.starts_with("use ")
                || trimmed.starts_with("import ")
                || trimmed.starts_with("from ")
                || trimmed.starts_with("#include")
                || trimmed.starts_with("require(")
                || trimmed.starts_with("require ")
                || (trimmed.starts_with("const ") && trimmed.contains("= require("));

            if !is_import && !trimmed.is_empty() {
                first_non_import = i;
                break;
            }
        }
        // Guard: only skip if we found at least one non-import line
        if first_non_import > start && first_non_import <= end {
            start = first_non_import;
        }
    }

    let mut out = String::new();
    let _ = write!(out, "\n```{}:{}-{}", rel(&m.path, scope), start, end);

    // Track consecutive blank lines for collapsing
    let mut prev_blank = false;
    for i in start..=end {
        let idx = (i - 1) as usize;
        if idx < lines.len() {
            let line = lines[idx];
            let is_blank = line.trim().is_empty();

            // Skip consecutive blank lines (keep first, drop rest)
            if is_blank && prev_blank {
                continue;
            }

            let _ = write!(out, "\n{i:>4} | {}", window::line(line, Some(hits)));
            prev_blank = is_blank;
        }
    }
    out.push_str("\n```");
    Some((out, content))
}

/// Filter formatted code lines using a set of line numbers to skip.
/// Input is the fenced code block from `expand_match` (opening/closing fence lines
/// plus numbered content lines). Inserts gap markers for runs of >3 skipped lines.
fn filter_code_lines(code: &str, skip_lines: &HashSet<u32>) -> String {
    let mut kept: Vec<String> = Vec::new();
    let mut consecutive_skipped: u32 = 0;

    for segment in code.split('\n') {
        // Fence lines and the leading empty segment pass through unchanged
        if segment.starts_with("```") || segment.is_empty() {
            flush_gap_marker(&mut kept, &mut consecutive_skipped);
            kept.push(segment.to_owned());
            continue;
        }

        // Extract line number from formatted line: "  42 | content"
        let line_num = segment
            .find('|')
            .and_then(|pos| segment[..pos].trim().parse::<u32>().ok());

        if let Some(num) = line_num {
            if skip_lines.contains(&num) {
                consecutive_skipped += 1;
                continue;
            }
        }

        flush_gap_marker(&mut kept, &mut consecutive_skipped);
        kept.push(segment.to_owned());
    }

    kept.join("\n")
}

/// If >3 lines were skipped consecutively, push a gap marker and reset counter.
fn flush_gap_marker(kept: &mut Vec<String>, consecutive_skipped: &mut u32) {
    if *consecutive_skipped > 3 {
        kept.push(format!(
            "       ... ({} lines omitted)",
            *consecutive_skipped
        ));
    }
    *consecutive_skipped = 0;
}

/// Get cached outline string for a file. Returns None for non-code or huge files.
fn get_outline_str(path: &std::path::Path, cache: &OutlineCache) -> Option<std::sync::Arc<str>> {
    if !matches!(tilth_core::lang::detect_file_type(path), FileType::Code(_)) {
        return None;
    }
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    if meta.len() > tilth_core::source::MAX_FILE_SIZE {
        return None;
    }
    // The cache is shared with read and map, so the language comes from the
    // content as theirs does: a `.h` holding C++ is C++.
    Some(cache.get_or_compute(path, mtime, || {
        // An unreadable file gets an empty outline, so its matches show no
        // outline context; the matches themselves are reported either way.
        let content = tilth_core::source::read_source(path)
            .ok()
            .flatten()
            .unwrap_or_default();
        let file_type = tilth_core::lang::detect_file_type_with_content(path, &content);
        read::outline::generate(path, file_type, &content, false)
    }))
}

/// Find the outline entry index that encloses the given line.
fn find_enclosing_outline_idx(
    path: &std::path::Path,
    match_line: u32,
    cache: &OutlineCache,
) -> Option<usize> {
    let outline_str = get_outline_str(path, cache)?;
    let outline_lines: Vec<&str> = outline_str.lines().collect();
    outline_lines.iter().position(|line| {
        extract_line_range(line).is_some_and(|(s, e)| match_line >= s && match_line <= e)
    })
}

/// Build outline context around a match — ±2 entries around the enclosing one.
fn outline_context_for_match(
    path: &std::path::Path,
    match_line: u32,
    cache: &OutlineCache,
) -> Option<String> {
    let outline_str = get_outline_str(path, cache)?;
    let outline_lines: Vec<&str> = outline_str.lines().collect();
    if outline_lines.is_empty() {
        return None;
    }

    let match_idx = outline_lines.iter().position(|line| {
        extract_line_range(line).is_some_and(|(s, e)| match_line >= s && match_line <= e)
    })?;

    let start = match_idx.saturating_sub(2);
    let end = (match_idx + 3).min(outline_lines.len());

    let mut context = String::new();
    for (i, line) in outline_lines.iter().enumerate().take(end).skip(start) {
        if i == match_idx {
            let _ = write!(context, "\n-> {line}");
        } else {
            let _ = write!(context, "\n  {line}");
        }
    }
    Some(context)
}

/// Annotate a usage match with its enclosing scope: `"function foo"` /
/// `"class Bar"` for code (via tree-sitter), `"§Heading"` for markdown
/// (via line walk). Returns `None` for top-level matches and unsupported
/// file types — the formatter renders those without an `in …` suffix.
fn enclosing_scope_label(
    path: &std::path::Path,
    match_line: u32,
    cache: &OutlineCache,
) -> Option<String> {
    match tilth_core::lang::detect_file_type(path) {
        FileType::Code(_) => {
            let s = tilth_core::search::scope::enclosing_definition_at(path, match_line, cache)?;
            Some(format!("{} {}", s.kind, s.name))
        }
        FileType::Markdown => markdown_enclosing_scope(path, match_line),
        _ => None,
    }
}

/// Find the deepest ATX-heading section that encloses `match_line`. Returns
/// the heading text prefixed with `§`. A `# foo` line inside a fenced or
/// indented code block is NOT a heading — the tree-sitter-md block grammar
/// owns that distinction, so we don't need our own fence pre-pass.
fn markdown_enclosing_scope(path: &std::path::Path, match_line: u32) -> Option<String> {
    if match_line == 0 || !within_parse_limit(path) {
        return None;
    }
    let content = tilth_core::source::read_source(path).ok().flatten()?;
    let tree = tilth_core::lang::outline::parse_markdown(&content)?;
    let lines: Vec<&str> = content.lines().collect();
    let mut best: Option<(tree_sitter::Node, u32)> = None;
    walk_md_for_enclosing(tree.root_node(), match_line, &mut best);
    let (heading, _) = best?;
    let text = tilth_core::lang::outline::heading_text(heading, &lines);
    if text.is_empty() {
        return None;
    }
    let display: String = if text.chars().count() > 60 {
        let mut s: String = text.chars().take(57).collect();
        s.push_str("...");
        s
    } else {
        text
    };
    Some(format!("§{display}"))
}

fn walk_md_for_enclosing<'a>(
    node: tree_sitter::Node<'a>,
    match_line: u32,
    best: &mut Option<(tree_sitter::Node<'a>, u32)>,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() != "section" {
            continue;
        }
        let start = (child.start_position().row + 1) as u32;
        let end_excl = child.end_position();
        let end = if end_excl.column == 0 {
            end_excl.row as u32
        } else {
            (end_excl.row + 1) as u32
        };
        if match_line < start || match_line > end {
            continue;
        }
        // Section contains match_line. Record its heading if it has one,
        // then recurse to find a deeper section.
        let mut sec_cursor = child.walk();
        if let Some(heading) = child
            .children(&mut sec_cursor)
            .find(|c| c.kind() == "atx_heading")
        {
            // Update best to the *deepest* (largest start_line) match.
            match best {
                Some((_, prev_start)) if *prev_start >= start => {}
                _ => *best = Some((heading, start)),
            }
        }
        walk_md_for_enclosing(child, match_line, best);
    }
}

/// Extract (`start_line`, `end_line`) from an outline entry like "[20-115]" or "[16]".
fn extract_line_range(line: &str) -> Option<(u32, u32)> {
    let trimmed = line.trim();
    if !trimmed.starts_with('[') {
        return None;
    }
    let end = trimmed.find(']')?;
    let range_str = &trimmed[1..end];
    if let Some((a, b)) = range_str.split_once('-') {
        let start: u32 = a.trim().parse().ok()?;
        // Handle import ranges like "[1-]"
        let end: u32 = if b.trim().is_empty() {
            start
        } else {
            b.trim().parse().ok()?
        };
        Some((start, end))
    } else {
        let n: u32 = range_str.trim().parse().ok()?;
        Some((n, n))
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
    use std::collections::HashSet;
    use tilth_core::search::walk::WalkConfig;

    /// What a symbol search for `name` counts as a hit on a line.
    fn hits(name: &str) -> RegexMatcher {
        symbol::word_matcher(name, name).unwrap()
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

    // ── enclosing_scope_label / markdown tests ──

    #[test]
    fn scope_label_code_combines_kind_and_name() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.ts");
        std::fs::write(&p, "class Foo {\n  bar() {\n    const x = 1;\n  }\n}\n").unwrap();
        let cache = OutlineCache::new();
        let label = enclosing_scope_label(&p, 3, &cache).unwrap();
        assert_eq!(label, "function Foo.bar");
    }

    #[test]
    fn scope_label_markdown_returns_section() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        std::fs::write(
            &p,
            "# Top\n\n## Cost Accounting\n\nsome text\n\nmore text\n",
        )
        .unwrap();
        let cache = OutlineCache::new();
        let label = enclosing_scope_label(&p, 7, &cache).unwrap();
        assert_eq!(label, "§Cost Accounting");
    }

    #[test]
    fn markdown_scope_truncates_long_headings() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        let long = "x".repeat(80);
        std::fs::write(&p, format!("## {long}\n\nbody\n")).unwrap();
        let label = markdown_enclosing_scope(&p, 3).unwrap();
        // 60-char window means 57 chars + "..." (display starts after the "§").
        assert!(label.starts_with("§"));
        assert!(label.ends_with("..."));
        assert_eq!(label.chars().count(), 1 + 57 + 3);
    }

    #[test]
    fn markdown_scope_returns_none_before_first_heading() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        std::fs::write(&p, "preamble line one\npreamble line two\n").unwrap();
        assert!(markdown_enclosing_scope(&p, 2).is_none());
    }

    /// `#`-prefixed lines inside fenced code blocks are NOT headings, so they
    /// must not become the enclosing scope label of usages on adjacent lines.
    /// Pre-fix this returned `§...` derived from a Python comment inside the
    /// fence; post-fix the AST owns the distinction.
    #[test]
    fn markdown_scope_skips_hashes_inside_fenced_code() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        std::fs::write(
            &p,
            "## Outer\n\nbefore fence\n\n```python\n# fake heading\nx = 1\n```\n\nafter fence\n",
        )
        .unwrap();
        // Line 7 (`x = 1`) is inside the fence; the only real heading is `## Outer`.
        let label = markdown_enclosing_scope(&p, 7).unwrap();
        assert_eq!(label, "§Outer");
    }

    /// `CommonMark` §4.6.1 caps ATX headings at 6 leading `#`s. 7+ hashes is
    /// raw text, not a heading, and must not surface as the enclosing scope.
    /// Pre-AST migration the regex matched `#######` and produced a bogus
    /// `§# Fake Heading 7` label.
    #[test]
    fn markdown_scope_rejects_seven_hash_atx_heading() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        std::fs::write(
            &p,
            "## Real Heading\n\nbody line\n\n####### Fake Heading 7\n\ntrailing line\n",
        )
        .unwrap();
        // Line 5 is the 7-hash line; line 7 is the line after.
        // Both should resolve to the only real heading, "Real Heading".
        assert_eq!(
            markdown_enclosing_scope(&p, 5),
            Some("§Real Heading".to_string())
        );
        assert_eq!(
            markdown_enclosing_scope(&p, 7),
            Some("§Real Heading".to_string())
        );
    }

    /// `CommonMark` §4.6.1 requires whitespace after the leading `#`s. `##NoSpace`
    /// is paragraph text, not a heading. Pre-AST migration the regex accepted
    /// it and produced `§NoSpace`.
    #[test]
    fn markdown_scope_rejects_no_space_atx_heading() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        std::fs::write(&p, "## Real Heading\n\n##NoSpace\n\ntrailing line\n").unwrap();
        // Line 3 is the no-space candidate; both line 3 and line 5 must
        // resolve to the only real heading.
        assert_eq!(
            markdown_enclosing_scope(&p, 3),
            Some("§Real Heading".to_string())
        );
        assert_eq!(
            markdown_enclosing_scope(&p, 5),
            Some("§Real Heading".to_string())
        );
    }

    #[test]
    fn format_single_match_renders_usage_scope_suffix() {
        use crate::types::Match;

        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.ts");
        std::fs::write(&p, "class Foo {\n  bar() {\n    const x = 1;\n  }\n}\n").unwrap();

        let m = Match {
            path: p,
            line: 3,
            text: "    const x = 1;".to_string(),
            is_definition: false,
            exact: false,
            file_lines: 5,
            mtime: SystemTime::now(),
            def_range: None,
            def_name: None,
            def_weight: 0,
            impl_target: None,
        };
        let cache = OutlineCache::new();
        let bloom = tilth_core::index::bloom::BloomFilterCache::new();
        let mut expand_remaining = 0usize;
        let mut expanded_files: HashSet<PathBuf> = HashSet::new();
        let mut out = String::new();

        format_single_match(
            &m,
            &hits("x"),
            tmp.path(),
            &cache,
            &mut ShownBodies::default(),
            &bloom,
            &mut expand_remaining,
            &mut expanded_files,
            false,
            &mut out,
        );

        assert!(
            out.contains("[usage in function Foo.bar]"),
            "expected scope suffix in output, got: {out}"
        );
    }

    #[test]
    fn format_single_match_does_not_duplicate_expanded_line() {
        use crate::types::Match;

        // Small file (<50 lines) with no doc comment above the definition —
        // the outline-context preview at line 627 prints `m.text` verbatim,
        // and expand_match's whole-file expansion (small files expand fully,
        // see EXPAND_FULL_FILE_THRESHOLD) includes that same source line
        // again in the fence right below it.
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("small.rs");
        let src = "pub struct Thing;\n\nimpl Thing {\n    pub fn exit_code(&self) -> i32 {\n        0\n    }\n}\n";
        std::fs::write(&p, src).unwrap();

        let m = Match {
            path: p,
            line: 4,
            text: "    pub fn exit_code(&self) -> i32 {".to_string(),
            is_definition: true,
            exact: true,
            file_lines: 7,
            mtime: SystemTime::now(),
            def_range: Some((4, 6)),
            def_name: Some("exit_code".to_string()),
            def_weight: 100,
            impl_target: None,
        };
        let cache = OutlineCache::new();
        let bloom = tilth_core::index::bloom::BloomFilterCache::new();
        let mut expand_remaining = 1usize;
        let mut expanded_files: HashSet<PathBuf> = HashSet::new();
        let mut out = String::new();

        format_single_match(
            &m,
            &hits("exit_code"),
            tmp.path(),
            &cache,
            &mut ShownBodies::default(),
            &bloom,
            &mut expand_remaining,
            &mut expanded_files,
            false,
            &mut out,
        );

        let needle = "pub fn exit_code(&self) -> i32 {";
        let occurrences = out.matches(needle).count();
        assert_eq!(
            occurrences, 1,
            "expanded line must appear exactly once, got {occurrences} in: {out}"
        );
    }

    #[test]
    fn boost_query_routes_impl_target_into_truncation() {
        use crate::types::Match;

        let base = Match {
            path: PathBuf::from("x.rs"),
            line: 1,
            text: String::new(),
            is_definition: true,
            exact: true,
            file_lines: 200,
            mtime: SystemTime::now(),
            def_range: Some((1, 200)),
            def_name: None,
            def_weight: 0,
            impl_target: None,
        };

        // Plain definition: the searched token is the symbol name in def_name.
        let plain = Match {
            def_name: Some("handle_request".to_string()),
            ..base.clone()
        };
        assert_eq!(boost_query(&plain), Some("handle_request"));

        // impl match: def_name is the rendered label ("impl Iterator for Counter")
        // which never appears in the body — the searched trait lives in
        // impl_target. Regression guard for the dead-boost bug where def_name was
        // passed and the boost matched nothing.
        let impl_match = Match {
            def_name: Some("impl Iterator for Counter".to_string()),
            impl_target: Some("Iterator".to_string()),
            ..base.clone()
        };
        assert_eq!(boost_query(&impl_match), Some("Iterator"));

        // No names: no boost.
        assert_eq!(boost_query(&base), None);
    }

    /// The location list is for the matches an answer does not show: an
    /// answer that shows every match whole has none, and its header counts
    /// them bare.
    #[test]
    fn an_answer_that_shows_every_match_has_no_location_list() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("a.rs"),
            "fn few_k() {}\nfn b() { few_k(); }\n",
        )
        .unwrap();
        let out = search_content_expanded(
            "few_k",
            Walk::new(tmp.path(), WalkConfig::default()),
            &OutlineCache::new(),
            Options::default(),
        )
        .unwrap();
        assert!(!out.contains("## Locations"), "{out}");
        assert!(out.contains("— 2 matches\n"), "{out}");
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

    #[test]
    fn format_single_match_inlines_markdown_section_body() {
        use crate::types::Match;

        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("notes.md");
        std::fs::write(
            &p,
            "# Top\n\n## Session 50\n\nFirst paragraph.\n\nSecond line.\n\n## Other\n\nUnrelated.\n",
        )
        .unwrap();

        // Mimic the `Match` `find_defs_markdown_buf` would produce for a
        // markdown-heading def: weight 30, def_range covers the section span.
        let m = Match {
            path: p,
            line: 3, // `## Session 50`
            text: "## Session 50".to_string(),
            is_definition: true,
            exact: true,
            file_lines: 10,
            mtime: SystemTime::now(),
            def_range: Some((3, 7)), // heading line .. section_end (1-indexed inclusive)
            def_name: Some("Session 50".to_string()),
            def_weight: 30,
            impl_target: None,
        };
        let cache = OutlineCache::new();
        let bloom = tilth_core::index::bloom::BloomFilterCache::new();
        let mut expand_remaining = 0usize;
        let mut expanded_files: HashSet<PathBuf> = HashSet::new();
        let mut out = String::new();

        format_single_match(
            &m,
            &hits("Session 50"),
            tmp.path(),
            &cache,
            &mut ShownBodies::default(),
            &bloom,
            &mut expand_remaining,
            &mut expanded_files,
            false,
            &mut out,
        );

        assert!(
            out.contains("First paragraph."),
            "section body must be inlined, got: {out:?}"
        );
        assert!(
            out.contains("Second line."),
            "section body must include later body lines, got: {out:?}"
        );
        assert!(
            !out.contains("Unrelated."),
            "must stop at section_end, got: {out:?}"
        );
    }

    #[test]
    fn format_single_match_caps_long_markdown_section() {
        use crate::types::Match;

        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("long.md");
        // Heading on line 1, then 60 body lines.
        let mut content = String::from("## Big Section\n");
        for i in 0..60 {
            let _ = writeln!(content, "body line {i}");
        }
        std::fs::write(&p, &content).unwrap();

        let m = Match {
            path: p,
            line: 1,
            text: "## Big Section".to_string(),
            is_definition: true,
            exact: true,
            file_lines: 61,
            mtime: SystemTime::now(),
            def_range: Some((1, 61)),
            def_name: Some("Big Section".to_string()),
            def_weight: 30,
            impl_target: None,
        };
        let cache = OutlineCache::new();
        let bloom = tilth_core::index::bloom::BloomFilterCache::new();
        let mut expand_remaining = 0usize;
        let mut expanded_files: HashSet<PathBuf> = HashSet::new();
        let mut out = String::new();

        format_single_match(
            &m,
            &hits("Big Section"),
            tmp.path(),
            &cache,
            &mut ShownBodies::default(),
            &bloom,
            &mut expand_remaining,
            &mut expanded_files,
            false,
            &mut out,
        );

        // Cap is 40 lines; expect 60 - 40 = 20 truncated.
        assert!(
            out.contains("body line 0"),
            "first body line must appear, got: {out:?}"
        );
        assert!(
            out.contains("body line 39"),
            "last kept body line must appear, got: {out:?}"
        );
        assert!(
            !out.contains("body line 40"),
            "body line beyond cap must be trimmed, got: {out:?}"
        );
        assert!(
            out.contains("20 more lines"),
            "must signal truncated lines, got: {out:?}"
        );
        assert!(
            out.contains("--expand"),
            "tail must point to --expand for full section, got: {out:?}"
        );
    }

    /// 99c4a3d's docstring is explicit: the markdown-section preview is a
    /// fixed-cost short-circuit that bypasses the --expand budget. This pins
    /// that intent — passing a non-zero `expand_remaining` must NOT cause
    /// the renderer to skip the cap. Without this guard, a future refactor
    /// could "fix" the short-circuit by routing through expand and turn
    /// every markdown-heading match into a multi-hundred-line preview.
    #[test]
    fn format_single_match_markdown_cap_bypasses_expand_budget() {
        use crate::types::Match;

        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("long.md");
        let mut content = String::from("## Big Section\n");
        for i in 0..60 {
            let _ = writeln!(content, "body line {i}");
        }
        std::fs::write(&p, &content).unwrap();

        let m = Match {
            path: p,
            line: 1,
            text: "## Big Section".to_string(),
            is_definition: true,
            exact: true,
            file_lines: 61,
            mtime: SystemTime::now(),
            def_range: Some((1, 61)),
            def_name: Some("Big Section".to_string()),
            def_weight: 30,
            impl_target: None,
        };
        let cache = OutlineCache::new();
        let bloom = tilth_core::index::bloom::BloomFilterCache::new();
        // Non-zero expand budget — should NOT change the cap behavior.
        let mut expand_remaining = 5usize;
        let mut expanded_files: HashSet<PathBuf> = HashSet::new();
        let mut out = String::new();

        format_single_match(
            &m,
            &hits("Big Section"),
            tmp.path(),
            &cache,
            &mut ShownBodies::default(),
            &bloom,
            &mut expand_remaining,
            &mut expanded_files,
            false,
            &mut out,
        );

        // Body lines beyond the cap must still be trimmed.
        assert!(
            !out.contains("body line 40"),
            "cap must apply even with non-zero expand budget, got: {out:?}"
        );
        assert!(
            out.contains("20 more lines"),
            "tail must still report truncated lines, got: {out:?}"
        );
        // Budget must be untouched — short-circuit returns before consuming it.
        assert_eq!(
            expand_remaining, 5,
            "markdown short-circuit must not consume expand budget"
        );
    }

    /// Worst-case bound: with `MAX_MATCHES` = 10 markdown-heading defs each
    /// hitting the 40-line preview cap, total inlined preview content is at
    /// most 10 × 40 = 400 lines. This pins the bound by exercising the cap
    /// and asserting the truncation shape, so a future bump of either
    /// constant can't silently inflate worst-case output without updating
    /// the test.
    #[test]
    fn markdown_preview_cap_constant_unchanged() {
        // Pin both constants — if either changes, this assertion fails and
        // the test author has to consider the worst-case product (currently
        // 10 * 40 = 400 lines extra in default preview, on top of the
        // outline context per match).
        assert_eq!(
            MARKDOWN_PREVIEW_MAX_LINES, 40,
            "if you change MARKDOWN_PREVIEW_MAX_LINES, also re-evaluate the \
             MAX_MATCHES * MARKDOWN_PREVIEW_MAX_LINES worst-case bound \
             (currently 10 * 40 = 400 lines per search response)"
        );
    }

    #[test]
    fn format_grouped_usages_emits_h3_heading() {
        use crate::types::Match;

        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.ts");
        std::fs::write(
            &p,
            "function host() {\n  doThing();\n  doThing();\n  doThing();\n}\n",
        )
        .unwrap();

        let mk = |line: u32| Match {
            path: p.clone(),
            line,
            text: "  doThing();".to_string(),
            is_definition: false,
            exact: false,
            file_lines: 5,
            mtime: SystemTime::now(),
            def_range: None,
            def_name: None,
            def_weight: 0,
            impl_target: None,
        };
        let m1 = mk(2);
        let m2 = mk(3);
        let m3 = mk(4);
        let group: Vec<&Match> = vec![&m1, &m2, &m3];
        let cache = OutlineCache::new();
        let mut out = String::new();
        format_grouped_usages(&group, tmp.path(), &cache, &mut out);

        assert!(
            out.starts_with("\n\n### "),
            "grouped-usage heading must be H3, got: {out:?}"
        );
        assert!(
            !out.starts_with("\n\n## "),
            "grouped-usage heading must not be H2, got: {out:?}"
        );
    }

    // Verify that format_matches records segment byte ranges correctly.
    // Each push must cover non-empty, non-overlapping ranges that index into `out`.
    #[test]
    fn format_matches_segments_record_correct_byte_ranges() {
        use crate::types::Match;
        use tilth_core::index::bloom::BloomFilterCache;

        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.rs");
        std::fs::write(&p, "fn alpha() {}\nfn beta() {}\nfn gamma() {}\n").unwrap();

        let mk = |line: u32, weight: u16, name: &str| Match {
            path: p.clone(),
            line,
            text: format!("fn {name}()"),
            is_definition: true,
            exact: true,
            file_lines: 3,
            mtime: SystemTime::now(),
            def_range: Some((line, line)),
            def_name: Some(name.to_string()),
            def_weight: weight,
            impl_target: None,
        };

        let matches = vec![mk(1, 30, "alpha"), mk(2, 10, "beta"), mk(3, 50, "gamma")];
        let cache = OutlineCache::new();
        let bloom = BloomFilterCache::new();
        let mut out = String::from("HEADER");
        let mut segments: Vec<alloc::Block> = Vec::new();
        let mut expand_remaining = 0usize;
        let mut expanded_files = HashSet::new();

        format_matches(
            &matches,
            &hits("alpha"),
            tmp.path(),
            &cache,
            &mut ShownBodies::default(),
            &bloom,
            &mut expand_remaining,
            &mut expanded_files,
            &mut out,
            &mut segments,
        );

        // One segment per match (all singletons — definitions are never grouped).
        assert_eq!(segments.len(), 3, "expected one segment per match");

        // Values must match def_weight casts.
        assert_eq!(segments[0].value, 30i64);
        assert_eq!(segments[1].value, 10i64);
        assert_eq!(segments[2].value, 50i64);

        // Ranges must be valid, non-empty, and non-overlapping.
        let mut cursor = "HEADER".len();
        for (i, b) in segments.iter().enumerate() {
            let (start, end) = (b.start, b.end);
            assert!(start >= cursor, "segment {i} start < cursor");
            assert!(
                (start..=end).contains(&b.body_start),
                "segment {i} body start outside the block"
            );
            assert!(end > start, "segment {i} is empty");
            assert!(end <= out.len(), "segment {i} end out of bounds");
            // Slice must not panic (validates char-boundary alignment).
            let _ = &out[start..end];
            cursor = end;
        }
    }

    /// Regression for the hardcoded-`DEFAULT_BUDGET` bug: `fit_to_budget` must
    /// receive the caller's real `budget` instead of always being called with
    /// `crate::budget::DEFAULT_BUDGET` (`24_000`). Fixture: one real definition
    /// (`budget_probe_target`, high `def_weight`) plus a usage in a file named
    /// after the query, so `rank::sort`'s `basename_boost` (+500) renders the
    /// usage FIRST despite it being lower-value — this decouples render order
    /// from value order exactly like the audit's live repro. At a small
    /// explicit budget, the positional tail-cut (`budget::apply`) keeps
    /// whatever rendered first (the low-value usage) and severs the
    /// definition; value-based selection (`fit_to_budget`) keeps the
    /// definition (highest value) and cuts the usage's expansion instead.
    #[test]
    fn search_symbol_expanded_threads_real_budget_into_value_selection() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("definition.rs"),
            "pub fn budget_probe_target() {\n    let _ = 1;\n}\n",
        )
        .unwrap();
        // File stem == query triggers basename_boost(+500), outscoring the
        // definition's own boosts (def_weight*10 + definition_name_boost) so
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

        let cache = OutlineCache::new();
        let bloom = tilth_core::index::bloom::BloomFilterCache::new();

        let out = search_symbol_expanded(
            "budget_probe_target",
            Walk::new(tmp.path(), WalkConfig::default()),
            &cache,
            &bloom,
            Options {
                expand: 2,
                context: None,
                full: false,
                budget: Some(400),
            },
        )
        .unwrap();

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

        let cache = OutlineCache::new();
        let bloom = tilth_core::index::bloom::BloomFilterCache::new();
        let out = search_symbol_expanded(
            "big_target",
            Walk::new(tmp.path(), WalkConfig::default()),
            &cache,
            &bloom,
            Options {
                expand: 1,
                context: None,
                full: false,
                budget: Some(300),
            },
        )
        .unwrap();

        assert!(out.contains("### big.rs:1-402 [definition]"), "{out}");
        assert!(out.contains("expansion omitted to fit budget"), "{out}");
        assert!(out.contains("[usage in function user]"), "{out}");
        assert!(!out.contains("lower-value match(es) omitted"), "{out}");
        assert!(!out.contains("let v399"), "{out}");
    }

    /// Regression guard: omitting the budget (`None`) must produce byte-
    /// identical output to before this fix — `DEFAULT_BUDGET` remains the
    /// default, it is simply no longer a hardcode that shadows a real
    /// caller-supplied budget.
    #[test]
    fn search_symbol_expanded_no_budget_matches_default_budget_output() {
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

        let cache = OutlineCache::new();
        let bloom = tilth_core::index::bloom::BloomFilterCache::new();

        let with_none = search_symbol_expanded(
            "budget_probe_target",
            Walk::new(tmp.path(), WalkConfig::default()),
            &cache,
            &bloom,
            Options {
                expand: 2,
                context: None,
                full: false,
                budget: None,
            },
        )
        .unwrap();

        let with_explicit_default = search_symbol_expanded(
            "budget_probe_target",
            Walk::new(tmp.path(), WalkConfig::default()),
            &cache,
            &bloom,
            Options {
                expand: 2,
                context: None,
                full: false,
                budget: Some(crate::budget::DEFAULT_BUDGET),
            },
        )
        .unwrap();

        assert_eq!(
            with_none, with_explicit_default,
            "omitting budget must be identical to explicitly passing DEFAULT_BUDGET"
        );
    }

    /// Content/regex results carry no per-facet totals, so on the faceted
    /// path (>5 matches) the facet headings cannot disclose the display cap.
    /// 15 hits must count 15 in the header, say 10 are shown, and list all
    /// 15 — not a bare "10" that reads as the whole truth.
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

        let out = search_content_expanded(
            "needle_alpha",
            Walk::new(tmp.path(), WalkConfig::default()),
            &OutlineCache::new(),
            Options {
                expand: 0,
                context: None,
                full: false,
                budget: None,
            },
        )
        .unwrap();

        assert!(
            out.contains("— 15 matches: all listed, 10 shown"),
            "header must disclose the display cap: {out}"
        );
        assert!(
            out.contains("\n## Locations\na.rs:1-5\nb.rs:1-5\nc.rs:1-5\n"),
            "every match is listed: {out}"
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

        let out = search_content_expanded(
            "needle_qq",
            Walk::new(tmp.path(), WalkConfig::default()),
            &OutlineCache::new(),
            Options {
                expand: 2,
                context: None,
                full: false,
                budget: None,
            },
        )
        .unwrap();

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
    /// own cap (including the multi-symbol one), and no line counts hidden
    /// matches as if they were left out — the location list holds them.
    #[test]
    fn capped_symbol_results_disclose_in_the_header_and_never_globally() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("def.rs"), "pub fn alpha_target() {}\n").unwrap();
        for i in 0..14 {
            std::fs::write(
                tmp.path().join(format!("c{i:02}.rs")),
                format!("fn caller{i}() {{\n    alpha_target();\n}}\n"),
            )
            .unwrap();
        }

        let cache = OutlineCache::new();
        let bloom = tilth_core::index::bloom::BloomFilterCache::new();
        let single = search_symbol_expanded(
            "alpha_target",
            Walk::new(tmp.path(), WalkConfig::default()),
            &cache,
            &bloom,
            Options {
                expand: 0,
                context: None,
                full: false,
                budget: None,
            },
        )
        .unwrap();

        assert!(
            single.contains("— 15 matches (1 definition, 14 usages): all listed, 10 shown"),
            "capped symbol header must disclose the cap: {single}"
        );
        assert!(
            single.contains("## Usages — other (9/14)"),
            "the truncated facet counts what it shows: {single}"
        );
        assert!(
            !single.contains("... and"),
            "no line counts listed matches as left out: {single}"
        );

        let multi = search_multi_symbol_expanded(
            &["alpha_target"],
            Walk::new(tmp.path(), WalkConfig::default()),
            &cache,
            &bloom,
            Options {
                expand: 0,
                context: None,
                full: false,
                budget: None,
            },
        )
        .unwrap();
        assert!(
            multi.contains("— 15 matches (1 definition, 14 usages): all listed, 10 shown"),
            "each multi-symbol section header must disclose its own cap: {multi}"
        );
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
        let cache = OutlineCache::new();
        for out in [
            search_symbol(
                "bom_func",
                Walk::new(tmp.path(), WalkConfig::default()),
                &cache,
                false,
            )
            .unwrap(),
            search_content(
                "bom_func",
                Walk::new(tmp.path(), WalkConfig::default()),
                &cache,
                false,
            )
            .unwrap(),
            search_regex(
                "bom_f.nc",
                Walk::new(tmp.path(), WalkConfig::default()),
                &cache,
                false,
            )
            .unwrap(),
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
        let out = search_content_expanded(
            "needle_target",
            Walk::new(tmp.path(), WalkConfig::default()),
            &OutlineCache::new(),
            Options {
                expand: 2,
                context: None,
                full: false,
                budget: None,
            },
        )
        .unwrap();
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
        let cache = OutlineCache::new();
        let symbol = search_symbol(
            "needle_target_fn",
            Walk::new(tmp.path(), WalkConfig::default()),
            &cache,
            false,
        )
        .unwrap();
        let note =
            "\n> 1 file over 500 KB contains `needle_target_fn` and was not searched: big.rs";
        assert!(
            symbol.contains(note),
            "the skipped file must be named: {symbol}"
        );
        assert!(!symbol.contains("other_big.rs"), "{symbol}");
        for out in [
            search_content(
                "needle_target_fn",
                Walk::new(tmp.path(), WalkConfig::default()),
                &cache,
                false,
            )
            .unwrap(),
            search_regex(
                "needle_t.rget_fn",
                Walk::new(tmp.path(), WalkConfig::default()),
                &cache,
                false,
            )
            .unwrap(),
        ] {
            assert!(out.contains("pub fn needle_target_fn() {}"), "{out}");
            assert!(!out.contains("not searched"), "{out}");
        }
        let quiet = search_symbol(
            "unrelated",
            Walk::new(tmp.path(), WalkConfig::default()),
            &cache,
            false,
        )
        .unwrap();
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
        let cache = OutlineCache::new();
        for out in [
            search_symbol(
                "needle_target_fn",
                Walk::new(tmp.path(), WalkConfig::default()),
                &cache,
                false,
            )
            .unwrap(),
            search_content(
                "needle_target_fn",
                Walk::new(tmp.path(), WalkConfig::default()),
                &cache,
                false,
            )
            .unwrap(),
        ] {
            assert!(!out.contains("not searched"), "{out}");
        }
    }

    /// A minified bundle is one line. The check held a line of at most
    /// 1 MiB, so a 2 MB one-line file that holds the query near its start
    /// errored, the error was dropped, and the file was no longer named.
    /// Text and regex search skip a minified file at any size, so they
    /// neither match in it nor name it.
    #[test]
    fn a_big_one_line_file_is_named_when_it_holds_the_query() {
        let tmp = tempfile::tempdir().unwrap();
        let mut bytes = b"var a=1;function needle_target_fn(){return a};".to_vec();
        bytes.resize(2_000_000, b'a');
        std::fs::write(tmp.path().join("bundle.js"), bytes).unwrap();
        let cache = OutlineCache::new();
        let symbol = search_symbol(
            "needle_target_fn",
            Walk::new(tmp.path(), WalkConfig::default()),
            &cache,
            false,
        )
        .unwrap();
        assert!(symbol.contains("not searched: bundle.js"), "{symbol}");
        for (pattern, is_regex) in [("needle_target_fn", false), ("needle_t.rget_fn", true)] {
            let walk = Walk::new(tmp.path(), WalkConfig::default());
            let result = content::search(pattern, walk, is_regex, None, false).unwrap();
            assert!(result.matches.is_empty(), "{pattern}");
            assert_eq!(result.skipped_large, Vec::<PathBuf>::new(), "{pattern}");
        }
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
        let cache = OutlineCache::new();
        let symbol = search_symbol(
            "needle_target_fn",
            Walk::new(tmp.path(), WalkConfig::default()),
            &cache,
            false,
        )
        .unwrap();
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
        let bloom = tilth_core::index::bloom::BloomFilterCache::new();

        let callers = callers::search_callers_expanded(
            "big_callee",
            Walk::new(tmp.path(), WalkConfig::default()),
            &bloom,
            Options::default(),
        )
        .unwrap();
        let multi = callers::search_callers_multi_expanded(
            &["big_callee", "small_caller"],
            Walk::new(tmp.path(), WalkConfig::default()),
            &bloom,
            Options::default(),
        )
        .unwrap();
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

    /// The outline cache is shared by read, search and map, keyed by path
    /// and mtime. Search's outline context read a `.h` by its path alone,
    /// as C, so the outline cached for a C++ header depended on which tool
    /// reached it first.
    #[test]
    fn search_outline_context_reads_a_cpp_header_as_cpp() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("shape.h");
        std::fs::write(
            &path,
            "#pragma once\nclass Shape {\n public:\n  int area() const { return 0; }\n  int sides() { return 4; }\n};\n",
        )
        .unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        let file_type = tilth_core::lang::detect_file_type_with_content(&path, &content);
        assert_eq!(file_type, FileType::Code(tilth_core::types::Lang::Cpp));
        let expected = read::outline::generate(&path, file_type, &content, false);
        let cache = OutlineCache::new();
        assert_eq!(
            get_outline_str(&path, &cache).as_deref(),
            Some(expected.as_str())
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
        let cache = OutlineCache::new();

        let out = search_symbol(
            "B::run",
            Walk::new(tmp.path(), WalkConfig::default()),
            &cache,
            false,
        )
        .unwrap();
        assert!(out.contains("not searched: big.rs"), "{out}");
        assert!(out.contains("contains `run` and was"), "{out}");
        assert!(out.contains("No `run` is defined in `B`"), "{out}");

        let out = search_symbol(
            "res.send",
            Walk::new(tmp.path(), WalkConfig::default()),
            &cache,
            false,
        )
        .unwrap();
        assert!(out.contains("response.js:3"), "{out}");
        assert!(!out.contains("is defined in"), "{out}");

        // A multi-target walk looks for each target's bare name, once.
        let bloom = tilth_core::index::bloom::BloomFilterCache::new();
        let out = callers::search_callers_multi_expanded(
            &["A.run", "start", "B::run"],
            Walk::new(tmp.path(), WalkConfig::default()),
            &bloom,
            Options::default(),
        )
        .unwrap();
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
        let cache = OutlineCache::new();
        let bloom = tilth_core::index::bloom::BloomFilterCache::new();
        let note = |query: &str, name: &str| {
            format!(
                "> Usages match the text `{query}`, not calls through a receiver; callers \
                 finds those by the name `{name}`."
            )
        };
        let second_line = |out: &str| out.lines().nth(1).unwrap_or_default().to_string();

        for (query, name) in [("Engine::run", "run"), ("Cache.get", "get")] {
            let cli = search_symbol(query, walk, &cache, false).unwrap();
            assert!(cli.contains("(1 definition, 0 usages)"), "{cli}");
            assert_eq!(second_line(&cli), note(query, name), "{cli}");

            let mcp = search_symbol_expanded(
                query,
                walk,
                &cache,
                &bloom,
                Options {
                    expand: 0,
                    context: None,
                    full: false,
                    budget: None,
                },
            )
            .unwrap();
            assert_eq!(second_line(&mcp), note(query, name), "{mcp}");
        }

        let multi = search_multi_symbol_expanded(
            &["Engine::run", "Cache.get"],
            walk,
            &cache,
            &bloom,
            Options {
                expand: 0,
                context: None,
                full: false,
                budget: None,
            },
        )
        .unwrap();
        for (section, (query, name)) in multi
            .split("\n\n---\n")
            .zip([("Engine::run", "run"), ("Cache.get", "get")])
        {
            assert_eq!(second_line(section), note(query, name), "{multi}");
        }

        // What counts its own claim carries no such line: a bare query, a
        // content search, and a header with no definition, which states no
        // usage count.
        let no_owner = search_symbol("Gamma::run", walk, &cache, false).unwrap();
        assert!(no_owner.contains("0 matches"), "{no_owner}");
        assert_eq!(second_line(&no_owner), "", "{no_owner}");
        let bare = search_symbol("run", walk, &cache, false).unwrap();
        assert_eq!(second_line(&bare), "", "{bare}");
        let content = search_content("Engine::run", walk, &cache, false).unwrap();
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
        let bloom = tilth_core::index::bloom::BloomFilterCache::new();
        search_symbol_expanded(
            "target",
            Walk::new(tmp.path(), WalkConfig::default()),
            &OutlineCache::new(),
            &bloom,
            Options {
                expand: 1,
                context: None,
                full: false,
                budget: None,
            },
        )
        .unwrap()
    }

    /// The `-- calls --` footer stopped at eight callees and said nothing
    /// of the rest (#330).
    #[test]
    fn the_calls_footer_counts_the_callees_it_leaves_out() {
        let out = expand_target(CALLS_SHOWN + 1, 0);
        let calls = footer_block(&out, "-- calls --");
        assert_eq!(calls.lines().count(), 1 + CALLS_SHOWN + 1, "{calls}");
        assert!(calls.ends_with("\n  ... and 1 more"), "{calls}");

        let out = expand_target(CALLS_SHOWN, 0);
        let calls = footer_block(&out, "-- calls --");
        assert_eq!(calls.lines().count(), 1 + CALLS_SHOWN, "{calls}");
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
        let bloom = tilth_core::index::bloom::BloomFilterCache::new();
        search_symbol_expanded(
            "target",
            Walk::new(tmp.path(), WalkConfig::default()),
            &OutlineCache::new(),
            &bloom,
            Options {
                expand: 1,
                context: None,
                full: false,
                budget: None,
            },
        )
        .unwrap()
    }

    /// The second-hop `->` lines share one budget, and a callee it cut
    /// lost its calls without a word (#343).
    #[test]
    fn the_calls_footer_counts_the_second_hop_calls_it_leaves_out() {
        let out = expand_hubs(&[CHILDREN_SHOWN + 1]);
        let calls = footer_block(&out, "-- calls --");
        assert_eq!(calls.lines().count(), 2 + CHILDREN_SHOWN + 1, "{calls}");
        assert!(calls.ends_with("\n    ... and 1 more"), "{calls}");

        let out = expand_hubs(&[CHILDREN_SHOWN]);
        let calls = footer_block(&out, "-- calls --");
        assert_eq!(calls.lines().count(), 2 + CHILDREN_SHOWN, "{calls}");
        assert!(!calls.contains("more"), "{calls}");

        // The budget runs out at the first hub, and the second still counts
        // the calls it no longer shows.
        let out = expand_hubs(&[CHILDREN_SHOWN, 2]);
        let calls = footer_block(&out, "-- calls --");
        assert!(
            calls.ends_with("\n  hub1  lib.rs:33-36  fn hub1()\n    ... and 2 more"),
            "{calls}"
        );
    }

    /// A callee the footer hides spent the second-hop budget, so the
    /// callees it shows had none left (#343). Here `target` calls a local
    /// `hub` with a full budget's worth of calls and `CALLS_SHOWN` imported
    /// functions, which the footer lists first and so leaves `hub` out.
    #[test]
    fn the_second_hop_budget_goes_to_the_callees_the_footer_shows() {
        let tmp = tempfile::tempdir().unwrap();
        let mut b = String::new();
        for i in 0..CALLS_SHOWN {
            let _ = writeln!(b, "def f{i}():\n    g{i}()\n\ndef g{i}():\n    pass\n");
        }
        std::fs::write(tmp.path().join("b.py"), b).unwrap();
        let imported: Vec<String> = (0..CALLS_SHOWN).map(|i| format!("f{i}")).collect();
        let mut a = format!("from b import {}\n\ndef hub():\n", imported.join(", "));
        for l in 0..CHILDREN_SHOWN {
            let _ = writeln!(a, "    leaf{l}()");
        }
        for l in 0..CHILDREN_SHOWN {
            let _ = writeln!(a, "\ndef leaf{l}():\n    pass");
        }
        a.push_str("\ndef target():\n    hub()\n");
        for f in &imported {
            let _ = writeln!(a, "    {f}()");
        }
        std::fs::write(tmp.path().join("a.py"), a).unwrap();
        let bloom = tilth_core::index::bloom::BloomFilterCache::new();
        let out = search_symbol_expanded(
            "target",
            Walk::new(tmp.path(), WalkConfig::default()),
            &OutlineCache::new(),
            &bloom,
            Options {
                expand: 1,
                context: None,
                full: false,
                budget: None,
            },
        )
        .unwrap();
        let calls = footer_block(&out, "-- calls --");
        for i in 0..CALLS_SHOWN {
            assert!(calls.contains(&format!("\n    -> g{i}  b.py:")), "{calls}");
        }
        assert!(calls.ends_with("\n  ... and 1 more"), "{calls}");
    }

    /// The `-- siblings --` footer stopped at six and said nothing of the
    /// rest (#330).
    #[test]
    fn the_siblings_footer_counts_the_siblings_it_leaves_out() {
        let out = expand_target(0, SIBLINGS_SHOWN + 1);
        let siblings = footer_block(&out, "-- siblings --");
        assert_eq!(
            siblings.lines().count(),
            1 + SIBLINGS_SHOWN + 1,
            "{siblings}"
        );
        assert!(siblings.ends_with("\n  ... and 1 more"), "{siblings}");

        let out = expand_target(0, SIBLINGS_SHOWN);
        let siblings = footer_block(&out, "-- siblings --");
        assert_eq!(siblings.lines().count(), 1 + SIBLINGS_SHOWN, "{siblings}");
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
        let cache = OutlineCache::new();
        for (query, glob, config, want) in cases {
            let walk = Walk {
                scope: root,
                file: None,
                glob,
                config,
            };
            let out = search_symbol(query, walk, &cache, false).unwrap();
            let shown = out
                .lines()
                .find_map(|line| line.strip_prefix("## File overview: "))
                .and_then(|rest| rest.split(" (").next());
            assert_eq!(shown, want, "{query:?} with {walk:?}: {out}");
        }
    }

    /// Every `file.rs:lines` an answer names, ranges expanded: the places a
    /// reader can go to without another call.
    pub(crate) fn named_locations(out: &str) -> std::collections::BTreeSet<(String, u32)> {
        let mut named = std::collections::BTreeSet::new();
        for token in out.split(|c: char| c.is_whitespace() || c == '[' || c == ']') {
            let Some((path, lines)) = token.split_once(".rs:") else {
                continue;
            };
            let path = format!(
                "{}.rs",
                path.trim_start_matches(|c: char| !c.is_alphanumeric())
            );
            let lines: String = lines
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == ',' || *c == '-')
                .collect();
            for part in lines.split(',').filter(|p| !p.is_empty()) {
                let (from, to) = part.split_once('-').unwrap_or((part, part));
                if let (Ok(from), Ok(to)) = (from.parse::<u32>(), to.parse::<u32>()) {
                    named.extend((from..=to).map(|line| (path.clone(), line)));
                }
            }
        }
        named
    }

    /// 25 matches of `needle_k`: its one-line definition in `def.rs`, and
    /// six calls in each of `u0.rs` to `u3.rs`. Returns every location.
    fn twenty_five_matches(dir: &Path) -> std::collections::BTreeSet<(String, u32)> {
        std::fs::write(dir.join("def.rs"), "pub fn needle_k() {}\n").unwrap();
        let mut want = std::collections::BTreeSet::from([("def.rs".to_string(), 1)]);
        for file in 0..4 {
            let mut body = String::new();
            for i in 0..6 {
                let _ = write!(body, "fn user_{file}_{i}() {{\n    needle_k();\n}}\n\n");
                want.insert((format!("u{file}.rs"), 4 * i + 2));
            }
            std::fs::write(dir.join(format!("u{file}.rs")), body).unwrap();
        }
        want
    }

    fn missing(want: &std::collections::BTreeSet<(String, u32)>, out: &str) -> Vec<(String, u32)> {
        want.difference(&named_locations(out)).cloned().collect()
    }

    /// A search that finds 25 matches answered "10 of 25" and named ten;
    /// agents left for grep to find the rest (#311). Every search kind, for
    /// one name or several, names all 25.
    #[test]
    fn a_search_with_25_matches_lists_25_locations() {
        let tmp = tempfile::tempdir().unwrap();
        let want = twenty_five_matches(tmp.path());
        let walk = Walk::new(tmp.path(), WalkConfig::default());
        let cache = OutlineCache::new();
        let bloom = tilth_core::index::bloom::BloomFilterCache::new();
        let options = Options {
            expand: 2,
            ..Options::default()
        };

        let symbol = search_symbol_expanded("needle_k", walk, &cache, &bloom, options).unwrap();
        assert_eq!(missing(&want, &symbol), [], "symbol: {symbol}");
        let multi =
            search_multi_symbol_expanded(&["needle_k", "user_0_0"], walk, &cache, &bloom, options)
                .unwrap();
        assert_eq!(missing(&want, &multi), [], "several names: {multi}");
        let content = search_content_expanded("needle_k", walk, &cache, options).unwrap();
        assert_eq!(missing(&want, &content), [], "content: {content}");
        let regex = search_regex_expanded("needle_[k]", walk, &cache, options).unwrap();
        assert_eq!(missing(&want, &regex), [], "regex: {regex}");
        let cli = search_symbol("needle_k", walk, &cache, false).unwrap();
        assert_eq!(missing(&want, &cli), [], "CLI: {cli}");
    }

    /// Under a budget too small for the bodies, the bodies go and every
    /// location stays, as the MCP tool cuts the answer.
    #[test]
    fn a_budget_too_small_for_the_bodies_keeps_every_location() {
        const BUDGET: u64 = 200;
        let tmp = tempfile::tempdir().unwrap();
        let want = twenty_five_matches(tmp.path());
        let walk = Walk::new(tmp.path(), WalkConfig::default());
        let cache = OutlineCache::new();
        let bloom = tilth_core::index::bloom::BloomFilterCache::new();
        let options = Options {
            expand: 2,
            budget: Some(BUDGET),
            ..Options::default()
        };
        let roomy =
            search_symbol_expanded("needle_k", walk, &cache, &bloom, Options::default()).unwrap();
        assert!(
            !crate::budget::fits(&roomy, BUDGET),
            "the bodies overrun it"
        );

        let out = crate::budget::apply(
            &search_symbol_expanded("needle_k", walk, &cache, &bloom, options).unwrap(),
            BUDGET,
        );
        assert_eq!(missing(&want, &out), [], "{out}");

        // Several names share the budget, so the later answer's list stays
        // too: `needle_k` comes second here, after a name whose definition
        // and callers are enough to fill the whole budget alone.
        let mut heavy = String::from("pub fn heavy_k() {\n");
        for i in 0..300 {
            let _ = writeln!(heavy, "    let v{i} = {i};");
        }
        heavy.push_str("}\n\nfn heavy_user() {\n    heavy_k();\n");
        for i in 0..300 {
            let _ = writeln!(heavy, "    let w{i} = {i};");
        }
        heavy.push_str("}\n");
        for i in 0..40 {
            let _ = writeln!(
                heavy,
                "fn heavy_user_{i}() {{ let padding_to_fill_the_budget = {i}; heavy_k(); }}"
            );
        }
        std::fs::write(tmp.path().join("heavy.rs"), heavy).unwrap();
        let several = Options {
            budget: Some(2 * BUDGET),
            ..options
        };
        let multi = crate::budget::apply(
            &search_multi_symbol_expanded(&["heavy_k", "needle_k"], walk, &cache, &bloom, several)
                .unwrap(),
            2 * BUDGET,
        );
        assert_eq!(missing(&want, &multi), [], "{multi}");

        let callers = crate::budget::apply(
            &callers::search_callers_multi_expanded(
                &["heavy_k", "needle_k"],
                walk,
                &bloom,
                several,
            )
            .unwrap(),
            2 * BUDGET,
        );
        let calls: std::collections::BTreeSet<_> = want
            .iter()
            .filter(|(file, _)| file != "def.rs")
            .cloned()
            .collect();
        assert_eq!(missing(&calls, &callers), [], "{callers}");
    }

    /// The `## Locations` section of an answer, up to the blank line that
    /// ends it.
    fn location_list(out: &str) -> &str {
        let start = out.find("\n\n## Locations\n").expect("a location list");
        let end = out[start + 2..]
            .find("\n\n")
            .map_or(out.len(), |end| start + 2 + end);
        &out[start..end]
    }

    fn content_search(dir: &Path, query: &str) -> String {
        search_content_expanded(
            query,
            Walk::new(dir, WalkConfig::default()),
            &OutlineCache::new(),
            Options::default(),
        )
        .unwrap()
    }

    /// A thousand line numbers are no answer, and every broad search paid
    /// for them. Past the allowance the list counts each file's matches,
    /// most first, and the header says so.
    #[test]
    fn a_list_past_the_allowance_counts_matches_by_file() {
        let tmp = tempfile::tempdir().unwrap();
        for (i, matches) in [600, 400, 600, 500].into_iter().enumerate() {
            let body = "needle_c\n\n".repeat(matches);
            std::fs::write(tmp.path().join(format!("f{i}.rs")), body).unwrap();
        }
        let out = content_search(tmp.path(), "needle_c");

        assert!(
            out.contains("— 2100 matches: all counted by file, 10 shown"),
            "{out}"
        );
        let list = location_list(&out);
        assert_eq!(
            list,
            "\n\n## Locations\nf0.rs (600)\nf2.rs (600)\nf3.rs (500)\nf1.rs (400)"
        );
    }

    /// When even one row per file passes the allowance, the list names the
    /// files with the most matches that fit and counts the rest.
    #[test]
    fn a_file_list_past_the_allowance_lists_the_files_that_fit_and_counts_the_rest() {
        let tmp = tempfile::tempdir().unwrap();
        let files = 2_000;
        for i in 0..files {
            let body = "needle_c\n\n".repeat(1 + i % 3);
            std::fs::write(tmp.path().join(format!("f{i:04}.rs")), body).unwrap();
        }
        let out = content_search(tmp.path(), "needle_c");
        let list = location_list(&out);
        assert!(
            crate::budget::fits(list, locations::ALLOWANCE),
            "the list costs more than its allowance: {list}"
        );

        let rows: Vec<&str> = list.lines().skip(3).filter(|l| l.ends_with(')')).collect();
        assert!(!rows.is_empty(), "{list}");
        assert!(
            rows.iter().all(|row| row.ends_with(" (3)")),
            "most matches first: {list}"
        );
        let listed = rows.len();
        let all = (0..files).map(|i| 1 + i % 3).sum::<usize>();
        assert!(
            out.contains(&format!(
                "— {all} matches: {listed} of {files} files counted, 10 shown"
            )),
            "{out}"
        );
        assert!(
            list.ends_with(&format!(
                "... {} more files ({} locations) not listed. Narrow with scope or glob.",
                files - listed,
                all - 3 * listed,
            )),
            "{list}"
        );
    }

    /// Two searches whose first shown match is large, each with hundreds of
    /// matches to list. `Widget`: `widget.go`, named after the query, whose
    /// overview passes 4,000 tokens. `Depends`: a Python class whose body
    /// alone fills a small budget.
    fn large_first_matches(dir: &Path) {
        let mut widget = String::from("package widget\n\ntype Widget struct {\n\tid int\n}\n");
        for i in 0..400 {
            let _ = write!(
                widget,
                "\n// Method{i} returns the widget's value number {i}, for its callers.\n\
                 func (w *Widget) Method{i}() int {{\n\treturn w.id + {i}\n}}\n"
            );
        }
        std::fs::write(dir.join("widget.go"), widget).unwrap();
        let mut depends = String::from("class Depends:\n");
        for i in 0..40 {
            let _ = writeln!(depends, "    field_{i}: int = {i}");
        }
        std::fs::write(dir.join("params.py"), depends).unwrap();
        for f in 0..250 {
            let mut go = String::from("package widget\n\n");
            let mut py = String::from("from params import Depends\n\n");
            for i in 0..3 {
                let _ = writeln!(go, "func use{f}x{i}(w *Widget) int {{ return 0 }}");
                let _ = writeln!(py, "def route_{f}_{i}(d=Depends()): pass");
            }
            std::fs::write(dir.join(format!("use{f:03}.go")), go).unwrap();
            std::fs::write(dir.join(format!("route{f:03}.py")), py).unwrap();
        }
    }

    /// The location list once sat right under the header, so a budget's
    /// cut, which keeps whole sections, fell after it whenever the first
    /// shown match was larger than what was left: the answer showed no
    /// match, neither the overview of `widget.go` nor `class Depends`.
    /// That first match keeps what the answer held without a list, and
    /// the list takes the room after it.
    #[test]
    fn a_budget_keeps_the_first_shown_match() {
        let tmp = tempfile::tempdir().unwrap();
        large_first_matches(tmp.path());
        let walk = Walk::new(tmp.path(), WalkConfig::default());
        let (cache, bloom) = (
            OutlineCache::new(),
            tilth_core::index::bloom::BloomFilterCache::new(),
        );
        let cases: [(&str, &str, &[u64]); 2] = [
            (
                "Widget",
                "\n\n## File overview: widget.go",
                &[300, 500, 800, 1000, 1500, 2000, 4000],
            ),
            (
                "Depends",
                "params.py:1-41 [definition]",
                &[300, 500, 800, 1000],
            ),
        ];
        for (query, first, budgets) in cases {
            for &budget in budgets {
                let options = Options {
                    expand: 2,
                    budget: Some(budget),
                    ..Options::default()
                };
                let out = crate::budget::apply(
                    &search_symbol_expanded(query, walk, &cache, &bloom, options).unwrap(),
                    budget,
                );
                assert!(out.contains(first), "{query} at {budget}: {out}");
                // The answer spends the budget it was given.
                assert!(
                    estimate_tokens(out.len() as u64) * 10 >= budget * 9,
                    "{query} at {budget} answers in {} tokens: {out}",
                    estimate_tokens(out.len() as u64)
                );
            }
        }
    }

    /// The header counted the matches chosen to show before the budget cut
    /// any of them: "10 shown" over an answer that showed three.
    #[test]
    fn the_header_counts_the_matches_the_budget_kept() {
        let tmp = tempfile::tempdir().unwrap();
        twenty_five_matches(tmp.path());
        let walk = Walk::new(tmp.path(), WalkConfig::default());
        let options = Options {
            expand: 2,
            budget: Some(250),
            ..Options::default()
        };
        let answer = search_content_expanded("needle_k", walk, &OutlineCache::new(), options);
        let out = crate::budget::apply(&answer.unwrap(), 250);
        assert!(crate::budget::fits(&out, 250), "{out}");
        let shown = out
            .lines()
            .filter(|line| line.starts_with("### ") && line.contains(".rs:"))
            .count();
        assert!(shown < 10, "the budget cuts some: {out}");
        assert!(out.contains(&format!(", {shown} shown\n")), "{out}");
    }

    /// A list sized without the budget fitted the allowance alone, and the
    /// cut then left "all listed" over a list it had cut short.
    #[test]
    fn a_list_takes_the_form_the_budget_leaves_room_for() {
        let tmp = tempfile::tempdir().unwrap();
        let mut want = std::collections::BTreeSet::new();
        for f in 0..15 {
            let body: String = (1..=10)
                .map(|i| {
                    want.insert((format!("f{f:02}.rs"), 2 * i));
                    "\nneedle_b();\n"
                })
                .collect();
            std::fs::write(tmp.path().join(format!("f{f:02}.rs")), body).unwrap();
        }
        let walk = Walk::new(tmp.path(), WalkConfig::default());
        let search = |budget| {
            let options = Options {
                budget: Some(budget),
                ..Options::default()
            };
            crate::budget::apply(
                &search_content_expanded("needle_b", walk, &OutlineCache::new(), options).unwrap(),
                budget,
            )
        };
        assert!(search(24_000).contains(": all listed, 10 shown"));

        let out = search(200);
        assert!(crate::budget::fits(&out, 200), "{out}");
        assert!(out.contains("— 150 matches: all counted by file"), "{out}");
        let list = location_list(&out);
        assert_eq!(
            list.lines().filter(|row| row.ends_with(" (10)")).count(),
            15,
            "{list}"
        );
    }
}

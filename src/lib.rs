#![forbid(unsafe_code)]

pub(crate) mod budget;
pub(crate) mod classify;
pub mod config;
pub mod diag;
pub mod diff;
pub(crate) mod edit;
pub(crate) mod edit_parse_check;
pub(crate) mod format;
pub(crate) mod git;
pub mod install;
pub mod map;
pub mod mcp;
pub mod overview;
pub(crate) mod read;
pub(crate) mod search;
pub(crate) mod timeout;
pub(crate) mod types;
pub(crate) mod util;

/// Re-exports for the fuzz harness. Not stable; do not depend on this.
/// Items here are only `pub` so `fuzz/fuzz_targets/*.rs` can reach them
/// without us widening the rest of the crate's pub(crate) surface.
#[doc(hidden)]
pub mod __fuzz {
    use std::collections::HashSet;
    use std::path::Path;

    pub use crate::read::outline::code::outline;
    pub use tilth_core::types::Lang;

    /// Wrapper: `strip_noise` is `pub(crate)`, so we re-export via a function
    /// rather than `pub use` (which Rust forbids for less-visible items).
    #[must_use]
    pub fn strip_noise(content: &str, path: &Path, def_range: Option<(u32, u32)>) -> HashSet<u32> {
        crate::search::strip::strip_noise(content, path, def_range)
    }

    /// Wrapper: same pattern for `parse_unified_diff`.
    /// Returns unit because the fuzz target doesn't introspect the result.
    pub fn parse_unified_diff(raw: &str) {
        let _ = crate::diff::parse::parse_unified_diff(raw);
    }
}

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use classify::classify;
use config::Config;
use search::Names;
use tilth_core::cache::OutlineCache;
use tilth_core::search::walk::{base_walk_builder, Walk, WalkConfig};
use tilth_core::shown;
use tilth_core::TilthError;
use types::QueryType;

pub use search::Options as SearchOptions;

/// Matches a callers or several-name search shows the source of when the
/// CLI is given no `--expand`.
const LIST_EXPAND: usize = 2;

/// What a resolved `scope` names: a directory, or one file. One rule for
/// the MCP tools and the CLI.
///
/// Scope only ever narrows. A file there used to be refused, so an agent
/// that named the one file it meant paid a failed call first (#515), and
/// before that it widened the search to the whole root (#195).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    /// Every file under the directory.
    Dir(PathBuf),
    /// That one file.
    File(PathBuf),
}

impl Scope {
    /// What `path` names on disk, or `None` when it is neither a directory
    /// nor a file: callers decide how to treat a scope that does not exist.
    #[must_use]
    pub fn at(path: &Path) -> Option<Self> {
        if path.is_dir() {
            Some(Self::Dir(path.to_path_buf()))
        } else if path.is_file() {
            Some(Self::File(path.to_path_buf()))
        } else {
            None
        }
    }

    /// The directory answers show paths relative to: the scope itself, or
    /// the file's directory.
    #[must_use]
    pub fn dir(&self) -> &Path {
        match self {
            Self::Dir(dir) => dir,
            // A file always has a parent; only `/` has none.
            Self::File(file) => file.parent().unwrap_or(file),
        }
    }

    /// The walk this scope covers, narrowed by `glob`.
    ///
    /// A glob filters the files under a directory. Under one file it could
    /// only repeat the file or hide it and answer "0 matches", which reads
    /// as a real result, so a non-empty glob with a file is refused.
    pub fn walk<'a>(
        &'a self,
        glob: Option<&'a str>,
        config: WalkConfig,
    ) -> Result<Walk<'a>, String> {
        let walk = Walk {
            glob,
            ..Walk::new(self.dir(), config)
        };
        match self {
            Self::Dir(_) => Ok(walk),
            Self::File(file) if glob.is_some_and(|g| !g.is_empty()) => Err(format!(
                "scope \"{}\" is one file, and glob filters the files under a directory scope: \
                 drop glob, or set scope to the file's directory (\"{}\").",
                shown::path(file),
                shown::path(self.dir())
            )),
            Self::File(file) => Ok(Walk {
                file: Some(file),
                ..walk
            }),
        }
    }

    /// The directory this scope names, for a caller that takes only a
    /// directory; a file is refused. `raw` is the scope as the caller wrote
    /// it, so the suggested directory stays in the caller's frame (a
    /// relative scope keeps resolving under the same `root`). `role` says
    /// what the directory is for in that caller.
    pub fn into_dir(self, raw: &Path, role: &str) -> Result<PathBuf, String> {
        match self {
            Self::Dir(dir) => Ok(dir),
            Self::File(_) => {
                let dir = match raw.parent() {
                    Some(p) if !p.as_os_str().is_empty() => shown::path(p).to_string(),
                    _ => ".".to_string(),
                };
                Err(format!(
                    "scope \"{}\" is a file: {role}. Set scope to its directory (\"{dir}\") instead.",
                    shown::path(raw)
                ))
            }
        }
    }
}

/// A hint for a `scope` that is not an existing directory, usually a typo.
/// One rule for the CLI, which refuses the scope, and the MCP tools, which
/// warn and fall back to `root`.
///
/// `raw` is the scope as the caller wrote it and `resolved` the path that
/// was checked. The hint names up to three existing directories whose
/// name is close to the scope's last component,
/// found under the nearest existing parent and up to three levels below it,
/// so `src/serach` suggests `src/search` and `read` suggests `src/read`.
/// Candidates come from the walk every search runs, with `walk`'s gitignore
/// setting, so the hint never names a directory a search would skip.
/// With nothing close, it names that nearest existing parent. Suggested
/// paths stay in the caller's frame: a relative scope gets relative paths.
/// The scan runs only when that parent lies inside `project` (the CLI's
/// working directory, or the MCP call's root) or inside a checkout, and
/// neither is the filesystem root or the home directory; anywhere else, the
/// hint names the parent alone.
#[must_use]
pub fn missing_scope_hint(raw: &Path, resolved: &Path, project: &Path, walk: WalkConfig) -> String {
    scope_hint(raw, resolved, project, home::home_dir().as_deref(), walk)
}

/// [`missing_scope_hint`] with the home directory given.
fn scope_hint(
    raw: &Path,
    resolved: &Path,
    project: &Path,
    home: Option<&Path>,
    walk: WalkConfig,
) -> String {
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: an edit distance needs text; the path prints through `shown::path`"
    )]
    let Some(wanted) = resolved
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
    else {
        return String::new();
    };
    // A relative path's last parent is "", which names the current directory.
    let dir_or_cwd = |p: &Path| -> PathBuf {
        if p.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            p.to_path_buf()
        }
    };
    let mut base = resolved;
    let mut raw_base = raw;
    while !dir_or_cwd(base).is_dir() {
        let (Some(parent), Some(raw_parent)) = (base.parent(), raw_base.parent()) else {
            return String::new();
        };
        base = parent;
        raw_base = raw_parent;
    }
    let base = dir_or_cwd(base);

    // Scan for close names only inside a project: the caller's own, or the
    // checkout the scope points into. Anywhere else the nearest parent can
    // be `/` or a mount point, where listing directories is slow or, on a
    // stale network mount, blocks. A desktop MCP server often runs in `/`
    // or the home directory, which hold every path, so neither counts.
    let home = home.and_then(|h| h.canonicalize().ok());
    let in_project = base.canonicalize().is_ok_and(|base| {
        project.canonicalize().is_ok_and(|project| {
            bounds_a_project(&project, home.as_deref()) && base.starts_with(project)
        }) || in_a_checkout(&base, home.as_deref())
    });
    let close = if in_project {
        close_directories(&base, &wanted, walk)
    } else {
        Vec::new()
    };
    if close.is_empty() {
        return format!(
            "The nearest existing directory is \"{}\".",
            shown::path(&dir_or_cwd(raw_base))
        );
    }
    let named: Vec<String> = close
        .iter()
        .map(|rel| format!("\"{}\"", shown::path(&raw_base.join(rel))))
        .collect();
    format!("Did you mean {}?", named.join(" or "))
}

/// Is `dir` inside a checkout: at or below a directory that holds `.git`
/// or a package manifest, other than the filesystem root and `home`? A
/// desktop host often starts tilth in `/` or the home directory, which hold
/// every path, so neither makes a project. `dir` and `home` are canonical.
pub(crate) fn in_a_checkout(dir: &Path, home: Option<&Path>) -> bool {
    let bounds = |d: &Path| bounds_a_project(d, home);
    dir.ancestors()
        .any(|d| bounds(d) && d.join(".git").exists())
        || tilth_core::lang::package_root(dir).is_some_and(bounds)
}

/// Whether `dir` can bound a project: it is neither the filesystem root
/// nor `home`.
fn bounds_a_project(dir: &Path, home: Option<&Path>) -> bool {
    dir.parent().is_some() && home != Some(dir)
}

/// Directories under `base` (relative to it) whose name is within a small
/// edit distance of `wanted`, one edit per three characters and at least
/// one, closest and shallowest first. The walk is the one every search runs
/// (`SKIP_DIRS`, `.tilthignore`, and the gitignore setting in `walk`). It
/// goes three levels down, one level at a time and in file-name order
/// within each, looks at no more than 10,000 entries, and returns at most
/// three names. A tree too large to scan whole still has its shallow
/// directories seen.
fn close_directories(base: &Path, wanted: &str, walk: WalkConfig) -> Vec<PathBuf> {
    /// Entries looked at, files included, before the scan gives up: the
    /// hint runs on an error path and must stay cheap on a huge tree.
    const MAX_ENTRIES: usize = 10_000;
    close_directories_within(base, wanted, walk, MAX_ENTRIES)
}

/// [`close_directories`], looking at no more than `max_entries` entries.
fn close_directories_within(
    base: &Path,
    wanted: &str,
    walk: WalkConfig,
    max_entries: usize,
) -> Vec<PathBuf> {
    /// Candidates sit one to three levels below `base`.
    const MAX_DEPTH: usize = 3;
    let limit = (wanted.chars().count() / 3).max(1);
    let mut found: Vec<(usize, usize, PathBuf)> = Vec::new();
    // One level at a time, shallowest first, so a scan cut short has still
    // seen every directory nearer `base` than the one it stopped in: the
    // walker goes depth-first, and one deep directory early in name order
    // would otherwise use the whole count. A level's walk passes the
    // levels above it again, which the count pays for too.
    let mut left = max_entries;
    for depth in 1..=MAX_DEPTH {
        let mut seen = 0;
        let level = base_walk_builder(base, walk)
            .max_depth(Some(depth))
            // A fixed order, so a scan cut short always sees the same entries.
            .sort_by_file_name(OsStr::cmp)
            .build()
            .flatten()
            .take(left)
            .inspect(|_| seen += 1)
            .filter(|entry| entry.depth() == depth && entry.file_type().is_some_and(|t| t.is_dir()))
            .filter_map(|entry| {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "by design: an edit distance needs text; the path prints through `shown::path`"
                )]
                let name = entry.file_name().to_string_lossy().to_lowercase();
                // Optimal string alignment counts a swapped pair (`scr` for
                // `src`) as one edit, the most common typo in a path.
                let distance = strsim::osa_distance(wanted, &name);
                let rel = entry.path().strip_prefix(base).ok()?;
                (distance <= limit).then(|| (distance, depth, rel.to_path_buf()))
            });
        found.extend(level);
        left = left.saturating_sub(seen);
        if left == 0 {
            break;
        }
    }
    found.sort();
    found.into_iter().take(3).map(|(_, _, p)| p).collect()
}

/// The single public API. Everything flows through here:
/// classify → match on query type → return formatted string.
pub fn run(
    query: &str,
    walk: Walk<'_>,
    section: Option<&str>,
    budget_tokens: Option<u64>,
    cache: &OutlineCache,
) -> Result<String, TilthError> {
    let options = search::Options {
        budget: budget_tokens,
        ..search::Options::default()
    };
    run_inner(query, walk, section, None, None, options, cache)
}

/// Full variant — forces full file output, bypassing smart views: the CLI
/// without `--expand` or `--full` when its output is piped. A file over
/// `full_size_cap` bytes gets its outline instead.
pub fn run_full(
    query: &str,
    walk: Walk<'_>,
    section: Option<&str>,
    budget_tokens: Option<u64>,
    cache: &OutlineCache,
    full_size_cap: u64,
) -> Result<String, TilthError> {
    let options = search::Options {
        budget: budget_tokens,
        ..search::Options::default()
    };
    run_inner(
        query,
        walk,
        section,
        Some(full_size_cap),
        None,
        options,
        cache,
    )
}

/// Run with an explicit `--expand` (or `--full`'s): inline source for the top
/// `options.expand` matches, none when it is 0.
/// `full_cap` shows a `FilePath` query's whole file, up to that many bytes
/// (driven by `cli.full || !is_tty`). `options.full` is the *parsed* `--full`
/// flag and alone gates the search match-cap bump; piped invocation must not
/// raise the cap (see `piped_invocation_does_not_auto_expand` pin).
/// `options.budget` caps the whole response, a file read's too.
pub fn run_expanded(
    query: &str,
    walk: Walk<'_>,
    section: Option<&str>,
    full_cap: Option<u64>,
    options: search::Options<'_>,
    cache: &OutlineCache,
) -> Result<String, TilthError> {
    run_inner(
        query,
        walk,
        section,
        full_cap,
        Some(options.expand),
        options,
        cache,
    )
}

/// Find all callers of each name `query` lists, one to five. `expand` is
/// `--expand`, `None` without the flag.
pub fn run_callers(
    query: &str,
    walk: Walk<'_>,
    expand: Option<usize>,
    budget_tokens: Option<u64>,
    full: bool,
) -> Result<String, TilthError> {
    let names = Names::parse(query)?;
    let bloom = tilth_core::BloomFilterCache::new();
    let expand = expand.unwrap_or(LIST_EXPAND);
    let output = match names[..] {
        [target] => {
            search::callers::search_callers_expanded(target, walk, &bloom, expand, None, full)
        }
        _ => {
            search::callers::search_callers_multi_expanded(&names, walk, &bloom, expand, None, full)
        }
    }?;
    match budget_tokens {
        Some(b) => Ok(budget::apply(&output, b)),
        None => Ok(output),
    }
}

/// Analyze blast-radius dependencies of a file.
pub fn run_deps(
    path: &Path,
    scope: &Path,
    budget_tokens: Option<u64>,
    full: bool,
    walk: WalkConfig,
) -> Result<String, TilthError> {
    let bloom = tilth_core::BloomFilterCache::new();
    let result = tilth_core::analyze_deps(path, scope, &bloom, walk)?;
    let budget_usize = budget_tokens.map(|b| b as usize);
    Ok(search::deps::format_deps(
        &result,
        scope,
        "",
        budget_usize,
        full,
    ))
}

/// Grok a symbol: return def + doc + callees + callers + siblings + tests in one call.
///
/// `target_spec` accepts a bare symbol name (`parse_unified_diff`), a path:line
/// pair (`src/diff/parse.rs:7`), or a `Type::method` reference.
pub fn run_grok(
    target_spec: &str,
    walk: Walk<'_>,
    full: bool,
    config: &Config,
) -> Result<String, TilthError> {
    let bloom = tilth_core::BloomFilterCache::new();
    let caps = if full {
        search::grok::GrokCaps::full()
    } else {
        search::grok::GrokCaps::default()
    };
    let result = search::grok::grok(target_spec, walk, &bloom, caps, config)?;
    Ok(search::grok::format_grok(&result, walk.scope))
}

/// `expand` is `--expand` as given, `None` without the flag; `options.expand`
/// is its value or 0.
fn run_inner(
    query: &str,
    walk: Walk<'_>,
    section: Option<&str>,
    full_cap: Option<u64>,
    expand: Option<usize>,
    options: search::Options<'_>,
    cache: &OutlineCache,
) -> Result<String, TilthError> {
    let budget_tokens = options.budget;
    let scope = walk.scope;
    let query_type = classify(query, scope);

    let use_expanded =
        options.expand > 0 && !matches!(query_type, QueryType::FilePath(_) | QueryType::Glob(_));

    // A list of two or more symbol names. Text, a regex (/foo,bar/) or a
    // glob (*.{rs,ts}) may hold a comma too, so every part must be a name.
    if !matches!(
        query_type,
        QueryType::Regex(_) | QueryType::Glob(_) | QueryType::FilePath(_)
    ) && Names::split(query).nth(1).is_some()
        && Names::split(query).all(classify::is_symbol_name)
    {
        let names = Names::parse(query)?;
        if let [name] = names[..] {
            return run_inner(name, walk, section, full_cap, expand, options, cache);
        }
        let bloom = tilth_core::BloomFilterCache::new();
        let options = search::Options {
            expand: expand.unwrap_or(LIST_EXPAND),
            ..options
        };
        let output = search::search_multi_symbol_expanded(&names, walk, cache, &bloom, options)?;
        // fit_to_budget (inside search_multi_symbol_expanded) already applied
        // the real budget_tokens with value-based selection; budget::apply's
        // own fast path is a no-op once output is already under budget.
        return match budget_tokens {
            Some(b) => Ok(budget::apply(&output, b)),
            None => Ok(output),
        };
    }

    // FilePath and Glob are read operations, not search — handle before expanded dispatch
    let output = match query_type {
        QueryType::FilePath(path) => {
            let mut out = read::read_file(&path, section, full_cap, cache, false, budget_tokens)?;
            if section.is_none() && full_cap.is_none() && read::would_outline(&path) {
                let related = tilth_core::imports::resolve_related_units(&path, cache);
                out.push_str(&read::related_hint(
                    related.iter().map(|unit| format::rel_unit(unit, scope)),
                ));
            }
            out
        }
        QueryType::Glob(pattern) => search::search_glob(&pattern, walk)?,
        _ if use_expanded => run_query_expanded(&query_type, walk, cache, options)?,
        _ => run_query_basic(&query_type, walk, cache, options)?,
    };

    // A search was fitted to budget_tokens already, so this cut is a no-op
    // for it. For FilePath and Glob it is the only enforcement.
    match budget_tokens {
        Some(b) => Ok(budget::apply(&output, b)),
        None => Ok(output),
    }
}

/// Dispatch search queries in expanded mode (inline source for top N matches).
/// Only called for search query types — FilePath/Glob are handled before this.
fn run_query_expanded(
    query_type: &QueryType,
    walk: Walk<'_>,
    cache: &OutlineCache,
    options: search::Options<'_>,
) -> Result<String, TilthError> {
    let bloom = tilth_core::BloomFilterCache::new();
    match query_type {
        QueryType::Symbol(name) => {
            search::search_symbol_expanded(name, walk, cache, &bloom, options)
        }
        QueryType::Concept(text) if text.contains(' ') => {
            search::search_content_expanded(text, walk, cache, &bloom, options)
        }
        // Single-word Concept and Fallthrough share the same expanded path:
        // both go straight to symbol_expanded, intentionally bypassing the
        // definitions>0 / content fallback cascade in single_query_search.
        // The expanded variant already provides richer results with inline source.
        QueryType::Concept(text) | QueryType::Fallthrough(text) => {
            search::search_symbol_expanded(text, walk, cache, &bloom, options)
        }
        QueryType::Content(text) => {
            search::search_content_expanded(text, walk, cache, &bloom, options)
        }
        QueryType::Regex(pattern) => {
            search::search_regex_expanded(pattern, walk, cache, &bloom, options)
        }
        // FilePath/Glob never reach here (gated by use_expanded)
        QueryType::FilePath(_) | QueryType::Glob(_) => {
            unreachable!("non-search query type in expanded path")
        }
    }
}

/// Dispatch search queries in basic mode (no expansion).
/// Only called for search query types — FilePath/Glob are handled before this.
/// `options.full` raises the match cap and expands nothing, which is exactly
/// what `--full --expand=0` asks for.
fn run_query_basic(
    query_type: &QueryType,
    walk: Walk<'_>,
    cache: &OutlineCache,
    options: search::Options<'_>,
) -> Result<String, TilthError> {
    let search::Options { full, budget, .. } = options;
    match query_type {
        QueryType::Symbol(name) => search::search_symbol(name, walk, cache, full, budget),
        QueryType::Concept(text) if text.contains(' ') => {
            multi_word_concept_search(text, walk, cache, options)
        }
        QueryType::Concept(text) => {
            // Single-word concept: prefer definitions, then content, then any match.
            single_query_search(text, walk, cache, true, options)
        }
        QueryType::Content(text) => search::search_content(text, walk, cache, full, budget),
        QueryType::Regex(pattern) => search::search_regex(pattern, walk, cache, full, budget),
        QueryType::Fallthrough(text) => {
            // Accept any symbol match immediately (no definitions preference).
            single_query_search(text, walk, cache, false, options)
        }
        // FilePath/Glob never reach here
        QueryType::FilePath(_) | QueryType::Glob(_) => {
            unreachable!("non-search query type in basic path")
        }
    }
}

/// Shared cascade for single-word queries: symbol → content → not found.
///
/// When `prefer_definitions` is true (Concept path), only accept symbol results
/// that contain actual definitions; fall back to content otherwise.
/// When false (Fallthrough path), accept any symbol match immediately.
fn single_query_search(
    text: &str,
    walk: Walk<'_>,
    cache: &OutlineCache,
    prefer_definitions: bool,
    options: search::Options<'_>,
) -> Result<String, TilthError> {
    let search::Options { full, budget, .. } = options;
    let sym_result = search::search_symbol_raw(text, walk, full)?;
    let accept_sym = if prefer_definitions {
        sym_result.definitions > 0
    } else {
        sym_result.total_found > 0
    };

    if accept_sym {
        return search::format_raw_result(&sym_result, walk, cache, budget);
    }

    let content_result = search::search_content_raw(text, walk, full)?;
    if content_result.total_found > 0 {
        return search::format_raw_result(&content_result, walk, cache, budget);
    }

    // For concept queries: if symbol had usages but no definitions, show those
    if prefer_definitions && sym_result.total_found > 0 {
        return search::format_raw_result(&sym_result, walk, cache, budget);
    }

    // Fallthrough only carries path-shaped queries (`src/foo.rs`) that name
    // no existing file, so for them "not found" is the true answer.
    if !prefer_definitions {
        return Err(TilthError::NotFound {
            path: walk.scope.join(text),
            suggestion: read::suggest_similar_file(walk.scope, text),
        });
    }
    no_matches(&content_result, walk, cache, text, budget)
}

/// A word or phrase that matched nothing: the standard `0 matches` result,
/// plus a did-you-mean when a file in `scope` has a close name. This used to
/// be `TilthError::NotFound`, which printed `not found: <scope>/<query>` and
/// exited 2, as if the query had named a missing file.
fn no_matches(
    result: &types::SearchResult,
    walk: Walk<'_>,
    cache: &OutlineCache,
    name: &str,
    budget: Option<u64>,
) -> Result<String, TilthError> {
    let out = search::format_raw_result(result, walk, cache, budget)?;
    Ok(match read::suggest_similar_file(walk.scope, name) {
        Some(file) => format!("{out}\n\n> A file has a similar name: {file}"),
        None => out,
    })
}

/// Multi-word concept search: exact phrase first, then relaxed word proximity.
fn multi_word_concept_search(
    text: &str,
    walk: Walk<'_>,
    cache: &OutlineCache,
    options: search::Options<'_>,
) -> Result<String, TilthError> {
    let search::Options { full, budget, .. } = options;
    // Try exact phrase match first
    let mut content_result = search::search_content_raw(text, walk, full)?;
    content_result.query = text.to_string();
    if content_result.total_found > 0 {
        return search::format_raw_result(&content_result, walk, cache, budget);
    }

    // Relaxed: match all words in any order
    let words: Vec<&str> = text.split_whitespace().collect();
    let relaxed = if words.len() == 2 {
        format!(
            "{}.*{}|{}.*{}",
            regex_syntax::escape(words[0]),
            regex_syntax::escape(words[1]),
            regex_syntax::escape(words[1]),
            regex_syntax::escape(words[0]),
        )
    } else {
        // 3+ words: match any word (OR), rely on multi_word_boost in ranking
        words
            .iter()
            .map(|w| regex_syntax::escape(w))
            .collect::<Vec<_>>()
            .join("|")
    };

    let mut relaxed_result = search::search_regex_raw(&relaxed, walk, full)?;
    relaxed_result.query = text.to_string();
    if relaxed_result.total_found > 0 {
        return search::format_raw_result(&relaxed_result, walk, cache, budget);
    }

    let first_word = words.first().copied().unwrap_or(text);
    no_matches(&content_result, walk, cache, first_word, budget)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory and a file each resolve to what they are; a missing path
    /// resolves to nothing, for the caller to treat.
    #[test]
    fn scope_at_names_a_directory_or_a_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("x.py");
        std::fs::write(&file, "").unwrap();

        assert_eq!(
            Scope::at(dir.path()),
            Some(Scope::Dir(dir.path().to_path_buf()))
        );
        assert_eq!(Scope::at(&file), Some(Scope::File(file.clone())));
        assert_eq!(Scope::at(&dir.path().join("nope")), None);
        assert_eq!(Scope::File(file).dir(), dir.path());
    }

    /// A file scope walks that file, shown relative to its directory; a
    /// directory scope walks the directory. A glob with a file is refused,
    /// and an empty glob is no glob.
    #[test]
    fn scope_walk_narrows_a_file_scope_to_that_file() {
        let dir = Path::new("/p/src");
        let file = dir.join("x.py");
        let config = WalkConfig::default();

        let scope = Scope::Dir(dir.to_path_buf());
        let walk = scope.walk(Some("*.py"), config).unwrap();
        assert_eq!(
            (walk.scope, walk.file, walk.glob),
            (dir, None, Some("*.py"))
        );

        let scope = Scope::File(file.clone());
        let walk = scope.walk(None, config).unwrap();
        assert_eq!((walk.scope, walk.file), (dir, Some(file.as_path())));
        assert_eq!(walk.searched(), file);
        assert!(scope.walk(Some(""), config).is_ok());

        let err = scope.walk(Some("*.py"), config).unwrap_err();
        assert_eq!(
            err,
            "scope \"/p/src/x.py\" is one file, and glob filters the files under a directory \
             scope: drop glob, or set scope to the file's directory (\"/p/src\")."
        );
    }

    /// A caller that takes only a directory refuses a file and names its
    /// directory in the caller's frame. A bare file name suggests "." so
    /// the refusal never names an empty scope.
    #[test]
    fn scope_into_dir_refuses_a_file() {
        let dir = PathBuf::from("/p/src");
        assert_eq!(
            Scope::Dir(dir.clone()).into_dir(Path::new("src"), "why"),
            Ok(dir)
        );
        let file = Scope::File(PathBuf::from("/p/src/x.py"));
        assert_eq!(
            file.clone().into_dir(Path::new("x.py"), "why"),
            Err(
                "scope \"x.py\" is a file: why. Set scope to its directory (\".\") instead.".into()
            )
        );
        assert_eq!(
            file.into_dir(Path::new("src/x.py"), "why"),
            Err(
                "scope \"src/x.py\" is a file: why. Set scope to its directory (\"src\") instead."
                    .into()
            )
        );
    }

    /// A checkout with `src/search`, `src/read` and `docs`.
    fn dir_tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        for d in ["src/search", "src/read", "docs"] {
            std::fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        dir
    }

    /// A typo in the last component names the close sibling, in the frame
    /// the caller wrote the scope in.
    #[test]
    fn missing_scope_hint_names_a_close_sibling() {
        let dir = dir_tree();
        let hint = missing_scope_hint(
            Path::new("src/serach"),
            &dir.path().join("src/serach"),
            dir.path(),
            WalkConfig::default(),
        );
        assert_eq!(hint, "Did you mean \"src/search\"?");
    }

    /// A directory given without its parent is found deeper in the tree.
    #[test]
    fn missing_scope_hint_finds_the_name_deeper() {
        let dir = dir_tree();
        let hint = missing_scope_hint(
            Path::new("read"),
            &dir.path().join("read"),
            dir.path(),
            WalkConfig::default(),
        );
        assert_eq!(hint, "Did you mean \"src/read\"?");
    }

    /// With nothing close, the hint names the nearest directory that exists.
    #[test]
    fn missing_scope_hint_falls_back_to_the_nearest_parent() {
        let dir = dir_tree();
        let raw = dir.path().join("src/zzqqxx/deeper");
        let hint = missing_scope_hint(&raw, &raw, dir.path(), WalkConfig::default());
        let src = dir.path().join("src");
        assert_eq!(
            hint,
            format!(
                "The nearest existing directory is \"{}\".",
                shown::path(&src)
            )
        );
    }

    /// The close-name scan stays inside the project. A scope whose nearest
    /// existing parent is above it (`/`, `/Users`, a mount point) used to
    /// list up to 2,000 directories there, and a stale network mount can
    /// block that. Such a hint names the nearest directory and scans nothing.
    #[test]
    fn missing_scope_hint_does_not_scan_above_the_project() {
        let dir = tempfile::tempdir().expect("tempdir");
        for d in ["src/search", "docs"] {
            std::fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        let project = dir.path().join("src");
        let raw = dir.path().join("dosc");
        let hint = missing_scope_hint(&raw, &raw, &project, WalkConfig::default());
        assert_eq!(
            hint,
            format!(
                "The nearest existing directory is \"{}\".",
                shown::path(dir.path())
            )
        );
    }

    /// A frame of `/` or the home directory, the usual working directory of
    /// a desktop MCP server, holds every path, so it let the scan run
    /// anywhere. Such a frame grants no scan.
    #[test]
    fn missing_scope_hint_does_not_scan_from_a_frame_of_root_or_home() {
        let dir = dir_tree();
        let raw = dir.path().join("dosc");
        let nearest = format!(
            "The nearest existing directory is \"{}\".",
            shown::path(dir.path())
        );
        let walk = WalkConfig::default();
        assert_eq!(
            missing_scope_hint(&raw, &raw, Path::new("/"), walk),
            nearest
        );
        assert_eq!(
            scope_hint(&raw, &raw, dir.path(), Some(dir.path()), walk),
            nearest
        );
        // A checkout at home is no project either.
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let elsewhere = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            scope_hint(&raw, &raw, elsewhere.path(), Some(dir.path()), walk),
            nearest
        );
    }

    /// An absolute scope into another checkout still gets the close name.
    #[test]
    fn missing_scope_hint_scans_the_checkout_the_scope_points_into() {
        let dir = dir_tree();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let elsewhere = tempfile::tempdir().expect("tempdir");
        let raw = dir.path().join("dosc");
        let hint = missing_scope_hint(&raw, &raw, elsewhere.path(), WalkConfig::default());
        let docs = dir.path().join("docs");
        assert_eq!(hint, format!("Did you mean \"{}\"?", shown::path(&docs)));
    }

    /// `.tilthignore` and `SKIP_DIRS` hide a directory from every search, so
    /// the hint must not offer it as a scope either. All three candidates
    /// below are one edit from `node_module`; only the visible one is named.
    #[test]
    fn close_directories_skips_what_the_walker_hides() {
        let dir = tempfile::tempdir().expect("tempdir");
        for d in ["src/node-module", "src/node_modulex", "src/node_modules"] {
            std::fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        std::fs::write(dir.path().join(".tilthignore"), "src/node_modulex/\n").unwrap();
        let close = close_directories(
            &dir.path().join("src"),
            "node_module",
            WalkConfig::default(),
        );
        assert_eq!(close, [PathBuf::from("node-module")]);
    }

    /// A tree with more entries than the scan looks at still gets its
    /// shallow directories named: `aaa`, first in name order, holds more
    /// files than the cap, and `src` beside it is one edit from `srcc`.
    #[test]
    fn close_directories_sees_the_shallow_levels_of_a_tree_over_the_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deep = dir.path().join("aaa/deep");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        for i in 0..40 {
            std::fs::write(deep.join(format!("f{i:02}.txt")), "").unwrap();
        }
        let close = close_directories_within(dir.path(), "srcc", WalkConfig::default(), 20);
        assert_eq!(close, [PathBuf::from("src")]);
    }

    /// A directory `.gitignore` hides is a candidate only while the walk
    /// ignores gitignore files, as it is for a search.
    #[test]
    fn close_directories_follows_the_gitignore_setting() {
        let dir = tempfile::tempdir().expect("tempdir");
        for d in [".git", "src/node-module", "src/node_modulex"] {
            std::fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        std::fs::write(dir.path().join(".gitignore"), "src/node_modulex/\n").unwrap();
        for (respect_gitignore, want) in [
            (false, &["node-module", "node_modulex"][..]),
            (true, &["node-module"][..]),
        ] {
            let walk = WalkConfig {
                respect_gitignore,
                ..WalkConfig::default()
            };
            let close = close_directories(&dir.path().join("src"), "node_module", walk);
            let want: Vec<PathBuf> = want.iter().map(PathBuf::from).collect();
            assert_eq!(close, want, "respect_gitignore={respect_gitignore}");
        }
    }

    /// 15 files, each carrying one instance of every query shape that reaches
    /// `run_inner` with `expand == 0`, so one fixture covers them all.
    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        for i in 0..15 {
            std::fs::write(
                dir.path().join(format!("file_{i:02}.rs")),
                "// tag 424242\n\
                 // 424242 marks widget, see src/widget.rs\n\
                 pub fn widget() {}\n\
                 pub fn WidgetThing() {}\n",
            )
            .expect("write fixture");
        }
        dir
    }

    /// Every query shape `run_inner` can dispatch with `expand == 0`, each
    /// labelled with the route it takes, so a dropped forwarding names itself
    /// in the failure message. "cascade" is `single_query_search`, reached
    /// from two different arms and accepting at two different stages;
    /// "phrase" is `multi_word_concept_search`, whose exact and relaxed
    /// stages call different raw searches; the multi-symbol branch leaves
    /// `run_query_basic` entirely.
    const UNEXPANDED_QUERIES: &[(&str, &str)] = &[
        ("WidgetThing", "Symbol arm -> search_symbol"),
        ("widget", "Concept arm -> cascade, symbol stage"),
        ("marks", "Concept arm -> cascade, content stage"),
        ("424242", "Content arm -> search_content"),
        ("/4242[0-9]{2}/", "Regex arm -> search_regex"),
        ("tag 424242", "phrase -> search_content_raw"),
        ("widget 424242", "phrase -> search_regex_raw"),
        ("src/widget.rs", "Fallthrough arm -> cascade"),
        ("widget,WidgetThing", "multi-symbol branch"),
    ];

    /// Every `# Search: ...` header count in the output. Each reports one
    /// result's `matches.len()` after the cap; multi-symbol emits one header
    /// per symbol, every other shape exactly one.
    fn header_match_counts(output: &str) -> Vec<usize> {
        let counts: Vec<usize> = output
            .lines()
            .filter(|line| line.starts_with("# Search:"))
            .map(|line| {
                let (_, tail) = line.rsplit_once("— ").expect("header count separator");
                tail.split_whitespace()
                    .next()
                    .expect("count token")
                    .parse()
                    .expect("numeric match count")
            })
            .collect();
        assert!(!counts.is_empty(), "no search header in output");
        counts
    }

    /// Three fixture properties are load-bearing for the coverage above and
    /// easy to break by editing the file body. Pin them here so such an edit
    /// fails loudly instead of quietly collapsing three cascade stages into
    /// one.
    #[test]
    fn fixture_keeps_the_cascade_stages_apart() {
        let dir = fixture();
        let scope = dir.path();

        // "widget" is accepted at the symbol stage, so it never falls through.
        let widget =
            search::search_symbol_raw("widget", Walk::new(scope, WalkConfig::default()), false)
                .expect("symbol search");
        assert!(widget.definitions > 0, "widget must have definitions");

        // "marks" has no definition but does have content hits, so it is the
        // only query that exercises the content stage of the cascade.
        let marks =
            search::search_symbol_raw("marks", Walk::new(scope, WalkConfig::default()), false)
                .expect("symbol search");
        assert_eq!(marks.definitions, 0, "marks must have no definition");
        let marks_text =
            search::search_content_raw("marks", Walk::new(scope, WalkConfig::default()), false)
                .expect("content");
        assert!(marks_text.total_found > 0, "marks must have content hits");

        // "widget 424242" must not appear verbatim, or the multi-word search
        // stops at the exact-phrase stage and never reaches the relaxed regex.
        let phrase = search::search_content_raw(
            "widget 424242",
            Walk::new(scope, WalkConfig::default()),
            false,
        )
        .expect("content");
        assert_eq!(phrase.total_found, 0, "the phrase must not match verbatim");
    }

    /// `--full --expand=0` lands here: `expand == 0` keeps `run_inner` off the
    /// expanded dispatch, and every entry point it reaches instead used to
    /// receive a hardcoded `false`, handing back 10 of the up-to-100 matches
    /// `--full` had asked for.
    #[test]
    fn full_at_expand_zero_raises_match_cap_on_every_unexpanded_path() {
        let dir = fixture();
        let cache = OutlineCache::new();
        for &(query, path) in UNEXPANDED_QUERIES {
            let options = SearchOptions {
                expand: 0,
                full: true,
                ..SearchOptions::default()
            };
            let out = run_expanded(
                query,
                Walk {
                    scope: dir.path(),
                    file: None,
                    glob: Some("*.rs"),
                    config: WalkConfig::default(),
                },
                None,
                Some(Config::default().full_size_cap),
                options,
                &cache,
            )
            .unwrap_or_else(|e| panic!("{path}: {query:?} failed: {e}"));
            for shown in header_match_counts(&out) {
                assert!(
                    shown > 10,
                    "{path}: {query:?} with --full --expand=0 showed {shown} matches, want >10"
                );
            }
        }
    }

    /// The other half of the contract: `run_full` is the piped-stdout
    /// promotion path (`full = !is_tty`, no `--full` typed), where the cap
    /// must stay at 10. This is the `piped_invocation_does_not_auto_expand`
    /// rule one layer down, at the place the cap is actually chosen.
    #[test]
    fn run_full_keeps_default_cap() {
        let dir = fixture();
        let cache = OutlineCache::new();
        for &(query, path) in UNEXPANDED_QUERIES {
            let out = run_full(
                query,
                Walk {
                    scope: dir.path(),
                    file: None,
                    glob: Some("*.rs"),
                    config: WalkConfig::default(),
                },
                None,
                None,
                &cache,
                Config::default().full_size_cap,
            )
            .unwrap_or_else(|e| panic!("{path}: {query:?} failed: {e}"));
            for shown in header_match_counts(&out) {
                assert!(
                    shown <= 10,
                    "{path}: {query:?} piped without --full showed {shown} matches, want at most 10"
                );
            }
        }
    }

    #[test]
    fn without_expand_flag_a_list_of_names_and_callers_show_source() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("lib.rs"),
            "pub fn alpha() {}\npub fn beta() { alpha(); }\n",
        )
        .expect("write fixture");
        let walk = || Walk::new(dir.path(), WalkConfig::default());
        let cache = OutlineCache::new();
        let several = run("alpha,beta", walk(), None, None, &cache).expect("several names");
        let callers = run_callers("alpha", walk(), None, None, false).expect("callers");
        assert!(several.contains("```"), "{several}");
        assert!(callers.contains("```"), "{callers}");
    }

    /// A piped read takes the full-read path with no `--full` and no
    /// `full=true` passed, so the banner over the size cap must not name
    /// either. It used to say "full=true skipped" (#390).
    #[test]
    fn piped_read_over_cap_names_no_parameter() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.rs");
        std::fs::write(&path, "pub fn first() {}\n\npub fn second() {}\n").unwrap();
        let cache = OutlineCache::new();
        let out = run_full(
            path.to_str().unwrap(),
            Walk {
                scope: dir.path(),
                file: None,
                glob: None,
                config: WalkConfig::default(),
            },
            None,
            None,
            &cache,
            10,
        )
        .unwrap();
        assert!(
            out.contains("> **full read skipped**: file is") && !out.contains("full=true"),
            "{out}"
        );
    }

    /// A word or phrase that matches nothing is a search with no results,
    /// not a missing path. It used to fail with `not found: <scope>/<query>`
    /// and exit 2, as if the query named a file.
    #[test]
    fn zero_hit_search_says_no_matches() {
        let dir = fixture();
        let cache = OutlineCache::new();
        for query in ["zzqqxx", "zzqq xxyy"] {
            let out = run(
                query,
                Walk::new(dir.path(), WalkConfig::default()),
                None,
                None,
                &cache,
            )
            .unwrap_or_else(|e| panic!("{query:?} must not be an error, got: {e}"));
            assert!(
                out.starts_with(&format!("# Search: \"{query}\" in "))
                    && out.contains("— 0 matches"),
                "{query:?}: {out}"
            );
            assert!(!out.contains("not found"), "{query:?}: {out}");
        }
    }

    /// A name close to an existing file keeps its did-you-mean, now as a hint
    /// under the empty result.
    #[test]
    fn zero_hit_search_keeps_the_file_name_hint() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("config"), "x\n").unwrap();
        let cache = OutlineCache::new();
        let out = run(
            "confg",
            Walk::new(dir.path(), WalkConfig::default()),
            None,
            None,
            &cache,
        )
        .expect("no error");
        assert!(out.contains("— 0 matches"), "{out}");
        assert!(
            out.contains("config"),
            "the hint must name the close file: {out}"
        );
    }

    /// A path-shaped query that names no file still says so: there the
    /// query really is a missing path.
    #[test]
    fn zero_hit_path_query_still_reports_the_missing_path() {
        let dir = fixture();
        let cache = OutlineCache::new();
        let err = run(
            "src/nothing_here.rs",
            Walk::new(dir.path(), WalkConfig::default()),
            None,
            None,
            &cache,
        )
        .expect_err("a missing path is an error");
        assert!(err.to_string().starts_with("not found: "), "{err}");
    }

    /// The `> Related:` line under an outlined read named the first eight
    /// local imports and said nothing of the rest.
    #[test]
    fn read_related_line_counts_the_imports_it_leaves_out() {
        use std::fmt::Write as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let scope = dir.path().canonicalize().unwrap();
        let mut src = String::new();
        for i in 0..12 {
            writeln!(src, "import {{ helper{i:02} }} from './helper{i:02}';").unwrap();
            std::fs::write(
                scope.join(format!("helper{i:02}.js")),
                format!("export function helper{i:02}() {{}}\n"),
            )
            .unwrap();
        }
        for i in 0..6000 {
            writeln!(src, "export function f{i:05}(a, b) {{ return a + b; }}").unwrap();
        }
        std::fs::write(scope.join("dense.js"), src).unwrap();

        let out = run(
            "dense.js",
            Walk::new(&scope, WalkConfig::default()),
            None,
            None,
            &OutlineCache::new(),
        )
        .unwrap();
        let shown: Vec<String> = (0..8).map(|i| format!("helper{i:02}.js")).collect();
        assert!(
            out.ends_with(&format!("\n\n> Related: {}, and 4 more", shown.join(", "))),
            "{}",
            &out[out.floor_char_boundary(out.len().saturating_sub(400))..]
        );
    }

    /// #314: a Go import names a package, so the `> Related:` line names
    /// the package's directory, which a read lists. Named file by file, the
    /// files of one package took the line's places and pushed the rest out.
    #[test]
    fn read_related_line_names_a_go_package_once() {
        use std::fmt::Write as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let scope = dir.path().canonicalize().unwrap();
        let write = |rel: &str, content: &str| {
            let path = scope.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        };
        write("go.mod", "module example.com/web\n\ngo 1.22\n");
        for i in 0..10 {
            write(&format!("render/r{i:02}.go"), "package render\n");
        }
        write("binding/binding.go", "package binding\n");
        let mut src = String::from(
            "package web\n\nimport (\n\t\"example.com/web/binding\"\n\t\"example.com/web/render\"\n)\n\n",
        );
        for i in 0..3000 {
            writeln!(src, "func F{i:05}(a, b int) int {{ return a + b }}").unwrap();
        }
        write("context.go", &src);

        let out = run(
            "context.go",
            Walk::new(&scope, WalkConfig::default()),
            None,
            None,
            &OutlineCache::new(),
        )
        .unwrap();
        assert!(
            out.ends_with("\n\n> Related: binding/, render/"),
            "{}",
            &out[out.floor_char_boundary(out.len().saturating_sub(400))..]
        );
    }
}

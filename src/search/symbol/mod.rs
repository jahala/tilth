//! Symbol search: where a name is defined and where it is used, in one walk
//! with exact counts. What defines it in a file is [`definitions`]'s to say.

mod definitions;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::ops::ControlFlow;
use std::path::Path;
use std::time::SystemTime;

use grep_regex::RegexMatcher;
use grep_searcher::Searcher;
use grep_searcher::sinks::UTF8;
use tilth_core::program::scope::split_qualified;
use tilth_core::{FileType, LineRange, UnreadSide, Walk};

use self::definitions::{FileDefs, Wanted, definitions_in};
use super::file_metadata;
use crate::error::{Error, QueryFault};
use crate::search::rank;
use crate::types::{FileMatches, Hit, HitKind, OtherOwner, SearchResult, Skip, Skipped, UsagesAre};

const MAX_MATCHES: usize = 10;

/// Match-count cap when `--full` is set. Generous but bounded so a `tilth
/// foo --full` on a huge repo can't blow up output.
const FULL_MAX_MATCHES: usize = 100;

/// Symbol search: find definitions via tree-sitter and usages via ripgrep in
/// one walk. The walk always runs to the end, so the totals are exact and the
/// result does not depend on thread timing.
///
/// `full` raises the number of matches returned from `MAX_MATCHES` to
/// `FULL_MAX_MATCHES`. It does not change the totals.
pub fn search(
    query: &str,
    walk: Walk<'_>,
    context: Option<&Path>,
    full: bool,
) -> Result<SearchResult, Error> {
    let max_matches = if full { FULL_MAX_MATCHES } else { MAX_MATCHES };
    search_capped(query, walk, context, max_matches, max_matches)
}

/// The regex for `text` as a whole word. A boundary is asserted only next to
/// a word character: `\b` cannot follow the `!` of Ruby's `save!`.
pub(crate) fn word_pattern(text: &str) -> String {
    let is_word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    let start = if is_word(text.chars().next()) {
        r"\b"
    } else {
        ""
    };
    let end = if is_word(text.chars().last()) {
        r"\b"
    } else {
        ""
    };
    format!("{start}{}{end}", regex_syntax::escape(text))
}

/// Match `text` as a whole word (see [`word_pattern`]).
pub(crate) fn word_matcher(query: &str, text: &str) -> Result<RegexMatcher, Error> {
    RegexMatcher::new(&word_pattern(text)).map_err(|e| Error::InvalidQuery {
        query: query.to_string(),
        reason: QueryFault::Syntax(e.to_string()),
    })
}

/// The display cap and the collection bound are the same number in
/// production. They are separate parameters so a test can raise one without
/// the other and show that the bound leaves the result untouched.
fn search_capped(
    query: &str,
    walk: Walk<'_>,
    context: Option<&Path>,
    max_matches: usize,
    keep: usize,
) -> Result<SearchResult, Error> {
    let (owner, name) = split_qualified(query);
    let wanted = Wanted { query, name, owner };
    // The query's text, whose occurrences are its usages.
    let usage = word_matcher(query, query)?;

    // One clock for the per-file bound and the final sort, so both rank by
    // the same scores.
    let now = SystemTime::now();
    let walked = walk_scope(wanted, &usage, walk, context, now, keep)?;

    let definitions: usize = walked.per_file.iter().map(|f| f.definitions).sum();
    let code_definitions: usize = walked
        .per_file
        .iter()
        .filter(|f| f.in_code)
        .map(|f| f.definitions)
        .sum();
    // A type and its constructors are one answer. Without the type, the
    // constructors are what the name can mean.
    let constructors: usize = walked.per_file.iter().map(|f| f.constructors).sum();
    let candidates = match code_definitions.saturating_sub(constructors) {
        0 => constructors,
        others => others,
    };
    let mut merged = walked.kept;
    let mut other_owners = walked.other_owners;
    if definitions > 0 {
        other_owners.clear();
    }
    other_owners.sort();
    rank::sort(&mut merged, name, walk.scope, context, now);

    let (file_facets, places): (Vec<_>, Vec<_>) = walked
        .per_file
        .into_iter()
        .map(|f| (f.facets, f.places))
        .unzip();
    let total = FileMatches::total(&places);
    let facet_totals =
        super::facets::totals(&file_facets, merged.iter().find(|m| m.is_definition()));

    merged.truncate(max_matches);

    Ok(SearchResult {
        query: query.to_string(),
        scope: walk.scope.to_path_buf(),
        searched: walk.searched().to_path_buf(),
        matches: merged,
        places: places.into(),
        total_found: total,
        definitions,
        candidates,
        usages: total - definitions,
        usages_are: if owner.is_some() {
            UsagesAre::QualifiedName
        } else {
            UsagesAre::Name
        },
        facet_totals,
        skipped: walked.skipped,
        past_line_bound: Vec::new(),
        held: vec![name.to_string()],
        other_owners,
        // A definition spells the bare name, and a usage spells it too.
        hits: word_matcher(query, name)?,
    })
}

/// What the walk found in one file, beyond the matches it kept.
struct FileCount {
    places: FileMatches,
    definitions: usize,
    /// The file is code, so its definitions are not doc headings.
    in_code: bool,
    /// How many of `definitions` are a type's constructor.
    constructors: usize,
    facets: super::facets::FileFacets,
}

/// What a symbol search found in one file.
struct FileFound {
    /// Its first `keep` matches in display order.
    kept: Vec<Hit>,
    count: FileCount,
    /// See [`FileDefs`].
    others: Vec<OtherOwner>,
    unread_sides: Vec<LineRange>,
}

impl FileFound {
    /// What `found` in the file at `path`, in display order, adds to a search
    /// under `scope`: its counts, and its first `keep` matches.
    fn of(found: FileDefs, path: &Path, scope: &Path, keep: usize) -> Self {
        let mut matches = found.matches;
        // Two grammar nodes can name one definition, as a C `typedef
        // struct` does: the first in display order is its one hit.
        let mut defined = HashSet::new();
        matches.retain(|m| {
            !m.is_definition() || defined.insert((m.line, m.range(), m.name().map(str::to_owned)))
        });
        let mut lines: Vec<u32> = matches.iter().map(|m| m.line).collect();
        lines.sort_unstable();
        let count = FileCount {
            places: FileMatches {
                path: path.to_path_buf(),
                lines,
            },
            definitions: matches.iter().filter(|m| m.is_definition()).count(),
            in_code: matches!(tilth_core::detect_file_type(path), FileType::Code(_)),
            constructors: found.constructors,
            facets: super::facets::count_file(path, scope, &matches),
        };
        matches.truncate(keep);
        Self {
            kept: matches,
            count,
            others: found.others,
            unread_sides: found.unread_sides,
        }
    }
}

/// What a symbol search found in every file, in path order.
#[derive(Default)]
struct Walked {
    /// The first `keep` matches of each file.
    kept: Vec<Hit>,
    per_file: Vec<FileCount>,
    skipped: Skipped,
    /// Definitions of a qualified query's name that other owners hold.
    other_owners: Vec<OtherOwner>,
}

/// Walk once and collect the definitions and usages of `query`.
/// Every file is visited and counted, so the totals are exact. Only the
/// first `keep` matches of each file in display order are held. That loses
/// none of the first `keep` of all: the order is total across files, since
/// it ends on path and line.
fn walk_scope(
    wanted: Wanted,
    usage: &RegexMatcher,
    walk: Walk<'_>,
    context: Option<&Path>,
    now: SystemTime,
    keep: usize,
) -> Result<Walked, Error> {
    let files = tilth_core::program::walk::walker(walk)?.collect(|| {
        |path: &Path| {
            let scan = matches_in_file(path, wanted, usage);
            ControlFlow::Continue(scan.map(|scan| {
                scan.map(|mut found| {
                    rank::sort(&mut found.matches, wanted.name, walk.scope, context, now);
                    FileFound::of(found, path, walk.scope, keep)
                })
            }))
        }
    });

    let mut walked = Walked::default();
    for (file, scan) in files {
        match scan {
            Ok(found) => {
                walked.kept.extend(found.kept);
                walked.per_file.push(found.count);
                walked.other_owners.extend(found.others);
                let unread_sides = found.unread_sides.into_iter().map(|lines| UnreadSide {
                    path: file.path().to_path_buf(),
                    lines,
                    name: wanted.name.to_owned(),
                });
                walked.skipped.unread_sides.extend(unread_sides);
            }
            Err(Skip::TooLarge) => walked.skipped.too_large.push(file.into_path()),
            Err(Skip::Minified) => walked.skipped.minified.push(file.into_path()),
        }
    }
    Ok(walked)
}

/// The definitions and usages of `query` in one file, with a usage on a
/// definition's line dropped in favour of the definition.
///
/// Single-read design: reads the file once, checks for the symbol via
/// `memchr::memmem` (SIMD), then decodes it once by the text rule of
/// `tilth_core::program::source::into_text` for both the tree-sitter
/// definition pass and the word-boundary usage pass.
///
/// `None` for a file that adds nothing, and [`Skip`] for one that was not
/// searched although the name occurs in it.
fn matches_in_file(
    path: &Path,
    wanted: Wanted,
    usage: &RegexMatcher,
) -> Option<Result<FileDefs, Skip>> {
    // A file may define `name` without spelling the qualified text, so a
    // file skipped is named when it holds the bare name.
    let skipped =
        |why| tilth_core::program::source::file_mentions(path, &[wanted.name]).then_some(Err(why));
    let query = wanted.query;
    // Skip files that look minified by filename — `.min.js`, `app-min.css`.
    if path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(tilth_core::program::detection::is_minified_by_name)
    {
        return skipped(Skip::Minified);
    }

    // Skip oversized files — avoid tree-sitter parsing multi-MB minified
    // bundles.
    let file_size = match std::fs::metadata(path) {
        Ok(meta) => {
            if meta.len() > tilth_core::program::source::MAX_FILE_SIZE {
                return skipped(Skip::TooLarge);
            }
            meta.len()
        }
        Err(_) => 0,
    };

    let bytes = tilth_core::program::source::read(path).ok()?;

    // Fast byte check — a word-boundary usage or a definition both need the
    // name's bytes somewhere in the file.
    memchr::memmem::find(&bytes, wanted.name.as_bytes())?;

    // A binary file has no definitions and no usages, by the rule every
    // read uses.
    let text = tilth_core::program::source::into_text(bytes)?;
    let content = tilth_core::program::source::strip_bom(&text);

    // Catch unmarked minified bundles that slipped past the filename check.
    if file_size >= tilth_core::program::detection::MINIFIED_CHECK_THRESHOLD
        && tilth_core::program::detection::is_minified_by_content(content.as_bytes())
    {
        return skipped(Skip::Minified);
    }

    let (file_lines, mtime) = file_metadata(path);

    let mut found = definitions_in(path, wanted, content, file_lines, mtime);
    let def_count = found.matches.len();

    let mut searcher = Searcher::new();
    // The sink fails only on a line that is not UTF-8, and the text holds
    // none, so the scan cannot fail.
    let _ = searcher.search_slice(
        usage,
        content.as_bytes(),
        UTF8(|line_num, line| {
            let line_num = line_num as u32;
            let on_definition = found.matches[..def_count]
                .iter()
                .any(|d| d.line == line_num);
            if !on_definition {
                found.matches.push(Hit::new(
                    path,
                    line_num,
                    line,
                    line.contains(query),
                    file_lines,
                    mtime,
                    HitKind::Usage,
                ));
            }
            Ok(true)
        }),
    );

    (!found.is_empty()).then_some(Ok(found))
}

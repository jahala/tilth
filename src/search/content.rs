use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use super::file_metadata;

use crate::search::locations::Locations;
use crate::search::rank;
use crate::types::{FacetTotals, Match, SearchResult, Skipped};
use grep_matcher::Matcher;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::sinks::UTF8;
use grep_searcher::Searcher;
use tilth_core::error::TilthError;
use tilth_core::search::walk::Walk;
use tilth_core::source::{file_holds, LineBlocks, OpenFile, STREAM_CHUNK};

const MAX_MATCHES: usize = 10;
const FULL_MAX_MATCHES: usize = 100;

/// Content search using ripgrep crates. Literal by default, regex if `is_regex`.
pub fn search(
    pattern: &str,
    walk: Walk<'_>,
    is_regex: bool,
    context: Option<&Path>,
    full: bool,
) -> Result<SearchResult, TilthError> {
    let max_matches = if full { FULL_MAX_MATCHES } else { MAX_MATCHES };
    search_capped(pattern, walk, is_regex, context, max_matches, max_matches)
}

/// The display cap and the per-file collection bound are the same number in
/// production. They are separate parameters so a test can raise one without
/// the other and show that the bound leaves the displayed set untouched.
#[expect(
    clippy::too_many_lines,
    reason = "reading goes through one Source in #308"
)]
fn search_capped(
    pattern: &str,
    walk: Walk<'_>,
    is_regex: bool,
    context: Option<&Path>,
    max_matches: usize,
    per_file_cap: usize,
) -> Result<SearchResult, TilthError> {
    let source = if is_regex {
        pattern.to_string()
    } else {
        regex_syntax::escape(pattern)
    };
    let invalid = |e: grep_regex::Error| TilthError::InvalidQuery {
        query: pattern.to_string(),
        reason: e.to_string(),
    };
    let matcher = RegexMatcher::new(&source).map_err(invalid)?;
    // The check for a hit past the line bound reads a file in windows of
    // many lines, so `^` and `$` must match at each line's ends, as they do
    // in the line search.
    let past_bound = RegexMatcherBuilder::new()
        .multi_line(true)
        .build(&source)
        .map_err(invalid)?;

    let matches: Mutex<Vec<Match>> = Mutex::new(Vec::new());
    let locations: Mutex<Locations> = Mutex::new(Locations::default());
    let not_searched: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    // Relaxed is correct: walker.run() joins all threads before we read the final value.
    let total_found = AtomicUsize::new(0);

    let walker = tilth_core::search::walk::walker(walk)?;
    // One clock for the per-file bound and the final sort, so both rank by
    // the same scores.
    let now = std::time::SystemTime::now();

    walker.run(|| {
        let matcher = &matcher;
        let past_bound = &past_bound;
        let matches = &matches;
        let locations = &locations;
        let not_searched = &not_searched;
        let total_found = &total_found;
        let mut blocks = LineBlocks::new();

        Box::new(move |entry| {
            let Ok(entry) = entry else {
                return ignore::WalkState::Continue;
            };

            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                return ignore::WalkState::Continue;
            }

            let path = entry.path();

            let Ok(Some(mut file)) = OpenFile::open(path) else {
                return ignore::WalkState::Continue;
            };
            let Ok(reader) = file.reader() else {
                return ignore::WalkState::Continue;
            };

            let (file_lines, mtime) = file_metadata(path);

            let mut file_matches = Vec::new();
            let mut hit_lines: Vec<u32> = Vec::new();
            let mut searcher = Searcher::new();

            // The file streams in blocks of whole lines, so a file of any
            // size costs a block of memory, and a binary one has no text.
            // A minified bundle is one long line: it is searched like any
            // other, and the renderer shows a window of the matched line.
            // A read error ends the file's search with the matches so far.
            let _ = blocks.read(reader, |lines_before, text| {
                // The sink fails only on a line that is not UTF-8, and the
                // text holds none, so the search cannot fail.
                let _ = searcher.search_slice(
                    matcher,
                    text.as_bytes(),
                    UTF8(|line_num, line| {
                        let line_num = (lines_before as u64 + line_num) as u32;
                        hit_lines.push(line_num);
                        file_matches.push(Match {
                            path: path.to_path_buf(),
                            line: line_num,
                            text: line.trim_end().to_string(),
                            is_definition: false,
                            exact: false,
                            file_lines,
                            mtime,
                            def_range: None,
                            def_name: None,
                            def_weight: 0,
                            impl_target: None,
                        });
                        Ok(true)
                    }),
                );
                // Carry only the file's own top `per_file_cap` forward, from
                // each block. The global top-N is always a subset of the
                // per-block top-Ns under the same total order, so nothing
                // displayed changes, while the collected set stays bounded by
                // files × cap rather than by the hit count, and one file holds
                // at most a block's matches.
                rank::retain_top_k(
                    &mut file_matches,
                    pattern,
                    walk.scope,
                    context,
                    now,
                    per_file_cap,
                );
                ControlFlow::Continue(())
            });

            if !hit_lines.is_empty() {
                total_found.fetch_add(hit_lines.len(), Ordering::Relaxed);
                matches
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .extend(file_matches);
                locations
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .add(path, hit_lines);
            } else if blocks.cut_a_line() && holds_hit(path, past_bound) {
                not_searched
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(path.to_path_buf());
            }

            ignore::WalkState::Continue
        })
    });

    // The walk always completes, so `total` is the exact hit count and the
    // discovered set no longer depends on thread timing — quitting on a racy
    // shared counter made identical calls return different totals and silently
    // miss whole files. What bounds the work is the per-file cap above, which
    // is deterministic because it is decided inside one file.
    let total = total_found.load(Ordering::Relaxed);
    let mut all_matches = matches
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    rank::sort(&mut all_matches, pattern, walk.scope, context, now);
    all_matches.truncate(max_matches);
    let mut not_searched = not_searched
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    not_searched.sort();

    Ok(SearchResult {
        query: pattern.to_string(),
        scope: walk.scope.to_path_buf(),
        searched: walk.searched().to_path_buf(),
        matches: all_matches,
        locations: locations
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        total_found: total,
        definitions: 0,
        code_definitions: 0,
        usages: total,
        usages_by_qualified_text: false,
        facet_totals: FacetTotals::default(),
        skipped_large: not_searched,
        skipped_why: Skipped::PastLineLimit,
        skipped_for: pattern.to_string(),
        other_owners: Vec::new(),
        hits: matcher,
    })
}

/// Whether the file at `path` holds a hit of `hits` anywhere. It is the
/// check for a file whose line search found nothing but cut a line at
/// `MAX_LINE_LEN`: a hit past the cut was never searched. The file streams
/// through a window of two chunks and the check stops at the first hit, so
/// it costs at most one more read of the file and 128 KB of memory. A hit
/// up to one chunk (64 KB) long is judged whole wherever it falls.
fn holds_hit(path: &Path, hits: &RegexMatcher) -> bool {
    file_holds(path, STREAM_CHUNK, |window, from| {
        let found = hits.find_at(window, from).ok().flatten()?;
        Some(found.start()..found.end())
    })
}

#[cfg(test)]
mod completeness_tests {
    use super::*;
    use std::fmt::Write;
    use tilth_core::search::walk::WalkConfig;

    /// One needle per file, in more files than the old shared-counter quit
    /// could ever have read: it stopped at 30 counted hits, and at the default
    /// thread count (clamped to 6) at most ~36 files were ever opened. A large
    /// `TILTH_THREADS` raises that ceiling, so the margin here is deliberate.
    const FILES: usize = 60;

    fn fixture() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        for i in 0..FILES {
            std::fs::write(
                d.path().join(format!("f{i:02}.rs")),
                format!("fn f{i}() {{}}\n// needle_alpha marker line\n"),
            )
            .unwrap();
        }
        d
    }

    /// The walk must visit EVERY file before capping — quitting on a racy
    /// shared counter made the discovered SET thread-timing dependent:
    /// identical calls returned different totals and silently missed whole
    /// files while the result read as complete.
    #[test]
    fn content_search_totals_are_complete_and_deterministic() {
        let d = fixture();
        let r1 = search(
            "needle_alpha",
            Walk::new(d.path(), WalkConfig::default()),
            false,
            None,
            false,
        )
        .unwrap();
        assert_eq!(
            r1.total_found, FILES,
            "must count the needle in ALL files, not quit mid-walk"
        );
        let first: Vec<_> = r1.matches.iter().map(|m| (&m.path, m.line)).collect();
        for _ in 0..4 {
            let r = search(
                "needle_alpha",
                Walk::new(d.path(), WalkConfig::default()),
                false,
                None,
                false,
            )
            .unwrap();
            assert_eq!(
                r.total_found, r1.total_found,
                "totals must not vary run-to-run"
            );
            let shown: Vec<_> = r.matches.iter().map(|m| (&m.path, m.line)).collect();
            assert_eq!(
                shown, first,
                "the displayed match set must be identical run-to-run"
            );
        }
    }

    /// The per-file collection bound must be invisible in the result: at the
    /// production bound and at a raised one, the exact total and the displayed
    /// set are the same. Dropping the bound to one match per file shows it is
    /// live — and that the count is kept separately from the collection.
    #[test]
    fn per_file_cap_bounds_collection_without_changing_results() {
        let d = tempfile::tempdir().unwrap();
        let mut body = String::new();
        for i in 0..11 {
            let _ = writeln!(body, "// needle_gamma mentioned {i}");
        }
        // Highest-ranked line, and deliberately the LAST one: a "first k per
        // file" bound would drop exactly this match.
        body.push_str("pub fn needle_gamma() {}\n");
        std::fs::write(d.path().join("one.rs"), body).unwrap();

        let shown = |r: &SearchResult| -> Vec<(u32, String)> {
            r.matches.iter().map(|m| (m.line, m.text.clone())).collect()
        };
        let run = |cap| {
            search_capped(
                "needle_gamma",
                Walk::new(d.path(), WalkConfig::default()),
                false,
                None,
                10,
                cap,
            )
            .unwrap()
        };

        let bounded = run(10);
        let unbounded = run(usize::MAX);
        assert_eq!(
            bounded.total_found, 12,
            "the count must stay exact under the bound"
        );
        assert_eq!(unbounded.total_found, 12);
        assert_eq!(
            shown(&bounded),
            shown(&unbounded),
            "the bound must not change the displayed set"
        );
        assert_eq!(
            bounded.matches[0].line, 12,
            "the definition-shaped line outranks the comments above it"
        );

        let one_per_file = run(1);
        assert_eq!(
            one_per_file.matches.len(),
            1,
            "a per-file bound of 1 must bound what is collected"
        );
        assert_eq!(
            one_per_file.total_found, 12,
            "and the count must still be exact"
        );
    }

    /// The matched lines of `pattern` under `dir`, as `(file, line, text)`.
    fn hits(dir: &Path, pattern: &str) -> Vec<(String, u32, String)> {
        let result = search(
            pattern,
            Walk::new(dir, WalkConfig::default()),
            false,
            None,
            false,
        )
        .unwrap();
        let mut hits: Vec<_> = result
            .matches
            .iter()
            .map(|m| {
                let name = m.path.file_name().unwrap().to_string_lossy().into_owned();
                (name, m.line, m.text.clone())
            })
            .collect();
        hits.sort();
        assert_eq!(result.total_found, hits.len());
        hits
    }

    /// A byte that is not UTF-8 reads as U+FFFD and costs nothing else: a
    /// matched line that holds one does not end the file's search.
    #[test]
    fn a_matched_line_that_is_not_utf8_does_not_end_the_search() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("notes.txt"),
            b"find me caf\xe9\nfind me two\nfind me three\n",
        )
        .unwrap();
        let line = |n: u32, text: &str| ("notes.txt".to_string(), n, text.to_string());
        assert_eq!(
            hits(d.path(), "find me"),
            [
                line(1, "find me caf\u{fffd}"),
                line(2, "find me two"),
                line(3, "find me three"),
            ]
        );
    }

    /// A line longer than `MAX_LINE_LEN` in a big file is found and shown
    /// as its first `MAX_LINE_LEN` bytes, and the lines after it keep their
    /// numbers.
    #[test]
    fn a_line_over_the_line_bound_is_found_and_shown_cut() {
        use tilth_core::source::MAX_LINE_LEN;
        let d = tempfile::tempdir().unwrap();
        let filler = "an ordinary line of text\n";
        let pad = filler.repeat(1_000_000 / filler.len());
        let long = format!("needle_long {}", "x".repeat(2 * MAX_LINE_LEN));
        std::fs::write(
            d.path().join("big.txt"),
            format!("{pad}{long}\nneedle_after\n"),
        )
        .unwrap();
        let long_line = u32::try_from(pad.lines().count() + 1).unwrap();

        let result = search(
            "needle",
            Walk::new(d.path(), WalkConfig::default()),
            false,
            None,
            false,
        )
        .unwrap();
        let mut found: Vec<_> = result.matches.iter().map(|m| (m.line, &m.text)).collect();
        found.sort();
        assert_eq!(found.len(), 2);
        let (line, text) = found[0];
        assert_eq!(line, long_line);
        assert_eq!(text.len(), MAX_LINE_LEN, "the line is cut to its bound");
        assert!(long.starts_with(text.as_str()));
        assert_eq!(found[1], (long_line + 1, &"needle_after".to_string()));
        assert_eq!(result.skipped_large, Vec::<std::path::PathBuf>::new());
    }

    /// A file is binary when a NUL byte falls in its first 512 bytes, the
    /// rule a read uses, and a binary file has no matches. A NUL further
    /// on is a stray byte in a text file.
    #[test]
    fn a_binary_file_has_no_matches() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("blob.bin"), b"find me\0\nfind me again\n").unwrap();
        let mut late = vec![b'x'; 600];
        late.extend_from_slice(b"\nfind me\0\n");
        std::fs::write(d.path().join("late.txt"), &late).unwrap();
        assert_eq!(
            hits(d.path(), "find me"),
            [("late.txt".to_string(), 2, "find me\0".to_string())]
        );
    }

    /// A file of one line, `var a=1;` over and over, of `len` bytes.
    fn one_line(len: usize) -> String {
        "var a=1;".repeat(len / 8)
    }

    /// A one-line file holds the query and is found at every size, and so
    /// is a file named as minified. A one-line file is one matched line,
    /// however many hits it holds: the 4 MB file holds half a million.
    #[test]
    fn a_one_line_or_minified_file_is_searched() {
        let d = tempfile::tempdir().unwrap();
        let files = [
            ("100k.js", one_line(100_000)),
            ("600k.js", one_line(600_000)),
            ("4m.js", one_line(4_000_000)),
            ("x.min.js", "var a=1;\n".to_string()),
        ];
        for (name, text) in &files {
            std::fs::write(d.path().join(name), text).unwrap();
        }
        for (pattern, is_regex) in [("var a=1", false), (r"var a=\d", true)] {
            let walk = Walk::new(d.path(), WalkConfig::default());
            let result = search(pattern, walk, is_regex, None, false).unwrap();
            let mut found: Vec<_> = result
                .matches
                .iter()
                .map(|m| (m.path.file_name().unwrap().to_str().unwrap(), m.line))
                .collect();
            found.sort_unstable();
            assert_eq!(
                found,
                [
                    ("100k.js", 1),
                    ("4m.js", 1),
                    ("600k.js", 1),
                    ("x.min.js", 1)
                ],
                "{pattern}"
            );
            assert_eq!(result.total_found, 4, "{pattern}");
            assert_eq!(result.skipped_large, Vec::<std::path::PathBuf>::new());
        }
    }

    /// A search reads a line up to `MAX_LINE_LEN`. A file whose only hit
    /// lies past that bound on a line has no match, so the result names it
    /// as holding the query; a file that holds no hit anywhere is not named.
    #[test]
    fn a_hit_past_the_line_bound_names_its_file() {
        use tilth_core::source::MAX_LINE_LEN;
        let d = tempfile::tempdir().unwrap();
        let past = d.path().join("past.js");
        let pad = "x".repeat(4 * MAX_LINE_LEN);
        std::fs::write(&past, format!("first line\n{pad}needle_past;\n")).unwrap();
        std::fs::write(d.path().join("none.js"), &pad).unwrap();
        for (pattern, is_regex) in [("needle_past", false), (r"needle_p\w+;", true)] {
            let walk = Walk::new(d.path(), WalkConfig::default());
            let result = search(pattern, walk, is_regex, None, false).unwrap();
            assert!(result.matches.is_empty(), "{pattern}");
            assert_eq!(
                result.skipped_large,
                std::slice::from_ref(&past),
                "{pattern}"
            );
        }
    }
}

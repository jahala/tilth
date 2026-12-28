//! Text and regex search: the lines of the files that hold a pattern, with
//! exact counts.

use std::ops::ControlFlow;
use std::path::Path;
use std::sync::OnceLock;

use super::{file_metadata, match_cap};

use crate::error::{Error, QueryFault};
use crate::search::rank;
use crate::types::{FacetTotals, FileMatches, Hit, HitKind, SearchResult, Skipped, UsagesAre};
use grep_matcher::Matcher;
use grep_regex::RegexMatcher;
use grep_searcher::Searcher;
use grep_searcher::sinks::UTF8;
use regex_automata::{Input, meta::Regex, util::syntax};
use tilth_core::Walk;
use tilth_core::program::source::{LineBlocks, MAX_LINE_LEN, OpenFile, STREAM_CHUNK, file_holds};

/// Content search using ripgrep crates. Literal by default, regex if `is_regex`.
pub fn search(
    pattern: &str,
    walk: Walk<'_>,
    is_regex: bool,
    context: Option<&Path>,
    full: bool,
) -> Result<SearchResult, Error> {
    let max_matches = match_cap(full);
    search_capped(pattern, walk, is_regex, context, max_matches, max_matches)
}

/// The display cap and the per-file collection bound are the same number in
/// production. They are separate parameters so a test can raise one without
/// the other and show that the bound leaves the displayed set untouched.
fn search_capped(
    pattern: &str,
    walk: Walk<'_>,
    is_regex: bool,
    context: Option<&Path>,
    max_matches: usize,
    per_file_cap: usize,
) -> Result<SearchResult, Error> {
    let escaped;
    let expression = if is_regex {
        pattern
    } else {
        escaped = regex_syntax::escape(pattern);
        &escaped
    };
    let invalid = |reason| Error::InvalidQuery {
        query: pattern.to_string(),
        reason: QueryFault::Syntax(reason),
    };
    let matcher = RegexMatcher::new(expression).map_err(|e| invalid(e.to_string()))?;
    let bounded = OnceLock::new();
    let matches_through = |input: Input<'_>| {
        bounded
            .get_or_init(|| {
                // Match the grep matcher syntax and limits, but permit an input span.
                Regex::builder()
                    .syntax(syntax::Config::new().utf8(false).nest_limit(250))
                    .configure(
                        Regex::config()
                            .utf8_empty(false)
                            .nfa_size_limit(Some(100 << 20)),
                    )
                    .build(expression)
                    .map_err(|e| e.to_string())
            })
            .as_ref()
            .is_ok_and(|regex| regex.is_match(input))
    };

    // One clock for the per-file bound and the final sort, so both rank by
    // the same scores.
    let now = std::time::SystemTime::now();
    // Each file offers only its own first `per_file_cap`. The first
    // `max_matches` of all are among them, since both follow one total
    // order, so the bound changes nothing displayed. It bounds the hits held
    // by files × cap, not by their number. It is decided inside one file, so
    // it does not depend on thread timing, as a shared count would.
    let keep_best = |hits: &mut Vec<Hit>| {
        rank::retain_top_k(hits, pattern, walk.scope, context, now, per_file_cap);
    };
    let files = tilth_core::program::walk::walker(walk)?.collect(|| {
        let mut blocks = LineBlocks::new();
        let (matcher, matches_through, keep_best) = (&matcher, &matches_through, &keep_best);
        move |path: &Path| {
            ControlFlow::Continue(hits_in_file(
                path,
                matcher,
                matches_through,
                &mut blocks,
                keep_best,
            ))
        }
    });
    if let Some(Err(reason)) = bounded.get() {
        return Err(invalid(reason.clone()));
    }

    let (mut matches, mut places) = (Vec::new(), Vec::new());
    let mut past_line_bound = Vec::new();
    for (file, found) in files {
        if found.is_past_line_bound {
            past_line_bound.push(file.path().to_path_buf());
        }
        if !found.lines.is_empty() {
            matches.extend(found.best);
            places.push(FileMatches {
                path: file.into_path(),
                lines: found.lines,
            });
        }
    }
    let total = FileMatches::total(&places);
    rank::sort(&mut matches, pattern, walk.scope, context, now);
    matches.truncate(max_matches);

    Ok(SearchResult {
        query: pattern.to_string(),
        scope: walk.scope.to_path_buf(),
        searched: walk.searched().to_path_buf(),
        matches,
        places: places.into(),
        total_found: total,
        definitions: 0,
        candidates: 0,
        usages: total,
        usages_are: UsagesAre::Text,
        facet_totals: FacetTotals::default(),
        skipped: Skipped::default(),
        past_line_bound,
        held: vec![pattern.to_string()],
        other_owners: Vec::new(),
        hits: matcher,
    })
}

/// What a text search finds in one file.
struct FileHits {
    /// The hits `keep_best` kept.
    best: Vec<Hit>,
    /// The line of every hit.
    lines: Vec<u32>,
    /// See [`hit_past_bound`].
    is_past_line_bound: bool,
}

/// The hits of `matcher` in the file at `path`, read through `blocks`, if it
/// has any. `keep_best` drops the hits not worth holding.
fn hits_in_file(
    path: &Path,
    matcher: &RegexMatcher,
    matches_through: impl Fn(Input<'_>) -> bool,
    blocks: &mut LineBlocks,
    keep_best: impl Fn(&mut Vec<Hit>),
) -> Option<FileHits> {
    let mut file = OpenFile::open(path).ok()??;
    let reader = file.reader().ok()?;
    let (file_lines, mtime) = file_metadata(path);

    let mut best = Vec::new();
    let mut lines = Vec::new();
    let mut searcher = Searcher::new();

    // Whole lines still go to the searcher in blocks. A cut line is searched
    // separately so assertions can see what follows the bound.
    let _ = blocks.read_with_context(reader, |lines_before, text, bound| {
        let mut record = |line_num, line: &str, cut| {
            lines.push(line_num);
            let mut hit = Hit::new(path, line_num, line, file_lines, mtime, HitKind::Usage);
            hit.cut = cut;
            best.push(hit);
        };
        if let Some(end) = bound {
            if matches_through(Input::new(text).span(0..end)) {
                record(
                    (lines_before + 1) as u32,
                    &text[..text.floor_char_boundary(end)],
                    true,
                );
            }
        } else {
            let _ = searcher.search_slice(
                matcher,
                text.as_bytes(),
                UTF8(|line_num, line| {
                    record((lines_before as u64 + line_num) as u32, line, false);
                    Ok(true)
                }),
            );
        }
        // After each block, so one file holds at most a block's hits.
        keep_best(&mut best);
        ControlFlow::Continue(())
    });
    let is_past_line_bound = blocks.cut_a_line() && hit_past_bound(path, matcher);
    (is_past_line_bound || !lines.is_empty()).then_some(FileHits {
        best,
        lines,
        is_past_line_bound,
    })
}

/// Whether the file at `path` holds a hit of `hits` that ends more than
/// `MAX_LINE_LEN` bytes into its line, past the part the line search reads.
/// The file streams through a window of two chunks, and the check stops at
/// the first such hit, so it costs at most one more read of the file, in
/// bounded memory. A hit up to one chunk (64 KB) long is judged whole.
fn hit_past_bound(path: &Path, hits: &RegexMatcher) -> bool {
    const _: () = assert!(
        3 * STREAM_CHUNK < MAX_LINE_LEN,
        "a window is shorter than a line's bound"
    );
    // Only a hit on the line a window starts in can end past the bound. That
    // line starts one past the last line break before the window.
    let mut breaks = Vec::new();
    let mut line_start = 0;
    file_holds(path, STREAM_CHUNK, |window, from, offset| {
        if let Some(&at) = breaks.iter().rev().find(|&&at| at < offset) {
            line_start = at + 1;
        }
        breaks.clear();
        breaks.extend(memchr::memchr_iter(b'\n', window).map(|at| offset + at));
        let line_end = breaks.first().map_or(window.len(), |at| at - offset);
        // The line ends before its break, so no hit crosses into the next.
        let mut past = None;
        let _ = hits.find_iter_at(&window[..line_end], from, |hit| {
            if offset + hit.end() - line_start > MAX_LINE_LEN {
                past = Some(hit.start()..hit.end());
            }
            past.is_none()
        });
        past
    })
}

#[cfg(test)]
mod completeness_tests {
    use super::*;
    use std::fmt::Write;
    use tilth_core::WalkConfig;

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
                let name = m.path.file_name().unwrap().to_str().unwrap().to_owned();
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
        use tilth_core::program::source::MAX_LINE_LEN;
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
        assert!(result.skipped.is_empty(), "{:?}", result.skipped);
    }

    #[test]
    fn regex_end_anchor_uses_the_real_line_end() {
        let d = tempfile::tempdir().unwrap();
        let pad = "a".repeat(MAX_LINE_LEN - "edge".len());
        let body = format!("{pad}edgex\n{pad}edge\nedge\nsecond line\n");
        std::fs::write(d.path().join("edge.txt"), body).unwrap();

        let walk = Walk::new(d.path(), WalkConfig::default());
        let result = search(r"edge$|second line", walk, true, None, false).unwrap();
        let mut found: Vec<_> = result.matches.iter().map(|m| (m.line, m.cut)).collect();
        found.sort_unstable();
        assert_eq!(result.total_found, 3);
        assert_eq!(found, [(2, false), (3, false), (4, false)]);
        assert_eq!(result.past_line_bound, [] as [std::path::PathBuf; 0]);
    }

    #[test]
    fn regex_word_boundary_uses_the_character_past_the_cut() {
        let d = tempfile::tempdir().unwrap();
        let pad = "a".repeat(MAX_LINE_LEN - "edge".len());
        let short = &pad[1..];
        let body = format!("{pad}edgex\n{pad}edgeé\n{pad}edge.\n{short}edgeé\n{pad}edge\n");
        std::fs::write(d.path().join("edge.txt"), body).unwrap();

        for (pattern, expected) in [
            (r"edge\b", vec![(3, true), (5, false)]),
            (r"edge\B", vec![(1, true), (2, true), (4, true)]),
        ] {
            let walk = Walk::new(d.path(), WalkConfig::default());
            let result = search(pattern, walk, true, None, false).unwrap();
            let mut found: Vec<_> = result.matches.iter().map(|m| (m.line, m.cut)).collect();
            found.sort_unstable();
            assert_eq!(result.total_found, expected.len(), "{pattern}");
            assert_eq!(found, expected, "{pattern}");
            assert!(result.past_line_bound.is_empty(), "{pattern}");
        }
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
    /// however many hits it holds: the 4 MB file holds half a million. One
    /// longer than the line bound is named for its hits past the bound.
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
            let named: Vec<_> = result
                .past_line_bound
                .iter()
                .map(|p| p.file_name().unwrap().to_str().unwrap())
                .collect();
            assert_eq!(named, ["4m.js", "600k.js"], "{pattern}");
        }
    }

    /// A search reads a line up to `MAX_LINE_LEN`. A file whose only hit
    /// lies past that bound on a line has no match, so the result names it
    /// as holding the query; a file that holds no hit anywhere is not named.
    #[test]
    fn a_hit_past_the_line_bound_names_its_file() {
        use tilth_core::program::source::MAX_LINE_LEN;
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
                result.past_line_bound,
                std::slice::from_ref(&past),
                "{pattern}"
            );
        }
    }

    /// The matched lines and the files named for a hit past the line bound,
    /// by file name, after a search of `dir` for `pattern`.
    fn lines_and_named(
        dir: &Path,
        pattern: &str,
        is_regex: bool,
    ) -> (Vec<(String, u32)>, Vec<String>) {
        let name = |p: &Path| p.file_name().unwrap().to_str().unwrap().to_string();
        let result = search(
            pattern,
            Walk::new(dir, WalkConfig::default()),
            is_regex,
            None,
            false,
        )
        .unwrap();
        let mut lines: Vec<_> = result
            .matches
            .iter()
            .map(|m| (name(&m.path), m.line))
            .collect();
        lines.sort();
        let named = result.past_line_bound.iter().map(|p| name(p)).collect();
        (lines, named)
    }

    /// A regex hit that spans a line break is no hit on any line, so a long
    /// line before or after it does not get the file named.
    #[test]
    fn a_regex_hit_across_a_line_break_is_not_past_the_bound() {
        let d = tempfile::tempdir().unwrap();
        let pad = "x".repeat(700_000);
        std::fs::write(d.path().join("f.js"), format!("foo\nbar\n{pad}\n")).unwrap();
        std::fs::write(d.path().join("g.js"), format!("{pad}foo\nbar\n")).unwrap();
        assert_eq!(
            lines_and_named(d.path(), r"foo\s+bar", true),
            (Vec::new(), Vec::new())
        );
    }

    /// A file is named when a hit on one of its lines ends past the line
    /// bound, whether or not it has matches before the bound; a hit that
    /// ends before the bound of a line that starts deep in the file is a
    /// match and no more.
    #[test]
    fn a_file_is_named_when_a_hit_ends_past_the_line_bound() {
        use tilth_core::program::source::MAX_LINE_LEN;
        let d = tempfile::tempdir().unwrap();
        let pad = |len: usize| "y".repeat(len);
        let files = [
            (
                "both.js",
                format!("short needle_q\n{}needle_q\n", pad(3 * MAX_LINE_LEN)),
            ),
            (
                "before.js",
                format!(
                    "{}{}needle_q{}\n",
                    "short\n".repeat(1000),
                    pad(MAX_LINE_LEN - 20),
                    pad(MAX_LINE_LEN)
                ),
            ),
            (
                "crossing.js",
                format!("{}needle_q{}", pad(MAX_LINE_LEN - 4), pad(10)),
            ),
        ];
        for (name, text) in &files {
            std::fs::write(d.path().join(name), text).unwrap();
        }
        let both_lines = vec![("before.js".to_string(), 1001), ("both.js".to_string(), 1)];
        let named = vec!["both.js".to_string(), "crossing.js".to_string()];
        for (pattern, is_regex) in [("needle_q", false), (r"needle_\w", true)] {
            assert_eq!(
                lines_and_named(d.path(), pattern, is_regex),
                (both_lines.clone(), named.clone()),
                "{pattern}"
            );
        }
    }
}

//! The lines of a file that a read names, by their numbers or by a heading.

use std::io;
use std::ops::ControlFlow;
use std::path::Path;

use super::answer::{Block, Body, FileAnswer, Head, empty};
use super::headings::{resolve_heading, suggest_headings};
use super::open::{open_file, without_lines};
use super::stream::{LineCounter, stream};
use crate::error::{Error, SectionFault, path_error};
use tilth_core::LineRange;

/// One line range or heading of `path`: a directory lists, and an empty
/// file shows as empty, before the range is looked at.
pub(super) fn answer_section(path: &Path, range: &str, anchors: bool) -> Result<FileAnswer, Error> {
    without_lines(path)?.map_or_else(|| answer_ranges(path, &[range], anchors), Ok)
}

/// The line ranges or headings `ranges` of `path`.
pub(super) fn answer_ranges(
    path: &Path,
    ranges: &[&str],
    anchors: bool,
) -> Result<FileAnswer, Error> {
    Ok(match collect_blocks(path, ranges)? {
        Some((blocks, head)) => FileAnswer {
            head,
            body: Body::Ranges { blocks, anchors },
        },
        None => empty(path),
    })
}

/// The blocks of a section read, with the file's length and line count,
/// or `None` for an empty file and for a pipe, socket or device, which has
/// no fixed contents: both show as empty, whatever their well-formed
/// ranges.
fn collect_blocks(path: &Path, ranges: &[&str]) -> Result<Option<(Vec<Block>, Head)>, Error> {
    if ranges.is_empty() {
        return Err(Error::InvalidSection {
            section: String::new(),
            reason: SectionFault::Missing,
        });
    }
    let Some(mut file) = open_file(path)?.filter(|file| !file.is_empty()) else {
        // Nothing to select from, so every range shows as empty, but a
        // malformed one fails here as it does on any file.
        for range in ranges.iter().filter(|range| !range.starts_with('#')) {
            line_range(range)?;
        }
        return Ok(None);
    };

    // A heading anchor needs the text to find its lines. Line ranges do not,
    // so without one the file streams and is never held in memory.
    let text = if ranges.iter().any(|range| range.starts_with('#')) {
        Some(file.read_all().map_err(|e| path_error(path, e))?)
    } else {
        None
    };
    // Headings are found in the lossy text, as an outline reads them. A
    // byte that is not UTF-8 is no line break, so its lines are the file's.
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: a section shows the lines asked for, binary or not"
    )]
    let decoded = text.as_deref().map(String::from_utf8_lossy);
    let resolved: Vec<Result<LineRange, Error>> = ranges
        .iter()
        .map(|range| {
            decoded
                .as_deref()
                .map_or_else(|| line_range(range), |text| resolve_range(text, range))
        })
        .collect();

    let mut selector = LineSelector::new(&resolved);
    let lossy = match &text {
        Some(text) => stream(text, io::empty(), |chunk| selector.feed(chunk)),
        None => file
            .reader()
            .and_then(|reader| stream(&[], reader, |chunk| selector.feed(chunk))),
    }
    .map_err(|e| path_error(path, e))?;
    let (selected, total) = selector.finish();
    let file_lines = u32::try_from(total).unwrap_or(u32::MAX);

    let mut blocks: Vec<Block> = Vec::with_capacity(ranges.len());
    for ((range, resolved), selected) in ranges.iter().zip(resolved).zip(selected) {
        let asked = resolved?;
        // An end past the last line clamps to it.
        let last = asked.last().min(file_lines);
        let Some(lines) = LineRange::new(asked.first(), last) else {
            return Err(Error::InvalidSection {
                section: (*range).to_string(),
                reason: SectionFault::PastEnd { lines: total },
            });
        };
        #[expect(
            clippy::disallowed_methods,
            reason = "by design: a section shows the lines asked for, binary or not"
        )]
        let text = String::from_utf8_lossy(&selected).into_owned();
        blocks.push(Block { lines, text });
    }
    let head = Head {
        path: path.to_path_buf(),
        bytes: file.len(),
        lines: file_lines,
        lossy,
    };
    Ok(Some((blocks, head)))
}

/// Resolve a single range string (line range like "45-89", line number like
/// "45", or heading like "## Architecture") to its lines.
fn resolve_range(content: &str, range: &str) -> Result<LineRange, Error> {
    if range.starts_with('#') {
        resolve_heading(content, range).ok_or_else(|| Error::InvalidSection {
            section: range.to_string(),
            reason: SectionFault::NoHeading {
                closest: suggest_headings(content, range, 5),
            },
        })
    } else {
        line_range(range)
    }
}

/// A line range or line number, or the error that names the accepted forms.
fn line_range(range: &str) -> Result<LineRange, Error> {
    parse_range(range).ok_or_else(|| Error::InvalidSection {
        section: range.to_string(),
        reason: SectionFault::Malformed,
    })
}

/// Parse `"45-89"` into the lines 45 to 89, and one line number `"45"` into
/// that line. A number past any line a file has is taken for the largest.
fn parse_range(s: &str) -> Option<LineRange> {
    let line = |number: &str| {
        let number: usize = number.trim().parse().ok()?;
        Some(u32::try_from(number).unwrap_or(u32::MAX))
    };
    let (first, last) = s.split_once('-').unwrap_or((s, s));
    LineRange::new(line(first)?, line(last)?)
}

/// Slices the requested line ranges out of a file fed to it in order, in
/// pieces of any size: the whole text at once, or streamed chunks. Line
/// breaks are found with `memchr`, once each, and the ranges are looked at
/// only where one starts or ends: a stretch of lines between two such
/// points is copied at once to the ranges open over it, or, when none is,
/// only counted. Past the last requested line the rest of the file is only
/// counted, so the header can give the file's length. Each range is valid or
/// the error that rejected it; only valid ranges select, and with none valid
/// feeding stops at once.
struct LineSelector {
    /// The valid ranges no line has reached yet, as `(start, end, index)`,
    /// latest start first, so the next to open is the last.
    waiting: Vec<(usize, usize, usize)>,
    /// The ranges the current line is in, as `(end, index)`.
    open: Vec<(usize, usize)>,
    /// The last line any valid range asks for; 0 when none is valid.
    last: usize,
    /// The selected bytes, in the caller's range order.
    selected: Vec<Vec<u8>>,
    /// Counts the bytes taken so far, by the one line-count rule. The line
    /// the next byte belongs to is one past the breaks it has seen.
    counter: LineCounter,
}

impl LineSelector {
    fn new(ranges: &[Result<LineRange, Error>]) -> Self {
        let mut waiting: Vec<(usize, usize, usize)> = ranges
            .iter()
            .enumerate()
            .filter_map(|(index, range)| {
                let range = range.as_ref().ok()?;
                Some((range.first() as usize, range.last() as usize, index))
            })
            .collect();
        waiting.sort_unstable_by_key(|&(start, ..)| std::cmp::Reverse(start));
        let last = waiting.iter().map(|&(_, end, _)| end).max().unwrap_or(0);
        Self {
            waiting,
            open: Vec::new(),
            last,
            selected: vec![Vec::new(); ranges.len()],
            counter: LineCounter::default(),
        }
    }

    /// Take the next piece of the file. Breaks at once when no range is
    /// valid, since the read fails on the first invalid one.
    fn feed(&mut self, chunk: &[u8]) -> ControlFlow<()> {
        if self.last == 0 {
            return ControlFlow::Break(());
        }
        let mut breaks = memchr::memchr_iter(b'\n', chunk);
        let mut from = 0;
        loop {
            let line = self.counter.newlines() + 1;
            self.open.retain(|&(end, _)| end >= line);
            while let Some(&(start, end, index)) = self.waiting.last() {
                if start > line {
                    break;
                }
                self.open.push((end, index));
                self.waiting.pop();
            }
            if line > self.last {
                self.counter.feed(&chunk[from..]);
                return ControlFlow::Continue(());
            }
            // The next line at which a range opens or closes. A range may
            // end at `usize::MAX`, and no line reaches that.
            let next = self
                .open
                .iter()
                .map(|&(end, _)| end.saturating_add(1))
                .chain(self.waiting.last().map(|&(start, ..)| start))
                .min()
                .unwrap_or_else(|| self.last.saturating_add(1));
            let mut crossed = 0;
            let mut to = None;
            for at in breaks.by_ref() {
                crossed += 1;
                if line + crossed == next {
                    to = Some(at + 1);
                    break;
                }
            }
            let stretch = &chunk[from..to.unwrap_or(chunk.len())];
            for &(_, index) in &self.open {
                self.selected[index].extend_from_slice(stretch);
            }
            self.counter.feed_counted(stretch, crossed);
            match to {
                Some(to) => from = to,
                None => return ControlFlow::Continue(()),
            }
        }
    }

    /// The selected bytes per range, and the line count of what was fed:
    /// the file's own count once the whole file was.
    fn finish(self) -> (Vec<Vec<u8>>, usize) {
        (self.selected, self.counter.lines() as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format;
    use crate::read::print::empty_view;
    use crate::read::stream::count_lines;
    use crate::read::tests::{
        header_of, latin1_markdown, lines, read_ranges, read_ranges_with_budget, read_section,
    };
    use crate::types::estimate_tokens;
    use std::fmt::Write as _;
    use std::io::Read;
    use tilth_core::program::cache::OutlineCache;
    use tilth_core::program::shown;
    use tilth_core::program::source::{STREAM_CHUNK, read_chunks};

    #[test]
    fn read_ranges_single_matches_legacy_section() {
        // One range produces no `─── lines X-Y ───` delimiter — output is
        // identical in shape to the pre-multi-section read.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "alpha\nbeta\ngamma\ndelta\nepsilon\n").unwrap();
        let out = read_ranges(&path, &["2-3"], false).unwrap();
        assert!(out.contains("[section]"), "expected section header: {out}");
        assert!(
            !out.contains("─── lines"),
            "single range must not emit delimiter: {out}"
        );
        assert!(out.contains("2  beta"), "expected line 2: {out}");
        assert!(out.contains("3  gamma"), "expected line 3: {out}");
    }

    #[test]
    fn read_ranges_disjoint_two_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\n").unwrap();
        let out = read_ranges(&path, &["1-2", "6-7"], false).unwrap();
        assert!(out.contains("─── lines 1-2 ───"), "first delimiter: {out}");
        assert!(out.contains("─── lines 6-7 ───"), "second delimiter: {out}");
        assert!(
            out.contains("1  l1") && out.contains("7  l7"),
            "content: {out}"
        );
        // The header counts the sections, of the file's lines.
        assert!(out.contains("(2 sections of 8 lines,"), "header: {out}");
    }

    #[test]
    fn read_ranges_preserves_user_order() {
        // Out-of-order ranges are NOT sorted — emit verbatim.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "a\nb\nc\nd\ne\nf\n").unwrap();
        let out = read_ranges(&path, &["5-6", "1-2"], false).unwrap();
        let later = out.find("─── lines 5-6 ───").unwrap();
        let earlier = out.find("─── lines 1-2 ───").unwrap();
        assert!(
            later < earlier,
            "5-6 must appear before 1-2 (user order): {out}"
        );
    }

    #[test]
    fn read_ranges_overlap_is_emitted_verbatim() {
        // Overlap is honored — duplicated content, no coalescing.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "x1\nx2\nx3\nx4\nx5\n").unwrap();
        let out = read_ranges(&path, &["1-3", "2-4"], false).unwrap();
        assert!(out.contains("─── lines 1-3 ───"), "first block: {out}");
        assert!(out.contains("─── lines 2-4 ───"), "second block: {out}");
        // line 2 ("x2") appears in both blocks
        let occurrences = out.matches("  x2\n").count();
        assert_eq!(
            occurrences, 2,
            "expected x2 to appear twice (overlap): {out}"
        );
    }

    #[test]
    fn read_ranges_mixed_line_and_heading() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.md");
        std::fs::write(
            &path,
            "# Top\nintro line\n## Foo\nfoo body\n## Bar\nbar body\n",
        )
        .unwrap();
        let out = read_ranges(&path, &["1-2", "## Bar"], false).unwrap();
        assert!(
            out.contains("─── lines 1-2 ───"),
            "line-range delimiter: {out}"
        );
        // "## Bar" lives at lines 5-6 in this fixture
        assert!(
            out.contains("─── lines 5-6 ───"),
            "heading-resolved delimiter: {out}"
        );
        assert!(
            out.contains("intro line") && out.contains("bar body"),
            "content: {out}"
        );
    }

    #[test]
    fn read_ranges_invalid_second_range_fails_whole_call() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let err = read_ranges(&path, &["1-2", "not-a-range"], false).unwrap_err();
        assert!(
            matches!(err, Error::InvalidSection { .. }),
            "expected InvalidSection, got: {err:?}"
        );
    }

    #[test]
    fn read_ranges_empty_input_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "a\nb\n").unwrap();
        let err = read_ranges(&path, &[], false).unwrap_err();
        assert!(
            matches!(err, Error::InvalidSection { .. }),
            "expected InvalidSection for empty input, got: {err:?}"
        );
    }

    /// A section of one number, `"3"`, was refused, and the error called it
    /// a query. It is the one line `3-3` now, for `section` (and the CLI's
    /// `--section`, the same parser) and for an entry of `sections`; a
    /// section that is neither a range, a number nor a heading is an
    /// `InvalidSection`, which names the argument.
    #[test]
    fn a_section_of_one_number_is_that_line() {
        assert_eq!(parse_range("3"), LineRange::new(3, 3));
        assert_eq!(parse_range(" 3 "), LineRange::new(3, 3));
        assert_eq!(parse_range("0"), None);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        std::fs::write(&path, "fn one() {}\nfn two() {}\nfn three() {}\n").unwrap();
        let cache = OutlineCache::new();
        let read = |section| read_section(&path, section, true, &cache);
        assert_eq!(read("3").unwrap(), read("3-3").unwrap());
        assert_eq!(
            read_ranges(&path, &["1", "3"], true).unwrap(),
            read_ranges(&path, &["1-1", "3-3"], true).unwrap()
        );
        for malformed in ["three", "0", "3-"] {
            assert!(
                matches!(read(malformed), Err(Error::InvalidSection { ref section, .. }) if section == malformed),
                "{malformed}: {:?}",
                read(malformed)
            );
        }
    }

    #[test]
    fn read_ranges_edit_mode_emits_hashlines_per_block() {
        // Edit-mode output must be hashlined inside every block, not just the first.
        // Hashline format is `<line>:<3hex>|<content>`.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "alpha\nbeta\ngamma\ndelta\nepsilon\nzeta\n").unwrap();
        let out = read_ranges(&path, &["1-2", "5-6"], true).unwrap();
        // Both delimiters present
        assert!(out.contains("─── lines 1-2 ───"), "first delimiter: {out}");
        assert!(out.contains("─── lines 5-6 ───"), "second delimiter: {out}");
        // Hashline anchors present for at least one line in each block (the
        // exact hash depends on FNV-1a so just check the `<n>:<hex>|` shape).
        let line_one_match = out
            .lines()
            .any(|l| l.starts_with("1:") && l.contains("|alpha"));
        let line_six_match = out
            .lines()
            .any(|l| l.starts_with("6:") && l.contains("|zeta"));
        assert!(line_one_match, "expected hashline for line 1: {out}");
        assert!(line_six_match, "expected hashline for line 6: {out}");
    }

    /// A section read's header says which lines it shows and how many the
    /// file has. It used to give the count of the lines shown alone, as
    /// `(2 lines, ...)`, which reads as the file's length. A range past
    /// the end shows the lines up to it, and a one-line range one line.
    #[test]
    fn a_section_header_names_its_lines_and_the_files_length() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("five.txt");
        std::fs::write(&path, "a\nb\nc\nd\ne\n").unwrap();
        // The token estimate is of the lines shown: "b\nc\n" is 4 bytes.
        let out = read_ranges(&path, &["2-3"], false).unwrap();
        assert_eq!(
            header_of(&out),
            format!(
                "# {} (lines 2-3 of 5, ~{} token) [section]",
                shown::path(&path),
                estimate_tokens(4)
            )
        );
        for (range, said) in [("4-100", "lines 4-5 of 5"), ("3-3", "line 3 of 5")] {
            let out = read_ranges(&path, &[range], false).unwrap();
            assert!(
                header_of(&out).contains(&format!(" ({said}, ~")),
                "{range}: {out}"
            );
        }
        // The single `section` of tilth_read and its budgeted form agree.
        let cache = OutlineCache::new();
        let single = read_section(&path, "2-3", false, &cache).unwrap();
        assert!(
            header_of(&single).contains(" (lines 2-3 of 5, ~"),
            "{single}"
        );
        let budgeted = read_ranges_with_budget(&path, &["2-3"], false, 1000).unwrap();
        assert_eq!(header_of(&budgeted), header_of(&single));
    }

    /// Several ranges: the header counts them, of the file's lines, and
    /// each range's own delimiter says which lines it is.
    #[test]
    fn a_header_of_several_sections_counts_them_of_the_files_length() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("twenty.txt");
        let mut text = String::new();
        for i in 1..=20 {
            writeln!(text, "line {i}").unwrap();
        }
        std::fs::write(&path, &text).unwrap();
        for out in [
            read_ranges(&path, &["2-3", "7-9", "15-15"], false).unwrap(),
            read_ranges_with_budget(&path, &["2-3", "7-9", "15-15"], false, 1000).unwrap(),
        ] {
            assert!(
                header_of(&out).contains(" (3 sections of 20 lines, ~"),
                "{out}"
            );
            assert!(out.contains("─── lines 7-9 ───"), "{out}");
        }
    }

    /// A heading section names the lines the heading spans, of the file's.
    #[test]
    fn a_heading_section_header_names_its_lines_and_the_files_length() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.md");
        std::fs::write(
            &path,
            "# Doc\n\nintro\n\n## Title\n\nbody\n\n## Next\n\nmore\n",
        )
        .unwrap();
        let out = read_ranges(&path, &["## Title"], false).unwrap();
        assert!(header_of(&out).contains(" (lines 5-8 of 11, ~"), "{out}");
    }

    /// A heading section of a markdown file that is not UTF-8 resolves,
    /// and a heading it misses gets its closest matches (#306).
    #[test]
    fn a_heading_resolves_in_a_file_that_is_not_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        std::fs::write(&path, latin1_markdown(2)).unwrap();
        let out = read_ranges(&path, &["## Two"], false).unwrap();
        assert!(out.ends_with("5  ## Two\n6  last\n"), "{out}");

        let err = read_ranges(&path, &["## Twoo"], false).unwrap_err();
        assert!(
            err.to_string().contains("Closest matches:\n  ## Two"),
            "{err}"
        );
    }

    /// A section read of an empty file shows it as empty, whatever its
    /// well-formed ranges, as a single `section` of it always did.
    #[test]
    fn a_section_read_of_an_empty_file_shows_it_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.md");
        std::fs::write(&path, "").unwrap();
        let shapes: [&[&str]; 4] = [
            &["1-2"],
            &["1-2", "4-5"],
            &["## Heading"],
            &["## Heading", "3-4"],
        ];
        for ranges in shapes {
            assert_eq!(
                read_ranges(&path, ranges, false).unwrap(),
                empty_view(&path),
                "{ranges:?}"
            );
            assert_eq!(
                read_ranges_with_budget(&path, ranges, false, 100).unwrap(),
                empty_view(&path),
                "{ranges:?}"
            );
        }
        // A single `section` of an empty file shows it as empty before
        // looking at the range, malformed or not.
        let cache = OutlineCache::new();
        for range in ["1-2", "x-y"] {
            let single = read_section(&path, range, false, &cache).unwrap();
            assert_eq!(single, empty_view(&path), "{range}");
        }
    }

    /// A malformed line range fails a section read of an empty file, of a
    /// pipe and of a device, as it fails one of any other file: the first
    /// malformed range, with the forms a section accepts.
    #[cfg(unix)]
    #[test]
    fn a_malformed_range_fails_even_where_there_is_nothing_to_select() {
        use tilth_core::program::test_readers::{make_pipe, unless_blocked_on};
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty.md");
        std::fs::write(&empty, "").unwrap();
        let pipe = dir.path().join("pipe");
        make_pipe(&pipe);
        let expected = "invalid section \"abc\": expected a line range \"start-end\" \
                        (e.g. \"45-89\"), a line number (e.g. \"45\") or a heading \
                        (e.g. \"## Architecture\")";
        let shapes: [&[&str]; 4] = [
            &["abc"],
            &["abc", "0-5"],
            &["1-2", "abc"],
            &["## Heading", "abc", "5-4"],
        ];
        for path in [empty.as_path(), pipe.as_path(), Path::new("/dev/null")] {
            for ranges in shapes {
                let errors = unless_blocked_on(&pipe, || {
                    [
                        read_ranges(path, ranges, false),
                        read_ranges_with_budget(path, ranges, false, 100),
                    ]
                    .map(|read| read.unwrap_err().to_string())
                })
                .expect("a read blocked on the pipe");
                assert_eq!(errors, [expected, expected], "{path:?} {ranges:?}");
            }
        }
    }

    /// Line ranges are read by streaming the file. The slices must be the
    /// file's own lines, in the order asked, overlapping ranges included,
    /// with a final line that has no newline kept as it is.
    #[test]
    fn streamed_line_ranges_return_the_files_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("five.txt");
        std::fs::write(&path, "one\ntwo\nthree\nfour\nfive").unwrap();

        let out = read_ranges(&path, &["4-9", "2-3", "3-4"], false).unwrap();
        let bodies: Vec<&str> = out.split("─── lines").skip(1).map(str::trim_end).collect();
        assert_eq!(bodies.len(), 3, "{out}");
        assert!(
            bodies[0].contains("4  four") && bodies[0].contains("5  five"),
            "{out}"
        );
        assert!(
            bodies[1].contains("2  two") && bodies[1].contains("3  three"),
            "{out}"
        );
        assert!(
            bodies[2].contains("3  three") && bodies[2].contains("4  four"),
            "{out}"
        );
        assert!(
            !bodies[1].contains("four"),
            "a range keeps only its own lines: {out}"
        );

        let err = read_ranges(&path, &["2-3", "x-y"], false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("x-y") && err.contains("start-end"), "{err}");
        let err = read_ranges(&path, &["6-7", "x-y"], false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("6-7") && err.contains("5 lines"),
            "the first bad range is named: {err}"
        );
    }

    /// A section that starts past the last line used to succeed with an empty
    /// body. It is an error that names the file's length.
    #[test]
    fn section_past_the_end_is_an_error_naming_the_length() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("two.txt");
        std::fs::write(&path, "alpha\nbeta\n").unwrap();
        let err = read_ranges(&path, &["3-100"], false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("3-100") && err.contains("2 lines"),
            "error must name the range and the length: {err}"
        );
        // An end past EOF still clamps to the last line.
        let out = read_ranges(&path, &["2-100"], false).unwrap();
        assert!(
            out.contains("(line 2 of 2,") && out.contains("2  beta"),
            "{out}"
        );
    }

    /// A range may end at the largest number there is. Its end clamps to
    /// the last line, as any end past it does, and the next range still
    /// selects its own lines.
    #[test]
    fn a_range_ending_at_the_largest_number_clamps_to_the_last_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("twenty.txt");
        let mut text = String::new();
        for i in 1..=20 {
            writeln!(text, "line {i}").unwrap();
        }
        std::fs::write(&path, &text).unwrap();
        let out = read_ranges(&path, &["1-18446744073709551615", "5-6"], false).unwrap();
        let header = format::section_header(
            &path,
            (text.len() + 14) as u64,
            &[lines(1, 20), lines(5, 6)],
            20,
        );
        let expected = format!(
            "{header}\n\n─── lines 1-20 ───\n{}\n\n─── lines 5-6 ───\n{}",
            format::number_lines(&text, 1),
            format::number_lines("line 5\nline 6\n", 5),
        );
        assert_eq!(out, expected);
    }

    /// Run a [`LineSelector`] over `reader` the way `collect_blocks` streams.
    fn select(reader: impl Read, ranges: &[Result<LineRange, Error>]) -> (Vec<Vec<u8>>, usize) {
        let mut selector = LineSelector::new(ranges);
        let mut buf = vec![0u8; STREAM_CHUNK];
        read_chunks(reader, &mut buf, |chunk| selector.feed(chunk)).unwrap();
        selector.finish()
    }

    /// A range read counts the lines past its last requested one, so its
    /// header can give the file's length; it used to stop there, and the
    /// count was the last requested line's. Lines arriving one byte at a
    /// time count the same.
    #[test]
    fn a_range_read_counts_the_lines_after_the_last_requested_line() {
        use tilth_core::program::test_readers::OneByte;
        let text = b"a\nb\nc\nd\ne";
        let (selected, total) = select(&text[..], &[Ok(lines(2, 3))]);
        assert_eq!(selected[0], b"b\nc\n");
        assert_eq!(total, 5);
        assert_eq!(select(OneByte(text), &[Ok(lines(2, 3))]), (selected, total));
    }

    /// With no valid range, the read fails on the first invalid one, so
    /// nothing past the first piece is read. The reader fails if it is read
    /// again after its one chunk, so a result at all proves it was not.
    #[test]
    fn a_range_read_with_no_valid_range_stops_at_once() {
        use tilth_core::program::test_readers::ThenFail;
        let invalid = Error::InvalidSection {
            section: "x".into(),
            reason: SectionFault::Malformed,
        };
        let (selected, total) = select(ThenFail::new(b"a\nb\n"), &[Err(invalid)]);
        assert_eq!(selected, [Vec::<u8>::new()]);
        assert_eq!(total, 0);
    }

    /// Lines that arrive split across reads are sliced the same as from one
    /// buffer, and the count matches `count_lines`, a final line with no
    /// newline included.
    #[test]
    fn a_range_read_is_the_same_one_byte_at_a_time() {
        use tilth_core::program::test_readers::OneByte;
        let text = b"one\ntwo\n\nfour\nfive";
        let ranges = [Ok(lines(2, 4)), Ok(lines(5, 9)), Ok(lines(1, 1))];
        let mut whole = LineSelector::new(&ranges);
        let _ = whole.feed(text);
        let (whole, whole_total) = whole.finish();
        let (split, split_total) = select(OneByte(text), &ranges);
        assert_eq!(whole, split);
        assert_eq!(whole_total, split_total);
        assert_eq!(split_total, count_lines(text) as usize);
        assert_eq!(split[0], b"two\n\nfour\n");
        assert_eq!(split[1], b"five");
        assert_eq!(split[2], b"one\n");
    }

    /// The spec for [`LineSelector`]: the lines `range` of `text`, sliced
    /// by line offsets the way the mapped read did.
    fn sliced(text: &[u8], range: LineRange) -> Vec<u8> {
        let mut offsets = vec![0];
        offsets.extend(memchr::memchr_iter(b'\n', text).map(|at| at + 1));
        let total = count_lines(text) as usize;
        let end = total.min(range.last() as usize);
        let to = offsets.get(end).copied().unwrap_or(text.len());
        text[offsets[range.first() as usize - 1]..to].to_vec()
    }

    /// Ranges in any order, overlapping, repeated, one line long, running
    /// past the end, select what slicing by line offsets selects, in the
    /// caller's order, whatever the size of the pieces the file arrives in.
    #[test]
    fn many_ranges_select_what_slicing_selects() {
        let text = b"one\ntwo\r\n\nfour\nfive\nsix\nseven\neight\nnine\nten";
        let total = count_lines(text) as usize;
        let ranges = [
            (7, 9),
            (1, 3),
            (2, 2),
            (1, 3),
            (9, 40),
            (4, 7),
            (10, 10),
            (3, 8),
        ]
        .map(|(first, last)| lines(first, last));
        let wrapped = ranges.map(Ok);
        for piece in [1, 2, 3, 7, text.len()] {
            let mut selector = LineSelector::new(&wrapped);
            for chunk in text.chunks(piece) {
                if selector.feed(chunk).is_break() {
                    break;
                }
            }
            let (selected, count) = selector.finish();
            assert_eq!(count, total, "piece {piece}");
            for (range, got) in ranges.into_iter().zip(&selected) {
                assert_eq!(got, &sliced(text, range), "{range:?}, piece {piece}");
            }
        }
    }
}

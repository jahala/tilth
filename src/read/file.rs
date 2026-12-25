//! One file as it shows whole, or as its outline: which of the two, and how
//! much of the file that takes to read.

use std::io::{self, Read};
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;

use super::answer::{Body, FileAnswer, Outlined, Whole, answered, empty};
use super::ends::EndsCollector;
use super::open::{open_file, without_lines};
use super::outline::{self, FileOutline};
use super::size::{is_large, outline_saves_enough};
use super::stream::{LineCounter, count_lines, invalid_utf8, stream};
use crate::error::{Error, path_error};
use crate::format;
use crate::types::{ViewMode, estimate_tokens};
use tilth_core::program::cache::OutlineCache;
use tilth_core::program::detection;
use tilth_core::program::source::{OpenFile, is_binary, strip_bom, strip_bom_bytes};
use tilth_core::{FileType, detect_file_type, detect_file_type_with_content};

/// Read `path` once, into what its view needs.
///
/// `full_cap` asks for the whole file when it is at most that many bytes
/// ([`Config::full_size_cap`](crate::config::Config::full_size_cap)); a
/// file over the cap gets its outline under a banner instead. `None` lets
/// the smart view choose. `anchors` prefixes each line of a file shown whole
/// with its hash anchor.
pub(super) fn answer_file(
    path: &Path,
    full_cap: Option<u64>,
    anchors: bool,
    cache: &OutlineCache,
) -> Result<FileAnswer, Error> {
    if let Some(answer) = without_lines(path)? {
        return Ok(answer);
    }
    // From here on, everything describes the file this handle reads, its
    // size and its emptiness too, even if a rename replaced the path after
    // it was looked at.
    let Some(file) = open_file(path)? else {
        return Ok(empty(path));
    };
    let asked = Asked {
        path,
        full_cap,
        anchors,
        cache,
    };
    asked.answer(file).map_err(|e| path_error(path, e))
}

/// The arguments of [`answer_file`], which every step of it reads.
struct Asked<'a> {
    path: &'a Path,
    full_cap: Option<u64>,
    anchors: bool,
    cache: &'a OutlineCache,
}

impl Asked<'_> {
    /// What `file`, which holds bytes, shows. It takes up to three steps, each
    /// for the files the one before leaves: a file shown by its header, one
    /// shown by its first and last lines, and one read whole.
    fn answer(&self, mut file: OpenFile) -> io::Result<FileAnswer> {
        let byte_len = file.len();
        let mut reader = file.reader()?;
        let head = detection::read_head(&mut reader)?;
        if let Some(answer) = self.by_header(byte_len, &head, &mut reader)? {
            return Ok(answer);
        }
        let bytes = match self.by_ends(byte_len, &head, &mut reader)? {
            ByEnds::Answer(answer) => return Ok(answer),
            ByEnds::Whole(bytes) => bytes,
            ByEnds::Unread => file.read_all()?,
        };
        Ok(self.by_text(bytes))
    }

    /// The answer of a binary, generated or minified file of `byte_len` bytes,
    /// which shows its header alone; `None` for any other. `head` is the start
    /// of the file and `rest` reads on from there.
    ///
    /// The checks look only at the head, so a file they settle costs that small
    /// read and a streamed line count: a multi-gigabyte binary or bundle is
    /// never held in memory.
    fn by_header(
        &self,
        byte_len: u64,
        head: &[u8],
        rest: impl Read,
    ) -> io::Result<Option<FileAnswer>> {
        if is_binary(head) {
            return Ok(Some(binary(self.path, byte_len)));
        }
        let name = self.path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let generated =
            detection::is_generated_by_name(name) || detection::is_generated_by_content(head);
        let dense = byte_len >= detection::MINIFIED_CHECK_THRESHOLD
            && detection::is_minified_by_content(head);
        let mode = if generated {
            ViewMode::Generated
        } else if dense || detection::is_minified_by_name(name) {
            ViewMode::Minified
        } else {
            return Ok(None);
        };
        let mut counter = LineCounter::default();
        let lossy = stream(head, rest, |chunk| {
            counter.feed(chunk);
            ControlFlow::Continue(())
        })?;
        let answer = answered(self.path, byte_len, counter.lines(), Body::Bare(mode));
        Ok(Some(answer.decoded(lossy)))
    }

    /// The answer of a log, CSV or unknown-type file that gets its outline,
    /// which shows only its first and last lines and its line count. It streams
    /// into them, so however large it is, only the lines shown are held. `head`
    /// and `rest` are those of [`by_header`](Self::by_header).
    fn by_ends(&self, byte_len: u64, head: &[u8], rest: impl Read) -> io::Result<ByEnds> {
        let view = match outline::View::of(self.path, detect_file_type(self.path)) {
            outline::View::Ends(view) if self.is_outlined(byte_len) => view,
            _ => return Ok(ByEnds::Unread),
        };

        // The views see the text without its byte-order mark.
        let (mark, unmarked) = head.split_at(head.len() - strip_bom_bytes(head).len());
        let mut collector = EndsCollector::new(view.shape());
        let lossy = stream(unmarked, rest, |chunk| {
            collector.feed(chunk);
            ControlFlow::Continue(())
        })?;
        let ends = match collector.finish().into_whole() {
            Ok(mut text) => {
                text.splice(..0, mark.iter().copied());
                return Ok(ByEnds::Whole(text));
            }
            Err(ends) => ends,
        };

        // The mark holds no line break, and this file has more lines than the
        // view shows, so the count without it is the file's.
        let line_count = u32::try_from(ends.total()).unwrap_or(u32::MAX);
        let outline = view.generate(&ends, self.is_capped(byte_len));
        let saves_enough = outline_saves_enough(&outline, estimate_tokens(byte_len));
        let outline = FileOutline::Text(outline.into());
        let body = match self.full_cap {
            Some(cap) => Body::OverCap { cap, outline },
            None if saves_enough => Body::Large {
                outline: Outlined {
                    outline,
                    mode: ViewMode::Outline,
                },
                whole: None,
            },
            None => return Ok(ByEnds::Unread),
        };
        let answer = answered(self.path, byte_len, line_count, body);
        Ok(ByEnds::Answer(answer.decoded(lossy)))
    }

    /// The answer of a file whose bytes are all of `bytes`.
    fn by_text(&self, bytes: Vec<u8>) -> FileAnswer {
        let byte_len = bytes.len() as u64;
        let lossy = invalid_utf8(&bytes);
        // The head was not binary, so the bytes are text, unless the file was
        // rewritten since the head was read.
        let Some(text) = tilth_core::program::source::into_text(bytes) else {
            return binary(self.path, byte_len);
        };
        // Decoding leaves every line break where it was.
        let line_count = count_lines(text.as_bytes());
        let anchors = self.anchors;
        let whole = Whole { text, anchors };
        let body = if self.is_outlined(byte_len) {
            self.outlined(whole, byte_len)
        } else if self.full_cap.is_some() {
            Body::Whole(whole)
        } else {
            let outline = None;
            Body::Small { whole, outline }
        };
        answered(self.path, byte_len, line_count, body).decoded(lossy)
    }

    /// The outline of a file too large to show `whole`, by its file type.
    fn outlined(&self, whole: Whole, byte_len: u64) -> Body {
        let path = self.path;
        let file_type = detect_file_type_with_content(path, &whole.text);
        // The outline parses the file without its byte-order mark, as search
        // does; the full view prints the bytes as they are, because its hash
        // anchors must match what `tilth_write` reads from disk.
        let text = strip_bom(&whole.text);
        let code = declared(self.cache, path, file_type, text);
        let max_lines = outline::max_lines(self.is_capped(byte_len));
        let outline = FileOutline::of(path, file_type, text, max_lines, code, || {
            self.cache.text_outline(path, text, max_lines, |max_lines| {
                outline::generate(path, file_type, text, max_lines)
            })
        });
        match (self.full_cap, outline) {
            // The whole of a very large file would blow up the MCP client's
            // timeout and memory, so one without an outline shows its ends.
            (Some(cap), outline) => Body::OverCap {
                cap,
                outline: outline.unwrap_or_else(|| FileOutline::ends_of(text)),
            },
            (None, Some(outline)) => Body::Large {
                outline: Outlined::of(file_type, outline),
                whole: Some(whole),
            },
            (None, None) => Body::Unoutlined(whole),
        }
    }

    /// Whether a file of `byte_len` bytes is too large to show whole: over its
    /// cap in a full read, [`is_large`] in the smart view.
    fn is_outlined(&self, byte_len: u64) -> bool {
        self.full_cap
            .map_or_else(|| is_large(byte_len), |cap| byte_len > cap)
    }

    /// Whether a file's outline lists at most `outline::OUTLINE_CAP` entries:
    /// one a full read shows for a file over its cap, and that of a file over
    /// the size limit search and the parse cache skip.
    fn is_capped(&self, byte_len: u64) -> bool {
        self.full_cap.is_some() || byte_len > tilth_core::program::source::MAX_FILE_SIZE
    }
}

/// What streaming a file into its first and last lines settled.
enum ByEnds {
    Answer(FileAnswer),
    /// The file has no more lines than its view shows, so these are all its
    /// bytes, and it is shown as a file read whole.
    Whole(Vec<u8>),
    /// The file is still to be read whole: it is not shown by its ends, or
    /// they save too little (see [`outline_saves_enough`]).
    Unread,
}

/// The answer of a binary file.
fn binary(path: &Path, byte_len: u64) -> FileAnswer {
    let mime = format::mime_from_ext(path);
    answered(path, byte_len, 0, Body::Binary { mime })
}

impl FileAnswer {
    /// Gives a small file, which was read to show whole, the outline that
    /// shows where a budget does not hold it.
    pub(super) fn add_outline(&mut self, cache: &OutlineCache) {
        let Body::Small { whole, outline } = &mut self.body else {
            return;
        };
        let path = &self.head.path;
        let file_type = detect_file_type_with_content(path, &whole.text);
        let text = strip_bom(&whole.text);
        let code = declared(cache, path, file_type, text);
        *outline = FileOutline::of(path, file_type, text, usize::MAX, code, || {
            outline::generate(path, file_type, text, usize::MAX).into()
        })
        .map(|outline| Outlined::of(file_type, outline));
    }
}

/// What `text`, the file at `path`, declares, when it is code.
fn declared(
    cache: &OutlineCache,
    path: &Path,
    file_type: FileType,
    text: &str,
) -> Option<Arc<tilth_core::Outline>> {
    match file_type {
        FileType::Code(lang) => cache.outline(path, text, lang),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anchor::{Anchor, anchored};
    use crate::read::answer::Head;
    use crate::read::size::TOKEN_THRESHOLD;
    use crate::read::tests::{full_cap, read_whole};
    use crate::read::{View, print};
    use std::fmt::Write as _;
    use std::fs;

    /// Over its cap, `full=true` gives the outline and a warning. The cap is
    /// a parameter, so the file only has to be bigger than a small one.
    #[test]
    fn full_true_size_cap_returns_outline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.rs");
        let src = "pub fn func_0() { println!(\"hello\"); }\n\npub fn func_1() {}\n";
        std::fs::write(&path, src).unwrap();
        let cap = 40;
        assert!(src.len() > cap);

        let cache = OutlineCache::new();
        let result = read_whole(
            &path,
            View::Full {
                cap: cap as u64,
                anchors: false,
            },
            None,
            &cache,
        )
        .unwrap();

        assert!(
            result.contains("full read skipped"),
            "expected size cap warning, got: {result}"
        );
        assert!(
            result.contains("func_0") && result.contains("func_1"),
            "expected outline content in output: {result}"
        );
        let under = read_whole(
            &path,
            View::Full {
                cap: src.len() as u64,
                anchors: false,
            },
            None,
            &cache,
        )
        .unwrap();
        assert!(
            under.contains(src.trim_end()) && !under.contains("full read skipped"),
            "a file at its cap reads in full: {under}"
        );
    }

    // `outline_saves_enough`: an outline of 80% of the full file's tokens or
    // more saves too little, and the read returns the full content instead.
    #[test]
    fn flat_file_over_the_budget_gets_its_outline_cut_to_fit() {
        use std::fmt::Write as _;
        // The same flat file as the test below, read under a budget its
        // full view cannot fit. Falling back to the full view and cutting it
        // there showed the first few functions and hid the rest. The outline
        // path keeps every name it can and says what it left out.
        let mut src = String::new();
        for i in 0..2000 {
            writeln!(src, "pub fn flat_{i}() {{}}").unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        std::fs::write(&path, &src).unwrap();

        let cache = OutlineCache::new();
        let budget = 3_000;
        let result =
            read_whole(&path, View::Auto { anchors: false }, Some(budget), &cache).unwrap();

        assert!(
            !result.contains("[full]"),
            "an over-budget flat file must not fall back to a cut full view: {}",
            result.lines().next().unwrap_or("")
        );
        assert!(
            result.contains("[outline]") && result.contains("of 2000 entries shown"),
            "the outline must say how many of the functions it names: {result}"
        );
        assert!(
            result.contains("fn flat_100"),
            "the outline must name far more than the first few functions"
        );
        assert!(
            estimate_tokens(result.len() as u64) <= budget,
            "output must fit the budget"
        );
    }

    #[test]
    fn flat_file_returns_full_when_outline_barely_compresses() {
        use std::fmt::Write as _;
        // A file of empty-body one-liner fns. The signature IS essentially the
        // whole source line (only ` {}` is dropped), so any signature-bearing
        // outline is ≥80% of the full-file tokens and saves too little. This
        // holds regardless of the outline's per-entry formatting overhead, so
        // the test does not silently break if that format is ever tightened.
        // Enough lines to clear TOKEN_THRESHOLD (6k) — otherwise the small-file
        // gate returns full before the outline is even made, passing for the
        // wrong reason.
        let mut src = String::new();
        for i in 0..2000 {
            writeln!(src, "pub fn flat_{i}() {{}}").unwrap();
        }
        // ~2000 * ~21 bytes ≈ 43 KB ≈ 10.7k tokens (> TOKEN_THRESHOLD = 6k).
        // Assert it so the test provably exercises the outline's rule, not the
        // small-file gate (which would also return `[full]`).
        assert!(
            estimate_tokens(src.len() as u64) > TOKEN_THRESHOLD,
            "fixture must exceed TOKEN_THRESHOLD so the outline's rule, not the small-file gate, returns full"
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        std::fs::write(&path, &src).unwrap();

        let cache = OutlineCache::new();
        let result = read_whole(&path, View::Auto { anchors: false }, None, &cache).unwrap();

        // The header tag records the decision directly (an outline would read
        // `[outline]`), and the trailing fn's body braces `() {}` only appear
        // in verbatim full content — an outline renders the signature without
        // the body.
        assert!(
            result.contains("[full]"),
            "an outline that saves too little must give way to the full view; header was: {}",
            result.lines().next().unwrap_or("")
        );
        assert!(
            result.contains("flat_1999() {}"),
            "expected verbatim full content (last fn body present)"
        );
    }

    /// Contrasting test: a large file with big function bodies compresses well
    /// and must still return the OUTLINE.
    #[test]
    fn large_compressible_file_returns_outline() {
        use std::fmt::Write as _;
        // Each function has a large body (many comment lines) so the outline
        // (which only shows the `fn` signature) is a tiny fraction of the
        // full-file token count.
        let mut src = String::new();
        for i in 0..40 {
            writeln!(src, "pub fn heavy_{i}() {{").unwrap();
            // 200 lines of body per function → ~200 * 30 = 6 000 bytes each
            for j in 0..200 {
                writeln!(
                    src,
                    "    let _x_{j}: u64 = {j}_{i}_padding_value_that_fills_space;"
                )
                .unwrap();
            }
            writeln!(src, "}}").unwrap();
        }
        // Total ≈ 40 * 202 lines * ~50 bytes = ~400 KB → well over
        // TOKEN_THRESHOLD
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        std::fs::write(&path, &src).unwrap();

        let cache = OutlineCache::new();
        let result = read_whole(&path, View::Auto { anchors: false }, None, &cache).unwrap();

        // The output should be an outline, not full content.
        // An outline shows signatures but omits the body.
        assert!(
            result.contains("heavy_0"),
            "expected outline to mention function name heavy_0: {}",
            &result[..result.len().min(400)]
        );
        // Body variable lines are only in the full file, not in an outline
        assert!(
            !result.contains("_x_0: u64"),
            "outline must not contain body variables; got full content instead"
        );
    }

    /// A file shown by its header alone (generated or minified) gets its line
    /// count from a streamed pass, which must agree with `count_lines`.
    #[test]
    fn a_header_only_view_counts_lines_like_count_lines() {
        let dir = tempfile::tempdir().unwrap();
        let cache = OutlineCache::new();
        let mut minified = "x".repeat(150_000);
        minified.push_str("\nend");
        for (name, content) in [
            ("package-lock.json", "{\n  \"a\": 1\n}\n".to_string()),
            ("bundle.js", minified),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, &content).unwrap();
            let out = read_whole(&path, View::Auto { anchors: false }, None, &cache).unwrap();
            let lines = count_lines(content.as_bytes());
            assert!(out.contains(&format!("{lines} lines")), "{name}: {out}");
        }
    }

    /// A log, CSV or unknown-type file past the token threshold streams into
    /// its first and last lines. The view must be the one the whole text
    /// gives, byte-order mark, `\r\n` and missing final newline included, in
    /// the default read and in a `full` read over the cap.
    #[test]
    fn streamed_views_equal_the_whole_text_view() {
        let dir = tempfile::tempdir().unwrap();
        let mut row = 0;
        let mut text = |lines: usize, eol: &str| {
            let mut out = String::new();
            for _ in 0..lines {
                row += 1;
                write!(
                    out,
                    "{row},2026-11-11T12:00:00,value é {}{eol}",
                    "x".repeat(row % 50)
                )
                .unwrap();
            }
            out
        };
        let mut cases = Vec::new();
        for name in ["app.log", "table.csv", "notes.unknownext"] {
            cases.push((name, text(2_000, "\n"), false));
            cases.push((name, format!("\u{feff}{}", text(2_000, "\r\n")), false));
            let mut unterminated = text(2_000, "\n");
            unterminated.pop();
            cases.push((name, unterminated, false));
            cases.push((name, text(40_000, "\n"), true));
        }
        for (name, content, full) in cases {
            let path = dir.path().join(name);
            std::fs::write(&path, &content).unwrap();
            assert!(estimate_tokens(content.len() as u64) > TOKEN_THRESHOLD);
            assert_eq!(full, content.len() as u64 > full_cap());
            let cache = OutlineCache::new();
            let out = {
                let anchors = false;
                let view = if full {
                    View::Full {
                        cap: full_cap(),
                        anchors,
                    }
                } else {
                    View::Auto { anchors }
                };
                read_whole(&path, view, None, &cache).unwrap()
            };

            let file_type = detect_file_type(&path);
            assert!(
                matches!(outline::View::of(&path, file_type), outline::View::Ends(_)),
                "{name}"
            );
            let capped = full || content.len() as u64 > tilth_core::program::source::MAX_FILE_SIZE;
            let text = strip_bom(&content);
            let outline = outline::generate(&path, file_type, text, outline::max_lines(capped));
            let lines = count_lines(content.as_bytes());
            let len = content.len() as u64;
            let expected = if full {
                let head = Head {
                    path: path.clone(),
                    bytes: len,
                    lines,
                    lossy: false,
                };
                let head = print::full_skipped_head(&head, full_cap());
                format!("{head}\n\n{outline}")
            } else {
                let header = format::file_header(&path, len, lines, ViewMode::Outline);
                format!("{header}\n\n{outline}")
            };
            assert_eq!(out, expected, "{name}, full {full}");
        }
    }

    /// A log with no more lines than its view shows is its own view, and a
    /// file whose outline saves too little gets the full view. The first is
    /// built from the lines the streamed pass already holds, the second
    /// from a second read. Both must be the views of the file's own bytes,
    /// byte-order mark and invalid UTF-8 included, in the default read, in
    /// edit mode and under a budget the full view does not fit.
    #[test]
    fn a_streamed_view_that_needs_the_whole_text_gets_it() {
        let dir = tempfile::tempdir().unwrap();
        let line = |width: usize| format!("{}\n", "y".repeat(width)).into_bytes();
        let mut marked = b"\xef\xbb\xbf".to_vec();
        marked.extend(line(3_000).repeat(12));
        let mut invalid = line(3_000).repeat(11);
        invalid.extend(b"bad \xff byte, no final newline");
        // Under the minified check's size, which would skip a file this wide.
        let cases = [
            ("few.log", line(3_000).repeat(12)),
            ("marked.log", marked),
            ("invalid.log", invalid),
            ("wide.unknownext", line(900).repeat(70)),
        ];
        for (name, bytes) in cases {
            let path = dir.path().join(name);
            std::fs::write(&path, &bytes).unwrap();
            let len = bytes.len() as u64;
            assert!(estimate_tokens(len) > TOKEN_THRESHOLD);
            let content = tilth_core::program::source::into_text(bytes.clone()).unwrap();
            let lines = count_lines(&bytes);
            let warning = if name == "invalid.log" {
                print::LOSSY
            } else {
                ""
            };
            let full_header = format::file_header(&path, len, lines, ViewMode::Full) + warning;
            let cache = OutlineCache::new();

            let out = read_whole(&path, View::Auto { anchors: false }, None, &cache).unwrap();
            assert_eq!(out, format!("{full_header}\n\n{content}"), "{name}");

            let out = read_whole(&path, View::Auto { anchors: true }, None, &cache).unwrap();
            let numbered = if warning.is_empty() {
                anchored(content.lines(), 1)
            } else {
                content.clone()
            };
            assert_eq!(out, format!("{full_header}\n\n{numbered}"), "{name}, edit");

            let budget = 2_000;
            let out =
                read_whole(&path, View::Auto { anchors: false }, Some(budget), &cache).unwrap();
            let text = strip_bom(&content);
            let file_type = detect_file_type(&path);
            let outline = outline::generate(&path, file_type, text, usize::MAX);
            let header = format::file_header(&path, len, lines, ViewMode::Outline) + warning;
            let outline = outline::Outline::Text(&outline);
            let expected = outline::shown(&header, &outline, len, budget);
            assert_eq!(out, expected, "{name}, budget");
        }
    }

    /// The hash-anchored view keeps a byte-order mark: `tilth_write` checks
    /// anchors against the file as it is on disk, mark included, so a view
    /// that dropped it would hand out a line-1 anchor that never matches.
    #[test]
    fn hashline_view_keeps_the_byte_order_mark() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.py");
        std::fs::write(&path, "\u{feff}import os\n").unwrap();
        let cache = OutlineCache::new();
        let out = read_whole(
            &path,
            View::Full {
                cap: full_cap(),
                anchors: true,
            },
            None,
            &cache,
        )
        .unwrap();
        let anchor = Anchor::of(1, "\u{feff}import os");
        assert!(out.contains(&format!("{anchor}|")), "{out}");
    }

    /// A file under the outline threshold but over the budget was read in
    /// full and cut at the budget, so it showed `entry_0`'s body and hid
    /// `entry_1` to `entry_7`. Its outline fits, and lists all eight.
    #[test]
    fn a_budget_the_full_file_overflows_gets_the_outline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("medium.rs");
        let mut src = String::new();
        for i in 0..8 {
            writeln!(src, "pub fn entry_{i}() {{").unwrap();
            src.push_str(&"    let body_only_marker = 123456789;\n".repeat(30));
            src.push_str("}\n\n");
        }
        assert!(estimate_tokens(src.len() as u64) < TOKEN_THRESHOLD);
        std::fs::write(&path, &src).unwrap();
        let cache = OutlineCache::new();
        let unbudgeted = read_whole(&path, View::Auto { anchors: false }, None, &cache).unwrap();
        assert!(unbudgeted.contains("[full]"), "{unbudgeted}");

        let out = read_whole(&path, View::Auto { anchors: false }, Some(500), &cache).unwrap();
        assert!(out.contains("[outline]"), "{out}");
        assert!(out.contains("fn entry_7"), "{out}");
        assert!(!out.contains("body_only_marker"), "{out}");
        assert!(estimate_tokens(out.len() as u64) <= 500, "{out}");
        // Asked for in full, the file is what was asked for.
        let full = read_whole(
            &path,
            View::Full {
                cap: full_cap(),
                anchors: false,
            },
            Some(500),
            &cache,
        )
        .unwrap();
        assert!(full.contains("[full]"), "{full}");
    }

    /// The text of a large Rust file, its functions named for `version`, as
    /// long as any other version's. Parses are counted by text, so each test
    /// takes versions of its own.
    fn engine(version: u32) -> String {
        (0..400).fold(String::new(), |mut s, i| {
            let body = format!("    let _x = {i};\n").repeat(20);
            let _ = writeln!(s, "pub fn read_v{version}_{i}() {{\n{body}}}\n");
            s
        })
    }

    /// A read of a code file takes its outline from the cache: a second read
    /// of the unchanged file parses nothing, and a read after it changed
    /// parses the new text once.
    #[test]
    fn a_repeated_read_parses_only_a_changed_file() {
        let (old, new) = (engine(1), engine(2));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("engine.rs");
        let cache = OutlineCache::new();
        let read = || read_whole(&path, View::Auto { anchors: false }, None, &cache).unwrap();

        std::fs::write(&path, &old).unwrap();
        let first = read();
        assert!(first.contains("[outline]"), "{first}");
        assert_eq!(tilth_core::program::parses::of(&old), 1, "the first read");
        assert_eq!(read(), first);
        assert_eq!(tilth_core::program::parses::of(&old), 1, "a second read");

        std::fs::write(&path, &new).unwrap();
        assert!(read().contains("read_v2_0"));
        assert_eq!(
            tilth_core::program::parses::of(&new),
            1,
            "a read after a change"
        );
    }

    /// A file whose text changes while its modification time stays, as
    /// after a copy that keeps times, is outlined from the text the read
    /// holds.
    #[test]
    fn a_read_after_a_change_that_keeps_the_mtime_outlines_the_new_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("engine.rs");
        let cache = OutlineCache::new();
        let read = |cache: &OutlineCache| {
            read_whole(&path, View::Auto { anchors: false }, None, cache).unwrap()
        };

        std::fs::write(&path, engine(3)).unwrap();
        let mtime = fs::metadata(&path).unwrap().modified().unwrap();
        read(&cache);
        std::fs::write(&path, engine(4)).unwrap();
        tilth_core::program::test_readers::set_modified(&path, mtime);

        let fresh = read(&OutlineCache::new());
        assert!(fresh.contains("read_v4_0"), "{fresh}");
        assert!(
            read(&cache) == fresh,
            "the read shows the old text's outline"
        );
    }
}

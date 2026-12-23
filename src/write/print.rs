//! Writes a [`Report`], as far as its budget keeps the echoes, and reads
//! nothing.

use std::cmp::Reverse;
use std::fmt::Write as _;

use tilth_core::shown;

use super::parse_check::format_report;
use super::place::Crossed;
use super::{
    Asked, Diff, Hunk, Lines, Mismatch, Outcome, Report, Said, Size, Span, Tail, WriteError,
};
use crate::fit::{left_out, longest};
use crate::format::{hashlines_of, line_hash, noun};

/// The line between two files' sections.
const SEPARATOR: &str = "\n\n---\n\n";

/// Print `report`, a section per file.
///
/// Over `budget`, the largest sections leave out the echo of what was
/// written until the rest fits, and the last line says so. What each write
/// did always prints, so a report of that alone can run over the budget.
pub(crate) fn print(report: &Report, budget: u64) -> String {
    let pieces = pieces(report);
    let mut echoes: Vec<usize> = (0..pieces.len())
        .filter(|&i| pieces[i].brief.is_some())
        .collect();
    // Smallest first; of two of one size, the later.
    echoes.sort_by_key(|&i| (pieces[i].whole.len(), Reverse(i)));
    let text = |kept: &[usize], rest: fn(&Piece) -> &str| {
        let mut out = String::new();
        for (i, piece) in pieces.iter().enumerate() {
            out.push_str(piece.before);
            out.push_str(if kept.contains(&i) {
                &piece.whole
            } else {
                rest(piece)
            });
        }
        out
    };
    longest(
        echoes.len(),
        budget,
        |kept| text(&echoes[..kept], Piece::shortest),
        |kept| {
            let mut out = text(&echoes[..kept], Piece::without_echo);
            let left = echoes.len() - kept;
            if left > 0 {
                // One blank line before the note.
                out.push_str(if out.ends_with('\n') { "\n" } else { "\n\n" });
                out.push_str(&left_out(
                    &format!("the echo of {left} {}", noun(left, "file", "files")),
                    budget,
                    "Read a file with tilth_read for its anchors.",
                ));
            }
            out
        },
    )
}

/// A part of the response, and what prints before it.
struct Piece {
    before: &'static str,
    whole: String,
    /// The piece without its echo; `None` when it has none.
    brief: Option<String>,
}

impl Piece {
    fn without_echo(&self) -> &str {
        self.brief.as_deref().unwrap_or(&self.whole)
    }

    /// The echo of a short line is shorter than the line that says what was
    /// edited where. Measured by the shorter of the two, a response never
    /// shrinks as it keeps more echoes, which [`longest`] needs.
    fn shortest(&self) -> &str {
        let brief = self.without_echo();
        if self.whole.len() < brief.len() {
            &self.whole
        } else {
            brief
        }
    }
}

/// The parts of `report` in print order: hash edits first, then the other
/// files, not the order of the call.
fn pieces(report: &Report) -> Vec<Piece> {
    let mut pieces = Vec::new();
    match &report.edits {
        Ok(edits) => {
            for outcome in edits {
                let (whole, brief) = section(outcome);
                push(&mut pieces, whole, brief);
            }
            // The edits' warnings print together, after the last of them.
            let warnings: String = edits
                .iter()
                .filter_map(Outcome::crossed)
                .map(warning)
                .collect();
            if !warnings.is_empty() {
                pieces.push(Piece {
                    before: "",
                    whole: warnings,
                    brief: None,
                });
            }
        }
        Err(path) => push(
            &mut pieces,
            format!(
                "duplicate file path in batch: {} — group all edits for a file under one entry",
                shown::path(path)
            ),
            None,
        ),
    }
    for outcome in &report.direct {
        let (whole, brief) = section(outcome);
        let warning = outcome.crossed().map(warning).unwrap_or_default();
        push(
            &mut pieces,
            whole + &warning,
            brief.map(|brief| brief + &warning),
        );
    }
    pieces
}

/// Add a section, apart from the one before it.
fn push(pieces: &mut Vec<Piece>, whole: String, brief: Option<String>) {
    let before = if pieces.is_empty() { "" } else { SEPARATOR };
    pieces.push(Piece {
        before,
        whole,
        brief,
    });
}

/// The section of one file, and the same without its echo.
fn section(outcome: &Outcome) -> (String, Option<String>) {
    match outcome {
        Outcome::Written {
            path,
            said: said @ Said::Edited(_),
            echo,
            parse,
            blast,
            ..
        } => {
            let parse = parse.as_ref().map(format_report);
            let blast = blast.as_ref().map(ToString::to_string).unwrap_or_default();
            let with = |blocks: [Option<String>; 2]| {
                let blocks: Vec<&str> = blocks
                    .iter()
                    .chain([&parse])
                    .flatten()
                    .map(String::as_str)
                    .filter(|block| !block.is_empty())
                    .collect();
                let body = blocks.join("\n\n") + &blast;
                let line = if body.is_empty() { "" } else { "\n" };
                format!("## {}{line}{body}", shown::path(path))
            };
            let diff = echo.diff.as_ref().map(diff);
            (
                with([diff, Some(hashlines(&echo.lines))]),
                Some(with([Some(wrote(said, false)), None])),
            )
        }
        Outcome::Written {
            path, said, echo, ..
        } => {
            let path = shown::path(path);
            let mut whole = format!("## {path}\n{}\n", wrote(said, true));
            whole.push_str(&hashlines(&echo.lines));
            whole.push_str(&echo.diff.as_ref().map(diff).unwrap_or_default());
            (whole, Some(format!("## {path}\n{}", wrote(said, false))))
        }
        Outcome::Unchanged {
            path, asked, lines, ..
        } => {
            let brief = format!("## {}\n{}", shown::path(path), unchanged(asked));
            (format!("{brief}\n{}", hashlines(lines)), Some(brief))
        }
        Outcome::Failed { label, error } => (format!("## {label}\n{}", failure(error)), None),
    }
}

/// What a write did, above its `echo` or in place of it.
fn wrote(said: &Said, echo: bool) -> String {
    match said {
        Said::Created(size) => format!("created: {}", bytes_and_lines(size)),
        Said::Replaced(size) => format!("overwrote: {}", bytes_and_lines(size)),
        Said::Appended { bytes: n, tail } => {
            let bytes = bytes(*n);
            match tail {
                None => format!("append: {bytes} to a binary file, not echoed"),
                Some(Tail { lines, total }) if echo => format!(
                    "append: {bytes} (echoing last {lines} of {total} {})",
                    noun(*total, "line", "lines")
                ),
                Some(Tail { lines: 0, total }) => {
                    format!("append: {bytes}, no new line of the file's {total}")
                }
                Some(Tail { lines, total }) => format!(
                    "append: {bytes}, {} {}-{total} of {total}",
                    noun(*lines, "line", "lines"),
                    total - lines + 1
                ),
            }
        }
        Said::Edited(spans) => edited(spans),
    }
}

/// What edits replaced where: `edited: L3-4 replaced with 2 lines, 40 bytes`.
fn edited(spans: &[Span]) -> String {
    let each: Vec<String> = spans
        .iter()
        .map(|Span { start, end, new }| {
            let to = if end == start {
                String::new()
            } else {
                format!("-{end}")
            };
            format!(
                "L{start}{to} replaced with {} {}, {}",
                new.lines,
                noun(new.lines, "line", "lines"),
                bytes(new.bytes)
            )
        })
        .collect();
    format!("edited: {}", each.join("; "))
}

fn bytes(n: usize) -> String {
    format!("{n} {}", noun(n, "byte", "bytes"))
}

fn bytes_and_lines(size: &Size) -> String {
    let lines = size.lines;
    format!(
        "{}, {lines} {}",
        bytes(size.bytes),
        noun(lines, "line", "lines")
    )
}

fn unchanged(asked: &Asked) -> String {
    let (what, note) = match asked {
        Asked::Content => ("the content is what the file holds", ""),
        Asked::Edits { final_break: false } => ("the edits leave the file as it was", ""),
        // A final break ends the last line rather than adding an empty one.
        Asked::Edits { final_break: true } => (
            "the edits leave the file as it was",
            " (a final \\n in content ends its last line; \\n\\n adds an empty line)",
        ),
    };
    format!("unchanged: {what}; nothing was written{note}")
}

fn failure(error: &WriteError) -> String {
    match error {
        WriteError::Refused(reason) => format!("error: {reason}"),
        WriteError::Outside { dir, by_scope } => {
            // The parameter that moves the boundary.
            let widen = if *by_scope {
                "pass a scope that contains this path"
            } else {
                "pass root: <dir containing this path> to write outside it"
            };
            format!(
                "error: refusing write outside scope ({}); {widen}",
                shown::path(dir)
            )
        }
        WriteError::NoBoundary(why) => {
            format!("error: scope unresolvable ({why}); refusing write")
        }
        WriteError::Exists(path) => {
            format!(
                "error: {} already exists — pass `overwrite: true` to replace it",
                shown::path(path)
            )
        }
        WriteError::Io(e) => format!("error: {e}"),
        WriteError::Overlap { first, next } => format!(
            "invalid query \"lines {}-{} and {}-{}\": overlapping edit ranges in batch",
            first.0, first.1, next.0, next.1
        ),
        WriteError::Changed(path) => format!(
            "{} changed on disk while the edit was being applied — re-read the file and retry with the new hashes; nothing was written",
            shown::path(path)
        ),
        WriteError::Edit(e) => e.to_string(),
        WriteError::Mismatch(mismatches) => {
            let each: Vec<String> = mismatches.iter().map(mismatch).collect();
            format!(
                "hash mismatch — file changed since last read:\n\n{}",
                each.join("\n\n")
            )
        }
    }
}

fn mismatch(mismatch: &Mismatch) -> String {
    match mismatch {
        Mismatch::OutOfBounds { line, total } => format!(
            "Line {line} out of bounds (file has {total} {})",
            noun(*total, "line", "lines")
        ),
        Mismatch::Reversed { start, end } => {
            format!("Invalid range: {start}-{end} (end < start)")
        }
        Mismatch::Stale {
            line,
            expected,
            got,
            near,
        } => format!(
            "Hash mismatch at line {line} (expected {expected:03x}, got {got:03x}):\n{}",
            hashlines(std::slice::from_ref(near))
        ),
    }
}

/// Runs of lines with their anchors, apart from each other.
fn hashlines(runs: &[Lines]) -> String {
    let runs: Vec<String> = runs
        .iter()
        .map(|run| hashlines_of(run.text.iter().map(String::as_str), run.first as u32))
        .collect();
    runs.join("\n---\n")
}

fn diff(diff: &Diff) -> String {
    match diff {
        Diff::Edits(hunks) => {
            let hunks: Vec<String> = hunks.iter().map(hunk).collect();
            format!("── diff ──\n{}", hunks.join("\n\n"))
        }
        Diff::Whole { before, after } => whole_diff(before.as_deref(), after.as_deref()),
    }
}

/// One edit's lines, each with its anchor, under the range they span.
fn hunk(Hunk { old, new }: &Hunk) -> String {
    let mut out = format!(":{}", old.first);
    if old.text.len() > 1 || new.text.len() > 1 {
        let last = |lines: &Lines| lines.first + lines.text.len().saturating_sub(1);
        let _ = write!(out, "-{}", last(old).max(last(new)));
    }
    for (sign, lines) in [('-', old), ('+', new)] {
        for (line, text) in (lines.first..).zip(&lines.text) {
            let hash = line_hash(text.as_bytes());
            let _ = write!(out, "\n{sign} {line}:{hash:03x}|{text}");
        }
    }
    out
}

/// Every line removed, then every line added. `None` is a binary side: its
/// header says so, and it shows no lines.
fn whole_diff(before: Option<&str>, after: Option<&str>) -> String {
    let binary = |text: Option<&str>| if text.is_some() { "" } else { " (binary)" };
    let mut out = format!(
        "── diff ──\n--- before{}\n+++ after{}\n",
        binary(before),
        binary(after)
    );
    for line in before.unwrap_or_default().lines() {
        let _ = writeln!(out, "- {line}");
    }
    for line in after.unwrap_or_default().lines() {
        let _ = writeln!(out, "+ {line}");
    }
    out
}

fn warning(crossed: &Crossed) -> String {
    let Crossed {
        path,
        root,
        server_root,
    } = crossed;
    format!(
        "\n⚠️  cross-worktree write: resolved path is {} (git root: {}), \
         server root's git root: {}. Pass `root` or use an absolute path to \
         make the target explicit.",
        shown::path(path),
        shown::path(root),
        shown::path(server_root),
    )
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: tests set up the files they write and read the source they check"
)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;
    use crate::fit::fits;
    use crate::timeout::{ThreadTracker, TimeLimit};
    use crate::write::edit::Edit;
    use crate::write::place::Boundary;
    use crate::write::{self, Call, Echo, Entry, Op, Refused, Request};
    use tilth_core::{BloomFilterCache, WalkConfig};

    #[test]
    fn an_edit_that_cannot_land_says_why() {
        let overlap = WriteError::Overlap {
            first: (2, 5),
            next: (4, 4),
        };
        assert_eq!(
            failure(&overlap),
            "invalid query \"lines 2-5 and 4-4\": overlapping edit ranges in batch"
        );
        assert_eq!(
            failure(&WriteError::Changed(PathBuf::from("/r/a"))),
            "/r/a changed on disk while the edit was being applied — re-read the file and \
             retry with the new hashes; nothing was written"
        );
    }

    fn lines(text: &str) -> Vec<Lines> {
        vec![Lines::numbered(1, text.lines())]
    }

    fn size(text: &str) -> Size {
        Size {
            bytes: text.len(),
            lines: text.lines().count(),
        }
    }

    fn written(path: &str, said: Said, text: &str) -> Outcome {
        Outcome::Written {
            path: PathBuf::from(path),
            said,
            echo: Echo {
                lines: lines(text),
                diff: None,
            },
            parse: None,
            blast: None,
            crossed: None,
        }
    }

    fn created(path: &str, text: &str) -> Outcome {
        written(path, Said::Created(size(text)), text)
    }

    /// Edits of the first `count` lines of a file, one by one, that leave it
    /// holding `text`.
    fn edits(path: &str, count: usize, text: &str) -> Outcome {
        let span = |line| Span {
            start: line,
            end: line,
            new: size("x"),
        };
        written(path, Said::Edited((1..=count).map(span).collect()), text)
    }

    /// Of two echoes of one size, the first of the call goes first.
    #[test]
    fn the_first_of_two_echoes_of_one_size_goes_first() {
        let text = "a line of the file\n".repeat(20);
        let report = Report {
            edits: Ok(Vec::new()),
            direct: ["/r/a", "/r/b", "/r/c"].map(|p| created(p, &text)).into(),
        };
        let whole = print(&report, u64::MAX);
        let budget = crate::types::estimate_tokens(whole.len() as u64) - 1;
        let out = print(&report, budget);
        let echoed: Vec<bool> = out
            .split(SEPARATOR)
            .map(|section| section.contains("|a line of the file\n"))
            .collect();
        assert_eq!(echoed, [false, true, true], "{out}");
        assert!(out.contains("\n\n... truncated: the echo of 1 file left out ("));
    }

    /// At every budget the answer leaves out the fewest echoes that make it
    /// fit, the largest sections first, or every one when none do. Six
    /// files hold one short line, so their echo is shorter than the line that
    /// says what was edited, and leaving them out makes the answer longer.
    #[test]
    fn at_every_budget_the_fewest_and_largest_echoes_are_left_out() {
        let text = "some text of a line\n".repeat(12);
        let long = edits("/r/long", 1, &"y\n".repeat(60));
        let short = ["1", "2", "3", "4", "5", "6"].map(|path| edits(path, 1, "x"));
        let report = Report {
            edits: Ok([long].into_iter().chain(short).collect()),
            direct: vec![created("/r/a", &text), created("/r/b", &text)],
        };
        let pieces = pieces(&report);
        assert!(pieces[1].whole.len() < pieces[1].without_echo().len());
        let mut largest: Vec<&Piece> = pieces.iter().filter(|p| p.brief.is_some()).collect();
        largest.sort_by_key(|piece| Reverse(piece.whole.len()));
        let left_out = |n: usize, budget: u64| -> String {
            let brief = |piece: &Piece| largest[..n].iter().any(|&p| std::ptr::eq(p, piece));
            let mut out: String = pieces
                .iter()
                .flat_map(|p| [p.before, if brief(p) { p.without_echo() } else { &p.whole }])
                .collect();
            if n > 0 {
                let files = noun(n, "file", "files");
                let gap = if out.ends_with('\n') { "\n" } else { "\n\n" };
                let _ = write!(
                    out,
                    "{gap}... truncated: the echo of {n} {files} left out (budget: {budget}). \
                     Read a file with tilth_read for its anchors."
                );
            }
            out
        };
        let mut kept = std::collections::BTreeSet::new();
        for budget in 0..=u64::try_from(left_out(0, 0).len()).unwrap() / 4 + 1 {
            let n = (0..=largest.len())
                .find(|&n| fits(&left_out(n, budget), budget))
                .unwrap_or(largest.len());
            kept.insert(n);
            assert_eq!(print(&report, budget), left_out(n, budget), "at {budget}");
        }
        assert!(kept.len() > 3, "the budgets reach few answers: {kept:?}");
    }

    /// Hash edits print first, their warnings together after the last of
    /// them; another file's warning ends its own section.
    #[test]
    fn warnings_of_hash_edits_print_after_the_last_of_them() {
        let crossing = |mut outcome: Outcome, to: &str| {
            if let Outcome::Written { crossed, .. } = &mut outcome {
                *crossed = Some(Crossed {
                    path: PathBuf::from(to),
                    root: PathBuf::from("/other"),
                    server_root: PathBuf::from("/r"),
                });
            }
            outcome
        };
        let report = Report {
            edits: Ok(vec![
                crossing(edits("/other/a", 1, "x"), "/other/a"),
                Outcome::failed(Path::new("/r/b"), WriteError::Mismatch(Vec::new())),
            ]),
            direct: vec![
                crossing(created("/other/c", "c\n"), "/other/c"),
                created("/r/d", "d\n"),
            ],
        };
        let out = print(&report, u64::MAX);
        let at = |text: &str| out.find(text).unwrap_or_else(|| panic!("{text}: {out}"));
        let places = [
            "## /other/a\n",
            "## /r/b\n",
            "resolved path is /other/a (",
            "## /other/c\n",
            "resolved path is /other/c (",
            "## /r/d\n",
        ]
        .map(at);
        assert!(places.is_sorted(), "{places:?}: {out}");
    }

    #[test]
    fn an_edits_diff_names_its_lines_and_anchors_each() {
        let run = |first, text: &str| Lines::numbered(first, text.lines());
        let diff = |old, new| super::diff(&Diff::Edits(vec![Hunk { old, new }]));
        let hash = |text: &str| line_hash(text.as_bytes());
        assert_eq!(
            diff(run(2, "bbb"), run(2, "BBB")),
            format!(
                "── diff ──\n:2\n- 2:{:03x}|bbb\n+ 2:{:03x}|BBB",
                hash("bbb"),
                hash("BBB")
            )
        );
        assert!(diff(run(2, "b"), run(4, "x\ny\nz")).starts_with("── diff ──\n:2-6\n"));
        assert!(diff(run(2, "b\nc"), run(2, "")).starts_with("── diff ──\n:2-3\n"));
    }

    /// A report prints the same once the files it is about are gone: an
    /// edit with callers and a broken parse, a write that crossed into
    /// another worktree, one of each way to write, and failures.
    #[test]
    fn a_report_prints_the_same_once_its_files_are_gone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        for (path, text) in [
            ("lib.rs", "fn target() {}\nfn other() {}\n"),
            ("user.rs", "fn user() {\n    target();\n}\n"),
            ("same.txt", "same\n"),
            ("log.txt", "one"),
            ("stale.txt", "new\n"),
            (".git/HEAD", ""),
            ("vendor/.git/HEAD", ""),
        ] {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let line = |line: usize, was: &str, content: &str| Edit {
            start_line: line,
            start_hash: line_hash(was.as_bytes()),
            end_line: line,
            end_hash: line_hash(was.as_bytes()),
            content: content.to_owned(),
        };
        let overwrite = |content: &str, replace| Op::Overwrite {
            content: content.to_owned(),
            replace,
        };
        let entry = |given: &str, op: Result<Op, String>| {
            Ok(Entry {
                path: root.join(given),
                given: given.to_owned(),
                op,
            })
        };
        let hash = |edit| Ok(Op::Hash(Ok(vec![edit])));
        let append = Op::Append {
            content: " two\n".to_owned(),
        };
        let request = Request {
            entries: vec![
                entry(
                    "lib.rs",
                    hash(line(1, "fn target() {}", "fn target(n: u8) {")),
                ),
                entry("stale.txt", hash(line(1, "old", "x"))),
                entry("vendor/new.txt", Ok(overwrite("new\n", false))),
                entry("same.txt", Ok(overwrite("same\n", true))),
                entry("user.rs", Ok(overwrite("", false))),
                entry("log.txt", Ok(append)),
                entry("../outside.txt", Ok(overwrite("", false))),
                entry("mode.txt", Err("no mode".to_owned())),
                Err(Refused {
                    label: "files[8]".to_owned(),
                    reason: "missing 'path'".to_owned(),
                }),
            ],
            call: Call {
                boundary: Boundary::of(None, Some(&root)),
                server_root: Some(root.clone()),
                diff: true,
            },
        };
        let limit =
            TimeLimit::starting_now(Arc::new(ThreadTracker::new()), Duration::from_secs(3600));
        let bloom = Arc::new(BloomFilterCache::new());
        let report = write::write(request, &bloom, WalkConfig::default(), &limit);

        let whole = print(&report, u64::MAX);
        for held in [
            "user.rs:2",
            "── parse ──",
            "cross-worktree write",
            "hash mismatch",
            "unchanged: ",
            "created: ",
            "append: ",
            "already exists",
            "refusing write outside scope",
        ] {
            assert!(whole.contains(held), "{held}: {whole}");
        }
        dir.close().unwrap();
        assert!(!root.exists());
        assert_eq!(print(&report, u64::MAX), whole);
    }

    /// The printer takes only the report: its code names no read, nor the
    /// resolution of a path.
    #[test]
    fn the_printer_reads_nothing() {
        use crate::search::print::tests::{identifiers, READS};
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/write/print.rs");
        let source = std::fs::read_to_string(path).unwrap();
        let names = identifiers(&source[..source.find("#[cfg(test)]").unwrap()]);
        let reads: Vec<&str> = READS
            .into_iter()
            .chain(["canonical", "landed", "crossed_worktree", "check"])
            .filter(|r| names.contains(r))
            .collect();
        assert!(reads.is_empty(), "print.rs names {reads:?}");
    }
}

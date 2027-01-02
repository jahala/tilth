//! Writes a [`Report`], as far as its budget keeps the echoes, and reads
//! nothing.

use std::cmp::Reverse;
use std::fmt::Write as _;
use std::path::Path;

use tilth_core::program::shown;

use super::parse_check::format_report;
use super::place::Crossed;
use super::{
    Asked, Diff, Hunk, Lines, Mismatch, Outcome, Report, Said, Size, Span, Tail, WriteError,
};
use crate::anchor::{Anchor, anchored};
use crate::fit::{left_out, longest};
use crate::format::noun;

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
                out.push_str("\n\n");
                out.push_str(&left_out(
                    &format!("the echo of {left} {}", noun(left, "file", "files")),
                    Some(budget),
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
    for outcome in &report.edits {
        let (whole, brief) = section(outcome);
        push(&mut pieces, whole, brief);
    }
    // The edits' warnings print together, after the last of them.
    let warnings: Vec<String> = report
        .edits
        .iter()
        .filter_map(Outcome::crossed)
        .map(warning)
        .collect();
    if !warnings.is_empty() {
        pieces.push(Piece {
            before: "\n\n",
            whole: warnings.join("\n"),
            brief: None,
        });
    }
    for outcome in &report.direct {
        let (whole, brief) = section(outcome);
        let warning = outcome.crossed().map(warning).unwrap_or_default();
        let warned = |section: String| joined(&[&section, &warning], "\n\n");
        push(&mut pieces, warned(whole), brief.map(warned));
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
    let heading = |path: &Path| format!("## {}", shown::path(path));
    match outcome {
        Outcome::Written {
            path,
            said: said @ Said::Edited(_),
            echo,
            parse,
            blast,
            ..
        } => {
            let diff = echo.diff.as_ref().map(diff).unwrap_or_default();
            let parse = parse.as_ref().map(format_report).unwrap_or_default();
            let blast = blast.as_ref().map(ToString::to_string).unwrap_or_default();
            let with = |blocks: &[&str]| joined(&[&heading(path), &joined(blocks, "\n\n")], "\n");
            (
                with(&[&diff, &hashlines(&echo.lines), &parse, &blast]),
                Some(with(&[&wrote(said, false), &parse, &blast])),
            )
        }
        Outcome::Written {
            path, said, echo, ..
        } => {
            let diff = echo.diff.as_ref().map(diff).unwrap_or_default();
            let with = |blocks: &[&str]| joined(&[&heading(path), &joined(blocks, "\n")], "\n");
            let Sent { lines, cut } = sent(&echo.lines);
            let did = wrote(said, true) + if cut { CUT } else { "" };
            (
                with(&[&did, &lines, &diff]),
                Some(with(&[&wrote(said, false)])),
            )
        }
        Outcome::Unchanged {
            path, asked, lines, ..
        } => {
            let brief = joined(&[&heading(path), &unchanged(asked)], "\n");
            let Sent { lines, cut } = match asked {
                Asked::Content => sent(lines),
                Asked::Edits { .. } => Sent {
                    lines: hashlines(lines),
                    cut: false,
                },
            };
            let said = brief.clone() + if cut { CUT } else { "" };
            (joined(&[&said, &lines], "\n"), Some(brief))
        }
        Outcome::Failed { label, error } => (format!("## {label}\n{}", failure(error)), None),
    }
}

/// The blocks that hold something, with `gap` between each two. It takes the
/// place of the line breaks a block ends in.
fn joined(blocks: &[impl AsRef<str>], gap: &str) -> String {
    let blocks = blocks.iter().map(|b| b.as_ref().trim_end_matches('\n'));
    let held: Vec<&str> = blocks.filter(|b| !b.is_empty()).collect();
    held.join(gap)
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
        WriteError::Repeats { index, given } => format!(
            "error: names the same file as files[{index}] ({}), so this entry was not \
             applied; give each file one entry, with all its changes",
            shown::path(given)
        ),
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
            "error: the edits of lines {}-{} and {}-{} overlap; send them as one edit",
            first.0, first.1, next.0, next.1
        ),
        WriteError::Changed(path) => format!(
            "{} changed on disk while the edit was being applied — re-read the file and retry with the new hashes; nothing was written",
            shown::path(path)
        ),
        WriteError::Edit(e) => e.to_string(),
        WriteError::Mismatch(mismatches) => mismatched(mismatches),
    }
}

/// The anchors that do not match, those that name no lines first. Only a
/// [`Mismatch::Stale`] one shows that the file changed.
fn mismatched(mismatches: &[Mismatch]) -> String {
    let mut wrong = Vec::new();
    let mut stale = Vec::new();
    for mismatch in mismatches {
        match mismatch {
            Mismatch::OutOfBounds { line, total } => wrong.push(format!(
                "error: line {line} is out of bounds: the file has {total} {}",
                noun(*total, "line", "lines")
            )),
            Mismatch::Reversed { start, end } => wrong.push(format!(
                "error: the range {start}-{end} ends before it starts"
            )),
            Mismatch::Stale {
                expected: Anchor { line, hash },
                got,
                near,
            } => stale.push(format!(
                "Hash mismatch at line {line} (expected {hash}, got {got}):\n{}",
                hashlines(std::slice::from_ref(near))
            )),
        }
    }
    let changed =
        (!stale.is_empty()).then(|| "hash mismatch — file changed since last read:".to_owned());
    let said: Vec<String> = wrong.into_iter().chain(changed).chain(stale).collect();
    joined(&said, "\n\n")
}

/// Runs of lines with their anchors, apart from each other.
fn hashlines(runs: &[Lines]) -> String {
    let runs: Vec<String> = runs
        .iter()
        .map(|run| anchored(run.text.iter().map(String::as_str), run.first))
        .collect();
    joined(&runs, "\n---\n")
}

/// Said of an echo that cuts lines, as an agent reads a bare `…` as an
/// answer that was cut off, and reads the file to get the rest.
const CUT: &str = "; long lines are shown cut, the file and the anchors are whole";

/// The characters an echoed line shows at least, and those it shows from
/// where it differs from every other line.
const SHOWN: usize = 24;
const TELLING: usize = 12;

/// The lines a call sent, under their anchors.
struct Sent {
    lines: String,
    /// Whether a line is cut.
    cut: bool,
}

/// What a call sent, back for its anchors. The caller holds the text, so a
/// line shows what tells it from the others and no more.
fn sent(runs: &[Lines]) -> Sent {
    let mut sorted: Vec<&str> = runs
        .iter()
        .flat_map(|run| run.text.iter().map(String::as_str))
        .collect();
    sorted.sort_unstable();
    sorted.dedup();
    let mut cut = false;
    let mut out = String::new();
    for (i, run) in runs.iter().enumerate() {
        if i > 0 {
            out.push_str("---\n");
        }
        for (line, text) in (run.first..).zip(&run.text) {
            let start = telling(text, &sorted);
            cut |= start.len() < text.len();
            let more = if start.len() < text.len() { "…" } else { "" };
            let _ = writeln!(out, "{}|{start}{more}", Anchor::of(line, text));
        }
    }
    Sent { lines: out, cut }
}

/// The start of `line` that no other line of `sorted` has, or all of it when
/// a cut would save nothing.
fn telling<'a>(line: &'a str, sorted: &[&str]) -> &'a str {
    let at = sorted.partition_point(|other| *other < line);
    // Of sorted texts, the one that shares the longest start is a neighbour.
    let beside = [at.checked_sub(1), at.checked_add(1)];
    let shared = beside
        .into_iter()
        .filter_map(|i| sorted.get(i?))
        .map(|other| {
            line.chars()
                .zip(other.chars())
                .take_while(|(a, b)| a == b)
                .count()
        })
        .max()
        .unwrap_or(0);
    let width = SHOWN.max(shared + TELLING);
    let mut rest = line.char_indices().skip(width);
    match (rest.next(), rest.next()) {
        (Some((end, _)), Some(_)) => &line[..end],
        _ => line,
    }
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

/// The lines one edit removed, then the ones it added, each with its anchor.
fn hunk(Hunk { old, new }: &Hunk) -> String {
    let signed = |sign: char, lines: &Lines| -> Vec<String> {
        (lines.first..)
            .zip(&lines.text)
            .map(|(line, text)| format!("{sign} {}|{text}", Anchor::of(line, text)))
            .collect()
    };
    [signed('-', old), signed('+', new)].concat().join("\n")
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
        "⚠️  cross-worktree write: resolved path is {} (git root: {}), \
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
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;
    use crate::anchor::LineHash;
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
            "error: the edits of lines 2-5 and 4-4 overlap; send them as one edit"
        );
        assert_eq!(
            failure(&WriteError::Changed(PathBuf::from("/r/a"))),
            "/r/a changed on disk while the edit was being applied — re-read the file and \
             retry with the new hashes; nothing was written"
        );
    }

    /// Only a line that is there and reads otherwise has changed. Told so of a
    /// number that is wrong, a caller reads the file again, finds it as it
    /// was, and sends the same edit.
    #[test]
    fn a_wrong_line_number_is_not_a_changed_file() {
        let out_of_bounds = || Mismatch::OutOfBounds { line: 9, total: 3 };
        let reversed = || Mismatch::Reversed { start: 3, end: 1 };
        let stale = || Mismatch::Stale {
            expected: Anchor::parse("2:000").unwrap(),
            got: LineHash::of("b"),
            near: Lines::numbered(2, "b".lines()),
        };
        let wrong = "error: line 9 is out of bounds: the file has 3 lines\n\n\
                     error: the range 3-1 ends before it starts";
        let changed = format!(
            "hash mismatch — file changed since last read:\n\n\
             Hash mismatch at line 2 (expected 000, got {0}):\n2:{0}|b",
            LineHash::of("b")
        );
        for (mismatches, said) in [
            (vec![out_of_bounds(), reversed()], wrong.to_owned()),
            (vec![stale()], changed.clone()),
            (
                vec![out_of_bounds(), stale(), reversed()],
                format!("{wrong}\n\n{changed}"),
            ),
        ] {
            assert_eq!(failure(&WriteError::Mismatch(mismatches)), said);
        }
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
    fn edits(path: &str, count: u32, text: &str) -> Outcome {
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
            edits: Vec::new(),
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
            edits: [long].into_iter().chain(short).collect(),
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
                let _ = write!(
                    out,
                    "\n\n... truncated: the echo of {n} {files} left out (budget: {budget}). \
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
            edits: vec![
                crossing(edits("/other/a", 1, "x"), "/other/a"),
                Outcome::failed(Path::new("/r/b"), WriteError::Mismatch(Vec::new())),
            ],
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

    fn texts(sent: &Sent) -> Vec<&str> {
        let lines = sent.lines.lines();
        lines.map(|l| l.split_once('|').unwrap().1).collect()
    }

    #[test]
    fn a_line_that_was_sent_is_cut_where_it_can_be_told_from_the_others() {
        let source = "export const words = {\n  \"settings.mail.digest.title\": \"Weekly digest\",\n  \
                      \"settings.mail.digest.hint\": \"A summary every Monday\",\n  \
                      \"settings.mail.replies.title\": \"Replies\",\n  \
                      // Words that no other line starts with, and more of them.\n};";
        let sent = sent(&lines(source));
        assert!(sent.cut);
        assert_eq!(
            texts(&sent),
            [
                "export const words = {",
                "  \"settings.mail.digest.title\": \"Wee…",
                "  \"settings.mail.digest.hint\": \"A su…",
                "  \"settings.mail.replies.titl…",
                "  // Words that no other…",
                "};",
            ]
        );
    }

    /// An anchor is of the whole line, or an edit by it would be refused.
    #[test]
    fn a_cut_line_keeps_the_anchor_of_the_whole() {
        let source = "é".repeat(200);
        let sent = sent(&lines(&source));
        let anchor = Anchor::of(1, &source);
        assert_eq!(sent.lines, format!("{anchor}|{}…\n", "é".repeat(24)));
    }

    #[test]
    fn lines_that_are_equal_or_short_are_told_apart_by_number_alone() {
        let long = "x".repeat(60);
        for (source, shown, cut) in [
            (
                format!("{long}\n{long}"),
                vec!["x".repeat(24) + "…"; 2],
                true,
            ),
            // The start of another line: nothing of it can go.
            (
                format!("{long}\n{long}y"),
                vec![long.clone(), long + "y"],
                false,
            ),
            // `…` in place of the one character it would hide.
            ("x".repeat(25), vec!["x".repeat(25)], false),
            (
                String::new() + "a\n\nb",
                vec!["a".into(), String::new(), "b".into()],
                false,
            ),
        ] {
            let sent = sent(&lines(&source));
            assert_eq!(texts(&sent), shown, "{source}");
            assert_eq!(sent.cut, cut, "{source}");
        }
    }

    #[test]
    fn an_edits_diff_names_its_lines_and_anchors_each() {
        let run = |first, text: &str| Lines::numbered(first, text.lines());
        let diff = |old, new| super::diff(&Diff::Edits(vec![Hunk { old, new }]));
        assert_eq!(
            diff(run(2, "bbb"), run(2, "BBB")),
            format!(
                "── diff ──\n- {}|bbb\n+ {}|BBB",
                Anchor::of(2, "bbb"),
                Anchor::of(2, "BBB")
            )
        );
        let numbers = |diff: String| -> Vec<String> {
            let lines = diff.lines().skip(1);
            lines.map(|l| l.split(':').next().unwrap().into()).collect()
        };
        let grown = diff(run(2, "b"), run(4, "x\ny\nz"));
        assert_eq!(numbers(grown), ["- 2", "+ 4", "+ 5", "+ 6"]);
        let deleted = diff(run(2, "b\nc"), run(2, ""));
        assert_eq!(numbers(deleted), ["- 2", "- 3"]);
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
        let line = |line: u32, was: &str, content: &str| Edit {
            start: Anchor::of(line, was),
            end: Anchor::of(line, was),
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
                callers_in: Ok(root.clone()),
                server_root: Some(root.clone()),
                diff: true,
            },
        };
        let limit =
            TimeLimit::starting_now(Arc::new(ThreadTracker::new()), Duration::from_secs(3600));
        let bloom = Arc::new(BloomFilterCache::new());
        let report = write::write(request, &bloom, WalkConfig::default(), &limit);

        let whole = print(&report, u64::MAX);
        assert!(
            !whole.contains("\n\n\n") && !whole.ends_with('\n'),
            "one blank line at most, and none at the end: {whole}"
        );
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
        use crate::search::print::tests::{READS, identifiers};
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

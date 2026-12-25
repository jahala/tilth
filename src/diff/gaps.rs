//! Joins the patch lines of one symbol, or of what lies outside symbols, so
//! that none is left out between two of them without a word. It reads
//! nothing.

use tilth_core::LineRange;

use super::parse::{DiffLine, DiffLineKind, Hunk};

/// One line of a change as a reader sees it.
#[derive(Debug, Clone)]
pub(crate) enum ViewLine {
    Line(DiffLine),
    Gap(Gap),
}

/// The lines left out at one place of a view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Gap {
    /// Where they are in the new file; `None` when they are all removed.
    pub lines: Option<LineRange>,
    pub unchanged: u32,
    /// The changed ones, each a line of a smaller symbol.
    pub changed: u32,
}

/// Up to this many unchanged lines are shown where they are missing: the
/// line that counts them would take about the same room.
const SHOWN: u32 = 3;

/// A patch line with its place in both files: the number of the first line
/// of each that is not above it.
pub(super) struct Placed<'a> {
    pub line: &'a DiffLine,
    old: u32,
    new: u32,
}

impl Placed<'_> {
    /// The place right below the line.
    fn below(&self) -> (u32, u32) {
        let step = |other_side| u32::from(self.line.kind != other_side);
        (
            self.old.saturating_add(step(DiffLineKind::Added)),
            self.new.saturating_add(step(DiffLineKind::Removed)),
        )
    }
}

/// Every line of `hunks` in its place.
pub(super) fn placed(hunks: &[Hunk]) -> Vec<Placed<'_>> {
    // Git numbers a side with no lines by the line above it.
    let first = |start: u32, count| start.saturating_add(u32::from(count == 0));
    let mut placed = Vec::new();
    for hunk in hunks {
        let mut at = (
            first(hunk.old_start, hunk.old_count),
            first(hunk.new_start, hunk.new_count),
        );
        for line in &hunk.lines {
            let (old, new) = at;
            let line = Placed { line, old, new };
            at = line.below();
            placed.push(line);
        }
    }
    placed
}

/// The lines a view is about: a symbol's, by its span in each file.
#[derive(Clone, Copy)]
pub(super) struct Region {
    pub old: Option<LineRange>,
    pub new: Option<LineRange>,
}

impl Region {
    /// The view of the lines outside symbols, which any line can part.
    pub const FILE: Self = Self {
        old: LineRange::new(1, u32::MAX),
        new: LineRange::new(1, u32::MAX),
    };

    /// Whether a changed line lies in the region.
    fn holds(self, line: &DiffLine) -> bool {
        let span = match line.kind {
            DiffLineKind::Removed => self.old,
            DiffLineKind::Added | DiffLineKind::Context => self.new,
        };
        span.is_some_and(|span| span.holds(line.line))
    }

    /// Which of the unchanged lines from `(old, new)` to the new line `end`
    /// lie in the region in either file, by their new numbers. Two runs
    /// where a symbol changed its place in the file, and the lines between
    /// its old place and its new one are not its own.
    fn unchanged(self, (old, new): (u32, u32), end: u32) -> impl Iterator<Item = LineRange> {
        let len = end.saturating_sub(new);
        let part = |span: Option<LineRange>, start: u32| {
            span.map_or(0..0, |span| {
                let past = span.last().saturating_add(1).saturating_sub(start);
                span.first().saturating_sub(start)..past.min(len)
            })
        };
        let mut parts = [part(self.old, old), part(self.new, new)];
        parts.sort_unstable_by_key(|part| part.start);
        let [upper, lower] = parts;
        let lower = lower.start.max(upper.end)..lower.end;
        [upper, lower]
            .into_iter()
            .filter(|part| !part.is_empty())
            .filter_map(move |part| LineRange::new(new + part.start, new + part.end - 1))
    }
}

/// The lines of `placed` that `mine` numbers, in order, with what of
/// `region` lies between two of them: a few unchanged lines by their text,
/// where `own_text` has it for the new line of that number, else a count.
pub(super) fn joined<'a>(
    placed: &[Placed],
    mine: &[usize],
    region: Region,
    own_text: impl Fn(u32) -> Option<&'a str>,
) -> Vec<ViewLine> {
    let mut view = Vec::with_capacity(mine.len());
    let mut above: Option<usize> = None;
    for &at in mine {
        if let Some(above) = above {
            for gap in gaps(&placed[above..=at], region) {
                match shown(&gap, &own_text) {
                    Some(lines) => view.extend(lines.into_iter().map(ViewLine::Line)),
                    None => view.push(ViewLine::Gap(gap)),
                }
            }
        }
        view.push(ViewLine::Line(placed[at].line.clone()));
        above = Some(at);
    }
    view
}

/// What of `region` lies between the first and the last of `lines`.
fn gaps(lines: &[Placed], region: Region) -> Vec<Gap> {
    let mut gaps: Vec<Gap> = Vec::new();
    let [first, between @ .., last] = lines else {
        return gaps;
    };
    let changed = between
        .iter()
        .filter(|placed| placed.line.kind != DiffLineKind::Context);
    // A line the patch leaves out between two hunks is as unchanged as a
    // context line, so both are what the changed lines leave between them.
    let mut at = first.below();
    for (placed, is_last) in changed.map(|p| (p, false)).chain([(last, true)]) {
        for lines in region.unchanged(at, placed.new) {
            leave_out(&mut gaps, Some(lines), lines.count(), 0);
        }
        if !is_last && region.holds(placed.line) {
            let is_new = placed.line.kind == DiffLineKind::Added;
            let line = is_new.then_some(LineRange::one(placed.new));
            leave_out(&mut gaps, line, 0, 1);
        }
        at = placed.below();
    }
    gaps
}

/// Counts lines into the last gap, or into one of their own when they do not
/// follow it.
fn leave_out(gaps: &mut Vec<Gap>, lines: Option<LineRange>, unchanged: u32, changed: u32) {
    let follows = |gap: &&mut Gap| match (gap.lines, lines) {
        (Some(above), Some(below)) => above.last() == below.first() - 1,
        _ => true,
    };
    if let Some(gap) = gaps.last_mut().filter(follows) {
        gap.unchanged += unchanged;
        gap.changed += changed;
        gap.lines = match (gap.lines, lines) {
            (Some(above), Some(below)) => Some(above.joined(below)),
            (one, other) => one.or(other),
        };
    } else {
        gaps.push(Gap {
            lines,
            unchanged,
            changed,
        });
    }
}

/// The lines of a gap that is short enough to show, when every one of them
/// is unchanged and `own_text` has it.
fn shown<'a>(gap: &Gap, own_text: impl Fn(u32) -> Option<&'a str>) -> Option<Vec<DiffLine>> {
    let lines = gap.lines?;
    if gap.changed > 0 || gap.unchanged > SHOWN {
        return None;
    }
    lines
        .numbers()
        .map(|line| {
            Some(DiffLine {
                kind: DiffLineKind::Context,
                line,
                content: own_text(line)?.to_owned(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::parse::parse_unified_diff;
    use crate::diff::sides::Source;
    use crate::diff::tests::{commit_all, diff_at, repo_with, uncommitted, write_files};
    use crate::git::tests::{git, repo};
    use std::fs;
    use tilth_core::program::shown;

    /// The gaps of the view of the lines `mine` numbers of a patch, of a file
    /// each of whose lines reads `text`. The hunks have no context, as in
    /// `git diff -U0`, so what lies between them is missing.
    fn gaps_of(hunks: &str, mine: &[usize], region: Region) -> Vec<Gap> {
        let file = parse_unified_diff(&format!("--- a/f\n+++ b/f\n{hunks}")).remove(0);
        let view = joined(&placed(&file.hunks), mine, region, |_| Some("text"));
        let gaps = view.into_iter().filter_map(|line| match line {
            ViewLine::Gap(gap) => Some(gap),
            ViewLine::Line(_) => None,
        });
        gaps.collect()
    }

    /// The new file has lines 2 to 4 between the edits, and the old one a
    /// removed line among them, which is another symbol's.
    #[test]
    fn a_short_gap_with_a_changed_line_is_counted_not_shown() {
        let hunks = "@@ -1 +1 @@\n-a\n+A\n@@ -4 +3,0 @@\n-x\n@@ -6 +5 @@\n-c\n+C\n";
        let gap = Gap {
            lines: LineRange::new(2, 4),
            unchanged: 3,
            changed: 1,
        };
        assert_eq!(gaps_of(hunks, &[0, 1, 3, 4], Region::FILE), [gap]);
    }

    /// A symbol of the old lines 1 to 5 is now at the new lines 9 to 14. Of
    /// the unchanged lines between its removed and its added line, the last
    /// four of its old place and the first four of its new one are its own.
    #[test]
    fn lines_between_the_old_and_the_new_place_of_a_symbol_are_not_its_own() {
        let region = Region {
            old: LineRange::new(1, 5),
            new: LineRange::new(9, 14),
        };
        let gap = |first, last| Gap {
            lines: LineRange::new(first, last),
            unchanged: 4,
            changed: 0,
        };
        assert_eq!(
            gaps_of("@@ -1 +0,0 @@\n-a\n@@ -13,0 +13 @@\n+b\n", &[0, 1], region),
            [gap(1, 4), gap(9, 12)]
        );
    }

    /// `fn long() {`, then `lines` lines `let xN = 0;`, where the ones `edited`
    /// numbers are 1, then `}`. A line's N is its number in the file.
    fn long_fn(lines: u32, edited: &[u32]) -> String {
        let body = (2..lines + 2).map(|n| {
            let value = u8::from(edited.contains(&n));
            format!("    let x{n} = {value};\n")
        });
        format!("fn long() {{\n{}}}\n", body.collect::<String>())
    }

    /// The function view of `long` after `edited` lines of it changed.
    fn long_fn_view(edited: &[u32]) -> String {
        let dir = repo_with(&[("a.rs", &long_fn(30, &[]))]);
        write_files(dir.path(), &[("a.rs", &long_fn(30, edited))]);
        diff_at(dir.path(), Source::Uncommitted, Some("a.rs:long")).unwrap()
    }

    /// Three lines or fewer between two hunks print in place.
    #[test]
    fn a_few_lines_between_two_hunks_are_printed() {
        for (second, between) in [(11, 1), (13, 3)] {
            let out = long_fn_view(&[3, second]);
            assert!(!out.contains("..."), "{out}");
            for n in 7..7 + between {
                let line = format!("\n    {n:>3}|     let x{n} = 0;\n");
                assert!(out.contains(&line), "{n}:\n{out}");
            }
        }
    }

    /// More are counted, and named so a reader can ask for them.
    #[test]
    fn many_lines_between_two_hunks_are_counted_in_their_place() {
        let out = long_fn_view(&[3, 14]);
        let gap = "      6|     let x6 = 0;\n  ... 4 unchanged lines (L7-10)\n     11|     let x11 = 0;\n";
        assert!(out.contains(gap), "{out}");
    }

    /// A changed member's lines are not its type's, so the type's block says
    /// where they are missing and that they changed.
    #[test]
    fn a_type_counts_the_lines_of_its_changed_members() {
        let of = |n: u8| {
            format!(
                "class A {{\n  first = {n};\n  run() {{\n    return {n};\n  }}\n  last = {n};\n}}\n"
            )
        };
        let dir = repo_with(&[("a.ts", &of(1))]);
        write_files(dir.path(), &[("a.ts", &of(2))]);
        let out = diff_at(dir.path(), Source::Uncommitted, Some("a.ts:A")).unwrap();
        let gap = "\n  ... 2 unchanged lines and 2 changed lines in symbols of their own (L3-5)\n";
        assert!(out.contains(gap), "{out}");
    }

    /// A function of `name` with an attribute, and a line for each of `steps`.
    fn stepped(name: &str, steps: &[String]) -> Vec<String> {
        let head = ["#[inline]".to_owned(), format!("fn {name}() -> u8 {{")];
        let tail = ["    2", "}", ""].map(str::to_owned);
        [&head[..], steps, &tail[..]].concat()
    }

    /// `let` lines, each of `word` and its number.
    fn steps(word: &str, count: u32) -> Vec<String> {
        (0..count)
            .map(|n| format!("    let {word}{n} = 0;"))
            .collect()
    }

    /// The parts of a file with the shapes this repository's changes have:
    /// imports, a type, its members, two functions and nested tests.
    fn module() -> [Vec<String>; 6] {
        let lines = |text: &str| text.lines().map(str::to_owned).collect::<Vec<_>>();
        [
            lines(
                "use std::fmt;\nuse std::io;\n\nstruct Table {\n    rows: u8,\n    cells: u8,\n}\n",
            ),
            lines("\nimpl Table {\n    // Rows.\n"),
            lines(
                "    fn row(&self) -> u8 {\n        let a = 0;\n        let b = 0;\n        a + b\n    }",
            ),
            lines("    // Cells.\n    fn cell(&self) -> u8 {\n        1\n    }\n}\n"),
            [
                stepped("run", &steps("step", 14)),
                stepped("last", &steps("end", 3)),
            ]
            .concat(),
            lines(
                "mod tests {\n    fn checks() {\n        let c = 0;\n        let d = 0;\n    }\n}\n",
            ),
        ]
    }

    /// Changes of [`module`]: two lines edited, at many distances; and whole
    /// functions removed, moved or replaced beside an edit.
    fn module_changes() -> Vec<Vec<String>> {
        let edit = |line: &mut String| line.push_str(" // edited");
        let mut changes = Vec::new();
        let count = module().concat().len();
        for apart in [2, 8, 9, 11, 14, 25] {
            for first in (0..count - apart).step_by(4) {
                let mut lines = module().concat();
                edit(&mut lines[first]);
                edit(&mut lines[first + apart]);
                changes.push(lines);
            }
        }
        let mut change = |alter: &dyn Fn(&mut [Vec<String>; 6])| {
            let mut parts = module();
            alter(&mut parts);
            changes.push(parts.concat());
        };
        change(&|parts| {
            edit(&mut parts[1][1]);
            parts[2].clear();
            edit(&mut parts[3][0]);
        });
        change(&|parts| {
            edit(&mut parts[4][5]);
            parts.swap(0, 4);
        });
        // `run` gives way to a function that keeps some of its lines, and in
        // the second change goes on, edited, further down.
        let mut others = steps("step", 14);
        for at in [0, 1, 2, 3, 7, 8, 9, 10] {
            others[at] = format!("    call_{at}(the, other, function, {at});");
        }
        let start = stepped("start", &others);
        change(&|parts| parts[4] = [start.clone(), stepped("last", &steps("end", 3))].concat());
        change(&|parts| {
            let mut run = stepped("run", &steps("step", 14));
            edit(&mut run[4]);
            let last = stepped("last", &steps("end", 3));
            parts[4] = [start.clone(), run, last].concat();
        });
        changes
    }

    /// Between the first and the last line a view prints, it prints or counts
    /// every line of its symbol, and of the whole file for the lines outside
    /// symbols. What there is to count comes from git, which prints the whole
    /// file around a change when asked for that much context.
    #[test]
    fn a_view_leaves_no_line_out_without_a_word() {
        let changes = module_changes();
        let dir = repo();
        let write = |text: &dyn Fn(usize) -> String| {
            for at in 0..changes.len() {
                // Code, and the same lines as text with no symbols.
                for file in [format!("m{at}.rs"), format!("m{at}.txt")] {
                    fs::write(dir.path().join(file), text(at)).unwrap();
                }
            }
        };
        write(&|_| module().concat().join("\n"));
        commit_all(dir.path(), "base");
        write(&|at| changes[at].join("\n"));

        let whole = git(dir.path(), &["diff", "--no-renames", "-U100000"]);
        let whole = parse_unified_diff(&whole);
        let files = uncommitted(dir.path()).files;
        assert_eq!(files.len(), 2 * changes.len());
        let (mut unchanged, mut changed) = (0, 0);
        for (file, whole) in files.iter().zip(&whole) {
            assert_eq!(file.path, whole.path);
            let symbols = file.changed_symbols().map(|c| {
                let name = format!("{} of {}", c.qualified_name(), shown::path(&file.path));
                (name, [c.spans.before(), c.spans.after()], &c.lines)
            });
            let outside = shown::path(&file.path).to_string();
            let everywhere = [LineRange::new(1, u32::MAX); 2];
            for (name, spans, view) in symbols.chain([(outside, everywhere, &file.other_lines)]) {
                for line in view {
                    if let ViewLine::Gap(gap) = line {
                        unchanged += gap.unchanged;
                        changed += gap.changed;
                    }
                }
                assert_accounts_for_each_line(&name, spans, view, &whole.hunks[0].lines);
            }
        }
        assert!(
            unchanged > 0 && changed > 0,
            "the changes reach both counts"
        );
    }

    /// Walks `whole`, every line of a file's change in order, beside `view`,
    /// what is shown of the symbol with `spans` in the old and the new file.
    fn assert_accounts_for_each_line(
        name: &str,
        spans: [Option<LineRange>; 2],
        view: &[ViewLine],
        whole: &[DiffLine],
    ) {
        let holds = |span: Option<LineRange>, n: u32| span.is_some_and(|span| span.holds(n));
        let shown = |line: &DiffLine| {
            view.iter().position(
                |v| matches!(v, ViewLine::Line(l) if (l.kind, l.line) == (line.kind, line.line)),
            )
        };
        let mut old = 1;
        let mut last_shown: Option<usize> = None;
        let mut missed: Vec<&DiffLine> = Vec::new();
        for line in whole {
            let is_mine = match line.kind {
                DiffLineKind::Removed => holds(spans[0], line.line),
                DiffLineKind::Added => holds(spans[1], line.line),
                DiffLineKind::Context => holds(spans[1], line.line) || holds(spans[0], old),
            };
            old += u32::from(line.kind != DiffLineKind::Added);
            let Some(at) = shown(line) else {
                missed.extend(is_mine.then_some(line));
                continue;
            };
            if let Some(last) = last_shown {
                let gaps = view[last + 1..at].iter().map(|v| match v {
                    ViewLine::Gap(gap) => gap,
                    ViewLine::Line(l) => panic!("{name}: {l:?} is out of place: {view:#?}"),
                });
                let gaps: Vec<&Gap> = gaps.collect();
                let (unchanged, changed): (Vec<&DiffLine>, Vec<&DiffLine>) =
                    missed.iter().partition(|l| l.kind == DiffLineKind::Context);
                let counted = (
                    gaps.iter().map(|g| g.unchanged as usize).sum(),
                    gaps.iter().map(|g| g.changed as usize).sum(),
                );
                assert_eq!(
                    (unchanged.len(), changed.len()),
                    counted,
                    "{name}: {view:#?}"
                );
                let named = gaps.iter().filter_map(|g| g.lines);
                let named: Vec<u32> = named.flat_map(LineRange::numbers).collect();
                let in_new = missed.iter().filter(|l| l.kind != DiffLineKind::Removed);
                let in_new: Vec<u32> = in_new.map(|l| l.line).collect();
                assert_eq!(named, in_new, "{name}: {view:#?}");
            }
            missed.clear();
            last_shown = Some(at);
        }
    }

    /// A patch file comes with no file to read the missing lines from.
    #[test]
    fn a_patch_counts_even_a_few_lines_between_its_hunks() {
        let dir = repo();
        let patch = "--- a/n.md\n+++ b/n.md\n@@ -1,1 +1,1 @@\n-a\n+b\n@@ -3,1 +3,1 @@\n-c\n+d\n";
        write_files(dir.path(), &[("p.patch", patch)]);
        let source = Source::Patch("p.patch".into());
        let out = diff_at(dir.path(), source, Some("n.md")).unwrap();
        assert!(
            out.contains("+   1| b\n  ... 1 unchanged line (L2)\n"),
            "{out}"
        );
    }
}

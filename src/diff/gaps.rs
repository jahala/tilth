//! Joins the patch lines of one symbol, or of what lies outside symbols, so
//! that none is left out between two of them without a word. It reads
//! nothing.

use tilth_core::LineRange;

use super::parse::{DiffLine, DiffLineKind, Hunk};

/// One line of a change as a reader sees it.
#[derive(Debug, Clone)]
pub enum ViewLine {
    Line(DiffLine),
    Gap(Gap),
}

/// The lines left out at one place of a view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gap {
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
}

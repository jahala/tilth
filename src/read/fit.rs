//! Cuts what a read prints of one file to its budget: the text it was asked
//! for by its lines, in the order asked, and an outline or a listing by its
//! rows. The longest prefix that fits is kept, so a larger budget keeps every
//! line a smaller one kept. It reads nothing.

use std::borrow::{Borrow, Cow};
use std::iter::once;

use tilth_core::LineRange;

use crate::fit::{Room, bytes, counted, left_out, longest};
use crate::format::section;
use crate::types::estimate_tokens;

/// The text a read was asked for, before a budget cuts it.
pub(super) struct Text<'a> {
    /// Printed under any budget.
    pub head: String,
    /// In the order asked.
    pub blocks: Vec<Lines<'a>>,
    pub holds: Holds,
}

/// What each printed line of a [`Text`] is.
#[derive(Clone, Copy)]
pub(super) enum Holds {
    Line,
    Declaration,
}

/// Lines of the file that print together.
pub(super) struct Lines<'a> {
    /// Printed with the first line, so it carries its own blank line.
    pub heading: String,
    /// The lines as they print, each ending in a newline but maybe the last.
    pub text: Cow<'a, str>,
    /// The number each of them has in the file, ascending.
    pub numbers: Vec<u32>,
    /// The last line to read for all that follows any of them.
    pub end: u32,
}

impl<'a> Text<'a> {
    /// `text`, one run of lines, a blank line under `head`.
    pub(super) fn of(
        head: String,
        holds: Holds,
        text: Cow<'a, str>,
        numbers: Vec<u32>,
        end: u32,
    ) -> Self {
        let heading = "\n\n".to_owned();
        let lines = Lines {
            heading,
            text,
            numbers,
            end,
        };
        Self {
            head,
            blocks: vec![lines],
            holds,
        }
    }

    /// The bytes of the whole text.
    pub(super) fn len(&self) -> usize {
        let blocks = self.blocks.iter();
        let blocks: usize = blocks.map(|b| b.heading.len() + b.text.len()).sum();
        self.head.len() + blocks
    }

    pub(super) fn fits(&self, budget: u64) -> bool {
        self.len() <= bytes(budget)
    }

    pub(super) fn whole(&self) -> String {
        let mut out = String::with_capacity(self.len());
        out.push_str(&self.head);
        for block in &self.blocks {
            out.push_str(&block.heading);
            out.push_str(&block.text);
        }
        out
    }

    /// The head, the most first lines that fit `room` with it, and a last
    /// line that says what is left out `of` the text and how to read it. The
    /// whole text where it fits, and no line of it where none does.
    pub(super) fn cut(&self, room: Room, of: &str) -> String {
        if self.fits(room.tokens) {
            return self.whole();
        }
        let budget = room.budget;
        let room = bytes(room.tokens);
        // Where the head and the first n lines end, for each n in the room.
        let mut end = 0;
        let ends: Vec<usize> = once(self.head.len())
            .chain(self.lines().map(|parts| parts.map(str::len).iter().sum()))
            .map(|len: usize| {
                end += len;
                end
            })
            .take_while(|&end| end <= room)
            .collect();
        // The closing line shrinks as ranges leave it, by more than a short
        // line adds, so the search goes down from the most lines and not by
        // halves, as `fit::prefix` would.
        let kept = (0..ends.len())
            .rev()
            .find(|&kept| ends[kept] + self.closing(kept, budget, of).len() <= room)
            .unwrap_or(0);
        let mut out = self.head.clone();
        out.extend(self.lines().take(kept).flatten());
        out.push_str(&self.closing(kept, budget, of));
        out
    }

    fn total(&self) -> usize {
        self.blocks.iter().map(|block| block.numbers.len()).sum()
    }

    /// Each line as it prints, after the heading it prints with, if any.
    fn lines(&self) -> impl Iterator<Item = [&str; 2]> {
        self.blocks.iter().flat_map(|block| {
            let headings = once(block.heading.as_str()).chain(std::iter::repeat(""));
            let lines = block.text.split_inclusive('\n');
            headings.zip(lines).map(|(heading, line)| [heading, line])
        })
    }

    /// What a text cut to its first `kept` lines ends with. A next line that
    /// a read from it on would not show in `budget` either needs a larger one
    /// or is passed over. `of` is left out where no line stands between it
    /// and the head.
    fn closing(&self, kept: usize, budget: u64, of: &str) -> String {
        let need = self.needs(kept);
        let of = if kept == 0 { "" } else { of };
        self.closing_with(kept, budget, of, (need > budget).then_some(need))
    }

    /// The [`closing`](Self::closing) that says what budget the next line
    /// needs, if any.
    fn closing_with(&self, kept: usize, budget: u64, of: &str, need: Option<u64>) -> String {
        let rest = self.rest(kept);
        let next = rest.first().map_or(0, |lines| lines.first());
        let count = self.total() - kept;
        let what = match self.holds {
            Holds::Line => counted([(count, ("line", "lines"))]) + of,
            Holds::Declaration => {
                let count = counted([(count, ("declaration", "declarations"))]);
                format!("{count}{of} from line {next} on")
            }
        };
        let how = match (need, self.holds) {
            (None, Holds::Line) => format!("Read on with {}.", section(&rest)),
            // A section shows the text of its lines, not their declarations.
            (None, Holds::Declaration) => format!("Raise budget, or read {}.", section(&rest)),
            (Some(need), _) => match self.rest(kept + 1).as_slice() {
                [] => format!("Line {next} needs a budget of {need}."),
                after => format!(
                    "Line {next} needs a budget of {need}; read on after it with {}.",
                    section(after)
                ),
            },
        };
        let gap = if kept == 0 { "\n\n" } else { "\n" };
        format!("{gap}{}", left_out(&what, Some(budget), &how))
    }

    /// A budget in which a read from the line after the first `kept` on
    /// shows that line, whatever follows it. The closing line is measured
    /// with its numbers at their widest, which leaves room for the longer
    /// header and the line numbers of a `section` read.
    fn needs(&self, kept: usize) -> u64 {
        let closing = self.closing_with(kept + 1, u64::MAX, "", Some(u64::MAX));
        estimate_tokens((self.head.len() + self.line_len(kept) + closing.len()) as u64)
    }

    /// The bytes the line after the first `kept` prints in.
    fn line_len(&self, kept: usize) -> usize {
        let line = self.lines().nth(kept);
        line.map_or(0, |parts| parts.map(str::len).iter().sum())
    }

    /// The lines of the file to read for what the first `kept` leave out:
    /// the rest of the block they end in, and each block after it.
    fn rest(&self, mut kept: usize) -> Vec<LineRange> {
        let mut rest = Vec::new();
        for block in &self.blocks {
            match block.numbers.get(kept) {
                Some(&from) => {
                    rest.extend(LineRange::new(from, block.end));
                    kept = 0;
                }
                None => kept -= block.numbers.len(),
            }
        }
        rest
    }
}

/// `head`, a blank line, and the most first `rows`, a line each, that fit
/// `budget` above what `closing` ends them with; the head and that closing
/// alone when no row does.
pub(super) fn rows<S: Borrow<str>>(
    head: &str,
    rows: &[S],
    budget: u64,
    closing: impl Fn(usize) -> String,
) -> String {
    let bare = |kept: usize| match &rows[..kept] {
        [] => head.to_owned(),
        rows => format!("{head}\n\n{}", rows.join("\n")),
    };
    longest(rows.len(), budget, bare, |kept| bare(kept) + &closing(kept))
}

#[cfg(test)]
mod tests;

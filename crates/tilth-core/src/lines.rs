//! Lines and ranges of them, and the one step from a tree's rows to them.
//!
//! A row is a `usize` from 0, as a tree and a slice of lines count. A line is
//! a `u32` from 1, as everything tilth answers does.

use std::ops::RangeInclusive;

use tree_sitter::{Node, Point, Range};

/// The lines from a first one to a last, counted from 1, both included. It
/// holds at least one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LineRange {
    first: u32,
    last: u32,
}

impl LineRange {
    /// The lines from `first` to `last`. `None` where that is no line: `first`
    /// is 0, or after `last`.
    #[must_use]
    pub const fn new(first: u32, last: u32) -> Option<Self> {
        if first == 0 || last < first {
            return None;
        }
        Some(Self { first, last })
    }

    /// `line` alone. Lines count from 1, so 0 is taken for the first.
    #[must_use]
    pub fn one(line: u32) -> Self {
        let line = line.max(1);
        Self {
            first: line,
            last: line,
        }
    }

    /// The first line.
    #[must_use]
    pub const fn first(self) -> u32 {
        self.first
    }

    /// The last line, which the range holds.
    #[must_use]
    pub const fn last(self) -> u32 {
        self.last
    }

    /// How many lines it holds.
    #[must_use]
    pub const fn count(self) -> u32 {
        self.last - self.first + 1
    }

    /// Whether it holds `line`.
    #[must_use]
    pub const fn holds(self, line: u32) -> bool {
        self.first <= line && line <= self.last
    }

    /// Whether it holds every line of `other`.
    #[must_use]
    pub const fn holds_all(self, other: Self) -> bool {
        self.first <= other.first && other.last <= self.last
    }

    /// The lines from the first of either to the last of either, with those
    /// between the two.
    #[must_use]
    pub fn joined(self, other: Self) -> Self {
        Self {
            first: self.first.min(other.first),
            last: self.last.max(other.last),
        }
    }

    /// The number of each line, in order.
    #[must_use]
    pub const fn numbers(self) -> RangeInclusive<u32> {
        self.first..=self.last
    }

    /// Those of `lines`, all the lines of a text, that it holds.
    #[must_use]
    pub fn of<T>(self, lines: &[T]) -> &[T] {
        let end = lines.len().min(self.last as usize);
        lines.get(self.first as usize - 1..end).unwrap_or_default()
    }
}

/// Where a line of a text starts, for the ranges of whole lines a parser reads.
#[derive(Clone, Copy, Default)]
pub(crate) struct LineStart {
    pub(crate) byte: usize,
    pub(crate) row: usize,
}

impl LineStart {
    /// Where the line below this one starts, whose text is `line`.
    pub(crate) const fn after(self, line: &str) -> Self {
        Self {
            byte: self.byte + line.len(),
            row: self.row + 1,
        }
    }

    /// The lines from this one up to `end`.
    pub(crate) const fn to(self, end: Self) -> Range {
        Range {
            start_byte: self.byte,
            end_byte: end.byte,
            start_point: Point::new(self.row, 0),
            end_point: Point::new(end.row, 0),
        }
    }
}

/// The line `node` starts on.
#[must_use]
pub fn line_of(node: Node) -> u32 {
    line_at(node.start_position())
}

/// The lines `node` holds text on.
#[must_use]
pub fn lines_of(node: Node) -> LineRange {
    lines_between(node.start_position(), node.end_position())
}

/// The lines of the text from `start` up to `end`. One that ends at column 0
/// ends with the line break before it, and holds nothing of the line `end` is
/// on: a Rust line comment, a C `#define` and a Markdown section do.
#[must_use]
pub fn lines_between(start: Point, end: Point) -> LineRange {
    let (first, last) = (line_at(start), line_at(end));
    LineRange {
        first,
        last: if end.column == 0 && last > first {
            last - 1
        } else {
            last
        },
    }
}

/// The lines from the one `start` is on through the one `end` is on, though
/// a text that ends at column 0 holds nothing of the last.
///
/// Search, call sites and the diff's look-up of a declaration count this way,
/// so the lines they give a C `#define` take in the one after it. For all
/// else, [`lines_between`].
#[must_use]
pub fn lines_through(start: Point, end: Point) -> LineRange {
    LineRange::one(line_at(start)).joined(LineRange::one(line_at(end)))
}

fn line_at(point: Point) -> u32 {
    point.row as u32 + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(first: u32, last: u32) -> LineRange {
        LineRange::new(first, last).unwrap()
    }

    #[test]
    fn a_range_starts_at_line_1_or_below_and_does_not_end_before_it_starts() {
        assert_eq!(LineRange::new(0, 3), None);
        assert_eq!(LineRange::new(4, 3), None);
        assert_eq!(LineRange::new(3, 3), Some(LineRange::one(3)));
        assert_eq!(LineRange::one(0), LineRange::one(1));
    }

    #[test]
    fn a_range_holds_its_first_and_last_line() {
        let lines = range(3, 5);
        assert_eq!(lines.count(), 3);
        assert_eq!(Vec::from_iter(lines.numbers()), [3, 4, 5]);
        let held = (0..8).filter(|&line| lines.holds(line));
        assert_eq!(Vec::from_iter(held), [3, 4, 5]);
        assert!(lines.holds_all(lines) && lines.holds_all(range(4, 5)));
        assert!(!lines.holds_all(range(2, 4)) && !lines.holds_all(range(4, 6)));
    }

    #[test]
    fn joined_ranges_hold_what_lies_between_them() {
        assert_eq!(range(7, 9).joined(range(2, 3)), range(2, 9));
        assert_eq!(range(2, 9).joined(range(3, 4)), range(2, 9));
    }

    #[test]
    fn a_range_takes_the_lines_a_text_has_of_it() {
        let text = ["a", "b", "c"];
        assert_eq!(range(2, 3).of(&text), ["b", "c"]);
        assert_eq!(range(3, 9).of(&text), ["c"]);
        assert_eq!(range(4, 9).of(&text), [""; 0]);
        assert_eq!(range(6, 9).of(&text), [""; 0]);
    }

    #[test]
    fn an_end_at_column_0_takes_no_line_but_the_first() {
        let at = |row, column| Point { row, column };
        assert_eq!(lines_between(at(0, 0), at(2, 1)), range(1, 3));
        assert_eq!(lines_between(at(0, 0), at(2, 0)), range(1, 2));
        assert_eq!(lines_between(at(2, 0), at(2, 0)), range(3, 3));
        assert_eq!(lines_through(at(0, 0), at(2, 0)), range(1, 3));
    }
}

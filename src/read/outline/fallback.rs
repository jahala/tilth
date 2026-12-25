//! The first and last lines of a file that has no outline: a log, or a
//! file of unknown type.

use crate::fit::lines_left_out;
use crate::read::ends::{Ends, Shape};

/// The view of an unknown file type: its first 50 lines and its last 10.
pub(crate) const OTHER: Shape = Shape { head: 50, tail: 10 };

/// The view of a log file: its first 10 lines and its last 5.
pub(crate) const LOG: Shape = Shape { head: 10, tail: 5 };

/// The whole text when the ends are all of it, and otherwise the first
/// lines, a line on the ones left out, then the last lines.
pub(crate) fn excerpt(ends: &Ends<'_>) -> String {
    let (head, tail) = (ends.head(), ends.tail());
    let Some(between) = ends.between() else {
        return format!("{head}{tail}");
    };
    let gap = lines_left_out(between, ("line", "lines"), None);
    let [head, tail] = [&head, &tail].map(|end| end.lines().collect::<Vec<_>>().join("\n"));
    format!("{head}\n\n{gap}\n\n{tail}")
}

//! The outline of a CSV or TSV file: its columns, its row count, and its
//! first and last rows.

use crate::fit::lines_left_out;
use crate::read::ends::{Ends, Shape};

/// The CSV/TSV view: the header line and 5 rows, then the last 3 rows.
pub(crate) const TABULAR: Shape = Shape { head: 6, tail: 3 };

/// The CSV/TSV outline of a text's [`TABULAR`] ends: column headers, row
/// count, the first 5 rows and the last 3. A text with more rows than the
/// outline shows has a line on the ones left out.
pub(crate) fn render(ends: &Ends<'_>) -> String {
    let head = ends.head();
    let head: Vec<&str> = head.lines().collect();
    let Some((columns, rows)) = head.split_first() else {
        return "(empty)".to_string();
    };
    let tail = ends.tail();
    let tail: Vec<&str> = tail.lines().collect();
    let total = ends.total();

    let mut out = Vec::new();
    out.push(format!("columns: {columns}"));
    out.push(format!("rows: {}", total - 1));
    out.push(String::new());
    out.extend(rows.iter().map(ToString::to_string));
    if let Some(between) = ends.between() {
        out.push(lines_left_out(between, ("row", "rows"), None));
        out.push(String::new());
    }
    out.extend(tail.iter().map(ToString::to_string));
    out.join("\n")
}

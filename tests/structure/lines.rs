//! A row of a tree becomes a line in one file.
//!
//! A row counts from 0 and a line from 1, and a node that ends at column 0
//! holds nothing of the row it ends on. `lines.rs` of `tilth-core` says both
//! once; written again beside it, the second is what gets left out.

use std::path::Path;

use crate::source::{Token, files, production};

const CRATES: [&str; 3] = ["src/lib.rs", "src/main.rs", "crates/tilth-core/src/lib.rs"];

const LINES: &str = "crates/tilth-core/src/lines.rs";

/// Each `row` in `code` that is made a line where it stands: cast to the type
/// of one, or counted one up from a point's.
fn made_lines<'c, 'a>(code: &'c [Token<'a>]) -> Vec<&'c Token<'a>> {
    let is_made = |&at: &usize| {
        let mut after = code[at + 1..].iter().map(|token| token.text);
        let next = after.find(|&text| text != ")");
        let of_a_point = at > 0 && code[at - 1].text == ".";
        code[at].text == "row" && (next == Some("as") || (of_a_point && next == Some("+")))
    };
    let made = (0..code.len()).filter(is_made);
    made.map(|at| &code[at]).collect()
}

#[test]
fn only_one_file_makes_a_line_of_a_row() {
    let files = CRATES.into_iter().flat_map(files);
    let mut faults = Vec::new();
    let mut seen = false;
    for file in files {
        let code = file.code();
        let made = made_lines(&code);
        if file.path == Path::new(LINES) {
            seen = !made.is_empty();
            continue;
        }
        let path = file.path.display();
        faults.extend(
            made.iter()
                .map(|row| format!("{path}:{}: `{}`", row.line, row.item)),
        );
    }
    assert!(seen, "{LINES} makes no line of a row");
    assert!(
        faults.is_empty(),
        "take a node's lines from `line_of`, `lines_of` or `lines_between` of {LINES}:\n{}",
        faults.join("\n")
    );
}

#[test]
fn every_row_made_a_line_is_seen() {
    let source = "\
        fn cast(node: Node) -> u32 { node.start_position().row as u32 + 1 }\n\
        fn inside(node: Node) -> u32 { (node.end_position().row + 1) as u32 }\n\
        fn around(point: Point) -> u32 { (point.row) as u32 }\n\
        fn counted(point: Point) -> usize { point.row + 1 }\n\
        fn named(row: usize) -> u32 { row as u32 + 1 }\n\
        fn none(a: Point, row: usize) { a.row == row; lines[a.row]; row + 1; arrow as u32; }\n\
        // point.row as u32\n\
        #[cfg(test)]\n\
        fn tests(point: Point) { point.row as u32; }\n";
    let code = production(source, 0);
    let made = made_lines(&code);
    let items: Vec<&str> = made.iter().map(|token| token.item).collect();
    assert_eq!(items, ["cast", "inside", "around", "counted", "named"]);
}

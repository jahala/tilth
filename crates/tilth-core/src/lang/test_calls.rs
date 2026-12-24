//! The suites and cases of a test file whose tests are calls, as most
//! languages write them.

use crate::types::{TestEntry, TestKind};

/// The suites and cases of a language whose tests are calls that name them:
/// `describe`, `context`, `it`, `test` and `specify`.
pub(crate) fn called_tests(root: tree_sitter::Node, text: &str) -> Vec<TestEntry> {
    let lines: Vec<&str> = text.lines().collect();
    let mut entries = Vec::new();
    extract_test_calls(root, &lines, 0, &mut entries);
    entries
}

/// Recursively find describe/it/test call expressions.
fn extract_test_calls(
    node: tree_sitter::Node,
    lines: &[&str],
    depth: usize,
    entries: &mut Vec<TestEntry>,
) {
    let kind = node.kind();

    // Look for call expressions: describe(...), it(...), test(...)
    if kind == "call_expression" || kind == "expression_statement" {
        if let Some((callee, name)) = extract_test_name(node, lines) {
            let test_kind = if callee.starts_with("describe") || callee.starts_with("context") {
                TestKind::Suite
            } else {
                TestKind::Case
            };
            entries.push(TestEntry {
                name,
                callee,
                kind: test_kind,
                start_line: node.start_position().row as u32 + 1,
                end_line: node.end_position().row as u32 + 1,
                depth: u8::try_from(depth).unwrap_or(u8::MAX),
            });

            // Recurse into the callback body for nested describes
            if test_kind == TestKind::Suite {
                let mut cursor = node.walk();
                for child in node.children(&mut cursor) {
                    extract_test_calls(child, lines, depth + 1, entries);
                }
                return;
            }
        }
    }

    // Recurse
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        extract_test_calls(child, lines, depth, entries);
    }
}

/// Extract the function name and first string argument from a call expression.
/// Returns `(callee, title)`, the title with its quotes stripped.
fn extract_test_name(node: tree_sitter::Node, lines: &[&str]) -> Option<(String, String)> {
    let mut cursor = node.walk();

    // Find the function name
    let func = node.children(&mut cursor).find(|c| {
        let k = c.kind();
        k == "identifier" || k == "member_expression" || k == "call_expression"
    })?;

    let func_text = get_node_text(func, lines);
    if !matches!(
        func_text.as_str(),
        "describe" | "it" | "test" | "context" | "specify"
    ) {
        return None;
    }

    // Find the first string argument
    let mut cursor2 = node.walk();
    let args = node
        .children(&mut cursor2)
        .find(|c| c.kind() == "arguments")?;

    let mut cursor3 = args.walk();
    let first_arg = args.children(&mut cursor3).find(|c| {
        let k = c.kind();
        k == "string" || k == "template_string" || k == "string_literal"
    })?;

    let arg_text = get_node_text(first_arg, lines);
    // Strip quotes
    let cleaned = arg_text
        .trim_matches('"')
        .trim_matches('\'')
        .trim_matches('`');

    Some((func_text, cleaned.to_string()))
}

fn get_node_text(node: tree_sitter::Node, lines: &[&str]) -> String {
    let row = node.start_position().row;
    let col_start = node.start_position().column;
    let end_row = node.end_position().row;

    if row < lines.len() && row == end_row {
        let col_end = node.end_position().column.min(lines[row].len());
        lines[row][col_start..col_end].to_string()
    } else if row < lines.len() {
        lines[row][col_start..].to_string()
    } else {
        String::new()
    }
}

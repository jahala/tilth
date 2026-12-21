use tilth_core::{TestEntry, TestKind};

/// A test file's outline: its suites and cases, nested, at most `max_lines`
/// of them.
#[must_use]
pub fn outline(tests: &[TestEntry], max_lines: usize) -> String {
    let rendered: Vec<String> = tests
        .iter()
        .take(max_lines)
        .map(|e| {
            let indent = "  ".repeat(usize::from(e.depth));
            let label = match e.kind {
                TestKind::Suite => "suite",
                TestKind::Case => "test",
            };
            format!(
                "{indent}[{}] {label}: {}(\"{}\")",
                e.start_line, e.callee, e.name
            )
        })
        .collect();

    rendered.join("\n")
}

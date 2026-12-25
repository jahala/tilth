//! The outline of a Markdown text: a row for each heading, with the lines of
//! its section.

use tilth_core::program::markdown::{Heading, Markdown};
use tilth_core::program::types::truncate_str;

use super::READ_LINES;
use crate::fit::{counted, left_out};

/// The first `max_lines` headings of `content`, how many fenced code blocks it
/// holds, and a line on the headings past `max_lines`.
pub fn outline(content: &str, max_lines: usize) -> String {
    let Some(Markdown {
        headings,
        code_blocks,
    }) = Markdown::of(content)
    else {
        return String::new();
    };
    let mut rows: Vec<String> = headings.iter().take(max_lines).map(row).collect();
    let past_cap = headings.len() - rows.len();
    if code_blocks > 0 {
        rows.push(format!("\n({code_blocks} code blocks)"));
    }
    if past_cap > 0 {
        let what = counted([(past_cap, ("heading", "headings"))]);
        rows.push(format!("\n{}", left_out(&what, None, READ_LINES)));
    }
    rows.join("\n")
}

/// `[12-30]   ## Usage`, indented by its level.
fn row(heading: &Heading) -> String {
    let level = usize::from(heading.level);
    let indent = "  ".repeat(level - 1);
    let hashes = "#".repeat(level);
    let (first, last) = (heading.section.first(), heading.section.last());
    let text = &heading.text;
    if text.len() > 80 {
        let text = truncate_str(text, 77);
        return format!("[{first}-{last}] {indent}{hashes} {text}...");
    }
    format!("[{first}-{last}] {indent}{hashes} {text}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_headings() {
        let input = "# H1\nSome text\n## H2\nMore text\n";
        let result = outline(input, 100);
        let lines: Vec<&str> = result.lines().collect();

        assert_eq!(lines.len(), 2);
        // H1 extends to end of file (line 4) since no other H1
        assert_eq!(lines[0], "[1-4] # H1");
        // H2 also extends to end of file (line 4)
        assert_eq!(lines[1], "[3-4]   ## H2");
    }

    #[test]
    fn code_blocks_skipped() {
        let input = "# Real Heading\n\n```\ncode\n```\n";
        let result = outline(input, 100);

        // Should only find the real heading, not any inside code block
        assert!(result.starts_with("[1-5] # Real Heading"));
        assert!(result.contains("(1 code blocks)"));
        assert!(!result.contains("Fake Heading"));
    }

    #[test]
    fn code_block_count() {
        let input = "# Heading\n```\ncode\n```\n```\nmore\n```\n";
        let result = outline(input, 100);

        assert!(result.contains("(2 code blocks)"));
    }

    #[test]
    fn a_cut_outline_counts_every_code_block_and_the_headings_it_leaves_out() {
        let input = "```\n```\n# A\n```\n```\n# B\n```\n```\n";
        assert_eq!(
            outline(input, 1),
            "[3-5] # A\n\n(3 code blocks)\n\n... truncated: 1 heading left out. \
             Read lines with section, or search a name."
        );
        assert_eq!(outline(input, 2), "[3-5] # A\n[6-8] # B\n\n(3 code blocks)");
    }

    #[test]
    fn nested_heading_ranges() {
        let input = "# A\ntext\n## B\ntext\n## C\ntext\n# D\ntext\n";
        let result = outline(input, 100);
        let lines: Vec<&str> = result.lines().collect();

        assert_eq!(lines.len(), 4);
        // A extends until D (line 7), so ends at line 6
        assert_eq!(lines[0], "[1-6] # A");
        // B extends until C (line 5), so ends at line 4
        assert_eq!(lines[1], "[3-4]   ## B");
        // C extends until D (line 7), so ends at line 6
        assert_eq!(lines[2], "[5-6]   ## C");
        // D extends to end of file (line 8)
        assert_eq!(lines[3], "[7-8] # D");
    }

    #[test]
    fn last_heading_to_eof() {
        let input = "# Heading\nline 2\nline 3\nline 4\n";
        let result = outline(input, 100);

        // Heading should extend to line 4 (total line count)
        assert_eq!(result, "[1-4] # Heading");
    }

    #[test]
    fn empty_file() {
        let input = "";
        let result = outline(input, 100);

        assert_eq!(result, "");
    }

    #[test]
    fn hash_inside_fenced_code_does_not_become_heading() {
        let input = "# Real\n\n```python\n# fake heading\nprint('x')\n```\n\n## Also Real\n";
        let result = outline(input, 100);
        let lines: Vec<&str> = result.lines().collect();
        let heading_lines: Vec<&&str> = lines.iter().filter(|l| l.starts_with('[')).collect();
        assert_eq!(heading_lines.len(), 2);
        assert!(heading_lines[0].contains("# Real"));
        assert!(heading_lines[1].contains("## Also Real"));
    }

    #[test]
    fn setext_headings_silently_ignored() {
        let input = "Top\n===\n\ncontent\n";
        let result = outline(input, 100);
        assert_eq!(result, "");
    }
}

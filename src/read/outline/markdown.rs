/// Markdown outline via tree-sitter-md. The block grammar emits `section`
/// nodes that group each heading with its content (and any nested sections),
/// so heading hierarchy + section spans drop out of the AST instead of
/// requiring a hand-rolled fence-aware ATX scan. Fenced code blocks are
/// `fenced_code_block` nodes and never produce false-positive headings.
use super::READ_LINES;
use crate::fit::{counted, left_out};
use tilth_core::program::lines::lines_between;
use tilth_core::program::outline::{heading_level, heading_text, parse_markdown};

pub fn outline(content: &str, max_lines: usize) -> String {
    let Some(tree) = parse_markdown(content) else {
        return String::new();
    };
    let lines: Vec<&str> = content.lines().collect();

    let mut entries = Vec::new();
    let mut code_block_count = 0u32;
    walk(
        tree.root_node(),
        &lines,
        &mut entries,
        &mut code_block_count,
    );
    let past_cap = entries.len().saturating_sub(max_lines);
    entries.truncate(max_lines);

    if code_block_count > 0 {
        entries.push(format!("\n({code_block_count} code blocks)"));
    }
    if past_cap > 0 {
        let what = counted([(past_cap, ("heading", "headings"))]);
        entries.push(format!("\n{}", left_out(&what, None, READ_LINES)));
    }
    entries.join("\n")
}

fn walk(
    node: tree_sitter::Node,
    lines: &[&str],
    entries: &mut Vec<String>,
    code_block_count: &mut u32,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "section" => {
                emit_section_heading(child, lines, entries);
                walk(child, lines, entries, code_block_count);
            }
            "fenced_code_block" => {
                *code_block_count += 1;
            }
            _ => walk(child, lines, entries, code_block_count),
        }
    }
}

/// If `section` opens with an `atx_heading` or `setext_heading`, append an
/// entry of the form `[start-end] {indent}{hashes} {text}` to `entries`.
fn emit_section_heading(section: tree_sitter::Node, lines: &[&str], entries: &mut Vec<String>) {
    let mut cursor = section.walk();
    for inner in section.children(&mut cursor) {
        // Only ATX headings nest as proper sections in the block grammar;
        // setext headings sit as siblings inside one big document section,
        // so section-span computation doesn't apply. Preserve the old
        // hand-rolled scanner's behavior of silently ignoring setext.
        if inner.kind() != "atx_heading" {
            continue;
        }
        let Some(level) = heading_level(inner) else {
            return;
        };
        let range = lines_between(inner.start_position(), section.end_position());
        let text = heading_text(inner, lines);
        let indent = "  ".repeat((level as usize).saturating_sub(1));
        let hashes = "#".repeat(level as usize);
        let display = if text.len() > 80 {
            format!("{}...", tilth_core::program::types::truncate_str(&text, 77))
        } else {
            text
        };
        entries.push(format!(
            "[{}-{}] {indent}{hashes} {display}",
            range.first(),
            range.last()
        ));
        return;
    }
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

    /// AST handles fenced code blocks at the parser level — a `# foo` Python
    /// comment inside a fenced block is part of the `fenced_code_block` node,
    /// not an `atx_heading`. The hand-rolled scanner needed a manual fence
    /// pre-pass to avoid treating it as a heading; the AST gets this for free.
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

    /// Setext headings (`Top\n====`) are not handled — the block grammar puts
    /// every setext heading as a sibling inside one document-spanning section
    /// rather than nesting them, so section-span computation doesn't apply.
    /// The old hand-rolled scanner only matched ATX too; we preserve that.
    #[test]
    fn setext_headings_silently_ignored() {
        let input = "Top\n===\n\ncontent\n";
        let result = outline(input, 100);
        assert_eq!(result, "");
    }
}

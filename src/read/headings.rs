//! Which lines of a Markdown text a heading names, and which headings come
//! closest to one that names none.

use crate::error::edit_distance;
use tilth_core::LineRange;
use tilth_core::program::lines::{line_of, lines_between};
use tilth_core::program::outline::{heading_level, heading_text, parse_markdown};

/// Resolve a heading address to a line range in a markdown file.
/// Returns `None` if heading not found.
///
/// Walks the `tree-sitter-md` `section` tree: each ATX heading owns a
/// `section` node spanning from the heading line through the line before
/// the next same-or-higher-level heading (sub-headings nest as child
/// sections and don't terminate the parent). Headings inside fenced /
/// indented code blocks aren't emitted as `atx_heading` nodes, so the
/// fence-state tracking the previous hand-rolled scanner needed is now
/// the parser's responsibility.
pub(super) fn resolve_heading(content: &str, heading: &str) -> Option<LineRange> {
    let heading_trimmed = heading.trim_end();
    let query_level = heading_trimmed.chars().take_while(|&c| c == '#').count();
    if query_level == 0 || query_level > 6 {
        return None;
    }
    // Normalise the query the same way `heading_text` normalises an
    // `atx_heading` node — strip leading `#`s, surrounding whitespace,
    // and any ATX-close `#`s — so `## Foo`, `## Foo ##`, and `##  Foo`
    // all match the same node.
    let query_text = heading_trimmed[query_level..]
        .trim()
        .trim_end_matches('#')
        .trim();
    if query_text.is_empty() {
        return None;
    }

    let tree = parse_markdown(content)?;
    let lines: Vec<&str> = content.lines().collect();

    let level = query_level as u8;
    find_section(tree.root_node(), &lines, level, query_text)
}

/// Recursive section-tree walk for `resolve_heading`. Returns the first
/// section whose `atx_heading` matches `(level, text)`.
fn find_section(
    node: tree_sitter::Node,
    lines: &[&str],
    target_level: u8,
    target_text: &str,
) -> Option<LineRange> {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "section" => {
                if let Some(hit) = match_section(child, lines, target_level, target_text) {
                    return Some(hit);
                }
                if let Some(hit) = find_section(child, lines, target_level, target_text) {
                    return Some(hit);
                }
            }
            // The parser owns these — no headings hide inside.
            "fenced_code_block" | "indented_code_block" | "html_block" => {}
            _ => {
                if let Some(hit) = find_section(child, lines, target_level, target_text) {
                    return Some(hit);
                }
            }
        }
    }
    None
}

fn match_section(
    section: tree_sitter::Node,
    lines: &[&str],
    target_level: u8,
    target_text: &str,
) -> Option<LineRange> {
    let mut cursor = section.walk();
    let heading = section
        .children(&mut cursor)
        .find(|c| c.kind() == "atx_heading")?;
    if heading_level(heading) != Some(target_level) {
        return None;
    }
    if heading_text(heading, lines) != target_text {
        return None;
    }
    Some(lines_between(
        heading.start_position(),
        section.end_position(),
    ))
}

/// Return up to `top_n` markdown headings ranked by edit distance to `query`.
///
/// Used when a heading lookup misses — agents typo'd anchors, or the heading
/// renamed since they last read. Returning the closest matches lets them
/// retry with the right anchor without re-reading the whole file.
///
/// Walks `atx_heading` nodes from `tree-sitter-md`, which by construction
/// covers `CommonMark` §4.6 (1–6 `#`s followed by space/EOL) and excludes
/// headings inside fenced or indented code blocks. `Setext` headings
/// (`Title\n===`) are silently ignored — see `find_defs_markdown_buf` for
/// the same trade-off; the block grammar puts them at document scope so
/// span computation doesn't apply.
///
/// Caveat on ranking: Levenshtein favours candidates of similar length to
/// the query, so very short queries against long headings can rank tighter
/// matches first; this is acceptable for a hint and aligned with the rest
/// of the project's `edit_distance` use.
pub(super) fn suggest_headings(content: &str, query: &str, top_n: usize) -> Vec<String> {
    let q_text = query.trim_end().trim_start_matches('#').trim();
    if q_text.is_empty() {
        return Vec::new();
    }
    let q_lower = q_text.to_ascii_lowercase();

    let Some(tree) = parse_markdown(content) else {
        return Vec::new();
    };
    let lines: Vec<&str> = content.lines().collect();

    let mut scored: Vec<(usize, String)> = Vec::new();
    collect_atx_headings(tree.root_node(), &lines, &q_lower, &mut scored);
    scored.sort_by_key(|(d, _)| *d);
    scored.into_iter().take(top_n).map(|(_, h)| h).collect()
}

/// Recursively collect `atx_heading` nodes scored by edit distance to
/// `q_lower`. Code blocks are skipped — the grammar already guarantees
/// no `atx_heading` nests inside them, but we elide the recursion to
/// avoid walking large fenced bodies.
fn collect_atx_headings(
    node: tree_sitter::Node,
    lines: &[&str],
    q_lower: &str,
    out: &mut Vec<(usize, String)>,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "atx_heading" => {
                let h_text = heading_text(child, lines);
                // Strip kramdown attr blocks before scoring (e.g. `## Foo {#id}`).
                let h_clean = h_text.split('{').next().unwrap_or(&h_text).trim();
                if h_clean.is_empty() {
                    continue;
                }
                let dist = edit_distance(q_lower, &h_clean.to_ascii_lowercase());
                let line = lines.get(line_of(child) as usize - 1);
                let line_text = line.copied().unwrap_or("").trim_end().to_string();
                out.push((dist, line_text));
            }
            "fenced_code_block" | "indented_code_block" | "html_block" => {}
            _ => collect_atx_headings(child, lines, q_lower, out),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heading_found() {
        let input = "# Title\nSome content\n## Section\nSection content\n";
        let result = resolve_heading(input, "## Section");

        assert_eq!(result, LineRange::new(3, 4));
    }

    #[test]
    fn heading_not_found() {
        let input = "# Title\nContent\n";
        let result = resolve_heading(input, "## Missing");

        assert_eq!(result, None);
    }

    #[test]
    fn heading_in_code_block() {
        let input = "# Real\n```\n## Fake\n```\n";
        let result = resolve_heading(input, "## Fake");

        // Heading inside code block should be skipped
        assert_eq!(result, None);
    }

    #[test]
    fn duplicate_headings() {
        let input = "## First\ntext\n## First\ntext\n";
        let result = resolve_heading(input, "## First");

        // Should return the first occurrence
        assert_eq!(result, LineRange::new(1, 2));
    }

    #[test]
    fn last_heading_to_eof() {
        let input = "# Start\ntext\n## End\nfinal line\n";
        let result = resolve_heading(input, "## End");

        // Last heading should extend to total_lines (4)
        assert_eq!(result, LineRange::new(3, 4));
    }

    #[test]
    fn nested_sections() {
        let input = "## A\ncontent\n### B\nmore\n## C\ntext\n";
        let result = resolve_heading(input, "## A");

        // ## A should include ### B, ending when ## C starts (line 5)
        // So range is [1, 4]
        assert_eq!(result, LineRange::new(1, 4));
    }

    #[test]
    fn no_hashes() {
        let input = "# Heading\ntext\n";

        // Empty string
        assert_eq!(resolve_heading(input, ""), None);

        // String without hashes
        assert_eq!(resolve_heading(input, "hello"), None);
    }

    #[test]
    fn suggest_headings_returns_close_matches() {
        let input = "# Architecture\nfoo\n## Getting Started\nbar\n## Configuration\nbaz\n";
        let suggestions = suggest_headings(input, "## Get Started", 5);
        assert!(
            suggestions.iter().any(|h| h.contains("Getting Started")),
            "expected 'Getting Started' in suggestions, got: {suggestions:?}"
        );
    }

    #[test]
    fn suggest_headings_top_n_orders_by_distance() {
        let input = "# A\nfoo\n## Configuration\nbar\n## Authentication\nbaz\n## Settings\nqux\n";
        // Whole-word typo of "Configuration" — Levenshtein favours close-length
        // candidates here, so "Configuration" must rank ahead of the others.
        let suggestions = suggest_headings(input, "## Configurashun", 5);
        assert!(
            suggestions[0].contains("Configuration"),
            "expected 'Configuration' first, got: {suggestions:?}"
        );
    }

    #[test]
    fn suggest_headings_skips_code_blocks() {
        let input = "## Real Heading\nfoo\n```md\n## Inside Code\n```\n";
        let suggestions = suggest_headings(input, "## Heading", 5);
        // Heading inside code block must NOT appear
        assert!(
            !suggestions.iter().any(|h| h.contains("Inside Code")),
            "fenced heading leaked into suggestions: {suggestions:?}"
        );
        assert!(
            suggestions.iter().any(|h| h.contains("Real Heading")),
            "expected real heading in suggestions: {suggestions:?}"
        );
    }

    #[test]
    fn suggest_headings_empty_query_returns_empty() {
        let input = "# A\n## B\n";
        assert_eq!(suggest_headings(input, "", 5), Vec::<String>::new());
        assert_eq!(suggest_headings(input, "###", 5), Vec::<String>::new());
    }

    /// `CommonMark` allows `~~~` as a fence delimiter. Headings inside
    /// must not be treated as suggestable.
    #[test]
    fn suggest_headings_skips_tilde_fenced_blocks() {
        let input = "## Real Heading\nfoo\n~~~md\n## Inside Tilde Fence\n~~~\n";
        let suggestions = suggest_headings(input, "## Heading", 5);
        assert!(
            !suggestions.iter().any(|h| h.contains("Inside Tilde Fence")),
            "tilde-fenced heading leaked: {suggestions:?}"
        );
        assert!(
            suggestions.iter().any(|h| h.contains("Real Heading")),
            "real heading missing: {suggestions:?}"
        );
    }

    /// `CommonMark` §4.6.1 limits ATX headings to 1–6 `#`s. Lines with 7+
    /// hashes are not headings, even with a space after.
    #[test]
    fn suggest_headings_rejects_seven_or_more_hashes() {
        let input = "## Real Heading\nfoo\n####### Not a Heading\n";
        let suggestions = suggest_headings(input, "## Heading", 5);
        assert!(
            !suggestions.iter().any(|h| h.contains("Not a Heading")),
            "7-hash line leaked as heading: {suggestions:?}"
        );
    }

    /// `CommonMark` §4.6.1: hashes must be followed by a space (or EOL).
    /// `##foo` (no space) is not a heading.
    #[test]
    fn suggest_headings_rejects_hashes_without_space() {
        let input = "## Real Heading\nfoo\n##NoSpace\n";
        let suggestions = suggest_headings(input, "## Heading", 5);
        assert!(
            !suggestions.iter().any(|h| h.contains("NoSpace")),
            "##NoSpace leaked as heading: {suggestions:?}"
        );
    }
}

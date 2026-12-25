//! Which lines of a Markdown text a heading names, and which headings come
//! closest to one that names none.

use tilth_core::LineRange;
use tilth_core::program::markdown::{Heading, heading_text};

use crate::error::edit_distance;

/// The lines of the first of `headings` that `address` names by its level and
/// text, as `## Usage` does. `None` where there is none.
pub(super) fn section_of(headings: &[Heading], address: &str) -> Option<LineRange> {
    let address = address.trim_end();
    let level = address.chars().take_while(|&c| c == '#').count();
    let text = heading_text(&address[level..]);
    if text.is_empty() {
        return None;
    }
    let mut headings = headings.iter();
    let named = headings.find(|h| usize::from(h.level) == level && h.text == text)?;
    Some(named.section)
}

/// Up to `top_n` of `headings`, the lines of `text` they stand on, those whose
/// text is the fewest edits from that of `address` first.
///
/// An edit distance favours a heading of about the length asked for, which is
/// good enough for a hint.
pub(super) fn closest(
    headings: &[Heading],
    text: &str,
    address: &str,
    top_n: usize,
) -> Vec<String> {
    let wanted = address.trim_end().trim_start_matches('#').trim();
    if wanted.is_empty() {
        return Vec::new();
    }
    let wanted = wanted.to_ascii_lowercase();
    let lines: Vec<&str> = text.lines().collect();
    let mut scored: Vec<(usize, &str)> = headings
        .iter()
        .filter_map(|heading| {
            // Without the attributes kramdown writes after it: `## Foo {#id}`.
            let title = heading.text.split('{').next()?.trim();
            let line = lines.get(heading.line() as usize - 1)?.trim_end();
            let distance = edit_distance(&wanted, &title.to_ascii_lowercase());
            (!title.is_empty()).then_some((distance, line))
        })
        .collect();
    scored.sort_by_key(|&(distance, _)| distance);
    let nearest = scored.into_iter().take(top_n);
    nearest.map(|(_, line)| line.to_owned()).collect()
}

#[cfg(test)]
mod tests {
    use tilth_core::program::markdown::Markdown;

    use super::*;

    fn headings(text: &str) -> Vec<Heading> {
        Markdown::of(text).expect("a tree").headings
    }

    fn lines_of(text: &str, address: &str) -> Option<LineRange> {
        section_of(&headings(text), address)
    }

    fn closest_to(text: &str, address: &str) -> Vec<String> {
        closest(&headings(text), text, address, 5)
    }

    #[test]
    fn heading_found() {
        let input = "# Title\nSome content\n## Section\nSection content\n";
        let result = lines_of(input, "## Section");

        assert_eq!(result, LineRange::new(3, 4));
    }

    #[test]
    fn heading_not_found() {
        let input = "# Title\nContent\n";
        let result = lines_of(input, "## Missing");

        assert_eq!(result, None);
    }

    #[test]
    fn heading_in_code_block() {
        let input = "# Real\n```\n## Fake\n```\n";
        let result = lines_of(input, "## Fake");

        // Heading inside code block should be skipped
        assert_eq!(result, None);
    }

    #[test]
    fn duplicate_headings() {
        let input = "## First\ntext\n## First\ntext\n";
        let result = lines_of(input, "## First");

        // Should return the first occurrence
        assert_eq!(result, LineRange::new(1, 2));
    }

    #[test]
    fn last_heading_to_eof() {
        let input = "# Start\ntext\n## End\nfinal line\n";
        let result = lines_of(input, "## End");

        // Last heading should extend to total_lines (4)
        assert_eq!(result, LineRange::new(3, 4));
    }

    #[test]
    fn nested_sections() {
        let input = "## A\ncontent\n### B\nmore\n## C\ntext\n";
        let result = lines_of(input, "## A");

        // ## A should include ### B, ending when ## C starts (line 5)
        // So range is [1, 4]
        assert_eq!(result, LineRange::new(1, 4));
    }

    #[test]
    fn no_hashes() {
        let input = "# Heading\ntext\n";

        // Empty string
        assert_eq!(lines_of(input, ""), None);

        // String without hashes
        assert_eq!(lines_of(input, "hello"), None);
    }

    #[test]
    fn a_missed_heading_gets_its_close_matches() {
        let input = "# Architecture\nfoo\n## Getting Started\nbar\n## Configuration\nbaz\n";
        let suggestions = closest_to(input, "## Get Started");
        assert!(
            suggestions.iter().any(|h| h.contains("Getting Started")),
            "expected 'Getting Started' in suggestions, got: {suggestions:?}"
        );
    }

    #[test]
    fn the_closest_heading_comes_first() {
        let input = "# A\nfoo\n## Configuration\nbar\n## Authentication\nbaz\n## Settings\nqux\n";
        // Whole-word typo of "Configuration" — Levenshtein favours close-length
        // candidates here, so "Configuration" must rank ahead of the others.
        let suggestions = closest_to(input, "## Configurashun");
        assert!(
            suggestions[0].contains("Configuration"),
            "expected 'Configuration' first, got: {suggestions:?}"
        );
    }

    #[test]
    fn a_heading_in_a_code_block_is_not_close() {
        let input = "## Real Heading\nfoo\n```md\n## Inside Code\n```\n";
        let suggestions = closest_to(input, "## Heading");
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
    fn an_empty_address_is_close_to_nothing() {
        let input = "# A\n## B\n";
        assert_eq!(closest_to(input, ""), Vec::<String>::new());
        assert_eq!(closest_to(input, "###"), Vec::<String>::new());
    }

    /// `CommonMark` allows `~~~` as a fence delimiter. Headings inside
    /// must not be treated as suggestable.
    #[test]
    fn a_heading_in_a_tilde_fence_is_not_close() {
        let input = "## Real Heading\nfoo\n~~~md\n## Inside Tilde Fence\n~~~\n";
        let suggestions = closest_to(input, "## Heading");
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
    fn a_line_of_seven_hashes_is_not_close() {
        let input = "## Real Heading\nfoo\n####### Not a Heading\n";
        let suggestions = closest_to(input, "## Heading");
        assert!(
            !suggestions.iter().any(|h| h.contains("Not a Heading")),
            "7-hash line leaked as heading: {suggestions:?}"
        );
    }

    /// `CommonMark` §4.6.1: hashes must be followed by a space (or EOL).
    /// `##foo` (no space) is not a heading.
    #[test]
    fn hashes_without_a_space_are_not_close() {
        let input = "## Real Heading\nfoo\n##NoSpace\n";
        let suggestions = closest_to(input, "## Heading");
        assert!(
            !suggestions.iter().any(|h| h.contains("NoSpace")),
            "##NoSpace leaked as heading: {suggestions:?}"
        );
    }
}

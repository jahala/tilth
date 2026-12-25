//! The headings and the fenced code blocks of a Markdown text.

use tree_sitter::Node;

use crate::lines::{LineRange, line_of, lines_between};
use crate::parser::tree_without_markers;

/// What a Markdown text holds, each list in the order of the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Markdown {
    /// Its headings.
    pub headings: Vec<Heading>,
    /// The line each fenced code block opens on.
    pub code_blocks: Vec<u32>,
}

/// A heading written with `#`s.
///
/// A setext heading (`Title` over `===`) is not one: the grammar opens no
/// section at it, so it has no lines to give and ends no section above it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heading {
    /// How many `#`s open it, from 1 to 6.
    pub level: u8,
    /// Its text as written, without the `#`s around it.
    pub text: String,
    /// From its own line to the last before the next heading of its level or
    /// above, or to the end of the quote or list item that holds it.
    pub section: LineRange,
    /// Whether it stands in a block quote, in a list item, or in a part the
    /// grammar could not read.
    pub nested: bool,
}

impl Heading {
    /// The line it stands on.
    #[must_use]
    pub const fn line(&self) -> u32 {
        self.section.first()
    }
}

impl Markdown {
    /// What `text` holds, without the markers of its merge conflicts and the
    /// base between them. `None` for a parse past its bounds, as for
    /// [`crate::parser::tree`].
    #[must_use]
    pub fn of(text: &str) -> Option<Self> {
        let tree = tree_without_markers(&tree_sitter_md::LANGUAGE.into(), text)?;
        let mut found = Self {
            headings: Vec::new(),
            code_blocks: Vec::new(),
        };
        found.add(tree.root_node(), text, false);
        Some(found)
    }

    /// Add what `node` holds. In a part the grammar could not read a heading
    /// may open no section: it has no lines to give, and is left out.
    fn add(&mut self, node: Node, text: &str, nested: bool) {
        for block in node.children(&mut node.walk()) {
            match block.kind() {
                "section" => {
                    self.headings.extend(heading(block, text, nested));
                    self.add(block, text, nested);
                }
                "fenced_code_block" => self.code_blocks.push(line_of(block)),
                // The text of a paragraph, a node for each sign in it.
                "inline" => {}
                _ => self.add(block, text, true),
            }
        }
    }
}

/// The text of a heading, from what follows the `#`s that open it: without
/// those that may close it, as in `## Foo ##`.
#[must_use]
pub fn heading_text(written: &str) -> &str {
    written.trim().trim_end_matches('#').trim()
}

/// The heading that opens `section`. `None` for the text above the first one.
fn heading(section: Node, text: &str, nested: bool) -> Option<Heading> {
    let heading = section.child(0)?;
    let level = match heading.child(0)?.kind() {
        "atx_h1_marker" => 1,
        "atx_h2_marker" => 2,
        "atx_h3_marker" => 3,
        "atx_h4_marker" => 4,
        "atx_h5_marker" => 5,
        "atx_h6_marker" => 6,
        _ => return None,
    };
    let content = heading.child_by_field_name("heading_content");
    let content = content.map_or("", |content| &text[content.byte_range()]);
    Some(Heading {
        level,
        text: heading_text(content).to_owned(),
        section: lines_between(heading.start_position(), section.end_position()),
        nested,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Markdown {
        Markdown::of(text).expect("a tree")
    }

    /// The headings of `text`: each one's level, text, and first and last
    /// lines.
    fn headings(text: &str) -> Vec<(u8, String, u32, u32)> {
        let headings = read(text).headings.into_iter();
        headings
            .map(|h| (h.level, h.text, h.section.first(), h.section.last()))
            .collect()
    }

    fn texts(text: &str) -> Vec<String> {
        read(text).headings.into_iter().map(|h| h.text).collect()
    }

    #[test]
    fn a_section_holds_those_below_its_level_and_ends_at_the_next_of_its_own() {
        assert_eq!(
            headings("intro\n\n# Top\n\ncontent\n\n## Sub\n\nmore\n\n# Next\n"),
            [
                (1, "Top".to_owned(), 3, 10),
                (2, "Sub".to_owned(), 7, 10),
                (1, "Next".to_owned(), 11, 11),
            ]
        );
    }

    #[test]
    fn a_heading_in_a_fenced_block_is_code() {
        let found = read("# Real\n\n```python\n# fake heading\nprint('x')\n```\n\n## Also Real\n");
        let texts: Vec<&str> = found.headings.iter().map(|h| h.text.as_str()).collect();
        assert_eq!(texts, ["Real", "Also Real"]);
        assert_eq!(found.code_blocks, [3]);
    }

    #[test]
    fn a_tilde_opens_a_fence_too() {
        let found = read("# Real\n\n~~~\n# inside tilde fence\n~~~\n\n## Other\n");
        let texts: Vec<&str> = found.headings.iter().map(|h| h.text.as_str()).collect();
        assert_eq!(texts, ["Real", "Other"]);
        assert_eq!(found.code_blocks, [3]);
    }

    #[test]
    fn a_heading_has_one_to_six_hashes() {
        let found = read("# A\n\n## B\n\n### C\n\n#### D\n\n##### E\n\n###### F\n\n####### G\n");
        let levels: Vec<u8> = found.headings.iter().map(|h| h.level).collect();
        assert_eq!(levels, [1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn the_hashes_that_close_a_heading_are_not_its_text() {
        assert_eq!(texts("## Foo ##\n\n##\n"), ["Foo", ""]);
    }

    #[test]
    fn a_setext_heading_is_not_listed_and_ends_no_section() {
        assert_eq!(
            headings("Title\n=====\n\n## Sub\n\nOther\n-----\n\ntail\n"),
            [(2, "Sub".to_owned(), 4, 9)]
        );
    }

    #[test]
    fn a_quote_or_list_item_ends_the_sections_in_it() {
        let text = "# Top\n\n> ## Quoted\n> text\n\n- item\n\n  ## Listed\n\ntail\n";
        let found = read(text).headings.into_iter();
        let found: Vec<_> = found
            .map(|h| (h.text, h.section.last(), h.nested))
            .collect();
        assert_eq!(
            found,
            [
                ("Top".to_owned(), 10, false),
                ("Quoted".to_owned(), 4, true),
                ("Listed".to_owned(), 9, true),
            ]
        );
    }

    /// The grammar cannot read either list item. It still opens a section at
    /// the first one's heading, and none at the second's.
    #[test]
    fn an_unread_part_lists_the_headings_that_open_a_section() {
        let text = "> > 1. ## Deep\n> > </pre>\n> >\n>\n\n# Next\n";
        assert_eq!(texts(text), ["Deep", "Next"]);
        assert_eq!(texts("1. ## Listed\n   </div>\n\n\n"), [""; 0]);
    }
}

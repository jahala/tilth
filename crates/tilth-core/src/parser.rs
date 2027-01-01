//! The one parser: a text and a grammar give a tree, within bounds.

use std::borrow::Cow;
use std::cell::Cell;
use std::ops::ControlFlow;

use crate::conflict::{self, Side, Sides};
use crate::lines::{LineRange, lines_between};

/// The most text the lexer is handed at once. A grammar's scanner can read
/// through the whole text within one parse operation, so each chunk read
/// counts as work too.
const CHUNK: usize = 1024;

/// The units of work a parse of `len` bytes may take: one per progress
/// callback (every 100 parse operations) and one per chunk the lexer reads.
/// Real code takes at most 0.02 units a byte, and no file under 1 KB more
/// than 22; this allows ten times that rate, over a floor for small files.
const fn work_bound(len: usize) -> usize {
    1_000 + len / 5
}

/// The most levels a tree may have. Both crates walk trees by recursion,
/// and a walk that outgrows its stack aborts the process, which no guard
/// against a panic catches. The deepest of 36,000 files of real code has 742
/// levels. The walk that takes the most stack, about 800 bytes a level in a
/// release build, ends a thread's 2 MiB at 2,600, and this many levels fit
/// the 1 MiB of a main thread on Windows.
const MAX_LEVELS: usize = 1_000;

/// Whether `tree` has more than `levels` levels. A subtree has no more
/// levels than nodes, and tree-sitter keeps its count of nodes, so only the
/// few subtrees large enough to pass `levels` are walked.
fn is_deeper_than(levels: usize, tree: &tree_sitter::Tree) -> bool {
    let mut cursor = tree.walk();
    let mut level = 1;
    loop {
        // The levels above this node, and at most one for each node from it.
        let reach = level - 1 + cursor.node().descendant_count();
        if reach > levels && cursor.goto_first_child() {
            level += 1;
            if level > levels {
                return true;
            }
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return false;
            }
            level -= 1;
        }
    }
}

/// The parts of `tree` its grammar could not read, and the tokens it misses.
pub(crate) fn unread_nodes(tree: &tree_sitter::Tree) -> Vec<tree_sitter::Node<'_>> {
    let mut unread = Vec::new();
    let mut nodes = vec![tree.root_node()];
    while let Some(node) = nodes.pop() {
        if node.is_error() || node.is_missing() {
            unread.push(node);
        } else if node.has_error() {
            nodes.extend(node.children(&mut node.walk()));
        }
    }
    unread
}

/// The bytes of `tree`'s text that its grammar could not read, and one for
/// each token it misses.
fn unread(tree: &tree_sitter::Tree) -> usize {
    let nodes = unread_nodes(tree).into_iter();
    nodes.map(|node| node.byte_range().len().max(1)).sum()
}

/// The text inside the quotes of `literal`, a string of Ruby or PHP that is
/// written out in full: with no interpolation and no escape.
pub(crate) fn plain_text(literal: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let only = literal.named_child(0)?;
    (literal.named_child_count() == 1 && only.kind() == "string_content").then_some(only)
}

/// `text` parsed with `grammar`. `None` for a parse that fails, for one that
/// takes more work than `work_bound` allows, as a grammar's error recovery
/// can on broken input, and for a tree of more than `MAX_LEVELS` levels.
///
/// Where the grammar cannot read a text that holds merge conflicts, the
/// tree is of the text without their markers, with both sides of each, or
/// else ours or theirs alone: the first that leaves the least unread. Every
/// node keeps its place in `text`, so one that spans a conflict spans its
/// markers too.
#[must_use]
pub fn tree(grammar: &tree_sitter::Language, text: &str) -> Option<tree_sitter::Tree> {
    let read = |ranges: &[tree_sitter::Range]| {
        let tree = tree_of(grammar, text, ranges)?;
        Some((unread(&tree), tree))
    };
    let mut best = read(&[]);
    if !matches!(best, Some((0, _))) {
        let conflicts = conflict::find(text);
        for sides in [
            Sides::Both,
            Sides::One(Side::Ours),
            Sides::One(Side::Theirs),
        ] {
            if conflicts.is_empty() || matches!(best, Some((0, _))) {
                break;
            }
            let other = read(&conflict::code_ranges(&conflicts, sides));
            best = best
                .into_iter()
                .chain(other)
                .min_by_key(|(unread, _)| *unread);
        }
    }
    best.map(|(_, tree)| tree)
}

/// What `read`, the [`tree`] of `text`, left out of its merge conflicts: the
/// tree of the text with the other side of each, and the lines of those
/// sides. `None` where it left no side out.
#[must_use]
pub(crate) fn unread_sides(
    grammar: &tree_sitter::Language,
    text: &str,
    read: &tree_sitter::Tree,
) -> Option<(tree_sitter::Tree, Vec<LineRange>)> {
    let ranges = read.included_ranges();
    // A text read as written is one range.
    if ranges.len() == 1 {
        return None;
    }
    let conflicts = conflict::find(text);
    let side = conflict::left_out(&conflicts, &ranges)?;
    let tree = tree_of(
        grammar,
        text,
        &conflict::code_ranges(&conflicts, Sides::One(side)),
    )?;
    let lines = conflicts.iter().map(|conflict| conflict.side(side));
    let lines = lines
        .filter(|side| side.start_byte < side.end_byte)
        .map(|side| lines_between(side.start_point, side.end_point));
    Some((tree, lines.collect()))
}

/// `text` parsed with `grammar` without its conflict markers, as [`tree`]
/// does, for a grammar that reads a marker as text and so gives no sign that
/// it was misled.
pub(crate) fn tree_without_markers(
    grammar: &tree_sitter::Language,
    text: &str,
) -> Option<tree_sitter::Tree> {
    let ranges = conflict::code_ranges(&conflict::find(text), Sides::Both);
    tree_of(grammar, text, &ranges)
}

/// `text` parsed with `grammar` with its conflict markers in it, for a check
/// of what the grammar cannot read. `None` as for [`tree`].
#[must_use]
pub fn tree_as_written(grammar: &tree_sitter::Language, text: &str) -> Option<tree_sitter::Tree> {
    tree_of(grammar, text, &[])
}

/// `text` as the lexer of `grammar` is to read it, each byte where it was.
/// The scanner of the Bash grammar hands the character that ends `{`, `{1` or
/// `{1..` to C's `isdigit`, which takes one byte: glibc looks a larger value
/// up past the end of a table, and the process ends where no memory is mapped
/// there (#705). Such a character reads as a `·`, which is no digit either and
/// as much a part of a word.
fn lexed<'t>(grammar: &tree_sitter::Language, text: &'t str) -> Cow<'t, str> {
    if grammar.name() != Some("bash") {
        return Cow::Borrowed(text);
    }
    let mut lexed = String::new();
    let mut done = 0;
    for (brace, _) in text.match_indices('{') {
        let after = text[brace + 1..].trim_start_matches(|c: char| c.is_ascii_digit() || c == '.');
        let near = match after.chars().next() {
            Some(far) if far > '\u{ff}' => match far.len_utf8() {
                2 => "·",
                3 => "·_",
                _ => "··",
            },
            _ => continue,
        };
        let at = text.len() - after.len();
        lexed.push_str(&text[done..at]);
        lexed.push_str(near);
        done = at + near.len();
    }
    if done == 0 {
        return Cow::Borrowed(text);
    }
    lexed.push_str(&text[done..]);
    Cow::Owned(lexed)
}

/// The tree of the `ranges` of `text`, or of all of it when there are none,
/// under the bounds of [`tree`].
pub(crate) fn tree_of(
    grammar: &tree_sitter::Language,
    text: &str,
    ranges: &[tree_sitter::Range],
) -> Option<tree_sitter::Tree> {
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: the one parser, which bounds its work"
    )]
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(grammar).ok()?;
    parser.set_included_ranges(ranges).ok()?;
    let text = lexed(grammar, text);
    let bytes = text.as_bytes();
    let read = ranges
        .iter()
        .map(|range| range.end_byte.min(bytes.len()) - range.start_byte);
    let bound = work_bound(if ranges.is_empty() {
        bytes.len()
    } else {
        read.sum()
    });
    let spent = Cell::new(0);
    let spend = || {
        spent.set(spent.get() + 1);
        spent.get() <= bound
    };
    let mut read = |at: usize, _| {
        let chunk = bytes.get(at..bytes.len().min(at.saturating_add(CHUNK)));
        // An empty chunk ends the text, so a lexer past the bound stops.
        chunk.filter(|_| spend()).unwrap_or_default()
    };
    let mut progress = |_: &tree_sitter::ParseState| {
        if spend() {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(())
        }
    };
    let options = tree_sitter::ParseOptions::new().progress_callback(&mut progress);
    let tree = parser.parse_with_options(&mut read, None, Some(options))?;
    (spent.get() <= bound && !is_deeper_than(MAX_LEVELS, &tree)).then_some(tree)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::outline_language;
    use crate::types::Lang;

    /// 57 bytes on which the Kotlin grammar runs for seconds and takes
    /// gigabytes (#584): the fuzz seed `fuzz/seeds/outline/runaway-kotlin`.
    const RUNAWAY_KOTLIN: &str = concat!(
        "def/s\n{s\n'*\n\n\n\n\n\n\n=\n\n\n\n\n\n\n\n\n\n\x01 ",
        "\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n",
    );

    /// `text` parsed with the grammar of `lang`, which has one.
    fn parse(text: &str, lang: Lang) -> Option<tree_sitter::Tree> {
        tree(&outline_language(lang).unwrap(), text)
    }

    #[test]
    fn a_parse_past_its_work_bound_gives_no_tree() {
        assert!(parse(RUNAWAY_KOTLIN, Lang::Kotlin).is_none());
    }

    #[test]
    fn every_other_grammar_parses_the_runaway_input() {
        for &lang in Lang::ALL {
            if lang != Lang::Kotlin && outline_language(lang).is_some() {
                assert!(parse(RUNAWAY_KOTLIN, lang).is_some(), "{lang:?}");
            }
        }
    }

    /// The Bash grammar hands the character after `{`, `{1`, `{1..` or `{1..2`
    /// to C's `isdigit`, which a character far from ASCII takes past the end
    /// of glibc's table (#705). What is mapped there differs by build: the
    /// fuzz target's ends on the seed of this, where this test may pass.
    #[test]
    fn a_far_character_in_a_bash_brace_does_not_end_the_process() {
        for open in ["\u{b}0{", "echo {", "echo {1", "echo {1..", "echo {1..2"] {
            for far in ['\u{100}', '\u{3000}', '\u{85104}', '\u{10ffff}'] {
                let text = format!("{open}{far}}}\nafter() {{ :; }}\n");
                let tree = parse(&text, Lang::Bash).unwrap();
                assert_eq!(tree.root_node().end_byte(), text.len(), "{text:?}");
            }
        }
    }

    #[test]
    fn only_what_isdigit_cannot_take_reads_as_another_character() {
        let bash = outline_language(Lang::Bash).unwrap();
        for (text, read) in [
            ("a() { echo \"日本 {é} ${x}日\"; }", None),
            (
                "echo {日本,b} {1Ā {2..3𐀀}",
                Some("echo {·_本,b} {1· {2..3··}"),
            ),
            ("{日", Some("{·_")),
        ] {
            assert_eq!(lexed(&bash, text), read.unwrap_or(text));
            assert_eq!(lexed(&bash, text).len(), text.len());
        }
        let javascript = outline_language(Lang::JavaScript).unwrap();
        assert_eq!(lexed(&javascript, "x = {日: 1}"), "x = {日: 1}");
    }

    /// The levels of `tree`, counted node by node.
    fn levels(tree: &tree_sitter::Tree) -> usize {
        let mut deepest = 0;
        let mut nodes = vec![(tree.root_node(), 1)];
        while let Some((node, level)) = nodes.pop() {
            deepest = deepest.max(level);
            nodes.extend(node.children(&mut node.walk()).map(|n| (n, level + 1)));
        }
        deepest
    }

    /// The quick check agrees with a count of every node, at each number of
    /// levels, on a tree with a deep branch before, between and after wide
    /// ones.
    #[test]
    fn a_tree_is_deeper_than_every_number_under_its_levels() {
        let deep = format!("x = {}1{};\n", "[".repeat(40), "]".repeat(40));
        let wide = "f(a, b, c);\nif (a) { g(b); }\n".repeat(60);
        for text in [
            String::new(),
            wide.clone(),
            format!("{deep}{wide}"),
            format!("{wide}{deep}{wide}"),
            format!("{wide}{deep}"),
        ] {
            let tree = parse(&text, Lang::JavaScript).unwrap();
            let levels = levels(&tree);
            for n in 1..levels + 60 {
                assert_eq!(is_deeper_than(n, &tree), n < levels, "{n} of {levels}");
            }
        }
    }

    #[test]
    fn a_tree_past_its_most_levels_is_no_tree() {
        let nested = |n: usize| format!("x = {}1{};\n", "[".repeat(n), "]".repeat(n));
        let parse = |n| parse(&nested(n), Lang::JavaScript);
        let above = levels(&parse(1).unwrap()) - 1;
        let most = parse(MAX_LEVELS - above).expect("a tree");
        assert_eq!(levels(&most), MAX_LEVELS);
        assert!(parse(MAX_LEVELS - above + 1).is_none());
    }

    #[test]
    fn a_large_file_of_real_code_keeps_its_tree() {
        // Each unit repeats with `N` numbered, to 400 KB.
        let units = [
            (
                Lang::Rust,
                "/// Doc.\npub fn fN(a: &[u8]) -> usize {\n    a.iter().filter(|b| **b > N).count()\n}\n",
            ),
            (
                Lang::Python,
                "class CN:\n    def f(self, a):\n        return [x + N for x in a if x]\n\n",
            ),
            (
                Lang::TypeScript,
                "export function fN(a: number[]): number {\n  return a.map((x) => x * N).reduce((p, q) => p + q, 0);\n}\n",
            ),
        ];
        for (lang, unit) in units {
            let mut text = String::new();
            for i in 0.. {
                if text.len() >= 400_000 {
                    break;
                }
                text.push_str(&unit.replace('N', &i.to_string()));
            }
            let tree = parse(&text, lang).expect("a tree");
            assert!(!tree.root_node().has_error(), "{lang:?}");
        }
    }
}

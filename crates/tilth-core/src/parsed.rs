use std::cell::Cell;
use std::ops::ControlFlow;

use crate::conflict::{self, Sides};
use crate::lang::outline::outline_language;
use crate::types::Lang;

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

/// The bytes of `tree`'s text that its grammar could not read, and one for
/// each token it misses.
fn unread(tree: &tree_sitter::Tree) -> usize {
    let mut bytes = 0;
    let mut nodes = vec![tree.root_node()];
    while let Some(node) = nodes.pop() {
        if node.is_error() || node.is_missing() {
            bytes += node.byte_range().len().max(1);
        } else if node.has_error() {
            nodes.extend(node.children(&mut node.walk()));
        }
    }
    bytes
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
        for sides in [Sides::Both, Sides::Ours, Sides::Theirs] {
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

/// `text` parsed with `grammar` without its conflict markers, as [`tree`]
/// does, for a grammar that reads any text and so gives no sign that the
/// markers misled it.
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

/// The tree of the `ranges` of `text`, or of all of it when there are none.
fn tree_of(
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
    let bytes = text.as_bytes();
    let bound = work_bound(bytes.len());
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

/// A text and its syntax tree. The tree is always of this text: the fields
/// are private and [`Parsed::new`] is the only way to make one.
#[derive(Debug)]
pub struct Parsed {
    text: String,
    lang: Lang,
    tree: tree_sitter::Tree,
}

impl Parsed {
    /// `text` parsed with `lang`'s grammar. `None` for a language with no
    /// grammar, and where [`tree`] gives no tree.
    #[must_use]
    pub fn new(text: String, lang: Lang) -> Option<Self> {
        let tree = tree(&outline_language(lang)?, &text)?;
        #[cfg(any(test, feature = "test-fixtures"))]
        parses::count(&text);
        Some(Self { text, lang, tree })
    }

    /// The text the tree was parsed from.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The language whose grammar parsed the text.
    #[must_use]
    pub fn lang(&self) -> Lang {
        self.lang
    }

    /// The lines of the text, by the rows of the tree. A line the parse left
    /// out, as [`tree`] does a conflict's markers, is empty.
    pub(crate) fn lines(&self) -> Vec<&str> {
        let ranges = self.tree.included_ranges();
        let is_read = |row| {
            let at = ranges.partition_point(|range| range.end_point.row <= row);
            ranges.get(at).is_some_and(|r| r.start_point.row <= row)
        };
        let lines = self.text.lines().enumerate();
        lines
            .map(|(row, line)| if is_read(row) { line } else { "" })
            .collect()
    }

    /// The root of the tree.
    pub(crate) fn root(&self) -> tree_sitter::Node<'_> {
        self.tree.root_node()
    }
}

/// How many times [`Parsed::new`] parsed each text, for tests that hold an
/// answer to one parse of a file. Tests run in parallel and a search walks
/// on several threads, so the count is kept per text: each test's text is
/// its own.
#[cfg(any(test, feature = "test-fixtures"))]
pub mod parses {
    use std::collections::BTreeMap;
    use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
    use std::sync::{Mutex, PoisonError};

    static COUNTS: Mutex<BTreeMap<u64, usize>> = Mutex::new(BTreeMap::new());

    fn key(text: &str) -> u64 {
        BuildHasherDefault::<DefaultHasher>::default().hash_one(text)
    }

    pub(super) fn count(text: &str) {
        let mut counts = COUNTS.lock().unwrap_or_else(PoisonError::into_inner);
        *counts.entry(key(text)).or_default() += 1;
    }

    /// The parses of `text` so far in this process.
    #[must_use]
    pub fn of(text: &str) -> usize {
        let counts = COUNTS.lock().unwrap_or_else(PoisonError::into_inner);
        counts.get(&key(text)).copied().unwrap_or(0)
    }
}

/// `text` parsed with `lang`'s grammar, for tests.
#[cfg(test)]
pub(crate) fn parse(text: &str, lang: Lang) -> Parsed {
    Parsed::new(text.to_owned(), lang).expect("the language has a grammar")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 57 bytes on which the Kotlin grammar runs for seconds and takes
    /// gigabytes (#584): the fuzz seed `fuzz/seeds/outline/runaway-kotlin`.
    const RUNAWAY_KOTLIN: &str = concat!(
        "def/s\n{s\n'*\n\n\n\n\n\n\n=\n\n\n\n\n\n\n\n\n\n\x01 ",
        "\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n",
    );

    #[test]
    fn a_parse_past_its_work_bound_gives_no_tree() {
        assert!(Parsed::new(RUNAWAY_KOTLIN.to_owned(), Lang::Kotlin).is_none());
    }

    #[test]
    fn every_other_grammar_parses_the_runaway_input() {
        for &lang in Lang::ALL {
            if lang != Lang::Kotlin && outline_language(lang).is_some() {
                assert!(
                    Parsed::new(RUNAWAY_KOTLIN.to_owned(), lang).is_some(),
                    "{lang:?}"
                );
            }
        }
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
        let grammar = outline_language(Lang::JavaScript).unwrap();
        for text in [
            String::new(),
            wide.clone(),
            format!("{deep}{wide}"),
            format!("{wide}{deep}{wide}"),
            format!("{wide}{deep}"),
        ] {
            let tree = tree(&grammar, &text).unwrap();
            let levels = levels(&tree);
            for n in 1..levels + 60 {
                assert_eq!(is_deeper_than(n, &tree), n < levels, "{n} of {levels}");
            }
        }
    }

    #[test]
    fn a_tree_past_its_most_levels_is_no_tree() {
        let nested = |n: usize| format!("x = {}1{};\n", "[".repeat(n), "]".repeat(n));
        let parse = |n| Parsed::new(nested(n), Lang::JavaScript);
        let above = levels(&parse(1).unwrap().tree) - 1;
        let most = parse(MAX_LEVELS - above).expect("a tree");
        assert_eq!(levels(&most.tree), MAX_LEVELS);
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
            let parsed = Parsed::new(text, lang).expect("a tree");
            assert!(!parsed.root().has_error(), "{lang:?}");
        }
    }
}

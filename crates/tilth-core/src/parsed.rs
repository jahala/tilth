//! A text with its language and its tree: the one door to a parse of code.

use crate::lang::outline_language;
use crate::lines::LineRange;
use crate::parser::{tree, unread_sides};
use crate::types::Lang;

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
    /// grammar, for a text whose parse passes its bound of work, and for one
    /// nested more than 1,000 levels deep. Where merge conflicts keep the
    /// grammar from reading the text as it stands, it is parsed without their
    /// markers.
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

    /// The text parsed with the side of each merge conflict that this parse
    /// left out in place of the one it read, and the lines of those sides.
    /// `None` where it left no side out.
    #[must_use]
    pub fn unread_sides(&self) -> Option<(Self, Vec<LineRange>)> {
        let grammar = outline_language(self.lang)?;
        let (tree, lines) = unread_sides(&grammar, &self.text, &self.tree)?;
        let (text, lang) = (self.text.clone(), self.lang);
        Some((Self { text, lang, tree }, lines))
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

    /// The root of the tree, for the walks of this crate and the program.
    #[doc(hidden)]
    #[must_use]
    pub fn root(&self) -> tree_sitter::Node<'_> {
        self.tree.root_node()
    }

    /// The node of `part`, a slice of its text.
    pub(crate) fn node_of(&self, part: &str) -> Option<tree_sitter::Node<'_>> {
        let start = part.as_ptr() as usize - self.text.as_ptr() as usize;
        let end = start + part.len();
        self.root().descendant_for_byte_range(start, end)
    }
}

/// How many times [`Parsed::new`] parsed each text, for tests that hold an
/// answer to one parse of a file. Tests run in parallel and a search walks
/// on several threads, so the count is kept per text: each test's text is
/// its own.
#[cfg(any(test, feature = "test-fixtures"))]
pub(crate) mod parses {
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

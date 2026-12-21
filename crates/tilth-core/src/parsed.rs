use crate::lang::outline::outline_language;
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
    /// grammar, or a parse that fails.
    #[must_use]
    pub fn new(text: String, lang: Lang) -> Option<Self> {
        let grammar = outline_language(lang)?;
        #[expect(
            clippy::disallowed_methods,
            reason = "by design: the one door to a parse of code"
        )]
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&grammar).ok()?;
        let tree = parser.parse(&text, None)?;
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

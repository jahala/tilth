use std::cell::Cell;
use std::ops::ControlFlow;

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

/// `text` parsed with `grammar`. `None` for a parse that fails or takes
/// more work than [`work_bound`] allows, as a grammar's error recovery can
/// on broken input.
#[must_use]
pub fn tree(grammar: &tree_sitter::Language, text: &str) -> Option<tree_sitter::Tree> {
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: the one parser, which bounds its work"
    )]
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(grammar).ok()?;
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
    (spent.get() <= bound).then_some(tree)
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
    /// grammar, or a parse that fails or passes its bound of work ([`tree`]).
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

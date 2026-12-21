use crate::lang::outline::outline_language;
use crate::types::Lang;

/// A text and its syntax tree. The tree is always of this text: the fields
/// are private and [`Parsed::new`] is the only way to make one.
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

/// `text` parsed with `lang`'s grammar, for tests.
#[cfg(test)]
pub(crate) fn parse(text: &str, lang: Lang) -> Parsed {
    Parsed::new(text.to_owned(), lang).expect("the language has a grammar")
}

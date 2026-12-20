//! The type alphabet shared by every layer: languages, file types and
//! outline entries.

/// Programming language, carried through the type system so downstream
/// code never re-detects. Adding a language means adding an arm here
/// and the compiler tells you everywhere else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Lang {
    Rust,
    TypeScript,
    Tsx,
    JavaScript,
    Python,
    Go,
    Java,
    Scala,
    C,
    Cpp,
    Ruby,
    Php,
    Swift,
    Kotlin,
    CSharp,
    Elixir,
    Bash,
    Dockerfile,
    Make,
}

impl Lang {
    /// Returns `true` if the language uses `'` for lifetime ticks (`'a`,
    /// `'static`) rather than as a string/char delimiter.
    ///
    /// Lexers that scan `'` must disambiguate a lifetime from a single-quoted
    /// literal; only Rust needs the lifetime branch.
    pub(crate) fn has_lifetimes(self) -> bool {
        crate::lang::spec::spec(self).has_lifetimes
    }

    /// Returns `true` if `"""` and `'''` delimit a string that may hold bare
    /// quotes. A lexer that reads such a string quote by quote loses its place
    /// at the first quote inside it.
    pub(crate) fn has_triple_quoted_strings(self) -> bool {
        crate::lang::spec::spec(self).triple_quoted_strings
    }

    /// The comment markers this language has. Elsewhere the same bytes are
    /// code (Python's floor division `//`, a shell's `${p%/*}`), and a lexer
    /// that reads them as comments loses the names that follow.
    pub(crate) fn comments(self) -> crate::lang::spec::Comments {
        crate::lang::spec::spec(self).comments
    }

    /// What a name is made of in this language, as its grammar reads one.
    /// A lexer that splits names elsewhere never holds names such as Ruby's
    /// `save!` or Python's `größe`.
    pub(crate) fn names(self) -> crate::lang::spec::NameRule {
        crate::lang::spec::spec(self).names
    }

    /// How a string holds code in this language, or `None` when no string
    /// does. A lexer that skips every string whole never holds the names
    /// called in a JavaScript template's `${…}`.
    pub(crate) fn interpolation(self) -> Option<crate::lang::spec::Interpolation> {
        crate::lang::spec::spec(self).interpolation
    }

    /// How a regex literal or a sigil is written in this language, or `None`
    /// when it has neither. A lexer that reads such a literal's body as code
    /// opens a string at the quote in `/'/` or `%w(don't)` and never holds
    /// the names after it.
    pub(crate) fn delimited_literals(self) -> Option<crate::lang::spec::DelimitedLiterals> {
        crate::lang::spec::spec(self).delimited_literals
    }
}

/// File type as detected by extension. Determines outline strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileType {
    Code(Lang),
    Markdown,
    StructuredData,
    Tabular,
    Log,
    Other,
}

/// A single entry in a code outline.
#[derive(Debug)]
pub struct OutlineEntry {
    pub kind: OutlineKind,
    pub name: String,
    pub start_line: u32,
    pub end_line: u32,
    pub signature: Option<String>,
    pub children: Vec<Self>,
    pub doc: Option<String>,
    /// For an entry exported under another name (`export { readPlan as
    /// parsePlan }`, whose `name` is `parsePlan`), the name it refers to:
    /// `readPlan`. `None` where the two are the same, and for every other
    /// kind of entry.
    pub local_name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OutlineKind {
    Import,
    Function,
    Class,
    Struct,
    Interface,
    TypeAlias,
    Enum,
    Constant,
    Variable,
    ImmutableVariable,
    Export,
    // Property is constructed in lang/outline.rs (property_declaration nodes).
    Property,
    Module,
}

/// Detect test files by path patterns. A file under a `__tests__`
/// directory is one, whichever separator the platform writes.
#[must_use]
pub fn is_test_file(path: &std::path::Path) -> bool {
    let s = path.to_string_lossy();
    s.contains(".test.")
        || s.contains(".spec.")
        || path
            .parent()
            .is_some_and(|dir| dir.components().any(|c| c.as_os_str() == "__tests__"))
        || path.file_name().is_some_and(|name| {
            let name = name.to_string_lossy();
            name.ends_with("_test.go") || (name.starts_with("test_") && name.ends_with(".py"))
        })
}

/// UTF-8 safe string truncation. Never panics on multi-byte characters.
#[must_use]
pub fn truncate_str(s: &str, max: usize) -> &str {
    if s.len() <= max {
        s
    } else {
        &s[..s.floor_char_boundary(max)]
    }
}

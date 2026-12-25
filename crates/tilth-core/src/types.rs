//! The type alphabet shared by every layer: languages, file types, outline
//! entries and test entries.

use crate::lines::LineRange;

/// Programming language, carried through the type system so downstream
/// code never re-detects. Adding a language means adding an arm here
/// and the compiler tells you everywhere else.
#[expect(missing_docs, reason = "by design: a variant's name is its language's")]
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
    /// Every language, each once.
    pub const ALL: &'static [Self] = &[
        Self::Rust,
        Self::TypeScript,
        Self::Tsx,
        Self::JavaScript,
        Self::Python,
        Self::Go,
        Self::Java,
        Self::Scala,
        Self::C,
        Self::Cpp,
        Self::Ruby,
        Self::Php,
        Self::Swift,
        Self::Kotlin,
        Self::CSharp,
        Self::Elixir,
        Self::Bash,
        Self::Dockerfile,
        Self::Make,
    ];
}

/// File type as detected by extension. Determines outline strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileType {
    /// Code in this language.
    Code(Lang),
    /// Markdown and reStructuredText.
    Markdown,
    /// JSON, YAML, TOML, XML, INI and `.env` files.
    StructuredData,
    /// CSV and TSV.
    Tabular,
    /// A `.log` file.
    Log,
    /// Any other file.
    Other,
}

/// A single entry in a code outline.
#[derive(Debug)]
#[non_exhaustive]
pub struct OutlineEntry {
    /// What it is.
    pub kind: OutlineKind,
    /// The name symbol search finds it by (`a, b` where a declaration binds
    /// two), or what the source has in place of one: the statement of an
    /// import, a destructuring pattern (`{ readFile }`), `unnamed enum`. An
    /// `impl` is named by what it adds to, and defines no name.
    pub name: String,
    /// Each name it binds, where `name` holds several or a pattern. Empty
    /// where `name` is the one name.
    pub binds: Vec<String>,
    /// The 1-based line its node starts on, below its doc comment.
    pub start_line: u32,
    /// The 1-based line it ends on, inclusive.
    pub end_line: u32,
    /// A function's or a property's text before its body, on one line and cut
    /// in the middle when long. For an entry of an export clause, the clause.
    pub signature: Option<String>,
    /// The members of a type or a module.
    pub children: Vec<Self>,
    /// The text of the doc comment above it, on one line.
    pub doc: Option<String>,
    /// Declared without a body: a trait or interface method, an abstract
    /// method, an overload or an Elixir `@callback`. A call that names it runs
    /// the body of another definition of the same name.
    pub bodiless: bool,
    /// For an entry exported under another name (`export { readPlan as
    /// parsePlan }`, whose `name` is `parsePlan`), the name it refers to:
    /// `readPlan`. `None` where the two are the same, and for every other
    /// kind of entry.
    pub local_name: Option<String>,
    /// The trait a Rust `impl` implements for the type in `name`, as written.
    pub implements: Option<String>,
}

impl OutlineEntry {
    /// The lines from its `start_line` to its `end_line`.
    #[must_use]
    pub fn lines(&self) -> LineRange {
        LineRange::one(self.start_line).joined(LineRange::one(self.end_line))
    }

    /// Each name it defines.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        let is_named = self.binds.is_empty() && self.kind != OutlineKind::Impl;
        let name = is_named.then_some(&self.name);
        name.into_iter().chain(&self.binds).map(String::as_str)
    }

    /// Whether it defines `name`.
    #[must_use]
    pub fn defines(&self, name: &str) -> bool {
        self.names().any(|defined| defined == name)
    }
}

/// What an outline entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OutlineKind {
    /// An import statement.
    Import,
    /// A function, a method, a constructor or a macro.
    Function,
    /// A class.
    Class,
    /// Swift's `actor`.
    Actor,
    /// A struct.
    Struct,
    /// A union.
    Union,
    /// An interface.
    Interface,
    /// A trait.
    Trait,
    /// A protocol.
    Protocol,
    /// A name given to a type.
    TypeAlias,
    /// An enum.
    Enum,
    /// A constant.
    Constant,
    /// Rust's `static`.
    Static,
    /// A variable.
    Variable,
    /// Scala's `val`.
    ImmutableVariable,
    /// A name an export statement exports, or the statement when it names none.
    Export,
    /// A property of a type.
    Property,
    /// A module or a namespace.
    Module,
    /// Kotlin's or Scala's `object`.
    Object,
    /// Swift's `extension`, which adds members to the type it is named by.
    Extension,
    /// Rust's `impl` or Elixir's `defimpl`. It defines no name of its own:
    /// Rust's is named by its type and Elixir's by its protocol.
    Impl,
}

/// The kind of a test-structure entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestKind {
    /// A grouping call: `describe(...)` or `context(...)`.
    Suite,
    /// A single test: `it(...)`, `test(...)`, or `specify(...)`.
    Case,
}

/// One suite or case found in a test file, in source order with its nesting.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TestEntry {
    /// The test's title: the call's first string argument, quotes stripped.
    pub name: String,
    /// The function called (`describe`, `context`, `it`, `test`, or `specify`), or Bats `@test`.
    pub callee: String,
    /// Suite or case.
    pub kind: TestKind,
    /// 1-based line of the call.
    pub start_line: u32,
    /// 1-based line where the call expression or Bats body ends.
    pub end_line: u32,
    /// Nesting depth: 0 at the top level, one more per enclosing suite.
    pub depth: u8,
}

impl TestEntry {
    /// The lines from its `start_line` to its `end_line`.
    #[must_use]
    pub fn lines(&self) -> LineRange {
        LineRange::one(self.start_line).joined(LineRange::one(self.end_line))
    }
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

#[cfg(test)]
mod tests {
    use super::Lang;

    /// Whether `Lang::ALL` holds `lang`, decided at compile time.
    const fn listed(lang: Lang) -> bool {
        let mut i = 0;
        while i < Lang::ALL.len() {
            if Lang::ALL[i] as u8 == lang as u8 {
                return true;
            }
            i += 1;
        }
        false
    }

    /// `Lang::ALL` holds every language once. A new variant fails to compile
    /// here until it has an arm, and its arm until the list holds it.
    #[test]
    fn all_holds_every_lang_once() {
        for &lang in Lang::ALL {
            match lang {
                Lang::Rust => const { assert!(listed(Lang::Rust)) },
                Lang::TypeScript => const { assert!(listed(Lang::TypeScript)) },
                Lang::Tsx => const { assert!(listed(Lang::Tsx)) },
                Lang::JavaScript => const { assert!(listed(Lang::JavaScript)) },
                Lang::Python => const { assert!(listed(Lang::Python)) },
                Lang::Go => const { assert!(listed(Lang::Go)) },
                Lang::Java => const { assert!(listed(Lang::Java)) },
                Lang::Scala => const { assert!(listed(Lang::Scala)) },
                Lang::C => const { assert!(listed(Lang::C)) },
                Lang::Cpp => const { assert!(listed(Lang::Cpp)) },
                Lang::Ruby => const { assert!(listed(Lang::Ruby)) },
                Lang::Php => const { assert!(listed(Lang::Php)) },
                Lang::Swift => const { assert!(listed(Lang::Swift)) },
                Lang::Kotlin => const { assert!(listed(Lang::Kotlin)) },
                Lang::CSharp => const { assert!(listed(Lang::CSharp)) },
                Lang::Elixir => const { assert!(listed(Lang::Elixir)) },
                Lang::Bash => const { assert!(listed(Lang::Bash)) },
                Lang::Dockerfile => const { assert!(listed(Lang::Dockerfile)) },
                Lang::Make => const { assert!(listed(Lang::Make)) },
            }
        }
        let mut seen = std::collections::HashSet::new();
        assert!(
            Lang::ALL.iter().all(|lang| seen.insert(lang)),
            "{:?}",
            Lang::ALL
        );
    }
}

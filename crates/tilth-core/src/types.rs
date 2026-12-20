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
    /// What a name is made of in this language, as its grammar reads one.
    /// A tokenizer that splits names elsewhere never holds names such as
    /// Ruby's `save!` or Python's `größe`.
    pub(crate) fn names(self) -> crate::lang::spec::NameRule {
        crate::lang::spec::spec(self).names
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
    /// Declared without a body: a trait or interface method, an abstract
    /// method, an overload or an Elixir `@callback`. A call that names it runs
    /// the body of another definition of the same name.
    pub bodiless: bool,
    /// For an entry exported under another name (`export { readPlan as
    /// parsePlan }`, whose `name` is `parsePlan`), the name it refers to:
    /// `readPlan`. `None` where the two are the same, and for every other
    /// kind of entry.
    pub local_name: Option<String>,
    /// Which files may use the entry by its name, by what its own
    /// declaration says. An entry inside a type is used through the type,
    /// so it reaches no further than the type does.
    pub reach: Reach,
}

/// Which files may use a declaration by its name, by its language's
/// visibility rules, from narrowest to widest. Where tilth reads no rule
/// for a language (Ruby, C, C++, Bash), every declaration is `Public`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Reach {
    /// Only the file that declares it: a `private` member in Java, C#,
    /// Kotlin, Swift, PHP or Scala, an Elixir `defp`, a JavaScript or
    /// TypeScript module's declaration it does not export, a Python name
    /// that starts with `_`.
    File,
    /// The files of its own package: a Go name that starts in lower case,
    /// a Java declaration without an access modifier, and a Rust item short
    /// of `pub`, which its crate reaches at most.
    Package,
    /// Any file.
    Public,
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

//! What a language is to tilth: a `LangSpec`, one per language, and the types
//! its fields take. `table::spec` finds one by its `Lang`.
//!
//! What a language's nodes define is a table of its own in it
//! (`definitions::Definitions`). An answer several languages share is a named
//! constant or function (`TestRules::BY_DIRECTORY`, `OutlineWords::COMMON`);
//! each language's file holds what is its own.

use std::path::Path;

use tree_sitter::{Node, Point};
use tree_sitter_language::LanguageFn;

use crate::lang::definitions::Definitions;
use crate::lang::entries::{DocMarks, doc_comment, header, header_end};
use crate::lang::import_rules::ImportRules;
use crate::lang::test_calls::called_tests;
use crate::types::{Lang, OutlineKind, TestEntry};

/// Signature of [`LangSpec::callee_filter`]: the captured node and the file's
/// bytes.
pub(crate) type CalleeFilterFn = fn(&tree_sitter::Node, &[u8]) -> bool;

/// Signature of [`CallForms::around`]: what the call is written through, the
/// called name, and the file's text.
pub(crate) type AroundFn = for<'t> fn(&str, Node, &'t str) -> Option<ModuleAround<'t>>;

/// What the form of a call says, in one language, of what it calls.
pub(crate) struct CallForms {
    /// What names the object or the type the code is in, where that is a word
    /// of the language's own: `this`, `self`, PHP's `static`. A name that each
    /// method gives is [`OwnObject::Receiver`].
    pub(crate) own: &'static [&'static str],
    /// Reads the module that words of the language's own name before a call:
    /// Rust's `super::run()`.
    pub(crate) around: Option<AroundFn>,
    /// The code in a type calls a member of it by its bare name.
    pub(crate) members_bare: bool,
    /// What stands before a `.` is always a value, as `::` parts the names of
    /// modules and types.
    pub(crate) dot_follows_value: bool,
    /// A macro can open a namespace or a class, or hide where a class starts,
    /// so that what is in one can look like it stands outside.
    pub(crate) macros_open_scopes: bool,
    /// Reads the type whose values a definition is called on though it stands
    /// outside of it: `Path` of Kotlin's `fun Path.open()`.
    pub(crate) extended_type: Option<for<'t> fn(Node, &'t str) -> Option<&'t str>>,
    pub(crate) bases: Bases,
    /// What stands after the name of a macro where it is called, and after no
    /// other name that is.
    pub(crate) macro_mark: Option<char>,
    /// The word before the name of a type where a value of it is made, and
    /// before no other name that is called.
    pub(crate) type_mark: Option<&'static str>,
}

/// A module around a call.
#[derive(Clone, Copy)]
pub(crate) enum ModuleAround<'t> {
    /// The one its file is, whose name this reads from the file's path.
    File(fn(&Path) -> Option<String>),
    /// One in its file, of this name.
    Inline(&'t str),
    /// One its file is in.
    Outside,
}

/// The nodes of a type that name what it builds on.
#[derive(Clone, Copy)]
pub(crate) enum Bases {
    /// In a language that writes the types of its values.
    Typed(&'static [&'static str]),
    /// In one that does not, so that a type the code does not name can still
    /// be the one a member is called on.
    Untyped(&'static [&'static str]),
}

impl Bases {
    pub(crate) const fn kinds(self) -> &'static [&'static str] {
        match self {
            Self::Typed(kinds) | Self::Untyped(kinds) => kinds,
        }
    }
}

impl CallForms {
    /// A language where a bare name is no member's, and where only what a name
    /// is bound to tells a value from a module.
    pub(crate) const PLAIN: Self = Self {
        own: &[],
        around: None,
        members_bare: false,
        dot_follows_value: false,
        macros_open_scopes: false,
        extended_type: None,
        bases: Bases::Untyped(&[]),
        macro_mark: None,
        type_mark: None,
    };
}

/// All per-language data and behavior in one record. Read via `table::spec`.
pub struct LangSpec {
    /// Human-readable language name (`lang_display_name`).
    pub display: &'static str,
    /// File extensions that map to this language (`detect_file_type`).
    pub extensions: &'static [&'static str],
    /// Bare filenames that map to this language (`file_type_from_name`).
    pub filenames: &'static [&'static str],
    /// The language of a file these name, by its path and text
    /// (`refine_lang`). `None` where no other language shares a name.
    pub(crate) by_content: Option<fn(&Path, &str) -> Lang>,
    /// Whether another language here compiles to it, so that a file of it may
    /// be the output of a source of the same name.
    pub compile_target: bool,
    /// Tree-sitter grammar, or `None` for languages without a shipped grammar
    /// (Dockerfile / Make). `outline_language` does `.map(Into::into)`.
    pub(crate) grammar: Option<LanguageFn>,
    /// Tree-sitter query for callee extraction (`search::callee_query`).
    pub(crate) callee_query: Option<&'static str>,
    /// How a member of a type reaches the others (`search::siblings`). `None`
    /// where tilth does not read it.
    pub(crate) siblings: Option<SiblingRules>,
    /// How to recognise a stdlib import for this language (`is_stdlib`).
    pub(crate) stdlib: StdlibRule,
    /// Build-manifest filenames contributed by this language (`package_root`).
    pub(crate) manifests: &'static [&'static str],
    /// What its nodes define: read by symbol search, by the scope of a line
    /// and by the outline.
    pub defines: Definitions,
    /// What an outline says of a definition besides.
    pub(crate) entries: EntryRules,
    /// How its files name other modules (`imports`).
    pub(crate) imports: ImportRules,
    /// What a name is made of, as its grammar reads one. A tokenizer that
    /// splits names elsewhere never holds names such as Ruby's `save!` or
    /// Python's `größe`.
    pub(crate) names: NameRule,
    /// What opens a comment that runs to the end of its line.
    pub line_comment: &'static str,
    /// What stripping reads as noise besides (`strip::strip_noise`).
    pub strip_family: Option<StripFamily>,
    /// Rust, Ruby, Elixir, C++ and Swift: reject a `@callee` capture that
    /// `callee_query` matched too loosely, given the captured node and the
    /// file's bytes: Rust's raw macro tokens, Ruby's local variables, Elixir's
    /// function heads and keywords, and the C++ and Swift names that are not
    /// the callee of a call, whose callee no fixed-depth pattern can reach.
    /// Read through [`LangSpec::is_call`].
    pub(crate) callee_filter: Option<CalleeFilterFn>,
    /// The other languages whose functions its code calls by their names, as
    /// parts of one program.
    pub(crate) calls_into: &'static [Lang],
    /// What the form of a call says of what it calls.
    pub(crate) call_forms: CallForms,
    /// Where its tests are, and how a test file lists them.
    pub tests: TestRules,
    /// The words an outline prints before a name.
    pub words: OutlineWords,
}

impl LangSpec {
    /// Whether `callee`, a name `callee_query` captured in `text`, is called.
    pub(crate) fn is_call(&self, callee: &Node, text: &str) -> bool {
        let filter = self.callee_filter;
        filter.is_none_or(|is_call| is_call(callee, text.as_bytes()))
    }
}

/// How an import source is recognised as standard-library (and thus noise that
/// `tilth_deps` suppresses). Replaces the per-language `is_stdlib` match. Each
/// variant encodes one language's historical rule byte-for-byte.
pub(crate) enum StdlibRule {
    /// Language has no stdlib suppression.
    None,
    /// Source matches if it starts with any of these prefixes (Rust:
    /// `std::` / `core::` / `alloc::`).
    Prefixes(&'static [&'static str]),
    /// Source matches if its first `'.'`-delimited segment is in `set` (Python).
    PythonSegment(&'static [&'static str]),
    /// Source matches if it is one of these paths or lies under one (Go's
    /// `net`, Ruby's `net/http`, C's `<stdio.h>`).
    Paths(&'static [&'static str]),
}

impl StdlibRule {
    /// Returns `true` if `source` names a standard-library module under this rule.
    pub(crate) fn matches(&self, source: &str) -> bool {
        match self {
            Self::None => false,
            Self::Prefixes(prefixes) => prefixes.iter().any(|p| source.starts_with(p)),
            Self::PythonSegment(set) => {
                let first = source.split('.').next().unwrap_or("");
                set.contains(&first)
            }
            Self::Paths(paths) => paths.iter().any(|path| {
                source
                    .strip_prefix(path)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            }),
        }
    }
}

/// What a language's names are made of, as its grammar reads them: letters,
/// digits and `_` in every language (letters and digits of any script), and
/// not starting with a digit. A language may add characters that count as
/// letters (JavaScript's `$`, a shell function's `-`), signs a name may start
/// with (JavaScript's `#count`) and marks a name may end with (Ruby's and
/// Elixir's `valid?` and `save!`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct NameRule {
    /// Characters one of which may start a name, before its first letter.
    pub(crate) signs: &'static [char],
    /// Characters that count as letters, anywhere in a name.
    pub(crate) letters: &'static [char],
    /// Characters one of which may end a name.
    pub(crate) marks: &'static [char],
}

impl NameRule {
    /// Letters, digits and `_` alone: the rule of most languages, and of a
    /// file in no known language.
    pub(crate) const PLAIN: Self = Self {
        signs: &[],
        letters: &[],
        marks: &[],
    };

    /// Whether `c` can be the first letter of a name.
    #[must_use]
    pub(crate) fn starts(self, c: char) -> bool {
        c.is_alphabetic() || c == '_' || self.letters.contains(&c)
    }

    /// Whether `c` can follow the first character of a name.
    #[must_use]
    pub(crate) fn continues(self, c: char) -> bool {
        c.is_alphanumeric() || c == '_' || self.letters.contains(&c)
    }

    /// Whether `c` can stand before the first letter of a name.
    #[must_use]
    pub(crate) fn signs(self, c: char) -> bool {
        self.signs.contains(&c)
    }

    /// Whether `c` can end a name after the characters [`Self::continues`]
    /// accepts.
    #[must_use]
    pub(crate) fn ends(self, c: char) -> bool {
        self.marks.contains(&c)
    }

    /// Whether `s` is one whole name.
    #[must_use]
    pub(crate) fn is_name(self, s: &str) -> bool {
        let unsigned = s.strip_prefix(self.signs).unwrap_or(s);
        let body = unsigned.strip_suffix(self.marks).unwrap_or(unsigned);
        let mut chars = body.chars();
        chars.next().is_some_and(|c| self.starts(c)) && chars.all(|c| self.continues(c))
    }
}

/// The words of a name or a phrase, whatever its case style: `parse_test`,
/// `parseTest` and `parse test` have the same two, and `HTTPTest2` has `HTTP`
/// and `Test`.
pub fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphabetic()).flat_map(|run| {
        let mut rest = run;
        std::iter::from_fn(move || {
            let mut chars = rest.char_indices().peekable();
            let (_, mut before) = chars.next()?;
            let mut end = rest.len();
            while let Some((at, c)) = chars.next() {
                let ends_capitals = chars.peek().is_some_and(|(_, next)| next.is_lowercase());
                if c.is_uppercase() && (before.is_lowercase() || ends_capitals) {
                    end = at;
                    break;
                }
                before = c;
            }
            let (word, after) = rest.split_at(end);
            rest = after;
            Some(word)
        })
    })
}

/// Coarse grouping of doc comment and log syntax for `strip::strip_noise`.
/// Deliberately *not* a 1:1 sibling of `Lang` (many languages share a family).
#[expect(
    missing_docs,
    reason = "by design: a variant is named for the languages of its family"
)]
#[derive(Debug, Clone, Copy)]
pub enum StripFamily {
    Rust,
    Python,
    Go,
    JsTs,
    JavaKotlinCSharp,
    CppC,
    Bash,
}

/// How a member of a type reaches the others: through the object it belongs
/// to.
pub(crate) struct SiblingRules {
    /// Tree-sitter query for a member reached through an object: `@ref` on
    /// the member, and `@obj` on the object where the pattern does not fix it.
    pub(crate) query: &'static str,
    /// Which object is the member's own.
    pub(crate) own: OwnObject,
}

/// How a language names the object a member belongs to.
pub(crate) enum OwnObject {
    /// By a keyword the query fixes: `self`, `this`.
    InQuery,
    /// By a name the grammar reads as any other: Python's `self`.
    Named(&'static str),
    /// By the name the method gives it, whose node this reads from the
    /// method's. `None` where it gives none.
    Receiver(for<'t> fn(Node<'t>) -> Option<Node<'t>>),
}

/// How a language's definitions read as the entries of an outline.
pub(crate) struct EntryRules {
    /// The node kinds whose definitions are listed beside them: Go's `const (
    /// ... )`, Kotlin's `companion object`.
    pub(crate) groups: &'static [&'static str],
    /// Whether the node of a definition is an entry.
    pub(crate) is_entry: fn(Node) -> bool,
    /// How its doc comments are marked.
    pub(crate) doc_marks: DocMarks,
    /// The doc comment of a node, given the lines of its file and `doc_marks`.
    pub(crate) doc: fn(Node, &[&str], &DocMarks) -> Option<String>,
    /// The kinds of the nodes that hold a definition's code where the grammar
    /// gives them no `body` field: the accessors of a property.
    pub(crate) bodies: &'static [&'static str],
    /// Where the signature of a node that is an entry of this kind ends, given
    /// `bodies` and the lines of its file. `None` for an entry without one.
    pub(crate) header_end: fn(Node, OutlineKind, &[&str], &[&str]) -> Option<Point>,
    /// The signature of a node, given where it ends and the lines of its file.
    pub(crate) signature: fn(Node, Point, &[&str]) -> String,
}

impl EntryRules {
    /// The rules of a language whose definitions stand on their own.
    pub(crate) const COMMON: Self = Self {
        groups: &[],
        is_entry: |_| true,
        doc_marks: DocMarks::NONE,
        doc: doc_comment,
        bodies: &[],
        header_end,
        signature: header,
    };
}

/// Where a language's tests are, and how a test file lists them.
pub struct TestRules {
    /// The test convention a file follows by the stem and the extension of
    /// its name, as a pattern: `*_test.go`.
    pub(crate) file_name: fn(&str, &str) -> Option<&'static str>,
    /// The test convention a directory follows for its files, besides those
    /// `lang::test_dir` knows in every language. It is given by its path, as
    /// far as that is known.
    pub(crate) directory: fn(&Path) -> Option<&'static str>,
    /// How a file that is no test file holds tests. `None` for a language
    /// that keeps them in test files.
    pub in_source: Option<InSourceTests>,
    /// The suites and cases of a test file, given its root and its text
    /// (`test_structure::test_entries`).
    pub(crate) entries: fn(Node, &str) -> Vec<TestEntry>,
}

impl TestRules {
    /// Whether `node`, of a file with this `text`, is in test code that the
    /// file marks as such.
    pub(crate) fn is_test_code(&self, node: Node, text: &str) -> bool {
        let in_source = self.in_source.as_ref();
        in_source.is_some_and(|tests| (tests.holds)(&node, text.as_bytes()))
    }

    /// The rules of a language whose tooling finds tests by directory alone.
    pub(crate) const BY_DIRECTORY: Self = Self {
        file_name: |_, _| None,
        directory: |_| None,
        in_source: None,
        entries: called_tests,
    };

    /// The rules of a language built from source sets, whose camelCase names
    /// say `test` as a word: `commonTest`, `androidTestDebug`, `testFixtures`.
    /// A module (`orders-test`) or a package (`test_utils`) may be code the
    /// project ships.
    pub(crate) const BY_SOURCE_SET: Self = Self {
        directory: |dir| {
            let name = dir.file_name()?.to_str()?;
            let camel_case = name.chars().all(char::is_alphanumeric);
            let is_test = |word: &str| matches!(word, "test" | "tests" | "Test" | "Tests");
            (camel_case && words(name).any(is_test)).then_some("*Test*/")
        },
        ..Self::BY_DIRECTORY
    };

    /// The rules of a language whose build keeps the tests of a target in a
    /// folder of their own, named after it: `AppTests`.
    pub(crate) const BY_TARGET: Self = Self {
        directory: |dir| {
            let name = dir.file_name()?.to_str()?;
            name.ends_with("Tests").then_some("*Tests/")
        },
        ..Self::BY_DIRECTORY
    };
}

/// How a language marks test code inside an application file.
pub struct InSourceTests {
    /// The text a file with tests of its own holds.
    pub marker: &'static str,
    /// Whether a node of a file with these bytes is in test code.
    pub(crate) holds: fn(&tree_sitter::Node, &[u8]) -> bool,
}

/// The words an outline prints before the names of the definitions that
/// languages call differently.
pub struct OutlineWords {
    /// A function or method.
    pub(crate) function: &'static str,
    /// A variable that can be assigned again.
    pub(crate) variable: &'static str,
}

impl OutlineWords {
    /// tilth's own words, for a language that keeps none of its own.
    pub(crate) const COMMON: Self = Self {
        function: "fn",
        variable: "var",
    };

    /// The word for an entry of `kind`.
    #[must_use]
    pub fn of(&self, kind: OutlineKind) -> &'static str {
        match kind {
            OutlineKind::Function => self.function,
            OutlineKind::Class => "class",
            OutlineKind::Actor => "actor",
            OutlineKind::Struct => "struct",
            OutlineKind::Union => "union",
            OutlineKind::Interface => "interface",
            OutlineKind::Trait => "trait",
            OutlineKind::Protocol => "protocol",
            OutlineKind::TypeAlias => "type",
            OutlineKind::Enum => "enum",
            OutlineKind::Constant => "const",
            OutlineKind::Static => "static",
            OutlineKind::ImmutableVariable => "val",
            OutlineKind::Variable => self.variable,
            OutlineKind::Export => "export",
            OutlineKind::Property => "prop",
            OutlineKind::Module => "mod",
            OutlineKind::Object => "object",
            OutlineKind::Extension => "extension",
            OutlineKind::Impl => "impl",
            OutlineKind::Import => "import",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::table::spec;

    #[test]
    fn stdlib_none_never_matches() {
        let rule = StdlibRule::None;
        assert!(!rule.matches("std"));
        assert!(!rule.matches(""));
        assert!(!rule.matches("anything.at.all"));
    }

    #[test]
    fn stdlib_prefixes_matches_only_listed_prefixes() {
        let rule = StdlibRule::Prefixes(&["std::", "core::", "alloc::"]);
        assert!(rule.matches("std::collections::HashMap"));
        assert!(rule.matches("core::mem"));
        assert!(rule.matches("alloc::vec::Vec"));
        // Bare segment without `::` separator is not a prefix match.
        assert!(!rule.matches("std"));
        // A crate that merely starts with the letters but not the prefix.
        assert!(!rule.matches("standard::thing"));
        assert!(!rule.matches("serde::Deserialize"));
    }

    #[test]
    fn stdlib_python_segment_matches_first_dotted_segment() {
        let rule = StdlibRule::PythonSegment(&["os", "sys", "json"]);
        assert!(rule.matches("os"));
        assert!(rule.matches("os.path"));
        assert!(rule.matches("json.decoder"));
        // First segment must match exactly — a longer name sharing a prefix must not.
        assert!(!rule.matches("ossify"));
        assert!(!rule.matches("requests"));
        assert!(!rule.matches("mypackage.os"));
    }

    // Go's rule (post-PR-71): a Paths allowlist keyed on the first `/`-segment.
    // A multi-segment import (`net/http`) is stdlib when its root (`net`) is in the
    // set; a bare local package (`mypackage`) is NOT stdlib. These pin that rule.
    #[test]
    fn stdlib_go_root_segment_is_stdlib() {
        let rule = StdlibRule::Paths(&["fmt", "net", "encoding"]);
        assert!(rule.matches("fmt"), "bare stdlib root");
        assert!(rule.matches("net/http"), "multi-segment stdlib via root");
        assert!(
            rule.matches("encoding/json"),
            "multi-segment stdlib via root"
        );
    }

    #[test]
    fn stdlib_go_non_root_is_not_stdlib() {
        let rule = StdlibRule::Paths(&["fmt", "net"]);
        // Local/third-party roots are not in the set.
        assert!(
            !rule.matches("mypackage"),
            "bare local package is not stdlib"
        );
        assert!(!rule.matches("github.com/gin-gonic/gin"));
        assert!(!rule.matches("golang.org/x/sync"));
        // Empty string has no stdlib root.
        assert!(!rule.matches(""));
        // A root that merely shares a prefix with a stdlib root must not match.
        assert!(!rule.matches("fmtlib"));
    }

    #[test]
    fn a_name_has_the_same_words_in_every_case_style() {
        for (text, expected) in [
            ("parse_test", &["parse", "test"][..]),
            ("parse test", &["parse", "test"]),
            ("--parse-test", &["parse", "test"]),
            ("parseTest", &["parse", "Test"]),
            ("PARSE_TEST", &["PARSE", "TEST"]),
            ("parseHTTPTest2", &["parse", "HTTP", "Test"]),
            ("größeÄndern", &["größe", "Ändern"]),
            ("inspect", &["inspect"]),
            ("createStream", &["create", "Stream"]),
            ("_1", &[]),
        ] {
            assert_eq!(words(text).collect::<Vec<_>>(), expected, "{text}");
        }
    }

    #[test]
    fn a_name_is_whole_by_its_rule() {
        let ruby = spec(Lang::Ruby).names;
        assert!(ruby.is_name("save!") && ruby.is_name("valid?") && ruby.is_name("größe"));
        assert!(!ruby.is_name("!") && !ruby.is_name("a!b") && !ruby.is_name("1st"));
        assert!(!NameRule::PLAIN.is_name("save!") && !NameRule::PLAIN.is_name("$ref"));
        let javascript = spec(Lang::JavaScript).names;
        assert!(javascript.is_name("$ref") && javascript.is_name("#count"));
        assert!(!javascript.is_name("#") && !javascript.is_name("a#count"));
        assert!(!NameRule::PLAIN.is_name(""));
    }
}

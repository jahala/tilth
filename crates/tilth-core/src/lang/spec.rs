//! Per-language data table. One `LangSpec` per `Lang` variant, looked up by
//! `spec(lang)`, the one place that tells languages apart: shared code asks the
//! table and never which language it reads. `tests/structure/languages.rs` of
//! the binary's crate holds that, and lists the definition rules that still
//! match on `Lang` (#544).
//!
//! An answer several languages share is a named constant or function here
//! (`DEFAULT_DEFS`, `TestRules::BY_DIRECTORY`, `OutlineWords::COMMON`); each
//! language's file holds what is its own.

use std::path::Path;

use tree_sitter_language::LanguageFn;

use crate::lang::definitions::Definitions;
use crate::lang::import_rules::ImportRules;
use crate::lang::treesitter::{
    definition_weight as default_definition_weight,
    extract_definition_name as default_extract_definition_name, DEFINITION_KINDS,
};
use crate::parsed::Parsed;
use crate::test_structure::{called_tests, TestEntry};
use crate::types::Lang;

/// Signature of [`LangSpec::callee_filter`]: the captured node and the file's
/// bytes.
pub type CalleeFilterFn = fn(&tree_sitter::Node, &[u8]) -> bool;

/// All per-language data and behavior in one record. Read via `spec(lang)`.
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
    /// Tree-sitter grammar, or `None` for languages without a shipped grammar
    /// (Dockerfile / Make). `outline_language` does `.map(Into::into)`.
    pub grammar: Option<LanguageFn>,
    /// Tree-sitter query for callee extraction (`callee_query_str`).
    pub callee_query: Option<&'static str>,
    /// How a member of a type reaches the others (`search::siblings`). `None`
    /// where tilth does not read it.
    pub(crate) siblings: Option<SiblingRules>,
    /// How to recognise a stdlib import for this language (`is_stdlib`).
    pub stdlib: StdlibRule,
    /// Build-manifest filenames contributed by this language (`package_root`).
    pub manifests: &'static [&'static str],
    /// Definition node kinds for AST definition detection (`DEFINITION_KINDS`).
    pub definition_kinds: &'static [&'static str],
    /// Node kinds that declare a name and hold no code of their own: a field
    /// of a class or struct, a property or constant a type declares, a member
    /// function declared without a body, and a name bound by assignment at
    /// module or class level. Symbol search counts them as definitions, under
    /// the rules `definitions.extract_name` and [`crate::lang::treesitter::rebinds`]
    /// apply. An enclosing-scope label never names one, so a usage in a
    /// field's initializer stays in its class.
    pub declaration_kinds: &'static [&'static str],
    /// What its nodes define, read by symbol search and by the scope of a line.
    pub defines: Definitions,
    /// How its files name other modules (`imports`).
    pub(crate) imports: ImportRules,
    /// What a name is made of (`Lang::names`).
    pub names: NameRule,
    /// Coarse comment-syntax family for cognitive-load stripping.
    pub strip_family: Option<StripFamily>,
    /// Rust, Ruby, Elixir, C++ and Swift: reject a `@callee` capture that
    /// `callee_query` matched too loosely, given the captured node and the
    /// file's bytes: Rust's raw macro tokens, Ruby's local variables, Elixir's
    /// function heads, and the C++ and Swift names that are not the callee of
    /// a call, whose callee no fixed-depth pattern can reach. Consumers of the
    /// capture apply it when present.
    pub callee_filter: Option<CalleeFilterFn>,
    /// Whether a name is a keyword whose use parses as a call, which a list
    /// of callees leaves out. A search for its callers still finds it.
    pub(crate) is_callee_keyword: fn(&str) -> bool,
    /// Where its tests are, and how a test file lists them.
    pub tests: TestRules,
    /// The words an outline prints before a name.
    pub words: OutlineWords,
    /// Definition-name extraction + weight (Elixir overrides the defaults).
    pub definitions: DefinitionOps,
}

/// How an import source is recognised as standard-library (and thus noise that
/// `tilth_deps` suppresses). Replaces the per-language `is_stdlib` match. Each
/// variant encodes one language's historical rule byte-for-byte.
pub enum StdlibRule {
    /// Language has no stdlib suppression.
    None,
    /// Source matches if it starts with any of these prefixes (Rust:
    /// `std::` / `core::` / `alloc::`).
    Prefixes(&'static [&'static str]),
    /// Source matches if its first `'.'`-delimited segment is in `set` (Python).
    PythonSegment(&'static [&'static str]),
    /// Source matches if its first `'/'`-delimited segment is in `set` (Go:
    /// the import's root path segment is a stdlib package root).
    GoRoots(&'static [&'static str]),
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
            Self::GoRoots(set) => set.contains(&source.split('/').next().unwrap_or(source)),
        }
    }
}

/// What a language's names are made of, as its grammar reads them: letters,
/// digits and `_` in every language (letters and digits of any script), and
/// not starting with a digit. A language may add characters that count as
/// letters (JavaScript's `$`, a shell function's `-`) and marks a name may
/// end with (Ruby's and Elixir's `valid?` and `save!`).
#[derive(Debug, Clone, Copy)]
pub struct NameRule {
    /// Characters that count as letters, anywhere in a name.
    pub letters: &'static [char],
    /// Characters one of which may end a name.
    pub marks: &'static [char],
}

impl NameRule {
    /// Letters, digits and `_` alone: the rule of most languages, and of a
    /// file in no known language.
    pub const PLAIN: Self = Self {
        letters: &[],
        marks: &[],
    };

    /// Whether `c` can start a name.
    #[must_use]
    pub fn starts(self, c: char) -> bool {
        c.is_alphabetic() || c == '_' || self.letters.contains(&c)
    }

    /// Whether `c` can follow the first character of a name.
    #[must_use]
    pub fn continues(self, c: char) -> bool {
        c.is_alphanumeric() || c == '_' || self.letters.contains(&c)
    }

    /// Whether `c` can end a name after the characters [`Self::continues`]
    /// accepts.
    #[must_use]
    pub fn ends(self, c: char) -> bool {
        self.marks.contains(&c)
    }

    /// Whether `s` is one whole name.
    #[must_use]
    pub fn is_name(self, s: &str) -> bool {
        let body = s.strip_suffix(|c| self.ends(c)).unwrap_or(s);
        let mut chars = body.chars();
        chars.next().is_some_and(|c| self.starts(c)) && chars.all(|c| self.continues(c))
    }
}

/// Coarse 6-way grouping of comment / log syntax for `strip::strip_noise`.
/// Deliberately *not* a 1:1 sibling of `Lang` (many languages share a family).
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
    /// By the name a method of the file gives it, `None` in a file without a
    /// method.
    Receiver(fn(&Parsed) -> Option<String>),
}

/// Where a language's tests are, and how a test file lists them.
pub struct TestRules {
    /// The test convention a file follows by the stem and the extension of
    /// its name, as a pattern: `*_test.go`. A test directory is read apart
    /// (`types::test_dir`).
    pub(crate) file_name: fn(&str, &str) -> Option<&'static str>,
    /// How a file that is no test file holds tests. `None` for a language
    /// that keeps them in test files.
    pub in_source: Option<InSourceTests>,
    /// The suites and cases of a test file (`test_structure::test_entries`).
    pub(crate) entries: fn(&Parsed) -> Vec<TestEntry>,
}

impl TestRules {
    /// The rules of a language whose tooling finds tests by directory alone.
    pub(crate) const BY_DIRECTORY: Self = Self {
        file_name: |_, _| None,
        in_source: None,
        entries: called_tests,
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
    pub function: &'static str,
    /// An interface or trait.
    pub interface: &'static str,
    /// A variable that can be assigned again.
    pub variable: &'static str,
    /// A module, or an object that groups definitions as one does.
    pub module: &'static str,
}

impl OutlineWords {
    /// tilth's own words, for a language that keeps none of its own.
    pub const COMMON: Self = Self {
        function: "fn",
        interface: "interface",
        variable: "let",
        module: "mod",
    };
}

/// Definition-name extraction + semantic weight for a language. The default
/// (`DEFAULT_DEFS`) walks standard field names; Elixir overrides both because
/// its definitions are `call` nodes.
pub struct DefinitionOps {
    /// Extract the defined symbol name from a definition node.
    pub extract_name: fn(tree_sitter::Node, &[&str]) -> Option<String>,
    /// Semantic ranking weight for a definition node.
    pub weight: fn(tree_sitter::Node, &[&str]) -> u16,
}

/// Shared default definition kinds — used by every language except Elixir, Go,
/// C and C++.
pub const DEFAULT_DEF_KINDS: &[&str] = DEFINITION_KINDS;

/// Default weight adapter: weight is keyed on the node kind, so the node's
/// `lines` argument is unused. Kept in the `(node, lines)` shape so every
/// `DefinitionOps.weight` has one uniform signature.
fn default_defs_weight(node: tree_sitter::Node, _lines: &[&str]) -> u16 {
    default_definition_weight(node.kind())
}

/// Shared default `DefinitionOps` — referenced by every non-Elixir spec.
pub const DEFAULT_DEFS: DefinitionOps = DefinitionOps {
    extract_name: default_extract_definition_name,
    weight: default_defs_weight,
};

/// The table of `lang`.
#[must_use]
pub fn spec(lang: Lang) -> &'static LangSpec {
    use crate::lang;
    match lang {
        Lang::Rust => &lang::rust::SPEC,
        Lang::TypeScript => &lang::typescript::SPEC,
        Lang::Tsx => &lang::tsx::SPEC,
        Lang::JavaScript => &lang::javascript::SPEC,
        Lang::Python => &lang::python::SPEC,
        Lang::Go => &lang::go::SPEC,
        Lang::Java => &lang::java::SPEC,
        Lang::Scala => &lang::scala::SPEC,
        Lang::C => &lang::c::SPEC,
        Lang::Cpp => &lang::cpp::SPEC,
        Lang::Ruby => &lang::ruby::SPEC,
        Lang::Php => &lang::php::SPEC,
        Lang::Swift => &lang::swift::SPEC,
        Lang::Kotlin => &lang::kotlin::SPEC,
        Lang::CSharp => &lang::csharp::SPEC,
        Lang::Elixir => &lang::elixir::SPEC,
        Lang::Dockerfile => &lang::dockerfile::SPEC,
        Lang::Make => &lang::make::SPEC,
        Lang::Bash => &lang::bash::SPEC,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── StdlibRule::matches — locks each variant's historical `is_stdlib` rule ──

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

    // Go's rule (post-PR-71): a GoRoots allowlist keyed on the first `/`-segment.
    // A multi-segment import (`net/http`) is stdlib when its root (`net`) is in the
    // set; a bare local package (`mypackage`) is NOT stdlib. These pin that rule.
    #[test]
    fn stdlib_go_root_segment_is_stdlib() {
        let rule = StdlibRule::GoRoots(&["fmt", "net", "encoding"]);
        assert!(rule.matches("fmt"), "bare stdlib root");
        assert!(rule.matches("net/http"), "multi-segment stdlib via root");
        assert!(
            rule.matches("encoding/json"),
            "multi-segment stdlib via root"
        );
    }

    #[test]
    fn stdlib_go_non_root_is_not_stdlib() {
        let rule = StdlibRule::GoRoots(&["fmt", "net"]);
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

    // ── spec() table invariants — every Lang resolves and its data is coherent ──

    #[test]
    fn spec_resolves_for_every_lang() {
        // Exercises the single surviving full-`Lang` dispatch over the whole set.
        for &lang in Lang::ALL {
            let s = spec(lang);
            assert!(!s.display.is_empty(), "{lang:?} has empty display name");
        }
    }

    #[test]
    fn only_dockerfile_and_make_lack_a_grammar() {
        for &lang in Lang::ALL {
            let has_grammar = spec(lang).grammar.is_some();
            let expected = !matches!(lang, Lang::Dockerfile | Lang::Make);
            assert_eq!(
                has_grammar, expected,
                "{lang:?} grammar presence mismatch (Dockerfile/Make have no shipped grammar)"
            );
        }
    }

    #[test]
    fn name_rule_languages() {
        for &lang in Lang::ALL {
            let names = spec(lang).names;
            let letters: &[char] = match lang {
                Lang::JavaScript | Lang::TypeScript | Lang::Tsx | Lang::Java | Lang::Scala => {
                    &['$']
                }
                Lang::Bash => &['-'],
                _ => &[],
            };
            let marks: &[char] = match lang {
                Lang::Ruby | Lang::Elixir => &['?', '!'],
                _ => &[],
            };
            assert_eq!(
                (names.letters, names.marks),
                (letters, marks),
                "{lang:?} name rule mismatch"
            );
        }
    }

    #[test]
    fn a_name_is_whole_by_its_rule() {
        let ruby = spec(Lang::Ruby).names;
        assert!(ruby.is_name("save!") && ruby.is_name("valid?") && ruby.is_name("größe"));
        assert!(!ruby.is_name("!") && !ruby.is_name("a!b") && !ruby.is_name("1st"));
        assert!(!NameRule::PLAIN.is_name("save!") && !NameRule::PLAIN.is_name("$ref"));
        assert!(spec(Lang::JavaScript).names.is_name("$ref"));
        assert!(!NameRule::PLAIN.is_name(""));
    }

    #[test]
    fn only_go_names_its_own_object_by_a_receiver() {
        for &lang in Lang::ALL {
            let own = spec(lang).siblings.as_ref().map(|siblings| &siblings.own);
            assert_eq!(
                matches!(own, Some(OwnObject::Receiver(_))),
                matches!(lang, Lang::Go),
                "{lang:?} receiver presence mismatch — only Go has method receivers"
            );
        }
    }

    #[test]
    fn only_rust_ruby_elixir_cpp_swift_and_scala_filter_callee_captures() {
        for &lang in Lang::ALL {
            assert_eq!(
                spec(lang).callee_filter.is_some(),
                matches!(
                    lang,
                    Lang::Rust | Lang::Ruby | Lang::Elixir | Lang::Cpp | Lang::Swift | Lang::Scala
                ),
                "{lang:?} callee-filter presence mismatch — only Rust's, Ruby's, \
                 Elixir's, C++'s, Swift's and Scala's callee queries have a pattern \
                 loose enough to need one"
            );
        }
    }

    #[test]
    fn only_rust_keeps_tests_in_application_files() {
        for &lang in Lang::ALL {
            assert_eq!(
                spec(lang).tests.in_source.is_some(),
                matches!(lang, Lang::Rust),
                "{lang:?} in-source tests presence mismatch — only Rust marks \
                 test code by attribute inside an application file"
            );
        }
    }

    #[test]
    fn extensions_are_unique_across_langs() {
        // detect_file_type scans Lang::ALL and returns the first lang whose
        // `spec.extensions` contains the ext. Overlapping extensions would make
        // detection order-dependent and silently misroute files.
        let mut seen: Vec<(&str, Lang)> = Vec::new();
        for &lang in Lang::ALL {
            for &ext in spec(lang).extensions {
                if let Some((_, other)) = seen.iter().find(|(e, _)| *e == ext) {
                    panic!("extension {ext:?} claimed by both {other:?} and {lang:?}");
                }
                seen.push((ext, lang));
            }
        }
    }

    #[test]
    fn only_elixir_go_and_c_family_override_definition_kinds() {
        // The refactor's shared-default-plus-override design: every spec points at
        // DEFAULT_DEF_KINDS except Elixir, whose definitions are `call` nodes, Go,
        // whose `type`/`const`/`var` names live on specs inside a declaration,
        // and C/C++, whose types are defined by `*_specifier` nodes with a body.
        for &lang in Lang::ALL {
            let uses_default = spec(lang).definition_kinds == DEFAULT_DEF_KINDS;
            assert_eq!(
                uses_default,
                !matches!(lang, Lang::Elixir | Lang::Go | Lang::C | Lang::Cpp),
                "{lang:?} definition_kinds override mismatch — only Elixir, Go, C and C++ diverge"
            );
        }
    }

    /// A misspelled kind would match no node and fail silently.
    #[test]
    fn every_declaration_kind_is_a_node_kind_of_its_grammar() {
        for &lang in Lang::ALL {
            let s = spec(lang);
            if s.declaration_kinds.is_empty() {
                continue;
            }
            let grammar: tree_sitter::Language = s.grammar.expect("a grammar").into();
            for kind in s.declaration_kinds {
                assert_ne!(
                    grammar.id_for_node_kind(kind, true),
                    0,
                    "{lang:?}: {kind} is no node kind of its grammar"
                );
                assert!(
                    !s.definition_kinds.contains(kind),
                    "{lang:?}: {kind} is a definition kind too"
                );
            }
        }
    }

    // ── Pinned per-language data the dispatch sites read ──

    #[test]
    fn pinned_spec_fields() {
        assert_eq!(spec(Lang::Rust).display, "Rust");
        assert_eq!(spec(Lang::Rust).extensions, &["rs"]);
        assert_eq!(spec(Lang::Rust).manifests, &["Cargo.toml"]);

        assert_eq!(spec(Lang::Go).extensions, &["go"]);
        assert_eq!(spec(Lang::Go).manifests, &["go.mod"]);

        assert_eq!(spec(Lang::Python).extensions, &["py", "pyi"]);
        assert_eq!(
            spec(Lang::Python).manifests,
            &["pyproject.toml", "setup.py"]
        );

        assert_eq!(spec(Lang::Elixir).manifests, &["mix.exs"]);
        assert!(spec(Lang::Elixir).grammar.is_some());
    }
}

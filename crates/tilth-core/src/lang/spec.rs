//! Per-language data table. One `LangSpec` per `Lang` variant, looked up by the
//! single `spec(lang)` match — the only surviving full-`Lang` dispatch in the
//! crate. Every former `match lang` site reads a field on `spec(lang)` instead.
//!
//! Shared, language-agnostic behavior (the default definition kinds, default
//! definition-name extraction and weight) lives once as `DEFAULT_*` items; only
//! the languages that diverge carry their own values.

use std::path::Path;

use tree_sitter_language::LanguageFn;

use crate::lang::treesitter::{
    definition_weight as default_definition_weight,
    extract_definition_name as default_extract_definition_name, DEFINITION_KINDS,
};
use crate::types::Lang;

/// Signature of [`LangSpec::test_site`]: the captured node, the file's bytes,
/// the file's path, and the search scope that path is judged relative to.
pub type TestSiteFn = fn(&tree_sitter::Node, &[u8], &Path, &Path) -> bool;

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
    /// Tree-sitter grammar, or `None` for languages without a shipped grammar
    /// (Dockerfile / Make). `outline_language` does `.map(Into::into)`.
    pub grammar: Option<LanguageFn>,
    /// Tree-sitter query for callee extraction (`callee_query_str`).
    pub callee_query: Option<&'static str>,
    /// Tree-sitter query for self/this sibling references (`sibling_query_str`).
    pub sibling_query: Option<&'static str>,
    /// How to recognise a stdlib import for this language (`is_stdlib`).
    pub stdlib: StdlibRule,
    /// Build-manifest filenames contributed by this language (`package_root`).
    pub manifests: &'static [&'static str],
    /// Definition node kinds for AST definition detection (`DEFINITION_KINDS`).
    pub definition_kinds: &'static [&'static str],
    /// Whether `'` denotes a lifetime tick rather than a char delimiter
    /// (`Lang::has_lifetimes`).
    pub has_lifetimes: bool,
    /// Whether `"""` and `'''` delimit a string that may hold bare quotes
    /// (`Lang::has_triple_quoted_strings`).
    pub triple_quoted_strings: bool,
    /// Which comment markers the language has (`Lang::comments`).
    pub comments: Comments,
    /// What a name is made of (`Lang::names`).
    pub names: NameRule,
    /// How a string holds code, or `None` when no string does
    /// (`Lang::interpolation`).
    pub interpolation: Option<Interpolation>,
    /// How a literal delimited by other than a plain quote is written, or
    /// `None` when the language has none (`Lang::delimited_literals`).
    pub delimited_literals: Option<DelimitedLiterals>,
    /// Coarse comment-syntax family for cognitive-load stripping.
    pub strip_family: Option<StripFamily>,
    /// Go-only: extract the method receiver name from file content.
    pub extract_receiver: Option<fn(&str, &tree_sitter::Language) -> Option<String>>,
    /// Rust, Ruby, Elixir, C++ and Swift: reject a `@callee` capture that
    /// `callee_query` matched too loosely, given the captured node and the
    /// file's bytes: Rust's raw macro tokens, Ruby's local variables, Elixir's
    /// function heads, and the C++ and Swift names that are not the callee of
    /// a call, whose callee no fixed-depth pattern can reach. Consumers of the
    /// capture apply it when present.
    pub callee_filter: Option<CalleeFilterFn>,
    /// Rust-only: whether a call site is test code by a signal only the source
    /// carries — a `#[test]` function, a `#[cfg(test)]` module, or a file under
    /// a `tests` directory. Languages whose tests `is_test_file` recognises
    /// from the filename alone leave this `None`.
    pub test_site: Option<TestSiteFn>,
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

/// The comment markers a language has. Where a language has no such
/// comment the same bytes are code: `//` is Python's floor division, `/*`
/// is a glob in a shell's `${p%/*}`, `#` starts a C preprocessor line.
#[derive(Debug, Clone, Copy)]
pub struct Comments {
    /// Whether a `#` that starts a word opens a line comment.
    pub hash: bool,
    /// Whether `//` opens a line comment and `/*` a block comment.
    pub slash: bool,
}

impl Comments {
    /// No comment markers: a file in no known language.
    pub const NONE: Self = Self {
        hash: false,
        slash: false,
    };

    /// `#` line comments alone: Python, Ruby, Elixir, a shell, a Makefile,
    /// a Dockerfile.
    pub const HASH: Self = Self {
        hash: true,
        slash: false,
    };

    /// `//` and `/* */` comments alone: the C family and its heirs.
    pub const SLASH: Self = Self {
        hash: false,
        slash: true,
    };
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

/// How a language writes code inside a string: a JavaScript template's
/// `${…}`, Ruby's `#{…}`, Swift's `\(…)`. Each such hole is code, read to
/// the bracket that closes it; the rest of the string is text.
#[derive(Debug, Clone, Copy)]
pub struct Interpolation {
    /// The quotes whose strings hold code.
    pub quotes: &'static [u8],
    /// Whether the source before such a quote marks its string as one that
    /// holds code: `f"…"` in Python, `$"…"` in C#. `None` when every string
    /// opened by one of `quotes` does.
    pub marked: Option<fn(&[u8]) -> bool>,
    /// The ways a hole opens.
    pub holes: &'static [Hole],
}

/// One way a hole opens in a string, and the byte that closes it.
#[derive(Debug, Clone, Copy)]
pub struct Hole {
    /// The text that opens the hole, ending in its opening bracket when it
    /// has one: `${`, `\(`.
    pub opens: &'static [u8],
    /// The byte that closes the hole: `}`, `)`, or a shell's `` ` ``.
    pub closes: u8,
}

/// How a language writes a literal delimited by other than a plain quote:
/// a regex literal (`/'/g` in JavaScript, `#/'/#` in Swift) and a sigil
/// (`%w(…)` and `%r{…}` in Ruby, `~s(…)` and `~r/…/` in Elixir). Its body
/// is text in which a quote or a comment marker opens nothing.
#[derive(Debug, Clone, Copy)]
pub struct DelimitedLiterals {
    /// Whether a `/` where an operand may start opens a regex, closed by
    /// the next `/` outside a `[…]` class on the same line. After an
    /// operand (a name, a number, a closing `)` or `]`, a string) a `/`
    /// divides.
    pub slash: bool,
    /// The words after which an operand starts, so a `/` after one opens a
    /// regex: `return /x/`, `if /x/ =~ s`.
    pub operand_words: &'static [&'static str],
    /// Whether a line break ends an expression, so an operand starts on the
    /// next line: a Ruby statement ends at its line's end, and a `%w(…)`
    /// or a `/x/` that starts a line opens a literal.
    pub line_ends_expression: bool,
    /// Whether `#`s before a `/` open a regex that the same `#`s after a
    /// `/` close, and that may span lines: Swift's `#/…/#`.
    pub hashes: bool,
    /// How a sigil is written, or `None` when the language has none.
    pub sigils: Option<Sigils>,
}

/// How a language writes a sigil: a marker, a type, and a delimiter of
/// the writer's choice. The sigil closes at the same delimiter, or at the
/// closing bracket of an opening one: Ruby's `%w(…)`, Elixir's `~s<…>`.
#[derive(Debug, Clone, Copy)]
pub struct Sigils {
    /// The byte that opens one: Ruby's `%`, Elixir's `~`.
    pub marker: u8,
    /// Whether the marker is also a binary operator, as Ruby's `%` takes a
    /// remainder. After an operand it is one, as a `/` divides there.
    pub operator: bool,
    /// Whether a bracket delimiter nests: Ruby's `%w(a (b))` closes at its
    /// second `)`, Elixir's `~w(a (b))` at its first.
    pub nests: bool,
    /// Reads the bytes after the marker: the body of the sigil they open
    /// and the offset of its delimiter, or `None` when they open none.
    pub opens: fn(&[u8]) -> Option<(SigilBody, usize)>,
}

/// What a sigil's body holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigilBody {
    /// A regex, read as a regex literal's body is.
    Regex,
    /// Text, read as a string's is. Its holes are code when `holds_code`,
    /// by the language's [`Interpolation`].
    Text { holds_code: bool },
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

/// The single surviving full-`Lang` dispatch. Every other former `match lang`
/// reads a field on the returned spec.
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
    use crate::lang::mod_all_langs_for_test;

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
        for &lang in mod_all_langs_for_test() {
            let s = spec(lang);
            assert!(!s.display.is_empty(), "{lang:?} has empty display name");
        }
    }

    #[test]
    fn only_dockerfile_and_make_lack_a_grammar() {
        for &lang in mod_all_langs_for_test() {
            let has_grammar = spec(lang).grammar.is_some();
            let expected = !matches!(lang, Lang::Dockerfile | Lang::Make);
            assert_eq!(
                has_grammar, expected,
                "{lang:?} grammar presence mismatch (Dockerfile/Make have no shipped grammar)"
            );
        }
    }

    #[test]
    fn only_rust_has_lifetimes() {
        for &lang in mod_all_langs_for_test() {
            assert_eq!(
                spec(lang).has_lifetimes,
                matches!(lang, Lang::Rust),
                "{lang:?} lifetime flag mismatch — only Rust uses `'` for lifetime ticks"
            );
        }
    }

    #[test]
    fn triple_quoted_string_languages() {
        for &lang in mod_all_langs_for_test() {
            assert_eq!(
                spec(lang).triple_quoted_strings,
                matches!(
                    lang,
                    Lang::Python
                        | Lang::Scala
                        | Lang::Kotlin
                        | Lang::Swift
                        | Lang::Java
                        | Lang::CSharp
                        | Lang::Elixir
                ),
                "{lang:?} triple-quoted string flag mismatch"
            );
        }
    }

    #[test]
    fn hash_comment_languages() {
        for &lang in mod_all_langs_for_test() {
            assert_eq!(
                spec(lang).comments.hash,
                matches!(
                    lang,
                    Lang::Python
                        | Lang::Ruby
                        | Lang::Bash
                        | Lang::Elixir
                        | Lang::Make
                        | Lang::Dockerfile
                        | Lang::Php
                ),
                "{lang:?} hash comment flag mismatch"
            );
        }
    }

    #[test]
    fn slash_comment_languages() {
        for &lang in mod_all_langs_for_test() {
            assert_eq!(
                spec(lang).comments.slash,
                !matches!(
                    lang,
                    Lang::Python
                        | Lang::Ruby
                        | Lang::Bash
                        | Lang::Elixir
                        | Lang::Make
                        | Lang::Dockerfile
                ),
                "{lang:?} slash comment flag mismatch"
            );
        }
    }

    #[test]
    fn delimited_literal_languages() {
        for &lang in mod_all_langs_for_test() {
            let rule = spec(lang).delimited_literals;
            let forms = rule.map(|rule| {
                let sigils = rule.sigils.map(|s| (s.marker, s.operator, s.nests));
                (rule.slash, rule.line_ends_expression, rule.hashes, sigils)
            });
            let want = match lang {
                Lang::JavaScript | Lang::TypeScript | Lang::Tsx => Some((true, false, false, None)),
                Lang::Ruby => Some((true, true, false, Some((b'%', true, true)))),
                Lang::Elixir => Some((false, false, false, Some((b'~', false, false)))),
                Lang::Swift => Some((true, false, true, None)),
                _ => None,
            };
            assert_eq!(forms, want, "{lang:?} delimited literal forms mismatch");
        }
    }

    #[test]
    fn interpolation_languages() {
        for &lang in mod_all_langs_for_test() {
            assert_eq!(
                spec(lang).interpolation.is_some(),
                !matches!(
                    lang,
                    Lang::Rust
                        | Lang::Go
                        | Lang::Java
                        | Lang::C
                        | Lang::Cpp
                        | Lang::Dockerfile
                        | Lang::Make
                ),
                "{lang:?} interpolation mismatch"
            );
        }
    }

    #[test]
    fn name_rule_languages() {
        for &lang in mod_all_langs_for_test() {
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
    fn only_go_extracts_a_receiver() {
        for &lang in mod_all_langs_for_test() {
            assert_eq!(
                spec(lang).extract_receiver.is_some(),
                matches!(lang, Lang::Go),
                "{lang:?} receiver-extractor presence mismatch — only Go has method receivers"
            );
        }
    }

    #[test]
    fn only_rust_ruby_elixir_cpp_swift_and_scala_filter_callee_captures() {
        for &lang in mod_all_langs_for_test() {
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
    fn only_rust_detects_test_sites() {
        for &lang in mod_all_langs_for_test() {
            assert_eq!(
                spec(lang).test_site.is_some(),
                matches!(lang, Lang::Rust),
                "{lang:?} test-site detector presence mismatch — only Rust marks \
                 test code by attribute and `tests/` directory rather than by \
                 the filename conventions `is_test_file` knows"
            );
        }
    }

    #[test]
    fn extensions_are_unique_across_langs() {
        // detect_file_type scans ALL_LANGS and returns the first lang whose
        // `spec.extensions` contains the ext. Overlapping extensions would make
        // detection order-dependent and silently misroute files.
        let mut seen: Vec<(&str, Lang)> = Vec::new();
        for &lang in mod_all_langs_for_test() {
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
        for &lang in mod_all_langs_for_test() {
            let uses_default = spec(lang).definition_kinds == DEFAULT_DEF_KINDS;
            assert_eq!(
                uses_default,
                !matches!(lang, Lang::Elixir | Lang::Go | Lang::C | Lang::Cpp),
                "{lang:?} definition_kinds override mismatch — only Elixir, Go, C and C++ diverge"
            );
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
        assert!(spec(Lang::Go).extract_receiver.is_some());

        assert_eq!(spec(Lang::Python).extensions, &["py", "pyi"]);
        assert_eq!(
            spec(Lang::Python).manifests,
            &["pyproject.toml", "setup.py"]
        );

        assert_eq!(spec(Lang::Elixir).manifests, &["mix.exs"]);
        assert!(spec(Lang::Elixir).grammar.is_some());
    }
}

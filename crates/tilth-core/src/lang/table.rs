//! The one place that tells languages apart: from a `Lang` to its `LangSpec`.
//! Shared code asks the table and never which language it reads, which
//! `tests/structure/languages.rs` of the binary's crate holds.

use crate::lang::spec::LangSpec;
use crate::lang::{
    bash, c, cpp, csharp, dockerfile, elixir, go, java, javascript, kotlin, make, php, python,
    ruby, rust, scala, swift, tsx, typescript,
};
use crate::types::Lang;

/// The table of `lang`.
#[must_use]
pub fn spec(lang: Lang) -> &'static LangSpec {
    match lang {
        Lang::Rust => &rust::SPEC,
        Lang::TypeScript => &typescript::SPEC,
        Lang::Tsx => &tsx::SPEC,
        Lang::JavaScript => &javascript::SPEC,
        Lang::Python => &python::SPEC,
        Lang::Go => &go::SPEC,
        Lang::Java => &java::SPEC,
        Lang::Scala => &scala::SPEC,
        Lang::C => &c::SPEC,
        Lang::Cpp => &cpp::SPEC,
        Lang::Ruby => &ruby::SPEC,
        Lang::Php => &php::SPEC,
        Lang::Swift => &swift::SPEC,
        Lang::Kotlin => &kotlin::SPEC,
        Lang::CSharp => &csharp::SPEC,
        Lang::Elixir => &elixir::SPEC,
        Lang::Dockerfile => &dockerfile::SPEC,
        Lang::Make => &make::SPEC,
        Lang::Bash => &bash::SPEC,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::spec::OwnObject;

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
            let signs: &[char] = match lang {
                Lang::JavaScript | Lang::TypeScript | Lang::Tsx => &['#'],
                _ => &[],
            };
            let marks: &[char] = match lang {
                Lang::Ruby | Lang::Elixir => &['?', '!'],
                _ => &[],
            };
            assert_eq!(
                (names.signs, names.letters, names.marks),
                (signs, letters, marks),
                "{lang:?} name rule mismatch"
            );
        }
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

    /// The data the shared code reads of a language.
    #[test]
    fn pinned_spec_fields() {
        assert_eq!(spec(Lang::Rust).display, "Rust");
        assert_eq!(spec(Lang::Rust).extensions, &["rs"]);
        assert_eq!(spec(Lang::Rust).manifests, &["Cargo.toml"]);

        assert_eq!(spec(Lang::Go).extensions, &["go"]);
        assert_eq!(spec(Lang::Go).manifests, &["go.mod"]);

        assert_eq!(spec(Lang::Python).extensions, &["py", "pyi", "pyw"]);
        assert_eq!(
            spec(Lang::Python).manifests,
            &["pyproject.toml", "setup.py"]
        );

        assert_eq!(spec(Lang::Elixir).manifests, &["mix.exs"]);
        assert!(spec(Lang::Elixir).grammar.is_some());
    }
}

//! Imports as data, one per module a statement names, and the files they
//! name. What an import looks like and which files it names is each
//! language's own answer, in its `ImportRules`; the walk here is the same
//! for all.

mod resolve;

pub(crate) use resolve::{can_be_imported, resolves_imports};
pub use resolve::{resolve_related_files, resolve_related_units, resolve_units, Unit};

use streaming_iterator::StreamingIterator;

use crate::lang::import_rules::{source_by_shape, Binding, Import, ModDecl, Reference, Statements};
use crate::lang::outline_language;
use crate::lang::table::spec;
use crate::lang::treesitter::compiled_query;
use crate::parsed::Parsed;
use crate::types::Lang;

/// Every `mod name;` declaration in `parsed`, in source order; none
/// outside Rust. [`extract_imports`] gives the `use` statements;
/// [`resolve_related_files`] resolves both kinds.
#[must_use]
pub fn rust_mod_declarations(parsed: &Parsed) -> Vec<ModDecl> {
    references(parsed)
        .into_iter()
        .filter_map(|reference| match reference {
            Reference::Mod(decl) => Some(decl),
            Reference::Import { .. } => None,
        })
        .collect()
}

/// Every module `parsed` imports, one [`Import`] per module, in source order.
///
/// In Go, Rust, Python, JavaScript, TypeScript, Scala, Elixir, Java,
/// Kotlin, PHP, C# and Swift, statements come from the syntax tree, so an
/// import-shaped line inside a string is not one and an alias is not part
/// of a source. A JavaScript or TypeScript re-export (`export … from "m"`)
/// imports `m` too, and so does a `require("m")` call anywhere in the
/// file, unless the file declares a function `require` in a scope around
/// the call. A Rust `mod m;` is no statement; see
/// [`rust_mod_declarations`]. In C,
/// C++ and Bash, where an import is one line naming one file, each line
/// `is_import_line` accepts gives one import, its source read by
/// `extract_import_source`. A statement that does not spell its module
/// out, such as a shell `source "$dir/lib.sh"`, gives none. Languages without
/// imports tilth reads give none.
#[must_use]
pub fn extract_imports(parsed: &Parsed) -> Vec<Import> {
    only_imports(references(parsed))
}

/// The imports among `references`.
fn only_imports(references: Vec<Reference>) -> Vec<Import> {
    references
        .into_iter()
        .filter_map(|reference| match reference {
            Reference::Import { import, .. } => Some(import),
            Reference::Mod(_) => None,
        })
        .collect()
}

/// Every module `parsed` names, in source order: its imports, as
/// [`extract_imports`] reads them, and in Rust its `mod` declarations.
pub(crate) fn references(parsed: &Parsed) -> Vec<Reference> {
    references_in_tree(parsed.root(), parsed.text(), parsed.lang())
}

/// [`references`] under `root`, a node of a tree parsed from `content`.
fn references_in_tree(root: tree_sitter::Node, content: &str, lang: Lang) -> Vec<Reference> {
    let mut out = Vec::new();
    match spec(lang).imports.statements {
        Statements::None => {}
        Statements::Lines => out.extend(line_imports(content, lang)),
        Statements::Tree {
            query,
            max_depth,
            read,
            ..
        } => {
            let grammar = outline_language(lang);
            if let Some(query) = grammar.and_then(|grammar| compiled_query(&grammar, query)) {
                let mut cursor = tree_sitter::QueryCursor::new();
                cursor.set_max_start_depth(max_depth);
                let mut matches = cursor.matches(query, root, content.as_bytes());
                while let Some(found) = matches.next() {
                    for capture in found.captures() {
                        read(capture.node, content, &mut out);
                    }
                }
            }
        }
    }
    // A statement that does not spell its module out names none.
    out.retain(|reference| match reference {
        Reference::Import { import, .. } => !import.source.is_empty(),
        Reference::Mod(_) => true,
    });
    out
}

/// One import per line `is_import_line` accepts.
fn line_imports(content: &str, lang: Lang) -> impl Iterator<Item = Reference> + '_ {
    content
        .lines()
        .zip(1..)
        .filter(move |(line, _)| is_import_line(line, lang))
        .map(move |(text, line)| {
            Reference::from(Import {
                source: extract_import_source(text, Some(lang)),
                line,
                start_line: line,
                end_line: line,
                // An include, and a sourced script, make every name the file
                // declares visible.
                bindings: vec![Binding::Glob],
            })
        })
}

/// The module an import statement names, read from its text: `std::fs` for
/// `use std::fs;`, `react` for `import X from "react"`, `collections` for
/// `from collections import X`. Without a `lang`, the statement's own form
/// decides, and Elixir's `use` reads as Rust's.
#[must_use]
pub fn extract_import_source(text: &str, lang: Option<Lang>) -> String {
    let source_in = lang.map_or(source_by_shape as fn(&str) -> &str, |lang| {
        spec(lang).imports.source_in
    });
    source_in(text.trim().trim_end_matches(';')).to_string()
}

/// Whether `line` opens an import statement of `lang`.
#[must_use]
pub fn is_import_line(line: &str, lang: Lang) -> bool {
    (spec(lang).imports.is_line)(line.trim_start())
}

/// Whether `source`, an import of `lang` read alone, names code outside the
/// project.
#[must_use]
pub fn is_external(source: &str, lang: Lang) -> bool {
    (spec(lang).imports.is_external)(source)
}

/// The package `parsed` declares, where its language's files declare one.
pub(crate) fn declared_package(parsed: &Parsed) -> Option<String> {
    let package = spec(parsed.lang()).imports.package.as_ref()?;
    (package.declared)(parsed.root(), parsed.text())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsed::parse;
    use crate::test_imports::{assert_binds, sources};

    /// A query that does not compile would find no import and fail silently.
    #[test]
    fn every_statement_query_compiles_for_its_grammar() {
        for &lang in Lang::ALL {
            let Statements::Tree { query, .. } = spec(lang).imports.statements else {
                continue;
            };
            let grammar = outline_language(lang).expect("a grammar");
            assert!(compiled_query(&grammar, query).is_some(), "{lang:?}");
        }
    }

    /// A misspelled kind would match no node, and the outline would list no
    /// import. Elixir names words.
    #[test]
    fn every_outlined_import_is_of_a_node_kind_of_its_grammar() {
        for &lang in Lang::ALL.iter().filter(|lang| **lang != Lang::Elixir) {
            for kind in spec(lang).imports.statements.outlined() {
                let grammar = outline_language(lang).expect("a grammar");
                assert!(
                    grammar.id_for_node_kind(kind, true) != 0,
                    "{lang:?} has no {kind}"
                );
            }
        }
    }

    #[test]
    fn import_shaped_text_in_a_string_is_not_an_import() {
        let python = "DOC = \"\"\"\nimport not_a_module\n\"\"\"\nimport real\n";
        assert_eq!(sources(python, Lang::Python), ["real"]);
    }

    #[test]
    fn line_languages_give_one_import_per_line() {
        let bash = "source ./lib.sh\nsource \"$DIR/x.sh\"\n";
        assert_eq!(sources(bash, Lang::Bash), ["./lib.sh"]);
        let c = "#include \"util.h\"\n#include <stdio.h>\n";
        assert_eq!(sources(c, Lang::C), ["\"util.h\"", "<stdio.h>"]);
    }

    #[test]
    fn an_include_or_a_sourced_script_binds_everything_it_declares() {
        for lang in [Lang::C, Lang::Cpp] {
            assert_binds(
                "#include \"util.h\"\n#include <stdio.h>\n",
                lang,
                &[
                    ("\"util.h\"", vec![Binding::Glob]),
                    ("<stdio.h>", vec![Binding::Glob]),
                ],
            );
        }
        assert_binds(
            "source ./lib.sh\n",
            Lang::Bash,
            &[("./lib.sh", vec![Binding::Glob])],
        );
    }
    #[test]
    fn each_language_knows_its_import_lines() {
        for (lang, lines) in [
            (Lang::Rust, &["use a::b;"][..]),
            (
                Lang::TypeScript,
                &["import a from \"a\";", "import{a} from \"a\";"],
            ),
            (
                Lang::Tsx,
                &["import a from \"a\";", "import{a} from \"a\";"],
            ),
            (
                Lang::JavaScript,
                &["import a from \"a\";", "import{a} from \"a\";"],
            ),
            (Lang::Python, &["import a", "from a import b"]),
            (Lang::Go, &["import \"a\""]),
            (Lang::Java, &["import a.b;"]),
            (Lang::Scala, &["import a.b"]),
            (Lang::Kotlin, &["import a.b"]),
            (Lang::C, &["#include <a.h>"]),
            (Lang::Cpp, &["#include <a>"]),
            (Lang::Elixir, &["alias A", "import A", "use A", "require A"]),
            (Lang::Bash, &["source a", ". a"]),
        ] {
            for line in lines {
                assert!(
                    is_import_line(&format!("  {line}"), lang),
                    "{lang:?} {line}"
                );
                assert!(
                    !is_import_line(&format!("x {line}"), lang),
                    "{lang:?} {line}"
                );
            }
        }
    }

    #[test]
    fn each_language_tells_a_local_source_from_an_external_one() {
        for (lang, local, external) in [
            (
                Lang::Rust,
                &["crate::a", "self::a", "super::a"][..],
                &["a::b", "crates::a"][..],
            ),
            (Lang::TypeScript, &["./a", "@/a", "~/a"], &["a", "@a/b"]),
            (Lang::Tsx, &["./a", "@/a", "~/a"], &["a", "@a/b"]),
            (Lang::JavaScript, &["./a", "@/a", "~/a"], &["a", "@a/b"]),
            (Lang::Python, &[".", ".a"], &["a.b"]),
            (Lang::Bash, &["./a.sh"], &["a.sh", "/a.sh"]),
            (Lang::C, &["\"a.h\""], &["<a.h>"]),
            (Lang::Cpp, &["\"a.h\""], &["<a>"]),
            // Only a build system, or the disk, knows the project's own.
            (Lang::Go, &[], &["a/b"]),
            (Lang::Java, &[], &["a.b"]),
            (Lang::Scala, &[], &["a.b"]),
            (Lang::Kotlin, &[], &["a.b"]),
            (Lang::Elixir, &[], &["A.B"]),
            (Lang::Php, &[], &["A\\B"]),
            (Lang::CSharp, &[], &["A.B"]),
            (Lang::Swift, &[], &["A"]),
        ] {
            for source in local {
                assert!(!is_external(source, lang), "{lang:?} {source}");
            }
            for source in external {
                assert!(is_external(source, lang), "{lang:?} {source}");
            }
        }
    }

    #[test]
    fn a_file_is_in_the_package_it_declares() {
        for (content, lang, package) in [
            ("package a\n", Lang::Go, Some("a")),
            ("package a.b;\nclass X {}\n", Lang::Java, Some("a.b")),
            ("@Beta package a.b;\n", Lang::Java, Some("a.b")),
            ("class X {}\n", Lang::Java, None),
            ("package a.b\nfun x() = 1\n", Lang::Kotlin, Some("a.b")),
            ("fun x() = 1\n", Lang::Kotlin, None),
            ("package a.b\nobject X\n", Lang::Scala, Some("a.b")),
            ("pub mod a {}\n", Lang::Rust, None),
        ] {
            assert_eq!(
                declared_package(&parse(content, lang)).as_deref(),
                package,
                "{lang:?} {content:?}"
            );
        }
    }

    /// The form of a statement tells what it names, but for Elixir's `use`
    /// and `import`, which only the language tells from Rust's and Python's.
    #[test]
    fn a_statements_text_names_its_module() {
        for (lang, statement, module) in [
            (Some(Lang::Rust), "use std::fs;", "std::fs"),
            (Some(Lang::Rust), "use std::{fs, io};", "std"),
            (
                Some(Lang::Php),
                "use App\\Models\\User;",
                "App\\Models\\User",
            ),
            (Some(Lang::Tsx), "import X from \"react\";", "react"),
            (Some(Lang::JavaScript), "import './side';", "./side"),
            (Some(Lang::Java), "import java.util.List;", "java.util.List"),
            (Some(Lang::Python), "from a.b import c, d", "a.b"),
            (Some(Lang::C), "#include <stdio.h>", "<stdio.h>"),
            (Some(Lang::C), "#include<stdio.h>", "<stdio.h>"),
            (Some(Lang::Cpp), "#include \"a.hpp\"", "\"a.hpp\""),
            (Some(Lang::CSharp), "using System.Text;", "System.Text"),
            (
                Some(Lang::Elixir),
                "use Plug.Builder, init: 1",
                "Plug.Builder",
            ),
            (Some(Lang::Elixir), "import A.B", "A.B"),
            (Some(Lang::Elixir), "require Logger", "Logger"),
            (None, "use a::b;", "a::b"),
        ] {
            assert_eq!(
                extract_import_source(statement, lang),
                module,
                "{lang:?} {statement}"
            );
        }
    }
}

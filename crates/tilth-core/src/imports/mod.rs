//! Imports as data, one per module a statement names, and the files they
//! name. What an import looks like and which files it names is each
//! language's own answer, in its `ImportRules`; the walk here is the same
//! for all.

mod resolve;

pub(crate) use resolve::{reached_by_import, resolves_imports, Taken};
pub use resolve::{resolve_related_files, resolve_units, Unit};

use streaming_iterator::StreamingIterator;

use crate::lang::import_rules::{source_by_shape, Import, ModDecl, Reference, Statements};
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
/// Statements come from the syntax tree, so an import-shaped line inside a
/// string or a comment is not one, and an alias or a comment is not part of a
/// source. A JavaScript or TypeScript re-export (`export … from "m"`)
/// imports `m` too, and so does a `require("m")` call anywhere in the
/// file, unless the file declares a function `require` in a scope around
/// the call. A Rust `mod m;` is no statement; see
/// [`rust_mod_declarations`]. In C and C++ an `#include` or `#import` is an
/// import, in Bash a `source` or `.` command, in Ruby a `require`,
/// `require_relative`, `load` or `autoload` call, and in PHP a `use`, and an
/// `include` or `require` anywhere in the file. A statement that does not
/// spell its module out, such as a shell `source "$dir/lib.sh"` or a C
/// `#include CONFIG_H`, gives none. Languages without imports tilth reads
/// give none.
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

/// What the path of `lang` that starts at `node`, a word of the language's own,
/// names without an import: Rust's `crate::a::b`.
pub(crate) fn written_out(node: tree_sitter::Node, content: &str, lang: Lang) -> Vec<Reference> {
    let mut out = Vec::new();
    if let Statements::Tree { read, .. } = spec(lang).imports.statements {
        read(node, content, &mut out);
    }
    out
}

/// The module an import statement names, read from its text: `std::fs` for
/// `use std::fs;`, `react` for `import X from "react"`, `collections` for
/// `from collections import X`. Without a `lang`, the statement's own form
/// decides, and Elixir's `use` reads as Rust's.
#[must_use]
pub fn extract_import_source(text: &str, lang: Option<Lang>) -> String {
    let source_in = lang.map_or(source_by_shape as fn(&str) -> String, |lang| {
        spec(lang).imports.source_in
    });
    source_in(text.trim().trim_end_matches(';'))
}

/// Whether `line` opens an import statement of `lang`. It is judged by its
/// text alone, so a line inside a string or a comment may pass, and a
/// JavaScript `require` call or a Bash `source` after another command on the
/// line does not; [`extract_imports`] reads the syntax tree.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::import_rules::Binding;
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
    /// import. Elixir and Ruby name words.
    #[test]
    fn every_outlined_import_is_of_a_node_kind_of_its_grammar() {
        let named_by_word = [Lang::Elixir, Lang::Ruby];
        for &lang in Lang::ALL
            .iter()
            .filter(|lang| !named_by_word.contains(lang))
        {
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
    fn an_include_and_a_sourced_script_are_imports() {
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

    /// `extract_imports` finds a statement in the tree and `is_import_line`
    /// by its text: two rules for one fact.
    #[test]
    fn a_statement_the_tree_holds_is_an_import_line() {
        for (lang, statements) in [
            (
                Lang::Rust,
                &[
                    "use a::b;",
                    "pub use a::b;",
                    "pub(crate) use a::b;",
                    "pub(in crate::a) use a::b;",
                ][..],
            ),
            (Lang::TypeScript, JS_STATEMENTS),
            (Lang::TypeScript, TS_STATEMENTS),
            (Lang::Tsx, JS_STATEMENTS),
            (Lang::Tsx, TS_STATEMENTS),
            (Lang::JavaScript, JS_STATEMENTS),
            (
                Lang::Python,
                &["import a", "from a import b", "from . import b"],
            ),
            (Lang::Go, &["import \"a\"", "import x \"a\""]),
            (Lang::Java, &["import a.b;", "import static a.b.c;"]),
            (Lang::Scala, &["import a.b", "import a.{b, c}"]),
            (Lang::Kotlin, &["import a.b", "import a.b as c"]),
            (
                Lang::C,
                &["#include <a.h>", "#  include \"a.h\"", "#import \"a.h\""],
            ),
            (
                Lang::Cpp,
                &["#include <a>", "#\tinclude \"a.h\"", "#import \"a.h\""],
            ),
            (
                Lang::Php,
                &["use A\\B;", "use function A\\b;", "use A\\{B, C};"],
            ),
            (
                Lang::CSharp,
                &[
                    "using A.B;",
                    "using static A.B;",
                    "using X = A.B;",
                    "using X=A.B;",
                    "global using A;",
                ],
            ),
            (
                Lang::Swift,
                &[
                    "import A",
                    "import struct A.B",
                    "@testable import A",
                    "public import A",
                ],
            ),
            (Lang::Elixir, &["alias A", "import A", "use A", "require A"]),
            (
                Lang::Php,
                &[
                    "require __DIR__ . '/a.php';",
                    "require_once('a.php');",
                    "include \"a.php\";",
                    "include_once 'a.php';",
                ],
            ),
            (
                Lang::Ruby,
                &[
                    "require 'a'",
                    "require(\"a\")",
                    "require_relative 'a'",
                    "load 'a.rake'",
                    "autoload :A, 'a'",
                ],
            ),
            (Lang::Bash, &["source ./a", ". ./a", "source\t./a"]),
        ] {
            for statement in statements {
                let shown = format!("{lang:?} {statement}");
                let content = match lang {
                    Lang::Php => format!("<?php\n{statement}\n"),
                    _ => format!("{statement}\n"),
                };
                assert!(!sources(&content, lang).is_empty(), "no import: {shown}");
                assert!(is_import_line(&format!("  {statement}"), lang), "{shown}");
                assert!(!is_import_line(&format!("x {statement}"), lang), "{shown}");
            }
        }
    }

    const JS_STATEMENTS: &[&str] = &[
        "import a from \"a\";",
        "import{a} from \"a\";",
        "import * as a from \"a\";",
        "import*as a from \"a\";",
        "import \"a\";",
        "import'a';",
        "export { a } from \"a\";",
        "export * from \"a\";",
        "export*from\"a\";",
    ];

    const TS_STATEMENTS: &[&str] = &[
        "import type { A } from \"a\";",
        "import a = require(\"a\");",
        "export type { A } from \"a\";",
    ];

    #[test]
    fn a_statement_that_opens_like_an_import_is_no_import_line() {
        for (lang, line) in [
            (Lang::JavaScript, "import(\"a\").then(f);"),
            (Lang::JavaScript, "import.meta.url;"),
            (Lang::JavaScript, "export { a };"),
            (Lang::JavaScript, "export { fromEvent };"),
            (Lang::JavaScript, "export const a = \"from b\";"),
            (Lang::C, "#include_next <a.h>"),
            (Lang::C, "#includes"),
            (Lang::Php, "use ($a) {"),
            (Lang::Php, "required('a.php');"),
            (Lang::Php, "$a = include_path();"),
            (Lang::Ruby, "require a"),
            (Lang::Ruby, "required 'a'"),
            (Lang::Ruby, "loader 'a'"),
            (Lang::Ruby, "autoload :A, a"),
            (Lang::CSharp, "using (var a = b()) {"),
            (Lang::CSharp, "using var a = b();"),
            (Lang::CSharp, "using A a = b();"),
            (Lang::Rust, "pub fn used() {}"),
            (Lang::Swift, "public func imported() {}"),
        ] {
            assert!(!is_import_line(line, lang), "{lang:?} {line}");
            assert!(sources(line, lang).is_empty(), "{lang:?} {line}");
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
            (Lang::Php, &["./a.php", "../a.php"], &["A\\B", "a.php"]),
            (Lang::Ruby, &["./a", "../a"], &["a/b"]),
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

    /// The package of the last thing in a file.
    #[test]
    fn a_file_is_in_the_package_it_declares() {
        let php = "<?php\nnamespace A;\nclass X {}\nnamespace B\\C;\nclass Y {}\n";
        for (content, lang, package) in [
            ("package a\n", Lang::Go, &["a"][..]),
            ("package a.b;\nclass X {}\n", Lang::Java, &["a.b"]),
            ("@Beta package a.b;\n", Lang::Java, &["a.b"]),
            ("class X {}\n", Lang::Java, &[""]),
            ("package a.b\nfun x() = 1\n", Lang::Kotlin, &["a.b"]),
            ("fun x() = 1\n", Lang::Kotlin, &[""]),
            ("package a.b\nobject X\n", Lang::Scala, &["a.b"]),
            (
                "package a\npackage b\nobject X\n",
                Lang::Scala,
                &["a.b", "a"],
            ),
            (
                "namespace A.B;\nclass X {}\n",
                Lang::CSharp,
                &["A.B", "A", ""],
            ),
            (php, Lang::Php, &["B\\C"]),
            ("pub mod a {}\n", Lang::Rust, &[]),
        ] {
            let parsed = parse(content, lang);
            let last = parsed
                .root()
                .named_children(&mut parsed.root().walk())
                .last();
            let of = spec(lang).imports.package.as_ref();
            let around = of
                .map(|of| (of.around)(last.unwrap(), content))
                .unwrap_or_default();
            assert_eq!(around, package, "{lang:?} {content:?}");
        }
    }

    /// The form of a statement tells what it names, but for Elixir's `use`
    /// and `import`, which only the language tells from Rust's and Python's.
    #[test]
    fn a_statements_text_names_its_module() {
        for (lang, statement, module) in [
            (Some(Lang::Rust), "use std::fs;", "std::fs"),
            (Some(Lang::Rust), "use std::{fs, io};", "std"),
            (Some(Lang::Rust), "pub use a::{b, c};", "a"),
            (Some(Lang::Rust), "pub(crate) use a::b;", "a::b"),
            (
                Some(Lang::Php),
                "use App\\Models\\User;",
                "App\\Models\\User",
            ),
            (Some(Lang::Tsx), "import X from \"react\";", "react"),
            (Some(Lang::JavaScript), "import './side';", "./side"),
            (Some(Lang::JavaScript), "export { a } from './a';", "./a"),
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
            (Some(Lang::Php), "require __DIR__ . '/a.php';", "./a.php"),
            (
                Some(Lang::Php),
                "include_once(dirname(__DIR__) . '/a.php');",
                "../a.php",
            ),
            (Some(Lang::Php), "require \"$a/b.php\";", ""),
            (Some(Lang::Ruby), "require 'a/b' # why", "a/b"),
            (Some(Lang::Ruby), "require_relative(\"a\")", "./a"),
            (Some(Lang::Ruby), "autoload :A, 'a' if b", "a"),
            (Some(Lang::Ruby), "require \"#{a}/b\"", ""),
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

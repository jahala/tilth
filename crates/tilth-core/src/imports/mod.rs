//! Imports as data, one per module a statement names, and the files they
//! name. What an import looks like and which files it names is each
//! language's own answer, in its `ImportRules`; the walk here is the same
//! for all.

mod resolve;

pub(crate) use resolve::{Taken, reached_by_import, resolves_imports};
pub use resolve::{Unit, resolve_related_files, resolve_units};

use streaming_iterator::StreamingIterator;
use tree_sitter::Node;

use crate::lang::import_rules::{Import, ModDecl, Reference, Statements};
use crate::lang::outline_language;
use crate::lang::table::spec;
use crate::lang::treesitter::compiled_query;
use crate::lines::{LineRange, lines_of};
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
/// the call, and an `import("m")`, which a type can be read off too. A Rust `mod m;` is no statement; see
/// [`rust_mod_declarations`]. In C and C++ an `#include` or `#import` is an
/// import, in Bash a `source` or `.` command, in Ruby a `require`,
/// `require_relative`, `load` or `autoload` call, and in PHP a `use`, and an
/// `include` or `require` anywhere in the file. A statement that does not
/// spell its module out, such as a shell `source "$dir/lib.sh"` or a C
/// `#include CONFIG_H`, gives none. Languages without imports tilth reads
/// give none. Both sides of a merge conflict are read.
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
    let named = statements(parsed, |_, named| named);
    named.into_iter().flatten().collect()
}

/// What `of` makes of each statement or declaration of `parsed` that names
/// modules, and of those it names, in source order. The parse has one side of
/// a merge conflict, and the imports are those of both.
pub(crate) fn statements<T>(parsed: &Parsed, of: impl Fn(Node, Vec<Reference>) -> T) -> Vec<T> {
    let mut found = Vec::new();
    each_statement(parsed, |node, named| {
        found.push((node.start_byte(), of(node, named)));
    });
    if let Some((other, sides)) = parsed.unread_sides() {
        each_statement(&other, |node, named| {
            let lines = lines_of(node);
            let is_on =
                |side: &LineRange| side.first() <= lines.last() && lines.first() <= side.last();
            if sides.iter().any(is_on) {
                found.push((node.start_byte(), of(node, named)));
            }
        });
        found.sort_by_key(|(at, _)| *at);
    }
    found.into_iter().map(|(_, statement)| statement).collect()
}

/// Gives `each` the statements the tree of `parsed` holds.
fn each_statement(parsed: &Parsed, mut each: impl FnMut(Node, Vec<Reference>)) {
    let (text, lang) = (parsed.text(), parsed.lang());
    let Statements::Tree {
        query,
        max_depth,
        read,
        ..
    } = spec(lang).imports.statements
    else {
        return;
    };
    let grammar = outline_language(lang);
    let Some(query) = grammar.and_then(|grammar| compiled_query(&grammar, query)) else {
        return;
    };
    let mut cursor = tree_sitter::QueryCursor::new();
    cursor.set_max_start_depth(max_depth);
    let mut matches = cursor.matches(query, parsed.root(), text.as_bytes());
    while let Some(found) = matches.next() {
        for capture in found.captures() {
            let mut named = Vec::new();
            read(capture.node, text, &mut named);
            // A statement that does not spell its module out names none.
            named.retain(|reference| match reference {
                Reference::Import { import, .. } => !import.source.is_empty(),
                Reference::Mod(_) => true,
            });
            each(capture.node, named);
        }
    }
}

/// What the path of `lang` that starts at `node` names without an import:
/// Rust's `crate::a::b`. Nothing, unless `node` is a word of the language's
/// own, whose kind is the word.
pub(crate) fn written_out(node: Node, content: &str, lang: Lang) -> Vec<Reference> {
    let mut out = Vec::new();
    if content[node.byte_range()] != *node.kind() {
        return out;
    }
    if let Statements::Tree { read, .. } = spec(lang).imports.statements {
        read(node, content, &mut out);
    }
    out
}

/// The module an import statement of `lang` names, read from its text:
/// `std::fs` for `use std::fs;`, `react` for `import X from "react"`,
/// `collections` for `from collections import X`.
#[must_use]
pub fn extract_import_source(text: &str, lang: Lang) -> String {
    (spec(lang).imports.source_in)(text.trim().trim_end_matches(';'))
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

    /// A statement around a conflict has a reading for each side.
    #[test]
    fn both_sides_of_a_merge_conflict_import() {
        let text = "import { z } from \"./z\";\n<<<<<<< ours\nimport { a } from \"./a\";\n=======\nimport { b } from \"./b\";\n>>>>>>> theirs\nimport { c } from \"./c\";\nimport {\n<<<<<<< ours\n  d\n=======\n  e\n>>>>>>> theirs\n} from \"./f\";\n";
        assert_eq!(
            sources(text, Lang::TypeScript),
            ["./z", "./a", "./b", "./c", "./f", "./f"]
        );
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

    /// A file of `lang` that holds `statement` alone.
    fn file_of(statement: &str, lang: Lang) -> String {
        let open = if lang == Lang::Php { "<?php\n" } else { "" };
        format!("{open}{statement}\n")
    }

    #[test]
    fn every_form_of_an_import_statement_is_read() {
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
                let read = sources(&file_of(statement, lang), lang);
                assert!(!read.is_empty(), "{lang:?} {statement}");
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
        "import(\"a\").then(f);",
    ];

    const TS_STATEMENTS: &[&str] = &[
        "import type { A } from \"a\";",
        "import a = require(\"a\");",
        "export type { A } from \"a\";",
    ];

    #[test]
    fn a_statement_that_opens_like_an_import_is_none() {
        for (lang, line) in [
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
            let read = sources(&file_of(line, lang), lang);
            assert!(read.is_empty(), "{lang:?} {line}: {read:?}");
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
            (Lang::Rust, "use std::fs;", "std::fs"),
            (Lang::Rust, "use std::{fs, io};", "std"),
            (Lang::Rust, "pub use a::{b, c};", "a"),
            (Lang::Rust, "pub(crate) use a::b;", "a::b"),
            (Lang::Php, "use App\\Models\\User;", "App\\Models\\User"),
            (Lang::Tsx, "import X from \"react\";", "react"),
            (Lang::JavaScript, "import './side';", "./side"),
            (Lang::JavaScript, "export { a } from './a';", "./a"),
            (Lang::Java, "import java.util.List;", "java.util.List"),
            (Lang::Python, "from a.b import c, d", "a.b"),
            (Lang::C, "#include <stdio.h>", "<stdio.h>"),
            (Lang::C, "#include<stdio.h>", "<stdio.h>"),
            (Lang::Cpp, "#include \"a.hpp\"", "\"a.hpp\""),
            (Lang::CSharp, "using System.Text;", "System.Text"),
            (Lang::Elixir, "use Plug.Builder, init: 1", "Plug.Builder"),
            (Lang::Php, "require __DIR__ . '/a.php';", "./a.php"),
            (
                Lang::Php,
                "include_once(dirname(__DIR__) . '/a.php');",
                "../a.php",
            ),
            (Lang::Php, "require \"$a/b.php\";", ""),
            (Lang::Ruby, "require 'a/b' # why", "a/b"),
            (Lang::Ruby, "require_relative(\"a\")", "./a"),
            (Lang::Ruby, "autoload :A, 'a' if b", "a"),
            (Lang::Ruby, "require \"#{a}/b\"", ""),
            (Lang::Elixir, "import A.B", "A.B"),
            (Lang::Elixir, "require Logger", "Logger"),
        ] {
            assert_eq!(
                extract_import_source(statement, lang),
                module,
                "{lang:?} {statement}"
            );
        }
    }
}

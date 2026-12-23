//! Shared code never asks which language it reads.
//!
//! What is true of one language is in that language's file under `lang/`, and
//! shared code reads it from the table `lang::spec::spec` hands out. The test
//! fails on a language named anywhere else in the production code of the two
//! crates, but for the items in `NAMED`, and on an item there that names none.

use std::path::Path;

use tilth_core::Lang;

use crate::source::{files, production, File, Token};

/// The root file of each crate: the program's library and binary, and
/// `tilth-core`.
const CRATES: &[&str] = &["src/lib.rs", "src/main.rs", "crates/tilth-core/src/lib.rs"];

const LANG: &str = "crates/tilth-core/src/lang";
const SPEC: &str = "crates/tilth-core/src/lang/spec.rs";
const OUTLINE: &str = "crates/tilth-core/src/lang/outline.rs";
const SCOPE: &str = "crates/tilth-core/src/search/scope.rs";
const SYMBOL: &str = "src/search/symbol.rs";

/// The items that may name a language, by file and name, and the rule each
/// holds.
const NAMED: &[(&str, &str, &str)] = &[
    ("crates/tilth-core/src/types.rs", "ALL", "the languages"),
    (
        SPEC,
        "spec",
        "the one dispatch from a language to its table",
    ),
    // Which nodes define something, and under what name, is the next step of
    // #544: one table of definitions per language.
    (
        OUTLINE,
        "walk_top_level",
        "a Go declaration and a JavaScript export clause hold several entries",
    ),
    (
        OUTLINE,
        "node_to_entry",
        "Elixir's calls and attributes and Bash's assignments are entries",
    ),
    (
        OUTLINE,
        "go_declaration_entries",
        "the methods of a Go interface are its members",
    ),
    (
        SCOPE,
        "definition_name",
        "JavaScript's function values and Elixir's calls define names",
    ),
    (
        SCOPE,
        "definition_owner",
        "an Elixir module owns what it holds",
    ),
    (
        SCOPE,
        "kind_label",
        "an Elixir call is labelled by its keyword",
    ),
    (
        SYMBOL,
        "walk_for_definitions",
        "an Elixir call is a definition by its keyword",
    ),
    (
        SYMBOL,
        "adds_nesting",
        "an Elixir module nests as a namespace does",
    ),
    (
        "src/diff/matching.rs",
        "build_diff_symbols",
        "a Rust impl is named by its trait too",
    ),
];

/// Each language `code` names, as `Lang::Go` or, in the type's own code,
/// `Self::Go`, and each `use` of the names themselves (`Lang::{Go, Rust}`,
/// `Lang::*`).
fn named<'c, 'a>(code: &'c [Token<'a>]) -> Vec<&'c Token<'a>> {
    let languages: Vec<String> = Lang::ALL.iter().map(|lang| format!("{lang:?}")).collect();
    let names_one = |words: &&[Token]| {
        let is_language = languages.iter().any(|language| language == words[2].text);
        let is_all = matches!(words[2].text, "{" | "*");
        words[1].text == "::"
            && match words[0].text {
                "Lang" => is_language || is_all,
                "Self" => is_language,
                _ => false,
            }
    };
    code.windows(3)
        .filter(names_one)
        .map(|words| &words[2])
        .collect()
}

/// The modules of `lang` that belong to one language: each `go` whose
/// `go::SPEC` the dispatch in `spec` hands out.
fn language_modules(files: &[File]) -> Vec<String> {
    let mut modules = Vec::new();
    for file in files.iter().filter(|file| file.path == Path::new(SPEC)) {
        for words in file.code().windows(3) {
            if words[2].item == "spec" && words[2].text == "SPEC" {
                modules.push(words[0].text.to_owned());
            }
        }
    }
    modules
}

#[test]
fn only_a_languages_own_file_names_it() {
    let files: Vec<File> = CRATES.iter().flat_map(|root| files(root)).collect();
    let modules = language_modules(&files);
    // `lang/c.rs`, and all of `lang/go/`.
    let belongs_to_one = |file: &File| {
        let module = |name: &String| Path::new(LANG).join(name);
        modules.iter().map(module).any(|module| {
            file.path.starts_with(&module) || file.path == module.with_extension("rs")
        })
    };

    let mut faults = Vec::new();
    let mut needed = vec![false; NAMED.len()];
    for file in files.iter().filter(|file| !belongs_to_one(file)) {
        for token in named(&file.code()) {
            let exception = NAMED
                .iter()
                .position(|(path, item, _)| file.path == Path::new(path) && token.item == *item);
            if let Some(exception) = exception {
                needed[exception] = true;
            } else {
                let (path, line) = (file.path.display(), token.line);
                faults.push(format!(
                    "{path}:{line}: `{}` names {}",
                    token.item, token.text
                ));
            }
        }
    }
    for ((path, item, holds), _) in NAMED.iter().zip(needed).filter(|(_, needed)| !needed) {
        faults.push(format!(
            "{path}: `{item}` names no language, so take it off the list ({holds})"
        ));
    }
    assert!(
        faults.is_empty(),
        "what is true of one language belongs in its file under {LANG}:\n{}",
        faults.join("\n")
    );
}

#[test]
fn every_name_of_a_language_is_seen() {
    let source = "\
        use crate::types::Lang::{self, Go};\n\
        use Lang::*;\n\
        const ONE: Lang = Lang::C;\n\
        fn f(lang: Lang) -> bool { matches!(lang, crate::types::Lang::Rust | Lang::Tsx) }\n\
        impl Lang { fn g(self) -> bool { self == Self::Php } }\n\
        fn none() { Lang::ALL; Kind::Go; Self::new(); }\n\
        // Lang::Go\n\
        #[cfg(test)]\n\
        fn tests() { Lang::Go; }\n";
    let code = production(source, 0);
    let names: Vec<(&str, &str)> = named(&code)
        .iter()
        .map(|token| (token.item, token.text))
        .collect();
    assert_eq!(
        names,
        [
            ("", "{"),
            ("", "*"),
            ("ONE", "C"),
            ("f", "Rust"),
            ("f", "Tsx"),
            ("g", "Php"),
        ]
    );
}

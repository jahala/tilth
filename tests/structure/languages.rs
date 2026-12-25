//! Shared code never asks which language it reads.
//!
//! What is true of one language is in that language's file under `lang/`, and
//! shared code reads it from the table `lang::table::spec` hands out. The test
//! fails on a language, or an ending or a file name of one, named anywhere else
//! in the production code of the two crates, but for the items in `NAMED`, and
//! on an item there that names none.

use std::path::Path;

use tilth_core::Lang;
use tilth_core::program::table::spec;

use crate::source::{File, Token, files, production};

/// The root file of each crate: the program's library and binary, and
/// `tilth-core`.
const CRATES: &[&str] = &["src/lib.rs", "src/main.rs", "crates/tilth-core/src/lib.rs"];

const LANG: &str = "crates/tilth-core/src/lang";
const TABLE: &str = "crates/tilth-core/src/lang/table.rs";

/// The items that may name a language or a file of one, by file and name, and
/// the rule each holds.
const NAMED: &[(&str, &str, &str)] = &[
    ("crates/tilth-core/src/types.rs", "ALL", "the languages"),
    (
        TABLE,
        "spec",
        "the one dispatch from a language to its table",
    ),
    (
        "src/diff/matching.rs",
        "build_diff_symbols",
        "a Rust impl is named by its trait too",
    ),
    (
        "src/search/rank.rs",
        "incidental_text_penalty",
        "the files in which a line that opens with `#` is a comment",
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

/// Each string in `code` that is the ending or the name a language gives its
/// files, as `"mjs"`, `".mjs"` or `"Makefile"`. An ending of one letter is a
/// word as often as not, and a list of endings holds longer ones too.
fn spelled<'c, 'a>(code: &'c [Token<'a>]) -> Vec<&'c Token<'a>> {
    let is_a_languages = |string: &str| {
        let ending = string.strip_prefix('.').unwrap_or(string);
        Lang::ALL.iter().map(|&lang| spec(lang)).any(|spec| {
            spec.filenames.contains(&string)
                || (ending.len() > 1 && spec.extensions.contains(&ending))
        })
    };
    let string = |text: &'a str| text.split_once('"')?.1.rsplit_once('"').map(|(s, _)| s);
    code.iter()
        .filter(|token| string(token.text).is_some_and(is_a_languages))
        .collect()
}

/// The modules of `lang` that belong to one language: each `go` whose
/// `go::SPEC` the dispatch in `spec` hands out.
fn language_modules(files: &[File]) -> Vec<String> {
    let mut modules = Vec::new();
    for file in files.iter().filter(|file| file.path == Path::new(TABLE)) {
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
        let code = file.code();
        for token in named(&code).into_iter().chain(spelled(&code)) {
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

#[test]
fn every_ending_and_file_name_of_a_language_is_seen() {
    let source = "\
        const CODE: &[&str] = &[\"rs\", \".mts\", r\"kts\", \"md\"];\n\
        fn f(ext: &str) -> bool { matches!(ext, \"cc\" | \"h\" | \"yml\") }\n\
        fn g(name: &[u8]) -> bool { name == b\"Gemfile\" || name.ends_with(b\".go\") }\n\
        fn none() { \"src/lib.rs\"; \"*.rs\"; 'c'; }\n\
        // \"rs\"\n\
        #[cfg(test)]\n\
        fn tests() { \"rs\"; }\n";
    let code = production(source, 0);
    let names: Vec<(&str, &str)> = spelled(&code)
        .iter()
        .map(|token| (token.item, token.text))
        .collect();
    assert_eq!(
        names,
        [
            ("CODE", "\"rs\""),
            ("CODE", "\".mts\""),
            ("CODE", "r\"kts\""),
            ("f", "\"cc\""),
            ("g", "b\"Gemfile\""),
            ("g", "b\".go\""),
        ]
    );
}

//! What `ARCHITECTURE.md` and `CLAUDE.md` name is there.
//!
//! A document goes wrong in silence: a file moves or a type gets another name,
//! and the sentence about it stays.

use std::collections::HashSet;
use std::path::Path;

use crate::source::{File, files};

const DOCUMENTS: [(&str, &str); 2] = [
    ("ARCHITECTURE.md", include_str!("../../ARCHITECTURE.md")),
    ("CLAUDE.md", include_str!("../../CLAUDE.md")),
];

/// The folders a path in a document can start from.
const STARTS: [&str; 9] = [
    "",
    ".github/workflows",
    "scripts/check",
    "scripts/fixtures",
    "src",
    "src/mcp",
    "crates/tilth-core",
    "crates/tilth-core/src",
    "crates/tilth-core/src/search",
];

/// The text between backticks in `document`, outside its code blocks.
fn code_spans(document: &str) -> Vec<&str> {
    let prose = document.split("```").step_by(2);
    prose
        .flat_map(|text| text.split('`').skip(1).step_by(2))
        .collect()
}

/// Whether `span` is the path of a file or a folder of the repository, and not
/// a pattern (`lang/<name>.rs`) or a path of another's.
fn is_path(span: &str) -> bool {
    const ENDINGS: [&str; 7] = [".rs", ".md", ".py", ".sh", ".toml", ".yml", ".json"];
    let is_plain = |c: char| c.is_alphanumeric() || "/._-".contains(c);
    span.chars().all(is_plain)
        && !span.starts_with('.')
        && (span.ends_with('/') || ENDINGS.iter().any(|ending| span.ends_with(ending)))
}

/// The last name of `span` when it is written as Rust writes one: `CamelCase`,
/// `SOME_CONST`, `some_function` or `a::path`.
fn rust_name(span: &str) -> Option<&str> {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let names: Vec<&str> = span.split("::").collect();
    let is_camel = span.starts_with(|c: char| c.is_ascii_uppercase())
        && span.contains(|c: char| c.is_ascii_lowercase());
    let is_one = names.len() > 1 || span.contains('_') || is_camel;
    let are_words = names
        .iter()
        .all(|name| !name.is_empty() && name.chars().all(is_word));
    (is_one && are_words).then(|| names[names.len() - 1])
}

fn modules() -> Vec<File> {
    ["src/main.rs", "src/lib.rs", "crates/tilth-core/src/lib.rs"]
        .into_iter()
        .flat_map(files)
        .collect()
}

/// Fails with each span of the documents that `is_there` says is not, of those
/// that `what` takes.
fn assert_all_there<'a, T>(
    what: impl Fn(&'a str) -> Option<T>,
    is_there: impl Fn(T) -> bool,
    least: usize,
) {
    let spans = DOCUMENTS.iter().flat_map(|(name, document)| {
        let spans = code_spans(document).into_iter();
        spans.map(move |span| (name, span))
    });
    let (mut checked, mut missing) = (0, Vec::new());
    for (name, span) in spans {
        let Some(named) = what(span) else { continue };
        checked += 1;
        if !is_there(named) {
            missing.push(format!("{name}: `{span}`"));
        }
    }
    assert!(missing.is_empty(), "named, but not there: {missing:#?}");
    assert!(checked >= least, "the documents are not read: {checked}");
}

#[test]
fn every_path_a_document_names_is_there() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"));
    let modules = modules();
    let is_there = |path: &str| {
        let mut starts = STARTS.iter().map(|start| repository.join(start));
        starts.any(|start| start.join(path).exists())
            || modules.iter().any(|module| module.path.ends_with(path))
    };
    assert_all_there(|span| is_path(span).then_some(span), is_there, 30);
}

#[test]
fn every_item_a_document_names_is_in_the_code() {
    let modules = modules();
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    // The manifest names the lints.
    let manifest = include_str!("../../Cargo.toml");
    let words: HashSet<&str> = modules
        .iter()
        .map(|module| module.source.as_str())
        .chain([manifest])
        .flat_map(|source| source.split(|c| !is_word(c)))
        .collect();
    assert_all_there(rust_name, |item| words.contains(item), 20);
}

#[test]
fn a_span_is_told_by_how_it_is_written() {
    assert_eq!(code_spans("a `b` c\n```\n`d`\n```\n`e`"), ["b", "e"]);
    assert!(is_path("src/git.rs") && is_path("tests/calls/") && is_path("place.rs"));
    assert!(!is_path("lang/<name>.rs") && !is_path(".gitignore") && !is_path("a..b"));
    assert_eq!(rust_name("search::answer"), Some("answer"));
    assert_eq!(rust_name("LangSpec"), Some("LangSpec"));
    assert_eq!(rust_name("DEFAULT_BUDGET"), Some("DEFAULT_BUDGET"));
    for other in ["answer", "JSON", "till.open()", "imports it", "42:a3f"] {
        assert_eq!(rust_name(other), None, "{other}");
    }
}

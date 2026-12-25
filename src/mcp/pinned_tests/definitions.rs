//! What defines a name, pinned per language: beside each line of a source in
//! `tests/definitions/`, the names symbol search finds defined there, each
//! with its ranking weight, the definition the line is in, as a caller's
//! label names it, and the outline's entries that begin on it. Where the
//! three readers differ, the line shows it.
//!
//! A comment line in a source names a node kind (in Elixir, the word a call
//! or an attribute starts with) that the lines below it hold. A line's scope
//! is read at its first column, so only Python's lines are indented.

use std::num::NonZeroUsize;
use std::path::Path;

use tilth_core::program::cache::OutlineCache;
use tilth_core::program::lang::outline_language;
use tilth_core::program::scope::enclosing_definition_at;
use tilth_core::program::table::spec;
use tilth_core::{Lang, OutlineEntry, Parsed, Walk, WalkConfig, outline_entries};

use super::{assert_pinned, write_files};
use crate::search::symbol;
use crate::types::HitKind;

/// Each language with a grammar, its source, and the extension it is read
/// under.
const SOURCES: [(Lang, &str, &str); 17] = [
    (Lang::Rust, "rust.rs", "rs"),
    (Lang::TypeScript, "typescript.ts", "ts"),
    (Lang::Tsx, "typescript.ts", "tsx"),
    (Lang::JavaScript, "javascript.js", "js"),
    (Lang::Python, "python.py", "py"),
    (Lang::Go, "go.go", "go"),
    (Lang::Java, "java.java", "java"),
    (Lang::Scala, "scala.scala", "scala"),
    (Lang::C, "c.c", "c"),
    (Lang::Cpp, "cpp.cpp", "cpp"),
    (Lang::Ruby, "ruby.rb", "rb"),
    (Lang::Php, "php.php", "php"),
    (Lang::Swift, "swift.swift", "swift"),
    (Lang::Kotlin, "kotlin.kt", "kt"),
    (Lang::CSharp, "csharp.cs", "cs"),
    (Lang::Elixir, "elixir.ex", "ex"),
    (Lang::Bash, "bash.sh", "sh"),
];

pub(super) fn names() -> impl Iterator<Item = String> {
    SOURCES.into_iter().map(|(lang, ..)| name(lang))
}

fn name(lang: Lang) -> String {
    format!("definitions_{lang:?}").to_lowercase()
}

fn source(file: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/definitions")
        .join(file);
    tilth_core::program::source::read_source(&path)
        .unwrap()
        .unwrap()
}

/// The node kind a comment line of a source names.
fn heading(line: &str) -> Option<&str> {
    line.strip_prefix("// ").or_else(|| line.strip_prefix("# "))
}

/// The kind and first row of every named node of `text`; a call is of the
/// kind of the word it starts with, too, and so is an attribute (`@type`).
fn kinds(lang: Lang, text: &str) -> Vec<(String, usize)> {
    let tree = tilth_core::program::parser::tree(&outline_language(lang).unwrap(), text).unwrap();
    assert!(!tree.root_node().has_error(), "{lang:?} does not parse");
    let mut kinds = Vec::new();
    let mut nodes = vec![tree.root_node()];
    while let Some(node) = nodes.pop() {
        let row = node.start_position().row;
        if node.is_named() {
            kinds.push((node.kind().to_owned(), row));
        }
        if let Some(target) = node.child_by_field_name("target") {
            kinds.push((text[target.byte_range()].to_owned(), row));
            if let Some(attribute) = node.parent().filter(|p| p.kind() == "unary_operator") {
                let word = attribute.start_byte()..target.end_byte();
                kinds.push((text[word].to_owned(), attribute.start_position().row));
            }
        }
        nodes.extend(node.children(&mut node.walk()));
    }
    kinds
}

/// Each name symbol search finds defined in `text`, the one file of `dir`:
/// its line, the name and its weight.
fn searched(dir: &Path, text: &str) -> Vec<(u32, String, u16)> {
    let mut words: Vec<&str> = text
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|word| !word.is_empty())
        .collect();
    words.sort_unstable();
    words.dedup();
    let config = WalkConfig {
        threads: Some(NonZeroUsize::MIN),
        ..WalkConfig::default()
    };
    let mut found = Vec::new();
    for word in words {
        let walk = Walk::new(dir, config);
        for hit in symbol::search(word, walk, None, true).unwrap().matches {
            if let HitKind::Definition { name, weight, .. } = hit.kind {
                found.push((hit.line, name, weight));
            }
        }
    }
    found
}

/// Each of `entries` and their members: its line, its kind and its name.
fn outlined(entries: &[OutlineEntry], out: &mut Vec<(u32, String)>) {
    for entry in entries {
        let bodiless = if entry.bodiless { ", bodiless" } else { "" };
        let shown = format!("{:?} {}{bodiless}", entry.kind, entry.name);
        out.push((entry.start_line, shown));
        outlined(&entry.children, out);
    }
}

/// Each line of a source with what the three readers answer beside it.
fn answer(lang: Lang, file: &str, extension: &str) -> String {
    let text = source(file);
    let kinds = kinds(lang, &text);
    let dir = tempfile::tempdir().unwrap();
    let file = format!("a.{extension}");
    write_files(dir.path(), &[(&file, text.as_bytes())]);
    let found = searched(dir.path(), &text);
    let cache = OutlineCache::new();
    let mut entries = Vec::new();
    outlined(
        &outline_entries(&Parsed::new(text.clone(), lang).unwrap()),
        &mut entries,
    );

    let row = |line: &str, search: &str, scope: &str, outline: &str| {
        format!("{line:<44}{search:<28}{scope:<32}{outline}")
            .trim_end()
            .to_owned()
            + "\n"
    };
    let mut out = row("", "search", "scope", "outline");
    let lines: Vec<&str> = text.lines().collect();
    for (at, line) in lines.iter().enumerate() {
        if let Some(kind) = heading(line) {
            let part = 1 + lines[at + 1..]
                .iter()
                .take_while(|l| heading(l).is_none())
                .count();
            assert!(
                kinds
                    .iter()
                    .any(|(k, row)| k == kind && (at..at + part).contains(row)),
                "{lang:?}: no {kind} below line {}",
                at + 1
            );
        }
        if line.is_empty() || heading(line).is_some() {
            out += &row(line, "", "", "");
            continue;
        }
        let number = at as u32 + 1;
        let listed = |answers: Vec<String>| {
            if answers.is_empty() {
                "-".to_owned()
            } else {
                answers.join(", ")
            }
        };
        let search = found
            .iter()
            .filter(|(line, ..)| *line == number)
            .map(|(_, name, weight)| format!("{name} {weight}"))
            .collect();
        let scope = enclosing_definition_at(&dir.path().join(&file), number, &cache)
            .map_or_else(|| "-".to_owned(), |s| format!("{} {}", s.kind, s.path));
        let outline = entries
            .iter()
            .filter(|(line, _)| *line == number)
            .map(|(_, entry)| entry.clone())
            .collect();
        out += &row(line, &listed(search), &scope, &listed(outline));
    }
    out
}

#[test]
fn definition_answers_match_their_files() {
    assert_pinned(
        SOURCES.map(|(lang, file, extension)| (name(lang), answer(lang, file, extension))),
    );
}

/// A row added to a language's table is pinned with it.
#[test]
fn every_row_has_a_heading_in_its_source() {
    let mut unpinned = Vec::new();
    for &lang in Lang::ALL {
        let sources = SOURCES.iter().filter(|(of, ..)| *of == lang);
        let text: String = sources.map(|(_, file, _)| source(file)).collect();
        let headings: Vec<&str> = text.lines().filter_map(heading).collect();
        for row in spec(lang).defines.rows {
            if !headings.contains(&row.kind) {
                unpinned.push((lang, row.kind));
            }
        }
    }
    assert_eq!(unpinned, []);
}

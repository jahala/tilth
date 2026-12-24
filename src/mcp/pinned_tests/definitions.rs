//! What defines a name, pinned per language: beside each line of a source in
//! `tests/definitions/`, the names symbol search finds defined there, each
//! with its ranking weight, and the definition the line is in, as a caller's
//! label names it. Where the two readers differ, the line shows it.
//!
//! A comment line in a source names a node kind (in Elixir, the word a call
//! starts with) that the lines below it hold. A line's scope is read at its
//! first column, so only Python's lines are indented.

use std::num::NonZeroUsize;
use std::path::Path;

use tilth_core::cache::OutlineCache;
use tilth_core::lang::outline::outline_language;
use tilth_core::lang::spec::spec;
use tilth_core::search::scope::enclosing_definition_at;
use tilth_core::search::walk::{Walk, WalkConfig};
use tilth_core::Lang;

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
    tilth_core::source::read_source(&path).unwrap().unwrap()
}

/// The node kind a comment line of a source names.
fn heading(line: &str) -> Option<&str> {
    line.strip_prefix("// ").or_else(|| line.strip_prefix("# "))
}

/// The kind and first row of every named node of `text`; a call is of the
/// kind of the word it starts with, too.
fn kinds(lang: Lang, text: &str) -> Vec<(String, usize)> {
    let tree = tilth_core::parsed::tree(&outline_language(lang).unwrap(), text).unwrap();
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

/// Each line of a source with what the two readers answer beside it.
fn answer(lang: Lang, file: &str, extension: &str) -> String {
    let text = source(file);
    let kinds = kinds(lang, &text);
    let dir = tempfile::tempdir().unwrap();
    let file = format!("a.{extension}");
    write_files(dir.path(), &[(&file, text.as_bytes())]);
    let found = searched(dir.path(), &text);
    let cache = OutlineCache::new();

    let row = |line: &str, search: &str, scope: &str| {
        format!("{line:<44}{search:<28}{scope}")
            .trim_end()
            .to_owned()
            + "\n"
    };
    let mut out = row("", "search", "scope");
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
            out += &row(line, "", "");
            continue;
        }
        let number = at as u32 + 1;
        let search: Vec<String> = found
            .iter()
            .filter(|(line, ..)| *line == number)
            .map(|(_, name, weight)| format!("{name} {weight}"))
            .collect();
        let scope = enclosing_definition_at(&dir.path().join(&file), number, &cache)
            .map_or_else(|| "-".to_owned(), |s| format!("{} {}", s.kind, s.path));
        let search = if search.is_empty() {
            "-".to_owned()
        } else {
            search.join(", ")
        };
        out += &row(line, &search, &scope);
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

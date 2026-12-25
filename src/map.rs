use std::collections::{BTreeMap, HashSet};
use std::fmt::Write;
use std::path::{Path, PathBuf};

use crate::format::{fmt_tokens, noun};
use crate::types::estimate_tokens;
use tilth_core::program::cache::OutlineCache;
use tilth_core::program::shown;
use tilth_core::program::walk::base_walk_builder;
use tilth_core::{
    FileType, Outline, OutlineKind, WalkConfig, detect_file_type, detect_file_type_with_content,
};

/// Generate a structural codebase map.
/// Code files show the names their outline lists (`names`).
/// Other files show name + token estimate.
#[must_use]
pub fn generate(
    scope: &Path,
    depth: usize,
    budget: Option<u64>,
    cache: &OutlineCache,
    walk: WalkConfig,
) -> String {
    let mut tree: BTreeMap<PathBuf, Vec<FileEntry>> = BTreeMap::new();

    let walker = base_walk_builder(scope, walk)
        .max_depth(Some(depth + 1))
        .build();

    for entry in walker.flatten() {
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }

        let path = entry.path();
        let rel = path.strip_prefix(scope).unwrap_or(path);

        // Skip if deeper than requested
        let file_depth = rel.components().count().saturating_sub(1);
        if file_depth > depth {
            continue;
        }

        let parent = rel.parent().map_or_else(PathBuf::new, Path::to_path_buf);
        let name = rel
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();

        let tokens = estimate_tokens(std::fs::metadata(path).map_or(0, |m| m.len()));
        let symbols = match detect_file_type(path) {
            FileType::Code(_) => {
                // Best-effort: an unreadable file lists no names rather than
                // aborting the map.
                let content = tilth_core::program::source::read_source(path)
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                match detect_file_type_with_content(path, &content) {
                    FileType::Code(lang) => cache
                        .outline(path, &content, lang)
                        .map_or_else(Vec::new, |outline| names(&outline)),
                    _ => Vec::new(),
                }
            }
            _ => Vec::new(),
        };

        tree.entry(parent.clone()).or_default().push(FileEntry {
            name,
            symbols,
            tokens,
        });

        // Ensure all ancestor directories exist in the tree so format_tree can find them.
        let mut ancestor = parent.parent();
        while let Some(a) = ancestor {
            tree.entry(a.to_path_buf()).or_default();
            if a == Path::new("") {
                break;
            }
            ancestor = a.parent();
        }
    }

    let mut out = format!("# Map: {} (depth {})\n", shown::path(scope), depth);
    let totals = compute_dir_totals(&tree);
    format_tree(&tree, &totals, Path::new(""), 0, &mut out);

    match budget {
        Some(b) => crate::budget::apply(&out, b),
        None => out,
    }
}

/// Sum tokens for every directory in the tree, including the implicit root
/// (`Path::new("")`). Each directory's total is the sum of its own files
/// plus the totals of all descendants. Computed by walking each directory's
/// direct files and folding their byte total into every ancestor.
fn compute_dir_totals(tree: &BTreeMap<PathBuf, Vec<FileEntry>>) -> BTreeMap<PathBuf, u64> {
    let mut totals: BTreeMap<PathBuf, u64> = BTreeMap::new();
    for (dir, files) in tree {
        let sum: u64 = files.iter().map(|f| f.tokens).sum();
        if sum == 0 {
            // Still need to seed the entry so format_tree can render the dir.
            totals.entry(dir.clone()).or_insert(0);
            continue;
        }
        let mut cur: Option<&Path> = Some(dir.as_path());
        while let Some(p) = cur {
            *totals.entry(p.to_path_buf()).or_insert(0) += sum;
            if p == Path::new("") {
                break;
            }
            cur = p.parent();
        }
    }
    totals
}

struct FileEntry {
    name: String,
    /// The names a code file's line lists; none for any other file.
    symbols: Vec<String>,
    tokens: u64,
}

/// The names a map lists for a code file: every entry of its outline,
/// members after their holder, as the outline names it. Imports are left
/// out, written as one or bound to a name (`const fs = require("fs")`), and
/// so is an export of no declaration or clause, which holds its statement
/// where a name would be (`export default router;`).
fn names(outline: &Outline) -> Vec<String> {
    let imported: HashSet<u32> = outline.imports.iter().map(|i| i.start_line).collect();
    let mut names = Vec::new();
    let mut pending: Vec<_> = outline.entries.iter().rev().collect();
    while let Some(entry) = pending.pop() {
        let named = match entry.kind {
            OutlineKind::Import => false,
            OutlineKind::Export if entry.signature.is_none() => false,
            _ => !imported.contains(&entry.start_line),
        };
        if named {
            names.push(entry.name.clone());
        }
        pending.extend(entry.children.iter().rev());
    }
    names
}

fn format_tree(
    tree: &BTreeMap<PathBuf, Vec<FileEntry>>,
    totals: &BTreeMap<PathBuf, u64>,
    dir: &Path,
    indent: usize,
    out: &mut String,
) {
    // Collect subdirectories that have entries
    let mut subdirs: Vec<&PathBuf> = tree
        .keys()
        .filter(|k| k.parent() == Some(dir) && *k != dir)
        .collect();
    subdirs.sort();

    let prefix = "  ".repeat(indent);

    // Show files in this directory
    if let Some(files) = tree.get(dir) {
        for f in files {
            if f.symbols.is_empty() {
                let tokens = noun(f.tokens, "token", "tokens");
                let _ = writeln!(
                    out,
                    "{prefix}{} (~{} {tokens})",
                    shown::path(&f.name),
                    f.tokens
                );
            } else {
                let syms = f.symbols.join(", ");
                let truncated = if syms.len() > 80 {
                    format!("{}...", tilth_core::program::types::truncate_str(&syms, 77))
                } else {
                    syms
                };
                let _ = writeln!(out, "{prefix}{}: {truncated}", shown::path(&f.name));
            }
        }
    }

    // Recurse into subdirectories — annotate with cumulative token rollup so
    // agents can triage which subtrees are worth descending into.
    for subdir in subdirs {
        let dir_name = subdir.file_name().and_then(|n| n.to_str()).unwrap_or("?");
        let total = totals.get(subdir).copied().unwrap_or(0);
        let tokens = noun(total, "token", "tokens");
        let _ = writeln!(
            out,
            "{prefix}{}/ (~{} {tokens})",
            shown::path(dir_name),
            fmt_tokens(total)
        );
        format_tree(tree, totals, subdir, indent + 1, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, tokens: u64) -> FileEntry {
        FileEntry {
            name: name.to_string(),
            symbols: Vec::new(),
            tokens,
        }
    }

    /// The map's line for `file`, alone in a directory, holding `source`.
    fn line_of(file: &str, source: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(file), source).unwrap();
        let map = generate(
            dir.path(),
            0,
            None,
            &OutlineCache::new(),
            WalkConfig::default(),
        );
        map.lines().nth(1).unwrap().to_owned()
    }

    /// One small file per language with a grammar, and the name of each
    /// definition at its top level.
    const DEFINITIONS: [(&str, &str, &[&str]); 17] = [
        (
            "lib.rs",
            "struct S;\nenum E { A }\ntrait T {}\ntype A = u8;\nconst C: u8 = 0;\nstatic V: u8 = 0;\nfn f() {}\nmod m {}\n",
            &["S", "E", "T", "A", "C", "V", "f", "m"],
        ),
        (
            "app.ts",
            "interface I {}\ntype A = number;\nenum E { X }\nclass C {}\nfunction f() {}\nexport const h = 1;\nlet n = 0;\n",
            &["I", "A", "E", "C", "f", "h", "n"],
        ),
        (
            "view.tsx",
            "export function App() { return <div />; }\nconst Card = () => <p />;\n",
            &["App", "Card"],
        ),
        (
            "app.js",
            "class C {}\nfunction f() {}\nconst g = () => 1;\nexport { f as run };\n",
            &["C", "f", "g", "run"],
        ),
        (
            "app.py",
            "class C:\n    pass\n\ndef f():\n    pass\n",
            &["C", "f"],
        ),
        (
            "main.go",
            tilth_core::program::fixtures::GO_DECLARATIONS_FIXTURE,
            &[
                "StatusActive",
                "StatusInactive",
                "Version",
                "GlobalCounter",
                "Server",
                "NewServer",
            ],
        ),
        (
            "App.java",
            "class C {}\ninterface I {}\nenum E { A }\n",
            &["C", "I", "E"],
        ),
        (
            "App.scala",
            "trait T\nclass C\nobject O\nenum E {\n  case A\n}\ntype A = Int\n",
            &["T", "C", "O", "E", "A"],
        ),
        (
            "shapes.c",
            tilth_core::program::fixtures::C_DEFINITIONS_FIXTURE,
            &[
                "point",
                "number",
                "color",
                "point_t",
                "compare_fn",
                "add",
                "make",
                "label",
                "pick",
                "origin",
                "main",
            ],
        ),
        (
            "shapes.cpp",
            tilth_core::program::fixtures::CPP_DEFINITIONS_FIXTURE,
            &[
                "ref", "Shape", "sides", "geo", "biggest", "c_entry", "Size", "Mode",
            ],
        ),
        (
            "app.rb",
            "module M\nend\n\nclass C\nend\n\ndef f\nend\n",
            &["M", "C", "f"],
        ),
        (
            "app.php",
            "<?php\ninterface I {}\ntrait T {}\nclass C {}\nfunction f() {}\n",
            &["I", "T", "C", "f"],
        ),
        (
            "App.swift",
            "protocol P {}\nstruct S {}\nclass C {}\nenum E {}\nfunc f() {}\nlet limit = 1\n",
            &["P", "S", "C", "E", "f", "limit"],
        ),
        (
            "App.kt",
            "interface I\nclass C\nobject O\nfun f() {}\nval v = 1\n",
            &["I", "C", "O", "f", "v"],
        ),
        (
            "App.cs",
            "namespace N {\n  class C {}\n  interface I {}\n  struct S {}\n  enum E {}\n}\n",
            &["N", "C", "I", "S", "E"],
        ),
        (
            "app.ex",
            "defmodule M do\n  def f, do: 1\nend\n\ndefprotocol P do\nend\n",
            &["M", "P"],
        ),
        (
            "run.sh",
            "f() { :; }\nfunction g { :; }\nNAME=1\n",
            &["f", "g", "NAME"],
        ),
    ];

    #[test]
    fn every_top_level_definition_is_listed_in_each_language() {
        let mut missing = Vec::new();
        for (file, source, defined) in DEFINITIONS {
            let FileType::Code(lang) = detect_file_type(Path::new(file)) else {
                panic!("{file} is no code file");
            };
            let parsed = tilth_core::Parsed::new(source.to_owned(), lang).unwrap();
            let listed = names(&Outline::of(&parsed, Path::new(file)));
            let absent: Vec<_> = defined
                .iter()
                .filter(|d| !listed.iter().any(|l| l == *d))
                .collect();
            if !absent.is_empty() {
                missing.push(format!("{file}: {absent:?} not in {listed:?}"));
            }
        }
        assert!(missing.is_empty(), "{}", missing.join("\n"));
    }
    #[test]
    fn kotlin_functions_and_objects_are_listed() {
        let source = "fun main() {}\n\nobject Registry {\n    fun add(x: Int) {}\n}\n\nclass Engine {\n    fun run() {}\n}\n";
        assert_eq!(
            line_of("App.kt", source),
            "App.kt: main, Registry, add, Engine, run"
        );
    }

    #[test]
    fn typescript_exported_bindings_are_listed() {
        let source = "export const handler = () => 1;\nexport let count = 0;\n";
        assert_eq!(line_of("handler.ts", source), "handler.ts: handler, count");
    }

    #[test]
    fn imports_and_bindings_of_a_require_are_not_listed() {
        let source =
            "import fs from \"fs\";\nconst path = require(\"path\");\n\nfunction app() {}\n";
        assert_eq!(line_of("app.js", source), "app.js: app");
    }

    /// An export of no declaration or clause holds its statement where a
    /// name would be.
    #[test]
    fn a_default_export_of_a_name_lists_the_name_once() {
        let source = "const router = 1;\nexport default router;\n";
        assert_eq!(line_of("router.ts", source), "router.ts: router");
    }

    /// A doc that names a kind (`fn`, `struct`) put a word of the doc in
    /// the map in place of the symbol.
    #[test]
    fn a_doc_naming_a_kind_is_not_read_as_the_symbol() {
        let source = "/// A flag, as a struct or fn that parses.\ntrait Flag {}\n\nfn plain() {}\n";
        assert_eq!(line_of("flag.rs", source), "flag.rs: Flag, plain");
    }

    #[test]
    fn rollup_sums_descendants_into_each_ancestor() {
        // Layout:
        //   src/lang/  (file_a 100, file_b 50)        → 150
        //   src/search/ (file_c 200)                  → 200
        //   src/  (only subdirs, no direct files)     → 350
        //   ""    (root)                              → 350
        let mut tree: BTreeMap<PathBuf, Vec<FileEntry>> = BTreeMap::new();
        tree.insert(PathBuf::from(""), vec![]);
        tree.insert(PathBuf::from("src"), vec![]);
        tree.insert(
            PathBuf::from("src/lang"),
            vec![entry("a.rs", 100), entry("b.rs", 50)],
        );
        tree.insert(PathBuf::from("src/search"), vec![entry("c.rs", 200)]);

        let totals = compute_dir_totals(&tree);
        assert_eq!(totals.get(&PathBuf::from("src/lang")).copied(), Some(150));
        assert_eq!(totals.get(&PathBuf::from("src/search")).copied(), Some(200));
        assert_eq!(totals.get(&PathBuf::from("src")).copied(), Some(350));
        assert_eq!(totals.get(&PathBuf::from("")).copied(), Some(350));
    }

    #[test]
    fn rollup_handles_empty_directories() {
        let mut tree: BTreeMap<PathBuf, Vec<FileEntry>> = BTreeMap::new();
        tree.insert(PathBuf::from("empty"), vec![]);
        let totals = compute_dir_totals(&tree);
        assert_eq!(totals.get(&PathBuf::from("empty")).copied(), Some(0));
    }

    #[test]
    fn format_tree_renders_dir_rollups_alongside_files() {
        let mut tree: BTreeMap<PathBuf, Vec<FileEntry>> = BTreeMap::new();
        tree.insert(PathBuf::from(""), vec![entry("README.md", 800)]);
        tree.insert(PathBuf::from("src"), vec![entry("main.rs", 4_200)]);
        let totals = compute_dir_totals(&tree);

        let mut out = String::new();
        format_tree(&tree, &totals, Path::new(""), 0, &mut out);

        assert!(out.contains("README.md (~800 tokens)"));
        // Subdir line: only main.rs lives under src/, so the rollup must
        // be exactly 4.2k. The previous OR-form hid the dead branch.
        assert!(
            out.contains("src/ (~4.2k tokens)"),
            "expected exact 'src/ (~4.2k tokens)' rollup, got: {out}"
        );
    }
}

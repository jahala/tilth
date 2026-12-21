use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::{Path, PathBuf};

use crate::format::{fmt_tokens, noun};
use crate::read::outline;
use crate::types::estimate_tokens;
use tilth_core::cache::OutlineCache;
use tilth_core::lang::{detect_file_type, detect_file_type_with_content};
use tilth_core::search::walk::{base_walk_builder, WalkConfig};
use tilth_core::shown;
use tilth_core::types::FileType;

/// Generate a structural codebase map.
/// Code files show symbol names from outline cache.
/// Non-code files show name + token estimate.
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

        let meta = std::fs::metadata(path).ok();
        let byte_len = meta.as_ref().map_or(0, std::fs::Metadata::len);
        let tokens = estimate_tokens(byte_len);

        let file_type = detect_file_type(path);
        let symbols = match file_type {
            FileType::Code(_) => {
                let mtime = meta
                    .and_then(|m| m.modified().ok())
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH);

                let outline_str =
                    cache.text_outline(path, mtime, outline::OUTLINE_CAP, |max_lines| {
                        // Best-effort: an unreadable file contributes no outline symbols rather than
                        // aborting the map. Errors are intentionally swallowed here.
                        let content = tilth_core::source::read_source(path)
                            .ok()
                            .flatten()
                            .unwrap_or_default();
                        let file_type = detect_file_type_with_content(path, &content);
                        outline::generate(path, file_type, &content, max_lines)
                    });

                Some(extract_symbol_names(&outline_str))
            }
            _ => None,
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
    symbols: Option<Vec<String>>,
    tokens: u64,
}

/// Extract symbol names from an outline string.
/// Outline lines look like: `[7-57]       fn classify`
/// We extract the last word(s) after the kind keyword.
fn extract_symbol_names(outline: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in outline.lines() {
        // The doc comment after `  // ` is prose: a kind word in it
        // (`a trait that ...`) is no symbol.
        let trimmed = line.split("  // ").next().unwrap_or(line).trim();
        // Skip import lines and empty lines
        if trimmed.starts_with('[') {
            // Find the symbol name after kind keywords
            if let Some(sig_start) = find_symbol_start(trimmed) {
                let sig = &trimmed[sig_start..];
                // Take just the name (up to first paren or space after name)
                let name = extract_name_from_sig(sig);
                if !name.is_empty() && name != "imports" {
                    names.push(name);
                }
            }
        }
    }
    names
}

fn find_symbol_start(line: &str) -> Option<usize> {
    let kinds = [
        "fn ",
        "struct ",
        "enum ",
        "trait ",
        "impl ",
        "mod ",
        "class ",
        "interface ",
        "type ",
        "const ",
        "static ",
        "function ",
        "method ",
        "def ",
    ];
    for kind in &kinds {
        if let Some(pos) = line.find(kind) {
            return Some(pos + kind.len());
        }
    }
    None
}

fn extract_name_from_sig(sig: &str) -> String {
    // Take characters until we hit a non-identifier char
    sig.chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$')
        .collect()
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
            if let Some(ref symbols) = f.symbols {
                if symbols.is_empty() {
                    let tokens = noun(f.tokens, "token", "tokens");
                    let _ = writeln!(
                        out,
                        "{prefix}{} (~{} {tokens})",
                        shown::path(&f.name),
                        f.tokens
                    );
                } else {
                    let syms = symbols.join(", ");
                    let truncated = if syms.len() > 80 {
                        format!("{}...", tilth_core::types::truncate_str(&syms, 77))
                    } else {
                        syms
                    };
                    let _ = writeln!(out, "{prefix}{}: {truncated}", shown::path(&f.name));
                }
            } else {
                let tokens = noun(f.tokens, "token", "tokens");
                let _ = writeln!(
                    out,
                    "{prefix}{} (~{} {tokens})",
                    shown::path(&f.name),
                    f.tokens
                );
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
            symbols: None,
            tokens,
        }
    }

    /// A doc that names a kind (`fn`, `struct`) put a word of the doc in
    /// the map in place of the symbol.
    #[test]
    fn a_doc_naming_a_kind_is_not_read_as_the_symbol() {
        let outline = "[71-151]     trait Flag  // A flag, as a struct or fn that parses\n[1-2]        fn plain";
        assert_eq!(extract_symbol_names(outline), ["Flag", "plain"]);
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

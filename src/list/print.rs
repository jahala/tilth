//! Writes the two answers, the tree with token-cost rollups and the flat
//! list, and reads nothing; a test in it fails if it names a read.

use std::fmt::Write as _;

use super::{Files, Tree};
use crate::format::{self, fmt_tokens, noun, rel};
use crate::types::estimate_tokens;
use tilth_core::shown;

/// Extensions a line saying nothing matched names; it counts the rest.
const EXTENSIONS_SHOWN: usize = 10;

#[derive(Debug, Default)]
struct DirNode {
    children_files: Vec<(String, u64)>, // (name, bytes)
    children_dirs: std::collections::BTreeMap<String, Box<Self>>,
    file_count: u64,
    total_bytes: u64,
}

impl DirNode {
    fn insert(&mut self, parts: &[&str], bytes: u64) {
        self.file_count += 1;
        self.total_bytes += bytes;
        match parts.len() {
            0 => {}
            1 => self.children_files.push((parts[0].to_string(), bytes)),
            _ => {
                let head = parts[0].to_string();
                let child = self.children_dirs.entry(head).or_default();
                child.insert(&parts[1..], bytes);
            }
        }
    }
}

/// A size as the tree shows it: `~1.2k tokens`, `~1 token`.
fn tokens_label(bytes: u64) -> String {
    let tokens = estimate_tokens(bytes);
    format!(
        "~{} {}",
        fmt_tokens(tokens),
        noun(tokens, "token", "tokens")
    )
}

/// A file count as the tree shows it: `3 files`, `1 file`.
fn files_label(n: u64) -> String {
    format!("{n} {}", noun(n, "file", "files"))
}

fn render_dir(name: &str, node: &DirNode, prefix: &str, out: &mut String, is_root: bool) {
    if is_root {
        let _ = writeln!(
            out,
            "{}/      {}   {}",
            shown::path(name),
            tokens_label(node.total_bytes),
            files_label(node.file_count)
        );
    }

    // A directory entry carries its node; a file entry has none.
    let mut entries: Vec<(String, u64, Option<&DirNode>)> = Vec::new();
    for (n, b) in &node.children_files {
        entries.push((n.clone(), *b, None));
    }
    for (n, child) in &node.children_dirs {
        entries.push((n.clone(), child.total_bytes, Some(child.as_ref())));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let n = entries.len();
    for (i, (name, bytes, child)) in entries.iter().enumerate() {
        let last = i == n - 1;
        let connector = if last { "└── " } else { "├── " };
        let child_prefix = if last { "    " } else { "│   " };
        if let Some(child) = child {
            let _ = writeln!(
                out,
                "{prefix}{connector}{}/      {}   {}",
                shown::path(name),
                tokens_label(*bytes),
                files_label(child.file_count)
            );
            let new_prefix = format!("{prefix}{child_prefix}");
            render_dir(name, child, &new_prefix, out, false);
        } else {
            let _ = writeln!(
                out,
                "{prefix}{connector}{}      {}",
                shown::path(name),
                tokens_label(*bytes)
            );
        }
    }
}

/// The tree of `tree`'s files, rooted at its scope.
pub(super) fn tree(tree: &Tree<'_>) -> String {
    let Tree { scope, files, .. } = tree;
    let mut root = DirNode::default();
    for (path, bytes) in files {
        let rel = path.strip_prefix(scope).unwrap_or(path);
        let parts: Vec<&str> = rel.iter().filter_map(|c| c.to_str()).collect();
        if parts.is_empty() {
            continue;
        }
        root.insert(&parts, *bytes);
    }
    let mut out = String::new();
    let root_name = scope.file_name().and_then(|n| n.to_str()).unwrap_or(".");
    render_dir(root_name, &root, "", &mut out, true);
    out
}

/// The line under the tree when nothing matched, naming the extensions
/// that are there; empty when something matched.
pub(super) fn no_match(tree: &Tree<'_>) -> String {
    match (tree.files.is_empty(), tree.extensions.is_empty()) {
        (false, _) => String::new(),
        (true, true) => "\nno matches\n".to_owned(),
        (true, false) => format!(
            "\nno matches; found extensions: {}\n",
            format::capped_list(tree.extensions.iter(), EXTENSIONS_SHOWN)
        ),
    }
}

/// The flat list: a header, each file shown with its preview, and the
/// count of the rest.
pub(super) fn files(files: &Files<'_>) -> String {
    let shown = files.shown.len();
    let mut out = format!(
        "# Glob: \"{}\" in {} — {shown} {}",
        files.pattern,
        shown::path(files.searched),
        noun(shown, "file", "files")
    );
    for (path, preview) in &files.shown {
        let _ = write!(out, "\n  {}", rel(path, files.scope));
        if let Some(preview) = preview {
            if preview.binary {
                let mime = crate::read::mime_from_ext(path);
                let _ = write!(out, "  ({})", format::binary_summary(preview.bytes, mime));
            } else {
                let _ = write!(out, "  (~{} tokens)", estimate_tokens(preview.bytes));
            }
        }
    }
    if files.found > shown {
        let omitted = files.found - shown;
        let noun = noun(omitted, "file", "files");
        let _ = write!(out, "\n\n... and {omitted} more {noun}. Narrow with scope.");
    }
    if shown == 0 && !files.extensions.is_empty() {
        let _ = write!(
            out,
            "\n\nNo matches. Available extensions in scope: {}",
            format::capped_list(files.extensions.iter(), EXTENSIONS_SHOWN)
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;

    fn tree_of(scope: &Path, files: Vec<(PathBuf, u64)>) -> String {
        tree(&Tree {
            scope,
            files,
            extensions: Vec::new(),
        })
    }

    #[test]
    fn tree_groups_dirs_and_files() {
        let scope = PathBuf::from("/tmp/proj");
        let files = vec![
            (scope.join("src/a.rs"), 100),
            (scope.join("src/b.rs"), 200),
            (scope.join("README.md"), 50),
        ];
        let out = tree_of(&scope, files);
        assert!(out.contains("src/"));
        assert!(out.contains("a.rs"));
        assert!(out.contains("README.md"));
    }

    #[test]
    fn tree_dir_rollup_equals_sum_of_child_tokens() {
        let scope = PathBuf::from("/tmp/proj2");
        let files = vec![
            (scope.join("src/a.rs"), 4000),
            (scope.join("src/b.rs"), 8000),
        ];
        let out = tree_of(&scope, files);
        let expected = fmt_tokens(estimate_tokens(4000) + estimate_tokens(8000));
        assert!(
            out.contains(&format!("src/      ~{expected} tokens")),
            "dir rollup should equal sum of child tokens: {out}"
        );
    }

    /// The printers take only the answers: their code names no read.
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: the test reads the source it checks"
    )]
    fn the_printers_read_nothing() {
        use crate::search::print::tests::{identifiers, READS};
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/list/print.rs");
        let source = std::fs::read_to_string(path).unwrap();
        let names = identifiers(&source[..source.find("#[cfg(test)]").unwrap()]);
        let reads: Vec<&str> = READS.into_iter().filter(|r| names.contains(r)).collect();
        assert!(reads.is_empty(), "print.rs names {reads:?}");
    }
}

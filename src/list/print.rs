//! Writes the two answers, the tree with token-cost rollups and the flat
//! list, as far as a fit keeps them, and reads nothing; a test in it fails
//! if it names a read.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::ops::Range;

use super::fit::{Count, LeftOut};
use super::{Files, Folder, Level, MAX_FILES, Tree};
use crate::fit::{counted, left_out};
use crate::format::{self, fmt_tokens, noun, rel};
use crate::types::estimate_tokens;
use tilth_core::program::shown;

/// Extensions a line saying nothing matched names; it counts the rest.
const EXTENSIONS_SHOWN: usize = 10;

/// A size as the tree shows it: `~1.2k tokens`, `~1 token`.
fn tokens_label(bytes: u64) -> String {
    let tokens = estimate_tokens(bytes);
    format!(
        "~{} {}",
        fmt_tokens(tokens),
        noun(tokens, "token", "tokens")
    )
}

/// A folder's line: its name, and the size and number of the files below.
fn folder_line(out: &mut String, folder: &Folder) {
    let _ = writeln!(
        out,
        "{}/      {}   {} {}",
        shown::path(&folder.name),
        tokens_label(folder.bytes),
        folder.files,
        noun(folder.files, "file", "files")
    );
}

/// The tree with the first entries of each level, as many as `kept` counts,
/// each under its folder and in tree order; a folder that shows only some
/// of its own says how many more it holds. Then the line that nothing
/// matched, or what was left out.
pub(super) fn tree(tree: &Tree, kept: &[Count], left: Option<&LeftOut>) -> String {
    let mut out = String::new();
    folder_line(&mut out, &tree.root);
    inside(&mut out, &tree.root, &tree.levels, kept, "");
    out.push_str(&no_match(tree));
    if let Some(LeftOut { count, budget }) = left {
        let what = counted([
            (count.files, ("file", "files")),
            (count.folders, ("folder", "folders")),
        ]);
        let how = "Raise budget, or narrow with scope.";
        let _ = write!(out, "\n{}", left_out(&what, *budget, how));
    }
    out
}

/// What `folder` holds of `levels`, the levels below it, as far as `kept`
/// counts, each line after `indent`.
fn inside(out: &mut String, folder: &Folder, levels: &[Level], kept: &[Count], indent: &str) {
    let (Some((level, levels)), Some((kept_here, kept))) =
        (levels.split_first(), kept.split_first())
    else {
        return;
    };
    let within = |own: &Range<usize>, kept: usize| own.start.min(kept)..own.end.min(kept);
    let folders = &level.folders[within(&folder.own_folders, kept_here.folders)];
    let files = &level.files[within(&folder.own_files, kept_here.files)];
    // A folder's line carries the folder; a file's has none.
    let mut lines: Vec<(&OsStr, u64, Option<&Folder>)> = folders
        .iter()
        .map(|f| (f.name.as_os_str(), f.bytes, Some(f)))
        .chain(files.iter().map(|f| (f.name.as_os_str(), f.bytes, None)))
        .collect();
    if lines.is_empty() {
        return;
    }
    lines.sort_unstable_by_key(|&(name, ..)| name);

    let more = counted([
        (
            folder.own_files.len() - files.len(),
            ("more file", "more files"),
        ),
        (
            folder.own_folders.len() - folders.len(),
            ("more folder", "more folders"),
        ),
    ]);
    let last = lines.len() - usize::from(more.is_empty());
    for (i, (name, bytes, folder)) in lines.into_iter().enumerate() {
        let (branch, below) = if i == last {
            ("└── ", "    ")
        } else {
            ("├── ", "│   ")
        };
        let _ = write!(out, "{indent}{branch}");
        if let Some(folder) = folder {
            folder_line(out, folder);
            inside(out, folder, levels, kept, &format!("{indent}{below}"));
        } else {
            let _ = writeln!(out, "{}      {}", shown::path(name), tokens_label(bytes));
        }
    }
    if !more.is_empty() {
        let _ = writeln!(out, "{indent}└── ... {more}");
    }
}

/// The line under the tree when nothing matched, naming the extensions
/// that are there; empty when something matched.
fn no_match(tree: &Tree) -> String {
    match (tree.root.files == 0, tree.extensions.is_empty()) {
        (false, _) => String::new(),
        (true, true) => "\nno matches\n".to_owned(),
        (true, false) => format!(
            "\nno matches; found extensions: {}\n",
            format::capped_list(tree.extensions.iter(), EXTENSIONS_SHOWN)
        ),
    }
}

/// The flat list: a header, the first `kept` files listed, each with its
/// preview, and the count of the rest.
pub(super) fn files(files: &Files<'_>, kept: usize, budget: u64) -> String {
    let mut out = format!(
        "# Glob: \"{}\" in {} — {kept} {}",
        files.pattern,
        shown::path(files.searched),
        noun(kept, "file", "files")
    );
    for (path, preview) in &files.listed[..kept] {
        let _ = write!(out, "\n  {}", rel(path, files.scope));
        if let Some(preview) = preview {
            if preview.binary {
                let mime = format::mime_from_ext(path);
                let _ = write!(out, "  ({})", format::binary_summary(preview.bytes, mime));
            } else {
                let _ = write!(out, "  (~{} tokens)", estimate_tokens(preview.bytes));
            }
        }
    }
    let rest = files.found - kept;
    if kept < files.listed.len() {
        let what = counted([(rest, ("file", "files"))]);
        let how = format!("Raise budget for up to {MAX_FILES}, or narrow with scope.");
        let _ = write!(out, "\n\n{}", left_out(&what, budget, &how));
    } else if rest > 0 {
        let noun = noun(rest, "file", "files");
        let _ = write!(out, "\n\n... and {rest} more {noun}. Narrow with scope.");
    }
    if files.found == 0 && !files.extensions.is_empty() {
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
    use crate::list::tests::tree_of;

    fn printed(files: &[(&str, u64)]) -> String {
        let files: Vec<_> = files.iter().map(|&(p, b)| (PathBuf::from(p), b)).collect();
        crate::list::fit::tree(&tree_of(&files), u64::MAX)
    }

    #[test]
    fn tree_groups_dirs_and_files() {
        let out = printed(&[("README.md", 50), ("src/a.rs", 100), ("src/b.rs", 200)]);
        assert!(out.contains("src/"));
        assert!(out.contains("a.rs"));
        assert!(out.contains("README.md"));
    }

    #[test]
    fn tree_dir_rollup_equals_sum_of_child_tokens() {
        let out = printed(&[("src/a.rs", 4000), ("src/b.rs", 8000)]);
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
        use crate::search::print::tests::{READS, identifiers};
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/list/print.rs");
        let source = std::fs::read_to_string(path).unwrap();
        let names = identifiers(&source[..source.find("#[cfg(test)]").unwrap()]);
        let reads: Vec<&str> = READS.into_iter().filter(|r| names.contains(r)).collect();
        assert!(reads.is_empty(), "print.rs names {reads:?}");
    }
}

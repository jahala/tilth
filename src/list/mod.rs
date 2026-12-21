//! Which files are here: the tree `tilth_list` draws and the CLI's flat
//! list of a glob query, both answered by one walk.

mod print;

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use globset::GlobMatcher;
use ignore::{DirEntry, WalkState};

use crate::budget;
use tilth_core::error::TilthError;
use tilth_core::search::walk::{walk_builder, ParallelWalk, Walk};

/// Files the flat list shows; it counts the rest.
const MAX_FILES: usize = 20;

/// One call to list files, from either door.
pub(crate) struct Request<'a> {
    /// What to list, and how to show it.
    pub ask: Ask,
    /// The scope to list, as the door resolved it.
    pub walk: Walk<'a>,
}

/// What a request lists, and how it is shown.
pub(crate) enum Ask {
    /// `tilth_list`: every file that matches one of `patterns`, at most
    /// `depth` levels down, as a tree with rollups, cut to `budget` tokens.
    Tree {
        patterns: Vec<GlobMatcher>,
        depth: Option<usize>,
        budget: u64,
    },
    /// The CLI's glob query: the first [`MAX_FILES`] files that match
    /// `pattern`, flat, with previews, cut to `budget` tokens when given.
    Files {
        pattern: GlobMatcher,
        budget: Option<u64>,
    },
}

/// The tree's answer: every matched file with its size in bytes, in path
/// order.
struct Tree<'a> {
    /// The directory the tree is rooted at.
    scope: &'a Path,
    files: Vec<(PathBuf, u64)>,
    /// Every file extension the walk saw, sorted.
    extensions: Vec<String>,
}

/// The flat list's answer: the first [`MAX_FILES`] matched files in path
/// order, each with its preview, and how many matched.
struct Files<'a> {
    pattern: &'a str,
    /// What the walk covered: the scope, or the one file in it.
    searched: &'a Path,
    /// The directory paths are shown relative to.
    scope: &'a Path,
    shown: Vec<(PathBuf, Option<Preview>)>,
    found: usize,
    /// Every file extension the walk saw, sorted.
    extensions: Vec<String>,
}

/// What the flat list shows beside a file.
struct Preview {
    bytes: u64,
    /// By the read path's rule: a NUL in the first bytes.
    binary: bool,
}

/// The text that answers `request`.
pub(crate) fn list(request: Request<'_>) -> Result<String, TilthError> {
    match request.ask {
        Ask::Tree {
            patterns,
            depth,
            budget,
        } => {
            let tree = tree(request.walk, depth, &patterns)?;
            // The cut takes the tree alone: the line saying nothing matched
            // always prints.
            let mut out = budget::apply(&print::tree(&tree), budget);
            out.push_str(&print::no_match(&tree));
            Ok(out)
        }
        Ask::Files { pattern, budget } => {
            let out = print::files(&files(request.walk, &pattern)?);
            Ok(match budget {
                Some(budget) => budget::apply(&out, budget),
                None => out,
            })
        }
    }
}

fn tree<'a>(
    walk: Walk<'a>,
    depth: Option<usize>,
    patterns: &[GlobMatcher],
) -> Result<Tree<'a>, TilthError> {
    let (matched, extensions) = found(walk, depth, patterns)?;
    let files = matched
        .into_iter()
        .map(|entry| {
            let bytes = entry.metadata().map_or(0, |m| m.len());
            (entry.into_path(), bytes)
        })
        .collect();
    Ok(Tree {
        scope: walk.scope,
        files,
        extensions,
    })
}

/// Previews are read for the files shown only.
fn files<'a>(walk: Walk<'a>, pattern: &'a GlobMatcher) -> Result<Files<'a>, TilthError> {
    let (matched, extensions) = found(walk, None, std::slice::from_ref(pattern))?;
    let found = matched.len();
    let shown = matched
        .into_iter()
        .take(MAX_FILES)
        .map(|entry| {
            let path = entry.into_path();
            let preview = preview(&path);
            (path, preview)
        })
        .collect();
    Ok(Files {
        pattern: pattern.glob().glob(),
        searched: walk.searched(),
        scope: walk.scope,
        shown,
        found,
        extensions,
    })
}

/// The one walk: the files under `walk`, at most `depth` levels down, whose
/// name or path below the scope matches one of `patterns`, in path order;
/// and every file extension it saw, sorted.
fn found(
    walk: Walk<'_>,
    depth: Option<usize>,
    patterns: &[GlobMatcher],
) -> Result<(Vec<DirEntry>, Vec<String>), TilthError> {
    let mut builder = walk_builder(walk)?;
    builder.max_depth(depth);
    let matched = Mutex::new(Vec::new());
    let extensions = Mutex::new(BTreeSet::new());
    ParallelWalk::new(builder, walk.config).run(|| {
        let (matched, extensions) = (&matched, &extensions);
        Box::new(move |entry| {
            let Ok(entry) = entry else {
                return WalkState::Continue;
            };
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                return WalkState::Continue;
            }
            let path = entry.path();
            if let Some(ext) = path.extension().and_then(OsStr::to_str) {
                extensions
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(ext.to_owned());
            }
            let name = path.file_name().and_then(OsStr::to_str).unwrap_or("");
            let rel = path.strip_prefix(walk.scope).unwrap_or(path);
            if patterns.iter().any(|p| p.is_match(name) || p.is_match(rel)) {
                matched
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(entry);
            }
            WalkState::Continue
        })
    });
    // The parallel walk visits files in no fixed order.
    let mut matched = matched.into_inner().unwrap_or_else(PoisonError::into_inner);
    matched.sort_by(|a, b| a.path().cmp(b.path()));
    let extensions = extensions
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    Ok((matched, extensions.into_iter().collect()))
}

fn preview(path: &Path) -> Option<Preview> {
    let meta = std::fs::metadata(path).ok()?;
    Some(Preview {
        bytes: meta.len(),
        binary: is_binary_file(path),
    })
}

/// Classify by content with the read path's rule, reading only the bytes
/// that rule looks at. A pipe, socket or device reads as empty, which is
/// not binary.
fn is_binary_file(path: &Path) -> bool {
    use tilth_core::lang::detection::{is_binary, read_prefix, BINARY_WINDOW};
    let Ok(Some(mut file)) = tilth_core::source::OpenFile::open(path) else {
        return false;
    };
    file.reader()
        .and_then(|reader| read_prefix(reader, BINARY_WINDOW))
        .is_ok_and(|prefix| is_binary(&prefix))
}

#[cfg(test)]
mod tests {
    use super::*;
    use globset::Glob;
    use tilth_core::search::walk::WalkConfig;

    fn matcher(pattern: &str) -> GlobMatcher {
        Glob::new(pattern).unwrap().compile_matcher()
    }

    fn flat(scope: &Path, pattern: &str) -> String {
        let request = Request {
            ask: Ask::Files {
                pattern: matcher(pattern),
                budget: None,
            },
            walk: Walk::new(scope, WalkConfig::default()),
        };
        list(request).unwrap()
    }

    #[test]
    fn preview_marks_binary_files_by_content() {
        let tmp = tempfile::tempdir().unwrap();
        let png = tmp.path().join("logo.png");
        std::fs::write(&png, b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0d").unwrap();
        let src = tmp.path().join("main.rs");
        std::fs::write(&src, "fn main() {}\n").unwrap();

        let seen = |path| preview(path).map(|p| (p.bytes, p.binary));
        assert_eq!(seen(&png), Some((12, true)));
        assert_eq!(seen(&src), Some((13, false)));
    }

    #[test]
    fn binary_probe_window_is_exactly_512_bytes() {
        // 600 bytes with the first NUL at byte 550 — beyond the probe window.
        // The probe must cover exactly the first 512 bytes: never fewer (a
        // short read must not shrink it), never more (a NUL past 512 must not
        // flip the classification).
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("late_nul.dat");
        let mut content = vec![b'a'; 600];
        content[550] = 0;
        std::fs::write(&path, &content).unwrap();

        assert!(
            !is_binary_file(&path),
            "a NUL beyond the 512-byte window must not mark the file binary"
        );
    }

    #[test]
    fn flat_list_shows_the_first_files_in_path_order_and_counts_all() {
        // More matches than MAX_FILES so the cap engages.
        let tmp = tempfile::tempdir().unwrap();
        for i in 0..(MAX_FILES + 15) {
            std::fs::write(tmp.path().join(format!("f{i:03}.rs")), "fn main() {}").unwrap();
        }
        let pattern = matcher("*.rs");
        let shown = || {
            let walk = Walk::new(tmp.path(), WalkConfig::default());
            let files = files(walk, &pattern).unwrap();
            assert_eq!(files.found, MAX_FILES + 15, "every match is counted");
            files
                .shown
                .into_iter()
                .map(|(path, _)| path)
                .collect::<Vec<_>>()
        };

        // The cap keeps the smallest paths, the same every run, whatever
        // order the parallel walk visits them in.
        let expected: Vec<PathBuf> = (0..MAX_FILES)
            .map(|i| tmp.path().join(format!("f{i:03}.rs")))
            .collect();
        assert_eq!(shown(), expected);
        assert_eq!(shown(), expected);
    }

    /// A glob that matched nothing named the first ten extensions in scope
    /// and said nothing of the rest (#330).
    #[test]
    fn a_glob_with_no_match_counts_the_extensions_it_leaves_out() {
        let names = |n: usize| (0..n).map(|i| format!("e{i:02}")).collect::<Vec<_>>();
        for (count, tail) in [(11, ", and 1 more"), (10, "")] {
            let tmp = tempfile::tempdir().unwrap();
            for ext in names(count) {
                std::fs::write(tmp.path().join(format!("a.{ext}")), "x\n").unwrap();
            }
            let out = flat(tmp.path(), "*.nomatch");
            let shown = names(10).join(", ");
            assert!(
                out.ends_with(&format!("Available extensions in scope: {shown}{tail}")),
                "{out}"
            );
        }
    }

    /// Both answers are read whole before printing: with the files gone,
    /// each prints what it printed while they were there.
    #[test]
    fn the_answers_hold_everything_their_printers_show() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("tree");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(root.join("logo.png"), b"\x89PNG\x00").unwrap();
        let walk = Walk::new(&root, WalkConfig::default());
        let all = matcher("*");

        let tree = tree(walk, None, std::slice::from_ref(&all)).unwrap();
        let files = files(walk, &all).unwrap();
        let before = (print::tree(&tree), print::files(&files));
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!((print::tree(&tree), print::files(&files)), before);
        assert!(before.1.contains("binary, 5B, image/png"), "{}", before.1);
    }
}

//! Which files are here: the tree `tilth_list` draws, the map that is the
//! same tree with the names each code file defines, and the CLI's flat list
//! of a glob query, all answered by one walk.

mod fit;
mod names;
mod print;

use std::collections::{BTreeSet, HashSet};
use std::ffi::{OsStr, OsString};
use std::ops::{ControlFlow, Range};
use std::path::{Path, PathBuf};

use globset::GlobMatcher;
use ignore::DirEntry;
use rayon::prelude::*;

use self::names::Defines;
use crate::error::Error;
use crate::scope::Fallback;
use tilth_core::Walk;
use tilth_core::program::walk::{ParallelWalk, walk_builder};

/// Files the flat list shows at most; it counts the rest.
const MAX_FILES: usize = 20;

/// How many levels down a map goes: the root's own files are the first.
const MAP_DEPTH: usize = 4;

/// One call to list files, from either door.
pub(crate) struct Request<'a> {
    /// What to list, and how to show it.
    pub ask: Ask<'a>,
    /// The scope to list, as the door resolved it.
    pub walk: Walk<'a>,
}

/// What a request lists, and how it is shown.
pub(crate) enum Ask<'a> {
    /// `tilth_list`: every file that matches one of `patterns`, at most
    /// `depth` levels down, as a tree with rollups, fitted to `budget` tokens.
    Tree {
        patterns: Vec<GlobMatcher>,
        depth: Option<usize>,
        budget: u64,
        /// Set when an MCP call's `scope` did not exist and its `root` is
        /// listed instead; the answer opens with it.
        fallback: Option<Fallback>,
    },
    /// The CLI's `--map`: every file at most [`MAP_DEPTH`] levels down, as
    /// the same tree, a code file with the names it defines.
    Map { budget: u64 },
    /// The CLI's glob query: the first [`MAX_FILES`] files that match
    /// `pattern`, flat, with previews, fitted to `budget` tokens.
    Files {
        pattern: GlobMatcher,
        budget: u64,
        /// How many matches the same text has as a regex, asked only when no
        /// file matches it as a glob.
        as_regex: &'a dyn Fn() -> usize,
    },
}

/// The tree's answer: every matched file, and every folder on the way to
/// one.
struct Tree {
    /// What it opens with when the scope is not the one the call named.
    fallback: Option<Fallback>,
    /// The scope.
    root: Folder,
    /// What lies one step below the root, then two, and so on.
    levels: Vec<Level>,
    /// Every file extension the walk saw, sorted.
    extensions: Vec<String>,
    /// The depth asked for and how many files match below it, set only
    /// where none matched within it.
    deeper: Option<(usize, usize)>,
}

/// The folders and the files at one depth, each in tree order.
struct Level {
    folders: Vec<Folder>,
    files: Vec<File>,
}

struct Folder {
    name: OsString,
    /// The size and the number of the matched files anywhere below.
    bytes: u64,
    files: usize,
    /// Where its own folders and files lie in the level below it.
    own_folders: Range<usize>,
    own_files: Range<usize>,
}

struct File {
    name: OsString,
    bytes: u64,
    /// What it defines, in a map; nothing in any other listing.
    defines: Defines,
}

/// The flat list's answer: the first [`MAX_FILES`] matched files in path
/// order, each with its preview, and how many matched.
struct Files<'a> {
    pattern: &'a str,
    /// What the walk covered: the scope, or the one file in it.
    searched: &'a Path,
    /// The directory paths are shown relative to.
    scope: &'a Path,
    listed: Vec<(PathBuf, Option<Preview>)>,
    found: usize,
    /// Every file extension the walk saw, sorted.
    extensions: Vec<String>,
    /// How many matches `pattern` has as a regex, where it matched no file.
    as_regex: usize,
}

/// What the flat list shows beside a file.
struct Preview {
    bytes: u64,
    /// By the read path's rule: a NUL in the first bytes.
    binary: bool,
}

/// The text that answers `request`.
pub(crate) fn list(request: Request<'_>) -> Result<String, Error> {
    match request.ask {
        Ask::Tree {
            patterns,
            depth,
            budget,
            fallback,
        } => {
            let tree = tree(request.walk, depth, Some(&patterns), |_| Defines::default())?;
            // An empty answer that stopped at a depth must not read as an
            // empty scope, so look below it.
            let deeper = match depth {
                Some(depth) if tree.root.files == 0 => {
                    let below = found(request.walk, None, Some(&patterns))?.0.len();
                    (below > 0).then_some((depth, below))
                }
                _ => None,
            };
            Ok(fit::tree(
                &Tree {
                    fallback,
                    deeper,
                    ..tree
                },
                budget,
            ))
        }
        Ask::Map { budget } => Ok(fit::tree(
            &tree(request.walk, Some(MAP_DEPTH), None, names::read)?,
            budget,
        )),
        Ask::Files {
            pattern,
            budget,
            as_regex,
        } => {
            let mut files = files(request.walk, &pattern)?;
            if files.found == 0 {
                files.as_regex = as_regex();
            }
            Ok(fit::files(&files, budget))
        }
    }
}

/// The tree of what [`found`] finds, each file with what `defines` says of it.
fn tree(
    walk: Walk<'_>,
    depth: Option<usize>,
    patterns: Option<&[GlobMatcher]>,
    defines: impl Fn(&Path) -> Defines + Sync,
) -> Result<Tree, Error> {
    let (matched, extensions) = found(walk, depth, patterns)?;
    let files: Vec<_> = matched
        .par_iter()
        .map(|entry| {
            let path = entry.path();
            Listed {
                path: path.strip_prefix(walk.scope).unwrap_or(path),
                bytes: entry.metadata().map_or(0, |m| m.len()),
                defines: defines(path),
            }
        })
        .collect();
    let name = walk.scope.file_name().unwrap_or_else(|| OsStr::new("."));
    Ok(Tree::new(name, &files, extensions))
}

/// A matched file, before it has its place in the tree.
struct Listed<'a> {
    /// Below the root.
    path: &'a Path,
    bytes: u64,
    defines: Defines,
}

impl Tree {
    /// The tree of `files`, in path order.
    fn new(name: &OsStr, files: &[Listed<'_>], extensions: Vec<String>) -> Self {
        let mut below = Below::default();
        let root = below.split(name, files, 0);
        let mut levels = Vec::new();
        while !(below.folders.is_empty() && below.files.is_empty()) {
            let Below { folders, files } = std::mem::take(&mut below);
            let depth = levels.len() + 1;
            let folders = folders
                .into_iter()
                .map(|(name, inside)| below.split(name, inside, depth))
                .collect();
            levels.push(Level { folders, files });
        }
        Self {
            fallback: None,
            deeper: None,
            root,
            levels,
            extensions,
        }
    }
}

/// A level as [`Tree::new`] gathers it from the folders above it: its files,
/// and each of its folders as a name and the files anywhere below.
#[derive(Default)]
struct Below<'a> {
    folders: Vec<(&'a OsStr, &'a [Listed<'a>])>,
    files: Vec<File>,
}

impl<'a> Below<'a> {
    /// The folder `name` at `depth`, which holds `inside`; its own folders
    /// and files join this level.
    fn split(&mut self, name: &OsStr, inside: &'a [Listed<'a>], depth: usize) -> Folder {
        let part = |path: &'a Path, depth| path.iter().nth(depth);
        let (first_folder, first_file) = (self.folders.len(), self.files.len());
        for group in inside.chunk_by(|a, b| part(a.path, depth) == part(b.path, depth)) {
            let Some(first) = group.first() else {
                continue;
            };
            match (part(first.path, depth), part(first.path, depth + 1)) {
                (Some(name), Some(_)) => self.folders.push((name, group)),
                (Some(name), None) => self.files.push(File {
                    name: name.to_owned(),
                    bytes: first.bytes,
                    defines: first.defines.clone(),
                }),
                (None, _) => {}
            }
        }
        Folder {
            name: name.to_owned(),
            bytes: inside.iter().map(|file| file.bytes).sum(),
            files: inside.len(),
            own_folders: first_folder..self.folders.len(),
            own_files: first_file..self.files.len(),
        }
    }
}

/// Previews are read for the files listed only.
fn files<'a>(walk: Walk<'a>, pattern: &'a GlobMatcher) -> Result<Files<'a>, Error> {
    let (matched, extensions) = found(walk, None, Some(std::slice::from_ref(pattern)))?;
    let found = matched.len();
    let listed = matched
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
        listed,
        found,
        extensions,
        as_regex: 0,
    })
}

/// The one walk: the files under `walk`, at most `depth` levels down, whose
/// name or path below the scope matches one of `patterns`, or every one when
/// there are none to match, in path order; and every file extension it saw,
/// sorted.
fn found(
    walk: Walk<'_>,
    depth: Option<usize>,
    patterns: Option<&[GlobMatcher]>,
) -> Result<(Vec<DirEntry>, Vec<String>), Error> {
    let mut builder = walk_builder(walk)?;
    builder.max_depth(depth);
    let files = ParallelWalk::new(builder, walk.config).collect(|| {
        let mut extensions = HashSet::new();
        move |path: &Path| {
            let extension = path.extension().and_then(OsStr::to_str);
            let name = path.file_name().and_then(OsStr::to_str).unwrap_or("");
            let rel = path.strip_prefix(walk.scope).unwrap_or(path);
            let seen = Seen {
                is_match: patterns.is_none_or(|patterns| {
                    patterns.iter().any(|p| p.is_match(name) || p.is_match(rel))
                }),
                // Each thread names an extension once.
                new_extension: extension
                    .filter(|&ext| !extensions.contains(ext))
                    .map(str::to_owned),
            };
            extensions.extend(seen.new_extension.clone());
            let is_told = seen.is_match || seen.new_extension.is_some();
            ControlFlow::Continue(is_told.then_some(seen))
        }
    });
    let mut matched = Vec::new();
    let mut extensions = BTreeSet::new();
    for (file, seen) in files {
        extensions.extend(seen.new_extension);
        if seen.is_match {
            matched.push(file);
        }
    }
    Ok((matched, extensions.into_iter().collect()))
}

/// What the walk sees of one file.
struct Seen {
    is_match: bool,
    /// Its extension, where its thread has not seen that before.
    new_extension: Option<String>,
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
    use tilth_core::program::detection::read_prefix;
    use tilth_core::program::source::{BINARY_WINDOW, is_binary};
    let Ok(Some(mut file)) = tilth_core::program::source::OpenFile::open(path) else {
        return false;
    };
    file.reader()
        .and_then(|reader| read_prefix(reader, BINARY_WINDOW))
        .is_ok_and(|prefix| is_binary(&prefix))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::fit::DEFAULT_BUDGET;
    use globset::Glob;
    use tilth_core::WalkConfig;

    fn matcher(pattern: &str) -> GlobMatcher {
        Glob::new(pattern).unwrap().compile_matcher()
    }

    fn flat(scope: &Path, pattern: &str) -> String {
        let request = Request {
            ask: Ask::Files {
                pattern: matcher(pattern),
                budget: DEFAULT_BUDGET,
                as_regex: &|| 0,
            },
            walk: Walk::new(scope, WalkConfig::default()),
        };
        list(request).unwrap()
    }

    /// The tree of `files`, in path order.
    pub(super) fn tree_of(files: &[(PathBuf, u64)]) -> Tree {
        let files: Vec<_> = files
            .iter()
            .map(|(path, bytes)| Listed {
                path,
                bytes: *bytes,
                defines: Defines::default(),
            })
            .collect();
        Tree::new(OsStr::new("proj"), &files, Vec::new())
    }

    /// A checkout of three folders with twenty small Rust files in each.
    fn three_folders() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        for folder in ["alpha", "beta", "gamma"] {
            std::fs::create_dir(tmp.path().join(folder)).unwrap();
            for i in 0..20 {
                std::fs::write(tmp.path().join(format!("{folder}/f{i:02}.rs")), "fn f() {}")
                    .unwrap();
            }
        }
        tmp
    }

    #[test]
    fn a_cut_tree_names_every_folder_before_it_opens_one() {
        let tmp = three_folders();
        let request = Request {
            ask: Ask::Tree {
                patterns: vec![matcher("*.rs")],
                depth: None,
                budget: 110,
                fallback: None,
            },
            walk: Walk::new(tmp.path(), WalkConfig::default()),
        };
        let out = list(request).unwrap();
        for folder in ["alpha", "beta", "gamma"] {
            assert!(
                out.contains(&format!("{folder}/      ~45 tokens   20 files")),
                "{out}"
            );
        }
        assert!(
            out.contains("f00.rs"),
            "the room left opens a folder: {out}"
        );
    }

    #[test]
    fn a_cut_flat_list_counts_the_files_it_shows_and_the_rest() {
        let tmp = three_folders();
        let request = Request {
            ask: Ask::Files {
                pattern: matcher("*.rs"),
                budget: 120,
                as_regex: &|| 0,
            },
            walk: Walk::new(tmp.path(), WalkConfig::default()),
        };
        let out = list(request).unwrap();
        let shown = out.lines().filter(|l| l.starts_with("  ")).count();
        assert!((1..MAX_FILES).contains(&shown), "{out}");
        let header = out.lines().next().unwrap();
        assert!(header.ends_with(&format!("— {shown} files")), "{out}");
        let rest = out.lines().last().unwrap();
        assert!(
            rest.contains(&format!("{} files left out", 60 - shown)),
            "{out}"
        );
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
                .listed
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

    /// A depth that stopped short of every match answered `no matches`, as if
    /// the scope held none (#759).
    #[test]
    fn a_tree_says_when_the_matches_lie_below_the_depth_asked() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("a/b")).unwrap();
        std::fs::write(tmp.path().join("top.md"), "x\n").unwrap();
        std::fs::write(tmp.path().join("a/b/c.rs"), "fn f() {}\n").unwrap();
        let answer = |pattern| {
            list(Request {
                ask: Ask::Tree {
                    patterns: vec![matcher(pattern)],
                    depth: Some(1),
                    budget: 1000,
                    fallback: None,
                },
                walk: Walk::new(tmp.path(), WalkConfig::default()),
            })
            .unwrap()
        };
        let out = answer("**/*.rs");
        assert!(
            out.ends_with("no matches within depth 1; 1 matching file lies deeper\n"),
            "{out}"
        );
        let out = answer("**/*.nomatch");
        assert!(out.contains("no matches; found extensions: md"), "{out}");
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

        let tree = tree(walk, None, None, names::read).unwrap();
        let files = files(walk, &all).unwrap();
        let printed = || {
            (
                fit::tree(&tree, DEFAULT_BUDGET),
                fit::files(&files, DEFAULT_BUDGET),
            )
        };
        let before = printed();
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(printed(), before);
        assert!(before.1.contains("binary, 5B, image/png"), "{}", before.1);
    }

    /// A merge conflict is parsed on one side alone, and a map says so where
    /// the other defines more.
    #[test]
    fn a_map_names_the_unread_side_of_a_conflict() {
        use tilth_core::program::fixtures::UNREAD_THEIRS_FIXTURE;
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.rs"), UNREAD_THEIRS_FIXTURE).unwrap();
        let ask = Ask::Map {
            budget: DEFAULT_BUDGET,
        };
        let walk = Walk::new(tmp.path(), WalkConfig::default());
        let out = list(Request { ask, walk }).unwrap();
        let line = "   shared, ours   \
                    (1 side of a merge conflict holds more names and was not read: 7-8)\n";
        assert!(out.contains(line), "{out}");
    }
}

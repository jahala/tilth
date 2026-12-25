//! Where a write lands, whether it may, and whether that is in another
//! worktree.

use std::borrow::Cow;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use tilth_core::program::canonical;

use super::{Call, Entry, Refused, WriteError};
use crate::scope::{ScopeError, anchor_path, require_root};

/// The directory, or the one file, every write of a call must land inside.
/// It is a limit alone: no path is resolved against it.
pub(crate) struct Boundary {
    /// Canonical, or why there is none: every write is then refused.
    dir: Result<PathBuf, String>,
    /// Whether the call's `scope` set it, rather than its root.
    by_scope: bool,
}

impl Boundary {
    /// The boundary of a call with this `scope` and `base` (see
    /// [`write_boundary`]).
    pub(crate) fn of(scope: Option<&Path>, base: Option<&Path>) -> Self {
        Self {
            dir: write_boundary(scope, base)
                .map_err(|e| e.to_string())
                .and_then(|dir| canonical::path(&dir).map_err(|e| e.to_string())),
            by_scope: scope.is_some(),
        }
    }

    /// Where `path`, which is absolute, lands, else why nothing is written
    /// there. A link that leads nowhere yet can lead on once another file of
    /// the call is written, so each path is judged when its turn comes.
    pub(super) fn admit(&self, path: &Path) -> Result<Place<'_>, WriteError> {
        let dir = self
            .dir
            .as_deref()
            .map_err(|why| WriteError::NoBoundary(why.clone()))?;
        let (name, file) = resolve(path);
        if file.starts_with(dir) {
            Ok(Place {
                name,
                file,
                boundary: dir,
            })
        } else {
            Err(WriteError::Outside {
                dir: dir.to_path_buf(),
                by_scope: self.by_scope,
            })
        }
    }
}

/// Where an entry's write lands. Only [`Boundary::admit`] makes one, so a
/// write that takes a place is inside the call's boundary.
pub(super) struct Place<'a> {
    name: PathBuf,
    file: PathBuf,
    boundary: &'a Path,
}

impl Place<'_> {
    /// The path with its folder resolved and its last name as given: what an
    /// overwrite or an append opens, which refuses a link there.
    pub(super) fn name(&self) -> &Path {
        &self.name
    }

    /// The file itself, every link followed: what a hash edit reads and
    /// writes. A link to nothing is its own file.
    pub(super) fn file(&self) -> &Path {
        &self.file
    }

    /// The call's boundary, which holds the file.
    pub(super) const fn boundary(&self) -> &Path {
        self.boundary
    }

    pub(super) fn key(&self) -> FileKey {
        FileKey::new(self.file.clone())
    }
}

/// Where the absolute path `path` lands: with a link at its last name kept,
/// and with every link followed.
///
/// `..` after a link is the folder above the link's target, so each name is
/// resolved before the next one is read. A name that leads nowhere stands as
/// it is, and a `..` after it takes it back.
fn resolve(path: &Path) -> (PathBuf, PathBuf) {
    // Windows cancels `..` against the name before it, a link or not.
    let given = if cfg!(windows) {
        Cow::Owned(lexical_normalize(path))
    } else {
        Cow::Borrowed(path)
    };
    let mut name = PathBuf::new();
    let mut file = PathBuf::new();
    for part in given.components() {
        match part {
            Component::Normal(part) => {
                name = file.join(part);
                file = canonical::path(&name).unwrap_or_else(|_| name.clone());
                continue;
            }
            Component::ParentDir => {
                file.pop();
            }
            Component::Prefix(_) | Component::RootDir | Component::CurDir => file.push(part),
        }
        name.clone_from(&file);
    }
    // `components` drops a final `/` or `/.`, with which the system takes a
    // folder alone.
    let last = path.components().next_back().map(Component::as_os_str);
    let bytes = OsStr::as_encoded_bytes;
    if last.is_some_and(|last| !bytes(path.as_os_str()).ends_with(bytes(last))) {
        name.push("");
        file.push("");
    }
    (name, file)
}

/// One file, whatever path leads to it: two paths have one key when they
/// lead to one file.
///
/// On macOS and Windows a key ignores ASCII case, as their disks do unless
/// set up otherwise. On one that tells case apart, two files whose names
/// differ in case alone are then taken for one: that costs a second call,
/// and the other mistake would write one file twice.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct FileKey(PathBuf);

impl FileKey {
    fn new(mut file: PathBuf) -> Self {
        if cfg!(any(target_os = "macos", windows)) {
            file.as_mut_os_string().make_ascii_lowercase();
        }
        Self(file)
    }
}

/// The file each entry of a call names, by its key and the name it was given
/// as. `None` is an entry refused before it had a path.
pub(super) struct Named(Vec<Option<(FileKey, String)>>);

impl Named {
    /// Read before the call writes anything, so that every entry of a file
    /// named twice is refused, the first too.
    pub(super) fn by(entries: &[Result<Entry, Refused>]) -> Self {
        let named = |entry: &Entry| (FileKey::new(resolve(&entry.path).1), entry.given.clone());
        Self(
            entries
                .iter()
                .map(|entry| entry.as_ref().ok().map(named))
                .collect(),
        )
    }

    /// `place`, where the entry `index` lands, unless another entry names
    /// its file: each was made for the file as it is now, so one of them
    /// would work on what the other left.
    pub(super) fn once<'a>(&self, index: usize, place: Place<'a>) -> Result<Place<'a>, WriteError> {
        let key = place.key();
        let other = self.0.iter().enumerate().find_map(|(i, named)| {
            let (other, given) = named.as_ref()?;
            (i != index && *other == key).then(|| (i, given.clone()))
        });
        match other {
            Some((index, given)) => Err(WriteError::Repeats { index, given }),
            None => Ok(place),
        }
    }
}

/// The directory every write of a call must land inside, given the call's
/// `scope` and its `base`: the call's `root`, else the server's root.
///
/// An explicit `scope` sets it, a relative one anchored under `base` the way
/// every tool anchors a scope (`anchor_path`). Without a `scope` it is `base`:
/// `root` names the caller's checkout, and the server's root in its place
/// would refuse every write there when the server runs for another directory.
/// With no `base`, an absolute `scope` still sets it; otherwise there is no
/// boundary, and the call's writes are refused with that cause
/// ([`ScopeError::NoServerRoot`]).
fn write_boundary(scope: Option<&Path>, base: Option<&Path>) -> Result<PathBuf, ScopeError> {
    match scope {
        Some(scope) if scope.is_absolute() => Ok(scope.to_path_buf()),
        Some(scope) => anchor_path(scope, Some(require_root(base)?), "scope"),
        None => require_root(base).map(Path::to_path_buf),
    }
}

/// `path` by its names alone, as Windows reads it: `.` is dropped, and `..`
/// takes back the name before it. At a root there is none to take back, so
/// `..` is dropped there; at the start of a relative path it stays, as
/// `../foo.rs` is not `foo.rs`.
fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let mut is_absolute = false;
    // Count of `Normal` segments currently on the stack. Lets us decide
    // in O(1) whether `..` can pop something real (vs. needing to be
    // preserved as an unresolved `..` in a relative path).
    let mut normal_count: usize = 0;
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => {
                is_absolute = true;
                out.push(component.as_os_str());
            }
            Component::Normal(_) => {
                out.push(component.as_os_str());
                normal_count += 1;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if normal_count > 0 {
                    out.pop();
                    normal_count -= 1;
                } else if !is_absolute {
                    // Preserve unresolved `..` in relative paths.
                    out.push("..");
                }
                // Absolute path with `..` at root → no-op.
            }
        }
    }
    out
}

/// Walk up from `path` to the nearest directory containing a `.git` entry
/// (a directory for a normal clone, a file for a linked worktree's gitdir
/// pointer). Returns the containing directory, or `None` if none is found.
fn find_git_root(path: &Path) -> Option<PathBuf> {
    let start = if path.is_file() {
        path.parent()?.to_path_buf()
    } else {
        path.to_path_buf()
    };
    let mut dir = canonical::path(&start).unwrap_or(start);
    loop {
        if dir.join(".git").exists() {
            return Some(dir);
        }
        dir = dir.parent()?.to_path_buf();
    }
}

/// A write that landed in another git worktree than the server's root.
#[derive(Debug)]
pub(super) struct Crossed {
    pub(super) path: PathBuf,
    /// The root of the worktree it landed in.
    pub(super) root: PathBuf,
    /// The root of the server's.
    pub(super) server_root: PathBuf,
}

/// The worktree a write at `path`, given as `given`, crossed into. Only a
/// relative path with no `root` can land somewhere the caller did not name.
/// Called once the write has landed, so `path` exists.
pub(super) fn crossed(given: &str, path: &Path, call: &Call) -> Option<Crossed> {
    if Path::new(given).is_absolute() {
        return None;
    }
    crossed_worktree(path, call.server_root.as_deref()?)
}

/// `None` when either path is outside any git worktree.
fn crossed_worktree(path: &Path, server_root: &Path) -> Option<Crossed> {
    let path = canonical::path(path).ok()?;
    let root = find_git_root(&path)?;
    let server_root = find_git_root(server_root)?;
    (root != server_root).then_some(Crossed {
        path,
        root,
        server_root,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The boundary as a value, one row of #409's table per assertion.
    #[test]
    fn write_boundary_rows() {
        let scope = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        let (scope, base) = (scope.path(), base.path());
        let src = Path::new("src");
        // An absolute scope is used as given, with or without a base.
        assert_eq!(
            write_boundary(Some(scope), Some(base)),
            Ok(scope.to_path_buf())
        );
        assert_eq!(write_boundary(Some(scope), None), Ok(scope.to_path_buf()));
        // A relative scope is anchored under the base.
        assert_eq!(write_boundary(Some(src), Some(base)), Ok(base.join("src")));
        // With no base it is refused for that cause, as every tool refuses
        // a call that needs a root the server does not have.
        assert_eq!(
            write_boundary(Some(src), None),
            Err(ScopeError::NoServerRoot)
        );
        // Without a scope the boundary is the base, and with no base there is none.
        assert_eq!(write_boundary(None, Some(base)), Ok(base.to_path_buf()));
        assert_eq!(write_boundary(None, None), Err(ScopeError::NoServerRoot));
    }

    #[test]
    fn cross_worktree_warning_fires_for_different_git_roots() {
        // Two fake worktrees (each with a .git dir): write path git root differs
        // from the server root's git root.
        let server_wt = tempfile::tempdir().unwrap();
        let write_wt = tempfile::tempdir().unwrap();
        std::fs::create_dir(server_wt.path().join(".git")).unwrap();
        std::fs::create_dir(write_wt.path().join(".git")).unwrap();

        let target = write_wt.path().join("target.txt");
        // target doesn't exist yet, so canonicalize fails → None.
        assert!(
            crossed_worktree(&target, server_wt.path()).is_none(),
            "no warning before the file is written (canonicalize fails)"
        );
        std::fs::write(&target, "x").unwrap();
        let warn = crossed_worktree(&target, server_wt.path());
        assert!(
            warn.is_some(),
            "cross-worktree warning must fire when write and server root are in different git roots"
        );
        assert_eq!(
            warn.unwrap().root,
            canonical::path(write_wt.path()).unwrap()
        );
    }

    #[test]
    fn cross_worktree_warning_no_false_positive_for_same_root() {
        // Both paths under the same git root — no warning.
        let wt = tempfile::tempdir().unwrap();
        std::fs::create_dir(wt.path().join(".git")).unwrap();
        let subdir = wt.path().join("subdir");
        std::fs::create_dir(&subdir).unwrap();
        let target = subdir.join("file.txt");
        std::fs::write(&target, "x").unwrap();

        assert!(
            crossed_worktree(&target, wt.path()).is_none(),
            "no cross-worktree warning for a write within the same git root"
        );
    }

    #[test]
    fn cross_worktree_warning_fires_for_git_file_worktree() {
        // A linked worktree has a `.git` FILE (gitdir pointer), not a directory.
        // find_git_root uses `.exists()`, which is true for files too — confirm.
        let server_wt = tempfile::tempdir().unwrap();
        let write_wt = tempfile::tempdir().unwrap();
        std::fs::create_dir(server_wt.path().join(".git")).unwrap();
        std::fs::write(
            write_wt.path().join(".git"),
            "gitdir: /some/other/.git/worktrees/issue-foo\n",
        )
        .unwrap();

        let target = write_wt.path().join("target.txt");
        std::fs::write(&target, "x").unwrap();

        let warn = crossed_worktree(&target, server_wt.path());
        assert!(
            warn.is_some(),
            "cross-worktree warning must fire for a .git-file linked worktree"
        );
        assert_eq!(
            warn.unwrap().root,
            canonical::path(write_wt.path()).unwrap()
        );
    }

    #[test]
    fn hash_mode_cross_worktree_warning_fires() {
        let wt1 = tempfile::tempdir().unwrap();
        let wt2 = tempfile::tempdir().unwrap();
        std::fs::create_dir(wt1.path().join(".git")).unwrap();
        std::fs::create_dir(wt2.path().join(".git")).unwrap();

        let target = wt2.path().join("file.rs");
        std::fs::write(&target, "x\n").unwrap();

        let warn = crossed_worktree(&target, wt1.path());
        assert!(
            warn.is_some(),
            "hash-mode cross-worktree warning must fire when write lands in a different git root"
        );
        let crossed = warn.unwrap();
        assert_eq!(crossed.path, canonical::path(&target).unwrap());
        assert_eq!(crossed.root, canonical::path(wt2.path()).unwrap());
        assert_eq!(crossed.server_root, canonical::path(wt1.path()).unwrap());
    }

    #[test]
    fn hash_mode_no_warning_for_in_tree_write() {
        // hash-mode write within the same git root as the server root → no warning.
        let wt = tempfile::tempdir().unwrap();
        std::fs::create_dir(wt.path().join(".git")).unwrap();
        let target = wt.path().join("inplace.rs");
        std::fs::write(&target, "x\n").unwrap();

        assert!(
            crossed_worktree(&target, wt.path()).is_none(),
            "no cross-worktree warning expected for an in-tree hash-mode write"
        );
    }

    /// For each of a call's entries, given as `names` in one folder where
    /// nothing is there yet, the one it is refused for repeating.
    fn repeats(names: &[&OsStr]) -> Vec<Option<usize>> {
        let dir = tempfile::tempdir().unwrap();
        let boundary = Boundary::of(Some(dir.path()), None);
        let paths: Vec<PathBuf> = names.iter().map(|name| dir.path().join(name)).collect();
        let entries: Vec<_> = paths
            .iter()
            .map(|path| {
                Ok(Entry {
                    path: path.clone(),
                    given: String::new(),
                    op: Err(String::new()),
                })
            })
            .collect();
        let named = Named::by(&entries);
        let other =
            |(i, path): (usize, &PathBuf)| match named.once(i, boundary.admit(path).unwrap()) {
                Ok(_) => None,
                Err(WriteError::Repeats { index, .. }) => Some(index),
                Err(error) => panic!("{error:?}"),
            };
        paths.iter().enumerate().map(other).collect()
    }

    #[test]
    fn every_entry_of_a_repeated_file_is_refused_the_first_too() {
        let names = ["a.rs", "b.rs", "./a.rs", "gone/../a.rs"].map(OsStr::new);
        assert_eq!(repeats(&names), [Some(2), None, Some(0), Some(0)]);
    }

    #[test]
    fn names_that_lead_to_two_missing_files_are_no_repeat() {
        for pair in [["a.rs", "b.rs"], ["gone/../a.rs", "gone/a.rs"]] {
            assert_eq!(repeats(&pair.map(OsStr::new)), [None, None], "{pair:?}");
        }
    }

    /// The disk is not asked, as no file is there yet to show its case.
    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn a_missing_file_in_another_case_is_a_repeat() {
        let names = ["new.rs", "NEW.RS"].map(OsStr::new);
        assert_eq!(repeats(&names), [Some(1), Some(0)]);
    }

    /// Two names that differ only in bytes that are not UTF-8 are two files.
    #[cfg(unix)]
    #[test]
    fn names_that_are_not_utf8_are_told_apart_by_their_bytes() {
        use std::os::unix::ffi::OsStrExt as _;
        let names = [b"a\xfe.rs", b"a\xff.rs"].map(|name| OsStr::from_bytes(name));
        assert_eq!(repeats(&names), [None, None]);
    }

    #[test]
    fn lexical_normalize_strips_curdir() {
        assert_eq!(
            lexical_normalize(Path::new("./foo.rs")),
            PathBuf::from("foo.rs")
        );
        assert_eq!(
            lexical_normalize(Path::new("a/./b/./c.rs")),
            PathBuf::from("a/b/c.rs")
        );
    }

    #[test]
    fn lexical_normalize_pops_on_parentdir() {
        assert_eq!(
            lexical_normalize(Path::new("a/../b.rs")),
            PathBuf::from("b.rs")
        );
        assert_eq!(
            lexical_normalize(Path::new("a/b/../../c.rs")),
            PathBuf::from("c.rs")
        );
    }

    #[test]
    fn lexical_normalize_preserves_absolute() {
        assert_eq!(
            lexical_normalize(Path::new("/abs/./foo.rs")),
            PathBuf::from("/abs/foo.rs")
        );
        assert_eq!(
            lexical_normalize(Path::new("/foo/../bar.rs")),
            PathBuf::from("/bar.rs")
        );
        // `..` at absolute root is a no-op (Linux: /.. == /).
        assert_eq!(lexical_normalize(Path::new("/..")), PathBuf::from("/"));
    }

    /// `../foo.rs` and `foo.rs` refer to DIFFERENT files (one in parent
    /// dir, one in cwd). The dedup must NOT collide them. Tests the
    /// fix to v1 of `lexical_normalize` which mistakenly popped at empty
    /// stack and collapsed `../foo.rs` → `foo.rs`.
    #[test]
    fn lexical_normalize_preserves_unresolved_parentdir() {
        assert_eq!(
            lexical_normalize(Path::new("../foo.rs")),
            PathBuf::from("../foo.rs")
        );
        // Multi-level: foo/bar/../../../baz.rs → ../baz.rs
        // (foo → +foo, bar → +bar, .. → pop bar, .. → pop foo, .. → push .., baz.rs → +baz.rs)
        assert_eq!(
            lexical_normalize(Path::new("foo/bar/../../../baz.rs")),
            PathBuf::from("../baz.rs")
        );
    }
}

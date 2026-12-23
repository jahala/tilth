//! Where a write may land, and whether it landed in another worktree.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use tilth_core::{canonical, shown};

use crate::scope::{anchor_path, require_root};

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
                .and_then(|dir| canonical::path(&dir).map_err(|e| e.to_string())),
            by_scope: scope.is_some(),
        }
    }

    /// The directory, or why there is none.
    pub(super) fn dir(&self) -> Result<&Path, &String> {
        self.dir.as_deref()
    }

    /// The boundary's directory when `path` lands inside it, else why the
    /// write is refused. A path that does not exist yet is judged by the
    /// nearest folder above it that does, so the answer can change when
    /// another file of the call is written.
    pub(super) fn admit(&self, path: &Path) -> Result<&Path, String> {
        let dir = self
            .dir
            .as_deref()
            .map_err(|e| format!("scope unresolvable ({e}); refusing write"))?;
        if path_within_scope(path, dir) {
            return Ok(dir);
        }
        // The parameter that moves the boundary.
        let widen = if self.by_scope {
            "pass a scope that contains this path"
        } else {
            "pass root: <dir containing this path> to write outside it"
        };
        Err(format!(
            "refusing write outside scope ({}); {widen}",
            shown::path(dir)
        ))
    }
}

/// Returns true if `path` resolves under `scope` (canonical path containment).
/// For paths that don't yet exist, canonicalize the nearest existing ancestor
/// and append the remaining components.
fn path_within_scope(path: &Path, scope: &Path) -> bool {
    let Ok(scope_canon) = canonical::path(scope) else {
        return false;
    };
    let mut cursor: PathBuf = if path.is_absolute() {
        path.to_path_buf()
    } else {
        scope_canon.join(path)
    };
    let mut tail: Vec<OsString> = Vec::new();
    let resolved = loop {
        if let Ok(p) = canonical::path(&cursor) {
            break p;
        }
        match (cursor.file_name(), cursor.parent()) {
            (Some(name), Some(parent)) => {
                tail.push(name.to_os_string());
                cursor = parent.to_path_buf();
            }
            _ => return false,
        }
    };
    let mut full = resolved;
    for component in tail.into_iter().rev() {
        full.push(component);
    }
    full.starts_with(&scope_canon)
}

/// The directory every write of a call must land inside, given the call's
/// `scope` and its `base`: the call's `root`, else the server's root.
///
/// An explicit `scope` sets it, a relative one anchored under `base` the way
/// every tool anchors a scope (`anchor_path`). Without a `scope` it is `base`:
/// `root` names the caller's checkout, and the server's root in its place
/// would refuse every write there when the server runs for another directory.
/// With no `base`, an absolute `scope` still sets it; otherwise there is no
/// boundary, and the call's writes are refused with that cause ([`NO_ROOT`]).
///
/// [`NO_ROOT`]: crate::scope::NO_ROOT
fn write_boundary(scope: Option<&Path>, base: Option<&Path>) -> Result<PathBuf, String> {
    match scope {
        Some(scope) if scope.is_absolute() => Ok(scope.to_path_buf()),
        Some(scope) => anchor_path(scope, Some(require_root(base)?), "scope"),
        None => require_root(base).map(Path::to_path_buf),
    }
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

/// Build a cross-worktree warning string. Called when a relative path write
/// (no `root` argument) resolves into a different git worktree than the
/// server's root. Returns `None` when no warning is needed.
pub(super) fn cross_worktree_warning(path: &Path, server_root: &Path) -> Option<String> {
    // Callers pass only paths a write landed at. Only warn for those that
    // resolve into a git repo.
    let resolved = canonical::path(path).ok()?;
    let write_root = find_git_root(&resolved)?;
    let server_git_root = find_git_root(server_root)?;
    if write_root == server_git_root {
        return None;
    }
    Some(format!(
        "\n⚠️  cross-worktree write: resolved path is {} (git root: {}), \
         server root's git root: {}. Pass `root` or use an absolute path to \
         make the target explicit.",
        shown::path(&resolved),
        shown::path(&write_root),
        shown::path(&server_git_root),
    ))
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
            Err(crate::scope::NO_ROOT.to_string())
        );
        // Without a scope the boundary is the base, and with no base there is none.
        assert_eq!(write_boundary(None, Some(base)), Ok(base.to_path_buf()));
        assert_eq!(
            write_boundary(None, None),
            Err(crate::scope::NO_ROOT.to_string())
        );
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
            cross_worktree_warning(&target, server_wt.path()).is_none(),
            "no warning before the file is written (canonicalize fails)"
        );
        std::fs::write(&target, "x").unwrap();
        let warn = cross_worktree_warning(&target, server_wt.path());
        assert!(
            warn.is_some(),
            "cross-worktree warning must fire when write and server root are in different git roots"
        );
        assert!(
            warn.unwrap().contains("cross-worktree"),
            "warning must mention cross-worktree"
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
            cross_worktree_warning(&target, wt.path()).is_none(),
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

        let warn = cross_worktree_warning(&target, server_wt.path());
        assert!(
            warn.is_some(),
            "cross-worktree warning must fire for a .git-file linked worktree"
        );
        assert!(
            warn.unwrap().contains("cross-worktree"),
            "warning must mention cross-worktree"
        );
    }

    #[test]
    fn hash_mode_cross_worktree_warning_fires() {
        // The hash-mode branch calls cross_worktree_warning over the tracked
        // relative paths. Exercise the helper directly (triggering it through
        // tool_write needs a relative path that traverses git roots, which is
        // environment-dependent).
        let wt1 = tempfile::tempdir().unwrap();
        let wt2 = tempfile::tempdir().unwrap();
        std::fs::create_dir(wt1.path().join(".git")).unwrap();
        std::fs::create_dir(wt2.path().join(".git")).unwrap();

        let target = wt2.path().join("file.rs");
        std::fs::write(&target, "x\n").unwrap();

        let warn = cross_worktree_warning(&target, wt1.path());
        assert!(
            warn.is_some(),
            "hash-mode cross-worktree warning must fire when write lands in a different git root"
        );
        let warn_str = warn.unwrap();
        assert!(
            warn_str.contains("cross-worktree write"),
            "warning text must mention cross-worktree write: {warn_str}"
        );
        assert!(
            warn_str.contains("Pass `root`"),
            "warning must suggest passing root: {warn_str}"
        );
    }

    #[test]
    fn hash_mode_no_warning_for_in_tree_write() {
        // hash-mode write within the same git root as the server root → no warning.
        let wt = tempfile::tempdir().unwrap();
        std::fs::create_dir(wt.path().join(".git")).unwrap();
        let target = wt.path().join("inplace.rs");
        std::fs::write(&target, "x\n").unwrap();

        assert!(
            cross_worktree_warning(&target, wt.path()).is_none(),
            "no cross-worktree warning expected for an in-tree hash-mode write"
        );
    }
}

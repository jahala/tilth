//! Where a call looks: its `scope` resolved to a [`Scope`], one rule per door.
//!
//! - The CLI ([`cli`]) resolves `--scope` against its working directory. A
//!   scope that does not exist is refused.
//! - The MCP tools (`mcp`) take no working directory: a relative scope needs
//!   an absolute `root`, and no scope means `root`, else the server's root
//!   (`default_dir`). A scope that does not exist falls back to `root` with
//!   a [`Fallback`] note, and is refused only when there is no `root` to fall
//!   back to.
//!
//! Both name the directory the caller probably meant (a [`Hint`]).

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::{fmt, fs, io};

use thiserror::Error;
use tilth_core::program::walk::base_walk_builder;
use tilth_core::program::{canonical, shown};
use tilth_core::{Walk, WalkConfig};

use crate::exit::Exit;

/// Why a call's scope, or a path placed the same way, cannot be used.
#[derive(Debug, PartialEq, Eq, Error)]
pub enum ScopeError {
    /// Nothing is at `--scope`.
    #[error("scope \"{}\" is not a valid directory. {hint}", shown::path(scope))]
    Missing { scope: PathBuf, hint: Hint },
    /// Nothing is at an MCP call's `scope`, and the call has no absolute
    /// `root` to search instead.
    #[error(
        "scope \"{}\" is not a valid directory and no absolute root was provided to fall back to. \
         Pass an absolute scope or set \"root\" to an absolute checkout directory. {hint}",
        shown::path(scope)
    )]
    MissingWithoutRoot { scope: PathBuf, hint: Hint },
    /// `--scope` lies in a directory that may not be searched.
    #[error("{} [permission denied]", shown::path(scope))]
    Denied { scope: PathBuf },
    /// The scope is a file where only a directory has a use, which `role`
    /// says.
    #[error(
        "scope \"{}\" is a file: {role}. Set scope to its directory (\"{}\") instead.",
        shown::path(scope),
        shown::path(directory_of(scope))
    )]
    IsFile { scope: PathBuf, role: &'static str },
    /// A glob was given with a scope that is one file, in `dir`.
    #[error(
        "scope \"{}\" is one file, and glob filters the files under a directory scope: \
         drop glob, or set scope to the file's directory (\"{}\").",
        shown::path(file),
        shown::path(dir)
    )]
    GlobInFile { file: PathBuf, dir: PathBuf },
    /// The argument `name` is relative, and the call has no `root` to place
    /// it.
    #[error(
        "relative {name} \"{}\" cannot be resolved: pass an absolute {name}, or set \"root\" \
         to an absolute checkout directory (the server cannot see your shell's cwd).",
        shown::path(path)
    )]
    NoRootFor { name: &'static str, path: PathBuf },
    /// The argument `name` is relative, and so is the `root` to place it.
    #[error(
        "relative {name} \"{}\" cannot be resolved: \"root\" is itself relative (\"{}\"). \
         Set \"root\" to an absolute checkout directory (the server cannot see your shell's cwd).",
        shown::path(path),
        shown::path(root)
    )]
    RelativeRoot {
        name: &'static str,
        path: PathBuf,
        root: PathBuf,
    },
    /// The call needs the server's root, and the server has none.
    #[error(
        "the server has no project root: the directory it was launched in \
         cannot be read, and no --scope or client root was given. Pass an absolute path or scope, \
         or set \"root\" to an absolute checkout directory."
    )]
    NoServerRoot,
    /// The call names no folder, and the server's root is one that is used
    /// only when it is named.
    #[error(
        "the call names no folder, and the server's root is \"{}\", {wide}, which is used only \
         when a call names it. Set \"root\" to an absolute checkout directory.",
        shown::path(dir)
    )]
    WideServerRoot { dir: PathBuf, wide: Wide },
}

impl ScopeError {
    #[must_use]
    pub fn exit(&self) -> Exit {
        match self {
            Self::NoServerRoot => Exit::Failed,
            Self::Missing { .. } | Self::MissingWithoutRoot { .. } => Exit::Missing,
            Self::IsFile { .. }
            | Self::GlobInFile { .. }
            | Self::NoRootFor { .. }
            | Self::RelativeRoot { .. }
            | Self::WideServerRoot { .. } => Exit::Refused,
            Self::Denied { .. } => Exit::Denied,
        }
    }

    /// Why nothing is found at `resolved`, which the command line names as
    /// `raw`. A close name is looked for as `walk` says, in the caller's
    /// working directory `cwd`.
    pub(crate) fn nothing_at(raw: &Path, resolved: &Path, cwd: &Path, walk: WalkConfig) -> Self {
        let scope = raw.to_path_buf();
        if is_denied(resolved) {
            return Self::Denied { scope };
        }
        let hint = missing_scope_hint(raw, resolved, cwd, walk);
        Self::Missing { scope, hint }
    }
}

/// What the caller of a scope that does not exist probably meant. It prints
/// as a sentence, or as nothing.
#[derive(Debug, PartialEq, Eq)]
pub enum Hint {
    /// Existing directories whose name is close to the scope's.
    Similar(Vec<PathBuf>),
    /// No name is close; the nearest directory above the scope that exists.
    Nearest(PathBuf),
    /// The scope ends in no name, or no directory above it exists.
    Unknown,
}

impl fmt::Display for Hint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Similar(dirs) => {
                let named: Vec<String> = dirs
                    .iter()
                    .map(|dir| format!("\"{}\"", shown::path(dir)))
                    .collect();
                write!(f, "Did you mean {}?", named.join(" or "))
            }
            Self::Nearest(dir) => write!(
                f,
                "The nearest existing directory is \"{}\".",
                shown::path(dir)
            ),
            Self::Unknown => Ok(()),
        }
    }
}

/// What makes a folder hold every project, and so be none itself. A desktop
/// host often starts tilth in one, so tilth looks through it only when it is
/// named.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wide {
    /// `/`, or the top of a Windows drive or share.
    FileSystemRoot,
    /// The user's home folder.
    Home,
}

impl Wide {
    /// What makes `dir` too wide, if anything does. `dir` and `home` are
    /// canonical.
    fn of(dir: &Path, home: Option<&Path>) -> Option<Self> {
        if dir.parent().is_none() {
            Some(Self::FileSystemRoot)
        } else if home == Some(dir) {
            Some(Self::Home)
        } else {
            None
        }
    }
}

impl fmt::Display for Wide {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::FileSystemRoot => "the root of the file system",
            Self::Home => "the home folder",
        })
    }
}

/// The user's home folder, canonical.
pub(crate) fn home() -> Option<PathBuf> {
    home::home_dir().and_then(|home| canonical::path(&home).ok())
}

/// The MCP server's root: what a call without a `root` starts from.
#[derive(Clone, Debug)]
pub(crate) struct ServerRoot {
    dir: PathBuf,
    /// Set when the folder is too wide to look through and nobody named it.
    wide: Option<Wide>,
}

impl ServerRoot {
    /// The folder the user names with `--scope`, however wide.
    pub(crate) fn named(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            wide: None,
        }
    }

    /// A folder the server was started in or its client offers. `home` is
    /// canonical.
    pub(crate) fn found(dir: PathBuf, home: Option<&Path>) -> Self {
        let wide = canonical::path(&dir).map_or(None, |dir| Wide::of(&dir, home));
        Self { dir, wide }
    }

    /// The folder, to place a path in or bound a write by. A tool that looks
    /// through it asks [`default_dir`].
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    pub(crate) const fn wide(&self) -> Option<Wide> {
        self.wide
    }
}

/// Whether the system refuses to say what is at `path`, as it does below a
/// directory that may not be searched.
pub(crate) fn is_denied(path: &Path) -> bool {
    fs::metadata(path).is_err_and(|e| e.kind() == io::ErrorKind::PermissionDenied)
}

/// The directory that holds the file at `path`: `.` for a bare name.
fn directory_of(path: &Path) -> &Path {
    path.parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// What a resolved `scope` names: a directory, or one file. One rule for
/// the MCP tools and the CLI.
///
/// Scope only ever narrows. A file there used to be refused, so an agent
/// that named the one file it meant paid a failed call first (#515), and
/// before that it widened the search to the whole root (#195).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    /// Every file under the directory.
    Dir(PathBuf),
    /// That one file.
    File(PathBuf),
}

impl Scope {
    /// What `path` names on disk, or `None` when it is neither a directory
    /// nor a file: callers decide how to treat a scope that does not exist.
    #[must_use]
    pub fn at(path: &Path) -> Option<Self> {
        if path.is_dir() {
            Some(Self::Dir(path.to_path_buf()))
        } else if path.is_file() {
            Some(Self::File(path.to_path_buf()))
        } else {
            None
        }
    }

    /// The directory answers show paths relative to: the scope itself, or
    /// the file's directory.
    #[must_use]
    pub fn dir(&self) -> &Path {
        match self {
            Self::Dir(dir) => dir,
            // A file always has a parent; only `/` has none.
            Self::File(file) => file.parent().unwrap_or(file),
        }
    }

    /// The walk this scope covers, narrowed by `glob`.
    ///
    /// A glob filters the files under a directory. Under one file it could
    /// only repeat the file or hide it and answer "0 matches", which reads
    /// as a real result, so a non-empty glob with a file is refused.
    pub fn walk<'a>(
        &'a self,
        glob: Option<&'a str>,
        config: WalkConfig<'a>,
    ) -> Result<Walk<'a>, ScopeError> {
        match self {
            Self::File(file) if glob.is_some_and(|g| !g.is_empty()) => {
                Err(ScopeError::GlobInFile {
                    file: file.clone(),
                    dir: self.dir().to_path_buf(),
                })
            }
            _ => Ok(Walk {
                glob,
                ..self.walk_all(config)
            }),
        }
    }

    /// The walk over every file this scope covers.
    #[must_use]
    pub fn walk_all<'a>(&'a self, config: WalkConfig<'a>) -> Walk<'a> {
        let walk = Walk::new(self.dir(), config);
        match self {
            Self::Dir(_) => walk,
            Self::File(file) => Walk {
                file: Some(file),
                ..walk
            },
        }
    }

    /// The directory this scope names, for a caller that takes only a
    /// directory; a file is refused. `raw` is the scope as the caller wrote
    /// it, so the suggested directory stays in the caller's frame (a
    /// relative scope keeps resolving under the same `root`). `role` says
    /// what the directory is for in that caller.
    pub fn into_dir(self, raw: &Path, role: &'static str) -> Result<PathBuf, ScopeError> {
        match self {
            Self::Dir(dir) => Ok(dir),
            Self::File(_) => Err(ScopeError::IsFile {
                scope: raw.to_path_buf(),
                role,
            }),
        }
    }
}

/// The CLI's rule: `--scope` canonicalized into the directory or file it
/// names. A path that does not exist is refused, with the close existing
/// directories named. It used to walk nothing and answer "0 matches" with
/// exit 0, which read as a real result. The hint's scan walks with `walk`,
/// the settings the search would use.
pub fn cli(raw: &Path, walk: WalkConfig) -> Result<Scope, ScopeError> {
    let path = canonical::path(raw).unwrap_or_else(|_| raw.to_path_buf());
    Scope::at(&path).ok_or_else(|| ScopeError::nothing_at(raw, &path, Path::new("."), walk))
}

/// The MCP tools' rule: a call's `scope`, placed by its `root`
/// ([`anchor_path`]), with the note to open the answer with when the call
/// fell back to `root`.
///
/// When `scope` is absent, the scope is `root` when it is absolute: it is
/// the caller's checkout, and searching the server's root instead answered
/// from the wrong tree in worktree setups. Otherwise it is `server_root`,
/// the project the server was started for ([`default_dir`]). A bare
/// repo-wide search (no `scope`, no `root`) must keep working: that is the
/// default flow of every session.
///
/// A file resolves to [`Scope::File`]; each tool decides what a file means
/// to it. A file never falls back to `root`: that widened a narrowing
/// argument to the whole checkout.
///
/// `walk` is the call's walk settings; the hint for a missing scope scans
/// with them, so it names only directories the search would visit.
pub(crate) fn mcp(
    scope: Option<&str>,
    root: Option<&Path>,
    server_root: Option<&ServerRoot>,
    walk: WalkConfig,
) -> Result<(Scope, Option<Fallback>), ScopeError> {
    let absolute_root = root.filter(|r| r.is_absolute());
    let Some(raw) = scope else {
        let scope = absolute_root.map_or_else(|| default_dir(server_root), Ok)?;
        return Ok((Scope::Dir(scope.to_path_buf()), None));
    };
    let raw = Path::new(raw);

    let anchored = anchor_path(raw, root, "scope")?;
    let resolved = canonical::path(&anchored).unwrap_or(anchored);
    if let Some(scope) = Scope::at(&resolved) {
        return Ok((scope, None));
    }
    // The scope does not exist at all, usually a typo. Falling back to root
    // with a warning is a deliberate choice for weaker models, which often
    // pass invalid directory paths (added in v0.5.0).
    //
    // The server's root is no fallback: it may be another checkout than
    // the caller's. Use `root` when available (that IS the caller's
    // checkout); error when there is no safe anchor.
    //
    // With no project at all, "/" lets the hint scan inside a checkout
    // only.
    let project = absolute_root
        .or_else(|| server_root.map(ServerRoot::dir))
        .unwrap_or_else(|| Path::new("/"));
    let hint = missing_scope_hint(raw, &resolved, project, walk);
    let Some(root) = absolute_root else {
        return Err(ScopeError::MissingWithoutRoot {
            scope: raw.to_path_buf(),
            hint,
        });
    };
    Ok((
        Scope::Dir(root.to_path_buf()),
        Some(Fallback {
            scope: raw.to_path_buf(),
            hint,
        }),
    ))
}

/// An MCP call's `scope` did not exist, so the call searched its `root`.
/// It prints as the lines its answer opens with.
#[derive(Debug, PartialEq, Eq)]
pub struct Fallback {
    /// The scope as the caller wrote it.
    scope: PathBuf,
    hint: Hint,
}

impl fmt::Display for Fallback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "scope \"{}\" is not a valid directory, searching the root/checkout directory instead. {}\n\n",
            shown::path(&self.scope),
            self.hint
        )
    }
}

/// Anchor a caller-supplied path/scope under the absolute-path discipline:
/// the server cannot see the caller's live directory, so a relative path is
/// only resolvable when an absolute `root` is supplied to anchor it.
///
/// - **Absolute** path → used as-is (`root` ignored).
/// - **Relative** path + **absolute** `root` → joined under `root`.
/// - **Relative** path + **relative** `root` → `Err` (a relative root
///   reintroduces the cwd hazard it was meant to remove).
/// - **Relative** path + **no** `root` → `Err`.
///
/// `name` names the offending argument in the error (e.g. `path` / `scope`).
pub(crate) fn anchor_path(
    raw: &Path,
    root: Option<&Path>,
    name: &'static str,
) -> Result<PathBuf, ScopeError> {
    if raw.is_absolute() {
        return Ok(raw.to_path_buf());
    }
    match root {
        Some(r) if r.is_absolute() => Ok(r.join(raw)),
        Some(root) => Err(ScopeError::RelativeRoot {
            name,
            path: raw.to_path_buf(),
            root: root.to_path_buf(),
        }),
        None => Err(ScopeError::NoRootFor {
            name,
            path: raw.to_path_buf(),
        }),
    }
}

/// The folder a tool works in for a call that names none: the server's root,
/// unless it is too wide to look through unasked.
pub(crate) fn default_dir(server_root: Option<&ServerRoot>) -> Result<&Path, ScopeError> {
    let root = server_root.ok_or(ScopeError::NoServerRoot)?;
    root.wide.map_or(Ok(&root.dir), |wide| {
        Err(ScopeError::WideServerRoot {
            dir: root.dir.clone(),
            wide,
        })
    })
}

/// `server_root`, or the one refusal of a call that needs it when there is
/// none.
pub(crate) fn require_root(server_root: Option<&Path>) -> Result<&Path, ScopeError> {
    server_root.ok_or(ScopeError::NoServerRoot)
}

/// Is `dir` inside a checkout: at or below a directory that holds `.git`
/// or a package manifest, and that is not too [`Wide`] to be a project?
/// `dir` and `home` are canonical.
pub(crate) fn in_a_checkout(dir: &Path, home: Option<&Path>) -> bool {
    let bounds = |d: &Path| Wide::of(d, home).is_none();
    dir.ancestors()
        .any(|d| bounds(d) && d.join(".git").exists())
        || tilth_core::program::lang::package_root(dir).is_some_and(bounds)
}

/// A hint for a `scope` that is not an existing directory, usually a typo.
/// One rule for the CLI, which refuses the scope, and the MCP tools, which
/// warn and fall back to `root`.
///
/// `raw` is the scope as the caller wrote it and `resolved` the path that
/// was checked. The hint names up to three existing directories whose
/// name is close to the scope's last component,
/// found under the nearest existing parent and up to three levels below it,
/// so `src/serach` suggests `src/search` and `read` suggests `src/read`.
/// Candidates come from the walk every search runs, with `walk`'s gitignore
/// setting, so the hint never names a directory a search would skip.
/// With nothing close, it names that nearest existing parent. Suggested
/// paths stay in the caller's frame: a relative scope gets relative paths.
/// The scan runs only when that parent lies inside `project` (the CLI's
/// working directory, or the MCP call's root) or inside a checkout, and
/// neither is the filesystem root or the home directory; anywhere else, the
/// hint names the parent alone.
fn missing_scope_hint(raw: &Path, resolved: &Path, project: &Path, walk: WalkConfig) -> Hint {
    scope_hint(raw, resolved, project, home().as_deref(), walk)
}

/// [`missing_scope_hint`] with the home directory given, canonical.
fn scope_hint(
    raw: &Path,
    resolved: &Path,
    project: &Path,
    home: Option<&Path>,
    walk: WalkConfig,
) -> Hint {
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: an edit distance needs text; the path prints through `shown::path`"
    )]
    let Some(wanted) = resolved
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
    else {
        return Hint::Unknown;
    };
    // A relative path's last parent is "", which names the current directory.
    let dir_or_cwd = |p: &Path| -> PathBuf {
        if p.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            p.to_path_buf()
        }
    };
    let mut base = resolved;
    let mut raw_base = raw;
    while !dir_or_cwd(base).is_dir() {
        let (Some(parent), Some(raw_parent)) = (base.parent(), raw_base.parent()) else {
            return Hint::Unknown;
        };
        base = parent;
        raw_base = raw_parent;
    }
    let base = dir_or_cwd(base);

    // Scan for close names only inside a project: the caller's own, or the
    // checkout the scope points into. Anywhere else the nearest parent can
    // be `/` or a mount point, where listing directories is slow or, on a
    // stale network mount, blocks. Those that hold every project do not count.
    let in_project = canonical::path(&base).is_ok_and(|base| {
        canonical::path(project)
            .is_ok_and(|project| Wide::of(&project, home).is_none() && base.starts_with(project))
            || in_a_checkout(&base, home)
    });
    let close = if in_project {
        close_directories(&base, &wanted, walk)
    } else {
        Vec::new()
    };
    if close.is_empty() {
        return Hint::Nearest(dir_or_cwd(raw_base));
    }
    Hint::Similar(close.iter().map(|rel| raw_base.join(rel)).collect())
}

/// Directories under `base` (relative to it) whose name is within a small
/// edit distance of `wanted`, one edit per three characters and at least
/// one, closest and shallowest first. The walk is the one every search runs
/// (`SKIP_DIRS`, `.tilthignore`, and the gitignore setting in `walk`). It
/// goes three levels down, one level at a time and in file-name order
/// within each, looks at no more than 10,000 entries, and returns at most
/// three names. A tree too large to scan whole still has its shallow
/// directories seen.
fn close_directories(base: &Path, wanted: &str, walk: WalkConfig) -> Vec<PathBuf> {
    /// Entries looked at, files included, before the scan gives up: the
    /// hint runs on an error path and must stay cheap on a huge tree.
    const MAX_ENTRIES: usize = 10_000;
    close_directories_within(base, wanted, walk, MAX_ENTRIES)
}

/// [`close_directories`], looking at no more than `max_entries` entries.
fn close_directories_within(
    base: &Path,
    wanted: &str,
    walk: WalkConfig,
    max_entries: usize,
) -> Vec<PathBuf> {
    /// Candidates sit one to three levels below `base`.
    const MAX_DEPTH: usize = 3;
    let limit = (wanted.chars().count() / 3).max(1);
    let mut found: Vec<(usize, usize, PathBuf)> = Vec::new();
    // One level at a time, shallowest first, so a scan cut short has still
    // seen every directory nearer `base` than the one it stopped in: the
    // walker goes depth-first, and one deep directory early in name order
    // would otherwise use the whole count. A level's walk passes the
    // levels above it again, which the count pays for too.
    let mut left = max_entries;
    for depth in 1..=MAX_DEPTH {
        let mut seen = 0;
        let level = base_walk_builder(base, walk)
            .max_depth(Some(depth))
            // A fixed order, so a scan cut short always sees the same entries.
            .sort_by_file_name(OsStr::cmp)
            .build()
            .flatten()
            .take(left)
            .inspect(|_| seen += 1)
            .filter(|entry| entry.depth() == depth && entry.file_type().is_some_and(|t| t.is_dir()))
            .filter_map(|entry| {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "by design: an edit distance needs text; the path prints through `shown::path`"
                )]
                let name = entry.file_name().to_string_lossy().to_lowercase();
                // Optimal string alignment counts a swapped pair (`scr` for
                // `src`) as one edit, the most common typo in a path.
                let distance = strsim::osa_distance(wanted, &name);
                let rel = entry.path().strip_prefix(base).ok()?;
                (distance <= limit).then(|| (distance, depth, rel.to_path_buf()))
            });
        found.extend(level);
        left = left.saturating_sub(seen);
        if left == 0 {
            break;
        }
    }
    found.sort();
    found.into_iter().take(3).map(|(_, _, p)| p).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory and a file each resolve to what they are; a missing path
    /// resolves to nothing, for the caller to treat.
    #[test]
    fn scope_at_names_a_directory_or_a_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("x.py");
        std::fs::write(&file, "").unwrap();

        assert_eq!(
            Scope::at(dir.path()),
            Some(Scope::Dir(dir.path().to_path_buf()))
        );
        assert_eq!(Scope::at(&file), Some(Scope::File(file.clone())));
        assert_eq!(Scope::at(&dir.path().join("nope")), None);
        assert_eq!(Scope::File(file).dir(), dir.path());
    }

    /// A file scope walks that file, shown relative to its directory; a
    /// directory scope walks the directory. A glob with a file is refused,
    /// and an empty glob is no glob.
    #[test]
    fn scope_walk_narrows_a_file_scope_to_that_file() {
        let dir = Path::new("/p/src");
        let file = dir.join("x.py");
        let config = WalkConfig::default();

        let scope = Scope::Dir(dir.to_path_buf());
        let walk = scope.walk(Some("*.py"), config).unwrap();
        assert_eq!(
            (walk.scope, walk.file, walk.glob),
            (dir, None, Some("*.py"))
        );

        let scope = Scope::File(file.clone());
        let walk = scope.walk(None, config).unwrap();
        assert_eq!((walk.scope, walk.file), (dir, Some(file.as_path())));
        assert_eq!(walk.searched(), file);
        assert!(scope.walk(Some(""), config).is_ok());

        let err = scope.walk(Some("*.py"), config).unwrap_err();
        let dir = dir.to_path_buf();
        assert_eq!(err, ScopeError::GlobInFile { file, dir });
    }

    #[test]
    fn scope_into_dir_refuses_a_file() {
        let dir = PathBuf::from("/p/src");
        assert_eq!(
            Scope::Dir(dir.clone()).into_dir(Path::new("src"), "why"),
            Ok(dir)
        );
        assert_eq!(
            Scope::File(PathBuf::from("/p/src/x.py")).into_dir(Path::new("src/x.py"), "why"),
            Err(ScopeError::IsFile {
                scope: PathBuf::from("src/x.py"),
                role: "why",
            })
        );
    }

    /// Every refusal, made by the function that refuses. A file's directory
    /// stays in the frame the caller wrote the file in, `.` for a bare name.
    #[test]
    fn each_refusal_has_its_words() {
        let dir = dir_tree();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let walk = WalkConfig::default();
        let shown = |below: &str| shown::path(&dir.path().join(below)).to_string();
        let typo = dir.path().join("src/serach");
        let far = dir.path().join("docs/zz\nqq");
        let file = Scope::File(PathBuf::from("/p/src/x.py"));
        let no_anchor = |root| anchor_path(Path::new("x.rs"), root, "path").unwrap_err();
        let rows = [
            (
                cli(&typo, walk).unwrap_err(),
                format!(
                    "scope \"{}\" is not a valid directory. Did you mean \"{}\"?",
                    shown("src/serach"),
                    shown("src/search")
                ),
            ),
            (
                mcp(far.to_str(), None, None, walk).unwrap_err(),
                format!(
                    "scope \"{}\" is not a valid directory and no absolute root was provided to \
                     fall back to. Pass an absolute scope or set \"root\" to an absolute checkout \
                     directory. The nearest existing directory is \"{}\".",
                    shown("docs/zz\nqq"),
                    shown("docs")
                ),
            ),
            (
                file.clone().into_dir(Path::new("x.py"), "why").unwrap_err(),
                "scope \"x.py\" is a file: why. Set scope to its directory (\".\") instead.".into(),
            ),
            (
                file.clone().into_dir(Path::new("src/x.py"), "why").unwrap_err(),
                "scope \"src/x.py\" is a file: why. Set scope to its directory (\"src\") instead."
                    .into(),
            ),
            (
                file.walk(Some("*.py"), walk).unwrap_err(),
                "scope \"/p/src/x.py\" is one file, and glob filters the files under a directory \
                 scope: drop glob, or set scope to the file's directory (\"/p/src\")."
                    .into(),
            ),
            (
                no_anchor(None),
                "relative path \"x.rs\" cannot be resolved: pass an absolute path, or set \"root\" to \
                 an absolute checkout directory (the server cannot see your shell's cwd)."
                    .into(),
            ),
            (
                no_anchor(Some(Path::new("sub"))),
                "relative path \"x.rs\" cannot be resolved: \"root\" is itself relative (\"sub\"). Set \
                 \"root\" to an absolute checkout directory (the server cannot see your shell's cwd)."
                    .into(),
            ),
            (
                require_root(None).unwrap_err(),
                "the server has no project root: the directory it was launched in cannot be read, \
                 and no --scope or client root was given. Pass an absolute path or scope, or set \
                 \"root\" to an absolute checkout directory."
                    .into(),
            ),
            (
                default_dir(Some(&ServerRoot::found("/".into(), None))).unwrap_err(),
                "the call names no folder, and the server's root is \"/\", the root of the file \
                 system, which is used only when a call names it. Set \"root\" to an absolute \
                 checkout directory."
                    .into(),
            ),
        ];
        for (error, words) in rows {
            assert_eq!(error.to_string(), words);
        }
    }

    #[test]
    fn a_hint_with_nothing_to_name_prints_nothing() {
        let hint = missing_scope_hint(
            Path::new(".."),
            Path::new(".."),
            Path::new("."),
            WalkConfig::default(),
        );
        assert_eq!((&hint, hint.to_string()), (&Hint::Unknown, String::new()));
        let dirs = ["a", "b"].map(PathBuf::from).to_vec();
        let said = "Did you mean \"a\" or \"b\"?";
        assert_eq!(Hint::Similar(dirs).to_string(), said);
    }

    /// A checkout with `src/search`, `src/read` and `docs`.
    fn dir_tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        for d in ["src/search", "src/read", "docs"] {
            std::fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        dir
    }

    /// A typo in the last component names the close sibling, in the frame
    /// the caller wrote the scope in.
    #[test]
    fn missing_scope_hint_names_a_close_sibling() {
        let dir = dir_tree();
        let hint = missing_scope_hint(
            Path::new("src/serach"),
            &dir.path().join("src/serach"),
            dir.path(),
            WalkConfig::default(),
        );
        assert_eq!(hint, Hint::Similar(vec!["src/search".into()]));
    }

    /// A directory given without its parent is found deeper in the tree.
    #[test]
    fn missing_scope_hint_finds_the_name_deeper() {
        let dir = dir_tree();
        let hint = missing_scope_hint(
            Path::new("read"),
            &dir.path().join("read"),
            dir.path(),
            WalkConfig::default(),
        );
        assert_eq!(hint, Hint::Similar(vec!["src/read".into()]));
    }

    /// With nothing close, the hint names the nearest directory that exists.
    #[test]
    fn missing_scope_hint_falls_back_to_the_nearest_parent() {
        let dir = dir_tree();
        let raw = dir.path().join("src/zzqqxx/deeper");
        let hint = missing_scope_hint(&raw, &raw, dir.path(), WalkConfig::default());
        assert_eq!(hint, Hint::Nearest(dir.path().join("src")));
    }

    /// The close-name scan stays inside the project. A scope whose nearest
    /// existing parent is above it (`/`, `/Users`, a mount point) used to
    /// list up to 2,000 directories there, and a stale network mount can
    /// block that. Such a hint names the nearest directory and scans nothing.
    #[test]
    fn missing_scope_hint_does_not_scan_above_the_project() {
        let dir = tempfile::tempdir().expect("tempdir");
        for d in ["src/search", "docs"] {
            std::fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        let project = dir.path().join("src");
        let raw = dir.path().join("dosc");
        let hint = missing_scope_hint(&raw, &raw, &project, WalkConfig::default());
        assert_eq!(hint, Hint::Nearest(dir.path().to_path_buf()));
    }

    /// A frame of `/` or the home directory, the usual working directory of
    /// a desktop MCP server, holds every path, so it let the scan run
    /// anywhere. Such a frame grants no scan.
    #[test]
    fn missing_scope_hint_does_not_scan_from_a_frame_of_root_or_home() {
        let dir = dir_tree();
        let raw = dir.path().join("dosc");
        let nearest = Hint::Nearest(dir.path().to_path_buf());
        let home = canonical::path(dir.path()).unwrap();
        let walk = WalkConfig::default();
        assert_eq!(
            missing_scope_hint(&raw, &raw, Path::new("/"), walk),
            nearest
        );
        assert_eq!(
            scope_hint(&raw, &raw, dir.path(), Some(&home), walk),
            nearest
        );
        // A checkout at home is no project either.
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let elsewhere = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            scope_hint(&raw, &raw, elsewhere.path(), Some(&home), walk),
            nearest
        );
    }

    /// An absolute scope into another checkout still gets the close name.
    #[test]
    fn missing_scope_hint_scans_the_checkout_the_scope_points_into() {
        let dir = dir_tree();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let elsewhere = tempfile::tempdir().expect("tempdir");
        let raw = dir.path().join("dosc");
        let hint = missing_scope_hint(&raw, &raw, elsewhere.path(), WalkConfig::default());
        assert_eq!(hint, Hint::Similar(vec![dir.path().join("docs")]));
    }

    /// `.tilthignore` and `SKIP_DIRS` hide a directory from every search, so
    /// the hint must not offer it as a scope either. All three candidates
    /// below are one edit from `node_module`; only the visible one is named.
    #[test]
    fn close_directories_skips_what_the_walker_hides() {
        let dir = tempfile::tempdir().expect("tempdir");
        for d in ["src/node-module", "src/node_modulex", "src/node_modules"] {
            std::fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        std::fs::write(dir.path().join(".tilthignore"), "src/node_modulex/\n").unwrap();
        let close = close_directories(
            &dir.path().join("src"),
            "node_module",
            WalkConfig::default(),
        );
        assert_eq!(close, [PathBuf::from("node-module")]);
    }

    /// A tree with more entries than the scan looks at still gets its
    /// shallow directories named: `aaa`, first in name order, holds more
    /// files than the cap, and `src` beside it is one edit from `srcc`.
    #[test]
    fn close_directories_sees_the_shallow_levels_of_a_tree_over_the_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deep = dir.path().join("aaa/deep");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        for i in 0..40 {
            std::fs::write(deep.join(format!("f{i:02}.txt")), "").unwrap();
        }
        let close = close_directories_within(dir.path(), "srcc", WalkConfig::default(), 20);
        assert_eq!(close, [PathBuf::from("src")]);
    }

    /// A directory `.gitignore` hides is a candidate only while the walk
    /// ignores gitignore files, as it is for a search.
    #[test]
    fn close_directories_follows_the_gitignore_setting() {
        let dir = tempfile::tempdir().expect("tempdir");
        for d in [".git", "src/node-module", "src/node_modulex"] {
            std::fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        std::fs::write(dir.path().join(".gitignore"), "src/node_modulex/\n").unwrap();
        for (respect_gitignore, want) in [
            (false, &["node-module", "node_modulex"][..]),
            (true, &["node-module"][..]),
        ] {
            let walk = WalkConfig {
                respect_gitignore,
                ..WalkConfig::default()
            };
            let close = close_directories(&dir.path().join("src"), "node_module", walk);
            let want: Vec<PathBuf> = want.iter().map(PathBuf::from).collect();
            assert_eq!(close, want, "respect_gitignore={respect_gitignore}");
        }
    }

    /// A mistyped `--scope` used to search nothing and print "0 matches"
    /// with exit 0. It is a usage error that names the close directory.
    #[test]
    fn cli_refuses_a_missing_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("binding")).unwrap();
        // A checkout: the hint scans for close names only inside one.
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let scope = dir.path().join("bindng");
        assert_eq!(
            cli(&scope, WalkConfig::default()),
            Err(ScopeError::Missing {
                scope,
                hint: Hint::Similar(vec![dir.path().join("binding")]),
            })
        );
    }

    /// #515: `--scope <file>` names that file, as on the MCP tools; each
    /// mode decides what a file means to it.
    #[test]
    fn cli_names_a_directory_or_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let canonical = canonical::path(dir.path()).unwrap();
        let file = dir.path().join("x.py");
        std::fs::write(&file, "").unwrap();
        assert_eq!(
            cli(&file, WalkConfig::default()),
            Ok(Scope::File(canonical.join("x.py")))
        );
        assert_eq!(
            cli(dir.path(), WalkConfig::default()),
            Ok(Scope::Dir(canonical))
        );
    }

    /// A call that names no scope searches the server's root, whatever the
    /// process's working directory is.
    #[test]
    fn mcp_no_arg_no_root_defaults_to_the_server_root() {
        let tmp = tempfile::tempdir().unwrap();
        let server = ServerRoot::named(tmp.path());
        let (scope, warning) = mcp(None, None, Some(&server), WalkConfig::default()).unwrap();
        assert_eq!(scope, Scope::Dir(tmp.path().to_path_buf()));
        assert!(warning.is_none());
    }

    /// Without a server root, a call that names no scope has nothing to
    /// search, and says so in its result.
    #[test]
    fn mcp_no_arg_without_any_root_is_refused() {
        let scope = None;
        let err = mcp(scope, None, None, WalkConfig::default()).unwrap_err();
        assert_eq!(err, ScopeError::NoServerRoot);
    }

    #[test]
    fn mcp_explicit_absolute_arg() {
        let tmp = tempfile::tempdir().unwrap();
        let scope = Some(tmp.path().to_str().unwrap());
        let (scope, warning) = mcp(scope, None, None, WalkConfig::default()).unwrap();
        assert_eq!(scope, Scope::Dir(canonical::path(tmp.path()).unwrap()));
        assert!(warning.is_none());
    }

    #[test]
    fn mcp_no_arg_defaults_to_root_when_given() {
        // `root` is the caller's checkout. With scope omitted, searching the
        // server's root instead answered from the wrong tree in worktree setups
        // (0 matches, header "in ."), so an omitted scope means "all of root".
        let scope = None;
        let tmp = tempfile::tempdir().unwrap();
        let (scope, warning) = mcp(scope, Some(tmp.path()), None, WalkConfig::default()).unwrap();
        assert_eq!(scope, Scope::Dir(tmp.path().to_path_buf()));
        assert!(warning.is_none());
    }

    #[test]
    fn mcp_no_arg_relative_root_keeps_the_server_root() {
        // A relative root cannot anchor anything (the server cannot see the
        // caller's cwd), so an omitted scope keeps the default flow.
        let tmp = tempfile::tempdir().unwrap();
        let scope = None;
        let (scope, warning) = mcp(
            scope,
            Some(Path::new("rel")),
            Some(&ServerRoot::named(tmp.path())),
            WalkConfig::default(),
        )
        .unwrap();
        assert_eq!(scope, Scope::Dir(tmp.path().to_path_buf()));
        assert!(warning.is_none());
    }

    #[test]
    fn mcp_relative_arg_no_root_errors() {
        // A relative scope with no root is unresolvable (same hazard as omitted).
        let scope = Some("src");
        let err = mcp(scope, None, None, WalkConfig::default()).unwrap_err();
        let path = PathBuf::from("src");
        assert_eq!(
            err,
            ScopeError::NoRootFor {
                name: "scope",
                path
            }
        );
    }

    #[test]
    fn mcp_relative_arg_relative_root_errors() {
        // A relative root reintroduces the cwd hazard, so it must be refused.
        let scope = Some("src");
        let err = mcp(
            scope,
            Some(std::path::Path::new("relative/root")),
            None,
            WalkConfig::default(),
        )
        .unwrap_err();
        assert_eq!(
            err,
            ScopeError::RelativeRoot {
                name: "scope",
                path: "src".into(),
                root: "relative/root".into(),
            }
        );
    }

    /// #515: a file resolves to itself, whether named relative to `root` or
    /// absolutely; each tool decides what a file scope means to it.
    #[test]
    fn mcp_names_a_file() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("src")).unwrap();
        let file = tmp.path().join("src/x.py");
        std::fs::write(&file, "").unwrap();
        let want = Scope::File(canonical::path(&file).unwrap());
        for (scope, root) in [
            ("src/x.py", Some(tmp.path())),
            (file.to_str().unwrap(), None),
        ] {
            let (got, warning) = mcp(Some(scope), root, None, WalkConfig::default()).unwrap();
            assert_eq!(got, want, "{scope}");
            assert!(warning.is_none());
        }
    }

    #[test]
    fn mcp_missing_dir_with_root_warns_and_returns_root() {
        // WHY: a missing anchored scope must fall back to the caller's root,
        // NOT to the server's root, which in a worktree setup may be the
        // wrong checkout. root IS the caller's checkout and is safe to use as
        // the fallback.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let scope = Some("/nonexistent/directory/zzz");
        let (scope, warning) = mcp(scope, Some(root), None, WalkConfig::default()).unwrap();
        assert_eq!(
            scope,
            Scope::Dir(root.to_path_buf()),
            "fallback must be root, not the server root"
        );
        assert!(
            warning.is_some_and(|w| w.to_string().contains("not a valid directory")),
            "a soft warning must be present naming the issue"
        );
    }

    /// The fallback keeps searching the root, and now also names the
    /// directory the caller probably meant, so the next call can narrow.
    #[test]
    fn mcp_missing_dir_warning_suggests_the_close_directory() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("src/search")).unwrap();
        let (scope, fallback) = mcp(
            Some("src/serach"),
            Some(tmp.path()),
            None,
            WalkConfig::default(),
        )
        .unwrap();
        assert_eq!(scope, Scope::Dir(tmp.path().to_path_buf()));
        let fallback = fallback.unwrap();
        assert_eq!(
            fallback,
            Fallback {
                scope: "src/serach".into(),
                hint: Hint::Similar(vec!["src/search".into()]),
            }
        );
        assert_eq!(
            fallback.to_string(),
            "scope \"src/serach\" is not a valid directory, searching the root/checkout \
             directory instead. Did you mean \"src/search\"?\n\n"
        );
        let broken = Fallback {
            scope: "no\nne".into(),
            hint: Hint::Unknown,
        };
        let quoted = format!("scope \"{}\" is", shown::path(Path::new("no\nne")));
        assert!(broken.to_string().starts_with(&quoted), "{broken}");
    }

    #[test]
    fn mcp_missing_dir_no_root_error_suggests_the_close_directory() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("src/search")).unwrap();
        // A checkout: the hint scans for close names only inside one.
        std::fs::create_dir(tmp.path().join(".git")).unwrap();
        let typo = tmp.path().join("src/serach");
        let scope = typo.to_str().unwrap();
        let err = mcp(Some(scope), None, None, WalkConfig::default()).unwrap_err();
        assert_eq!(
            err,
            ScopeError::MissingWithoutRoot {
                scope: typo.clone(),
                hint: Hint::Similar(vec![tmp.path().join("src/search")]),
            }
        );
    }

    #[test]
    fn mcp_missing_dir_no_root_errors() {
        // WHY: with no root there is no safe fallback — falling back to the server root
        // is the worktree wrong-checkout hazard this PR closes. Must be a hard error.
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("zzz");
        let scope = missing.to_str();
        let err = mcp(scope, None, None, WalkConfig::default()).unwrap_err();
        assert!(
            matches!(&err, ScopeError::MissingWithoutRoot { scope, .. } if *scope == missing),
            "error must name the missing scope: {err}"
        );
    }

    #[test]
    fn mcp_with_absolute_root_anchors_relative_scope() {
        // mcp(Some(abs_root)) must resolve a relative scope under root,
        // not under cwd — same contract as resolve_read_path.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sub = root.join("sub");
        std::fs::create_dir(&sub).unwrap();
        let scope = Some("sub");
        let (scope, warning) = mcp(scope, Some(root), None, WalkConfig::default()).unwrap();
        assert_eq!(scope, Scope::Dir(canonical::path(&sub).unwrap()));
        assert!(warning.is_none());
    }

    #[test]
    fn anchor_path_dotdot_not_normalized() {
        // WHY: anchor_path uses root.join(raw) without normalizing `..` components.
        // A path like "../../y" with root "/x" produces "/x/../../y", not "/y".
        // This pins the current behavior so any future traversal normalization is
        // a deliberate, reviewed change — not an accidental side-effect.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let raw = std::path::Path::new("../../y");
        let result = anchor_path(raw, Some(root), "path").unwrap();
        assert_eq!(result, root.join("..").join("..").join("y"));
    }
}

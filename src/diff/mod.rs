mod error;
mod fit;
pub mod format;
mod gaps;
pub mod matching;
pub mod overlay;
pub mod parse;
mod untracked;

use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use tilth_core::program::source::OpenFile;
use tilth_core::program::{canonical, shown};
use tilth_core::{LineRange, OutlineKind, Walk, WalkConfig};

use rayon::prelude::*;

use crate::error::{Error, path_error};
use crate::git::{self, Git, GitError};
use crate::scope::{ScopeError, is_denied};

pub use self::error::{DiffError, Unread};
use self::overlay::Unlinked;
pub use crate::budget::DEFAULT_BUDGET;

/// One question to [`diff`], as both doors ask it.
#[derive(Debug)]
pub struct Request<'a> {
    /// The caller's checkout: the CLI's working directory, or the MCP
    /// call's `root` or the server's root.
    pub base: PathBuf,
    /// `None` cuts nothing; a door given no budget passes [`DEFAULT_BUDGET`].
    pub budget: Option<u64>,
    pub ask: Ask<'a>,
}

/// The changes between two sides, or a log of commits.
#[derive(Debug)]
pub enum Ask<'a> {
    Changes {
        from: Source,
        scope: Option<String>,
        search: Option<String>,
        blast: Option<WalkConfig<'a>>,
        expand: usize,
    },
    Log {
        range: String,
        scope: Option<String>,
        /// The clock, read by the door, that each commit's age counts to.
        now: SystemTime,
    },
}

/// Where the changes come from.
#[derive(Debug, PartialEq, Eq)]
pub enum Source {
    Uncommitted,
    Staged,
    Rev(String),
    Files(PathBuf, PathBuf),
    Patch(PathBuf),
}

#[derive(Debug)]
pub struct FileDiff {
    pub path: PathBuf,
    /// The old side's path, when the patch names it apart from `path`: a
    /// rename, or a file of a pair outside git.
    pub old_path: Option<PathBuf>,
    pub status: FileStatus,
    pub mode: Option<ModeChange>,
    pub hunks: Vec<Hunk>,
    pub is_generated: bool,
    pub is_binary: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
    /// Git does not track the file yet, so a diff shows it as added.
    Untracked,
}

/// A file's mode on both sides, when they differ: `0o100755` runs, and
/// `0o100644` does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeChange {
    pub old: u32,
    pub new: u32,
}

#[derive(Debug)]
pub struct Hunk {
    pub old_start: u32,
    pub old_count: u32,
    pub new_start: u32,
    pub new_count: u32,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Clone)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    /// The line's number in the old file for a removed line, in the new file
    /// otherwise.
    pub line: u32,
    pub content: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    Context,
    Added,
    Removed,
}

/// One line of a change as a reader sees it.
#[derive(Debug, Clone)]
pub enum ViewLine {
    Line(DiffLine),
    Gap(Gap),
}

/// The lines left out at one place of a view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gap {
    /// Where they are in the new file; `None` when they are all removed.
    pub lines: Option<LineRange>,
    pub unchanged: u32,
    /// The changed ones, each a line of a smaller symbol.
    pub changed: u32,
}

#[derive(Debug, Clone)]
pub struct DiffSymbol {
    pub identity: SymbolIdentity,
    /// As [`tilth_core::OutlineEntry::binds`].
    pub binds: Vec<String>,
    pub span: LineRange,
    pub signature: Option<String>,
    /// The enclosing types and modules as shown, such as
    /// `<Foo as fmt::Display>`. Empty at top level.
    pub parent: String,
    pub content_hash: u64,
    pub structural_hash: u64,
    /// Hash of the declaration header's tokens, so a header that is only
    /// reformatted keeps its key.
    pub signature_key: u64,
    pub source_text: String,
}

#[derive(Debug, Clone, Hash, Eq, PartialEq)]
pub struct SymbolIdentity {
    pub kind: OutlineKind,
    pub parent_path: String,
    pub name: String,
}

/// What the old file, the new file or both have of one symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Versions<T> {
    Old(T),
    New(T),
    /// The old one, then the new one.
    Both(T, T),
}

impl<T: Copy> Versions<T> {
    pub(crate) fn before(self) -> Option<T> {
        match self {
            Self::Old(old) | Self::Both(old, _) => Some(old),
            Self::New(_) => None,
        }
    }

    pub(crate) fn after(self) -> Option<T> {
        match self {
            Self::New(new) | Self::Both(_, new) => Some(new),
            Self::Old(_) => None,
        }
    }

    fn map<U>(self, f: impl Fn(T) -> U) -> Versions<U> {
        match self {
            Self::Old(old) => Versions::Old(f(old)),
            Self::New(new) => Versions::New(f(new)),
            Self::Both(old, new) => Versions::Both(f(old), f(new)),
        }
    }
}

#[derive(Debug)]
pub struct SymbolChange {
    pub name: String,
    /// As [`tilth_core::OutlineEntry::binds`].
    pub binds: Vec<String>,
    /// The enclosing types and modules, joined by `::`. Empty at top level.
    pub parent: String,
    pub kind: OutlineKind,
    pub change: ChangeType,
    pub match_confidence: MatchConfidence,
    /// Where the symbol was in the old file and is in the new one, which are
    /// two files for a move.
    pub spans: Versions<LineRange>,
    pub old_sig: Option<String>,
    pub new_sig: Option<String>,
    /// The patch lines inside this symbol and inside no smaller changed one,
    /// and what lies between them.
    pub lines: Vec<ViewLine>,
}

impl SymbolChange {
    /// `Type::method` for a member, the bare name at top level. Two methods
    /// of the same name in different types stay apart.
    #[must_use]
    pub fn qualified_name(&self) -> String {
        qualified(&self.parent, &self.name)
    }

    /// Whether `name` names this symbol: its qualified name, spelled with
    /// `::` or `.`, or its bare name.
    #[must_use]
    pub fn answers_to(&self, name: &str) -> bool {
        self.is_named(name) || self.is_at(&name.replace('.', "::"))
    }

    /// Whether `name` is its bare name, or one of several it binds.
    fn is_named(&self, name: &str) -> bool {
        self.names().any(|own| own == name)
    }

    /// Whether `path` is its qualified name, by any name it binds.
    fn is_at(&self, path: &str) -> bool {
        self.names().any(|own| qualified(&self.parent, own) == path)
    }

    fn names(&self) -> impl Iterator<Item = &String> {
        std::iter::once(&self.name).chain(&self.binds)
    }

    /// The span to show, in the file that shows the change: the new one, or
    /// the old one for a symbol that is gone from there.
    #[must_use]
    pub fn span(&self) -> LineRange {
        match self.spans {
            Versions::Both(old, _) if self.change.moved_away() => old,
            Versions::Old(shown) | Versions::New(shown) | Versions::Both(_, shown) => shown,
        }
    }
}

/// A symbol's name after its enclosing types and modules.
fn qualified(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}::{name}")
    }
}

/// What an edit of a symbol reaches: its callers, or its body alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edit {
    Signature,
    Body,
}

#[derive(Debug, Clone)]
pub enum ChangeType {
    Added,
    Deleted,
    Edited(Edit),
    Renamed {
        old_name: String,
        /// Its enclosing types and modules then, as in [`SymbolChange`].
        old_parent: String,
    },
    /// The symbol is in another file now. Both files show the change.
    Moved {
        other: OtherEnd,
        edit: Option<Edit>,
    },
    Unchanged,
}

/// The file at the other end of a move, from the one that shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OtherEnd {
    From(PathBuf),
    To(PathBuf),
}

impl ChangeType {
    /// What changed in the text of a symbol that is on both sides under its
    /// name.
    pub(crate) fn edit(&self) -> Option<Edit> {
        match self {
            Self::Edited(edit) => Some(*edit),
            Self::Moved { edit, .. } => *edit,
            _ => None,
        }
    }

    /// Whether the file that shows this change lost the symbol to another.
    pub(crate) fn moved_away(&self) -> bool {
        matches!(
            self,
            Self::Moved {
                other: OtherEnd::To(_),
                ..
            }
        )
    }
}

#[derive(Debug, Clone)]
pub enum MatchConfidence {
    Exact,
    Structural,
    Fuzzy(f32),
    Ambiguous(u32),
}

#[derive(Debug)]
pub struct FileOverlay {
    pub path: PathBuf,
    /// The old side's path, when it differs from `path`.
    pub old_path: Option<PathBuf>,
    pub status: FileStatus,
    pub mode: Option<ModeChange>,
    pub symbol_changes: Vec<SymbolChange>,
    /// Patch lines outside every changed symbol: all of them for a file
    /// with no outline. What lies between them stands there too.
    pub other_lines: Vec<ViewLine>,
    /// `None` for a binary file, and for an untracked one that was not read.
    pub lines: Option<LineCounts>,
    /// The merge conflicts in the working-tree file, read for an uncommitted
    /// diff.
    pub conflicts: Vec<Conflict>,
    /// A lockfile or other generated file, summarized by its line counts.
    pub is_generated: bool,
    pub is_binary: bool,
    /// Why the file has no symbols when a side of it could not be read.
    pub read_error: Option<Unread>,
}

impl FileOverlay {
    /// The path the old side has the file at.
    pub(crate) fn path_before(&self) -> &Path {
        self.old_path.as_deref().unwrap_or(&self.path)
    }

    pub(crate) fn changed_symbols(&self) -> impl Iterator<Item = &SymbolChange> {
        self.symbol_changes
            .iter()
            .filter(|c| !matches!(c.change, ChangeType::Unchanged))
    }
}

/// Added and removed lines in a file's patch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineCounts {
    pub added: usize,
    pub removed: usize,
}

#[derive(Debug)]
pub struct Conflict {
    pub line: u32,
    pub ours: String,
    pub theirs: String,
    pub enclosing_fn: Option<String>,
}

#[derive(Debug)]
pub struct CommitSummary {
    pub hash: String,
    pub timestamp: i64,
    pub message: String,
    pub author: String,
    pub overlays: Vec<FileOverlay>,
}

/// What a diff answers, before it is printed.
#[derive(Debug)]
pub(crate) enum Answer {
    Nothing(Nothing),
    Overview {
        label: String,
        files: Vec<FileOverlay>,
        warnings: Vec<Warning>,
        /// The changed symbols whose lines show below the overview, as
        /// indexes of a file and of its symbol.
        expanded: Vec<(usize, usize)>,
    },
    File {
        file: FileOverlay,
        warnings: Vec<Warning>,
    },
    Function {
        file: FileOverlay,
        function: Function,
    },
    Log {
        range: String,
        commits: Vec<CommitSummary>,
        /// Seconds since the Unix epoch that each commit's age counts to.
        now: i64,
    },
}

/// Why a diff has nothing to show.
#[derive(Debug)]
pub(crate) enum Nothing {
    Changes,
    /// No change under the scope, as the caller wrote it.
    InScope(String),
    /// No change holds the search term.
    Matching(String),
    Commits,
}

/// The symbol a `file:function` scope names, as an index into the file's
/// symbol changes.
#[derive(Debug)]
pub(crate) enum Function {
    Found(usize),
    NotFound(String),
    Ambiguous { name: String, matches: Vec<usize> },
}

#[derive(Debug)]
pub(crate) enum Warning {
    /// One qualified name's signature changed in `count` files.
    SignatureInMany { name: String, count: u32 },
    /// The callers of a symbol whose signature changed; `at_least` when the
    /// count stopped at its bound.
    Blast {
        name: String,
        callers: usize,
        at_least: bool,
    },
    /// Files under `under` too large to search for callers of `names`.
    BlastSkipped {
        files: Vec<PathBuf>,
        names: Vec<String>,
        under: PathBuf,
    },
    /// Untracked files past [`untracked::CAP`], neither read nor shown.
    UntrackedLeftOut(usize),
}

impl<'a> Ask<'a> {
    /// The question a door's arguments ask. One source is read, in this
    /// order: a patch, a log, the file pair `a` and `b`, then `source`, which
    /// is the uncommitted changes when absent. An error names an argument
    /// that is option-shaped, or `a` or `b` given alone.
    #[expect(
        clippy::too_many_arguments,
        reason = "by design: one parameter per argument both doors take, so they pick the same source"
    )]
    pub fn new(
        source: Option<&str>,
        a: Option<&Path>,
        b: Option<&Path>,
        patch: Option<&Path>,
        log: Option<&str>,
        scope: Option<&str>,
        search: Option<&str>,
        blast: Option<WalkConfig<'a>>,
        expand: usize,
        now: SystemTime,
    ) -> Result<Self, DiffError> {
        // `source` and `log` name a revision or range and go to git as
        // arguments. One that starts with `-` would be read as an option, and
        // `--output=<path>` makes git overwrite that file.
        for (argument, value) in [("source", source), ("log", log)] {
            if value.is_some_and(|v| v.starts_with('-')) {
                return Err(DiffError::OptionLike { argument });
            }
        }
        let scope = scope.map(str::to_owned);
        let from = if let Some(p) = patch {
            Source::Patch(p.to_path_buf())
        } else if let Some(range) = log {
            // A log takes no `search`, `blast` or `expand`. Both doors have
            // always ignored them, and refusing them would change what a
            // user sees (#585).
            return Ok(Self::Log {
                range: range.to_owned(),
                scope,
                now,
            });
        } else {
            match (a, b, source) {
                (Some(a), Some(b), _) => Source::Files(a.to_path_buf(), b.to_path_buf()),
                (Some(_), None, _) | (None, Some(_), _) => {
                    return Err(DiffError::HalfAPair);
                }
                (None, None, None | Some("uncommitted" | "working")) => Source::Uncommitted,
                (None, None, Some("staged")) => Source::Staged,
                (None, None, Some(rev)) => Source::Rev(expand_parent_shorthand(rev)?),
            }
        };
        Ok(Self::Changes {
            from,
            scope,
            search: search.map(str::to_owned),
            blast,
            expand,
        })
    }

    /// What is compared, or the range of the log, in the words that open the
    /// answer.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Changes { from, .. } => source_label(from),
            Self::Log { range, .. } => range.clone(),
        }
    }
}

/// Spell git's parent shorthands as the range they mean, so the patch and
/// the content of both sides come from the same two revisions: `X^!` and
/// `X^-` are `X^..X`, and `X^-N` is `X^N..X`. `X^@` names every parent of
/// `X` and no second side, so it is refused. Any other revision is kept.
fn expand_parent_shorthand(rev: &str) -> Result<String, DiffError> {
    if let Some(commit) = rev.strip_suffix("^@") {
        return Err(DiffError::EveryParent {
            commit: commit.to_owned(),
        });
    }
    if let Some(commit) = rev.strip_suffix("^!") {
        return Ok(format!("{commit}^..{commit}"));
    }
    if let Some((commit, n)) = rev.rsplit_once("^-")
        && n.bytes().all(|b| b.is_ascii_digit())
    {
        let n = if n.is_empty() { "1" } else { n };
        return Ok(format!("{commit}^{n}..{commit}"));
    }
    Ok(rev.to_string())
}

/// Where one side of a diff reads a file's content from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Side {
    /// A committed blob: `git show <rev>:<path>`.
    Rev(String),
    /// The staged blob: `git show :<path>`.
    Index,
    /// The file in the working tree.
    WorkingTree,
    /// A file named outside git (`a`/`b` file-to-file diffs).
    File(PathBuf),
    /// No content to read (a patch file names no revisions).
    Unavailable,
}

/// The old and new side of a diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sides {
    pub old: Side,
    pub new: Side,
}

/// Decide where each side of `source` reads content from. This is the one
/// place that knows what a revision range means:
/// - `a..b` compares `a` with `b`, and `a...b` compares the merge base of
///   `a` and `b` with `b`, as `git diff` does. An empty end means `HEAD`.
/// - A single revision compares it with the working tree.
/// - Before the first commit, `HEAD` is the empty tree.
fn resolve_sides(source: &Source, repo: &Path) -> Result<Sides, GitError> {
    let or_head = |rev: &str| {
        if rev.is_empty() {
            "HEAD".to_string()
        } else {
            rev.to_string()
        }
    };
    Ok(match source {
        Source::Uncommitted => Sides {
            old: Side::Rev(head_or_empty_tree(repo)?),
            new: Side::WorkingTree,
        },
        Source::Staged => Sides {
            old: Side::Rev(head_or_empty_tree(repo)?),
            new: Side::Index,
        },
        Source::Rev(r) => {
            if let Some((a, b)) = r.split_once("...") {
                let (a, b) = (or_head(a), or_head(b));
                Sides {
                    old: Side::Rev(git::merge_base(repo, &a, &b)?),
                    new: Side::Rev(b),
                }
            } else if let Some((a, b)) = r.split_once("..") {
                Sides {
                    old: Side::Rev(or_head(a)),
                    new: Side::Rev(or_head(b)),
                }
            } else {
                Sides {
                    old: Side::Rev(r.clone()),
                    new: Side::WorkingTree,
                }
            }
        }
        Source::Files(a, b) => Sides {
            old: Side::File(a.clone()),
            new: Side::File(b.clone()),
        },
        Source::Patch(_) => Sides {
            old: Side::Unavailable,
            new: Side::Unavailable,
        },
    })
}

/// `HEAD`, or the empty tree in a repository with no commit yet.
fn head_or_empty_tree(repo: &Path) -> Result<String, GitError> {
    let head = Git::new(repo, "rev-parse")
        .args(&["--verify", "--quiet", "HEAD^{commit}"])
        .run();
    match head {
        Ok(_) => Ok("HEAD".to_string()),
        Err(_) => git::empty_tree(repo),
    }
}

/// Execute a git diff command and return raw unified diff output.
///
/// Git runs inside `repo`. `sides` are `source`'s, from
/// `resolve_sides`: an uncommitted diff compares the working tree with the
/// old side they already name.
fn run_git_diff(source: &Source, sides: &Sides, repo: &Path) -> Result<String, DiffError> {
    match source {
        Source::Patch(path) => {
            let path = &repo.join(path);
            if path.is_dir() {
                return Err(Error::IsDirectory { path: path.clone() }.into());
            }
            // A patch may come through a pipe, as `--patch <(git diff)`
            // hands it over, so this read waits for the writer on purpose.
            #[expect(
                clippy::disallowed_methods,
                reason = "by design: a patch may come through a pipe, so this read waits for its writer"
            )]
            let content = std::fs::read_to_string(path);
            return Ok(content.map_err(|e| path_error(path, e))?);
        }
        // `git diff --no-index` exits 1 for a file it cannot access, the
        // code it also gives for files that differ, so its patch would be
        // empty and read as "No changes." (#358). Each side opens first.
        Source::Files(fa, fb) => {
            for path in [fa, fb] {
                open_side(&repo.join(path))?;
            }
        }
        _ => {}
    }

    // Pin the output shape. User git config can otherwise swap in an external
    // diff tool, colour the patch, drop or rename the `a/` `b/` prefixes, or
    // make paths cwd-relative, and the parser misreads each one as "no
    // changes" or a wrong path (#208). The runner pins the rest.
    let git = Git::new(repo, "diff").args(&[
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--no-relative",
        "--src-prefix=a/",
        "--dst-prefix=b/",
    ]);
    let git = match (source, &sides.old) {
        // working tree vs HEAD (unstaged + staged)
        (Source::Uncommitted, Side::Rev(head)) => git.revision(head),
        (Source::Staged, _) => git.args(&["--staged"]),
        (Source::Rev(r), _) => git.range(r),
        // `git diff --no-index` exits 1 when the files differ. Any other
        // failure is an error.
        (Source::Files(fa, fb), _) => git.args(&["--no-index"]).path(fa).path(fb).success_on(1),
        // A patch was read above, and `resolve_sides` gives an uncommitted
        // diff a revision.
        (Source::Patch(_) | Source::Uncommitted, _) => unreachable!(),
    };
    Ok(git.run()?)
}

/// Open one side of a file pair the way a read opens it, so a side that is
/// missing or unreadable fails with the read's error. A directory is left to
/// git, which walks it.
fn open_side(path: &Path) -> Result<(), Error> {
    let meta = fs::metadata(path).map_err(|e| path_error(path, e))?;
    if !meta.is_dir() {
        OpenFile::open(path).map_err(|e| path_error(path, e))?;
    }
    Ok(())
}

/// Parse a patch and build one overlay per file, then match moves across
/// files.
fn build_overlays(raw: &str, sides: &Sides, repo: &Path) -> Vec<FileOverlay> {
    overlay::cross_file_matching(patch_overlays(raw, sides, repo))
}

/// One overlay per file of a patch, before moves are matched across files.
fn patch_overlays(raw: &str, sides: &Sides, repo: &Path) -> Vec<Unlinked> {
    let file_diffs = parse::parse_unified_diff(raw);
    // Each FileDiff is independent and `compute_overlay` builds its own
    // tree-sitter parsers, so no shared mutable state crosses workers.
    file_diffs
        .par_iter()
        .map(|fd| overlay::compute_overlay(fd, sides, repo))
        .collect()
}

/// The files a diff changed, and how many untracked files it left out.
#[derive(Debug)]
struct Changes {
    files: Vec<FileOverlay>,
    /// Untracked files past [`untracked::CAP`], neither read nor shown.
    untracked_left_out: usize,
}

/// The files `source` changed in `repo`, with moves matched across all of
/// them. A diff against the working tree adds the untracked files `scope`
/// names; a revision and the index hold none.
fn changes(source: &Source, repo: &Path, scope: Option<&ScopeSpec>) -> Result<Changes, DiffError> {
    let sides = resolve_sides(source, repo)?;
    let raw = run_git_diff(source, &sides, repo)?;
    let mut files = patch_overlays(&raw, &sides, repo);
    // A patch with text in it but no file header is not a clean result.
    if let Source::Patch(path) = source
        && files.is_empty()
        && !raw.trim().is_empty()
    {
        return Err(DiffError::NoFileInPatch {
            patch: path.clone(),
        });
    }
    let mut untracked_left_out = 0;
    if sides.new == Side::WorkingTree {
        let named = |path: &Path| scope.is_none_or(|spec| spec.hit_path(path, None).is_some());
        let untracked = untracked::untracked(repo, &sides, named)?;
        files.extend(untracked.files);
        untracked_left_out = untracked.left_out;
    }
    Ok(Changes {
        files: overlay::cross_file_matching(files),
        untracked_left_out,
    })
}

/// Answer `request` and print the answer.
pub fn diff(request: &Request) -> Result<String, DiffError> {
    answer(request).map(|answer| format::print(&answer, request.budget))
}

/// Answer `request`: parse → overlay → answer, or a log of commits. Every
/// read of git, the disk and the clock happens here, none in the printer.
///
/// `base` picks the repository every git command and working-tree read
/// runs in, a file pair or patch diff runs git there too, and a relative
/// `scope` resolves against it. A `scope` outside that repository diffs the
/// repository it lies in.
///
/// `blast` warns about the callers of each symbol whose signature changed,
/// found by a walk that `blast` configures; `None` skips the warnings.
///
/// `expand` adds the patch lines of the first `expand` changed symbols below
/// an overview. A file scope already shows every symbol's lines, so it does
/// not take it.
pub(crate) fn answer(request: &Request) -> Result<Answer, DiffError> {
    let Request { base, ask, .. } = request;
    let (from, scope, search, blast, expand) = match ask {
        Ask::Changes {
            from,
            scope,
            search,
            blast,
            expand,
        } => (from, scope.as_deref(), search.as_deref(), *blast, *expand),
        Ask::Log { range, scope, now } => return log(range, base, scope.as_deref(), *now),
    };
    // Git prints paths from the top of the repository, so every git command
    // and working-tree read runs there, even from a subdirectory.
    let (callers_root, toplevel) = match from {
        Source::Files(..) | Source::Patch(_) => (base.clone(), None),
        _ => {
            let (callers_root, top) = checkout(base, scope)?;
            (callers_root, Some(top))
        }
    };
    let repo = toplevel.as_deref().unwrap_or(base);
    let scope = scope.map(|s| ScopeSpec::new(s, base, toplevel.as_deref()));

    let Changes {
        mut files,
        untracked_left_out,
    } = changes(from, repo, scope.as_ref())?;
    if files.is_empty() && scope.is_none() {
        return Ok(Answer::Nothing(Nothing::Changes));
    }

    // Scope selects one file for a detail view, or the files under a
    // directory for an overview. Moves were matched across every file first,
    // so a symbol moved in from outside the scope still reads as moved.
    let mut detail_fn: Option<&str> = None;
    let mut detail = false;
    if let Some(spec) = &scope {
        match spec.select(files.iter())? {
            Selection::File(i) => {
                files = vec![files.swap_remove(i)];
                detail = true;
                detail_fn = spec.function.as_deref();
            }
            Selection::Files(keep) => {
                if let Some(f) = &spec.function {
                    return Err(spec.function_needs_a_file(f));
                }
                files = files
                    .into_iter()
                    .enumerate()
                    .filter_map(|(i, f)| keep.contains(&i).then_some(f))
                    .collect();
            }
            Selection::Nothing => return Ok(Answer::Nothing(Nothing::InScope(spec.raw.clone()))),
        }
    }
    // Signature warnings count every selected file, before the search
    // filter narrows them.
    let mut warnings = overlay::signature_warnings(&files);
    if untracked_left_out > 0 && !detail {
        warnings.push(Warning::UntrackedLeftOut(untracked_left_out));
    }

    if let Some(term) = search {
        files.retain_mut(|o| keep_search_matches(o, term));
        if files.is_empty() {
            return Ok(Answer::Nothing(Nothing::Matching(term.to_owned())));
        }
    }

    if let Some(walk) = blast {
        // Callers are counted under the caller's root, which may sit below
        // the repository top that git commands run in, or under the
        // scope's repository when the scope lies outside the root's.
        warnings.extend(compute_blast(&files, &callers_root, walk));
    }

    // Git writes conflict markers only into files it tracks.
    if *from == Source::Uncommitted {
        for file in files
            .iter_mut()
            .filter(|f| f.status != FileStatus::Untracked)
        {
            file.conflicts = overlay::detect_conflicts(&file.path, repo);
        }
    }

    if !detail {
        return Ok(Answer::Overview {
            label: source_label(from),
            expanded: expanded(&files, expand),
            files,
            warnings,
        });
    }
    let file = files.swap_remove(0);
    Ok(match detail_fn {
        Some(name) => Answer::Function {
            function: function(&file, name),
            file,
        },
        None => Answer::File { file, warnings },
    })
}

/// The directory blast counts callers under, and the repository top a git
/// diff runs at.
///
/// `base` (the caller's checkout) picks the repository. A scope
/// that lies outside it names its own instead: a scope in another worktree
/// diffs that worktree, and blast counts callers there (#321).
fn checkout(base: &Path, scope: Option<&str>) -> Result<(PathBuf, PathBuf), DiffError> {
    let top = git::toplevel(base);
    let Some((path, _)) = scope.map(split_function) else {
        return Ok((base.to_path_buf(), top?));
    };
    let full = lexical_normalize(&base.join(path));
    if let Ok(t) = top
        && relative_to(&full, &t).is_some()
    {
        return Ok((base.to_path_buf(), t));
    }
    // A scope may name a file or directory the diff removed, so its
    // repository is found from the nearest directory that still exists.
    let dir = full.ancestors().find(|a| a.is_dir()).unwrap_or(base);
    let top = git::toplevel(dir).map_err(|source| {
        let no_repository = matches!(source, GitError::NotARepository { .. });
        if is_denied(&full) || (no_repository && !full.exists()) {
            let raw = Path::new(path);
            let why = ScopeError::nothing_at(raw, &full, base, WalkConfig::default());
            return DiffError::Scope(why);
        }
        DiffError::ScopeOutsideGit {
            scope: path.to_owned(),
            source,
        }
    })?;
    Ok((top.clone(), top))
}

// ---------------------------------------------------------------------------
// Scope
// ---------------------------------------------------------------------------

/// Split `path:function` into its parts. A trailing `:` names no function.
fn split_function(scope: &str) -> (&str, Option<&str>) {
    // A Windows drive colon is part of the path, even on a non-Windows host.
    let prefix_len = match scope.as_bytes() {
        [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic() => 2,
        _ => 0,
    };
    match scope[prefix_len..].split_once(':') {
        Some((path, function)) if !function.is_empty() => {
            (&scope[..prefix_len + path.len()], Some(function))
        }
        _ => (scope, None),
    }
}

/// A `--scope` value: a file or directory, optionally `file:function`.
#[derive(Debug)]
struct ScopeSpec {
    /// The path part as the caller wrote it.
    raw: String,
    /// The path from the top of the repository, when it lies inside one.
    from_top: Option<PathBuf>,
    /// The caller's relative path with `.` parts dropped, matched as a
    /// trailing part of a changed path (`main.rs` for `src/main.rs`).
    suffix: Option<PathBuf>,
    /// The path exists on disk, so a scope with no changes is not a typo.
    exists: bool,
    /// The caller named a directory with a trailing `/`.
    is_dir: bool,
    /// The path is a directory on disk.
    is_dir_on_disk: bool,
    function: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum Selection {
    File(usize),
    Files(Vec<usize>),
    Nothing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hit {
    /// The scope is this file (or its path before a rename).
    Exact,
    /// The file lies under the scope directory.
    Under,
    /// The scope is a trailing part of the file's path.
    Suffix,
}

impl ScopeSpec {
    /// `base` is where a relative scope starts: the caller's `root`, or the
    /// cwd. `toplevel` is the repository top, absent for patch and
    /// file-to-file diffs.
    fn new(scope: &str, base: &Path, toplevel: Option<&Path>) -> Self {
        let (path, function) = split_function(scope);
        let given = Path::new(path);
        let absolute = lexical_normalize(&base.join(given));
        let from_top = match toplevel {
            Some(top) => relative_to(&absolute, top),
            None if given.is_relative() => Some(lexical_normalize(given)),
            None => None,
        };
        let suffix = given
            .is_relative()
            .then(|| lexical_normalize(given))
            .filter(|p| !p.as_os_str().is_empty());
        Self {
            raw: path.to_string(),
            from_top,
            suffix,
            exists: absolute.exists(),
            is_dir: path.ends_with('/'),
            is_dir_on_disk: absolute.is_dir(),
            function: function.map(str::to_string),
        }
    }

    /// The refusal of `dir:function`: a function is looked up in one file.
    fn function_needs_a_file(&self, function: &str) -> DiffError {
        DiffError::FunctionInDirectory {
            scope: self.raw.clone(),
            function: function.to_owned(),
        }
    }

    fn hit(&self, overlay: &FileOverlay) -> Option<Hit> {
        self.hit_path(&overlay.path, overlay.old_path.as_deref())
    }

    /// How the scope names the file at `path`, whose path before a rename
    /// was `old_path`.
    fn hit_path(&self, path: &Path, old_path: Option<&Path>) -> Option<Hit> {
        let paths = || std::iter::once(path).chain(old_path);
        if let Some(top) = &self.from_top {
            if top.as_os_str().is_empty() {
                return Some(Hit::Under);
            }
            if !self.is_dir && paths().any(|p| p == top) {
                return Some(Hit::Exact);
            }
            if paths().any(|p| p.starts_with(top)) {
                return Some(Hit::Under);
            }
        }
        match &self.suffix {
            Some(s) if !self.is_dir && paths().any(|p| p.ends_with(s)) => Some(Hit::Suffix),
            _ => None,
        }
    }

    /// Pick the files this scope names. An exact path wins over a directory,
    /// and both win over a trailing-name match, which must be unique.
    fn select<'a>(
        &self,
        overlays: impl Iterator<Item = &'a FileOverlay>,
    ) -> Result<Selection, DiffError> {
        let hits: Vec<(usize, Hit, &FileOverlay)> = overlays
            .enumerate()
            .filter_map(|(i, o)| self.hit(o).map(|h| (i, h, o)))
            .collect();
        let of = |kind: Hit| hits.iter().filter(move |(_, h, _)| *h == kind);
        if let Some((i, _, _)) = of(Hit::Exact).next() {
            return Ok(Selection::File(*i));
        }
        let under: Vec<usize> = of(Hit::Under).map(|(i, _, _)| *i).collect();
        if !under.is_empty() {
            return Ok(Selection::Files(under));
        }
        let suffix: Vec<&(usize, Hit, &FileOverlay)> = of(Hit::Suffix).collect();
        match suffix.as_slice() {
            [(i, _, _)] => return Ok(Selection::File(*i)),
            [] => {}
            many => {
                return Err(DiffError::AmbiguousScope {
                    scope: self.raw.clone(),
                    matches: many.iter().map(|(_, _, o)| o.path.clone()).collect(),
                });
            }
        }
        // With no repository top, an absolute scope matches no path, so its
        // existing on disk says nothing about the diff.
        if self.from_top.is_none() && self.suffix.is_none() {
            return Err(DiffError::UnplacedScope {
                scope: self.raw.clone(),
            });
        }
        if self.exists || self.is_dir {
            return Ok(Selection::Nothing);
        }
        Err(DiffError::NotInDiff {
            scope: self.raw.clone(),
        })
    }
}

/// Drop `.` parts and resolve `..` against the part before it, without
/// touching the filesystem (a removed directory no longer exists).
fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `path` relative to `top`, comparing through symlinks: on macOS `/tmp` is
/// `/private/tmp`, and git prints the resolved form. The deepest part of
/// `path` that exists is resolved; the rest (a removed directory) is kept.
fn relative_to(path: &Path, top: &Path) -> Option<PathBuf> {
    let top = canonical::path(top).unwrap_or_else(|_| top.to_path_buf());
    let mut existing = path;
    let mut missing: Vec<&std::ffi::OsStr> = Vec::new();
    let resolved = loop {
        if let Ok(p) = canonical::path(existing) {
            break p;
        }
        missing.push(existing.file_name()?);
        existing = existing.parent()?;
    };
    let full = missing.iter().rev().fold(resolved, |p, m| p.join(m));
    full.strip_prefix(&top).ok().map(Path::to_path_buf)
}

// ---------------------------------------------------------------------------
// Helper functions
// ---------------------------------------------------------------------------

/// Human-readable label for a diff source.
fn source_label(source: &Source) -> String {
    match source {
        Source::Uncommitted => "uncommitted".to_string(),
        Source::Staged => "staged".to_string(),
        Source::Rev(r) => r.clone(),
        Source::Files(a, b) => format!("{} vs {}", shown::path(a), shown::path(b)),
        Source::Patch(p) => format!("patch: {}", shown::path(p)),
    }
}

/// Keep the changed symbols whose name or diff lines contain the search term
/// (case-insensitive). Returns whether the file still has one, or has the
/// term in its lines outside symbols.
fn keep_search_matches(overlay: &mut FileOverlay, term: &str) -> bool {
    let term = term.to_lowercase();
    let has_term = |lines: &[ViewLine]| {
        lines.iter().any(|line| match line {
            ViewLine::Line(line) => line.content.to_lowercase().contains(&term),
            ViewLine::Gap(_) => false,
        })
    };
    overlay.symbol_changes.retain(|c| {
        !matches!(c.change, ChangeType::Unchanged)
            && (c.qualified_name().to_lowercase().contains(&term) || has_term(&c.lines))
    });
    !overlay.symbol_changes.is_empty() || has_term(&overlay.other_lines)
}

/// Call sites of one symbol after which a blast walk, a diff's or a write's
/// (`crate::blast`), stops looking for it. A write that touches a definition
/// always walks, so it must stay fast on a huge tree; past this many sites a
/// symbol's counts are labelled lower bounds.
pub(crate) const BLAST_STOP_AFTER: usize = 50;

/// Find callers of signature-changed symbols under `scope` and return
/// warnings. `scope` is the caller's root, or the cwd without one.
fn compute_blast(overlays: &[FileOverlay], scope: &Path, walk: WalkConfig) -> Vec<Warning> {
    let sig_changed: HashSet<String> = overlays
        .iter()
        .flat_map(|o| o.symbol_changes.iter())
        .filter(|c| c.change.edit() == Some(Edit::Signature))
        .map(|c| c.name.clone())
        .collect();

    if sig_changed.is_empty() {
        return Vec::new();
    }

    let bloom = tilth_core::BloomFilterCache::new();

    // Each name stops at the same bound as a write's blast radius, so a
    // diff stays fast on a huge tree; that count then says it is a lower
    // bound, and the other names are still counted in full.
    let limits: std::collections::HashMap<String, usize> = sig_changed
        .iter()
        .map(|name| (name.clone(), BLAST_STOP_AFTER))
        .collect();
    let per_file = tilth_core::find_callers_batch(
        &sig_changed,
        Walk::new(scope, walk),
        &bloom,
        Some(&limits),
        |sites| {
            let mut counts: std::collections::HashMap<String, usize> =
                std::collections::HashMap::new();
            for (target, _) in sites {
                *counts.entry(target).or_default() += 1;
            }
            counts
        },
    );
    let Ok(walked) = per_file else {
        return Vec::new();
    };
    // A file skipped for size may hold callers the counts miss.
    let skipped = (!walked.skipped_large.is_empty()).then(|| Warning::BlastSkipped {
        files: walked.skipped_large,
        names: sig_changed.into_iter().collect(),
        under: scope.to_path_buf(),
    });
    // Sorted by name so the lines come out in the same order every run.
    let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for file in walked.per_file {
        for (target, n) in file {
            *counts.entry(target).or_default() += n;
        }
    }
    counts
        .into_iter()
        .map(|(name, callers)| Warning::Blast {
            at_least: walked.retired.contains(&name),
            name,
            callers,
        })
        .chain(skipped)
        .collect()
}

/// The first `n` changed symbols, in overview order, that have patch lines
/// of their own. A symbol whose changed lines all sit in smaller changed
/// symbols, such as an `impl` around changed methods, is passed over.
fn expanded(files: &[FileOverlay], n: usize) -> Vec<(usize, usize)> {
    files
        .iter()
        .enumerate()
        .flat_map(|(f, o)| {
            o.symbol_changes
                .iter()
                .enumerate()
                .map(move |(s, c)| ((f, s), c))
        })
        .filter(|(_, c)| !matches!(c.change, ChangeType::Unchanged) && !c.lines.is_empty())
        .take(n)
        .map(|(at, _)| at)
        .collect()
}

/// The symbol of `file` that `name` names: a qualified name (`Type::method`,
/// or `Type.method`) or a bare one. A bare name that several changed symbols
/// share is ambiguous. An unchanged symbol of the name is found only when no
/// changed one has it.
fn function(file: &FileOverlay, name: &str) -> Function {
    let wanted = name.replace('.', "::");
    let all = || file.symbol_changes.iter().enumerate();
    let mut candidates: Vec<usize> = all()
        .filter(|(_, c)| c.is_at(&wanted))
        .map(|(i, _)| i)
        .collect();
    if candidates.is_empty() {
        candidates = all()
            .filter(|(_, c)| c.is_named(name))
            .map(|(i, _)| i)
            .collect();
    }
    let changed = |i: &usize| !matches!(file.symbol_changes[*i].change, ChangeType::Unchanged);
    if candidates.iter().any(changed) {
        candidates.retain(changed);
    }
    match candidates.len() {
        0 => Function::NotFound(name.to_owned()),
        1 => Function::Found(candidates[0]),
        _ => Function::Ambiguous {
            name: name.to_owned(),
            matches: candidates,
        },
    }
}

/// Log mode pipeline: run per-commit diffs into commit summaries, each
/// commit's age counted to `now`.
fn log(
    range: &str,
    base: &Path,
    scope: Option<&str>,
    now: SystemTime,
) -> Result<Answer, DiffError> {
    let (_, top) = checkout(base, scope)?;
    let repo = top.as_path();
    let scope = scope.map(|s| ScopeSpec::new(s, base, Some(repo)));
    let scope = scope.as_ref();
    // A directory known before any commit is read is refused once, here,
    // whether or not the range touched it.
    if let Some(spec) = scope
        && let Some(f) = &spec.function
        && (spec.is_dir || spec.is_dir_on_disk)
    {
        return Err(spec.function_needs_a_file(f));
    }

    // Fields end in NUL so a subject may hold any other character; the
    // subject comes last because only it may be empty or hold spaces.
    let stdout = Git::new(repo, "log")
        .args(&["--format=%H%x00%P%x00%at%x00%an%x00%s"])
        .range(range)
        .run()?;
    let mut summaries: Vec<CommitSummary> = Vec::new();
    let mut empty = None;

    for line in stdout.lines() {
        let mut fields = line.splitn(5, '\0');
        let (Some(hash), Some(parents), Some(timestamp), Some(author), Some(message)) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            continue;
        };

        // A commit is compared with its first parent; a root commit has
        // none, so it is compared with the empty tree.
        let parent = if let Some(p) = parents.split_whitespace().next() {
            p.to_string()
        } else {
            if empty.is_none() {
                empty = Some(git::empty_tree(repo)?);
            }
            empty.clone().unwrap_or_default()
        };
        let commit_source = Source::Rev(format!("{parent}..{hash}"));
        let sides = Sides {
            old: Side::Rev(parent),
            new: Side::Rev(hash.to_string()),
        };
        let raw = run_git_diff(&commit_source, &sides, repo)?;
        let mut overlays = build_overlays(&raw, &sides, repo);
        if let Some(spec) = scope {
            overlays.retain(|o| spec.hit(o).is_some());
            // `file:function` keeps the commits that changed the function,
            // and names only it in them. A directory that is gone from disk
            // shows only in the commits that touched it.
            if let Some(f) = &spec.function {
                if overlays.iter().any(|o| spec.hit(o) == Some(Hit::Under)) {
                    return Err(spec.function_needs_a_file(f));
                }
                for overlay in &mut overlays {
                    overlay
                        .symbol_changes
                        .retain(|c| !matches!(c.change, ChangeType::Unchanged) && c.answers_to(f));
                }
                overlays.retain(|o| !o.symbol_changes.is_empty());
            }
            if overlays.is_empty() {
                continue;
            }
        }

        summaries.push(CommitSummary {
            hash: hash.to_string(),
            timestamp: timestamp.parse().unwrap_or(0),
            message: message.to_string(),
            author: author.to_string(),
            overlays,
        });
    }

    if summaries.is_empty() {
        return Ok(Answer::Nothing(Nothing::Commits));
    }

    let now = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    Ok(Answer::Log {
        range: range.to_owned(),
        commits: summaries,
        now,
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: tests read the files they check directly"
)]
mod tests {
    use super::*;
    use crate::git::tests::{git, repo};
    use std::fs;
    use std::path::Path;
    use std::time::SystemTime;

    /// Every git call that takes a caller's revision ends option parsing
    /// before it, so a revision that reaches git without passing through
    /// `Ask::new` still cannot act as an option. `--output=<path>` would
    /// otherwise make git overwrite that file.
    #[test]
    fn git_revision_arguments_cannot_act_as_options() {
        let repo = setup_test_repo();
        let outside = tempfile::tempdir().expect("failed to create tempdir");
        let victim = outside.path().join("victim.txt");
        let injected = format!("--output={}", victim.display());

        std::fs::write(&victim, "keep me\n").unwrap();
        let source = Source::Rev(injected.clone());
        let sides = resolve_sides(&source, repo.path()).unwrap();
        let _ = run_git_diff(&source, &sides, repo.path());
        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "keep me\n",
            "git diff"
        );

        std::fs::write(&victim, "keep me\n").unwrap();
        let _ = log_at(repo.path(), &injected, None);
        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "keep me\n",
            "git log"
        );

        std::fs::write(&victim, "keep me\n").unwrap();
        let _ = overlay::git_show(&injected, repo.path());
        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "keep me\n",
            "git show"
        );
    }

    /// Create a test git repo with an initial commit containing a Rust file.
    fn setup_test_repo() -> tempfile::TempDir {
        let dir = repo();
        let p = dir.path();

        let src = p.join("src");
        fs::create_dir_all(&src).unwrap();

        let main_rs = src.join("main.rs");
        fs::write(
            &main_rs,
            "fn hello() {\n    println!(\"hello\");\n}\n\nfn goodbye() {\n    println!(\"bye\");\n}\n\nfn main() {\n    hello();\n    goodbye();\n}\n",
        )
        .unwrap();

        git(p, &["add", "-A"]);
        git(p, &["commit", "-m", "initial"]);

        dir
    }

    /// `diff` of the changes `from` names, asked from `base`.
    fn diff_from(
        from: Source,
        base: &Path,
        scope: Option<&str>,
        search: Option<&str>,
        blast: Option<WalkConfig>,
        expand: usize,
        budget: Option<u64>,
    ) -> Result<String, DiffError> {
        diff(&Request {
            base: base.to_path_buf(),
            budget,
            ask: Ask::Changes {
                from,
                scope: scope.map(str::to_owned),
                search: search.map(str::to_owned),
                blast,
                expand,
            },
        })
    }

    /// Run `diff()` for the checkout at `dir`.
    fn run_diff_in(
        dir: &Path,
        source: Source,
        scope: Option<&str>,
        search: Option<&str>,
        blast: bool,
        budget: Option<u64>,
    ) -> Result<String, DiffError> {
        let blast = blast.then_some(WalkConfig::default());
        diff_from(source, dir, scope, search, blast, 0, budget)
    }

    // 1. test_empty_diff
    #[test]
    fn test_empty_diff() {
        let dir = setup_test_repo();
        let result = run_diff_in(dir.path(), Source::Uncommitted, None, None, false, None).unwrap();
        assert_eq!(result, "No changes.");
    }

    // 2. test_overview_modified
    #[test]
    fn test_overview_modified() {
        let dir = setup_test_repo();
        let main_rs = dir.path().join("src/main.rs");
        let content = fs::read_to_string(&main_rs).unwrap();
        fs::write(
            &main_rs,
            content.replace("println!(\"hello\")", "println!(\"hi there\")"),
        )
        .unwrap();

        let result = run_diff_in(dir.path(), Source::Uncommitted, None, None, false, None).unwrap();
        assert!(result.contains("[~]"), "expected [~] marker in:\n{result}");
    }

    // 3. test_overview_added
    #[test]
    fn test_overview_added() {
        let dir = setup_test_repo();
        let main_rs = dir.path().join("src/main.rs");
        let mut content = fs::read_to_string(&main_rs).unwrap();
        content.push_str("\nfn new_function() {\n    println!(\"new\");\n}\n");
        fs::write(&main_rs, content).unwrap();

        let result = run_diff_in(dir.path(), Source::Uncommitted, None, None, false, None).unwrap();
        assert!(result.contains("[+]"), "expected [+] marker in:\n{result}");
    }

    // 4. test_overview_deleted
    #[test]
    fn test_overview_deleted() {
        let dir = setup_test_repo();
        let main_rs = dir.path().join("src/main.rs");
        // Remove the goodbye function entirely.
        fs::write(
            &main_rs,
            "fn hello() {\n    println!(\"hello\");\n}\n\nfn main() {\n    hello();\n}\n",
        )
        .unwrap();

        let result = run_diff_in(dir.path(), Source::Uncommitted, None, None, false, None).unwrap();
        assert!(result.contains("[-]"), "expected [-] marker in:\n{result}");
    }

    // 5. test_overview_signature_changed
    #[test]
    fn test_overview_signature_changed() {
        let dir = setup_test_repo();
        let main_rs = dir.path().join("src/main.rs");
        let content = fs::read_to_string(&main_rs).unwrap();
        // Change hello() to hello(name: &str)
        let new_content = content
            .replace("fn hello() {", "fn hello(name: &str) {")
            .replace("println!(\"hello\")", "println!(\"hello {}\", name)")
            .replace("hello();", "hello(\"world\");");
        fs::write(&main_rs, new_content).unwrap();

        let result = run_diff_in(dir.path(), Source::Uncommitted, None, None, false, None).unwrap();
        assert!(
            result.contains("[~:sig]"),
            "expected [~:sig] marker in:\n{result}"
        );
    }

    /// The blast line of a diff that changes `hello`'s signature, in a repo
    /// where `files` more files call `hello` three times each (and `main`
    /// calls it once).
    fn hello_blast_line(files: usize) -> String {
        let dir = setup_test_repo();
        let calls = "fn caller() {\n    hello();\n    hello();\n    hello();\n}\n";
        for i in 0..files {
            fs::write(dir.path().join(format!("src/c{i:02}.rs")), calls).unwrap();
        }
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-m", "callers"]);
        let main_rs = dir.path().join("src/main.rs");
        let content = fs::read_to_string(&main_rs).unwrap();
        fs::write(
            &main_rs,
            content.replace("fn hello() {", "fn hello(n: u8) {"),
        )
        .unwrap();

        let out = diff_from(
            Source::Uncommitted,
            dir.path(),
            None,
            None,
            Some(WalkConfig::default()),
            0,
            None,
        )
        .unwrap();
        out.lines()
            .find(|l| l.contains("blast: `hello`"))
            .unwrap_or_else(|| panic!("no blast line in:\n{out}"))
            .to_string()
    }

    #[test]
    fn diff_blast_under_the_bound_gives_the_exact_count() {
        let line = hello_blast_line(4);
        assert!(line.ends_with("— 13 callers may need updating"), "{line}");
    }

    #[test]
    fn diff_blast_that_hits_the_bound_says_at_least() {
        // 40 × 3 + 1 = 121 calls, past the bound the walk stops at.
        let line = hello_blast_line(40);
        assert!(line.contains("— at least "), "{line}");
    }

    // 6. test_file_detail_scope
    #[test]
    fn test_file_detail_scope() {
        let dir = setup_test_repo();
        let main_rs = dir.path().join("src/main.rs");
        let content = fs::read_to_string(&main_rs).unwrap();
        fs::write(
            &main_rs,
            content.replace("println!(\"hello\")", "println!(\"hi\")"),
        )
        .unwrap();

        let result = run_diff_in(
            dir.path(),
            Source::Uncommitted,
            Some("src/main.rs"),
            None,
            false,
            None,
        )
        .unwrap();
        assert!(
            result.starts_with("# Diff: src/main.rs (+1/\u{2212}1, 1 symbol)\n"),
            "{result}"
        );
    }

    // 7. test_function_detail_scope
    #[test]
    fn test_function_detail_scope() {
        let dir = setup_test_repo();
        let main_rs = dir.path().join("src/main.rs");
        let content = fs::read_to_string(&main_rs).unwrap();
        fs::write(
            &main_rs,
            content.replace("println!(\"hello\")", "println!(\"hi\")"),
        )
        .unwrap();

        let result = run_diff_in(
            dir.path(),
            Source::Uncommitted,
            Some("src/main.rs:hello"),
            None,
            false,
            None,
        )
        .unwrap();
        assert!(
            result.contains("hello"),
            "expected hello function in:\n{result}"
        );
    }

    /// A declaration of several names is one change, found by each of them.
    #[test]
    fn a_change_is_found_by_each_name_it_declares() {
        let dir = repo();
        let file = dir.path().join("a.php");
        let source = "<?php\nclass Purse {\n    private $coins = 1, $notes = 2;\n}\n";
        fs::write(&file, source).unwrap();
        git(dir.path(), &["add", "a.php"]);
        git(dir.path(), &["commit", "-m", "initial"]);
        fs::write(&file, source.replace("= 2", "= 3")).unwrap();
        for scope in ["a.php:notes", "a.php:coins", "a.php:Purse.notes"] {
            let result = run_diff_in(
                dir.path(),
                Source::Uncommitted,
                Some(scope),
                None,
                false,
                None,
            )
            .unwrap();
            assert!(result.contains("$notes = 3"), "{scope}: {result}");
        }
    }

    // 8. test_staged_diff
    #[test]
    fn test_staged_diff() {
        let dir = setup_test_repo();
        let main_rs = dir.path().join("src/main.rs");
        let content = fs::read_to_string(&main_rs).unwrap();
        fs::write(
            &main_rs,
            content.replace("println!(\"hello\")", "println!(\"staged\")"),
        )
        .unwrap();
        git(dir.path(), &["add", "src/main.rs"]);

        let result = run_diff_in(dir.path(), Source::Staged, None, None, false, None).unwrap();
        assert!(
            result.contains("main.rs") || result.contains("[~]"),
            "expected staged changes in:\n{result}"
        );
    }

    // 9. test_ref_diff
    #[test]
    fn test_ref_diff() {
        let dir = setup_test_repo();
        let main_rs = dir.path().join("src/main.rs");
        let content = fs::read_to_string(&main_rs).unwrap();
        fs::write(
            &main_rs,
            content.replace("println!(\"hello\")", "println!(\"ref\")"),
        )
        .unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-m", "change hello"]);

        let result = run_diff_in(
            dir.path(),
            Source::Rev("HEAD~1..HEAD".to_string()),
            None,
            None,
            false,
            None,
        )
        .unwrap();
        assert!(
            result.contains("main.rs"),
            "expected main.rs in ref diff:\n{result}"
        );
    }

    // 10. test_generated_file
    #[test]
    fn test_generated_file() {
        let dir = setup_test_repo();
        let lock = dir.path().join("package-lock.json");
        fs::write(&lock, "{}").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-m", "add lock"]);

        fs::write(&lock, "{ \"version\": 2 }").unwrap();

        let result = run_diff_in(dir.path(), Source::Uncommitted, None, None, false, None).unwrap();
        assert!(
            result.contains("generated"),
            "expected 'generated' in:\n{result}"
        );
    }

    // 11. test_multiple_files
    #[test]
    fn test_multiple_files() {
        let dir = setup_test_repo();
        let main_rs = dir.path().join("src/main.rs");
        let content = fs::read_to_string(&main_rs).unwrap();
        fs::write(
            &main_rs,
            content.replace("println!(\"hello\")", "println!(\"hi\")"),
        )
        .unwrap();

        let lib_rs = dir.path().join("src/lib.rs");
        fs::write(&lib_rs, "pub fn lib_fn() {\n    42\n}\n").unwrap();
        git(dir.path(), &["add", "src/lib.rs"]);
        git(dir.path(), &["commit", "-m", "add lib"]);
        fs::write(&lib_rs, "pub fn lib_fn() {\n    99\n}\n").unwrap();

        let result = run_diff_in(dir.path(), Source::Uncommitted, None, None, false, None).unwrap();
        assert!(result.contains("main.rs"), "expected main.rs in:\n{result}");
        assert!(result.contains("lib.rs"), "expected lib.rs in:\n{result}");
        assert!(
            result.contains("2 files"),
            "expected '2 files' in:\n{result}"
        );
    }

    // 12. test_search_filter
    #[test]
    fn test_search_filter() {
        let dir = setup_test_repo();
        let main_rs = dir.path().join("src/main.rs");
        let content = fs::read_to_string(&main_rs).unwrap();
        // Modify both functions.
        let new_content = content
            .replace("println!(\"hello\")", "println!(\"UNIQUE_MARKER\")")
            .replace("println!(\"bye\")", "println!(\"other change\")");
        fs::write(&main_rs, new_content).unwrap();

        let result = run_diff_in(
            dir.path(),
            Source::Uncommitted,
            None,
            Some("UNIQUE_MARKER"),
            false,
            None,
        )
        .unwrap();
        assert!(
            result.contains("hello"),
            "expected hello (matching) in:\n{result}"
        );
    }

    // 13. test_search_no_matches
    #[test]
    fn test_search_no_matches() {
        let dir = setup_test_repo();
        let main_rs = dir.path().join("src/main.rs");
        let content = fs::read_to_string(&main_rs).unwrap();
        fs::write(
            &main_rs,
            content.replace("println!(\"hello\")", "println!(\"hi\")"),
        )
        .unwrap();

        let result = run_diff_in(
            dir.path(),
            Source::Uncommitted,
            None,
            Some("NONEXISTENT_TERM_XYZ"),
            false,
            None,
        )
        .unwrap();
        assert!(
            result.contains("No changes matching"),
            "expected no-match message in:\n{result}"
        );
    }

    // 14. test_file_scope_not_found
    #[test]
    fn test_file_scope_not_found() {
        let dir = setup_test_repo();
        let main_rs = dir.path().join("src/main.rs");
        let content = fs::read_to_string(&main_rs).unwrap();
        fs::write(
            &main_rs,
            content.replace("println!(\"hello\")", "println!(\"hi\")"),
        )
        .unwrap();

        let result = run_diff_in(
            dir.path(),
            Source::Uncommitted,
            Some("nonexistent.rs"),
            None,
            false,
            None,
        );
        assert!(
            matches!(&result, Err(DiffError::NotInDiff { scope }) if scope == "nonexistent.rs"),
            "{result:?}"
        );
    }

    // 15. test_patch_file
    #[test]
    fn test_patch_file() {
        let dir = setup_test_repo();
        let patch = dir.path().join("test.patch");
        let patch_content = "\
diff --git a/src/main.rs b/src/main.rs
--- a/src/main.rs
+++ b/src/main.rs
@@ -1,3 +1,3 @@
 fn hello() {
-    println!(\"hello\");
+    println!(\"patched\");
 }
";
        fs::write(&patch, patch_content).unwrap();

        let result =
            run_diff_in(dir.path(), Source::Patch(patch), None, None, false, None).unwrap();
        assert!(
            result.contains("main.rs"),
            "expected main.rs in patch result:\n{result}"
        );
    }

    #[test]
    fn a_patch_without_git_headers_is_read() {
        // `diff -u o.rs n.rs` writes no `diff --git` line (#324).
        let dir = tempfile::tempdir().unwrap();
        let patch = dir.path().join("u.patch");
        let content = "\
--- o.rs\t2026-11-11 21:48:12
+++ n.rs\t2026-11-11 21:48:12
@@ -1,3 +1,3 @@
 fn a() {
-    1;
+    2;
 }
";
        fs::write(&patch, content).unwrap();
        let result =
            diff_from(Source::Patch(patch), dir.path(), None, None, None, 0, None).unwrap();
        assert!(
            result.contains("n.rs") && !result.contains("No changes"),
            "expected the change to n.rs:\n{result}"
        );
    }

    #[test]
    fn a_patch_that_names_no_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let patch = dir.path().join("notes.txt");
        fs::write(&patch, "these are notes, not a patch\n").unwrap();
        let source = Source::Patch(patch.clone());
        let err = diff_from(source, dir.path(), None, None, None, 0, None).unwrap_err();
        assert!(
            matches!(&err, DiffError::NoFileInPatch { patch: named } if *named == patch),
            "{err}"
        );
    }

    #[test]
    fn an_empty_patch_has_no_changes() {
        let dir = tempfile::tempdir().unwrap();
        let patch = dir.path().join("empty.patch");
        fs::write(&patch, "").unwrap();
        let result =
            diff_from(Source::Patch(patch), dir.path(), None, None, None, 0, None).unwrap();
        assert_eq!(result, "No changes.");
    }

    // 16. test_file_to_file
    #[test]
    fn test_file_to_file() {
        let dir = setup_test_repo();
        let file_a = dir.path().join("a.txt");
        let file_b = dir.path().join("b.txt");
        fs::write(&file_a, "line one\nline two\n").unwrap();
        fs::write(&file_b, "line one\nline three\n").unwrap();

        let result = run_diff_in(
            dir.path(),
            Source::Files(file_a, file_b),
            None,
            None,
            false,
            None,
        )
        .unwrap();
        // The diff should contain something — the files differ.
        assert!(
            !result.contains("No changes"),
            "expected changes between files:\n{result}"
        );
    }

    #[test]
    fn an_absolute_file_pair_keeps_the_new_path_absolute_in_the_heading() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.rs");
        let dst = dir.path().join("dst.rs");
        fs::write(&src, "fn f() -> u32 { 1 }\n").unwrap();
        fs::write(&dst, "fn f() -> u32 { 2 }\n").unwrap();
        let out = diff_from(
            Source::Files(src, dst.clone()),
            dir.path(),
            None,
            None,
            None,
            0,
            None,
        )
        .unwrap();
        assert!(
            out.contains(&format!("\n## {} (+1/−1, 1 symbol)\n", shown::path(&dst))),
            "{out}"
        );
        assert!(out.contains("[~]      f"), "{out}");
    }

    /// `git diff --no-index` exits 1 for a file it cannot access, as it does
    /// for files that differ, so a missing side read as "No changes." (#358).
    /// It fails the way a read of it fails, resolved against the checkout.
    #[test]
    fn a_missing_side_of_a_file_pair_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.rs"), "fn a() {}\n").unwrap();
        fs::write(dir.path().join("b.rs"), "fn b() {}\n").unwrap();
        let pair_error = |a: &str, b: &str| {
            let source = Source::Files(PathBuf::from(a), PathBuf::from(b));
            match diff_from(source, dir.path(), None, None, None, 0, None) {
                Err(DiffError::UnreadFile(Error::NotFound { path, suggestion })) => {
                    (path, suggestion)
                }
                other => panic!("{other:?}"),
            }
        };
        let missing =
            |name: &str, suggestion: &str| (dir.path().join(name), Some(suggestion.to_owned()));

        assert_eq!(pair_error("a.rx", "b.rs"), missing("a.rx", "a.rs"));
        assert_eq!(pair_error("a.rs", "b.rx"), missing("b.rx", "b.rs"));
        assert_eq!(pair_error("a.rx", "b.rx"), missing("a.rx", "a.rs"));
    }

    /// A side that exists but cannot be opened names itself too, in the
    /// words a read of it uses, before git reports it in its own.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_side_of_a_file_pair_is_an_error() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.rs"), dir.path().join("b.rs"));
        fs::write(&a, "fn a() {}\n").unwrap();
        fs::write(&b, "fn b() {}\n").unwrap();
        fs::set_permissions(&b, fs::Permissions::from_mode(0o000)).unwrap();
        if OpenFile::open(&b).is_ok() {
            eprintln!("skipped: permissions do not bind this user, so no file can be locked");
            return;
        }
        let err = diff_from(
            Source::Files(a, b.clone()),
            dir.path(),
            None,
            None,
            None,
            0,
            None,
        )
        .unwrap_err();
        assert!(
            matches!(&err, DiffError::UnreadFile(Error::PermissionDenied { path }) if *path == b),
            "{err}"
        );
    }

    /// A pair of directories reads each file from the side it lies in, so
    /// a changed, added, deleted or nested file shows its symbols (#364).
    /// So does a file paired with a directory, which git compares with the
    /// file of the same name in it. Git prints relative and absolute roots
    /// differently, and both are read.
    #[test]
    fn a_pair_of_directories_reads_each_file_from_its_side() {
        let dir = tempfile::tempdir().unwrap();
        for (path, content) in [
            ("d1/x.rs", "fn a() {\n    1\n}\n"),
            ("d2/x.rs", "fn a() {\n    2\n}\n"),
            ("d1/gone.rs", "fn gone() {}\n"),
            ("d2/fresh.rs", "fn fresh() {}\n"),
            ("d1/sub/s.rs", "fn s() { 1 }\n"),
            ("d2/sub/s.rs", "fn s() { 2 }\n"),
        ] {
            let path = dir.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        let pair = |a: PathBuf, b: PathBuf| {
            diff_from(Source::Files(a, b), dir.path(), None, None, None, 0, None).unwrap()
        };

        for root in [Path::new(""), dir.path()] {
            let out = pair(root.join("d1"), root.join("d2"));
            assert!(
                out.contains("4 files; symbols: 2 changed, 1 new and 1 deleted"),
                "{out}"
            );
            if root.is_absolute() {
                for file in ["d1/gone.rs", "d2/fresh.rs", "d2/x.rs", "d2/sub/s.rs"] {
                    let heading = format!("## {} (+", shown::path(&root.join(file)));
                    assert!(out.contains(&heading), "{heading:?}: {out}");
                }
            }
            for line in [
                "x.rs (+1/−1, 1 symbol)\n  [~]      a ",
                "s.rs (+1/−1, 1 symbol)\n  [~]      s ",
                "fresh.rs (+1/−0, new, 1 symbol)\n  [+]      fresh ",
                "gone.rs (+0/−1, deleted, 1 symbol)\n  [-]      gone ",
            ] {
                assert!(out.contains(line), "{line:?} in:\n{out}");
            }
        }
        for (a, b) in [("d1/x.rs", "d2"), ("d1", "d2/x.rs")] {
            let out = pair(PathBuf::from(a), PathBuf::from(b));
            assert!(
                out.contains("x.rs (+1/−1, 1 symbol)\n  [~]      a "),
                "{a} vs {b}:\n{out}"
            );
        }
    }

    #[test]
    fn invalid_utf8_in_a_comment_keeps_the_symbol_diff() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.rs"), "fn a() {\n    1\n}\n").unwrap();
        fs::write(dir.path().join("b.rs"), b"fn a() {\n    2 // \xe9\n}\n").unwrap();
        let run = |scope| {
            let source = Source::Files(PathBuf::from("a.rs"), PathBuf::from("b.rs"));
            diff_from(source, dir.path(), scope, None, None, 0, None).unwrap()
        };
        let overview = run(None);
        assert!(
            overview.contains("## b.rs (+1/−1, 1 symbol)\n  [~]      a "),
            "{overview}"
        );
        let file = run(Some("b.rs"));
        assert!(file.starts_with("# Diff: b.rs (+1/−1, 1 symbol)"), "{file}");
        let function = run(Some("b.rs:a"));
        assert!(function.contains("2 // �"), "{function}");
    }

    /// The two sides of a file with a byte-order mark differ only where the
    /// file changed, though one side comes from git and one from the disk.
    #[test]
    fn a_byte_order_mark_is_no_change() {
        let one = "\u{feff}fn one() {}\nfn two() {\n    2\n}\n";
        let dir = repo_with(&[("a.rs", one)]);
        write_files(dir.path(), &[("a.rs", &one.replace("    2", "    3"))]);
        let out = run_diff_in(dir.path(), Source::Uncommitted, None, None, false, None).unwrap();
        assert!(out.contains("## a.rs (+1/−1, 1 symbol)"), "{out}");
    }

    /// Git can be told to compare a binary file as text. The file on disk is
    /// not read as text, so its functions are not said to be gone.
    #[test]
    fn a_binary_file_git_compares_as_text_has_no_symbols_to_compare() {
        let dir = repo_with(&[
            (".gitattributes", "*.rs diff\n"),
            ("a.rs", "fn one() {}\nfn two() {}\n"),
        ]);
        write_files(dir.path(), &[("a.rs", "// \0\nfn one() {}\nfn two() {}\n")]);
        let out = run_diff_in(dir.path(), Source::Uncommitted, None, None, false, None).unwrap();
        assert!(
            out.contains("## a.rs (+1/−0, symbols unavailable: a.rs is binary)"),
            "{out}"
        );
    }

    /// A count of one takes the singular noun in the overview (#294).
    #[test]
    fn overview_counts_of_one_are_singular() {
        let dir = tempfile::tempdir().unwrap();
        let pair = |a: &str, b: &str| {
            let (file_a, file_b) = (dir.path().join("a.rs"), dir.path().join("b.rs"));
            fs::write(&file_a, a).unwrap();
            fs::write(&file_b, b).unwrap();
            let source = Source::Files(file_a, file_b);
            diff_from(source, dir.path(), None, None, None, 0, None).unwrap()
        };

        let added = pair("fn a() {}\n", "fn a() {}\nfn b() {}\n");
        assert!(added.contains("b.rs (+1/−0, 1 symbol)\n"), "{added}");
        assert!(added.contains("(new, 1 line)"), "{added}");

        let edited = pair("fn a() { 1 }\n", "fn a() { 2 }\n");
        assert!(edited.contains("(body, 1→1 line)"), "{edited}");

        let deleted = pair("fn a() {}\nfn b() {}\n", "fn a() {}\n");
        assert!(deleted.contains("(deleted, 1 line)"), "{deleted}");
    }

    /// Each file's path, why it has no symbols if a side could not be read,
    /// and the names of its changed symbols, from the diff git runs for
    /// `source` in `dir`.
    fn changed_symbols(source: &Source, dir: &Path) -> Vec<(PathBuf, Option<String>, Vec<String>)> {
        let sides = resolve_sides(source, dir).unwrap();
        let raw = run_git_diff(source, &sides, dir).unwrap();
        build_overlays(&raw, &sides, dir)
            .into_iter()
            .map(|o| {
                let names = o
                    .symbol_changes
                    .into_iter()
                    .filter(|c| !matches!(c.change, ChangeType::Unchanged))
                    .map(|c| c.name)
                    .collect();
                (o.path, o.read_error.map(|e| e.to_string()), names)
            })
            .collect()
    }

    /// Git quotes a name holding a newline in the patch headers (#414). A
    /// changed file and an intent-to-add file with such names are read, and
    /// show their symbols. Windows forbids the newline in a file name.
    #[cfg(unix)]
    #[test]
    fn a_file_whose_name_git_quotes_shows_its_symbols() {
        let dir = setup_test_repo();
        let p = dir.path();
        let changed = "src/two\nlines.rs";
        fs::write(p.join(changed), "fn kept() {}\n").unwrap();
        git(p, &["add", "--", changed]);
        git(p, &["commit", "-m", "a quoted name"]);
        fs::write(p.join(changed), "fn kept() {}\nfn more() {}\n").unwrap();
        let added = "src/new\nfile.rs";
        fs::write(p.join(added), "fn fresh() {}\n").unwrap();
        git(p, &["add", "--intent-to-add", "--", added]);
        assert!(
            git(p, &["diff", "HEAD"]).contains("+++ \"b/src/new\\nfile.rs\""),
            "git must quote the name for this test to hold"
        );

        assert_eq!(
            changed_symbols(&Source::Uncommitted, p),
            [
                (PathBuf::from(added), None, vec!["fresh".to_string()]),
                (PathBuf::from(changed), None, vec!["more".to_string()]),
            ]
        );
    }

    /// A file pair whose old side's name git quotes reads both sides
    /// (#414). On Windows every path git quotes holds a `\`, which the
    /// absolute file pair tests above cover; a `"` is no name there.
    #[cfg(unix)]
    #[test]
    fn a_file_pair_whose_name_git_quotes_shows_its_symbols() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (PathBuf::from("q\"a.rs"), PathBuf::from("b.rs"));
        fs::write(dir.path().join(&a), "fn f() -> u32 { 1 }\n").unwrap();
        fs::write(dir.path().join(&b), "fn f() -> u32 { 2 }\n").unwrap();

        assert_eq!(
            changed_symbols(&Source::Files(a, b.clone()), dir.path()),
            [(b, None, vec!["f".to_string()])]
        );
    }

    // 17. test_log_mode
    #[test]
    fn test_log_mode() {
        let dir = setup_test_repo();
        let main_rs = dir.path().join("src/main.rs");

        // Make a second commit.
        let content = fs::read_to_string(&main_rs).unwrap();
        fs::write(
            &main_rs,
            content.replace("println!(\"hello\")", "println!(\"log test\")"),
        )
        .unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-m", "second commit"]);

        let result = log_at(dir.path(), "HEAD~1..HEAD", None).unwrap();
        assert!(
            result.contains("# Log:"),
            "expected log header in:\n{result}"
        );
        assert!(
            result.contains("second commit"),
            "expected commit message in:\n{result}"
        );
    }

    /// What `Ask::new` makes of a door's source arguments.
    fn ask(
        source: Option<&str>,
        a: Option<&str>,
        b: Option<&str>,
        patch: Option<&str>,
        log: Option<&str>,
    ) -> Result<Ask<'static>, DiffError> {
        Ask::new(
            source,
            a.map(Path::new),
            b.map(Path::new),
            patch.map(Path::new),
            log,
            None,
            Some("term"),
            Some(WalkConfig::default()),
            2,
            SystemTime::UNIX_EPOCH,
        )
    }

    /// Where the changes `ask` asks for come from.
    fn from_of(ask: Result<Ask<'_>, DiffError>) -> Source {
        match ask.unwrap() {
            Ask::Changes { from, .. } => from,
            log @ Ask::Log { .. } => panic!("expected changes, got {log:?}"),
        }
    }

    #[test]
    fn ask_reads_one_source_a_patch_then_a_log_then_a_pair_then_source() {
        let rev = |r: &str| Source::Rev(r.to_string());
        assert_eq!(
            from_of(ask(None, None, None, None, None)),
            Source::Uncommitted
        );
        assert_eq!(
            from_of(ask(Some("working"), None, None, None, None)),
            Source::Uncommitted
        );
        assert_eq!(
            from_of(ask(Some("staged"), None, None, None, None)),
            Source::Staged
        );
        assert_eq!(
            from_of(ask(Some("HEAD~3..HEAD"), None, None, None, None)),
            rev("HEAD~3..HEAD")
        );
        let pair = Source::Files(PathBuf::from("a.rs"), PathBuf::from("b.rs"));
        assert_eq!(
            from_of(ask(Some("staged"), Some("a.rs"), Some("b.rs"), None, None)),
            pair
        );
        let half = ask(None, Some("a.rs"), None, None, None);
        assert!(matches!(half, Err(DiffError::HalfAPair)), "{half:?}");
        let patch = Source::Patch(PathBuf::from("x.patch"));
        assert_eq!(
            from_of(ask(
                Some("staged"),
                None,
                None,
                Some("x.patch"),
                Some("HEAD")
            )),
            patch
        );

        // A log wins over a pair, even one that lacks a side, and keeps no
        // `search`, `blast` or `expand` (#585).
        match ask(
            Some("staged"),
            Some("a.rs"),
            None,
            None,
            Some("HEAD~5..HEAD"),
        )
        .unwrap()
        {
            Ask::Log {
                range, scope: None, ..
            } => assert_eq!(range, "HEAD~5..HEAD"),
            other => panic!("expected a log, got {other:?}"),
        }
    }

    // ── git config must not change the shape of what we parse (#208) ─────────

    /// Stage one change inside `goodbye`, so the patch has a symbol to
    /// attribute the hunk to and a blank context line (the gap between
    /// `hello` and `goodbye`) three lines above it.
    fn stage_goodbye_change(dir: &Path) {
        let main_rs = dir.join("src/main.rs");
        let content = fs::read_to_string(&main_rs).unwrap();
        fs::write(
            &main_rs,
            content.replace("println!(\"bye\")", "println!(\"farewell\")"),
        )
        .unwrap();
        git(dir, &["add", "-A"]);
    }

    fn staged_diff(dir: &Path) -> String {
        run_diff_in(dir, Source::Staged, None, None, false, None).unwrap()
    }

    /// `diff.external` replaces the unified patch with whatever the tool
    /// prints. With `true` that is nothing, which used to read as "No changes.".
    #[test]
    fn staged_diff_bypasses_diff_external() {
        let dir = setup_test_repo();
        git(dir.path(), &["config", "diff.external", "true"]);
        stage_goodbye_change(dir.path());
        let result = staged_diff(dir.path());
        assert!(
            result.contains("goodbye"),
            "external diff tool must be bypassed:\n{result}"
        );
    }

    /// `color.ui=always` wraps the patch in escape codes the parser cannot read.
    #[test]
    fn staged_diff_ignores_color_ui_always() {
        let dir = setup_test_repo();
        git(dir.path(), &["config", "color.ui", "always"]);
        stage_goodbye_change(dir.path());
        let result = staged_diff(dir.path());
        assert!(
            result.contains("goodbye"),
            "colour codes must not reach the parser:\n{result}"
        );
    }

    /// `diff.noprefix` and `diff.mnemonicPrefix` change the `a/` `b/` prefixes
    /// the parser keys on; the file came out as `src/main.rs src/main.rs` or
    /// `c/src/main.rs i/src/main.rs`.
    #[test]
    fn staged_diff_pins_path_prefixes() {
        for (key, value) in [("diff.noprefix", "true"), ("diff.mnemonicPrefix", "true")] {
            let dir = setup_test_repo();
            git(dir.path(), &["config", key, value]);
            stage_goodbye_change(dir.path());
            let result = staged_diff(dir.path());
            assert!(
                result.contains("## src/main.rs")
                    && !result.contains("src/main.rs src/main.rs")
                    && !result.contains("i/src/main.rs"),
                "{key}={value}: path must be unprefixed and repo-relative:\n{result}"
            );
        }
    }

    /// `diff.suppressBlankEmpty` emits a blank context line as "" instead of
    /// " ". The parser drops such lines, shifting every line after them.
    #[test]
    fn run_git_diff_keeps_blank_context_lines() {
        let dir = setup_test_repo();
        git(dir.path(), &["config", "diff.suppressBlankEmpty", "true"]);
        stage_goodbye_change(dir.path());
        let sides = resolve_sides(&Source::Staged, dir.path()).unwrap();
        let raw = run_git_diff(&Source::Staged, &sides, dir.path()).unwrap();
        assert!(
            raw.lines().any(|l| l == " "),
            "blank context line must survive as a single space:\n{raw}"
        );
    }

    /// `diff.relative` rewrites paths relative to the cwd; the overlay reads
    /// files by repo-root path.
    #[test]
    fn run_git_diff_keeps_repo_relative_paths() {
        let dir = setup_test_repo();
        git(dir.path(), &["config", "diff.relative", "true"]);
        stage_goodbye_change(dir.path());
        let src = dir.path().join("src");
        let sides = resolve_sides(&Source::Staged, &src).unwrap();
        let raw = run_git_diff(&Source::Staged, &sides, &src).unwrap();
        assert!(
            raw.contains("diff --git a/src/main.rs b/src/main.rs"),
            "paths must stay repo-relative when git runs in a subdirectory:\n{raw}"
        );
    }

    /// A git failure used to parse as an empty patch and report "No changes.".
    #[test]
    fn bad_ref_is_an_error_not_no_changes() {
        let dir = setup_test_repo();
        let err = run_diff_in(
            dir.path(),
            Source::Rev("no-such-ref".to_string()),
            None,
            None,
            false,
            None,
        )
        .unwrap_err();
        assert!(
            matches!(&err, DiffError::Git(GitError::UnknownRevision { revision }) if revision == "no-such-ref"),
            "error must name the revision: {err:?}"
        );
    }

    // ── scopes, attribution, signatures and ranges ───────────────────────────

    /// A repo whose first commit holds `files`. The repo has no other files.
    fn repo_with(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = repo();
        let p = dir.path();
        write_files(p, files);
        git(p, &["add", "-A"]);
        git(p, &["commit", "-q", "-m", "base"]);
        dir
    }

    fn write_files(root: &Path, files: &[(&str, &str)]) {
        for (path, content) in files {
            let full = root.join(path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, content).unwrap();
        }
    }

    fn commit_all(root: &Path, message: &str) {
        git(root, &["add", "-A"]);
        git(root, &["commit", "-q", "-m", message]);
    }

    #[test]
    fn diff_scope_preserves_windows_drive_prefix() {
        for (scope, expected) in [
            (r"C:\a\b.rs", (r"C:\a\b.rs", None)),
            (r"C:\a\b.rs:run", (r"C:\a\b.rs", Some("run"))),
            ("c:/a/b.rs", ("c:/a/b.rs", None)),
            ("c:/a/b.rs:run", ("c:/a/b.rs", Some("run"))),
            ("src/a.rs:run", ("src/a.rs", Some("run"))),
            ("src/a.rs:Type::run", ("src/a.rs", Some("Type::run"))),
            ("src/a.rs:", ("src/a.rs:", None)),
        ] {
            assert_eq!(split_function(scope), expected, "scope: {scope}");
        }
    }

    fn diff_at(root: &Path, source: Source, scope: Option<&str>) -> Result<String, DiffError> {
        diff_from(source, root, scope, None, None, 0, None)
    }

    /// The log of `range` asked from `root`.
    fn log_at(root: &Path, range: &str, scope: Option<&str>) -> Result<String, DiffError> {
        diff(&Request {
            base: root.to_path_buf(),
            budget: None,
            ask: Ask::Log {
                range: range.to_owned(),
                scope: scope.map(str::to_owned),
                now: SystemTime::UNIX_EPOCH,
            },
        })
    }

    fn last_commit() -> Source {
        Source::Rev("HEAD~1..HEAD".to_string())
    }

    /// Three changed files, two of them under `src`, one in a sibling
    /// directory whose name starts with `src`.
    fn repo_with_changes_in_src() -> tempfile::TempDir {
        let dir = repo_with(&[
            ("src/first.rs", "fn first() {\n    1\n}\n"),
            ("src/nested/second.rs", "fn second() {\n    2\n}\n"),
            ("src_other/excluded.rs", "fn excluded() {\n    3\n}\n"),
        ]);
        write_files(
            dir.path(),
            &[
                ("src/first.rs", "fn first() {\n    10\n}\n"),
                ("src/nested/second.rs", "fn second() {\n    20\n}\n"),
                ("src_other/excluded.rs", "fn excluded() {\n    30\n}\n"),
            ],
        );
        dir
    }

    #[test]
    fn directory_scope_lists_the_changed_files_under_it() {
        let dir = repo_with_changes_in_src();
        let absolute = dir.path().join("src");
        for scope in ["src", "src/", "./src", absolute.to_str().unwrap()] {
            let out = diff_at(dir.path(), Source::Uncommitted, Some(scope))
                .unwrap_or_else(|e| panic!("scope {scope}: {e}"));
            assert!(
                out.contains("src/first.rs") && out.contains("src/nested/second.rs"),
                "scope {scope} must list both files under src:\n{out}"
            );
            assert!(
                !out.contains("src_other"),
                "scope {scope} must leave out the sibling src_other:\n{out}"
            );
        }
    }

    #[test]
    fn directory_scope_resolves_against_a_base_below_the_repository_top() {
        let dir = repo_with_changes_in_src();
        let out = diff_from(
            Source::Uncommitted,
            &dir.path().join("src"),
            Some("nested"),
            None,
            None,
            0,
            None,
        )
        .unwrap();
        assert!(
            out.contains("src/nested/second.rs") && !out.contains("src/first.rs"),
            "`nested` from inside src means src/nested:\n{out}"
        );
        assert!(
            out.contains("[~]") && out.contains("second"),
            "the file read from a subdirectory must still be outlined:\n{out}"
        );
    }

    #[test]
    fn scope_follows_renamed_and_removed_files() {
        let dir = repo_with(&[
            ("old/a.rs", "fn moved() {\n    4\n}\n"),
            ("gone/a.rs", "fn gone() {\n    5\n}\n"),
        ]);
        git(dir.path(), &["mv", "old", "new"]);
        git(dir.path(), &["rm", "-q", "-r", "gone"]);
        commit_all(dir.path(), "move from old");

        let out = diff_at(dir.path(), last_commit(), Some("old")).unwrap();
        assert!(out.contains("new/a.rs"), "rename source dir:\n{out}");
        let out = diff_at(dir.path(), last_commit(), Some("gone/")).unwrap();
        assert!(out.contains("gone/a.rs"), "removed dir:\n{out}");
        assert!(
            out.contains("[-]"),
            "removed dir shows the deletion:\n{out}"
        );

        let log = log_at(dir.path(), "HEAD~1..HEAD", Some("old")).unwrap();
        assert!(
            log.contains("move from old"),
            "log with a dir scope:\n{log}"
        );
    }

    #[test]
    fn scope_on_an_unchanged_directory_says_no_changes() {
        let dir = repo_with_changes_in_src();
        fs::create_dir_all(dir.path().join("docs")).unwrap();
        let out = diff_at(dir.path(), Source::Uncommitted, Some("docs")).unwrap();
        assert!(out.contains("No changes"), "{out}");
        let err = diff_at(dir.path(), Source::Uncommitted, Some("nowhere")).unwrap_err();
        assert!(matches!(err, DiffError::NotInDiff { .. }), "{err}");
    }

    /// An absolute scope names its own checkout. A scope in another worktree
    /// used to be matched against the launch checkout's changes, found none
    /// there and answered "No changes" for a folder full of edits (#321).
    #[test]
    fn absolute_scope_in_another_checkout_diffs_that_checkout() {
        let launch = repo_with(&[("here.rs", "fn here() {\n    1\n}\n")]);
        write_files(launch.path(), &[("here.rs", "fn here() {\n    2\n}\n")]);
        let other = repo_with(&[
            ("prompts/base.rs", "fn hello() {\n    1;\n}\n"),
            ("src/c.rs", "fn caller() {\n    hello();\n}\n"),
        ]);
        write_files(
            other.path(),
            &[("prompts/base.rs", "fn hello(n: u8) {\n    1;\n}\n")],
        );
        let dir = other.path().join("prompts");
        let dir = dir.to_str().unwrap();
        let file = format!("{dir}/base.rs");

        let without_root = run_diff_in(
            launch.path(),
            Source::Uncommitted,
            Some(dir),
            None,
            true,
            None,
        )
        .unwrap();
        let with_root = diff_at(launch.path(), Source::Uncommitted, Some(dir)).unwrap();
        let file_detail = diff_at(launch.path(), Source::Uncommitted, Some(&file)).unwrap();
        for out in [&without_root, &with_root, &file_detail] {
            assert!(
                out.contains("prompts/base.rs") && !out.contains("here.rs"),
                "the scope's checkout, not the launch one:\n{out}"
            );
        }
        assert!(
            without_root.contains("blast: `hello` signature changed — 1 caller may need updating"),
            "blast counts callers in the scope's checkout:\n{without_root}"
        );

        commit_all(other.path(), "change hello");
        let log = log_at(launch.path(), "HEAD~1..HEAD", Some(dir)).unwrap();
        assert!(
            log.contains("change hello"),
            "log in the scope's checkout:\n{log}"
        );
    }

    /// A relative scope that climbs out of the root's repository names the
    /// repository it lands in, as an absolute one does.
    #[test]
    fn relative_scope_that_leaves_the_repository_diffs_where_it_lands() {
        let parent = tempfile::tempdir().expect("failed to create tempdir");
        let launch = parent.path().join("launch");
        let other = parent.path().join("other");
        for (repo, file) in [(&launch, "here.rs"), (&other, "prompts/base.rs")] {
            fs::create_dir_all(repo).unwrap();
            git(repo, &["init", "-q"]);
            write_files(repo, &[(file, "fn f() {\n    1\n}\n")]);
            commit_all(repo, "base");
            write_files(repo, &[(file, "fn f() {\n    2\n}\n")]);
        }
        let out = diff_at(&launch, Source::Uncommitted, Some("../other/prompts")).unwrap();
        assert!(
            out.contains("prompts/base.rs") && !out.contains("here.rs"),
            "the checkout the scope lands in:\n{out}"
        );
    }

    /// A patch names its files from a repository it does not record, so an
    /// absolute scope has nothing to match. It is refused, never answered
    /// with "No changes".
    #[test]
    fn absolute_scope_on_a_patch_is_refused() {
        let dir = setup_test_repo();
        let patch = dir.path().join("test.patch");
        fs::write(
            &patch,
            "diff --git a/src/main.rs b/src/main.rs\n--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1,1 +1,1 @@\n-fn hello() {\n+fn hullo() {\n",
        )
        .unwrap();
        let scope = dir.path().join("src");
        let scope = scope.to_str().unwrap();
        let err = diff_at(dir.path(), Source::Patch(patch), Some(scope)).unwrap_err();
        assert!(
            matches!(&err, DiffError::UnplacedScope { scope: named } if named == scope),
            "{err}"
        );
    }

    /// An absolute scope outside every repository has no diff to show, so it
    /// is an error, never "No changes".
    #[test]
    fn absolute_scope_outside_a_repository_is_an_error() {
        let launch = repo_with(&[("here.rs", "fn here() {}\n")]);
        let outside = tempfile::tempdir().expect("failed to create tempdir");
        let scope = outside.path().to_str().unwrap();
        let err = diff_at(launch.path(), Source::Uncommitted, Some(scope)).unwrap_err();
        assert!(
            matches!(
                &err,
                DiffError::ScopeOutsideGit { scope: named, source: GitError::NotARepository { .. } }
                    if named == scope
            ),
            "{err}"
        );
    }

    #[test]
    fn scope_that_matches_several_files_by_name_is_ambiguous() {
        let dir = repo_with(&[
            ("a/mod.rs", "fn a() {\n    1\n}\n"),
            ("b/mod.rs", "fn b() {\n    1\n}\n"),
        ]);
        write_files(
            dir.path(),
            &[
                ("a/mod.rs", "fn a() {\n    2\n}\n"),
                ("b/mod.rs", "fn b() {\n    2\n}\n"),
            ],
        );
        let err = diff_at(dir.path(), Source::Uncommitted, Some("mod.rs")).unwrap_err();
        let named = ["a/mod.rs", "b/mod.rs"].map(PathBuf::from);
        assert!(
            matches!(&err, DiffError::AmbiguousScope { matches, .. } if *matches == named),
            "{err}"
        );
        let out = diff_at(dir.path(), Source::Uncommitted, Some("a/mod.rs")).unwrap();
        assert!(out.contains("# Diff: a/mod.rs"), "{out}");
    }

    #[test]
    fn scoped_detail_keeps_removed_lines_of_a_text_file() {
        let dir = repo_with(&[("notes.txt", "one\ntwo\n")]);
        write_files(dir.path(), &[("notes.txt", "one\nthree\n")]);
        commit_all(dir.path(), "edit notes");
        let out = diff_at(dir.path(), last_commit(), Some("notes.txt")).unwrap();
        assert!(out.contains("(+1/\u{2212}1"), "{out}");
        assert!(out.contains("-   2| two"), "removed line:\n{out}");
        assert!(out.contains("+   2| three"), "added line:\n{out}");
    }

    #[test]
    fn scoped_detail_keeps_removed_lines_of_a_function() {
        let dir = repo_with(&[(
            "src/lib.rs",
            "fn keep() {\n    1\n}\n\nfn edit() {\n    let a = 1;\n    let b = 2;\n    a + b\n}\n",
        )]);
        write_files(
            dir.path(),
            &[(
                "src/lib.rs",
                "fn keep() {\n    1\n}\n\nfn edit() {\n    let a = 1;\n    let b = 3;\n    a + b\n}\n",
            )],
        );
        let out = diff_at(dir.path(), Source::Uncommitted, Some("src/lib.rs")).unwrap();
        assert!(out.contains("(+1/\u{2212}1"), "{out}");
        // Real file line numbers, not counted from the symbol's first line.
        assert!(
            out.contains("-   7|     let b = 2;"),
            "removed line:\n{out}"
        );
        assert!(out.contains("+   7|     let b = 3;"), "added line:\n{out}");
    }

    const TWO_RUNS: &str = "class A {\n  run() {\n    const value = 1;\n    return value;\n  }\n}\n\nclass B {\n  run() {\n    const value = 1;\n    return value;\n  }\n}\n";

    fn repo_with_two_runs_changed() -> tempfile::TempDir {
        let dir = repo_with(&[("src/service.ts", TWO_RUNS)]);
        let changed =
            TWO_RUNS
                .replacen("value = 1", "value = 2", 1)
                .replacen("value = 1", "value = 3", 1);
        write_files(dir.path(), &[("src/service.ts", &changed)]);
        commit_all(dir.path(), "change both runs");
        dir
    }

    #[test]
    fn same_named_methods_keep_their_own_changes() {
        let dir = repo_with_two_runs_changed();
        let out = diff_at(dir.path(), last_commit(), Some("src/service.ts")).unwrap();
        let section = |name: &str| {
            let start = out
                .find(&format!("] {name} —"))
                .unwrap_or_else(|| panic!("no {name} section:\n{out}"));
            let rest = &out[start..];
            let end = rest[1..].find("\n## ").map_or(rest.len(), |i| i + 1);
            rest[..end].to_string()
        };
        let a = section("A::run");
        let b = section("B::run");
        assert!(a.contains("value = 2") && !a.contains("value = 3"), "{a}");
        assert!(b.contains("value = 3") && !b.contains("value = 2"), "{b}");
        // Each changed line shows once, under its innermost symbol.
        assert_eq!(out.matches("+   3|").count(), 1, "{out}");
        assert!(out.contains("(+2/\u{2212}2, 4 symbols)"), "{out}");
    }

    #[test]
    fn diff_lists_symbols_in_file_order() {
        let dir = repo_with_two_runs_changed();
        let out = diff_at(dir.path(), last_commit(), None).unwrap();
        let names: Vec<&str> = out
            .lines()
            .filter(|l| l.starts_with("  ["))
            .filter_map(|l| l.split_whitespace().nth(1))
            .collect();
        assert_eq!(names, ["A", "A::run", "B", "B::run"], "{out}");
        let detail = diff_at(dir.path(), last_commit(), Some("src/service.ts")).unwrap();
        for _ in 0..5 {
            assert_eq!(
                diff_at(dir.path(), last_commit(), Some("src/service.ts")).unwrap(),
                detail
            );
        }
    }

    #[test]
    fn formatting_a_signature_is_not_a_signature_change() {
        let dir = repo_with(&[(
            "src/fmt.ts",
            "class Service {\n  run(value: string, count: number): string | number {\n    return value;\n  }\n}\n",
        )]);
        write_files(
            dir.path(),
            &[(
                "src/fmt.ts",
                "class Service {\n  run(\n    value: /* text */ string,\n    count: number,\n  ):\n    | string\n    | number {\n    return value;\n  }\n}\n",
            )],
        );
        let out = diff_at(dir.path(), Source::Uncommitted, None).unwrap();
        assert!(!out.contains("[~:sig]"), "{out}");
        assert!(!out.contains("signature changed"), "{out}");
        assert!(out.contains("Service::run"), "{out}");
    }

    #[test]
    fn multiline_signature_change_is_a_signature_change() {
        let old = "class Service {\n  run(\n    value: string\n  ): { result: string } {\n    return { result: value };\n  }\n}\n";
        let dir = repo_with(&[("src/ml.ts", old)]);
        write_files(
            dir.path(),
            &[("src/ml.ts", &old.replace("value: string", "value: number"))],
        );
        let out = diff_at(dir.path(), Source::Uncommitted, Some("src/ml.ts")).unwrap();
        assert!(out.contains("[~:sig] Service::run"), "{out}");
        assert!(
            out.contains("BEFORE: run(value: string): { result: string }"),
            "{out}"
        );
        assert!(
            out.contains("AFTER:  run(value: number): { result: string }"),
            "{out}"
        );
    }

    #[test]
    fn signature_change_names_the_symbol_once() {
        let dir = repo_with(&[(
            "src/sub.cpp",
            "int sub(int a, int b) {\n    return a - b;\n}\n",
        )]);
        write_files(
            dir.path(),
            &[(
                "src/sub.cpp",
                "int sub(int a, int b, int c) {\n    return a - b - c;\n}\n",
            )],
        );
        let out = diff_at(dir.path(), Source::Uncommitted, None).unwrap();
        let line = out
            .lines()
            .find(|l| l.contains("[~:sig]"))
            .unwrap_or_else(|| panic!("no signature line:\n{out}"));
        assert_eq!(line.matches("sub(").count(), 2, "{line}");
        assert!(
            line.contains("int sub(int a, int b) → int sub(int a, int b, int c)"),
            "{line}"
        );
    }

    #[test]
    fn three_dot_range_compares_from_the_merge_base() {
        let dir = repo_with(&[(
            "src/a.rs",
            "fn alpha() {\n    1\n}\n\nfn beta() {\n    2\n}\n",
        )]);
        git(dir.path(), &["branch", "-q", "base"]);
        git(dir.path(), &["checkout", "-q", "-b", "feat"]);
        write_files(
            dir.path(),
            &[(
                "src/a.rs",
                "fn alpha() {\n    100\n}\n\nfn beta() {\n    2\n}\n\nfn gamma() {\n    3\n}\n",
            )],
        );
        commit_all(dir.path(), "feat");
        git(dir.path(), &["checkout", "-q", "base"]);
        write_files(dir.path(), &[("other.txt", "other\n")]);
        commit_all(dir.path(), "base moves on");

        let out = diff_at(dir.path(), Source::Rev("base...feat".into()), None).unwrap();
        assert!(out.contains("[~]") && out.contains("alpha"), "{out}");
        assert!(out.contains("[+]") && out.contains("gamma"), "{out}");
        assert!(
            !out.contains("other.txt"),
            "three dots start at the merge base:\n{out}"
        );
    }

    /// `fn long() {`, then `lines` lines `let xN = 0;`, where the ones `edited`
    /// numbers are 1, then `}`. A line's N is its number in the file.
    fn long_fn(lines: u32, edited: &[u32]) -> String {
        let body = (2..lines + 2).map(|n| {
            let value = u8::from(edited.contains(&n));
            format!("    let x{n} = {value};\n")
        });
        format!("fn long() {{\n{}}}\n", body.collect::<String>())
    }

    /// The function view of `long` after `edited` lines of it changed.
    fn long_fn_view(edited: &[u32]) -> String {
        let dir = repo_with(&[("a.rs", &long_fn(30, &[]))]);
        write_files(dir.path(), &[("a.rs", &long_fn(30, edited))]);
        diff_at(dir.path(), Source::Uncommitted, Some("a.rs:long")).unwrap()
    }

    /// Three lines or fewer between two hunks print in place.
    #[test]
    fn a_few_lines_between_two_hunks_are_printed() {
        for (second, between) in [(11, 1), (13, 3)] {
            let out = long_fn_view(&[3, second]);
            assert!(!out.contains("..."), "{out}");
            for n in 7..7 + between {
                let line = format!("\n    {n:>3}|     let x{n} = 0;\n");
                assert!(out.contains(&line), "{n}:\n{out}");
            }
        }
    }

    /// More are counted, and named so a reader can ask for them.
    #[test]
    fn many_lines_between_two_hunks_are_counted_in_their_place() {
        let out = long_fn_view(&[3, 14]);
        let gap = "      6|     let x6 = 0;\n  ... 4 unchanged lines (L7-10)\n     11|     let x11 = 0;\n";
        assert!(out.contains(gap), "{out}");
    }

    /// A changed member's lines are not its type's, so the type's block says
    /// where they are missing and that they changed.
    #[test]
    fn a_type_counts_the_lines_of_its_changed_members() {
        let of = |n: u8| {
            format!(
                "class A {{\n  first = {n};\n  run() {{\n    return {n};\n  }}\n  last = {n};\n}}\n"
            )
        };
        let dir = repo_with(&[("a.ts", &of(1))]);
        write_files(dir.path(), &[("a.ts", &of(2))]);
        let out = diff_at(dir.path(), Source::Uncommitted, Some("a.ts:A")).unwrap();
        let gap = "\n  ... 2 unchanged lines and 2 changed lines in symbols of their own (L3-5)\n";
        assert!(out.contains(gap), "{out}");
    }

    /// A function of `name` with an attribute, and a line for each of `steps`.
    fn stepped(name: &str, steps: &[String]) -> Vec<String> {
        let head = ["#[inline]".to_owned(), format!("fn {name}() -> u8 {{")];
        let tail = ["    2", "}", ""].map(str::to_owned);
        [&head[..], steps, &tail[..]].concat()
    }

    /// `let` lines, each of `word` and its number.
    fn steps(word: &str, count: u32) -> Vec<String> {
        (0..count)
            .map(|n| format!("    let {word}{n} = 0;"))
            .collect()
    }

    /// The parts of a file with the shapes this repository's changes have:
    /// imports, a type, its members, two functions and nested tests.
    fn module() -> [Vec<String>; 6] {
        let lines = |text: &str| text.lines().map(str::to_owned).collect::<Vec<_>>();
        [
            lines(
                "use std::fmt;\nuse std::io;\n\nstruct Table {\n    rows: u8,\n    cells: u8,\n}\n",
            ),
            lines("\nimpl Table {\n    // Rows.\n"),
            lines(
                "    fn row(&self) -> u8 {\n        let a = 0;\n        let b = 0;\n        a + b\n    }",
            ),
            lines("    // Cells.\n    fn cell(&self) -> u8 {\n        1\n    }\n}\n"),
            [
                stepped("run", &steps("step", 14)),
                stepped("last", &steps("end", 3)),
            ]
            .concat(),
            lines(
                "mod tests {\n    fn checks() {\n        let c = 0;\n        let d = 0;\n    }\n}\n",
            ),
        ]
    }

    /// Changes of [`module`]: two lines edited, at many distances; and whole
    /// functions removed, moved or replaced beside an edit.
    fn module_changes() -> Vec<Vec<String>> {
        let edit = |line: &mut String| line.push_str(" // edited");
        let mut changes = Vec::new();
        let count = module().concat().len();
        for apart in [2, 8, 9, 11, 14, 25] {
            for first in (0..count - apart).step_by(4) {
                let mut lines = module().concat();
                edit(&mut lines[first]);
                edit(&mut lines[first + apart]);
                changes.push(lines);
            }
        }
        let mut change = |alter: &dyn Fn(&mut [Vec<String>; 6])| {
            let mut parts = module();
            alter(&mut parts);
            changes.push(parts.concat());
        };
        change(&|parts| {
            edit(&mut parts[1][1]);
            parts[2].clear();
            edit(&mut parts[3][0]);
        });
        change(&|parts| {
            edit(&mut parts[4][5]);
            parts.swap(0, 4);
        });
        // `run` gives way to a function that keeps some of its lines, and in
        // the second change goes on, edited, further down.
        let mut others = steps("step", 14);
        for at in [0, 1, 2, 3, 7, 8, 9, 10] {
            others[at] = format!("    call_{at}(the, other, function, {at});");
        }
        let start = stepped("start", &others);
        change(&|parts| parts[4] = [start.clone(), stepped("last", &steps("end", 3))].concat());
        change(&|parts| {
            let mut run = stepped("run", &steps("step", 14));
            edit(&mut run[4]);
            let last = stepped("last", &steps("end", 3));
            parts[4] = [start.clone(), run, last].concat();
        });
        changes
    }

    /// Between the first and the last line a view prints, it prints or counts
    /// every line of its symbol, and of the whole file for the lines outside
    /// symbols. What there is to count comes from git, which prints the whole
    /// file around a change when asked for that much context.
    #[test]
    fn a_view_leaves_no_line_out_without_a_word() {
        let changes = module_changes();
        let dir = repo();
        let write = |text: &dyn Fn(usize) -> String| {
            for at in 0..changes.len() {
                // Code, and the same lines as text with no symbols.
                for file in [format!("m{at}.rs"), format!("m{at}.txt")] {
                    fs::write(dir.path().join(file), text(at)).unwrap();
                }
            }
        };
        write(&|_| module().concat().join("\n"));
        commit_all(dir.path(), "base");
        write(&|at| changes[at].join("\n"));

        let whole = git(dir.path(), &["diff", "--no-renames", "-U100000"]);
        let whole = parse::parse_unified_diff(&whole);
        let files = uncommitted(dir.path()).files;
        assert_eq!(files.len(), 2 * changes.len());
        let (mut unchanged, mut changed) = (0, 0);
        for (file, whole) in files.iter().zip(&whole) {
            assert_eq!(file.path, whole.path);
            let symbols = file.changed_symbols().map(|c| {
                let name = format!("{} of {}", c.qualified_name(), file.path.display());
                (name, [c.spans.before(), c.spans.after()], &c.lines)
            });
            let outside = file.path.display().to_string();
            let everywhere = [LineRange::new(1, u32::MAX); 2];
            for (name, spans, view) in symbols.chain([(outside, everywhere, &file.other_lines)]) {
                for line in view {
                    if let ViewLine::Gap(gap) = line {
                        unchanged += gap.unchanged;
                        changed += gap.changed;
                    }
                }
                assert_accounts_for_each_line(&name, spans, view, &whole.hunks[0].lines);
            }
        }
        assert!(
            unchanged > 0 && changed > 0,
            "the changes reach both counts"
        );
    }

    /// Walks `whole`, every line of a file's change in order, beside `view`,
    /// what is shown of the symbol with `spans` in the old and the new file.
    fn assert_accounts_for_each_line(
        name: &str,
        spans: [Option<LineRange>; 2],
        view: &[ViewLine],
        whole: &[DiffLine],
    ) {
        let holds = |span: Option<LineRange>, n: u32| span.is_some_and(|span| span.holds(n));
        let shown = |line: &DiffLine| {
            view.iter().position(
                |v| matches!(v, ViewLine::Line(l) if (l.kind, l.line) == (line.kind, line.line)),
            )
        };
        let mut old = 1;
        let mut last_shown: Option<usize> = None;
        let mut missed: Vec<&DiffLine> = Vec::new();
        for line in whole {
            let is_mine = match line.kind {
                DiffLineKind::Removed => holds(spans[0], line.line),
                DiffLineKind::Added => holds(spans[1], line.line),
                DiffLineKind::Context => holds(spans[1], line.line) || holds(spans[0], old),
            };
            old += u32::from(line.kind != DiffLineKind::Added);
            let Some(at) = shown(line) else {
                missed.extend(is_mine.then_some(line));
                continue;
            };
            if let Some(last) = last_shown {
                let gaps = view[last + 1..at].iter().map(|v| match v {
                    ViewLine::Gap(gap) => gap,
                    ViewLine::Line(l) => panic!("{name}: {l:?} is out of place: {view:#?}"),
                });
                let gaps: Vec<&Gap> = gaps.collect();
                let (unchanged, changed): (Vec<&DiffLine>, Vec<&DiffLine>) =
                    missed.iter().partition(|l| l.kind == DiffLineKind::Context);
                let counted = (
                    gaps.iter().map(|g| g.unchanged as usize).sum(),
                    gaps.iter().map(|g| g.changed as usize).sum(),
                );
                assert_eq!(
                    (unchanged.len(), changed.len()),
                    counted,
                    "{name}: {view:#?}"
                );
                let named = gaps.iter().filter_map(|g| g.lines);
                let named: Vec<u32> = named.flat_map(LineRange::numbers).collect();
                let in_new = missed.iter().filter(|l| l.kind != DiffLineKind::Removed);
                let in_new: Vec<u32> = in_new.map(|l| l.line).collect();
                assert_eq!(named, in_new, "{name}: {view:#?}");
            }
            missed.clear();
            last_shown = Some(at);
        }
    }

    /// A patch file comes with no file to read the missing lines from.
    #[test]
    fn a_patch_counts_even_a_few_lines_between_its_hunks() {
        let dir = repo();
        let patch = "--- a/n.md\n+++ b/n.md\n@@ -1,1 +1,1 @@\n-a\n+b\n@@ -3,1 +3,1 @@\n-c\n+d\n";
        write_files(dir.path(), &[("p.patch", patch)]);
        let source = Source::Patch("p.patch".into());
        let out = diff_at(dir.path(), source, Some("n.md")).unwrap();
        assert!(
            out.contains("+   1| b\n  ... 1 unchanged line (L2)\n"),
            "{out}"
        );
    }

    /// A hunk's context lines inside an unchanged symbol belong to that
    /// symbol, which is not shown, so they never reach another block.
    #[test]
    fn context_inside_an_unchanged_symbol_stays_with_it() {
        let dir = repo_with(&[(
            "src/a.rs",
            "fn alpha() {\n    1\n}\n\nfn beta() {\n    2\n}\n",
        )]);
        write_files(
            dir.path(),
            &[(
                "src/a.rs",
                "fn alpha() {\n    100\n}\n\nfn beta() {\n    2\n}\n\nfn gamma() {\n    3\n}\n",
            )],
        );
        commit_all(dir.path(), "edit alpha, add gamma");
        let out = diff_at(dir.path(), last_commit(), Some("src/a.rs")).unwrap();
        assert!(!out.contains("beta"), "{out}");
        let outside = &out[out.find("## outside symbols").expect(&out)..];
        assert_eq!(
            outside, "## outside symbols\n      4| \n  ... 3 unchanged lines (L5-7)\n  +   8| \n",
            "{out}"
        );
    }

    /// The same holds inside a changed type: an unchanged member keeps its
    /// context, so the type's block shows only the type's own lines.
    #[test]
    fn context_inside_an_unchanged_member_stays_with_it() {
        let class = "class A {\n  // v1\n  run() {\n    return 1;\n  }\n}\n";
        let dir = repo_with(&[("src/a.ts", class)]);
        write_files(dir.path(), &[("src/a.ts", &class.replace("v1", "v2"))]);
        commit_all(dir.path(), "edit the comment");
        let out = diff_at(dir.path(), last_commit(), Some("src/a.ts")).unwrap();
        assert!(!out.contains("run"), "{out}");
        assert!(out.contains("+   2|   // v2"), "{out}");
        assert!(!out.contains("return 1;"), "{out}");
    }

    #[test]
    fn repo_without_commits_diffs_against_nothing() {
        let dir = repo();
        write_files(dir.path(), &[("fresh.rs", "fn fresh() {\n    1\n}\n")]);
        git(dir.path(), &["add", "fresh.rs"]);
        for source in [Source::Uncommitted, Source::Staged] {
            let out = diff_at(dir.path(), source, None).unwrap();
            assert!(out.contains("[+]") && out.contains("fresh"), "{out}");
        }
    }

    #[test]
    fn log_includes_the_root_commit() {
        let dir = repo_with(&[("src/a.rs", "fn alpha() {\n    1\n}\n")]);
        write_files(dir.path(), &[("src/a.rs", "fn alpha() {\n    2\n}\n")]);
        commit_all(dir.path(), "second");
        let out = log_at(dir.path(), "HEAD", None).unwrap();
        assert!(out.contains("2 commits"), "{out}");
        assert!(
            out.contains("\"base\"") && out.contains("[+] alpha"),
            "{out}"
        );
    }

    /// The search filter drops files; each kept file keeps its own
    /// generated/binary label, not the label of a dropped neighbour.
    #[test]
    fn search_keeps_each_file_with_its_own_label() {
        let dir = repo_with(&[
            ("package-lock.json", "{\n  \"a\": 1\n}\n"),
            ("src/lib.rs", "fn lib_fn() {\n    1\n}\n"),
        ]);
        write_files(
            dir.path(),
            &[
                ("package-lock.json", "{\n  \"a\": 2\n}\n"),
                ("src/lib.rs", "fn lib_fn() {\n    UNIQUE_MARKER\n}\n"),
            ],
        );
        let out = diff_from(
            Source::Uncommitted,
            dir.path(),
            None,
            Some("UNIQUE_MARKER"),
            None,
            0,
            None,
        )
        .unwrap();
        assert!(out.contains("## src/lib.rs (+1/−1, 1 symbol)"), "{out}");
        assert!(!out.contains("generated"), "{out}");
    }

    #[test]
    fn generated_file_counts_its_changed_lines() {
        let dir = repo_with(&[("package-lock.json", "{\n  \"a\": 1\n}\n")]);
        write_files(
            dir.path(),
            &[("package-lock.json", "{\n  \"a\": 2,\n  \"b\": 3\n}\n")],
        );
        let out = diff_at(dir.path(), Source::Uncommitted, None).unwrap();
        assert!(out.contains("(+2/−1, generated)"), "{out}");
    }

    /// `file:name` picks the one changed symbol of that name. An unchanged
    /// symbol of the same name in another type is no rival.
    #[test]
    fn function_scope_ignores_unchanged_symbols_of_the_same_name() {
        let dir = repo_with(&[("src/service.ts", TWO_RUNS)]);
        let changed = TWO_RUNS.replacen("value = 1", "value = 2", 1);
        write_files(dir.path(), &[("src/service.ts", &changed)]);
        let out = diff_at(dir.path(), Source::Uncommitted, Some("src/service.ts:run")).unwrap();
        assert!(!out.contains("ambiguous"), "{out}");
        assert!(out.contains("A::run") && out.contains("value = 2"), "{out}");
    }

    /// `X^!` is the change `X` made, and `X^-1` the same: git reads both as
    /// the range from `X`'s first parent to `X`. Read as one revision
    /// compared with the working tree, no symbol could be matched.
    #[test]
    fn parent_shorthands_name_the_commit_s_own_change() {
        let dir = repo_with(&[("src/a.rs", "fn alpha() {\n    1\n}\n")]);
        write_files(dir.path(), &[("src/a.rs", "fn alpha() {\n    2\n}\n")]);
        commit_all(dir.path(), "second");
        // A later, uncommitted edit must not leak into the commit's diff.
        write_files(dir.path(), &[("src/a.rs", "fn alpha() {\n    3\n}\n")]);
        let range = diff_at(dir.path(), last_commit(), None).unwrap();
        assert!(range.contains("[~]      alpha"), "{range}");
        for spec in ["HEAD^!", "HEAD^-1", "HEAD^-"] {
            let source = from_of(ask(Some(spec), None, None, None, None));
            let out = diff_at(dir.path(), source, None).unwrap();
            assert!(out.contains("[~]      alpha"), "{spec}:\n{out}");
            assert!(out.contains("1 file"), "{spec}:\n{out}");
        }
        // `X^@` names every parent of X, which compares nothing with nothing
        // the way a two-sided diff does.
        let err = ask(Some("HEAD^@"), None, None, None, None).unwrap_err();
        assert!(
            matches!(&err, DiffError::EveryParent { commit } if commit == "HEAD"),
            "{err}"
        );
    }

    /// Each changed symbol has its own allowance of call sites: the search
    /// stops counting a busy one at its bound and goes on to count a quiet
    /// one in full (#485).
    #[test]
    fn diff_blast_counts_a_quiet_symbol_beside_a_busy_one() {
        let calls = "fn caller() {\n    hello();\n    hello();\n    hello();\n}\n";
        let mut files = vec![
            (
                "src/main.rs".to_string(),
                "fn hello() {\n    1;\n}\n\nfn quiet() {\n    2;\n}\n".to_string(),
            ),
            (
                "src/zz.rs".to_string(),
                "fn a() {\n    quiet();\n    quiet();\n}\n".to_string(),
            ),
        ];
        for i in 0..40 {
            files.push((format!("src/c{i:02}.rs"), calls.to_string()));
        }
        let files: Vec<(&str, &str)> = files
            .iter()
            .map(|(p, c)| (p.as_str(), c.as_str()))
            .collect();
        let dir = repo_with(&files);
        write_files(
            dir.path(),
            &[(
                "src/main.rs",
                "fn hello(n: u8) {\n    1;\n}\n\nfn quiet(n: u8) {\n    2;\n}\n",
            )],
        );
        let out = diff_from(
            Source::Uncommitted,
            dir.path(),
            None,
            None,
            Some(WalkConfig::default()),
            0,
            None,
        )
        .unwrap();
        assert!(
            out.contains("blast: `hello` signature changed — at least "),
            "{out}"
        );
        assert!(
            out.contains("blast: `quiet` signature changed — 2 callers may need updating"),
            "{out}"
        );
    }

    /// The rows of an overview of the uncommitted changes that turn `before`
    /// into `after`, as `file: row`, runs of spaces as one.
    fn rows(before: &[(&str, &str)], after: &[(&str, &str)]) -> Vec<String> {
        let dir = repo_with(before);
        write_files(dir.path(), after);
        let out = diff_at(dir.path(), Source::Uncommitted, None).unwrap();
        rows_of(&out)
    }

    fn rows_of(overview: &str) -> Vec<String> {
        let mut file = "";
        let mut rows = Vec::new();
        for line in overview.lines() {
            if let Some(heading) = line.strip_prefix("## ") {
                file = heading.split(' ').next().unwrap();
            } else if line.starts_with("  [") {
                let row: Vec<&str> = line.split_whitespace().collect();
                rows.push(format!("{file}: {}", row.join(" ")));
            }
        }
        rows
    }

    const TOTAL: &str = "fn total(items: &[u32]) -> u32 {\n    let mut sum = 0;\n    for item in items {\n        sum += item;\n    }\n    sum\n}\n";
    const OTHER_TOTAL: &str = "fn total(items: &[u32]) -> u32 {\n    db::query(\"select count(*) from orders\").rows().len() as u32\n}\n";

    #[test]
    fn a_symbol_with_the_same_body_moves_and_each_row_names_the_other_file() {
        // Comments and layout are no part of a body.
        let indented = TOTAL.replace("    sum\n", "    // Done.\n    sum\n");
        assert_eq!(
            rows(
                &[("a.rs", TOTAL), ("b.rs", "")],
                &[("a.rs", ""), ("b.rs", &indented)]
            ),
            [
                "a.rs: [↦] total L1 (to b.rs)",
                "b.rs: [↦] total L1 (from a.rs)"
            ]
        );
    }

    /// The old end is named by the path and the line it had then, though its
    /// file has another path now.
    #[test]
    fn a_move_out_of_a_renamed_file_names_the_old_path_and_lines() {
        let kept = "// A line that stays.\n".repeat(20);
        let dir = repo_with(&[("a.rs", &format!("{kept}{TOTAL}")), ("b.rs", "")]);
        git(dir.path(), &["mv", "a.rs", "z.rs"]);
        write_files(dir.path(), &[("z.rs", &kept), ("b.rs", TOTAL)]);
        commit_all(dir.path(), "rename one, move one");
        let out = diff_at(dir.path(), last_commit(), None).unwrap();
        assert_eq!(
            rows_of(&out),
            [
                "b.rs: [↦] total L1 (from a.rs)",
                "z.rs: [↦] total L21 (to b.rs)"
            ]
        );
        assert!(
            out.contains("z.rs (+0/\u{2212}7, renamed from a.rs, "),
            "{out}"
        );
        assert!(out.contains("; symbols: 1 moved (~"), "{out}");
    }

    /// `A::total` of a module and of an impl read alike, and a third symbol
    /// has their body, so which became which is not known. No file is the
    /// other end of its own move.
    #[test]
    fn a_symbol_never_moves_within_its_file() {
        let within = |head: &str| format!("{head} {{\n{TOTAL}}}\n");
        let before = [within("mod A"), within("mod B").replace("total", "sum")].concat();
        let rows = rows(&[("a.rs", &before)], &[("a.rs", &within("impl A"))]);
        let functions = rows.iter().filter(|row| row.contains("::"));
        let functions: Vec<&String> = functions.collect();
        assert_eq!(functions.len(), 3, "{rows:#?}");
        assert!(
            functions.iter().all(|row| row.contains("[?→]")),
            "{rows:#?}"
        );
    }

    #[test]
    fn a_symbol_with_a_similar_body_moves_with_a_change() {
        let longer = TOTAL.replace("    sum\n", "    sum += 1;\n    sum\n");
        assert_eq!(
            rows(
                &[("a.rs", TOTAL), ("b.rs", "")],
                &[("a.rs", ""), ("b.rs", &longer)]
            ),
            [
                "a.rs: [↦] total L1 (to b.rs; body, 7→8 lines)",
                "b.rs: [↦] total L1 (from a.rs; body, 7→8 lines)",
            ]
        );
    }

    #[test]
    fn a_move_with_another_signature_shows_both() {
        let wider = TOTAL.replace("u32", "u64");
        let signatures = "fn total(items: &[u32]) -> u32 → fn total(items: &[u64]) -> u64";
        assert_eq!(
            rows(
                &[("a.rs", TOTAL), ("b.rs", "")],
                &[("a.rs", ""), ("b.rs", &wider)]
            ),
            [
                format!("a.rs: [↦] total — {signatures} L1 (to b.rs)"),
                format!("b.rs: [↦] total — {signatures} L1 (from a.rs)"),
            ]
        );
    }

    #[test]
    fn a_symbol_with_another_body_is_a_deletion_and_an_addition() {
        assert_eq!(
            rows(
                &[("a.rs", TOTAL), ("b.rs", "")],
                &[("a.rs", ""), ("b.rs", OTHER_TOTAL)]
            ),
            [
                "a.rs: [-] total L1 (deleted, 7 lines)",
                "b.rs: [+] total L1 (new, 3 lines)"
            ]
        );
    }

    #[test]
    fn an_import_or_an_export_never_moves() {
        for (line, name) in [
            ("import { a } from './a';", "a.ts"),
            ("export * from './a';", "a.ts"),
        ] {
            let kept = "function kept() {}\n";
            let with = format!("{line}\n{kept}");
            let rows = rows(
                &[(name, &with), ("b.ts", kept)],
                &[(name, kept), ("b.ts", &with)],
            );
            let markers: Vec<&str> = rows.iter().filter_map(|r| r.split(' ').nth(1)).collect();
            assert_eq!(markers, ["[-]", "[+]"], "{rows:#?}");
        }
    }

    /// Three files lose or gain a `total`. The two with one body are a move,
    /// whichever file the third is.
    #[test]
    fn bodies_settle_which_of_several_symbols_moved() {
        let moved = ["(from", "(to"];
        for (gone, come, other_is_new) in [("a.rs", "b.rs", true), ("c.rs", "a.rs", false)] {
            let other = if gone == "a.rs" { "c.rs" } else { "b.rs" };
            let (before, after) = if other_is_new {
                ("", OTHER_TOTAL)
            } else {
                (OTHER_TOTAL, "")
            };
            let rows = rows(
                &[(gone, TOTAL), (come, ""), (other, before)],
                &[(gone, ""), (come, TOTAL), (other, after)],
            );
            for row in &rows {
                let is_other = row.starts_with(other);
                assert_eq!(
                    moved.iter().any(|m| row.contains(m)),
                    !is_other,
                    "{rows:#?}"
                );
                assert!(!row.contains("[?→]"), "{rows:#?}");
            }
            assert_eq!(rows.len(), 3, "{rows:#?}");
        }
    }

    /// Two files gain the body one lost: neither is known to be its move,
    /// also where both copies are edited alike.
    #[test]
    fn symbols_that_fit_equally_well_stay_ambiguous() {
        let edited = TOTAL.replace("sum += item", "sum += item + 1");
        for copy in [TOTAL, &edited] {
            let rows = rows(
                &[("a.rs", TOTAL), ("b.rs", ""), ("c.rs", "")],
                &[("a.rs", ""), ("b.rs", copy), ("c.rs", copy)],
            );
            assert_eq!(rows.len(), 3, "{rows:#?}");
            assert!(
                rows.iter().all(|row| row.contains("[?→] total")),
                "{rows:#?}"
            );
        }
    }

    /// A rename says what the symbol was called, with its type where that is
    /// what changed, and that its text changed too.
    #[test]
    fn a_renamed_symbol_names_what_it_was() {
        let renamed = TOTAL.replace("total", "sum_of");
        let longer = renamed.replace("    sum\n", "    sum += 1;\n    sum\n");
        let of = |ty: &str| format!("struct A;\nstruct B;\nimpl {ty} {{\n{TOTAL}}}\n");
        for (before, after, row) in [
            (TOTAL, &renamed, "a.rs: [→] sum_of L1 (from total)"),
            (
                TOTAL,
                &longer,
                "a.rs: [→] sum_of L1 (from total; text, 7→8 lines)",
            ),
            (&of("A"), &of("B"), "a.rs: [→] B::total L4 (from A::total)"),
        ] {
            let rows = rows(&[("a.rs", before)], &[("a.rs", after)]);
            assert!(rows.iter().any(|r| r == row), "no {row:?} in {rows:#?}");
        }
    }

    /// The views of a move and a rename name the other end as their rows do.
    #[test]
    fn a_view_of_a_move_or_a_rename_names_its_other_end() {
        let dir = repo_with(&[("a.rs", TOTAL), ("b.rs", ""), ("c.rs", "fn old() {}\n")]);
        let wider = TOTAL.replace("u32", "u64");
        write_files(
            dir.path(),
            &[("a.rs", ""), ("b.rs", &wider), ("c.rs", "fn new() {}\n")],
        );
        let view = |scope| diff_at(dir.path(), Source::Uncommitted, Some(scope)).unwrap();
        for (scope, label) in [
            (
                "a.rs:total",
                "\n  total (moved to b.rs, signature changed)\n  BEFORE: ",
            ),
            (
                "b.rs:total",
                "\n  total (moved from a.rs, signature changed)\n  BEFORE: ",
            ),
            (
                "b.rs",
                "\n## [↦] total — moved from a.rs, signature changed (L1-7)\n",
            ),
            ("c.rs:new", "\n  new (renamed from old)\n"),
        ] {
            let out = view(scope);
            assert!(out.contains(label), "no {label:?}:\n{out}");
        }
    }

    /// A log line has room for a name and its other end, not for lengths.
    #[test]
    fn a_log_names_the_other_end_of_a_move_and_a_rename() {
        let dir = repo_with(&[("a.rs", TOTAL), ("b.rs", ""), ("c.rs", "fn old() {}\n")]);
        write_files(
            dir.path(),
            &[("a.rs", ""), ("b.rs", TOTAL), ("c.rs", "fn new() {}\n")],
        );
        commit_all(dir.path(), "move one, rename one");
        let log = log_at(dir.path(), "HEAD~1..HEAD", None).unwrap();
        for file in [
            "a.rs (+0/\u{2212}7):  [↦] total (to b.rs)\n",
            "b.rs (+7/\u{2212}0):  [↦] total (from a.rs)\n",
            "c.rs (+1/\u{2212}1):  [→] new (from old)\n",
        ] {
            assert!(log.contains(file), "no {file:?}:\n{log}");
        }
    }

    /// The callers of a function that moved and takes other arguments break
    /// as those of one that stayed do. One move is one changed signature.
    #[test]
    fn a_move_with_another_signature_warns_about_its_callers() {
        let dir = repo_with(&[
            ("a.rs", TOTAL),
            ("b.rs", ""),
            ("c.rs", "fn call() {\n    total(&[]);\n}\n"),
        ]);
        let wider = TOTAL.replace("u32", "u64");
        write_files(dir.path(), &[("a.rs", ""), ("b.rs", &wider)]);
        let walk = Some(WalkConfig::default());
        let out = diff_from(Source::Uncommitted, dir.path(), None, None, walk, 0, None).unwrap();
        let blast = "⚠ blast: `total` signature changed — 1 caller may need updating";
        assert!(out.contains(blast), "{out}");
        assert!(!out.contains("⚠ warning"), "{out}");
    }

    /// A move is one change, though both its files show it, and it counts
    /// when only one of them is in the answer.
    #[test]
    fn the_header_counts_a_move_once() {
        let dir = repo_with(&[("one/a.rs", TOTAL), ("two/b.rs", "")]);
        write_files(dir.path(), &[("one/a.rs", ""), ("two/b.rs", TOTAL)]);
        commit_all(dir.path(), "move");
        for (scope, files) in [
            (None, "2 files"),
            (Some("one"), "1 file"),
            (Some("two"), "1 file"),
        ] {
            let out = diff_at(dir.path(), last_commit(), scope).unwrap();
            let head = format!("— {files}; symbols: 1 moved (~");
            assert!(out.contains(&head), "{scope:?}: {out}");
        }
        // Back again: two moves, one in each commit.
        write_files(dir.path(), &[("one/a.rs", TOTAL), ("two/b.rs", "")]);
        commit_all(dir.path(), "move back");
        write_files(dir.path(), &[("one/a.rs", ""), ("two/b.rs", TOTAL)]);
        commit_all(dir.path(), "and again");
        let log = log_at(dir.path(), "HEAD~3..HEAD", None).unwrap();
        assert!(log.contains("symbols: 3 moved\n"), "{log}");
    }

    /// A move keeps its owner: `A::run` gone from one file and `B::run` new
    /// in another are a deletion and an addition, while a top-level
    /// function that changes file is a move.
    #[test]
    fn a_move_across_files_keeps_the_symbol_s_owner() {
        let dir = repo_with(&[
            (
                "a.ts",
                "class A {\n  run() {\n    return 1;\n  }\n}\n\nfunction helper() {\n  return 2;\n}\n",
            ),
            ("b.ts", "class B {\n  stop() {\n    return 3;\n  }\n}\n"),
        ]);
        write_files(
            dir.path(),
            &[
                ("a.ts", "class A {\n}\n"),
                (
                    "b.ts",
                    "class B {\n  stop() {\n    return 3;\n  }\n  run() {\n    return 1;\n  }\n}\n\nfunction helper() {\n  return 2;\n}\n",
                ),
            ],
        );
        let out = diff_at(dir.path(), Source::Uncommitted, None).unwrap();
        assert!(out.contains("[-]      A::run"), "{out}");
        assert!(out.contains("[+]      B::run"), "{out}");
        assert!(out.contains("[↦]      helper"), "{out}");
    }

    /// A file over the size cap is not searched for callers; when it names
    /// a changed symbol, the blast says so.
    #[test]
    fn diff_blast_names_a_big_file_it_did_not_search() {
        let limit = usize::try_from(tilth_core::program::source::MAX_FILE_SIZE).unwrap();
        let pad = "// padding line to push the file over the size limit\n".repeat(limit / 50 + 1);
        let big = format!("{pad}fn b() {{\n    hello();\n}}\n");
        let dir = repo_with(&[
            ("src/main.rs", "fn hello() {\n    1;\n}\n"),
            ("src/big.rs", &big),
        ]);
        write_files(
            dir.path(),
            &[("src/main.rs", "fn hello(n: u8) {\n    1;\n}\n")],
        );
        let out = diff_from(
            Source::Uncommitted,
            dir.path(),
            None,
            None,
            Some(WalkConfig::default()),
            0,
            None,
        )
        .unwrap();
        assert!(
            out.contains(
                "⚠ blast: 1 file over 500 KB contains `hello` and was not searched: src/big.rs"
            ),
            "{out}"
        );
    }

    /// Blast counts the callers under the caller's root, not under the whole
    /// repository the root sits in.
    #[test]
    fn diff_blast_counts_callers_under_root_only() {
        let calls = "fn caller() {\n    hello();\n}\n";
        let dir = repo_with(&[
            ("app/src/main.rs", "fn hello() {\n    1;\n}\n"),
            ("app/src/c.rs", calls),
            ("other/c.rs", calls),
        ]);
        write_files(
            dir.path(),
            &[("app/src/main.rs", "fn hello(n: u8) {\n    1;\n}\n")],
        );
        let out = diff_from(
            Source::Uncommitted,
            &dir.path().join("app"),
            None,
            None,
            Some(WalkConfig::default()),
            0,
            None,
        )
        .unwrap();
        assert!(
            out.contains("blast: `hello` signature changed — 1 caller may need updating"),
            "{out}"
        );
    }

    /// In log mode `file:function` keeps the commits that changed that
    /// function, and names only it.
    #[test]
    fn log_function_scope_keeps_commits_that_changed_the_function() {
        let dir = repo_with(&[(
            "src/a.rs",
            "fn alpha() {\n    1\n}\n\nfn beta() {\n    1\n}\n",
        )]);
        write_files(
            dir.path(),
            &[(
                "src/a.rs",
                "fn alpha() {\n    2\n}\n\nfn beta() {\n    1\n}\n",
            )],
        );
        commit_all(dir.path(), "touch alpha");
        write_files(
            dir.path(),
            &[(
                "src/a.rs",
                "fn alpha() {\n    2\n}\n\nfn beta() {\n    2\n}\n",
            )],
        );
        commit_all(dir.path(), "touch beta");
        let out = log_at(dir.path(), "HEAD~2..HEAD", Some("src/a.rs:beta")).unwrap();
        assert!(out.contains("1 commit,"), "{out}");
        assert!(
            out.contains("touch beta") && !out.contains("touch alpha"),
            "{out}"
        );
        assert!(out.contains("[~] beta") && !out.contains("alpha"), "{out}");
        let err = log_at(dir.path(), "HEAD~2..HEAD", Some("src/:beta")).unwrap_err();
        assert!(
            matches!(err, DiffError::FunctionInDirectory { .. }),
            "{err}"
        );
    }

    /// `dir:function` is refused in log mode whether or not a commit of the
    /// range touched the directory. Checked inside the commit loop, it was
    /// refused only then, and a range that never touched it logged nothing.
    #[test]
    fn log_refuses_a_function_in_a_directory_the_range_never_touched() {
        let dir = repo_with(&[
            ("src/a.rs", "fn alpha() {\n    1\n}\n"),
            ("lib/b.rs", "fn beta() {\n    1\n}\n"),
        ]);
        write_files(dir.path(), &[("src/a.rs", "fn alpha() {\n    2\n}\n")]);
        commit_all(dir.path(), "touch alpha");
        for scope in ["lib:beta", "lib/:beta"] {
            let err = log_at(dir.path(), "HEAD~1..HEAD", Some(scope)).unwrap_err();
            assert!(
                matches!(&err, DiffError::FunctionInDirectory { function, .. } if function == "beta"),
                "{scope}: {err}"
            );
        }
    }

    /// The overview's lines after its `# Diff:` header, whose token count
    /// grows with the output.
    fn after_header(out: &str) -> &str {
        out.split_once('\n').map_or("", |(_, rest)| rest)
    }

    /// `expand: N` keeps the overview as it is and adds, below it, the
    /// sections of the first N changed symbols, as a file scope prints them.
    #[test]
    fn expand_adds_the_first_changed_symbols_below_the_overview() {
        let three = |n: u8| {
            format!(
                "fn alpha() {{\n    {n}\n}}\n\nfn beta() {{\n    {n}\n}}\n\nfn gamma() {{\n    {n}\n}}\n"
            )
        };
        let dir = repo_with(&[("src/lib.rs", &three(1))]);
        write_files(dir.path(), &[("src/lib.rs", &three(2))]);
        let run = |expand| {
            diff_from(
                Source::Uncommitted,
                dir.path(),
                None,
                None,
                None,
                expand,
                None,
            )
            .unwrap()
        };
        let (plain, expanded) = (run(0), run(2));
        let sections = "
## [~] src/lib.rs:alpha — body changed (L1-3)
      1| fn alpha() {
  -   2|     1
  +   2|     2
      3| }

## [~] src/lib.rs:beta — body changed (L5-7)
      5| fn beta() {
  -   6|     1
  +   6|     2
      7| }
";
        assert_eq!(
            after_header(&expanded),
            format!("{}{sections}", after_header(&plain)),
            "{expanded}"
        );
    }

    /// A changed type whose every changed line sits in a changed member has
    /// no lines of its own to show, so it takes no place in the count.
    #[test]
    fn expand_skips_a_changed_symbol_with_no_lines_of_its_own() {
        let two = |n: u8| {
            format!(
                "struct S;\n\nimpl S {{\n    fn a() {{\n        {n}\n    }}\n\n    fn b() {{\n        {n}\n    }}\n}}\n"
            )
        };
        let dir = repo_with(&[("src/lib.rs", &two(1))]);
        write_files(dir.path(), &[("src/lib.rs", &two(2))]);
        let out = diff_from(Source::Uncommitted, dir.path(), None, None, None, 2, None).unwrap();
        assert!(
            out.contains("[~]      impl S"),
            "the impl must be a change: {out}"
        );
        assert!(
            out.contains("## [~] src/lib.rs:S::a — body changed"),
            "{out}"
        );
        assert!(
            out.contains("## [~] src/lib.rs:S::b — body changed"),
            "{out}"
        );
        assert!(!out.contains("src/lib.rs:impl S"), "{out}");
    }

    // ── untracked files (#507) ───────────────────────────────────────────────

    const NEW_RS: &str = "pub fn zz_new() {}\n\npub struct Thing;\n";

    fn uncommitted(dir: &Path) -> Changes {
        changes(&Source::Uncommitted, dir, None).unwrap()
    }

    /// `count` untracked files under `build/`, named in git's order.
    fn write_build_files(root: &Path, count: usize) {
        let names: Vec<String> = (0..count).map(|i| format!("build/gen_{i:03}.rs")).collect();
        let files: Vec<(&str, &str)> = names
            .iter()
            .map(|name| (name.as_str(), "fn generated() {}\n"))
            .collect();
        write_files(root, &files);
    }

    /// The reproduction of #507: a new file git does not track yet is an
    /// added file, with its definitions.
    #[test]
    fn an_untracked_file_is_an_added_file_with_its_definitions() {
        let dir = repo_with(&[("src/lib.rs", "fn old() {}\n")]);
        write_files(dir.path(), &[("src/new.rs", NEW_RS)]);

        let changes = uncommitted(dir.path());

        let [file] = changes.files.as_slice() else {
            panic!("{changes:#?}");
        };
        assert_eq!(file.path, Path::new("src/new.rs"));
        assert_eq!(file.status, FileStatus::Untracked);
        let lines = LineCounts {
            added: 3,
            removed: 0,
        };
        assert_eq!(file.lines, Some(lines));
        let symbols: Vec<(&str, bool)> = file
            .symbol_changes
            .iter()
            .map(|c| (c.name.as_str(), matches!(c.change, ChangeType::Added)))
            .collect();
        assert_eq!(symbols, [("zz_new", true), ("Thing", true)]);
        assert_eq!(changes.untracked_left_out, 0);
    }

    #[test]
    fn an_untracked_file_shows_beside_a_modified_tracked_file() {
        let dir = repo_with(&[("src/lib.rs", "fn old() {\n    1\n}\n")]);
        write_files(
            dir.path(),
            &[
                ("src/lib.rs", "fn old() {\n    2\n}\n"),
                ("src/new.rs", NEW_RS),
            ],
        );

        let files: Vec<(PathBuf, FileStatus)> = uncommitted(dir.path())
            .files
            .into_iter()
            .map(|f| (f.path, f.status))
            .collect();

        assert_eq!(
            files,
            [
                (PathBuf::from("src/lib.rs"), FileStatus::Modified),
                (PathBuf::from("src/new.rs"), FileStatus::Untracked)
            ]
        );
    }

    #[test]
    fn an_ignored_file_is_not_shown() {
        let dir = repo_with(&[(".gitignore", "*.log\nbuild/\n")]);
        write_files(dir.path(), &[("debug.log", "x\n")]);
        write_build_files(dir.path(), 2);

        let changes = uncommitted(dir.path());

        assert!(changes.files.is_empty(), "{changes:#?}");
        assert_eq!(changes.untracked_left_out, 0);
    }

    /// Git stages nothing it does not track, so a staged diff never shows an
    /// untracked file.
    #[test]
    fn a_staged_diff_leaves_untracked_files_out() {
        let dir = repo_with(&[("src/lib.rs", "fn old() {}\n")]);
        write_files(dir.path(), &[("src/new.rs", NEW_RS)]);

        let changes = changes(&Source::Staged, dir.path(), None).unwrap();

        assert!(changes.files.is_empty(), "{changes:#?}");
        assert_eq!(changes.untracked_left_out, 0);
    }

    /// A tree nobody ignored is read up to the cap, in git's order, and the
    /// rest are counted.
    #[test]
    fn untracked_files_past_the_cap_are_counted_not_read() {
        let dir = repo_with(&[("src/lib.rs", "fn old() {}\n")]);
        write_build_files(dir.path(), untracked::CAP + 3);

        let changes = uncommitted(dir.path());

        assert_eq!(changes.files.len(), untracked::CAP);
        assert_eq!(changes.files[0].path, Path::new("build/gen_000.rs"));
        assert_eq!(changes.untracked_left_out, 3);
        for source in [Source::Uncommitted, Source::Rev("HEAD".to_string())] {
            let out = diff_at(dir.path(), source, None).unwrap();
            assert!(out.contains(" — 100 files; symbols: 100 new (~"), "{out}");
            assert!(out.contains("⚠ 3 more untracked files not shown"), "{out}");
        }
    }

    /// A scope picks the untracked files it names before the cap, so a file
    /// past the cap of the whole tree is still found.
    #[test]
    fn scope_names_an_untracked_file_past_the_cap() {
        let dir = repo_with(&[("src/lib.rs", "fn old() {}\n")]);
        write_build_files(dir.path(), untracked::CAP + 3);
        write_files(dir.path(), &[("src/new.rs", NEW_RS)]);
        let top = git::toplevel(dir.path()).unwrap();
        let scope = ScopeSpec::new("src/new.rs", dir.path(), Some(&top));

        let changes = changes(&Source::Uncommitted, dir.path(), Some(&scope)).unwrap();

        let paths: Vec<&Path> = changes.files.iter().map(|f| f.path.as_path()).collect();
        assert_eq!(paths, [Path::new("src/new.rs")]);
        assert_eq!(changes.untracked_left_out, 0);
        let out = diff_at(dir.path(), Source::Uncommitted, Some("src/new.rs:zz_new")).unwrap();
        assert!(out.contains("zz_new"), "{out}");
    }

    #[test]
    fn an_untracked_file_over_the_size_limit_is_named_not_read() {
        let dir = repo_with(&[("src/lib.rs", "fn old() {}\n")]);
        let filler = "// filler line\n".repeat(40_000);
        let big = format!("{filler}fn hidden() {{}}\n");
        assert!(big.len() as u64 > tilth_core::program::source::MAX_FILE_SIZE);
        write_files(dir.path(), &[("src/big.rs", &big)]);

        let changes = uncommitted(dir.path());

        let [file] = changes.files.as_slice() else {
            panic!("{changes:#?}");
        };
        assert!(file.symbol_changes.is_empty(), "{file:#?}");
        assert!(file.other_lines.is_empty(), "{file:#?}");
        assert_eq!(
            file.read_error.as_ref().map(ToString::to_string).as_deref(),
            Some("larger than the 500 KB read limit")
        );
    }

    #[test]
    fn an_untracked_binary_file_is_named_not_read() {
        let dir = repo_with(&[("src/lib.rs", "fn old() {}\n")]);
        fs::write(dir.path().join("logo.png"), b"\x89PNG\0\x01\x02").unwrap();

        let changes = uncommitted(dir.path());

        let [file] = changes.files.as_slice() else {
            panic!("{changes:#?}");
        };
        assert!(file.is_binary, "{file:#?}");
        assert_eq!(file.status, FileStatus::Untracked);
        assert_eq!(file.lines, None);
    }

    /// Blast reads an untracked file as any added file: its callers count,
    /// and the file is listed.
    #[test]
    fn blast_reads_an_untracked_file_as_any_added_file() {
        let dir = repo_with(&[("src/lib.rs", "pub fn hello(a: i32) {}\n")]);
        write_files(
            dir.path(),
            &[
                ("src/lib.rs", "pub fn hello(a: i32, b: i32) {}\n"),
                ("src/new.rs", "fn call() {\n    hello(1, 2);\n}\n"),
            ],
        );

        let out = run_diff_in(dir.path(), Source::Uncommitted, None, None, true, None).unwrap();

        assert!(
            out.contains("\n## src/new.rs (+3/−0, untracked, 1 symbol)\n"),
            "{out}"
        );
        assert!(
            out.contains("blast: `hello` signature changed — 1 caller may need updating"),
            "{out}"
        );
    }

    /// The overview at the start of a session and the uncommitted diff count
    /// the same files: tracked changes, staged ones, and each untracked file,
    /// also inside a new directory.
    #[test]
    fn the_diff_and_the_overview_count_the_same_uncommitted_files() {
        let dir = repo_with(&[("src/lib.rs", "fn old() {\n    1\n}\n")]);
        write_files(
            dir.path(),
            &[
                ("src/lib.rs", "fn old() {\n    2\n}\n"),
                ("staged.rs", "fn staged() {}\n"),
                ("new.rs", NEW_RS),
                ("tools/a.rs", "fn a() {}\n"),
                ("tools/b.rs", "fn b() {}\n"),
            ],
        );
        git(dir.path(), &["add", "staged.rs"]);

        let files = uncommitted(dir.path()).files.len();
        let overview = crate::overview::fingerprint(
            dir.path(),
            WalkConfig::default(),
            std::time::Instant::now() + std::time::Duration::from_secs(60),
        );

        assert_eq!(files, 5);
        assert!(
            overview
                .text
                .contains(&format!(", {files} uncommitted files")),
            "{}",
            overview.text
        );
    }

    // ── what a changed file says of itself ───────────────────────────────────

    /// A commit that changes one file of each kind, and a working tree with
    /// two untracked files and one no side of which is UTF-8.
    fn repo_with_each_kind_of_change() -> tempfile::TempDir {
        let dir = repo_with(&[
            ("code.rs", "fn f() {\n    1\n}\n"),
            ("comment.rs", "// one\nfn f() {}\n"),
            ("notes.md", "# Notes\n\none\n"),
            ("data.toml", "a = 1\n"),
            ("package-lock.json", "{\n  \"a\": 1\n}\n"),
            ("logo.png", "PNG\0one"),
            ("gone.png", "PNG\0gone"),
            ("before.rs", "fn renamed() {}\n"),
            ("before.md", "one\ntwo\nthree\nfour\nfive\n"),
            ("run.sh", "echo run\n"),
            ("gone.rs", "fn gone() {}\n"),
            ("latin1.rs", "fn f() {}\n"),
        ]);
        let p = dir.path();
        // A submodule: git diffs the commit it names and holds no text of it.
        let submodule = |commit: &str| {
            let info = format!("160000,{},sub", commit.repeat(40));
            git(p, &["update-index", "--add", "--cacheinfo", &info]);
            fs::create_dir_all(p.join("sub")).unwrap();
        };
        submodule("1");
        git(p, &["commit", "-q", "-m", "a submodule"]);
        write_files(
            p,
            &[
                ("code.rs", "fn f() {\n    2\n}\n"),
                ("comment.rs", "// two\n// lines\nfn f() {}\n"),
                ("notes.md", "# Notes\n\ntwo\nthree\n"),
                ("data.toml", "a = 2\n"),
                ("package-lock.json", "{\n  \"a\": 2\n}\n"),
                ("logo.png", "PNG\0two"),
                ("new.png", "PNG\0new"),
                ("after.rs", "fn renamed() {}\n"),
                ("after.md", "one\ntwo\nthree\nfour\nsix\n"),
                ("fresh.rs", "fn fresh() {}\n"),
                ("empty.txt", ""),
            ],
        );
        for gone in ["gone.png", "gone.rs", "before.rs", "before.md"] {
            fs::remove_file(p.join(gone)).unwrap();
        }
        git(p, &["add", "-A"]);
        git(p, &["update-index", "--chmod=+x", "run.sh"]);
        submodule("2");
        git(p, &["commit", "-q", "-m", "change each kind"]);
        write_files(
            p,
            &[
                ("untracked.rs", "fn new() {}\n"),
                ("untracked.png", "PNG\0"),
            ],
        );
        fs::write(p.join("latin1.rs"), b"fn f() {} // \xe9\n").unwrap();
        dir
    }

    /// Every kind of changed file says that it changed and how, in the
    /// overview, in its own diff and in a log. A row is the file's path and
    /// what stands after it; the symbols follow where some changed.
    #[test]
    fn each_kind_of_changed_file_says_how_it_changed() {
        const COMMITTED: [(&str, &str, &str); 15] = [
            ("code.rs (+1/−1", ", 1 symbol)", "):  [~] f"),
            ("comment.rs (+2/−1", ")", ")"),
            ("notes.md (+2/−1", ")", ")"),
            ("data.toml (+1/−1", ")", ")"),
            ("package-lock.json (+1/−1, generated", ")", ")"),
            ("logo.png (binary, changed", ")", ")"),
            ("new.png (binary, new", ")", ")"),
            ("gone.png (binary, deleted", ")", ")"),
            ("after.rs (+0/−0, renamed from before.rs", ")", ")"),
            ("after.md (+1/−1, renamed from before.md", ")", ")"),
            ("run.sh (+0/−0, mode 100644→100755", ")", ")"),
            ("fresh.rs (+1/−0, new", ", 1 symbol)", "):  [+] fresh"),
            ("empty.txt (+0/−0, new", ")", ")"),
            ("gone.rs (+0/−1, deleted", ", 1 symbol)", "):  [-] gone"),
            // The reason that follows is git's own words.
            ("sub (+1/−1, symbols unavailable: ", "", ""),
        ];
        const IN_THE_WORKING_TREE: [(&str, &str); 3] = [
            ("untracked.rs (+1/−0, untracked", ", 1 symbol)"),
            ("untracked.png (binary, untracked", ")"),
            ("latin1.rs (+1/−1", ", 1 symbol)"),
        ];
        let dir = repo_with_each_kind_of_change();
        let p = dir.path();
        let overview_and_detail = |source: fn() -> Source, what: &str, symbols: &str| {
            let overview = diff_at(p, source(), None).unwrap();
            let line = format!("\n## {what}{symbols}");
            assert!(overview.contains(&line), "{line:?} in:\n{overview}");
            let (path, _) = what.split_once(' ').unwrap();
            let detail = diff_at(p, source(), Some(path)).unwrap();
            let head = format!("# Diff: {what}{symbols}");
            assert!(detail.starts_with(&head), "{head:?} in:\n{detail}");
        };

        let log = log_at(p, "HEAD~1..HEAD", None).unwrap();
        for (what, symbols, named) in COMMITTED {
            overview_and_detail(last_commit, what, symbols);
            let line = format!("\n  {what}{named}");
            assert!(log.contains(&line), "{line:?} in:\n{log}");
        }
        for (what, symbols) in IN_THE_WORKING_TREE {
            overview_and_detail(|| Source::Uncommitted, what, symbols);
            overview_and_detail(|| Source::Rev("HEAD".to_string()), what, symbols);
        }
    }

    /// A file of a pair and of a patch says the same as one of a commit.
    #[test]
    fn a_pair_and_a_patch_show_a_text_file_s_line_counts() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        let patch = "--- a/y.toml\n+++ b/y.toml\n@@ -1 +1,2 @@\n-a = 1\n+a = 2\n+b = 3\n";
        write_files(
            p,
            &[
                ("x.toml", "a = 1\n"),
                ("y.toml", "a = 2\nb = 3\n"),
                ("change.patch", patch),
            ],
        );
        for source in [
            Source::Files(PathBuf::from("x.toml"), PathBuf::from("y.toml")),
            Source::Patch(p.join("change.patch")),
        ] {
            let out = diff_at(p, source, None).unwrap();
            assert!(out.contains("\n## y.toml (+2/−1)\n"), "{out}");
        }
    }

    /// The header counts files as files and symbols as symbols, each kind of
    /// change by its own word, so its numbers add up from the lines below.
    #[test]
    fn the_header_counts_files_and_each_kind_of_symbol_change() {
        let before = [
            (
                "a.rs",
                "fn edited() {\n    1\n}\n\nfn gone() {\n    let x = 5;\n    x * x\n}\n\nfn moves() {}\n",
            ),
            ("b.rs", "fn stays() {}\n"),
            ("notes.md", "one\n"),
        ];
        let after = [
            ("a.rs", "fn edited() {\n    2\n}\n"),
            ("b.rs", "fn stays() {}\n\nfn moves() {}\n\nstruct Fresh;\n"),
            ("notes.md", "two\n"),
        ];
        let dir = repo_with(&before);
        write_files(dir.path(), &after);
        commit_all(dir.path(), "each kind");

        let overview = diff_at(dir.path(), last_commit(), None).unwrap();
        let counts = "3 files; symbols: 1 changed, 1 new, 1 deleted and 1 moved";
        let head = format!("# Diff: HEAD~1..HEAD — {counts} (~");
        assert!(overview.starts_with(&head), "{overview}");
        for (marker, n) in [("[~]", 1), ("[+]", 1), ("[-]", 1), ("[↦]", 2)] {
            assert_eq!(overview.matches(marker).count(), n, "{marker}: {overview}");
        }
        let log = log_at(dir.path(), "HEAD~1..HEAD", None).unwrap();
        let head = format!("# Log: HEAD~1..HEAD — 1 commit, {counts}\n");
        assert!(log.starts_with(&head), "{log}");

        let notes = diff_from(last_commit(), dir.path(), None, Some("two"), None, 0, None).unwrap();
        assert!(notes.contains(" — 1 file (~"), "{notes}");
    }

    /// One file's diff names the symbols that changed and no other.
    #[test]
    fn a_file_s_diff_leaves_out_its_unchanged_symbols() {
        let source =
            |n: u8| format!("use std::io;\n\nconst KEPT: u8 = 1;\n\nfn edited() {{\n    {n}\n}}\n");
        let dir = repo_with(&[("src/a.rs", &source(1))]);
        write_files(dir.path(), &[("src/a.rs", &source(2))]);
        let out = diff_at(dir.path(), Source::Uncommitted, Some("src/a.rs")).unwrap();
        let headings: Vec<&str> = out.lines().filter(|l| l.starts_with("## ")).collect();
        assert_eq!(headings, ["## [~] edited — body changed (L5-7)"], "{out}");
        assert!(!out.contains("unchanged"), "{out}");
    }

    /// A diff against the working tree lists the files git does not track,
    /// whatever revision its old side is. A range between two revisions
    /// reads no working tree.
    #[test]
    fn a_revision_against_the_working_tree_lists_untracked_files() {
        let dir = repo_with(&[("src/lib.rs", "fn old() {}\n")]);
        write_files(
            dir.path(),
            &[("src/lib.rs", "fn old() {}\n\nfn more() {}\n")],
        );
        commit_all(dir.path(), "second");
        write_files(dir.path(), &[("src/new.rs", NEW_RS)]);

        let names_it = |source: &str| {
            let out = diff_at(dir.path(), Source::Rev(source.to_string()), None).unwrap();
            out.contains("## src/new.rs (")
        };
        for (source, listed) in [
            ("HEAD", true),
            ("HEAD~1", true),
            ("HEAD~1..HEAD", false),
            ("HEAD~1...HEAD", false),
            ("HEAD..", false),
        ] {
            assert_eq!(names_it(source), listed, "{source}");
        }
    }
}

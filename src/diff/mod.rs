pub mod format;
pub mod matching;
pub mod overlay;
pub mod parse;
mod untracked;

use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use rayon::prelude::*;

use tilth_core::error::TilthError;
use tilth_core::search::walk::{Walk, WalkConfig};
use tilth_core::shown;
use tilth_core::source::OpenFile;
use tilth_core::types::OutlineKind;

use crate::git::{self, Git, GitError};
use crate::read;

#[derive(Debug)]
pub enum DiffSource {
    GitUncommitted,
    GitStaged,
    GitRef(String),
    Files(PathBuf, PathBuf),
    Patch(PathBuf),
    Log(String),
}

#[derive(Debug)]
pub struct FileDiff {
    pub path: PathBuf,
    /// The old side's path, when the patch names it apart from `path`: a
    /// rename, or a file of a pair outside git.
    pub old_path: Option<PathBuf>,
    pub status: FileStatus,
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

#[derive(Debug)]
pub struct DiffSymbol {
    pub entry: tilth_core::types::OutlineEntry,
    pub identity: SymbolIdentity,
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

/// First and last line of a symbol, 1-based and inclusive.
pub type Span = (u32, u32);

#[derive(Debug)]
pub struct SymbolChange {
    pub name: String,
    /// The enclosing types and modules, joined by `::`. Empty at top level.
    pub parent: String,
    pub kind: OutlineKind,
    pub change: ChangeType,
    pub match_confidence: MatchConfidence,
    pub old_span: Option<Span>,
    pub new_span: Option<Span>,
    pub old_sig: Option<String>,
    pub new_sig: Option<String>,
    /// The patch lines inside this symbol and inside no smaller changed one.
    pub lines: Vec<DiffLine>,
}

impl SymbolChange {
    /// `Type::method` for a member, the bare name at top level. Two methods
    /// of the same name in different types stay apart.
    #[must_use]
    pub fn qualified_name(&self) -> String {
        if self.parent.is_empty() {
            self.name.clone()
        } else {
            format!("{}::{}", self.parent, self.name)
        }
    }

    /// Whether `name` names this symbol: its qualified name, spelled with
    /// `::` or `.`, or its bare name.
    #[must_use]
    pub fn answers_to(&self, name: &str) -> bool {
        self.name == name || self.qualified_name() == name.replace('.', "::")
    }

    /// The span to show: the new one, or the old one for a symbol that is gone.
    #[must_use]
    pub fn span(&self) -> Span {
        self.new_span.or(self.old_span).unwrap_or((0, 0))
    }
}

#[derive(Debug, Clone)]
pub enum ChangeType {
    Added,
    Deleted,
    BodyChanged,
    SignatureChanged,
    Renamed { old_name: String },
    Moved { old_path: PathBuf },
    RenamedAndMoved { old_name: String, old_path: PathBuf },
    Unchanged,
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
    pub symbol_changes: Vec<SymbolChange>,
    /// Patch lines outside every changed symbol: all of them for a file
    /// with no outline.
    pub other_lines: Vec<DiffLine>,
    /// Added and removed lines in the file's patch.
    pub added: usize,
    pub removed: usize,
    pub conflicts: Vec<Conflict>,
    /// A lockfile or other generated file, summarized by its line counts.
    pub is_generated: bool,
    pub is_binary: bool,
    /// Why the file has no symbols when a side of it could not be read.
    pub read_error: Option<String>,
    /// Git does not track the file yet: an uncommitted diff shows it as
    /// added.
    pub untracked: bool,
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

/// Resolve the diff source from CLI/MCP parameters.
///
/// Priority: patch > log > a+b > source > default (uncommitted).
/// Returns an error if only one of `a` or `b` is provided.
pub fn resolve_source(
    source: Option<&str>,
    a: Option<&str>,
    b: Option<&str>,
    patch: Option<&str>,
    log: Option<&str>,
) -> Result<DiffSource, String> {
    // `source` and `log` name a revision or range and go to git as
    // arguments. One that starts with `-` would be read as an option, and
    // `--output=<path>` makes git overwrite that file.
    for (name, value) in [("source", source), ("log", log)] {
        if value.is_some_and(|v| v.starts_with('-')) {
            return Err(format!(
                "{name} must not start with '-': name a revision or range such as \
                 HEAD~1 or main..feature"
            ));
        }
    }
    if let Some(p) = patch {
        return Ok(DiffSource::Patch(PathBuf::from(p)));
    }
    if let Some(l) = log {
        return Ok(DiffSource::Log(l.to_string()));
    }
    match (a, b) {
        (Some(fa), Some(fb)) => return Ok(DiffSource::Files(PathBuf::from(fa), PathBuf::from(fb))),
        (Some(_), None) | (None, Some(_)) => {
            return Err("both --a and --b must be provided together".to_string());
        }
        (None, None) => {}
    }
    if let Some(s) = source {
        let ds = match s {
            "staged" => DiffSource::GitStaged,
            "uncommitted" | "working" => DiffSource::GitUncommitted,
            r => DiffSource::GitRef(expand_parent_shorthand(r)?),
        };
        return Ok(ds);
    }
    Ok(DiffSource::GitUncommitted)
}

/// Spell git's parent shorthands as the range they mean, so the patch and
/// the content of both sides come from the same two revisions: `X^!` and
/// `X^-` are `X^..X`, and `X^-N` is `X^N..X`. `X^@` names every parent of
/// `X` and no second side, so it is refused. Any other revision is kept.
fn expand_parent_shorthand(rev: &str) -> Result<String, String> {
    if let Some(commit) = rev.strip_suffix("^@") {
        return Err(format!(
            "'{rev}' names every parent of a commit; use {commit}^! to see what the commit changed"
        ));
    }
    if let Some(commit) = rev.strip_suffix("^!") {
        return Ok(format!("{commit}^..{commit}"));
    }
    if let Some((commit, n)) = rev.rsplit_once("^-") {
        if n.bytes().all(|b| b.is_ascii_digit()) {
            let n = if n.is_empty() { "1" } else { n };
            return Ok(format!("{commit}^{n}..{commit}"));
        }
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
fn resolve_sides(source: &DiffSource, repo: &Path) -> Result<Sides, GitError> {
    let or_head = |rev: &str| {
        if rev.is_empty() {
            "HEAD".to_string()
        } else {
            rev.to_string()
        }
    };
    Ok(match source {
        DiffSource::GitUncommitted => Sides {
            old: Side::Rev(head_or_empty_tree(repo)?),
            new: Side::WorkingTree,
        },
        DiffSource::GitStaged => Sides {
            old: Side::Rev(head_or_empty_tree(repo)?),
            new: Side::Index,
        },
        DiffSource::GitRef(r) => {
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
        DiffSource::Files(a, b) => Sides {
            old: Side::File(a.clone()),
            new: Side::File(b.clone()),
        },
        DiffSource::Patch(_) | DiffSource::Log(_) => Sides {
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
fn run_git_diff(source: &DiffSource, sides: &Sides, repo: &Path) -> Result<String, String> {
    match source {
        DiffSource::Log(_) => {
            return Err("log mode should not call run_git_diff directly".to_string());
        }
        DiffSource::Patch(path) => {
            // A patch may come through a pipe, as `--patch <(git diff)`
            // hands it over, so this read waits for the writer on purpose.
            #[expect(
                clippy::disallowed_methods,
                reason = "by design: a patch may come through a pipe, so this read waits for its writer"
            )]
            let content = std::fs::read_to_string(path)
                .map_err(|e| format!("failed to read patch file: {e}"))?;
            return Ok(content);
        }
        // `git diff --no-index` exits 1 for a file it cannot access, the
        // code it also gives for files that differ, so its patch would be
        // empty and read as "No changes." (#358). Each side opens first.
        DiffSource::Files(fa, fb) => {
            for path in [fa, fb] {
                open_side(&repo.join(path)).map_err(|e| e.to_string())?;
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
    let git = match source {
        DiffSource::GitUncommitted => {
            // working tree vs HEAD (unstaged + staged)
            let Side::Rev(head) = &sides.old else {
                return Err("an uncommitted diff compares with a revision".to_string());
            };
            git.revision(head)
        }
        DiffSource::GitStaged => git.args(&["--staged"]),
        DiffSource::GitRef(r) => git.revision(r),
        // `git diff --no-index` exits 1 when the files differ. Any other
        // failure is an error.
        DiffSource::Files(fa, fb) => git.args(&["--no-index"]).path(fa).path(fb).success_on(1),
        // Patch and Log are handled above
        DiffSource::Patch(_) | DiffSource::Log(_) => unreachable!(),
    };
    git.run().map_err(|e| e.to_string())
}

/// Open one side of a file pair the way a read opens it, so a side that is
/// missing or unreadable fails with the read's error. A directory is left to
/// git, which walks it.
fn open_side(path: &Path) -> Result<(), TilthError> {
    let meta = fs::metadata(path).map_err(|e| read::path_error(path, e))?;
    if !meta.is_dir() {
        OpenFile::open(path).map_err(|e| read::path_error(path, e))?;
    }
    Ok(())
}

/// Parse a patch and build one overlay per file, then match moves across
/// files.
fn build_overlays(raw: &str, sides: &Sides, repo: &Path) -> Vec<FileOverlay> {
    let mut overlays = patch_overlays(raw, sides, repo);
    overlay::cross_file_matching(&mut overlays);
    overlays
}

/// One overlay per file of a patch, before moves are matched across files.
fn patch_overlays(raw: &str, sides: &Sides, repo: &Path) -> Vec<FileOverlay> {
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
/// them. An uncommitted diff adds the untracked files `scope` names.
fn changes(source: &DiffSource, repo: &Path, scope: Option<&ScopeSpec>) -> Result<Changes, String> {
    let sides = resolve_sides(source, repo).map_err(|e| e.to_string())?;
    let raw = run_git_diff(source, &sides, repo)?;
    let mut files = patch_overlays(&raw, &sides, repo);
    // A patch with text in it but no file header is not a clean result.
    if let DiffSource::Patch(path) = source {
        if files.is_empty() && !raw.trim().is_empty() {
            return Err(format!(
                "{} names no file: a unified diff has a `--- ` and a `+++ ` line before each file's hunks",
                shown::path(path)
            ));
        }
    }
    let mut untracked_left_out = 0;
    if matches!(source, DiffSource::GitUncommitted) {
        let named = |path: &Path| scope.is_none_or(|spec| spec.hit_path(path, None).is_some());
        let untracked = untracked::untracked(repo, &sides, named).map_err(|e| e.to_string())?;
        files.extend(untracked.files);
        untracked_left_out = untracked.left_out;
    }
    overlay::cross_file_matching(&mut files);
    Ok(Changes {
        files,
        untracked_left_out,
    })
}

/// Full diff orchestrator — parse → overlay → format pipeline.
///
/// `base` is the caller's checkout: the CLI's working directory, or the MCP
/// call's `root` or the server's root. It picks the repository every git
/// command and working-tree read runs in, a file pair or patch diff runs
/// git there too, and a relative `scope` resolves against it. A `scope`
/// outside that repository diffs the repository it lies in.
///
/// `blast` warns about the callers of each symbol whose signature changed,
/// found by a walk that `blast` configures; `None` skips the warnings.
///
/// `expand` adds the patch lines of the first `expand` changed symbols below
/// an overview. A file scope already shows every symbol's lines, and a log
/// lists symbols only, so neither takes it.
pub fn diff(
    source: &DiffSource,
    base: &Path,
    scope: Option<&str>,
    search: Option<&str>,
    blast: Option<WalkConfig>,
    expand: usize,
    budget: Option<u64>,
) -> Result<String, String> {
    // Git prints paths from the top of the repository, so every git command
    // and working-tree read runs there, even from a subdirectory.
    let (callers_root, toplevel) = match source {
        DiffSource::Files(..) | DiffSource::Patch(_) => (base.to_path_buf(), None),
        _ => {
            let (callers_root, top) = checkout(base, scope)?;
            (callers_root, Some(top))
        }
    };
    let repo = toplevel.as_deref().unwrap_or(base);
    let scope = scope.map(|s| ScopeSpec::new(s, base, toplevel.as_deref()));

    // Log mode has its own pipeline.
    if let DiffSource::Log(range) = source {
        return diff_log(range, repo, scope.as_ref(), budget);
    }

    let Changes {
        mut files,
        untracked_left_out,
    } = changes(source, repo, scope.as_ref())?;
    if files.is_empty() && scope.is_none() {
        return Ok("No changes.".to_string());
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
            Selection::Nothing => return Ok(format!("No changes in {}.", spec.raw)),
        }
    }
    // Signature warnings count every selected file, before the search
    // filter narrows them.
    let mut warnings = overlay::signature_warnings(&files);
    if untracked_left_out > 0 && !detail {
        warnings.push(format!(
            "{untracked_left_out} more untracked {} not shown; narrow with scope",
            crate::format::noun(untracked_left_out, "file", "files")
        ));
    }

    if let Some(term) = search {
        files.retain_mut(|o| keep_search_matches(o, term));
        if files.is_empty() {
            return Ok(format!("No changes matching '{term}'."));
        }
    }
    let overlays = files;

    if let Some(walk) = blast {
        // Callers are counted under the caller's root, which may sit below
        // the repository top that git commands run in, or under the
        // scope's repository when the scope lies outside the root's.
        let mut blast_warnings = compute_blast(&overlays, &callers_root, walk);
        warnings.append(&mut blast_warnings);
    }

    let label = source_label(source);
    let mut output = if detail {
        detail_fn.map_or_else(
            || format::format_file_detail(&overlays[0], &warnings, budget),
            |f| format::format_function_detail(&overlays[0], f, budget),
        )
    } else {
        format::format_overview(&overlays, &warnings, &label, expand, budget)
    };

    // Conflict detection for uncommitted diffs. Git writes conflict markers
    // only into files it tracks.
    if matches!(source, DiffSource::GitUncommitted) {
        let mut all_conflicts = Vec::new();
        for overlay in overlays.iter().filter(|o| !o.untracked) {
            let conflicts = overlay::detect_conflicts(&overlay.path, repo);
            if !conflicts.is_empty() {
                all_conflicts.push((&overlay.path, conflicts));
            }
        }
        if !all_conflicts.is_empty() {
            for (path, conflicts) in &all_conflicts {
                output.push('\n');
                output.push_str(&format::format_conflicts(conflicts, path));
            }
            if let Some(b) = budget {
                output = crate::budget::apply(&output, b);
            }
        }
    }

    Ok(output)
}

/// The directory blast counts callers under, and the repository top a git
/// diff runs at.
///
/// `base` (the caller's checkout) picks the repository. A scope
/// that lies outside it names its own instead: a scope in another worktree
/// diffs that worktree, and blast counts callers there (#321).
fn checkout(base: &Path, scope: Option<&str>) -> Result<(PathBuf, PathBuf), String> {
    let top = git::toplevel(base);
    let Some((path, _)) = scope.map(split_function) else {
        return top
            .map(|t| (base.to_path_buf(), t))
            .map_err(|e| e.to_string());
    };
    let full = lexical_normalize(&base.join(path));
    if let Ok(t) = top {
        if relative_to(&full, &t).is_some() {
            return Ok((base.to_path_buf(), t));
        }
    }
    // A scope may name a file or directory the diff removed, so its
    // repository is found from the nearest directory that still exists.
    let dir = full.ancestors().find(|a| a.is_dir()).unwrap_or(base);
    let top = git::toplevel(dir).map_err(|e| format!("scope '{path}': {e}"))?;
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
    fn function_needs_a_file(&self, function: &str) -> String {
        format!(
            "'{}' is a directory; `{function}` needs a file scope such as path/to/file.rs:{function}",
            self.raw
        )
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
    ) -> Result<Selection, String> {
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
                let names: Vec<String> = many
                    .iter()
                    .map(|(_, _, o)| shown::path(&o.path).to_string())
                    .collect();
                return Err(format!(
                    "'{}' matches {} changed files: {}. Give the path from the repository root.",
                    self.raw,
                    names.len(),
                    names.join(", ")
                ));
            }
        }
        // With no repository top, an absolute scope matches no path, so its
        // existing on disk says nothing about the diff.
        if self.from_top.is_none() && self.suffix.is_none() {
            return Err(format!(
                "'{}' is an absolute path, and a patch or file-pair diff has no repository \
                 to place it in. Give the path as the diff names it.",
                self.raw
            ));
        }
        if self.exists || self.is_dir {
            return Ok(Selection::Nothing);
        }
        Err(format!("'{}' not found in diff", self.raw))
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
    let top = std::fs::canonicalize(top).unwrap_or_else(|_| top.to_path_buf());
    let mut existing = path;
    let mut missing: Vec<&std::ffi::OsStr> = Vec::new();
    let resolved = loop {
        if let Ok(p) = std::fs::canonicalize(existing) {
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
fn source_label(source: &DiffSource) -> String {
    match source {
        DiffSource::GitUncommitted => "uncommitted".to_string(),
        DiffSource::GitStaged => "staged".to_string(),
        DiffSource::GitRef(r) => r.clone(),
        DiffSource::Files(a, b) => format!("{} vs {}", shown::path(a), shown::path(b)),
        DiffSource::Patch(p) => format!("patch: {}", shown::path(p)),
        DiffSource::Log(r) => format!("log: {r}"),
    }
}

/// Keep the changed symbols whose name or diff lines contain the search term
/// (case-insensitive). Returns whether the file still has one, or has the
/// term in its lines outside symbols.
fn keep_search_matches(overlay: &mut FileOverlay, term: &str) -> bool {
    let term = term.to_lowercase();
    let has_term = |lines: &[DiffLine]| {
        lines
            .iter()
            .any(|l| l.content.to_lowercase().contains(&term))
    };
    overlay.symbol_changes.retain(|c| {
        !matches!(c.change, ChangeType::Unchanged)
            && (c.qualified_name().to_lowercase().contains(&term) || has_term(&c.lines))
    });
    !overlay.symbol_changes.is_empty() || has_term(&overlay.other_lines)
}

/// Find callers of signature-changed symbols under `scope` and return
/// warnings. `scope` is the caller's root, or the cwd without one.
fn compute_blast(overlays: &[FileOverlay], scope: &Path, walk: WalkConfig) -> Vec<String> {
    let sig_changed: HashSet<String> = overlays
        .iter()
        .flat_map(|o| o.symbol_changes.iter())
        .filter(|c| matches!(c.change, ChangeType::SignatureChanged))
        .map(|c| c.name.clone())
        .collect();

    if sig_changed.is_empty() {
        return Vec::new();
    }

    let bloom = tilth_core::index::bloom::BloomFilterCache::new();

    // Each name stops at the same bound as a write's blast radius, so a
    // diff stays fast on a huge tree; that count then says it is a lower
    // bound, and the other names are still counted in full.
    let limits: std::collections::HashMap<String, usize> = sig_changed
        .iter()
        .map(|name| (name.clone(), crate::search::blast::BLAST_STOP_AFTER))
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
    let held = crate::search::names_phrase(sig_changed.iter().map(String::as_str));
    let skipped = crate::search::skipped_files_note(
        &walked.skipped_large,
        crate::types::Skipped::OverParseLimit,
        &held,
        scope,
    );
    // Sorted by name so the lines come out in the same order every run.
    let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for file in walked.per_file {
        for (target, n) in file {
            *counts.entry(target).or_default() += n;
        }
    }
    counts
        .into_iter()
        .map(|(name, count)| {
            let at_least = if walked.retired.contains(&name) {
                "at least "
            } else {
                ""
            };
            format!(
                "blast: `{name}` signature changed — {at_least}{count} {} may need updating",
                crate::format::noun(count, "caller", "callers")
            )
        })
        .chain(skipped.map(|sentence| format!("blast: {sentence}")))
        .collect()
}

/// Log mode pipeline: run per-commit diffs and format as commit summaries.
fn diff_log(
    range: &str,
    repo: &Path,
    scope: Option<&ScopeSpec>,
    budget: Option<u64>,
) -> Result<String, String> {
    // A directory known before any commit is read is refused once, here,
    // whether or not the range touched it.
    if let Some(spec) = scope {
        if let Some(f) = &spec.function {
            if spec.is_dir || spec.is_dir_on_disk {
                return Err(spec.function_needs_a_file(f));
            }
        }
    }

    // Fields end in NUL so a subject may hold any other character; the
    // subject comes last because only it may be empty or hold spaces.
    let stdout = Git::new(repo, "log")
        .args(&["--format=%H%x00%P%x00%at%x00%an%x00%s"])
        .revision(range)
        .run()
        .map_err(|e| e.to_string())?;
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
                empty = Some(git::empty_tree(repo).map_err(|e| e.to_string())?);
            }
            empty.clone().unwrap_or_default()
        };
        let commit_source = DiffSource::GitRef(format!("{parent}..{hash}"));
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
        return Ok("No commits found.".to_string());
    }

    Ok(format::format_log(&summaries, range, budget))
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
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    /// Every git call that takes a caller's revision ends option parsing
    /// before it, so a revision that reaches git without passing through
    /// `resolve_source` still cannot act as an option. `--output=<path>` would
    /// otherwise make git overwrite that file.
    #[test]
    fn git_revision_arguments_cannot_act_as_options() {
        let repo = setup_test_repo();
        let outside = tempfile::tempdir().expect("failed to create tempdir");
        let victim = outside.path().join("victim.txt");
        let injected = format!("--output={}", victim.display());

        std::fs::write(&victim, "keep me\n").unwrap();
        let source = DiffSource::GitRef(injected.clone());
        let sides = resolve_sides(&source, repo.path()).unwrap();
        let _ = run_git_diff(&source, &sides, repo.path());
        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "keep me\n",
            "git diff"
        );

        std::fs::write(&victim, "keep me\n").unwrap();
        let _ = diff_log(&injected, repo.path(), None, None);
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
        let dir = tempfile::tempdir().expect("failed to create tempdir");
        let p = dir.path();

        git(p, &["init"]);
        git(p, &["config", "user.email", "test@test.com"]);
        git(p, &["config", "user.name", "Test"]);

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

    /// Run a git command in the given directory.
    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@test.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@test.com")
            .output()
            .expect("failed to run git");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// Run `diff()` for the checkout at `dir`.
    fn run_diff_in(
        dir: &Path,
        source: &DiffSource,
        scope: Option<&str>,
        search: Option<&str>,
        blast: bool,
        budget: Option<u64>,
    ) -> Result<String, String> {
        diff(
            source,
            dir,
            scope,
            search,
            blast.then_some(WalkConfig::default()),
            0,
            budget,
        )
    }

    // 1. test_empty_diff
    #[test]
    fn test_empty_diff() {
        let dir = setup_test_repo();
        let result = run_diff_in(
            dir.path(),
            &DiffSource::GitUncommitted,
            None,
            None,
            false,
            None,
        )
        .unwrap();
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

        let result = run_diff_in(
            dir.path(),
            &DiffSource::GitUncommitted,
            None,
            None,
            false,
            None,
        )
        .unwrap();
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

        let result = run_diff_in(
            dir.path(),
            &DiffSource::GitUncommitted,
            None,
            None,
            false,
            None,
        )
        .unwrap();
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

        let result = run_diff_in(
            dir.path(),
            &DiffSource::GitUncommitted,
            None,
            None,
            false,
            None,
        )
        .unwrap();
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

        let result = run_diff_in(
            dir.path(),
            &DiffSource::GitUncommitted,
            None,
            None,
            false,
            None,
        )
        .unwrap();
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

        let out = diff(
            &DiffSource::GitUncommitted,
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
            &DiffSource::GitUncommitted,
            Some("src/main.rs"),
            None,
            false,
            None,
        )
        .unwrap();
        assert!(
            result.contains("# Diff: src/main.rs"),
            "expected file detail header in:\n{result}"
        );
        assert!(
            result.contains("1 symbol touched"),
            "expected symbols touched in:\n{result}"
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
            &DiffSource::GitUncommitted,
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

        let result =
            run_diff_in(dir.path(), &DiffSource::GitStaged, None, None, false, None).unwrap();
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
            &DiffSource::GitRef("HEAD~1..HEAD".to_string()),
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

        let result = run_diff_in(
            dir.path(),
            &DiffSource::GitUncommitted,
            None,
            None,
            false,
            None,
        )
        .unwrap();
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

        let result = run_diff_in(
            dir.path(),
            &DiffSource::GitUncommitted,
            None,
            None,
            false,
            None,
        )
        .unwrap();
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
            &DiffSource::GitUncommitted,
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
            &DiffSource::GitUncommitted,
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
            &DiffSource::GitUncommitted,
            Some("nonexistent.rs"),
            None,
            false,
            None,
        );
        assert!(result.is_err(), "expected error for missing file scope");
        assert!(
            result.unwrap_err().contains("not found"),
            "expected 'not found' in error"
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

        let result = run_diff_in(
            dir.path(),
            &DiffSource::Patch(patch),
            None,
            None,
            false,
            None,
        )
        .unwrap();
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
        let result = diff(
            &DiffSource::Patch(patch),
            dir.path(),
            None,
            None,
            None,
            0,
            None,
        )
        .unwrap();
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
        let err = diff(
            &DiffSource::Patch(patch),
            dir.path(),
            None,
            None,
            None,
            0,
            None,
        )
        .unwrap_err();
        assert!(err.contains("names no file"), "{err}");
    }

    #[test]
    fn an_empty_patch_has_no_changes() {
        let dir = tempfile::tempdir().unwrap();
        let patch = dir.path().join("empty.patch");
        fs::write(&patch, "").unwrap();
        let result = diff(
            &DiffSource::Patch(patch),
            dir.path(),
            None,
            None,
            None,
            0,
            None,
        )
        .unwrap();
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
            &DiffSource::Files(file_a, file_b),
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
        let out = diff(
            &DiffSource::Files(src, dst.clone()),
            dir.path(),
            None,
            None,
            None,
            0,
            None,
        )
        .unwrap();
        assert!(
            out.contains(&format!("\n## {} (1 symbol)\n", shown::path(&dst))),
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
            let source = DiffSource::Files(PathBuf::from(a), PathBuf::from(b));
            diff(&source, dir.path(), None, None, None, 0, None).unwrap_err()
        };
        let missing = |name: &str, suggestion: &str| {
            format!(
                "not found: {} — did you mean: {suggestion}",
                shown::path(&dir.path().join(name))
            )
        };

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
        let err = diff(
            &DiffSource::Files(a, b.clone()),
            dir.path(),
            None,
            None,
            None,
            0,
            None,
        )
        .unwrap_err();
        assert_eq!(err, format!("{} [permission denied]", shown::path(&b)));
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
            diff(
                &DiffSource::Files(a, b),
                dir.path(),
                None,
                None,
                None,
                0,
                None,
            )
            .unwrap()
        };

        for root in [Path::new(""), dir.path()] {
            let out = pair(root.join("d1"), root.join("d2"));
            assert!(out.contains("4 files, 2 modified, 1 added"), "{out}");
            if root.is_absolute() {
                for file in ["d1/gone.rs", "d2/fresh.rs", "d2/x.rs", "d2/sub/s.rs"] {
                    let heading = format!("## {} (1 symbol)", shown::path(&root.join(file)));
                    assert!(out.contains(&heading), "{heading:?}: {out}");
                }
            }
            for line in [
                "x.rs (1 symbol)\n  [~]      a ",
                "s.rs (1 symbol)\n  [~]      s ",
                "fresh.rs (1 symbol)\n  [+]      fresh ",
                "gone.rs (1 symbol)\n  [-]      gone ",
            ] {
                assert!(out.contains(line), "{line:?} in:\n{out}");
            }
        }
        for (a, b) in [("d1/x.rs", "d2"), ("d1", "d2/x.rs")] {
            let out = pair(PathBuf::from(a), PathBuf::from(b));
            assert!(
                out.contains("x.rs (1 symbol)\n  [~]      a "),
                "{a} vs {b}:\n{out}"
            );
        }
    }

    /// A side that cannot be read leaves its file without symbols, and the
    /// file says why rather than claim it has none.
    #[test]
    fn a_file_whose_side_cannot_be_read_says_why_it_has_no_symbols() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.rs"), "fn a() {\n    1\n}\n").unwrap();
        // Text git diffs, but not UTF-8, which the structural diff reads strictly.
        fs::write(dir.path().join("b.rs"), b"fn a() {\n    2 // \xe9\n}\n").unwrap();
        let source = DiffSource::Files(PathBuf::from("a.rs"), PathBuf::from("b.rs"));
        let run = |scope| diff(&source, dir.path(), scope, None, None, 0, None).unwrap();
        let why = "symbols unavailable: cannot read b.rs: stream did not contain valid UTF-8";

        let overview = run(None);
        assert!(
            overview.contains(&format!("## b.rs ({why})\n")),
            "{overview}"
        );
        let file = run(Some("b.rs"));
        assert!(
            file.starts_with(&format!("# Diff: b.rs — {why}, +1/−1 lines\n")),
            "{file}"
        );
        let function = run(Some("b.rs:a"));
        assert!(function.contains(why), "{function}");
    }

    /// A count of one takes the singular noun in the overview (#294).
    #[test]
    fn overview_counts_of_one_are_singular() {
        let dir = tempfile::tempdir().unwrap();
        let pair = |a: &str, b: &str| {
            let (file_a, file_b) = (dir.path().join("a.rs"), dir.path().join("b.rs"));
            fs::write(&file_a, a).unwrap();
            fs::write(&file_b, b).unwrap();
            let source = DiffSource::Files(file_a, file_b);
            diff(&source, dir.path(), None, None, None, 0, None).unwrap()
        };

        let added = pair("fn a() {}\n", "fn a() {}\nfn b() {}\n");
        assert!(added.contains("b.rs (1 symbol)\n"), "{added}");
        assert!(added.contains("(new, 1 line)"), "{added}");

        let edited = pair("fn a() { 1 }\n", "fn a() { 2 }\n");
        assert!(edited.contains("(body, 1→1 line)"), "{edited}");

        let deleted = pair("fn a() {}\nfn b() {}\n", "fn a() {}\n");
        assert!(deleted.contains("(deleted, 1 line)"), "{deleted}");
    }

    /// Each file's path, why it has no symbols if a side could not be read,
    /// and the names of its changed symbols, from the diff git runs for
    /// `source` in `dir`.
    fn changed_symbols(
        source: &DiffSource,
        dir: &Path,
    ) -> Vec<(PathBuf, Option<String>, Vec<String>)> {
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
                (o.path, o.read_error, names)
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
            changed_symbols(&DiffSource::GitUncommitted, p),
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
            changed_symbols(&DiffSource::Files(a, b.clone()), dir.path()),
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

        let result = run_diff_in(
            dir.path(),
            &DiffSource::Log("HEAD~1..HEAD".to_string()),
            None,
            None,
            false,
            None,
        )
        .unwrap();
        assert!(
            result.contains("# Log:"),
            "expected log header in:\n{result}"
        );
        assert!(
            result.contains("second commit"),
            "expected commit message in:\n{result}"
        );
    }

    // 18. test_resolve_source_variants
    #[test]
    fn test_resolve_source_variants() {
        // Default → uncommitted.
        assert!(matches!(
            resolve_source(None, None, None, None, None).unwrap(),
            DiffSource::GitUncommitted
        ));

        // Staged.
        assert!(matches!(
            resolve_source(Some("staged"), None, None, None, None).unwrap(),
            DiffSource::GitStaged
        ));

        // Working.
        assert!(matches!(
            resolve_source(Some("working"), None, None, None, None).unwrap(),
            DiffSource::GitUncommitted
        ));

        // Ref.
        match resolve_source(Some("HEAD~3..HEAD"), None, None, None, None).unwrap() {
            DiffSource::GitRef(r) => assert_eq!(r, "HEAD~3..HEAD"),
            other => panic!("expected GitRef, got {other:?}"),
        }

        // Files.
        match resolve_source(None, Some("a.rs"), Some("b.rs"), None, None).unwrap() {
            DiffSource::Files(a, b) => {
                assert_eq!(a, PathBuf::from("a.rs"));
                assert_eq!(b, PathBuf::from("b.rs"));
            }
            other => panic!("expected Files, got {other:?}"),
        }

        // Error: only one of a/b.
        assert!(resolve_source(None, Some("a.rs"), None, None, None).is_err());

        // Patch.
        match resolve_source(None, None, None, Some("test.patch"), None).unwrap() {
            DiffSource::Patch(p) => assert_eq!(p, PathBuf::from("test.patch")),
            other => panic!("expected Patch, got {other:?}"),
        }

        // Log.
        match resolve_source(None, None, None, None, Some("HEAD~5..HEAD")).unwrap() {
            DiffSource::Log(r) => assert_eq!(r, "HEAD~5..HEAD"),
            other => panic!("expected Log, got {other:?}"),
        }

        // Patch takes priority over source.
        assert!(matches!(
            resolve_source(Some("staged"), None, None, Some("x.patch"), None).unwrap(),
            DiffSource::Patch(_)
        ));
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
        run_diff_in(dir, &DiffSource::GitStaged, None, None, false, None).unwrap()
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
        let sides = resolve_sides(&DiffSource::GitStaged, dir.path()).unwrap();
        let raw = run_git_diff(&DiffSource::GitStaged, &sides, dir.path()).unwrap();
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
        let sides = resolve_sides(&DiffSource::GitStaged, &src).unwrap();
        let raw = run_git_diff(&DiffSource::GitStaged, &sides, &src).unwrap();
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
            &DiffSource::GitRef("no-such-ref".to_string()),
            None,
            None,
            false,
            None,
        )
        .unwrap_err();
        assert!(
            err.contains("no-such-ref"),
            "error must carry git's own message: {err}"
        );
    }

    // ── scopes, attribution, signatures and ranges ───────────────────────────

    /// A repo whose first commit holds `files`. The repo has no other files.
    fn repo_with(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("failed to create tempdir");
        let p = dir.path();
        git(p, &["init", "-q"]);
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

    fn diff_at(root: &Path, source: &DiffSource, scope: Option<&str>) -> Result<String, String> {
        diff(source, root, scope, None, None, 0, None)
    }

    fn last_commit() -> DiffSource {
        DiffSource::GitRef("HEAD~1..HEAD".to_string())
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
            let out = diff_at(dir.path(), &DiffSource::GitUncommitted, Some(scope))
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
        let out = diff(
            &DiffSource::GitUncommitted,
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

        let out = diff_at(dir.path(), &last_commit(), Some("old")).unwrap();
        assert!(out.contains("new/a.rs"), "rename source dir:\n{out}");
        let out = diff_at(dir.path(), &last_commit(), Some("gone/")).unwrap();
        assert!(out.contains("gone/a.rs"), "removed dir:\n{out}");
        assert!(
            out.contains("[-]"),
            "removed dir shows the deletion:\n{out}"
        );

        let log = diff_at(
            dir.path(),
            &DiffSource::Log("HEAD~1..HEAD".into()),
            Some("old"),
        )
        .unwrap();
        assert!(
            log.contains("move from old"),
            "log with a dir scope:\n{log}"
        );
    }

    #[test]
    fn scope_on_an_unchanged_directory_says_no_changes() {
        let dir = repo_with_changes_in_src();
        fs::create_dir_all(dir.path().join("docs")).unwrap();
        let out = diff_at(dir.path(), &DiffSource::GitUncommitted, Some("docs")).unwrap();
        assert!(out.contains("No changes"), "{out}");
        let err = diff_at(dir.path(), &DiffSource::GitUncommitted, Some("nowhere")).unwrap_err();
        assert!(err.contains("not found"), "{err}");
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
            &DiffSource::GitUncommitted,
            Some(dir),
            None,
            true,
            None,
        )
        .unwrap();
        let with_root = diff_at(launch.path(), &DiffSource::GitUncommitted, Some(dir)).unwrap();
        let file_detail = diff_at(launch.path(), &DiffSource::GitUncommitted, Some(&file)).unwrap();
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
        let log = diff_at(
            launch.path(),
            &DiffSource::Log("HEAD~1..HEAD".into()),
            Some(dir),
        )
        .unwrap();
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
        let out = diff_at(
            &launch,
            &DiffSource::GitUncommitted,
            Some("../other/prompts"),
        )
        .unwrap();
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
        let err = diff_at(dir.path(), &DiffSource::Patch(patch), Some(scope)).unwrap_err();
        assert!(err.contains(scope) && err.contains("absolute"), "{err}");
    }

    /// An absolute scope outside every repository has no diff to show, so it
    /// is an error, never "No changes".
    #[test]
    fn absolute_scope_outside_a_repository_is_an_error() {
        let launch = repo_with(&[("here.rs", "fn here() {}\n")]);
        let outside = tempfile::tempdir().expect("failed to create tempdir");
        let scope = outside.path().to_str().unwrap();
        let err = diff_at(launch.path(), &DiffSource::GitUncommitted, Some(scope)).unwrap_err();
        assert!(
            err.contains(scope) && err.contains("not a git repository"),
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
        let err = diff_at(dir.path(), &DiffSource::GitUncommitted, Some("mod.rs")).unwrap_err();
        assert!(
            err.contains("a/mod.rs") && err.contains("b/mod.rs"),
            "{err}"
        );
        let out = diff_at(dir.path(), &DiffSource::GitUncommitted, Some("a/mod.rs")).unwrap();
        assert!(out.contains("# Diff: a/mod.rs"), "{out}");
    }

    #[test]
    fn scoped_detail_keeps_removed_lines_of_a_text_file() {
        let dir = repo_with(&[("notes.txt", "one\ntwo\n")]);
        write_files(dir.path(), &[("notes.txt", "one\nthree\n")]);
        commit_all(dir.path(), "edit notes");
        let out = diff_at(dir.path(), &last_commit(), Some("notes.txt")).unwrap();
        assert!(out.contains("+1/\u{2212}1 lines"), "{out}");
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
        let out = diff_at(dir.path(), &DiffSource::GitUncommitted, Some("src/lib.rs")).unwrap();
        assert!(out.contains("+1/\u{2212}1 lines"), "{out}");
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
        let out = diff_at(dir.path(), &last_commit(), Some("src/service.ts")).unwrap();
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
        assert!(out.contains("+2/\u{2212}2 lines"), "{out}");
    }

    #[test]
    fn diff_lists_symbols_in_file_order() {
        let dir = repo_with_two_runs_changed();
        let out = diff_at(dir.path(), &last_commit(), None).unwrap();
        let names: Vec<&str> = out
            .lines()
            .filter(|l| l.starts_with("  ["))
            .filter_map(|l| l.split_whitespace().nth(1))
            .collect();
        assert_eq!(names, ["A", "A::run", "B", "B::run"], "{out}");
        let detail = diff_at(dir.path(), &last_commit(), Some("src/service.ts")).unwrap();
        for _ in 0..5 {
            assert_eq!(
                diff_at(dir.path(), &last_commit(), Some("src/service.ts")).unwrap(),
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
        let out = diff_at(dir.path(), &DiffSource::GitUncommitted, None).unwrap();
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
        let out = diff_at(dir.path(), &DiffSource::GitUncommitted, Some("src/ml.ts")).unwrap();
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
        let out = diff_at(dir.path(), &DiffSource::GitUncommitted, None).unwrap();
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

        let out = diff_at(dir.path(), &DiffSource::GitRef("base...feat".into()), None).unwrap();
        assert!(out.contains("[~]") && out.contains("alpha"), "{out}");
        assert!(out.contains("[+]") && out.contains("gamma"), "{out}");
        assert!(
            !out.contains("other.txt"),
            "three dots start at the merge base:\n{out}"
        );
    }

    /// A hunk's context lines inside an unchanged symbol belong to that
    /// symbol, which shows no lines, so they never reach another block.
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
        let out = diff_at(dir.path(), &last_commit(), Some("src/a.rs")).unwrap();
        assert!(out.contains("## [ ] beta (L5-7, unchanged)"), "{out}");
        let outside = &out[out.find("## outside symbols").expect(&out)..];
        assert_eq!(
            outside, "## outside symbols\n      4| \n  +   8| \n",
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
        let out = diff_at(dir.path(), &last_commit(), Some("src/a.ts")).unwrap();
        assert!(out.contains("## [ ] A::run (L3-5, unchanged)"), "{out}");
        assert!(out.contains("+   2|   // v2"), "{out}");
        assert!(!out.contains("return 1;"), "{out}");
    }

    #[test]
    fn repo_without_commits_diffs_against_nothing() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        write_files(dir.path(), &[("fresh.rs", "fn fresh() {\n    1\n}\n")]);
        git(dir.path(), &["add", "fresh.rs"]);
        for source in [DiffSource::GitUncommitted, DiffSource::GitStaged] {
            let out = diff_at(dir.path(), &source, None).unwrap();
            assert!(out.contains("[+]") && out.contains("fresh"), "{out}");
        }
    }

    #[test]
    fn log_includes_the_root_commit() {
        let dir = repo_with(&[("src/a.rs", "fn alpha() {\n    1\n}\n")]);
        write_files(dir.path(), &[("src/a.rs", "fn alpha() {\n    2\n}\n")]);
        commit_all(dir.path(), "second");
        let out = diff_at(dir.path(), &DiffSource::Log("HEAD".into()), None).unwrap();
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
        let out = diff(
            &DiffSource::GitUncommitted,
            dir.path(),
            None,
            Some("UNIQUE_MARKER"),
            None,
            0,
            None,
        )
        .unwrap();
        assert!(out.contains("## src/lib.rs (1 symbol)"), "{out}");
        assert!(!out.contains("generated"), "{out}");
    }

    #[test]
    fn generated_file_counts_its_changed_lines() {
        let dir = repo_with(&[("package-lock.json", "{\n  \"a\": 1\n}\n")]);
        write_files(
            dir.path(),
            &[("package-lock.json", "{\n  \"a\": 2,\n  \"b\": 3\n}\n")],
        );
        let out = diff_at(dir.path(), &DiffSource::GitUncommitted, None).unwrap();
        assert!(out.contains("generated, 3 lines changed"), "{out}");
    }

    /// `file:name` picks the one changed symbol of that name. An unchanged
    /// symbol of the same name in another type is no rival.
    #[test]
    fn function_scope_ignores_unchanged_symbols_of_the_same_name() {
        let dir = repo_with(&[("src/service.ts", TWO_RUNS)]);
        let changed = TWO_RUNS.replacen("value = 1", "value = 2", 1);
        write_files(dir.path(), &[("src/service.ts", &changed)]);
        let out = diff_at(
            dir.path(),
            &DiffSource::GitUncommitted,
            Some("src/service.ts:run"),
        )
        .unwrap();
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
        let range = diff_at(dir.path(), &last_commit(), None).unwrap();
        assert!(range.contains("[~]      alpha"), "{range}");
        for spec in ["HEAD^!", "HEAD^-1", "HEAD^-"] {
            let source = resolve_source(Some(spec), None, None, None, None).unwrap();
            let out = diff_at(dir.path(), &source, None).unwrap();
            assert!(out.contains("[~]      alpha"), "{spec}:\n{out}");
            assert!(out.contains("1 file"), "{spec}:\n{out}");
        }
        // `X^@` names every parent of X, which compares nothing with nothing
        // the way a two-sided diff does.
        let err = resolve_source(Some("HEAD^@"), None, None, None, None).unwrap_err();
        assert!(err.contains("^!"), "{err}");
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
        let out = diff(
            &DiffSource::GitUncommitted,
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

    /// A move keeps its owner: `A::run` gone from one file and `B::run` new
    /// in another are a deletion and an addition, while a top-level
    /// function that changes file is a move.
    #[test]
    fn a_move_across_files_keeps_the_symbol_s_owner() {
        let dir = repo_with(&[
            ("a.ts", "class A {\n  run() {\n    return 1;\n  }\n}\n\nfunction helper() {\n  return 2;\n}\n"),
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
        let out = diff_at(dir.path(), &DiffSource::GitUncommitted, None).unwrap();
        assert!(out.contains("[-]      A::run"), "{out}");
        assert!(out.contains("[+]      B::run"), "{out}");
        assert!(out.contains("[↦]      helper"), "{out}");
    }

    /// A file over the size cap is not searched for callers; when it names
    /// a changed symbol, the blast says so.
    #[test]
    fn diff_blast_names_a_big_file_it_did_not_search() {
        let limit = usize::try_from(tilth_core::source::MAX_FILE_SIZE).unwrap();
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
        let out = diff(
            &DiffSource::GitUncommitted,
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
        let out = diff(
            &DiffSource::GitUncommitted,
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
        let out = diff_at(
            dir.path(),
            &DiffSource::Log("HEAD~2..HEAD".into()),
            Some("src/a.rs:beta"),
        )
        .unwrap();
        assert!(out.contains("1 commit,"), "{out}");
        assert!(
            out.contains("touch beta") && !out.contains("touch alpha"),
            "{out}"
        );
        assert!(out.contains("[~] beta") && !out.contains("alpha"), "{out}");
        let err = diff_at(
            dir.path(),
            &DiffSource::Log("HEAD~2..HEAD".into()),
            Some("src/:beta"),
        )
        .unwrap_err();
        assert!(err.contains("needs a file scope"), "{err}");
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
            let err = diff_at(
                dir.path(),
                &DiffSource::Log("HEAD~1..HEAD".into()),
                Some(scope),
            )
            .unwrap_err();
            assert!(err.contains("needs a file scope"), "{scope}: {err}");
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
            format!("fn alpha() {{\n    {n}\n}}\n\nfn beta() {{\n    {n}\n}}\n\nfn gamma() {{\n    {n}\n}}\n")
        };
        let dir = repo_with(&[("src/lib.rs", &three(1))]);
        write_files(dir.path(), &[("src/lib.rs", &three(2))]);
        let run = |expand| {
            diff(
                &DiffSource::GitUncommitted,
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
            format!("struct S;\n\nimpl S {{\n    fn a() {{\n        {n}\n    }}\n\n    fn b() {{\n        {n}\n    }}\n}}\n")
        };
        let dir = repo_with(&[("src/lib.rs", &two(1))]);
        write_files(dir.path(), &[("src/lib.rs", &two(2))]);
        let out = diff(
            &DiffSource::GitUncommitted,
            dir.path(),
            None,
            None,
            None,
            2,
            None,
        )
        .unwrap();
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
        changes(&DiffSource::GitUncommitted, dir, None).unwrap()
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
        assert!(file.untracked);
        assert_eq!((file.added, file.removed), (3, 0));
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

        let files: Vec<(PathBuf, bool)> = uncommitted(dir.path())
            .files
            .into_iter()
            .map(|f| (f.path, f.untracked))
            .collect();

        assert_eq!(
            files,
            [
                (PathBuf::from("src/lib.rs"), false),
                (PathBuf::from("src/new.rs"), true)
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

        let changes = changes(&DiffSource::GitStaged, dir.path(), None).unwrap();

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
        let out = diff_at(dir.path(), &DiffSource::GitUncommitted, None).unwrap();
        assert!(out.contains("⚠ 3 more untracked files not shown"), "{out}");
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

        let changes = changes(&DiffSource::GitUncommitted, dir.path(), Some(&scope)).unwrap();

        let paths: Vec<&Path> = changes.files.iter().map(|f| f.path.as_path()).collect();
        assert_eq!(paths, [Path::new("src/new.rs")]);
        assert_eq!(changes.untracked_left_out, 0);
        let out = diff_at(
            dir.path(),
            &DiffSource::GitUncommitted,
            Some("src/new.rs:zz_new"),
        )
        .unwrap();
        assert!(out.contains("zz_new"), "{out}");
    }

    #[test]
    fn an_untracked_file_over_the_size_limit_is_named_not_read() {
        let dir = repo_with(&[("src/lib.rs", "fn old() {}\n")]);
        let filler = "// filler line\n".repeat(40_000);
        let big = format!("{filler}fn hidden() {{}}\n");
        assert!(big.len() as u64 > tilth_core::source::MAX_FILE_SIZE);
        write_files(dir.path(), &[("src/big.rs", &big)]);

        let changes = uncommitted(dir.path());

        let [file] = changes.files.as_slice() else {
            panic!("{changes:#?}");
        };
        assert!(file.symbol_changes.is_empty(), "{file:#?}");
        assert!(file.other_lines.is_empty(), "{file:#?}");
        assert_eq!(
            file.read_error.as_deref(),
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
        assert!(file.is_binary && file.untracked, "{file:#?}");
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

        let out = run_diff_in(
            dir.path(),
            &DiffSource::GitUncommitted,
            None,
            None,
            true,
            None,
        )
        .unwrap();

        assert!(out.contains("\n## src/new.rs (1 symbol)\n"), "{out}");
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
}

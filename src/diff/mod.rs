//! What changed between two sides, as symbols and lines, and a log of it.

mod answer;
pub(crate) mod change;
mod conflicts;
mod error;
mod fit;
pub(crate) mod format;
mod gaps;
mod log;
pub(crate) mod matching;
mod moves;
mod overlay;
pub(crate) mod parse;
mod scope;
mod sides;
pub(crate) mod symbols;
mod untracked;
pub(crate) mod warnings;

use std::path::{Path, PathBuf};
use std::time::SystemTime;
use tilth_core::WalkConfig;
use tilth_core::program::shown;

pub(crate) use self::answer::Answer;
use self::answer::Nothing;
use self::change::FileOverlay;
use self::conflicts::detect_conflicts;
pub use self::error::DiffError;
use self::gaps::ViewLine;
use self::log::log;
use self::moves::cross_file_matching;
use self::overlay::patch_overlays;
use self::parse::FileStatus;
use self::scope::{ScopeSpec, View, checkout, function};
pub use self::sides::Source;
use self::sides::{Side, expand_parent_shorthand, resolve_sides, run_git_diff, source_label};
use self::warnings::{Warning, compute_blast, signature_warnings};
pub use crate::fit::DEFAULT_BUDGET;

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

impl<'a> Ask<'a> {
    /// The question a door's arguments ask of one source: a patch, a log, the
    /// file pair `a` and `b`, or else `source`, which is the uncommitted
    /// changes when absent. An error names an argument that is option-shaped,
    /// `a` or `b` given alone, or two sources given at once.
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
        // What a call with no source gets, so naming it beside another says
        // nothing against that one.
        let source = source.filter(|source| !matches!(*source, "uncommitted" | "working"));
        let given: Vec<&str> = [
            ("source", source.is_some()),
            ("patch", patch.is_some()),
            ("log", log.is_some()),
            ("the pair a and b", a.is_some() || b.is_some()),
        ]
        .into_iter()
        .filter_map(|(argument, is_given)| is_given.then_some(argument))
        .collect();
        if given.len() > 1 {
            return Err(DiffError::TwoSources { given });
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
                (None, None, None) => Source::Uncommitted,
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

/// The files a diff changed, and how many untracked files it left out.
#[derive(Debug)]
struct Changes {
    files: Vec<FileOverlay>,
    /// Untracked files past [`untracked::CAP`], neither read nor shown.
    untracked_left_out: usize,
    /// Where each file's new side was read from.
    new_side: Side,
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
        files: cross_file_matching(files),
        untracked_left_out,
        new_side: sides.new,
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
        Source::Files(..) | Source::Patch(_) => (Ok(base.clone()), None),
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
        new_side,
    } = changes(from, repo, scope.as_ref())?;
    if files.is_empty() && scope.is_none() {
        return Ok(Answer::Nothing(Nothing::Changes));
    }

    // Moves were matched across every file first, so a symbol moved in from
    // outside the scope still reads as moved.
    let mut view = View::Overview;
    if let Some(spec) = &scope {
        let Some(selected) = spec.select(files)? else {
            return Ok(Answer::Nothing(Nothing::InScope(spec.raw.clone())));
        };
        (view, files) = selected;
    }
    // Signature warnings count every selected file, before the search
    // filter narrows them.
    let mut warnings = signature_warnings(&files);
    if untracked_left_out > 0 && view == View::Overview {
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
        warnings.extend(compute_blast(&files, repo, callers_root, walk));
    }

    // Git writes conflict markers only into files it tracks.
    if new_side == Side::WorkingTree {
        for file in files
            .iter_mut()
            .filter(|f| f.status != FileStatus::Untracked)
        {
            file.conflicts = detect_conflicts(&file.path, repo);
        }
    }

    // Only an overview shows more than one file.
    Ok(match view {
        View::Overview => Answer::Overview {
            label: source_label(from),
            expanded: expanded(&files, expand),
            files,
            warnings,
        },
        View::File => Answer::File {
            file: files.swap_remove(0),
            warnings,
        },
        View::Function(name) => {
            let file = files.swap_remove(0);
            Answer::Function {
                function: function(&file, name),
                file,
                on_disk: matches!(new_side, Side::WorkingTree | Side::File(_)),
            }
        }
    })
}

/// Keep the changed symbols whose name or diff lines contain the search term
/// (case-insensitive), or the whole file when its path, or its path before,
/// does. Returns whether the file still has a symbol, or has the term in its
/// lines outside symbols.
fn keep_search_matches(overlay: &mut FileOverlay, term: &str) -> bool {
    let term = term.to_lowercase();
    let names_it = |path: &Path| shown::path(path).to_string().to_lowercase().contains(&term);
    if names_it(&overlay.path) || names_it(overlay.path_before()) {
        return true;
    }
    let has_term = |lines: &[ViewLine]| {
        lines.iter().any(|line| match line {
            ViewLine::Line(line) => line.content.to_lowercase().contains(&term),
            ViewLine::Gap(_) => false,
        })
    };
    overlay.symbol_changes.retain(|c| {
        c.is_changed() && (c.qualified_name().to_lowercase().contains(&term) || has_term(&c.lines))
    });
    !overlay.symbol_changes.is_empty() || has_term(&overlay.other_lines)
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
        .filter(|(_, c)| c.is_changed() && !c.lines.is_empty())
        .take(n)
        .map(|(at, _)| at)
        .collect()
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: tests read the files they check directly"
)]
mod tests;

//! The overview of a project that an MCP session opens with: its languages,
//! manifest, folders, tests and git state, all within one deadline.

use std::fmt::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::format::{self, noun};
use crate::git::{Git, GitError};
use manifest::{find_manifest, manifest_line, parse_manifest};
use sample::{Sample, WalkEnd, count_sources, sample_files};
use tilth_core::program::lang::test_dir;
use tilth_core::program::shown;
use tilth_core::program::source::read_source;
use tilth_core::program::table::spec;
use tilth_core::{FileType, Lang, WalkConfig, detect_file_type};

mod manifest;
mod sample;

/// How many directories the `dirs:` line lists before it counts the rest.
const DIRS_SHOWN: usize = 10;
/// How many dependencies the `deps:` line lists before it counts the rest.
const DEPS_SHOWN: usize = 10;
/// How many walk entries the file count looks at before it stops and
/// shows its count as a lower bound ("N+ source files"), so a huge tree
/// stays within the overview's time limit.
const COUNT_CAP: usize = 10_000;
/// How long the overview may take, all its parts together. The MCP server
/// computes it synchronously, at `initialize` or when the client's roots
/// arrive, so the session waits on it.
pub const LIMIT: Duration = Duration::from_millis(250);

/// The first words of the stderr line that names the parts the overview's
/// deadline cut short. Whether a part is cut depends on the machine's
/// speed, so a check of what else reaches stderr sets the line aside by
/// these.
pub const DEADLINE_NOTE: &str = "[tilth] the overview stopped at its deadline";

/// A part of the overview its deadline can cut short, named as the
/// overview's own lines name it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    /// The header's count of source files, then shown as a lower bound
    /// (`N+ source files`).
    SourceFiles,
    /// The `dirs:` line and the header's count of directories.
    Dirs,
    /// The `deps:` and `manifest:` lines.
    Manifest,
    /// The `git:` line.
    Git,
    /// The `tests:` line.
    Tests,
}

impl Part {
    /// Every part, in the order the overview shows them.
    const ALL: [Self; 5] = [
        Self::SourceFiles,
        Self::Dirs,
        Self::Manifest,
        Self::Git,
        Self::Tests,
    ];

    /// The part's name, in the words its line uses.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::SourceFiles => "source files",
            Self::Dirs => "dirs",
            Self::Manifest => "manifest",
            Self::Git => "git",
            Self::Tests => "tests",
        }
    }
}

/// The project overview, and the parts its deadline cut short.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Overview {
    /// The overview itself, empty when nothing was ready by the deadline.
    pub text: String,
    /// The parts the deadline cut short, in the order the overview shows
    /// them.
    pub cut: Vec<Part>,
}

impl Overview {
    /// The stderr line that names the parts the deadline cut short, or
    /// `None` when it cut none.
    #[must_use]
    pub fn deadline_note(&self) -> Option<String> {
        if self.cut.is_empty() {
            return None;
        }
        let names: Vec<&str> = self.cut.iter().map(|part| part.name()).collect();
        Some(format!(
            "{DEADLINE_NOTE} and cut short: {}",
            names.join(", ")
        ))
    }
}

/// A part's deadline passed before it was done, so its line is left out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OutOfTime;

/// The overview's deadline and the clock it is read by. The overview reads
/// [`Instant::now`]; a test passes a clock it controls.
#[derive(Clone, Copy)]
struct Deadline<'a> {
    at: Instant,
    now: &'a dyn Fn() -> Instant,
}

impl Deadline<'static> {
    /// `at`, read by the system clock.
    fn new(at: Instant) -> Self {
        Self {
            at,
            now: &Instant::now,
        }
    }
}

impl Deadline<'_> {
    /// Whether the deadline has passed, so no new step may start.
    fn passed(self) -> bool {
        (self.now)() >= self.at
    }
}

/// Compute a project overview for the start of an MCP session, walking
/// `root` by the `walk` settings every search uses. Its first line names
/// `root`, which callers pass as an absolute path.
///
/// Every part stops at `deadline`, and [`Overview::cut`] names each part
/// that had not finished by then: a file count cut short reads as a lower
/// bound (`N+`), any other part is left out, and a deadline already past
/// gives an empty text. A part checks the deadline between its steps, so
/// one step that blocks (a slow read or stat) can still run past it.
///
/// A panic gives an empty overview that names no part.
#[must_use]
pub fn fingerprint(root: &Path, walk: WalkConfig, deadline: Instant) -> Overview {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        #[cfg(feature = "panic-probe")]
        assert!(
            !root.ends_with("tilth-panic-probe"),
            "the overview panics on purpose"
        );
        fingerprint_inner(root, walk, COUNT_CAP, Deadline::new(deadline))
    }))
    .unwrap_or_default()
}

/// What a part gives, or `None`; a part cut short is added to `cut`.
fn kept<T>(cut: &mut Vec<Part>, part: Part, given: Result<Option<T>, OutOfTime>) -> Option<T> {
    given.unwrap_or_else(|OutOfTime| {
        cut.push(part);
        None
    })
}

fn fingerprint_inner(root: &Path, walk: WalkConfig, cap: usize, deadline: Deadline) -> Overview {
    // Out of time before the walk began, so there is nothing to describe.
    let Ok(count) = count_sources(root, walk, cap, deadline) else {
        return Overview {
            text: String::new(),
            cut: Part::ALL.to_vec(),
        };
    };
    // The manifest lists the members of a workspace, which say where to
    // sample.
    let manifest = if deadline.passed() {
        Err(OutOfTime)
    } else {
        Ok(find_manifest(root).map(|manifest| (manifest, parse_manifest(root, manifest))))
    };
    let members = match &manifest {
        Ok(Some((_, Ok(info)))) => &info.members[..],
        _ => &[],
    };
    let sample = sample_files(root, members, walk, deadline);
    let primary = count.primary();
    let lang = primary.map(|(lang, _)| lang);

    let mut cut: Vec<Part> = Vec::new();
    if count.end == WalkEnd::Deadline {
        cut.push(Part::SourceFiles);
    }
    let sample = sample.as_ref().map_err(|&out| out);
    let dirs = kept(
        &mut cut,
        Part::Dirs,
        sample.map(|sample| Some(sample.dirs(lang))),
    );
    let manifest = kept(&mut cut, Part::Manifest, manifest);
    let git = kept(&mut cut, Part::Git, git_context(root, deadline));
    let tests = kept(&mut cut, Part::Tests, test_style(sample, lang, deadline));

    let is_whole = count.end == WalkEnd::Finished;
    let info = manifest.as_ref().and_then(|(_, info)| info.as_ref().ok());
    let lines = [
        Some(header(root, primary, is_whole, dirs.as_ref().map(Vec::len))),
        dirs.and_then(|dirs| dirs_line(&dirs)),
        info.and_then(|info| deps_line(&info.deps)),
        git.map(|git| format!("  git: {git}")),
        tests.map(|tests| format!("  tests: {tests}")),
        manifest
            .as_ref()
            .map(|(manifest, info)| manifest_line(*manifest, info.as_ref().map_err(|&e| e))),
    ];
    Overview {
        text: lines.into_iter().flatten().collect::<Vec<_>>().join("\n"),
        cut,
    }
}

/// The first line: the language most files are in, how many are, at least
/// when the count is not whole, and in how many directories. It names the
/// directory it describes, since a reader may work in another one: a worktree,
/// or a client root elsewhere.
fn header(
    root: &Path,
    primary: Option<(Lang, usize)>,
    is_whole: bool,
    dirs: Option<usize>,
) -> String {
    let (lang, files) = primary.map_or(("Unknown", 0), |(lang, files)| (spec(lang).display, files));
    let at_least = if is_whole { "" } else { "+" };
    let mut header = format!(
        "[tilth] {lang} project in {} — {files}{at_least} source {}",
        shown::path(root),
        noun(files, "file", "files")
    );
    // The directories come from a sample of the top of the tree. Where it
    // found none but there are files, they may lie below it, so say nothing.
    if let Some(dirs) = dirs.filter(|&dirs| dirs > 0 || files == 0) {
        let _ = write!(
            header,
            ", {dirs} {}",
            noun(dirs, "directory", "directories")
        );
    }
    header
}

/// The `dirs:` line, `None` when there are none.
fn dirs_line(dirs: &[String]) -> Option<String> {
    let shown = dirs.iter().take(DIRS_SHOWN);
    let mut names: Vec<String> = shown.map(|dir| format!("{}/", shown::path(dir))).collect();
    names.extend(format::and_more(dirs.len(), DIRS_SHOWN));
    (!dirs.is_empty()).then(|| format!("  dirs: {}", names.join(" ")))
}

/// The `deps:` line, `None` when there are none.
fn deps_line(deps: &[String]) -> Option<String> {
    (!deps.is_empty()).then(|| format!("  deps: {}", format::capped_list(deps.iter(), DEPS_SHOWN)))
}

/// The `git:` line: the branch, or the short commit id on a detached HEAD,
/// and how many files have uncommitted changes.
///
/// `Err` unless git answered in full by `deadline`. A count git could not
/// finish is left out with the rest of the line rather than shown as
/// `clean` (#356). Every other failure gives no line: git context is a
/// cosmetic fingerprint and must never break the primary read/search path.
fn git_context(root: &Path, deadline: Deadline) -> Result<Option<String>, OutOfTime> {
    // What git printed; `None` when it failed, and `Err` when it ran out of time.
    let answer = |git: Git| match git.deadline(deadline.at).run() {
        Ok(out) => Ok(Some(out)),
        Err(GitError::TimedOut { .. }) => Err(OutOfTime),
        Err(_) => Ok(None),
    };
    // One command gives both the branch and the changes. Every header line
    // starts with `# `, and every other line is one changed file. Each file
    // in a new directory counts, as the uncommitted diff lists it, and the
    // flag overrides a `status.showUntrackedFiles` that would hide them.
    let status =
        Git::new(root, "status").args(&["--porcelain=v2", "--branch", "--untracked-files=all"]);
    let Some(status) = answer(status)? else {
        return Ok(None);
    };
    let Some(head) = status
        .lines()
        .find_map(|line| line.strip_prefix("# branch.head "))
    else {
        return Ok(None);
    };
    let changes = status
        .lines()
        .filter(|line| !line.starts_with("# "))
        .count();

    let at = if head == "(detached)" {
        let Some(commit) = answer(Git::new(root, "rev-parse").args(&["--short", "HEAD"]))? else {
            return Ok(None);
        };
        format!("detached at {}", commit.trim())
    } else {
        format!("branch {head}")
    };

    let dirty_str = if changes == 0 {
        "clean".to_string()
    } else {
        format!("{changes} uncommitted {}", noun(changes, "file", "files"))
    };

    Ok(Some(format!("{at}, {dirty_str}")))
}

/// The test conventions the sample shows, `None` when there are none.
/// `Err` when `deadline` passes first, or passed before the sample was done.
fn test_style(
    sample: Result<&Sample, OutOfTime>,
    primary_lang: Option<Lang>,
    deadline: Deadline,
) -> Result<Option<String>, OutOfTime> {
    let sample = sample?;
    if deadline.passed() {
        return Err(OutOfTime);
    }
    let mut conventions = sample.test_conventions.clone();
    let dirs = sample.dirs.iter();
    conventions.extend(dirs.filter_map(|dir| test_dir(dir, primary_lang)));
    let mut styles: Vec<String> = conventions.iter().map(ToString::to_string).collect();

    // Tests in application files, looked for in the first few.
    let in_source =
        primary_lang.and_then(|lang| Some((lang, spec(lang).tests.in_source.as_ref()?)));
    if let Some((lang, tests)) = in_source {
        let files = sample
            .code_files
            .iter()
            .filter(|path| detect_file_type(path) == FileType::Code(lang))
            .take(5);
        for path in files {
            if deadline.passed() {
                return Err(OutOfTime);
            }
            if read_source(path)
                .is_ok_and(|content| content.is_some_and(|c| c.contains(tests.marker)))
            {
                styles.push(format!("in-source {}", tests.marker));
                break;
            }
        }
    }

    Ok((!styles.is_empty()).then(|| styles.join(", ")))
}

#[cfg(test)]
mod tests;

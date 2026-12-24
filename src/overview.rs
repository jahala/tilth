//! Project fingerprint for MCP initialization.
//! Gives agents instant orientation without a tool call.

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::format::{self, noun};
use crate::git::{Git, GitError};
use tilth_core::lang::table::spec;
use tilth_core::lang::{detect_file_type, test_convention, test_dir};
use tilth_core::search::walk::{base_walk_builder, WalkConfig};
use tilth_core::shown;
use tilth_core::types::{FileType, Lang};
use tilth_core::Unit;

/// How many directories the `dirs:` line lists before it counts the rest.
const DIRS_SHOWN: usize = 10;
/// How many dependencies the `deps:` line lists before it counts the rest.
const DEPS_SHOWN: usize = 10;
/// How many hot files the `hot` line lists before it counts the rest.
const HOT_SHOWN: usize = 5;
/// How many walk entries the file count looks at before it stops and
/// shows its count as a lower bound ("N+ source files"), so a huge tree
/// stays within the overview's time limit.
const COUNT_CAP: usize = 10_000;
/// The walk depth of the deepest file the `dirs`, `hot` and `tests` lines
/// look at: one two directories below the root.
const SAMPLE_DEPTH: usize = 3;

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
    /// The `hot` line.
    Hot,
    /// The `git:` line.
    Git,
    /// The `tests:` line.
    Tests,
}

impl Part {
    /// Every part, in the order the overview shows them.
    const ALL: [Self; 6] = [
        Self::SourceFiles,
        Self::Dirs,
        Self::Manifest,
        Self::Hot,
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
            Self::Hot => "hot",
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

/// The line a part gives, or `None`; a part cut short is added to `cut`.
fn kept(
    cut: &mut Vec<Part>,
    part: Part,
    line: Result<Option<String>, OutOfTime>,
) -> Option<String> {
    line.unwrap_or_else(|OutOfTime| {
        cut.push(part);
        None
    })
}

fn fingerprint_inner(root: &Path, walk: WalkConfig, cap: usize, deadline: Deadline) -> Overview {
    let mut lines: Vec<String> = Vec::new();
    let mut cut: Vec<Part> = Vec::new();

    // Out of time before the walk began, so there is nothing to describe.
    let Ok(count) = count_sources(root, walk, cap, deadline) else {
        return Overview {
            text: String::new(),
            cut: Part::ALL.to_vec(),
        };
    };
    if count.end == WalkEnd::Deadline {
        cut.push(Part::SourceFiles);
    }
    // The `dirs`, `hot` and `tests` lines and the header's directory count
    // describe this sample, so each is left out when it is cut short.
    let sampled = sample_files(root, walk, deadline);
    let sample = sampled.as_ref().map_err(|&out| out);
    if sample.is_err() {
        cut.push(Part::Dirs);
    }

    // Primary language: the most files, and on a tie the name first in
    // alphabetical order, since the map iterates in a random order.
    let primary_lang = count
        .by_lang
        .iter()
        .max_by(|(a, a_count), (b, b_count)| {
            a_count
                .cmp(b_count)
                .then_with(|| lang_display_name(**b).cmp(lang_display_name(**a)))
        })
        .map(|(lang, _)| *lang);

    let lang_name = primary_lang.map_or("Unknown", lang_display_name);
    let total_files = primary_lang
        .and_then(|l| count.by_lang.get(&l))
        .copied()
        .unwrap_or_else(|| count.by_lang.values().sum::<usize>());
    let at_least = if count.end == WalkEnd::Finished {
        ""
    } else {
        "+"
    };

    let modules = sample.ok().map(|sample| modules(sample, primary_lang));
    // A count the deadline cut short may have stopped before the first
    // source file, so a missing language there does not mean no `hot` line.
    let hot_lang = match primary_lang {
        None if count.end == WalkEnd::Deadline => Err(OutOfTime),
        lang => Ok(lang),
    };

    // Header line. It names the directory it describes, since a reader may
    // work in another one: a worktree, or a client root elsewhere.
    let mut header = format!(
        "[tilth] {lang_name} project in {} — {total_files}{at_least} source {}",
        shown::path(root),
        noun(total_files, "file", "files")
    );
    if let Some(modules) = &modules {
        let dir_count = modules.len();
        let _ = write!(
            header,
            ", {dir_count} {}",
            noun(dir_count, "directory", "directories")
        );
    }
    lines.push(header);

    // Directories, most files first
    if let Some(modules) = modules.filter(|modules| !modules.is_empty()) {
        let mut dirs: Vec<String> = modules
            .iter()
            .take(DIRS_SHOWN)
            .map(|m| format!("{}/", shown::path(m)))
            .collect();
        dirs.extend(format::and_more(modules.len(), DIRS_SHOWN));
        lines.push(format!("  dirs: {}", dirs.join(" ")));
    }

    // The manifest: the file found, and what it holds when it can be read.
    let manifest = if deadline.passed() {
        cut.push(Part::Manifest);
        None
    } else {
        find_manifest(root).map(|manifest| (manifest, parse_manifest(root, manifest)))
    };
    if let Some((_, Ok(info))) = &manifest {
        if !info.deps.is_empty() {
            let dep_str = format::capped_list(info.deps.iter(), DEPS_SHOWN);
            lines.push(format!("  deps: {dep_str}"));
        }
    }

    // The hot files, git context and test style, in that order.
    let hot = hot_files(root, sample, hot_lang, deadline);
    if let Some(hot) = kept(&mut cut, Part::Hot, hot) {
        lines.push(format!("  hot (× = importers): {hot}"));
    }
    if let Some(git) = kept(&mut cut, Part::Git, git_context(root, deadline)) {
        lines.push(format!("  git: {git}"));
    }
    let tests = test_style(root, sample, primary_lang, deadline);
    if let Some(tests) = kept(&mut cut, Part::Tests, tests) {
        lines.push(format!("  tests: {tests}"));
    }

    if let Some((manifest, info)) = &manifest {
        lines.push(manifest_line(*manifest, info.as_ref().map_err(|&e| e)));
    }

    Overview {
        text: lines.join("\n"),
        cut,
    }
}

// ---------------------------------------------------------------------------
// Modules
// ---------------------------------------------------------------------------

/// The directories the `dirs` line lists, most files first: those with two
/// or more files of the primary language, with their common prefix
/// stripped. Keys in `module_lang_counts` may be "dir" or "dir/subdir" (for
/// deeply nested projects).
fn modules(sample: &Sample, primary_lang: Option<Lang>) -> Vec<String> {
    // Collect dirs with >=2 primary-language files
    let mut mods: Vec<(String, usize)> = sample
        .module_lang_counts
        .iter()
        .filter_map(|(name, lang_map)| {
            let count = primary_lang
                .and_then(|l| lang_map.get(&l))
                .copied()
                .unwrap_or(0);
            if count >= 2 {
                Some((name.clone(), count))
            } else {
                None
            }
        })
        .collect();

    // If all modules (or at least most) share a common top-level prefix
    // (e.g., all are "src/..."), strip it so we display short names
    // ("diff/" not "src/diff/"). Also exclude the bare prefix entry itself.
    if mods.len() >= 2 {
        let prefix = common_dir_prefix(&mods);
        if !prefix.is_empty() {
            // The prefix without trailing slash (e.g., "src")
            let prefix_bare = prefix.trim_end_matches('/');
            mods = mods
                .into_iter()
                .filter_map(|(name, count)| {
                    if name == prefix_bare {
                        // Drop the bare prefix itself (it's the container, not a module)
                        None
                    } else if let Some(stripped) = name.strip_prefix(&prefix) {
                        let s = stripped.trim_start_matches('/');
                        if s.is_empty() {
                            None
                        } else {
                            Some((s.to_string(), count))
                        }
                    } else {
                        Some((name, count))
                    }
                })
                .collect();
        }
    }
    // Filter out well-known non-source directories
    let non_source = [
        "test",
        "tests",
        "__tests__",
        "spec",
        "specs",
        "doc",
        "docs",
        "docs_src",
        "documentation",
        "example",
        "examples",
        "sample",
        "samples",
        "script",
        "scripts",
        "tools",
        "fixtures",
        "benchmark",
        "benchmarks",
        "bench",
        ".github",
        ".vscode",
        ".idea",
        "vendor",
        "node_modules",
        "target",
        "dist",
        "build",
    ];
    mods.retain(|(name, _)| {
        let lower = name.to_lowercase();
        // Check if ANY path component is a non-source dir
        !lower.split('/').any(|part| non_source.contains(&part))
    });
    // Most files first, ties by name. The names come out of a hash map
    // in a random order, so the name decides every tie.
    mods.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    mods.into_iter().map(|(name, _)| name).collect()
}

// ---------------------------------------------------------------------------
// Common dir prefix helper
// ---------------------------------------------------------------------------

/// If all module names (which may be "a/b" style) share the same first path
/// component, return that component followed by "/". Otherwise return "".
fn common_dir_prefix(mods: &[(String, usize)]) -> String {
    if mods.is_empty() {
        return String::new();
    }
    // Extract the first path component from each name
    let first_components: Vec<&str> = mods
        .iter()
        .map(|(n, _)| n.split('/').next().unwrap_or(n))
        .collect();
    let first = first_components[0];
    if first_components.iter().all(|c| *c == first) && mods.iter().any(|(n, _)| n.contains('/')) {
        // All share the same first component and at least some have a subdir
        format!("{first}/")
    } else {
        String::new()
    }
}

// ---------------------------------------------------------------------------
// Language display
// ---------------------------------------------------------------------------

fn lang_display_name(lang: Lang) -> &'static str {
    tilth_core::lang::table::spec(lang).display
}

// ---------------------------------------------------------------------------
// File walks
// ---------------------------------------------------------------------------

/// Source files per language, from a walk of the whole tree that may stop
/// at its cap or its deadline.
struct SourceCount {
    by_lang: HashMap<Lang, usize>,
    /// Why the walk stopped.
    end: WalkEnd,
}

/// Why the walk of the file count stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WalkEnd {
    /// It looked at every entry, so the count is exact.
    Finished,
    /// It reached its cap with entries left, so the count is a lower bound,
    /// as it is on every run over a tree that large.
    Cap,
    /// Its deadline passed with entries left, so the count is a lower bound
    /// a faster run would have raised.
    Deadline,
}

/// Count the source files under `root` by the walk policy every search
/// uses. The walk looks at no more than `cap` entries and stops at
/// `deadline`, so a huge tree stays within the overview's time limit and
/// its count reads as a lower bound. `Err` when the deadline had passed
/// before the walk began.
fn count_sources(
    root: &Path,
    walk: WalkConfig,
    cap: usize,
    deadline: Deadline,
) -> Result<SourceCount, OutOfTime> {
    if deadline.passed() {
        return Err(OutOfTime);
    }
    let mut by_lang: HashMap<Lang, usize> = HashMap::new();
    let mut entries = base_walk_builder(root, walk).build().flatten();
    let mut seen = 0;
    let end = loop {
        let Some(entry) = entries.next() else {
            break WalkEnd::Finished;
        };
        if seen == cap {
            break WalkEnd::Cap;
        }
        if deadline.passed() {
            break WalkEnd::Deadline;
        }
        seen += 1;
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        if let FileType::Code(lang) = detect_file_type(entry.path()) {
            *by_lang.entry(lang).or_insert(0) += 1;
        }
    };
    Ok(SourceCount { by_lang, end })
}

#[derive(Default)]
struct Sample {
    /// Top-level dirs → per-language file counts
    module_lang_counts: HashMap<String, HashMap<Lang, usize>>,
    /// Code files found: (path relative to root, size in bytes)
    code_files: Vec<(PathBuf, u64)>,
    /// The names of the directories found.
    dir_names: BTreeSet<OsString>,
    /// The test conventions of the code files found.
    test_conventions: BTreeSet<&'static str>,
}

/// The top of the tree the `dirs`, `hot` and `tests` lines describe: files
/// up to two directories below the root, and directories down to that depth.
/// `Err` when `deadline` passes before the walk is done.
fn sample_files(root: &Path, walk: WalkConfig, deadline: Deadline) -> Result<Sample, OutOfTime> {
    let mut sample = Sample::default();
    let entries = base_walk_builder(root, walk)
        .max_depth(Some(SAMPLE_DEPTH))
        .build()
        .flatten();
    for entry in entries {
        if deadline.passed() {
            return Err(OutOfTime);
        }
        let Some(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            // The root is the project, never one of its test directories.
            if entry.depth() == 0 {
                continue;
            }
            sample.dir_names.insert(entry.file_name().to_os_string());
        } else if ft.is_file() {
            let path = entry.path();
            let FileType::Code(lang) = detect_file_type(path) else {
                continue;
            };
            sample.test_conventions.extend(test_convention(path, root));
            let Ok(rel) = path.strip_prefix(root) else {
                continue;
            };
            // Track size for hot files
            let size = entry.metadata().map_or(0, |m| m.len());
            sample.code_files.push((rel.to_path_buf(), size));

            // Track module — use up to 2 path components as the key,
            // but only for files nested at least one level deep.
            // e.g. src/diff/mod.rs → key "src/diff", lib.rs → skipped
            #[expect(
                clippy::disallowed_methods,
                reason = "by design: a module's name, printed through `shown::path`"
            )]
            let dirs: Vec<_> = rel
                .parent()
                .into_iter()
                .flat_map(Path::components)
                .take(2)
                .map(|c| c.as_os_str().to_string_lossy())
                .collect();
            if !dirs.is_empty() {
                *sample
                    .module_lang_counts
                    .entry(dirs.join("/"))
                    .or_default()
                    .entry(lang)
                    .or_insert(0) += 1;
            }
        }
    }
    Ok(sample)
}

// ---------------------------------------------------------------------------
// Manifest parsing
// ---------------------------------------------------------------------------

/// A manifest file the overview reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Manifest {
    Cargo,
    PackageJson,
    GoMod,
    PyProject,
}

impl Manifest {
    /// Every manifest, in the order the overview looks for them.
    const ALL: [Self; 4] = [Self::Cargo, Self::PackageJson, Self::GoMod, Self::PyProject];

    const fn file_name(self) -> &'static str {
        match self {
            Self::Cargo => "Cargo.toml",
            Self::PackageJson => "package.json",
            Self::GoMod => "go.mod",
            Self::PyProject => "pyproject.toml",
        }
    }
}

/// The first manifest in `root`, in the order of [`Manifest::ALL`].
fn find_manifest(root: &Path) -> Option<Manifest> {
    Manifest::ALL
        .into_iter()
        .find(|manifest| root.join(manifest.file_name()).exists())
}

/// A manifest that exists but could not be read: its read failed, its bytes
/// are binary, or its text does not parse as its format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Unreadable;

/// The `manifest:` line: the manifest's file name, then the package's name
/// and version when it gives them, or that it could not be read.
fn manifest_line(manifest: Manifest, info: Result<&ManifestInfo, Unreadable>) -> String {
    let mut line = format!("  manifest: {}", manifest.file_name());
    match info {
        Ok(ManifestInfo {
            name: Some(name),
            version,
            ..
        }) => {
            let _ = write!(line, " ({name}");
            if let Some(version) = version {
                let _ = write!(line, " v{version}");
            }
            line.push(')');
        }
        Ok(_) => {}
        Err(Unreadable) => line.push_str(", unreadable"),
    }
    line
}

#[derive(Debug, PartialEq, Eq)]
struct ManifestInfo {
    name: Option<String>,
    version: Option<String>,
    deps: Vec<String>,
}

/// What `manifest` in `root` holds.
fn parse_manifest(root: &Path, manifest: Manifest) -> Result<ManifestInfo, Unreadable> {
    let content = tilth_core::source::read_source(&root.join(manifest.file_name()))
        .ok()
        .flatten()
        .ok_or(Unreadable)?;
    match manifest {
        Manifest::Cargo => parse_cargo_toml(&content),
        Manifest::PackageJson => parse_package_json(&content),
        Manifest::GoMod => Ok(parse_go_mod(&content)),
        Manifest::PyProject => parse_pyproject_toml(&content),
    }
}

/// A string field of a TOML table, `None` when it is absent or not a string
/// (a workspace member's `version.workspace = true`).
fn toml_str(table: Option<&toml::Table>, field: &str) -> Option<String> {
    table?.get(field)?.as_str().map(str::to_string)
}

/// A manifest's text is unreadable only when it is not its format. A field
/// of another shape than the overview uses is left out, and the rest read.
fn parse_cargo_toml(content: &str) -> Result<ManifestInfo, Unreadable> {
    let manifest: toml::Table = toml::from_str(content).map_err(|_| Unreadable)?;
    let package = manifest.get("package").and_then(toml::Value::as_table);
    let mut deps: Vec<String> = manifest
        .get("dependencies")
        .and_then(toml::Value::as_table)
        .map(|deps| deps.keys().cloned().collect())
        .unwrap_or_default();
    deps.sort();
    Ok(ManifestInfo {
        name: toml_str(package, "name"),
        version: toml_str(package, "version"),
        deps,
    })
}

fn parse_package_json(content: &str) -> Result<ManifestInfo, Unreadable> {
    type Object = serde_json::Map<String, serde_json::Value>;
    let manifest: Object = serde_json::from_str(content).map_err(|_| Unreadable)?;
    let field = |name: &str| {
        manifest
            .get(name)
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    let mut deps: Vec<String> = manifest
        .get("dependencies")
        .and_then(serde_json::Value::as_object)
        .map(|deps| deps.keys().cloned().collect())
        .unwrap_or_default();
    deps.sort();
    Ok(ManifestInfo {
        name: field("name"),
        version: field("version"),
        deps,
    })
}

/// Every text reads as a `go.mod`: a line it does not know is skipped.
fn parse_go_mod(content: &str) -> ManifestInfo {
    let mut name = None;
    let mut deps: Vec<String> = Vec::new();
    let mut in_require = false;

    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("module ") {
            name = Some(rest.trim().to_string());
        }
        if trimmed == "require (" {
            in_require = true;
            continue;
        }
        if trimmed == ")" {
            in_require = false;
            continue;
        }
        if in_require {
            // e.g. "github.com/gin-gonic/gin v1.9.0"
            if let Some(dep) = trimmed.split_whitespace().next() {
                if !dep.starts_with("//") {
                    // Use short name (last segment of module path)
                    let short = dep.rsplit('/').next().unwrap_or(dep);
                    deps.push(short.to_string());
                }
            }
        }
    }

    deps.sort();

    ManifestInfo {
        name,
        version: None,
        deps,
    }
}

fn parse_pyproject_toml(content: &str) -> Result<ManifestInfo, Unreadable> {
    let manifest: toml::Table = toml::from_str(content).map_err(|_| Unreadable)?;
    let project = manifest.get("project").and_then(toml::Value::as_table);
    let specs = project
        .and_then(|project| project.get("dependencies"))
        .and_then(toml::Value::as_array);
    let mut deps: Vec<String> = specs
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_str)
        .filter_map(|spec| {
            let bare = spec
                .split(&['>', '<', '=', '~', '!', ';', '[', ' '][..])
                .next()?
                .trim();
            (!bare.is_empty()).then(|| bare.to_string())
        })
        .collect();
    deps.sort();
    Ok(ManifestInfo {
        name: toml_str(project, "name"),
        version: toml_str(project, "version"),
        deps,
    })
}

// ---------------------------------------------------------------------------
// Git context
// ---------------------------------------------------------------------------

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

    let branch = if head == "(detached)" {
        let Some(commit) = answer(Git::new(root, "rev-parse").args(&["--short", "HEAD"]))? else {
            return Ok(None);
        };
        commit.trim().to_string()
    } else {
        head.to_string()
    };

    let dirty_str = if changes == 0 {
        "clean".to_string()
    } else {
        format!(
            "{changes} uncommitted {}",
            crate::format::noun(changes, "file", "files")
        )
    };

    Ok(Some(format!("branch {branch}, {dirty_str}")))
}

// ---------------------------------------------------------------------------
// Test style detection
// ---------------------------------------------------------------------------

/// The test conventions the sample shows, `None` when there are none.
/// `Err` when `deadline` passes first, or passed before the sample was done.
fn test_style(
    root: &Path,
    sample: Result<&Sample, OutOfTime>,
    primary_lang: Option<Lang>,
    deadline: Deadline,
) -> Result<Option<String>, OutOfTime> {
    let sample = sample?;
    if deadline.passed() {
        return Err(OutOfTime);
    }
    let mut conventions = sample.test_conventions.clone();
    let dirs = sample.dir_names.iter();
    conventions.extend(dirs.filter_map(|name| test_dir(name, primary_lang)));
    let mut styles: Vec<String> = conventions.iter().map(ToString::to_string).collect();

    // Tests in application files, looked for in the first few.
    let in_source =
        primary_lang.and_then(|lang| Some((lang, spec(lang).tests.in_source.as_ref()?)));
    if let Some((lang, tests)) = in_source {
        let files = sample
            .code_files
            .iter()
            .filter(|(path, _)| detect_file_type(path) == FileType::Code(lang))
            .take(5);
        for (path, _) in files {
            if deadline.passed() {
                return Err(OutOfTime);
            }
            if tilth_core::source::read_source(&root.join(path))
                .is_ok_and(|content| content.is_some_and(|c| c.contains(tests.marker)))
            {
                styles.push(format!("in-source {}", tests.marker));
                break;
            }
        }
    }

    Ok((!styles.is_empty()).then(|| styles.join(", ")))
}

// ---------------------------------------------------------------------------
// Hot files — most imported local files
// ---------------------------------------------------------------------------

/// The most imported local files and packages, from the imports of the 100
/// smallest code files, `None` when none is hot or the project has no
/// primary language. A package (what a Go import names) counts once per
/// importer and shows as its directory. The file limit is a count, so a
/// loaded machine reads the same files as an idle one (#281); a `deadline`
/// that passes before they are all read gives `Err` rather than a partial
/// count.
fn hot_files(
    root: &Path,
    sample: Result<&Sample, OutOfTime>,
    primary_lang: Result<Option<Lang>, OutOfTime>,
    deadline: Deadline,
) -> Result<Option<String>, OutOfTime> {
    if primary_lang?.is_none() {
        return Ok(None);
    }
    let sample = sample?;

    // Sort by size (smallest first) and take first 100
    let mut files: Vec<&(PathBuf, u64)> = sample.code_files.iter().collect();
    files.sort_by_key(|(_, size)| *size);
    files.truncate(100);

    // Count how many files import each unit an import names: a file, or a
    // package.
    let mut unit_counts: HashMap<Unit, usize> = HashMap::new();
    // Also collect every local import source for symbol extraction later
    let mut all_import_sources: Vec<String> = Vec::new();

    for (rel_path, _) in &files {
        if deadline.passed() {
            return Err(OutOfTime);
        }
        let full = root.join(rel_path);
        let Ok(Some(content)) = tilth_core::source::read_source(&full) else {
            continue;
        };

        // Each file is read in its own language, as the resolver always did.
        let FileType::Code(file_lang) =
            tilth_core::lang::detect_file_type_with_content(&full, &content)
        else {
            continue;
        };

        let Some(parsed) = tilth_core::Parsed::new(content, file_lang) else {
            continue;
        };

        // Resolve imports to what they name using the proven import
        // resolver, which counts a Rust `mod` declaration as an import too.
        for unit in tilth_core::resolve_units(&full, &parsed) {
            *unit_counts.entry(unit).or_insert(0) += 1;
        }

        // Collect import source strings for symbol extraction
        for import in tilth_core::extract_imports(&parsed) {
            if !tilth_core::imports::is_external(&import.source, file_lang) {
                all_import_sources.push(import.source);
            }
        }
    }

    // A unit is hot when two or more files import it. Most importers first,
    // ties by path.
    let mut sorted: Vec<(Unit, usize)> = unit_counts
        .into_iter()
        .filter(|(_, count)| *count >= 2)
        .collect();
    if sorted.is_empty() {
        return Ok(None);
    }
    sorted.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.path().cmp(b.0.path())));

    // For each hot unit shown, find the most commonly imported symbol by
    // scanning import sources that reference its module name.
    let parts = sorted.iter().map(|(unit, count)| {
        let shown = format::rel_unit(unit, root);

        // The module name: the package directory's name, the file's stem,
        // or for a package entry file its directory's name.
        // src/types.rs → "types", src/lang/mod.rs → "lang", codec/json/ → "json"
        let module_name = match unit {
            Unit::Package(dir) => dir.file_name(),
            Unit::File(file) => match file.file_stem() {
                Some(stem) if stem == "mod" || stem == "index" || stem == "__init__" => {
                    file.parent().and_then(Path::file_name).or(Some(stem))
                }
                stem => stem,
            },
        }
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("");

        // Count symbols imported from this module across all import sources
        let mut symbol_counts: HashMap<String, usize> = HashMap::new();
        for source in &all_import_sources {
            // Match imports that reference this module
            // e.g., for module "types": "tilth_core::types::OutlineEntry" matches
            let segments: Vec<&str> = source.split("::").collect();
            if let Some(mod_pos) = segments.iter().position(|s| *s == module_name) {
                // Everything after the module name is a symbol path
                for &sym in segments.iter().skip(mod_pos + 1) {
                    if !sym.is_empty() && !sym.contains('*') && !sym.contains('{') && sym != "self"
                    {
                        *symbol_counts.entry(sym.to_string()).or_insert(0) += 1;
                    }
                }
            }
        }

        // Pick the most frequently imported symbol (break ties alphabetically for determinism)
        let top_sym = symbol_counts
            .into_iter()
            .max_by(|(a_sym, a_c), (b_sym, b_c)| a_c.cmp(b_c).then(b_sym.cmp(a_sym)))
            .map(|(sym, _)| sym);

        top_sym.map_or_else(
            || format!("{shown} ×{count}"),
            |sym| format!("{shown}({sym}) ×{count}"),
        )
    });

    Ok(Some(format::capped_list(parts, HOT_SHOWN)))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::tests::git;
    use std::cell::Cell;
    use std::fs;

    #[test]
    fn test_fingerprint_on_tilth() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let output = fingerprint(root, WalkConfig::default(), far_off()).text;

        assert!(!output.is_empty(), "fingerprint should not be empty");
        assert!(
            output.contains("Rust"),
            "should detect Rust as primary language"
        );
        assert!(output.contains("Cargo.toml"), "should detect manifest");
        assert!(output.contains("tilth"), "should find project name");

        // Token budget: output should be compact
        let estimated_tokens = output.len() / 4;
        assert!(
            estimated_tokens < 300,
            "fingerprint should be <300 tokens, got {estimated_tokens}"
        );
    }

    /// A file imported only through `use` groups is still hot, and the
    /// symbol named most inside the groups is the one shown. Read as one
    /// source per line, each group was `crate` and named no file.
    #[test]
    fn hot_files_count_imports_inside_use_groups() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("types.rs"), "pub struct Outline;\n").unwrap();
        fs::write(src.join("other.rs"), "").unwrap();
        for user in ["a.rs", "b.rs"] {
            fs::write(
                src.join(user),
                "use crate::{other, types::Outline};\nfn f(_: Outline) {}\n",
            )
            .unwrap();
        }
        let deadline = Deadline::new(far_off());
        let sample = sample_files(tmp.path(), WalkConfig::default(), deadline).unwrap();
        let hot = hot_files(tmp.path(), Ok(&sample), Ok(Some(Lang::Rust)), deadline);
        assert_eq!(
            hot,
            Ok(Some(
                "src/other.rs ×2, src/types.rs(Outline) ×2".to_string()
            ))
        );
    }

    /// #314: a Go import names a package, so the package is what is hot,
    /// counted once per importer and named by its directory. Counted per
    /// file, each file of `codec/json/` was hot with the same count.
    #[test]
    fn hot_files_count_a_go_package_once() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let write = |rel: &str, content: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        write("go.mod", "module example.com/web\n\ngo 1.22\n");
        for file in ["api.go", "std.go", "fast.go"] {
            write(&format!("codec/json/{file}"), "package json\n");
        }
        for user in ["context.go", "render.go"] {
            write(
                user,
                "package web\n\nimport \"example.com/web/codec/json\"\n\nvar _ = json.API\n",
            );
        }
        let deadline = Deadline::new(far_off());
        let sample = sample_files(root, WalkConfig::default(), deadline).unwrap();
        let hot = hot_files(root, Ok(&sample), Ok(Some(Lang::Go)), deadline);
        assert_eq!(hot, Ok(Some("codec/json/ ×2".to_string())));
    }

    /// The header line of the overview of the Python project in `dir`: it
    /// names the directory it describes, then `counts`.
    fn python_header(dir: &Path, counts: &str) -> String {
        format!("[tilth] Python project in {} — {counts}", shown::path(dir))
    }

    /// Counts that tie are ordered by name, so the same tree gives the same
    /// overview on every build. The counts came out of hash maps, and each
    /// map iterates in its own random order, so ties used to land anywhere
    /// (#281). Here eight directories tie on file count and two languages
    /// tie as the primary one.
    #[test]
    fn tied_counts_give_the_same_overview_every_time() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = [
            "golf", "alpha", "hotel", "delta", "bravo", "foxtrot", "charlie", "echo",
        ];
        for dir in dirs {
            let path = tmp.path().join(dir);
            fs::create_dir_all(&path).unwrap();
            for file in ["a.py", "b.py", "a.rs", "b.rs"] {
                fs::write(path.join(file), "x = 1\n").unwrap();
            }
        }
        let expected = format!(
            "{}\n  dirs: alpha/ bravo/ charlie/ delta/ echo/ foxtrot/ golf/ hotel/",
            python_header(tmp.path(), "16 source files, 8 directories")
        );
        for _ in 0..10 {
            assert_eq!(
                fingerprint(tmp.path(), WalkConfig::default(), far_off()).text,
                expected
            );
        }
    }

    /// A tree of `n` directories that each hold two Python files.
    fn tree_of_dirs(n: usize) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        for i in 0..n {
            let dir = tmp.path().join(format!("d{i:02}"));
            fs::create_dir_all(&dir).unwrap();
            for file in ["a.py", "b.py"] {
                fs::write(dir.join(file), "x = 1\n").unwrap();
            }
        }
        tmp
    }

    /// The summary listed ten directories and counted only those ten in its
    /// header, so a tree with more read as if it had ten (#343).
    #[test]
    fn the_startup_summary_counts_the_dirs_it_leaves_out() {
        let tmp = tree_of_dirs(DIRS_SHOWN + 1);
        let expected = format!(
            "{}\n  dirs: d00/ d01/ d02/ d03/ d04/ d05/ d06/ d07/ d08/ d09/ and 1 more",
            python_header(tmp.path(), "22 source files, 11 directories")
        );
        assert_eq!(
            fingerprint(tmp.path(), WalkConfig::default(), far_off()).text,
            expected
        );

        let tmp = tree_of_dirs(DIRS_SHOWN);
        let expected = format!(
            "{}\n  dirs: d00/ d01/ d02/ d03/ d04/ d05/ d06/ d07/ d08/ d09/",
            python_header(tmp.path(), "20 source files, 10 directories")
        );
        assert_eq!(
            fingerprint(tmp.path(), WalkConfig::default(), far_off()).text,
            expected
        );
    }

    /// A tree holding each of `files`, a path relative to its root, with
    /// one line of Python in it.
    fn tree_of_files(files: &[&str]) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        for file in files {
            let path = tmp.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "x = 1\n").unwrap();
        }
        tmp
    }

    /// The header counted the files of the top two directory levels and
    /// called that the project's size (#383).
    #[test]
    fn the_file_count_covers_the_whole_tree() {
        let tmp = tree_of_files(&[
            "pkg/mod/a.py",
            "pkg/mod/b.py",
            "pkg/mod/sub/c.py",
            "pkg/mod/sub/deeper/d.py",
        ]);
        assert_eq!(
            fingerprint(tmp.path(), WalkConfig::default(), far_off()).text,
            format!(
                "{}\n  dirs: pkg/mod/",
                python_header(tmp.path(), "4 source files, 1 directory")
            )
        );
    }

    /// A `test_*.py` file below the root shows the Python test style with
    /// either separator. The check looked for `/test_` in the path's text,
    /// which a Windows path never holds (#428).
    #[test]
    fn a_python_test_file_in_a_subdirectory_shows_its_style() {
        let style_of = |file: &str| {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("pkg");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(file), "x = 1\n").unwrap();
            let deadline = Deadline::new(far_off());
            let sample = sample_files(tmp.path(), WalkConfig::default(), deadline).unwrap();
            test_style(tmp.path(), Ok(&sample), Some(Lang::Python), deadline)
        };
        assert_eq!(style_of("test_a.py"), Ok(Some("test_*.py".to_string())));
        assert_eq!(style_of("contest_a.py"), Ok(None));
        // `test_*.py` is a Python convention: a Go helper named `test_*.go`
        // does not show it.
        assert_eq!(style_of("test_helpers.go"), Ok(None));
    }

    /// The files of a source set lie deeper than the sample, so its folder
    /// shows the style, in a project of a language that has source sets.
    #[test]
    fn a_source_set_of_tests_shows_its_style() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("src/commonTest/kotlin")).unwrap();
        let deadline = Deadline::new(far_off());
        let sample = sample_files(tmp.path(), WalkConfig::default(), deadline).unwrap();
        let style = |lang| test_style(tmp.path(), Ok(&sample), Some(lang), deadline);
        assert_eq!(style(Lang::Kotlin), Ok(Some("*Test*/".to_string())));
        assert_eq!(style(Lang::Go), Ok(None));
    }

    /// Rust keeps tests in the application's own files, so the line says so
    /// when one of them holds the attribute that marks them.
    #[test]
    fn rust_tests_in_an_application_file_show_their_style() {
        let style_of = |source: &str| {
            let tmp = tempfile::tempdir().unwrap();
            fs::write(tmp.path().join("lib.rs"), source).unwrap();
            let deadline = Deadline::new(far_off());
            let sample = sample_files(tmp.path(), WalkConfig::default(), deadline).unwrap();
            test_style(tmp.path(), Ok(&sample), Some(Lang::Rust), deadline)
        };
        assert_eq!(
            style_of("fn f() {}\n\n#[cfg(test)]\nmod tests {}\n"),
            Ok(Some("in-source #[cfg(test)]".to_string()))
        );
        assert_eq!(style_of("fn f() {}\n"), Ok(None));
    }

    /// The overview walked by hand, so it counted what `.tilthignore` hides
    /// from every search (#383).
    #[test]
    fn the_overview_skips_what_tilthignore_hides() {
        let tmp = tree_of_files(&["app/a.py", "app/b.py", "gen/x.py", "gen/y.py", "gen/z.py"]);
        fs::write(tmp.path().join(".tilthignore"), "gen/\n").unwrap();
        assert_eq!(
            fingerprint(tmp.path(), WalkConfig::default(), far_off()).text,
            format!(
                "{}\n  dirs: app/",
                python_header(tmp.path(), "2 source files, 1 directory")
            )
        );
    }

    /// The count follows the gitignore setting, as every search does.
    #[test]
    fn the_file_count_follows_the_gitignore_setting() {
        let tmp = tree_of_files(&["app/a.py", "app/b.py", "gen/x.py"]);
        fs::write(tmp.path().join(".gitignore"), "gen/\n").unwrap();
        let header = |respect_gitignore| {
            let walk = WalkConfig {
                respect_gitignore,
                ..WalkConfig::default()
            };
            fingerprint(tmp.path(), walk, far_off())
                .text
                .lines()
                .next()
                .map(str::to_string)
        };
        assert_eq!(
            header(false),
            Some(python_header(tmp.path(), "3 source files, 1 directory"))
        );
        assert_eq!(
            header(true),
            Some(python_header(tmp.path(), "2 source files, 1 directory"))
        );
    }

    /// A walk that stops at its cap shows its count as a lower bound,
    /// never as an exact size (#383). The walk's entries are the root, the
    /// directory and its files, so a cap of four counts two of three files.
    /// The cap holds on every run, so it cuts nothing a faster run would
    /// have shown, and no deadline note names the count.
    #[test]
    fn a_count_cut_short_says_so() {
        let tmp = tree_of_files(&["app/a.py", "app/b.py", "app/c.py"]);
        let overview = |cap| {
            let overview = fingerprint_inner(
                tmp.path(),
                WalkConfig::default(),
                cap,
                Deadline::new(far_off()),
            );
            let header = overview.text.lines().next().map(str::to_string);
            (header, overview.cut)
        };
        assert_eq!(
            overview(4),
            (
                Some(python_header(tmp.path(), "2+ source files, 1 directory")),
                vec![]
            )
        );
        assert_eq!(
            overview(5),
            (
                Some(python_header(tmp.path(), "3 source files, 1 directory")),
                vec![]
            )
        );
    }

    /// The `deps:` line of a manifest with `n` dependencies.
    fn deps_line(n: usize) -> String {
        let tmp = tempfile::tempdir().unwrap();
        let deps: Vec<String> = (0..n).map(|i| format!("\"dep{i:02}\": \"1\"")).collect();
        fs::write(
            tmp.path().join("package.json"),
            format!("{{\"dependencies\": {{{}}}}}", deps.join(", ")),
        )
        .unwrap();
        let summary = fingerprint(tmp.path(), WalkConfig::default(), far_off()).text;
        summary
            .lines()
            .find(|line| line.starts_with("  deps: "))
            .unwrap_or_else(|| panic!("no deps line: {summary}"))
            .to_string()
    }

    /// The summary listed ten dependencies and said nothing of the rest
    /// (#343).
    #[test]
    fn the_startup_summary_counts_the_deps_it_leaves_out() {
        assert_eq!(
            deps_line(DEPS_SHOWN + 1),
            "  deps: dep00, dep01, dep02, dep03, dep04, dep05, dep06, dep07, dep08, dep09, \
             and 1 more"
        );
        assert_eq!(
            deps_line(DEPS_SHOWN),
            "  deps: dep00, dep01, dep02, dep03, dep04, dep05, dep06, dep07, dep08, dep09"
        );
    }

    /// The hot files of a Rust tree where two files import each of `n`
    /// modules.
    fn hot_of(n: usize) -> Option<String> {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(&src).unwrap();
        let modules: Vec<String> = (0..n).map(|i| format!("h{i}")).collect();
        for module in &modules {
            fs::write(src.join(format!("{module}.rs")), "").unwrap();
        }
        for user in ["a.rs", "b.rs"] {
            fs::write(
                src.join(user),
                format!("use crate::{{{}}};\n", modules.join(", ")),
            )
            .unwrap();
        }
        let deadline = Deadline::new(far_off());
        let sample = sample_files(tmp.path(), WalkConfig::default(), deadline).unwrap();
        hot_files(tmp.path(), Ok(&sample), Ok(Some(Lang::Rust)), deadline).unwrap()
    }

    /// The summary listed five hot files and said nothing of the rest
    /// (#343).
    #[test]
    fn the_startup_summary_counts_the_hot_files_it_leaves_out() {
        assert_eq!(
            hot_of(HOT_SHOWN + 1).as_deref(),
            Some(
                "src/h0.rs ×2, src/h1.rs ×2, src/h2.rs ×2, src/h3.rs ×2, src/h4.rs ×2, and 1 more"
            )
        );
        assert_eq!(
            hot_of(HOT_SHOWN).as_deref(),
            Some("src/h0.rs ×2, src/h1.rs ×2, src/h2.rs ×2, src/h3.rs ×2, src/h4.rs ×2")
        );
    }

    /// Editors on Windows save `package.json` with a byte-order mark, and
    /// `serde_json` refuses one, so the manifest vanished from the fingerprint.
    #[test]
    fn a_byte_order_mark_keeps_the_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(
            tmp.path().join("package.json"),
            "\u{feff}{\"name\": \"bom-app\", \"version\": \"1.2.3\"}\n",
        )
        .unwrap();
        let manifest = parse_manifest(tmp.path(), Manifest::PackageJson).expect("manifest parsed");
        assert_eq!(manifest.name.as_deref(), Some("bom-app"));
    }

    /// A manifest that parses and holds nothing is read, and shows as its
    /// file name alone. Only a manifest that does not parse, or is binary,
    /// is unreadable (#484).
    #[test]
    fn only_a_manifest_that_does_not_parse_is_unreadable() {
        let nothing = ManifestInfo {
            name: None,
            version: None,
            deps: Vec::new(),
        };
        for (manifest, holds_nothing, broken) in [
            (Manifest::Cargo, "", "[package"),
            (Manifest::PackageJson, "{}", "{broken"),
            (Manifest::GoMod, "", "module x\0"),
            (Manifest::PyProject, "", "[project"),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join(manifest.file_name());
            fs::write(&path, holds_nothing).unwrap();
            assert_eq!(parse_manifest(tmp.path(), manifest).as_ref(), Ok(&nothing));
            fs::write(&path, broken).unwrap();
            assert_eq!(parse_manifest(tmp.path(), manifest), Err(Unreadable));
        }
    }

    /// A manifest that is valid in its format is read, whatever shape its
    /// fields have: a field the overview cannot use is left out, and the
    /// rest is kept. A workspace member's `version.workspace = true` made
    /// the whole `Cargo.toml` unreadable, though cargo reads it.
    #[test]
    fn a_field_of_another_shape_is_left_out_and_the_rest_is_read() {
        let info = |name: &str, deps: &[&str]| ManifestInfo {
            name: Some(name.to_string()),
            version: None,
            deps: deps.iter().map(|dep| (*dep).to_string()).collect(),
        };
        for (manifest, content, expected) in [
            (
                Manifest::Cargo,
                "[package]\nname = \"member\"\nversion.workspace = true\n\n\
                 [dependencies]\nserde = { workspace = true }\n",
                info("member", &["serde"]),
            ),
            (
                Manifest::Cargo,
                "[package]\nname = \"member\"\ndependencies = \"none\"\n",
                info("member", &[]),
            ),
            (
                Manifest::PackageJson,
                "{\"name\": \"app\", \"version\": 1, \"dependencies\": {\"left-pad\": \"1\"}}",
                info("app", &["left-pad"]),
            ),
            (
                Manifest::PackageJson,
                "{\"name\": \"app\", \"dependencies\": []}",
                info("app", &[]),
            ),
            (
                Manifest::PyProject,
                "[project]\nname = \"app\"\nversion = 2\ndependencies = [\"requests>=2\", 3]\n",
                info("app", &["requests"]),
            ),
            (
                Manifest::PyProject,
                "[project]\nname = \"app\"\ndependencies = \"requests\"\n",
                info("app", &[]),
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            fs::write(tmp.path().join(manifest.file_name()), content).unwrap();
            assert_eq!(
                parse_manifest(tmp.path(), manifest),
                Ok(expected),
                "{content}"
            );
        }
        // JSON that is no object is not a `package.json`.
        assert_eq!(parse_package_json("[]"), Err(Unreadable));
    }

    /// A manifest the overview could not read took the `hot`, `git:` and
    /// `tests:` lines with it: they were written for a manifest that parsed
    /// and for none at all, and a manifest found but not parsed took
    /// neither branch (#484). Each kind of manifest, broken, keeps every
    /// line the tree shows without it, and adds a `manifest:` line that
    /// says it could not be read.
    #[test]
    fn a_manifest_that_does_not_parse_keeps_the_other_lines() {
        // A NUL makes a file binary. `go.mod` is read line by line, so no
        // text breaks it.
        let broken: [(&str, &[u8]); 4] = [
            ("Cargo.toml", b"[package"),
            ("package.json", b"{broken"),
            ("go.mod", b"module x\0"),
            ("pyproject.toml", b"[project"),
        ];
        for (file, content) in broken {
            let repo = crate::git::tests::repo();
            let root = repo.path();
            // Git leaves the manifest out of its count of changed files, so
            // the `git:` line is the same with it and without it.
            fs::write(root.join(".git/info/exclude"), file).unwrap();
            for (path, text) in [
                ("app/a.py", "x = 1\n"),
                ("app/b.py", "from . import a\n"),
                ("app/c.py", "from . import a\n"),
                ("tests/test_a.py", "x = 1\n"),
            ] {
                let path = root.join(path);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, text).unwrap();
            }
            let without = fingerprint(root, WalkConfig::default(), far_off()).text;
            for line in ["\n  hot ", "\n  git: ", "\n  tests: "] {
                assert!(without.contains(line), "{without}");
            }

            fs::write(root.join(file), content).unwrap();
            let with = fingerprint(root, WalkConfig::default(), far_off());
            assert_eq!(
                with.text,
                format!("{without}\n  manifest: {file}, unreadable")
            );
            // A manifest that cannot be read is not one the deadline cut.
            assert_eq!(with.cut, []);
        }
    }

    /// Git's output was read only once git exited, and a pipe holds 64 KiB,
    /// so a `git status` that printed more waited for the time limit, and the
    /// line then said `clean` (#356).
    #[test]
    fn a_status_longer_than_a_pipe_is_counted() {
        let repo = crate::git::tests::repo();
        for i in 0..2500 {
            fs::write(
                repo.path()
                    .join(format!("untracked-file-with-a-long-name-{i}.txt")),
                "",
            )
            .unwrap();
        }
        let line = git_context(repo.path(), Deadline::new(far_off()))
            .unwrap()
            .expect("a git line");
        assert!(line.ends_with(", 2500 uncommitted files"), "{line}");
    }

    /// A deadline only a hung git would miss.
    fn far_off() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    /// The branch is named, and on a detached HEAD the short commit id,
    /// each as git itself names it.
    #[test]
    fn the_git_line_names_the_branch_or_the_detached_commit() {
        let repo = crate::git::tests::repo();
        let dir = repo.path();
        git(dir, &["commit", "-q", "--allow-empty", "-m", "first"]);
        let branch = git(dir, &["branch", "--show-current"]);
        assert_eq!(
            git_context(dir, Deadline::new(far_off())),
            Ok(Some(format!("branch {branch}, clean")))
        );

        git(dir, &["checkout", "-q", "--detach"]);
        let commit = git(dir, &["rev-parse", "--short", "HEAD"]);
        assert_eq!(
            git_context(dir, Deadline::new(far_off())),
            Ok(Some(format!("branch {commit}, clean")))
        );
    }

    /// A `git:` line git could not finish in time is left out, so it never
    /// calls a dirty checkout `clean` (#356).
    #[test]
    fn a_git_line_out_of_time_is_left_out() {
        let repo = crate::git::tests::repo();
        fs::write(repo.path().join("new.txt"), "").unwrap();
        let line = git_context(repo.path(), Deadline::new(far_off()))
            .unwrap()
            .expect("a git line");
        assert!(line.ends_with(", 1 uncommitted file"), "{line}");
        assert_eq!(
            git_context(repo.path(), Deadline::new(Instant::now())),
            Err(OutOfTime)
        );
    }

    /// The 250 ms budget was a log line: the overview measured its time,
    /// wrote to stderr when it ran over, and did all the work anyway
    /// (#385). Each part now checks the deadline, so one already past
    /// starts no part at all. This tree has a line of every kind, so each
    /// part is shown to have work to skip.
    #[test]
    fn a_deadline_already_past_gives_no_overview() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let walk = WalkConfig::default();
        let past = Deadline::new(Instant::now());
        let ahead = Deadline::new(far_off());

        assert!(count_sources(root, walk, COUNT_CAP, ahead).is_ok());
        assert!(count_sources(root, walk, COUNT_CAP, past).is_err());

        let sample = sample_files(root, walk, ahead).unwrap();
        assert!(sample_files(root, walk, past).is_err());

        let rust = Some(Lang::Rust);
        assert!(hot_files(root, Ok(&sample), Ok(rust), ahead).is_ok_and(|hot| hot.is_some()));
        assert_eq!(hot_files(root, Ok(&sample), Ok(rust), past), Err(OutOfTime));
        let tests = test_style(root, Ok(&sample), rust, ahead);
        assert!(tests.is_ok_and(|tests| tests.is_some()));
        assert_eq!(test_style(root, Ok(&sample), rust, past), Err(OutOfTime));
        // Without Rust the line reads no files, and still starts no later.
        let tests = test_style(root, Ok(&sample), None, ahead);
        assert!(tests.is_ok_and(|tests| tests.is_some()));
        assert_eq!(test_style(root, Ok(&sample), None, past), Err(OutOfTime));

        assert_eq!(
            fingerprint(root, walk, past.at),
            Overview {
                text: String::new(),
                cut: Part::ALL.to_vec(),
            }
        );
    }

    /// A clock for a deadline at `at`: its first `before` reads fall before
    /// `at`, and every read from then on falls on it. It counts its reads
    /// in `reads`. Git's runner reads the system clock, so `at` decides
    /// whether git has time.
    fn clock(at: Instant, before: usize, reads: &Cell<usize>) -> impl Fn() -> Instant + '_ {
        move || {
            let read = reads.get();
            reads.set(read + 1);
            if read < before {
                at.checked_sub(Duration::from_secs(1))
                    .expect("an instant a second before the deadline")
            } else {
                at
            }
        }
    }

    /// The overview of `root` with a deadline at `at` that the overview's
    /// clock reaches on its read number `before`, and how many times the
    /// clock was read.
    fn overview_by(root: &Path, at: Instant, before: usize) -> (Overview, usize) {
        let reads = Cell::new(0);
        let now = clock(at, before, &reads);
        let overview = fingerprint_inner(
            root,
            WalkConfig::default(),
            COUNT_CAP,
            Deadline { at, now: &now },
        );
        (overview, reads.get())
    }

    /// A Python project whose overview has a line of every kind but `git:`.
    fn project_of_every_line() -> tempfile::TempDir {
        let tmp = tree_of_files(&["app/a.py", "app/b.py", "app/c.py", "tests/test_a.py"]);
        // Two files import app/a.py, so the `hot` line has a file to show.
        for user in ["app/b.py", "app/c.py"] {
            fs::write(tmp.path().join(user), "from . import a\n").unwrap();
        }
        fs::write(
            tmp.path().join("pyproject.toml"),
            "[project]\nname = \"app\"\ndependencies = [\"requests\"]\n",
        )
        .unwrap();
        tmp
    }

    /// The note was written whenever the clock was past the deadline at the
    /// end, so a last part that started in time and ended late got it,
    /// though it left nothing out (#433). Here the deadline falls at every
    /// read of the clock in turn, from before the first check to after the
    /// last one, and the note comes exactly when the overview lacks a line
    /// or shows a lower bound.
    #[test]
    fn the_note_comes_only_when_the_overview_lacks_something() {
        let tmp = project_of_every_line();
        let at = far_off();
        let (whole, reads) = overview_by(tmp.path(), at, usize::MAX);
        assert_eq!(whole.cut, []);
        for line in [
            "  dirs: ",
            "  deps: ",
            "  hot ",
            "  tests: ",
            "  manifest: ",
        ] {
            assert!(whole.text.contains(line), "{}", whole.text);
        }

        for before in 0..=reads {
            let (overview, _) = overview_by(tmp.path(), at, before);
            assert_eq!(
                overview.deadline_note().is_some(),
                overview.text != whole.text,
                "deadline at read {before} of {reads}: {overview:?}"
            );
        }
    }

    /// A deadline that cuts the `git:` line and nothing else gives a note
    /// that names it (#433).
    #[test]
    fn a_deadline_that_cuts_the_git_line_names_it() {
        let repo = crate::git::tests::repo();
        fs::write(repo.path().join("a.py"), "x = 1\n").unwrap();
        // Past on the system clock, which git reads; the overview's own
        // clock never reaches it.
        let (overview, _) = overview_by(repo.path(), Instant::now(), usize::MAX);
        assert_eq!(overview.cut, [Part::Git]);
        let note = overview.deadline_note().expect("a deadline note");
        assert!(note.ends_with(Part::Git.name()), "{note}");
    }

    /// Wherever the deadline falls, the overview names each part it cut:
    /// an earlier deadline cuts every part a later one cut, every part is
    /// cut by some deadline, and a file count cut short reads as a lower
    /// bound.
    #[test]
    fn every_part_the_deadline_cuts_is_named() {
        let tmp = project_of_every_line();
        let at = far_off();
        let (whole, checks) = overview_by(tmp.path(), at, usize::MAX);
        assert_eq!(whole.cut, []);

        let mut named = Vec::new();
        let mut cut_later: Vec<Part> = Vec::new();
        for before in (0..=checks).rev() {
            let (overview, _) = overview_by(tmp.path(), at, before);
            assert!(
                cut_later.iter().all(|part| overview.cut.contains(part)),
                "a deadline at read {before} cut {:?}, one read later {cut_later:?}",
                overview.cut
            );
            if overview.cut.contains(&Part::SourceFiles) && !overview.text.is_empty() {
                let header = overview.text.lines().next().unwrap_or_default();
                assert!(header.contains("+ source"), "{header}");
            }
            for part in &overview.cut {
                if !named.contains(part) {
                    named.push(*part);
                }
            }
            cut_later = overview.cut;
        }
        named.sort_by_key(|part| Part::ALL.iter().position(|p| p == part));
        assert_eq!(named, Part::ALL);
    }

    /// The overview of a tree of 100,000 small files, all within the
    /// sample's depth, ends within its limit and one step. Wall time is
    /// measured here, never asserted in CI.
    #[test]
    #[ignore = "measures wall time: cargo test --release -- --ignored a_tree_of_100k"]
    fn a_tree_of_100k_files_ends_within_the_limit() {
        let tmp = tempfile::tempdir().unwrap();
        for d in 0..100 {
            let dir = tmp.path().join(format!("d{d:02}"));
            fs::create_dir_all(&dir).unwrap();
            for f in 0..1000 {
                fs::write(dir.join(format!("f{f:04}.py")), "x = 1\n").unwrap();
            }
        }
        let start = Instant::now();
        let summary = fingerprint(tmp.path(), WalkConfig::default(), start + LIMIT).text;
        let elapsed = start.elapsed();
        println!("{}ms\n{summary}", elapsed.as_millis());
        assert!(elapsed < LIMIT + Duration::from_millis(50), "{elapsed:?}");
    }

    #[test]
    fn test_fingerprint_empty_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let output = fingerprint(tmp.path(), WalkConfig::default(), far_off()).text;

        // Empty dir: should produce minimal output or empty
        // With 0 files and 0 modules, the header will say "0 source files"
        // but that's fine — it's still useful context
        assert!(
            output.is_empty() || output.contains("0 source files"),
            "empty dir should produce empty or minimal output, got: {output}"
        );
    }

    #[test]
    fn test_manifest_parsing() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let info = parse_manifest(root, Manifest::Cargo).expect("should parse Cargo.toml");

        assert_eq!(info.name.as_deref(), Some("tilth"));
        assert!(info.version.is_some(), "should have a version");
        assert!(
            info.deps.iter().any(|d| d == "clap"),
            "deps should include clap: {:?}",
            info.deps
        );
        assert!(
            info.deps.iter().any(|d| d == "dashmap"),
            "deps should include dashmap: {:?}",
            info.deps
        );
    }
}

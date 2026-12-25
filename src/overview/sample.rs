//! The walks behind the overview: how many source files the tree holds, and
//! a sample of its top that says where they are.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::{Deadline, OutOfTime};
use tilth_core::program::lang::test_convention;
use tilth_core::program::table::spec;
use tilth_core::program::walk::{base_walk_builder, narrow};
use tilth_core::{FileType, Lang, WalkConfig, detect_file_type};

/// The depth of the deepest file the `dirs` and `tests` lines look at, below
/// the root or the workspace member it is in: one two directories down.
const SAMPLE_DEPTH: usize = 3;
/// Folders of any depth whose code is no part of what the project is: its
/// tests, docs, examples and tooling. The `dirs` line leaves them out.
const NOT_SOURCE: &[&str] = &[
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
];

/// Source files per language, from a walk of the whole tree that may stop
/// at its cap or its deadline.
pub(super) struct SourceCount {
    by_lang: HashMap<Lang, usize>,
    /// Why the walk stopped.
    pub(super) end: WalkEnd,
}

impl SourceCount {
    /// The language of the most files, and how many are in it. A tie goes to
    /// the name first in alphabetical order, since the map iterates in a
    /// random one.
    pub(super) fn primary(&self) -> Option<(Lang, usize)> {
        let counts = self.by_lang.iter().map(|(&lang, &files)| (lang, files));
        counts.min_by_key(|&(lang, files)| (Reverse(files), spec(lang).display))
    }
}

/// Why the walk of the file count stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WalkEnd {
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
pub(super) fn count_sources(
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

/// What the walk of the top of the tree found.
#[derive(Default)]
pub(super) struct Sample {
    /// The directories that hold code files, by their path below the root:
    /// a workspace member, or one at most two levels down.
    modules: HashMap<String, Module>,
    /// The code files found.
    pub(super) code_files: Vec<PathBuf>,
    /// The directories found, by their paths below the root.
    pub(super) dirs: BTreeSet<PathBuf>,
    /// The test conventions of the code files found.
    pub(super) test_conventions: BTreeSet<&'static str>,
}

/// A directory that holds code files.
#[derive(Default)]
struct Module {
    /// Whether it is a member of the workspace.
    is_member: bool,
    /// Its code files per language.
    by_lang: HashMap<Lang, usize>,
}

impl Sample {
    /// The directories the `dirs` line lists, most files first: the
    /// workspace's members, and the others with two or more files of `lang`.
    pub(super) fn dirs<'a>(&'a self, lang: Option<Lang>) -> Vec<String> {
        let listed = |(name, module): (&'a String, &Module)| {
            let files = *module.by_lang.get(&lang?)?;
            (module.is_member || files >= 2).then_some((name.as_str(), files))
        };
        let mut dirs: Vec<(&str, usize)> = self.modules.iter().filter_map(listed).collect();
        // Where one folder holds them all, each is named from there: `diff`,
        // for `src/diff`.
        if let Some(around) = folder_around(&dirs) {
            dirs = dirs
                .into_iter()
                .filter_map(|(name, files)| Some((name.strip_prefix(&around)?, files)))
                .collect();
        }
        dirs.retain(|(name, _)| {
            let name = name.to_lowercase();
            !name.split('/').any(|part| NOT_SOURCE.contains(&part))
        });
        dirs.sort_by_key(|&(name, files)| (Reverse(files), name));
        dirs.into_iter().map(|(name, _)| name.to_owned()).collect()
    }
}

/// The folder every one of `dirs` is or is in, with its slash. `None` for a
/// single one, which goes by its whole name.
fn folder_around(dirs: &[(&str, usize)]) -> Option<String> {
    let [(first, _), _, ..] = dirs else {
        return None;
    };
    let top = first.split('/').next()?;
    let around = format!("{top}/");
    let is_in = |&(name, _): &(&str, usize)| name == top || name.starts_with(&around);
    dirs.iter().all(is_in).then_some(around)
}

/// What the sample shows the top of: the project, and each member of its
/// workspace.
struct Units {
    root: PathBuf,
    members: HashSet<PathBuf>,
    /// The members and every directory between the root and one of them.
    leading: HashSet<PathBuf>,
}

impl Units {
    fn new(root: &Path, members: &[PathBuf]) -> Self {
        let members: HashSet<PathBuf> = members
            .iter()
            .filter(|member| *member != root && member.starts_with(root))
            .cloned()
            .collect();
        let leading = members
            .iter()
            .flat_map(|member| member.ancestors().take_while(|dir| *dir != root))
            .map(Path::to_path_buf)
            .collect();
        Self {
            root: root.to_path_buf(),
            members,
            leading,
        }
    }

    /// The innermost member that `path` is, or is in.
    fn member<'a>(&self, path: &'a Path) -> Option<&'a Path> {
        path.ancestors().find(|dir| self.members.contains(*dir))
    }

    /// Whether the sample holds `path`: it is near the top of its unit, or
    /// on the way to a member.
    fn sampled(&self, path: &Path) -> bool {
        self.leading.contains(path)
            || path
                .strip_prefix(self.member(path).unwrap_or(&self.root))
                .is_ok_and(|below| below.components().count() <= SAMPLE_DEPTH)
    }

    /// The depth below the root of the deepest entry the sample can hold.
    fn depth(&self) -> usize {
        let below_root = |member: &PathBuf| {
            member
                .strip_prefix(&self.root)
                .map_or(0, |below| below.components().count())
        };
        SAMPLE_DEPTH + self.members.iter().map(below_root).max().unwrap_or(0)
    }
}

/// The top of the tree the `dirs` and `tests` lines describe: files up to
/// two directories below the root, or below the workspace member in
/// `members` they are in, and directories down to that depth. `Err` when
/// `deadline` passes before the walk is done.
pub(super) fn sample_files(
    root: &Path,
    members: &[PathBuf],
    walk: WalkConfig,
    deadline: Deadline,
) -> Result<Sample, OutOfTime> {
    let mut sample = Sample::default();
    let units = Arc::new(Units::new(root, members));
    let mut builder = base_walk_builder(root, walk);
    builder.max_depth(Some(units.depth()));
    let of_walk = Arc::clone(&units);
    narrow(&mut builder, walk, move |entry| {
        of_walk.sampled(entry.path())
    });
    for entry in builder.build().flatten() {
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
            let below = entry.path().strip_prefix(root);
            sample.dirs.extend(below.map(Path::to_path_buf));
        } else if ft.is_file() {
            let path = entry.path();
            let FileType::Code(lang) = detect_file_type(path) else {
                continue;
            };
            sample.test_conventions.extend(test_convention(path, root));
            sample.code_files.push(path.to_path_buf());

            // A file at the root is in no module.
            let member = units.member(path);
            let (module, levels) = match (member, path.parent()) {
                (Some(member), _) => (member, usize::MAX),
                (None, Some(dir)) => (dir, 2),
                (None, None) => continue,
            };
            let Ok(module) = module.strip_prefix(root) else {
                continue;
            };
            #[expect(
                clippy::disallowed_methods,
                reason = "by design: a module's name, printed through `shown::path`"
            )]
            let dirs: Vec<_> = module
                .components()
                .take(levels)
                .map(|c| c.as_os_str().to_string_lossy())
                .collect();
            if !dirs.is_empty() {
                let module = sample.modules.entry(dirs.join("/")).or_default();
                module.is_member = member.is_some();
                *module.by_lang.entry(lang).or_insert(0) += 1;
            }
        }
    }
    Ok(sample)
}

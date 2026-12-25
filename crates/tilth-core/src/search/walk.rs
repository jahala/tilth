//! The shared directory walker: one policy for which files every search,
//! callers walk and map visits.

use std::ffi::OsStr;
use std::num::NonZeroUsize;
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, mpsc};

use ignore::{DirEntry, WalkBuilder, WalkState};

use crate::error::TilthError;

// Directories that are always skipped — build artifacts, dependencies, VCS internals.
// Keep this list even when ignore files are disabled; it covers common
// high-volume directories that are rarely useful search targets.
pub(crate) const SKIP_DIRS: &[&str] = &[
    ".git",
    ".jj",
    ".hg",
    ".svn",
    "node_modules",
    "target",
    "dist",
    "build",
    "__pycache__",
    ".pycache",
    "vendor",
    ".next",
    ".nuxt",
    "coverage",
    ".cache",
    ".tox",
    ".venv",
    "site-packages",
    ".eggs",
    ".mypy_cache",
    ".ruff_cache",
    ".pytest_cache",
    ".turbo",
    ".parcel-cache",
    ".svelte-kit",
    "out",
    ".output",
    ".vercel",
    ".netlify",
    ".gradle",
    ".idea",
    ".scala-build",
    ".bloop",
    ".metals",
];

/// The flag that stops a walk: once it is set, the walker hands out no
/// further entry below the walk's root. Clones share the flag.
#[derive(Clone, Debug, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    /// Stop every walk that carries this flag.
    pub fn set(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    /// Whether the flag is set.
    #[must_use]
    pub fn is_set(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Two flags are equal when they are the same flag.
impl PartialEq for Cancel {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Cancel {}

/// The flag of every walk that nothing stops: the CLI's, and the MCP
/// server's outside a call's time limit.
static NEVER: LazyLock<Cancel> = LazyLock::new(Cancel::default);

/// How walks run. The binary builds it once at startup and passes it to
/// every walk; an MCP call may set its own `respect_gitignore`, and a call
/// within a time limit its own `cancel`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WalkConfig<'a> {
    /// Worker threads for a parallel walk. `None` lets the walker choose.
    pub threads: Option<NonZeroUsize>,
    /// Whether walks honor `.gitignore`, `.ignore` and Git exclude rules.
    pub respect_gitignore: bool,
    /// Stops the walk when set.
    pub cancel: &'a Cancel,
}

impl WalkConfig<'_> {
    /// Half the available cores, kept between 2 and 6, or 4 when the core
    /// count is unknown.
    #[must_use]
    pub fn default_threads() -> NonZeroUsize {
        const TWO: NonZeroUsize = NonZeroUsize::MIN.saturating_add(1);
        const FOUR: NonZeroUsize = NonZeroUsize::MIN.saturating_add(3);
        const SIX: NonZeroUsize = NonZeroUsize::MIN.saturating_add(5);
        std::thread::available_parallelism().map_or(FOUR, |cores| {
            NonZeroUsize::new(cores.get() / 2).map_or(TWO, |half| half.clamp(TWO, SIX))
        })
    }
}

impl Default for WalkConfig<'static> {
    /// [`default_threads`](Self::default_threads) workers, gitignore off,
    /// and a flag nothing sets.
    fn default() -> Self {
        Self {
            threads: Some(Self::default_threads()),
            respect_gitignore: false,
            cancel: &NEVER,
        }
    }
}

/// Where and how one walk runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Walk<'a> {
    /// The directory the walk starts from, and the one answers show paths
    /// relative to.
    pub scope: &'a Path,
    /// One file in `scope` that the walk visits alone. Like `scope`, it is
    /// a root the caller named: no ignore file hides it, and `glob`, which
    /// filters what lies below a root, does not apply to it.
    pub file: Option<&'a Path>,
    /// A file pattern that narrows the walk: a whitelist such as `*.rs`, or
    /// a negation such as `!*.md`. `None`, or an empty pattern, visits every
    /// file.
    pub glob: Option<&'a str>,
    /// Threads, whether gitignore-style files apply, and what stops it.
    pub config: WalkConfig<'a>,
}

impl<'a> Walk<'a> {
    /// A walk of every file under `scope`.
    #[must_use]
    pub const fn new(scope: &'a Path, config: WalkConfig<'a>) -> Self {
        Self {
            scope,
            file: None,
            glob: None,
            config,
        }
    }

    /// The path the walk covers, as an answer's header names it: `file`
    /// when the walk visits one, else `scope`.
    #[must_use]
    pub const fn searched(&self) -> &'a Path {
        match self.file {
            Some(file) => file,
            None => self.scope,
        }
    }
}

/// Shared walker policy: searches files except known junk directories and
/// `.tilthignore` entries. Gitignore-style files are opt-in.
/// Parent `.tilthignore` files apply at every level above the scope.
/// The scope itself is an explicit traversal root: `--scope src/tmp` searches
/// that directory even if a parent `.gitignore` excludes `src/tmp/`; ignore
/// rules still filter entries beneath the scope.
/// Used by both the parallel search walker (`walker()`) and the sequential map
/// walker (the `tilth` binary's `map::generate`), which each apply their own final
/// `.max_depth()`/`.threads()` and `.build()`/`.build_parallel()`.
#[must_use]
pub fn base_walk_builder(scope: &Path, config: WalkConfig) -> WalkBuilder {
    let respect_gitignore = config.respect_gitignore;
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: the one walker every other walk builds on"
    )]
    let mut builder = WalkBuilder::new(scope);
    builder
        .follow_links(true)
        .same_file_system(true) // Stop at mount boundaries (NFS, external volumes).
        .hidden(false)
        .git_ignore(respect_gitignore)
        .git_global(respect_gitignore)
        .git_exclude(respect_gitignore)
        .ignore(respect_gitignore)
        .require_git(!respect_gitignore)
        .parents(true)
        .add_custom_ignore_filename(".tilthignore");
    narrow(&mut builder, config, |_| true);
    builder
}

/// Narrows `builder`, a [`base_walk_builder`] of `config`, to the entries
/// `keep` accepts too, and what lies below those. A builder holds one
/// filter, so this sets the shared policy again beside `keep`, and a second
/// call replaces the first.
pub fn narrow(
    builder: &mut WalkBuilder,
    config: WalkConfig,
    keep: impl Fn(&ignore::DirEntry) -> bool + Send + Sync + 'static,
) {
    let cancel = config.cancel.clone();
    builder.filter_entry(move |entry| include_entry(entry, &cancel) && keep(entry));
}

/// Whether a walk visits `entry`: none once `cancel` is set.
fn include_entry(entry: &ignore::DirEntry, cancel: &Cancel) -> bool {
    if cancel.is_set() {
        return false;
    }
    if entry.file_type().is_some_and(|ft| ft.is_dir())
        && let Some(name) = entry.file_name().to_str()
    {
        return !SKIP_DIRS.contains(&name);
    }
    true
}

/// Build a parallel directory walker over `.tilthignore`-filtered files except
/// known junk directories. Gitignore-style files are opt-in.
/// A `walk.glob` applies a file-pattern filter (whitelist or negation).
/// The glob only narrows the walk: it never brings back an entry that an
/// ignore file or `SKIP_DIRS` hides.
pub fn walker(walk: Walk<'_>) -> Result<ParallelWalk, TilthError> {
    walk_builder(walk).map(|builder| ParallelWalk::new(builder, walk.config))
}

/// A parallel walk that stops once its [`Cancel`] is set.
pub struct ParallelWalk {
    walk: ignore::WalkParallel,
    cancel: Cancel,
}

impl ParallelWalk {
    /// `builder` walked on `config`'s threads, stopped by its [`Cancel`]:
    /// for a caller that sets its own `.max_depth()` on [`walk_builder`].
    #[must_use]
    pub fn new(mut builder: WalkBuilder, config: WalkConfig) -> Self {
        // The walker reads 0 as "choose for me".
        builder.threads(config.threads.map_or(0, NonZeroUsize::get));
        Self {
            walk: builder.build_parallel(),
            cancel: config.cancel.clone(),
        }
    }

    /// What the walk's visitors make of its files, each with its file, in path
    /// order. `visitors` builds one visitor per thread, which may keep a
    /// buffer or a parser of its own. A visitor is given each file and gives
    /// back what it found there, if anything; one that breaks stops the walk
    /// for every thread. An entry that cannot be read is left out.
    ///
    /// Once the flag is set, every visitor quits at its next entry: the filter
    /// cannot stop the files the walk has already queued.
    pub fn collect<T, V>(self, mut visitors: impl FnMut() -> V) -> Vec<(DirEntry, T)>
    where
        T: Send,
        V: FnMut(&Path) -> ControlFlow<Option<T>, Option<T>> + Send,
    {
        let Self { walk, cancel } = self;
        let (sender, receiver) = mpsc::channel();
        walk.run(|| {
            let (cancel, sender) = (&cancel, sender.clone());
            let mut visit = visitors();
            Box::new(move |entry| {
                if cancel.is_set() {
                    return WalkState::Quit;
                }
                let Ok(entry) = entry else {
                    return WalkState::Continue;
                };
                if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                    return WalkState::Continue;
                }
                let (found, next) = match visit(entry.path()) {
                    ControlFlow::Continue(found) => (found, WalkState::Continue),
                    ControlFlow::Break(found) => (found, WalkState::Quit),
                };
                if let Some(found) = found {
                    // It fails only without a receiver, which outlives the walk.
                    let _ = sender.send((entry, found));
                }
                next
            })
        });
        drop(sender);
        let mut files: Vec<_> = receiver.into_iter().collect();
        // The threads finish in any order.
        files.sort_unstable_by(|(a, _), (b, _)| a.path().cmp(b.path()));
        files
    }
}

/// How many files [`rounds`] gives at a time: enough to keep every thread
/// reading, and few enough that a walk can stop soon.
pub(super) const ROUND: usize = 64;

/// The files of `walk` in path order, a round at a time, for a walk that may
/// stop between two: what it has read by then depends on the tree alone.
pub(super) fn rounds(walk: Walk<'_>) -> Result<impl Iterator<Item = Vec<DirEntry>>, TilthError> {
    let mut builder = walk_builder(walk)?;
    let entries = builder.sort_by_file_name(OsStr::cmp).build().flatten();
    let mut files = entries.filter(|entry| entry.file_type().is_some_and(|ft| ft.is_file()));
    Ok(std::iter::from_fn(move || {
        let round: Vec<DirEntry> = files.by_ref().take(ROUND).collect();
        (!round.is_empty()).then_some(round)
    }))
}

/// What `read` finds in each of `files`, read on `config`'s threads until its
/// [`Cancel`] is set, each with its file, in their order.
pub(super) fn read_each<T: Send>(
    files: &[DirEntry],
    config: WalkConfig,
    read: impl Fn(&Path) -> Option<T> + Sync,
) -> Vec<(DirEntry, T)> {
    let threads = config
        .threads
        .or_else(|| std::thread::available_parallelism().ok());
    let threads = threads.map_or(1, NonZeroUsize::get).min(files.len());
    let next = AtomicUsize::new(0);
    let (sender, receiver) = mpsc::channel();
    std::thread::scope(|scope| {
        for _ in 0..threads {
            let (next, read, sender) = (&next, &read, sender.clone());
            scope.spawn(move || {
                while !config.cancel.is_set() {
                    let at = next.fetch_add(1, Ordering::Relaxed);
                    let Some(file) = files.get(at) else {
                        return;
                    };
                    if let Some(found) = read(file.path()) {
                        // It fails only without a receiver, which outlives the threads.
                        let _ = sender.send((at, found));
                    }
                }
            });
        }
    });
    drop(sender);
    let mut found: Vec<(usize, T)> = receiver.into_iter().collect();
    found.sort_unstable_by_key(|(at, _)| *at);
    let found = found.into_iter();
    found
        .map(|(at, found)| (files[at].clone(), found))
        .collect()
}

/// The builder [`walker`] runs, for a caller that needs a sequential walk
/// or its own `.max_depth()` ([`ParallelWalk::new`] runs it in parallel):
/// [`base_walk_builder`] rooted at `walk.file`, else at `walk.scope`, and
/// narrowed by `walk.glob`.
pub fn walk_builder(walk: Walk<'_>) -> Result<WalkBuilder, TilthError> {
    let mut builder = base_walk_builder(walk.searched(), walk.config);
    if let Some(pattern) = walk.glob
        && !pattern.is_empty()
    {
        let mut overrides = ignore::overrides::OverrideBuilder::new(walk.scope);
        overrides
            .add(pattern)
            .map_err(|e| TilthError::InvalidQuery {
                query: pattern.to_string(),
                reason: format!("invalid glob: {e}"),
            })?;
        let overrides = overrides.build().map_err(|e| TilthError::InvalidQuery {
            query: pattern.to_string(),
            reason: format!("invalid glob: {e}"),
        })?;
        // A filter, not the builder's overrides: an override whitelist
        // outranks every ignore file and would bring ignored entries back.
        narrow(&mut builder, walk.config, move |entry| {
            let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());
            !overrides.matched(entry.path(), is_dir).is_ignore()
        });
    }
    Ok(builder)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::path::PathBuf;

    /// The paths of the files a walker visits, in path order.
    fn walk_paths(scope: &Path, glob: Option<&str>) -> Vec<PathBuf> {
        let walk = Walk {
            glob,
            ..Walk::new(scope, WalkConfig::default())
        };
        collect_walk_paths(walker(walk).expect("walker failed"))
    }

    fn walk_paths_with_gitignore(scope: &Path, respect_gitignore: bool) -> Vec<PathBuf> {
        let config = WalkConfig {
            respect_gitignore,
            ..WalkConfig::default()
        };
        collect_walk_paths(walker(Walk::new(scope, config)).expect("walker failed"))
    }

    fn collect_walk_paths(w: ParallelWalk) -> Vec<PathBuf> {
        let files = w.collect(|| |_: &Path| ControlFlow::Continue(Some(())));
        files
            .into_iter()
            .map(|(file, ())| file.into_path())
            .collect()
    }

    fn extensions(paths: &[PathBuf]) -> HashSet<String> {
        paths
            .iter()
            .filter_map(|p| p.extension())
            .map(|e| e.to_str().unwrap().to_owned())
            .collect()
    }

    // ── walker unit tests ──

    #[test]
    fn walker_none_returns_all_file_types() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let all = walk_paths(&scope, None);
        let exts = extensions(&all);
        assert!(exts.contains("rs"), "expected .rs files, got {exts:?}");
        assert_ne!(all.len(), 0, "no files walked under {scope:?}");
    }

    #[test]
    fn walker_gitignore_setting_controls_ignored_files() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join(".git")).unwrap();
        std::fs::create_dir(tmp.path().join("ignored")).unwrap();
        std::fs::write(tmp.path().join(".gitignore"), "ignored/\n").unwrap();
        std::fs::write(tmp.path().join("visible.rs"), "fn visible() {}\n").unwrap();
        std::fs::write(
            tmp.path().join("ignored").join("hidden.rs"),
            "fn hidden() {}\n",
        )
        .unwrap();

        for enabled in [false, true] {
            let rels: HashSet<String> = walk_paths_with_gitignore(tmp.path(), enabled)
                .iter()
                .map(|p| crate::test_paths::relative(p, tmp.path()))
                .collect();
            assert!(
                rels.contains("visible.rs"),
                "visible file missing: {rels:?}"
            );
            assert_eq!(
                rels.contains("ignored/hidden.rs"),
                !enabled,
                "unexpected gitignore behavior with enabled={enabled}: {rels:?}"
            );
        }
    }

    #[test]
    fn walker_respects_tilthignore_by_default() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("ignored")).unwrap();
        std::fs::write(tmp.path().join(".tilthignore"), "ignored/\n").unwrap();
        std::fs::write(tmp.path().join("visible.rs"), "fn visible() {}\n").unwrap();
        std::fs::write(
            tmp.path().join("ignored").join("hidden.rs"),
            "fn hidden() {}\n",
        )
        .unwrap();

        let paths = walk_paths_with_gitignore(tmp.path(), false);
        let rels: HashSet<String> = paths
            .iter()
            .map(|p| crate::test_paths::relative(p, tmp.path()))
            .collect();

        assert!(
            rels.contains("visible.rs"),
            "non-ignored file should be walked: {rels:?}"
        );
        assert!(
            !rels.contains("ignored/hidden.rs"),
            ".tilthignore file should not be walked: {rels:?}"
        );
    }

    #[test]
    fn walker_respects_parent_tilthignore_by_default() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let ignored = src.join("ignored");
        std::fs::create_dir_all(&ignored).unwrap();
        std::fs::write(tmp.path().join(".tilthignore"), "src/ignored/\n").unwrap();
        std::fs::write(src.join("visible.rs"), "fn visible() {}\n").unwrap();
        std::fs::write(ignored.join("hidden.rs"), "fn hidden() {}\n").unwrap();

        let paths = walk_paths_with_gitignore(&src, false);
        let rels: HashSet<String> = paths
            .iter()
            .map(|p| crate::test_paths::relative(p, &src))
            .collect();

        assert!(
            rels.contains("visible.rs"),
            "non-ignored file should be walked: {rels:?}"
        );
        assert!(
            !rels.contains("ignored/hidden.rs"),
            "parent .tilthignore file should not be walked: {rels:?}"
        );
    }

    #[test]
    fn walker_skips_vcs_internal_dirs() {
        // `.jj`/`.hg`/`.svn` are VCS internals like `.git` — never source.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("real.rs"), "fn main() {}").unwrap();
        for vcs in [".jj", ".hg", ".svn"] {
            let dir = tmp.path().join(vcs);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("store.rs"), "fn buried() {}").unwrap();
        }

        let names: Vec<String> = walk_paths(tmp.path(), None)
            .iter()
            .filter_map(|p| Some(p.file_name()?.to_str()?.to_string()))
            .collect();
        assert!(
            names.contains(&"real.rs".to_string()),
            "source file must be found: {names:?}"
        );
        assert!(
            !names.contains(&"store.rs".to_string()),
            "VCS-internal file leaked through the walker: {names:?}"
        );
    }

    #[test]
    fn walker_whitelist_filters_to_matching_extension() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let filtered = walk_paths(&scope, Some("*.rs"));
        assert!(!filtered.is_empty(), "whitelist should find .rs files");
        for p in &filtered {
            assert_eq!(
                p.extension().and_then(|e| e.to_str()),
                Some("rs"),
                "non-.rs file leaked through whitelist: {p:?}"
            );
        }
    }

    /// A tree with a file pattern and a directory pattern in `.tilthignore`,
    /// and two `SKIP_DIRS` entries, none of which a glob may bring back. The
    /// folder of a Python environment can have any name.
    fn glob_fixture() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let files = [
            (".tilthignore", "secret.rs\n*.gen.rs\nprivate/\n"),
            ("src/visible.rs", "fn visible() {}\n"),
            ("src/notes.md", "# notes\n"),
            ("src/secret.rs", "fn secret() {}\n"),
            ("src/api.gen.rs", "fn generated() {}\n"),
            ("src/private/key.rs", "fn key() {}\n"),
            ("lib/other.rs", "fn other() {}\n"),
            ("node_modules/pkg/index.rs", "fn dependency() {}\n"),
            (
                "py312/lib/python3.12/site-packages/pkg/ext.rs",
                "fn dependency() {}\n",
            ),
        ];
        for (rel, body) in files {
            let path = tmp.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        tmp
    }

    /// Walk [`glob_fixture`] with `glob` on both gitignore settings and
    /// compare the files visited with `want`.
    fn assert_glob_walk(glob: &str, want: &[&str]) {
        let tmp = glob_fixture();
        for respect_gitignore in [false, true] {
            let walk = Walk {
                glob: Some(glob),
                ..Walk::new(
                    tmp.path(),
                    WalkConfig {
                        respect_gitignore,
                        ..WalkConfig::default()
                    },
                )
            };
            let got: Vec<String> = collect_walk_paths(walker(walk).expect("walker failed"))
                .iter()
                .map(|p| crate::test_paths::relative(p, tmp.path()))
                .collect();
            assert_eq!(
                got, want,
                "glob {glob:?} with respect_gitignore={respect_gitignore}"
            );
        }
    }

    #[test]
    fn walker_whitelist_glob_keeps_tilthignore_file_patterns() {
        assert_glob_walk("*.rs", &["lib/other.rs", "src/visible.rs"]);
    }

    #[test]
    fn walker_glob_naming_a_tilthignored_directory_keeps_it_hidden() {
        // `src/**` matches the `src/private` directory itself.
        assert_glob_walk("src/**", &["src/notes.md", "src/visible.rs"]);
    }

    #[test]
    fn walker_negated_glob_excludes_matches_and_keeps_tilthignore() {
        assert_glob_walk("!*.md", &[".tilthignore", "lib/other.rs", "src/visible.rs"]);
    }

    #[test]
    fn walker_glob_with_directory_part_restricts_to_that_directory() {
        assert_glob_walk("src/**/*.rs", &["src/visible.rs"]);
    }

    #[test]
    fn walker_glob_naming_a_skip_dir_finds_nothing() {
        assert_glob_walk("node_modules/**", &[]);
    }

    /// A walk with a `file` visits that file and nothing else, whatever its
    /// name holds: `[1]` and `*` in a name match themselves. Like a scope,
    /// the file is a root the caller named, so an ignore file that lists it
    /// does not hide it, and a glob that would exclude it does not apply.
    #[test]
    fn walker_with_a_file_visits_that_file_alone() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join(".git")).unwrap();
        std::fs::create_dir(tmp.path().join("sub")).unwrap();
        // Windows allows no `*` in a file name, so there the name holds
        // `[1]` alone; as a glob it would still match `a1.rs`.
        let name = if cfg!(windows) { "a[1].rs" } else { "a[1]*.rs" };
        let nested = format!("sub/{name}");
        for rel in [name, "a1.rs", "a1b.rs", nested.as_str()] {
            std::fs::write(tmp.path().join(rel), "fn a() {}\n").unwrap();
        }
        std::fs::write(tmp.path().join(".tilthignore"), "a[[]1]*.rs\n").unwrap();
        std::fs::write(tmp.path().join(".gitignore"), "*.rs\n").unwrap();
        let file = tmp.path().join(name);
        assert!(
            !walk_paths(tmp.path(), None).contains(&file),
            "the fixture's .tilthignore must hide the file from a directory walk"
        );
        for glob in [None, Some("*.py"), Some("!*.rs")] {
            for respect_gitignore in [false, true] {
                let walk = Walk {
                    file: Some(&file),
                    glob,
                    ..Walk::new(
                        tmp.path(),
                        WalkConfig {
                            respect_gitignore,
                            ..WalkConfig::default()
                        },
                    )
                };
                assert_eq!(walk.searched(), file);
                let got = collect_walk_paths(walker(walk).expect("walker failed"));
                assert_eq!(
                    got,
                    std::slice::from_ref(&file),
                    "glob {glob:?}, respect_gitignore={respect_gitignore}"
                );
            }
        }
    }

    /// Forty files in eight folders, for a walk whose threads share the work.
    fn many_files() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        for i in 0..40 {
            let dir = tmp.path().join(format!("d{}", i % 8));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(format!("f{i}.rs")), "").unwrap();
        }
        tmp
    }

    #[test]
    fn a_walk_gives_what_its_visitors_found_in_path_order() {
        let tmp = many_files();
        let walk = Walk::new(tmp.path(), WalkConfig::default());
        let found = walker(walk).unwrap().collect(|| {
            |path: &Path| {
                let name = path.file_name().unwrap().to_owned();
                ControlFlow::Continue((name != "f7.rs").then_some(name))
            }
        });
        for (file, name) in &found {
            assert_eq!(file.file_name(), name, "a result stays with its file");
        }
        let paths: Vec<&Path> = found.iter().map(|(file, _)| file.path()).collect();
        assert_eq!(paths.len(), 39, "a file with nothing found is left out");
        assert!(paths.is_sorted(), "{paths:?}");
    }

    #[test]
    fn a_visitor_that_breaks_ends_the_walk_and_its_last_find_counts() {
        let tmp = many_files();
        let config = WalkConfig {
            threads: Some(NonZeroUsize::MIN),
            ..WalkConfig::default()
        };
        for last in [Some(3), None] {
            let walk = walker(Walk::new(tmp.path(), config)).unwrap();
            let found = walk.collect(|| {
                let mut seen = 0;
                move |_: &Path| {
                    seen += 1;
                    if seen == 3 {
                        ControlFlow::Break(last)
                    } else {
                        ControlFlow::Continue(Some(seen))
                    }
                }
            });
            let mut seen: Vec<i32> = found.into_iter().map(|(_, seen)| seen).collect();
            seen.sort_unstable();
            let want: Vec<i32> = [1, 2].into_iter().chain(last).collect();
            assert_eq!(seen, want);
        }
    }

    /// Every kind of walk: in parallel or in sequence, with a glob or
    /// without, of a directory or of one file in parallel.
    #[test]
    fn a_walk_cancelled_before_it_starts_visits_no_file() {
        let tmp = glob_fixture();
        let cancel = Cancel::default();
        cancel.set();
        let dir = Walk::new(
            tmp.path(),
            WalkConfig {
                cancel: &cancel,
                ..WalkConfig::default()
            },
        );
        let globbed = Walk {
            glob: Some("*.rs"),
            ..dir
        };
        let file = tmp.path().join("src/visible.rs");
        for walk in [dir, globbed] {
            let files = walk_builder(walk)
                .unwrap()
                .build()
                .flatten()
                .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
                .count();
            assert_eq!(files, 0, "{walk:?} in sequence");
        }
        for walk in [
            dir,
            globbed,
            Walk {
                file: Some(&file),
                ..dir
            },
        ] {
            let files = collect_walk_paths(walker(walk).unwrap());
            assert_eq!(files, Vec::<PathBuf>::new(), "{walk:?} in parallel");
        }
    }

    #[test]
    fn walker_empty_string_equals_none() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let all = walk_paths(&scope, None);
        let empty = walk_paths(&scope, Some(""));
        assert_eq!(all.len(), empty.len(), "empty glob should behave like None");
    }

    #[test]
    fn walker_invalid_glob_returns_error() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let result = walker(Walk {
            glob: Some("[unclosed"),
            ..Walk::new(&scope, WalkConfig::default())
        });
        match result {
            Err(TilthError::InvalidQuery { query, reason }) => {
                assert_eq!(query, "[unclosed");
                assert!(
                    reason.contains("invalid glob"),
                    "reason should mention 'invalid glob': {reason}"
                );
            }
            Err(other) => panic!("expected InvalidQuery, got {other}"),
            Ok(_) => panic!("expected Err for invalid glob, got Ok"),
        }
    }

    #[test]
    fn walker_brace_expansion_matches_multiple_extensions() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR"));
        let filtered = walk_paths(scope, Some("*.{rs,toml}"));
        let exts = extensions(&filtered);
        assert!(
            exts.contains("rs"),
            "brace expansion should include .rs: {exts:?}"
        );
        assert!(
            exts.contains("toml"),
            "brace expansion should include .toml: {exts:?}"
        );
        for ext in &exts {
            assert!(
                ext == "rs" || ext == "toml",
                "unexpected extension leaked: {ext}"
            );
        }
    }

    #[test]
    fn walker_whitelist_fewer_than_unfiltered() {
        // Use project root (not src/) — project root has .toml, .md, .lock etc.
        // alongside .rs files, so *.rs is guaranteed to be a strict subset.
        let scope = Path::new(env!("CARGO_MANIFEST_DIR"));
        let all = walk_paths(scope, None);
        let rs_only = walk_paths(scope, Some("*.rs"));
        assert!(
            rs_only.len() < all.len(),
            "whitelist ({}) should find fewer files than unfiltered ({})",
            rs_only.len(),
            all.len()
        );
    }

    #[test]
    fn walker_follows_symlinked_file() {
        let tmp = tempfile::tempdir().unwrap();
        let real_dir = tmp.path().join("real");
        std::fs::create_dir(&real_dir).unwrap();
        std::fs::write(real_dir.join("hello.rs"), "fn main() {}").unwrap();

        let link_dir = tmp.path().join("linked");
        std::fs::create_dir(&link_dir).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(real_dir.join("hello.rs"), link_dir.join("hello.rs")).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(real_dir.join("hello.rs"), link_dir.join("hello.rs"))
            .unwrap();

        let paths = walk_paths(tmp.path(), None);
        let names: Vec<&str> = paths
            .iter()
            .filter_map(|p| p.file_name()?.to_str())
            .collect();
        // Should find hello.rs twice: once in real/, once via the symlink in linked/
        assert_eq!(
            names.iter().filter(|n| **n == "hello.rs").count(),
            2,
            "expected hello.rs from both real and symlinked dirs, got: {names:?}"
        );
    }

    #[test]
    fn walker_follows_symlinked_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let real_dir = tmp.path().join("real_pkg");
        std::fs::create_dir(&real_dir).unwrap();
        std::fs::write(real_dir.join("lib.rs"), "pub fn add() {}").unwrap();
        std::fs::write(real_dir.join("util.rs"), "pub fn helper() {}").unwrap();

        // Symlink the entire directory
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_dir, tmp.path().join("deps_link")).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(&real_dir, tmp.path().join("deps_link")).unwrap();

        let paths = walk_paths(tmp.path(), None);
        let link_files: Vec<_> = paths
            .iter()
            .filter(|p| p.starts_with(tmp.path().join("deps_link")))
            .collect();
        assert_eq!(
            link_files.len(),
            2,
            "expected 2 files via symlinked directory, got: {link_files:?}"
        );
    }

    #[test]
    fn walker_survives_symlink_cycle() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("real.rs"), "fn main() {}").unwrap();

        // Create a symlink cycle: loop -> .
        #[cfg(unix)]
        std::os::unix::fs::symlink(tmp.path(), tmp.path().join("loop")).unwrap();

        // Should complete without hanging — ignore crate detects the cycle via inode tracking
        let paths = walk_paths(tmp.path(), None);
        let names: Vec<&str> = paths
            .iter()
            .filter_map(|p| p.file_name()?.to_str())
            .collect();
        assert!(
            names.contains(&"real.rs"),
            "should find real.rs despite cycle: {names:?}"
        );
    }
}

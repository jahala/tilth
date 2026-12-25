//! What was made of each file's text, kept for the next question of the
//! same text: its parse, its outline and its text outlines. It reads no
//! file: the caller hands in the text, and an entry answers only for the
//! text it was made of.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use dashmap::DashMap;

use crate::fingerprint::{Fingerprint, Fingerprints};
use crate::outline::Outline;
use crate::parsed::Parsed;
use crate::source::MAX_FILE_SIZE;
use crate::types::Lang;

/// The most memory the cached entries may hold, by [`Made::bytes`]. A
/// scripted MCP session of 105 reads, searches, callers, grok and deps calls
/// leaves 33 MiB of entries over the ripgrep fixture and 10 MiB over the
/// fastapi one (the server's RSS with the cache less its RSS without), so a
/// session over a tree that size keeps every entry. The same session over
/// the cargo registry source (1.8 GB) would leave 278 MiB. Within this
/// budget the cache starts again about twice there, and the session takes no
/// longer, because its time goes to the walks.
const CACHE_BUDGET_BYTES: usize = 128 * 1024 * 1024;

/// The heap a parsed tree takes per node `Node::descendant_count` counts.
/// That count leaves out hidden nodes, which take memory too, so the bytes
/// per counted node vary with the grammar. Over the 374 files of at least
/// 4 KB in the ripgrep, fastapi, gin and express fixtures, measured from the
/// allocator's bytes in use, a tree took 115 bytes per node for the median
/// file and at most 133 for nine files in ten. A tree costs about 30 times
/// its source, so a 235 KB Rust file holds 7 MB.
const TREE_BYTES_PER_NODE: usize = 128;

/// What was made of one text of a file, each part when it was first asked
/// for.
struct Made {
    from: Fingerprint,
    parsed: Option<Arc<Parsed>>,
    outline: Option<Arc<Outline>>,
    /// Text outlines, by the most lines each lists.
    text_outlines: BTreeMap<usize, Arc<str>>,
    /// The bytes the cache counts for this entry.
    counted: usize,
}

impl Made {
    const fn from(from: Fingerprint) -> Self {
        Self {
            from,
            parsed: None,
            outline: None,
            text_outlines: BTreeMap::new(),
            counted: 0,
        }
    }

    /// The memory the entry under `path` holds: its slot in the table, its
    /// path, and what it owns. The table's spare slots are not counted.
    fn bytes(&self, path: &Path) -> usize {
        let tree = self.parsed.as_ref().map_or(0, |parsed| {
            parsed.text().len() + parsed.root().descendant_count() * TREE_BYTES_PER_NODE
        });
        // The text's length stands in for the outline's heap, which measured
        // 0.9 times its text over 241 fixture code files (0.49 to 1.61 times
        // from the 10th to the 90th percentile file).
        let outline = self
            .outline
            .as_ref()
            .map_or(0, |_| size_of::<Outline>() + self.from.len);
        let texts = self.text_outlines.values();
        let texts = texts.map(|text| size_of::<(usize, Arc<str>)>() + text.len());
        size_of::<(PathBuf, Self)>()
            + path.as_os_str().len()
            + tree
            + outline
            + texts.sum::<usize>()
    }
}

/// What tilth made of the files it showed: parses, outlines of code, and
/// text outlines of Markdown, data files and search's file overview.
///
/// An entry answers only for the text it was made from. The caller hands in
/// the text it holds, so an answer is always of that text, whatever the
/// file held before or holds by then; an entry made from another text is
/// replaced.
///
/// The MCP server keeps one cache for its whole life. Reads fill it with the
/// outline of every file they outline, and search with the tree of every
/// file whose matches it shows, so a long session over a large tree would
/// hold a tree for every file it ever showed. The entries stay within a
/// memory budget instead. When an entry takes them over it, the cache drops
/// them all, that one too, and starts again: a dropped file is outlined or
/// parsed again on its next use, as on its first.
pub struct OutlineCache {
    files: DashMap<PathBuf, Made>,
    /// The sum of the entries' `counted`. Both change under the lock of the
    /// shard that holds the entry, so the sum matches the entries whenever
    /// no call is part way through a change.
    bytes: AtomicUsize,
    budget: usize,
    fingerprints: Fingerprints,
}

impl Default for OutlineCache {
    fn default() -> Self {
        Self::new()
    }
}

impl OutlineCache {
    /// An empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::with_budget(CACHE_BUDGET_BYTES)
    }

    fn with_budget(budget: usize) -> Self {
        Self {
            files: DashMap::new(),
            bytes: AtomicUsize::new(0),
            budget,
            fingerprints: Fingerprints::default(),
        }
    }

    /// The outline of `text`, of the file at `path`, that lists at most
    /// `max_lines` lines: the cached one, or `render(max_lines)`, cached.
    /// The cap is part of the key and `render` takes it from there, so an
    /// outline is found only under the cap that shaped it. `render` MUST NOT
    /// call back into this cache, which would wait on itself.
    pub fn text_outline(
        &self,
        path: &Path,
        text: &str,
        max_lines: usize,
        render: impl FnOnce(usize) -> String,
    ) -> Arc<str> {
        self.with_made(path, text, |made| {
            let outline = made.text_outlines.entry(max_lines);
            Arc::clone(outline.or_insert_with(|| render(max_lines).into()))
        })
    }

    /// The parse of `text`, the code of the file at `path` in `lang`: the
    /// cached one, or a new one, cached unless the text is larger than
    /// `source::MAX_FILE_SIZE`. `None` when `lang` has no grammar or the
    /// parse fails.
    #[must_use]
    pub fn parsed(&self, path: &Path, text: &str, lang: Lang) -> Option<Arc<Parsed>> {
        let parse = || Parsed::new(text.to_owned(), lang).map(Arc::new);
        if text.len() as u64 > MAX_FILE_SIZE {
            return parse();
        }
        self.with_made(path, text, |made| {
            made.parsed = made.parsed.take().or_else(parse);
            made.parsed.clone()
        })
    }

    /// The outline of `text`, the code of the file at `path` in `lang`: the
    /// cached one, or a new one, cached. `None` as for [`Self::parsed`].
    #[must_use]
    pub fn outline(&self, path: &Path, text: &str, lang: Lang) -> Option<Arc<Outline>> {
        self.with_made(path, text, |made| {
            made.outline = made.outline.take().or_else(|| {
                let parsed = Parsed::new(text.to_owned(), lang)?;
                Some(Arc::new(Outline::of(&parsed, path)))
            });
            made.outline.clone()
        })
    }

    /// What `ask` takes from what was made of `text`, the file at `path`,
    /// or adds to it. Then the cache is kept within its budget.
    ///
    /// The entry stays locked while `ask` runs. Were it not, every caller
    /// that asks for the same cold file at once would miss, and each would
    /// pay for the parse.
    fn with_made<T>(&self, path: &Path, text: &str, ask: impl FnOnce(&mut Made) -> T) -> T {
        let from = self.fingerprints.of(text);
        let mut made = self
            .files
            .entry(path.to_path_buf())
            .or_insert_with(|| Made::from(from));
        if made.from != from {
            let counted = made.counted;
            *made = Made {
                counted,
                ..Made::from(from)
            };
        }
        let answer = ask(&mut made);
        let bytes = made.bytes(path);
        let counted = std::mem::replace(&mut made.counted, bytes);
        self.bytes.fetch_sub(counted, Ordering::Relaxed);
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
        drop(made);
        if self.bytes.load(Ordering::Relaxed) > self.budget {
            self.drop_all();
        }
        answer
    }

    /// Remove every entry, taking each one's bytes off the count. The table
    /// locks one shard at a time, so a caller must hold none of them.
    fn drop_all(&self) {
        self.files.retain(|_, made| {
            self.bytes.fetch_sub(made.counted, Ordering::Relaxed);
            false
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    impl OutlineCache {
        /// How many entries the cache holds, and the bytes they take.
        ///
        /// The bytes are summed from the entries themselves, and must match
        /// the count the cache keeps.
        fn held(&self) -> (usize, usize) {
            let files = self.files.iter();
            let bytes = files.map(|made| made.bytes(made.key())).sum();
            assert_eq!(
                self.bytes.load(Ordering::Relaxed),
                bytes,
                "the cache miscounts its bytes"
            );
            (self.files.len(), bytes)
        }
    }

    /// The line cap the tests cache outlines at, unless they say otherwise.
    const CAP: usize = 100;

    /// The text the tests outline, where no test looks at it.
    const TEXT: &str = "text";

    /// The path and outline of the `i`th file of a tree.
    fn nth_outline(i: usize) -> (PathBuf, String) {
        (
            PathBuf::from(format!("/tree/file_{i:03}.rs")),
            format!("fn f_{i:03}()"),
        )
    }

    /// A cache with room for about `files` outlines like those of [`nth_outline`].
    fn cache_with_room_for_outlines(files: usize) -> OutlineCache {
        let measure = OutlineCache::new();
        let (path, outline) = nth_outline(0);
        measure.text_outline(&path, TEXT, CAP, |_| outline);
        OutlineCache::with_budget(measure.held().1 * files)
    }

    #[test]
    fn outlines_stay_within_the_budget() {
        let cache = cache_with_room_for_outlines(10);
        for i in 0..100 {
            let (path, outline) = nth_outline(i);
            cache.text_outline(&path, TEXT, CAP, |_| outline);
            let (_, bytes) = cache.held();
            assert!(
                bytes <= cache.budget,
                "after {} outlines the cache holds {bytes} bytes, over its budget of {}",
                i + 1,
                cache.budget
            );
        }
        let (entries, _) = cache.held();
        assert!(entries <= 10, "the cache holds {entries} outlines");
    }

    #[test]
    fn dropped_outline_is_rendered_again() {
        let cache = cache_with_room_for_outlines(10);
        for i in 0..100 {
            let (path, outline) = nth_outline(i);
            cache.text_outline(&path, TEXT, CAP, |_| outline);
        }
        let (first, outline) = nth_outline(0);
        let mut rendered = false;
        let again = cache.text_outline(&first, TEXT, CAP, |_| {
            rendered = true;
            outline.clone()
        });
        assert!(rendered, "the first outline was not dropped");
        assert_eq!(&*again, outline);
    }

    /// Threads that fill and drop entries at once leave the count equal to
    /// the bytes the tables hold: each change to it is made under the lock of
    /// the shard it counts.
    #[test]
    fn count_stays_exact_under_concurrent_fills() {
        const THREADS: usize = 8;
        let cache = cache_with_room_for_outlines(10);
        std::thread::scope(|s| {
            for t in 0..THREADS {
                let cache = &cache;
                s.spawn(move || {
                    for i in 0..500 {
                        let (path, outline) = nth_outline((t * 500 + i) % 40);
                        let text = ["a", "b", "c"][i % 3];
                        let max_lines = [CAP, usize::MAX][i % 2];
                        cache.text_outline(&path, text, max_lines, |_| outline);
                    }
                });
            }
        });
        let (_, bytes) = cache.held();
        assert!(bytes <= cache.budget, "the cache holds {bytes} bytes");
    }

    /// `n` small Rust files in `dir`.
    fn rust_files(dir: &Path, n: usize) -> Vec<PathBuf> {
        (0..n)
            .map(|i| {
                let path = dir.join(format!("file_{i:02}.rs"));
                std::fs::write(
                    &path,
                    format!("fn f_{i:02}(x: u32) -> u32 {{ x + {i:02} }}\n"),
                )
                .unwrap();
                path
            })
            .collect()
    }

    #[test]
    fn parsed_trees_stay_within_the_budget() {
        let one = {
            let measure = OutlineCache::new();
            let (path, text) = nth_code(0);
            measure.parsed(&path, &text, Lang::Rust).unwrap();
            measure.held().1
        };
        let cache = OutlineCache::with_budget(one * 5);
        for i in 0..30 {
            let (path, text) = nth_code(i);
            assert!(cache.parsed(&path, &text, Lang::Rust).is_some());
            let (_, bytes) = cache.held();
            assert!(
                bytes <= cache.budget,
                "after {} trees the cache holds {bytes} bytes, over its budget of {}",
                i + 1,
                cache.budget
            );
        }
        let (trees, _) = cache.held();
        assert!(trees <= 5, "the cache holds {trees} trees");
    }

    #[test]
    fn a_text_outline_is_replaced_when_its_text_changes() {
        let cache = OutlineCache::new();
        let path = Path::new("fake/guide.md");

        cache.text_outline(path, "v0", CAP, |_| "outline v0".to_string());
        assert_eq!(cache.held().0, 1);

        // As long as the first text, so only its hash tells them apart.
        cache.text_outline(path, "v1", CAP, |_| "outline v1 is longer".to_string());
        assert_eq!(cache.held().0, 1, "the first outline was not replaced");

        let hit = cache.text_outline(path, "v1", CAP, |_| panic!("should hit cache"));
        assert_eq!(&*hit, "outline v1 is longer");
    }

    #[test]
    fn two_caps_of_one_file_are_two_outlines() {
        let cache = OutlineCache::new();
        let path = Path::new("fake/guide.md");
        let render = |max_lines: usize| format!("outline of at most {max_lines} lines");

        let capped = cache.text_outline(path, TEXT, CAP, render);
        let whole = cache.text_outline(path, TEXT, usize::MAX, render);

        assert_eq!(&*capped, render(CAP));
        assert_eq!(&*whole, render(usize::MAX));
        let hit = |max_lines| cache.text_outline(path, TEXT, max_lines, |_| panic!("cached"));
        assert!(Arc::ptr_eq(&hit(CAP), &capped));
        assert!(Arc::ptr_eq(&hit(usize::MAX), &whole));
    }

    /// A get-then-insert cache has a window between the miss and the insert in
    /// which every other caller also misses, so N threads asking for the same
    /// cold key all pay for the outline — the exact work the cache exists to
    /// avoid. The lookup and the fill must be one atomic operation.
    #[test]
    fn text_outline_renders_once_under_concurrent_callers() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        const THREADS: usize = 8;
        for i in 0..40 {
            let cache = OutlineCache::new();
            let path = std::path::Path::new("fake/concurrent.rs");
            let renders = AtomicUsize::new(0);
            let barrier = std::sync::Barrier::new(THREADS);

            std::thread::scope(|s| {
                for _ in 0..THREADS {
                    s.spawn(|| {
                        barrier.wait();
                        cache.text_outline(path, TEXT, CAP, |_| {
                            renders.fetch_add(1, Ordering::SeqCst);
                            "outline".to_string()
                        });
                    });
                }
            });

            assert_eq!(
                renders.load(Ordering::SeqCst),
                1,
                "iteration {i}: {THREADS} concurrent callers must render the outline once"
            );
        }
    }

    /// Long enough only to catch a hang.
    const HANG: Duration = Duration::from_secs(30);

    /// Run `test` on a thread of its own, and fail if it has not ended
    /// within [`HANG`]: a cache that waits on a lock it holds never ends.
    fn within_hang_limit(test: impl FnOnce() + Send + 'static) {
        let (ended, end) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            let _ended = ended;
            test();
        });
        assert_eq!(
            end.recv_timeout(HANG),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected),
            "the test hung"
        );
        if let Err(panic) = thread.join() {
            std::panic::resume_unwind(panic);
        }
    }

    /// The path and text of the `i`th Rust file of a tree, each as long as
    /// any other.
    fn nth_code(i: usize) -> (PathBuf, String) {
        (
            PathBuf::from(format!("/tree/file_{i:02}.rs")),
            format!("fn f_{i:02}(x: u32) -> u32 {{ x + {i:02} }}\n"),
        )
    }

    /// Outlines alone fill a small budget and are dropped; weighed as
    /// nothing, every one would stay. Storing an outline may drop every
    /// entry while its own entry is held, which must not wait on itself.
    #[test]
    fn code_outlines_stay_within_the_budget() {
        within_hang_limit(|| {
            let one = {
                let measure = OutlineCache::new();
                let (path, text) = nth_code(0);
                measure.outline(&path, &text, Lang::Rust).unwrap();
                measure.held().1
            };
            let cache = OutlineCache::with_budget(one * 5);
            for i in 0..30 {
                let (path, text) = nth_code(i);
                assert!(cache.outline(&path, &text, Lang::Rust).is_some());
                let (_, bytes) = cache.held();
                assert!(
                    bytes <= cache.budget,
                    "after {} outlines the cache holds {bytes} bytes, over its budget of {}",
                    i + 1,
                    cache.budget
                );
            }
            let (outlines, _) = cache.held();
            assert!(outlines <= 5, "the cache holds {outlines} outlines");
        });
    }

    #[test]
    fn an_outline_is_cached_until_its_text_changes() {
        let cache = OutlineCache::new();
        let (path, text) = nth_code(0);
        let first = cache.outline(&path, &text, Lang::Rust).unwrap();
        assert!(Arc::ptr_eq(
            &first,
            &cache.outline(&path, &text, Lang::Rust).unwrap()
        ));

        // As long as the first text, so only its hash tells them apart.
        let (_, edited) = nth_code(1);
        let second = cache.outline(&path, &edited, Lang::Rust).unwrap();
        assert_eq!(second.entries[0].name, "f_01");
        assert_eq!(cache.held().0, 1, "the first outline was not replaced");
    }

    /// A read holds the text it shows; the outline it gets is of that text,
    /// whatever the file holds by then.
    #[test]
    fn an_outline_is_of_the_text_given_not_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = &rust_files(dir.path(), 1)[0];
        let cache = OutlineCache::new();
        let outline = cache.outline(path, "fn given() {}\n", Lang::Rust).unwrap();
        let names: Vec<&str> = outline.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["given"]);
    }

    /// Concurrent callers asking for one cold text's outline all get the one
    /// outline the first of them made.
    #[test]
    fn outline_fills_once_under_concurrent_callers() {
        const THREADS: usize = 8;
        within_hang_limit(|| {
            let (path, text) = nth_code(0);
            for i in 0..40 {
                let cache = OutlineCache::new();
                let barrier = std::sync::Barrier::new(THREADS);
                let outlines: Vec<Arc<Outline>> = std::thread::scope(|s| {
                    let threads: Vec<_> = (0..THREADS)
                        .map(|_| {
                            s.spawn(|| {
                                barrier.wait();
                                cache.outline(&path, &text, Lang::Rust).unwrap()
                            })
                        })
                        .collect();
                    threads.into_iter().map(|t| t.join().unwrap()).collect()
                });
                assert!(
                    outlines.iter().all(|o| Arc::ptr_eq(o, &outlines[0])),
                    "iteration {i}: {THREADS} concurrent callers must share one outline"
                );
            }
        });
    }

    #[test]
    fn the_cache_parses_a_text_until_it_changes() {
        let cache = OutlineCache::new();
        let parsed = |text| {
            let path = Path::new("greet.rs");
            cache.parsed(path, text, Lang::Rust).unwrap()
        };

        let first = parsed("pub fn greet() {}\n");
        assert_eq!(first.text(), "pub fn greet() {}\n");
        assert_eq!(first.lang(), Lang::Rust);
        assert!(Arc::ptr_eq(&first, &parsed("pub fn greet() {}\n")));
        // As long as the first text, so only its hash tells them apart.
        assert_eq!(parsed("pub fn leave() {}\n").text(), "pub fn leave() {}\n");
    }

    #[test]
    fn a_tree_of_a_text_over_the_size_limit_is_not_kept() {
        let cache = OutlineCache::new();
        let text = "// padding\n".repeat(MAX_FILE_SIZE as usize / 11 + 1);
        assert!(
            cache
                .parsed(Path::new("big.rs"), &text, Lang::Rust)
                .is_some()
        );
        assert_eq!(cache.held(), (0, 0));
    }

    #[test]
    fn the_cache_outlines_a_text_until_it_changes() {
        let cache = OutlineCache::new();
        let outline = |text| {
            let path = Path::new("greet.ts");
            cache.outline(path, text, Lang::TypeScript).unwrap()
        };
        let first: Arc<Outline> = outline("function greet() {}\n");
        assert_eq!(first.entries[0].name, "greet");
        assert!(Arc::ptr_eq(&first, &outline("function greet() {}\n")));
        assert!(!Arc::ptr_eq(&first, &outline("function greet() {}\n\n")));
    }

    #[test]
    fn a_text_outline_is_cached_under_the_cap_it_was_rendered_at() {
        let cache = OutlineCache::new();
        let path = Path::new("guide.md");
        let render = |max_lines: usize| format!("at most {max_lines} lines");

        assert_eq!(
            &*cache.text_outline(path, TEXT, 100, render),
            "at most 100 lines"
        );
        assert_eq!(
            &*cache.text_outline(path, TEXT, 5, render),
            "at most 5 lines"
        );
        let hit = cache.text_outline(path, TEXT, 100, |_| unreachable!("cached"));
        assert_eq!(&*hit, "at most 100 lines");
    }
}

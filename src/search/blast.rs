use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rayon::prelude::*;

use crate::edit::Edit;
use crate::format::{noun, rel};
use crate::search::callers::CallCounts;
use crate::timeout::{SpawnFailure, TimeLimit};
use tilth_core::index::bloom::BloomFilterCache;
use tilth_core::lang::detect_file_type_with_content;
use tilth_core::lang::outline::get_outline_entries;
use tilth_core::search::callers::find_callers_batch;
use tilth_core::search::reach::{Reach, Target};
use tilth_core::search::walk::{Walk, WalkConfig};
use tilth_core::types::{is_test_file, FileType, OutlineEntry, OutlineKind};

pub(crate) struct TouchedSymbol {
    name: String,
    /// The line the definition starts on.
    line: u32,
}

/// Returns symbols whose definitions overlap the given edit ranges.
pub(crate) fn touched_symbols(edits: &[Edit], entries: &[OutlineEntry]) -> Vec<TouchedSymbol> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut result: Vec<TouchedSymbol> = Vec::new();

    for entry in entries {
        collect_touched(edits, entry, &mut seen, &mut result);
        for child in &entry.children {
            collect_touched(edits, child, &mut seen, &mut result);
        }
    }

    result
}

fn collect_touched(
    edits: &[Edit],
    entry: &OutlineEntry,
    seen: &mut HashSet<String>,
    result: &mut Vec<TouchedSymbol>,
) {
    if seen.contains(&entry.name) {
        return;
    }

    let triggered = edits.iter().any(|edit| match entry.kind {
        OutlineKind::Function => {
            // Signature region: start_line through start_line+3 covers attributes,
            // fn keyword, parameters, and return type on separate lines.
            // Tree-sitter includes #[attr] in the node, so start_line may be
            // an attribute line rather than the `fn` keyword.
            let sig_start = entry.start_line as usize;
            let sig_end = (entry.start_line as usize + 3).min(entry.end_line as usize);
            edit.start_line <= sig_end && sig_start <= edit.end_line
        }
        _ => false,
    });

    if triggered {
        let name = entry.name.clone();
        seen.insert(name.clone());
        result.push(TouchedSymbol {
            name,
            line: entry.start_line,
        });
    }
}

/// What the blast radius of an edit looks for: the definitions it touched,
/// and where their callers are searched.
pub(crate) struct BlastQuery {
    touched: Vec<TouchedSymbol>,
    /// Each touched definition, by name: which calls of its name can be of
    /// it (see `Reach`).
    targets: HashMap<String, Target>,
    /// The edited file, canonical. Its own calls are no part of its blast
    /// radius.
    file: PathBuf,
    /// Where callers are searched, canonical.
    scope: PathBuf,
}

/// The blast radius query for `edits` on `path`, with callers searched
/// under `scope`. `None` when the edits touched no definition, so there is
/// nothing to walk for. This reads and outlines the one file; the walk
/// over `scope` is [`BlastQuery::walk`].
pub(crate) fn blast_query(path: &Path, edits: &[Edit], scope: &Path) -> Option<BlastQuery> {
    let content = tilth_core::source::read_source(path).ok().flatten()?;

    let FileType::Code(lang) = detect_file_type_with_content(path, &content) else {
        return None;
    };

    let entries = get_outline_entries(&content, lang);
    let touched = touched_symbols(edits, &entries);
    if touched.is_empty() {
        return None;
    }
    let targets = touched
        .iter()
        .filter_map(|t| {
            Target::at(&content, lang, path, t.line, &t.name).map(|d| (t.name.clone(), d))
        })
        .collect();
    // The scope is canonical too, so the walk names the edited file as
    // `file` even through a symlinked scope (`/tmp` on macOS).
    Some(BlastQuery {
        touched,
        targets,
        file: path.canonicalize().ok()?,
        scope: scope.canonicalize().ok()?,
    })
}

impl BlastQuery {
    /// The touched definitions as a phrase, for notes that name them.
    fn names(&self) -> String {
        crate::search::names_phrase(self.touched.iter().map(|t| t.name.as_str()))
    }

    /// Walks the scope for callers of the touched definitions. Returns the
    /// formatted blast radius, or `None` when no other file calls them.
    pub(crate) fn walk(&self, bloom: &BloomFilterCache, walk: WalkConfig) -> Option<String> {
        let symbol_names: HashSet<String> = self.touched.iter().map(|t| t.name.clone()).collect();
        let canonical = &self.file;
        let scope = &self.scope;

        // Calls from the edited file itself are not part of its blast radius.
        // The walk counts every call site toward a symbol's limit, so each
        // limit is raised by the file's own calls of that symbol: the walk
        // then retires it after `BLAST_STOP_AFTER` sites in other files,
        // wherever in the walk the edited file comes.
        let mut limits: HashMap<String, usize> = symbol_names
            .iter()
            .map(|name| (name.clone(), BLAST_STOP_AFTER))
            .collect();
        let own = find_callers_batch(
            &symbol_names,
            Walk::new(canonical, walk),
            bloom,
            None,
            |sites| sites,
        )
        .ok()?;
        for (symbol, _) in own.per_file.into_iter().flatten() {
            if let Some(limit) = limits.get_mut(&symbol) {
                *limit += 1;
            }
        }
        let walked = find_callers_batch(
            &symbol_names,
            Walk::new(scope, walk),
            bloom,
            Some(&limits),
            |sites| {
                let mut file = FileCallers::default();
                for (symbol, m) in sites {
                    if m.path == *canonical {
                        continue;
                    }
                    let reach = self
                        .targets
                        .get(&symbol)
                        .map_or(Reach::ByName, |d| m.reach(d));
                    if reach == Reach::Other {
                        if !is_test_file(&m.path) {
                            file.by_symbol.entry(symbol).or_default().reach.count(reach);
                        }
                        continue;
                    }
                    if is_test_file(&m.path) {
                        file.test_path.get_or_insert_with(|| m.path.clone());
                        file.tests += 1;
                        continue;
                    }
                    let entry = file.by_symbol.entry(symbol).or_default();
                    entry.total += 1;
                    entry.reach.count(reach);
                    if entry.first.len() < PROD_CALLERS_LISTED {
                        entry.first.push((m.path, m.line, m.calling_function));
                    }
                }
                file
            },
        )
        .ok()?;
        let files = walked.per_file;
        // The edited file was left out on purpose, not for its size.
        let mut skipped_large = walked.skipped_large;
        skipped_large.retain(|p| p != canonical);

        let no_calls = |f: &FileCallers| f.by_symbol.values().all(|c| c.total == 0) && f.tests == 0;
        if files.iter().all(no_calls) && skipped_large.is_empty() {
            return None;
        }

        // A file skipped for size may hold callers the counts miss.
        let mut out = format_blast_radius(&self.touched, &files, &walked.retired, scope);
        if let Some(sentence) =
            crate::search::skipped_files_note(&skipped_large, &self.names(), scope)
        {
            out.push_str("> ");
            out.push_str(&sentence);
            out.push('\n');
        }
        Some(out)
    }

    /// The blast radius section of a write whose walk did not finish.
    fn not_checked(&self, why: &str) -> String {
        format!(
            "\n── blast radius ──\ncallers of {} not checked: {why}\n",
            self.names()
        )
    }
}

/// The blast radius of each query, in order, walked together within
/// `limit`. A query of `None` has none. A walk that runs out of time is
/// left behind, and every query says its callers were not checked: the
/// writes those queries come from have landed and must be reported now.
pub(crate) fn blast_within(
    queries: Vec<Option<BlastQuery>>,
    bloom: &Arc<BloomFilterCache>,
    walk: WalkConfig,
    limit: &TimeLimit,
) -> Vec<Option<String>> {
    if queries.iter().all(Option::is_none) {
        return vec![None; queries.len()];
    }
    let queries = Arc::new(queries);
    let walked = {
        let queries = Arc::clone(&queries);
        let bloom = Arc::clone(bloom);
        limit.run(move || {
            queries
                .par_iter()
                .map(|q| q.as_ref().and_then(|q| q.walk(&bloom, walk)))
                .collect::<Vec<_>>()
        })
    };
    let why = match walked {
        Ok(blasts) => return blasts,
        Err(SpawnFailure::Timeout) => format!(
            "the search ran past the {}s time limit (TILTH_TIMEOUT)",
            limit.limit().as_secs()
        ),
        Err(SpawnFailure::Panic) => "the search failed".to_string(),
    };
    queries
        .iter()
        .map(|q| q.as_ref().map(|q| q.not_checked(&why)))
        .collect()
}

/// Call sites of one touched symbol after which a blast walk stops looking
/// for it. Blast runs on every write that touches a definition, so it must
/// stay fast on a huge tree; past this many sites a symbol's counts are
/// labelled lower bounds.
pub(crate) const BLAST_STOP_AFTER: usize = 50;

/// `n` as a count, prefixed "at least" when the walk stopped early.
fn lower_bound(n: usize, partial: bool) -> String {
    if partial {
        format!("at least {n}")
    } else {
        n.to_string()
    }
}

/// Production callers listed per symbol before the rest are counted.
const PROD_CALLERS_LISTED: usize = 8;
/// Test files named in the test summary before the rest are counted.
const TEST_FILES_LISTED: usize = 5;

/// One file's calls to the touched symbols: production calls counted per
/// symbol with the first few kept, test calls counted.
#[derive(Default)]
struct FileCallers {
    by_symbol: HashMap<String, SymbolCallers>,
    /// Set when the file is a test file with at least one call.
    test_path: Option<PathBuf>,
    tests: usize,
}

#[derive(Default)]
struct SymbolCallers {
    total: usize,
    /// The calls counted by name only, and the ones left out.
    reach: CallCounts,
    /// (path, line, calling function) of the first calls, by line.
    first: Vec<(PathBuf, u32, String)>,
}

/// `files` come in path order, so a symbol's listed callers are its first
/// by (path, line). The walk stopped looking for each `retired` symbol at
/// `BLAST_STOP_AFTER` sites, so its counts are lower bounds; it counted
/// every call of the others.
fn format_blast_radius(
    touched: &[TouchedSymbol],
    files: &[FileCallers],
    retired: &HashSet<String>,
    scope: &Path,
) -> String {
    let mut out = String::from("\n── blast radius ──\n");

    // Emit per-symbol prod callers in touched order (preserves definition order).
    for ts in touched {
        let partial = retired.contains(&ts.name);
        let total: usize = files
            .iter()
            .filter_map(|f| f.by_symbol.get(&ts.name))
            .map(|c| c.total)
            .sum();
        if total == 0 {
            // The walk stopped looking for this symbol on test calls alone;
            // no line would read as "no callers".
            if partial {
                let _ = writeln!(
                    out,
                    "{}: callers not counted (the search stopped at {BLAST_STOP_AFTER} call sites)",
                    ts.name
                );
            }
            continue;
        }

        let _ = writeln!(
            out,
            "{}: {} {}",
            ts.name,
            lower_bound(total, partial),
            noun(total, "caller", "callers")
        );
        let mut reach = CallCounts::default();
        for c in files.iter().filter_map(|f| f.by_symbol.get(&ts.name)) {
            reach.add(c.reach);
        }
        for note in reach.notes(&ts.name) {
            let _ = writeln!(out, "{note}");
        }

        let listed = files
            .iter()
            .filter_map(|f| f.by_symbol.get(&ts.name))
            .flat_map(|c| c.first.iter())
            .take(PROD_CALLERS_LISTED);
        for (path, line, calling_function) in listed {
            let _ = writeln!(out, "  {}:{}  {}", rel(path, scope), line, calling_function);
        }

        if total > PROD_CALLERS_LISTED {
            let more = lower_bound(total - PROD_CALLERS_LISTED, partial);
            let _ = writeln!(out, "  ... and {more} more");
        }
    }

    // Test summary — test files by how many calls they make, across all
    // symbols. Any retired symbol may have test calls the walk did not reach.
    let partial = !retired.is_empty();
    let mut test_files: Vec<(String, usize)> = files
        .iter()
        .filter_map(|f| f.test_path.as_ref().map(|p| (rel(p, scope), f.tests)))
        .collect();

    if !test_files.is_empty() {
        test_files.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let mut summary: String = test_files
            .iter()
            .take(TEST_FILES_LISTED)
            .map(|(f, c)| format!("{f} ({c})"))
            .collect::<Vec<_>>()
            .join(", ");
        let unlisted = test_files.len().saturating_sub(TEST_FILES_LISTED);
        if unlisted > 0 {
            let _ = write!(
                summary,
                ", and {} more {}",
                lower_bound(unlisted, partial),
                noun(unlisted, "file", "files")
            );
        } else if partial {
            summary.push_str(", and possibly more files");
        }

        let _ = writeln!(out, "tests: {summary}");
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tilth_core::types::OutlineKind;

    /// The blast radius of `edits` on `path`, walked with no time limit.
    fn blast_radius(
        path: &Path,
        edits: &[Edit],
        scope: &Path,
        bloom: &BloomFilterCache,
        walk: WalkConfig,
    ) -> Option<String> {
        blast_query(path, edits, scope)?.walk(bloom, walk)
    }

    fn make_edit(start: usize, end: usize) -> Edit {
        Edit {
            start_line: start,
            start_hash: 0,
            end_line: end,
            end_hash: 0,
            content: String::new(),
        }
    }

    fn make_fn(name: &str, start: u32, end: u32) -> OutlineEntry {
        OutlineEntry {
            kind: OutlineKind::Function,
            name: name.to_string(),
            start_line: start,
            end_line: end,
            signature: None,
            children: Vec::new(),
            doc: None,
            bodiless: false,
            local_name: None,
        }
    }

    fn make_entry(kind: OutlineKind, name: &str, start: u32, end: u32) -> OutlineEntry {
        OutlineEntry {
            kind,
            name: name.to_string(),
            start_line: start,
            end_line: end,
            signature: None,
            children: Vec::new(),
            doc: None,
            bodiless: false,
            local_name: None,
        }
    }

    #[test]
    fn signature_edit_triggers() {
        let entries = vec![make_fn("foo", 10, 30)];
        let edits = vec![make_edit(10, 10)];
        let result = touched_symbols(&edits, &entries);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "foo");
    }

    #[test]
    fn signature_end_triggers() {
        // Edit at line 13 (start_line + 3) should still trigger.
        let entries = vec![make_fn("foo", 10, 30)];
        let edits = vec![make_edit(13, 13)];
        let result = touched_symbols(&edits, &entries);
        assert_eq!(result.len(), 1);
    }

    #[test]
    fn body_edit_does_not_trigger() {
        let entries = vec![make_fn("foo", 10, 30)];
        let edits = vec![make_edit(20, 25)];
        let result = touched_symbols(&edits, &entries);
        assert!(result.is_empty());
    }

    #[test]
    fn struct_does_not_trigger() {
        let entries = vec![make_entry(OutlineKind::Struct, "Bar", 5, 20)];
        let edits = vec![make_edit(5, 5)];
        let result = touched_symbols(&edits, &entries);
        assert!(result.is_empty());
    }

    #[test]
    fn child_method_triggers() {
        let mut class = make_entry(OutlineKind::Class, "MyClass", 1, 50);
        class.children.push(make_fn("method", 10, 25));
        let entries = vec![class];
        let edits = vec![make_edit(10, 12)];
        let result = touched_symbols(&edits, &entries);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "method");
    }

    #[test]
    fn dedup_same_symbol() {
        let entries = vec![make_fn("foo", 10, 30)];
        // Two edits both hitting the signature.
        let edits = vec![make_edit(10, 10), make_edit(11, 12)];
        let result = touched_symbols(&edits, &entries);
        assert_eq!(result.len(), 1);
    }

    #[test]
    fn short_function_clamps_sig_end() {
        // Function with only 2 lines: sig_end = min(10+3, 11) = 11.
        let entries = vec![make_fn("tiny", 10, 11)];
        let edits = vec![make_edit(11, 11)];
        let result = touched_symbols(&edits, &entries);
        assert_eq!(result.len(), 1);
    }

    #[test]
    fn no_edits_no_results() {
        let entries = vec![make_fn("foo", 10, 30)];
        let result = touched_symbols(&[], &entries);
        assert!(result.is_empty());
    }

    #[test]
    fn no_entries_no_results() {
        let edits = vec![make_edit(10, 10)];
        let result = touched_symbols(&edits, &[]);
        assert!(result.is_empty());
    }

    /// A tree with `target` defined in `lib.rs`, `files` production files
    /// that call it three times each, and one test file that calls it
    /// three times. Returns the blast radius of an edit to `target`'s
    /// signature.
    fn blast_of_tree(files: usize) -> String {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("lib.rs");
        std::fs::write(&lib, "pub fn target(x: u32) -> u32 {\n    x\n}\n").unwrap();
        let calls = "fn caller() {\n    target(1);\n    target(2);\n    target(3);\n}\n";
        for i in 0..files {
            std::fs::write(dir.path().join(format!("c{i:02}.rs")), calls).unwrap();
        }
        std::fs::create_dir(dir.path().join("__tests__")).unwrap();
        std::fs::write(dir.path().join("__tests__/t.rs"), calls).unwrap();

        let bloom = tilth_core::index::bloom::BloomFilterCache::new();
        let scope = dir.path().canonicalize().unwrap();
        blast_radius(
            &lib,
            &[make_edit(1, 1)],
            &scope,
            &bloom,
            WalkConfig::default(),
        )
        .expect("blast radius")
    }

    #[test]
    fn a_blast_under_the_bound_gives_exact_counts() {
        // 4 × 3 = 12 production calls and 3 test calls, under the bound.
        let out = blast_of_tree(4);
        assert!(out.contains("target: 12 callers\n"), "{out}");
        assert!(out.contains("tests: __tests__/t.rs (3)\n"), "{out}");
        assert!(!out.contains("at least"), "{out}");
        assert!(!out.contains("possibly"), "{out}");
    }

    #[test]
    fn a_blast_that_hits_the_bound_says_its_counts_are_lower_bounds() {
        // 40 × 3 = 120 production calls, well past the bound. A write stops
        // the walk there to stay fast, so the count must not read as exact.
        let out = blast_of_tree(40);
        let line = out
            .lines()
            .find(|l| l.starts_with("target: "))
            .unwrap_or_else(|| panic!("no target line in {out}"));
        let n: usize = line
            .strip_prefix("target: at least ")
            .and_then(|rest| rest.strip_suffix(" callers"))
            .unwrap_or_else(|| panic!("count not labelled a lower bound: {line}"))
            .parse()
            .unwrap();
        assert!((PROD_CALLERS_LISTED..=120).contains(&n), "{out}");
        assert!(out.contains("  ... and at least "), "{out}");
    }

    /// The blast radius of an edit to the signatures of `target`, called 120
    /// times across 40 files, and `quiet`, called by `quiet_calls` in one
    /// more file.
    fn blast_of_busy_and_quiet(quiet_calls: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("lib.rs");
        std::fs::write(
            &lib,
            "pub fn target(x: u32) -> u32 {\n    x\n}\n\npub fn quiet(x: u32) -> u32 {\n    x\n}\n",
        )
        .unwrap();
        let calls = "fn caller() {\n    target(1);\n    target(2);\n    target(3);\n}\n";
        for i in 0..40 {
            std::fs::write(dir.path().join(format!("c{i:02}.rs")), calls).unwrap();
        }
        std::fs::write(dir.path().join("zz.rs"), quiet_calls).unwrap();
        let bloom = tilth_core::index::bloom::BloomFilterCache::new();
        let scope = dir.path().canonicalize().unwrap();
        blast_radius(
            &lib,
            &[make_edit(1, 5)],
            &scope,
            &bloom,
            WalkConfig::default(),
        )
        .expect("blast radius")
    }

    /// Each touched symbol has its own allowance of call sites, so a busy
    /// one stops counting at its bound while the walk goes on for the
    /// others: a quiet symbol's callers are counted exactly (#485).
    #[test]
    fn a_busy_symbol_does_not_use_up_a_quiet_symbols_allowance() {
        let out =
            blast_of_busy_and_quiet("fn a() {\n    quiet(1);\n}\n\nfn b() {\n    quiet(2);\n}\n");
        assert!(out.contains("target: at least "), "{out}");
        assert!(
            out.contains("quiet: 2 callers\n  zz.rs:2  a\n  zz.rs:6  b\n"),
            "{out}"
        );
        assert!(!out.contains("not counted"), "{out}");
    }

    /// The walk finished for `quiet`, so finding none of its calls means it
    /// has none: it gets no line, as in a walk that was never stopped.
    #[test]
    fn a_symbol_with_no_calls_gets_no_line_beside_a_stopped_one() {
        let out = blast_of_busy_and_quiet("fn a() {}\n");
        assert!(out.contains("target: at least "), "{out}");
        assert!(!out.contains("quiet"), "{out}");
    }

    /// A file over the size cap is not searched. When it names the touched
    /// symbol, the blast radius says so: its count may miss those calls.
    #[test]
    fn a_blast_names_a_big_file_it_did_not_search() {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("lib.rs");
        std::fs::write(&lib, "pub fn target(x: u32) -> u32 {\n    x\n}\n").unwrap();
        std::fs::write(
            dir.path().join("c.rs"),
            "fn caller() {\n    target(1);\n}\n",
        )
        .unwrap();
        let limit = usize::try_from(tilth_core::source::MAX_FILE_SIZE).unwrap();
        let pad = "// padding line to push the file over the size limit\n".repeat(limit / 50 + 1);
        std::fs::write(
            dir.path().join("big.rs"),
            format!("{pad}fn b() {{ target(2); }}\n"),
        )
        .unwrap();
        let bloom = tilth_core::index::bloom::BloomFilterCache::new();
        let scope = dir.path().canonicalize().unwrap();
        let out = blast_radius(
            &lib,
            &[make_edit(1, 1)],
            &scope,
            &bloom,
            WalkConfig::default(),
        )
        .expect("blast radius");
        assert!(out.contains("target: 1 caller\n"), "{out}");
        assert!(
            out.contains("\n> 1 file over 500 KB contains `target` and was not searched: big.rs"),
            "{out}"
        );
    }

    /// An edit to a name spelled with a trailing `!` or a non-ASCII letter
    /// counts its callers, which the callers pre-filter once dropped (#375).
    #[test]
    fn a_blast_counts_the_callers_of_a_bang_or_non_ascii_name() {
        for (file, def, caller, call) in [
            (
                "order.rb",
                "class Order\n  def persist!\n    true\n  end\nend\n",
                "c.rb",
                "order.persist!\n",
            ),
            (
                "lib.py",
                "class Box:\n    def größe(self):\n        return 1\n",
                "c.py",
                "def main(box):\n    return box.größe()\n",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let lib = dir.path().join(file);
            std::fs::write(&lib, def).unwrap();
            std::fs::write(dir.path().join(caller), call).unwrap();
            let bloom = tilth_core::index::bloom::BloomFilterCache::new();
            let scope = dir.path().canonicalize().unwrap();
            let out = blast_radius(
                &lib,
                &[make_edit(2, 2)],
                &scope,
                &bloom,
                WalkConfig::default(),
            )
            .unwrap_or_else(|| panic!("{file}: no blast radius"));
            assert!(out.contains(": 1 caller\n"), "{file}: {out}");
        }
    }

    /// The walk's paths are compared with the edited file's canonical path.
    /// Under a scope reached through a symlink (`/var` on macOS), a walked
    /// path is not canonical, so the file's own recursive call could count
    /// as an outside caller.
    #[cfg(unix)]
    #[test]
    fn a_scope_through_a_symlink_keeps_own_calls_out() {
        let dir = tempfile::tempdir().unwrap();
        let scope = dir.path().join("link");
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &scope).unwrap();
        std::fs::write(
            real.join("lib.rs"),
            "pub fn target(n: u32) -> u32 {\n    if n == 0 { 0 } else { target(n - 1) }\n}\n",
        )
        .unwrap();
        std::fs::write(real.join("c.rs"), "fn caller() {\n    target(1);\n}\n").unwrap();
        let bloom = tilth_core::index::bloom::BloomFilterCache::new();
        let lib = scope.join("lib.rs");
        let out = blast_radius(
            &lib,
            &[make_edit(1, 1)],
            &scope,
            &bloom,
            WalkConfig::default(),
        )
        .expect("blast radius");
        assert!(out.contains("target: 1 caller\n"), "{out}");
        assert!(out.contains("  c.rs:2  caller"), "{out}");
    }

    /// The edited file's own calls are no part of its blast radius, so a
    /// big edited file is not one the walk left out: naming it said its
    /// own calls might be missing.
    #[test]
    fn a_big_edited_file_is_not_named_as_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let limit = usize::try_from(tilth_core::source::MAX_FILE_SIZE).unwrap();
        let pad = "// padding line to push the file over the size limit\n".repeat(limit / 50 + 1);
        let lib = dir.path().join("lib.rs");
        std::fs::write(
            &lib,
            format!("pub fn target(x: u32) -> u32 {{\n    x\n}}\n{pad}"),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("c.rs"),
            "fn caller() {\n    target(1);\n}\n",
        )
        .unwrap();
        let bloom = tilth_core::index::bloom::BloomFilterCache::new();
        let scope = dir.path().canonicalize().unwrap();
        let out = blast_radius(
            &lib,
            &[make_edit(1, 1)],
            &scope,
            &bloom,
            WalkConfig::default(),
        )
        .expect("blast radius");
        assert!(out.contains("target: 1 caller\n"), "{out}");
        assert!(!out.contains("not searched"), "{out}");
    }

    /// Calls inside the edited file are no part of its blast radius, so
    /// they must not use up the bound before the walk reaches other files.
    #[test]
    fn calls_in_the_edited_file_do_not_count_toward_the_bound() {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("lib.rs");
        let mut body = String::from("pub fn target(x: u32) -> u32 {\n    x\n}\n\nfn local() {\n");
        for i in 0..60 {
            let _ = writeln!(body, "    target({i});");
        }
        body.push_str("}\n");
        std::fs::write(&lib, body).unwrap();
        std::fs::write(
            dir.path().join("other.rs"),
            "fn caller() {\n    target(1);\n}\n",
        )
        .unwrap();
        let bloom = tilth_core::index::bloom::BloomFilterCache::new();
        let scope = dir.path().canonicalize().unwrap();
        let out = blast_radius(
            &lib,
            &[make_edit(1, 1)],
            &scope,
            &bloom,
            WalkConfig::default(),
        )
        .expect("blast radius");
        assert!(out.contains("target: 1 caller\n"), "{out}");
    }

    /// The blast radius of an edit to `Config`'s `default`, with `calls` in
    /// another file.
    fn blast_of_default(calls: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.rs");
        std::fs::write(
            &config,
            "pub struct Config;\n\nimpl Default for Config {\n    fn default() -> Self {\n        Config\n    }\n}\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("main.rs"), calls).unwrap();
        let bloom = tilth_core::index::bloom::BloomFilterCache::new();
        let scope = dir.path().canonicalize().unwrap();
        blast_radius(
            &config,
            &[make_edit(4, 4)],
            &scope,
            &bloom,
            WalkConfig::default(),
        )
        .expect("blast radius")
    }

    /// Callers are found by the touched definition's name. A path through
    /// another type reaches a trait `impl`'s function only by name (that type
    /// may be an alias, or a generic bounded by the trait), so the count
    /// says how many calls are by name only, and only when there are some.
    #[test]
    fn a_blast_counts_the_callers_that_are_by_name_only() {
        let note = "> By name only: 1 call does not show which `default` it calls.";
        let out = blast_of_default(
            "fn main() {\n    let c = Config::default();\n    let p = Pool::default();\n}\n",
        );
        assert!(
            out.contains(&format!("default: 2 callers\n{note}\n")),
            "{out}"
        );
        let out = blast_of_default("fn main() {\n    let c = Config::default();\n}\n");
        assert!(
            out.contains("default: 1 caller\n  main.rs:2  main\n"),
            "{out}"
        );
        assert!(!out.contains("By name only"), "{out}");
    }
}

//! The blast radius of an edit: the calls, in other files, of the definitions
//! whose signature it changed or that it removed, and the text that tells them.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rayon::prelude::*;
use tilth_core::program::callers::{Lead, Sought, find_callers};
use tilth_core::program::scope::Holder;
use tilth_core::program::{canonical, scope};
use tilth_core::{
    BloomFilterCache, Caller, CallerMatch, FileType, Lang, OutlineKind, Parsed, Walk, WalkConfig,
    detect_file_type_with_content,
};

use crate::diff::change::{ChangeType, Edit};
use crate::diff::matching::match_symbols;
use crate::diff::symbols::build_diff_symbols;
use crate::diff::warnings::BLAST_STOP_AFTER;
use crate::format::{
    calls_by_name_note, elsewhere_note, lower_bound, names_phrase, noun, rel, unread_calls_notes,
};
use crate::scope::ScopeError;
use crate::timeout::{SpawnFailure, TimeLimit};
use crate::types::Skipped;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TouchedSymbol {
    name: String,
    /// The line the definition starts on, before the edit.
    line: u32,
}

/// The functions an edit may break the callers of, by their names before
/// it: each one that existed before the edit and whose signature it
/// changed, or that it removed or renamed. A function new in the edit has
/// no caller yet, and one whose body alone changed breaks none. Functions
/// are paired across the edit as `tilth_diff` pairs them (see
/// `match_symbols`), so lines the edit added or removed above a function
/// do not touch it.
pub(crate) fn touched_symbols(before: &str, after: &str, lang: Lang) -> Vec<TouchedSymbol> {
    let changes = match_symbols(
        &build_diff_symbols(before, lang),
        &build_diff_symbols(after, lang),
    );
    let mut touched: Vec<TouchedSymbol> = Vec::new();
    for change in changes {
        if change.kind != OutlineKind::Function {
            continue;
        }
        let name = match change.change {
            ChangeType::Edited(Edit::Signature) | ChangeType::Deleted => change.name,
            ChangeType::Renamed { old_name, .. } => old_name,
            _ => continue,
        };
        let Some(before) = change.spans.before() else {
            continue;
        };
        if !touched.iter().any(|t| t.name == name) {
            let line = before.first();
            touched.push(TouchedSymbol { name, line });
        }
    }
    touched
}

/// What the blast radius of an edit looks for: the definitions it touched,
/// and where their callers are searched.
pub(crate) struct BlastQuery {
    touched: Vec<TouchedSymbol>,
    /// The holder of each touched definition, by name (see
    /// `scope::Holder`): which callers may call another definition of it.
    holders: HashMap<String, Holder>,
    /// The edited file as it was, which defines them.
    before: Parsed,
    /// The edited file, canonical. Its own calls are no part of its blast
    /// radius.
    file: PathBuf,
    /// Where callers are searched, canonical, or why they are not.
    scope: Result<PathBuf, ScopeError>,
}

/// The blast radius query for the edit that turned `before` into `after`,
/// the text of `path` now, with callers searched under `scope`, an error where
/// there is no folder to search. `None` when the edit touched no definition
/// (see [`touched_symbols`]), so there is nothing to walk for. The walk over
/// `scope` is [`BlastQuery::walk`].
pub(crate) fn blast_query(
    path: &Path,
    before: &str,
    after: &str,
    scope: Result<&Path, &ScopeError>,
) -> Option<BlastQuery> {
    let FileType::Code(lang) = detect_file_type_with_content(path, after) else {
        return None;
    };
    let touched = touched_symbols(before, after, lang);
    if touched.is_empty() {
        return None;
    }
    // Each is judged as it was before the edit: a removed or renamed one
    // is there alone.
    let before = Parsed::new(before.to_owned(), lang)?;
    let holders = touched
        .iter()
        .filter_map(|t| {
            let holder = scope::definition_holder_at(&before, path, t.line, &t.name)?;
            Some((t.name.clone(), holder))
        })
        .collect();
    // The scope is canonical too, so the walk names the edited file as
    // `file` even through a symlinked scope (`/tmp` on macOS).
    Some(BlastQuery {
        touched,
        holders,
        before,
        file: canonical::path(path).ok()?,
        scope: match scope {
            Ok(scope) => Ok(canonical::path(scope).ok()?),
            Err(error) => Err(error.clone()),
        },
    })
}

impl BlastQuery {
    /// The names of the touched definitions, in the order they are defined.
    fn names(&self) -> Vec<String> {
        self.touched.iter().map(|t| t.name.clone()).collect()
    }

    /// Walks the scope for callers of the touched definitions. `None` when
    /// no other file calls them.
    fn walk(&self, bloom: &BloomFilterCache, walk: WalkConfig) -> Option<Blast> {
        let scope = match &self.scope {
            Ok(scope) => scope,
            Err(error) => {
                return Some(Blast::NotChecked {
                    touched: self.names(),
                    why: error.to_string(),
                });
            }
        };
        let names: HashSet<String> = self.names().into_iter().collect();
        let here = |name: &String| (name.clone(), HashSet::from([self.file.clone()]));
        let sought = Sought {
            names: &names,
            known: &HashSet::new(),
            owners_of: &HashSet::new(),
            limits: None,
            defined_in: &names.iter().map(here).collect(),
            before: Some((&self.file, &self.before)),
        };
        let limits = self.limits(sought, bloom, walk)?;
        let sought = Sought {
            limits: Some(&limits),
            ..sought
        };
        let by_lead = |sites, _| self.by_lead(sites, scope);
        let (walked, leads) = find_callers(sought, Walk::new(scope, walk), bloom, by_lead).ok()?;
        let mut elsewhere: HashMap<String, usize> = HashMap::new();
        let files = walked.per_file.into_iter().map(|by_lead| {
            let mut file = FileCallers::default();
            for (symbol, by_lead) in by_lead {
                for (lead, calls) in by_lead {
                    if leads.lead_away(&symbol, &lead) {
                        *elsewhere.entry(symbol.clone()).or_default() += calls.count();
                    } else if !leads.is_unknown(&symbol, &lead) {
                        file.merge(calls);
                    }
                }
            }
            file
        });
        let files: Vec<FileCallers> = files.collect();
        // The edited file was left out on purpose, not for its size.
        let mut skipped = Skipped::by_calls(walked.skipped_large, walked.unread_sides);
        skipped.too_large.retain(|path| *path != self.file);
        skipped.unread_sides.retain(|side| side.path != self.file);

        if files.iter().all(|f| f.count() == 0) && elsewhere.is_empty() && skipped.is_empty() {
            return None;
        }

        Some(Blast::Callers(Callers {
            touched: self.names(),
            files,
            elsewhere,
            retired: walked.retired,
            skipped,
            scope: scope.clone(),
        }))
    }

    /// How many call sites of each of the names `sought` the walk counts
    /// before it stops looking for one: `BLAST_STOP_AFTER` in other files. It
    /// counts those of the edited file too, wherever in the walk that file
    /// comes, so each limit is raised by them. `None` when the file cannot be
    /// walked.
    fn limits(
        &self,
        sought: Sought<'_>,
        bloom: &BloomFilterCache,
        walk: WalkConfig,
    ) -> Option<HashMap<String, usize>> {
        let every = |sites: Vec<(String, Lead, CallerMatch)>, _| sites;
        let (own, _) = find_callers(sought, Walk::new(&self.file, walk), bloom, every).ok()?;
        let names = sought.names.iter();
        let mut limits: HashMap<_, _> =
            names.map(|name| (name.clone(), BLAST_STOP_AFTER)).collect();
        for (symbol, lead, _) in own.per_file.into_iter().flatten() {
            // The walk counts no other.
            if lead == Lead::Open
                && let Some(limit) = limits.get_mut(&symbol)
            {
                *limit += 1;
            }
        }
        Some(limits)
    }

    /// The call `sites` of one file under `scope`, by the name each calls and
    /// where the file's imports lead it: none of the edited file's.
    fn by_lead(
        &self,
        sites: Vec<(String, Lead, CallerMatch)>,
        scope: &Path,
    ) -> BTreeMap<String, HashMap<Lead, FileCallers>> {
        let mut by_lead: BTreeMap<String, HashMap<Lead, FileCallers>> = BTreeMap::new();
        for (symbol, lead, site) in sites {
            if site.path == self.file {
                continue;
            }
            let holder = self.holders.get(&symbol);
            let by_name = holder.is_some_and(|h| h.matched_by_name(site.named_owner()));
            let of_symbol = by_lead.entry(symbol.clone()).or_default();
            of_symbol
                .entry(lead)
                .or_default()
                .add(symbol, site, by_name, scope);
        }
        by_lead
    }
}

/// The callers an edit may have broken.
#[derive(Debug)]
pub(crate) enum Blast {
    Callers(Callers),
    /// The search did not finish, and why.
    NotChecked {
        touched: Vec<String>,
        why: String,
    },
}

/// The calls of the definitions an edit touched, outside the edited file.
#[derive(Debug)]
pub(crate) struct Callers {
    /// The definitions, in the order they are defined.
    touched: Vec<String>,
    /// In path order, so the calls listed of a definition are its first by
    /// path and line.
    files: Vec<FileCallers>,
    /// How many more calls of each name the imports of their files lead to
    /// another definition of it.
    elsewhere: HashMap<String, usize>,
    /// The definitions the walk stopped looking for at `BLAST_STOP_AFTER`
    /// sites: their counts are lower bounds. It counted every call of the
    /// others.
    retired: HashSet<String>,
    /// What may hold callers the counts miss.
    skipped: Skipped,
    /// The directory paths are shown relative to.
    scope: PathBuf,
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
) -> Vec<Option<Blast>> {
    if queries.iter().all(Option::is_none) {
        return queries.iter().map(|_| None).collect();
    }
    let queries = Arc::new(queries);
    let walked = {
        let queries = Arc::clone(&queries);
        let bloom = Arc::clone(bloom);
        let WalkConfig {
            threads,
            respect_gitignore,
            ..
        } = walk;
        limit.run(move |cancel| {
            let walk = WalkConfig {
                threads,
                respect_gitignore,
                cancel,
            };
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
        .map(|query| {
            query.as_ref().map(|query| Blast::NotChecked {
                touched: query.names(),
                why: why.clone(),
            })
        })
        .collect()
}

/// Production callers listed per symbol before the rest are counted.
const PROD_CALLERS_LISTED: usize = 8;
/// Test files named in the test summary before the rest are counted.
const TEST_FILES_LISTED: usize = 5;

/// One file's calls to the touched symbols: production calls counted per
/// symbol with the first few kept, test calls counted.
#[derive(Debug, Default)]
struct FileCallers {
    by_symbol: HashMap<String, SymbolCallers>,
    /// Set when the file is a test file with at least one call.
    test_path: Option<PathBuf>,
    tests: usize,
}

impl FileCallers {
    fn count(&self) -> usize {
        self.tests
            + self
                .by_symbol
                .values()
                .map(|calls| calls.total)
                .sum::<usize>()
    }

    /// Counts one more call of `symbol` in the file, which `by_name` says ties
    /// to the definition by its name alone.
    fn add(&mut self, symbol: String, site: CallerMatch, by_name: bool, scope: &Path) {
        if site.is_of_a_test(scope) {
            self.tests += 1;
            self.test_path.get_or_insert(site.path);
            return;
        }
        let calls = self.by_symbol.entry(symbol).or_default();
        calls.total += 1;
        calls.matched_by_name |= by_name;
        if calls.first.len() < PROD_CALLERS_LISTED {
            calls.first.push((site.path, site.line, site.caller));
        }
    }

    /// Takes in other calls of the same file.
    fn merge(&mut self, other: Self) {
        self.tests += other.tests;
        self.test_path = self.test_path.take().or(other.test_path);
        for (symbol, calls) in other.by_symbol {
            let known = self.by_symbol.entry(symbol).or_default();
            known.total += calls.total;
            known.matched_by_name |= calls.matched_by_name;
            known.first.extend(calls.first);
            known.first.sort_by_key(|(_, line, _)| *line);
            known.first.truncate(PROD_CALLERS_LISTED);
        }
    }
}

#[derive(Debug, Default)]
struct SymbolCallers {
    total: usize,
    /// Some call's syntax does not name the definition's holder.
    matched_by_name: bool,
    /// (path, line, caller) of the first calls, by line.
    first: Vec<(PathBuf, u32, Caller)>,
}

impl fmt::Display for Blast {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("── blast radius ──\n")?;
        match self {
            Self::Callers(callers) => f.write_str(&format_callers(callers)),
            Self::NotChecked { touched, why } => {
                let names = names_phrase(touched.iter().map(String::as_str));
                writeln!(f, "callers of {names} not checked: {why}")
            }
        }
    }
}

/// The lines under the heading: each definition's calls, then the test
/// files' and what was not read.
fn format_callers(callers: &Callers) -> String {
    let Callers {
        touched,
        files,
        elsewhere,
        retired,
        skipped,
        scope,
    } = callers;
    let mut out = String::new();

    // Emit per-symbol prod callers in touched order (preserves definition order).
    for name in touched {
        let partial = retired.contains(name);
        let total: usize = files
            .iter()
            .filter_map(|f| f.by_symbol.get(name))
            .map(|c| c.total)
            .sum();
        let elsewhere = elsewhere_note(elsewhere.get(name).copied().unwrap_or(0), [name.as_str()]);
        if total == 0 && elsewhere.is_none() {
            // The walk stopped looking for this symbol on test calls alone;
            // no line would read as "no callers".
            if partial {
                let _ = writeln!(
                    out,
                    "{name}: callers not counted (the search stopped at {BLAST_STOP_AFTER} call sites)",
                );
            }
            continue;
        }

        let _ = writeln!(
            out,
            "{name}: {} {}",
            lower_bound(total, partial),
            noun(total, "caller", "callers")
        );
        if files
            .iter()
            .filter_map(|f| f.by_symbol.get(name))
            .any(|c| c.matched_by_name)
        {
            let _ = writeln!(out, "{}", calls_by_name_note(name));
        }
        if let Some(note) = elsewhere {
            let _ = writeln!(out, "> {note}");
        }

        let listed = files
            .iter()
            .filter_map(|f| f.by_symbol.get(name))
            .flat_map(|c| c.first.iter())
            .take(PROD_CALLERS_LISTED);
        for (path, line, caller) in listed {
            let _ = writeln!(out, "  {}:{}  {}", rel(path, scope), line, caller);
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

    for sentence in unread_calls_notes(skipped, touched.iter().map(String::as_str), scope) {
        let _ = writeln!(out, "> {sentence}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tilth_core::program::fixtures::UNREAD_THEIRS_FIXTURE;

    /// The blast radius of the edit that left `path` as it is on disk, from
    /// a text where each `now` read `was`, walked with no time limit.
    fn blast_radius(
        path: &Path,
        was: &str,
        now: &str,
        scope: &Path,
        bloom: &BloomFilterCache,
        walk: WalkConfig,
    ) -> Option<String> {
        let after = tilth_core::program::source::read_source(path)
            .unwrap()
            .unwrap();
        let before = after.replace(now, was);
        assert_ne!(
            before,
            after,
            "`{now}` is not in {}",
            tilth_core::program::shown::path(path)
        );
        blast_query(path, &before, &after, Ok(scope))?
            .walk(bloom, walk)
            .map(|blast| blast.to_string())
    }

    /// The functions an edit touches are the ones whose callers it may
    /// break, named as they were before it: a changed signature, a removed
    /// function, a renamed one. A function new in the edit, a changed body,
    /// lines added above a function, and a changed type touch none.
    #[test]
    fn an_edit_touches_the_functions_whose_callers_it_may_break() {
        let before = "struct S { a: u8 }\n\nfn keep(x: u8) -> u8 {\n    x\n}\n\n\
                      fn gone() {}\n\nimpl S {\n    fn get(&self) -> u8 {\n        self.a\n    }\n}\n";
        let touched = |after: &str| -> Vec<(String, u32)> {
            touched_symbols(before, after, Lang::Rust)
                .into_iter()
                .map(|t| (t.name, t.line))
                .collect()
        };
        let edit = |from: &str, to: &str| {
            assert!(before.contains(from), "{from}");
            touched(&before.replacen(from, to, 1))
        };
        let names = |rows: &[(&str, u32)]| -> Vec<(String, u32)> {
            rows.iter().map(|&(n, l)| (n.to_string(), l)).collect()
        };
        assert_eq!(
            edit("fn keep(x: u8)", "fn keep(x: u16)"),
            names(&[("keep", 3)])
        );
        assert_eq!(edit("    x\n", "    x + 1\n"), names(&[]));
        assert_eq!(edit("fn gone() {}\n", ""), names(&[("gone", 7)]));
        assert_eq!(edit("fn gone() {}", "fn went() {}"), names(&[("gone", 7)]));
        assert_eq!(
            edit("fn get(&self)", "fn get(&mut self)"),
            names(&[("get", 10)])
        );
        assert_eq!(
            edit("struct S { a: u8 }", "struct S { a: u16 }"),
            names(&[])
        );
        assert_eq!(
            edit("fn gone() {}", "fn gone() {}\n\nfn fresh() {}"),
            names(&[])
        );
        // The methods of a type are called through it, so its rename may
        // break their callers, whatever else changed in them.
        assert_eq!(
            edit(
                "impl S {\n    fn get(&self) -> u8 {\n        self.a\n",
                "impl T {\n    fn get(&self) -> u8 {\n        self.b\n"
            ),
            names(&[("get", 10)])
        );
        // A signature spread over lines, changed on its last; two changes
        // to one signature list it once; no change, and a file without a
        // function, list nothing.
        assert_eq!(
            edit("fn keep(x: u8) -> u8 {", "fn keep(\n    x: u8,\n) -> u16 {"),
            names(&[("keep", 3)])
        );
        assert_eq!(
            edit("fn keep(x: u8) -> u8 {", "fn keep(x: u16) -> u16 {"),
            names(&[("keep", 3)])
        );
        assert_eq!(touched(before), names(&[]));
        assert_eq!(
            touched_symbols("struct S;\n", "struct S {}\n", Lang::Rust),
            []
        );
        assert_eq!(edit("struct S", "// a line\nstruct S"), names(&[]));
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

        let bloom = tilth_core::BloomFilterCache::new();
        let scope = canonical::path(dir.path()).unwrap();
        blast_radius(
            &lib,
            "target(x: u64)",
            "target(x: u32)",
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

    /// A write stops the walk past the bound to stay fast, so the count must
    /// not read as exact. It is that of the first files by their paths, the
    /// test file and 63 more.
    #[test]
    fn a_blast_that_hits_the_bound_says_its_counts_are_lower_bounds() {
        let out = blast_of_tree(99);
        assert!(out.contains("target: at least 189 callers\n"), "{out}");
        assert!(out.contains("\n  ... and at least 181 more\n"), "{out}");
        assert!(
            out.contains("tests: __tests__/t.rs (3), and possibly"),
            "{out}"
        );
    }

    /// The blast radius of an edit to the signatures of `target`, called three
    /// times in each of 99 files, and `quiet`, called by `quiet_calls` in one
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
        for i in 0..99 {
            std::fs::write(dir.path().join(format!("c{i:02}.rs")), calls).unwrap();
        }
        std::fs::write(dir.path().join("zz.rs"), quiet_calls).unwrap();
        let bloom = tilth_core::BloomFilterCache::new();
        let scope = canonical::path(dir.path()).unwrap();
        blast_radius(
            &lib,
            "(x: u64)",
            "(x: u32)",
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
        let limit = usize::try_from(tilth_core::program::source::MAX_FILE_SIZE).unwrap();
        let pad = "// padding line to push the file over the size limit\n".repeat(limit / 50 + 1);
        std::fs::write(
            dir.path().join("big.rs"),
            format!("{pad}fn b() {{ target(2); }}\n"),
        )
        .unwrap();
        let bloom = tilth_core::BloomFilterCache::new();
        let scope = canonical::path(dir.path()).unwrap();
        let out = blast_radius(
            &lib,
            "target(x: u64)",
            "target(x: u32)",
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
        for (file, def, (was, now), caller, call) in [
            (
                "order.rb",
                "class Order\n  def persist!\n    true\n  end\nend\n",
                ("def persist!(force)", "def persist!"),
                "c.rb",
                "order.persist!\n",
            ),
            (
                "lib.py",
                "class Box:\n    def größe(self):\n        return 1\n",
                ("def größe(self, unit):", "def größe(self):"),
                "c.py",
                "def main(box):\n    return box.größe()\n",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let lib = dir.path().join(file);
            std::fs::write(&lib, def).unwrap();
            std::fs::write(dir.path().join(caller), call).unwrap();
            let bloom = tilth_core::BloomFilterCache::new();
            let scope = canonical::path(dir.path()).unwrap();
            let out = blast_radius(&lib, was, now, &scope, &bloom, WalkConfig::default())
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
        let bloom = tilth_core::BloomFilterCache::new();
        let lib = scope.join("lib.rs");
        let out = blast_radius(
            &lib,
            "target(n: u64)",
            "target(n: u32)",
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
        let limit = usize::try_from(tilth_core::program::source::MAX_FILE_SIZE).unwrap();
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
        let bloom = tilth_core::BloomFilterCache::new();
        let scope = canonical::path(dir.path()).unwrap();
        let out = blast_radius(
            &lib,
            "target(x: u64)",
            "target(x: u32)",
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
        let bloom = tilth_core::BloomFilterCache::new();
        let scope = canonical::path(dir.path()).unwrap();
        let out = blast_radius(
            &lib,
            "target(x: u64)",
            "target(x: u32)",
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
        let bloom = tilth_core::BloomFilterCache::new();
        let scope = canonical::path(dir.path()).unwrap();
        blast_radius(
            &config,
            "fn default() -> Config {",
            "fn default() -> Self {",
            &scope,
            &bloom,
            WalkConfig::default(),
        )
        .expect("blast radius")
    }

    /// Callers are found by the touched definition's name. When a call's
    /// syntax does not name its owner, the count says it was matched by
    /// name, and only then.
    #[test]
    fn a_blast_says_when_its_callers_were_matched_by_name() {
        let note = calls_by_name_note("default");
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
        assert!(!out.contains("By name:"), "{out}");
    }

    /// `context.go` imports the package whose `Default` it calls, so an edit
    /// to this package's `Default` does not reach it. The answer says so
    /// even where that leaves no caller at all.
    #[test]
    fn a_blast_leaves_out_and_counts_the_calls_an_import_leads_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let write = |file: &str, text: &str| {
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("go.mod", "module example.com/gin\n");
        write(
            "binding/binding.go",
            "package binding\n\nfunc Default(m string) int { return 1 }\n",
        );
        write(
            "context.go",
            "package gin\n\nimport \"example.com/gin/binding\"\n\n\
             func (c *Context) Bind() { binding.Default(c.m) }\n",
        );
        let gin = dir.path().join("gin.go");
        std::fs::write(
            &gin,
            "package gin\n\nfunc Default() *Engine { return &Engine{} }\n",
        )
        .unwrap();
        let blast = || {
            blast_radius(
                &gin,
                "func Default(n int) *Engine",
                "func Default() *Engine",
                &canonical::path(dir.path()).unwrap(),
                &tilth_core::BloomFilterCache::new(),
                WalkConfig::default(),
            )
            .expect("blast radius")
        };
        let note = elsewhere_note(1, ["Default"]).unwrap();
        let out = blast();
        assert!(
            out.contains(&format!("Default: 0 callers\n> {note}\n")),
            "{out}"
        );
        assert!(!out.contains("context.go"), "{out}");

        write(
            "app/main.go",
            "package main\n\nimport \"example.com/gin\"\n\nfunc main() { gin.Default() }\n",
        );
        let out = blast();
        let caller = format!("Default: 1 caller\n> {note}\n  app/main.go:5  main\n");
        assert!(out.contains(&caller), "{out}");
    }

    /// What the blast radius of an edit to the first line of the first of
    /// `files`, from `was` to `now`, says.
    fn blast_of_files(files: &[(&str, &str)], was: &str, now: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        for (file, text) in files {
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let scope = canonical::path(dir.path()).unwrap();
        let bloom = tilth_core::BloomFilterCache::new();
        let edited = dir.path().join(files[0].0);
        blast_radius(&edited, was, now, &scope, &bloom, WalkConfig::default()).expect("a blast")
    }

    /// A walk that stops early cannot say where an import leads a call, so
    /// it counts none of the calls of `errors.New`.
    #[test]
    fn a_lower_bound_counts_only_calls_that_are_no_other_packages() {
        let own: Vec<_> = (0..99).map(|i| format!("a{i:02}.go")).collect();
        let foreign: Vec<_> = (0..40).map(|i| format!("a{i:02}_err.go")).collect();
        let mut files = vec![
            ("new.go", "package gin\n\nfunc New(n int) {}\n"),
            ("go.mod", "module example.com/gin\n"),
        ];
        files.extend(
            own.iter()
                .map(|f| (f.as_str(), "package gin\n\nfunc f() { New() }\n")),
        );
        let fails = "package gin\n\nimport \"errors\"\n\nfunc g() { errors.New(\"x\") }\n";
        files.extend(foreign.iter().map(|f| (f.as_str(), fails)));
        let out = blast_of_files(&files, "New()", "New(n int)");
        assert!(out.contains("New: at least 88 callers\n"), "{out}");
        assert!(!out.contains("_err.go"), "{out}");
    }

    /// Rust keeps its unit tests beside the code, so what they call counts
    /// as tests though its file is none.
    #[test]
    fn a_call_in_a_test_module_is_a_test() {
        let tested = "pub fn user() { target(1); }\n\n#[cfg(test)]\nmod tests {\n    \
                      #[test]\n    fn t() { super::target(1); }\n}\n";
        let files = [
            ("lib.rs", "pub fn target(n: u32) {}\n"),
            ("user.rs", tested),
        ];
        let out = blast_of_files(&files, "n: u8", "n: u32");
        assert!(
            out.contains("target: 1 caller\n  user.rs:1  user\n"),
            "{out}"
        );
        assert!(out.contains("tests: user.rs (1)\n"), "{out}");
    }

    /// A merge conflict is parsed on one side alone.
    #[test]
    fn a_blast_names_the_unread_side_of_a_conflict_that_calls() {
        let files = [
            ("lib.rs", "pub fn shared(n: u32) {}\n"),
            ("c.rs", UNREAD_THEIRS_FIXTURE),
        ];
        let out = blast_of_files(&files, "n: u8", "n: u32");
        let note =
            "> 1 side of a merge conflict holds a call of `shared` and was not read: c.rs:7-8\n";
        assert!(
            out.contains("shared: 1 caller\n") && out.contains(note),
            "{out}"
        );
    }
}

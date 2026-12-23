//! Chooses how an answer that does not show every match lists where they
//! are: every location, or a count per file when that costs too much.

use std::cmp::Reverse;
use std::path::Path;
use std::sync::Arc;

use super::answer::{Locations, Part, Rows};
use super::print;
use crate::fit::{bytes, fair_share, prefix};
use crate::types::FileMatches;

/// The most tokens the location lists of one answer cost together.
const ALLOWANCE: u64 = 1_000;

/// One name's matches: where they are, and how many the answer shows.
pub(super) struct Found {
    pub places: Arc<[FileMatches]>,
    pub shown: usize,
}

/// Gives each of `parts` that shows fewer matches than it found the list of
/// where they are.
pub(super) fn add(parts: &mut [Part<'_>]) {
    let Some(first) = parts.first() else { return };
    let root = &first.facts.scope;
    let found: Vec<Found> = parts
        .iter()
        .map(|part| Found {
            places: part.facts.places.clone(),
            shown: part.counts()[0],
        })
        .collect();
    for (part, list) in parts.iter_mut().zip(lists(&found, root, print::MATCHES)) {
        part.locations = list;
    }
}

/// The location list of each of `found`; `None` for one that shows every
/// match. The lists share the allowance: the one that asks for the most is
/// settled first, and when it passes its share it counts matches by file, so
/// what it leaves goes to the shorter ones. The budget has no say: a larger
/// one never shows less.
pub(super) fn lists(found: &[Found], root: &Path, noun: (&str, &str)) -> Vec<Option<Locations>> {
    // With the second of the two line breaks that set the list apart.
    let len = |list: &Locations| {
        let mut out = String::new();
        print::locations(&mut out, list, root, noun);
        out.len() as u64 + 1
    };
    let mut lists: Vec<Option<Locations>> = found
        .iter()
        .map(|Found { places, shown }| {
            (*shown < FileMatches::total(places)).then(|| Locations {
                kept: places.len(),
                rows: Rows::Lines(places.clone()),
            })
        })
        .collect();
    let mut costs: Vec<(usize, (u64, u64))> = lists
        .iter()
        .map(|list| (0, list.as_ref().map_or(0, len)))
        .enumerate()
        .collect();
    costs.sort_by_key(|&(_, (_, cost))| Reverse(cost));
    let mut room = bytes(ALLOWANCE) as u64;
    for (settled, &(i, (_, cost))) in costs.iter().enumerate() {
        let rest: Vec<(u64, u64)> = costs[settled..].iter().map(|&(_, cost)| cost).collect();
        let share = fair_share(&rest, room).unwrap_or(0);
        if cost > share {
            lists[i] = by_count(&found[i].places, |list| len(list) <= share);
        }
        room -= lists[i].as_ref().map_or(0, len);
    }
    lists
}

/// The files of `places` by how many matches each has: all of them when they
/// fit, else the most that do. `None` when not even one does.
fn by_count(places: &[FileMatches], fits: impl Fn(&Locations) -> bool) -> Option<Locations> {
    let mut ranked: Vec<&FileMatches> = places.iter().collect();
    // Stable, so files with as many matches stay in path order.
    ranked.sort_by_key(|file| Reverse(file.lines.len()));
    let first = |n: usize| {
        let (first, more) = ranked.split_at(n);
        Locations {
            rows: Rows::Counts {
                first: first
                    .iter()
                    .map(|file| (file.path.clone(), file.lines.len()))
                    .collect(),
                more_files: more.len(),
                more_matches: more.iter().map(|file| file.lines.len()).sum(),
            },
            kept: n,
        }
    };
    // The last file takes the line that counts the rest away, so the whole
    // list can print shorter than one without it.
    let all = first(ranked.len());
    if fits(&all) {
        return Some(all);
    }
    let most = prefix(ranked.len() - 1, |n| fits(&first(n)))?;
    (most > 0).then(|| first(most))
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: tests write the files they search directly"
)]
mod tests {
    use tilth_core::cache::OutlineCache;
    use tilth_core::index::bloom::BloomFilterCache;
    use tilth_core::search::walk::{Walk, WalkConfig};

    use crate::budget::DEFAULT_BUDGET;
    use crate::search::{answer, Find, Names, Query};

    /// Five files that each call `target_fn` on lines 3 to 5 and 7, and twice
    /// on line 9.
    fn tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for f in 0..5 {
            let call = "    target_fn();\n";
            let code = format!(
                "// file {f}\nfn user_{f}() {{\n{call}{call}{call}\n{call}\n    target_fn(target_fn());\n}}\n"
            );
            std::fs::write(dir.path().join(format!("f{f}.rs")), code).unwrap();
        }
        dir
    }

    fn searched(find: Find<'_>, budget: u64) -> String {
        let dir = tree();
        let query = Query {
            find,
            walk: Walk::new(dir.path(), WalkConfig::default()),
            context: None,
            full: false,
            expand: 2,
            budget,
        };
        answer(&query, &OutlineCache::new(), &BloomFilterCache::new()).unwrap()
    }

    /// The rows for `tree`, whose every file matches on the same lines.
    fn every_row() -> String {
        (0..5).map(|f| format!("\nf{f}.rs:3-5,7,9")).collect()
    }

    #[test]
    fn a_symbol_search_that_shows_ten_of_25_matches_lists_every_location() {
        let find = Find::Symbol(Names::parse("target_fn").unwrap());
        let out = searched(find, DEFAULT_BUDGET);
        assert!(out.contains("10 of 25 matches"), "{out}");
        let list = format!("\n\n## Every location{}\n", every_row());
        assert!(out.contains(&list), "{out}");
    }

    #[test]
    fn a_text_search_that_shows_ten_of_25_matches_lists_every_location() {
        let out = searched(Find::Text("target_fn("), DEFAULT_BUDGET);
        assert!(out.contains("10 of 25 matches"), "{out}");
        let list = format!("\n\n## Every location{}\n", every_row());
        assert!(out.contains(&list), "{out}");
    }

    #[test]
    fn a_regex_search_that_shows_ten_of_25_matches_lists_every_location() {
        let out = searched(Find::Regex("target_f.\\(".into()), DEFAULT_BUDGET);
        assert!(out.contains("10 of 25 matches"), "{out}");
        let list = format!("\n\n## Every location{}\n", every_row());
        assert!(out.contains(&list), "{out}");
    }

    /// Two calls on one line are two call sites at one place.
    #[test]
    fn a_caller_search_that_shows_ten_of_30_call_sites_lists_every_line_once() {
        let find = Find::Callers(Names::parse("target_fn").unwrap());
        let out = searched(find, DEFAULT_BUDGET);
        assert!(out.contains("10 of 30 call sites"), "{out}");
        let list = format!(
            "\n\n## Every location (a line with several call sites once){}\n",
            every_row()
        );
        assert!(out.contains(&list), "{out}");
    }

    #[test]
    fn each_name_of_a_several_name_search_lists_its_own_locations() {
        let find = Find::Symbol(Names::parse("target_fn,user_1").unwrap());
        let out = searched(find, DEFAULT_BUDGET);
        let (first, second) = out.split_once("\n\n---\n").unwrap();
        let list = format!("\n\n## Every location{}", every_row());
        assert!(first.contains(&list), "{out}");
        assert!(!second.contains("location"), "{out}");
    }
}

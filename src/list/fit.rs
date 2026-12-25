//! Fits the two listings to a budget. A listing's steps are the entries it
//! can show, in the order they are taken, and the fit keeps the most first
//! steps that print within the budget. It prints only to measure.

use super::{Files, Tree, print};
use crate::fit::{fits, prefix};

/// So many folders and files.
#[derive(Default)]
pub(super) struct Count {
    pub folders: usize,
    pub files: usize,
}

/// What a fit left out of the tree, and the budget it fitted.
pub(super) struct LeftOut {
    pub count: Count,
    pub budget: u64,
}

/// `tree` whole when it fits `budget`; otherwise the most of its first
/// steps that fit: each level in turn, a level's folders before its files,
/// since a folder's line sums up all that is below it. The root line and
/// the count of what was left out print over the budget if they must.
pub(super) fn tree(tree: &Tree, budget: u64) -> String {
    let steps = tree
        .levels
        .iter()
        .map(|level| level.folders.len() + level.files.len())
        .sum();
    let whole = print::tree(tree, &first(tree, steps), None);
    if steps == 0 || fits(&whole, budget) {
        return whole;
    }
    let kept = prefix(steps - 1, |n| fits(&widest(tree, n, budget), budget));
    let kept = first(tree, kept.unwrap_or(0));
    print::tree(tree, &kept, Some(&left_out(tree, &kept, budget)))
}

/// The first `steps` steps as the fit measures them: with the count of what
/// is left out at its longest, as when nothing is kept. The true count can
/// shrink by more than a short line adds, and [`prefix`] needs a longer
/// prefix never to print shorter.
fn widest(tree: &Tree, steps: usize, budget: u64) -> String {
    let all = left_out(tree, &first(tree, 0), budget);
    print::tree(tree, &first(tree, steps), Some(&all))
}

/// How many entries of each level the first `steps` steps take.
fn first(tree: &Tree, mut steps: usize) -> Vec<Count> {
    let mut take = |all: usize| {
        let taken = all.min(steps);
        steps -= taken;
        taken
    };
    tree.levels
        .iter()
        .map(|level| Count {
            folders: take(level.folders.len()),
            files: take(level.files.len()),
        })
        .collect()
}

fn left_out(tree: &Tree, kept: &[Count], budget: u64) -> LeftOut {
    let mut count = Count::default();
    for (level, kept) in tree.levels.iter().zip(kept) {
        count.folders += level.folders.len() - kept.folders;
        count.files += level.files.len() - kept.files;
    }
    LeftOut { count, budget }
}

/// `files` with every file it lists when that fits `budget`; otherwise with
/// the most first ones that fit. The header and the count of the rest print
/// over the budget if they must.
pub(super) fn files(files: &Files<'_>, budget: u64) -> String {
    let listed = files.listed.len();
    let whole = print::files(files, listed, budget);
    if fits(&whole, budget) {
        return whole;
    }
    // One more file prints at least four bytes and shortens the two counts
    // by at most one each, so a longer prefix never prints shorter.
    let kept = prefix(listed.saturating_sub(1), |n| {
        fits(&print::files(files, n, budget), budget)
    });
    print::files(files, kept.unwrap_or(0), budget)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashSet};
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::list::MAX_FILES;
    use crate::list::tests::tree_of;

    /// Files at four depths, each with its size, in path order: some names
    /// and sizes as short as they get, some long, folders that hold only
    /// files, only folders, or both.
    fn matched() -> Vec<(PathBuf, u64)> {
        let mut files = Vec::new();
        for (f, folder) in ["a", "b/c", "b/d", "long_folder_name/e/f", "z"]
            .iter()
            .enumerate()
        {
            for i in 0..=3 * f {
                files.push((Path::new(folder).join(format!("{i}")), 1));
                files.push((Path::new(folder).join(format!("file_{i:03}.rs")), 40_000));
            }
        }
        for name in ["m", "readme.md", "x/n", "x/y/v/a", "x/y/w/a"] {
            files.push((PathBuf::from(name), 3));
        }
        files.sort();
        files
    }

    /// The tree a printed listing shows: each entry's path with its line,
    /// what each folder says it holds more of, and the last line's counts.
    #[derive(Default)]
    struct Printed {
        entries: Vec<(PathBuf, String)>,
        more: BTreeMap<PathBuf, (usize, usize)>,
        left_out: Option<(usize, usize)>,
    }

    /// The number before each noun in `line`, 0 for one not there: files,
    /// then folders.
    fn counts(line: &str) -> (usize, usize) {
        let words: Vec<&str> = line.split([' ', '.']).collect();
        let before = |noun: &str| {
            let at = words.iter().position(|w| w.trim_end_matches('s') == noun);
            at.map_or(0, |at| {
                let count = |i: usize| words[i].parse().ok();
                count(at - 1).or_else(|| count(at - 2)).unwrap()
            })
        };
        (before("file"), before("folder"))
    }

    fn parse(out: &str) -> Printed {
        let mut printed = Printed::default();
        for line in out.lines().skip(1).filter(|line| !line.is_empty()) {
            if line.starts_with("... truncated") {
                assert!(out.ends_with(line), "{out}");
                printed.left_out = Some(counts(line));
                continue;
            }
            let (indent, entry) = line
                .split_once("├── ")
                .or_else(|| line.split_once("└── "))
                .unwrap();
            let parents = indent.chars().count() / 4;
            let folder: PathBuf = printed
                .entries
                .last()
                .map(|(path, _)| path.iter().take(parents).collect())
                .unwrap_or_default();
            if entry.starts_with("... ") {
                printed.more.insert(folder, counts(entry));
            } else {
                let name = entry.split("      ").next().unwrap();
                let path = folder.join(name.trim_end_matches('/'));
                printed.entries.push((path, entry.to_owned()));
            }
        }
        printed
    }

    /// Asserts that each count `cut` prints is true of what it shows.
    fn assert_counts(cut: &Printed, whole: &Printed, out: &str) {
        let shown: HashSet<&PathBuf> = cut.entries.iter().map(|(path, _)| path).collect();
        let hidden = |within: Option<&Path>| {
            let (mut files, mut folders) = (0, 0);
            for (path, line) in &whole.entries {
                if !shown.contains(path) && within.is_none_or(|w| path.parent() == Some(w)) {
                    let count = if line.contains("/ ") {
                        &mut folders
                    } else {
                        &mut files
                    };
                    *count += 1;
                }
            }
            (files, folders)
        };
        assert_eq!(cut.left_out.unwrap_or((0, 0)), hidden(None), "{out}");
        let open: HashSet<&Path> = shown.iter().filter_map(|path| path.parent()).collect();
        for folder in &open {
            let more = cut.more.get(*folder).copied().unwrap_or((0, 0));
            assert_eq!(more, hidden(Some(folder)), "{folder:?} in {out}");
        }
        assert!(cut.more.keys().all(|folder| open.contains(&**folder)));
    }

    /// At every budget the tree fits or is its floor, shows each entry in
    /// its place and with the line the whole tree has for it, counts what
    /// it leaves out, and shows all that a smaller budget shows.
    #[test]
    fn a_cut_tree_is_true_at_every_budget() {
        let tree = tree_of(&matched());
        let all = super::tree(&tree, u64::MAX);
        let whole = parse(&all);
        assert!(whole.left_out.is_none() && whole.more.is_empty(), "{all}");
        let floor = |budget| widest(&tree, 0, budget);
        let mut before: Vec<(PathBuf, String)> = Vec::new();
        for budget in 1..=crate::types::estimate_tokens(all.len() as u64) {
            let out = super::tree(&tree, budget);
            assert!(
                fits(&out, budget) || out == floor(budget),
                "{budget}: {out}"
            );
            let cut = parse(&out);
            let kept: HashSet<_> = cut.entries.iter().collect();
            let in_place = whole.entries.iter().filter(|e| kept.contains(e));
            assert!(in_place.eq(&cut.entries), "{budget}: {out}");
            assert!(before.iter().all(|e| kept.contains(e)), "{budget}: {out}");
            assert_counts(&cut, &whole, &out);
            before = cut.entries;
        }
        assert_eq!(
            before.len(),
            whole.entries.len(),
            "the last budget holds all"
        );
    }

    /// Every folder at a depth is taken before any file there, and every
    /// entry there before any deeper one.
    #[test]
    fn a_tree_is_taken_level_by_level_folders_first() {
        let tree = tree_of(&matched());
        let whole = parse(&super::tree(&tree, u64::MAX));
        let place = |(path, line): &(PathBuf, String)| (path.iter().count(), !line.contains("/ "));
        for steps in 0..whole.entries.len() {
            let cut = parse(&widest(&tree, steps, 1));
            assert_eq!(cut.entries.len(), steps);
            let last = cut.entries.iter().map(place).max();
            let next = whole.entries.iter().filter(|e| !cut.entries.contains(e));
            assert!(last <= next.map(place).min(), "{steps}");
        }
    }

    /// [`prefix`] needs a longer prefix never to print shorter. With names
    /// and sizes this short the true count of what is left out breaks that,
    /// so the fit measures with the count at its longest.
    #[test]
    fn a_longer_prefix_of_the_tree_never_measures_shorter() {
        let tree = tree_of(&matched());
        let steps = parse(&super::tree(&tree, u64::MAX)).entries.len();
        let printed = |n| {
            let kept = first(&tree, n);
            print::tree(&tree, &kept, Some(&left_out(&tree, &kept, 1))).len()
        };
        assert!((1..steps).any(|n| printed(n) < printed(n - 1)));
        for n in 1..steps {
            let (shorter, longer) = (widest(&tree, n - 1, 1), widest(&tree, n, 1));
            assert!(shorter.len() <= longer.len(), "{shorter}\n{longer}");
        }
    }

    /// `found` files with names as short as they get, the first ones listed.
    fn flat(found: usize) -> Files<'static> {
        Files {
            pattern: "*",
            searched: Path::new("/r"),
            scope: Path::new("/r"),
            listed: (0..found.min(MAX_FILES))
                .map(|i| {
                    (
                        PathBuf::from(format!("/r/{}", char::from(b'a' + i as u8))),
                        None,
                    )
                })
                .collect(),
            found,
            extensions: Vec::new(),
            as_regex: 0,
        }
    }

    /// At every budget the flat list fits or is its floor, its header counts
    /// the files under it, its last line counts the rest, and it shows all
    /// that a smaller budget shows.
    #[test]
    fn a_cut_flat_list_is_true_at_every_budget() {
        for found in [0, 1, 2, 9, 11, MAX_FILES, MAX_FILES + 1, 101, 1005] {
            let files = flat(found);
            let all = super::files(&files, u64::MAX);
            let mut before = 0;
            for budget in 1..=crate::types::estimate_tokens(all.len() as u64) + 1 {
                let out = super::files(&files, budget);
                let floor = print::files(&files, 0, budget);
                assert!(fits(&out, budget) || out == floor, "{budget}: {out}");
                let names: Vec<&str> = out.lines().filter_map(|l| l.strip_prefix("  ")).collect();
                let listed = files.listed.iter().map(|(path, _)| path);
                assert!(
                    names.iter().zip(listed).all(|(n, path)| path.ends_with(n)),
                    "{out}"
                );
                let (first, last) = (out.lines().next().unwrap(), out.lines().last().unwrap());
                assert_eq!(counts(first).0, names.len(), "{out}");
                let rest = if last.starts_with("... ") {
                    counts(last).0
                } else {
                    0
                };
                assert_eq!(rest, found - names.len(), "{out}");
                assert!(before <= names.len(), "{budget}: {out}");
                before = names.len();
            }
            assert_eq!(before, files.listed.len(), "the last budget holds all");
        }
    }

    #[test]
    fn a_longer_prefix_of_the_flat_list_never_prints_shorter() {
        for found in 1..=120 {
            let files = flat(found);
            let printed = |n| print::files(&files, n, 1).len();
            assert!(
                (1..files.listed.len()).all(|n| printed(n - 1) <= printed(n)),
                "{found} found"
            );
        }
    }
}

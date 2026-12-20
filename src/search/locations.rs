//! Every place a search matched, grouped by file: the list an answer gives
//! when it does not show every match.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::format::{noun, rel};

/// The most tokens a location list costs, its heading and closing line
/// included. The commit that set it holds its measurement.
pub(crate) const ALLOWANCE: u64 = 1_000;

const HEADING: &str = "\n\n## Locations";

/// The line of every match a search found, by file in path order: one entry
/// per match, so two matches on one line are two.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Locations(BTreeMap<PathBuf, Vec<u32>>);

impl Locations {
    /// Add `lines` of `path`.
    pub(crate) fn add(&mut self, path: &Path, lines: impl IntoIterator<Item = u32>) {
        self.0.entry(path.to_path_buf()).or_default().extend(lines);
    }

    /// Add every location `other` holds.
    pub(crate) fn extend(&mut self, other: Self) {
        for (path, lines) in other.0 {
            self.add(&path, lines);
        }
    }

    /// How many matches there are, over all files.
    pub(crate) fn len(&self) -> usize {
        self.0.values().map(Vec::len).sum()
    }

    /// Each file with its matches' lines, in path order.
    pub(crate) fn files(&self) -> impl Iterator<Item = (&Path, &[u32])> {
        self.0
            .iter()
            .map(|(path, lines)| (path.as_path(), lines.as_slice()))
    }
}

/// The form a location list takes: the first of these that fits its room.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Form {
    /// Every location, one row per file in path order: `src/a.rs:12,40-42`.
    Lines,
    /// Every file with its count of locations, most first, ties in path
    /// order: `src/a.rs (37)`.
    Counts,
    /// The first `listed` rows of [`Form::Counts`], of `files`, then a line
    /// that counts the files and locations not listed.
    FirstCounts { listed: usize, files: usize },
    /// No list: the budget leaves no room for even its heading and the line
    /// that counts what it leaves out.
    Omitted,
}

impl Form {
    /// The clause an answer's header gains when it gives a list in this form
    /// and shows `shown` matches: `: all listed, 10 shown`.
    pub(crate) fn coverage(self, shown: usize) -> String {
        match self {
            Self::Lines => format!(": all listed, {shown} shown"),
            Self::Counts => format!(": all counted by file, {shown} shown"),
            Self::FirstCounts { listed, files } => {
                format!(": {listed} of {files} files counted, {shown} shown")
            }
            Self::Omitted => format!(": none listed to fit the budget, {shown} shown"),
        }
    }
}

/// A location list as an answer gives it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Listing {
    pub text: String,
    pub form: Form,
}

/// The `## Locations` section for `locations`, paths relative to `scope`,
/// in the first [`Form`] that fits in [`ALLOWANCE`] and in `room` bytes,
/// which `budget` tokens left it. In [`Form::FirstCounts`] its last line
/// says how many files and locations it left out, and how to narrow. Each
/// row names a line once, however many matches it holds.
pub(crate) fn list(locations: &Locations, scope: &Path, room: usize, budget: u64) -> Listing {
    // The inverse of `estimate_tokens`.
    let allowance = usize::try_from(ALLOWANCE.saturating_mul(4)).unwrap_or(usize::MAX);
    let cut_by = (room < allowance).then_some(budget);
    let room = room.min(allowance);

    let text = section(locations.files().map(|(path, lines)| {
        let mut lines = lines.to_vec();
        lines.sort_unstable();
        lines.dedup();
        format!("{}:{}", rel(path, scope), line_list(&lines))
    }));
    if text.len() <= room {
        return Listing {
            text,
            form: Form::Lines,
        };
    }

    let mut by_count: Vec<(&Path, usize)> = locations
        .files()
        .map(|(path, lines)| (path, lines.len()))
        .collect();
    by_count.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let rows: Vec<String> = by_count
        .iter()
        .map(|&(path, count)| format!("{} ({count})", rel(path, scope)))
        .collect();
    let text = section(rows.iter());
    if text.len() <= room {
        return Listing {
            text,
            form: Form::Counts,
        };
    }

    let (files, all) = (rows.len(), locations.len());
    let mut text = String::from(HEADING);
    let (mut listed, mut named) = (0, 0);
    for (row, &(_, count)) in rows.iter().zip(&by_count) {
        // The row must leave room for the line that would follow it.
        let rest = rest_line(files - listed - 1, all - named - count, cut_by);
        if text.len() + row.len() + rest.len() + 2 > room {
            break;
        }
        text.push('\n');
        text.push_str(row);
        listed += 1;
        named += count;
    }
    text.push('\n');
    text.push_str(&rest_line(files - listed, all - named, cut_by));
    if text.len() > room {
        return Listing {
            text: String::new(),
            form: Form::Omitted,
        };
    }
    Listing {
        text,
        form: Form::FirstCounts { listed, files },
    }
}

/// The section with `rows`, one per line, under its heading.
fn section(rows: impl Iterator<Item = impl AsRef<str>>) -> String {
    let mut text = String::from(HEADING);
    for row in rows {
        text.push('\n');
        text.push_str(row.as_ref());
    }
    text
}

/// The line that ends a list cut short: what it left out, and how to get
/// it. `cut_by` is the budget when that, not the allowance, cut it.
fn rest_line(files: usize, locations: usize, cut_by: Option<u64>) -> String {
    let why = cut_by.map_or_else(
        || "not listed".to_string(),
        |budget| format!("left out to fit budget {budget}"),
    );
    format!(
        "... {files} more {} ({locations} {}) {why}. Narrow with scope or glob.",
        noun(files, "file", "files"),
        noun(locations, "location", "locations"),
    )
}

/// A comma-separated line list, a run of three or more consecutive lines
/// written as a range: `[50, 55, 56, 57, 58, 63]` is `50,55-58,63`.
pub(crate) fn line_list(lines: &[u32]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut rest = lines;
    while let Some((&first, tail)) = rest.split_first() {
        let run = tail
            .iter()
            .zip(1..)
            .take_while(|&(&line, step)| line == first + step)
            .count();
        match run {
            0 => parts.push(first.to_string()),
            1 => parts.push(format!("{first},{}", first + 1)),
            _ => parts.push(format!("{first}-{}", first + run as u32)),
        }
        rest = &tail[run..];
    }
    parts.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `files` files `/r/f0000.rs`, ..., each holding `lines`.
    fn locations(files: usize, lines: &[u32]) -> Locations {
        let mut all = Locations::default();
        for i in 0..files {
            all.add(
                &PathBuf::from(format!("/r/f{i:04}.rs")),
                lines.iter().copied(),
            );
        }
        all
    }

    fn allowance_bytes() -> usize {
        usize::try_from(ALLOWANCE * 4).unwrap()
    }

    #[test]
    fn a_list_within_the_allowance_names_every_location() {
        let all = locations(3, &[4, 9]);
        let listing = list(&all, Path::new("/r"), usize::MAX, 100);
        assert_eq!(listing.form, Form::Lines);
        assert_eq!(
            listing.text,
            "\n\n## Locations\nf0000.rs:4,9\nf0001.rs:4,9\nf0002.rs:4,9"
        );
    }

    /// Past the allowance every file is still named, with its count, most
    /// first and ties in path order.
    #[test]
    fn a_list_past_the_allowance_counts_by_file() {
        let mut all = Locations::default();
        let spread = |n: u32| (1..=n).map(|i| 2 * i);
        all.add(Path::new("/r/b.rs"), spread(900));
        all.add(Path::new("/r/a.rs"), spread(900));
        all.add(Path::new("/r/c.rs"), spread(1200));
        let listing = list(&all, Path::new("/r"), usize::MAX, 100);
        assert_eq!(listing.form, Form::Counts);
        assert_eq!(
            listing.text,
            "\n\n## Locations\nc.rs (1200)\na.rs (900)\nb.rs (900)"
        );
    }

    /// Past the allowance even by file, the list names the files with the
    /// most locations that fit and counts the rest, within the allowance.
    #[test]
    fn a_file_list_past_the_allowance_names_the_files_that_fit() {
        let mut all = locations(1_000, &[5]);
        all.add(Path::new("/r/z.rs"), [1, 2]);
        let listing = list(&all, Path::new("/r"), usize::MAX, 100);
        let Form::FirstCounts { listed, files } = listing.form else {
            panic!("{listing:?}");
        };
        assert_eq!(files, 1_001);
        assert!(listed > 1, "{}", listing.text);
        assert!(listing.text.len() <= allowance_bytes(), "{}", listing.text);
        assert!(
            listing
                .text
                .starts_with("\n\n## Locations\nz.rs (2)\nf0000.rs (1)\n"),
            "{}",
            listing.text
        );
        assert!(
            listing.text.ends_with(&format!(
                "\n... {0} more files ({0} locations) not listed. Narrow with scope or glob.",
                files - listed
            )),
            "{}",
            listing.text
        );
    }

    /// A budget smaller than the allowance bounds the list, and its last
    /// line names the budget.
    #[test]
    fn a_tight_room_keeps_whole_rows_and_counts_the_rest() {
        let all = locations(10, &[5]);
        let room = 120;
        let listing = list(&all, Path::new("/r"), room, 30);
        let Form::FirstCounts { listed, files } = listing.form else {
            panic!("{listing:?}");
        };
        assert_eq!(files, 10);
        assert!(listed > 0, "{}", listing.text);
        assert!(listing.text.len() <= room, "{}", listing.text);
        assert!(
            listing.text.ends_with(&format!(
                "... {0} more files ({0} locations) left out to fit budget 30. Narrow with scope or glob.",
                10 - listed
            )),
            "{}",
            listing.text
        );
    }

    /// The header never says "all listed" of a list that counts.
    #[test]
    fn the_header_names_the_form() {
        assert_eq!(Form::Lines.coverage(10), ": all listed, 10 shown");
        assert_eq!(Form::Counts.coverage(10), ": all counted by file, 10 shown");
        assert_eq!(
            Form::FirstCounts {
                listed: 40,
                files: 120
            }
            .coverage(10),
            ": 40 of 120 files counted, 10 shown"
        );
        assert_eq!(
            Form::Omitted.coverage(0),
            ": none listed to fit the budget, 0 shown"
        );
    }

    /// A room too small for the heading and the line that counts the rest
    /// gets no list, where the list once overran it.
    #[test]
    fn a_room_too_small_for_any_list_gets_none() {
        let listing = list(&locations(10, &[5]), Path::new("/r"), 40, 30);
        assert_eq!(listing.form, Form::Omitted);
        assert_eq!(listing.text, "");
    }

    /// Two matches on one line are named once and counted twice.
    #[test]
    fn a_line_with_two_matches_is_named_once_and_counted_twice() {
        let mut all = Locations::default();
        all.add(Path::new("/r/a.rs"), [9, 4, 9, 1]);
        assert_eq!(all.len(), 4);
        let lines = list(&all, Path::new("/r"), usize::MAX, 100);
        assert_eq!(lines.text, "\n\n## Locations\na.rs:1,4,9");
        let counts = list(&all, Path::new("/r"), 24, 100);
        assert_eq!(counts.text, "\n\n## Locations\na.rs (4)");
    }

    #[test]
    fn a_run_of_three_lines_is_a_range() {
        assert_eq!(line_list(&[50, 55, 56, 57, 58, 63, 67]), "50,55-58,63,67");
        assert_eq!(line_list(&[1, 2]), "1,2");
        assert_eq!(line_list(&[7]), "7");
        assert_eq!(line_list(&[]), "");
    }
}

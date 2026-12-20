//! Every place a search matched, grouped by file: the answer to a search,
//! and the last part of it a budget cuts.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::format::{noun, rel};

/// The most files a location list names. No search of the fixture repos
/// below 800 matches spans this many, and at it the list costs about 4,000
/// tokens; past it a query matches so widely that narrowing it is the
/// answer, and the list says so.
pub(crate) const FILES_LISTED: usize = 200;

/// Every line a search matched, by file in path order, each file's lines
/// ascending and distinct.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Locations(BTreeMap<PathBuf, Vec<u32>>);

impl Locations {
    /// Add `lines` of `path`.
    pub(crate) fn add(&mut self, path: &Path, lines: impl IntoIterator<Item = u32>) {
        let held = self.0.entry(path.to_path_buf()).or_default();
        held.extend(lines);
        held.sort_unstable();
        held.dedup();
    }

    /// Add every location `other` holds.
    pub(crate) fn extend(&mut self, other: Self) {
        for (path, lines) in other.0 {
            self.add(&path, lines);
        }
    }

    /// How many distinct lines there are, over all files.
    pub(crate) fn len(&self) -> usize {
        self.0.values().map(Vec::len).sum()
    }

    /// Each file with its lines, in path order.
    pub(crate) fn files(&self) -> impl Iterator<Item = (&Path, &[u32])> {
        self.0
            .iter()
            .map(|(path, lines)| (path.as_path(), lines.as_slice()))
    }
}

/// Why a list stops before its last file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stop {
    /// At [`FILES_LISTED`].
    Ceiling,
    /// At the room the answer's budget left it.
    Budget,
}

/// What a list stopped short of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LeftOut {
    pub files: usize,
    pub locations: usize,
    pub stop: Stop,
}

/// A location list as an answer gives it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Listing {
    pub text: String,
    /// The locations it names.
    pub listed: usize,
    pub left_out: Option<LeftOut>,
}

/// The `## Locations` section for `locations`, one row per file
/// (`src/a.rs:12,40-42`), paths relative to `scope`. It names at most
/// [`FILES_LISTED`] files and fits `room` bytes, which `budget` tokens left
/// it; a file is listed whole or not at all. When it stops early, its last
/// line says how many files and locations it left out, and how to narrow.
/// The heading and that line go out even when they alone overrun `room`.
pub(crate) fn list(locations: &Locations, scope: &Path, room: usize, budget: u64) -> Listing {
    let (all_files, all) = (locations.0.len(), locations.len());
    let mut text = String::from("\n\n## Locations\n");
    let (mut files, mut listed) = (0, 0);
    let mut stop = None;
    for (path, lines) in locations.files() {
        if files == FILES_LISTED {
            stop = Some(Stop::Ceiling);
            break;
        }
        let row = format!("{}:{}\n", rel(path, scope), line_list(lines));
        // The row must leave room for the note that would follow it.
        let (files_after, after) = (all_files - files - 1, all - listed - lines.len());
        let stop_after = if files + 1 == FILES_LISTED {
            Stop::Ceiling
        } else {
            Stop::Budget
        };
        let note = match files_after {
            0 => String::new(),
            _ => left_out_note(
                LeftOut {
                    files: files_after,
                    locations: after,
                    stop: stop_after,
                },
                budget,
            ),
        };
        if text.len() + row.len() + note.len() > room {
            stop = Some(Stop::Budget);
            break;
        }
        text.push_str(&row);
        files += 1;
        listed += lines.len();
    }
    let left_out = stop.map(|stop| LeftOut {
        files: all_files - files,
        locations: all - listed,
        stop,
    });
    if let Some(left_out) = left_out {
        text.push_str(&left_out_note(left_out, budget));
    }
    // The section ends on its last row; the answer sets the space after it.
    text.pop();
    Listing {
        text,
        listed,
        left_out,
    }
}

impl Listing {
    /// The clause an answer's header gains when it gives this list and
    /// shows `shown` matches.
    pub(crate) fn coverage(&self, shown: usize) -> String {
        coverage(self.left_out.map(|_| self.listed), shown)
    }
}

/// The clause that says what an answer gives of a result: `: all listed,
/// 10 shown`, or with `listed` locations when its list was cut,
/// `: 52 listed, 10 shown`.
pub(crate) fn coverage(listed: Option<usize>, shown: usize) -> String {
    let listed = listed.map_or_else(|| "all".to_string(), |listed| listed.to_string());
    format!(": {listed} listed, {shown} shown")
}

/// The line that ends a list cut short: what it left out, why, and how to
/// get it.
fn left_out_note(left_out: LeftOut, budget: u64) -> String {
    let LeftOut {
        files,
        locations,
        stop,
    } = left_out;
    let why = match stop {
        Stop::Ceiling => format!("not listed: the list stops at {FILES_LISTED} files"),
        Stop::Budget => format!("left out to fit budget {budget}"),
    };
    format!(
        "... {files} more {} ({locations} {}) {why}. Narrow with scope or glob.\n",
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

    #[test]
    fn a_list_with_room_names_every_location() {
        let all = locations(3, &[4, 9]);
        let listing = list(&all, Path::new("/r"), usize::MAX, 100);
        assert_eq!(listing.listed, 6);
        assert_eq!(listing.left_out, None);
        assert_eq!(
            listing.text,
            "\n\n## Locations\nf0000.rs:4,9\nf0001.rs:4,9\nf0002.rs:4,9"
        );
    }

    #[test]
    fn the_ceiling_counts_the_files_and_locations_it_leaves_out() {
        let all = locations(FILES_LISTED + 7, &[1, 2]);
        let listing = list(&all, Path::new("/r"), usize::MAX, 100);
        assert_eq!(listing.listed, 2 * FILES_LISTED);
        assert_eq!(
            listing.left_out,
            Some(LeftOut {
                files: 7,
                locations: 14,
                stop: Stop::Ceiling
            })
        );
    }

    /// Under a tight room the list keeps whole rows and its closing note
    /// within the room, and counts the rest.
    #[test]
    fn a_tight_room_keeps_whole_rows_and_counts_the_rest() {
        let all = locations(10, &[5]);
        let room = 120;
        let listing = list(&all, Path::new("/r"), room, 30);
        let left_out = listing.left_out.unwrap();
        assert_eq!(left_out.stop, Stop::Budget);
        assert_eq!(listing.listed + left_out.locations, 10);
        assert_eq!(left_out.files, left_out.locations);
        assert!(listing.listed > 0, "{}", listing.text);
        assert!(listing.text.len() <= room, "{}", listing.text);
    }

    #[test]
    fn a_run_of_three_lines_is_a_range() {
        assert_eq!(line_list(&[50, 55, 56, 57, 58, 63, 67]), "50,55-58,63,67");
        assert_eq!(line_list(&[1, 2]), "1,2");
        assert_eq!(line_list(&[7]), "7");
        assert_eq!(line_list(&[]), "");
    }
}

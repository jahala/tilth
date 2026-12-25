//! A data file's keys, items and documents as rows. A budget keeps them level
//! by level from the top, and of each list and mapping on a level as many as
//! of the next, so a workflow cut short still names its jobs and the first
//! steps of each.

use tilth_core::{DataEntry, DataFormat, DataKey, DataOutline, LineRange};

use super::{SHARE_PERCENT, closing_line};
use crate::fit::{Room, bytes, counted, longest};
use crate::format::{capped_list, noun, span};
use crate::read::size::TOKEN_THRESHOLD;
use crate::types::estimate_tokens;

/// The tokens a data outline may take whatever share of its file they are,
/// so a small file asked for in a budget shows what the budget has room for.
/// The most it may take is what a file shown whole does.
const LEAST_TOKENS: u64 = 1_000;

/// How many runs of unread lines the note names.
const UNREAD_SHOWN: usize = 5;

/// The outline of a data file, to show in any budget.
pub struct Rows {
    /// Those a budget may show, in the order of the file.
    list: Vec<Row>,
    /// Their places in `list`, in the order a budget keeps them. A row comes
    /// after the one that holds it.
    order: Vec<usize>,
    /// How many rows the file has.
    total: usize,
    /// The most tokens to show them in.
    most: u64,
    unread: Vec<LineRange>,
    /// The outline with no other budget than `most`.
    pub(super) full: String,
}

/// One line of the outline.
struct Row {
    lines: LineRange,
    text: String,
    /// The place of the row that counts it among what it holds.
    holder: Option<usize>,
    holds: Holds,
}

/// How many entries the value a row names holds, and what they are.
#[derive(Clone, Copy)]
struct Holds {
    count: usize,
    are_keys: bool,
}

impl Holds {
    /// What the row says of them when `shown` stand below it.
    fn left_out(self, shown: usize) -> String {
        let Self { count, are_keys } = self;
        let unit = if are_keys {
            noun(count, "key", "keys")
        } else {
            noun(count, "item", "items")
        };
        match shown {
            _ if shown == count => String::new(),
            0 => format!(" {count} {unit}"),
            _ => format!(" {shown} of {count} {unit}"),
        }
    }
}

/// An entry on its way to be a row.
struct Draft<'a> {
    entry: &'a DataEntry,
    /// The entry its text names: the first key of an item, as YAML writes
    /// it, else the entry itself.
    names: &'a DataEntry,
    indent: usize,
    /// The place among the drafts of the one whose value holds it.
    holder: Option<usize>,
    /// What a budget keeps first: its level, where one that opens counts as
    /// a level above the plain values beside it, then its place among them.
    rank: (usize, usize),
}

fn is_key(entry: &DataEntry) -> bool {
    matches!(entry.key, DataKey::Name(_))
}

/// Whether what `entry` holds stands on rows of its own. A list or a mapping
/// written on one line is its value.
fn opens(entry: &DataEntry) -> bool {
    let is_on_one_line = entry.value.is_some() && entry.lines.count() == 1;
    !entry.entries.is_empty() && !is_on_one_line
}

/// Adds `entries`, all of one value, to `drafts`, `indent` deep under
/// `holder`. `before` others of that value stand above them.
fn draft<'a>(
    entries: &'a [DataEntry],
    before: usize,
    indent: usize,
    holder: Option<usize>,
    drafts: &mut Vec<Draft<'a>>,
) {
    for (at, entry) in entries.iter().enumerate() {
        let place = drafts.len();
        let first = entry.entries.first();
        let first = first.filter(|first| opens(entry) && !is_key(entry) && is_key(first));
        drafts.push(Draft {
            entry,
            names: first.unwrap_or(entry),
            indent,
            holder,
            rank: (indent + usize::from(!opens(entry)), before + at),
        });
        match first {
            Some(first) => {
                if opens(first) {
                    draft(&first.entries, 0, indent + 2, Some(place), drafts);
                }
                draft(&entry.entries[1..], 1, indent + 1, None, drafts);
            }
            None if opens(entry) => {
                draft(&entry.entries, 0, indent + 1, Some(place), drafts);
            }
            None => {}
        }
    }
}

impl Draft<'_> {
    /// The row, whose holder stands at `holder` among the rows.
    fn row(&self, holder: Option<usize>) -> Row {
        let (entry, names) = (self.entry, self.names);
        let mark = match entry.key {
            DataKey::Name(_) => "",
            DataKey::Item(_) => "-",
            DataKey::Document(_) => "---",
        };
        let key = match &names.key {
            DataKey::Name(name) => format!("{name}:"),
            DataKey::Item(_) | DataKey::Document(_) => String::new(),
        };
        let value = names.value.as_deref().unwrap_or_default();
        let mut parts = vec![mark, &key, value];
        parts.retain(|part| !part.is_empty());
        let (lines, indent) = (span(entry.lines), "  ".repeat(self.indent));
        Row {
            lines: entry.lines,
            text: format!("[{lines}] {indent}{}", parts.join(" ")),
            holder,
            holds: Holds {
                count: if opens(names) { names.entries.len() } else { 0 },
                are_keys: names.entries.first().is_some_and(is_key),
            },
        }
    }
}

impl Rows {
    /// The outline of `text`, read as `format`. `None` where it holds no key
    /// and no item, or none can be told.
    pub(crate) fn of(text: &str, format: DataFormat) -> Option<Self> {
        let outline = DataOutline::of(text, format)?;
        let mut drafts = Vec::new();
        draft(&outline.entries, 0, 0, None, &mut drafts);
        if drafts.is_empty() {
            return None;
        }
        let share = estimate_tokens(text.len() as u64 * SHARE_PERCENT / 100);
        let most = share.clamp(LEAST_TOKENS, TOKEN_THRESHOLD);

        let mut kept: Vec<usize> = (0..drafts.len()).collect();
        kept.sort_by_key(|&place| drafts[place].rank);
        // No row is shorter than `[1] a` and its line break.
        kept.truncate(bytes(most) / "[1] a\n".len());
        let mut places = kept.clone();
        places.sort_unstable();
        let among_rows = |place: usize| places.binary_search(&place).ok();
        let rows = places.iter().map(|&place| {
            let draft = &drafts[place];
            draft.row(draft.holder.and_then(among_rows))
        });
        let mut rows = Self {
            list: rows.collect(),
            order: kept.into_iter().filter_map(among_rows).collect(),
            total: drafts.len(),
            most,
            unread: outline.unread,
            full: String::new(),
        };
        rows.full = longest(
            rows.order.len(),
            most,
            |kept| rows.first(kept, false),
            |kept| rows.first(kept, true),
        );
        Some(rows)
    }

    /// The outline under `head` in `room`, and a last line that says
    /// what it leaves out and how to read on.
    pub(super) fn shown(&self, head: &str, room: Room) -> String {
        let under_head = |rows: String| match rows.as_str() {
            "" => head.to_owned(),
            rows => format!("{head}\n\n{rows}"),
        };
        longest(
            self.order.len(),
            room.tokens.min(self.most),
            |kept| under_head(self.first(kept, false)),
            |kept| under_head(self.first(kept, true)) + &self.closing(kept, room),
        )
    }

    /// The first `kept` rows by `order`, as they stand in the file, `counted`
    /// with how many entries each leaves out.
    fn first(&self, kept: usize, counted: bool) -> String {
        let rows = self.list.iter().zip(self.below(kept));
        let lines = rows.filter_map(|(row, below)| {
            let left_out = below.map(|below| row.holds.left_out(below))?;
            let left_out = if counted { &left_out } else { "" };
            Some(format!("{}{left_out}", row.text))
        });
        lines.collect::<Vec<_>>().join("\n")
    }

    /// For each of the first `kept` rows, how many of them are of what it
    /// holds. `None` for the others.
    fn below(&self, kept: usize) -> Vec<Option<usize>> {
        let mut below = vec![None; self.list.len()];
        for &place in &self.order[..kept] {
            below[place] = Some(0);
            let holder = self.list[place].holder;
            if let Some(shown) = holder.and_then(|holder| below[holder].as_mut()) {
                *shown += 1;
            }
        }
        below
    }

    /// The closing line under the first `kept` rows. It names the lines of
    /// the first that shows nothing of what stands on them, and the
    /// budget where a larger one shows more.
    fn closing(&self, kept: usize, room: Room) -> String {
        let rows = self.list.iter().zip(self.below(kept));
        let mut lines = rows
            .filter_map(|(row, below)| below.map(|_| row.lines))
            .peekable();
        let mut example = None;
        while let (None, Some(row)) = (example, lines.next()) {
            let is_open = lines.peek().is_some_and(|&next| row.holds_all(next));
            example = (row.count() > 1 && !is_open).then_some(row);
        }
        let left = counted([(self.total - kept, ("entry", "entries"))]);
        closing_line(
            &left,
            (room.tokens < self.most).then_some(room.budget),
            example.as_slice(),
        )
    }

    /// See [`FileOutline::unread_note`](super::FileOutline::unread_note).
    pub(super) fn unread_note(&self) -> String {
        if self.unread.is_empty() {
            return String::new();
        }
        let places = self.unread.iter().map(|&lines| span(lines));
        let places = capped_list(places, UNREAD_SHOWN);
        format!("\n\n> Lines that could not be read: {places}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fit::fits;
    use std::collections::BTreeSet;
    use std::fmt::Write as _;

    /// The outline of `text`, YAML, under `#` in `budget` tokens.
    fn shown(text: &str, budget: u64) -> String {
        Rows::of(text, DataFormat::Yaml)
            .unwrap()
            .shown("#", Room::whole(budget))
    }

    /// A workflow of `jobs` jobs with a runner and four steps each.
    fn workflow(jobs: usize) -> String {
        let mut text = "name: CI\non:\n  push:\n    branches: [main]\njobs:\n".to_owned();
        for job in 0..jobs {
            writeln!(text, "  job{job}:\n    runs-on: linux\n    steps:").unwrap();
            for step in 0..4 {
                writeln!(
                    text,
                    "      - name: Step {step}\n        run: |\n          a\n          b"
                )
                .unwrap();
            }
        }
        text
    }

    #[test]
    fn a_workflow_cut_short_names_its_jobs_and_their_first_steps() {
        assert_eq!(
            shown(&workflow(2), 100),
            "\
#

[1] name: CI
[2-4] on:
[3-4]   push:
[4]     branches: [main]
[5-43] jobs:
[6-24]   job0:
[7]     runs-on: linux
[8-24]     steps: 2 of 4 items
[9-12]       - name: Step 0
[13-16]       - name: Step 1
[25-43]   job1:
[26]     runs-on: linux
[27-43]     steps: 1 of 4 items
[28-31]       - name: Step 0

... truncated: 13 entries left out (budget: 100). Read lines with section \"9-12\"."
        );
    }

    /// At every budget the outline fits, or is its head and closing line. A
    /// larger one shows every row a smaller one did, each below its holder.
    #[test]
    fn a_larger_budget_shows_every_row_a_smaller_one_did() {
        let rows = Rows::of(&workflow(6), DataFormat::Yaml).unwrap();
        let mut before = BTreeSet::new();
        for budget in 1..LEAST_TOKENS {
            let out = rows.shown("#", Room::whole(budget));
            let ranges = out.lines().filter(|line| line.starts_with('['));
            let ranges = ranges.filter_map(|line| line.split_once(']'));
            let now: BTreeSet<_> = ranges.map(|(range, _)| range.to_owned()).collect();
            assert!(now.is_superset(&before), "{budget}:\n{out}");
            assert!(fits(&out, budget) || now.is_empty(), "{budget}:\n{out}");
            before = now;
        }
        for kept in 0..=rows.order.len() {
            let below = rows.below(kept);
            for &place in &rows.order[..kept] {
                let holder = rows.list[place].holder;
                assert!(holder.is_none_or(|holder| below[holder] > Some(0)));
            }
        }
    }

    #[test]
    fn a_whole_outline_counts_nothing_left_out() {
        let text = "a: [1, 2]\nb:\n- c:\n  - d\n  e: f\n- - 1\n---\n- g\n";
        assert_eq!(
            shown(text, 1_000),
            "\
#

[1-6] --- a: [1, 2]
[2-6]   b:
[3-5]     - c:
[4]         - d
[5]       e: f
[6]     -
[6]       - 1
[8] ---
[8]   - g"
        );
    }

    /// Each format counts what a row leaves out, keys as keys and items as
    /// items, and shows a list written on one line as it stands.
    #[test]
    fn json_and_toml_count_the_keys_and_items_they_leave_out() {
        let toml = "[a.b]\nlist = [1, 2]\nlong = [\n  1,\n  2,\n]\n[c]\nd = 1\n";
        let rows = Rows::of(toml, DataFormat::Toml).unwrap();
        assert_eq!(
            rows.full,
            "\
[1-6] a:
[1-6]   b:
[2]     list: [1, 2]
[3-6]     long:
[4]       - 1
[5]       - 2
[7-8] c:
[8]   d: 1"
        );
        assert_eq!(
            rows.first(5, true),
            "\
[1-6] a:
[1-6]   b: 1 of 2 keys
[3-6]     long: 2 items
[7-8] c:
[8]   d: 1"
        );
        let json = "{\n  \"a\": {\n    \"b\": 1\n  }\n}\n";
        let rows = Rows::of(json, DataFormat::Json).unwrap();
        assert_eq!(rows.first(1, true), "[2-4] a: 1 key");
    }

    /// A huge flat file shows as many of its rows as a file shown whole may
    /// take, and counts them all.
    #[test]
    fn a_huge_flat_file_stays_short() {
        let mut keys = String::new();
        for i in 0..30_000 {
            writeln!(keys, "key{i}: {i}").unwrap();
        }
        let out = shown(&keys, u64::MAX);
        assert!(fits(&out, TOKEN_THRESHOLD), "{} bytes", out.len());
        assert!(!fits(&out, TOKEN_THRESHOLD - 20), "{} bytes", out.len());
        assert!(out.starts_with("#\n\n[1] key0: 0\n[2] key1: 1\n"), "{out}");
        let closing = out.lines().last().unwrap();
        let shown = out.lines().filter(|line| line.starts_with('[')).count();
        let left = format!("... truncated: {} entries left out. ", 30_000 - shown);
        assert!(closing.starts_with(&left), "{closing}");
    }

    #[test]
    fn the_note_names_the_lines_that_were_not_read() {
        let rows = Rows::of("a: 1\n{{- if }}\nb: 2\n", DataFormat::Yaml).unwrap();
        assert_eq!(rows.unread_note(), "\n\n> Lines that could not be read: 2");
        assert_eq!(rows.full, "[1] a: 1\n[3] b: 2");
    }

    #[test]
    fn a_file_without_entries_has_no_outline() {
        assert!(Rows::of("{\"a\": {", DataFormat::Json).is_none());
        assert!(Rows::of("# only a comment\n", DataFormat::Toml).is_none());
    }
}

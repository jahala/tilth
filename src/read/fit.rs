//! Cuts the text a read was asked for to its budget. The steps are its lines,
//! in the order asked, and the longest prefix that fits is kept, so a larger
//! budget keeps every line a smaller one kept. It reads nothing.

use std::borrow::Cow;
use std::iter::once;

use crate::fit::{bytes, counted, left_out};
use crate::types::estimate_tokens;

/// The text a read was asked for, before a budget cuts it.
pub(super) struct Text<'a> {
    /// Printed under any budget.
    pub head: String,
    /// In the order asked.
    pub blocks: Vec<Lines<'a>>,
    pub holds: Holds,
}

/// What each printed line of a [`Text`] is.
#[derive(Clone, Copy)]
pub(super) enum Holds {
    Line,
    Declaration,
}

/// Lines of the file that print together.
pub(super) struct Lines<'a> {
    /// Printed with the first line, so it carries its own blank line.
    pub heading: String,
    /// The lines as they print, each ending in a newline but maybe the last.
    pub text: Cow<'a, str>,
    /// The number each of them has in the file, ascending.
    pub numbers: Vec<u32>,
    /// The last line to read for all that follows any of them.
    pub end: u32,
}

impl<'a> Text<'a> {
    /// `text`, one run of lines, a blank line under `head`.
    pub(super) fn of(
        head: String,
        holds: Holds,
        text: Cow<'a, str>,
        numbers: Vec<u32>,
        end: u32,
    ) -> Self {
        let heading = "\n\n".to_owned();
        let lines = Lines {
            heading,
            text,
            numbers,
            end,
        };
        Self {
            head,
            blocks: vec![lines],
            holds,
        }
    }

    /// The bytes of the whole text.
    pub(super) fn len(&self) -> usize {
        let blocks = self.blocks.iter();
        let blocks: usize = blocks.map(|b| b.heading.len() + b.text.len()).sum();
        self.head.len() + blocks
    }

    pub(super) fn fits(&self, budget: u64) -> bool {
        self.len() <= bytes(budget)
    }

    pub(super) fn whole(&self) -> String {
        let mut out = String::with_capacity(self.len());
        out.push_str(&self.head);
        for block in &self.blocks {
            out.push_str(&block.heading);
            out.push_str(&block.text);
        }
        out
    }

    /// The whole text when it fits; otherwise the head, the most lines that
    /// fit, and a last line that names the lines left out and how to read
    /// them. The head and that line print however small the budget.
    pub(super) fn fit(&self, budget: u64) -> String {
        if self.fits(budget) || self.total() == 0 {
            return self.whole();
        }
        let room = bytes(budget);
        // Where the head and the first n lines end, for each n in the room.
        let mut end = 0;
        let ends: Vec<usize> = once(self.head.len())
            .chain(self.lines().map(|parts| parts.map(str::len).iter().sum()))
            .map(|len: usize| {
                end += len;
                end
            })
            .take_while(|&end| end <= room)
            .collect();
        // The closing line shrinks as ranges leave it, by more than a short
        // line adds, so the search goes down from the most lines and not by
        // halves, as `fit::prefix` would.
        let kept = (0..ends.len())
            .rev()
            .find(|&kept| ends[kept] + self.closing(kept, budget).len() <= room)
            .unwrap_or(0);
        let mut out = self.head.clone();
        out.extend(self.lines().take(kept).flatten());
        out.push_str(&self.closing(kept, budget));
        out
    }

    fn total(&self) -> usize {
        self.blocks.iter().map(|block| block.numbers.len()).sum()
    }

    /// Each line as it prints, after the heading it prints with, if any.
    fn lines(&self) -> impl Iterator<Item = [&str; 2]> {
        self.blocks.iter().flat_map(|block| {
            let headings = once(block.heading.as_str()).chain(std::iter::repeat(""));
            let lines = block.text.split_inclusive('\n');
            headings.zip(lines).map(|(heading, line)| [heading, line])
        })
    }

    /// What a text cut to its first `kept` lines ends with. A next line that
    /// a read from it on would fail to show again, being first and not shown
    /// or longer than the whole budget, needs a larger budget or is passed
    /// over.
    fn closing(&self, kept: usize, budget: u64) -> String {
        let stuck = kept == 0 || self.line_len(kept) > bytes(budget);
        self.closing_with(kept, budget, stuck.then(|| self.needs(kept)))
    }

    /// The [`closing`](Self::closing) that says what budget the next line
    /// needs, if any.
    fn closing_with(&self, kept: usize, budget: u64, need: Option<u64>) -> String {
        let rest = self.rest(kept);
        let next = rest.first().map_or(0, |&(line, _)| line);
        let count = self.total() - kept;
        let what = match self.holds {
            Holds::Line => counted([(count, ("line", "lines"))]),
            Holds::Declaration => {
                let count = counted([(count, ("declaration", "declarations"))]);
                format!("{count} from line {next} on")
            }
        };
        let how = match (need, self.holds) {
            (None, Holds::Line) => format!("Read on with {}.", section(&rest)),
            // A section shows the text of its lines, not their declarations.
            (None, Holds::Declaration) => format!("Raise budget, or read {}.", section(&rest)),
            (Some(need), _) => match self.rest(kept + 1).as_slice() {
                [] => format!("Line {next} needs a budget of {need}."),
                after => format!(
                    "Line {next} needs a budget of {need}; read on after it with {}.",
                    section(after)
                ),
            },
        };
        let gap = if kept == 0 { "\n\n" } else { "\n" };
        format!("{gap}{}", left_out(&what, budget, &how))
    }

    /// A budget in which a read from the line after the first `kept` on
    /// shows that line, whatever follows it. The closing line is measured
    /// with its numbers at their widest, which leaves room for the longer
    /// header and the line numbers of a `section` read.
    fn needs(&self, kept: usize) -> u64 {
        let closing = self.closing_with(kept + 1, u64::MAX, Some(u64::MAX));
        estimate_tokens((self.head.len() + self.line_len(kept) + closing.len()) as u64)
    }

    /// The bytes the line after the first `kept` prints in.
    fn line_len(&self, kept: usize) -> usize {
        let line = self.lines().nth(kept);
        line.map_or(0, |parts| parts.map(str::len).iter().sum())
    }

    /// The lines of the file to read for what the first `kept` leave out:
    /// the rest of the block they end in, and each block after it.
    fn rest(&self, mut kept: usize) -> Vec<(u32, u32)> {
        let mut rest = Vec::new();
        for block in &self.blocks {
            match block.numbers.get(kept) {
                Some(&from) => {
                    rest.push((from, block.end));
                    kept = 0;
                }
                None => kept -= block.numbers.len(),
            }
        }
        rest
    }
}

/// `ranges` as the argument that reads them, at either door.
fn section(ranges: &[(u32, u32)]) -> String {
    let ranges: Vec<String> = ranges
        .iter()
        .map(|(start, end)| {
            if start == end {
                format!("\"{start}\"")
            } else {
                format!("\"{start}-{end}\"")
            }
        })
        .collect();
    match ranges.as_slice() {
        [range] => format!("section {range}"),
        ranges => format!("sections [{}]", ranges.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::path::{Path, PathBuf};

    use super::super::{read, Related, Request, Show, View};
    use super::{bytes, Holds, Lines, Text};
    use crate::fit::fits;
    use tilth_core::cache::OutlineCache;

    /// Reads of one file, of `lines` lines.
    struct File {
        path: PathBuf,
        lines: u32,
        cache: OutlineCache,
        _dir: tempfile::TempDir,
    }

    /// What a cut text says of the lines it does not show.
    #[derive(Debug, Default)]
    struct Left {
        /// The next line and the budget it needs.
        needs: Option<(u32, u64)>,
        /// The ranges to read after it, or from the next line on.
        ranges: Vec<(u32, u32)>,
    }

    impl Left {
        /// What the last line of `out` says.
        fn of(out: &str) -> Self {
            let last = out.lines().last().unwrap();
            let Some((_, how)) = last.split_once(" left out (budget: ") else {
                return Self::default();
            };
            let needs = how.split_once("Line ").map(|(_, line)| {
                let (line, need) = line.split_once(" needs a budget of ").unwrap();
                let digits = need.find([';', '.']).unwrap();
                (line.parse().unwrap(), need[..digits].parse().unwrap())
            });
            let argument = |name: &str| how.split_once(name)?.1.strip_suffix('.');
            let one = argument("section ").map(|range| serde_json::from_str(range).unwrap());
            let several = argument("sections ").map(|list| serde_json::from_str(list).unwrap());
            let ranges: Vec<String> = several.unwrap_or_else(|| Vec::from_iter(one));
            assert!(ranges.len() <= 20, "one call reads 20 ranges: {last}");
            let ranges = ranges.iter().map(|range| {
                let (from, to) = range.split_once('-').unwrap_or((range, range));
                (from.parse().unwrap(), to.parse().unwrap())
            });
            let ranges = ranges.collect();
            Self { needs, ranges }
        }

        /// The lines it names, in order.
        fn lines(&self) -> Vec<u32> {
            let next = self.needs.iter().map(|&(line, _)| line);
            next.chain(every_line(&self.ranges)).collect()
        }
    }

    impl File {
        /// A file of `lines` lines that each hold their number, as `@7@`:
        /// every tenth a comment, every other a function. Line `n` is padded
        /// with `pad(n)` characters.
        fn new(lines: u32, pad: impl Fn(u32) -> usize) -> Self {
            let mut text = String::new();
            for n in 1..=lines {
                let pad = "x".repeat(pad(n));
                if is_comment(n) {
                    writeln!(text, "// @{n}@ {pad}").unwrap();
                } else {
                    writeln!(text, "fn f{n}() {{ \"@{n}@ {pad}\"; }}").unwrap();
                }
            }
            Self::of(&text, lines)
        }

        fn of(text: &str, lines: u32) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a.rs");
            std::fs::write(&path, text).unwrap();
            Self {
                path,
                lines,
                cache: OutlineCache::new(),
                _dir: dir,
            }
        }

        /// The file as `show` asks for it, within `budget`.
        fn read(&self, show: Show, budget: u64) -> String {
            let path = self.path.clone();
            let budget = Some(budget);
            read(&Request::One { path, show, budget }, &self.cache).unwrap()
        }

        /// The lines of the file that `ask` asks for, in order.
        fn asked(&self, ask: &Ask) -> Vec<u32> {
            match ask {
                Ask::Lines(ranges, _) => every_line(ranges),
                Ask::Whole(view) => {
                    let mut lines = every_line(&[(1, self.lines)]);
                    lines.retain(|&n| view.shows(n));
                    lines
                }
            }
        }
    }

    /// A read whose answer is text of the file.
    #[derive(Clone, Debug)]
    enum Ask {
        /// These ranges, with hash anchors or without.
        Lines(Vec<(u32, u32)>, bool),
        Whole(Shown),
    }

    #[derive(Clone, Copy, Debug)]
    enum Shown {
        Full,
        Anchored,
        Stripped,
        Signature,
    }

    impl Shown {
        fn shows(self, line: u32) -> bool {
            matches!(self, Self::Full | Self::Anchored) || !is_comment(line)
        }
    }

    impl Ask {
        fn show(&self) -> Show {
            let (ranges, anchors) = match self {
                Self::Lines(ranges, anchors) => (ranges, *anchors),
                Self::Whole(view) => {
                    let full = |anchors| View::Full {
                        cap: u64::MAX,
                        anchors,
                    };
                    let view = match view {
                        Shown::Full => full(false),
                        Shown::Anchored => full(true),
                        Shown::Stripped => View::Stripped,
                        Shown::Signature => View::Signature,
                    };
                    let related = Related::Off;
                    return Show::View { view, related };
                }
            };
            let ranges: Vec<String> = ranges.iter().map(|(a, b)| format!("{a}-{b}")).collect();
            match <[String; 1]>::try_from(ranges) {
                Ok([range]) => Show::Section { range, anchors },
                Err(ranges) => Show::Sections { ranges, anchors },
            }
        }

        /// Every kind of text a read is asked for, of a file of `lines`
        /// lines: ranges alone, several, out of order and overlapping, the
        /// most one call takes, and each view.
        fn every(lines: u32) -> Vec<Self> {
            let twenty = (0..20).map(|i| (1 + i * 3, 2 + i * 3)).collect();
            vec![
                Self::Lines(vec![(2, lines)], false),
                Self::Lines(vec![(1, 40), (45, 46), (50, lines)], false),
                Self::Lines(vec![(50, 52), (1, 30), (20, lines)], true),
                Self::Lines(twenty, false),
                Self::Whole(Shown::Full),
                Self::Whole(Shown::Anchored),
                Self::Whole(Shown::Stripped),
                Self::Whole(Shown::Signature),
            ]
        }
    }

    fn is_comment(line: u32) -> bool {
        line.is_multiple_of(10)
    }

    fn uneven(line: u32) -> usize {
        line as usize * 7 % 60
    }

    fn every_line(ranges: &[(u32, u32)]) -> Vec<u32> {
        ranges.iter().flat_map(|&(from, to)| from..=to).collect()
    }

    /// The numbers of the lines `out` shows, in print order.
    fn shown(out: &str) -> Vec<u32> {
        out.lines()
            .filter_map(|line| line.split('@').nth(1)?.parse().ok())
            .collect()
    }

    /// At every budget up to past the whole text: the answer fits, or shows
    /// no line and is the header and one line; it shows what a smaller
    /// budget showed; and the lines it shows, then the lines it names, are
    /// the lines asked for.
    #[test]
    fn at_every_budget_the_lines_shown_and_named_are_the_lines_asked_for() {
        let file = File::new(62, uneven);
        for ask in Ask::every(file.lines) {
            let asked = file.asked(&ask);
            let mut before = Vec::new();
            for budget in 1.. {
                let out = file.read(ask.show(), budget);
                let context = || format!("{ask:?} in {budget}:\n{out}");
                let lines = shown(&out);
                if !fits(&out, budget) {
                    let printed = out.lines().filter(|line| !line.is_empty());
                    let head = match ask {
                        Ask::Whole(Shown::Stripped) => 2,
                        _ => 1,
                    };
                    assert_eq!(printed.count(), head + 1, "{}", context());
                    assert!(lines.is_empty(), "{}", context());
                }
                assert!(lines.starts_with(&before), "{}", context());
                let mut both = lines.clone();
                both.extend(Left::of(&out).lines());
                if let Ask::Whole(view) = ask {
                    both.retain(|&n| view.shows(n));
                }
                assert_eq!(both, asked, "{}", context());
                if lines == asked {
                    break;
                }
                before = lines;
            }
        }
    }

    /// Reads what each answer names, until one names nothing. A line that
    /// needs a larger budget is read alone in it.
    fn read_on(file: &File, ask: &Ask, budget: u64) -> Vec<u32> {
        let mut lines = Vec::new();
        let mut next = Some(ask.clone());
        while let Some(ask) = next {
            let out = file.read(ask.show(), budget);
            let left = Left::of(&out);
            let mut read = shown(&out);
            if let Some((line, need)) = left.needs {
                assert!(need > budget, "{ask:?} in {budget}:\n{out}");
                let alone = file.read(Ask::Lines(vec![(line, line)], false).show(), need);
                assert_eq!(shown(&alone), [line], "{alone}");
                read.push(line);
            }
            assert!(!read.is_empty(), "{ask:?} in {budget}:\n{out}");
            lines.extend(read);
            next = (!left.ranges.is_empty()).then_some(Ask::Lines(left.ranges, false));
        }
        lines
    }

    /// Reading what each answer names ends with every line asked for read
    /// once: lines longer than the budget, first, in the middle and last,
    /// send no read back to the call that failed.
    #[test]
    fn reading_what_is_named_reads_every_line_once() {
        let minified = |n| {
            if [1, 2, 33, 62].contains(&n) {
                5_000
            } else {
                5
            }
        };
        let pads: [fn(u32) -> usize; 2] = [uneven, minified];
        for file in pads.map(|pad| File::new(62, pad)) {
            for ask in Ask::every(file.lines) {
                for budget in [20, 120, 200, 400, 1_000, 4_000] {
                    let mut lines = read_on(&file, &ask, budget);
                    if let Ask::Whole(view) = ask {
                        lines.retain(|&n| view.shows(n));
                    }
                    assert_eq!(lines, file.asked(&ask), "{ask:?} in {budget}");
                }
            }
        }
    }

    /// A file of one line without a newline, longer than the budget: the
    /// answer says what budget shows it, and that budget does.
    #[test]
    fn a_file_of_one_long_line_says_what_budget_shows_it() {
        let file = File::of(&format!("let a = \"@1@{}\";", "x".repeat(9_000)), 1);
        for ask in [
            Ask::Whole(Shown::Full),
            Ask::Whole(Shown::Stripped),
            Ask::Whole(Shown::Signature),
            Ask::Lines(vec![(1, 1)], false),
        ] {
            let out = file.read(ask.show(), 300);
            let left = Left::of(&out);
            let (line, need) = left.needs.unwrap();
            assert_eq!((line, left.ranges.len()), (1, 0), "{out}");
            assert_eq!(shown(&file.read(ask.show(), need)), [1], "{out}");
        }
    }

    /// No longer prefix fits than the one kept, where a longer one can print
    /// shorter: each of 19 empty lines takes its range out of the closing
    /// line.
    #[test]
    fn the_longest_prefix_that_fits_is_kept() {
        let block = |from: u32, lines: u32, line: &str| Lines {
            heading: "\n".to_owned(),
            text: line.repeat(lines as usize).into(),
            numbers: (from..from + lines).collect(),
            end: from + lines - 1,
        };
        let mut blocks: Vec<Lines> = (1..20).map(|i| block(i * 100, 1, "\n")).collect();
        blocks.push(block(2_000, 30, "a line of the last range\n"));
        let text = Text {
            head: "# a".to_owned(),
            blocks,
            holds: Holds::Line,
        };
        let len = |kept: usize, budget| {
            let lines: usize = text.lines().take(kept).flatten().map(str::len).sum();
            text.head.len() + lines + text.closing(kept, budget).len()
        };
        let whole = crate::types::estimate_tokens(text.len() as u64);
        let mut shrank = false;
        for budget in 1..whole {
            let longest = (0..text.total()).rfind(|&kept| len(kept, budget) <= bytes(budget));
            let kept = longest.unwrap_or(0);
            shrank |= kept > 0 && len(0, budget) > bytes(budget);
            let out = text.fit(budget);
            assert_eq!(out.len(), len(kept, budget), "{budget}: {out}");
        }
        assert!(shrank, "a longer prefix fits where the empty one does not");
    }

    /// The hint under a full read prints only where the whole text and the
    /// hint fit, so a cut text ends with the lines it leaves out.
    #[test]
    fn a_hint_never_takes_the_room_of_a_line() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("b.js"), "export const b = 1;\n").unwrap();
        let path = dir.path().join("a.js");
        let text = format!("import {{ b }} from \"./b\";\n{}", "b();\n".repeat(6_000));
        std::fs::write(&path, &text).unwrap();
        let answer = |path: &Path, budget| {
            let view = View::Full {
                cap: u64::MAX,
                anchors: false,
            };
            let related = Related::Fitted;
            let path = path.to_path_buf();
            let show = Show::View { view, related };
            read(&Request::One { path, show, budget }, &OutlineCache::new()).unwrap()
        };
        let whole = answer(&path, None);
        let (without, _) = whole.split_once("\n\n> Related: ").unwrap();
        let tokens = |text: &str| crate::types::estimate_tokens(text.len() as u64);
        assert_eq!(answer(&path, Some(tokens(&whole))), whole);
        assert_eq!(answer(&path, Some(tokens(&whole) - 1)), without);
        let cut = answer(&path, Some(tokens(without) - 1));
        assert!(cut.ends_with("-6001\"."), "{}", &cut[cut.len() - 200..]);
    }
}

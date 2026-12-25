//! What a budget keeps of files, ranges and listings, and that what is named
//! as left out can be read.

use std::fmt::Write as _;
use std::iter::once;
use std::path::PathBuf;

use super::super::tests::{print_within, read_ranges, read_ranges_with_budget, read_whole};
use super::super::{Answer, Related, Request, Show, View, answer, print, read};
use super::{Holds, Lines, Room, Text, bytes};
use crate::fit::fits;
use crate::types::estimate_tokens;
use tilth_core::LineRange;
use tilth_core::program::cache::OutlineCache;
use tilth_core::program::shown;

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
    /// The budget that cut it.
    budget: u64,
    /// The next line and the budget it needs.
    needs: Option<(u32, u64)>,
    /// The ranges to read after it, or from the next line on.
    ranges: Vec<LineRange>,
}

impl Left {
    /// What the last line of `out` says.
    fn of(out: &str) -> Self {
        let last = out.lines().last().unwrap();
        let Some((_, how)) = last.split_once(" left out (budget: ") else {
            return Self::default();
        };
        let (budget, _) = how.split_once(')').unwrap();
        let budget = budget.parse().unwrap();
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
            lines(from.parse().unwrap(), to.parse().unwrap())
        });
        let ranges = ranges.collect();
        Self {
            budget,
            needs,
            ranges,
        }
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
        let file = Self::missing();
        std::fs::write(&file.path, text).unwrap();
        Self { lines, ..file }
    }

    /// A path that names no file.
    fn missing() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        let lines = 0;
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
                let mut lines = every_line(&[lines(1, self.lines)]);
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
    Lines(Vec<LineRange>, bool),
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
    const ALL: [Self; 4] = [Self::Full, Self::Anchored, Self::Stripped, Self::Signature];

    fn view(self) -> View {
        let full = |anchors| View::Full {
            cap: u64::MAX,
            anchors,
        };
        match self {
            Self::Full => full(false),
            Self::Anchored => full(true),
            Self::Stripped => View::Stripped,
            Self::Signature => View::Signature,
        }
    }

    fn shows(self, line: u32) -> bool {
        matches!(self, Self::Full | Self::Anchored) || !is_comment(line)
    }
}

impl Ask {
    fn show(&self) -> Show {
        let (ranges, anchors) = match self {
            Self::Lines(ranges, anchors) => (ranges, *anchors),
            Self::Whole(view) => {
                let view = view.view();
                let related = Related::Off;
                return Show::View { view, related };
            }
        };
        let text = |range: &LineRange| format!("{}-{}", range.first(), range.last());
        let ranges: Vec<String> = ranges.iter().map(text).collect();
        match <[String; 1]>::try_from(ranges) {
            Ok([range]) => Show::Section { range, anchors },
            Err(ranges) => Show::Sections { ranges, anchors },
        }
    }

    /// Every kind of text a read is asked for, of a file of `last`
    /// lines: ranges alone, several, out of order and overlapping, the
    /// most one call takes, and each view.
    fn every(last: u32) -> Vec<Self> {
        let twenty = (0..20).map(|i| lines(1 + i * 3, 2 + i * 3)).collect();
        vec![
            Self::Lines(vec![lines(2, last)], false),
            Self::Lines(vec![lines(1, 40), lines(45, 46), lines(50, last)], false),
            Self::Lines(vec![lines(50, 52), lines(1, 30), lines(20, last)], true),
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

fn lines(first: u32, last: u32) -> LineRange {
    LineRange::new(first, last).unwrap()
}

fn every_line(ranges: &[LineRange]) -> Vec<u32> {
    ranges.iter().flat_map(|range| range.numbers()).collect()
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
            let left = Left::of(&out).lines();
            let mut both = [lines.as_slice(), &left].concat();
            if let Ask::Whole(view) = ask {
                both.retain(|&n| view.shows(n));
            }
            assert_eq!(both, asked, "{}", context());
            if left.is_empty() {
                assert_eq!(lines, asked, "{}", context());
                break;
            }
            before = lines;
        }
    }
}

/// The lines `out` shows of `file`, then those shown by reading in
/// `budget` what each answer names, until one names nothing. A line that
/// needs a larger budget is read alone in it.
/// `out` may show none, as a file of a batch with a small share does.
fn read_on(file: &File, mut out: String, budget: u64) -> Vec<u32> {
    let mut lines = Vec::new();
    for reads in 0.. {
        let left = Left::of(&out);
        let mut read = shown(&out);
        if let Some((line, need)) = left.needs {
            assert!(need > left.budget, "{budget}:\n{out}");
            let alone = file.read(Ask::Lines(vec![LineRange::one(line)], false).show(), need);
            assert_eq!(shown(&alone), [line], "{alone}");
            read.push(line);
        }
        assert!(reads == 0 || !read.is_empty(), "{budget}:\n{out}");
        lines.extend(read);
        if left.ranges.is_empty() {
            break;
        }
        out = file.read(Ask::Lines(left.ranges, false).show(), budget);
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
                let mut lines = read_on(&file, file.read(ask.show(), budget), budget);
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
        Ask::Lines(vec![LineRange::one(1)], false),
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
        text.head.len() + lines + text.closing(kept, budget, "").len()
    };
    let whole = crate::types::estimate_tokens(text.len() as u64);
    let mut shrank = false;
    for budget in 1..whole {
        let longest = (0..text.total()).rfind(|&kept| len(kept, budget) <= bytes(budget));
        let kept = longest.unwrap_or(0);
        shrank |= kept > 0 && len(0, budget) > bytes(budget);
        let out = text.cut(Room::whole(budget), "");
        assert_eq!(out.len(), len(kept, budget), "{budget}: {out}");
    }
    assert!(shrank, "a longer prefix fits where the empty one does not");
}

/// The hint under the text of a file, read in full or for want of an
/// outline, prints only where the whole text and the hint fit, so a cut
/// text ends with the lines it leaves out, and the imports are not looked
/// up for it.
#[test]
fn a_hint_never_takes_the_room_of_a_line() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("b.js"), "export const b = 1;\n").unwrap();
    let path = dir.path().join("a.js");
    let text = format!("import {{ b }} from \"./b\";\n{}", "b();\n".repeat(6_000));
    std::fs::write(&path, &text).unwrap();
    // What a read prints, and how many imports it looked up.
    let read = |view, budget| {
        let related = Related::AsRead;
        let path = path.clone();
        let show = Show::View { view, related };
        let request = Request::One { path, show, budget };
        let answer = answer(&request, &OutlineCache::new()).unwrap();
        let Answer::One { units, .. } = &answer else {
            unreachable!("one file was asked for");
        };
        (print(&answer), units.len())
    };
    let anchors = false;
    let cap = u64::MAX;
    for view in [View::Full { cap, anchors }, View::Auto { anchors }] {
        let (whole, _) = read(view, None);
        let (without, _) = whole.split_once("\n\n> Related: ").unwrap();
        let tokens = |text: &str| crate::types::estimate_tokens(text.len() as u64);
        assert_eq!(read(view, Some(tokens(&whole))), (whole.clone(), 1));
        assert_eq!(read(view, Some(tokens(&whole) - 1)).0, without);
        let (cut, imports) = read(view, Some(tokens(without) - 1));
        assert!(cut.ends_with("-6001\"."), "{}", &cut[cut.len() - 200..]);
        assert_eq!(imports, 0, "a hint that cannot print is not worked out");
    }
}

/// `count` files: a missing one, one with a line longer than most
/// budgets, a binary, an empty one, and others of uneven sizes.
fn files(count: usize) -> Vec<File> {
    let long = |n| if n == 3 { 1_500 } else { 5 };
    let kinds = [
        || File::new(9, uneven),
        File::missing,
        || File::of("\0", 0),
        || File::of("", 0),
    ];
    let kinds = kinds.into_iter().map(|file| file());
    let more = (0..).map(|n| File::new(3 + n % 8, uneven));
    once(File::new(6, long))
        .chain(kinds)
        .chain(more)
        .take(count)
        .collect()
}

fn batch(files: &[&File], view: View, budget: Option<u64>) -> Request {
    Request::Batch {
        paths: files.iter().map(|file| file.path.clone()).collect(),
        view,
        budget,
        deadline: None,
    }
}

/// The part of `out` on each of the first of `files`, and how many of
/// the others its last line names, in order.
fn parts<'a>(out: &'a str, files: &[&File]) -> (Vec<&'a str>, usize) {
    let header = |file: &&File| format!("# {}", shown::path(&file.path));
    let starts = files.iter().map_while(|file| out.find(&header(file)));
    let mut starts: Vec<usize> = starts.collect();
    let shown = starts.len();
    let last = out.rfind('\n').map_or(0, |at| at + 1);
    let paths = files[shown..].iter();
    let paths: Vec<String> = paths.map(|f| shown::path(&f.path).to_string()).collect();
    let named = paths.iter().take_while(|path| {
        let quoted = format!("\"{path}\"");
        out[last..].contains(&quoted)
    });
    let named = named.count();
    starts.push(if named > 0 { last } else { out.len() });
    let parts = starts.windows(2).map(|at| out[at[0]..at[1]].trim_end());
    (parts.collect(), named)
}

/// The functions a view that is an outline or the whole file shows.
fn functions(out: &str) -> Vec<u32> {
    let names = out.lines().filter_map(|line| line.split_once("fn f"));
    let digits = |name: &str| {
        name.split(|c: char| !c.is_ascii_digit())
            .next()?
            .parse()
            .ok()
    };
    let mut functions: Vec<u32> = names.filter_map(|(_, name)| digits(name)).collect();
    // An outline at full detail names each again in its signature.
    functions.dedup();
    functions
}

/// At every budget up to the whole batch: every file asked for is shown
/// or named; the answer fits, or is the floor of the first file and the
/// names of the others; and it shows the files a smaller budget showed,
/// and the lines or entries of each.
#[test]
fn at_every_budget_a_batch_shows_or_names_every_file() {
    let auto = View::Auto { anchors: false };
    let views = Shown::ALL.map(Shown::view).into_iter().chain([auto]);
    let files = files(20);
    for view in views {
        for count in [2, 5, 20] {
            let files: Vec<&File> = files[..count].iter().collect();
            let request = batch(&files, view, Some(1));
            let mut answer = answer(&request, &OutlineCache::new()).unwrap();
            let whole = print_within(&mut answer, None);
            let mut before = vec![Vec::new()];
            // Every budget takes seconds for the 20, so some of them, and
            // those where the budget each file names gains a digit.
            let tried = |budget: &u64| {
                count < 20 || budget % 7 == 1 || [99, 100, 999, 1_000].contains(budget)
            };
            for budget in (1..).filter(tried) {
                let out = print_within(&mut answer, Some(budget));
                let (parts, named) = parts(&out, &files);
                assert_eq!(parts.len() + named, count, "{budget}:\n{out}");
                let lines = |part: &&str| {
                    if view == auto {
                        functions(part)
                    } else {
                        shown(part)
                    }
                };
                let lines: Vec<Vec<u32>> = parts.iter().map(lines).collect();
                if !fits(&out, budget) {
                    let floor = lines.len() == 1 && lines[0].is_empty();
                    assert!(floor, "{budget}:\n{out}");
                }
                assert!(lines.len() >= before.len(), "{budget}:\n{out}");
                for (now, before) in lines.iter().zip(&before) {
                    assert!(now.starts_with(before), "{budget}:\n{out}");
                }
                if out == whole {
                    break;
                }
                assert!(!fits(&whole, budget), "{budget}:\n{out}");
                before = lines;
            }
        }
    }
}

/// Reading what a batch names, the rest of a file by its lines and the
/// files left out by the next batch, reads every line of every file once.
#[test]
fn reading_what_a_batch_names_reads_every_line_of_every_file_once() {
    let files = files(20);
    for view in Shown::ALL {
        for budget in [20, 120, 400, 1_000, 4_000] {
            let mut rest: Vec<&File> = files.iter().collect();
            while !rest.is_empty() {
                let request = batch(&rest, view.view(), Some(budget));
                let out = read(&request, &OutlineCache::new()).unwrap();
                let (parts, named) = parts(&out, &rest);
                assert_eq!(parts.len() + named, rest.len(), "{budget}:\n{out}");
                let read: Vec<&File> = rest.drain(..parts.len()).collect();
                assert!(!read.is_empty(), "{budget}:\n{out}");
                let with_lines = parts.iter().zip(read).filter(|(_, file)| file.lines > 0);
                for (part, file) in with_lines {
                    let mut lines = read_on(file, (*part).to_owned(), budget);
                    lines.retain(|&n| view.shows(n));
                    assert_eq!(lines, file.asked(&Ask::Whole(view)), "{budget}:\n{out}");
                }
            }
        }
    }
}

/// A batch shares its budget evenly: each file it cuts shows at least what
/// a read of it alone shows in the room the largest of them takes, less
/// that of its name. The last line under lines of a file names that file,
/// and the budget of the call.
#[test]
fn a_batch_shares_its_budget_evenly_among_the_files_it_cuts() {
    let files = files(8);
    let files: Vec<&File> = files.iter().collect();
    let tokens = |text: &str| estimate_tokens(text.len() as u64);
    let mut compared = 0;
    for view in Shown::ALL {
        for budget in (500..1_500).step_by(3) {
            let request = batch(&files, view.view(), Some(budget));
            let out = read(&request, &OutlineCache::new()).unwrap();
            let left_out = format!(" left out (budget: {budget}). ");
            let is_cut = |part: &str| part.lines().last().is_some_and(|l| l.contains(&left_out));
            let (parts, _) = parts(&out, &files);
            let cut = parts.iter().zip(&files);
            let cut: Vec<_> = cut.filter(|(part, _)| is_cut(part)).collect();
            let largest = cut.iter().map(|(part, _)| tokens(part)).max();
            for (part, file) in cut {
                let of = format!(" of {}", shown::path(&file.path));
                let lines = shown(part);
                let last = part.lines().last().unwrap();
                let names_it = last.contains(&of);
                assert_eq!(names_it, !lines.is_empty(), "{budget}:\n{out}");
                // One token for the digits of the budget each names.
                let room = largest.unwrap() - tokens(&of) - 1;
                let alone = file.read(Ask::Whole(view).show(), room);
                assert!(lines.starts_with(&shown(&alone)), "{budget}:\n{out}");
                compared += 1;
            }
        }
    }
    assert!(compared > 100, "{compared}");
}

/// At every budget an outline shows what it shows without a hint, and the
/// hint prints exactly where it fits under that.
#[test]
fn a_hint_never_takes_the_room_of_an_entry() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("b.js"), "export const b = 1;\n").unwrap();
    let path = dir.path().join("a.js");
    let function = |i| {
        let body = format!("  b(\"{}\");\n", "x".repeat(8_000));
        format!("/** Runs {i}. */\nexport function run{i}(a, b) {{\n{body}}}\n")
    };
    let functions: String = (0..4).map(function).collect();
    std::fs::write(&path, format!("import {{ b }} from \"./b\";\n{functions}")).unwrap();
    let cache = OutlineCache::new();
    let request = |related, budget| {
        let path = path.clone();
        let view = View::Auto { anchors: false };
        let show = Show::View { view, related };
        Request::One { path, show, budget }
    };
    let text = |related, budget| read(&request(related, budget), &cache).unwrap();
    for relative in [false, true] {
        let hint = || {
            if relative {
                Related::RelativeTo(dir.path().to_path_buf())
            } else {
                Related::AsRead
            }
        };
        let whole = text(hint(), None);
        let (_, line) = whole.split_once("\n\n> Related: ").unwrap();
        for budget in 1.. {
            let out = text(hint(), Some(budget));
            let without = text(Related::Off, Some(budget));
            let with = format!("{without}\n\n> Related: {line}");
            let expected = if fits(&with, budget) { with } else { without };
            assert_eq!(out, expected, "{budget}");
            if out == whole {
                break;
            }
        }
    }
}

#[test]
fn a_range_list_that_fits_prints_whole() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.txt");
    std::fs::write(&path, "alpha\nbeta\ngamma\ndelta\nepsilon\nzeta\n").unwrap();
    let plain = read_ranges(&path, &["1-2", "5-6"], false).unwrap();
    let budgeted = read_ranges_with_budget(&path, &["1-2", "5-6"], false, 100_000).unwrap();
    assert_eq!(plain, budgeted);
}

#[test]
fn a_cut_range_list_names_each_range_it_does_not_show() {
    use std::fmt::Write as _;
    let big_line = "x".repeat(200);
    let body = (0..30).fold(String::new(), |mut s, _| {
        let _ = writeln!(s, "{big_line}");
        s
    });
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.txt");
    std::fs::write(&path, &body).unwrap();
    let budget = 240u64;
    let out = read_ranges_with_budget(&path, &["1-3", "10-12", "20-22"], false, budget).unwrap();

    assert!(out.contains("─── lines 1-3 ───"), "first marker: {out}");
    assert!(out.contains(&format!("3  {big_line}\n")), "{out}");
    assert!(
        out.ends_with("Read on with sections [\"10-12\", \"20-22\"]."),
        "{out}"
    );
    assert!(
        estimate_tokens(out.len() as u64) <= budget,
        "output {} tokens > budget {budget}: {out}",
        estimate_tokens(out.len() as u64)
    );
}

#[test]
fn a_cut_range_names_the_rest_of_it() {
    use std::fmt::Write as _;
    let body = (0..200).fold(String::new(), |mut s, i| {
        let _ = writeln!(s, "line-{i}-padding-padding-padding");
        s
    });
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.txt");
    std::fs::write(&path, &body).unwrap();
    let budget = 100u64;
    let out = read_ranges_with_budget(&path, &["1-150"], false, budget).unwrap();
    assert!(out.contains("\n  1  line-0-"), "{out}");
    let next = 1 + out.lines().filter(|l| l.contains("  line-")).count();
    assert!(
        out.ends_with(&format!("Read on with section \"{next}-150\".")),
        "{out}"
    );
    assert!(
        estimate_tokens(out.len() as u64) <= budget,
        "output {} tokens > budget {budget}: {out}",
        estimate_tokens(out.len() as u64)
    );
}

#[test]
fn a_cut_range_list_keeps_the_order_asked() {
    use std::fmt::Write as _;
    let big_line = "y".repeat(200);
    let body = (0..30).fold(String::new(), |mut s, _| {
        let _ = writeln!(s, "{big_line}");
        s
    });
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.txt");
    std::fs::write(&path, &body).unwrap();
    let budget = 240u64;
    let out = read_ranges_with_budget(&path, &["20-22", "1-3", "10-12"], false, budget).unwrap();
    assert!(out.contains(&format!("22  {big_line}\n")), "{out}");
    assert!(
        out.ends_with("Read on with sections [\"1-3\", \"10-12\"]."),
        "{out}"
    );
    assert!(
        estimate_tokens(out.len() as u64) <= budget,
        "output {} tokens > budget {budget}: {out}",
        estimate_tokens(out.len() as u64)
    );
}

#[test]
fn a_cut_range_list_fits_its_budget() {
    use std::fmt::Write as _;
    let big_line = "z".repeat(50);
    let body = (0..30).fold(String::new(), |mut s, _| {
        let _ = writeln!(s, "{big_line}");
        s
    });
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.txt");
    std::fs::write(&path, &body).unwrap();
    let budget = 80u64;
    let out = read_ranges_with_budget(&path, &["1-3", "10-12", "20-22"], false, budget).unwrap();
    assert!(
        estimate_tokens(out.len() as u64) <= budget,
        "output {} tokens > budget {budget}: {out}",
        estimate_tokens(out.len() as u64)
    );
}

/// A folder of more entries than the budget holds lists the first of
/// them and counts the rest.
#[test]
fn a_long_listing_is_cut_by_whole_entries_and_counts_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..300 {
        std::fs::write(dir.path().join(format!("entry_{i}.txt")), "").unwrap();
    }
    let list = |budget| {
        let auto = View::Auto { anchors: false };
        read_whole(dir.path(), auto, budget, &OutlineCache::new()).unwrap()
    };
    let whole = list(None);
    let mut before = 0;
    for budget in (1..).step_by(7) {
        let out = list(Some(budget));
        if out == whole {
            break;
        }
        let last = out.lines().last().unwrap();
        let left = last.strip_prefix("... truncated: ").expect(last);
        let left: usize = left.split(' ').next().unwrap().parse().unwrap();
        let shown = out
            .lines()
            .filter(|line| line.starts_with("  entry_"))
            .count();
        assert_eq!(shown + left, 300, "{out}");
        assert!(shown >= before, "{out}");
        assert!(shown == 0 || crate::fit::fits(&out, budget), "{out}");
        before = shown;
    }
    assert!(before > 250, "{before}");
}

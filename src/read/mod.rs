mod answer;
pub(crate) mod ends;
mod file;
mod fit;
mod headings;
mod open;
pub mod outline;
mod print;
mod related;
mod sections;
mod size;
mod stream;
mod views;

use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::error::Error;
pub(crate) use answer::{Answer, Related};
use answer::{Batch, Body, FileAnswer};
use file::answer_file;
use related::related_units;
use sections::{answer_ranges, answer_section};
use tilth_core::program::cache::OutlineCache;

/// One read, as both doors ask it.
pub(crate) enum Request {
    /// One file, shown as `show` says.
    One {
        path: PathBuf,
        show: Show,
        /// Tokens the response may take; `None` prints it whole.
        budget: Option<u64>,
    },
    /// Up to 20 files in one `view`, which share `budget` fairly.
    Batch {
        paths: Vec<PathBuf>,
        view: View,
        budget: Option<u64>,
        /// When to stop reading further files, read from the clock by the door.
        deadline: Option<Instant>,
    },
}

/// What a read of one file shows.
pub(crate) enum Show {
    /// The whole file, and the "Related:" hint where it fits under what the
    /// view shows.
    View { view: View, related: Related },
    /// One line range or heading, whatever its size: its first lines that
    /// fit the budget.
    /// `anchors` prefixes each line with its hash anchor, for `tilth_write`.
    Section { range: String, anchors: bool },
    /// Up to 20 line ranges or headings, sharing the budget in the order given.
    Sections { ranges: Vec<String>, anchors: bool },
}

/// How a read shows a whole file.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum View {
    /// The whole file when it is small or fits, else its outline. `anchors`
    /// prefixes each line of the whole file with its hash anchor.
    Auto { anchors: bool },
    /// The whole file when it is at most `cap` bytes, else its outline under
    /// a banner.
    Full { cap: u64, anchors: bool },
    /// A code file's declaration lines, with hash anchors.
    Signature,
    /// A code file without plain comments, debug logs and extra blank lines.
    Stripped,
}

/// The text that answers `request`, cut to its budget: [`answer`], then
/// [`print`].
pub(crate) fn read(request: &Request, cache: &OutlineCache) -> Result<String, Error> {
    answer(request, cache).map(|answer| print(&answer))
}

/// Answer `request`. Every read of the disk happens here, each file once;
/// none happens in [`print`].
pub(crate) fn answer<'r>(request: &'r Request, cache: &OutlineCache) -> Result<Answer<'r>, Error> {
    match request {
        Request::One { path, show, budget } => answer_one(path, show, *budget, cache),
        Request::Batch {
            paths,
            view,
            budget,
            deadline,
        } => Ok(Answer::Batch {
            batch: answer_batch(paths, *view, *budget, *deadline, cache),
            budget: *budget,
        }),
    }
}

/// The text of `answer`, cut to its budget.
pub(crate) fn print(answer: &Answer) -> String {
    match answer {
        Answer::One {
            file,
            units,
            related,
            budget,
        } => print::one(file, units, related, *budget),
        Answer::Batch { batch, budget } => print::batch(batch, *budget),
    }
}

/// Read one file once, into what `show` needs to print in `budget`.
fn answer_one<'r>(
    path: &Path,
    show: &'r Show,
    budget: Option<u64>,
    cache: &OutlineCache,
) -> Result<Answer<'r>, Error> {
    let lines = |file| Answer::One {
        file,
        units: Vec::new(),
        related: &Related::Off,
        budget,
    };
    match show {
        Show::View { view, related } => {
            let mut file = answer_view(path, *view, cache)?;
            let over = |budget| !print::fits(&file, budget);
            if file.is_small(*view) && budget.is_some_and(over) {
                file.add_outline(cache);
            }
            let room = |budget| print::takes_hint(&file, budget);
            let units = if *related != Related::Off && budget.is_none_or(room) {
                related_units(path, cache)
            } else {
                Vec::new()
            };
            Ok(Answer::One {
                file,
                units,
                related,
                budget,
            })
        }
        Show::Section { range, anchors } => answer_section(path, range, *anchors).map(lines),
        Show::Sections { ranges, anchors } => {
            let ranges: Vec<&str> = ranges.iter().map(String::as_str).collect();
            answer_ranges(path, &ranges, *anchors).map(lines)
        }
    }
}

/// Read each file of a batch once, until `deadline`, into what it needs to
/// print in any share of `budget`.
fn answer_batch(
    paths: &[PathBuf],
    view: View,
    budget: Option<u64>,
    deadline: Option<Instant>,
    cache: &OutlineCache,
) -> Batch {
    let mut files = Vec::with_capacity(paths.len());
    for path in paths {
        // The deadline is checked between files, so a single massive file can
        // still exceed it. The per-request timeout (mcp::calls) catches
        // that case.
        if deadline.is_some_and(|end| Instant::now() > end) {
            break;
        }
        files.push(answer_view(path, view, cache).map_err(|e| (path.clone(), e)));
    }
    let asked = paths.len();
    let mut batch = Batch { files, asked };
    let over = |budget| !print::batch_fits(&batch, budget);
    let small = |file: &FileAnswer| file.is_small(view);
    if batch.files.iter().flatten().any(small) && budget.is_some_and(over) {
        for file in batch.files.iter_mut().flatten() {
            file.add_outline(cache);
        }
    }
    batch
}

/// Read `path` once, into what `view` prints.
fn answer_view(path: &Path, view: View, cache: &OutlineCache) -> Result<FileAnswer, Error> {
    match view {
        View::Auto { anchors } => answer_file(path, None, anchors, cache),
        View::Full { cap, anchors } => answer_file(path, Some(cap), anchors, cache),
        View::Signature => views::signature(path, cache),
        View::Stripped => views::stripped(path, cache),
    }
}

impl FileAnswer {
    /// Whether the file shows whole in `view` for being small, so may need
    /// an outline to show where it does not fit. Only a smart view chooses.
    fn is_small(&self, view: View) -> bool {
        matches!((&self.body, view), (Body::Small { .. }, View::Auto { .. }))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::size::TOKEN_THRESHOLD;
    use super::stream::count_lines;
    use super::*;
    use crate::format;
    use crate::types::estimate_tokens;
    use std::fmt::Write as _;
    use tilth_core::program::fixtures::UNREAD_THEIRS_FIXTURE;
    use tilth_core::program::table::spec;
    use tilth_core::{FileType, Lang, LineRange, detect_file_type};

    /// `path` read whole in `view` within `budget`, through the request
    /// both doors build, with no hint.
    pub(crate) fn read_whole(
        path: &Path,
        view: View,
        budget: Option<u64>,
        cache: &OutlineCache,
    ) -> Result<String, Error> {
        let show = Show::View {
            view,
            related: Related::Off,
        };
        let path = path.to_path_buf();
        read(&Request::One { path, show, budget }, cache)
    }

    /// `answer`, made for a budget that cuts it, as it prints in `limit`.
    pub(super) fn print_within(answer: &mut Answer, limit: Option<u64>) -> String {
        let (Answer::One { budget, .. } | Answer::Batch { budget, .. }) = answer;
        *budget = limit;
        print(answer)
    }

    /// The line range or heading `range` of `path`, through the request both
    /// doors build.
    pub(super) fn read_section(
        path: &Path,
        range: &str,
        anchors: bool,
        cache: &OutlineCache,
    ) -> Result<String, Error> {
        let show = Show::Section {
            range: range.to_owned(),
            anchors,
        };
        let path = path.to_path_buf();
        read(
            &Request::One {
                path,
                show,
                budget: None,
            },
            cache,
        )
    }

    /// The line ranges `ranges` of `path`, as a `sections` read shows them.
    pub(super) fn read_ranges(
        path: &Path,
        ranges: &[&str],
        anchors: bool,
    ) -> Result<String, Error> {
        read_ranges_with_budget(path, ranges, anchors, u64::MAX)
    }

    /// [`read_ranges`] within `budget`.
    pub(super) fn read_ranges_with_budget(
        path: &Path,
        ranges: &[&str],
        anchors: bool,
        budget: u64,
    ) -> Result<String, Error> {
        let show = Show::Sections {
            ranges: ranges.iter().map(ToString::to_string).collect(),
            anchors,
        };
        let path = path.to_path_buf();
        let budget = Some(budget);
        read(&Request::One { path, show, budget }, &OutlineCache::new())
    }

    /// The full-read cap a run gets by default.
    pub(super) fn full_cap() -> u64 {
        crate::config::Config::default().full_size_cap
    }

    /// A batch the deadline stops says how far it got, word for word.
    #[test]
    fn a_batch_past_its_deadline_says_where_it_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        std::fs::write(&path, "fn one() {}\n").unwrap();
        let request = Request::Batch {
            paths: vec![path.clone(), path],
            view: View::Auto { anchors: false },
            budget: None,
            deadline: Instant::now().checked_sub(std::time::Duration::from_secs(1)),
        };
        assert_eq!(
            read(&request, &OutlineCache::new()).unwrap(),
            "# batch read stopped — deadline exceeded after 0/2 files. \
             Reduce batch size or set TILTH_BATCH_TIMEOUT=<seconds>."
        );
    }

    /// The line on the deadline prints under any budget, and is counted in it.
    #[test]
    fn a_stopped_batch_says_so_in_any_budget() {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<PathBuf> = ["a.rs", "b.rs"].map(|name| dir.path().join(name)).into();
        for path in &paths {
            std::fs::write(path, "fn one() {}\n".repeat(60)).unwrap();
        }
        let request = Request::Batch {
            paths,
            view: View::Stripped,
            budget: Some(1),
            deadline: None,
        };
        let mut answer = answer(&request, &OutlineCache::new()).unwrap();
        if let Answer::Batch { batch, .. } = &mut answer {
            batch.asked = 5;
        }
        let whole = print_within(&mut answer, None);
        for budget in 1..=estimate_tokens(whole.len() as u64) {
            let out = print_within(&mut answer, Some(budget));
            assert!(out.contains("deadline exceeded after 2/5 files"), "{out}");
            let cut = out.contains("1 file left out");
            assert!(cut || crate::fit::fits(&out, budget), "{budget}:\n{out}");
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
        let out =
            read_ranges_with_budget(&path, &["1-3", "10-12", "20-22"], false, budget).unwrap();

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
        let out =
            read_ranges_with_budget(&path, &["20-22", "1-3", "10-12"], false, budget).unwrap();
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
        let out =
            read_ranges_with_budget(&path, &["1-3", "10-12", "20-22"], false, budget).unwrap();
        assert!(
            estimate_tokens(out.len() as u64) <= budget,
            "output {} tokens > budget {budget}: {out}",
            estimate_tokens(out.len() as u64)
        );
    }

    // `outline_saves_enough`: an outline of 80% of the full file's tokens or
    // more saves too little, and the read returns the full content instead.
    #[test]
    fn flat_file_over_the_budget_gets_its_outline_cut_to_fit() {
        use std::fmt::Write as _;
        // The same flat file as the test below, read under a budget its
        // full view cannot fit. Falling back to the full view and cutting it
        // there showed the first few functions and hid the rest. The outline
        // path keeps every name it can and says what it left out.
        let mut src = String::new();
        for i in 0..2000 {
            writeln!(src, "pub fn flat_{i}() {{}}").unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        std::fs::write(&path, &src).unwrap();

        let cache = OutlineCache::new();
        let budget = 3_000;
        let result =
            read_whole(&path, View::Auto { anchors: false }, Some(budget), &cache).unwrap();

        assert!(
            !result.contains("[full]"),
            "an over-budget flat file must not fall back to a cut full view: {}",
            result.lines().next().unwrap_or("")
        );
        assert!(
            result.contains("[outline]") && result.contains("of 2000 entries shown"),
            "the outline must say how many of the functions it names: {result}"
        );
        assert!(
            result.contains("fn flat_100"),
            "the outline must name far more than the first few functions"
        );
        assert!(
            estimate_tokens(result.len() as u64) <= budget,
            "output must fit the budget"
        );
    }

    /// A newline ends a line; it does not start one. `gin/errors.go` has 175
    /// lines by `wc -l` and the header said 176. Full, outline, generated and
    /// section headers all count the same way.
    #[test]
    fn header_counts_lines_like_wc() {
        let dir = tempfile::tempdir().unwrap();
        let cache = OutlineCache::new();
        for (content, lines) in [
            ("one\n", "1 line"),
            ("one\ntwo\n", "2 lines"),
            ("one\ntwo", "2 lines"),
            ("one\n\n", "2 lines"),
            ("\n", "1 line"),
        ] {
            let path = dir.path().join("f.txt");
            std::fs::write(&path, content).unwrap();
            let full = read_whole(
                &path,
                View::Full {
                    cap: full_cap(),
                    anchors: false,
                },
                None,
                &cache,
            )
            .unwrap();
            assert!(
                full.contains(&format!("({lines},")),
                "{content:?} should read as {lines}: {full}"
            );
            let count = lines.split(' ').next().unwrap();
            let all = read_ranges(&path, &["1-1000"], false).unwrap();
            assert!(
                all.contains(&format!(" of {count}, ")),
                "{content:?} section should count {lines}: {all}"
            );
        }
    }

    /// The first line of `out`, the header.
    pub(super) fn header_of(out: &str) -> &str {
        out.lines().next().unwrap()
    }

    pub(super) fn lines(first: u32, last: u32) -> LineRange {
        LineRange::new(first, last).unwrap()
    }

    #[test]
    fn invalid_utf8_warns_even_outside_the_requested_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("name.rs");
        let cache = OutlineCache::new();
        std::fs::write(&path, b"fn coffee() {}\n// caf\xe9\n").unwrap();
        let anchors = true;
        let whole = read_whole(&path, View::Auto { anchors }, None, &cache).unwrap();
        assert!(whole.contains("caf�"), "{whole}");
        for out in [
            whole,
            read_section(&path, "1", anchors, &cache).unwrap(),
            read_whole(&path, View::Signature, None, &cache).unwrap(),
            read_whole(&path, View::Stripped, None, &cache).unwrap(),
        ] {
            assert!(
                out.contains("not valid UTF-8") && out.contains("hash edit"),
                "{out}"
            );
            assert!(!out.contains("|fn coffee"), "{out}");
        }

        // A replacement character written literally is editable.
        std::fs::write(&path, "fn coffee() {}\n// caf�\n").unwrap();
        let out = read_whole(&path, View::Auto { anchors }, None, &cache).unwrap();
        assert!(
            !out.contains("not valid UTF-8") && out.contains("|fn coffee"),
            "{out}"
        );
    }

    /// The CSV outline counted the final newline as a row too.
    #[test]
    fn tabular_rows_ignore_the_final_newline() {
        let csv =
            |text: &str| outline::generate(Path::new("t.csv"), FileType::Tabular, text, usize::MAX);
        let out = csv("a,b\n1,2\n3,4\n");
        assert!(out.contains("rows: 2"), "{out}");
        let unterminated = csv("a,b\n1,2\n3,4");
        assert!(unterminated.contains("rows: 2"), "{unterminated}");
    }

    /// An outline over the budget was cut mid-entry, so `third` was gone
    /// and the note gave only a token count. Signatures and docs go first,
    /// every name stays, and the note says so.
    #[test]
    fn an_outline_over_the_budget_keeps_every_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("service.ts");
        let mut src = String::new();
        for name in ["first", "second", "third"] {
            writeln!(src, "/** {} */", "Documented at length. ".repeat(6)).unwrap();
            let params: Vec<String> = (0..12).map(|i| format!("argument_{i}: string")).collect();
            writeln!(
                src,
                "export function {name}({}): void {{",
                params.join(", ")
            )
            .unwrap();
            src.push_str(&"  const filler = 'x'.repeat(100);\n".repeat(300));
            src.push_str("}\n");
        }
        assert!(estimate_tokens(src.len() as u64) > TOKEN_THRESHOLD);
        std::fs::write(&path, &src).unwrap();
        let cache = OutlineCache::new();
        let budget = 150;
        let unbudgeted = read_whole(&path, View::Auto { anchors: false }, None, &cache).unwrap();
        assert!(
            estimate_tokens(unbudgeted.len() as u64) > budget,
            "{unbudgeted}"
        );

        let out = read_whole(&path, View::Auto { anchors: false }, Some(budget), &cache).unwrap();
        for name in ["fn first", "fn second", "fn third"] {
            assert!(out.contains(name), "{name} missing:\n{out}");
        }
        assert!(!out.contains("argument_0"), "{out}");
        assert!(out.contains("signatures and docs left out"), "{out}");
        assert!(!out.contains("entries shown"), "{out}");
        assert!(estimate_tokens(out.len() as u64) <= budget, "{out}");
    }

    /// When even the names do not fit, whole entries go from the end, and
    /// the note counts them.
    #[test]
    fn an_outline_cut_by_entries_counts_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("many.rs");
        let mut src = String::new();
        for i in 0..60 {
            writeln!(src, "pub fn function_number_{i}() {{").unwrap();
            src.push_str(&"    let filler = 1234567890;\n".repeat(20));
            src.push_str("}\n");
        }
        assert!(estimate_tokens(src.len() as u64) > TOKEN_THRESHOLD);
        std::fs::write(&path, &src).unwrap();
        let cache = OutlineCache::new();
        let budget = 200;
        let out = read_whole(&path, View::Auto { anchors: false }, Some(budget), &cache).unwrap();
        assert!(out.contains("fn function_number_0\n"), "{out}");
        assert!(!out.contains("function_number_59"), "{out}");
        let shown = out.lines().filter(|l| l.starts_with('[')).count();
        assert!(
            out.contains(&format!(
                "signatures and docs left out; {shown} of 60 entries shown"
            )),
            "{out}"
        );
        assert!(estimate_tokens(out.len() as u64) <= budget, "{out}");
    }

    /// A markdown file with a section `## Two` and a byte that is not
    /// UTF-8 in its first section's body, `filler` lines long.
    pub(super) fn latin1_markdown(filler: usize) -> Vec<u8> {
        let mut md = b"# One\ncaf\xe9\n".to_vec();
        md.extend(b"body line\n".repeat(filler));
        md.extend(b"## Two\nlast\n");
        md
    }

    /// A markdown file that is not UTF-8 keeps its outline: its headings
    /// are read from the lossy text, as search reads them (#306).
    #[test]
    fn a_markdown_outline_survives_a_byte_that_is_not_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        let md = latin1_markdown(3_000);
        assert!(estimate_tokens(md.len() as u64) > TOKEN_THRESHOLD);
        std::fs::write(&path, &md).unwrap();
        let out = read_whole(
            &path,
            View::Auto { anchors: false },
            None,
            &OutlineCache::new(),
        )
        .unwrap();
        assert!(
            out.contains("[1-3004] # One\n[3003-3004]   ## Two"),
            "{out}"
        );
    }

    /// A Go file shaped like gin's `context.go`, and where its entries are.
    struct GoFile {
        src: String,
        /// The lines of its struct.
        context: LineRange,
        /// Each method's name and lines.
        methods: Vec<(String, LineRange)>,
    }

    /// A [`GoFile`]: a struct, then `methods` methods on it, each with a doc
    /// comment and a long signature.
    fn go_methods(methods: usize) -> GoFile {
        let mut src = String::from(
            "package gin\n\ntype Context struct {\n\tindex    int8\n\tfullPath string\n}\n",
        );
        let mut ranges = Vec::new();
        for i in 0..methods {
            let name = format!("HandlerMethod{i}");
            writeln!(
                src,
                "\n// {name} returns the value bound to key, or the default when the key holds nothing."
            )
            .unwrap();
            let start = count_lines(src.as_bytes()) + 1;
            writeln!(
                src,
                "func (c *Context) {name}(key string, defaultValue any, options ...RequestOption) (value any, found bool) {{"
            )
            .unwrap();
            src.push_str(&"\tvalue, found = c.Keys[key]\n".repeat(6));
            src.push_str("\treturn\n}\n");
            ranges.push((name, lines(start, count_lines(src.as_bytes()))));
        }
        GoFile {
            src,
            context: lines(3, 6),
            methods: ranges,
        }
    }

    /// Detail goes until the outline is at most 15 percent of its file, and
    /// every name keeps its line range. A Go test file has no test structure
    /// of its own, so it gets the same code outline.
    #[test]
    fn a_large_outline_costs_at_most_its_share_and_keeps_every_top_level_name() {
        let GoFile { src, methods, .. } = go_methods(80);
        assert!(estimate_tokens(src.len() as u64) > TOKEN_THRESHOLD);
        let dir = tempfile::tempdir().unwrap();
        for name in ["context.go", "context_test.go"] {
            let path = dir.path().join(name);
            std::fs::write(&path, &src).unwrap();
            let out = read_whole(
                &path,
                View::Auto { anchors: false },
                None,
                &OutlineCache::new(),
            )
            .unwrap();
            let (header, body) = out.split_once("\n\n").unwrap();
            assert!(header.ends_with("[outline]"), "{header}");
            assert!(
                body.len() * 100 <= src.len() * 15,
                "{name}: the outline is {} of the file's {} bytes:\n{body}",
                body.len(),
                src.len()
            );
            for (method, range) in &methods {
                let range = format!("[{}]", format::span(*range));
                assert!(
                    body.lines().any(|line| line.starts_with(&range)
                        && (line.ends_with(&format!(" {method}"))
                            || line.contains(&format!(" {method}(")))),
                    "{name}: {range} {method} missing:\n{body}"
                );
            }
        }
    }

    /// An outline named line ranges but not how to read them, and agents
    /// asked the host's reader for an offset and a limit instead (#516). It
    /// ends with the call that reads its first entries, as `tilth_read`
    /// takes it.
    #[test]
    fn an_outline_ends_with_the_call_that_reads_its_lines() {
        let GoFile {
            src,
            context,
            methods,
        } = go_methods(80);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.go");
        std::fs::write(&path, &src).unwrap();
        let out = read_whole(
            &path,
            View::Auto { anchors: false },
            None,
            &OutlineCache::new(),
        )
        .unwrap();
        let first = format!("\"{}\"", format::span(context));
        let second = format!("\"{}\"", format::span(methods[0].1));
        let last = out.lines().last().unwrap();
        assert!(
            last.ends_with(&format!(
                "Read lines with section: {first}, or several with sections: [{first}, {second}]."
            )),
            "{last}"
        );
    }

    /// A line of each language that names another file, and one that runs
    /// something and declares nothing.
    fn undeclaring(lang: Lang) -> [&'static str; 2] {
        match lang {
            Lang::Rust => ["use crate::shop;", "open_the_till!();"],
            Lang::TypeScript | Lang::Tsx | Lang::JavaScript => {
                ["import './shop';", "openTheTill();"]
            }
            Lang::Python => ["import shop", "open_the_till()"],
            Lang::Go => ["import \"shop\"", "openTheTill()"],
            Lang::Java => ["import shop.Till;", "openTheTill();"],
            Lang::Scala | Lang::Kotlin => ["import shop.Till", "openTheTill()"],
            Lang::C | Lang::Cpp => ["#include \"shop.h\"", "OPEN_THE_TILL();"],
            Lang::Ruby => ["require 'shop'", "open_the_till"],
            Lang::Php => ["<?php use Shop\\Till;", "open_the_till();"],
            Lang::Swift => ["import Shop", "openTheTill()"],
            Lang::CSharp => ["using Shop;", "OpenTheTill();"],
            Lang::Elixir => ["import Shop", "open_the_till()"],
            Lang::Bash => ["source ./shop.sh", "open_the_till"],
            Lang::Dockerfile => ["FROM shop", "RUN open-the-till"],
            Lang::Make => ["include shop.mk", "$(call open-the-till)"],
        }
    }

    /// No view of a file that holds more than imports is a heading alone or
    /// its imports alone, and one that leaves lines out says how to read them.
    #[test]
    fn a_file_that_declares_nothing_shows_its_text_in_every_view() {
        let views = [
            View::Auto { anchors: false },
            View::Full {
                cap: 1_000,
                anchors: false,
            },
            View::Signature,
            View::Stripped,
        ];
        let dir = tempfile::tempdir().unwrap();
        for &lang in Lang::ALL {
            let [import, call] = undeclaring(lang);
            let path = dir
                .path()
                .join("shop")
                .with_extension(spec(lang).extensions[0]);
            for calls in [40, 2_000] {
                let source = format!("{import}\n{}", format!("{call}\n").repeat(calls));
                std::fs::write(&path, source).unwrap();
                let cache = OutlineCache::new();
                for view in views {
                    for budget in [Some(200), Some(24_000), None] {
                        let out = read_whole(&path, view, budget, &cache).unwrap();
                        let shown = out.lines().filter(|line| line.ends_with(call)).count();
                        assert!(shown > 0, "{lang:?} in {budget:?}:\n{out}");
                        assert!(
                            shown == calls || out.contains("section"),
                            "{lang:?} in {budget:?}:\n{out}"
                        );
                    }
                }
            }
        }
    }

    /// The start of a file is no whole file, and its heading says so; in a
    /// batch its closing line names the file.
    #[test]
    fn a_file_without_an_outline_is_shown_whole_or_as_its_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("till.js");
        std::fs::write(&path, "openTheTill();\n".repeat(2_000)).unwrap();
        let cache = OutlineCache::new();
        let auto = View::Auto { anchors: false };
        for view in [auto, View::Signature] {
            let whole = read_whole(&path, view, None, &cache).unwrap();
            assert!(header_of(&whole).ends_with("[full]"), "{whole}");
            assert_eq!(whole.matches("openTheTill").count(), 2_000);
            let start = read_whole(&path, view, Some(300), &cache).unwrap();
            assert!(header_of(&start).ends_with("[start of file]"), "{start}");
            assert!(start.ends_with("-2000\"."), "{start}");
        }
        let paths = vec![path.clone(), path.clone()];
        let budget = Some(600);
        let batch = Request::Batch {
            paths,
            view: auto,
            budget,
            deadline: None,
        };
        let batch = read(&batch, &cache).unwrap();
        let of = format!(
            " lines of {} left out",
            tilth_core::program::shown::path(&path)
        );
        assert_eq!(batch.matches(&of).count(), 2, "{batch}");
    }

    /// A test file whose tests are calls shows them where they stand among
    /// what it declares, by its outline and by its lines.
    #[test]
    fn a_test_file_shows_its_tests_among_its_definitions() {
        let case = |n| {
            format!(
                "    it 'opens {n}' do\n{}    end\n",
                "      ring\n".repeat(200)
            )
        };
        let cases: String = (0..20).map(case).collect();
        let source = format!(
            "require 'shop'\n\nmodule Shop\n  describe Till do\n{cases}  end\n\n  def helper\n  end\nend\n"
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("till_spec.rb");
        std::fs::write(&path, source).unwrap();
        let cache = OutlineCache::new();
        let auto = View::Auto { anchors: false };
        let outline = read_whole(&path, auto, None, &cache).unwrap();
        let rows: Vec<&str> = outline.lines().skip(2).collect();
        assert_eq!(
            rows[..5],
            [
                "[1-]   imports: shop",
                "[3-4049]     mod Shop",
                "  [4-4045]     suite: describe(\"Till\")",
                "    [5-206]      test: it(\"opens 0\")",
                "    [207-408]    test: it(\"opens 1\")",
            ]
        );
        assert_eq!(rows[23], "  [4047-4048]  fn helper");
        assert!(outline.contains("section: \"5-206\""), "{outline}");

        let signature = read_whole(&path, View::Signature, None, &cache).unwrap();
        let lines = signature.lines().skip(2);
        let lines: Vec<&str> = lines.map(|line| line.split_once('|').unwrap().1).collect();
        assert_eq!(
            lines[..3],
            ["require 'shop'", "module Shop", "  describe Till do"]
        );
        assert_eq!(
            (lines[3], lines[23]),
            ("    it 'opens 0' do", "  def helper")
        );
        assert_eq!(lines.len(), 24);
    }

    /// A view that is not made of entries names no lines to read, though its
    /// own lines start the way an entry's range does.
    #[test]
    fn a_log_outline_names_no_lines_to_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.log");
        let src = (1..5000).fold(String::new(), |mut s, i| {
            writeln!(s, "[{i}-{}] request served", i + 9).unwrap();
            s
        });
        std::fs::write(&path, src).unwrap();
        let out = read_whole(
            &path,
            View::Auto { anchors: false },
            None,
            &OutlineCache::new(),
        )
        .unwrap();
        assert!(out.lines().next().unwrap().ends_with("[outline]"), "{out}");
        assert!(!out.contains("section:"), "{out}");
    }

    /// The read of a file named `name` holding `src`, within `budget` tokens.
    fn read_within(name: &str, src: &str, budget: u64) -> String {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, src).unwrap();
        read_whole(
            &path,
            View::Auto { anchors: false },
            Some(budget),
            &OutlineCache::new(),
        )
        .unwrap()
    }

    /// An outline and a signature view of a file with a merge conflict say
    /// which side of it they leave out, where that side has more to list.
    #[test]
    fn an_outline_names_the_unread_side_of_a_conflict_that_holds_more() {
        let views = |text: &str| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("m.rs");
            std::fs::write(&path, text).unwrap();
            let cache = OutlineCache::new();
            let outline = read_whole(&path, View::Auto { anchors: false }, Some(1), &cache);
            let signature = read_whole(&path, View::Signature, None, &cache);
            [
                (outline.unwrap(), "[outline]"),
                (signature.unwrap(), "[signature]"),
            ]
        };
        let note = "1 side of a merge conflict holds more entries and was not read: lines 7-8";
        for (out, mode) in views(UNREAD_THEIRS_FIXTURE) {
            assert!(out.contains(&format!("{mode}\n\n> {note}\n")), "{out}");
        }
        let body_alone =
            "fn a() {\n<<<<<<< HEAD\n    if x {\n=======\n    while y {\n>>>>>>> topic\n    }\n}\n";
        for (out, mode) in views(body_alone) {
            assert!(out.contains(mode), "{out}");
            assert!(!out.contains("conflict"), "{out}");
        }
    }

    /// A Python file of one class with `methods` methods, each with a long
    /// signature and a docstring.
    fn one_class(methods: usize) -> String {
        let mut src = String::from("import os\nimport sys\n\n\nclass App:\n");
        for i in 0..methods {
            writeln!(
                src,
                "    def method_{i}(self, request: Request, *, timeout: float = 30.0, retries: int = 3) -> Response:\n        \"\"\"Handle request {i} and return the response it built.\"\"\"\n        return request.get({i})\n"
            )
            .unwrap();
        }
        src
    }

    /// A file built around one class lost every member name when its names
    /// did not fit the budget whole: the outline fell to the class line
    /// alone. Names are cut from the end instead, as for any outline.
    #[test]
    fn a_class_keeps_its_member_names_when_they_do_not_fit_whole() {
        for (methods, budget, at_least) in [(60, 400, 11), (400, 1_500, 150)] {
            let out = read_within("app.py", &one_class(methods), budget);
            assert!(out.contains(" class App\n"), "{out}");
            let names: Vec<&str> = out
                .lines()
                .filter_map(|line| line.split_once(" fn method_").map(|(_, n)| n))
                .collect();
            let first: Vec<String> = (0..names.len()).map(|i| i.to_string()).collect();
            assert_eq!(names, first, "{methods} methods at {budget}:\n{out}");
            assert!(
                names.len() >= at_least,
                "{methods} methods at {budget}: {} names:\n{out}",
                names.len()
            );
        }
    }

    /// A cut outline of anything but code, and a code outline with no entry
    /// to name, said what it left out but not how to read lines.
    #[test]
    fn a_cut_outline_says_how_to_read_lines() {
        let markdown = (0..400).fold(String::new(), |mut s, i| {
            writeln!(
                s,
                "## Section {i}\n\nSome words about section {i}, enough to fill a line.\n"
            )
            .unwrap();
            s
        });
        let yaml = (0..3_000).fold(String::new(), |mut s, i| {
            writeln!(s, "key_{i}: a value that is long enough to count {i}").unwrap();
            s
        });
        let constants = (0..4_000).fold(String::new(), |mut s, i| {
            writeln!(s, "pub const CONSTANT_{i}: u32 = {i};").unwrap();
            s
        });
        for (name, src, budget) in [
            ("doc.md", &markdown, 400),
            ("config.yaml", &yaml, 400),
            ("consts.rs", &constants, 1_500),
        ] {
            let out = read_within(name, src, budget);
            let last = out.lines().last().unwrap();
            assert!(last.contains(" section"), "{name}: {last}");
        }
    }

    /// At every budget up to the whole view, an outline of every kind fits,
    /// or is its header and its closing line, a blank line apart; and a
    /// larger budget shows every entry a smaller one did.
    #[test]
    fn at_every_budget_an_outline_ends_with_its_closing_line() {
        let markdown = |i| format!("## Section {i}\n\n{}\n", "Some words. ".repeat(40));
        let test = |i| {
            format!(
                "test(\"case {i}\", () => {{\n{}}});\n",
                "  run();\n".repeat(80)
            )
        };
        let of = |count, text: &dyn Fn(usize) -> String| (0..count).map(text).collect::<String>();
        let code = go_methods(12).src;
        let auto = View::Auto { anchors: false };
        let capped = View::Full {
            cap: 100,
            anchors: false,
        };
        let cases = [
            ("a.go", code.clone(), auto),
            ("a.go", code, capped),
            ("a.md", of(60, &markdown), auto),
            ("a.md", of(60, &markdown), View::Stripped),
            (
                "a.yaml",
                of(60, &|i| {
                    format!("key_{i}: {}\n", "a long value ".repeat(40))
                }),
                auto,
            ),
            (
                "a.log",
                of(900, &|i| format!("a log line of some length, {i}\n")),
                View::Signature,
            ),
            ("a.csv", of(3_000, &|i| format!("{i},{i},{i}\n")), auto),
            ("a.test.ts", of(40, &test), auto),
        ];
        let dir = tempfile::tempdir().unwrap();
        let cache = OutlineCache::new();
        for (name, src, view) in cases {
            let path = dir.path().join(name);
            std::fs::write(&path, src).unwrap();
            let is_code = matches!(detect_file_type(&path), FileType::Code(_));
            let entries = |out: &str| -> Vec<String> {
                let lines = out
                    .lines()
                    .skip(1)
                    .filter(|l| !l.is_empty() && !l.starts_with("> "));
                // A code entry's text depends on the detail, its range does not.
                let entry = |line: &str| match line.split_once(']') {
                    Some((range, _)) if is_code => Some(range.to_owned()),
                    None if is_code => None,
                    _ => Some(line.to_owned()),
                };
                lines.filter_map(entry).collect()
            };
            let related = Related::Off;
            let show = Show::View { view, related };
            let budget = Some(1);
            let request = Request::One { path, show, budget };
            let mut answer = answer(&request, &cache).unwrap();
            let whole = print_within(&mut answer, None);
            let head = 1 + usize::from(whole.contains("> **full read skipped**"));
            let mut before = Vec::new();
            for budget in 1.. {
                let out = print_within(&mut answer, Some(budget));
                if out == whole {
                    break;
                }
                let context = || format!("{name} in {budget}:\n{out}");
                assert!(!crate::fit::fits(&whole, budget), "{}", context());
                let (above, closing) = out.rsplit_once("\n\n").unwrap();
                assert!(
                    closing.starts_with("> Outline shortened: "),
                    "{}",
                    context()
                );
                assert!(!above.ends_with("\n\n"), "{}", context());
                let now = entries(&out);
                if !crate::fit::fits(&out, budget) {
                    let printed = out.lines().filter(|line| !line.is_empty()).count();
                    assert_eq!(printed, head + 1, "{}", context());
                }
                assert!(now.starts_with(&before), "{}", context());
                before = now;
            }
        }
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

    /// The closing call names ranges the outline shows, never one the budget
    /// cut from its end.
    #[test]
    fn the_closing_call_names_no_range_the_budget_cut() {
        let mut src = String::from("fn first() {\n}\n");
        for i in 0..3_000 {
            writeln!(src, "pub const CONSTANT_{i}: u32 = {i};").unwrap();
        }
        src.push_str("fn last() {\n}\n");
        let out = read_within("lib.rs", &src, 1_500);
        assert!(!out.contains("fn last"), "{out}");
        let last = out.lines().last().unwrap();
        assert!(
            last.ends_with("Read lines with section: \"1-2\"."),
            "{last}"
        );
    }
}

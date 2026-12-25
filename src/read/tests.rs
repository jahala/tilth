//! The whole module, asked through [`read`], and what the tests of its files
//! share.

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
pub(super) fn read_ranges(path: &Path, ranges: &[&str], anchors: bool) -> Result<String, Error> {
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

/// A batch the deadline stops names the files it did not read, word for word.
#[test]
fn a_batch_past_its_deadline_names_the_files_left() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.rs");
    std::fs::write(&path, "fn one() {}\n").unwrap();
    let request = Request::Batch {
        paths: vec![path.clone(), path.clone()],
        view: View::Auto { anchors: false },
        budget: None,
        deadline: Instant::now().checked_sub(std::time::Duration::from_secs(1)),
    };
    assert_eq!(
        read(&request, &OutlineCache::new()).unwrap(),
        format!(
            "... truncated: 2 files left out. The time for one batch (TILTH_BATCH_TIMEOUT) ran \
             out; read on with paths [\"{0}\", \"{0}\"].",
            tilth_core::program::shown::path(&path)
        )
    );
}

/// The line that names the files the deadline left prints under any budget,
/// is counted in it, and names those the budget leaves out before them.
#[test]
fn a_stopped_batch_names_the_files_left_in_any_budget() {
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
        batch.unread = ["c.rs", "d.rs"].map(PathBuf::from).into();
    }
    let whole = print_within(&mut answer, None);
    for budget in 1..=estimate_tokens(whole.len() as u64) {
        let out = print_within(&mut answer, Some(budget));
        let last = out.lines().last().unwrap();
        assert!(
            last.contains("(TILTH_BATCH_TIMEOUT) ran out; read on with paths ["),
            "{out}"
        );
        assert!(last.ends_with("\"c.rs\", \"d.rs\"]."), "{out}");
        let cut = last.contains("truncated: 3 files left out (budget: ");
        assert_eq!(cut, last.contains("b.rs"), "{out}");
        assert!(
            cut || last.contains("truncated: 2 files left out. "),
            "{out}"
        );
        assert!(cut || crate::fit::fits(&out, budget), "{budget}:\n{out}");
    }
}

/// A newline ends a line; it does not start one. The headers of a file shown
/// whole and of a section count the same way.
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

/// The final newline of a CSV file ends its last row and starts none.
#[test]
fn tabular_rows_ignore_the_final_newline() {
    let csv =
        |text: &str| outline::generate(Path::new("t.csv"), FileType::Tabular, text, usize::MAX);
    let out = csv("a,b\n1,2\n3,4\n");
    assert!(out.contains("rows: 2"), "{out}");
    let unterminated = csv("a,b\n1,2\n3,4");
    assert!(unterminated.contains("rows: 2"), "{unterminated}");
}

/// An outline over the budget loses its signatures and docs first. Every name
/// stays, and the note says what went.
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
    let left = "truncated: all signatures and docs left out (budget: 150). ";
    assert!(out.contains(left), "{out}");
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
            "truncated: {} entries, all signatures and docs left out (budget: 200). ",
            60 - shown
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
/// are read from the lossy text, as search reads them.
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

/// An outline ends with the call that reads its first entries, as
/// `tilth_read` takes it. Without it, agents ask the host's reader for an
/// offset and a limit instead.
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
            "Read lines with section {first}, or several with sections [{first}, {second}]."
        )),
        "{last}"
    );
}

/// A line of each language that names another file, and one that runs
/// something and declares nothing.
fn undeclaring(lang: Lang) -> [&'static str; 2] {
    match lang {
        Lang::Rust => ["use crate::shop;", "open_the_till!();"],
        Lang::TypeScript | Lang::Tsx | Lang::JavaScript => ["import './shop';", "openTheTill();"],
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
    assert_eq!(rows[23], "  [4047-4048]  def helper");
    assert!(outline.contains("section \"5-206\""), "{outline}");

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

/// The members of a file built around one class are cut from the end when
/// their names do not fit the budget whole, as the entries of any outline are.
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

/// A cut outline of anything but code, and a code outline with no entry to
/// name, says how to read lines too.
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
            let lines = out.lines().skip(1);
            let lines = lines.filter(|line| {
                !line.is_empty() && !line.starts_with("> ") && !line.starts_with("... truncated")
            });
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
            assert!(closing.starts_with("... truncated: "), "{}", context());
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
    assert!(last.ends_with("Read lines with section \"1-2\"."), "{last}");
}

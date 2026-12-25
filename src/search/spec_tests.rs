//! What a search answer must be at every budget (#553), as nine properties
//! of the printed text. Each is read from the answer alone, so it holds
//! whatever builds the answer.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tilth_core::program::cache::OutlineCache;
use tilth_core::program::scope::enclosing_definition_at;
use tilth_core::program::{canonical, shown};
use tilth_core::{LineRange, Walk, WalkConfig};

use crate::config::Config;
use crate::fit::DEFAULT_BUDGET;
use crate::fit::fits;
use crate::search::{Kind, enrich};
use crate::types::estimate_tokens;

/// The checkout every test here searches: about 285 small files under two
/// long directory names, so a header holds a long path.
pub(crate) struct Tree {
    /// Removes the checkout when the tree drops.
    _dir: tempfile::TempDir,
    /// The directory searched, canonical, so both doors print it alike.
    pub(crate) scope: PathBuf,
}

/// How long the scope prints on every machine: a header holds it, so an
/// answer at a budget fits the same hits whatever the temp folder is.
const SCOPE_LEN: usize = 160;

/// The scope's own name, which a listing prints.
const PROJECT: &str = "and_a_project_directory_with_another_long_name";

impl Tree {
    pub(crate) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = canonical::path(dir.path()).unwrap();
        // The workspace's name takes up what the temp folder leaves.
        let width = SCOPE_LEN - shown::path(&base).to_string().len() - PROJECT.len() - 2;
        let scope = base
            .join(format!("{:_<width$}", "a_workspace_directory"))
            .join(PROJECT);
        let tree = Self { _dir: dir, scope };
        tree.write_files();
        tree
    }

    /// `core/` defines `Context`, `Engine` with a documented 120-line
    /// `run`, and `trait Router`. 240 files in 12 packages use `Context` six
    /// times; every 40th implements `Router` and every 80th defines a
    /// 30-line `Handle`. 40 tests, and a guide with a 60-line `## Context`.
    /// A C `typedef struct` names one body twice, and a Python function
    /// ends in lines a fence leaves out. A Python `enqueue` has one caller,
    /// which 17 functions call: more than a second hop lists. A report too
    /// long to read whole imports the queue.
    fn write_files(&self) {
        self.write("lib.rs", "pub mod core;\n");
        self.write(
            "core/context.rs",
            "pub struct Context {\n    pub id: u32,\n}\n\n\
             impl Context {\n    pub fn new() -> Self {\n        Self { id: 0 }\n    }\n}\n",
        );
        self.write(
            "core/router.rs",
            "use crate::core::context::Context;\n\n\
             pub trait Router {\n    fn route(&self, ctx: &Context);\n}\n",
        );
        let steps = lines(118, |i| format!("        let step_{i} = ctx.id + {i};\n"));
        self.write(
            "core/engine.rs",
            &format!(
                "use crate::core::context::Context;\nuse crate::core::router::Router;\n\n\
                 pub struct Engine {{\n    pub router: Box<dyn Router>,\n}}\n\n\
                 impl Engine {{\n    /// Routes the context, then takes each step.\n    pub fn run(&self, ctx: &Context) {{\n        self.router.route(ctx);\n{steps}    }}\n}}\n"
            ),
        );
        for i in 0..240 {
            let mut file = format!(
                "use crate::core::context::Context;\n\n\
                 pub fn use_{i}_0(ctx: &Context) -> u32 {{\n    let local = Context::new();\n    ctx.id + local.id\n}}\n\n\
                 pub fn use_{i}_1(other: &Context) -> bool {{\n    other.id == 0\n}}\n\n\
                 pub fn use_{i}_2() -> Context {{\n    Context::new()\n}}\n"
            );
            if i % 40 == 0 {
                write!(
                    file,
                    "\npub struct Handler{i};\n\nimpl Router for Handler{i} {{\n    fn route(&self, ctx: &Context) {{\n        use_{i}_0(ctx);\n    }}\n}}\n"
                )
                .unwrap();
            }
            if i % 80 == 0 {
                let body = lines(28, |k| format!("    let n_{k} = ctx.id + {k};\n"));
                write!(
                    file,
                    "\npub fn Handle(ctx: &Context) -> u32 {{\n{body}    ctx.id\n}}\n"
                )
                .unwrap();
            }
            self.write(&format!("pkg_{:02}/use_{i:03}.rs", i / 20), &file);
        }
        for i in 0..40 {
            self.write(
                &format!("tests/context_{i:02}.rs"),
                &format!(
                    "#[test]\nfn context_{i:02}() {{\n    let ctx = Context::new();\n    assert_eq!(ctx.id, 0);\n}}\n"
                ),
            );
        }
        let section = lines(60, |k| format!("Line {k} of the section on the context.\n"));
        self.write(
            "docs/guide.md",
            &format!("# Guide\n\n## Context\n\n{section}\n## Other\n\nText.\n"),
        );
        self.write(
            "native/point.c",
            "typedef struct Point {\n    int x;\n    int y;\n} Point;\n",
        );
        self.write(
            "tools/ledger.py",
            "def settle(ledger):\n    total = sum(ledger)\n    print(\"total\", total)\n    \
             print(\"entries\", len(ledger))\n    print(\"first\", ledger[0])\n    print(\"last\", ledger[-1])\n",
        );
        let jobs = lines(17, |k| {
            format!("\n\ndef job_{k:02}():\n    return submit({k})\n")
        });
        self.write(
            "jobs/queue.py",
            &format!(
                "def enqueue(job):\n    return [job]\n\n\n\
                 def submit(job):\n    return enqueue(job)\n{jobs}"
            ),
        );
        let report = lines(12, |k| {
            let parts = lines(130, |j| format!("    part_{j} = submit\n"));
            format!("\n\ndef report_{k:02}():\n{parts}    return part_0\n")
        });
        self.write(
            "jobs/report.py",
            &format!("from .queue import submit\n{report}"),
        );
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.scope.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

pub(crate) fn lines(n: usize, line: impl Fn(usize) -> String) -> String {
    (0..n).map(line).collect()
}

/// One query of the specification, as either door asks for it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Query {
    pub(crate) text: &'static str,
    pub(crate) kind: Kind,
    /// Raise the match cap from 10 to 100.
    pub(crate) full: bool,
}

impl Query {
    pub(crate) const fn new(text: &'static str, kind: Kind) -> Self {
        Self {
            text,
            kind,
            full: false,
        }
    }

    /// The names a symbol or callers query asks for, each of which the
    /// answer must hold a part for; text and regex ask for one.
    fn names(self) -> Vec<&'static str> {
        match self.kind {
            Kind::Symbol | Kind::Callers => self.text.split(',').collect(),
            Kind::Content | Kind::Regex => vec![self.text],
        }
    }

    /// The `kind` argument of `tilth_search`.
    pub(crate) fn mcp_kind(self) -> &'static str {
        match self.kind {
            Kind::Symbol => "symbol",
            Kind::Content => "content",
            Kind::Regex => "regex",
            Kind::Callers => "callers",
        }
    }
}

pub(crate) const QUERIES: [Query; 10] = [
    Query::new("Context", Kind::Symbol),
    Query {
        full: true,
        ..Query::new("Handle", Kind::Symbol)
    },
    Query::new("Engine", Kind::Symbol),
    Query::new("Router,Context,Engine", Kind::Symbol),
    // A name and its qualified form find one definition, so the second
    // part points up at the first one's body: the query P5 reads.
    Query::new("run,Engine::run", Kind::Symbol),
    // The CLI reads `Context::new` as a symbol; the call's parentheses make
    // it text to both doors.
    Query::new("Context::new()", Kind::Content),
    Query::new(r"fn use_\d+_0", Kind::Regex),
    // 40 matches: its list holds every location, where the ones above count.
    Query::new(r"fn context_\d+", Kind::Regex),
    Query::new("new", Kind::Callers),
    Query::new("new,route", Kind::Callers),
];

/// The answer the CLI prints for `query` with `--expand=<expand>` and
/// `--budget`, through its library entry with the arguments `main` passes
/// when its output is piped.
pub(crate) fn cli(query: Query, scope: &Path, expand: usize, budget: Option<u64>) -> String {
    let walk = Walk::new(scope, WalkConfig::default());
    let cache = OutlineCache::new();
    let full_cap = Config::default().full_size_cap;
    let text = match query.kind {
        Kind::Regex => format!("/{}/", query.text),
        Kind::Symbol | Kind::Content | Kind::Callers => query.text.to_owned(),
    };
    let flags = crate::Flags {
        kind: (query.kind == Kind::Callers).then_some(Kind::Callers),
        section: None,
        full_cap: Some(full_cap),
        expand: Some(expand),
        full: query.full,
        budget,
    };
    crate::run(&text, walk, flags, &cache).unwrap()
}

/// A printed answer, as the properties read it.
#[derive(Default)]
struct Answer<'a> {
    parts: Vec<Part<'a>>,
    /// Each fence's label and each `[shown above]` target, in print order.
    bodies: Vec<Body<'a>>,
}

/// One name's part of an answer: its header and the hits under it.
struct Part<'a> {
    name: &'a str,
    /// How many hits the header says the part shows, and how many there are.
    claimed: usize,
    total: usize,
    headings: Vec<Heading<'a>>,
    entries: Vec<Entry<'a>>,
    /// The fences and `[shown above]` pointers the part shows.
    bodies: usize,
    /// The file overviews and second hops the part shows.
    sections: usize,
    /// Its location list's heading and rows, when it has one.
    list: Option<(&'a str, Vec<&'a str>)>,
    /// The hits, location rows, bodies and sections its `... truncated:`
    /// line counts.
    left_out: Option<[usize; 4]>,
}

/// A facet heading, with what it claims and what stands under it.
struct Heading<'a> {
    line: &'a str,
    claimed: usize,
    hits: usize,
}

/// One printed entry: a file and the lines of its hits, one or several.
struct Entry<'a> {
    path: &'a str,
    lines: Vec<&'a str>,
    /// How many hits the entry holds: one per line listed, or for usages
    /// collapsed into one entry, one per line each run of `lines` spans.
    hits: usize,
    fenced: bool,
    /// What the heading says in brackets, or a test's line.
    label: &'a str,
    /// The source lines under the heading, each with its number.
    source: Vec<(u32, &'a str)>,
}

impl Entry<'_> {
    /// Where each hit of the entry is: each line of a group, or the range of
    /// a definition.
    fn places(&self) -> Vec<String> {
        let runs = self.lines.iter().filter_map(|run| span_of(run));
        if self.lines.len() == self.hits {
            return self.lines.iter().map(ToString::to_string).collect();
        }
        runs.flat_map(LineRange::numbers)
            .map(|n| n.to_string())
            .collect()
    }
}

enum Body<'a> {
    Fence(&'a str),
    Above(&'a str),
}

impl Answer<'_> {
    fn hits(&self) -> usize {
        self.parts
            .iter()
            .flat_map(|p| &p.entries)
            .map(|e| e.hits)
            .sum()
    }

    /// Each hit shown, and each hit shown with a fence, as `name path:line`.
    fn shown(&self) -> (HashSet<String>, HashSet<String>) {
        let (mut shown, mut fenced) = (HashSet::new(), HashSet::new());
        for part in &self.parts {
            for entry in &part.entries {
                for line in entry.places() {
                    let hit = format!("`{}` {}:{line}", part.name, entry.path);
                    if entry.fenced {
                        fenced.insert(hit.clone());
                    }
                    shown.insert(hit);
                }
            }
        }
        (shown, fenced)
    }
}

/// Reads `answer` line by line; a fence's lines are code, never structure.
fn read(answer: &str) -> Answer<'_> {
    let mut read = Answer::default();
    let mut in_fence = false;
    let mut in_list = false;
    for line in answer.lines() {
        if let Some(label) = line.strip_prefix("```") {
            if !in_fence {
                read.bodies.push(Body::Fence(label));
                if let Some(part) = read.parts.last_mut() {
                    part.bodies += 1;
                    if let Some(entry) = part.entries.last_mut() {
                        entry.fenced = true;
                    }
                }
            }
            in_fence = !in_fence;
            continue;
        }
        if let Some(entry) = read.parts.last_mut().and_then(|p| p.entries.last_mut()) {
            entry.source.extend(source_line(line, in_fence, entry));
        }
        if in_fence {
            continue;
        }
        if let Some(part) = read.parts.last_mut() {
            if list_heading(line) {
                part.list = Some((line, Vec::new()));
                in_list = true;
                continue;
            }
            in_list &= !line.is_empty();
            if let (true, Some((_, rows))) = (in_list, &mut part.list) {
                // The line that says how to see more is no row.
                if !line.contains("Narrow with scope or glob") {
                    rows.push(line);
                }
                continue;
            }
        }
        if let Some((name, claimed, total)) = header(line) {
            read.parts.push(Part {
                name,
                claimed,
                total,
                headings: Vec::new(),
                entries: Vec::new(),
                bodies: 0,
                sections: 0,
                list: None,
                left_out: None,
            });
        } else if let Some(target) = shown_above(line) {
            read.bodies.push(Body::Above(target));
            if let Some(part) = read.parts.last_mut() {
                part.bodies += 1;
            }
        } else if let Some(part) = read.parts.last_mut() {
            if line.starts_with("## File overview: ") || line == "-- impact (2nd hop) --" {
                part.sections += 1;
            } else if let Some(left) = left_out(line) {
                part.left_out = Some(left);
            } else if let Some(claimed) = heading(line) {
                part.headings.push(Heading {
                    line,
                    claimed,
                    hits: 0,
                });
            } else if let Some(entry) = entry(line) {
                if let Some(heading) = part.headings.last_mut() {
                    heading.hits += entry.hits;
                }
                part.entries.push(entry);
            }
        }
    }
    read
}

/// The source line `line` shows of `entry`, with its number: `  12 | text` in
/// a fence, where `>` marks a call's, `-> [12]   text` under a search hit's
/// heading, and `-> text` under a call site's, whose heading numbers it.
fn source_line<'a>(line: &'a str, in_fence: bool, entry: &Entry<'_>) -> Option<(u32, &'a str)> {
    if in_fence {
        let line = line.strip_prefix("> ").unwrap_or(line);
        let (n, text) = line.split_once(" | ")?;
        return Some((n.trim().parse().ok()?, text));
    }
    let line = line.strip_prefix("-> ")?;
    if entry.label.starts_with("[caller: ") {
        return Some((entry.lines.first()?.parse().ok()?, line));
    }
    let (n, text) = line.strip_prefix('[')?.split_once("]   ")?;
    Some((n.parse().ok()?, text))
}

/// A part's header, `# Search: "q" in … — k of T matches …` or
/// `# Callers of "q" in … — T call sites`: the name, and how many hits it
/// says are shown (`k`, or `T` when all are, or none) and were found.
fn header(line: &str) -> Option<(&str, usize, usize)> {
    let rest = line
        .strip_prefix("# Search: \"")
        .or_else(|| line.strip_prefix("# Callers of \""))?;
    let (name, rest) = rest.split_once('"')?;
    let (_, count) = rest.rsplit_once(" — ")?;
    let mut words = count.split(' ');
    let shown = words.next()?.parse().unwrap_or(0);
    let total = match words.next() {
        Some("of") => words.next()?.parse().ok()?,
        _ => shown,
    };
    Some((name, shown, total))
}

/// Whether `line` opens a location list, in any of its forms.
fn list_heading(line: &str) -> bool {
    ["Every location", "Locations in", "Files by", "First "]
        .iter()
        .any(|form| {
            line.strip_prefix("## ")
                .is_some_and(|text| text.starts_with(form))
        })
}

/// A facet heading, `## Definitions (2)` or `## Usages — other (1/1454)`:
/// how many hits it says stand under it.
fn heading(line: &str) -> Option<usize> {
    let (_, count) = line
        .strip_prefix("## ")?
        .strip_suffix(')')?
        .rsplit_once('(')?;
    count.split('/').next()?.parse().ok()
}

/// The line that opens a hit: `### path:12-40 [definition]`,
/// `### path:3,22-30 [10 usages …]`, a call site `## path:4 [caller: f]`,
/// or a test `  path:3 — text`. A definition's range is one hit; a run in
/// a group of usages is one hit per line.
fn entry(line: &str) -> Option<Entry<'_>> {
    let (at, rest) = line
        .strip_prefix("### ")
        .or_else(|| line.strip_prefix("## "))
        .or_else(|| line.strip_prefix("  "))?
        .split_once(' ')?;
    if !(rest.starts_with('[') || rest.starts_with("— ")) {
        return None;
    }
    let (path, lines) = at.rsplit_once(':')?;
    let lines: Vec<&str> = lines.split(',').collect();
    let numbers = |l: &&str| !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit() || b == b'-');
    if !lines.iter().all(numbers) {
        return None;
    }
    let grouped = rest
        .strip_prefix('[')
        .and_then(|label| label.split(' ').next())
        .is_some_and(|count| count.parse::<usize>().is_ok());
    let hits = if grouped {
        lines.iter().filter_map(|run| span_len(run)).sum()
    } else {
        lines.len()
    };
    let test = rest.strip_prefix("— ");
    let source = test.and_then(|text| Some((lines.first()?.parse().ok()?, text)));
    Some(Entry {
        path,
        lines,
        hits,
        fenced: false,
        label: rest,
        source: source.into_iter().collect(),
    })
}

/// `... truncated: 9 matches, 2 expansions and 1 section left out (budget: …`:
/// the hits, location rows, bodies and sections it counts. A line that names
/// no budget counts what no budget shows.
fn left_out(line: &str) -> Option<[usize; 4]> {
    let (what, _) = line
        .strip_prefix("... truncated: ")?
        .split_once(" left out (budget: ")?;
    let mut counts = [0; 4];
    for item in what.split(", ").flat_map(|item| item.split(" and ")) {
        let (n, noun) = item.split_once(' ')?;
        let kind = match noun {
            "location row" | "location rows" => 1,
            "expansion" | "expansions" => 2,
            "section" | "sections" => 3,
            _ => 0,
        };
        counts[kind] += n.parse::<usize>().ok()?;
    }
    Some(counts)
}

/// The lines of `a-b` or `a`.
fn span_of(run: &str) -> Option<LineRange> {
    let (start, end) = run.split_once('-').unwrap_or((run, run));
    LineRange::new(start.parse().ok()?, end.parse().ok()?)
}

/// How many lines `a-b` or `a` spans.
fn span_len(run: &str) -> Option<usize> {
    Some(span_of(run)?.count() as usize)
}

/// `[shown above] path:12-40 text`: the range it points up at.
fn shown_above(line: &str) -> Option<&str> {
    line.strip_prefix("[shown above] ")?.split(' ').next()
}

/// Whether a fence labelled `path:a-b` holds `path:c-d`.
fn covers(fence: &str, target: &str) -> bool {
    match (span(fence), span(target)) {
        (Some((path, shown)), Some((at, wanted))) => path == at && shown.holds_all(wanted),
        _ => false,
    }
}

/// `path:a-b` as its path and its lines.
fn span(at: &str) -> Option<(&str, LineRange)> {
    let (path, lines) = at.rsplit_once(':')?;
    let (start, end) = lines.split_once('-')?;
    let lines = LineRange::new(start.parse().ok()?, end.parse().ok()?)?;
    Some((path, lines))
}

/// P1: the answer fits its budget, or it is its floor: each part's header
/// and the line that says what was left out, and no hit, body or section.
fn p1_fits(answer: &str, budget: Option<u64>) -> Vec<String> {
    let budget = budget.unwrap_or(DEFAULT_BUDGET);
    let read = read(answer);
    let floor = read.parts.iter().all(|part| {
        part.entries.is_empty()
            && part.list.is_none()
            && part.bodies + part.sections == 0
            && part.left_out.is_some()
    });
    if fits(answer, budget) || floor {
        return Vec::new();
    }
    vec![format!(
        "{} tokens with {} hits",
        estimate_tokens(answer.len() as u64),
        read.hits()
    )]
}

/// P2: each header's count and each facet heading's count equal the hits
/// under them, and no heading stands over nothing.
fn p2_counts(answer: &str) -> Vec<String> {
    let mut found = Vec::new();
    for part in read(answer).parts {
        let hits: usize = part.entries.iter().map(|e| e.hits).sum();
        if hits != part.claimed {
            found.push(format!(
                "the header of `{}` counts {} hits over {hits}",
                part.name, part.claimed
            ));
        }
        for heading in part.headings {
            if heading.hits != heading.claimed || heading.hits == 0 {
                found.push(format!(
                    "`{}` stands over {} hits",
                    heading.line, heading.hits
                ));
            }
        }
    }
    found
}

/// Each row of a location list in `answer`, under its name.
fn rows(answer: &str) -> HashSet<String> {
    let parts = read(answer).parts;
    let rows = parts.iter().filter_map(|part| {
        let (_, rows) = part.list.as_ref()?;
        Some(rows.iter().map(|row| format!("`{}` {row}", part.name)))
    });
    rows.flatten().collect()
}

/// P3: the hits shown, those shown with a fence, and the rows of a location
/// list at a budget are among those at a larger one.
fn p3_grows(smaller: &str, larger: &str) -> Vec<String> {
    let (shown, fenced) = read(smaller).shown();
    let (more_shown, more_fenced) = read(larger).shown();
    let (rows, more_rows) = (rows(smaller), rows(larger));
    let mut lost: Vec<String> = shown
        .difference(&more_shown)
        .chain(rows.difference(&more_rows))
        .map(|hit| format!("loses {hit}"))
        .chain(
            fenced
                .difference(&more_fenced)
                .filter(|hit| more_shown.contains(*hit))
                .map(|hit| format!("loses the fence of {hit}")),
        )
        .collect();
    lost.sort();
    lost
}

/// P4: every name of the query has its header.
fn p4_names(query: Query, answer: &str) -> Vec<String> {
    let parts = read(answer).parts;
    query
        .names()
        .into_iter()
        .filter(|name| !parts.iter().any(|p| p.name == *name))
        .map(|name| format!("`{name}` has no header"))
        .collect()
}

/// P5: every `[shown above]` names a fence printed earlier.
fn p5_points_up(answer: &str) -> Vec<String> {
    let bodies = read(answer).bodies;
    bodies
        .iter()
        .enumerate()
        .filter_map(|(i, body)| match body {
            Body::Above(target)
                if !bodies[..i]
                    .iter()
                    .any(|b| matches!(b, Body::Fence(label) if covers(label, target))) =>
            {
                Some(format!(
                    "`[shown above] {target}` names no fence printed earlier"
                ))
            }
            _ => None,
        })
        .collect()
}

/// P6: each part's `... truncated:` line counts the hits, location rows,
/// bodies and sections the whole answer's part shows and this one does not, and a part
/// without one shows all the whole one does.
fn p6_left_out(answer: &str, whole: &str) -> Vec<String> {
    let whole = read(whole).parts;
    let mut found = Vec::new();
    for part in read(answer).parts {
        let Some(all) = whole.iter().find(|w| w.name == part.name) else {
            found.push(format!("`{}` is not in the whole answer", part.name));
            continue;
        };
        let shown = |p: &Part<'_>| {
            let hits = p.entries.iter().map(|e| e.hits).sum();
            let rows = p.list.as_ref().map_or(0, |(_, rows)| rows.len());
            [hits, rows, p.bodies, p.sections]
        };
        let (kept, all_shown) = (shown(&part), shown(all));
        let expected: [usize; 4] = std::array::from_fn(|i| all_shown[i] - kept[i]);
        if part.left_out.unwrap_or_default() != expected {
            found.push(format!(
                "`{}` says {:?} left out of {all_shown:?}, shows {kept:?}",
                part.name, part.left_out
            ));
        }
    }
    found
}

/// P7: a part that shows fewer hits than it found lists where they are,
/// unless a budget cut it, and one that shows them all lists nothing. The list's heading is true of its rows: "every location" stands
/// over lines, as many as there are hits and each hit shown among them, and
/// counts add up to the hits when it names every file. The lists of one
/// answer cost at most 1,000 tokens.
fn p7_lists(answer: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut bytes = 0;
    for part in read(answer).parts {
        let name = part.name;
        let Some((heading, rows)) = &part.list else {
            // P6 holds that a cut part counts the rows it left out.
            if part.claimed < part.total && part.left_out.is_none() {
                found.push(format!("`{name}` does not say where its hits are"));
            }
            continue;
        };
        bytes += heading.len() + rows.iter().map(|row| row.len() + 1).sum::<usize>();
        if part.left_out.is_none() && part.claimed == part.total {
            found.push(format!("`{name}` lists what it shows"));
        }
        if !heading_is_true(heading, rows, part.total) {
            found.push(format!("`{name}`: `{heading}` over {rows:?}"));
        }
        if heading.starts_with(EVERY) {
            let listed: Vec<_> = rows.iter().flat_map(|row| places(row)).collect();
            for entry in &part.entries {
                for run in entry.lines.iter().filter_map(|run| span_of(run)) {
                    if !listed.iter().any(|&(path, listed)| {
                        path == entry.path && run.numbers().any(|line| listed.holds(line))
                    }) {
                        let from = run.first();
                        found.push(format!("{}:{from} is shown, not listed", entry.path));
                    }
                }
            }
        }
    }
    if estimate_tokens(bytes as u64) > 1_000 {
        found.push(format!("the lists take {bytes} bytes"));
    }
    found
}

const EVERY: &str = "## Every location";

/// Whether `rows` are what `heading` says of them, in a part of `total`
/// hits, no two of them on one line.
fn heading_is_true(heading: &str, rows: &[&str], total: usize) -> bool {
    let lines = rows.iter().flat_map(|row| places(row));
    let lines: u32 = lines.map(|(_, run)| run.count()).sum();
    let counts: Vec<usize> = rows.iter().filter_map(|row| count(row)).collect();
    let all_count = counts.len() == rows.len();
    if let Some((_, first)) = heading.split_once("irst ") {
        let kept = first.split(' ').next().and_then(|n| n.parse().ok());
        return kept == Some(rows.len()) && all_count == heading.contains(" by number of ");
    }
    if heading.starts_with(EVERY) {
        counts.is_empty() && lines as usize == total
    } else {
        all_count && counts.iter().sum::<usize>() == total
    }
}

/// A list row `path:12,40-42` as its path and each run of lines.
fn places(row: &str) -> Vec<(&str, LineRange)> {
    let Some((path, lines)) = row.rsplit_once(':') else {
        return Vec::new();
    };
    let runs = lines.split(',').filter_map(span_of);
    runs.map(|run| (path, run)).collect()
}

/// A list row `path (37)`: how many hits the file has.
fn count(row: &str) -> Option<usize> {
    row.strip_suffix(')')?.rsplit_once(" (")?.1.parse().ok()
}

/// P8: each hit's line is in the answer, under the heading that gives its
/// place, as the file has it. A definition's heading gives its range, so
/// there the line is one of the range that holds a word of the query.
fn p8_matched_lines(query: Query, answer: &str, scope: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut check = |entry: &Entry<'_>| {
        let path = scope.join(entry.path);
        let text = tilth_core::program::source::read_source(&path)
            .unwrap()
            .unwrap();
        let file: Vec<&str> = text.lines().collect();
        for (n, line) in &entry.source {
            if file[*n as usize - 1].trim() != line.trim() {
                found.push(format!("{}:{n} is not `{line}`", entry.path));
            }
        }
        let defines = ["[definition", "[impl"]
            .iter()
            .any(|kind| entry.label.starts_with(kind));
        for run in entry.lines.iter().filter_map(|run| span_of(run)) {
            let shows = |n: u32| entry.source.iter().any(|(at, _)| *at == n);
            let names = |line: &str| {
                let mut words = query.text.split([',', ':']).filter(|w| !w.is_empty());
                words.any(|word| line.contains(word))
            };
            let held = if defines {
                run.numbers()
                    .any(|n| shows(n) && names(file[n as usize - 1]))
            } else {
                run.numbers().all(shows)
            };
            if !held {
                found.push(format!("{}:{run:?} has no line", entry.path));
            }
        }
    };
    let parts = read(answer).parts;
    parts.iter().flat_map(|p| &p.entries).for_each(&mut check);
    found
}

/// P9: the scope a heading names is the innermost one of each of its hits,
/// and hits that share a heading are in one scope, not in two of one name.
fn p9_labels(answer: &str, scope: &Path) -> Vec<String> {
    let cache = OutlineCache::new();
    let mut found = Vec::new();
    for entry in read(answer).parts.iter().flat_map(|p| &p.entries) {
        let Some((_, label)) = entry
            .label
            .strip_prefix('[')
            .and_then(|label| label.strip_suffix(']'))
            .filter(|label| label.contains("usage") || label.contains("match"))
            .map(|label| label.split_once(" in ").unwrap_or((label, "")))
        else {
            continue;
        };
        let runs = entry.lines.iter().filter_map(|run| span_of(run));
        let parsed = enrich::parsed(&scope.join(entry.path), &cache);
        let scopes: Vec<_> = runs
            .flat_map(LineRange::numbers)
            .map(|n| enclosing_definition_at(parsed.as_ref()?, n))
            .collect();
        for around in &scopes {
            let holds = around
                .as_ref()
                .map_or(String::new(), |s| format!("{} {}", s.kind, s.path));
            if holds != label || *around != scopes[0] {
                found.push(format!("{} {:?}: {holds}", entry.path, entry.lines));
            }
        }
    }
    found
}

/// The queries P8 and P9 read: the specification's, and some whose hits
/// stand several to a function and to a file, in long files.
fn placed_queries() -> impl Iterator<Item = Query> {
    QUERIES.into_iter().chain([
        Query::new("let step_1", Kind::Content),
        Query::new("submit", Kind::Symbol),
        Query::new("submit(", Kind::Content),
        Query::new(r"part_\d+ = submit", Kind::Regex),
        Query::new("ctx.id", Kind::Content),
        Query::new("submit,enqueue", Kind::Callers),
        Query {
            full: true,
            ..Query::new("submit", Kind::Symbol)
        },
        Query::new("print", Kind::Regex),
        Query::new("nested", Kind::Symbol),
        Query::new("nested(", Kind::Content),
        Query::new(r"^nested\(", Kind::Regex),
        Query::new("nested,submit", Kind::Callers),
    ])
}

/// The tree, and in it files whose hits stand in several functions of one
/// module or class, in two functions of one name, and at the top level
/// further apart than two slots show.
fn placed_tree() -> Tree {
    let tree = Tree::new();
    let calls = |f: &str| format!("{f} {{\n    nested(1);\n    nested(2);\n}}\n\n");
    let filler = lines(60, |i| format!("// Line {i} of a long file.\n"));
    let functions: String = ["fn a()", "fn b()", "fn c()"].map(calls).concat();
    tree.write(
        "core/nested.rs",
        &format!("mod inner {{\n{functions}}}\n{filler}"),
    );
    let overloads: String = ["void run(int a)", "void run(long a)"].map(calls).concat();
    tree.write(
        "core/Nested.java",
        &format!("class Nested {{\n{overloads}}}\n{filler}"),
    );
    tree.write(
        "core/nested.js",
        &format!("nested(1);\n{filler}nested(2);\n{filler}nested(3);\n"),
    );
    tree
}

/// One of `placed_queries`, whole, at one `expand`.
struct Placed {
    query: Query,
    expand: usize,
    answer: String,
}

/// Checks `check` on every one of `placed_queries` at each `expand`, each
/// answered once for the tests here.
fn each_placed(property: &str, check: impl Fn(Query, &str, &Path) -> Vec<String>) {
    static PLACED: OnceLock<(Tree, Vec<Placed>)> = OnceLock::new();
    let (tree, answers) = PLACED.get_or_init(|| {
        let tree = placed_tree();
        let runs = placed_queries().flat_map(|query| [0, 2, 50].map(|expand| (query, expand)));
        let answers = runs
            .map(|(query, expand)| Placed {
                query,
                expand,
                answer: cli(query, &tree.scope, expand, Some(1_000_000)),
            })
            .collect();
        (tree, answers)
    });
    let faults: Vec<_> = answers
        .iter()
        .map(|placed| {
            let Placed {
                query,
                expand,
                answer,
            } = placed;
            assert!(!answer.contains(" left out (budget: "), "{answer}");
            let at = format!("`{}` at expand {expand}", query.text);
            (at, check(*query, answer, &tree.scope))
        })
        .collect();
    verdict(property, faults.len(), &faults);
}

/// The sweep's `expand`: the MCP default, which the reproductions of #553 used.
const EXPAND: usize = 2;

/// 100 to 3,000 tokens in steps of 50, then none, in rising order.
fn budgets() -> impl Iterator<Item = Option<u64>> {
    (100..=3000).step_by(50).map(Some).chain([None])
}

struct Run {
    query: Query,
    budget: Option<u64>,
    answer: String,
}

impl Run {
    fn at(&self) -> String {
        let budget = self
            .budget
            .map_or_else(|| "no budget".to_owned(), |b| format!("budget {b}"));
        format!("`{}` at {budget}", self.query.text)
    }
}

/// Every query at every budget through the CLI, run once for all the
/// tests here; one thread per query.
fn sweep() -> &'static [Run] {
    static SWEEP: OnceLock<Vec<Run>> = OnceLock::new();
    SWEEP.get_or_init(|| {
        let tree = Tree::new();
        std::thread::scope(|threads| {
            let queries: Vec<_> = QUERIES
                .map(|query| {
                    let scope = &tree.scope;
                    threads.spawn(move || {
                        budgets()
                            .map(|budget| Run {
                                query,
                                budget,
                                answer: cli(query, scope, EXPAND, budget),
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .into_iter()
                .collect();
            queries
                .into_iter()
                .flat_map(|q| q.join().unwrap())
                .collect()
        })
    })
}

/// Fails, naming each fault, when any run in `faults` found one.
fn verdict(property: &str, runs: usize, faults: &[(String, Vec<String>)]) {
    const SHOWN: usize = 12;
    let failing: Vec<_> = faults
        .iter()
        .filter(|(_, found)| !found.is_empty())
        .collect();
    if failing.is_empty() {
        return;
    }
    let mut report = format!("{property} fails in {} of {runs} runs:", failing.len());
    for (at, found) in failing.iter().take(SHOWN) {
        write!(report, "\n  {at}: {}", found.join("; ")).unwrap();
    }
    if failing.len() > SHOWN {
        write!(report, "\n  and {} more", failing.len() - SHOWN).unwrap();
    }
    panic!("{report}");
}

/// Checks `check` on every run of the sweep.
fn each_run(property: &str, check: impl Fn(&Run) -> Vec<String>) {
    let runs = sweep();
    let faults: Vec<_> = runs.iter().map(|run| (run.at(), check(run))).collect();
    verdict(property, runs.len(), &faults);
}

/// The reader counts a group of usages by the lines its runs span, and a
/// definition's range as one hit.
#[test]
fn the_reader_counts_each_line_of_a_grouped_run_as_a_hit() {
    let hits = |line| entry(line).map(|e| e.hits);
    let grouped = "### core/engine.rs:13,22-30 [10 usages in function Engine.run]";
    assert_eq!(hits(grouped), Some(10));
    assert_eq!(hits("### core/engine.rs:10-130 [definition]"), Some(1));
    assert_eq!(hits("### a.rs:3,9 [2 usages]"), Some(2));
    assert_eq!(hits("## a.rs:4 [caller: f]"), Some(1));
}

#[test]
fn p1_every_answer_fits_its_budget_or_holds_no_hit() {
    each_run("P1", |run| p1_fits(&run.answer, run.budget));
}

#[test]
fn p2_every_count_equals_the_hits_under_it() {
    each_run("P2", |run| p2_counts(&run.answer));
}

#[test]
fn p3_a_larger_budget_shows_every_hit_and_fence_a_smaller_one_did() {
    let runs = sweep();
    let faults: Vec<_> = runs
        .windows(2)
        .filter(|pair| pair[0].query.text == pair[1].query.text)
        .map(|pair| {
            let at = format!("{} → {}", pair[0].at(), pair[1].at());
            (at, p3_grows(&pair[0].answer, &pair[1].answer))
        })
        .collect();
    verdict("P3", faults.len(), &faults);
}

#[test]
fn p4_every_name_of_a_several_name_query_has_its_header() {
    let several: Vec<_> = sweep()
        .iter()
        .filter(|r| r.query.names().len() > 1)
        .collect();
    let faults: Vec<_> = several
        .iter()
        .map(|run| (run.at(), p4_names(run.query, &run.answer)))
        .collect();
    verdict("P4", several.len(), &faults);
}

#[test]
fn p5_every_shown_above_names_a_fence_printed_earlier() {
    each_run("P5", |run| p5_points_up(&run.answer));
}

#[test]
fn p6_each_left_out_count_is_the_whole_answer_less_this_one() {
    let runs = sweep();
    let whole = |query: Query| {
        runs.iter()
            .find(|r| r.query.text == query.text && r.budget.is_none())
            .map(|r| r.answer.as_str())
            .unwrap()
    };
    assert!(
        QUERIES
            .iter()
            .all(|q| !whole(*q).contains(" left out (budget: "))
    );
    each_run("P6", |run| p6_left_out(&run.answer, whole(run.query)));
}

#[test]
fn p7_a_part_that_does_not_show_every_hit_says_where_they_are() {
    each_run("P7", |run| p7_lists(&run.answer));
}

#[test]
fn p8_every_hit_shows_its_line_where_its_heading_says() {
    each_placed("P8", p8_matched_lines);
}

#[test]
fn p9_a_heading_names_the_innermost_scope_of_each_of_its_hits() {
    each_placed("P9", |_, answer, scope| p9_labels(answer, scope));
}

/// Below its floor, a CLI answer is each name's header and the fit's line
/// under it: the door cuts nothing after the fit.
#[test]
fn below_its_floor_a_cli_answer_is_each_header_and_the_fit_s_line() {
    let query = Query::new("Router,Context,Engine", Kind::Symbol);
    let answer = cli(query, &Tree::new().scope, EXPAND, Some(50));
    assert_floor(query, &answer);
}

/// `answer` is the floor of `query`'s answer: a header for each name, each
/// with the fit's left-out line and nothing else, the last line one of them.
pub(crate) fn assert_floor(query: Query, answer: &str) {
    let parts = read(answer).parts;
    assert!(p4_names(query, answer).is_empty(), "{answer}");
    assert!(
        parts
            .iter()
            .all(|part| part.entries.is_empty() && part.left_out.is_some()),
        "{answer}"
    );
    assert!(
        left_out(answer.lines().last().unwrap_or_default()).is_some(),
        "{answer}"
    );
}

#[test]
fn a_three_name_search_at_1500_keeps_every_name() {
    let query = Query::new("Router,Context,Engine", Kind::Symbol);
    let answer = cli(query, &Tree::new().scope, EXPAND, Some(1500));
    let found = p4_names(query, &answer);
    assert!(found.is_empty(), "{}\n\n{answer}", found.join("; "));
}

#[test]
fn a_tight_budget_header_counts_only_the_hits_shown() {
    let query = Query::new("Context", Kind::Symbol);
    let answer = cli(query, &Tree::new().scope, EXPAND, Some(150));
    let found = p2_counts(&answer);
    assert!(found.is_empty(), "{}\n\n{answer}", found.join("; "));
}

#[test]
fn handle_at_850_shows_every_hit_it_showed_at_800() {
    let tree = Tree::new();
    let query = Query {
        full: true,
        ..Query::new("Handle", Kind::Symbol)
    };
    let at = |budget| cli(query, &tree.scope, EXPAND, Some(budget));
    let (smaller, larger) = (at(800), at(850));
    let found = p3_grows(&smaller, &larger);
    assert!(
        found.is_empty(),
        "{}\n\n{smaller}\n\n{larger}",
        found.join("; ")
    );
}

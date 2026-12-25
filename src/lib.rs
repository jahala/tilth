//! The `tilth` program as its command line and its MCP server call it.
//! [`run`] answers one query of the command line: it reads the file, lists
//! the glob or searches.

#![forbid(unsafe_code)]

pub(crate) mod anchor;
pub(crate) mod blast;
pub(crate) mod classify;
pub mod config;
pub mod deps;
pub mod diag;
pub mod diff;
pub mod error;
pub mod exit;
pub(crate) mod fit;
pub(crate) mod folders;
pub(crate) mod format;
pub(crate) mod git;
pub mod grok;
pub mod install;
pub(crate) mod list;
pub mod mcp;
pub mod overview;
pub(crate) mod read;
pub mod scope;
pub(crate) mod search;
pub(crate) mod strip;
pub(crate) mod timeout;
pub(crate) mod types;
pub(crate) mod util;
pub(crate) mod write;

/// Re-exports for the fuzz harness. Not stable; do not depend on this.
/// Items here are only `pub` so `fuzz/fuzz_targets/*.rs` can reach them
/// without us widening the rest of the crate's pub(crate) surface.
#[doc(hidden)]
pub mod __fuzz {
    use std::collections::HashSet;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use crate::anchor::Anchor;
    use crate::fit::DEFAULT_BUDGET;
    use crate::timeout::{ThreadTracker, TimeLimit};
    use crate::write::edit::Edit;
    use crate::write::place::Boundary;
    use crate::write::print::print;
    use crate::write::{self, Call, Entry, Op};
    use tilth_core::{BloomFilterCache, FileType, WalkConfig};

    use crate::read::outline::Outline;
    pub use crate::read::outline::code::outline;
    pub use tilth_core::{DataFormat, Lang, LineRange};

    /// The lines `strip_noise` leaves out of `content`, the text of a file at
    /// `path`. None for a file that is not code.
    #[must_use]
    pub fn strip_noise(content: &str, path: &Path, range: LineRange) -> HashSet<u32> {
        let FileType::Code(lang) = tilth_core::detect_file_type(path) else {
            return HashSet::new();
        };
        tilth_core::Parsed::new(content.to_owned(), lang).map_or_else(HashSet::new, |parsed| {
            crate::strip::strip_noise(&parsed, path, range)
        })
    }

    /// The outline of `content` as a test file in `lang`: the path's name
    /// makes it one, whatever the language.
    #[must_use]
    pub fn test_outline(content: &str, lang: Lang, max_lines: usize) -> String {
        let path = Path::new("fuzzed.test.js");
        crate::read::outline::generate(path, FileType::Code(lang), content, max_lines)
    }

    /// The outline of `content` as a data file in `format`.
    #[must_use]
    pub fn data_outline(content: &str, format: DataFormat) -> Option<String> {
        let rows = crate::read::outline::data::Rows::of(content, format)?;
        Some(crate::read::outline::shown(
            "",
            &Outline::Data(&rows),
            0,
            crate::fit::Room::whole(u64::MAX),
        ))
    }

    /// Wrapper: same pattern for `parse_unified_diff`.
    /// Returns unit because the fuzz target doesn't introspect the result.
    pub fn parse_unified_diff(raw: &str) {
        let _ = crate::diff::parse::parse_unified_diff(raw);
    }

    /// Replace lines `start..=end` (from 1) of the file at `path` with
    /// `content`, through the engine `tilth_write` runs, anchored to the
    /// lines of `text` as a read of the file shows them.
    pub fn edit_lines(
        path: &Path,
        text: &str,
        start: u32,
        end: u32,
        content: &str,
    ) -> Result<(), String> {
        let anchor = |line: u32| {
            let shown = text.lines().nth(line.checked_sub(1)? as usize)?;
            Some(Anchor::of(line, shown))
        };
        let (Some(start), Some(end)) = (anchor(start), anchor(end)) else {
            return Err(format!("lines {start}-{end} are not all lines of the text"));
        };
        let edit = Edit {
            start,
            end,
            content: content.to_owned(),
        };
        let entry = Entry {
            path: path.to_path_buf(),
            given: String::new(),
            op: Ok(Op::Hash(Ok(vec![edit]))),
        };
        let request = write::Request {
            entries: vec![Ok(entry)],
            call: Call {
                boundary: Boundary::of(path.parent(), None),
                server_root: None,
                callers_in: Ok(path.parent().unwrap_or(path).to_path_buf()),
                diff: true,
            },
        };
        let limit = TimeLimit::starting_now(Arc::new(ThreadTracker::new()), Duration::MAX);
        let bloom = Arc::new(BloomFilterCache::new());
        let report = write::write(request, &bloom, WalkConfig::default(), &limit);
        let text = print(&report, DEFAULT_BUDGET);
        if report.is_error() { Err(text) } else { Ok(()) }
    }

    /// `fit::prefix`, whose steps the target makes up.
    pub fn prefix(steps: usize, fits: impl Fn(usize) -> bool) -> Option<usize> {
        crate::fit::prefix(steps, fits)
    }
}

pub use search::Kind;

use crate::error::{Error, QueryFault};
use classify::{Classified, classify, declared};
use search::{Find, Query};
use tilth_core::Walk;
use tilth_core::program::cache::OutlineCache;

/// Matches a callers or several-name search shows the source of when the
/// CLI is given no `--expand`.
const LIST_EXPAND: usize = 2;

/// The CLI's flags that shape one query's answer.
#[derive(Clone, Copy, Debug, Default)]
pub struct Flags<'a> {
    /// `--kind`, or `--callers`: what to search for. `None` leaves it to the
    /// query's shape.
    pub kind: Option<Kind>,
    /// `--section`: the part of a file to read, which makes the query a path.
    pub section: Option<&'a str>,
    /// Read a file whole, up to this many bytes, instead of its smart view:
    /// with `--full`, or when the output is piped.
    pub full_cap: Option<u64>,
    /// `--expand`, `None` without the flag.
    pub expand: Option<usize>,
    /// `--full` as typed, which raises a search's match cap. Piping the
    /// output does not set it.
    pub full: bool,
    /// `--budget`: caps the whole response, a file read's too.
    pub budget: Option<u64>,
}

/// Answer one CLI query: search for the declared kind, read the file a section
/// is asked of, or classify the query, then read the file, list the glob's
/// files, or search.
pub fn run(
    query: &str,
    walk: Walk<'_>,
    flags: Flags<'_>,
    cache: &OutlineCache,
) -> Result<String, Error> {
    let classified = match (flags.kind, flags.section) {
        (Some(kind), _) => Classified::Search(declared(query, kind)?),
        (None, Some(_)) => Classified::Read(walk.scope.join(query)),
        (None, None) => classify(query, walk.scope)?,
    };
    match classified {
        Classified::Read(path) => {
            let show = match (flags.section, flags.full_cap) {
                (Some(range), _) => read::Show::Section {
                    range: range.to_owned(),
                    anchors: false,
                },
                (None, Some(cap)) => read::Show::View {
                    view: read::View::Full {
                        cap,
                        anchors: false,
                    },
                    related: read::Related::Off,
                },
                (None, None) => read::Show::View {
                    view: read::View::Auto { anchors: false },
                    related: read::Related::RelativeTo(walk.scope.to_path_buf()),
                },
            };
            let request = read::Request::One {
                path,
                show,
                budget: flags.budget,
            };
            read::read(&request, cache)
        }
        Classified::Glob(query) => {
            let pattern = globset::Glob::new(query)
                .map_err(|e| Error::InvalidQuery {
                    query: query.to_string(),
                    reason: QueryFault::Syntax(e.to_string()),
                })?
                .compile_matcher();
            // The query is the pattern, so the walk's own glob is not applied.
            let walk = Walk { glob: None, ..walk };
            // A text that is no regex cannot be meant as one, and one with a
            // slash is a path.
            let as_regex = || {
                if query.contains('/') {
                    return 0;
                }
                let found = search::content::search(query, walk, true, None, false);
                found.map_or(0, |found| found.total_found)
            };
            list::list(list::Request {
                ask: list::Ask::Files {
                    pattern,
                    budget: flags.budget.unwrap_or(fit::DEFAULT_BUDGET),
                    as_regex: &as_regex,
                },
                walk,
            })
        }
        Classified::Search(find) => {
            let expand = flags.expand.unwrap_or(match &find {
                Find::Callers(_) => LIST_EXPAND,
                Find::Symbol(names) if names.len() > 1 => LIST_EXPAND,
                _ => 0,
            });
            let budget = flags.budget.unwrap_or(fit::DEFAULT_BUDGET);
            let query = Query {
                find,
                door: search::Door::Cli,
                walk,
                context: None,
                full: flags.full,
                expand,
                budget,
                fallback: None,
            };
            search::answer(&query, cache, &tilth_core::BloomFilterCache::new())
        }
    }
}

/// The map of `walk`'s folder: its tree, a code file with the names it
/// defines, cut to `budget` when there is one.
pub fn map(walk: Walk<'_>, budget: Option<u64>) -> Result<String, Error> {
    list::list(list::Request {
        ask: list::Ask::Map {
            budget: budget.unwrap_or(u64::MAX),
        },
        walk,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use tilth_core::WalkConfig;
    use tilth_core::program::canonical;

    /// 15 files, each carrying one instance of every query shape a search
    /// answers with `expand == 0`, so one fixture covers them all.
    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        for i in 0..15 {
            std::fs::write(
                dir.path().join(format!("file_{i:02}.rs")),
                "// tag 424242\n\
                 // 424242 marks widget, see src/widget.rs\n\
                 pub fn widget() {}\n\
                 pub fn WidgetThing() {}\n",
            )
            .expect("write fixture");
        }
        dir
    }

    /// Every query shape a search answers with `expand == 0`, each labelled
    /// with the route it takes, so a dropped forwarding names itself in the
    /// failure message. "cascade" is the guess cascade, reached by a word and
    /// by a path and accepting at different stages; a phrase's exact and
    /// relaxed stages run different searches; several names take their own
    /// renderer.
    const UNEXPANDED_QUERIES: &[(&str, &str)] = &[
        ("WidgetThing", "Symbol"),
        ("widget", "Guess::Word -> cascade, symbol stage"),
        ("marks", "Guess::Word -> cascade, content stage"),
        ("424242", "Text"),
        ("/4242[0-9]{2}/", "Regex"),
        ("tag 424242", "Guess::Phrase -> exact text"),
        ("widget 424242", "Guess::Phrase -> relaxed regex"),
        ("src/widget.rs", "Guess::Path -> cascade"),
        ("widget,WidgetThing", "several names"),
    ];

    /// Every `# Search: ...` header count in the output. Each reports one
    /// result's `matches.len()` after the cap; multi-symbol emits one header
    /// per symbol, every other shape exactly one.
    fn header_match_counts(output: &str) -> Vec<usize> {
        let counts: Vec<usize> = output
            .lines()
            .filter(|line| line.starts_with("# Search:"))
            .map(|line| {
                let (_, tail) = line.rsplit_once("— ").expect("header count separator");
                tail.split_whitespace()
                    .next()
                    .expect("count token")
                    .parse()
                    .expect("numeric match count")
            })
            .collect();
        assert!(!counts.is_empty(), "no search header in output");
        counts
    }

    /// Three fixture properties are load-bearing for the coverage above and
    /// easy to break by editing the file body. Pin them here so such an edit
    /// fails loudly instead of quietly collapsing three cascade stages into
    /// one.
    #[test]
    fn fixture_keeps_the_cascade_stages_apart() {
        let dir = fixture();
        let scope = dir.path();

        // "widget" is accepted at the symbol stage, so it never falls through.
        let widget = search::symbol::search(
            "widget",
            Walk::new(scope, WalkConfig::default()),
            None,
            false,
        )
        .expect("symbol search");
        assert!(widget.definitions > 0, "widget must have definitions");

        // "marks" has no definition but does have content hits, so it is the
        // only query that exercises the content stage of the cascade.
        let marks = search::symbol::search(
            "marks",
            Walk::new(scope, WalkConfig::default()),
            None,
            false,
        )
        .expect("symbol search");
        assert_eq!(marks.definitions, 0, "marks must have no definition");
        let marks_text = search::content::search(
            "marks",
            Walk::new(scope, WalkConfig::default()),
            false,
            None,
            false,
        )
        .expect("content");
        assert!(marks_text.total_found > 0, "marks must have content hits");

        // "widget 424242" must not appear verbatim, or the multi-word search
        // stops at the exact-phrase stage and never reaches the relaxed regex.
        let phrase = search::content::search(
            "widget 424242",
            Walk::new(scope, WalkConfig::default()),
            false,
            None,
            false,
        )
        .expect("content");
        assert_eq!(phrase.total_found, 0, "the phrase must not match verbatim");
    }

    /// `--expand` adds source to an answer. What was searched and found is the
    /// same without it.
    #[test]
    fn expand_changes_no_header() {
        let dir = fixture();
        let cache = OutlineCache::new();
        let headers = |query: &str, expand: usize| -> Vec<String> {
            let flags = Flags {
                expand: Some(expand),
                ..Flags::default()
            };
            let walk = Walk::new(dir.path(), WalkConfig::default());
            let out = run(query, walk, flags, &cache).expect(query);
            let headers = out.lines().filter(|line| line.starts_with("# Search:"));
            headers.map(str::to_owned).collect()
        };
        for &(query, path) in UNEXPANDED_QUERIES {
            assert_eq!(headers(query, 2), headers(query, 0), "{path}: {query:?}");
        }
    }

    /// Every search of the cascade takes `--full`: each used to receive a
    /// hardcoded `false`, handing back 10 of the up-to-100 matches `--full`
    /// had asked for.
    #[test]
    fn full_at_expand_zero_raises_match_cap_on_every_unexpanded_path() {
        let dir = fixture();
        let cache = OutlineCache::new();
        for &(query, path) in UNEXPANDED_QUERIES {
            let flags = Flags {
                full_cap: Some(Config::default().full_size_cap),
                expand: Some(0),
                full: true,
                ..Flags::default()
            };
            let out = run(
                query,
                Walk {
                    scope: dir.path(),
                    file: None,
                    glob: Some("*.rs"),
                    config: WalkConfig::default(),
                },
                flags,
                &cache,
            )
            .unwrap_or_else(|e| panic!("{path}: {query:?} failed: {e}"));
            for shown in header_match_counts(&out) {
                assert!(
                    shown > 10,
                    "{path}: {query:?} with --full --expand=0 showed {shown} matches, want >10"
                );
            }
        }
    }

    /// The other half of the contract: a piped run reads files whole
    /// (`full = !is_tty`, no `--full` typed), and there the cap must stay at
    /// 10. This is the `piped_invocation_does_not_auto_expand` rule one layer
    /// down, at the place the cap is actually chosen.
    #[test]
    fn a_piped_run_keeps_default_cap() {
        let dir = fixture();
        let cache = OutlineCache::new();
        for &(query, path) in UNEXPANDED_QUERIES {
            let flags = Flags {
                full_cap: Some(Config::default().full_size_cap),
                ..Flags::default()
            };
            let out = run(
                query,
                Walk {
                    scope: dir.path(),
                    file: None,
                    glob: Some("*.rs"),
                    config: WalkConfig::default(),
                },
                flags,
                &cache,
            )
            .unwrap_or_else(|e| panic!("{path}: {query:?} failed: {e}"));
            for shown in header_match_counts(&out) {
                assert!(
                    shown <= 10,
                    "{path}: {query:?} piped without --full showed {shown} matches, want at most 10"
                );
            }
        }
    }

    #[test]
    fn without_expand_flag_a_list_of_names_and_callers_show_source() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("lib.rs"),
            "pub fn alpha() {}\npub fn beta() {\n    alpha();\n}\n",
        )
        .expect("write fixture");
        let walk = || Walk::new(dir.path(), WalkConfig::default());
        let cache = OutlineCache::new();
        let several = run("alpha,beta", walk(), Flags::default(), &cache).expect("several names");
        let callers = Flags {
            kind: Some(Kind::Callers),
            ..Flags::default()
        };
        let callers = run("alpha", walk(), callers, &cache).expect("callers");
        assert!(several.contains("```"), "{several}");
        assert!(callers.contains("```"), "{callers}");
    }

    /// A piped read takes the full-read path with no `--full` and no
    /// `full=true` passed, so the banner over the size cap must not name
    /// either. It used to say "full=true skipped" (#390).
    #[test]
    fn piped_read_over_cap_names_no_parameter() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.rs");
        std::fs::write(&path, "pub fn first() {}\n\npub fn second() {}\n").unwrap();
        let cache = OutlineCache::new();
        let flags = Flags {
            full_cap: Some(10),
            ..Flags::default()
        };
        let out = run(
            path.to_str().unwrap(),
            Walk {
                scope: dir.path(),
                file: None,
                glob: None,
                config: WalkConfig::default(),
            },
            flags,
            &cache,
        )
        .unwrap();
        assert!(
            out.contains("> **full read skipped**: file is") && !out.contains("full=true"),
            "{out}"
        );
    }

    /// A word or phrase that matches nothing is a search with no results,
    /// not a missing path. It used to fail with `not found: <scope>/<query>`
    /// and exit 2, as if the query named a file.
    #[test]
    fn zero_hit_search_says_no_matches() {
        let dir = fixture();
        let cache = OutlineCache::new();
        for query in ["zzqqxx", "zzqq xxyy"] {
            let out = run(
                query,
                Walk::new(dir.path(), WalkConfig::default()),
                Flags::default(),
                &cache,
            )
            .unwrap_or_else(|e| panic!("{query:?} must not be an error, got: {e}"));
            assert!(
                out.starts_with(&format!("# Search: \"{query}\" in "))
                    && out.contains("— 0 matches"),
                "{query:?}: {out}"
            );
            assert!(!out.contains("not found"), "{query:?}: {out}");
        }
    }

    /// A name close to an existing file keeps its did-you-mean, now as a hint
    /// under the empty result.
    #[test]
    fn zero_hit_search_keeps_the_file_name_hint() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("config"), "x\n").unwrap();
        let cache = OutlineCache::new();
        let out = run(
            "confg",
            Walk::new(dir.path(), WalkConfig::default()),
            Flags::default(),
            &cache,
        )
        .expect("no error");
        assert!(out.contains("— 0 matches"), "{out}");
        assert!(
            out.contains("config"),
            "the hint must name the close file: {out}"
        );
    }

    /// A path-shaped query that names no file still says so: there the
    /// query really is a missing path.
    #[test]
    fn zero_hit_path_query_still_reports_the_missing_path() {
        let dir = fixture();
        let cache = OutlineCache::new();
        let err = run(
            "src/nothing_here.rs",
            Walk::new(dir.path(), WalkConfig::default()),
            Flags::default(),
            &cache,
        )
        .expect_err("a missing path is an error");
        assert!(err.to_string().starts_with("not found: "), "{err}");
    }

    /// The `> Related:` line under an outlined read named the first eight
    /// local imports and said nothing of the rest.
    #[test]
    fn read_related_line_counts_the_imports_it_leaves_out() {
        use std::fmt::Write as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let scope = canonical::path(dir.path()).unwrap();
        let mut src = String::new();
        for i in 0..12 {
            writeln!(src, "import {{ helper{i:02} }} from './helper{i:02}';").unwrap();
            std::fs::write(
                scope.join(format!("helper{i:02}.js")),
                format!("export function helper{i:02}() {{}}\n"),
            )
            .unwrap();
        }
        for i in 0..6000 {
            writeln!(src, "export function f{i:05}(a, b) {{ return a + b; }}").unwrap();
        }
        std::fs::write(scope.join("dense.js"), src).unwrap();

        let out = run(
            "dense.js",
            Walk::new(&scope, WalkConfig::default()),
            Flags::default(),
            &OutlineCache::new(),
        )
        .unwrap();
        let shown: Vec<String> = (0..8).map(|i| format!("helper{i:02}.js")).collect();
        assert!(
            out.ends_with(&format!("\n\n> Related: {}, and 4 more", shown.join(", "))),
            "{}",
            &out[out.floor_char_boundary(out.len().saturating_sub(400))..]
        );
    }

    /// #314: a Go import names a package, so the `> Related:` line names
    /// the package's directory, which a read lists. Named file by file, the
    /// files of one package took the line's places and pushed the rest out.
    #[test]
    fn read_related_line_names_a_go_package_once() {
        use std::fmt::Write as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let scope = canonical::path(dir.path()).unwrap();
        let write = |rel: &str, content: &str| {
            let path = scope.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        };
        write("go.mod", "module example.com/web\n\ngo 1.22\n");
        for i in 0..10 {
            write(&format!("render/r{i:02}.go"), "package render\n");
        }
        write("binding/binding.go", "package binding\n");
        let mut src = String::from(
            "package web\n\nimport (\n\t\"example.com/web/binding\"\n\t\"example.com/web/render\"\n)\n\n",
        );
        for i in 0..3000 {
            writeln!(src, "func F{i:05}(a, b int) int {{ return a + b }}").unwrap();
        }
        write("context.go", &src);

        let out = run(
            "context.go",
            Walk::new(&scope, WalkConfig::default()),
            Flags::default(),
            &OutlineCache::new(),
        )
        .unwrap();
        assert!(
            out.ends_with("\n\n> Related: binding/, render/"),
            "{}",
            &out[out.floor_char_boundary(out.len().saturating_sub(400))..]
        );
    }
}

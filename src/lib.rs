#![forbid(unsafe_code)]

pub(crate) mod budget;
pub(crate) mod classify;
pub mod config;
pub mod diag;
pub mod diff;
pub(crate) mod edit;
pub(crate) mod edit_parse_check;
pub(crate) mod format;
pub(crate) mod git;
pub mod install;
pub(crate) mod list;
pub mod map;
pub mod mcp;
pub mod overview;
pub(crate) mod read;
pub mod scope;
pub(crate) mod search;
pub(crate) mod timeout;
pub(crate) mod types;
pub(crate) mod util;

/// Re-exports for the fuzz harness. Not stable; do not depend on this.
/// Items here are only `pub` so `fuzz/fuzz_targets/*.rs` can reach them
/// without us widening the rest of the crate's pub(crate) surface.
#[doc(hidden)]
pub mod __fuzz {
    use std::collections::HashSet;
    use std::path::Path;

    pub use crate::read::outline::code::outline;
    pub use tilth_core::types::Lang;

    /// Wrapper: `strip_noise` is `pub(crate)`, so we re-export via a function
    /// rather than `pub use` (which Rust forbids for less-visible items).
    #[must_use]
    pub fn strip_noise(content: &str, path: &Path, def_range: Option<(u32, u32)>) -> HashSet<u32> {
        crate::search::strip::strip_noise(content, path, def_range)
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
        start: usize,
        end: usize,
        content: &str,
    ) -> Result<(), String> {
        let anchor = |line: usize| {
            let shown = text.lines().nth(line.checked_sub(1)?)?;
            Some(crate::format::line_hash(shown.as_bytes()))
        };
        let (Some(start_hash), Some(end_hash)) = (anchor(start), anchor(end)) else {
            return Err(format!("lines {start}-{end} are not all lines of the text"));
        };
        let edit = crate::edit::Edit {
            start_line: start,
            start_hash,
            end_line: end,
            end_hash,
            content: content.to_owned(),
        };
        crate::edit::render_applied(path, &[edit], true).map(drop)
    }

    /// `output` cut to `budget` tokens by `budget::apply`.
    #[must_use]
    pub fn apply(output: &str, budget: u64) -> String {
        crate::budget::apply(output, budget)
    }

    /// Whether `text` fits in `budget` tokens, by tilth's own estimate.
    #[must_use]
    pub fn fits(text: &str, budget: u64) -> bool {
        crate::budget::fits(text, budget)
    }

    /// The response `head` and `sections` (each a heading and its entries)
    /// make, whole and as `Sections::fit` fits it to `budget`.
    #[must_use]
    pub fn fit_sections(
        head: String,
        sections: Vec<(String, Vec<String>)>,
        budget: u64,
    ) -> (String, String) {
        use crate::budget::{Section, Sections};
        let doc = Sections {
            head,
            sections: sections
                .into_iter()
                .map(|(heading, entries)| Section {
                    heading,
                    entries,
                    indent: "  ",
                })
                .collect(),
        };
        (doc.render(), doc.fit(budget, "how."))
    }
}

use std::path::Path;

use classify::{classify, Classified};
use config::Config;
use search::{Find, Names, Query};
use tilth_core::cache::OutlineCache;
use tilth_core::search::walk::{Walk, WalkConfig};
use tilth_core::TilthError;

/// Matches a callers or several-name search shows the source of when the
/// CLI is given no `--expand`.
const LIST_EXPAND: usize = 2;

/// Is `dir` inside a checkout: at or below a directory that holds `.git`
/// or a package manifest, other than the filesystem root and `home`? A
/// desktop host often starts tilth in `/` or the home directory, which hold
/// every path, so neither makes a project. `dir` and `home` are canonical.
pub(crate) fn in_a_checkout(dir: &Path, home: Option<&Path>) -> bool {
    let bounds = |d: &Path| bounds_a_project(d, home);
    dir.ancestors()
        .any(|d| bounds(d) && d.join(".git").exists())
        || tilth_core::lang::package_root(dir).is_some_and(bounds)
}

/// Whether `dir` can bound a project: it is neither the filesystem root
/// nor `home`.
pub(crate) fn bounds_a_project(dir: &Path, home: Option<&Path>) -> bool {
    dir.parent().is_some() && home != Some(dir)
}

/// The CLI's flags that shape one query's answer.
#[derive(Clone, Copy, Debug, Default)]
pub struct Flags<'a> {
    /// `--callers`: the query names the targets whose call sites to find.
    pub callers: bool,
    /// `--section`: the part of a file to read.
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

/// Answer one CLI query: classify it, then read the file, list the glob's
/// files, or search.
pub fn run(
    query: &str,
    walk: Walk<'_>,
    flags: Flags<'_>,
    cache: &OutlineCache,
) -> Result<String, TilthError> {
    let classified = if flags.callers {
        Classified::Search(Find::Callers(Names::parse(query)?))
    } else {
        classify(query, walk.scope)?
    };
    let output = match classified {
        Classified::Read(path) => {
            let mut out = read::read_file(
                &path,
                flags.section,
                flags.full_cap,
                cache,
                false,
                flags.budget,
            )?;
            if flags.section.is_none() && flags.full_cap.is_none() && read::would_outline(&path) {
                let related = tilth_core::imports::resolve_related_units(&path, cache);
                out.push_str(&read::related_hint(
                    related
                        .iter()
                        .map(|unit| format::rel_unit(unit, walk.scope)),
                ));
            }
            out
        }
        Classified::Glob(query) => {
            let pattern = globset::Glob::new(query)
                .map_err(|e| TilthError::InvalidQuery {
                    query: query.to_string(),
                    reason: e.to_string(),
                })?
                .compile_matcher();
            // The query is the pattern, so the walk's own glob is not applied.
            return list::list(list::Request {
                ask: list::Ask::Files {
                    pattern,
                    budget: flags.budget,
                },
                walk: Walk { glob: None, ..walk },
            });
        }
        Classified::Search(find) => {
            let expand = flags.expand.unwrap_or(match &find {
                Find::Callers(_) => LIST_EXPAND,
                Find::Symbol(names) if names.len() > 1 => LIST_EXPAND,
                _ => 0,
            });
            // With no `--budget`, a caller search has no cap on the CLI, and
            // each of several names has the default to itself, as before the
            // fit covered them together: one cap over all of them would show
            // a CLI user less (#553).
            let budget = flags.budget.unwrap_or(match &find {
                Find::Callers(_) => u64::MAX,
                Find::Symbol(names) => budget::DEFAULT_BUDGET * names.len() as u64,
                _ => budget::DEFAULT_BUDGET,
            });
            let query = Query {
                find,
                walk,
                context: None,
                full: flags.full,
                expand,
                budget,
            };
            search::answer(&query, cache, &tilth_core::BloomFilterCache::new())?
        }
    };
    // The only cut for a read. A search was fitted to the budget
    // already, so for it the cut is a no-op unless its headers alone overrun.
    Ok(match flags.budget {
        Some(b) => budget::apply(&output, b),
        None => output,
    })
}

/// Analyze blast-radius dependencies of a file.
pub fn run_deps(
    path: &Path,
    scope: &Path,
    budget_tokens: Option<u64>,
    full: bool,
    walk: WalkConfig,
) -> Result<String, TilthError> {
    let bloom = tilth_core::BloomFilterCache::new();
    let result = tilth_core::analyze_deps(path, scope, &bloom, walk)?;
    let budget_usize = budget_tokens.map(|b| b as usize);
    Ok(search::deps::format_deps(
        &result,
        scope,
        "",
        budget_usize,
        full,
    ))
}

/// Grok a symbol: return def + doc + callees + callers + siblings + tests in one call.
///
/// `target_spec` accepts a bare symbol name (`parse_unified_diff`), a path:line
/// pair (`src/diff/parse.rs:7`), or a `Type::method` reference.
pub fn run_grok(
    target_spec: &str,
    walk: Walk<'_>,
    full: bool,
    config: &Config,
) -> Result<String, TilthError> {
    let bloom = tilth_core::BloomFilterCache::new();
    let caps = if full {
        search::grok::GrokCaps::full()
    } else {
        search::grok::GrokCaps::default()
    };
    let result = search::grok::grok(target_spec, walk, &bloom, caps, config)?;
    Ok(search::grok::format_grok(&result, walk.scope))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tilth_core::canonical;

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

    /// `--full --expand=0` lands here: `expand == 0` sends a guess through the
    /// cascade, and every search it reaches used to receive a hardcoded
    /// `false`, handing back 10 of the up-to-100 matches `--full` had asked
    /// for.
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
            "pub fn alpha() {}\npub fn beta() { alpha(); }\n",
        )
        .expect("write fixture");
        let walk = || Walk::new(dir.path(), WalkConfig::default());
        let cache = OutlineCache::new();
        let several = run("alpha,beta", walk(), Flags::default(), &cache).expect("several names");
        let callers = Flags {
            callers: true,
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

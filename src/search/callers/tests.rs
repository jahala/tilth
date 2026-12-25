//! Which call sites a caller search lists, counts and leaves out, and its
//! second hop.

use super::*;
use crate::fit::DEFAULT_BUDGET;
use crate::format::{calls_by_name_note, elsewhere_note};
use crate::search::{Door, Find, Names, window};
use std::fmt::Write as _;
use tilth_core::WalkConfig;
use tilth_core::program::cache::OutlineCache;
use tilth_core::program::fixtures::UNREAD_THEIRS_FIXTURE;

/// The callers answer for the targets `query` lists, over `walk`, the
/// first `expand` sites with their source.
fn callers_of(query: &str, walk: Walk<'_>, expand: usize, full: bool) -> String {
    let query = Query {
        find: Find::Callers(Names::parse(query).unwrap()),
        door: Door::Mcp,
        walk,
        context: None,
        full,
        expand,
        budget: DEFAULT_BUDGET,
        fallback: None,
    };
    crate::search::answer(&query, &OutlineCache::new(), &BloomFilterCache::new()).unwrap()
}

/// A name is seen where it stands as a word of its own. Inside a longer one
/// it is a likely typo, and the ways to reach a symbol would mislead.
#[test]
fn a_name_inside_longer_ones_alone_is_not_seen() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("lib.rs"),
        "fn running() {}\nfn rerun() {}\nfn go() {}\n",
    )
    .unwrap();
    let walk = Walk::new(dir.path(), WalkConfig::default());
    let absent = callers_of("run", walk, 0, false);
    assert!(absent.contains("Check the spelling"), "{absent}");
    let seen = callers_of("go", walk, 0, false);
    assert!(seen.contains("\"go\" appears in the codebase"), "{seen}");
}

/// The answer holds what it shows as data: each site, the source of its
/// caller when it expands, the second hop's rows and totals, and for a
/// name with no call site, whether it appears at all.
#[test]
fn the_answer_holds_sites_their_source_and_the_second_hop() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("lib.rs"),
        "fn target() {}\nfn mid() {\n    target();\n}\nfn top() { mid(); }\n",
    )
    .unwrap();
    let query = Query {
        find: Find::Callers(Names::parse("target").unwrap()),
        door: Door::Mcp,
        walk: Walk::new(dir.path(), WalkConfig::default()),
        context: None,
        full: false,
        expand: 1,
        budget: DEFAULT_BUDGET,
        fallback: None,
    };
    let targets = ["target", "top", "absent"];
    let answer = answer(&targets, &query, &BloomFilterCache::new()).unwrap();

    let [
        CallerPart::Sites(CallSites {
            total,
            sites,
            impact: Some(impact),
            ..
        }),
        CallerPart::NoSites {
            name: Uncalled::Seen,
            ..
        },
        CallerPart::NoSites {
            name: Uncalled::Absent,
            ..
        },
    ] = &answer.parts[..]
    else {
        panic!("parts: target with sites, top seen, absent unseen");
    };
    assert_eq!((*total, sites.len()), (1, 1));
    let site = &sites[0];
    assert_eq!((site.line, site.caller.to_string()), (3, "mid".to_string()));
    let Some(CallerBody::Source(fence)) = &site.body else {
        panic!("the first site shows its caller's source");
    };
    let lines: Vec<u32> = fence
        .lines
        .iter()
        .map(|line| match line {
            FenceLine::Code(n, _) => *n,
            FenceLine::Gap(_) => 0,
        })
        .collect();
    assert_eq!(lines, [2, 3, 4]);
    let rows: Vec<(String, u32, &str)> = impact
        .functions
        .rows
        .iter()
        .map(|r| (r.function.to_string(), r.line, r.via.as_str()))
        .collect();
    assert_eq!(rows, [("top".to_string(), 5, "mid")]);
    assert_eq!((impact.functions.found, impact.affected), (1, 2));
}

/// A variable whose value makes the call is its caller by name, but
/// `args()` in `other` calls something else: code calls no variable, only
/// one that holds the function the call is in, as `mid` does here.
#[test]
fn the_second_hop_follows_a_variable_only_into_its_function() {
    for (file, source) in [
        (
            "a.py",
            "args = target()\nmid = wrap(lambda: target())\ndef top():\n    mid()\ndef other(args):\n    args()\n",
        ),
        (
            "a.js",
            "const args = target();\nconst mid = wrap(() => target());\nfunction top() { mid(); }\nfunction other(args) { args(); }\n",
        ),
        (
            "a.go",
            "package a\nvar args = target()\nvar mid = wrap(func() { target() })\nfunc top() { mid() }\nfunc other(args func()) { args() }\n",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(file), source).unwrap();
        let walk = Walk::new(dir.path(), WalkConfig::default());
        let out = callers_of("target", walk, 0, false);
        assert!(out.contains("[caller: args]"), "{out}");
        let hop = out.split_once("(2nd hop) --\n").expect("a second hop").1;
        assert!(hop.contains("-> mid"), "{hop}");
        assert!(!hop.contains("other"), "{hop}");
        assert!(hop.contains("2 functions affected"), "{hop}");
    }
}

/// Two types that define a method leave its calls unattributed. A type
/// with a property of the name defines no method, so `top` calls `run`.
#[test]
fn a_property_of_a_methods_name_leaves_the_second_hop_its_calls() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("a.ts"),
        "class Service {\n  run() {\n    target();\n  }\n}\ninterface Options {\n  run: boolean;\n}\nfunction top(s: Service) {\n  s.run();\n}\n",
    )
    .unwrap();
    let walk = Walk::new(dir.path(), WalkConfig::default());
    let out = callers_of("target", walk, 0, false);
    assert!(
        out.contains("top                  a.ts:10  -> run"),
        "{out}"
    );
}

/// The caller walk quit on a shared counter at 50 sites, so the header
/// total was wherever the threads stopped: "175 call sites" for 625, and
/// the sites listed changed from run to run.
#[test]
fn caller_totals_are_exact_and_identical_across_runs() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("def.rs"), "pub fn hot() {}\n").unwrap();
    for f in 0..25 {
        let mut body = String::new();
        for i in 0..25 {
            let _ = writeln!(body, "fn caller_{f}_{i}() {{ hot(); }}");
        }
        std::fs::write(dir.path().join(format!("f{f:02}.rs")), body).unwrap();
    }
    let query = Query {
        find: Find::Callers(Names::parse("hot").unwrap()),
        door: Door::Mcp,
        walk: Walk::new(dir.path(), WalkConfig::default()),
        context: None,
        full: false,
        expand: 0,
        budget: DEFAULT_BUDGET,
        fallback: None,
    };
    // One bloom cache for every run, so the later runs meet it warm.
    let (cache, bloom) = (OutlineCache::new(), BloomFilterCache::new());
    let run = || crate::search::answer(&query, &cache, &bloom).unwrap();
    let first = run();
    assert!(
        first.contains("— 10 of 625 call sites"),
        "header must give the exact total:\n{first}"
    );
    for _ in 0..4 {
        assert_eq!(run(), first, "same output every run");
    }
    let full = callers_of("hot", Walk::new(dir.path(), WalkConfig::default()), 0, true);
    assert!(full.contains("— 100 of 625 call sites"), "{full}");
}

/// A list cut short must say so: 12 call sites with 10 shown said
/// nothing about the other two. The list says where all 12 are.
#[test]
fn a_capped_caller_list_says_how_many_are_not_shown() {
    let dir = tempfile::tempdir().unwrap();
    let mut body = String::from("pub fn target_fn() {}\n");
    for i in 0..12 {
        let _ = writeln!(body, "fn c{i}() {{ target_fn(); }}");
    }
    std::fs::write(dir.path().join("lib.rs"), body).unwrap();
    let out = callers_of(
        "target_fn",
        Walk::new(dir.path(), WalkConfig::default()),
        0,
        false,
    );
    assert!(out.contains("— 10 of 12 call sites"), "{out}");
    assert!(
        out.contains("\n\n## Every location\nlib.rs:2-13\n"),
        "{out}"
    );
    assert_eq!(out.matches("\n## lib.rs:").count(), 10);
}

/// A call on a line longer than the line width shows as a window around
/// the called name, in the `->` line and in the expanded caller alike.
#[test]
fn a_call_on_a_long_line_shows_as_a_window_around_the_name() {
    let dir = tempfile::tempdir().unwrap();
    let pad = (0..400)
        .map(|i| format!("v{i}"))
        .collect::<Vec<_>>()
        .join(" + ");
    std::fs::write(
        dir.path().join("lib.rs"),
        format!("pub fn target_fn() -> u32 {{ 1 }}\nfn caller() -> u32 {{\n{pad} + target_fn() + {pad}\n}}\n"),
    )
    .unwrap();
    let out = callers_of(
        "target_fn",
        Walk::new(dir.path(), WalkConfig::default()),
        1,
        false,
    );
    let cut: Vec<&str> = out.lines().filter(|l| l.ends_with(" chars]")).collect();
    assert_eq!(cut.len(), 2, "{out}");
    for line in cut {
        assert!(line.contains(" + target_fn() + "), "{line}");
        assert!(line.chars().count() < window::LINE_WIDTH + 30, "{line}");
    }
}

/// A call inside a macro's arguments is parsed as raw tokens in a
/// `token_tree`, not a `call_expression`, so the call-expression patterns
/// alone never saw it — `write!(out, "{}", alpha(1))` reported no caller at
/// all. The negative fixture is the shape the token-tree pattern matches
/// too loosely and `callee_filter` has to reject.
#[test]
fn callers_sees_calls_inside_macro_arguments() {
    let dir = tempfile::tempdir().unwrap();

    std::fs::write(
        dir.path().join("a.rs"),
        "fn alpha(_n: u32) {}\n\
         fn macro_arg_caller(out: &mut String) { let _ = write!(out, \"{}\", alpha(1)); }\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("b.rs"),
        "fn tuple_not_a_call() { assert_eq!(alpha, (1, 2)); }\n",
    )
    .unwrap();

    let result = callers_of(
        "alpha",
        Walk::new(dir.path(), WalkConfig::default()),
        0,
        false,
    );

    assert!(
        result.contains("[caller: macro_arg_caller]"),
        "call site inside macro arguments not reported:\n{result}"
    );
    assert!(
        !result.contains("tuple_not_a_call"),
        "a bare token before a tuple must not count as a call:\n{result}"
    );
}

/// `call_text` shows the call's source line. When the capture's parent
/// spans lines there is no one line that is the call, so it falls back to
/// the callee's own line — in every language, not only Rust. A macro's
/// token tree nearly always spans lines, so without this the call sites the
/// token-tree pattern finds would render as a bare echo of the query.
#[test]
fn call_text_falls_back_to_the_callee_line_across_languages() {
    let dir = tempfile::tempdir().unwrap();

    std::fs::write(
        dir.path().join("wrapped.py"),
        "def target(n):\n    return n\n\ndef py_multi():\n    return target(\n        1,\n    )\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("wrapped.rs"),
        "fn target(n: u32) -> u32 { n }\n\
         fn rs_macro(out: &mut String) {\n\
         \x20   let _ = write!(\n\
         \x20       out,\n\
         \x20       \"{}\",\n\
         \x20       target(1),\n\
         \x20   );\n\
         }\n",
    )
    .unwrap();

    let result = callers_of(
        "target",
        Walk::new(dir.path(), WalkConfig::default()),
        0,
        false,
    );

    assert!(
        result.contains("-> return target("),
        "a wrapped Python call should render its own line:\n{result}"
    );
    assert!(
        result.contains("-> target(1),"),
        "a call inside a multi-line macro should render its own line:\n{result}"
    );
}

/// Regression test: when there are more than `MAX_MATCHES` hop-1 call
/// sites but still <= `IMPACT_FANOUT_THRESHOLD` unique callers, the footer
/// "N functions affected across 2 hops" must use the pre-truncation unique
/// count, not the post-truncation count.
///
/// Setup: 8 unique functions, each calling `target_fn` twice = 16 call
/// sites. Truncation to `MAX_MATCHES` only keeps the first ~5 functions,
/// dropping functions 6-8. The old code rebuilt the hop-1 set from
/// `sorted_callers` AFTER truncation and undercounted. The fix uses
/// `all_caller_names` (pre-truncation) which always holds 8.
#[test]
fn footer_count_uses_pre_truncation_caller_set() {
    let dir = tempfile::tempdir().unwrap();

    // 8 files: each declares one function that calls `target_fn` twice.
    // Total: 16 call sites from 8 unique caller names.
    // One hop-2 file calls caller_a_0 so the 2nd-hop block fires.
    for i in 0..8usize {
        let content = format!(
            "fn target_fn() {{}}\
            \nfn caller_a_{i}() {{ target_fn(); target_fn(); }}\
            \n"
        );
        std::fs::write(dir.path().join(format!("f{i}.rs")), content).unwrap();
    }
    std::fs::write(
        dir.path().join("hop2.rs"),
        "fn hop2_fn() { caller_a_0(); }\n",
    )
    .unwrap();

    let result = callers_of(
        "target_fn",
        Walk::new(dir.path(), WalkConfig::default()),
        0,
        false,
    );

    let footer_line = result
        .lines()
        .find(|l| l.contains("functions affected across 2 hops"))
        .unwrap_or_else(|| panic!("footer line missing from output:\n{result}"));

    let reported: usize = footer_line
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap_or_else(|_| panic!("footer count not a number: {footer_line}"));

    // hop-1 = 8 (all_caller_names, pre-truncation); hop-2 = 1 (hop2_fn → caller_a_0).
    assert_eq!(
        reported, 9,
        "footer reported {reported} but expected exactly 9 (8 hop-1 + 1 hop-2); \
         old post-truncation rebuild would undercount: {footer_line}"
    );
}

/// The second hop finds the callers of each first-hop caller by its own
/// name. A method's label carries its owner (`Service.run`); the call
/// sites of that method name only `run`.
#[test]
fn second_hop_reaches_the_callers_of_a_method() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("service.ts"),
        "function target() { return 1; }\n\
         class Service {\n  run() { return target(); }\n}\n\
         function outer() {\n  const result = target();\n  return result;\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("app.ts"),
        "function app(s: Service) { return s.run(); }\n",
    )
    .unwrap();

    let result = callers_of(
        "target",
        Walk::new(dir.path(), WalkConfig::default()),
        0,
        false,
    );

    assert!(result.contains("[caller: Service.run]"), "{result}");
    assert!(result.contains("[caller: outer]"), "{result}");
    let impact = result
        .split("-- impact (2nd hop) --")
        .nth(1)
        .unwrap_or_else(|| panic!("no 2nd-hop block:\n{result}"));
    assert!(impact.contains("app.ts:1"), "{result}");
}

/// A call names a method without its type, so when several types define
/// that name the second hop cannot tell whose method a site reaches.
/// Every class whose `__init__` calls `super().__init__()` would be
/// listed as affected. The sites are counted on one line instead, and
/// the real chain keeps its place.
#[test]
fn second_hop_counts_a_method_several_types_define_apart() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("routes.py"),
        "def target():\n    return 1\n\n\
         class Route:\n    def __init__(self):\n        target()\n\n\
         def helper():\n    return target()\n\n\
         def app():\n    return helper()\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("models.py"),
        "class Base:\n    def __init__(self):\n        pass\n\n\
         class First(Base):\n    def __init__(self):\n        super().__init__()\n\n\
         class Second(Base):\n    def __init__(self):\n        super().__init__()\n",
    )
    .unwrap();

    let result = callers_of(
        "target",
        Walk::new(dir.path(), WalkConfig::default()),
        0,
        false,
    );

    assert!(result.contains("[caller: Route.__init__]"), "{result}");
    let impact = result
        .split("-- impact (2nd hop) --")
        .nth(1)
        .unwrap_or_else(|| panic!("no 2nd-hop block:\n{result}"));
    assert!(impact.contains("app "), "{result}");
    assert!(impact.contains("-> helper"), "{result}");
    assert!(!impact.contains("First.__init__"), "{result}");
    assert!(!impact.contains("Second.__init__"), "{result}");
    assert!(
        impact.contains("__init__: 2 call sites, not attributed (4 types define it)"),
        "{result}"
    );
    assert!(
        impact.contains("3 functions affected across 2 hops."),
        "{result}"
    );
}

/// A caller label names its owner (`Engine.handle`), and passing one back
/// to callers found nothing: no call site is written that way. A
/// qualified target is looked up by its name, and the header says so.
#[test]
fn a_qualified_target_finds_the_calls_of_its_name() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("engine.go"),
        "package gin\n\ntype Engine struct{}\n\nfunc (e *Engine) handle() {}\n\n\
         func (e *Engine) ServeHTTP(o *Engine) {\n\to.handle()\n}\n",
    )
    .unwrap();
    let bare = callers_of(
        "handle",
        Walk::new(dir.path(), WalkConfig::default()),
        0,
        false,
    );
    assert!(bare.contains("[caller: Engine.ServeHTTP]"), "{bare}");
    for target in ["Engine.handle", "Engine::handle"] {
        let out = callers_of(
            target,
            Walk::new(dir.path(), WalkConfig::default()),
            0,
            false,
        );
        assert!(out.contains(&format!("# Callers of \"{target}\"")), "{out}");
        assert!(out.contains("— 1 call site"), "{out}");
        assert!(
            out.contains("engine.go:8 [caller: Engine.ServeHTTP]"),
            "{out}"
        );
        assert!(out.contains(&calls_by_name_note("handle")), "{out}");
    }
    let multi = callers_of(
        "Engine.handle,ServeHTTP",
        Walk::new(dir.path(), WalkConfig::default()),
        0,
        false,
    );
    assert!(
        multi.contains("# Callers of \"Engine.handle\" in"),
        "{multi}"
    );
    assert!(
        multi.contains("engine.go:8 [caller: Engine.ServeHTTP]"),
        "{multi}"
    );
}

/// A qualified target's header says its calls were matched by name only
/// when some call site's syntax does not name the target's owner. Each
/// target of a comma query is judged by its own owner.
#[test]
fn a_qualified_target_says_it_matched_by_name_only_when_a_call_may_be_another_owners() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("engine.rs"),
        "pub struct Engine;\npub struct Other;\n\
         impl Engine {\n    fn helper() {}\n    fn run(&self) {\n        Self::helper();\n    }\n}\n\
         impl Other {\n    fn helper() {}\n}\n\
         pub fn go() {\n    Engine::helper();\n}\n",
    )
    .unwrap();
    let note = calls_by_name_note("helper");
    for (target, by_name) in [("Engine::helper", false), ("Other.helper", true)] {
        let out = callers_of(
            target,
            Walk::new(dir.path(), WalkConfig::default()),
            0,
            false,
        );
        assert!(out.contains("— 2 call sites"), "{out}");
        assert_eq!(out.contains(&note), by_name, "{out}");
    }
    let multi = callers_of(
        "Engine::helper,Other.helper",
        Walk::new(dir.path(), WalkConfig::default()),
        0,
        false,
    );
    let other = multi.find("# Callers of \"Other.helper\"").unwrap();
    assert!(!multi[..other].contains(&note), "{multi}");
    assert!(multi[other..].contains(&note), "{multi}");
}

/// The second hop traces a method by its name alone. When one type in
/// the repository defines the name, a call on any other receiver (a
/// `dict.get` for `Cache.get`) counts as reaching it, so the affected
/// total says the method calls were matched by name.
#[test]
fn a_second_hop_through_a_method_says_it_matched_by_name() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("cache.py"),
        "def fetch(key):\n    return key\n\n\nclass Cache:\n    def get(self, key):\n        return fetch(key)\n\n\n\
         def lookup(d):\n    return d.get(\"k\")\n",
    )
    .unwrap();
    let out = callers_of(
        "fetch",
        Walk::new(dir.path(), WalkConfig::default()),
        0,
        false,
    );
    assert!(out.contains("[caller: Cache.get]"), "{out}");
    assert!(out.contains("lookup"), "{out}");
    assert!(
        out.contains("2 functions affected across 2 hops (method calls by name)"),
        "{out}"
    );

    // A second hop through plain functions has nothing to say.
    std::fs::write(
        dir.path().join("free.py"),
        "def leaf():\n    return 1\n\n\ndef mid():\n    return leaf()\n\n\ndef top():\n    return mid()\n",
    )
    .unwrap();
    let out = callers_of(
        "leaf",
        Walk::new(dir.path(), WalkConfig::default()),
        0,
        false,
    );
    assert!(
        out.contains("2 functions affected across 2 hops.\n"),
        "{out}"
    );
}

/// The callers of a project's own `Error`: a test file calls the
/// `Error` of the package it imports, which the answer leaves out and
/// counts, whether or not a caller is left.
#[test]
fn a_caller_search_leaves_out_and_counts_the_calls_an_import_leads_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    let write = |file: &str, text: &str| std::fs::write(dir.path().join(file), text).unwrap();
    write("go.mod", "module example.com/gin\n");
    write(
        "errors.go",
        "package gin\n\nfunc Error() string { return \"\" }\n",
    );
    write(
        "errors_test.go",
        "package gin\n\nimport \"github.com/a/require\"\n\n\
         func TestError(t *testing.T) {\n\trequire.Error(t)\n\trequire.Error(t)\n}\n",
    );
    let callers = || {
        callers_of(
            "Error",
            Walk::new(dir.path(), WalkConfig::default()),
            0,
            false,
        )
    };
    let note = elsewhere_note(2, ["Error"]).unwrap();
    let out = callers();
    assert!(out.contains(&note), "{out}");
    assert!(!out.contains("errors_test.go"), "{out}");

    write("use.go", "package gin\n\nfunc use() { Error() }\n");
    let out = callers();
    assert!(out.contains(&format!("— 1 call site\n> {note}\n")), "{out}");
    assert!(!out.contains("errors_test.go"), "{out}");
}

/// The second hop takes the callers of `New`, a caller of the target,
/// and `errors.New()` is none of them.
#[test]
fn a_second_hop_leaves_out_and_counts_the_calls_an_import_leads_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    let write = |file: &str, text: &str| std::fs::write(dir.path().join(file), text).unwrap();
    write("go.mod", "module example.com/gin\n");
    write(
        "gin.go",
        "package gin\n\nfunc setup() {}\n\nfunc New() { setup() }\n\nfunc Default() { New() }\n",
    );
    write(
        "fail.go",
        "package gin\n\nimport \"errors\"\n\nfunc fail() error { return errors.New(\"x\") }\n",
    );
    let out = callers_of(
        "setup",
        Walk::new(dir.path(), WalkConfig::default()),
        0,
        false,
    );
    assert!(out.contains("2 functions affected across 2 hops."), "{out}");
    assert!(out.contains(&elsewhere_note(1, ["New"]).unwrap()), "{out}");
    assert!(!out.contains("fail.go"), "{out}");

    // They are counted when no call is left too.
    write(
        "gin.go",
        "package gin\n\nfunc setup() {}\n\nfunc New() { setup() }\n",
    );
    let out = callers_of(
        "setup",
        Walk::new(dir.path(), WalkConfig::default()),
        0,
        false,
    );
    assert!(out.contains("1 function affected across 2 hops."), "{out}");
    assert!(out.contains(&elsewhere_note(1, ["New"]).unwrap()), "{out}");
}

/// What a caller search of `target` in `files` says.
fn callers_in(files: &[(&str, &str)], target: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    for (file, text) in files {
        std::fs::write(dir.path().join(file), text).unwrap();
    }
    let walk = Walk::new(dir.path(), WalkConfig::default());
    callers_of(target, walk, 0, false)
}

/// A Ruby `run` is called from Ruby. The calls and the types of a `run`
/// in Elixir and Rust are of other programs.
#[test]
fn a_second_hop_stays_in_the_language_of_the_caller() {
    let out = callers_in(
        &[
            (
                "a.rb",
                "class Job\n  def run\n    target\n    target()\n  end\nend\n",
            ),
            ("top.rb", "def top(job)\n  job.run()\nend\n"),
            (
                "b.ex",
                "defmodule Other do\n  def run(x), do: x\n  def go(x), do: run(x)\nend\n",
            ),
            (
                "c.rs",
                "struct A;\nimpl A {\n    fn run(&self) {}\n}\nfn go(a: A) { a.run() }\n",
            ),
        ],
        "target",
    );
    let hop = out.split_once("(2nd hop) --\n").expect("a second hop").1;
    assert!(hop.contains("top.rb:2  -> run"), "{hop}");
    assert!(
        !hop.contains("go") && !hop.contains("not attributed"),
        "{hop}"
    );
    assert!(hop.contains("2 functions affected across 2 hops"), "{hop}");
}

/// `x.data()` calls a member, never the type `data`.
#[test]
fn a_second_hop_follows_a_type_to_no_call_on_a_value() {
    let out = callers_in(
        &[
            ("a.cpp", "struct data { int n = target(); };\n"),
            ("b.cpp", "int member(vec x) { return x.data(); }\n"),
            ("c.cpp", "void make() { data(); }\n"),
        ],
        "target",
    );
    let hop = out.split_once("(2nd hop) --\n").expect("a second hop").1;
    assert!(hop.contains("make"), "{hop}");
    assert!(!hop.contains("member"), "{hop}");
}

/// Where nothing calls the caller but a file too large to read names it,
/// the second hop says so.
#[test]
fn a_second_hop_that_found_nothing_names_the_file_it_did_not_read() {
    let limit = usize::try_from(tilth_core::program::source::MAX_FILE_SIZE).unwrap();
    let pad = "// padding line to push the file over the size limit\n".repeat(limit / 50 + 1);
    let big = format!("{pad}fn b() {{ mid(); }}\n");
    let files = [
        ("lib.rs", "fn target() {}\nfn mid() { target(); }\n"),
        ("big.rs", &big),
    ];
    let out = callers_in(&files, "target");
    let hop = out.split_once("(2nd hop) --\n").expect("a second hop").1;
    assert!(
        hop.contains("contains `mid` and was not searched: big.rs"),
        "{hop}"
    );
    assert!(
        hop.contains("at least 1 function affected across 2 hops"),
        "{hop}"
    );
}

/// The count of the rows left out is a lower bound where the total is.
#[test]
fn the_rows_a_partial_second_hop_leaves_out_are_a_lower_bound() {
    let limit = usize::try_from(tilth_core::program::source::MAX_FILE_SIZE).unwrap();
    let pad = "// padding line to push the file over the size limit\n".repeat(limit / 50 + 1);
    let big = format!("{pad}fn b() {{ mid(); }}\n");
    let mut calls = String::from("fn target() {}\nfn mid() { target(); }\n");
    for i in 0..IMPACT_MAX_RESULTS + 5 {
        let _ = writeln!(calls, "fn top{i}() {{ mid(); }}");
    }
    let out = callers_in(&[("lib.rs", &calls), ("big.rs", &big)], "target");
    assert!(out.contains("  ... and at least 5 more\n"), "{out}");
}

/// A merge conflict is parsed on one side alone, and the other may call.
#[test]
fn a_caller_search_names_the_unread_side_of_a_conflict() {
    let uncalled = UNREAD_THEIRS_FIXTURE.replacen("    shared();\n", "", 1);
    for (conflict, note) in [
        (
            UNREAD_THEIRS_FIXTURE,
            "> 1 side of a merge conflict holds a call of `shared` and was not read: c.rs:7-8\n",
        ),
        (
            uncalled.as_str(),
            "> 1 side of a merge conflict holds a call of `shared` and was not read: c.rs:6-7\n",
        ),
    ] {
        let out = callers_in(&[("c.rs", conflict)], "shared");
        assert!(out.contains(note), "{out}");
    }
}

/// The `->` line is all of a caller that is one line, so its source would
/// say it twice, and one blank line stands before the footer.
#[test]
fn a_caller_of_one_line_shows_no_source() {
    let dir = tempfile::tempdir().unwrap();
    let source = "const app = target();\nfunction top() {\n  target();\n}\n";
    std::fs::write(dir.path().join("a.js"), source).unwrap();
    let walk = Walk::new(dir.path(), WalkConfig::default());
    let out = callers_of("target", walk, 1, false);
    assert_eq!(out.matches("const app = target();").count(), 1, "{out}");
    assert!(out.contains("```a.js:2-4\n"), "{out}");
    let (before, _) = out.rsplit_once("\n(~").unwrap();
    assert!(before.ends_with("```\n"), "{out}");
}

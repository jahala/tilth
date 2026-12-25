//! What a grok gathers and how it prints. What a target's text resolves to is
//! in `target_tests`.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::io::Write;

use tilth_core::program::fixtures::UNREAD_THEIRS_FIXTURE;
use tilth_core::{Lang, LineRange};

use super::*;
use crate::format::{calls_by_name_note, elsewhere_note};

/// `answer`, found in `dir`, printed whole.
fn whole(answer: &Answer, dir: &Path) -> String {
    let request = Request {
        scope: Scope::Dir(dir.to_path_buf()),
        ..fit::tests::request(u64::MAX)
    };
    print::print(answer, &request)
}

/// The outline's entry of an empty function, made into this one.
pub(super) fn make_entry(kind: OutlineKind, name: &str, start: u32, end: u32) -> OutlineEntry {
    let parsed = Parsed::new("fn f() {}\n".to_string(), Lang::Rust).unwrap();
    let mut entry = outline_entries(&parsed).remove(0);
    entry.kind = kind;
    entry.name = name.to_string();
    entry.start_line = start;
    entry.end_line = end;
    entry.signature = None;
    entry
}

/// Writes `body` to the file `rel` of `dir`, and its folders.
pub(super) fn write_fixture(dir: &Path, rel: &str, body: &str) -> PathBuf {
    let path = dir.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut f = fs::File::create(&path).unwrap();
    f.write_all(body.as_bytes()).unwrap();
    path
}

/// The note on an ambiguous name says how to ask for one definition, and
/// each way does, also where one file holds them all and no scope could.
#[test]
fn the_note_on_an_ambiguous_name_says_how_to_name_one() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture(
        tmp.path(),
        "runs.rs",
        "struct A;\nimpl A {\n    fn go() {}\n}\nstruct B;\nimpl B {\n    fn go() {}\n}\n",
    );
    let grok = |target: &str| {
        let walk = Walk::new(tmp.path(), WalkConfig::default());
        let bloom = BloomFilterCache::default();
        let answer = gather(
            target,
            walk,
            &bloom,
            GrokCaps::default(),
            &Config::default(),
        );
        whole(&answer.unwrap(), tmp.path())
    };
    let note = "\n> ambiguous: 1 other definition matches this name; \
                set the target to `path:line` or `Type.name` for one of them\n";
    let bare = grok("go");
    assert!(bare.contains(note), "{bare}");
    for (target, line) in [("runs.rs:7", 7), ("B.go", 7), ("A.go", 3)] {
        let one = grok(target);
        assert!(!one.contains("ambiguous"), "{one}");
        assert!(one.contains(&format!("[runs.rs:{line}]")), "{one}");
    }
}

/// A recursive method call is the method calling itself, not a caller,
/// though its label carries the owner (`Walker.walk`).
#[test]
fn grok_does_not_list_a_recursive_method_as_its_own_caller() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture(
        tmp.path(),
        "w.ts",
        "class Walker {\n  walk(n: number): number {\n    return n ? this.walk(n - 1) : 0;\n  }\n}\n\
         export function start(w: Walker) { return w.walk(3); }\n",
    );
    let bloom = BloomFilterCache::default();
    let result = gather(
        "Walker.walk",
        Walk::new(tmp.path(), WalkConfig::default()),
        &bloom,
        GrokCaps::default(),
        &Config::default(),
    )
    .unwrap();
    let callers: Vec<String> = result
        .callers
        .rows
        .iter()
        .map(|c| c.caller.to_string())
        .collect();
    assert_eq!(callers, ["start"]);
    assert_eq!(result.callers.found, 1);
}

/// The review's `fxC` fixture: `Engine` and `Other` both define `run`,
/// `drive` calls `e.run() + o.run()`, and `Engine::run` calls
/// `self.step()` and `Self::helper()`. `Cache.get` is called once on a
/// plain argument, `d.get("b")`.
fn fx_c(dir: &Path) {
    write_fixture(
        dir,
        "src/engine.rs",
        "pub struct Engine { n: u32 }\n\nimpl Engine {\n    \
         pub fn new() -> Self { Engine { n: 0 } }\n    \
         pub fn run(&self) -> u32 { self.step() + Self::helper() }\n    \
         fn step(&self) -> u32 { self.n }\n    fn helper() -> u32 { 1 }\n}\n\n\
         pub struct Other;\nimpl Other {\n    pub fn new() -> Self { Other }\n    \
         pub fn run(&self) -> u32 { 2 }\n}\n\npub fn drive() -> u32 {\n    \
         let e = Engine::new();\n    let o = Other::new();\n    e.run() + o.run()\n}\n",
    );
    write_fixture(
        dir,
        "py/svc.py",
        "class Cache:\n    def get(self, key):\n        return self._store.get(key)\n\n    \
         def expensive(self, key):\n        return self.get(key)\n\n\
         def use(d):\n    c = Cache()\n    return c.get(\"a\"), d.get(\"b\")\n",
    );
}

fn grok_fx_c(dir: &Path, spec: &str) -> Answer {
    let bloom = BloomFilterCache::default();
    gather(
        spec,
        Walk::new(dir, WalkConfig::default()),
        &bloom,
        GrokCaps::default(),
        &Config::default(),
    )
    .unwrap_or_else(|e| panic!("{spec}: {e}"))
}

/// Callers are found by the target's name. When the syntax of a call
/// does not name the target's owner, the call may be another owner's,
/// and the result says so. A call through `self` or `Self` inside the
/// owner's own methods, or through the owner's name, names it.
#[test]
fn grok_says_when_its_callers_were_matched_by_name() {
    let tmp = tempfile::tempdir().unwrap();
    fx_c(tmp.path());
    for (spec, total, by_name) in [
        ("Engine::run", 2, true),
        ("run", 2, true),
        ("src/engine.rs:5", 2, true),
        ("Cache.get", 3, true),
        ("Engine::new", 2, true),
        ("step", 1, false),
        ("Engine::helper", 1, false),
        ("Cache.expensive", 0, false),
        ("drive", 0, false),
    ] {
        let result = grok_fx_c(tmp.path(), spec);
        assert_eq!(
            (result.callers.found, result.callers_matched_by_name),
            (total, by_name),
            "{spec}"
        );
    }
}

/// The callers heading carries the note when the callers were matched by
/// name, and only then.
#[test]
fn print_notes_callers_matched_by_name() {
    let tmp = tempfile::tempdir().unwrap();
    fx_c(tmp.path());
    let note = calls_by_name_note("run");
    let out = whole(&grok_fx_c(tmp.path(), "Engine::run"), tmp.path());
    assert!(
        out.contains(&format!("## callers (2)\n{note}\n  src/engine.rs\n")),
        "{out}"
    );
    let out = whole(&grok_fx_c(tmp.path(), "step"), tmp.path());
    assert!(out.contains("## callers (1)\n  src/engine.rs\n"), "{out}");
    assert!(!out.contains("By name:"), "{out}");
}

/// The issue's fixture: `Engine` and `Other` both define `run`, and the
/// one test calls `o.run()` on an `Other`.
fn engine_and_other_tests(dir: &Path) {
    write_fixture(
        dir,
        "src/lib.rs",
        "pub struct Engine;\nimpl Engine { pub fn run(&self) -> u32 { 1 } }\n\
         pub struct Other;\nimpl Other { pub fn run(&self) -> u32 { 2 } }\n\
         pub fn step() -> u32 { 3 }\n",
    );
    write_fixture(
        dir,
        "tests/t.rs",
        "use demo::{step, Other};\n#[test]\nfn t() { let o = Other; assert_eq!(o.run(), 2); }\n\
         #[test]\nfn s() { assert_eq!(step(), 3); }\n",
    );
}

/// Tests are found by the target's name, like its callers, and the same
/// rule says when one of them may call another owner's definition.
#[test]
fn grok_says_when_its_tests_were_matched_by_name() {
    let tmp = tempfile::tempdir().unwrap();
    engine_and_other_tests(tmp.path());
    for (spec, total, by_name) in [("Engine::run", 1, true), ("step", 1, false)] {
        let result = grok_fx_c(tmp.path(), spec);
        assert_eq!(
            (result.tests.found, result.tests_matched_by_name),
            (total, by_name),
            "{spec}"
        );
    }
}

/// The tests heading carries the note when the tests were matched by
/// name, and only then.
#[test]
fn print_notes_tests_matched_by_name() {
    let tmp = tempfile::tempdir().unwrap();
    engine_and_other_tests(tmp.path());
    let note = calls_by_name_note("run");
    let out = whole(&grok_fx_c(tmp.path(), "Engine::run"), tmp.path());
    assert!(out.contains(&format!("## tests (1)\n{note}\nt ")), "{out}");
    let out = whole(&grok_fx_c(tmp.path(), "step"), tmp.path());
    assert!(out.contains("## tests (1)\ns "), "{out}");
    assert!(!out.contains("By name:"), "{out}");
}

/// A top-level function is called by its bare name or through its
/// module. A count that holds `c.New()`, a call on a value, says it was
/// matched by name; `m.Make()` from another package names this one by
/// its package clause, though neither the file nor its directory is
/// called `m`.
#[test]
fn grok_says_when_a_top_level_functions_callers_were_matched_by_name() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture(
        tmp.path(),
        "lib/core.go",
        "package m\n\nfunc New() int { return 1 }\n\n\
         func use(c Maker) int { return c.New() }\n\nfunc Make() int { return 2 }\n",
    );
    write_fixture(
        tmp.path(),
        "app/main.go",
        "package main\n\nimport \"example.com/demo/lib\"\n\nfunc main() { _ = m.Make() }\n",
    );
    write_fixture(
        tmp.path(),
        "lib/extra.go",
        "package m\n\nfunc twice() int { return Make() + Make() }\n",
    );
    for (spec, total, by_name) in [("New", 1, true), ("Make", 3, false)] {
        let result = grok_fx_c(tmp.path(), spec);
        assert_eq!(
            (result.callers.found, result.callers_matched_by_name),
            (total, by_name),
            "{spec}"
        );
    }
}

/// `errors.New()` and `require.New()` call the `New` of the package their
/// file imports, so the target's lists hold neither and one line counts
/// both. `m.New()` is imported too, and is the target.
#[test]
fn grok_leaves_out_and_counts_the_calls_an_import_leads_elsewhere() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture(tmp.path(), "go.mod", "module example.com/demo\n");
    write_fixture(
        tmp.path(),
        "m/core.go",
        "package m\n\nimport \"errors\"\n\nfunc New() int { return 1 }\n\n\
         func use() error { return errors.New(\"x\") }\n",
    );
    write_fixture(
        tmp.path(),
        "app/main.go",
        "package main\n\nimport \"example.com/demo/m\"\n\nfunc main() { _ = m.New() }\n",
    );
    write_fixture(
        tmp.path(),
        "m/core_test.go",
        "package m\n\nimport \"github.com/a/require\"\n\n\
         func TestNew(t *testing.T) { require.New(t); New() }\n",
    );
    let result = grok_fx_c(tmp.path(), "New");
    assert_eq!(
        (result.callers.found, result.callers_matched_by_name),
        (1, false)
    );
    assert_eq!(
        (result.tests.found, result.tests_matched_by_name),
        (1, false)
    );
    let out = whole(&result, tmp.path());
    let note = elsewhere_note(2, ["New"]).unwrap();
    assert!(
        out.contains(&format!("## callers (1)\n> {note}\n  app/main.go\n")),
        "{out}"
    );
}

/// A merge conflict is parsed on one side alone, and the other may call.
#[test]
fn grok_names_the_unread_side_of_a_conflict_that_calls_the_target() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture(tmp.path(), "c.rs", UNREAD_THEIRS_FIXTURE);
    let out = whole(&grok_fx_c(tmp.path(), "shared"), tmp.path());
    let note = "> 1 side of a merge conflict holds a call of `shared` and was not read: c.rs:7-8\n";
    assert!(
        out.contains("## callers (1)\n") && out.contains(note),
        "{out}"
    );
}

/// A test that calls the target often is one test, so the cap counts
/// tests: every file's first before any file's second.
#[test]
fn grok_lists_a_test_once_with_its_count_of_calls() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture(tmp.path(), "lib.py", "def target():\n    return 1\n");
    let mut many = String::from("from lib import target\n");
    for i in 0..9 {
        let _ = write!(many, "\ndef test_{i}():\n    target()\n    target()\n");
    }
    write_fixture(tmp.path(), "test_a.py", &many);
    let one = "from lib import target\n\ndef test_b():\n    target()\n";
    write_fixture(tmp.path(), "test_b.py", one);
    let result = grok_fx_c(tmp.path(), "target");
    assert_eq!((result.tests.rows.len(), result.tests.found), (8, 10));
    let out = whole(&result, tmp.path());
    assert!(out.contains("## tests (8 of 10)\n"), "{out}");
    assert!(out.contains("test_a.py:4 ×2\n"), "{out}");
    assert!(out.contains("test_b.py:4\n"), "{out}");
}

/// A function that is only passed on has no call, and lines that name it.
/// The lines of the function itself are not among them.
#[test]
fn grok_says_when_a_name_has_uses_but_no_call() {
    let tmp = tempfile::tempdir().unwrap();
    let source = "function handler(n) { return n && handler(n - 1); }\n\
                  function other() {}\nfunction called() {}\ncalled();\n\
                  app.get(\"/\", handler);\n";
    write_fixture(tmp.path(), "a.js", source);
    let note = "## callers (0)\n> No call found. 1 other line names `handler`, ";
    for (target, is_said) in [("handler", true), ("other", false), ("called", false)] {
        let out = whole(&grok_fx_c(tmp.path(), target), tmp.path());
        assert_eq!(out.contains("No call found"), is_said, "{out}");
        assert_eq!(out.contains(note), is_said, "{out}");
    }
}

/// The header is a label that names the target alone, as a caller's does.
#[test]
fn the_header_names_the_type_that_holds_the_target() {
    let tmp = tempfile::tempdir().unwrap();
    let source = "class Shape {\n public:\n  int area() const { return 1; }\n};\n\
                  int free_one() { return 2; }\n";
    write_fixture(tmp.path(), "a.h", source);
    for (target, header) in [
        ("a.h:3", "# grok: Shape.area [a.h:3]\n"),
        ("area", "# grok: Shape.area [a.h:3]\n"),
        ("free_one", "# grok: free_one [a.h:5]\n"),
    ] {
        let out = whole(&grok_fx_c(tmp.path(), target), tmp.path());
        assert!(out.starts_with(header), "{out}");
    }
}

/// Many callers in test files fill the tests section; the callers section
/// still lists the production callers.
#[test]
fn grok_keeps_its_callers_when_test_callers_outnumber_them() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture(
        tmp.path(),
        "src/lib.rs",
        "pub fn target_fn() -> u32 { 1 }\n",
    );
    let mut prod = String::new();
    for i in 0..75 {
        let _ = writeln!(prod, "pub fn c{i}() -> u32 {{ target_fn() }}");
    }
    write_fixture(tmp.path(), "src/callers.rs", &prod);
    let mut tests = String::new();
    for i in 0..65 {
        let _ = writeln!(
            tests,
            "#[test]\nfn t{i}() {{ assert_eq!(target_fn(), 1); }}"
        );
    }
    write_fixture(tmp.path(), "src/cases_test.rs", &tests);
    let bloom = BloomFilterCache::default();
    let result = gather(
        "target_fn",
        Walk::new(tmp.path(), WalkConfig::default()),
        &bloom,
        GrokCaps::default(),
        &Config::default(),
    )
    .unwrap();
    assert_eq!((result.callers.rows.len(), result.callers.found), (5, 75));
    assert_eq!((result.tests.rows.len(), result.tests.found), (8, 65));
    let text = whole(&result, tmp.path());
    assert!(text.contains("## callers (5 of 75)"), "{text}");
    assert!(text.contains("## tests (8 of 65)"), "{text}");
}

fn target_in_file(name: &str, start: u32, end: u32, path: &str) -> ResolvedTarget {
    ResolvedTarget {
        name: name.to_string(),
        path: PathBuf::from(path),
        lines: LineRange::new(start, end).unwrap(),
        signature: None,
        doc: None,
        other_def_count: 0,
        unread_sides: Vec::new(),
    }
}

#[test]
fn siblings_top_level_skips_target_and_imports() {
    let entries = vec![
        make_entry(OutlineKind::Import, "std::fs", 1, 1),
        make_entry(OutlineKind::Function, "target", 5, 10),
        make_entry(OutlineKind::Function, "alpha", 12, 15),
        make_entry(OutlineKind::Function, "beta", 17, 20),
    ];
    let target = target_in_file("target", 5, 10, "src/a.rs");
    let sibs = collect_siblings(&entries, &target, &spec(Lang::Python).words, 8).rows;
    let names: Vec<&str> = sibs.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["alpha", "beta"]);
}

#[test]
fn siblings_methods_uses_parent_children() {
    let mut class = make_entry(OutlineKind::Class, "MyStruct", 1, 50);
    class
        .children
        .push(make_entry(OutlineKind::Function, "target", 5, 10));
    class
        .children
        .push(make_entry(OutlineKind::Function, "peer_a", 12, 15));
    class
        .children
        .push(make_entry(OutlineKind::Function, "peer_b", 17, 20));
    let entries = vec![
        class,
        make_entry(OutlineKind::Function, "unrelated_top_level", 60, 65),
    ];
    let target = target_in_file("target", 5, 10, "src/a.rs");
    let sibs = collect_siblings(&entries, &target, &spec(Lang::Python).words, 8).rows;
    let names: Vec<&str> = sibs.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["peer_a", "peer_b"],
        "should pick parent children, not top-level"
    );
}

#[test]
fn siblings_functions_before_fields() {
    let entries = vec![
        make_entry(OutlineKind::Function, "target", 5, 10),
        make_entry(OutlineKind::Variable, "field_a", 12, 12),
        make_entry(OutlineKind::Function, "peer", 14, 18),
        make_entry(OutlineKind::Module, "inner", 20, 22),
        make_entry(OutlineKind::Property, "size", 24, 24),
    ];
    let target = target_in_file("target", 5, 10, "src/a.rs");
    let sibs = collect_siblings(&entries, &target, &spec(Lang::Python).words, 8).rows;
    let kinds: Vec<&str> = sibs.iter().map(|s| s.label.as_str()).collect();
    assert_eq!(
        kinds,
        vec!["fn", "var", "mod", "prop"],
        "functions sort first, and each has its word"
    );
}

/// The list is cut from its end, so blocks of a type listed already must
/// not take the place of another definition.
#[test]
fn siblings_that_define_a_name_come_before_impls() {
    let entries = vec![
        make_entry(OutlineKind::Function, "target", 5, 10),
        make_entry(OutlineKind::Impl, "Config", 12, 14),
        make_entry(OutlineKind::Struct, "Searcher", 16, 18),
    ];
    let target = target_in_file("target", 5, 10, "src/a.rs");
    let sibs = collect_siblings(&entries, &target, &spec(Lang::Rust).words, 8).rows;
    let names: Vec<&str> = sibs.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["Searcher", "Config"]);
}

/// A header of many macros does not fill the list with them: the cap
/// keeps the functions beside the target, as they stand in the file.
#[test]
fn siblings_past_the_cap_are_those_farthest_from_the_target() {
    let at = |name, line| make_entry(OutlineKind::Function, name, line, line);
    let entries = [
        at("ALPHA", 1),
        at("BETA", 2),
        at("before", 9),
        at("target", 10),
        at("after", 11),
        at("later", 13),
        at("last", 90),
    ];
    let target = target_in_file("target", 10, 10, "a.h");
    let siblings = collect_siblings(&entries, &target, &spec(Lang::Cpp).words, 3);
    let names: Vec<&str> = siblings.rows.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        (names, siblings.found),
        (vec!["before", "after", "later"], 6)
    );
}

#[test]
fn grok_assembles_callees_callers_siblings_tests() {
    let tmp = tempfile::tempdir().unwrap();

    // Target file: defines `target_fn` which calls a helper, plus one sibling.
    let lib = "\
pub fn helper() -> u32 { 1 }

pub fn sibling_fn() {}

pub fn target_fn() {
    let _ = helper();
}
";
    write_fixture(tmp.path(), "src/lib.rs", lib);

    // Caller file: calls target_fn from a prod function.
    let caller = "\
use crate::target_fn;

pub fn caller_fn() {
    target_fn();
}
";
    write_fixture(tmp.path(), "src/caller.rs", caller);

    // Test file: calls target_fn from a test function.
    let tests = "\
use crate::target_fn;

#[test]
fn test_calls_target() {
    target_fn();
}
";
    write_fixture(tmp.path(), "src/lib.test.rs", tests);

    let bloom = BloomFilterCache::default();
    let result = gather(
        "target_fn",
        Walk::new(tmp.path(), WalkConfig::default()),
        &bloom,
        GrokCaps::default(),
        &Config::default(),
    )
    .unwrap();

    assert_eq!(result.target.name, "target_fn");

    let callee_names: Vec<&str> = result
        .callees_internal
        .rows
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    assert!(
        callee_names.contains(&"helper"),
        "expected helper in callees, got {callee_names:?}"
    );

    let caller_names: Vec<String> = result
        .callers
        .rows
        .iter()
        .map(|c| c.caller.to_string())
        .collect();
    assert!(
        caller_names.iter().any(|n| n == "caller_fn"),
        "expected caller_fn in callers, got {caller_names:?}"
    );

    let sibling_names: Vec<&str> = result
        .siblings
        .rows
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    assert!(
        sibling_names.contains(&"sibling_fn"),
        "expected sibling_fn in siblings, got {sibling_names:?}"
    );
    assert!(
        !sibling_names.contains(&"target_fn"),
        "target should not list itself as a sibling"
    );

    let test_names: Vec<String> = result
        .tests
        .rows
        .iter()
        .map(|t| t.name.to_string())
        .collect();
    assert!(
        test_names.iter().any(|n| n == "test_calls_target"),
        "expected test_calls_target in tests, got {test_names:?}"
    );

    // Tests and callers must not overlap.
    let caller_paths: HashSet<&Path> = result
        .callers
        .rows
        .iter()
        .map(|c| c.path.as_path())
        .collect();
    for t in &result.tests.rows {
        assert!(
            !caller_paths.contains(t.path.as_path()),
            "test file leaked into callers section"
        );
    }
}

/// Rust calls inside macro arguments are call sites. tree-sitter-rust parses
/// a macro's arguments as an opaque `token_tree`, so `assert!(target_fn())`
/// held no `call_expression` and the caller went unreported.
#[test]
fn grok_finds_rust_callers_inside_macro_arguments() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture(
        tmp.path(),
        "src/lib.rs",
        "pub fn target_fn() -> bool { true }\n",
    );
    let caller = "\
use crate::target_fn;

pub fn caller_fn() {
    assert!(target_fn());
}
";
    write_fixture(tmp.path(), "src/caller.rs", caller);

    let bloom = BloomFilterCache::default();
    let result = gather(
        "target_fn",
        Walk::new(tmp.path(), WalkConfig::default()),
        &bloom,
        GrokCaps::default(),
        &Config::default(),
    )
    .unwrap();

    let caller_names: Vec<String> = result
        .callers
        .rows
        .iter()
        .map(|c| c.caller.to_string())
        .collect();
    assert_eq!(caller_names, ["caller_fn"]);
}

/// The caller walk quit at 50 call sites, so grok's caller total was
/// wherever the threads stopped, and the callers shown changed between
/// runs. 60 files with two callers each: the total is exact, and the five
/// shown name five files, the same five every run.
#[test]
fn grok_caller_totals_are_exact_and_spread_across_files() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture(tmp.path(), "src/lib.rs", "pub fn target_fn() {}\n");
    for i in 0..60 {
        write_fixture(
            tmp.path(),
            &format!("src/c{i:02}.rs"),
            &format!("pub fn a{i}() {{ target_fn(); }}\npub fn b{i}() {{ target_fn(); }}\n"),
        );
    }
    let bloom = BloomFilterCache::default();
    let run = || {
        gather(
            "target_fn",
            Walk::new(tmp.path(), WalkConfig::default()),
            &bloom,
            GrokCaps::default(),
            &Config::default(),
        )
        .unwrap()
    };
    let first = run();
    assert_eq!(first.callers.found, 120);
    let shown = |r: &Answer| -> Vec<String> {
        r.callers
            .rows
            .iter()
            .map(|c| c.caller.to_string())
            .collect()
    };
    assert_eq!(shown(&first), ["a0", "a1", "a2", "a3", "a4"]);
    for _ in 0..3 {
        let again = run();
        assert_eq!(again.callers.found, 120);
        assert_eq!(shown(&again), shown(&first));
    }
}

/// Rust tests live in `tests/` and in `#[test]` functions, not in
/// `.test.`/`.spec.` files: both are tests, not callers.
#[test]
fn grok_counts_rust_test_dirs_and_test_functions_as_tests() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = "\
pub fn target_fn() -> u32 { 1 }

#[cfg(test)]
mod tests {
    use super::*;
    use tilth_core::WalkConfig;

    #[test]
    fn unit_calls_target() {
        let _ = target_fn();
    }
}
";
    write_fixture(tmp.path(), "src/lib.rs", lib);
    let integration = "\
use crate::target_fn;

#[test]
fn integration_calls_target() {
    let _ = target_fn();
}
";
    write_fixture(tmp.path(), "tests/target.rs", integration);

    let bloom = BloomFilterCache::default();
    let result = gather(
        "target_fn",
        Walk::new(tmp.path(), WalkConfig::default()),
        &bloom,
        GrokCaps::default(),
        &Config::default(),
    )
    .unwrap();

    let mut test_names: Vec<String> = result
        .tests
        .rows
        .iter()
        .map(|t| t.name.to_string())
        .collect();
    test_names.sort_unstable();
    assert_eq!(
        (test_names, result.callers.rows.len()),
        (
            vec![
                "integration_calls_target".to_string(),
                "tests.unit_calls_target".to_string()
            ],
            0
        )
    );
}

#[test]
fn print_renders_full_sections() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = "\
pub fn helper() -> u32 { 1 }
pub fn peer() {}

/// Doc line one.
/// Doc line two.
pub fn target() {
    let _ = helper();
}
";
    write_fixture(tmp.path(), "src/lib.rs", lib);
    let bloom = BloomFilterCache::default();
    let result = gather(
        "target",
        Walk::new(tmp.path(), WalkConfig::default()),
        &bloom,
        GrokCaps::default(),
        &Config::default(),
    )
    .unwrap();
    let rendered = whole(&result, tmp.path());

    assert!(
        rendered.starts_with("# grok: target [src/lib.rs:"),
        "actual: {rendered}"
    );
    assert!(rendered.contains("## signature"), "actual: {rendered}");
    assert!(rendered.contains("## callees"), "actual: {rendered}");
    assert!(rendered.contains("helper"), "actual: {rendered}");
    assert!(rendered.contains("## siblings"), "actual: {rendered}");
    assert!(rendered.contains("peer"), "actual: {rendered}");
    // No callers / tests in this fixture — sections must be omitted.
    assert!(!rendered.contains("## callers"), "actual: {rendered}");
    assert!(!rendered.contains("## tests"), "actual: {rendered}");
}

fn lines(first: u32, last: u32) -> LineRange {
    LineRange::new(first, last).unwrap()
}

/// The lines of `body`, joined, how many stand before the ones the cap
/// left out, and how many it left out.
fn held(body: &Body) -> (String, usize, usize) {
    (body.lines.join("\n"), body.head, body.left_out)
}

#[test]
fn a_body_under_the_cap_is_whole() {
    let content = "fn foo() {\n    let x = 1;\n    x + 1\n}\n";
    let whole = content.trim_end().to_owned();
    assert_eq!(held(&Body::slice(content, lines(1, 4), 60)), (whole, 4, 0));
}

#[test]
fn a_body_over_the_cap_holds_its_first_two_thirds_and_last_third() {
    let text: Vec<String> = (1..=30).map(|i| format!("line {i}")).collect();
    let ends = [&text[..6], &text[27..]].concat().join("\n");
    let body = Body::slice(&text.join("\n"), lines(1, 30), 9);
    assert_eq!(held(&body), (ends, 6, 21));
}

#[test]
fn a_body_of_no_lines_or_no_cap_holds_none() {
    for (lines, cap) in [(lines(4, 9), 60), (lines(1, 3), 0)] {
        let body = Body::slice("a\nb\nc", lines, cap);
        assert_eq!(body.lines, Vec::<String>::new());
    }
}

#[test]
fn a_body_ends_where_the_file_does() {
    let body = Body::slice("a\nb\nc", lines(1, 10), 60);
    assert_eq!(held(&body), ("a\nb\nc".to_owned(), 3, 0));
}

/// The grammar ends a C macro on the line after it, which is no line of its
/// body.
#[test]
fn a_body_holds_no_blank_last_line() {
    let tmp = tempfile::tempdir().unwrap();
    let code = "#define LIMIT \\\n  10\n\n#define MAX(a) \\\n  (a)\n\nint x;\n";
    write_fixture(tmp.path(), "m.c", code);
    for (name, whole) in [
        ("LIMIT", "#define LIMIT \\\n  10"),
        ("MAX", "#define MAX(a) \\\n  (a)"),
    ] {
        let bloom = BloomFilterCache::default();
        let walk = Walk::new(tmp.path(), WalkConfig::default());
        let config = Config::default();
        let result = gather(name, walk, &bloom, GrokCaps::default(), &config).unwrap();
        assert_eq!(held(&result.body), (whole.to_owned(), 2, 0));
    }
    write_fixture(
        tmp.path(),
        "f.c",
        "#define go run\n\nvoid f(void) { go(); }\n",
    );
    let bloom = BloomFilterCache::default();
    let walk = Walk::new(tmp.path(), WalkConfig::default());
    let config = Config::default();
    let result = gather("f", walk, &bloom, GrokCaps::default(), &config).unwrap();
    let (_, body) = result.delegate_body.expect("the macro f calls");
    assert_eq!(held(&body), ("#define go run".to_owned(), 1, 0));
}

#[test]
fn grok_includes_target_body() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = "\
pub fn target_fn() -> u32 {
    let x = 42;
    x + 1
}
";
    write_fixture(tmp.path(), "src/lib.rs", lib);
    let bloom = BloomFilterCache::default();
    let result = gather(
        "target_fn",
        Walk::new(tmp.path(), WalkConfig::default()),
        &bloom,
        GrokCaps::default(),
        &Config::default(),
    )
    .unwrap();
    assert!(
        held(&result.body).0.contains("let x = 42"),
        "body should contain target source, got {:?}",
        result.body
    );
    let rendered = whole(&result, tmp.path());
    assert!(
        rendered.contains("## body"),
        "format must surface body section"
    );
    assert!(rendered.contains("let x = 42"));
}

#[test]
fn grok_caps_truncate_results() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = "\
pub fn target() {
    a(); b(); c(); d(); e(); f(); g(); h();
}

fn a() {}
fn b() {}
fn c() {}
fn d() {}
fn e() {}
fn f() {}
fn g() {}
fn h() {}
";
    write_fixture(tmp.path(), "src/lib.rs", lib);

    let bloom = BloomFilterCache::default();
    let caps = GrokCaps {
        callees: 3,
        callers: 5,
        siblings: 2,
        tests: 8,
        body_lines: 60,
    };
    let result = gather(
        "target",
        Walk::new(tmp.path(), WalkConfig::default()),
        &bloom,
        caps,
        &Config::default(),
    )
    .unwrap();
    assert_eq!(result.callees_internal.rows.len(), 3, "callees capped");
    assert_eq!(result.siblings.rows.len(), 2, "siblings capped");
    assert!(
        result.callees_internal.found >= 8,
        "pre-cap total preserved"
    );
    assert!(result.siblings.found >= 8);
}

/// A function with a body of twenty statements.
fn long_body_fixture(name: &str) -> String {
    let mut s = format!("pub fn {name}() {{\n");
    for i in 0..20 {
        let _ = writeln!(s, "    let v{i} = {i};");
    }
    s.push_str("}\n");
    s
}

/// A second grok of a target gives its body again, whole. A repeat used
/// to come back cut to a preview marked "shown earlier", which a reader
/// who never got the first answer could do nothing with (#434).
#[test]
fn a_repeated_grok_gives_the_whole_body_again() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture(tmp.path(), "src/lib.rs", &long_body_fixture("big"));
    let bloom = BloomFilterCache::default();
    let grok_big = || {
        gather(
            "big",
            Walk::new(tmp.path(), WalkConfig::default()),
            &bloom,
            GrokCaps::default(),
            &Config::default(),
        )
        .unwrap()
    };

    let first = grok_big();
    let (text, ..) = held(&first.body);
    assert!(text.ends_with("    let v19 = 19;\n}"), "{text}");
    assert_eq!(first.body, grok_big().body);
}

/// Two groks of one target at the same moment both get the whole body:
/// neither call can take it from the other.
#[test]
fn concurrent_groks_of_one_target_both_get_the_whole_body() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture(tmp.path(), "src/lib.rs", &long_body_fixture("shared"));
    let bloom = BloomFilterCache::default();
    let barrier = std::sync::Barrier::new(2);
    let grok_shared = || {
        barrier.wait();
        gather(
            "shared",
            Walk::new(tmp.path(), WalkConfig::default()),
            &bloom,
            GrokCaps::default(),
            &Config::default(),
        )
        .unwrap()
    };

    let (a, b) = std::thread::scope(|s| {
        let ta = s.spawn(grok_shared);
        let tb = s.spawn(grok_shared);
        (ta.join().unwrap(), tb.join().unwrap())
    });

    let (text, ..) = held(&a.body);
    assert!(text.ends_with("    let v19 = 19;\n}"), "{text}");
    assert_eq!(a.body, b.body);
}

#[test]
fn a_short_body_is_the_same_on_a_repeat() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture(tmp.path(), "src/lib.rs", "pub fn tiny() { 1 }\n");
    let bloom = BloomFilterCache::default();
    let grok_tiny = || {
        gather(
            "tiny",
            Walk::new(tmp.path(), WalkConfig::default()),
            &bloom,
            GrokCaps::default(),
            &Config::default(),
        )
        .unwrap()
    };

    let first = grok_tiny();
    assert_eq!(held(&first.body).0, "pub fn tiny() { 1 }");
    assert_eq!(first.body, grok_tiny().body);
}

/// A grok after an edit shows the body as it is now.
#[test]
fn a_grok_after_an_edit_shows_the_edited_body() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture(tmp.path(), "src/lib.rs", &long_body_fixture("edited"));
    let bloom = BloomFilterCache::default();
    let grok_edited = || {
        gather(
            "edited",
            Walk::new(tmp.path(), WalkConfig::default()),
            &bloom,
            GrokCaps::default(),
            &Config::default(),
        )
        .unwrap()
    };

    let (before, ..) = held(&grok_edited().body);
    let changed = long_body_fixture("edited").replace("let v19 = 19;", "let v19 = 1900;");
    write_fixture(tmp.path(), "src/lib.rs", &changed);
    let (after, ..) = held(&grok_edited().body);

    assert!(before.contains("let v19 = 19;"), "{before}");
    assert!(after.contains("let v19 = 1900;"), "{after}");
}

/// A definition whose annotations, decorators or return type sit above
/// its name line is shown whole by a search after a grok of it, and by a
/// grok after a search. Each used to give the other's body as shown
/// earlier (#434).
#[test]
fn grok_and_search_each_show_an_annotated_definition_whole() {
    let lines = |indent: &str, end: &str| -> String {
        (0..20).fold(String::new(), |mut out, i| {
            let _ = writeln!(out, "{indent}v{i} = {i}{end}");
            out
        })
    };
    let body = lines("        int ", ";");
    let java = format!(
        "class Svc {{\n    @Override\n    public String run() {{\n{body}        return \"x\";\n    }}\n}}\n"
    );
    let py_body = lines("    ", "");
    let py = format!("@app.get(\"/r\")\ndef route():\n{py_body}    return 1\n");
    let c_body = lines("  int ", ";");
    let c = format!("static int\nrun_c(void)\n{{\n{c_body}  return 0;\n}}\n");
    for (file, fixture, query) in [
        ("Svc.java", java.as_str(), "run"),
        ("app.py", py.as_str(), "route"),
        ("r.c", c.as_str(), "run_c"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(tmp.path(), file, fixture);
        let bloom = BloomFilterCache::default();
        let cache = tilth_core::program::cache::OutlineCache::new();
        let search = || {
            let query = crate::search::Query {
                find: crate::search::Find::Symbol(crate::search::Names::parse(query).unwrap()),
                door: crate::search::Door::Mcp,
                walk: Walk::new(tmp.path(), Config::default().walk),
                context: None,
                full: false,
                expand: 1,
                budget: crate::fit::DEFAULT_BUDGET,
                fallback: None,
            };
            crate::search::answer(&query, &cache, &bloom).unwrap()
        };
        let grok_it = || {
            gather(
                query,
                Walk::new(tmp.path(), WalkConfig::default()),
                &bloom,
                GrokCaps::default(),
                &Config::default(),
            )
            .unwrap()
        };

        let grokked = grok_it();
        let found = search();
        let again = grok_it();
        let (text, ..) = held(&grokked.body);
        assert!(text.contains("v19 = 19"), "{file}: {text}");
        assert!(
            found.contains("v19 = 19"),
            "{file}: grok, then search: {found}"
        );
        assert_eq!(again.body, grokked.body, "{file}: search, then grok");
    }
}

#[test]
fn format_groups_callers_by_file() {
    // The fixture from existing tests already produces 1 caller in 1 file.
    // Verify the rendered output uses the grouped shape (file header + indented sites).
    let tmp = tempfile::tempdir().unwrap();
    let lib = r"
pub fn target() { let _ = 1; }
pub fn caller_a() { target(); }
pub fn caller_b() { target(); }
";
    write_fixture(tmp.path(), "src/lib.rs", lib);
    let bloom = BloomFilterCache::default();
    let result = gather(
        "target",
        Walk::new(tmp.path(), WalkConfig::default()),
        &bloom,
        GrokCaps::default(),
        &Config::default(),
    )
    .unwrap();
    let rendered = whole(&result, tmp.path());

    // File header appears once, then per-site lines are indented.
    let callers_block = rendered
        .split("## callers")
        .nth(1)
        .expect("## callers section missing");
    assert!(
        callers_block.contains("\n  src/lib.rs\n"),
        "expected file header in callers block: {callers_block}"
    );
    // Per-site lines render as `    [<line>]   in <fn>()`.
    assert!(
        callers_block.contains("in caller_a()"),
        "caller_a should appear: {callers_block}"
    );
    assert!(
        callers_block.contains("in caller_b()"),
        "caller_b should appear: {callers_block}"
    );
}

#[test]
fn format_groups_callees_by_file() {
    // target_fn calls helper (same file) and peer (same file). Verify
    // the single file header collapses both callees under it.
    let tmp = tempfile::tempdir().unwrap();
    let lib = r"
pub fn helper() -> u32 { 1 }
pub fn peer() {}
pub fn target_fn() {
    let _ = helper();
    peer();
}
";
    write_fixture(tmp.path(), "src/lib.rs", lib);
    let bloom = BloomFilterCache::default();
    let result = gather(
        "target_fn",
        Walk::new(tmp.path(), WalkConfig::default()),
        &bloom,
        GrokCaps::default(),
        &Config::default(),
    )
    .unwrap();
    let rendered = whole(&result, tmp.path());

    let callees_block = rendered
        .split("## callees")
        .nth(1)
        .expect("## callees section missing");
    // Both callees live under the same file header.
    let lib_pos = callees_block
        .find("\n  src/lib.rs\n")
        .expect("file header missing");
    let helper_pos = callees_block.find("helper").expect("helper missing");
    let peer_pos = callees_block.find("peer").expect("peer missing");
    assert!(lib_pos < helper_pos, "file header must precede helper");
    assert!(lib_pos < peer_pos, "file header must precede peer");
    // No second `src/lib.rs` header — the grouping collapsed them.
    let later = &callees_block[lib_pos + 1..];
    assert!(
        !later.contains("\n  src/lib.rs\n"),
        "file header should appear once, not duplicated"
    );
}

#[test]
fn read_delegate_content_caps_cross_file_reads() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("target.rs");
    let callee = tmp.path().join("callee.rs");
    std::fs::write(&callee, "fn delegate() { real_work() }\n").unwrap();

    // Same file: reuse the passed-in content, no disk read of `target`
    // (which is never written here).
    let same = read_delegate_content(&target, &target, "TARGET BODY", 1000);
    assert_eq!(same.as_deref(), Some("TARGET BODY"));

    // Cross-file under the cap: read the callee file.
    let small = read_delegate_content(&callee, &target, "TARGET BODY", 1000);
    assert!(small.is_some_and(|c| c.contains("real_work")));

    // Cross-file over the cap: skipped (cap=5 < the 30-byte callee). Guards
    // against pulling a huge or generated file into the bundle.
    let capped = read_delegate_content(&callee, &target, "TARGET BODY", 5);
    assert!(capped.is_none(), "oversized callee file must not be read");

    // Missing cross-file: None, not a panic.
    let missing = tmp.path().join("nope.rs");
    assert!(
        read_delegate_content(&missing, &target, "TARGET BODY", 1000).is_none(),
        "missing callee file must yield None, not panic"
    );
}

/// A wrapper function: small body (≤10 lines) that calls exactly one
/// internal function, with no external callees.
#[test]
fn thinwrap_wrapper_expands_delegate_body() {
    let tmp = tempfile::tempdir().unwrap();
    // `do_work` is the real implementation with its own distinct logic.
    // `wrapper` just delegates to it — a classic thin wrapper.
    let lib = r"pub fn do_work(x: u32) -> u32 {
    let step1 = x * 2;
    let step2 = step1 + 7;
    step2
}

pub fn wrapper(x: u32) -> u32 {
    do_work(x)
}
";
    write_fixture(tmp.path(), "src/lib.rs", lib);
    let bloom = BloomFilterCache::default();
    let result = gather(
        "wrapper",
        Walk::new(tmp.path(), WalkConfig::default()),
        &bloom,
        GrokCaps::default(),
        &Config::default(),
    )
    .unwrap();

    // The delegate body field must be set.
    assert!(
        result.delegate_body.is_some(),
        "thin wrapper must produce delegate_body"
    );

    // The callee's implementation line must be present in the delegate body,
    // not just in the wrapper's own body (which only contains `do_work(x)`).
    let (_, delegate) = result.delegate_body.as_ref().unwrap();
    let (delegate_text, ..) = held(delegate);
    assert!(
        delegate_text.contains("step1 = x * 2"),
        "delegate body must contain callee implementation, got: {delegate_text:?}"
    );

    // The wrapper's own body does NOT contain `step1`.
    assert!(
        !held(&result.body).0.contains("step1"),
        "wrapper body should not contain callee internals, got: {:?}",
        result.body
    );

    // The printer must emit a `## delegate body` section between body and callees.
    let rendered = whole(&result, tmp.path());
    assert!(
        rendered.contains("## delegate body"),
        "formatted output must contain delegate body heading, got: {rendered}"
    );
    assert!(
        rendered.contains("step1 = x * 2"),
        "formatted output must contain callee implementation line, got: {rendered}"
    );
    // Delegate body section must appear before the callees section.
    let delegate_pos = rendered
        .find("## delegate body")
        .expect("## delegate body missing");
    let callees_pos = rendered.find("## callees").expect("## callees missing");
    assert!(
        delegate_pos < callees_pos,
        "delegate body must appear before callees section"
    );
}

/// A non-wrapper function: body > `WRAPPER_MAX_BODY_LINES`. Must NOT expand.
#[test]
fn thinwrap_non_wrapper_does_not_expand() {
    let tmp = tempfile::tempdir().unwrap();
    // Substantial function body (> 10 lines).
    let mut lib = String::from("pub fn helper() -> u32 { 42 }\n\npub fn big_fn() {\n");
    for i in 0..12u32 {
        let _ = writeln!(lib, "    let v{i} = {i};");
    }
    lib.push_str("    let _ = helper();\n}\n");
    write_fixture(tmp.path(), "src/lib.rs", &lib);
    let bloom = BloomFilterCache::default();
    let result = gather(
        "big_fn",
        Walk::new(tmp.path(), WalkConfig::default()),
        &bloom,
        GrokCaps::default(),
        &Config::default(),
    )
    .unwrap();

    // Body is large — no delegate expansion.
    assert!(
        result.delegate_body.is_none(),
        "large-body function must not produce delegate_body"
    );
    let rendered = whole(&result, tmp.path());
    assert!(
        !rendered.contains("## delegate body"),
        "large-body function must not render delegate body section"
    );
}

/// A function with multiple callees: must NOT expand even if body is short.
#[test]
fn thinwrap_multiple_callees_does_not_expand() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = r"pub fn a() -> u32 { 1 }
pub fn b() -> u32 { 2 }

pub fn multi(x: u32) -> u32 {
    a() + b()
}
";
    write_fixture(tmp.path(), "src/lib.rs", lib);
    let bloom = BloomFilterCache::default();
    let result = gather(
        "multi",
        Walk::new(tmp.path(), WalkConfig::default()),
        &bloom,
        GrokCaps::default(),
        &Config::default(),
    )
    .unwrap();

    assert!(
        result.delegate_body.is_none(),
        "multi-callee function must not produce delegate_body"
    );
    let rendered = whole(&result, tmp.path());
    assert!(
        !rendered.contains("## delegate body"),
        "multi-callee function must not render delegate body section"
    );
}

/// Beside its one callee in the project it calls another, so it does more
/// than hand its work on.
#[test]
fn thinwrap_external_callee_does_not_expand() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = "fn a() -> u32 { 1 }\n\nfn b() -> u32 {\n    elsewhere();\n    a()\n}\n";
    write_fixture(tmp.path(), "src/lib.rs", lib);
    let result = gather(
        "b",
        Walk::new(tmp.path(), WalkConfig::default()),
        &BloomFilterCache::default(),
        GrokCaps::default(),
        &Config::default(),
    )
    .unwrap();
    assert_eq!(result.callees_external.rows, ["elsewhere"]);
    assert!(result.delegate_body.is_none());
}

/// No recursion: a wrapper whose single callee is itself a thin wrapper
/// must only expand ONE level — the immediate callee, not its callee too.
#[test]
fn thinwrap_no_recursion_one_level_only() {
    let tmp = tempfile::tempdir().unwrap();
    // inner_impl is the real work; mid delegates to inner_impl (a wrapper);
    // outer delegates to mid (another wrapper). We grok outer.
    // Only mid's body should appear in the delegate body — not inner_impl's.
    let lib = r"pub fn inner_impl(x: u32) -> u32 {
    let result = x * x + 1;
    result
}

pub fn mid(x: u32) -> u32 {
    inner_impl(x)
}

pub fn outer(x: u32) -> u32 {
    mid(x)
}
";
    write_fixture(tmp.path(), "src/lib.rs", lib);
    let bloom = BloomFilterCache::default();
    let result = gather(
        "outer",
        Walk::new(tmp.path(), WalkConfig::default()),
        &bloom,
        GrokCaps::default(),
        &Config::default(),
    )
    .unwrap();

    // Delegate body is set (outer is a thin wrapper around mid).
    assert!(
        result.delegate_body.is_some(),
        "outer is a thin wrapper — must produce delegate_body"
    );

    let (callee, delegate) = result.delegate_body.as_ref().unwrap();
    let (delegate_text, ..) = held(delegate);
    // The immediate callee is `mid`, not `inner_impl`.
    assert_eq!(
        callee.name, "mid",
        "delegate callee should be 'mid', got {:?}",
        callee.name
    );
    // mid's own body contains only the call to inner_impl.
    assert!(
        delegate_text.contains("inner_impl"),
        "mid's body must contain the inner_impl call, got: {delegate_text:?}"
    );
    // inner_impl's internals (`result = x * x + 1`) must NOT appear —
    // that would indicate two levels of expansion.
    assert!(
        !delegate_text.contains("x * x + 1"),
        "two-level expansion must not occur — inner_impl body must not appear, got: {delegate_text:?}"
    );
}

/// A large function (definition span > `WRAPPER_MAX_BODY_LINES`) that happens to
/// call exactly one internal helper must NOT be treated as a wrapper.
#[test]
fn thinwrap_large_single_call_fn_not_expanded() {
    let mut lib =
        String::from("pub fn helper(x: u32) -> u32 { x + 1 }\n\npub fn biggish(x: u32) -> u32 {\n");
    // 18 trivial bindings push the span past WRAPPER_MAX_BODY_LINES; the
    // lone call is the single internal callee.
    for i in 0..18 {
        let _ = writeln!(lib, "    let v{i} = x;");
    }
    lib.push_str("    helper(v17)\n}\n");

    let tmp = tempfile::tempdir().unwrap();
    write_fixture(tmp.path(), "src/lib.rs", &lib);
    let bloom = BloomFilterCache::default();

    let result = gather(
        "biggish",
        Walk::new(tmp.path(), WalkConfig::default()),
        &bloom,
        GrokCaps::default(),
        &Config::default(),
    )
    .unwrap();
    assert!(result.delegate_body.is_none(), "a large fn is no wrapper");
}

#[test]
fn type_method_regression_real_impl_block() {
    // Regression for commit 2f7c448 (fix #61): `Type::method` qualified targets
    // must resolve to the method itself, not return NotFound. The `start_line`
    // assertion confirms the resolver lands on the method inside the impl block.
    let tmp = tempfile::tempdir().unwrap();
    let body = "\
pub struct OutlineCache;

pub struct ParsedFile;

impl OutlineCache {
    pub fn new() -> Self {
        Self
    }

    pub fn get_or_parse(&self, _path: &str) -> Option<ParsedFile> {
        None
    }
}
";
    write_fixture(tmp.path(), "src/cache.rs", body);

    for spec in ["OutlineCache::get_or_parse", "OutlineCache.get_or_parse"] {
        let Resolved { target, .. } = resolve(
            spec,
            Walk::new(tmp.path(), WalkConfig::default()),
            &Config::default(),
        )
        .unwrap_or_else(|e| panic!("`{spec}` must resolve, got: {e}"));
        assert_eq!(
            target.name, "get_or_parse",
            "`{spec}` must resolve to method `get_or_parse`, not the qualified form"
        );
        // get_or_parse is the 10th line of the fixture (new() occupies lines 6-8);
        // assert the exact line so a wrong resolution to `new` or a stub would fail.
        assert_eq!(
            target.lines.first(),
            10,
            "`{spec}` resolved to line {} — expected get_or_parse at line 10",
            target.lines.first()
        );
        assert_eq!(
            target.other_def_count, 0,
            "exactly one `get_or_parse` definition in the fixture"
        );
    }
}

/// A definition the outline lists no entry for, such as a struct field,
/// resolves to its own lines, never to the type that holds it.
#[test]
fn grok_resolves_a_field_to_its_own_lines() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture(
        tmp.path(),
        "config.rs",
        "pub struct Config {\n    pub name: String,\n    pub max_depth: usize,\n}\n",
    );
    let result = gather(
        "max_depth",
        Walk::new(tmp.path(), WalkConfig::default()),
        &BloomFilterCache::default(),
        GrokCaps::default(),
        &Config::default(),
    )
    .expect("grok max_depth");
    assert_eq!(result.target.name, "max_depth");
    assert_eq!(result.target.lines, LineRange::one(3));
}

/// Go package-level `type` and grouped `const` declarations resolve by
/// name, each to its own spec's line and siblings.
#[test]
fn grok_resolves_go_type_and_grouped_const() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture(
        tmp.path(),
        "main.go",
        tilth_core::program::fixtures::GO_DECLARATIONS_FIXTURE,
    );

    let bloom = BloomFilterCache::default();
    for (name, line) in [("Server", 9), ("StatusActive", 4)] {
        let result = gather(
            name,
            Walk::new(tmp.path(), WalkConfig::default()),
            &bloom,
            GrokCaps::default(),
            &Config::default(),
        )
        .unwrap_or_else(|e| panic!("grok {name} failed: {e}"));
        assert_eq!(result.target.name, name);
        assert_eq!(result.target.lines, LineRange::one(line), "{name} range");
        let sibling_names: Vec<&str> = result
            .siblings
            .rows
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert!(
            sibling_names.contains(&"NewServer"),
            "{name}: expected NewServer among siblings, got {sibling_names:?}"
        );
    }
}

fn assert_test_callers(fixtures: [(&str, &str); 3]) {
    let tmp = tempfile::tempdir().unwrap();
    for (path, source) in fixtures {
        write_fixture(tmp.path(), path, source);
    }
    let bloom = BloomFilterCache::default();
    let result = gather(
        "target",
        Walk::new(tmp.path(), WalkConfig::default()),
        &bloom,
        GrokCaps::default(),
        &Config::default(),
    )
    .unwrap();
    assert_eq!(result.callers.found, 1);
    assert_eq!(result.tests.found, 1);
    assert!(result.callers.rows[0].path.ends_with(fixtures[1].0));
    assert!(result.tests.rows[0].path.ends_with(fixtures[2].0));
}

#[test]
fn grok_recognizes_go_test_callers() {
    assert_test_callers([
        ("main.go", "package example\nfunc target() {}\n"),
        (
            "test_support.go",
            "package example\nfunc caller() { target() }\n",
        ),
        (
            "main_test.go",
            "package example\nfunc TestTarget() { target() }\n",
        ),
    ]);
}

#[test]
fn grok_recognizes_python_test_callers() {
    assert_test_callers([
        ("main.py", "def target():\n    pass\n"),
        ("test_support/worker.py", "def caller():\n    target()\n"),
        ("test_main.py", "def test_target():\n    target()\n"),
    ]);
}

/// A file under a `tests` directory is a test, whatever its name, as
/// it is to search, which lists it under `## Tests`.
#[test]
fn grok_files_a_caller_under_a_tests_directory_as_a_test() {
    assert_test_callers([
        ("pkg/core.py", "def target():\n    pass\n"),
        ("pkg/app.py", "def run():\n    target()\n"),
        ("tests/helpers.py", "def helper():\n    target()\n"),
    ]);
}

/// A callee that only its name ties to the call says so, and one whose
/// name two types share is counted, not guessed.
#[test]
fn a_callee_found_by_name_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture(
        tmp.path(),
        "till.rs",
        "struct Till;\nimpl Till {\n    fn ring(&self) {}\n    fn close(&self) {}\n}\nstruct Shop;\nimpl Shop {\n    fn close(&self) {}\n}\nfn pay() {}\nfn target(a: Till) {\n    pay();\n    a.ring();\n    a.close();\n    a.len();\n}\n",
    );
    let result = gather(
        "target",
        Walk::new(tmp.path(), WalkConfig::default()),
        &BloomFilterCache::default(),
        GrokCaps::default(),
        &Config::default(),
    )
    .unwrap();
    let rendered = whole(&result, tmp.path());
    assert!(
        rendered.contains(
            "## callees (2 internal, 1 extern)\n  \
             till.rs\n    \
             ring                 [3-3]   fn ring(&self) (by name)\n    \
             pay                  [10-10]   fn pay()\n\
             len                  extern\n\
             ... and 1 more by name only\n"
        ),
        "{rendered}"
    );
}

/// Every unresolved callee whose name a big imported file held was
/// pinned on that file, so `log` was "defined" in `big.js`. Callees
/// stay extern, and the block names once each big imported file that
/// holds one of their names: they may be defined there.
#[test]
fn an_imported_file_over_the_size_limit_is_named_under_the_callees() {
    let tmp = tempfile::tempdir().unwrap();
    let limit = usize::try_from(tilth_core::program::source::MAX_FILE_SIZE).unwrap();
    let filler = "// padding line to push the file over the size limit\n";
    let pad = filler.repeat(limit / filler.len() + 1);
    write_fixture(
        tmp.path(),
        "big.js",
        &format!("export function bigHelper(x) {{ log(x); return x; }}\n{pad}"),
    );
    write_fixture(tmp.path(), "unused.js", &pad);
    write_fixture(
        tmp.path(),
        "small.js",
        "export function small(x) { return x; }\n",
    );
    write_fixture(
        tmp.path(),
        "a.js",
        "import { bigHelper } from './big';\nimport { small } from './small';\n\
         import './unused';\n\
         export function target() {\n  log(1);\n  return bigHelper(small(1)) + outside(2);\n}\n",
    );
    let bloom = BloomFilterCache::default();
    let result = gather(
        "target",
        Walk::new(tmp.path(), WalkConfig::default()),
        &bloom,
        GrokCaps::default(),
        &Config::default(),
    )
    .unwrap();
    let rendered = whole(&result, tmp.path());
    assert!(
        rendered.contains("## callees (1 internal, 3 extern)"),
        "{rendered}"
    );
    for name in ["bigHelper", "log", "outside"] {
        assert!(
            rendered.contains(&format!("{name:<20} extern")),
            "{rendered}"
        );
    }
    assert_eq!(
        rendered
            .matches("callees may be defined in big.js (over 500 KB, not parsed)")
            .count(),
        1,
        "{rendered}"
    );
    assert!(!rendered.contains("unused.js"), "{rendered}");
}

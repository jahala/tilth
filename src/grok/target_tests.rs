//! What a grok's target resolves to, from its text down to the entry of the
//! outline.

use std::fs;
use std::path::{Path, PathBuf};

use tilth_core::program::fixtures::UNREAD_THEIRS_FIXTURE;
use tilth_core::program::shown;
use tilth_core::program::table::spec;
use tilth_core::{BloomFilterCache, Lang, OutlineKind, Parsed, Walk, WalkConfig, outline_entries};

use super::answer::ResolvedTarget;
use super::fit;
use super::target::{
    Resolved, TargetSpec, find_by_start_line, find_entry_at_line, parse_target_spec, resolve,
    resolve_by_name, resolve_by_path_line,
};
use super::tests::{make_entry, write_fixture};
use super::{GrokCaps, Request, collect_siblings, gather, grok};
use crate::config::Config;
use crate::error::Error;
use crate::scope::Scope;

/// What `spec` resolves to in `dir`.
fn grok_target(dir: &Path, spec: &str) -> Result<ResolvedTarget, Error> {
    let bloom = BloomFilterCache::default();
    gather(
        spec,
        Walk::new(dir, WalkConfig::default()),
        &bloom,
        GrokCaps::default(),
        &Config::default(),
    )
    .map(|r| r.target)
}

#[test]
fn parse_spec_bare_symbol() {
    assert_eq!(
        parse_target_spec("parse_unified_diff"),
        TargetSpec::Symbol("parse_unified_diff".to_string())
    );
}

#[test]
fn parse_spec_path_line() {
    assert_eq!(
        parse_target_spec("src/diff/parse.rs:7"),
        TargetSpec::PathLine {
            path: PathBuf::from("src/diff/parse.rs"),
            line: 7,
        }
    );
}

#[test]
fn parse_spec_type_path_is_symbol() {
    // `Box::new` must not parse as path:line — the right side isn't numeric.
    assert_eq!(
        parse_target_spec("Box::new"),
        TargetSpec::Symbol("Box::new".to_string())
    );
}

#[test]
fn parse_spec_path_without_an_ending_and_line() {
    assert_eq!(
        parse_target_spec("Makefile:42"),
        TargetSpec::PathLine {
            path: PathBuf::from("Makefile"),
            line: 42,
        }
    );
}

#[test]
fn parse_spec_trailing_colon_no_digits_is_symbol() {
    assert_eq!(
        parse_target_spec("foo:"),
        TargetSpec::Symbol("foo:".to_string())
    );
}

#[test]
fn parse_spec_dotted_path_line() {
    // No directory but contains `.` — still a path:line.
    assert_eq!(
        parse_target_spec("parse.rs:99"),
        TargetSpec::PathLine {
            path: PathBuf::from("parse.rs"),
            line: 99,
        }
    );
}

/// Each resolve path hands the grok the `Parsed` it made, so one grok
/// parses its target's file once. The walks that parse every file that
/// names the target, for its callers and for a name's definition, each
/// parse it once more (#487).
#[test]
fn a_grok_parses_its_target_file_once_beside_the_walks() {
    let tmp = tempfile::tempdir().unwrap();
    let engine = "// a grok parses this once\npub fn helper() -> u32 { 1 }\npub fn start() -> u32 {\n    helper()\n}\n";
    write_fixture(tmp.path(), "engine.rs", engine);
    write_fixture(tmp.path(), "main.rs", "fn main() {\n    start();\n}\n");
    for (spec, walks) in [("start", 2), ("engine.rs:4", 1)] {
        let before = tilth_core::program::parses::of(engine);
        assert_eq!(grok_target(tmp.path(), spec).unwrap().name, "start");
        assert_eq!(
            tilth_core::program::parses::of(engine) - before,
            1 + walks,
            "{spec}"
        );
    }
}

#[test]
fn grok_of_a_type_answers_with_the_type_and_not_its_constructor() {
    for (class_in, class, constructor_in, constructor) in [
        ("Bank.java", "class Bank {\n  Bank() {}\n}\n", "a.java", ""),
        ("Bank.cs", "class Bank {\n  Bank() {}\n}\n", "a.cs", ""),
        // A file at the top of the scope ranks above one deep in it.
        (
            "include/org/shop/money/v1/bank.hpp",
            "class Bank {\n  Bank();\n  Bank(int size) {}\n};\n",
            "bank.cpp",
            "Bank::Bank() {}\n",
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(tmp.path(), class_in, class);
        write_fixture(tmp.path(), constructor_in, constructor);
        let target = grok_target(tmp.path(), "Bank").unwrap();
        // The constructors stand in another file, or below the first line.
        assert_eq!(
            (target.path, target.lines.first()),
            (tmp.path().join(class_in), 1),
        );
    }
}

/// An operator, a destructor and an indexer have names no word search
/// matches.
#[test]
fn grok_finds_a_member_named_by_a_keyword_or_a_sign() {
    let tmp = tempfile::tempdir().unwrap();
    let source = "class Money {\n  ~Money() {}\n  public static Money operator +(Money a, Money b) => a;\n  public static implicit operator int(Money m) => 1;\n  public int this[int at] => 1;\n}\n";
    write_fixture(tmp.path(), "Money.cs", source);
    for (name, line) in [
        ("~Money", 2),
        ("operator +", 3),
        ("operator int", 4),
        ("this", 5),
    ] {
        let target = grok_target(tmp.path(), name).unwrap();
        assert_eq!((target.name.as_str(), target.lines.first()), (name, line));
    }
}

/// A name declared beside others, or in a pattern, is the target, and the
/// declaration it shares with them is no sibling of it.
#[test]
fn grok_answers_with_the_name_asked_for_among_several() {
    let tmp = tempfile::tempdir().unwrap();
    let source = "let a = 1, b = 2;\nconst {\n  left,\n  at: right,\n} = pair;\n";
    write_fixture(tmp.path(), "a.js", source);
    for (asked, name, line, sibling) in [
        ("b", "b", 1, "{ left, at: right }"),
        ("right", "right", 2, "a, b"),
        ("a.js:2", "left", 2, "a, b"),
    ] {
        let target = grok_target(tmp.path(), asked).unwrap();
        assert_eq!((target.name.as_str(), target.lines.first()), (name, line));
        let parsed = Parsed::new(source.to_string(), Lang::JavaScript).unwrap();
        let entries = outline_entries(&parsed);
        let siblings = collect_siblings(&entries, &target, &spec(Lang::JavaScript).words, 8).rows;
        let names: Vec<&str> = siblings.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, [sibling], "{asked}");
    }
}

/// A type and its constructors share a name and are one answer. Another
/// type of the name is a rival, and so are constructors to each other.
#[test]
fn a_constructor_does_not_make_its_type_ambiguous() {
    for (file, class, constructors) in [
        (
            "a.java",
            "class Bank {\n  Bank() {}\n  Bank(int size) {}\n}\n",
            "Bank.Bank",
        ),
        (
            "a.cs",
            "class Bank {\n  Bank() {}\n  Bank(int size) {}\n}\n",
            "Bank.Bank",
        ),
        (
            "a.cpp",
            "class Bank {\n  Bank() {}\n  Bank(int size) {}\n};\n",
            "Bank::Bank",
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(tmp.path(), file, class);
        let others = |target| grok_target(tmp.path(), target).unwrap().other_def_count;
        assert_eq!(others("Bank"), 0, "{file}");
        assert_eq!(others(constructors), 1, "{file}");
        write_fixture(tmp.path(), &format!("other/{file}"), class);
        assert_eq!(others("Bank"), 1, "{file}");
    }
}

/// A qualified target resolves to the definition its owner holds, with
/// either separator, and not to another owner's definition of the name.
#[test]
fn grok_resolves_a_qualified_name_by_its_owner() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture(
        tmp.path(),
        "m.rs",
        "pub struct A;\npub struct B;\nimpl A {\n    pub fn run(&self) {}\n}\nimpl B {\n    pub fn run(&self) {}\n}\n",
    );
    write_fixture(
        tmp.path(),
        "q.ts",
        "class Target { foo() { return 1; } }\nclass Other { foo() { return 2; } }\n",
    );
    write_fixture(
        tmp.path(),
        "store.py",
        "class Store:\n    def get(self, key):\n        return key\n\nclass Cache:\n    def get(self, key):\n        return 1\n",
    );
    write_fixture(
        tmp.path(),
        "render.go",
        "package render\n\nfunc (r JSON) Render() error { return nil }\n\nfunc (r XML) Render() error { return nil }\n",
    );
    write_fixture(
        tmp.path(),
        "response.js",
        "req.get = function () {};\nres.get = res.header = function () {};\nView.prototype.draw = () => {};\n",
    );
    for (spec, file, line, name) in [
        ("B::run", "m.rs", 7, "run"),
        ("B.run", "m.rs", 7, "run"),
        ("A::run", "m.rs", 4, "run"),
        ("Other.foo", "q.ts", 2, "foo"),
        ("Target.foo", "q.ts", 1, "foo"),
        ("Cache.get", "store.py", 6, "get"),
        ("XML.Render", "render.go", 5, "Render"),
        ("res.get", "response.js", 2, "get"),
        ("res.header", "response.js", 2, "header"),
        ("View.draw", "response.js", 3, "draw"),
    ] {
        let target = grok_target(tmp.path(), spec).unwrap();
        assert_eq!(
            (
                target.path.file_name().unwrap().to_str().unwrap(),
                target.lines.first(),
                target.name.as_str()
            ),
            (file, line, name),
            "{spec}"
        );
        assert_eq!(target.other_def_count, 0, "{spec} has one definition");
    }
}

/// A qualifier naming a package, a module or `Self`/`self`/`this` finds
/// the definition by its name, as grok's bare-name retry did before
/// #296, and an Elixir dotted module is found by its full name.
#[test]
fn grok_resolves_names_qualified_by_a_module_or_self() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture(
        tmp.path(),
        "gin.go",
        "package gin\n\nfunc New() int {\n\treturn 1\n}\n",
    );
    write_fixture(
        tmp.path(),
        "runner.rs",
        "pub struct Runner;\nimpl Runner {\n    pub fn new() -> Self {\n        Runner\n    }\n    pub fn run(&self) {}\n}\n",
    );
    write_fixture(tmp.path(), "symbol.rs", "pub fn search() {}\n");
    write_fixture(
        tmp.path(),
        "accounts.ex",
        "defmodule MyApp.Accounts do\n  def get_user(id), do: id\nend\n",
    );
    for (spec, file, line) in [
        ("gin.New", "gin.go", 3),
        ("Self::new", "runner.rs", 3),
        ("self.run", "runner.rs", 6),
        ("crate::search::symbol::search", "symbol.rs", 1),
        ("MyApp.Accounts", "accounts.ex", 1),
        ("MyApp.Accounts.get_user", "accounts.ex", 2),
    ] {
        let target = grok_target(tmp.path(), spec).unwrap_or_else(|e| panic!("{spec}: {e}"));
        assert_eq!(
            (
                target.path.file_name().unwrap().to_str().unwrap(),
                target.lines.first()
            ),
            (file, line),
            "{spec}"
        );
    }
}

/// grok lists the callers of a name spelled with a trailing `!` or a
/// non-ASCII letter, which the callers pre-filter once dropped (#375).
#[test]
fn grok_lists_the_callers_of_a_bang_or_non_ascii_name() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture(
        tmp.path(),
        "order.rb",
        "class Order\n  def persist!\n    true\n  end\nend\n\norder.persist!\n",
    );
    write_fixture(
        tmp.path(),
        "uni.py",
        "def größe():\n    return 1\n\ndef main():\n    return größe()\n",
    );
    for (spec, line) in [("persist!", 7), ("größe", 5)] {
        let bloom = BloomFilterCache::default();
        let result = gather(
            spec,
            Walk::new(tmp.path(), WalkConfig::default()),
            &bloom,
            GrokCaps::default(),
            &Config::default(),
        )
        .unwrap_or_else(|e| panic!("{spec}: {e}"));
        let lines: Vec<u32> = result.callers.rows.iter().map(|m| m.line).collect();
        assert_eq!(lines, [line], "{spec}");
    }
}

/// A qualified target whose owner holds no definition of the name is not
/// found, and the error names the definitions there are.
#[test]
fn grok_names_the_owners_when_the_qualifier_matches_none() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture(
        tmp.path(),
        "m.rs",
        "pub struct A;\nimpl A {\n    pub fn run(&self) {}\n}\npub fn run() {}\n",
    );
    match grok_target(tmp.path(), "Gamma::run").unwrap_err() {
        Error::NotFound { path, suggestion } => {
            assert_eq!(path, PathBuf::from("Gamma::run"));
            assert_eq!(suggestion.as_deref(), Some("A::run (m.rs:3), run (m.rs:5)"));
        }
        other => panic!("expected NotFound, got {other}"),
    }
}

/// A name that only skipped files hold is not known to be missing, so
/// the error names them.
#[test]
fn grok_names_the_skipped_files_that_hold_an_undefined_name() {
    let tmp = tempfile::tempdir().unwrap();
    let limit = usize::try_from(tilth_core::program::source::MAX_FILE_SIZE).unwrap();
    let big = "// padding\n".repeat(limit / 10) + "fn far() {}\nfn run() {}\n";
    for (name, text) in [
        ("big.rs", big.as_str()),
        ("x.min.js", "function far(){}function packed(){}"),
        ("m.rs", "struct A;\nimpl A { fn run(&self) {} }\n"),
        // A usage defines nothing, so the minified file is still named.
        ("use.js", "packed();\n"),
    ] {
        write_fixture(tmp.path(), name, text);
    }
    let large =
        |name| format!("\n> 1 file over 500 KB contains `{name}` and was not searched: big.rs");
    let minified =
        |name| format!("\n> 1 minified file contains `{name}` and was not searched: x.min.js");
    for (target, notes) in [
        ("far", large("far") + &minified("far")),
        ("packed", minified("packed")),
        ("B::run", large("run") + "\ndid you mean: A::run (m.rs:2)"),
    ] {
        let error = grok_target(tmp.path(), target).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("not found in the files searched: {target}{notes}")
        );
        assert_eq!(error.exit(), crate::exit::Exit::Missing);
    }
    let error = grok_target(tmp.path(), "absent").unwrap_err();
    assert_eq!(error.to_string(), "not found: absent");
}

/// A definition on the side of a merge conflict that a parse leaves out
/// is named, with the side's lines, by its name and by its place.
#[test]
fn grok_names_the_unread_side_of_a_conflict_that_holds_the_target() {
    let tmp = tempfile::tempdir().unwrap();
    // The second conflict's `theirs` stands in no definition of ours.
    let text =
        format!("{UNREAD_THEIRS_FIXTURE}<<<<<<< HEAD\n=======\nfn alone() {{}}\n>>>>>>> topic\n");
    let path = write_fixture(tmp.path(), "m.rs", &text);
    let note = |name, lines| {
        format!(
            "\n> 1 side of a merge conflict holds a definition of `{name}` \
             and was not read: m.rs:{lines}"
        )
    };
    let refusal = |target| grok_target(tmp.path(), target).unwrap_err().to_string();
    assert_eq!(
        refusal("theirs"),
        "not found in the files searched: theirs".to_owned() + &note("theirs", "7-8")
    );
    let path = shown::path(&path);
    assert_eq!(
        refusal("m.rs:13"),
        format!("no definition encloses line 13 of {path}") + &note("alone", "13")
    );
}

/// The target is found, and the side left out defines it too.
#[test]
fn grok_names_the_unread_side_that_defines_the_target_again() {
    let tmp = tempfile::tempdir().unwrap();
    let text = "<<<<<<< HEAD\nfn a(x: u8) {\n=======\nfn a(x: u16) {\n>>>>>>> topic\n    x;\n}\n\nfn b() {}\n";
    write_fixture(tmp.path(), "m.rs", text);
    let grok = |target: &str| {
        let request = Request {
            target: target.to_owned(),
            scope: Scope::Dir(tmp.path().to_path_buf()),
            ..fit::tests::request(1)
        };
        let config = Config::default();
        grok(&request, &BloomFilterCache::new(), config.walk, &config).unwrap()
    };
    let note = "\n> 1 side of a merge conflict holds a definition of `a` \
                and was not read: m.rs:4\n";
    for target in ["a", "m.rs:4", "m.rs:6"] {
        let out = grok(target);
        assert!(
            out.starts_with(&format!("# grok: a [m.rs:2]\n{note}")),
            "{out}"
        );
    }
    for target in ["b", "m.rs:2"] {
        let out = grok(target);
        assert!(!out.contains("conflict"), "{out}");
    }
}

/// A conflict in the file of a target it does not define adds nothing.
#[test]
fn grok_says_nothing_of_a_conflict_that_does_not_define_the_target() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture(tmp.path(), "m.rs", UNREAD_THEIRS_FIXTURE);
    for (target, line) in [("shared", 1), ("ours", 4), ("m.rs:1", 1), ("m.rs:5", 4)] {
        let found = grok_target(tmp.path(), target).unwrap();
        assert_eq!(found.lines.first(), line, "{target}");
        assert!(found.unread_sides.is_empty(), "{target}");
    }
    let error = grok_target(tmp.path(), "m.rs:2").unwrap_err();
    assert!(!error.to_string().contains("conflict"), "{error}");
}

/// `path:line` on a decorator or attribute line resolves to the
/// definition it decorates, not to the class or module around it.
#[test]
fn grok_path_line_on_a_decorator_resolves_to_the_decorated_definition() {
    let tmp = tempfile::tempdir().unwrap();
    let ts = write_fixture(
        tmp.path(),
        "service.ts",
        "@Injectable()\nclass Service {\n  @First()\n  @Second()\n  method() {\n    return 1;\n  }\n}\n",
    );
    let py = write_fixture(
        tmp.path(),
        "s.py",
        "class S:\n    @property\n    @other\n    def run(self):\n        return 1\n",
    );
    let rs = write_fixture(
        tmp.path(),
        "t.rs",
        "mod t {\n    #[test]\n    #[ignore]\n    fn case() {\n        go();\n    }\n}\n",
    );
    for (path, line, name) in [
        (&ts, 1, "Service"),
        (&ts, 3, "method"),
        (&ts, 4, "method"),
        (&py, 2, "run"),
        (&py, 3, "run"),
        (&rs, 2, "case"),
        (&rs, 3, "case"),
    ] {
        let Resolved { target, .. } =
            resolve_by_path_line(path, line, Config::default().full_size_cap).unwrap();
        assert_eq!(target.name, name, "{path:?}:{line}");
    }
}

#[test]
fn line_lookup_finds_top_level_entry() {
    let entries = vec![
        make_entry(OutlineKind::Function, "foo", 10, 20),
        make_entry(OutlineKind::Function, "bar", 30, 40),
    ];
    let hit = find_entry_at_line(&entries, 15).expect("expected entry at line 15");
    assert_eq!(hit.name, "foo");
}

#[test]
fn line_lookup_prefers_deepest_match() {
    let mut class = make_entry(OutlineKind::Class, "MyClass", 1, 50);
    class
        .children
        .push(make_entry(OutlineKind::Function, "method", 10, 25));
    let entries = vec![class];
    let hit = find_entry_at_line(&entries, 12).expect("expected method match");
    assert_eq!(hit.name, "method", "should pick child over parent");
}

#[test]
fn line_lookup_returns_parent_when_no_child_match() {
    let mut class = make_entry(OutlineKind::Class, "MyClass", 1, 50);
    class
        .children
        .push(make_entry(OutlineKind::Function, "method", 10, 25));
    let entries = vec![class];
    let hit = find_entry_at_line(&entries, 30).expect("expected class match");
    assert_eq!(hit.name, "MyClass");
}

#[test]
fn line_lookup_miss_returns_none() {
    let entries = vec![make_entry(OutlineKind::Function, "foo", 10, 20)];
    assert!(find_entry_at_line(&entries, 100).is_none());
}

#[test]
fn start_line_lookup_matches_exact_start() {
    let mut class = make_entry(OutlineKind::Class, "Outer", 1, 50);
    class
        .children
        .push(make_entry(OutlineKind::Function, "inner", 10, 25));
    let entries = vec![class];
    let hit = find_by_start_line(&entries, 10).expect("expected inner");
    assert_eq!(hit.name, "inner");
}

#[test]
fn start_line_lookup_no_match_returns_none() {
    let entries = vec![make_entry(OutlineKind::Function, "foo", 10, 20)];
    assert!(find_by_start_line(&entries, 11).is_none());
}

/// A Markdown heading that names the symbol counts as a definition in
/// search, but it is no rival for grok to pick: only code definitions
/// make the target ambiguous.
#[test]
fn doc_headings_do_not_make_a_target_ambiguous() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture(
        tmp.path(),
        "lib.rs",
        "pub fn render_page() -> u32 {\n    1\n}\n",
    );
    write_fixture(
        tmp.path(),
        "README.md",
        "# Docs\n\n## render_page\n\nText.\n",
    );
    write_fixture(
        tmp.path(),
        "GUIDE.md",
        "# More\n\n## render_page\n\nMore.\n",
    );
    let target = grok_target(tmp.path(), "render_page").unwrap();
    assert_eq!(target.other_def_count, 0);
    write_fixture(
        tmp.path(),
        "other.rs",
        "pub fn render_page() -> u32 {\n    2\n}\n",
    );
    let target = grok_target(tmp.path(), "render_page").unwrap();
    assert_eq!(target.other_def_count, 1);
}

#[test]
fn resolve_by_path_line_finds_enclosing_function() {
    let tmp = tempfile::tempdir().unwrap();
    let body = "fn alpha() {\n    let x = 1;\n}\n\nfn beta() {\n    let y = 2;\n}\n";
    let path = write_fixture(tmp.path(), "src/a.rs", body);

    let Resolved {
        target,
        content,
        parsed,
    } = resolve_by_path_line(&path, 2, Config::default().full_size_cap).unwrap();
    assert_eq!(target.name, "alpha");
    assert_eq!(target.lines.first(), 1);
    assert_eq!(target.other_def_count, 0);
    assert!(
        content.contains("fn alpha"),
        "content should be the file body"
    );
    let parsed = parsed.unwrap();
    assert_eq!(
        (parsed.text(), parsed.lang()),
        (content.as_str(), Lang::Rust)
    );
}

#[test]
fn resolve_by_path_line_returns_not_found_outside_any_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let body = "fn alpha() {}\n";
    let path = write_fixture(tmp.path(), "src/a.rs", body);
    let err = resolve_by_path_line(&path, 99, Config::default().full_size_cap).unwrap_err();
    assert!(matches!(err, Error::NoDefinitionAt { line: 99, .. }));
}

#[test]
fn resolve_by_path_line_rejects_non_code_file() {
    let tmp = tempfile::tempdir().unwrap();
    let path = write_fixture(tmp.path(), "notes.txt", "hello\n");
    let err = resolve_by_path_line(&path, 1, Config::default().full_size_cap).unwrap_err();
    assert!(matches!(err, Error::InvalidQuery { .. }));
}

#[test]
fn resolve_by_path_line_missing_file_is_not_found() {
    // Missing-file wins over every content judgement — including for
    // non-code extensions, where a typo'd path must not be reported as
    // "not a code file".
    let tmp = tempfile::tempdir().unwrap();
    for missing in ["nope.rs", "nope.md"] {
        let path = tmp.path().join(missing);
        let err = resolve_by_path_line(&path, 1, Config::default().full_size_cap).unwrap_err();
        assert!(
            matches!(err, Error::NotFound { .. }),
            "{missing}: expected NotFound, got {err}"
        );
    }
}

#[test]
fn resolve_by_path_line_refuses_binary_code_file_by_design() {
    // NUL bytes are valid UTF-8 — the old strict read grokked this file
    // happily, so this refusal is a deliberate change, not a bug fix.
    // Strict read_to_string doubled as an accidental DoS guard (garbage
    // is almost never valid UTF-8, so it errored instantly); decoding
    // lossily removes that guard (measured: 6.7s / 1.07GB peak RSS on a
    // 5MB garbage .rs). The binary probe and the size cap replace it
    // with explicit, recoverable refusals.
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("tainted.rs");
    fs::write(&path, b"fn alpha() {}\n\x00\x01\x02").unwrap();
    let err = resolve_by_path_line(&path, 1, Config::default().full_size_cap).unwrap_err();
    match err {
        Error::InvalidQuery { reason, .. } => {
            assert_eq!(
                reason.to_string(),
                "binary or non-text file (null bytes in first 512B) — grok needs source; \
                 use tilth_search \"<symbol>\" for matches in this file"
            );
        }
        other => panic!("expected InvalidQuery, got {other}"),
    }
}

#[test]
fn resolve_by_path_line_reads_non_utf8_code_file_lossily() {
    // Invalid UTF-8, no null byte — the read path shows this as text, so
    // grok must outline it lossily rather than error.
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("latin1.rs");
    fs::write(&path, b"fn alpha() {} // caf\xff\n").unwrap();
    let Resolved { target, parsed, .. } =
        resolve_by_path_line(&path, 1, Config::default().full_size_cap).unwrap();
    assert_eq!(target.name, "alpha");
    assert_eq!(parsed.unwrap().lang(), Lang::Rust);
}

#[test]
fn resolve_by_path_line_refuses_over_cap_code_file() {
    // The binary probe only inspects the first 512B, so a clean head
    // followed by megabytes of garbage slips past it into the lossy
    // decode and the outline parser. The size cap must refuse first.
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("cleanhead_garbage.rs");
    let mut body = Vec::with_capacity(3_000_512);
    body.extend_from_slice(b"fn cleanhead_alpha() { let x = 1; }\n");
    body.resize(512, b'a');
    let mut state: u32 = 0x9e37_79b9;
    body.extend((0..3_000_000).map(|_| {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 24) as u8
    }));
    fs::write(&path, &body).unwrap();
    let err = resolve_by_path_line(&path, 1, Config::default().full_size_cap).unwrap_err();
    match err {
        Error::InvalidQuery { reason, .. } => {
            let reason = reason.to_string();
            assert!(
                reason.contains("too large"),
                "expected size refusal: {reason}"
            );
            assert!(
                reason.contains("tilth_search"),
                "refusal must point at recovery: {reason}"
            );
        }
        other => panic!("expected InvalidQuery, got {other}"),
    }
}

#[test]
fn resolve_target_dispatches_path_line() {
    let tmp = tempfile::tempdir().unwrap();
    let body = "fn one() {}\n\nfn two() {\n    let x = 1;\n}\n";
    write_fixture(tmp.path(), "src/a.rs", body);

    // Relative path is joined with scope.
    let Resolved { target, .. } = resolve(
        "src/a.rs:3",
        Walk::new(tmp.path(), WalkConfig::default()),
        &Config::default(),
    )
    .unwrap();
    assert_eq!(target.name, "two");
}

#[test]
fn resolve_by_name_refusal_names_the_query_not_the_path() {
    // The refusal fires inside enrich_from_outline after the symbol search
    // already resolved a path; the error must still name what the user
    // asked for, not the file the search walked to. A doc heading is the
    // one definition here, and grok refuses a file that is not code.
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("notes.md");
    fs::write(&path, "# alpha\ntext\n").unwrap();
    let err = resolve_by_name(
        "alpha",
        Walk::new(tmp.path(), WalkConfig::default()),
        &Config::default(),
    )
    .unwrap_err();
    match err {
        Error::InvalidQuery { query, .. } => assert_eq!(query, "alpha"),
        other => panic!("expected InvalidQuery, got {other}"),
    }
}

/// When a C++ header holds a struct member prototype and a source file holds
/// its body, `grok` opens the body even if the header's filename matches the
/// symbol name (#757).
#[test]
fn grok_opens_cpp_body_over_header_prototype() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture(
        tmp.path(),
        "open_till.h",
        "struct Till {\n  int open_till(int x);\n};\n",
    );
    let mut impl_src = String::from("#include \"../open_till.h\"\n");
    for _ in 0..210 {
        impl_src.push_str("// filler\n");
    }
    impl_src.push_str("int Till::open_till(int x) { return x + 1; }\n");
    write_fixture(tmp.path(), "src/impl.cpp", &impl_src);

    let target = grok_target(tmp.path(), "open_till").unwrap();
    assert_eq!(target.path, tmp.path().join("src/impl.cpp"));
    assert_eq!(target.lines.first(), 212);
    assert_eq!(target.other_def_count, 1);
}

/// `grok` resolves a function defined inside a top-level JS IIFE wrapper (#757).
#[test]
fn grok_finds_function_in_js_wrapper() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture(
        tmp.path(),
        "a.js",
        "(function () {\n  function wireEvents() { return 1; }\n  wireEvents();\n})();\n",
    );
    let target = grok_target(tmp.path(), "wireEvents").unwrap();
    assert_eq!(target.path, tmp.path().join("a.js"));
    assert_eq!(target.lines.first(), 2);
}

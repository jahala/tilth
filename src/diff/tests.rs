//! The whole module, asked through [`diff`], and the repositories the tests
//! of its files share.

use super::*;
use crate::git::tests::{git, repo};
use std::fs;
use std::path::Path;
use std::time::SystemTime;

/// Create a test git repo with an initial commit containing a Rust file.
pub(super) fn setup_test_repo() -> tempfile::TempDir {
    let dir = repo();
    let p = dir.path();

    let src = p.join("src");
    fs::create_dir_all(&src).unwrap();

    let main_rs = src.join("main.rs");
    fs::write(
        &main_rs,
        "fn hello() {\n    println!(\"hello\");\n}\n\nfn goodbye() {\n    println!(\"bye\");\n}\n\nfn main() {\n    hello();\n    goodbye();\n}\n",
    )
    .unwrap();

    git(p, &["add", "-A"]);
    git(p, &["commit", "-m", "initial"]);

    dir
}

/// A repo whose first commit holds `files`. The repo has no other files.
pub(super) fn repo_with(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = repo();
    let p = dir.path();
    write_files(p, files);
    git(p, &["add", "-A"]);
    git(p, &["commit", "-q", "-m", "base"]);
    dir
}

pub(super) fn write_files(root: &Path, files: &[(&str, &str)]) {
    for (path, content) in files {
        let full = root.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, content).unwrap();
    }
}

pub(super) fn commit_all(root: &Path, message: &str) {
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", message]);
}

pub(super) const TWO_RUNS: &str = "class A {\n  run() {\n    const value = 1;\n    return value;\n  }\n}\n\nclass B {\n  run() {\n    const value = 1;\n    return value;\n  }\n}\n";

pub(super) fn repo_with_two_runs_changed() -> tempfile::TempDir {
    let dir = repo_with(&[("src/service.ts", TWO_RUNS)]);
    let changed =
        TWO_RUNS
            .replacen("value = 1", "value = 2", 1)
            .replacen("value = 1", "value = 3", 1);
    write_files(dir.path(), &[("src/service.ts", &changed)]);
    commit_all(dir.path(), "change both runs");
    dir
}

pub(super) const TOTAL: &str = "fn total(items: &[u32]) -> u32 {\n    let mut sum = 0;\n    for item in items {\n        sum += item;\n    }\n    sum\n}\n";

/// `diff` of the changes `from` names, asked from `base`.
pub(super) fn diff_from(
    from: Source,
    base: &Path,
    scope: Option<&str>,
    search: Option<&str>,
    blast: Option<WalkConfig>,
    expand: usize,
    budget: Option<u64>,
) -> Result<String, DiffError> {
    diff(&Request {
        base: base.to_path_buf(),
        budget,
        ask: Ask::Changes {
            from,
            scope: scope.map(str::to_owned),
            search: search.map(str::to_owned),
            blast,
            expand,
        },
    })
}

/// Run `diff()` for the checkout at `dir`.
pub(super) fn run_diff_in(
    dir: &Path,
    source: Source,
    scope: Option<&str>,
    search: Option<&str>,
    blast: bool,
    budget: Option<u64>,
) -> Result<String, DiffError> {
    let blast = blast.then_some(WalkConfig::default());
    diff_from(source, dir, scope, search, blast, 0, budget)
}

pub(super) fn diff_at(
    root: &Path,
    source: Source,
    scope: Option<&str>,
) -> Result<String, DiffError> {
    diff_from(source, root, scope, None, None, 0, None)
}

/// The log of `range` asked from `root`.
pub(super) fn log_at(root: &Path, range: &str, scope: Option<&str>) -> Result<String, DiffError> {
    diff(&Request {
        base: root.to_path_buf(),
        budget: None,
        ask: Ask::Log {
            range: range.to_owned(),
            scope: scope.map(str::to_owned),
            now: SystemTime::UNIX_EPOCH,
        },
    })
}

pub(super) fn last_commit() -> Source {
    Source::Rev("HEAD~1..HEAD".to_string())
}

pub(super) fn uncommitted(dir: &Path) -> Changes {
    changes(&Source::Uncommitted, dir, None).unwrap()
}

/// The rows of an overview of the uncommitted changes that turn `before`
/// into `after`, as `file: row`, runs of spaces as one.
pub(super) fn rows(before: &[(&str, &str)], after: &[(&str, &str)]) -> Vec<String> {
    let dir = repo_with(before);
    write_files(dir.path(), after);
    let out = diff_at(dir.path(), Source::Uncommitted, None).unwrap();
    rows_of(&out)
}

pub(super) fn rows_of(overview: &str) -> Vec<String> {
    let mut file = "";
    let mut rows = Vec::new();
    for line in overview.lines() {
        if let Some(heading) = line.strip_prefix("## ") {
            file = heading.split(' ').next().unwrap();
        } else if line.starts_with("  [") {
            let row: Vec<&str> = line.split_whitespace().collect();
            rows.push(format!("{file}: {}", row.join(" ")));
        }
    }
    rows
}

/// What `Ask::new` makes of a door's source arguments.
pub(super) fn ask(
    source: Option<&str>,
    a: Option<&str>,
    b: Option<&str>,
    patch: Option<&str>,
    log: Option<&str>,
) -> Result<Ask<'static>, DiffError> {
    Ask::new(
        source,
        a.map(Path::new),
        b.map(Path::new),
        patch.map(Path::new),
        log,
        None,
        Some("term"),
        Some(WalkConfig::default()),
        2,
        SystemTime::UNIX_EPOCH,
    )
}

/// Where the changes `ask` asks for come from.
pub(super) fn from_of(ask: Result<Ask<'_>, DiffError>) -> Source {
    match ask.unwrap() {
        Ask::Changes { from, .. } => from,
        log @ Ask::Log { .. } => panic!("expected changes, got {log:?}"),
    }
}

#[test]
fn test_empty_diff() {
    let dir = setup_test_repo();
    let result = run_diff_in(dir.path(), Source::Uncommitted, None, None, false, None).unwrap();
    assert_eq!(result, "No changes.");
}

#[test]
fn test_overview_modified() {
    let dir = setup_test_repo();
    let main_rs = dir.path().join("src/main.rs");
    let content = fs::read_to_string(&main_rs).unwrap();
    fs::write(
        &main_rs,
        content.replace("println!(\"hello\")", "println!(\"hi there\")"),
    )
    .unwrap();

    let result = run_diff_in(dir.path(), Source::Uncommitted, None, None, false, None).unwrap();
    assert!(result.contains("[~]"), "expected [~] marker in:\n{result}");
}

#[test]
fn test_overview_added() {
    let dir = setup_test_repo();
    let main_rs = dir.path().join("src/main.rs");
    let mut content = fs::read_to_string(&main_rs).unwrap();
    content.push_str("\nfn new_function() {\n    println!(\"new\");\n}\n");
    fs::write(&main_rs, content).unwrap();

    let result = run_diff_in(dir.path(), Source::Uncommitted, None, None, false, None).unwrap();
    assert!(result.contains("[+]"), "expected [+] marker in:\n{result}");
}

#[test]
fn test_overview_deleted() {
    let dir = setup_test_repo();
    let main_rs = dir.path().join("src/main.rs");
    // Remove the goodbye function entirely.
    fs::write(
        &main_rs,
        "fn hello() {\n    println!(\"hello\");\n}\n\nfn main() {\n    hello();\n}\n",
    )
    .unwrap();

    let result = run_diff_in(dir.path(), Source::Uncommitted, None, None, false, None).unwrap();
    assert!(result.contains("[-]"), "expected [-] marker in:\n{result}");
}

#[test]
fn test_overview_signature_changed() {
    let dir = setup_test_repo();
    let main_rs = dir.path().join("src/main.rs");
    let content = fs::read_to_string(&main_rs).unwrap();
    // Change hello() to hello(name: &str)
    let new_content = content
        .replace("fn hello() {", "fn hello(name: &str) {")
        .replace("println!(\"hello\")", "println!(\"hello {}\", name)")
        .replace("hello();", "hello(\"world\");");
    fs::write(&main_rs, new_content).unwrap();

    let result = run_diff_in(dir.path(), Source::Uncommitted, None, None, false, None).unwrap();
    assert!(
        result.contains("[~:sig]"),
        "expected [~:sig] marker in:\n{result}"
    );
}

#[test]
fn test_file_detail_scope() {
    let dir = setup_test_repo();
    let main_rs = dir.path().join("src/main.rs");
    let content = fs::read_to_string(&main_rs).unwrap();
    fs::write(
        &main_rs,
        content.replace("println!(\"hello\")", "println!(\"hi\")"),
    )
    .unwrap();

    let result = run_diff_in(
        dir.path(),
        Source::Uncommitted,
        Some("src/main.rs"),
        None,
        false,
        None,
    )
    .unwrap();
    assert!(
        result.starts_with("# Diff: src/main.rs (+1/\u{2212}1, 1 symbol)\n"),
        "{result}"
    );
}

#[test]
fn test_function_detail_scope() {
    let dir = setup_test_repo();
    let main_rs = dir.path().join("src/main.rs");
    let content = fs::read_to_string(&main_rs).unwrap();
    fs::write(
        &main_rs,
        content.replace("println!(\"hello\")", "println!(\"hi\")"),
    )
    .unwrap();

    let result = run_diff_in(
        dir.path(),
        Source::Uncommitted,
        Some("src/main.rs:hello"),
        None,
        false,
        None,
    )
    .unwrap();
    assert!(
        result.contains("hello"),
        "expected hello function in:\n{result}"
    );
}

#[test]
fn test_staged_diff() {
    let dir = setup_test_repo();
    let main_rs = dir.path().join("src/main.rs");
    let content = fs::read_to_string(&main_rs).unwrap();
    fs::write(
        &main_rs,
        content.replace("println!(\"hello\")", "println!(\"staged\")"),
    )
    .unwrap();
    git(dir.path(), &["add", "src/main.rs"]);

    let result = run_diff_in(dir.path(), Source::Staged, None, None, false, None).unwrap();
    assert!(
        result.contains("main.rs") || result.contains("[~]"),
        "expected staged changes in:\n{result}"
    );
}

#[test]
fn test_ref_diff() {
    let dir = setup_test_repo();
    let main_rs = dir.path().join("src/main.rs");
    let content = fs::read_to_string(&main_rs).unwrap();
    fs::write(
        &main_rs,
        content.replace("println!(\"hello\")", "println!(\"ref\")"),
    )
    .unwrap();
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "-m", "change hello"]);

    let result = run_diff_in(
        dir.path(),
        Source::Rev("HEAD~1..HEAD".to_string()),
        None,
        None,
        false,
        None,
    )
    .unwrap();
    assert!(
        result.contains("main.rs"),
        "expected main.rs in ref diff:\n{result}"
    );
}

#[test]
fn test_generated_file() {
    let dir = setup_test_repo();
    let lock = dir.path().join("package-lock.json");
    fs::write(&lock, "{}").unwrap();
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "-m", "add lock"]);

    fs::write(&lock, "{ \"version\": 2 }").unwrap();

    let result = run_diff_in(dir.path(), Source::Uncommitted, None, None, false, None).unwrap();
    assert!(
        result.contains("generated"),
        "expected 'generated' in:\n{result}"
    );
}

#[test]
fn test_multiple_files() {
    let dir = setup_test_repo();
    let main_rs = dir.path().join("src/main.rs");
    let content = fs::read_to_string(&main_rs).unwrap();
    fs::write(
        &main_rs,
        content.replace("println!(\"hello\")", "println!(\"hi\")"),
    )
    .unwrap();

    let lib_rs = dir.path().join("src/lib.rs");
    fs::write(&lib_rs, "pub fn lib_fn() {\n    42\n}\n").unwrap();
    git(dir.path(), &["add", "src/lib.rs"]);
    git(dir.path(), &["commit", "-m", "add lib"]);
    fs::write(&lib_rs, "pub fn lib_fn() {\n    99\n}\n").unwrap();

    let result = run_diff_in(dir.path(), Source::Uncommitted, None, None, false, None).unwrap();
    assert!(result.contains("main.rs"), "expected main.rs in:\n{result}");
    assert!(result.contains("lib.rs"), "expected lib.rs in:\n{result}");
    assert!(
        result.contains("2 files"),
        "expected '2 files' in:\n{result}"
    );
}

#[test]
fn test_search_filter() {
    let dir = setup_test_repo();
    let main_rs = dir.path().join("src/main.rs");
    let content = fs::read_to_string(&main_rs).unwrap();
    // Modify both functions.
    let new_content = content
        .replace("println!(\"hello\")", "println!(\"UNIQUE_MARKER\")")
        .replace("println!(\"bye\")", "println!(\"other change\")");
    fs::write(&main_rs, new_content).unwrap();

    let result = run_diff_in(
        dir.path(),
        Source::Uncommitted,
        None,
        Some("UNIQUE_MARKER"),
        false,
        None,
    )
    .unwrap();
    assert!(
        result.contains("hello"),
        "expected hello (matching) in:\n{result}"
    );
}

/// A file found by its path keeps every change in it.
#[test]
fn a_search_finds_a_file_by_its_path() {
    let till = format!("{TOTAL}fn shut() {{}}\n");
    let dir = repo_with(&[("src/till.rs", &till), ("src/shop.rs", "fn sell() {}\n")]);
    git(dir.path(), &["mv", "src/till.rs", "src/desk.rs"]);
    let desk = till.replace("sum = 0", "sum = 1").replace("{}", "{ 1 }");
    write_files(
        dir.path(),
        &[("src/desk.rs", &desk), ("src/shop.rs", "fn sell() { 1 }\n")],
    );
    git(dir.path(), &["add", "src/desk.rs", "src/shop.rs"]);
    git(dir.path(), &["commit", "-qm", "edit"]);
    for term in ["SRC/desk", "till.rs"] {
        let source = last_commit();
        let out = run_diff_in(dir.path(), source, None, Some(term), false, None).unwrap();
        assert!(out.contains("## src/desk.rs"), "{term}: {out}");
        assert!(!out.contains("shop.rs"), "{term}: {out}");
        for symbol in ["total", "shut"] {
            assert!(out.contains(symbol), "{term}: {out}");
        }
    }
}

#[test]
fn test_search_no_matches() {
    let dir = setup_test_repo();
    let main_rs = dir.path().join("src/main.rs");
    let content = fs::read_to_string(&main_rs).unwrap();
    fs::write(
        &main_rs,
        content.replace("println!(\"hello\")", "println!(\"hi\")"),
    )
    .unwrap();

    let result = run_diff_in(
        dir.path(),
        Source::Uncommitted,
        None,
        Some("NONEXISTENT_TERM_XYZ"),
        false,
        None,
    )
    .unwrap();
    assert!(
        result.contains("No changes matching"),
        "expected no-match message in:\n{result}"
    );
}

#[test]
fn test_patch_file() {
    let dir = setup_test_repo();
    let patch = dir.path().join("test.patch");
    let patch_content = "\
diff --git a/src/main.rs b/src/main.rs
--- a/src/main.rs
+++ b/src/main.rs
@@ -1,3 +1,3 @@
 fn hello() {
-    println!(\"hello\");
+    println!(\"patched\");
 }
";
    fs::write(&patch, patch_content).unwrap();

    let result = run_diff_in(dir.path(), Source::Patch(patch), None, None, false, None).unwrap();
    assert!(
        result.contains("main.rs"),
        "expected main.rs in patch result:\n{result}"
    );
}

#[test]
fn a_patch_without_git_headers_is_read() {
    // `diff -u o.rs n.rs` writes no `diff --git` line (#324).
    let dir = tempfile::tempdir().unwrap();
    let patch = dir.path().join("u.patch");
    let content = "\
--- o.rs\t2026-11-11 21:48:12
+++ n.rs\t2026-11-11 21:48:12
@@ -1,3 +1,3 @@
 fn a() {
-    1;
+    2;
 }
";
    fs::write(&patch, content).unwrap();
    let result = diff_from(Source::Patch(patch), dir.path(), None, None, None, 0, None).unwrap();
    assert!(
        result.contains("n.rs") && !result.contains("No changes"),
        "expected the change to n.rs:\n{result}"
    );
}

#[test]
fn a_patch_that_names_no_file_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let patch = dir.path().join("notes.txt");
    fs::write(&patch, "these are notes, not a patch\n").unwrap();
    let source = Source::Patch(patch.clone());
    let err = diff_from(source, dir.path(), None, None, None, 0, None).unwrap_err();
    assert!(
        matches!(&err, DiffError::NoFileInPatch { patch: named } if *named == patch),
        "{err}"
    );
}

#[test]
fn an_empty_patch_has_no_changes() {
    let dir = tempfile::tempdir().unwrap();
    let patch = dir.path().join("empty.patch");
    fs::write(&patch, "").unwrap();
    let result = diff_from(Source::Patch(patch), dir.path(), None, None, None, 0, None).unwrap();
    assert_eq!(result, "No changes.");
}

#[test]
fn test_file_to_file() {
    let dir = setup_test_repo();
    let file_a = dir.path().join("a.txt");
    let file_b = dir.path().join("b.txt");
    fs::write(&file_a, "line one\nline two\n").unwrap();
    fs::write(&file_b, "line one\nline three\n").unwrap();

    let result = run_diff_in(
        dir.path(),
        Source::Files(file_a, file_b),
        None,
        None,
        false,
        None,
    )
    .unwrap();
    // The diff should contain something — the files differ.
    assert!(
        !result.contains("No changes"),
        "expected changes between files:\n{result}"
    );
}

#[test]
fn invalid_utf8_in_a_comment_keeps_the_symbol_diff() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a.rs"), "fn a() {\n    1\n}\n").unwrap();
    fs::write(dir.path().join("b.rs"), b"fn a() {\n    2 // \xe9\n}\n").unwrap();
    let run = |scope| {
        let source = Source::Files(PathBuf::from("a.rs"), PathBuf::from("b.rs"));
        diff_from(source, dir.path(), scope, None, None, 0, None).unwrap()
    };
    let overview = run(None);
    assert!(
        overview.contains("## b.rs (+1/−1, 1 symbol)\n  [~]      a "),
        "{overview}"
    );
    let file = run(Some("b.rs"));
    assert!(file.starts_with("# Diff: b.rs (+1/−1, 1 symbol)"), "{file}");
    let function = run(Some("b.rs:a"));
    assert!(function.contains("2 // �"), "{function}");
}

/// A count of one takes the singular noun in the overview (#294).
#[test]
fn overview_counts_of_one_are_singular() {
    let dir = tempfile::tempdir().unwrap();
    let pair = |a: &str, b: &str| {
        let (file_a, file_b) = (dir.path().join("a.rs"), dir.path().join("b.rs"));
        fs::write(&file_a, a).unwrap();
        fs::write(&file_b, b).unwrap();
        let source = Source::Files(file_a, file_b);
        diff_from(source, dir.path(), None, None, None, 0, None).unwrap()
    };

    let added = pair("fn a() {}\n", "fn a() {}\nfn b() {}\n");
    assert!(added.contains("b.rs (+1/−0, 1 symbol)\n"), "{added}");
    assert!(added.contains("(new, 1 line)"), "{added}");

    let edited = pair("fn a() { 1 }\n", "fn a() { 2 }\n");
    assert!(edited.contains("(body, 1→1 line)"), "{edited}");

    let deleted = pair("fn a() {}\nfn b() {}\n", "fn a() {}\n");
    assert!(deleted.contains("(deleted, 1 line)"), "{deleted}");
}

#[test]
fn ask_reads_what_to_diff_from_the_one_argument_that_names_it() {
    let rev = |r: &str| Source::Rev(r.to_string());
    assert_eq!(
        from_of(ask(None, None, None, None, None)),
        Source::Uncommitted
    );
    assert_eq!(
        from_of(ask(Some("working"), None, None, None, None)),
        Source::Uncommitted
    );
    assert_eq!(
        from_of(ask(Some("staged"), None, None, None, None)),
        Source::Staged
    );
    assert_eq!(
        from_of(ask(Some("HEAD~3..HEAD"), None, None, None, None)),
        rev("HEAD~3..HEAD")
    );
    let pair = Source::Files(PathBuf::from("a.rs"), PathBuf::from("b.rs"));
    assert_eq!(
        from_of(ask(None, Some("a.rs"), Some("b.rs"), None, None)),
        pair
    );
    let half = ask(None, Some("a.rs"), None, None, None);
    assert!(matches!(half, Err(DiffError::HalfAPair)), "{half:?}");
    let patch = Source::Patch(PathBuf::from("x.patch"));
    assert_eq!(
        from_of(ask(Some("uncommitted"), None, None, Some("x.patch"), None)),
        patch
    );

    // A log keeps no `search`, `blast` or `expand` (#585).
    match ask(None, None, None, None, Some("HEAD~5..HEAD")).unwrap() {
        Ask::Log {
            range, scope: None, ..
        } => assert_eq!(range, "HEAD~5..HEAD"),
        other => panic!("expected a log, got {other:?}"),
    }
}

#[test]
fn ask_refuses_two_sources_and_names_both() {
    let (pair, patch, log) = (Some("a.rs"), Some("x.patch"), Some("HEAD"));
    for (asked, given) in [
        (ask(None, pair, pair, None, log), "log and the pair a and b"),
        (ask(None, None, pair, None, log), "log and the pair a and b"),
        (
            ask(None, pair, pair, patch, None),
            "patch and the pair a and b",
        ),
        (ask(None, None, None, patch, log), "patch and log"),
        (ask(Some("staged"), None, None, None, log), "source and log"),
        (
            ask(Some("HEAD"), pair, pair, None, None),
            "source and the pair a and b",
        ),
    ] {
        let words = format!("{given} cannot be combined: each names what to diff");
        assert_eq!(asked.unwrap_err().to_string(), words);
    }
}

#[test]
fn formatting_a_signature_is_not_a_signature_change() {
    let dir = repo_with(&[(
        "src/fmt.ts",
        "class Service {\n  run(value: string, count: number): string | number {\n    return value;\n  }\n}\n",
    )]);
    write_files(
        dir.path(),
        &[(
            "src/fmt.ts",
            "class Service {\n  run(\n    value: /* text */ string,\n    count: number,\n  ):\n    | string\n    | number {\n    return value;\n  }\n}\n",
        )],
    );
    let out = diff_at(dir.path(), Source::Uncommitted, None).unwrap();
    assert!(!out.contains("[~:sig]"), "{out}");
    assert!(!out.contains("signature changed"), "{out}");
    assert!(out.contains("Service::run"), "{out}");
}

#[test]
fn multiline_signature_change_is_a_signature_change() {
    let old = "class Service {\n  run(\n    value: string\n  ): { result: string } {\n    return { result: value };\n  }\n}\n";
    let dir = repo_with(&[("src/ml.ts", old)]);
    write_files(
        dir.path(),
        &[("src/ml.ts", &old.replace("value: string", "value: number"))],
    );
    let out = diff_at(dir.path(), Source::Uncommitted, Some("src/ml.ts")).unwrap();
    assert!(out.contains("[~:sig] Service::run"), "{out}");
    assert!(
        out.contains("BEFORE: run(value: string): { result: string }"),
        "{out}"
    );
    assert!(
        out.contains("AFTER:  run(value: number): { result: string }"),
        "{out}"
    );
}

#[test]
fn signature_change_names_the_symbol_once() {
    let dir = repo_with(&[(
        "src/sub.cpp",
        "int sub(int a, int b) {\n    return a - b;\n}\n",
    )]);
    write_files(
        dir.path(),
        &[(
            "src/sub.cpp",
            "int sub(int a, int b, int c) {\n    return a - b - c;\n}\n",
        )],
    );
    let out = diff_at(dir.path(), Source::Uncommitted, None).unwrap();
    let line = out
        .lines()
        .find(|l| l.contains("[~:sig]"))
        .unwrap_or_else(|| panic!("no signature line:\n{out}"));
    assert_eq!(line.matches("sub(").count(), 2, "{line}");
    assert!(
        line.contains("int sub(int a, int b) → int sub(int a, int b, int c)"),
        "{line}"
    );
}

/// The search filter drops files; each kept file keeps its own
/// generated/binary label, not the label of a dropped neighbour.
#[test]
fn search_keeps_each_file_with_its_own_label() {
    let dir = repo_with(&[
        ("package-lock.json", "{\n  \"a\": 1\n}\n"),
        ("src/lib.rs", "fn lib_fn() {\n    1\n}\n"),
    ]);
    write_files(
        dir.path(),
        &[
            ("package-lock.json", "{\n  \"a\": 2\n}\n"),
            ("src/lib.rs", "fn lib_fn() {\n    UNIQUE_MARKER\n}\n"),
        ],
    );
    let out = diff_from(
        Source::Uncommitted,
        dir.path(),
        None,
        Some("UNIQUE_MARKER"),
        None,
        0,
        None,
    )
    .unwrap();
    assert!(out.contains("## src/lib.rs (+1/−1, 1 symbol)"), "{out}");
    assert!(!out.contains("generated"), "{out}");
}

/// A rename says what the symbol was called, with its type where that is
/// what changed, and what else changed in it. An import is called by its text,
/// so nothing else of it can change.
#[test]
fn a_renamed_symbol_names_what_it_was() {
    let renamed = TOTAL.replace("total", "sum_of");
    let longer = renamed.replace("    sum\n", "    sum += 1;\n    sum\n");
    let of = |ty: &str| format!("struct A;\nstruct B;\nimpl {ty} {{\n{TOTAL}}}\n");
    for (before, after, row) in [
        (TOTAL, &renamed, "a.rs: [→] sum_of L1 (from total)"),
        (
            TOTAL,
            &longer,
            "a.rs: [→] sum_of L1 (from total; body, 7→8 lines)",
        ),
        (&of("A"), &of("B"), "a.rs: [→] B::total L4 (from A::total)"),
        (
            &of("A"),
            &of("B").replace("-> u32", "-> u64"),
            "a.rs: [→] B::total — fn total(items: &[u32]) -> u32 → \
             fn total(items: &[u32]) -> u64 L4 (from A::total)",
        ),
        (
            "use std::path::{Component, Path, PathBuf};\n",
            &"use std::path::{Component, PathBuf};\n".to_owned(),
            "a.rs: [→] use std::path::{Component, PathBuf}; L1 \
             (from use std::path::{Component, Path, PathBuf};)",
        ),
    ] {
        let rows = rows(&[("a.rs", before)], &[("a.rs", after)]);
        assert!(rows.iter().any(|r| r == row), "no {row:?} in {rows:#?}");
    }
}

/// The views of a move and a rename name the other end as their rows do.
#[test]
fn a_view_of_a_move_or_a_rename_names_its_other_end() {
    let dir = repo_with(&[("a.rs", TOTAL), ("b.rs", ""), ("c.rs", "fn old() {}\n")]);
    let wider = TOTAL.replace("u32", "u64");
    write_files(
        dir.path(),
        &[("a.rs", ""), ("b.rs", &wider), ("c.rs", "fn new() {}\n")],
    );
    let view = |scope| diff_at(dir.path(), Source::Uncommitted, Some(scope)).unwrap();
    for (scope, label) in [
        (
            "a.rs:total",
            "\n  total (moved to b.rs, signature changed)\n  BEFORE: ",
        ),
        (
            "b.rs:total",
            "\n  total (moved from a.rs, signature changed)\n  BEFORE: ",
        ),
        (
            "b.rs",
            "\n## [↦] total — moved from a.rs, signature changed (L1-7)\n",
        ),
        ("c.rs:new", "\n  new (renamed from old)\n"),
    ] {
        let out = view(scope);
        assert!(out.contains(label), "no {label:?}:\n{out}");
    }
}

/// A log line has room for a name and its other end, not for lengths.
#[test]
fn a_log_names_the_other_end_of_a_move_and_a_rename() {
    let dir = repo_with(&[("a.rs", TOTAL), ("b.rs", ""), ("c.rs", "fn old() {}\n")]);
    write_files(
        dir.path(),
        &[("a.rs", ""), ("b.rs", TOTAL), ("c.rs", "fn new() {}\n")],
    );
    commit_all(dir.path(), "move one, rename one");
    let log = log_at(dir.path(), "HEAD~1..HEAD", None).unwrap();
    for file in [
        "a.rs (+0/\u{2212}7):  [↦] total (to b.rs)\n",
        "b.rs (+7/\u{2212}0):  [↦] total (from a.rs)\n",
        "c.rs (+1/\u{2212}1):  [→] new (from old)\n",
    ] {
        assert!(log.contains(file), "no {file:?}:\n{log}");
    }
}

/// A move is one change, though both its files show it, and it counts
/// when only one of them is in the answer.
#[test]
fn the_header_counts_a_move_once() {
    let dir = repo_with(&[("one/a.rs", TOTAL), ("two/b.rs", "")]);
    write_files(dir.path(), &[("one/a.rs", ""), ("two/b.rs", TOTAL)]);
    commit_all(dir.path(), "move");
    for (scope, files) in [
        (None, "2 files"),
        (Some("one"), "1 file"),
        (Some("two"), "1 file"),
    ] {
        let out = diff_at(dir.path(), last_commit(), scope).unwrap();
        let head = format!("— {files}; symbols: 1 moved (~");
        assert!(out.contains(&head), "{scope:?}: {out}");
    }
    // Back again: two moves, one in each commit.
    write_files(dir.path(), &[("one/a.rs", TOTAL), ("two/b.rs", "")]);
    commit_all(dir.path(), "move back");
    write_files(dir.path(), &[("one/a.rs", ""), ("two/b.rs", TOTAL)]);
    commit_all(dir.path(), "and again");
    let log = log_at(dir.path(), "HEAD~3..HEAD", None).unwrap();
    assert!(log.contains("symbols: 3 moved\n"), "{log}");
}

/// The overview's lines after its `# Diff:` header, whose token count
/// grows with the output.
fn after_header(out: &str) -> &str {
    out.split_once('\n').map_or("", |(_, rest)| rest)
}

/// `expand: N` keeps the overview as it is and adds, below it, the
/// sections of the first N changed symbols, as a file scope prints them.
#[test]
fn expand_adds_the_first_changed_symbols_below_the_overview() {
    let three = |n: u8| {
        format!(
            "fn alpha() {{\n    {n}\n}}\n\nfn beta() {{\n    {n}\n}}\n\nfn gamma() {{\n    {n}\n}}\n"
        )
    };
    let dir = repo_with(&[("src/lib.rs", &three(1))]);
    write_files(dir.path(), &[("src/lib.rs", &three(2))]);
    let run = |expand| {
        diff_from(
            Source::Uncommitted,
            dir.path(),
            None,
            None,
            None,
            expand,
            None,
        )
        .unwrap()
    };
    let (plain, expanded) = (run(0), run(2));
    let sections = "
## [~] src/lib.rs:alpha — body changed (L1-3)
      1| fn alpha() {
  -   2|     1
  +   2|     2
      3| }

## [~] src/lib.rs:beta — body changed (L5-7)
      5| fn beta() {
  -   6|     1
  +   6|     2
      7| }
";
    assert_eq!(
        after_header(&expanded),
        format!("{}{sections}", after_header(&plain)),
        "{expanded}"
    );
}

/// A changed type whose every changed line sits in a changed member has
/// no lines of its own to show, so it takes no place in the count.
#[test]
fn expand_skips_a_changed_symbol_with_no_lines_of_its_own() {
    let two = |n: u8| {
        format!(
            "struct S;\n\nimpl S {{\n    fn a() {{\n        {n}\n    }}\n\n    fn b() {{\n        {n}\n    }}\n}}\n"
        )
    };
    let dir = repo_with(&[("src/lib.rs", &two(1))]);
    write_files(dir.path(), &[("src/lib.rs", &two(2))]);
    let out = diff_from(Source::Uncommitted, dir.path(), None, None, None, 2, None).unwrap();
    assert!(
        out.contains("[~]      impl S"),
        "the impl must be a change: {out}"
    );
    assert!(
        out.contains("## [~] src/lib.rs:S::a — body changed"),
        "{out}"
    );
    assert!(
        out.contains("## [~] src/lib.rs:S::b — body changed"),
        "{out}"
    );
    assert!(!out.contains("src/lib.rs:impl S"), "{out}");
}

/// A commit that changes one file of each kind, and a working tree with
/// two untracked files and one no side of which is UTF-8.
fn repo_with_each_kind_of_change() -> tempfile::TempDir {
    let dir = repo_with(&[
        ("code.rs", "fn f() {\n    1\n}\n"),
        ("comment.rs", "// one\nfn f() {}\n"),
        ("notes.md", "# Notes\n\none\n"),
        ("data.toml", "a = 1\n"),
        ("package-lock.json", "{\n  \"a\": 1\n}\n"),
        ("logo.png", "PNG\0one"),
        ("gone.png", "PNG\0gone"),
        ("before.rs", "fn renamed() {}\n"),
        ("before.md", "one\ntwo\nthree\nfour\nfive\n"),
        ("run.sh", "echo run\n"),
        ("gone.rs", "fn gone() {}\n"),
        ("latin1.rs", "fn f() {}\n"),
    ]);
    let p = dir.path();
    // A submodule: git diffs the commit it names and holds no text of it.
    let submodule = |commit: &str| {
        let info = format!("160000,{},sub", commit.repeat(40));
        git(p, &["update-index", "--add", "--cacheinfo", &info]);
        fs::create_dir_all(p.join("sub")).unwrap();
    };
    submodule("1");
    git(p, &["commit", "-q", "-m", "a submodule"]);
    write_files(
        p,
        &[
            ("code.rs", "fn f() {\n    2\n}\n"),
            ("comment.rs", "// two\n// lines\nfn f() {}\n"),
            ("notes.md", "# Notes\n\ntwo\nthree\n"),
            ("data.toml", "a = 2\n"),
            ("package-lock.json", "{\n  \"a\": 2\n}\n"),
            ("logo.png", "PNG\0two"),
            ("new.png", "PNG\0new"),
            ("after.rs", "fn renamed() {}\n"),
            ("after.md", "one\ntwo\nthree\nfour\nsix\n"),
            ("fresh.rs", "fn fresh() {}\n"),
            ("empty.txt", ""),
        ],
    );
    for gone in ["gone.png", "gone.rs", "before.rs", "before.md"] {
        fs::remove_file(p.join(gone)).unwrap();
    }
    git(p, &["add", "-A"]);
    git(p, &["update-index", "--chmod=+x", "run.sh"]);
    submodule("2");
    git(p, &["commit", "-q", "-m", "change each kind"]);
    write_files(
        p,
        &[
            ("untracked.rs", "fn new() {}\n"),
            ("untracked.png", "PNG\0"),
        ],
    );
    fs::write(p.join("latin1.rs"), b"fn f() {} // \xe9\n").unwrap();
    dir
}

/// Every kind of changed file says that it changed and how, in the
/// overview, in its own diff and in a log. A row is the file's path and
/// what stands after it; the symbols follow where some changed.
#[test]
fn each_kind_of_changed_file_says_how_it_changed() {
    const COMMITTED: [(&str, &str, &str); 15] = [
        ("code.rs (+1/−1", ", 1 symbol)", "):  [~] f"),
        ("comment.rs (+2/−1", ")", ")"),
        ("notes.md (+2/−1", ")", ")"),
        ("data.toml (+1/−1", ")", ")"),
        ("package-lock.json (+1/−1, generated", ")", ")"),
        ("logo.png (binary, changed", ")", ")"),
        ("new.png (binary, new", ")", ")"),
        ("gone.png (binary, deleted", ")", ")"),
        ("after.rs (+0/−0, renamed from before.rs", ")", ")"),
        ("after.md (+1/−1, renamed from before.md", ")", ")"),
        ("run.sh (+0/−0, mode 100644→100755", ")", ")"),
        ("fresh.rs (+1/−0, new", ", 1 symbol)", "):  [+] fresh"),
        ("empty.txt (+0/−0, new", ")", ")"),
        ("gone.rs (+0/−1, deleted", ", 1 symbol)", "):  [-] gone"),
        // The reason that follows is git's own words.
        ("sub (+1/−1, symbols unavailable: ", "", ""),
    ];
    const IN_THE_WORKING_TREE: [(&str, &str); 3] = [
        ("untracked.rs (+1/−0, untracked", ", 1 symbol)"),
        ("untracked.png (binary, untracked", ")"),
        ("latin1.rs (+1/−1", ", 1 symbol)"),
    ];
    let dir = repo_with_each_kind_of_change();
    let p = dir.path();
    let overview_and_detail = |source: fn() -> Source, what: &str, symbols: &str| {
        let overview = diff_at(p, source(), None).unwrap();
        let line = format!("\n## {what}{symbols}");
        assert!(overview.contains(&line), "{line:?} in:\n{overview}");
        let (path, _) = what.split_once(' ').unwrap();
        let detail = diff_at(p, source(), Some(path)).unwrap();
        let head = format!("# Diff: {what}{symbols}");
        assert!(detail.starts_with(&head), "{head:?} in:\n{detail}");
    };

    let log = log_at(p, "HEAD~1..HEAD", None).unwrap();
    for (what, symbols, named) in COMMITTED {
        overview_and_detail(last_commit, what, symbols);
        let line = format!("\n  {what}{named}");
        assert!(log.contains(&line), "{line:?} in:\n{log}");
    }
    for (what, symbols) in IN_THE_WORKING_TREE {
        overview_and_detail(|| Source::Uncommitted, what, symbols);
        overview_and_detail(|| Source::Rev("HEAD".to_string()), what, symbols);
    }
}

/// A file of a pair and of a patch says the same as one of a commit.
#[test]
fn a_pair_and_a_patch_show_a_text_file_s_line_counts() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    let patch = "--- a/y.toml\n+++ b/y.toml\n@@ -1 +1,2 @@\n-a = 1\n+a = 2\n+b = 3\n";
    write_files(
        p,
        &[
            ("x.toml", "a = 1\n"),
            ("y.toml", "a = 2\nb = 3\n"),
            ("change.patch", patch),
        ],
    );
    for source in [
        Source::Files(PathBuf::from("x.toml"), PathBuf::from("y.toml")),
        Source::Patch(p.join("change.patch")),
    ] {
        let out = diff_at(p, source, None).unwrap();
        assert!(out.contains("\n## y.toml (+2/−1)\n"), "{out}");
    }
}

/// Only the file whose symbols are missing says so.
#[test]
fn a_code_file_in_a_patch_says_why_it_lists_no_symbols() {
    let dir = tempfile::tempdir().unwrap();
    let in_patch = |name: &str| format!("--- a/{name}\n+++ b/{name}\n@@ -1 +1 @@\n-a\n+b\n");
    let patch = ["a.rs", "notes.md", "Dockerfile"].map(in_patch).concat();
    write_files(dir.path(), &[("change.patch", &patch)]);
    let source = || Source::Patch(PathBuf::from("change.patch"));
    let why = "symbols unavailable: a patch does not hold the whole file";
    let overview = diff_at(dir.path(), source(), None).unwrap();
    let files = overview.lines().filter(|line| line.starts_with("## "));
    assert_eq!(
        files.collect::<Vec<_>>(),
        [
            format!("## a.rs (+1/\u{2212}1, {why})"),
            "## notes.md (+1/\u{2212}1)".to_owned(),
            "## Dockerfile (+1/\u{2212}1)".to_owned(),
        ]
    );
    let function = diff_at(dir.path(), source(), Some("a.rs:f")).unwrap();
    assert!(function.contains(why), "{function}");
}

/// `HEAD` compares with the working tree too, where the conflict is.
#[test]
fn a_diff_from_a_revision_shows_the_conflicts_it_ends_in() {
    let dir = repo_with(&[("a.rs", "fn a() {\n    1\n}\n")]);
    let conflicted = "fn a() {\n<<<<<<< ours\n    2\n=======\n    3\n>>>>>>> theirs\n}\n";
    write_files(dir.path(), &[("a.rs", conflicted)]);
    let head = Source::Rev("HEAD".to_owned());
    for (source, has_conflict) in [
        (Source::Uncommitted, true),
        (head, true),
        (Source::Staged, false),
    ] {
        git(dir.path(), &["add", "a.rs"]);
        let out = diff_at(dir.path(), source, None).unwrap();
        let shown = out.contains("# Conflicts: 1 in a.rs");
        assert_eq!(shown, has_conflict, "{out}");
    }
}

/// The header counts files as files and symbols as symbols, each kind of
/// change by its own word, so its numbers add up from the lines below.
#[test]
fn the_header_counts_files_and_each_kind_of_symbol_change() {
    let before = [
        (
            "a.rs",
            "fn edited() {\n    1\n}\n\nfn gone() {\n    let x = 5;\n    x * x\n}\n\nfn moves() {}\n",
        ),
        ("b.rs", "fn stays() {}\n"),
        ("notes.md", "one\n"),
    ];
    let after = [
        ("a.rs", "fn edited() {\n    2\n}\n"),
        ("b.rs", "fn stays() {}\n\nfn moves() {}\n\nstruct Fresh;\n"),
        ("notes.md", "two\n"),
    ];
    let dir = repo_with(&before);
    write_files(dir.path(), &after);
    commit_all(dir.path(), "each kind");

    let overview = diff_at(dir.path(), last_commit(), None).unwrap();
    let counts = "3 files; symbols: 1 changed, 1 new, 1 deleted and 1 moved";
    let head = format!("# Diff: HEAD~1..HEAD — {counts} (~");
    assert!(overview.starts_with(&head), "{overview}");
    for (marker, n) in [("[~]", 1), ("[+]", 1), ("[-]", 1), ("[↦]", 2)] {
        assert_eq!(overview.matches(marker).count(), n, "{marker}: {overview}");
    }
    let log = log_at(dir.path(), "HEAD~1..HEAD", None).unwrap();
    let head = format!("# Log: HEAD~1..HEAD — 1 commit, {counts}\n");
    assert!(log.starts_with(&head), "{log}");

    let notes = diff_from(last_commit(), dir.path(), None, Some("two"), None, 0, None).unwrap();
    assert!(notes.contains(" — 1 file (~"), "{notes}");
}

/// One file's diff names the symbols that changed and no other.
#[test]
fn a_file_s_diff_leaves_out_its_unchanged_symbols() {
    let source =
        |n: u8| format!("use std::io;\n\nconst KEPT: u8 = 1;\n\nfn edited() {{\n    {n}\n}}\n");
    let dir = repo_with(&[("src/a.rs", &source(1))]);
    write_files(dir.path(), &[("src/a.rs", &source(2))]);
    let out = diff_at(dir.path(), Source::Uncommitted, Some("src/a.rs")).unwrap();
    let headings: Vec<&str> = out.lines().filter(|l| l.starts_with("## ")).collect();
    assert_eq!(headings, ["## [~] edited — body changed (L5-7)"], "{out}");
    assert!(!out.contains("unchanged"), "{out}");
}

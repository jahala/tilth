//! The CLI's stdout contract, checked on the built binary.
//!
//! A reader that goes away early (`tilth big.rs --full | head -1`) must end
//! the run quietly: exit 0 and nothing on stderr, as Unix tools do. Each test
//! hands the child a pipe whose read end is already closed, so its first
//! write fails with a broken pipe no matter how small the output is or how
//! fast the child runs.

#![expect(
    clippy::disallowed_methods,
    reason = "by design: a test starts the binary, names paths to it and reads what it prints"
)]

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use tilth_core::canonical;

#[expect(
    clippy::expect_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn run_into_closed_pipe(args: &[&str], cwd: &Path) -> Output {
    let (reader, writer) = std::io::pipe().expect("create pipe");
    drop(reader);
    Command::new(env!("CARGO_BIN_EXE_tilth"))
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::piped())
        .output()
        .expect("run tilth")
}

fn assert_quiet_exit(out: &Output, what: &str) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{what}: a closed stdout must exit 0, got {:?}; stderr: {stderr}",
        out.status
    );
    assert!(
        stderr.is_empty(),
        "{what}: a closed stdout must print nothing, got: {stderr}"
    );
}

/// A small project: a manifest for the overview, a few source files to
/// search, read and map, and a patch for the diff.
#[expect(
    clippy::unwrap_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    let body = (0..400).fold(String::new(), |mut body, i| {
        let _ = writeln!(
            body,
            "pub fn handler_{i}() -> usize {{ shared_helper() + {i} }}"
        );
        body
    });
    std::fs::write(
        root.join("src/lib.rs"),
        format!("pub fn shared_helper() -> usize {{ 1 }}\n{body}"),
    )
    .unwrap();
    std::fs::write(
        root.join("src/main.rs"),
        "fn main() { demo::shared_helper(); }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("change.patch"),
        "diff --git a/src/main.rs b/src/main.rs\n--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1 +1 @@\n-fn main() { demo::shared_helper(); }\n+fn main() { let _ = demo::shared_helper(); }\n",
    )
    .unwrap();
    dir
}

#[test]
fn read_into_a_closed_pipe_exits_quietly() {
    let dir = project();
    let out = run_into_closed_pipe(&["src/lib.rs", "--full"], dir.path());
    assert_quiet_exit(&out, "read");
}

#[test]
fn search_into_a_closed_pipe_exits_quietly() {
    let dir = project();
    let out = run_into_closed_pipe(&["shared_helper"], dir.path());
    assert_quiet_exit(&out, "search");
}

#[test]
fn json_search_into_a_closed_pipe_exits_quietly() {
    let dir = project();
    let out = run_into_closed_pipe(&["shared_helper", "--json"], dir.path());
    assert_quiet_exit(&out, "json search");
}

/// The overview gives itself a time limit and names on stderr the parts it
/// cut short at it. Whether it cuts any depends on the machine's speed, not
/// on the pipe, so that line is set aside; anything else on stderr still
/// fails the test (#430).
#[test]
fn overview_into_a_closed_pipe_exits_quietly() {
    let dir = project();
    let mut out = run_into_closed_pipe(&["overview"], dir.path());
    out.stderr = String::from_utf8_lossy(&out.stderr)
        .split_inclusive('\n')
        .filter(|line| !line.starts_with(tilth::overview::DEADLINE_NOTE))
        .collect::<String>()
        .into_bytes();
    assert_quiet_exit(&out, "overview");
}

#[test]
fn map_into_a_closed_pipe_exits_quietly() {
    let dir = project();
    let out = run_into_closed_pipe(&["--map"], dir.path());
    assert_quiet_exit(&out, "map");
}

#[test]
fn diff_into_a_closed_pipe_exits_quietly() {
    let dir = project();
    let out = run_into_closed_pipe(&["diff", "--patch", "change.patch"], dir.path());
    assert_quiet_exit(&out, "diff");
}

#[test]
fn completions_into_a_closed_pipe_exits_quietly() {
    let dir = project();
    let out = run_into_closed_pipe(&["--completions", "bash"], dir.path());
    assert_quiet_exit(&out, "completions");
}

/// A mistyped `--scope` is refused on every CLI path, with the close
/// directory named, instead of answering "0 matches" with exit 0. The MCP
/// server's launch `--scope` used to be ignored the same way: the server
/// started and served whatever directory it was launched in.
#[test]
fn a_missing_scope_is_refused_on_every_path() {
    let dir = project();
    for args in [
        &["shared_helper", "--scope", "scr"][..],
        &["shared_helper", "--callers", "--scope", "scr"],
        &["src/lib.rs", "--deps", "--scope", "scr"],
        &["--map", "--scope", "scr"],
        &["grok", "shared_helper", "--scope", "scr"],
        &["--mcp", "--scope", "scr"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_tilth"))
            .args(args)
            .current_dir(dir.path())
            .stdin(Stdio::null())
            .output()
            .expect("run tilth");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(3), "{args:?}: {stderr}");
        assert!(
            stderr.contains("scope \"scr\" is not a valid directory. Did you mean \"src\"?"),
            "{args:?}: {stderr}"
        );
        assert!(out.stdout.is_empty(), "{args:?} printed a result");
    }
}

/// Run the binary in `cwd` and return its exit code, stdout and stderr.
#[expect(
    clippy::expect_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn run<S: AsRef<OsStr>>(args: &[S], cwd: &Path) -> (Option<i32>, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_tilth"))
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
        .expect("run tilth");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// #515: `--scope <file>` searches that file on every search path, and the
/// header names it. `src/lib.rs` defines and calls `shared_helper` too, so
/// a search that widened past the file would show it.
#[test]
fn a_file_scope_searches_that_file_on_every_search_path() {
    let dir = project();
    let file = canonical::path(dir.path()).unwrap().join("src/main.rs");
    // A printed path uses `/` on every platform.
    let in_file = format!(" in {} — ", file.to_str().unwrap().replace('\\', "/"));
    for args in [
        &["shared_helper", "--scope", "src/main.rs"][..],
        &["shared_helper", "--callers", "--scope", "src/main.rs"],
        &["/shared_hel+per/", "--scope", "src/main.rs"],
        &["demo::shared_helper()", "--scope", "src/main.rs"],
        &["*.rs", "--scope", "src/main.rs"],
    ] {
        let (code, stdout, stderr) = run(args, dir.path());
        assert_eq!(code, Some(0), "{args:?}: {stderr}");
        let header = stdout.lines().next().unwrap_or_default();
        assert!(header.contains(&in_file), "{args:?}: {stdout}");
        assert!(stdout.contains("main.rs"), "{args:?}: {stdout}");
        assert!(
            !stdout.contains("lib.rs"),
            "{args:?} searched a sibling: {stdout}"
        );
    }
    let (code, stdout, stderr) = run(&["grok", "main", "--scope", "src/main.rs"], dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.starts_with("# grok: main [main.rs:1]"), "{stdout}");
}

/// An option or a query before a command did nothing, and nothing said so:
/// `tilth --scope src grok main` looked in the whole project.
#[test]
fn an_argument_before_a_command_is_refused_unless_it_applies() {
    let dir = project();
    for (args, named) in [
        (
            &["--budget", "100", "grok", "shared_helper"][..],
            "--budget",
        ),
        (&["--scope", "src", "grok", "shared_helper"], "--scope"),
        (&["--full", "diff"], "--full"),
        (&["shared_helper", "overview"], "[QUERY]"),
    ] {
        let (code, stdout, stderr) = run(args, dir.path());
        assert_eq!((code, stdout.as_str()), (Some(2), ""), "{args:?}: {stderr}");
        assert!(stderr.contains(named), "{args:?}: {stderr}");
    }
    let (code, stdout, stderr) = run(&["--respect-gitignore", "overview"], dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert_ne!(stdout, "");
}

/// `tilth grok` fits its answer to 24,000 tokens, as `tilth_grok` does, and
/// to `--budget` when given.
#[test]
fn a_grok_is_fitted_to_its_budget() {
    let dir = tempfile::tempdir().unwrap();
    let mut huge = String::from("function huge() {\n");
    for i in 0..200 {
        writeln!(huge, "  const v{i} = \"{}\";", "\u{1d11e}".repeat(300)).unwrap();
    }
    std::fs::write(dir.path().join("huge.js"), huge + "}\n").unwrap();
    for (args, budget) in [
        (&["grok", "huge", "--full"][..], 24_000),
        (&["grok", "huge", "--full", "--budget", "2000"], 2_000),
    ] {
        let (code, stdout, stderr) = run(args, dir.path());
        assert_eq!(code, Some(0), "{args:?}: {stderr}");
        let last = stdout.lines().last().unwrap_or_default();
        let says = format!(" left out (budget: {budget}). ");
        assert!(last.contains(&says), "{args:?}: {last}");
        assert!(stdout.len() <= 4 * budget, "{args:?}: {}", stdout.len());
    }
}

/// The paths that take only a directory refuse a file scope with exit 3,
/// saying what the directory is for, and so does `--glob` with a file:
/// a glob filters the files under a directory.
#[test]
fn a_file_scope_is_refused_where_only_a_directory_makes_sense() {
    let dir = project();
    for (args, says) in [
        (
            &["src/lib.rs", "--deps", "--scope", "src/main.rs"][..],
            "dependents in",
        ),
        (
            &["--map", "--scope", "src/main.rs"],
            "--map draws a directory's tree",
        ),
        (
            &["--mcp", "--scope", "src/main.rs"],
            "the server serves a project directory",
        ),
        (
            &["shared_helper", "--glob", "*.rs", "--scope", "src/main.rs"],
            "drop glob",
        ),
    ] {
        let (code, stdout, stderr) = run(args, dir.path());
        assert_eq!(code, Some(3), "{args:?}: {stderr}");
        assert!(stderr.contains(says), "{args:?}: {stderr}");
        assert!(stdout.is_empty(), "{args:?} printed a result");
    }
}

/// A file named on the command line by bytes that are not UTF-8 is diffed
/// under its own name. Only Linux is tested: macOS refuses such a name.
#[cfg(target_os = "linux")]
#[test]
fn diff_reads_a_file_whose_name_is_not_utf8() {
    use std::os::unix::ffi::OsStrExt as _;
    let dir = tempfile::tempdir().expect("create tempdir");
    let old = OsStr::from_bytes(b"old\xff.rs");
    std::fs::write(dir.path().join(old), "fn a() {}\n").expect("write file");
    std::fs::write(dir.path().join("new.rs"), "fn b() {}\n").expect("write file");
    let args = [
        OsStr::new("diff"),
        OsStr::new("--a"),
        old,
        OsStr::new("--b"),
        OsStr::new("new.rs"),
    ];
    let (code, _, stderr) = run(&args, dir.path());
    assert_eq!(code, Some(0), "{stderr}");
}

/// `tilth diff` with no `--budget` prints what it prints at 24,000 tokens,
/// the default over MCP too, and `--budget 0` cuts nothing.
#[test]
fn diff_has_the_default_budget_of_the_mcp_tool() {
    let dir = tempfile::tempdir().expect("create tempdir");
    for (file, ty) in [("a.rs", "u32"), ("b.rs", "u64")] {
        let mut source = String::new();
        for i in 0..2000 {
            let _ = writeln!(source, "pub fn func_{i}(x: {ty}) -> {ty} {{ x }}");
        }
        std::fs::write(dir.path().join(file), source).expect("write file");
    }
    let diff = |budget: &[&str]| {
        let args = [&["diff", "--a", "a.rs", "--b", "b.rs"], budget].concat();
        let (code, stdout, stderr) = run(&args, dir.path());
        assert_eq!(code, Some(0), "{stderr}");
        stdout
    };
    let default = diff(&[]);
    assert!(default.contains("left out (budget: 24000)"));
    assert_eq!(default, diff(&["--budget", "24000"]));
    assert!(!diff(&["--budget", "0"]).contains("left out"));
}

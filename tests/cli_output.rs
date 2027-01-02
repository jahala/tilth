//! How a command line ends, checked on the built binary: its exit code, and
//! what it writes to stdout and stderr.
//!
//! A reader that goes away early (`tilth big.rs --full | head -1`) must end
//! the run quietly: exit 0 and nothing on stderr, as Unix tools do. Each
//! test of that hands the child a pipe whose read end is already closed, so
//! its first write fails with a broken pipe no matter how small the output is
//! or how fast the child runs.

#![expect(
    clippy::disallowed_methods,
    reason = "by design: a test starts the binary, names paths to it and reads what it prints"
)]

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io::{PipeWriter, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use tilth_core::program::{canonical, shown};

/// A pipe whose read end is closed. A child that another test starts just as
/// the pipe opens can take a copy of that end with it, where the system opens
/// a pipe and keeps it from children in two steps, so this writes until the
/// last copy is gone.
#[expect(
    clippy::expect_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn closed_pipe() -> PipeWriter {
    let (reader, mut writer) = std::io::pipe().expect("create pipe");
    drop(reader);
    while writer.write_all(&[0; 1024]).is_ok() {}
    writer
}

#[expect(
    clippy::expect_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn run_into_closed_pipe(args: &[&str], cwd: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tilth"))
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(closed_pipe())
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

/// `stderr` without the overview's note on the parts it cut short at its
/// time limit: whether it cuts any depends on the machine's speed (#430).
fn without_deadline_note(stderr: &str) -> String {
    stderr
        .split_inclusive('\n')
        .filter(|line| !line.starts_with(tilth::overview::DEADLINE_NOTE))
        .collect()
}

#[test]
fn overview_into_a_closed_pipe_exits_quietly() {
    let dir = project();
    let mut out = run_into_closed_pipe(&["overview"], dir.path());
    out.stderr = without_deadline_note(&String::from_utf8_lossy(&out.stderr)).into_bytes();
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
        assert_eq!(out.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(
            stderr.contains("scope \"scr\" is not a valid directory. Did you mean \"src\"?"),
            "{args:?}: {stderr}"
        );
        assert!(out.stdout.is_empty(), "{args:?} printed a result");
    }
}

/// Run the binary in `cwd`, its home folder too, and return its exit code,
/// stdout and stderr.
fn run<S: AsRef<OsStr>>(args: &[S], cwd: &Path) -> (Option<i32>, String, String) {
    run_at_home(cwd, args, cwd)
}

/// [`run`] for a user whose home folder is `home`.
#[expect(
    clippy::expect_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn run_at_home<S: AsRef<OsStr>>(
    home: &Path,
    args: &[S],
    cwd: &Path,
) -> (Option<i32>, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_tilth"))
        .args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .stdin(Stdio::null())
        .output()
        .expect("run tilth");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The nearest tests must not fill the displayed rows before a production caller.
#[test]
fn callers_rank_production_before_nearer_tests() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for folder in ["src/core", "src/ui", "tests"] {
        std::fs::create_dir_all(root.join(folder)).unwrap();
    }
    std::fs::write(root.join("src/core/lib.ts"), "export function till() {}\n").unwrap();
    let mut tests = String::new();
    for i in 0..12 {
        writeln!(tests, "function test_{i}() {{ till(); }}").unwrap();
    }
    std::fs::write(root.join("tests/a.spec.ts"), tests).unwrap();
    let args = ["till", "--kind", "callers"];

    let (code, out, stderr) = run(&args, root);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(out.contains("— 10 of 12 call sites"), "{out}");
    let rows: Vec<_> = out
        .lines()
        .filter(|line| line.starts_with("## tests/"))
        .collect();
    let expected: Vec<_> = (0..10)
        .map(|i| format!("## tests/a.spec.ts:{} [caller: test_{i}]", i + 1))
        .collect();
    assert_eq!(rows, expected, "{out}");

    std::fs::write(
        root.join("src/ui/zed.ts"),
        "export function zed() { till(); }\n",
    )
    .unwrap();
    let (code, out, stderr) = run(&args, root);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(out.contains("— 10 of 13 call sites"), "{out}");
    let first = out.lines().find(|line| line.contains(" [caller: "));
    assert_eq!(first, Some("## src/ui/zed.ts:1 [caller: zed]"), "{out}");
    assert_eq!(out.matches("\n## tests/a.spec.ts:").count(), 9, "{out}");
    assert!(
        out.contains("\n## Every location\nsrc/ui/zed.ts:1\ntests/a.spec.ts:1-12\n"),
        "{out}"
    );
}

/// A file can have more than ten test calls before its first production call.
#[test]
fn callers_keep_later_production_calls_in_the_same_file() {
    let dir = tempfile::tempdir().unwrap();
    let mut source =
        String::from("fn till() {}\n#[cfg(test)]\nmod tests {\n    use super::till;\n");
    for i in 0..22 {
        writeln!(source, "    #[test]\n    fn test_{i}() {{ till(); }}").unwrap();
    }
    source.push_str("}\nfn product() { till(); }\n");
    std::fs::write(dir.path().join("lib.rs"), source).unwrap();

    let (code, out, stderr) = run(&["till", "--kind", "callers"], dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert!(out.contains("— 10 of 23 call sites"), "{out}");
    let first = out.lines().find(|line| line.contains(" [caller: "));
    assert_eq!(first, Some("## lib.rs:50 [caller: product]"), "{out}");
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
        assert_eq!((code, stdout.as_str()), (Some(3), ""), "{args:?}: {stderr}");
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

/// One way a command line ends: its exit code, whether it prints a result,
/// how stderr starts (`""`: it stays empty), and command lines that end so.
/// `ROOT` in stderr is the folder they run in.
type Ending<'a> = (i32, bool, &'a str, &'a [&'a str]);

/// Run each command line in `cwd`, resolved, and compare how it ends. Every
/// one that differs is reported, so one run shows the whole change.
#[expect(
    clippy::expect_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn assert_endings(cwd: &Path, endings: &[Ending]) {
    let cwd = canonical::path(cwd).expect("resolve the folder");
    let root = cwd.to_str().expect("UTF-8 path").replace('\\', "/");
    let mut wrong = String::new();
    for &(code, prints, says, lines) in endings {
        let says = says.replace("ROOT", &root);
        for line in lines {
            let args: Vec<&str> = line.split_whitespace().collect();
            let (got, stdout, stderr) = run(&args, &cwd);
            let stderr = without_deadline_note(&stderr);
            let as_said = stderr.starts_with(&says) && stderr.is_empty() == says.is_empty();
            if got != Some(code) || stdout.is_empty() == prints || !as_said {
                let _ = writeln!(
                    wrong,
                    "`tilth {line}` ended with {got:?}, {} bytes on stdout and stderr: {stderr}",
                    stdout.len()
                );
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}

/// [`project`] in a git repository of two commits, the last to `src/main.rs`.
#[expect(
    clippy::expect_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn committed_project() -> tempfile::TempDir {
    let dir = project();
    let git = |args: &[&str]| {
        let done = Command::new("git")
            .args([
                "-c",
                "user.name=tilth",
                "-c",
                "user.email=tilth@example.invalid",
            ])
            .args(args)
            .current_dir(dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            // A log prints a commit's age: of an old one, in whole days.
            .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00+0000")
            .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00+0000")
            .status()
            .expect("run git");
        assert!(done.success(), "git {args:?}");
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    std::fs::write(
        dir.path().join("src/main.rs"),
        "fn main() { let _ = demo::shared_helper(); }\n",
    )
    .expect("write file");
    git(&["commit", "-qam", "change main"]);
    dir
}

/// A home folder can be a repository of settings. A scope in it, given from
/// elsewhere, names the settings and not every project beside them.
#[test]
fn a_diff_looks_for_no_callers_in_the_whole_home_folder() {
    let (home, work) = (committed_project(), committed_project());
    let changed = home.path().join("src/lib.rs");
    let text = std::fs::read_to_string(&changed).unwrap();
    std::fs::write(
        &changed,
        text.replacen("shared_helper()", "shared_helper(n: u8)", 1),
    )
    .unwrap();
    let scope = home.path().join("src");
    let args = ["diff", "--blast", "--scope", scope.to_str().unwrap()];
    let (code, stdout, stderr) = run_at_home(home.path(), &args, work.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.contains("callers not counted"), "{stdout}");
    assert!(!stdout.contains("may need updating"), "{stdout}");

    // From the home folder itself, that is what the call names.
    let (_, stdout, _) = run_at_home(home.path(), &args, home.path());
    assert!(stdout.contains("may need updating"), "{stdout}");
}

#[test]
fn a_command_that_did_its_work_exits_0() {
    let dir = committed_project();
    let answers = [
        "src/main.rs",
        "src/lib.rs --full",
        "src/lib.rs --section 2-3",
        "src",
        "shared_helper",
        "shared_helper --json",
        "shared_helper,main",
        "/shared_hel+per/",
        "*.rs",
        "shared_helper --callers",
        "src/lib.rs --deps",
        "src/lib.rs --deps --json",
        "--map",
        "overview",
        "grok shared_helper",
        "diff",
        "diff staged",
        "diff HEAD~1",
        "diff --log HEAD~1..HEAD",
        "diff --patch change.patch",
        "diff --a src/lib.rs --b src/main.rs",
        "--completions bash",
        "--help",
        "grok --help",
        "--version",
        // Nothing found is an answer.
        "zzqq",
        "zzqq --callers",
        "*.zzqq",
    ];
    assert_endings(
        dir.path(),
        &[
            (0, true, "", &answers),
            (0, false, "✓ tilth added to ", &["install cursor"]),
            (
                0,
                false,
                "✓ tilth (edit mode) added to ",
                &["install codex --edit"],
            ),
            (0, false, "", &["--mcp"]),
        ],
    );
}

// The codes are what a script sees. Each has one meaning, whichever command
// gives it: `tilth --help` lists them.

#[test]
fn a_command_that_failed_on_the_way_exits_1() {
    let dir = project();
    std::fs::create_dir(dir.path().join(".gemini")).expect("create folder");
    std::fs::write(dir.path().join(".gemini/settings.json"), "{").expect("write file");
    std::fs::write(dir.path().join("latin1.patch"), b"\xe9").expect("write file");
    assert_endings(
        dir.path(),
        &[
            (
                1,
                false,
                "diff error: ROOT/latin1.patch: ",
                &["diff --patch latin1.patch"],
            ),
            (
                1,
                false,
                "install error: ROOT/.gemini/settings.json: invalid JSON: ",
                &["install gemini"],
            ),
        ],
    );
}

#[test]
fn outside_a_repository_a_diff_fails_and_an_overview_does_not() {
    let dir = project();
    let git_says = "diff error: git rev-parse failed: ";
    let git_says_of_the_scope = "diff error: scope 'src': git rev-parse failed: ";
    assert_endings(
        dir.path(),
        &[
            (0, true, "", &["overview"]),
            (
                1,
                false,
                git_says,
                &["diff", "diff HEAD", "diff --log HEAD"],
            ),
            (1, false, git_says_of_the_scope, &["diff --scope src"]),
        ],
    );
}

#[test]
fn what_a_command_names_and_is_not_there_exits_2() {
    let dir = committed_project();
    let no_hash = "1111111111111111111111111111111111111111";
    let (a_hash, its_words) = (
        format!("diff {no_hash}"),
        format!("diff error: git knows no revision '{no_hash}'"),
    );
    let a_revision = [
        "diff nosuch",
        "diff nosuch..HEAD",
        "diff HEAD..nosuch",
        "diff HEAD...nosuch",
        "diff nosuch^!",
        "diff --log nosuch",
        "diff --log HEAD..nosuch",
    ];
    assert_endings(
        dir.path(),
        &[
            (2, false, "grok error: not found: zzqq", &["grok zzqq"]),
            (
                2,
                false,
                "grok error: no definition encloses line 99 of ROOT/src/main.rs",
                &["grok src/main.rs:99"],
            ),
            (
                2,
                false,
                "invalid section ",
                &["src/lib.rs --section 9999", "src/lib.rs --section ##None"],
            ),
            (
                2,
                false,
                "diff error: git knows no revision 'nosuch",
                &a_revision,
            ),
            (2, false, &its_words, &[&a_hash]),
            (
                2,
                false,
                "diff error: git knows no revision 'HEAD:none.rs'",
                &["diff HEAD:none.rs"],
            ),
            (
                2,
                false,
                "diff error: git knows no revision 'HEAD@{9999}'",
                &["diff HEAD@{9999}", "diff --log HEAD@{9999}..HEAD"],
            ),
            (
                2,
                false,
                "diff error: 'none' not found in diff",
                &["diff HEAD~1 --scope none", "diff --log HEAD --scope none"],
            ),
        ],
    );
}

#[test]
fn a_command_line_tilth_cannot_take_exits_3() {
    let dir = project();
    std::fs::create_dir(dir.path().join("docker")).expect("create folder");
    std::fs::write(
        dir.path().join("docker/Dockerfile"),
        "FROM scratch\nfunction build() {\n",
    )
    .expect("write file");
    let clap_refuses = [
        "--nonsense",
        "main --budget many",
        "main --expand 2",
        "deps src/lib.rs",
        "main --no-overview",
        "main --callers --deps",
        "main --callers --section 1",
        "src/lib.rs --deps --section 1",
        "main --kind text",
        "--map --full",
        "--completions nosuch",
        "grok",
        "--full diff",
    ];
    let a_file_for_a_folder = [
        "src/lib.rs --deps --scope src/main.rs",
        "--map --scope src/main.rs",
        "--mcp --scope src/main.rs",
    ];
    let a_bad_query = [
        "*.{rs",
        "main --glob *.{rs",
        "/(/",
        "a,b,c,d,e,f",
        "a,b,c,d,e,f --callers",
        "main|shared_helper --callers",
    ];
    let a_bad_diff = [
        "diff HEAD^@",
        "diff --log=-x",
        "diff --a src/lib.rs",
        "diff --patch src/lib.rs",
        "diff --log HEAD --a src/lib.rs --b src/main.rs",
    ];
    assert_endings(
        dir.path(),
        &[
            (3, false, "error: ", &clap_refuses),
            (3, false, "usage: tilth <query>", &["", "--json", "--deps"]),
            (
                3,
                false,
                "scope \"src/main.rs\" is a file",
                &a_file_for_a_folder,
            ),
            (
                3,
                false,
                "scope \"ROOT/src/main.rs\" is one file",
                &["main --glob *.rs --scope src/main.rs"],
            ),
            (3, false, "ROOT/src is a directory", &["src --deps"]),
            (
                3,
                false,
                "diff error: ROOT/src is a directory",
                &["diff --patch src"],
            ),
            (3, false, "invalid query ", &a_bad_query),
            (
                3,
                false,
                "grok error: invalid query ",
                &["grok change.patch:1", "grok ./src:1"],
            ),
            (
                3,
                false,
                "grok error: tilth has no grammar for the language of ROOT/docker/Dockerfile",
                &[
                    "grok docker/Dockerfile:2",
                    "grok Dockerfile:2 --scope docker",
                ],
            ),
            (
                3,
                false,
                "invalid section ",
                &["src/lib.rs --section 9-1", "src/lib.rs --section None"],
            ),
            (3, false, "diff error: ", &a_bad_diff),
            (
                3,
                false,
                "install error: unknown host: nohost",
                &["install nohost"],
            ),
        ],
    );
}

/// Every line of `lines` ends with `code` and says `words`, after the name
/// of the command that failed.
fn assert_one_ending(root: &Path, code: i32, words: &str, lines: &[&str]) {
    for line in lines {
        let args: Vec<&str> = line.split_whitespace().collect();
        let (got, stdout, stderr) = run(&args, root);
        let said = ["grok error: ", "diff error: "]
            .iter()
            .find_map(|command| stderr.strip_prefix(command))
            .unwrap_or(&stderr);
        assert_eq!(
            (got, stdout.as_str(), said.trim_end()),
            (Some(code), "", words),
            "`tilth {line}`"
        );
    }
}

#[test]
fn a_missing_file_or_folder_is_one_fault_in_every_command() {
    let dir = project();
    let root = canonical::path(dir.path()).unwrap();
    let at = |path: &str| shown::path(&root.join(path)).to_string();
    // The second path runs through a file.
    for (path, hint) in [
        ("src/mian.rs", " — did you mean: main.rs"),
        ("src/li", " — did you mean: lib.rs"),
        ("src/main.rs/none.rs", ""),
    ] {
        let lines = [
            path.to_owned(),
            format!("{path} --json"),
            format!("{path} --full"),
            format!("{path} --expand"),
            format!("{path} --section 1"),
            format!("{path} --deps"),
            format!("grok {path}:1"),
            format!("diff --a {path} --b src/lib.rs"),
            format!("diff --a src/lib.rs --b {path}"),
            format!("diff --patch {path}"),
        ];
        let words = format!("not found: {}{hint}", at(path));
        assert_one_ending(&root, 2, &words, &lines.each_ref().map(String::as_str));
    }
    assert_one_ending(
        &root,
        2,
        "scope \"scr\" is not a valid directory. The nearest existing directory is \".\".",
        &[
            "main --scope scr",
            "main --callers --scope scr",
            "src/lib.rs --deps --scope scr",
            "--map --scope scr",
            "--mcp --scope scr",
            "grok main --scope scr",
            "diff --scope scr",
            "diff --log HEAD --scope scr",
        ],
    );
}

/// A folder nobody may look into, until this is dropped: a temporary folder
/// is removed only when its folders open.
#[cfg(unix)]
struct Shut(PathBuf);

#[cfg(unix)]
impl Shut {
    #[expect(
        clippy::unwrap_used,
        reason = "by design: a test helper, where a panic is the test failure"
    )]
    fn new(folder: PathBuf) -> Self {
        let shut = Self(folder);
        shut.set_mode(0o000).unwrap();
        shut
    }

    fn set_mode(&self, mode: u32) -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(mode))
    }
}

#[cfg(unix)]
impl Drop for Shut {
    fn drop(&mut self) {
        let _ = self.set_mode(0o700);
    }
}

#[cfg(unix)]
#[test]
fn what_nobody_may_read_is_one_fault_in_every_command() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = project();
    let root = canonical::path(dir.path()).unwrap();
    std::fs::write(root.join("src/locked.rs"), "fn locked() {}\n").unwrap();
    std::fs::create_dir(root.join("shut")).unwrap();
    std::fs::write(root.join("shut/in.rs"), "fn shut() {}\n").unwrap();
    let _shut = Shut::new(root.join("shut"));
    let nobody = std::fs::Permissions::from_mode(0o000);
    std::fs::set_permissions(root.join("src/locked.rs"), nobody).unwrap();
    if std::fs::File::open(root.join("src/locked.rs")).is_ok() {
        eprintln!("skipped: permissions do not bind this user, so no file can be locked");
        return;
    }
    for path in ["src/locked.rs", "shut/in.rs"] {
        let lines = [
            path.to_owned(),
            format!("{path} --section 1"),
            format!("{path} --deps"),
            format!("grok {path}:1"),
            format!("diff --a {path} --b src/lib.rs"),
            format!("diff --patch {path}"),
        ];
        let words = format!("{} [permission denied]", shown::path(&root.join(path)));
        assert_one_ending(&root, 4, &words, &lines.each_ref().map(String::as_str));
    }
    let folder = format!("{} [permission denied]", shown::path(&root.join("shut/")));
    assert_one_ending(&root, 4, &folder, &["shut/"]);
    assert_one_ending(
        &root,
        4,
        "shut [permission denied]",
        &[
            "main --scope shut",
            "main --callers --scope shut",
            "--map --scope shut",
            "grok main --scope shut",
        ],
    );
    assert_one_ending(
        &root,
        4,
        "shut/in [permission denied]",
        &[
            "main --scope shut/in",
            "--map --scope shut/in",
            "grok main --scope shut/in",
            "diff --scope shut/in",
        ],
    );
}

/// The guide's table is the one `--help` prints, which `Exit` gives.
#[test]
fn the_guide_lists_the_exit_codes_as_help_does() {
    let (code, help, _) = run(&["--help"], Path::new("."));
    assert_eq!(code, Some(0));
    let (_, codes) = help.split_once("Exit codes:\n").unwrap();
    let rows = codes.lines().fold(String::new(), |mut rows, line| {
        let (code, meaning) = line.trim().split_once("  ").unwrap();
        let _ = writeln!(rows, "| {code} | {meaning} |");
        rows
    });
    assert_eq!(rows.lines().count(), 5);
    let guide = include_str!("../guide/cli.md");
    let table = format!("| Code | Meaning |\n|---|---|\n{rows}\n");
    assert!(guide.contains(&table), "guide/cli.md lacks:\n{table}");
}

#[test]
fn grok_deps_and_help_into_a_closed_pipe_exit_quietly() {
    let dir = project();
    for args in [
        &["grok", "shared_helper"][..],
        &["src/lib.rs", "--deps"],
        &["--help"],
        &["--version"],
    ] {
        assert_quiet_exit(
            &run_into_closed_pipe(args, dir.path()),
            &format!("{args:?}"),
        );
    }
}

/// Only a reader that went away ends a run quietly. Here the reader is there
/// and takes nothing: a socket with a full buffer that does not wait.
#[cfg(unix)]
#[test]
fn a_result_that_cannot_be_written_is_an_error() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    let dir = project();
    let (mut full, _reader) = UnixStream::pair().expect("create sockets");
    full.set_nonblocking(true).expect("stop waiting");
    while full.write(&[b'x'; 512]).is_ok() {}
    while full.write(b"x").is_ok() {}
    for args in [
        &["shared_helper"][..],
        &["shared_helper", "--json"],
        &["--map"],
        &["overview"],
        &["--completions", "bash"],
        &["--help"],
        &["--version"],
    ] {
        let stdout = OwnedFd::from(full.try_clone().expect("share the socket"));
        let out = Command::new(env!("CARGO_BIN_EXE_tilth"))
            .args(args)
            .current_dir(dir.path())
            .stdin(Stdio::null())
            .stdout(stdout)
            .output()
            .expect("run tilth");
        let stderr = without_deadline_note(&String::from_utf8_lossy(&out.stderr));
        assert_eq!(out.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(stderr.starts_with("output error: "), "{args:?}: {stderr}");
    }
}

/// The server cannot serve a client that left, so there a closed pipe is a
/// failure, unlike for a command that prints one result.
#[test]
fn an_mcp_server_that_cannot_answer_exits_1() {
    let dir = project();
    let session = dir.path().join("session.jsonl");
    std::fs::write(
        &session,
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n",
    )
    .expect("write file");
    let out = Command::new(env!("CARGO_BIN_EXE_tilth"))
        .arg("--mcp")
        .current_dir(dir.path())
        .stdin(std::fs::File::open(&session).expect("open file"))
        .stdout(closed_pipe())
        .output()
        .expect("run tilth");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.starts_with("mcp error: "), "{stderr}");
}

/// The answer to `args`, which must end with exit 0.
fn answer(args: &[&str], cwd: &Path) -> String {
    let (code, stdout, stderr) = run(args, cwd);
    assert_eq!(code, Some(0), "{args:?}: {stderr}");
    stdout
}

#[test]
fn a_declared_kind_is_searched_whatever_the_query_looks_like() {
    let dir = project();
    let text = "use demo::shared_helper;\n// see src/main.rs, /api/users/ and shared_helpers\n";
    std::fs::write(dir.path().join("src/notes.rs"), text).unwrap();
    for (query, kind, matches) in [
        // A word that has a definition, as part of a longer one.
        ("shared_helper", "content", "10 of 406 matches"),
        // A file, read without the flag.
        ("src/main.rs", "content", "4 matches"),
        ("/api/users/", "content", "1 match"),
        ("/api/users/", "regex", "1 match"),
        ("shared_helper,main", "content", "0 matches"),
        // A glob without the flag.
        ("handler_[0-9]", "regex", "10 of 400 matches"),
        ("main", "symbol", "7 matches (1 definition, 6 usages)"),
    ] {
        let out = answer(&[query, "--kind", kind], dir.path());
        let header = out.lines().next().unwrap_or_default();
        let count = header.rsplit_once(" — ").unwrap().1;
        assert!(count.starts_with(matches), "{query} as {kind}: {header}");
    }
}

#[test]
fn one_search_has_one_answer_however_it_is_asked_for() {
    let dir = project();
    for (one, other) in [
        (
            &["shared_helper", "--callers"][..],
            &["shared_helper", "--kind", "callers"][..],
        ),
        (
            &["/shared_hel+per/"],
            &["shared_hel+per", "--kind", "regex"],
        ),
        (
            &["/shared_hel+per/"],
            &["/shared_hel+per/", "--kind", "regex"],
        ),
        (&["/main/"], &["/main/", "--kind", "regex"]),
        (&["/SHARED/i"], &["/SHARED/i", "--kind", "regex"]),
        (&["shared_helper"], &["shared_helper", "--kind", "symbol"]),
    ] {
        let (one, other) = (answer(one, dir.path()), answer(other, dir.path()));
        assert_eq!(one, other);
    }
}

#[test]
fn flags_that_contradict_each_other_are_refused_by_name() {
    let dir = project();
    for (args, named) in [
        (
            &["main", "--kind", "symbol", "--callers"][..],
            ["--kind", "--callers"],
        ),
        (
            &["src/lib.rs", "--kind", "content", "--deps"],
            ["--kind", "--deps"],
        ),
        (&["--kind", "regex", "--map"], ["--kind", "--map"]),
        (&["--kind", "regex", "--mcp"], ["--kind", "--mcp"]),
        (
            &["src/lib.rs", "--kind", "content", "--section", "1"],
            ["--kind", "--section"],
        ),
        (
            &["/main/", "--kind", "symbol"],
            ["/pattern/", "--kind symbol"],
        ),
        (
            &["/main/i", "--kind", "callers"],
            ["/pattern/", "--kind callers"],
        ),
        (&["/ma.*n/", "--callers"], ["/pattern/", "--callers"]),
        (&["main", "--edit"], ["--edit", "--mcp"]),
        (&["main", "--callers", "--edit"], ["--edit", "--mcp"]),
        (&["--edit"], ["--edit", "--mcp"]),
    ] {
        let (code, stdout, stderr) = run(args, dir.path());
        assert_eq!((code, stdout.as_str()), (Some(3), ""), "{args:?}: {stderr}");
        for name in named {
            assert!(stderr.contains(name), "{args:?}: {stderr}");
        }
    }
}

/// A line with a word too many is refused with the line that was meant, where
/// tilth takes that one, and else without a guess.
#[test]
fn a_word_too_many_is_refused_with_the_flag_it_belongs_to() {
    let dir = project();
    let of_a_flag = "a value follows this flag after '=': '--expand=2'";
    for (args, tip) in [
        (&["main", "--expand", "2"][..], Some(of_a_flag)),
        (&["main", "--expand", "2", "--full"], Some(of_a_flag)),
        (
            &["deps", "src/lib.rs"],
            Some("'deps' is a flag: '--deps src/lib.rs'"),
        ),
        (
            &["callers", "main", "--full"],
            Some("'callers' is a flag: '--callers main'"),
        ),
        (&["main", "--expand", "all"], None),
        (&["two", "words"], None),
    ] {
        let (code, _, stderr) = run(args, dir.path());
        assert_eq!(code, Some(3), "{args:?}: {stderr}");
        let told = stderr.split_once("tip: ").map(|(_, tip)| tip);
        let told = told.and_then(|tip| tip.lines().next());
        assert_eq!(told, tip, "{args:?}: {stderr}");
    }
}

/// A section is a part of a file, so the query with it is a path, and one
/// that names no file is missing.
#[test]
fn a_section_is_read_from_the_file_the_query_names() {
    let dir = project();
    let root = canonical::path(dir.path()).unwrap();
    let missing = shown::path(&root.join("Cargo")).to_string();
    let words = format!("not found: {missing} — did you mean: Cargo.toml");
    assert_one_ending(&root, 2, &words, &["Cargo --section 1"]);
}

/// A path with a wrong folder names the files that have its name.
#[test]
fn a_path_in_the_wrong_folder_names_the_files_of_its_name() {
    let dir = project();
    let root = canonical::path(dir.path()).unwrap();
    let missing = shown::path(&root.join("app/main.rs")).to_string();
    let words = format!("not found: {missing} — did you mean: src/main.rs");
    assert_one_ending(&root, 2, &words, &["app/main.rs"]);
}

/// A query that finds nothing says so when it finds something as the other
/// kind of text it may be.
#[test]
fn a_glob_and_a_pattern_that_find_nothing_say_what_they_find_read_otherwise() {
    let dir = project();
    let glob = "> Read as a glob. `--kind regex` reads it as a pattern: 10 matches.";
    let pattern = "> Read as a pattern. `--kind content` with query `shared_helper() + 5 }` \
                   reads it as literal text: 1 match.";
    for (args, says) in [
        (&["handler_39[0-9]"][..], glob),
        (&["shared_helper() + 5 }", "--kind", "regex"], pattern),
        (&["/shared_helper() + 5 }/"], pattern),
    ] {
        let out = answer(args, dir.path());
        assert!(out.contains(says), "{args:?}: {out}");
    }
    for query in ["*.zzqq", "zzqq[0-9]", "zz/handler_39[0-9]"] {
        let out = answer(&[query], dir.path());
        assert!(!out.contains("Read as"), "{query}: {out}");
    }
}

#[test]
fn a_map_shows_the_files_its_glob_matches() {
    let dir = project();
    let out = answer(&["--map", "--glob", "main.*"], dir.path());
    assert!(out.contains("main.rs"), "{out}");
    assert!(
        !out.contains("lib.rs") && !out.contains("Cargo.toml"),
        "{out}"
    );
}

#[test]
fn an_unknown_regex_flag_is_refused_with_the_ones_that_exist() {
    let dir = project();
    let fault = |query, flag| {
        format!(
            "invalid query \"{query}\": read as /pattern/flags, `{flag}` is no flag: \
             the flags are i, m, s, x, U\n"
        )
    };
    for (query, flag) in [
        ("/main/q", 'q'),
        ("/ma.*n/g", 'g'),
        ("/(main|lib)/gi", 'g'),
        ("/user id/g", 'g'),
        (r"/src\/main/g", 'g'),
    ] {
        for args in [&[query][..], &[query, "--kind", "regex"]] {
            let (code, stdout, stderr) = run(args, dir.path());
            assert_eq!(
                (code, stdout.as_str(), stderr),
                (Some(3), "", fault(query, flag)),
                "{args:?}"
            );
        }
    }
}

#[test]
fn help_says_how_a_regex_is_written_what_a_pipe_changes_and_how_expand_takes_its_value() {
    let help = answer(&["--help"], Path::new("."));
    let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
    for says in [
        "A regex is written /pattern/, or /pattern/flags with flags among i, m, s, x and U",
        "Piped output prints a large file whole, where a terminal prints its outline",
        "The value needs the equals sign: --expand=5",
    ] {
        assert!(help.contains(says), "--help lacks {says:?}:\n{help}");
    }
}

#[test]
fn a_command_wraps_its_answer_in_json_as_a_query_does() {
    let dir = committed_project();
    for (args, query) in [
        (&["shared_helper"][..], "shared_helper"),
        (&["grok", "shared_helper"], "shared_helper"),
        (&["diff"], "uncommitted"),
        (&["diff", "HEAD~1"], "HEAD~1"),
        (&["diff", "--log", "HEAD~1..HEAD"], "HEAD~1..HEAD"),
        (
            &["diff", "--a", "src/lib.rs", "--b", "src/main.rs"],
            "src/lib.rs vs src/main.rs",
        ),
        (&["diff", "--patch", "change.patch"], "patch: change.patch"),
    ] {
        let text = answer(args, dir.path());
        let json = answer(&[args, &["--json"]].concat(), dir.path());
        let json: serde_json::Value = serde_json::from_str(&json).unwrap();
        let expected = serde_json::json!({ "query": query, "output": text.trim_end() });
        let output = json["output"].as_str().unwrap().trim_end();
        let got = serde_json::json!({ "query": json["query"], "output": output });
        assert_eq!(got, expected, "{args:?}");
    }
}

#[test]
fn a_file_name_that_no_file_has_is_said_to_be_missing_and_searched() {
    let dir = project();
    std::fs::create_dir(dir.path().join("src/in")).unwrap();
    for file in ["src/deep.rs", "src/in/deep.rs"] {
        std::fs::write(dir.path().join(file), "").unwrap();
    }
    let line = |name: &str, similar: &str| {
        format!(
            "— 0 matches\n\n> No file has the path `{name}`, so its text was searched.{similar}\n\n("
        )
    };
    for (name, similar) in [
        ("nosuchfile.go", ""),
        (".zzqqrc.json", ""),
        ("404.md", ""),
        ("Makefile", ""),
        (
            "deep.rs",
            " Files of that name: src/deep.rs, src/in/deep.rs",
        ),
        ("Crago.toml", " A file has a similar name: Cargo.toml"),
    ] {
        for args in [&[name][..], &[name, "--full"]] {
            let out = answer(args, dir.path());
            assert!(out.contains(&line(name, similar)), "{args:?}: {out}");
        }
    }
    for args in [
        // Text and a number, not a file's name.
        &["zzqq.run()"][..],
        &["9.75"],
        &["zzqq"],
        // A search was asked for, and no file.
        &["nosuchfile.go", "--kind", "content"],
        &["nosuchfile.go", "--kind", "symbol"],
    ] {
        let out = answer(args, dir.path());
        assert!(out.contains("— 0 matches\n\n("), "{args:?}: {out}");
    }
    // Something was found, the second inside a longer word.
    std::fs::write(dir.path().join("src/see.rs"), "// see nosuchfile.go\n").unwrap();
    for name in ["nosuchfile.go", "file.go"] {
        let out = answer(&[name], dir.path());
        assert!(out.contains("— 1 match"), "{out}");
        assert!(!out.contains("No file"), "{out}");
    }
    // A member of another type has a file's name too.
    std::fs::write(
        dir.path().join("src/reply.rs"),
        "struct Reply;\nimpl Reply {\n    fn json(&self) {}\n}\n",
    )
    .unwrap();
    let out = answer(&["Store.json"], dir.path());
    assert!(out.contains("No file has the path `Store.json`"), "{out}");
    assert!(out.contains("No `json` is defined in `Store`"), "{out}");
}

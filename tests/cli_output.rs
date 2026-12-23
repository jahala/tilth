//! How a command line ends, checked on the built binary: its exit code, and
//! what it writes to stdout and stderr.
//!
//! A reader that goes away early (`tilth big.rs --full | head -1`) must end
//! the run quietly: exit 0 and nothing on stderr, as Unix tools do. Each such test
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
        assert_eq!(out.status.code(), Some(3), "{args:?}: {stderr}");
        assert!(
            stderr.contains("scope \"scr\" is not a valid directory. Did you mean \"src\"?"),
            "{args:?}: {stderr}"
        );
        assert!(out.stdout.is_empty(), "{args:?} printed a result");
    }
}

/// Run the binary in `cwd`, its home folder too, and return its exit code,
/// stdout and stderr.
#[expect(
    clippy::expect_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn run<S: AsRef<OsStr>>(args: &[S], cwd: &Path) -> (Option<i32>, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_tilth"))
        .args(args)
        .current_dir(cwd)
        .env("HOME", cwd)
        .env("USERPROFILE", cwd)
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

/// One way a command line ends: its exit code, whether it prints a result,
/// how stderr starts (`""`: it stays empty), and command lines that end so.
/// `ROOT` in stderr is the folder they run in.
type Ending<'a> = (i32, bool, &'a str, &'a [&'a str]);

/// Run each command line in `cwd` and compare how it ends. Every one that
/// differs is reported, so one run shows the whole change.
#[expect(
    clippy::expect_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn assert_endings(cwd: &Path, endings: &[Ending]) {
    let root = canonical::path(cwd).expect("resolve the folder");
    let root = root.to_str().expect("UTF-8 path").replace('\\', "/");
    let mut wrong = String::new();
    for &(code, prints, says, lines) in endings {
        let says = says.replace("ROOT", &root);
        for line in lines {
            let args: Vec<&str> = line.split_whitespace().collect();
            let (got, stdout, stderr) = run(&args, cwd);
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

/// The codes are what a script sees, so they are held as they are, also
/// where two commands give one fault different codes.
#[test]
fn a_command_that_failed_exits_with_the_code_of_its_fault() {
    let dir = committed_project();
    std::fs::create_dir(dir.path().join(".gemini")).expect("create folder");
    std::fs::write(dir.path().join(".gemini/settings.json"), "{").expect("write file");
    let clap_refuses = [
        "--nonsense",
        "main --budget many",
        "main --callers --deps",
        "--map --full",
        "--completions nosuch",
        "grok",
        "--full diff",
    ];
    let a_missing_scope = [
        "main --scope none",
        "main --callers --scope none",
        "src/lib.rs --deps --scope none",
        "--map --scope none",
        "--mcp --scope none",
        "grok main --scope none",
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
    ];
    let a_bad_diff = [
        "diff nosuchrev",
        "diff HEAD^@",
        "diff --log=-x",
        "diff --log nosuchrev",
        "diff --a src/lib.rs",
        "diff --a none.rs --b src/lib.rs",
        "diff --patch none.patch",
        "diff HEAD~1 --scope none",
    ];
    assert_endings(
        dir.path(),
        &[
            (2, false, "error: ", &clap_refuses),
            (3, false, "usage: tilth <query>", &["", "--json", "--deps"]),
            (
                2,
                false,
                "not found: ",
                &["src/none.rs", "src/none.rs --json"],
            ),
            (2, false, "ROOT/src/none.rs: ", &["src/none.rs --deps"]),
            (2, false, "ROOT/src: ", &["src --deps"]),
            (
                2,
                false,
                "grok error: ROOT/src/none.rs: ",
                &["grok src/none.rs:1"],
            ),
            (3, false, "scope \"none\" is not a valid", &a_missing_scope),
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
            (3, false, "invalid query ", &a_bad_query),
            (
                3,
                false,
                "invalid section ",
                &[
                    "src/lib.rs --section 9999",
                    "src/lib.rs --section 9-1",
                    "src/lib.rs --section ##None",
                ],
            ),
            (
                2,
                false,
                "grok error: not found: ",
                &["grok zzqq", "grok src/main.rs:99"],
            ),
            (1, false, "diff error: ", &a_bad_diff),
            (
                1,
                false,
                "install error: unknown host: nohost",
                &["install nohost"],
            ),
            (
                1,
                false,
                "install error: invalid JSON in ",
                &["install gemini"],
            ),
        ],
    );
}

#[test]
fn outside_a_repository_a_diff_fails_and_an_overview_does_not() {
    let dir = tempfile::tempdir().expect("create tempdir");
    assert_endings(
        dir.path(),
        &[
            (0, true, "", &["overview"]),
            (1, false, "diff error: git rev-parse failed: ", &["diff"]),
        ],
    );
}

#[cfg(unix)]
#[test]
fn a_file_nobody_may_read_is_a_failure() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = project();
    let locked = dir.path().join("src/locked.rs");
    std::fs::write(&locked, "fn locked() {}\n").expect("write file");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).expect("lock file");
    if std::fs::File::open(&locked).is_ok() {
        eprintln!("skipped: permissions do not bind this user, so no file can be locked");
        return;
    }
    assert_endings(
        dir.path(),
        &[
            (
                4,
                false,
                "ROOT/src/locked.rs [permission denied]",
                &["src/locked.rs"],
            ),
            (2, false, "ROOT/src/locked.rs: ", &["src/locked.rs --deps"]),
            (
                2,
                false,
                "grok error: ROOT/src/locked.rs: ",
                &["grok src/locked.rs:1"],
            ),
        ],
    );
}

#[test]
fn grok_and_deps_into_a_closed_pipe_exit_quietly() {
    let dir = project();
    for args in [&["grok", "shared_helper"][..], &["src/lib.rs", "--deps"]] {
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
    use std::io::Write as _;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    let dir = project();
    let (mut full, _reader) = UnixStream::pair().expect("create sockets");
    full.set_nonblocking(true).expect("stop waiting");
    while full.write(&[b'x'; 512]).is_ok() {}
    for args in [
        &["shared_helper"][..],
        &["shared_helper", "--json"],
        &["--map"],
        &["overview"],
        &["--completions", "bash"],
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
    let (reader, writer) = std::io::pipe().expect("create pipe");
    drop(reader);
    let out = Command::new(env!("CARGO_BIN_EXE_tilth"))
        .arg("--mcp")
        .current_dir(dir.path())
        .stdin(std::fs::File::open(&session).expect("open file"))
        .stdout(writer)
        .output()
        .expect("run tilth");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.starts_with("mcp error: "), "{stderr}");
}

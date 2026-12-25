//! A server without a root it can use, and other failures tilth used to drop
//! in silence.
//!
//! Each case puts the binary where a working-directory call fails, and checks
//! that the failure is reported instead of being replaced by an empty path or
//! ignored. The cases rely on Unix permissions and on removing the directory a
//! process runs in, so they run on Unix only. A few cases check warnings and
//! the root next to these, where nothing fails.

#![expect(
    clippy::disallowed_methods,
    reason = "by design: tests read the files they check, start the binary and read what it prints"
)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};
use tilth_core::program::canonical;

use crate::server::{Run, Server, call, initialize, roots_answer, roots_changed};

/// `tilth`, about to start in `parent/gone`, a working directory that no
/// longer exists. The shell enters the directory, removes it, and then
/// becomes tilth, so tilth starts in a directory whose path cannot be read.
/// A relative path through `..` still reaches `parent`.
#[expect(
    clippy::expect_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn in_removed_dir(parent: &Path) -> Command {
    let gone = parent.join("gone");
    std::fs::create_dir(&gone).expect("create dir to remove");
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(r#"cd "$1" && rmdir "$1" && shift && exec "$@""#)
        .arg("sh")
        .arg(&gone)
        .arg(env!("CARGO_BIN_EXE_tilth"));
    command
}

/// What a server started by [`in_removed_dir`] writes when sent `messages`,
/// its start-up overview on.
fn run_without_a_root(parent: &Path, messages: &[Value]) -> Run {
    let run = Server::of(in_removed_dir(parent))
        .args(&["--edit"])
        .with_overview()
        .run(messages);
    let gone = parent.join("gone");
    assert!(!gone.exists(), "the shell must remove the directory first");
    run
}

/// A directory nobody may enter. Dropping it restores its permissions, so
/// the temp dir can be removed on every path, a failed test included.
struct LockedDir {
    path: PathBuf,
}

impl LockedDir {
    /// Lock `parent/locked`, or `None` when permissions do not bind this user
    /// (root reads any directory), so the caller cannot run and returns.
    #[expect(
        clippy::expect_used,
        clippy::print_stderr,
        reason = "by design: a test helper, where a panic is the test failure and a skip says so"
    )]
    fn new(parent: &Path) -> Option<Self> {
        let dir = Self {
            path: parent.join("locked"),
        };
        std::fs::create_dir(&dir.path).expect("create locked dir");
        // `dir` exists before the chmod, so its drop restores the mode even
        // if a later step panics.
        std::fs::set_permissions(&dir.path, std::fs::Permissions::from_mode(0o000))
            .expect("lock dir");
        if std::fs::read_dir(&dir.path).is_ok() {
            eprintln!("skipped: permissions do not bind this user, so no directory can be locked");
            return None;
        }
        Some(dir)
    }
}

impl Drop for LockedDir {
    fn drop(&mut self) {
        // A destructor has no one to report to; if this fails, the temp dir
        // stays behind and nothing else is affected.
        let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o755));
    }
}

/// `tilth overview` used to fingerprint the empty path and blame the
/// project ("No project fingerprint could be generated.").
#[test]
fn a_command_reports_an_unreadable_working_directory() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    for command in ["overview", "diff"] {
        let out = in_removed_dir(tmp.path())
            .arg(command)
            .output()
            .expect("run tilth");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "stderr: {stderr}");
        assert!(
            stderr.starts_with(&format!(
                "{command} error: cannot read the current directory"
            )),
            "the cause must be named, got: {stderr}"
        );
    }
}

/// The MCP server used to start without a word when it could not read its
/// working directory, and then fingerprint the empty path at initialize.
/// With no root there is no overview either, and one warning says why.
#[test]
fn mcp_warns_about_an_unreadable_working_directory() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let run = run_without_a_root(tmp.path(), &[initialize(false)]);
    let stderr = &run.stderr;
    assert!(
        stderr.contains("cannot read the current directory") && stderr.contains("--scope"),
        "startup must say why paths will not resolve, got: {stderr}"
    );
    assert_eq!(
        stderr.matches("tilth: warning:").count(),
        1,
        "one missing root is one warning, got: {stderr}"
    );
    assert_eq!(run.written(), ["0"], "the server must still answer");
}

/// #307: the warning that relative paths will not resolve fired at startup
/// even when the client was about to send its root. It waits until no root
/// is coming, so a client that sends one gets no warning and its root works.
#[test]
fn mcp_no_root_warning_waits_for_the_clients_roots() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let client = tempfile::tempdir().expect("create temp dir");
    std::fs::write(client.path().join("lib.rs"), "fn in_client_zq() {}\n").expect("write lib.rs");
    let run = run_without_a_root(
        tmp.path(),
        &[
            initialize(true),
            roots_answer(1, client.path()),
            call(2, "tilth_search", &json!({ "query": "in_client_zq" })),
        ],
    );
    let stderr = &run.stderr;
    assert!(
        !stderr.contains("cannot read the current directory"),
        "the client's root arrived, so nothing is missing: {stderr}"
    );
    let text = run.text(2);
    assert!(text.contains("lib.rs:1"), "{text}");
}

/// An explicit `--scope` the server cannot enter used to be ignored, so the
/// server answered for whatever directory it was launched in.
#[test]
fn mcp_refuses_a_scope_it_cannot_enter() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let Some(locked) = LockedDir::new(tmp.path()) else {
        return;
    };
    let scope = locked.path.to_str().expect("utf-8 temp path");
    let server = Server::at(tmp.path()).args(&["--scope", scope]).send(&[]);
    let Err((ended, stderr)) = Run::of(server) else {
        panic!("the scope was taken");
    };
    assert_eq!(ended.code(), Some(4), "stderr: {stderr}");
    assert!(
        stderr.contains(&format!("{scope} [permission denied]")),
        "the scope must be named as the cause, got: {stderr}"
    );
}

/// The directory an MCP server launched in `dir` searches: the package root
/// above it, if there is one.
#[expect(
    clippy::expect_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn search_dir(dir: &Path) -> PathBuf {
    let dir = canonical::path(dir).expect("resolve the launch directory");
    tilth_core::program::lang::package_root(&dir).map_or_else(|| dir.clone(), Path::to_path_buf)
}

/// A root from the client that the server cannot enter used to be ignored
/// without a word, leaving searches where they were. The warning names that
/// directory, which can be the package root rather than the launch directory.
/// Every tool result says so too, since stderr often goes unread, and one
/// process can answer many agents (#437): the same call gives the same
/// answer, whoever sends it first.
#[test]
fn mcp_warns_about_a_client_root_it_cannot_enter() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let Some(locked) = LockedDir::new(tmp.path()) else {
        return;
    };
    let list = |id| call(id, "tilth_list", &json!({ "patterns": ["*"] }));
    let session = [
        initialize(true),
        roots_answer(1, &locked.path),
        list(2),
        list(3),
    ];
    let run = Server::at(tmp.path()).run(&session);
    let stderr = &run.stderr;
    let kept = format!("the server's root is {}.", search_dir(tmp.path()).display());
    assert!(
        stderr.contains("cannot enter the client's root"),
        "the refused root must be reported, got: {stderr}"
    );
    assert!(
        stderr.contains(&kept),
        "the directory searches use must be named, got: {stderr}"
    );
    let first = run.text(2);
    assert!(
        first.starts_with("cannot enter the client's root") && first.contains(&kept),
        "a tool result must say it first, got: {first}"
    );
    let second = run.text(3);
    assert_eq!(first, second, "the same call gave another answer");

    // With no readable working directory, there is no directory to name.
    let run = run_without_a_root(tmp.path(), &session);
    let stderr = &run.stderr;
    assert!(
        stderr.contains("cannot enter the client's root")
            && stderr.contains("the server has no project root."),
        "the missing root must be named, got: {stderr}"
    );
}

/// The warning lasts as long as the client names a root the server cannot
/// enter. Once a newer roots answer names one it can, results stop saying it.
#[test]
fn mcp_stops_warning_when_the_client_names_a_root_it_can_enter() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let Some(locked) = LockedDir::new(tmp.path()) else {
        return;
    };
    let client = tempfile::tempdir().expect("create temp dir");
    std::fs::write(client.path().join("lib.rs"), "fn in_client_zq() {}\n").expect("write lib.rs");
    let search = |id| call(id, "tilth_search", &json!({ "query": "in_client_zq" }));
    let run = Server::at(tmp.path()).run(&[
        initialize(true),
        roots_answer(1, &locked.path),
        search(2),
        roots_changed(),
        roots_answer(2, client.path()),
        search(3),
    ]);
    let refused = run.text(2);
    assert!(
        refused.starts_with("cannot enter the client's root"),
        "{refused}"
    );
    let entered = run.text(3);
    assert!(
        !entered.contains("cannot enter the client's root") && entered.contains("lib.rs:1"),
        "{entered}"
    );
}

/// A roots/list answer that arrives after a tool ran used to be ignored,
/// because moving the process's working directory would have moved it under
/// a call still running. The root is a value each call copies now, so the
/// answer applies to every call after it. Here the call gives up waiting
/// for the answer at once, so it runs before the answer and says so.
#[test]
fn mcp_applies_a_roots_answer_that_arrives_after_a_tool_ran() {
    let launch = tempfile::tempdir().expect("create temp dir");
    let client = tempfile::tempdir().expect("create temp dir");
    std::fs::write(client.path().join("late.rs"), "fn late_root_zq() {}\n").expect("write late.rs");
    let search = |id| call(id, "tilth_search", &json!({ "query": "late_root_zq" }));
    let run = Server::at(launch.path()).roots_wait(0).run(&[
        initialize(true),
        search(2),
        roots_answer(1, client.path()),
        search(3),
    ]);
    let before = run.text(2);
    assert!(
        before.starts_with("the client has not answered roots/list")
            && before.contains("0 matches"),
        "before the answer, the launch directory is searched: {before}"
    );
    let after = run.text(3);
    assert!(
        after.contains("late.rs:1"),
        "after it, the client's root is: {after}"
    );
}

/// The hash anchor `tilth_read` gives the line `text` of `file`.
#[expect(
    clippy::expect_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn hash_anchor(file: &Path, text: &str) -> String {
    let dir = file.parent().expect("the file has a parent");
    let read = call(1, "tilth_read", &json!({ "path": file }));
    let server = Server::at(dir).args(&["--edit"]);
    server
        .run(&[initialize(false), read])
        .text(1)
        .lines()
        .find_map(|line| line.strip_suffix(&format!("|{text}")))
        .expect("the hashline of the line")
        .to_owned()
}

/// A write with neither `scope` nor `root` is contained in the server's
/// root. When the launch directory could not be read, the refusal blamed the
/// stand-in path "." instead of naming the cause: there is no root.
#[test]
fn write_names_an_unreadable_working_directory_as_the_refusal_cause() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let target = tmp.path().join("new.txt");
    let write = call(
        2,
        "tilth_write",
        &json!({
            "files": [{ "path": target, "mode": "overwrite", "content": "x\n" }],
        }),
    );
    let run = run_without_a_root(tmp.path(), &[initialize(false), write]);
    let text = run.text(2);
    assert!(
        text.contains("refusing write") && text.contains("the server has no project root"),
        "the refusal must name the missing root, got: {text}"
    );
    assert!(!target.exists(), "the write must be refused");
}

/// A relative `scope` with no `root` resolves against the server's root.
/// When the launch directory could not be read, the refusal blamed the scope
/// ("No such file or directory") instead of naming the cause: there is no
/// root.
#[test]
fn write_names_an_unreadable_working_directory_for_a_relative_scope() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let target = tmp.path().join("new.txt");
    let write = call(
        2,
        "tilth_write",
        &json!({
            "scope": "..",
            "files": [{ "path": target, "mode": "overwrite", "content": "x\n" }],
        }),
    );
    let run = run_without_a_root(tmp.path(), &[initialize(false), write]);
    let text = run.text(2);
    assert!(
        text.contains("refusing write") && text.contains("the server has no project root"),
        "the refusal must name the missing root, got: {text}"
    );
    assert!(!target.exists(), "the write must be refused");
}

/// The blast radius of an edit to a file outside any package searched the
/// server's working directory. When that could not be read, it searched the
/// stand-in path "." and reported no callers without a word. It searches the
/// call's scope now, which needs no working directory (#307).
///
/// The file must sit outside any package, but a package manifest in any
/// directory above the temp dir puts it inside one, and no fixture path can
/// rule that out. So the test looks for one first, and skips with the path
/// it found.
#[test]
fn edit_blast_radius_outside_a_package_searches_the_calls_scope() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let file = tmp.path().join("lib.rs");
    std::fs::write(&file, "fn old() {}\n").expect("write the file to edit");
    std::fs::write(tmp.path().join("user.rs"), "fn user() {\n    old();\n}\n")
        .expect("write the caller");
    let canonical = canonical::path(&file).expect("resolve the file to edit");
    if let Some(package) = tilth_core::program::lang::package_root(&canonical) {
        eprintln!(
            "skipped: {} holds a package manifest, so the file is not outside every package",
            package.display()
        );
        return;
    }
    let anchor = hash_anchor(&file, "fn old() {}");

    let edit = call(
        2,
        "tilth_write",
        &json!({
            "scope": tmp.path(),
            "files": [{
                "path": file,
                "edits": [{ "start": anchor, "content": "fn old(x: u32) {}" }],
            }],
        }),
    );
    let run = run_without_a_root(tmp.path(), &[initialize(false), edit]);
    let text = run.text(2);
    assert_eq!(
        std::fs::read_to_string(&file).expect("read the edited file"),
        "fn old(x: u32) {}\n",
        "the edit must apply, tool result: {text}"
    );
    assert!(
        text.contains("user.rs"),
        "the caller in the call's scope must be listed, tool result: {text}"
    );
}

/// A relative write without `root` lands under the server's root and is
/// checked there for a landing in another worktree. When the launch
/// directory could not be read, relative writes resolved against it anyway
/// and the check was skipped with a warning on stderr only. With no root at
/// all, a relative write has nowhere to land: it is refused in the tool
/// result, and the absolute writes of the batch go ahead.
#[test]
fn relative_writes_without_any_root_are_refused_in_the_result() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let files = tmp.path().join("files");
    std::fs::create_dir(&files).expect("create the files dir");
    std::fs::write(files.join("a.txt"), "old a\n").expect("write a.txt");
    std::fs::write(files.join("abs.txt"), "old abs\n").expect("write abs.txt");
    let anchor = hash_anchor(&files.join("a.txt"), "old a");
    let abs_anchor = hash_anchor(&files.join("abs.txt"), "old abs");
    let batch = call(
        2,
        "tilth_write",
        &json!({
            "scope": files,
            "files": [
                { "path": "../files/a.txt", "edits": [{ "start": anchor, "content": "new" }] },
                { "path": "../files/c.txt", "mode": "overwrite", "content": "new\n" },
                { "path": files.join("abs.txt"), "edits": [{ "start": abs_anchor, "content": "new" }] },
            ],
        }),
    );
    let run = run_without_a_root(tmp.path(), &[initialize(false), batch]);
    let stderr = &run.stderr;
    let text = run.text(2);
    assert_eq!(
        text.matches("the server has no project root").count(),
        2,
        "each relative path is refused with the cause, tool result: {text}"
    );
    assert_eq!(
        std::fs::read_to_string(files.join("a.txt")).expect("read a.txt"),
        "old a\n",
        "a refused edit writes nothing, tool result: {text}"
    );
    assert!(!files.join("c.txt").exists(), "tool result: {text}");
    assert_eq!(
        std::fs::read_to_string(files.join("abs.txt")).expect("read abs.txt"),
        "new\n",
        "the absolute edit must apply, tool result: {text}"
    );
    assert!(
        !stderr.contains("cross-worktree"),
        "nothing goes unchecked, so stderr has nothing to add: {stderr}"
    );
}

/// The cross-worktree check counted any relative hash-edit path that existed
/// on disk as written, so an edit that failed on a stale anchor still warned
/// that it had landed in another worktree.
#[test]
fn a_failed_relative_edit_gets_no_cross_worktree_warning() {
    const CROSSED: &str = "cross-worktree write";
    let tmp = tempfile::tempdir().expect("create temp dir");
    // A worktree nested in the launch directory's, so the relative path stays
    // inside the write scope, which defaults to the launch directory.
    let here = tmp.path().join("here");
    let there = here.join("there");
    for worktree in [&here, &there] {
        std::fs::create_dir_all(worktree.join(".git")).expect("create a worktree");
    }
    std::fs::write(there.join("target.txt"), "old target\n").expect("write target.txt");
    std::fs::write(there.join("abs.txt"), "old abs\n").expect("write abs.txt");
    // A package manifest above the temp dir would move the server there, away
    // from the directory the relative path is written for.
    let canonical = canonical::path(&here).expect("resolve the launch directory");
    if let Some(package) = tilth_core::program::lang::package_root(&canonical) {
        eprintln!(
            "skipped: {} holds a package manifest, so the server would not stay in the launch directory",
            package.display()
        );
        return;
    }
    let target_anchor = hash_anchor(&there.join("target.txt"), "old target");
    let abs_anchor = hash_anchor(&there.join("abs.txt"), "old abs");
    let relative = |anchor: &str| {
        json!({
            "path": "there/target.txt",
            "edits": [{ "start": anchor, "content": "new" }],
        })
    };
    let write = |entries: Vec<Value>| {
        let write = call(2, "tilth_write", &json!({ "files": entries }));
        let run = Server::at(&here)
            .args(&["--edit"])
            .run(&[initialize(false), write]);
        run.text(2).to_owned()
    };

    // The absolute edit lands; the relative one fails on a stale anchor.
    let text = write(vec![
        relative(&abs_anchor),
        json!({
            "path": there.join("abs.txt"),
            "edits": [{ "start": abs_anchor, "content": "new" }],
        }),
    ]);
    assert_eq!(
        std::fs::read_to_string(there.join("abs.txt")).expect("read abs.txt"),
        "new\n",
        "the absolute edit must apply, tool result: {text}"
    );
    assert!(
        text.contains("hash mismatch"),
        "the relative edit must fail on its anchor, tool result: {text}"
    );
    assert!(
        !text.contains(CROSSED),
        "a failed edit landed nowhere, tool result: {text}"
    );

    // The same relative edit with a fresh anchor lands, and is warned about.
    let text = write(vec![relative(&target_anchor)]);
    assert_eq!(
        std::fs::read_to_string(there.join("target.txt")).expect("read target.txt"),
        "new\n",
        "the edit must apply, tool result: {text}"
    );
    assert_eq!(
        text.matches(CROSSED).count(),
        1,
        "a landed edit in another worktree is warned about, tool result: {text}"
    );
}

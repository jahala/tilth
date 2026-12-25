//! How the MCP server finds its project root, and what its start-up
//! overview describes and where it goes, checked on the built binary.
//!
//! The server resolves its root once at startup, from `--scope` or the
//! directory it was launched in, and again when the client answers
//! roots/list. Each test launches the binary in a directory of its own, so
//! the launch directory is a child process's and never this process's. The
//! cases without any root are in `dropped_errors.rs`.

#![expect(
    clippy::disallowed_methods,
    reason = "by design: a test starts the binary, names paths to it and reads what it prints"
)]

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;
use tilth_core::program::{canonical, shown};

use serde_json::{Value, json};
/// What one server run printed: its responses.
struct Run {
    responses: Vec<Value>,
}

impl Run {
    /// What the server wrote, in order: the method of each request it sent,
    /// and the id of each answer.
    fn written(&self) -> Vec<String> {
        self.responses
            .iter()
            .map(|line| {
                line["method"]
                    .as_str()
                    .map_or_else(|| line["id"].to_string(), str::to_string)
            })
            .collect()
    }

    /// The text of the tool result with `id`.
    #[expect(
        clippy::expect_used,
        reason = "by design: a test helper, where a panic is the test failure"
    )]
    fn text(&self, id: u64) -> &str {
        self.result(id)["content"][0]["text"]
            .as_str()
            .expect("a tool result with this id")
    }

    /// The instructions the `initialize` answer (id 0) gave.
    #[expect(
        clippy::expect_used,
        reason = "by design: a test helper, where a panic is the test failure"
    )]
    fn instructions(&self) -> &str {
        self.result(0)["instructions"]
            .as_str()
            .expect("an initialize result")
    }

    /// The result of the response with `id`, or `null` when there is none.
    fn result(&self, id: u64) -> &Value {
        self.responses
            .iter()
            .find(|r| r["id"] == id)
            .map_or(&Value::Null, |r| &r["result"])
    }
}

/// Run `tilth --mcp <flags>` from `launch`, send it `messages`, and close its
/// stdin. The start-up overview is on only when `overview` is set. A call
/// held for the roots answer waits up to ten minutes, so on a loaded machine
/// it still sees the answer the messages hold.
fn serve(launch: &Path, flags: &[&str], overview: bool, messages: &[Value]) -> Run {
    serve_at_home(None, launch, flags, overview, messages)
}

/// [`serve`] for a user whose home folder is `home`, when it is given.
#[expect(
    clippy::expect_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn serve_at_home(
    home: Option<&Path>,
    launch: &Path,
    flags: &[&str],
    overview: bool,
    messages: &[Value],
) -> Run {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tilth"));
    if let Some(home) = home {
        // Unix reads the first, Windows the second.
        command.env("HOME", home).env("USERPROFILE", home);
    }
    command.env("TILTH_ROOTS_WAIT", "600");
    if overview {
        command.env_remove("TILTH_NO_OVERVIEW");
    } else {
        command.env("TILTH_NO_OVERVIEW", "1");
    }
    let mut child = command
        .arg("--mcp")
        .args(flags)
        .current_dir(launch)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start tilth");
    let mut stdin = child.stdin.take().expect("stdin");
    for message in messages {
        writeln!(stdin, "{message}").expect("write a message");
    }
    drop(stdin);
    let out = child.wait_with_output().expect("run tilth");
    assert!(out.status.success(), "tilth exited with {:?}", out.status);
    Run {
        responses: String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|line| serde_json::from_str(line).expect("a JSON-RPC line"))
            .collect(),
    }
}

fn initialize(roots: bool) -> Value {
    let capabilities = if roots {
        json!({ "roots": {} })
    } else {
        json!({})
    };
    json!({
        "jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": { "capabilities": capabilities },
    })
}

/// The client's answer to the server's `request`th roots/list request.
fn roots_answer(request: u64, root: &Path) -> Value {
    roots_answer_of(request, &[json!({ "uri": uri(root) })])
}

/// [`roots_answer`] with every root as the client sends it.
fn roots_answer_of(request: u64, roots: &[Value]) -> Value {
    json!({
        "jsonrpc": "2.0", "id": format!("tilth_roots_{request}"),
        "result": { "roots": roots },
    })
}

fn uri(dir: &Path) -> String {
    format!("file://{}", dir.to_string_lossy())
}

fn roots_changed() -> Value {
    json!({ "jsonrpc": "2.0", "method": "notifications/roots/list_changed" })
}

/// The notification that ends the client's side of the handshake.
fn initialized() -> Value {
    json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })
}

fn call(id: u64, tool: &str, arguments: &Value) -> Value {
    json!({
        "jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": { "name": tool, "arguments": arguments },
    })
}

/// A directory holding one source file that defines `name`.
#[expect(
    clippy::unwrap_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn defining(name: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("lib.rs"), format!("fn {name}() {{}}\n")).unwrap();
    dir
}

/// A server launched in one directory, whose client names another as its
/// root, answers for the client's root: a search with no scope, and a
/// relative write with no `root`.
#[test]
fn the_clients_root_replaces_the_launch_directory() {
    let launch = defining("in_launch_zq");
    let client = defining("in_client_zq");
    let run = serve(
        launch.path(),
        &["--edit"],
        false,
        &[
            initialize(true),
            roots_answer(1, client.path()),
            call(1, "tilth_search", &json!({ "query": "in_client_zq" })),
            call(2, "tilth_search", &json!({ "query": "in_launch_zq" })),
            call(
                3,
                "tilth_write",
                &json!({ "files": [{ "path": "new.txt", "mode": "overwrite", "content": "x\n" }] }),
            ),
        ],
    );
    assert!(run.text(1).contains("lib.rs:1"), "{}", run.text(1));
    assert!(run.text(2).contains("0 matches"), "{}", run.text(2));
    assert!(run.text(3).contains("created"), "{}", run.text(3));
    assert!(client.path().join("new.txt").exists());
    assert!(!launch.path().join("new.txt").exists());
}

/// `--scope` outranks the client's roots.
#[test]
fn an_explicit_scope_outranks_the_clients_root() {
    let launch = tempfile::tempdir().unwrap();
    let scope = defining("in_scope_zq");
    let client = defining("in_client_zq");
    let run = serve(
        launch.path(),
        &["--scope", scope.path().to_str().unwrap()],
        false,
        &[
            initialize(true),
            roots_answer(1, client.path()),
            call(1, "tilth_search", &json!({ "query": "in_scope_zq" })),
        ],
    );
    assert!(run.text(1).contains("lib.rs:1"), "{}", run.text(1));
}

/// Every root the client offers and the server cannot use is named on each
/// result, whatever kept it out: a remote address, a path that is not there,
/// a file, an entry without an address (#530). The server's own root answers.
#[test]
fn every_client_root_the_server_cannot_enter_is_named_on_each_result() {
    let launch = defining("in_launch_zq");
    let gone = launch.path().join("gone");
    let file = launch.path().join("lib.rs");
    let search = json!({ "query": "in_launch_zq" });
    let run = serve(
        launch.path(),
        &[],
        false,
        &[
            initialize(true),
            roots_answer_of(
                1,
                &[
                    json!({ "uri": "remote://build-box/srv/app" }),
                    json!({ "uri": uri(&gone) }),
                    json!({ "uri": uri(&file) }),
                    json!({ "name": "unaddressed" }),
                ],
            ),
            call(1, "tilth_search", &search),
            call(2, "tilth_search", &search),
        ],
    );
    let (note, answer) = run.text(1).split_once("\n\n").unwrap();
    for root in [
        "remote://build-box/srv/app: ",
        &format!("{}: ", shown::path(&gone)),
        &format!("{}: ", shown::path(&file)),
        "unaddressed",
    ] {
        assert!(note.contains(root), "{root} is not named: {note}");
    }
    assert!(answer.contains("lib.rs:1"), "{answer}");
    assert_eq!(run.text(1), run.text(2));
}

/// A client with no folder open offers no root, which is no fault.
#[test]
fn a_client_with_no_roots_gets_no_note() {
    let launch = defining("in_launch_zq");
    let run = serve(
        launch.path(),
        &[],
        false,
        &[
            initialize(true),
            roots_answer_of(1, &[]),
            call(1, "tilth_search", &json!({ "query": "in_launch_zq" })),
        ],
    );
    assert!(run.text(1).starts_with("# Search"), "{}", run.text(1));
}

/// The first root the server can use becomes its root. Each result names the
/// one before it that is not there (#530), and not the one after it: a second
/// project is no fault.
#[test]
fn the_first_usable_root_is_taken_and_only_an_unusable_one_is_named() {
    let launch = tempfile::tempdir().unwrap();
    let gone = launch.path().join("gone");
    let taken = defining("in_taken_zq");
    let second = defining("in_second_zq");
    let run = serve(
        launch.path(),
        &[],
        false,
        &[
            initialize(true),
            roots_answer_of(
                1,
                &[&gone, taken.path(), second.path()].map(|root| json!({ "uri": uri(root) })),
            ),
            call(1, "tilth_search", &json!({ "query": "in_taken_zq" })),
        ],
    );
    let (note, answer) = run.text(1).split_once("\n\n").unwrap();
    assert!(
        note.contains(&format!("{}: ", shown::path(&gone))),
        "{note}"
    );
    assert!(
        !note.contains(&shown::path(second.path()).to_string()),
        "{note}"
    );
    assert!(answer.contains("lib.rs:1"), "{answer}");
}

/// The home folder holds every project, so a server started there, or whose
/// client offers it, looks through it only for a call that names it (#530).
#[test]
fn the_home_folder_is_searched_only_when_a_call_names_it() {
    let home = defining("in_home_zq");
    let project = defining("in_project_zq");
    let at_home = |roots: &[&Path], calls: &[Value]| {
        let roots: Vec<Value> = roots
            .iter()
            .map(|root| json!({ "uri": uri(root) }))
            .collect();
        let messages = [&[initialize(true), roots_answer_of(1, &roots)], calls].concat();
        serve_at_home(Some(home.path()), home.path(), &[], false, &messages)
    };
    let search = json!({ "query": "in_home_zq" });
    let named = json!({ "query": "in_home_zq", "root": home.path() });
    for roots in [&[][..], &[home.path()]] {
        let run = at_home(
            roots,
            &[
                call(1, "tilth_search", &search),
                call(2, "tilth_search", &named),
            ],
        );
        assert_eq!(run.result(1)["isError"], true, "{}", run.text(1));
        assert!(run.text(1).contains("the home folder"), "{}", run.text(1));
        assert!(run.text(1).contains("\"root\""), "{}", run.text(1));
        assert!(run.text(2).contains("lib.rs:1"), "{}", run.text(2));
    }

    // Beside a project, the home folder is not the root to take.
    let run = at_home(
        &[home.path(), project.path()],
        &[call(
            1,
            "tilth_search",
            &json!({ "query": "in_project_zq" }),
        )],
    );
    assert!(run.text(1).starts_with("# Search"), "{}", run.text(1));
    assert!(run.text(1).contains("lib.rs:1"), "{}", run.text(1));
}

/// `--scope` names the folder, so the home folder is searched as asked.
#[test]
fn an_explicit_scope_may_be_the_home_folder() {
    let home = defining("in_home_zq");
    let run = serve_at_home(
        Some(home.path()),
        home.path(),
        &["--scope", home.path().to_str().unwrap()],
        false,
        &[
            initialize(false),
            call(1, "tilth_search", &json!({ "query": "in_home_zq" })),
        ],
    );
    assert!(run.text(1).contains("lib.rs:1"), "{}", run.text(1));
}

/// A manifest in the home folder does not make the home folder the root of
/// a server started below it.
#[test]
fn a_manifest_at_home_does_not_make_home_the_root() {
    let home = defining("in_home_zq");
    std::fs::write(home.path().join("package.json"), "{}").unwrap();
    let launch = home.path().join("work");
    std::fs::create_dir(&launch).unwrap();
    std::fs::write(launch.join("work.rs"), "fn in_work_zq() {}\n").unwrap();
    let run = serve_at_home(
        Some(home.path()),
        &launch,
        &[],
        false,
        &[
            initialize(false),
            call(1, "tilth_search", &json!({ "query": "in_work_zq" })),
            call(2, "tilth_search", &json!({ "query": "in_home_zq" })),
        ],
    );
    assert!(run.text(1).contains("work.rs:1"), "{}", run.text(1));
    assert!(run.text(2).contains("0 matches"), "{}", run.text(2));
}

// -- The start-up overview (#384, #437) ---------------------------------------

/// How every overview starts.
const OVERVIEW: &str = "[tilth] ";

/// A Python project: a manifest and one Python file, so its overview reads
/// "Python project" where a `defining` directory's would read "Rust
/// project".
#[expect(
    clippy::unwrap_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn python_project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("pyproject.toml"),
        "[project]\nname = \"demo\"\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("main.py"), "def main():\n    pass\n").unwrap();
    dir
}

/// Whether `instructions` open with the overview of the `lang` project in
/// `dir`. The directory is compared by what it resolves to, since the
/// server may name it by another path to the same place.
fn opens_with_overview_of(instructions: &str, lang: &str, dir: &Path) -> bool {
    instructions
        .strip_prefix(&format!("[tilth] {lang} project in "))
        .and_then(|rest| rest.split_once(" — "))
        .is_some_and(|(named, _)| {
            canonical::path(Path::new(named)).ok() == canonical::path(dir).ok()
        })
}

/// One process can answer many agents, so the overview cannot ride on the
/// next tool result: only the agent that sent it would see it (#437). The
/// instructions, which every agent of the session gets, open with the
/// overview of the project the server was launched in, naming it. The
/// client's root still decides what the tools answer for, and the same call
/// gives the same answer each time, with no overview in it.
#[test]
fn with_client_roots_the_overview_is_in_the_instructions_only() {
    let launch = python_project();
    let client = defining("in_client_zq");
    let search = json!({ "query": "in_client_zq" });
    let run = serve(
        launch.path(),
        &[],
        true,
        &[
            initialize(true),
            roots_answer(1, client.path()),
            call(1, "tilth_search", &search),
            call(2, "tilth_search", &search),
        ],
    );
    assert!(
        opens_with_overview_of(run.instructions(), "Python", launch.path()),
        "{}",
        run.instructions()
    );
    assert!(run.text(1).contains("lib.rs:1"), "{}", run.text(1));
    assert!(!run.text(1).contains(OVERVIEW), "{}", run.text(1));
    assert_eq!(
        run.text(1),
        run.text(2),
        "the same call gave another answer"
    );
}

/// A call sent before the roots answer waits for it and answers for the
/// client's root, just as the same call sent after it does.
#[test]
fn a_call_before_the_roots_answer_waits_for_it() {
    let launch = python_project();
    let client = defining("in_client_zq");
    let search = json!({ "query": "in_client_zq" });
    let run = serve(
        launch.path(),
        &[],
        true,
        &[
            initialize(true),
            call(1, "tilth_search", &search),
            roots_answer(1, client.path()),
            call(2, "tilth_search", &search),
        ],
    );
    assert!(run.text(1).contains("lib.rs:1"), "{}", run.text(1));
    assert!(!run.text(1).contains(OVERVIEW), "{}", run.text(1));
    assert_eq!(
        run.text(1),
        run.text(2),
        "the same call gave another answer"
    );
}

/// A server started outside any project (no `.git` and no manifest at or
/// above it, as when a host starts it in `/` or the home folder) has no
/// project to describe, so there is no overview, whether or not the client
/// names a root.
#[test]
fn outside_any_project_there_is_no_overview() {
    let launch = defining("in_launch_zq");
    let client = python_project();
    for roots in [false, true] {
        let mut messages = vec![initialize(roots)];
        if roots {
            messages.push(roots_answer(1, client.path()));
        }
        messages.push(call(1, "tilth_search", &json!({ "query": "main" })));
        let run = serve(launch.path(), &[], true, &messages);
        assert!(
            !run.instructions().contains(OVERVIEW),
            "roots: {roots}: {}",
            run.instructions()
        );
        assert!(
            !run.text(1).contains(OVERVIEW),
            "roots: {roots}: {}",
            run.text(1)
        );
    }
}

/// Whether `text` opens by saying that the client has not answered
/// roots/list, and that the call used `dir` instead. Only the last component
/// of `dir` is compared, since Windows may name the rest another way.
#[expect(
    clippy::expect_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn says_it_used(text: &str, dir: &Path) -> bool {
    let name = dir
        .file_name()
        .expect("a named directory")
        .to_string_lossy();
    text.strip_prefix("the client has not answered roots/list, so this call used ")
        .and_then(|rest| rest.lines().next())
        .and_then(|used| used.strip_suffix('.'))
        .is_some_and(|used| used.ends_with(&*name))
}

/// A server whose client sends one message at a time and reads each
/// response as it comes, so the test decides when the client answers.
struct Live {
    child: Child,
    stdin: ChildStdin,
    lines: mpsc::Receiver<Value>,
}

impl Live {
    /// Start `tilth --mcp` in `launch`, with calls waiting `roots_wait`
    /// seconds for the roots answer.
    #[expect(
        clippy::expect_used,
        reason = "by design: a test helper, where a panic is the test failure"
    )]
    fn start(launch: &Path, roots_wait: u64) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_tilth"))
            .env("TILTH_NO_OVERVIEW", "1")
            .env("TILTH_ROOTS_WAIT", roots_wait.to_string())
            .arg("--mcp")
            .current_dir(launch)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start tilth");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let line = line.expect("a line from tilth");
                let value = serde_json::from_str(&line).expect("a JSON-RPC line");
                if tx.send(value).is_err() {
                    return;
                }
            }
        });
        Self {
            child,
            stdin,
            lines,
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "by design: a test helper, where a panic is the test failure"
    )]
    fn send(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").expect("write a message");
    }

    /// The next line the server writes whose `id` is `id`. The limit only
    /// catches a server that hangs.
    #[expect(
        clippy::expect_used,
        reason = "by design: a test helper, where a panic is the test failure"
    )]
    fn next(&self, id: &Value) -> Value {
        loop {
            let line = self
                .lines
                .recv_timeout(Duration::from_secs(120))
                .expect("the server answers");
            if &line["id"] == id {
                return line;
            }
        }
    }

    /// The text of the next tool result with `id`.
    fn text(&self, id: u64) -> String {
        self.next(&id.into())["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    #[expect(
        clippy::expect_used,
        reason = "by design: a test helper, where a panic is the test failure"
    )]
    fn close(mut self) {
        drop(self.stdin);
        let status = self.child.wait().expect("run tilth");
        assert!(status.success(), "tilth exited with {status:?}");
    }
}

/// A client that never answers roots/list still gets its call answered,
/// once the wait passed in runs out. The result says which directory it
/// used and why.
#[test]
fn a_call_whose_roots_answer_never_comes_is_answered_at_the_deadline() {
    let launch = defining("in_launch_zq");
    let mut server = Live::start(launch.path(), 1);
    server.send(&initialize(true));
    server.next(&0.into());
    server.send(&initialized());
    server.next(&"tilth_roots_1".into());
    server.send(&call(
        1,
        "tilth_search",
        &json!({ "query": "in_launch_zq" }),
    ));
    let text = server.text(1);
    assert!(
        says_it_used(&text, launch.path()) && text.contains("lib.rs:1"),
        "{text}"
    );
    server.close();
}

/// A client that closes its input before it answers roots/list still gets
/// the calls it sent answered, each saying the directory it used.
#[test]
fn calls_held_for_the_roots_answer_are_answered_when_the_input_ends() {
    let launch = defining("in_launch_zq");
    let search = json!({ "query": "in_launch_zq" });
    let run = serve(
        launch.path(),
        &[],
        false,
        &[
            initialize(true),
            call(1, "tilth_search", &search),
            call(2, "tilth_search", &search),
        ],
    );
    for id in [1, 2] {
        assert!(
            says_it_used(run.text(id), launch.path()) && run.text(id).contains("lib.rs:1"),
            "{}",
            run.text(id)
        );
    }
}

/// When the client says its roots changed, the server asks again, and later
/// calls answer for the root of the newest answer. An answer to an older
/// request that arrives after it changes nothing.
#[test]
fn a_roots_change_is_asked_for_and_later_calls_use_the_new_root() {
    let launch = tempfile::tempdir().unwrap();
    let first = defining("in_first_zq");
    let stale = defining("in_stale_zq");
    let newest = defining("in_newest_zq");
    let run = serve(
        launch.path(),
        &[],
        false,
        &[
            initialize(true),
            roots_answer(1, first.path()),
            call(1, "tilth_search", &json!({ "query": "in_first_zq" })),
            roots_changed(),
            roots_changed(),
            roots_answer(3, newest.path()),
            roots_answer(2, stale.path()),
            call(2, "tilth_search", &json!({ "query": "in_newest_zq" })),
            call(3, "tilth_search", &json!({ "query": "in_stale_zq" })),
        ],
    );
    let asked: Vec<&str> = run
        .responses
        .iter()
        .filter(|line| line["method"] == "roots/list")
        .filter_map(|line| line["id"].as_str())
        .collect();
    assert_eq!(asked, ["tilth_roots_1", "tilth_roots_2", "tilth_roots_3"]);
    assert!(run.text(1).contains("lib.rs:1"), "{}", run.text(1));
    assert!(run.text(2).contains("lib.rs:1"), "{}", run.text(2));
    assert!(run.text(3).contains("0 matches"), "{}", run.text(3));
}

// -- When the server asks for the client's roots (#452) -----------------------

/// The lifecycle lets a server send no request but pings and logging before
/// the client's `notifications/initialized`. So the `initialize` answer is
/// all the server writes until the client sends something more, and the
/// roots request follows that notification.
#[test]
fn roots_are_asked_for_once_the_client_is_initialized() {
    let launch = tempfile::tempdir().unwrap();
    let handshake = serve(launch.path(), &[], false, &[initialize(true)]);
    assert_eq!(handshake.written(), ["0"]);
    let run = serve(
        launch.path(),
        &[],
        false,
        &[initialize(true), initialized()],
    );
    assert_eq!(run.written(), ["0", "roots/list"]);
}

/// A client that leaves out `notifications/initialized` and calls a tool at
/// once is still asked for its roots before the call is handled. The call
/// waits for the answer and answers for the client's root.
#[test]
fn a_call_straight_after_initialize_is_asked_for_roots_and_waits_for_them() {
    let launch = defining("in_launch_zq");
    let client = defining("in_client_zq");
    let mut server = Live::start(launch.path(), 600);
    server.send(&initialize(true));
    server.next(&0.into());
    server.send(&call(
        1,
        "tilth_search",
        &json!({ "query": "in_client_zq" }),
    ));
    server.next(&"tilth_roots_1".into());
    server.send(&roots_answer(1, client.path()));
    let text = server.text(1);
    assert!(
        text.contains("lib.rs:1") && !text.starts_with("the client has not answered"),
        "{text}"
    );
    server.close();
}

/// A client without the roots capability is never asked for them, not even
/// when it says its roots changed.
#[test]
fn a_client_without_roots_is_never_asked_for_them() {
    let launch = defining("in_launch_zq");
    let search = json!({ "query": "in_launch_zq" });
    let run = serve(
        launch.path(),
        &[],
        false,
        &[
            initialize(false),
            initialized(),
            call(1, "tilth_search", &search),
            roots_changed(),
            call(2, "tilth_search", &search),
        ],
    );
    assert_eq!(run.written(), ["0", "1", "2"]);
}

/// A second `initialize` starts the handshake again, so it is not the
/// message after the first one's answer: the roots request waits for the
/// message after the newest answer, and goes out once. A client that names
/// its roots only in the second `initialize` is asked the same way.
#[test]
fn a_second_initialize_moves_the_roots_request_after_its_answer() {
    let launch = tempfile::tempdir().unwrap();
    let mut again = initialize(true);
    again["id"] = 5.into();
    for first in [initialize(true), initialize(false)] {
        let run = serve(
            launch.path(),
            &[],
            false,
            &[first, again.clone(), initialized()],
        );
        assert_eq!(run.written(), ["0", "5", "roots/list"]);
    }
}

/// `--scope` names the project, so the overview describes it, wherever
/// the server was launched, and no tool result repeats it.
#[test]
fn with_a_scope_the_overview_describes_the_scope() {
    let launch = python_project();
    let scope = defining("in_scope_zq");
    let run = serve(
        launch.path(),
        &["--scope", scope.path().to_str().unwrap()],
        true,
        &[
            initialize(true),
            call(1, "tilth_search", &json!({ "query": "in_scope_zq" })),
        ],
    );
    assert!(
        opens_with_overview_of(run.instructions(), "Rust", scope.path()),
        "{}",
        run.instructions()
    );
    assert!(!run.text(1).contains(OVERVIEW), "{}", run.text(1));
}

/// A client without roots leaves the launch project as the root, so the
/// overview describes it in the instructions and no tool result repeats it.
#[test]
fn without_client_roots_the_overview_stays_in_the_instructions() {
    let launch = python_project();
    let run = serve(
        launch.path(),
        &[],
        true,
        &[
            initialize(false),
            call(1, "tilth_search", &json!({ "query": "main" })),
        ],
    );
    assert!(
        opens_with_overview_of(run.instructions(), "Python", launch.path()),
        "{}",
        run.instructions()
    );
    assert!(!run.text(1).contains(OVERVIEW), "{}", run.text(1));
}

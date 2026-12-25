//! The server as its client meets it: the built binary, the messages it is
//! sent, and what it answered.

#![expect(
    clippy::disallowed_methods,
    reason = "by design: a test starts the binary and reads what it prints"
)]

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};

/// `tilth --mcp`, about to start. It gives no start-up overview, and a call
/// held for the roots answer waits up to ten minutes, so on a loaded machine
/// it still sees the answer its messages hold.
pub struct Server(Command);

impl Server {
    /// A server started in `launch`.
    pub fn at(launch: &Path) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tilth"));
        command.current_dir(launch);
        Self::of(command)
    }

    /// The server that `command`, which starts tilth, starts.
    pub fn of(mut command: Command) -> Self {
        command
            .arg("--mcp")
            .env("TILTH_NO_OVERVIEW", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Self(command).roots_wait(600)
    }

    /// Started with `args` after `--mcp`.
    pub fn args(mut self, args: &[&str]) -> Self {
        self.0.args(args);
        self
    }

    /// Its instructions open with the start-up overview.
    pub fn with_overview(mut self) -> Self {
        self.0.env_remove("TILTH_NO_OVERVIEW");
        self
    }

    /// Started by a user whose home folder is `home`.
    pub fn at_home(mut self, home: &Path) -> Self {
        // Unix reads the first, Windows the second.
        self.0.env("HOME", home).env("USERPROFILE", home);
        self
    }

    /// A call waits up to `seconds` for the client's roots.
    pub fn roots_wait(mut self, seconds: u64) -> Self {
        self.0.env("TILTH_ROOTS_WAIT", seconds.to_string());
        self
    }

    #[expect(
        clippy::expect_used,
        reason = "by design: a test helper, where a panic is the test failure"
    )]
    fn spawn(mut self) -> Child {
        self.0.spawn().expect("start tilth")
    }

    /// The server started and sent `messages`, its input closed after them.
    #[expect(
        clippy::expect_used,
        reason = "by design: a test helper, where a panic is the test failure"
    )]
    pub fn send(self, messages: &[Value]) -> Child {
        let mut server = self.spawn();
        let mut stdin = server.stdin.take().expect("stdin");
        for message in messages {
            // A server that died early has closed the pipe. How it ended
            // says that more clearly than a failed write would.
            if writeln!(stdin, "{message}").is_err() {
                break;
            }
        }
        server
    }

    /// What the server wrote when sent `messages` and no more. It must end
    /// well.
    pub fn run(self, messages: &[Value]) -> Run {
        Run::of(self.send(messages)).unwrap_or_else(|(ended, stderr)| {
            panic!("the server ended with {ended}: {stderr}");
        })
    }

    /// The server started, for a client that sends one message at a time.
    #[expect(
        clippy::expect_used,
        reason = "by design: a test helper, where a panic is the test failure"
    )]
    pub fn live(mut self) -> Live {
        // Nothing reads it, so it must not fill a pipe.
        self.0.stderr(Stdio::null());
        let mut server = self.spawn();
        let stdin = server.stdin.take().expect("stdin");
        let stdout = server.stdout.take().expect("stdout");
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
        Live {
            server,
            stdin,
            lines,
        }
    }
}

/// What a server that ended well wrote.
pub struct Run {
    /// Its requests and its answers, in order.
    pub lines: Vec<Value>,
    pub stderr: String,
}

impl Run {
    /// What `server` writes until it ends, or how it ended and its stderr
    /// where it did not end well.
    #[expect(
        clippy::expect_used,
        reason = "by design: a test helper, where a panic is the test failure"
    )]
    pub fn of(server: Child) -> Result<Self, (ExitStatus, String)> {
        let out = server.wait_with_output().expect("run tilth");
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        if !out.status.success() {
            return Err((out.status, stderr));
        }
        let lines = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|line| serde_json::from_str(line).expect("a JSON-RPC line"))
            .collect();
        Ok(Self { lines, stderr })
    }

    /// The method of each request the server sent and the id of each answer,
    /// in order.
    pub fn written(&self) -> Vec<String> {
        self.lines
            .iter()
            .map(|line| {
                line["method"]
                    .as_str()
                    .map_or_else(|| line["id"].to_string(), str::to_string)
            })
            .collect()
    }

    /// The result of the answer with `id`.
    pub fn result(&self, id: u64) -> &Value {
        let answer = self.lines.iter().find(|line| line["id"] == id);
        answer.map_or_else(
            || panic!("no answer {id}: {:?}\n{}", self.lines, self.stderr),
            |answer| &answer["result"],
        )
    }

    /// The text of the tool result with `id`.
    #[expect(
        clippy::expect_used,
        reason = "by design: a test helper, where a panic is the test failure"
    )]
    pub fn text(&self, id: u64) -> &str {
        let text = &self.result(id)["content"][0]["text"];
        text.as_str().expect("the text of a tool result")
    }

    /// The instructions of the answer to [`initialize`].
    #[expect(
        clippy::expect_used,
        reason = "by design: a test helper, where a panic is the test failure"
    )]
    pub fn instructions(&self) -> &str {
        let instructions = &self.result(0)["instructions"];
        instructions.as_str().expect("the server's instructions")
    }
}

/// A server whose client sends one message at a time and reads each answer
/// as it comes, so the test decides when the client answers.
pub struct Live {
    server: Child,
    stdin: ChildStdin,
    lines: mpsc::Receiver<Value>,
}

impl Live {
    pub fn send(&mut self, message: &Value) {
        self.send_line(message.to_string().as_bytes());
    }

    /// Send `line` as it is, a message or not.
    #[expect(
        clippy::expect_used,
        reason = "by design: a test helper, where a panic is the test failure"
    )]
    pub fn send_line(&mut self, line: &[u8]) {
        self.stdin.write_all(line).expect("write a line");
        self.stdin.write_all(b"\n").expect("end the line");
    }

    /// The next line the server writes. The limit only catches a server that
    /// hangs.
    #[expect(
        clippy::expect_used,
        reason = "by design: a test helper, where a panic is the test failure"
    )]
    pub fn next_line(&self) -> Value {
        self.lines
            .recv_timeout(Duration::from_secs(120))
            .expect("the server answers")
    }

    /// The next line the server writes whose `id` is `id`.
    pub fn next(&self, id: &Value) -> Value {
        loop {
            let line = self.next_line();
            if &line["id"] == id {
                return line;
            }
        }
    }

    /// The text of the next tool result with `id`.
    pub fn text(&self, id: u64) -> String {
        self.next(&id.into())["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    #[expect(
        clippy::expect_used,
        reason = "by design: a test helper, where a panic is the test failure"
    )]
    pub fn close(mut self) {
        drop(self.stdin);
        let status = self.server.wait().expect("run tilth");
        assert!(status.success(), "tilth exited with {status:?}");
    }
}

/// Request `id` for `method`.
pub fn request(id: u64, method: &str, params: &Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

/// The first request of a client, which can name its roots when `roots` is
/// set. Its id is 0.
pub fn initialize(roots: bool) -> Value {
    let capabilities = if roots {
        json!({ "roots": {} })
    } else {
        json!({})
    };
    request(0, "initialize", &json!({ "capabilities": capabilities }))
}

/// Request `id`, a call of `tool`.
pub fn call(id: u64, tool: &str, arguments: &Value) -> Value {
    let params = json!({ "name": tool, "arguments": arguments });
    request(id, "tools/call", &params)
}

/// The client's answer to the server's `request`th roots/list request.
pub fn roots_answer(request: u64, root: &Path) -> Value {
    roots_answer_of(request, &[json!({ "uri": uri(root) })])
}

/// [`roots_answer`] with every root as the client sends it.
pub fn roots_answer_of(request: u64, roots: &[Value]) -> Value {
    json!({
        "jsonrpc": "2.0", "id": format!("tilth_roots_{request}"),
        "result": { "roots": roots },
    })
}

/// How a client names the folder `dir`.
pub fn uri(dir: &Path) -> String {
    format!("file://{}", dir.to_string_lossy())
}

/// The client's word that its roots changed.
pub fn roots_changed() -> Value {
    json!({ "jsonrpc": "2.0", "method": "notifications/roots/list_changed" })
}

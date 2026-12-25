//! One client's session: the messages it sends, in order, and the state the
//! server keeps between them.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{Value, json};
use tilth_core::program::{canonical, shown};

use super::calls::{Services, call};
use super::instructions;
use super::message::{Request, Response, write_line};
use super::roots::{RootsRequests, launch_root, offered_roots, readable_dir};
use super::tools::tool_definitions;
use crate::config::Config;
use crate::scope::{ServerRoot, home, in_a_checkout};
use crate::{diag, overview};

/// One MCP connection: what the server holds between the messages it reads.
pub(super) struct Connection<W> {
    services: Services,
    out: W,
    /// Why the server has no root of its own, when it has none.
    no_root: Option<io::Error>,
    scope_is_explicit: bool,
    /// Whether the client names the root: it has the roots capability, and
    /// no `--scope` outranks it.
    client_roots: bool,
    roots: RootsRequests,
    /// Tool calls waiting for the answer to the newest roots request, in the
    /// order they arrived.
    held: Vec<Request>,
    /// The directory the start-up overview describes, or `None` when the
    /// server was launched outside any project.
    described: Option<PathBuf>,
    /// The user's home folder, canonical.
    home: Option<PathBuf>,
    /// The client's roots that the server cannot read, and why, while it
    /// offers any.
    refused_roots: Option<String>,
}

impl<W: Write> Connection<W> {
    /// A connection that writes to `out`, before its first message.
    ///
    /// The project root is resolved here, once: an explicit `scope`
    /// (`--scope`), else the package around `launch_dir`, else `launch_dir`
    /// itself. A client that supports MCP roots replaces it with its first
    /// usable root, unless `scope` was given. This fixes MCP hosts that launch
    /// tilth with cwd=/ (e.g., Codex). A scope the server cannot read is an
    /// error; a launch directory it cannot read leaves it without a root.
    pub(super) fn new(
        config: Config,
        edit_mode: bool,
        scope: Option<PathBuf>,
        launch_dir: io::Result<PathBuf>,
        out: W,
    ) -> io::Result<Self> {
        let scope_is_explicit = scope.is_some();
        let home = home();
        let (root, no_root) = match (scope, launch_dir) {
            (Some(scope), _) => {
                let dir = readable_dir(&scope).map_err(|e| {
                    let message = format!("cannot enter scope {}: {e}", shown::path(&scope));
                    io::Error::new(e.kind(), message)
                })?;
                (Some(ServerRoot::named(dir)), None)
            }
            (None, Ok(dir)) => (Some(launch_root(dir, home.as_deref())), None),
            (None, Err(e)) => (None, Some(e)),
        };
        // An overview of `/` or the home folder describes no project.
        let is_project =
            |dir: &Path| canonical::path(dir).is_ok_and(|dir| in_a_checkout(&dir, home.as_deref()));
        let described = root
            .as_ref()
            .map(ServerRoot::dir)
            .filter(|dir| scope_is_explicit || is_project(dir))
            .map(Path::to_path_buf);
        Ok(Self {
            roots: RootsRequests::new(config.roots_wait),
            services: Services::new(config, edit_mode, root),
            out,
            no_root,
            scope_is_explicit,
            client_roots: false,
            held: Vec::new(),
            described,
            home,
            refused_roots: None,
        })
    }

    /// When the held tool calls stop waiting for the roots answer, or `None`
    /// when no call waits or the wait has no end.
    pub(super) fn held_until(&self) -> Option<Instant> {
        self.roots.deadline().filter(|_| !self.held.is_empty())
    }

    /// Act on one line from the client.
    pub(super) fn read(&mut self, line: &[u8]) -> io::Result<()> {
        // A line that ends as on Windows still holds its carriage return.
        if line.trim_ascii().is_empty() {
            return Ok(());
        }
        let msg: Value = match serde_json::from_slice(line) {
            Ok(msg) => msg,
            Err(e) => return self.send(&Response::unreadable(&e)),
        };
        let method = msg.get("method").and_then(Value::as_str);
        // A roots request owed since an `initialize` answer goes out at the
        // client's next message: the lifecycle lets the server ask once the
        // client is initialized, and a client that skips saying so is asked
        // before its message is handled. A second `initialize` is not that
        // message; the request waits for the one after its answer.
        if method != Some("initialize") {
            self.roots.send_owed(&mut self.out)?;
        }
        if self.roots.is_answer(&msg) {
            return self.take_roots_answer(&msg);
        }
        // Without a method it is a response the server is not waiting for:
        // one to an older roots request, or one it never asked for.
        let Some(method) = method else {
            return Ok(());
        };
        let Some(id) = msg.get("id").cloned() else {
            return self.notified(method);
        };
        let req = Request {
            id,
            method: method.to_string(),
            params: msg.get("params").cloned().unwrap_or(Value::Null),
        };
        match method {
            "initialize" => self.initialize(req),
            "tools/call" if self.roots.waiting(Instant::now()) => {
                self.held.push(req);
                Ok(())
            }
            "tools/call" => {
                self.answer_held()?;
                self.answer_call(req)
            }
            "tools/list" => {
                let tools = json!({ "tools": tool_definitions(self.services.edit_mode) });
                self.send(&Response::result(req.id, tools))
            }
            "ping" => self.send(&Response::result(req.id, json!({}))),
            _ => self.send(&Response::unknown_method(&req)),
        }
    }

    /// Answer `initialize`. A client that names the root is asked for it at
    /// its next message.
    fn initialize(&mut self, req: Request) -> io::Result<()> {
        let asks = !self.client_roots
            && !self.scope_is_explicit
            && req.params["capabilities"].get("roots").is_some();
        self.client_roots |= asks;
        let about = json!({
            "protocolVersion": "2024-11-05",
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "tilth", "version": env!("CARGO_PKG_VERSION") },
            "instructions": instructions(self.services.edit_mode, self.overview().as_deref()),
        });
        self.send(&Response::result(req.id, about))?;
        if asks {
            self.roots.owe();
        } else if !self.client_roots {
            self.warn_no_root();
        }
        Ok(())
    }

    /// The overview of the project the server was started in, or `None` when
    /// there is none, it is turned off or nothing was ready by its deadline.
    fn overview(&self) -> Option<String> {
        let config = &self.services.config;
        let dir = self.described.as_deref().filter(|_| config.overview)?;
        let deadline = Instant::now() + overview::LIMIT;
        let overview = overview::fingerprint(dir, config.walk, deadline);
        if let Some(note) = overview.deadline_note() {
            diag::emit(format_args!("{note}"));
        }
        (!overview.text.is_empty()).then_some(overview.text)
    }

    /// Act on a notification. Only a change of the client's roots needs an
    /// act: a new request for them.
    fn notified(&mut self, method: &str) -> io::Result<()> {
        if method == "notifications/roots/list_changed" && self.client_roots {
            self.roots.send(&mut self.out)?;
        }
        Ok(())
    }

    /// Take the answer to the newest roots request, then answer the calls
    /// that waited for it.
    fn take_roots_answer(&mut self, msg: &Value) -> io::Result<()> {
        self.roots.answered();
        self.refused_roots = self.take_client_root(&offered_roots(msg));
        if let Some(warning) = &self.refused_roots {
            diag::emit(format_args!("tilth: warning: {warning}"));
        }
        self.warn_no_root();
        self.answer_held()
    }

    /// Make one of the roots the client `offered` the server's root: the
    /// first that is a project, else the first the server can read. With
    /// neither, the old root stays. The answer names each root the server
    /// cannot read, and why; `None` when there is none.
    fn take_client_root(&mut self, offered: &[PathBuf]) -> Option<String> {
        let mut found = Vec::new();
        let mut refused = Vec::new();
        for root in offered {
            match readable_dir(root) {
                Ok(dir) => found.push(ServerRoot::found(dir, self.home.as_deref())),
                Err(e) => refused.push(format!(
                    "cannot enter the client's root {}: {e}",
                    shown::path(root)
                )),
            }
        }
        let first = found.into_iter().min_by_key(|root| root.wide().is_some());
        if first.is_some() {
            self.services.root = first;
        }
        if refused.is_empty() {
            return None;
        }
        refused.push(self.services.root.as_ref().map_or_else(
            || "the server has no project root".to_string(),
            |root| format!("the server's root is {}", shown::path(root.dir())),
        ));
        Some(format!("{}.", refused.join("; ")))
    }

    /// Answer the held tool calls, in the order they arrived.
    pub(super) fn answer_held(&mut self) -> io::Result<()> {
        for req in std::mem::take(&mut self.held) {
            self.answer_call(req)?;
        }
        Ok(())
    }

    /// Answer the tool call `req`. The result first says what changed the
    /// root it answers for: each client root the server cannot enter, and,
    /// while the newest roots request is unanswered, the root the call used.
    /// Both are said on every result while they hold, so the same call gives
    /// the same answer whichever agent sends it.
    fn answer_call(&mut self, req: Request) -> io::Result<()> {
        let unanswered = self.roots.unanswered().then(|| {
            let used = self.services.root.as_ref().map_or_else(
                || "and the server has no project root".to_string(),
                |root| format!("so this call used {}", shown::path(root.dir())),
            );
            format!("the client has not answered roots/list, {used}.")
        });
        let tool = req.params["name"].as_str().unwrap_or("");
        let (text, is_error) = match call(tool, &req.params["arguments"], &self.services) {
            Ok(answer) => (answer, false),
            Err(refusal) => (refusal, true),
        };
        let notes = [self.refused_roots.as_deref(), unanswered.as_deref()];
        let parts: Vec<&str> = notes.into_iter().flatten().chain([text.as_str()]).collect();
        let mut result = json!({ "content": [{ "type": "text", "text": parts.join("\n\n") }] });
        if is_error {
            result["isError"] = true.into();
        }
        self.send(&Response::result(req.id, result))
    }

    /// Warn that relative paths will not resolve, when the server has no
    /// root. Only a client that will not send roots leaves it without one, so
    /// this waits until that is known.
    fn warn_no_root(&self) {
        if let (None, Some(e)) = (&self.services.root, &self.no_root) {
            diag::emit(format_args!(
                "tilth: warning: {e}; relative paths will not resolve. \
                 Pass --scope or use absolute paths."
            ));
        }
    }

    fn send(&mut self, response: &Response) -> io::Result<()> {
        write_line(&mut self.out, response)
    }
}

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tilth_core::program::cache::OutlineCache;
use tilth_core::program::{canonical, shown};
use tilth_core::{BloomFilterCache, Cancel, WalkConfig};

use crossbeam_channel::{Receiver, RecvTimeoutError};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::Config;
use crate::diag;
use crate::scope::ServerRoot;
use crate::timeout::{spawn_with_timeout, SpawnFailure, ThreadTracker, TimeLimit};

#[cfg(test)]
mod pinned_tests;
#[cfg(test)]
mod root_tests;
#[cfg(test)]
mod session_tests;
mod tools;

use tools::{
    tool_definitions, tool_deps, tool_diff, tool_grok, tool_list, tool_read, tool_search,
    tool_takes, tool_write,
};

/// Shared dependencies passed through the request → dispatch pipeline.
///
/// Each tool call runs on a clone, so it keeps the `root` it started with
/// even when a roots/list answer replaces the server's root mid-call.
#[derive(Clone)]
struct Services {
    cache: Arc<OutlineCache>,
    bloom: Arc<BloomFilterCache>,
    tracker: Arc<ThreadTracker>,
    /// Stops the call's walks: set when its time limit runs out.
    cancel: Cancel,
    config: Config,
    edit_mode: bool,
    /// The project root: what a call without `root` resolves against, and
    /// what it searches when it names no scope. `None` when the launch
    /// directory could not be read and no other root has arrived.
    root: Option<ServerRoot>,
}

impl Services {
    fn new(config: Config, edit_mode: bool, root: Option<ServerRoot>) -> Self {
        Self {
            cache: Arc::new(OutlineCache::new()),
            bloom: Arc::new(BloomFilterCache::new()),
            tracker: Arc::new(ThreadTracker::new()),
            cancel: Cancel::default(),
            config,
            edit_mode,
            root,
        }
    }

    fn cache(&self) -> &OutlineCache {
        &self.cache
    }

    fn bloom(&self) -> &Arc<BloomFilterCache> {
        &self.bloom
    }

    fn tracker(&self) -> &Arc<ThreadTracker> {
        &self.tracker
    }

    fn config(&self) -> &Config {
        &self.config
    }

    fn edit_mode(&self) -> bool {
        self.edit_mode
    }

    const fn root(&self) -> Option<&ServerRoot> {
        self.root.as_ref()
    }

    /// The start-up overview of `dir`, or `None` when it is turned off or
    /// nothing was ready by its deadline.
    fn overview(&self, dir: &Path) -> Option<String> {
        if !self.config().overview {
            return None;
        }
        let deadline = Instant::now() + crate::overview::LIMIT;
        let overview = crate::overview::fingerprint(dir, self.config().walk, deadline);
        if let Some(note) = overview.deadline_note() {
            crate::diag::emit(format_args!("{note}"));
        }
        (!overview.text.is_empty()).then_some(overview.text)
    }

    /// Make one of the roots the client `offered` the server's root: the
    /// first that is a project, else the first the server can read. With
    /// neither, the old root stays. The answer names each root not taken, and
    /// why; `None` when there is none.
    fn take_client_root(&mut self, offered: &[PathBuf], home: Option<&Path>) -> Option<String> {
        let read: Vec<io::Result<ServerRoot>> = offered
            .iter()
            .map(|root| readable_dir(root).map(|dir| ServerRoot::found(dir, home)))
            .collect();
        let is_project = |root: &ServerRoot| root.wide().is_none();
        let taken = read
            .iter()
            .position(|root| root.as_ref().is_ok_and(is_project))
            .or_else(|| read.iter().position(Result::is_ok));
        let mut left: Vec<String> = Vec::new();
        for (i, (root, read)) in offered.iter().zip(read).enumerate() {
            let shown = shown::path(root);
            match read {
                Ok(dir) if Some(i) == taken => self.root = Some(dir),
                Ok(dir) => left.push(dir.wide().map_or_else(
                    || format!("the client's root {shown} is not used: a server has one root"),
                    |wide| format!("the client's root {shown} is not used: it is {wide}"),
                )),
                Err(e) => left.push(format!("cannot enter the client's root {shown}: {e}")),
            }
        }
        if left.is_empty() {
            return None;
        }
        left.push(self.root().map_or_else(
            || "the server has no project root".to_string(),
            |root| format!("the server's root is {}", shown::path(root.dir())),
        ));
        Some(format!("{}.", left.join("; ")))
    }
}

// Sent to the LLM via the MCP `instructions` field during initialization.
// The strings live in prompts/mcp-base.md and prompts/mcp-edit.md so they can
// be versioned and rendered as Markdown. AGENTS.md is regenerated from the
// same files via scripts/regen-agents-md.sh, keeping the human-facing copy in
// lockstep with what MCP hosts receive in the `instructions` field.
const SERVER_INSTRUCTIONS: &str = include_str!("../../prompts/mcp-base.md");
const EDIT_MODE_EXTRA: &str = include_str!("../../prompts/mcp-edit.md");

/// MCP server over stdio, run with `config`. When `edit_mode` is true,
/// exposes `tilth_write` and switches `tilth_read` to hashline output format.
/// Read-only deployments (no `--edit`) omit `tilth_write` and its large
/// schema entirely, so they pay no edit-protocol context tax.
///
/// The project root is resolved here, once: an explicit `scope` (`--scope`),
/// else the package around `launch_dir`, else `launch_dir` itself. A client
/// that supports MCP roots replaces it with its first usable root, unless
/// `scope` was given. This fixes MCP hosts that launch tilth with cwd=/ (e.g.,
/// Codex).
///
/// The start-up overview opens the `initialize` instructions, the one text
/// every agent of a session gets, and no tool result: one process can
/// answer many agents, and the same call gives the same answer whoever
/// sends it (#437). It describes what the server knows then: `scope` when
/// given, else the project it was launched in. Launched outside any
/// project, there is none, even when the client names a root later.
pub fn run(
    config: Config,
    edit_mode: bool,
    scope: Option<PathBuf>,
    launch_dir: io::Result<PathBuf>,
) -> io::Result<()> {
    let scope_is_explicit = scope.is_some();
    let home = crate::scope::home();
    // The root, or why there is none. A scope the server cannot read stops
    // the launch instead.
    let start = match scope {
        Some(scope) => Ok(ServerRoot::named(readable_dir(&scope).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("cannot enter scope {}: {e}", shown::path(&scope)),
            )
        })?)),
        None => launch_dir.map(|dir| launch_root(dir, home.as_deref())),
    };
    let (root, no_root) = match start {
        Ok(root) => (Some(root), None),
        Err(e) => (None, Some(e)),
    };
    // What the overview describes: the scope, else the project the server
    // was launched in. An "overview" of `/` or the home folder is none.
    let described = root
        .as_ref()
        .map(ServerRoot::dir)
        .filter(|dir| {
            scope_is_explicit
                || canonical::path(dir)
                    .is_ok_and(|dir| crate::scope::in_a_checkout(&dir, home.as_deref()))
        })
        .map(Path::to_path_buf);
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: the MCP transport's one stdout writer, for JSON-RPC only"
    )]
    let stdout = io::stdout();
    let mut connection = Connection {
        roots: RootsRequests::new(config.roots_wait),
        services: Services::new(config, edit_mode, root),
        out: stdout.lock(),
        no_root,
        scope_is_explicit,
        client_roots: false,
        held: Vec::new(),
        described,
        home,
        left_roots: None,
    };

    let lines = stdin_lines()?;
    loop {
        let next = connection.held_until().map_or_else(
            || lines.recv().map_err(|_| RecvTimeoutError::Disconnected),
            |deadline| lines.recv_deadline(deadline),
        );
        match next {
            Ok(line) => connection.read(&line?)?,
            Err(RecvTimeoutError::Timeout) => connection.answer_held()?,
            Err(RecvTimeoutError::Disconnected) => return connection.answer_held(),
        }
    }
}

/// The lines of stdin, read on a thread of their own so the server can stop
/// waiting for the next one at a deadline. The channel closes at the end of
/// the input, or after the error that stopped reading it.
///
/// The channel holds no line: the reader hands one over only when the server
/// asks for the next, as when the server read stdin itself. A client that
/// writes faster than the server answers waits in its pipe, and nothing
/// queues in memory.
fn stdin_lines() -> io::Result<Receiver<io::Result<String>>> {
    let (send, lines) = crossbeam_channel::bounded(0);
    std::thread::Builder::new()
        .name("tilth-stdin".into())
        .spawn(move || {
            for line in io::stdin().lock().lines() {
                let failed = line.is_err();
                if send.send(line).is_err() || failed {
                    return;
                }
            }
        })?;
    Ok(lines)
}

/// One MCP connection: what the server holds between the messages it reads.
struct Connection<W> {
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
    held: Vec<JsonRpcRequest>,
    /// The directory the start-up overview describes, or `None` when the
    /// server was launched outside any project.
    described: Option<PathBuf>,
    /// The user's home folder, canonical.
    home: Option<PathBuf>,
    /// The client's roots that are not the server's root, and why, while it
    /// offers any.
    left_roots: Option<String>,
}

impl<W: Write> Connection<W> {
    /// When the held tool calls stop waiting for the roots answer, or `None`
    /// when no call waits or the wait has no end.
    fn held_until(&self) -> Option<Instant> {
        self.roots.deadline().filter(|_| !self.held.is_empty())
    }

    /// Act on one line from the client.
    fn read(&mut self, line: &str) -> io::Result<()> {
        if line.is_empty() {
            return Ok(());
        }
        let msg: Value = match serde_json::from_str(line) {
            Ok(msg) => msg,
            Err(e) => {
                return self.send(&JsonRpcResponse {
                    jsonrpc: "2.0",
                    id: None,
                    result: None,
                    error: Some(JsonRpcError {
                        code: -32700,
                        message: format!("parse error: {e}"),
                    }),
                })
            }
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
        let req = JsonRpcRequest {
            _jsonrpc: "2.0".to_string(),
            id: Some(id),
            method: method.to_string(),
            params: msg.get("params").cloned().unwrap_or(Value::Null),
        };
        match method {
            "initialize" => self.initialize(&req),
            "tools/call" if self.roots.waiting(Instant::now()) => {
                self.held.push(req);
                Ok(())
            }
            "tools/call" => {
                self.answer_held()?;
                self.answer_call(&req)
            }
            _ => {
                let response = handle_request(&req, &self.services);
                self.send(&response)
            }
        }
    }

    /// Answer `initialize`. A client that names the root is asked for it at
    /// its next message.
    fn initialize(&mut self, req: &JsonRpcRequest) -> io::Result<()> {
        let asks = !self.client_roots
            && !self.scope_is_explicit
            && req.params["capabilities"].get("roots").is_some();
        self.client_roots |= asks;
        let overview = self
            .described
            .as_deref()
            .and_then(|dir| self.services.overview(dir));
        let response = initialize(
            req.id.clone(),
            self.services.edit_mode(),
            overview.as_deref(),
        );
        self.send(&response)?;
        if asks {
            self.roots.owe();
        } else if !self.client_roots {
            self.warn_no_root();
        }
        Ok(())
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
        self.left_roots = self
            .services
            .take_client_root(&offered_roots(msg), self.home.as_deref());
        if let Some(warning) = &self.left_roots {
            diag::emit(format_args!("tilth: warning: {warning}"));
        }
        self.warn_no_root();
        self.answer_held()
    }

    /// Answer the held tool calls, in the order they arrived.
    fn answer_held(&mut self) -> io::Result<()> {
        for req in std::mem::take(&mut self.held) {
            self.answer_call(&req)?;
        }
        Ok(())
    }

    /// Answer the tool call `req`. The result first says what changed the
    /// root it answers for: each client root the server did not take, and,
    /// while the newest roots request is unanswered, the root the call used.
    /// Both are said on every result while they hold, so the same call gives
    /// the same answer whichever agent sends it.
    fn answer_call(&mut self, req: &JsonRpcRequest) -> io::Result<()> {
        let unanswered = self.roots.unanswered().then(|| {
            let used = self.services.root().map_or_else(
                || "and the server has no project root".to_string(),
                |root| format!("so this call used {}", shown::path(root.dir())),
            );
            format!("the client has not answered roots/list, {used}.")
        });
        let notes: Vec<&str> = [self.left_roots.as_deref(), unanswered.as_deref()]
            .into_iter()
            .flatten()
            .collect();
        let response = handle_tool_call(req, &self.services, &notes.join("\n\n"));
        self.send(&response)
    }

    /// Warn that relative paths will not resolve, when the server has no
    /// root. Only a client that will not send roots leaves it without one, so
    /// this waits until that is known.
    fn warn_no_root(&self) {
        if let (None, Some(e)) = (self.services.root(), &self.no_root) {
            diag::emit(format_args!(
                "tilth: warning: {e}; relative paths will not resolve. \
                 Pass --scope or use absolute paths."
            ));
        }
    }

    fn send(&mut self, message: &impl Serialize) -> io::Result<()> {
        write_line(&mut self.out, message)
    }
}

/// The server's `roots/list` requests to the client. Only the newest counts:
/// the answer to an older one arrives as a response nothing waits for.
struct RootsRequests {
    /// How long a tool call waits for the answer, counted from the request.
    wait: Duration,
    /// How many requests were sent. It numbers each request's id.
    sent: u64,
    /// Whether a request is owed: `initialize` asked for one, and it waits
    /// for the client's next message.
    owed: bool,
    /// The newest request's id while it is unanswered, and when calls stop
    /// waiting for it, if they ever do.
    pending: Option<(Value, Option<Instant>)>,
}

impl RootsRequests {
    fn new(wait: Duration) -> Self {
        Self {
            wait,
            sent: 0,
            owed: false,
            pending: None,
        }
    }

    /// Owe the client a request, sent by `send_owed`.
    fn owe(&mut self) {
        self.owed = true;
    }

    /// Send the owed request, if one is owed.
    fn send_owed(&mut self, w: &mut impl Write) -> io::Result<()> {
        if std::mem::take(&mut self.owed) {
            self.send(w)?;
        }
        Ok(())
    }

    /// Ask the client for its roots, in place of any request still
    /// unanswered.
    fn send(&mut self, w: &mut impl Write) -> io::Result<()> {
        self.sent += 1;
        let id = Value::String(format!("tilth_roots_{}", self.sent));
        write_line(
            w,
            &serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": "roots/list" }),
        )?;
        self.pending = Some((id, Instant::now().checked_add(self.wait)));
        Ok(())
    }

    /// Whether `msg` answers the newest request.
    fn is_answer(&self, msg: &Value) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|(id, _)| msg.get("id") == Some(id))
    }

    fn answered(&mut self) {
        self.pending = None;
    }

    fn unanswered(&self) -> bool {
        self.pending.is_some()
    }

    /// When tool calls stop waiting for the unanswered request, or `None`
    /// when there is none or the wait has no end.
    fn deadline(&self) -> Option<Instant> {
        self.pending.as_ref().and_then(|&(_, deadline)| deadline)
    }

    /// Whether a tool call that arrives at `now` waits for the answer.
    fn waiting(&self, now: Instant) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|&(_, deadline)| deadline.is_none_or(|deadline| now < deadline))
    }
}

/// The root for a server launched in `dir`: the package around it, or `dir`
/// itself outside any package. A manifest in a folder that holds every
/// project, such as a `package.json` at home, makes no package of it.
fn launch_root(dir: PathBuf, home: Option<&Path>) -> ServerRoot {
    tilth_core::program::lang::package_root(&dir)
        .map(|package| ServerRoot::found(package.to_path_buf(), home))
        .filter(|package| package.wide().is_none())
        .unwrap_or_else(|| ServerRoot::found(dir, home))
}

/// `path` as a root: a directory the server can read, with its symlinks
/// resolved.
fn readable_dir(path: &Path) -> io::Result<PathBuf> {
    let dir = canonical::path(path)?;
    std::fs::read_dir(&dir)?;
    Ok(dir)
}

/// Every root a roots/list answer offers, as a path. An entry without a `uri`
/// is no root MCP knows; its JSON stands for it, so that a note can name it.
fn offered_roots(msg: &Value) -> Vec<PathBuf> {
    let roots = msg["result"]["roots"].as_array();
    roots
        .into_iter()
        .flatten()
        .map(|root| {
            root["uri"]
                .as_str()
                .map_or_else(|| root.to_string().into(), path_of_uri)
        })
        .collect()
}

/// The local path of a `file://` URI. Any other address is taken as a path
/// as it is, and no folder here has it.
fn path_of_uri(uri: &str) -> PathBuf {
    let raw_path = uri.strip_prefix("file://").unwrap_or(uri);
    // On invalid UTF-8 in a percent-encoded path, fall back to the
    // original input rather than substituting U+FFFD replacements.
    let decoded = percent_encoding::percent_decode_str(raw_path)
        .decode_utf8()
        .map_or_else(|_| raw_path.to_string(), std::borrow::Cow::into_owned);
    local_path(&decoded)
}

/// The local path a decoded `file:` URI path names. A URI writes a Windows
/// drive path as `/C:/x`, and the slash before the drive is not part of it.
/// Elsewhere `/C:/x` is an ordinary absolute path.
fn local_path(uri_path: &str) -> PathBuf {
    match uri_path.strip_prefix('/') {
        Some(drive_path)
            if cfg!(windows)
                && matches!(drive_path.as_bytes(), [letter, b':', ..] if letter.is_ascii_alphabetic()) =>
        {
            PathBuf::from(drive_path)
        }
        _ => PathBuf::from(uri_path),
    }
}

#[derive(Deserialize)]
struct JsonRpcRequest {
    #[serde(rename = "jsonrpc")]
    _jsonrpc: String,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Serialize)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Serialize)]
struct JsonRpcError {
    code: i32,
    message: String,
}

/// The answer to `initialize`: the instructions, opened by `overview` when
/// there is one.
fn initialize(id: Option<Value>, edit_mode: bool, overview: Option<&str>) -> JsonRpcResponse {
    let extra = if edit_mode { EDIT_MODE_EXTRA } else { "" };
    let instructions = overview.map_or_else(
        || format!("{SERVER_INSTRUCTIONS}{extra}"),
        |overview| format!("{overview}\n\n{SERVER_INSTRUCTIONS}{extra}"),
    );
    JsonRpcResponse {
        jsonrpc: "2.0",
        id,
        result: Some(serde_json::json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {
                "tools": {}
            },
            "serverInfo": {
                "name": "tilth",
                "version": env!("CARGO_PKG_VERSION")
            },
            "instructions": instructions
        })),
        error: None,
    }
}

/// Answer a request other than `initialize` and `tools/call`, which the
/// connection answers: only it knows whether the root is settled yet.
fn handle_request(req: &JsonRpcRequest, services: &Services) -> JsonRpcResponse {
    let edit_mode = services.edit_mode();
    match req.method.as_str() {
        "tools/list" => JsonRpcResponse {
            jsonrpc: "2.0",
            id: req.id.clone(),
            result: Some(serde_json::json!({
                "tools": tool_definitions(edit_mode)
            })),
            error: None,
        },
        "ping" => JsonRpcResponse {
            jsonrpc: "2.0",
            id: req.id.clone(),
            result: Some(serde_json::json!({})),
            error: None,
        },

        _ => JsonRpcResponse {
            jsonrpc: "2.0",
            id: req.id.clone(),
            result: None,
            error: Some(JsonRpcError {
                code: -32601,
                message: format!("method not found: {}", req.method),
            }),
        },
    }
}

/// Execute a tool by name with the given arguments. Returns formatted output or error string.
/// No classifier involved — the caller specifies the tool explicitly. A
/// name the tool's schema does not list is refused before the tool runs.
fn dispatch_tool(tool: &str, args: &Value, services: &Services) -> Result<String, String> {
    let config = services.config();
    let edit_mode = services.edit_mode();
    let Some(takes) = tool_takes(tool, edit_mode) else {
        return Err(format!("unknown tool: {tool}"));
    };
    takes.refuse_unknown(args)?;
    let walk = WalkConfig {
        cancel: &services.cancel,
        ..config.walk
    };
    let root = services.root();
    match tool {
        "tilth_read" => tool_read(args, services.cache(), edit_mode, config),
        "tilth_search" => tool_search(args, services.cache(), services.bloom(), walk, root),
        "tilth_list" => tool_list(args, walk, root),
        "tilth_deps" => tool_deps(args, services.bloom(), walk, root),
        "tilth_grok" => tool_grok(args, services.bloom(), walk, config, root),
        "tilth_diff" => tool_diff(args, walk, root, SystemTime::now()),
        "tilth_write" if edit_mode => tool_write(
            args,
            services.bloom(),
            walk,
            root,
            &TimeLimit::starting_now(Arc::clone(services.tracker()), config.request_timeout),
        ),
        _ => Err(format!("unknown tool: {tool}")),
    }
}

// ---------------------------------------------------------------------------
// MCP tool call handler
// ---------------------------------------------------------------------------

/// Answer the tool call `req`, its result opened by `notice` when that is
/// not empty.
fn handle_tool_call(req: &JsonRpcRequest, services: &Services, notice: &str) -> JsonRpcResponse {
    let params = &req.params;
    let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let args = params.get("arguments").unwrap_or(&Value::Null);

    let result = if services.tracker().is_at_cap() {
        Err(
            "server busy: too many prior operations still running after timeout. \
             Wait or set TILTH_TIMEOUT=<seconds> higher."
                .into(),
        )
    } else {
        run_tool(services, tool_name, args)
    };
    // A notice changes what the call answered for, so it comes first.
    let result = if notice.is_empty() {
        result
    } else {
        result
            .map(|text| format!("{notice}\n\n{text}"))
            .map_err(|text| format!("{notice}\n\n{text}"))
    };

    build_tool_response(req.id.clone(), result)
}

/// Why a call that panicked has no result.
const PANICKED: &str = "tool panicked during execution";

/// Run one tool call within the server's time limit, abandoning it when the
/// limit runs out. A write is never abandoned: once it may have landed, an
/// error saying it timed out would send the caller to write it again. So it
/// runs here to the end and bounds only its blast-radius walk, which it
/// leaves out with a note when the limit runs out.
fn run_tool(services: &Services, tool_name: &str, args: &Value) -> Result<String, String> {
    if tool_name == "tilth_write" {
        return std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            #[cfg(feature = "panic-probe")]
            panic_probe(args);
            dispatch_tool(tool_name, args, services)
        }))
        .unwrap_or_else(|_| Err(PANICKED.into()));
    }
    let timeout = services.config().request_timeout;
    let services_worker = services.clone();
    let tool_name_owned = tool_name.to_string();
    let args_owned = args.clone();

    let outcome = spawn_with_timeout(services.tracker(), timeout, move |cancel| {
        #[cfg(feature = "panic-probe")]
        panic_probe(&args_owned);
        let services = Services {
            cancel: cancel.clone(),
            ..services_worker
        };
        dispatch_tool(&tool_name_owned, &args_owned, &services)
    });

    match outcome {
        Ok(inner) => inner,
        Err(SpawnFailure::Timeout) => Err(format!(
            "tool timed out after {}s — the operation took too long. \
             Try: reduce scope, use section instead of full, or set \
             TILTH_TIMEOUT=<seconds> to increase the limit.",
            timeout.as_secs()
        )),
        Err(SpawnFailure::Panic) => Err(PANICKED.into()),
    }
}

/// Panic when a call's arguments hold `panic_probe`, so
/// `tests/mcp_panic.rs` can check that the server survives a panic on each
/// path a call runs. Only that test enables the feature.
#[cfg(feature = "panic-probe")]
fn panic_probe(args: &Value) {
    assert!(args.get("panic_probe").is_none(), "the call asked to panic");
}

fn build_tool_response(id: Option<Value>, result: Result<String, String>) -> JsonRpcResponse {
    let (text, is_error) = match result {
        Ok(output) => (output, false),
        Err(e) => (e, true),
    };
    let mut payload = serde_json::json!({
        "content": [{ "type": "text", "text": text }]
    });
    if is_error {
        payload["isError"] = Value::Bool(true);
    }
    JsonRpcResponse {
        jsonrpc: "2.0",
        id,
        result: Some(payload),
        error: None,
    }
}

/// Write `message` as one line of JSON, and flush it to the client.
fn write_line(w: &mut impl Write, message: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *w, message)?;
    w.write_all(b"\n")?;
    w.flush()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -- offered_roots --------------------------------------------------------

    /// `dir` as a client names it in a roots answer: `file:///Users/x/project`,
    /// or `file:///C:/Users/x/project` on Windows.
    fn client_uri(dir: &Path) -> String {
        let path = dir.to_str().unwrap().replace('\\', "/");
        if path.starts_with('/') {
            format!("file://{path}")
        } else {
            format!("file:///{path}")
        }
    }

    #[test]
    fn offered_root_valid_file_uri() {
        // Claude Code sends: {"result":{"roots":[{"uri":"file:///Users/x/project"}]}}
        let tmp = tempfile::tempdir().unwrap();
        let uri = client_uri(tmp.path());
        let msg = serde_json::json!({
            "result": { "roots": [{ "uri": uri }] }
        });
        assert_eq!(offered_roots(&msg), [tmp.path()]);
    }

    #[test]
    fn offered_root_percent_encoded_uri() {
        let tmp = tempfile::tempdir().unwrap();
        let space_dir = tmp.path().join("my project");
        std::fs::create_dir(&space_dir).unwrap();
        let encoded = client_uri(tmp.path()).replace(' ', "%20") + "/my%20project";
        let msg = serde_json::json!({
            "result": { "roots": [{ "uri": encoded }] }
        });
        assert_eq!(offered_roots(&msg), [space_dir]);
    }

    #[test]
    fn offered_roots_of_an_empty_list() {
        // Codex sends: {"result":{"roots":[]}}
        let msg = serde_json::json!({
            "result": { "roots": [] }
        });
        assert_eq!(offered_roots(&msg), Vec::<PathBuf>::new());
    }

    #[test]
    fn offered_root_that_does_not_exist_is_kept() {
        let msg = serde_json::json!({
            "result": { "roots": [{ "uri": "file:///nonexistent/path/that/does/not/exist" }] }
        });
        let path = Path::new("/nonexistent/path/that/does/not/exist");
        assert_eq!(offered_roots(&msg), [path]);
    }

    #[test]
    fn offered_roots_of_an_error() {
        let msg = serde_json::json!({"error": {"code": -1, "message": "nope"}});
        assert_eq!(offered_roots(&msg), Vec::<PathBuf>::new());
    }

    /// VS Code names a Windows drive in lower case with its colon encoded.
    #[cfg(windows)]
    #[test]
    fn offered_root_encoded_drive_uri() {
        let tmp = tempfile::tempdir().unwrap();
        let uri = client_uri(tmp.path());
        let (drive, rest) = uri["file:///".len()..].split_at(2);
        let encoded = format!("file:///{}%3A{rest}", drive[..1].to_ascii_lowercase());
        let msg = serde_json::json!({
            "result": { "roots": [{ "uri": encoded }] }
        });
        let path = &offered_roots(&msg)[0];
        // The drive letter's case differs, so compare what both resolve to.
        assert_eq!(
            canonical::path(path).unwrap(),
            canonical::path(tmp.path()).unwrap()
        );
    }

    #[test]
    fn offered_roots_keeps_every_root_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        let uri = client_uri(tmp.path());
        let msg = serde_json::json!({
            "result": { "roots": [
                { "uri": "file:///nonexistent" },
                { "uri": uri },
            ]}
        });
        assert_eq!(offered_roots(&msg), [Path::new("/nonexistent"), tmp.path()]);
    }

    // -- package_root fallback from subdirectory ------------------------------

    #[test]
    fn package_root_finds_project_from_subdirectory() {
        let project = tempfile::tempdir().unwrap();
        let project_path = project.path();
        std::fs::write(
            project_path.join("Cargo.toml"),
            "[package]\nname = \"test\"",
        )
        .unwrap();
        let subdir = project_path.join("src").join("deep").join("nested");
        std::fs::create_dir_all(&subdir).unwrap();

        // package_root from the nested subdir should find the project root
        let root = tilth_core::program::lang::package_root(&subdir);
        assert!(root.is_some(), "package_root should find the project");
        // Compare canonicalized paths to handle macOS /var -> /private/var symlinks
        let root_canon = canonical::path(root.unwrap()).unwrap();
        let expected_canon = canonical::path(project_path).unwrap();
        assert_eq!(root_canon, expected_canon);
    }

    // -- prompt extraction byte locks ------------------------------------------
    //
    // These tests pin the MCP `instructions` strings to their pre-refactor byte
    // shapes so the prompts/*.md extraction is provably a no-op. They flag
    // future drift loudly: any prompt edit must update both the markdown source
    // and the assertions below.

    #[test]
    fn server_instructions_byte_lock() {
        assert_eq!(
            SERVER_INSTRUCTIONS.len(),
            1295,
            "SERVER_INSTRUCTIONS byte count drifted from baseline"
        );
        assert!(SERVER_INSTRUCTIONS
            .starts_with("tilth — code intelligence MCP server. Replaces grep, cat, find, ls"));
        assert!(SERVER_INSTRUCTIONS
            .ends_with("DO NOT re-read files already shown in expanded search results."));
        assert!(
            !SERVER_INSTRUCTIONS.contains("\n\n\n"),
            "SERVER_INSTRUCTIONS must not introduce triple newlines (likely a trailing-newline drift in prompts/mcp-base.md)"
        );
        assert!(
            SERVER_INSTRUCTIONS.contains(
                "DO NOT pass a relative path or scope without also setting root (absolute)"
            ),
            "require-root path discipline must lead the file-I/O guidance"
        );
        assert!(
            !SERVER_INSTRUCTIONS.contains("pass a file as scope"),
            "a file scope searches that file (#515), so no instruction warns against it"
        );
        // De-dup (R1) moved per-tool usage into the schemas. Lock that the
        // native-vs-tilth steering for weaker models stays verbatim, and that the
        // per-tool parameter manuals are gone from the always-on instructions field.
        assert!(SERVER_INSTRUCTIONS.contains("DO NOT use Grep, Read, or Glob."));
        assert!(SERVER_INSTRUCTIONS
            .contains("To check what changed, use tilth_diff instead of Bash(git diff/git log)."));
        assert!(SERVER_INSTRUCTIONS.contains("DO NOT use Bash(git diff) or Bash(git log --patch)."));
        assert!(
            !SERVER_INSTRUCTIONS.contains("expand (default 2)"),
            "per-tool parameter manuals belong in the tool schemas, not the instructions field"
        );
    }

    #[test]
    fn edit_mode_extra_byte_lock() {
        assert_eq!(
            EDIT_MODE_EXTRA.len(),
            314,
            "EDIT_MODE_EXTRA byte count drifted from refactor baseline"
        );
        assert!(
            EDIT_MODE_EXTRA.starts_with("\n\ntilth_write replaces the host Edit and Write tools."),
            "EDIT_MODE_EXTRA must keep its leading blank-line separator so format!(\"{{S}}{{E}}\") emits one blank line between sections"
        );
        assert!(EDIT_MODE_EXTRA
            .ends_with("DO NOT use the host Edit or Write tool. Use tilth_write for all writes."));
        assert!(
            !EDIT_MODE_EXTRA.contains("\n\n\n"),
            "EDIT_MODE_EXTRA must not introduce triple newlines"
        );
    }

    #[test]
    fn instructions_compose_with_single_blank_line_between_sections() {
        // Pre-refactor: format!("{S}{E}") relied on EDIT_MODE_EXTRA's leading
        // "\n\n" to produce one blank line between the base and edit sections.
        // This asserts the composition still has that shape.
        let combined = format!("{SERVER_INSTRUCTIONS}{EDIT_MODE_EXTRA}");
        assert!(combined.contains(
            "DO NOT re-read files already shown in expanded search results.\n\ntilth_write replaces"
        ));
    }

    // -- dispatch_tool: per-call gitignore ------------------------------------

    /// A call's `gitignore` argument decides for that call alone; without
    /// one, the server's setting decides.
    #[test]
    fn a_calls_gitignore_argument_wins_over_the_server_setting() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("ignored")).unwrap();
        std::fs::write(tmp.path().join(".gitignore"), "ignored/\n").unwrap();
        std::fs::write(tmp.path().join("ignored/hidden.rs"), "fn needle() {}\n").unwrap();
        let scope = tmp.path().to_str().unwrap();
        let calls = [
            (
                "tilth_list",
                serde_json::json!({ "scope": scope, "patterns": ["*.rs"] }),
            ),
            (
                "tilth_search",
                serde_json::json!({ "scope": scope, "query": "needle" }),
            ),
        ];
        for (tool, args) in calls {
            let hidden_found = |server: bool, call: Option<bool>| {
                let mut config = Config::default();
                config.walk.respect_gitignore = server;
                let mut args = args.clone();
                if let Some(call) = call {
                    args["gitignore"] = call.into();
                }
                dispatch_tool(tool, &args, &Services::new(config, false, None))
                    .unwrap()
                    .contains("hidden.rs")
            };
            assert!(hidden_found(false, None), "{tool}");
            assert!(!hidden_found(true, None), "{tool}");
            assert!(hidden_found(true, Some(false)), "{tool}");
            assert!(!hidden_found(false, Some(true)), "{tool}");
        }
    }

    /// A tree where `.gitignore` hides the only caller of `target`, so a walk
    /// that honours it sees a different project than one that does not.
    fn tree_with_an_ignored_caller() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::create_dir(dir.join("src")).unwrap();
        std::fs::create_dir(dir.join("ignored")).unwrap();
        std::fs::write(dir.join(".gitignore"), "ignored/\n").unwrap();
        std::fs::write(dir.join("src/lib.rs"), LIB).unwrap();
        std::fs::write(
            dir.join("src/next.rs"),
            "pub fn target() -> u8 {\n    1\n}\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("ignored/caller.rs"),
            "use crate::lib::target;\n\nfn call() {\n    target();\n}\n",
        )
        .unwrap();
        tmp
    }

    /// What `src/lib.rs` holds before a call writes to it.
    const LIB: &str = "pub fn target() {}\n";

    /// One call to every tool that does not advertise `gitignore`, on `dir`,
    /// each with whether its answer depends on what a walk sees.
    fn calls_without_gitignore(dir: &Path) -> [(&'static str, bool, Value); 5] {
        let scope = dir.to_str().unwrap();
        let lib = dir.join("src/lib.rs");
        let lib = lib.to_str().unwrap();
        let next = dir.join("src/next.rs");
        let anchor = format!(
            "1:{:03x}",
            crate::format::line_hash(LIB.trim_end().as_bytes())
        );
        [
            ("tilth_read", false, serde_json::json!({ "path": lib })),
            (
                "tilth_grok",
                true,
                serde_json::json!({ "target": "target", "scope": scope }),
            ),
            (
                "tilth_deps",
                true,
                serde_json::json!({ "path": lib, "scope": scope }),
            ),
            (
                "tilth_diff",
                true,
                serde_json::json!({ "a": lib, "b": next.to_str().unwrap(), "blast": true, "root": scope }),
            ),
            (
                "tilth_write",
                true,
                serde_json::json!({ "root": scope, "files": [{
                    "path": "src/lib.rs",
                    "edits": [{ "start": anchor, "content": "pub fn target() -> u8 {\n    1\n}" }],
                }] }),
            ),
        ]
    }

    /// #407: the server's setting decides what the walk of a tool that does
    /// not advertise `gitignore` sees, and (#513) a per-call `gitignore`, of
    /// any value, is refused as an argument the tool does not take.
    #[test]
    fn tools_that_do_not_advertise_gitignore_refuse_it() {
        let tmp = tree_with_an_ignored_caller();
        let answer = |tool: &str, args: &Value, server: bool| {
            std::fs::write(tmp.path().join("src/lib.rs"), LIB).unwrap();
            let mut config = Config::default();
            config.walk.respect_gitignore = server;
            dispatch_tool(tool, args, &Services::new(config, true, None))
        };
        for (tool, walks, args) in calls_without_gitignore(tmp.path()) {
            let [off, on] = [false, true].map(|server| answer(tool, &args, server).unwrap());
            assert_eq!(
                off != on,
                walks,
                "{tool}: the server's setting must decide what a walk sees"
            );
            for call in [Value::Bool(false), Value::Bool(true), "yes".into()] {
                let mut args = args.clone();
                args["gitignore"] = call.clone();
                let refusal = answer(tool, &args, false).unwrap_err();
                assert!(
                    refusal
                        .starts_with(&format!("unknown argument \"gitignore\"; {tool} takes \"")),
                    "{tool} with gitignore {call}: {refusal}"
                );
            }
        }
    }

    /// #407: only the tools that advertise `gitignore` refuse a value that is
    /// not a boolean.
    #[test]
    fn only_the_tools_that_advertise_gitignore_refuse_a_non_boolean_one() {
        let tmp = tree_with_an_ignored_caller();
        let scope = tmp.path().to_str().unwrap();
        let calls = [
            (
                "tilth_list",
                serde_json::json!({ "scope": scope, "patterns": ["*.rs"], "gitignore": "yes" }),
            ),
            (
                "tilth_search",
                serde_json::json!({ "scope": scope, "query": "target", "gitignore": "yes" }),
            ),
        ];
        for (tool, args) in calls {
            assert_eq!(
                dispatch_tool(tool, &args, &Services::new(Config::default(), false, None)),
                Err("gitignore must be a boolean, got \"yes\"".to_string()),
                "{tool}"
            );
        }
    }

    // -- dispatch_tool: argument types and ranges (#350) ----------------------

    /// One call to every tool on `dir` that succeeds as given, on a server
    /// rooted at `dir`. The write puts back what the file holds, so every
    /// call of it answers the same.
    fn valid_calls(dir: &Path) -> [(&'static str, Value); 7] {
        let lib = dir.join("src/lib.rs");
        let next = dir.join("src/next.rs");
        [
            ("tilth_search", serde_json::json!({ "query": "target" })),
            ("tilth_read", serde_json::json!({ "path": lib })),
            ("tilth_list", serde_json::json!({ "patterns": ["*.rs"] })),
            ("tilth_deps", serde_json::json!({ "path": lib })),
            ("tilth_grok", serde_json::json!({ "target": "target" })),
            ("tilth_diff", serde_json::json!({ "a": lib, "b": next })),
            (
                "tilth_write",
                serde_json::json!({ "files": [{
                    "path": lib, "mode": "overwrite", "overwrite": true, "content": LIB,
                }] }),
            ),
        ]
    }

    /// Values an argument its schema describes as `property` refuses: first
    /// values of another type, then values of its type out of its range.
    fn refused_values(property: &Value) -> Vec<Value> {
        let mut values = match property["type"].as_str() {
            Some("string") => vec![serde_json::json!(5), serde_json::json!(true)],
            Some("number") => vec![
                serde_json::json!("300"),
                serde_json::json!(true),
                serde_json::json!(-1),
                serde_json::json!(2.5),
            ],
            Some("boolean") => vec![serde_json::json!("yes"), serde_json::json!(1)],
            Some("array") => vec![serde_json::json!("*.rs"), serde_json::json!([5])],
            other => panic!("no refused values for a property of type {other:?}"),
        };
        if property.get("enum").is_some() {
            values.push(serde_json::json!("nope"));
        }
        values
    }

    /// Every argument of every tool refuses a value of the wrong type or out
    /// of range, with a message that names the argument and what was sent.
    /// Before #350 most of these answered as if the argument were absent.
    #[test]
    fn every_argument_refuses_a_wrong_type_or_an_out_of_range_value() {
        let tmp = tree_with_an_ignored_caller();
        let services = Services::new(Config::default(), true, Some(ServerRoot::named(tmp.path())));
        let schemas = tools::tool_definitions(true);
        for (tool, base) in valid_calls(tmp.path()) {
            dispatch_tool(tool, &base, &services).unwrap_or_else(|e| panic!("{tool}: {e}"));
            let schema = schemas.iter().find(|t| t["name"] == tool).unwrap();
            let properties = schema["inputSchema"]["properties"].as_object().unwrap();
            for (name, property) in properties {
                for value in refused_values(property) {
                    let mut args = base.clone();
                    args[name] = value.clone();
                    let answer = dispatch_tool(tool, &args, &services);
                    let named = answer.as_ref().is_err_and(|e| {
                        e.starts_with(&format!("{name} must be "))
                            && e.ends_with(&format!(", got {value}"))
                    });
                    assert!(named, "{tool} with {name}: {value} answered {answer:.200?}");
                }
            }
        }
    }

    /// `null`, an empty string and an empty array read as an argument not
    /// given, since some clients send one for every optional argument.
    #[test]
    fn null_and_empty_arguments_read_as_absent() {
        let tmp = tree_with_an_ignored_caller();
        let services = Services::new(Config::default(), true, Some(ServerRoot::named(tmp.path())));
        let schemas = tools::tool_definitions(true);
        for (tool, base) in valid_calls(tmp.path()) {
            let schema = schemas.iter().find(|t| t["name"] == tool).unwrap();
            for name in schema["inputSchema"]["properties"]
                .as_object()
                .unwrap()
                .keys()
            {
                let mut absent = base.clone();
                absent.as_object_mut().unwrap().remove(name);
                let expected = dispatch_tool(tool, &absent, &services);
                for empty in [Value::Null, "".into(), serde_json::json!([])] {
                    let mut args = absent.clone();
                    args[name] = empty.clone();
                    assert_eq!(
                        dispatch_tool(tool, &args, &services),
                        expected,
                        "{tool} with {name}: {empty}"
                    );
                }
            }
        }
    }

    /// Arguments that are not an object are refused; absent ones are none.
    #[test]
    fn arguments_that_are_not_an_object_are_refused() {
        let services = Services::new(Config::default(), false, None);
        let answer = dispatch_tool("tilth_diff", &serde_json::json!(["a"]), &services);
        assert_eq!(
            answer,
            Err("arguments must be an object, got [\"a\"]".to_string())
        );
        assert_eq!(
            dispatch_tool("tilth_search", &Value::Null, &services),
            Err("missing required parameter: query".to_string())
        );
    }

    // -- dispatch_tool: removed tools ----------------------------------------

    /// The token-accounting tool was removed outright, with no alias: a call by
    /// its old name gets the generic unknown-tool error. Absence from
    /// tools/list is pinned by `tilth_savings_is_not_advertised`.
    /// `tilth_files` was folded into `tilth_list` in v0.10.0 and kept a
    /// dispatch alias for one release. The alias is gone; the old name gets the
    /// generic unknown-tool error.
    #[test]
    fn tilth_files_is_not_dispatched() {
        let args = serde_json::json!({ "patterns": ["*.rs"] });
        let services = Services::new(Config::default(), false, None);
        let err = dispatch_tool("tilth_files", &args, &services)
            .expect_err("tilth_files must not dispatch");
        assert!(
            err.contains("unknown tool"),
            "expected unknown-tool error: {err}"
        );
    }

    #[test]
    fn tilth_savings_is_not_dispatched() {
        let args = serde_json::json!({});
        for edit_mode in [false, true] {
            let services = Services::new(Config::default(), edit_mode, None);
            let err = dispatch_tool("tilth_savings", &args, &services)
                .expect_err("tilth_savings must not dispatch");
            assert!(
                err.contains("unknown tool"),
                "expected unknown-tool error (edit_mode={edit_mode}): {err}"
            );
        }
    }

    /// #408: `tilth_session` reported counters no other code read, and no
    /// schema advertised it. It was removed with the counters.
    #[test]
    fn tilth_session_is_not_dispatched() {
        for action in ["summary", "reset"] {
            let args = serde_json::json!({ "action": action });
            for edit_mode in [false, true] {
                let services = Services::new(Config::default(), edit_mode, None);
                let err = dispatch_tool("tilth_session", &args, &services)
                    .expect_err("tilth_session must not dispatch");
                assert_eq!(err, "unknown tool: tilth_session");
            }
        }
    }

    // -- tilth_write past the time limit (#386) -------------------------------

    /// One `tools/call` through the server's own handler: the result's text
    /// and whether it is an error.
    fn call_tool(services: &Services, name: &str, arguments: &Value) -> (String, bool) {
        let req = JsonRpcRequest {
            _jsonrpc: "2.0".into(),
            id: Some(1.into()),
            method: "tools/call".into(),
            params: serde_json::json!({ "name": name, "arguments": arguments }),
        };
        let result = handle_tool_call(&req, services, "").result.unwrap();
        let text = result["content"][0]["text"].as_str().unwrap().to_string();
        (text, result.get("isError") == Some(&Value::Bool(true)))
    }

    /// An edit-mode server rooted at `root` whose calls have no time at all.
    fn out_of_time(root: &Path) -> Services {
        let config = Config {
            request_timeout: std::time::Duration::ZERO,
            ..Config::default()
        };
        Services::new(
            config,
            true,
            Some(ServerRoot::named(canonical::path(root).unwrap())),
        )
    }

    /// A write that outlives the time limit must not be reported as timed
    /// out, because it still lands and an agent that retries writes twice.
    /// With no time at all, an append lands, says what it did, and the next
    /// call sees exactly that: the anchor it echoed for the appended line
    /// takes a hash edit.
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: the test reads the file it checks directly"
    )]
    fn a_write_past_the_time_limit_lands_once_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("t.txt");
        std::fs::write(&file, "one\n").unwrap();
        let services = out_of_time(dir.path());

        let append = serde_json::json!({
            "files": [{ "path": "t.txt", "mode": "append", "content": "two\n" }],
        });
        let (text, is_error) = call_tool(&services, "tilth_write", &append);
        assert!(
            !is_error,
            "a write that landed was reported as failed:\n{text}"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\ntwo\n");

        let anchor = text
            .lines()
            .find_map(|l| l.strip_suffix("|two"))
            .unwrap_or_else(|| panic!("no anchor for the appended line in:\n{text}"));
        let edit = serde_json::json!({
            "files": [{ "path": "t.txt", "edits": [{ "start": anchor, "content": "three" }] }],
        });
        let (text, is_error) = call_tool(&services, "tilth_write", &edit);
        assert!(!is_error, "{text}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\nthree\n");
    }

    /// The blast-radius walk is the one part of a write the time limit
    /// bounds. Out of time, the edit lands and its section says the callers
    /// were not checked; with time, the same edit lists the caller.
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: the test reads the file it checks directly"
    )]
    fn a_hash_edit_past_the_time_limit_lands_without_its_blast_radius() {
        let edit_target = |services: &dyn Fn(&Path) -> Services| {
            let dir = tempfile::tempdir().unwrap();
            let lib = dir.path().join("lib.rs");
            std::fs::write(&lib, "pub fn target(x: u32) -> u32 {\n    x\n}\n").unwrap();
            std::fs::write(
                dir.path().join("user.rs"),
                "fn user() {\n    target(1);\n}\n",
            )
            .unwrap();
            let hash = crate::format::line_hash(b"pub fn target(x: u32) -> u32 {");
            let edit = serde_json::json!({
                "files": [{
                    "path": "lib.rs",
                    "edits": [{
                        "start": format!("1:{hash:03x}"),
                        "content": "pub fn target(x: u64) -> u64 {",
                    }],
                }],
            });
            let (text, is_error) = call_tool(&services(dir.path()), "tilth_write", &edit);
            assert!(!is_error, "{text}");
            assert!(
                std::fs::read_to_string(&lib)
                    .unwrap()
                    .starts_with("pub fn target(x: u64)"),
                "the edit did not land:\n{text}"
            );
            text
        };

        let text = edit_target(&out_of_time);
        assert!(
            text.contains(
                "── blast radius ──\ncallers of `target` not checked: \
                 the search ran past the 0s time limit (TILTH_TIMEOUT)\n"
            ),
            "{text}"
        );

        let text = edit_target(&|root| {
            Services::new(
                Config::default(),
                true,
                Some(ServerRoot::named(canonical::path(root).unwrap())),
            )
        });
        assert!(text.contains("user.rs:2"), "{text}");
        assert!(!text.contains("not checked"), "{text}");
    }

    /// #587: a call that times out stops its walk, so its thread ends. More
    /// such calls than the server refuses work at, one after another, leave
    /// it ready for the next; each used to hold its thread until its walk
    /// had run out.
    #[test]
    fn calls_whose_walks_stopped_leave_the_server_ready() {
        use crate::timeout::tests::{time_out_stalled_walk, wait_for_no_abandoned};
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn f() {}\n").unwrap();
        let services = Services::new(
            Config::default(),
            false,
            Some(ServerRoot::named(canonical::path(dir.path()).unwrap())),
        );
        let tracker = services.tracker();
        for _ in 0..=crate::timeout::MAX_ABANDONED_THREADS {
            let walk = time_out_stalled_walk(tracker);
            walk.go.send(()).unwrap();
            wait_for_no_abandoned(tracker);
        }
        let args = serde_json::json!({ "query": "fn f", "kind": "content" });
        let (text, is_error) = call_tool(&services, "tilth_search", &args);
        assert!(!is_error, "{text}");
        assert!(text.contains("a.rs"), "{text}");
    }

    // -- an argument a tool does not take (#513) ------------------------------

    /// The arguments a refusal says `tool` takes: the quoted names after
    /// its `takes`, on each line.
    fn named_in(refusal: &str, tool: &str) -> Vec<String> {
        refusal
            .lines()
            .flat_map(|line| {
                let (_, takes) = line
                    .split_once(&format!("; {tool} takes "))
                    .unwrap_or_else(|| panic!("not a refusal of {tool}: {line}"));
                takes
                    .split(", ")
                    .map(|name| name.trim_matches('"').to_string())
            })
            .collect()
    }

    /// Every tool refuses a name its schema does not list, before it does
    /// anything else, and names arguments the tool takes: the nearest of the
    /// same meaning, or every one when none is near.
    #[test]
    fn every_tool_refuses_an_argument_its_schema_does_not_list() {
        let dir = tempfile::tempdir().unwrap();
        let services = Services::new(Config::default(), true, Some(ServerRoot::named(dir.path())));
        for tool in tool_definitions(true) {
            let name = tool["name"].as_str().unwrap();
            let takes: Vec<&String> = tool["inputSchema"]["properties"]
                .as_object()
                .unwrap()
                .keys()
                .collect();
            for sent in ["zzz", "file", "ref", "type", "dir", "offset", "q"] {
                let arguments = serde_json::json!({ sent: "x" });
                let (text, is_error) = call_tool(&services, name, &arguments);
                assert!(is_error, "{name} {arguments}: {text}");
                assert!(
                    text.starts_with(&format!("unknown argument \"{sent}\"; {name} takes \"")),
                    "{name} {arguments}: {text}"
                );
                for named in named_in(&text, name) {
                    assert!(
                        takes.contains(&&named),
                        "{name} does not take {named}: {text}"
                    );
                }
            }
        }
        assert!(
            std::fs::read_dir(dir.path()).unwrap().next().is_none(),
            "a refused call wrote a file"
        );
    }

    /// The reproductions of #513, each refused with the argument it meant.
    #[test]
    fn each_reproduction_is_refused_with_the_argument_it_meant() {
        let services = Services::new(Config::default(), true, None);
        let rows = [
            (
                "tilth_diff",
                serde_json::json!({ "ref": "HEAD~1" }),
                "unknown argument \"ref\"; tilth_diff takes \"source\"",
            ),
            (
                "tilth_read",
                serde_json::json!({ "path": "/x/context.go", "offset": 100, "limit": 10 }),
                "unknown arguments \"limit\", \"offset\"; tilth_read takes \"section\"",
            ),
            (
                "tilth_search",
                serde_json::json!({ "query": "ServeHTTP", "type": "callers" }),
                "unknown argument \"type\"; tilth_search takes \"kind\"",
            ),
            (
                "tilth_search",
                serde_json::json!({ "query": "x", "path": "gin.go" }),
                "unknown argument \"path\"; tilth_search takes \"glob\"",
            ),
        ];
        for (tool, arguments, refusal) in rows {
            assert_eq!(
                call_tool(&services, tool, &arguments),
                (refusal.to_string(), true),
                "{tool} {arguments}"
            );
        }
    }

    /// Two unknown names with different nearest arguments, and one with
    /// none near, are refused in one answer, a line each.
    #[test]
    fn every_unknown_argument_is_refused_in_one_answer() {
        let services = Services::new(Config::default(), true, None);
        let arguments =
            serde_json::json!({ "query": "x", "type": "regex", "path": "a.go", "zzz": 1 });
        assert_eq!(
            call_tool(&services, "tilth_search", &arguments).0,
            "unknown argument \"path\"; tilth_search takes \"glob\"\n\
             unknown argument \"type\"; tilth_search takes \"kind\"\n\
             unknown argument \"zzz\"; tilth_search takes \"budget\", \"context\", \
             \"expand\", \"full\", \"gitignore\", \"glob\", \"kind\", \"query\", \"root\", \"scope\""
        );
    }

    /// A tool a mode does not offer is unknown, whatever its arguments.
    #[test]
    fn a_tool_the_mode_does_not_offer_is_unknown_before_its_arguments() {
        let services = Services::new(Config::default(), false, None);
        let arguments = serde_json::json!({ "zzz": 1 });
        assert_eq!(
            call_tool(&services, "tilth_write", &arguments),
            ("unknown tool: tilth_write".to_string(), true)
        );
    }

    /// An unknown name in a `files` entry, or in one of its `edits`, fails
    /// that file alone, in its own section.
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: the test reads the files it checks directly"
    )]
    fn an_unknown_name_in_an_entry_fails_that_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonical::path(dir.path()).unwrap();
        std::fs::write(root.join("e.txt"), "one\n").unwrap();
        let services = Services::new(Config::default(), true, Some(ServerRoot::named(&root)));
        let hash = crate::format::line_hash(b"one");
        let arguments = serde_json::json!({
            "files": [
                { "path": "a.txt", "mode": "overwrite", "contents": "a\n" },
                { "path": "e.txt", "edits": [{ "line": format!("1:{hash:03x}"), "content": "two" }] },
                { "file": "b.txt", "mode": "overwrite", "content": "b\n" },
                { "path": "c.txt", "mode": "overwrite", "content": "c\n" },
            ],
        });
        let (text, is_error) = call_tool(&services, "tilth_write", &arguments);
        assert!(!is_error, "{text}");
        for section in [
            "## e.txt\nerror: edit[0]: unknown argument \"line\"; edits[] takes \"start\"",
            "## a.txt\nerror: unknown argument \"contents\"; files[] takes \"content\"",
            "## files[2]\nerror: unknown argument \"file\"; files[] takes \"path\"",
        ] {
            assert!(text.contains(section), "no {section:?} in:\n{text}");
        }
        assert_eq!(std::fs::read_to_string(root.join("c.txt")).unwrap(), "c\n");
        assert_eq!(
            std::fs::read_to_string(root.join("e.txt")).unwrap(),
            "one\n"
        );
        assert!(!root.join("a.txt").exists() && !root.join("b.txt").exists());
    }

    /// `tilth_write` is an error when every file failed, whatever the way
    /// each failed, and not when one file was written.
    #[test]
    fn a_write_is_an_error_when_every_file_failed() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonical::path(dir.path()).unwrap();
        std::fs::write(root.join("old.txt"), "old\n").unwrap();
        let services = Services::new(Config::default(), true, Some(ServerRoot::named(root)));
        let exists = serde_json::json!({ "path": "old.txt", "mode": "overwrite", "content": "x" });
        let no_edits = serde_json::json!({ "path": "old.txt" });
        let outside =
            serde_json::json!({ "path": "/elsewhere/x.txt", "mode": "append", "content": "x" });
        let written = serde_json::json!({ "path": "new.txt", "mode": "append", "content": "x" });
        let rows = [
            (vec![&exists], true),
            (vec![&no_edits], true),
            (vec![&outside], true),
            (vec![&no_edits, &outside], true),
            (vec![&exists, &written], false),
            (vec![&written], false),
        ];
        for (files, failed) in rows {
            let arguments = serde_json::json!({ "files": files });
            let (text, is_error) = call_tool(&services, "tilth_write", &arguments);
            assert_eq!(is_error, failed, "{arguments}:\n{text}");
            if files.contains(&&exists) {
                assert!(
                    text.contains("error: "),
                    "{arguments}: no failure named in:\n{text}"
                );
            }
        }
    }
}

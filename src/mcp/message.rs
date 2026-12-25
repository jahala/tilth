//! The JSON-RPC messages between a client and the server: a request it reads,
//! and the one line of JSON each answer is.

use std::io::{self, Write};

use serde::Serialize;
use serde_json::Value;

/// A request that waits for its answer.
pub(super) struct Request {
    pub(super) id: Value,
    pub(super) method: String,
    pub(super) params: Value,
}

/// The answer to a request.
#[derive(Serialize)]
pub(super) struct Response {
    jsonrpc: &'static str,
    /// The request's own, or null when it could not be read.
    id: Value,
    #[serde(flatten)]
    outcome: Outcome,
}

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
enum Outcome {
    Result(Value),
    Error { code: i32, message: String },
}

impl Response {
    const fn new(id: Value, outcome: Outcome) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            outcome,
        }
    }

    pub(super) const fn result(id: Value, result: Value) -> Self {
        Self::new(id, Outcome::Result(result))
    }

    /// The answer to a line that is no JSON, or no UTF-8.
    pub(super) fn unreadable(error: &serde_json::Error) -> Self {
        let message = format!("parse error: {error}");
        let code = -32700;
        Self::new(Value::Null, Outcome::Error { code, message })
    }

    pub(super) fn unknown_method(request: &Request) -> Self {
        let message = format!("method not found: {}", request.method);
        let code = -32601;
        Self::new(request.id.clone(), Outcome::Error { code, message })
    }
}

/// Write `message` as one line of JSON, and flush it to the client.
pub(super) fn write_line(w: &mut impl Write, message: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *w, message)?;
    w.write_all(b"\n")?;
    w.flush()
}

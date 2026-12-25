//! A line the server cannot read as a message costs that message and not the
//! session, checked on the built binary.

use std::path::Path;

use serde_json::json;

use crate::server::{Server, request};

/// A host may send a string that is cut inside a character or is not UTF-8
/// at all, or JSON that is broken. Each gets the answer JSON-RPC has for it,
/// and the next request is answered.
#[test]
fn a_line_that_is_no_message_is_refused_and_the_next_is_answered() {
    let mut server = Server::at(Path::new(".")).live();
    let lines: [&[u8]; 2] = [
        b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\\u0020\xff\"}",
        b"{\"jsonrpc\":\"2.0\",\"id\":1,",
    ];
    for (id, line) in (2..).zip(lines) {
        server.send_line(line);
        let refused = server.next_line();
        assert_eq!(refused["error"]["code"], -32700, "{refused}");
        server.send(&request(id, "ping", &json!({})));
        assert_eq!(server.next_line()["id"], id);
    }
    server.close();
}

/// A client may end its lines as Windows does. An empty one is no message.
#[test]
fn a_line_may_end_in_a_carriage_return() {
    let mut server = Server::at(Path::new(".")).live();
    server.send_line(b"\r");
    server.send_line(format!("{}\r", request(1, "ping", &json!({}))).as_bytes());
    assert_eq!(server.next_line()["id"], 1);
    server.close();
}

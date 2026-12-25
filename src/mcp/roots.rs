//! The server's project root as the client names it: the `roots/list` requests
//! that ask for it, the folders an answer offers, and the root of a server
//! no client has named one for.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tilth_core::program::canonical;
use tilth_core::program::lang::package_root;

use super::message::write_line;
use crate::scope::ServerRoot;

/// The server's `roots/list` requests to the client. Only the newest counts:
/// the answer to an older one arrives as a response nothing waits for.
pub(super) struct RootsRequests {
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
    pub(super) fn new(wait: Duration) -> Self {
        Self {
            wait,
            sent: 0,
            owed: false,
            pending: None,
        }
    }

    /// Owe the client a request, sent by `send_owed`.
    pub(super) fn owe(&mut self) {
        self.owed = true;
    }

    /// Send the owed request, if one is owed.
    pub(super) fn send_owed(&mut self, w: &mut impl Write) -> io::Result<()> {
        if std::mem::take(&mut self.owed) {
            self.send(w)?;
        }
        Ok(())
    }

    /// Ask the client for its roots, in place of any request still
    /// unanswered.
    pub(super) fn send(&mut self, w: &mut impl Write) -> io::Result<()> {
        self.sent += 1;
        let id = Value::String(format!("tilth_roots_{}", self.sent));
        write_line(
            w,
            &json!({ "jsonrpc": "2.0", "id": id, "method": "roots/list" }),
        )?;
        self.pending = Some((id, Instant::now().checked_add(self.wait)));
        Ok(())
    }

    /// Whether `msg` answers the newest request.
    pub(super) fn is_answer(&self, msg: &Value) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|(id, _)| msg.get("id") == Some(id))
    }

    pub(super) fn answered(&mut self) {
        self.pending = None;
    }

    pub(super) fn unanswered(&self) -> bool {
        self.pending.is_some()
    }

    /// When tool calls stop waiting for the unanswered request, or `None`
    /// when there is none or the wait has no end.
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.pending.as_ref().and_then(|&(_, deadline)| deadline)
    }

    /// Whether a tool call that arrives at `now` waits for the answer.
    pub(super) fn waiting(&self, now: Instant) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|&(_, deadline)| deadline.is_none_or(|deadline| now < deadline))
    }
}

/// The root for a server launched in `dir`: the package around it, or `dir`
/// itself outside any package. A manifest in a folder that holds every
/// project, such as a `package.json` at home, makes no package of it.
pub(super) fn launch_root(dir: PathBuf, home: Option<&Path>) -> ServerRoot {
    package_root(&dir)
        .map(|package| ServerRoot::found(package.to_path_buf(), home))
        .filter(|package| package.wide().is_none())
        .unwrap_or_else(|| ServerRoot::found(dir, home))
}

/// `path` as a root: a directory the server can read, with its symlinks
/// resolved.
pub(super) fn readable_dir(path: &Path) -> io::Result<PathBuf> {
    let dir = canonical::path(path)?;
    std::fs::read_dir(&dir)?;
    Ok(dir)
}

/// Every root a roots/list answer offers, as a path. An entry without a `uri`
/// is no root MCP knows; its JSON stands for it, so that a note can name it.
pub(super) fn offered_roots(msg: &Value) -> Vec<PathBuf> {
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

#[cfg(test)]
mod tests {
    use super::*;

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
        let msg = json!({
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
        let msg = json!({
            "result": { "roots": [{ "uri": encoded }] }
        });
        assert_eq!(offered_roots(&msg), [space_dir]);
    }

    #[test]
    fn offered_roots_of_an_empty_list() {
        // Codex sends: {"result":{"roots":[]}}
        let msg = json!({
            "result": { "roots": [] }
        });
        assert_eq!(offered_roots(&msg), Vec::<PathBuf>::new());
    }

    #[test]
    fn offered_root_that_does_not_exist_is_kept() {
        let msg = json!({
            "result": { "roots": [{ "uri": "file:///nonexistent/path/that/does/not/exist" }] }
        });
        let path = Path::new("/nonexistent/path/that/does/not/exist");
        assert_eq!(offered_roots(&msg), [path]);
    }

    #[test]
    fn offered_roots_of_an_error() {
        let msg = json!({"error": {"code": -1, "message": "nope"}});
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
        let msg = json!({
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
        let msg = json!({
            "result": { "roots": [
                { "uri": "file:///nonexistent" },
                { "uri": uri },
            ]}
        });
        assert_eq!(offered_roots(&msg), [Path::new("/nonexistent"), tmp.path()]);
    }

    #[test]
    fn a_server_launched_inside_a_package_has_the_package_as_its_root() {
        let project = tempfile::tempdir().unwrap();
        let manifest = "[package]\nname = \"test\"";
        std::fs::write(project.path().join("Cargo.toml"), manifest).unwrap();
        let nested = project.path().join("src").join("deep").join("nested");
        std::fs::create_dir_all(&nested).unwrap();

        assert_eq!(launch_root(nested, None).dir(), project.path());
    }
}

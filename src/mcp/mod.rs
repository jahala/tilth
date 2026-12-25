//! The MCP server: JSON-RPC over stdio, one line a message.

use std::io::{self, BufRead};
use std::path::PathBuf;

use crossbeam_channel::{Receiver, RecvTimeoutError};

use crate::config::Config;

#[cfg(test)]
mod argument_tests;
#[cfg(test)]
mod call_tests;
mod calls;
mod connection;
mod message;
#[cfg(test)]
mod pinned_tests;
#[cfg(test)]
mod root_tests;
mod roots;
#[cfg(test)]
mod session_tests;
mod tools;

use connection::Connection;

// Sent to the LLM via the MCP `instructions` field during initialization.
// The strings live in prompts/mcp-base.md and prompts/mcp-edit.md so they can
// be versioned and rendered as Markdown. AGENTS.md is regenerated from the
// same files via scripts/regen-agents-md.sh, keeping the human-facing copy in
// lockstep with what MCP hosts receive in the `instructions` field.
const SERVER_INSTRUCTIONS: &str = include_str!("../../prompts/mcp-base.md");
const EDIT_MODE_EXTRA: &str = include_str!("../../prompts/mcp-edit.md");

/// What an agent reads of the server at the start of a session, opened by
/// `overview` when there is one.
fn instructions(edit_mode: bool, overview: Option<&str>) -> String {
    let overview = overview.map_or_else(String::new, |overview| format!("{overview}\n\n"));
    let extra = if edit_mode { EDIT_MODE_EXTRA } else { "" };
    format!("{overview}{SERVER_INSTRUCTIONS}{extra}")
}

/// MCP server over stdio, run with `config`. When `edit_mode` is true,
/// exposes `tilth_write` and switches `tilth_read` to hashline output format.
/// Read-only deployments (no `--edit`) omit `tilth_write` and its large
/// schema entirely, so they pay no edit-protocol context tax.
///
/// `scope` (`--scope`) names the project root, and without it the root is
/// the project around `launch_dir`, or the one the client names.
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
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: the MCP transport's one stdout writer, for JSON-RPC only"
    )]
    let stdout = io::stdout();
    let mut connection = Connection::new(config, edit_mode, scope, launch_dir, stdout.lock())?;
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

#[cfg(test)]
mod tests {
    use super::*;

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
            1291,
            "SERVER_INSTRUCTIONS byte count drifted from baseline"
        );
        assert!(
            SERVER_INSTRUCTIONS
                .starts_with("tilth — code intelligence MCP server. Replaces grep, cat, find, ls")
        );
        assert!(
            SERVER_INSTRUCTIONS
                .ends_with("DO NOT re-read files already shown in expanded search results.")
        );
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
        assert!(
            SERVER_INSTRUCTIONS.contains(
                "To check what changed, use tilth_diff instead of Bash(git diff/git log)."
            )
        );
        assert!(
            SERVER_INSTRUCTIONS.contains("DO NOT use Bash(git diff) or Bash(git log --patch).")
        );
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
        assert!(
            EDIT_MODE_EXTRA.ends_with(
                "DO NOT use the host Edit or Write tool. Use tilth_write for all writes."
            )
        );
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
}

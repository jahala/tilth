//! The MCP server, checked on the built binary: what a client sends it, and
//! what it answers.

mod escaping;
mod garden;
mod nesting;
#[cfg(unix)]
mod no_root;
#[cfg(feature = "panic-probe")]
mod panic;
mod repeat;
mod root;
mod server;
mod unreadable;

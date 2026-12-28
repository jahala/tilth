//! `tilth install <host>`: adds tilth's MCP server to a host's own config.

use std::path::{Path, PathBuf};
use std::{fs, io};

use thiserror::Error;
use tilth_core::program::{canonical, shown};

use crate::diag;
use crate::exit::Exit;

mod config;
mod hosts;

pub use config::ConfigError;

/// Why tilth was not added to a host.
#[derive(Debug, Error)]
pub enum InstallError {
    #[error("unknown host: {host}. Supported: {}", hosts())]
    UnknownHost { host: String },
    #[error("home directory not found ($HOME / $USERPROFILE)")]
    NoHome,
    /// Windows keeps the host's config under `%APPDATA%`, which is not set.
    #[error("APPDATA not set")]
    NoAppData,
    /// Where the host keeps `file` on this system is not known.
    #[error("{file} path unknown on this OS")]
    UnknownPlace { file: &'static str },
    /// The system refused to `action` the config file or its directory.
    #[error("failed to {action} {}: {source}", shown::path(path))]
    Io {
        action: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    /// The config is left as it is: tilth has no place in it.
    #[error("{}: {source}", shown::path(path))]
    Config { path: PathBuf, source: ConfigError },
}

impl InstallError {
    #[must_use]
    pub fn exit(&self) -> Exit {
        match self {
            Self::UnknownHost { .. } => Exit::Refused,
            Self::NoHome
            | Self::NoAppData
            | Self::UnknownPlace { .. }
            | Self::Io { .. }
            | Self::Config { .. } => Exit::Failed,
        }
    }

    /// The failure of `action` on `path`, once the system says why.
    fn io(action: &'static str, path: &Path) -> impl FnOnce(io::Error) -> Self {
        let path = path.to_path_buf();
        move |source| Self::Io {
            action,
            path,
            source,
        }
    }
}

/// The name of every host [`run`] takes, as a list to read.
#[must_use]
pub fn hosts() -> String {
    hosts::names().join(", ")
}

/// Adds tilth to the config of `host`, and says on stderr where that is. All
/// else in the config stays as its owner wrote it.
pub fn run(host: &str, edit: bool) -> Result<(), InstallError> {
    let host = hosts::find(host).ok_or_else(|| InstallError::UnknownHost {
        host: host.to_owned(),
    })?;
    let path = host.place.path()?;
    add_tilth(&path, &host.format, &server_command(edit))?;

    let mode = if edit { " (edit mode)" } else { "" };
    diag::emit(format_args!(
        "✓ tilth{mode} added to {}",
        shown::path(&path)
    ));
    if let Some(note) = host.place.note() {
        diag::emit(format_args!("  {note}"));
    }
    Ok(())
}

/// Writes tilth's entry into the config at `path`, which need not exist.
fn add_tilth(
    path: &Path,
    format: &config::Format,
    server: &config::Server,
) -> Result<(), InstallError> {
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder).map_err(InstallError::io("create", folder))?;
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: a host's own config file, at a path tilth names, never a walked one"
    )]
    let text = match fs::read_to_string(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        read => read.map_err(InstallError::io("read", path))?,
    };
    let text =
        config::with_tilth(&text, format, server).map_err(|source| InstallError::Config {
            path: path.to_path_buf(),
            source,
        })?;
    // The write renames a new file into place, which would put a file where
    // the owner keeps a link into their dotfiles.
    let file = canonical::path(path).unwrap_or_else(|_| path.to_path_buf());
    crate::util::atomic_write_bytes(&file, text.as_bytes()).map_err(InstallError::io("write", path))
}

/// How a host starts the server: this binary, or `npx tilth` where npm
/// installed it, since npm moves the binary at each update.
fn server_command(edit: bool) -> config::Server {
    let binary = std::env::current_exe().ok();
    let binary = binary.as_deref().and_then(Path::to_str).unwrap_or("tilth");
    let mut args = Vec::new();
    let command = if binary.contains("node_modules") {
        args.push("tilth");
        "npx"
    } else {
        binary
    };
    args.push("--mcp");
    if edit {
        args.push("--edit");
    }
    config::Server {
        command: command.to_owned(),
        args,
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;

    use super::*;
    use tilth_core::program::source::read_source;

    const JSON: config::Format = config::Format::Json("mcpServers");

    #[test]
    fn an_unknown_host_is_refused_with_every_host_there_is() {
        let words = run("nohost", false).unwrap_err().to_string();
        let hosts = words.strip_prefix("unknown host: nohost. Supported: ");
        assert_eq!(hosts, Some(super::hosts().as_str()));
        assert!(words.contains("claude-code, cursor, "), "{words}");
    }

    #[test]
    fn rovo_uses_an_explicit_stdio_transport() {
        let host = hosts::find("rovo").unwrap();
        let server = server_command(true);
        let text = config::with_tilth("{}", &host.format, &server).unwrap();
        let config: serde_json::Value = serde_json::from_str(&text).unwrap();
        let entry = &config["mcpServers"]["tilth"];
        assert_eq!(entry["transport"], "stdio");
        assert_eq!(entry["command"], server.command);
        assert_eq!(entry["args"], serde_json::json!(server.args));
    }

    #[test]
    fn a_config_tilth_cannot_read_stays_as_it_is() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("config.json");
        fs::write(&path, "{").unwrap();
        let error = add_tilth(&path, &JSON, &server_command(false)).unwrap_err();
        let start = format!("{}: invalid JSON: ", shown::path(&path));
        assert!(error.to_string().starts_with(&start), "{error}");
        assert_eq!(read_source(&path).unwrap().as_deref(), Some("{"));
    }

    #[test]
    fn a_config_that_cannot_be_read_carries_its_cause() {
        let folder = tempfile::tempdir().unwrap();
        // A folder is there, and is no file to read.
        let error = add_tilth(folder.path(), &JSON, &server_command(false)).unwrap_err();
        let start = format!("failed to read {}: ", shown::path(folder.path()));
        assert!(error.to_string().starts_with(&start), "{error}");
        let source = error.source().and_then(|e| e.downcast_ref::<io::Error>());
        assert!(source.is_some());
    }

    /// People keep their configs in a repository and link them from home.
    #[cfg(unix)]
    #[test]
    fn a_link_to_a_config_stays_a_link() {
        let folder = tempfile::tempdir().unwrap();
        let (kept, link) = (
            folder.path().join("kept.json"),
            folder.path().join("a.json"),
        );
        fs::write(&kept, "{}").unwrap();
        std::os::unix::fs::symlink(&kept, &link).unwrap();
        add_tilth(&link, &JSON, &server_command(true)).unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        let text = read_source(&kept).unwrap().unwrap();
        assert!(text.contains("--edit"), "{text}");
    }
}

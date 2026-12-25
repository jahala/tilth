use std::path::{Path, PathBuf};
use std::{fs, io};

use serde_json::{Value, json};
use thiserror::Error;
use tilth_core::program::shown;

use crate::diag;
use crate::exit::Exit;

// Supported MCP hosts and their config locations.
//
// Paths verified from official docs (2025):
//   claude-code:    ~/.claude.json                            (user scope)
//   cursor:         ~/.cursor/mcp.json                        (global)
//   windsurf:       ~/.codeium/windsurf/mcp_config.json       (global)
//   vscode:         .vscode/mcp.json                          (project scope)
//   claude-desktop: ~/Library/Application Support/Claude/...  (global)
//   opencode:       ~/.config/opencode/opencode.json          (user scope, local entry)
//   gemini:         ~/.gemini/settings.json                   (user scope)
//   codex:          ~/.codex/config.toml                      (user scope, TOML)
//   amp:            ~/.config/amp/settings.json                (user scope)
//   droid:          ~/.factory/mcp.json                        (user scope)
//   antigravity:    ~/.gemini/antigravity/mcp_config.json      (user scope)
//   antigravity-cli: ~/.gemini/config/mcp_config.json          (user scope; agy also reads .agents/mcp_config.json per project)
//   zed:            ~/.config/zed/settings.json                (user scope)
//   copilot-cli:    ~/.copilot/mcp-config.json                 (user scope)
//   augment:        ~/.augment/settings.json                   (user scope)
//   kiro:           ~/.kiro/settings/mcp.json                  (user scope)
//   kilo-code:      <globalStorage>/kilocode.kilo-code/...     (user scope)
//   cline:          <globalStorage>/saoudrizwan.claude-dev/... (user scope)
//   roo-code:       <globalStorage>/rooveterinaryinc.roo-cline/... (user scope)
//   trae:           .trae/mcp.json                             (project scope)
//   qwen-code:      ~/.qwen/settings.json                     (user scope)
//   crush:          ~/.config/crush/crush.json                 (user scope)
//   pi:             ~/.pi/agent/mcp.json                       (user scope)
const SUPPORTED_HOSTS: &[&str] = &[
    "claude-code",
    "cursor",
    "windsurf",
    "vscode",
    "claude-desktop",
    "opencode",
    "gemini",
    "codex",
    "amp",
    "droid",
    "antigravity",
    "antigravity-cli",
    "zed",
    "copilot-cli",
    "augment",
    "kiro",
    "kilo-code",
    "cline",
    "roo-code",
    "trae",
    "qwen-code",
    "crush",
    "pi",
];

/// Why tilth was not added to a host.
#[derive(Debug, Error)]
pub enum InstallError {
    #[error("unknown host: {host}. Supported: {}", SUPPORTED_HOSTS.join(", "))]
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
    #[error("invalid JSON in {}: {source}", shown::path(path))]
    InvalidJson {
        path: PathBuf,
        source: serde_json::Error,
    },
    /// The config is valid JSON, but `part` of it is no object to add to.
    #[error("{part} is not a JSON object")]
    NotAnObject { part: &'static str },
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
            | Self::InvalidJson { .. }
            | Self::NotAnObject { .. } => Exit::Failed,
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

/// The tilth server entry as JSON. Format depends on the host's [`ConfigFormat`] variant.
fn tilth_server_entry(edit: bool, format: &ConfigFormat) -> Value {
    let (command, args) = tilth_command_and_args(edit);
    match format {
        ConfigFormat::Json { .. } => json!({
            "command": command,
            "args": args
        }),
        ConfigFormat::JsonLocal { .. } => {
            let mut command_arr = vec![command];
            command_arr.extend(args);
            json!({
                "type": "local",
                "command": command_arr
            })
        }
        ConfigFormat::Toml => unreachable!("tilth_server_entry called for TOML host"),
    }
}

/// Write MCP config for the given host, preserving existing config.
pub fn run(host: &str, edit: bool) -> Result<(), InstallError> {
    let host_info = resolve_host(host)?;

    if let Some(parent) = host_info.path.parent() {
        fs::create_dir_all(parent).map_err(InstallError::io("create", parent))?;
    }

    match host_info.format {
        ConfigFormat::Json { .. } | ConfigFormat::JsonLocal { .. } => {
            write_json_config(&host_info, edit)?;
        }
        ConfigFormat::Toml => write_toml_config(&host_info, edit)?,
    }

    if edit {
        diag::emit(format_args!(
            "✓ tilth (edit mode) added to {}",
            shown::path(&host_info.path)
        ));
    } else {
        diag::emit(format_args!(
            "✓ tilth added to {}",
            shown::path(&host_info.path)
        ));
    }
    if let Some(note) = host_info.note {
        diag::emit(format_args!("  {note}"));
    }
    Ok(())
}

/// Write `content` to `path` atomically: write to a sibling temp file first,
/// then rename over the target so an interrupted write never truncates `path`.
fn atomic_write(path: &Path, content: &str) -> Result<(), InstallError> {
    crate::util::atomic_write_bytes(path, content.as_bytes())
        .map_err(InstallError::io("write", path))
}

#[expect(
    clippy::disallowed_methods,
    reason = "by design: a host's own config file, at a path tilth names, never a walked one"
)]
fn write_json_config(host_info: &HostInfo, edit: bool) -> Result<(), InstallError> {
    let servers_key = match host_info.format {
        ConfigFormat::Json { servers_key } | ConfigFormat::JsonLocal { servers_key } => servers_key,
        ConfigFormat::Toml => unreachable!("write_json_config called for TOML host"),
    };

    let mut config: Value = if host_info.path.exists() {
        let raw = fs::read_to_string(&host_info.path)
            .map_err(InstallError::io("read", &host_info.path))?;
        serde_json::from_str(&raw).map_err(|source| InstallError::InvalidJson {
            path: host_info.path.clone(),
            source,
        })?
    } else {
        json!({})
    };

    upsert_json_server(
        &mut config,
        servers_key,
        tilth_server_entry(edit, &host_info.format),
    )?;

    // `{:#}` is serde_json's pretty printer, the same one `to_string_pretty`
    // uses, without its impossible error.
    atomic_write(&host_info.path, &format!("{config:#}"))?;
    Ok(())
}

/// Writes a `[mcp_servers.tilth]` section into a TOML config file.
#[expect(
    clippy::disallowed_methods,
    reason = "by design: a host's own config file, at a path tilth names, never a walked one"
)]
fn write_toml_config(host_info: &HostInfo, edit: bool) -> Result<(), InstallError> {
    let (command, args) = tilth_command_and_args(edit);

    // Escape backslashes for TOML basic strings (Windows paths like C:\Users\...).
    let command_escaped = command.replace('\\', "\\\\");
    let args_toml: Vec<String> = args
        .iter()
        .map(|a| format!("\"{}\"", a.replace('\\', "\\\\")))
        .collect();
    let section = format!(
        "[mcp_servers.tilth]\ncommand = \"{command_escaped}\"\nargs = [{}]\n",
        args_toml.join(", ")
    );

    let existing = if host_info.path.exists() {
        fs::read_to_string(&host_info.path).map_err(InstallError::io("read", &host_info.path))?
    } else {
        String::new()
    };

    let output = upsert_toml_section(&existing, "[mcp_servers.tilth]", &section);

    atomic_write(&host_info.path, &output)?;
    Ok(())
}

/// Finds a TOML table header anchored to a line start (or the file start),
/// returning the byte offset of its opening `[`.
///
/// A bare substring search matches the header text inside a comment or string,
/// then splices from that offset and corrupts a hand-edited config. Anchoring to
/// `\n<header>` (or start-of-file) only matches a real table header.
fn find_section_start(text: &str, header: &str) -> Option<usize> {
    if text.starts_with(header) {
        return Some(0);
    }
    let needle = format!("\n{header}");
    text.find(&needle).map(|newline_at| newline_at + 1)
}

/// Replaces an existing `header` table with `section`, or appends `section`
/// (blank-line separated) when the table is absent. The match is line-anchored
/// via [`find_section_start`], and the section end is the next table header.
fn upsert_toml_section(existing: &str, header: &str, section: &str) -> String {
    let Some(start) = find_section_start(existing, header) else {
        let sep = if existing.is_empty() || existing.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        return format!("{existing}{sep}\n{section}");
    };

    let rest = &existing[start..];
    let end = start + toml_section_end(rest);
    format!("{}{}{}", &existing[..start], section, &existing[end..])
}

/// Byte offset (within `rest`, which starts at the current table header) of the
/// next top-level table header — a line-start `[` at array-bracket depth 0 and
/// outside any string. A bare "line starts with `[`" test cannot distinguish a
/// real header `[other]` from a multi-line array element like `["a", "b"],`, so
/// we track bracket nesting (skipping bracket characters inside strings and
/// comments). Returns `rest.len()` when no following header exists.
fn toml_section_end(rest: &str) -> usize {
    let bytes = rest.as_bytes();
    let mut depth: u32 = 0;
    let mut in_str: Option<u8> = None;
    let mut escaped = false;
    let mut at_line_start = true;
    let mut past_header_line = false;
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if let Some(quote) = in_str {
            if escaped {
                escaped = false;
            } else if c == b'\\' && quote == b'"' {
                escaped = true;
            } else if c == quote {
                in_str = None;
            }
            at_line_start = false;
            i += 1;
            continue;
        }
        match c {
            b'\n' => {
                at_line_start = true;
                past_header_line = true;
            }
            b'#' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'"' | b'\'' => {
                in_str = Some(c);
                at_line_start = false;
            }
            b'[' => {
                if at_line_start && depth == 0 && past_header_line {
                    return i;
                }
                depth += 1;
                at_line_start = false;
            }
            b']' => {
                depth = depth.saturating_sub(1);
                at_line_start = false;
            }
            _ if c.is_ascii_whitespace() => {}
            _ => at_line_start = false,
        }
        i += 1;
    }
    rest.len()
}

/// Returns (command, args) for the tilth MCP server entry.
fn tilth_command_and_args(edit: bool) -> (String, Vec<String>) {
    let mut mcp_args: Vec<String> = vec!["--mcp".into()];
    if edit {
        mcp_args.push("--edit".into());
    }

    let via_npm = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(|s| s.contains("node_modules")))
        .unwrap_or(false);

    if via_npm {
        let mut args = vec!["tilth".to_string()];
        args.extend(mcp_args);
        ("npx".into(), args)
    } else {
        let command = std::env::current_exe()
            .ok()
            .and_then(|p| p.to_str().map(String::from))
            .unwrap_or_else(|| "tilth".into());
        (command, mcp_args)
    }
}

#[derive(Debug)]
enum ConfigFormat {
    /// JSON with a configurable servers key, using standard {command, args} entry shape.
    Json { servers_key: &'static str },
    /// JSON with a configurable servers key, using opencode's local entry shape {type, command[]}.
    JsonLocal { servers_key: &'static str },
    /// TOML with `[mcp_servers.<name>]` sections.
    Toml,
}

struct HostInfo {
    path: PathBuf,
    format: ConfigFormat,
    /// Optional note printed after success.
    note: Option<&'static str>,
}

#[expect(
    clippy::too_many_lines,
    reason = "by design: one match arm per supported host; its length is the host table"
)]
fn resolve_host(host: &str) -> Result<HostInfo, InstallError> {
    let home = home_dir()?;

    match host {
        // Claude Code user scope: ~/.claude.json → mcpServers
        "claude-code" => Ok(HostInfo {
            path: home.join(".claude.json"),
            format: ConfigFormat::Json {
                servers_key: "mcpServers",
            },
            note: Some("User scope — available in all projects."),
        }),

        // Cursor global: ~/.cursor/mcp.json → mcpServers
        "cursor" => Ok(HostInfo {
            path: home.join(".cursor/mcp.json"),
            format: ConfigFormat::Json {
                servers_key: "mcpServers",
            },
            note: None,
        }),

        // Windsurf global: ~/.codeium/windsurf/mcp_config.json → mcpServers
        "windsurf" => Ok(HostInfo {
            path: home.join(".codeium/windsurf/mcp_config.json"),
            format: ConfigFormat::Json {
                servers_key: "mcpServers",
            },
            note: None,
        }),

        // VS Code project scope: .vscode/mcp.json → servers (NOT mcpServers)
        "vscode" => Ok(HostInfo {
            path: PathBuf::from(".vscode/mcp.json"),
            format: ConfigFormat::Json {
                servers_key: "servers",
            },
            note: Some("Project scope — run from your project root."),
        }),

        "claude-desktop" => Ok(HostInfo {
            path: claude_desktop_path()?,
            format: ConfigFormat::Json {
                servers_key: "mcpServers",
            },
            note: None,
        }),

        // OpenCode user scope: ~/.config/opencode/opencode.json → mcp (local entry shape)
        "opencode" => Ok(HostInfo {
            path: home.join(".config/opencode/opencode.json"),
            format: ConfigFormat::JsonLocal { servers_key: "mcp" },
            note: Some("User scope — available in all projects."),
        }),

        // Gemini CLI user scope: ~/.gemini/settings.json → mcpServers
        "gemini" => Ok(HostInfo {
            path: home.join(".gemini/settings.json"),
            format: ConfigFormat::Json {
                servers_key: "mcpServers",
            },
            note: Some("User scope — available in all projects."),
        }),

        // Codex CLI user scope: ~/.codex/config.toml → [mcp_servers.tilth] (TOML)
        "codex" => Ok(HostInfo {
            path: home.join(".codex/config.toml"),
            format: ConfigFormat::Toml,
            note: Some("User scope — available in all projects."),
        }),

        // Amp user scope: ~/.config/amp/settings.json → amp.mcpServers
        // Verified from official docs: https://ampcode.com/manual
        "amp" => Ok(HostInfo {
            path: home.join(".config/amp/settings.json"),
            format: ConfigFormat::Json {
                servers_key: "amp.mcpServers",
            },
            note: Some("User scope — available in all projects."),
        }),

        // Google Antigravity user scope: ~/.gemini/antigravity/mcp_config.json → mcpServers
        // Verified from official docs: https://antigravity.google/docs/mcp
        "antigravity" => Ok(HostInfo {
            path: home.join(".gemini/antigravity/mcp_config.json"),
            format: ConfigFormat::Json {
                servers_key: "mcpServers",
            },
            note: Some("User scope — available in all projects."),
        }),

        // Factory Droid user scope: ~/.factory/mcp.json → mcpServers
        // Verified from official docs: https://docs.factory.ai/cli/configuration/mcp
        // Antigravity CLI (agy) user scope: ~/.gemini/config/mcp_config.json → mcpServers.
        // The IDE keeps its own file under ~/.gemini/antigravity/ (the "antigravity" host);
        // the CLI reads the shared config dir, and a per-project .agents/mcp_config.json.
        "antigravity-cli" => Ok(HostInfo {
            path: home.join(".gemini/config/mcp_config.json"),
            format: ConfigFormat::Json {
                servers_key: "mcpServers",
            },
            note: Some("User scope — available in all projects."),
        }),
        "droid" => Ok(HostInfo {
            path: home.join(".factory/mcp.json"),
            format: ConfigFormat::Json {
                servers_key: "mcpServers",
            },
            note: Some("User scope — available in all projects."),
        }),

        // Zed user scope: ~/.config/zed/settings.json → context_servers (NOT mcpServers)
        // Verified from official docs: https://zed.dev/docs/ai/mcp
        "zed" => Ok(HostInfo {
            path: home.join(".config/zed/settings.json"),
            format: ConfigFormat::Json {
                servers_key: "context_servers",
            },
            note: Some("User scope — available in all projects."),
        }),

        // GitHub Copilot CLI user scope: ~/.copilot/mcp-config.json → mcpServers
        // Verified from official docs: https://docs.github.com/en/copilot/how-tos/copilot-cli/customize-copilot/add-mcp-servers
        "copilot-cli" => Ok(HostInfo {
            path: home.join(".copilot/mcp-config.json"),
            format: ConfigFormat::Json {
                servers_key: "mcpServers",
            },
            note: Some("User scope — available in all projects."),
        }),

        // AugmentCode user scope: ~/.augment/settings.json → mcpServers
        // Verified from official docs: https://docs.augmentcode.com/cli/integrations
        "augment" => Ok(HostInfo {
            path: home.join(".augment/settings.json"),
            format: ConfigFormat::Json {
                servers_key: "mcpServers",
            },
            note: Some("User scope — available in all projects."),
        }),

        // Kiro user scope: ~/.kiro/settings/mcp.json → mcpServers
        // Verified from official docs: https://kiro.dev/docs/mcp/configuration/
        "kiro" => Ok(HostInfo {
            path: home.join(".kiro/settings/mcp.json"),
            format: ConfigFormat::Json {
                servers_key: "mcpServers",
            },
            note: Some("User scope — available in all projects."),
        }),

        // Kilo Code (VS Code extension): globalStorage → mcpServers
        // Verified from official docs: https://kilo.ai/docs/automate/mcp/using-in-kilo-code
        "kilo-code" => Ok(HostInfo {
            path: vscode_global_storage_path("kilocode.kilo-code", "mcp_settings.json")?,
            format: ConfigFormat::Json {
                servers_key: "mcpServers",
            },
            note: None,
        }),

        // Cline (VS Code extension): globalStorage → mcpServers
        // Verified from official docs: https://docs.cline.bot/mcp-servers/configuring-mcp-servers
        "cline" => Ok(HostInfo {
            path: vscode_global_storage_path("saoudrizwan.claude-dev", "cline_mcp_settings.json")?,
            format: ConfigFormat::Json {
                servers_key: "mcpServers",
            },
            note: None,
        }),

        // Roo Code (VS Code extension): globalStorage → mcpServers
        // Verified from official docs: https://docs.roocode.com/features/mcp/using-mcp-in-roo
        "roo-code" => Ok(HostInfo {
            path: vscode_global_storage_path("rooveterinaryinc.roo-cline", "mcp_settings.json")?,
            format: ConfigFormat::Json {
                servers_key: "mcpServers",
            },
            note: None,
        }),

        // Trae project scope: .trae/mcp.json → mcpServers
        // Verified from official docs: https://docs.trae.ai/ide/add-mcp-servers
        "trae" => Ok(HostInfo {
            path: PathBuf::from(".trae/mcp.json"),
            format: ConfigFormat::Json {
                servers_key: "mcpServers",
            },
            note: Some("Project scope — run from your project root."),
        }),

        // Qwen Code user scope: ~/.qwen/settings.json → mcpServers
        // Verified from official docs: https://qwenlm.github.io/qwen-code-docs/en/users/features/mcp/
        "qwen-code" => Ok(HostInfo {
            path: home.join(".qwen/settings.json"),
            format: ConfigFormat::Json {
                servers_key: "mcpServers",
            },
            note: Some("User scope — available in all projects."),
        }),

        // Crush user scope: ~/.config/crush/crush.json → mcp (NOT mcpServers)
        // Verified from official docs: https://github.com/charmbracelet/crush
        "crush" => Ok(HostInfo {
            path: home.join(".config/crush/crush.json"),
            format: ConfigFormat::Json { servers_key: "mcp" },
            note: Some("User scope — available in all projects."),
        }),

        // Pi coding agent user scope: ~/.pi/agent/mcp.json → mcpServers
        // Verified from: https://github.com/badlogic/pi-mono/issues/563
        "pi" => Ok(HostInfo {
            path: home.join(".pi/agent/mcp.json"),
            format: ConfigFormat::Json {
                servers_key: "mcpServers",
            },
            note: Some("User scope — available in all projects."),
        }),

        _ => Err(InstallError::UnknownHost {
            host: host.to_string(),
        }),
    }
}

/// Cross-platform home-directory lookup.
fn home_dir() -> Result<PathBuf, InstallError> {
    home::home_dir().ok_or(InstallError::NoHome)
}

/// The Windows roaming application-data folder, `%APPDATA%`.
#[cfg(target_os = "windows")]
fn appdata_dir() -> Result<PathBuf, InstallError> {
    crate::config::env_var("APPDATA")
        .map(PathBuf::from)
        .ok_or(InstallError::NoAppData)
}

/// Merge a tilth server entry into a JSON config under the given servers key.
/// Extracted for testability — used by `write_json_config` and unit tests.
fn upsert_json_server(
    config: &mut Value,
    servers_key: &'static str,
    entry: Value,
) -> Result<(), InstallError> {
    config
        .as_object_mut()
        .ok_or(InstallError::NotAnObject {
            part: "config root",
        })?
        .entry(servers_key)
        .or_insert(json!({}))
        .as_object_mut()
        .ok_or(InstallError::NotAnObject { part: servers_key })?
        .insert("tilth".into(), entry);
    Ok(())
}

/// Returns the VS Code globalStorage path for a given extension and settings filename.
fn vscode_global_storage_path(extension_id: &str, filename: &str) -> Result<PathBuf, InstallError> {
    let base = vscode_global_storage_base()?;
    Ok(base.join(extension_id).join("settings").join(filename))
}

fn vscode_global_storage_base() -> Result<PathBuf, InstallError> {
    #[cfg(target_os = "macos")]
    {
        let home = home_dir()?;
        Ok(home.join("Library/Application Support/Code/User/globalStorage"))
    }

    #[cfg(target_os = "windows")]
    {
        Ok(appdata_dir()?.join("Code/User/globalStorage"))
    }

    #[cfg(target_os = "linux")]
    {
        let home = home_dir()?;
        Ok(home.join(".config/Code/User/globalStorage"))
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        Err(InstallError::UnknownPlace {
            file: "VS Code globalStorage",
        })
    }
}

fn claude_desktop_path() -> Result<PathBuf, InstallError> {
    #[cfg(target_os = "macos")]
    {
        let home = home_dir()?;
        Ok(home.join("Library/Application Support/Claude/claude_desktop_config.json"))
    }

    #[cfg(target_os = "windows")]
    {
        Ok(appdata_dir()?.join("Claude/claude_desktop_config.json"))
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Err(InstallError::UnknownPlace {
            file: "claude-desktop config",
        })
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;

    use super::*;

    const TILTH_HEADER: &str = "[mcp_servers.tilth]";

    #[test]
    fn toml_section_appended_when_absent() {
        let out = upsert_toml_section(
            "[other]\nk = 1\n",
            TILTH_HEADER,
            "[mcp_servers.tilth]\ncommand = \"x\"\n",
        );
        assert!(out.contains("[other]"));
        assert!(out.contains("[mcp_servers.tilth]\ncommand = \"x\""));
    }

    #[test]
    fn toml_header_in_comment_is_not_spliced() {
        let existing = "# legacy note about [mcp_servers.tilth] kept for humans\n[other]\nk = 1\n";
        let out = upsert_toml_section(
            existing,
            TILTH_HEADER,
            "[mcp_servers.tilth]\ncommand = \"x\"\n",
        );
        assert!(
            out.contains("# legacy note about [mcp_servers.tilth] kept for humans"),
            "comment corrupted by a substring splice: {out:?}"
        );
        assert!(out.contains("[other]"));
        assert!(out.contains("command = \"x\""));
    }

    #[test]
    fn toml_section_replaced_at_line_start() {
        let existing = "[mcp_servers.tilth]\ncommand = \"old\"\nargs = []\n[other]\nk = 1\n";
        let out = upsert_toml_section(
            existing,
            TILTH_HEADER,
            "[mcp_servers.tilth]\ncommand = \"new\"\n",
        );
        assert!(out.contains("command = \"new\""));
        assert!(!out.contains("\"old\""), "old section not removed: {out:?}");
        assert!(out.contains("[other]"));
    }

    #[test]
    fn toml_section_replaced_at_start_of_file() {
        let existing = "[mcp_servers.tilth]\ncommand = \"old\"\n";
        let out = upsert_toml_section(
            existing,
            TILTH_HEADER,
            "[mcp_servers.tilth]\ncommand = \"new\"\n",
        );
        assert!(out.contains("\"new\""));
        assert!(!out.contains("\"old\""));
    }

    #[test]
    fn toml_section_replacement_handles_multiline_arrays_before_next_table() {
        let existing = "[mcp_servers.tilth]\ncommand = \"old\"\nargs = [\n  \"old-a\",\n  \"old-b\",\n]\n[other]\nk = 1\n";
        let out = upsert_toml_section(
            existing,
            TILTH_HEADER,
            "[mcp_servers.tilth]\ncommand = \"new\"\nargs = [\"new\"]\n",
        );

        assert_eq!(
            out,
            "[mcp_servers.tilth]\ncommand = \"new\"\nargs = [\"new\"]\n[other]\nk = 1\n"
        );
    }

    #[test]
    fn toml_section_end_not_truncated_by_value_starting_with_bracket() {
        // A value line that starts with '[' (array-of-arrays element) must NOT
        // be treated as a table header when finding the section end.
        let existing = "[mcp_servers.tilth]\ncommand = \"old\"\nmatrix = [\n[\"a\", \"b\"],\n[\"c\"],\n]\n[other]\nk = 1\n";
        let out = upsert_toml_section(
            existing,
            TILTH_HEADER,
            "[mcp_servers.tilth]\ncommand = \"new\"\n",
        );
        assert_eq!(
            out, "[mcp_servers.tilth]\ncommand = \"new\"\n[other]\nk = 1\n",
            "section end was truncated by a value line starting with '[': {out:?}"
        );
    }

    #[test]
    fn toml_section_end_unmatched_bracket_does_not_go_negative() {
        // An unmatched ']' in a hand-edited config must not drive depth negative
        // and must not truncate the rewritten section.
        let existing = "[mcp_servers.tilth]\ncommand = \"old\"\nbad = ]\n[other]\nk = 1\n";
        let out = upsert_toml_section(
            existing,
            TILTH_HEADER,
            "[mcp_servers.tilth]\ncommand = \"new\"\n",
        );
        // The [other] table must still be present — section must not be truncated
        // by a depth that went negative on the unmatched ']'.
        assert!(
            out.contains("[other]"),
            "[other] was lost — unmatched ']' drove depth negative: {out:?}"
        );
        assert!(
            out.contains("command = \"new\""),
            "new section not written: {out:?}"
        );
    }

    #[test]
    fn antigravity_cli_resolve_host() {
        let info = resolve_host("antigravity-cli").expect("antigravity-cli should resolve");
        assert!(
            info.path.ends_with(".gemini/config/mcp_config.json"),
            "path should end with .gemini/config/mcp_config.json, got: {}",
            shown::path(&info.path)
        );
        match info.format {
            ConfigFormat::Json { servers_key } => assert_eq!(servers_key, "mcpServers"),
            ConfigFormat::JsonLocal { .. } => {
                panic!("antigravity-cli should use Json format, not JsonLocal")
            }
            ConfigFormat::Toml => panic!("antigravity-cli should use JSON format, not TOML"),
        }
    }

    #[test]
    fn amp_resolve_host() {
        let info = resolve_host("amp").expect("amp should resolve");
        assert!(
            info.path.ends_with(".config/amp/settings.json"),
            "path should end with .config/amp/settings.json, got: {}",
            shown::path(&info.path)
        );
        match info.format {
            ConfigFormat::Json { servers_key } => {
                assert_eq!(servers_key, "amp.mcpServers");
            }
            ConfigFormat::JsonLocal { .. } => panic!("amp should use Json format, not JsonLocal"),
            ConfigFormat::Toml => panic!("amp should use JSON format, not TOML"),
        }
    }

    #[test]
    fn amp_dotted_key_is_literal_not_nested() {
        let mut config = json!({});
        let entry = json!({"command": "tilth", "args": ["--mcp"]});
        upsert_json_server(&mut config, "amp.mcpServers", entry).unwrap();

        // Top-level key must be the literal "amp.mcpServers"
        assert!(
            config.get("amp.mcpServers").is_some(),
            "should have literal top-level key 'amp.mcpServers'"
        );
        // Must NOT create a nested "amp" object
        assert!(
            config.get("amp").is_none(),
            "should NOT have a nested 'amp' key"
        );
        // Verify tilth entry is inside
        assert_eq!(config["amp.mcpServers"]["tilth"]["command"], json!("tilth"));
    }

    #[test]
    fn amp_preserves_unrelated_config() {
        let mut config = json!({
            "amp.theme": "dark",
            "amp.mcpServers": {
                "other": {"command": "foo", "args": []}
            }
        });
        let entry = json!({"command": "tilth", "args": ["--mcp"]});
        upsert_json_server(&mut config, "amp.mcpServers", entry).unwrap();

        assert_eq!(config["amp.theme"], json!("dark"));
        assert_eq!(config["amp.mcpServers"]["other"]["command"], json!("foo"));
        assert!(config["amp.mcpServers"]["tilth"].is_object());
    }

    #[test]
    fn amp_overwrites_existing_tilth() {
        let mut config = json!({
            "amp.mcpServers": {
                "tilth": {"command": "old", "args": ["--old"]}
            }
        });
        let entry = json!({"command": "tilth", "args": ["--mcp"]});
        upsert_json_server(&mut config, "amp.mcpServers", entry).unwrap();

        assert_eq!(config["amp.mcpServers"]["tilth"]["args"], json!(["--mcp"]));
    }

    #[test]
    fn amp_error_when_servers_key_not_object() {
        let mut config = json!({"amp.mcpServers": []});
        let entry = json!({"command": "tilth", "args": ["--mcp"]});
        let err = upsert_json_server(&mut config, "amp.mcpServers", entry).unwrap_err();
        assert!(
            err.to_string()
                .contains("amp.mcpServers is not a JSON object"),
            "error should mention the key, got: {err}"
        );
    }

    #[test]
    fn droid_resolve_host() {
        let info = resolve_host("droid").expect("droid should resolve");
        assert!(
            info.path.ends_with(".factory/mcp.json"),
            "path should end with .factory/mcp.json, got: {}",
            shown::path(&info.path)
        );
        match info.format {
            ConfigFormat::Json { servers_key } => {
                assert_eq!(servers_key, "mcpServers");
            }
            ConfigFormat::JsonLocal { .. } => panic!("droid should use Json format, not JsonLocal"),
            ConfigFormat::Toml => panic!("droid should use JSON format, not TOML"),
        }
    }

    #[test]
    fn droid_preserves_existing_servers() {
        let mut config = json!({
            "mcpServers": {
                "playwright": {"command": "npx", "args": ["-y", "@playwright/mcp@latest"]}
            }
        });
        let entry = json!({"command": "tilth", "args": ["--mcp"]});
        upsert_json_server(&mut config, "mcpServers", entry).unwrap();

        assert_eq!(config["mcpServers"]["playwright"]["command"], json!("npx"));
        assert!(config["mcpServers"]["tilth"].is_object());
    }

    #[test]
    fn unknown_host_error_includes_droid() {
        let err = resolve_host("nope")
            .err()
            .expect("unknown host should return an error");
        assert!(
            err.to_string().contains("droid"),
            "error should list droid in supported hosts, got: {err}"
        );
    }

    #[test]
    fn antigravity_resolve_host() {
        let info = resolve_host("antigravity").expect("antigravity should resolve");
        assert!(
            info.path.ends_with(".gemini/antigravity/mcp_config.json"),
            "path should end with .gemini/antigravity/mcp_config.json, got: {}",
            shown::path(&info.path)
        );
        match info.format {
            ConfigFormat::Json { servers_key } => {
                assert_eq!(servers_key, "mcpServers");
            }
            ConfigFormat::JsonLocal { .. } => {
                panic!("antigravity should use Json format, not JsonLocal")
            }
            ConfigFormat::Toml => panic!("antigravity should use JSON format, not TOML"),
        }
    }

    #[test]
    fn antigravity_preserves_existing_servers() {
        let mut config = json!({
            "mcpServers": {
                "firebase": {"command": "npx", "args": ["-y", "firebase-tools@latest", "mcp"]}
            }
        });
        let entry = json!({"command": "tilth", "args": ["--mcp"]});
        upsert_json_server(&mut config, "mcpServers", entry).unwrap();

        assert_eq!(config["mcpServers"]["firebase"]["command"], json!("npx"));
        assert!(config["mcpServers"]["tilth"].is_object());
    }

    #[test]
    fn unknown_host_error_includes_antigravity() {
        let err = resolve_host("nope")
            .err()
            .expect("unknown host should return an error");
        assert!(
            err.to_string().contains("antigravity"),
            "error should list antigravity in supported hosts, got: {err}"
        );
    }

    #[test]
    fn zed_resolve_host() {
        let info = resolve_host("zed").expect("zed should resolve");
        assert!(
            info.path.ends_with(".config/zed/settings.json"),
            "path should end with .config/zed/settings.json, got: {}",
            shown::path(&info.path)
        );
        match info.format {
            ConfigFormat::Json { servers_key } => {
                assert_eq!(servers_key, "context_servers");
            }
            ConfigFormat::JsonLocal { .. } => panic!("zed should use Json format, not JsonLocal"),
            ConfigFormat::Toml => panic!("zed should use JSON format, not TOML"),
        }
    }

    #[test]
    fn zed_uses_context_servers_not_mcp_servers() {
        let mut config = json!({});
        let entry = json!({"command": "tilth", "args": ["--mcp"]});
        upsert_json_server(&mut config, "context_servers", entry).unwrap();

        assert!(config.get("context_servers").is_some());
        assert!(config.get("mcpServers").is_none());
        assert_eq!(
            config["context_servers"]["tilth"]["command"],
            json!("tilth")
        );
    }

    #[test]
    fn copilot_cli_resolve_host() {
        let info = resolve_host("copilot-cli").expect("copilot-cli should resolve");
        assert!(
            info.path.ends_with(".copilot/mcp-config.json"),
            "path should end with .copilot/mcp-config.json, got: {}",
            shown::path(&info.path)
        );
        match info.format {
            ConfigFormat::Json { servers_key } => {
                assert_eq!(servers_key, "mcpServers");
            }
            ConfigFormat::JsonLocal { .. } => {
                panic!("copilot-cli should use Json format, not JsonLocal")
            }
            ConfigFormat::Toml => panic!("copilot-cli should use JSON format, not TOML"),
        }
    }

    #[test]
    fn augment_resolve_host() {
        let info = resolve_host("augment").expect("augment should resolve");
        assert!(
            info.path.ends_with(".augment/settings.json"),
            "path should end with .augment/settings.json, got: {}",
            shown::path(&info.path)
        );
        match info.format {
            ConfigFormat::Json { servers_key } => {
                assert_eq!(servers_key, "mcpServers");
            }
            ConfigFormat::JsonLocal { .. } => {
                panic!("augment should use Json format, not JsonLocal")
            }
            ConfigFormat::Toml => panic!("augment should use JSON format, not TOML"),
        }
    }

    #[test]
    fn kiro_resolve_host() {
        let info = resolve_host("kiro").expect("kiro should resolve");
        assert!(
            info.path.ends_with(".kiro/settings/mcp.json"),
            "path should end with .kiro/settings/mcp.json, got: {}",
            shown::path(&info.path)
        );
        match info.format {
            ConfigFormat::Json { servers_key } => {
                assert_eq!(servers_key, "mcpServers");
            }
            ConfigFormat::JsonLocal { .. } => panic!("kiro should use Json format, not JsonLocal"),
            ConfigFormat::Toml => panic!("kiro should use JSON format, not TOML"),
        }
    }

    #[test]
    fn kilo_code_resolve_host() {
        let info = resolve_host("kilo-code").expect("kilo-code should resolve");
        let path_str = info.path.to_str().unwrap();
        assert!(
            path_str.contains("kilocode.kilo-code") && path_str.contains("mcp_settings.json"),
            "path should contain kilocode.kilo-code and mcp_settings.json, got: {path_str}",
        );
        match info.format {
            ConfigFormat::Json { servers_key } => {
                assert_eq!(servers_key, "mcpServers");
            }
            ConfigFormat::JsonLocal { .. } => {
                panic!("kilo-code should use Json format, not JsonLocal")
            }
            ConfigFormat::Toml => panic!("kilo-code should use JSON format, not TOML"),
        }
    }

    #[test]
    fn cline_resolve_host() {
        let info = resolve_host("cline").expect("cline should resolve");
        let path_str = info.path.to_str().unwrap();
        assert!(
            path_str.contains("saoudrizwan.claude-dev")
                && path_str.contains("cline_mcp_settings.json"),
            "path should contain saoudrizwan.claude-dev and cline_mcp_settings.json, got: {path_str}",
        );
        match info.format {
            ConfigFormat::Json { servers_key } => {
                assert_eq!(servers_key, "mcpServers");
            }
            ConfigFormat::JsonLocal { .. } => panic!("cline should use Json format, not JsonLocal"),
            ConfigFormat::Toml => panic!("cline should use JSON format, not TOML"),
        }
    }

    #[test]
    fn roo_code_resolve_host() {
        let info = resolve_host("roo-code").expect("roo-code should resolve");
        let path_str = info.path.to_str().unwrap();
        assert!(
            path_str.contains("rooveterinaryinc.roo-cline")
                && path_str.contains("mcp_settings.json"),
            "path should contain rooveterinaryinc.roo-cline and mcp_settings.json, got: {path_str}",
        );
        match info.format {
            ConfigFormat::Json { servers_key } => {
                assert_eq!(servers_key, "mcpServers");
            }
            ConfigFormat::JsonLocal { .. } => {
                panic!("roo-code should use Json format, not JsonLocal")
            }
            ConfigFormat::Toml => panic!("roo-code should use JSON format, not TOML"),
        }
    }

    #[test]
    fn trae_resolve_host() {
        let info = resolve_host("trae").expect("trae should resolve");
        assert!(
            info.path.ends_with(".trae/mcp.json"),
            "path should end with .trae/mcp.json, got: {}",
            shown::path(&info.path)
        );
        match info.format {
            ConfigFormat::Json { servers_key } => {
                assert_eq!(servers_key, "mcpServers");
            }
            ConfigFormat::JsonLocal { .. } => panic!("trae should use Json format, not JsonLocal"),
            ConfigFormat::Toml => panic!("trae should use JSON format, not TOML"),
        }
        assert_eq!(
            info.note,
            Some("Project scope — run from your project root.")
        );
    }

    #[test]
    fn qwen_code_resolve_host() {
        let info = resolve_host("qwen-code").expect("qwen-code should resolve");
        assert!(
            info.path.ends_with(".qwen/settings.json"),
            "path should end with .qwen/settings.json, got: {}",
            shown::path(&info.path)
        );
        match info.format {
            ConfigFormat::Json { servers_key } => {
                assert_eq!(servers_key, "mcpServers");
            }
            ConfigFormat::JsonLocal { .. } => {
                panic!("qwen-code should use Json format, not JsonLocal")
            }
            ConfigFormat::Toml => panic!("qwen-code should use JSON format, not TOML"),
        }
    }

    #[test]
    fn crush_resolve_host() {
        let info = resolve_host("crush").expect("crush should resolve");
        assert!(
            info.path.ends_with(".config/crush/crush.json"),
            "path should end with .config/crush/crush.json, got: {}",
            shown::path(&info.path)
        );
        match info.format {
            ConfigFormat::Json { servers_key } => {
                assert_eq!(servers_key, "mcp");
            }
            ConfigFormat::JsonLocal { .. } => panic!("crush should use Json format, not JsonLocal"),
            ConfigFormat::Toml => panic!("crush should use JSON format, not TOML"),
        }
    }

    #[test]
    fn crush_uses_mcp_not_mcp_servers() {
        let mut config = json!({});
        let entry = json!({"command": "tilth", "args": ["--mcp"]});
        upsert_json_server(&mut config, "mcp", entry).unwrap();

        assert!(config.get("mcp").is_some());
        assert!(config.get("mcpServers").is_none());
        assert_eq!(config["mcp"]["tilth"]["command"], json!("tilth"));
    }

    #[test]
    fn pi_resolve_host() {
        let info = resolve_host("pi").expect("pi should resolve");
        assert!(
            info.path.ends_with(".pi/agent/mcp.json"),
            "path should end with .pi/agent/mcp.json, got: {}",
            shown::path(&info.path)
        );
        match info.format {
            ConfigFormat::Json { servers_key } => {
                assert_eq!(servers_key, "mcpServers");
            }
            ConfigFormat::JsonLocal { .. } => panic!("pi should use Json format, not JsonLocal"),
            ConfigFormat::Toml => panic!("pi should use JSON format, not TOML"),
        }
    }

    #[test]
    fn unknown_host_error_includes_amp() {
        let err = resolve_host("nope")
            .err()
            .expect("unknown host should return an error");
        assert!(
            err.to_string().contains("amp"),
            "error should list amp in supported hosts, got: {err}"
        );
    }

    #[test]
    fn opencode_resolve_host() {
        let info = resolve_host("opencode").expect("opencode should resolve");
        assert!(
            info.path.ends_with(".config/opencode/opencode.json"),
            "path should end with .config/opencode/opencode.json, got: {}",
            shown::path(&info.path)
        );
        match info.format {
            ConfigFormat::JsonLocal { servers_key } => {
                assert_eq!(servers_key, "mcp");
            }
            ConfigFormat::Json { .. } => panic!("opencode should use JsonLocal format, not Json"),
            ConfigFormat::Toml => panic!("opencode should use JSON format, not TOML"),
        }
    }

    #[test]
    fn opencode_entry_uses_local_shape() {
        let entry = tilth_server_entry(false, &ConfigFormat::JsonLocal { servers_key: "mcp" });
        assert_eq!(entry["type"], json!("local"));
        assert!(entry["command"].is_array());
        assert!(entry.get("args").is_none());
    }

    #[test]
    fn opencode_entry_with_edit() {
        let entry = tilth_server_entry(true, &ConfigFormat::JsonLocal { servers_key: "mcp" });
        assert_eq!(entry["type"], json!("local"));
        let cmd = entry["command"].as_array().unwrap();
        assert!(cmd.iter().any(|v| v == "--edit"));
        assert!(cmd.iter().any(|v| v == "--mcp"));
    }

    #[test]
    fn standard_entry_format() {
        let entry = tilth_server_entry(
            false,
            &ConfigFormat::Json {
                servers_key: "mcpServers",
            },
        );
        assert!(entry.get("type").is_none());
        assert!(entry["command"].is_string());
        assert!(entry["args"].is_array());
    }

    #[test]
    fn opencode_upserts_under_mcp_key() {
        let mut config = json!({});
        let entry = tilth_server_entry(false, &ConfigFormat::JsonLocal { servers_key: "mcp" });
        upsert_json_server(&mut config, "mcp", entry).unwrap();

        assert!(config.get("mcp").is_some());
        assert!(config.get("mcpServers").is_none());
        assert_eq!(config["mcp"]["tilth"]["type"], json!("local"));
        assert!(config["mcp"]["tilth"]["command"].is_array());
    }

    /// A host whose config is the file at `path`.
    fn host_at(path: PathBuf) -> HostInfo {
        HostInfo {
            path,
            format: ConfigFormat::Json {
                servers_key: "mcpServers",
            },
            note: None,
        }
    }

    #[test]
    fn each_failure_has_its_words() {
        let dir = tempfile::tempdir().unwrap();
        let config = |name: &str, text: &str| {
            let path = dir.path().join(name);
            fs::write(&path, text).unwrap();
            write_json_config(&host_at(path), false).unwrap_err()
        };
        let rows = [
            (
                resolve_host("nohost").err().unwrap(),
                format!(
                    "unknown host: nohost. Supported: {}",
                    SUPPORTED_HOSTS.join(", ")
                ),
            ),
            (
                config("list.json", "[]"),
                "config root is not a JSON object".into(),
            ),
            (
                config("key.json", r#"{"mcpServers": []}"#),
                "mcpServers is not a JSON object".into(),
            ),
            // No system a test runs on gives these.
            (
                InstallError::NoHome,
                "home directory not found ($HOME / $USERPROFILE)".into(),
            ),
            (InstallError::NoAppData, "APPDATA not set".into()),
            (
                InstallError::UnknownPlace {
                    file: "claude-desktop config",
                },
                "claude-desktop config path unknown on this OS".into(),
            ),
        ];
        for (error, words) in rows {
            assert_eq!(error.to_string(), words);
            assert!(error.source().is_none(), "{error:?}");
        }
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: a test makes the system fail a read, to compare its words"
    )]
    fn a_config_that_cannot_be_read_or_written_carries_its_cause() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let shown = shown::path(&path).to_string();
        fs::write(&path, "{").unwrap();
        let cause = serde_json::from_str::<Value>("{").unwrap_err();
        let error = write_json_config(&host_at(path), false).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("invalid JSON in {shown}: {cause}")
        );
        let source = error.source().and_then(|e| e.downcast_ref());
        assert!(source.is_some_and(serde_json::Error::is_eof), "{source:?}");

        // A directory is there, and is no file to read.
        let cause = fs::read_to_string(dir.path()).unwrap_err();
        let unread = write_json_config(&host_at(dir.path().into()), false).unwrap_err();
        let nowhere = dir.path().join("gone/config.toml");
        let unwritten = write_toml_config(&host_at(nowhere.clone()), false).unwrap_err();
        let rows = [
            (unread, "read", dir.path(), cause),
            (
                unwritten,
                "write",
                &nowhere,
                fs::write(&nowhere, "").unwrap_err(),
            ),
        ];
        for (error, action, path, cause) in rows {
            let path = shown::path(path);
            assert_eq!(
                error.to_string(),
                format!("failed to {action} {path}: {cause}")
            );
            let source = error.source().and_then(|e| e.downcast_ref::<io::Error>());
            assert_eq!(source.map(io::Error::kind), Some(cause.kind()));
        }
    }
}

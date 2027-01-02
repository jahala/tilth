//! The hosts `tilth install` knows, and where each keeps its MCP servers, as
//! its own documentation says.

use std::path::PathBuf;

use super::InstallError;
use super::config::Format::{self, Json, LocalJson, StdioJson, Toml};
use Place::{ClaudeDesktop, CodeExtension, Home, Project};

pub(super) struct Host {
    pub(super) name: &'static str,
    pub(super) place: Place,
    pub(super) format: Format,
}

/// Where a host's config file is.
#[derive(Debug)]
pub(super) enum Place {
    /// Below the home folder, for every project of the user.
    Home(&'static str),
    /// Below the folder the install runs in, for that project alone.
    Project(&'static str),
    /// The settings `file` of a VS Code extension.
    CodeExtension {
        id: &'static str,
        file: &'static str,
    },
    /// In the application data of the Claude app.
    ClaudeDesktop,
}

/// Every host, in the order the agent guide and an unknown host's refusal list
/// them.
const HOSTS: &[Host] = &[
    host("claude-code", Home(".claude.json"), Json("mcpServers")),
    host("cursor", Home(".cursor/mcp.json"), Json("mcpServers")),
    host(
        "windsurf",
        Home(".codeium/windsurf/mcp_config.json"),
        Json("mcpServers"),
    ),
    host("vscode", Project(".vscode/mcp.json"), Json("servers")),
    host("claude-desktop", ClaudeDesktop, Json("mcpServers")),
    host(
        "opencode",
        Home(".config/opencode/opencode.json"),
        LocalJson("mcp"),
    ),
    host("gemini", Home(".gemini/settings.json"), Json("mcpServers")),
    host("codex", Home(".codex/config.toml"), Toml("mcp_servers")),
    host(
        "amp",
        Home(".config/amp/settings.json"),
        Json("amp.mcpServers"),
    ),
    host("droid", Home(".factory/mcp.json"), Json("mcpServers")),
    host(
        "antigravity",
        Home(".gemini/antigravity/mcp_config.json"),
        Json("mcpServers"),
    ),
    // The command line shares the folder above it with the editor, and reads
    // a file of its own there.
    host(
        "antigravity-cli",
        Home(".gemini/config/mcp_config.json"),
        Json("mcpServers"),
    ),
    host(
        "zed",
        Home(".config/zed/settings.json"),
        Json("context_servers"),
    ),
    host(
        "copilot-cli",
        Home(".copilot/mcp-config.json"),
        Json("mcpServers"),
    ),
    host(
        "augment",
        Home(".augment/settings.json"),
        Json("mcpServers"),
    ),
    host("kiro", Home(".kiro/settings/mcp.json"), Json("mcpServers")),
    host(
        "kilo-code",
        CodeExtension {
            id: "kilocode.kilo-code",
            file: "mcp_settings.json",
        },
        Json("mcpServers"),
    ),
    host(
        "cline",
        CodeExtension {
            id: "saoudrizwan.claude-dev",
            file: "cline_mcp_settings.json",
        },
        Json("mcpServers"),
    ),
    host(
        "roo-code",
        CodeExtension {
            id: "rooveterinaryinc.roo-cline",
            file: "mcp_settings.json",
        },
        Json("mcpServers"),
    ),
    host("trae", Project(".trae/mcp.json"), Json("mcpServers")),
    host("qwen-code", Home(".qwen/settings.json"), Json("mcpServers")),
    host("crush", Home(".config/crush/crush.json"), Json("mcp")),
    host("pi", Home(".pi/agent/mcp.json"), Json("mcpServers")),
    host("rovo", Home(".rovo/mcp.json"), StdioJson("mcpServers")),
];

const fn host(name: &'static str, place: Place, format: Format) -> Host {
    Host {
        name,
        place,
        format,
    }
}

pub(super) fn find(name: &str) -> Option<&'static Host> {
    HOSTS.iter().find(|host| host.name == name)
}

pub(super) fn names() -> Vec<&'static str> {
    HOSTS.iter().map(|host| host.name).collect()
}

impl Place {
    pub(super) fn path(&self) -> Result<PathBuf, InstallError> {
        Ok(match self {
            Home(file) => home_dir()?.join(file),
            Project(file) => PathBuf::from(file),
            CodeExtension { id, file } => {
                let settings = app_data("VS Code globalStorage")?.join("Code/User/globalStorage");
                settings.join(id).join("settings").join(file)
            }
            // The app has no Linux build.
            ClaudeDesktop if cfg!(target_os = "linux") => {
                return Err(InstallError::UnknownPlace {
                    file: "claude-desktop config",
                });
            }
            ClaudeDesktop => {
                app_data("claude-desktop config")?.join("Claude/claude_desktop_config.json")
            }
        })
    }

    /// For which projects the host then starts tilth.
    pub(super) const fn note(&self) -> Option<&'static str> {
        match self {
            Home(_) => Some("User scope — available in all projects."),
            Project(_) => Some("Project scope — run from your project root."),
            CodeExtension { .. } | ClaudeDesktop => None,
        }
    }
}

fn home_dir() -> Result<PathBuf, InstallError> {
    home::home_dir().ok_or(InstallError::NoHome)
}

/// The folder applications keep their data in, for `file`.
fn app_data(file: &'static str) -> Result<PathBuf, InstallError> {
    if cfg!(target_os = "macos") {
        Ok(home_dir()?.join("Library/Application Support"))
    } else if cfg!(target_os = "windows") {
        let folder = crate::config::env_var("APPDATA");
        folder.map(PathBuf::from).ok_or(InstallError::NoAppData)
    } else if cfg!(target_os = "linux") {
        Ok(home_dir()?.join(".config"))
    } else {
        Err(InstallError::UnknownPlace { file })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tilth_core::program::shown;

    /// The guide is what a person picks a host from, and the README counts them.
    #[test]
    fn the_guide_names_every_host_and_its_file() {
        let listed: Vec<(&str, &str)> = include_str!("../../guide/agents.md")
            .lines()
            .filter_map(|line| line.strip_prefix("tilth install ")?.split_once('#'))
            .map(|(name, file)| (name.trim(), file.trim()))
            .collect();
        let known: Vec<(&str, String)> = HOSTS
            .iter()
            .map(|host| {
                let file = match host.place {
                    Home(file) => format!("~/{file}"),
                    Project(file) => format!("{file} (project scope)"),
                    CodeExtension { .. } => "VS Code globalStorage (extension)".to_owned(),
                    ClaudeDesktop => "macOS and Windows".to_owned(),
                };
                (host.name, file)
            })
            .collect();
        let known: Vec<(&str, &str)> = known.iter().map(|(n, f)| (*n, f.as_str())).collect();
        assert_eq!(listed, known);
        let count = format!("It supports {} agents", HOSTS.len());
        assert!(include_str!("../../README.md").contains(&count), "{count}");
    }

    #[test]
    fn most_hosts_keep_their_servers_under_one_key() {
        let others: Vec<(&str, &Format)> = HOSTS
            .iter()
            .filter(|host| !matches!(host.format, Json("mcpServers")))
            .map(|host| (host.name, &host.format))
            .collect();
        assert_eq!(
            others,
            [
                ("vscode", &Json("servers")),
                ("opencode", &LocalJson("mcp")),
                ("codex", &Toml("mcp_servers")),
                ("amp", &Json("amp.mcpServers")),
                ("zed", &Json("context_servers")),
                ("crush", &Json("mcp")),
                ("rovo", &StdioJson("mcpServers")),
            ]
        );
    }

    #[test]
    fn a_host_is_found_by_its_name_alone() {
        assert!(find("codex").is_some_and(|host| host.name == "codex"));
        assert!(find("Codex").is_none());
        assert!(find("nohost").is_none());
    }

    #[test]
    fn an_extension_keeps_its_settings_in_a_folder_of_its_own() {
        let path = find("cline").unwrap().place.path().unwrap();
        let end = "Code/User/globalStorage/saoudrizwan.claude-dev/settings/cline_mcp_settings.json";
        assert!(path.ends_with(end), "{}", shown::path(&path));
    }
}

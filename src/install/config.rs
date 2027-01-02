//! Adds tilth to the text of a host's config. The file is its owner's: their
//! comments, the order of their keys, and what they set on tilth's entry
//! (an environment, a time limit) stay. Reads and writes no file.

use jsonc_parser::ParseOptions;
use jsonc_parser::cst::{CstInputValue, CstRootNode};
use thiserror::Error;
use toml_edit::{DocumentMut, Item, Table, TableLike, Value};

/// How a host's config holds its MCP servers, and the key they are under.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Format {
    /// JSON, a server as `{"command": "tilth", "args": ["--mcp"]}`.
    Json(&'static str),
    /// JSON, as above with an explicit `"transport": "stdio"`.
    StdioJson(&'static str),
    /// JSON, a server as `{"type": "local", "command": ["tilth", "--mcp"]}`.
    LocalJson(&'static str),
    /// TOML, a server as a table of `command` and `args`.
    Toml(&'static str),
}

/// The command that starts tilth's MCP server.
pub(super) struct Server {
    pub(super) command: String,
    pub(super) args: Vec<&'static str>,
}

/// Why a config has no place for tilth.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("invalid JSON: {0}")]
    Json(#[from] jsonc_parser::errors::ParseError),
    #[error("invalid TOML: {0}")]
    Toml(#[from] toml_edit::TomlError),
    /// What should hold the servers holds something else.
    #[error("{0} is not an object")]
    NotAnObject(&'static str),
}

/// `text`, a config or nothing yet, with `server` in it as `tilth`.
pub(super) fn with_tilth(
    text: &str,
    format: &Format,
    server: &Server,
) -> Result<String, ConfigError> {
    let command = CstInputValue::from(server.command.clone());
    let args = server.args.iter().map(|&arg| CstInputValue::from(arg));
    match format {
        Format::Json(key) => {
            let args = CstInputValue::Array(args.collect());
            in_json(text, key, [("command", command), ("args", args)])
        }
        Format::StdioJson(key) => in_json(
            text,
            key,
            [
                ("command", command),
                ("args", CstInputValue::Array(args.collect())),
                ("transport", "stdio".into()),
            ],
        ),
        Format::LocalJson(key) => {
            let command = CstInputValue::Array(std::iter::once(command).chain(args).collect());
            in_json(text, key, [("type", "local".into()), ("command", command)])
        }
        Format::Toml(key) => in_toml(text, key, server),
    }
}

/// Some hosts take comments in their JSON, and a text is read by the widest
/// rules of any: what it holds beside tilth is between its owner and the host.
fn in_json<const N: usize>(
    text: &str,
    key: &'static str,
    entry: [(&str, CstInputValue); N],
) -> Result<String, ConfigError> {
    let root = CstRootNode::parse(text, &ParseOptions::default())?;
    let config = root.object_value_or_create();
    let config = config.ok_or(ConfigError::NotAnObject("the config"))?;
    let servers = config.object_value_or_create(key);
    let servers = servers.ok_or(ConfigError::NotAnObject(key))?;
    let tilth = servers.object_value_or_set("tilth");
    for (name, value) in entry {
        match tilth.get(name) {
            Some(property) => property.set_value(value),
            None => drop(tilth.append(name, value)),
        }
    }
    Ok(root.to_string())
}

fn in_toml(text: &str, key: &'static str, server: &Server) -> Result<String, ConfigError> {
    let mut config: DocumentMut = text.parse()?;
    let servers = config.entry(key).or_insert_with(|| {
        // No header of its own: it holds servers and nothing else.
        let mut servers = Table::new();
        servers.set_implicit(true);
        Item::Table(servers)
    });
    let servers = servers
        .as_table_like_mut()
        .ok_or(ConfigError::NotAnObject(key))?;
    if !servers.get("tilth").is_some_and(Item::is_table_like) {
        servers.insert("tilth", Item::Table(Table::new()));
    }
    if let Some(tilth) = servers.get_mut("tilth").and_then(Item::as_table_like_mut) {
        set(tilth, "command", Value::from(&server.command));
        set(tilth, "args", server.args.iter().copied().collect());
    }
    Ok(config.to_string())
}

/// Sets `key`, and keeps the comment beside it.
fn set(table: &mut dyn TableLike, key: &str, mut value: Value) {
    if let Some(old) = table.get(key).and_then(Item::as_value) {
        *value.decor_mut() = old.decor().clone();
    }
    table.insert(key, Item::Value(value));
}

#[cfg(test)]
mod tests {
    use super::*;

    const JSON: Format = Format::Json("mcpServers");
    const TOML: Format = Format::Toml("mcp_servers");

    fn server() -> Server {
        Server {
            command: r"C:\bin\tilth".to_owned(),
            args: vec!["--mcp", "--edit"],
        }
    }

    fn added(text: &str, format: &Format) -> String {
        with_tilth(text, format, &server()).unwrap()
    }

    #[test]
    fn a_new_config_holds_tilth_alone() {
        assert_eq!(
            added("", &JSON),
            r#"{
  "mcpServers": {
    "tilth": {
      "command": "C:\\bin\\tilth",
      "args": ["--mcp", "--edit"]
    }
  }
}
"#
        );
        assert_eq!(
            added("", &Format::LocalJson("mcp")),
            r#"{
  "mcp": {
    "tilth": {
      "type": "local",
      "command": ["C:\\bin\\tilth", "--mcp", "--edit"]
    }
  }
}
"#
        );
        assert_eq!(
            added("", &TOML),
            "[mcp_servers.tilth]\ncommand = 'C:\\bin\\tilth'\nargs = [\"--mcp\", \"--edit\"]\n"
        );
    }

    /// An install used to sort the keys of the whole file, refuse one with a
    /// comment, and drop what its owner had set on tilth's entry.
    #[test]
    fn a_json_config_keeps_what_its_owner_wrote() {
        let text = r#"// Mine.
{
    "theme": "dark", // at night
    "mcpServers": {
        "tilth": {
            "command": "old",
            "args": ["--old"],
            "env": { "TILTH_THREADS": "2" },
        },
        "alpha": { "command": "a" }
    },
    "auth": 1
}
"#;
        let expected = text
            .replace("\"old\"", r#""C:\\bin\\tilth""#)
            .replace("[\"--old\"]", r#"["--mcp", "--edit"]"#);
        assert_eq!(added(text, &JSON), expected);
        assert_eq!(added(&expected, &JSON), expected);
    }

    /// `amp.mcpServers` is one key with a dot in it.
    #[test]
    fn a_json_config_gains_tilth_beside_its_other_servers() {
        let text = "{\n\t\"amp.mcpServers\": {\n\t\t\"alpha\": {}\n\t}\n}\n";
        assert_eq!(
            added(text, &Format::Json("amp.mcpServers")),
            "{\n\t\"amp.mcpServers\": {\n\t\t\"alpha\": {},\n\t\t\"tilth\": {\n\t\t\t\"command\": \"C:\\\\bin\\\\tilth\",\n\t\t\t\"args\": [\"--mcp\", \"--edit\"]\n\t\t}\n\t}\n}\n"
        );
    }

    /// An install used to replace the whole of tilth's table.
    #[test]
    fn a_toml_config_keeps_what_its_owner_wrote() {
        let text = r#"# about [mcp_servers.tilth]
model = "m"

[mcp_servers.tilth]
command = "old" # mine
args = [
  "--old",
]
startup_timeout_sec = 40
rows = [
["a", "b"],
]

[mcp_servers.tilth.env]
TILTH_THREADS = "2"

[other]
k = 1
"#;
        let expected = text
            .replace("\"old\"", r"'C:\bin\tilth'")
            .replace("[\n  \"--old\",\n]", r#"["--mcp", "--edit"]"#);
        assert_eq!(added(text, &TOML), expected);
        assert_eq!(added(&expected, &TOML), expected);
    }

    /// Each names the servers in another way TOML has. A second table for
    /// them is one the host cannot read.
    #[test]
    fn a_toml_config_gains_tilth_however_it_names_its_servers() {
        for text in [
            "[other]\nk = 1\n",
            "[mcp_servers.alpha]\ncommand = \"a\"\n",
            "mcp_servers = { alpha = { command = \"a\" } }\n",
            "mcp_servers.alpha.command = \"a\"\n",
            "[mcp_servers]\nalpha = { command = \"a\" }\n",
            "[mcp_servers.\"tilth\"]\ncommand = \"old\"\n",
        ] {
            let read = |text: &str| -> toml::Table { toml::from_str(text).unwrap() };
            let before = read(text);
            let mut after = read(&added(text, &TOML));
            let servers = after["mcp_servers"].as_table_mut().unwrap();
            let tilth = servers.remove("tilth").unwrap();
            assert_eq!(tilth["command"].as_str(), Some(r"C:\bin\tilth"), "{text}");
            assert_eq!(tilth["args"].as_array().unwrap().len(), 2, "{text}");
            for (key, value) in before {
                match value.as_table().and_then(|servers| servers.get("alpha")) {
                    Some(alpha) => assert_eq!(&after["mcp_servers"]["alpha"], alpha, "{text}"),
                    None if key == "mcp_servers" => {}
                    None => assert_eq!(after[&key], value, "{text}"),
                }
            }
        }
    }

    #[test]
    fn a_config_with_no_place_for_tilth_is_refused() {
        for (text, format, words) in [
            ("[]", &JSON, "the config is not an object"),
            (
                r#"{"mcpServers": []}"#,
                &JSON,
                "mcpServers is not an object",
            ),
            ("{", &JSON, "invalid JSON: "),
            ("mcp_servers = 1\n", &TOML, "mcp_servers is not an object"),
            (
                "[mcp_servers.tilth]\nbad = ]\n",
                &TOML,
                "invalid TOML: TOML parse error at line 2, column 7",
            ),
        ] {
            let error = with_tilth(text, format, &server()).unwrap_err();
            assert!(error.to_string().starts_with(words), "{text}: {error}");
        }
    }
}

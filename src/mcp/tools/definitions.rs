use std::sync::LazyLock;

use serde_json::Value;

use super::unknown::Takes;

/// The longest answer, in characters, that each tool asks the host to show
/// whole: the most Claude Code grants. Without it Claude Code replaces an
/// answer of over 50,000 characters, or 25,000 of its tokens, by a short
/// preview. The budget decides how long an answer is, and an answer it cut
/// says what it left out.
const LONGEST_ANSWER: u64 = 500_000;

#[expect(
    clippy::too_many_lines,
    reason = "one schema per tool, split per tool in #315"
)]
pub(in crate::mcp) fn tool_definitions(edit_mode: bool) -> Vec<Value> {
    let read_desc = if edit_mode {
        "Read a file with smart outlining. Replaces cat/head/tail and the host Read tool — \
         use this for all file reading. Output uses hashline format (line:hash|content) — \
         the line:hash anchors are required by tilth_write. Small files return full hashlined content. \
         Large files return a structural outline (no hashlines); use `section` to get hashlined \
         content for the lines you want to edit. Use `sections` to grab several disjoint slices \
         from the same file in one call. Use `full` to force complete content. \
         Use `paths` to read multiple files in one call."
    } else {
        "Read a file with smart outlining. Replaces cat/head/tail and the host Read tool — \
         use this for all file reading. Small files return full content. Large files return \
         a structural outline (functions, classes, imports) so you see the shape without \
         consuming your context window. Use `section` to read a specific line range or heading. \
         Use `sections` to grab several disjoint slices from the same file in one call. \
         Use `full` to force complete content. Use `paths` to read multiple files in one call."
    };
    let mut tools = vec![
        serde_json::json!({
            "name": "tilth_search",
            "annotations": { "readOnlyHint": true },
            "description": "Search for symbols, text, or regex patterns in code. Replaces grep/rg and the host Grep tool — use this for all code search. Symbol search returns definitions first (via tree-sitter AST), then usages, with full source code inlined for top matches. Content search finds literal text. Regex search supports full regex patterns. For cross-file tracing, pass comma-separated symbol names (max 5).",
            "inputSchema": {
                "type": "object",
                "required": ["query"],
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Symbol name, text string, or regex pattern to search for. e.g. 'resolve_dependencies' or 'ServeHTTP,Next' for comma-separated multi-symbol lookup (max 5)."
                    },
                    "scope": {
                        "type": "string",
                        "description": "Existing directory or file to search. Omit for the whole project. glob filters a directory scope only."
                    },
                    "kind": {
                        "type": "string",
                        "enum": ["symbol", "content", "regex", "callers"],
                        "default": "symbol",
                        "description": "Search type. symbol: structural definitions + usages. content: literal text. regex: regex pattern. callers: find all call sites of a symbol."
                    },
                    "expand": {
                        "type": "number",
                        "default": 2,
                        "description": "Number of top matches to expand with full source code. Definitions show the full function/class body. Usages show ±10 context lines."
                    },
                    "full": {
                        "type": "boolean",
                        "default": false,
                        "description": "Widen the match cap from 10 to 100 per query, for every kind. Costs tokens — use it when 10 matches cannot answer the question."
                    },
                    "context": {
                        "type": "string",
                        "description": "Path to the file the agent is currently editing. Boosts ranking of matches in the same directory or package."
                    },
                    "budget": {
                        "type": "number",
                        "description": "Max tokens in response."
                    },
                    "glob": {
                        "type": "string",
                        "description": "File pattern filter. Whitelist: \"*.rs\" (only Rust files). Exclude: \"!*.test.ts\" (skip test files). Brace expansion: \"*.{go,rs}\" (Go and Rust). Path patterns: \"src/**/*.ts\"."
                    },
                    "root": {
                        "type": "string",
                        "description": "Absolute project root; anchors relative paths and scopes. Required with any relative path/scope."
                    }
                }
            }
        }),
        serde_json::json!({
            "name": "tilth_read",
            "annotations": { "readOnlyHint": true },
            "description": read_desc,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Absolute or relative file path to read. A relative path requires an absolute `root`; the server cannot see your shell cwd."
                    },
                    "paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Multiple file paths to read in one call. Each file gets independent smart handling. Saves round-trips vs multiple single reads."
                    },
                    "section": {
                        "type": "string",
                        "description": "Line range e.g. '45-89', or heading e.g. '## Architecture'. Bypasses smart view. Use `sections` for multiple ranges."
                    },
                    "sections": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Multiple ranges from the same file in one call. Each entry is a line range or heading. Emits each block in user-supplied order, separated by `─── lines X-Y ───` delimiters. Mutually exclusive with `section`. Capped at 20 ranges."
                    },
                    "full": {
                        "type": "boolean",
                        "default": false,
                        "description": "Legacy alias for mode='full'. Force full content output, bypass smart outlining."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["auto", "full", "signature", "stripped"],
                        "default": "auto",
                        "description": "Read view. auto: smart default. full: full content. signature: hash-prefixed declarations only. stripped: whole-file content with plain comments/debug logs/extra blanks removed."
                    },
                    "budget": {
                        "type": "number",
                        "description": "Max tokens in response."
                    },
                    "root": {
                        "type": "string",
                        "description": "Absolute project root; anchors relative paths and scopes. Required with any relative path/scope."
                    }
                }
            }
        }),
        serde_json::json!({
            "name": "tilth_list",
            "annotations": { "readOnlyHint": true },
            "description": "List files matching glob patterns as a directory tree. Replaces find/ls/tree and the host Glob tool — use this to see project structure with per-directory token-size rollups. Pass `patterns` to combine several globs into one tree.",
            "inputSchema": {
                "type": "object",
                "required": ["patterns"],
                "properties": {
                    "patterns": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "maxItems": 20,
                        "description": "Glob patterns rendered into one tree, e.g. ['*.rs'] or ['*.rs', '*.toml']. Capped at 20."
                    },
                    "depth": {
                        "type": "number",
                        "description": "Cap directory depth (1 = top-level only)."
                    },
                    "scope": {
                        "type": "string",
                        "description": "Existing directory to root the tree at, or one file to list. Omit for the whole project."
                    },
                    "budget": {
                        "type": "number",
                        "description": "Max tokens in response."
                    },
                    "root": {
                        "type": "string",
                        "description": "Absolute project root; anchors relative paths and scopes. Required with any relative path/scope."
                    }
                }
            }
        }),
        serde_json::json!({
            "name": "tilth_deps",
            "annotations": { "readOnlyHint": true },
            "description": "A file's dependencies: what it imports (local + external) and which other files use its exports, with symbol-level detail. Use ONLY when your planned edit changes a function signature, removes/renames an export, or modifies behavior that other files rely on. For the callers of one function, use tilth_search with kind: callers. Do NOT use for reading files, adding new code, or internal-only changes — use tilth_read instead.",
            "inputSchema": {
                "type": "object",
                "required": ["path"],
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "File to check before making breaking changes."
                    },
                    "scope": {
                        "type": "string",
                        "description": "Existing directory to search for dependents, never a file. Omit for the whole project."
                    },
                    "budget": {
                        "type": "number",
                        "description": "Max tokens. Truncates 'Used by' first."
                    },
                    "full": {
                        "type": "boolean",
                        "default": false,
                        "description": "List every dependent, every caller in it and every name used, where the default stops at a cap for each and counts the rest."
                    },
                    "root": {
                        "type": "string",
                        "description": "Absolute project root; anchors relative paths and scopes. Required with any relative path/scope."
                    }
                }
            }
        }),
        serde_json::json!({
            "name": "tilth_grok",
            "annotations": { "readOnlyHint": true },
            "description": "Get everything structural about a symbol in one call — definition, body, signature, doc, callees, callers, siblings, tests. Use ONLY for 'understand this symbol' questions. Do NOT use for concept search (use tilth_search) or reading file contents (use tilth_read).",
            "inputSchema": {
                "type": "object",
                "required": ["target"],
                "properties": {
                    "target": {
                        "type": "string",
                        "description": "Symbol name, e.g. 'parse_unified_diff'. Also accepts 'src/diff/parse.rs:7' or 'Type::method'."
                    },
                    "scope": {
                        "type": "string",
                        "description": "Existing directory or file to narrow the search. Omit for the whole project."
                    },
                    "full": {
                        "type": "boolean",
                        "default": false,
                        "description": "Widen caps: 50 callers, 30 callees, 30 siblings, 30 tests (default 5/5/8/8)."
                    },
                    "budget": {
                        "type": "number",
                        "description": "Max tokens in response."
                    },
                    "root": {
                        "type": "string",
                        "description": "Absolute project root; anchors relative paths and scopes. Required with any relative path/scope."
                    }
                }
            }
        }),
        serde_json::json!({
            "name": "tilth_diff",
            "annotations": { "readOnlyHint": true },
            "description": "Structural diff showing function-level changes. Replaces git diff. Call with no args for uncommitted changes overview.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source": {
                        "type": "string",
                        "description": "Diff source: 'uncommitted' (default), 'staged', or a git ref (e.g. 'HEAD~1', 'main..feat'). Ignored when a, b, patch, or log is set."
                    },
                    "scope": {
                        "type": "string",
                        "description": "Restrict diff output to a specific file or directory path."
                    },
                    "a": {
                        "type": "string",
                        "description": "First file for a file-to-file diff. Must be used together with b."
                    },
                    "b": {
                        "type": "string",
                        "description": "Second file for a file-to-file diff. Must be used together with a."
                    },
                    "patch": {
                        "type": "string",
                        "description": "Path to a .patch file to parse instead of running git diff."
                    },
                    "log": {
                        "type": "string",
                        "description": "Git log range (e.g. 'HEAD~5..HEAD') — shows per-commit structural summaries."
                    },
                    "search": {
                        "type": "string",
                        "description": "Filter output to symbols or files matching this substring (case-insensitive)."
                    },
                    "blast": {
                        "type": "boolean",
                        "default": false,
                        "description": "Show blast-radius warnings for signature-changed symbols."
                    },
                    "expand": {
                        "type": "number",
                        "default": 0,
                        "description": "Show the changed lines, with context, of the first N changed symbols below the overview. A file scope already shows every symbol's lines."
                    },
                    "budget": {
                        "type": "number",
                        "description": "Max tokens in response."
                    },
                    "root": {
                        "type": "string",
                        "description": "Absolute project root; anchors relative paths and scopes. Required with any relative path/scope."
                    }
                }
            }
        }),
    ];

    if edit_mode {
        tools.push(serde_json::json!({
            "name": "tilth_write",
            "annotations": { "readOnlyHint": false },
            "description": "Batch write one or more files in one call. Replaces the host Edit and Write tools — DO NOT use those. Three per-file modes: `hash` (default — replace lines at hash anchors from tilth_read), `overwrite` (whole file; create-only by default — pass `overwrite: true` to replace an existing file), `append` (append `content`, creates if absent). overwrite/append responses echo the file's hashlines so you can chain anchored edits in the next call without re-reading. ALWAYS group writes to multiple files into a single tilth_write call — never call tilth_write twice in a row. Each file is processed independently (best-effort): a failure on one file does not block the others; results are reported per file. Partial success returns isError: false — scan the per-file `## <path>` sections for failures rather than trusting the top-level status. A parse error on one edit invalidates ALL edits for that file (none applied); retry the whole file after fixing the malformed entry. Each file path may appear at most once per call. Max 20 files per call. Example overwrite (new file): `tilth_write(files: [{path: \"src/new.rs\", mode: \"overwrite\", content: \"fn main(){}\\n\"}])`.",
            "inputSchema": {
                "type": "object",
                "required": ["files"],
                "properties": {
                    "files": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 20,
                        "description": "One entry per file. Use a single-element array for a single-file write. Each path must be unique within the call.",
                        "items": file_entry()
                    },
                    "diff": {
                        "type": "boolean",
                        "default": false,
                        "description": "Set true to include a compact diff of changes in the response per file."
                    },
                    "root": {
                        "type": "string",
                        "description": "Optional absolute path. When provided, every RELATIVE file path in this call is anchored under `root` instead of the server's project root. Absolute file paths are used as-is. Writes must land inside `root`, or inside the folder the server was launched in when `root` is omitted; set `root` to a directory that contains every path in the call. Use this when the server was launched from a different directory than the worktree you are editing."
                    },
                    "scope": {
                        "type": "string",
                        "description": "Optional directory that every write in this call must land inside; it replaces `root` as that boundary but does not anchor relative file paths, and a relative scope resolves under `root`, else the server's project root."
                    }
                }
            }
        }));
    }

    for tool in &mut tools {
        tool["_meta"] = serde_json::json!({ "anthropic/maxResultSizeChars": LONGEST_ANSWER });
        let name = tool["name"].as_str().unwrap_or("");
        if name == "tilth_search" || name == "tilth_list" {
            tool["inputSchema"]["properties"]["gitignore"] = serde_json::json!({
                "type": "boolean",
                "description": "For this call, honor .gitignore, .ignore, and Git exclude rules when true; bypass them when false. Omit to use the startup setting: off unless the server runs with TILTH_RESPECT_GITIGNORE=1. .tilthignore is always honored."
            });
        }
    }

    tools
}

/// The names `tool` takes, read once from the schemas offered in
/// `edit_mode`; `None` for a tool that mode does not offer.
pub(in crate::mcp) fn tool_takes(tool: &str, edit_mode: bool) -> Option<&'static Takes> {
    fn read(edit_mode: bool) -> Vec<Takes> {
        tool_definitions(edit_mode)
            .iter()
            .map(|tool| {
                Takes::of(
                    tool["name"].as_str().unwrap_or_default(),
                    &tool["inputSchema"],
                )
            })
            .collect()
    }
    static READ_ONLY: LazyLock<Vec<Takes>> = LazyLock::new(|| read(false));
    static EDIT: LazyLock<Vec<Takes>> = LazyLock::new(|| read(true));
    let tools: &[Takes] = if edit_mode { &EDIT } else { &READ_ONLY };
    tools.iter().find(|takes| takes.object() == tool)
}

/// The names an entry of `tilth_write`'s `files` takes.
pub(super) static FILE_TAKES: LazyLock<Takes> =
    LazyLock::new(|| Takes::of("files[]", &file_entry()));

/// The names an entry of a `files` entry's `edits` takes.
pub(super) static EDIT_TAKES: LazyLock<Takes> =
    LazyLock::new(|| Takes::of("edits[]", &file_entry()["properties"]["edits"]["items"]));

/// The schema of an entry of `tilth_write`'s `files`.
fn file_entry() -> Value {
    serde_json::json!({
        "type": "object",
        "required": ["path"],
        "properties": {
            "path": {
                "type": "string",
                "description": "Absolute or relative file path. A relative path requires an absolute `root`; the server cannot see your shell cwd."
            },
            "mode": {
                "type": "string",
                "enum": ["hash", "h", "overwrite", "w", "append", "a"],
                "default": "hash",
                "description": "Write mode. hash (default): replace lines at hash anchors via `edits`. overwrite: write whole file from `content`; create-only by default — set `overwrite: true` to replace existing. append: append `content`, creates if absent."
            },
            "edits": {
                "type": "array",
                "minItems": 1,
                "description": "Hash-mode only: edit operations for this file, applied atomically per file.",
                "items": {
                    "type": "object",
                    "required": ["start", "content"],
                    "properties": {
                        "start": {
                            "type": "string",
                            "description": "Start anchor: 'line:hash' (e.g. '42:a3f'). Hash from tilth_read hashline output."
                        },
                        "end": {
                            "type": "string",
                            "description": "End anchor: 'line:hash'. If omitted, replaces only the start line."
                        },
                        "content": {
                            "type": "string",
                            "description": "Replacement text (can be multi-line). Empty string to delete the line(s). A final \\n ends the last line; \\n\\n adds an empty line."
                        }
                    }
                }
            },
            "content": {
                "type": "string",
                "description": "overwrite / append mode only: the file contents (overwrite) or text to append (append)."
            },
            "overwrite": {
                "type": "boolean",
                "default": false,
                "description": "overwrite mode only: when true, replace an existing file. Default false fails with `AlreadyExists` so you don't clobber by accident."
            }
        },
        "allOf": [
            {
                "if": {"properties": {"mode": {"enum": ["hash", "h"]}}},
                "then": {"required": ["edits"]}
            },
            {
                "if": {
                    "required": ["mode"],
                    "properties": {
                        "mode": {"enum": ["overwrite", "w", "append", "a"]}
                    }
                },
                "then": {"required": ["content"]}
            }
        ]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::{BTreeMap, BTreeSet};

    use serde_json::json;

    use super::super::args::Args;

    /// Reads a call's arguments into a tool's request, and drops it.
    type Parse = fn(&Args<'_>) -> Result<(), String>;

    /// Seven build agents lost a blank line to this rule in one day: an edit
    /// whose content ends in one newline adds no empty line, and nothing said
    /// so before the edit (#499). The description of an edit's `content`
    /// states it, in the words the edit's own "unchanged" answer uses.
    #[test]
    fn an_edits_content_states_the_final_newline_rule() {
        let tools = tool_definitions(true);
        let write = tools
            .iter()
            .find(|tool| tool["name"] == "tilth_write")
            .expect("tilth_write in edit mode");
        let text = write.to_string();
        assert!(
            text.contains(r"A final \\n ends the last line; \\n\\n adds an empty line."),
            "{text}"
        );
    }

    /// Claude Code replaces an answer of over 50,000 characters by a short
    /// preview unless its tool declares a higher limit, and a default budget
    /// allows 96,000 bytes: 30 answers were lost that way in 45 days (#537).
    #[test]
    fn every_tool_declares_a_limit_its_default_answer_fits() {
        let largest = crate::fit::bytes(crate::budget::DEFAULT_BUDGET) as u64;
        for tool in tool_definitions(true) {
            let declared = tool["_meta"]["anthropic/maxResultSizeChars"].as_u64();
            assert!(declared >= Some(largest), "{}: {declared:?}", tool["name"]);
        }
    }

    /// Each tool `dispatch_tool` runs, with a call that holds the arguments
    /// it requires and the reading of a call into its request.
    fn requests() -> [(&'static str, Value, Parse); 7] {
        [
            ("tilth_search", json!({ "query": "q" }), |args| {
                super::super::search::Request::parse(args).map(drop)
            }),
            ("tilth_read", json!({ "path": "/f" }), |args| {
                super::super::read::Request::parse(args).map(drop)
            }),
            ("tilth_list", json!({ "patterns": ["*"] }), |args| {
                super::super::list::Request::parse(args).map(drop)
            }),
            ("tilth_deps", json!({ "path": "/f" }), |args| {
                super::super::deps::Request::parse(args).map(drop)
            }),
            ("tilth_grok", json!({ "target": "t" }), |args| {
                super::super::grok::Request::parse(args).map(drop)
            }),
            ("tilth_diff", json!({}), |args| {
                super::super::diff::Request::parse(args).map(drop)
            }),
            ("tilth_write", json!({ "files": [{}] }), |args| {
                super::super::write::Request::parse(args).map(drop)
            }),
        ]
    }

    /// The body of `dispatch_tool`, which names every tool it runs.
    fn dispatcher_source() -> &'static str {
        let source = include_str!("../mod.rs");
        let start = source
            .find("fn dispatch_tool(")
            .expect("dispatch_tool in src/mcp/mod.rs");
        let len = source[start..]
            .find("\n}\n")
            .expect("dispatch_tool ends at a closing brace in column 0");
        &source[start..start + len]
    }

    /// #388: every argument a tool's request reads is a property in its
    /// input schema, and every property is read, so an agent is neither
    /// refused for want of a parameter it was never shown nor offered one
    /// that does nothing. A request reads every argument it knows before it
    /// can fail, so a call with only the required ones asks for them all.
    #[test]
    fn schemas_list_exactly_the_arguments_handlers_read() {
        let dispatched: BTreeSet<&str> = dispatcher_source()
            .split("\"tilth_")
            .skip(1)
            .filter_map(|rest| rest.split('"').next())
            .collect();
        let requests = requests();
        let read: BTreeSet<&str> = requests
            .iter()
            .map(|(tool, _, _)| tool.trim_start_matches("tilth_"))
            .collect();
        assert_eq!(
            dispatched, read,
            "requests() must list what dispatch_tool runs"
        );

        let schemas: BTreeMap<String, BTreeSet<String>> = tool_definitions(true)
            .iter()
            .map(|tool| {
                let name = tool["name"].as_str().unwrap_or_default().to_string();
                let properties = tool["inputSchema"]["properties"]
                    .as_object()
                    .map(|props| props.keys().cloned().collect())
                    .unwrap_or_default();
                (name, properties)
            })
            .collect();
        assert_eq!(
            schemas.len(),
            requests.len(),
            "every tool advertised is dispatched"
        );
        for (tool, call, parse) in requests {
            let args = Args::new(&call).unwrap();
            parse(&args).unwrap_or_else(|e| panic!("{tool}: {e}"));
            let asked: BTreeSet<String> = args.asked().into_iter().map(String::from).collect();
            assert_eq!(
                Some(&asked),
                schemas.get(tool),
                "{tool}: the arguments its request reads, then its schema's properties"
            );
        }
    }

    #[test]
    fn tilth_write_schema_requires_mode_specific_fields() {
        let tools = tool_definitions(true);
        let write = tools
            .iter()
            .find(|t| t.get("name").and_then(|v| v.as_str()) == Some("tilth_write"))
            .expect("tilth_write tool definition present in edit mode");
        let items = &write["inputSchema"]["properties"]["files"]["items"];
        let all_of = items["allOf"]
            .as_array()
            .expect("items.allOf clauses present");
        assert_eq!(all_of.len(), 2, "expected hash-branch + content-branch");
        // Hash branch: when mode absent or in {hash, h}, require edits.
        assert_eq!(all_of[0]["then"]["required"][0], "edits");
        // Content branch: when mode in {overwrite, w, append, a}, require content.
        assert_eq!(all_of[1]["then"]["required"][0], "content");
        let content_modes = all_of[1]["if"]["properties"]["mode"]["enum"]
            .as_array()
            .expect("content-mode enum present");
        let modes: Vec<&str> = content_modes.iter().filter_map(|v| v.as_str()).collect();
        assert!(modes.contains(&"overwrite") && modes.contains(&"append"));
    }

    #[test]
    fn edit_mode_exposes_tilth_write_not_tilth_edit() {
        let tools = tool_definitions(true);
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|t| t.get("name").and_then(|v| v.as_str()))
            .collect();
        assert!(
            names.contains(&"tilth_write"),
            "tilth_write must be exposed"
        );
        assert!(
            !names.contains(&"tilth_edit"),
            "tilth_edit must be renamed away"
        );
    }

    /// `tilth_files` was consolidated into `tilth_list`; the removed tool must
    /// no longer be advertised and `tilth_list` must stay present in both modes.
    #[test]
    fn tilth_files_folded_into_tilth_list() {
        for edit_mode in [false, true] {
            let defs = tool_definitions(edit_mode);
            let names: Vec<&str> = defs
                .iter()
                .filter_map(|t| t.get("name").and_then(|v| v.as_str()))
                .collect();
            assert!(
                !names.contains(&"tilth_files"),
                "tilth_files must not be advertised (folded into tilth_list)"
            );
            assert!(
                names.contains(&"tilth_list"),
                "tilth_list must remain advertised"
            );
        }
    }

    /// Each tool's schema says what its scope accepts (#195, #515): a file
    /// or a directory, except for `tilth_deps`, whose scope bounds where
    /// dependents are looked for and stays a directory.
    #[test]
    fn scope_descriptions_state_what_scope_accepts() {
        let defs = tool_definitions(true);
        let scope_desc = |name: &str| -> String {
            defs.iter()
                .find(|t| t.get("name").and_then(Value::as_str) == Some(name))
                .and_then(|t| t.pointer("/inputSchema/properties/scope/description"))
                .and_then(Value::as_str)
                .unwrap_or_else(|| panic!("{name} must advertise scope"))
                .to_string()
        };
        for name in ["tilth_search", "tilth_list", "tilth_grok", "tilth_diff"] {
            let desc = scope_desc(name);
            assert!(
                desc.contains("directory")
                    && desc.contains("file")
                    && !desc.contains("never a file"),
                "{name} scope takes a file or a directory: {desc}"
            );
        }
        let deps = scope_desc("tilth_deps");
        assert!(
            deps.contains("never a file"),
            "tilth_deps scope is directory-only: {deps}"
        );
        assert!(
            scope_desc("tilth_search").contains("glob filters a directory scope only"),
            "tilth_search must say glob does not combine with a file scope"
        );
    }

    /// tilth publishes no token-saving figures, so the tool that reported them
    /// stays out of the tool list in both modes.
    #[test]
    fn tilth_savings_is_not_advertised() {
        for edit_mode in [false, true] {
            let defs = tool_definitions(edit_mode);
            let advertised = defs
                .iter()
                .filter_map(|t| t.get("name").and_then(|v| v.as_str()))
                .any(|name| name == "tilth_savings");
            assert!(
                !advertised,
                "tilth_savings must not be advertised (edit_mode={edit_mode})"
            );
        }
    }

    /// Only the two tools that walk on the agent's behalf carry the per-call
    /// `gitignore` flag, so other schemas pay nothing for it. Its description
    /// names the startup setting, which is the only thing that sets the default.
    #[test]
    fn gitignore_param_only_on_search_and_list() {
        for edit_mode in [false, true] {
            for tool in tool_definitions(edit_mode) {
                let name = tool["name"].as_str().unwrap_or("");
                let param = &tool["inputSchema"]["properties"]["gitignore"];
                if name == "tilth_search" || name == "tilth_list" {
                    assert_eq!(param["type"], "boolean", "{name} lacks gitignore");
                    let desc = param["description"].as_str().unwrap_or("");
                    assert!(
                        desc.contains("TILTH_RESPECT_GITIGNORE"),
                        "{name} gitignore description must name the startup setting: {desc}"
                    );
                } else {
                    assert!(param.is_null(), "{name} must not carry gitignore");
                }
            }
        }
    }
}

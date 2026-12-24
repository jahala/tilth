use std::path::Path;

use crate::format::{capped_list, noun};

/// How many keys of an object two levels down the JSON outline names before
/// it counts the rest.
const KEYS_SHOWN: usize = 5;

/// Depth-limited outline for JSON, YAML, TOML.
pub fn outline(path: &Path, content: &str, max_lines: usize) -> String {
    match path.extension().and_then(|e| e.to_str()) {
        Some("json") => json_outline(content, max_lines),
        Some("yaml" | "yml") => yaml_outline(content, max_lines),
        Some("toml") => toml_outline(content, max_lines),
        _ => key_value_outline(content, max_lines),
    }
}

fn json_outline(content: &str, max_lines: usize) -> String {
    let value: serde_json::Value = match serde_json::from_str(content) {
        Ok(v) => v,
        Err(e) => return format!("[parse error: {e}]"),
    };
    let mut lines = Vec::new();
    walk_json(&value, "", 0, 2, max_lines, &mut lines);
    lines.join("\n")
}

fn walk_json(
    value: &serde_json::Value,
    prefix: &str,
    depth: usize,
    max_depth: usize,
    max_lines: usize,
    lines: &mut Vec<String>,
) {
    if lines.len() >= max_lines {
        return;
    }

    match value {
        serde_json::Value::Object(map) => {
            if depth >= max_depth {
                if !prefix.is_empty() {
                    lines.push(format!("{prefix}: {{{}}}", key_count(map.len())));
                }
                return;
            }
            for (key, val) in map {
                if lines.len() >= max_lines {
                    return;
                }
                let full_key = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                match val {
                    serde_json::Value::Object(inner) => {
                        if depth + 1 >= max_depth {
                            let key_list = capped_list(inner.keys(), KEYS_SHOWN);
                            lines.push(format!(
                                "{full_key}: {{{}}} [{key_list}]",
                                key_count(inner.len())
                            ));
                        } else {
                            walk_json(val, &full_key, depth + 1, max_depth, max_lines, lines);
                        }
                    }
                    serde_json::Value::Array(arr) => {
                        let preview = if arr.is_empty() {
                            "[]".to_string()
                        } else {
                            let first = truncate_json_value(&arr[0], 40);
                            format!("[{}] [{first}]", item_count(arr.len()))
                        };
                        lines.push(format!("{full_key}: {preview}"));
                    }
                    _ => {
                        let val_str = truncate_json_value(val, 40);
                        let type_name = json_type_name(val);
                        lines.push(format!("{full_key}: {val_str} ({type_name})"));
                    }
                }
            }
        }
        serde_json::Value::Array(arr) => {
            lines.push(format!("{prefix}: [{}]", item_count(arr.len())));
        }
        _ => {
            let val_str = truncate_json_value(value, 40);
            lines.push(format!("{prefix}: {val_str}"));
        }
    }
}

/// The size of a collapsed table or object: `3 keys`, `1 key`.
fn key_count(n: usize) -> String {
    format!("{n} {}", noun(n, "key", "keys"))
}

/// The length of a collapsed array: `4 items`, `1 item`.
fn item_count(n: usize) -> String {
    format!("{n} {}", noun(n, "item", "items"))
}

fn json_type_name(v: &serde_json::Value) -> &'static str {
    match v {
        serde_json::Value::String(_) => "string",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Null => "null",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

fn truncate_json_value(v: &serde_json::Value, max: usize) -> String {
    let s = match v {
        serde_json::Value::String(s) => format!("\"{s}\""),
        other => other.to_string(),
    };
    if s.len() > max {
        format!(
            "{}...",
            tilth_core::program::types::truncate_str(&s, max.saturating_sub(3))
        )
    } else {
        s
    }
}

/// YAML outline via line scan — no parser needed.
/// Detect keys by: optional whitespace, then a word, then `: ` or `:`+EOL.
/// Indentation level = nesting depth (2-space standard).
fn yaml_outline(content: &str, max_lines: usize) -> String {
    let mut entries = Vec::new();
    for (i, line) in content.lines().enumerate() {
        if entries.len() >= max_lines {
            break;
        }
        let trimmed = line.trim_start();
        // Skip comments, blank lines, and list items
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('-') {
            continue;
        }
        // Look for key: value or key: (block)
        if let Some(colon) = trimmed.find(':') {
            let key = &trimmed[..colon];
            // Keys shouldn't contain spaces (that would be a value line)
            if key.contains(' ') {
                continue;
            }
            let indent = line.len() - trimmed.len();
            let depth = indent / 2;
            if depth <= 2 {
                let prefix = "  ".repeat(depth);
                let after_colon = trimmed[colon + 1..].trim();
                if after_colon.is_empty() {
                    // Block mapping — just show key
                    entries.push(format!("[{}] {prefix}{key}:", i + 1));
                } else {
                    let val = if after_colon.len() > 40 {
                        format!(
                            "{}...",
                            tilth_core::program::types::truncate_str(after_colon, 37)
                        )
                    } else {
                        after_colon.to_string()
                    };
                    entries.push(format!("[{}] {prefix}{key}: {val}", i + 1));
                }
            }
        }
    }
    entries.join("\n")
}

fn toml_outline(content: &str, max_lines: usize) -> String {
    // toml 1.1: `Value::from_str` (via `content.parse()`) parses a single value
    // and rejects further content. `toml::from_str` parses the full document.
    let value: toml::Value = match toml::from_str(content) {
        Ok(v) => v,
        Err(e) => return format!("[parse error: {e}]"),
    };
    let mut lines = Vec::new();
    walk_toml(&value, 0, 2, max_lines, &mut lines);
    lines.join("\n")
}

fn walk_toml(
    value: &toml::Value,
    depth: usize,
    max_depth: usize,
    max_lines: usize,
    lines: &mut Vec<String>,
) {
    if lines.len() >= max_lines {
        return;
    }
    let indent = "  ".repeat(depth);

    if let toml::Value::Table(table) = value {
        for (key, val) in table {
            if lines.len() >= max_lines {
                return;
            }
            match val {
                toml::Value::Table(inner) if depth < max_depth => {
                    lines.push(format!("{indent}[{key}]"));
                    walk_toml(val, depth + 1, max_depth, max_lines, lines);
                }
                toml::Value::Table(inner) => {
                    lines.push(format!("{indent}{key}: {{{}}}", key_count(inner.len())));
                }
                toml::Value::Array(arr) => {
                    lines.push(format!("{indent}{key}: [{}]", item_count(arr.len())));
                }
                _ => {
                    let val_str = val.to_string();
                    let truncated = if val_str.len() > 40 {
                        format!(
                            "{}...",
                            tilth_core::program::types::truncate_str(&val_str, 37)
                        )
                    } else {
                        val_str
                    };
                    lines.push(format!("{indent}{key}: {truncated}"));
                }
            }
        }
    }
}

fn key_value_outline(content: &str, max_lines: usize) -> String {
    content
        .lines()
        .take(max_lines)
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pins the contract that `toml::Value` exposes `Table` and `Array` enum
    /// variants and that top-level tables render as `[section]` headers. If a
    /// future `toml` bump renames either variant, this test fails at compile
    /// time (the variant doesn't exist) or behavior time (output is empty),
    /// instead of silently producing blank outlines for every TOML file tilth
    /// reads.
    #[test]
    fn toml_outline_section_headers_and_variants() {
        let content = "\
[package]
name = \"demo\"
version = \"0.1.0\"

[dependencies]
serde = \"1\"
tokio = { version = \"1\", features = [\"full\"] }

[features]
default = [\"std\"]
";
        let out = toml_outline(content, 100);
        assert!(
            out.contains("[package]"),
            "missing [package] header:\n{out}"
        );
        assert!(
            out.contains("[dependencies]"),
            "missing [dependencies] header:\n{out}"
        );
        assert!(
            out.contains("[features]"),
            "missing [features] header:\n{out}"
        );
        assert!(
            out.contains("name: \"demo\""),
            "missing scalar key under section:\n{out}"
        );
    }

    /// Tables beyond `max_depth` collapse to a key-count summary rather than
    /// expanding inline. Guards the depth-control path that uses
    /// `toml::Value::Table(inner)` in two arms — if a future bump merges them
    /// or changes the inner shape, the collapsed-summary format breaks first.
    #[test]
    fn toml_outline_deep_tables_collapse() {
        let content = "\
[a]
[a.b]
[a.b.c]
key = \"deep\"
";
        // max_depth in toml_outline is hard-coded to 2; `[a.b.c]` is depth 3.
        let out = toml_outline(content, 100);
        // The collapsed form names the key-count of the inner table.
        assert!(
            out.contains("c: {1 key}"),
            "deep table should collapse to key-count summary:\n{out}"
        );
    }

    /// Arrays render with item count, not their contents. Pins the
    /// `Value::Array` arm.
    #[test]
    fn toml_outline_arrays_show_item_count() {
        let content = "\
[build]
features = [\"a\", \"b\", \"c\", \"d\"]
";
        let out = toml_outline(content, 100);
        assert!(
            out.contains("features: [4 items]"),
            "array should render as item count, got:\n{out}"
        );
    }

    /// The JSON outline line of an object nested one level down that holds
    /// `n` keys.
    fn nested_object_line(n: usize) -> String {
        let keys: Vec<String> = (0..n).map(|i| format!("\"k{i}\": {i}")).collect();
        let content = format!("{{\"a\": {{\"b\": {{{}}}}}}}", keys.join(", "));
        json_outline(&content, 100)
    }

    /// A nested object's key list ended with `, ...` when it was cut, which
    /// says something is missing but not how much (#343).
    #[test]
    fn a_cut_json_key_list_counts_the_keys_it_leaves_out() {
        assert_eq!(
            nested_object_line(KEYS_SHOWN + 1),
            "a.b: {6 keys} [k0, k1, k2, k3, k4, and 1 more]"
        );
        assert_eq!(
            nested_object_line(KEYS_SHOWN),
            "a.b: {5 keys} [k0, k1, k2, k3, k4]"
        );
    }

    /// Parse errors produce a structured marker rather than a panic.
    #[test]
    fn toml_outline_parse_error_is_caught() {
        let out = toml_outline("this is not = valid toml [[[ at all", 10);
        assert!(
            out.starts_with("[parse error:"),
            "malformed TOML should surface as parse error marker, got:\n{out}"
        );
    }
}

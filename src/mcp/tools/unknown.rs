//! The argument names each object of a tool call takes, and the refusal of
//! any other.
//!
//! A name the object's schema does not list would otherwise do nothing,
//! and the call would answer a different question with nothing to say so.
//! So it is refused before any argument is read. The refusal names every
//! unknown argument and, for each, the nearest one the object takes: the
//! argument of the same meaning ([`MEANINGS`]), else the closest spelling,
//! else the whole list. A refused name is never also accepted.

use serde_json::Value;

use crate::format::noun;

/// Names that mean the same across tools, each group in order of
/// preference: the arguments some tool takes come first, then names a
/// caller may guess for them. An unknown name of a group is pointed at the
/// first of the group the object takes. A name sits in one group at most,
/// written in lower case without `_` or `-`, as [`normalized`] makes it.
const MEANINGS: [&[&str]; 8] = [
    // A revision, or a range of commits.
    &[
        "source", "log", "ref", "rev", "revision", "commit", "sha", "branch", "base", "head",
        "since", "against",
    ],
    // Lines of a file.
    &[
        "section",
        "sections",
        "start",
        "end",
        "line",
        "lines",
        "linerange",
        "startline",
        "endline",
        "offset",
        "limit",
        "range",
        "from",
        "to",
    ],
    // Which of a tool's ways of working to use.
    &["kind", "mode", "type", "searchtype", "method", "view"],
    // A file, or files.
    &[
        "path",
        "paths",
        "files",
        "glob",
        "patterns",
        "file",
        "filepath",
        "filepaths",
        "filename",
        "filenames",
    ],
    // A directory.
    &[
        "scope",
        "root",
        "dir",
        "directory",
        "folder",
        "cwd",
        "workdir",
        "workspace",
        "project",
        "projectroot",
        "repo",
    ],
    // What to look for.
    &[
        "query", "target", "search", "q", "symbol", "name", "term", "keyword", "regex", "needle",
    ],
    // Text to write.
    &[
        "content",
        "contents",
        "text",
        "body",
        "newcontent",
        "newtext",
        "newstring",
        "replacement",
    ],
    // The size of the answer.
    &["budget", "maxtokens", "tokens", "tokenbudget", "tokenlimit"],
];

/// The argument names one object of a call takes, by its schema: a tool's
/// arguments, or the fields of an entry in one of its arrays.
#[derive(Debug)]
pub(in crate::mcp) struct Takes {
    /// What a refusal calls the object: a tool's name, or `files[]`.
    object: String,
    /// The names its schema lists, in the order the schema holds them.
    names: Vec<String>,
}

/// A name sent that the object does not take.
#[derive(Debug, PartialEq, Eq)]
struct Unknown<'a> {
    /// The name as sent.
    sent: &'a str,
    /// The name the object takes nearest to it, if one is near.
    nearest: Option<&'a str>,
}

impl Takes {
    /// The names `schema`, an object's JSON schema, lists as its
    /// properties, for the object a refusal calls `object`.
    pub(super) fn of(object: impl Into<String>, schema: &Value) -> Self {
        let names = schema["properties"]
            .as_object()
            .map(|properties| properties.keys().cloned().collect())
            .unwrap_or_default();
        Self {
            object: object.into(),
            names,
        }
    }

    /// The name of the object.
    pub(super) fn object(&self) -> &str {
        &self.object
    }

    /// Refuse `value` when it holds a name the object does not take. A
    /// value that is not an object holds no names; its reader refuses it.
    pub(in crate::mcp) fn refuse_unknown(&self, value: &Value) -> Result<(), String> {
        let unknown = self.unknown(value);
        if unknown.is_empty() {
            Ok(())
        } else {
            Err(self.refusal(&unknown))
        }
    }

    /// Each name in `value` the object does not take, in the order `value`
    /// holds them.
    fn unknown<'a>(&'a self, value: &'a Value) -> Vec<Unknown<'a>> {
        let Some(map) = value.as_object() else {
            return Vec::new();
        };
        map.keys()
            .filter(|sent| !self.names.contains(sent))
            .map(|sent| Unknown {
                sent,
                nearest: self.nearest(sent),
            })
            .collect()
    }

    /// The name the object takes nearest to `sent`: the same name in
    /// another case or separator, else the first the object takes of the
    /// meaning `sent` has, else the closest spelling. A name whose meaning
    /// the object has no argument for has none near, however it is spelled.
    fn nearest(&self, sent: &str) -> Option<&str> {
        let sent = normalized(sent);
        if let Some(same) = self.taken(&sent) {
            return Some(same);
        }
        if let Some(meaning) = MEANINGS.iter().find(|group| group.contains(&sent.as_str())) {
            return meaning.iter().find_map(|name| self.taken(name));
        }
        // The rule `close_directories` uses for a mistyped directory: at
        // most one edit in three characters, a swapped pair one edit.
        let limit = (sent.chars().count() / 3).max(1);
        self.names
            .iter()
            .map(|name| (strsim::osa_distance(&sent, &normalized(name)), name))
            .filter(|&(distance, _)| distance <= limit)
            .min_by_key(|&(distance, _)| distance)
            .map(|(_, name)| name.as_str())
    }

    /// The name the object takes that is `name` once [`normalized`].
    fn taken(&self, name: &str) -> Option<&str> {
        self.names
            .iter()
            .find(|taken| normalized(taken) == name)
            .map(String::as_str)
    }

    /// The refusal of the `unknown` names: one line for the names that
    /// share a nearest argument, and one for those with none near, which
    /// lists every argument the object takes.
    fn refusal(&self, unknown: &[Unknown<'_>]) -> String {
        let mut lines: Vec<(Option<&str>, Vec<&str>)> = Vec::new();
        for name in unknown {
            match lines
                .iter_mut()
                .find(|(nearest, _)| *nearest == name.nearest)
            {
                Some((_, sent)) => sent.push(name.sent),
                None => lines.push((name.nearest, vec![name.sent])),
            }
        }
        let lines: Vec<String> = lines
            .into_iter()
            .map(|(nearest, sent)| {
                let takes = nearest.map_or_else(
                    || quoted(self.names.iter().map(String::as_str)),
                    |name| quoted([name]),
                );
                format!(
                    "unknown {} {}; {} takes {takes}",
                    noun(sent.len(), "argument", "arguments"),
                    quoted(sent),
                    self.object,
                )
            })
            .collect();
        lines.join("\n")
    }
}

/// `names`, each as a JSON string, joined by commas: a name holding a
/// quote or a control character shows escaped.
fn quoted<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    let quoted: Vec<String> = names
        .into_iter()
        .map(|name| Value::from(name).to_string())
        .collect();
    quoted.join(", ")
}

/// `name` in lower case without `_` or `-`, so `filePath`, `file_path`
/// and `file-path` are one name.
fn normalized(name: &str) -> String {
    name.chars()
        .filter(|c| !matches!(c, '_' | '-'))
        .flat_map(char::to_lowercase)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::BTreeSet;

    use super::super::definitions::{EDIT_TAKES, FILE_TAKES, tool_definitions, tool_takes};

    /// Every object a call holds: each tool, and the entries of
    /// `tilth_write`'s arrays.
    fn objects() -> Vec<&'static Takes> {
        let mut objects: Vec<&Takes> = tool_definitions(true)
            .iter()
            .filter_map(|tool| tool_takes(tool["name"].as_str()?, true))
            .collect();
        objects.extend([&*FILE_TAKES, &*EDIT_TAKES]);
        objects
    }

    /// The nearest name `object` takes to each of `sent`.
    fn nearest<'a>(object: &'a Takes, sent: &[&'a str]) -> Vec<Option<&'a str>> {
        sent.iter().map(|name| object.nearest(name)).collect()
    }

    #[test]
    fn every_object_takes_what_its_schema_lists() {
        let objects = objects();
        assert_eq!(objects.len(), 9, "{objects:?}");
        assert!(
            objects.iter().all(|object| !object.names.is_empty()),
            "{objects:?}"
        );
        assert_eq!(
            FILE_TAKES.names,
            ["content", "edits", "mode", "overwrite", "path"]
        );
        assert_eq!(EDIT_TAKES.names, ["content", "end", "start"]);
        assert!(tool_takes("tilth_write", false).is_none());
    }

    /// The meanings are checked against the schemas: each name is written
    /// as [`normalized`] makes it and sits in one group, each group leads
    /// with an argument some object takes, and whatever a group points a
    /// name at is an argument the object takes.
    #[test]
    fn every_meaning_points_at_an_argument_the_object_takes() {
        let mut seen = BTreeSet::new();
        for name in MEANINGS.iter().flat_map(|group| group.iter()) {
            assert_eq!(normalized(name), *name);
            assert!(seen.insert(name), "{name} is in two groups");
        }
        let objects = objects();
        for group in MEANINGS {
            assert!(
                objects
                    .iter()
                    .any(|object| object.taken(group[0]).is_some()),
                "no object takes {}",
                group[0]
            );
            for object in &objects {
                for (sent, nearest) in group.iter().zip(nearest(object, group)) {
                    if let Some(nearest) = nearest {
                        assert!(
                            object.names.iter().any(|name| name == nearest),
                            "{} took {sent} for {nearest}",
                            object.object
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn the_nearest_name_is_the_same_name_then_the_same_meaning_then_the_spelling() {
        let take = |tool| tool_takes(tool, true).unwrap();
        // The same name in another case or separator.
        assert_eq!(
            nearest(&EDIT_TAKES, &["End", "START"]),
            [Some("end"), Some("start")]
        );
        // The same meaning, as the argument the object takes.
        assert_eq!(
            nearest(take("tilth_diff"), &["ref", "commit", "range"]),
            [Some("source"), Some("source"), None]
        );
        assert_eq!(
            nearest(
                take("tilth_read"),
                &["offset", "limit", "file_path", "type"]
            ),
            [Some("section"), Some("section"), Some("path"), Some("mode")]
        );
        assert_eq!(
            nearest(take("tilth_grok"), &["query", "symbol", "dir"]),
            [Some("target"), Some("target"), Some("scope")]
        );
        assert_eq!(
            nearest(&EDIT_TAKES, &["line", "text"]),
            [Some("start"), Some("content")]
        );
        assert_eq!(
            nearest(&FILE_TAKES, &["file", "type"]),
            [Some("path"), Some("mode")]
        );
        // A meaning the object has no argument for is near nothing, even
        // when a name is spelled close to it: `path` is not `patch`.
        assert_eq!(nearest(take("tilth_diff"), &["path"]), [None]);
        // The spelling, at most one edit in three characters.
        assert_eq!(
            nearest(take("tilth_search"), &["querry", "contxet", "budge", "zzz"]),
            [Some("query"), Some("context"), Some("budget"), None]
        );
        assert_eq!(
            nearest(take("tilth_list"), &["pattern"]),
            [Some("patterns")]
        );
    }

    #[test]
    fn a_name_the_object_takes_is_not_unknown() {
        let value = serde_json::json!({ "start": "1:abc", "content": "", "Start": "x" });
        assert_eq!(
            EDIT_TAKES.unknown(&value),
            [Unknown {
                sent: "Start",
                nearest: Some("start")
            }]
        );
        assert_eq!(EDIT_TAKES.unknown(&serde_json::json!("x")), []);
        assert_eq!(EDIT_TAKES.unknown(&Value::Null), []);
    }

    /// A name holding a quote or a line break shows escaped, so the
    /// refusal stays one line per meaning.
    #[test]
    fn a_name_shows_as_a_json_string() {
        let value = serde_json::json!({ "a\"b\nc": 1 });
        assert_eq!(
            EDIT_TAKES.refuse_unknown(&value),
            Err(
                r#"unknown argument "a\"b\nc"; edits[] takes "content", "end", "start""#
                    .to_string()
            )
        );
    }
}

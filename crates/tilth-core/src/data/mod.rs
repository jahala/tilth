//! What a JSON, YAML or TOML file holds: its keys and its list items, each
//! with its lines.
//!
//! These formats define no names, call nothing and import nothing, so none of
//! them is a [`Lang`](crate::types::Lang): symbol search, callers and
//! dependencies never see them.

mod json;
mod toml;
mod yaml;

use std::fmt;
use std::path::Path;

use tree_sitter::{Node, Point, Tree};

use crate::lines::{LineRange, lines_between, lines_of};
use crate::parser::unread_nodes;
use crate::types::truncate_str;

/// A format whose files hold keys and lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DataFormat {
    /// JSON, with comments where a file has them.
    Json,
    /// YAML.
    Yaml,
    /// TOML.
    Toml,
}

impl DataFormat {
    /// The format of the file at `path`, by its ending.
    #[must_use]
    pub fn of(path: &Path) -> Option<Self> {
        match path.extension()?.to_str()? {
            "json" => Some(Self::Json),
            "yaml" | "yml" => Some(Self::Yaml),
            "toml" => Some(Self::Toml),
            _ => None,
        }
    }
}

/// The keys and list items of a data file.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DataOutline {
    /// Those at the top, in the order of the file. A file of several
    /// documents has one for each document.
    pub entries: Vec<DataEntry>,
    /// The lines that could not be read, ascending. What they hold may be
    /// missing from the entries. Empty for a file that keeps its format's
    /// rules.
    pub unread: Vec<LineRange>,
}

/// A key, a list item or a document of a data file.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DataEntry {
    /// What it is among the entries beside it.
    pub key: DataKey,
    /// From its first line to the last line of its value. They hold the
    /// lines of its `entries`, so those of a TOML table written in several
    /// places take in what stands between them.
    pub lines: LineRange,
    /// What the file has for its value on one line, cut to 60 bytes with
    /// `...` for the rest: a plain value with its quotes, the first line of a
    /// longer text, an alias (`*base`), or a list or a mapping written on one
    /// line (`[main, dev]`). Where the value stands on the lines below, its
    /// YAML anchor and tag (`&base`). `None` where there is nothing to say.
    pub value: Option<String>,
    /// The keys or the items its value holds.
    pub entries: Vec<Self>,
}

/// What names an entry among those beside it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DataKey {
    /// A key, without its quotes.
    Name(String),
    /// An item's place in its list, from 0.
    Item(usize),
    /// A document's place in its file, from 0, where the file has several.
    Document(usize),
}

/// As a step of a path: `.name`, or `."a.b"` for a name that would read as
/// more than one step, and `[2]` for an item or a document.
impl fmt::Display for DataKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Name(name) if name.is_empty() || name.contains(['.', '[', ']', '"']) => {
                write!(f, ".{name:?}")
            }
            Self::Name(name) => write!(f, ".{name}"),
            Self::Item(at) | Self::Document(at) => write!(f, "[{at}]"),
        }
    }
}

impl DataOutline {
    /// What `text` holds, read as `format`. `None` where nothing can be told
    /// of it: a parse past its bound of work, or nested more than 1,000
    /// levels deep.
    #[must_use]
    pub fn of(text: &str, format: DataFormat) -> Option<Self> {
        match format {
            DataFormat::Json => json::outline(text),
            DataFormat::Yaml => Some(yaml::outline(text)),
            DataFormat::Toml => toml::outline(text),
        }
    }

    /// Every entry with its path from the top, `jobs.check.steps[2]`, each
    /// before those it holds.
    #[must_use]
    pub fn by_path(&self) -> Vec<(String, &DataEntry)> {
        fn add<'a>(
            above: &str,
            entries: &'a [DataEntry],
            found: &mut Vec<(String, &'a DataEntry)>,
        ) {
            for entry in entries {
                let step = entry.key.to_string();
                let path = match above {
                    "" => step.strip_prefix('.').unwrap_or(&step).to_owned(),
                    above => format!("{above}{step}"),
                };
                found.push((path.clone(), entry));
                add(&path, &entry.entries, found);
            }
        }
        let mut found = Vec::new();
        add("", &self.entries, &mut found);
        found
    }
}

/// The entries of a file that holds `documents`: what the only one holds, or
/// an entry for each.
fn entries_of(mut documents: Vec<DataEntry>) -> Vec<DataEntry> {
    match documents.as_mut_slice() {
        [only] => std::mem::take(&mut only.entries),
        _ => documents,
    }
}

/// The lines of `text` that `tree`, the parse of all of it, did not read:
/// those its grammar could not, and the markers of a conflict, which stand
/// outside the ranges it was given.
fn unread_lines(tree: &Tree, text: &str) -> Vec<LineRange> {
    let ranges = tree.included_ranges();
    let ends = Point::new(text.lines().count(), 0);
    let starts = ranges
        .iter()
        .map(|range| (range.start_byte, range.start_point));
    let starts = starts.chain([(text.len(), ends)]);
    let outside = std::iter::once((0, Point::default()))
        .chain(ranges.iter().map(|range| (range.end_byte, range.end_point)))
        .zip(starts)
        .filter(|((end, _), (start, _))| end < start)
        .map(|((_, end), (_, start))| lines_between(end, start));
    let broken = unread_nodes(tree).into_iter().map(lines_of);
    outside.chain(broken).collect()
}

/// `lines` in order, those that touch as one.
fn in_order(mut lines: Vec<LineRange>) -> Vec<LineRange> {
    lines.sort_unstable();
    let mut ordered: Vec<LineRange> = Vec::with_capacity(lines.len());
    for next in lines {
        match ordered.last_mut() {
            Some(last) if next.first() <= last.last() + 1 => *last = last.joined(next),
            _ => ordered.push(next),
        }
    }
    ordered
}

/// The named children of `node` and of the errors among them, without its
/// comments: what a grammar could read inside a part it could not.
fn members(node: Node) -> Vec<Node> {
    let mut members = Vec::new();
    for child in node.named_children(&mut node.walk()) {
        if child.is_error() {
            members.extend(self::members(child));
        } else if !child.is_extra() {
            members.push(child);
        }
    }
    members
}

/// The most of a value an entry shows.
const MAX_VALUE: usize = 60;

/// The first line of `value`, cut to `MAX_VALUE` bytes, with `...` for the
/// rest of it.
fn short(value: &str) -> String {
    let value = value.trim();
    let first = value.lines().next().unwrap_or_default().trim_end();
    if first.len() == value.len() && value.len() <= MAX_VALUE {
        return value.to_owned();
    }
    let shown = truncate_str(first, MAX_VALUE - "...".len());
    format!("{shown}...")
}

/// `name` without the quotes around it.
pub(crate) fn unquoted(name: &str) -> &str {
    let inside = |quote| name.strip_prefix(quote)?.strip_suffix(quote);
    inside('"').or_else(|| inside('\'')).unwrap_or(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `text` holds, an entry a line: its lines, path and value.
    fn told(text: &str, format: DataFormat) -> Vec<String> {
        let outline = DataOutline::of(text, format).unwrap();
        let entries = outline.by_path();
        let told = entries.iter().map(|(path, entry)| {
            let (first, last) = (entry.lines.first(), entry.lines.last());
            let value = entry.value.as_deref();
            let value = value.map_or_else(String::new, |value| format!(" = {value}"));
            format!("{first}-{last} {path}{value}")
        });
        told.collect()
    }

    fn unread(text: &str, format: DataFormat) -> Vec<(u32, u32)> {
        let outline = DataOutline::of(text, format).unwrap();
        let unread = outline.unread.iter();
        unread.map(|lines| (lines.first(), lines.last())).collect()
    }

    const WORKFLOW: &str = "\
# The checks.
on:
  push:
    branches: [main]
jobs:
  check:
    runs-on: ubuntu-latest # the cheap one
    steps:
      - uses: actions/checkout@v4
      - name: Test
        if: always()
        run: |
          cargo test
          cargo doc

      - run: cargo fmt
  done:
";

    #[test]
    fn a_workflow_names_its_jobs_and_steps_with_their_lines() {
        assert_eq!(
            told(WORKFLOW, DataFormat::Yaml),
            [
                "2-4 on",
                "3-4 on.push",
                "4-4 on.push.branches = [main]",
                "4-4 on.push.branches[0] = main",
                "5-17 jobs",
                "6-16 jobs.check",
                "7-7 jobs.check.runs-on = ubuntu-latest",
                "8-16 jobs.check.steps",
                "9-9 jobs.check.steps[0]",
                "9-9 jobs.check.steps[0].uses = actions/checkout@v4",
                "10-14 jobs.check.steps[1]",
                "10-10 jobs.check.steps[1].name = Test",
                "11-11 jobs.check.steps[1].if = always()",
                "12-14 jobs.check.steps[1].run = cargo test...",
                "16-16 jobs.check.steps[2]",
                "16-16 jobs.check.steps[2].run = cargo fmt",
                "17-17 jobs.done",
            ]
        );
        assert_eq!(unread(WORKFLOW, DataFormat::Yaml), []);
    }

    #[test]
    fn yaml_keeps_anchors_aliases_tags_and_quotes_as_written() {
        let text = "\
base: &base
  image: 'a'
\"app\":
  <<: *base
  test: !reference [.x, script]
  port: \"80\"
  none:
  ports: [
    80,
  ]
? odd
: - - 1
";
        assert_eq!(
            told(text, DataFormat::Yaml),
            [
                "1-2 base = &base",
                "2-2 base.image = 'a'",
                "3-10 app",
                "4-4 app.<< = *base",
                "5-5 app.test = !reference [.x, script]",
                "5-5 app.test[0] = .x",
                "5-5 app.test[1] = script",
                "6-6 app.port = \"80\"",
                "7-7 app.none",
                "8-10 app.ports",
                "9-9 app.ports[0] = 80",
                "11-12 odd",
                "12-12 odd[0]",
                "12-12 odd[0][0] = 1",
            ]
        );
    }

    #[test]
    fn each_yaml_document_is_an_entry_where_there_are_several() {
        let one = "%YAML 1.2\n# one\n---\nkind: A\n";
        assert_eq!(told(one, DataFormat::Yaml), ["4-4 kind = A"]);
        let two = format!("{one}---\n# two\nkind: B\ntext: |\n  --- a\n---\n");
        assert_eq!(
            told(&two, DataFormat::Yaml),
            [
                "4-4 [0]",
                "4-4 [0].kind = A",
                "7-9 [1]",
                "7-7 [1].kind = B",
                "8-9 [1].text = --- a",
            ]
        );
    }

    /// The grammar stops at the first line it cannot read, in the document
    /// that holds it.
    #[test]
    fn lines_yaml_cannot_read_hide_no_others() {
        let text = "\
{{- if .Values.debug }}
kind: A
meta:
  labels:
    {{- include \"labels\" . | nindent 4 }}
    app: a
  {{- end }}
  name: b
---
a: [1
---
kind: C
";
        assert_eq!(
            told(text, DataFormat::Yaml),
            [
                "2-8 [0]",
                "2-2 [0].kind = A",
                "3-8 [0].meta",
                "4-6 [0].meta.labels",
                "6-6 [0].meta.labels.app = a",
                "8-8 [0].meta.name = b",
                "12-12 [1]",
                "12-12 [1].kind = C",
            ]
        );
        let lines = [(1, 1), (5, 5), (7, 7), (10, 10)];
        assert_eq!(unread(text, DataFormat::Yaml), lines);
    }

    /// The grammar counts a document's lines in 16 bits.
    #[test]
    fn a_yaml_document_past_the_grammars_count_of_lines_is_read_up_to_there() {
        let long = "- 1\n".repeat(yaml::MOST_LINES + 10);
        let text = format!("---\n{long}---\nlast: 1\n");
        let outline = DataOutline::of(&text, DataFormat::Yaml).unwrap();
        let [first, last] = outline.entries.as_slice() else {
            panic!("{} documents", outline.entries.len());
        };
        assert_eq!(first.entries.len(), yaml::MOST_LINES - 1);
        assert_eq!(last.entries[0].key, DataKey::Name("last".to_owned()));
        let most = yaml::MOST_LINES as u32;
        assert_eq!(unread(&text, DataFormat::Yaml), [(most + 1, most + 11)]);
    }

    /// Each line that stops the grammar has the document read once more, so
    /// a large one is read up to the line that is one too many.
    #[test]
    fn a_yaml_document_is_read_again_only_so_often() {
        let text = "a: 1\n{{- if }}\n".repeat(yaml::READ_AGAIN / 100_000);
        let filler = format!("text: {}\n", "x".repeat(400_000));
        let again = yaml::READ_AGAIN / (text.len() + filler.len());
        let outline = DataOutline::of(&(text.clone() + &filler), DataFormat::Yaml).unwrap();
        assert_eq!(outline.entries.len(), again + 1);
        let last = outline.unread.last().map(|lines| lines.last());
        assert_eq!(last, u32::try_from(text.lines().count() + 1).ok());
    }

    #[test]
    fn the_markers_of_a_conflict_hide_neither_side() {
        let conflict = "<<<<<<< HEAD\n  \"b\": 1,\n=======\n  \"b\": 2,\n>>>>>>> theirs\n";
        let json = format!("{{\n  \"a\": 0,\n{conflict}  \"c\": 3\n}}\n");
        let both = ["2-2 a = 0", "4-4 b = 1", "6-6 b = 2", "8-8 c = 3"];
        assert_eq!(told(&json, DataFormat::Json), both);
        let markers = [(3, 3), (5, 5), (7, 7)];
        assert_eq!(unread(&json, DataFormat::Json), markers);
        let yaml = json.replace(['{', '}', '"', ','], "");
        assert_eq!(told(&yaml, DataFormat::Yaml), both);
        assert_eq!(unread(&yaml, DataFormat::Yaml), markers);

        let toml = "<<<<<<< HEAD\na = 1\n=======\na = 2\n>>>>>>> theirs\n";
        assert_eq!(told(toml, DataFormat::Toml), ["2-4 a = 1"]);
        assert_eq!(unread(toml, DataFormat::Toml), [(1, 1), (3, 3), (5, 5)]);
    }

    #[test]
    fn json_reads_with_comments_and_says_where_it_breaks_the_rules() {
        let text = "\
{
  // why
  \"a.b\": [1, {\"c\": null}],
  \"d\": [
    {\"e\": \"f\"},
    []
  ],
}
";
        assert_eq!(
            told(text, DataFormat::Json),
            [
                "3-3 \"a.b\" = [1, {\"c\": null}]",
                "3-3 \"a.b\"[0] = 1",
                "3-3 \"a.b\"[1] = {\"c\": null}",
                "3-3 \"a.b\"[1].c = null",
                "4-7 d",
                "5-5 d[0] = {\"e\": \"f\"}",
                "5-5 d[0].e = \"f\"",
                "6-6 d[1] = []",
            ]
        );
        assert_eq!(unread(text, DataFormat::Json), [(7, 7)]);
    }

    /// The grammar gives the pairs of a text whose brackets do not close
    /// without what holds them.
    #[test]
    fn json_that_does_not_close_has_no_entries() {
        let text = "{\n  \"a\": 1,\n  \"b\": {\"c\": 2,\n";
        assert_eq!(told(text, DataFormat::Json), [""; 0]);
        assert_eq!(unread(text, DataFormat::Json), [(1, 3)]);
    }

    #[test]
    fn a_toml_table_holds_every_part_written_of_it() {
        let text = "\
[package]
name = \"a\"
metadata.'b.c' = 1

# The lints.
[profile.dev]
debug = true
[[bin]]
name = \"b\"
[bin.env]
KEY = \"\"\"
one
two\"\"\"
[[bin]]
name = \"c\"

[profile.release]
lto = { fat = true }
";
        assert_eq!(
            told(text, DataFormat::Toml),
            [
                "1-3 package",
                "2-2 package.name = \"a\"",
                "3-3 package.metadata",
                "3-3 package.metadata.\"b.c\" = 1",
                "6-18 profile",
                "6-7 profile.dev",
                "7-7 profile.dev.debug = true",
                "17-18 profile.release",
                "18-18 profile.release.lto = { fat = true }",
                "18-18 profile.release.lto.fat = true",
                "8-15 bin",
                "8-13 bin[0]",
                "9-9 bin[0].name = \"b\"",
                "10-13 bin[0].env",
                "11-13 bin[0].env.KEY = one...",
                "14-15 bin[1]",
                "15-15 bin[1].name = \"c\"",
            ]
        );
    }

    #[test]
    fn toml_reads_a_multiline_inline_table_with_a_trailing_comma() {
        let text = "[a.b]\nx = {\n  value = 3,\n}\n[a]\ndotted.one = 1\ndotted.two = 2\n";
        assert_eq!(
            told(text, DataFormat::Toml),
            [
                "1-7 a",
                "1-4 a.b",
                "2-4 a.b.x",
                "3-3 a.b.x.value = 3",
                "6-7 a.dotted",
                "6-6 a.dotted.one = 1",
                "7-7 a.dotted.two = 2",
            ]
        );
        assert_eq!(unread(text, DataFormat::Toml), []);
    }

    #[test]
    fn toml_inline_tables_keep_nested_values_and_comments_out_of_the_outline() {
        let text = concat!(
            "x = { # {ignored}\r\n",
            "  list = [\r\n",
            "    { z = '#,}', a = 0xFF, },\r\n",
            "  ],\r\n",
            "  empty = { # empty\r\n",
            "  },\r\n",
            "}\r\n",
            "y = {z = 2,}\r\n",
        );
        assert_eq!(
            told(text, DataFormat::Toml),
            [
                "1-7 x",
                "2-4 x.list",
                "3-3 x.list[0] = { z = '#,}', a = 0xFF, }",
                "3-3 x.list[0].z = '#,}'",
                "3-3 x.list[0].a = 0xFF",
                "5-6 x.empty",
                "8-8 y = {z = 2,}",
                "8-8 y.z = 2",
            ]
        );
        assert_eq!(unread(text, DataFormat::Toml), []);
    }

    #[test]
    fn toml_does_not_hide_malformed_inline_tables() {
        let text = "ok = 1\nbad = { value = , }\nafter = 2\n";
        let entries = told(text, DataFormat::Toml);
        assert_eq!(entries.first().map(String::as_str), Some("1-1 ok = 1"));
        assert_eq!(entries.last().map(String::as_str), Some("3-3 after = 2"));
        assert_eq!(unread(text, DataFormat::Toml), [(2, 2)]);
    }

    #[test]
    fn a_toml_text_of_several_lines_shows_without_its_quotes() {
        let text = "a = \"\"\"\none\"\"\"\nb = '''\none\ntwo'''\n";
        let shown = ["1-2 a = one", "3-5 b = one..."];
        assert_eq!(told(text, DataFormat::Toml), shown);
    }

    #[test]
    fn toml_reads_on_past_a_line_it_cannot_read() {
        let text = "a = 1\nb = = 2\n[c]\nd = 3\n";
        assert_eq!(
            told(text, DataFormat::Toml),
            ["1-1 a = 1", "2-2 b = 2", "3-4 c", "4-4 c.d = 3"]
        );
        assert_eq!(unread(text, DataFormat::Toml), [(2, 2)]);
    }

    #[test]
    fn a_long_value_is_cut_on_a_character() {
        let cut = |value: &str| told(&format!("a: {value}\n"), DataFormat::Yaml)[0].clone();
        let most = "x".repeat(MAX_VALUE);
        assert_eq!(cut(&most), format!("1-1 a = {most}"));
        let over = format!("{}é{}", "x".repeat(MAX_VALUE - 4), "x".repeat(9));
        assert_eq!(
            cut(&over),
            format!("1-1 a = {}...", "x".repeat(MAX_VALUE - 4))
        );
    }

    #[test]
    fn a_text_without_keys_has_no_entries() {
        for format in [DataFormat::Json, DataFormat::Yaml, DataFormat::Toml] {
            assert_eq!(told("", format), [""; 0], "{format:?}");
            assert_eq!(unread("", format), [], "{format:?}");
        }
        assert_eq!(told("just text\n", DataFormat::Yaml), [""; 0]);
        assert_eq!(told("[]\n", DataFormat::Json), [""; 0]);
    }
}

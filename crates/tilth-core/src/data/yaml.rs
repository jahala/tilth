//! The keys and items of a YAML text.
//!
//! The grammar gives up at the first line it cannot read, and says nothing of
//! those below it. One line of a template (`{{- if .Values.debug }}`) or the
//! marker of a merge conflict would hide the rest of its file, so a document
//! is read again without the lines that stopped it.

use tree_sitter::{Node, Range, Tree};

use super::{DataEntry, DataKey, DataOutline, entries_of, in_order, members, short, unquoted};
use crate::lines::{LineRange, LineStart, lines_between, lines_of};
use crate::parser::{tree_of, unread_nodes};

/// The most lines of a document the grammar reads: it counts them in 16 bits.
pub(super) const MOST_LINES: usize = i16::MAX as usize;

/// The most bytes of a document to read again in all, so that one with many
/// lines the grammar cannot read costs no more than one very large. The
/// lines from the next one that stops it on stay unread.
pub(super) const READ_AGAIN: usize = 4_000_000;

/// See [`DataOutline::of`].
pub(super) fn outline(text: &str) -> DataOutline {
    let mut documents = Vec::new();
    let mut unread = Vec::new();
    for document in documents_of(text) {
        let Some((tree, left_out)) = document.read() else {
            unread.extend(document.ranges(|_| true).into_iter().map(lines_in));
            continue;
        };
        unread.extend(left_out);
        unread.extend(unread_nodes(&tree).into_iter().map(lines_of));
        for document in members(tree.root_node()) {
            for value in members(document).into_iter().filter(is_value) {
                let key = DataKey::Document(documents.len());
                documents.push(entry(key, value, Some(value), text));
            }
        }
    }
    DataOutline {
        entries: entries_of(documents),
        unread: in_order(unread),
    }
}

/// The lines of one document of a text.
struct Document<'a> {
    text: &'a str,
    /// Where each starts, and last where the one below them does.
    starts: Vec<LineStart>,
}

/// The documents of `text`. A `---` that starts a line parts two of them
/// wherever it stands, but for the first, which comments and directives may
/// stand above.
fn documents_of(text: &str) -> Vec<Document<'_>> {
    let mut documents = Vec::new();
    let mut starts = vec![LineStart::default()];
    let mut has_content = false;
    for line in text.split_inclusive('\n') {
        let start = starts[starts.len() - 1];
        let marks = line.strip_prefix("---");
        let marks =
            marks.is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace));
        if marks && has_content {
            let starts = std::mem::replace(&mut starts, vec![start]);
            documents.push(Document { text, starts });
        }
        has_content = (has_content && !marks)
            || !(marks || line.trim().is_empty() || line.starts_with(['#', '%']));
        starts.push(start.after(line));
    }
    documents.push(Document { text, starts });
    documents
}

impl Document<'_> {
    /// Its tree, and the lines left out of it. `None` where no line of it
    /// could be read.
    fn read(&self) -> Option<(Tree, Vec<LineRange>)> {
        let count = self.starts.len() - 1;
        let bytes = self.starts[count].byte - self.starts[0].byte;
        let mut again = READ_AGAIN / bytes.max(1);
        let mut is_read: Vec<bool> = (0..count).map(|line| line < MOST_LINES).collect();
        loop {
            let ranges = self.ranges(|line| is_read[line]);
            // A parse given no ranges reads the whole text.
            if ranges.is_empty() {
                return None;
            }
            let tree = tree_of(&tree_sitter_yaml::LANGUAGE.into(), self.text, &ranges)?;
            let Some(stop) = self.stop(&tree, &is_read) else {
                let left_out = self.ranges(|line| !is_read[line]).into_iter();
                return Some((tree, left_out.map(lines_in).collect()));
            };
            if again == 0 {
                is_read[stop..].fill(false);
            } else {
                again -= 1;
                is_read[stop] = false;
            }
        }
    }

    /// The runs of the lines that are `wanted`.
    fn ranges(&self, wanted: impl Fn(usize) -> bool) -> Vec<Range> {
        let lines: Vec<usize> = (0..self.starts.len() - 1)
            .filter(|&line| wanted(line))
            .collect();
        let runs = lines.chunk_by(|line, next| line + 1 == *next);
        runs.map(|run| self.starts[run[0]].to(self.starts[run[0] + run.len()]))
            .collect()
    }

    /// The line that stopped the parse that gave `tree`, `None` where it read
    /// to the end: the first with text after what the tree holds, or the last
    /// it holds.
    fn stop(&self, tree: &Tree, is_read: &[bool]) -> Option<usize> {
        if !tree.root_node().is_error() {
            return None;
        }
        let end = tree.root_node().end_byte();
        let has_text_from = |line: usize, byte: usize| {
            let ends = self.starts[line + 1].byte;
            let from = byte.clamp(self.starts[line].byte, ends);
            is_read[line] && !self.text[from..ends].trim().is_empty()
        };
        let mut lines = 0..is_read.len();
        let after = lines.clone().find(|&line| has_text_from(line, end));
        after.or_else(|| lines.rfind(|&line| has_text_from(line, 0)))
    }
}

/// The lines of `range`, which holds whole ones.
fn lines_in(range: Range) -> LineRange {
    lines_between(range.start_point, range.end_point)
}

fn is_value(node: &Node) -> bool {
    matches!(node.kind(), "block_node" | "flow_node")
}

/// The entry `node` makes, whose value is `value`.
fn entry(key: DataKey, node: Node, value: Option<Node>, text: &str) -> DataEntry {
    let written = |node: Node| &text[node.byte_range()];
    let (marks, content): (Vec<Node>, Vec<Node>) = value
        .map_or_else(Vec::new, members)
        .into_iter()
        .partition(|part| matches!(part.kind(), "anchor" | "tag"));
    let content = content.first().copied();
    let is_text = |content: &Node| content.kind().ends_with("_scalar") || content.kind() == "alias";
    let holds = content.filter(|content| !is_text(content));
    let stands_below =
        |content: &Node| content.kind().starts_with("block_") || lines_of(*content).count() > 1;
    let shown = match content {
        // The lines of a block of text start below its `|`.
        Some(content) if content.kind() == "block_scalar" => written(content)
            .split_once('\n')
            .map(|(_, lines)| short(lines)),
        _ if holds.is_some_and(|holds| stands_below(&holds)) => {
            let marks: Vec<&str> = marks.into_iter().map(written).collect();
            (!marks.is_empty()).then(|| marks.join(" "))
        }
        _ => value.map(|value| short(written(value))),
    };
    DataEntry {
        key,
        lines: lines_of(node),
        value: shown,
        entries: holds.map_or_else(Vec::new, |holds| held(holds, text)),
    }
}

/// What `node`, a mapping or a sequence, holds.
fn held(node: Node, text: &str) -> Vec<DataEntry> {
    let parts = members(node).into_iter();
    if node.kind().ends_with("_mapping") {
        return parts.map(|part| pair(part, text)).collect();
    }
    let items = parts.enumerate().map(|(at, part)| {
        let key = DataKey::Item(at);
        match part.kind() {
            // `[a: b]`: the item is a mapping of one key.
            "flow_pair" => DataEntry {
                key,
                lines: lines_of(part),
                value: Some(short(&text[part.byte_range()])),
                entries: vec![pair(part, text)],
            },
            "block_sequence_item" => {
                let value = members(part).into_iter().find(is_value);
                entry(key, part, value, text)
            }
            _ => entry(key, part, Some(part), text),
        }
    });
    items.collect()
}

/// The entry of `node`, a key of a mapping with its value, or a key alone.
fn pair(node: Node, text: &str) -> DataEntry {
    let key = if is_value(&node) {
        Some(node)
    } else {
        node.child_by_field_name("key")
    };
    let name = key.map_or("", |key| &text[key.byte_range()]);
    let name = name.lines().next().unwrap_or_default();
    let name = DataKey::Name(unquoted(name).to_owned());
    entry(name, node, node.child_by_field_name("value"), text)
}

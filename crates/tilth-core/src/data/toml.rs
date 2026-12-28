//! The keys and items of a TOML text.

use std::collections::HashMap;

use toml_parser::Source;
use toml_parser::parser::{EventKind, RecursionGuard, ValidateWhitespace, parse_document};
use tree_sitter::{Node, Point, Range};

use super::{DataEntry, DataKey, DataOutline, in_order, members, short, unquoted, unread_lines};
use crate::lines::{LineRange, line_of, lines_of};
use crate::parser::{tree, tree_of};

/// See [`DataOutline::of`].
pub(super) fn outline(text: &str) -> Option<DataOutline> {
    let grammar = tree_sitter_toml_ng::LANGUAGE.into();
    let tree = tree(&grammar, text)?;
    if tree.root_node().has_error() && text.contains('{') {
        let ranges = inline_table_ranges(text);
        if !ranges.is_empty()
            && let Some(modern) = tree_of(&grammar, text, &ranges)
            && !modern.root_node().has_error()
        {
            return Some(DataOutline {
                entries: gathered(held(modern.root_node(), text)),
                unread: Vec::new(),
            });
        }
    }
    Some(DataOutline {
        entries: gathered(held(tree.root_node(), text)),
        unread: in_order(unread_lines(&tree, text)),
    })
}

/// A view of TOML 1.1 without the newlines, comments and trailing commas
/// that the tree-sitter grammar rejects inside inline tables. Keep original
/// positions so that all value and line spans survive.
fn inline_table_ranges(text: &str) -> Vec<Range> {
    let source = Source::new(text);
    let tokens = source.lex().into_vec();
    let mut events = Vec::new();
    let mut receiver = ValidateWhitespace::new(&mut events, source);
    let mut error = None;
    parse_document(
        &tokens,
        &mut RecursionGuard::new(&mut receiver, 80),
        &mut error,
    );
    if error.is_some() {
        return Vec::new();
    }

    let mut containers = Vec::new();
    let mut next = None;
    let skipped: Vec<_> = events
        .into_iter()
        .rev()
        .filter_map(|event| {
            let kind = event.kind();
            match kind {
                EventKind::InlineTableClose | EventKind::ArrayClose => containers.push(kind),
                EventKind::InlineTableOpen | EventKind::ArrayOpen => {
                    containers.pop();
                }
                EventKind::Newline | EventKind::Comment => {
                    return (containers.last() == Some(&EventKind::InlineTableClose))
                        .then(|| event.span());
                }
                EventKind::Whitespace => return None,
                _ => {}
            }
            let trailing = kind == EventKind::ValueSep && next == Some(EventKind::InlineTableClose);
            next = Some(kind);
            trailing.then(|| event.span())
        })
        .collect();
    if skipped.is_empty() {
        return Vec::new();
    }

    let mut newlines = memchr::memchr_iter(b'\n', text.as_bytes()).peekable();
    let (mut row, mut line_start) = (0, 0);
    let mut point_at = |byte| {
        while let Some(newline) = newlines.next_if(|&newline| newline < byte) {
            line_start = newline + 1;
            row += 1;
        }
        Point::new(row, byte - line_start)
    };

    let mut ranges = Vec::new();
    let (mut start_byte, mut start_point) = (0, Point::default());
    let spans = skipped
        .into_iter()
        .rev()
        .map(|span| (span.start(), span.end()));
    for (before, after) in spans.chain([(text.len(), text.len())]) {
        let end_point = point_at(before);
        if start_byte < before {
            ranges.push(Range {
                start_byte,
                start_point,
                end_byte: before,
                end_point,
            });
        }
        start_byte = after;
        start_point = point_at(after);
    }
    ranges
}

/// What `node`, the text, a table or an array, holds, as written.
fn held(node: Node, text: &str) -> Vec<DataEntry> {
    let members = members(node).into_iter();
    if node.kind() == "array" {
        let items = members.enumerate();
        return items
            .map(|(at, value)| of_value(DataKey::Item(at), lines_of(value), value, text))
            .collect();
    }
    members.filter_map(|member| written(member, text)).collect()
}

/// The entry of `node`, a pair or a table, under the names its key leads
/// through: `a.b = 1` and `[a.b]` are `b` in an entry of `a`.
fn written(node: Node, text: &str) -> Option<DataEntry> {
    let is_key = |child: &Node| child.kind().ends_with("_key");
    let key = node.named_children(&mut node.walk()).find(is_key)?;
    let mut names = names(key, text);
    let name = DataKey::Name(names.pop()?);
    let entry = match node.kind() {
        "pair" => {
            let value = members(node).pop().filter(|value| !is_key(value))?;
            of_value(name, lines_of(node), value, text)
        }
        "table" | "table_array_element" => {
            // The node of a table runs on to the next one.
            let last = members(node).pop().unwrap_or(key);
            let lines = LineRange::one(line_of(node)).joined(lines_of(last));
            let entries = held(node, text);
            let table = |key, entries| DataEntry {
                key,
                lines,
                value: None,
                entries,
            };
            if node.kind() == "table" {
                table(name, entries)
            } else {
                table(name, vec![table(DataKey::Item(0), entries)])
            }
        }
        _ => return None,
    };
    let above = names.into_iter().rev();
    Some(above.fold(entry, |entry, name| DataEntry {
        key: DataKey::Name(name),
        lines: entry.lines,
        value: None,
        entries: vec![entry],
    }))
}

/// The entry of `value` under `key`, on `lines`.
fn of_value(key: DataKey, lines: LineRange, value: Node, text: &str) -> DataEntry {
    let holds = matches!(value.kind(), "array" | "inline_table");
    let mut written = &text[value.byte_range()];
    // A text of several lines stands between its quotes.
    if let Some(quotes @ ("\"\"\"" | "'''")) = written.lines().next() {
        written = written[quotes.len()..].trim_end_matches(quotes);
    }
    DataEntry {
        key,
        lines,
        value: (!holds || lines_of(value).count() == 1).then(|| short(written)),
        entries: if holds { held(value, text) } else { Vec::new() },
    }
}

/// The names `key` leads through.
fn names(key: Node, text: &str) -> Vec<String> {
    if key.kind() == "dotted_key" {
        let keys = members(key).into_iter();
        return keys.flat_map(|key| names(key, text)).collect();
    }
    vec![unquoted(&text[key.byte_range()]).to_owned()]
}

/// `written`, each table and list once with all that is written of it.
/// `[profile.dev]` and `[profile.release]` both add to `profile`, each
/// `[[bin]]` adds an item to `bin`, and `[bin.sub]` adds to its last item.
fn gathered(written: Vec<DataEntry>) -> Vec<DataEntry> {
    let mut entries: Vec<DataEntry> = Vec::with_capacity(written.len());
    let mut places = HashMap::new();
    for mut next in written {
        let place = match (&next.key, entries.last_mut()) {
            (DataKey::Name(_), Some(item)) if matches!(item.key, DataKey::Item(_)) => {
                item.lines = item.lines.joined(next.lines);
                item.entries.push(next);
                continue;
            }
            (DataKey::Name(name), _) => *places.entry(name.clone()).or_insert(entries.len()),
            _ => {
                next.key = DataKey::Item(entries.len());
                entries.len()
            }
        };
        match entries.get_mut(place) {
            Some(first) => {
                first.lines = first.lines.joined(next.lines);
                first.entries.extend(next.entries);
            }
            None => entries.push(next),
        }
    }
    for entry in &mut entries {
        entry.entries = gathered(std::mem::take(&mut entry.entries));
    }
    entries
}

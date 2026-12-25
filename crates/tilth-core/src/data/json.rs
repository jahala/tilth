//! The keys and items of a JSON text.

use tree_sitter::Node;

use super::{
    DataEntry, DataKey, DataOutline, entries_of, in_order, members, short, unquoted, unread_lines,
};
use crate::lines::lines_of;
use crate::parser::tree;

/// See [`DataOutline::of`]. A text whose brackets do not close has no
/// entries: the grammar then says of no key what holds it.
pub(super) fn outline(text: &str) -> Option<DataOutline> {
    let tree = tree(&tree_sitter_json::LANGUAGE.into(), text)?;
    let root = tree.root_node();
    let mut values = root.named_children(&mut root.walk()).collect::<Vec<_>>();
    values.retain(|value| !(root.is_error() || value.is_error() || value.is_extra()));
    let documents = items(values, DataKey::Document, text);
    Some(DataOutline {
        entries: entries_of(documents),
        unread: in_order(unread_lines(&tree, text)),
    })
}

/// An entry for each of `values`.
fn items(values: Vec<Node>, key: fn(usize) -> DataKey, text: &str) -> Vec<DataEntry> {
    let values = values.into_iter().enumerate();
    values
        .map(|(at, value)| entry(key(at), value, Some(value), text))
        .collect()
}

/// The entry `node` makes, whose value is `value`.
fn entry(key: DataKey, node: Node, value: Option<Node>, text: &str) -> DataEntry {
    let lines = lines_of(node);
    let holds = value.filter(|value| matches!(value.kind(), "object" | "array"));
    let shown = value.filter(|&value| holds.is_none() || lines_of(value).count() == 1);
    DataEntry {
        key,
        lines,
        value: shown.map(|value| short(&text[value.byte_range()])),
        entries: holds.map_or_else(Vec::new, |value| held(value, text)),
    }
}

/// What `value`, an object or an array, holds.
fn held(value: Node, text: &str) -> Vec<DataEntry> {
    if value.kind() == "array" {
        return items(members(value), DataKey::Item, text);
    }
    let pairs = members(value).into_iter();
    pairs
        .filter_map(|pair| {
            let name = &text[pair.child_by_field_name("key")?.byte_range()];
            let name = unquoted(name).to_owned();
            let value = pair.child_by_field_name("value");
            Some(entry(DataKey::Name(name), pair, value, text))
        })
        .collect()
}

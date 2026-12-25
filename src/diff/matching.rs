use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;

use tilth_core::program::lang::outline_language;
use tilth_core::program::outline::{header_end, walk_top_level};
use tilth_core::{Lang, OutlineEntry, OutlineKind};

use super::{ChangeType, DiffSymbol, Edit, MatchConfidence, Span, SymbolChange, SymbolIdentity};

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Build the `DiffSymbol` entries of one side of a diff from its content,
/// parsed once: the outline and the declaration headers come from the same
/// tree.
///
/// A function's signature is read from its syntax tree: the whole header
/// before the body, however many lines it spans, keyed by its tokens. The
/// outline's signature is display text, so keying on it would flag a
/// header that was only re-wrapped or had a comment added. A Rust trait impl
/// is named by its trait too (`impl From<A> for Foo`), so the impls of two
/// traits for one type, and their methods, stay apart.
pub(crate) fn build_diff_symbols(content: &str, lang: Lang) -> Vec<DiffSymbol> {
    let Some(language) = outline_language(lang) else {
        return Vec::new();
    };
    let Some(tree) = tilth_core::program::parser::tree(&language, content) else {
        return Vec::new();
    };
    let lines: Vec<&str> = content.lines().collect();
    let mut entries = walk_top_level(tree.root_node(), &lines, lang);
    let nodes = DeclarationNodes::of(tree.root_node());
    if lang == Lang::Rust {
        name_trait_impls(&mut entries, &nodes, content.as_bytes());
    }
    let mut out = Vec::new();
    build_symbols_recursive(&entries, &lines, lang, &Parent::default(), &mut out);
    apply_headers(&mut out, &nodes, content.as_bytes(), lang);
    out
}

/// Pair entries within one identity bucket (same name+kind — i.e. overloads).
/// Exact content-hash twins are paired first regardless of position, so an
/// unchanged overload matches its real counterpart even after reordering or
/// insertion; the remainder pair in positional order. Old/new entries left
/// over (unequal counts) are simply absent from the result and fall through
/// to the structural/fuzzy phases.
fn pair_overloads(
    old: &[DiffSymbol],
    new: &[DiffSymbol],
    old_indices: &[usize],
    new_indices: &[usize],
) -> Vec<(usize, usize)> {
    let mut pairs = Vec::with_capacity(old_indices.len().min(new_indices.len()));
    let mut new_used = vec![false; new_indices.len()];
    let mut old_unpaired: Vec<usize> = Vec::new();

    // Pass 1: exact content-hash matches (order-independent).
    for &oi in old_indices {
        let twin = new_indices
            .iter()
            .enumerate()
            .map(|(slot, &ni)| (slot, ni))
            .find(|&(slot, ni)| !new_used[slot] && old[oi].content_hash == new[ni].content_hash);
        if let Some((slot, ni)) = twin {
            new_used[slot] = true;
            pairs.push((oi, ni));
        } else {
            old_unpaired.push(oi);
        }
    }

    // Pass 2: pair the leftovers in positional order.
    let mut remaining_new = new_indices
        .iter()
        .enumerate()
        .filter(|(slot, _)| !new_used[*slot])
        .map(|(_, &ni)| ni);
    for oi in old_unpaired {
        if let Some(ni) = remaining_new.next() {
            pairs.push((oi, ni));
        }
    }

    pairs
}

/// The symbols a change is about: a matched pair, or one side alone.
#[derive(Clone, Copy)]
enum Sides<'a> {
    Both(&'a DiffSymbol, &'a DiffSymbol),
    Old(&'a DiffSymbol),
    New(&'a DiffSymbol),
}

/// A change, and its symbol when only one side has it: a match in another
/// file is still to be looked for.
pub(super) type Matched<'a> = (SymbolChange, Option<&'a DiffSymbol>);

/// A change between an old and a new symbol, either of which may be absent.
fn change_of(
    sides: Sides<'_>,
    change: ChangeType,
    match_confidence: MatchConfidence,
) -> Matched<'_> {
    let (old, new, named) = match sides {
        Sides::Both(old, new) => (Some(old), Some(new), new),
        Sides::Old(old) => (Some(old), None, old),
        Sides::New(new) => (None, Some(new), new),
    };
    let alone = (old.is_none() || new.is_none()).then_some(named);
    let change = SymbolChange {
        name: named.identity.name.clone(),
        binds: named.binds.clone(),
        parent: named.parent.clone(),
        kind: named.identity.kind,
        change,
        match_confidence,
        old_span: old.map(|s| s.span),
        new_span: new.map(|s| s.span),
        old_sig: old.and_then(|s| s.signature.clone()),
        new_sig: new.and_then(|s| s.signature.clone()),
        lines: Vec::new(),
    };
    (change, alone)
}

/// The change to a symbol that was `old` under another name or in another
/// type.
fn renamed(old: &DiffSymbol) -> ChangeType {
    ChangeType::Renamed {
        old_name: old.identity.name.clone(),
        old_parent: old.parent.clone(),
    }
}

/// Three-phase symbol matching: identity → structural → fuzzy.
///
/// Returns a `SymbolChange` for **every** matched pair (including unchanged)
/// plus any unmatched old (Deleted) and unmatched new (Added), in file order.
pub(crate) fn match_symbols(old: &[DiffSymbol], new: &[DiffSymbol]) -> Vec<SymbolChange> {
    let matched = match_with_texts(old, new).into_iter();
    matched.map(|(change, _)| change).collect()
}

/// [`match_symbols`], with the symbol of each change that only one side has.
pub(super) fn match_with_texts<'a>(
    old: &'a [DiffSymbol],
    new: &'a [DiffSymbol],
) -> Vec<Matched<'a>> {
    let mut old_matched = vec![false; old.len()];
    let mut new_matched = vec![false; new.len()];
    let mut changes: Vec<Matched> = Vec::new();

    // ------------------------------------------------------------------
    // Phase 1: Identity match
    // ------------------------------------------------------------------
    let old_by_id = index_by_identity(old);
    let new_by_id = index_by_identity(new);

    for (id, old_indices) in &old_by_id {
        if let Some(new_indices) = new_by_id.get(id) {
            // Pair overloads by exact content-hash first, then the remainder
            // by position. Naive positional zip mis-pairs a reordered or
            // mid-list-inserted overload with its positional neighbour and
            // reports a spurious edit.
            for (oi, ni) in pair_overloads(old, new, old_indices, new_indices) {
                let (o, n) = (&old[oi], &new[ni]);
                old_matched[oi] = true;
                new_matched[ni] = true;
                let change = if o.content_hash == n.content_hash {
                    ChangeType::Unchanged
                } else {
                    ChangeType::Edited(edit_between(o, n))
                };
                changes.push(change_of(Sides::Both(o, n), change, MatchConfidence::Exact));
            }
            // Leftovers on either side fall through to the later phases.
        }
    }

    // ------------------------------------------------------------------
    // Phase 2: Structural hash match (unmatched only)
    // ------------------------------------------------------------------
    let same = same_text(&unmatched(old, &old_matched), &unmatched(new, &new_matched));
    for (old_idxs, new_idxs) in same {
        for &oi in &old_idxs {
            old_matched[oi] = true;
        }
        for &ni in &new_idxs {
            new_matched[ni] = true;
        }
        if let ([oi], [ni]) = (&old_idxs[..], &new_idxs[..]) {
            let (o, n) = (&old[*oi], &new[*ni]);
            changes.push(change_of(
                Sides::Both(o, n),
                renamed(o),
                MatchConfidence::Structural,
            ));
            continue;
        }
        // Ambiguous — every candidate on both sides stays unpaired.
        let confidence = MatchConfidence::Ambiguous((old_idxs.len() + new_idxs.len()) as u32);
        let gone = old_idxs.iter().map(|&oi| Sides::Old(&old[oi]));
        let come = new_idxs.iter().map(|&ni| Sides::New(&new[ni]));
        changes.extend(gone.map(|side| change_of(side, ChangeType::Deleted, confidence.clone())));
        changes.extend(come.map(|side| change_of(side, ChangeType::Added, confidence.clone())));
    }

    // ------------------------------------------------------------------
    // Phase 3: Fuzzy similarity (still-unmatched)
    // ------------------------------------------------------------------
    let similar = similar_text(&unmatched(old, &old_matched), &unmatched(new, &new_matched));

    // Greedy: the best pair first.
    for ((oi, o), (ni, n), score) in similar {
        if old_matched[oi] || new_matched[ni] {
            continue;
        }
        old_matched[oi] = true;
        new_matched[ni] = true;

        let change = if o.identity.name == n.identity.name {
            ChangeType::Edited(Edit::Body)
        } else {
            renamed(o)
        };
        changes.push(change_of(
            Sides::Both(o, n),
            change,
            MatchConfidence::Fuzzy(score),
        ));
    }

    // ------------------------------------------------------------------
    // Remaining: unmatched old → Deleted, unmatched new → Added
    // ------------------------------------------------------------------
    for (i, matched) in old_matched.iter().enumerate() {
        if !matched {
            changes.push(change_of(
                Sides::Old(&old[i]),
                ChangeType::Deleted,
                MatchConfidence::Exact,
            ));
        }
    }
    for (i, matched) in new_matched.iter().enumerate() {
        if !matched {
            changes.push(change_of(
                Sides::New(&new[i]),
                ChangeType::Added,
                MatchConfidence::Exact,
            ));
        }
    }

    // The phases walk hash maps, whose order changes from run to run. Sort
    // so the output is the same every time, in file order.
    changes.sort_by(|(a, _), (b, _)| {
        (a.span(), a.qualified_name(), a.old_span).cmp(&(b.span(), b.qualified_name(), b.old_span))
    });
    changes
}

// ---------------------------------------------------------------------------
// Which texts match
// ---------------------------------------------------------------------------

/// How alike two texts are, from 0 to 1, when one symbol may have become the
/// other.
const SIMILAR: f32 = 0.8;

/// A symbol to match, under the key its caller knows it by.
pub(super) type Keyed<'a, K> = (K, &'a DiffSymbol);

/// The old and the new symbols of one kind whose text has the same
/// structure, by their keys: one of each is a pair, and more fit each other
/// equally well.
pub(super) fn same_text<K: Copy>(old: &[Keyed<K>], new: &[Keyed<K>]) -> Vec<(Vec<K>, Vec<K>)> {
    let mut groups: HashMap<(OutlineKind, u64), (Vec<K>, Vec<K>)> = HashMap::new();
    let structure = |symbol: &DiffSymbol| (symbol.identity.kind, symbol.structural_hash);
    for &(key, symbol) in old {
        groups.entry(structure(symbol)).or_default().0.push(key);
    }
    for &(key, symbol) in new {
        groups.entry(structure(symbol)).or_default().1.push(key);
    }
    let mut groups: Vec<_> = groups.into_values().collect();
    groups.retain(|(old, new)| !old.is_empty() && !new.is_empty());
    groups
}

/// Each old and new symbol of one kind whose texts are [`SIMILAR`], and how
/// alike they are, the most alike first.
#[expect(
    clippy::cast_precision_loss,
    reason = "by design: a size ratio; line lengths fit the f32 mantissa"
)]
pub(super) fn similar_text<'a, K: Copy>(
    old: &[Keyed<'a, K>],
    new: &[Keyed<'a, K>],
) -> Vec<(Keyed<'a, K>, Keyed<'a, K>, f32)> {
    let mut similar = Vec::new();
    for &old in old {
        for &new in new {
            if old.1.identity.kind != new.1.identity.kind {
                continue;
            }
            let (a, b) = (&old.1.source_text, &new.1.source_text);
            let (shorter, longer) = (a.len().min(b.len()), a.len().max(b.len()));
            if longer == 0 || (shorter as f32 / longer as f32) < SIMILAR {
                continue;
            }
            let score = strsim::sorensen_dice(a, b) as f32;
            if score >= SIMILAR {
                similar.push((old, new, score));
            }
        }
    }
    similar.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));
    similar
}

/// What changed between two texts that differ.
pub(super) fn edit_between(old: &DiffSymbol, new: &DiffSymbol) -> Edit {
    if old.signature_key == new.signature_key {
        Edit::Body
    } else {
        Edit::Signature
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// The symbols not yet matched, by their index.
fn unmatched<'a>(symbols: &'a [DiffSymbol], matched: &[bool]) -> Vec<Keyed<'a, usize>> {
    let symbols = symbols.iter().enumerate();
    symbols.filter(|&(i, _)| !matched[i]).collect()
}

/// The entries enclosing a symbol, outermost first.
#[derive(Default)]
struct Parent {
    /// Their names joined by `::`, as the symbol's identity keys them.
    path: String,
    /// Their names as shown, joined by `::`.
    display: String,
}

impl Parent {
    /// The parent of the children of the entry named `name` inside this one.
    /// Each name is joined as it is, never split again, since a name such
    /// as `impl fmt::Display for Foo` holds a `::` of its own.
    fn child(&self, name: &str) -> Self {
        let join = |path: &str, segment: &str| {
            if path.is_empty() {
                segment.to_string()
            } else {
                format!("{path}::{segment}")
            }
        };
        Self {
            path: join(&self.path, name),
            display: join(&self.display, &display_segment(name)),
        }
    }
}

/// How an enclosing entry reads in a qualified name: a Rust `impl Foo` block
/// by its type, so a method reads `Foo::method`, and a trait impl in Rust's
/// qualified form, `<Foo as From<A>>::from`.
fn display_segment(name: &str) -> String {
    name.strip_prefix("impl ").map_or_else(
        || name.to_string(),
        |header| {
            header.split_once(" for ").map_or_else(
                || header.to_string(),
                |(trait_name, ty)| format!("<{ty} as {trait_name}>"),
            )
        },
    )
}

fn index_by_identity(symbols: &[DiffSymbol]) -> HashMap<SymbolIdentity, Vec<usize>> {
    let mut map: HashMap<SymbolIdentity, Vec<usize>> = HashMap::new();
    for (i, sym) in symbols.iter().enumerate() {
        map.entry(sym.identity.clone()).or_default().push(i);
    }
    map
}

fn build_symbols_recursive(
    entries: &[OutlineEntry],
    lines: &[&str],
    lang: Lang,
    parent: &Parent,
    out: &mut Vec<DiffSymbol>,
) {
    for entry in entries {
        let source = extract_source(lines, entry.start_line, entry.end_line);
        let content_hash = hash_string(&source);
        let structural_hash = compute_structural_hash(&source, &entry.name, lang);

        let identity = SymbolIdentity {
            kind: entry.kind,
            parent_path: parent.path.clone(),
            name: entry.name.clone(),
        };

        out.push(DiffSymbol {
            identity,
            binds: entry.binds.clone(),
            span: (entry.start_line, entry.end_line),
            signature: entry.signature.clone(),
            parent: parent.display.clone(),
            content_hash,
            structural_hash,
            signature_key: text_signature_key(entry.signature.as_deref()),
            source_text: source,
        });

        // Recurse into children, with this entry as their parent.
        if !entry.children.is_empty() {
            let child_parent = parent.child(&entry.name);
            build_symbols_recursive(&entry.children, lines, lang, &child_parent, out);
        }
    }
}

// ---------------------------------------------------------------------------
// Declaration headers
// ---------------------------------------------------------------------------

/// Node kinds the outline reports as functions. Their header, everything
/// before the body, is the signature.
const FUNCTION_NODE_KINDS: &[&str] = &[
    "function_declaration",
    "function_definition",
    "function_item",
    "generator_function_declaration",
    "method_definition",
    "method_declaration",
    "constructor_declaration",
    "init_declaration",
    "deinit_declaration",
    "protocol_function_declaration",
    "abstract_method_signature",
    "method",
    "singleton_method",
];

/// The key of a signature known only as outline text, with runs of
/// whitespace counted as one space.
fn text_signature_key(signature: Option<&str>) -> u64 {
    let text = signature.unwrap_or("");
    hash_string(&text.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// The function and Rust impl nodes of one tree, by the row each ends on,
/// so a symbol finds its node without scanning every node.
struct DeclarationNodes<'t> {
    functions: HashMap<usize, Vec<tree_sitter::Node<'t>>>,
    impls: HashMap<usize, Vec<tree_sitter::Node<'t>>>,
}

impl<'t> DeclarationNodes<'t> {
    fn of(root: tree_sitter::Node<'t>) -> Self {
        let mut nodes = Self {
            functions: HashMap::new(),
            impls: HashMap::new(),
        };
        let mut cursor = root.walk();
        loop {
            let node = cursor.node();
            let by_end = if FUNCTION_NODE_KINDS.contains(&node.kind()) {
                Some(&mut nodes.functions)
            } else if node.kind() == "impl_item" {
                Some(&mut nodes.impls)
            } else {
                None
            };
            if let Some(map) = by_end {
                map.entry(node.end_position().row).or_default().push(node);
            }
            if cursor.goto_first_child() || cursor.goto_next_sibling() {
                continue;
            }
            loop {
                if !cursor.goto_parent() {
                    return nodes;
                }
                if cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// The outermost node of `by_end` for the span of an outline entry. It
    /// runs from an `export` keyword or an attribute to the end of the
    /// declaration, so the node ends on the last line and starts within it.
    fn for_span(
        by_end: &HashMap<usize, Vec<tree_sitter::Node<'t>>>,
        (start_line, end_line): Span,
    ) -> Option<tree_sitter::Node<'t>> {
        let first = (start_line as usize).saturating_sub(1);
        let last = (end_line as usize).saturating_sub(1);
        by_end
            .get(&last)?
            .iter()
            .filter(|n| (first..=last).contains(&n.start_position().row))
            .min_by_key(|n| n.start_position().row)
            .copied()
    }
}

/// Name each Rust impl of a trait by its trait and type, `impl From<A> for
/// Foo`, where the outline names it by its type alone.
fn name_trait_impls(entries: &mut [OutlineEntry], nodes: &DeclarationNodes, source: &[u8]) {
    for entry in entries {
        if entry.kind == OutlineKind::Module && entry.name.starts_with("impl ") {
            let span = (entry.start_line, entry.end_line);
            let named = DeclarationNodes::for_span(&nodes.impls, span).and_then(|node| {
                let text = |field| node.child_by_field_name(field)?.utf8_text(source).ok();
                Some(format!("impl {} for {}", text("trait")?, text("type")?))
            });
            if let Some(name) = named {
                entry.name = name;
            }
        }
        name_trait_impls(&mut entry.children, nodes, source);
    }
}

/// Replace each function's outline signature with its full header from the
/// syntax tree, and key it by the header's tokens. A function whose node is
/// not found keeps its outline signature.
fn apply_headers(symbols: &mut [DiffSymbol], nodes: &DeclarationNodes, source: &[u8], lang: Lang) {
    for symbol in symbols {
        if symbol.identity.kind != OutlineKind::Function || symbol.signature.is_none() {
            continue;
        }
        let node = DeclarationNodes::for_span(&nodes.functions, symbol.span);
        if let Some(header) = node.and_then(|n| Header::of(n, source, lang)) {
            symbol.signature = Some(header.display);
            symbol.signature_key = header.key;
        }
    }
}

/// A declaration header: its tokens, minus comments and the punctuation a
/// formatter adds or drops without changing meaning.
struct Header {
    /// The tokens on one line, spaced where the source had a gap.
    display: String,
    /// Hash of the token texts, blind to layout.
    key: u64,
}

impl Header {
    fn of(node: tree_sitter::Node, source: &[u8], lang: Lang) -> Option<Self> {
        let mut tokens: Vec<Range<usize>> = Vec::new();
        header_tokens(node, header_end(node, lang), &mut tokens);
        #[expect(
            clippy::disallowed_methods,
            reason = "by design: a token's bytes in text that is already UTF-8, cut where tree-sitter cuts"
        )]
        let text = |r: &Range<usize>| std::str::from_utf8(&source[r.clone()]).unwrap_or("");

        // A comma before a closing bracket is a trailing comma, which
        // formatters add when they break a list over lines.
        let mut kept: Vec<Range<usize>> = Vec::with_capacity(tokens.len());
        for (i, token) in tokens.iter().enumerate() {
            let closes_next = tokens
                .get(i + 1)
                .is_some_and(|next| matches!(text(next), ")" | "]" | "}" | ">"));
            if text(token) == "," && closes_next {
                continue;
            }
            kept.push(token.clone());
        }
        if kept.is_empty() {
            return None;
        }

        let mut display = String::new();
        let mut hasher = DefaultHasher::new();
        let mut previous: Option<&Range<usize>> = None;
        for token in &kept {
            let t = text(token);
            if let Some(p) = previous {
                let gap = p.end < token.start;
                if gap && !matches!(text(p), "(" | "[") && !matches!(t, ")" | "]" | ",") {
                    display.push(' ');
                }
            }
            display.push_str(t);
            t.hash(&mut hasher);
            previous = Some(token);
        }
        Some(Self {
            display,
            key: hasher.finish(),
        })
    }
}

/// The byte ranges of the leaf tokens of `node` before `end`, without
/// comments, and without the optional `|` or `&` that may open a TypeScript
/// union or intersection type (`| string | number`).
fn header_tokens(node: tree_sitter::Node, end: tree_sitter::Point, out: &mut Vec<Range<usize>>) {
    if node.start_position() >= end || node.kind().contains("comment") {
        return;
    }
    if node.child_count() == 0 {
        if node.start_byte() < node.end_byte() && node.end_position() <= end {
            out.push(node.byte_range());
        }
        return;
    }
    let opens_type_list = matches!(node.kind(), "union_type" | "intersection_type");
    let mut cursor = node.walk();
    for (i, child) in node.children(&mut cursor).enumerate() {
        if i == 0 && opens_type_list && matches!(child.kind(), "|" | "&") {
            continue;
        }
        header_tokens(child, end, out);
    }
}

fn extract_source(lines: &[&str], start_line: u32, end_line: u32) -> String {
    let start = (start_line as usize).saturating_sub(1);
    let end = (end_line as usize).min(lines.len());
    if start >= lines.len() || start >= end {
        return String::new();
    }
    lines[start..end].join("\n")
}

fn hash_string(s: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    s.hash(&mut hasher);
    hasher.finish()
}

fn compute_structural_hash(source: &str, symbol_name: &str, lang: Lang) -> u64 {
    let Some(ts_lang) = outline_language(lang) else {
        return hash_string(source);
    };

    let Some(tree) = tilth_core::program::parser::tree(&ts_lang, source) else {
        return hash_string(source);
    };

    let name_range = find_name_range(source, symbol_name);
    let mut hasher = DefaultHasher::new();
    walk_ast_for_hash(
        tree.root_node(),
        source.as_bytes(),
        name_range.as_ref(),
        &mut hasher,
    );
    hasher.finish()
}

fn find_name_range(source: &str, name: &str) -> Option<Range<usize>> {
    // Find first occurrence of the symbol name as a whole word
    let bytes = source.as_bytes();
    let name_bytes = name.as_bytes();
    if name_bytes.is_empty() {
        return None;
    }
    let mut pos = 0;
    while pos + name_bytes.len() <= bytes.len() {
        if let Some(idx) = source[pos..].find(name) {
            let abs = pos + idx;
            let before_ok =
                abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric() && bytes[abs - 1] != b'_';
            let after = abs + name_bytes.len();
            let after_ok = after >= bytes.len()
                || !bytes[after].is_ascii_alphanumeric() && bytes[after] != b'_';
            if before_ok && after_ok {
                return Some(abs..after);
            }
            pos = abs + 1;
        } else {
            break;
        }
    }
    // Fallback: any occurrence
    source.find(name).map(|i| i..i + name.len())
}

fn walk_ast_for_hash(
    node: tree_sitter::Node,
    source_bytes: &[u8],
    name_range: Option<&Range<usize>>,
    hasher: &mut DefaultHasher,
) {
    let kind = node.kind();

    // Skip comment nodes entirely
    if kind.contains("comment") {
        return;
    }

    // Hash the node kind
    kind.hash(hasher);

    if node.child_count() == 0 {
        // Leaf node — hash text, but exclude symbol name bytes
        let start = node.start_byte();
        let end = node.end_byte();
        let text = &source_bytes[start..end];
        let trimmed = trim_ascii(text);

        if let Some(nr) = name_range {
            // If this leaf overlaps the name range, skip its text
            if start < nr.end && end > nr.start {
                // Don't hash the text — it's the symbol name
                return;
            }
        }

        trimmed.hash(hasher);
    } else {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            walk_ast_for_hash(child, source_bytes, name_range, hasher);
        }
    }
}

fn trim_ascii(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(start, |p| p + 1);
    &bytes[start..end]
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Every language: an edit inside a body is a body change, an edit to a
    /// parameter is a signature change, and re-wrapping the header changes
    /// nothing in its signature.
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "by design: a table of cases, one per language; its length is the data"
    )]
    fn body_and_signature_edits_across_languages() {
        // (lang, file, the edited symbol's name, base, body edit, signature edit)
        let cases: &[(Lang, &str, &str, &str, &str, &str)] = &[
            (
                Lang::Rust,
                "a.rs",
                "f",
                "fn f(a: i32) -> i32 {\n    a + 1\n}\n",
                "a + 2",
                "a: i64",
            ),
            (
                Lang::TypeScript,
                "a.ts",
                "f",
                "function f(a: number): number {\n  return a + 1;\n}\n",
                "a + 2",
                "a: string",
            ),
            (
                Lang::JavaScript,
                "a.js",
                "f",
                "function f(a) {\n  return a + 1;\n}\n",
                "a + 2",
                "f(a, b)",
            ),
            (
                Lang::Python,
                "a.py",
                "f",
                "def f(a: int) -> int:\n    return a + 1\n",
                "a + 2",
                "a: str",
            ),
            (
                Lang::Go,
                "a.go",
                "f",
                "package p\n\nfunc f(a int) int {\n\treturn a + 1\n}\n",
                "a + 2",
                "a int64",
            ),
            (
                Lang::Java,
                "A.java",
                "f",
                "class A {\n  int f(int a) {\n    return a + 1;\n  }\n}\n",
                "a + 2",
                "long a",
            ),
            (
                Lang::Scala,
                "a.scala",
                "f",
                "object A {\n  def f(a: Int): Int = {\n    a + 1\n  }\n}\n",
                "a + 2",
                "a: Long",
            ),
            (
                Lang::C,
                "a.c",
                "f",
                "int f(int a) {\n    return a + 1;\n}\n",
                "a + 2",
                "long a",
            ),
            (
                Lang::Cpp,
                "a.cpp",
                "f",
                "int f(int a) {\n    return a + 1;\n}\n",
                "a + 2",
                "long a",
            ),
            (
                Lang::Ruby,
                "a.rb",
                "f",
                "def f(a)\n  a + 1\nend\n",
                "a + 2",
                "f(a, b)",
            ),
            (
                Lang::Php,
                "a.php",
                "f",
                "<?php\nfunction f($a) {\n    return $a + 1;\n}\n",
                "$a + 2",
                "f($a, $b)",
            ),
            (
                Lang::CSharp,
                "A.cs",
                "F",
                "class A {\n  int F(int a) {\n    return a + 1;\n  }\n}\n",
                "a + 2",
                "long a",
            ),
            (
                Lang::Swift,
                "a.swift",
                "f",
                "func f(a: Int) -> Int {\n    return a + 1\n}\n",
                "a + 2",
                "a: Int64",
            ),
            (
                Lang::Kotlin,
                "a.kt",
                "f",
                "fun f(a: Int): Int {\n    return a + 1\n}\n",
                "a + 2",
                "a: Long",
            ),
            (
                Lang::Elixir,
                "a.ex",
                "f",
                "defmodule M do\n  def f(a) do\n    a + 1\n  end\nend\n",
                "a + 2",
                "f(a, b)",
            ),
            (
                Lang::Bash,
                "a.sh",
                "f",
                "f() {\n  echo 1\n}\n",
                "echo 2",
                "",
            ),
        ];
        let find = |changes: &[SymbolChange], name: &str| {
            changes
                .iter()
                .find(|c| c.name == name)
                .map(|c| c.change.clone())
        };
        for &(lang, file, name, base, body_edit, sig_edit) in cases {
            let first_use = |old: &str| base.find(old).expect("edit target in base");
            let body = {
                let (from, to) = match lang {
                    Lang::Bash => ("echo 1", body_edit),
                    Lang::Php => ("$a + 1", body_edit),
                    _ => ("a + 1", body_edit),
                };
                let at = first_use(from);
                format!("{}{to}{}", &base[..at], &base[at + from.len()..])
            };
            let changes = changes_for(lang, base, &body);
            assert!(
                matches!(find(&changes, name), Some(ChangeType::Edited(Edit::Body))),
                "{file}: body edit must be a body change: {changes:#?}"
            );
            if sig_edit.is_empty() {
                continue;
            }
            let from = match sig_edit {
                "f(a, b)" => "f(a)",
                "f($a, $b)" => "f($a)",
                "long a" => "int a",
                e if e.starts_with("a: ") => &base[first_use("a: ")..]
                    .split([',', ')'])
                    .next()
                    .unwrap()
                    .to_string()[..],
                e if e.starts_with("a ") => "a int",
                _ => unreachable!("{sig_edit}"),
            };
            let at = first_use(from);
            let sig = format!("{}{sig_edit}{}", &base[..at], &base[at + from.len()..]);
            let changes = changes_for(lang, base, &sig);
            assert!(
                matches!(
                    find(&changes, name),
                    Some(ChangeType::Edited(Edit::Signature))
                ),
                "{file}: signature edit must be a signature change: {changes:#?}"
            );
        }
    }

    /// The name and change of each symbol an edit of `old` into `new` changed.
    fn changed(lang: Lang, old: &str, new: &str) -> Vec<(String, ChangeType)> {
        changes_for(lang, old, new)
            .into_iter()
            .filter(|c| !matches!(c.change, ChangeType::Unchanged))
            .map(|c| (c.qualified_name(), c.change))
            .collect()
    }

    #[test]
    fn a_diff_names_the_php_constant_that_changed() {
        let old =
            "<?php\nclass Status {\n  const OPEN = 1;\n  const HELD = 2;\n  const SHUT = 3;\n}\n";
        let edited = changed(Lang::Php, old, &old.replace("HELD = 2", "HELD = 5"));
        assert!(
            matches!(
                &edited[..],
                [(class, ChangeType::Edited(Edit::Body)), (constant, ChangeType::Edited(Edit::Body))]
                    if class == "Status" && constant == "Status::HELD"
            ),
            "{edited:?}"
        );
        let removed = changed(Lang::Php, old, &old.replace("  const OPEN = 1;\n", ""));
        assert!(
            matches!(
                &removed[..],
                [(constant, ChangeType::Deleted), (class, ChangeType::Edited(Edit::Body))]
                | [(class, ChangeType::Edited(Edit::Body)), (constant, ChangeType::Deleted)]
                    if class == "Status" && constant == "Status::OPEN"
            ),
            "{removed:?}"
        );
    }

    /// Entries without a name share one identity, so they pair as overloads
    /// do: the unchanged ones by their content, wherever they moved.
    #[test]
    fn unnamed_enums_pair_by_their_content() {
        let old = "enum { a = 1 };\nenum { b = 2 };\n";
        let new = "enum { c = 3 };\nenum { a = 1 };\nenum { b = 9 };\n";
        let edited = changed(Lang::Cpp, old, new);
        assert_eq!(edited.len(), 2, "{edited:?}");
        assert!(edited.iter().all(|(name, _)| name == "unnamed enum"));
    }

    /// A header wrapped over several lines: re-wrapping it (with a trailing
    /// comma) is no signature change, and a parameter changed on its second
    /// line is one, with the whole header in BEFORE and AFTER.
    #[test]
    fn multiline_headers_compare_by_tokens() {
        let cases: &[(Lang, &str, &str, &str)] = &[
            (
                Lang::Rust,
                "fn f(a: i32, b: i32) -> i32 {\n    a + b\n}\n",
                "fn f(\n    a: i32,\n    b: i32,\n) -> i32 {\n    a + b\n}\n",
                "fn f(\n    a: i32,\n    b: i64,\n) -> i32 {\n    a + b\n}\n",
            ),
            (
                Lang::Python,
                "def f(a: int, b: int) -> int:\n    return a + b\n",
                "def f(\n    a: int,\n    b: int,\n) -> int:\n    return a + b\n",
                "def f(\n    a: int,\n    b: str,\n) -> int:\n    return a + b\n",
            ),
            (
                Lang::Go,
                "package p\n\nfunc f(a int, b int) int {\n\treturn a + b\n}\n",
                "package p\n\nfunc f(\n\ta int,\n\tb int,\n) int {\n\treturn a + b\n}\n",
                "package p\n\nfunc f(\n\ta int,\n\tb int64,\n) int {\n\treturn a + b\n}\n",
            ),
            (
                Lang::JavaScript,
                "function* f(a, b) {\n  yield a + b;\n}\n",
                "function* f(\n  a,\n  b,\n) {\n  yield a + b;\n}\n",
                "function* f(\n  a,\n  c,\n) {\n  yield a + b;\n}\n",
            ),
            (
                Lang::Java,
                "class A {\n  int f(int a, int b) {\n    return a + b;\n  }\n}\n",
                "class A {\n  int f(\n      int a,\n      int b) {\n    return a + b;\n  }\n}\n",
                "class A {\n  int f(\n      int a,\n      long b) {\n    return a + b;\n  }\n}\n",
            ),
        ];
        for &(lang, base, rewrapped, retyped) in cases {
            let changes = changes_for(lang, base, rewrapped);
            let f = changes.iter().find(|c| c.name == "f").unwrap();
            assert!(
                matches!(f.change, ChangeType::Edited(Edit::Body)),
                "{lang:?}: re-wrapping is no signature change: {f:#?}"
            );
            let changes = changes_for(lang, rewrapped, retyped);
            let f = changes.iter().find(|c| c.name == "f").unwrap();
            assert!(
                matches!(f.change, ChangeType::Edited(Edit::Signature)),
                "{lang:?}: {f:#?}"
            );
            let (old, new) = (f.old_sig.as_deref().unwrap(), f.new_sig.as_deref().unwrap());
            assert!(!old.contains('\n') && !new.contains('\n'), "{old} / {new}");
            assert_ne!(old, new);
        }
    }

    /// What only opens a body, or closes a declaration without one, is no
    /// part of a signature: a function that gains a body keeps its own.
    #[test]
    fn a_header_ends_where_the_outline_says() {
        let cases: &[(Lang, &str, &str, &str)] = &[
            (
                Lang::Scala,
                "class A {\n  def f(a: Int): Int = a\n}\n",
                "class A {\n  def f(a: Int): Int = { a }\n}\n",
                "def f(a: Int): Int",
            ),
            (
                Lang::Ruby,
                "def f(a = {}); end\n",
                "def f(a = {}); a; end\n",
                "def f(a = {})",
            ),
            (
                Lang::Java,
                "class A {\n  int f(int a);\n}\n",
                "class A {\n  int f(int a) { return a; }\n}\n",
                "int f(int a)",
            ),
        ];
        for &(lang, old, new, signature) in cases {
            let changes = changes_for(lang, old, new);
            let f = changes.iter().find(|c| c.name == "f").unwrap();
            assert!(
                matches!(f.change, ChangeType::Edited(Edit::Body)),
                "{lang:?}: {f:#?}"
            );
            for shown in [&f.old_sig, &f.new_sig] {
                assert_eq!(shown.as_deref(), Some(signature), "{lang:?}");
            }
        }
    }

    /// Two impls of one trait for one type, `From<A>` and `From<B>`, each
    /// define `from`. Named `Foo::from` both, they could not be told apart.
    #[test]
    fn trait_impls_of_one_type_keep_their_trait() {
        let base = "struct Foo;\n\nimpl From<A> for Foo {\n    fn from(_: A) -> Foo {\n        Foo\n    }\n}\n\nimpl From<B> for Foo {\n    fn from(_: B) -> Foo {\n        Foo\n    }\n}\n\nimpl Foo {\n    fn new() -> Foo {\n        Foo\n    }\n}\n";
        let edited = base.replacen(
            "        Foo\n    }\n}\n\nimpl Foo",
            "        { Foo }\n    }\n}\n\nimpl Foo",
            1,
        );
        let changes = changes_for(Lang::Rust, base, &edited);
        let named = |q: &str| {
            changes
                .iter()
                .find(|c| c.qualified_name() == q)
                .unwrap_or_else(|| panic!("no {q} in {changes:#?}"))
        };
        assert!(matches!(
            named("<Foo as From<A>>::from").change,
            ChangeType::Unchanged
        ));
        assert!(matches!(
            named("<Foo as From<B>>::from").change,
            ChangeType::Edited(Edit::Body)
        ));
        assert!(matches!(named("Foo::new").change, ChangeType::Unchanged));
        assert!(matches!(
            named("impl From<B> for Foo").change,
            ChangeType::Edited(Edit::Body)
        ));
    }

    /// A trait or a type written as a path keeps its `::` inside the
    /// qualifier: the method of `impl fmt::Display for Foo` is
    /// `<Foo as fmt::Display>::fmt`, not `fmt::Display for Foo::fmt`.
    #[test]
    fn a_path_in_an_impl_header_stays_in_its_qualifier() {
        let cases = [
            ("impl fmt::Display for Foo", "<Foo as fmt::Display>::f"),
            ("impl std::ops::Add for X", "<X as std::ops::Add>::f"),
            ("impl Display for crate::Foo", "<crate::Foo as Display>::f"),
            ("impl From<a::B> for Foo", "<Foo as From<a::B>>::f"),
            ("impl crate::Foo", "crate::Foo::f"),
        ];
        for (header, method) in cases {
            let old = format!("{header} {{\n    fn f() {{\n        1;\n    }}\n}}\n");
            let changes = changes_for(Lang::Rust, &old, &old.replace('1', "2"));
            let names: Vec<String> = changes.iter().map(SymbolChange::qualified_name).collect();
            assert!(names.iter().any(|n| n == method), "{header}: {names:?}");
        }
        let nested = "mod m {\n    impl fmt::Display for Foo {\n        fn f() {\n            1;\n        }\n    }\n}\n";
        let changes = changes_for(Lang::Rust, nested, &nested.replace('1', "2"));
        let names: Vec<String> = changes.iter().map(SymbolChange::qualified_name).collect();
        assert!(
            names.iter().any(|n| n == "m::<Foo as fmt::Display>::f"),
            "{names:?}"
        );
    }

    /// A C++ constructor's initializer list and the `end` of an empty Ruby
    /// method are not part of the signature: editing them is a body change.
    #[test]
    fn initializer_lists_and_a_closing_end_are_body() {
        let cpp = "A::A(int x) : x_(x) {\n}\n";
        let changes = changes_for(Lang::Cpp, cpp, &cpp.replace("x_(x)", "x_(x + 1)"));
        assert!(
            changes
                .iter()
                .all(|c| !matches!(c.change, ChangeType::Edited(Edit::Signature))),
            "{changes:#?}"
        );
        assert!(
            changes
                .iter()
                .any(|c| matches!(c.change, ChangeType::Edited(Edit::Body))),
            "{changes:#?}"
        );

        let ruby = "def save\nend\n";
        let changes = changes_for(Lang::Ruby, ruby, "def save\n  1\nend\n");
        let save = changes.iter().find(|c| c.name == "save").unwrap();
        assert!(
            matches!(save.change, ChangeType::Edited(Edit::Body)),
            "{save:#?}"
        );
        assert_eq!(save.new_sig.as_deref(), Some("def save"), "{save:#?}");
    }

    fn changes_for(lang: Lang, old: &str, new: &str) -> Vec<SymbolChange> {
        let symbols = |content: &str| build_diff_symbols(content, lang);
        match_symbols(&symbols(old), &symbols(new))
    }

    fn make_sym(kind: OutlineKind, name: &str, source: &str, sig: Option<&str>) -> DiffSymbol {
        let content_hash = hash_string(source);
        let structural_hash = compute_structural_hash(source, name, Lang::Rust);
        DiffSymbol {
            identity: SymbolIdentity {
                kind,
                parent_path: String::new(),
                name: name.to_string(),
            },
            binds: Vec::new(),
            span: (1, 1),
            signature: sig.map(str::to_owned),
            parent: String::new(),
            content_hash,
            structural_hash,
            signature_key: text_signature_key(sig),
            source_text: source.to_string(),
        }
    }

    // 1. identity_match_body_changed
    #[test]
    fn identity_match_body_changed() {
        let old = vec![make_sym(
            OutlineKind::Function,
            "foo",
            "fn foo() { 1 }",
            Some("fn foo()"),
        )];
        let new = vec![make_sym(
            OutlineKind::Function,
            "foo",
            "fn foo() { 2 }",
            Some("fn foo()"),
        )];
        let changes = match_symbols(&old, &new);
        assert_eq!(changes.len(), 1);
        assert!(matches!(changes[0].change, ChangeType::Edited(Edit::Body)));
        assert!(matches!(
            changes[0].match_confidence,
            MatchConfidence::Exact
        ));
    }

    // 2. identity_match_signature_changed
    #[test]
    fn identity_match_signature_changed() {
        let old = vec![make_sym(
            OutlineKind::Function,
            "foo",
            "fn foo(x: i32) { x }",
            Some("fn foo(x: i32)"),
        )];
        let new = vec![make_sym(
            OutlineKind::Function,
            "foo",
            "fn foo(x: i32, y: i32) { x + y }",
            Some("fn foo(x: i32, y: i32)"),
        )];
        let changes = match_symbols(&old, &new);
        assert_eq!(changes.len(), 1);
        assert!(matches!(
            changes[0].change,
            ChangeType::Edited(Edit::Signature)
        ));
        assert_eq!(changes[0].old_sig.as_deref(), Some("fn foo(x: i32)"));
        assert_eq!(
            changes[0].new_sig.as_deref(),
            Some("fn foo(x: i32, y: i32)")
        );
    }

    // 3. unchanged_symbol
    #[test]
    fn unchanged_symbol() {
        let src = "fn foo() { 42 }";
        let old = vec![make_sym(
            OutlineKind::Function,
            "foo",
            src,
            Some("fn foo()"),
        )];
        let new = vec![make_sym(
            OutlineKind::Function,
            "foo",
            src,
            Some("fn foo()"),
        )];
        let changes = match_symbols(&old, &new);
        assert_eq!(changes.len(), 1, "Unchanged symbols must be in the output");
        assert!(matches!(changes[0].change, ChangeType::Unchanged));
    }

    // 4. overloaded_methods
    #[test]
    fn overloaded_methods() {
        let old = vec![
            make_sym(
                OutlineKind::Function,
                "process",
                "fn process() { a }",
                Some("fn process()"),
            ),
            make_sym(
                OutlineKind::Function,
                "process",
                "fn process() { b }",
                Some("fn process()"),
            ),
        ];
        let new = vec![
            make_sym(
                OutlineKind::Function,
                "process",
                "fn process() { a_new }",
                Some("fn process()"),
            ),
            make_sym(
                OutlineKind::Function,
                "process",
                "fn process() { b_new }",
                Some("fn process()"),
            ),
        ];
        let changes = match_symbols(&old, &new);
        // Both should be matched (by position order) — both changed
        let body_changes = changes
            .iter()
            .filter(|c| matches!(c.change, ChangeType::Edited(Edit::Body)))
            .count();
        assert_eq!(body_changes, 2);
    }

    // 4b. reordered overload: the unchanged twin must match exactly, not
    // mis-pair positionally and report a spurious BodyChanged.
    #[test]
    fn overload_reorder_matches_unchanged_twin() {
        let old = vec![
            make_sym(
                OutlineKind::Function,
                "process",
                "fn process() { a }",
                Some("fn process()"),
            ),
            make_sym(
                OutlineKind::Function,
                "process",
                "fn process() { b }",
                Some("fn process()"),
            ),
        ];
        // New: order swapped; `{ b }` is unchanged, `{ a }` became `{ a_new }`.
        let new = vec![
            make_sym(
                OutlineKind::Function,
                "process",
                "fn process() { b }",
                Some("fn process()"),
            ),
            make_sym(
                OutlineKind::Function,
                "process",
                "fn process() { a_new }",
                Some("fn process()"),
            ),
        ];
        let changes = match_symbols(&old, &new);
        let unchanged = changes
            .iter()
            .filter(|c| matches!(c.change, ChangeType::Unchanged))
            .count();
        let body_changed = changes
            .iter()
            .filter(|c| matches!(c.change, ChangeType::Edited(Edit::Body)))
            .count();
        assert_eq!(
            unchanged, 1,
            "the unchanged `{{ b }}` overload must match its twin exactly"
        );
        assert_eq!(
            body_changed, 1,
            "only the `{{ a }}`→`{{ a_new }}` overload changed"
        );
    }

    // 5. rename_detection_structural_hash
    #[test]
    fn rename_detection_structural_hash() {
        let old = vec![make_sym(
            OutlineKind::Function,
            "foo",
            "fn foo(x: i32) -> i32 { x + 1 }",
            Some("fn foo(x: i32) -> i32"),
        )];
        let new = vec![make_sym(
            OutlineKind::Function,
            "bar",
            "fn bar(x: i32) -> i32 { x + 1 }",
            Some("fn bar(x: i32) -> i32"),
        )];
        let changes = match_symbols(&old, &new);
        assert_eq!(changes.len(), 1);
        assert!(
            matches!(&changes[0].change, ChangeType::Renamed { old_name, .. } if old_name == "foo")
        );
        assert!(matches!(
            changes[0].match_confidence,
            MatchConfidence::Structural
        ));
    }

    // 6. structural_hash_excludes_name
    #[test]
    fn structural_hash_excludes_name() {
        let hash_a = compute_structural_hash("fn foo(x: i32) -> i32 { x + 1 }", "foo", Lang::Rust);
        let hash_b = compute_structural_hash("fn bar(x: i32) -> i32 { x + 1 }", "bar", Lang::Rust);
        assert_eq!(hash_a, hash_b, "structural hash should exclude symbol name");
    }

    // 7. structural_hash_differs_for_bodies
    #[test]
    fn structural_hash_differs_for_bodies() {
        let hash_a = compute_structural_hash("fn foo() { 1 + 2 }", "foo", Lang::Rust);
        let hash_b = compute_structural_hash("fn foo() { 3 * 4 }", "foo", Lang::Rust);
        assert_ne!(
            hash_a, hash_b,
            "different bodies should produce different hashes"
        );
    }

    // 8. structural_hash_skips_comments
    #[test]
    fn structural_hash_skips_comments() {
        let hash_a = compute_structural_hash("fn foo() { x + 1 }", "foo", Lang::Rust);
        let hash_b = compute_structural_hash(
            "// this is a comment\nfn foo() { x + 1 }",
            "foo",
            Lang::Rust,
        );
        assert_eq!(hash_a, hash_b, "comments should not affect structural hash");
    }

    // 9. ambiguity_multiple_structural
    #[test]
    fn ambiguity_multiple_structural() {
        // Two old and two new with same structural hash
        let old = vec![
            make_sym(
                OutlineKind::Function,
                "alpha",
                "fn alpha(x: i32) -> i32 { x + 1 }",
                None,
            ),
            make_sym(
                OutlineKind::Function,
                "beta",
                "fn beta(x: i32) -> i32 { x + 1 }",
                None,
            ),
        ];
        let new = vec![
            make_sym(
                OutlineKind::Function,
                "gamma",
                "fn gamma(x: i32) -> i32 { x + 1 }",
                None,
            ),
            make_sym(
                OutlineKind::Function,
                "delta",
                "fn delta(x: i32) -> i32 { x + 1 }",
                None,
            ),
        ];
        let changes = match_symbols(&old, &new);
        let ambiguous = changes
            .iter()
            .filter(|c| matches!(c.match_confidence, MatchConfidence::Ambiguous(_)))
            .count();
        assert!(
            ambiguous >= 2,
            "multiple structural matches should produce Ambiguous entries"
        );
    }

    // 10. fuzzy_match
    #[test]
    fn fuzzy_match() {
        // >80% Jaccard similar, different names, same kind, no identity match.
        // Bodies must differ structurally (different AST) so Phase 2 doesn't catch them,
        // but share enough tokens for Jaccard ≥0.8.
        let old = vec![make_sym(
            OutlineKind::Function,
            "handle_request",
            "fn handle_request(a: i32, b: i32, c: i32) { let x = a + b + c; println!(x); x }",
            None,
        )];
        let new = vec![make_sym(
            OutlineKind::Function,
            "process_request",
            "fn process_request(a: i32, b: i32, c: i32) { let x = a + b + c; println!(x); x + 0 }",
            None,
        )];
        let changes = match_symbols(&old, &new);
        let fuzzy: Vec<_> = changes
            .iter()
            .filter(|c| matches!(c.match_confidence, MatchConfidence::Fuzzy(_)))
            .collect();
        assert_eq!(fuzzy.len(), 1);
        assert!(matches!(
            &fuzzy[0].change,
            ChangeType::Renamed { old_name, .. } if old_name == "handle_request"
        ));
    }

    // 11. below_fuzzy_threshold
    #[test]
    fn below_fuzzy_threshold() {
        let old = vec![make_sym(
            OutlineKind::Function,
            "aaa",
            "fn aaa() { completely different code here with unique tokens alpha beta gamma }",
            None,
        )];
        let new = vec![make_sym(
            OutlineKind::Function,
            "bbb",
            "fn bbb() { nothing similar at all with other words delta epsilon zeta }",
            None,
        )];
        let changes = match_symbols(&old, &new);
        let added = changes
            .iter()
            .any(|c| matches!(c.change, ChangeType::Added));
        let deleted = changes
            .iter()
            .any(|c| matches!(c.change, ChangeType::Deleted));
        assert!(added, "unmatched new should be Added");
        assert!(deleted, "unmatched old should be Deleted");
    }

    // 12. prefilter_token_ratio
    #[test]
    fn prefilter_token_ratio() {
        let old = vec![make_sym(
            OutlineKind::Function,
            "tiny",
            "fn tiny() { x }",
            None,
        )];
        let new = vec![make_sym(
            OutlineKind::Function,
            "huge",
            "fn huge() { a b c d e f g h i j k l m n o p q r s t u v w x y z aa bb cc dd ee ff gg hh ii jj kk ll mm nn oo pp qq rr ss tt uu vv ww xx }",
            None,
        )];
        let changes = match_symbols(&old, &new);
        // Should not fuzzy-match due to size ratio pre-filter
        let any_fuzzy = changes
            .iter()
            .any(|c| matches!(c.match_confidence, MatchConfidence::Fuzzy(_)));
        assert!(
            !any_fuzzy,
            "vastly different sizes should be skipped by pre-filter"
        );
    }

    // 13. added_and_deleted
    #[test]
    fn added_and_deleted() {
        let old = vec![make_sym(
            OutlineKind::Function,
            "old_fn",
            "fn old_fn() { removed }",
            None,
        )];
        let new = vec![make_sym(
            OutlineKind::Function,
            "new_fn",
            "fn new_fn() { completely brand new unique code that is nothing like the old }",
            None,
        )];
        let changes = match_symbols(&old, &new);
        assert!(
            changes
                .iter()
                .any(|c| matches!(c.change, ChangeType::Deleted) && c.name == "old_fn")
        );
        assert!(
            changes
                .iter()
                .any(|c| matches!(c.change, ChangeType::Added) && c.name == "new_fn")
        );
    }

    // 14. empty_inputs
    #[test]
    fn empty_inputs() {
        assert!(match_symbols(&[], &[]).is_empty());
        // One side empty
        let sym = vec![make_sym(OutlineKind::Function, "f", "fn f() {}", None)];
        let del = match_symbols(&sym, &[]);
        assert_eq!(del.len(), 1);
        assert!(matches!(del[0].change, ChangeType::Deleted));
        let add = match_symbols(&[], &sym);
        assert_eq!(add.len(), 1);
        assert!(matches!(add[0].change, ChangeType::Added));
    }

    // 15. impl_block_parent_path
    #[test]
    fn impl_block_parent_path() {
        let src = "impl Foo {\n    fn bar(&self) { 1 }\n}";
        let symbols = build_diff_symbols(src, Lang::Rust);
        let bar = symbols
            .iter()
            .find(|s| s.identity.name == "bar")
            .expect("should find bar method");
        assert!(
            bar.identity.parent_path.contains("impl Foo"),
            "parent_path should contain 'impl Foo', got: {}",
            bar.identity.parent_path
        );
    }

    // 16. build_diff_symbols_rust
    #[test]
    fn build_diff_symbols_rust() {
        let src = "fn hello() -> i32 { 42 }\nstruct Point { x: f64, y: f64 }";
        let symbols = build_diff_symbols(src, Lang::Rust);
        assert!(symbols.len() >= 2);
        let hello = symbols.iter().find(|s| s.identity.name == "hello");
        assert!(hello.is_some());
        let point = symbols.iter().find(|s| s.identity.name == "Point");
        assert!(point.is_some());
    }

    // 17. build_diff_symbols_impl_children
    #[test]
    fn build_diff_symbols_impl_children() {
        let src = "impl MyStruct {\n    fn method_a(&self) { }\n    fn method_b(&self) { }\n}";
        let symbols = build_diff_symbols(src, Lang::Rust);
        let methods: Vec<_> = symbols
            .iter()
            .filter(|s| s.identity.name == "method_a" || s.identity.name == "method_b")
            .collect();
        assert_eq!(methods.len(), 2);
        for m in &methods {
            assert!(
                m.identity.parent_path.contains("impl MyStruct"),
                "method {} should have parent_path containing 'impl MyStruct', got: {}",
                m.identity.name,
                m.identity.parent_path
            );
        }
    }
}

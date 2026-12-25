//! Which symbol of the old side became which of the new. The one home of
//! when two bodies are the same or alike.

use std::collections::HashMap;

use tilth_core::OutlineKind;

use super::change::{ChangeType, Edit, MatchConfidence, SymbolChange, Versions};
use super::symbols::{DiffSymbol, SymbolIdentity};

/// Pair entries within one identity bucket (same name+kind — i.e. overloads).
/// Exact content-hash twins are paired first regardless of position, so an
/// unchanged overload matches its real counterpart even after reordering or
/// insertion; the remainder pair in positional order. Old/new entries left
/// over (unequal counts) are simply absent from the result and are left to
/// the steps after.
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

/// A change, and its symbol when only one side has it: a match in another
/// file is still to be looked for.
pub(super) type Matched<'a> = (SymbolChange, Option<&'a DiffSymbol>);

/// The change to `symbol`: a matched pair, or one side alone.
fn change_of(
    symbol: Versions<&DiffSymbol>,
    change: ChangeType,
    match_confidence: MatchConfidence,
) -> Matched<'_> {
    let (named, alone) = match symbol {
        Versions::Both(_, new) => (new, None),
        Versions::Old(only) | Versions::New(only) => (only, Some(only)),
    };
    let signature = |side: Option<&DiffSymbol>| side?.signature.clone();
    let change = SymbolChange {
        name: named.identity.name.clone(),
        binds: named.binds.clone(),
        parent: named.parent.clone(),
        kind: named.identity.kind,
        change,
        match_confidence,
        spans: symbol.map(|side| side.span),
        old_sig: signature(symbol.before()),
        new_sig: signature(symbol.after()),
        lines: Vec::new(),
    };
    (change, alone)
}

/// The change to a symbol that was `old` under another name or in another
/// type.
fn renamed(old: &DiffSymbol, edit: Option<Edit>) -> ChangeType {
    ChangeType::Renamed {
        old_name: old.identity.name.clone(),
        old_parent: old.parent.clone(),
        edit,
    }
}

/// The change to each symbol of a file, unchanged ones too, in file order.
///
/// Symbols pair by their identity, then by the structure of their text, then
/// by how alike their texts are. One that nothing pairs was deleted or added.
pub(crate) fn match_symbols(old: &[DiffSymbol], new: &[DiffSymbol]) -> Vec<SymbolChange> {
    let matched = match_with_texts(old, new).into_iter();
    matched.map(|(change, _)| change).collect()
}

/// [`match_symbols`], with the symbol of each change that only one side has.
pub(super) fn match_with_texts<'a>(
    old: &'a [DiffSymbol],
    new: &'a [DiffSymbol],
) -> Vec<Matched<'a>> {
    let mut matching = Matching::new(old, new);
    matching.pair_by_identity();
    matching.pair_by_same_text();
    matching.pair_by_similar_text();
    matching.leave_the_rest_unpaired();
    matching.in_file_order()
}

/// The symbols of a file on both sides, and what became of those taken so
/// far.
struct Matching<'a> {
    old: &'a [DiffSymbol],
    new: &'a [DiffSymbol],
    /// Which of `old` and of `new` a change holds. Only [`Self::take`] sets
    /// them.
    old_taken: Vec<bool>,
    new_taken: Vec<bool>,
    changes: Vec<Matched<'a>>,
}

impl<'a> Matching<'a> {
    fn new(old: &'a [DiffSymbol], new: &'a [DiffSymbol]) -> Self {
        Self {
            old,
            new,
            old_taken: vec![false; old.len()],
            new_taken: vec![false; new.len()],
            changes: Vec::new(),
        }
    }

    /// Takes the symbol `at` its index on each side that has it, and records
    /// what became of it.
    fn take(&mut self, at: Versions<usize>, change: ChangeType, confidence: MatchConfidence) {
        let symbol = match at {
            Versions::Old(old) => Versions::Old(&self.old[old]),
            Versions::New(new) => Versions::New(&self.new[new]),
            Versions::Both(old, new) => Versions::Both(&self.old[old], &self.new[new]),
        };
        if let Some(old) = at.before() {
            self.old_taken[old] = true;
        }
        if let Some(new) = at.after() {
            self.new_taken[new] = true;
        }
        self.changes.push(change_of(symbol, change, confidence));
    }

    /// The old and the new symbols no change holds yet, by their index.
    fn left(&self) -> [Vec<Keyed<'a, usize>>; 2] {
        [(self.old, &self.old_taken), (self.new, &self.new_taken)].map(|(symbols, taken)| {
            let symbols = symbols.iter().enumerate();
            symbols.filter(|&(at, _)| !taken[at]).collect()
        })
    }

    /// Overloads share an identity. Where one side has more of them, the rest
    /// are left to the steps after.
    fn pair_by_identity(&mut self) {
        let new_by_id = index_by_identity(self.new);
        for (id, old) in index_by_identity(self.old) {
            let Some(new) = new_by_id.get(&id) else {
                continue;
            };
            for (old, new) in pair_overloads(self.old, self.new, &old, new) {
                let (before, after) = (&self.old[old], &self.new[new]);
                let change = if before.content_hash == after.content_hash {
                    ChangeType::Unchanged
                } else {
                    ChangeType::Edited(edit_between(before, after))
                };
                self.take(Versions::Both(old, new), change, MatchConfidence::Exact);
            }
        }
    }

    fn pair_by_same_text(&mut self) {
        let [old, new] = self.left();
        for (old, new) in same_text(&old, &new) {
            if let (&[old], &[new]) = (&old[..], &new[..]) {
                let change = renamed(&self.old[old], None);
                self.take(
                    Versions::Both(old, new),
                    change,
                    MatchConfidence::Structural,
                );
                continue;
            }
            for old in old {
                let at = Versions::Old(old);
                self.take(at, ChangeType::Deleted, MatchConfidence::Ambiguous);
            }
            for new in new {
                let at = Versions::New(new);
                self.take(at, ChangeType::Added, MatchConfidence::Ambiguous);
            }
        }
    }

    /// The most alike first.
    fn pair_by_similar_text(&mut self) {
        let [old, new] = self.left();
        for ((old, before), (new, after), _) in similar_text(&old, &new) {
            if self.old_taken[old] || self.new_taken[new] {
                continue;
            }
            let has_more = !is_import_or_export(after.identity.kind);
            let edit = has_more.then(|| edit_between(before, after));
            let change = renamed(before, edit);
            self.take(Versions::Both(old, new), change, MatchConfidence::Fuzzy);
        }
    }

    fn leave_the_rest_unpaired(&mut self) {
        let [old, new] = self.left();
        for (old, _) in old {
            let at = Versions::Old(old);
            self.take(at, ChangeType::Deleted, MatchConfidence::Exact);
        }
        for (new, _) in new {
            let at = Versions::New(new);
            self.take(at, ChangeType::Added, MatchConfidence::Exact);
        }
    }

    /// The steps walk hash maps, whose order changes from run to run, so the
    /// changes are sorted.
    fn in_file_order(self) -> Vec<Matched<'a>> {
        let mut changes = self.changes;
        changes.sort_by(|(a, _), (b, _)| {
            let place = |c: &SymbolChange| (c.span(), c.qualified_name(), c.spans.before());
            place(a).cmp(&place(b))
        });
        changes
    }
}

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

/// Whether a symbol of `kind` is called by its own text and declares nothing.
pub(super) fn is_import_or_export(kind: OutlineKind) -> bool {
    matches!(kind, OutlineKind::Import | OutlineKind::Export)
}

/// What changed between two texts that differ.
pub(super) fn edit_between(old: &DiffSymbol, new: &DiffSymbol) -> Edit {
    if old.signature_key == new.signature_key {
        Edit::Body
    } else {
        Edit::Signature
    }
}

fn index_by_identity(symbols: &[DiffSymbol]) -> HashMap<SymbolIdentity, Vec<usize>> {
    let mut map: HashMap<SymbolIdentity, Vec<usize>> = HashMap::new();
    for (i, sym) in symbols.iter().enumerate() {
        map.entry(sym.identity.clone()).or_default().push(i);
    }
    map
}

#[cfg(test)]
pub(super) mod tests {
    use tilth_core::Lang;

    use super::*;
    use crate::diff::symbols::build_diff_symbols;
    use crate::diff::symbols::tests::make_sym;
    use crate::diff::tests::{diff_at, last_commit, repo_with_two_runs_changed};

    /// The name and change of each symbol an edit of `old` into `new` changed.
    fn changed(lang: Lang, old: &str, new: &str) -> Vec<(String, ChangeType)> {
        changes_for(lang, old, new)
            .into_iter()
            .filter(SymbolChange::is_changed)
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

    pub(in crate::diff) fn changes_for(lang: Lang, old: &str, new: &str) -> Vec<SymbolChange> {
        let symbols = |content: &str| build_diff_symbols(content, lang);
        match_symbols(&symbols(old), &symbols(new))
    }

    #[test]
    fn another_keyword_keeps_a_symbol_the_one_it_was() {
        for (lang, old, new) in [
            (Lang::JavaScript, "const total = 1;\n", "let total = 1;\n"),
            (
                Lang::Rust,
                "const LIMIT: u8 = 1;\n",
                "static LIMIT: u8 = 1;\n",
            ),
            (
                Lang::C,
                "struct word { int a; };\n",
                "union word { int a; };\n",
            ),
            (Lang::Swift, "class Till {}\n", "actor Till {}\n"),
            (
                Lang::Php,
                "<?php\ninterface Till {}\n",
                "<?php\ntrait Till {}\n",
            ),
        ] {
            let changes = changes_for(lang, old, new);
            assert_eq!(changes.len(), 1, "{lang:?}: {changes:#?}");
            assert!(matches!(changes[0].spans, Versions::Both(..)), "{lang:?}");
        }
    }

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

    // Reordered overload: the unchanged twin must match exactly, not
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
            .filter(|c| matches!(c.match_confidence, MatchConfidence::Ambiguous))
            .count();
        assert!(
            ambiguous >= 2,
            "multiple structural matches should produce Ambiguous entries"
        );
    }

    #[test]
    fn fuzzy_match() {
        // Different names, so not one identity, and different trees, so not
        // the same text; but alike enough to be `SIMILAR`.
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
            .filter(|c| matches!(c.match_confidence, MatchConfidence::Fuzzy))
            .collect();
        assert_eq!(fuzzy.len(), 1);
        assert!(matches!(
            &fuzzy[0].change,
            ChangeType::Renamed { old_name, .. } if old_name == "handle_request"
        ));
    }

    /// A method whose type was renamed says so, and what of it was edited.
    #[test]
    fn a_method_whose_type_was_renamed_says_what_was_edited() {
        let old = "impl A {\n    pub fn total(first: i32, second: i32) -> i32 {\n        \
                   let sum = first + second;\n        sum\n    }\n}\n";
        let renamed = old.replace("impl A", "impl B");
        for (edit, edited) in [
            (
                Edit::Signature,
                renamed.replace("second: i32", "second: u8"),
            ),
            (
                Edit::Body,
                renamed.replace("        sum\n", "        sum + 1\n"),
            ),
        ] {
            let changes = changes_for(Lang::Rust, old, &edited);
            let total = changes.iter().find(|c| c.name == "total").unwrap();
            assert!(
                matches!(
                    &total.change,
                    ChangeType::Renamed { old_parent, edit: Some(what), .. }
                        if old_parent == "A" && *what == edit
                ),
                "{total:#?}"
            );
        }
    }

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
            .any(|c| matches!(c.match_confidence, MatchConfidence::Fuzzy));
        assert!(
            !any_fuzzy,
            "vastly different sizes should be skipped by pre-filter"
        );
    }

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

    #[test]
    fn diff_lists_symbols_in_file_order() {
        let dir = repo_with_two_runs_changed();
        let out = diff_at(dir.path(), last_commit(), None).unwrap();
        let names: Vec<&str> = out
            .lines()
            .filter(|l| l.starts_with("  ["))
            .filter_map(|l| l.split_whitespace().nth(1))
            .collect();
        assert_eq!(names, ["A", "A::run", "B", "B::run"], "{out}");
        let detail = diff_at(dir.path(), last_commit(), Some("src/service.ts")).unwrap();
        for _ in 0..5 {
            assert_eq!(
                diff_at(dir.path(), last_commit(), Some("src/service.ts")).unwrap(),
                detail
            );
        }
    }
}

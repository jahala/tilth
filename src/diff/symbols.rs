//! The symbols of one side of a file: each with its name, its whole
//! declaration header and the hashes that say when two are the same.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;

use tilth_core::program::lang::outline_language;
use tilth_core::program::outline::{Declared, walk_top_level};
use tilth_core::program::parser;
use tilth_core::{Lang, LineRange, OutlineEntry, OutlineKind};

use tree_sitter::{Node, Point};

use super::change::qualified;

#[derive(Debug, Clone)]
pub(crate) struct DiffSymbol {
    pub identity: SymbolIdentity,
    /// As [`OutlineEntry::binds`].
    pub binds: Vec<String>,
    pub span: LineRange,
    pub signature: Option<String>,
    /// The enclosing types and modules as shown, such as
    /// `<Foo as fmt::Display>`. Empty at top level.
    pub parent: String,
    pub content_hash: u64,
    pub structural_hash: u64,
    /// Hash of the declaration header's tokens but for its name, so a header
    /// that is only reformatted or renamed keeps its key.
    pub signature_key: u64,
    pub source_text: String,
}

#[derive(Debug, Clone, Hash, Eq, PartialEq)]
pub(crate) struct SymbolIdentity {
    pub kind: OutlineKind,
    pub parent_path: String,
    pub name: String,
}

/// Build the `DiffSymbol` entries of one side of a diff from its content,
/// parsed once: the outline, the hashes and the declaration headers come from
/// the same tree.
///
/// A signature is read from the syntax tree: the whole header before the body,
/// however many lines it spans, keyed by its tokens. The outline's signature
/// is display text, so keying on it would flag a header that was only
/// re-wrapped or had a comment added, and miss a change in the middle of a
/// long one.
pub(crate) fn build_diff_symbols(content: &str, lang: Lang) -> Vec<DiffSymbol> {
    let tree = outline_language(lang).and_then(|language| parser::tree(&language, content));
    let Some(tree) = tree else {
        return Vec::new();
    };
    let lines: Vec<&str> = content.lines().collect();
    let declared = walk_top_level(tree.root_node(), &lines, lang);
    let mut out = Vec::new();
    push_symbols(declared, &lines, content, &Parent::default(), &mut out);
    out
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
    /// The parent of the children of `entry`, called `name`, inside this one.
    /// Each name is joined as it is, never split again, since a name such
    /// as `impl fmt::Display for Foo` holds a `::` of its own.
    fn child(&self, entry: &OutlineEntry, name: &str) -> Self {
        Self {
            path: qualified(&self.path, name),
            display: qualified(&self.display, &display_segment(entry)),
        }
    }
}

/// What a change to `entry` is called: its name, and an `impl` by its header,
/// `impl From<A> for Foo`.
fn symbol_name(entry: &OutlineEntry) -> String {
    let name = &entry.name;
    match (entry.kind, &entry.implements) {
        (OutlineKind::Impl, Some(implemented)) => format!("impl {implemented} for {name}"),
        (OutlineKind::Impl, None) => format!("impl {name}"),
        _ => name.clone(),
    }
}

/// The kind a symbol keeps when an edit changes only its keyword, a `const` to
/// a `let` or a `class` to an `actor`: such a symbol changed, and is no new one.
fn kept_kind(kind: OutlineKind) -> OutlineKind {
    match kind {
        OutlineKind::Constant | OutlineKind::Static => OutlineKind::Variable,
        OutlineKind::Union => OutlineKind::Struct,
        OutlineKind::Actor => OutlineKind::Class,
        OutlineKind::Trait | OutlineKind::Protocol => OutlineKind::Interface,
        kind => kind,
    }
}

/// How an enclosing entry reads in a qualified name: an `impl Foo` by its
/// type, so a method reads `Foo::method`, and one of a trait in Rust's
/// qualified form, `<Foo as From<A>>::from`.
fn display_segment(entry: &OutlineEntry) -> String {
    let name = &entry.name;
    entry.implements.as_ref().map_or_else(
        || name.clone(),
        |implemented| format!("<{name} as {implemented}>"),
    )
}

fn push_symbols(
    declared: Vec<Declared>,
    lines: &[&str],
    content: &str,
    parent: &Parent,
    out: &mut Vec<DiffSymbol>,
) {
    for symbol in declared {
        let (entry, names) = (symbol.entry, symbol.names);
        let name = symbol_name(&entry);
        let inside = parent.child(&entry, &name);
        let span = entry.lines();
        let source = span.of(lines).join("\n");
        let header = symbol
            .header_end
            .and_then(|end| Header::of(symbol.node, end, content, &names));
        let (signature, signature_key) = if let Some(header) = header {
            (Some(header.display), header.key)
        } else {
            let key = text_signature_key(entry.signature.as_deref());
            (entry.signature, key)
        };
        out.push(DiffSymbol {
            identity: SymbolIdentity {
                kind: kept_kind(entry.kind),
                parent_path: parent.path.clone(),
                name,
            },
            binds: entry.binds,
            span,
            signature,
            parent: parent.display.clone(),
            content_hash: hash_string(&source),
            structural_hash: structural_hash(symbol.statement, content, &names),
            signature_key,
            source_text: source,
        });
        push_symbols(symbol.members, lines, content, &inside, out);
    }
}

/// The key of a signature known only as outline text, with runs of
/// whitespace counted as one space.
fn text_signature_key(signature: Option<&str>) -> u64 {
    let text = signature.unwrap_or("");
    hash_string(&text.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// A declaration header: its tokens, minus comments and the punctuation a
/// formatter adds or drops without changing meaning.
struct Header {
    /// The tokens on one line, spaced where the source had a gap.
    display: String,
    /// Hash of the token texts, blind to layout and to the name.
    key: u64,
}

impl Header {
    /// The header of `node` up to `end`, whose name stands at `names`.
    fn of(node: Node, end: Point, content: &str, names: &[Range<usize>]) -> Option<Self> {
        let mut tokens: Vec<Range<usize>> = Vec::new();
        header_tokens(node, end, &mut tokens);
        let text = |r: &Range<usize>| content.get(r.clone()).unwrap_or("");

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
            if !overlaps(names, token) {
                t.hash(&mut hasher);
            }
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
fn header_tokens(node: Node, end: Point, out: &mut Vec<Range<usize>>) {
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

fn hash_string(s: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    s.hash(&mut hasher);
    hasher.finish()
}

/// Whether `token` lies in one of `names`.
fn overlaps(names: &[Range<usize>], token: &Range<usize>) -> bool {
    let mut names = names.iter();
    names.any(|name| token.start < name.end && token.end > name.start)
}

/// Hash of the kinds and texts of the nodes in `node`, without comments,
/// layout and the text of the `names` it defines: two definitions with one
/// hash are the same but for their name.
fn structural_hash(node: Node, content: &str, names: &[Range<usize>]) -> u64 {
    let mut hasher = DefaultHasher::new();
    hash_structure(node, content, names, &mut hasher);
    hasher.finish()
}

fn hash_structure(node: Node, content: &str, names: &[Range<usize>], hasher: &mut DefaultHasher) {
    let kind = node.kind();
    if kind.contains("comment") {
        return;
    }
    kind.hash(hasher);
    if node.child_count() == 0 {
        let token = node.byte_range();
        if !overlaps(names, &token) {
            content.get(token).map(str::trim).hash(hasher);
        }
        return;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        hash_structure(child, content, names, hasher);
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::diff::change::{ChangeType, Edit, MatchConfidence, SymbolChange};
    use crate::diff::matching::tests::changes_for;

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

    /// However a grammar declares a function or a property, its whole header
    /// is compared: a type changed in the middle of a long one, which an
    /// outline shortens there, is a signature change.
    #[test]
    fn a_change_in_the_middle_of_a_long_header_is_a_signature_change() {
        let long = |word: &str| format!("{word}{}", "x".repeat(120));
        let (first, last) = (long("first"), long("last"));
        for (lang, name, source) in [
            (
                Lang::Rust,
                "f",
                format!("trait T {{\n    fn f({first}: A, b: OLD, {last}: C);\n}}\n"),
            ),
            (
                Lang::Elixir,
                "f",
                format!("defmodule M do\n  def f({first}, OLD, {last}) do\n    1\n  end\nend\n"),
            ),
            (
                Lang::Elixir,
                "f",
                format!("defmodule M do\n  @callback f({first}, OLD, {last}) :: a\nend\n"),
            ),
            (
                Lang::TypeScript,
                "f",
                format!("interface I {{\n  f({first}: A, b: OLD, {last}: C): void;\n}}\n"),
            ),
            (
                Lang::JavaScript,
                "f",
                format!("res.f = function ({first}, OLD, {last}) {{\n  go();\n}};\n"),
            ),
            (
                Lang::Cpp,
                "f",
                format!("class A {{\n  int f(A {first}, OLD b, C {last});\n}};\n"),
            ),
            (Lang::C, "F", format!("#define F({first}, OLD, {last}) 1\n")),
            (
                Lang::Kotlin,
                "p",
                format!("class A {{\n  val p: Map<{first}, OLD, {last}> = a()\n}}\n"),
            ),
        ] {
            let changes = changes_for(lang, &source, &source.replace("OLD", "NEW"));
            let changed = changes.iter().find(|c| c.name == name).unwrap();
            assert!(
                matches!(changed.change, ChangeType::Edited(Edit::Signature)),
                "{source}{changed:#?}"
            );
            for (side, word) in [(&changed.old_sig, "OLD"), (&changed.new_sig, "NEW")] {
                assert!(side.as_deref().unwrap().contains(word), "{changed:#?}");
            }
        }
    }

    /// The name left out of a definition's structure is its own, not the same
    /// word before it.
    #[test]
    fn a_renamed_function_keeps_its_structure_where_its_name_stands_before_it() {
        for (lang, source, renamed) in [
            (
                Lang::Go,
                "package p\n\nfunc (run *T) run(a int) int {\n\treturn a\n}\n",
                "package p\n\nfunc (run *T) stop(a int) int {\n\treturn a\n}\n",
            ),
            (
                Lang::C,
                "struct point point(int a) {\n    return a;\n}\n",
                "struct point corner(int a) {\n    return a;\n}\n",
            ),
        ] {
            let changes = changes_for(lang, source, renamed);
            assert_eq!(changes.len(), 1, "{changes:#?}");
            assert_eq!(changes[0].match_confidence, MatchConfidence::Structural);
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

    /// The structural hash of a Rust definition called `name`.
    fn hash_of(source: &str, name: &str) -> u64 {
        let language = outline_language(Lang::Rust).unwrap();
        let tree = parser::tree(&language, source).unwrap();
        let named = source.find(name).map(|at| at..at + name.len());
        structural_hash(tree.root_node(), source, named.as_slice())
    }

    pub(in crate::diff) fn make_sym(
        kind: OutlineKind,
        name: &str,
        source: &str,
        sig: Option<&str>,
    ) -> DiffSymbol {
        let content_hash = hash_string(source);
        let structural_hash = hash_of(source, name);
        DiffSymbol {
            identity: SymbolIdentity {
                kind,
                parent_path: String::new(),
                name: name.to_string(),
            },
            binds: Vec::new(),
            span: LineRange::one(1),
            signature: sig.map(str::to_owned),
            parent: String::new(),
            content_hash,
            structural_hash,
            signature_key: text_signature_key(sig),
            source_text: source.to_string(),
        }
    }

    #[test]
    fn structural_hash_excludes_name() {
        let hash_a = hash_of("fn foo(x: i32) -> i32 { x + 1 }", "foo");
        let hash_b = hash_of("fn bar(x: i32) -> i32 { x + 1 }", "bar");
        assert_eq!(hash_a, hash_b, "structural hash should exclude symbol name");
    }

    #[test]
    fn structural_hash_differs_for_bodies() {
        let hash_a = hash_of("fn foo() { 1 + 2 }", "foo");
        let hash_b = hash_of("fn foo() { 3 * 4 }", "foo");
        assert_ne!(
            hash_a, hash_b,
            "different bodies should produce different hashes"
        );
    }

    #[test]
    fn structural_hash_skips_comments() {
        let hash_a = hash_of("fn foo() { x + 1 }", "foo");
        let hash_b = hash_of("// this is a comment\nfn foo() { x + 1 }", "foo");
        assert_eq!(hash_a, hash_b, "comments should not affect structural hash");
    }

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

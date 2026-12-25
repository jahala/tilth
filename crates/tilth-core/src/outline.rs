use std::collections::HashSet;
use std::ops::Range;
use std::path::Path;

use crate::imports::extract_imports;
use crate::lang::definitions::{Definition, Reader};
use crate::lang::entries::doc_comment;
use crate::lang::import_rules::Import;
use crate::lang::is_test_file;
use crate::lang::table::spec;
use crate::lang::treesitter::{
    NodeTextMode, PASS_THROUGH_KINDS, elide_middle, first_line, is_or_body_of, is_type_reference,
    node_text_simple, rows,
};
use crate::lines::{LineRange, line_of, lines_of};
use crate::parsed::Parsed;
use crate::test_structure::test_entries;
use crate::types::{Lang, OutlineEntry, OutlineKind, TestEntry};

/// Parse markdown content into a tree-sitter block tree.
///
/// Merge conflict markers are left out: `=======` would make a heading of
/// the line above it.
///
/// `None` as for [`crate::parser::tree`]. The block grammar is what tilth's outline / definition
/// scanners need: it emits `atx_heading`, `setext_heading`, `section`, and
/// `fenced_code_block` nodes. Inline structure (emphasis, links inside the
/// heading text) is parsed by a separate inline grammar tilth doesn't use —
/// heading text is read as the raw inline node's text.
///
/// Centralised so both `read::outline::markdown` and
/// `search::symbol::find_defs_markdown_buf` configure the parser the same
/// way.
#[must_use]
pub fn parse_markdown(content: &str) -> Option<tree_sitter::Tree> {
    crate::parser::tree_without_markers(&tree_sitter_md::LANGUAGE.into(), content)
}

/// Map an `atx_heading` or `setext_heading` node to its 1-6 level by
/// inspecting the marker child. Returns `None` for malformed nodes.
#[must_use]
pub fn heading_level(node: tree_sitter::Node) -> Option<u8> {
    let kind = node.kind();
    if kind == "atx_heading" {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            match child.kind() {
                "atx_h1_marker" => return Some(1),
                "atx_h2_marker" => return Some(2),
                "atx_h3_marker" => return Some(3),
                "atx_h4_marker" => return Some(4),
                "atx_h5_marker" => return Some(5),
                "atx_h6_marker" => return Some(6),
                _ => {}
            }
        }
        None
    } else if kind == "setext_heading" {
        // setext H1: `=====`; H2: `-----`. Marker is a child node.
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            match child.kind() {
                "setext_h1_underline" => return Some(1),
                "setext_h2_underline" => return Some(2),
                _ => {}
            }
        }
        None
    } else {
        None
    }
}

/// Read the heading text of an `atx_heading` / `setext_heading` node from
/// pre-split source lines. Returns the inline content with surrounding
/// whitespace + trailing `#`s (for ATX-closed headings like `## Foo ##`)
/// trimmed, matching the previous hand-rolled scanner's output.
#[must_use]
pub fn heading_text(node: tree_sitter::Node, lines: &[&str]) -> String {
    // Both heading kinds expose their inline content as an `inline` child.
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "inline" {
            let text = node_text_simple(child, lines, NodeTextMode::Full);
            return text.trim().trim_end_matches('#').trim().to_string();
        }
    }
    String::new()
}

/// An entry and where in the tree it was read, for a reader that asks the
/// source what the entry does not say.
pub struct Declared<'t> {
    /// The entry, without its members.
    pub entry: OutlineEntry,
    /// The definition, the import or the `export` that the entry is.
    pub node: tree_sitter::Node<'t>,
    /// The `export` around `node`, or `node` itself.
    pub statement: tree_sitter::Node<'t>,
    /// The bytes that spell its names, and for an `impl` the trait it
    /// implements. An import goes by its first line.
    pub names: Vec<Range<usize>>,
    /// Where the header that its signature shows ends. `None` for an entry
    /// whose signature is no header, or that has none.
    pub header_end: Option<tree_sitter::Point>,
    /// The entries of what it holds.
    pub members: Vec<Self>,
}

impl Declared<'_> {
    fn into_entry(self) -> OutlineEntry {
        let members = self.members.into_iter();
        OutlineEntry {
            children: members.map(Self::into_entry).collect(),
            ..self.entry
        }
    }
}

/// Walk top-level children of the root node, extracting outline entries.
#[must_use]
pub fn walk_top_level<'t>(
    root: tree_sitter::Node<'t>,
    lines: &[&str],
    lang: Lang,
) -> Vec<Declared<'t>> {
    let mut entries = Entries::default();
    let mut cursor = root.walk();

    for child in root.children(&mut cursor) {
        if let Some(specifiers) = export_clause_entries(child, lines) {
            entries.listed.extend(specifiers);
        } else {
            push_entries(child, root, lines, lang, 0, &mut entries);
        }
    }

    entries.listed
}

/// The entries of a file or a type, and the names they define.
#[derive(Default)]
struct Entries<'t> {
    listed: Vec<Declared<'t>>,
    names: HashSet<String>,
}

impl<'t> Entries<'t> {
    /// Lists `declared`. Python and Ruby define a name by its first
    /// assignment: a later one sets it anew and is not listed.
    fn push(&mut self, declared: Declared<'t>) {
        let known = self.names.len();
        self.names.extend(declared.entry.names().map(str::to_owned));
        let is_first = self.names.len() > known;
        if is_first || declared.statement.kind() != "assignment" {
            self.listed.push(declared);
        }
    }
}

/// Push the outline entry for `node`, a child of `parent`, if it has one. The
/// entries of what a pass-through wrapper (`#ifdef`, `extern "C" { ... }`,
/// `template <...>`) or a group of the language (Go's `const ( ... )`) holds
/// follow, beside it.
fn push_entries<'t>(
    node: tree_sitter::Node<'t>,
    parent: tree_sitter::Node<'t>,
    lines: &[&str],
    lang: Lang,
    depth: usize,
    out: &mut Entries<'t>,
) {
    if let Some(declared) = node_to_entry(node, lines, lang, depth) {
        out.push(declared);
    }
    if spec(lang).entries.groups.contains(&node.kind())
        || is_or_body_of(node, Some(parent), PASS_THROUGH_KINDS)
    {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            push_entries(child, node, lines, lang, depth, out);
        }
    }
}

/// The entry of `node`: a definition, an import or an `export`.
fn node_to_entry<'t>(
    node: tree_sitter::Node<'t>,
    lines: &[&str],
    lang: Lang,
    depth: usize,
) -> Option<Declared<'t>> {
    // A keyword token is never an entry: Ruby's `class` keyword has the kind
    // of the class it opens. Nor is a bare `struct point` or `class Forward;`,
    // which names a type defined elsewhere.
    if !node.is_named() || is_type_reference(node) {
        return None;
    }
    if matches!(node.kind(), "export_statement" | "decorated_definition") {
        return wrapper_entry(node, lines, lang, depth);
    }

    let spec = spec(lang);
    let unnamed = || Some(unnamed(node, lines));
    let defines = &spec.defines;
    let Some(definition) = defines.read_or(node, lines, Reader::Outline, unnamed) else {
        let imports = spec.imports.statements.outlined();
        return imports.contains(&defines.key_of(node, lines)).then(|| {
            entry_of(
                node,
                OutlineKind::Import,
                node_text(node, lines),
                lines,
                lang,
            )
        });
    };
    let kind = definition
        .outlined()
        .filter(|_| (spec.entries.is_entry)(node))?;
    let members = if definition.thing().holds_members() && depth < 1 {
        // The types in a module list their members, those in a type do not.
        let is_module = definition.lists_as_module();
        collect_children(node, lines, lang, if is_module { depth } else { depth + 1 })
    } else {
        Vec::new()
    };
    let bodiless = definition.is_bodiless();
    let implemented = node
        .child_by_field_name("trait")
        .filter(|_| kind == OutlineKind::Impl);
    let name = bound(&definition, lines);
    let name = name.unwrap_or_else(|| definition.name().to_owned());
    let mut binds: Vec<String> = definition.names().map(|name| name.text.clone()).collect();
    if binds == [name.as_str()] {
        binds.clear();
    }
    let names = definition.name_nodes(lines).into_iter().chain(implemented);
    let names = names.map(|name| name.byte_range()).collect();
    let declared = entry_of(node, kind, name, lines, lang);
    Some(Declared {
        entry: OutlineEntry {
            binds,
            bodiless,
            implements: implemented.map(|name| statement_on_one_line(name, lines)),
            ..declared.entry
        },
        names,
        members,
        ..declared
    })
}

/// The entry of an `export` or a decorated definition: the declaration it
/// wraps. An `export` shares the declaration's line, so the entry's range
/// covers it. A decorated entry keeps the `def`/`class` line as its first
/// line, the line every view prints for it. An `export` of no declaration
/// (`export * from …`, `export default <expr>`) is an entry of its own.
fn wrapper_entry<'t>(
    node: tree_sitter::Node<'t>,
    lines: &[&str],
    lang: Lang,
    depth: usize,
) -> Option<Declared<'t>> {
    let mut cursor = node.walk();
    let inner = node
        .children(&mut cursor)
        .find_map(|child| node_to_entry(child, lines, lang, depth));
    if node.kind() != "export_statement" {
        return inner;
    }
    let covering = inner.map(|inner| Declared {
        entry: OutlineEntry {
            start_line: line_of(node),
            ..inner.entry
        },
        statement: node,
        ..inner
    });
    covering.or_else(|| {
        // The outline prints `export` before the name.
        let text = node_text(node, lines);
        let name = text.strip_prefix("export ").unwrap_or(&text).to_owned();
        Some(entry_of(node, OutlineKind::Export, name, lines, lang))
    })
}

/// The entry of `kind` called `name` that `node` is, without members. It goes
/// by its first line.
fn entry_of<'t>(
    node: tree_sitter::Node<'t>,
    kind: OutlineKind,
    name: String,
    lines: &[&str],
    lang: Lang,
) -> Declared<'t> {
    let rules = &spec(lang).entries;
    let covered = lines_of(node);
    let header_end = (rules.header_end)(node, kind, rules.bodies, lines);
    let entry = OutlineEntry {
        kind,
        name,
        binds: Vec::new(),
        start_line: covered.first(),
        end_line: covered.last(),
        signature: header_end.map(|end| (rules.signature)(node, end, lines)),
        children: Vec::new(),
        doc: (rules.doc)(node, lines),
        bodiless: false,
        local_name: None,
        implements: None,
    };
    let start = node.start_byte();
    let its_first_line = start..start + first_line(node, lines).len();
    Declared {
        entry,
        node,
        statement: node,
        names: vec![its_first_line],
        header_end,
        members: Vec::new(),
    }
}

/// What the entry of `node`, a definition the source gives no name, is called:
/// `unnamed enum`.
fn unnamed(node: tree_sitter::Node, lines: &[&str]) -> String {
    // A syntax error after Kotlin's `val x` leaves `x` alone in its
    // declaration.
    if let Some(only) = node.named_child(0).filter(|n| n.kind() == "identifier") {
        return node_text(only, lines);
    }
    // A definition's kind starts with its keyword: `enum_specifier`.
    let kind = node.kind();
    let keyword = kind.split_once('_').map_or(kind, |(keyword, _)| keyword);
    format!("unnamed {keyword}")
}

/// What a declaration that can bind several names binds, on one line: `a, b`,
/// or a pattern as written, `{ a, b }`. `None` for any other definition.
fn bound(definition: &Definition, lines: &[&str]) -> Option<String> {
    let targets = definition.targets(lines);
    let texts = targets
        .iter()
        // A formatter ends a wrapped pattern's last line with a comma.
        .map(|target| statement_on_one_line(*target, lines).replace(", }", " }"));
    let texts: Vec<String> = texts.collect();
    (!texts.is_empty()).then(|| elide_middle(texts.join(", ")))
}

/// Collect child entries from a class/struct/impl body.
fn collect_children<'t>(
    node: tree_sitter::Node<'t>,
    lines: &[&str],
    lang: Lang,
    depth: usize,
) -> Vec<Declared<'t>> {
    let mut children = Entries::default();
    let mut cursor = node.walk();

    // Look for a body node first (C# uses `declaration_list` instead of
    // `*_body`/`*_block`, C/C++ classes and structs a `field_declaration_list`,
    // a PHP namespace a `compound_statement` and an enum an
    // `enum_declaration_list`, and a Go interface keeps its methods in an
    // `interface_type`)
    let body = node.children(&mut cursor).find(|c| {
        let k = c.kind();
        k.contains("body")
            || k.contains("block")
            || k == "declaration_list"
            || k == "field_declaration_list"
            || k == "compound_statement"
            || k == "enum_declaration_list"
            || k == "interface_type"
    });

    let parent = body.unwrap_or(node);
    let mut cursor2 = parent.walk();

    for child in parent.children(&mut cursor2) {
        push_entries(child, parent, lines, lang, depth, &mut children);
    }

    children.listed
}

/// Get the text of a node, truncated to the first line.
fn node_text(node: tree_sitter::Node, lines: &[&str]) -> String {
    node_text_simple(node, lines, NodeTextMode::Truncated)
}

/// One `Export` entry per specifier of an export clause:
/// `export { readPlan as parsePlan, readNode }` and the re-export
/// `export { x } from "./y"`. Each is named as it is exported, carries the
/// name it refers to in `local_name` where the two differ, and spans the
/// clause's own lines. Its `signature` is the clause as written, on one
/// line, which is how the outline renders the clause. `None` for any other
/// node, including `export * from`, exports of a declaration and `export {}`.
fn export_clause_entries<'t>(
    node: tree_sitter::Node<'t>,
    lines: &[&str],
) -> Option<Vec<Declared<'t>>> {
    if node.kind() != "export_statement" || node.child_by_field_name("declaration").is_some() {
        return None;
    }
    let mut cursor = node.walk();
    let clause = node
        .named_children(&mut cursor)
        .find(|c| c.kind() == "export_clause")?;

    let covered = lines_of(node);
    let signature = statement_on_one_line(node, lines);
    let doc = doc_comment(node, lines);

    let mut entries = Vec::new();
    let mut cursor = clause.walk();
    for specifier in clause.named_children(&mut cursor) {
        if specifier.kind() != "export_specifier" {
            continue;
        }
        let Some(local) = specifier.child_by_field_name("name") else {
            continue;
        };
        let alias = specifier.child_by_field_name("alias");
        let names = vec![alias.unwrap_or(local).byte_range()];
        let local = node_text(local, lines);
        let exported = alias.map(|alias| node_text(alias, lines));
        let (name, local_name) = match exported {
            Some(exported) if exported != local => (exported, Some(local)),
            _ => (local, None),
        };
        let entry = OutlineEntry {
            kind: OutlineKind::Export,
            name,
            binds: Vec::new(),
            start_line: covered.first(),
            end_line: covered.last(),
            signature: Some(signature.clone()),
            children: Vec::new(),
            doc: doc.clone(),
            bodiless: false,
            local_name,
            implements: None,
        };
        entries.push(Declared {
            entry,
            node,
            statement: node,
            names,
            header_end: None,
            members: Vec::new(),
        });
    }
    // `export {}` names nothing; it stays one entry, as written.
    (!entries.is_empty()).then_some(entries)
}

/// A node's full text with each line trimmed and the lines joined by one
/// space, so a statement written across lines reads as one.
fn statement_on_one_line(node: tree_sitter::Node, lines: &[&str]) -> String {
    let trimmed = rows(node.start_position(), node.end_position(), lines).map(str::trim);
    let parts: Vec<&str> = trimmed.filter(|part| !part.is_empty()).collect();
    parts.join(" ")
}

/// The definitions `parsed` declares at its top level, each with its members.
#[must_use]
pub fn outline_entries(parsed: &Parsed) -> Vec<OutlineEntry> {
    let lines = parsed.lines();
    let declared = walk_top_level(parsed.root(), &lines, parsed.lang());
    declared.into_iter().map(Declared::into_entry).collect()
}

/// What a code file declares, uncapped: every view of its outline prints
/// from this, applying its own cap and detail. Only [`Outline::of`] makes
/// one, so a field may be added.
#[derive(Debug)]
#[non_exhaustive]
pub struct Outline {
    /// The language whose grammar parsed the file.
    pub lang: Lang,
    /// Its top-level definitions, each with its members: [`outline_entries`].
    pub entries: Vec<OutlineEntry>,
    /// The modules it imports: [`extract_imports`].
    pub imports: Vec<Import>,
    /// Its suites and cases ([`test_entries`]) when [`is_test_file`] says it
    /// is a test file; empty otherwise.
    pub tests: Vec<TestEntry>,
    /// The lines of each side of a merge conflict that the parse left out and
    /// that holds more definitions, suites or cases.
    pub unread_sides: Vec<LineRange>,
}

impl Outline {
    /// The outline of `parsed`, the text of the file at `path`.
    #[must_use]
    pub fn of(parsed: &Parsed, path: &Path) -> Self {
        // A file names no scope: a test directory counts inside the file's
        // package, and outside one only its name.
        let package = crate::lang::package_root(path).unwrap_or(path);
        let is_test_file = is_test_file(path, package);
        let tests = |parsed: &Parsed| {
            if is_test_file {
                test_entries(parsed)
            } else {
                Vec::new()
            }
        };
        let unread_sides = parsed
            .unread_sides()
            .map_or_else(Vec::new, |(other, sides)| {
                let (entries, tests) = (outline_entries(&other), tests(&other));
                let holds_more = |side: &LineRange| {
                    defines_in(*side, &entries) || tests.iter().any(|t| side.holds(t.start_line))
                };
                sides.into_iter().filter(holds_more).collect()
            });
        Self {
            lang: parsed.lang(),
            entries: outline_entries(parsed),
            imports: extract_imports(parsed),
            tests: tests(parsed),
            unread_sides,
        }
    }
}

/// Whether one of `entries` or of their members is a definition that starts
/// on `lines`.
fn defines_in(lines: LineRange, entries: &[OutlineEntry]) -> bool {
    entries.iter().any(|entry| {
        let starts_there = lines.holds(entry.start_line);
        (entry.kind != OutlineKind::Import && starts_there) || defines_in(lines, &entry.children)
    })
}

/// The outline entries of `src` parsed with `lang`'s grammar, for tests.
#[cfg(test)]
pub(crate) fn entries_of(src: &str, lang: Lang) -> Vec<OutlineEntry> {
    Parsed::new(src.to_owned(), lang)
        .as_ref()
        .map_or_else(Vec::new, outline_entries)
}

#[cfg(test)]
mod markdown_helper_tests {
    use super::{heading_level, heading_text, parse_markdown};

    /// Walk the tree and collect every `atx_heading`/`setext_heading` node.
    fn collect_headings(tree: &tree_sitter::Tree) -> Vec<tree_sitter::Node<'_>> {
        let mut out = Vec::new();
        let mut cursor = tree.walk();
        let mut stack = vec![tree.root_node()];
        while let Some(node) = stack.pop() {
            if matches!(node.kind(), "atx_heading" | "setext_heading") {
                out.push(node);
            }
            for child in node.children(&mut cursor) {
                stack.push(child);
            }
        }
        out.sort_by_key(|n| n.start_position().row);
        out
    }

    #[test]
    fn parse_returns_block_tree_with_sections() {
        let src = "# Top\n\ncontent\n\n## Sub\n\nmore\n";
        let tree = parse_markdown(src).unwrap();
        let root = tree.root_node();
        assert_eq!(root.kind(), "document");
        // The document contains at least one section node.
        let mut cursor = root.walk();
        let has_section = root.children(&mut cursor).any(|c| c.kind() == "section");
        assert!(has_section, "expected document to contain section children");
    }

    #[test]
    fn fenced_code_blocks_do_not_emit_headings() {
        // The whole point: a `# foo` inside a fenced code block must NOT be
        // parsed as an atx_heading. The hand-rolled scanners had to track
        // fence state manually; the AST does this for free.
        let src = "# Real\n\n```python\n# fake heading\nprint('x')\n```\n\n## Also Real\n";
        let tree = parse_markdown(src).unwrap();
        let headings = collect_headings(&tree);
        let lines: Vec<&str> = src.lines().collect();
        let texts: Vec<String> = headings.iter().map(|n| heading_text(*n, &lines)).collect();
        assert_eq!(texts, vec!["Real".to_string(), "Also Real".to_string()]);
    }

    #[test]
    fn tilde_fences_are_recognised() {
        let src = "# Real\n\n~~~\n# inside tilde fence\n~~~\n\n## Other\n";
        let tree = parse_markdown(src).unwrap();
        let lines: Vec<&str> = src.lines().collect();
        let headings = collect_headings(&tree);
        let texts: Vec<String> = headings.iter().map(|n| heading_text(*n, &lines)).collect();
        assert_eq!(texts, vec!["Real".to_string(), "Other".to_string()]);
    }

    #[test]
    fn level_extraction_covers_h1_through_h6() {
        let src = "# A\n\n## B\n\n### C\n\n#### D\n\n##### E\n\n###### F\n";
        let tree = parse_markdown(src).unwrap();
        let headings = collect_headings(&tree);
        let levels: Vec<u8> = headings.iter().filter_map(|n| heading_level(*n)).collect();
        assert_eq!(levels, vec![1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn trailing_atx_close_hashes_are_stripped() {
        let src = "## Foo ##\n";
        let tree = parse_markdown(src).unwrap();
        let lines: Vec<&str> = src.lines().collect();
        let headings = collect_headings(&tree);
        assert_eq!(heading_text(headings[0], &lines), "Foo");
    }
}

#[cfg(test)]
mod macro_outline_tests {
    use super::entries_of;
    use crate::types::{Lang, OutlineKind};

    /// A macro that takes arguments reads as a function, by the line that
    /// opens it. C's plain `#define` is a guard or a switch more often than a
    /// constant, and is left out.
    #[test]
    fn a_macro_with_arguments_is_listed_as_a_function() {
        let c = "#ifndef A_H\n#define A_H\n#define SUM(a, b) \\\n  ((a) + \\\n   (b))\n#define ONE(a) do { a; } while (0)\n#endif\n";
        let rust =
            "macro_rules! entry {\n    () => {};\n    ($a:expr) => {\n        $a\n    };\n}\n";
        for (lang, source, expected) in [
            (
                Lang::C,
                c,
                &[
                    ("SUM", "#define SUM(a, b)", 3, 5),
                    ("ONE", "#define ONE(a)", 6, 6),
                ][..],
            ),
            (
                Lang::Cpp,
                c,
                &[
                    ("SUM", "#define SUM(a, b)", 3, 5),
                    ("ONE", "#define ONE(a)", 6, 6),
                ],
            ),
            (Lang::Rust, rust, &[("entry", "macro_rules! entry", 1, 6)]),
        ] {
            let entries = entries_of(source, lang);
            assert!(entries.iter().all(|e| e.kind == OutlineKind::Function));
            let listed: Vec<_> = entries
                .iter()
                .map(|e| {
                    let signature = e.signature.as_deref().unwrap_or_default();
                    (e.name.as_str(), signature, e.start_line, e.end_line)
                })
                .collect();
            assert_eq!(listed, expected, "{lang:?}");
        }
    }
}

#[cfg(test)]
mod assignment_outline_tests {
    use super::entries_of;
    use crate::types::Lang;

    /// As many as a file under the parser's size limit holds: comparing each
    /// name with every entry before it took seconds.
    #[test]
    fn a_file_of_assignments_lists_each_name_once_where_it_is_first_set() {
        const NAMES: u32 = 25_000;
        let once: Vec<String> = (0..NAMES).map(|i| format!("A{i}=1")).collect();
        let twice = [once.join("\n"), once.join("\n")].join("\n");
        for lang in [Lang::Python, Lang::Ruby] {
            let entries = entries_of(&twice, lang);
            assert!(
                entries.iter().map(|e| e.start_line).eq(1..=NAMES),
                "{lang:?}: {}",
                entries.len()
            );
        }
    }

    /// One of several names is set anew like a name alone, and an assignment
    /// that sets any name for the first time is listed.
    #[test]
    fn a_name_set_first_beside_others_is_not_listed_again() {
        for (lang, source) in [
            (Lang::Python, "a, b = pair\na = 2\nb = c = 1\n"),
            (Lang::Ruby, "A, B = pair\nA = 2\nB = C = 1\n"),
        ] {
            let entries = entries_of(source, lang);
            let lines: Vec<u32> = entries.iter().map(|e| e.start_line).collect();
            assert_eq!(lines, [1, 3], "{lang:?}");
        }
    }
}

#[cfg(test)]
mod bash_outline_tests {
    use super::entries_of;
    use crate::parsed::parse;
    use crate::search::callees::resolve_callees;
    use crate::types::{Lang, OutlineKind};

    // Fixture covering both function syntaxes, top-level vars, and a nested local.
    const BASH_FIXTURE: &str = r#"MY_CONST=hello
DEBUG_MODE=0

greet() { echo "hi $1"; }

function cleanup {
    rm -f /tmp/x
}

main() {
    greet world
    cleanup
    local y=1
}
"#;

    #[test]
    fn bash_outline_functions_and_vars() {
        let entries = entries_of(BASH_FIXTURE, Lang::Bash);

        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();

        // All three functions must appear
        assert!(
            names.contains(&"greet"),
            "expected greet in outline, got: {names:?}"
        );
        assert!(
            names.contains(&"cleanup"),
            "expected cleanup in outline, got: {names:?}"
        );
        assert!(
            names.contains(&"main"),
            "expected main in outline, got: {names:?}"
        );

        // Top-level variables must appear
        assert!(
            names.contains(&"MY_CONST"),
            "expected MY_CONST in outline, got: {names:?}"
        );
        assert!(
            names.contains(&"DEBUG_MODE"),
            "expected DEBUG_MODE in outline, got: {names:?}"
        );

        // Functions must have Function kind
        for fname in &["greet", "cleanup", "main"] {
            let entry = entries.iter().find(|e| e.name == *fname).unwrap();
            assert_eq!(
                entry.kind,
                OutlineKind::Function,
                "{fname} should be OutlineKind::Function"
            );
        }

        // Variables must have Variable kind
        for vname in &["MY_CONST", "DEBUG_MODE"] {
            let entry = entries.iter().find(|e| e.name == *vname).unwrap();
            assert_eq!(
                entry.kind,
                OutlineKind::Variable,
                "{vname} should be OutlineKind::Variable"
            );
        }

        // Nested `local y=1` must NOT appear at the top level
        assert!(
            !names.contains(&"y"),
            "nested local 'y' must not appear in top-level outline, got: {names:?}"
        );
    }

    #[test]
    fn bash_callee_names_for_main() {
        // Derive main's range from the outline so the test can't silently drift
        // if the fixture is edited.
        let main = entries_of(BASH_FIXTURE, Lang::Bash)
            .into_iter()
            .find(|e| e.name == "main")
            .expect("main must be in the outline");
        let callees = resolve_callees(
            std::path::Path::new("main.sh"),
            &parse(BASH_FIXTURE, Lang::Bash),
            main.lines(),
            &crate::index::bloom::BloomFilterCache::new(),
        );
        let resolved = callees.resolved.into_iter().map(|callee| callee.name);
        let names: Vec<String> = resolved.chain(callees.unresolved).collect();

        assert!(
            names.contains(&"greet".to_string()),
            "expected greet as callee, got: {names:?}"
        );
        assert!(
            names.contains(&"cleanup".to_string()),
            "expected cleanup as callee, got: {names:?}"
        );
        // echo is called inside greet, outside main's range, so it is absent here.
    }

    #[test]
    fn bash_outline_surfaces_declarations_and_hyphenated_names() {
        // export/declare/readonly declarations must surface (the common config
        // pattern), and hyphenated function names must be captured whole.
        let src = "export E_VAR=1\n\
                   declare -r D_VAR=2\n\
                   readonly R_VAR=3\n\
                   deploy-app() { :; }\n";
        let entries = entries_of(src, Lang::Bash);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();

        for v in ["E_VAR", "D_VAR", "R_VAR"] {
            let e = entries
                .iter()
                .find(|e| e.name == v)
                .unwrap_or_else(|| panic!("{v} should be outlined, got: {names:?}"));
            assert_eq!(e.kind, OutlineKind::Variable, "{v} should be a Variable");
        }
        let dep = entries
            .iter()
            .find(|e| e.name == "deploy-app")
            .unwrap_or_else(|| panic!("deploy-app should be outlined whole, got: {names:?}"));
        assert_eq!(dep.kind, OutlineKind::Function);
    }

    #[test]
    fn bash_subscript_assignment_surfaces_base_name() {
        // `ARR[0]=hello` should appear as `ARR` (Variable), not `ARR[0]`.
        let entries = entries_of("ARR[0]=hello\n", Lang::Bash);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(
            names.contains(&"ARR"),
            "expected ARR in outline, got: {names:?}"
        );
        assert!(
            !names.contains(&"ARR[0]"),
            "ARR[0] must not appear verbatim in outline, got: {names:?}"
        );
        let entry = entries.iter().find(|e| e.name == "ARR").unwrap();
        assert_eq!(
            entry.kind,
            OutlineKind::Variable,
            "ARR should be OutlineKind::Variable"
        );
    }
}

#[cfg(test)]
mod go_outline_tests {
    use super::entries_of;
    use crate::lang::go::GO_DECLARATIONS_FIXTURE;
    use crate::types::{Lang, OutlineKind};

    /// `(name, kind, start_line, end_line)` for each top-level entry.
    fn summary(src: &str) -> Vec<(String, OutlineKind, u32, u32)> {
        entries_of(src, Lang::Go)
            .into_iter()
            .map(|e| (e.name, e.kind, e.start_line, e.end_line))
            .collect()
    }

    #[test]
    fn go_outline_lists_type_const_and_var_declarations() {
        // Each member of the grouped `const ( ... )` block is its own entry on
        // its own line (4 and 5), not one entry for the block on line 3.
        let expected = vec![
            ("StatusActive".to_string(), OutlineKind::Constant, 4, 4),
            ("StatusInactive".to_string(), OutlineKind::Constant, 5, 5),
            ("Version".to_string(), OutlineKind::Constant, 7, 7),
            ("GlobalCounter".to_string(), OutlineKind::Variable, 8, 8),
            ("Server".to_string(), OutlineKind::Struct, 9, 9),
            ("NewServer".to_string(), OutlineKind::Function, 10, 10),
        ];
        assert_eq!(summary(GO_DECLARATIONS_FIXTURE), expected);
    }

    #[test]
    fn go_outline_splits_grouped_type_and_var_blocks() {
        // A `type ( ... )` group holds its specs directly; a `var ( ... )`
        // group wraps them in a spec list. Both yield one entry per spec. A
        // spec that binds several names lists them all; a blank `_` binds
        // nothing, so it is left out. Methods keep working.
        let src = "package p

type (
\tID int
\tAlias = string
\tHandler interface {
\t\tServe()
\t}
)

var (
\tx int
\ty, z = 1, 2
\t_ = x
)

func (s *Server) Run() {}
";
        let expected = vec![
            ("ID".to_string(), OutlineKind::TypeAlias, 4, 4),
            ("Alias".to_string(), OutlineKind::TypeAlias, 5, 5),
            ("Handler".to_string(), OutlineKind::Interface, 6, 8),
            ("x".to_string(), OutlineKind::Variable, 12, 12),
            ("y, z".to_string(), OutlineKind::Variable, 13, 13),
            ("Run".to_string(), OutlineKind::Function, 17, 17),
        ];
        assert_eq!(summary(src), expected);
    }

    #[test]
    fn go_outline_attaches_doc_comments_to_specs() {
        // A grouped spec carries the comment directly above it. A single
        // declaration carries the comment above its keyword. A comment that
        // trails a member's line belongs to that member, not the next one.
        let src = "package p

// Version is the release.
const Version = \"1\"

const (
\t// First is documented.
\tFirst = 1 // trails First
\tSecond = 2
)
";
        let entries = entries_of(src, Lang::Go);
        let doc = |name: &str| {
            entries
                .iter()
                .find(|e| e.name == name)
                .unwrap_or_else(|| panic!("{name} missing from outline"))
                .doc
                .clone()
        };
        assert!(
            doc("Version").is_some_and(|d| d.contains("Version is the release.")),
            "Version doc: {:?}",
            doc("Version")
        );
        assert!(
            doc("First").is_some_and(|d| d.contains("First is documented.")),
            "First doc: {:?}",
            doc("First")
        );
        assert_eq!(doc("Second"), None, "Second has no comment of its own");
    }
}

#[cfg(test)]
mod outline_tree_tests {
    use super::entries_of;
    use crate::lang::c::C_DEFINITIONS_FIXTURE;
    use crate::lang::cpp::CPP_DEFINITIONS_FIXTURE;
    use crate::types::{Lang, OutlineEntry, OutlineKind};

    /// `(name, kind, start_line, end_line, children)` for an entry tree.
    #[derive(Debug, PartialEq)]
    struct Node(String, OutlineKind, u32, u32, Vec<Self>);

    fn tree(entries: Vec<OutlineEntry>) -> Vec<Node> {
        entries
            .into_iter()
            .map(|e| Node(e.name, e.kind, e.start_line, e.end_line, tree(e.children)))
            .collect()
    }

    fn leaf(name: &str, kind: OutlineKind, start: u32, end: u32) -> Node {
        Node(name.to_string(), kind, start, end, Vec::new())
    }

    /// The signature of the first member of the first entry.
    fn first_member_signature(entries: &[OutlineEntry]) -> Option<String> {
        entries
            .first()
            .and_then(|e| e.children.first())
            .and_then(|c| c.signature.clone())
    }

    #[test]
    fn c_outline_names_functions_and_types() {
        // Functions carry their bare name whatever wraps it, the include
        // guard does not hide the types inside it, and the forward
        // `struct point;` and the prototype are not entries.
        use OutlineKind::{Enum, Function, Struct, TypeAlias, Union};
        let expected = vec![
            leaf("point", Struct, 4, 4),
            leaf("number", Union, 5, 5),
            leaf("color", Enum, 6, 6),
            leaf("point_t", TypeAlias, 7, 7),
            leaf("compare_fn", TypeAlias, 8, 8),
            leaf("add", Function, 11, 13),
            leaf("make", Function, 14, 14),
            leaf("label", Function, 15, 15),
            leaf("pick", Function, 16, 16),
            leaf("origin", Function, 17, 17),
            leaf("main", Function, 18, 18),
        ];
        assert_eq!(tree(entries_of(C_DEFINITIONS_FIXTURE, Lang::C)), expected);
    }

    #[test]
    fn cpp_outline_names_methods_namespaces_and_templates() {
        // Classes list their methods, defined or only declared, a namespace
        // lists what it holds, and templates and `extern "C"` blocks show the
        // definition they wrap. A prototype outside a class is no entry.
        use OutlineKind::{Class, Enum, Function, Module, Struct, TypeAlias};
        let expected = vec![
            leaf("ref", Function, 1, 1),
            Node(
                "Shape".into(),
                Class,
                2,
                9,
                vec![
                    leaf("Shape", Function, 4, 4),
                    leaf("~Shape", Function, 5, 5),
                    leaf("area", Function, 6, 6),
                    leaf("operator==", Function, 7, 7),
                    leaf("sides", Function, 8, 8),
                ],
            ),
            leaf("Shape", Function, 10, 10),
            leaf("sides", Function, 11, 11),
            Node(
                "geo".into(),
                Module,
                13,
                20,
                vec![
                    leaf("detail", Module, 14, 14),
                    leaf("helper", Function, 15, 15),
                    leaf("biggest", Function, 16, 16),
                    Node(
                        "Box".into(),
                        Struct,
                        17,
                        19,
                        vec![leaf("volume", Function, 18, 18)],
                    ),
                ],
            ),
            leaf("biggest", Function, 21, 21),
            leaf("c_entry", Function, 22, 22),
            leaf("Size", TypeAlias, 23, 23),
            leaf("Mode", Enum, 24, 24),
        ];
        assert_eq!(
            tree(entries_of(CPP_DEFINITIONS_FIXTURE, Lang::Cpp)),
            expected
        );
    }

    #[test]
    fn ruby_outline_lists_classes_modules_and_methods() {
        // #226: a class's instance methods and a module's `def self.`
        // functions are entries, and a class inside a module collects its
        // methods like a top-level class.
        use OutlineKind::{Class, Function, Module};
        let src = "module Shop
  class Store
    def save
      1
    end

    def self.build
      new
    end
  end
end

module Util
  def self.slugify(s)
    s
  end

  def self.titleize(s)
    s
  end
end
";
        let expected = vec![
            Node(
                "Shop".into(),
                Module,
                1,
                11,
                vec![Node(
                    "Store".into(),
                    Class,
                    2,
                    10,
                    vec![leaf("save", Function, 3, 5), leaf("build", Function, 7, 9)],
                )],
            ),
            Node(
                "Util".into(),
                Module,
                13,
                21,
                vec![
                    leaf("slugify", Function, 14, 16),
                    leaf("titleize", Function, 18, 20),
                ],
            ),
        ];
        assert_eq!(tree(entries_of(src, Lang::Ruby)), expected);
    }

    #[test]
    fn python_outline_lists_decorated_definitions_from_their_def_line() {
        use OutlineKind::{Class, Function};
        let src = "@decorator
def top():
    pass

class Service:
    @property
    def prop(self):
        pass

    def plain(self):
        pass

@dataclass
class Point:
    @staticmethod
    def origin():
        pass
";
        let expected = vec![
            leaf("top", Function, 2, 3),
            Node(
                "Service".into(),
                Class,
                5,
                11,
                vec![
                    leaf("prop", Function, 7, 8),
                    leaf("plain", Function, 10, 11),
                ],
            ),
            Node(
                "Point".into(),
                Class,
                14,
                17,
                vec![leaf("origin", Function, 16, 17)],
            ),
        ];
        assert_eq!(tree(entries_of(src, Lang::Python)), expected);
    }

    #[test]
    fn typescript_outline_lists_abstract_classes_and_their_members() {
        use OutlineKind::{Class, Function};
        let src = "abstract class Shape {
  abstract area(): number;
  describe() {}
}
export abstract class Base {
  run() {}
}
export default abstract class Fallback {}
";
        let expected = vec![
            Node(
                "Shape".into(),
                Class,
                1,
                4,
                vec![
                    leaf("area", Function, 2, 2),
                    leaf("describe", Function, 3, 3),
                ],
            ),
            Node(
                "Base".into(),
                Class,
                5,
                7,
                vec![leaf("run", Function, 6, 6)],
            ),
            leaf("Fallback", Class, 8, 8),
        ];
        for lang in [Lang::TypeScript, Lang::Tsx] {
            assert_eq!(tree(entries_of(src, lang)), expected, "{lang:?}");
        }
    }

    /// `extern "C"` written before one function, with no braces, wraps that
    /// function alone: the function is the entry, as with a block.
    #[test]
    fn an_extern_c_function_without_braces_is_an_entry() {
        use OutlineKind::Function;
        let src = "extern \"C\" int f(void) {\n  return 1;\n}\n\nint g(void) {\n  return 2;\n}\n";
        let expected = vec![leaf("f", Function, 1, 3), leaf("g", Function, 5, 7)];
        assert_eq!(tree(entries_of(src, Lang::Cpp)), expected);
    }

    /// A Ruby class with no body has no children: its superclass is not an
    /// anonymous class inside it.
    #[test]
    fn a_ruby_class_without_a_body_has_no_children() {
        use OutlineKind::Class;
        let src = "class X < Y; end\n\nclass Z < Y\nend\n";
        let expected = vec![leaf("X", Class, 1, 1), leaf("Z", Class, 3, 4)];
        assert_eq!(tree(entries_of(src, Lang::Ruby)), expected);
    }

    /// #284: an interface lists the members it declares, as a class lists
    /// its methods. Call, construct and index signatures name no member and
    /// are not entries.
    #[test]
    fn a_typescript_interface_lists_its_method_signatures_and_properties() {
        use OutlineKind::{Function, Interface, Property};
        let src = "export interface Store {
  get(key: string): string;
  set(key: string, value: string): void;
  readonly size: number;
  (key: string): string;
  new (key: string): Store;
  [key: string]: unknown;
}
";
        let expected = vec![Node(
            "Store".into(),
            Interface,
            1,
            8,
            vec![
                leaf("get", Function, 2, 2),
                leaf("set", Function, 3, 3),
                leaf("size", Property, 4, 4),
            ],
        )];
        for lang in [Lang::TypeScript, Lang::Tsx] {
            let entries = entries_of(src, lang);
            let signature = first_member_signature(&entries);
            assert_eq!(tree(entries), expected, "{lang:?}");
            assert_eq!(signature.as_deref(), Some("get(key: string): string"));
        }
    }

    /// #284: a Go interface lists the methods it declares, alone or in a
    /// group. An embedded interface names no method of its own and is not
    /// an entry.
    #[test]
    fn a_go_interface_lists_its_methods() {
        use OutlineKind::{Function, Interface};
        let src = "package store

type Store interface {
\tio.Reader
\tGet(key string) string
\tSet(key, value string)
}

type (
\tCloser interface {
\t\tClose() error
\t}
)
";
        let expected = vec![
            Node(
                "Store".into(),
                Interface,
                3,
                7,
                vec![leaf("Get", Function, 5, 5), leaf("Set", Function, 6, 6)],
            ),
            Node(
                "Closer".into(),
                Interface,
                10,
                12,
                vec![leaf("Close", Function, 11, 11)],
            ),
        ];
        let entries = entries_of(src, Lang::Go);
        let signature = first_member_signature(&entries);
        assert_eq!(tree(entries), expected);
        assert_eq!(signature.as_deref(), Some("Get(key string) string"));
    }

    /// #284: a Rust trait lists every item it declares: methods with and
    /// without a default body, associated types and associated consts.
    #[test]
    fn a_rust_trait_lists_its_items() {
        use OutlineKind::{Constant, Function, Trait, TypeAlias};
        let src = "pub trait Store {
    type Key;
    const LIMIT: usize;
    fn get(&self, key: &str) -> String;
    fn size(&self) -> usize {
        0
    }
}
";
        let expected = vec![Node(
            "Store".into(),
            Trait,
            1,
            8,
            vec![
                leaf("Key", TypeAlias, 2, 2),
                leaf("LIMIT", Constant, 3, 3),
                leaf("get", Function, 4, 4),
                leaf("size", Function, 5, 7),
            ],
        )];
        let entries = entries_of(src, Lang::Rust);
        let signature = entries
            .first()
            .and_then(|e| e.children.iter().find(|c| c.name == "get"))
            .and_then(|c| c.signature.clone());
        let bodiless: Vec<bool> = entries
            .iter()
            .flat_map(|e| &e.children)
            .map(|c| c.bodiless)
            .collect();
        assert_eq!(tree(entries), expected);
        // Only `get` is declared without a body.
        assert_eq!(bodiless, [false, false, true, false]);
        assert_eq!(
            signature.as_deref(),
            Some("fn get(&self, key: &str) -> String")
        );
    }

    /// An `impl` adds to a type defined elsewhere, so it defines no name; its
    /// type and its trait are data.
    #[test]
    fn an_impl_holds_its_type_and_its_trait_and_defines_no_name() {
        let src = "impl Till { fn open() {} }\nimpl<T> From<shop::Bill<T>> for Till<T> {}\n";
        let entries = entries_of(src, Lang::Rust);
        let said: Vec<_> = entries
            .iter()
            .map(|e| (e.kind, e.name.as_str(), e.implements.as_deref()))
            .collect();
        assert_eq!(
            said,
            [
                (OutlineKind::Impl, "Till", None),
                (OutlineKind::Impl, "Till<T>", Some("From<shop::Bill<T>>")),
            ]
        );
        assert!(entries.iter().all(|e| e.names().next().is_none()));
        assert!(entries[0].children[0].defines("open"));

        let entries = entries_of("defimpl Shop.Till, for: Atom do\nend\n", Lang::Elixir);
        assert_eq!(
            (entries[0].kind, &*entries[0].name),
            (OutlineKind::Impl, "Shop.Till")
        );
        assert_eq!(entries[0].names().next(), None);
    }

    /// The interfaces that listed their members before #284 list them as
    /// they did.
    #[test]
    fn java_csharp_swift_and_kotlin_interfaces_keep_their_members() {
        use OutlineKind::{Function, Interface, Property, Protocol};
        let java = "public interface Store {
    String get(String key);
    void set(String key, String value);
}
";
        let csharp = "public interface Store {
    string Get(string key);
    void Set(string key, string value);
    int Size { get; }
}
";
        let swift = "protocol Store {
    func get(key: String) -> String
    func set(key: String, value: String)
    var size: Int { get }
}
";
        let kotlin = "interface Store {
    fun get(key: String): String
    fun set(key: String, value: String)
    val size: Int
}
";
        let store = |kind, members: Vec<Node>| {
            let end = members.last().map_or(1, |m| m.3) + 1;
            vec![Node("Store".into(), kind, 1, end, members)]
        };
        assert_eq!(
            tree(entries_of(java, Lang::Java)),
            store(
                Interface,
                vec![leaf("get", Function, 2, 2), leaf("set", Function, 3, 3)]
            )
        );
        assert_eq!(
            tree(entries_of(csharp, Lang::CSharp)),
            store(
                Interface,
                vec![
                    leaf("Get", Function, 2, 2),
                    leaf("Set", Function, 3, 3),
                    leaf("Size", Property, 4, 4),
                ]
            )
        );
        assert_eq!(
            tree(entries_of(swift, Lang::Swift)),
            store(
                Protocol,
                vec![
                    leaf("get", Function, 2, 2),
                    leaf("set", Function, 3, 3),
                    leaf("size", Property, 4, 4),
                ]
            )
        );
        assert_eq!(
            tree(entries_of(kotlin, Lang::Kotlin)),
            store(
                Interface,
                vec![
                    leaf("get", Function, 2, 2),
                    leaf("set", Function, 3, 3),
                    leaf("size", Property, 4, 4),
                ]
            )
        );
    }

    #[test]
    fn an_exported_entry_starts_where_its_statement_does() {
        let src = "@Injectable()\nexport class Store {\n  run() {}\n}\n";
        let expected = vec![Node(
            "Store".into(),
            OutlineKind::Class,
            1,
            4,
            vec![leaf("run", OutlineKind::Function, 3, 3)],
        )];
        assert_eq!(tree(entries_of(src, Lang::TypeScript)), expected);
    }

    /// The names of the entries of `src`, each member after its container.
    fn names(src: &str, lang: Lang) -> Vec<String> {
        fn push(entries: Vec<OutlineEntry>, out: &mut Vec<String>) {
            for entry in entries {
                out.push(entry.name);
                push(entry.children, out);
            }
        }
        let mut out = Vec::new();
        push(entries_of(src, lang), &mut out);
        out
    }

    #[test]
    fn constants_properties_and_variables_carry_their_names() {
        let cases: &[(Lang, &str, &[&str])] = &[
            (
                Lang::Php,
                "<?php\nconst TOP = 1;\nclass A {\n  const PROXY = 1;\n  const int LIMIT = 2;\n  private $hash;\n  public ?int $size = 1;\n}\n",
                &["TOP", "A", "PROXY", "LIMIT", "hash", "size"],
            ),
            (
                Lang::Swift,
                "let limit = 1\nprotocol P {\n  var af: Int { get }\n}\nclass C {\n  var size = 1\n  deinit {}\n}\n",
                &["limit", "P", "af", "C", "size", "deinit"],
            ),
            (
                Lang::Kotlin,
                "const val LIMIT = 1\nval String.tail: Int get() = 1\nclass C {\n  val size = 1\n}\n",
                &["LIMIT", "tail", "C", "size"],
            ),
            (
                Lang::CSharp,
                "class C {\n  int Size { get; set; }\n}\n",
                &["C", "Size"],
            ),
            (
                Lang::Scala,
                "object O {\n  val limit = 1\n  var size: Int = 2\n}\n",
                &["O", "limit", "size"],
            ),
            (
                Lang::JavaScript,
                "const limit = 1;\nvar size = 2;\n",
                &["limit", "size"],
            ),
            (
                Lang::TypeScript,
                "export const limit: number = 1;\ninterface I {\n  size: number;\n}\n",
                &["limit", "I", "size"],
            ),
            (
                Lang::Rust,
                "const LIMIT: u8 = 1;\nstatic SIZE: u8 = 2;\n",
                &["LIMIT", "SIZE"],
            ),
            (
                Lang::Go,
                "package p\n\nconst Limit = 1\n\nvar a, b int\n",
                &["Limit", "a, b"],
            ),
            (
                Lang::Bash,
                "LIMIT=1\nexport SIZE=2\nexport HOME\nARR[0]=x\ndeclare MAP[k]=v\ndeclare -p\n",
                &["LIMIT", "SIZE", "HOME", "ARR", "MAP"],
            ),
        ];
        for (lang, src, expected) in cases {
            assert_eq!(names(src, *lang), *expected, "{lang:?}");
        }
    }

    #[test]
    fn a_kotlin_value_keeps_its_name_when_what_follows_does_not_parse() {
        let src = "val spec by suite { a\n  run(, b = object : Base";
        assert_eq!(names(src, Lang::Kotlin), ["spec"]);
    }

    /// Where a file does not parse, its root can hold a part of a statement.
    #[test]
    fn a_part_of_a_broken_statement_is_an_entry() {
        let kotlin = "val spec by suite { a\n  run(, b = object : Base";
        let expected = [leaf("spec", OutlineKind::Variable, 1, 1)];
        assert_eq!(tree(entries_of(kotlin, Lang::Kotlin)), expected);

        let csharp = "for (Row row; row < at(t, at(t, ref c";
        let expected = [leaf("row", OutlineKind::Variable, 1, 1)];
        assert_eq!(tree(entries_of(csharp, Lang::CSharp)), expected);

        let javascript = "import (\nfunction f() {\n";
        let expected = [leaf("import", OutlineKind::Import, 1, 1)];
        assert_eq!(tree(entries_of(javascript, Lang::JavaScript)), expected);

        // Without its end, the function reads as a value.
        let javascript = "export default function f() {";
        let expected = [leaf(&javascript[7..], OutlineKind::Export, 1, 1)];
        assert_eq!(tree(entries_of(javascript, Lang::JavaScript)), expected);
    }

    /// The two openings of one brace leave the whole guard in an error.
    #[test]
    fn what_a_grammar_could_not_read_lists_the_definitions_in_it() {
        let header = "#ifndef SHAPES_H
#define SHAPES_H
int area(int side) { return side * side; }
#ifdef WIDE
int wide(int side) {
#else
int wide(long side) {
#endif
  return side > 9;
}
struct point { int x; };
#endif
";
        assert_eq!(names(header, Lang::C), ["area", "wide", "point"]);
        assert_eq!(names(header, Lang::Cpp), ["area", "wide", "point"]);
    }

    /// Every call of Ruby is a `call`, and a method may be named as a kind of
    /// node is.
    #[test]
    fn a_ruby_call_that_loads_a_file_is_an_import() {
        let src = "require 'a'\nrequire_relative('b')\nload 'c.rake'\nrequire d\nputs 'e'\n\
                   method 'f'\ng.load 'h'\nmodule M\n  autoload :I, 'i'\nend\n";
        assert_eq!(
            names(src, Lang::Ruby),
            [
                "require 'a'",
                "require_relative('b')",
                "load 'c.rake'",
                "M",
                "autoload :I, 'i'"
            ]
        );
    }

    /// The grammar calls a module's name an `alias` too.
    #[test]
    fn an_elixir_module_name_is_no_import() {
        let src = "Shop.Ledger\nalias Shop.Till\n";
        assert_eq!(names(src, Lang::Elixir), ["alias Shop.Till"]);
    }

    #[test]
    fn a_go_spec_outside_a_declaration_is_no_entry() {
        let half_typed = "var (\n\ta()\n\tb = f(g(c, d, e]h,";
        assert_eq!(names(half_typed, Lang::Go), [""; 0]);
        assert_eq!(names("var (\n\tw = 1\n\tt = 2\n)\n", Lang::Go), ["w", "t"]);
    }

    #[test]
    fn an_elixir_attribute_may_stand_apart_from_its_sign() {
        let src = "@ type t :: atom\n@ doc \"Runs.\"\ndef run, do: 1\n";
        assert_eq!(names(src, Lang::Elixir), ["t", "run"]);
        let run = entries_of(src, Lang::Elixir).remove(1);
        assert_eq!(run.doc.as_deref(), Some("Runs."));
    }

    #[test]
    fn a_pattern_names_its_entry_as_written_on_one_line() {
        let cases: &[(Lang, &str, &[&str])] = &[
            (
                Lang::JavaScript,
                "const { Buffer } = require(\"buffer\");\nconst { a, b: c } = value;\nconst [d, e] = value;\nconst {\n  f,\n  g,\n} = value;\n",
                &["{ Buffer }", "{ a, b: c }", "[d, e]", "{ f, g }"],
            ),
            (Lang::Swift, "let (a, b) = pair\n", &["(a, b)"]),
            (
                Lang::Scala,
                "val (a, b) = pair\nval Some(c) = option\nvar d, e = 1\n",
                &["(a, b)", "Some(c)", "d, e"],
            ),
            (Lang::Kotlin, "val (a, b) = pair\n", &["(a, b)"]),
        ];
        for (lang, src, expected) in cases {
            assert_eq!(names(src, *lang), *expected, "{lang:?}");
        }
    }

    #[test]
    fn a_long_pattern_loses_its_middle() {
        let fields: Vec<String> = (0..40).map(|i| format!("field_{i}")).collect();
        let src = format!("const {{ {} }} = value;\n", fields.join(", "));
        let name = names(&src, Lang::JavaScript).remove(0);
        assert!(
            name.len() <= crate::lang::treesitter::MAX_SIGNATURE + 8,
            "{name}"
        );
        assert!(name.starts_with("{ field_0, ") && name.ends_with(", field_39 }"));
    }

    #[test]
    fn an_entry_without_a_name_says_what_it_is() {
        let cases: &[(Lang, &str, &[&str])] = &[
            (
                Lang::Cpp,
                "namespace {\nint f() { return 1; }\n}\nenum { limit = 4 };\nunion { int a; };\nstruct { int b; };\n",
                &[
                    "unnamed namespace",
                    "f",
                    "unnamed enum",
                    "unnamed union",
                    "unnamed struct",
                ],
            ),
            (
                Lang::Php,
                "<?php\nnamespace {\n  function f() {}\n}\n",
                &["unnamed namespace", "f"],
            ),
            (
                Lang::JavaScript,
                "export default class {\n  run() {}\n}\n",
                &["unnamed class", "run"],
            ),
        ];
        for (lang, src, expected) in cases {
            assert_eq!(names(src, *lang), *expected, "{lang:?}");
        }
    }

    /// A generator function is an outline function, as a plain one is.
    #[test]
    fn a_generator_function_is_an_entry() {
        use OutlineKind::Function;
        let src = "function* gen() {\n  yield 1;\n}\nexport function* more() {\n  yield 2;\n}\n";
        let expected = vec![leaf("gen", Function, 1, 3), leaf("more", Function, 4, 6)];
        for lang in [Lang::JavaScript, Lang::TypeScript] {
            assert_eq!(tree(entries_of(src, lang)), expected, "{lang:?}");
        }
    }
}

//! A code file's outline as rows, its suites and tests among its entries,
//! written in as much detail as a budget leaves room for.

use std::path::Path;

use crate::format::{self, contains_identifier};
use tilth_core::program::imports::extract_import_source;
use tilth_core::program::table::spec;
use tilth_core::{
    Import, Lang, LineRange, Outline, OutlineEntry, OutlineKind, Parsed, TestEntry, TestKind,
};

/// What each outline entry shows besides its line range.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Detail {
    /// The signature, which holds the name, and the doc comment. An entry
    /// with no signature shows its kind and name, and one whose signature is
    /// cut where the name stood shows both, on a line each.
    Full,
    /// The signature, or kind and name where there is none, one line per
    /// entry, and no doc comment.
    Signatures,
    /// Kind and name alone, one line per entry.
    Names,
}

/// The outline of `content`, a text in `lang` that is no file's, at
/// `Detail::Full`.
#[must_use]
pub fn outline(content: &str, lang: Lang, max_lines: usize) -> String {
    let Some(parsed) = Parsed::new(content.to_owned(), lang) else {
        return fallback_outline(content);
    };
    // An empty path names no file, so no test file.
    Rows::new(&Outline::of(&parsed, Path::new("")), max_lines).full
}

/// A code file's outline as rows, to render at any [`Detail`].
pub struct Rows<'a> {
    outline: &'a Outline,
    pub(super) list: Vec<Row<'a>>,
    /// The index and range of the first two rows of more than one line
    /// without members: a container's range holds its members' too.
    pub(super) examples: Vec<(usize, LineRange)>,
    /// How many rows the cap left out.
    pub(super) past_cap: usize,
    /// The outline at [`Detail::Full`].
    pub(super) full: String,
}

/// One row of a code outline: a line, or two at [`Detail::Full`].
pub(super) enum Row<'a> {
    /// The summary of a run of import statements.
    Imports(Vec<&'a OutlineEntry>),
    /// An entry, without its members, which follow as rows of their own.
    Entry {
        entry: &'a OutlineEntry,
        depth: usize,
    },
    /// A suite or a case of a test file, likewise.
    Test { test: &'a TestEntry, depth: usize },
}

impl Row<'_> {
    /// Its lines and its depth.
    fn place(&self) -> (LineRange, usize) {
        match self {
            Self::Imports(statements) => (LineRange::one(statements[0].start_line), 0),
            Self::Entry { entry, depth } => (entry.lines(), *depth),
            Self::Test { test, depth } => (test.lines(), *depth),
        }
    }
}

impl<'a> Rows<'a> {
    /// The rows of `outline`, at most `max_lines` of them.
    pub fn new(outline: &'a Outline, max_lines: usize) -> Self {
        let mut list = with_tests(entry_rows(&outline.entries), &outline.tests);
        let past_cap = list.len().saturating_sub(max_lines);
        list.truncate(max_lines);
        let mut rows = Self {
            outline,
            examples: examples(&list),
            list,
            past_cap,
            full: String::new(),
        };
        rows.full = rows.render(Detail::Full);
        rows
    }

    /// Each row's text at `detail`.
    pub fn lines(&self, detail: Detail) -> impl Iterator<Item = String> + '_ {
        self.list.iter().map(move |row| match row {
            Row::Imports(statements) => {
                format_imports(statements, &self.outline.imports, self.outline.lang)
            }
            Row::Entry { entry, depth } => format_entry(entry, *depth, self.outline.lang, detail),
            Row::Test { test, depth } => format_test(test, *depth),
        })
    }

    /// The outline's text at `detail`.
    pub fn render(&self, detail: Detail) -> String {
        self.lines(detail).collect::<Vec<_>>().join("\n")
    }
}

/// The rows of `entries` and of their members, in the order of the file.
fn entry_rows(entries: &[OutlineEntry]) -> Vec<Row<'_>> {
    let mut rows = Vec::new();
    let mut statements = Vec::new();
    // The export clause last shown: its specifiers' entries share it, and
    // the clause shows once.
    let mut last_clause = None;
    for entry in entries {
        if let (OutlineKind::Export, Some(clause)) = (entry.kind, &entry.signature) {
            let key = (entry.start_line, entry.end_line, clause);
            if last_clause == Some(key) {
                continue;
            }
            last_clause = Some(key);
        }
        if entry.kind == OutlineKind::Import {
            statements.push(entry);
            continue;
        }
        if !statements.is_empty() {
            rows.push(Row::Imports(std::mem::take(&mut statements)));
        }
        rows.push(Row::Entry { entry, depth: 0 });
        // A namespace's members show as top-level entries do, with their own
        // members; any other entry's members show alone.
        let namespace = entry.kind == OutlineKind::Module;
        for member in &entry.children {
            rows.push(Row::Entry {
                entry: member,
                depth: 1,
            });
            let nested = member.children.iter().filter(|_| namespace);
            rows.extend(nested.map(|entry| Row::Entry { entry, depth: 2 }));
        }
    }
    if !statements.is_empty() {
        rows.push(Row::Imports(statements));
    }
    rows
}

/// `rows` with a row for each of `tests` in its place among them, one level
/// deeper than the entry that holds it.
fn with_tests<'a>(mut rows: Vec<Row<'a>>, tests: &'a [TestEntry]) -> Vec<Row<'a>> {
    if tests.is_empty() {
        return rows;
    }
    let depth_around = |test: &TestEntry| {
        let places = rows.iter().map(Row::place);
        let holders = places.filter(|(range, _)| range.holds_all(test.lines()));
        holders.map(|(_, depth)| depth + 1).max().unwrap_or(0)
    };
    let tests: Vec<Row> = tests
        .iter()
        .map(|test| Row::Test {
            test,
            depth: depth_around(test) + usize::from(test.depth),
        })
        .collect();
    rows.extend(tests);
    rows.sort_by_key(|row| row.place().0.first());
    rows
}

/// See [`Rows::examples`].
fn examples(rows: &[Row]) -> Vec<(usize, LineRange)> {
    let deeper_next = |at: usize, depth| rows.get(at + 1).is_some_and(|row| row.place().1 > depth);
    let has_members = |at: usize, depth| match &rows[at] {
        Row::Entry { entry, .. } => !entry.children.is_empty() || deeper_next(at, depth),
        _ => deeper_next(at, depth),
    };
    let places = rows.iter().map(Row::place).enumerate();
    places
        .filter(|&(at, (range, depth))| range.count() > 1 && !has_members(at, depth))
        .map(|(at, (range, _))| (at, range))
        .take(2)
        .collect()
}

/// The modules an import summary names before it says how many more there are.
const SOURCES_SHOWN: usize = 5;

/// Format a collapsed import summary grouped by source with counts.
/// Spec format: `imports: react(4), express(2), @/lib(3)`, cut to the first
/// [`SOURCES_SHOWN`] sources by [`format::capped_list`].
///
/// Each module a statement names counts once, so a Go block or a Rust group
/// lists its members. A statement that imports nothing (Go's `import ()`,
/// Rust's `use a::{};`) has no module in `imports` and counts once, by what
/// its own text names.
fn format_imports(statements: &[&OutlineEntry], imports: &[Import], lang: Lang) -> String {
    let mut named: Vec<String> = Vec::new();
    for statement in statements {
        let before = named.len();
        named.extend(
            imports
                .iter()
                .filter(|i| statement.lines().holds(i.start_line))
                .map(|i| i.source.clone()),
        );
        if named.len() == before {
            named.push(extract_import_source(&statement.name, lang));
        }
    }

    // Count occurrences of each source, in first-seen order
    let mut sources: Vec<String> = Vec::new();
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();

    for source in named {
        *seen.entry(source.clone()).or_insert(0) += 1;
        if !sources.contains(&source) {
            sources.push(source);
        }
    }

    // Format as "source(count)" or just "source" if count is 1
    let parts = sources.iter().map(|src| match seen[src] {
        1 => src.clone(),
        c => format!("{src}({c})"),
    });
    let condensed = format::capped_list(parts, SOURCES_SHOWN);
    format!("[{}-]   imports: {condensed}", statements[0].start_line)
}

/// `lines` as an outline names them.
fn format_range(lines: LineRange) -> String {
    format!("[{}]", format::span(lines))
}

/// Format a suite or a case as the call that names it.
fn format_test(test: &TestEntry, indent: usize) -> String {
    let prefix = "  ".repeat(indent);
    let range = format_range(test.lines());
    let label = match test.kind {
        TestKind::Suite => "suite",
        TestKind::Case => "test",
    };
    let TestEntry { callee, name, .. } = test;
    format!("{prefix}{range:<12} {label}: {callee}(\"{name}\")")
}

/// Format a single outline entry with optional indentation.
fn format_entry(entry: &OutlineEntry, indent: usize, lang: Lang, detail: Detail) -> String {
    let prefix = "  ".repeat(indent);
    let range = format_range(entry.lines());

    let word = spec(lang).words.of(entry.kind);
    // An `import Plug.Conn` starts with its word.
    let after_word = entry.name.strip_prefix(word);
    let title = if after_word.is_some_and(|rest| rest.starts_with(' ')) {
        entry.name.clone()
    } else {
        format!("{word} {}", entry.name)
    };

    // An export clause renders as written, once for all its specifiers.
    if let (OutlineKind::Export, Some(clause)) = (entry.kind, &entry.signature) {
        let rest = clause.strip_prefix("export ").unwrap_or(clause);
        return format!("{prefix}{range:<12} export {rest}");
    }

    let names_all = |text: &str| entry.names().all(|name| contains_identifier(text, name));
    let said = match (detail, &entry.signature) {
        (Detail::Names, _) | (_, None) => title,
        // A long signature is cut in its middle, and its name can be there.
        (Detail::Full, Some(signature)) if !names_all(signature) => {
            format!("{title}\n{prefix}{:<12} {signature}", "")
        }
        (Detail::Full | Detail::Signatures, Some(signature)) => signature.clone(),
    };
    let doc = entry.doc.as_ref().filter(|_| detail == Detail::Full);
    let doc = doc.map_or_else(String::new, |doc| {
        let truncated = if doc.len() > 60 {
            format!("{}...", tilth_core::program::types::truncate_str(doc, 57))
        } else {
            doc.clone()
        };
        format!("  // {truncated}")
    });

    format!("{prefix}{range:<12} {said}{doc}")
}

/// Fallback when tree-sitter grammar isn't available: the unknown-type view.
fn fallback_outline(content: &str) -> String {
    super::EndsView::Other.outline_of_text(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scala_outline_constructs() {
        let scala_code = r#"
package example

import scala.util.Try

trait DataSource {
  def load(): String
}

class Database {
  val connectionString = "jdbc:..."
  var connected = false
  
  def connect(): Unit = {}
}

object Database {
  def create(): Database = new Database()
}

enum Color {
  case Red, Green, Blue
}

type UserId = String
"#;

        let outline = outline(scala_code, Lang::Scala, 1000);

        assert!(outline.contains("trait DataSource"));
        assert!(outline.contains("class Database"));
        assert!(outline.contains("object Database"));
        assert!(outline.contains("enum Color"));
        assert!(outline.contains("type UserId"));
        assert!(outline.contains("val connectionString"));
        assert!(outline.contains("var connected"));
        assert!(outline.contains("def load"));
        assert!(outline.contains("def connect"));
        assert!(outline.contains("def create"));
    }

    /// A row reads as its source does: by its signature, and without one by
    /// the word its language has for the thing.
    #[test]
    fn each_language_prints_its_own_words() {
        for (lang, source, rows) in [
            (
                Lang::Rust,
                "mod m {\n    fn f() {}\n}\ntrait T {}\nimpl T for S {}\nunion U {}\nstatic V: u8 = 1;\n",
                &[
                    "mod m", "fn f()", "trait T", " impl S", "union U", "static V",
                ][..],
            ),
            (Lang::C, "union U { int a; };\n", &["union U"]),
            (Lang::Cpp, "union U { int a; };\n", &["union U"]),
            (
                Lang::Php,
                "<?php\ntrait T {}\ninterface I {}\n",
                &["trait T", "interface I"],
            ),
            (
                Lang::JavaScript,
                "const LIMIT = 1;\nconst run = () => {};\nlet v = 1;\n",
                &["const LIMIT", "const run", "let v"],
            ),
            (
                Lang::TypeScript,
                "export const LIMIT = 1;\nlet v = 1;\n",
                &["const LIMIT", "let v"],
            ),
            (
                Lang::Go,
                "package p\n\nvar v = 1\n\nfunc f() {}\n",
                &["var v", "func f()"],
            ),
            (Lang::Python, "v = 1\n", &["var v"]),
            (Lang::Bash, "v=1\n", &["var v"]),
            (
                Lang::Swift,
                "protocol P {}\nextension S {}\nactor A {}\n",
                &["protocol P", "extension S", "actor A"],
            ),
            (
                Lang::Elixir,
                "defprotocol P do\nend\ndefimpl P, for: Atom do\nend\ndefmodule M do\n  import Shop.Till\nend\n",
                &["protocol P", " impl P", "mod M", " import Shop.Till"],
            ),
            (
                Lang::Kotlin,
                "object O {\n    fun f() {}\n}\nval v = 1\n",
                &["object O", "fun f()", "val v = 1"],
            ),
            (
                Lang::Scala,
                "object O {\n  var v = 1\n  def f() = 1\n}\ntrait T\n",
                &["object O", "var v", "def f()", "trait T"],
            ),
        ] {
            let outline = outline(source, lang, 1000);
            for row in rows {
                assert!(
                    outline
                        .lines()
                        .any(|line| line.ends_with(&format!(" {row}"))),
                    "{lang:?} {row}: {outline}"
                );
            }
        }
    }

    #[test]
    fn an_entry_says_its_name_once_and_never_not_at_all() {
        let named = "/// Adds.\nfn add(a: u8, b: u8) -> u8 { a + b }\n";
        assert_eq!(
            outline(named, Lang::Rust, 1000),
            "[2]          fn add(a: u8, b: u8) -> u8  // Adds."
        );
        // The name is in the middle a long signature is cut in.
        let notice = "x".repeat(100);
        let long = format!(
            "class A {{ @Notice(\"{notice}\") int size(int a, int b, int c, int d) {{ return 1; }} }}\n"
        );
        let rows = outline(&long, Lang::Java, 1000);
        let rows: Vec<&str> = rows.lines().skip(1).collect();
        assert_eq!(rows[0], "  [1]          fn size");
        assert!(rows[1].starts_with("               @Notice"), "{rows:?}");
        assert_eq!(rows.len(), 2);
    }

    /// The import summary names each module a statement imports. Read off
    /// the statement's first line, a Go block was `(` and a Rust group
    /// written across lines was its bare prefix.
    #[test]
    fn import_summary_names_each_module_of_a_statement() {
        let go = "package m\n\nimport (\n\t\"fmt\"\n\tx \"example.com/m/core\"\n)\n\nfunc A() {}\n";
        let outline_go = outline(go, Lang::Go, 1000);
        assert!(
            outline_go.contains("[3-]   imports: fmt, example.com/m/core\n"),
            "{outline_go}"
        );

        let rust = "use std::{\n    fs,\n    io,\n};\nuse crate::a;\n\nfn f() {}\n";
        let outline_rust = outline(rust, Lang::Rust, 1000);
        assert!(
            outline_rust.contains("[1-]   imports: std::fs, std::io, crate::a\n"),
            "{outline_rust}"
        );

        let python = "import os, json\nimport a.b as c\n\ndef f():\n    pass\n";
        let outline_python = outline(python, Lang::Python, 1000);
        assert!(
            outline_python.contains("[1-]   imports: os, json, a.b\n"),
            "{outline_python}"
        );
    }

    #[test]
    fn a_statement_that_imports_nothing_shows_what_its_text_names() {
        for (lang, source, summary) in [
            (Lang::Go, "package m\n\nimport ()\n", "imports: ()"),
            (Lang::Rust, "use a::{};\n", "imports: a"),
            (Lang::Elixir, "alias A.{}\n", "imports: A.{}"),
        ] {
            let outline = outline(source, lang, 1000);
            assert!(outline.ends_with(summary), "{lang:?}: {outline}");
        }
    }

    /// A Python `from` import is an import: the summary names its module.
    /// The outline gave the statement no entry, so the summary skipped it.
    #[test]
    fn import_summary_names_python_from_imports() {
        let python = "import os\nfrom collections import OrderedDict\nfrom .local import helper\nfrom __future__ import annotations\n\ndef f():\n    pass\n";
        let rendered = outline(python, Lang::Python, 1000);
        assert!(
            rendered.contains("[1-]   imports: os, collections, .local, __future__\n"),
            "{rendered}"
        );
    }

    /// The summary cuts on modules and ends a cut list with what it left
    /// out. It cut on statements and counted them, so six imports from three
    /// modules showed all three and still ended `, ... (6 total)`.
    #[test]
    fn import_summary_marks_only_a_cut_list_of_modules() {
        let summary = |imports: &[&str]| {
            let python = format!("{}\n\ndef g():\n    pass\n", imports.join("\n"));
            let rendered = outline(&python, Lang::Python, 1000);
            rendered.lines().next().unwrap_or_default().to_string()
        };

        let three_modules = [
            "from x import a",
            "from x import b",
            "from y import c",
            "from y import d",
            "from z import e",
            "from z import f",
        ];
        assert_eq!(summary(&three_modules), "[1-]   imports: x(2), y(2), z(2)");

        let at_cap = ["import a", "import b", "import c", "import d", "import e"];
        assert_eq!(summary(&at_cap), "[1-]   imports: a, b, c, d, e");

        let one_over = [&at_cap[..], &["import f"]].concat();
        assert_eq!(
            summary(&one_over),
            "[1-]   imports: a, b, c, d, e, and 1 more"
        );
    }

    /// PHP, C# and Swift summaries name each module a statement imports,
    /// without its alias. Read off the statement's text, a PHP group was its
    /// bare prefix and an alias stayed on the source.
    #[test]
    fn import_summary_reads_php_csharp_and_swift_from_the_tree() {
        let php = "<?php\nuse App\\Models\\{User, Post};\nuse Foo\\Bar as Baz;\n\nclass A {}\n";
        let rendered = outline(php, Lang::Php, 1000);
        assert!(
            rendered.contains("imports: App\\Models\\User, App\\Models\\Post, Foo\\Bar\n"),
            "{rendered}"
        );
        let csharp = "using System;\nusing Json = Newtonsoft.Json;\n\nclass A {}\n";
        let rendered = outline(csharp, Lang::CSharp, 1000);
        assert!(
            rendered.contains("imports: System, Newtonsoft.Json\n"),
            "{rendered}"
        );
        let swift = "import Foundation\nimport struct Foo.Bar\n\nclass A {}\n";
        let rendered = outline(swift, Lang::Swift, 1000);
        assert!(
            rendered.contains("imports: Foundation, Foo.Bar\n"),
            "{rendered}"
        );
    }

    /// An export clause renders as one line, the clause as written. Read off
    /// its first line, a clause written across lines was `export {`.
    #[test]
    fn export_clause_renders_once_as_written() {
        let ts = "function readPlan() {}\nexport { readPlan as parsePlan, readNode };\nexport {\n  a,\n  b as c,\n} from \"./y\";\n";
        for lang in [Lang::TypeScript, Lang::JavaScript] {
            let rendered = outline(ts, lang, 1000);
            let lines: Vec<&str> = rendered.lines().collect();
            assert_eq!(
                lines[1..],
                [
                    "[2]          export { readPlan as parsePlan, readNode };",
                    "[3-6]        export { a, b as c, } from \"./y\";",
                ],
                "{lang:?}:\n{rendered}"
            );
        }
    }

    #[test]
    fn php_outline_constructs() {
        let php_code = r"<?php
namespace App\Services;

use App\Support\Client;

trait LogsQueries {
    public function log(string $query): void {}
}

class UserService {
    use LogsQueries;

    public function __construct(private Client $client) {}

    public function findUser(int $id): array {
        return $this->client->loadUser($id);
    }
}
";

        let outline = outline(php_code, Lang::Php, 1000);

        assert!(outline.contains("mod App\\Services"));
        assert!(outline.contains("imports: App\\Support\\Client"));
        assert!(outline.contains("trait LogsQueries"));
        assert!(outline.contains("class UserService"));
        assert!(outline.contains("public function findUser(int $id): array"));
    }

    #[test]
    fn kotlin_outline_constructs() {
        let kotlin_code = r#"
package com.example

import kotlin.collections.List
import kotlin.io.println

interface Drawable {
    fun draw()
}

data class Point(val x: Int, val y: Int)

class Canvas : Drawable {
    val width = 800
    var height = 600

    override fun draw() {
        println("Drawing")
    }

    fun resize(w: Int, h: Int) {}

    companion object {
        fun create(): Canvas = Canvas()
    }
}

object Registry {
    fun register(item: Drawable) {}
}

enum class Color {
    RED, GREEN, BLUE
}

fun String.isPalindrome(): Boolean = this == this.reversed()

fun main() {
    val canvas = Canvas()
    canvas.draw()
}
"#;

        let outline = outline(kotlin_code, Lang::Kotlin, 1000);

        // Imports
        assert!(
            outline.contains("imports:"),
            "should have collapsed imports"
        );
        assert!(
            outline.contains("interface Drawable"),
            "should have Drawable"
        );
        // Data class
        assert!(outline.contains("class Point"), "should have Point");
        // Regular class with methods
        assert!(outline.contains("class Canvas"), "should have Canvas");
        assert!(outline.contains("fun draw"), "should have draw method");
        assert!(outline.contains("fun resize"), "should have resize method");
        // Properties inside classes
        assert!(outline.contains("val width = 800"), "{outline}");
        assert!(outline.contains("var height = 600"), "{outline}");
        // Object declaration
        assert!(
            outline.contains("object Registry"),
            "should have Registry object"
        );
        assert!(
            outline.contains("fun register"),
            "should have register method"
        );
        // Enum class
        assert!(outline.contains("enum Color"), "should have Color enum");
        // Top-level functions
        assert!(
            outline.contains("fun String.isPalindrome(): Boolean"),
            "should have extension fun"
        );
        assert!(outline.contains("fun main"), "should have main");
        // Kotlin-specific labels
        assert!(outline.contains("fun "), "should use 'fun' not 'fn'");
        assert!(!outline.contains("fn "), "should not use 'fn' for Kotlin");
    }

    #[test]
    fn ts_export_outline_no_doubled_keyword() {
        // Regression: `export_statement` must recurse into the wrapped
        // declaration (function/class/lexical) and render with that
        // declaration's real kind label. Pre-fix, both the kind label and
        // the synthesized name began with `export `, so the renderer
        // emitted `export export async function foo(`. Leaf-fallback cases
        // (`export { ... }`, `export * from ...`) keep `OutlineKind::Export`
        // but strip the leading `export ` from the name to avoid duplication.
        let ts_code = r"
export async function foo() {}

export class Foo {}

export const x = 1;

export { foo };

export * from './bar';

export default class Bar {}
";

        let outline = outline(ts_code, Lang::TypeScript, 1000);

        // No outline line may contain a doubled `export` keyword.
        for line in outline.lines() {
            assert!(
                !line.contains("export export"),
                "doubled `export` in outline line: {line:?}\nfull outline:\n{outline}"
            );
        }

        // Wrapped declarations must render with the real kind, not as
        // `OutlineKind::Export` carrying the entire source as `name`.
        assert!(
            outline.contains("export async function foo()"),
            "export async function foo should render by its signature:\n{outline}"
        );
        assert!(
            outline.contains("class Foo"),
            "export class Foo should render as `class Foo`:\n{outline}"
        );
        assert!(
            outline.contains("class Bar"),
            "export default class Bar should render as `class Bar`:\n{outline}"
        );
    }
}

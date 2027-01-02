//! What a symbol search finds in each language, and how it counts and
//! ranks it.

use std::fmt::Write as _;
use std::path::PathBuf;

use tilth_core::{Lang, Parsed, WalkConfig};

use super::definitions::{find_defs_treesitter, headings_naming};
use super::*;

/// The definitions of bare `name` the tree-sitter walker finds in `code`.
fn ts_defs(
    path: &Path,
    name: &str,
    lang: Lang,
    code: &str,
    file_lines: u32,
    mtime: SystemTime,
) -> Vec<Hit> {
    // The query is split as `search_capped` splits it, so a dotted name
    // such as Elixir's `MyApp.Greeter` takes the path a search takes.
    let (owner, bare) = split_qualified(name);
    let wanted = Wanted {
        query: name,
        name: bare,
        owner,
    };
    let parsed = Parsed::new(code.to_owned(), lang).unwrap();
    find_defs_treesitter(path, wanted, &parsed, file_lines, mtime).matches
}

#[test]
fn rust_definitions_detected() {
    let code = r#"pub fn hello(name: &str) -> String {
    format!("Hello, {}", name)
}

pub struct Foo {
    bar: i32,
}

pub(crate) fn dispatch_tool(tool: &str) -> Result<String, String> {
    match tool {
        "read" => Ok("read".to_string()),
        _ => Err("unknown".to_string()),
    }
}
"#;

    let defs = ts_defs(
        std::path::Path::new("test.rs"),
        "hello",
        tilth_core::Lang::Rust,
        code,
        15,
        SystemTime::now(),
    );
    assert!(!defs.is_empty(), "should find 'hello' definition");
    assert!(defs[0].is_definition());
    assert_eq!(defs[0].range(), LineRange::new(1, 3));

    let defs = ts_defs(
        std::path::Path::new("test.rs"),
        "Foo",
        tilth_core::Lang::Rust,
        code,
        15,
        SystemTime::now(),
    );
    assert!(!defs.is_empty(), "should find 'Foo' definition");

    let defs = ts_defs(
        std::path::Path::new("test.rs"),
        "dispatch_tool",
        tilth_core::Lang::Rust,
        code,
        15,
        SystemTime::now(),
    );
    assert!(!defs.is_empty(), "should find 'dispatch_tool' definition");
}

#[test]
fn typescript_export_const_detected_as_definition() {
    let code = r#"export const UNTAGGED_REQUESTS_SQL = `SELECT foo FROM bar`;

export const anotherConst = 42;

const unexported = "hello";
"#;
    let lines = code.lines().count() as u32;

    let defs = ts_defs(
        std::path::Path::new("test.ts"),
        "UNTAGGED_REQUESTS_SQL",
        tilth_core::Lang::TypeScript,
        code,
        lines,
        SystemTime::now(),
    );
    assert!(
        !defs.is_empty(),
        "should find 'UNTAGGED_REQUESTS_SQL' definition"
    );
    assert!(defs[0].is_definition());
    assert_eq!(defs[0].range(), LineRange::new(1, 1));

    // Non-exported const also detected
    let defs = ts_defs(
        std::path::Path::new("test.ts"),
        "unexported",
        tilth_core::Lang::TypeScript,
        code,
        lines,
        SystemTime::now(),
    );
    assert!(!defs.is_empty(), "should find 'unexported' definition");
    assert!(defs[0].is_definition());
}

/// Helper: search for an Elixir definition by name in a code snippet.
fn elixir_find(code: &str, name: &str) -> Vec<Hit> {
    let lines = code.lines().count() as u32;
    ts_defs(
        std::path::Path::new("test.ex"),
        name,
        tilth_core::Lang::Elixir,
        code,
        lines,
        SystemTime::now(),
    )
}

#[test]
fn elixir_definitions_detected() {
    let code = r#"defmodule MyApp.Greeter do
  @type t :: %{name: String.t()}

  def hello(name) do
    "Hello, #{name}!"
  end

  defp private_helper(x), do: x + 1

  defmacro my_macro(expr) do
    quote do: unquote(expr)
  end
end
"#;
    // Dotted module name
    let defs = elixir_find(code, "MyApp.Greeter");
    assert!(!defs.is_empty(), "should find 'MyApp.Greeter' module def");
    assert!(defs[0].is_definition());

    // Public function (block form with parens)
    assert!(
        !elixir_find(code, "hello").is_empty(),
        "should find 'hello'"
    );

    // Private function (keyword form: `, do:`)
    assert!(
        !elixir_find(code, "private_helper").is_empty(),
        "should find 'private_helper'"
    );

    // Macro
    assert!(
        !elixir_find(code, "my_macro").is_empty(),
        "should find 'my_macro'"
    );
}

#[test]
fn elixir_guard_clause_definitions() {
    let code = r"defmodule Guards do
  def safe_div(a, b) when b != 0 do
    a / b
  end

  defp checked(x) when is_integer(x), do: x

  defguard is_positive(x) when x > 0
end
";
    // Guard clause with `when` — block form
    assert!(
        !elixir_find(code, "safe_div").is_empty(),
        "should find 'safe_div' with guard clause"
    );

    // Guard clause with `when` — keyword form
    assert!(
        !elixir_find(code, "checked").is_empty(),
        "should find 'checked' with guard clause"
    );

    // defguard
    assert!(
        !elixir_find(code, "is_positive").is_empty(),
        "should find 'is_positive' defguard"
    );
}

#[test]
fn elixir_multi_clause_and_no_arg() {
    let code = r#"defmodule Dispatch do
  def handle(:ok), do: :success
  def handle(:error), do: :failure

  def version, do: "1.0"
end
"#;
    // Multi-clause: both clauses should be found
    let defs = elixir_find(code, "handle");
    assert!(
        defs.len() >= 2,
        "should find both 'handle' clauses, got {}: {defs:?}",
        defs.len()
    );

    // No-arg function (bare identifier, no parens)
    assert!(
        !elixir_find(code, "version").is_empty(),
        "should find no-arg 'version'"
    );
}

#[test]
fn elixir_protocol_impl_exception() {
    let code = r"defprotocol Printable do
  @callback format(t) :: String.t()
  def to_string(data)
end

defimpl Printable, for: User do
  def to_string(user), do: user.name
end

defmodule MyError do
  defexception [:message, :code]
end
";
    // Protocol + defimpl: both indexed under the protocol name "Printable"
    let defs = elixir_find(code, "Printable");
    assert!(
        defs.len() >= 2,
        "should find both defprotocol and defimpl for 'Printable', got {}",
        defs.len()
    );

    // defexception
    assert!(
        !elixir_find(code, "defexception").is_empty(),
        "should find 'defexception'"
    );

    // Module containing exception
    assert!(
        !elixir_find(code, "MyError").is_empty(),
        "should find 'MyError' module"
    );
}

#[test]
fn elixir_delegate_and_nested_modules() {
    let code = r"defmodule Outer do
  defdelegate count(list), to: Enum

  defmodule Inner do
    def nested_func, do: :ok
  end
end
";
    // defdelegate
    assert!(
        !elixir_find(code, "count").is_empty(),
        "should find 'count' defdelegate"
    );

    // Nested module
    assert!(
        !elixir_find(code, "Inner").is_empty(),
        "should find nested 'Inner' module"
    );
}

fn md_find(content: &str, query: &str) -> Vec<Hit> {
    let lines = content.lines().count() as u32;
    headings_naming(
        query,
        std::path::Path::new("test.md"),
        content,
        lines,
        SystemTime::now(),
    )
}

#[test]
fn markdown_heading_named_for_query_matches() {
    let content = "# Intro\n\n## parseCitations\n\nProse.\n";
    let defs = md_find(content, "parseCitations");
    assert_eq!(defs.len(), 1);
    assert_eq!(defs[0].line, 3);
    assert!(defs[0].is_definition());
    assert_eq!(defs[0].weight(), 30);
}

#[test]
fn markdown_heading_levels_one_through_six() {
    for level in 1..=6 {
        let hashes = "#".repeat(level);
        let content = format!("{hashes} parseCitations\n");
        assert_eq!(md_find(&content, "parseCitations").len(), 1, "h{level}");
    }
    // h7 is not a heading
    assert!(md_find("####### parseCitations\n", "parseCitations").is_empty());
}

#[test]
fn markdown_heading_without_query_does_not_match() {
    let content = "## Other section\n\n## Another heading\n";
    assert!(md_find(content, "parseCitations").is_empty());
}

#[test]
fn markdown_substring_inside_word_does_not_match() {
    // query "func" must not match "function" — that's the maintainer's
    // word-boundary concern. Same for "factor" inside "refactoring".
    assert!(md_find("## function pointers\n", "func").is_empty());
    assert!(md_find("## refactoring guidelines\n", "factor").is_empty());
    assert!(md_find("## getCitationsBatch\n", "Citations").is_empty());
}

#[test]
fn markdown_whole_word_in_phrase_matches() {
    // Whole-word match anywhere in the heading text is a definition —
    // a heading like `## How parseCitations works` IS naming the symbol.
    let defs = md_find("## How parseCitations works\n", "parseCitations");
    assert_eq!(defs.len(), 1);
}

#[test]
fn markdown_query_with_hyphen_matches() {
    // Tracking-doc identifiers like `GUM-1732` must match. The hyphen
    // is part of the query; word-boundary check applies only at the ends.
    let defs = md_find("## GUM-1732: Cost attribution\n", "GUM-1732");
    assert_eq!(defs.len(), 1);
}

#[test]
fn markdown_code_block_lines_do_not_match() {
    // Fenced code block — line is not an ATX heading, even though
    // the text contains `function parseCitations`.
    let content = "## Real heading\n\n```ts\nfunction parseCitations() {}\n```\n";
    let defs = md_find(content, "parseCitations");
    assert!(defs.is_empty(), "fenced-code mention is not a definition");

    // Indented code block (4+ space indent) — a `## ...` line indented
    // 4 spaces is a code block per CommonMark, not a heading.
    let content = "Intro.\n\n    ## parseCitations\n";
    assert!(
        md_find(content, "parseCitations").is_empty(),
        "4-space-indented `## foo` is a code block, not a heading"
    );
}

#[test]
fn markdown_heading_with_up_to_three_space_indent_matches() {
    // 0-3 space indents are valid ATX headings per CommonMark.
    for indent in 0..=3 {
        let content = format!("{}## parseCitations\n", " ".repeat(indent));
        assert_eq!(
            md_find(&content, "parseCitations").len(),
            1,
            "indent {indent} should be a heading"
        );
    }
}

#[test]
fn markdown_heading_with_trailing_hashes_matches() {
    // ATX allows optional trailing `#`s — strip them before matching.
    assert_eq!(md_find("## parseCitations ##\n", "parseCitations").len(), 1);
    assert_eq!(
        md_find("### parseCitations ###\n", "parseCitations").len(),
        1
    );
}

#[test]
fn markdown_hashes_without_space_are_not_headings() {
    // `##foo` (no space after `#`s) is not a heading.
    assert!(md_find("##parseCitations\n", "parseCitations").is_empty());
}

#[test]
fn markdown_section_span_runs_to_next_same_level_heading() {
    // `## parseCitations` body ends at the next `## ...` (same level).
    // The blank line on line 4 (between body and next heading) is
    // trimmed, so the span ends at line 3.
    let content = "\
## parseCitations

Body line.

## Other section

Unrelated.
";
    let defs = md_find(content, "parseCitations");
    assert_eq!(defs.len(), 1);
    assert_eq!(defs[0].line, 1);
    assert_eq!(defs[0].range(), LineRange::new(1, 3));
}

#[test]
fn markdown_section_span_runs_to_higher_level_heading() {
    // A `## ...` ends a sub-section under `### parseCitations` because
    // the outer heading is higher level (smaller hash count). The blank
    // line preceding `## Outer two` is trimmed.
    let content = "\
## Outer

### parseCitations

Body.

## Outer two
";
    let defs = md_find(content, "parseCitations");
    assert_eq!(defs.len(), 1);
    assert_eq!(defs[0].line, 3);
    assert_eq!(defs[0].range(), LineRange::new(3, 5));
}

#[test]
fn markdown_section_span_skips_deeper_subheadings() {
    // A `### ...` does NOT end the enclosing `## parseCitations`
    // section — only same-or-higher-level headings do.
    let content = "\
## parseCitations

Lead-in.

### Detail

Subprose.

## Next
";
    let defs = md_find(content, "parseCitations");
    assert_eq!(defs.len(), 1);
    assert_eq!(defs[0].line, 1);
    assert_eq!(defs[0].range(), LineRange::new(1, 7));
}

#[test]
fn markdown_section_span_runs_to_eof_when_no_following_heading() {
    let content = "\
## parseCitations

Body to end.
";
    let defs = md_find(content, "parseCitations");
    assert_eq!(defs.len(), 1);
    assert_eq!(defs[0].line, 1);
    // Three content lines; trailing newline does not produce a 4th.
    assert_eq!(defs[0].range(), LineRange::new(1, 3));
}

#[test]
fn markdown_section_span_handles_heading_with_no_body() {
    // Adjacent headings: span is just the heading line itself.
    let content = "\
## parseCitations
## Other
";
    let defs = md_find(content, "parseCitations");
    assert_eq!(defs.len(), 1);
    assert_eq!(defs[0].line, 1);
    assert_eq!(defs[0].range(), LineRange::new(1, 1));
}

#[test]
fn symbol_cap_keeps_low_weight_code_before_markdown_headings() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("definitions.js"),
        "export let fooBar = () => 1;\n",
    )
    .expect("write code");
    let docs = dir.path().join("fooBar.md");
    let sections = "## fooBar option\n\nExplanation.\n\n".repeat(12);
    std::fs::write(&docs, sections).expect("write docs");

    let result = search(
        "fooBar",
        Walk::new(dir.path(), WalkConfig::default()),
        None,
        false,
    )
    .expect("search");
    assert_eq!(result.candidates, 1);
    assert_eq!(result.definitions, 13);
    assert_eq!(result.matches.len(), match_cap(false));
    assert!(result.matches[0].path.ends_with("definitions.js"));
    assert!(result.matches[0].is_definition());
    assert!(result.matches[0].weight() < 60);
    assert!(
        result.matches[1..]
            .iter()
            .all(|m| m.path == docs && m.is_definition())
    );
}

/// What the project's code declares comes before a body in an example or
/// a test, which ranks higher by weight, whatever the query's name. A
/// definition only a test holds still comes before a use of it in the
/// code.
#[test]
fn a_definition_in_an_example_or_a_test_comes_between_the_code_s_and_the_usages() {
    let dir = tempfile::tempdir().expect("tempdir");
    for (file, text) in [
        (
            "src/Namer.java",
            "interface Namer {\n  String inspect();\n  String rename();\n}\n",
        ),
        (
            "src/User.java",
            "class User {\n  void go(Namer n) { n.inspect(); n.rename(); n.helper(); }\n}\n",
        ),
        (
            "examples/Shouter.java",
            "class Shouter {\n  public String inspect() { return null; }\n  public String rename() { return null; }\n}\n",
        ),
        (
            "test/NamerCheck.java",
            "class NamerCheck {\n  public String inspect() { return null; }\n  public String rename() { return null; }\n  void helper() {}\n}\n",
        ),
    ] {
        let path = dir.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).expect("create dir");
        std::fs::write(path, text).expect("write fixture");
    }

    for (query, expected) in [
        (
            "inspect",
            &["Namer.java", "Shouter.java", "NamerCheck.java", "User.java"][..],
        ),
        (
            "rename",
            &["Namer.java", "Shouter.java", "NamerCheck.java", "User.java"],
        ),
        ("helper", &["NamerCheck.java", "User.java"]),
    ] {
        let walk = Walk::new(dir.path(), WalkConfig::default());
        let result = search(query, walk, None, false).expect("search");
        let files: Vec<&str> = result
            .matches
            .iter()
            .map(|m| m.path.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(files, expected, "{query}");
    }
}

/// In Markdown and in a language without a grammar, a line shaped like a
/// definition is a usage.
#[test]
fn only_a_tree_or_a_heading_defines_a_name() {
    let dir = tempfile::tempdir().expect("tempdir");
    let files = [
        ("Dockerfile", "FROM scratch\nfunction parseThing() {\n"),
        ("Makefile", "parseThing: main.o\nvar parseThing = 1\n"),
        ("lib.rs", "fn parseThing() {}\n"),
        ("notes.md", "# parseThing\n\nfunction parseThing() {}\n"),
    ];
    for (name, text) in files {
        std::fs::write(dir.path().join(name), text).expect("write fixture");
    }

    let result = search(
        "parseThing",
        Walk::new(dir.path(), WalkConfig::default()),
        None,
        false,
    )
    .expect("search");
    let hits: Vec<(&str, u32, &str)> = result
        .matches
        .iter()
        .map(|m| {
            let kind = match m.kind {
                HitKind::Definition { .. } => "definition",
                HitKind::Impl { .. } => "impl",
                HitKind::Heading { .. } => "heading",
                HitKind::Usage => "usage",
            };
            (m.path.file_name().unwrap().to_str().unwrap(), m.line, kind)
        })
        .collect();
    assert_eq!(
        hits,
        [
            ("lib.rs", 1, "definition"),
            ("notes.md", 1, "heading"),
            ("Dockerfile", 2, "usage"),
            ("Makefile", 1, "usage"),
            ("Makefile", 2, "usage"),
            ("notes.md", 3, "usage"),
        ]
    );
}

/// The old walkers quit on a shared counter (50 definitions, 30 usages),
/// so the total was however far the threads got: "10 of 48" for a symbol
/// with 685 hits, and a different number on each run. 80 files with one
/// definition and two usages each are well past both thresholds.
#[test]
fn symbol_totals_are_exact_and_identical_across_runs() {
    let dir = tempfile::tempdir().expect("tempdir");
    for i in 0..80 {
        std::fs::write(
            dir.path().join(format!("f{i:02}.rs")),
            format!("pub fn exact_needle_{i}() {{}}\nfn exact_needle() {{}}\nfn user_{i}() {{ exact_needle(); exact_needle(); }}\n"),
        )
        .expect("write");
    }
    let first = search(
        "exact_needle",
        Walk::new(dir.path(), WalkConfig::default()),
        None,
        false,
    )
    .expect("search");
    assert_eq!(first.definitions, 80, "every definition is counted");
    assert_eq!(first.usages, 80, "every usage line is counted");
    assert_eq!(first.total_found, 160);
    assert_eq!(
        first.facet_totals.iter().sum::<usize>(),
        160,
        "facet totals add up to the exact total"
    );
    let shown = |r: &SearchResult| -> Vec<(PathBuf, u32)> {
        r.matches.iter().map(|m| (m.path.clone(), m.line)).collect()
    };
    for _ in 0..4 {
        let again = search(
            "exact_needle",
            Walk::new(dir.path(), WalkConfig::default()),
            None,
            false,
        )
        .expect("search");
        assert_eq!(again.total_found, first.total_found);
        assert_eq!(shown(&again), shown(&first), "same matches every run");
    }
}

/// A C `typedef struct Foo { … } Foo;` on one line is two grammar nodes
/// of one definition, at one line and range: one hit, counted once.
#[test]
fn two_nodes_of_one_definition_are_one_hit() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("a.c"),
        "typedef struct Foo { int a; } Foo;\nint use_it(Foo *f);\n",
    )
    .expect("write");
    let result = search(
        "Foo",
        Walk::new(dir.path(), WalkConfig::default()),
        None,
        false,
    )
    .expect("search");
    let lines: Vec<u32> = result.matches.iter().map(|m| m.line).collect();
    assert_eq!(lines, [1, 2]);
    assert_eq!(
        (result.total_found, result.definitions, result.usages),
        (2, 1, 1)
    );
    assert_eq!(result.facet_totals.iter().sum::<usize>(), 2);
}

/// Search files a usage under `## Tests` by the rule grok and ranking
/// use: `greet.test.ts` is a test though its lines hold no test marker,
/// and a `tests` directory above the scope makes nothing a test.
#[test]
fn search_files_usages_by_the_test_file_rule() {
    let dir = tempfile::tempdir().expect("tempdir");
    let scope = dir.path().join("tests").join("proj");
    std::fs::create_dir_all(scope.join("src")).expect("mkdir");
    for (name, body) in [
        ("greet.ts", "export function greet() {}\n"),
        ("app.ts", "greet();\ngreet();\ngreet();\n"),
        ("greet.test.ts", "greet();\ngreet();\n"),
    ] {
        std::fs::write(scope.join("src").join(name), body).expect("write");
    }
    let found = search(
        "greet",
        Walk::new(&scope, WalkConfig::default()),
        None,
        false,
    )
    .expect("search");
    assert_eq!(
        found.facet_totals[crate::types::FacetKind::Tests as usize],
        2
    );
}

/// The collection bound must be invisible in the result: at the
/// production bound and with no bound, the totals, the facet totals and
/// the matches shown are the same. A bound of one shows it is live.
#[test]
fn collection_bound_does_not_change_the_result() {
    let dir = tempfile::tempdir().expect("tempdir");
    for f in 0..6 {
        // Comment mentions rank below a call, and the call is the last
        // line, so keeping a file's first matches instead of its best
        // would drop it.
        let mut body = String::new();
        if f % 2 == 0 {
            body.push_str("pub fn bound_probe() {}\n");
        }
        for i in 0..13 {
            let _ = writeln!(body, "// bound_probe note {i}");
        }
        body.push_str("fn user() { bound_probe(); }\n");
        let sub = dir.path().join(format!("pkg{f}"));
        std::fs::create_dir(&sub).expect("mkdir");
        std::fs::write(sub.join("lib.rs"), body).expect("write");
    }
    let key = |r: &SearchResult| -> Vec<(PathBuf, u32, bool)> {
        r.matches
            .iter()
            .map(|m| (m.path.clone(), m.line, m.is_definition()))
            .collect()
    };
    let run = |cap| {
        search_capped(
            "bound_probe",
            Walk::new(dir.path(), WalkConfig::default()),
            None,
            10,
            cap,
        )
        .unwrap()
    };
    let bounded = run(10);
    let unbounded = run(usize::MAX);
    assert_eq!(bounded.total_found, 87);
    assert!(
        bounded
            .matches
            .iter()
            .any(|m| m.text.starts_with("fn user()")),
        "a file's best usage is its last line"
    );
    assert_eq!(bounded.total_found, unbounded.total_found);
    assert_eq!(bounded.definitions, 3);
    assert_eq!(key(&bounded), key(&unbounded));
    assert_eq!(
        format!("{:?}", bounded.facet_totals),
        format!("{:?}", unbounded.facet_totals)
    );
    let one = run(1);
    assert_eq!(one.matches.len(), 6, "one match of each file is kept");
    assert_eq!(
        (&one.matches[0].path, one.matches[0].line),
        (&bounded.matches[0].path, bounded.matches[0].line),
        "the best one first"
    );
    assert_eq!(one.total_found, 87, "and the count stays exact");
}

#[test]
fn full_flag_raises_match_cap() {
    let dir = tempfile::tempdir().expect("tempdir");
    let scope = dir.path();

    // Create 15 Rust files each defining WidelyUsedThing.
    for i in 0..15 {
        let path = scope.join(format!("file_{i:02}.rs"));
        std::fs::write(&path, "pub fn WidelyUsedThing() {}\n").expect("write");
    }

    let result_default = search(
        "WidelyUsedThing",
        Walk::new(scope, WalkConfig::default()),
        None,
        false,
    )
    .expect("search default");
    let result_full = search(
        "WidelyUsedThing",
        Walk::new(scope, WalkConfig::default()),
        None,
        true,
    )
    .expect("search full");

    // Default cap is 10 — should not exceed it.
    assert!(
        result_default.matches.len() <= 10,
        "default: expected ≤10 matches, got {}",
        result_default.matches.len()
    );
    // Full cap is 100 — all 15 definitions should be visible.
    assert!(
        result_full.matches.len() > 10,
        "full: expected >10 matches, got {}",
        result_full.matches.len()
    );
    // total_found is measured pre-truncation and should be equal.
    assert_eq!(
        result_default.total_found, result_full.total_found,
        "total_found must be the same regardless of full flag"
    );
}

/// Search the Go declarations fixture end to end and return every match
/// on `line`.
fn go_fixture_matches_on_line(query: &str, line: u32) -> Vec<Hit> {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("main.go"),
        tilth_core::program::fixtures::GO_DECLARATIONS_FIXTURE,
    )
    .expect("write fixture");
    let result = search(
        query,
        Walk::new(dir.path(), WalkConfig::default()),
        None,
        false,
    )
    .expect("search");
    result
        .matches
        .into_iter()
        .filter(|m| m.line == line)
        .collect()
}

#[test]
fn go_type_and_grouped_const_are_definitions() {
    // `type Server struct` (line 9) and `StatusActive` inside the grouped
    // `const ( ... )` block (line 4) are definitions, each ranged to its
    // own spec, with no leftover usage match on the same line.
    for (query, line) in [("Server", 9), ("StatusActive", 4)] {
        let on_line = go_fixture_matches_on_line(query, line);
        assert_eq!(
            on_line.len(),
            1,
            "{query}: expected one match on line {line}, got {on_line:?}"
        );
        let m = &on_line[0];
        assert!(
            m.is_definition(),
            "{query} on line {line} must be a definition"
        );
        assert_eq!(m.range(), LineRange::new(line, line), "{query} range");
    }
}

/// Find Go definitions of `name` in `code` with the tree-sitter walker.
fn go_find(code: &str, name: &str) -> Vec<Hit> {
    ts_defs(
        std::path::Path::new("main.go"),
        name,
        tilth_core::Lang::Go,
        code,
        code.lines().count() as u32,
        SystemTime::now(),
    )
}

#[test]
fn go_package_level_declarations_detected() {
    let code = tilth_core::program::fixtures::GO_DECLARATIONS_FIXTURE;
    for (name, line) in [
        ("StatusInactive", 5),
        ("Version", 7),
        ("GlobalCounter", 8),
        ("NewServer", 10),
    ] {
        let defs = go_find(code, name);
        assert_eq!(
            defs.len(),
            1,
            "{name}: expected one definition, got {defs:?}"
        );
        assert_eq!(defs[0].line, line, "{name} definition line");
    }
}

#[test]
fn go_multi_name_specs_define_every_name() {
    // `var y, z = 1, 2` and `const A, B = 1, 2` bind each name, and a
    // `type ( ... )` group defines each of its types.
    let code = "package p

const A, B = 1, 2

var (
\tx int
\ty, z = 1, 2
)

type (
\tID int
\tAlias = string
)
";
    for (name, line) in [
        ("A", 3),
        ("B", 3),
        ("x", 6),
        ("y", 7),
        ("z", 7),
        ("ID", 11),
        ("Alias", 12),
    ] {
        let defs = go_find(code, name);
        assert_eq!(
            defs.len(),
            1,
            "{name}: expected one definition, got {defs:?}"
        );
        assert_eq!(defs[0].line, line, "{name} definition line");
    }
}

#[test]
fn go_function_local_declarations_are_not_definitions() {
    // Only package-level declarations are definitions. A `var`, `const` or
    // `type` inside a function body is local to that function.
    let code = "package p

func run() {
\tvar local = 1
\tconst limit = 2
\ttype pair struct{}
\t_ = local
}
";
    for name in ["local", "limit", "pair"] {
        assert!(
            go_find(code, name).is_empty(),
            "{name} is function-local and must not be a definition"
        );
    }
    assert_eq!(go_find(code, "run").len(), 1, "run is a definition");
}

/// Search `fixture`, written to `file`, for `query` end to end and return
/// the line of every definition found, sorted. Fails if a definition's
/// name is not the bare query.
fn definition_lines(file: &str, fixture: &str, query: &str) -> Vec<u32> {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join(file), fixture).expect("write fixture");
    let result = search(
        query,
        Walk::new(dir.path(), WalkConfig::default()),
        None,
        false,
    )
    .expect("search");
    let mut lines: Vec<u32> = result
        .matches
        .iter()
        .filter(|m| m.is_definition())
        .inspect(|m| assert_eq!(m.name(), Some(query), "{query} name"))
        .map(|m| m.line)
        .collect();
    lines.sort_unstable();
    lines
}

#[test]
fn c_definitions_are_found_by_their_bare_name() {
    // Each function is a definition on its own line, whatever wraps the
    // name: a plain, pointer, or function-pointer return type. The
    // prototype of `add` (line 9) is not a definition, nor is the forward
    // `struct point;` (line 3) or the bodiless `struct point` return type
    // of `origin` (line 17).
    let fixture = tilth_core::program::fixtures::C_DEFINITIONS_FIXTURE;
    for (query, expected) in [
        ("add", vec![11]),
        ("make", vec![14]),
        ("label", vec![15]),
        ("pick", vec![16]),
        ("origin", vec![17]),
        ("main", vec![18]),
        ("point", vec![4]),
        ("number", vec![5]),
        ("color", vec![6]),
        ("point_t", vec![7]),
        ("compare_fn", vec![8]),
    ] {
        assert_eq!(
            definition_lines("shapes.c", fixture, query),
            expected,
            "{query}: definition lines"
        );
    }
}

#[test]
fn c_function_definition_spans_its_body() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("shapes.c"),
        tilth_core::program::fixtures::C_DEFINITIONS_FIXTURE,
    )
    .expect("write fixture");
    let result = search(
        "add",
        Walk::new(dir.path(), WalkConfig::default()),
        None,
        false,
    )
    .expect("search");
    let def = result
        .matches
        .iter()
        .find(|m| m.is_definition())
        .expect("add has a definition");
    assert_eq!(def.range(), LineRange::new(11, 13));
    assert_eq!(
        def.weight(),
        100,
        "a function ranks as a primary definition"
    );
}

#[test]
fn cpp_definitions_are_found_by_their_bare_name() {
    // In-class methods, out-of-class `Type::name` definitions, functions
    // in nested namespaces, templates and their specialisations, and
    // `extern "C"` functions are definitions under their bare name, and
    // so are members declared in a class without a body (lines 4, 8).
    // The namespace-level prototype (line 14) and the forward
    // `class Forward;` (line 12) are not. A constructor defines its
    // class's name too (lines 4, 10).
    let fixture = tilth_core::program::fixtures::CPP_DEFINITIONS_FIXTURE;
    for (query, expected) in [
        ("ref", vec![1]),
        ("Shape", vec![2, 4, 10]),
        ("area", vec![6]),
        ("sides", vec![8, 11]),
        ("Forward", vec![]),
        ("geo", vec![13]),
        ("helper", vec![15]),
        ("biggest", vec![16, 21]),
        ("Box", vec![17]),
        ("volume", vec![18]),
        ("c_entry", vec![22]),
        ("Size", vec![23]),
        ("Mode", vec![24]),
    ] {
        assert_eq!(
            definition_lines("shapes.cpp", fixture, query),
            expected,
            "{query}: definition lines"
        );
    }
}

#[test]
fn cpp_destructor_and_operator_definitions_keep_their_spelling() {
    // `~Shape` and `operator==` are not words the usage regex can match, so
    // check the definition walker directly.
    let code = tilth_core::program::fixtures::CPP_DEFINITIONS_FIXTURE;
    for (name, line) in [("~Shape", 5), ("operator==", 7)] {
        let defs = ts_defs(
            std::path::Path::new("shapes.cpp"),
            name,
            tilth_core::Lang::Cpp,
            code,
            code.lines().count() as u32,
            SystemTime::now(),
        );
        let lines: Vec<u32> = defs.iter().map(|m| m.line).collect();
        assert_eq!(lines, vec![line], "{name}: definition lines");
    }
}

#[test]
fn csharp_method_in_namespaced_class_is_a_definition() {
    // A namespace adds no nesting of its own, so a method in a class in a
    // namespace is found like a method in a top-level class.
    let code = "namespace App {\n  public class Svc {\n    public void Run() {}\n  }\n}\n";
    assert_eq!(definition_lines("Svc.cs", code, "Svc"), vec![2]);
    assert_eq!(definition_lines("Svc.cs", code, "Run"), vec![3]);
}

/// Assert that each `(query, lines)` pair finds definitions on exactly
/// those lines of `fixture`, written to `file`. An empty list means the
/// query has usages only.
fn assert_definitions(file: &str, fixture: &str, cases: &[(&str, &[u32])]) {
    for (query, expected) in cases {
        assert_eq!(
            definition_lines(file, fixture, query),
            expected.to_vec(),
            "{file}: definition lines of {query}"
        );
    }
}

/// Search `fixture`, written to `file`, and return the range of the one
/// definition of `query`.
fn definition_range(file: &str, fixture: &str, query: &str) -> Option<LineRange> {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join(file), fixture).expect("write fixture");
    let result = search(
        query,
        Walk::new(dir.path(), WalkConfig::default()),
        None,
        false,
    )
    .expect("search");
    let defs: Vec<&Hit> = result
        .matches
        .iter()
        .filter(|m| m.is_definition())
        .collect();
    assert_eq!(
        defs.len(),
        1,
        "{query}: expected one definition, got {defs:?}"
    );
    defs[0].range()
}

#[test]
fn ruby_classes_modules_and_methods_are_definitions() {
    // Instance methods, `def self.` methods, and the classes and modules
    // that hold them, whether a class sits in a module or not.
    let code = "module Shop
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
end

class Plain
  def run
  end
end
";
    assert_definitions(
        "shop.rb",
        code,
        &[
            ("Shop", &[1]),
            ("Store", &[2]),
            ("save", &[3]),
            ("build", &[7]),
            ("Util", &[13]),
            ("slugify", &[14]),
            ("Plain", &[19]),
            ("run", &[20]),
        ],
    );
}

#[test]
fn members_of_wrapped_and_namespaced_types_are_definitions() {
    // `export`, `export default`, decorators and `namespace` wrap a
    // declaration without nesting it, so the members inside are found
    // like the members of a bare top-level class.
    let ts = "export class Exported {
  method() {}
  static make() {}
}
export default class Fallback {
  render() {}
}
namespace Space {
  export function inSpace() {}
}
@Component({})
export class Widget {
  @Input() decorated() {}
}
";
    assert_definitions(
        "app.ts",
        ts,
        &[
            ("Exported", &[1]),
            ("method", &[2]),
            ("make", &[3]),
            ("Fallback", &[5]),
            ("render", &[6]),
            ("Space", &[8]),
            ("inSpace", &[9]),
            ("Widget", &[12]),
            ("decorated", &[13]),
        ],
    );

    let py = "@decorator
def top():
    pass

class Service:
    @property
    def prop(self):
        pass

    @classmethod
    def build(cls):
        pass
";
    assert_definitions(
        "svc.py",
        py,
        &[("top", &[2]), ("prop", &[7]), ("build", &[11])],
    );

    let rs = "mod a {
    mod b {
        mod c {
            pub fn deep() {}
        }
    }
}
";
    assert_definitions("lib.rs", rs, &[("deep", &[4])]);
}

#[test]
fn members_of_nested_types_are_definitions() {
    // A type's body adds no nesting of its own, so a method of a nested
    // class is found like a method of a top-level one.
    let java = "class Outer {
  static class Inner {
    void innerMethod() {}
  }
}
";
    assert_definitions(
        "Outer.java",
        java,
        &[("Inner", &[2]), ("innerMethod", &[3])],
    );

    let py = "class Model:
    class Meta:
        def options(self):
            pass
";
    assert_definitions("model.py", py, &[("Meta", &[2]), ("options", &[3])]);

    let kt = "class Outer {
  companion object {
    fun create() {}
  }
}
";
    assert_definitions("Outer.kt", kt, &[("create", &[3])]);

    let ex = "defmodule Outer do
  defmodule Inner do
    def nested_func, do: :ok
  end
end
";
    assert_definitions("outer.ex", ex, &[("Inner", &[2]), ("nested_func", &[3])]);
}

#[test]
fn a_wrapped_declaration_is_one_definition() {
    // The wrapper (`export`, a decorator) is not a second definition of
    // the name it wraps. The range covers an `export` and the decorators
    // before it, in TypeScript and Python alike.
    let ts = "export function once() {}\n@Component({})\nexport class Widget {\n}\n";
    assert_definitions("app.ts", ts, &[("once", &[1]), ("Widget", &[3])]);
    assert_eq!(
        definition_range("app.ts", ts, "Widget"),
        LineRange::new(2, 4)
    );

    let py = "@decorator\n@other\ndef top():\n    pass\n";
    assert_definitions("svc.py", py, &[("top", &[3])]);
    assert_eq!(definition_range("svc.py", py, "top"), LineRange::new(1, 4));
}

#[test]
fn function_locals_are_not_definitions() {
    // A variable declared in a function body is local to it, however the
    // function is wrapped. The same declaration at file or type scope is
    // a definition.
    let ts = "export function exported() {
  const local = 1;
}
function plain() {
  let other = 2;
}
export const top = () => {
  const inArrow = 3;
};
class K {
  method() {
    const inMethod = 4;
  }
}
";
    assert_definitions(
        "app.ts",
        ts,
        &[
            ("exported", &[1]),
            ("local", &[]),
            ("plain", &[4]),
            ("other", &[]),
            ("top", &[7]),
            ("inArrow", &[]),
            ("inMethod", &[]),
        ],
    );

    let sh = "setup() {\n  local local_var=1\n}\nGLOBAL=2\n";
    assert_definitions("run.sh", sh, &[("local_var", &[]), ("GLOBAL", &[4])]);

    let kt = "val topLevel = 1\nfun f() {\n  val localVal = 2\n}\n";
    assert_definitions("A.kt", kt, &[("topLevel", &[1]), ("localVal", &[])]);

    let rs = "const TOP: i32 = 1;
fn f() {
    const LOCAL: i32 = 2;
}
struct S;
impl S {
    const ASSOC: i32 = 3;
}
";
    assert_definitions(
        "lib.rs",
        rs,
        &[("TOP", &[1]), ("LOCAL", &[]), ("ASSOC", &[7])],
    );

    let cs = "class Money {
  ~Money() { int gone = 1; }
  public static Money operator +(Money a, Money b) { int sum = 1; return a; }
  public static implicit operator int(Money m) { int whole = 1; return 1; }
}
";
    let locals: &[(&str, &[u32])] = &[("gone", &[]), ("sum", &[]), ("whole", &[])];
    assert_definitions("Money.cs", cs, locals);

    let swift = "struct Shelf {\n  subscript(at: Int) -> Int { let slot = at; return slot }\n}\n";
    assert_definitions("a.swift", swift, &[("subscript", &[2]), ("slot", &[])]);
}

#[test]
fn abstract_classes_and_their_members_are_definitions() {
    let code = "abstract class Shape {
  abstract area(): number;
  describe() {}
}
export abstract class Base {}
export default abstract class Fallback {}
";
    for file in ["shape.ts", "shape.tsx"] {
        assert_definitions(
            file,
            code,
            &[
                ("Shape", &[1]),
                ("area", &[2]),
                ("describe", &[3]),
                ("Base", &[5]),
                ("Fallback", &[6]),
            ],
        );
    }
}

#[test]
fn declarations_of_every_language_are_definitions() {
    // One line per declaration kind the 17-language probe found reported
    // as a usage. A member declared without a body (a trait or
    // interface method) is a definition, as Java's and C#'s already are;
    // only C and C++ prototypes, which repeat a definition found
    // elsewhere, are not.
    let rs = "macro_rules! shout { () => {} }
pub union Bits { a: u32 }
pub trait Speak {
    fn required(&self);
}
";
    assert_definitions(
        "lib.rs",
        rs,
        &[("shout", &[1]), ("Bits", &[2]), ("required", &[4])],
    );

    let ts = "interface Api {\n  call(): void;\n}\ndeclare function ambient(): void;\n";
    assert_definitions("api.ts", ts, &[("call", &[2]), ("ambient", &[4])]);

    let go = "package p\n\ntype Reader interface {\n\tRead() error\n}\n";
    assert_definitions("r.go", go, &[("Reader", &[3]), ("Read", &[4])]);

    let java = "record Point(int x) {}\n@interface Marker {}\n";
    assert_definitions("P.java", java, &[("Point", &[1]), ("Marker", &[2])]);

    let scala = "object Registry {\n  val limit = 1\n}\ntrait Plugin {\n  def run(): Unit\n}\n";
    assert_definitions(
        "a.scala",
        scala,
        &[
            ("Registry", &[1]),
            ("limit", &[2]),
            ("Plugin", &[4]),
            ("run", &[5]),
        ],
    );

    let c = "#define LIMIT 10\n#define MAX(a, b) ((a) > (b) ? (a) : (b))\n";
    assert_definitions("m.c", c, &[("LIMIT", &[1]), ("MAX", &[2])]);

    let cs = "namespace Shop {\n  public struct Price {}\n  public record Order(int Id);\n}\n";
    assert_definitions(
        "Shop.cs",
        cs,
        &[("Shop", &[1]), ("Price", &[2]), ("Order", &[3])],
    );

    let swift = "protocol Drawable {\n  func draw()\n}\n";
    assert_definitions("d.swift", swift, &[("Drawable", &[1]), ("draw", &[2])]);

    let kt = "class Account {\n  val balance = 0\n}\n";
    assert_definitions("A.kt", kt, &[("balance", &[2])]);

    let php = "<?php\nclass Config {\n  const VERSION = 1;\n}\n";
    assert_definitions("c.php", php, &[("VERSION", &[3])]);
}

/// Search `fixture`, written to `file`, for `query` and return the line
/// of every definition found, sorted, with the result. Every definition
/// must carry the bare name, whatever qualifies the query.
fn qualified_search(file: &str, fixture: &str, query: &str) -> (Vec<u32>, SearchResult) {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join(file), fixture).expect("write fixture");
    let result = search(
        query,
        Walk::new(dir.path(), WalkConfig::default()),
        None,
        false,
    )
    .expect("search");
    let bare = tilth_core::program::scope::split_qualified(query).1;
    let mut lines: Vec<u32> = result
        .matches
        .iter()
        .filter(|m| m.is_definition())
        .inspect(|m| assert_eq!(m.name(), Some(bare), "{query} name"))
        .map(|m| m.line)
        .collect();
    lines.sort_unstable();
    (lines, result)
}

const RUST_TWO_RUNS: &str = "pub struct A;
pub struct B;

impl A {
    pub fn run(&self) -> u8 {
        1
    }
}

impl B {
    pub fn run(&self) -> u8 {
        2
    }
}

pub fn use_them(a: &A, b: &B) -> u8 {
    a.run() + B::run(b)
}
";

#[test]
fn a_qualified_name_finds_the_definition_its_owner_holds() {
    let cases: &[(&str, &str, &str, &[u32])] = &[
        ("m.rs", RUST_TWO_RUNS, "B::run", &[11]),
        ("m.rs", RUST_TWO_RUNS, "B.run", &[11]),
        ("m.rs", RUST_TWO_RUNS, "crate::m::A::run", &[5]),
        (
            "q.ts",
            "class Target { foo() { return 1; } }\nclass Other { foo() { return 2; } }\n",
            "Other.foo",
            &[2],
        ),
        (
            "ctx.go",
            "package gin\n\ntype Context struct{}\n\nfunc (c *Context) reset() {}\n\n\
             func (r JSON) Render() error { return nil }\n\nfunc (r XML) Render() error { return nil }\n",
            "XML.Render",
            &[9],
        ),
        (
            "ctx.go",
            "package gin\n\ntype Context struct{}\n\nfunc (c *Context) reset() {}\n",
            "Context.reset",
            &[5],
        ),
        (
            "store.py",
            "class Store:\n    def get(self, key):\n        return key\n\n\
             class Cache:\n    @property\n    def get(self):\n        return 1\n",
            "Cache.get",
            &[7],
        ),
        (
            "a.cpp",
            "struct A { int run(); };\nstruct B { int run(); };\n\
             int A::run() { return 1; }\nint B::run() { return 2; }\n",
            "B::run",
            &[2, 4],
        ),
        (
            "shop.ex",
            "defmodule Shop do\n  def run, do: 1\nend\ndefmodule Cart do\n  def run, do: 2\nend\n",
            "Cart.run",
            &[5],
        ),
    ];
    for (file, fixture, query, expected) in cases {
        let (lines, result) = qualified_search(file, fixture, query);
        assert_eq!(lines, expected.to_vec(), "{file}: definitions of {query}");
        assert!(result.other_owners.is_empty(), "{query}: {result:?}");
    }
}

/// The literal text of a qualified name is still a usage of it.
#[test]
fn a_qualified_name_keeps_its_literal_usages() {
    let (lines, result) = qualified_search("m.rs", RUST_TWO_RUNS, "B::run");
    assert_eq!(lines, [11]);
    let usages: Vec<u32> = result
        .matches
        .iter()
        .filter(|m| !m.is_definition())
        .map(|m| m.line)
        .collect();
    assert_eq!(usages, [17]);
}

/// When no definition of the name has the owner asked for, the result
/// says where the name is defined, so the next query can name one.
#[test]
fn a_qualified_name_with_no_such_owner_lists_the_owners_found() {
    let (lines, result) = qualified_search("m.rs", RUST_TWO_RUNS, "Gamma::run");
    assert_eq!(lines, Vec::<u32>::new());
    let found: Vec<(Option<&str>, u32)> = result
        .other_owners
        .iter()
        .map(|o| (o.owner.as_deref(), o.line))
        .collect();
    assert_eq!(found, [(Some("A"), 5), (Some("B"), 11)]);

    // Dotted text that names no definition stays a literal search.
    let py = "import os\n\ndef cache(key):\n    return os.path.join(\"c\", key)\n";
    let (lines, result) = qualified_search("c.py", py, "os.path.join");
    assert_eq!(lines, Vec::<u32>::new());
    assert_eq!(result.other_owners, Vec::new());
    assert_eq!(result.total_found, 1);
}

/// A decorated definition is one match, on the line that names it: the
/// decorators above it are part of its range, and its name line is not
/// a second, usage match.
#[test]
fn a_decorated_definition_is_found_on_its_name_line() {
    let ts = "@Injectable()\nclass Service {\n  @First()\n  method() {\n    return 1;\n  }\n}\n";
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("service.ts"), ts).expect("write");
    let result = search(
        "Service",
        Walk::new(dir.path(), WalkConfig::default()),
        None,
        false,
    )
    .expect("search");
    assert_eq!(result.matches.len(), 1, "{result:?}");
    let m = &result.matches[0];
    assert_eq!(
        (m.line, m.is_definition(), m.range()),
        (2, true, LineRange::new(1, 7))
    );

    let java = "class S {\n  @Override\n  public void run() {}\n}\n";
    assert_definitions("S.java", java, &[("run", &[3])]);
}

/// A return type can stand on a line of its own, with the `*` or the `&` that
/// belongs to it. The name is on the next line, which is no usage of it.
#[test]
fn a_c_function_is_found_on_the_line_of_its_name() {
    let c = "static char *\nfind_name(int x) { return 0; }\n\nint\nplain_name(int x) { return 0; }\n\nstruct till *\n  *\nfar_name(void) { return 0; }\n\nconst int *\ntable[] = { 0 };\n";
    assert_definitions(
        "till.c",
        c,
        &[
            ("find_name", &[2]),
            ("plain_name", &[5]),
            ("far_name", &[9]),
            ("table", &[12]),
        ],
    );
    let cpp = "const std::string&\nDesk::labelOf() const { return label; }\n";
    assert_definitions("desk.cpp", cpp, &[("labelOf", &[2])]);
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("till.c"), c).expect("write");
    let walk = Walk::new(dir.path(), WalkConfig::default());
    let result = search("find_name", walk, None, false).expect("search");
    assert_eq!(result.matches.len(), 1, "{result:?}");
}

#[test]
fn a_generator_function_is_a_definition() {
    let js = "function* generate() {\n  yield 1;\n}\n";
    assert_definitions("g.js", js, &[("generate", &[1])]);
}

#[test]
fn a_header_holding_cpp_is_searched_as_cpp() {
    // `.h` is shared by C and C++. A header with C++ syntax keeps its
    // class templates and in-class methods; a C header keeps its C
    // definitions.
    let cpp = "#pragma once
template <typename T> class Box {
 public:
  T get() { return T(); }
};
namespace geo {
int area() { return 1; }
}
";
    assert_definitions(
        "box.h",
        cpp,
        &[("Box", &[2]), ("get", &[4]), ("geo", &[6]), ("area", &[7])],
    );

    let c = tilth_core::program::fixtures::C_DEFINITIONS_FIXTURE;
    assert_definitions(
        "shapes.h",
        c,
        &[("add", &[11]), ("point", &[4]), ("compare_fn", &[8])],
    );
}

const RUST_RUNNER: &str = "pub struct Runner;

impl Runner {
    pub fn new() -> Self {
        Self::helper();
        Runner
    }

    fn helper() {}

    pub fn run(&self) {
        self.run();
    }
}
";

/// A qualifier that names a module or package, or the type the code is
/// written in, finds the definition by its name (#296 dropped grok's
/// bare-name retry, and these came back "not found").
#[test]
fn a_qualifier_naming_a_module_or_self_finds_the_definition() {
    let cases: &[(&str, &str, &str, &[u32])] = &[
        (
            "gin.go",
            "package gin\n\nfunc New() int { return 1 }\n",
            "gin.New",
            &[3],
        ),
        // The package clause names it, whatever the file is called.
        (
            "recovery.go",
            "package gin\n\nfunc Recovery() {}\n",
            "gin.Recovery",
            &[3],
        ),
        (
            "symbol.rs",
            "pub fn search() {}\n",
            "crate::search::symbol::search",
            &[1],
        ),
        (
            "path.py",
            "def join(a, b):\n    return a\n",
            "os.path.join",
            &[1],
        ),
        ("m.rs", RUST_RUNNER, "Self::new", &[4]),
        ("m.rs", RUST_RUNNER, "self.run", &[11]),
        ("s.ts", "class S {\n  handle() {}\n}\n", "this.handle", &[2]),
        // A free function in a file the qualifier does not name is not
        // the qualified name's definition.
        ("m.rs", "pub fn run() {}\n", "B::run", &[]),
    ];
    for (file, fixture, query, expected) in cases {
        let (lines, _) = qualified_search(file, fixture, query);
        assert_eq!(lines, expected.to_vec(), "{file}: definitions of {query}");
    }

    // A package directory names the modules in it.
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(dir.path().join("utils")).expect("mkdir");
    std::fs::write(
        dir.path().join("utils/__init__.py"),
        "def slug(s):\n    return s\n",
    )
    .expect("write");
    let result = search(
        "utils.slug",
        Walk::new(dir.path(), WalkConfig::default()),
        None,
        false,
    )
    .expect("search");
    assert_eq!(result.definitions, 1, "{result:?}");
}

/// `Self`, `self`, `this` and `cls` stand for the type the call is
/// written in, so they never name a function no type holds.
#[test]
fn a_self_qualifier_skips_free_functions() {
    let cases: &[(&str, &str, &str, &str, &str)] = &[
        (
            "util.py",
            "def run():\n    return 1\n",
            "job.py",
            "class Job:\n    def run(self):\n        return 2\n",
            "self.run",
        ),
        (
            "util.rs",
            "pub fn new() -> u8 {\n    1\n}\n",
            "job.rs",
            "pub struct Job;\n\nimpl Job {\n    pub fn new() -> Self {\n        Job\n    }\n}\n",
            "Self::new",
        ),
    ];
    for (free_file, free, owned_file, owned, query) in cases {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join(free_file), free).expect("write");
        std::fs::write(dir.path().join(owned_file), owned).expect("write");
        let result = search(
            query,
            Walk::new(dir.path(), WalkConfig::default()),
            None,
            false,
        )
        .expect("search");
        let defs: Vec<&Path> = result
            .matches
            .iter()
            .filter(|m| m.is_definition())
            .map(|m| m.path.strip_prefix(dir.path()).expect("in dir"))
            .collect();
        assert_eq!(defs, [Path::new(owned_file)], "{query}: {result:?}");
    }
}

/// A definition whose own name is qualified (an Elixir dotted module, a
/// Ruby `class Admin::User`, a nested TS or C++ namespace) is found by its
/// full name, its last segment, and as the owner of its members.
#[test]
fn a_definition_with_a_qualified_name_is_found_by_it() {
    let ex = "defmodule MyApp.Accounts do\n  def get_user(id), do: id\nend\n";
    let rb = "module Admin\nend\n\nclass Admin::User\n  def save!\n    true\n  end\nend\n";
    let ts = "namespace A.B {\n  export function f() { return 1; }\n}\n";
    let cpp = "namespace a::b {\nint g() { return 1; }\n}\n";
    let cases: &[(&str, &str, &str, &[u32])] = &[
        ("accounts.ex", ex, "MyApp.Accounts", &[1]),
        ("accounts.ex", ex, "MyApp.Accounts.get_user", &[2]),
        ("accounts.ex", ex, "Accounts.get_user", &[2]),
        ("user.rb", rb, "Admin::User", &[4]),
        ("user.rb", rb, "User", &[4]),
        ("user.rb", rb, "User.save!", &[5]),
        ("ns.ts", ts, "A.B", &[1]),
        ("ns.ts", ts, "B.f", &[2]),
        ("ns.cpp", cpp, "a::b", &[1]),
        ("ns.cpp", cpp, "b::g", &[2]),
    ];
    for (file, fixture, query, expected) in cases {
        let (lines, result) = qualified_search(file, fixture, query);
        assert_eq!(lines, expected.to_vec(), "{file}: definitions of {query}");
        assert!(result.other_owners.is_empty(), "{query}: {result:?}");
    }
}

/// A name ending in `!` or `?` is matched as a whole word where it is
/// used: `\b` cannot follow a `!`.
#[test]
fn a_ruby_bang_method_has_usages() {
    let rb = "class User\n  def save!\n    true\n  end\nend\n\nUser.new.save!\n";
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("u.rb"), rb).expect("write");
    let result = search(
        "save!",
        Walk::new(dir.path(), WalkConfig::default()),
        None,
        false,
    )
    .expect("search");
    assert_eq!((result.definitions, result.usages), (1, 1), "{result:?}");
}

/// The decorators or attributes beside a definition are part of its
/// range, so an expanded result shows them (a `FastAPI` route's path is in
/// its decorator). The match stays on the line that names it.
#[test]
fn decorators_beside_a_definition_are_in_its_range() {
    let py = "app = object()\n\n\n@app.get(\"/items\")\n@auth\ndef read_items():\n    return 1\n";
    let ts =
        "class Service {\n  @Get()\n  // route\n  @Auth()\n  handle() {\n    return 1;\n  }\n}\n";
    let rs = "#[test]\n#[ignore]\nfn slow() {}\n";
    for (file, fixture, query, line, range) in [
        ("app.py", py, "read_items", 6, LineRange::new(4, 7)),
        ("svc.ts", ts, "handle", 5, LineRange::new(2, 7)),
        ("t.rs", rs, "slow", 3, LineRange::new(1, 3)),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join(file), fixture).expect("write");
        let result = search(
            query,
            Walk::new(dir.path(), WalkConfig::default()),
            None,
            false,
        )
        .expect("search");
        let def = result
            .matches
            .iter()
            .find(|m| m.is_definition())
            .expect("definition");
        assert_eq!((def.line, def.range()), (line, range), "{file}");
    }
}

#[test]
fn an_export_on_a_line_of_its_own_is_in_the_range() {
    let code = "export default\nfunction load() {}\n";
    let defs = ts_defs(
        Path::new("a.ts"),
        "load",
        Lang::TypeScript,
        code,
        2,
        SystemTime::now(),
    );
    assert_eq!((defs[0].line, defs[0].range()), (2, LineRange::new(1, 2)));
}

/// An `impl` names its trait by a path and with arguments too.
#[test]
fn an_implementation_is_found_by_the_last_name_of_its_trait() {
    let dir = tempfile::tempdir().expect("tempdir");
    let code = "impl Store for A {}\nimpl a::b::Store for B {}\nimpl a::Store<u8> for C {}\nimpl Store::Other for D {}\n";
    std::fs::write(dir.path().join("lib.rs"), code).expect("write fixture");
    let walk = Walk::new(dir.path(), WalkConfig::default());
    let result = search("Store", walk, None, false).expect("search");
    let found = result.matches.iter().filter_map(|hit| match &hit.kind {
        HitKind::Impl { label, .. } => Some((hit.line, label.as_str())),
        _ => None,
    });
    let mut found: Vec<_> = found.collect();
    found.sort_unstable();
    assert_eq!(
        found,
        [
            (1, "impl Store for A"),
            (2, "impl Store for B"),
            (3, "impl Store for C"),
        ]
    );
}

/// Types that build on `Store`, those that only mention it, and the lines of
/// the first.
const IMPLEMENTERS: &[(&str, &str, &[u32])] = &[
    (
        "a.ts",
        "class A implements Store {}\n\
             export class B extends Base implements a.Other, x.Store<Item> {}\n\
             export default class extends Store {}\n\
             const D = class implements Store {};\n\
             class No implements Shelf<Store>, Store.Inner {}\n\
             class Neither { store = new Store(); }\n",
        &[1, 2, 3, 4],
    ),
    ("a.tsx", "class A extends Store<Props> {}\n", &[1]),
    (
        "a.js",
        "class A extends Store {}\n\
             class B extends lib.Store {}\n\
             class No extends mixin(Store) {}\n",
        &[1, 2],
    ),
    (
        "a.java",
        "class A implements Other, Store<Item> {}\n\
             class B extends x.Store {}\n\
             enum C implements Store { ONE }\n\
             record D(int a) implements Store {}\n\
             class No implements Shelf<Store>, Store.Inner {}\n",
        &[1, 2, 3, 4],
    ),
    (
        "a.php",
        "<?php\n\
             class A implements Other, Store {}\n\
             class B extends \\X\\Store {}\n\
             enum C: string implements Store {}\n\
             class No implements Store\\Inner {}\n",
        &[2, 3, 4],
    ),
    (
        "a.kt",
        "class A : Store {}\n\
             object B : Base(1), x.Store<Item> {}\n\
             class C(s: Store) : Other(s), Store by s\n\
             class No(s: Store) : Shelf<Store>(Store()), Other by Store {}\n",
        &[1, 2, 3],
    ),
    (
        "a.cs",
        "class A : Base, Store {}\n\
             struct B : X.Store<Item> {}\n\
             record C(int A) : Store(A);\n\
             class No : Shelf<Store>, Store.Inner {}\n",
        &[1, 2, 3],
    ),
    (
        "a.scala",
        "class A extends Store\n\
             object B extends Base(1) with x.Store[Item] {}\n\
             case class C(a: Int) extends Other, Store\n\
             class No(s: Store) extends Shelf[Store](new Store)\n",
        &[1, 2, 3],
    ),
    (
        "a.swift",
        "class A: Base, Store {}\n\
             struct B: X.Store {}\n\
             extension C: Store {}\n\
             class No: Shelf<Store> {}\n",
        &[1, 2, 3],
    ),
    (
        "a.cpp",
        "class A : public Store {};\n\
             struct B : Base, private x::Store<Item> {};\n\
             class No : public Shelf<Store>, Store::Inner {};\n",
        &[1, 2],
    ),
    (
        "a.py",
        "class A(Store): pass\n\
             class B(Base, x.Store[Item], metaclass=Meta): pass\n\
             class No(Shelf[Store], metaclass=Store): pass\n\
             print(Store)\n",
        &[1, 2],
    ),
    (
        "a.rb",
        "class A < Store\nend\nclass B < X::Store\nend\n\
             class No < Shelf.new(Store)\nend\nclass No2 < Store::Inner\nend\n",
        &[1, 3],
    ),
];

/// A type that names the wanted one among those it builds on implements it,
/// in every language with types that do.
#[test]
fn a_type_that_builds_on_the_wanted_one_implements_it() {
    for (file, code, lines) in IMPLEMENTERS {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join(file), code).expect("write fixture");
        let walk = Walk::new(dir.path(), WalkConfig::default());
        let result = search("Store", walk, None, false).expect("search");
        let found = result.matches.iter();
        let found = found.filter(|hit| matches!(hit.kind, HitKind::Impl { .. }));
        let mut found: Vec<_> = found.map(|hit| hit.line).collect();
        found.sort_unstable();
        assert_eq!(found, *lines, "{file}");
    }
}

/// The grammar ends a `#define` after its newline.
#[test]
fn a_macro_ends_on_its_own_last_line() {
    let c = "#define LIMIT 10\n#define MAX(a, b) \\\n  ((a) > (b) ? (a) : (b))\nint x;\n";
    assert_eq!(definition_range("m.c", c, "LIMIT"), LineRange::new(1, 1));
    assert_eq!(definition_range("m.c", c, "MAX"), LineRange::new(2, 3));
}

/// `a::Store` asks for the trait that `a` holds; the types that implement
/// a trait are an answer to its bare name.
#[test]
fn only_a_bare_query_finds_implementations() {
    let code = "mod a {\n    pub trait Store {}\n}\nuse a::Store;\nimpl Store for u8 {}\n";
    for (query, lines) in [("Store", &[2, 5][..]), ("a::Store", &[2])] {
        let hits = ts_defs(
            Path::new("a.rs"),
            query,
            Lang::Rust,
            code,
            5,
            SystemTime::now(),
        );
        let found: Vec<u32> = hits.iter().map(|hit| hit.line).collect();
        assert_eq!(found, lines, "{query}");
    }
}

/// Python's file root is a `module`, which is also a type kind. The root
/// is not a type: a function inside a method is a local, as it is in
/// TypeScript, and a function inside a top-level function is found.
#[test]
fn python_nesting_counts_from_the_file_root() {
    let py = "def outer():\n    def inner():\n        return 1\n    return inner()\n\n\n\
              class K:\n    def m(self):\n        def deep():\n            return 2\n        return deep()\n";
    let ts = "class K {\n  m() {\n    function deep() { return 2; }\n    return deep();\n  }\n}\n";
    assert_definitions(
        "nest.py",
        py,
        &[("inner", &[2]), ("m", &[8]), ("deep", &[])],
    );
    assert_definitions("nest.ts", ts, &[("m", &[2]), ("deep", &[])]);
}

/// An `if`, `try` or `with` at the top of a file opens no scope: a class
/// in its body keeps its methods, as a top-level class does.
#[test]
fn a_class_under_top_level_control_flow_keeps_its_methods() {
    for (file, fixture, class_line) in [
        (
            "compat.py",
            "import sys\nif sys.version_info >= (3, 8):\n    class Compat:\n        def run(self):\n            return 1\n",
            3,
        ),
        (
            "compat.py",
            "try:\n    class Compat:\n        def run(self):\n            return 1\nexcept ImportError:\n    pass\n",
            2,
        ),
        (
            "compat.py",
            "with open(\"x\"):\n    class Compat:\n        def run(self):\n            return 1\n",
            2,
        ),
        (
            "compat.ts",
            "if (ready) {\n  class Compat {\n    run() {\n      return 1;\n    }\n  }\n}\n",
            2,
        ),
    ] {
        assert_definitions(
            file,
            fixture,
            &[("Compat", &[class_line]), ("run", &[class_line + 1])],
        );
    }
}

/// Every name of a declaration that binds several is a definition.
#[test]
fn each_name_of_a_multi_name_declaration_is_a_definition() {
    let php = "<?php\nconst X = 1, Y = 2;\nclass C {\n  const A = 1, B = 2;\n}\n";
    assert_definitions(
        "c.php",
        php,
        &[("X", &[2]), ("Y", &[2]), ("A", &[4]), ("B", &[4])],
    );
    let js = "const a = 1, b = 2;\nexport let c = 3, d = 4;\n";
    assert_definitions(
        "m.js",
        js,
        &[("a", &[1]), ("b", &[1]), ("c", &[2]), ("d", &[2])],
    );
}

/// Only `local` (or `declare` without `-g`) makes a Bash variable local
/// to its function. A plain assignment in a function sets a global.
#[test]
fn a_bash_assignment_in_a_function_is_a_global_definition() {
    let sh = "setup() {\n  CONFIG=1\n  local tmp=2\n  declare scratch=3\n  declare -g LEVEL=4\n  export MODE=5\n}\n";
    assert_definitions(
        "s.sh",
        sh,
        &[
            ("CONFIG", &[2]),
            ("tmp", &[]),
            ("scratch", &[]),
            ("LEVEL", &[5]),
            ("MODE", &[6]),
        ],
    );

    // `-g` combines with other flags in one word. Flags without it keep
    // the variable local.
    let sh = "setup() {\n  declare -gA MAP=()\n  declare -gx EXPORTED=1\n  typeset -ga LIST=()\n  declare -rg FIXED=1\n  declare -A table=()\n  local -r frozen=1\n}\n";
    assert_definitions(
        "s.sh",
        sh,
        &[
            ("MAP", &[2]),
            ("EXPORTED", &[3]),
            ("LIST", &[4]),
            ("FIXED", &[5]),
            ("table", &[]),
            ("frozen", &[]),
        ],
    );
}

/// A field of a class or struct is a definition, in every language that
/// declares one in the type's body. Each name of a declaration that
/// binds several is one.
#[test]
fn class_and_struct_fields_are_definitions() {
    let ts = "export class Cart {\n  maxItems: number = 10;\n  private readonly owner = \"x\";\n  declare tag: string;\n  total() { return this.maxItems; }\n}\nabstract class Base {\n  abstract size: number;\n}\n";
    for file in ["cart.ts", "cart.tsx"] {
        assert_definitions(
            file,
            ts,
            &[
                ("maxItems", &[2]),
                ("owner", &[3]),
                ("tag", &[4]),
                ("size", &[8]),
            ],
        );
    }

    let js = "class Cart {\n  maxItems = 10;\n  static count = 0;\n}\n";
    assert_definitions("cart.js", js, &[("maxItems", &[2]), ("count", &[3])]);

    let java = "public class B {\n    private int retryLimit = 3;\n    static final String PREFIX = \"x\";\n    int a, b;\n    int use() { return retryLimit; }\n}\nenum Color {\n    RED;\n    private final int code = 1;\n}\n";
    assert_definitions(
        "B.java",
        java,
        &[
            ("retryLimit", &[2]),
            ("PREFIX", &[3]),
            ("a", &[4]),
            ("b", &[4]),
            ("code", &[9]),
        ],
    );

    // Before, a Rust struct field answered `[usage in struct Config]`.
    // Building a struct names its fields without declaring them.
    let rs = "pub struct Config {\n    pub max_depth: usize,\n}\nfn main() {\n    let c = Config { max_depth: 1 };\n}\n";
    assert_definitions("lib.rs", rs, &[("max_depth", &[2])]);

    let go = "package p\n\ntype Config struct {\n\tMaxDepth int\n\tA, B string\n\tsync.Mutex\n}\n";
    assert_definitions(
        "c.go",
        go,
        &[("MaxDepth", &[4]), ("A", &[5]), ("B", &[5]), ("Mutex", &[])],
    );

    let c = "struct point { int x; int y, z; int *p; int arr[3]; void (*cb)(int); };\n";
    assert_definitions(
        "p.c",
        c,
        &[
            ("x", &[1]),
            ("y", &[1]),
            ("z", &[1]),
            ("p", &[1]),
            ("arr", &[1]),
            ("cb", &[1]),
        ],
    );

    let cpp = "class X {\npublic:\n  static constexpr int N = 5;\n  int count, other;\n};\n";
    assert_definitions(
        "x.hpp",
        cpp,
        &[("N", &[3]), ("count", &[4]), ("other", &[4])],
    );

    let php = "<?php\nclass Shop {\n    private $retryLimit = 3;\n    public int $count;\n}\n";
    assert_definitions("s.php", php, &[("retryLimit", &[3]), ("count", &[4])]);
}

#[test]
fn a_file_of_each_name_its_language_gives_has_its_definitions() {
    for (file, text) in [
        ("a.mjs", "export function run() {}\n"),
        ("a.cjs", "function run() {}\n"),
        ("a.mts", "export function run(): void {}\n"),
        ("a.cts", "export function run(): void {}\n"),
    ] {
        assert_definitions(file, text, &[("run", &[1])]);
    }
}

/// A member a type declares without a body or a value is a definition:
/// a TypeScript interface or object-type property, a Java interface
/// constant, a Swift protocol property, and a C++ member function
/// declared in its class. A C++ `friend` names a function that is no
/// member, so it is not one.
#[test]
fn members_declared_in_a_type_are_definitions() {
    let ts = "interface Opts {\n  timeout: number;\n  retry?: number;\n}\ntype Shape = { width: number };\nfunction f(o: { inline: number }) { return o.inline; }\n";
    assert_definitions(
        "opts.ts",
        ts,
        &[
            ("timeout", &[2]),
            ("retry", &[3]),
            ("width", &[5]),
            ("inline", &[]),
        ],
    );

    let java = "interface Limits {\n    int MAX = 5;\n}\n";
    assert_definitions("Limits.java", java, &[("MAX", &[2])]);

    let swift = "protocol Sized {\n    var size: Int { get }\n}\n";
    assert_definitions("s.swift", swift, &[("size", &[2])]);

    let cpp = "class X {\npublic:\n  X(int a);\n  ~X();\n  int\n  my_func(int a,\n          int b);\n  virtual void run() = 0;\n  bool operator==(const X&) const;\n  template <typename T> void tmpl(T t);\n  friend void pal(X&);\n};\nint add(int a, int b);\n";
    assert_definitions(
        "x.hpp",
        cpp,
        &[
            ("X", &[1, 3]),
            ("~X", &[4]),
            ("my_func", &[6]),
            ("run", &[8]),
            ("operator==", &[9]),
            ("tmpl", &[10]),
            ("pal", &[]),
            ("add", &[]),
        ],
    );
}

/// The Swift grammar keeps the type a function returns, and the one a
/// `typealias` stands for, in the field of the name.
#[test]
fn the_type_beside_a_swift_name_is_no_definition() {
    let swift = "func open() -> Till { Till() }\ntypealias Money = Coin\nlet left = 1, right = 2\n";
    assert_definitions(
        "a.swift",
        swift,
        &[
            ("open", &[1]),
            ("Till", &[]),
            ("Coin", &[]),
            ("left", &[3]),
            ("right", &[3]),
        ],
    );
}

/// A Python or Ruby name bound by assignment at module or class level
/// is a definition, at its first binding in that scope. A local, an
/// attribute, a destructuring target and a later rebinding are not (an
/// import binds a name too, so `ujson = None` after it rebinds), nor
/// is a member of a class inside a function, whose methods are locals
/// too.
#[test]
fn module_and_class_level_assignments_are_definitions() {
    let py = "MAX = 1
MAX = 2
a, b = 1, 2
x: int
y = z = 3
def f(): pass
f = wrap(f)
class C:
    attr: int = 0
    def m(self):
        self.k = 1
        g = 2
def outer():
    class Inner:
        field = 1
    loc = 3
if True:
    COND = 1
try:
    import ujson
except ImportError:
    ujson = None
from os import path as p
p = None
";
    assert_definitions(
        "conf.py",
        py,
        &[
            ("MAX", &[1]),
            ("a", &[3]),
            ("b", &[3]),
            ("x", &[4]),
            ("y", &[5]),
            ("z", &[5]),
            ("f", &[6]),
            ("attr", &[9]),
            ("k", &[]),
            ("g", &[]),
            ("field", &[]),
            ("loc", &[]),
            ("COND", &[18]),
            ("ujson", &[]),
            ("p", &[]),
        ],
    );

    let rb = "LIMIT = 10
LIMIT = 11
top_local = 1
module Shop
  RATE = 3
  @@count = 0
  Foo::BAR = 2
  local_in_mod = 1
  class Cart
    MAX = 4
    def go
      tmp = LIMIT
    end
  end
end
";
    assert_definitions(
        "shop.rb",
        rb,
        &[
            ("LIMIT", &[1]),
            ("top_local", &[]),
            ("RATE", &[5]),
            ("count", &[]),
            ("BAR", &[]),
            ("local_in_mod", &[]),
            ("MAX", &[10]),
            ("tmp", &[]),
        ],
    );
}

/// A field or constant ranks below a function or type of the same
/// name, as a bodiless member ranks below the body that defines it.
#[test]
fn a_field_ranks_below_a_function_of_the_same_name() {
    let weight = |file: &str, fixture: &str, query: &str, line: u32| {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join(file), fixture).expect("write fixture");
        let result = search(
            query,
            Walk::new(dir.path(), WalkConfig::default()),
            None,
            false,
        )
        .expect("search");
        result
            .matches
            .iter()
            .find(|m| m.is_definition() && m.line == line)
            .map(Hit::weight)
    };
    let ts = "class A {\n  limit = 1;\n}\nfunction limit() {}\n";
    let field = weight("a.ts", ts, "limit", 2).expect("field");
    let function = weight("a.ts", ts, "limit", 4).expect("function");
    assert!(field < function, "field {field}, function {function}");

    let py = "limit = 1\nclass K:\n    def limit(self): pass\n";
    let constant = weight("a.py", py, "limit", 1).expect("constant");
    let method = weight("a.py", py, "limit", 3).expect("method");
    assert!(constant < method, "constant {constant}, method {method}");

    let cpp = "class X {\n  int run();\n  int limit;\n};\nint X::run() { return 0; }\n";
    let declared = weight("x.hpp", cpp, "run", 2).expect("declaration");
    let defined = weight("x.hpp", cpp, "run", 5).expect("definition");
    let field = weight("x.hpp", cpp, "limit", 3).expect("field");
    assert!(declared < defined, "declared {declared}, defined {defined}");
    assert!(field < defined, "field {field}, defined {defined}");
}

/// The matches of `query` under `dir`, as `(file, line, definition?)`.
fn symbol_hits(dir: &Path, query: &str) -> Vec<(String, u32, bool)> {
    let result = search(query, Walk::new(dir, WalkConfig::default()), None, false).unwrap();
    let mut hits: Vec<_> = result
        .matches
        .iter()
        .map(|m| {
            let name = m.path.file_name().unwrap().to_str().unwrap().to_owned();
            (name, m.line, m.is_definition())
        })
        .collect();
    hits.sort();
    assert_eq!(result.total_found, hits.len());
    hits
}

/// A byte that is not UTF-8 reads as U+FFFD and costs nothing else: the
/// usage scan reads past a matched line that holds one, and the
/// definition pass still runs over a file that holds one.
#[test]
fn a_file_that_is_not_utf8_keeps_its_definitions_and_usages() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("latin1.txt"),
        b"needle_delta caf\xe9\nneedle_delta two\nneedle_delta three\n",
    )
    .unwrap();
    std::fs::write(
        d.path().join("latin1.c"),
        b"/* caf\xe9 */\nint needle_delta(void) { return 0; }\nint y = needle_delta();\nint z = needle_delta();\n",
    )
    .unwrap();
    let hit = |file: &str, line, def| (file.to_string(), line, def);
    assert_eq!(
        symbol_hits(d.path(), "needle_delta"),
        [
            hit("latin1.c", 2, true),
            hit("latin1.c", 3, false),
            hit("latin1.c", 4, false),
            hit("latin1.txt", 1, false),
            hit("latin1.txt", 2, false),
            hit("latin1.txt", 3, false),
        ]
    );
}

/// A function declared inside a top-level JavaScript IIFE wrapper is a
/// definition, not buried below the nesting cap (#757).
#[test]
fn a_function_inside_a_js_wrapper_is_a_definition() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("a.js"),
        "(function () {\n  function wireEvents() { return 1; }\n  wireEvents();\n})();\n",
    )
    .unwrap();
    assert_eq!(
        symbol_hits(d.path(), "wireEvents"),
        [
            ("a.js".to_string(), 2, true),
            ("a.js".to_string(), 3, false)
        ]
    );
}

/// A qualified query for a C++ operator finds its definition (#757).
#[test]
fn a_qualified_cpp_operator_is_a_definition() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("money.cpp"),
        "struct Money {};\nbool Money::operator==(const Money& o) const { return true; }\n",
    )
    .unwrap();
    assert_eq!(
        symbol_hits(d.path(), "Money::operator=="),
        [("money.cpp".to_string(), 2, true)]
    );
}

/// A file is binary when a NUL byte falls in its first 512 bytes, the
/// rule a read uses, and a binary file has no definitions and no usages.
#[test]
fn a_binary_file_has_no_definitions_or_usages() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("blob.c"),
        b"int needle_delta(void) { return 0; }\n\0\nint y = needle_delta();\n",
    )
    .unwrap();
    assert_eq!(symbol_hits(d.path(), "needle_delta"), []);
}

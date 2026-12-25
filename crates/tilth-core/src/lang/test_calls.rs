//! The suites and cases of a test file whose tests are calls, as most
//! languages write them.

use tree_sitter::Node;

use crate::lines::lines_of;
use crate::types::{TestEntry, TestKind};

/// The suites and cases of a language whose tests are calls that name them:
/// `describe`, `context`, `it`, `test` and `specify`.
pub(crate) fn called_tests(root: Node, text: &str) -> Vec<TestEntry> {
    let mut entries = Vec::new();
    push_tests(root, text, 0, &mut entries);
    entries
}

/// Push the entry `node` is, if it is one, and those in it. What a suite
/// holds is one level deeper.
fn push_tests(node: Node, text: &str, depth: u8, entries: &mut Vec<TestEntry>) {
    // Where a block follows the parentheses, as in Kotlin and Scala, the call
    // that names the test is the callee of the one that has the block.
    let callee = node.child(0).filter(|_| is_call(node));
    let inner = callee.and_then(|callee| test_call(callee, text));
    let named_by_callee = inner.is_some();
    let mut depth_inside = depth;
    if let Some((callee, name)) = inner.or_else(|| test_call(node, text)) {
        let kind = match callee {
            "describe" | "context" | "RSpec.describe" => TestKind::Suite,
            _ => TestKind::Case,
        };
        if kind == TestKind::Suite {
            depth_inside = depth.saturating_add(1);
        }
        let lines = lines_of(node);
        entries.push(TestEntry {
            name,
            callee: callee.to_owned(),
            kind,
            start_line: lines.first(),
            end_line: lines.last(),
            depth,
        });
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if !(named_by_callee && Some(child) == callee) {
            push_tests(child, text, depth_inside, entries);
        }
    }
}

fn is_call(node: Node) -> bool {
    matches!(
        node.kind(),
        "call_expression" | "function_call_expression" | "call"
    )
}

/// What the call `node` names a suite or a case with: the function, and the
/// title that is its first argument, without its quotes. The title is a
/// string, or in Ruby the class a suite is about.
fn test_call<'a>(node: Node, text: &'a str) -> Option<(&'a str, String)> {
    if !is_call(node) {
        return None;
    }
    let arguments = child_of(node, &["call_suffix"]).unwrap_or(node);
    let arguments = child_of(arguments, &["arguments", "value_arguments"]).or_else(|| {
        // Of the calls with an `argument_list`, only Ruby's have a block.
        child_of(node, &["do_block", "block"])?;
        child_of(node, &["argument_list"])
    })?;
    let callee = text[node.start_byte()..arguments.start_byte()].trim_end();
    if !matches!(
        callee,
        "describe" | "it" | "test" | "context" | "specify" | "RSpec.describe"
    ) {
        return None;
    }
    let first = arguments.named_child(0)?;
    let title = match first.kind() {
        "argument" | "value_argument" => first.named_child(0)?,
        _ => first,
    };
    let kind = title.kind();
    if !(kind.contains("string") || matches!(kind, "constant" | "scope_resolution")) {
        return None;
    }
    let title = text[title.byte_range()].lines().next()?;
    let quote = title
        .chars()
        .next()
        .filter(|c| matches!(c, '"' | '\'' | '`'));
    let title = quote.map_or(title, |quote| title.trim_matches(quote));
    Some((callee, title.to_owned()))
}

/// The first child of `node` of one of `kinds`.
fn child_of<'t>(node: Node<'t>, kinds: &[&str]) -> Option<Node<'t>> {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .find(|child| kinds.contains(&child.kind()))
}

#[cfg(test)]
mod tests {
    use crate::lines::LineRange;
    use crate::parsed::parse;
    use crate::test_structure::test_entries;
    use crate::types::{Lang, TestKind};

    /// The title, the kind, the lines and the depth of each test in `source`.
    fn tests(source: &str, lang: Lang) -> Vec<(String, TestKind, LineRange, u8)> {
        let entries = test_entries(&parse(source, lang));
        let places = entries
            .iter()
            .map(|e| (e.name.clone(), e.kind, e.lines(), e.depth));
        places.collect()
    }

    /// A suite of one case, written as each language writes a call that
    /// takes a function or a block.
    #[test]
    fn a_suite_and_its_case_are_found_in_every_language_that_calls_them() {
        let javascript =
            "describe('till', () => {\n  it(\"opens\", () => {\n    run();\n  });\n});\n";
        let braces = "describe(\"till\") {\n  it(\"opens\") {\n    run()\n  }\n}\n";
        let in_class = format!("class TillSpec {{\n{braces}}}\n");
        let in_function = format!("fun spec() {{\n{braces}}}\n");
        let ruby = "describe 'till' do\n  it \"opens\" do\n    run\n  end\nend\n";
        let elixir = "describe \"till\" do\n  test \"opens\" do\n    run()\n  end\nend\n";
        let php = "<?php\ndescribe('till', function () {\n  it('opens', function () {\n    run();\n  });\n});\n";
        for (lang, source, first) in [
            (Lang::JavaScript, javascript, 1),
            (Lang::TypeScript, javascript, 1),
            (Lang::Tsx, javascript, 1),
            (Lang::Kotlin, &in_function, 2),
            (Lang::Scala, &in_class, 2),
            (Lang::Swift, braces, 1),
            (Lang::Ruby, ruby, 1),
            (Lang::Elixir, elixir, 1),
            (Lang::Php, php, 2),
        ] {
            let lines = |first, last| LineRange::new(first, last).unwrap();
            let suite = lines(first, first + 4);
            let suite = ("till".to_owned(), TestKind::Suite, suite, 0);
            let case = lines(first + 1, first + 3);
            let case = ("opens".to_owned(), TestKind::Case, case, 1);
            let expected = [suite, case];
            assert_eq!(tests(source, lang), expected, "{lang:?}");
        }
    }

    /// Ruby names a suite by the class it is about too, and a case may go
    /// without a title.
    #[test]
    fn a_ruby_suite_is_named_by_its_class() {
        let source = "RSpec.describe Shop::Till do\n  it { is_expected.to be_open }\nend\n";
        let lines = LineRange::new(1, 3).unwrap();
        let expected = [("Shop::Till".to_owned(), TestKind::Suite, lines, 0)];
        assert_eq!(tests(source, Lang::Ruby), expected);
    }

    /// A method of the same name and a call that runs something are no tests.
    #[test]
    fn a_call_that_names_no_test_is_none() {
        for (lang, source) in [
            (Lang::JavaScript, "/a/.test('a');\nit(1);\nrun(it, 'a');\n"),
            (
                Lang::Python,
                "def test(name):\n    run(name)\n\ntest(\"a\")\n",
            ),
            (Lang::Ruby, "test 'a'\n"),
            (Lang::C, "int main(void) { test(\"a\"); }\n"),
        ] {
            assert_eq!(tests(source, lang), [], "{lang:?}");
        }
    }

    #[test]
    fn a_title_keeps_the_quotes_inside_its_own() {
        let source = "it('takes \"a\"', () => {});\n";
        assert_eq!(tests(source, Lang::JavaScript)[0].0, "takes \"a\"");
    }
}

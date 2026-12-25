//! The names in a file that stand where its language writes what is called,
//! found by the language's query: read by the search for callers and by the
//! one for callees.

use streaming_iterator::StreamingIterator;
use tree_sitter::{Node, Point, QueryCursor};

use crate::lang::outline_language;
use crate::lang::table::spec;
use crate::lang::treesitter::compiled_query;
use crate::lines::{LineRange, line_of};
use crate::parsed::Parsed;

/// Gives `each` every such name of `parsed`, on `lines` of it or on all, with
/// its node. Where the query matches more than a call, `LangSpec::is_call`
/// tells them apart; it is not free (Ruby's walks back through the scope), so
/// `each` asks it last.
pub(super) fn each_callee<'t>(
    parsed: &'t Parsed,
    lines: Option<LineRange>,
    mut each: impl FnMut(Node<'t>, &'t str),
) {
    let grammar = outline_language(parsed.lang());
    let query = grammar.zip(spec(parsed.lang()).callee_query);
    let Some(query) = query.and_then(|(grammar, query)| compiled_query(&grammar, query)) else {
        return;
    };
    let mut cursor = QueryCursor::new();
    if let Some(lines) = lines {
        let row = |line: u32| Point::new(line.saturating_sub(1) as usize, 0);
        cursor.set_point_range(row(lines.first())..row(lines.last() + 1));
    }
    let callee = query.capture_index_for_name("callee");
    let text = parsed.text();
    let mut matches = cursor.matches(query, parsed.root(), text.as_bytes());
    while let Some(found) = matches.next() {
        let callees = found.captures().iter().filter(|c| Some(c.index) == callee);
        for node in callees.map(|capture| capture.node) {
            if lines.is_none_or(|lines| lines.holds(line_of(node))) {
                each(node, &text[node.byte_range()]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Lang;

    /// tree-sitter parses a macro invocation's arguments as a `token_tree` of
    /// raw tokens, so a call inside `write!(..)` has no `call_expression` node
    /// for the other patterns to match. Compiling the query here is not
    /// redundant: `compiled_query` swallows a compile error with `.ok()?`,
    /// which would silently disable callers and callees for Rust rather than
    /// fail.
    #[test]
    fn rust_callee_query_finds_calls_in_macro_arguments() {
        let lang: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        let query_str = spec(Lang::Rust).callee_query.unwrap();
        let query =
            tree_sitter::Query::new(&lang, query_str).expect("rust callee query should compile");
        let callee_idx = query.capture_index_for_name("callee").unwrap();

        let src =
            "fn f(out: &mut String, p: &P) { let _ = write!(out, \"{}\", Capped(&p.query)); }";
        let parsed = Parsed::new(src.to_owned(), Lang::Rust).unwrap();

        let mut cursor = tree_sitter::QueryCursor::new();
        let mut matches = cursor.matches(&query, parsed.root(), src.as_bytes());
        let mut names: Vec<&str> = Vec::new();
        while let Some(m) = matches.next() {
            for cap in m.captures() {
                if cap.index == callee_idx {
                    names.push(cap.node.utf8_text(src.as_bytes()).unwrap());
                }
            }
        }

        assert!(
            names.contains(&"Capped"),
            "call inside a macro argument not captured: {names:?}"
        );
    }

    #[test]
    fn kotlin_callee_query_compiles() {
        let lang: tree_sitter::Language = tree_sitter_kotlin_ng::LANGUAGE.into();
        let query_str = spec(Lang::Kotlin).callee_query.unwrap();
        tree_sitter::Query::new(&lang, query_str).expect("kotlin callee query should compile");
    }

    #[test]
    fn elixir_callee_query_compiles() {
        let lang: tree_sitter::Language = tree_sitter_elixir::LANGUAGE.into();
        let query_str = spec(Lang::Elixir).callee_query.unwrap();
        tree_sitter::Query::new(&lang, query_str).expect("elixir callee query should compile");
    }

    #[test]
    fn bash_callee_query_compiles() {
        let lang: tree_sitter::Language = tree_sitter_bash::LANGUAGE.into();
        let query_str = spec(Lang::Bash).callee_query.unwrap();
        tree_sitter::Query::new(&lang, query_str).expect("bash callee query should compile");
    }
}

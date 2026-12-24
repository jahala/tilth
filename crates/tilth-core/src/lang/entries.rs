//! What an outline says of a definition besides its name, read from the
//! definition's node and the lines of its file: its signature and its doc
//! comment, as most languages write them.

use crate::types::{truncate_str, OutlineKind};

/// The signature of the entry of `kind` that `node` is. Only functions and
/// properties have one.
pub(crate) fn signature_of(
    node: tree_sitter::Node,
    kind: OutlineKind,
    lines: &[&str],
) -> Option<String> {
    match kind {
        OutlineKind::Function => Some(extract_signature(node, lines)),
        OutlineKind::Property => Some(first_line_signature(node, lines)),
        _ => None,
    }
}

/// A function's signature: its name, parameters and return type, on one
/// line. A signature written across lines reads from its first line to
/// where its body starts, each line trimmed and joined, without its
/// comments.
fn extract_signature(node: tree_sitter::Node, lines: &[&str]) -> String {
    let header = header_lines(node, lines);
    if header.len() > 1 {
        return elide_middle(&join_signature_lines(&header));
    }
    first_line_signature(node, lines)
}

/// Longest signature an outline prints whole. A one-line signature past it
/// is cut at its end; a joined one loses its middle and keeps its end,
/// which holds the return type. fastapi's `APIRouter.get` header runs to
/// 14,000 characters of documented parameters.
pub(crate) const MAX_SIGNATURE: usize = 120;

/// `signature` with its middle replaced by `…` when it is longer than
/// `MAX_SIGNATURE`: three quarters of the room for its start, the rest for
/// its end.
pub(crate) fn elide_middle(signature: &str) -> String {
    if signature.len() <= MAX_SIGNATURE {
        return signature.to_string();
    }
    let head = signature.floor_char_boundary(MAX_SIGNATURE * 3 / 4);
    let tail = signature.ceil_char_boundary(signature.len() - MAX_SIGNATURE / 4);
    format!(
        "{} … {}",
        signature[..head].trim_end(),
        signature[tail..].trim_start()
    )
}

/// The non-blank lines of a function's header, trimmed and without its
/// comments: from the line it starts on to where its body starts, or to
/// its end when it has no body (an abstract or interface method). Empty
/// when the header fits on its first line.
fn header_lines(node: tree_sitter::Node, lines: &[&str]) -> Vec<String> {
    let start_row = node.start_position().row;
    let body = function_body(node);
    let end = match body {
        Some(body) => body.start_position(),
        // An Elixir `def f(x), do: …` is a call whose keyword body is
        // read by `first_line_signature`.
        None if node.kind() == "call" => return Vec::new(),
        None => node.end_position(),
    };
    if end.row == start_row {
        return Vec::new();
    }
    let mut comments = Vec::new();
    header_comments(node, body, &mut comments);
    let mut out = Vec::new();
    let last = end.row.min(lines.len().saturating_sub(1));
    for (row, &line) in lines.iter().enumerate().take(last + 1).skip(start_row) {
        let to = if row == end.row {
            end.column.min(line.len())
        } else {
            line.len()
        };
        let mut text = String::new();
        let mut from = 0;
        for comment in &comments {
            let (c_start, c_end) = (comment.start_position(), comment.end_position());
            if row < c_start.row || row > c_end.row {
                continue;
            }
            let cut_from = if row == c_start.row {
                c_start.column
            } else {
                0
            };
            let cut_to = if row == c_end.row {
                c_end.column
            } else {
                line.len()
            };
            text.push_str(line.get(from..cut_from.min(to)).unwrap_or(""));
            from = cut_to.max(from);
        }
        text.push_str(line.get(from.min(to)..to).unwrap_or(""));
        let text = text.trim();
        if !text.is_empty() {
            out.push(text.to_string());
        }
    }
    out
}

/// The comment nodes inside a function's header, in source order: every
/// descendant of `node` outside `body` whose kind is a comment.
fn header_comments<'t>(
    node: tree_sitter::Node<'t>,
    body: Option<tree_sitter::Node<'t>>,
    out: &mut Vec<tree_sitter::Node<'t>>,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if Some(child) == body {
            continue;
        }
        if child.kind().contains("comment") {
            out.push(child);
        } else {
            header_comments(child, body, out);
        }
    }
}

/// The node a function's body starts at: its `body` field, or the child
/// that holds the body in grammars without one (Kotlin's `function_body`,
/// Elixir's `do_block`, the first rule of Rust's `macro_rules!`). An
/// assignment has the body of the function it sets.
fn function_body(node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let mut node = node;
    while let Some(value) = node.child_by_field_name("right") {
        node = value;
    }
    if let Some(body) = node.child_by_field_name("body") {
        return Some(body);
    }
    let mut cursor = node.walk();
    let found = node
        .named_children(&mut cursor)
        .find(|c| matches!(c.kind(), "function_body" | "do_block" | "macro_rule"));
    found
}

/// Header lines joined into one: no space inside brackets, and the
/// trailing comma a formatter puts before a closing bracket dropped, so a
/// signature reads the same however it is wrapped. A trailing `{`, the
/// Python `:` and a Rust `where` clause's last comma go too.
fn join_signature_lines(header: &[String]) -> String {
    let mut out = String::new();
    for part in header {
        let closes = part.starts_with([')', ']', '>', '}']);
        if closes && out.ends_with(',') {
            out.pop();
        }
        let opens = out.ends_with(['(', '[', '<', '{']);
        if !out.is_empty() && !closes && !opens {
            out.push(' ');
        }
        out.push_str(part);
    }
    let trimmed = out
        .trim_end()
        .trim_end_matches(';')
        .trim_end_matches('{')
        .trim_end();
    let trimmed = trimmed.strip_suffix(':').unwrap_or(trimmed);
    trimmed.trim_end().trim_end_matches(',').to_string()
}

/// The signature read off the node's first line alone.
fn first_line_signature(node: tree_sitter::Node, lines: &[&str]) -> String {
    let start_row = node.start_position().row;
    if start_row < lines.len() {
        let line = lines[start_row].trim();
        // Truncate at opening brace
        if let Some(pos) = line.find('{') {
            return line[..pos].trim().to_string();
        }
        if line.ends_with(':') {
            // Python — truncate at trailing colon (for `def foo(x: int):` etc.)
            if let Some(pos) = line.rfind(':') {
                return line[..pos].trim().to_string();
            }
        }
        // Elixir — truncate at ` do` (block form) or `, do:` (keyword form).
        // Safe for other languages: C/Java/Go/Rust hit the `{` branch above,
        // Python hits the `:` branch. Only Elixir uses ` do` as a block delimiter.
        if let Some(pos) = line.rfind(" do") {
            let after = &line[pos + 3..];
            if after.is_empty() || after.starts_with('\n') {
                return line[..pos].trim().to_string();
            }
        }
        if let Some(pos) = line.find(", do:") {
            return line[..pos].trim().to_string();
        }
        // Full first line, truncated
        if line.len() > MAX_SIGNATURE {
            format!("{}...", truncate_str(line, MAX_SIGNATURE - 3))
        } else {
            line.to_string()
        }
    } else {
        String::new()
    }
}

/// The last row `node` holds text on. A Rust line comment and a C `#define`
/// end after their newline, at column 0 of the next row.
pub(crate) fn last_row(node: tree_sitter::Node) -> usize {
    let end = node.end_position();
    if end.column == 0 && end.row > node.start_position().row {
        end.row - 1
    } else {
        end.row
    }
}

/// The doc comment above `node`: the comment right before it, and the
/// comments directly above that one, line after line. Line comments (`//`,
/// `///`, `#`) are one node per line, so a doc written in them is several
/// comments; reading only the nearest kept a doc's last line alone. Each
/// comment starts its own line, so one that trails the statement before
/// `node` is no doc. The comments above the nearest touch the one below
/// them: a blank line ends the doc. The nearest may sit a blank line above
/// `node`, as a `/** */` block often does in JavaScript.
pub(crate) fn doc_comment(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    let is_comment = |n: tree_sitter::Node| {
        let kind = n.kind();
        kind.contains("comment") || kind.contains("doc")
    };
    let starts_its_line = |n: tree_sitter::Node| {
        let start = n.start_position();
        lines
            .get(start.row)
            .and_then(|line| line.get(..start.column))
            .is_some_and(|before| before.trim().is_empty())
    };
    // `above` ends on the line before `below` starts.
    let touches = |above: tree_sitter::Node, below: tree_sitter::Node| {
        last_row(above) + 1 == below.start_position().row
    };
    let nearest = node
        .prev_sibling()
        .filter(|p| is_comment(*p) && starts_its_line(*p))?;
    let mut block = vec![nearest];
    let mut top = nearest;
    while let Some(above) = top.prev_sibling() {
        if !(is_comment(above) && touches(above, top) && starts_its_line(above)) {
            break;
        }
        block.push(above);
        top = above;
    }
    let parts: Vec<String> = block
        .iter()
        .rev()
        .map(|c| clean_comment_text(&node_rows_text(*c, lines)))
        .filter(|text| !text.is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// Every line a node spans, joined with newlines. `node_text_simple` returns
/// only a node's first line, which is right for signatures and wrong for a
/// block comment that spans several.
fn node_rows_text(node: tree_sitter::Node, lines: &[&str]) -> String {
    let (start, end) = (node.start_position(), node.end_position());
    let last = end.row.min(lines.len().saturating_sub(1));
    let mut out = String::new();
    for (row, line) in lines.iter().enumerate().take(last + 1).skip(start.row) {
        let from = if row == start.row {
            start.column.min(line.len())
        } else {
            0
        };
        let to = if row == end.row {
            end.column.min(line.len())
        } else {
            line.len()
        };
        if row > start.row {
            out.push('\n');
        }
        out.push_str(&line[from..to]);
    }
    out
}

/// Comment text without its leaders, collapsed to one line. The outline
/// formatter prints a doc as `// <text>`, so a leader left in place shows up
/// doubled (`// // text`). Covers `///`, `//!`, `//`, `/* */`, `/** */` with
/// a `*` margin, and `#`.
fn clean_comment_text(text: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for line in text.lines() {
        let l = line
            .trim()
            .trim_end_matches("*/")
            .trim_start_matches("///")
            .trim_start_matches("//!")
            .trim_start_matches("/**")
            .trim_start_matches("/*")
            .trim_start_matches("//")
            .trim_start_matches('*')
            .trim_start_matches('#')
            .trim();
        if !l.is_empty() {
            parts.push(l);
        }
    }
    parts.join(" ")
}

#[cfg(test)]
mod doc_comment_tests {
    use crate::outline::entries_of;
    use crate::types::Lang;

    fn first_doc(src: &str, lang: Lang) -> Option<String> {
        entries_of(src, lang).into_iter().next().and_then(|e| e.doc)
    }

    /// A plain `//` comment is a doc comment too. It used to keep its slashes,
    /// and the outline formatter then added its own, printing `// // text`.
    #[test]
    fn doc_strips_plain_line_comment_markers() {
        assert_eq!(
            first_doc(
                "package p\n\n// Serve handles requests.\nfunc Serve() {}\n",
                Lang::Go
            ),
            Some("Serve handles requests.".to_string())
        );
        assert_eq!(
            first_doc("// plain note\nfn f() {}\n", Lang::Rust),
            Some("plain note".to_string())
        );
        assert_eq!(
            first_doc("/// doc note\nfn f() {}\n", Lang::Rust),
            Some("doc note".to_string())
        );
    }

    /// Block comments lose their delimiters, and a multi-line block collapses
    /// to one line with the leading `*` of each line removed.
    #[test]
    fn doc_strips_block_comment_delimiters() {
        assert_eq!(
            first_doc("/* block note */\nint f(void) { return 0; }\n", Lang::C),
            Some("block note".to_string())
        );
        let js = "/**\n * Adds two numbers.\n * @param a first\n */\nfunction add(a, b) { return a + b; }\n";
        let doc = first_doc(js, Lang::JavaScript).expect("jsdoc");
        assert!(doc.starts_with("Adds two numbers."), "got: {doc:?}");
        assert!(!doc.contains('*'), "delimiters must be gone: {doc:?}");
        assert!(!doc.contains('\n'), "must be one line: {doc:?}");
    }

    /// A doc written in line comments is one comment node per line. Reading
    /// only the nearest node kept the doc's last line: `Second sentence.`
    /// A blank line or a comment that trails code ends the doc.
    #[test]
    fn a_doc_of_line_comments_keeps_every_line() {
        assert_eq!(
            first_doc(
                "package p\n\n// Public does a thing.\n// Second sentence.\nfunc Public() {}\n",
                Lang::Go
            ),
            Some("Public does a thing. Second sentence.".to_string())
        );
        assert_eq!(
            first_doc("/// First line.\n/// Second line.\nfn f() {}\n", Lang::Rust),
            Some("First line. Second line.".to_string())
        );
        assert_eq!(
            first_doc(
                "# Section heading\n\n# Doc of f.\n# More.\ndef f():\n    pass\n",
                Lang::Python
            ),
            Some("Doc of f. More.".to_string())
        );
        let grouped =
            "package p\n\nconst (\n\tA = 1 // trails A\n\t// B is documented.\n\tB = 2\n)\n";
        let entries = entries_of(grouped, Lang::Go);
        let b = entries.iter().find(|e| e.name == "B").expect("B");
        assert_eq!(b.doc.as_deref(), Some("B is documented."));
    }

    /// A comment that trails the statement before a definition documents
    /// that statement. A comment on its own lines a blank line above stays
    /// the doc, the way a `/** */` block above a function often sits.
    #[test]
    fn a_comment_trailing_code_is_no_doc() {
        let entries = entries_of(
            "TIMEOUT = 3  # seconds\ndef fetch():\n    return TIMEOUT\n",
            Lang::Python,
        );
        assert_eq!(
            entries.iter().find(|e| e.name == "fetch").unwrap().doc,
            None
        );
        assert_eq!(
            first_doc("int x = 1; /* x */\nint f(void) { return 0; }\n", Lang::C),
            None
        );
        assert_eq!(
            first_doc(
                "/**\n * Create an app.\n */\n\nfunction createApp() {}\n",
                Lang::JavaScript
            ),
            Some("Create an app.".to_string())
        );
    }
}

#[cfg(test)]
mod signature_tests {
    use crate::outline::entries_of;
    use crate::types::Lang;
    use std::fmt::Write as _;

    fn signature_of(src: &str, lang: Lang, name: &str) -> Option<String> {
        fn find(entries: &[crate::types::OutlineEntry], name: &str) -> Option<String> {
            entries.iter().find_map(|e| {
                if e.name == name {
                    e.signature.clone()
                } else {
                    find(&e.children, name)
                }
            })
        }
        find(&entries_of(src, lang), name)
    }

    /// A signature written across lines reads to where the body starts.
    /// Read off the first line alone, it was `pub fn multiline_handler(`.
    #[test]
    fn a_multiline_signature_is_read_whole() {
        let rust = "pub fn multiline_handler(\n    request: &str,\n    retries: u8,\n) -> Result<usize, &'static str> {\n    Ok(1)\n}\n";
        assert_eq!(
            signature_of(rust, Lang::Rust, "multiline_handler").as_deref(),
            Some("pub fn multiline_handler(request: &str, retries: u8) -> Result<usize, &'static str>")
        );
        let where_clause = "fn f<T>(x: T) -> T\nwhere\n    T: Clone,\n{\n    x\n}\n";
        assert_eq!(
            signature_of(where_clause, Lang::Rust, "f").as_deref(),
            Some("fn f<T>(x: T) -> T where T: Clone")
        );
        let python = "def handler(\n    request,\n    retries: int = 3,\n) -> int:\n    return 1\n";
        assert_eq!(
            signature_of(python, Lang::Python, "handler").as_deref(),
            Some("def handler(request, retries: int = 3) -> int")
        );
        let go =
            "package p\n\nfunc Serve(\n\taddr string,\n\tport int,\n) error {\n\treturn nil\n}\n";
        assert_eq!(
            signature_of(go, Lang::Go, "Serve").as_deref(),
            Some("func Serve(addr string, port int) error")
        );
        let ts = "export async function load(\n  path: string,\n  opts: Options,\n): Promise<void> {\n}\n";
        assert_eq!(
            signature_of(ts, Lang::TypeScript, "load").as_deref(),
            Some("export async function load(path: string, opts: Options): Promise<void>")
        );
        let commented =
            "def handler(  # noqa: N802\n    request,  # the request\n) -> int:\n    return 1\n";
        assert_eq!(
            signature_of(commented, Lang::Python, "handler").as_deref(),
            Some("def handler(request) -> int")
        );
        let java = "interface Store {\n  void save(\n      String key,\n      byte[] value);\n}\n";
        assert_eq!(
            signature_of(java, Lang::Java, "save").as_deref(),
            Some("void save(String key, byte[] value)")
        );
    }

    /// `res.send = function () {}` has its body in the function it sets, at
    /// the end of a chain of assignments too.
    #[test]
    fn a_member_function_has_the_signature_of_what_it_sets() {
        let member = "res.send = function send(body) {\n  this.end(body);\n};\n";
        assert_eq!(
            signature_of(member, Lang::JavaScript, "send").as_deref(),
            Some("res.send = function send(body)")
        );
        let chain = "req.get = req.header =\n  async (name) => {\n    work();\n  };\n";
        assert_eq!(
            signature_of(chain, Lang::JavaScript, "get").as_deref(),
            Some("req.get = req.header = async (name) =>")
        );
    }

    /// A wrapped signature longer than `MAX_SIGNATURE` keeps its
    /// start and its end, with the return type. Whole, fastapi's
    /// `APIRouter.get` printed 14,000 characters in every outline.
    #[test]
    fn a_very_long_signature_keeps_its_start_and_return_type() {
        let mut params = String::new();
        for i in 0..40 {
            let _ = writeln!(params, "    argument_{i}: str = None,");
        }
        let python = format!("def handler(\n{params}) -> Response:\n    return 1\n");
        let sig = signature_of(&python, Lang::Python, "handler").unwrap();
        assert!(sig.len() <= super::MAX_SIGNATURE + 8, "{sig}");
        assert!(
            sig.starts_with("def handler(argument_0: str = None, "),
            "{sig}"
        );
        assert!(sig.contains(" … "), "{sig}");
        assert!(sig.ends_with("_39: str = None) -> Response"), "{sig}");
    }

    /// A signature that fits on its line reads as it did: to its brace,
    /// or the whole line.
    #[test]
    fn a_one_line_signature_reads_as_before() {
        assert_eq!(
            signature_of("fn f(a: u8) -> u8 { a }\n", Lang::Rust, "f").as_deref(),
            Some("fn f(a: u8) -> u8")
        );
        assert_eq!(
            signature_of("def f(x):\n    return x\n", Lang::Python, "f").as_deref(),
            Some("def f(x)")
        );
        assert_eq!(
            signature_of("def f(x), do: x\n", Lang::Elixir, "f").as_deref(),
            Some("def f(x)")
        );
    }
}

//! What an outline says of a definition besides its name, read from the
//! definition's node and the lines of its file: its signature and its doc
//! comment, as most languages write them.

use tree_sitter::{Node, Point};

use crate::lang::treesitter::{
    DECORATOR_KINDS, PASS_THROUGH_KINDS, WRAPPER_KINDS, elide_middle, first_line, is_comment,
    one_line, rows,
};
use crate::lines::{line_of, lines_of};
use crate::types::OutlineKind;

/// The text of definition `node` up to `end`, on one line and without its
/// comments. It starts at the definition, or at the `export`, the
/// `template <...>` or the attribute before it on the same line.
pub(crate) fn header(node: Node, end: Point, lines: &[&str]) -> String {
    let mut text = one_line(node, header_start(node, lines), end, lines);
    // A Rust `where` clause holds its last comma, and C++'s `= default;` its
    // semicolon.
    text.truncate(text.trim_end_matches([';', ',', ' ']).len());
    elide_middle(text)
}

/// Where the header of definition `node` starts: at the first of the wrappers
/// and decorators that open on its line, and of the statements the grammar
/// ended there for want of a `;`. A macro in front of a C function,
/// `API_EXPORT int f(void)`, reads as one.
fn header_start(node: Node, lines: &[&str]) -> Point {
    let start = node.start_position();
    let before = lines.get(start.row).and_then(|l| l.get(..start.column));
    if before.is_none_or(|before| before.trim().is_empty()) {
        return start;
    }
    let opens_line = |node: &Node, kinds: &[&[&str]]| {
        node.start_position().row == start.row && kinds.iter().any(|k| k.contains(&node.kind()))
    };
    let is_unfinished = |node: &Node| {
        let last = node.child_count().checked_sub(1);
        node.end_position().row == start.row
            && last
                .and_then(|last| node.child(last))
                .is_some_and(|last| last.is_missing())
    };
    std::iter::successors(Some(node), |node| {
        node.prev_sibling()
            .filter(|before| opens_line(before, &[DECORATOR_KINDS]) || is_unfinished(before))
            .or_else(|| {
                node.parent()
                    .filter(|around| opens_line(around, &[WRAPPER_KINDS, PASS_THROUGH_KINDS]))
            })
    })
    .last()
    .map_or(start, |first| first.start_position())
}

/// Where the header of `node`, an entry of kind `entry`, ends: after the last
/// part before its body, or after its last part when it has none. Only
/// functions and properties have one. The body is
/// its `body` field or a node of one of the kinds `bodies` of its language.
/// An assignment has the body of the function it sets. A property's value is
/// in its header as far as [`first_line_end`] reads.
pub(crate) fn header_end(
    mut node: Node,
    entry: OutlineKind,
    bodies: &[&str],
    _: &[&str],
) -> Option<Point> {
    if !matches!(entry, OutlineKind::Function | OutlineKind::Property) {
        return None;
    }
    while node.kind() == "assignment_expression" {
        let Some(value) = node.child_by_field_name("right") else {
            break;
        };
        node = value;
    }
    let body = node.child_by_field_name("body");
    let mut end = node.start_position();
    let mut after_equals = false;
    let mut cursor = node.walk();
    let mut more = cursor.goto_first_child();
    while more {
        let part = cursor.node();
        let kind = part.kind();
        if Some(part) == body || bodies.contains(&kind) {
            break;
        }
        if entry == OutlineKind::Property
            && (after_equals || matches!(kind, "property_delegate" | "property_element"))
        {
            end = first_line_end(part, end);
            if part.end_position().row > part.start_position().row {
                break;
            }
        } else if !is_punctuation(kind) && !is_comment(part) {
            end = part.end_position();
        }
        after_equals = kind == "=";
        more = cursor.goto_next_sibling();
    }
    Some(end)
}

/// Whether a token of `kind` only introduces what follows a header (the `=`
/// of a value, the `:` of a Python body) or closes a definition that has no
/// body.
fn is_punctuation(kind: &str) -> bool {
    matches!(kind, "=" | ":" | ";" | "end")
}

/// Where the first line of a property's `value` ends, or the first bracket
/// that line leaves open. `end` is where the header ends before the value.
fn first_line_end(value: Node, mut end: Point) -> Point {
    let row = value.start_position().row;
    let mut before_open = None;
    let mut cursor = value.walk();
    loop {
        let part = cursor.node();
        if part.start_position().row > row {
            break;
        }
        if part.end_position().row > row {
            // What an open bracket holds goes on, so the bracket stays open.
            if before_open.is_some() || !cursor.goto_first_child() {
                break;
            }
            continue;
        }
        match part.kind() {
            "{" | "(" | "[" => before_open = Some(end),
            "}" | ")" | "]" => before_open = None,
            _ => {}
        }
        if !is_punctuation(part.kind()) {
            end = part.end_position();
        }
        if !cursor.goto_next_sibling() {
            break;
        }
    }
    before_open.unwrap_or(end)
}

/// The nodes a doc comment stands above when it documents a definition in
/// them: `export function add() {}`, `res.send = function () {}`, `template
/// <...>`, C's `struct bill { ... } bills[1];`.
const DOCUMENTED_KINDS: &[&[&str]] = &[
    WRAPPER_KINDS,
    &[
        "template_declaration",
        "expression_statement",
        "declaration",
    ],
];

/// How a language marks its doc comments.
pub(crate) struct DocMarks {
    /// What opens a doc that the language's tools give the next definition,
    /// also over a blank line. A comment without it, a banner or a note, is of
    /// the definition only where it touches that.
    pub(crate) next: &'static [&'static str],
    /// What opens a doc of the module or the item around it.
    pub(crate) around: &'static [&'static str],
}

impl DocMarks {
    /// A language whose doc comments are written as any other.
    pub(crate) const NONE: Self = Self {
        next: &[],
        around: &[],
    };

    /// A language with the `/** ... */` block of Java.
    pub(crate) const BLOCK: Self = Self {
        next: &["/**"],
        around: &[],
    };

    /// A language that takes a `///` line for the same.
    pub(crate) const BLOCK_OR_LINE: Self = Self {
        next: &["/**", "///"],
        around: &[],
    };
}

/// The doc comment above `node`: the comment right before it, its decorators
/// and what wraps it, and the comments directly above that one, line after
/// line. Line comments (`//`, `///`, `#`) are one node per line, so a doc
/// written in them is several comments; reading only the nearest kept a doc's
/// last line alone. Each comment starts its own line, so one that trails the
/// statement before `node` is no doc. A blank line ends the doc, but for one
/// below a comment with a mark of `marks.next`. Where that opens the file, it
/// is the file's: its licence or its heading.
pub(crate) fn doc_comment(node: Node, lines: &[&str], marks: &DocMarks) -> Option<String> {
    let opens_with = |n: Node, marks: &[&str]| {
        let text = first_line(n, lines);
        // `////` and `/***` open a banner, and `/**/` is empty.
        let mut after = marks.iter().filter_map(|mark| text.strip_prefix(mark));
        after.any(|rest| !rest.starts_with(['/', '*']))
    };
    let is_comment = |n: Node| {
        let kind = n.kind();
        (kind.contains("comment") || kind.contains("doc")) && !opens_with(n, marks.around)
    };
    let starts_its_line = |n: Node| {
        let start = n.start_position();
        lines
            .get(start.row)
            .and_then(|line| line.get(..start.column))
            .is_some_and(|before| before.trim().is_empty())
    };
    // `above` ends on the line before `below` starts.
    let touches = |above: Node, below: Node| lines_of(above).last() + 1 == line_of(below);
    let mut opening = node;
    let nearest = loop {
        let before = opening.prev_sibling();
        opening = match before {
            Some(before) if is_comment(before) && starts_its_line(before) => break before,
            Some(before) if DECORATOR_KINDS.contains(&before.kind()) => before,
            _ => opening
                .parent()
                .filter(|around| DOCUMENTED_KINDS.iter().any(|k| k.contains(&around.kind())))?,
        };
    };
    let touches_it = lines_of(nearest).last() + 1 >= line_of(opening);
    let mut block = vec![nearest];
    let mut top = nearest;
    while let Some(above) = top.prev_sibling() {
        if !(is_comment(above) && touches(above, top) && starts_its_line(above)) {
            break;
        }
        block.push(above);
        top = above;
    }
    let opens_file = top.start_byte() == 0;
    if !touches_it && (opens_file || !opens_with(nearest, marks.next)) {
        return None;
    }
    let parts: Vec<String> = block
        .iter()
        .rev()
        .map(|c| clean_comment_text(rows(c.start_position(), c.end_position(), lines)))
        .filter(|text| !text.is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// Comment text without its leaders, collapsed to one line. The outline
/// formatter prints a doc as `// <text>`, so a leader left in place shows up
/// doubled (`// // text`). Covers `///`, `//!`, `//`, `/* */`, `/** */` with
/// a `*` margin, and `#`.
fn clean_comment_text<'a>(rows: impl Iterator<Item = &'a str>) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for line in rows {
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

    /// The comment stands above the decorators and the wrapper of what it
    /// documents. A block, an `#ifdef` or an error has a comment of its own.
    #[test]
    fn a_doc_stands_above_what_wraps_the_definition() {
        for (lang, source) in [
            (Lang::JavaScript, "// Doc.\nexport function add() {}\n"),
            (Lang::JavaScript, "// Doc.\nexport default class Till {}\n"),
            (Lang::JavaScript, "// Doc.\nres.send = function () {};\n"),
            (
                Lang::TypeScript,
                "// Doc.\n@Component({})\nexport class Till {}\n",
            ),
            (Lang::TypeScript, "// Doc.\ndeclare function add(): void;\n"),
            (
                Lang::Python,
                "# Doc.\n@cached\n@other\ndef add():\n    pass\n",
            ),
            (Lang::Python, "# Doc.\nLIMIT = 1\n"),
            (Lang::Rust, "/// Doc.\n#[derive(Debug)]\nstruct Till;\n"),
            (
                Lang::Cpp,
                "// Doc.\ntemplate <typename T>\nstruct Till {};\n",
            ),
            (
                Lang::C,
                "// Doc.\nstatic struct till { int at; } tills[1];\n",
            ),
        ] {
            assert_eq!(first_doc(source, lang).as_deref(), Some("Doc."), "{source}");
        }
        for (lang, source) in [
            (
                Lang::C,
                "// Doc.\n#ifdef TILL\nint ring(void) { return 0; }\n#endif\n",
            ),
            (
                Lang::Cpp,
                "// Doc.\nextern \"C\" {\nint ring() { return 0; }\n}\n",
            ),
            (
                Lang::JavaScript,
                "// Doc.\nwork();\nexport function add() {}\n",
            ),
        ] {
            assert_eq!(first_doc(source, lang), None, "{source}");
        }
    }

    /// Elixir documents a definition in an attribute, with those that say
    /// more of it between. A module's is not of the function that follows.
    #[test]
    fn an_elixir_doc_attribute_documents_the_next_definition() {
        for (source, doc) in [
            ("@doc \"Doc.\"\ndef add(a), do: a\n", Some("Doc.")),
            (
                "@doc \"Doc.\"\n@spec add(atom) :: atom\n@impl true\ndef add(a), do: a\n",
                Some("Doc."),
            ),
            ("@doc \"Doc.\"\n@callback add(atom) :: atom\n", Some("Doc.")),
            ("@typedoc \"Doc.\"\n@type t :: atom\n", Some("Doc.")),
            ("@moduledoc \"Doc.\"\n\ndef add(a), do: a\n", None),
            (
                "@moduledoc \"Doc.\"\n@spec add(atom) :: atom\ndef add(a), do: a\n",
                None,
            ),
            (
                "@doc false\n@spec add(atom) :: atom\ndef add(a), do: a\n",
                None,
            ),
        ] {
            assert_eq!(first_doc(source, Lang::Elixir).as_deref(), doc, "{source}");
        }
        let types = "@typedoc \"Doc.\"\n@type t :: atom\n@type u :: atom\n";
        let entries = entries_of(types, Lang::Elixir);
        assert_eq!(entries[1].doc, None);
    }

    /// A comment that trails the statement before a definition documents
    /// that statement.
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
    }

    /// A blank line parts a comment from what follows it: a banner over a
    /// section, a note, a line of code that is out of use. A comment that its
    /// language's tools read as a doc goes with the next definition all the same.
    #[test]
    fn only_a_marked_doc_stands_a_blank_line_above() {
        for (lang, before, definition, marked) in [
            (Lang::Rust, "use a::b;", "fn f() {}", &["///", "/**"][..]),
            (Lang::Go, "package p", "func f() {}", &[]),
            (Lang::JavaScript, "go();", "function f() {}", &["/**"]),
            (
                Lang::TypeScript,
                "go();",
                "export function f() {}",
                &["/**"],
            ),
            (Lang::Java, "package a;", "class F {}", &["/**"]),
            (Lang::Kotlin, "package a", "fun f() {}", &["/**"]),
            (Lang::Scala, "package a", "object F {}", &["/**"]),
            (Lang::Php, "<?php go();", "function f() {}", &["/**"]),
            (Lang::CSharp, "using A;", "class F {}", &["///", "/**"]),
            (Lang::Swift, "import A", "func f() {}", &["///", "/**"]),
            (
                Lang::C,
                "#include <a.h>",
                "int f(void) { return 0; }",
                &["///", "/**", "//!", "/*!"],
            ),
            (
                Lang::Cpp,
                "#include <a>",
                "template <typename T>\nstruct F {};",
                &["///", "/**", "//!", "/*!"],
            ),
            (Lang::Python, "go()", "@cached\ndef f():\n    pass", &[]),
            (Lang::Ruby, "go", "def f; end", &[]),
            (Lang::Bash, "go", "f() { :; }", &[]),
        ] {
            let line = crate::lang::table::spec(lang).line_comment;
            let mut openers = vec![line];
            if line == "//" {
                openers.extend(["////", "///", "//!", "/*", "/**", "/*!", "/***"]);
            }
            for opener in openers {
                let close = if opener.starts_with("/*") { " */" } else { "" };
                let doc_of_f = |blank: &str| {
                    let source = format!("{before}\n\n{opener} Doc.{close}\n{blank}{definition}\n");
                    let entries = entries_of(&source, lang);
                    let f = entries
                        .into_iter()
                        .find(|e| e.name.eq_ignore_ascii_case("f"));
                    f.unwrap_or_else(|| panic!("{source}")).doc
                };
                let is_inner = lang == Lang::Rust && opener.ends_with('!');
                assert_eq!(doc_of_f("").is_some(), !is_inner, "{lang:?} {opener}");
                let is_marked = marked.contains(&opener);
                assert_eq!(doc_of_f("\n").is_some(), is_marked, "{lang:?} {opener}");
            }
        }
    }

    /// A licence or a heading that opens a file is the file's, however it is
    /// marked, unless it touches a definition.
    #[test]
    fn a_comment_that_opens_a_file_and_stands_apart_is_the_files() {
        for (lang, source, doc) in [
            (Lang::Rust, "//! How a till opens.\n\nfn f() {}\n", None),
            (
                Lang::Rust,
                "//! How a till opens.\n/// Doc.\nfn f() {}\n",
                Some("Doc."),
            ),
            (
                Lang::C,
                "/* A licence. */\n\nint f(void) { return 0; }\n",
                None,
            ),
            (
                Lang::JavaScript,
                "/* eslint-disable */\n/**\n * A licence.\n */\n\nfunction f() {}\n",
                None,
            ),
            (
                Lang::JavaScript,
                "/** Doc. */\nfunction f() {}\n",
                Some("Doc."),
            ),
            (
                Lang::JavaScript,
                "/** A licence. */\n\n/** Doc. */\n\nfunction f() {}\n",
                Some("Doc."),
            ),
        ] {
            assert_eq!(first_doc(source, lang).as_deref(), doc, "{source}");
        }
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
                if e.defines(name) {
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
            Some(
                "pub fn multiline_handler(request: &str, retries: u8) -> Result<usize, &'static str>"
            )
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
        assert!(
            sig.len() <= crate::lang::treesitter::MAX_SIGNATURE + 8,
            "{sig}"
        );
        assert!(
            sig.starts_with("def handler(argument_0: str = None, "),
            "{sig}"
        );
        assert!(sig.contains(" … "), "{sig}");
        assert!(sig.ends_with("_39: str = None) -> Response"), "{sig}");
    }

    /// A header ends where the tree says its body starts, on one line as on
    /// several. Per language: a brace in a parameter, in a default value and
    /// in a return type where it can write one, a member on the line of its
    /// type, and a body on the line of its header.
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "by design: a table of cases, several per language; its length is the data"
    )]
    fn a_signature_ends_where_the_body_starts() {
        let cases: &[(Lang, &str, &str, &str)] = &[
            (
                Lang::Rust,
                "fn f(a: u8) -> u8 { a }\n",
                "f",
                "fn f(a: u8) -> u8",
            ),
            (
                Lang::Rust,
                "fn f(a: [u8; { 1 }]) -> [u8; { 2 }] { a }\n",
                "f",
                "fn f(a: [u8; { 1 }]) -> [u8; { 2 }]",
            ),
            (
                Lang::Rust,
                "impl A { fn run(&self) -> u8 { 1 } }\n",
                "run",
                "fn run(&self) -> u8",
            ),
            (
                Lang::Rust,
                "trait T { fn sig(&self); }\n",
                "sig",
                "fn sig(&self)",
            ),
            (
                Lang::Rust,
                "macro_rules! m ( ($a:expr) => { $a } );\n",
                "m",
                "macro_rules! m",
            ),
            (
                Lang::TypeScript,
                "export function open(o: { path: string }): { ok: boolean } { return x }\n",
                "open",
                "export function open(o: { path: string }): { ok: boolean }",
            ),
            (
                Lang::TypeScript,
                "class A { run(o = {}): void { } }\n",
                "run",
                "run(o = {}): void",
            ),
            (
                Lang::TypeScript,
                "interface I { m(a: { b: 1 }): { c: 1 }; }\n",
                "m",
                "m(a: { b: 1 }): { c: 1 }",
            ),
            (
                Lang::Tsx,
                "export function App({ title }: { title: string }) { return <a /> }\n",
                "App",
                "export function App({ title }: { title: string })",
            ),
            (
                Lang::Tsx,
                "class A { render(o = {}) { return <a /> } }\n",
                "render",
                "render(o = {})",
            ),
            (
                Lang::JavaScript,
                "function App({ title, size }, o = {}) { }\n",
                "App",
                "function App({ title, size }, o = {})",
            ),
            (
                Lang::JavaScript,
                "class A { static async run(o = {}) { } }\n",
                "run",
                "static async run(o = {})",
            ),
            (
                Lang::JavaScript,
                "res.go = async ({ a }) => ({ a });\n",
                "go",
                "res.go = async ({ a }) =>",
            ),
            (
                Lang::Python,
                "def f(a, b={}, c: int = 1) -> Dict[str, {}]: return {1: 2}\n",
                "f",
                "def f(a, b={}, c: int = 1) -> Dict[str, {}]",
            ),
            (Lang::Python, "def f(x):\n    return x\n", "f", "def f(x)"),
            (
                Lang::Python,
                "class A:\n    def run(self): pass  # note:\n",
                "run",
                "def run(self)",
            ),
            (
                Lang::Go,
                "package p\nfunc Put(v interface{}, o Opt) struct{ A int } { return x }\n",
                "Put",
                "func Put(v interface{}, o Opt) struct{ A int }",
            ),
            (
                Lang::Go,
                "package p\ntype I interface { Do(v interface{}) error; X() }\n",
                "Do",
                "Do(v interface{}) error",
            ),
            (
                Lang::Java,
                "class A { @Names({\"a\"}) void run(@Names({\"b\"}) int o) { } }\n",
                "run",
                "@Names({\"a\"}) void run(@Names({\"b\"}) int o)",
            ),
            (
                Lang::Java,
                "interface I { int x(int a); }\n",
                "x",
                "int x(int a)",
            ),
            (
                Lang::Scala,
                "class A { def run(o: { def x: Int } = {null}): { def y: Int } = { o } }\n",
                "run",
                "def run(o: { def x: Int } = {null}): { def y: Int }",
            ),
            (
                Lang::Scala,
                "def one(a: Int): Int = a\n",
                "one",
                "def one(a: Int): Int",
            ),
            (
                Lang::C,
                "static struct { int x; } g(void) { return y; }\n",
                "g",
                "static struct { int x; } g(void)",
            ),
            (
                Lang::C,
                "API INLINE int h(int a) { return a; }\n",
                "h",
                "API INLINE int h(int a)",
            ),
            (
                Lang::C,
                "#define SUM(a, \\\n            b) { a + b }\n",
                "SUM",
                "#define SUM(a, b)",
            ),
            (
                Lang::Cpp,
                "template <class T> auto f(T a = {}, int b = T{1}) -> decltype(T{}) { return a; }\n",
                "f",
                "template <class T> auto f(T a = {}, int b = T{1}) -> decltype(T{})",
            ),
            (
                Lang::Cpp,
                "struct S { void run(int b = {}) { } };\n",
                "run",
                "void run(int b = {})",
            ),
            (
                Lang::Cpp,
                "S::S(int a) : x{a}, y(1) { }\n",
                "S",
                "S::S(int a)",
            ),
            (
                Lang::Ruby,
                "def open(a, b = {}, c: 1)\n  a\nend\n",
                "open",
                "def open(a, b = {}, c: 1)",
            ),
            (
                Lang::Ruby,
                "class A; def run(o = {}); o; end; end\n",
                "run",
                "def run(o = {})",
            ),
            (
                Lang::Ruby,
                "def bare a:, b:\n  a\nend\n",
                "bare",
                "def bare a:, b:",
            ),
            (
                Lang::Ruby,
                "def app=(base)\n  @app = base\nend\n",
                "app=",
                "def app=(base)",
            ),
            (Lang::Ruby, "def none; end\n", "none", "def none"),
            (Lang::Ruby, "def sum(a) = a + 1\n", "sum", "def sum(a)"),
            (
                Lang::Php,
                "<?php\nclass A { function run($o = '{'): array { return []; } }\n",
                "run",
                "function run($o = '{'): array",
            ),
            (
                Lang::CSharp,
                "class A { int Run(string s = \"{\") => 1; }\n",
                "Run",
                "int Run(string s = \"{\")",
            ),
            (
                Lang::Swift,
                "class A { func run(o: () -> Void = {}, b: Int) -> Int { 1 } }\n",
                "run",
                "func run(o: () -> Void = {}, b: Int) -> Int",
            ),
            (
                Lang::Kotlin,
                "class A { fun run(a: () -> Unit = {}, b: Int): Int = 1 }\n",
                "run",
                "fun run(a: () -> Unit = {}, b: Int): Int",
            ),
            (
                Lang::Elixir,
                "defmodule A do def put(%Conn{state: s}, k \\\\ %{}) when k in 1..2 do k end end\n",
                "put",
                "def put(%Conn{state: s}, k \\\\ %{}) when k in 1..2",
            ),
            (Lang::Elixir, "def f(x), do: x\n", "f", "def f(x)"),
            (
                Lang::Elixir,
                "def one(%{a: b}), do: {b}\n",
                "one",
                "def one(%{a: b})",
            ),
            (
                Lang::Elixir,
                "defdelegate two(a), to: B\n",
                "two",
                "defdelegate two(a), to: B",
            ),
            (Lang::Bash, "a() { b; }; c() ( d )\n", "c", "c()"),
        ];
        for (lang, src, name, signature) in cases {
            assert_eq!(
                signature_of(src, *lang, name).as_deref(),
                Some(*signature),
                "{lang:?}: {src}"
            );
        }
    }

    /// A property reads to its accessors, and a value that goes on past its
    /// line to the bracket the line leaves open.
    #[test]
    fn a_property_ends_where_its_code_starts() {
        let cases: &[(Lang, &str, &str, &str)] = &[
            (
                Lang::TypeScript,
                "interface I { p: { a: string }; q: number }\n",
                "p",
                "p: { a: string }",
            ),
            (
                Lang::TypeScript,
                "interface I {\n  p: {\n    a: string\n  }\n}\n",
                "p",
                "p: {a: string}",
            ),
            (
                Lang::Kotlin,
                "val size: Int get() = 1\n",
                "size",
                "val size: Int",
            ),
            (
                Lang::Kotlin,
                "val m: Map<String, F> = mapOf(1 to { 2 })\n",
                "m",
                "val m: Map<String, F> = mapOf(1 to { 2 })",
            ),
            (
                Lang::Kotlin,
                "val kind: Kind = when (x) {\n  else -> A\n}\n",
                "kind",
                "val kind: Kind = when (x)",
            ),
            (
                Lang::Kotlin,
                "class A {\n  @get:JvmName(\"sink\")\n  val sink by lazy(NONE) {\n    make()\n  }\n}\n",
                "sink",
                "@get:JvmName(\"sink\") val sink by lazy(NONE)",
            ),
            (
                Lang::CSharp,
                "class A { public int P { get; set; } = 1; }\n",
                "P",
                "public int P",
            ),
            (
                Lang::CSharp,
                "class A { public int Q => 1; }\n",
                "Q",
                "public int Q",
            ),
            (
                Lang::Swift,
                "struct S { var d: () -> Int = { 1 } { didSet { } } }\n",
                "d",
                "var d: () -> Int = { 1 }",
            ),
            (
                Lang::Swift,
                "let s: Session = {\n  make()\n}()\n",
                "s",
                "let s: Session",
            ),
            (
                Lang::Php,
                "<?php\nclass A { private array $o = [\n  'a' => 1,\n  ]; }\n",
                "o",
                "private array $o",
            ),
            (
                Lang::Php,
                "<?php\nclass A { public $a = '{', $b = 2; }\n",
                "a",
                "public $a = '{', $b = 2",
            ),
        ];
        for (lang, src, name, signature) in cases {
            assert_eq!(
                signature_of(src, *lang, name).as_deref(),
                Some(*signature),
                "{lang:?}: {src}"
            );
        }
    }
}

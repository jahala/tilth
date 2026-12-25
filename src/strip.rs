//! Which lines of a code file are noise: plain comments, debug logs and
//! repeated blank lines. The stripped view of a file and a search's expanded
//! body leave them out. What a program prints is no noise: it is what the
//! program does.

use std::collections::HashSet;
use std::path::Path;

use tree_sitter::{Node, Point};

use tilth_core::program::spec::StripFamily;
use tilth_core::program::table::spec;
use tilth_core::program::treesitter::is_comment;
use tilth_core::{LineRange, Parsed};

/// The lines of `range`, 1-based, that the view of the file at `path` leaves
/// out. Empty for a language stripping does not know, and for a file without
/// an ending, such as `.bashrc`.
pub(crate) fn strip_noise(parsed: &Parsed, path: &Path, range: LineRange) -> HashSet<u32> {
    let mut skip = HashSet::new();
    let spec = spec(parsed.lang());
    let (Some(family), Some(_)) = (spec.strip_family, path.extension()) else {
        return skip;
    };
    let mut is_after_blank = false;
    let from = range.first() as usize - 1;
    for (number, line) in range.numbers().zip(parsed.text().lines().skip(from)) {
        let code = line.trim();
        // The first of several blank lines stays.
        let is_noise = if code.is_empty() {
            is_after_blank
        } else {
            let is_on_line = |reads: fn(Node, &str) -> bool| {
                let row = number as usize - 1;
                let start = line.len() - line.trim_start().len();
                let (start, next) = (Point::new(row, start), Point::new(row, start + 1));
                let node = parsed.root().descendant_for_point_range(start, next);
                node.is_some_and(|node| reads(node, code))
            };
            (is_debug_log(code, family) && is_on_line(is_whole))
                || (is_plain_comment(code, spec.line_comment, family)
                    && is_on_line(|node, _| in_comment(node)))
        };
        is_after_blank = code.is_empty();
        if is_noise {
            skip.insert(number);
        }
    }
    skip
}

/// Whether `node` is a comment or, as Rust's `//` is, a part of one.
fn in_comment(node: Node) -> bool {
    std::iter::successors(Some(node), Node::parent).any(is_comment)
}

/// Whether the statement `node` starts is all of `line`, and ends there.
fn is_whole(node: Node, line: &str) -> bool {
    let start = node.start_position();
    let starts_here = |node: &Node| node.start_position() == start;
    let on_line = |node: &Node| starts_here(node) && node.end_position().row == start.row;
    let around = std::iter::successors(Some(node), Node::parent).take_while(on_line);
    let length = around.map(|node| node.byte_range().len()).max();
    length.is_some_and(|length| {
        line.get(length..)
            .is_some_and(|rest| matches!(rest, "" | ";"))
    })
}

/// Whether `line` starts with a call that logs for one who debugs, and says so
/// by its name.
fn is_debug_log(line: &str, family: StripFamily) -> bool {
    let calls: &[&str] = match family {
        StripFamily::Rust => &[
            "log::debug!",
            "log::trace!",
            "tracing::debug!",
            "tracing::trace!",
            "debug!(",
            "trace!(",
        ],
        StripFamily::Python => &["logger.debug(", "logging.debug("],
        StripFamily::JsTs => &["console.debug(", "console.trace("],
        StripFamily::JavaKotlinCSharp => &["logger.debug(", "log.debug(", "Log.d("],
        StripFamily::Bash => &["echo \"DEBUG", "echo 'DEBUG"],
        StripFamily::Go | StripFamily::CppC => &[],
    };
    calls.iter().any(|call| line.starts_with(call))
        // Without its `;` it is the value of the block it ends.
        || (matches!(family, StripFamily::Rust) && line.starts_with("dbg!(") && line.ends_with(';'))
}

/// Annotations that protect a comment from being stripped.
const KEEP_MARKERS: &[&str] = &["TODO", "FIXME", "NOTE", "HACK", "SAFETY", "WARN"];

/// Whether `line` is written as a comment that documents nothing, tells no
/// tool what to do and holds no keep-marker. A block comment is none: only
/// line comments are stripped, in any language.
fn is_plain_comment(line: &str, opener: &str, family: StripFamily) -> bool {
    let kept: &[&str] = match family {
        StripFamily::Rust | StripFamily::CppC => &["///", "//!"],
        StripFamily::JavaKotlinCSharp | StripFamily::JsTs => &["///"],
        StripFamily::Go => &["//go:", "//export "],
        StripFamily::Bash => &["#!"],
        StripFamily::Python => &[],
    };
    if !line.starts_with(opener) || kept.iter().any(|kept| line.starts_with(kept)) {
        return false;
    }
    let upper = line.to_ascii_uppercase();
    !KEEP_MARKERS.iter().any(|marker| upper.contains(marker))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tilth_core::LineRange;

    use crate::__fuzz::strip_noise;

    fn path(ext: &str) -> PathBuf {
        PathBuf::from(format!("test.{ext}"))
    }

    fn range(first: u32, last: u32) -> LineRange {
        LineRange::new(first, last).unwrap()
    }

    /// The lines left out of all of `code`, rising.
    fn stripped(ending: &str, code: &str) -> Vec<u32> {
        let all = range(1, code.lines().count() as u32);
        let mut lines: Vec<u32> = strip_noise(code, &path(ending), all).into_iter().collect();
        lines.sort_unstable();
        lines
    }

    #[test]
    fn consecutive_blanks_collapsed() {
        let content = "fn foo() {\n    let x = 1;\n\n\n\n    let y = 2;\n}\n";
        let skip = strip_noise(content, &path("rs"), range(1, 6));
        // Lines 3,4,5 are blank; keep first (3), skip 4 and 5
        assert!(!skip.contains(&3));
        assert!(skip.contains(&4));
        assert!(skip.contains(&5));
    }

    #[test]
    fn rust_debug_log_stripped() {
        let content = "fn foo() {\n    debug!(\"hi\");\n    dbg!(x);\n    error!(\"bad\");\n}\n";
        let skip = strip_noise(content, &path("rs"), range(1, 5));
        assert!(skip.contains(&2)); // debug!
        assert!(skip.contains(&3)); // dbg!
        assert!(!skip.contains(&4)); // error! kept
    }

    #[test]
    fn a_log_that_says_it_is_for_debugging_is_stripped() {
        let code = "function foo() {\n  console.debug('hi');\n  console.error('bad');\n}\n";
        for ending in ["ts", "mjs", "cts"] {
            assert_eq!(stripped(ending, code), [2], "{ending}");
        }
        let python = "def foo():\n    logger.debug(x)\n    logger.error('bad')\n";
        assert_eq!(stripped("py", python), [2]);
    }

    /// What a program prints is what it does. It was left out, so a
    /// function that prints a report showed no line that did.
    #[test]
    fn what_a_program_prints_is_kept() {
        for (ending, code) in [
            ("py", "def f():\n    print(x)\n    pprint(x)\n"),
            ("go", "func f() {\n\tfmt.Println(x)\n\tlog.Printf(x)\n}\n"),
            ("js", "function f() {\n  console.log(x);\n}\n"),
            (
                "java",
                "class A {\n  void f() {\n    System.out.println(x);\n  }\n}\n",
            ),
            ("kt", "fun f() {\n    println(x)\n}\n"),
            ("c", "void f() {\n  printf(x);\n}\n"),
            ("cpp", "void f() {\n  std::cout << x;\n}\n"),
        ] {
            assert_eq!(stripped(ending, code), [0; 0], "{ending}");
        }
    }

    /// One line of a longer statement leaves the rest without a start.
    #[test]
    fn a_debug_log_goes_only_where_it_is_all_of_its_line() {
        let python = "def f():\n    logger.debug(\n        x)\n    logger.debug(x); g()\n    logger.debug(')')\n";
        assert_eq!(stripped("py", python), [5]);
        let rust =
            "fn f() -> u8 {\n    debug!(\"{}\",\n        x);\n    dbg!(x);\n    dbg!(y)\n}\n";
        assert_eq!(stripped("rs", rust), [4]);
    }

    #[test]
    fn a_line_of_a_string_is_no_comment() {
        let python = "def f():\n    \"\"\"\n    # Usage\n    \"\"\"\n    # plain\n";
        assert_eq!(stripped("py", python), [5]);
        let js = "const a = `\n// kept\n`;\n// plain\n";
        assert_eq!(stripped("js", js), [4]);
        let bash = "cat <<EOF\n# kept\nEOF\n# plain\n";
        assert_eq!(stripped("sh", bash), [4]);
    }

    #[test]
    fn a_comment_that_tells_the_compiler_what_to_do_is_kept() {
        let go =
            "package a\n\n//go:embed a.txt\nvar a string\n\n//export F\nfunc F() {} \n// plain\n";
        assert_eq!(stripped("go", go), [8]);
        let ts = "/// <reference path=\"a.d.ts\" />\n// plain\nlet a = 1;\n";
        assert_eq!(stripped("ts", ts), [2]);
    }

    #[test]
    fn comment_stripped_unless_marker() {
        let content =
            "fn foo() {\n    // just a comment\n    // TODO: fix this\n    /// doc comment\n}\n";
        let skip = strip_noise(content, &path("rs"), range(1, 5));
        assert!(skip.contains(&2)); // plain comment stripped
        assert!(!skip.contains(&3)); // TODO kept
        assert!(!skip.contains(&4)); // doc comment kept
    }

    #[test]
    fn a_range_past_the_text_returns_empty() {
        let content = "// TOP\nfn foo() {}\n";
        let skip = strip_noise(content, &path("rs"), LineRange::one(3));
        assert!(skip.is_empty());
    }

    #[test]
    fn unsupported_lang_returns_empty() {
        let content = "fn foo() {}\n";
        let skip = strip_noise(content, &path("txt"), range(1, 1));
        assert!(skip.is_empty());
    }

    #[test]
    fn ruby_not_supported() {
        let content = "def foo\n  puts 'hi'\nend\n";
        let skip = strip_noise(content, &path("rb"), range(1, 3));
        assert!(skip.is_empty());
    }

    #[test]
    fn extensionless_bash_dotfile_not_stripped() {
        let content = "# just a comment\necho hi\n";
        let skip = strip_noise(content, &PathBuf::from(".bashrc"), range(1, 2));
        assert!(skip.is_empty());
    }

    #[test]
    fn jsdoc_continuation_preserved() {
        let content = "function f() {\n  /**\n   * JSDoc line\n   */\n  // plain comment\n}\n";
        let skip = strip_noise(content, &path("js"), range(1, 6));
        assert!(!skip.contains(&2)); // /**
        assert!(!skip.contains(&3)); // * JSDoc continuation
        assert!(!skip.contains(&4)); // */
        assert!(skip.contains(&5)); // plain comment
    }
}

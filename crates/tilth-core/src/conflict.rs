//! Merge conflicts in a text: the one place their markers are recognised.

use tree_sitter::{Point, Range};

/// The fewest times a marker repeats its character: git's default.
const MARKER_LENGTH: usize = 7;

/// A merge conflict whose markers are complete and in order. Each range is
/// whole lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    /// From its first marker to its last, both included.
    pub whole: Range,
    /// The side above. The base text of git's `diff3` styles is on neither.
    pub ours: Range,
    /// The side below.
    pub theirs: Range,
}

/// One side of each conflict of a text.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Side {
    Ours,
    Theirs,
}

/// The sides of each conflict that a parse reads.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Sides {
    Both,
    One(Side),
}

impl Conflict {
    /// The lines of `side`.
    pub(crate) fn side(&self, side: Side) -> Range {
        match side {
            Side::Ours => self.ours,
            Side::Theirs => self.theirs,
        }
    }
}

enum Marker {
    Open,
    Base,
    Separator,
    Close,
}

/// The marker `line` is, and how often it repeats its character. All but
/// the separator may end in a space and a label.
fn marker(line: &str) -> Option<(Marker, usize)> {
    let (marker, character) = match line.as_bytes().first()? {
        b'<' => (Marker::Open, '<'),
        b'|' => (Marker::Base, '|'),
        b'=' => (Marker::Separator, '='),
        b'>' => (Marker::Close, '>'),
        _ => return None,
    };
    let rest = line.trim_start_matches(character);
    let length = line.len() - rest.len();
    let labelled = rest.starts_with(' ') && !matches!(marker, Marker::Separator);
    let ends = labelled || matches!(rest, "" | "\n" | "\r\n");
    (length >= MARKER_LENGTH && ends).then_some((marker, length))
}

/// Where a line starts.
#[derive(Clone, Copy)]
struct LineStart {
    byte: usize,
    row: usize,
}

impl LineStart {
    /// The lines from this one up to `end`.
    fn to(self, end: Self) -> Range {
        Range {
            start_byte: self.byte,
            end_byte: end.byte,
            start_point: Point::new(self.row, 0),
            end_point: Point::new(end.row, 0),
        }
    }
}

/// A conflict whose last marker is still to come.
struct Unclosed {
    /// How often its markers repeat their character.
    length: usize,
    start: LineStart,
    ours: LineStart,
    ours_end: Option<LineStart>,
    theirs: Option<LineStart>,
}

/// The merge conflicts in `text`, in order. A set of markers with one
/// missing is none. A longer marker inside a conflict is part of its text:
/// git lengthens the markers of a conflict it nests in another.
#[must_use]
pub fn find(text: &str) -> Vec<Conflict> {
    let mut found = Vec::new();
    let mut unclosed: Option<Unclosed> = None;
    let mut next = LineStart { byte: 0, row: 0 };
    for (row, content) in text.split_inclusive('\n').enumerate() {
        let line = next;
        next = LineStart {
            byte: line.byte + content.len(),
            row: row + 1,
        };
        let Some((marker, length)) = marker(content) else {
            continue;
        };
        match (marker, unclosed.as_mut()) {
            (Marker::Open, Some(conflict)) if length > conflict.length => {}
            (Marker::Open, _) => {
                unclosed = Some(Unclosed {
                    length,
                    start: line,
                    ours: next,
                    ours_end: None,
                    theirs: None,
                });
            }
            (_, None) => {}
            (_, Some(conflict)) if length != conflict.length => {}
            (Marker::Base, Some(conflict)) => {
                conflict.ours_end.get_or_insert(line);
            }
            (Marker::Separator, Some(conflict)) => {
                conflict.ours_end.get_or_insert(line);
                conflict.theirs.get_or_insert(next);
            }
            (Marker::Close, Some(conflict)) => {
                if let (Some(ours_end), Some(theirs)) = (conflict.ours_end, conflict.theirs) {
                    found.push(Conflict {
                        whole: conflict.start.to(next),
                        ours: conflict.ours.to(ours_end),
                        theirs: theirs.to(line),
                    });
                }
                unclosed = None;
            }
        }
    }
    found
}

/// The ranges of a text to parse when `sides` of each of its `conflicts`
/// are read: everything but the markers, the bases and the side left out.
pub(crate) fn code_ranges(conflicts: &[Conflict], sides: Sides) -> Vec<Range> {
    let mut ranges = Vec::new();
    // What a parser reads when it is given no ranges.
    let mut rest = Range {
        start_byte: 0,
        end_byte: usize::MAX,
        start_point: Point::new(0, 0),
        end_point: Point::new(usize::MAX, usize::MAX),
    };
    for conflict in conflicts {
        ranges.push(Range {
            end_byte: conflict.whole.start_byte,
            end_point: conflict.whole.start_point,
            ..rest
        });
        match sides {
            Sides::Both => ranges.extend([conflict.ours, conflict.theirs]),
            Sides::One(side) => ranges.push(conflict.side(side)),
        }
        rest.start_byte = conflict.whole.end_byte;
        rest.start_point = conflict.whole.end_point;
    }
    ranges.push(rest);
    ranges
}

/// The side of its `conflicts` that a parse of a text left out, by the
/// ranges it `read`. `None` where it read both, or the text as written.
pub(crate) fn left_out(conflicts: &[Conflict], read: &[Range]) -> Option<Side> {
    let conflict = conflicts.first()?;
    match (
        read.contains(&conflict.ours),
        read.contains(&conflict.theirs),
    ) {
        (true, false) => Some(Side::Theirs),
        (false, true) => Some(Side::Ours),
        _ => None,
    }
}

/// Two functions added at one place, which share the brace after the
/// conflict: a parse reads ours and leaves out lines 7 to 8, which define
/// `theirs`.
#[cfg(any(test, feature = "test-fixtures"))]
pub const UNREAD_THEIRS_FIXTURE: &str = "\
fn shared() {}

<<<<<<< HEAD
fn ours() {
    shared();
=======
fn theirs() {
    shared();
>>>>>>> topic
}
";

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{UNREAD_THEIRS_FIXTURE, find};
    use crate::lang::outline_language;
    use crate::lines::{LineRange, line_of, lines_between};
    use crate::outline::{Outline, heading_level, outline_entries, parse_markdown};
    use crate::parsed::{Parsed, parse};
    use crate::types::{Lang, OutlineEntry};

    /// The definitions of `text` with their first and last lines, outer ones
    /// first.
    fn definitions(text: &str, lang: Lang) -> Vec<(String, u32, u32)> {
        fn add(entries: Vec<OutlineEntry>, out: &mut Vec<(String, u32, u32)>) {
            for entry in entries {
                out.push((entry.name, entry.start_line, entry.end_line));
                add(entry.children, out);
            }
        }
        let mut out = Vec::new();
        add(outline_entries(&parse(text, lang)), &mut out);
        out
    }

    /// The definitions of `text`, with either line ending.
    #[track_caller]
    fn assert_defines(lang: Lang, text: &str, expected: &[(&str, u32, u32)]) {
        for text in [text, &text.replace('\n', "\r\n")] {
            let found = definitions(text, lang);
            let found: Vec<_> = found.iter().map(|(n, a, b)| (n.as_str(), *a, *b)).collect();
            assert_eq!(found, expected, "{lang:?}\n{text}");
        }
    }

    /// The first and last line of each conflict in `text`, and its sides.
    fn conflicts(text: &str) -> Vec<(u32, u32, &str, &str)> {
        let conflicts = find(text).into_iter().map(|c| {
            let whole = lines_between(c.whole.start_point, c.whole.end_point);
            let side = |r: tree_sitter::Range| &text[r.start_byte..r.end_byte];
            (whole.first(), whole.last(), side(c.ours), side(c.theirs))
        });
        conflicts.collect()
    }

    #[test]
    fn a_conflict_is_a_complete_set_of_markers_in_order() {
        let one = |ours, theirs| vec![(1, 5, ours, theirs)];
        for (text, expected) in [
            ("<<<<<<< a\n1\n=======\n2\n>>>>>>> b\n", one("1\n", "2\n")),
            (
                "<<<<<<<\r\n1\r\n=======\r\n2\r\n>>>>>>>",
                one("1\r\n", "2\r\n"),
            ),
            ("<<<<<<< a\n||||||| o\n0\n=======\n>>>>>>> b\n", one("", "")),
            // The first separator ends ours: a later one is text of theirs.
            (
                "<<<<<<< a\n=======\nTitle\n=======\n>>>>>>> b\n",
                one("", "Title\n=======\n"),
            ),
            // Longer markers: a set of their own, or text of the conflict.
            (
                "<<<<<<<<< a\n1\n=========\n2\n>>>>>>>>> b\n",
                one("1\n", "2\n"),
            ),
            (
                "<<<<<<< a\n1\n||||||| o\n<<<<<<<<< c\n3\n=========\n4\n>>>>>>>>> d\n=======\n2\n>>>>>>> b\n",
                vec![(1, 11, "1\n", "2\n")],
            ),
            // A set that stops short ends where the next begins.
            (
                "<<<<<<< a\n1\n=======\n<<<<<<< a\n2\n=======\n3\n>>>>>>> b\n",
                vec![(4, 8, "2\n", "3\n")],
            ),
            ("<<<<<<< a\n1\n=======\n2\n", vec![]),
            ("<<<<<<< a\n1\n>>>>>>> b\n=======\n", vec![]),
            ("1\n=======\n2\n>>>>>>> b\n", vec![]),
            ("Title\n=======\n", vec![]),
            (" <<<<<<< a\n1\n=======\n2\n>>>>>>> b\n", vec![]),
            ("<<<<<< a\n1\n======\n2\n>>>>>> b\n", vec![]),
            ("<<<<<<<a\n1\n=======\n2\n>>>>>>> b\n", vec![]),
            ("<<<<<<< a\n1\n======= x\n2\n>>>>>>> b\n", vec![]),
        ] {
            assert_eq!(conflicts(text), expected, "{text}");
        }
    }

    const RUST: &str = "\
fn one() {
<<<<<<< HEAD
    let a = \"it's\";
=======
    let b = 2;
>>>>>>> topic
}

struct S;

impl S {
    fn two(&self) {}
}
";

    const PYTHON_DIFF3: &str = "\
class A:
    def one(self):
<<<<<<< HEAD
        return 1
||||||| 1a2b3c4
        return 0
=======
        return 2
>>>>>>> topic

    def two(self):
        return 2

def three():
    return 3
";

    #[test]
    fn a_conflict_in_a_body_hides_no_definition() {
        assert_defines(
            Lang::Rust,
            RUST,
            &[
                ("one", 1, 7),
                ("S", 9, 9),
                ("impl S", 11, 13),
                ("two", 12, 12),
            ],
        );
        assert_defines(
            Lang::Python,
            PYTHON_DIFF3,
            &[
                ("A", 1, 12),
                ("one", 2, 8),
                ("two", 11, 12),
                ("three", 14, 15),
            ],
        );
    }

    #[test]
    fn a_definition_on_either_side_is_found() {
        assert_defines(
            Lang::Go,
            "package p\n\n<<<<<<< HEAD\nfunc A() {}\n\nfunc B() {}\n||||||| base\nfunc O() {}\n\
             =======\nfunc A() {}\n\nfunc C() {}\n>>>>>>> topic\n\nfunc D() {}\n",
            &[
                ("A", 4, 4),
                ("B", 6, 6),
                ("A", 10, 10),
                ("C", 12, 12),
                ("D", 15, 15),
            ],
        );
    }

    /// Both sides open a block that the text after the conflict closes once.
    #[test]
    fn sides_that_do_not_read_together_are_read_as_ours() {
        assert_defines(
            Lang::JavaScript,
            "function a() {\n<<<<<<< HEAD\n  if (x) {\n=======\n  while (y) {\n>>>>>>> topic\n\
             \x20   g();\n  }\n}\n\nfunction b() {}\n",
            &[("a", 1, 9), ("b", 11, 11)],
        );
        assert_defines(
            Lang::Rust,
            "<<<<<<< HEAD\nfn a(x: u8) {\n=======\nfn a(x: u16) {\n>>>>>>> topic\n    x;\n}\n\nfn b() {}\n",
            &[("a", 2, 7), ("b", 9, 9)],
        );
    }

    /// Ours lost the brace that closes `a`.
    #[test]
    fn sides_are_read_as_theirs_where_ours_is_broken() {
        assert_defines(
            Lang::Go,
            "package p\n\nfunc a() {\n<<<<<<< HEAD\n\tif x {\n=======\n\tf()\n>>>>>>> topic\n}\n\nfunc b() {}\n",
            &[("a", 3, 9), ("b", 11, 11)],
        );
    }

    /// An outline names the side the parse left out, ours or theirs, where it
    /// holds a definition, or in a test file a case.
    #[test]
    fn an_outline_names_the_sides_left_out_that_hold_more() {
        let read_as_theirs = "package p\n\nfunc a() {\n<<<<<<< HEAD\n}\n\nfunc c() {\n\tif x {\n\
                              =======\n\tf()\n>>>>>>> topic\n}\n";
        let cases = "<<<<<<< HEAD\nit('a', () => {\n  f();\n=======\nit('b', () => {\n  g();\n\
                     >>>>>>> topic\n});\n";
        let import = "<<<<<<< HEAD\n=======\nuse std::fmt;\n>>>>>>> topic\n";
        for (name, lang, text, side) in [
            (
                "a.rs",
                Lang::Rust,
                UNREAD_THEIRS_FIXTURE,
                LineRange::new(7, 8),
            ),
            ("a.go", Lang::Go, read_as_theirs, LineRange::new(5, 8)),
            ("a.test.js", Lang::JavaScript, cases, LineRange::new(5, 6)),
            ("a.js", Lang::JavaScript, cases, None),
            ("a.rs", Lang::Rust, RUST, None),
            (
                "a.rs",
                Lang::Rust,
                &format!("{UNREAD_THEIRS_FIXTURE}{import}"),
                LineRange::new(7, 8),
            ),
        ] {
            let outline = Outline::of(&parse(text, lang), Path::new(name));
            assert_eq!(outline.unread_sides, Vec::from_iter(side), "{name}\n{text}");
        }
    }

    /// The string ends on the last marker's line, so a parse without the
    /// markers would lose what follows.
    #[test]
    fn markers_in_a_string_of_a_text_that_parses_are_its_text() {
        assert_defines(
            Lang::Rust,
            "const T: &str = r\"\n<<<<<<< a\n1\n=======\n2\n>>>>>>> b\";\n\nfn f() {}\n",
            &[("T", 1, 6), ("f", 8, 8)],
        );
    }

    /// Every grammar gives an outline of every text one line short of a
    /// conflict, however its characters fall on the lines left out.
    #[test]
    fn no_grammar_fails_on_a_broken_conflict() {
        for text in [RUST, PYTHON_DIFF3] {
            let text = text.replace("return 0", "'é→🦀").replace("b = 2", "'é→🦀");
            let lines: Vec<&str> = text.split_inclusive('\n').collect();
            for cut in 0..=lines.len() {
                let kept = lines.iter().enumerate().filter(|(row, _)| *row != cut);
                let text: String = kept.map(|(_, line)| *line).collect();
                for &lang in Lang::ALL {
                    if outline_language(lang).is_some() {
                        let parsed = Parsed::new(text.clone(), lang).expect("a tree");
                        let _ = outline_entries(&parsed);
                    }
                }
            }
        }
    }

    #[test]
    fn a_signature_holds_what_was_read_and_no_marker() {
        let signature = |text: &str| {
            let mut entries = outline_entries(&parse(text, Lang::Python));
            entries.swap_remove(0).signature.expect("a signature")
        };
        assert_eq!(
            signature(
                "def f(\n<<<<<<< HEAD\n    a: int,\n=======\n    b: int,\n>>>>>>> topic\n):\n    pass\n"
            ),
            "def f(a: int, b: int)"
        );
        assert_eq!(
            signature(
                "def f(a):\n<<<<<<< HEAD\n    return 1\n=======\n    return 2\n>>>>>>> topic\n"
            ),
            "def f(a)"
        );
    }

    #[test]
    fn a_marker_makes_no_heading() {
        let text =
            "# Top\n\n<<<<<<< HEAD\nours\n=======\n## Theirs\n>>>>>>> topic\n\nTitle\n=======\n";
        let tree = parse_markdown(text).unwrap();
        let mut headings = Vec::new();
        let mut nodes = vec![tree.root_node()];
        while let Some(node) = nodes.pop() {
            if let Some(level) = heading_level(node) {
                headings.push((line_of(node), level));
            }
            nodes.extend(node.children(&mut node.walk()));
        }
        headings.sort_unstable();
        assert_eq!(headings, [(1, 1), (6, 2), (9, 1)]);
    }
}

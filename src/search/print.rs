//! Writes a search answer as text. It takes only the answer: every read
//! happened in `enrich`, so printing touches no file.

use std::fmt::Write;
use std::path::Path;

use grep_regex::RegexMatcher;
use tilth_core::search::callees::ResolvedCallee;

use super::alloc::Block;
use super::answer::{Body, Calls, Entry, Fence, FenceLine, Outline, Preview, Shown, Siblings};
use super::window;
use crate::format::{self, rel};
use crate::types::{Hit, HitKind, SearchResult};

/// `entries`, each as a block the budget fit can keep whole, keep without
/// its source, or drop.
pub(super) fn entries(
    out: &mut String,
    entries: &[Entry<'_>],
    facts: &SearchResult,
    blocks: &mut Vec<Block>,
) {
    for entry in entries {
        let start = out.len();
        match &entry.shown {
            Shown::One {
                hit,
                scope,
                preview,
            } => {
                let path = rel(&hit.path, &facts.scope);
                heading(out, hit, scope.as_deref(), &path);
                if let Some(preview) = preview {
                    preview_lines(out, preview, hit, &facts.hits);
                }
                let body_start = out.len();
                if let Some(body) = &entry.body {
                    source(out, body, hit, &path, facts);
                }
                let shown = match (&entry.body, hit.range()) {
                    (Some(Body::Source { .. }), Some((start, _))) => {
                        Some((hit.path.clone(), start))
                    }
                    _ => None,
                };
                blocks.push(Block {
                    value: i64::from(hit.weight()),
                    start,
                    body_start,
                    end: out.len(),
                    shown,
                });
            }
            Shown::Group {
                hits,
                scope,
                outline,
            } => {
                group(out, hits, scope.as_deref(), &facts.scope);
                if let Some(outline) = outline {
                    outline_lines(out, outline);
                }
                // A group holds only usages, which weigh nothing.
                blocks.push(Block {
                    value: 0,
                    start,
                    body_start: out.len(),
                    end: out.len(),
                    shown: None,
                });
            }
        }
    }
}

/// The `###` line of one hit: its place and what it is.
fn heading(out: &mut String, hit: &Hit, scope: Option<&str>, path: &str) {
    let _ = match (&hit.kind, hit.range()) {
        (HitKind::Usage, _) => {
            let _ = write!(out, "\n\n### {path}:{} [usage", hit.line);
            in_scope(out, scope);
            write!(out, "]")
        }
        (HitKind::Impl { .. }, Some((start, end))) => {
            write!(out, "\n\n### {path}:{start}-{end} [impl]")
        }
        (_, Some((start, end))) => write!(out, "\n\n### {path}:{start}-{end} [definition]"),
        (_, None) => write!(out, "\n\n### {path}:{} [definition]", hit.line),
    };
}

/// The `###` line of usages collapsed into one entry.
fn group(out: &mut String, hits: &[&Hit], scope: Option<&str>, root: &Path) {
    let first = hits[0];
    let lines: Vec<u32> = hits.iter().map(|h| h.line).collect();
    let _ = write!(
        out,
        "\n\n### {}:{} [{} usages",
        rel(&first.path, root),
        line_list(&lines),
        hits.len()
    );
    in_scope(out, scope);
    out.push(']');
}

/// ` in function foo`, when a usage has a scope around it.
fn in_scope(out: &mut String, scope: Option<&str>) {
    if let Some(scope) = scope {
        let _ = write!(out, " in {scope}");
    }
}

/// The lines under a hit's heading.
fn preview_lines(out: &mut String, preview: &Preview, hit: &Hit, hits: &RegexMatcher) {
    match preview {
        Preview::Line => {
            let _ = write!(
                out,
                "\n-> [{}]   {}",
                hit.line,
                window::line(&hit.text, Some(hits))
            );
        }
        Preview::Outline(outline) => outline_lines(out, outline),
        Preview::Section { lines, more } => {
            out.push('\n');
            for line in lines {
                let _ = writeln!(out, "{}", window::line(line, Some(hits)));
            }
            if *more > 0 {
                let _ = write!(
                    out,
                    "… ({more} more {} — pass --expand to see the full section)",
                    format::noun(*more, "line", "lines")
                );
            }
        }
    }
}

/// Outline lines, the one that holds the hit marked with `->`.
fn outline_lines(out: &mut String, outline: &Outline) {
    for (i, line) in outline.lines.iter().enumerate() {
        let mark = if i == outline.at { "->" } else { " " };
        let _ = write!(out, "\n{mark} {line}");
    }
}

/// The source under `hit`, or the pointer to where it is shown above.
fn source(out: &mut String, body: &Body, hit: &Hit, path: &str, facts: &SearchResult) {
    match body {
        Body::Above {
            range: (start, end),
        } => {
            let _ = write!(
                out,
                "\n\n[shown above] {path}:{start}-{end} {}",
                window::line(&hit.text, Some(&facts.hits))
            );
        }
        Body::Source {
            fence: code,
            calls: called,
            siblings: members,
        } => {
            out.push('\n');
            fence(out, code, path, &facts.hits);
            calls(out, called, &facts.scope);
            siblings(out, members, path);
        }
    }
}

/// `fence` as a code block labelled `path:start-end`, each line numbered.
pub(super) fn fence(out: &mut String, fence: &Fence, path: &str, hits: &RegexMatcher) {
    let (start, end) = fence.range;
    let _ = write!(out, "\n```{path}:{start}-{end}");
    for line in &fence.lines {
        let _ = match line {
            FenceLine::Code(n, text) => {
                write!(out, "\n{n:>4} | {}", window::line(text, Some(hits)))
            }
            FenceLine::Gap(skipped) => write!(out, "\n       ... ({skipped} lines omitted)"),
        };
    }
    out.push_str("\n```");
}

/// The `-- calls --` footer: each callee, and under it the ones it calls.
fn calls(out: &mut String, calls: &Calls, root: &Path) {
    if calls.nodes.is_empty() {
        return;
    }
    out.push_str("\n\n-- calls --");
    for node in &calls.nodes {
        callee(out, "\n  ", &node.callee, root);
        for child in &node.children {
            callee(out, "\n    -> ", child, root);
        }
        if let Some(more) = format::and_more(node.children_found, node.children.len()) {
            let _ = write!(out, "\n    ... {more}");
        }
    }
    if let Some(more) = format::and_more(calls.found, calls.nodes.len()) {
        let _ = write!(out, "\n  ... {more}");
    }
}

/// One callee row: its name, place and signature.
fn callee(out: &mut String, lead: &str, callee: &ResolvedCallee, root: &Path) {
    let _ = write!(
        out,
        "{lead}{}  {}:{}-{}",
        callee.name,
        rel(&callee.file, root),
        callee.start_line,
        callee.end_line
    );
    if let Some(signature) = &callee.signature {
        let _ = write!(out, "  {signature}");
    }
}

/// The `-- siblings --` footer: the members of the parent the definition
/// at `path` uses.
fn siblings(out: &mut String, siblings: &Siblings, path: &str) {
    if siblings.rows.is_empty() {
        return;
    }
    out.push_str("\n\n-- siblings --");
    for s in &siblings.rows {
        let _ = write!(
            out,
            "\n  {}  {path}:{}-{}  {}",
            s.name, s.start_line, s.end_line, s.signature,
        );
    }
    if let Some(more) = format::and_more(siblings.found, siblings.rows.len()) {
        let _ = write!(out, "\n  ... {more}");
    }
}

/// Line numbers, comma-separated, a run of three or more as a range:
/// `[50, 55, 56, 57, 58, 63]` is `50,55-58,63`.
fn line_list(lines: &[u32]) -> String {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for &line in lines {
        match runs.last_mut() {
            Some((_, end)) if line == *end + 1 => *end = line,
            _ => runs.push((line, line)),
        }
    }
    let parts: Vec<String> = runs
        .into_iter()
        .map(|(start, end)| match end - start {
            0 => format!("{start}"),
            1 => format!("{start},{end}"),
            _ => format!("{start}-{end}"),
        })
        .collect();
    parts.join(",")
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: tests read the files they check directly"
)]
mod tests {
    use std::time::SystemTime;

    use tilth_core::cache::OutlineCache;
    use tilth_core::index::bloom::BloomFilterCache;
    use tilth_core::search::walk::{Walk, WalkConfig};

    use super::*;
    use crate::search::{content, enrich::Reader};

    /// The printer takes only the answer: its source names no file read, no
    /// cache, no index and no walk.
    #[test]
    fn the_printer_reads_nothing() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/search/print.rs");
        let source = std::fs::read_to_string(path).unwrap();
        let code = &source[..source.find("#[cfg(test)]").unwrap()];
        for name in [
            "std::fs",
            "tilth_core::source",
            "OutlineCache",
            "BloomFilterCache",
            "walk",
        ] {
            assert!(!code.contains(name), "print.rs names `{name}`");
        }
    }

    #[test]
    fn grouped_usages_print_under_an_h3_heading() {
        let usage = |line| {
            Hit::new(
                Path::new("/r/a.ts"),
                line,
                "  doThing();",
                false,
                5,
                SystemTime::now(),
                HitKind::Usage,
            )
        };
        let hits = [usage(2), usage(3), usage(4), usage(9)];
        let mut out = String::new();
        group(
            &mut out,
            &hits.iter().collect::<Vec<_>>(),
            Some("function host"),
            Path::new("/r"),
        );
        assert_eq!(out, "\n\n### a.ts:2-4,9 [4 usages in function host]");
    }

    /// Each entry is one block, weighed by its hit, whose offsets the fit
    /// can slice the printed text at.
    #[test]
    fn each_entry_prints_as_a_block_the_fit_can_slice() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.rs");
        std::fs::write(&p, "fn alpha() {}\nfn beta() {}\nfn gamma() {}\n").unwrap();
        let def = |line: u32, weight: u16, name: &str| {
            let kind = HitKind::Definition {
                name: name.to_string(),
                range: Some((line, line)),
                weight,
            };
            Hit::new(
                &p,
                line,
                &format!("fn {name}()"),
                true,
                3,
                SystemTime::now(),
                kind,
            )
        };
        let hits = [def(1, 30, "alpha"), def(2, 10, "beta"), def(3, 50, "gamma")];
        let walk = Walk::new(tmp.path(), WalkConfig::default());
        let facts = content::search("fn", walk, false, None, false).unwrap();
        let (cache, bloom) = (OutlineCache::new(), BloomFilterCache::new());
        let entries = Reader::new(0, &cache, &bloom).entries(&hits.iter().collect::<Vec<_>>());

        let mut out = String::from("HEADER");
        let mut blocks = Vec::new();
        super::entries(&mut out, &entries, &facts, &mut blocks);

        let values: Vec<i64> = blocks.iter().map(|b| b.value).collect();
        assert_eq!(values, [30, 10, 50]);
        let mut cursor = "HEADER".len();
        for b in &blocks {
            assert!(cursor <= b.start && b.start < b.end && b.end <= out.len());
            assert!((b.start..=b.end).contains(&b.body_start));
            assert!(out.is_char_boundary(b.start) && out.is_char_boundary(b.end));
            cursor = b.end;
        }
    }
}

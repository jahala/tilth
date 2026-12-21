//! Reads what a search's hits show: outlines, bodies, callees, siblings,
//! Markdown sections and the file overview. Every read a search answer
//! needs past `find` happens here; `print` reads nothing.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tilth_core::cache::OutlineCache;
use tilth_core::index::bloom::BloomFilterCache;
use tilth_core::lang::detect_file_type_with_content;
use tilth_core::search::callees;
use tilth_core::search::walk::Walk;
use tilth_core::types::{FileType, Lang};

use crate::read;
use crate::types::{estimate_tokens, Hit, HitKind, SearchResult};

use super::answer::{
    Body, Calls, Entry, Facet, Fence, FenceLine, Layout, Outline, Overview, Part, Preview, Shown,
    Siblings,
};
use super::{facets, siblings, strip, truncate, Query, ShownBody};

/// Below this many tokens a file is shown whole when a hit in it expands.
const EXPAND_FULL_FILE_THRESHOLD: u64 = 800;
/// How many callees an expanded definition lists before it counts the rest.
pub(super) const CALLS_SHOWN: usize = 8;
/// How many second-hop callees an expanded definition lists across all its
/// callees before each one counts the rest.
pub(super) const CHILDREN_SHOWN: usize = 15;
/// How many sibling members an expanded definition lists before it counts
/// the rest.
pub(super) const SIBLINGS_SHOWN: usize = 6;
/// How many lines of a Markdown heading's section show under it. A longer
/// section counts the rest.
const MARKDOWN_PREVIEW_MAX_LINES: usize = 40;
/// Below this many lines a file shows a hit's own line, not the outline
/// around it.
const OUTLINE_MIN_LINES: u32 = 50;

/// The answer to one search: the overview of a file its query names, then
/// its hits, faceted when there are more than five.
pub(super) fn enrich<'a>(
    found: &'a SearchResult,
    query: &Query<'_>,
    cache: &OutlineCache,
    bloom: &BloomFilterCache,
) -> Part<'a> {
    let mut reader = Reader::new(query.expand, cache, bloom);
    let overview = overview(&found.query, &found.matches, query.walk, cache);
    let layout = if found.matches.len() > 5 {
        let [definitions, implementations, tests, local, cross] = facets::facet(&found.matches);
        let tests = Facet {
            hits: tests.len(),
            entries: tests
                .into_iter()
                .map(|hit| Entry {
                    shown: Shown::Test(hit),
                    body: None,
                })
                .collect(),
        };
        Layout::Faceted([
            reader.facet(&definitions),
            reader.facet(&implementations),
            tests,
            reader.facet(&local),
            reader.facet(&cross),
        ])
    } else {
        Layout::Linear(reader.entries(&found.matches.iter().collect::<Vec<_>>()))
    };
    Part {
        facts: found,
        overview,
        layout,
    }
}

/// Reads what the entries of one answer show. The expansion slots and the
/// bodies shown are the answer's, shared by all its entries. Nothing here
/// outlives the answer: the server cannot know what a reader still holds
/// from an earlier call (#434).
pub(super) struct Reader<'r> {
    cache: &'r OutlineCache,
    bloom: &'r BloomFilterCache,
    /// How many more hits may show their source.
    left: usize,
    /// The files a hit has shown the source of. When an entry list spans
    /// several files, a file shows the source of one hit only.
    files: HashSet<PathBuf>,
    /// The definitions whose body the answer shows above the next entry. A
    /// later hit of one points up at it instead of repeating it.
    pub(super) shown: HashSet<ShownBody>,
}

impl<'r> Reader<'r> {
    /// A reader that lets the first `expand` hits show their source.
    pub(super) fn new(expand: usize, cache: &'r OutlineCache, bloom: &'r BloomFilterCache) -> Self {
        Self {
            cache,
            bloom,
            left: expand,
            files: HashSet::new(),
            shown: HashSet::new(),
        }
    }

    /// One name's part of a several-name answer: its hits in rank order,
    /// with no overview and no facets.
    pub(super) fn several<'a>(&mut self, found: &'a SearchResult) -> Part<'a> {
        Part {
            facts: found,
            overview: None,
            layout: Layout::Linear(self.entries(&found.matches.iter().collect::<Vec<_>>())),
        }
    }

    /// The facet of `hits`: its entries, and how many hits it holds.
    fn facet<'a>(&mut self, hits: &[&'a Hit]) -> Facet<'a> {
        Facet {
            hits: hits.len(),
            entries: self.entries(hits),
        }
    }

    /// The entries of `hits`, in their order: each definition alone, and
    /// consecutive usages in one outline entry of a file as one group.
    pub(super) fn entries<'a>(&mut self, hits: &[&'a Hit]) -> Vec<Entry<'a>> {
        let several_files = hits
            .first()
            .is_some_and(|first| hits.iter().any(|h| h.path != first.path));
        self.groups(hits)
            .into_iter()
            .map(|group| match group[..] {
                [hit] => self.one(hit, several_files),
                _ => self.group(group),
            })
            .collect()
    }

    /// `hits` in groups: consecutive usages by (path, enclosing outline
    /// entry), and each definition on its own. A definition already seen at
    /// the same line, range and name is dropped: two grammar nodes can name
    /// one definition, as a C `typedef struct` does.
    fn groups<'a>(&self, hits: &[&'a Hit]) -> Vec<Vec<&'a Hit>> {
        let mut groups: Vec<Vec<&Hit>> = Vec::new();
        let mut seen_defs = HashSet::new();
        for &hit in hits {
            if hit.is_definition() {
                if seen_defs.insert((hit.path.as_path(), hit.line, hit.range(), hit.name())) {
                    groups.push(vec![hit]);
                }
                continue;
            }
            if let Some(last) = groups.last_mut() {
                let prev = last[0];
                if !prev.is_definition()
                    && prev.path == hit.path
                    && hit.file_lines >= OUTLINE_MIN_LINES
                {
                    let prev_idx = enclosing_outline_idx(&prev.path, prev.line, self.cache);
                    if prev_idx.is_some()
                        && prev_idx == enclosing_outline_idx(&hit.path, hit.line, self.cache)
                    {
                        last.push(hit);
                        continue;
                    }
                }
            }
            groups.push(vec![hit]);
        }
        groups
    }

    /// Usages collapsed into one entry, under the scope and outline of the
    /// first.
    fn group<'a>(&self, hits: Vec<&'a Hit>) -> Entry<'a> {
        let first = hits[0];
        let shown = Shown::Group {
            scope: scope_label(&first.path, first.line, self.cache),
            outline: outline_around(&first.path, first.line, self.cache),
            hits,
        };
        Entry { shown, body: None }
    }

    /// One hit: its scope, its preview and, while slots are left, its source.
    fn one<'a>(&mut self, hit: &'a Hit, several_files: bool) -> Entry<'a> {
        let scope = match hit.kind {
            HitKind::Usage => scope_label(&hit.path, hit.line, self.cache),
            _ => None,
        };
        // A heading's line is just the query, so its section shows instead,
        // at a fixed cost that spends no slot.
        if let Some(section) = section(hit) {
            let shown = Shown::One {
                hit,
                scope,
                preview: Some(section),
            };
            return Entry { shown, body: None };
        }

        let above = hit
            .range()
            .filter(|&(start, _)| self.left > 0 && self.shown.contains(&(hit.path.clone(), start)));
        let read_whole = within_parse_limit(&hit.path);
        let file_shown = several_files && self.files.contains(&hit.path);
        let source = self.left > 0 && read_whole && !file_shown;
        // A fence holds the hit's line, so the line is not printed above it.
        let line = (above.is_some() || !source).then_some(Preview::Line);
        let preview = if hit.file_lines < OUTLINE_MIN_LINES {
            line
        } else {
            outline_around(&hit.path, hit.line, self.cache)
                .map(Preview::Outline)
                .or(line)
        };
        let body = match above {
            Some(range) => Some(Body::Above { range }),
            None if source => self.source(hit),
            None => None,
        };
        Entry {
            shown: Shown::One {
                hit,
                scope,
                preview,
            },
            body,
        }
    }

    /// The source of `hit`, with what a definition calls and the members of
    /// its parent it uses. Spends a slot; `None` when the file cannot be
    /// read.
    fn source(&mut self, hit: &Hit) -> Option<Body> {
        let content = tilth_core::source::read_source(&hit.path).ok().flatten()?;
        let file_type = detect_file_type_with_content(&hit.path, &content);
        let fence = fence(hit, &content, file_type);
        let (calls, siblings) = match (hit.range(), file_type) {
            (Some(range), FileType::Code(lang)) => (
                self.calls(hit, &content, lang),
                siblings(hit, &content, lang, range),
            ),
            _ => Default::default(),
        };
        if let Some((start, _)) = hit.range() {
            self.shown.insert((hit.path.clone(), start));
        }
        self.left -= 1;
        self.files.insert(hit.path.clone());
        Some(Body::Source {
            fence,
            calls,
            siblings,
        })
    }

    /// The functions the definition `hit` calls, other files' first, each
    /// with the ones it calls in turn.
    fn calls(&self, hit: &Hit, content: &str, lang: Lang) -> Calls {
        let names = callees::extract_callee_names(content, lang, hit.range());
        if names.is_empty() {
            return Calls::default();
        }
        let first_hop = callees::resolve_callees(&names, &hit.path, content, self.bloom);
        let mut shown: Vec<_> = first_hop
            .iter()
            .filter(|c| hit.name() != Some(c.name.as_str()))
            .cloned()
            .collect();
        let found = shown.len();
        if found > CALLS_SHOWN {
            shown.sort_by_key(|c| i32::from(c.file == hit.path));
            shown.truncate(CALLS_SHOWN);
        }
        // The second hop only under the callees shown, so a hidden one
        // spends none of the budget.
        let nodes = callees::resolve_second_hops(shown, &first_hop, self.bloom, CHILDREN_SHOWN);
        Calls { nodes, found }
    }
}

/// The members of the parent of the definition `hit` that its `range` uses,
/// methods first.
fn siblings(hit: &Hit, content: &str, lang: Lang, range: (u32, u32)) -> Siblings {
    let entries = tilth_core::lang::outline::get_outline_entries(content, lang);
    let Some(parent) = siblings::find_parent_entry(&entries, hit.line) else {
        return Siblings::default();
    };
    let refs: Vec<String> = siblings::extract_sibling_references(content, lang, range)
        .into_iter()
        .filter(|r| hit.name() != Some(r.as_str()))
        .collect();
    let mut rows = siblings::resolve_siblings(&refs, &parent.children);
    let found = rows.len();
    rows.truncate(SIBLINGS_SHOWN);
    Siblings { rows, found }
}

/// The first lines of the section a Markdown heading `hit` opens. `None`
/// for any other hit, or when the section has no body or cannot be read.
fn section(hit: &Hit) -> Option<Preview> {
    let HitKind::Heading {
        section: (heading, end),
        ..
    } = hit.kind
    else {
        return None;
    };
    let content = tilth_core::source::read_source(&hit.path).ok().flatten()?;
    let lines: Vec<&str> = content.lines().collect();
    // The section is 1-indexed and inclusive; its body starts on the line
    // after the heading.
    let (start, end) = (heading as usize, (end as usize).min(lines.len()));
    if start >= end {
        return None;
    }
    let body = &lines[start..end];
    let shown = body.len().min(MARKDOWN_PREVIEW_MAX_LINES);
    Some(Preview::Section {
        lines: body[..shown].iter().map(|&line| line.to_owned()).collect(),
        more: body.len() - shown,
    })
}

/// The fence of `hit` in `content`: the whole file when it is small, else
/// the definition's range or ten lines either side of a usage. A definition
/// near the top skips its file's imports. Repeated blank lines collapse to
/// one, and noise (comments, debug lines, the less telling lines of a long
/// definition) is left out, a run of more than three as a gap.
fn fence(hit: &Hit, content: &str, file_type: FileType) -> Fence {
    let lines: Vec<&str> = content.lines().collect();
    let (start, end) = shown_range(hit, content, &lines);

    let range = hit.range();
    let mut noise = strip::strip_noise(content, &hit.path, range);
    if let (Some((def_start, def_end)), FileType::Code(_)) = (range, file_type) {
        if let Some(keep) =
            truncate::select_diverse_lines(content, def_start, def_end, boost_query(hit))
        {
            let keep: HashSet<u32> = keep.into_iter().collect();
            noise.extend((def_start..=def_end).filter(|n| !keep.contains(n)));
        }
    }

    let gap = |skipped: u32| (skipped > 3).then_some(FenceLine::Gap(skipped));
    let mut shown = Vec::new();
    let mut skipped = 0;
    let mut prev_blank = false;
    for n in start..=end {
        let Some(&line) = lines.get((n - 1) as usize) else {
            continue;
        };
        let blank = line.trim().is_empty();
        if blank && prev_blank {
            continue;
        }
        prev_blank = blank;
        if noise.contains(&n) {
            skipped += 1;
            continue;
        }
        shown.extend(gap(std::mem::take(&mut skipped)));
        shown.push(FenceLine::Code(n, line.to_owned()));
    }
    shown.extend(gap(skipped));
    Fence {
        range: (start, end),
        lines: shown,
    }
}

/// The lines a fence of `hit` spans, before any is left out.
fn shown_range(hit: &Hit, content: &str, lines: &[&str]) -> (u32, u32) {
    let total = lines.len() as u32;
    let (start, end) = if estimate_tokens(content.len() as u64) < EXPAND_FULL_FILE_THRESHOLD {
        (1, total)
    } else {
        let (s, e) = hit
            .range()
            .unwrap_or_else(|| (hit.line.saturating_sub(10), hit.line.saturating_add(10)));
        (s.max(1), e.min(total))
    };
    if !hit.is_definition() || start > 5 {
        return (start, end);
    }
    let first_code = (start..=end)
        .map_while(|n| lines.get((n - 1) as usize).map(|line| (n, line.trim())))
        .find(|(_, line)| !line.is_empty() && !is_import(line))
        .map(|(n, _)| n);
    match first_code {
        // Skip only when a line past the imports is left to show.
        Some(n) if n > start => (n, end),
        _ => (start, end),
    }
}

/// Whether a trimmed line imports a module, in any language a fence shows.
fn is_import(line: &str) -> bool {
    [
        "use ", "import ", "from ", "#include", "require(", "require ",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
        || (line.starts_with("const ") && line.contains("= require("))
}

/// The symbol to feed query-aware truncation when expanding a match's body.
///
/// For an impl the user searched for the trait or interface: its label
/// (`"impl Trait for Type"` / `"Type implements Trait"`) never appears
/// verbatim in the body, so boosting on it would be a no-op.
fn boost_query(m: &Hit) -> Option<&str> {
    match &m.kind {
        HitKind::Impl { target, .. } => Some(target),
        _ => m.name(),
    }
}

/// Prefer source languages over their compiled equivalents.
/// Higher value = more likely to be the original source.
fn source_priority(path: &Path) -> u8 {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "ts" | "tsx" => 10,
        "rs" | "go" | "py" | "rb" | "java" | "kt" | "scala" | "swift" | "c" | "cpp" | "h"
        | "cs" | "php" => 9,
        "js" | "jsx" | "mjs" | "cjs" => 7,
        _ => 3,
    }
}

/// Find a basename-matching candidate among already-collected search matches.
fn find_basename_candidate(matches: &[Hit], query_lower: &str) -> Option<PathBuf> {
    let mut candidate: Option<&Path> = None;
    let mut best_priority: u8 = 0;

    for m in matches {
        let Some(stem) = m.path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if stem.to_ascii_lowercase() != query_lower {
            continue;
        }
        let ext = m.path.extension().and_then(|e| e.to_str()).unwrap_or("");
        let is_code = matches!(
            ext,
            "rs" | "ts"
                | "tsx"
                | "js"
                | "jsx"
                | "go"
                | "py"
                | "rb"
                | "java"
                | "c"
                | "cpp"
                | "h"
                | "cs"
                | "swift"
                | "kt"
                | "scala"
                | "php"
        );
        if !is_code {
            if candidate.is_none() {
                candidate = Some(&m.path);
            }
            continue;
        }
        let prio = source_priority(&m.path);
        if prio > best_priority {
            best_priority = prio;
            candidate = Some(&m.path);
        }
    }

    candidate.map(Path::to_path_buf)
}

/// Fallback: lightweight directory walk to find a basename-matching file
/// when it didn't survive ranking/truncation in the match set. It visits the
/// files the search's own walk visits, down to six levels below the scope.
fn find_basename_fallback(walk: Walk<'_>, query_lower: &str) -> Option<PathBuf> {
    let mut candidate: Option<PathBuf> = None;
    let mut best_priority: u8 = 0;

    // The search already ran this walk, so its glob is valid.
    let walker = tilth_core::search::walk::walk_builder(walk)
        .ok()?
        .max_depth(Some(6))
        .build();

    for entry in walker.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if stem.to_ascii_lowercase() != *query_lower {
            continue;
        }
        let prio = source_priority(path);
        if prio > best_priority {
            best_priority = prio;
            candidate = Some(path.to_path_buf());
        }
    }

    candidate
}

/// The file whose name, without its extension, is the query, outlined: a
/// concept query such as `cli` shows `cli.ts` whole before the scattered
/// hits. It is looked for among the hits first, then by a short walk.
fn overview(query: &str, hits: &[Hit], walk: Walk<'_>, cache: &OutlineCache) -> Option<Overview> {
    let query_lower = query.to_ascii_lowercase();
    // Only a single word names a file.
    if query_lower.is_empty() || query.contains(' ') || query.contains("::") {
        return None;
    }
    let path = find_basename_candidate(hits, &query_lower)
        .or_else(|| find_basename_fallback(walk, &query_lower))
        .filter(|path| within_parse_limit(path))?;

    let content = tilth_core::source::read_source(&path).ok().flatten()?;
    let file_type = detect_file_type_with_content(&path, &content);
    let mtime = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    let outline = cache.text_outline(&path, mtime, usize::MAX, |max_lines| {
        read::outline::generate(&path, file_type, &content, max_lines)
    });
    if outline.trim().is_empty() {
        return None;
    }
    Some(Overview {
        lines: content.lines().count(),
        path,
        outline,
    })
}

/// Whether the file at `path` is within the parse limit, so a search may
/// read and parse it whole: to expand a hit, label the Markdown section
/// around it, or outline the file. Text search also finds hits in bigger
/// files, and those show only their line.
fn within_parse_limit(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.len() <= tilth_core::source::MAX_FILE_SIZE)
}

/// The cached outline of a code file within the parse limit.
fn outline(path: &Path, cache: &OutlineCache) -> Option<Arc<str>> {
    if !matches!(tilth_core::lang::detect_file_type(path), FileType::Code(_)) {
        return None;
    }
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    if meta.len() > tilth_core::source::MAX_FILE_SIZE {
        return None;
    }
    // The cache is shared with read and map, so the language comes from the
    // content as theirs does: a `.h` holding C++ is C++.
    Some(cache.text_outline(path, mtime, usize::MAX, |max_lines| {
        // An unreadable file gets an empty outline, so its hits show no
        // outline around them; the hits themselves are reported either way.
        let content = tilth_core::source::read_source(path)
            .ok()
            .flatten()
            .unwrap_or_default();
        let file_type = detect_file_type_with_content(path, &content);
        read::outline::generate(path, file_type, &content, max_lines)
    }))
}

/// The index of the outline line whose range holds `line`.
fn enclosing_outline_idx(path: &Path, line: u32, cache: &OutlineCache) -> Option<usize> {
    let outline = outline(path, cache)?;
    outline.lines().position(|entry| holds(entry, line))
}

/// The outline entry that holds `line`, with two entries either side.
fn outline_around(path: &Path, line: u32, cache: &OutlineCache) -> Option<Outline> {
    let outline = outline(path, cache)?;
    let lines: Vec<&str> = outline.lines().collect();
    let at = lines.iter().position(|entry| holds(entry, line))?;
    let start = at.saturating_sub(2);
    let end = (at + 3).min(lines.len());
    Some(Outline {
        lines: lines[start..end].iter().map(|&l| l.to_owned()).collect(),
        at: at - start,
    })
}

/// Whether the outline line `entry`, as `[20-115] fn run`, spans `line`.
fn holds(entry: &str, line: u32) -> bool {
    extract_line_range(entry).is_some_and(|(s, e)| (s..=e).contains(&line))
}

/// The scope around a usage: `"function foo"` or `"class Bar"` in code,
/// `"§Heading"` in Markdown. `None` at the top level and in other files.
fn scope_label(path: &Path, line: u32, cache: &OutlineCache) -> Option<String> {
    match tilth_core::lang::detect_file_type(path) {
        FileType::Code(_) => {
            let s = tilth_core::search::scope::enclosing_definition_at(path, line, cache)?;
            Some(format!("{} {}", s.kind, s.name))
        }
        FileType::Markdown => markdown_enclosing_scope(path, line),
        _ => None,
    }
}

/// Find the deepest ATX-heading section that encloses `match_line`. Returns
/// the heading text prefixed with `§`. A `# foo` line inside a fenced or
/// indented code block is NOT a heading — the tree-sitter-md block grammar
/// owns that distinction, so we don't need our own fence pre-pass.
fn markdown_enclosing_scope(path: &Path, match_line: u32) -> Option<String> {
    if match_line == 0 || !within_parse_limit(path) {
        return None;
    }
    let content = tilth_core::source::read_source(path).ok().flatten()?;
    let tree = tilth_core::lang::outline::parse_markdown(&content)?;
    let lines: Vec<&str> = content.lines().collect();
    let mut best: Option<(tree_sitter::Node, u32)> = None;
    walk_md_for_enclosing(tree.root_node(), match_line, &mut best);
    let (heading, _) = best?;
    let text = tilth_core::lang::outline::heading_text(heading, &lines);
    if text.is_empty() {
        return None;
    }
    let display: String = if text.chars().count() > 60 {
        let mut s: String = text.chars().take(57).collect();
        s.push_str("...");
        s
    } else {
        text
    };
    Some(format!("§{display}"))
}

fn walk_md_for_enclosing<'a>(
    node: tree_sitter::Node<'a>,
    match_line: u32,
    best: &mut Option<(tree_sitter::Node<'a>, u32)>,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() != "section" {
            continue;
        }
        let start = (child.start_position().row + 1) as u32;
        let end_excl = child.end_position();
        let end = if end_excl.column == 0 {
            end_excl.row as u32
        } else {
            (end_excl.row + 1) as u32
        };
        if match_line < start || match_line > end {
            continue;
        }
        // Section contains match_line. Record its heading if it has one,
        // then recurse to find a deeper section.
        let mut sec_cursor = child.walk();
        if let Some(heading) = child
            .children(&mut sec_cursor)
            .find(|c| c.kind() == "atx_heading")
        {
            // Update best to the *deepest* (largest start_line) match.
            match best {
                Some((_, prev_start)) if *prev_start >= start => {}
                _ => *best = Some((heading, start)),
            }
        }
        walk_md_for_enclosing(child, match_line, best);
    }
}

/// Extract (`start_line`, `end_line`) from an outline entry like "[20-115]" or "[16]".
fn extract_line_range(line: &str) -> Option<(u32, u32)> {
    let trimmed = line.trim();
    if !trimmed.starts_with('[') {
        return None;
    }
    let end = trimmed.find(']')?;
    let range_str = &trimmed[1..end];
    if let Some((a, b)) = range_str.split_once('-') {
        let start: u32 = a.trim().parse().ok()?;
        // Handle import ranges like "[1-]"
        let end: u32 = if b.trim().is_empty() {
            start
        } else {
            b.trim().parse().ok()?
        };
        Some((start, end))
    } else {
        let n: u32 = range_str.trim().parse().ok()?;
        Some((n, n))
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: tests read the files they check directly"
)]
mod tests {
    use std::fmt::Write as _;
    use std::time::SystemTime;

    use super::*;

    /// `hit` read alone as an answer's one entry with `expand` slots, and
    /// the slots left after it.
    fn read_one(hit: &Hit, expand: usize) -> (Entry<'_>, usize) {
        let (cache, bloom) = (OutlineCache::new(), BloomFilterCache::new());
        let mut reader = Reader::new(expand, &cache, &bloom);
        let mut entries = reader.entries(&[hit]);
        assert_eq!(entries.len(), 1);
        (entries.remove(0), reader.left)
    }

    /// The heading hit of a section spanning `section` in `path`.
    fn heading(path: &Path, name: &str, section: (u32, u32)) -> Hit {
        let kind = HitKind::Heading {
            name: name.to_string(),
            section,
        };
        Hit::new(
            path,
            section.0,
            &format!("## {name}"),
            true,
            section.1,
            SystemTime::now(),
            kind,
        )
    }

    /// A Markdown file of a heading on line 1 over 60 body lines.
    fn long_section(dir: &Path) -> PathBuf {
        let path = dir.join("long.md");
        let mut content = String::from("## Big Section\n");
        for i in 0..60 {
            let _ = writeln!(content, "body line {i}");
        }
        std::fs::write(&path, &content).unwrap();
        path
    }

    #[test]
    fn a_usage_reads_the_scope_around_it() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.ts");
        std::fs::write(&p, "class Foo {\n  bar() {\n    const x = 1;\n  }\n}\n").unwrap();
        let hit = Hit::new(
            &p,
            3,
            "    const x = 1;",
            false,
            5,
            SystemTime::now(),
            HitKind::Usage,
        );

        let (entry, _) = read_one(&hit, 0);
        let Shown::One { scope, .. } = entry.shown else {
            panic!("one hit reads as one entry");
        };
        assert_eq!(scope.as_deref(), Some("function Foo.bar"));
    }

    /// A small file's fence holds the hit's line, so the line is not also
    /// shown above it.
    #[test]
    fn a_hit_with_a_fence_shows_its_line_only_in_the_fence() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("small.rs");
        let src = "pub struct Thing;\n\nimpl Thing {\n    pub fn exit_code(&self) -> i32 {\n        0\n    }\n}\n";
        std::fs::write(&p, src).unwrap();
        let kind = HitKind::Definition {
            name: "exit_code".to_string(),
            range: Some((4, 6)),
            weight: 100,
        };
        let line = "    pub fn exit_code(&self) -> i32 {";
        let hit = Hit::new(&p, 4, line, true, 7, SystemTime::now(), kind);

        let (entry, left) = read_one(&hit, 1);
        assert!(matches!(entry.shown, Shown::One { preview: None, .. }));
        let Some(Body::Source { fence, .. }) = entry.body else {
            panic!("the one slot shows the source");
        };
        let shown = fence
            .lines
            .iter()
            .filter(|l| matches!(l, FenceLine::Code(_, text) if text == line))
            .count();
        assert_eq!((shown, left), (1, 0));
    }

    #[test]
    fn a_heading_shows_its_section_up_to_its_end() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("notes.md");
        std::fs::write(
            &p,
            "# Top\n\n## Session 50\n\nFirst paragraph.\n\nSecond line.\n\n## Other\n\nUnrelated.\n",
        )
        .unwrap();

        let hit = heading(&p, "Session 50", (3, 7));
        let (entry, _) = read_one(&hit, 0);
        let Shown::One {
            preview: Some(Preview::Section { lines, more }),
            ..
        } = entry.shown
        else {
            panic!("a heading previews its section");
        };
        assert_eq!(lines, ["", "First paragraph.", "", "Second line."]);
        assert_eq!(more, 0);
    }

    /// The section preview is a fixed-cost preview: it is capped, and it
    /// spends no expansion slot however many are left.
    #[test]
    fn a_long_section_shows_its_first_lines_and_spends_no_slot() {
        let tmp = tempfile::tempdir().unwrap();
        let p = long_section(tmp.path());
        for expand in [0, 5] {
            let hit = heading(&p, "Big Section", (1, 61));
            let (entry, left) = read_one(&hit, expand);
            let Shown::One {
                preview: Some(Preview::Section { lines, more }),
                ..
            } = entry.shown
            else {
                panic!("a heading previews its section");
            };
            assert_eq!(lines.len(), MARKDOWN_PREVIEW_MAX_LINES);
            assert_eq!(
                (lines[0].as_str(), lines[39].as_str()),
                ("body line 0", "body line 39")
            );
            assert_eq!((more, left), (20, expand));
            assert!(entry.body.is_none());
        }
    }

    #[test]
    fn scope_label_code_combines_kind_and_name() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.ts");
        std::fs::write(&p, "class Foo {\n  bar() {\n    const x = 1;\n  }\n}\n").unwrap();
        let cache = OutlineCache::new();
        let label = scope_label(&p, 3, &cache).unwrap();
        assert_eq!(label, "function Foo.bar");
    }

    #[test]
    fn scope_label_markdown_returns_section() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        std::fs::write(
            &p,
            "# Top\n\n## Cost Accounting\n\nsome text\n\nmore text\n",
        )
        .unwrap();
        let cache = OutlineCache::new();
        let label = scope_label(&p, 7, &cache).unwrap();
        assert_eq!(label, "§Cost Accounting");
    }

    #[test]
    fn markdown_scope_truncates_long_headings() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        let long = "x".repeat(80);
        std::fs::write(&p, format!("## {long}\n\nbody\n")).unwrap();
        let label = markdown_enclosing_scope(&p, 3).unwrap();
        // 60-char window means 57 chars + "..." (display starts after the "§").
        assert!(label.starts_with("§"));
        assert!(label.ends_with("..."));
        assert_eq!(label.chars().count(), 1 + 57 + 3);
    }

    #[test]
    fn markdown_scope_returns_none_before_first_heading() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        std::fs::write(&p, "preamble line one\npreamble line two\n").unwrap();
        assert!(markdown_enclosing_scope(&p, 2).is_none());
    }

    /// `#`-prefixed lines inside fenced code blocks are NOT headings, so they
    /// must not become the enclosing scope label of usages on adjacent lines.
    /// Pre-fix this returned `§...` derived from a Python comment inside the
    /// fence; post-fix the AST owns the distinction.
    #[test]
    fn markdown_scope_skips_hashes_inside_fenced_code() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        std::fs::write(
            &p,
            "## Outer\n\nbefore fence\n\n```python\n# fake heading\nx = 1\n```\n\nafter fence\n",
        )
        .unwrap();
        // Line 7 (`x = 1`) is inside the fence; the only real heading is `## Outer`.
        let label = markdown_enclosing_scope(&p, 7).unwrap();
        assert_eq!(label, "§Outer");
    }

    /// `CommonMark` §4.6.1 caps ATX headings at 6 leading `#`s. 7+ hashes is
    /// raw text, not a heading, and must not surface as the enclosing scope.
    /// Pre-AST migration the regex matched `#######` and produced a bogus
    /// `§# Fake Heading 7` label.
    #[test]
    fn markdown_scope_rejects_seven_hash_atx_heading() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        std::fs::write(
            &p,
            "## Real Heading\n\nbody line\n\n####### Fake Heading 7\n\ntrailing line\n",
        )
        .unwrap();
        // Line 5 is the 7-hash line; line 7 is the line after.
        // Both should resolve to the only real heading, "Real Heading".
        assert_eq!(
            markdown_enclosing_scope(&p, 5),
            Some("§Real Heading".to_string())
        );
        assert_eq!(
            markdown_enclosing_scope(&p, 7),
            Some("§Real Heading".to_string())
        );
    }

    /// `CommonMark` §4.6.1 requires whitespace after the leading `#`s. `##NoSpace`
    /// is paragraph text, not a heading. Pre-AST migration the regex accepted
    /// it and produced `§NoSpace`.
    #[test]
    fn markdown_scope_rejects_no_space_atx_heading() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        std::fs::write(&p, "## Real Heading\n\n##NoSpace\n\ntrailing line\n").unwrap();
        // Line 3 is the no-space candidate; both line 3 and line 5 must
        // resolve to the only real heading.
        assert_eq!(
            markdown_enclosing_scope(&p, 3),
            Some("§Real Heading".to_string())
        );
        assert_eq!(
            markdown_enclosing_scope(&p, 5),
            Some("§Real Heading".to_string())
        );
    }

    #[test]
    fn boost_query_routes_impl_target_into_truncation() {
        use crate::types::{Hit, HitKind};

        let hit = |kind| Hit::new(Path::new("x.rs"), 1, "", true, 200, SystemTime::now(), kind);

        // Plain definition: the searched token is the symbol name.
        let plain = hit(HitKind::Definition {
            name: "handle_request".to_string(),
            range: Some((1, 200)),
            weight: 0,
        });
        assert_eq!(boost_query(&plain), Some("handle_request"));

        // impl: the label ("impl Iterator for Counter") never appears in the
        // body — the searched trait is the target. Regression guard for the
        // dead-boost bug where the label was passed and the boost matched
        // nothing.
        let impl_match = hit(HitKind::Impl {
            label: "impl Iterator for Counter".to_string(),
            target: "Iterator".to_string(),
            range: (1, 200),
        });
        assert_eq!(boost_query(&impl_match), Some("Iterator"));

        // A usage names nothing: no boost.
        assert_eq!(boost_query(&hit(HitKind::Usage)), None);
    }

    /// Worst-case bound: with `MAX_MATCHES` = 10 markdown-heading defs each
    /// hitting the 40-line preview cap, total inlined preview content is at
    /// most 10 × 40 = 400 lines. This pins the bound by exercising the cap
    /// and asserting the truncation shape, so a future bump of either
    /// constant can't silently inflate worst-case output without updating
    /// the test.
    #[test]
    fn markdown_preview_cap_constant_unchanged() {
        // Pin both constants — if either changes, this assertion fails and
        // the test author has to consider the worst-case product (currently
        // 10 * 40 = 400 lines extra in default preview, on top of the
        // outline context per match).
        assert_eq!(
            MARKDOWN_PREVIEW_MAX_LINES, 40,
            "if you change MARKDOWN_PREVIEW_MAX_LINES, also re-evaluate the \
             MAX_MATCHES * MARKDOWN_PREVIEW_MAX_LINES worst-case bound \
             (currently 10 * 40 = 400 lines per search response)"
        );
    }

    /// The outline cache is shared by read, search and map, keyed by path
    /// and mtime. Search's outline context read a `.h` by its path alone,
    /// as C, so the outline cached for a C++ header depended on which tool
    /// reached it first.
    #[test]
    fn search_outline_context_reads_a_cpp_header_as_cpp() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("shape.h");
        std::fs::write(
            &path,
            "#pragma once\nclass Shape {\n public:\n  int area() const { return 0; }\n  int sides() { return 4; }\n};\n",
        )
        .unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        let file_type = tilth_core::lang::detect_file_type_with_content(&path, &content);
        assert_eq!(file_type, FileType::Code(tilth_core::types::Lang::Cpp));
        let expected = read::outline::generate(&path, file_type, &content, usize::MAX);
        let cache = OutlineCache::new();
        assert_eq!(outline(&path, &cache).as_deref(), Some(expected.as_str()));
    }
}

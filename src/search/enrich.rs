//! Reads what a search's hits show: scopes, bodies, callees, siblings,
//! Markdown sections and the file overview. Every read a search answer
//! needs past `find` happens here; `print` reads nothing.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tilth_core::program::cache::OutlineCache;
use tilth_core::program::callees;
use tilth_core::program::callees::{Callees, ResolvedCallee, ResolvedCalleeNode};
use tilth_core::program::lang::refine_lang;
use tilth_core::program::markdown::Markdown;
use tilth_core::program::scope::{
    Holder, definition_holder_at, enclosing_definition_at, split_qualified,
};
use tilth_core::program::siblings::{ResolvedSibling, resolve_siblings};
use tilth_core::program::table::spec;
use tilth_core::{
    BloomFilterCache, FileType, LineRange, Parsed, Walk, detect_file_type,
    detect_file_type_with_content,
};

use crate::read;
use crate::strip;
use crate::types::{Capped, FacetKind, Hit, HitKind, SearchResult, estimate_tokens};

use super::answer::{
    Body, Entry, Facet, Fence, FenceLine, Layout, Overview, Part, Section, Source, Uses,
};
use super::{Query, ShownBody, facets, truncate};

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
        Layout::Faceted(
            facets::facet(&found.matches, query.walk.scope).map(|(kind, hits)| Facet {
                kind,
                entries: match kind {
                    FacetKind::Tests => hits.into_iter().map(Entry::Test).collect(),
                    _ => reader.entries(&hits),
                },
            }),
        )
    } else {
        Layout::Linear(reader.entries(&found.matches.iter().collect::<Vec<_>>()))
    };
    Part {
        facts: found,
        other_reading: None,
        overview,
        layout,
        locations: None,
        left_out: None,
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
    /// The files a hit has shown the source of.
    files: HashSet<PathBuf>,
    /// The source of each file the answer shows above the next entry, which
    /// repeats none of it.
    shown: HashMap<PathBuf, Vec<Shown>>,
    /// The definitions the answer says the uses of.
    used: HashSet<ShownBody>,
}

/// Source an answer shows.
struct Shown {
    /// The lines a fence shows. `None` where it leaves some out.
    lines: Option<LineRange>,
    /// The first line of the definition it is under. Only a definition's
    /// source is pointed up at.
    of: Option<u32>,
}

impl Shown {
    /// Whether it holds all of `range`.
    fn holds(&self, range: LineRange) -> bool {
        self.lines.is_some_and(|lines| lines.holds_all(range))
    }
}

impl<'r> Reader<'r> {
    /// A reader that lets the first `expand` hits show their source.
    pub(super) fn new(expand: usize, cache: &'r OutlineCache, bloom: &'r BloomFilterCache) -> Self {
        Self {
            cache,
            bloom,
            left: expand,
            files: HashSet::new(),
            shown: HashMap::new(),
            used: HashSet::new(),
        }
    }

    /// One name's part of a several-name answer: its hits in rank order,
    /// with no overview and no facets.
    pub(super) fn several<'a>(&mut self, found: &'a SearchResult) -> Part<'a> {
        Part {
            facts: found,
            other_reading: None,
            overview: None,
            layout: Layout::Linear(self.entries(&found.matches.iter().collect::<Vec<_>>())),
            locations: None,
            left_out: None,
        }
    }

    /// The entries of `hits`, in their order: each definition alone, and
    /// consecutive usages of a file as one while they are in the same
    /// innermost scope.
    pub(super) fn entries<'a>(&mut self, hits: &[&'a Hit]) -> Vec<Entry<'a>> {
        let several_files = hits
            .first()
            .is_some_and(|first| hits.iter().any(|h| h.path != first.path));
        let placed: Vec<(&Hit, Option<Scope>)> = hits
            .iter()
            .map(|&hit| (hit, scope(hit, self.cache)))
            .collect();
        placed
            .chunk_by(|(a, around_a), (b, around_b)| {
                !a.is_definition() && !b.is_definition() && a.path == b.path && around_a == around_b
            })
            .map(|group| {
                let (first, scope) = &group[0];
                if let Some(range) = first.range() {
                    return self.definition(first, range, several_files);
                }
                let hits: Vec<&Hit> = group.iter().map(|&(hit, _)| hit).collect();
                Entry::Usages {
                    around: self.around(&hits, several_files),
                    scope: scope.as_ref().map(|scope| scope.label.clone()),
                    hits,
                }
            })
            .collect()
    }

    /// How many more hits in the file at `path` may show their source. When
    /// an entry list spans several files, a file shows that of one hit only.
    fn slots(&self, path: &Path, several_files: bool) -> usize {
        if !within_parse_limit(path) {
            0
        } else if several_files {
            self.left.min(usize::from(!self.files.contains(path)))
        } else {
            self.left
        }
    }

    /// The definition `hit`, on the lines of `range`: a heading's section, or
    /// while slots are left the source, or where it is above, and what the
    /// definition uses, unless the answer says that above too. Source above
    /// spends a slot only for what it uses.
    fn definition<'a>(&mut self, hit: &'a Hit, range: LineRange, several_files: bool) -> Entry<'a> {
        // A section shows at a fixed cost that spends no slot.
        let section = section(hit);
        let points_at = |shown: &Shown| {
            let of = shown.of?;
            (of == range.first() || shown.holds(range)).then_some(of)
        };
        let above = self.above(&hit.path).find_map(points_at);
        let body = if section.is_some() {
            None
        } else if let Some(of) = above.filter(|_| self.left > 0) {
            let is_told = self.used.contains(&(hit.path.clone(), range.first()));
            let uses = if is_told || self.slots(&hit.path, several_files) == 0 {
                Uses::default()
            } else {
                self.uses(hit, range, parsed(&hit.path, self.cache).as_deref())
            };
            if !uses.is_empty() {
                self.left -= 1;
            }
            Some(Body {
                code: Source::Above { of },
                uses,
            })
        } else if self.slots(&hit.path, several_files) > 0 {
            self.source(hit, range)
        } else {
            None
        };
        Entry::Definition {
            hit,
            range,
            owner: owner(hit, self.cache),
            section,
            body,
        }
    }

    /// The source of the file at `path` that the answer shows so far.
    fn above(&self, path: &Path) -> impl Iterator<Item = &Shown> {
        self.shown.get(path).into_iter().flatten()
    }

    /// The lines around `hits`, usages in one file, while slots are left. A
    /// hit that the lines around an earlier one hold adds its own to them;
    /// one further away spends a slot of its own. `None` where source above
    /// holds every hit.
    fn around(&mut self, hits: &[&Hit], several_files: bool) -> Option<Fence> {
        let path = &hits[0].path;
        let is_above = |hit: &&Hit| {
            let line = LineRange::one(hit.line);
            self.above(path).any(|shown| shown.holds(line))
        };
        if hits.iter().all(is_above) {
            return None;
        }
        let slots = self.slots(path, several_files);
        if slots == 0 {
            return None;
        }
        let content = tilth_core::program::source::read_source(path)
            .ok()
            .flatten()?;
        let mut windows: Vec<LineRange> = Vec::new();
        for hit in hits {
            let own = shown_range(hit, &content)?;
            if let Some(near) = windows.iter_mut().find(|w| w.holds(hit.line)) {
                *near = near.joined(own);
            } else if windows.len() < slots {
                windows.push(own);
            }
        }
        self.left -= windows.len();
        self.files.insert(path.clone());
        let shown = windows.iter().map(|&window| Shown {
            lines: Some(window),
            of: None,
        });
        self.shown.entry(path.clone()).or_default().extend(shown);
        fence(&content, &windows, &HashSet::new())
    }

    /// The source of the definition `hit`, on the lines of `range`, with what
    /// it calls and the members of its parent it uses. Spends a slot; `None`
    /// when the file cannot be read.
    fn source(&mut self, hit: &Hit, range: LineRange) -> Option<Body> {
        let parsed = parsed(&hit.path, self.cache);
        let content = match &parsed {
            Some(parsed) => Cow::Borrowed(parsed.text()),
            None => Cow::Owned(
                tilth_core::program::source::read_source(&hit.path)
                    .ok()
                    .flatten()?,
            ),
        };
        let fence = fence(
            &content,
            &[shown_range(hit, &content)?],
            &hidden(hit, range, &content, parsed.as_deref()),
        )?;
        let uses = self.uses(hit, range, parsed.as_deref());
        // What the fence of a small file leaves out is its imports.
        let lines = if is_small(&content) {
            fence.range.joined(LineRange::one(1))
        } else {
            fence.range
        };
        let is_cut = fence.lines.iter().any(|l| matches!(l, FenceLine::Gap(_)));
        self.shown.entry(hit.path.clone()).or_default().push(Shown {
            lines: (!is_cut).then_some(lines),
            of: Some(range.first()),
        });
        self.left -= 1;
        self.files.insert(hit.path.clone());
        Some(Body {
            code: Source::Here(fence),
            uses,
        })
    }

    /// What the definition `hit`, on the lines of `range` of a file `parsed`,
    /// uses: nothing in a file without a tree.
    fn uses(&mut self, hit: &Hit, range: LineRange, parsed: Option<&Parsed>) -> Uses {
        self.used.insert((hit.path.clone(), range.first()));
        let Some(parsed) = parsed else {
            return Uses::default();
        };
        let (calls, calls_by_name_only) = self.calls(hit, parsed, range);
        Uses {
            siblings: siblings(hit, parsed, range, &calls.rows),
            calls,
            calls_by_name_only,
        }
    }

    /// The functions the definition `hit`, on the lines of `range`, calls,
    /// other files' first, each with the ones it calls in turn, and how many
    /// names it calls that are found by name only.
    fn calls(
        &self,
        hit: &Hit,
        parsed: &Parsed,
        range: LineRange,
    ) -> (Capped<ResolvedCalleeNode>, usize) {
        let Callees {
            resolved: first_hop,
            by_name_only,
            ..
        } = callees::resolve_callees(&hit.path, parsed, range, self.bloom);
        let is_itself =
            |callee: &ResolvedCallee| callee.file == hit.path && callee.lines.holds(hit.line);
        let mut shown: Vec<_> = first_hop
            .iter()
            .filter(|callee| !is_itself(callee))
            .cloned()
            .collect();
        let found = shown.len();
        if found > CALLS_SHOWN {
            shown.sort_by_key(|c| i32::from(c.file == hit.path));
            shown.truncate(CALLS_SHOWN);
        }
        // The second hop only under the callees shown, so a hidden one
        // spends none of the budget.
        let rows = callees::resolve_second_hops(
            shown,
            &first_hop,
            (&hit.path, parsed),
            self.bloom,
            CHILDREN_SHOWN,
        );
        (Capped { rows, found }, by_name_only)
    }
}

/// The members of its own type that the definition `hit` uses on the lines of
/// `range`, methods first, but for those its `calls` show already.
fn siblings(
    hit: &Hit,
    parsed: &Parsed,
    range: LineRange,
    calls: &[ResolvedCalleeNode],
) -> Capped<ResolvedSibling> {
    let Some(name) = hit.name() else {
        return Capped::default();
    };
    let mut used = resolve_siblings(parsed, name, hit.line, range);
    let is_called = |sibling: &ResolvedSibling| {
        let mut calls = calls.iter().map(|call| &call.callee);
        calls.any(|callee| callee.file == hit.path && callee.lines == sibling.lines)
    };
    used.retain(|sibling| sibling.name != name && !is_called(sibling));
    Capped::first(used, SIBLINGS_SHOWN)
}

/// The first lines of the section a Markdown heading `hit` opens. `None`
/// for any other hit, or when the section has no body or cannot be read.
fn section(hit: &Hit) -> Option<Section> {
    let HitKind::Heading { section, .. } = hit.kind else {
        return None;
    };
    let content = tilth_core::program::source::read_source(&hit.path)
        .ok()
        .flatten()?;
    let lines: Vec<&str> = content.lines().collect();
    let (_heading, body) = section.of(&lines).split_first()?;
    if body.is_empty() {
        return None;
    }
    let shown = body.len().min(MARKDOWN_PREVIEW_MAX_LINES);
    let last = section.first() + body.len() as u32;
    Some(Section {
        lines: body[..shown].iter().map(|&line| line.to_owned()).collect(),
        rest: LineRange::new(section.first() + 1 + shown as u32, last),
    })
}

/// The lines of `content` that `windows` hold and `hidden` does not, from
/// the first window's start to the last one's end. Repeated blank lines
/// collapse to one, and a run of more than three left out is a gap. `None`
/// without a window.
fn fence(content: &str, windows: &[LineRange], hidden: &HashSet<u32>) -> Option<Fence> {
    let range = windows.iter().copied().reduce(LineRange::joined)?;
    let gap = |skipped: u32| (skipped > 3).then_some(FenceLine::Gap(skipped));
    let mut shown = Vec::new();
    let mut skipped = 0;
    let mut prev_blank = false;
    let from = range.first() as usize - 1;
    for (n, line) in range.numbers().zip(content.lines().skip(from)) {
        if !windows.iter().any(|window| window.holds(n)) {
            skipped += 1;
            continue;
        }
        let blank = line.trim().is_empty();
        if blank && prev_blank {
            continue;
        }
        prev_blank = blank;
        if hidden.contains(&n) {
            skipped += 1;
            continue;
        }
        shown.extend(gap(std::mem::take(&mut skipped)));
        shown.push(FenceLine::Code(n, line.to_owned()));
    }
    shown.extend(gap(skipped));
    Some(Fence {
        range,
        lines: shown,
    })
}

/// The lines of the definition `hit`, on the lines of `range`, that its fence
/// leaves out: noise (comments and debug lines), and the less telling lines of
/// a long definition.
fn hidden(hit: &Hit, range: LineRange, content: &str, parsed: Option<&Parsed>) -> HashSet<u32> {
    let mut hidden = parsed.map_or_else(HashSet::new, |parsed| {
        strip::strip_noise(parsed, &hit.path, range)
    });
    if let FileType::Code(_) = detect_file_type(&hit.path)
        && let Some(keep) = truncate::select_diverse_lines(content, range, boost_query(hit))
    {
        let keep: HashSet<u32> = keep.into_iter().collect();
        hidden.extend(range.numbers().filter(|n| !keep.contains(n)));
    }
    hidden
}

/// Whether a file with this `content` shows whole when a hit in it expands.
fn is_small(content: &str) -> bool {
    estimate_tokens(content.len() as u64) < EXPAND_FULL_FILE_THRESHOLD
}

/// The lines a fence shows for `hit`, before any is left out: the whole of a
/// small file, else the definition or ten lines either side of the hit. A
/// definition near the top skips its file's imports. `None` where the file,
/// changed since it was searched, has no such lines.
fn shown_range(hit: &Hit, content: &str) -> Option<LineRange> {
    let lines: Vec<&str> = content.lines().collect();
    let total = lines.len() as u32;
    let (first, last) = if is_small(content) {
        (1, total)
    } else {
        let around = || {
            let above = LineRange::one(hit.line.saturating_sub(10));
            above.joined(LineRange::one(hit.line.saturating_add(10)))
        };
        let range = hit.range().unwrap_or_else(around);
        (range.first(), range.last().min(total))
    };
    let range = LineRange::new(first, last)?;
    if !hit.is_definition() || first > 5 {
        return Some(range);
    }
    let first_code = range
        .numbers()
        .map_while(|n| lines.get((n - 1) as usize).map(|line| (n, line.trim())))
        .find(|(_, line)| !line.is_empty() && !is_import(line))
        .map(|(n, _)| n);
    // Skip only when a line past the imports is left to show.
    LineRange::new(first_code.unwrap_or(first), last)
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

/// What a file is to one who asks for it by its name, the best first: a
/// source, what may be compiled from one (`a.js` beside `a.ts`), or no code.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Origin {
    Source,
    Compiled,
    NotCode,
}

impl Origin {
    fn of(path: &Path) -> Self {
        match detect_file_type(path) {
            FileType::Code(lang) if spec(lang).compile_target => Self::Compiled,
            FileType::Code(_) => Self::Source,
            _ => Self::NotCode,
        }
    }
}

/// Whether the name of `path`, without its extension, is `query_lower` in any
/// case.
fn is_named(path: &Path, query_lower: &str) -> bool {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.to_ascii_lowercase() == query_lower)
}

/// The file `query_lower` names among those of the search's hits.
fn named_among_hits(hits: &[Hit], query_lower: &str) -> Option<PathBuf> {
    hits.iter()
        .map(|hit| hit.path.as_path())
        .filter(|path| is_named(path, query_lower))
        .min_by_key(|path| Origin::of(path))
        .map(Path::to_path_buf)
}

/// The file `query_lower` names among those the search's own walk visits,
/// down to six levels below the scope.
fn named_in_walk(walk: Walk<'_>, query_lower: &str) -> Option<PathBuf> {
    // The search already ran this walk, so its glob is valid.
    tilth_core::program::walk::walk_builder(walk)
        .ok()?
        .max_depth(Some(6))
        .build()
        .flatten()
        .map(ignore::DirEntry::into_path)
        .filter(|path| is_named(path, query_lower) && path.is_file())
        .min_by_key(|path| Origin::of(path))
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
    let path = named_among_hits(hits, &query_lower)
        .or_else(|| named_in_walk(walk, &query_lower))
        .filter(|path| within_parse_limit(path))?;

    let content = tilth_core::program::source::read_source(&path)
        .ok()
        .flatten()?;
    let file_type = detect_file_type_with_content(&path, &content);
    let outline = cache.text_outline(&path, &content, usize::MAX, |max_lines| {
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
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.len() <= tilth_core::program::source::MAX_FILE_SIZE)
}

/// The parse of what the code file at `path` holds now. `None` for a file
/// that is not code, is over the parse limit, or does not parse.
pub(super) fn parsed(path: &Path, cache: &OutlineCache) -> Option<Arc<Parsed>> {
    let FileType::Code(lang) = detect_file_type(path) else {
        return None;
    };
    if !within_parse_limit(path) {
        return None;
    }
    let text = tilth_core::program::source::read_source(path)
        .ok()
        .flatten()?;
    cache.parsed(path, &text, refine_lang(lang, path, &text))
}

/// The innermost scope around a usage: a definition in code, a section in
/// Markdown.
#[derive(Debug, PartialEq, Eq)]
struct Scope {
    /// Its first line, which tells it from another with the same label.
    start: u32,
    /// `function foo` or `class Bar`, or `§Heading`.
    label: String,
}

/// The scope around `hit`, a usage. `None` for a definition, at the top
/// level and in other files.
fn scope(hit: &Hit, cache: &OutlineCache) -> Option<Scope> {
    if hit.is_definition() {
        return None;
    }
    match detect_file_type(&hit.path) {
        FileType::Code(_) => {
            let s = enclosing_definition_at(&*parsed(&hit.path, cache)?, hit.line)?;
            Some(Scope {
                start: s.line,
                label: format!("{} {}", s.kind, s.path),
            })
        }
        FileType::Markdown => section_around(&hit.path, hit.line),
        _ => None,
    }
}

/// The type or module that holds the definition `hit`: `Engine` for a method
/// in `impl Engine`. `None` when none does. An impl's own line names its
/// type.
fn owner(hit: &Hit, cache: &OutlineCache) -> Option<String> {
    let HitKind::Definition { name, .. } = &hit.kind else {
        return None;
    };
    let parsed = parsed(&hit.path, cache)?;
    match definition_holder_at(&parsed, &hit.path, hit.line, split_qualified(name).1)? {
        Holder::Owner(owner) => Some(owner),
        Holder::Module(_) => None,
    }
}

/// The innermost section around `line` of the Markdown file at `path`, by its
/// heading. A heading in a quote or a list item opens none here.
fn section_around(path: &Path, line: u32) -> Option<Scope> {
    if !within_parse_limit(path) {
        return None;
    }
    let content = tilth_core::program::source::read_source(path)
        .ok()
        .flatten()?;
    let mut headings = Markdown::of(&content)?.headings.into_iter();
    let heading = headings.rfind(|h| !h.nested && h.section.holds(line))?;
    if heading.text.is_empty() {
        return None;
    }
    let mut label = format!("§{}", heading.text);
    if heading.text.chars().count() > 60 {
        label = label.chars().take(1 + 57).collect();
        label.push_str("...");
    }
    Some(Scope {
        start: heading.line(),
        label,
    })
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::time::SystemTime;

    use tilth_core::program::test_readers::set_modified;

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

    /// A usage on `line` of `path`.
    fn usage(path: &Path, line: u32) -> Hit {
        Hit::new(path, line, "", false, 5, SystemTime::now(), HitKind::Usage)
    }

    /// The parse behind an answer is of what the file holds now, and is made
    /// once for each text, whatever the file's time says.
    #[test]
    fn a_file_is_parsed_once_until_its_text_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        let cache = OutlineCache::new();
        let write = |text| {
            std::fs::write(&path, text).unwrap();
            set_modified(&path, SystemTime::UNIX_EPOCH);
        };
        let parsed = || parsed(&path, &cache).unwrap();

        write("fn foo() {}\n");
        let first = parsed();
        assert!(Arc::ptr_eq(&first, &parsed()));
        write("fn bar() {}\n");
        assert_eq!(parsed().text(), "fn bar() {}\n");
    }

    #[test]
    fn a_file_that_is_not_code_has_no_parse() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.md");
        std::fs::write(&path, "# heading\n\nsome text\n").unwrap();
        assert!(parsed(&path, &OutlineCache::new()).is_none());
    }

    /// The heading hit of a section spanning `section` in `path`.
    fn heading(path: &Path, name: &str, section: LineRange) -> Hit {
        let kind = HitKind::Heading {
            name: name.to_string(),
            section,
        };
        Hit::new(
            path,
            section.first(),
            &format!("## {name}"),
            true,
            section.last(),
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
        let hit = usage(&p, 3);

        let (entry, _) = read_one(&hit, 0);
        let Entry::Usages { scope, .. } = entry else {
            panic!("a usage reads as usages");
        };
        assert_eq!(scope.as_deref(), Some("function Foo.bar"));
    }

    /// A small file's fence holds the hit's line once, and the printer leaves
    /// the line out over it.
    #[test]
    fn a_hit_with_a_fence_shows_its_line_only_in_the_fence() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("small.rs");
        let src = "pub struct Thing;\n\nimpl Thing {\n    pub fn exit_code(&self) -> i32 {\n        0\n    }\n}\n";
        std::fs::write(&p, src).unwrap();
        let kind = HitKind::Definition {
            name: "exit_code".to_string(),
            range: LineRange::new(4, 6).unwrap(),
            weight: 100,
        };
        let line = "    pub fn exit_code(&self) -> i32 {";
        let hit = Hit::new(&p, 4, line, true, 7, SystemTime::now(), kind);

        let (entry, left) = read_one(&hit, 1);
        let Entry::Definition {
            section: None,
            body:
                Some(Body {
                    code: Source::Here(fence),
                    ..
                }),
            ..
        } = entry
        else {
            panic!("the one slot shows the source under the line");
        };
        let shown = fence
            .lines
            .iter()
            .filter(|l| matches!(l, FenceLine::Code(_, text) if text == line))
            .count();
        assert_eq!((shown, left), (1, 0));
        assert!(fence.shows(4));
    }

    /// What the hits of `text`, on the lines given, a definition with its
    /// last line and a usage without, show with three slots: each entry's
    /// fence, or the line it points up at.
    fn shown_by(text: &str, hits: &[(u32, Option<u32>)]) -> (Vec<String>, usize) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("a.rs");
        std::fs::write(&path, text).unwrap();
        let definition = |line, last| {
            let kind = HitKind::Definition {
                name: "f".to_owned(),
                range: LineRange::new(line, last).unwrap(),
                weight: 100,
            };
            Hit::new(&path, line, "", true, 9, SystemTime::now(), kind)
        };
        let hits = hits.iter().map(|&(line, last)| {
            last.map_or_else(|| usage(&path, line), |last| definition(line, last))
        });
        let hits: Vec<Hit> = hits.collect();
        let (cache, bloom) = (OutlineCache::new(), BloomFilterCache::new());
        let mut reader = Reader::new(3, &cache, &bloom);
        let entries = reader.entries(&hits.iter().collect::<Vec<_>>());
        let fenced = |fence: &Fence| format!("{}-{}", fence.range.first(), fence.range.last());
        let shown = entries.iter().map(|entry| match entry {
            Entry::Definition { body, .. } => match body.as_ref().map(|body| &body.code) {
                Some(Source::Here(fence)) => fenced(fence),
                Some(Source::Above { of }) => format!("above, of {of}"),
                None => String::new(),
            },
            Entry::Usages { around, .. } => around.as_ref().map(fenced).unwrap_or_default(),
            Entry::Test(_) => unreachable!("no hit is a test"),
        });
        (shown.collect(), reader.left)
    }

    /// Source shows once in an answer: a small file under the first hit in
    /// it, and what lies within a definition under the definition.
    #[test]
    fn a_hit_in_source_shown_above_shows_none_of_it_again() {
        let small = "use a::f;\n\nstruct S;\n\nimpl S {\n    fn f(&self) {}\n}\n";
        assert_eq!(
            shown_by(small, &[(3, Some(3)), (5, Some(7)), (1, None), (6, None)]),
            (["3-7", "above, of 3", ""].map(str::to_owned).into(), 2)
        );

        let pad = |n: u32| format!("    let a_long_name_{n} = another_long_name({n});\n");
        let body = |from: u32| (from..from + 60).map(pad).collect::<String>();
        // Lines 1 to 62, 63 to 124.
        let large = format!("fn f() {{\n{}}}\nfn g() {{\n{}}}\n", body(0), body(60));
        assert_eq!(
            shown_by(&large, &[(1, Some(62)), (20, None), (63, Some(124))]),
            (["1-62", "", "63-124"].map(str::to_owned).into(), 1)
        );
    }

    /// The source of a long definition leaves lines out, so what lies within
    /// it shows its own.
    #[test]
    fn a_hit_in_a_definition_cut_short_shows_its_own_source() {
        let line = |n: u32| format!("        let a_long_name_{n} = another_long_name({n});\n");
        let method = |name: &str| {
            let body: String = (0..60).map(line).collect();
            format!("    fn {name}() {{\n{body}    }}\n")
        };
        let text = format!("impl S {{\n{}{}}}\n", method("f"), method("g"));
        assert_eq!(
            shown_by(&text, &[(1, Some(126)), (64, Some(125))]),
            (["1-126", "64-125"].map(str::to_owned).into(), 1)
        );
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

        let hit = heading(&p, "Session 50", LineRange::new(3, 7).unwrap());
        let (entry, _) = read_one(&hit, 0);
        let Entry::Definition {
            section: Some(Section { lines, rest }),
            ..
        } = entry
        else {
            panic!("a heading previews its section");
        };
        assert_eq!(lines, ["", "First paragraph.", "", "Second line."]);
        assert_eq!(rest, None);
    }

    /// The section preview is a fixed-cost preview: it is capped, and it
    /// spends no expansion slot however many are left.
    #[test]
    fn a_long_section_shows_its_first_lines_and_spends_no_slot() {
        let tmp = tempfile::tempdir().unwrap();
        let p = long_section(tmp.path());
        for expand in [0, 5] {
            let hit = heading(&p, "Big Section", LineRange::new(1, 61).unwrap());
            let (entry, left) = read_one(&hit, expand);
            let Entry::Definition {
                section: Some(Section { lines, rest }),
                body: None,
                ..
            } = entry
            else {
                panic!("a heading previews its section, and shows no source");
            };
            assert_eq!(lines.len(), MARKDOWN_PREVIEW_MAX_LINES);
            assert_eq!(
                (lines[0].as_str(), lines[39].as_str()),
                ("body line 0", "body line 39")
            );
            assert_eq!((rest, left), (LineRange::new(42, 61), expand));
        }
    }

    #[test]
    fn a_scope_in_code_is_its_kind_and_name() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.ts");
        std::fs::write(&p, "class Foo {\n  bar() {\n    const x = 1;\n  }\n}\n").unwrap();
        let cache = OutlineCache::new();
        let around = scope(&usage(&p, 3), &cache).unwrap();
        assert_eq!(
            (around.start, around.label.as_str()),
            (2, "function Foo.bar")
        );
    }

    #[test]
    fn a_scope_in_markdown_is_its_section() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        std::fs::write(
            &p,
            "# Top\n\n## Cost Accounting\n\nsome text\n\nmore text\n",
        )
        .unwrap();
        let cache = OutlineCache::new();
        let around = scope(&usage(&p, 7), &cache).unwrap();
        assert_eq!(
            (around.start, around.label.as_str()),
            (3, "§Cost Accounting")
        );
    }

    #[test]
    fn markdown_scope_truncates_long_headings() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        let long = "x".repeat(80);
        std::fs::write(&p, format!("## {long}\n\nbody\n")).unwrap();
        let label = section_around(&p, 3).unwrap().label;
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
        assert!(section_around(&p, 2).is_none());
    }

    #[test]
    fn a_heading_in_a_quote_or_a_list_item_is_no_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        std::fs::write(&p, "## Top\n\n> ## Quoted\n> text\n\n- ## Listed\n  text\n").unwrap();
        for line in [4, 7] {
            assert_eq!(section_around(&p, line).unwrap().label, "§Top");
        }
    }

    /// `#`-prefixed lines inside fenced code blocks are NOT headings, so they
    /// must not become the enclosing scope label of usages on adjacent lines.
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
        let label = section_around(&p, 7).unwrap().label;
        assert_eq!(label, "§Outer");
    }

    /// `CommonMark` §4.6.1 caps ATX headings at 6 leading `#`s. 7+ hashes is
    /// raw text, not a heading, and must not surface as the enclosing scope.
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
        assert_eq!(section_around(&p, 5).unwrap().label, "§Real Heading");
        assert_eq!(section_around(&p, 7).unwrap().label, "§Real Heading");
    }

    /// `CommonMark` §4.6.1 requires whitespace after the leading `#`s. `##NoSpace`
    /// is paragraph text, not a heading.
    #[test]
    fn markdown_scope_rejects_no_space_atx_heading() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        std::fs::write(&p, "## Real Heading\n\n##NoSpace\n\ntrailing line\n").unwrap();
        // Line 3 is the no-space candidate; both line 3 and line 5 must
        // resolve to the only real heading.
        assert_eq!(section_around(&p, 3).unwrap().label, "§Real Heading");
        assert_eq!(section_around(&p, 5).unwrap().label, "§Real Heading");
    }

    #[test]
    fn boost_query_routes_impl_target_into_truncation() {
        use crate::types::{Hit, HitKind};

        let hit = |kind| Hit::new(Path::new("x.rs"), 1, "", true, 200, SystemTime::now(), kind);

        // Plain definition: the searched token is the symbol name.
        let plain = hit(HitKind::Definition {
            name: "handle_request".to_string(),
            range: LineRange::new(1, 200).unwrap(),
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
            range: LineRange::new(1, 200).unwrap(),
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
        // matched line per match).
        assert_eq!(
            MARKDOWN_PREVIEW_MAX_LINES, 40,
            "if you change MARKDOWN_PREVIEW_MAX_LINES, also re-evaluate the \
             MAX_MATCHES * MARKDOWN_PREVIEW_MAX_LINES worst-case bound \
             (currently 10 * 40 = 400 lines per search response)"
        );
    }

    /// A `.h` that holds C++ is C++ by its text, not C by its ending, so a
    /// usage in it is in the C++ method around it.
    #[test]
    fn the_scope_of_a_usage_in_a_cpp_header_is_read_as_cpp() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("shape.h");
        std::fs::write(
            &path,
            "#pragma once\nclass Shape {\n public:\n  int area() const {\n    return sides();\n  }\n  int sides() { return 4; }\n};\n",
        )
        .unwrap();
        let around = scope(&usage(&path, 5), &OutlineCache::new()).unwrap();
        assert_eq!(around.label, "function Shape.area");
    }
}

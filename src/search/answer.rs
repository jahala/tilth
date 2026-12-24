//! A search's answer as data: what `enrich`, or `callers::answer` for a
//! caller search, read from the disk for the hits a search found, which
//! `fit` cuts to a budget and `print` writes without reading anything.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use grep_regex::RegexMatcher;
use tilth_core::search::callees::ResolvedCalleeNode;
use tilth_core::search::callers::Caller;

use crate::types::{FacetKind, FileMatches, Hit, SearchResult};
use tilth_core::search::siblings::ResolvedSibling;

/// The answer to one name, text or pattern.
pub(super) struct Part<'a> {
    /// The search's totals and notes, and its hits.
    pub facts: &'a SearchResult,
    pub overview: Option<Overview>,
    pub layout: Layout<'a>,
    /// Where every match is; `None` when the entries show them all.
    pub locations: Option<Locations>,
    /// What the fit left out; `None` when the whole part fits.
    pub left_out: Option<LeftOut>,
}

/// What a fit left out of an answer to keep it within `budget` tokens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct LeftOut {
    /// Hits, or call sites, not shown.
    pub hits: usize,
    /// Rows of the location list not shown.
    pub rows: usize,
    /// Bodies, or callers' sources, not shown.
    pub bodies: usize,
    /// File overviews and second hops not shown.
    pub sections: usize,
    pub budget: u64,
}

impl LeftOut {
    /// What a cut that shows `kept` leaves out of `whole`, each counted as
    /// hits, rows, bodies and sections; `None` when it leaves out nothing.
    pub(super) fn of(whole: [usize; 4], kept: [usize; 4], budget: u64) -> Option<Self> {
        let [hits, rows, bodies, sections] = std::array::from_fn(|i| whole[i] - kept[i]);
        (whole != kept).then_some(Self {
            hits,
            rows,
            bodies,
            sections,
            budget,
        })
    }
}

/// Where the matches of a search are, a row per file.
#[derive(Clone)]
pub(super) struct Locations {
    pub rows: Rows,
    /// How many of the rows the answer shows: all of them, or the first few
    /// a budget keeps.
    pub kept: usize,
}

/// The rows of a location list, in the first of these forms that fits its
/// allowance.
#[derive(Clone)]
pub(super) enum Rows {
    /// Every location, in path order.
    Lines(Arc<[FileMatches]>),
    /// The files with the most matches and how many each has, ties in path
    /// order, and how many files and matches come after them.
    Counts {
        first: Arc<[(PathBuf, usize)]>,
        more_files: usize,
        more_matches: usize,
    },
}

impl Locations {
    /// The list as `kept` rows of it, or none when that is none.
    pub(super) fn first(&self, kept: usize) -> Option<Self> {
        let rows = self.rows.clone();
        (kept > 0).then_some(Self { rows, kept })
    }
}

/// A file whose name, without its extension, is the query, outlined.
#[derive(Clone)]
pub(super) struct Overview {
    pub path: PathBuf,
    /// How many lines the file has.
    pub lines: usize,
    pub outline: Arc<str>,
}

/// How a part lists its entries.
pub(super) enum Layout<'a> {
    /// Five hits or fewer, and every part of a several-name answer.
    Linear(Vec<Entry<'a>>),
    /// One facet per kind, in `FacetKind::ALL` order.
    Faceted([Facet<'a>; FacetKind::ALL.len()]),
}

/// One facet of a part.
pub(super) struct Facet<'a> {
    pub kind: FacetKind,
    pub entries: Vec<Entry<'a>>,
}

/// One entry of an answer: what it shows of its hits.
#[derive(Clone)]
pub(super) enum Entry<'a> {
    /// One hit, and the source under it. `scope` names the definition or
    /// section around a usage. A fence holds the hit's line, so a `Line`
    /// preview is not printed over a body of source.
    One {
        hit: &'a Hit,
        scope: Option<String>,
        preview: Preview,
        body: Option<Body>,
    },
    /// Usages in one file and one outline entry, collapsed into one entry.
    Group {
        hits: Vec<&'a Hit>,
        scope: Option<String>,
        outline: Option<Outline>,
    },
    /// One line of the test facet.
    Test(&'a Hit),
}

impl Entry<'_> {
    /// How many hits the entry shows.
    pub(super) fn hits(&self) -> usize {
        match self {
            Self::Group { hits, .. } => hits.len(),
            Self::One { .. } | Self::Test(_) => 1,
        }
    }

    /// Whether the entry shows a body, or points up at one.
    pub(super) fn has_body(&self) -> bool {
        matches!(self, Self::One { body: Some(_), .. })
    }
}

impl Part<'_> {
    /// The hits, location rows, bodies and sections the part shows.
    pub(super) fn counts(&self) -> [usize; 4] {
        let entries = || self.layout.entries();
        let hits = entries().map(Entry::hits).sum();
        let bodies = entries().filter(|entry| entry.has_body()).count();
        let rows = self.locations.as_ref().map_or(0, |list| list.kept);
        [hits, rows, bodies, usize::from(self.overview.is_some())]
    }
}

impl<'a> Layout<'a> {
    /// Every entry, in print order.
    pub(super) fn entries(&self) -> impl Iterator<Item = &Entry<'a>> {
        let (linear, facets): (&[Entry<'a>], &[Facet<'a>]) = match self {
            Self::Linear(entries) => (entries, &[]),
            Self::Faceted(facets) => (&[], facets),
        };
        linear
            .iter()
            .chain(facets.iter().flat_map(|facet| &facet.entries))
    }
}

/// The lines under a hit's heading.
#[derive(Clone)]
pub(super) enum Preview {
    /// The hit's own line.
    Line,
    /// The outline entries around the hit.
    Outline(Outline),
    /// The first lines of the section a Markdown heading opens, and how many
    /// more it holds.
    Section { lines: Vec<String>, more: usize },
}

/// Lines of a file's outline, and which of them holds the hit.
#[derive(Clone)]
pub(super) struct Outline {
    pub lines: Vec<String>,
    pub at: usize,
}

/// The source under a hit.
#[derive(Clone)]
pub(super) enum Body {
    Source {
        fence: Fence,
        /// The functions the definition calls, each with the ones it calls
        /// in turn. Empty when it calls none that resolve.
        calls: Capped<ResolvedCalleeNode>,
        /// The members of the definition's parent that it refers to.
        siblings: Capped<ResolvedSibling>,
    },
    /// The body at the hit's range is shown higher up in the answer.
    Above,
}

/// The source lines a hit shows, between the fence's opening and closing
/// lines. `range` is what the opening line names.
#[derive(Clone)]
pub(super) struct Fence {
    pub range: (u32, u32),
    pub lines: Vec<FenceLine>,
}

/// One line inside a fence.
#[derive(Clone)]
pub(super) enum FenceLine {
    /// A source line and its number.
    Code(u32, String),
    /// A run of more than three lines left out as noise.
    Gap(u32),
}

/// The first rows of a list, up to a cap, and how many the list held.
#[derive(Clone)]
pub(super) struct Capped<T> {
    pub rows: Vec<T>,
    pub found: usize,
}

impl<T> Default for Capped<T> {
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            found: 0,
        }
    }
}

/// The answer to a caller search: one part per target, in query order.
pub(super) struct Callers<'a> {
    /// What the walk covered, as each header names it.
    pub searched: &'a Path,
    /// The directory a site's path is shown relative to.
    pub root: &'a Path,
    /// Whether a glob narrowed the walk.
    pub glob: bool,
    pub parts: Vec<CallerPart<'a>>,
}

/// One target of a caller search.
#[expect(
    clippy::large_enum_variant,
    reason = "by design: an answer holds at most five parts, so boxing saves nothing"
)]
pub(super) enum CallerPart<'a> {
    Sites(CallSites<'a>),
    NoSites { target: &'a str, name: Uncalled },
}

/// Where the name of a target with no call site appears.
#[derive(Clone)]
pub(super) enum Uncalled {
    /// In these code files too, which the walk skipped for size, so they
    /// may call it.
    Unsearched(Vec<PathBuf>),
    /// In scope, but in no code file the walk skipped.
    Seen,
    /// Nowhere in scope.
    Absent,
}

/// A target's call sites.
pub(super) struct CallSites<'a> {
    pub target: &'a str,
    /// How many call sites the walk found.
    pub total: usize,
    /// Whether a site may call another owner's definition of the name.
    pub by_name: bool,
    /// The called name as a word, which places a long line's window.
    pub marker: RegexMatcher,
    /// The first sites in rank order.
    pub sites: Vec<Site>,
    /// Where every call site is; `None` when `sites` holds them all.
    pub locations: Option<Locations>,
    pub impact: Option<Impact>,
    /// The code files the walk skipped for size that hold the name.
    pub skipped: Vec<PathBuf>,
    /// What the fit left out; `None` when the whole part fits.
    pub left_out: Option<LeftOut>,
}

impl CallSites<'_> {
    /// The call sites, location rows, callers' sources and second hops the
    /// part shows.
    pub(super) fn counts(&self) -> [usize; 4] {
        let rows = self.locations.as_ref().map_or(0, |list| list.kept);
        let fences = self.sites.iter().filter(|s| s.fence.is_some()).count();
        [
            self.sites.len(),
            rows,
            fences,
            usize::from(self.impact.is_some()),
        ]
    }
}

/// A call site, and the source of its caller when it expands.
#[derive(Clone)]
pub(super) struct Site {
    pub path: PathBuf,
    pub line: u32,
    /// Where the call sits.
    pub caller: Caller,
    /// The call's line.
    pub text: String,
    /// The caller's lines. Its fence opens bare, so no range is kept.
    pub fence: Option<Vec<FenceLine>>,
}

/// The second hop: the functions that call the target's callers.
#[derive(Clone)]
pub(super) struct Impact {
    /// The first functions by depth, path and line, each at its first call.
    pub functions: Capped<Reached>,
    /// The method names several types define, whose sites are counted
    /// apart, by name.
    pub unattributed: Vec<Unattributed>,
    /// The callers and their callers, each counted once.
    pub affected: usize,
    /// The walk skipped a file that holds a caller's name, so `affected` is
    /// a lower bound.
    pub at_least: bool,
    /// Whether a method call was traced by the method's name alone.
    pub method_calls_by_name: bool,
}

/// A function the second hop reaches, and where it calls `via`.
#[derive(Clone)]
pub(super) struct Reached {
    pub function: Caller,
    pub path: PathBuf,
    pub line: u32,
    pub via: String,
}

/// The call sites of a method name that `types` types define.
#[derive(Clone)]
pub(super) struct Unattributed {
    pub name: String,
    pub sites: usize,
    pub types: usize,
}

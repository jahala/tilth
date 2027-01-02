//! A search's answer as data: what `enrich`, or `callers::answer` for a
//! caller search, read from the disk for the hits a search found, which
//! `fit` cuts to a budget and `print` writes without reading anything.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use grep_regex::RegexMatcher;
use tilth_core::program::callees::ResolvedCalleeNode;
use tilth_core::program::siblings::ResolvedSibling;
use tilth_core::{Caller, LineRange};

use super::Door;
use crate::types::{Capped, FacetKind, FileMatches, Hit, SearchResult, Skipped};

/// The answer to one name, text or pattern.
pub(super) struct Part<'a> {
    /// The search's totals and notes, and its hits.
    pub facts: &'a SearchResult,
    /// Only on an answer without matches.
    pub other_reading: Option<&'a OtherReading>,
    pub overview: Option<Overview>,
    pub layout: Layout<'a>,
    /// Where every match is; `None` when the entries show them all.
    pub locations: Option<Locations>,
    /// What the fit left out; `None` when the whole part fits.
    pub left_out: Option<LeftOut>,
}

/// Another way to read a query that found nothing.
pub(super) enum OtherReading {
    /// Another text search, which does find something in the same files.
    Search {
        reading: Reading,
        /// The query that asks for it.
        query: String,
        /// How many matches it has.
        matches: usize,
        door: Door,
    },
    /// The path of a file, which no file has.
    File {
        path: String,
        /// The files searched that have its name, in path order.
        named: Vec<PathBuf>,
        /// Where none has it, a file beside it with a close name.
        similar: Option<String>,
    },
}

/// What a query may have meant.
#[derive(Clone, Copy)]
pub(super) enum Reading {
    /// Itself, as a pattern and not as literal text.
    Pattern,
    /// Any of the names between its commas, and not the text with them.
    List,
    /// Itself, as literal text and not as a pattern.
    Literal,
    /// The pattern between its slashes, and not the slashes.
    Slashes,
    /// Itself, as text in any case.
    AnyCase,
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

/// One entry of an answer: what it shows of its hits. Each hit's line shows
/// in the entry's source, or above it where the source does not hold it.
#[derive(Clone)]
pub(super) enum Entry<'a> {
    /// A definition, the type or module that holds it, and the source under
    /// it. A Markdown heading shows the section it opens instead.
    Definition {
        hit: &'a Hit,
        range: LineRange,
        owner: Option<String>,
        section: Option<Section>,
        body: Option<Body>,
    },
    /// Usages in one file and one innermost scope, `scope`, and the lines
    /// around as many of them as show theirs.
    Usages {
        hits: Vec<&'a Hit>,
        scope: Option<String>,
        around: Option<Fence>,
    },
    /// One line of the test facet.
    Test(&'a Hit),
}

impl Entry<'_> {
    /// How many hits the entry shows.
    pub(super) fn hits(&self) -> usize {
        match self {
            Self::Usages { hits, .. } => hits.len(),
            Self::Definition { .. } | Self::Test(_) => 1,
        }
    }

    /// Whether the entry shows source, or points up at it.
    pub(super) fn has_body(&self) -> bool {
        match self {
            Self::Definition { body, .. } => body.is_some(),
            Self::Usages { around, .. } => around.is_some(),
            Self::Test(_) => false,
        }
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

/// The first lines of the section a Markdown heading opens, and where in the
/// file the others are.
#[derive(Clone)]
pub(super) struct Section {
    pub lines: Vec<String>,
    pub rest: Option<LineRange>,
}

/// What shows under a definition.
#[derive(Clone)]
pub(super) struct Body {
    pub code: Source,
    pub uses: Uses,
}

/// Where the source of a definition is.
#[derive(Clone)]
pub(super) enum Source {
    Here(Fence),
    /// Higher up in the answer, under the definition that starts at line
    /// `of`: it is that one's, or lies within it.
    Above {
        of: u32,
    },
}

/// What a definition uses, for a reader who has its source.
#[derive(Clone, Default)]
pub(super) struct Uses {
    /// The functions it calls, each with the ones it calls in turn. Empty
    /// when it calls none that resolve.
    pub calls: Capped<ResolvedCalleeNode>,
    /// How many of the names it calls only have definitions that the calls
    /// seldom mean.
    pub calls_by_name_only: usize,
    /// The members of its parent that it refers to.
    pub siblings: Capped<ResolvedSibling>,
}

impl Uses {
    pub(super) fn is_empty(&self) -> bool {
        self.calls.rows.is_empty() && self.calls_by_name_only == 0 && self.siblings.rows.is_empty()
    }
}

/// The source lines a hit shows, between the fence's opening and closing
/// lines. `range` is what the opening line names.
#[derive(Clone)]
pub(super) struct Fence {
    pub range: LineRange,
    pub lines: Vec<FenceLine>,
}

impl Fence {
    /// Whether the fence shows line `line` of its file.
    pub(super) fn shows(&self, line: u32) -> bool {
        let mut lines = self.lines.iter();
        lines.any(|shown| matches!(shown, FenceLine::Code(n, _) if *n == line))
    }
}

/// One line inside a fence.
#[derive(Clone)]
pub(super) enum FenceLine {
    /// A source line and its number.
    Code(u32, String),
    /// A run of more than three lines left out: noise, or the lines between
    /// two usages.
    Gap(u32),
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
    NoSites {
        target: &'a str,
        name: Uncalled,
        /// As [`CallSites::elsewhere`].
        elsewhere: usize,
    },
}

/// Where the name of a target with no call site appears.
#[derive(Clone)]
pub(super) enum Uncalled {
    /// In code that the walk did not read too, so it may be called there.
    Unsearched(Skipped),
    /// In scope, but in no code the walk did not read.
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
    /// How many more calls of the name the imports of their files lead to
    /// another definition of it.
    pub elsewhere: usize,
    /// The called name as a word, which places a long line's window.
    pub marker: RegexMatcher,
    /// The first sites in rank order.
    pub sites: Vec<Site>,
    /// Where every call site is; `None` when `sites` holds them all.
    pub locations: Option<Locations>,
    pub impact: Option<Impact>,
    /// The code that holds the name and that the walk did not read.
    pub skipped: Skipped,
    /// What the fit left out; `None` when the whole part fits.
    pub left_out: Option<LeftOut>,
}

impl CallSites<'_> {
    /// The call sites, location rows, callers' sources and second hops the
    /// part shows.
    pub(super) fn counts(&self) -> [usize; 4] {
        let rows = self.locations.as_ref().map_or(0, |list| list.kept);
        let bodies = self.sites.iter().filter(|s| s.body.is_some()).count();
        [
            self.sites.len(),
            rows,
            bodies,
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
    pub body: Option<CallerBody>,
}

/// The source of the function that makes a call.
#[derive(Clone)]
pub(super) enum CallerBody {
    Source(Fence),
    /// The function at this range is shown higher up in the answer.
    Above(LineRange),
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
    /// The callers' names, which the walk looked for.
    pub names: BTreeSet<String>,
    /// The code that holds one of `names` and that the walk did not read. When
    /// there is any, every count here is a lower bound.
    pub skipped: Skipped,
    /// Whether a method call was traced by the method's name alone.
    pub method_calls_by_name: bool,
    /// How many more calls of each name the imports of their files lead to
    /// another definition of it.
    pub elsewhere: BTreeMap<String, usize>,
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

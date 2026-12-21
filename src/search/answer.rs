//! A search's answer as data: what `enrich`, or `callers::answer` for a
//! caller search, read from the disk for the hits a search found, which
//! `print` writes without reading anything.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use grep_regex::RegexMatcher;
use tilth_core::search::callees::ResolvedCalleeNode;
use tilth_core::search::callers::Caller;

use crate::types::{FacetKind, Hit, SearchResult};
use tilth_core::search::siblings::ResolvedSibling;

/// The answer to one name, text or pattern.
pub(super) struct Part<'a> {
    /// The search's totals and notes, and its hits.
    pub facts: &'a SearchResult,
    pub overview: Option<Overview>,
    pub layout: Layout<'a>,
}

/// A file whose name, without its extension, is the query, outlined.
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
    /// How many hits the facet holds, counted before a repeated definition
    /// is dropped and usages are grouped into entries.
    pub count: usize,
    pub entries: Vec<Entry<'a>>,
}

/// One entry of an answer: what it shows of its hits.
pub(super) enum Entry<'a> {
    /// One hit, and the source under it. `scope` names the definition or
    /// section around a usage.
    One {
        hit: &'a Hit,
        scope: Option<String>,
        preview: Option<Preview>,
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

/// The lines under a hit's heading.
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
pub(super) struct Outline {
    pub lines: Vec<String>,
    pub at: usize,
}

/// The source under a hit.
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
pub(super) struct Fence {
    pub range: (u32, u32),
    pub lines: Vec<FenceLine>,
}

/// One line inside a fence.
pub(super) enum FenceLine {
    /// A source line and its number.
    Code(u32, String),
    /// A run of more than three lines left out as noise.
    Gap(u32),
}

/// The first rows of a list, up to a cap, and how many the list held.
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
    /// The code files the walk skipped for size that name a target.
    pub skipped: Vec<PathBuf>,
}

/// One target of a caller search.
#[expect(
    clippy::large_enum_variant,
    reason = "by design: an answer holds at most five parts, so boxing saves nothing"
)]
pub(super) enum CallerPart<'a> {
    Sites {
        target: &'a str,
        /// How many call sites the walk found.
        total: usize,
        /// Whether a site may call another owner's definition of the name.
        by_name: bool,
        /// The called name as a word, which places a long line's window.
        marker: RegexMatcher,
        /// The first sites in rank order.
        sites: Vec<Site>,
        impact: Option<Impact>,
    },
    /// No call site; `seen` is whether the name appears in scope at all.
    NoSites { target: &'a str, seen: bool },
}

/// A call site, and the source of its caller when it expands.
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
pub(super) struct Impact {
    /// The first functions by depth, path and line, each at its first call.
    pub functions: Capped<Reached>,
    /// The method names several types define, whose sites are counted
    /// apart, by name.
    pub unattributed: Vec<Unattributed>,
    /// The callers and their callers, each counted once.
    pub affected: usize,
    /// Whether a method call was traced by the method's name alone.
    pub method_calls_by_name: bool,
}

/// A function the second hop reaches, and where it calls `via`.
pub(super) struct Reached {
    pub function: Caller,
    pub path: PathBuf,
    pub line: u32,
    pub via: String,
}

/// The call sites of a method name that `types` types define.
pub(super) struct Unattributed {
    pub name: String,
    pub sites: usize,
    pub types: usize,
}

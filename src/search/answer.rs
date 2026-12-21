//! A search's answer as data: what `enrich` read from the disk for the hits
//! a search found, which `print` writes without reading anything.

use std::path::PathBuf;
use std::sync::Arc;

use tilth_core::search::callees::ResolvedCalleeNode;

use super::siblings::ResolvedSibling;
use crate::types::{Hit, SearchResult};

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
    /// Definitions, implementations, tests, usages in the definition's
    /// package, other usages.
    Faceted([Facet<'a>; 5]),
}

/// One facet of a part.
pub(super) struct Facet<'a> {
    /// How many hits the facet holds, counted before a repeated definition
    /// is dropped and usages are grouped into entries.
    pub hits: usize,
    pub entries: Vec<Entry<'a>>,
}

/// One entry of an answer: what it shows of its hits, and the source under
/// it.
pub(super) struct Entry<'a> {
    pub shown: Shown<'a>,
    pub body: Option<Body>,
}

/// What an entry shows above its source.
pub(super) enum Shown<'a> {
    /// One hit. `scope` names the definition or section around a usage.
    One {
        hit: &'a Hit,
        scope: Option<String>,
        preview: Option<Preview>,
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

/// The source under an entry.
pub(super) enum Body {
    Source {
        fence: Fence,
        calls: Calls,
        siblings: Siblings,
    },
    /// The definition's body is shown higher up in the answer.
    Above { range: (u32, u32) },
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

/// The functions a definition calls, each with the ones it calls in turn.
/// Empty when the definition calls none that resolve.
#[derive(Default)]
pub(super) struct Calls {
    pub nodes: Vec<ResolvedCalleeNode>,
    /// How many callees resolved, of which `nodes` holds the first.
    pub found: usize,
}

/// The members of the definition's parent that it refers to.
#[derive(Default)]
pub(super) struct Siblings {
    pub rows: Vec<ResolvedSibling>,
    /// How many resolved, of which `rows` holds the first.
    pub found: usize,
}

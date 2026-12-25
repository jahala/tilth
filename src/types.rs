//! Data that several of the program's modules share: the hits of a search
//! and their counts, what a walk skipped, a list cut at its cap, and how a
//! file is shown.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use tilth_core::{LineRange, UnreadSide};

/// What the output contains — shown in the header bracket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    Full,
    /// The first lines of a file that has no outline.
    Start,
    Outline,
    Signature,
    Keys,
    Empty,
    Generated,
    Minified,
    Section,
    Stripped,
}

impl std::fmt::Display for ViewMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Full => write!(f, "full"),
            Self::Start => write!(f, "start of file"),
            Self::Outline => write!(f, "outline"),
            Self::Signature => write!(f, "signature"),
            Self::Keys => write!(f, "keys"),
            Self::Empty => write!(f, "empty"),
            Self::Generated => write!(f, "generated — skipped"),
            Self::Minified => write!(f, "minified — skipped"),
            Self::Section => write!(f, "section"),
            Self::Stripped => write!(f, "stripped"),
        }
    }
}

/// The first rows of a list, up to a cap, and how many the list held.
#[derive(Clone, Debug)]
pub(crate) struct Capped<T> {
    pub rows: Vec<T>,
    pub found: usize,
}

impl<T> Default for Capped<T> {
    fn default() -> Self {
        Self::first(Vec::new(), 0)
    }
}

impl<T> Capped<T> {
    /// The first `cap` of `rows`.
    pub(crate) fn first(mut rows: Vec<T>, cap: usize) -> Self {
        let found = rows.len();
        rows.truncate(cap);
        Self { rows, found }
    }

    /// How many rows the cap left out.
    pub(crate) fn left_out(&self) -> usize {
        self.found - self.rows.len()
    }
}

/// A single search hit, carrying enough context for ranking and display.
#[derive(Debug, Clone)]
pub struct Hit {
    pub path: PathBuf,
    pub line: u32,
    pub text: String,
    /// The line is longer than a text search reads, so `text` is only its
    /// start.
    pub cut: bool,
    pub exact: bool,
    pub file_lines: u32,
    pub mtime: SystemTime,
    pub kind: HitKind,
}

/// What a hit's line is to the query.
#[derive(Debug, Clone)]
pub enum HitKind {
    Usage,
    Definition {
        name: String,
        range: LineRange,
        weight: u16,
    },
    /// `impl Trait for T` or `class C implements I`, found by the trait:
    /// `label` names the block, `target` is the trait.
    Impl {
        label: String,
        target: String,
        range: LineRange,
    },
    /// A Markdown heading that names the query, and its section's lines.
    Heading {
        name: String,
        section: LineRange,
    },
}

impl Hit {
    /// A hit on `line` of `path`, whose text is the line without its
    /// trailing whitespace.
    pub fn new(
        path: &Path,
        line: u32,
        text: &str,
        exact: bool,
        file_lines: u32,
        mtime: SystemTime,
        kind: HitKind,
    ) -> Self {
        Self {
            path: path.to_path_buf(),
            line,
            text: text.trim_end().to_string(),
            cut: false,
            exact,
            file_lines,
            mtime,
            kind,
        }
    }

    /// Whether the hit defines the query: every kind but a usage.
    pub fn is_definition(&self) -> bool {
        !matches!(self.kind, HitKind::Usage)
    }

    /// The name a definition carries: an impl's label, the query otherwise.
    pub fn name(&self) -> Option<&str> {
        match &self.kind {
            HitKind::Usage => None,
            HitKind::Definition { name, .. } | HitKind::Heading { name, .. } => Some(name),
            HitKind::Impl { label, .. } => Some(label),
        }
    }

    /// The lines a definition spans: its node, or a heading's section. `None`
    /// for a usage alone.
    pub fn range(&self) -> Option<LineRange> {
        match self.kind {
            HitKind::Usage => None,
            HitKind::Definition { range, .. }
            | HitKind::Impl { range, .. }
            | HitKind::Heading { section: range, .. } => Some(range),
        }
    }

    /// The ranking weight of the kind: a usage weighs nothing, a heading
    /// least of the definitions.
    pub fn weight(&self) -> u16 {
        match self.kind {
            HitKind::Usage => 0,
            HitKind::Definition { weight, .. } => weight,
            HitKind::Impl { .. } => 80,
            HitKind::Heading { .. } => 30,
        }
    }
}

/// The lines of one file a search matched, rising. A line that holds two
/// matches is in `lines` twice.
#[derive(Debug, Clone)]
pub struct FileMatches {
    pub path: PathBuf,
    pub lines: Vec<u32>,
}

impl FileMatches {
    /// How many matches `files` hold.
    pub fn total(files: &[Self]) -> usize {
        files.iter().map(|file| file.lines.len()).sum()
    }
}

/// Why a walk did not search a file that holds what it looked for.
#[derive(Debug, Clone, Copy)]
pub enum Skip {
    /// Over `tilth_core::program::source::MAX_FILE_SIZE`.
    TooLarge,
    /// Minified, by its name or its first lines.
    Minified,
}

/// What a search for definitions or for calls did not read although it holds
/// one: files, by why, and sides of merge conflicts. Each list is sorted.
#[derive(Debug, Clone, Default)]
pub struct Skipped {
    pub too_large: Vec<PathBuf>,
    pub minified: Vec<PathBuf>,
    pub unread_sides: Vec<UnreadSide>,
}

impl Skipped {
    /// What a walk for calls did not read.
    pub fn by_calls(too_large: Vec<PathBuf>, unread_sides: Vec<UnreadSide>) -> Self {
        Self {
            too_large,
            unread_sides,
            ..Self::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.too_large.is_empty() && self.minified.is_empty() && self.unread_sides.is_empty()
    }
}

/// What the hits of a search that it does not count as definitions are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsagesAre {
    /// Lines that spell the name a symbol search looks for.
    Name,
    /// Lines that spell a qualified symbol query's text (`Engine::run`), so a
    /// call of its bare name through a receiver (`e.run()`) is not among them.
    QualifiedName,
    /// Lines that hold the text or pattern of a content search. One may
    /// define what it names, so an answer calls each a match.
    Text,
}

/// Assembled search results before formatting.
#[derive(Debug)]
pub struct SearchResult {
    pub query: String,
    /// The directory match paths are shown relative to.
    pub scope: PathBuf,
    /// What the search covered, as its header names it: `scope`, or the
    /// one file in it that a file scope names.
    pub searched: PathBuf,
    /// The first matches, in rank order.
    pub matches: Vec<Hit>,
    /// Where every match is, in path order.
    pub places: Arc<[FileMatches]>,
    pub total_found: usize,
    pub definitions: usize,
    /// The definitions the name can mean: `definitions` without the Markdown
    /// headings that name the query, nor the constructors of a type it names.
    pub candidates: usize,
    pub usages: usize,
    pub usages_are: UsagesAre,
    /// Pre-cap subfacet counts. Computed in `symbol::search` by faceting the
    /// merged set before truncation; used by the renderer to print
    /// `displayed/total` headings and the per-facet hidden-count tail line.
    pub facet_totals: FacetTotals,
    /// The renderer names these, so a match that lives in one is never
    /// silently missing. A minified file is built from a source elsewhere,
    /// so it is named only when nothing was found.
    pub skipped: Skipped,
    /// Files with a hit that ends more than `tilth_core::program::source::MAX_LINE_LEN`
    /// bytes into its line, past the part a text search reads, sorted. The
    /// renderer names them.
    pub past_line_bound: Vec<PathBuf>,
    /// What a file in `skipped` or `past_line_bound` holds, any of these:
    /// the query, the bare name of a qualified symbol query, which a
    /// definition carries, or the words of a phrase searched word by word.
    pub held: Vec<String>,
    /// For a qualified query (`Owner::name`, `Owner.name`) that matched no
    /// definition: the definitions of the bare name that other owners hold,
    /// sorted by path and line. Empty otherwise.
    pub other_owners: Vec<OtherOwner>,
    /// What a hit is on a line the renderer prints: the pattern for a
    /// content or regex search, the bare name as a word for a symbol
    /// search. A line longer than the search's line width shows as a window
    /// around its first hit.
    pub hits: grep_regex::RegexMatcher,
}

/// A definition of a qualified query's bare name that another owner holds,
/// or no owner (`owner: None`, a top-level definition).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct OtherOwner {
    pub path: PathBuf,
    pub line: u32,
    pub owner: Option<String>,
}

/// The facets an answer lists a symbol search's hits under, in its order.
#[derive(Clone, Copy)]
pub enum FacetKind {
    Definitions,
    Implementations,
    Tests,
    /// Usages in the primary definition's package.
    UsagesLocal,
    UsagesCross,
}

impl FacetKind {
    /// Every facet, in declaration order, so `kind as usize` is its index.
    pub const ALL: [Self; 5] = [
        Self::Definitions,
        Self::Implementations,
        Self::Tests,
        Self::UsagesLocal,
        Self::UsagesCross,
    ];
}

/// Pre-cap counts per facet, indexed by `FacetKind as usize`. All zero for
/// callers that don't facet (`content::search`, `regex` paths) — the
/// renderer renders a bare count when displayed == total, so zero totals
/// never surface a header.
pub type FacetTotals = [usize; FacetKind::ALL.len()];

/// Tokens ≈ bytes / 4. Ceiling division, no float.
#[must_use]
pub fn estimate_tokens(byte_len: u64) -> u64 {
    byte_len.div_ceil(4)
}

#[cfg(test)]
mod tests {
    use super::FacetKind;

    /// `FacetTotals` and `facets::facet` index by `kind as usize`, which
    /// holds only while `ALL` lists the kinds in declaration order.
    #[test]
    fn facet_kinds_list_in_declaration_order() {
        for (i, kind) in FacetKind::ALL.into_iter().enumerate() {
            assert_eq!(kind as usize, i);
        }
    }
}

use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// What kind of query the user issued.
#[derive(Debug)]
pub enum QueryType {
    FilePath(PathBuf),
    Glob(String),
    Symbol(String),
    /// Broad concept query — single lowercase word or multi-word phrase
    /// that likely refers to a feature/module/flow rather than an exact symbol.
    Concept(String),
    Content(String),
    /// Slash-wrapped regex: `/pattern/` → regex content search.
    Regex(String),
    /// Path-like query that didn't resolve — try symbol, then content.
    Fallthrough(String),
}

/// What the output contains — shown in the header bracket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    Full,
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

/// A single search hit, carrying enough context for ranking and display.
#[derive(Debug, Clone)]
pub struct Hit {
    pub path: PathBuf,
    pub line: u32,
    pub text: String,
    pub exact: bool,
    pub file_lines: u32,
    pub mtime: SystemTime,
    pub kind: HitKind,
}

/// What a hit's line is to the query. Ranges are 1-indexed and inclusive.
#[derive(Debug, Clone)]
pub enum HitKind {
    Usage,
    /// `range` is `None` for a definition found by the keyword heuristic in
    /// a file with no grammar.
    Definition {
        name: String,
        range: Option<(u32, u32)>,
        weight: u16,
    },
    /// `impl Trait for T` or `class C implements I`, found by the trait:
    /// `label` names the block, `target` is the trait.
    Impl {
        label: String,
        target: String,
        range: (u32, u32),
    },
    /// A Markdown heading that names the query, and its section's lines.
    Heading {
        name: String,
        section: (u32, u32),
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

    /// The lines a definition spans: its node, or a heading's section.
    pub fn range(&self) -> Option<(u32, u32)> {
        match self.kind {
            HitKind::Usage => None,
            HitKind::Definition { range, .. } => range,
            HitKind::Impl { range, .. } | HitKind::Heading { section: range, .. } => Some(range),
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

/// Assembled search results before formatting.
#[derive(Debug)]
pub struct SearchResult {
    pub query: String,
    /// The directory match paths are shown relative to.
    pub scope: PathBuf,
    /// What the search covered, as its header names it: `scope`, or the
    /// one file in it that a file scope names.
    pub searched: PathBuf,
    pub matches: Vec<Hit>,
    pub total_found: usize,
    pub definitions: usize,
    /// The definitions in code files: `definitions` without the Markdown
    /// headings that name the query.
    pub code_definitions: usize,
    pub usages: usize,
    /// The usages are the lines that spell a qualified symbol query's text
    /// (`Engine::run`), so a call of its bare name through a receiver
    /// (`e.run()`) is not among them. False for a bare query and for content
    /// search, whose usages are every line that holds the query.
    pub usages_by_qualified_text: bool,
    /// Pre-cap subfacet counts. Computed in `symbol::search` by faceting the
    /// merged set before truncation; used by the renderer to print
    /// `displayed/total` headings and the per-facet hidden-count tail line.
    pub facet_totals: FacetTotals,
    /// Files over `tilth_core::source::MAX_FILE_SIZE` that the walk skipped
    /// even though they contain the query, sorted. The renderer names them,
    /// so a match that lives in a big file is never silently missing.
    pub skipped_large: Vec<PathBuf>,
    /// Files with a hit that ends more than `tilth_core::source::MAX_LINE_LEN`
    /// bytes into its line, past the part a text search reads, sorted. The
    /// renderer names them.
    pub past_line_bound: Vec<PathBuf>,
    /// What the walk looked for in the files it skipped for size: the
    /// query, or for a qualified symbol query its bare name, which a
    /// definition carries.
    pub skipped_for: String,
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

/// Pre-cap counts per subfacet. Defaults to all-zero for callers that don't
/// facet (`content::search`, `regex` paths) — the renderer renders a bare
/// count when displayed == total, so zero totals never surface a header.
#[derive(Debug, Default, Clone, Copy)]
pub struct FacetTotals {
    pub definitions: usize,
    pub implementations: usize,
    pub tests: usize,
    pub usages_local: usize,
    pub usages_cross: usize,
}

/// Tokens ≈ bytes / 4. Ceiling division, no float.
#[must_use]
pub fn estimate_tokens(byte_len: u64) -> u64 {
    byte_len.div_ceil(4)
}

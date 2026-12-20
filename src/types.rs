use std::path::PathBuf;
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

/// A single search match, carrying enough context for ranking and display.
#[derive(Debug, Clone)]
pub struct Match {
    pub path: PathBuf,
    pub line: u32,
    pub text: String,
    pub is_definition: bool,
    pub exact: bool,
    pub file_lines: u32,
    pub mtime: SystemTime,
    /// Line range of the enclosing definition node (for expand).
    /// Populated by tree-sitter for definitions; None for usages.
    pub def_range: Option<(u32, u32)>,
    /// The defined symbol name (populated from AST during definition detection).
    pub def_name: Option<String>,
    /// Semantic weight for definition kinds. 0 for usages.
    pub def_weight: u16,
    /// For impl/implements matches: the trait or interface being implemented.
    /// None for primary definitions and plain usages.
    pub impl_target: Option<String>,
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
    /// The first matches in display order: the ones an answer shows with
    /// their context.
    pub matches: Vec<Match>,
    /// Every match's place, `matches` among them.
    pub locations: crate::search::locations::Locations,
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
    /// Files the walk did not search whole even though they contain the
    /// query, sorted; `skipped_why` says why. The renderer names them, so a
    /// match that lives in a big file is never silently missing.
    pub skipped_large: Vec<PathBuf>,
    /// Why the files in `skipped_large` were not searched whole.
    pub skipped_why: Skipped,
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

/// Why a search did not search a file whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skipped {
    /// The file is over `tilth_core::source::MAX_FILE_SIZE`, the limit for
    /// parsing, so a search that parses skipped it.
    OverParseLimit,
    /// A line of the file is longer than `tilth_core::source::MAX_LINE_LEN`,
    /// and a text search reads only that much of one line.
    PastLineLimit,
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

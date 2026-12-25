//! Per-file Bloom filters for fast "does file X contain symbol Y?" queries.
//!
//! Used to pre-filter candidate files before expensive tree-sitter parsing
//! in callee/caller resolution. A Bloom filter can definitively say "no"
//! (symbol is NOT in this file) but may produce false positives.
//!
//! A filter holds every name in its file, read by a plain scan with no
//! tree-sitter, fast enough to run on every uncached file.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{PoisonError, RwLock};

use fastbloom::BloomFilter;

use crate::fingerprint::{Fingerprint, Fingerprints};
use crate::lang::detect_file_type;
use crate::lang::spec::NameRule;
use crate::lang::table::spec;
use crate::types::{FileType, Lang};

/// The most memory the cached filters may hold, by [`entry_bytes`]. On
/// 2026-11-11 a callers walk over a cargo registry source of 1,420 crates
/// (1.9 GB, 67,762 files cached) filled 77 MB, when the filters left out the
/// names of strings and comments. On 2026-12-20, over a registry source of
/// 121 crates (281 MB, 5,303 files cached), the filters fill 8.3 MB holding
/// every name, against 5.2 MB without those names. At that ratio the larger
/// tree's filters would fill about 123 MB, an estimate not measured: still
/// within this budget, so a repeated walk over it finds every filter cached.
const CACHE_BUDGET_BYTES: usize = 128 * 1024 * 1024;

/// Thread-safe cache of per-file Bloom filters, keyed by path. A filter
/// answers only for the text it was built from, and is built again when the
/// file holds another.
///
/// The filters stay within a memory budget. When a new filter would take
/// them over it, the cache drops them all and starts again: a dropped file
/// is checked again from its content, as on its first visit. A walk over a
/// tree that fits the budget never meets it; a walk over a larger one
/// rebuilds filters as it would with no cache.
pub struct BloomFilterCache {
    filters: RwLock<Filters>,
    budget: usize,
    fingerprints: Fingerprints,
}

/// The cached filters and the bytes they hold, kept together under one lock
/// so the count is exact.
#[derive(Default)]
struct Filters {
    entries: HashMap<PathBuf, Entry>,
    bytes: usize,
}

struct Entry {
    filter: BloomFilter,
    from: Fingerprint,
}

impl Default for BloomFilterCache {
    fn default() -> Self {
        Self::new()
    }
}

impl BloomFilterCache {
    /// Create an empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::with_budget(CACHE_BUDGET_BYTES)
    }

    fn with_budget(budget: usize) -> Self {
        Self {
            filters: RwLock::default(),
            budget,
            fingerprints: Fingerprints::default(),
        }
    }

    /// Whether one of `symbols` might be in `content`, the text of the file
    /// at `path`: by the filter cached for that text, or else by a new one,
    /// cached. `true` may be a false positive; on `false` none is there.
    pub(crate) fn contains_any<S: AsRef<str>>(
        &self,
        path: &Path,
        content: &str,
        symbols: impl IntoIterator<Item = S>,
    ) -> bool {
        let from = self.fingerprints.of(content);
        let mut symbols = symbols.into_iter();
        if let Some(entry) = self
            .filters
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .get(path)
            .filter(|entry| entry.from == from)
        {
            return symbols.any(|symbol| entry.filter.contains(symbol.as_ref()));
        }

        let filter = build_filter(content, code_lang(path));
        let result = symbols.any(|symbol| filter.contains(symbol.as_ref()));
        self.filters
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(path.to_path_buf(), Entry { filter, from }, self.budget);
        result
    }
}

impl Filters {
    /// Cache `entry` for `path` in place of any older one, keeping the
    /// filters within `budget`. A filter larger than the whole budget is not
    /// cached.
    fn insert(&mut self, path: PathBuf, entry: Entry, budget: usize) {
        if let Some(stale) = self.entries.remove(&path) {
            self.bytes -= entry_bytes(&path, &stale.filter);
        }
        let cost = entry_bytes(&path, &entry.filter);
        if cost > budget {
            return;
        }
        if self.bytes + cost > budget {
            self.entries.clear();
            self.bytes = 0;
        }
        self.bytes += cost;
        self.entries.insert(path, entry);
    }
}

/// The memory one cached filter holds: its bits, its path, and its slot in
/// the table. The table's spare slots are not counted.
fn entry_bytes(path: &Path, filter: &BloomFilter) -> usize {
    std::mem::size_of::<(PathBuf, Entry)>() + path.as_os_str().len() + filter.num_bits() / 8
}

/// The source language of `path`, or `None` when it is not a known code file.
fn code_lang(path: &Path) -> Option<Lang> {
    match detect_file_type(path) {
        FileType::Code(lang) => Some(lang),
        FileType::Markdown
        | FileType::StructuredData
        | FileType::Tabular
        | FileType::Log
        | FileType::Other => None,
    }
}

/// The seed of every filter. fastbloom draws a random seed per filter by
/// default, which makes false positives, and so which files a batch search
/// reads, differ between runs over the same tree. A fixed seed makes a
/// filter's answers a function of the content alone. The value spells
/// `tilth_bloom_seed` in ASCII.
const FILTER_SEED: u128 = 0x7469_6c74_685f_626c_6f6f_6d5f_7365_6564;

/// Build a Bloom filter from file content by extracting all names.
fn build_filter(content: &str, lang: Option<Lang>) -> BloomFilter {
    let idents: Vec<&str> = extract_identifiers(content, lang).collect();
    // Sized for total token count, not unique identifiers -- duplicates over-allocate
    // the filter, so the achieved FPR is well below the 0.01 target in practice.
    let expected = idents.len().max(1);

    let mut filter = BloomFilter::with_false_pos(0.01)
        .seed(&FILTER_SEED)
        .expected_items(expected);
    for ident in idents {
        filter.insert(ident);
    }
    filter
}

/// Every name in `content`, wherever it stands: in code, a string, a
/// comment, a heredoc or a regex alike.
///
/// A name is a name by the language's [`NameRule`], the rule its grammar
/// reads names by, so the filter holds every name a parse of the file can
/// find (`save!` in Ruby, `größe` in Python). A file in no known language
/// is read by [`NameRule::PLAIN`].
///
/// The scan does not tell code from text. The names of strings and
/// comments let more files through to the parse, which finds no call site
/// in them. Leaving them out took a lexer for every string and comment form
/// of every language, and each form it misread hid the names after it, and
/// with them real call sites (#467).
fn extract_identifiers(content: &str, lang: Option<Lang>) -> impl Iterator<Item = &str> {
    Names {
        src: content,
        pos: 0,
        rule: lang.map_or(NameRule::PLAIN, |lang| spec(lang).names),
        pending: None,
    }
}

/// The names of a text, in order, by [`extract_identifiers`].
struct Names<'a> {
    src: &'a str,
    /// Where the scan resumes.
    pos: usize,
    rule: NameRule,
    /// The name just returned without its trailing mark, returned next.
    pending: Option<&'a str>,
}

impl<'a> Iterator for Names<'a> {
    type Item = &'a str;

    /// The next name. A name that ends in a mark is returned with it, and
    /// the next call returns it without: the mark may be the first
    /// character of an operator (`count!=0`), which only a parser can tell.
    fn next(&mut self) -> Option<&'a str> {
        if let Some(bare) = self.pending.take() {
            return Some(bare);
        }
        let (src, rule) = (self.src, self.rule);
        let letter = self.pos + src[self.pos..].find(|c| rule.starts(c))?;
        let sign = src[self.pos..letter].chars().next_back();
        let start = letter - sign.filter(|&c| rule.signs(c)).map_or(0, char::len_utf8);
        let end = src[letter..]
            .find(|c| !rule.continues(c))
            .map_or(src.len(), |at| letter + at);
        self.pos = end;
        if let Some(mark) = src[end..].chars().next().filter(|&c| rule.ends(c)) {
            self.pending = Some(&src[start..end]);
            self.pos += mark.len_utf8();
        }
        Some(&src[start..self.pos])
    }
}

#[cfg(test)]
mod tests;

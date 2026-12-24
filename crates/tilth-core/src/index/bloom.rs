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
use std::time::SystemTime;

use fastbloom::BloomFilter;

use crate::lang::detect_file_type;
use crate::lang::spec::NameRule;
use crate::lang::table::spec;
use crate::types::{FileType, Lang};

// ---------------------------------------------------------------------------
// BloomFilterCache
// ---------------------------------------------------------------------------

/// The most memory the cached filters may hold, by [`entry_bytes`]. On
/// 2026-11-11 a callers walk over a cargo registry source of 1,420 crates
/// (1.9 GB, 67,762 files cached) filled 77 MB, when the filters left out the
/// names of strings and comments. On 2026-12-20, over a registry source of
/// 121 crates (281 MB, 5,303 files cached), the filters fill 8.3 MB holding
/// every name, against 5.2 MB without those names. At that ratio the larger
/// tree's filters would fill about 123 MB, an estimate not measured: still
/// within this budget, so a repeated walk over it finds every filter cached.
const CACHE_BUDGET_BYTES: usize = 128 * 1024 * 1024;

/// Thread-safe cache of per-file Bloom filters, keyed by path and validated
/// by mtime. Stale entries are automatically rebuilt on access.
///
/// The filters stay within a memory budget. When a new filter would take
/// them over it, the cache drops them all and starts again: a dropped file
/// is checked again from its content, as on its first visit. A walk over a
/// tree that fits the budget never meets it; a walk over a larger one
/// rebuilds filters as it would with no cache.
pub struct BloomFilterCache {
    filters: RwLock<Filters>,
    budget: usize,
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
    mtime: SystemTime,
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
        }
    }

    /// Check if `symbol` might appear in the file at `path`.
    ///
    /// - If a cached filter exists with matching `mtime`, queries it directly.
    /// - Otherwise, builds a new filter from `content`, caches it, then queries.
    ///
    /// Returns `true` if the symbol MIGHT be in the file (possible false positive),
    /// `false` if it is DEFINITELY absent.
    #[must_use]
    pub fn contains(&self, path: &Path, mtime: SystemTime, content: &str, symbol: &str) -> bool {
        // Fast path: check existing cached entry
        if let Some(entry) = self
            .filters
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .get(path)
            .filter(|entry| entry.mtime == mtime)
        {
            return entry.filter.contains(symbol);
        }

        // Cache miss or stale: build and cache a new filter
        let filter = build_filter(content, code_lang(path));
        let result = filter.contains(symbol);
        self.filters
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(path.to_path_buf(), Entry { filter, mtime }, self.budget);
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

// ---------------------------------------------------------------------------
// Name extraction
// ---------------------------------------------------------------------------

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
        let start = self.pos + src[self.pos..].find(|c| rule.starts(c))?;
        let end = src[start..]
            .char_indices()
            .skip(1)
            .find(|&(_, c)| !rule.continues(c))
            .map_or(src.len(), |(at, _)| start + at);
        self.pos = end;
        if let Some(mark) = src[end..].chars().next().filter(|&c| rule.ends(c)) {
            self.pending = Some(&src[start..end]);
            self.pos += mark.len_utf8();
        }
        Some(&src[start..self.pos])
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    impl BloomFilterCache {
        /// How many filters the cache holds, and the bytes they take.
        ///
        /// The bytes are summed from the filters themselves, and must match the
        /// count the cache keeps.
        fn held(&self) -> (usize, usize) {
            let filters = self.filters.read().unwrap_or_else(PoisonError::into_inner);
            let bytes = filters
                .entries
                .iter()
                .map(|(path, entry)| entry_bytes(path, &entry.filter))
                .sum();
            assert_eq!(filters.bytes, bytes, "the cache miscounts its bytes");
            (filters.entries.len(), bytes)
        }

        fn holds(&self, path: &Path) -> bool {
            self.filters
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .entries
                .contains_key(path)
        }
    }

    /// Assert that the names read from `src` hold each of `words` as often
    /// as `src` spells it.
    fn assert_holds_each(lang: Lang, src: &str, words: &[&str]) {
        let idents: Vec<&str> = extract_identifiers(src, Some(lang)).collect();
        for &word in words {
            assert_eq!(
                idents.iter().filter(|&&name| name == word).count(),
                src.matches(word).count(),
                "{lang:?}: {word:?} in {src:?}: {idents:?}"
            );
        }
    }

    /// The path, content and one defined symbol of the `i`th file of a tree.
    fn nth_file(i: usize) -> (PathBuf, String, String) {
        let symbol = format!("present_{i}");
        let content = format!("fn {symbol}() {{}}\n");
        (PathBuf::from(format!("/tree/file_{i}.rs")), content, symbol)
    }

    /// A cache with room for about `files` filters like those of [`nth_file`].
    fn cache_with_room_for(files: usize) -> BloomFilterCache {
        let (path, content, _) = nth_file(0);
        let one = entry_bytes(&path, &build_filter(&content, Some(Lang::Rust)));
        BloomFilterCache::with_budget(one * files)
    }

    #[test]
    fn cache_stays_within_its_budget() {
        let cache = cache_with_room_for(10);
        for i in 0..100 {
            let (path, content, symbol) = nth_file(i);
            assert!(cache.contains(&path, SystemTime::UNIX_EPOCH, &content, &symbol));
            let (_, bytes) = cache.held();
            assert!(
                bytes <= cache.budget,
                "after {} files the cache holds {bytes} bytes, over its budget of {}",
                i + 1,
                cache.budget
            );
        }
        let (filters, _) = cache.held();
        assert!(filters <= 10, "the cache holds {filters} filters");
    }

    #[test]
    fn evicted_file_is_checked_again_from_its_content() {
        let cache = cache_with_room_for(10);
        let mtime = SystemTime::UNIX_EPOCH;
        for i in 0..100 {
            let (path, content, symbol) = nth_file(i);
            assert!(cache.contains(&path, mtime, &content, &symbol));
        }
        let (first, content, symbol) = nth_file(0);
        assert!(!cache.holds(&first), "the first file was not evicted");
        assert!(cache.contains(&first, mtime, &content, &symbol));
        assert!(!cache.contains(&first, mtime, &content, "present_1"));
    }

    #[test]
    fn test_basic_membership() {
        let mut bf = BloomFilter::with_false_pos(0.01).expected_items(100);
        bf.insert("foo");
        bf.insert("bar");
        bf.insert("baz");

        assert!(bf.contains("foo"));
        assert!(bf.contains("bar"));
        assert!(bf.contains("baz"));
    }

    #[test]
    fn extracts_identifiers_across_rust_lifetimes() {
        let src = "fn longest<'a>(x: &'a str, y: &'a str) -> &'a str { x }";
        let idents: Vec<&str> = extract_identifiers(src, Some(Lang::Rust)).collect();
        for want in ["fn", "longest", "x", "y", "str"] {
            assert!(
                idents.contains(&want),
                "lifetime tick swallowed identifier {want:?}; got {idents:?}"
            );
        }
    }

    /// A character literal's name and the names after it are held.
    #[test]
    fn a_char_literal_and_the_names_after_it_are_held() {
        let src = "let c = 'a'; let d = '\\n'; fn target() {}";
        let idents: Vec<&str> = extract_identifiers(src, Some(Lang::Rust)).collect();
        assert!(idents.contains(&"target"), "got {idents:?}");
        assert!(idents.contains(&"a"), "got {idents:?}");
    }

    /// A single-quoted string's names and the names after it are held.
    #[test]
    fn a_single_quoted_string_and_the_names_after_it_are_held() {
        assert_holds_each(
            Lang::JavaScript,
            "let x = 'foo'; bar();",
            &["let", "x", "foo", "bar"],
        );
    }

    #[test]
    fn test_definitely_not_present() {
        let mut bf = BloomFilter::with_false_pos(0.01).expected_items(10);
        bf.insert("alpha");
        bf.insert("beta");
        bf.insert("gamma");

        // With only 3 items in a filter sized for 10 at 1% FPR,
        // these should almost certainly return false.
        let mut false_positives = 0;
        let test_items = [
            "delta", "epsilon", "zeta", "eta", "theta", "iota", "kappa", "lambda", "mu", "nu",
            "xi", "omicron", "pi", "rho", "sigma", "tau", "upsilon", "phi", "chi", "psi", "omega",
        ];
        for item in &test_items {
            if bf.contains(item) {
                false_positives += 1;
            }
        }
        // At most 1 false positive out of 21 items is generous
        assert!(
            false_positives <= 1,
            "too many false positives: {false_positives}/{}",
            test_items.len()
        );
    }

    #[test]
    fn test_false_positive_rate() {
        let n = 500;
        let mut bf = BloomFilter::with_false_pos(0.01).expected_items(n);

        // Insert N items
        for i in 0..n {
            bf.insert(&format!("item_{i}"));
        }

        // Verify all inserted items are found
        for i in 0..n {
            assert!(bf.contains(&format!("item_{i}")), "missing item_{i}");
        }

        // Test M random items that were NOT inserted
        let m = 10_000;
        let mut false_positives = 0;
        for i in 0..m {
            if bf.contains(&format!("notinserted_{i}")) {
                false_positives += 1;
            }
        }

        let fpr = f64::from(false_positives) / f64::from(m);
        // Target is 1%, allow up to 5% for statistical variance
        assert!(
            fpr < 0.05,
            "false positive rate too high: {fpr:.4} ({false_positives}/{m})"
        );
    }

    #[test]
    fn test_identifier_extraction() {
        let code = "fn foo(bar: Baz) { qux() }";
        let idents: Vec<&str> = extract_identifiers(code, Some(Lang::Rust)).collect();
        assert_eq!(idents, vec!["fn", "foo", "bar", "Baz", "qux"]);
    }

    #[test]
    fn test_identifier_extraction_holds_strings() {
        let code = r#"let x = "hello world"; let y = 42;"#;
        let idents: Vec<&str> = extract_identifiers(code, Some(Lang::Rust)).collect();
        assert_eq!(idents, ["let", "x", "hello", "world", "let", "y"]);
    }

    #[test]
    fn test_identifier_extraction_holds_comments() {
        let code = "fn real() // fn fake()\n/* fn also_fake() */\nfn another()";
        let idents: Vec<&str> = extract_identifiers(code, Some(Lang::Rust)).collect();
        assert_eq!(
            idents,
            [
                "fn",
                "real",
                "fn",
                "fake",
                "fn",
                "also_fake",
                "fn",
                "another"
            ]
        );
    }

    #[test]
    fn test_identifier_extraction_underscores_and_numbers() {
        let code = "_private __dunder var_123 _0 a1b2c3";
        let idents: Vec<&str> = extract_identifiers(code, Some(Lang::Rust)).collect();
        assert_eq!(
            idents,
            vec!["_private", "__dunder", "var_123", "_0", "a1b2c3"]
        );
    }

    #[test]
    fn test_identifier_extraction_empty() {
        let idents: Vec<&str> = extract_identifiers("", Some(Lang::Rust)).collect();
        assert_eq!(idents, Vec::<&str>::new());
    }

    #[test]
    fn test_identifier_extraction_no_identifiers() {
        let idents: Vec<&str> = extract_identifiers("123 + 456 = 789", Some(Lang::Rust)).collect();
        assert_eq!(idents, Vec::<&str>::new());
    }

    #[test]
    fn test_cache_mtime_invalidation() {
        let cache = BloomFilterCache::new();
        let path = Path::new("/tmp/test_bloom.rs");

        let old_content = "fn old_function() {}";
        let new_content = "fn new_function() {}";

        let mtime_old = SystemTime::UNIX_EPOCH;
        let mtime_new = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);

        // Cache with old content
        assert!(cache.contains(path, mtime_old, old_content, "old_function"));
        assert!(!cache.contains(path, mtime_old, old_content, "new_function"));

        // Same mtime: should use cached filter (old content), even though
        // we pass new content -- the cache trusts the mtime.
        assert!(cache.contains(path, mtime_old, new_content, "old_function"));

        // Different mtime: should rebuild from new content
        assert!(cache.contains(path, mtime_new, new_content, "new_function"));
        assert!(!cache.contains(path, mtime_new, new_content, "old_function"));
        let (filters, _) = cache.held();
        assert_eq!(filters, 1, "the stale filter was kept");
    }

    #[test]
    fn test_identifier_extraction_escaped_strings() {
        let code = r#"let s = "escaped \"quote\" inside"; let t = 1;"#;
        let idents: Vec<&str> = extract_identifiers(code, Some(Lang::Rust)).collect();
        assert_eq!(
            idents,
            ["let", "s", "escaped", "quote", "inside", "let", "t"]
        );
    }

    #[test]
    fn test_identifier_extraction_single_quotes() {
        let code = "let c = 'a'; let d = 'b';";
        let idents: Vec<&str> = extract_identifiers(code, Some(Lang::Rust)).collect();
        assert!(idents.contains(&"let"));
        assert!(idents.contains(&"c"));
        assert!(idents.contains(&"d"));
    }

    /// A source of `n` distinct identifiers, enough to fill a filter to its target rate.
    fn many_identifiers(n: usize) -> String {
        use std::fmt::Write as _;
        let mut source = String::new();
        for i in 0..n {
            writeln!(source, "fn present_{i}() {{}}").expect("writing to a String cannot fail");
        }
        source
    }

    #[test]
    fn filter_answers_are_a_function_of_the_content() {
        // Two filters built from the same content must answer every question alike,
        // false positives included. With a random seed per filter they do not, and a
        // caller search over the same tree then returns different call sites on
        // different runs.
        let content = many_identifiers(2_000);
        let first = build_filter(&content, Some(Lang::Rust));
        let second = build_filter(&content, Some(Lang::Rust));
        let answers = |filter: &BloomFilter| -> Vec<bool> {
            (0..20_000)
                .map(|i| filter.contains(format!("absent_{i}").as_str()))
                .collect()
        };
        assert_eq!(
            answers(&first),
            answers(&second),
            "two filters over the same content disagree: the seed is not fixed"
        );
    }

    /// A triple-quoted string holding a quote and an apostrophe once hid
    /// every name after it (from a real test file). Its names and the names
    /// after it are held.
    #[test]
    fn a_triple_quoted_string_and_the_names_after_it_are_held() {
        let src = concat!(
            "def before():\n",
            "    pass\n",
            "\n",
            "FIXTURE = \"\"\"\n",
            "{\"prompt\": \"count ripgrep's lines\"}\n",
            "\"\"\"\n",
            "\n",
            "def after_the_apostrophe():\n",
            "    pass\n",
            "\n",
            "after_the_apostrophe()\n",
        );
        assert_holds_each(
            Lang::Python,
            src,
            &["before", "prompt", "ripgrep", "after_the_apostrophe"],
        );
        let single = "DOC = '''it's \"quoted\" here'''\ndef after():\n    pass\n";
        assert_holds_each(Lang::Python, single, &["quoted", "here", "after"]);
    }

    /// A `#` comment's names, and the names after it, are held, whether the
    /// comment starts a line or follows code with no space.
    #[test]
    fn a_hash_comment_and_the_names_after_it_are_held() {
        let src = "# don't call this twice\ndef after_the_comment():\n    pass\n";
        for lang in [Lang::Python, Lang::Ruby, Lang::Bash, Lang::Elixir] {
            assert_holds_each(lang, src, &["twice", "after_the_comment"]);
        }
        let glued = "setup()# don't call this twice\ndef after_the_comment():\n    pass\n";
        assert_holds_each(
            Lang::Python,
            glued,
            &["setup", "twice", "after_the_comment"],
        );
    }

    #[test]
    fn hash_inside_a_word_is_not_a_comment() {
        // Shell `${#name}` and `$#` are code, and so is a `#` inside a word.
        let src = "count=${#items}; n=$#; url=a#b next_step\n";
        assert_holds_each(Lang::Bash, src, &["items", "next_step"]);
    }

    #[test]
    fn rust_attribute_hash_is_not_a_comment() {
        let src = "#[derive(Debug)]\nstruct After;\n";
        let idents: Vec<&str> = extract_identifiers(src, Some(Lang::Rust)).collect();
        assert!(idents.contains(&"derive"), "got {idents:?}");
        assert!(idents.contains(&"After"), "got {idents:?}");
    }

    #[test]
    fn php_attribute_hash_is_not_a_comment() {
        let src = "<?php\n#[Route(path)]\nfunction after() {}\n";
        let idents: Vec<&str> = extract_identifiers(src, Some(Lang::Php)).collect();
        assert!(idents.contains(&"Route"), "got {idents:?}");
        assert!(idents.contains(&"after"), "got {idents:?}");
    }

    /// Each name is one token, spelled as its language spells it (#375).
    #[test]
    fn a_name_is_read_by_its_languages_rule() {
        for (lang, src, name) in [
            (Lang::Ruby, "order.persist!\n", "persist!"),
            (Lang::Ruby, "raise unless ok?\n", "ok?"),
            (Lang::Elixir, "order = fetch!(id)\n", "fetch!"),
            (Lang::Python, "return größe()\n", "größe"),
            (Lang::Rust, "let n = größe();\n", "größe"),
            (Lang::JavaScript, "return $http();\n", "$http"),
            (Lang::Java, "run$();\n", "run$"),
            (Lang::Bash, "main() {\n  my-helper\n}\n", "my-helper"),
        ] {
            let idents: Vec<&str> = extract_identifiers(src, Some(lang)).collect();
            assert!(
                idents.contains(&name),
                "{lang:?}: {name:?} not in {idents:?}"
            );
        }
    }

    /// A trailing mark may be an operator's first character (`count!=0`),
    /// which only a parser can tell, so the name is held both with and
    /// without it. A mark is never a name of its own.
    #[test]
    fn a_name_with_a_trailing_mark_is_also_held_without_it() {
        let idents: Vec<&str> = extract_identifiers("x = count!=0\n", Some(Lang::Ruby)).collect();
        assert_eq!(idents, ["x", "count!", "count"]);
    }

    /// The marks and extra characters are one language's: `$` is a sigil in
    /// PHP, and `!` is a Rust macro's, not part of its name.
    #[test]
    fn another_languages_name_characters_split_a_name() {
        let php: Vec<&str> = extract_identifiers("$order->save();\n", Some(Lang::Php)).collect();
        assert_eq!(php, ["order", "save"]);
        let rust: Vec<&str> = extract_identifiers("validate!(x);\n", Some(Lang::Rust)).collect();
        assert_eq!(rust, ["validate", "x"]);
    }

    /// The code in a string's holes and the string's text are held, by each
    /// language's form of hole (#398). `text` stands in the string's text and
    /// `code` in a hole.
    #[test]
    fn a_strings_holes_and_text_are_held() {
        for (lang, src) in [
            (Lang::JavaScript, "s = `text ${code(x)} text`;\n"),
            (Lang::TypeScript, "s = `text ${code(x)} text`;\n"),
            (Lang::Tsx, "s = `text ${code(x)} text`;\n"),
            (Lang::Ruby, "s = \"text #{code(x)} text\"\n"),
            (Lang::Ruby, "s = `text #{code(x)} text`\n"),
            (Lang::Elixir, "s = \"text #{code(x)} text\"\n"),
            (Lang::Elixir, "s = \"\"\"\ntext #{code(x)} text\n\"\"\"\n"),
            (Lang::Elixir, "s = 'text #{code(x)} text'\n"),
            (Lang::Kotlin, "val s = \"text ${code(x)} text\"\n"),
            (Lang::Kotlin, "val s = \"\"\"text ${code(x)} text\"\"\"\n"),
            (Lang::Scala, "val s = s\"text ${code(x)} text\"\n"),
            (Lang::Scala, "val s = raw\"\"\"text ${code(x)} text\"\"\"\n"),
            (Lang::Swift, "let s = \"text \\(code(x)) text\"\n"),
            (
                Lang::Swift,
                "let s = \"\"\"\ntext \\(code(x)) text\n\"\"\"\n",
            ),
            (Lang::Python, "s = f\"text {code(x)} text\"\n"),
            (Lang::Python, "s = rf'text {code(x)} text'\n"),
            (Lang::Python, "s = F\"\"\"text {code(x)} text\"\"\"\n"),
            (Lang::CSharp, "var s = $\"text {code(x)} text\";\n"),
            (Lang::CSharp, "var s = $@\"text {code(x)} text\";\n"),
            (Lang::Bash, "s=\"text $(code x) text\"\n"),
            (Lang::Bash, "s=\"text `code x` text\"\n"),
            (Lang::Bash, "s=`code x`\n"),
            (Lang::Php, "$s = \"text {$code->x()} text\";\n"),
        ] {
            assert_holds_each(lang, src, &["code", "text"]);
        }
    }

    /// A name is split from what stands before it in a hole and after an
    /// escape, as the string states that once read holes split it: the
    /// opener ends the text before it (`"\n#{fzz}"`). A backslash before a
    /// name in code is no escape: a shell's `\fzz` runs `fzz`, and PHP's
    /// `\App\fzz()` calls it.
    #[test]
    fn a_name_in_a_hole_or_after_a_backslash_is_its_own() {
        for (lang, src) in [
            (Lang::Ruby, "s = \"#{fzz(x)}\"\n"),
            (Lang::Ruby, "s = \"\\n#{fzz(x)}\"\n"),
            (Lang::JavaScript, "s = `${fzz()}`;\n"),
            (Lang::JavaScript, "s = `\\n${fzz()}`;\n"),
            (Lang::Kotlin, "val s = \"\\n${fzz()}\"\n"),
            (Lang::Swift, "let s = \"\\n\\(fzz())\"\n"),
            (Lang::Python, "s = f\"\\n{fzz()}\"\n"),
            (Lang::CSharp, "var s = $\"\\n{fzz()}\";\n"),
            (Lang::Bash, "s=\"\\n$(fzz)\"\n"),
            (Lang::Php, "$s = \"\\n{$o->fzz()}\";\n"),
            (Lang::Bash, "\\fzz\n"),
            (Lang::Php, "<?php\n\\App\\fzz();\n"),
        ] {
            assert_holds_each(lang, src, &["fzz"]);
        }
    }

    /// A hole and the strings in it, even a string with holes of its own,
    /// hold their names, and so does the text around them.
    #[test]
    fn nested_holes_and_their_text_are_held() {
        for (lang, src) in [
            (
                Lang::JavaScript,
                "s = `${ {k: inner}.k } text ${`text ${deep()}`} text`; after();\n",
            ),
            (
                Lang::Ruby,
                "s = \"#{ {k: inner}[:k] } text #{\"text #{deep}\"} text\"; after\n",
            ),
            (
                Lang::Python,
                "s = f\"{ {'k': inner}['k'] } text {f'text {deep()}'} text\"; after()\n",
            ),
            (
                Lang::Swift,
                "let s = \"\\((inner)) text \\(\"text \\(deep())\") text\"; after()\n",
            ),
            (
                Lang::Bash,
                "s=\"$( (inner) ) text $(echo \"text $(deep)\") text\"; after\n",
            ),
        ] {
            assert_holds_each(lang, src, &["inner", "deep", "after", "text"]);
        }
    }

    /// A hole whose code holds a comment marker (a JavaScript regex's `//`,
    /// a shell's `#` and `/*`, Python's floor division) holds its names, and
    /// so does the text after it.
    #[test]
    fn a_comment_marker_in_a_hole_hides_no_name() {
        for (lang, src) in [
            (Lang::Python, "s = f\"{a // inner} text\"; after()\n"),
            (
                Lang::JavaScript,
                "s = `${p.replace(/\\/\\//g, inner)} text`; after()\n",
            ),
            (
                Lang::Bash,
                "s=\"$(inner ${p##*/}) $(dirname ${p%/*}) text\"; after\n",
            ),
        ] {
            assert_holds_each(lang, src, &["inner", "after", "text"]);
        }
    }

    /// Each language's comment markers, and the bytes that are code where
    /// the language has no such comment (Python's floor division, Ruby's
    /// empty regex, Elixir's range step, a URL or a glob in a shell, a
    /// Makefile or a Dockerfile), hold their names and hide none after them.
    /// Every language has a case.
    #[test]
    fn every_languages_comment_markers_hold_their_names() {
        const SLASH: &str = "// hidden\n/* hidden */ kept\n";
        let cases = [
            (Lang::Rust, SLASH),
            (Lang::TypeScript, SLASH),
            (Lang::Tsx, SLASH),
            (Lang::JavaScript, SLASH),
            (Lang::Go, SLASH),
            (Lang::Java, SLASH),
            (Lang::Scala, SLASH),
            (Lang::C, SLASH),
            (Lang::Cpp, SLASH),
            (Lang::Swift, SLASH),
            (Lang::Kotlin, SLASH),
            (Lang::CSharp, SLASH),
            (Lang::Php, "<?php\n// hidden\n# hidden\n/* hidden */ kept\n"),
            (Lang::Python, "# hidden\nn = a // b; kept(n)\n"),
            (
                Lang::Ruby,
                "# hidden\ns.split(//).map { kept }\ns.sub(/\\/*$/, \"\")\nkept\n",
            ),
            (Lang::Elixir, "# hidden\nEnum.to_list(1..9//2) |> kept()\n"),
            (
                Lang::Bash,
                "# hidden\ncurl http://host/kept\nd=${p%/*}\nkept\n",
            ),
            (
                Lang::Make,
                "# hidden\nURL = http://host/kept\nclean:\n\trm -f build/*\n\tkept\n",
            ),
            (
                Lang::Dockerfile,
                "# hidden\nADD http://host/kept /app/\nCOPY src/* /app/\nRUN kept\n",
            ),
        ];
        for lang in Lang::ALL {
            assert!(
                cases.iter().any(|(case, _)| case == lang),
                "{lang:?} has no case"
            );
        }
        for (lang, src) in cases {
            assert_holds_each(lang, src, &["hidden", "kept"]);
        }
    }

    /// A regex literal holding a quote or a comment marker holds its names
    /// and hides none after it (#445), and so does a division.
    #[test]
    fn a_regex_literal_and_the_names_after_it_are_held() {
        const SLASH: &str = concat!(
            "s.replace(/\\/*$/, \"\"); kept();\n",
            "s.split(/[//]/); kept();\n",
            "x = /'/g; kept();\n",
            "if (!/\"/.test(s)) kept();\n",
            "return /`/; kept();\n",
            "t = `${s.replace(/'/g, \"\")}`; kept();\n",
            "n = a / 2; q = \"hidden\"; // hidden\n",
            "m = (n) / 3; q = 'hidden';\n",
            "m = x[0] / `${n}` / 4; q = \"hidden\";\n",
            "kept();\n",
        );
        for (lang, src) in [
            (Lang::JavaScript, SLASH),
            (Lang::TypeScript, SLASH),
            (Lang::Tsx, SLASH),
            (
                Lang::Ruby,
                concat!(
                    "s.gsub(/'/, \"\"); kept\n",
                    "s.gsub(%r{\"}, \"\"); kept\n",
                    "s =~ %r{a{2}'}; kept\n",
                    "if /\"/ =~ s then kept end\n",
                    "n = a / 2; q = \"hidden\" # hidden\n",
                    "kept\n",
                ),
            ),
            (
                Lang::Elixir,
                concat!(
                    "Regex.replace(~r/'/, s, \"\") |> kept()\n",
                    "~r{\"} |> kept()\n",
                    "~R<'> |> kept()\n",
                    "n = a / 2; q = \"hidden\" # hidden\n",
                    "kept()\n",
                ),
            ),
            (
                Lang::Swift,
                concat!(
                    "let r = /'/; kept()\n",
                    "let t = #/\"/#; kept()\n",
                    "let u = /\\/*$/; kept()\n",
                    "let n = a / 2; let q = \"hidden\" // hidden\n",
                    "kept()\n",
                ),
            ),
        ] {
            assert_holds_each(lang, src, &["hidden", "kept"]);
        }
    }

    /// A sigil holds its names and hides none after it, whatever its type
    /// and delimiter, and whatever quote, comment marker or escaped or
    /// nested delimiter its body holds (#459).
    #[test]
    fn a_sigil_and_the_names_after_it_are_held() {
        const PAIRS: [(&str, &str); 8] = [
            ("(", ")"),
            ("[", "]"),
            ("{", "}"),
            ("<", ">"),
            ("|", "|"),
            ("/", "/"),
            ("'", "'"),
            ("\"", "\""),
        ];
        let ruby = ["q", "Q", "w", "W", "i", "I", "s", "x", "r", ""];
        let elixir = ["s", "S", "w", "W", "c", "C", "r", "R", "HTML", "D2"];
        for (lang, marker, types, nests) in [
            (Lang::Ruby, "%", &ruby[..], true),
            (Lang::Elixir, "~", &elixir[..], false),
        ] {
            for ty in types {
                for (open, close) in PAIRS {
                    let nested = if nests && open != close {
                        format!("{open}text{close}")
                    } else {
                        format!("\\{close}")
                    };
                    // The language escapes a delimiter in the body.
                    let escaped = |text: &str| text.replace(close, &format!("\\{close}"));
                    let (apostrophe, double, comment) =
                        (escaped("'"), escaped("\""), escaped("/*"));
                    let src = format!(
                        "x = {marker}{ty}{open}text {apostrophe} {double} {comment} # {nested} text{close}; kept\n"
                    );
                    assert_holds_each(lang, &src, &["text", "kept"]);
                }
            }
        }
    }

    /// A sigil that interpolates, one written as a heredoc, and the forms a
    /// sigil's marker takes as an operator (Ruby's remainder, Elixir's
    /// `~~~`) hold their names and hide none after them.
    #[test]
    fn every_form_of_a_sigil_holds_its_names() {
        for (lang, src) in [
            (Lang::Ruby, "x = %W[text #{code(y)} text]; kept\n"),
            (Lang::Ruby, "x = %(text #{ {k: code}[:k] } (text)); kept\n"),
            (Lang::Elixir, "x = ~s(text #{code(y)} text) |> kept()\n"),
            (
                Lang::Elixir,
                "x = ~s\"\"\"\ntext ' #{code(y)}\n\"\"\"\nkept(~S'''\ntext \" '' text\n''')\n",
            ),
            (Lang::Elixir, "x = ~s(text ( text) |> code(kept)\n"),
            (Lang::Ruby, "n = a % b; q = \"text\"; code(kept)\n"),
            (Lang::Ruby, "def code(x)\n  %w(text don't)\nend\nkept\n"),
            (Lang::Ruby, "s = \"%d\" %(kept); q = 'text'; code\n"),
            (Lang::Ruby, "m = (n) %[kept].size; q = \"text\"; code\n"),
            (Lang::Elixir, "m = ~~~n; q = \"text\" |> code(kept)\n"),
        ] {
            assert_holds_each(lang, src, &["code", "kept", "text"]);
        }
    }

    /// Text that only looks like a hole (an escaped opener, a doubled brace
    /// in a format string, a string the language does not interpolate)
    /// holds its names and hides none after it.
    #[test]
    fn text_that_only_looks_like_a_hole_holds_its_names() {
        for (lang, src) in [
            (Lang::JavaScript, "s = `\\${text}`; after();\n"),
            (Lang::Ruby, "s = \"\\#{text}\" + 'it#{text}'; after\n"),
            (Lang::Kotlin, "val s = \"\\${text}\"; after()\n"),
            (Lang::Swift, "let s = \"\\\\(text)\"; after()\n"),
            (
                Lang::Python,
                "s = f\"{{text}}\" + \"{\" + r'{' + '{'; after()\n",
            ),
            (Lang::Python, "if\"{\" in s: after()\n"),
            (
                Lang::CSharp,
                "var s = $\"{{text}}\" + \"{\" + @\"{\"; after();\n",
            ),
            (Lang::Scala, "val s = \"${\" + \"$\"; after()\n"),
            (Lang::Go, "s := `${text}`; after()\n"),
            (Lang::Rust, "let s = format!(\"{text}\"); after();\n"),
            (Lang::Bash, "s='$(text)'; after\n"),
            (Lang::Bash, "s=\"${text##*/} ${text%/*}\"; after\n"),
            (Lang::Php, "$s = \"${text}\"; after();\n"),
            (Lang::Php, "$s = '{$text}'; after();\n"),
        ] {
            assert_holds_each(lang, src, &["text", "after"]);
        }
    }

    #[test]
    fn test_build_filter_integration() {
        let content = "pub fn search(query: &str) -> Vec<Match> { find(query) }";
        let filter = build_filter(content, Some(Lang::Rust));

        assert!(filter.contains("search"));
        assert!(filter.contains("query"));
        assert!(filter.contains("Vec"));
        assert!(filter.contains("Match"));
        assert!(filter.contains("find"));
        assert!(!filter.contains("nonexistent_symbol_xyz"));
    }
}

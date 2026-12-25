//! The words several tools print: headers, counts and their nouns, line
//! ranges, paths under a scope, and what a walk skipped.

use std::fmt::{Display, Write};
use std::path::{Path, PathBuf};

use crate::types::{Skip, Skipped, ViewMode, estimate_tokens};
use tilth_core::program::shown;
use tilth_core::{LineRange, Unit, UnreadSide};

/// The noun that follows a count of `n`: `one` when `n` is exactly 1 and
/// `many` otherwise, as in "0 lines", "1 line", "2 lines". In "3 of 5 lines"
/// or "4→1 line" the noun agrees with the last count.
pub(crate) fn noun<'a, N: Copy + PartialEq + From<u8>>(
    n: N,
    one: &'a str,
    many: &'a str,
) -> &'a str {
    if n == N::from(1) { one } else { many }
}

/// What a list of `total` items cut to its first `limit` leaves out:
/// "and 3 more", or `None` when nothing was cut. Every cut list ends with it,
/// so a reader never takes a shortened list for the whole.
pub(crate) fn and_more(total: usize, limit: usize) -> Option<String> {
    (total > limit).then(|| format!("and {} more", total - limit))
}

/// `n` as a count, one that is a lower bound where `is_partial`.
pub(crate) fn lower_bound(n: usize, is_partial: bool) -> String {
    if is_partial {
        format!("at least {n}")
    } else {
        n.to_string()
    }
}

/// What follows a name that is called `n` times: ` ×3`, and nothing after one
/// that is called once.
pub(crate) fn times(n: usize) -> String {
    if n > 1 {
        format!(" ×{n}")
    } else {
        String::new()
    }
}

/// What marks a row that is there because of its name alone.
pub(crate) const BY_NAME: &str = "(by name)";

/// The line after a list that counts the `more` left out of it because only
/// their name ties them to what it lists.
pub(crate) fn more_by_name(more: usize) -> Option<String> {
    (more > 0).then(|| format!("... and {more} more by name only"))
}

/// The note under a heading whose rows, or some of them, are there by name:
/// `what` is not known of them.
pub(crate) fn by_name_note(what: &str) -> String {
    format!("> By name: {what}, so it may be another definition of the name.")
}

/// [`by_name_note`] for a list of the calls of `name`.
pub(crate) fn calls_by_name_note(name: &str) -> String {
    by_name_note(&format!(
        "what a call of `{name}` is called on is not checked"
    ))
}

/// The sentence that counts the `calls` of `names` a list of callers leaves out
/// because an import rules them out.
pub(crate) fn elsewhere_note<'a>(
    calls: usize,
    names: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    let (reach, call) = match calls {
        0 => return None,
        1 => ("the imports of its file lead it", "call"),
        _ => ("the imports of their files lead them", "calls"),
    };
    let names = names_phrase(names);
    Some(format!(
        "{calls} {call} of {names} left out: {reach} to another definition of the name."
    ))
}

/// The first `limit` of `items`, joined with ", ", then [`and_more`] when
/// the list was cut: "a, b, c, and 4 more".
pub(crate) fn capped_list(
    items: impl ExactSizeIterator<Item = impl Display>,
    limit: usize,
) -> String {
    let total = items.len();
    let mut parts: Vec<String> = items.take(limit).map(|item| item.to_string()).collect();
    parts.extend(and_more(total, limit));
    parts.join(", ")
}

/// `names`, sorted, as a phrase in backticks: "`a`", "`a` or `b`",
/// "`a`, `b` or `c`", and past three, "`a`, `b`, `c` or 2 other names".
pub(crate) fn names_phrase<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    const SHOWN: usize = 3;
    let mut names: Vec<&str> = names.into_iter().collect();
    names.sort_unstable();
    names.dedup();
    let mut quoted: Vec<String> = names.iter().take(SHOWN).map(|n| format!("`{n}`")).collect();
    let last = match names.len().saturating_sub(SHOWN) {
        0 => quoted.pop(),
        1 => Some("1 other name".to_string()),
        others => Some(format!("{others} other names")),
    };
    match last {
        Some(last) if quoted.is_empty() => last,
        Some(last) => format!("{} or {last}", quoted.join(", ")),
        None => String::new(),
    }
}

/// How many files a note names before it counts the rest.
pub(crate) const FILES_SHOWN: usize = 5;

/// The sentence that names the files a walk skipped for the reason `why`
/// although they contain `held`, relative to `scope`: "1 file over 500 KB
/// contains `run` and was not searched: big.rs". `None` when there are none.
/// Each caller sets the sentence in its own output.
pub(crate) fn skipped_files_note(
    why: Skip,
    skipped: &[PathBuf],
    held: &str,
    scope: &Path,
) -> Option<String> {
    let count = skipped.len();
    if count == 0 {
        return None;
    }
    let file = noun(count, "file", "files");
    let kind = match why {
        Skip::TooLarge => format!(
            "{file} over {}",
            tilth_core::program::source::max_file_size_label()
        ),
        Skip::Minified => format!("minified {file}"),
    };
    Some(format!(
        "{count} {kind} {} {held} and {} not searched: {}",
        noun(count, "contains", "contain"),
        noun(count, "was", "were"),
        capped_list(skipped.iter().map(|p| rel(p, scope)), FILES_SHOWN),
    ))
}

/// The sentence that names the sides of merge conflicts a parse left out,
/// by their `places`, although they hold `what`: "1 side of a merge conflict
/// holds a definition of `run` and was not read: a.rs:7-8". `None` when there
/// are none.
pub(crate) fn unread_sides_note(
    places: impl ExactSizeIterator<Item = String>,
    what: &str,
) -> Option<String> {
    let count = places.len();
    (count > 0).then(|| {
        format!(
            "{count} {} {what} and {} not read: {}",
            noun(
                count,
                "side of a merge conflict holds",
                "sides of merge conflicts hold"
            ),
            noun(count, "was", "were"),
            capped_list(places, FILES_SHOWN),
        )
    })
}

/// [`unread_sides_note`] for sides that define the names they are listed for,
/// their files relative to `scope`.
pub(crate) fn unread_definitions_note(sides: &[UnreadSide], scope: &Path) -> Option<String> {
    unread_names_note("a definition", sides, scope)
}

fn unread_names_note(what: &str, sides: &[UnreadSide], scope: &Path) -> Option<String> {
    let names = names_phrase(sides.iter().map(|side| side.name.as_str()));
    let mut places: Vec<_> = sides.iter().map(|side| (&side.path, side.lines)).collect();
    places.dedup();
    let places = places
        .into_iter()
        .map(|(path, lines)| format!("{}:{}", rel(path, scope), span(lines)));
    unread_sides_note(places, &format!("{what} of {names}"))
}

/// A sentence for each reason a search for the calls of `names` did not read
/// what `skipped` holds, relative to `scope`.
pub(crate) fn unread_calls_notes<'a>(
    skipped: &Skipped,
    names: impl IntoIterator<Item = &'a str>,
    scope: &Path,
) -> impl Iterator<Item = String> {
    let files = &skipped.too_large;
    let files = skipped_files_note(Skip::TooLarge, files, &names_phrase(names), scope);
    let sides = unread_names_note("a call", &skipped.unread_sides, scope);
    files.into_iter().chain(sides)
}

/// The first and last of `lines`, as in `7-8`, or the one line there is.
pub(crate) fn span(lines: LineRange) -> String {
    if lines.count() == 1 {
        lines.first().to_string()
    } else {
        format!("{}-{}", lines.first(), lines.last())
    }
}

/// `ranges` as the argument of a read that shows them, at either door.
pub(crate) fn section(ranges: &[LineRange]) -> String {
    let ranges: Vec<String> = ranges.iter().map(|&lines| span(lines)).collect();
    argument("section", "sections", &ranges)
}

/// `values` as the argument that takes them: `one` for a single value, `many`
/// for a list. A quote in one is escaped, so that it can be copied into a call.
pub(crate) fn argument(one: &str, many: &str, values: &[String]) -> String {
    let values: Vec<String> = values.iter().map(|v| v.replace('"', "\\\"")).collect();
    match &values[..] {
        [value] => format!("{one} \"{value}\""),
        values => format!("{many} [\"{}\"]", values.join("\", \"")),
    }
}

/// A sentence for each reason `skipped` has something for.
pub(crate) fn skipped_notes(skipped: &Skipped, held: &str, scope: &Path) -> Vec<String> {
    [
        skipped_files_note(Skip::TooLarge, &skipped.too_large, held, scope),
        skipped_files_note(Skip::Minified, &skipped.minified, held, scope),
        unread_definitions_note(&skipped.unread_sides, scope),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Build the standard header line:
/// `# path/to/file.ts (N lines, ~X.Xk tokens) [mode]`
pub fn file_header(path: &Path, byte_len: u64, line_count: u32, mode: ViewMode) -> String {
    format!(
        "# {} ({line_count} {}, {}) [{mode}]",
        shown::path(path),
        noun(line_count, "line", "lines"),
        token_estimate(byte_len)
    )
}

/// Build the header of a section read, which names the lines it shows and
/// the file's length: `# path (lines 40-89 of 940, ~X tokens) [section]`,
/// or `(3 sections of 940 lines, ...)` for several ranges, whose own
/// delimiters name their lines. `byte_len` is the bytes `ranges` show, and
/// `file_lines` the file's count.
pub fn section_header(
    path: &Path,
    byte_len: u64,
    ranges: &[LineRange],
    file_lines: usize,
) -> String {
    let lines = match ranges {
        [lines] => format!(
            "{} {} of {file_lines}",
            noun(lines.count(), "line", "lines"),
            span(*lines)
        ),
        _ => format!(
            "{} sections of {file_lines} {}",
            ranges.len(),
            noun(file_lines, "line", "lines")
        ),
    };
    format!(
        "# {} ({lines}, {}) [{}]",
        shown::path(path),
        token_estimate(byte_len),
        ViewMode::Section
    )
}

/// `~X tokens` for `byte_len` bytes, `X` as [`rounded`] writes it.
fn token_estimate(byte_len: u64) -> String {
    let tokens = estimate_tokens(byte_len);
    format!("{} {}", rounded(tokens), noun(tokens, "token", "tokens"))
}

/// `~743`, or from a thousand tokens up `~1.2k`.
pub(crate) fn rounded(tokens: u64) -> String {
    if tokens >= 1000 {
        format!("~{}.{}k", tokens / 1000, (tokens % 1000) / 100)
    } else {
        format!("~{tokens}")
    }
}

/// Build header for binary files: `# path (binary, size, mime) [skipped]`
pub fn binary_header(path: &Path, byte_len: u64, mime: &str) -> String {
    let summary = binary_summary(byte_len, mime);
    format!("# {} ({summary}) [skipped]", shown::path(path))
}

/// The `binary, <size>, <mime>` fragment shared by read headers and glob previews.
pub(crate) fn binary_summary(byte_len: u64, mime: &str) -> String {
    let size_str = format_size(byte_len);
    format!("binary, {size_str}, {mime}")
}

/// Guess MIME type from extension for binary file headers.
pub(crate) fn mime_from_ext(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()) {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("pdf") => "application/pdf",
        Some("zip") => "application/zip",
        Some("gz" | "tgz") => "application/gzip",
        Some("tar") => "application/x-tar",
        Some("wasm") => "application/wasm",
        Some("woff" | "woff2") => "font/woff2",
        Some("ttf" | "otf") => "font/ttf",
        Some("mp3") => "audio/mpeg",
        Some("mp4") => "video/mp4",
        _ => "application/octet-stream",
    }
}

/// Build header for search results. `by_qualified_text` says the usages are
/// the lines that spell a qualified query (`Engine::run`); the line under the
/// usage count then says that calls through a receiver are not among them,
/// and that callers, which matches them by the bare name, finds them.
pub fn search_header(
    query: &str,
    scope: &Path,
    shown: usize,
    total: usize,
    defs: usize,
    usages: usize,
    by_qualified_text: bool,
) -> String {
    // When the display cap bit, say so — a bare capped count reads as a
    // complete result and silently under-reports (the #51 bug).
    let matches = noun(total, "match", "matches");
    let count = if total > shown {
        format!("{shown} of {total} {matches}")
    } else {
        format!("{total} {matches}")
    };
    let parts = match (defs, usages) {
        (0, _) => count,
        (d, u) => format!(
            "{count} ({d} {}, {u} {})",
            noun(d, "definition", "definitions"),
            noun(u, "usage", "usages")
        ),
    };
    let header = format!("# Search: \"{query}\" in {} — {parts}", shown::path(scope));
    // Only a header with a definition states a usage count.
    if !by_qualified_text || defs == 0 {
        return header;
    }
    let name = tilth_core::program::scope::split_qualified(query).1;
    format!(
        "{header}\n> Usages match the text `{query}`, not calls through a receiver; \
         callers finds those by the name `{name}`."
    )
}

/// Human-readable file size. Integer math only — no floats.
fn format_size(bytes: u64) -> String {
    const MB: u64 = 1024 * 1024;
    const GB: u64 = 1024 * MB;
    match bytes {
        b if b < 1024 => format!("{b}B"),
        b if b < MB => format!("{}KB", b / 1024),
        b if b < GB => format!("{}.{}MB", b / MB, (b % MB) * 10 / MB),
        b => format!("{}.{}GB", b / GB, (b % GB) * 10 / GB),
    }
}

/// Compact token count for directory rollups, as in `12.3k` and `1.2M`.
/// The `tilth_list` tree and the codebase map both use it.
///
/// The k→M switchover triggers at `999_950` rather than `1_000_000` so values
/// that would round to `"1000.0k"` under `{:.1}` formatting roll cleanly into
/// the M tier (`"1.0M"`) instead of producing four-digit k labels.
pub(crate) fn fmt_tokens(n: u64) -> String {
    #[expect(
        clippy::cast_precision_loss,
        reason = "by design: display only, rounded to one decimal"
    )]
    let f = n as f64;
    if f >= 999_950.0 {
        format!("{:.1}M", f / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", f / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Prefix each line with its 1-indexed line number, right-aligned.
pub fn number_lines(content: &str, start: u32) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let last = (start as usize + lines.len()).max(1);
    let width = (last.ilog10() + 1) as usize;
    let mut out = String::with_capacity(content.len() + lines.len() * (width + 2));
    for (i, line) in lines.iter().enumerate() {
        let num = start as usize + i;
        let _ = writeln!(out, "{num:>width$}  {line}");
    }
    out
}

/// Path relative to scope for cleaner output, as [`shown::path`] prints it.
/// Falls back to full path.
pub(crate) fn rel(path: &Path, scope: &Path) -> String {
    shown::path(path.strip_prefix(scope).unwrap_or(path)).to_string()
}

/// `unit` relative to `scope`, as [`rel`] shows a path (see [`shown_unit`]).
pub(crate) fn rel_unit(unit: &Unit, scope: &Path) -> String {
    let path = unit.path();
    shown_unit(unit, path.strip_prefix(scope).unwrap_or(path))
}

/// `unit` shown at `path`, its path as the reader sees it: a file as the
/// path, and a package as the directory and a `/`, so it reads as no file.
/// A package at the empty path, the directory it is relative to, is `./`.
pub(crate) fn shown_unit(unit: &Unit, path: &Path) -> String {
    let path = shown::path(path).to_string();
    match unit {
        Unit::File(_) => path,
        Unit::Package(_) if path.is_empty() => "./".to_string(),
        Unit::Package(_) => format!("{path}/"),
    }
}

/// True if `query` appears in `text` as a whole identifier — flanked by
/// non-word characters (anything outside `[A-Za-z0-9_]`) or string ends.
pub(crate) fn contains_identifier(text: &str, query: &str) -> bool {
    if query.is_empty() {
        return false;
    }
    text.match_indices(query).any(|(abs, _)| {
        let bytes = text.as_bytes();
        let before_ok = abs == 0 || !is_word_byte(bytes[abs - 1]);
        let end_pos = abs + query.len();
        let after_ok = end_pos == bytes.len() || !is_word_byte(bytes[end_pos]);
        before_ok && after_ok
    })
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_capped_list_counts_only_what_it_cuts() {
        assert_eq!(capped_list(["a", "b", "c"].iter(), 2), "a, b, and 1 more");
        assert_eq!(capped_list(["a", "b"].iter(), 2), "a, b");
        assert_eq!(capped_list(["a"].iter(), 0), "and 1 more");
        assert_eq!(capped_list(std::iter::empty::<&str>(), 2), "");
    }

    /// The names a skipped file was checked for read as one phrase, and a
    /// long list ends in a count.
    #[test]
    fn names_read_as_one_phrase() {
        assert_eq!(names_phrase([]), "");
        assert_eq!(names_phrase(["a"]), "`a`");
        assert_eq!(names_phrase(["b", "a", "b"]), "`a` or `b`");
        assert_eq!(names_phrase(["c", "a", "b"]), "`a`, `b` or `c`");
        assert_eq!(
            names_phrase(["a", "b", "c", "d"]),
            "`a`, `b`, `c` or 1 other name"
        );
        assert_eq!(
            names_phrase(["a", "b", "c", "d", "e"]),
            "`a`, `b`, `c` or 2 other names"
        );
    }

    #[test]
    fn an_argument_escapes_a_quote_in_its_value() {
        let one = argument("path", "paths", &["a \"b\".md".to_owned()]);
        assert_eq!(one, r#"path "a \"b\".md""#);
        let two = argument("path", "paths", &["a\"".to_owned(), "b".to_owned()]);
        assert_eq!(two, r#"paths ["a\"", "b"]"#);
    }

    #[test]
    fn counts_of_one_take_the_singular() {
        let header = file_header(Path::new("a.rs"), 2, 1, ViewMode::Full);
        assert_eq!(header, "# a.rs (1 line, ~1 token) [full]");
        let header = file_header(Path::new("a.rs"), 0, 0, ViewMode::Full);
        assert_eq!(header, "# a.rs (0 lines, ~0 tokens) [full]");

        let search = search_header("q", Path::new("src"), 1, 1, 1, 0, false);
        assert_eq!(
            search,
            "# Search: \"q\" in src — 1 match (1 definition, 0 usages)"
        );
    }

    #[test]
    fn fmt_tokens_thresholds() {
        assert_eq!(fmt_tokens(0), "0");
        assert_eq!(fmt_tokens(999), "999");
        assert_eq!(fmt_tokens(1_000), "1.0k");
        assert_eq!(fmt_tokens(12_345), "12.3k");
        assert_eq!(fmt_tokens(1_000_000), "1.0M");
        assert_eq!(fmt_tokens(2_500_000), "2.5M");
    }

    /// Boundary: values that would round to "1000.0k" under `{:.1}`
    /// formatting must roll over to the M tier instead of producing a
    /// four-digit k label.
    #[test]
    fn fmt_tokens_rolls_over_at_999_950() {
        // Just below the rollover boundary — still formats as k.
        assert_eq!(fmt_tokens(999_949), "999.9k");
        // At and above the boundary — formats as M, not "1000.0k".
        assert_eq!(fmt_tokens(999_950), "1.0M");
        assert_eq!(fmt_tokens(999_999), "1.0M");
        assert_eq!(fmt_tokens(1_499_999), "1.5M");
    }

    #[test]
    fn format_size_covers_every_tier() {
        assert_eq!(format_size(512), "512B");
        assert_eq!(format_size(8 * 1024), "8KB");
        assert_eq!(format_size(3 * 1024 * 1024 + 512 * 1024), "3.5MB");
        // Just under a GB stays in the MB tier…
        assert_eq!(format_size(1024 * 1024 * 1024 - 1), "1023.9MB");
        // …and from 1GB up the GB tier takes over: 8GB is not "8192.0MB".
        assert_eq!(format_size(1024 * 1024 * 1024), "1.0GB");
        assert_eq!(format_size(3 * 1024 * 1024 * 1024 / 2), "1.5GB");
        assert_eq!(format_size(8 * 1024 * 1024 * 1024), "8.0GB");
    }

    #[test]
    fn search_header_qualifies_only_a_capped_count() {
        let scope = Path::new("src");
        // Nothing hidden — the bare total, exactly as before.
        assert_eq!(
            search_header("handleAuth", scope, 6, 6, 2, 4, false),
            "# Search: \"handleAuth\" in src — 6 matches (2 definitions, 4 usages)"
        );
        // Capped — the shown count is qualified by the real total, and the
        // definition/usage breakdown still describes the whole result set.
        assert_eq!(
            search_header("handleAuth", scope, 10, 42, 2, 40, false),
            "# Search: \"handleAuth\" in src — 10 of 42 matches (2 definitions, 40 usages)"
        );
        // Content/regex results report no definitions — count only.
        assert_eq!(
            search_header("needle", scope, 10, 15, 0, 15, false),
            "# Search: \"needle\" in src — 10 of 15 matches"
        );
    }
}

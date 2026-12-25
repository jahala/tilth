//! The order of a search's hits: definitions in code first, then each hit
//! by what its text, its file and its place say of it.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use crate::folders::Holds;
use crate::types::{Hit, HitKind};
use tilth_core::program::spec::words;
use tilth_core::program::table::spec;
use tilth_core::{FileType, detect_file_type, is_test_file};

/// What a file is by its path below a search's scope. The order is the one a
/// search lists the definitions of a name in: the tests come last.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Place {
    in_tests: bool,
    holds: Holds,
}

impl Place {
    fn of(path: &Path, scope: &Path) -> Self {
        let below = below(scope, path);
        let folders = below.parent().into_iter().flatten();
        // A search ranks tooling as the project's code, which it is.
        let by_folder = folders
            .filter_map(Holds::below)
            .filter(|holds| *holds != Holds::Tooling);
        let is_prose = below.extension().is_some_and(|ext| {
            ["md", "mdx", "rst", "txt"]
                .iter()
                .any(|prose| ext == *prose)
        });
        // `schema.generated.ts`, `monster_generated.h`.
        let name = below.file_name().unwrap_or_default().as_encoded_bytes();
        let is_generated = name
            .split(|&byte| byte == b'.')
            .any(|part| part == b"generated" || part.ends_with(b"_generated"));

        let holds = by_folder
            .chain(is_prose.then_some(Holds::Docs))
            .chain(is_generated.then_some(Holds::Generated))
            .max();
        Self {
            in_tests: is_test_file(path, scope),
            holds: holds.unwrap_or(Holds::Code),
        }
    }

    /// What a hit in the file loses. A query that asks for tests takes
    /// nothing from them.
    fn penalty(self, tests_wanted: bool) -> i32 {
        let test = if self.in_tests && !tests_wanted {
            120
        } else {
            0
        };
        let holds = match self.holds {
            Holds::Code | Holds::Tooling => 0,
            Holds::Example => 90,
            Holds::Generated => 150,
            Holds::Vendored => 200,
            Holds::Docs => 250,
        };
        test + holds
    }
}

/// What a search lists first, whatever the scores: a body in a test or an
/// example outranks by its weight what the code only declares, and enough
/// headings would fill the cap on matches.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Stratum {
    Definition(Place),
    Heading,
    Usage,
}

impl Stratum {
    fn of(m: &Hit, place: Place) -> Self {
        match m.kind {
            HitKind::Definition { .. } | HitKind::Impl { .. } => Self::Definition(place),
            HitKind::Heading { .. } => Self::Heading,
            HitKind::Usage => Self::Usage,
        }
    }
}

/// Sort matches by [`Stratum`], then by score (highest first), ties by path
/// then line. Each match is scored once. Deterministic: same inputs, same
/// order. The order is total, so a match among the first `k` of a search is
/// among the first `k` of its own file. `now` is the clock the recency boost
/// reads; a search passes one value to every call so that its per-file bound
/// and its final sort rank by the same scores. When `context` is provided,
/// matches near the context file are boosted.
pub fn sort(
    matches: &mut Vec<Hit>,
    query: &str,
    scope: &Path,
    context: Option<&Path>,
    now: SystemTime,
) {
    // Pre-compute context's package root once (same for entire batch)
    let ctx_parent = context.and_then(|c| c.parent());
    let ctx_pkg_root = context
        .and_then(tilth_core::program::lang::package_root)
        .map(std::path::Path::to_path_buf);

    let tests_wanted = asks_for_tests(query);

    // Cache package roots for match paths — avoids repeated stat walks
    let mut pkg_cache: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();

    let mut scored: Vec<((Stratum, Reverse<i32>), Hit)> = std::mem::take(matches)
        .into_iter()
        .map(|m| {
            let place = Place::of(&m.path, scope);
            let s = score(
                &m,
                query,
                scope,
                ctx_parent,
                ctx_pkg_root.as_ref(),
                &mut pkg_cache,
                now,
            ) - place.penalty(tests_wanted);
            ((Stratum::of(&m, place), Reverse(s)), m)
        })
        .collect();
    // Stable, so matches equal on every key keep their input order.
    scored.sort_by(|(ka, a), (kb, b)| {
        ka.cmp(kb)
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.line.cmp(&b.line))
    });
    matches.extend(scored.into_iter().map(|(_, m)| m));
}

/// Keep the `k` highest-ranked matches and drop the rest: exactly the first
/// `k` a full `sort` of the same matches would give.
pub(crate) fn retain_top_k(
    matches: &mut Vec<Hit>,
    query: &str,
    scope: &Path,
    context: Option<&Path>,
    now: SystemTime,
    k: usize,
) {
    if matches.len() <= k {
        return;
    }
    sort(matches, query, scope, context, now);
    matches.truncate(k);
}

/// Ranking function, but for what a hit loses by its [`Place`]. Each match gets
/// a score — no floating point, no randomness. All boosts are positive (added),
/// all penalties are positive (subtracted).
fn score(
    m: &Hit,
    query: &str,
    scope: &Path,
    ctx_parent: Option<&Path>,
    ctx_pkg_root: Option<&PathBuf>,
    pkg_cache: &mut HashMap<PathBuf, Option<PathBuf>>,
    now: SystemTime,
) -> i32 {
    let mut s = 0i32;
    let path = below(scope, &m.path);

    s += i32::from(m.weight()) * 10;
    s += definition_name_boost(m, query);
    if m.exact {
        s += 500;
    }

    s += query_intent_boost(m, query);
    s += multi_word_boost(m, path, query);
    s += scope_proximity(path) as i32;
    s += recency(m.mtime, now) as i32;

    if m.file_lines > 0 && m.file_lines < 200 {
        s += 50;
    }

    // Context-aware boosts
    if ctx_parent.is_some() || ctx_pkg_root.is_some() {
        s += context_proximity(&m.path, scope, ctx_parent, ctx_pkg_root, pkg_cache);
    }

    s += basename_boost(path, query);
    s += exported_api_boost(m);
    s -= incidental_text_penalty(m, query);

    s
}

/// The part of `path` that says what its file is. The folders above `scope`
/// say where the project is checked out, so of a path outside it only the
/// file name counts, as in [`is_test_file`].
fn below<'a>(scope: &Path, path: &'a Path) -> &'a Path {
    path.strip_prefix(scope)
        .unwrap_or_else(|_| path.file_name().map_or(path, Path::new))
}

/// Boost matches whose file stem matches the query.
fn basename_boost(path: &Path, query: &str) -> i32 {
    if query.is_empty() {
        return 0;
    }

    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return 0;
    };
    let stem_lower = stem.to_ascii_lowercase();
    let query_lower = query.to_ascii_lowercase();

    if stem_lower == query_lower {
        return 500;
    }
    if stem_lower.starts_with(&query_lower)
        && stem_lower
            .as_bytes()
            .get(query_lower.len())
            .is_some_and(|&b| b == b'_' || b == b'.' || b == b'-')
    {
        return 350;
    }
    if stem_lower.ends_with(&query_lower) {
        return 250;
    }
    if stem_lower.contains(&query_lower) {
        return 180;
    }

    let parent_name = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if parent_name.eq_ignore_ascii_case(query) {
        return 200;
    }

    0
}

/// 0-200, closer to scope root = higher.
fn scope_proximity(path: &Path) -> u32 {
    let depth = path.components().count();
    200u32.saturating_sub(depth as u32 * 20)
}

/// Context-aware proximity boost with cached package roots.
fn context_proximity(
    match_path: &Path,
    scope: &Path,
    ctx_parent: Option<&Path>,
    ctx_pkg_root: Option<&PathBuf>,
    pkg_cache: &mut HashMap<PathBuf, Option<PathBuf>>,
) -> i32 {
    let mut score = 0;

    // Same directory as context file
    if let Some(cp) = ctx_parent {
        let match_parent = match_path.parent().unwrap_or(match_path);
        if match_parent == cp {
            score += 100;
        } else if shared_prefix_depth(below(scope, cp), below(scope, match_parent)) >= 2 {
            score += 40;
        }
    }

    // Same package root (cached)
    if let Some(cp_root) = ctx_pkg_root {
        let match_dir = match match_path.parent() {
            Some(d) => d.to_path_buf(),
            None => return score,
        };
        let match_root = pkg_cache.entry(match_dir).or_insert_with_key(|dir| {
            tilth_core::program::lang::package_root(dir).map(std::path::Path::to_path_buf)
        });
        if let Some(mr) = match_root
            && mr == cp_root
        {
            score += 75;
        }
    }

    score
}

fn definition_name_boost(m: &Hit, query: &str) -> i32 {
    let Some(name) = m.name() else {
        return 0;
    };

    let query_lower = query.to_ascii_lowercase();
    let name_lower = name.to_ascii_lowercase();

    if name == query {
        220
    } else if name_lower == query_lower {
        180
    } else if matches!(&m.kind, HitKind::Impl { target, .. } if target == query) {
        120
    } else if name_lower.starts_with(&query_lower) {
        80
    } else if name_lower.contains(&query_lower) {
        40
    } else {
        0
    }
}

fn query_intent_boost(m: &Hit, query: &str) -> i32 {
    if query.is_empty() {
        return 0;
    }

    let looks_type = query.chars().next().is_some_and(char::is_uppercase);
    let looks_fn = query.chars().next().is_some_and(char::is_lowercase);
    let text = m.text.trim_start();

    if looks_type
        && (text.starts_with("struct ")
            || text.starts_with("pub struct ")
            || text.starts_with("enum ")
            || text.starts_with("pub enum ")
            || text.starts_with("trait ")
            || text.starts_with("pub trait ")
            || text.starts_with("interface ")
            || text.starts_with("export interface ")
            || text.starts_with("type ")
            || text.starts_with("export type ")
            || text.starts_with("class ")
            || text.starts_with("export class ")
            || text.starts_with("impl "))
    {
        return 90;
    }

    if looks_fn
        && (text.starts_with("fn ")
            || text.starts_with("pub fn ")
            || text.starts_with("pub(crate) fn ")
            || text.starts_with("async fn ")
            || text.starts_with("pub async fn ")
            || text.starts_with("function ")
            || text.starts_with("export function ")
            || text.starts_with("export default function ")
            || text.starts_with("export async function "))
    {
        return 70;
    }

    0
}

fn exported_api_boost(m: &Hit) -> i32 {
    let text = m.text.trim_start();

    if text.starts_with("export default ") {
        90
    } else if text.starts_with("export ") {
        75
    } else if text.starts_with("pub ") {
        60
    } else {
        0
    }
}

/// Penalize matches that appear only in comments (not code).
fn incidental_text_penalty(m: &Hit, query: &str) -> i32 {
    if m.is_definition() {
        return 0;
    }

    let text = m.text.trim();
    let q_lower = query.to_ascii_lowercase();
    let opener = line_comment(&m.path);

    // Exempt /// doc comments — they're often the most useful context for a symbol.
    let is_comment = (text.starts_with(opener) && !text.starts_with("///"))
        || text.starts_with("/*")
        || text.starts_with("<!--");
    if is_comment {
        return 150;
    }
    // After code, a `#` is as often part of it: a shell's `$#`, Ruby's `"#{name}"`.
    if opener != "//" {
        return 0;
    }

    // Check if query only appears in a trailing comment (after //)
    // Skip false positives: :// is a URL scheme separator, not a comment
    // Skip // at start of line — that's a full-line comment, not trailing
    let t_lower = text.to_ascii_lowercase();
    if let Some(slash_pos) = t_lower.find("//") {
        let is_url = slash_pos > 0 && t_lower.as_bytes()[slash_pos - 1] == b':';
        if slash_pos > 0
            && !is_url
            && t_lower[slash_pos..].contains(&q_lower)
            && !t_lower[..slash_pos].contains(&q_lower)
        {
            return 100;
        }
    }

    0
}

/// What opens a comment to the end of its line in the file at `path`: what its
/// language says, and in a file of no language what its ending does.
fn line_comment(path: &Path) -> &'static str {
    if let FileType::Code(lang) = detect_file_type(path) {
        return spec(lang).line_comment;
    }
    let ending = path.extension().and_then(|ending| ending.to_str());
    match ending {
        Some("yaml" | "yml" | "toml" | "zsh" | "pl" | "r" | "R") => "#",
        _ => "//",
    }
}

fn multi_word_boost(m: &Hit, path: &Path, query: &str) -> i32 {
    if !query.contains(' ') {
        return 0;
    }

    let words: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    if words.len() < 2 {
        return 0;
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "by design: ranks by the words of a path, printing nothing"
    )]
    let path_lower = path.to_string_lossy().to_ascii_lowercase();
    let text_lower = m.text.to_ascii_lowercase();
    let haystack = format!("{path_lower} {text_lower}");

    // Whole-word matching: split haystack on non-alphanumeric boundaries so
    // short words like "in" or "to" don't match unrelated substrings.
    let haystack_words: Vec<&str> = haystack
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|w| !w.is_empty())
        .collect();
    let matched = words
        .iter()
        .filter(|w| haystack_words.contains(&w.as_str()))
        .count();

    if matched == words.len() {
        300
    } else if matched >= words.len() - 1 {
        120
    } else {
        0
    }
}

/// Whether a query asks for tests: a word of it is about tests (`test_parse`,
/// `testing`, `UserSpec`), or it is the text of a case (`should close`).
fn asks_for_tests(query: &str) -> bool {
    words(query)
        .map(str::to_ascii_lowercase)
        .any(|word| word.starts_with("test") || word == "spec" || word == "specs")
        || query.to_ascii_lowercase().starts_with("should ")
}

fn shared_prefix_depth(a: &Path, b: &Path) -> usize {
    a.components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .zip(b.components().filter(|c| matches!(c, Component::Normal(_))))
        .take_while(|(l, r)| l == r)
        .count()
}
/// 0-100, newer = higher. Files modified within the last hour get max score.
fn recency(mtime: SystemTime, now: SystemTime) -> u32 {
    let age = now.duration_since(mtime).unwrap_or_default().as_secs();

    match age {
        0..=3_600 => 100,          // last hour
        3_601..=86_400 => 80,      // last day
        86_401..=604_800 => 50,    // last week
        604_801..=2_592_000 => 20, // last month
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::{Holds, Place, asks_for_tests, retain_top_k, sort};
    use crate::folders;
    use crate::types::{Hit, HitKind};
    use std::collections::HashMap;
    use std::path::Path;
    use std::path::PathBuf;
    use std::time::SystemTime;
    use tilth_core::program::walk::walk_builder;
    use tilth_core::{LineRange, Walk, WalkConfig};

    /// A definition of `name` at weight 80, or a usage when it is `None`.
    fn make_match(path: &str, text: &str, name: Option<&str>) -> Hit {
        let kind = name.map_or(HitKind::Usage, |name| HitKind::Definition {
            name: name.to_string(),
            range: LineRange::one(1),
            weight: 80,
        });
        Hit::new(Path::new(path), 1, text, true, 40, SystemTime::now(), kind)
    }

    #[test]
    fn prefers_exact_definition_name_over_usage() {
        let scope = PathBuf::from("/repo/src");
        let mut matches = vec![
            make_match("/repo/src/auth.rs", "handleAuth(user)", None),
            make_match(
                "/repo/src/auth.rs",
                "pub fn handleAuth(req: Request) -> Response {",
                Some("handleAuth"),
            ),
        ];

        sort(&mut matches, "handleAuth", &scope, None, SystemTime::now());

        assert_eq!(matches[0].name(), Some("handleAuth"));
    }

    #[test]
    fn prefers_non_test_match_for_non_test_query() {
        let scope = PathBuf::from("/repo/src");
        let mut matches = vec![
            make_match(
                "/repo/src/__tests__/auth.test.ts",
                "export function handleAuth() {",
                Some("handleAuth"),
            ),
            make_match(
                "/repo/src/auth.ts",
                "export function handleAuth() {",
                Some("handleAuth"),
            ),
        ];

        sort(&mut matches, "handleAuth", &scope, None, SystemTime::now());

        assert_eq!(matches[0].path, PathBuf::from("/repo/src/auth.ts"));
    }

    #[test]
    fn prefers_same_subtree_as_context() {
        let scope = PathBuf::from("/repo/src");
        let context = PathBuf::from("/repo/src/auth/controller.rs");
        let mut matches = vec![
            make_match(
                "/repo/src/payments/service.rs",
                "pub fn handleAuth() {",
                Some("handleAuth"),
            ),
            make_match(
                "/repo/src/auth/service.rs",
                "pub fn handleAuth() {",
                Some("handleAuth"),
            ),
        ];

        sort(
            &mut matches,
            "handleAuth",
            &scope,
            Some(&context),
            SystemTime::now(),
        );

        assert_eq!(matches[0].path, PathBuf::from("/repo/src/auth/service.rs"));
    }

    #[test]
    fn prefers_exported_api_over_local_definition() {
        let scope = PathBuf::from("/repo/src");
        let mut matches = vec![
            make_match(
                "/repo/src/internal/auth.ts",
                "function handleAuth() {",
                Some("handleAuth"),
            ),
            make_match(
                "/repo/src/public/auth.ts",
                "export function handleAuth() {",
                Some("handleAuth"),
            ),
        ];

        sort(&mut matches, "handleAuth", &scope, None, SystemTime::now());

        assert_eq!(matches[0].path, PathBuf::from("/repo/src/public/auth.ts"));
    }

    #[test]
    fn prefers_real_definition_over_fixture_match() {
        let scope = PathBuf::from("/repo/src");
        let mut matches = vec![
            make_match(
                "/repo/src/fixtures/auth-fixture.ts",
                "export function handleAuth() {",
                Some("handleAuth"),
            ),
            make_match(
                "/repo/src/auth.ts",
                "export function handleAuth() {",
                Some("handleAuth"),
            ),
        ];

        sort(&mut matches, "handleAuth", &scope, None, SystemTime::now());

        assert_eq!(matches[0].path, PathBuf::from("/repo/src/auth.ts"));
    }

    #[test]
    fn prefers_thinking_logic_over_schema_for_concept_query() {
        let scope = PathBuf::from("/repo/src");
        let mut matches = vec![
            make_match(
                "/repo/src/internal/interfaces/client_models.go",
                "ThinkingConfig *GenerationConfigThinkingConfig `json:\"thinkingConfig,omitempty\"`",
                None,
            ),
            make_match(
                "/repo/src/internal/util/thinking.go",
                "func NormalizeThinkingBudget(model string, requested int) int {",
                Some("NormalizeThinkingBudget"),
            ),
        ];

        sort(&mut matches, "thinking", &scope, None, SystemTime::now());

        assert!(
            matches[0].path.to_str().unwrap().contains("thinking.go"),
            "expected thinking.go first, got {:?}",
            matches[0].path,
        );
    }

    #[test]
    fn prefers_model_mapping_logic_over_docs_for_alias_query() {
        let scope = PathBuf::from("/repo/src");
        let mut matches = vec![
            make_match(
                "/repo/src/docs/FORCE_HANDLER_GUIDE.md",
                "Alias routing example",
                None,
            ),
            make_match(
                "/repo/src/internal/api/modules/amp/model_mapping.go",
                "func (m *DefaultModelMapper) MapModel(requestedModel string) string {",
                Some("MapModel"),
            ),
        ];

        sort(&mut matches, "alias", &scope, None, SystemTime::now());

        assert!(
            matches[0].path.to_str().unwrap().contains("model_mapping"),
            "expected model_mapping.go first, got {:?}",
            matches[0].path,
        );
    }

    #[test]
    fn a_path_says_what_its_file_is() {
        for (path, in_tests, holds) in [
            ("src/auth.rs", false, Holds::Code),
            ("pkg/server/auth.go", false, Holds::Code),
            ("src/examples_parser.rs", false, Holds::Code),
            ("tests/auth.rs", true, Holds::Code),
            ("src/generated/types.ts", false, Holds::Generated),
            ("src/__generated__/query.ts", false, Holds::Generated),
            ("src/schema.generated.ts", false, Holds::Generated),
            ("api/zz_generated.deepcopy.go", false, Holds::Generated),
            ("src/degenerated/a.rs", false, Holds::Code),
            ("src/generated_columns.rb", false, Holds::Code),
            ("examples/demo.rs", false, Holds::Example),
            ("Samples/Demo.cs", false, Holds::Example),
            ("src/fixtures/mock_stub_fake.ts", false, Holds::Example),
            ("src/api/__mocks__/client.ts", false, Holds::Example),
            ("testdata/proto/a.pb.go", false, Holds::Example),
            ("tests/fixtures/auth.js", true, Holds::Example),
            ("docs/guide.md", false, Holds::Docs),
            ("docs/conf.py", false, Holds::Docs),
            ("docs_src/first_steps/tutorial001.py", false, Holds::Docs),
            ("Documentation/conf.py", false, Holds::Docs),
            ("examples/guide.md", false, Holds::Docs),
            ("tests/README.md", true, Holds::Docs),
            ("venv/lib/site.py", false, Holds::Vendored),
            // The name of a folder says nothing as the name of a file.
            ("scripts/release.py", false, Holds::Code),
            ("tools/build", false, Holds::Code),
            ("tools/mock", false, Holds::Code),
            ("tools/docs", false, Holds::Code),
            ("tools/venv", false, Holds::Code),
        ] {
            let place = Place::of(Path::new(path), Path::new(""));
            assert!(place == Place { in_tests, holds }, "{path}");
        }
    }

    /// A folder the walk skips holds no hit, so its name in a list here would
    /// rank nothing.
    #[test]
    fn the_walk_skips_built_and_foreign_folders_and_ranks_the_rest() {
        let skipped = [
            "node_modules",
            "site-packages",
            "vendor",
            "dist",
            "build",
            "target",
            "out",
        ];
        let ranked: Vec<&str> = folders::NAMES
            .iter()
            .flat_map(|row| row.1)
            .copied()
            .collect();
        let root = tempfile::tempdir().unwrap();
        for name in skipped.iter().chain(&ranked) {
            std::fs::create_dir(root.path().join(name)).unwrap();
        }
        let walk = Walk::new(root.path(), WalkConfig::default());
        let entries = walk_builder(walk).unwrap().build().map(Result::unwrap);
        let folders = entries.filter(|entry| entry.depth() == 1);
        let mut visited: Vec<_> = folders.map(|f| f.file_name().to_owned()).collect();
        visited.sort();
        let mut expected = ranked;
        expected.sort_unstable();
        assert_eq!(visited, expected);
    }

    #[test]
    fn a_query_asks_for_tests_by_a_word_and_not_by_letters() {
        for query in [
            "test_parse",
            "ParseTest",
            "UserSpec",
            "HTTPTests",
            "testing",
            "parse spec",
            "should close",
            "Should close",
        ] {
            assert!(asks_for_tests(query), "{query}");
        }
        for query in [
            "inspect",
            "createStream",
            "WriteString",
            "specific",
            "shortest_match",
            "shouldRetry",
            "should",
            "",
        ] {
            assert!(!asks_for_tests(query), "{query}");
        }
    }

    /// Each of these files uses the name on the same line, at the same depth.
    #[test]
    fn a_usage_comes_after_the_code_s_by_what_its_file_is() {
        let order_for = |query: &str| {
            let mut matches: Vec<Hit> = [
                "a/docs/x.rs",
                "tests/fixtures/x.rs",
                "a/venv/x.rs",
                "a/generated/x.rs",
                "a/tests/x.rs",
                "a/examples/x.rs",
                "a/pkg/x.rs",
            ]
            .iter()
            .map(|path| make_match(path, "run()", None))
            .collect();
            sort(&mut matches, query, Path::new(""), None, SystemTime::now());
            matches
                .iter()
                .map(|m| m.path.to_str().unwrap().replace('\\', "/"))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            order_for("run"),
            [
                "a/pkg/x.rs",
                "a/examples/x.rs",
                "a/tests/x.rs",
                "a/generated/x.rs",
                "a/venv/x.rs",
                "tests/fixtures/x.rs",
                "a/docs/x.rs",
            ]
        );
        assert_eq!(
            order_for("test_run"),
            [
                "a/pkg/x.rs",
                "a/tests/x.rs",
                "a/examples/x.rs",
                "tests/fixtures/x.rs",
                "a/generated/x.rs",
                "a/venv/x.rs",
                "a/docs/x.rs",
            ]
        );
    }

    /// A cap on the matches drops usages first, then headings, then the
    /// definitions outside the project's code, however well each scores.
    #[test]
    fn every_definition_in_code_comes_before_the_others_a_heading_and_a_usage() {
        let hit = |path: &str, line, kind| {
            let now = SystemTime::now();
            Hit::new(Path::new(path), line, "", false, 100, now, kind)
        };
        let definition = |weight| HitKind::Definition {
            name: String::new(),
            range: LineRange::one(1),
            weight,
        };
        let heading = || HitKind::Heading {
            name: String::new(),
            section: LineRange::one(1),
        };
        let mut matches = vec![
            hit("run.md", 1, heading()),
            hit("tests/fixtures/run.rs", 2, definition(100)),
            hit("tests/run.rs", 3, definition(100)),
            hit("docs/run.rs", 4, definition(100)),
            hit("examples/run.rs", 5, definition(100)),
            hit("a.js", 6, definition(40)),
            hit("run.md", 7, heading()),
            hit("a.rs", 8, definition(70)),
            hit("run.rs", 9, HitKind::Usage),
        ];
        sort(&mut matches, "run", Path::new(""), None, SystemTime::now());
        let lines: Vec<u32> = matches.iter().map(|m| m.line).collect();
        assert_eq!(lines, [8, 6, 5, 4, 3, 2, 1, 7, 9]);
    }

    /// Where a project is checked out says nothing about its files. Each
    /// rule that reads a path has the folder names it reads here, as the
    /// scope's own name and as a folder above it.
    #[test]
    fn a_folder_above_the_scope_changes_no_score() {
        let score_in = |scope: &str, query: &str| {
            let hit = make_match(&format!("{scope}/a.rs"), "run()", None);
            let now = SystemTime::now();
            let scope = Path::new(scope);
            super::score(&hit, query, scope, None, None, &mut HashMap::new(), now)
                - Place::of(&hit.path, scope).penalty(false)
        };
        let mut changed = Vec::new();
        let named = folders::NAMES
            .iter()
            .map(|(_, names)| ("Place::of", "go", *names));
        for (rule, query, folders) in named.chain([
            (
                "is_test_file",
                "go",
                &["test", "tests", "spec", "specs", "__tests__"][..],
            ),
            ("basename_boost", "go", &["go"]),
            ("multi_word_boost", "go there", &["go", "there"]),
        ]) {
            let elsewhere = score_in("/work/project", query);
            for folder in folders {
                for scope in [format!("/work/{folder}"), format!("/work/{folder}/project")] {
                    if score_in(&scope, query) != elsewhere {
                        changed.push((rule, scope));
                    }
                }
            }
        }
        assert_eq!(changed, []);
    }

    #[test]
    fn of_a_path_outside_the_scope_only_the_file_name_counts() {
        let outside = Path::new("/examples/docs/a.rs");
        assert_eq!(super::below(Path::new("/work"), outside), Path::new("a.rs"));
    }

    /// Files of one project share the folders above it, which bring none of
    /// them nearer to the context file.
    #[test]
    fn a_folder_above_the_scope_brings_no_file_near_the_context() {
        let scope = Path::new("/home/work/project");
        let context = scope.join("src/auth/controller.rs");
        let hit = |file: &str| {
            let path = scope.join(file);
            make_match(path.to_str().unwrap(), "handleAuth();", None)
        };
        let mut matches = vec![hit("lib/pay/a.rs"), hit("src/auth/z/b.rs")];

        sort(
            &mut matches,
            "handleAuth",
            scope,
            Some(&context),
            SystemTime::now(),
        );

        assert_eq!(matches[0].path, scope.join("src/auth/z/b.rs"));
    }

    #[test]
    fn incidental_text_penalty_comment_line() {
        // Lines starting with // should be penalized
        let m = make_match("/repo/src/lib.rs", "// handleAuth is deprecated", None);
        assert_eq!(super::incidental_text_penalty(&m, "handleAuth"), 150);
    }

    #[test]
    fn incidental_text_penalty_no_hash_false_positive() {
        // # in C/Rust files should NOT trigger comment penalty
        let m = make_match("/repo/src/main.c", "#include <stdio.h>", None);
        assert_eq!(super::incidental_text_penalty(&m, "stdio"), 0);
    }

    #[test]
    fn incidental_text_penalty_hash_comment_in_python() {
        // # in .py files IS a comment — should be penalized
        let m = make_match("/repo/src/main.py", "# handle_auth is deprecated", None);
        assert_eq!(super::incidental_text_penalty(&m, "handle_auth"), 150);
    }

    #[test]
    fn a_comment_is_what_the_file_s_language_says_it_is() {
        for (file, line, penalty) in [
            ("shop.ex", "# handle_auth is deprecated", 150),
            ("cli.bats", "# handle_auth is deprecated", 150),
            ("Dockerfile", "# handle_auth is deprecated", 150),
            ("Makefile", "# handle_auth is deprecated", 150),
            ("app.gemspec", "# handle_auth is deprecated", 150),
            ("ci.yml", "# handle_auth is deprecated", 150),
            ("shop.php", "// handle_auth is deprecated", 150),
            ("shop.php", "#[handle_auth]", 0),
            // A floor division.
            ("shop.py", "half = total // handle_auth", 0),
            ("shop.proto", "// handle_auth is deprecated", 150),
        ] {
            let hit = make_match(file, line, None);
            let found = super::incidental_text_penalty(&hit, "handle_auth");
            assert_eq!(found, penalty, "{file}: {line}");
        }
    }

    #[test]
    fn incidental_text_penalty_no_star_false_positive() {
        // * should NOT trigger comment penalty
        let m = make_match("/repo/src/main.c", "*ptr = value;", None);
        assert_eq!(super::incidental_text_penalty(&m, "ptr"), 0);
    }

    #[test]
    fn incidental_text_penalty_no_string_literal_heuristic() {
        // String literals should NOT be penalized (fragile heuristic removed)
        let m = make_match("/repo/src/lib.rs", r#"let msg = "handleAuth error";"#, None);
        assert_eq!(super::incidental_text_penalty(&m, "handleAuth"), 0);
    }

    #[test]
    fn incidental_text_penalty_trailing_comment() {
        // Query only in trailing comment should be penalized
        let m = make_match(
            "/repo/src/lib.rs",
            "let x = 1; // handleAuth workaround",
            None,
        );
        assert_eq!(super::incidental_text_penalty(&m, "handleAuth"), 100);
    }

    #[test]
    fn incidental_text_penalty_url_not_comment() {
        // :// is a URL scheme — should NOT be treated as trailing comment
        let m = make_match(
            "/repo/src/lib.rs",
            r#"let url = "https://handleAuth.example.com";"#,
            None,
        );
        assert_eq!(super::incidental_text_penalty(&m, "handleAuth"), 0);
    }

    #[test]
    fn incidental_text_penalty_skip_definitions() {
        // Definitions should never be penalized
        let m = make_match("/repo/src/lib.rs", "// handleAuth docs", Some("handleAuth"));
        assert_eq!(super::incidental_text_penalty(&m, "handleAuth"), 0);
    }

    #[test]
    fn incidental_text_penalty_doc_comment_exempt() {
        // /// doc comments should NOT be penalized — they provide useful symbol context
        let m = make_match(
            "/repo/src/lib.rs",
            "/// Handles auth validation for incoming requests",
            None,
        );
        assert_eq!(super::incidental_text_penalty(&m, "auth"), 0);
    }

    /// `retain_top_k` is the per-file collection bound in content search, and
    /// it is only safe there because it keeps exactly what a full `sort` would
    /// have kept. Lines in one file score differently (comment penalty vs
    /// `pub fn` boost), so "the first k" is not the same set.
    #[test]
    fn retain_top_k_keeps_exactly_what_a_full_sort_keeps() {
        let scope = PathBuf::from("/repo/src");
        let build = || {
            let mut v: Vec<Hit> = (1..=12)
                .map(|i| {
                    let mut m = make_match("/repo/src/auth.rs", "// handleAuth mentioned", None);
                    m.line = i;
                    m.exact = false;
                    m
                })
                .collect();
            // The highest-ranked line is the LAST one — a first-k bound drops it.
            v[11].text = "pub fn handleAuth(req: Request) -> Response {".to_string();
            v
        };

        let mut bounded = build();
        retain_top_k(
            &mut bounded,
            "handleAuth",
            &scope,
            None,
            SystemTime::now(),
            4,
        );

        let mut sorted = build();
        sort(&mut sorted, "handleAuth", &scope, None, SystemTime::now());
        sorted.truncate(4);

        let key = |v: &[Hit]| -> Vec<(u32, String)> {
            v.iter().map(|m| (m.line, m.text.clone())).collect()
        };
        assert_eq!(bounded.len(), 4, "must drop everything past k");
        assert_eq!(
            key(&bounded),
            key(&sorted),
            "must match a full sort + truncate"
        );
        assert_eq!(
            bounded[0].line, 12,
            "the late pub fn line outranks the comments"
        );

        // Under the cap it is a no-op, order included.
        let mut untouched = build();
        retain_top_k(
            &mut untouched,
            "handleAuth",
            &scope,
            None,
            SystemTime::now(),
            99,
        );
        assert_eq!(
            key(&untouched),
            key(&build()),
            "no reordering below the cap"
        );
    }
}

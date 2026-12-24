use std::collections::HashSet;
use std::path::Path;
use std::sync::Mutex;
use std::time::SystemTime;

use super::file_metadata;
use tilth_core::lang::definitions::{Definition, Definitions, Reader, Thing};
use tilth_core::lang::table::spec;
use tilth_core::lang::treesitter::{
    declared_name, decorators_start, extract_definition_name, extract_impl_trait,
    extract_impl_type, extract_implemented_interfaces, is_body_of, is_or_body_of, node_text_simple,
    rebinds, NodeTextMode, PASS_THROUGH_KINDS, WRAPPER_KINDS,
};
use tilth_core::search::walk::Walk;

use crate::error::{Error, QueryFault};
use crate::search::rank;
use crate::types::{FileMatches, Hit, HitKind, OtherOwner, SearchResult, Skip, Skipped, UsagesAre};
use grep_regex::RegexMatcher;
use grep_searcher::sinks::UTF8;
use grep_searcher::Searcher;
use tilth_core::lang::{detect_file_type_with_content, is_test_file, outline_language};
use tilth_core::outline::{heading_text, parse_markdown};
use tilth_core::search::scope::{
    definition_owner, names_definition, names_module, split_qualified,
};
use tilth_core::types::{FileType, Lang};

const MAX_MATCHES: usize = 10;

/// Match-count cap when `--full` is set. Generous but bounded so a `tilth
/// foo --full` on a huge repo can't blow up output.
const FULL_MAX_MATCHES: usize = 100;

/// Display-side stratum: 0 = code def, 1 = def in a test file, 2 = doc-heading
/// def, 3 = usage. Used as a stable sort key after `rank::sort` so the
/// `MAX_MATCHES` cap can't drop real code defs in favor of markdown-heading
/// defs of the same query, and a test's body can't outrank by its weight what
/// the code only declares.
fn stratum_for_display(m: &Hit, scope: &Path) -> u8 {
    match m.kind {
        HitKind::Definition { .. } | HitKind::Impl { .. } => u8::from(is_test_file(&m.path, scope)),
        HitKind::Heading { .. } => 2,
        HitKind::Usage => 3,
    }
}

/// Put matches in display order: by rank, then stratified so a real code
/// definition always comes before one in a test file, that before a
/// markdown-heading "definition" of the same query, and all before usages.
/// Stable within each stratum, so the relevance ordering from `rank::sort` is
/// kept. The walk applies this to each file and keeps its first `k`, then to
/// the union with what it kept so far. That loses nothing: the order
/// restricted to one file is the same order, so a match in the overall first
/// `k` is in its own file's first `k`.
fn display_order(
    matches: &mut Vec<Hit>,
    query: &str,
    scope: &Path,
    context: Option<&Path>,
    now: SystemTime,
) {
    rank::sort(matches, query, scope, context, now);
    matches.sort_by_cached_key(|m| stratum_for_display(m, scope));
}

/// Symbol search: find definitions via tree-sitter and usages via ripgrep in
/// one walk. The walk always runs to the end, so the totals are exact and the
/// result does not depend on thread timing.
///
/// `full` raises the number of matches returned from `MAX_MATCHES` to
/// `FULL_MAX_MATCHES`. It does not change the totals.
pub fn search(
    query: &str,
    walk: Walk<'_>,
    context: Option<&Path>,
    full: bool,
) -> Result<SearchResult, Error> {
    let max_matches = if full { FULL_MAX_MATCHES } else { MAX_MATCHES };
    search_capped(query, walk, context, max_matches, max_matches)
}

/// What a symbol query asks for. A qualified query (`B::run`, `B.run`) asks
/// for the definitions of `name` that `owner` holds, and for the usages of
/// its literal text; a bare query has no owner, and `name` is the query.
#[derive(Clone, Copy)]
struct Wanted<'a> {
    query: &'a str,
    name: &'a str,
    owner: Option<&'a str>,
}

/// The regex for `text` as a whole word. A boundary is asserted only next to
/// a word character: `\b` cannot follow the `!` of Ruby's `save!`.
pub(crate) fn word_pattern(text: &str) -> String {
    let is_word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    let start = if is_word(text.chars().next()) {
        r"\b"
    } else {
        ""
    };
    let end = if is_word(text.chars().last()) {
        r"\b"
    } else {
        ""
    };
    format!("{start}{}{end}", regex_syntax::escape(text))
}

/// Match `text` as a whole word (see [`word_pattern`]).
pub(crate) fn word_matcher(query: &str, text: &str) -> Result<RegexMatcher, Error> {
    RegexMatcher::new(&word_pattern(text)).map_err(|e| Error::InvalidQuery {
        query: query.to_string(),
        reason: QueryFault::Syntax(e.to_string()),
    })
}

/// The display cap and the collection bound are the same number in
/// production. They are separate parameters so a test can raise one without
/// the other and show that the bound leaves the result untouched.
fn search_capped(
    query: &str,
    walk: Walk<'_>,
    context: Option<&Path>,
    max_matches: usize,
    keep: usize,
) -> Result<SearchResult, Error> {
    let (owner, name) = split_qualified(query);
    let wanted = Wanted { query, name, owner };
    // The query's text, whose occurrences are its usages.
    let usage = word_matcher(query, query)?;

    // One clock for the per-file bound and the final sort, so both rank by
    // the same scores.
    let now = SystemTime::now();
    let walked = walk_scope(wanted, &usage, walk, context, now, keep)?;

    let definitions: usize = walked.per_file.iter().map(|f| f.definitions).sum();
    let code_definitions: usize = walked
        .per_file
        .iter()
        .filter(|f| f.in_code)
        .map(|f| f.definitions)
        .sum();
    // A type and its constructors are one answer. Without the type, the
    // constructors are what the name can mean.
    let constructors: usize = walked.per_file.iter().map(|f| f.constructors).sum();
    let candidates = match code_definitions.saturating_sub(constructors) {
        0 => constructors,
        others => others,
    };
    let mut merged = walked.kept;
    let mut skipped = walked.skipped;
    skipped.too_large.sort();
    skipped.minified.sort();
    let mut other_owners = walked.other_owners;
    if definitions > 0 {
        other_owners.clear();
    }
    other_owners.sort();
    display_order(&mut merged, name, walk.scope, context, now);

    let (file_facets, mut places): (Vec<_>, Vec<_>) = walked
        .per_file
        .into_iter()
        .map(|f| (f.facets, f.places))
        .unzip();
    places.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    let total = FileMatches::total(&places);
    let facet_totals =
        super::facets::totals(&file_facets, merged.iter().find(|m| m.is_definition()));

    merged.truncate(max_matches);

    Ok(SearchResult {
        query: query.to_string(),
        scope: walk.scope.to_path_buf(),
        searched: walk.searched().to_path_buf(),
        matches: merged,
        places: places.into(),
        total_found: total,
        definitions,
        candidates,
        usages: total - definitions,
        usages_are: if owner.is_some() {
            UsagesAre::QualifiedName
        } else {
            UsagesAre::Name
        },
        facet_totals,
        skipped,
        past_line_bound: Vec::new(),
        held: vec![name.to_string()],
        other_owners,
        // A definition spells the bare name, and a usage spells it too.
        hits: word_matcher(query, name)?,
    })
}

/// What the walk found in one file, beyond the matches it kept.
struct FileCount {
    places: FileMatches,
    definitions: usize,
    /// The file is code, so its definitions are not doc headings.
    in_code: bool,
    /// How many of `definitions` are a type's constructor.
    constructors: usize,
    facets: super::facets::FileFacets,
}

struct Walked {
    /// The first `keep` matches in display order.
    kept: Vec<Hit>,
    per_file: Vec<FileCount>,
    skipped: Skipped,
    /// Definitions of a qualified query's name that other owners hold.
    other_owners: Vec<OtherOwner>,
}

/// What one file adds to a symbol search.
enum Scan {
    Matches(FileDefs),
    /// Not searched, and the name occurs in it.
    Skipped(Skip),
}

/// The matches found in one file, definitions first, and the definitions
/// of a qualified query's name that another owner holds.
#[derive(Default)]
struct FileDefs {
    matches: Vec<Hit>,
    others: Vec<OtherOwner>,
    /// How many of `matches` are a type's constructor.
    constructors: usize,
}

/// Walk once and collect the definitions and usages of `query`.
/// Every file is visited and counted, so the totals are exact. Only the
/// first `keep` matches in display order are held: each file's first `keep`
/// are merged into the running first `keep` as the file is read. The display
/// order is total across files, since it ends on path and line, so what is
/// kept does not depend on the order files arrive in.
fn walk_scope(
    wanted: Wanted,
    usage: &RegexMatcher,
    walk: Walk<'_>,
    context: Option<&Path>,
    now: SystemTime,
    keep: usize,
) -> Result<Walked, Error> {
    let found: Mutex<Walked> = Mutex::new(Walked {
        kept: Vec::new(),
        per_file: Vec::new(),
        skipped: Skipped::default(),
        other_owners: Vec::new(),
    });

    let walker = tilth_core::search::walk::walker(walk)?;

    walker.run(|| {
        let found = &found;

        Box::new(move |entry| {
            let Ok(entry) = entry else {
                return ignore::WalkState::Continue;
            };

            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                return ignore::WalkState::Continue;
            }

            let path = entry.path();
            let FileDefs {
                matches: mut file_matches,
                others,
                constructors,
            } = match matches_in_file(path, wanted, usage) {
                Scan::Matches(found) if found.matches.is_empty() && found.others.is_empty() => {
                    return ignore::WalkState::Continue
                }
                Scan::Matches(found) => found,
                Scan::Skipped(why) => {
                    let skipped = &mut found
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .skipped;
                    match why {
                        Skip::TooLarge => skipped.too_large.push(path.to_path_buf()),
                        Skip::Minified => skipped.minified.push(path.to_path_buf()),
                    }
                    return ignore::WalkState::Continue;
                }
            };

            display_order(&mut file_matches, wanted.name, walk.scope, context, now);
            // Two grammar nodes can name one definition, as a C `typedef
            // struct` does: the first in display order is its one hit.
            let mut defined = HashSet::new();
            file_matches.retain(|m| {
                !m.is_definition()
                    || defined.insert((m.line, m.range(), m.name().map(str::to_owned)))
            });
            let mut lines: Vec<u32> = file_matches.iter().map(|m| m.line).collect();
            lines.sort_unstable();
            let count = FileCount {
                places: FileMatches {
                    path: path.to_path_buf(),
                    lines,
                },
                definitions: file_matches.iter().filter(|m| m.is_definition()).count(),
                in_code: matches!(
                    tilth_core::lang::detect_file_type(path),
                    tilth_core::types::FileType::Code(_)
                ),
                constructors,
                facets: super::facets::count_file(path, walk.scope, &file_matches),
            };
            file_matches.truncate(keep);

            let mut found = found
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            found.kept.extend(file_matches);
            display_order(&mut found.kept, wanted.name, walk.scope, context, now);
            found.kept.truncate(keep);
            found.per_file.push(count);
            found.other_owners.extend(others);

            ignore::WalkState::Continue
        })
    });

    Ok(found
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner))
}

/// The definitions and usages of `query` in one file, with a usage on a
/// definition's line dropped in favour of the definition.
///
/// Single-read design: reads the file once, checks for the symbol via
/// `memchr::memmem` (SIMD), then decodes it once by the text rule of
/// `tilth_core::source::into_text` for both the tree-sitter definition pass
/// and the word-boundary usage pass. Definitions fall back
/// to a keyword heuristic for code without a grammar.
fn matches_in_file(path: &Path, wanted: Wanted, usage: &RegexMatcher) -> Scan {
    let none = || Scan::Matches(FileDefs::default());
    // A file may define `name` without spelling the qualified text, so a
    // file skipped is named when it holds the bare name.
    let skipped = |why| {
        if tilth_core::source::file_mentions(path, &[wanted.name]) {
            Scan::Skipped(why)
        } else {
            none()
        }
    };
    let query = wanted.query;
    // Skip files that look minified by filename — `.min.js`, `app-min.css`.
    if path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(tilth_core::lang::detection::is_minified_by_name)
    {
        return skipped(Skip::Minified);
    }

    // Skip oversized files — avoid tree-sitter parsing multi-MB minified
    // bundles.
    let file_size = match std::fs::metadata(path) {
        Ok(meta) => {
            if meta.len() > tilth_core::source::MAX_FILE_SIZE {
                return skipped(Skip::TooLarge);
            }
            meta.len()
        }
        Err(_) => 0,
    };

    let Ok(bytes) = tilth_core::source::read(path) else {
        return none();
    };

    // Fast byte check — a word-boundary usage or a definition both need the
    // name's bytes somewhere in the file.
    if memchr::memmem::find(&bytes, wanted.name.as_bytes()).is_none() {
        return none();
    }

    // A binary file has no definitions and no usages, by the rule every
    // read uses.
    let Some(text) = tilth_core::source::into_text(bytes) else {
        return none();
    };
    let content = tilth_core::source::strip_bom(&text);

    // Catch unmarked minified bundles that slipped past the filename check.
    if file_size >= tilth_core::lang::detection::MINIFIED_CHECK_THRESHOLD
        && tilth_core::lang::detection::is_minified_by_content(content.as_bytes())
    {
        return skipped(Skip::Minified);
    }

    let (file_lines, mtime) = file_metadata(path);

    let FileDefs {
        mut matches,
        others,
        constructors,
    } = definitions_in(path, wanted, content, file_lines, mtime);
    let def_count = matches.len();

    let mut searcher = Searcher::new();
    // The sink fails only on a line that is not UTF-8, and the text holds
    // none, so the scan cannot fail.
    let _ = searcher.search_slice(
        usage,
        content.as_bytes(),
        UTF8(|line_num, line| {
            let line_num = line_num as u32;
            let on_definition = matches[..def_count].iter().any(|d| d.line == line_num);
            if !on_definition {
                matches.push(Hit::new(
                    path,
                    line_num,
                    line,
                    line.contains(query),
                    file_lines,
                    mtime,
                    HitKind::Usage,
                ));
            }
            Ok(true)
        }),
    );

    Scan::Matches(FileDefs {
        matches,
        others,
        constructors,
    })
}

/// The definitions of `query` in one file's content.
fn definitions_in(
    path: &Path,
    wanted: Wanted,
    content: &str,
    file_lines: u32,
    mtime: SystemTime,
) -> FileDefs {
    // Try tree-sitter structural detection
    let file_type = detect_file_type_with_content(path, content);
    if let FileType::Code(lang) = file_type {
        if let Some(ts_lang) = outline_language(lang) {
            return find_defs_treesitter(path, wanted, &ts_lang, lang, content, file_lines, mtime);
        }
    }

    // Without a syntax tree no definition has a known owner, so the query is
    // matched as written.
    let query = wanted.query;

    // Per-file-type fallback dispatch. The semantics of "definition"
    // differ by file kind, so handle them separately:
    //
    // * Code without a tree-sitter grammar: keyword heuristic (looks
    //   for lines starting with `function`/`const`/`class`/etc.).
    // * Markdown / RST: heading-as-definition. A heading whose text
    //   contains the query (`## parseCitations` in a doc) marks that
    //   section AS being about the symbol — that is the documentation
    //   analogue of a code definition. Quoted code blocks inside
    //   docs are NOT treated as definitions; they're usages, because
    //   the keyword heuristic would false-positive on every snippet
    //   that quotes the real source. A heading ranks with the lowest
    //   weight, and display ordering puts headings below every code
    //   definition, regardless of weight.
    // * Structured data / tabular / log / other: no fallback.
    //   Mentions are config values, data, or noise — not definitions.
    //   (A future patch could treat top-level config keys matching
    //   the query as soft definitions, but that's ambiguous enough
    //   to skip for now.)
    let matches = match file_type {
        FileType::Code(_) => find_defs_heuristic_buf(path, query, content, file_lines, mtime),
        FileType::Markdown => find_defs_markdown_buf(path, query, content, file_lines, mtime),
        _ => Vec::new(),
    };
    FileDefs {
        matches,
        ..FileDefs::default()
    }
}

/// Tree-sitter structural definition detection.
/// Accepts pre-read content — no redundant file read.
fn find_defs_treesitter(
    path: &Path,
    wanted: Wanted,
    ts_lang: &tree_sitter::Language,
    lang: Lang,
    content: &str,
    file_lines: u32,
    mtime: SystemTime,
) -> FileDefs {
    let Some(tree) = tilth_core::parser::tree(ts_lang, content) else {
        return FileDefs::default();
    };

    let lines: Vec<&str> = content.lines().collect();
    let root = tree.root_node();
    let mut found = FileDefs::default();

    walk_for_definitions(
        root, None, wanted, path, &lines, file_lines, mtime, &mut found, lang, 0, None,
    );

    found
}

/// Recursively walk AST nodes looking for definitions of the queried symbol.
///
/// `depth` counts nesting levels, and the walk stops below three: a
/// declaration nested deeper is a local, not a definition. Only levels that
/// nest count, so wrappers, namespaces and type bodies are free (see
/// [`adds_nesting`]). `parent` is `node`'s parent, passed down because
/// tree-sitter finds a parent by walking from the root. `wrapper_start` is the
/// first row of the `export` or `declare` wrapper around `node`, which a
/// definition's range covers.
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "a WalkCtx struct and a split in #315"
)]
fn walk_for_definitions(
    node: tree_sitter::Node,
    parent: Option<tree_sitter::Node>,
    wanted: Wanted,
    path: &Path,
    lines: &[&str],
    file_lines: u32,
    mtime: SystemTime,
    found: &mut FileDefs,
    lang: Lang,
    depth: usize,
    wrapper_start: Option<usize>,
) {
    if depth > 3 {
        return;
    }

    let kind = node.kind();

    // A wrapper is not a definition of its own: the declaration it wraps is,
    // at the same depth. An `export` or `declare` keyword shares the
    // declaration's line, and the range starts at it. A Python decorator is
    // beside the `def` inside its wrapper, so the range takes it in below.
    if WRAPPER_KINDS.contains(&kind) {
        let start = if kind == "decorated_definition" {
            wrapper_start
        } else {
            Some(wrapper_start.unwrap_or_else(|| node.start_position().row))
        };
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            walk_for_definitions(
                child,
                Some(node),
                wanted,
                path,
                lines,
                file_lines,
                mtime,
                found,
                lang,
                depth,
                start,
            );
        }
        return;
    }
    let end_row = node.end_position().row as u32 + 1;
    // A definition's range starts at its wrapper or at the decorators beside
    // it, whichever is first: an expanded result shows a route's decorator.
    let start_row = || {
        let own = wrapper_start.unwrap_or_else(|| node.start_position().row);
        decorators_start(node).map_or(own, |d| d.min(own)) as u32 + 1
    };

    let defines = &spec(lang).defines;
    let binds = |n: tree_sitter::Node| {
        let definition = defines.read(n, lines, Reader::Search);
        definition.map(|definition| definition.name)
    };
    let is_type = |n: tree_sitter::Node| defines.is_type(n, lines);

    let query = wanted.name;
    if let Some(definition) = defines_name(node, lines, query, defines) {
        if !definition.is_local(lines)
            && !rebinds(node, &definition.name, lines, binds, is_type)
            && owned_as_wanted(node, &definition.name, lines, lang, wanted, path, found)
        {
            let row = name_row(node);
            found.matches.push(Hit::new(
                path,
                row as u32 + 1,
                lines.get(row).unwrap_or(&""),
                true,
                file_lines,
                mtime,
                HitKind::Definition {
                    name: query.to_string(),
                    range: Some((start_row(), end_row)),
                    weight: definition.weight(),
                },
            ));
            found.constructors += usize::from(definition.thing() == Thing::Constructor);
        }
    }

    // Impl/interface detection: surface `impl Trait for Type` and
    // `class X implements Interface` blocks when searching for the
    // trait/interface. A qualified query names a member, not a trait.
    let bare = wanted.owner.is_none();
    if bare && kind == "impl_item" {
        if let Some(trait_name) = extract_impl_trait(node, lines) {
            if trait_name == query {
                let impl_type =
                    extract_impl_type(node, lines).unwrap_or_else(|| "<unknown>".to_string());
                let row = node.start_position().row;
                found.matches.push(Hit::new(
                    path,
                    row as u32 + 1,
                    lines.get(row).unwrap_or(&""),
                    true,
                    file_lines,
                    mtime,
                    HitKind::Impl {
                        label: format!("impl {query} for {impl_type}"),
                        target: query.to_string(),
                        range: (start_row(), end_row),
                    },
                ));
            }
        }
    } else if bare
        && matches!(
            kind,
            "class_declaration" | "class_definition" | "abstract_class_declaration"
        )
    {
        let interfaces = extract_implemented_interfaces(node, lines);
        if interfaces.iter().any(|i| i == query) {
            let class_name =
                extract_definition_name(node, lines).unwrap_or_else(|| "<anonymous>".to_string());
            let row = name_row(node);
            found.matches.push(Hit::new(
                path,
                row as u32 + 1,
                lines.get(row).unwrap_or(&""),
                true,
                file_lines,
                mtime,
                HitKind::Impl {
                    label: format!("{class_name} implements {query}"),
                    target: query.to_string(),
                    range: (start_row(), end_row),
                },
            ));
        }
    }

    // Recurse into children (for nested definitions, class bodies, impl blocks,
    // etc.).
    let child_depth = if adds_nesting(node, parent, lines, defines) {
        depth + 1
    } else {
        depth
    };
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        walk_for_definitions(
            child,
            Some(node),
            wanted,
            path,
            lines,
            file_lines,
            mtime,
            found,
            lang,
            child_depth,
            None,
        );
    }
}

/// Whether the children of `node` sit one nesting level deeper than `node`,
/// in a file whose language `defines` what it says. The file's root nests its
/// top-level declarations. A statement at the top that defines nothing (`if`,
/// `try`, `with`) opens no scope, so it adds no nesting. Nor do namespaces,
/// modules, pass-through wrappers (`#ifdef`, `extern "C"`, `template <...>`)
/// or a type's body: a method of a class in a namespace, or of a class nested
/// in another class, is found like one in a top-level class, while a
/// declaration in a function body stays a level deeper.
fn adds_nesting(
    node: tree_sitter::Node,
    parent: Option<tree_sitter::Node>,
    lines: &[&str],
    defines: &Definitions,
) -> bool {
    let Some(parent) = parent else {
        return true;
    };
    let at_top = parent.parent().is_none();
    let free = (at_top && !defines.nests_at_top(node, lines))
        || defines.is_module(node, lines)
        || (defines.is_module(parent, lines) && is_body_of(node, parent))
        || is_or_body_of(node, Some(parent), PASS_THROUGH_KINDS)
        || defines.is_type(parent, lines);
    !free
}

/// Whether definition `node`, which defines `defined`, is the one a qualified
/// query names: by its owner (see [`names_definition`]), or, for a
/// definition no type holds, by the module its file is (see
/// [`names_module`]). A bare query takes any owner. A definition another
/// owner holds is recorded in `found.others`, so a search that matches none
/// can say where the name is.
fn owned_as_wanted(
    node: tree_sitter::Node,
    defined: &str,
    lines: &[&str],
    lang: Lang,
    wanted: Wanted,
    path: &Path,
    found: &mut FileDefs,
) -> bool {
    let Some(want) = wanted.owner else {
        return true;
    };
    let owner = definition_owner(node, lines, lang);
    if names_definition(wanted.query, defined, owner.as_deref()) {
        return true;
    }
    if owner.is_none() && !defined.contains(['.', ':']) {
        let mut root = node;
        while let Some(parent) = root.parent() {
            root = parent;
        }
        if names_module(want, path, root, lines) {
            return true;
        }
    }
    found.others.push(OtherOwner {
        path: path.to_path_buf(),
        line: name_row(node) as u32 + 1,
        owner,
    });
    false
}

/// The row of a definition's name: below its first row when decorators or
/// annotations open the node (`@Injectable()` above `class Service`). A
/// definition with no name field is found on its first row.
fn name_row(node: tree_sitter::Node) -> usize {
    ["name", "identifier", "declarator"]
        .iter()
        .find_map(|field| node.child_by_field_name(field))
        .map_or_else(|| node.start_position().row, |n| n.start_position().row)
}

/// The definition of `query` that `node` makes, if any. Most definitions bind
/// one name, which their table reads. A Go `const` or `var` spec can bind
/// several (`var a, b int`), each a named child under the `name` field, so
/// the later names are checked too. A node the table gives no name binds
/// nothing: a C `struct point` without a body names a type, it defines none.
fn defines_name<'t>(
    node: tree_sitter::Node<'t>,
    lines: &[&str],
    query: &str,
    defines: &'t Definitions,
) -> Option<Definition<'t>> {
    let mut definition = defines.read(node, lines, Reader::Search)?;
    if last_segment(&definition.name) == query {
        return Some(definition);
    }
    // Every name a declaration binds: each `name` of Go's `var x, y` or
    // struct field `A, B string`, each `declarator` of a C, C++ or Java
    // field `int a, b;`, and each declarator of `const a = 1, b = 2` (JS,
    // TS), `const A = 1, B = 2;` (PHP) or `private $a, $b;` (PHP). One pass
    // over the children reads them all. The names are of one kind: Swift
    // keeps the type in `func open() -> Till` under `name` too.
    let mut name_kind = None;
    let mut cursor = node.walk();
    let mut more = cursor.goto_first_child();
    while more {
        let child = cursor.node();
        let name = match cursor.field_name() {
            Some("name") => Some(child)
                .filter(tree_sitter::Node::is_named)
                .filter(|name| *name_kind.get_or_insert_with(|| name.kind()) == name.kind()),
            Some("declarator") => Some(declared_name(child)),
            _ => match child.kind() {
                "variable_declarator" => child.child_by_field_name("name"),
                "const_element" | "property_element" => child.named_child(0).map(declared_name),
                _ => None,
            },
        };
        if name.is_some_and(|n| node_text_simple(n, lines, NodeTextMode::Full) == query) {
            definition.name = query.to_string();
            return Some(definition);
        }
        more = cursor.goto_next_sibling();
    }
    None
}

/// The last segment of a name a definition carries: `User` for Ruby's
/// `class Admin::User`, `Accounts` for Elixir's `defmodule MyApp.Accounts`.
fn last_segment(name: &str) -> &str {
    split_qualified(name).1
}

/// Keyword heuristic fallback for files without tree-sitter grammars.
/// Operates on pre-read buffer — no redundant file read.
fn find_defs_heuristic_buf(
    path: &Path,
    query: &str,
    content: &str,
    file_lines: u32,
    mtime: SystemTime,
) -> Vec<Hit> {
    let mut defs = Vec::new();

    for (i, line) in content.lines().enumerate() {
        if line.contains(query) && is_definition_line(line) {
            defs.push(Hit::new(
                path,
                (i + 1) as u32,
                line,
                true,
                file_lines,
                mtime,
                HitKind::Definition {
                    name: query.to_string(),
                    range: None,
                    weight: 60,
                },
            ));
        }
    }

    defs
}

/// Markdown heading definition detector.
///
/// An ATX heading (`^#{1,6}\s+<text>`) in a `.md`/`.mdx`/`.rst` file is
/// treated as a soft definition of the section about <query> when <query>
/// appears in <text> as a whole identifier (flanked by non-word chars).
/// Setext headings, indented code blocks, and lines inside fenced code
/// blocks are filtered out by the tree-sitter-md parser before we see them.
///
/// The section (`HitKind::Heading::section`) covers the heading line through
/// the last non-blank line before the next same-or-higher-level heading, and is
/// computed from the enclosing `section` node's end position. Sub-headings
/// nest as child sections of the parent and don't terminate the parent.
///
/// Whole-identifier match (not substring-anywhere) prevents false positives
/// like query `func` matching heading `## refactoring guidelines`.
fn find_defs_markdown_buf(
    path: &Path,
    query: &str,
    content: &str,
    file_lines: u32,
    mtime: SystemTime,
) -> Vec<Hit> {
    let Some(tree) = parse_markdown(content) else {
        return Vec::new();
    };
    let lines: Vec<&str> = content.lines().collect();
    let mut defs = Vec::new();
    walk_md_sections(
        tree.root_node(),
        &lines,
        query,
        path,
        file_lines,
        mtime,
        &mut defs,
    );
    defs
}

fn walk_md_sections(
    node: tree_sitter::Node,
    lines: &[&str],
    query: &str,
    path: &Path,
    file_lines: u32,
    mtime: SystemTime,
    defs: &mut Vec<Hit>,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "section" => {
                emit_md_section_match(child, lines, query, path, file_lines, mtime, defs);
                walk_md_sections(child, lines, query, path, file_lines, mtime, defs);
            }
            // The parser owns these — no headings hide inside.
            "fenced_code_block" | "indented_code_block" | "html_block" => {}
            _ => walk_md_sections(child, lines, query, path, file_lines, mtime, defs),
        }
    }
}

fn emit_md_section_match(
    section: tree_sitter::Node,
    lines: &[&str],
    query: &str,
    path: &Path,
    file_lines: u32,
    mtime: SystemTime,
    defs: &mut Vec<Hit>,
) {
    let mut cursor = section.walk();
    let Some(heading) = section
        .children(&mut cursor)
        .find(|c| c.kind() == "atx_heading")
    else {
        return;
    };
    let text = heading_text(heading, lines);
    if !contains_identifier(&text, query) {
        return;
    }
    let heading_line = (heading.start_position().row + 1) as u32;
    let raw_end = md_section_end_line(section);
    let section_end = trim_trailing_blank_lines(lines, heading_line, raw_end);
    defs.push(Hit::new(
        path,
        heading_line,
        lines.get(heading.start_position().row).unwrap_or(&""),
        true,
        file_lines,
        mtime,
        // The section lets the renderer expand to its body: the Markdown
        // analogue of a code definition's body.
        HitKind::Heading {
            name: query.to_string(),
            section: (heading_line, section_end),
        },
    ));
}

/// 1-indexed inclusive last line of a tree-sitter section node.
fn md_section_end_line(section: tree_sitter::Node) -> u32 {
    let end = section.end_position();
    if end.column == 0 {
        end.row as u32
    } else {
        (end.row + 1) as u32
    }
}

fn trim_trailing_blank_lines(lines: &[&str], start: u32, end: u32) -> u32 {
    let mut e = end;
    while e > start
        && lines
            .get((e - 1) as usize)
            .is_some_and(|l| l.trim().is_empty())
    {
        e -= 1;
    }
    e
}

/// True if `query` appears in `text` as a whole identifier — flanked by
/// non-word characters (anything outside `[A-Za-z0-9_]`) or string ends.
fn contains_identifier(text: &str, query: &str) -> bool {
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

/// Keyword heuristic fallback — only used when tree-sitter grammar unavailable.
fn is_definition_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with("fn ")
        || trimmed.starts_with("pub fn ")
        || trimmed.starts_with("pub(crate) fn ")
        || trimmed.starts_with("async fn ")
        || trimmed.starts_with("pub async fn ")
        || trimmed.starts_with("function ")
        || trimmed.starts_with("export function ")
        || trimmed.starts_with("export default function ")
        || trimmed.starts_with("export async function ")
        || trimmed.starts_with("async function ")
        || trimmed.starts_with("const ")
        || trimmed.starts_with("export const ")
        || trimmed.starts_with("let ")
        || trimmed.starts_with("export let ")
        || trimmed.starts_with("var ")
        || trimmed.starts_with("export var ")
        || trimmed.starts_with("class ")
        || trimmed.starts_with("export class ")
        || trimmed.starts_with("interface ")
        || trimmed.starts_with("export interface ")
        || trimmed.starts_with("type ")
        || trimmed.starts_with("export type ")
        || trimmed.starts_with("struct ")
        || trimmed.starts_with("pub struct ")
        || trimmed.starts_with("enum ")
        || trimmed.starts_with("pub enum ")
        || trimmed.starts_with("trait ")
        || trimmed.starts_with("pub trait ")
        || trimmed.starts_with("impl ")
        || trimmed.starts_with("def ")
        || trimmed.starts_with("async def ")
        || trimmed.starts_with("func ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;
    use std::path::PathBuf;
    use std::time::SystemTime;
    use tilth_core::search::walk::WalkConfig;

    /// The definitions of bare `name` the tree-sitter walker finds in `code`.
    fn ts_defs(
        path: &Path,
        name: &str,
        ts_lang: &tree_sitter::Language,
        lang: Lang,
        code: &str,
        file_lines: u32,
        mtime: SystemTime,
    ) -> Vec<Hit> {
        // The query is split as `search_capped` splits it, so a dotted name
        // such as Elixir's `MyApp.Greeter` takes the path a search takes.
        let (owner, bare) = split_qualified(name);
        let wanted = Wanted {
            query: name,
            name: bare,
            owner,
        };
        find_defs_treesitter(path, wanted, ts_lang, lang, code, file_lines, mtime).matches
    }

    #[test]
    fn rust_definitions_detected() {
        let code = r#"pub fn hello(name: &str) -> String {
    format!("Hello, {}", name)
}

pub struct Foo {
    bar: i32,
}

pub(crate) fn dispatch_tool(tool: &str) -> Result<String, String> {
    match tool {
        "read" => Ok("read".to_string()),
        _ => Err("unknown".to_string()),
    }
}
"#;
        let ts_lang = tilth_core::lang::outline_language(tilth_core::types::Lang::Rust).unwrap();

        let defs = ts_defs(
            std::path::Path::new("test.rs"),
            "hello",
            &ts_lang,
            tilth_core::types::Lang::Rust,
            code,
            15,
            SystemTime::now(),
        );
        assert!(!defs.is_empty(), "should find 'hello' definition");
        assert!(defs[0].is_definition());
        assert!(defs[0].range().is_some());

        let defs = ts_defs(
            std::path::Path::new("test.rs"),
            "Foo",
            &ts_lang,
            tilth_core::types::Lang::Rust,
            code,
            15,
            SystemTime::now(),
        );
        assert!(!defs.is_empty(), "should find 'Foo' definition");

        let defs = ts_defs(
            std::path::Path::new("test.rs"),
            "dispatch_tool",
            &ts_lang,
            tilth_core::types::Lang::Rust,
            code,
            15,
            SystemTime::now(),
        );
        assert!(!defs.is_empty(), "should find 'dispatch_tool' definition");
    }

    #[test]
    fn typescript_export_const_detected_as_definition() {
        let code = r#"export const UNTAGGED_REQUESTS_SQL = `SELECT foo FROM bar`;

export const anotherConst = 42;

const unexported = "hello";
"#;
        let ts_lang =
            tilth_core::lang::outline_language(tilth_core::types::Lang::TypeScript).unwrap();
        let lines = code.lines().count() as u32;

        let defs = ts_defs(
            std::path::Path::new("test.ts"),
            "UNTAGGED_REQUESTS_SQL",
            &ts_lang,
            tilth_core::types::Lang::TypeScript,
            code,
            lines,
            SystemTime::now(),
        );
        assert!(
            !defs.is_empty(),
            "should find 'UNTAGGED_REQUESTS_SQL' definition"
        );
        assert!(defs[0].is_definition());
        assert!(defs[0].range().is_some());

        // Non-exported const also detected
        let defs = ts_defs(
            std::path::Path::new("test.ts"),
            "unexported",
            &ts_lang,
            tilth_core::types::Lang::TypeScript,
            code,
            lines,
            SystemTime::now(),
        );
        assert!(!defs.is_empty(), "should find 'unexported' definition");
        assert!(defs[0].is_definition());
    }

    /// Helper: search for an Elixir definition by name in a code snippet.
    fn elixir_find(code: &str, name: &str) -> Vec<Hit> {
        let ts_lang = tilth_core::lang::outline_language(tilth_core::types::Lang::Elixir).unwrap();
        let lines = code.lines().count() as u32;
        ts_defs(
            std::path::Path::new("test.ex"),
            name,
            &ts_lang,
            tilth_core::types::Lang::Elixir,
            code,
            lines,
            SystemTime::now(),
        )
    }

    #[test]
    fn elixir_definitions_detected() {
        let code = r#"defmodule MyApp.Greeter do
  @type t :: %{name: String.t()}

  def hello(name) do
    "Hello, #{name}!"
  end

  defp private_helper(x), do: x + 1

  defmacro my_macro(expr) do
    quote do: unquote(expr)
  end
end
"#;
        // Dotted module name
        let defs = elixir_find(code, "MyApp.Greeter");
        assert!(!defs.is_empty(), "should find 'MyApp.Greeter' module def");
        assert!(defs[0].is_definition());

        // Public function (block form with parens)
        assert!(
            !elixir_find(code, "hello").is_empty(),
            "should find 'hello'"
        );

        // Private function (keyword form: `, do:`)
        assert!(
            !elixir_find(code, "private_helper").is_empty(),
            "should find 'private_helper'"
        );

        // Macro
        assert!(
            !elixir_find(code, "my_macro").is_empty(),
            "should find 'my_macro'"
        );
    }

    #[test]
    fn elixir_guard_clause_definitions() {
        let code = r"defmodule Guards do
  def safe_div(a, b) when b != 0 do
    a / b
  end

  defp checked(x) when is_integer(x), do: x

  defguard is_positive(x) when x > 0
end
";
        // Guard clause with `when` — block form
        assert!(
            !elixir_find(code, "safe_div").is_empty(),
            "should find 'safe_div' with guard clause"
        );

        // Guard clause with `when` — keyword form
        assert!(
            !elixir_find(code, "checked").is_empty(),
            "should find 'checked' with guard clause"
        );

        // defguard
        assert!(
            !elixir_find(code, "is_positive").is_empty(),
            "should find 'is_positive' defguard"
        );
    }

    #[test]
    fn elixir_multi_clause_and_no_arg() {
        let code = r#"defmodule Dispatch do
  def handle(:ok), do: :success
  def handle(:error), do: :failure

  def version, do: "1.0"
end
"#;
        // Multi-clause: both clauses should be found
        let defs = elixir_find(code, "handle");
        assert!(
            defs.len() >= 2,
            "should find both 'handle' clauses, got {}: {defs:?}",
            defs.len()
        );

        // No-arg function (bare identifier, no parens)
        assert!(
            !elixir_find(code, "version").is_empty(),
            "should find no-arg 'version'"
        );
    }

    #[test]
    fn elixir_protocol_impl_exception() {
        let code = r"defprotocol Printable do
  @callback format(t) :: String.t()
  def to_string(data)
end

defimpl Printable, for: User do
  def to_string(user), do: user.name
end

defmodule MyError do
  defexception [:message, :code]
end
";
        // Protocol + defimpl: both indexed under the protocol name "Printable"
        let defs = elixir_find(code, "Printable");
        assert!(
            defs.len() >= 2,
            "should find both defprotocol and defimpl for 'Printable', got {}",
            defs.len()
        );

        // defexception
        assert!(
            !elixir_find(code, "defexception").is_empty(),
            "should find 'defexception'"
        );

        // Module containing exception
        assert!(
            !elixir_find(code, "MyError").is_empty(),
            "should find 'MyError' module"
        );
    }

    #[test]
    fn elixir_delegate_and_nested_modules() {
        let code = r"defmodule Outer do
  defdelegate count(list), to: Enum

  defmodule Inner do
    def nested_func, do: :ok
  end
end
";
        // defdelegate
        assert!(
            !elixir_find(code, "count").is_empty(),
            "should find 'count' defdelegate"
        );

        // Nested module
        assert!(
            !elixir_find(code, "Inner").is_empty(),
            "should find nested 'Inner' module"
        );
    }

    fn md_find(content: &str, query: &str) -> Vec<Hit> {
        let lines = content.lines().count() as u32;
        find_defs_markdown_buf(
            std::path::Path::new("test.md"),
            query,
            content,
            lines,
            SystemTime::now(),
        )
    }

    #[test]
    fn markdown_heading_named_for_query_matches() {
        let content = "# Intro\n\n## parseCitations\n\nProse.\n";
        let defs = md_find(content, "parseCitations");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].line, 3);
        assert!(defs[0].is_definition());
        assert_eq!(defs[0].weight(), 30);
    }

    #[test]
    fn markdown_heading_levels_one_through_six() {
        for level in 1..=6 {
            let hashes = "#".repeat(level);
            let content = format!("{hashes} parseCitations\n");
            assert_eq!(md_find(&content, "parseCitations").len(), 1, "h{level}");
        }
        // h7 is not a heading
        assert!(md_find("####### parseCitations\n", "parseCitations").is_empty());
    }

    #[test]
    fn markdown_heading_without_query_does_not_match() {
        let content = "## Other section\n\n## Another heading\n";
        assert!(md_find(content, "parseCitations").is_empty());
    }

    #[test]
    fn markdown_substring_inside_word_does_not_match() {
        // query "func" must not match "function" — that's the maintainer's
        // word-boundary concern. Same for "factor" inside "refactoring".
        assert!(md_find("## function pointers\n", "func").is_empty());
        assert!(md_find("## refactoring guidelines\n", "factor").is_empty());
        assert!(md_find("## getCitationsBatch\n", "Citations").is_empty());
    }

    #[test]
    fn markdown_whole_word_in_phrase_matches() {
        // Whole-word match anywhere in the heading text is a definition —
        // a heading like `## How parseCitations works` IS naming the symbol.
        let defs = md_find("## How parseCitations works\n", "parseCitations");
        assert_eq!(defs.len(), 1);
    }

    #[test]
    fn markdown_query_with_hyphen_matches() {
        // Tracking-doc identifiers like `GUM-1732` must match. The hyphen
        // is part of the query; word-boundary check applies only at the ends.
        let defs = md_find("## GUM-1732: Cost attribution\n", "GUM-1732");
        assert_eq!(defs.len(), 1);
    }

    #[test]
    fn markdown_code_block_lines_do_not_match() {
        // Fenced code block — line is not an ATX heading, even though
        // the text contains `function parseCitations`.
        let content = "## Real heading\n\n```ts\nfunction parseCitations() {}\n```\n";
        let defs = md_find(content, "parseCitations");
        assert!(defs.is_empty(), "fenced-code mention is not a definition");

        // Indented code block (4+ space indent) — a `## ...` line indented
        // 4 spaces is a code block per CommonMark, not a heading.
        let content = "Intro.\n\n    ## parseCitations\n";
        assert!(
            md_find(content, "parseCitations").is_empty(),
            "4-space-indented `## foo` is a code block, not a heading"
        );
    }

    #[test]
    fn markdown_heading_with_up_to_three_space_indent_matches() {
        // 0-3 space indents are valid ATX headings per CommonMark.
        for indent in 0..=3 {
            let content = format!("{}## parseCitations\n", " ".repeat(indent));
            assert_eq!(
                md_find(&content, "parseCitations").len(),
                1,
                "indent {indent} should be a heading"
            );
        }
    }

    #[test]
    fn markdown_heading_with_trailing_hashes_matches() {
        // ATX allows optional trailing `#`s — strip them before matching.
        assert_eq!(md_find("## parseCitations ##\n", "parseCitations").len(), 1);
        assert_eq!(
            md_find("### parseCitations ###\n", "parseCitations").len(),
            1
        );
    }

    #[test]
    fn markdown_hashes_without_space_are_not_headings() {
        // `##foo` (no space after `#`s) is not a heading.
        assert!(md_find("##parseCitations\n", "parseCitations").is_empty());
    }

    #[test]
    fn markdown_section_span_runs_to_next_same_level_heading() {
        // `## parseCitations` body ends at the next `## ...` (same level).
        // The blank line on line 4 (between body and next heading) is
        // trimmed, so the span ends at line 3.
        let content = "\
## parseCitations

Body line.

## Other section

Unrelated.
";
        let defs = md_find(content, "parseCitations");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].line, 1);
        assert_eq!(defs[0].range(), Some((1, 3)));
    }

    #[test]
    fn markdown_section_span_runs_to_higher_level_heading() {
        // A `## ...` ends a sub-section under `### parseCitations` because
        // the outer heading is higher level (smaller hash count). The blank
        // line preceding `## Outer two` is trimmed.
        let content = "\
## Outer

### parseCitations

Body.

## Outer two
";
        let defs = md_find(content, "parseCitations");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].line, 3);
        assert_eq!(defs[0].range(), Some((3, 5)));
    }

    #[test]
    fn markdown_section_span_skips_deeper_subheadings() {
        // A `### ...` does NOT end the enclosing `## parseCitations`
        // section — only same-or-higher-level headings do.
        let content = "\
## parseCitations

Lead-in.

### Detail

Subprose.

## Next
";
        let defs = md_find(content, "parseCitations");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].line, 1);
        assert_eq!(defs[0].range(), Some((1, 7)));
    }

    #[test]
    fn markdown_section_span_runs_to_eof_when_no_following_heading() {
        let content = "\
## parseCitations

Body to end.
";
        let defs = md_find(content, "parseCitations");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].line, 1);
        // Three content lines; trailing newline does not produce a 4th.
        assert_eq!(defs[0].range(), Some((1, 3)));
    }

    #[test]
    fn markdown_section_span_handles_heading_with_no_body() {
        // Adjacent headings: span is just the heading line itself.
        let content = "\
## parseCitations
## Other
";
        let defs = md_find(content, "parseCitations");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].line, 1);
        assert_eq!(defs[0].range(), Some((1, 1)));
    }

    #[test]
    fn symbol_cap_keeps_low_weight_code_before_markdown_headings() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("definitions.js"),
            "export const fooBar = () => 1;\n",
        )
        .expect("write code");
        let docs = dir.path().join("fooBar.md");
        let sections = "## fooBar option\n\nExplanation.\n\n".repeat(12);
        std::fs::write(&docs, sections).expect("write docs");

        let result = search(
            "fooBar",
            Walk::new(dir.path(), WalkConfig::default()),
            None,
            false,
        )
        .expect("search");
        assert_eq!(result.candidates, 1);
        assert_eq!(result.definitions, 13);
        assert_eq!(result.matches.len(), MAX_MATCHES);
        assert!(result.matches[0].path.ends_with("definitions.js"));
        assert!(result.matches[0].is_definition());
        assert!(result.matches[0].weight() < 60);
        assert!(result.matches[1..]
            .iter()
            .all(|m| m.path == docs && m.is_definition()));
    }

    #[test]
    fn stratify_for_display_keeps_code_defs_above_doc_defs() {
        // When the cap drops matches, real code defs must keep their slots
        // and those of tests, then doc-heading defs slide below them. Rank
        // order within each stratum is preserved by the stable sort.
        let mk = |path: &str, line: u32, kind: HitKind| {
            Hit::new(
                Path::new(path),
                line,
                "",
                false,
                100,
                SystemTime::now(),
                kind,
            )
        };
        let def = |weight| HitKind::Definition {
            name: String::new(),
            range: None,
            weight,
        };
        let heading = || HitKind::Heading {
            name: String::new(),
            section: (1, 1),
        };

        // Pre-cap order (after rank::sort): doc def, test def, code def, doc
        // def, code def, usage.
        let mut matches = vec![
            mk("a.md", 1, heading()),      // doc def — high relevance
            mk("tests/a.rs", 6, def(100)), // def in a test file
            mk("a.js", 2, def(40)),        // low-weight code def
            mk("a.md", 3, heading()),      // doc def
            mk("a.rs", 4, def(70)),        // code def
            mk("a.md", 5, HitKind::Usage),
        ];
        matches.sort_by_key(|m| stratum_for_display(m, Path::new("")));

        // Code defs first (stable order: line 2 before line 4), then the
        // test's, then doc defs (line 1 before line 3), then the usage.
        let lines: Vec<u32> = matches.iter().map(|m| m.line).collect();
        assert_eq!(lines, vec![2, 4, 6, 1, 3, 5]);

        // Truncate-to-2 should keep both code defs, drop both doc defs.
        matches.truncate(2);
        assert!(
            matches
                .iter()
                .all(|m| m.path.extension().is_some_and(|e| e != "md")),
            "displayed slice after cap must be all code defs, got {:?}",
            matches.iter().map(Hit::weight).collect::<Vec<_>>()
        );
    }

    /// What the project's code declares comes before a body in a test, which
    /// ranks higher by weight, whatever the query's name. A definition only a
    /// test holds still comes before a use of it in the code.
    #[test]
    fn a_definition_in_a_test_file_comes_between_the_code_s_and_the_usages() {
        let dir = tempfile::tempdir().expect("tempdir");
        for (file, text) in [
            (
                "src/Namer.java",
                "interface Namer {\n  String inspect();\n  String rename();\n}\n",
            ),
            (
                "src/User.java",
                "class User {\n  void go(Namer n) { n.inspect(); n.rename(); n.helper(); }\n}\n",
            ),
            (
                "test/NamerCheck.java",
                "class NamerCheck {\n  public String inspect() { return null; }\n  public String rename() { return null; }\n  void helper() {}\n}\n",
            ),
        ] {
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).expect("create dir");
            std::fs::write(path, text).expect("write fixture");
        }

        for (query, expected) in [
            (
                "inspect",
                &["Namer.java", "NamerCheck.java", "User.java"][..],
            ),
            ("rename", &["Namer.java", "NamerCheck.java", "User.java"]),
            ("helper", &["NamerCheck.java", "User.java"]),
        ] {
            let walk = Walk::new(dir.path(), WalkConfig::default());
            let result = search(query, walk, None, false).expect("search");
            let files: Vec<&str> = result
                .matches
                .iter()
                .map(|m| m.path.file_name().unwrap().to_str().unwrap())
                .collect();
            assert_eq!(files, expected, "{query}");
        }
    }

    /// The display stratum and the definition shape must agree on a line the
    /// keyword heuristic would call a definition. In a grammarless code file
    /// it is one (stratum 0); in Markdown the heuristic never runs, so the
    /// same line is a usage (3) and only the heading defines (2).
    #[test]
    fn a_definition_shaped_line_in_markdown_is_a_usage_below_its_heading() {
        let dir = tempfile::tempdir().expect("tempdir");
        let files = [
            ("Makefile", "var parseThing = 1\n"),
            ("lib.rs", "fn parseThing() {}\n"),
            ("notes.md", "# parseThing\n\nfunction parseThing() {}\n"),
        ];
        for (name, text) in files {
            std::fs::write(dir.path().join(name), text).expect("write fixture");
        }

        let result = search(
            "parseThing",
            Walk::new(dir.path(), WalkConfig::default()),
            None,
            false,
        )
        .expect("search");
        let mut strata: Vec<(String, u32, u8)> = result
            .matches
            .iter()
            .map(|m| {
                let name = m.path.file_name().expect("file name").to_str().unwrap();
                (name.to_owned(), m.line, stratum_for_display(m, dir.path()))
            })
            .collect();
        strata.sort();
        assert_eq!(
            strata,
            [
                ("Makefile".to_string(), 1, 0),
                ("lib.rs".to_string(), 1, 0),
                ("notes.md".to_string(), 1, 2),
                ("notes.md".to_string(), 3, 3),
            ]
        );
    }

    /// The old walkers quit on a shared counter (50 definitions, 30 usages),
    /// so the total was however far the threads got: "10 of 48" for a symbol
    /// with 685 hits, and a different number on each run. 80 files with one
    /// definition and two usages each are well past both thresholds.
    #[test]
    fn symbol_totals_are_exact_and_identical_across_runs() {
        let dir = tempfile::tempdir().expect("tempdir");
        for i in 0..80 {
            std::fs::write(
                dir.path().join(format!("f{i:02}.rs")),
                format!("pub fn exact_needle_{i}() {{}}\nfn exact_needle() {{}}\nfn user_{i}() {{ exact_needle(); exact_needle(); }}\n"),
            )
            .expect("write");
        }
        let first = search(
            "exact_needle",
            Walk::new(dir.path(), WalkConfig::default()),
            None,
            false,
        )
        .expect("search");
        assert_eq!(first.definitions, 80, "every definition is counted");
        assert_eq!(first.usages, 80, "every usage line is counted");
        assert_eq!(first.total_found, 160);
        assert_eq!(
            first.facet_totals.iter().sum::<usize>(),
            160,
            "facet totals add up to the exact total"
        );
        let shown = |r: &SearchResult| -> Vec<(PathBuf, u32)> {
            r.matches.iter().map(|m| (m.path.clone(), m.line)).collect()
        };
        for _ in 0..4 {
            let again = search(
                "exact_needle",
                Walk::new(dir.path(), WalkConfig::default()),
                None,
                false,
            )
            .expect("search");
            assert_eq!(again.total_found, first.total_found);
            assert_eq!(shown(&again), shown(&first), "same matches every run");
        }
    }

    /// A C `typedef struct Foo { … } Foo;` on one line is two grammar nodes
    /// of one definition, at one line and range: one hit, counted once.
    #[test]
    fn two_nodes_of_one_definition_are_one_hit() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("a.c"),
            "typedef struct Foo { int a; } Foo;\nint use_it(Foo *f);\n",
        )
        .expect("write");
        let result = search(
            "Foo",
            Walk::new(dir.path(), WalkConfig::default()),
            None,
            false,
        )
        .expect("search");
        let lines: Vec<u32> = result.matches.iter().map(|m| m.line).collect();
        assert_eq!(lines, [1, 2]);
        assert_eq!(
            (result.total_found, result.definitions, result.usages),
            (2, 1, 1)
        );
        assert_eq!(result.facet_totals.iter().sum::<usize>(), 2);
    }

    /// Search files a usage under `## Tests` by the rule grok and ranking
    /// use: `greet.test.ts` is a test though its lines hold no test marker,
    /// and a `tests` directory above the scope makes nothing a test.
    #[test]
    fn search_files_usages_by_the_test_file_rule() {
        let dir = tempfile::tempdir().expect("tempdir");
        let scope = dir.path().join("tests").join("proj");
        std::fs::create_dir_all(scope.join("src")).expect("mkdir");
        for (name, body) in [
            ("greet.ts", "export function greet() {}\n"),
            ("app.ts", "greet();\ngreet();\ngreet();\n"),
            ("greet.test.ts", "greet();\ngreet();\n"),
        ] {
            std::fs::write(scope.join("src").join(name), body).expect("write");
        }
        let found = search(
            "greet",
            Walk::new(&scope, WalkConfig::default()),
            None,
            false,
        )
        .expect("search");
        assert_eq!(
            found.facet_totals[crate::types::FacetKind::Tests as usize],
            2
        );
    }

    /// The collection bound must be invisible in the result: at the
    /// production bound and with no bound, the totals, the facet totals and
    /// the matches shown are the same. A bound of one shows it is live.
    #[test]
    fn collection_bound_does_not_change_the_result() {
        let dir = tempfile::tempdir().expect("tempdir");
        for f in 0..6 {
            // Comment mentions rank below a call, and the call is the last
            // line, so keeping a file's first matches instead of its best
            // would drop it.
            let mut body = String::new();
            if f % 2 == 0 {
                body.push_str("pub fn bound_probe() {}\n");
            }
            for i in 0..13 {
                let _ = writeln!(body, "// bound_probe note {i}");
            }
            body.push_str("fn user() { bound_probe(); }\n");
            let sub = dir.path().join(format!("pkg{f}"));
            std::fs::create_dir(&sub).expect("mkdir");
            std::fs::write(sub.join("lib.rs"), body).expect("write");
        }
        let key = |r: &SearchResult| -> Vec<(PathBuf, u32, bool)> {
            r.matches
                .iter()
                .map(|m| (m.path.clone(), m.line, m.is_definition()))
                .collect()
        };
        let run = |cap| {
            search_capped(
                "bound_probe",
                Walk::new(dir.path(), WalkConfig::default()),
                None,
                10,
                cap,
            )
            .unwrap()
        };
        let bounded = run(10);
        let unbounded = run(usize::MAX);
        assert_eq!(bounded.total_found, 87);
        assert!(
            bounded
                .matches
                .iter()
                .any(|m| m.text.starts_with("fn user()")),
            "a file's best usage is its last line"
        );
        assert_eq!(bounded.total_found, unbounded.total_found);
        assert_eq!(bounded.definitions, 3);
        assert_eq!(key(&bounded), key(&unbounded));
        assert_eq!(
            format!("{:?}", bounded.facet_totals),
            format!("{:?}", unbounded.facet_totals)
        );
        let one = run(1);
        assert_eq!(one.matches.len(), 1, "one match is kept");
        assert_eq!(
            (&one.matches[0].path, one.matches[0].line),
            (&bounded.matches[0].path, bounded.matches[0].line),
            "the best one"
        );
        assert_eq!(one.total_found, 87, "and the count stays exact");
    }

    #[test]
    fn full_flag_raises_match_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let scope = dir.path();

        // Create 15 Rust files each defining WidelyUsedThing.
        for i in 0..15 {
            let path = scope.join(format!("file_{i:02}.rs"));
            std::fs::write(&path, "pub fn WidelyUsedThing() {}\n").expect("write");
        }

        let result_default = search(
            "WidelyUsedThing",
            Walk::new(scope, WalkConfig::default()),
            None,
            false,
        )
        .expect("search default");
        let result_full = search(
            "WidelyUsedThing",
            Walk::new(scope, WalkConfig::default()),
            None,
            true,
        )
        .expect("search full");

        // Default cap is 10 — should not exceed it.
        assert!(
            result_default.matches.len() <= 10,
            "default: expected ≤10 matches, got {}",
            result_default.matches.len()
        );
        // Full cap is 100 — all 15 definitions should be visible.
        assert!(
            result_full.matches.len() > 10,
            "full: expected >10 matches, got {}",
            result_full.matches.len()
        );
        // total_found is measured pre-truncation and should be equal.
        assert_eq!(
            result_default.total_found, result_full.total_found,
            "total_found must be the same regardless of full flag"
        );
    }

    /// Search the Go declarations fixture end to end and return every match
    /// on `line`.
    fn go_fixture_matches_on_line(query: &str, line: u32) -> Vec<Hit> {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("main.go"),
            tilth_core::lang::go::GO_DECLARATIONS_FIXTURE,
        )
        .expect("write fixture");
        let result = search(
            query,
            Walk::new(dir.path(), WalkConfig::default()),
            None,
            false,
        )
        .expect("search");
        result
            .matches
            .into_iter()
            .filter(|m| m.line == line)
            .collect()
    }

    #[test]
    fn go_type_and_grouped_const_are_definitions() {
        // `type Server struct` (line 9) and `StatusActive` inside the grouped
        // `const ( ... )` block (line 4) are definitions, each ranged to its
        // own spec, with no leftover usage match on the same line.
        for (query, line) in [("Server", 9), ("StatusActive", 4)] {
            let on_line = go_fixture_matches_on_line(query, line);
            assert_eq!(
                on_line.len(),
                1,
                "{query}: expected one match on line {line}, got {on_line:?}"
            );
            let m = &on_line[0];
            assert!(
                m.is_definition(),
                "{query} on line {line} must be a definition"
            );
            assert_eq!(m.range(), Some((line, line)), "{query} range");
        }
    }

    /// Find Go definitions of `name` in `code` with the tree-sitter walker.
    fn go_find(code: &str, name: &str) -> Vec<Hit> {
        let ts_lang = tilth_core::lang::outline_language(tilth_core::types::Lang::Go).unwrap();
        ts_defs(
            std::path::Path::new("main.go"),
            name,
            &ts_lang,
            tilth_core::types::Lang::Go,
            code,
            code.lines().count() as u32,
            SystemTime::now(),
        )
    }

    #[test]
    fn go_package_level_declarations_detected() {
        let code = tilth_core::lang::go::GO_DECLARATIONS_FIXTURE;
        for (name, line) in [
            ("StatusInactive", 5),
            ("Version", 7),
            ("GlobalCounter", 8),
            ("NewServer", 10),
        ] {
            let defs = go_find(code, name);
            assert_eq!(
                defs.len(),
                1,
                "{name}: expected one definition, got {defs:?}"
            );
            assert_eq!(defs[0].line, line, "{name} definition line");
        }
    }

    #[test]
    fn go_multi_name_specs_define_every_name() {
        // `var y, z = 1, 2` and `const A, B = 1, 2` bind each name, and a
        // `type ( ... )` group defines each of its types.
        let code = "package p

const A, B = 1, 2

var (
\tx int
\ty, z = 1, 2
)

type (
\tID int
\tAlias = string
)
";
        for (name, line) in [
            ("A", 3),
            ("B", 3),
            ("x", 6),
            ("y", 7),
            ("z", 7),
            ("ID", 11),
            ("Alias", 12),
        ] {
            let defs = go_find(code, name);
            assert_eq!(
                defs.len(),
                1,
                "{name}: expected one definition, got {defs:?}"
            );
            assert_eq!(defs[0].line, line, "{name} definition line");
        }
    }

    #[test]
    fn go_function_local_declarations_are_not_definitions() {
        // Only package-level declarations are definitions. A `var`, `const` or
        // `type` inside a function body is local to that function.
        let code = "package p

func run() {
\tvar local = 1
\tconst limit = 2
\ttype pair struct{}
\t_ = local
}
";
        for name in ["local", "limit", "pair"] {
            assert!(
                go_find(code, name).is_empty(),
                "{name} is function-local and must not be a definition"
            );
        }
        assert_eq!(go_find(code, "run").len(), 1, "run is a definition");
    }

    /// Search `fixture`, written to `file`, for `query` end to end and return
    /// the line of every definition found, sorted. Fails if a definition's
    /// name is not the bare query.
    fn definition_lines(file: &str, fixture: &str, query: &str) -> Vec<u32> {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join(file), fixture).expect("write fixture");
        let result = search(
            query,
            Walk::new(dir.path(), WalkConfig::default()),
            None,
            false,
        )
        .expect("search");
        let mut lines: Vec<u32> = result
            .matches
            .iter()
            .filter(|m| m.is_definition())
            .inspect(|m| assert_eq!(m.name(), Some(query), "{query} name"))
            .map(|m| m.line)
            .collect();
        lines.sort_unstable();
        lines
    }

    #[test]
    fn c_definitions_are_found_by_their_bare_name() {
        // Each function is a definition on its own line, whatever wraps the
        // name: a plain, pointer, or function-pointer return type. The
        // prototype of `add` (line 9) is not a definition, nor is the forward
        // `struct point;` (line 3) or the bodiless `struct point` return type
        // of `origin` (line 17).
        let fixture = tilth_core::lang::c::C_DEFINITIONS_FIXTURE;
        for (query, expected) in [
            ("add", vec![11]),
            ("make", vec![14]),
            ("label", vec![15]),
            ("pick", vec![16]),
            ("origin", vec![17]),
            ("main", vec![18]),
            ("point", vec![4]),
            ("number", vec![5]),
            ("color", vec![6]),
            ("point_t", vec![7]),
            ("compare_fn", vec![8]),
        ] {
            assert_eq!(
                definition_lines("shapes.c", fixture, query),
                expected,
                "{query}: definition lines"
            );
        }
    }

    #[test]
    fn c_function_definition_spans_its_body() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("shapes.c"),
            tilth_core::lang::c::C_DEFINITIONS_FIXTURE,
        )
        .expect("write fixture");
        let result = search(
            "add",
            Walk::new(dir.path(), WalkConfig::default()),
            None,
            false,
        )
        .expect("search");
        let def = result
            .matches
            .iter()
            .find(|m| m.is_definition())
            .expect("add has a definition");
        assert_eq!(def.range(), Some((11, 13)));
        assert_eq!(
            def.weight(),
            100,
            "a function ranks as a primary definition"
        );
    }

    #[test]
    fn cpp_definitions_are_found_by_their_bare_name() {
        // In-class methods, out-of-class `Type::name` definitions, functions
        // in nested namespaces, templates and their specialisations, and
        // `extern "C"` functions are definitions under their bare name, and
        // so are members declared in a class without a body (lines 4, 8).
        // The namespace-level prototype (line 14) and the forward
        // `class Forward;` (line 12) are not. A constructor defines its
        // class's name too (lines 4, 10).
        let fixture = tilth_core::lang::cpp::CPP_DEFINITIONS_FIXTURE;
        for (query, expected) in [
            ("ref", vec![1]),
            ("Shape", vec![2, 4, 10]),
            ("area", vec![6]),
            ("sides", vec![8, 11]),
            ("Forward", vec![]),
            ("geo", vec![13]),
            ("helper", vec![15]),
            ("biggest", vec![16, 21]),
            ("Box", vec![17]),
            ("volume", vec![18]),
            ("c_entry", vec![22]),
            ("Size", vec![23]),
            ("Mode", vec![24]),
        ] {
            assert_eq!(
                definition_lines("shapes.cpp", fixture, query),
                expected,
                "{query}: definition lines"
            );
        }
    }

    #[test]
    fn cpp_destructor_and_operator_definitions_keep_their_spelling() {
        // `~Shape` and `operator==` are not words the usage regex can match, so
        // check the definition walker directly.
        let code = tilth_core::lang::cpp::CPP_DEFINITIONS_FIXTURE;
        let ts_lang = tilth_core::lang::outline_language(tilth_core::types::Lang::Cpp).unwrap();
        for (name, line) in [("~Shape", 5), ("operator==", 7)] {
            let defs = ts_defs(
                std::path::Path::new("shapes.cpp"),
                name,
                &ts_lang,
                tilth_core::types::Lang::Cpp,
                code,
                code.lines().count() as u32,
                SystemTime::now(),
            );
            let lines: Vec<u32> = defs.iter().map(|m| m.line).collect();
            assert_eq!(lines, vec![line], "{name}: definition lines");
        }
    }

    #[test]
    fn csharp_method_in_namespaced_class_is_a_definition() {
        // A namespace adds no nesting of its own, so a method in a class in a
        // namespace is found like a method in a top-level class.
        let code = "namespace App {\n  public class Svc {\n    public void Run() {}\n  }\n}\n";
        assert_eq!(definition_lines("Svc.cs", code, "Svc"), vec![2]);
        assert_eq!(definition_lines("Svc.cs", code, "Run"), vec![3]);
    }

    /// Assert that each `(query, lines)` pair finds definitions on exactly
    /// those lines of `fixture`, written to `file`. An empty list means the
    /// query has usages only.
    fn assert_definitions(file: &str, fixture: &str, cases: &[(&str, &[u32])]) {
        for (query, expected) in cases {
            assert_eq!(
                definition_lines(file, fixture, query),
                expected.to_vec(),
                "{file}: definition lines of {query}"
            );
        }
    }

    /// Search `fixture`, written to `file`, and return the range of the one
    /// definition of `query`.
    fn definition_range(file: &str, fixture: &str, query: &str) -> Option<(u32, u32)> {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join(file), fixture).expect("write fixture");
        let result = search(
            query,
            Walk::new(dir.path(), WalkConfig::default()),
            None,
            false,
        )
        .expect("search");
        let defs: Vec<&Hit> = result
            .matches
            .iter()
            .filter(|m| m.is_definition())
            .collect();
        assert_eq!(
            defs.len(),
            1,
            "{query}: expected one definition, got {defs:?}"
        );
        defs[0].range()
    }

    #[test]
    fn ruby_classes_modules_and_methods_are_definitions() {
        // Instance methods, `def self.` methods, and the classes and modules
        // that hold them, whether a class sits in a module or not.
        let code = "module Shop
  class Store
    def save
      1
    end

    def self.build
      new
    end
  end
end

module Util
  def self.slugify(s)
    s
  end
end

class Plain
  def run
  end
end
";
        assert_definitions(
            "shop.rb",
            code,
            &[
                ("Shop", &[1]),
                ("Store", &[2]),
                ("save", &[3]),
                ("build", &[7]),
                ("Util", &[13]),
                ("slugify", &[14]),
                ("Plain", &[19]),
                ("run", &[20]),
            ],
        );
    }

    #[test]
    fn members_of_wrapped_and_namespaced_types_are_definitions() {
        // `export`, `export default`, decorators and `namespace` wrap a
        // declaration without nesting it, so the members inside are found
        // like the members of a bare top-level class.
        let ts = "export class Exported {
  method() {}
  static make() {}
}
export default class Fallback {
  render() {}
}
namespace Space {
  export function inSpace() {}
}
@Component({})
export class Widget {
  @Input() decorated() {}
}
";
        assert_definitions(
            "app.ts",
            ts,
            &[
                ("Exported", &[1]),
                ("method", &[2]),
                ("make", &[3]),
                ("Fallback", &[5]),
                ("render", &[6]),
                ("Space", &[8]),
                ("inSpace", &[9]),
                ("Widget", &[12]),
                ("decorated", &[13]),
            ],
        );

        let py = "@decorator
def top():
    pass

class Service:
    @property
    def prop(self):
        pass

    @classmethod
    def build(cls):
        pass
";
        assert_definitions(
            "svc.py",
            py,
            &[("top", &[2]), ("prop", &[7]), ("build", &[11])],
        );

        let rs = "mod a {
    mod b {
        mod c {
            pub fn deep() {}
        }
    }
}
";
        assert_definitions("lib.rs", rs, &[("deep", &[4])]);
    }

    #[test]
    fn members_of_nested_types_are_definitions() {
        // A type's body adds no nesting of its own, so a method of a nested
        // class is found like a method of a top-level one.
        let java = "class Outer {
  static class Inner {
    void innerMethod() {}
  }
}
";
        assert_definitions(
            "Outer.java",
            java,
            &[("Inner", &[2]), ("innerMethod", &[3])],
        );

        let py = "class Model:
    class Meta:
        def options(self):
            pass
";
        assert_definitions("model.py", py, &[("Meta", &[2]), ("options", &[3])]);

        let kt = "class Outer {
  companion object {
    fun create() {}
  }
}
";
        assert_definitions("Outer.kt", kt, &[("create", &[3])]);

        let ex = "defmodule Outer do
  defmodule Inner do
    def nested_func, do: :ok
  end
end
";
        assert_definitions("outer.ex", ex, &[("Inner", &[2]), ("nested_func", &[3])]);
    }

    #[test]
    fn a_wrapped_declaration_is_one_definition() {
        // The wrapper (`export`, a decorator) is not a second definition of
        // the name it wraps. The range covers an `export` and the decorators
        // before it, in TypeScript and Python alike.
        let ts = "export function once() {}\n@Component({})\nexport class Widget {\n}\n";
        assert_definitions("app.ts", ts, &[("once", &[1]), ("Widget", &[3])]);
        assert_eq!(definition_range("app.ts", ts, "Widget"), Some((2, 4)));

        let py = "@decorator\n@other\ndef top():\n    pass\n";
        assert_definitions("svc.py", py, &[("top", &[3])]);
        assert_eq!(definition_range("svc.py", py, "top"), Some((1, 4)));
    }

    #[test]
    fn function_locals_are_not_definitions() {
        // A variable declared in a function body is local to it, however the
        // function is wrapped. The same declaration at file or type scope is
        // a definition.
        let ts = "export function exported() {
  const local = 1;
}
function plain() {
  let other = 2;
}
export const top = () => {
  const inArrow = 3;
};
class K {
  method() {
    const inMethod = 4;
  }
}
";
        assert_definitions(
            "app.ts",
            ts,
            &[
                ("exported", &[1]),
                ("local", &[]),
                ("plain", &[4]),
                ("other", &[]),
                ("top", &[7]),
                ("inArrow", &[]),
                ("inMethod", &[]),
            ],
        );

        let sh = "setup() {\n  local local_var=1\n}\nGLOBAL=2\n";
        assert_definitions("run.sh", sh, &[("local_var", &[]), ("GLOBAL", &[4])]);

        let kt = "val topLevel = 1\nfun f() {\n  val localVal = 2\n}\n";
        assert_definitions("A.kt", kt, &[("topLevel", &[1]), ("localVal", &[])]);

        let rs = "const TOP: i32 = 1;
fn f() {
    const LOCAL: i32 = 2;
}
struct S;
impl S {
    const ASSOC: i32 = 3;
}
";
        assert_definitions(
            "lib.rs",
            rs,
            &[("TOP", &[1]), ("LOCAL", &[]), ("ASSOC", &[7])],
        );
    }

    #[test]
    fn abstract_classes_and_their_members_are_definitions() {
        let code = "abstract class Shape {
  abstract area(): number;
  describe() {}
}
export abstract class Base {}
export default abstract class Fallback {}
";
        for file in ["shape.ts", "shape.tsx"] {
            assert_definitions(
                file,
                code,
                &[
                    ("Shape", &[1]),
                    ("area", &[2]),
                    ("describe", &[3]),
                    ("Base", &[5]),
                    ("Fallback", &[6]),
                ],
            );
        }
    }

    #[test]
    fn declarations_of_every_language_are_definitions() {
        // One line per declaration kind the 17-language probe found reported
        // as a usage. A member declared without a body (a trait or
        // interface method) is a definition, as Java's and C#'s already are;
        // only C and C++ prototypes, which repeat a definition found
        // elsewhere, are not.
        let rs = "macro_rules! shout { () => {} }
pub union Bits { a: u32 }
pub trait Speak {
    fn required(&self);
}
";
        assert_definitions(
            "lib.rs",
            rs,
            &[("shout", &[1]), ("Bits", &[2]), ("required", &[4])],
        );

        let ts = "interface Api {\n  call(): void;\n}\ndeclare function ambient(): void;\n";
        assert_definitions("api.ts", ts, &[("call", &[2]), ("ambient", &[4])]);

        let go = "package p\n\ntype Reader interface {\n\tRead() error\n}\n";
        assert_definitions("r.go", go, &[("Reader", &[3]), ("Read", &[4])]);

        let java = "record Point(int x) {}\n@interface Marker {}\n";
        assert_definitions("P.java", java, &[("Point", &[1]), ("Marker", &[2])]);

        let scala = "object Registry {\n  val limit = 1\n}\ntrait Plugin {\n  def run(): Unit\n}\n";
        assert_definitions(
            "a.scala",
            scala,
            &[
                ("Registry", &[1]),
                ("limit", &[2]),
                ("Plugin", &[4]),
                ("run", &[5]),
            ],
        );

        let c = "#define LIMIT 10\n#define MAX(a, b) ((a) > (b) ? (a) : (b))\n";
        assert_definitions("m.c", c, &[("LIMIT", &[1]), ("MAX", &[2])]);

        let cs = "namespace Shop {\n  public struct Price {}\n  public record Order(int Id);\n}\n";
        assert_definitions(
            "Shop.cs",
            cs,
            &[("Shop", &[1]), ("Price", &[2]), ("Order", &[3])],
        );

        let swift = "protocol Drawable {\n  func draw()\n}\n";
        assert_definitions("d.swift", swift, &[("Drawable", &[1]), ("draw", &[2])]);

        let kt = "class Account {\n  val balance = 0\n}\n";
        assert_definitions("A.kt", kt, &[("balance", &[2])]);

        let php = "<?php\nclass Config {\n  const VERSION = 1;\n}\n";
        assert_definitions("c.php", php, &[("VERSION", &[3])]);
    }

    /// Search `fixture`, written to `file`, for `query` and return the line
    /// of every definition found, sorted, with the result. Every definition
    /// must carry the bare name, whatever qualifies the query.
    fn qualified_search(file: &str, fixture: &str, query: &str) -> (Vec<u32>, SearchResult) {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join(file), fixture).expect("write fixture");
        let result = search(
            query,
            Walk::new(dir.path(), WalkConfig::default()),
            None,
            false,
        )
        .expect("search");
        let bare = tilth_core::search::scope::split_qualified(query).1;
        let mut lines: Vec<u32> = result
            .matches
            .iter()
            .filter(|m| m.is_definition())
            .inspect(|m| assert_eq!(m.name(), Some(bare), "{query} name"))
            .map(|m| m.line)
            .collect();
        lines.sort_unstable();
        (lines, result)
    }

    const RUST_TWO_RUNS: &str = "pub struct A;
pub struct B;

impl A {
    pub fn run(&self) -> u8 {
        1
    }
}

impl B {
    pub fn run(&self) -> u8 {
        2
    }
}

pub fn use_them(a: &A, b: &B) -> u8 {
    a.run() + B::run(b)
}
";

    #[test]
    fn a_qualified_name_finds_the_definition_its_owner_holds() {
        let cases: &[(&str, &str, &str, &[u32])] = &[
            ("m.rs", RUST_TWO_RUNS, "B::run", &[11]),
            ("m.rs", RUST_TWO_RUNS, "B.run", &[11]),
            ("m.rs", RUST_TWO_RUNS, "crate::m::A::run", &[5]),
            (
                "q.ts",
                "class Target { foo() { return 1; } }\nclass Other { foo() { return 2; } }\n",
                "Other.foo",
                &[2],
            ),
            (
                "ctx.go",
                "package gin\n\ntype Context struct{}\n\nfunc (c *Context) reset() {}\n\n\
                 func (r JSON) Render() error { return nil }\n\nfunc (r XML) Render() error { return nil }\n",
                "XML.Render",
                &[9],
            ),
            (
                "ctx.go",
                "package gin\n\ntype Context struct{}\n\nfunc (c *Context) reset() {}\n",
                "Context.reset",
                &[5],
            ),
            (
                "store.py",
                "class Store:\n    def get(self, key):\n        return key\n\n\
                 class Cache:\n    @property\n    def get(self):\n        return 1\n",
                "Cache.get",
                &[7],
            ),
            (
                "a.cpp",
                "struct A { int run(); };\nstruct B { int run(); };\n\
                 int A::run() { return 1; }\nint B::run() { return 2; }\n",
                "B::run",
                &[2, 4],
            ),
            (
                "shop.ex",
                "defmodule Shop do\n  def run, do: 1\nend\ndefmodule Cart do\n  def run, do: 2\nend\n",
                "Cart.run",
                &[5],
            ),
        ];
        for (file, fixture, query, expected) in cases {
            let (lines, result) = qualified_search(file, fixture, query);
            assert_eq!(lines, expected.to_vec(), "{file}: definitions of {query}");
            assert!(result.other_owners.is_empty(), "{query}: {result:?}");
        }
    }

    /// The literal text of a qualified name is still a usage of it.
    #[test]
    fn a_qualified_name_keeps_its_literal_usages() {
        let (lines, result) = qualified_search("m.rs", RUST_TWO_RUNS, "B::run");
        assert_eq!(lines, [11]);
        let usages: Vec<u32> = result
            .matches
            .iter()
            .filter(|m| !m.is_definition())
            .map(|m| m.line)
            .collect();
        assert_eq!(usages, [17]);
    }

    /// When no definition of the name has the owner asked for, the result
    /// says where the name is defined, so the next query can name one.
    #[test]
    fn a_qualified_name_with_no_such_owner_lists_the_owners_found() {
        let (lines, result) = qualified_search("m.rs", RUST_TWO_RUNS, "Gamma::run");
        assert_eq!(lines, Vec::<u32>::new());
        let found: Vec<(Option<&str>, u32)> = result
            .other_owners
            .iter()
            .map(|o| (o.owner.as_deref(), o.line))
            .collect();
        assert_eq!(found, [(Some("A"), 5), (Some("B"), 11)]);

        // Dotted text that names no definition stays a literal search.
        let py = "import os\n\ndef cache(key):\n    return os.path.join(\"c\", key)\n";
        let (lines, result) = qualified_search("c.py", py, "os.path.join");
        assert_eq!(lines, Vec::<u32>::new());
        assert_eq!(result.other_owners, Vec::new());
        assert_eq!(result.total_found, 1);
    }

    /// A decorated definition is one match, on the line that names it: the
    /// decorators above it are part of its range, and its name line is not
    /// a second, usage match.
    #[test]
    fn a_decorated_definition_is_found_on_its_name_line() {
        let ts =
            "@Injectable()\nclass Service {\n  @First()\n  method() {\n    return 1;\n  }\n}\n";
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("service.ts"), ts).expect("write");
        let result = search(
            "Service",
            Walk::new(dir.path(), WalkConfig::default()),
            None,
            false,
        )
        .expect("search");
        assert_eq!(result.matches.len(), 1, "{result:?}");
        let m = &result.matches[0];
        assert_eq!(
            (m.line, m.is_definition(), m.range()),
            (2, true, Some((1, 7)))
        );

        let java = "class S {\n  @Override\n  public void run() {}\n}\n";
        assert_definitions("S.java", java, &[("run", &[3])]);
    }

    #[test]
    fn a_generator_function_is_a_definition() {
        let js = "function* generate() {\n  yield 1;\n}\n";
        assert_definitions("g.js", js, &[("generate", &[1])]);
    }

    #[test]
    fn a_header_holding_cpp_is_searched_as_cpp() {
        // `.h` is shared by C and C++. A header with C++ syntax keeps its
        // class templates and in-class methods; a C header keeps its C
        // definitions.
        let cpp = "#pragma once
template <typename T> class Box {
 public:
  T get() { return T(); }
};
namespace geo {
int area() { return 1; }
}
";
        assert_definitions(
            "box.h",
            cpp,
            &[("Box", &[2]), ("get", &[4]), ("geo", &[6]), ("area", &[7])],
        );

        let c = tilth_core::lang::c::C_DEFINITIONS_FIXTURE;
        assert_definitions(
            "shapes.h",
            c,
            &[("add", &[11]), ("point", &[4]), ("compare_fn", &[8])],
        );
    }

    const RUST_RUNNER: &str = "pub struct Runner;

impl Runner {
    pub fn new() -> Self {
        Self::helper();
        Runner
    }

    fn helper() {}

    pub fn run(&self) {
        self.run();
    }
}
";

    /// A qualifier that names a module or package, or the type the code is
    /// written in, finds the definition by its name (#296 dropped grok's
    /// bare-name retry, and these came back "not found").
    #[test]
    fn a_qualifier_naming_a_module_or_self_finds_the_definition() {
        let cases: &[(&str, &str, &str, &[u32])] = &[
            (
                "gin.go",
                "package gin\n\nfunc New() int { return 1 }\n",
                "gin.New",
                &[3],
            ),
            // The package clause names it, whatever the file is called.
            (
                "recovery.go",
                "package gin\n\nfunc Recovery() {}\n",
                "gin.Recovery",
                &[3],
            ),
            (
                "symbol.rs",
                "pub fn search() {}\n",
                "crate::search::symbol::search",
                &[1],
            ),
            (
                "path.py",
                "def join(a, b):\n    return a\n",
                "os.path.join",
                &[1],
            ),
            ("m.rs", RUST_RUNNER, "Self::new", &[4]),
            ("m.rs", RUST_RUNNER, "self.run", &[11]),
            ("s.ts", "class S {\n  handle() {}\n}\n", "this.handle", &[2]),
            // A free function in a file the qualifier does not name is not
            // the qualified name's definition.
            ("m.rs", "pub fn run() {}\n", "B::run", &[]),
        ];
        for (file, fixture, query, expected) in cases {
            let (lines, _) = qualified_search(file, fixture, query);
            assert_eq!(lines, expected.to_vec(), "{file}: definitions of {query}");
        }

        // A package directory names the modules in it.
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("utils")).expect("mkdir");
        std::fs::write(
            dir.path().join("utils/__init__.py"),
            "def slug(s):\n    return s\n",
        )
        .expect("write");
        let result = search(
            "utils.slug",
            Walk::new(dir.path(), WalkConfig::default()),
            None,
            false,
        )
        .expect("search");
        assert_eq!(result.definitions, 1, "{result:?}");
    }

    /// `Self`, `self`, `this` and `cls` stand for the type the call is
    /// written in, so they never name a function no type holds.
    #[test]
    fn a_self_qualifier_skips_free_functions() {
        let cases: &[(&str, &str, &str, &str, &str)] = &[
            (
                "util.py",
                "def run():\n    return 1\n",
                "job.py",
                "class Job:\n    def run(self):\n        return 2\n",
                "self.run",
            ),
            (
                "util.rs",
                "pub fn new() -> u8 {\n    1\n}\n",
                "job.rs",
                "pub struct Job;\n\nimpl Job {\n    pub fn new() -> Self {\n        Job\n    }\n}\n",
                "Self::new",
            ),
        ];
        for (free_file, free, owned_file, owned, query) in cases {
            let dir = tempfile::tempdir().expect("tempdir");
            std::fs::write(dir.path().join(free_file), free).expect("write");
            std::fs::write(dir.path().join(owned_file), owned).expect("write");
            let result = search(
                query,
                Walk::new(dir.path(), WalkConfig::default()),
                None,
                false,
            )
            .expect("search");
            let defs: Vec<&Path> = result
                .matches
                .iter()
                .filter(|m| m.is_definition())
                .map(|m| m.path.strip_prefix(dir.path()).expect("in dir"))
                .collect();
            assert_eq!(defs, [Path::new(owned_file)], "{query}: {result:?}");
        }
    }

    /// A definition whose own name is qualified (an Elixir dotted module, a
    /// Ruby `class Admin::User`, a nested TS or C++ namespace) is found by its
    /// full name, its last segment, and as the owner of its members.
    #[test]
    fn a_definition_with_a_qualified_name_is_found_by_it() {
        let ex = "defmodule MyApp.Accounts do\n  def get_user(id), do: id\nend\n";
        let rb = "module Admin\nend\n\nclass Admin::User\n  def save!\n    true\n  end\nend\n";
        let ts = "namespace A.B {\n  export function f() { return 1; }\n}\n";
        let cpp = "namespace a::b {\nint g() { return 1; }\n}\n";
        let cases: &[(&str, &str, &str, &[u32])] = &[
            ("accounts.ex", ex, "MyApp.Accounts", &[1]),
            ("accounts.ex", ex, "MyApp.Accounts.get_user", &[2]),
            ("accounts.ex", ex, "Accounts.get_user", &[2]),
            ("user.rb", rb, "Admin::User", &[4]),
            ("user.rb", rb, "User", &[4]),
            ("user.rb", rb, "User.save!", &[5]),
            ("ns.ts", ts, "A.B", &[1]),
            ("ns.ts", ts, "B.f", &[2]),
            ("ns.cpp", cpp, "a::b", &[1]),
            ("ns.cpp", cpp, "b::g", &[2]),
        ];
        for (file, fixture, query, expected) in cases {
            let (lines, result) = qualified_search(file, fixture, query);
            assert_eq!(lines, expected.to_vec(), "{file}: definitions of {query}");
            assert!(result.other_owners.is_empty(), "{query}: {result:?}");
        }
    }

    /// A name ending in `!` or `?` is matched as a whole word where it is
    /// used: `\b` cannot follow a `!`.
    #[test]
    fn a_ruby_bang_method_has_usages() {
        let rb = "class User\n  def save!\n    true\n  end\nend\n\nUser.new.save!\n";
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("u.rb"), rb).expect("write");
        let result = search(
            "save!",
            Walk::new(dir.path(), WalkConfig::default()),
            None,
            false,
        )
        .expect("search");
        assert_eq!((result.definitions, result.usages), (1, 1), "{result:?}");
    }

    /// The decorators or attributes beside a definition are part of its
    /// range, so an expanded result shows them (a `FastAPI` route's path is in
    /// its decorator). The match stays on the line that names it.
    #[test]
    fn decorators_beside_a_definition_are_in_its_range() {
        let py =
            "app = object()\n\n\n@app.get(\"/items\")\n@auth\ndef read_items():\n    return 1\n";
        let ts = "class Service {\n  @Get()\n  // route\n  @Auth()\n  handle() {\n    return 1;\n  }\n}\n";
        let rs = "#[test]\n#[ignore]\nfn slow() {}\n";
        for (file, fixture, query, line, range) in [
            ("app.py", py, "read_items", 6, (4, 7)),
            ("svc.ts", ts, "handle", 5, (2, 7)),
            ("t.rs", rs, "slow", 3, (1, 3)),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            std::fs::write(dir.path().join(file), fixture).expect("write");
            let result = search(
                query,
                Walk::new(dir.path(), WalkConfig::default()),
                None,
                false,
            )
            .expect("search");
            let def = result
                .matches
                .iter()
                .find(|m| m.is_definition())
                .expect("definition");
            assert_eq!((def.line, def.range()), (line, Some(range)), "{file}");
        }
    }

    /// Python's file root is a `module`, which is also a type kind. The root
    /// is not a type: a function inside a method is a local, as it is in
    /// TypeScript, and a function inside a top-level function is found.
    #[test]
    fn python_nesting_counts_from_the_file_root() {
        let py = "def outer():\n    def inner():\n        return 1\n    return inner()\n\n\n\
                  class K:\n    def m(self):\n        def deep():\n            return 2\n        return deep()\n";
        let ts =
            "class K {\n  m() {\n    function deep() { return 2; }\n    return deep();\n  }\n}\n";
        assert_definitions(
            "nest.py",
            py,
            &[("inner", &[2]), ("m", &[8]), ("deep", &[])],
        );
        assert_definitions("nest.ts", ts, &[("m", &[2]), ("deep", &[])]);
    }

    /// An `if`, `try` or `with` at the top of a file opens no scope: a class
    /// in its body keeps its methods, as a top-level class does.
    #[test]
    fn a_class_under_top_level_control_flow_keeps_its_methods() {
        for (file, fixture, class_line) in [
            (
                "compat.py",
                "import sys\nif sys.version_info >= (3, 8):\n    class Compat:\n        def run(self):\n            return 1\n",
                3,
            ),
            (
                "compat.py",
                "try:\n    class Compat:\n        def run(self):\n            return 1\nexcept ImportError:\n    pass\n",
                2,
            ),
            (
                "compat.py",
                "with open(\"x\"):\n    class Compat:\n        def run(self):\n            return 1\n",
                2,
            ),
            (
                "compat.ts",
                "if (ready) {\n  class Compat {\n    run() {\n      return 1;\n    }\n  }\n}\n",
                2,
            ),
        ] {
            assert_definitions(
                file,
                fixture,
                &[("Compat", &[class_line]), ("run", &[class_line + 1])],
            );
        }
    }

    /// Every name of a declaration that binds several is a definition.
    #[test]
    fn each_name_of_a_multi_name_declaration_is_a_definition() {
        let php = "<?php\nconst X = 1, Y = 2;\nclass C {\n  const A = 1, B = 2;\n}\n";
        assert_definitions(
            "c.php",
            php,
            &[("X", &[2]), ("Y", &[2]), ("A", &[4]), ("B", &[4])],
        );
        let js = "const a = 1, b = 2;\nexport let c = 3, d = 4;\n";
        assert_definitions(
            "m.js",
            js,
            &[("a", &[1]), ("b", &[1]), ("c", &[2]), ("d", &[2])],
        );
    }

    /// Only `local` (or `declare` without `-g`) makes a Bash variable local
    /// to its function. A plain assignment in a function sets a global.
    #[test]
    fn a_bash_assignment_in_a_function_is_a_global_definition() {
        let sh = "setup() {\n  CONFIG=1\n  local tmp=2\n  declare scratch=3\n  declare -g LEVEL=4\n  export MODE=5\n}\n";
        assert_definitions(
            "s.sh",
            sh,
            &[
                ("CONFIG", &[2]),
                ("tmp", &[]),
                ("scratch", &[]),
                ("LEVEL", &[5]),
                ("MODE", &[6]),
            ],
        );

        // `-g` combines with other flags in one word. Flags without it keep
        // the variable local.
        let sh = "setup() {\n  declare -gA MAP=()\n  declare -gx EXPORTED=1\n  typeset -ga LIST=()\n  declare -rg FIXED=1\n  declare -A table=()\n  local -r frozen=1\n}\n";
        assert_definitions(
            "s.sh",
            sh,
            &[
                ("MAP", &[2]),
                ("EXPORTED", &[3]),
                ("LIST", &[4]),
                ("FIXED", &[5]),
                ("table", &[]),
                ("frozen", &[]),
            ],
        );
    }

    /// A field of a class or struct is a definition, in every language that
    /// declares one in the type's body. Each name of a declaration that
    /// binds several is one.
    #[test]
    fn class_and_struct_fields_are_definitions() {
        let ts = "export class Cart {\n  maxItems: number = 10;\n  private readonly owner = \"x\";\n  declare tag: string;\n  total() { return this.maxItems; }\n}\nabstract class Base {\n  abstract size: number;\n}\n";
        for file in ["cart.ts", "cart.tsx"] {
            assert_definitions(
                file,
                ts,
                &[
                    ("maxItems", &[2]),
                    ("owner", &[3]),
                    ("tag", &[4]),
                    ("size", &[8]),
                ],
            );
        }

        let js = "class Cart {\n  maxItems = 10;\n  static count = 0;\n}\n";
        assert_definitions("cart.js", js, &[("maxItems", &[2]), ("count", &[3])]);

        let java = "public class B {\n    private int retryLimit = 3;\n    static final String PREFIX = \"x\";\n    int a, b;\n    int use() { return retryLimit; }\n}\nenum Color {\n    RED;\n    private final int code = 1;\n}\n";
        assert_definitions(
            "B.java",
            java,
            &[
                ("retryLimit", &[2]),
                ("PREFIX", &[3]),
                ("a", &[4]),
                ("b", &[4]),
                ("code", &[9]),
            ],
        );

        // Before, a Rust struct field answered `[usage in struct Config]`.
        // Building a struct names its fields without declaring them.
        let rs = "pub struct Config {\n    pub max_depth: usize,\n}\nfn main() {\n    let c = Config { max_depth: 1 };\n}\n";
        assert_definitions("lib.rs", rs, &[("max_depth", &[2])]);

        let go =
            "package p\n\ntype Config struct {\n\tMaxDepth int\n\tA, B string\n\tsync.Mutex\n}\n";
        assert_definitions(
            "c.go",
            go,
            &[("MaxDepth", &[4]), ("A", &[5]), ("B", &[5]), ("Mutex", &[])],
        );

        let c = "struct point { int x; int y, z; int *p; int arr[3]; void (*cb)(int); };\n";
        assert_definitions(
            "p.c",
            c,
            &[
                ("x", &[1]),
                ("y", &[1]),
                ("z", &[1]),
                ("p", &[1]),
                ("arr", &[1]),
                ("cb", &[1]),
            ],
        );

        let cpp = "class X {\npublic:\n  static constexpr int N = 5;\n  int count, other;\n};\n";
        assert_definitions(
            "x.hpp",
            cpp,
            &[("N", &[3]), ("count", &[4]), ("other", &[4])],
        );

        let php = "<?php\nclass Shop {\n    private $retryLimit = 3;\n    public int $count;\n}\n";
        assert_definitions("s.php", php, &[("retryLimit", &[3]), ("count", &[4])]);
    }

    #[test]
    fn a_file_of_each_name_its_language_gives_has_its_definitions() {
        for (file, text) in [
            ("a.mjs", "export function run() {}\n"),
            ("a.cjs", "function run() {}\n"),
            ("a.mts", "export function run(): void {}\n"),
            ("a.cts", "export function run(): void {}\n"),
        ] {
            assert_definitions(file, text, &[("run", &[1])]);
        }
    }

    /// A member a type declares without a body or a value is a definition:
    /// a TypeScript interface or object-type property, a Java interface
    /// constant, a Swift protocol property, and a C++ member function
    /// declared in its class. A C++ `friend` names a function that is no
    /// member, so it is not one.
    #[test]
    fn members_declared_in_a_type_are_definitions() {
        let ts = "interface Opts {\n  timeout: number;\n  retry?: number;\n}\ntype Shape = { width: number };\nfunction f(o: { inline: number }) { return o.inline; }\n";
        assert_definitions(
            "opts.ts",
            ts,
            &[
                ("timeout", &[2]),
                ("retry", &[3]),
                ("width", &[5]),
                ("inline", &[]),
            ],
        );

        let java = "interface Limits {\n    int MAX = 5;\n}\n";
        assert_definitions("Limits.java", java, &[("MAX", &[2])]);

        let swift = "protocol Sized {\n    var size: Int { get }\n}\n";
        assert_definitions("s.swift", swift, &[("size", &[2])]);

        let cpp = "class X {\npublic:\n  X(int a);\n  ~X();\n  int\n  my_func(int a,\n          int b);\n  virtual void run() = 0;\n  bool operator==(const X&) const;\n  template <typename T> void tmpl(T t);\n  friend void pal(X&);\n};\nint add(int a, int b);\n";
        assert_definitions(
            "x.hpp",
            cpp,
            &[
                ("X", &[1, 3]),
                ("~X", &[4]),
                ("my_func", &[6]),
                ("run", &[8]),
                ("operator==", &[9]),
                ("tmpl", &[10]),
                ("pal", &[]),
                ("add", &[]),
            ],
        );
    }

    /// The Swift grammar keeps the type a function returns, and the one a
    /// `typealias` stands for, in the field of the name.
    #[test]
    fn the_type_beside_a_swift_name_is_no_definition() {
        let swift =
            "func open() -> Till { Till() }\ntypealias Money = Coin\nlet left = 1, right = 2\n";
        assert_definitions(
            "a.swift",
            swift,
            &[
                ("open", &[1]),
                ("Till", &[]),
                ("Coin", &[]),
                ("left", &[3]),
                ("right", &[3]),
            ],
        );
    }

    /// A Python or Ruby name bound by assignment at module or class level
    /// is a definition, at its first binding in that scope. A local, an
    /// attribute, a destructuring target and a later rebinding are not (an
    /// import binds a name too, so `ujson = None` after it rebinds), nor
    /// is a member of a class inside a function, whose methods are locals
    /// too.
    #[test]
    fn module_and_class_level_assignments_are_definitions() {
        let py = "MAX = 1
MAX = 2
a, b = 1, 2
x: int
y = z = 3
def f(): pass
f = wrap(f)
class C:
    attr: int = 0
    def m(self):
        self.k = 1
        g = 2
def outer():
    class Inner:
        field = 1
    loc = 3
if True:
    COND = 1
try:
    import ujson
except ImportError:
    ujson = None
from os import path as p
p = None
";
        assert_definitions(
            "conf.py",
            py,
            &[
                ("MAX", &[1]),
                ("a", &[]),
                ("x", &[4]),
                ("y", &[5]),
                ("z", &[5]),
                ("f", &[6]),
                ("attr", &[9]),
                ("k", &[]),
                ("g", &[]),
                ("field", &[]),
                ("loc", &[]),
                ("COND", &[18]),
                ("ujson", &[]),
                ("p", &[]),
            ],
        );

        let rb = "LIMIT = 10
LIMIT = 11
top_local = 1
module Shop
  RATE = 3
  @@count = 0
  Foo::BAR = 2
  local_in_mod = 1
  class Cart
    MAX = 4
    def go
      tmp = LIMIT
    end
  end
end
";
        assert_definitions(
            "shop.rb",
            rb,
            &[
                ("LIMIT", &[1]),
                ("top_local", &[]),
                ("RATE", &[5]),
                ("count", &[]),
                ("BAR", &[]),
                ("local_in_mod", &[]),
                ("MAX", &[10]),
                ("tmp", &[]),
            ],
        );
    }

    /// A field or constant ranks below a function or type of the same
    /// name, as a bodiless member ranks below the body that defines it.
    #[test]
    fn a_field_ranks_below_a_function_of_the_same_name() {
        let weight = |file: &str, fixture: &str, query: &str, line: u32| {
            let dir = tempfile::tempdir().expect("tempdir");
            std::fs::write(dir.path().join(file), fixture).expect("write fixture");
            let result = search(
                query,
                Walk::new(dir.path(), WalkConfig::default()),
                None,
                false,
            )
            .expect("search");
            result
                .matches
                .iter()
                .find(|m| m.is_definition() && m.line == line)
                .map(Hit::weight)
        };
        let ts = "class A {\n  limit = 1;\n}\nfunction limit() {}\n";
        let field = weight("a.ts", ts, "limit", 2).expect("field");
        let function = weight("a.ts", ts, "limit", 4).expect("function");
        assert!(field < function, "field {field}, function {function}");

        let py = "limit = 1\nclass K:\n    def limit(self): pass\n";
        let constant = weight("a.py", py, "limit", 1).expect("constant");
        let method = weight("a.py", py, "limit", 3).expect("method");
        assert!(constant < method, "constant {constant}, method {method}");

        let cpp = "class X {\n  int run();\n  int limit;\n};\nint X::run() { return 0; }\n";
        let declared = weight("x.hpp", cpp, "run", 2).expect("declaration");
        let defined = weight("x.hpp", cpp, "run", 5).expect("definition");
        let field = weight("x.hpp", cpp, "limit", 3).expect("field");
        assert!(declared < defined, "declared {declared}, defined {defined}");
        assert!(field < defined, "field {field}, defined {defined}");
    }

    /// The matches of `query` under `dir`, as `(file, line, definition?)`.
    fn symbol_hits(dir: &Path, query: &str) -> Vec<(String, u32, bool)> {
        let result = search(query, Walk::new(dir, WalkConfig::default()), None, false).unwrap();
        let mut hits: Vec<_> = result
            .matches
            .iter()
            .map(|m| {
                let name = m.path.file_name().unwrap().to_str().unwrap().to_owned();
                (name, m.line, m.is_definition())
            })
            .collect();
        hits.sort();
        assert_eq!(result.total_found, hits.len());
        hits
    }

    /// A byte that is not UTF-8 reads as U+FFFD and costs nothing else: the
    /// usage scan reads past a matched line that holds one, and the
    /// definition pass still runs over a file that holds one.
    #[test]
    fn a_file_that_is_not_utf8_keeps_its_definitions_and_usages() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("latin1.txt"),
            b"needle_delta caf\xe9\nneedle_delta two\nneedle_delta three\n",
        )
        .unwrap();
        std::fs::write(
            d.path().join("latin1.c"),
            b"/* caf\xe9 */\nint needle_delta(void) { return 0; }\nint y = needle_delta();\nint z = needle_delta();\n",
        )
        .unwrap();
        let hit = |file: &str, line, def| (file.to_string(), line, def);
        assert_eq!(
            symbol_hits(d.path(), "needle_delta"),
            [
                hit("latin1.c", 2, true),
                hit("latin1.c", 3, false),
                hit("latin1.c", 4, false),
                hit("latin1.txt", 1, false),
                hit("latin1.txt", 2, false),
                hit("latin1.txt", 3, false),
            ]
        );
    }

    /// A file is binary when a NUL byte falls in its first 512 bytes, the
    /// rule a read uses, and a binary file has no definitions and no usages.
    #[test]
    fn a_binary_file_has_no_definitions_or_usages() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("blob.c"),
            b"int needle_delta(void) { return 0; }\n\0\nint y = needle_delta();\n",
        )
        .unwrap();
        assert_eq!(symbol_hits(d.path(), "needle_delta"), []);
    }
}

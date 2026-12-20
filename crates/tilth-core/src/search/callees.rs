use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use streaming_iterator::StreamingIterator;

use super::reach::{CallingFile, Reach, Target};
use super::scope::{call_form, parse, walk_to_enclosing_definition, CallForm};
use crate::lang::outline::{get_outline_entries, outline_language};
use crate::lang::treesitter::compiled_query;
use crate::manifests::Manifests;
use crate::types::{Lang, OutlineEntry};

/// A resolved callee: a function/method called from within an expanded definition.
#[derive(Debug, Clone)]
pub struct ResolvedCallee {
    pub name: String,
    pub file: PathBuf,
    pub start_line: u32,
    pub end_line: u32,
    pub signature: Option<String>,
    /// No call of it in the body shows whose `name` it calls, so the body
    /// may call another definition of the name (see [`Reach::ByName`]).
    /// Always false from [`resolve_callees`], which reads no call.
    pub by_name: bool,
}

/// A resolved callee with its own callees (2nd hop).
#[derive(Debug)]
pub struct ResolvedCalleeNode {
    pub callee: ResolvedCallee,
    /// 2nd-hop callees resolved from within this callee's body, as many as
    /// the shared budget had left.
    pub children: Vec<ResolvedCallee>,
    /// How many 2nd-hop callees this callee has. More than `children.len()`
    /// when the budget cut some.
    pub children_found: usize,
}

/// Extract names of functions/methods called within a given line range.
/// Uses tree-sitter query patterns to find call expressions.
///
/// If `def_range` is `Some((start, end))`, only callees whose match position
/// falls within lines `start..=end` (1-indexed) are returned.
/// Returns a deduplicated, sorted list of callee names.
#[must_use]
pub fn extract_callee_names(
    content: &str,
    lang: Lang,
    def_range: Option<(u32, u32)>,
) -> Vec<String> {
    let Some(tree) = parse(content, lang) else {
        return Vec::new();
    };
    let mut names: BTreeSet<String> = BTreeSet::new();
    for_each_call(&tree, content, lang, def_range, |name, node| {
        // A name already found needs no second look, and the filter's look
        // is not free (Ruby's walks back through the scope).
        if !names.contains(name) && is_call(node, content, lang) {
            names.insert(name.to_string());
        }
    });
    names.into_iter().collect()
}

/// Calls `each` with the name and node of every callee the call query
/// captures in `def_range` of `content` (all of it with `None`), parsed as
/// `tree`, in source order. Some patterns capture more than a call; see
/// [`is_call`].
fn for_each_call<'t>(
    tree: &'t tree_sitter::Tree,
    content: &str,
    lang: Lang,
    def_range: Option<(u32, u32)>,
    mut each: impl FnMut(&str, tree_sitter::Node<'t>),
) {
    let Some(query_str) = super::callee_query::callee_query_str(lang) else {
        return;
    };
    let Some(query) = outline_language(lang).and_then(|l| compiled_query(&l, query_str)) else {
        return;
    };
    let Some(callee_idx) = query.capture_index_for_name("callee") else {
        return;
    };
    let content_bytes = content.as_bytes();
    let mut cursor = tree_sitter::QueryCursor::new();
    let mut matches = cursor.matches(query, tree.root_node(), content_bytes);
    while let Some(m) = matches.next() {
        for cap in m.captures() {
            if cap.index != callee_idx {
                continue;
            }
            let line = cap.node.start_position().row as u32 + 1;
            if def_range.is_some_and(|(start, end)| line < start || line > end) {
                continue;
            }
            let Ok(text) = cap.node.utf8_text(content_bytes) else {
                continue;
            };
            // Elixir: the callee query `(call target: (identifier) @callee)`
            // also captures definition keywords (def, defmodule, etc.) and
            // import keywords (use, import, alias, require) since those are
            // all `call` nodes.
            if lang == Lang::Elixir && is_elixir_keyword(text) {
                continue;
            }
            each(text, cap.node);
        }
    }
}

/// Whether a callee the call query captured is a call: some patterns match
/// more than one (see `callee_filter`).
fn is_call(node: tree_sitter::Node, content: &str, lang: Lang) -> bool {
    crate::lang::spec::spec(lang)
        .callee_filter
        .is_none_or(|keep| keep(&node, content.as_bytes()))
}

/// One call a definition's body makes: the name it calls, how the call is
/// written, and the label of the function it sits in.
#[derive(Debug, Clone)]
struct BodyCall {
    name: String,
    form: CallForm,
    calling_function: String,
    line: u32,
}

/// The calls a definition's body makes, with what its file's text says
/// about the names they are written through: what tells which definition
/// of a name each call can be of.
#[derive(Debug, Clone)]
pub struct BodyCalls {
    calls: Vec<BodyCall>,
    file: CallingFile,
}

impl BodyCalls {
    /// The calls in `def_range` of `content`, the text of `path` (all of it
    /// with `None`). `None` when `lang` has no grammar.
    #[must_use]
    pub fn read(
        content: &str,
        lang: Lang,
        path: &Path,
        def_range: Option<(u32, u32)>,
    ) -> Option<Self> {
        let tree = parse(content, lang)?;
        let lines: Vec<&str> = content.lines().collect();
        let mut calls = Vec::new();
        // Every call in the file, so `CallingFile` tells a call of a name
        // from another mention of it.
        let mut starts = HashSet::new();
        for_each_call(&tree, content, lang, None, |name, node| {
            if !is_call(node, content, lang) {
                return;
            }
            starts.insert(node.start_byte());
            let line = node.start_position().row as u32 + 1;
            if def_range.is_some_and(|(start, end)| line < start || line > end) {
                return;
            }
            let calling_function = walk_to_enclosing_definition(node, &lines, lang)
                .map_or_else(|| "<top-level>".to_string(), |(_, label, _)| label);
            calls.push(BodyCall {
                name: name.to_string(),
                form: call_form(node, content),
                calling_function,
                line,
            });
        });
        let names: HashSet<&str> = calls.iter().map(|c| c.name.as_str()).collect();
        let file = CallingFile::read(
            tree.root_node(),
            content,
            lang,
            path,
            &Manifests::default(),
            &names,
            &starts,
        );
        Some(Self { calls, file })
    }

    /// The names called, sorted, each once.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        let names: BTreeSet<&str> = self.calls.iter().map(|c| c.name.as_str()).collect();
        names.into_iter().map(str::to_string).collect()
    }

    /// What the body's calls of `name` can be of its definition at `line` of
    /// `content`, the text of `path`: the most any of them can be. By name
    /// only when no definition of the name is there to judge against.
    fn reach(&self, name: &str, content: &str, lang: Lang, path: &Path, line: u32) -> Reach {
        let Some(target) = Target::at(content, lang, path, line, name) else {
            return Reach::ByName;
        };
        self.calls
            .iter()
            .filter(|c| c.name == name)
            .map(|c| target.reach(&c.form, &c.calling_function, c.line, &self.file))
            .max()
            .unwrap_or(Reach::ByName)
    }
}

/// Keywords that should not appear as callee names in Elixir.
/// These are definition and import forms that are syntactically `call` nodes.
/// Superset of `ELIXIR_DEFINITION_TARGETS` (elixir.rs) plus import keywords
/// (`use`, `import`, `alias`, `require`) and `defoverridable`.
fn is_elixir_keyword(name: &str) -> bool {
    matches!(
        name,
        "def"
            | "defp"
            | "defmodule"
            | "defmacro"
            | "defmacrop"
            | "defguard"
            | "defguardp"
            | "defdelegate"
            | "defstruct"
            | "defexception"
            | "defprotocol"
            | "defimpl"
            | "defoverridable"
            | "use"
            | "import"
            | "alias"
            | "require"
    )
}

/// Callee names on their way to definitions. A name resolves to the first
/// definition with a body that names it. A bodiless declaration (a trait or
/// interface method, an abstract method, an overload) is kept aside and
/// resolves its name only when no definition with a body is found: a call
/// runs a body, and the declaration often comes first in a file. With the
/// body's calls to judge by, a definition no call of its name can reach
/// is passed over, and the name looks on (see [`Reach`]).
struct Resolution<'a> {
    remaining: HashSet<&'a str>,
    resolved: Vec<ResolvedCallee>,
    declared: Vec<ResolvedCallee>,
    calls: Option<&'a BodyCalls>,
}

impl<'a> Resolution<'a> {
    fn new(names: &'a [String], calls: Option<&'a BodyCalls>) -> Self {
        Self {
            remaining: names.iter().map(String::as_str).collect(),
            resolved: Vec::new(),
            declared: Vec::new(),
            calls,
        }
    }

    fn is_done(&self) -> bool {
        self.remaining.is_empty()
    }

    /// Match the remaining names against the outline of `file`, and the
    /// children of each entry (methods in classes and impl blocks).
    fn take(&mut self, file: &OutlineOf<'_>) {
        for entry in file.entries {
            self.take_entry(entry, file);
            for child in &entry.children {
                self.take_entry(child, file);
            }
            if self.is_done() {
                return;
            }
        }
    }

    fn take_entry(&mut self, entry: &OutlineEntry, file: &OutlineOf<'_>) {
        let name = entry.name.as_str();
        if !self.remaining.contains(name) {
            return;
        }
        let reach = self.calls.map_or(Reach::Named, |calls| {
            calls.reach(name, file.content, file.lang, file.path, entry.start_line)
        });
        if reach == Reach::Other {
            return;
        }
        let callee = ResolvedCallee {
            name: entry.name.clone(),
            file: file.path.to_path_buf(),
            start_line: entry.start_line,
            end_line: entry.end_line,
            signature: entry.signature.clone(),
            by_name: reach == Reach::ByName,
        };
        if !entry.bodiless {
            self.remaining.remove(name);
            self.resolved.push(callee);
        } else if !self.declared.iter().any(|d| d.name == name) {
            self.declared.push(callee);
        }
    }

    /// The resolved callees, then the declarations of the names no
    /// definition with a body resolved.
    fn finish(mut self) -> Vec<ResolvedCallee> {
        let remaining = self.remaining;
        self.resolved.extend(
            self.declared
                .into_iter()
                .filter(|d| remaining.contains(d.name.as_str())),
        );
        self.resolved
    }
}

/// A file's outline, with the text and language it was read from.
struct OutlineOf<'a> {
    entries: &'a [OutlineEntry],
    path: &'a Path,
    content: &'a str,
    lang: Lang,
}

/// Resolve callee names to their definition locations.
///
/// Strategy: check the source file's own outline first (cheapest), then scan
/// imported files resolved from the source's import statements.
#[must_use]
pub fn resolve_callees(
    callee_names: &[String],
    source_path: &Path,
    source_content: &str,
    bloom: &crate::index::bloom::BloomFilterCache,
) -> Vec<ResolvedCallee> {
    resolve(callee_names, None, source_path, source_content, bloom)
}

/// [`resolve_callees`] for the calls a body makes: a definition none of the
/// calls of its name can reach is passed over, and one that only calls by
/// name reach is marked [`ResolvedCallee::by_name`].
#[must_use]
pub fn resolve_body_callees(
    calls: &BodyCalls,
    source_path: &Path,
    source_content: &str,
    bloom: &crate::index::bloom::BloomFilterCache,
) -> Vec<ResolvedCallee> {
    resolve(
        &calls.names(),
        Some(calls),
        source_path,
        source_content,
        bloom,
    )
}

fn resolve(
    callee_names: &[String],
    calls: Option<&BodyCalls>,
    source_path: &Path,
    source_content: &str,
    bloom: &crate::index::bloom::BloomFilterCache,
) -> Vec<ResolvedCallee> {
    if callee_names.is_empty() {
        return Vec::new();
    }

    let file_type = crate::lang::detect_file_type_with_content(source_path, source_content);
    let crate::types::FileType::Code(lang) = file_type else {
        return Vec::new();
    };

    let mut resolution = Resolution::new(callee_names, calls);

    // 1. Check source file's own outline entries
    let entries = get_outline_entries(source_content, lang);
    resolution.take(&OutlineOf {
        entries: &entries,
        path: source_path,
        content: source_content,
        lang,
    });

    // 2. Check imported files
    let imported = if resolution.is_done() {
        Vec::new()
    } else {
        crate::imports::resolve_related_files_with_content(source_path, source_content)
    };

    for import_path in imported {
        if resolution.is_done() {
            break;
        }

        // Read + bloom prefilter via shared helper. Skip the file when no
        // remaining symbol is bloom-positive.
        let Some((import_content, _mtime)) = super::bloom_walk::read_with_bloom_check(
            &import_path,
            resolution.remaining.iter().copied(),
            bloom,
            crate::source::MAX_FILE_SIZE,
        ) else {
            continue;
        };

        let import_type = crate::lang::detect_file_type_with_content(&import_path, &import_content);
        let crate::types::FileType::Code(import_lang) = import_type else {
            continue;
        };

        let import_entries = get_outline_entries(&import_content, import_lang);
        resolution.take(&OutlineOf {
            entries: &import_entries,
            path: &import_path,
            content: &import_content,
            lang: import_lang,
        });
    }

    // 3. For Go: scan same-directory files (same package, no explicit imports)
    if lang == Lang::Go && !resolution.is_done() {
        resolve_same_package(&mut resolution, source_path);
    }

    resolution.finish()
}

/// Go same-package resolution: scan .go files in the same directory.
///
/// Go packages are directory-scoped — all .go files in a directory share the
/// same namespace without explicit imports. This resolves callees like
/// `safeInt8` in `context.go` that are defined in `utils.go`.
fn resolve_same_package(resolution: &mut Resolution<'_>, source_path: &Path) {
    const MAX_FILES: usize = 20;
    // A tighter bound than `source::MAX_FILE_SIZE`: this scan parses up to
    // `MAX_FILES` siblings on every expansion, not one file a query names.
    const MAX_SIBLING_SIZE: u64 = 100_000;

    let Some(dir) = source_path.parent() else {
        return;
    };

    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };

    // Collect eligible .go files, sorted for deterministic order
    let mut go_files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|e| {
            let path = e.path();
            let name = e.file_name();
            let name_str = name.to_string_lossy();
            path != source_path
                && name_str.ends_with(".go")
                && !name_str.ends_with("_test.go")
                && e.metadata().is_ok_and(|m| m.len() <= MAX_SIBLING_SIZE)
        })
        .map(|e| e.path())
        .collect();

    go_files.sort();
    go_files.truncate(MAX_FILES);

    for go_path in go_files {
        if resolution.is_done() {
            break;
        }

        let Ok(Some(content)) = crate::source::read_source(&go_path) else {
            continue;
        };

        let outline = get_outline_entries(&content, Lang::Go);
        resolution.take(&OutlineOf {
            entries: &outline,
            path: &go_path,
            content: &content,
            lang: Lang::Go,
        });
    }
}

/// The 2nd hop under each of `parents`: the callees its body calls.
///
/// `parents` are the callees the caller shows, in the order it shows them,
/// and `first_hop` is every callee the definition calls. `budget` caps the
/// 2nd-hop callees kept across all parents, in that order. Each parent still
/// resolves all of its own, so its node counts what the budget cut. A 2nd-hop
/// callee is left out when it is in `first_hop` or kept under an earlier
/// parent, which also stops cycles.
#[must_use]
pub fn resolve_second_hops(
    parents: Vec<ResolvedCallee>,
    first_hop: &[ResolvedCallee],
    bloom: &crate::index::bloom::BloomFilterCache,
    budget: usize,
) -> Vec<ResolvedCalleeNode> {
    let mut visited: HashSet<(PathBuf, u32)> = first_hop
        .iter()
        .map(|c| (c.file.clone(), c.start_line))
        .collect();
    let mut budget_remaining = budget;
    let mut nodes = Vec::with_capacity(parents.len());

    for parent in parents {
        let mut children = resolve_second_hop(&parent, bloom, &visited);
        let children_found = children.len();
        children.truncate(budget_remaining);
        budget_remaining -= children.len();
        visited.extend(children.iter().map(|c| (c.file.clone(), c.start_line)));
        nodes.push(ResolvedCalleeNode {
            callee: parent,
            children,
            children_found,
        });
    }

    nodes
}

/// Resolve 2nd-hop callees for a single parent callee, leaving out the
/// parent itself and every callee already `visited`.
fn resolve_second_hop(
    parent: &ResolvedCallee,
    bloom: &crate::index::bloom::BloomFilterCache,
    visited: &HashSet<(PathBuf, u32)>,
) -> Vec<ResolvedCallee> {
    let Ok(Some(content)) = crate::source::read_source(&parent.file) else {
        return Vec::new();
    };
    let file_type = crate::lang::detect_file_type_with_content(&parent.file, &content);
    let crate::types::FileType::Code(lang) = file_type else {
        return Vec::new();
    };

    let def_range = Some((parent.start_line, parent.end_line));
    let Some(calls) = BodyCalls::read(&content, lang, &parent.file, def_range) else {
        return Vec::new();
    };
    let mut resolved = resolve_body_callees(&calls, &parent.file, &content, bloom);

    // Filter: skip self-recursive calls and already-visited callees
    resolved.retain(|c| {
        let key = (c.file.clone(), c.start_line);
        // Skip if same definition as parent
        if c.file == parent.file && c.start_line == parent.start_line {
            return false;
        }
        // Skip if already visited (cycle detection)
        if visited.contains(&key) {
            return false;
        }
        true
    });

    resolved
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A call runs a body: a name an interface declares and a class defines
    /// resolves to the class's method, though the interface comes first. A
    /// name only declared resolves to its declaration.
    #[test]
    fn a_callee_resolves_to_a_body_before_a_declaration() {
        let ts = "interface Store {
  save(): void;
}
interface Log {
  write(): void;
}
class Mem implements Store {
  save(): void {}
}
function run(s: Store, l: Log) {
  s.save();
  l.write();
}
";
        let names = extract_callee_names(ts, Lang::TypeScript, Some((10, 13)));
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let resolved: Vec<(String, u32)> =
            resolve_callees(&names, Path::new("store.ts"), ts, &bloom)
                .into_iter()
                .map(|c| (c.name, c.start_line))
                .collect();
        assert_eq!(
            resolved,
            [("save".to_string(), 8), ("write".to_string(), 5)]
        );
    }

    #[test]
    fn extract_kotlin_callee_names() {
        let kotlin = r#"fun example() {
    println("hello")
    val x = listOf(1, 2, 3)
    x.forEach { it.toString() }
}
"#;
        let names = extract_callee_names(kotlin, crate::types::Lang::Kotlin, None);

        assert!(
            names.contains(&"println".to_string()),
            "expected println, got: {names:?}"
        );
        assert!(
            names.contains(&"listOf".to_string()),
            "expected listOf, got: {names:?}"
        );
        assert!(
            names.contains(&"forEach".to_string()),
            "expected forEach, got: {names:?}"
        );
        assert!(
            names.contains(&"toString".to_string()),
            "expected toString, got: {names:?}"
        );
    }

    /// tree-sitter parses a macro invocation's arguments as a `token_tree` of
    /// raw tokens, so `alpha` has no `call_expression` node. The three names
    /// that must NOT appear pin the two halves that keep the pattern honest:
    /// `beta` needs `callee_filter` (only an anonymous comma stands between it
    /// and the tuple), `idx` and `Lit` need the `"("` child, their trees being
    /// `[..]` and `{..}`.
    #[test]
    fn extract_rust_callee_names_inside_macro_arguments() {
        let rust = r#"fn uses(v: u32, out: &mut String) {
    let _ = write!(out, "{}", alpha(1));
    assert_eq!(beta, (1, 2));
    println!("{:?}", idx[1]);
    let _ = vec![Lit { a: 1 }];
    gamma(v);
}
"#;
        let names = extract_callee_names(rust, Lang::Rust, None);

        assert!(
            names.contains(&"alpha".to_string()),
            "expected alpha called inside a macro argument, got: {names:?}"
        );
        assert!(
            names.contains(&"gamma".to_string()),
            "plain calls must still be found, got: {names:?}"
        );
        assert!(
            !names.contains(&"beta".to_string()),
            "a bare token before a tuple is not a call, got: {names:?}"
        );
        assert!(
            !names.contains(&"idx".to_string()),
            "indexing is not a call, got: {names:?}"
        );
        assert!(
            !names.contains(&"Lit".to_string()),
            "a braced literal is not a call, got: {names:?}"
        );
    }

    /// A call that passes type arguments calls its function as plainly as one
    /// without them (#444), and a generic function named without a call
    /// (`held`) is a value, not a callee. Go's `fns[0]()` calls an element of
    /// `fns`, not `fns`.
    #[test]
    fn calls_with_type_arguments_are_callees() {
        for (lang, source, want) in [
            (
                Lang::Rust,
                "fn run(b: L) { fzz::<u8>(); b.gzz::<u8>(); L::make::<u8>(); let f = held::<u8>; }",
                &["fzz", "gzz", "make"][..],
            ),
            (
                Lang::Go,
                "package main\nfunc run() { fzz[int](); pkg.Gzz[int](1); fns[0](); f := held[int] }",
                &["Gzz", "fzz"],
            ),
            (
                Lang::CSharp,
                "class L { void Run(L b) { Fzz<int>(); b.Gzz<int>(); b?.Hzz(); System.Action f = Held; } }",
                &["Fzz", "Gzz", "Hzz"],
            ),
            (
                Lang::Scala,
                "object M { def run() = { fzz[Int](); o.gzz[Int](); val f = held } }",
                &["fzz", "gzz"],
            ),
        ] {
            assert_eq!(extract_callee_names(source, lang, None), want, "{lang:?}");
        }
    }

    /// A definition's head is a `call` node to tree-sitter-elixir, so the
    /// function a range defines once counted among the functions it calls
    /// (#377). A recursive call in the body still counts.
    #[test]
    fn an_elixir_definition_head_is_not_its_own_callee() {
        let elixir = "defmodule M do\n\
                      \x20 def run(x) when is_map(x) do\n\
                      \x20   x |> build() |> run()\n\
                      \x20 end\n\
                      \x20 def build(x), do: x\n\
                      end\n";
        assert_eq!(
            extract_callee_names(elixir, Lang::Elixir, Some((2, 4))),
            ["build", "is_map", "run"]
        );
        assert_eq!(
            extract_callee_names(elixir, Lang::Elixir, Some((5, 5))),
            Vec::<String>::new()
        );
    }

    /// An attribute's argument list is a `token_tree` as well, and the
    /// expressions in one do run — thiserror compiles `#[error(..)]` arguments
    /// into `Display`. Reaching them is deliberate; the cost is that `cfg`
    /// predicates, which are not calls, have the same shape.
    #[test]
    fn extract_rust_callee_names_inside_attribute_arguments() {
        let rust = r#"#[derive(Debug)]
#[cfg(not(any(unix, windows)))]
#[error("{}: {reason}", path.display())]
struct Failure;
"#;
        let names = extract_callee_names(rust, Lang::Rust, None);

        assert!(
            names.contains(&"display".to_string()),
            "an expression inside an attribute is a real call, got: {names:?}"
        );
    }

    #[test]
    fn extract_php_callee_names() {
        let php = r"<?php
function run($svc): void {
    local_helper();
    Foo\Bar::staticCall();
    $svc->methodCall();
    $svc?->nullableCall();
}
";

        let names = extract_callee_names(php, Lang::Php, None);

        assert!(names.contains(&"local_helper".to_string()));
        assert!(names.contains(&"staticCall".to_string()));
        assert!(names.contains(&"methodCall".to_string()));
        assert!(names.contains(&"nullableCall".to_string()));
    }

    #[test]
    fn extract_elixir_callee_names() {
        let elixir = r#"defmodule Example do
  def run(conn) do
    result = query(conn, "SELECT 1")
    Enum.map(result, &to_string/1)
    IO.puts("done")
    local_func()
  end
end
"#;
        let names = extract_callee_names(elixir, Lang::Elixir, None);

        assert!(
            names.contains(&"query".to_string()),
            "expected query, got: {names:?}"
        );
        assert!(
            names.contains(&"map".to_string()),
            "expected map (from Enum.map), got: {names:?}"
        );
        assert!(
            names.contains(&"puts".to_string()),
            "expected puts (from IO.puts), got: {names:?}"
        );
        assert!(
            names.contains(&"local_func".to_string()),
            "expected local_func, got: {names:?}"
        );

        // Definition keywords must NOT appear as callees
        assert!(
            !names.contains(&"def".to_string()),
            "definition keyword 'def' should be filtered, got: {names:?}"
        );
        assert!(
            !names.contains(&"defmodule".to_string()),
            "definition keyword 'defmodule' should be filtered, got: {names:?}"
        );
    }

    #[test]
    fn extract_elixir_callee_names_pipes() {
        let elixir = r#"defmodule Pipes do
  def run(conn) do
    conn
    |> prepare("sql")
    |> execute()
    |> Enum.map(&transform/1)
  end
end
"#;
        let names = extract_callee_names(elixir, Lang::Elixir, None);

        // Pipe targets are regular call nodes — the callee query should find them
        assert!(
            names.contains(&"prepare".to_string()),
            "expected prepare from pipe, got: {names:?}"
        );
        assert!(
            names.contains(&"execute".to_string()),
            "expected execute from pipe, got: {names:?}"
        );
        assert!(
            names.contains(&"map".to_string()),
            "expected map from Enum.map pipe, got: {names:?}"
        );
    }

    /// A bare Ruby name calls a method unless something earlier in its scope
    /// binds it, in any of the ways Ruby binds a local. A block's own
    /// bindings end with the block, a name read before its assignment is
    /// still a call, and a block's implicit `it` and `_1` are not (#376).
    #[test]
    fn extract_ruby_callee_names_without_parentheses() {
        let ruby = r"def report(rows, limit = page_size, *rest, key:, **opts, &blk)
  title = heading
  rows.each { |row; seen| seen = row; format row }
  fmt = ->(cell) { cell.to_s + suffix }
  first, (second, third) = rows
  begin
    risky
  rescue => error
    log error
  end
  for item in rows do item end
  case rows
  in [head, *tail] then head
  in {name:} then name
  in Integer => count then count
  end
  rows => {size:}
  total = total
  rows.map { it.to_s + _1 }
  it
  [title, limit, rest, key, opts, blk, fmt, first, second, third, tail, size, seen, row, cell, later]
  later = 1
end
";
        assert_eq!(
            extract_callee_names(ruby, Lang::Ruby, None),
            [
                "cell",
                "each",
                "format",
                "heading",
                "it",
                "later",
                "log",
                "map",
                "page_size",
                "risky",
                "row",
                "seen",
                "suffix",
                "to_s"
            ]
        );
    }

    /// A Scala method declared without a parameter list, or with only a
    /// `using` clause, is called by its bare name and through `this`. A class
    /// parameter, a local `val` and a lambda's parameter are read, not
    /// called, and a method that takes arguments, named without them, is a
    /// function value (#406).
    #[test]
    fn extract_scala_callee_names_without_parentheses() {
        let scala = "class Order(price: Int) {
  def subtotal: Int = price
  def tax(using rate: Rate): Int = rate.of(subtotal)
  def scaled(k: Int): Int = k
  def total: Int = {
    val local = 1
    val f = scaled
    List(1).map(n => n + local) ; subtotal + tax + price + this.subtotal
  }
}
";
        assert_eq!(
            extract_callee_names(scala, Lang::Scala, Some((5, 9))),
            ["List", "map", "subtotal", "tax"]
        );
    }
}

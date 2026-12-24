use std::collections::{BTreeSet, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use streaming_iterator::StreamingIterator;

use crate::lang::import_rules::Members;
use crate::lang::outline_language;
use crate::lang::spec::LangSpec;
use crate::lang::table::spec;
use crate::lang::treesitter::compiled_query;
use crate::outline::outline_entries;
use crate::parsed::Parsed;
use crate::types::{Lang, OutlineEntry};

/// A resolved callee: a function/method called from within an expanded definition.
#[derive(Debug, Clone)]
pub struct ResolvedCallee {
    /// The name it is called by.
    pub name: String,
    /// The file that defines it.
    pub file: PathBuf,
    /// The 1-based line its definition starts on.
    pub start_line: u32,
    /// The 1-based line its definition ends on, inclusive.
    pub end_line: u32,
    /// Its outline entry's signature.
    pub signature: Option<String>,
}

/// A resolved callee with its own callees (2nd hop).
#[derive(Debug, Clone)]
pub struct ResolvedCalleeNode {
    /// The callee.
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
pub fn extract_callee_names(parsed: &Parsed, def_range: Option<(u32, u32)>) -> Vec<String> {
    let lang = parsed.lang();
    let (Some(ts_lang), Some(query_str)) = (
        outline_language(lang),
        super::callee_query::callee_query_str(lang),
    ) else {
        return Vec::new();
    };

    let content_bytes = parsed.text().as_bytes();

    let LangSpec {
        callee_filter,
        is_callee_keyword,
        ..
    } = *spec(lang);

    let Some(query) = compiled_query(&ts_lang, query_str) else {
        return Vec::new();
    };
    let Some(callee_idx) = query.capture_index_for_name("callee") else {
        return Vec::new();
    };

    let mut cursor = tree_sitter::QueryCursor::new();
    let mut matches = cursor.matches(query, parsed.root(), content_bytes);
    let mut names: BTreeSet<String> = BTreeSet::new();

    while let Some(m) = matches.next() {
        for cap in m.captures() {
            if cap.index != callee_idx {
                continue;
            }

            // 1-indexed line number of the capture
            let line = cap.node.start_position().row as u32 + 1;

            // Filter by def_range if provided
            if let Some((start, end)) = def_range {
                if line < start || line > end {
                    continue;
                }
            }

            let Ok(text) = cap.node.utf8_text(content_bytes) else {
                continue;
            };

            // A name already found needs no second look, and the filter's
            // look is not free (Ruby's walks back through the scope).
            if names.contains(text) {
                continue;
            }

            // Some patterns match more than a call (see `callee_filter`), and
            // some keywords parse as one.
            if is_callee_keyword(text)
                || callee_filter.is_some_and(|keep| !keep(&cap.node, content_bytes))
            {
                continue;
            }

            names.insert(text.to_string());
        }
    }

    names.into_iter().collect()
}

/// Callee names on their way to definitions. A name resolves to the first
/// definition with a body that names it. A bodiless declaration (a trait or
/// interface method, an abstract method, an overload) is kept aside and
/// resolves its name only when no definition with a body is found: a call
/// runs a body, and the declaration often comes first in a file.
struct Resolution<'a> {
    remaining: HashSet<&'a str>,
    resolved: Vec<ResolvedCallee>,
    declared: Vec<ResolvedCallee>,
}

impl<'a> Resolution<'a> {
    fn new(names: &'a [String]) -> Self {
        Self {
            remaining: names.iter().map(String::as_str).collect(),
            resolved: Vec::new(),
            declared: Vec::new(),
        }
    }

    fn is_done(&self) -> bool {
        self.remaining.is_empty()
    }

    /// Match the remaining names against `entries`, the outline of
    /// `file_path`, and the children of each (methods in classes and impl
    /// blocks).
    fn take(&mut self, entries: &[OutlineEntry], file_path: &Path) {
        for entry in entries {
            self.take_entry(entry, file_path);
            for child in &entry.children {
                self.take_entry(child, file_path);
            }
            if self.is_done() {
                return;
            }
        }
    }

    fn take_entry(&mut self, entry: &OutlineEntry, file_path: &Path) {
        let name = entry.name.as_str();
        if !self.remaining.contains(name) {
            return;
        }
        let callee = ResolvedCallee {
            name: entry.name.clone(),
            file: file_path.to_path_buf(),
            start_line: entry.start_line,
            end_line: entry.end_line,
            signature: entry.signature.clone(),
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

/// Resolve callee names, called in `source`, the text of `source_path`, to
/// their definition locations.
///
/// Strategy: check the source file's own outline first (cheapest), then scan
/// imported files resolved from the source's import statements.
pub fn resolve_callees(
    callee_names: &[String],
    source_path: &Path,
    source: &Parsed,
    bloom: &crate::index::bloom::BloomFilterCache,
) -> Vec<ResolvedCallee> {
    if callee_names.is_empty() {
        return Vec::new();
    }

    let mut resolution = Resolution::new(callee_names);

    // 1. Check source file's own outline entries
    resolution.take(&outline_entries(source), source_path);

    // 2. Check imported files
    let imported = if resolution.is_done() {
        Vec::new()
    } else {
        crate::imports::resolve_related_files(source_path, source)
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

        let import_entries = Parsed::new(import_content, import_lang)
            .as_ref()
            .map_or_else(Vec::new, outline_entries);
        resolution.take(&import_entries, &import_path);
    }

    // 3. Check the other files of a package that is a directory: they share
    // its names without an import
    let package = spec(source.lang()).imports.package.as_ref();
    if let Some(Members::Directory { built }) = package.map(|package| &package.members) {
        if !resolution.is_done() {
            resolve_same_package(&mut resolution, source_path, source.lang(), *built);
        }
    }

    resolution.finish()
}

/// Match the remaining names against the files beside `source_path` that
/// `built` says its package is built from, all of `lang`: `safeInt8`, called
/// in Go's `context.go`, is defined in `utils.go`.
fn resolve_same_package(
    resolution: &mut Resolution<'_>,
    source_path: &Path,
    lang: Lang,
    built: fn(&OsStr) -> bool,
) {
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

    // The package's other files, sorted for deterministic order
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|e| {
            e.path() != source_path
                && built(&e.file_name())
                && e.metadata().is_ok_and(|m| m.len() <= MAX_SIBLING_SIZE)
        })
        .map(|e| e.path())
        .collect();

    files.sort();
    files.truncate(MAX_FILES);

    for path in files {
        if resolution.is_done() {
            break;
        }

        let Ok(Some(content)) = crate::source::read_source(&path) else {
            continue;
        };

        let outline = Parsed::new(content, lang)
            .as_ref()
            .map_or_else(Vec::new, outline_entries);
        resolution.take(&outline, &path);
    }
}

/// The 2nd hop under each of `parents`: the callees its body calls.
///
/// `parents` are the callees the caller shows, in the order it shows them,
/// and `first_hop` is every callee the definition in `source`, the text of
/// `source_path`, calls; a parent in that file is read from `source`.
/// `budget` caps the 2nd-hop callees kept across all parents, in that order. Each parent still
/// resolves all of its own, so its node counts what the budget cut. A 2nd-hop
/// callee is left out when it is in `first_hop` or kept under an earlier
/// parent, which also stops cycles.
#[must_use]
pub fn resolve_second_hops(
    parents: Vec<ResolvedCallee>,
    first_hop: &[ResolvedCallee],
    (source_path, source): (&Path, &Parsed),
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
        let mut children = if parent.file == source_path {
            resolve_second_hop(&parent, source, bloom, &visited)
        } else {
            parse_file(&parent.file).map_or_else(Vec::new, |parsed| {
                resolve_second_hop(&parent, &parsed, bloom, &visited)
            })
        };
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

/// The code file at `path`, parsed. `None` when it cannot be read or is
/// not code with a grammar.
fn parse_file(path: &Path) -> Option<Parsed> {
    let content = crate::source::read_source(path).ok().flatten()?;
    let crate::types::FileType::Code(lang) =
        crate::lang::detect_file_type_with_content(path, &content)
    else {
        return None;
    };
    Parsed::new(content, lang)
}

/// Resolve 2nd-hop callees for a single parent callee, defined in `parsed`,
/// leaving out the parent itself and every callee already `visited`.
fn resolve_second_hop(
    parent: &ResolvedCallee,
    parsed: &Parsed,
    bloom: &crate::index::bloom::BloomFilterCache,
    visited: &HashSet<(PathBuf, u32)>,
) -> Vec<ResolvedCallee> {
    let def_range = Some((parent.start_line, parent.end_line));
    let nested_names = extract_callee_names(parsed, def_range);

    if nested_names.is_empty() {
        return Vec::new();
    }

    let mut resolved = resolve_callees(&nested_names, &parent.file, parsed, bloom);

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
    use crate::parsed::parse;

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
        let ts = parse(ts, Lang::TypeScript);
        let names = extract_callee_names(&ts, Some((10, 13)));
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let resolved: Vec<(String, u32)> =
            resolve_callees(&names, Path::new("store.ts"), &ts, &bloom)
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
        let names = extract_callee_names(&parse(kotlin, crate::types::Lang::Kotlin), None);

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
        let names = extract_callee_names(&parse(rust, Lang::Rust), None);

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
            assert_eq!(extract_callee_names(&parse(source, lang), None), want, "{lang:?}");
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
            extract_callee_names(&parse(elixir, Lang::Elixir), Some((2, 4))),
            ["build", "is_map", "run"]
        );
        assert_eq!(
            extract_callee_names(&parse(elixir, Lang::Elixir), Some((5, 5))),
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
        let names = extract_callee_names(&parse(rust, Lang::Rust), None);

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

        let names = extract_callee_names(&parse(php, Lang::Php), None);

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
        let names = extract_callee_names(&parse(elixir, Lang::Elixir), None);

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

    /// What defines something or names a module in Elixir is a `call` too,
    /// and no callee of the code around it.
    #[test]
    fn an_elixir_keyword_is_not_a_callee() {
        let elixir = "defmodule A do\n  use B\n  import C\n  alias D.E\n  require F\n  defoverridable run: 1\n  defstruct [:a]\n  setup()\nend\n";
        let names = extract_callee_names(&parse(elixir, Lang::Elixir), None);
        assert_eq!(names, ["setup"]);
    }

    /// A Go file reaches the functions of the other files of its directory
    /// without an import. The package is not built from its tests, nor from
    /// a file of another kind.
    #[test]
    fn go_callees_are_found_in_the_files_the_package_is_built_from() {
        let tmp = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| std::fs::write(tmp.path().join(name), text).unwrap();
        let source = "package p\n\nfunc run() {\n\tbuilt()\n\ttested()\n\tnoted()\n}\n";
        write("a.go", source);
        write("b.go", "package p\n\nfunc built() {}\n");
        write("b_test.go", "package p\n\nfunc tested() {}\n");
        write("b.txt", "package p\n\nfunc noted() {}\n");
        let parsed = parse(source, Lang::Go);
        let names = extract_callee_names(&parsed, None);
        assert_eq!(names, ["built", "noted", "tested"]);
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let found = resolve_callees(&names, &tmp.path().join("a.go"), &parsed, &bloom);
        let found: Vec<&str> = found.iter().map(|callee| callee.name.as_str()).collect();
        assert_eq!(found, ["built"]);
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
        let names = extract_callee_names(&parse(elixir, Lang::Elixir), None);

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
            extract_callee_names(&parse(ruby, Lang::Ruby), None),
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
            extract_callee_names(&parse(scala, Lang::Scala), Some((5, 9))),
            ["List", "map", "subtotal", "tax"]
        );
    }
}

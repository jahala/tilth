//! The public surface of `tilth-core`, exercised from outside the crate: a
//! consumer with only this crate must be able to do all of it. Four inline
//! language samples, per-module imports in Go, Rust, Python and TypeScript
//! with what each binds, the units imports name, a two-file callers case,
//! a two-file deps case and the outline cache.

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use tilth_core::canonical;

use tilth_core::{
    analyze_deps, detect_file_type, detect_file_type_with_content, extract_import_source,
    extract_imports, find_callers_batch, is_external, is_import_line, is_test_file,
    outline_entries, resolve_related_files, resolve_units, rust_mod_declarations, test_entries,
    Binding, BloomFilterCache, Call, CallerMatch, CallerWalk, Dependent, DepsResult, FileType,
    Import, Lang, Link, LocalDep, ModDecl, Outline, OutlineEntry, OutlineKind, Parsed, TestEntry,
    TestKind, TilthError, Unit, Walk, WalkConfig,
};

struct Sample {
    file: &'static str,
    lang: Lang,
    source: &'static str,
    function: &'static str,
    import_line: &'static str,
    import_source: &'static str,
}

const SAMPLES: &[Sample] = &[
    Sample {
        file: "greet.ts",
        lang: Lang::TypeScript,
        source: "import { readFileSync } from \"fs\";\n\nexport function greet(name: string): string {\n  return `hello ${name}`;\n}\n\ndescribe(\"greet\", () => {\n  it(\"greets by name\", () => {\n    expect(greet(\"tilth\")).toBe(\"hello tilth\");\n  });\n});\n",
        function: "greet",
        import_line: "import { readFileSync } from \"fs\";",
        import_source: "fs",
    },
    Sample {
        file: "greet.py",
        lang: Lang::Python,
        source: "from os import path\n\n\ndef greet(name):\n    return f\"hello {name}\"\n\n\ndef test_greet():\n    assert greet(\"tilth\") == \"hello tilth\"\n",
        function: "greet",
        import_line: "from os import path",
        import_source: "os",
    },
    Sample {
        file: "greet.rs",
        lang: Lang::Rust,
        source: "use std::fs;\n\npub fn greet(name: &str) -> String {\n    format!(\"hello {name}\")\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn greets() {\n        assert_eq!(super::greet(\"tilth\"), \"hello tilth\");\n    }\n}\n",
        function: "greet",
        import_line: "use std::fs;",
        import_source: "std::fs",
    },
    Sample {
        file: "greet.go",
        lang: Lang::Go,
        source: "package greet\n\nimport \"fmt\"\n\nfunc Greet(name string) string {\n\treturn fmt.Sprintf(\"hello %s\", name)\n}\n\nfunc TestGreet(t *testing.T) {\n\tif Greet(\"tilth\") != \"hello tilth\" {\n\t\tt.Fatal(\"wrong greeting\")\n\t}\n}\n",
        function: "Greet",
        import_line: "import \"fmt\"",
        import_source: "fmt",
    },
];

#[expect(
    clippy::unwrap_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn line_of(source: &str, needle: &str) -> u32 {
    let idx = source
        .lines()
        .position(|l| l.contains(needle))
        .unwrap_or_else(|| panic!("{needle:?} not in sample"));
    u32::try_from(idx + 1).unwrap()
}

/// `source` parsed with `lang`'s grammar.
#[expect(
    clippy::unwrap_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn parse(source: &str, lang: Lang) -> Parsed {
    Parsed::new(source.to_owned(), lang).unwrap()
}

/// The outline entries of `source`, parsed with `lang`'s grammar.
fn entries_of(source: &str, lang: Lang) -> Vec<OutlineEntry> {
    outline_entries(&parse(source, lang))
}

fn find_entry<'a>(entries: &'a [OutlineEntry], name: &str) -> Option<&'a OutlineEntry> {
    entries.iter().find_map(|e| {
        if e.name == name {
            Some(e)
        } else {
            find_entry(&e.children, name)
        }
    })
}

#[test]
fn detects_languages_by_path() {
    for s in SAMPLES {
        assert_eq!(
            detect_file_type(Path::new(s.file)),
            FileType::Code(s.lang),
            "{}",
            s.file
        );
    }
    assert_eq!(
        detect_file_type(Path::new("view.tsx")),
        FileType::Code(Lang::Tsx)
    );
    assert_eq!(
        detect_file_type(Path::new("app.js")),
        FileType::Code(Lang::JavaScript)
    );
    assert_eq!(detect_file_type(Path::new("notes.md")), FileType::Markdown);
}

#[test]
fn a_header_is_detected_by_its_content() {
    let header = Path::new("widget.h");
    assert_eq!(detect_file_type(header), FileType::Code(Lang::C));
    assert_eq!(
        detect_file_type_with_content(header, "class Widget {\n};\n"),
        FileType::Code(Lang::Cpp)
    );
    assert_eq!(
        detect_file_type_with_content(header, "struct widget { int w; };\n"),
        FileType::Code(Lang::C)
    );
}

#[test]
fn outlines_name_the_function_with_a_plausible_range() {
    for s in SAMPLES {
        let entries = entries_of(s.source, s.lang);
        let entry = find_entry(&entries, s.function)
            .unwrap_or_else(|| panic!("{}: no outline entry named {}", s.file, s.function));
        assert_eq!(entry.kind, OutlineKind::Function, "{}", s.file);
        let def_line = line_of(s.source, s.function);
        assert!(
            entry.start_line <= def_line && def_line <= entry.end_line,
            "{}: {} spans {}-{}, definition is on line {def_line}",
            s.file,
            s.function,
            entry.start_line,
            entry.end_line
        );
    }
}

#[test]
fn a_parse_holds_its_text_and_language() {
    for s in SAMPLES {
        let parsed = Parsed::new(s.source.to_owned(), s.lang)
            .unwrap_or_else(|| panic!("{}: did not parse", s.file));
        assert_eq!(parsed.text(), s.source, "{}", s.file);
        assert_eq!(parsed.lang(), s.lang, "{}", s.file);
    }
}

#[test]
fn a_language_without_a_grammar_does_not_parse() {
    assert!(Parsed::new("FROM rust:1\n".to_owned(), Lang::Dockerfile).is_none());
}

#[test]
fn the_cache_parses_a_file_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.rs");
    fs::write(&path, "pub fn greet() {}\n").unwrap();
    let cache = tilth_core::cache::OutlineCache::new();

    let first = cache.parsed(&path).unwrap();
    assert_eq!(first.text(), "pub fn greet() {}\n");
    assert_eq!(first.lang(), Lang::Rust);
    assert!(std::sync::Arc::ptr_eq(
        &first,
        &cache.parsed(&path).unwrap()
    ));
}

#[test]
fn the_cache_outlines_a_file_until_it_changes() {
    let dir = tempfile::tempdir().unwrap();
    let cache = tilth_core::cache::OutlineCache::new();
    let ts = &SAMPLES[0];
    for name in ["greet.ts", "greet.test.ts"] {
        fs::write(dir.path().join(name), ts.source).unwrap();
    }
    let path = dir.path().join("greet.ts");

    let first: std::sync::Arc<Outline> = cache.outline(&path).unwrap();
    assert_eq!(first.lang, Lang::TypeScript);
    assert!(find_entry(&first.entries, ts.function).is_some());
    assert_eq!(first.imports[0].source, ts.import_source);
    assert!(first.tests.is_empty(), "greet.ts is no test file");
    assert!(std::sync::Arc::ptr_eq(
        &first,
        &cache.outline(&path).unwrap()
    ));

    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(1);
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: a test opens a file it wrote to set its time"
    )]
    let file = fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(later).unwrap();
    assert!(!std::sync::Arc::ptr_eq(
        &first,
        &cache.outline(&path).unwrap()
    ));

    let test_file = cache.outline(&dir.path().join("greet.test.ts")).unwrap();
    assert_eq!(test_file.tests.len(), 2, "a suite and its case");
}

#[test]
fn import_lines_are_recognised_and_their_source_extracted() {
    for s in SAMPLES {
        assert!(
            is_import_line(s.import_line, s.lang),
            "{}: {:?}",
            s.file,
            s.import_line
        );
        assert!(
            !is_import_line(s.function, s.lang),
            "{}: a bare name is not an import",
            s.file
        );
        assert_eq!(
            extract_import_source(s.import_line, Some(s.lang)),
            s.import_source,
            "{}",
            s.file
        );
        assert!(
            is_external(s.import_source, s.lang),
            "{}: {} is external",
            s.file,
            s.import_source
        );
    }
    assert!(!is_external("./util", Lang::TypeScript));
    assert!(!is_external("crate::util", Lang::Rust));
}

/// `(source, line, start_line, end_line)` of each import, for a readable assert.
fn imports_of(content: &str, lang: Lang) -> Vec<(String, u32, u32, u32)> {
    extract_imports(&parse(content, lang))
        .into_iter()
        .map(|i: Import| (i.source, i.line, i.start_line, i.end_line))
        .collect()
}

fn owned(expected: &[(&str, u32, u32, u32)]) -> Vec<(String, u32, u32, u32)> {
    expected
        .iter()
        .map(|&(s, l, a, b)| (s.to_string(), l, a, b))
        .collect()
}

/// A statement that names several modules gives one import per module,
/// each on the line that names it, and each knows the statement it sits in.
#[test]
fn go_import_block_gives_one_import_per_spec() {
    let go = "package m\n\nimport \"errors\"\n\nimport (\n\t\"fmt\"\n\tx \"example.com/m/core\"\n\t_ \"example.com/m/seams\"\n)\n";
    assert_eq!(
        imports_of(go, Lang::Go),
        owned(&[
            ("errors", 3, 3, 3),
            ("fmt", 6, 5, 9),
            ("example.com/m/core", 7, 5, 9),
            ("example.com/m/seams", 8, 5, 9),
        ])
    );
}

#[test]
fn rust_use_group_gives_one_import_per_member() {
    let rust = "use crate::{core, seams::git};\nuse crate::{\n    read::{self, Outline},\n    error::Error as E,\n};\nuse std::fs;\n";
    assert_eq!(
        imports_of(rust, Lang::Rust),
        owned(&[
            ("crate::core", 1, 1, 1),
            ("crate::seams::git", 1, 1, 1),
            ("crate::read", 3, 2, 5),
            ("crate::read::Outline", 3, 2, 5),
            ("crate::error::Error", 4, 2, 5),
            ("std::fs", 6, 6, 6),
        ])
    );
}

/// Each member of a grouped statement binds its own name, and an alias
/// binds in place of the name.
#[test]
fn each_import_carries_the_names_it_binds() {
    let rust = "use crate::{color::ColorSpecs, util::PrinterPath as Path};\n";
    let bindings: Vec<(String, Vec<Binding>)> = extract_imports(&parse(rust, Lang::Rust))
        .into_iter()
        .map(|i| (i.source, i.bindings))
        .collect();
    assert_eq!(
        bindings,
        [
            (
                "crate::color::ColorSpecs".to_string(),
                vec![Binding::Source {
                    name: "ColorSpecs".to_string()
                }]
            ),
            (
                "crate::util::PrinterPath".to_string(),
                vec![Binding::Source {
                    name: "Path".to_string()
                }]
            ),
        ]
    );
}

/// A bodiless `mod` declares the file that holds its module, which the
/// related files include; an inline `mod` declares none.
#[test]
fn rust_mod_declaration_is_a_local_import() {
    let rust = "mod engine;\n#[path = \"sys/unix.rs\"]\nmod sys;\nmod tests {}\n";
    let decls: Vec<(String, Option<String>, u32)> = rust_mod_declarations(&parse(rust, Lang::Rust))
        .into_iter()
        .map(
            |ModDecl {
                 name,
                 path_attr,
                 line,
                 ..
             }| (name, path_attr, line),
        )
        .collect();
    assert_eq!(
        decls,
        [
            ("engine".to_string(), None, 1),
            ("sys".to_string(), Some("sys/unix.rs".to_string()), 3),
        ]
    );

    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("sys")).unwrap();
    fs::write(dir.path().join("engine.rs"), "").unwrap();
    fs::write(dir.path().join("sys/unix.rs"), "").unwrap();
    let related = resolve_related_files(&dir.path().join("main.rs"), &parse(rust, Lang::Rust));
    assert_eq!(
        related,
        [dir.path().join("engine.rs"), dir.path().join("sys/unix.rs")]
    );
}

#[test]
fn python_import_list_gives_one_import_per_module() {
    let python = "import os, json\nimport a.b as c\nfrom pkg import (\n    one,\n    two,\n)\nfrom . import sibling\n";
    assert_eq!(
        imports_of(python, Lang::Python),
        owned(&[
            ("os", 1, 1, 1),
            ("json", 1, 1, 1),
            ("a.b", 2, 2, 2),
            ("pkg", 3, 3, 6),
            (".", 7, 7, 7),
        ])
    );
}

#[test]
fn typescript_import_across_lines_names_its_module() {
    let ts = "import {\n  a,\n  b,\n} from \"./core\";\nimport \"./side\";\n";
    assert_eq!(
        imports_of(ts, Lang::TypeScript),
        owned(&[("./core", 4, 1, 4), ("./side", 5, 5, 5)])
    );
}

/// `(name, local_name, start_line, end_line)` of each export entry.
fn exports_of(content: &str, lang: Lang) -> Vec<(String, Option<String>, u32, u32)> {
    entries_of(content, lang)
        .into_iter()
        .filter(|e| e.kind == OutlineKind::Export)
        .map(|e| (e.name, e.local_name, e.start_line, e.end_line))
        .collect()
}

/// An export clause gives one export per specifier, named as it is
/// exported, with the local name where the two differ, on the clause's own
/// lines; a re-export clause the same.
#[test]
fn export_clause_gives_one_export_per_specifier() {
    let source = "function readPlan() {}\nfunction readNode() {}\nexport { readPlan as parsePlan, readNode };\nexport { x as y, z } from \"./y\";\nexport {\n  a,\n  b as c,\n};\n";
    let some = |s: &str| Some(s.to_string());
    for lang in [Lang::TypeScript, Lang::JavaScript] {
        assert_eq!(
            exports_of(source, lang),
            [
                ("parsePlan".to_string(), some("readPlan"), 3, 3),
                ("readNode".to_string(), None, 3, 3),
                ("y".to_string(), some("x"), 4, 4),
                ("z".to_string(), None, 4, 4),
                ("a".to_string(), None, 5, 8),
                ("c".to_string(), some("b"), 5, 8),
            ],
            "{lang:?}"
        );
    }
}

#[test]
fn related_files_resolve_a_relative_typescript_import() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("util.ts"), "export const x = 1;\n").unwrap();
    let main = dir.path().join("main.ts");
    let ts = parse("import { x } from \"./util\";\n", Lang::TypeScript);
    let related = resolve_related_files(&main, &ts);
    assert_eq!(related, vec![dir.path().join("util.ts")]);
}

/// A Go import names its package, the directory the go tool builds as one;
/// any other import names files.
#[test]
fn imports_resolve_to_the_units_a_reader_opens() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("go.mod"), "module example.com/shop\n").unwrap();
    fs::create_dir(dir.path().join("cart")).unwrap();
    fs::write(dir.path().join("cart").join("cart.go"), "package cart\n").unwrap();
    fs::write(dir.path().join("util.ts"), "export const x = 1;\n").unwrap();

    let go = "package main\n\nimport \"example.com/shop/cart\"\n";
    let units = resolve_units(&dir.path().join("main.go"), &parse(go, Lang::Go));
    assert_eq!(units, [Unit::Package(dir.path().join("cart"))]);

    let ts = "import { x } from \"./util\";\n";
    let units = resolve_units(&dir.path().join("main.ts"), &parse(ts, Lang::TypeScript));
    assert_eq!(units, [Unit::File(dir.path().join("util.ts"))]);
    assert_eq!(units[0].path(), dir.path().join("util.ts"));
}

#[test]
fn test_file_classification_is_by_path_below_the_scope() {
    let scope = Path::new("tests").join("app");
    assert!(is_test_file(&scope.join("greet.test.ts"), &scope));
    // Built with the platform's separator, so Windows checks `\` too.
    assert!(is_test_file(
        &scope.join("src").join("__tests__").join("greet.ts"),
        &scope
    ));
    assert!(!is_test_file(&scope.join("src").join("greet.ts"), &scope));
}

#[test]
fn typescript_test_structure_comes_back_as_data() {
    let ts = &SAMPLES[0];
    let entries: Vec<TestEntry> = test_entries(&parse(ts.source, ts.lang));
    assert_eq!(entries.len(), 2, "one suite, one case: {entries:?}");
    let suite = &entries[0];
    assert_eq!(suite.kind, TestKind::Suite);
    assert_eq!(suite.name, "greet");
    assert_eq!(suite.depth, 0);
    assert_eq!(suite.start_line, line_of(ts.source, "describe("));
    assert_eq!(suite.end_line, line_of(ts.source, "});") + 1);
    let case = &entries[1];
    assert_eq!(case.kind, TestKind::Case);
    assert_eq!(case.name, "greets by name");
    assert_eq!(case.depth, 1);
    assert_eq!(case.start_line, line_of(ts.source, "it("));
    assert!(case.end_line >= case.start_line);
    assert!(
        test_entries(&parse(SAMPLES[2].source, Lang::Rust)).is_empty(),
        "no describe/it walk for rust"
    );
}

#[test]
fn callers_across_two_files_name_the_calling_function_and_line() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a.rs"), "pub fn greet() {}\n").unwrap();
    fs::write(
        dir.path().join("b.rs"),
        "pub fn main() {\n    greet();\n}\n",
    )
    .unwrap();
    let bloom = BloomFilterCache::new();
    let targets: HashSet<String> = ["greet".to_string()].into_iter().collect();
    let walk: CallerWalk<Vec<(String, CallerMatch)>> = find_callers_batch(
        &targets,
        Walk::new(dir.path(), WalkConfig::default()),
        &bloom,
        None,
        |sites| sites,
    )
    .unwrap();
    assert!(walk.skipped_large.is_empty(), "{walk:?}");
    assert!(walk.retired.is_empty(), "without limits nothing retires");
    let found: Vec<(String, CallerMatch)> = walk.per_file.into_iter().flatten().collect();
    assert_eq!(found.len(), 1, "{found:?}");
    let (target, m) = &found[0];
    assert_eq!(target, "greet");
    assert_eq!(m.path.file_name().unwrap(), "b.rs");
    assert_eq!(m.line, 2);
    assert_eq!(m.calling_function, "main");
    assert_eq!(m.call_text, "greet();");
}

#[test]
fn dependency_analysis_runs_on_a_file_in_scope() {
    // The scope is canonical, as the CLI and the MCP server pass it.
    let tmp = tempfile::tempdir().unwrap();
    let root = canonical::path(tmp.path()).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"x\"\nversion = \"0.0.0\"\n",
    )
    .unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/a.rs"), "pub fn greet() {}\n").unwrap();
    fs::write(
        root.join("src/b.rs"),
        "use crate::a::greet;\n\npub fn main() {\n    greet();\n}\n",
    )
    .unwrap();
    let bloom = BloomFilterCache::new();
    let result: DepsResult =
        analyze_deps(&root.join("src/a.rs"), &root, &bloom, WalkConfig::default()).unwrap();
    assert_eq!(result.exported_count, 1, "a.rs exports greet");
    let used_by: &Vec<Dependent> = &result.used_by;
    assert_eq!(used_by.len(), 1, "{used_by:?}");
    assert_eq!(used_by[0].path.file_name().unwrap(), "b.rs");
    let calls: &Vec<Call> = &used_by[0].calls;
    assert_eq!(
        *calls,
        [Call {
            caller: "main".to_string(),
            name: "greet".to_string(),
            line: 4,
            link: Link::Imports,
        }],
        "the import binds greet"
    );
    assert_eq!(used_by[0].link(), Link::Imports);
    let uses: &Vec<LocalDep> = &result.uses_local;
    assert!(uses.is_empty(), "a.rs imports nothing: {uses:?}");
}

#[test]
fn a_text_outline_is_cached_under_the_cap_it_was_rendered_at() {
    let cache = tilth_core::cache::OutlineCache::new();
    let path = Path::new("guide.md");
    let mtime = std::time::SystemTime::UNIX_EPOCH;
    let render = |max_lines: usize| format!("at most {max_lines} lines");

    assert_eq!(
        &*cache.text_outline(path, mtime, 100, render),
        "at most 100 lines"
    );
    assert_eq!(
        &*cache.text_outline(path, mtime, 5, render),
        "at most 5 lines"
    );
    let hit = cache.text_outline(path, mtime, 100, |_| unreachable!("cached"));
    assert_eq!(&*hit, "at most 100 lines");
}

#[test]
fn the_error_type_is_a_real_error() {
    fn assert_error<E: std::error::Error + Send + Sync + 'static>() {}
    assert_error::<TilthError>();
}

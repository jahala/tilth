# tilth-core

The parsing substrate under [tilth](https://github.com/jahala/tilth), as a
library. It detects a file's language, parses it with tree-sitter into outline
entries and test structure, resolves imports, finds call sites, and analyses
file-level dependencies. It returns data; the `tilth` binary renders that data
for its CLI and MCP tools.

## The public surface

The items re-exported at the crate root are the API. The modules behind them
are shared with the `tilth` binary and carry no stability promise.

| Item | What it does |
|---|---|
| `detect_file_type(&Path) -> FileType` | The file's kind by extension or name; `FileType::Code(Lang)` for code. |
| `detect_file_type_with_content(&Path, &str) -> FileType` | The same, settled by content where the path is ambiguous: a `.h` header that holds C++ syntax is C++. Use it before parsing. |
| `Lang`, `FileType` | The languages tilth parses and the file kinds it outlines. |
| `Parsed::new(String, Lang) -> Option<Parsed>` | A text and its syntax tree; `None` for a language with no grammar, a parse that passes its bound of work (broken input on which a grammar's error recovery runs away), or a tree of more than 1,000 levels (a walk by recursion would overflow the stack). `text()` and `lang()` give them back. A text with merge conflicts that its grammar cannot read as it stands is parsed without their markers; `text()` still holds them. |
| `outline_entries(&Parsed) -> Vec<OutlineEntry>` | Definitions with kind, name, line range, signature and children. |
| `Outline::of(&Parsed, &Path) -> Outline` | What a file declares, uncapped: its `lang`, its `entries` (`outline_entries`), its `imports` (`extract_imports`), and its `tests` (`test_entries`) when `is_test_file` says it is a test file. |
| `OutlineEntry`, `OutlineKind` | The shape of an outline. A JS/TS export clause gives one `Export` entry per specifier, named as exported, with `local_name` set where it renames. |
| `is_test_file(&Path, &Path) -> bool` | Whether a file is a test file by its path, as each language's test tooling finds tests: by name (Go `*_test.go`, Python `test_*.py`, JavaScript and TypeScript `*.test.*`, Ruby `*_spec.rb`, Elixir `*_test.exs`, Bash `*.bats`, and more) or by a test directory such as `tests/`, `src/test/`, `__tests__/` or Kotlin's `src/commonTest/` below the scope the file was found under. |
| `test_entries(&Parsed) -> Vec<TestEntry>` | `describe`/`it`/`test` structure as data, with lines and depth. |
| `TestEntry`, `TestKind` | One suite or case. |
| `extract_imports(&Parsed) -> Vec<Import>` | Every module a file imports, one `Import` per module: a Go import block, a Rust `use` group and Python's `import os, json` each give one per module named, and a JavaScript or TypeScript `require("m")` call gives one. |
| `Import` | One module: its `source`, the `line` that names it, its statement's `start_line` and `end_line`, and for a Python `from m import a, b` the `names` it takes (each a name in `m` or a submodule of it). |
| `rust_mod_declarations(&Parsed) -> Vec<ModDecl>` | Every Rust `mod name;` in a file: the modules whose code is in a file of their own. `extract_imports` gives the `use` statements. |
| `ModDecl` | One declaration: the module's `name`, the file a `#[path]` attribute names, the inline modules it sits `within`, and its `line`. |
| `is_import_line(&str, Lang) -> bool` | Whether a line starts an import statement. |
| `extract_import_source(&str, Option<Lang>) -> String` | The source an import statement's text names, read as one source. |
| `is_external(&str, Lang) -> bool` | Whether that module lies outside the project. |
| `resolve_related_files(&Path, &Parsed) -> Vec<PathBuf>` | The local files a file's imports resolve to, with the files a Rust file's `mod` declarations name. |
| `find_callers_batch(&HashSet<String>, Walk, &BloomFilterCache, limits: Option<&HashMap<String, usize>>, per_file) -> Result<CallerWalk<T>, TilthError>` | Call sites of a set of symbols in the files a walk visits. `per_file` reduces each file's sites to what you keep; results come in path order, with the code files skipped for size that name a target. `limits` gives a target a number of sites after which the walk stops looking for it and goes on for the others; `retired` then names the targets whose counts are lower bounds. The walk ends once every target is retired. |
| `find_callers_and_owners(targets, owner_names, Walk, &BloomFilterCache, per_file) -> Result<CallerWalk<T>, TilthError>` | The same walk, which also hands `per_file` the types that define each of `owner_names`, found in the same parse. |
| `CallerWalk`, `CallerMatch`, `BloomFilterCache` | A walk's results; one call site; the per-file pre-filter the walk shares. |
| `Caller`, `SymbolPath` | Where a call site sits: `Caller::Definition` with the definition's `SymbolPath` (its `owner`, if a type or module holds it, and its `name`), or `Caller::TopLevel`. Each prints as a label, `Service.run` or `<top-level>`, and pads like a string. `CallerMatch::caller` and `Call::caller` hold one. |
| `analyze_deps(&Path, &Path, &BloomFilterCache, WalkConfig) -> Result<DepsResult, TilthError>` | What a file uses and what uses it. |
| `Walk` | Where and how one walk runs: its directory, an optional glob that narrows the files it visits (`*.rs`, or `!*.md` to leave some out), and its `WalkConfig`. `Walk::new(scope, config)` visits every file. |
| `WalkConfig` | How a walk runs: its worker threads (`None` lets the walker choose) and whether `.gitignore`, `.ignore` and Git exclude rules apply. `WalkConfig::default()` uses half the cores, between 2 and 6, and ignores gitignore-style files. |
| `DepsResult`, `LocalDep`, `Dependent`, `Call`, `Link` | The shape of a dependency report. |
| `TilthError` | The crate's error type: `InvalidQuery`, a `Walk` whose glob does not parse, or `IoError`, a file it cannot read, with the `path` and the system's error as `source`. It is `std::error::Error + Send + Sync`. |

`tests/api.rs` exercises each item from outside the crate.

## Versions

`tilth-core` and `tilth` share one version number and are released together.
The release workflow publishes `tilth-core` first, because the binary depends
on it by version.

`tilth-core` needs Rust 1.91 or newer, the `rust-version` both crates declare.

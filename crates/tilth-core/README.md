# tilth-core

The parsing substrate under [tilth](https://github.com/jahala/tilth), as a
library. It detects a file's language, parses it with tree-sitter into outline
entries and test structure, resolves imports, finds call sites, and analyses
file-level dependencies. It reads the keys and items of JSON, YAML and TOML
files too. It returns data; the `tilth` binary renders that data
for its CLI and MCP tools.

## The public surface

The items re-exported at the crate root are the API, and the table names each
of them. The modules behind them are private. The hidden module `program` names
what the `tilth` binary uses besides, and carries no stability promise.

A struct marked `#[non_exhaustive]` is one you read and the library makes, so
it can gain a field in any release: read its fields by name, and end a pattern
with `..`. The enums are exhaustive, so a new language or a new kind of error
breaks a `match` that names every case, and comes with a version that says so.

| Item | What it does |
|---|---|
| `detect_file_type(&Path) -> FileType` | The file's kind by extension or name; `FileType::Code(Lang)` for code. |
| `detect_file_type_with_content(&Path, &str) -> FileType` | The same, settled by content where the path is ambiguous: a `.h` header that holds C++ syntax is C++. Use it before parsing. |
| `Lang`, `FileType` | The languages tilth parses and the file kinds it outlines. |
| `Parsed::new(String, Lang) -> Option<Parsed>` | A text and its syntax tree; `None` for a language with no grammar, a parse that passes its bound of work (broken input on which a grammar's error recovery runs away), or a tree of more than 1,000 levels (a walk by recursion would overflow the stack). `text()` and `lang()` give them back. A text with merge conflicts that its grammar cannot read as it stands is parsed without their markers; `text()` still holds them. |
| `outline_entries(&Parsed) -> Vec<OutlineEntry>` | Definitions with kind, name, line range, signature and children. |
| `Outline::of(&Parsed, &Path) -> Outline` | What a file declares, uncapped: its `lang`, its `entries` (`outline_entries`), its `imports` (`extract_imports`), and its `tests` (`test_entries`) when `is_test_file` says it is a test file. |
| `LineRange` | Lines from a `first()` to a `last()`, counted from 1, both included. `new(first, last)` gives `None` for a pair that is no range, so one you hold is never empty or the wrong way round. `OutlineEntry`, `TestEntry` and `Import` give theirs as `lines()`. |
| `OutlineEntry`, `OutlineKind` | The shape of an outline. A JS/TS export clause gives one `Export` entry per specifier, named as exported, with `local_name` set where it renames. |
| `DataOutline::of(&str, DataFormat) -> Option<DataOutline>` | What a JSON, YAML or TOML text holds: its `entries`, and in `unread` the lines that could not be read. `by_path()` gives every entry with its path, `jobs.check.steps[2]`. `None` for a parse past the bounds `Parsed::new` has. |
| `DataEntry`, `DataKey` | One key, list item or document: its `key`, its `lines`, a short form of its `value` and the `entries` it holds. A `DataKey` prints as a step of a path. |
| `DataFormat` | The three formats; `DataFormat::of(&Path)` tells one by the file's ending. They are no `Lang`: they define, call and import nothing. |
| `is_test_file(&Path, &Path) -> bool` | Whether a file is a test file by its path, as each language's test tooling finds tests: by name (Go `*_test.go`, Python `test_*.py`, JavaScript and TypeScript `*.test.*`, Ruby `*_spec.rb`, Elixir `*_test.exs`, Bash `*.bats`, and more) or by a test directory such as `tests/`, `src/test/`, `__tests__/` or Kotlin's `src/commonTest/` below the scope the file was found under. |
| `test_entries(&Parsed) -> Vec<TestEntry>` | The `describe`/`context`/`it`/`test`/`specify` calls and the Bats cases of a file as data, with lines and depth. |
| `TestEntry`, `TestKind` | One suite or case. |
| `extract_imports(&Parsed) -> Vec<Import>` | Every module a file imports, one `Import` per module: a Go import block, a Rust `use` group and Python's `import os, json` each give one per module named, and a JavaScript or TypeScript `require("m")` call gives one. Both sides of a merge conflict are read. |
| `Import` | One module: its `source`, the `line` that names it, its statement's `start_line` and `end_line`, and its `bindings`, the names it binds in the file. |
| `Binding` | One name an import binds: `Source` for the module itself or the item a path ends in, `Member` for a name taken from the module (Python's `from m import a as b`), `Glob` for every public name of it. |
| `rust_mod_declarations(&Parsed) -> Vec<ModDecl>` | Every Rust `mod name;` in a file: the modules whose code is in a file of their own. `extract_imports` gives the `use` statements. |
| `ModDecl` | One declaration: the module's `name`, the file a `#[path]` attribute names (`path_attr`), the inline modules it sits `within`, and its `line`. |
| `is_external(&str, Lang) -> bool` | Whether an import's `source` names a module outside the project. |
| `resolve_related_files(&Path, &Parsed) -> Vec<PathBuf>` | The local files a file's imports resolve to, with the files a Rust file's `mod` declarations name. |
| `resolve_units(&Path, &Parsed) -> Vec<Unit>` | The same imports as units: a Go import as the package it names, any other as files. |
| `Unit` | What a reader opens a local dependency as: a `File`, or a `Package`, the directory whose files Go builds as one. |
| `find_callers_batch(&HashSet<String>, Walk, &BloomFilterCache, limits: Option<&HashMap<String, usize>>, per_file) -> Result<CallerWalk<T>, TilthError>` | Call sites of a set of symbols in the files a walk visits. `per_file` reduces each file's sites to what you keep; results come in path order, with the code files skipped for size that name a target and the unread sides of merge conflicts that call one. `limits` gives a target a number of sites after which the walk stops looking for it and goes on for the others; `retired` then names the targets whose counts are lower bounds. The walk ends once every target is retired, at the same file on every run. |
| `CallerWalk`, `CallerMatch`, `UnreadSide`, `BloomFilterCache` | A walk's results; one call site; a side of a merge conflict the parse left out; the per-file pre-filter the walk shares. |
| `Caller`, `SymbolPath` | Where a call site sits: `Caller::Definition` with the definition's `SymbolPath` (its `owner`, if a type or module holds it, and its `name`), or `Caller::TopLevel`. Each prints as a label, `Service.run` or `<top-level>`, and pads like a string. `CallerMatch::caller` and `Call::caller` hold one. |
| `analyze_deps(&Path, &Path, &BloomFilterCache, WalkConfig) -> Result<DepsResult, TilthError>` | What a file uses and what uses it. |
| `Walk` | Where and how one walk runs: its directory (`scope`), an optional `file` in it to visit alone, an optional `glob` that narrows the files it visits (`*.rs`, or `!*.md` to leave some out), and its `WalkConfig`. `Walk::new(scope, config)` visits every file. |
| `WalkConfig` | How a walk runs: its worker `threads` (`None` lets the walker choose), whether `.gitignore`, `.ignore` and Git exclude rules apply, and the `Cancel` that stops it. `WalkConfig::default()` uses half the cores, between 2 and 6, ignores gitignore-style files, and is never stopped. |
| `Cancel` | A flag that stops every walk that carries it once it is `set()`. Clones share the flag. |
| `DepsResult`, `LocalDep`, `Dependent`, `ImportLine`, `Call`, `Link` | The shape of a dependency report. |
| `TilthError` | The crate's error type: `InvalidQuery`, a `Walk` whose glob does not parse, or `IoError`, a file it cannot read, with the `path` and the system's error as `source`. It is `std::error::Error + Send + Sync`. |

`tests/api.rs` uses each item from outside the crate, and fails when this table
and the exports differ.

## Versions

`tilth-core` and `tilth` share one version number and are released together.
The release workflow publishes `tilth-core` first, because the binary depends
on it by version.

`tilth-core` needs Rust 1.91 or newer, the `rust-version` both crates declare.

# tilth-core

The part of [tilth](https://github.com/jahala/tilth) that reads code, as a
library. It parses a file with tree-sitter and tells you what the file defines
and imports. Across a project it finds who calls a function, and what depends
on a file. Everything it returns is data; the `tilth` program turns that data
into text.

```rust
use std::path::Path;
use tilth_core::{FileType, Outline, Parsed, detect_file_type_with_content};

let path = Path::new("src/till.rs");
let text = "pub struct Till;\n\nimpl Till {\n    pub fn close(&self) {}\n}\n";

let FileType::Code(lang) = detect_file_type_with_content(path, text) else {
    return;
};
let Some(parsed) = Parsed::new(text.to_owned(), lang) else {
    return; // no grammar for it, or too broken or too deep to parse
};
let outline = Outline::of(&parsed, path);
let till = &outline.entries[0];
assert_eq!((till.name.as_str(), till.start_line), ("Till", 1));
```

## What is in it

These are all the names of the crate. Their documentation has the details and
the limits.

### Files and languages

| Item | What it is |
|---|---|
| `detect_file_type` | The kind of a file by its name. |
| `detect_file_type_with_content` | The same, where the content decides: a `.h` file can be C or C++. Use it before you parse. |
| `FileType`, `Lang` | The kinds of file, and the languages. |
| `is_test_file` | Whether a file holds tests, by its name and folder. |
| `LineRange` | From a first line to a last, counted from 1, both included. |
| `TilthError` | What can go wrong. |

### One file

| Item | What it is |
|---|---|
| `Parsed` | A text and its syntax tree. |
| `Outline` | What a file defines, imports and tests, in one call. |
| `outline_entries` | The definitions alone. |
| `OutlineEntry`, `OutlineKind` | One definition with its lines, signature and members. |
| `test_entries` | The test suites and cases of a file. |
| `TestEntry`, `TestKind` | One suite or case. |
| `DataOutline` | The keys and list items of a JSON, YAML or TOML file. |
| `DataEntry`, `DataKey`, `DataFormat` | One key or item, what it is called, and the three formats. |

### Imports

| Item | What it is |
|---|---|
| `extract_imports` | Every module a file imports. |
| `Import`, `Binding` | One module, and the names the import gives the file. |
| `rust_mod_declarations` | Every `mod name;` of a Rust file. |
| `ModDecl` | One of them. |
| `is_external` | Whether an import leaves the project. |
| `resolve_related_files` | The project's own files behind a file's imports. |
| `resolve_units` | The same, with a Go import as the package it names. |
| `Unit` | A file, or a Go package. |

### A whole project

| Item | What it is |
|---|---|
| `find_callers_batch` | Every call of a set of names. |
| `CallerWalk`, `CallerMatch`, `UnreadSide` | What it found, one call, and a side of a merge conflict it could not read. |
| `Caller`, `SymbolPath` | Which definition a call is in. |
| `analyze_deps` | What a file uses, and what uses it. |
| `DepsResult`, `LocalDep`, `Dependent`, `ImportLine`, `Call`, `Link` | The parts of that answer. |
| `Walk`, `WalkConfig` | Which files to look at, and how. |
| `Cancel` | A flag that stops a search. |
| `BloomFilterCache` | Remembers which files cannot hold a name. Share one between calls. |

## Versions

`tilth-core` has the version number of `tilth`, and both are released together.
Structs marked `#[non_exhaustive]` can gain a field in any release. A new
language or kind of error adds a case to an enum, which breaks a `match` that
names every case, so it comes with a version that says so. The hidden module
`program` is for the `tilth` program and can change at any time.

It needs Rust 1.91 or newer.

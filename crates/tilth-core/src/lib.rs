//! tilth-core is the parsing substrate under the `tilth` binary.
//!
//! It detects a file's language, parses it with tree-sitter into outline
//! entries and test structure, resolves imports, finds call sites, and
//! analyses file-level dependencies. It reads the keys and items of JSON,
//! YAML and TOML files too. Everything it returns is data; the
//! `tilth` binary turns that data into the text its CLI and MCP tools print.
//!
//! The API is the set of items re-exported at this root.
#![forbid(unsafe_code)]
#![warn(missing_docs, unreachable_pub)]

mod bloom;
mod cache;
mod canonical;
mod conflict;
mod data;
mod error;
mod fingerprint;
mod imports;
mod lang;
mod lines;
mod manifests;
mod markdown;
mod outline;
mod parsed;
mod parser;
#[doc(hidden)]
pub mod program;
mod search;
mod shown;
mod source;
#[cfg(test)]
mod test_imports;
#[cfg(test)]
mod test_paths;
#[cfg(any(test, feature = "test-fixtures"))]
mod test_readers;
mod test_structure;
mod types;

pub use bloom::BloomFilterCache;
pub use data::{DataEntry, DataFormat, DataKey, DataOutline};
pub use error::TilthError;
pub use imports::{
    Unit, extract_imports, is_external, resolve_related_files, resolve_units, rust_mod_declarations,
};
pub use lang::import_rules::{Binding, Import, ModDecl};
pub use lang::{detect_file_type, detect_file_type_with_content, is_test_file};
pub use lines::LineRange;
pub use outline::{Outline, outline_entries};
pub use parsed::Parsed;
pub use search::callers::{CallerMatch, CallerWalk, UnreadSide, find_callers_batch};
pub use search::deps::{Call, Dependent, DepsResult, ImportLine, Link, LocalDep, analyze_deps};
pub use search::scope::{Caller, SymbolPath};
pub use search::walk::{Cancel, Walk, WalkConfig};
pub use test_structure::test_entries;
pub use types::{FileType, Lang, OutlineEntry, OutlineKind, TestEntry, TestKind};

/// Compiles and runs the example of the README with the tests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

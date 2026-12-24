//! tilth-core is the parsing substrate under the `tilth` binary.
//!
//! It detects a file's language, parses it with tree-sitter into outline
//! entries and test structure, resolves imports, finds call sites, and
//! analyses file-level dependencies. Everything it returns is data; the
//! `tilth` binary turns that data into the text its CLI and MCP tools print.
//!
//! The API is the set of items re-exported at this root.
#![forbid(unsafe_code)]
#![warn(missing_docs, unreachable_pub)]

mod cache;
mod canonical;
mod conflict;
mod error;
mod imports;
mod index;
mod lang;
mod manifests;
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

pub use error::TilthError;
pub use imports::{
    extract_import_source, extract_imports, is_external, is_import_line, resolve_related_files,
    resolve_units, rust_mod_declarations, Unit,
};
pub use index::bloom::BloomFilterCache;
pub use lang::import_rules::{Binding, Import, ModDecl};
pub use lang::{detect_file_type, detect_file_type_with_content, is_test_file};
pub use outline::{outline_entries, Outline};
pub use parsed::Parsed;
pub use search::callers::{find_callers_batch, CallerMatch, CallerWalk};
pub use search::deps::{analyze_deps, Call, Dependent, DepsResult, Link, LocalDep};
pub use search::scope::{Caller, SymbolPath};
pub use search::walk::{Cancel, Walk, WalkConfig};
pub use test_structure::test_entries;
pub use types::{FileType, Lang, OutlineEntry, OutlineKind, TestEntry, TestKind};

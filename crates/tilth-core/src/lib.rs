//! tilth-core is the parsing substrate under the `tilth` binary.
//!
//! It detects a file's language, parses it with tree-sitter into outline
//! entries and test structure, resolves imports, finds call sites, and
//! analyses file-level dependencies. Everything it returns is data; the
//! `tilth` binary turns that data into the text its CLI and MCP tools print.
//!
//! The documented surface is the set of items re-exported at this root. The
//! modules behind it are shared with the `tilth` binary and carry no
//! stability promise.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

#[doc(hidden)]
pub mod cache;
#[doc(hidden)]
pub mod canonical;
#[doc(hidden)]
pub mod conflict;
#[doc(hidden)]
pub mod error;
#[doc(hidden)]
pub mod imports;
#[doc(hidden)]
pub mod index;
#[doc(hidden)]
pub mod lang;
mod manifests;
#[doc(hidden)]
pub mod outline;
#[doc(hidden)]
pub mod parsed;
#[doc(hidden)]
pub mod parser;
#[doc(hidden)]
pub mod search;
#[doc(hidden)]
pub mod shown;
#[doc(hidden)]
pub mod source;
#[cfg(test)]
mod test_imports;
#[cfg(test)]
mod test_paths;
#[cfg(any(test, feature = "test-fixtures"))]
#[doc(hidden)]
pub mod test_readers;
#[doc(hidden)]
pub mod test_structure;
#[doc(hidden)]
pub mod types;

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
pub use search::callers::{find_callers_batch, Caller, CallerMatch, CallerWalk};
pub use search::deps::{analyze_deps, Call, Dependent, DepsResult, Link, LocalDep};
pub use search::scope::SymbolPath;
pub use search::walk::{Cancel, Walk, WalkConfig};
pub use test_structure::{test_entries, TestEntry, TestKind};
pub use types::{FileType, Lang, OutlineEntry, OutlineKind};

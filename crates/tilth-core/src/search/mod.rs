//! Cross-file queries over the parsed tree: the shared walker, call sites,
//! callees, enclosing scopes, sibling members and file-level dependencies.

pub(crate) mod bloom_walk;
mod callee_query;
pub(crate) mod callees;
pub(crate) mod callers;
pub(crate) mod deps;
mod form;
pub(crate) mod leads;
pub(crate) mod scope;
pub(crate) mod siblings;
pub(crate) mod walk;

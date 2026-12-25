//! What the `tilth` program uses beyond the documented items, by the module
//! each is from. It carries no promise to anyone else.

pub mod cache {
    pub use crate::cache::OutlineCache;
}
pub mod callees {
    pub use crate::search::callees::{
        Callees, ResolvedCallee, ResolvedCalleeNode, resolve_callees, resolve_second_hops,
    };
}
pub mod callers {
    pub use crate::search::callers::oversized_code_holding;
    pub use crate::search::leads::{Lead, Sought, find_callers};
}
pub mod canonical {
    pub use crate::canonical::path;
}
pub mod conflict {
    pub use crate::conflict::find;
}
pub mod definitions {
    pub use crate::lang::definitions::{Definition, Definitions, Reader, Thing};
}
pub mod deps {
    pub use crate::search::deps::MAX_EXPORTED_SYMBOLS;
}
pub mod detection {
    pub use crate::lang::detection::{
        MINIFIED_CHECK_THRESHOLD, is_generated_by_content, is_generated_by_name,
        is_minified_by_content, is_minified_by_name, read_head, read_prefix,
    };
}
pub mod imports {
    pub use crate::imports::extract_import_source;
}
pub mod lang {
    pub use crate::lang::{outline_language, package_root, refine_lang, test_convention, test_dir};
}
pub mod lines {
    pub use crate::lines::{line_of, lines_between, lines_of, lines_through};
}
pub mod manifests {
    pub use crate::manifests::{cargo_members, go_module_path, npm_members};
}
pub mod outline {
    pub use crate::outline::{
        header_end, heading_level, heading_text, parse_markdown, walk_top_level,
    };
}
pub mod parser {
    pub use crate::parser::{tree, tree_as_written, unread_sides};
}
pub mod scope {
    pub use crate::search::scope::{
        Holder, decorated_definition_line, definition_holder_at, definition_owner,
        enclosing_definition_at, matched_by_name, names_definition, names_module, split_qualified,
    };
}
pub mod shown {
    pub use crate::shown::path;
}
pub mod siblings {
    pub use crate::search::siblings::{ResolvedSibling, resolve_siblings};
}
pub mod source {
    pub use crate::source::{
        BINARY_WINDOW, LineBlocks, MAX_FILE_SIZE, MAX_LINE_LEN, OpenFile, STREAM_CHUNK,
        StreamFinder, file_holds, file_mentions, into_text, is_binary, max_file_size_label, read,
        read_chunks, read_source, read_to_string, strip_bom, strip_bom_bytes,
    };
}
pub mod spec {
    pub use crate::lang::spec::{OutlineWords, StripFamily, words};
}
pub mod table {
    pub use crate::lang::table::spec;
}
pub mod treesitter {
    pub use crate::lang::treesitter::{
        NodeTextMode, PASS_THROUGH_KINDS, WRAPPER_KINDS, declared_name, decorators_start,
        extract_definition_name, extract_impl_trait, extract_impl_type,
        extract_implemented_interfaces, is_body_of, is_or_body_of, node_text_simple, rebinds,
    };
}
pub mod types {
    pub use crate::types::truncate_str;
}
pub mod walk {
    pub use crate::search::walk::{ParallelWalk, base_walk_builder, narrow, walk_builder, walker};
}

/// Source and readers the tests of both crates share.
#[cfg(any(test, feature = "test-fixtures"))]
pub mod fixtures {
    pub use crate::conflict::UNREAD_THEIRS_FIXTURE;
    pub use crate::lang::c::C_DEFINITIONS_FIXTURE;
    pub use crate::lang::cpp::CPP_DEFINITIONS_FIXTURE;
    pub use crate::lang::go::GO_DECLARATIONS_FIXTURE;
}
#[cfg(any(test, feature = "test-fixtures"))]
pub mod parses {
    pub use crate::parsed::parses::of;
}
#[cfg(any(test, feature = "test-fixtures"))]
pub mod test_readers {
    pub use crate::test_readers::{OneByte, ThenFail, set_modified};
    #[cfg(unix)]
    pub use crate::test_readers::{make_pipe, unless_blocked_on};
}

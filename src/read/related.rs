//! The local files a file imports, which the "Related:" hint names.

use std::path::Path;

use super::size::TOKEN_THRESHOLD;
use crate::types::estimate_tokens;
use tilth_core::program::cache::OutlineCache;
use tilth_core::program::lang::refine_lang;
use tilth_core::{FileType, Unit, detect_file_type, resolve_units};

/// The local imports of `path` that the "Related:" hint names, when it is
/// large enough to be outlined.
pub(super) fn related_units(path: &Path, cache: &OutlineCache) -> Vec<Unit> {
    if !would_outline(path) {
        return Vec::new();
    }
    resolve_related_units(path, cache)
}

/// Would this file produce an outline (rather than full content) in default read mode?
fn would_outline(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| !m.is_dir() && estimate_tokens(m.len()) > TOKEN_THRESHOLD)
}

/// The local units a code file's imports name (see [`resolve_units`]). A
/// Rust file's `mod` declarations count as imports of their files. Returns
/// empty for non-code files, files with no imports, or when all imports are
/// external.
fn resolve_related_units(file_path: &Path, cache: &OutlineCache) -> Vec<Unit> {
    // The path alone says whether a file is code, so a log or data file of
    // any size is never read just to find it names no imports.
    let FileType::Code(lang) = detect_file_type(file_path) else {
        return Vec::new();
    };
    let Ok(Some(content)) = tilth_core::program::source::read_source(file_path) else {
        return Vec::new();
    };
    let lang = refine_lang(lang, file_path, &content);
    let parsed = cache.parsed(file_path, &content, lang);
    parsed.map_or_else(Vec::new, |parsed| resolve_units(file_path, &parsed))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pipe names no imports, and looking for them never blocks on one
    /// that has no writer, whether its name says code or not.
    #[cfg(unix)]
    #[test]
    fn a_pipe_never_blocks_the_imports_lookup() {
        use tilth_core::program::test_readers::{make_pipe, unless_blocked_on};
        let dir = tempfile::tempdir().unwrap();
        for name in ["main.rs", "server.log"] {
            let pipe = dir.path().join(name);
            make_pipe(&pipe);
            let cache = OutlineCache::new();
            let related = unless_blocked_on(&pipe, || resolve_related_units(&pipe, &cache));
            assert_eq!(
                related.expect("the imports lookup blocked on a pipe"),
                Vec::<Unit>::new(),
                "{name}"
            );
        }
    }
}

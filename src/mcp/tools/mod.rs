mod args;
mod definitions;
mod deps;
mod diff;
mod grok;
mod list;
mod read;
mod search;
mod unknown;
mod write;

pub(super) use definitions::{tool_definitions, tool_takes};
pub(super) use deps::tool_deps;
pub(super) use diff::tool_diff;
pub(super) use grok::tool_grok;
pub(super) use list::tool_list;
pub(super) use read::tool_read;
pub(super) use search::tool_search;
pub(super) use write::tool_write;

use std::path::PathBuf;

use tilth_core::WalkConfig;

use crate::scope::anchor_path;

/// The walk settings for one call: the server's `walk`, with the call's
/// `gitignore` argument, when it has one, deciding for this call alone.
///
/// Only a tool whose schema lists `gitignore` reads it, so no other tool
/// honours or refuses the argument.
const fn walk_for_call(gitignore: Option<bool>, walk: WalkConfig) -> WalkConfig {
    match gitignore {
        Some(respect_gitignore) => WalkConfig {
            respect_gitignore,
            ..walk
        },
        None => walk,
    }
}

/// Resolve a relative read path under the absolute-path discipline
/// (`anchor_path`). Absolute paths are used as-is; a relative path requires an
/// absolute `root`, otherwise it is unresolvable (the server cannot see the
/// caller's shell cwd).
pub(super) fn resolve_read_path(
    path: &std::path::Path,
    root: Option<&std::path::Path>,
) -> Result<PathBuf, String> {
    anchor_path(path, root, "path")
}

pub(super) fn apply_budget(output: &str, budget: Option<u64>) -> String {
    crate::budget::apply(output, budget.unwrap_or(crate::budget::DEFAULT_BUDGET))
}

/// Check that `capped`, a response to a call with no `budget`, is `full`
/// fitted to `DEFAULT_BUDGET`: within it by tilth's own estimate, built of
/// whole lines of `full` and lines that count what was left out, and
/// holding the line that says what was left out.
#[cfg(test)]
fn assert_fitted(capped: &str, full: &str) {
    use crate::budget::DEFAULT_BUDGET;
    use crate::fit::fits;
    assert!(!fits(full, DEFAULT_BUDGET), "the case must exceed the cap");
    assert!(
        fits(capped, DEFAULT_BUDGET),
        "~{} tokens over a cap of {DEFAULT_BUDGET}",
        crate::types::estimate_tokens(capped.len() as u64)
    );
    let whole: std::collections::HashSet<&str> = full.lines().collect();
    for line in capped.lines() {
        assert!(
            whole.contains(line) || line.trim_start().starts_with("... "),
            "not a whole line of the full response: {line:.120?}"
        );
    }
    assert!(
        capped.lines().any(|l| l.starts_with("... truncated: ")),
        "no note of what was left out: {capped:.400}"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_budget_none_caps_at_default() {
        // An output far larger than DEFAULT_BUDGET must be truncated even with
        // no explicit budget — otherwise a broad read/regex/list blows the host
        // ~25K tool-response limit.
        let oversized = format!(
            "# header line\n{}",
            "filler content that repeats and repeats\n".repeat(20_000)
        );
        let capped = apply_budget(&oversized, None);
        assert!(
            capped.len() < oversized.len(),
            "output should be truncated below the default budget"
        );
        assert!(
            capped.contains("truncated"),
            "truncation notice should be present: {}",
            &capped[capped.len().saturating_sub(120)..]
        );
    }

    #[test]
    fn resolve_read_path_relative_anchors_under_absolute_root() {
        // Guards the spec contract: a relative path + absolute root resolves under
        // root, not under the server's root. Prevents worktree agents from silently
        // reading the parent checkout.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let result = resolve_read_path(std::path::Path::new("src/foo.rs"), Some(root)).unwrap();
        assert_eq!(result, root.join("src/foo.rs"));
    }

    #[test]
    fn resolve_read_path_absolute_unaffected_by_root() {
        // Absolute paths must be used as-is regardless of root.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let other = tempfile::tempdir().unwrap();
        let abs = other.path().join("file.rs");
        let result = resolve_read_path(&abs, Some(root)).unwrap();
        assert_eq!(result, abs);
    }

    #[test]
    fn resolve_read_path_relative_no_root_errors() {
        // WHY (inverted from the old "no root → cwd-relative" guard): the old
        // behavior WAS the worktree bug — a relative path silently resolved
        // against the server's directory. It must now refuse with an actionable
        // message naming the path and the absolute-root escape hatch.
        let err = resolve_read_path(std::path::Path::new("src/foo.rs"), None).unwrap_err();
        assert!(
            err.contains("src/foo.rs") && err.contains("root"),
            "refusal must name the path and the root option: {err}"
        );
    }

    #[test]
    fn resolve_read_path_relative_relative_root_errors() {
        // A relative root reintroduces the cwd hazard, so it must be refused too.
        let err = resolve_read_path(
            std::path::Path::new("src/foo.rs"),
            Some(std::path::Path::new("relative/root")),
        )
        .unwrap_err();
        assert!(
            err.contains("root") && err.contains("relative"),
            "relative root must be refused: {err}"
        );
    }
}

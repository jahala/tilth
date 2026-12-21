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

use std::path::{Path, PathBuf};
use tilth_core::canonical;

use tilth_core::shown;
use tilth_core::WalkConfig;

use crate::Scope;

/// Anchor a caller-supplied path/scope under the absolute-path discipline:
/// the server cannot see the caller's live directory, so a relative path is
/// only resolvable when an absolute `root` is supplied to anchor it.
///
/// - **Absolute** path → used as-is (`root` ignored).
/// - **Relative** path + **absolute** `root` → joined under `root`.
/// - **Relative** path + **relative** `root` → `Err` (a relative root
///   reintroduces the cwd hazard it was meant to remove).
/// - **Relative** path + **no** `root` → `Err`.
///
/// `label` names the offending input in the error (e.g. `path` / `scope`).
fn anchor_path(
    raw: &std::path::Path,
    root: Option<&std::path::Path>,
    label: &str,
) -> Result<PathBuf, String> {
    if raw.is_absolute() {
        return Ok(raw.to_path_buf());
    }
    match root {
        Some(r) if r.is_absolute() => Ok(r.join(raw)),
        Some(r) => Err(format!(
            "relative {label} \"{}\" cannot be resolved: \"root\" is itself relative (\"{}\"). \
             Set \"root\" to an absolute checkout directory (the server cannot see your shell's cwd).",
            shown::path(raw),
            shown::path(r),
        )),
        None => Err(format!(
            "relative {label} \"{}\" cannot be resolved: pass an absolute {label}, or set \"root\" \
             to an absolute checkout directory (the server cannot see your shell's cwd).",
            shown::path(raw),
        )),
    }
}

/// What a call gets when it needs the server's root and the server has none.
/// The one wording for every tool, so a missing root reads the same wherever
/// it stops a call.
pub(super) const NO_ROOT: &str =
    "the server has no project root: the directory it was launched in \
    cannot be read, and no --scope or client root was given. Pass an absolute path or scope, \
    or set \"root\" to an absolute checkout directory.";

/// `server_root`, or [`NO_ROOT`] when there is none.
pub(super) fn require_root(server_root: Option<&Path>) -> Result<&Path, String> {
    server_root.ok_or_else(|| NO_ROOT.to_string())
}

/// Resolve a call's `scope` under the absolute-path discipline (`anchor_path`).
///
/// The require-root discipline fires ONLY when a caller EXPLICITLY passes a
/// relative `scope` without an absolute `root` — that is a deliberate but
/// unresolvable request, since the server cannot see the caller's shell cwd.
///
/// When `scope` is **absent entirely**, the scope is `root` when it is
/// absolute: it is the caller's checkout, and searching the server's root
/// instead answered from the wrong tree in worktree setups. Otherwise it is
/// `server_root`, the project the server was started for: no refusal, no
/// `root` requirement. A bare repo-wide search (no `scope`, no `root`) must
/// keep working — that is the default flow of every session.
///
/// When the anchored path names a file, the scope is that file
/// ([`Scope::File`]); each tool decides what a file means to it. A file
/// never falls back to `root`: that widened a narrowing argument to the
/// whole checkout.
///
/// `walk` is the call's walk settings; the hint for a missing scope scans
/// with them, so it names only directories the search would visit.
///
/// When the anchored path does not exist:
/// - If an absolute `root` is available, fall back to `root` with a soft warning
///   (the caller's checkout exists; the scope subdir simply does not).
/// - If no absolute `root` is available, return `Err` — there is no safe anchor
///   to fall back to, and silently searching the server's root is the worktree
///   hazard.
pub(super) fn resolve_scope(
    scope: Option<&str>,
    root: Option<&Path>,
    server_root: Option<&Path>,
    walk: WalkConfig,
) -> Result<(Scope, Option<String>), String> {
    let absolute_root = root.filter(|r| r.is_absolute());
    let Some(raw_str) = scope else {
        let scope = absolute_root.map_or_else(|| require_root(server_root), Ok)?;
        return Ok((Scope::Dir(scope.to_path_buf()), None));
    };
    let raw = Path::new(raw_str);

    let anchored = anchor_path(raw, root, "scope")?;
    let resolved = canonical::path(&anchored).unwrap_or(anchored);
    if let Some(scope) = Scope::at(&resolved) {
        return Ok((scope, None));
    }
    // The scope does not exist at all, usually a typo. Falling back to root
    // with a warning is a deliberate choice for weaker models, which often
    // pass invalid directory paths (added in v0.5.0). A file never reaches
    // here: it is a clear request to narrow, and widening it would be
    // silently wrong.
    //
    // The server's root is no fallback: it may be another checkout than
    // the caller's. Use `root` when available (that IS the caller's
    // checkout); error when there is no safe anchor.
    //
    // Both answers name the directory the caller probably meant
    // (`missing_scope_hint`), the same hint the CLI's refusal carries.
    // With no project at all, "/" lets the hint scan inside a checkout
    // only.
    let project = absolute_root
        .or(server_root)
        .unwrap_or_else(|| Path::new("/"));
    let hint = crate::missing_scope_hint(raw, &resolved, project, walk);
    let Some(root) = absolute_root else {
        return Err(format!(
            "scope \"{raw_str}\" is not a valid directory and no absolute root was provided to fall back to. \
             Pass an absolute scope or set \"root\" to an absolute checkout directory. {hint}"
        ));
    };
    Ok((
        Scope::Dir(root.to_path_buf()),
        Some(format!(
            "scope \"{raw_str}\" is not a valid directory, searching the root/checkout directory instead. {hint}\n\n"
        )),
    ))
}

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
    use crate::budget::{fits, DEFAULT_BUDGET};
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

    /// A call that names no scope searches the server's root, whatever the
    /// process's working directory is.
    #[test]
    fn resolve_scope_no_arg_no_root_defaults_to_the_server_root() {
        let tmp = tempfile::tempdir().unwrap();
        let scope = None;
        let (scope, warning) =
            resolve_scope(scope, None, Some(tmp.path()), WalkConfig::default()).unwrap();
        assert_eq!(scope, Scope::Dir(tmp.path().to_path_buf()));
        assert!(warning.is_none());
    }

    /// Without a server root, a call that names no scope has nothing to
    /// search, and says so in its result.
    #[test]
    fn resolve_scope_no_arg_without_any_root_is_refused() {
        let scope = None;
        let err = resolve_scope(scope, None, None, WalkConfig::default()).unwrap_err();
        assert_eq!(err, NO_ROOT);
    }

    #[test]
    fn resolve_scope_explicit_absolute_arg() {
        let tmp = tempfile::tempdir().unwrap();
        let scope = Some(tmp.path().to_str().unwrap());
        let (scope, warning) = resolve_scope(scope, None, None, WalkConfig::default()).unwrap();
        assert_eq!(scope, Scope::Dir(canonical::path(tmp.path()).unwrap()));
        assert!(warning.is_none());
    }

    #[test]
    fn resolve_scope_no_arg_defaults_to_root_when_given() {
        // `root` is the caller's checkout. With scope omitted, searching the
        // server's root instead answered from the wrong tree in worktree setups
        // (0 matches, header "in ."), so an omitted scope means "all of root".
        let scope = None;
        let tmp = tempfile::tempdir().unwrap();
        let (scope, warning) =
            resolve_scope(scope, Some(tmp.path()), None, WalkConfig::default()).unwrap();
        assert_eq!(scope, Scope::Dir(tmp.path().to_path_buf()));
        assert!(warning.is_none());
    }

    #[test]
    fn resolve_scope_no_arg_relative_root_keeps_the_server_root() {
        // A relative root cannot anchor anything (the server cannot see the
        // caller's cwd), so an omitted scope keeps the default flow.
        let tmp = tempfile::tempdir().unwrap();
        let scope = None;
        let (scope, warning) = resolve_scope(
            scope,
            Some(Path::new("rel")),
            Some(tmp.path()),
            WalkConfig::default(),
        )
        .unwrap();
        assert_eq!(scope, Scope::Dir(tmp.path().to_path_buf()));
        assert!(warning.is_none());
    }

    #[test]
    fn resolve_scope_relative_arg_no_root_errors() {
        // A relative scope with no root is unresolvable (same hazard as omitted).
        let scope = Some("src");
        let err = resolve_scope(scope, None, None, WalkConfig::default()).unwrap_err();
        assert!(err.contains("relative scope"), "got: {err}");
    }

    #[test]
    fn resolve_scope_relative_arg_relative_root_errors() {
        // A relative root reintroduces the cwd hazard, so it must be refused.
        let scope = Some("src");
        let err = resolve_scope(
            scope,
            Some(std::path::Path::new("relative/root")),
            None,
            WalkConfig::default(),
        )
        .unwrap_err();
        assert!(
            err.contains("root") && err.contains("relative"),
            "relative root must be refused: {err}"
        );
    }

    /// #515: a file resolves to itself, whether named relative to `root` or
    /// absolutely; each tool decides what a file scope means to it.
    #[test]
    fn resolve_scope_names_a_file() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("src")).unwrap();
        let file = tmp.path().join("src/x.py");
        std::fs::write(&file, "").unwrap();
        let want = Scope::File(canonical::path(&file).unwrap());
        for (scope, root) in [
            ("src/x.py", Some(tmp.path())),
            (file.to_str().unwrap(), None),
        ] {
            let (got, warning) =
                resolve_scope(Some(scope), root, None, WalkConfig::default()).unwrap();
            assert_eq!(got, want, "{scope}");
            assert!(warning.is_none());
        }
    }

    #[test]
    fn resolve_scope_missing_dir_with_root_warns_and_returns_root() {
        // WHY: a missing anchored scope must fall back to the caller's root,
        // NOT to the server's root, which in a worktree setup may be the
        // wrong checkout. root IS the caller's checkout and is safe to use as
        // the fallback.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let scope = Some("/nonexistent/directory/zzz");
        let (scope, warning) =
            resolve_scope(scope, Some(root), None, WalkConfig::default()).unwrap();
        assert_eq!(
            scope,
            Scope::Dir(root.to_path_buf()),
            "fallback must be root, not the server root"
        );
        assert!(
            warning.is_some() && warning.unwrap().contains("not a valid directory"),
            "a soft warning must be present naming the issue"
        );
    }

    /// The fallback keeps searching the root, and now also names the
    /// directory the caller probably meant, so the next call can narrow.
    #[test]
    fn resolve_scope_missing_dir_warning_suggests_the_close_directory() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("src/search")).unwrap();
        let scope = Some("src/serach");
        let (scope, warning) =
            resolve_scope(scope, Some(tmp.path()), None, WalkConfig::default()).unwrap();
        assert_eq!(scope, Scope::Dir(tmp.path().to_path_buf()));
        let warning = warning.unwrap();
        assert!(
            warning.contains("searching the root/checkout directory instead")
                && warning.contains("Did you mean \"src/search\"?"),
            "{warning}"
        );
    }

    #[test]
    fn resolve_scope_missing_dir_no_root_error_suggests_the_close_directory() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("src/search")).unwrap();
        // A checkout: the hint scans for close names only inside one.
        std::fs::create_dir(tmp.path().join(".git")).unwrap();
        let typo = tmp.path().join("src/serach");
        let scope = Some(typo.to_str().unwrap());
        let err = resolve_scope(scope, None, None, WalkConfig::default()).unwrap_err();
        let want = tmp.path().join("src/search");
        assert!(
            err.contains(&format!("Did you mean \"{}\"?", shown::path(&want))),
            "{err}"
        );
    }

    #[test]
    fn resolve_scope_missing_dir_no_root_errors() {
        // WHY: with no root there is no safe fallback — falling back to the server root
        // is the worktree wrong-checkout hazard this PR closes. Must be a hard error.
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("zzz");
        let missing = missing.to_str().unwrap();
        let scope = Some(missing);
        let err = resolve_scope(scope, None, None, WalkConfig::default()).unwrap_err();
        assert!(
            err.contains(missing) && err.contains("not a valid directory"),
            "error must name the missing scope: {err}"
        );
    }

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

    #[test]
    fn resolve_scope_with_absolute_root_anchors_relative_scope() {
        // resolve_scope(Some(abs_root)) must resolve a relative scope under root,
        // not under cwd — same contract as resolve_read_path.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sub = root.join("sub");
        std::fs::create_dir(&sub).unwrap();
        let scope = Some("sub");
        let (scope, warning) =
            resolve_scope(scope, Some(root), None, WalkConfig::default()).unwrap();
        assert_eq!(scope, Scope::Dir(canonical::path(&sub).unwrap()));
        assert!(warning.is_none());
    }

    #[test]
    fn anchor_path_dotdot_not_normalized() {
        // WHY: anchor_path uses root.join(raw) without normalizing `..` components.
        // A path like "../../y" with root "/x" produces "/x/../../y", not "/y".
        // This pins the current behavior so any future traversal normalization is
        // a deliberate, reviewed change — not an accidental side-effect.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let raw = std::path::Path::new("../../y");
        let result = anchor_path(raw, Some(root), "path").unwrap();
        assert_eq!(result, root.join("..").join("..").join("y"));
    }
}

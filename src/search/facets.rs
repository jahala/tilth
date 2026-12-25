//! The groups a symbol search shows its hits in: definitions,
//! implementations, tests, and usages in the definition's package and
//! outside it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::types::{FacetKind, FacetTotals, Hit, HitKind};

/// The facet a match falls in, short of the local/cross split of usages,
/// which needs the primary definition's package.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Implementation,
    Definition,
    Test,
    Usage,
}

fn kind(m: &Hit, scope: &Path) -> Kind {
    match m.kind {
        HitKind::Impl { .. } => Kind::Implementation,
        HitKind::Definition { .. } | HitKind::Heading { .. } => Kind::Definition,
        HitKind::Usage if is_test_match(m, scope) => Kind::Test,
        HitKind::Usage => Kind::Usage,
    }
}

/// The package root of the primary definition, which decides whether a usage
/// is local or cross-package.
fn primary_package(primary_def: Option<&Hit>) -> Option<PathBuf> {
    primary_def
        .and_then(|m| m.path.parent())
        .and_then(tilth_core::program::lang::package_root)
        .map(std::path::Path::to_path_buf)
}

/// `hits` by facet, in `FacetKind::ALL` order, each in the order given.
/// `scope` is the directory the search walked.
pub fn facet<'a>(
    hits: &'a [Hit],
    scope: &Path,
) -> [(FacetKind, Vec<&'a Hit>); FacetKind::ALL.len()] {
    let primary_pkg = primary_package(hits.iter().find(|m| m.is_definition()));
    let mut facets = FacetKind::ALL.map(|facet| (facet, Vec::new()));
    for m in hits {
        let facet = match kind(m, scope) {
            Kind::Definition => FacetKind::Definitions,
            Kind::Implementation => FacetKind::Implementations,
            Kind::Test => FacetKind::Tests,
            Kind::Usage if is_same_package(&m.path, primary_pkg.as_ref()) => FacetKind::UsagesLocal,
            Kind::Usage => FacetKind::UsagesCross,
        };
        facets[facet as usize].1.push(m);
    }
    facets
}

/// One file's matches counted by facet. A search keeps only its best matches
/// per file, so the facet totals are summed from these counts instead.
pub struct FileFacets {
    path: PathBuf,
    implementations: usize,
    definitions: usize,
    tests: usize,
    usages: usize,
}

/// Count one file's matches by facet. Every match in `matches` is in `path`,
/// found under `scope`.
pub fn count_file(path: &Path, scope: &Path, matches: &[Hit]) -> FileFacets {
    let mut counts = FileFacets {
        path: path.to_path_buf(),
        implementations: 0,
        definitions: 0,
        tests: 0,
        usages: 0,
    };
    for m in matches {
        match kind(m, scope) {
            Kind::Implementation => counts.implementations += 1,
            Kind::Definition => counts.definitions += 1,
            Kind::Test => counts.tests += 1,
            Kind::Usage => counts.usages += 1,
        }
    }
    counts
}

/// Sum per-file counts into the totals `facet` would give for every
/// match at once. `primary_def` is the first definition in ranked order.
pub fn totals(files: &[FileFacets], primary_def: Option<&Hit>) -> FacetTotals {
    let primary_pkg = primary_package(primary_def);
    // Files in one directory share a package root; look each directory up once.
    let mut local_dirs: HashMap<&Path, bool> = HashMap::new();
    let mut totals = FacetTotals::default();
    for f in files {
        totals[FacetKind::Implementations as usize] += f.implementations;
        totals[FacetKind::Definitions as usize] += f.definitions;
        totals[FacetKind::Tests as usize] += f.tests;
        if f.usages == 0 {
            continue;
        }
        let local = f.path.parent().is_some_and(|dir| {
            *local_dirs
                .entry(dir)
                .or_insert_with(|| is_same_package(&f.path, primary_pkg.as_ref()))
        });
        let facet = if local {
            FacetKind::UsagesLocal
        } else {
            FacetKind::UsagesCross
        };
        totals[facet as usize] += f.usages;
    }
    totals
}

/// Whether a match is test code: its file is a test file below `scope`, or
/// its line holds a test marker, as an in-source test's lines do.
fn is_test_match(m: &Hit, scope: &Path) -> bool {
    if tilth_core::is_test_file(&m.path, scope) {
        return true;
    }
    let text = &m.text;
    text.contains("#[test]")
        || text.contains("#[cfg(test)]")
        || text.contains("@Test")
        || text.contains("def test_")
        || text.contains("it(\"")
        || text.contains("it('")
        || text.contains("describe(\"")
        || text.contains("describe('")
        || text.contains("func Test")
}

/// Check if path is in the same package as the primary definition.
fn is_same_package(path: &Path, primary_pkg: Option<&PathBuf>) -> bool {
    let Some(pkg_root) = primary_pkg else {
        return false;
    };

    path.parent()
        .and_then(tilth_core::program::lang::package_root)
        .is_some_and(|p| p == pkg_root.as_path())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::MAIN_SEPARATOR_STR;
    use std::time::SystemTime;

    /// A usage in `path` whose line has no test marker, so only the path
    /// can make it a test.
    fn usage_in(path: &Path) -> Hit {
        Hit::new(
            path,
            1,
            "run();",
            true,
            1,
            SystemTime::UNIX_EPOCH,
            HitKind::Usage,
        )
    }

    /// A file under a `test`, `tests` or `spec` directory below the scope is
    /// a test with either separator. The check looked for `/tests/` in the
    /// path's text, which a Windows path never holds (#428).
    #[test]
    fn a_file_under_a_test_directory_is_a_test_on_every_platform() {
        let scope = PathBuf::from_iter([MAIN_SEPARATOR_STR, "repo"]);
        for dir in ["test", "tests", "spec"] {
            let path = scope.join(dir).join("a.rs");
            assert!(is_test_match(&usage_in(&path), &scope), "{path:?}");
        }
        for path in [
            scope.join("latest").join("a.rs"),
            scope.join("src").join("tests.rs"),
        ] {
            assert!(!is_test_match(&usage_in(&path), &scope), "{path:?}");
        }
    }
}

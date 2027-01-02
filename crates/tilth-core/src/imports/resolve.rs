//! From references to the files and packages they name.

use std::ops::Range;
use std::path::{Path, PathBuf};

use super::references;
use crate::canonical::normalize_path;
use crate::lang::import_rules::{Binding, Passes, Reference, Target};
use crate::lang::table::spec;
use crate::manifests::Manifests;
use crate::parsed::Parsed;
use crate::types::Lang;

/// The local files the imports of `parsed`, the text of `file_path`,
/// resolve to, each once, in the order they are named. A Rust file's `mod`
/// declarations count as imports of their files.
#[must_use]
pub fn resolve_related_files(file_path: &Path, parsed: &Parsed) -> Vec<PathBuf> {
    let manifests = Manifests::default();
    first_of_each(
        references(parsed)
            .iter()
            .flat_map(|reference| reference.resolve(file_path, parsed.lang(), &manifests)),
    )
}

/// The local units the imports of `parsed`, the text of `file_path`, name,
/// each once, in the order they are named: the same imports
/// [`resolve_related_files`] gives as files, with a package named as one
/// [`Unit`].
#[must_use]
pub fn resolve_units(file_path: &Path, parsed: &Parsed) -> Vec<Unit> {
    let manifests = Manifests::default();
    first_of_each(
        references(parsed)
            .iter()
            .flat_map(|reference| reference.takes(file_path, parsed.lang(), &manifests))
            .map(|taken| taken.unit),
    )
}

/// What a reader opens a local dependency as: a file, or a package, the
/// directory whose files the language builds as one. A Go import names a
/// package; every other import tilth resolves names files.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Unit {
    /// A file.
    File(PathBuf),
    /// The package's directory.
    Package(PathBuf),
}

impl Unit {
    /// The file, or the package's directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        match self {
            Self::File(path) | Self::Package(path) => path,
        }
    }
}

/// What an import takes from one unit it names.
pub(crate) struct Taken {
    pub(crate) unit: Unit,
    /// The files that hold what it takes: the unit's own, or its package's.
    pub(crate) files: Vec<PathBuf>,
    /// The names it binds, by what they stand for in those files.
    pub(crate) bindings: Vec<Binding>,
    /// For each entry in `bindings`, an optional narrower byte range where it
    /// holds (such as a `.then(...)` callback). `None` means the enclosing
    /// statement's scope.
    pub(crate) scopes: Vec<Option<Range<usize>>>,
    /// The names it passes on without binding them in its file.
    pub(crate) passes: Vec<Binding>,
}

/// `items` without repeats, each where it first appears.
fn first_of_each<T: PartialEq>(items: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut out = Vec::new();
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

impl Reference {
    /// The local files this reference of the file at `file_path`, of `lang`,
    /// names, reading project manifests through `manifests`.
    pub(crate) fn resolve(
        &self,
        file_path: &Path,
        lang: Lang,
        manifests: &Manifests,
    ) -> Vec<PathBuf> {
        let taken = self.takes(file_path, lang, manifests);
        first_of_each(taken.into_iter().flat_map(|taken| taken.files))
    }

    /// What this reference takes from each unit it names. A unit can come
    /// more than once.
    pub(crate) fn takes(&self, file_path: &Path, lang: Lang, manifests: &Manifests) -> Vec<Taken> {
        let bound = || self.import().map_or_else(Vec::new, |i| i.bindings.clone());
        let scope = self.binding_scope().map(|s| s.range.clone());
        let of_file = |file: PathBuf, bindings: Vec<Binding>| {
            let scopes = vec![scope.clone(); bindings.len()];
            Taken {
                unit: Unit::File(file.clone()),
                files: vec![file],
                bindings,
                scopes,
                passes: match self.passes() {
                    Passes::Names(names) => names.clone(),
                    _ => Vec::new(),
                },
            }
        };
        match self.target(file_path, lang, manifests) {
            Some(Target::Files(files)) => files
                .into_iter()
                .map(|file| of_file(file, bound()))
                .collect(),
            Some(Target::ByName(named)) => named
                .into_iter()
                .map(|(file, binding)| of_file(file, vec![binding]))
                .collect(),
            Some(Target::Package { dir, files }) => {
                let bindings = bound();
                let scopes = vec![scope; bindings.len()];
                vec![Taken {
                    unit: Unit::Package(dir),
                    files,
                    bindings,
                    scopes,
                    passes: Vec::new(),
                }]
            }
            None => Vec::new(),
        }
    }

    /// What the language's resolver says this reference names. Two spellings
    /// of one file (`./a`, `../dir/a`) give the same path.
    fn target(&self, file_path: &Path, lang: Lang, manifests: &Manifests) -> Option<Target> {
        let resolver = spec(lang).imports.resolver.as_ref()?;
        match (resolver.target)(self, file_path, manifests)? {
            Target::Files(files) => Some(Target::Files(
                files.iter().map(|file| normalize_path(file)).collect(),
            )),
            Target::ByName(named) => {
                let named = named.into_iter();
                Some(Target::ByName(
                    named
                        .map(|(file, name)| (normalize_path(&file), name))
                        .collect(),
                ))
            }
            package @ Target::Package { .. } => Some(package),
        }
    }
}

/// Whether tilth can tell which files `lang`'s imports name.
pub(crate) fn resolves_imports(lang: Lang) -> bool {
    spec(lang).imports.resolver.is_some()
}

/// Whether what uses `file`, of `lang`, imports it, by an import that tilth
/// resolves.
pub(crate) fn reached_by_import(file: &Path, lang: Lang, manifests: &Manifests) -> bool {
    let resolver = spec(lang).imports.resolver.as_ref();
    resolver.is_some_and(|resolver| (resolver.reached_by_import)(file, manifests))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_imports::{related, write_tree};

    /// A file is known by its path, so each spelling of it must resolve to the
    /// same one, with no `..` left.
    #[test]
    fn two_spellings_of_one_file_resolve_to_one_path() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_tree(
            root,
            &[
                ("a/b/target.ts", ""),
                ("a/b/sibling.ts", "import \"./target\";\n"),
                ("a/c/cousin.ts", "import \"../b/target\";\n"),
            ],
        );
        for importer in ["a/b/sibling.ts", "a/c/cousin.ts"] {
            assert_eq!(related(root, importer), ["a/b/target.ts"], "{importer}");
        }
    }
    #[test]
    fn each_language_tells_which_of_its_files_are_reached_by_import() {
        let tmp = tempfile::tempdir().unwrap();
        write_tree(tmp.path(), &[("mod/go.mod", "module example.com/m\n")]);
        for (file, lang, reached) in [
            ("a.rs", Lang::Rust, true),
            ("a.ts", Lang::TypeScript, true),
            ("a.tsx", Lang::Tsx, true),
            ("a.js", Lang::JavaScript, true),
            ("a.py", Lang::Python, true),
            ("a.sh", Lang::Bash, true),
            ("a.h", Lang::C, true),
            ("a.c", Lang::C, false),
            ("a.hpp", Lang::Cpp, true),
            ("a.cpp", Lang::Cpp, false),
            ("mod/a.go", Lang::Go, true),
            ("mod/a_test.go", Lang::Go, false),
            ("a.go", Lang::Go, false),
            ("A.java", Lang::Java, false),
            // An autoloader finds most of them with no statement.
            ("a.rb", Lang::Ruby, false),
            ("a.php", Lang::Php, false),
        ] {
            let path = tmp.path().join(file);
            let by_import = reached_by_import(&path, lang, &Manifests::default());
            assert_eq!(by_import, reached, "{file}");
        }
    }
}

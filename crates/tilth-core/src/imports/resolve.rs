//! From references to the files and packages they name.

use std::path::{Path, PathBuf};

use super::references;
use crate::canonical::normalize_path;
use crate::lang::import_rules::{Reference, Target};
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
            .flat_map(|reference| reference.resolve_units(file_path, parsed.lang(), &manifests)),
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
        match self.target(file_path, lang, manifests) {
            Some(Target::Files(files) | Target::Package { files, .. }) => files,
            None => Vec::new(),
        }
    }

    /// What this reference names, as the units a reader opens: a package as
    /// one, where [`Self::resolve`] gives its files.
    pub(crate) fn resolve_units(
        &self,
        file_path: &Path,
        lang: Lang,
        manifests: &Manifests,
    ) -> Vec<Unit> {
        match self.target(file_path, lang, manifests) {
            Some(Target::Files(files)) => files.into_iter().map(Unit::File).collect(),
            Some(Target::Package { dir, .. }) => vec![Unit::Package(dir)],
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

    /// Hot-file counting aggregates the importers of one file by its path, so
    /// each spelling of it must resolve to the same one, with no `..` left.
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

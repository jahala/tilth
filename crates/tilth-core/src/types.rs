//! The type alphabet shared by every layer: languages, file types and
//! outline entries.

use std::ffi::OsStr;
use std::path::Path;

/// Programming language, carried through the type system so downstream
/// code never re-detects. Adding a language means adding an arm here
/// and the compiler tells you everywhere else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Lang {
    Rust,
    TypeScript,
    Tsx,
    JavaScript,
    Python,
    Go,
    Java,
    Scala,
    C,
    Cpp,
    Ruby,
    Php,
    Swift,
    Kotlin,
    CSharp,
    Elixir,
    Bash,
    Dockerfile,
    Make,
}

impl Lang {
    /// Every language, each once.
    pub const ALL: &'static [Self] = &[
        Self::Rust,
        Self::TypeScript,
        Self::Tsx,
        Self::JavaScript,
        Self::Python,
        Self::Go,
        Self::Java,
        Self::Scala,
        Self::C,
        Self::Cpp,
        Self::Ruby,
        Self::Php,
        Self::Swift,
        Self::Kotlin,
        Self::CSharp,
        Self::Elixir,
        Self::Bash,
        Self::Dockerfile,
        Self::Make,
    ];

    /// What a name is made of in this language, as its grammar reads one.
    /// A tokenizer that splits names elsewhere never holds names such as
    /// Ruby's `save!` or Python's `größe`.
    pub(crate) fn names(self) -> crate::lang::spec::NameRule {
        crate::lang::spec::spec(self).names
    }
}

/// File type as detected by extension. Determines outline strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileType {
    Code(Lang),
    Markdown,
    StructuredData,
    Tabular,
    Log,
    Other,
}

/// A single entry in a code outline.
#[derive(Debug)]
pub struct OutlineEntry {
    pub kind: OutlineKind,
    /// The name symbol search finds it by (`a, b` where a Go spec binds two),
    /// or what the source has in place of one: the statement of an import, a
    /// destructuring pattern (`{ readFile }`), `impl Store`, `unnamed enum`.
    pub name: String,
    pub start_line: u32,
    pub end_line: u32,
    pub signature: Option<String>,
    pub children: Vec<Self>,
    pub doc: Option<String>,
    /// Declared without a body: a trait or interface method, an abstract
    /// method, an overload or an Elixir `@callback`. A call that names it runs
    /// the body of another definition of the same name.
    pub bodiless: bool,
    /// For an entry exported under another name (`export { readPlan as
    /// parsePlan }`, whose `name` is `parsePlan`), the name it refers to:
    /// `readPlan`. `None` where the two are the same, and for every other
    /// kind of entry.
    pub local_name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OutlineKind {
    Import,
    Function,
    Class,
    Struct,
    Interface,
    TypeAlias,
    Enum,
    Constant,
    Variable,
    ImmutableVariable,
    Export,
    // Property is constructed in lang/outline.rs (property_declaration nodes).
    Property,
    Module,
}

/// The test convention `path` follows, or `None` when it is no test file.
/// A file is a test by its language's test-file name (`*_test.go`,
/// `test_*.py`) or by a test directory (`tests/`, `src/test/`) below
/// `scope`, the directory it was found under; a directory above `scope`
/// never counts. The convention comes back as written: `*_test.go`, `tests/`.
///
/// A test inside an application file, such as a Rust `#[cfg(test)]` module,
/// is a fact about its lines, which `TestRules::in_source` answers.
#[must_use]
pub fn test_convention(path: &Path, scope: &Path) -> Option<&'static str> {
    test_name(path).or_else(|| {
        let dirs = path.strip_prefix(scope).ok()?.parent()?;
        dirs.components().find_map(|dir| test_dir(dir.as_os_str()))
    })
}

/// Whether `path` is a test file: [`test_convention`] names one.
#[must_use]
pub fn is_test_file(path: &Path, scope: &Path) -> bool {
    test_convention(path, scope).is_some()
}

/// The test convention a directory named `name` follows: `tests/` (Rust,
/// Python, PHP), `test/` (JavaScript, Ruby, Elixir, and the `src/test/` of
/// Java, Kotlin and Scala), `spec/` (Ruby), `__tests__/` (JavaScript),
/// `Tests/` (Swift) or `*.Tests/` (C#).
#[must_use]
pub fn test_dir(name: &OsStr) -> Option<&'static str> {
    match name.to_str()? {
        "tests" => Some("tests/"),
        "test" => Some("test/"),
        "spec" => Some("spec/"),
        "__tests__" => Some("__tests__/"),
        "Tests" => Some("Tests/"),
        name if name.ends_with(".Tests") => Some("*.Tests/"),
        _ => None,
    }
}

/// The test-file name of `path`'s language that its name follows. Languages
/// whose tooling finds tests by directory alone have none.
fn test_name(path: &Path) -> Option<&'static str> {
    let FileType::Code(lang) = crate::lang::detect_file_type(path) else {
        return None;
    };
    let stem = path.file_stem()?.to_str()?;
    let extension = path.extension()?.to_str()?;
    (crate::lang::spec::spec(lang).tests.file_name)(stem, extension)
}

/// UTF-8 safe string truncation. Never panics on multi-byte characters.
#[must_use]
pub fn truncate_str(s: &str, max: usize) -> &str {
    if s.len() <= max {
        s
    } else {
        &s[..s.floor_char_boundary(max)]
    }
}

#[cfg(test)]
mod tests {
    use super::{is_test_file, test_name, Lang};
    use std::path::{Path, PathBuf, MAIN_SEPARATOR_STR};

    /// Whether `Lang::ALL` holds `lang`, decided at compile time.
    const fn listed(lang: Lang) -> bool {
        let mut i = 0;
        while i < Lang::ALL.len() {
            if Lang::ALL[i] as u8 == lang as u8 {
                return true;
            }
            i += 1;
        }
        false
    }

    /// `Lang::ALL` holds every language once. A new variant fails to compile
    /// here until it has an arm, and its arm until the list holds it.
    #[test]
    fn all_holds_every_lang_once() {
        for &lang in Lang::ALL {
            match lang {
                Lang::Rust => const { assert!(listed(Lang::Rust)) },
                Lang::TypeScript => const { assert!(listed(Lang::TypeScript)) },
                Lang::Tsx => const { assert!(listed(Lang::Tsx)) },
                Lang::JavaScript => const { assert!(listed(Lang::JavaScript)) },
                Lang::Python => const { assert!(listed(Lang::Python)) },
                Lang::Go => const { assert!(listed(Lang::Go)) },
                Lang::Java => const { assert!(listed(Lang::Java)) },
                Lang::Scala => const { assert!(listed(Lang::Scala)) },
                Lang::C => const { assert!(listed(Lang::C)) },
                Lang::Cpp => const { assert!(listed(Lang::Cpp)) },
                Lang::Ruby => const { assert!(listed(Lang::Ruby)) },
                Lang::Php => const { assert!(listed(Lang::Php)) },
                Lang::Swift => const { assert!(listed(Lang::Swift)) },
                Lang::Kotlin => const { assert!(listed(Lang::Kotlin)) },
                Lang::CSharp => const { assert!(listed(Lang::CSharp)) },
                Lang::Elixir => const { assert!(listed(Lang::Elixir)) },
                Lang::Bash => const { assert!(listed(Lang::Bash)) },
                Lang::Dockerfile => const { assert!(listed(Lang::Dockerfile)) },
                Lang::Make => const { assert!(listed(Lang::Make)) },
            }
        }
        let mut seen = std::collections::HashSet::new();
        assert!(
            Lang::ALL.iter().all(|lang| seen.insert(lang)),
            "{:?}",
            Lang::ALL
        );
    }

    /// Each language's test-file forms, one row per form, relative to a
    /// scope that itself sits under a `tests` folder.
    #[test]
    fn test_files_follow_each_languages_tooling() {
        let scope = Path::new(MAIN_SEPARATOR_STR)
            .join("work")
            .join("tests")
            .join("proj");
        let under = |rel: &str| scope.join(rel.split('/').collect::<PathBuf>());
        for (rel, is_test) in [
            ("pkg/server_test.go", true),
            ("tests/cli.rs", true),
            ("crates/core/tests/api.rs", true),
            ("test_app.py", true),
            ("app_test.py", true),
            ("conftest.py", true),
            ("tests/helpers.py", true),
            ("src/greet.test.ts", true),
            ("src/greet.spec.js", true),
            ("src/greet_test.ts", true),
            ("src/greet_spec.jsx", true),
            ("test.js", true),
            ("spec.js", true),
            ("src/__tests__/greet.tsx", true),
            ("test/greet.mjs", true),
            ("src/test/java/acme/AppTest.java", true),
            ("src/test/kotlin/AppTest.kt", true),
            ("src/test/scala/AppSpec.scala", true),
            ("spec/models/user_spec.rb", true),
            ("lib/user_spec.rb", true),
            ("test/models/user_test.rb", true),
            ("lib/user_test.rb", true),
            ("PrimeService.Tests/PrimeService_IsPrimeShould.cs", true),
            ("tests/Unit/UserTest.php", true),
            ("test/greeter_test.exs", true),
            ("lib/greeter_test.exs", true),
            ("Tests/AppTests/AppTests.swift", true),
            ("cli.bats", true),
            ("main.py", false),
            ("src/main.rs", false),
            ("src/tests.rs", false),
            ("src/test_utils.rs", false),
            ("src/parser_test.rs", false),
            ("benches/parse.rs", false),
            ("src/latest/a.py", false),
            ("src/contest.py", false),
            ("src/attest.ts", false),
            ("src/greet.test.d/index.ts", false),
            ("src/main/java/acme/TestUtils.java", false),
            ("lib/greeter_test.ex", false),
            ("lib/greeter.exs", false),
            ("app/models/user.rb", false),
            ("spec.md", false),
        ] {
            assert_eq!(is_test_file(&under(rel), &scope), is_test, "{rel}");
        }
        let elsewhere = Path::new(MAIN_SEPARATOR_STR)
            .join("elsewhere")
            .join("tests");
        assert!(!is_test_file(&elsewhere.join("a.py"), &scope));
        assert!(is_test_file(&elsewhere.join("test_a.py"), &scope));
    }

    /// The convention the overview prints for a project's tests.
    #[test]
    fn a_test_file_shows_the_convention_its_name_follows() {
        for (name, convention) in [
            ("a_test.go", "*_test.go"),
            ("test_a.py", "test_*.py"),
            ("a_test.py", "*_test.py"),
            ("conftest.py", "conftest.py"),
            ("test.js", "test.*"),
            ("spec.ts", "spec.*"),
            ("a.test.tsx", "*.test.*"),
            ("a.spec.js", "*.spec.*"),
            ("a_test.ts", "*_test.*"),
            ("a_spec.js", "*_spec.*"),
            ("a_spec.rb", "*_spec.rb"),
            ("a_test.rb", "*_test.rb"),
            ("a_test.exs", "*_test.exs"),
            ("a.bats", "*.bats"),
        ] {
            assert_eq!(test_name(Path::new(name)), Some(convention), "{name}");
        }
    }
}

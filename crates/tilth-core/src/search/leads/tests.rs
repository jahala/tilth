//! Which calls an import leads away from the project's own definition, and
//! which stay.

use super::*;
use crate::lang::detect_file_type;
use crate::search::walk::ROUND;
use crate::search::walk::WalkConfig;
use crate::test_paths::relative;
use crate::types::FileType;
use std::collections::BTreeSet;

/// The calls of `name` in `files` that lead to none of its definitions,
/// as `file:line`, sorted: those in `defined_in`, or all there are.
fn lead_away(files: &[(&str, &str)], name: &str, defined_in: Option<&str>) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let root = canonical::path(dir.path()).unwrap();
    for (path, text) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let target = defined_in.map(|file| {
        let (_, text) = files.iter().find(|(path, _)| *path == file).unwrap();
        let file = root.join(file);
        let FileType::Code(lang) = detect_file_type(&file) else {
            panic!("no code");
        };
        (file, Parsed::new((*text).to_owned(), lang).unwrap())
    });
    let sought = Sought {
        names: &HashSet::from([name.to_owned()]),
        known: &HashSet::new(),
        owners_of: &HashSet::new(),
        limits: None,
        defined_in: &target
            .iter()
            .map(|(file, _)| (name.to_owned(), HashSet::from([file.clone()])))
            .collect(),
        before: target
            .as_ref()
            .map(|(file, parsed)| (file.as_path(), parsed)),
    };
    let bloom = BloomFilterCache::new();
    let walk = Walk::new(&root, WalkConfig::default());
    let (walked, leads) = find_callers(sought, walk, &bloom, |sites, _| sites).unwrap();
    let sites = walked.per_file.into_iter().flatten();
    let away = sites.filter(|(name, lead, _)| leads.lead_away(name, lead));
    away.map(|(_, _, site)| format!("{}:{}", relative(&site.path, &root), site.line))
        .collect()
}

const GO_MOD: (&str, &str) = ("go.mod", "module example.com/app\n");

/// A function of a Go package is called bare in it and through the name of
/// an import elsewhere. `errors.New` and `binding.New` are other
/// packages'; a call through a value may be anything's.
#[test]
fn a_go_call_through_another_package_leads_away() {
    let files = [
        GO_MOD,
        ("app.go", "package app\n\nfunc New() int { return 1 }\n"),
        (
            "use.go",
            "package app\n\nimport (\n\t\"errors\"\n\tb \"example.com/app/binding\"\n\t\"github.com/x/require\"\n)\n\n\
             func use(v T) {\n\tNew()\n\terrors.New(\"x\")\n\tb.New()\n\trequire.New()\n\tv.New()\n\tmake().New()\n\trequire.V.New()\n}\n",
        ),
        (
            "app_test.go",
            "package app_test\n\nimport \"example.com/app\"\n\nfunc t() {\n\tapp.New()\n\tNew()\n}\n",
        ),
        (
            "binding/binding.go",
            "package binding\n\nfunc New() int { return 2 }\n\nfunc use() { New() }\n",
        ),
        (
            "cmd/dot.go",
            "package main\n\nimport . \"example.com/app\"\nimport g \"example.com/app\"\n\nfunc c() { New(); g.New() }\n",
        ),
    ];
    assert_eq!(lead_away(&files, "New", None), ["use.go:11", "use.go:13"]);
    assert_eq!(
        lead_away(&files, "New", Some("app.go")),
        ["use.go:11", "use.go:12", "use.go:13"]
    );
}

/// Without a `go.mod` only the standard library is known for another's.
#[test]
fn a_go_import_outside_a_module_may_be_the_projects() {
    let files = [
        ("app.go", "package app\n\nfunc New() int { return 1 }\n"),
        (
            "cmd/main.go",
            "package main\n\nimport (\n\t\"errors\"\n\t\"x/app\"\n)\n\nfunc a() {\n\tapp.New()\n\terrors.New()\n\tNew()\n}\n",
        ),
    ];
    assert_eq!(lead_away(&files, "New", None), ["cmd/main.go:10"]);
}

/// A package under `vendor`, one of another module of the project, which
/// a `replace` or a `go.work` can name, and one by another name than its
/// directory's.
#[test]
fn a_go_package_the_project_holds_is_no_other_projects() {
    let files = [
        (
            "app/go.mod",
            "module example.com/app\n\nrequire example.com/sub v1.0.0\n\nreplace example.com/sub => ../sub\n",
        ),
        (
            "app/vendor/example.com/dep/dep.go",
            "package dep\n\nfunc Open() int { return 1 }\n",
        ),
        ("sub/go.mod", "module example.com/sub\n"),
        ("sub/s.go", "package s\n\nfunc Open() int { return 2 }\n"),
        (
            "app/lib/util.go",
            "package util\n\nfunc Open() int { return 3 }\n",
        ),
        (
            "app/app.go",
            "package app\n\nimport (\n\t\"example.com/dep\"\n\t\"example.com/sub\"\n\t\"example.com/sub/in\"\n\t\
             \"example.com/app/lib\"\n\t\"example.com/other\"\n)\n\nfunc Run() {\n\tdep.Open()\n\ts.Open()\n\tsub.Open()\n\tin.Open()\n\tutil.Open()\n\tother.Open()\n}\n",
        ),
    ];
    assert_eq!(lead_away(&files, "Open", None), ["app/app.go:17"]);
    for file in [
        "app/vendor/example.com/dep/dep.go",
        "sub/s.go",
        "app/lib/util.go",
    ] {
        assert_eq!(
            lead_away(&files, "Open", Some(file)),
            ["app/app.go:17"],
            "{file}"
        );
    }
}

/// A parameter, a variable, the last of many arguments and a field have
/// the name of a package.
#[test]
fn a_go_call_through_a_name_bound_again_is_kept() {
    let used = |code: &str| format!("package app\n\nimport \"net/http\"\n\n{code}\n");
    let shadowed = [
        "func b(http *Context) { http.Set() }",
        "func b() { http := c(); http.Set() }",
        "func b() { var http Context; http.Set() }",
        "func b(http ...Context) { http.Set() }",
        "func (http *Context) b() { http.Set() }",
        "func b() { for _, http := range all { http.Set() } }",
        "func b(x X) { x.http.Set() }",
    ];
    let context = "package app\n\ntype Context struct{}\n\nfunc (c *Context) Set() {}\n";
    for code in shadowed {
        let code = used(code);
        let files = [GO_MOD, ("ctx.go", context), ("b.go", code.as_str())];
        assert_eq!(lead_away(&files, "Set", None), [""; 0], "{code}");
    }
    let code = used("func b() { Set := c.Set; Set(); http.Set() }");
    let files = [GO_MOD, ("ctx.go", context), ("b.go", code.as_str())];
    assert_eq!(lead_away(&files, "Set", None), ["b.go:5"]);
}

/// `flag.Usage = Usage` makes a call of the package's member one of the
/// project's function.
#[test]
fn a_member_the_project_sets_on_another_projects_module_leads_back() {
    let go = [
        GO_MOD,
        (
            "main.go",
            "package main\n\nimport \"flag\"\n\nfunc Usage() {}\n\nfunc main() {\n\tflag.Usage = Usage\n\tflag.Usage()\n}\n",
        ),
    ];
    assert_eq!(lead_away(&go, "Usage", None), [""; 0]);
    // A member of a value is no package's.
    let value = go[1]
        .1
        .replace("flag.Usage = Usage", "s.flag.Usage = Usage");
    let files = [GO_MOD, ("main.go", value.as_str())];
    assert_eq!(lead_away(&files, "Usage", None), ["main.go:9"]);
    let javascript = [(
        "a.js",
        "const fs = require('node:fs');\nfs.sync = function () {};\nfs.sync();\n",
    )];
    assert_eq!(lead_away(&javascript, "sync", None), [""; 0]);
}

const CARGO: (&str, &str) = (
    "Cargo.toml",
    "[package]\nname = \"app\"\n\n[dependencies]\nregex = \"1\"\n",
);

/// A function of a Rust type is called through the type, through `Self`,
/// through another name for it, or on a value.
#[test]
fn a_rust_call_through_an_imported_type_leads_away() {
    let files = [
        CARGO,
        (
            "src/lib.rs",
            "pub struct Engine;\nimpl Engine {\n    pub fn new() -> Self { Engine }\n}\n\
             pub struct Other;\nimpl Other {\n    pub fn new() -> Self { Self::new() }\n}\n",
        ),
        (
            "src/a.rs",
            "use crate::Engine as Motor;\nuse std::collections::{self, HashMap};\nuse regex::Regex as Re;\nuse unknown::Thing;\n\
             fn f(x: Engine) {\n    Engine::new();\n    HashMap::new();\n    collections::HashSet::new();\n    Re::new();\n    \
             Thing::new();\n    Motor::new();\n    x.new();\n    new();\n}\n\
             impl Engine {\n    fn g() { Self::new(); }\n}\n",
        ),
        ("src/b.rs", "use super::*;\nfn f() { Thing::new(); }\n"),
    ];
    assert_eq!(
        lead_away(&files, "new", None),
        ["src/a.rs:7", "src/a.rs:8", "src/a.rs:9"]
    );
}

/// An import binds its names in its own module. Another module of the file
/// has them by `use super::*` alone, and can have others of the name.
#[test]
fn a_rust_import_holds_where_it_stands() {
    let lib = (
        "src/lib.rs",
        "pub mod a;\npub struct Path;\nimpl Path {\n    pub fn new() -> Self { Path }\n}\n",
    );
    let kept = [
        "use std::path::Path;\nmod inner {\n    use crate::*;\n    fn f() { Path::new(); }\n}\n",
        "use crate::*;\nfn f() { Path::new(); }\nmod tests {\n    use std::path::Path;\n}\n",
        "use std::path::Path;\nfn f() {\n    use crate::*;\n    Path::new();\n}\n",
        "use std::path::Path;\nmod inner {\n    use crate::Path;\n    fn f() { Path::new(); }\n}\n",
        "use std::path::Path;\nmod inner {\n    pub struct Path;\n    fn f() { Path::new(); }\n}\n",
        "mod std { pub mod path { pub use crate::Path; } }\nuse self::std as other;\nuse std::path::Path;\nfn f() { Path::new(); }\n",
    ];
    for code in kept {
        assert_eq!(
            lead_away(&[lib, ("src/a.rs", code)], "new", None),
            [""; 0],
            "{code}"
        );
    }
    let away = [
        (
            "use std::path::Path;\nmod tests {\n    use super::*;\n    fn f() { Path::new(); }\n}\n",
            4,
        ),
        (
            "use std::path::Path;\nuse crate::*;\nfn f(Path: u8) { Path::new(); }\n",
            3,
        ),
        (
            "fn f() {\n    use std::path::Path;\n    Path::new();\n}\n",
            3,
        ),
        (
            "use std::path;\nfn f() { E::path(); path::Path::new(); }\n",
            2,
        ),
    ];
    for (code, line) in away {
        let found = lead_away(&[lib, ("src/a.rs", code)], "new", None);
        assert_eq!(found, [format!("src/a.rs:{line}")], "{code}");
    }
}

/// A crate the package takes from a directory, by its own manifest or its
/// workspace's, and one of the workspace that another name stands for.
#[test]
fn a_rust_crate_the_project_holds_is_no_other_projects() {
    let engine = "pub struct Engine;\nimpl Engine {\n    pub fn new() -> Self { Engine }\n}\n";
    let files = |dependency: &'static str| {
        [
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"app\"]\n\n[workspace.dependencies]\nmotor = { path = \"engine\", package = \"engine\" }\nregex = \"1\"\n",
            ),
            ("app/Cargo.toml", dependency),
            ("engine/Cargo.toml", "[package]\nname = \"engine\"\n"),
            ("engine/src/lib.rs", engine),
            (
                "app/src/main.rs",
                "use engine::Engine;\nuse motor::Engine as Motor;\nuse regex::Regex;\nfn main() {\n    Engine::new();\n    Motor::new();\n    Regex::new();\n}\n",
            ),
        ]
    };
    let by_path = "[package]\nname = \"app\"\n\n[dependencies]\nengine = { path = \"../engine\" }\nmotor = { path = \"../engine\", package = \"engine\" }\n\n[target.x.dependencies]\nregex = \"1\"\n";
    let by_version = "[package]\nname = \"app\"\n\n[dependencies]\nengine = \"1\"\nmotor = { workspace = true }\nregex = { workspace = true }\n";
    for manifest in [by_path, by_version] {
        let found = lead_away(&files(manifest), "new", None);
        assert_eq!(found, ["app/src/main.rs:7"], "{manifest}");
    }
}

/// `Wrapper` derefs to `Inner`, `Short` is another name for it in another
/// module, and an associated type can be any type.
#[test]
fn a_rust_call_through_the_projects_own_code_is_kept() {
    let files = [
        (
            "src/inner.rs",
            "pub struct Inner;\nimpl Inner {\n    pub fn make() -> Inner { Inner }\n}\n",
        ),
        (
            "src/wrap.rs",
            "use std::ops::Deref;\nuse crate::inner::Inner;\npub struct Wrapper(Inner);\n\
             impl Deref for Wrapper {\n    type Target = Inner;\n    \
             fn deref(&self) -> &Inner { &self.0 }\n}\nimpl Wrapper {\n    \
             pub fn on_value(&self) { self.make() }\n    pub fn by_path() { Self::make() }\n}\n",
        ),
        ("src/alias.rs", "pub type Short = crate::inner::Inner;\n"),
        (
            "src/user.rs",
            "use crate::alias;\nuse crate::alias::Short;\nuse crate::wrap::Wrapper;\nuse crate::made::Made;\n\
             fn f<C: Make>() {\n    alias::Short::make();\n    Short::make();\n    Wrapper::make();\n    \
             C::Output::make();\n    Self::Output::make();\n    Made::make();\n}\n",
        ),
        (
            "src/made.rs",
            "pub struct Made;\nimpl Made {\n    pub fn make() -> Made { Made }\n}\n",
        ),
    ];
    assert_eq!(lead_away(&files, "make", None), [""; 0]);
    // `Made` has a `make` of its own.
    assert_eq!(
        lead_away(&files, "make", Some("src/inner.rs")),
        ["src/user.rs:11"]
    );
}

/// A trait of the project gives its functions to types that are not, and a
/// trait that is not gives them to types of the project.
#[test]
fn a_rust_call_through_a_trait_is_kept() {
    let user = (
        "src/user.rs",
        "use std::path::PathBuf;\nuse std::default::Default;\nfn f() {\n    PathBuf::from_engine();\n    PathBuf::default();\n    Default::default();\n}\n",
    );
    let own_trait = [
        (
            "src/lib.rs",
            "pub trait FromEngine { fn from_engine() -> Self; }\nimpl FromEngine for std::path::PathBuf {\n    fn from_engine() -> Self { todo!() }\n}\n",
        ),
        user,
    ];
    assert_eq!(lead_away(&own_trait, "from_engine", None), [""; 0]);
    let types = |code: &'static str| [("src/lib.rs", code), user];
    let of_own = types("pub struct E;\nimpl Default for E {\n    fn default() -> Self { E }\n}\n");
    assert_eq!(lead_away(&of_own, "default", None), ["src/user.rs:5"]);
    let of_any = [
        "use other::PathBuf as E;\nimpl Default for E {\n    fn default() -> Self { E }\n}\n",
        "impl<T: Any> Default for T {\n    fn default() -> Self { todo!() }\n}\n",
        "use other::Tr as Default;\npub struct E;\nimpl Default for E {\n    fn default() -> Self { E }\n}\n",
        "macro_rules! defaults {\n    ($t:ty) => { impl Default for $t { fn default() -> Self { todo!() } } }\n}\n",
    ];
    for code in of_any {
        assert_eq!(lead_away(&types(code), "default", None), [""; 0], "{code}");
    }
}

/// A trait that gives its function to a type of the standard library makes
/// a call through that type, or the trait, one of the project's.
#[test]
fn a_rust_call_through_the_type_a_trait_is_given_to_is_kept() {
    let user = (
        "src/user.rs",
        "use std::convert::From;\nuse std::io::Error as IoError;\nuse std::path::PathBuf;\nuse regex::Error;\nfn f() {\n    From::from(1);\n    IoError::from(1);\n    PathBuf::from(1);\n    Error::from(1);\n}\n",
    );
    let away = |owner: &str| {
        let code = format!("{owner} {{\n    fn from(_: E) -> Self {{ todo!() }}\n}}\n");
        lead_away(&[CARGO, ("src/lib.rs", &code), user], "from", None)
    };
    let to_error = [
        "impl From<E> for std::io::Error",
        "use std::io;\nimpl From<E> for io::Error",
        "use std::io::Error as Failure;\nimpl From<E> for Failure",
    ];
    for code in to_error {
        assert_eq!(away(code), ["src/user.rs:8"], "{code}");
    }
    let to_any = [
        "impl From<E> for Error",
        "use crate::Error;\nimpl From<E> for Error",
        "use regex::Error;\nimpl From<E> for Error",
        "type Failure = std::io::Error;\nimpl From<E> for Failure",
        "mod std { pub use crate::io; }\nimpl From<E> for std::io::Error",
        "impl From<E> for u8",
    ];
    for code in to_any {
        assert_eq!(away(code), [""; 0], "{code}");
    }
}

/// A bare call reaches what its name is bound to: by an import, or again
/// by the file.
#[test]
fn a_bare_call_of_an_imported_name_leads_where_the_import_does() {
    let engine = "pub struct Engine;\nimpl Engine {\n    pub fn take(&self) -> u8 { 1 }\n}\n";
    let rust = [
        ("src/lib.rs", engine),
        (
            "src/a.rs",
            "use std::mem::take;\nfn f(e: &mut u8) {\n    take(e);\n}\n",
        ),
        (
            "src/b.rs",
            "use std::mem::take;\nfn f(e: &crate::Engine) {\n    let take = crate::Engine::take;\n    take(e);\n}\n",
        ),
        ("src/c.rs", "fn f() {\n    take();\n}\n"),
    ];
    assert_eq!(lead_away(&rust, "take", None), ["src/a.rs:3"]);
    let python = [
        (
            "cache.py",
            "class Cache:\n    def get(self, k):\n        return k\n",
        ),
        ("a.py", "from httpx import get\nget(1)\n"),
        (
            "b.py",
            "from httpx import get\nfrom cache import Cache\nget = Cache().get\nget(1)\n",
        ),
        (
            "c.py",
            "from httpx import get\nfrom cache import *\nget(1)\n",
        ),
        ("d.py", "def f():\n    return get(1)\n"),
    ];
    assert_eq!(lead_away(&python, "get", None), ["a.py:2"]);
}

/// A module by another name, by its dotted name and through one it holds,
/// and a value a module holds, which can be of any type.
#[test]
fn a_python_call_through_another_projects_module_leads_away() {
    let files = [
        ("app/shape.py", "def array(x):\n    return x\n"),
        (
            "app/use.py",
            "import numpy as np\nimport os.path\nfrom flask import current\nfrom . import shape\nimport shared\n\
             np.array(1)\nos.path.array(1)\nos.array(1)\ncurrent.array(1)\nshape.array(1)\nshared.array(1)\nnp.lib.array(1)\n",
        ),
        ("app/__init__.py", ""),
        (
            "libs/shared/src/shared/__init__.py",
            "from app.shape import array\n",
        ),
    ];
    assert_eq!(
        lead_away(&files, "array", None),
        ["app/use.py:6", "app/use.py:7"]
    );
}

/// Two imports in a `try` can lead to two places, and setuptools gives a
/// package another directory.
#[test]
fn a_python_module_that_may_be_the_projects_is_kept() {
    let shape = ("lib/shape.py", "def array(x):\n    return x\n");
    let either = "try:\n    import fast as np\nexcept ImportError:\n    from lib import shape as np\nnp.array(1)\n";
    assert_eq!(
        lead_away(&[shape, ("use.py", either)], "array", None),
        [""; 0]
    );
    let renamed = [
        shape,
        ("setup.py", "setup(package_dir={\"mine\": \"lib\"})\n"),
        ("tests/use.py", "import mine\nmine.array(1)\n"),
    ];
    assert_eq!(lead_away(&renamed, "array", None), [""; 0]);
}

/// What a walk of a part of the tree does not come by, it cannot rule out.
#[test]
fn a_walk_of_some_files_rules_out_the_language_alone() {
    let files = [
        GO_MOD,
        (
            "a.go",
            "package app\n\nimport (\n\t\"errors\"\n\t\"github.com/x/y\"\n)\n\nfunc New() {}\n\nfunc a() {\n\terrors.New()\n\ty.New()\n}\n",
        ),
    ];
    assert_eq!(lead_away(&files, "New", None), ["a.go:11", "a.go:12"]);
    let dir = tempfile::tempdir().unwrap();
    for (path, text) in files {
        std::fs::write(dir.path().join(path), text).unwrap();
    }
    let sought = Sought {
        names: &HashSet::from(["New".to_owned()]),
        known: &HashSet::new(),
        owners_of: &HashSet::new(),
        limits: None,
        defined_in: &HashMap::new(),
        before: None,
    };
    let walk = Walk {
        glob: Some("*.go"),
        ..Walk::new(dir.path(), WalkConfig::default())
    };
    let bloom = BloomFilterCache::new();
    let (walked, leads) = find_callers(sought, walk, &bloom, |sites, _| sites).unwrap();
    let sites = walked.per_file.into_iter().flatten();
    let away = sites.filter(|(name, lead, _)| leads.lead_away(name, lead));
    let lines: Vec<u32> = away.map(|(_, _, site)| site.line).collect();
    assert_eq!(lines, [11]);
}

/// Past its limit of calls a name is not looked for, and a file too large
/// to read can give a type a function by a trait.
#[test]
fn what_the_walk_did_not_read_keeps_the_calls() {
    let file = (
        "a.go",
        "package app\n\nimport \"errors\"\n\nfunc New() {}\n\nfunc a() {\n\terrors.New()\n\tNew()\n}\n",
    );
    assert_eq!(lead_away(&[file], "New", None), ["a.go:8"]);
    let dir = tempfile::tempdir().unwrap();
    for n in 0..=ROUND {
        std::fs::write(dir.path().join(format!("{n}.go")), file.1).unwrap();
    }
    let sought = Sought {
        names: &HashSet::from(["New".to_owned()]),
        known: &HashSet::new(),
        owners_of: &HashSet::new(),
        limits: Some(&HashMap::from([("New".to_owned(), 1)])),
        defined_in: &HashMap::new(),
        before: None,
    };
    let walk = Walk::new(dir.path(), WalkConfig::default());
    let (walked, leads) =
        find_callers(sought, walk, &BloomFilterCache::new(), |sites, _| sites).unwrap();
    for (name, lead, _) in walked.per_file.into_iter().flatten() {
        assert!(!leads.lead_away(&name, &lead));
        assert_eq!(leads.is_unknown(&name, &lead), lead != Lead::Open);
    }

    let limit = usize::try_from(crate::source::MAX_FILE_SIZE).unwrap();
    let large = "impl Open for std::path::Path { fn open() {} }\n".repeat(limit / 40);
    let files = [
        ("src/lib.rs", "pub struct E;\nimpl E { fn open() {} }\n"),
        (
            "src/a.rs",
            "use std::path::Path;\nfn f() { Path::open(); }\n",
        ),
        ("src/large.rs", large.as_str()),
    ];
    assert_eq!(lead_away(&files[..2], "open", None), ["src/a.rs:2"]);
    assert_eq!(lead_away(&files, "open", None), [""; 0]);
}

/// The calls are all that is known of a name nothing defines.
#[test]
fn a_name_the_project_does_not_define_keeps_its_calls() {
    let files = [
        GO_MOD,
        (
            "a.go",
            "package app\n\nimport \"os\"\n\nfunc a() { os.Getenv(\"x\") }\n",
        ),
    ];
    assert_eq!(lead_away(&files, "Getenv", None), [""; 0]);
    // An import gives the name to a file, and defines nothing.
    let user = (
        "a.test.js",
        "var assert = require('node:assert');\nassert(true);\n",
    );
    let other = ("b.test.js", user.1);
    assert_eq!(lead_away(&[user, other], "assert", None), [""; 0]);
    let target = Some("a.test.js");
    assert_eq!(lead_away(&[user, other], "assert", target), [""; 0]);
    let own = ("own.js", "export function assert(x) {}\n");
    assert_eq!(lead_away(&[user, own], "assert", None), ["a.test.js:2"]);
}

/// A module of the project that defines the name leads there, unless it
/// can pass on another file's.
#[test]
fn a_call_through_another_file_of_the_project_leads_away_from_a_definition() {
    let target = ("t.py", "def get():\n    pass\n");
    let user = ("use.py", "from a import get\nget()\n");
    let cases = [
        ("def get():\n    pass\n", true),
        ("from t import get\ndef get():\n    pass\n", false),
        ("from t import get\n", false),
        ("import t\ndef get():\n    pass\nget = t.get\n", false),
    ];
    for (code, leads_away) in cases {
        let found = lead_away(&[target, ("a.py", code), user], "get", Some("t.py"));
        assert_eq!(!found.is_empty(), leads_away, "{code}");
    }
    let files = [
        target,
        ("a.py", "def get():\n    pass\n"),
        ("use.py", "import a\na.get()\n"),
        ("patch.py", "import a\nimport t\na.get = t.get\n"),
    ];
    let found = lead_away(&files[..3], "get", Some("t.py"));
    assert_eq!(found, ["use.py:2"]);
    assert_eq!(lead_away(&files, "get", Some("t.py")), [""; 0]);
    // A trait's function is that of every type it is given to.
    let files = [
        ("src/a.rs", "pub trait Make { fn make() {} }\n"),
        (
            "src/b.rs",
            "use crate::a::Make;\npub struct B;\nimpl Make for B { fn make() {} }\n",
        ),
        (
            "src/user.rs",
            "use crate::a::Make;\nfn f() { Make::make(); }\n",
        ),
    ];
    assert_eq!(lead_away(&files, "make", Some("src/b.rs")), [""; 0]);
    let target = ("t.js", "export function get() {}\n");
    let user = ("use.js", "import { get } from './a';\nget();\n");
    let cases = [
        ("export function get() {}\n", true),
        ("export const get = () => {};\n", false),
        (
            "import * as t from './t';\nfunction get() {}\nconst g = t.get;\nexport { g as get };\n",
            false,
        ),
    ];
    for (code, leads_away) in cases {
        let found = lead_away(&[target, ("a.js", code), user], "get", Some("t.js"));
        assert_eq!(!found.is_empty(), leads_away, "{code}");
    }
}

/// No import of these languages says surely whose code it names, so each
/// call is kept: a method of an extension, of a class opened again, of a
/// package's class, and one by an alias.
#[test]
fn a_language_whose_imports_do_not_say_keeps_every_call() {
    let cases = [
        (
            "open",
            ("a.kt", "package a\n\nfun java.nio.file.Path.open() = 1\n"),
            (
                "b.kt",
                "package b\n\nimport java.nio.file.Path\nimport a.open\n\nfun f(p: Path) {\n    p.open()\n    Path.open()\n}\n",
            ),
        ),
        (
            "open",
            (
                "a.swift",
                "import Foundation\nextension URL { static func open() {} }\n",
            ),
            (
                "b.swift",
                "import Foundation\nfunc f(u: URL) { URL.open(); u.open() }\n",
            ),
        ),
        (
            "open",
            (
                "a.rb",
                "require 'json'\nmodule JSON\n  def self.open\n  end\nend\n",
            ),
            ("b.rb", "require 'json'\nJSON.open()\n"),
        ),
        (
            "open",
            (
                "a.js",
                "const lib = require('lib');\nlib.prototype.open = function () {};\n",
            ),
            ("b.js", "const lib = require('lib');\nlib.open();\n"),
        ),
        (
            "run",
            (
                "Engine.java",
                "class Engine {\n  static void run() {}\n  void go(Engine e) { run(); e.run(); this.run(); }\n}\n",
            ),
            (
                "Use.java",
                "import x.Engine;\nclass Use { void f() { Engine.run(); } }\n",
            ),
        ),
        (
            "show",
            (
                "order.ex",
                "defmodule Shop.Order do\n  def show(id), do: id\nend\n",
            ),
            (
                "web.ex",
                "defmodule Web do\n  alias Shop.Order\n  alias Other.Repo\n  def page(id) do\n    Order.show(id)\n    Repo.show(id)\n  end\nend\n",
            ),
        ),
        (
            "run",
            (
                "e.php",
                "<?php\nclass Engine {\n  static function run() {}\n}\n",
            ),
            ("f.php", "<?php\nuse Lib\\Engine;\nEngine::run();\n"),
        ),
        (
            "Run",
            ("E.cs", "class Engine { public static void Run() {} }\n"),
            (
                "F.cs",
                "using Engine = Other.Engine;\nclass F { void G() { Engine.Run(); } }\n",
            ),
        ),
        (
            "run",
            ("E.scala", "object Engine { def run() = 1 }\n"),
            (
                "F.scala",
                "import x.Engine\nobject F { val a = Engine.run() }\n",
            ),
        ),
    ];
    for (name, target, user) in cases {
        let files = [target, user];
        assert_eq!(lead_away(&files, name, None), [""; 0], "{}", target.0);
        assert_eq!(
            lead_away(&files, name, Some(target.0)),
            [""; 0],
            "{}",
            target.0
        );
    }
}

/// A call whose form cannot mean what the file defines is none of it.
#[test]
fn a_call_of_another_form_is_not_of_the_definition() {
    let sites = |files: &[(&str, &str)], name: &str| {
        let dir = tempfile::tempdir().unwrap();
        for (file, text) in files {
            std::fs::write(dir.path().join(file), text).unwrap();
        }
        let root = canonical::path(dir.path()).unwrap();
        let target = root.join(files[0].0);
        let FileType::Code(lang) = detect_file_type(&target) else {
            panic!("no code");
        };
        let parsed = Parsed::new(files[0].1.to_owned(), lang).unwrap();
        let sought = Sought {
            names: &HashSet::from([name.to_owned()]),
            known: &HashSet::new(),
            owners_of: &HashSet::new(),
            limits: None,
            defined_in: &HashMap::from([(name.to_owned(), HashSet::from([target.clone()]))]),
            before: Some((&target, &parsed)),
        };
        let walk = Walk::new(&root, WalkConfig::default());
        let bloom = BloomFilterCache::new();
        let (walked, _) = find_callers(sought, walk, &bloom, |sites, _| sites).unwrap();
        let sites = walked.per_file.into_iter().flatten();
        let lines = sites.map(|(_, _, site)| site.line);
        lines.collect::<Vec<_>>()
    };
    let user = (
        "use.rs",
        "fn a(v: V) {\n    find!();\n    v.find(1);\n    find(1);\n}\n",
    );
    assert_eq!(
        sites(
            &[("m.rs", "macro_rules! find { () => {} }\n"), user],
            "find"
        ),
        [2]
    );
    assert_eq!(
        sites(&[("f.rs", "pub fn find(n: u8) {}\n"), user], "find"),
        [3, 4]
    );
    let user = (
        "Use.java",
        "class Use {\n  void a(H h) {\n    new Till();\n    h.Till();\n  }\n}\n",
    );
    let method = "class H {\n  void Till() {}\n}\n";
    assert_eq!(sites(&[("H.java", method), user], "Till"), [4]);
}

/// Each name maps to the types whose definitions of it a caller label
/// would name. A plain function of the same name adds no type, and
/// neither does a trait method declared without a body.
#[test]
fn the_caller_walk_lists_the_types_that_define_a_name() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("m.rs"),
        "struct A;\nstruct B;\nimpl A { fn new() -> A { A } }\n\
         impl B { fn new() -> B { B } fn only() {} }\nfn new() {}\nfn free() {}\n\
         trait Run { fn only(&self); }\n",
    )
    .unwrap();
    let names: HashSet<String> = ["new", "only", "free"].map(String::from).into();
    let sought = Sought {
        names: &names,
        known: &HashSet::new(),
        owners_of: &names,
        limits: None,
        defined_in: &HashMap::new(),
        before: None,
    };
    let walk = Walk::new(dir.path(), WalkConfig::default());
    let (walked, _) =
        find_callers(sought, walk, &BloomFilterCache::new(), |_, owners| owners).unwrap();
    let mut owners: HashMap<String, BTreeSet<String>> = HashMap::new();
    for (name, owner) in walked.per_file.into_iter().flatten() {
        owners.entry(name).or_default().insert(owner);
    }
    let of = |n: &str| owners.get(n).map(|o| o.iter().cloned().collect::<Vec<_>>());
    assert_eq!(of("new"), Some(vec!["A".to_string(), "B".to_string()]));
    assert_eq!(of("only"), Some(vec!["B".to_string()]));
    assert_eq!(of("free"), None);
}

/// What is known of a definition leaves out the calls that cannot mean it:
/// those of a language that calls none of its own, and, for a type, those
/// on a value, which call a member of that name.
#[test]
fn a_call_that_cannot_mean_what_is_known_is_left_out() {
    let dir = tempfile::tempdir().unwrap();
    for (file, text) in [
        ("a.rb", "data()\nx.data()\n"),
        (
            "b.ex",
            "defmodule M do\n  def data(), do: 1\n  def go(), do: data()\nend\n",
        ),
        ("c.c", "int c() { return data(); }\n"),
        ("d.cpp", "void d(V v) { data(1); v.data(); a::data(1); }\n"),
        (
            "e.py",
            "import lib\nlib.data()\nx.data()\nOuter.data()\nself.data()\n",
        ),
        ("f.js", "function f(o) {\n  new o.data();\n  o.data();\n}\n"),
    ] {
        std::fs::write(dir.path().join(file), text).unwrap();
    }
    let calls = |lang, is_type| {
        let path = SymbolPath {
            owner: Some("m.Outer".to_owned()),
            name: "data".to_owned(),
        };
        let known = Callable {
            path,
            lang,
            is_type,
        };
        let names = HashSet::from(["data".to_owned()]);
        let sought = Sought {
            names: &names,
            known: &HashSet::from([known]),
            owners_of: &names,
            limits: None,
            defined_in: &HashMap::new(),
            before: None,
        };
        let walk = Walk::new(dir.path(), WalkConfig::default());
        let bloom = BloomFilterCache::new();
        let (walked, _) = find_callers(sought, walk, &bloom, |sites, owners| {
            let file = |site: &CallerMatch| relative(&site.path, dir.path());
            let sites = sites.iter();
            let sites = sites.map(|(.., site)| format!("{}:{}", file(site), site.line));
            let owners = owners.into_iter().map(|(_, owner)| owner);
            sites.chain(owners).collect::<Vec<_>>()
        })
        .unwrap();
        walked.per_file.concat()
    };
    assert_eq!(calls(Lang::Ruby, false), ["a.rb:1", "a.rb:2"]);
    assert_eq!(calls(Lang::Elixir, false), ["b.ex:3", "M"]);
    let in_c = ["c.c:1", "d.cpp:1", "d.cpp:1", "d.cpp:1"];
    assert_eq!(calls(Lang::C, false), in_c);
    assert_eq!(calls(Lang::Cpp, true), in_c[..3]);
    assert_eq!(calls(Lang::Python, true), ["e.py:2", "e.py:4"]);
    assert_eq!(calls(Lang::JavaScript, true), ["f.js:2"]);
}

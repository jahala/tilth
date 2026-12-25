//! What a project's manifest says of it: its name, version, dependencies and
//! the members of its workspace.

use std::fmt::Write;
use std::path::{Path, PathBuf};

use tilth_core::program::manifests::{cargo_members, go_module_path, npm_members, pnpm_members};
use tilth_core::program::source::read_source;

/// A manifest file the overview reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Manifest {
    Cargo,
    PackageJson,
    GoMod,
    PyProject,
}

impl Manifest {
    /// Every manifest, in the order the overview looks for them.
    const ALL: [Self; 4] = [Self::Cargo, Self::PackageJson, Self::GoMod, Self::PyProject];

    const fn file_name(self) -> &'static str {
        match self {
            Self::Cargo => "Cargo.toml",
            Self::PackageJson => "package.json",
            Self::GoMod => "go.mod",
            Self::PyProject => "pyproject.toml",
        }
    }
}

/// The first manifest in `root`, in the order of [`Manifest::ALL`].
pub(super) fn find_manifest(root: &Path) -> Option<Manifest> {
    Manifest::ALL
        .into_iter()
        .find(|manifest| root.join(manifest.file_name()).exists())
}

/// A manifest that exists but could not be read: its read failed, its bytes
/// are binary, or its text does not parse as its format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Unreadable;

/// The `manifest:` line: the manifest's file name, then the package's name
/// and version when it gives them, or that it could not be read.
pub(super) fn manifest_line(manifest: Manifest, info: Result<&ManifestInfo, Unreadable>) -> String {
    let mut line = format!("  manifest: {}", manifest.file_name());
    match info {
        Ok(ManifestInfo {
            name: Some(name),
            version,
            ..
        }) => {
            let _ = write!(line, " ({name}");
            if let Some(version) = version {
                let _ = write!(line, " v{version}");
            }
            line.push(')');
        }
        Ok(_) => {}
        Err(Unreadable) => line.push_str(", unreadable"),
    }
    line
}

/// What the overview takes from a manifest.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct ManifestInfo {
    pub(super) name: Option<String>,
    pub(super) version: Option<String>,
    pub(super) deps: Vec<String>,
    /// The directories of the workspace's members, for a manifest that lists
    /// them.
    pub(super) members: Vec<PathBuf>,
}

/// What `manifest` in `root` holds.
pub(super) fn parse_manifest(root: &Path, manifest: Manifest) -> Result<ManifestInfo, Unreadable> {
    let content = read_source(&root.join(manifest.file_name()))
        .ok()
        .flatten()
        .ok_or(Unreadable)?;
    match manifest {
        Manifest::Cargo => parse_cargo_toml(root, &content),
        Manifest::PackageJson => parse_package_json(root, &content),
        Manifest::GoMod => Ok(parse_go_mod(&content)),
        Manifest::PyProject => parse_pyproject_toml(&content),
    }
}

/// A string field of a TOML table, `None` when it is absent or not a string
/// (a workspace member's `version.workspace = true`).
fn toml_str(table: Option<&toml::Table>, field: &str) -> Option<String> {
    table?.get(field)?.as_str().map(str::to_string)
}

/// A manifest's text is unreadable only when it is not its format. A field
/// of another shape than the overview uses is left out, and the rest read.
fn parse_cargo_toml(root: &Path, content: &str) -> Result<ManifestInfo, Unreadable> {
    let manifest: toml::Table = toml::from_str(content).map_err(|_| Unreadable)?;
    let package = manifest.get("package").and_then(toml::Value::as_table);
    let mut deps: Vec<String> = manifest
        .get("dependencies")
        .and_then(toml::Value::as_table)
        .map(|deps| deps.keys().cloned().collect())
        .unwrap_or_default();
    deps.sort();
    Ok(ManifestInfo {
        name: toml_str(package, "name"),
        version: toml_str(package, "version"),
        deps,
        members: cargo_members(root, &manifest).unwrap_or_default(),
    })
}

fn parse_package_json(root: &Path, content: &str) -> Result<ManifestInfo, Unreadable> {
    type Object = serde_json::Map<String, serde_json::Value>;
    let manifest: Object = serde_json::from_str(content).map_err(|_| Unreadable)?;
    let field = |name: &str| {
        manifest
            .get(name)
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    let mut deps: Vec<String> = manifest
        .get("dependencies")
        .and_then(serde_json::Value::as_object)
        .map(|deps| deps.keys().cloned().collect())
        .unwrap_or_default();
    deps.sort();
    // A list of patterns, or an object that holds it as `packages`.
    let workspaces: Vec<&str> = manifest
        .get("workspaces")
        .map(|listed| listed.get("packages").unwrap_or(listed))
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .collect();
    Ok(ManifestInfo {
        name: field("name"),
        version: field("version"),
        deps,
        members: pnpm_members(root).unwrap_or_else(|| npm_members(root, &workspaces)),
    })
}

/// What a `go.mod` says. Every text reads as one: a line it does not know is
/// skipped. A module marked `// indirect` is one that the project's
/// dependencies need, and is left out.
fn parse_go_mod(content: &str) -> ManifestInfo {
    let mut deps: Vec<String> = Vec::new();
    let mut in_require = false;
    for line in content.lines() {
        let (code, comment) = line.split_once("//").unwrap_or((line, ""));
        let mut words = code.split_whitespace();
        let mut module = words.next();
        if module == Some("require") {
            module = words.next();
            if module == Some("(") {
                in_require = true;
                continue;
            }
        } else if !in_require {
            continue;
        } else if module == Some(")") {
            in_require = false;
            continue;
        }
        if !comment.trim_start().starts_with("indirect") {
            deps.extend(module.map(go_module_name));
        }
    }
    deps.sort();
    ManifestInfo {
        name: go_module_path(content),
        deps,
        ..ManifestInfo::default()
    }
}

/// The word a Go module goes by: the last of its path, `net` for
/// `golang.org/x/net`, but for a major version, `validator` for
/// `github.com/go-playground/validator/v10`.
fn go_module_name(path: &str) -> String {
    let is_version = |word: &&str| {
        let digits = word.strip_prefix('v').unwrap_or_default();
        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
    };
    let name = path.rsplit('/').find(|word| !is_version(word));
    name.unwrap_or(path).to_owned()
}

fn parse_pyproject_toml(content: &str) -> Result<ManifestInfo, Unreadable> {
    let manifest: toml::Table = toml::from_str(content).map_err(|_| Unreadable)?;
    let project = manifest.get("project").and_then(toml::Value::as_table);
    let specs = project
        .and_then(|project| project.get("dependencies"))
        .and_then(toml::Value::as_array);
    let mut deps: Vec<String> = specs
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_str)
        .filter_map(|spec| {
            let bare = spec
                .split(&['>', '<', '=', '~', '!', ';', '[', ' '][..])
                .next()?
                .trim();
            (!bare.is_empty()).then(|| bare.to_string())
        })
        .collect();
    deps.sort();
    Ok(ManifestInfo {
        name: toml_str(project, "name"),
        version: toml_str(project, "version"),
        deps,
        members: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Editors on Windows save `package.json` with a byte-order mark, and
    /// `serde_json` refuses one, so the manifest vanished from the fingerprint.
    #[test]
    fn a_byte_order_mark_keeps_the_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(
            tmp.path().join("package.json"),
            "\u{feff}{\"name\": \"bom-app\", \"version\": \"1.2.3\"}\n",
        )
        .unwrap();
        let manifest = parse_manifest(tmp.path(), Manifest::PackageJson).expect("manifest parsed");
        assert_eq!(manifest.name.as_deref(), Some("bom-app"));
    }

    /// A manifest that parses and holds nothing is read, and shows as its
    /// file name alone. Only a manifest that does not parse, or is binary,
    /// is unreadable (#484).
    #[test]
    fn only_a_manifest_that_does_not_parse_is_unreadable() {
        let nothing = ManifestInfo::default();
        for (manifest, holds_nothing, broken) in [
            (Manifest::Cargo, "", "[package"),
            (Manifest::PackageJson, "{}", "{broken"),
            (Manifest::GoMod, "", "module x\0"),
            (Manifest::PyProject, "", "[project"),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join(manifest.file_name());
            fs::write(&path, holds_nothing).unwrap();
            assert_eq!(parse_manifest(tmp.path(), manifest).as_ref(), Ok(&nothing));
            fs::write(&path, broken).unwrap();
            assert_eq!(parse_manifest(tmp.path(), manifest), Err(Unreadable));
        }
    }

    /// A manifest that is valid in its format is read, whatever shape its
    /// fields have: a field the overview cannot use is left out, and the
    /// rest is kept. A workspace member's `version.workspace = true` made
    /// the whole `Cargo.toml` unreadable, though cargo reads it.
    #[test]
    fn a_field_of_another_shape_is_left_out_and_the_rest_is_read() {
        let info = |name: &str, deps: &[&str]| ManifestInfo {
            name: Some(name.to_string()),
            deps: deps.iter().map(|dep| (*dep).to_string()).collect(),
            ..ManifestInfo::default()
        };
        for (manifest, content, expected) in [
            (
                Manifest::Cargo,
                "[package]\nname = \"member\"\nversion.workspace = true\n\n\
                 [dependencies]\nserde = { workspace = true }\n",
                info("member", &["serde"]),
            ),
            (
                Manifest::Cargo,
                "[package]\nname = \"member\"\ndependencies = \"none\"\n",
                info("member", &[]),
            ),
            (
                Manifest::PackageJson,
                "{\"name\": \"app\", \"version\": 1, \"dependencies\": {\"left-pad\": \"1\"}}",
                info("app", &["left-pad"]),
            ),
            (
                Manifest::PackageJson,
                "{\"name\": \"app\", \"dependencies\": []}",
                info("app", &[]),
            ),
            (
                Manifest::PyProject,
                "[project]\nname = \"app\"\nversion = 2\ndependencies = [\"requests>=2\", 3]\n",
                info("app", &["requests"]),
            ),
            (
                Manifest::PyProject,
                "[project]\nname = \"app\"\ndependencies = \"requests\"\n",
                info("app", &[]),
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            fs::write(tmp.path().join(manifest.file_name()), content).unwrap();
            assert_eq!(
                parse_manifest(tmp.path(), manifest),
                Ok(expected),
                "{content}"
            );
        }
        // JSON that is no object is not a `package.json`.
        assert_eq!(parse_package_json(Path::new(""), "[]"), Err(Unreadable));
    }

    /// Every module of a Go project's tree was listed, by its last word, so
    /// the few it imports were lost among them and `validator/v10` read
    /// `v10`.
    #[test]
    fn a_go_project_depends_on_the_modules_it_imports() {
        let go_mod = "module \"example.com/till\" // the module\n\ngo 1.24\n\n\
            require golang.org/x/net v0.47.0\n\n\
            require (\n\tgithub.com/a/validator/v10 v10.28.0\n\t// a note\n\tgopkg.in/yaml.v3 v3.0.1 // for tests\n)\n\n\
            require (\n\tgithub.com/b/spew v1.1.1 // indirect\n)\n\n\
            require github.com/b/pretty v0.3.0 // indirect\n\n\
            replace (\n\tgithub.com/a/validator/v10 => ../validator\n)\n";
        let info = parse_go_mod(go_mod);
        assert_eq!(info.name.as_deref(), Some("example.com/till"));
        assert_eq!(info.deps, ["net", "validator", "yaml.v3"]);
    }

    #[test]
    fn test_manifest_parsing() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let info = parse_manifest(root, Manifest::Cargo).expect("should parse Cargo.toml");

        assert_eq!(info.name.as_deref(), Some("tilth"));
        assert!(info.version.is_some(), "should have a version");
        assert!(
            info.deps.iter().any(|d| d == "clap"),
            "deps should include clap: {:?}",
            info.deps
        );
        assert!(
            info.deps.iter().any(|d| d == "memchr"),
            "deps should include memchr: {:?}",
            info.deps
        );
    }
}

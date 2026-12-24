pub mod definitions;
pub mod detection;
pub(crate) mod import_rules;
pub mod outline;
pub mod treesitter;

pub mod spec;

pub(crate) mod bash;
pub mod c;
pub mod cpp;
pub(crate) mod csharp;
pub(crate) mod dockerfile;
pub(crate) mod elixir;
pub mod go;
pub(crate) mod java;
pub(crate) mod javascript;
pub(crate) mod kotlin;
pub(crate) mod make;
pub(crate) mod php;
pub(crate) mod python;
pub(crate) mod ruby;
pub(crate) mod rust;
pub(crate) mod scala;
pub(crate) mod swift;
pub(crate) mod tsx;
pub(crate) mod typescript;

use std::collections::HashMap;
use std::path::Path;
use std::sync::LazyLock;

use crate::types::{FileType, Lang};

/// Extension → language lookup, built once from every `LangSpec.extensions`.
static EXT_TO_LANG: LazyLock<HashMap<&'static str, Lang>> = LazyLock::new(|| {
    let mut map = HashMap::new();
    for &lang in Lang::ALL {
        for &ext in spec::spec(lang).extensions {
            map.entry(ext).or_insert(lang);
        }
    }
    map
});

/// Detect file type by extension, then by name.
pub fn detect_file_type(path: &Path) -> FileType {
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) => {
            if let Some(&lang) = EXT_TO_LANG.get(ext) {
                return FileType::Code(lang);
            }
            // Non-code extensions stay enumerated here.
            match ext {
                "md" | "mdx" | "rst" => FileType::Markdown,
                "json" | "yaml" | "yml" | "toml" | "xml" | "ini" => FileType::StructuredData,
                "csv" | "tsv" => FileType::Tabular,
                "log" => FileType::Log,
                _ => FileType::Other,
            }
        }
        None => file_type_from_name(path),
    }
}

/// Detect a file's type from its path and content: [`detect_file_type`],
/// with a code language settled by [`refine_lang`]. Use this wherever the
/// content is parsed.
#[must_use]
pub fn detect_file_type_with_content(path: &Path, content: &str) -> FileType {
    match detect_file_type(path) {
        FileType::Code(lang) => FileType::Code(refine_lang(lang, path, content)),
        other => other,
    }
}

/// Settle the language the path gave `path` by its content, for a name that
/// languages share (`LangSpec::by_content`). The path decides every other.
#[must_use]
pub fn refine_lang(lang: Lang, path: &Path, content: &str) -> Lang {
    spec::spec(lang)
        .by_content
        .map_or(lang, |by_content| by_content(path, content))
}

fn file_type_from_name(path: &Path) -> FileType {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return FileType::Other;
    };
    // Code filenames come from each language's `spec.filenames`.
    for &lang in Lang::ALL {
        if spec::spec(lang).filenames.contains(&name) {
            return FileType::Code(lang);
        }
    }
    if name.starts_with(".env") {
        return FileType::StructuredData;
    }
    FileType::Other
}

/// Find the nearest package root by looking for manifest files.
///
/// The manifest list is aggregated from every language's `spec.manifests`. A
/// directory is a package root if it contains *any* manifest; order is
/// irrelevant because the matched directory is returned regardless of which
/// manifest hit.
#[must_use]
pub fn package_root(path: &Path) -> Option<&Path> {
    manifest_root(path, Lang::ALL)
}

/// The nearest directory at or above `path` that holds a manifest of one of
/// `langs`: `Cargo.toml` alone finds a file's Cargo package.
pub(crate) fn manifest_root<'a>(path: &'a Path, langs: &[Lang]) -> Option<&'a Path> {
    path.ancestors().find(|dir| {
        langs
            .iter()
            .flat_map(|&lang| spec::spec(lang).manifests)
            .any(|manifest| dir.join(manifest).exists())
    })
}

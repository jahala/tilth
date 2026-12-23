//! What the tests of each language's import rules share.

use std::fs;
use std::path::Path;

use crate::imports::{extract_imports, resolve_related_files};
use crate::lang::detect_file_type_with_content;
use crate::lang::import_rules::Binding;
use crate::parsed::parse;
use crate::types::{FileType, Lang};

/// The files `rel` (a file under `root`) imports, relative to `root`.
#[expect(
    clippy::disallowed_methods,
    reason = "by design: tests read the files they check directly"
)]
pub(crate) fn related(root: &Path, rel: &str) -> Vec<String> {
    let file = root.join(rel);
    let content = fs::read_to_string(&file).unwrap();
    let FileType::Code(lang) = detect_file_type_with_content(&file, &content) else {
        panic!("{rel} is not code");
    };
    resolve_related_files(&file, &parse(&content, lang))
        .iter()
        .map(|p| crate::test_paths::relative(p, root))
        .collect()
}

pub(crate) fn write_tree(root: &Path, files: &[(&str, &str)]) {
    for (rel, content) in files {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
}

pub(crate) fn sources(content: &str, lang: Lang) -> Vec<String> {
    extract_imports(&parse(content, lang))
        .into_iter()
        .map(|i| i.source)
        .collect()
}

/// Each import `content` gives, as its source and its bindings, against
/// `expected`.
pub(crate) fn assert_binds(content: &str, lang: Lang, expected: &[(&str, Vec<Binding>)]) {
    let found: Vec<(String, Vec<Binding>)> = extract_imports(&parse(content, lang))
        .into_iter()
        .map(|import| (import.source, import.bindings))
        .collect();
    let expected: Vec<(String, Vec<Binding>)> = expected
        .iter()
        .map(|(source, bindings)| ((*source).to_string(), bindings.clone()))
        .collect();
    assert_eq!(found, expected, "{lang:?}");
}

/// `name` stands for what the import's source names.
pub(crate) fn whole(name: &str) -> Binding {
    Binding::Source {
        name: name.to_string(),
    }
}

/// `name` stands for `member` of the source module.
pub(crate) fn member(name: &str, member: &str) -> Binding {
    Binding::Member {
        name: name.to_string(),
        member: member.to_string(),
    }
}

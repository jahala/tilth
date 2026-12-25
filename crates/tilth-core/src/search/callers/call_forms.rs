//! Every way a language writes a call is a call site.
//!
//! `tests/calls/` holds a source for each language. A line that calls says so
//! in a comment, with the definition it is in and the form it has:
//! `// calls ring in Till.sell (through a value)`. One that only names what
//! could be called says that: `// names ring (a function value)`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::tests::caller_labels;
use crate::lang::detect_file_type;
use crate::lang::table::spec;
use crate::source::read_source;
use crate::types::{FileType, Lang};

/// The sources, each with its language, by their paths.
fn sources() -> Vec<(PathBuf, Lang)> {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/calls");
    let files = std::fs::read_dir(folder).unwrap();
    let mut files: Vec<PathBuf> = files.map(|file| file.unwrap().path()).collect();
    files.sort();
    let of_language = |file: PathBuf| match detect_file_type(&file) {
        FileType::Code(lang) => (file, lang),
        other => panic!("{file:?} is {other:?}"),
    };
    files.into_iter().map(of_language).collect()
}

/// The call sites `source` says each name in its comments has, as (line,
/// caller).
fn noted(source: &str, comment: &str) -> BTreeMap<String, Vec<(u32, String)>> {
    let mut sites: BTreeMap<String, Vec<(u32, String)>> = BTreeMap::new();
    let lines = (1..).zip(source.lines());
    for (line, text) in lines.filter(|(_, text)| !text.trim_start().starts_with(comment)) {
        let calls = text.split_once(&format!("{comment} calls "));
        for note in calls.iter().flat_map(|(_, notes)| notes.split("; ")) {
            let (name, rest) = note.split_once(" in ").expect(note);
            let (caller, _) = rest.split_once(" (").expect(note);
            let sites = sites.entry(name.to_owned()).or_default();
            sites.push((line, caller.to_owned()));
        }
        let names = text.split_once(&format!("{comment} names "));
        for note in names.iter().flat_map(|(_, notes)| notes.split("; ")) {
            let (name, _) = note.split_once(" (").expect(note);
            sites.entry(name.to_owned()).or_default();
        }
    }
    sites
}

#[test]
fn a_name_is_called_where_the_source_says_so_and_nowhere_else() {
    for (path, lang) in sources() {
        let file = path.file_name().unwrap().to_str().unwrap();
        let source = read_source(&path).unwrap().unwrap();
        let want = noted(&source, spec(lang).line_comment);
        let calls = |name: &String| (name.clone(), caller_labels(file, &source, name));
        let got: BTreeMap<String, Vec<(u32, String)>> = want.keys().map(calls).collect();
        assert_eq!(got, want, "{file}");
    }
}

#[test]
fn every_language_with_calls_has_a_source() {
    let sources = sources();
    for lang in Lang::ALL {
        let has_calls = spec(*lang).callee_query.is_some();
        let has_source = sources.iter().any(|(_, of)| of == lang);
        assert_eq!(has_source, has_calls, "{lang:?}");
    }
}

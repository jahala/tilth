//! The merge conflicts in a file of the working tree.

use std::path::Path;

use tilth_core::program::lines::lines_between;
use tilth_core::program::{conflict, source};
use tilth_core::{
    FileType, OutlineEntry, OutlineKind, Parsed, detect_file_type_with_content, outline_entries,
};

use super::change::Conflict;

/// The merge conflicts in the working-tree file at `path`, each with the
/// function it lies in.
pub(super) fn detect_conflicts(path: &Path, repo: &Path) -> Vec<Conflict> {
    let disk = repo.join(path);
    let Ok(Some(content)) = source::read_source(&disk) else {
        return Vec::new();
    };
    let found = conflict::find(&content);
    if found.is_empty() {
        return Vec::new();
    }
    let side = |range: &tree_sitter::Range| content[range.start_byte..range.end_byte].to_string();
    let entries = match detect_file_type_with_content(path, &content) {
        FileType::Code(lang) => Parsed::new(content.clone(), lang)
            .as_ref()
            .map_or_else(Vec::new, outline_entries),
        _ => Vec::new(),
    };
    found
        .iter()
        .map(|conflict| {
            let whole = lines_between(conflict.whole.start_point, conflict.whole.end_point);
            let line = whole.first();
            Conflict {
                line,
                ours: side(&conflict.ours),
                theirs: side(&conflict.theirs),
                enclosing_fn: find_enclosing_function(&entries, line),
            }
        })
        .collect()
}

/// Find the enclosing function for a given line number by walking the outline.
fn find_enclosing_function(entries: &[OutlineEntry], line: u32) -> Option<String> {
    for entry in entries {
        if entry.lines().holds(line) {
            // Check children first for more specific match.
            if let Some(child_name) = find_enclosing_function(&entry.children, line) {
                return Some(child_name);
            }
            if matches!(entry.kind, OutlineKind::Function) {
                return Some(entry.name.clone());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each conflict of a file `name` that holds `content`: its line, its
    /// function, and its two sides.
    fn conflicts_of(name: &str, content: &str) -> Vec<(u32, Option<String>, String, String)> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(name), content).unwrap();
        detect_conflicts(Path::new(name), dir.path())
            .into_iter()
            .map(|c| (c.line, c.enclosing_fn, c.ours, c.theirs))
            .collect()
    }

    /// Both conflicts are placed from one parse of the file.
    #[test]
    fn each_conflict_is_placed_in_its_own_function() {
        let content = "fn one() {\n<<<<<<< ours\n    1;\n=======\n    2;\n>>>>>>> theirs\n}\n\
                       fn two() {\n<<<<<<< ours\n    3;\n=======\n    4;\n>>>>>>> theirs\n}\n";
        let conflict = |line, name: &str, ours: &str, theirs: &str| {
            (line, Some(name.into()), ours.into(), theirs.into())
        };
        assert_eq!(
            conflicts_of("a.rs", content),
            [
                conflict(2, "one", "    1;\n", "    2;\n"),
                conflict(9, "two", "    3;\n", "    4;\n"),
            ]
        );
        assert_eq!(tilth_core::program::parses::of(content), 1);
    }

    #[test]
    fn the_base_of_a_conflict_is_on_neither_side() {
        let content = "<<<<<<< ours\n1\n||||||| base\n0\n=======\n2\n>>>>>>> theirs\n";
        assert_eq!(
            conflicts_of("a.txt", content),
            [(1, None, "1\n".into(), "2\n".into())]
        );
    }
}

//! Bash language spec.

use std::path::Path;

use crate::lang::import_rules::{ImportRules, Reference, Resolver, Statements, Target};
use crate::lang::spec::{
    LangSpec, NameRule, StdlibRule, StripFamily, DEFAULT_DEFS, DEFAULT_DEF_KINDS,
};
use crate::manifests::Manifests;

const CALLEE_QUERY: &str = "(command name: (command_name) @callee)\n";

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "Bash",
    extensions: &["sh", "bash", "bats"],
    filenames: &[".bashrc", ".bash_profile", ".bash_aliases", ".profile"],
    grammar: Some(tree_sitter_bash::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    sibling_query: None,
    stdlib: StdlibRule::None,
    manifests: &[],
    definition_kinds: DEFAULT_DEF_KINDS,
    declaration_kinds: &[],
    imports: IMPORTS,
    names: NameRule {
        letters: &['-'],
        marks: &[],
    },
    strip_family: Some(StripFamily::Bash),
    extract_receiver: None,
    callee_filter: None,
    test_site: None,
    definitions: DEFAULT_DEFS,
};

const IMPORTS: ImportRules = ImportRules {
    statements: Statements::Lines,
    is_line: |line| {
        line.strip_prefix("source")
            .or_else(|| line.strip_prefix('.'))
            .is_some_and(|rest| rest.starts_with(char::is_whitespace))
    },
    is_external,
    resolver: Some(Resolver {
        target: sourced_file,
        can_name: |_, _| true,
    }),
    package: None,
};

/// Whether `source` is no path relative to the script: a bare name, which the
/// shell looks up on its `PATH`, or an absolute path.
fn is_external(source: &str) -> bool {
    !source.starts_with('.')
}

/// The script a relative path in `file` sources, with no extension inferred.
fn sourced_file(reference: &Reference, file: &Path, _: &Manifests) -> Option<Target> {
    let source = &reference.import()?.source;
    let candidate = file.parent()?.join(source);
    (!is_external(source) && candidate.is_file()).then(|| candidate.into())
}

#[cfg(test)]
mod tests {
    use crate::imports::is_import_line;
    use crate::test_imports::{related, write_tree};
    use crate::types::Lang;

    #[test]
    fn bash_is_import_line_tab_separated() {
        // Tab between `source` and path is valid bash and must be detected.
        assert!(
            is_import_line("source\t./lib.sh", Lang::Bash),
            "source<TAB>./lib.sh should be detected as an import line"
        );
        // False positives: `sourcefile=1` looks like it starts with `source` but
        // has no whitespace separator.
        assert!(
            !is_import_line("sourcefile=1", Lang::Bash),
            "sourcefile=1 must not be detected as an import line"
        );
        // `./script.sh` is a script execution, not a source directive.
        assert!(
            !is_import_line("./script.sh", Lang::Bash),
            "./script.sh must not be detected as an import line"
        );
        // `.bashrc` — dot followed by non-whitespace, not a source directive.
        assert!(
            !is_import_line(".bashrc", Lang::Bash),
            ".bashrc must not be detected as an import line"
        );
    }
    /// The shell looks a bare name up on its `PATH`, so only a path relative
    /// to the script names a file beside it.
    #[test]
    fn a_relative_source_names_its_script() {
        let tmp = tempfile::tempdir().unwrap();
        write_tree(
            tmp.path(),
            &[
                ("lib/a.sh", ""),
                ("b.sh", ""),
                (
                    "main.sh",
                    "source ./lib/a.sh\nsource b.sh\n. ./missing.sh\n",
                ),
            ],
        );
        assert_eq!(related(tmp.path(), "main.sh"), ["lib/a.sh"]);
    }
}

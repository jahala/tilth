//! Bash language spec, and the cases of a Bats test file.

use std::path::Path;

use crate::lang::definitions::{Definitions, Difference, Row, Thing};
use crate::lang::import_rules::{
    module_by_stem, text, Binding, Import, ImportRules, Reference, Resolver, Statements, Target,
};
use crate::lang::spec::{
    CallForms, EntryRules, LangSpec, NameRule, OutlineWords, StdlibRule, StripFamily, TestRules,
};
use crate::lang::treesitter::{
    extract_definition_name, in_function, node_text_simple, NodeTextMode,
};
use crate::manifests::Manifests;
use crate::parser;
use crate::types::{TestEntry, TestKind};

const CALLEE_QUERY: &str = "(command name: (command_name) @callee)\n";

const TESTS: TestRules = TestRules {
    file_name: |_, extension| (extension == "bats").then_some("*.bats"),
    entries: bats_cases,
    ..TestRules::BY_DIRECTORY
};

const DEFINES: Definitions = Definitions::by_kind(&[
    Row::new("function_definition", Thing::Function),
    Row::new("variable_assignment", Thing::Global).named(assigned),
    // The assignment in it defines the name. `export RATE` alone names a
    // variable set elsewhere.
    Row::new("declaration_command", Thing::Global)
        .named(declared)
        .differs(Difference::ONLY_IN_OUTLINE),
]);

/// The variable an assignment sets, unless `local`, `declare` or `typeset`
/// declares it in a function: a plain `VAR=1` there sets a global.
fn assigned(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    let local = is_local_declaration(node.parent(), lines) && in_function(node, |_| false);
    (!local)
        .then(|| extract_definition_name(node, lines))
        .flatten()
}

/// The first name a command such as `export RATE=1 LIMIT` declares. `declare
/// -p` declares none.
fn declared(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    let mut cursor = node.walk();
    let name = node
        .children(&mut cursor)
        .find_map(|child| match child.kind() {
            "variable_assignment" => extract_definition_name(child, lines),
            "variable_name" => Some(node_text_simple(child, lines, NodeTextMode::Full)),
            _ => None,
        });
    name
}

/// Whether `node` is a `local`, `declare` or `typeset` command, without the
/// `-g` that makes `declare` global. Flags combine in one word: `-gA`.
fn is_local_declaration(node: Option<tree_sitter::Node>, lines: &[&str]) -> bool {
    let Some(node) = node.filter(|n| n.kind() == "declaration_command") else {
        return false;
    };
    let mut cursor = node.walk();
    let mut children = node.children(&mut cursor);
    let local = children
        .next()
        .is_some_and(|k| matches!(k.kind(), "local" | "declare" | "typeset"));
    let global = |c: tree_sitter::Node| {
        c.kind() == "word"
            && node_text_simple(c, lines, NodeTextMode::Full)
                .strip_prefix('-')
                .is_some_and(|flags| flags.contains('g'))
    };
    local && !children.any(global)
}

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "Bash",
    // The grammar reads KornShell scripts as well as Bash's own, but not zsh's:
    // in a file of those it loses functions to the first glob qualifier.
    extensions: &["sh", "bash", "bats", "ksh"],
    filenames: &[
        ".bashrc",
        ".bash_profile",
        ".bash_login",
        ".bash_logout",
        ".bash_aliases",
        ".profile",
    ],
    by_content: None,
    compile_target: false,
    grammar: Some(tree_sitter_bash::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    siblings: None,
    stdlib: StdlibRule::None,
    manifests: &[],
    defines: DEFINES,
    entries: EntryRules::COMMON,
    imports: IMPORTS,
    names: NameRule {
        letters: &['-'],
        marks: &[],
    },
    strip_family: Some(StripFamily::Bash),
    callee_filter: None,
    is_callee_keyword: |_| false,
    call_forms: CallForms::PLAIN,
    tests: TESTS,
    words: OutlineWords::COMMON,
};

const IMPORTS: ImportRules = ImportRules {
    statements: Statements::Tree {
        outlined: &[],
        query: "(command) @statement",
        max_depth: None,
        read: read_source,
    },
    is_line: |line| after_source(line).is_some(),
    is_external,
    source_in: sourced_path,
    resolver: Some(Resolver {
        target: sourced_file,
        reached_by_import: |_, _| true,
    }),
    module_name: module_by_stem,
    package: None,
    names_type: None,
    program_wide: None,
    reexports: None,
    private_names: None,
};

/// Read a `source` or `.` command, whose first argument is the script. The
/// file sees every name the script declares.
fn read_source(command: tree_sitter::Node, src: &str, out: &mut Vec<Reference>) {
    let sources = |name| matches!(text(name, src), "source" | ".");
    if !command.child_by_field_name("name").is_some_and(sources) {
        return;
    }
    let script = command
        .child_by_field_name("argument")
        .filter(|script| matches!(script.kind(), "word" | "string" | "raw_string"));
    if let Some(script) = script {
        let source = spelled_path(text(script, src)).to_string();
        out.push(Import::new(command, script, source, vec![Binding::Glob]).into());
    }
}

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

/// Bash parses `@test "title" {` as a command, without pairing the braces.
/// Rewrite only those headers as functions in a scratch copy so Bash can
/// find each body's closing brace. Preserve line breaks for the result ranges.
fn bats_cases(root: tree_sitter::Node, content: &str) -> Vec<TestEntry> {
    let mut titles = std::collections::BTreeMap::new();
    let mut normalized = String::new();
    let mut copied_until = 0;
    let mut cursor = root.walk();
    for statement in root.named_children(&mut cursor) {
        let Some(node) = leading_bash_command(statement) else {
            continue;
        };
        let (Some(name), Some(title), Some(brace)) = (
            node.named_child(0),
            node.named_child(1),
            node.named_child(2),
        ) else {
            continue;
        };
        let bytes = content.as_bytes();
        let Ok(open) = brace.utf8_text(bytes) else {
            continue;
        };
        // Bash may combine an empty "{ }" block into one word.
        let empty_block = open
            .strip_prefix('{')
            .and_then(|s| s.strip_suffix('}'))
            .is_some_and(|inner| inner.trim().is_empty());
        if name.utf8_text(bytes) != Ok("@test") || (open != "{" && !empty_block) {
            continue;
        }
        let quote = match title.kind() {
            "string" => '"',
            "raw_string" => '\'',
            _ => continue,
        };
        let Ok(raw) = title.utf8_text(bytes) else {
            continue;
        };
        let Some(title) = raw.strip_prefix(quote).and_then(|s| s.strip_suffix(quote)) else {
            continue;
        };
        let start = node.start_byte();
        let end = brace.start_byte();
        if !content[..start]
            .rsplit('\n')
            .next()
            .is_some_and(|line| line.trim().is_empty())
        {
            continue;
        }
        normalized.push_str(&content[copied_until..start]);
        normalized.push_str("t()");
        normalized.extend(content[start..end].chars().filter(|&ch| ch == '\n'));
        // Bats allows an empty block; a Bash function needs a command.
        normalized.push_str(" { :; ");
        copied_until = end + 1;
        let position = node.start_position();
        titles.insert((position.row, position.column), title);
    }

    if titles.is_empty() {
        return Vec::new();
    }
    normalized.push_str(&content[copied_until..]);
    let Some(normalized) = parser::tree(&tree_sitter_bash::LANGUAGE.into(), &normalized) else {
        return Vec::new();
    };
    let root = normalized.root_node();
    let mut cursor = root.walk();
    root.named_children(&mut cursor)
        .filter_map(|node| {
            let position = node.start_position();
            let title = titles.get(&(position.row, position.column))?;
            let body = node.child_by_field_name("body")?;
            let close = body.child(body.child_count().checked_sub(1)?)?;
            if node.kind() != "function_definition" || close.kind() != "}" || close.is_missing() {
                return None;
            }
            Some(TestEntry {
                name: (*title).to_owned(),
                callee: "@test".to_owned(),
                kind: TestKind::Case,
                start_line: node.start_position().row as u32 + 1,
                end_line: close.end_position().row as u32 + 1,
                depth: 0,
            })
        })
        .collect()
}

/// A trailing redirect, pipe, or conditional can wrap the header's command.
/// Follow only the leading statement; commands inside bodies are not headers.
fn leading_bash_command(mut node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    while matches!(node.kind(), "redirected_statement" | "pipeline" | "list") {
        let first = node.named_child(0)?;
        if first.start_byte() != node.start_byte() {
            return None;
        }
        node = first;
    }
    (node.kind() == "command").then_some(node)
}

/// What follows the command's name when `line` opens a `source` or `.`
/// command.
fn after_source(line: &str) -> Option<&str> {
    line.strip_prefix("source")
        .or_else(|| line.strip_prefix('.'))
        .filter(|rest| rest.starts_with(char::is_whitespace))
}

/// The path a `source` or `.` line names: its first argument, which ends at
/// a space or an operator outside quotes.
fn sourced_path(statement: &str) -> String {
    let arguments = after_source(statement).unwrap_or(statement).trim_start();
    let mut quote = None;
    let end = arguments.find(|c: char| match quote {
        Some(open) => {
            if c == open {
                quote = None;
            }
            false
        }
        None if matches!(c, '"' | '\'') => {
            quote = Some(c);
            false
        }
        None => c.is_whitespace() || ";&|<>()".contains(c),
    });
    spelled_path(end.map_or(arguments, |end| &arguments[..end])).to_string()
}

/// The path an argument spells, without its quotes. Empty where an expansion
/// is part of it.
fn spelled_path(argument: &str) -> &str {
    if argument.contains(['$', '`']) {
        ""
    } else {
        argument.trim_matches(['"', '\''])
    }
}

#[cfg(test)]
mod tests {
    use crate::imports::{extract_import_source, extract_imports, is_import_line};
    use crate::parsed::parse;
    use crate::test_imports::{related, sources, write_tree};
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

    #[test]
    fn a_script_is_sourced_wherever_a_command_can_stand() {
        for content in [
            "source ./a.sh # helpers\n",
            ". ./a.sh\n",
            ". './a.sh' arg\n",
            "source \"./a.sh\";\n",
            "source \\\n  ./a.sh\n",
            "[ -r ./a.sh ] && . ./a.sh\n",
            "true || . ./a.sh || exit 1\n",
            "if true; then . ./a.sh; fi\n",
            "f() { source ./a.sh; }\n",
            "case $x in a) . ./a.sh ;; esac\n",
            "(. ./a.sh) > log 2>&1\n",
            "x=$(. ./a.sh; echo $y)\n",
            "@test \"x\" {\n  source ./a.sh\n}\n",
            // The grammar reads only part of these.
            "if [ x ; then {{ (\nsource ./a.sh\n}}\n",
        ] {
            assert_eq!(sources(content, Lang::Bash), ["./a.sh"], "{content:?}");
        }
    }

    #[test]
    fn a_script_the_file_does_not_spell_out_is_no_import() {
        for content in [
            "source \"$dir/a.sh\"\n",
            "source \"$dir\"/a.sh\n",
            ". ${dir}/a.sh\n",
            "source `dirname x`/a.sh\n",
            "source <(./a.sh)\n",
            ". $x ./a.sh\n",
            "source\n",
            "source < ./a.sh\n",
            "echo source ./a.sh\n",
            "cat <<EOF\nsource ./a.sh\nEOF\n",
            "echo '\nsource ./a.sh\n'\n",
            "# source ./a.sh\n",
            "./a.sh\n",
        ] {
            assert!(sources(content, Lang::Bash).is_empty(), "{content:?}");
        }
    }

    #[test]
    fn a_sourced_script_is_on_the_line_that_names_it() {
        let import = extract_imports(&parse("\nsource \\\n  ./a.sh\n", Lang::Bash)).remove(0);
        assert_eq!((import.line, import.start_line, import.end_line), (3, 2, 3));
    }

    #[test]
    fn a_source_statements_text_names_its_first_argument() {
        for (statement, path) in [
            ("source ./a.sh # helpers", "./a.sh"),
            (". \"./a b.sh\" arg", "./a b.sh"),
            ("source ./a.sh; echo", "./a.sh"),
            (". ./a.sh>/dev/null", "./a.sh"),
            ("source \"$dir\"/a.sh", ""),
            ("source `dirname x`/a.sh", ""),
        ] {
            assert_eq!(
                extract_import_source(statement, Some(Lang::Bash)),
                path,
                "{statement}"
            );
        }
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

    #[test]
    fn bash_extract_import_source_source_keyword() {
        let line = "source ./lib/utils.sh";
        let result = extract_import_source(line, Some(Lang::Bash));
        assert_eq!(result, "./lib/utils.sh");
    }

    #[test]
    fn bash_extract_import_source_dot_keyword() {
        let line = ". ./config.sh";
        let result = extract_import_source(line, Some(Lang::Bash));
        assert_eq!(result, "./config.sh");
    }

    #[test]
    fn bash_extract_import_source_quoted() {
        let line = r#"source "./lib/helpers.sh""#;
        let result = extract_import_source(line, Some(Lang::Bash));
        assert_eq!(result, "./lib/helpers.sh");
    }

    #[test]
    fn bash_extract_import_source_variable_expanded_returns_empty() {
        let line = r#"source "$DIR/lib.sh""#;
        let result = extract_import_source(line, Some(Lang::Bash));
        assert!(
            result.is_empty(),
            "variable-expanded source should return empty, got: {result:?}"
        );
    }

    #[test]
    fn bash_extract_import_source_tab_separated() {
        // `source\t./lib.sh` (tab separator) must be parsed correctly.
        let result = extract_import_source("source\t./lib/utils.sh", Some(Lang::Bash));
        assert_eq!(result, "./lib/utils.sh");
    }
}

#[cfg(test)]
mod bats_tests {
    use super::*;
    use crate::parsed::parse;
    use crate::test_structure::test_entries;
    use crate::types::Lang;

    #[test]
    fn bats_names_cases_and_their_brace_ranges() {
        let source = r#"setup() { echo ready; }
@test "rejects empty input" {
  run ./check.sh ""
  [ "$status" -eq 1 ]
}
@test 'unicode π and a literal }' {
  helper() { echo "}"; }
  cat <<'END'
}
@test "inside a heredoc" {
END
  run helper
}
@test "inline" { run true; }
teardown() { echo done; }
"#;
        let actual: Vec<_> = test_entries(&parse(source, Lang::Bash))
            .into_iter()
            .map(|entry| {
                (
                    entry.name,
                    entry.kind,
                    entry.start_line,
                    entry.end_line,
                    entry.depth,
                )
            })
            .collect();
        assert_eq!(
            actual,
            [
                ("rejects empty input".into(), TestKind::Case, 2, 5, 0),
                ("unicode π and a literal }".into(), TestKind::Case, 6, 13, 0),
                ("inline".into(), TestKind::Case, 14, 14, 0),
            ]
        );
    }

    #[test]
    fn bats_keeps_inline_redirects_pipelines_and_empty_bodies() {
        let source = r#"@test "redirect" { echo ok > "$file"; }
@test "pipe" { echo ok | grep ok; }
@test "and" { true && echo ok; }
@test "empty" { }
"#;
        let entries: Vec<_> = test_entries(&parse(source, Lang::Bash))
            .into_iter()
            .map(|entry| (entry.name, entry.start_line, entry.end_line))
            .collect();
        assert_eq!(
            entries,
            [
                ("redirect".into(), 1, 1),
                ("pipe".into(), 2, 2),
                ("and".into(), 3, 3),
                ("empty".into(), 4, 4),
            ]
        );
    }

    #[test]
    fn bats_ignores_incomplete_cases_and_ordinary_shell_commands() {
        let source = r#"echo '@test "not a case" {'
@test "no brace"
@test "unterminated" {
  run true
"#;
        assert_eq!(test_entries(&parse(source, Lang::Bash)), []);
    }
}

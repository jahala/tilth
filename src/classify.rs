//! What a query typed on the command line asks for: a file to read, a glob
//! to list, or a search and its kind.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use tilth_core::{FileType, detect_file_type};

use crate::error::{Error, QueryFault};
use crate::search::shape::{is_symbol_name, lists_names};
use crate::search::{Find, Guess, Kind, Names};

/// What a CLI query asks for. Only `Read` holds a resolved path.
#[derive(Debug)]
pub(crate) enum Classified<'a> {
    /// A file to read.
    Read(PathBuf),
    /// A glob: the files whose path matches it.
    Glob(&'a str),
    Search(Find<'a>),
}

/// Classify a CLI query by byte-pattern matching.
/// No regex engine — `matches!` compiles to a jump table. A list of more
/// names than a search takes is refused.
pub(crate) fn classify<'a>(query: &'a str, scope: &Path) -> Result<Classified<'a>, Error> {
    // 0. A regex between slashes. Must come before the glob check: regex metacharacters
    //    ([, {, *) overlap with glob syntax. What a path may be stays one: `/src/`, which
    //    holds no metacharacter and no space, and a path that exists whose last component
    //    happens to spell flags (`/tmp/s`).
    let path = || {
        if query.ends_with('/') {
            !has_regex_metachar(query) && !query.contains(' ')
        } else {
            scope.join(query).try_exists().unwrap_or(false)
        }
    };
    match slashed_regex(query) {
        Ok(Some(pattern)) if !path() => return Ok(Classified::Search(Find::Regex(pattern))),
        Err(unknown_flag) if !path() => return Err(unknown_flag),
        _ => {}
    }

    // 1. Glob — check first because globs can contain path separators.
    //    But only if no spaces: real globs don't have spaces, content like "import { X }" does.
    //    Glob characters in a shape no file name carries (`Searcher.*Builder`,
    //    `[0-9]+`) make the query a regex: listing files for it always found none.
    if !query.contains(' ')
        && query
            .bytes()
            .any(|b| matches!(b, b'*' | b'?' | b'{' | b'['))
    {
        if is_regex_shaped(query) {
            return Ok(Classified::Search(Find::Regex(query.into())));
        }
        return Ok(Classified::Glob(query));
    }

    // 2. File path — contains separator or starts with ./ ../
    //    But only if no spaces around the separator ("TODO: fix this/that" is content, not a path)
    if (query.starts_with("./") || query.starts_with("../"))
        || (query.contains('/') && !query.contains(' '))
    {
        let resolved = scope.join(query);
        return Ok(match resolved.try_exists() {
            Ok(true) => Classified::Read(resolved),
            _ => Classified::Search(Find::Guess(Guess::Path(query))),
        });
    }

    // 3. Starts with . — could be dotfile (.gitignore) or relative path
    if query.starts_with('.') {
        let resolved = scope.join(query);
        if resolved.try_exists().unwrap_or(false) {
            return Ok(Classified::Read(resolved));
        }
    }

    // 4. Pure numeric — always content search (HTTP codes, error numbers)
    if query.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(Classified::Search(Find::Text(query)));
    }

    // 5. Bare filename — only check filesystem for queries that look like filenames
    //    (have an extension or match known extensionless names like README, Makefile, etc.)
    if looks_like_filename(query) {
        let resolved = scope.join(query);
        if resolved.try_exists().unwrap_or(false) {
            return Ok(Classified::Read(resolved));
        }
        // `Auth.validate` looks like one too, and is a member.
        if is_file_name(query) {
            return Ok(Classified::Search(Find::Guess(Guess::File(query))));
        }
    }

    // 6. Identifier — no whitespace, starts with letter/underscore/$/@ — or a
    //    `::` path of identifiers (`B::run`, `std::path::Path`).
    if is_symbol_name(query) {
        // Sub-classify: exact symbol vs concept
        if looks_like_exact_symbol(query) {
            return Ok(Classified::Search(Find::Symbol(Names::parse(query)?)));
        }
        return Ok(Classified::Search(Find::Guess(Guess::Word(query))));
    }

    // 7. Multi-word — could be concept phrase ("cli mode", "search flow")
    if query.contains(' ') && query.split_whitespace().count() <= 4 {
        let words: Vec<&str> = query.split_whitespace().collect();
        let all_simple = words.iter().all(|w| {
            !w.is_empty()
                && w.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        });
        if all_simple {
            return Ok(Classified::Search(Find::Guess(Guess::Phrase(query))));
        }
    }

    // 8. A list of symbol names. Text, a regex (/foo,bar/) or a glob
    //    (*.{rs,ts}) may hold a comma too, so every part must be a name. A
    //    list of one distinct name is that name's query.
    if lists_names(query) {
        let names = Names::parse(query)?;
        return match names[..] {
            [name] => classify(name, scope),
            _ => Ok(Classified::Search(Find::Symbol(names))),
        };
    }

    // 9. Everything else
    Ok(Classified::Search(Find::Text(query)))
}

/// What a query of a declared `kind` looks for: itself, whatever its shape,
/// except that a regex may stand between slashes, as it does without a kind.
/// A name cannot, so a search for one refuses it.
pub(crate) fn declared(query: &str, kind: Kind) -> Result<Find<'_>, Error> {
    match (kind, slashed_regex(query)) {
        (_, Ok(None)) | (Kind::Content, _) => kind.find(query),
        (Kind::Regex, Ok(Some(pattern))) => Ok(Find::Regex(pattern)),
        (Kind::Regex, Err(unknown_flag)) => Err(unknown_flag),
        (Kind::Symbol | Kind::Callers, _) => Err(Error::InvalidQuery {
            query: query.to_owned(),
            reason: QueryFault::PatternForName,
        }),
    }
}

/// The regex `query` writes as `/pattern/` or `/pattern/flags`, its flags as
/// an inline group. A flag that does not exist is refused where the query is
/// no path by its shape: it ends in one letter, or in several that other
/// tools take as flags after a pattern with a metacharacter (`/a|b/gi`), and
/// no bare slash stands inside the pattern.
fn slashed_regex(query: &str) -> Result<Option<Cow<'_, str>>, Error> {
    const FLAGS: &str = "imsxU";
    const FLAGS_ELSEWHERE: &str = "dguvy";
    let written = query.strip_prefix('/').and_then(|q| q.rsplit_once('/'));
    let Some((pattern, flags)) = written.filter(|(pattern, _)| !pattern.is_empty()) else {
        return Ok(None);
    };
    if flags.is_empty() {
        return Ok(Some(pattern.into()));
    }
    let Some(unknown) = flags.chars().find(|&flag| !FLAGS.contains(flag)) else {
        return Ok(Some(format!("(?{flags}){pattern}").into()));
    };
    let one_letter = flags.len() == 1 && unknown.is_ascii_alphabetic();
    let from_elsewhere = has_regex_metachar(pattern)
        && flags
            .chars()
            .all(|flag| FLAGS.contains(flag) || FLAGS_ELSEWHERE.contains(flag));
    if (one_letter || from_elsewhere) && !pattern.replace(r"\/", "").contains('/') {
        return Err(Error::InvalidQuery {
            query: query.to_owned(),
            reason: QueryFault::UnknownFlag {
                unknown,
                known: FLAGS,
            },
        });
    }
    Ok(None)
}

/// Does this single-token query look like an exact symbol name?
///
/// Heuristics (all generic, no domain knowledge):
/// - `PascalCase` (starts uppercase): `SearchResult`, `MapModel`, `AuthService`
/// - Contains `::` or `.`: `std::path`, `Auth.validate`
/// - `snake_case` with underscore: `handle_auth`, `is_test_file`
/// - Has mixed case after first char: `handleAuth`, `getElementById`
/// - Starts with `$` or `@`: `$ref`, `@decorator`
fn looks_like_exact_symbol(query: &str) -> bool {
    let bytes = query.as_bytes();
    if bytes.is_empty() {
        return false;
    }

    // Starts uppercase → PascalCase type/class name
    if bytes[0].is_ascii_uppercase() {
        return true;
    }

    // Contains :: or . → qualified symbol
    if query.contains("::") || query.contains('.') {
        return true;
    }

    // Contains underscore → snake_case identifier
    if query.contains('_') {
        return true;
    }

    // Contains hyphen → kebab-case identifier (component names, npm packages)
    if query.contains('-') {
        return true;
    }

    // Starts with $ or @ → special symbol
    if bytes[0] == b'$' || bytes[0] == b'@' {
        return true;
    }

    // camelCase: starts lowercase but has uppercase later → likely function/method name
    if bytes[0].is_ascii_lowercase() && bytes[1..].iter().any(u8::is_ascii_uppercase) {
        return true;
    }

    // Short all-lowercase without any symbol markers → concept, not symbol
    // e.g. "thinking", "alias", "cli", "mode", "config"
    false
}

/// Does this query look like a filename? Has an extension, or matches known extensionless names.
fn looks_like_filename(query: &str) -> bool {
    if query.contains(' ') || query.contains('/') {
        return false;
    }
    // Has a dot followed by an extension (not just a dotfile)
    if let Some(dot_pos) = query.rfind('.')
        && dot_pos > 0
        && dot_pos < query.len() - 1
    {
        return true;
    }
    is_file_name(query)
}

/// Is this a file's name: one of a type tilth knows, or one many projects
/// have? Other characters make it text (`f(a.go)`) or a list (`a.go,b.go`).
fn is_file_name(query: &str) -> bool {
    let in_a_name = |b: u8| b.is_ascii_alphanumeric() || b"._-".contains(&b) || !b.is_ascii();
    let known = !matches!(detect_file_type(Path::new(query)), FileType::Other)
        || matches!(
            query,
            "README"
                | "LICENSE"
                | "Procfile"
                | "Justfile"
                | "Taskfile"
                | "CHANGELOG"
                | "CONTRIBUTING"
                | "AUTHORS"
                | "CODEOWNERS"
        );
    known && query.bytes().all(in_a_name)
}

/// Does the pattern contain regex metacharacters?
/// Used to distinguish `/pattern/` regex from `/path/` paths.
fn has_regex_metachar(s: &str) -> bool {
    s.bytes().any(|b| {
        matches!(
            b,
            b'(' | b')'
                | b'['
                | b']'
                | b'{'
                | b'}'
                | b'*'
                | b'+'
                | b'?'
                | b'|'
                | b'\\'
                | b'^'
                | b'$'
        )
    })
}

/// Does a query that carries glob characters use syntax that only a regex
/// has? Each signal is something a file glob never needs:
///
/// - `|` alternation, `^` at the start or `$` at the end;
/// - `.*` or `.?` with name characters on both sides (`Searcher.*Builder`).
///   `Cargo.*`, `*.test.*`, `.*rc` and `foo.*.bak` are file globs, because
///   there the dot starts an extension or a dotfile;
/// - a `+` after `.`, `]` or `)`;
/// - a `{n}`, `{n,}` or `{n,m}` repeat count after `]` or `)`, or after a
///   `.` that follows a name character (`name.{3,5}`). After `*.` it is a
///   brace list of extensions: `man/*.{1,8}` is a glob;
/// - a backslash escape (`\w`, `\(`, `\.`), except on Windows, where a
///   backslash separates path components. In a path (`app/\[slug\]/*.tsx`)
///   an escaped glob character names a directory or file with that
///   character in it, so it is a glob escape there.
///
/// Parentheses alone do not count: `app/(auth)/*.tsx` is a route-group glob.
fn is_regex_shaped(query: &str) -> bool {
    let b = query.as_bytes();
    let name_char = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let glob_char = |c: u8| matches!(c, b'*' | b'?' | b'[' | b']' | b'{' | b'}');
    // Path components joined by `/`, none of them empty (`https\?://` is not).
    let path = b.contains(&b'/') && !query.contains("//");
    if b.contains(&b'|') || b.first() == Some(&b'^') || b.last() == Some(&b'$') {
        return true;
    }
    let mut i = 0;
    while i < b.len() {
        let prev = i.checked_sub(1).map(|j| b[j]);
        let next = b.get(i + 1).copied();
        match b[i] {
            b'.' if matches!(next, Some(b'*' | b'?'))
                && prev.is_some_and(name_char)
                && b.get(i + 2).copied().is_some_and(name_char) =>
            {
                return true;
            }
            b'+' if matches!(prev, Some(b'.' | b']' | b')')) => return true,
            b'{' if is_repeat_count(&b[i + 1..]) => {
                let after_dot =
                    prev == Some(b'.') && i.checked_sub(2).map(|j| b[j]).is_some_and(name_char);
                if after_dot || matches!(prev, Some(b']' | b')')) {
                    return true;
                }
            }
            b'\\' if !cfg!(windows) && path && next.is_some_and(glob_char) => {
                i += 2;
                continue;
            }
            b'\\' if !cfg!(windows) && next.is_some_and(|c| c.is_ascii_graphic()) => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

/// `rest` starts right after a `{`: is it `n}`, `n,}` or `n,m}`, a regex
/// repeat count?
fn is_repeat_count(rest: &[u8]) -> bool {
    let Some(close) = rest.iter().position(|&c| c == b'}') else {
        return false;
    };
    let mut parts = rest[..close].split(|&c| c == b',');
    let min = parts.next().unwrap_or_default();
    let max = parts.next().unwrap_or_default();
    !min.is_empty()
        && min.iter().all(u8::is_ascii_digit)
        && max.iter().all(u8::is_ascii_digit)
        && parts.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regex_patterns() {
        let scope = PathBuf::from(".");
        assert!(matches!(
            classify("/render(Call|Result)/", &scope),
            Ok(Classified::Search(Find::Regex(_)))
        ));
        assert!(matches!(
            classify("/renderC[a-z]+/", &scope),
            Ok(Classified::Search(Find::Regex(_)))
        ));
        assert!(matches!(
            classify("/renderC[a-z]{3}/", &scope),
            Ok(Classified::Search(Find::Regex(_)))
        ));
        assert!(matches!(
            classify("/renderC.*/", &scope),
            Ok(Classified::Search(Find::Regex(_)))
        ));
        // Single slash or empty pattern should not be regex
        assert!(!matches!(
            classify("//", &scope),
            Ok(Classified::Search(Find::Regex(_)))
        ));
        // Inner slashes = path, not regex
        assert!(!matches!(
            classify("/src/lib.rs/", &scope),
            Ok(Classified::Search(Find::Regex(_)))
        ));
        assert!(!matches!(
            classify("/src/", &scope),
            Ok(Classified::Search(Find::Regex(_)))
        ));
    }

    #[test]
    fn a_file_name_that_names_no_file_is_a_guess_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        for query in ["nosuch.go", "404.md", ".env", "Makefile", "README"] {
            assert!(
                matches!(
                    classify(query, dir.path()),
                    Ok(Classified::Search(Find::Guess(Guess::File(_))))
                ),
                "{query}"
            );
        }
        for query in ["Auth.validate", "a.go,b.go", "f(a.go)", "1.5", "nosuch"] {
            assert!(
                !matches!(
                    classify(query, dir.path()),
                    Ok(Classified::Search(Find::Guess(Guess::File(_))))
                ),
                "{query}"
            );
        }
    }

    #[test]
    fn a_file_named_without_an_ending_is_read_where_there_is_one() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["README", "Makefile", "rakefile", "Podfile", ".bashrc"] {
            assert!(
                !matches!(classify(name, dir.path()), Ok(Classified::Read(_))),
                "{name}"
            );
            std::fs::write(dir.path().join(name), "").unwrap();
            assert!(
                matches!(classify(name, dir.path()), Ok(Classified::Read(_))),
                "{name}"
            );
        }
    }

    /// `/pattern/flags` is a regex with inline flags. `/week/i` used to fall
    /// through to a path lookup and dead-end as "not found".
    #[test]
    fn regex_with_trailing_flags() {
        let scope = PathBuf::from(".");
        assert!(matches!(
            classify("/week/i", &scope),
            Ok(Classified::Search(Find::Regex(p))) if p == "(?i)week"
        ));
        assert!(matches!(
            classify("/a.b/im", &scope),
            Ok(Classified::Search(Find::Regex(p))) if p == "(?im)a.b"
        ));
        for query in ["/week/z", "/a.*b/g", "/(a|b)/gi", "/user id/g", r"/a\/b/g"] {
            assert!(
                matches!(
                    classify(query, &scope),
                    Err(Error::InvalidQuery {
                        reason: QueryFault::UnknownFlag { .. },
                        ..
                    })
                ),
                "{query}"
            );
        }
    }

    #[test]
    fn a_path_or_a_text_that_ends_like_a_regex_with_flags_is_none() {
        let scope = PathBuf::from(".");
        for query in [
            "/nowhere/bin",
            "/nowhere/ui",
            "/nowhere/app/q",
            "/nowhere/(auth)/page",
            "/nowhere/1",
            "// n/a",
            "/* a */ b/c",
        ] {
            assert!(
                matches!(
                    classify(query, &scope),
                    Ok(Classified::Glob(_)
                        | Classified::Search(Find::Text(_) | Find::Guess(Guess::Path(_))))
                ),
                "{query}"
            );
        }
        // An existing path whose last component looks like a flag, known or not.
        let tmp = tempfile::tempdir().unwrap();
        for name in ["i", "q"] {
            std::fs::create_dir(tmp.path().join(name)).unwrap();
            let existing = format!("{}/{name}", tmp.path().to_str().unwrap());
            assert!(
                matches!(classify(&existing, &scope), Ok(Classified::Read(_))),
                "{name}"
            );
        }
    }

    /// A slash-wrapped phrase cannot be a path, since a path holds no space,
    /// so it is a regex even with no metacharacter.
    #[test]
    fn slash_wrapped_phrase_is_a_regex() {
        let scope = PathBuf::from(".");
        assert!(matches!(
            classify("/user id/", &scope),
            Ok(Classified::Search(Find::Regex(p))) if p == "user id"
        ));
    }

    #[test]
    fn glob_patterns() {
        let scope = PathBuf::from(".");
        assert!(matches!(
            classify("*.test.ts", &scope),
            Ok(Classified::Glob(_))
        ));
        assert!(matches!(
            classify("src/**/*.rs", &scope),
            Ok(Classified::Glob(_))
        ));
        assert!(matches!(
            classify("{a,b}.js", &scope),
            Ok(Classified::Glob(_))
        ));
    }

    /// A query with glob characters that no file name would carry is a
    /// regex. `Searcher.*Builder` used to list "0 files" while
    /// `/Searcher.*Builder/` found the matches.
    #[test]
    fn regex_shaped_queries_are_not_globs() {
        let scope = PathBuf::from(".");
        for query in [
            "Searcher.*Builder",
            "impl.*for",
            "foo.?bar",
            "[0-9]+",
            #[cfg(not(windows))]
            "handle[A-Z]\\w+",
            #[cfg(not(windows))]
            "Err\\(.*\\)",
            "get(User|Account)*",
            "^test_*",
            #[cfg(not(windows))]
            "log\\.[a-z]*",
            "fn.+main*",
            "[0-9]{3}*",
            "a.{2,4}b",
            "x.{3}",
            "x.{2,}",
            "name.{3,5}",
            "id.{0,40}",
            #[cfg(not(windows))]
            "\\[TODO\\]",
            #[cfg(not(windows))]
            "\\[[0-9]*\\]",
            #[cfg(not(windows))]
            "https\\?://.*",
            #[cfg(not(windows))]
            "\\*[a-z]*",
        ] {
            assert!(
                matches!(classify(query, &scope), Ok(Classified::Search(Find::Regex(ref p))) if p == query),
                "{query:?} should be a regex, got {:?}",
                classify(query, &scope)
            );
        }
    }

    /// File globs stay globs, including the shapes that share characters
    /// with regex: an extension wildcard after a dot, a dotfile prefix and
    /// route-group parentheses.
    #[test]
    fn file_globs_stay_globs() {
        let scope = PathBuf::from(".");
        for query in [
            "*.rs",
            "**/*.rs",
            "src/**/*.ts",
            "*.{rs,ts}",
            "*_test.go",
            "test_*.py",
            "Cargo.*",
            "*.test.*",
            "*.*",
            ".*rc",
            "src/.*rc",
            "foo.*.bak",
            "[Mm]akefile",
            "*.[ch]",
            "file?.txt",
            "app/(auth)/*.tsx",
            "include/c++/*",
            "TODO.*",
            "man/*.{1,8}",
            "*.{1,2}",
            "logs/*.{1,2}.gz",
            #[cfg(not(windows))]
            "app/\\[slug\\]/*.tsx",
        ] {
            assert!(
                matches!(classify(query, &scope), Ok(Classified::Glob(_))),
                "{query:?} should stay a glob, got {:?}",
                classify(query, &scope)
            );
        }
    }

    #[test]
    fn identifiers() {
        let scope = PathBuf::from(".");
        assert!(matches!(
            classify("handleAuth", &scope),
            Ok(Classified::Search(Find::Symbol(_)))
        ));
        assert!(matches!(
            classify("handle_auth", &scope),
            Ok(Classified::Search(Find::Symbol(_)))
        ));
        assert!(matches!(
            classify("my-component", &scope),
            Ok(Classified::Search(Find::Symbol(_)))
        ));
        assert!(matches!(
            classify("AuthService.validate", &scope),
            Ok(Classified::Search(Find::Symbol(_)))
        ));
        assert!(matches!(
            classify("$ref", &scope),
            Ok(Classified::Search(Find::Symbol(_)))
        ));
        assert!(matches!(
            classify("@types", &scope),
            Ok(Classified::Search(Find::Symbol(_)))
        ));
    }

    #[test]
    fn content_queries() {
        let scope = PathBuf::from(".");
        assert!(matches!(
            classify("404", &scope),
            Ok(Classified::Search(Find::Text(_)))
        ));
        assert!(matches!(
            classify("TODO: fix this", &scope),
            Ok(Classified::Search(Find::Text(_)))
        ));
        assert!(matches!(
            classify("import { X }", &scope),
            Ok(Classified::Search(Find::Text(_)))
        ));
    }

    #[test]
    fn concept_queries() {
        let scope = PathBuf::from(".");
        // Single lowercase words → concept, not symbol
        assert!(matches!(
            classify("thinking", &scope),
            Ok(Classified::Search(Find::Guess(Guess::Word(_))))
        ));
        assert!(matches!(
            classify("alias", &scope),
            Ok(Classified::Search(Find::Guess(Guess::Word(_))))
        ));
        assert!(matches!(
            classify("cli", &scope),
            Ok(Classified::Search(Find::Guess(Guess::Word(_))))
        ));
        assert!(matches!(
            classify("mode", &scope),
            Ok(Classified::Search(Find::Guess(Guess::Word(_))))
        ));
        assert!(matches!(
            classify("config", &scope),
            Ok(Classified::Search(Find::Guess(Guess::Word(_))))
        ));
        assert!(matches!(
            classify("server", &scope),
            Ok(Classified::Search(Find::Guess(Guess::Word(_))))
        ));
        // Multi-word phrases → concept
        assert!(matches!(
            classify("cli mode", &scope),
            Ok(Classified::Search(Find::Guess(Guess::Phrase(_))))
        ));
        assert!(matches!(
            classify("search flow", &scope),
            Ok(Classified::Search(Find::Guess(Guess::Phrase(_))))
        ));
        assert!(matches!(
            classify("model mapping", &scope),
            Ok(Classified::Search(Find::Guess(Guess::Phrase(_))))
        ));
    }

    #[test]
    fn symbol_not_concept() {
        let scope = PathBuf::from(".");
        // PascalCase → symbol
        assert!(matches!(
            classify("SearchResult", &scope),
            Ok(Classified::Search(Find::Symbol(_)))
        ));
        assert!(matches!(
            classify("MapModel", &scope),
            Ok(Classified::Search(Find::Symbol(_)))
        ));
        // camelCase → symbol
        assert!(matches!(
            classify("handleAuth", &scope),
            Ok(Classified::Search(Find::Symbol(_)))
        ));
        assert!(matches!(
            classify("thinkingBudget", &scope),
            Ok(Classified::Search(Find::Symbol(_)))
        ));
        // snake_case → symbol
        assert!(matches!(
            classify("is_test_file", &scope),
            Ok(Classified::Search(Find::Symbol(_)))
        ));
        assert!(matches!(
            classify("handle_auth", &scope),
            Ok(Classified::Search(Find::Symbol(_)))
        ));
        // dotted → symbol
        assert!(matches!(
            classify("Auth.validate", &scope),
            Ok(Classified::Search(Find::Symbol(_)))
        ));
    }

    #[test]
    fn double_colon_paths_are_symbols() {
        // `Type::method` is the qualified name grok documents; search takes it
        // as a symbol too, with `Type.method`.
        let scope = PathBuf::from(".");
        for query in ["B::run", "std::path::Path", "a::b.c", "Vec::new"] {
            assert!(
                matches!(classify(query, &scope), Ok(Classified::Search(Find::Symbol(ref q))) if q[..] == [query]),
                "{query}"
            );
        }
        // A lone colon or an empty segment is not a path.
        for query in ["TODO:", "a:b", "::run", "B::", "a::::b"] {
            assert!(
                !matches!(
                    classify(query, &scope),
                    Ok(Classified::Search(Find::Symbol(_)))
                ),
                "{query}"
            );
        }
    }
}

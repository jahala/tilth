//! What a query's text looks like: a name, a list of names, or a pattern.

use super::Names;

/// Whether `query` is two or more symbol names with commas between them.
pub(crate) fn lists_names(query: &str) -> bool {
    Names::split(query).nth(1).is_some() && Names::split(query).all(is_symbol_name)
}

/// An identifier, or a `::` path of identifiers (`B::run`). Every segment
/// must be a non-empty identifier, so `TODO:` and `a::::b` are not names.
pub(crate) fn is_symbol_name(s: &str) -> bool {
    if s.contains("::") {
        s.split("::").all(is_identifier)
    } else {
        is_identifier(s)
    }
}

/// Identifier check without regex: first byte is [a-zA-Z_$@],
/// rest are [a-zA-Z0-9_$\.\-]. Tight loop over bytes.
fn is_identifier(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let first_valid = matches!(
        bytes[0],
        b'a'..=b'z' | b'A'..=b'Z' | b'_' | b'$' | b'@'
    );
    first_valid
        && bytes[1..].iter().all(|&b| {
            matches!(
                b,
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'$' | b'.' | b'-'
            )
        })
}

/// Does a query read as literal text hold a sign of a regex? Each is one that
/// text cut from code seldom holds:
///
/// - `^` at the start or `$` at the end;
/// - `.*` or `.+`;
/// - a backslash before `b`, `d`, `s` or `w`, or before a character it makes
///   literal (`\(`, `\.`);
/// - a `|` that joins what stands on both sides (`Abort()|Next()`). One beside
///   a space, another `|` or the bracket of a closure is an operator.
pub(crate) fn has_pattern_sign(query: &str) -> bool {
    let b = query.as_bytes();
    b.len() > 1 && (b.starts_with(b"^") || b.ends_with(b"$"))
        || b.windows(2).any(|pair| match pair {
            [b'.', b'*' | b'+'] => true,
            [b'\\', c] => br"bdsw.()[]{}|*+?".contains(c),
            _ => false,
        })
        || b.windows(3)
            .any(|w| w[1] == b'|' && !b" \t|({".contains(&w[0]) && !b" \t|)=>".contains(&w[2]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_identifier_checks() {
        assert!(is_identifier("handleAuth"));
        assert!(is_identifier("_private"));
        assert!(is_identifier("$ref"));
        assert!(is_identifier("@decorator"));
        assert!(is_identifier("my-component"));
        assert!(is_identifier("Auth.validate"));
        assert!(!is_identifier(""));
        assert!(!is_identifier("has space"));
        assert!(!is_identifier("123start"));
    }

    #[test]
    fn a_pattern_sign_is_syntax_that_code_seldom_holds() {
        for query in [
            "^use ",
            "return;$",
            "fn .*answer",
            "fn .+answer",
            r"\bfoo",
            r"handle\w+",
            r"router\.get",
            r"foo\(",
            "a|b",
            "Abort()|Next()",
            "TODO:|FIXME:",
        ] {
            assert!(has_pattern_sign(query), "{query}");
        }
        for query in [
            "",
            "^",
            "$",
            "a ^ b",
            "$this->run",
            "string | null",
            "a || b",
            "a||b",
            "x |= y",
            "x|>run",
            ".map(|x| x.id)",
            "each { |x| x.id }",
            "each {|x| x.id }",
            r"line\n",
            r"C:\Temp",
            "foo(bar)[0]?",
        ] {
            assert!(!has_pattern_sign(query), "{query}");
        }
    }
}

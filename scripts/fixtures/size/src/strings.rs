//! Literals that hold braces, quotes and attributes.

pub const BRACE: &str = "a } and a { in a string, and an escaped \" quote";

pub const RAW: &str = r##"
#[cfg(test)]
mod hidden {
"# is not the end
"##;

pub const BYTES: &[u8] = b"}";

pub fn open_brace() -> char {
    '{'
}

pub fn escaped() -> char {
    '\''
}

pub fn longest<'a>(a: &'a str, b: &'a str) -> &'a str {
    if a.len() >= b.len() { a } else { b }
}

/* outer /* nested } */ still a comment { */

#[cfg(test)]
mod tests {
    #[test]
    fn brace() {
        assert_eq!(super::open_brace(), '{');
    }
}

pub fn after_tests() -> u8 {
    b'}'
}

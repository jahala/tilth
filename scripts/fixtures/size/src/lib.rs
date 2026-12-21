//! Fixture crate root: production code around test code.

#[cfg(test)]
mod declared;
#[cfg(test)]
#[path = "elsewhere/named.rs"]
mod renamed;
mod inner;
mod strings;

/// Production, after the test module declarations.
pub fn first() -> u32 {
    1
}

/// Doc comment of a test-only function.
#[cfg(test)]
fn only_in_tests() -> u32 {
    first()
}

#[cfg(test)]
mod tests {
    use super::*;

    /* a block comment holding a brace { */
    #[test]
    fn first_is_one() {
        assert_eq!(first(), 1);
    }
}

#[cfg(not(test))]
pub fn not_in_tests() {}

#[cfg(all(test, unix))]
const UNIX_TEST: u32 = 2;

#[cfg(any(test, feature = "on_by_default"))]
pub const DEFAULT_FEATURE: u32 = 3;

#[cfg(any(test, feature = "opt_in"))]
pub const OPT_IN: u32 = 4;

#[cfg_attr(test, derive(Debug))]
pub struct Shown {
    pub value: u32,
    #[cfg(test)]
    pub probe: std::collections::BTreeMap<u32, u32>,
}

pub fn last() -> u32 {
    2
}

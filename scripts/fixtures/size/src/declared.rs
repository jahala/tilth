//! Declared by a test-only `mod declared;`, so every line is test.

mod helper;

pub fn uses_helper() -> u32 {
    helper::value()
}

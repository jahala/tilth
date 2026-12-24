//! Test structure as data: the `describe`/`context`/`it`/`test`/`specify`
//! calls and Bats cases, in source order with their nesting.

use crate::lang::table::spec;
use crate::parsed::Parsed;
use crate::types::TestEntry;

/// Walk `parsed` for `describe`/`context`/`it`/`test`/`specify` calls and
/// return them as data, in pre-order, each with its nesting depth. A file
/// with no such calls or Bats cases yields an empty vector. Cases derived
/// from naming conventions (`test_*`, `#[test]`, `Test*`) are not part of
/// this walk; read the outline for those.
#[must_use]
pub fn test_entries(parsed: &Parsed) -> Vec<TestEntry> {
    (spec(parsed.lang()).tests.entries)(parsed.root(), parsed.text())
}

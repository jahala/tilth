//! Whether a file shows whole or as its outline, by what each would cost.

use crate::types::estimate_tokens;

/// The most tokens a file shows whole in, where a read lets its size decide.
pub(super) const TOKEN_THRESHOLD: u64 = 6_000;

/// Whether a file of `bytes` is over [`TOKEN_THRESHOLD`].
pub(super) fn is_large(bytes: u64) -> bool {
    estimate_tokens(bytes) > TOKEN_THRESHOLD
}

/// Minimum compression ratio required to prefer the outline over full content.
/// If `outline_tokens >= full_tokens * OUTLINE_MIN_COMPRESSION / 100`, the
/// outline saves too few tokens to be worth the information loss, so the full
/// file is returned instead. Integer arithmetic: 80 means 80%.
const OUTLINE_MIN_COMPRESSION: u64 = 80;

/// Whether `outline` is meaningfully smaller than the `tokens` of the
/// full file. If not, the full file is the better view: the same token cost
/// with less information is strictly worse and forces a second read.
pub(super) fn outline_saves_enough(outline: &str, tokens: u64) -> bool {
    estimate_tokens(outline.len() as u64) < tokens * OUTLINE_MIN_COMPRESSION / 100
}

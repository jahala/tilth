//! Which text a cached thing was made from: the one rule by which a cache
//! says that what it holds still answers for a file. A file's modification
//! time does not say it. A copy that keeps times and an unpacked archive
//! change what a file holds and set the time back.

use std::hash::{BuildHasher, RandomState};

/// A text's length and 64-bit hash, which stand for the text.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Fingerprint {
    pub(crate) len: usize,
    hash: u64,
}

/// Takes the fingerprints of one cache. The keys of its hash are drawn
/// afresh, so no text can be made to match another's.
#[derive(Default)]
pub(crate) struct Fingerprints(RandomState);

impl Fingerprints {
    pub(crate) fn of(&self, text: &str) -> Fingerprint {
        Fingerprint {
            len: text.len(),
            hash: self.0.hash_one(text),
        }
    }
}

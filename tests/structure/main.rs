//! What each part of the two crates may name, held on their production code.

#![expect(
    clippy::disallowed_methods,
    reason = "by design: tests read the files they check directly"
)]

mod documents;
mod heads;
mod languages;
mod layers;
mod lines;
mod program;
mod source;

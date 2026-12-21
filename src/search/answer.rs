//! A search's answer as data: what `enrich` read from the disk for the hits
//! a search found, which `print` writes without reading anything.

/// The source lines a hit shows, between the fence's opening and closing
/// lines. `range` is what the opening line names.
pub(super) struct Fence {
    pub range: (u32, u32),
    pub lines: Vec<FenceLine>,
}

/// One line inside a fence.
pub(super) enum FenceLine {
    /// A source line and its number.
    Code(u32, String),
    /// A run of more than three lines left out as noise.
    Gap(u32),
}

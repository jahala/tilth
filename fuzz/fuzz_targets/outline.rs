#![no_main]
//! Fuzz `outline` rendering across every supported language and data format.
//!
//! Iterates each input through every `Lang`, as source and as a test file,
//! whose outline is its suites and cases. The render path
//! exercises tree-sitter parsing, AST traversal, signature extraction,
//! and the formatter — i.e. tilth's primary input surface ("any file on
//! disk in any language").
//!
//! Findings expected: tree-sitter wrapper edge cases (multi-byte UTF-8
//! boundaries, oversized nodes, deeply nested children), formatter
//! panics on unusual symbol names, off-by-ones in the `max_lines` budget.

use libfuzzer_sys::fuzz_target;
use tilth::__fuzz::{DataFormat, Lang, data_outline, outline, test_outline};

fuzz_target!(|data: &[u8]| {
    let Ok(content) = std::str::from_utf8(data) else {
        return;
    };
    for &lang in Lang::ALL {
        let _ = outline(content, lang, 1000);
        let _ = test_outline(content, lang, 1000);
    }
    for format in [DataFormat::Json, DataFormat::Yaml, DataFormat::Toml] {
        let _ = data_outline(content, format);
    }
});

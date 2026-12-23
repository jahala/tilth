//! A failure keeps its cause as a type until a door prints it.
//!
//! A function that fails with text has thrown the cause away: its caller can
//! no longer tell a missing file from a mistyped option. This test parses
//! every Rust file of both crates and fails on a `Result` whose error is
//! text, or a boxed `dyn Error`, outside the [`DOORS`]. `syn` sees types as
//! they are written, so a closure whose `Result` is inferred is not checked,
//! nor is code inside a macro's input.

#![expect(
    clippy::disallowed_methods,
    reason = "by design: tests read the files they check directly"
)]

mod source;

use std::path::{Path, PathBuf};

use syn::visit::Visit;
use syn::{GenericArgument, PathArguments, Type};

/// The source of both crates, relative to the manifest directory.
const SOURCES: &[&str] = &["src", "crates/tilth-core/src"];

/// Where a failure is already words for its reader: the MCP tools, the entries
/// of a write batch, and what the fuzz targets call.
const DOORS: &[&str] = &["src/mcp", "src/write", "src/lib.rs"];

/// How often a file names a `Result` with an untyped error.
#[derive(Default)]
struct Untyped {
    count: usize,
}

impl Visit<'_> for Untyped {
    fn visit_path_segment(&mut self, segment: &syn::PathSegment) {
        if segment.ident == "Result" && type_arguments(segment).nth(1).is_some_and(is_untyped) {
            self.count += 1;
        }
        syn::visit::visit_path_segment(self, segment);
    }
}

/// `A` and `B` of `Name<A, B>`.
fn type_arguments(segment: &syn::PathSegment) -> impl Iterator<Item = &Type> {
    let arguments = match &segment.arguments {
        PathArguments::AngleBracketed(given) => Some(&given.args),
        _ => None,
    };
    arguments
        .into_iter()
        .flatten()
        .filter_map(|argument| match argument {
            GenericArgument::Type(argument) => Some(argument),
            _ => None,
        })
}

/// Text or a `dyn Error`, also behind a pointer or in a `Box` or a `Cow`.
fn is_untyped(error: &Type) -> bool {
    match error {
        Type::Reference(to) => is_untyped(&to.elem),
        Type::TraitObject(_) => true,
        Type::Path(named) => named.path.segments.last().is_some_and(|last| {
            last.ident == "String" || last.ident == "str" || type_arguments(last).any(is_untyped)
        }),
        _ => false,
    }
}

fn untyped_in(text: &str) -> syn::Result<usize> {
    let mut untyped = Untyped::default();
    untyped.visit_file(&syn::parse_file(text)?);
    Ok(untyped.count)
}

#[test]
fn only_a_door_fails_with_text() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files: Vec<PathBuf> = Vec::new();
    for dir in SOURCES {
        source::rust_files(&root.join(dir), &mut files).expect("list the source files");
    }

    let mut at_doors = 0;
    let mut wrong = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file).expect("read a source file");
        let count = untyped_in(&text).unwrap_or_else(|e| panic!("parse {}: {e}", file.display()));
        let file = file.strip_prefix(root).expect("a file of this checkout");
        if DOORS.iter().any(|door| file.starts_with(door)) {
            at_doors += count;
        } else if count > 0 {
            wrong.push(format!("{}: {count}", file.display()));
        }
    }

    assert!(
        at_doors > 0,
        "no door fails with text: the scan read the wrong files"
    );
    assert!(
        wrong.is_empty(),
        "these files name a `Result` that fails with text, this many times each. Give the \
         cause a variant of the error beside the code, and let a door print it:\n{}",
        wrong.join("\n")
    );
}

#[test]
fn text_is_an_untyped_error_however_it_is_written() {
    for error in [
        "String",
        "std::string::String",
        "&'static str",
        "Box<str>",
        "Cow<'static, str>",
        "Box<dyn std::error::Error + Send>",
    ] {
        for code in [
            format!("fn f() -> Result<(), {error}> {{ g() }}"),
            format!("struct S {{ op: std::result::Result<u8, {error}> }}"),
            format!("fn f() {{ let r: Vec<Result<u8, {error}>> = g(); }}"),
        ] {
            assert_eq!(untyped_in(&code).ok(), Some(1), "{code}");
        }
    }
    for code in [
        "fn f() -> Result<String, ScopeError> { g() }",
        "fn f() -> io::Result<String> { g() }",
        "fn f() -> Option<String> { g() }",
        "fn f() -> Result<Result<String, Unread>, DiffError> { g() }",
    ] {
        assert_eq!(untyped_in(code).ok(), Some(0), "{code}");
    }
}

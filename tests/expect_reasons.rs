//! Every lint exception has a design reason.
//!
//! An exception is an `#[expect(lint, reason = "...")]` whose reason starts
//! with `by design: `. None waits for later work: code that breaks a lint for
//! no such reason is fixed. This test parses every Rust file of both crates
//! and fails on any other reason. It reads `#[expect]` and
//! `#[cfg_attr(..., expect(...))]` alike. `syn` sees a macro's body only as
//! tokens, so an attribute written inside a `macro_rules!` body, or in any
//! other macro's input, is not checked.

#![expect(
    clippy::disallowed_methods,
    reason = "by design: tests read the files they check directly"
)]

mod source;

use std::path::Path;

use syn::visit::Visit;

/// Both packages, relative to this one's manifest directory.
const PACKAGES: &[&str] = &[".", "crates/tilth-core"];

/// The directories Cargo builds a package's targets from.
const TARGET_DIRS: &[&str] = &["src", "tests", "benches", "examples"];

const BY_DESIGN: &str = "by design: ";

/// The reason of every `#[expect]` in a file, `None` where it has none or
/// the attribute does not parse.
#[derive(Default)]
struct Expects {
    reasons: Vec<Option<String>>,
}

impl Expects {
    /// Record the reason of `meta` if it is an `expect`, and of every
    /// `expect` that a `cfg_attr` around it would apply.
    fn collect(&mut self, meta: &syn::Meta) {
        if meta.path().is_ident("expect") {
            let reason = meta.require_list().ok().and_then(|list| {
                let mut reason = None;
                let parsed = list.parse_nested_meta(|meta| {
                    if meta.path.is_ident("reason") {
                        reason = Some(meta.value()?.parse::<syn::LitStr>()?.value());
                    }
                    Ok(())
                });
                parsed.ok().and(reason)
            });
            self.reasons.push(reason);
        } else if meta.path().is_ident("cfg_attr") {
            // `cfg_attr(condition, attr, ...)`: everything after the
            // condition is an attribute, and may itself be a `cfg_attr`.
            let parsed = meta.require_list().and_then(|list| {
                list.parse_args_with(
                    syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
                )
            });
            match parsed {
                Ok(metas) => metas.iter().skip(1).for_each(|meta| self.collect(meta)),
                // Unreadable, so it may hide an `expect` without a reason.
                Err(_) => self.reasons.push(None),
            }
        }
    }
}

impl Visit<'_> for Expects {
    fn visit_attribute(&mut self, attr: &syn::Attribute) {
        self.collect(&attr.meta);
        syn::visit::visit_attribute(self, attr);
    }
}

fn is_by_design(reason: &str) -> bool {
    reason.starts_with(BY_DESIGN)
}

#[test]
fn every_expect_reason_is_by_design() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for package in PACKAGES {
        for dir in TARGET_DIRS {
            let dir = root.join(package).join(dir);
            if dir.is_dir() {
                source::rust_files(&dir, &mut files).expect("list the source files");
            }
        }
    }

    let mut checked = 0;
    let mut wrong = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file).expect("read a source file");
        let ast =
            syn::parse_file(&text).unwrap_or_else(|e| panic!("parse {}: {e}", file.display()));
        let mut expects = Expects::default();
        expects.visit_file(&ast);
        let shown = file.strip_prefix(root).unwrap_or(file).display();
        for reason in expects.reasons {
            checked += 1;
            match reason {
                Some(reason) if is_by_design(&reason) => {}
                Some(reason) => wrong.push(format!("{shown}: {reason:?}")),
                None => wrong.push(format!("{shown}: an #[expect] with no readable reason")),
            }
        }
    }

    assert!(
        checked > 0,
        "no #[expect] found: the scan read the wrong files"
    );
    assert!(
        wrong.is_empty(),
        "an exception's reason starts with {BY_DESIGN:?}; code with no such reason \
         is fixed instead. These do not:\n{}",
        wrong.join("\n")
    );
}

#[test]
fn a_reason_that_names_an_issue_is_not_by_design() {
    assert!(is_by_design("by design: x"));
    for reason in ["split in #315", "(#315)", "see #12.", "#7", "no issue"] {
        assert!(!is_by_design(reason), "{reason:?} must not count");
    }
}

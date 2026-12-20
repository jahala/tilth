use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::budget::HOST_ANSWER_BYTES;
use crate::config::Config;
use crate::format::noun;
use crate::types::ViewMode;
use tilth_core::cache::OutlineCache;
use tilth_core::error::TilthError;
use tilth_core::lang::detect_file_type;
use tilth_core::lang::outline::get_outline_entries;
use tilth_core::shown;
use tilth_core::types::{FileType, OutlineEntry, OutlineKind};

use super::apply_budget;
use super::args::Args;

/// What a `tilth_read` call asks for, read from its arguments.
pub(super) struct Request<'a> {
    path: Option<&'a Path>,
    paths: Option<Vec<&'a str>>,
    section: Option<&'a str>,
    sections: Option<Vec<&'a str>>,
    full: bool,
    mode: Mode,
    budget: Option<u64>,
    root: Option<&'a Path>,
}

/// How a read shows a file.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Auto,
    Full,
    Signature,
    Stripped,
}

impl<'a> Request<'a> {
    pub(super) fn parse(args: &Args<'a>) -> Result<Self, String> {
        const MODES: [(&str, Mode); 4] = [
            ("auto", Mode::Auto),
            ("full", Mode::Full),
            ("signature", Mode::Signature),
            ("stripped", Mode::Stripped),
        ];
        Ok(Self {
            path: args.string("path")?.map(Path::new),
            paths: args.strings("paths")?,
            section: args.string("section")?,
            sections: args.strings("sections")?,
            full: args.boolean("full")?.unwrap_or(false),
            mode: args.one_of("mode", &MODES)?.unwrap_or(Mode::Auto),
            budget: args.whole_number("budget", 1)?,
            root: args.string("root")?.map(Path::new),
        })
    }
}

#[expect(clippy::too_many_lines, reason = "split by responsibility in #315")]
pub(in crate::mcp) fn tool_read(
    args: &Value,
    cache: &OutlineCache,
    edit_mode: bool,
    config: &Config,
) -> Result<String, String> {
    let request = Request::parse(&Args::new(args)?)?;
    let budget = request.budget;
    // The budget every read is fitted to. With no `budget` argument it is
    // the default cap the response gets anyway, so the outline is fitted
    // to it instead of being cut there mid-entry.
    let read_budget = budget.unwrap_or(crate::budget::DEFAULT_BUDGET);
    // A relative path without an absolute `root` is unresolvable (the server
    // cannot see the caller's shell cwd) — propagate that refusal at each
    // path-resolution site.
    let root = request.root;
    let mode = request.mode;
    // Precedence when full:true is combined with a reshaping mode: signature and
    // stripped win over full. The dispatch below checks force_signature/force_stripped
    // before falling back to force_full, so `full:true` + `mode:signature` yields a
    // signature view, not a full dump. Pinned by tool_read_signature_beats_full_flag.
    let force_full = request.full || mode == Mode::Full;
    let full_cap = force_full.then_some(config.full_size_cap);
    let force_signature = mode == Mode::Signature;
    let force_stripped = mode == Mode::Stripped;
    let section = request.section;
    let sections = request.sections;

    // Multi-file batch read (capped at 20 to bound I/O)
    if let Some(paths) = request.paths {
        if paths.len() > 20 {
            return Err(format!(
                "batch read limited to 20 files (got {})",
                paths.len()
            ));
        }
        // `paths` names every file of a batch, so a `path` beside it would
        // be dropped, and the caller not told.
        if request.path.is_some() {
            return Err(
                "`path` cannot be combined with `paths`: put every file in `paths`.".to_string(),
            );
        }
        // A section names lines of one file; applied to each file of a batch
        // it is rarely what the caller means, and dropped it is a silent loss.
        let with = if section.is_some() {
            Some("section")
        } else {
            sections.as_ref().map(|_| "sections")
        };
        if let Some(name) = with {
            return Err(format!(
                "`paths` cannot be combined with `{name}`: a section names lines of one file. \
                 Read each file with its own `path` and `section`, or several ranges of one \
                 file with `path` and `sections`."
            ));
        }

        // The deadline is checked between files, so a single massive file can
        // still exceed it. The per-request timeout (handle_tool_call) catches
        // that case. A deadline beyond the range of Instant means no batch limit.
        let deadline = std::time::Instant::now().checked_add(config.batch_timeout);

        // Every file is read at its own size first. Only when the batch is
        // over the budget do the biggest files shrink, each to a fair share
        // (`fair_share`), so small files stay whole.
        let mut results = Vec::with_capacity(paths.len());
        // The files whose view a budget can shrink, by index in `results`.
        let mut fitted: Vec<(usize, PathBuf)> = Vec::new();
        for (i, path_str) in paths.iter().enumerate() {
            // Check deadline before each file
            if deadline.is_some_and(|end| std::time::Instant::now() > end) {
                results.push(format!(
                    "# batch read stopped — deadline exceeded after {i}/{} {}. \
                     Reduce batch size or set TILTH_BATCH_TIMEOUT=<seconds>.",
                    paths.len(),
                    noun(paths.len(), "file", "files")
                ));
                break;
            }

            let path = super::resolve_read_path(Path::new(path_str), root)?;
            let read = if force_signature {
                read_signature_file(&path, cache)
            } else if force_stripped {
                read_stripped_file(&path, cache)
            } else {
                let read = read_whole(
                    &path,
                    full_cap,
                    cache,
                    edit_mode,
                    read_budget,
                    HOST_ANSWER_BYTES,
                );
                if read.is_ok() {
                    fitted.push((results.len(), path.clone()));
                }
                read
            };
            results.push(match read {
                Ok(output) => output,
                Err(e) => format!("# {} — error: {}", shown::path(&path), e),
            });
        }
        // Each file's cost in the joined batch, its separator included.
        let cost = |view: &str| crate::types::estimate_tokens(view.len() as u64 + 2);
        let sizes: Vec<u64> = results.iter().map(|r| cost(r)).collect();
        if let Some(share) = fair_share(&sizes, read_budget) {
            for (i, path) in fitted {
                if sizes[i] > share {
                    if let Ok(view) = read_whole(
                        &path,
                        full_cap,
                        cache,
                        edit_mode,
                        // One token of the share is the separator's.
                        share.saturating_sub(1),
                        HOST_ANSWER_BYTES,
                    ) {
                        results[i] = view;
                    }
                }
            }
        }
        let combined = results.join("\n\n");
        return Ok(apply_budget(&combined, budget));
    }

    // Single file read
    let path = request
        .path
        .ok_or("missing required parameter: path (or use paths for batch read)")?;
    let path = super::resolve_read_path(path, root)?;

    if section.is_some() && sections.is_some() {
        return Err("provide either section (single) or sections (array), not both".into());
    }

    // signature/stripped reshape the whole file; a section selection has no
    // meaning there. Error rather than silently dropping the mode.
    if (force_signature || force_stripped) && (section.is_some() || sections.is_some()) {
        let mode = if force_signature {
            "signature"
        } else {
            "stripped"
        };
        return Err(format!(
            "mode={mode} cannot be combined with section/sections — \
             {mode} reshapes the whole file. Drop section/sections or pick mode=auto/full."
        ));
    }

    // Multi-section path: bypass smart view + related-file hints (those only
    // apply to whole-file reads).
    if let Some(ranges) = sections {
        if ranges.len() > 20 {
            return Err(format!(
                "sections limited to 20 per call (got {})",
                ranges.len()
            ));
        }
        return crate::read::read_ranges_with_budget(&path, &ranges, edit_mode, read_budget)
            .map_err(|e| e.to_string());
    }

    // The related-file hint for outlined code files (not section reads, not
    // batch). It is built first, so the read is fitted to the room it leaves
    // and the final cut never removes the note that says what a fit left out.
    let related_hint = if section.is_none() && crate::read::would_outline(&path) {
        let related = tilth_core::imports::resolve_related_units(&path, cache);
        crate::read::related_hint(
            related
                .iter()
                .map(|unit| crate::format::shown_unit(unit, unit.path())),
        )
    } else {
        String::new()
    };
    let file_budget =
        read_budget.saturating_sub(crate::types::estimate_tokens(related_hint.len() as u64));

    let mut output = if section.is_none() && force_signature {
        read_signature_file(&path, cache).map_err(|e| e.to_string())?
    } else if section.is_none() && force_stripped {
        read_stripped_file(&path, cache).map_err(|e| e.to_string())?
    } else if section.is_some() {
        crate::read::read_file(
            &path,
            section,
            full_cap,
            cache,
            edit_mode,
            Some(file_budget),
        )
        .map_err(|e| e.to_string())?
    } else {
        let room = HOST_ANSWER_BYTES.saturating_sub(related_hint.len());
        read_whole(&path, full_cap, cache, edit_mode, file_budget, room)
            .map_err(|e| e.to_string())?
    };
    output.push_str(&related_hint);

    Ok(apply_budget(&output, budget))
}

/// The whole-file read of `path` that `read_file` gives, fitted to `budget`,
/// except a `full` read (`full_cap` given) whose answer is over `room`
/// bytes: a host replaces an answer over [`HOST_ANSWER_BYTES`] with a saved
/// file, so it answers the outline and the pages to read instead.
fn read_whole(
    path: &Path,
    full_cap: Option<u64>,
    cache: &OutlineCache,
    edit_mode: bool,
    budget: u64,
    room: usize,
) -> Result<String, TilthError> {
    let view = crate::read::read_file(path, None, full_cap, cache, edit_mode, Some(budget))?;
    if full_cap.is_some() && view.len() > room {
        return crate::read::paged_view(path, cache, view.len(), HOST_ANSWER_BYTES, room);
    }
    Ok(view)
}

// `cache` is intentionally unwired on the tree-sitter path: OutlineCache stores
// formatted outline strings, not Vec<OutlineEntry>, so get_outline_entries below
// re-parses every call. Wiring a structured cache is a separate change. The param
// is still used by the non-code fallback (read_file), so it keeps its real name.
fn read_signature_file(path: &Path, cache: &OutlineCache) -> Result<String, TilthError> {
    // The path says whether a file is code; its content only settles which
    // language a `.h` is. Any other file gets its default view, streamed.
    let FileType::Code(lang) = detect_file_type(path) else {
        return crate::read::default_view(path, cache);
    };
    // A binary file, and a pipe, socket or device, show as a read shows them.
    let Some((content, byte_len)) = crate::read::read_text(path)? else {
        return crate::read::default_view(path, cache);
    };
    let lang = tilth_core::lang::refine_lang(lang, path, &content);
    let line_count = u32::try_from(content.lines().count()).unwrap_or(u32::MAX);

    // Build the signature header only on the code path — the non-code fallback
    // above returns the normal read and never uses it.
    let header = crate::format::file_header(path, byte_len, line_count, ViewMode::Signature);
    // Parse without the byte-order mark, so a line-1 import is still one,
    // but print the file's own lines: their hash anchors must match what
    // `tilth_write` reads from disk. Removing the mark keeps line numbers.
    let entries = get_outline_entries(tilth_core::source::strip_bom(&content), lang);
    let lines: Vec<&str> = content.lines().collect();
    let mut body = String::new();
    render_signature_entries(&entries, &lines, &mut body);
    if body.is_empty() {
        body = crate::format::hashlines(&content, 1);
    }
    Ok(format!("{header}\n\n{}", body.trim_end()))
}

fn render_signature_entries(entries: &[OutlineEntry], lines: &[&str], out: &mut String) {
    let mut previous_start = None;
    for entry in entries {
        // The specifiers of one export clause are entries on the same line;
        // the line prints once.
        if previous_start == Some(entry.start_line) && entry.kind == OutlineKind::Export {
            continue;
        }
        previous_start = Some(entry.start_line);
        let idx = entry.start_line.saturating_sub(1) as usize;
        if let Some(line) = lines.get(idx) {
            let hash = crate::format::line_hash(line.as_bytes());
            let _ = writeln!(out, "{}:{hash:03x}|{line}", entry.start_line);
        }
        render_signature_entries(&entry.children, lines, out);
    }
}

// `cache` is intentionally unwired on the tree-sitter path: OutlineCache stores
// formatted outline strings, not Vec<OutlineEntry>, so strip_noise re-parses every
// call. Wiring a structured cache is a separate change. The param is still used by
// the non-code fallback (read_file), so it keeps its real name.
fn read_stripped_file(path: &Path, cache: &OutlineCache) -> Result<String, TilthError> {
    // Any file that is not code gets its default view, streamed.
    if !matches!(detect_file_type(path), FileType::Code(_)) {
        return crate::read::default_view(path, cache);
    }
    // A binary file, and a pipe, socket or device, show as a read shows them.
    let Some((raw, byte_len)) = crate::read::read_text(path)? else {
        return crate::read::default_view(path, cache);
    };
    // A non-editable view, so it reads like search does: without the mark.
    let content = tilth_core::source::strip_bom(&raw);
    let total_lines = u32::try_from(content.lines().count()).unwrap_or(u32::MAX);

    let skip_lines = crate::search::strip::strip_noise(content, path, Some((1, total_lines)));
    let width = total_lines.max(1).to_string().len();
    let mut body = String::with_capacity(content.len());
    let mut kept: u32 = 0;
    for (i, line) in content.lines().enumerate() {
        let line_num = u32::try_from(i + 1).unwrap_or(u32::MAX);
        if skip_lines.contains(&line_num) {
            continue;
        }
        let _ = writeln!(body, "{line_num:>width$}  {line}");
        kept += 1;
    }

    let stripped = total_lines.saturating_sub(kept);
    let header = crate::format::file_header(path, byte_len, total_lines, ViewMode::Stripped);
    let note = format!(
        "// stripped {stripped} of {total_lines} {} (plain comments, debug logs, blank collapse) — non-editable view",
        noun(total_lines, "line", "lines")
    );
    Ok(format!("{header}\n{note}\n\n{}", body.trim_end()))
}

/// The most each file of a batch may take so the batch fits in `budget`,
/// when its files' `sizes` add up to more: files under the share keep their
/// size, and what they leave is split evenly between the bigger ones.
/// `None` when the batch fits as it is.
fn fair_share(sizes: &[u64], budget: u64) -> Option<u64> {
    if sizes.iter().sum::<u64>() <= budget {
        return None;
    }
    let mut sorted = sizes.to_vec();
    sorted.sort_unstable();
    let mut left = budget;
    for (k, &size) in sorted.iter().enumerate() {
        let share = left / (sorted.len() - k) as u64;
        if size > share {
            return Some(share);
        }
        left -= size;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pipe, socket or device shows as empty in the signature and stripped
    /// views too. Both used to open the path with a blocking read, which
    /// hung on a pipe that has no writer.
    #[cfg(unix)]
    #[test]
    fn signature_and_stripped_views_show_a_pipe_as_empty() {
        use tilth_core::test_readers::{make_pipe, unless_blocked_on};
        let dir = tempfile::tempdir().unwrap();
        let pipe = dir.path().join("pipe.rs");
        make_pipe(&pipe);
        let null = std::path::Path::new("/dev/null");
        for path in [pipe.as_path(), null] {
            let views = unless_blocked_on(&pipe, || {
                let cache = OutlineCache::new();
                [
                    read_signature_file(path, &cache),
                    read_stripped_file(path, &cache),
                ]
                .map(Result::unwrap)
            })
            .expect("a view blocked on the pipe");
            for view in views {
                assert_eq!(view, crate::read::empty_view(path));
            }
        }
    }

    /// A file that is not code gets its default view in the signature and
    /// stripped views, one that is not UTF-8 included.
    #[test]
    fn signature_and_stripped_views_of_a_non_code_file() {
        use std::fmt::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("app.log");
        let mut text = String::new();
        for i in 0..2_000 {
            writeln!(text, "2026-11-11T12:00:00 line {i}").unwrap();
        }
        std::fs::write(&log, &text).unwrap();
        let cache = OutlineCache::new();
        let default = crate::read::read_file(&log, None, None, &cache, false, None).unwrap();
        assert!(default.contains("[outline]"), "{default}");
        assert_eq!(read_signature_file(&log, &cache).unwrap(), default);
        assert_eq!(read_stripped_file(&log, &cache).unwrap(), default);

        let bad = dir.path().join("bad.log");
        std::fs::write(&bad, b"ok\n\xff\n").unwrap();
        let default = crate::read::read_file(&bad, None, None, &cache, false, None).unwrap();
        assert!(default.ends_with("ok\n\u{fffd}\n"), "{default}");
        assert_eq!(read_signature_file(&bad, &cache).unwrap(), default);
        assert_eq!(read_stripped_file(&bad, &cache).unwrap(), default);
    }

    /// The signature and stripped views read a code file that is not UTF-8
    /// from its lossy text, as search and the default read do, and show a
    /// binary one as the default read does.
    #[test]
    fn signature_and_stripped_views_of_a_code_file_that_is_not_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let cache = OutlineCache::new();
        let latin1 = dir.path().join("latin1.rs");
        std::fs::write(&latin1, b"// caf\xe9\nfn alpha() {}\n").unwrap();
        let signature = read_signature_file(&latin1, &cache).unwrap();
        assert!(signature.ends_with("|fn alpha() {}"), "{signature}");
        let stripped = read_stripped_file(&latin1, &cache).unwrap();
        assert!(stripped.ends_with("2  fn alpha() {}"), "{stripped}");

        let binary = dir.path().join("blob.rs");
        std::fs::write(&binary, b"fn alpha() {}\n\0\n").unwrap();
        let default = crate::read::read_file(&binary, None, None, &cache, false, None).unwrap();
        assert!(default.contains("(binary, "), "{default}");
        assert_eq!(read_signature_file(&binary, &cache).unwrap(), default);
        assert_eq!(read_stripped_file(&binary, &cache).unwrap(), default);
    }

    use crate::mcp::tools::tool_definitions;

    #[test]
    fn tool_read_signature_mode_emits_hash_prefixed_signatures() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("signature.rs");
        std::fs::write(
            &path,
            "fn signature_target() {\n    let body_marker = 42;\n}\n",
        )
        .unwrap();
        let args = serde_json::json!({
            "path": path.to_str().unwrap(),
            "mode": "signature",
        });
        let cache = OutlineCache::new();

        let out = tool_read(&args, &cache, false, &Config::default()).expect("signature read");

        assert!(
            out.contains("[signature]"),
            "signature header missing: {out}"
        );
        assert!(
            out.lines()
                .any(|l| l.starts_with("1:") && l.contains("fn signature_target")),
            "hash-prefixed signature line missing: {out}"
        );
        assert!(
            !out.contains("body_marker"),
            "signature mode should omit function body: {out}"
        );
    }

    /// An export clause is one outline entry per specifier; its line prints
    /// once in signature mode.
    #[test]
    fn tool_read_signature_mode_prints_an_export_clause_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("barrel.ts");
        std::fs::write(&path, "export { a, b as c } from \"./y\";\n").unwrap();
        let args = serde_json::json!({
            "path": path.to_str().unwrap(),
            "mode": "signature",
        });
        let out = tool_read(&args, &OutlineCache::new(), false, &Config::default())
            .expect("signature read");
        assert_eq!(
            out.lines().filter(|l| l.starts_with("1:")).count(),
            1,
            "{out}"
        );
    }

    #[test]
    fn tool_read_stripped_mode_drops_comments_and_keeps_doc_comments() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stripped.rs");
        std::fs::write(
            &path,
            "/// keep docs\nfn keep() {\n    // drop plain comment\n    dbg!(1);\n    println!(\"keep\");\n}\n",
        )
        .unwrap();
        let args = serde_json::json!({
            "path": path.to_str().unwrap(),
            "mode": "stripped",
        });
        let cache = OutlineCache::new();

        let out = tool_read(&args, &cache, true, &Config::default()).expect("stripped read");

        assert!(out.contains("[stripped]"), "stripped header missing: {out}");
        assert!(out.contains("/// keep docs"), "doc comment missing: {out}");
        assert!(out.contains("println!"), "kept code missing: {out}");
        assert!(
            !out.contains("drop plain comment"),
            "plain comment should be stripped: {out}"
        );
        assert!(!out.contains("dbg!"), "debug log should be stripped: {out}");
        assert!(
            !out.lines().any(|l| l.contains(':') && l.contains('|')),
            "stripped output must not expose hash anchors: {out}"
        );
    }

    #[test]
    fn tool_read_unknown_mode_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("any.rs");
        std::fs::write(&path, "fn f() {}\n").unwrap();
        let args = serde_json::json!({
            "path": path.to_str().unwrap(),
            "mode": "outline",
        });
        let cache = OutlineCache::new();

        let err = tool_read(&args, &cache, false, &Config::default())
            .expect_err("unknown mode must error");
        assert_eq!(
            err,
            "mode must be one of auto, full, signature, stripped, got \"outline\""
        );
    }

    #[test]
    fn tool_read_signature_mode_non_code_falls_back_to_normal_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "alpha line\nbeta line\ngamma line\n").unwrap();
        let args = serde_json::json!({
            "path": path.to_str().unwrap(),
            "mode": "signature",
        });
        let cache = OutlineCache::new();

        let out =
            tool_read(&args, &cache, false, &Config::default()).expect("signature read on text");

        // Non-code falls back to the normal read: no signature header, full content.
        assert!(
            !out.contains("[signature]"),
            "non-code must not emit signature header: {out}"
        );
        assert!(out.contains("alpha line"), "content must survive: {out}");
        assert!(out.contains("gamma line"), "content must survive: {out}");
    }

    #[test]
    fn tool_read_stripped_mode_non_code_falls_back_to_normal_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "alpha line\nbeta line\ngamma line\n").unwrap();
        let args = serde_json::json!({
            "path": path.to_str().unwrap(),
            "mode": "stripped",
        });
        let cache = OutlineCache::new();

        let out =
            tool_read(&args, &cache, false, &Config::default()).expect("stripped read on text");

        assert!(
            !out.contains("[stripped]"),
            "non-code must not emit stripped header: {out}"
        );
        assert!(out.contains("alpha line"), "content must survive: {out}");
        assert!(out.contains("gamma line"), "content must survive: {out}");
    }

    #[test]
    fn tool_read_full_flag_is_legacy_alias_for_mode_full() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aliased.rs");
        // Body must exceed TOKEN_THRESHOLD (6k tokens ≈ 24KB) AND compress well
        // so `auto` returns an outline rather than full content — making the
        // alias equivalence observable, not a trivial small-file match where
        // auto and full coincide. Functions have large bodies so the outline
        // (signatures only) is a small fraction of the full-file token cost,
        // ensuring OGATE does not fire and auto != full. It stays under
        // HOST_ANSWER_BYTES, over which a full read answers its pages.
        let mut src = String::from("// header comment\n");
        for i in 0..25 {
            let _ = writeln!(src, "fn f_{i}() {{");
            // Large body: many statements so the outline compresses well
            for j in 0..30 {
                let _ = writeln!(src, "    let local_var_{j}_in_fn_{i}: u64 = {j} + {i};");
            }
            src.push_str("}\n");
        }
        std::fs::write(&path, &src).unwrap();
        let cache = OutlineCache::new();

        let via_flag = tool_read(
            &serde_json::json!({ "path": path.to_str().unwrap(), "full": true }),
            &cache,
            false,
            &Config::default(),
        )
        .expect("full:true read");
        let via_mode = tool_read(
            &serde_json::json!({ "path": path.to_str().unwrap(), "mode": "full" }),
            &cache,
            false,
            &Config::default(),
        )
        .expect("mode:full read");
        let via_auto = tool_read(
            &serde_json::json!({ "path": path.to_str().unwrap() }),
            &cache,
            false,
            &Config::default(),
        )
        .expect("auto read");

        assert_eq!(
            via_flag, via_mode,
            "full:true must be a byte-identical alias for mode='full'"
        );
        assert!(
            via_flag.contains("[full]"),
            "alias must force full view: {}",
            &via_flag[..via_flag.len().min(80)]
        );
        assert_ne!(
            via_auto, via_flag,
            "auto must outline a large file, differing from forced full"
        );
    }

    #[test]
    fn tool_read_signature_beats_full_flag() {
        // full:true + mode:signature must resolve to a signature view, not a full
        // dump. If a future change flips the dispatch order this test fails loudly.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("precedence.rs");
        std::fs::write(
            &path,
            "fn precedence_target() {\n    let body_marker = 99;\n}\n",
        )
        .unwrap();
        let args = serde_json::json!({
            "path": path.to_str().unwrap(),
            "mode": "signature",
            "full": true,
        });
        let cache = OutlineCache::new();

        let out = tool_read(&args, &cache, false, &Config::default()).expect("signature+full read");

        assert!(
            out.contains("[signature]"),
            "signature must win over full:true (header): {out}"
        );
        assert!(
            !out.contains("body_marker"),
            "signature must win over full:true (body omitted): {out}"
        );
    }

    #[test]
    fn tool_read_signature_mode_rejects_section() {
        // Combining a reshaping mode with section must error, not silently drop the
        // mode (which would return a section slice and ignore signature entirely).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conflict.rs");
        std::fs::write(&path, "fn a() {}\nfn b() {}\n").unwrap();
        let args = serde_json::json!({
            "path": path.to_str().unwrap(),
            "mode": "signature",
            "section": "1-1",
        });
        let cache = OutlineCache::new();

        let err = tool_read(&args, &cache, false, &Config::default())
            .expect_err("signature + section must error");
        assert!(
            err.contains("signature") && err.contains("section"),
            "error must name the conflict: {err}"
        );
    }

    #[test]
    fn tilth_read_schema_lists_stripped_mode() {
        let tools = tool_definitions(false);
        let read = tools
            .iter()
            .find(|tool| tool.get("name").and_then(Value::as_str) == Some("tilth_read"))
            .expect("tilth_read definition");
        let modes = read
            .pointer("/inputSchema/properties/mode/enum")
            .and_then(Value::as_array)
            .expect("mode enum");

        assert!(
            modes.iter().any(|v| v.as_str() == Some("stripped")),
            "mode enum must advertise stripped: {read}"
        );
    }

    #[test]
    fn root_param_anchors_relative_path_under_root() {
        // Guards #78: tilth_read with a relative path + root must read from
        // <root>/<path>, not from <cwd>/<path>. Prevents worktree agents from
        // silently reading the wrong checkout.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("hello.rs"), "fn hello() {}").unwrap();

        let cache = OutlineCache::new();
        let args = serde_json::json!({
            "paths": ["hello.rs"],
            "mode": "full",
            "root": root.to_str().unwrap()
        });
        let result = tool_read(&args, &cache, false, &Config::default()).unwrap();
        assert!(
            result.contains("fn hello()"),
            "expected file content via root-anchored path, got: {result}"
        );
    }

    #[test]
    fn root_param_absolute_path_unaffected() {
        // Absolute paths must be used as-is even when root is set.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let abs_file = root.join("abs.rs");
        std::fs::write(&abs_file, "fn abs() {}").unwrap();

        let unrelated_root = tempfile::tempdir().unwrap();
        let cache = OutlineCache::new();
        let args = serde_json::json!({
            "paths": [abs_file.to_str().unwrap()],
            "mode": "full",
            "root": unrelated_root.path().to_str().unwrap()
        });
        let result = tool_read(&args, &cache, false, &Config::default()).unwrap();
        assert!(
            result.contains("fn abs()"),
            "absolute path must resolve independently of root, got: {result}"
        );
    }

    #[test]
    fn no_root_reads_absolute_path_unchanged() {
        // Omitting root must behave identically to before #78: absolute paths
        // resolve as-is regardless of whether root is set or not.
        let tmp = tempfile::tempdir().unwrap();
        let abs_file = tmp.path().join("check.rs");
        std::fs::write(&abs_file, "fn check() {}").unwrap();

        let cache = OutlineCache::new();
        let args = serde_json::json!({
            "paths": [abs_file.to_str().unwrap()],
            "mode": "full"
        });
        let result = tool_read(&args, &cache, false, &Config::default()).unwrap();
        assert!(
            result.contains("fn check()"),
            "no-root regression: absolute path must be readable without root, got: {result}"
        );
    }

    #[test]
    fn relative_path_no_root_errors() {
        // WHY: a relative path + no root silently resolved against the frozen
        // server cwd before this spec — the worktree bug. It must now refuse
        // with a message naming the path and the absolute-root escape hatch.
        let cache = OutlineCache::new();
        let args = serde_json::json!({ "paths": ["src/foo.rs"], "mode": "full" });
        let err = tool_read(&args, &cache, false, &Config::default()).unwrap_err();
        assert!(
            err.contains("src/foo.rs") && err.contains("root"),
            "relative path without root must refuse with an actionable message: {err}"
        );
    }

    /// A JS file with one function per line: its outline is nearly as long
    /// as the file, and both are far over the default budget.
    fn write_dense_js(dir: &Path, name: &str) -> PathBuf {
        write_dense_js_importing(dir, name, &["helper"])
    }

    /// [`write_dense_js`] that imports one function from each of `helpers`,
    /// written beside it as `<helper>.js`.
    fn write_dense_js_importing(dir: &Path, name: &str, helpers: &[&str]) -> PathBuf {
        let mut src = String::new();
        for helper in helpers {
            let _ = writeln!(src, "import {{ {helper} }} from './{helper}';");
            std::fs::write(
                dir.join(format!("{helper}.js")),
                format!("export function {helper}() {{}}\n"),
            )
            .unwrap();
        }
        for i in 0..6000 {
            let _ = writeln!(
                src,
                "export function functionNumber{i:05}(alpha, beta) {{ return alpha + beta; }}"
            );
        }
        let path = dir.join(name);
        std::fs::write(&path, src).unwrap();
        path
    }

    fn read_args(args: &Value) -> String {
        tool_read(args, &OutlineCache::new(), false, &Config::default()).unwrap()
    }

    /// With no `budget`, the read skipped the outline fit: the full view
    /// came back and the default cap cut it after the first functions,
    /// hiding the rest. It reads like an explicit default budget now.
    #[test]
    fn tool_read_without_a_budget_fits_the_outline_to_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_dense_js(dir.path(), "dense.js");
        let path = path.to_str().unwrap();
        let implicit = read_args(&serde_json::json!({ "path": path }));
        let explicit = read_args(&serde_json::json!({
            "path": path,
            "budget": crate::budget::DEFAULT_BUDGET,
        }));
        assert_eq!(implicit, explicit);
        assert!(implicit.contains("[outline]"), "{}", &implicit[..200]);
    }

    /// The `> Related:` line went on after the outline was fitted, so the
    /// final cut removed the note that says what the fit left out.
    #[test]
    fn tool_read_keeps_the_fit_note_with_the_related_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_dense_js(dir.path(), "dense.js");
        let out = read_args(&serde_json::json!({
            "path": path.to_str().unwrap(),
            "budget": 24_000,
        }));
        assert!(out.contains(" entries shown."), "{}", tail(&out));
        assert!(out.contains("> Related: "), "{}", tail(&out));
        assert!(!out.contains("... truncated"), "{}", tail(&out));
    }

    /// The `> Related:` line named the first eight local imports and said
    /// nothing of the rest, so a file with twelve read as one with eight.
    #[test]
    fn tool_read_related_line_counts_the_imports_it_leaves_out() {
        let related_line = |helpers: &[&str]| {
            let dir = tempfile::tempdir().unwrap();
            let path = write_dense_js_importing(dir.path(), "dense.js", helpers);
            let out = read_args(&serde_json::json!({ "path": path.to_str().unwrap() }));
            let names = |shown: &[&str]| {
                shown
                    .iter()
                    .map(|h| shown::path(&dir.path().join(format!("{h}.js"))).to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let line = out
                .lines()
                .find(|l| l.starts_with("> Related: "))
                .unwrap_or_else(|| panic!("no Related line: {}", tail(&out)))
                .to_string();
            (line, names(&helpers[..helpers.len().min(8)]))
        };
        let helpers: Vec<String> = (0..12).map(|i| format!("helper{i:02}")).collect();
        let helpers: Vec<&str> = helpers.iter().map(String::as_str).collect();

        let (line, shown) = related_line(&helpers);
        assert_eq!(line, format!("> Related: {shown}, and 4 more"));

        let (line, shown) = related_line(&helpers[..8]);
        assert_eq!(line, format!("> Related: {shown}"));
    }

    #[test]
    fn tool_read_batch_with_the_largest_timeout_reads_both_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn first() {}\n").unwrap();
        std::fs::write(dir.path().join("b.rs"), "fn second() {}\n").unwrap();
        let args = serde_json::json!({ "root": dir.path(), "paths": ["a.rs", "b.rs"] });
        let config =
            Config::from_env(|name| (name == "TILTH_BATCH_TIMEOUT").then(|| u64::MAX.to_string()));
        let out = tool_read(&args, &OutlineCache::new(), false, &config).unwrap();
        assert!(out.contains("fn first()"), "{out}");
        assert!(out.contains("fn second()"), "{out}");
    }

    /// A batch gave each file the whole budget, so the first big file used
    /// it up and the next was cut off behind "truncated".
    #[test]
    fn tool_read_batch_shares_the_budget_between_files() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_dense_js(dir.path(), "a.js");
        let b = write_dense_js(dir.path(), "b.js");
        let out = read_args(&serde_json::json!({
            "paths": [a.to_str().unwrap(), b.to_str().unwrap()],
        }));
        assert!(out.contains("b.js"), "{}", tail(&out));
        assert_eq!(out.matches(" entries shown.").count(), 2, "{}", tail(&out));
        assert!(!out.contains("... truncated"), "{}", tail(&out));
    }

    /// Each file in a batch got an equal share of the budget up front, so a
    /// 5k-token file next to nine small ones came back outlined although
    /// the whole batch is about 6k tokens. A batch that fits keeps every
    /// file as a lone read shows it.
    #[test]
    fn tool_read_batch_keeps_files_whole_when_the_batch_fits() {
        let dir = tempfile::tempdir().unwrap();
        let mut big = String::new();
        for i in 0..240 {
            let _ = writeln!(
                big,
                "export function handler{i:03}(request, response) {{ return response.send(request.body); }}"
            );
        }
        std::fs::write(dir.path().join("big.js"), &big).unwrap();
        let big_tokens = crate::types::estimate_tokens(big.len() as u64);
        assert!((4_500..6_000).contains(&big_tokens), "{big_tokens} tokens");
        let mut paths = vec![dir.path().join("big.js")];
        for i in 0..9 {
            let path = dir.path().join(format!("small{i}.js"));
            std::fs::write(&path, format!("export const value{i} = {i};\n").repeat(20)).unwrap();
            paths.push(path);
        }
        let names: Vec<&str> = paths.iter().map(|p| p.to_str().unwrap()).collect();
        let out = read_args(&serde_json::json!({ "paths": names }));
        for path in &names {
            let alone = read_args(&serde_json::json!({ "path": path }));
            assert!(
                out.contains(&alone),
                "{path} changed in the batch:\n{}",
                tail(&out)
            );
        }
    }

    #[test]
    fn fair_share_caps_only_the_files_over_it() {
        assert_eq!(fair_share(&[5_000, 100, 100], 24_000), None);
        assert_eq!(fair_share(&[30_000, 100], 24_000), Some(23_900));
        assert_eq!(fair_share(&[20_000, 100, 20_000], 24_000), Some(11_950));
    }

    /// Over the budget, the biggest files shrink first and the small ones
    /// stay whole.
    #[test]
    fn tool_read_batch_over_the_budget_shrinks_the_biggest_file_first() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_dense_js(dir.path(), "a.js");
        let small = dir.path().join("small.js");
        std::fs::write(&small, "export const answer = 42;\n").unwrap();
        let out = read_args(&serde_json::json!({
            "paths": [a.to_str().unwrap(), small.to_str().unwrap()],
        }));
        let alone = read_args(&serde_json::json!({ "path": small.to_str().unwrap() }));
        assert!(out.contains(&alone), "{}", tail(&out));
        assert_eq!(out.matches(" entries shown.").count(), 1, "{}", tail(&out));
        let tokens = crate::types::estimate_tokens(out.len() as u64);
        assert!(tokens <= crate::budget::DEFAULT_BUDGET, "{tokens} tokens");
        assert!(!out.contains("... truncated"), "{}", tail(&out));
    }

    /// `sections` with no budget had no cap at all, so two big ranges
    /// went past the host's response limit. They share the default now.
    #[test]
    fn tool_read_sections_without_a_budget_stay_under_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_dense_js(dir.path(), "dense.js");
        let out = read_args(&serde_json::json!({
            "path": path.to_str().unwrap(),
            "sections": ["1-3000", "3001-6000"],
        }));
        let tokens = crate::types::estimate_tokens(out.len() as u64);
        assert!(tokens <= crate::budget::DEFAULT_BUDGET, "{tokens} tokens");
    }

    /// A `path` beside `paths` was dropped without a word: the call read
    /// the files of `paths` and never said the other was left out.
    #[test]
    fn tool_read_refuses_path_with_paths() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn one() {}\n").unwrap();
        std::fs::write(dir.path().join("b.rs"), "fn two() {}\n").unwrap();
        let args = serde_json::json!({ "root": dir.path(), "path": "a.rs", "paths": ["b.rs"] });
        let err = tool_read(&args, &OutlineCache::new(), false, &Config::default())
            .expect_err("path with paths must be refused");
        assert!(err.contains("`path`") && err.contains("`paths`"), "{err}");

        // Arguments that name nothing are not a conflict.
        let args = serde_json::json!({
            "root": dir.path(), "paths": ["b.rs"], "path": "", "section": "", "sections": [],
        });
        let out = tool_read(&args, &OutlineCache::new(), false, &Config::default()).unwrap();
        assert!(out.contains("fn two()"), "{out}");
    }

    /// `paths` with `section` or `sections` read every file whole and said
    /// nothing, so a caller who asked for two lines got every line. The pair
    /// is refused, by a message that names both arguments, for a line range
    /// and a heading alike.
    #[test]
    fn tool_read_refuses_paths_with_a_section() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn one() {}\nfn two() {}\n").unwrap();
        std::fs::write(dir.path().join("b.md"), "# Top\ntext\n").unwrap();
        let cases = [
            ("section", serde_json::json!("2-3")),
            ("section", serde_json::json!("# Top")),
            ("sections", serde_json::json!(["1-1", "2-2"])),
            ("sections", serde_json::json!(["# Top"])),
        ];
        for (name, value) in cases {
            let mut args = serde_json::json!({ "root": dir.path(), "paths": ["a.rs", "b.md"] });
            args[name] = value;
            let err = tool_read(&args, &OutlineCache::new(), false, &Config::default())
                .expect_err("paths with a section must be refused");
            assert!(
                err.contains("`paths`") && err.contains(&format!("`{name}`")),
                "{name}: {err}"
            );
        }
    }

    /// A `full` read of a file bigger than a host shows in one answer came
    /// back from the host as a saved file, five times in the logs of #516.
    /// It answers the outline, says why, and gives the section reads that
    /// page through the file, each of them under the limit.
    #[test]
    fn a_full_read_over_what_a_host_shows_answers_the_outline_and_its_pages() {
        let limit = crate::budget::HOST_ANSWER_BYTES;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.rs");
        let mut src = String::new();
        let mut i = 0;
        while src.len() < limit + limit / 4 {
            writeln!(
                src,
                "/// Function {i}.\npub fn function_{i}(argument: u32) -> u32 {{"
            )
            .unwrap();
            src.push_str(&"    let value = argument.wrapping_mul(31).rotate_left(7);\n".repeat(8));
            src.push_str("    value\n}\n");
            i += 1;
        }
        std::fs::write(&path, &src).unwrap();
        let path = path.to_str().unwrap();
        let call =
            |args: Value| tool_read(&args, &OutlineCache::new(), true, &Config::default()).unwrap();

        let out = call(serde_json::json!({ "path": path, "mode": "full" }));
        assert!(
            out.len() <= limit,
            "the answer is {} bytes:\n{}",
            out.len(),
            tail(&out)
        );
        assert!(
            out.lines().next().unwrap().ends_with("[outline]"),
            "{}",
            tail(&out)
        );
        assert!(out.contains("fn function_0"), "{}", tail(&out));
        let banner = out
            .lines()
            .find(|line| line.starts_with("> full read not sent"))
            .unwrap_or_else(|| panic!("no reason given:\n{}", tail(&out)));

        let pages: Vec<&str> = banner.split('"').skip(1).step_by(2).collect();
        assert!(pages.len() >= 2, "{banner}");
        let mut next = 1;
        for page in pages {
            let (start, end) = page.split_once('-').unwrap();
            assert_eq!(start.parse::<usize>().unwrap(), next, "{banner}");
            next = end.parse::<usize>().unwrap() + 1;
            let read = call(serde_json::json!({ "path": path, "section": page }));
            assert!(read.len() <= limit, "page {page} is {} bytes", read.len());
        }
        assert_eq!(next, src.lines().count() + 1, "{banner}");
    }

    fn tail(out: &str) -> &str {
        &out[out.floor_char_boundary(out.len().saturating_sub(400))..]
    }
}

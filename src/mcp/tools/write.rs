//! `tilth_write`: reads the call into a [`write::Request`] and hands it on.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;

use super::args::{Args, refusal};
use super::definitions::{EDIT_TAKES, FILE_TAKES};
use crate::anchor::Anchor;
use crate::fit::DEFAULT_BUDGET;
use crate::scope::{ScopeError, ServerRoot, default_dir};
use crate::timeout::TimeLimit;
use crate::write::edit::Edit;
use crate::write::place::Boundary;
use crate::write::print::print;
use crate::write::{self, Call, Entry, Op, Refused};
use tilth_core::program::shown;
use tilth_core::{BloomFilterCache, WalkConfig};

/// The arguments of a `tilth_write` call. Each entry of `files` is read
/// after them, so a bad entry fails its own file alone.
pub(super) struct Request<'a> {
    files: &'a [Value],
    diff: bool,
    root: Option<&'a str>,
    scope: Option<&'a Path>,
}

impl<'a> Request<'a> {
    pub(super) fn parse(args: &Args<'a>) -> Result<Self, String> {
        Ok(Self {
            files: args
                .objects("files")?
                .ok_or("missing required parameter: files (array of {path, mode, ...})")?,
            diff: args.boolean("diff")?.unwrap_or(false),
            root: args.string("root")?,
            scope: args.string("scope")?.map(Path::new),
        })
    }

    /// The writes the call asks for, or why it is refused whole.
    fn read(&self, server_root: Option<&ServerRoot>) -> Result<write::Request, String> {
        let count = self.files.len();
        if count > 20 {
            return Err(format!("batch write limited to 20 files (got {count})"));
        }
        let root = self.root.map(Path::new);
        if let Some(given) = self.root.filter(|root| !Path::new(root).is_absolute()) {
            return Err(format!(
                "'root' must be an absolute path (got: {})",
                shown::path(given)
            ));
        }
        let server_dir = server_root.map(ServerRoot::dir);
        let base = root.map_or_else(|| default_dir(server_root), Ok);
        Ok(write::Request {
            entries: (0..)
                .zip(self.files)
                .map(|(i, file)| read_entry(i, file, &base))
                .collect(),
            call: Call {
                boundary: Boundary::of(self.scope, root.or(server_dir)),
                server_root: server_dir.filter(|_| root.is_none()).map(Path::to_path_buf),
                diff: self.diff,
            },
        })
    }
}

pub(in crate::mcp) fn tool_write(
    args: &Value,
    bloom: &Arc<BloomFilterCache>,
    walk: WalkConfig,
    server_root: Option<&ServerRoot>,
    limit: &TimeLimit,
) -> Result<String, String> {
    let request = Request::parse(&Args::new(args)?)?.read(server_root)?;
    let report = write::write(request, bloom, walk, limit);
    let text = print(&report, DEFAULT_BUDGET);
    if report.is_error() {
        Err(text)
    } else {
        Ok(text)
    }
}

/// The entry `files[index]`. Of two things wrong with it, the first in this
/// order is the one reported: an argument it does not take, no path, a path
/// with nothing to anchor it, a path outside the call's boundary or a file
/// another entry names (both checked when its turn to be written comes), its
/// mode, an argument of another mode, its content or edits.
fn read_entry(
    index: usize,
    file: &Value,
    base: &Result<&Path, ScopeError>,
) -> Result<Entry, Refused> {
    let unnamed = || format!("files[{index}]");
    let args = Args::new(file).map_err(|reason| Refused {
        label: unnamed(),
        reason,
    })?;
    let given = required(args.string("path"), "path");
    let label = given
        .as_ref()
        .map_or_else(|_| unnamed(), |given| shown::path(given).to_string());
    let (path, given) = FILE_TAKES
        .refuse_unknown(file)
        .and(given)
        .and_then(|given| Ok((resolve_write_path(given, base)?, given)))
        .map_err(|reason| Refused { label, reason })?;
    Ok(Entry {
        path,
        given: given.to_owned(),
        op: read_op(&args),
    })
}

/// What a reader found for `name`, which cannot be left out.
fn required<T>(read: Result<Option<T>, String>, name: &str) -> Result<T, String> {
    read?.ok_or_else(|| format!("missing '{name}'"))
}

/// Resolve a write path: a relative `path_str` is anchored under `base` (the
/// call's `root`, else the server's [`default_dir`]); absolute paths are used
/// as-is.
fn resolve_write_path(path_str: &str, base: &Result<&Path, ScopeError>) -> Result<PathBuf, String> {
    let p = PathBuf::from(path_str);
    if p.is_absolute() {
        return Ok(p);
    }
    match base {
        Ok(base) => Ok(base.join(p)),
        Err(e) => Err(e.to_string()),
    }
}

/// What `entry` does to its file.
fn read_op(entry: &Args) -> Result<Op, String> {
    let mode = entry.one_of("mode", &MODES)?.unwrap_or(Mode::Hash);
    refuse_other_modes(entry, mode)?;
    let content = || required(entry.text("content"), "content").map(str::to_owned);
    Ok(match mode {
        Mode::Hash => Op::Hash(read_edits(entry)),
        Mode::Overwrite => Op::Overwrite {
            content: content()?,
            replace: entry.boolean("overwrite")?.unwrap_or(false),
        },
        Mode::Append => Op::Append {
            content: content()?,
        },
    })
}

/// How a `files` entry writes its file.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Hash,
    Overwrite,
    Append,
}

impl Mode {
    /// Its name in full, which messages use.
    const fn name(self) -> &'static str {
        match self {
            Self::Hash => "hash",
            Self::Overwrite => "overwrite",
            Self::Append => "append",
        }
    }
}

/// What `mode` accepts.
const MODES: [(&str, Mode); 6] = [
    (Mode::Hash.name(), Mode::Hash),
    ("h", Mode::Hash),
    (Mode::Overwrite.name(), Mode::Overwrite),
    ("w", Mode::Overwrite),
    (Mode::Append.name(), Mode::Append),
    ("a", Mode::Append),
];

/// The arguments of an entry that not every mode reads: each with the modes
/// that do, and its default, `null` for none.
const MODE_ARGUMENTS: [(&str, &[Mode], Value); 3] = [
    ("edits", &[Mode::Hash], Value::Null),
    ("content", &[Mode::Overwrite, Mode::Append], Value::Null),
    ("overwrite", &[Mode::Overwrite], Value::Bool(false)),
];

/// Refuse an entry of `mode` that sets an argument only another mode reads:
/// the caller meant one of the two, and the wrong one can destroy work.
fn refuse_other_modes(entry: &Args, mode: Mode) -> Result<(), String> {
    let refusals: Vec<String> = MODE_ARGUMENTS
        .iter()
        .filter(|(name, modes, default)| !modes.contains(&mode) && entry.sets(name, default))
        .map(|(name, modes, _)| {
            let modes: Vec<&str> = modes.iter().map(|mode| mode.name()).collect();
            format!(
                "\"{name}\" is an argument of mode {}; this entry's mode is {}",
                modes.join(" or "),
                mode.name()
            )
        })
        .collect();
    if refusals.is_empty() {
        Ok(())
    } else {
        Err(refusals.join("\n"))
    }
}

/// The `edits` of a hash-mode entry. One that cannot be read fails them
/// all, so a file is never edited in part.
fn read_edits(entry: &Args) -> Result<Vec<Edit>, String> {
    entry
        .objects("edits")?
        .ok_or("missing 'edits': mode hash needs at least one")?
        .iter()
        .enumerate()
        .map(|(i, edit)| read_edit(edit).map_err(|reason| format!("edit[{i}]: {reason}")))
        .collect()
}

/// One entry of `edits`.
fn read_edit(edit: &Value) -> Result<Edit, String> {
    EDIT_TAKES.refuse_unknown(edit)?;
    let edit = Args::new(edit)?;
    let start = required(read_anchor(&edit, "start"), "start")?;
    let end = read_anchor(&edit, "end")?.unwrap_or(start);
    Ok(Edit {
        start,
        end,
        content: required(edit.text("content"), "content")?.to_owned(),
    })
}

/// The anchor `name` of an edit.
fn read_anchor(edit: &Args, name: &'static str) -> Result<Option<Anchor>, String> {
    let accepts = "an anchor from tilth_read, such as 42:a3f";
    edit.string(name)?
        .map(|sent| Anchor::parse(sent).ok_or_else(|| refusal(name, accepts, &Value::from(sent))))
        .transpose()
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: tests set up and read the files they check directly"
)]
mod tests {
    use super::*;

    use std::fmt::Write as _;

    use serde_json::json;
    use tilth_core::program::canonical;

    use super::super::definitions::tool_definitions;

    /// A time limit no blast walk in these tests comes near.
    fn no_limit() -> TimeLimit {
        TimeLimit::starting_now(
            Arc::new(crate::timeout::ThreadTracker::new()),
            std::time::Duration::from_secs(3600),
        )
    }

    fn fresh_bloom() -> Arc<BloomFilterCache> {
        Arc::new(BloomFilterCache::new())
    }

    #[test]
    fn an_empty_edits_array_is_refused_under_the_path_given() {
        let val = serde_json::json!({ "path": "noop.txt", "edits": [] });
        let entry = read_entry(0, &val, &Ok(Path::new("/r"))).ok().unwrap();
        assert_eq!(entry.given, "noop.txt");
        let Ok(Op::Hash(Err(msg))) = entry.op else {
            panic!("an empty edits array must not be read as edits");
        };
        assert_eq!(msg, "missing 'edits': mode hash needs at least one");
    }

    /// Why the entry `file` is refused, if it is.
    fn refused(file: &Value) -> Option<String> {
        let op = read_entry(0, file, &Ok(Path::new("/r")))
            .map_err(|refused| refused.reason)
            .and_then(|entry| entry.op);
        match op {
            Err(reason) | Ok(Op::Hash(Err(reason))) => Some(reason),
            Ok(_) => None,
        }
    }

    /// `file` with `name` set to `value`.
    fn with(file: &Value, name: &str, value: &Value) -> Value {
        let mut file = file.clone();
        file[name] = value.clone();
        file
    }

    /// An entry of each spelling of each mode, holding what the mode needs,
    /// and the canonical name of the mode.
    fn entry_of_each_mode() -> [(Value, &'static str); 7] {
        let edits = json!([{ "start": "1:abc", "content": "" }]);
        [
            (json!({ "path": "f", "edits": edits }), "hash"),
            (
                json!({ "path": "f", "mode": "hash", "edits": edits }),
                "hash",
            ),
            (json!({ "path": "f", "mode": "h", "edits": edits }), "hash"),
            (
                json!({ "path": "f", "mode": "overwrite", "content": "" }),
                "overwrite",
            ),
            (
                json!({ "path": "f", "mode": "w", "content": "" }),
                "overwrite",
            ),
            (
                json!({ "path": "f", "mode": "append", "content": "" }),
                "append",
            ),
            (json!({ "path": "f", "mode": "a", "content": "" }), "append"),
        ]
    }

    /// The schema and the reader agree on the modes, on the arguments an
    /// entry takes, and on the value of each that asks for nothing.
    #[test]
    fn the_modes_and_their_arguments_are_the_schemas() {
        let tools = tool_definitions(true);
        let fields = tools
            .iter()
            .find_map(|tool| tool.pointer("/inputSchema/properties/files/items/properties"))
            .unwrap();
        assert_eq!(fields["mode"]["enum"], json!(MODES.map(|(name, _)| name)));
        let mut names = vec!["path", "mode"];
        for (name, _, default) in &MODE_ARGUMENTS {
            assert_eq!(fields[name]["default"], *default, "{name}");
            names.push(name);
        }
        names.sort_unstable();
        let listed: Vec<&String> = fields.as_object().unwrap().keys().collect();
        assert_eq!(listed, names);
    }

    /// Each argument that not every mode reads is refused in the others,
    /// by a message that names it, the modes that read it and the entry's.
    #[test]
    fn a_mode_refuses_each_argument_of_another() {
        let arguments = [
            (
                "edits",
                json!([{ "start": "1:abc", "content": "x" }]),
                "hash",
            ),
            ("content", json!("x"), "overwrite or append"),
            ("overwrite", json!(true), "overwrite"),
            // A wrong type is no reason to read it.
            ("content", json!(5), "overwrite or append"),
        ];
        for (entry, mode) in entry_of_each_mode() {
            assert_eq!(refused(&entry), None, "{entry}");
            for (name, value, modes) in &arguments {
                let entry = with(&entry, name, value);
                if modes.split(" or ").any(|of| of == mode) {
                    continue;
                }
                assert_eq!(
                    refused(&entry),
                    Some(format!(
                        "\"{name}\" is an argument of mode {modes}; this entry's mode is {mode}"
                    )),
                    "{entry}"
                );
            }
        }
        let entry = json!({ "path": "f", "content": "x", "overwrite": true });
        assert_eq!(
            refused(&entry).as_deref(),
            Some(
                "\"content\" is an argument of mode overwrite or append; this entry's mode is hash\n\
                 \"overwrite\" is an argument of mode overwrite; this entry's mode is hash"
            )
        );
    }

    /// A client that fills in every argument sends values that ask for
    /// nothing, and they refuse no write.
    #[test]
    fn a_value_that_asks_for_nothing_is_no_argument_of_another_mode() {
        for (entry, mode) in entry_of_each_mode() {
            for name in ["edits", "content", "overwrite"] {
                if entry.get(name).is_some() {
                    continue;
                }
                for value in [json!(null), json!(""), json!([])] {
                    let entry = with(&entry, name, &value);
                    assert_eq!(refused(&entry), None, "{entry}");
                }
            }
            let entry = with(&entry, "overwrite", &json!(false));
            assert_eq!(refused(&entry), None, "{mode}: {entry}");
        }
    }

    #[test]
    fn each_field_refuses_a_wrong_type_in_one_wording() {
        let hash = json!({ "path": "f", "edits": [{ "start": "1:abc", "content": "x" }] });
        let whole = json!({ "path": "f", "mode": "w", "content": "x" });
        let entries = [
            (&hash, "path", json!(5), "path must be a string, got 5"),
            (
                &hash,
                "mode",
                json!(5),
                "mode must be one of hash, h, overwrite, w, append, a, got 5",
            ),
            (
                &hash,
                "edits",
                json!("x"),
                "edits must be an array of objects, got \"x\"",
            ),
            (
                &hash,
                "edits",
                json!([5]),
                "edits must be an array of objects, got [5]",
            ),
            (
                &whole,
                "content",
                json!(5),
                "content must be a string, got 5",
            ),
            (
                &whole,
                "overwrite",
                json!("true"),
                "overwrite must be a boolean, got \"true\"",
            ),
        ];
        for (entry, name, value, why) in entries {
            let entry = with(entry, name, &value);
            assert_eq!(refused(&entry).as_deref(), Some(why), "{entry}");
        }
        let anchor = "an anchor from tilth_read, such as 42:a3f";
        let edits = [
            ("start", json!(1), "a string", "1"),
            ("end", json!(1), "a string", "1"),
            ("content", json!(["x"]), "a string", "[\"x\"]"),
            ("start", json!("1"), anchor, "\"1\""),
            ("end", json!("a\n## b"), anchor, "\"a\\n## b\""),
        ];
        for (name, value, accepts, got) in edits {
            let edit = with(&hash["edits"][0], name, &value);
            let entry = with(&hash, "edits", &json!([edit]));
            assert_eq!(
                refused(&entry),
                Some(format!("edit[0]: {name} must be {accepts}, got {got}")),
                "{entry}"
            );
        }
    }

    #[test]
    fn a_missing_field_is_named() {
        let rows = [
            (json!({}), "missing 'path'"),
            (json!({ "path": "" }), "missing 'path'"),
            (json!({ "path": "f", "mode": "w" }), "missing 'content'"),
            (
                json!({ "path": "f", "mode": "a", "content": null }),
                "missing 'content'",
            ),
            (
                json!({ "path": "f", "edits": [{ "content": "x" }] }),
                "edit[0]: missing 'start'",
            ),
            (
                json!({ "path": "f", "edits": [{ "start": "1:abc" }] }),
                "edit[0]: missing 'content'",
            ),
        ];
        for (entry, why) in rows {
            assert_eq!(refused(&entry).as_deref(), Some(why), "{entry}");
        }
    }

    #[test]
    fn an_entry_that_mixes_modes_writes_nothing_and_the_others_are_written() {
        let (_tmp, root) = checkout();
        let [hash, whole, _] = each_mode(Path::new(""), "c.txt");
        let mixed = with(&whole, "edits", &hash["edits"]);
        let other = json!({ "path": "new.txt", "mode": "w", "content": "n\n" });
        let out = write_under(&root, &[mixed, other]).unwrap();
        assert!(
            out.contains("c.txt\nerror: \"edits\" is an argument of mode hash;"),
            "{out}"
        );
        let held = |name| std::fs::read_to_string(root.join(name)).unwrap();
        assert_eq!(
            (held("c.txt"), held("new.txt")),
            ("one\n".into(), "n\n".into())
        );
    }

    #[test]
    fn overwrite_creates_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("new.rs");
        let args = serde_json::json!({
            "scope": dir.path().to_str().unwrap(),
            "files": [{"path": p.to_str().unwrap(), "mode": "overwrite", "content": "fn main(){}\n"}],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap();
        assert!(out.contains("created"), "expected 'created' verb: {out}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "fn main(){}\n");
    }

    #[test]
    fn overwrite_existing_without_flag_errors_and_preserves() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("exists.rs");
        std::fs::write(&p, "original").unwrap();
        let args = serde_json::json!({
            "scope": dir.path().to_str().unwrap(),
            "files": [{"path": p.to_str().unwrap(), "mode": "overwrite", "content": "new"}],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap_err();
        assert!(
            out.contains("already exists") && out.contains("overwrite: true"),
            "expected create-only guard message: {out}"
        );
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "original",
            "create-only must not clobber"
        );
    }

    #[test]
    fn overwrite_existing_with_flag_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("exists.rs");
        std::fs::write(&p, "original").unwrap();
        let args = serde_json::json!({
            "scope": dir.path().to_str().unwrap(),
            "files": [{"path": p.to_str().unwrap(), "mode": "overwrite", "content": "replaced", "overwrite": true}],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap();
        assert!(
            out.contains("overwrote"),
            "expected 'overwrote' verb: {out}"
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "replaced");
    }

    /// An overwrite with the bytes the file already holds said "overwrote"
    /// and replaced the file. It says the file is unchanged, as a hash edit
    /// that changes nothing does, and leaves the file and its modification
    /// time alone. Without `overwrite: true` it is still refused.
    #[test]
    fn overwrite_with_the_same_bytes_leaves_the_file_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("same.txt");
        std::fs::write(&p, "same\n").unwrap();
        let then = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1 << 30);
        std::fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(then)
            .unwrap();
        let write = |overwrite: bool| {
            let args = serde_json::json!({
                "scope": dir.path(),
                "files": [{"path": p, "mode": "overwrite", "content": "same\n", "overwrite": overwrite}],
            });
            tool_write(
                &args,
                &fresh_bloom(),
                WalkConfig::default(),
                None,
                &no_limit(),
            )
        };

        let out = write(true).unwrap();
        let said = out.lines().nth(1).unwrap();
        assert!(
            said.starts_with("unchanged: ") && said.ends_with("; nothing was written"),
            "{out}"
        );
        assert_eq!(std::fs::metadata(&p).unwrap().modified().unwrap(), then);

        let out = write(false).unwrap_err();
        assert!(out.contains("already exists"), "{out}");
        assert_eq!(std::fs::metadata(&p).unwrap().modified().unwrap(), then);
    }

    #[test]
    fn append_creates_and_echoes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("app.log");
        let args = serde_json::json!({
            "scope": dir.path().to_str().unwrap(),
            "files": [{"path": p.to_str().unwrap(), "mode": "append", "content": "line1\n"}],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap();
        assert!(out.contains("append"), "expected 'append' summary: {out}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "line1\n");
    }

    /// #422: a write echoes what it wrote, however large. Over the default
    /// cap the echoes of the largest files go, every byte is still written,
    /// and each file's section says what was written where. A small file
    /// keeps its echo.
    #[test]
    fn write_over_the_cap_writes_everything_and_says_what() {
        let dir = tempfile::tempdir().unwrap();
        let mut content = String::new();
        for i in 0..20_000 {
            let _ = writeln!(content, "generated line {i}");
        }
        let lines = content.lines().count();
        let [new, log, edited, small] =
            ["new.txt", "app.log", "edit.txt", "small.txt"].map(|f| dir.path().join(f));
        std::fs::write(&log, "first\n").unwrap();
        std::fs::write(&edited, "keep\nreplace me\n").unwrap();
        let anchor = Anchor::of(2, "replace me").to_string();
        let path = |p: &Path| p.to_str().unwrap().to_string();
        let args = serde_json::json!({
            "scope": path(dir.path()),
            "diff": true,
            "files": [
                {"path": path(&new), "mode": "overwrite", "content": content},
                {"path": path(&log), "mode": "append", "content": content},
                {"path": path(&edited), "edits": [{"start": anchor, "content": content}]},
                {"path": path(&small), "mode": "overwrite", "content": "tiny\n"},
            ],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap();

        assert_eq!(std::fs::read_to_string(&new).unwrap(), content);
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            format!("first\n{content}")
        );
        assert_eq!(
            std::fs::read_to_string(&edited).unwrap(),
            format!("keep\n{content}")
        );
        assert_eq!(std::fs::read_to_string(&small).unwrap(), "tiny\n");

        assert!(
            crate::fit::fits(&out, crate::fit::DEFAULT_BUDGET),
            "~{} tokens",
            crate::types::estimate_tokens(out.len() as u64)
        );
        let bytes = content.len();
        for said in [
            format!("created: {bytes} bytes, {lines} lines"),
            format!(
                "append: {bytes} bytes, lines 2-{} of {}",
                lines + 1,
                lines + 1
            ),
            format!("edited: L2 replaced with {lines} lines, {bytes} bytes"),
            "created: 5 bytes, 1 line".to_string(),
        ] {
            assert!(
                out.lines().any(|l| l == said),
                "missing {said:?} in {out:.600}"
            );
        }
        assert!(!out.contains("\n\n\n"), "{out:.600}");
        assert!(
            out.contains("|tiny\n"),
            "the small file keeps its echo: {out:.600}"
        );
        assert!(
            out.lines().any(|l| l.starts_with("... truncated: ")),
            "no note: {out:.600}"
        );
    }

    /// `proj`, a checkout beside a folder `outside`, by its canonical path.
    /// `proj/sub/a.txt`, `proj/c.txt` and `outside/a.txt` hold `one`.
    fn checkout() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let top = canonical::path(tmp.path()).unwrap();
        for file in ["proj/sub/a.txt", "proj/c.txt", "outside/a.txt"] {
            let file = top.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "one\n").unwrap();
        }
        (tmp, top.join("proj"))
    }

    /// What a call that writes `files` under `root` answers.
    fn write_under(root: &Path, files: &[Value]) -> Result<String, String> {
        tool_write(
            &serde_json::json!({ "root": root, "files": files }),
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
    }

    /// The names under `root` of its file `file`: relative and absolute,
    /// through `..` past a folder that exists and one that does not, and in
    /// another case where the disk ignores case.
    fn spellings(root: &Path, file: &str) -> Vec<PathBuf> {
        let mut names = vec![
            PathBuf::from(file),
            root.join(file),
            Path::new("sub/..").join(file),
            root.join("gone/..").join(file),
        ];
        if cfg!(any(target_os = "macos", windows)) {
            names.push(PathBuf::from(file.to_uppercase()));
        }
        names
    }

    /// Two entries for one file fail, whatever each calls it and does to
    /// it, and each says which entry it repeats. The file is left as it was,
    /// and the call's third file is written.
    #[test]
    fn a_file_named_twice_fails_its_own_entries_alone() {
        let (_tmp, root) = checkout();
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink("sub/a.txt", root.join("link.txt")).unwrap();
            symlink("sub", root.join("folder")).unwrap();
        }
        let links = ["link.txt", "folder/a.txt"].map(PathBuf::from);
        let links = if cfg!(unix) { &links[..] } else { &[] };
        let files = [
            (
                "sub/a.txt",
                [&spellings(&root, "sub/a.txt"), links].concat(),
            ),
            ("new.txt", spellings(&root, "new.txt")),
        ];
        let third = root.join("c.txt");
        for (file, names) in &files {
            let held = std::fs::read_to_string(root.join(file)).ok();
            let pairs = names.iter().flat_map(|a| names.iter().map(move |b| (a, b)));
            for (first, second) in pairs {
                let modes = each_mode(Path::new(""), second);
                for (a, b) in each_mode(Path::new(""), first)
                    .iter()
                    .flat_map(|a| modes.iter().map(move |b| (a, b)))
                {
                    std::fs::write(&third, "one\n").unwrap();
                    let [edit, ..] = each_mode(&root, "c.txt");
                    let case = format!("{a} and {b}");
                    let out = write_under(&root, &[a.clone(), edit, b.clone()])
                        .unwrap_or_else(|out| panic!("{case}: {out}"));
                    let sections: Vec<&str> = out.split("\n\n---\n\n").collect();
                    assert!(
                        sections.len() == 3 && sections.iter().all(|s| s.starts_with("## ")),
                        "{case}: {out}"
                    );
                    for (index, name) in [(2, second), (0, first)] {
                        let why = format!(
                            "error: names the same file as files[{index}] ({})",
                            shown::path(name)
                        );
                        let told = sections.iter().filter(|s| s.contains(&why)).count();
                        assert_eq!(told, 1, "{case}: {out}");
                    }
                    let holds = std::fs::read_to_string(root.join(file)).ok();
                    assert_eq!(holds, held, "{case}: {out}");
                    assert_eq!(std::fs::read_to_string(&third).unwrap(), "two\n", "{case}");
                }
            }
        }
    }

    /// `link/x.txt` leads nowhere until the first entry makes `made`, and
    /// then to the file that entry wrote.
    #[cfg(unix)]
    #[test]
    fn a_link_the_call_leads_to_a_file_it_wrote_does_not_write_it_again() {
        let (_tmp, root) = checkout();
        std::os::unix::fs::symlink("made", root.join("link")).unwrap();
        let entry = |name| each_mode(Path::new(""), name)[2].clone();
        let out = write_under(&root, &[entry("made/x.txt"), entry("link/x.txt")]).unwrap();
        assert!(
            out.contains("names the same file as files[0] (made/x.txt)"),
            "{out}"
        );
        let held = std::fs::read_to_string(root.join("made/x.txt")).unwrap();
        assert_eq!(held, "two\n");
    }

    #[test]
    fn a_call_of_one_file_named_twice_is_an_error() {
        let (_tmp, root) = checkout();
        let [edit, _, append] = each_mode(&root, "c.txt");
        let out = write_under(&root, &[edit, append]).unwrap_err();
        assert_eq!(out.matches("names the same file as").count(), 2, "{out}");
        assert_eq!(
            std::fs::read_to_string(root.join("c.txt")).unwrap(),
            "one\n"
        );
    }

    /// The link stays a link, and the answer names the file it changed.
    #[cfg(unix)]
    #[test]
    fn a_hash_edit_through_a_link_edits_the_file_it_points_to() {
        use std::os::unix::fs::symlink;
        let (_tmp, root) = checkout();
        let file = root.join("sub/a.txt");
        symlink("sub/a.txt", root.join("link.txt")).unwrap();
        symlink(root.join("link.txt"), root.join("chain.txt")).unwrap();
        for link in ["link.txt", "chain.txt"] {
            std::fs::write(&file, "one\n").unwrap();
            let [edit, ..] = each_mode(Path::new(""), link);
            let out = write_under(&root, &[edit]).unwrap();
            assert!(root.join(link).is_symlink(), "{link}: {out}");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "two\n", "{link}");
            let heading = format!("## {}\n", shown::path(&file));
            assert!(out.starts_with(&heading), "{link}: {out}");
        }
    }

    /// A link inside the boundary, to a file inside it: only a hash edit goes
    /// through.
    #[cfg(unix)]
    #[test]
    fn an_overwrite_and_an_append_refuse_a_link() {
        let (_tmp, root) = checkout();
        std::os::unix::fs::symlink("c.txt", root.join("link.txt")).unwrap();
        let [_, overwrite, append] = each_mode(Path::new(""), "link.txt");
        for entry in [overwrite, append] {
            let out = write_under(&root, std::slice::from_ref(&entry)).unwrap_err();
            assert!(out.ends_with(" through symlink"), "{entry}: {out}");
            let held = std::fs::read_to_string(root.join("c.txt")).unwrap();
            assert_eq!(held, "one\n", "{entry}");
        }
    }

    /// What is in the way is named, and `overwrite: true` is not offered as the
    /// way past it: a file, or a link that leads nowhere, where the path needs
    /// a folder.
    #[test]
    fn a_folder_that_cannot_be_made_is_named() {
        let (_tmp, root) = checkout();
        #[cfg(unix)]
        std::os::unix::fs::symlink("nowhere", root.join("link")).unwrap();
        let blocked: &[&str] = if cfg!(unix) {
            &["c.txt", "link"]
        } else {
            &["c.txt"]
        };
        for folder in blocked {
            let [_, overwrite, append] = each_mode(Path::new(""), format!("{folder}/x.txt"));
            let why = format!(
                "\nerror: cannot make the folder {}: its path holds a file, or a link that leads nowhere",
                shown::path(&root.join(folder))
            );
            for entry in [overwrite, append] {
                let out = write_under(&root, std::slice::from_ref(&entry)).unwrap_err();
                assert!(out.ends_with(&why), "{entry}: {out}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_hash_edit_of_a_link_to_nothing_finds_no_file() {
        let (_tmp, root) = checkout();
        let link = root.join("link.txt");
        std::os::unix::fs::symlink("nowhere.txt", &link).unwrap();
        let [edit, ..] = each_mode(&root, "link.txt");
        let out = write_under(&root, &[edit]).unwrap_err();
        assert!(
            out.contains(&format!("\nnot found: {}", shown::path(&link))),
            "{out}"
        );
        assert!(link.is_symlink() && !root.join("nowhere.txt").exists());
    }

    /// `gone/..` leads nowhere on disk, so the write goes to where the whole
    /// path lands, and `gone` is not made.
    #[test]
    fn a_missing_folder_and_dots_are_judged_by_where_they_land() {
        let (_tmp, root) = checkout();
        let [_, overwrite, append] = each_mode(Path::new(""), "gone/../x.txt");
        write_under(&root, &[overwrite]).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("x.txt")).unwrap(),
            "two\n"
        );
        write_under(&root, &[append]).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("x.txt")).unwrap(),
            "two\ntwo\n"
        );
        let [edit, ..] = each_mode(Path::new(""), "gone/deep/../../c.txt");
        write_under(&root, &[edit]).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("c.txt")).unwrap(),
            "two\n"
        );
        assert!(!root.join("gone").exists());

        let outside = root.with_file_name("outside").join("a.txt");
        let name = "gone/../../outside/a.txt";
        let why = "refusing write outside scope";
        assert_every_mode_is_refused(&root, &root, name, &outside, why);
    }

    /// `..` after a link is the folder above the link's target, and a link
    /// after `gone/..` is still followed.
    #[cfg(unix)]
    #[test]
    fn links_are_followed_before_dots_are_cancelled() {
        use std::os::unix::fs::symlink;
        let (_tmp, root) = checkout();
        std::fs::create_dir(root.join("sub/deep")).unwrap();
        symlink("sub/deep", root.join("link")).unwrap();
        symlink("../outside", root.join("out")).unwrap();
        let [_, overwrite, _] = each_mode(Path::new(""), "link/../x.txt");
        write_under(&root, &[overwrite]).unwrap();
        assert!(root.join("sub/x.txt").exists() && !root.join("x.txt").exists());

        let outside = root.with_file_name("outside").join("a.txt");
        let why = "refusing write outside scope";
        for name in ["gone/../out/a.txt", "out/../outside/a.txt"] {
            assert_every_mode_is_refused(&root, &root, name, &outside, why);
        }
        let [_, overwrite, _] = each_mode(Path::new(""), "out/../x.txt");
        let out = write_under(&root, &[overwrite]).unwrap_err();
        assert!(out.contains(why), "{out}");
    }

    /// `sub/link` leads nowhere until an entry makes `made`, and then
    /// `sub/link/../..` is the folder above the checkout. A later entry is
    /// judged as the path leads by then, and an edit judged before then,
    /// which is applied after, still goes where it was judged to land.
    #[cfg(unix)]
    #[test]
    fn a_folder_made_by_the_call_leads_no_write_out_of_the_boundary() {
        for mode in 0..3 {
            for made_first in [true, false] {
                let (_tmp, root) = checkout();
                std::os::unix::fs::symlink("../made", root.join("sub/link")).unwrap();
                let above = root.with_file_name("above.txt");
                std::fs::write(&above, "one\n").unwrap();
                let [_, make, _] = each_mode(Path::new(""), "made/y.txt");
                let mut files = each_mode(Path::new(""), "sub/link/../../above.txt")
                    .into_iter()
                    .skip(mode)
                    .take(1)
                    .chain([make])
                    .collect::<Vec<_>>();
                if made_first {
                    files.reverse();
                }
                let out = write_under(&root, &files).unwrap();
                assert_eq!(
                    out.contains("refusing write outside scope"),
                    made_first,
                    "{files:?}: {out}"
                );
                assert_eq!(
                    std::fs::read_to_string(&above).unwrap(),
                    "one\n",
                    "{files:?}"
                );
            }
        }
    }

    /// The system takes only a folder where a path ends in `/` or `/.`, so
    /// no file is made or changed there.
    #[cfg(unix)]
    #[test]
    fn a_path_that_ends_as_a_folder_writes_no_file() {
        let (_tmp, root) = checkout();
        for end in ["/", "/."] {
            for name in ["c.txt", "new.txt"] {
                for entry in each_mode(Path::new(""), format!("{name}{end}")) {
                    let out = write_under(&root, std::slice::from_ref(&entry)).unwrap_err();
                    assert!(!root.join("new.txt").exists(), "{entry}: {out}");
                    let held = std::fs::read_to_string(root.join("c.txt")).unwrap();
                    assert_eq!(held, "one\n", "{entry}: {out}");
                }
            }
        }
    }

    /// A line break in a name never starts a line of the answer.
    #[test]
    fn a_name_with_a_line_break_is_quoted_in_every_message() {
        let (_tmp, root) = checkout();
        let entry = each_mode(Path::new(""), "a\n## b.txt")[2].clone();
        let write = |root: Option<&Path>| {
            let mut args = serde_json::json!({ "files": [entry, entry] });
            if let Some(root) = root {
                args["root"] = root.to_str().unwrap().into();
            }
            tool_write(
                &args,
                &fresh_bloom(),
                WalkConfig::default(),
                None,
                &no_limit(),
            )
            .unwrap_err()
        };
        let no_root = crate::scope::ScopeError::NoServerRoot.to_string();
        for (root, why) in [
            (Some(root.as_path()), "names the same file as"),
            (Some(Path::new("no\n## root")), "must be an absolute path"),
            (None, no_root.as_str()),
        ] {
            let out = write(root);
            assert!(out.contains(why), "{out}");
            assert!(
                !out.contains("\n## b.txt") && !out.contains("\n## root"),
                "{out}"
            );
        }
    }

    #[test]
    fn unknown_mode_errors_per_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.rs");
        let args = serde_json::json!({
            "scope": dir.path().to_str().unwrap(),
            "files": [{"path": p.to_str().unwrap(), "mode": "bogus", "content": "x"}],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap_err();
        assert!(
            out.contains(
                "error: mode must be one of hash, h, overwrite, w, append, a, got \"bogus\""
            ),
            "expected unknown-mode error: {out}"
        );
    }

    #[test]
    fn mixed_batch_direct_success_survives_hash_failure() {
        let dir = tempfile::tempdir().unwrap();
        let ok = dir.path().join("ok.rs");
        let missing = dir.path().join("missing.rs");
        let args = serde_json::json!({
            "scope": dir.path().to_str().unwrap(),
            "files": [
                {"path": ok.to_str().unwrap(), "mode": "overwrite", "content": "fn ok(){}\n"},
                {"path": missing.to_str().unwrap(), "mode": "hash",
                 "edits": [{"start": "1:000", "content": "x"}]},
            ],
        });
        // hash task fails (file absent) but the overwrite succeeds, so the
        // call returns Ok with both sections rather than hard-failing.
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap();
        assert!(
            out.contains("created"),
            "direct write should report success: {out}"
        );
        assert!(
            out.contains("missing.rs"),
            "hash failure should be surfaced: {out}"
        );
        assert_eq!(std::fs::read_to_string(&ok).unwrap(), "fn ok(){}\n");
    }

    #[test]
    fn refuses_write_outside_scope() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let p = outside.path().join("escape.rs");
        let args = serde_json::json!({
            "scope": dir.path().to_str().unwrap(),
            "files": [{"path": p.to_str().unwrap(), "mode": "overwrite", "content": "x"}],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap_err();
        assert!(
            out.contains("outside scope"),
            "expected scope refusal: {out}"
        );
        assert!(!p.exists(), "out-of-scope path must not be written");
    }

    /// #515: a file as `scope` bounds the call's writes to that file. Its
    /// sibling is outside it, as a path outside a directory scope is.
    #[test]
    fn file_scope_allows_writing_that_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.rs");
        let sibling = dir.path().join("b.rs");
        std::fs::write(&file, "fn a() {}\n").unwrap();
        let args = serde_json::json!({
            "scope": file.to_str().unwrap(),
            "files": [
                {"path": file.to_str().unwrap(), "mode": "overwrite", "overwrite": true, "content": "fn a2() {}\n"},
                {"path": sibling.to_str().unwrap(), "mode": "overwrite", "content": "fn b() {}\n"},
            ],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "fn a2() {}\n");
        assert!(out.contains("outside scope"), "{out}");
        assert!(!sibling.exists(), "a write outside the file scope landed");
    }

    #[test]
    fn refuses_hash_write_outside_scope() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let p = outside.path().join("secret.rs");
        std::fs::write(&p, "secret\n").unwrap();
        // hash mode must honor the scope guard too — apply_batch does not
        // enforce containment, so a path traversing out of scope would write
        // an arbitrary existing file if the guard skipped hash entries.
        let args = serde_json::json!({
            "scope": dir.path().to_str().unwrap(),
            "files": [{"path": p.to_str().unwrap(), "mode": "hash",
                       "edits": [{"start": "1:000", "content": "hacked"}]}],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap_err();
        assert!(
            out.contains("outside scope"),
            "hash mode must honor the scope guard: {out}"
        );
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "secret\n",
            "out-of-scope file must be untouched"
        );
    }

    /// One entry per mode for the file `name` in `dir`, which holds `one`.
    fn each_mode(dir: &Path, name: impl AsRef<Path>) -> [Value; 3] {
        let path = dir.join(name);
        let anchor = Anchor::of(1, "one").to_string();
        [
            serde_json::json!({"path": path, "edits": [{"start": anchor, "content": "two"}]}),
            serde_json::json!({"path": path, "mode": "overwrite", "overwrite": true, "content": "two\n"}),
            serde_json::json!({"path": path, "mode": "append", "content": "two\n"}),
        ]
    }

    /// Every mode is refused with `why` when `dir`'s file `name` is written
    /// with `scope`, and the file at `file` still holds `one`.
    fn assert_every_mode_is_refused(scope: &Path, dir: &Path, name: &str, file: &Path, why: &str) {
        for entry in each_mode(dir, name) {
            let args = serde_json::json!({ "scope": scope, "files": [entry] });
            let out = tool_write(
                &args,
                &fresh_bloom(),
                WalkConfig::default(),
                None,
                &no_limit(),
            )
            .unwrap_err();
            assert!(out.contains(why), "{entry}: {out}");
            assert_eq!(std::fs::read_to_string(file).unwrap(), "one\n", "{entry}");
        }
    }

    /// A symlink inside the boundary that leads out of it, to a folder or to
    /// the file, lets no write through, in any mode.
    #[cfg(unix)]
    #[test]
    fn a_symlink_out_of_the_boundary_is_refused_in_every_mode() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let file = outside.path().join("a.txt");
        std::fs::write(&file, "one\n").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("out")).unwrap();
        std::os::unix::fs::symlink(&file, dir.path().join("link.txt")).unwrap();
        // Canonical, so the path as given starts with the boundary.
        let root = canonical::path(dir.path()).unwrap();
        let why = "refusing write outside scope";
        for name in ["out/a.txt", "link.txt"] {
            assert_every_mode_is_refused(&root, &root, name, &file, why);
        }
    }

    #[test]
    fn a_boundary_that_cannot_be_resolved_refuses_every_mode() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one\n").unwrap();
        let scope = dir.path().join("gone");
        let why = "scope unresolvable";
        assert_every_mode_is_refused(&scope, dir.path(), "a.txt", &file, why);
    }

    #[test]
    fn refusal_outside_launch_folder_names_root() {
        // #319: with neither `scope` nor `root`, the boundary is the server's
        // root. An absolute path outside it is refused, and the refusal must
        // name the parameter that moves the boundary.
        let server_root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let p = outside.path().join("probe.txt");
        let args = serde_json::json!({
            "files": [{"path": p.to_str().unwrap(), "mode": "overwrite", "content": "probe\n"}],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            Some(&ServerRoot::named(server_root.path())),
            &no_limit(),
        )
        .unwrap_err();
        assert!(
            out.contains("refusing write outside scope")
                && out.contains("pass root: <dir containing this path>"),
            "refusal must say to pass root: {out}"
        );
        assert!(!p.exists(), "out-of-scope path must not be written");

        // Following the advice writes the file.
        let args = serde_json::json!({
            "root": outside.path().to_str().unwrap(),
            "files": [{"path": p.to_str().unwrap(), "mode": "overwrite", "content": "probe\n"}],
        });
        tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "probe\n");
    }

    #[test]
    fn refusal_outside_explicit_scope_names_scope() {
        // An explicit `scope` wins over `root` as the boundary, so the advice
        // for it is a wider scope, not a root.
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let p = outside.path().join("escape.rs");
        let args = serde_json::json!({
            "scope": dir.path().to_str().unwrap(),
            "files": [{"path": p.to_str().unwrap(), "mode": "overwrite", "content": "x"}],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap_err();
        assert!(
            out.contains("pass a scope that contains this path"),
            "refusal under an explicit scope must say to widen it: {out}"
        );
    }

    /// Writes `src/x.rs` and `other/x.rs` in one call with `scope: "src"`,
    /// and checks that the call writes `dir/src/x.rs` and refuses
    /// `dir/other/x.rs`, `dir` being where the call should anchor `src`.
    /// `src` exists under the server's root too, so a boundary anchored
    /// there refuses the first write as outside scope.
    fn assert_src_scope_is_anchored_in(dir: &Path, root: Option<&Path>, server_root: &Path) {
        for d in [server_root, dir] {
            std::fs::create_dir_all(d.join("src")).unwrap();
        }
        std::fs::create_dir_all(dir.join("other")).unwrap();
        let mut args = serde_json::json!({
            "scope": "src",
            "files": [
                {"path": "src/x.rs", "mode": "overwrite", "content": "inside\n"},
                {"path": "other/x.rs", "mode": "overwrite", "content": "outside\n"},
            ],
        });
        if let Some(root) = root {
            args["root"] = root.to_str().unwrap().into();
        }
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            Some(&ServerRoot::named(server_root)),
            &no_limit(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("src/x.rs")).ok(),
            Some("inside\n".to_string()),
            "{out}"
        );
        assert!(out.contains("refusing write outside scope"), "{out}");
        assert!(!dir.join("other/x.rs").exists(), "{out}");
    }

    /// #409: a relative `scope` is anchored under the call's `root`, as every
    /// other tool anchors it, not under the server's root.
    #[test]
    fn relative_scope_is_anchored_under_root() {
        let server_root = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        assert_src_scope_is_anchored_in(root.path(), Some(root.path()), server_root.path());
    }

    #[test]
    fn relative_scope_without_root_is_anchored_under_the_server_root() {
        let server_root = tempfile::tempdir().unwrap();
        assert_src_scope_is_anchored_in(server_root.path(), None, server_root.path());
    }

    /// A relative `root` is refused for the whole call before the scope is
    /// read, so a relative scope never gets anchored under it.
    #[test]
    fn relative_scope_with_relative_root_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.rs");
        let args = serde_json::json!({
            "root": "relative/root",
            "scope": "src",
            "files": [{"path": p.to_str().unwrap(), "mode": "overwrite", "content": "x\n"}],
        });
        let err = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            Some(&ServerRoot::named(dir.path())),
            &no_limit(),
        )
        .unwrap_err();
        assert!(err.contains("must be an absolute path"), "{err}");
        assert!(!p.exists());
    }

    #[test]
    fn append_echoes_appended_region_with_correct_line_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("multi.log");
        std::fs::write(&p, "a\nb\nc\n").unwrap();
        let args = serde_json::json!({
            "scope": dir.path().to_str().unwrap(),
            "files": [{"path": p.to_str().unwrap(), "mode": "append", "content": "d\n"}],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap();
        // 3 pre-existing lines → the appended line is numbered 4, and only it is
        // echoed. Anchors come from before+content, not a post-write re-read.
        assert!(
            out.contains("echoing last 1 of 4 lines"),
            "echo summary should reflect pre-append count: {out}"
        );
        assert!(
            out.contains("4:"),
            "appended line should be hashlined as line 4: {out}"
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "a\nb\nc\nd\n");
    }

    /// One `tilth_write` call with `diff: true` on the files in `dir`.
    fn write_with_diff(dir: &Path, files: &Value) -> String {
        let args = serde_json::json!({
            "scope": dir.to_str().unwrap(),
            "diff": true,
            "files": files,
        });
        tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap()
    }

    /// A file that is not UTF-8 is text by the one rule, so an append
    /// numbers its lines from the file's real line count and the diff shows
    /// its earlier lines, each Latin-1 byte as U+FFFD. The file keeps its
    /// bytes.
    #[test]
    fn append_to_latin1_file_numbers_from_its_line_count() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("notes.txt");
        std::fs::write(&p, b"one\ncaf\xe9\nthree\n").unwrap();
        let out = write_with_diff(
            dir.path(),
            &serde_json::json!([{"path": p.to_str().unwrap(), "mode": "append", "content": "four\n"}]),
        );
        assert!(out.contains("echoing last 1 of 4 lines"), "{out}");
        assert!(out.contains("\n4:"), "the appended line is line 4: {out}");
        assert!(
            out.contains("- one\n- caf\u{fffd}\n- three\n+ one\n+ caf\u{fffd}\n"),
            "{out}"
        );
        assert_eq!(std::fs::read(&p).unwrap(), b"one\ncaf\xe9\nthree\nfour\n");
    }

    /// An append onto a Latin-1 line with no newline echoes the merged line
    /// as text, and writes only the appended bytes after the file's own.
    #[test]
    fn append_merging_onto_latin1_line_keeps_its_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("notes.txt");
        std::fs::write(&p, b"one\ncaf\xe9").unwrap();
        let out = write_with_diff(
            dir.path(),
            &serde_json::json!([{"path": p.to_str().unwrap(), "mode": "append", "content": "s\n"}]),
        );
        assert!(out.contains("echoing last 1 of 2 lines"), "{out}");
        assert!(out.contains("|caf\u{fffd}s\n"), "{out}");
        assert_eq!(std::fs::read(&p).unwrap(), b"one\ncaf\xe9s\n");
    }

    /// An overwrite's diff shows a Latin-1 file's earlier lines, and the file
    /// then holds exactly the new content.
    #[test]
    fn overwrite_diff_of_latin1_file_shows_its_old_lines() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("notes.txt");
        std::fs::write(&p, b"old caf\xe9\nold two\n").unwrap();
        let out = write_with_diff(
            dir.path(),
            &serde_json::json!([{
                "path": p.to_str().unwrap(), "mode": "overwrite", "overwrite": true, "content": "new\n",
            }]),
        );
        assert!(
            out.ends_with("--- before\n+++ after\n- old caf\u{fffd}\n- old two\n+ new"),
            "{out}"
        );
        assert_eq!(std::fs::read(&p).unwrap(), b"new\n");
    }

    /// A binary file has no text by the one rule: an append to one echoes
    /// no lines, and a diff names the binary side instead of showing it as
    /// empty. The file keeps its bytes.
    #[test]
    fn writes_to_binary_file_show_no_text_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("blob.bin");
        let ovr = dir.path().join("old.bin");
        std::fs::write(&app, b"\x89PNG\0\xff\n").unwrap();
        std::fs::write(&ovr, b"\x89PNG\0\xff\n").unwrap();
        let out = write_with_diff(
            dir.path(),
            &serde_json::json!([
                {"path": app.to_str().unwrap(), "mode": "append", "content": "tail\n"},
                {"path": ovr.to_str().unwrap(), "mode": "overwrite", "overwrite": true, "content": "text\n"},
            ]),
        );
        assert!(
            out.contains(
                "append: 5 bytes to a binary file, not echoed\n── diff ──\n--- before (binary)\n+++ after (binary)\n"
            ),
            "{out}"
        );
        assert!(
            out.ends_with("--- before (binary)\n+++ after\n+ text"),
            "{out}"
        );
        assert_eq!(std::fs::read(&app).unwrap(), b"\x89PNG\0\xff\ntail\n");
        assert_eq!(std::fs::read(&ovr).unwrap(), b"text\n");
    }

    // -- root parameter tests (issue #73) --

    #[test]
    fn root_param_anchors_relative_path_to_root_not_server_root() {
        // A relative path + explicit `root` must land under `root`, not the server root.
        let root_dir = tempfile::tempdir().unwrap();
        let root_path = root_dir.path();
        let args = serde_json::json!({
            "root": root_path.to_str().unwrap(),
            "files": [{
                "path": "relative/file.txt",
                "mode": "overwrite",
                "content": "hello root\n",
            }],
            "scope": root_path.to_str().unwrap(),
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .expect("create succeeds");
        let expected = root_path.join("relative/file.txt");
        assert!(
            expected.exists(),
            "file must be created under root: {}",
            expected.display()
        );
        assert_eq!(std::fs::read_to_string(&expected).unwrap(), "hello root\n");
        // Output must echo the resolved absolute path.
        let abs_str = canonical::path(&expected).unwrap();
        assert!(
            out.contains(&shown::path(&abs_str).to_string()),
            "output must echo resolved absolute path; got: {out}"
        );
    }

    #[test]
    fn root_param_absolute_path_unaffected_by_root() {
        // An absolute path must be used as-is regardless of `root`.
        let root_dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        let target = target_dir.path().join("abs.txt");
        let args = serde_json::json!({
            "root": root_dir.path().to_str().unwrap(),
            "files": [{
                "path": target.to_str().unwrap(),
                "mode": "overwrite",
                "content": "absolute\n",
            }],
            "scope": target_dir.path().to_str().unwrap(),
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .expect("create succeeds");
        assert!(
            target.exists(),
            "absolute path file must exist at its own location: {}",
            target.display()
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "absolute\n");
        // The absolute path must not be placed under root.
        assert!(
            !root_dir.path().join("abs.txt").exists(),
            "absolute path must not be placed under root"
        );
        // The output header must contain the target's absolute path.
        let abs_str = canonical::path(&target).unwrap();
        assert!(
            out.contains(&shown::path(&abs_str).to_string()),
            "output must echo resolved absolute path; got: {out}"
        );
    }

    #[test]
    fn result_contains_resolved_absolute_path() {
        // overwrite success output must include the resolved absolute path.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("check.txt");
        let args = serde_json::json!({
            "files": [{
                "path": p.to_str().unwrap(),
                "mode": "overwrite",
                "content": "content\n",
            }],
            "scope": dir.path().to_str().unwrap(),
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .expect("create succeeds");
        let abs_path = canonical::path(&p).unwrap();
        assert!(
            out.contains(&shown::path(&abs_path).to_string()),
            "output must echo resolved absolute path; got: {out}"
        );
    }

    #[test]
    fn root_relative_rejects_non_absolute_root() {
        // A relative `root` value must be rejected.
        let args = serde_json::json!({
            "root": "relative/root",
            "files": [{
                "path": "file.txt",
                "mode": "overwrite",
                "content": "x",
            }],
        });
        let err = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .expect_err("relative root must be rejected");
        assert!(
            err.contains("must be an absolute path"),
            "error must mention absolute path requirement; got: {err}"
        );
    }

    #[test]
    fn root_only_no_scope_write_succeeds_into_root() {
        // KNOWN HIGH (review on #158): `root` reaches path resolution
        // (resolve_write_path) but NOT the containment guard — `scope_root`
        // fell back to the server's directory whenever `scope` was omitted,
        // ignoring `root` entirely. Headline scenario: the server's root is
        // one directory (dirA), the caller passes `root` = a DIFFERENT
        // directory (dirB) plus a relative path under dirB, and supplies NO
        // `scope`. Before the fix, `scope_root` defaulted to dirA, the write
        // resolved into dirB (correctly, via resolve_write_path), and
        // `path_within_scope(dirB_path, dirA)` refused it — a false-positive
        // containment failure for a legitimate root-anchored write.
        let dir_a = tempfile::tempdir().expect("dirA tempdir");
        let dir_b = tempfile::tempdir().expect("dirB tempdir");

        let args = serde_json::json!({
            "root": dir_b.path().to_str().unwrap(),
            "files": [{
                "path": "nested/file.txt",
                "mode": "overwrite",
                "content": "root-only write\n",
            }],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            Some(&ServerRoot::named(dir_a.path())),
            &no_limit(),
        )
        .expect("root-only write (no scope) must succeed into root, not refuse");
        assert!(
            !out.contains("error: refusing write outside scope"),
            "root-only write must not be refused by the containment guard: {out}"
        );
        assert!(
            !out.contains("error: scope unresolvable"),
            "root-only write must not hit the scope-unresolvable branch: {out}"
        );

        let expected = dir_b.path().join("nested/file.txt");
        assert!(
            expected.exists(),
            "file must land under root (dirB), not under the server's root (dirA): {}",
            expected.display()
        );
        assert_eq!(
            std::fs::read_to_string(&expected).unwrap(),
            "root-only write\n"
        );
    }

    /// A relative path with no `root` lands under the server's root, never
    /// under the process's working directory.
    #[test]
    fn relative_path_without_root_lands_under_the_server_root() {
        let server_root = tempfile::tempdir().unwrap();
        let args = serde_json::json!({
            "files": [{ "path": "nested/new.txt", "mode": "overwrite", "content": "x\n" }],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            Some(&ServerRoot::named(server_root.path())),
            &no_limit(),
        )
        .unwrap();
        assert!(out.contains("created"), "{out}");
        assert!(server_root.path().join("nested/new.txt").exists());
    }

    /// With no root anywhere, a relative path has nowhere to land, and the
    /// result says why instead of writing under the process's directory.
    #[test]
    fn relative_path_without_any_root_is_refused() {
        let args = serde_json::json!({
            "files": [{ "path": "tilth-no-root-probe.txt", "mode": "overwrite", "content": "x\n" }],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap_err();
        assert!(
            out.contains("## tilth-no-root-probe.txt")
                && out.contains(&crate::scope::ScopeError::NoServerRoot.to_string()),
            "{out}"
        );
        assert!(!Path::new("tilth-no-root-probe.txt").exists());
    }

    // -- hash-mode root tests (issue #73) --

    #[test]
    fn hash_mode_root_anchors_relative_path() {
        // hash-mode relative path + explicit `root` → file lands under root,
        // output echoes the resolved absolute path.
        let root_dir = tempfile::tempdir().unwrap();
        let root_path = root_dir.path();
        let subdir = root_path.join("src");
        std::fs::create_dir(&subdir).unwrap();
        let content = "line one\nline two\n";
        let target = subdir.join("edit_me.rs");
        std::fs::write(&target, content).unwrap();

        let anchor = Anchor::of(1, "line one").to_string();

        let args = serde_json::json!({
            "root": root_path.to_str().unwrap(),
            "scope": root_path.to_str().unwrap(),
            "files": [{
                "path": "src/edit_me.rs",
                "mode": "hash",
                "edits": [{
                    "start": anchor,
                    "end": anchor,
                    "content": "line ONE"
                }]
            }]
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .expect("hash edit succeeds");

        assert!(
            target.exists(),
            "file must remain under root: {}",
            target.display()
        );
        let written = std::fs::read_to_string(&target).unwrap();
        assert!(
            written.contains("line ONE"),
            "edit must have applied: {written}"
        );
        let abs = canonical::path(&target).unwrap();
        assert!(
            out.contains(&shown::path(&abs).to_string()),
            "output must echo resolved absolute path; got: {out}"
        );
    }

    /// A hash edit over several lines whose start anchor, end anchor or both
    /// are stale fails the call at the first stale line and writes nothing.
    #[test]
    fn hash_mode_refuses_a_stale_anchor_at_either_end_of_a_range() {
        let text = "a\nb\nc\nd\n";
        let anchor = |line, text| Anchor::of(line, text).to_string();
        for (case, start, end, named) in [
            ("start", anchor(2, "stale"), anchor(3, "c"), 2),
            ("end", anchor(2, "b"), anchor(3, "stale"), 3),
            ("both", anchor(2, "stale"), anchor(3, "stale"), 2),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("f.txt");
            std::fs::write(&path, text).unwrap();
            let args = serde_json::json!({
                "scope": dir.path().to_str().unwrap(),
                "files": [{"path": path.to_str().unwrap(), "mode": "hash",
                           "edits": [{"start": start, "end": end, "content": "X"}]}],
            });
            let out = tool_write(
                &args,
                &fresh_bloom(),
                WalkConfig::default(),
                None,
                &no_limit(),
            )
            .unwrap_err();
            assert!(
                out.contains(&format!("Hash mismatch at line {named} (")),
                "{case}: {out}"
            );
            assert_eq!(out.matches("Hash mismatch").count(), 1, "{case}: {out}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text, "{case}");
        }
    }
}

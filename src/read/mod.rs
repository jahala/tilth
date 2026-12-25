pub(crate) mod ends;
mod fit;
pub mod outline;
mod print;
mod views;

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use crate::error::{Error, SectionFault, edit_distance, path_error};
use crate::format;
use crate::types::{ViewMode, estimate_tokens};
use ends::EndsCollector;
use outline::FileOutline;
use tilth_core::program::cache::OutlineCache;
use tilth_core::program::lang::refine_lang;
use tilth_core::program::outline::{heading_level, heading_text, parse_markdown};
use tilth_core::program::source::{
    OpenFile, STREAM_CHUNK, is_binary, read_chunks, strip_bom, strip_bom_bytes,
};
use tilth_core::program::{detection, shown};
use tilth_core::{
    FileType, Parsed, Unit, detect_file_type, detect_file_type_with_content, resolve_units,
};

pub(crate) const TOKEN_THRESHOLD: u64 = 6_000;
/// Minimum compression ratio required to prefer the outline over full content.
/// If `outline_tokens >= full_tokens * OUTLINE_MIN_COMPRESSION / 100`, the
/// outline saves too few tokens to be worth the information loss, so the full
/// file is returned instead. Integer arithmetic: 80 means 80%.
const OUTLINE_MIN_COMPRESSION: u64 = 80;

/// One read, as both doors ask it.
pub(crate) enum Request {
    /// One file, shown as `show` says.
    One {
        path: PathBuf,
        show: Show,
        /// Tokens the response may take; `None` prints it whole.
        budget: Option<u64>,
    },
    /// Up to 20 files in one `view`, which share `budget` fairly.
    Batch {
        paths: Vec<PathBuf>,
        view: View,
        budget: Option<u64>,
        /// When to stop reading further files, read from the clock by the door.
        deadline: Option<Instant>,
    },
}

/// What a read of one file shows.
pub(crate) enum Show {
    /// The whole file, and the "Related:" hint where it fits under what the
    /// view shows.
    View { view: View, related: Related },
    /// One line range or heading, whatever its size: its first lines that
    /// fit the budget.
    /// `anchors` prefixes each line with its hash anchor, for `tilth_write`.
    Section { range: String, anchors: bool },
    /// Up to 20 line ranges or headings, sharing the budget in the order given.
    Sections { ranges: Vec<String>, anchors: bool },
}

/// How a read shows a whole file.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum View {
    /// The whole file when it is small or fits, else its outline. `anchors`
    /// prefixes each line of the whole file with its hash anchor.
    Auto { anchors: bool },
    /// The whole file when it is at most `cap` bytes, else its outline under
    /// a banner.
    Full { cap: u64, anchors: bool },
    /// A code file's declaration lines, with hash anchors.
    Signature,
    /// A code file without plain comments, debug logs and extra blank lines.
    Stripped,
}

/// How the "Related:" hint names the files a file imports, if the read asks
/// for one.
#[derive(PartialEq, Eq)]
pub(crate) enum Related {
    Off,
    /// By the path they were found at.
    AsRead,
    RelativeTo(PathBuf),
}

/// What a read found in one file, before it is printed.
pub(crate) struct FileAnswer {
    head: Head,
    body: Body,
}

/// What a header says of the file.
struct Head {
    path: PathBuf,
    /// The file's length.
    bytes: u64,
    lines: u32,
    lossy: bool,
}

/// What a read holds of one file, so it can print without reading it again.
enum Body {
    /// A directory: a line per entry.
    Listing(Vec<String>),
    /// An empty file, or a pipe, socket or device.
    Empty,
    Binary {
        mime: &'static str,
    },
    /// A generated or minified file, shown by its header in this mode.
    Bare(ViewMode),
    /// The line ranges asked for, in the order given, each line under its
    /// number, or its hash anchor where `anchors` is set.
    Ranges {
        blocks: Vec<Block>,
        anchors: bool,
    },
    /// A full read within its cap: the file's lines at any budget.
    Whole(Whole),
    /// A full read over its cap: the outline, under a banner.
    OverCap {
        cap: u64,
        outline: FileOutline,
    },
    /// A file small enough to show whole where it fits. Where it does not,
    /// a smart view shows its outline (see [`FileAnswer::add_outline`]), and
    /// without one the start of it.
    Small {
        whole: Whole,
        outline: Option<Outlined>,
    },
    /// A file large enough to outline. `whole` is held where the file was
    /// read whole, for when the outline saves too little.
    Large {
        outline: Outlined,
        whole: Option<Whole>,
    },
    /// A code file with nothing for the view it was to show in: whole where
    /// it fits, else the start of it.
    Unoutlined(Whole),
    /// A code file's text and what it declares, for the signature view.
    Signature {
        text: String,
        outline: Arc<tilth_core::Outline>,
    },
    /// A code file's text without its byte-order mark, and the lines the
    /// stripped view leaves out.
    Stripped {
        text: String,
        skip: HashSet<u32>,
    },
}

/// A file's text as the full view prints it.
struct Whole {
    text: String,
    /// Prefix each line with its hash anchor.
    anchors: bool,
}

/// An outline and the header mode it shows under: keys for structured
/// data.
struct Outlined {
    outline: FileOutline,
    mode: ViewMode,
}

/// What a batch read found, file by file, in the order asked.
pub(crate) struct Batch {
    files: Vec<Result<FileAnswer, (PathBuf, Error)>>,
    /// How many files were asked for: more than `files` holds when the
    /// deadline stopped the batch.
    asked: usize,
}

/// What a read found, before it is printed, with how its request asks it
/// shown.
pub(crate) enum Answer<'r> {
    One {
        file: FileAnswer,
        /// The local imports the "Related:" hint names, in import order;
        /// none where the budget leaves the hint no room.
        related: Vec<Unit>,
        show: &'r Show,
        budget: Option<u64>,
    },
    Batch {
        batch: Batch,
        budget: Option<u64>,
    },
}

/// The text that answers `request`, cut to its budget: [`answer`], then
/// [`print`].
pub(crate) fn read(request: &Request, cache: &OutlineCache) -> Result<String, Error> {
    answer(request, cache).map(|answer| print(&answer))
}

/// Answer `request`. Every read of the disk happens here, each file once;
/// none happens in [`print`].
pub(crate) fn answer<'r>(request: &'r Request, cache: &OutlineCache) -> Result<Answer<'r>, Error> {
    Ok(match request {
        Request::One { path, show, budget } => {
            let mut file = answer_one(path, show, cache)?;
            let mut related = Vec::new();
            if let Show::View {
                view,
                related: hint,
            } = show
            {
                let over = |budget| !print::fits(&file, budget);
                if file.is_small(*view) && budget.is_some_and(over) {
                    file.add_outline(cache);
                }
                let room = |budget| print::takes_hint(&file, budget);
                if *hint != Related::Off && budget.is_none_or(room) {
                    related = related_units(path, cache);
                }
            }
            Answer::One {
                file,
                related,
                show,
                budget: *budget,
            }
        }
        Request::Batch {
            paths,
            view,
            budget,
            deadline,
        } => Answer::Batch {
            batch: answer_batch(paths, *view, *budget, *deadline, cache),
            budget: *budget,
        },
    })
}

/// The text of `answer`, cut to its budget.
pub(crate) fn print(answer: &Answer) -> String {
    match answer {
        Answer::One {
            file,
            related,
            show,
            budget,
        } => print::one(file, related, show, *budget),
        Answer::Batch { batch, budget } => print::batch(batch, *budget),
    }
}

/// Read one file once, into what `show` needs to print.
fn answer_one(path: &Path, show: &Show, cache: &OutlineCache) -> Result<FileAnswer, Error> {
    match show {
        Show::View { view, .. } => answer_view(path, *view, cache),
        Show::Section { range, anchors } => answer_section(path, range, *anchors),
        Show::Sections { ranges, anchors } => {
            let ranges: Vec<&str> = ranges.iter().map(String::as_str).collect();
            answer_ranges(path, &ranges, *anchors)
        }
    }
}

/// Read each file of a batch once, until `deadline`, into what it needs to
/// print in any share of `budget`.
fn answer_batch(
    paths: &[PathBuf],
    view: View,
    budget: Option<u64>,
    deadline: Option<Instant>,
    cache: &OutlineCache,
) -> Batch {
    let mut files = Vec::with_capacity(paths.len());
    for path in paths {
        // The deadline is checked between files, so a single massive file can
        // still exceed it. The per-request timeout (handle_tool_call) catches
        // that case.
        if deadline.is_some_and(|end| Instant::now() > end) {
            break;
        }
        files.push(answer_view(path, view, cache).map_err(|e| (path.clone(), e)));
    }
    let asked = paths.len();
    let mut batch = Batch { files, asked };
    let over = |budget| !print::batch_fits(&batch, budget);
    let small = |file: &FileAnswer| file.is_small(view);
    if batch.files.iter().flatten().any(small) && budget.is_some_and(over) {
        for file in batch.files.iter_mut().flatten() {
            file.add_outline(cache);
        }
    }
    batch
}

/// Read `path` once, into what `view` prints.
fn answer_view(path: &Path, view: View, cache: &OutlineCache) -> Result<FileAnswer, Error> {
    match view {
        View::Auto { anchors } => answer_file(path, None, anchors, cache),
        View::Full { cap, anchors } => answer_file(path, Some(cap), anchors, cache),
        View::Signature => views::signature(path, cache),
        View::Stripped => views::stripped(path, cache),
    }
}

/// The answer `body` of `path`.
fn answered(path: &Path, bytes: u64, lines: u32, body: Body) -> FileAnswer {
    let head = Head {
        path: path.to_path_buf(),
        bytes,
        lines,
        lossy: false,
    };
    FileAnswer { head, body }
}

impl FileAnswer {
    fn decoded(mut self, lossy: bool) -> Self {
        self.head.lossy = lossy;
        self
    }

    /// Whether the file shows whole in `view` for being small, so may need
    /// an outline to show where it does not fit. Only a smart view chooses.
    fn is_small(&self, view: View) -> bool {
        matches!((&self.body, view), (Body::Small { .. }, View::Auto { .. }))
    }

    /// Gives a small file, which was read to show whole, the outline that
    /// shows where a budget does not hold it.
    fn add_outline(&mut self, cache: &OutlineCache) {
        let Body::Small { whole, outline } = &mut self.body else {
            return;
        };
        let path = &self.head.path;
        let file_type = detect_file_type_with_content(path, &whole.text);
        let text = strip_bom(&whole.text);
        let code = declared(cache, path, file_type, text);
        *outline = FileOutline::of(file_type, usize::MAX, code, || {
            outline::generate(path, file_type, text, usize::MAX).into()
        })
        .map(|outline| Outlined::of(file_type, outline));
    }
}

impl Outlined {
    fn of(file_type: FileType, outline: FileOutline) -> Self {
        let mode = match file_type {
            FileType::StructuredData => ViewMode::Keys,
            _ => ViewMode::Outline,
        };
        Self { outline, mode }
    }
}

/// The answer of an empty file, and of a pipe, socket or device.
fn empty(path: &Path) -> FileAnswer {
    answered(path, 0, 0, Body::Empty)
}

/// The answer of a directory, an empty file, or a pipe, socket or device,
/// none of which has lines to show; `None` for a file that has.
fn without_lines(path: &Path) -> Result<Option<FileAnswer>, Error> {
    let meta = fs::metadata(path).map_err(|e| path_error(path, e))?;
    if meta.is_dir() {
        let entries = list_directory(path)?;
        return Ok(Some(answered(path, 0, 0, Body::Listing(entries))));
    }
    // An empty file prints its header only, before its section or its
    // permissions are looked at. So does a pipe, socket or device, which
    // has no fixed contents.
    if !meta.is_file() || meta.len() == 0 {
        return Ok(Some(empty(path)));
    }
    Ok(None)
}

/// One line range or heading of `path`: a directory lists, and an empty
/// file shows as empty, before the range is looked at.
fn answer_section(path: &Path, range: &str, anchors: bool) -> Result<FileAnswer, Error> {
    without_lines(path)?.map_or_else(|| answer_ranges(path, &[range], anchors), Ok)
}

/// The line ranges or headings `ranges` of `path`.
fn answer_ranges(path: &Path, ranges: &[&str], anchors: bool) -> Result<FileAnswer, Error> {
    Ok(match collect_blocks(path, ranges)? {
        Some((blocks, head)) => FileAnswer {
            head,
            body: Body::Ranges { blocks, anchors },
        },
        None => empty(path),
    })
}

/// The text of `path` by [`into_text`], its byte length and whether decoding
/// replaced any bytes, for a view that reshapes the whole file. `None` for a file with
/// no text to reshape: an empty or a binary file, or a pipe, socket or
/// device, which [`default_view`] shows. It opens and fails the way
/// [`answer_file`] does.
///
/// [`into_text`]: tilth_core::program::source::into_text
fn read_text(path: &Path) -> Result<Option<(String, u64, bool)>, Error> {
    let Some(mut file) = open_file(path)?.filter(|file| !file.is_empty()) else {
        return Ok(None);
    };
    let bytes = file.read_all().map_err(|e| path_error(path, e))?;
    let lossy = invalid_utf8(&bytes);
    Ok(tilth_core::program::source::into_text(bytes).map(|text| (text, file.len(), lossy)))
}

/// The default view of `path`, for the signature and stripped views of a
/// file they do not reshape: one that is not code, or has no text.
fn default_view(path: &Path, cache: &OutlineCache) -> Result<FileAnswer, Error> {
    answer_view(path, View::Auto { anchors: false }, cache)
}

/// Whether `outline` is meaningfully smaller than the `tokens` of the
/// full file. If not, the full file is the better view: the same token cost
/// with less information is strictly worse and forces a second read.
fn outline_saves_enough(outline: &str, tokens: u64) -> bool {
    estimate_tokens(outline.len() as u64) < tokens * OUTLINE_MIN_COMPRESSION / 100
}

/// Read `path` once into what its view needs, in three steps, each for the
/// files the one before leaves: a file shown by its header, one shown by its
/// first and last lines, and one read whole.
///
/// `full_cap` asks for the whole file when it is at most that many bytes
/// ([`Config::full_size_cap`](crate::config::Config::full_size_cap)); a
/// file over the cap gets its outline under a banner instead. `None` lets
/// the smart view choose.
fn answer_file(
    path: &Path,
    full_cap: Option<u64>,
    anchors: bool,
    cache: &OutlineCache,
) -> Result<FileAnswer, Error> {
    if let Some(answer) = without_lines(path)? {
        return Ok(answer);
    }

    // From here on, everything describes the file this handle reads: its
    // size, its emptiness and the mtime its outline is cached under, even if
    // a rename replaced the path after the metadata call above.
    let Some(mut file) = open_file(path)?.filter(|file| !file.is_empty()) else {
        return Ok(empty(path));
    };
    let byte_len = file.len();
    let mtime = file.metadata().modified().unwrap_or(SystemTime::UNIX_EPOCH);

    let failed = |e| path_error(path, e);
    let mut reader = file.reader().map_err(failed)?;
    let head = detection::read_head(&mut reader).map_err(failed)?;
    if let Some(answer) = by_header(path, byte_len, &head, &mut reader).map_err(failed)? {
        return Ok(answer);
    }
    let bytes = match by_ends(path, byte_len, &head, &mut reader, full_cap).map_err(failed)? {
        ByEnds::Answer(answer) => return Ok(answer),
        ByEnds::Whole(bytes) => bytes,
        ByEnds::Unread => file.read_all().map_err(failed)?,
    };
    Ok(read_whole_file(
        path, bytes, mtime, full_cap, anchors, cache,
    ))
}

/// The answer of a binary, generated or minified file of `byte_len` bytes,
/// which shows its header alone; `None` for any other. `head` is the start of
/// the file and `rest` reads on from there.
///
/// The checks look only at the head, so a file they settle costs that small
/// read and a streamed line count: a multi-gigabyte binary or bundle is never
/// held in memory.
fn by_header(
    path: &Path,
    byte_len: u64,
    head: &[u8],
    rest: impl Read,
) -> io::Result<Option<FileAnswer>> {
    if is_binary(head) {
        return Ok(Some(binary(path, byte_len)));
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let mode = if detection::is_generated_by_name(name) || detection::is_generated_by_content(head)
    {
        ViewMode::Generated
    } else if detection::is_minified_by_name(name)
        // By the newline density of the head, for big files.
        || (byte_len >= detection::MINIFIED_CHECK_THRESHOLD
            && detection::is_minified_by_content(head))
    {
        ViewMode::Minified
    } else {
        return Ok(None);
    };
    let mut counter = LineCounter::default();
    let lossy = stream(head, rest, |chunk| {
        counter.feed(chunk);
        ControlFlow::Continue(())
    })?;
    let answer = answered(path, byte_len, counter.lines(), Body::Bare(mode));
    Ok(Some(answer.decoded(lossy)))
}

/// The answer of a binary file.
fn binary(path: &Path, byte_len: u64) -> FileAnswer {
    let mime = format::mime_from_ext(path);
    answered(path, byte_len, 0, Body::Binary { mime })
}

/// What streaming a file into its first and last lines settled.
enum ByEnds {
    Answer(FileAnswer),
    /// The file has no more lines than its view shows, so these are all its
    /// bytes, and it is shown as a file read whole.
    Whole(Vec<u8>),
    /// The file is still to be read whole: it is not shown by its ends, or
    /// they save too little (see [`outline_saves_enough`]).
    Unread,
}

/// The answer of a log, CSV or unknown-type file that gets its outline, which
/// shows only its first and last lines and its line count. It streams into
/// them, so however large it is, only the lines shown are held. The arguments
/// are those of [`by_header`] and [`answer_file`].
fn by_ends(
    path: &Path,
    byte_len: u64,
    head: &[u8],
    rest: impl Read,
    full_cap: Option<u64>,
) -> io::Result<ByEnds> {
    let view = match outline::View::of(detect_file_type(path)) {
        outline::View::Ends(view) if is_outlined(byte_len, full_cap) => view,
        _ => return Ok(ByEnds::Unread),
    };

    // The views see the text without its byte-order mark.
    let (mark, unmarked) = head.split_at(head.len() - strip_bom_bytes(head).len());
    let mut collector = EndsCollector::new(view.shape());
    let lossy = stream(unmarked, rest, |chunk| {
        collector.feed(chunk);
        ControlFlow::Continue(())
    })?;
    let ends = match collector.finish().into_whole() {
        Ok(mut text) => {
            text.splice(..0, mark.iter().copied());
            return Ok(ByEnds::Whole(text));
        }
        Err(ends) => ends,
    };

    // The mark holds no line break, and this file has more lines than the
    // view shows, so the count without it is the file's.
    let line_count = u32::try_from(ends.total()).unwrap_or(u32::MAX);
    let outline = view.generate(&ends, is_capped(byte_len, full_cap));
    let saves_enough = outline_saves_enough(&outline, estimate_tokens(byte_len));
    let outline = FileOutline::Text(outline.into());
    let body = match full_cap {
        Some(cap) => Body::OverCap { cap, outline },
        None if saves_enough => Body::Large {
            outline: Outlined {
                outline,
                mode: ViewMode::Outline,
            },
            whole: None,
        },
        None => return Ok(ByEnds::Unread),
    };
    let answer = answered(path, byte_len, line_count, body);
    Ok(ByEnds::Answer(answer.decoded(lossy)))
}

/// Whether a file of `byte_len` bytes is too large to show whole: over its
/// cap in a full read, over [`TOKEN_THRESHOLD`] in the smart view.
fn is_outlined(byte_len: u64, full_cap: Option<u64>) -> bool {
    full_cap.map_or_else(
        || estimate_tokens(byte_len) > TOKEN_THRESHOLD,
        |cap| byte_len > cap,
    )
}

/// Whether a file's outline lists at most `outline::OUTLINE_CAP` entries: one
/// a full read shows for a file over its cap, and that of a file over the size
/// limit search and the parse cache skip.
fn is_capped(byte_len: u64, full_cap: Option<u64>) -> bool {
    full_cap.is_some() || byte_len > tilth_core::program::source::MAX_FILE_SIZE
}

/// The answer of a file whose bytes are all of `bytes`, last changed at
/// `mtime`. The other arguments are those of [`answer_file`].
fn read_whole_file(
    path: &Path,
    bytes: Vec<u8>,
    mtime: SystemTime,
    full_cap: Option<u64>,
    anchors: bool,
    cache: &OutlineCache,
) -> FileAnswer {
    let byte_len = bytes.len() as u64;
    let lossy = invalid_utf8(&bytes);
    // The head was not binary, so the bytes are text, unless the file was
    // rewritten since the head was read.
    let Some(text) = tilth_core::program::source::into_text(bytes) else {
        return binary(path, byte_len);
    };
    // Decoding leaves every line break where it was.
    let line_count = count_lines(text.as_bytes());
    let whole = Whole { text, anchors };
    let body = if is_outlined(byte_len, full_cap) {
        outlined(path, whole, byte_len, mtime, full_cap, cache)
    } else if full_cap.is_some() {
        Body::Whole(whole)
    } else {
        let outline = None;
        Body::Small { whole, outline }
    };
    answered(path, byte_len, line_count, body).decoded(lossy)
}

/// The outline of a file too large to show `whole`, by its file type. The
/// arguments are those of [`read_whole_file`].
fn outlined(
    path: &Path,
    whole: Whole,
    byte_len: u64,
    mtime: SystemTime,
    full_cap: Option<u64>,
    cache: &OutlineCache,
) -> Body {
    let file_type = detect_file_type_with_content(path, &whole.text);
    // The outline parses the file without its byte-order mark, as search
    // does; the full view prints the bytes as they are, because its hash
    // anchors must match what `tilth_write` reads from disk.
    let text = strip_bom(&whole.text);
    let code = declared(cache, path, file_type, text);
    let max_lines = outline::max_lines(is_capped(byte_len, full_cap));
    let outline = FileOutline::of(file_type, max_lines, code, || {
        cache.text_outline(path, mtime, max_lines, |max_lines| {
            outline::generate(path, file_type, text, max_lines)
        })
    });
    match (full_cap, outline) {
        // The whole of a very large file would blow up the MCP client's
        // timeout and memory, so one without an outline shows its ends.
        (Some(cap), outline) => Body::OverCap {
            cap,
            outline: outline.unwrap_or_else(|| FileOutline::ends_of(text)),
        },
        (None, Some(outline)) => Body::Large {
            outline: Outlined::of(file_type, outline),
            whole: Some(whole),
        },
        (None, None) => Body::Unoutlined(whole),
    }
}

/// What `text`, the file at `path`, declares, when it is code.
fn declared(
    cache: &OutlineCache,
    path: &Path,
    file_type: FileType,
    text: &str,
) -> Option<Arc<tilth_core::Outline>> {
    match file_type {
        FileType::Code(lang) => cache.outline(path, text, lang),
        _ => None,
    }
}

/// The local imports of `path` that the "Related:" hint names, when it is
/// large enough to be outlined.
fn related_units(path: &Path, cache: &OutlineCache) -> Vec<Unit> {
    if !would_outline(path) {
        return Vec::new();
    }
    resolve_related_units(path, cache)
}

/// The local units a code file's imports name (see [`resolve_units`]),
/// read through `cache`'s parsed tree so an outlined read does not parse
/// the file a second time. A Rust file's `mod` declarations count as
/// imports of their files. Returns empty for non-code files, files with no
/// imports, or when all imports are external.
fn resolve_related_units(file_path: &Path, cache: &OutlineCache) -> Vec<Unit> {
    // The path alone says whether a file is code, so a log or data file of
    // any size is never read just to find it names no imports.
    let FileType::Code(lang) = detect_file_type(file_path) else {
        return Vec::new();
    };
    if let Some(parsed) = cache.parsed(file_path) {
        return resolve_units(file_path, &parsed);
    }
    // The cache holds no tree for this file (no grammar, or over its size
    // cap): read it and parse here.
    let Ok(Some(content)) = tilth_core::program::source::read_source(file_path) else {
        return Vec::new();
    };
    let lang = refine_lang(lang, file_path, &content);
    Parsed::new(content, lang).map_or_else(Vec::new, |parsed| resolve_units(file_path, &parsed))
}

/// Would this file produce an outline (rather than full content) in default read mode?
fn would_outline(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| !m.is_dir() && estimate_tokens(m.len()) > TOKEN_THRESHOLD)
}

/// Lines in `buf`, counted the way `wc -l` does, plus a final line that has
/// no newline. A newline ends a line, so a newline-terminated file has as
/// many lines as newlines. Counting newlines + 1 made every such file one
/// line longer than it is, and let a section past the last line succeed
/// with an empty body.
pub(crate) fn count_lines(buf: &[u8]) -> u32 {
    let mut counter = LineCounter::default();
    counter.feed(buf);
    counter.lines()
}

/// [`count_lines`] over input that arrives in pieces: feed it the bytes in
/// order, then ask for [`lines`](Self::lines). One home for the rule, whether
/// the file is in memory or streamed.
#[derive(Default)]
pub(crate) struct LineCounter {
    newlines: usize,
    last: Option<u8>,
}

impl LineCounter {
    pub(crate) fn feed(&mut self, chunk: &[u8]) {
        self.feed_counted(chunk, memchr::memchr_iter(b'\n', chunk).count());
    }

    /// [`feed`](Self::feed) for a caller that has already counted the
    /// `newlines` in `piece`, so the piece is not scanned again.
    fn feed_counted(&mut self, piece: &[u8], newlines: usize) {
        self.newlines += newlines;
        if let Some(&last) = piece.last() {
            self.last = Some(last);
        }
    }

    /// The line breaks fed so far.
    fn newlines(&self) -> usize {
        self.newlines
    }

    pub(crate) fn lines(&self) -> u32 {
        let unterminated = usize::from(self.last.is_some_and(|b| b != b'\n'));
        u32::try_from(self.newlines + unterminated).unwrap_or(u32::MAX)
    }
}

/// Hand `head`, then the bytes `rest` yields, to `each` in order, until the
/// input ends or `each` breaks. This is the one streamed pass of the read
/// paths: `head` is what a caller already holds of the file, and the rest
/// streams through one buffer, so a pass that keeps only what it needs
/// never holds the file in memory. Returns whether the bytes seen were invalid UTF-8.
fn stream(
    head: &[u8],
    rest: impl Read,
    mut each: impl FnMut(&[u8]) -> ControlFlow<()>,
) -> io::Result<bool> {
    let mut check = Utf8Check::default();
    let mut feed = |chunk: &[u8]| {
        check.feed(chunk);
        each(chunk)
    };
    if feed(head).is_continue() {
        let mut buf = vec![0u8; STREAM_CHUNK];
        read_chunks(rest, &mut buf, feed)?;
    }
    Ok(check.lossy())
}

fn invalid_utf8(bytes: &[u8]) -> bool {
    bytes
        .utf8_chunks()
        .next()
        .is_some_and(|part| !part.invalid().is_empty())
}

/// Hash edits require the entire file to be valid, even for a read of one line.
/// Keep only an unfinished character across chunks, never a whole line.
#[derive(Default)]
struct Utf8Check {
    pending: Vec<u8>,
    invalid: bool,
}

impl Utf8Check {
    fn feed(&mut self, mut bytes: &[u8]) {
        if self.invalid {
            return;
        }
        while !self.pending.is_empty() {
            let Some((&next, rest)) = bytes.split_first() else {
                return;
            };
            self.pending.push(next);
            bytes = rest;
            if !invalid_utf8(&self.pending) {
                self.pending.clear();
            } else if self.pending.len() == 4 {
                self.invalid = true;
                return;
            }
        }
        if let Some(part) = bytes.utf8_chunks().next() {
            if part.valid().len() + part.invalid().len() < bytes.len() {
                self.invalid = true;
            } else {
                self.pending.extend_from_slice(part.invalid());
            }
        }
    }

    fn lossy(&self) -> bool {
        self.invalid || !self.pending.is_empty()
    }
}

/// Open `path` through [`OpenFile`], the one open path of every read, with
/// its errors mapped through [`path_error`]. `None` for a pipe, socket or
/// device, which has no fixed contents and shows as empty.
fn open_file(path: &Path) -> Result<Option<OpenFile>, Error> {
    OpenFile::open(path).map_err(|e| path_error(path, e))
}

/// Resolve a heading address to a line range in a markdown file.
/// Returns `(start_line, end_line)` as 1-indexed inclusive range.
/// Returns `None` if heading not found.
///
/// Walks the `tree-sitter-md` `section` tree: each ATX heading owns a
/// `section` node spanning from the heading line through the line before
/// the next same-or-higher-level heading (sub-headings nest as child
/// sections and don't terminate the parent). Headings inside fenced /
/// indented code blocks aren't emitted as `atx_heading` nodes, so the
/// fence-state tracking the previous hand-rolled scanner needed is now
/// the parser's responsibility.
fn resolve_heading(content: &str, heading: &str) -> Option<(usize, usize)> {
    let heading_trimmed = heading.trim_end();
    let query_level = heading_trimmed.chars().take_while(|&c| c == '#').count();
    if query_level == 0 || query_level > 6 {
        return None;
    }
    // Normalise the query the same way `heading_text` normalises an
    // `atx_heading` node — strip leading `#`s, surrounding whitespace,
    // and any ATX-close `#`s — so `## Foo`, `## Foo ##`, and `##  Foo`
    // all match the same node.
    let query_text = heading_trimmed[query_level..]
        .trim()
        .trim_end_matches('#')
        .trim();
    if query_text.is_empty() {
        return None;
    }

    let tree = parse_markdown(content)?;
    let lines: Vec<&str> = content.lines().collect();

    let level = query_level as u8;
    find_section(tree.root_node(), &lines, level, query_text)
}

/// Recursive section-tree walk for `resolve_heading`. Returns the first
/// section whose `atx_heading` matches `(level, text)`.
fn find_section(
    node: tree_sitter::Node,
    lines: &[&str],
    target_level: u8,
    target_text: &str,
) -> Option<(usize, usize)> {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "section" => {
                if let Some(hit) = match_section(child, lines, target_level, target_text) {
                    return Some(hit);
                }
                if let Some(hit) = find_section(child, lines, target_level, target_text) {
                    return Some(hit);
                }
            }
            // The parser owns these — no headings hide inside.
            "fenced_code_block" | "indented_code_block" | "html_block" => {}
            _ => {
                if let Some(hit) = find_section(child, lines, target_level, target_text) {
                    return Some(hit);
                }
            }
        }
    }
    None
}

fn match_section(
    section: tree_sitter::Node,
    lines: &[&str],
    target_level: u8,
    target_text: &str,
) -> Option<(usize, usize)> {
    let mut cursor = section.walk();
    let heading = section
        .children(&mut cursor)
        .find(|c| c.kind() == "atx_heading")?;
    if heading_level(heading) != Some(target_level) {
        return None;
    }
    if heading_text(heading, lines) != target_text {
        return None;
    }
    let start_line = heading.start_position().row + 1;
    let end_line = section_end_line(section);
    Some((start_line, end_line))
}

/// 1-indexed inclusive last line of a tree-sitter `section` node.
/// `end_position` is exclusive; col 0 means we landed on the next line's
/// row, so the section's last line is `end.row` itself.
fn section_end_line(section: tree_sitter::Node) -> usize {
    let end = section.end_position();
    if end.column == 0 {
        end.row
    } else {
        end.row + 1
    }
}

/// Return up to `top_n` markdown headings ranked by edit distance to `query`.
///
/// Used when a heading lookup misses — agents typo'd anchors, or the heading
/// renamed since they last read. Returning the closest matches lets them
/// retry with the right anchor without re-reading the whole file.
///
/// Walks `atx_heading` nodes from `tree-sitter-md`, which by construction
/// covers `CommonMark` §4.6 (1–6 `#`s followed by space/EOL) and excludes
/// headings inside fenced or indented code blocks. `Setext` headings
/// (`Title\n===`) are silently ignored — see `find_defs_markdown_buf` for
/// the same trade-off; the block grammar puts them at document scope so
/// span computation doesn't apply.
///
/// Caveat on ranking: Levenshtein favours candidates of similar length to
/// the query, so very short queries against long headings can rank tighter
/// matches first; this is acceptable for a hint and aligned with the rest
/// of the project's `edit_distance` use.
fn suggest_headings(content: &str, query: &str, top_n: usize) -> Vec<String> {
    let q_text = query.trim_end().trim_start_matches('#').trim();
    if q_text.is_empty() {
        return Vec::new();
    }
    let q_lower = q_text.to_ascii_lowercase();

    let Some(tree) = parse_markdown(content) else {
        return Vec::new();
    };
    let lines: Vec<&str> = content.lines().collect();

    let mut scored: Vec<(usize, String)> = Vec::new();
    collect_atx_headings(tree.root_node(), &lines, &q_lower, &mut scored);
    scored.sort_by_key(|(d, _)| *d);
    scored.into_iter().take(top_n).map(|(_, h)| h).collect()
}

/// Recursively collect `atx_heading` nodes scored by edit distance to
/// `q_lower`. Code blocks are skipped — the grammar already guarantees
/// no `atx_heading` nests inside them, but we elide the recursion to
/// avoid walking large fenced bodies.
fn collect_atx_headings(
    node: tree_sitter::Node,
    lines: &[&str],
    q_lower: &str,
    out: &mut Vec<(usize, String)>,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "atx_heading" => {
                let h_text = heading_text(child, lines);
                // Strip kramdown attr blocks before scoring (e.g. `## Foo {#id}`).
                let h_clean = h_text.split('{').next().unwrap_or(&h_text).trim();
                if h_clean.is_empty() {
                    continue;
                }
                let dist = edit_distance(q_lower, &h_clean.to_ascii_lowercase());
                let row = child.start_position().row;
                let line_text = lines.get(row).copied().unwrap_or("").trim_end().to_string();
                out.push((dist, line_text));
            }
            "fenced_code_block" | "indented_code_block" | "html_block" => {}
            _ => collect_atx_headings(child, lines, q_lower, out),
        }
    }
}

/// Resolve a single range string (line range like "45-89", line number like
/// "45", or heading like "## Architecture") to a 1-indexed inclusive
/// `(start, end)` pair.
fn resolve_range(content: &str, range: &str) -> Result<(usize, usize), Error> {
    if range.starts_with('#') {
        resolve_heading(content, range).ok_or_else(|| Error::InvalidSection {
            section: range.to_string(),
            reason: SectionFault::NoHeading {
                closest: suggest_headings(content, range, 5),
            },
        })
    } else {
        line_range(range)
    }
}

/// A line range or line number, or the error that names the accepted forms.
fn line_range(range: &str) -> Result<(usize, usize), Error> {
    parse_range(range).ok_or_else(|| Error::InvalidSection {
        section: range.to_string(),
        reason: SectionFault::Malformed,
    })
}

/// One resolved range and its lines.
struct Block {
    start: usize, // 1-indexed inclusive
    end: usize,   // 1-indexed inclusive (clamped to file length)
    text: String,
}

/// The blocks of a section read, with the file's length and line count,
/// or `None` for an empty file and for a pipe, socket or device, which has
/// no fixed contents: both show as empty, whatever their well-formed
/// ranges.
fn collect_blocks(path: &Path, ranges: &[&str]) -> Result<Option<(Vec<Block>, Head)>, Error> {
    if ranges.is_empty() {
        return Err(Error::InvalidSection {
            section: String::new(),
            reason: SectionFault::Missing,
        });
    }
    let Some(mut file) = open_file(path)?.filter(|file| !file.is_empty()) else {
        // Nothing to select from, so every range shows as empty, but a
        // malformed one fails here as it does on any file.
        for range in ranges.iter().filter(|range| !range.starts_with('#')) {
            line_range(range)?;
        }
        return Ok(None);
    };

    // A heading anchor needs the text to find its lines. Line ranges do not,
    // so without one the file streams and is never held in memory.
    let text = if ranges.iter().any(|range| range.starts_with('#')) {
        Some(file.read_all().map_err(|e| path_error(path, e))?)
    } else {
        None
    };
    // Headings are found in the lossy text, as an outline reads them. A
    // byte that is not UTF-8 is no line break, so its lines are the file's.
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: a section shows the lines asked for, binary or not"
    )]
    let decoded = text.as_deref().map(String::from_utf8_lossy);
    let resolved: Vec<Result<(usize, usize), Error>> = ranges
        .iter()
        .map(|range| {
            decoded
                .as_deref()
                .map_or_else(|| line_range(range), |text| resolve_range(text, range))
        })
        .collect();

    let mut selector = LineSelector::new(&resolved);
    let lossy = match &text {
        Some(text) => stream(text, io::empty(), |chunk| selector.feed(chunk)),
        None => file
            .reader()
            .and_then(|reader| stream(&[], reader, |chunk| selector.feed(chunk))),
    }
    .map_err(|e| path_error(path, e))?;
    let (selected, total) = selector.finish();

    let mut blocks: Vec<Block> = Vec::with_capacity(ranges.len());
    for ((range, resolved), selected) in ranges.iter().zip(resolved).zip(selected) {
        let (start, end) = resolved?;
        if start > total {
            return Err(Error::InvalidSection {
                section: (*range).to_string(),
                reason: SectionFault::PastEnd { lines: total },
            });
        }
        // An end past the last line clamps to it.
        let end = end.min(total);
        #[expect(
            clippy::disallowed_methods,
            reason = "by design: a section shows the lines asked for, binary or not"
        )]
        let text = String::from_utf8_lossy(&selected).into_owned();
        blocks.push(Block { start, end, text });
    }
    let head = Head {
        path: path.to_path_buf(),
        bytes: file.len(),
        lines: u32::try_from(total).unwrap_or(u32::MAX),
        lossy,
    };
    Ok(Some((blocks, head)))
}

/// Slices the requested line ranges out of a file fed to it in order, in
/// pieces of any size: the whole text at once, or streamed chunks. Line
/// breaks are found with `memchr`, once each, and the ranges are looked at
/// only where one starts or ends: a stretch of lines between two such
/// points is copied at once to the ranges open over it, or, when none is,
/// only counted. Past the last requested line the rest of the file is only
/// counted, so the header can give the file's length. Each range is a
/// valid `(start, end)` or the error that rejected it; only valid ranges
/// select, and with none valid feeding stops at once.
struct LineSelector {
    /// The valid ranges no line has reached yet, as `(start, end, index)`,
    /// latest start first, so the next to open is the last.
    waiting: Vec<(usize, usize, usize)>,
    /// The ranges the current line is in, as `(end, index)`.
    open: Vec<(usize, usize)>,
    /// The last line any valid range asks for; 0 when none is valid.
    last: usize,
    /// The selected bytes, in the caller's range order.
    selected: Vec<Vec<u8>>,
    /// Counts the bytes taken so far, by the one line-count rule. The line
    /// the next byte belongs to is one past the breaks it has seen.
    counter: LineCounter,
}

impl LineSelector {
    fn new(ranges: &[Result<(usize, usize), Error>]) -> Self {
        let mut waiting: Vec<(usize, usize, usize)> = ranges
            .iter()
            .enumerate()
            .filter_map(|(index, range)| range.as_ref().ok().map(|&(s, e)| (s, e, index)))
            .collect();
        waiting.sort_unstable_by_key(|&(start, ..)| std::cmp::Reverse(start));
        let last = waiting.iter().map(|&(_, end, _)| end).max().unwrap_or(0);
        Self {
            waiting,
            open: Vec::new(),
            last,
            selected: vec![Vec::new(); ranges.len()],
            counter: LineCounter::default(),
        }
    }

    /// Take the next piece of the file. Breaks at once when no range is
    /// valid, since the read fails on the first invalid one.
    fn feed(&mut self, chunk: &[u8]) -> ControlFlow<()> {
        if self.last == 0 {
            return ControlFlow::Break(());
        }
        let mut breaks = memchr::memchr_iter(b'\n', chunk);
        let mut from = 0;
        loop {
            let line = self.counter.newlines() + 1;
            self.open.retain(|&(end, _)| end >= line);
            while let Some(&(start, end, index)) = self.waiting.last() {
                if start > line {
                    break;
                }
                self.open.push((end, index));
                self.waiting.pop();
            }
            if line > self.last {
                self.counter.feed(&chunk[from..]);
                return ControlFlow::Continue(());
            }
            // The next line at which a range opens or closes. A range may
            // end at `usize::MAX`, and no line reaches that.
            let next = self
                .open
                .iter()
                .map(|&(end, _)| end.saturating_add(1))
                .chain(self.waiting.last().map(|&(start, ..)| start))
                .min()
                .unwrap_or_else(|| self.last.saturating_add(1));
            let mut crossed = 0;
            let mut to = None;
            for at in breaks.by_ref() {
                crossed += 1;
                if line + crossed == next {
                    to = Some(at + 1);
                    break;
                }
            }
            let stretch = &chunk[from..to.unwrap_or(chunk.len())];
            for &(_, index) in &self.open {
                self.selected[index].extend_from_slice(stretch);
            }
            self.counter.feed_counted(stretch, crossed);
            match to {
                Some(to) => from = to,
                None => return ControlFlow::Continue(()),
            }
        }
    }

    /// The selected bytes per range, and the line count of what was fed:
    /// the file's own count once the whole file was.
    fn finish(self) -> (Vec<Vec<u8>>, usize) {
        (self.selected, self.counter.lines() as usize)
    }
}

/// Parse `"45-89"` into `(45, 89)`, and one line number `"45"` into
/// `(45, 45)`. 1-indexed.
fn parse_range(s: &str) -> Option<(usize, usize)> {
    let (a, b) = s.split_once('-').unwrap_or((s, s));
    let start: usize = a.trim().parse().ok()?;
    let end: usize = b.trim().parse().ok()?;
    if start == 0 || end < start {
        return None;
    }
    Some((start, end))
}

/// A directory's entries, sorted by name, each as its line shows it.
fn list_directory(path: &Path) -> Result<Vec<String>, Error> {
    let mut entries: Vec<String> = Vec::new();
    let read_dir = fs::read_dir(path).map_err(|e| path_error(path, e))?;

    let mut items: Vec<_> = read_dir.filter_map(std::result::Result::ok).collect();
    items.sort_by_key(std::fs::DirEntry::file_name);

    for entry in &items {
        let ft = entry.file_type().ok();
        let name = entry.file_name();
        let meta = entry.metadata().ok();

        let suffix = match ft {
            Some(t) if t.is_dir() => "/".to_string(),
            Some(t) if t.is_symlink() => " →".to_string(),
            _ => meta.map_or_else(String::new, |m| {
                let tokens = estimate_tokens(m.len());
                format!("  ({tokens} {})", format::noun(tokens, "token", "tokens"))
            }),
        };
        entries.push(format!("  {}{suffix}", shown::path(&name)));
    }
    Ok(entries)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use print::empty_view;
    use std::fmt::Write as _;
    use tilth_core::Lang;
    use tilth_core::program::fixtures::UNREAD_THEIRS_FIXTURE;
    use tilth_core::program::table::spec;

    /// `path` read whole in `view` within `budget`, through the request
    /// both doors build, with no hint.
    pub(crate) fn read_whole(
        path: &Path,
        view: View,
        budget: Option<u64>,
        cache: &OutlineCache,
    ) -> Result<String, Error> {
        let show = Show::View {
            view,
            related: Related::Off,
        };
        let path = path.to_path_buf();
        read(&Request::One { path, show, budget }, cache)
    }

    /// `answer`, made for a budget that cuts it, as it prints in `limit`.
    pub(super) fn print_within(answer: &mut Answer, limit: Option<u64>) -> String {
        let (Answer::One { budget, .. } | Answer::Batch { budget, .. }) = answer;
        *budget = limit;
        print(answer)
    }

    /// The line range or heading `range` of `path`, through the request both
    /// doors build.
    fn read_section(
        path: &Path,
        range: &str,
        anchors: bool,
        cache: &OutlineCache,
    ) -> Result<String, Error> {
        let show = Show::Section {
            range: range.to_owned(),
            anchors,
        };
        let path = path.to_path_buf();
        read(
            &Request::One {
                path,
                show,
                budget: None,
            },
            cache,
        )
    }

    /// The line ranges `ranges` of `path`, as a `sections` read shows them.
    fn read_ranges(path: &Path, ranges: &[&str], anchors: bool) -> Result<String, Error> {
        read_ranges_with_budget(path, ranges, anchors, u64::MAX)
    }

    /// [`read_ranges`] within `budget`.
    fn read_ranges_with_budget(
        path: &Path,
        ranges: &[&str],
        anchors: bool,
        budget: u64,
    ) -> Result<String, Error> {
        let show = Show::Sections {
            ranges: ranges.iter().map(ToString::to_string).collect(),
            anchors,
        };
        let path = path.to_path_buf();
        let budget = Some(budget);
        read(&Request::One { path, show, budget }, &OutlineCache::new())
    }

    /// The full-read cap a run gets by default.
    fn full_cap() -> u64 {
        crate::config::Config::default().full_size_cap
    }

    /// A batch the deadline stops says how far it got, word for word.
    #[test]
    fn a_batch_past_its_deadline_says_where_it_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        std::fs::write(&path, "fn one() {}\n").unwrap();
        let request = Request::Batch {
            paths: vec![path.clone(), path],
            view: View::Auto { anchors: false },
            budget: None,
            deadline: Instant::now().checked_sub(std::time::Duration::from_secs(1)),
        };
        assert_eq!(
            read(&request, &OutlineCache::new()).unwrap(),
            "# batch read stopped — deadline exceeded after 0/2 files. \
             Reduce batch size or set TILTH_BATCH_TIMEOUT=<seconds>."
        );
    }

    /// The line on the deadline prints under any budget, and is counted in it.
    #[test]
    fn a_stopped_batch_says_so_in_any_budget() {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<PathBuf> = ["a.rs", "b.rs"].map(|name| dir.path().join(name)).into();
        for path in &paths {
            std::fs::write(path, "fn one() {}\n".repeat(60)).unwrap();
        }
        let request = Request::Batch {
            paths,
            view: View::Stripped,
            budget: Some(1),
            deadline: None,
        };
        let mut answer = answer(&request, &OutlineCache::new()).unwrap();
        if let Answer::Batch { batch, .. } = &mut answer {
            batch.asked = 5;
        }
        let whole = print_within(&mut answer, None);
        for budget in 1..=estimate_tokens(whole.len() as u64) {
            let out = print_within(&mut answer, Some(budget));
            assert!(out.contains("deadline exceeded after 2/5 files"), "{out}");
            let cut = out.contains("1 file left out");
            assert!(cut || crate::fit::fits(&out, budget), "{budget}:\n{out}");
        }
    }

    #[test]
    fn heading_found() {
        let input = "# Title\nSome content\n## Section\nSection content\n";
        let result = resolve_heading(input, "## Section");

        assert_eq!(result, Some((3, 4)));
    }

    #[test]
    fn heading_not_found() {
        let input = "# Title\nContent\n";
        let result = resolve_heading(input, "## Missing");

        assert_eq!(result, None);
    }

    #[test]
    fn heading_in_code_block() {
        let input = "# Real\n```\n## Fake\n```\n";
        let result = resolve_heading(input, "## Fake");

        // Heading inside code block should be skipped
        assert_eq!(result, None);
    }

    #[test]
    fn duplicate_headings() {
        let input = "## First\ntext\n## First\ntext\n";
        let result = resolve_heading(input, "## First");

        // Should return the first occurrence
        assert_eq!(result, Some((1, 2)));
    }

    #[test]
    fn last_heading_to_eof() {
        let input = "# Start\ntext\n## End\nfinal line\n";
        let result = resolve_heading(input, "## End");

        // Last heading should extend to total_lines (4)
        assert_eq!(result, Some((3, 4)));
    }

    #[test]
    fn nested_sections() {
        let input = "## A\ncontent\n### B\nmore\n## C\ntext\n";
        let result = resolve_heading(input, "## A");

        // ## A should include ### B, ending when ## C starts (line 5)
        // So range is [1, 4]
        assert_eq!(result, Some((1, 4)));
    }

    #[test]
    fn no_hashes() {
        let input = "# Heading\ntext\n";

        // Empty string
        assert_eq!(resolve_heading(input, ""), None);

        // String without hashes
        assert_eq!(resolve_heading(input, "hello"), None);
    }

    /// Over its cap, `full=true` gives the outline and a warning. The cap is
    /// a parameter, so the file only has to be bigger than a small one.
    #[test]
    fn full_true_size_cap_returns_outline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.rs");
        let src = "pub fn func_0() { println!(\"hello\"); }\n\npub fn func_1() {}\n";
        std::fs::write(&path, src).unwrap();
        let cap = 40;
        assert!(src.len() > cap);

        let cache = OutlineCache::new();
        let result = read_whole(
            &path,
            View::Full {
                cap: cap as u64,
                anchors: false,
            },
            None,
            &cache,
        )
        .unwrap();

        assert!(
            result.contains("full read skipped"),
            "expected size cap warning, got: {result}"
        );
        assert!(
            result.contains("func_0") && result.contains("func_1"),
            "expected outline content in output: {result}"
        );
        let under = read_whole(
            &path,
            View::Full {
                cap: src.len() as u64,
                anchors: false,
            },
            None,
            &cache,
        )
        .unwrap();
        assert!(
            under.contains(src.trim_end()) && !under.contains("full read skipped"),
            "a file at its cap reads in full: {under}"
        );
    }

    #[test]
    fn suggest_headings_returns_close_matches() {
        let input = "# Architecture\nfoo\n## Getting Started\nbar\n## Configuration\nbaz\n";
        let suggestions = suggest_headings(input, "## Get Started", 5);
        assert!(
            suggestions.iter().any(|h| h.contains("Getting Started")),
            "expected 'Getting Started' in suggestions, got: {suggestions:?}"
        );
    }

    #[test]
    fn suggest_headings_top_n_orders_by_distance() {
        let input = "# A\nfoo\n## Configuration\nbar\n## Authentication\nbaz\n## Settings\nqux\n";
        // Whole-word typo of "Configuration" — Levenshtein favours close-length
        // candidates here, so "Configuration" must rank ahead of the others.
        let suggestions = suggest_headings(input, "## Configurashun", 5);
        assert!(
            suggestions[0].contains("Configuration"),
            "expected 'Configuration' first, got: {suggestions:?}"
        );
    }

    #[test]
    fn suggest_headings_skips_code_blocks() {
        let input = "## Real Heading\nfoo\n```md\n## Inside Code\n```\n";
        let suggestions = suggest_headings(input, "## Heading", 5);
        // Heading inside code block must NOT appear
        assert!(
            !suggestions.iter().any(|h| h.contains("Inside Code")),
            "fenced heading leaked into suggestions: {suggestions:?}"
        );
        assert!(
            suggestions.iter().any(|h| h.contains("Real Heading")),
            "expected real heading in suggestions: {suggestions:?}"
        );
    }

    #[test]
    fn suggest_headings_empty_query_returns_empty() {
        let input = "# A\n## B\n";
        assert_eq!(suggest_headings(input, "", 5), Vec::<String>::new());
        assert_eq!(suggest_headings(input, "###", 5), Vec::<String>::new());
    }

    /// `CommonMark` allows `~~~` as a fence delimiter. Headings inside
    /// must not be treated as suggestable.
    #[test]
    fn suggest_headings_skips_tilde_fenced_blocks() {
        let input = "## Real Heading\nfoo\n~~~md\n## Inside Tilde Fence\n~~~\n";
        let suggestions = suggest_headings(input, "## Heading", 5);
        assert!(
            !suggestions.iter().any(|h| h.contains("Inside Tilde Fence")),
            "tilde-fenced heading leaked: {suggestions:?}"
        );
        assert!(
            suggestions.iter().any(|h| h.contains("Real Heading")),
            "real heading missing: {suggestions:?}"
        );
    }

    /// `CommonMark` §4.6.1 limits ATX headings to 1–6 `#`s. Lines with 7+
    /// hashes are not headings, even with a space after.
    #[test]
    fn suggest_headings_rejects_seven_or_more_hashes() {
        let input = "## Real Heading\nfoo\n####### Not a Heading\n";
        let suggestions = suggest_headings(input, "## Heading", 5);
        assert!(
            !suggestions.iter().any(|h| h.contains("Not a Heading")),
            "7-hash line leaked as heading: {suggestions:?}"
        );
    }

    /// `CommonMark` §4.6.1: hashes must be followed by a space (or EOL).
    /// `##foo` (no space) is not a heading.
    #[test]
    fn suggest_headings_rejects_hashes_without_space() {
        let input = "## Real Heading\nfoo\n##NoSpace\n";
        let suggestions = suggest_headings(input, "## Heading", 5);
        assert!(
            !suggestions.iter().any(|h| h.contains("NoSpace")),
            "##NoSpace leaked as heading: {suggestions:?}"
        );
    }

    #[test]
    fn read_ranges_single_matches_legacy_section() {
        // One range produces no `─── lines X-Y ───` delimiter — output is
        // identical in shape to the pre-multi-section read.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "alpha\nbeta\ngamma\ndelta\nepsilon\n").unwrap();
        let out = read_ranges(&path, &["2-3"], false).unwrap();
        assert!(out.contains("[section]"), "expected section header: {out}");
        assert!(
            !out.contains("─── lines"),
            "single range must not emit delimiter: {out}"
        );
        assert!(out.contains("2  beta"), "expected line 2: {out}");
        assert!(out.contains("3  gamma"), "expected line 3: {out}");
    }

    #[test]
    fn read_ranges_disjoint_two_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\n").unwrap();
        let out = read_ranges(&path, &["1-2", "6-7"], false).unwrap();
        assert!(out.contains("─── lines 1-2 ───"), "first delimiter: {out}");
        assert!(out.contains("─── lines 6-7 ───"), "second delimiter: {out}");
        assert!(
            out.contains("1  l1") && out.contains("7  l7"),
            "content: {out}"
        );
        // The header counts the sections, of the file's lines.
        assert!(out.contains("(2 sections of 8 lines,"), "header: {out}");
    }

    #[test]
    fn read_ranges_preserves_user_order() {
        // Out-of-order ranges are NOT sorted — emit verbatim.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "a\nb\nc\nd\ne\nf\n").unwrap();
        let out = read_ranges(&path, &["5-6", "1-2"], false).unwrap();
        let later = out.find("─── lines 5-6 ───").unwrap();
        let earlier = out.find("─── lines 1-2 ───").unwrap();
        assert!(
            later < earlier,
            "5-6 must appear before 1-2 (user order): {out}"
        );
    }

    #[test]
    fn read_ranges_overlap_is_emitted_verbatim() {
        // Overlap is honored — duplicated content, no coalescing.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "x1\nx2\nx3\nx4\nx5\n").unwrap();
        let out = read_ranges(&path, &["1-3", "2-4"], false).unwrap();
        assert!(out.contains("─── lines 1-3 ───"), "first block: {out}");
        assert!(out.contains("─── lines 2-4 ───"), "second block: {out}");
        // line 2 ("x2") appears in both blocks
        let occurrences = out.matches("  x2\n").count();
        assert_eq!(
            occurrences, 2,
            "expected x2 to appear twice (overlap): {out}"
        );
    }

    #[test]
    fn read_ranges_mixed_line_and_heading() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.md");
        std::fs::write(
            &path,
            "# Top\nintro line\n## Foo\nfoo body\n## Bar\nbar body\n",
        )
        .unwrap();
        let out = read_ranges(&path, &["1-2", "## Bar"], false).unwrap();
        assert!(
            out.contains("─── lines 1-2 ───"),
            "line-range delimiter: {out}"
        );
        // "## Bar" lives at lines 5-6 in this fixture
        assert!(
            out.contains("─── lines 5-6 ───"),
            "heading-resolved delimiter: {out}"
        );
        assert!(
            out.contains("intro line") && out.contains("bar body"),
            "content: {out}"
        );
    }

    #[test]
    fn read_ranges_invalid_second_range_fails_whole_call() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let err = read_ranges(&path, &["1-2", "not-a-range"], false).unwrap_err();
        assert!(
            matches!(err, Error::InvalidSection { .. }),
            "expected InvalidSection, got: {err:?}"
        );
    }

    #[test]
    fn read_ranges_empty_input_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "a\nb\n").unwrap();
        let err = read_ranges(&path, &[], false).unwrap_err();
        assert!(
            matches!(err, Error::InvalidSection { .. }),
            "expected InvalidSection for empty input, got: {err:?}"
        );
    }

    /// A section of one number, `"3"`, was refused, and the error called it
    /// a query. It is the one line `3-3` now, for `section` (and the CLI's
    /// `--section`, the same parser) and for an entry of `sections`; a
    /// section that is neither a range, a number nor a heading is an
    /// `InvalidSection`, which names the argument.
    #[test]
    fn a_section_of_one_number_is_that_line() {
        assert_eq!(parse_range("3"), Some((3, 3)));
        assert_eq!(parse_range(" 3 "), Some((3, 3)));
        assert_eq!(parse_range("0"), None);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        std::fs::write(&path, "fn one() {}\nfn two() {}\nfn three() {}\n").unwrap();
        let cache = OutlineCache::new();
        let read = |section| read_section(&path, section, true, &cache);
        assert_eq!(read("3").unwrap(), read("3-3").unwrap());
        assert_eq!(
            read_ranges(&path, &["1", "3"], true).unwrap(),
            read_ranges(&path, &["1-1", "3-3"], true).unwrap()
        );
        for malformed in ["three", "0", "3-"] {
            assert!(
                matches!(read(malformed), Err(Error::InvalidSection { ref section, .. }) if section == malformed),
                "{malformed}: {:?}",
                read(malformed)
            );
        }
    }

    #[test]
    fn read_ranges_edit_mode_emits_hashlines_per_block() {
        // Edit-mode output must be hashlined inside every block, not just the first.
        // Hashline format is `<line>:<3hex>|<content>`.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "alpha\nbeta\ngamma\ndelta\nepsilon\nzeta\n").unwrap();
        let out = read_ranges(&path, &["1-2", "5-6"], true).unwrap();
        // Both delimiters present
        assert!(out.contains("─── lines 1-2 ───"), "first delimiter: {out}");
        assert!(out.contains("─── lines 5-6 ───"), "second delimiter: {out}");
        // Hashline anchors present for at least one line in each block (the
        // exact hash depends on FNV-1a so just check the `<n>:<hex>|` shape).
        let line_one_match = out
            .lines()
            .any(|l| l.starts_with("1:") && l.contains("|alpha"));
        let line_six_match = out
            .lines()
            .any(|l| l.starts_with("6:") && l.contains("|zeta"));
        assert!(line_one_match, "expected hashline for line 1: {out}");
        assert!(line_six_match, "expected hashline for line 6: {out}");
    }

    #[test]
    fn a_range_list_that_fits_prints_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "alpha\nbeta\ngamma\ndelta\nepsilon\nzeta\n").unwrap();
        let plain = read_ranges(&path, &["1-2", "5-6"], false).unwrap();
        let budgeted = read_ranges_with_budget(&path, &["1-2", "5-6"], false, 100_000).unwrap();
        assert_eq!(plain, budgeted);
    }

    #[test]
    fn a_cut_range_list_names_each_range_it_does_not_show() {
        use std::fmt::Write as _;
        let big_line = "x".repeat(200);
        let body = (0..30).fold(String::new(), |mut s, _| {
            let _ = writeln!(s, "{big_line}");
            s
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, &body).unwrap();
        let budget = 240u64;
        let out =
            read_ranges_with_budget(&path, &["1-3", "10-12", "20-22"], false, budget).unwrap();

        assert!(out.contains("─── lines 1-3 ───"), "first marker: {out}");
        assert!(out.contains(&format!("3  {big_line}\n")), "{out}");
        assert!(
            out.ends_with("Read on with sections [\"10-12\", \"20-22\"]."),
            "{out}"
        );
        assert!(
            estimate_tokens(out.len() as u64) <= budget,
            "output {} tokens > budget {budget}: {out}",
            estimate_tokens(out.len() as u64)
        );
    }

    #[test]
    fn a_cut_range_names_the_rest_of_it() {
        use std::fmt::Write as _;
        let body = (0..200).fold(String::new(), |mut s, i| {
            let _ = writeln!(s, "line-{i}-padding-padding-padding");
            s
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, &body).unwrap();
        let budget = 100u64;
        let out = read_ranges_with_budget(&path, &["1-150"], false, budget).unwrap();
        assert!(out.contains("\n  1  line-0-"), "{out}");
        let next = 1 + out.lines().filter(|l| l.contains("  line-")).count();
        assert!(
            out.ends_with(&format!("Read on with section \"{next}-150\".")),
            "{out}"
        );
        assert!(
            estimate_tokens(out.len() as u64) <= budget,
            "output {} tokens > budget {budget}: {out}",
            estimate_tokens(out.len() as u64)
        );
    }

    #[test]
    fn a_cut_range_list_keeps_the_order_asked() {
        use std::fmt::Write as _;
        let big_line = "y".repeat(200);
        let body = (0..30).fold(String::new(), |mut s, _| {
            let _ = writeln!(s, "{big_line}");
            s
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, &body).unwrap();
        let budget = 240u64;
        let out =
            read_ranges_with_budget(&path, &["20-22", "1-3", "10-12"], false, budget).unwrap();
        assert!(out.contains(&format!("22  {big_line}\n")), "{out}");
        assert!(
            out.ends_with("Read on with sections [\"1-3\", \"10-12\"]."),
            "{out}"
        );
        assert!(
            estimate_tokens(out.len() as u64) <= budget,
            "output {} tokens > budget {budget}: {out}",
            estimate_tokens(out.len() as u64)
        );
    }

    #[test]
    fn a_cut_range_list_fits_its_budget() {
        use std::fmt::Write as _;
        let big_line = "z".repeat(50);
        let body = (0..30).fold(String::new(), |mut s, _| {
            let _ = writeln!(s, "{big_line}");
            s
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, &body).unwrap();
        let budget = 80u64;
        let out =
            read_ranges_with_budget(&path, &["1-3", "10-12", "20-22"], false, budget).unwrap();
        assert!(
            estimate_tokens(out.len() as u64) <= budget,
            "output {} tokens > budget {budget}: {out}",
            estimate_tokens(out.len() as u64)
        );
    }

    // `outline_saves_enough`: an outline of 80% of the full file's tokens or
    // more saves too little, and the read returns the full content instead.
    #[test]
    fn flat_file_over_the_budget_gets_its_outline_cut_to_fit() {
        use std::fmt::Write as _;
        // The same flat file as the test below, read under a budget its
        // full view cannot fit. Falling back to the full view and cutting it
        // there showed the first few functions and hid the rest. The outline
        // path keeps every name it can and says what it left out.
        let mut src = String::new();
        for i in 0..2000 {
            writeln!(src, "pub fn flat_{i}() {{}}").unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        std::fs::write(&path, &src).unwrap();

        let cache = OutlineCache::new();
        let budget = 3_000;
        let result =
            read_whole(&path, View::Auto { anchors: false }, Some(budget), &cache).unwrap();

        assert!(
            !result.contains("[full]"),
            "an over-budget flat file must not fall back to a cut full view: {}",
            result.lines().next().unwrap_or("")
        );
        assert!(
            result.contains("[outline]") && result.contains("of 2000 entries shown"),
            "the outline must say how many of the functions it names: {result}"
        );
        assert!(
            result.contains("fn flat_100"),
            "the outline must name far more than the first few functions"
        );
        assert!(
            estimate_tokens(result.len() as u64) <= budget,
            "output must fit the budget"
        );
    }

    #[test]
    fn flat_file_returns_full_when_outline_barely_compresses() {
        use std::fmt::Write as _;
        // A file of empty-body one-liner fns. The signature IS essentially the
        // whole source line (only ` {}` is dropped), so any signature-bearing
        // outline is ≥80% of the full-file tokens and saves too little. This holds
        // regardless of the outline's per-entry formatting overhead, so the test
        // does not silently break if that format is ever tightened. Enough lines
        // to clear TOKEN_THRESHOLD (6k) — otherwise the small-file gate returns
        // full before the outline is even made, passing for the wrong reason.
        let mut src = String::new();
        for i in 0..2000 {
            writeln!(src, "pub fn flat_{i}() {{}}").unwrap();
        }
        // ~2000 * ~21 bytes ≈ 43 KB ≈ 10.7k tokens (> TOKEN_THRESHOLD = 6k).
        // Assert it so the test provably exercises the outline's rule, not the
        // small-file gate (which would also return `[full]`).
        assert!(
            estimate_tokens(src.len() as u64) > TOKEN_THRESHOLD,
            "fixture must exceed TOKEN_THRESHOLD so the outline's rule, not the small-file gate, returns full"
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        std::fs::write(&path, &src).unwrap();

        let cache = OutlineCache::new();
        let result = read_whole(&path, View::Auto { anchors: false }, None, &cache).unwrap();

        // The header tag records the decision directly (an outline would read
        // `[outline]`), and the trailing fn's body braces `() {}` only appear in
        // verbatim full content — an outline renders the signature without the
        // body.
        assert!(
            result.contains("[full]"),
            "an outline that saves too little must give way to the full view; header was: {}",
            result.lines().next().unwrap_or("")
        );
        assert!(
            result.contains("flat_1999() {}"),
            "expected verbatim full content (last fn body present)"
        );
    }

    /// Contrasting test: a large file with big function bodies compresses well
    /// and must still return the OUTLINE.
    #[test]
    fn large_compressible_file_returns_outline() {
        use std::fmt::Write as _;
        // Each function has a large body (many comment lines) so the outline
        // (which only shows the `fn` signature) is a tiny fraction of the
        // full-file token count.
        let mut src = String::new();
        for i in 0..40 {
            writeln!(src, "pub fn heavy_{i}() {{").unwrap();
            // 200 lines of body per function → ~200 * 30 = 6 000 bytes each
            for j in 0..200 {
                writeln!(
                    src,
                    "    let _x_{j}: u64 = {j}_{i}_padding_value_that_fills_space;"
                )
                .unwrap();
            }
            writeln!(src, "}}").unwrap();
        }
        // Total ≈ 40 * 202 lines * ~50 bytes = ~400 KB → well over TOKEN_THRESHOLD
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        std::fs::write(&path, &src).unwrap();

        let cache = OutlineCache::new();
        let result = read_whole(&path, View::Auto { anchors: false }, None, &cache).unwrap();

        // The output should be an outline, not full content.
        // An outline shows signatures but omits the body.
        assert!(
            result.contains("heavy_0"),
            "expected outline to mention function name heavy_0: {}",
            &result[..result.len().min(400)]
        );
        // Body variable lines are only in the full file, not in an outline
        assert!(
            !result.contains("_x_0: u64"),
            "outline must not contain body variables; got full content instead"
        );
    }

    /// A newline ends a line; it does not start one. `gin/errors.go` has 175
    /// lines by `wc -l` and the header said 176. Full, outline, generated and
    /// section headers all count the same way.
    #[test]
    fn header_counts_lines_like_wc() {
        let dir = tempfile::tempdir().unwrap();
        let cache = OutlineCache::new();
        for (content, lines) in [
            ("one\n", "1 line"),
            ("one\ntwo\n", "2 lines"),
            ("one\ntwo", "2 lines"),
            ("one\n\n", "2 lines"),
            ("\n", "1 line"),
        ] {
            let path = dir.path().join("f.txt");
            std::fs::write(&path, content).unwrap();
            let full = read_whole(
                &path,
                View::Full {
                    cap: full_cap(),
                    anchors: false,
                },
                None,
                &cache,
            )
            .unwrap();
            assert!(
                full.contains(&format!("({lines},")),
                "{content:?} should read as {lines}: {full}"
            );
            let count = lines.split(' ').next().unwrap();
            let all = read_ranges(&path, &["1-1000"], false).unwrap();
            assert!(
                all.contains(&format!(" of {count}, ")),
                "{content:?} section should count {lines}: {all}"
            );
        }
    }

    /// The first line of `out`, the header.
    fn header_of(out: &str) -> &str {
        out.lines().next().unwrap()
    }

    /// A section read's header says which lines it shows and how many the
    /// file has. It used to give the count of the lines shown alone, as
    /// `(2 lines, ...)`, which reads as the file's length. A range past
    /// the end shows the lines up to it, and a one-line range one line.
    #[test]
    fn a_section_header_names_its_lines_and_the_files_length() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("five.txt");
        std::fs::write(&path, "a\nb\nc\nd\ne\n").unwrap();
        // The token estimate is of the lines shown: "b\nc\n" is 4 bytes.
        let out = read_ranges(&path, &["2-3"], false).unwrap();
        assert_eq!(
            header_of(&out),
            format!(
                "# {} (lines 2-3 of 5, ~{} token) [section]",
                shown::path(&path),
                estimate_tokens(4)
            )
        );
        for (range, said) in [("4-100", "lines 4-5 of 5"), ("3-3", "line 3 of 5")] {
            let out = read_ranges(&path, &[range], false).unwrap();
            assert!(
                header_of(&out).contains(&format!(" ({said}, ~")),
                "{range}: {out}"
            );
        }
        // The single `section` of tilth_read and its budgeted form agree.
        let cache = OutlineCache::new();
        let single = read_section(&path, "2-3", false, &cache).unwrap();
        assert!(
            header_of(&single).contains(" (lines 2-3 of 5, ~"),
            "{single}"
        );
        let budgeted = read_ranges_with_budget(&path, &["2-3"], false, 1000).unwrap();
        assert_eq!(header_of(&budgeted), header_of(&single));
    }

    /// Several ranges: the header counts them, of the file's lines, and
    /// each range's own delimiter says which lines it is.
    #[test]
    fn a_header_of_several_sections_counts_them_of_the_files_length() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("twenty.txt");
        let mut text = String::new();
        for i in 1..=20 {
            writeln!(text, "line {i}").unwrap();
        }
        std::fs::write(&path, &text).unwrap();
        for out in [
            read_ranges(&path, &["2-3", "7-9", "15-15"], false).unwrap(),
            read_ranges_with_budget(&path, &["2-3", "7-9", "15-15"], false, 1000).unwrap(),
        ] {
            assert!(
                header_of(&out).contains(" (3 sections of 20 lines, ~"),
                "{out}"
            );
            assert!(out.contains("─── lines 7-9 ───"), "{out}");
        }
    }

    /// A heading section names the lines the heading spans, of the file's.
    #[test]
    fn a_heading_section_header_names_its_lines_and_the_files_length() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.md");
        std::fs::write(
            &path,
            "# Doc\n\nintro\n\n## Title\n\nbody\n\n## Next\n\nmore\n",
        )
        .unwrap();
        let out = read_ranges(&path, &["## Title"], false).unwrap();
        assert!(header_of(&out).contains(" (lines 5-8 of 11, ~"), "{out}");
    }

    /// Run a [`LineSelector`] over `reader` the way `collect_blocks` streams.
    fn select(
        reader: impl Read,
        ranges: &[Result<(usize, usize), Error>],
    ) -> (Vec<Vec<u8>>, usize) {
        let mut selector = LineSelector::new(ranges);
        let mut buf = vec![0u8; STREAM_CHUNK];
        read_chunks(reader, &mut buf, |chunk| selector.feed(chunk)).unwrap();
        selector.finish()
    }

    /// A range read counts the lines past its last requested one, so its
    /// header can give the file's length; it used to stop there, and the
    /// count was the last requested line's. Lines arriving one byte at a
    /// time count the same.
    #[test]
    fn a_range_read_counts_the_lines_after_the_last_requested_line() {
        use tilth_core::program::test_readers::OneByte;
        let text = b"a\nb\nc\nd\ne";
        let (selected, total) = select(&text[..], &[Ok((2, 3))]);
        assert_eq!(selected[0], b"b\nc\n");
        assert_eq!(total, 5);
        assert_eq!(select(OneByte(text), &[Ok((2, 3))]), (selected, total));
    }

    /// With no valid range, the read fails on the first invalid one, so
    /// nothing past the first piece is read. The reader fails if it is read
    /// again after its one chunk, so a result at all proves it was not.
    #[test]
    fn a_range_read_with_no_valid_range_stops_at_once() {
        use tilth_core::program::test_readers::ThenFail;
        let invalid = Error::InvalidSection {
            section: "x".into(),
            reason: SectionFault::Malformed,
        };
        let (selected, total) = select(ThenFail::new(b"a\nb\n"), &[Err(invalid)]);
        assert_eq!(selected, [Vec::<u8>::new()]);
        assert_eq!(total, 0);
    }

    /// Lines that arrive split across reads are sliced the same as from one
    /// buffer, and the count matches `count_lines`, a final line with no
    /// newline included.
    #[test]
    fn a_range_read_is_the_same_one_byte_at_a_time() {
        use tilth_core::program::test_readers::OneByte;
        let text = b"one\ntwo\n\nfour\nfive";
        let ranges = [Ok((2, 4)), Ok((5, 9)), Ok((1, 1))];
        let mut whole = LineSelector::new(&ranges);
        let _ = whole.feed(text);
        let (whole, whole_total) = whole.finish();
        let (split, split_total) = select(OneByte(text), &ranges);
        assert_eq!(whole, split);
        assert_eq!(whole_total, split_total);
        assert_eq!(split_total, count_lines(text) as usize);
        assert_eq!(split[0], b"two\n\nfour\n");
        assert_eq!(split[1], b"five");
        assert_eq!(split[2], b"one\n");
    }

    /// The spec for [`LineSelector`]: lines `start..=end` of `text`, sliced
    /// by line offsets the way the mapped read did.
    fn sliced(text: &[u8], start: usize, end: usize) -> Vec<u8> {
        let mut offsets = vec![0];
        offsets.extend(memchr::memchr_iter(b'\n', text).map(|at| at + 1));
        let total = count_lines(text) as usize;
        let end = end.min(total);
        let to = offsets.get(end).copied().unwrap_or(text.len());
        text[offsets[start - 1]..to].to_vec()
    }

    /// Ranges in any order, overlapping, repeated, one line long, running
    /// past the end, select what slicing by line offsets selects, in the
    /// caller's order, whatever the size of the pieces the file arrives in.
    #[test]
    fn many_ranges_select_what_slicing_selects() {
        let text = b"one\ntwo\r\n\nfour\nfive\nsix\nseven\neight\nnine\nten";
        let total = count_lines(text) as usize;
        let ranges = [
            (7, 9),
            (1, 3),
            (2, 2),
            (1, 3),
            (9, 40),
            (4, 7),
            (10, 10),
            (3, 8),
        ];
        let wrapped: Vec<Result<(usize, usize), Error>> =
            ranges.iter().map(|&range| Ok(range)).collect();
        for piece in [1, 2, 3, 7, text.len()] {
            let mut selector = LineSelector::new(&wrapped);
            for chunk in text.chunks(piece) {
                if selector.feed(chunk).is_break() {
                    break;
                }
            }
            let (selected, count) = selector.finish();
            assert_eq!(count, total, "piece {piece}");
            for (&(start, end), got) in ranges.iter().zip(&selected) {
                assert_eq!(
                    got,
                    &sliced(text, start, end),
                    "{start}-{end}, piece {piece}"
                );
            }
        }
    }

    /// A range may end at the largest number there is. Its end clamps to
    /// the last line, as any end past it does, and the next range still
    /// selects its own lines.
    #[test]
    fn a_range_ending_at_the_largest_number_clamps_to_the_last_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("twenty.txt");
        let mut text = String::new();
        for i in 1..=20 {
            writeln!(text, "line {i}").unwrap();
        }
        std::fs::write(&path, &text).unwrap();
        let out = read_ranges(&path, &["1-18446744073709551615", "5-6"], false).unwrap();
        let header =
            format::section_header(&path, (text.len() + 14) as u64, &[(1, 20), (5, 6)], 20);
        let expected = format!(
            "{header}\n\n─── lines 1-20 ───\n{}\n\n─── lines 5-6 ───\n{}",
            format::number_lines(&text, 1),
            format::number_lines("line 5\nline 6\n", 5),
        );
        assert_eq!(out, expected);
    }

    /// A section read of an empty file shows it as empty, whatever its
    /// well-formed ranges, as a single `section` of it always did.
    #[test]
    fn a_section_read_of_an_empty_file_shows_it_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.md");
        std::fs::write(&path, "").unwrap();
        let shapes: [&[&str]; 4] = [
            &["1-2"],
            &["1-2", "4-5"],
            &["## Heading"],
            &["## Heading", "3-4"],
        ];
        for ranges in shapes {
            assert_eq!(
                read_ranges(&path, ranges, false).unwrap(),
                empty_view(&path),
                "{ranges:?}"
            );
            assert_eq!(
                read_ranges_with_budget(&path, ranges, false, 100).unwrap(),
                empty_view(&path),
                "{ranges:?}"
            );
        }
        // A single `section` of an empty file shows it as empty before
        // looking at the range, malformed or not.
        let cache = OutlineCache::new();
        for range in ["1-2", "x-y"] {
            let single = read_section(&path, range, false, &cache).unwrap();
            assert_eq!(single, empty_view(&path), "{range}");
        }
    }

    /// A malformed line range fails a section read of an empty file, of a
    /// pipe and of a device, as it fails one of any other file: the first
    /// malformed range, with the forms a section accepts.
    #[cfg(unix)]
    #[test]
    fn a_malformed_range_fails_even_where_there_is_nothing_to_select() {
        use tilth_core::program::test_readers::{make_pipe, unless_blocked_on};
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty.md");
        std::fs::write(&empty, "").unwrap();
        let pipe = dir.path().join("pipe");
        make_pipe(&pipe);
        let expected = "invalid section \"abc\": expected a line range \"start-end\" \
                        (e.g. \"45-89\"), a line number (e.g. \"45\") or a heading \
                        (e.g. \"## Architecture\")";
        let shapes: [&[&str]; 4] = [
            &["abc"],
            &["abc", "0-5"],
            &["1-2", "abc"],
            &["## Heading", "abc", "5-4"],
        ];
        for path in [empty.as_path(), pipe.as_path(), Path::new("/dev/null")] {
            for ranges in shapes {
                let errors = unless_blocked_on(&pipe, || {
                    [
                        read_ranges(path, ranges, false),
                        read_ranges_with_budget(path, ranges, false, 100),
                    ]
                    .map(|read| read.unwrap_err().to_string())
                })
                .expect("a read blocked on the pipe");
                assert_eq!(errors, [expected, expected], "{path:?} {ranges:?}");
            }
        }
    }

    /// A pipe, socket or device has no fixed contents. It shows as empty, as
    /// its zero length always made it, and it is never read: a pipe with no
    /// writer used to block the read forever.
    #[cfg(unix)]
    #[test]
    fn a_pipe_or_device_shows_as_empty() {
        use tilth_core::program::test_readers::{make_pipe, unless_blocked_on};
        let dir = tempfile::tempdir().unwrap();
        let pipe = dir.path().join("pipe");
        make_pipe(&pipe);
        let null = Path::new("/dev/null");

        for path in [pipe.as_path(), null] {
            let reads = unless_blocked_on(&pipe, || {
                let cache = OutlineCache::new();
                [
                    read_whole(path, View::Auto { anchors: false }, None, &cache),
                    read_section(path, "1-2", false, &cache),
                    read_ranges(path, &["1-2", "4-5"], false),
                    read_ranges_with_budget(path, &["1-2", "4-5"], false, 100),
                ]
                .map(Result::unwrap)
            })
            .expect("a read blocked on the pipe");
            for out in reads {
                assert_eq!(out, empty_view(path));
            }
        }
        // The open itself does not block, so nothing can swap a pipe in
        // between a look at the path and the open.
        let opened = unless_blocked_on(&pipe, || open_file(&pipe).unwrap().is_none());
        assert_eq!(opened, Some(true));
    }

    /// A pipe names no imports, and looking for them never blocks on one
    /// that has no writer, whether its name says code or not.
    #[cfg(unix)]
    #[test]
    fn a_pipe_never_blocks_the_imports_lookup() {
        use tilth_core::program::test_readers::{make_pipe, unless_blocked_on};
        let dir = tempfile::tempdir().unwrap();
        for name in ["main.rs", "server.log"] {
            let pipe = dir.path().join(name);
            make_pipe(&pipe);
            let cache = OutlineCache::new();
            let related = unless_blocked_on(&pipe, || resolve_related_units(&pipe, &cache));
            assert_eq!(
                related.expect("the imports lookup blocked on a pipe"),
                Vec::<Unit>::new(),
                "{name}"
            );
        }
    }

    /// A log, CSV or unknown-type file past the token threshold streams into
    /// its first and last lines. The view must be the one the whole text
    /// gives, byte-order mark, `\r\n` and missing final newline included, in
    /// the default read and in a `full` read over the cap.
    #[test]
    fn streamed_views_equal_the_whole_text_view() {
        let dir = tempfile::tempdir().unwrap();
        let mut row = 0;
        let mut text = |lines: usize, eol: &str| {
            let mut out = String::new();
            for _ in 0..lines {
                row += 1;
                write!(
                    out,
                    "{row},2026-11-11T12:00:00,value é {}{eol}",
                    "x".repeat(row % 50)
                )
                .unwrap();
            }
            out
        };
        let mut cases = Vec::new();
        for name in ["app.log", "table.csv", "notes.unknownext"] {
            cases.push((name, text(2_000, "\n"), false));
            cases.push((name, format!("\u{feff}{}", text(2_000, "\r\n")), false));
            let mut unterminated = text(2_000, "\n");
            unterminated.pop();
            cases.push((name, unterminated, false));
            cases.push((name, text(40_000, "\n"), true));
        }
        for (name, content, full) in cases {
            let path = dir.path().join(name);
            std::fs::write(&path, &content).unwrap();
            assert!(estimate_tokens(content.len() as u64) > TOKEN_THRESHOLD);
            assert_eq!(full, content.len() as u64 > full_cap());
            let cache = OutlineCache::new();
            let out = {
                let anchors = false;
                let view = if full {
                    View::Full {
                        cap: full_cap(),
                        anchors,
                    }
                } else {
                    View::Auto { anchors }
                };
                read_whole(&path, view, None, &cache).unwrap()
            };

            let file_type = detect_file_type(&path);
            assert!(
                matches!(outline::View::of(file_type), outline::View::Ends(_)),
                "{name}"
            );
            let capped = full || content.len() as u64 > tilth_core::program::source::MAX_FILE_SIZE;
            let text = strip_bom(&content);
            let outline = outline::generate(&path, file_type, text, outline::max_lines(capped));
            let lines = count_lines(content.as_bytes());
            let len = content.len() as u64;
            let expected = if full {
                let head = Head {
                    path: path.clone(),
                    bytes: len,
                    lines,
                    lossy: false,
                };
                let head = print::full_skipped_head(&head, full_cap());
                format!("{head}\n\n{outline}")
            } else {
                let header = format::file_header(&path, len, lines, ViewMode::Outline);
                format!("{header}\n\n{outline}")
            };
            assert_eq!(out, expected, "{name}, full {full}");
        }
    }

    /// A log with no more lines than its view shows is its own view, and a
    /// file whose outline saves too little gets the full view. The first is
    /// built from the lines the streamed pass already holds, the second
    /// from a second read. Both must be the views of the file's own bytes,
    /// byte-order mark and invalid UTF-8 included, in the default read, in
    /// edit mode and under a budget the full view does not fit.
    #[test]
    fn a_streamed_view_that_needs_the_whole_text_gets_it() {
        let dir = tempfile::tempdir().unwrap();
        let line = |width: usize| format!("{}\n", "y".repeat(width)).into_bytes();
        let mut marked = b"\xef\xbb\xbf".to_vec();
        marked.extend(line(3_000).repeat(12));
        let mut invalid = line(3_000).repeat(11);
        invalid.extend(b"bad \xff byte, no final newline");
        // Under the minified check's size, which would skip a file this wide.
        let cases = [
            ("few.log", line(3_000).repeat(12)),
            ("marked.log", marked),
            ("invalid.log", invalid),
            ("wide.unknownext", line(900).repeat(70)),
        ];
        for (name, bytes) in cases {
            let path = dir.path().join(name);
            std::fs::write(&path, &bytes).unwrap();
            let len = bytes.len() as u64;
            assert!(estimate_tokens(len) > TOKEN_THRESHOLD);
            let content = tilth_core::program::source::into_text(bytes.clone()).unwrap();
            let lines = count_lines(&bytes);
            let warning = if name == "invalid.log" {
                print::LOSSY
            } else {
                ""
            };
            let full_header = format::file_header(&path, len, lines, ViewMode::Full) + warning;
            let cache = OutlineCache::new();

            let out = read_whole(&path, View::Auto { anchors: false }, None, &cache).unwrap();
            assert_eq!(out, format!("{full_header}\n\n{content}"), "{name}");

            let out = read_whole(&path, View::Auto { anchors: true }, None, &cache).unwrap();
            let numbered = if warning.is_empty() {
                format::hashlines(&content, 1)
            } else {
                content.clone()
            };
            assert_eq!(out, format!("{full_header}\n\n{numbered}"), "{name}, edit");

            let budget = 2_000;
            let out =
                read_whole(&path, View::Auto { anchors: false }, Some(budget), &cache).unwrap();
            let text = strip_bom(&content);
            let file_type = detect_file_type(&path);
            let outline = outline::generate(&path, file_type, text, usize::MAX);
            let header = format::file_header(&path, len, lines, ViewMode::Outline) + warning;
            let outline = outline::Outline::Text(&outline);
            let expected = outline::shown(&header, &outline, len, budget);
            assert_eq!(out, expected, "{name}, budget");
        }
    }

    #[test]
    fn invalid_utf8_warns_even_outside_the_requested_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("name.rs");
        let cache = OutlineCache::new();
        std::fs::write(&path, b"fn coffee() {}\n// caf\xe9\n").unwrap();
        let anchors = true;
        let whole = read_whole(&path, View::Auto { anchors }, None, &cache).unwrap();
        assert!(whole.contains("caf�"), "{whole}");
        for out in [
            whole,
            read_section(&path, "1", anchors, &cache).unwrap(),
            read_whole(&path, View::Signature, None, &cache).unwrap(),
            read_whole(&path, View::Stripped, None, &cache).unwrap(),
        ] {
            assert!(
                out.contains("not valid UTF-8") && out.contains("hash edit"),
                "{out}"
            );
            assert!(!out.contains("|fn coffee"), "{out}");
        }

        // A replacement character written literally is editable.
        std::fs::write(&path, "fn coffee() {}\n// caf�\n").unwrap();
        let out = read_whole(&path, View::Auto { anchors }, None, &cache).unwrap();
        assert!(
            !out.contains("not valid UTF-8") && out.contains("|fn coffee"),
            "{out}"
        );
    }

    #[test]
    fn invalid_utf8_across_chunk_boundaries() {
        for (bytes, lossy) in [
            ("aé茶🌱".as_bytes(), false),
            (&b"before\xf0\x9f\x8c"[..], true),
            (&b"a\x80after"[..], true),
            (&b"a\xe9\nafter"[..], true),
        ] {
            for size in 1..=bytes.len() {
                let mut check = Utf8Check::default();
                for chunk in bytes.chunks(size) {
                    check.feed(chunk);
                }
                assert_eq!(check.lossy(), lossy, "{bytes:?}, {size}");
            }
        }
    }

    /// Line ranges are read by streaming the file. The slices must be the
    /// file's own lines, in the order asked, overlapping ranges included,
    /// with a final line that has no newline kept as it is.
    #[test]
    fn streamed_line_ranges_return_the_files_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("five.txt");
        std::fs::write(&path, "one\ntwo\nthree\nfour\nfive").unwrap();

        let out = read_ranges(&path, &["4-9", "2-3", "3-4"], false).unwrap();
        let bodies: Vec<&str> = out.split("─── lines").skip(1).map(str::trim_end).collect();
        assert_eq!(bodies.len(), 3, "{out}");
        assert!(
            bodies[0].contains("4  four") && bodies[0].contains("5  five"),
            "{out}"
        );
        assert!(
            bodies[1].contains("2  two") && bodies[1].contains("3  three"),
            "{out}"
        );
        assert!(
            bodies[2].contains("3  three") && bodies[2].contains("4  four"),
            "{out}"
        );
        assert!(
            !bodies[1].contains("four"),
            "a range keeps only its own lines: {out}"
        );

        let err = read_ranges(&path, &["2-3", "x-y"], false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("x-y") && err.contains("start-end"), "{err}");
        let err = read_ranges(&path, &["6-7", "x-y"], false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("6-7") && err.contains("5 lines"),
            "the first bad range is named: {err}"
        );
    }

    /// A file shown by its header alone (generated or minified) gets its line
    /// count from a streamed pass, which must agree with `count_lines`.
    #[test]
    fn a_header_only_view_counts_lines_like_count_lines() {
        let dir = tempfile::tempdir().unwrap();
        let cache = OutlineCache::new();
        let mut minified = "x".repeat(150_000);
        minified.push_str("\nend");
        for (name, content) in [
            ("package-lock.json", "{\n  \"a\": 1\n}\n".to_string()),
            ("bundle.js", minified),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, &content).unwrap();
            let out = read_whole(&path, View::Auto { anchors: false }, None, &cache).unwrap();
            let lines = count_lines(content.as_bytes());
            assert!(out.contains(&format!("{lines} lines")), "{name}: {out}");
        }
    }

    /// A section that starts past the last line used to succeed with an empty
    /// body. It is an error that names the file's length.
    #[test]
    fn section_past_the_end_is_an_error_naming_the_length() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("two.txt");
        std::fs::write(&path, "alpha\nbeta\n").unwrap();
        let err = read_ranges(&path, &["3-100"], false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("3-100") && err.contains("2 lines"),
            "error must name the range and the length: {err}"
        );
        // An end past EOF still clamps to the last line.
        let out = read_ranges(&path, &["2-100"], false).unwrap();
        assert!(
            out.contains("(line 2 of 2,") && out.contains("2  beta"),
            "{out}"
        );
    }

    /// The CSV outline counted the final newline as a row too.
    #[test]
    fn tabular_rows_ignore_the_final_newline() {
        let csv =
            |text: &str| outline::generate(Path::new("t.csv"), FileType::Tabular, text, usize::MAX);
        let out = csv("a,b\n1,2\n3,4\n");
        assert!(out.contains("rows: 2"), "{out}");
        let unterminated = csv("a,b\n1,2\n3,4");
        assert!(unterminated.contains("rows: 2"), "{unterminated}");
    }

    /// The hash-anchored view keeps a byte-order mark: `tilth_write` checks
    /// anchors against the file as it is on disk, mark included, so a view
    /// that dropped it would hand out a line-1 anchor that never matches.
    #[test]
    fn hashline_view_keeps_the_byte_order_mark() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.py");
        std::fs::write(&path, "\u{feff}import os\n").unwrap();
        let cache = OutlineCache::new();
        let out = read_whole(
            &path,
            View::Full {
                cap: full_cap(),
                anchors: true,
            },
            None,
            &cache,
        )
        .unwrap();
        let hash = format::line_hash("\u{feff}import os".as_bytes());
        assert!(out.contains(&format!("1:{hash:03x}|")), "{out}");
    }

    /// A file under the outline threshold but over the budget was read in
    /// full and cut at the budget, so it showed `entry_0`'s body and hid
    /// `entry_1` to `entry_7`. Its outline fits, and lists all eight.
    #[test]
    fn a_budget_the_full_file_overflows_gets_the_outline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("medium.rs");
        let mut src = String::new();
        for i in 0..8 {
            writeln!(src, "pub fn entry_{i}() {{").unwrap();
            src.push_str(&"    let body_only_marker = 123456789;\n".repeat(30));
            src.push_str("}\n\n");
        }
        assert!(estimate_tokens(src.len() as u64) < TOKEN_THRESHOLD);
        std::fs::write(&path, &src).unwrap();
        let cache = OutlineCache::new();
        let unbudgeted = read_whole(&path, View::Auto { anchors: false }, None, &cache).unwrap();
        assert!(unbudgeted.contains("[full]"), "{unbudgeted}");

        let out = read_whole(&path, View::Auto { anchors: false }, Some(500), &cache).unwrap();
        assert!(out.contains("[outline]"), "{out}");
        assert!(out.contains("fn entry_7"), "{out}");
        assert!(!out.contains("body_only_marker"), "{out}");
        assert!(estimate_tokens(out.len() as u64) <= 500, "{out}");
        // Asked for in full, the file is what was asked for.
        let full = read_whole(
            &path,
            View::Full {
                cap: full_cap(),
                anchors: false,
            },
            Some(500),
            &cache,
        )
        .unwrap();
        assert!(full.contains("[full]"), "{full}");
    }

    /// An outline over the budget was cut mid-entry, so `third` was gone
    /// and the note gave only a token count. Signatures and docs go first,
    /// every name stays, and the note says so.
    #[test]
    fn an_outline_over_the_budget_keeps_every_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("service.ts");
        let mut src = String::new();
        for name in ["first", "second", "third"] {
            writeln!(src, "/** {} */", "Documented at length. ".repeat(6)).unwrap();
            let params: Vec<String> = (0..12).map(|i| format!("argument_{i}: string")).collect();
            writeln!(
                src,
                "export function {name}({}): void {{",
                params.join(", ")
            )
            .unwrap();
            src.push_str(&"  const filler = 'x'.repeat(100);\n".repeat(300));
            src.push_str("}\n");
        }
        assert!(estimate_tokens(src.len() as u64) > TOKEN_THRESHOLD);
        std::fs::write(&path, &src).unwrap();
        let cache = OutlineCache::new();
        let budget = 150;
        let unbudgeted = read_whole(&path, View::Auto { anchors: false }, None, &cache).unwrap();
        assert!(
            estimate_tokens(unbudgeted.len() as u64) > budget,
            "{unbudgeted}"
        );

        let out = read_whole(&path, View::Auto { anchors: false }, Some(budget), &cache).unwrap();
        for name in ["fn first", "fn second", "fn third"] {
            assert!(out.contains(name), "{name} missing:\n{out}");
        }
        assert!(!out.contains("argument_0"), "{out}");
        assert!(out.contains("signatures and docs left out"), "{out}");
        assert!(!out.contains("entries shown"), "{out}");
        assert!(estimate_tokens(out.len() as u64) <= budget, "{out}");
    }

    /// When even the names do not fit, whole entries go from the end, and
    /// the note counts them.
    #[test]
    fn an_outline_cut_by_entries_counts_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("many.rs");
        let mut src = String::new();
        for i in 0..60 {
            writeln!(src, "pub fn function_number_{i}() {{").unwrap();
            src.push_str(&"    let filler = 1234567890;\n".repeat(20));
            src.push_str("}\n");
        }
        assert!(estimate_tokens(src.len() as u64) > TOKEN_THRESHOLD);
        std::fs::write(&path, &src).unwrap();
        let cache = OutlineCache::new();
        let budget = 200;
        let out = read_whole(&path, View::Auto { anchors: false }, Some(budget), &cache).unwrap();
        assert!(out.contains("fn function_number_0\n"), "{out}");
        assert!(!out.contains("function_number_59"), "{out}");
        let shown = out.lines().filter(|l| l.starts_with('[')).count();
        assert!(
            out.contains(&format!(
                "signatures and docs left out; {shown} of 60 entries shown"
            )),
            "{out}"
        );
        assert!(estimate_tokens(out.len() as u64) <= budget, "{out}");
    }

    /// A markdown file with a section `## Two` and a byte that is not
    /// UTF-8 in its first section's body, `filler` lines long.
    fn latin1_markdown(filler: usize) -> Vec<u8> {
        let mut md = b"# One\ncaf\xe9\n".to_vec();
        md.extend(b"body line\n".repeat(filler));
        md.extend(b"## Two\nlast\n");
        md
    }

    /// A markdown file that is not UTF-8 keeps its outline: its headings
    /// are read from the lossy text, as search reads them (#306).
    #[test]
    fn a_markdown_outline_survives_a_byte_that_is_not_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        let md = latin1_markdown(3_000);
        assert!(estimate_tokens(md.len() as u64) > TOKEN_THRESHOLD);
        std::fs::write(&path, &md).unwrap();
        let out = read_whole(
            &path,
            View::Auto { anchors: false },
            None,
            &OutlineCache::new(),
        )
        .unwrap();
        assert!(
            out.contains("[1-3004] # One\n[3003-3004]   ## Two"),
            "{out}"
        );
    }

    /// A heading section of a markdown file that is not UTF-8 resolves,
    /// and a heading it misses gets its closest matches (#306).
    #[test]
    fn a_heading_resolves_in_a_file_that_is_not_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        std::fs::write(&path, latin1_markdown(2)).unwrap();
        let out = read_ranges(&path, &["## Two"], false).unwrap();
        assert!(out.ends_with("5  ## Two\n6  last\n"), "{out}");

        let err = read_ranges(&path, &["## Twoo"], false).unwrap_err();
        assert!(
            err.to_string().contains("Closest matches:\n  ## Two"),
            "{err}"
        );
    }

    /// A Go file shaped like gin's `context.go`, and where its entries are.
    struct GoFile {
        src: String,
        /// The line range of its struct.
        context: (usize, usize),
        /// Each method's name and line range.
        methods: Vec<(String, usize, usize)>,
    }

    /// A [`GoFile`]: a struct, then `methods` methods on it, each with a doc
    /// comment and a long signature.
    fn go_methods(methods: usize) -> GoFile {
        let mut src = String::from(
            "package gin\n\ntype Context struct {\n\tindex    int8\n\tfullPath string\n}\n",
        );
        let mut ranges = Vec::new();
        for i in 0..methods {
            let name = format!("HandlerMethod{i}");
            writeln!(
                src,
                "\n// {name} returns the value bound to key, or the default when the key holds nothing."
            )
            .unwrap();
            let start = src.lines().count() + 1;
            writeln!(
                src,
                "func (c *Context) {name}(key string, defaultValue any, options ...RequestOption) (value any, found bool) {{"
            )
            .unwrap();
            src.push_str(&"\tvalue, found = c.Keys[key]\n".repeat(6));
            src.push_str("\treturn\n}\n");
            ranges.push((name, start, src.lines().count()));
        }
        GoFile {
            src,
            context: (3, 6),
            methods: ranges,
        }
    }

    /// Detail goes until the outline is at most 15 percent of its file, and
    /// every name keeps its line range. A Go test file has no test structure
    /// of its own, so it gets the same code outline.
    #[test]
    fn a_large_outline_costs_at_most_its_share_and_keeps_every_top_level_name() {
        let GoFile { src, methods, .. } = go_methods(80);
        assert!(estimate_tokens(src.len() as u64) > TOKEN_THRESHOLD);
        let dir = tempfile::tempdir().unwrap();
        for name in ["context.go", "context_test.go"] {
            let path = dir.path().join(name);
            std::fs::write(&path, &src).unwrap();
            let out = read_whole(
                &path,
                View::Auto { anchors: false },
                None,
                &OutlineCache::new(),
            )
            .unwrap();
            let (header, body) = out.split_once("\n\n").unwrap();
            assert!(header.ends_with("[outline]"), "{header}");
            assert!(
                body.len() * 100 <= src.len() * 15,
                "{name}: the outline is {} of the file's {} bytes:\n{body}",
                body.len(),
                src.len()
            );
            for (method, start, end) in &methods {
                let range = format!("[{start}-{end}]");
                assert!(
                    body.lines().any(|line| line.starts_with(&range)
                        && (line.ends_with(&format!(" {method}"))
                            || line.contains(&format!(" {method}(")))),
                    "{name}: {range} {method} missing:\n{body}"
                );
            }
        }
    }

    /// An outline named line ranges but not how to read them, and agents
    /// asked the host's reader for an offset and a limit instead (#516). It
    /// ends with the call that reads its first entries, as `tilth_read`
    /// takes it.
    #[test]
    fn an_outline_ends_with_the_call_that_reads_its_lines() {
        let GoFile {
            src,
            context: (struct_start, struct_end),
            methods,
        } = go_methods(80);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.go");
        std::fs::write(&path, &src).unwrap();
        let out = read_whole(
            &path,
            View::Auto { anchors: false },
            None,
            &OutlineCache::new(),
        )
        .unwrap();
        let (_, start, end) = &methods[0];
        let first = format!("\"{struct_start}-{struct_end}\"");
        let second = format!("\"{start}-{end}\"");
        let last = out.lines().last().unwrap();
        assert!(
            last.ends_with(&format!(
                "Read lines with section: {first}, or several with sections: [{first}, {second}]."
            )),
            "{last}"
        );
    }

    /// A line of each language that names another file, and one that runs
    /// something and declares nothing.
    fn undeclaring(lang: Lang) -> [&'static str; 2] {
        match lang {
            Lang::Rust => ["use crate::shop;", "open_the_till!();"],
            Lang::TypeScript | Lang::Tsx | Lang::JavaScript => {
                ["import './shop';", "openTheTill();"]
            }
            Lang::Python => ["import shop", "open_the_till()"],
            Lang::Go => ["import \"shop\"", "openTheTill()"],
            Lang::Java => ["import shop.Till;", "openTheTill();"],
            Lang::Scala | Lang::Kotlin => ["import shop.Till", "openTheTill()"],
            Lang::C | Lang::Cpp => ["#include \"shop.h\"", "OPEN_THE_TILL();"],
            Lang::Ruby => ["require 'shop'", "open_the_till"],
            Lang::Php => ["<?php use Shop\\Till;", "open_the_till();"],
            Lang::Swift => ["import Shop", "openTheTill()"],
            Lang::CSharp => ["using Shop;", "OpenTheTill();"],
            Lang::Elixir => ["import Shop", "open_the_till()"],
            Lang::Bash => ["source ./shop.sh", "open_the_till"],
            Lang::Dockerfile => ["FROM shop", "RUN open-the-till"],
            Lang::Make => ["include shop.mk", "$(call open-the-till)"],
        }
    }

    /// No view of a file that holds more than imports is a heading alone or
    /// its imports alone, and one that leaves lines out says how to read them.
    #[test]
    fn a_file_that_declares_nothing_shows_its_text_in_every_view() {
        let views = [
            View::Auto { anchors: false },
            View::Full {
                cap: 1_000,
                anchors: false,
            },
            View::Signature,
            View::Stripped,
        ];
        let dir = tempfile::tempdir().unwrap();
        for &lang in Lang::ALL {
            let [import, call] = undeclaring(lang);
            let path = dir
                .path()
                .join("shop")
                .with_extension(spec(lang).extensions[0]);
            for calls in [40, 2_000] {
                let source = format!("{import}\n{}", format!("{call}\n").repeat(calls));
                std::fs::write(&path, source).unwrap();
                let cache = OutlineCache::new();
                for view in views {
                    for budget in [Some(200), Some(24_000), None] {
                        let out = read_whole(&path, view, budget, &cache).unwrap();
                        let shown = out.lines().filter(|line| line.ends_with(call)).count();
                        assert!(shown > 0, "{lang:?} in {budget:?}:\n{out}");
                        assert!(
                            shown == calls || out.contains("section"),
                            "{lang:?} in {budget:?}:\n{out}"
                        );
                    }
                }
            }
        }
    }

    /// The start of a file is no whole file, and its heading says so; in a
    /// batch its closing line names the file.
    #[test]
    fn a_file_without_an_outline_is_shown_whole_or_as_its_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("till.js");
        std::fs::write(&path, "openTheTill();\n".repeat(2_000)).unwrap();
        let cache = OutlineCache::new();
        let auto = View::Auto { anchors: false };
        for view in [auto, View::Signature] {
            let whole = read_whole(&path, view, None, &cache).unwrap();
            assert!(header_of(&whole).ends_with("[full]"), "{whole}");
            assert_eq!(whole.matches("openTheTill").count(), 2_000);
            let start = read_whole(&path, view, Some(300), &cache).unwrap();
            assert!(header_of(&start).ends_with("[start of file]"), "{start}");
            assert!(start.ends_with("-2000\"."), "{start}");
        }
        let paths = vec![path.clone(), path.clone()];
        let budget = Some(600);
        let batch = Request::Batch {
            paths,
            view: auto,
            budget,
            deadline: None,
        };
        let batch = read(&batch, &cache).unwrap();
        let of = format!(
            " lines of {} left out",
            tilth_core::program::shown::path(&path)
        );
        assert_eq!(batch.matches(&of).count(), 2, "{batch}");
    }

    /// A test file whose tests are calls shows them where they stand among
    /// what it declares, by its outline and by its lines.
    #[test]
    fn a_test_file_shows_its_tests_among_its_definitions() {
        let case = |n| {
            format!(
                "    it 'opens {n}' do\n{}    end\n",
                "      ring\n".repeat(200)
            )
        };
        let cases: String = (0..20).map(case).collect();
        let source = format!(
            "require 'shop'\n\nmodule Shop\n  describe Till do\n{cases}  end\n\n  def helper\n  end\nend\n"
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("till_spec.rb");
        std::fs::write(&path, source).unwrap();
        let cache = OutlineCache::new();
        let auto = View::Auto { anchors: false };
        let outline = read_whole(&path, auto, None, &cache).unwrap();
        let rows: Vec<&str> = outline.lines().skip(2).collect();
        assert_eq!(
            rows[..5],
            [
                "[1-]   imports: shop",
                "[3-4049]     mod Shop",
                "  [4-4045]     suite: describe(\"Till\")",
                "    [5-206]      test: it(\"opens 0\")",
                "    [207-408]    test: it(\"opens 1\")",
            ]
        );
        assert_eq!(rows[23], "  [4047-4048]  fn helper");
        assert!(outline.contains("section: \"5-206\""), "{outline}");

        let signature = read_whole(&path, View::Signature, None, &cache).unwrap();
        let lines = signature.lines().skip(2);
        let lines: Vec<&str> = lines.map(|line| line.split_once('|').unwrap().1).collect();
        assert_eq!(
            lines[..3],
            ["require 'shop'", "module Shop", "  describe Till do"]
        );
        assert_eq!(
            (lines[3], lines[23]),
            ("    it 'opens 0' do", "  def helper")
        );
        assert_eq!(lines.len(), 24);
    }

    /// A view that is not made of entries names no lines to read, though its
    /// own lines start the way an entry's range does.
    #[test]
    fn a_log_outline_names_no_lines_to_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.log");
        let src = (1..5000).fold(String::new(), |mut s, i| {
            writeln!(s, "[{i}-{}] request served", i + 9).unwrap();
            s
        });
        std::fs::write(&path, src).unwrap();
        let out = read_whole(
            &path,
            View::Auto { anchors: false },
            None,
            &OutlineCache::new(),
        )
        .unwrap();
        assert!(out.lines().next().unwrap().ends_with("[outline]"), "{out}");
        assert!(!out.contains("section:"), "{out}");
    }

    /// The read of a file named `name` holding `src`, within `budget` tokens.
    fn read_within(name: &str, src: &str, budget: u64) -> String {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, src).unwrap();
        read_whole(
            &path,
            View::Auto { anchors: false },
            Some(budget),
            &OutlineCache::new(),
        )
        .unwrap()
    }

    /// An outline and a signature view of a file with a merge conflict say
    /// which side of it they leave out, where that side has more to list.
    #[test]
    fn an_outline_names_the_unread_side_of_a_conflict_that_holds_more() {
        let views = |text: &str| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("m.rs");
            std::fs::write(&path, text).unwrap();
            let cache = OutlineCache::new();
            let outline = read_whole(&path, View::Auto { anchors: false }, Some(1), &cache);
            let signature = read_whole(&path, View::Signature, None, &cache);
            [
                (outline.unwrap(), "[outline]"),
                (signature.unwrap(), "[signature]"),
            ]
        };
        let note = "1 side of a merge conflict holds more entries and was not read: lines 7-8";
        for (out, mode) in views(UNREAD_THEIRS_FIXTURE) {
            assert!(out.contains(&format!("{mode}\n\n> {note}\n")), "{out}");
        }
        let body_alone =
            "fn a() {\n<<<<<<< HEAD\n    if x {\n=======\n    while y {\n>>>>>>> topic\n    }\n}\n";
        for (out, mode) in views(body_alone) {
            assert!(out.contains(mode), "{out}");
            assert!(!out.contains("conflict"), "{out}");
        }
    }

    /// A Python file of one class with `methods` methods, each with a long
    /// signature and a docstring.
    fn one_class(methods: usize) -> String {
        let mut src = String::from("import os\nimport sys\n\n\nclass App:\n");
        for i in 0..methods {
            writeln!(
                src,
                "    def method_{i}(self, request: Request, *, timeout: float = 30.0, retries: int = 3) -> Response:\n        \"\"\"Handle request {i} and return the response it built.\"\"\"\n        return request.get({i})\n"
            )
            .unwrap();
        }
        src
    }

    /// A file built around one class lost every member name when its names
    /// did not fit the budget whole: the outline fell to the class line
    /// alone. Names are cut from the end instead, as for any outline.
    #[test]
    fn a_class_keeps_its_member_names_when_they_do_not_fit_whole() {
        for (methods, budget, at_least) in [(60, 400, 11), (400, 1_500, 150)] {
            let out = read_within("app.py", &one_class(methods), budget);
            assert!(out.contains(" class App\n"), "{out}");
            let names: Vec<&str> = out
                .lines()
                .filter_map(|line| line.split_once(" fn method_").map(|(_, n)| n))
                .collect();
            let first: Vec<String> = (0..names.len()).map(|i| i.to_string()).collect();
            assert_eq!(names, first, "{methods} methods at {budget}:\n{out}");
            assert!(
                names.len() >= at_least,
                "{methods} methods at {budget}: {} names:\n{out}",
                names.len()
            );
        }
    }

    /// A cut outline of anything but code, and a code outline with no entry
    /// to name, said what it left out but not how to read lines.
    #[test]
    fn a_cut_outline_says_how_to_read_lines() {
        let markdown = (0..400).fold(String::new(), |mut s, i| {
            writeln!(
                s,
                "## Section {i}\n\nSome words about section {i}, enough to fill a line.\n"
            )
            .unwrap();
            s
        });
        let yaml = (0..3_000).fold(String::new(), |mut s, i| {
            writeln!(s, "key_{i}: a value that is long enough to count {i}").unwrap();
            s
        });
        let constants = (0..4_000).fold(String::new(), |mut s, i| {
            writeln!(s, "pub const CONSTANT_{i}: u32 = {i};").unwrap();
            s
        });
        for (name, src, budget) in [
            ("doc.md", &markdown, 400),
            ("config.yaml", &yaml, 400),
            ("consts.rs", &constants, 1_500),
        ] {
            let out = read_within(name, src, budget);
            let last = out.lines().last().unwrap();
            assert!(last.contains(" section"), "{name}: {last}");
        }
    }

    /// At every budget up to the whole view, an outline of every kind fits,
    /// or is its header and its closing line, a blank line apart; and a
    /// larger budget shows every entry a smaller one did.
    #[test]
    fn at_every_budget_an_outline_ends_with_its_closing_line() {
        let markdown = |i| format!("## Section {i}\n\n{}\n", "Some words. ".repeat(40));
        let test = |i| {
            format!(
                "test(\"case {i}\", () => {{\n{}}});\n",
                "  run();\n".repeat(80)
            )
        };
        let of = |count, text: &dyn Fn(usize) -> String| (0..count).map(text).collect::<String>();
        let code = go_methods(12).src;
        let auto = View::Auto { anchors: false };
        let capped = View::Full {
            cap: 100,
            anchors: false,
        };
        let cases = [
            ("a.go", code.clone(), auto),
            ("a.go", code, capped),
            ("a.md", of(60, &markdown), auto),
            ("a.md", of(60, &markdown), View::Stripped),
            (
                "a.yaml",
                of(60, &|i| {
                    format!("key_{i}: {}\n", "a long value ".repeat(40))
                }),
                auto,
            ),
            (
                "a.log",
                of(900, &|i| format!("a log line of some length, {i}\n")),
                View::Signature,
            ),
            ("a.csv", of(3_000, &|i| format!("{i},{i},{i}\n")), auto),
            ("a.test.ts", of(40, &test), auto),
        ];
        let dir = tempfile::tempdir().unwrap();
        let cache = OutlineCache::new();
        for (name, src, view) in cases {
            let path = dir.path().join(name);
            std::fs::write(&path, src).unwrap();
            let is_code = matches!(detect_file_type(&path), FileType::Code(_));
            let entries = |out: &str| -> Vec<String> {
                let lines = out
                    .lines()
                    .skip(1)
                    .filter(|l| !l.is_empty() && !l.starts_with("> "));
                // A code entry's text depends on the detail, its range does not.
                let entry = |line: &str| match line.split_once(']') {
                    Some((range, _)) if is_code => Some(range.to_owned()),
                    None if is_code => None,
                    _ => Some(line.to_owned()),
                };
                lines.filter_map(entry).collect()
            };
            let related = Related::Off;
            let show = Show::View { view, related };
            let budget = Some(1);
            let request = Request::One { path, show, budget };
            let mut answer = answer(&request, &cache).unwrap();
            let whole = print_within(&mut answer, None);
            let head = 1 + usize::from(whole.contains("> **full read skipped**"));
            let mut before = Vec::new();
            for budget in 1.. {
                let out = print_within(&mut answer, Some(budget));
                if out == whole {
                    break;
                }
                let context = || format!("{name} in {budget}:\n{out}");
                assert!(!crate::fit::fits(&whole, budget), "{}", context());
                let (above, closing) = out.rsplit_once("\n\n").unwrap();
                assert!(
                    closing.starts_with("> Outline shortened: "),
                    "{}",
                    context()
                );
                assert!(!above.ends_with("\n\n"), "{}", context());
                let now = entries(&out);
                if !crate::fit::fits(&out, budget) {
                    let printed = out.lines().filter(|line| !line.is_empty()).count();
                    assert_eq!(printed, head + 1, "{}", context());
                }
                assert!(now.starts_with(&before), "{}", context());
                before = now;
            }
        }
    }

    /// A folder of more entries than the budget holds lists the first of
    /// them and counts the rest.
    #[test]
    fn a_long_listing_is_cut_by_whole_entries_and_counts_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..300 {
            std::fs::write(dir.path().join(format!("entry_{i}.txt")), "").unwrap();
        }
        let list = |budget| {
            let auto = View::Auto { anchors: false };
            read_whole(dir.path(), auto, budget, &OutlineCache::new()).unwrap()
        };
        let whole = list(None);
        let mut before = 0;
        for budget in (1..).step_by(7) {
            let out = list(Some(budget));
            if out == whole {
                break;
            }
            let last = out.lines().last().unwrap();
            let left = last.strip_prefix("... truncated: ").expect(last);
            let left: usize = left.split(' ').next().unwrap().parse().unwrap();
            let shown = out
                .lines()
                .filter(|line| line.starts_with("  entry_"))
                .count();
            assert_eq!(shown + left, 300, "{out}");
            assert!(shown >= before, "{out}");
            assert!(shown == 0 || crate::fit::fits(&out, budget), "{out}");
            before = shown;
        }
        assert!(before > 250, "{before}");
    }

    /// The closing call names ranges the outline shows, never one the budget
    /// cut from its end.
    #[test]
    fn the_closing_call_names_no_range_the_budget_cut() {
        let mut src = String::from("fn first() {\n}\n");
        for i in 0..3_000 {
            writeln!(src, "pub const CONSTANT_{i}: u32 = {i};").unwrap();
        }
        src.push_str("fn last() {\n}\n");
        let out = read_within("lib.rs", &src, 1_500);
        assert!(!out.contains("fn last"), "{out}");
        let last = out.lines().last().unwrap();
        assert!(
            last.ends_with("Read lines with section: \"1-2\"."),
            "{last}"
        );
    }

    /// The text of a large Rust file, its functions named for `version`, as
    /// long as any other version's. Parses are counted by text, so each test
    /// takes versions of its own.
    fn engine(version: u32) -> String {
        (0..400).fold(String::new(), |mut s, i| {
            let body = format!("    let _x = {i};\n").repeat(20);
            let _ = writeln!(s, "pub fn read_v{version}_{i}() {{\n{body}}}\n");
            s
        })
    }

    /// A read of a code file takes its outline from the cache: a second read
    /// of the unchanged file parses nothing, and a read after it changed
    /// parses the new text once.
    #[test]
    fn a_repeated_read_parses_only_a_changed_file() {
        let (old, new) = (engine(1), engine(2));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("engine.rs");
        let cache = OutlineCache::new();
        let read = || read_whole(&path, View::Auto { anchors: false }, None, &cache).unwrap();

        std::fs::write(&path, &old).unwrap();
        let first = read();
        assert!(first.contains("[outline]"), "{first}");
        assert_eq!(tilth_core::program::parses::of(&old), 1, "the first read");
        assert_eq!(read(), first);
        assert_eq!(tilth_core::program::parses::of(&old), 1, "a second read");

        std::fs::write(&path, &new).unwrap();
        assert!(read().contains("read_v2_0"));
        assert_eq!(
            tilth_core::program::parses::of(&new),
            1,
            "a read after a change"
        );
    }

    /// A file whose text changes while its modification time stays, as
    /// after a copy that keeps times, is outlined from the text the read
    /// holds.
    #[test]
    fn a_read_after_a_change_that_keeps_the_mtime_outlines_the_new_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("engine.rs");
        let cache = OutlineCache::new();
        let read = |cache: &OutlineCache| {
            read_whole(&path, View::Auto { anchors: false }, None, cache).unwrap()
        };

        std::fs::write(&path, engine(3)).unwrap();
        let mtime = fs::metadata(&path).unwrap().modified().unwrap();
        read(&cache);
        std::fs::write(&path, engine(4)).unwrap();
        tilth_core::program::test_readers::set_modified(&path, mtime);

        let fresh = read(&OutlineCache::new());
        assert!(fresh.contains("read_v4_0"), "{fresh}");
        assert!(
            read(&cache) == fresh,
            "the read shows the old text's outline"
        );
    }
}

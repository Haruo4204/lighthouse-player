//! Real libmpv engine, behind the `libmpv` cargo feature.
//!
//! Dynamic loading only — never link-time, never static
//! (LICENSING.md §3: official LGPLv3 `libmpv-2.dll`, unmodified,
//! replaceable, beside the exe; a missing DLL must not break app
//! start). The library is loaded from an explicit path; on Windows
//! with `LOAD_LIBRARY_SEARCH_APPLICATION_DIR |
//! LOAD_LIBRARY_SEARCH_SYSTEM32` so PATH/CWD planting cannot
//! substitute it. No hash/signature check is enforced at runtime —
//! that would defeat LGPL replaceability.
//!
//! The FFI surface is hand-declared from libmpv's ISC-licensed
//! client API headers (~12 functions; swarm 01 §8.1) instead of a
//! binding crate with a build script. Function pointers are copied
//! out of the loaded library.
//!
//! Loading is **lazy and load-once**: nothing touches the DLL
//! until the first engine creation (first Play), and a
//! successfully loaded library (symbols resolved, client-API
//! major verified) is cached process-wide per path and never
//! unloaded. Sequential player sessions therefore never pay
//! repeated `LoadLibrary`/`FreeLibrary` cycles or re-run libmpv
//! global init/teardown between titles. Failures are *not*
//! cached — a missing/wrong-arch/incompatible DLL is retried on
//! the next Play, so fixing the install does not need an app
//! restart; replacing a *working* DLL does (it stays mapped).
//! LGPL replaceability between runs is unaffected. The mpv
//! handle is still destroyed in `Drop`/`shutdown` per engine.
//!
//! Hardware decode ladder (options live in `gate`): embedded
//! playback sets `hwdec=auto-safe` (on Windows: d3d11va with
//! copy-back where zero-copy is not proven safe — deliberate
//! compatibility over zero-copy until E5/E6 prove otherwise on
//! Haruo), mpv falls back to software per file without surfacing
//! an error, `hwdec-current` readback reports what actually
//! engaged, and the state machine's one-shot `hwdec=no` retry
//! (`set_software_decode`) is restored to the configured value
//! on the next load. No silent claim of hardware decode: only
//! the readback counts.
//!
//! This code is compile-checked headlessly (Linux) and its
//! missing-library path is unit-tested, but it has **not** run
//! against a real libmpv build or on Windows — see the E1–E7
//! checklist in `docs/PLAYER_SPIKE.md`.

use std::ffi::{c_char, c_double, c_int, c_ulong, c_void, CString};
use std::path::{Path, PathBuf};

use crate::compat::sanitize_hwdec_current;
use crate::engine::{EngineError, EngineEvent, MpvEngine};
use crate::errors::{classify_mpv_event, MpvEventClass, UnavailableCause};
use crate::gate::{mpv_options, GatedStream, MPV_WINDOWS_WID_OPTIONS};
use crate::tracks::{normalize_lang, parse_track_list, TrackInfo, TrackNode};

/// Bound on raw mpv events consumed per `poll_event` call: a log
/// or property storm cannot spin the UI loop (SPI-23/24).
const MAX_RAW_EVENTS_PER_POLL: usize = 512;

/// Bound on raw mpv events discarded by `load` /
/// `discard_pending_events` when clearing the previous file's
/// queue. Generous vs. the per-poll bound, still finite.
const MAX_DISCARD_RAW_EVENTS: usize = 8192;

/// Bounds for subtitle metadata handed to `sub-add`. Titles come
/// from providers/filenames and languages from addon metadata —
/// both untrusted. `mpv_command` takes an argv array (no shell,
/// no flat-command parsing), so spaces/quotes/semicolons need no
/// escaping and stay literal single arguments; what must be
/// enforced is no control characters (a NUL would make the
/// `CString` conversion reject the whole command) and a hard
/// size cap so a hostile title cannot bloat the track list.
const MAX_SUBTITLE_TITLE_CHARS: usize = 128;
const MAX_SUBTITLE_LANG_CHARS: usize = 35;

/// Sanitize a subtitle title for `sub-add`: control characters
/// become spaces, whitespace collapses, length is capped on a
/// char boundary. `None` when nothing printable remains.
fn sanitize_subtitle_title(title: &str) -> Option<String> {
    let cleaned: String = title
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    Some(
        collapsed
            .chars()
            .take(MAX_SUBTITLE_TITLE_CHARS)
            .collect::<String>()
            .trim_end()
            .to_owned(),
    )
}

/// Sanitize a subtitle language tag for `sub-add`: a BCP-47-ish
/// shape only (2–3 letter primary, 2–8 char alphanumeric
/// subtags, bounded total), normalized through the same table
/// track matching uses (`eng` → `en`, `fas-IR` → `fa-ir`).
/// Unknown-language tags (`und`/`mul`/`zxx`) and anything with
/// separators, spaces, or punctuation are dropped (`None`)
/// rather than forwarded or made fatal.
fn sanitize_subtitle_lang(lang: &str) -> Option<String> {
    let lang = lang.trim();
    if lang.is_empty() || lang.len() > MAX_SUBTITLE_LANG_CHARS {
        return None;
    }
    let mut subtags = lang.split(['-', '_']);
    let primary = subtags.next()?;
    if !(2..=3).contains(&primary.len()) || !primary.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let mut count = 1usize;
    for subtag in subtags {
        count += 1;
        if count > 4
            || !(2..=8).contains(&subtag.len())
            || !subtag.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return None;
        }
    }
    let normalized = normalize_lang(lang);
    match normalized.split('-').next() {
        Some("" | "und" | "mul" | "zxx") => None,
        _ => Some(normalized),
    }
}

/// `sub-add` argv attempts for one subtitle file, most specific
/// first. mpv syntax is `sub-add <url> [<flags> [<title>
/// [<lang>]]]` — title before lang, both positional, so a
/// lang-only add fills the title slot with the normalized lang.
/// When metadata is present the plain `sub-add <path> select`
/// form follows as a fallback: if mpv rejects the metadata form
/// (older build, unexpected tag), the subtitle still loads
/// unlabelled instead of not at all. A rejected `sub-add` adds
/// no track, so the fallback cannot duplicate it; on success
/// the fallback never runs.
fn sub_add_attempts(path: &str, lang: Option<&str>, title: Option<&str>) -> Vec<Vec<String>> {
    let plain = vec!["sub-add".to_owned(), path.to_owned(), "select".to_owned()];
    let lang = lang.and_then(sanitize_subtitle_lang);
    let title = title.and_then(sanitize_subtitle_title);
    let mut with_metadata = plain.clone();
    match (title, lang) {
        (None, None) => return vec![plain],
        (Some(title), None) => with_metadata.push(title),
        (None, Some(lang)) => {
            with_metadata.push(lang.clone());
            with_metadata.push(lang);
        }
        (Some(title), Some(lang)) => {
            with_metadata.push(title);
            with_metadata.push(lang);
        }
    }
    vec![with_metadata, plain]
}

/// Language primaries recognized in a sidecar filename
/// (`Movie.eng.forced.srt`). Mirrors the `normalize_lang` table
/// (its keys and results) plus Norwegian variants, so a
/// trailing title word is never invented as a language.
const KNOWN_FILENAME_LANGS: &[&str] = &[
    "ar", "ara", "arm", "az", "aze", "baq", "be", "bel", "ben", "bg", "bn", "bul", "ca", "cat",
    "ces", "cs", "cy", "cym", "cze", "da", "dan", "de", "deu", "dut", "el", "ell", "en", "eng",
    "es", "est", "et", "eu", "eus", "fa", "fas", "fi", "fin", "fr", "fra", "fre", "ga", "geo",
    "ger", "gl", "gle", "glg", "heb", "he", "hi", "hin", "hr", "hrv", "hu", "hun", "hy", "hye",
    "id", "ind", "is", "isl", "it", "ita", "ja", "jpn", "ka", "kat", "ko", "kor", "ku", "kur",
    "lt", "lav", "lv", "lit", "mac", "may", "mk", "mkd", "ms", "msa", "nb", "nl", "nld", "nn",
    "no", "nor", "per", "pl", "pol", "por", "ps", "pt", "pus", "ron", "ro", "ru", "rus", "sd",
    "sk", "sl", "slk", "slo", "slv", "snd", "spa", "sr", "srp", "sv", "swe", "ta", "tam", "te",
    "tel", "th", "tha", "tr", "tur", "uk", "ukr", "ur", "urd", "vi", "vie", "wel", "zh", "chi",
    "zho",
];

/// Derive `(lang, title)` from a subtitle filename for the
/// path-only engine entry point: trailing flag tokens
/// (`forced`/`sdh`/`cc`/`default`/`full`) and one known
/// language token are peeled off the stem, the rest is the
/// title (`Movie.Title.2024.en-US.sdh.srt` → `en-us`,
/// `Movie Title 2024`). Fetched-subtitle cache files are
/// `<sha256>.<ext>` — a long hex stem is a hash, not a title,
/// and carries no language, so it yields `(None, None)` and
/// the caller must thread real metadata through
/// [`LibMpvEngine::add_subtitle_file_with_metadata`] for those.
fn subtitle_metadata_from_path(path: &Path) -> (Option<String>, Option<String>) {
    let Some(stem) = path.file_stem().map(|s| s.to_string_lossy().into_owned()) else {
        return (None, None);
    };
    if stem.len() >= 32 && stem.bytes().all(|b| b.is_ascii_hexdigit()) {
        return (None, None);
    }
    let mut tokens: Vec<&str> = stem.split('.').filter(|t| !t.is_empty()).collect();
    let strip_flags = |tokens: &mut Vec<&str>| {
        while tokens.last().is_some_and(|t| {
            matches!(
                t.to_ascii_lowercase().as_str(),
                "forced" | "sdh" | "cc" | "default" | "full"
            )
        }) {
            tokens.pop();
        }
    };
    strip_flags(&mut tokens);
    let lang = tokens.last().and_then(|token| {
        let primary = token
            .split(['-', '_'])
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if KNOWN_FILENAME_LANGS.contains(&primary.as_str()) {
            sanitize_subtitle_lang(token)
        } else {
            None
        }
    });
    if lang.is_some() {
        tokens.pop();
        strip_flags(&mut tokens);
    }
    let title = if tokens.is_empty() {
        None
    } else {
        sanitize_subtitle_title(&tokens.join(" ").replace('_', " "))
    };
    (lang, title)
}

type MpvHandle = *mut c_void;

type FnCreateClient = unsafe extern "C" fn(MpvHandle, *const c_char) -> MpvHandle;
type FnCommandRet =
    unsafe extern "C" fn(MpvHandle, *const *const c_char, *mut crate::companion::Node) -> c_int;
type FnFreeNode = unsafe extern "C" fn(*mut crate::companion::Node);
type FnGetPropertyString = unsafe extern "C" fn(MpvHandle, *const c_char) -> *mut c_char;
type FnFree = unsafe extern "C" fn(*mut c_void);
type FnClientApiVersion = unsafe extern "C" fn() -> c_ulong;
type FnCreate = unsafe extern "C" fn() -> MpvHandle;
type FnInitialize = unsafe extern "C" fn(MpvHandle) -> c_int;
type FnTerminateDestroy = unsafe extern "C" fn(MpvHandle);
type FnSetOptionString = unsafe extern "C" fn(MpvHandle, *const c_char, *const c_char) -> c_int;
type FnSetPropertyString = unsafe extern "C" fn(MpvHandle, *const c_char, *const c_char) -> c_int;
type FnCommand = unsafe extern "C" fn(MpvHandle, *const *const c_char) -> c_int;
type FnWaitEvent = unsafe extern "C" fn(MpvHandle, c_double) -> *mut MpvEvent;
type FnObserveProperty = unsafe extern "C" fn(MpvHandle, u64, *const c_char, c_int) -> c_int;
type FnErrorString = unsafe extern "C" fn(c_int) -> *const c_char;
type FnRequestLogMessages = unsafe extern "C" fn(MpvHandle, *const c_char) -> c_int;

/// `mpv_event` from client.h (layout-stable public ABI).
#[repr(C)]
struct MpvEvent {
    event_id: c_int,
    error: c_int,
    reply_userdata: u64,
    data: *mut c_void,
}

/// `mpv_event_property` from client.h.
#[repr(C)]
struct MpvEventProperty {
    name: *const c_char,
    format: c_int,
    data: *mut c_void,
}

/// Leading fields of `mpv_event_end_file` from client.h. Only
/// `reason`/`error` are read; the struct is never constructed.
#[repr(C)]
struct MpvEventEndFile {
    reason: c_int,
    error: c_int,
}

// mpv_event_id values (client.h).
const MPV_EVENT_NONE: c_int = 0;
const MPV_EVENT_SHUTDOWN: c_int = 1;
const MPV_EVENT_START_FILE: c_int = 6;
const MPV_EVENT_END_FILE: c_int = 7;
const MPV_EVENT_FILE_LOADED: c_int = 8;
const MPV_EVENT_SEEK: c_int = 20;
const MPV_EVENT_PLAYBACK_RESTART: c_int = 21;
const MPV_EVENT_PROPERTY_CHANGE: c_int = 22;

// mpv_format values (client.h).
const MPV_FORMAT_STRING: c_int = 1;
const MPV_FORMAT_FLAG: c_int = 3;
const MPV_FORMAT_INT64: c_int = 4;
const MPV_FORMAT_DOUBLE: c_int = 5;
const MPV_FORMAT_NODE: c_int = 6;
const MPV_FORMAT_NODE_ARRAY: c_int = 7;
const MPV_FORMAT_NODE_MAP: c_int = 8;

/// Bounds for copying an mpv node tree (track-list) out of FFI
/// memory (T2-4): total nodes visited, nesting depth, entries
/// per array/map, and bytes scanned per string. A hostile or
/// corrupt container must not make us walk unbounded memory;
/// anything past a bound is truncated/skipped and the pure
/// parser (`tracks::parse_track_list`) counts the result.
const MAX_NODE_BUDGET: usize = 8192;
const MAX_NODE_DEPTH: usize = 6;
const MAX_NODE_ENTRIES: usize = 1024;
const MAX_NODE_STRING_BYTES: usize = 4096;

/// `mpv_node` from client.h. The union is read only according
/// to `format`, only while the owning event is valid (until the
/// next `mpv_wait_event` call), and everything is copied into
/// owned [`TrackNode`]s before returning.
#[repr(C)]
struct MpvNode {
    u: MpvNodeUnion,
    format: c_int,
}

#[repr(C)]
union MpvNodeUnion {
    string: *mut c_char,
    flag: c_int,
    int64: i64,
    double_: c_double,
    list: *mut MpvNodeList,
    ba: *mut c_void,
}

/// `mpv_node_list` from client.h. `keys` is NULL for arrays.
#[repr(C)]
struct MpvNodeList {
    num: c_int,
    values: *mut MpvNode,
    keys: *mut *mut c_char,
}

/// Copy a NUL-terminated FFI string with a hard scan bound.
/// Returns `None` for NULL or when no NUL appears within
/// [`MAX_NODE_STRING_BYTES`] (truncated garbage is skipped,
/// never trusted).
///
/// # Safety
/// `ptr` must be NULL or point to readable memory that stays
/// valid for the call (mpv event-owned strings satisfy this
/// until the next `mpv_wait_event`).
unsafe fn bounded_c_string(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let mut len = 0usize;
    // SAFETY: caller guarantees readable memory; the scan is
    // bounded and stops at the first NUL.
    while len < MAX_NODE_STRING_BYTES && unsafe { *ptr.add(len) } != 0 {
        len += 1;
    }
    if len == MAX_NODE_STRING_BYTES {
        return None;
    }
    // SAFETY: `len` bytes before the NUL are readable per above.
    let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, len) };
    Some(String::from_utf8_lossy(bytes).into_owned())
}

/// Copy an `mpv_node` tree into owned [`TrackNode`]s under the
/// node bounds. Unknown/byte-array formats become
/// [`TrackNode::Null`]; malformed list headers (negative/huge
/// `num`, NULL values) truncate rather than read out of bounds.
///
/// # Safety
/// `node` must point to a valid `mpv_node` owned by the current
/// mpv event (valid until the next `mpv_wait_event` call), and
/// any list's `values`/`keys` arrays must be valid for `num`
/// entries — that is mpv's own construction contract; the
/// bounds here cap how much of a valid-but-absurd tree we copy,
/// they cannot defend against mpv itself lying about `num`.
unsafe fn copy_node(node: *const MpvNode, depth: usize, budget: &mut usize) -> TrackNode {
    if node.is_null() || depth > MAX_NODE_DEPTH || *budget == 0 {
        return TrackNode::Null;
    }
    *budget -= 1;
    // SAFETY: caller guarantees a valid node; fields are read
    // by value / copied before the event expires.
    let (format, u) = unsafe { ((*node).format, std::ptr::addr_of!((*node).u)) };
    match format {
        MPV_FORMAT_STRING => {
            // SAFETY: format guarantees the string arm.
            let ptr = unsafe { (*u).string };
            // SAFETY: mpv-owned string, valid for this event.
            unsafe { bounded_c_string(ptr) }.map_or(TrackNode::Null, TrackNode::Str)
        }
        MPV_FORMAT_FLAG => {
            // SAFETY: format guarantees the flag arm.
            TrackNode::Bool(unsafe { (*u).flag } != 0)
        }
        MPV_FORMAT_INT64 => {
            // SAFETY: format guarantees the int64 arm.
            TrackNode::Int(unsafe { (*u).int64 })
        }
        MPV_FORMAT_DOUBLE => {
            // SAFETY: format guarantees the double arm.
            TrackNode::Float(unsafe { (*u).double_ })
        }
        MPV_FORMAT_NODE_ARRAY | MPV_FORMAT_NODE_MAP => {
            // SAFETY: format guarantees the list arm.
            let list = unsafe { (*u).list };
            if list.is_null() {
                return TrackNode::Null;
            }
            // SAFETY: non-null list header from mpv.
            let (num, values, keys) = unsafe { ((*list).num, (*list).values, (*list).keys) };
            if num < 0 || (num > 0 && values.is_null()) {
                return TrackNode::Null;
            }
            let count = (num as usize).min(MAX_NODE_ENTRIES);
            let mut items = Vec::with_capacity(count);
            for i in 0..count {
                if *budget == 0 {
                    break;
                }
                // SAFETY: i < num and values is mpv's array of
                // `num` nodes for this event.
                let child = unsafe { values.add(i) };
                // SAFETY: child is a valid node per above.
                items.push(unsafe { copy_node(child, depth + 1, budget) });
            }
            if format == MPV_FORMAT_NODE_ARRAY {
                TrackNode::Array(items)
            } else {
                if keys.is_null() {
                    return TrackNode::Null;
                }
                let mut entries = Vec::with_capacity(items.len());
                for (i, value) in items.into_iter().enumerate() {
                    // SAFETY: keys is mpv's array of `num` key
                    // pointers for maps; i < num.
                    let key_ptr = unsafe { *keys.add(i) };
                    // SAFETY: mpv-owned key string for this event.
                    if let Some(key) = unsafe { bounded_c_string(key_ptr) } {
                        entries.push((key, value));
                    }
                }
                TrackNode::Map(entries)
            }
        }
        // MPV_FORMAT_NONE / BYTE_ARRAY / future formats.
        _ => TrackNode::Null,
    }
}

// mpv_end_file_reason values live in `errors::mpv_end_reason`
// (strict classification, SPI-24).

/// Client API major version this code is written against.
const EXPECTED_API_MAJOR: c_ulong = 2;

#[derive(Clone, Copy)]
struct Api {
    client_api_version: FnClientApiVersion,
    create: FnCreate,
    initialize: FnInitialize,
    terminate_destroy: FnTerminateDestroy,
    set_option_string: FnSetOptionString,
    set_property_string: FnSetPropertyString,
    command: FnCommand,
    wait_event: FnWaitEvent,
    observe_property: FnObserveProperty,
    error_string: FnErrorString,
    request_log_messages: FnRequestLogMessages,
}

/// Default libmpv filename beside the executable, per platform.
/// Windows is the shipping target; the others exist so the loader
/// can be exercised in development.
pub fn default_library_filename() -> &'static str {
    if cfg!(windows) {
        "libmpv-2.dll"
    } else if cfg!(target_os = "macos") {
        "libmpv.2.dylib"
    } else {
        "libmpv.so.2"
    }
}

fn load_library(path: &Path) -> Result<libloading::Library, EngineError> {
    // Distinguish absent DLL (reinstall restores it) from a
    // present-but-unloadable one (wrong arch/corrupt): different
    // honest user messages (see `errors`).
    if !path.exists() {
        return Err(EngineError::Unavailable(
            UnavailableCause::LibraryMissing
                .reason("libmpv library not found beside the application"),
        ));
    }
    // SAFETY: loading a library runs its initializers. The path is
    // explicit (beside the exe or caller-supplied), never searched
    // via PATH/CWD; on Windows the search flags additionally pin
    // dependency resolution to the application dir + System32.
    #[cfg(windows)]
    {
        use libloading::os::windows::{
            Library as WindowsLibrary, LOAD_LIBRARY_SEARCH_APPLICATION_DIR,
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        };
        let library = unsafe {
            WindowsLibrary::load_with_flags(
                path,
                LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        }
        .map_err(|_| {
            EngineError::Unavailable(
                UnavailableCause::LibraryUnloadable.reason("libmpv could not be loaded"),
            )
        })?;
        Ok(libloading::Library::from(library))
    }
    #[cfg(not(windows))]
    {
        unsafe { libloading::Library::new(path) }.map_err(|_| {
            EngineError::Unavailable(
                UnavailableCause::LibraryUnloadable.reason("libmpv could not be loaded"),
            )
        })
    }
}

macro_rules! symbol {
    ($library:expr, $name:literal, $ty:ty) => {{
        // SAFETY: $name/$ty are the client.h declarations. The
        // pointer is copied out; the owning Library is leaked
        // into the process-wide cache and never unloads, so it
        // outlives every call (see module docs).
        let symbol = unsafe { $library.get::<$ty>($name) }.map_err(|_| {
            EngineError::Unavailable(
                UnavailableCause::SymbolsMissing.reason("libmpv is missing required symbols"),
            )
        })?;
        *symbol
    }};
}

/// A successfully loaded libmpv: resolved symbols plus the
/// library handle that must stay mapped for them to remain
/// callable. Leaked into [`LIBRARY_CACHE`] on first success and
/// never unloaded (module docs: lazy, load-once).
struct LoadedLibrary {
    api: Api,
    /// Extra entry points for the interface client. Playback works
    /// without them.
    companion: Option<crate::companion::CompanionApi>,
    _library: libloading::Library,
}

/// Process-wide load-once cache, keyed by canonical library
/// path. Only successes are inserted; the mutex serialises the
/// first load so two racing engine creations cannot load the
/// DLL twice (the player thread's single-default-engine slot
/// already prevents the common case; `load_from` is public).
static LIBRARY_CACHE: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, &'static LoadedLibrary>>,
> = std::sync::OnceLock::new();

fn library_cache_key(path: &Path) -> PathBuf {
    // Canonicalise so `dir/libmpv-2.dll` and `dir/./libmpv-2.dll`
    // share one load; a missing file cannot canonicalise and
    // keys by its literal path (it will fail and not be cached).
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Load (or reuse) the library at `path`: symbols resolved and
/// client-API major verified before caching, so an incompatible
/// DLL is re-examined on every attempt instead of poisoning the
/// process. Errors are the same honest `Unavailable` causes as
/// a direct load.
fn cached_library(path: &Path) -> Result<&'static LoadedLibrary, EngineError> {
    let cache = LIBRARY_CACHE.get_or_init(|| std::sync::Mutex::new(Default::default()));
    // Poison recovery: the map holds only leaked references;
    // a panic elsewhere must not wedge every future Play.
    let mut cache = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = library_cache_key(path);
    if let Some(loaded) = cache.get(&key) {
        return Ok(loaded);
    }
    let library = load_library(path)?;
    let api = Api {
        client_api_version: symbol!(library, b"mpv_client_api_version\0", FnClientApiVersion),
        create: symbol!(library, b"mpv_create\0", FnCreate),
        initialize: symbol!(library, b"mpv_initialize\0", FnInitialize),
        terminate_destroy: symbol!(library, b"mpv_terminate_destroy\0", FnTerminateDestroy),
        set_option_string: symbol!(library, b"mpv_set_option_string\0", FnSetOptionString),
        set_property_string: symbol!(library, b"mpv_set_property_string\0", FnSetPropertyString),
        command: symbol!(library, b"mpv_command\0", FnCommand),
        wait_event: symbol!(library, b"mpv_wait_event\0", FnWaitEvent),
        observe_property: symbol!(library, b"mpv_observe_property\0", FnObserveProperty),
        error_string: symbol!(library, b"mpv_error_string\0", FnErrorString),
        request_log_messages: symbol!(library, b"mpv_request_log_messages\0", FnRequestLogMessages),
    };
    // SAFETY: resolved from the loaded library above.
    let version = unsafe { (api.client_api_version)() };
    if version >> 16 != EXPECTED_API_MAJOR {
        return Err(EngineError::Unavailable(
            UnavailableCause::ApiIncompatible.reason("libmpv client API version is incompatible"),
        ));
    }
    let companion = (|| {
        Ok::<_, EngineError>(crate::companion::CompanionApi {
            create_client: symbol!(library, b"mpv_create_client\0", FnCreateClient),
            destroy: symbol!(library, b"mpv_destroy\0", FnTerminateDestroy),
            command_ret: symbol!(library, b"mpv_command_ret\0", FnCommandRet),
            free_node: symbol!(library, b"mpv_free_node_contents\0", FnFreeNode),
            get_string: symbol!(library, b"mpv_get_property_string\0", FnGetPropertyString),
            set_string: symbol!(library, b"mpv_set_property_string\0", FnSetPropertyString),
            free: symbol!(library, b"mpv_free\0", FnFree),
        })
    })()
    .ok();
    let loaded: &'static LoadedLibrary = Box::leak(Box::new(LoadedLibrary {
        api,
        companion,
        _library: library,
    }));
    cache.insert(key, loaded);
    Ok(loaded)
}

#[cfg(test)]
fn library_is_cached(path: &Path) -> bool {
    LIBRARY_CACHE
        .get()
        .and_then(|cache| cache.lock().ok())
        .is_some_and(|cache| cache.contains_key(&library_cache_key(path)))
}

/// The real libmpv-backed engine.
///
/// `Send` (it may move onto the player thread, where it is then
/// created/used/destroyed — see `player_thread`) but not
/// `Sync`: the raw handle must never be called concurrently.
pub struct LibMpvEngine {
    // `handle` is destroyed in our `Drop` impl. `_library` is
    // the load-once cache entry: it never unloads, so `api`
    // pointers stay valid for the process lifetime.
    handle: MpvHandle,
    api: Api,
    _library: &'static LoadedLibrary,
    duration_secs: f64,
    position_secs: f64,
    buffering_percent: Option<f64>,
    pending_seek: Option<f64>,
    pending_events: std::collections::VecDeque<EngineEvent>,
    /// Last `track-list` readback (sanitized/capped).
    tracks: Vec<TrackInfo>,
    /// Tracks dropped/malformed in the last parse (diagnostics).
    dropped_tracks: usize,
    /// Last `hwdec-current` readback, sanitized.
    hwdec_current: Option<String>,
    /// A load has been attempted: only then can queued events
    /// be stale (from a previous file) and worth draining.
    has_loaded: bool,
    /// `Cell` is Send but not Sync: makes the engine `!Sync`
    /// while keeping it movable to the player thread.
    _not_sync: std::marker::PhantomData<std::cell::Cell<()>>,
}

// SAFETY: every engine operation takes `&mut self`, the type
// is `!Sync` (see `_not_sync`), and the handle is destroyed in
// `Drop`/`shutdown` on whichever thread owns the engine. Moving
// the engine therefore transfers sole ownership; it can never
// be called concurrently. The intended path creates it on the
// player thread (`ThreadedEngine::spawn_default`) so in
// practice it never moves after creation at all. This remains
// unverified against a real DLL on Windows until E1/E7.
unsafe impl Send for LibMpvEngine {}

impl LibMpvEngine {
    /// Load libmpv from beside the current executable (the
    /// shipping layout) and create an instance. `wid` is the
    /// child-window handle on Windows, `None` elsewhere/headless.
    ///
    /// Any failure — DLL missing, wrong architecture, incompatible
    /// API major, missing symbols, rejected option — is
    /// [`EngineError::Unavailable`], never a panic, so the caller
    /// can fall back to [`crate::UnavailableEngine`] and the rest
    /// of the app is unaffected.
    pub fn load_default(wid: Option<i64>) -> Result<Self, EngineError> {
        let exe = std::env::current_exe().map_err(|_| {
            EngineError::Unavailable("could not locate the application directory".to_owned())
        })?;
        let dir = exe.parent().ok_or_else(|| {
            EngineError::Unavailable("could not locate the application directory".to_owned())
        })?;
        Self::load_from(&dir.join(default_library_filename()), wid)
    }

    /// Load libmpv from an explicit path.
    pub fn load_from(path: &Path, wid: Option<i64>) -> Result<Self, EngineError> {
        // Validate before any DLL work: Some(0)/negative/wide
        // is not an embeddable handle, and mpv would treat
        // wid=0 as "open my own window" — silently un-embedding
        // video the app believes is in its layout.
        let wid = crate::geometry::validate_wid(wid).map_err(|reason| {
            EngineError::Unavailable(UnavailableCause::InitFailed.reason(reason))
        })?;
        // Lazy + load-once: first Play loads, later sessions
        // reuse; failures are not cached (module docs).
        let loaded = cached_library(path)?;
        let api = loaded.api;

        // SAFETY: resolved from the cached library above; null
        // is checked before any use.
        let handle = unsafe { (api.create)() };
        if handle.is_null() {
            return Err(EngineError::Unavailable(
                UnavailableCause::InitFailed.reason("libmpv could not create an instance"),
            ));
        }

        let mut engine = Self {
            handle,
            api,
            _library: loaded,
            duration_secs: 0.0,
            position_secs: 0.0,
            buffering_percent: None,
            pending_seek: None,
            pending_events: std::collections::VecDeque::new(),
            tracks: Vec::new(),
            dropped_tracks: 0,
            hwdec_current: None,
            has_loaded: false,
            _not_sync: std::marker::PhantomData,
        };

        // Hardening + embedding options, before initialize. A
        // rejected option is fatal to engine creation: silently
        // playing without e.g. `load-scripts=no` would break the
        // security posture the option list exists for. The option
        // *name* is safe to report; values here are our constants.
        for (name, value) in mpv_options(wid) {
            engine.set_option(&name, &value).map_err(|_| {
                EngineError::Unavailable(
                    UnavailableCause::InitFailed
                        .reason(&format!("libmpv rejected a required option: {name}")),
                )
            })?;
        }

        // SAFETY: handle is live and options are set.
        let rc = unsafe { (engine.api.initialize)(engine.handle) };
        if rc < 0 {
            return Err(EngineError::Unavailable(
                UnavailableCause::InitFailed.reason("libmpv could not initialize"),
            ));
        }

        crate::companion::attach(loaded.companion, engine.handle);
        engine.observe(1, "time-pos", MPV_FORMAT_DOUBLE);
        engine.observe(2, "duration", MPV_FORMAT_DOUBLE);
        engine.observe(3, "pause", MPV_FORMAT_FLAG);
        engine.observe(4, "paused-for-cache", MPV_FORMAT_FLAG);
        engine.observe(5, "cache-buffering-state", MPV_FORMAT_INT64);
        // Track + hardware-decode readback (T2-4). track-list is
        // a node tree; hwdec-current a plain string. Both are
        // parsed bounded in poll_event and pushed as
        // TracksChanged / HwdecCurrentChanged. Unverified
        // against a real DLL until E5 — failures here degrade
        // to empty/unknown readback, never to a crash.
        engine.observe(6, "track-list", MPV_FORMAT_NODE);
        engine.observe(7, "hwdec-current", MPV_FORMAT_STRING);
        // Log messages are requested but currently dropped in
        // poll_event: routing them to tracing needs URL redaction
        // first (swarm 01 §8.2). Requesting "warn" keeps the
        // queue behaviour identical to the final design.
        if let Ok(level) = CString::new("warn") {
            // SAFETY: handle is live; level is NUL-terminated.
            unsafe { (engine.api.request_log_messages)(engine.handle, level.as_ptr()) };
        }

        Ok(engine)
    }

    /// Path the default loader would use, for diagnostics/UI copy.
    pub fn default_library_path() -> Option<PathBuf> {
        std::env::current_exe()
            .ok()?
            .parent()
            .map(|dir| dir.join(default_library_filename()))
    }

    /// Last reported track list (same as `MpvEngine::track_list`).
    pub fn tracks(&self) -> &[TrackInfo] {
        &self.tracks
    }

    /// Last reported `hwdec-current` (same as
    /// `MpvEngine::hwdec_current`).
    pub fn hwdec_current(&self) -> Option<&str> {
        self.hwdec_current.as_deref()
    }

    /// Track entries dropped/malformed in the last `track-list`
    /// parse (cap, dedupe, unknown type, …). Diagnostics only.
    pub fn dropped_tracks(&self) -> usize {
        self.dropped_tracks
    }

    /// Add an external subtitle file with its language and
    /// title, so the track mpv reports back carries both
    /// instead of no language and a cache-hash filename.
    /// `lang`/`title` are untrusted (addon/provider metadata):
    /// they are sanitized and bounded by [`sub_add_attempts`],
    /// a malformed lang is dropped rather than forwarded, and
    /// if mpv rejects the metadata form of `sub-add` the plain
    /// form is tried before giving up — the subtitle loading
    /// unlabelled beats it not loading. The path-only
    /// [`MpvEngine::add_subtitle_file`] derives what it can
    /// from the filename; fetched cache files (`<sha256>.srt`)
    /// need this entry point with the real lang/title.
    pub fn add_subtitle_file_with_metadata(
        &mut self,
        path: &Path,
        lang: Option<&str>,
        title: Option<&str>,
    ) -> Result<(), EngineError> {
        let path = path.to_string_lossy().into_owned();
        let mut last_error = None;
        for attempt in sub_add_attempts(&path, lang, title) {
            let args: Vec<&str> = attempt.iter().map(String::as_str).collect();
            match self.run_command(&args) {
                Ok(()) => return Ok(()),
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error.unwrap_or_else(|| {
            EngineError::CommandFailed("subtitle could not be added".to_owned())
        }))
    }

    fn load_inner(&mut self, source: &GatedStream, resume_secs: f64) -> Result<(), EngineError> {
        // Retained-property reset, before `loadfile` so the new
        // file starts unpaused with the configured decoder.
        self.set_property("pause", "no")?;
        self.set_property("hwdec", &Self::configured_hwdec())?;
        // Retained subtitle/audio correction properties must
        // not leak into the next title (team-13): the state
        // machine re-applies a restored/scoped correction
        // after load when one exists for this title.
        self.set_property("sub-delay", "0")?;
        self.set_property("sub-speed", "1")?;
        self.set_property("audio-delay", "0")?;
        self.set_property("sub-codepage", "auto")?;
        // loadfile returns before the demuxer opens. Attach options to the
        // playlist entry so resume and headers survive that async boundary
        // and mpv restores its defaults when the entry unloads.
        let mut options = Vec::new();
        if let Some(fields) = source.headers().mpv_http_header_fields() {
            // Quote the whole header list inside the file-option list.
            options.push(format!("http-header-fields=%{}%{fields}", fields.len()));
        }
        if resume_secs > 0.0 {
            options.push(format!("start={resume_secs}"));
        }
        let url = source.url().as_str().to_owned();
        if options.is_empty() {
            return self.run_command(&["loadfile", &url, "replace"]);
        }
        let options = options.join(",");
        // mpv 0.38 inserted a playlist index before the per-file options.
        self.run_command(&["loadfile", &url, "replace", "-1", &options])
            .or_else(|_| self.run_command(&["loadfile", &url, "replace", &options]))
    }

    /// Configured `hwdec` value, single-sourced from the gate
    /// option list applied at engine creation. Restored on
    /// every load so a one-shot software-decode retry
    /// (`hwdec=no`) never leaks into the next title.
    fn configured_hwdec() -> String {
        // Single-sourced from the embedding option table where
        // `hwdec` actually lives. (Reading `mpv_options(None)`
        // here was a latent bug: the no-wid list has no `hwdec`
        // entry, so this always fell through to the hardcoded
        // default and would have silently reverted a future
        // gate-side ladder change on every load.)
        MPV_WINDOWS_WID_OPTIONS
            .iter()
            .find(|(name, _)| *name == "hwdec")
            .map(|(_, value)| (*value).to_owned())
            .unwrap_or_else(|| "auto-safe".to_owned())
    }

    /// Discard raw mpv events already queued from the previous
    /// file, bounded so a log/property storm cannot hang the
    /// load. Events mpv generates after this drain but before
    /// `loadfile` replaces the file can still arrive; the old
    /// file's `END_FILE` (reason STOP) is classified benign in
    /// `poll_event`, and the state machine discards its own
    /// queue before load, so the residual window is property
    /// changes racing the replace — generation-tagging events
    /// at the thread boundary is the complete fix if that ever
    /// bites in practice (unverified against a real DLL).
    fn drain_raw_events(&mut self) {
        if self.handle.is_null() {
            return;
        }
        for _ in 0..MAX_DISCARD_RAW_EVENTS {
            // SAFETY: handle is live; timeout 0 = non-blocking.
            // The event pointer is mpv-owned and only its id is
            // read, before the next wait_event call.
            let event_ptr = unsafe { (self.api.wait_event)(self.handle, 0.0) };
            if event_ptr.is_null() {
                break;
            }
            // SAFETY: non-null event from mpv.
            if unsafe { (*event_ptr).event_id } == MPV_EVENT_NONE {
                break;
            }
        }
    }

    fn set_option(&mut self, name: &str, value: &str) -> Result<(), EngineError> {
        let name_c = CString::new(name)
            .map_err(|_| EngineError::CommandFailed("invalid option name".to_owned()))?;
        let value_c = CString::new(value)
            .map_err(|_| EngineError::CommandFailed("invalid option value".to_owned()))?;
        // SAFETY: handle is live; both strings are NUL-terminated
        // and outlive the call.
        let rc =
            unsafe { (self.api.set_option_string)(self.handle, name_c.as_ptr(), value_c.as_ptr()) };
        self.check(rc)
    }

    fn set_property(&mut self, name: &str, value: &str) -> Result<(), EngineError> {
        let name_c = CString::new(name)
            .map_err(|_| EngineError::CommandFailed("invalid property name".to_owned()))?;
        let value_c = CString::new(value)
            .map_err(|_| EngineError::CommandFailed("invalid property value".to_owned()))?;
        // SAFETY: handle is live; both strings are NUL-terminated
        // and outlive the call.
        let rc = unsafe {
            (self.api.set_property_string)(self.handle, name_c.as_ptr(), value_c.as_ptr())
        };
        self.check(rc)
    }

    fn observe(&mut self, id: u64, name: &str, format: c_int) {
        if let Ok(name_c) = CString::new(name) {
            // SAFETY: handle is live; name is NUL-terminated.
            unsafe {
                (self.api.observe_property)(self.handle, id, name_c.as_ptr(), format);
            }
        }
    }

    fn run_command(&mut self, args: &[&str]) -> Result<(), EngineError> {
        let c_args: Vec<CString> = args
            .iter()
            .map(|arg| CString::new(*arg))
            .collect::<Result<_, _>>()
            .map_err(|_| EngineError::CommandFailed("invalid command argument".to_owned()))?;
        let mut pointers: Vec<*const c_char> = c_args.iter().map(|arg| arg.as_ptr()).collect();
        pointers.push(std::ptr::null());
        // SAFETY: handle is live; pointers is NULL-terminated and
        // every CString outlives the call.
        let rc = unsafe { (self.api.command)(self.handle, pointers.as_ptr()) };
        self.check(rc)
    }

    fn check(&self, rc: c_int) -> Result<(), EngineError> {
        if rc >= 0 {
            Ok(())
        } else {
            Err(EngineError::CommandFailed(self.error_message(rc)))
        }
    }

    fn error_message(&self, rc: c_int) -> String {
        // SAFETY: mpv_error_string returns a static string or NULL.
        let ptr = unsafe { (self.api.error_string)(rc) };
        if ptr.is_null() {
            return format!("libmpv error {rc}");
        }
        // SAFETY: non-null static NUL-terminated string from mpv.
        let message = unsafe { std::ffi::CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned();
        // mpv error strings are generic ("loading failed", …) and
        // do not embed URLs; still, never forward anything that
        // looks like one.
        if message.contains("://") {
            format!("libmpv error {rc}")
        } else {
            message
        }
    }
}

impl Drop for LibMpvEngine {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            crate::companion::detach(self.handle);
            // SAFETY: handle was created by mpv_create and not yet
            // destroyed; the library is still loaded (fields drop
            // after this impl).
            unsafe { (self.api.terminate_destroy)(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

impl MpvEngine for LibMpvEngine {
    fn load(&mut self, source: &GatedStream, resume_secs: f64) -> Result<(), EngineError> {
        // Cross-load hygiene (engine load contract): discard
        // the previous file's queued events, clear retained
        // pause, and restore configured hwdec — mpv retains
        // both properties across `loadfile`, so without this a
        // new title can start paused (UI says Playing, no
        // property-change event ever corrects it) or stuck in
        // a previous load's one-shot software decode.
        if self.has_loaded {
            self.pending_events.clear();
            self.drain_raw_events();
        }
        self.has_loaded = true;
        self.duration_secs = 0.0;
        self.position_secs = resume_secs;
        self.pending_seek = None;
        self.buffering_percent = None;
        // New file: no track list until mpv reports one.
        // hwdec-current is kept (it is a decoder property, not
        // a file property) and re-emitted on FileLoaded.
        self.tracks.clear();
        self.dropped_tracks = 0;
        let result = self.load_inner(source, resume_secs);
        if result.is_err() {
            // Failure before `loadfile` replaced the file would
            // leave the previous title playing behind the
            // caller's Error state. Stop best-effort; the
            // original error is the one reported.
            let _ = self.stop();
        }
        result
    }

    fn pause(&mut self) -> Result<(), EngineError> {
        self.set_property("pause", "yes")
    }

    fn resume(&mut self) -> Result<(), EngineError> {
        self.set_property("pause", "no")
    }

    fn seek_to(&mut self, position_secs: f64) -> Result<(), EngineError> {
        self.pending_seek = Some(position_secs);
        let target = position_secs.to_string();
        self.run_command(&["seek", &target, "absolute+exact"])
    }

    fn set_volume(&mut self, volume: f64) -> Result<(), EngineError> {
        self.set_property("volume", &volume.to_string())
    }

    fn set_muted(&mut self, muted: bool) -> Result<(), EngineError> {
        self.set_property("mute", if muted { "yes" } else { "no" })
    }

    fn set_speed(&mut self, speed: f64) -> Result<(), EngineError> {
        self.set_property("speed", &speed.to_string())
    }

    fn add_subtitle_file(&mut self, path: &Path) -> Result<(), EngineError> {
        // Path-only entry point: pass whatever lang/title the
        // filename itself declares (sidecar convention) so the
        // reported track is labelled; cache-hash names yield no
        // metadata and keep the plain command. Callers that
        // know the real lang/title should use
        // `add_subtitle_file_with_metadata`.
        let (lang, title) = subtitle_metadata_from_path(path);
        self.add_subtitle_file_with_metadata(path, lang.as_deref(), title.as_deref())
    }

    fn add_subtitle_file_with_metadata(
        &mut self,
        path: &Path,
        lang: Option<&str>,
        title: Option<&str>,
    ) -> Result<(), EngineError> {
        // Trait entry point for callers holding
        // `dyn MpvEngine` (player thread, boxed factory):
        // without this override the trait default would fall
        // back to the path-only add and silently strip the
        // lang/title. Delegates to the inherent method, which
        // sanitizes/bounds the metadata and falls back to the
        // plain `sub-add` if mpv rejects the metadata form.
        LibMpvEngine::add_subtitle_file_with_metadata(self, path, lang, title)
    }

    fn select_audio_track(&mut self, id: Option<i64>) -> Result<(), EngineError> {
        self.set_property(
            "aid",
            &id.map_or_else(|| "no".to_owned(), |id| id.to_string()),
        )
    }

    fn select_subtitle_track(&mut self, id: Option<i64>) -> Result<(), EngineError> {
        // `sid` only: selecting a subtitle must never touch `aid`
        // (SPI-07).
        self.set_property(
            "sid",
            &id.map_or_else(|| "no".to_owned(), |id| id.to_string()),
        )
    }

    fn set_sub_delay(&mut self, delay_secs: f64) -> Result<(), EngineError> {
        self.set_property("sub-delay", &delay_secs.to_string())
    }

    fn set_sub_scale(&mut self, scale: f64) -> Result<(), EngineError> {
        self.set_property("sub-scale", &scale.to_string())
    }

    fn set_sub_speed(&mut self, speed: f64) -> Result<(), EngineError> {
        self.set_property("sub-speed", &speed.to_string())
    }

    fn set_audio_delay(&mut self, delay_secs: f64) -> Result<(), EngineError> {
        self.set_property("audio-delay", &delay_secs.to_string())
    }

    fn set_subtitle_codepage(
        &mut self,
        encoding: crate::encoding::SubtitleEncoding,
    ) -> Result<(), EngineError> {
        // Before `sub-add`: libass decodes at add time.
        self.set_property("sub-codepage", encoding.mpv_codepage())
    }

    fn set_software_decode(&mut self) -> Result<(), EngineError> {
        // One-shot hwdec=no (SPI-04). Whether the property change
        // reconfigures the VO live or needs the following exact
        // seek is E5 verification; the state machine issues that
        // seek immediately after this returns.
        self.set_property("hwdec", "no")
    }

    fn stop(&mut self) -> Result<(), EngineError> {
        self.pending_seek = None;
        self.pending_events.clear();
        self.tracks.clear();
        self.dropped_tracks = 0;
        self.run_command(&["stop"])
    }

    fn shutdown(&mut self) -> Result<(), EngineError> {
        self.pending_seek = None;
        self.pending_events.clear();
        self.tracks.clear();
        self.hwdec_current = None;
        if !self.handle.is_null() {
            crate::companion::detach(self.handle);
            // SAFETY: as in Drop; nulling prevents double-destroy.
            unsafe { (self.api.terminate_destroy)(self.handle) };
            self.handle = std::ptr::null_mut();
        }
        Ok(())
    }

    fn poll_event(&mut self) -> Option<EngineEvent> {
        if let Some(event) = self.pending_events.pop_front() {
            return Some(event);
        }
        if self.handle.is_null() {
            return None;
        }
        for _ in 0..MAX_RAW_EVENTS_PER_POLL {
            // SAFETY: handle is live; timeout 0 = non-blocking.
            // The returned event pointer is owned by mpv and valid
            // until the next wait_event call; we copy out of it
            // before returning/looping.
            let event_ptr = unsafe { (self.api.wait_event)(self.handle, 0.0) };
            if event_ptr.is_null() {
                return None;
            }
            // SAFETY: non-null event from mpv, copied by value.
            let (event_id, error, data) =
                unsafe { ((*event_ptr).event_id, (*event_ptr).error, (*event_ptr).data) };
            match event_id {
                MPV_EVENT_NONE => return None,
                MPV_EVENT_SHUTDOWN => return Some(EngineEvent::Shutdown),
                MPV_EVENT_FILE_LOADED => {
                    // Re-emit last hwdec-current for this load:
                    // mpv only reports it on change, and the
                    // state machine cleared it on load, so
                    // without this an unchanged decoder would
                    // read as "unknown" forever.
                    if self.hwdec_current.is_some() {
                        self.pending_events
                            .push_back(EngineEvent::HwdecCurrentChanged(
                                self.hwdec_current.clone(),
                            ));
                    }
                    return Some(EngineEvent::FileLoaded {
                        duration_secs: self.duration_secs,
                    });
                }
                MPV_EVENT_PLAYBACK_RESTART => {
                    if let Some(target) = self.pending_seek.take() {
                        self.pending_events.push_back(EngineEvent::PlaybackStarted);
                        return Some(EngineEvent::Seeked {
                            position_secs: target,
                        });
                    }
                    return Some(EngineEvent::PlaybackStarted);
                }
                MPV_EVENT_END_FILE => {
                    if data.is_null() {
                        continue;
                    }
                    // SAFETY: END_FILE data is mpv_event_end_file.
                    let (reason, end_error) = unsafe {
                        let end = &*(data as *const MpvEventEndFile);
                        (end.reason, end.error)
                    };
                    match classify_mpv_event(event_id, Some(reason)) {
                        MpvEventClass::Ended => {
                            self.pending_seek = None;
                            return Some(EngineEvent::Ended);
                        }
                        MpvEventClass::TerminalError => {
                            self.pending_seek = None;
                            return Some(EngineEvent::Error(self.error_message(end_error)));
                        }
                        // STOP/QUIT/REDIRECT: our own stop, or a
                        // redirect mpv handles internally.
                        _ => continue,
                    }
                }
                MPV_EVENT_PROPERTY_CHANGE => {
                    if data.is_null() {
                        continue;
                    }
                    // SAFETY: PROPERTY_CHANGE data is
                    // mpv_event_property; name/data copied out
                    // before the next wait_event call.
                    let (name, format, value_ptr) = unsafe {
                        let property = &*(data as *const MpvEventProperty);
                        let name = if property.name.is_null() {
                            String::new()
                        } else {
                            std::ffi::CStr::from_ptr(property.name)
                                .to_string_lossy()
                                .into_owned()
                        };
                        (name, property.format, property.data)
                    };
                    if value_ptr.is_null() {
                        // Property became unavailable (e.g. no
                        // file loaded): readback goes honestly
                        // empty/unknown instead of going stale.
                        match name.as_str() {
                            "track-list" if !self.tracks.is_empty() => {
                                self.tracks.clear();
                                return Some(EngineEvent::TracksChanged(Vec::new()));
                            }
                            "hwdec-current" if self.hwdec_current.is_some() => {
                                self.hwdec_current = None;
                                return Some(EngineEvent::HwdecCurrentChanged(None));
                            }
                            _ => continue,
                        }
                    }
                    match (name.as_str(), format) {
                        ("time-pos", MPV_FORMAT_DOUBLE) => {
                            // SAFETY: format guarantees f64 data.
                            self.position_secs = unsafe { *(value_ptr as *const c_double) };
                            return Some(EngineEvent::Position {
                                position_secs: self.position_secs,
                                duration_secs: self.duration_secs,
                            });
                        }
                        ("duration", MPV_FORMAT_DOUBLE) => {
                            // SAFETY: format guarantees f64 data.
                            self.duration_secs = unsafe { *(value_ptr as *const c_double) };
                            continue;
                        }
                        ("pause", MPV_FORMAT_FLAG) => {
                            // SAFETY: format guarantees int flag data.
                            let paused = unsafe { *(value_ptr as *const c_int) } != 0;
                            return Some(if paused {
                                EngineEvent::Paused
                            } else {
                                EngineEvent::Resumed
                            });
                        }
                        ("paused-for-cache", MPV_FORMAT_FLAG) => {
                            // SAFETY: format guarantees int flag data.
                            let buffering = unsafe { *(value_ptr as *const c_int) } != 0;
                            return Some(if buffering {
                                EngineEvent::Buffering {
                                    percent: self.buffering_percent,
                                }
                            } else {
                                EngineEvent::BufferingEnded
                            });
                        }
                        ("cache-buffering-state", MPV_FORMAT_INT64) => {
                            // SAFETY: format guarantees i64 data.
                            let percent = unsafe { *(value_ptr as *const i64) };
                            self.buffering_percent = Some(percent as f64);
                            continue;
                        }
                        ("track-list", MPV_FORMAT_NODE) => {
                            // SAFETY: format guarantees value_ptr
                            // points to an mpv_node owned by this
                            // event; copy_node copies everything
                            // out, bounded, before the next
                            // wait_event call.
                            let mut budget = MAX_NODE_BUDGET;
                            let node =
                                unsafe { copy_node(value_ptr as *const MpvNode, 0, &mut budget) };
                            let parsed = parse_track_list(&node);
                            self.dropped_tracks = parsed.dropped + parsed.malformed;
                            if parsed.tracks == self.tracks {
                                continue;
                            }
                            self.tracks = parsed.tracks;
                            return Some(EngineEvent::TracksChanged(self.tracks.clone()));
                        }
                        ("hwdec-current", MPV_FORMAT_STRING) => {
                            // SAFETY: format guarantees value_ptr
                            // points to a char* owned by this
                            // event; bounded_c_string copies it
                            // out before the next wait_event.
                            let raw =
                                unsafe { bounded_c_string(*(value_ptr as *const *const c_char)) };
                            let current = sanitize_hwdec_current(raw.as_deref());
                            if current == self.hwdec_current {
                                continue;
                            }
                            self.hwdec_current = current;
                            return Some(EngineEvent::HwdecCurrentChanged(
                                self.hwdec_current.clone(),
                            ));
                        }
                        _ => continue,
                    }
                }
                MPV_EVENT_START_FILE | MPV_EVENT_SEEK => continue,
                _ => {
                    // Strict classification (SPI-24): unknown ids
                    // and benign raw errors are never fatal.
                    debug_assert_eq!(classify_mpv_event(event_id, None), MpvEventClass::Benign);
                    let _ = error;
                    continue;
                }
            }
        }
        // Raw-event budget spent; remainder drains next poll.
        None
    }

    fn discard_pending_events(&mut self) {
        self.pending_events.clear();
        self.drain_raw_events();
    }

    fn track_list(&self) -> &[TrackInfo] {
        &self.tracks
    }

    fn hwdec_current(&self) -> Option<&str> {
        self.hwdec_current.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_wid_fails_before_dll_and_is_init_failed() {
        // Even with a missing DLL, Some(0) reports the wid
        // defect, not LibraryMissing — and never reaches mpv,
        // where wid=0 means "open my own window".
        let path = Path::new("/nonexistent/chez-haruo/libmpv-2.dll");
        match LibMpvEngine::load_from(path, Some(0)) {
            Err(EngineError::Unavailable(reason)) => {
                assert!(reason.contains("wid"), "{reason}");
            }
            Err(other) => panic!("expected Unavailable, got {other:?}"),
            Ok(_) => panic!("expected Unavailable, got an engine"),
        }
    }

    #[test]
    fn failed_loads_are_not_cached_and_retry_honestly() {
        // Load-once caches successes only: a missing DLL must
        // be re-examined next Play (user may have installed it),
        // never remembered as a permanent failure.
        let path = Path::new("/nonexistent/chez-haruo/libmpv-2.dll");
        for _ in 0..2 {
            assert!(matches!(
                LibMpvEngine::load_from(path, None),
                Err(EngineError::Unavailable(_))
            ));
            assert!(!library_is_cached(path));
        }
        // Cache keys canonicalise: ./ spellings share one load.
        let exe = std::env::current_exe().unwrap();
        let dotted = exe
            .parent()
            .unwrap()
            .join(".")
            .join(exe.file_name().unwrap());
        assert_eq!(library_cache_key(&exe), library_cache_key(&dotted));
    }

    #[test]
    fn configured_hwdec_matches_gate_ladder() {
        let gate_value = MPV_WINDOWS_WID_OPTIONS
            .iter()
            .find(|(name, _)| *name == "hwdec")
            .map(|(_, value)| *value)
            .expect("gate ladder defines hwdec");
        assert_eq!(LibMpvEngine::configured_hwdec(), gate_value);
    }

    #[test]
    fn missing_library_is_graceful_unavailable() {
        let path = Path::new("/nonexistent/chez-haruo/libmpv-2.dll");
        match LibMpvEngine::load_from(path, None) {
            Err(EngineError::Unavailable(_)) => {}
            Err(other) => panic!("expected Unavailable, got {other:?}"),
            Ok(_) => panic!("expected Unavailable, got an engine"),
        }
    }

    // Hand-built mpv_node memory (mock FFI fixture — no real
    // DLL involved) exercising the bounded walker + parser the
    // way a real track-list event would.
    #[test]
    fn copy_node_walks_track_list_fixture_bounded() {
        use crate::tracks::TrackKind;
        let audio = CString::new("audio").unwrap();
        let aac = CString::new("aac").unwrap();
        let key_id = CString::new("id").unwrap();
        let key_type = CString::new("type").unwrap();
        let key_codec = CString::new("codec").unwrap();
        let key_selected = CString::new("selected").unwrap();

        let mut fields = vec![
            MpvNode {
                u: MpvNodeUnion { int64: 2 },
                format: MPV_FORMAT_INT64,
            },
            MpvNode {
                u: MpvNodeUnion {
                    string: audio.as_ptr() as *mut c_char,
                },
                format: MPV_FORMAT_STRING,
            },
            MpvNode {
                u: MpvNodeUnion {
                    string: aac.as_ptr() as *mut c_char,
                },
                format: MPV_FORMAT_STRING,
            },
            MpvNode {
                u: MpvNodeUnion { flag: 1 },
                format: MPV_FORMAT_FLAG,
            },
        ];
        let mut keys: Vec<*mut c_char> = vec![
            key_id.as_ptr() as *mut c_char,
            key_type.as_ptr() as *mut c_char,
            key_codec.as_ptr() as *mut c_char,
            key_selected.as_ptr() as *mut c_char,
        ];
        let mut map_list = MpvNodeList {
            num: 4,
            values: fields.as_mut_ptr(),
            keys: keys.as_mut_ptr(),
        };
        let mut tracks = vec![MpvNode {
            u: MpvNodeUnion {
                list: &mut map_list,
            },
            format: MPV_FORMAT_NODE_MAP,
        }];
        let mut root_list = MpvNodeList {
            num: 1,
            values: tracks.as_mut_ptr(),
            keys: std::ptr::null_mut(),
        };
        let root = MpvNode {
            u: MpvNodeUnion {
                list: &mut root_list,
            },
            format: MPV_FORMAT_NODE_ARRAY,
        };

        let mut budget = MAX_NODE_BUDGET;
        // SAFETY: fixture memory above outlives the call, as
        // mpv event memory would until the next wait_event.
        let node = unsafe { copy_node(&root, 0, &mut budget) };
        let parsed = parse_track_list(&node);
        assert_eq!(parsed.tracks.len(), 1);
        assert_eq!(parsed.tracks[0].id, 2);
        assert_eq!(parsed.tracks[0].kind, TrackKind::Audio);
        assert_eq!(parsed.tracks[0].codec, "aac");
        assert!(parsed.tracks[0].selected);

        // Budget exhaustion truncates to Null, never walks on.
        let mut budget = 1;
        // SAFETY: same fixture.
        let node = unsafe { copy_node(&root, 0, &mut budget) };
        assert!(matches!(node, TrackNode::Array(ref items) if items.is_empty()));

        // Malformed list header (negative num) is Null.
        let mut bad_list = MpvNodeList {
            num: -3,
            values: std::ptr::null_mut(),
            keys: std::ptr::null_mut(),
        };
        let bad = MpvNode {
            u: MpvNodeUnion {
                list: &mut bad_list,
            },
            format: MPV_FORMAT_NODE_ARRAY,
        };
        let mut budget = MAX_NODE_BUDGET;
        // SAFETY: same fixture style.
        assert_eq!(unsafe { copy_node(&bad, 0, &mut budget) }, TrackNode::Null);
    }

    #[test]
    fn bounded_c_string_caps_scan() {
        let short = CString::new("d3d11va").unwrap();
        // SAFETY: valid NUL-terminated fixture string.
        assert_eq!(
            unsafe { bounded_c_string(short.as_ptr()) }.as_deref(),
            Some("d3d11va")
        );
        // SAFETY: NULL is explicitly handled.
        assert_eq!(unsafe { bounded_c_string(std::ptr::null()) }, None);
        let long = CString::new("x".repeat(MAX_NODE_STRING_BYTES + 10)).unwrap();
        // SAFETY: valid fixture string, longer than the bound.
        assert_eq!(unsafe { bounded_c_string(long.as_ptr()) }, None);
    }

    #[test]
    fn sub_add_passes_title_then_lang_as_single_argv_entries() {
        // mpv syntax: sub-add <url> [<flags> [<title> [<lang>]]].
        // mpv_command takes an argv array (no shell, no flat
        // parsing), so spaces/quotes/semicolons in the path or
        // title must stay literal single arguments, never split
        // or escaped into extra commands.
        let attempts = sub_add_attempts(
            "/tmp/My Movie; \"quoted\".srt",
            Some("eng"),
            Some("English (SDH); not-a-command"),
        );
        assert_eq!(
            attempts,
            vec![
                vec![
                    "sub-add".to_owned(),
                    "/tmp/My Movie; \"quoted\".srt".to_owned(),
                    "select".to_owned(),
                    "English (SDH); not-a-command".to_owned(),
                    "en".to_owned(),
                ],
                // Fallback if mpv rejects the metadata form.
                vec![
                    "sub-add".to_owned(),
                    "/tmp/My Movie; \"quoted\".srt".to_owned(),
                    "select".to_owned(),
                ],
            ]
        );
    }

    #[test]
    fn sub_add_lang_only_uses_lang_as_positional_title() {
        // Lang is positional after title, so a lang-only add
        // still needs a title slot; the normalized lang fills it.
        let attempts = sub_add_attempts("/tmp/cache.srt", Some("fas-IR"), None);
        assert_eq!(attempts[0][3], "fa-ir");
        assert_eq!(attempts[0][4], "fa-ir");
        assert_eq!(attempts.len(), 2, "metadata form keeps its fallback");
    }

    #[test]
    fn sub_add_title_only_omits_lang_and_no_metadata_is_plain() {
        let attempts = sub_add_attempts("/tmp/movie.srt", None, Some("Director's Cut"));
        assert_eq!(
            attempts[0],
            vec!["sub-add", "/tmp/movie.srt", "select", "Director's Cut"]
        );
        // No usable metadata: exactly the old plain command, and
        // no redundant second attempt.
        assert_eq!(
            sub_add_attempts("/tmp/movie.srt", None, None),
            vec![vec!["sub-add", "/tmp/movie.srt", "select"]]
        );
        assert_eq!(
            sub_add_attempts("/tmp/movie.srt", Some("und"), Some("  \n\t ")),
            vec![vec!["sub-add", "/tmp/movie.srt", "select"]]
        );
    }

    #[test]
    fn sub_add_metadata_is_sanitized_and_bounded() {
        // Control characters (incl. NUL, which CString would
        // reject) are stripped/collapsed; the title is capped.
        let long_title = format!("A\0B\nC\t{}", "x".repeat(500));
        let attempts = sub_add_attempts("/tmp/movie.srt", Some("en"), Some(&long_title));
        let title = &attempts[0][3];
        assert!(title.starts_with("A B C "), "got {title:?}");
        assert!(title.chars().count() <= MAX_SUBTITLE_TITLE_CHARS);
        assert!(!title.chars().any(char::is_control));

        // A malformed/hostile lang is dropped, not forwarded and
        // not fatal: the title form still goes out.
        for bad in [
            "en; sub-remove 1",
            "en/us",
            "../en",
            "e",
            "english-us-extra-long-subtag-chain-over-limit",
            "mul",
            "zxx",
            "",
        ] {
            let attempts = sub_add_attempts("/tmp/movie.srt", Some(bad), Some("Title"));
            assert_eq!(
                attempts[0],
                vec!["sub-add", "/tmp/movie.srt", "select", "Title"],
                "lang {bad:?} must be dropped"
            );
        }
    }

    #[test]
    fn subtitle_metadata_derived_from_sidecar_filename() {
        let meta = |name: &str| subtitle_metadata_from_path(Path::new(name));
        assert_eq!(
            meta("/subs/Movie.eng.forced.srt"),
            (Some("en".to_owned()), Some("Movie".to_owned()))
        );
        assert_eq!(
            meta("/subs/Movie.Title.2024.en-US.sdh.srt"),
            (
                Some("en-us".to_owned()),
                Some("Movie Title 2024".to_owned())
            )
        );
        assert_eq!(meta("/subs/Movie.srt"), (None, Some("Movie".to_owned())));
        assert_eq!(meta("/subs/ara.srt"), (Some("ar".to_owned()), None));
        // A trailing word that is not a known language code is
        // part of the title, never invented as a language.
        assert_eq!(
            meta("/subs/Movie.part1.srt"),
            (None, Some("Movie part1".to_owned()))
        );
        // Fetched-subtitle cache files are `<sha256>.<ext>`: the
        // hash is not a title and carries no language, so the
        // plain command is used until the caller threads the
        // real lang/title through the metadata entry point.
        let hash = "a".repeat(64);
        assert_eq!(meta(&format!("/cache/{hash}.srt")), (None, None));
    }

    #[test]
    fn non_library_file_is_graceful_unavailable() {
        // A real file that is not a shared library.
        let path = std::env::current_exe().unwrap();
        // The test binary itself may actually load on some
        // platforms as a PIE; only assert it does not panic and
        // does not produce a usable engine without symbols.
        match LibMpvEngine::load_from(&path, None) {
            Err(EngineError::Unavailable(_)) => {}
            Err(other) => panic!("expected Unavailable, got {other:?}"),
            Ok(_) => panic!("test binary must not become an engine"),
        }
    }
}

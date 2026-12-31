//! A second client on the running mpv instance.
//!
//! Playback state belongs to the player thread. Some interface needs are
//! read-only or cosmetic, and must never delay it: a small copy of the
//! picture for the glass controls, how far the stream is buffered, decoder
//! facts, and subtitle styling. mpv supports several clients per instance,
//! each with its own handle, so these calls do not touch the player
//! thread's command queue or its events.
//!
//! The engine owns the instance. It drops this client before destroying
//! mpv, because `mpv_terminate_destroy` waits for every other client.

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::sync::Mutex;

pub(crate) type Handle = *mut c_void;

#[repr(C)]
pub(crate) struct Node {
    value: NodeValue,
    format: c_int,
}

#[repr(C)]
union NodeValue {
    string: *mut c_char,
    int64: i64,
    list: *mut NodeList,
    bytes: *mut ByteArray,
}

#[repr(C)]
struct NodeList {
    num: c_int,
    values: *mut Node,
    keys: *mut *mut c_char,
}

#[repr(C)]
struct ByteArray {
    data: *mut c_void,
    size: usize,
}

const FORMAT_STRING: c_int = 1;
const FORMAT_INT64: c_int = 4;
const FORMAT_MAP: c_int = 8;
const FORMAT_BYTES: c_int = 9;

#[derive(Clone, Copy)]
pub(crate) struct CompanionApi {
    pub create_client: unsafe extern "C" fn(Handle, *const c_char) -> Handle,
    pub destroy: unsafe extern "C" fn(Handle),
    pub command_ret: unsafe extern "C" fn(Handle, *const *const c_char, *mut Node) -> c_int,
    pub free_node: unsafe extern "C" fn(*mut Node),
    pub get_string: unsafe extern "C" fn(Handle, *const c_char) -> *mut c_char,
    pub set_string: unsafe extern "C" fn(Handle, *const c_char, *const c_char) -> c_int,
    pub free: unsafe extern "C" fn(*mut c_void),
}

struct Companion {
    api: CompanionApi,
    handle: Handle,
    /// The instance this client belongs to.
    owner: Handle,
}

// SAFETY: libmpv client handles may be used from any thread; the mutex
// around the only instance keeps calls on this handle sequential.
unsafe impl Send for Companion {}

impl Drop for Companion {
    fn drop(&mut self) {
        // SAFETY: created by create_client and destroyed only here.
        unsafe { (self.api.destroy)(self.handle) };
    }
}

static ACTIVE: Mutex<Option<Companion>> = Mutex::new(None);

pub(crate) fn attach(api: Option<CompanionApi>, owner: Handle) {
    let Some(api) = api else { return };
    // SAFETY: `owner` is an initialized instance; the name is static.
    let handle = unsafe { (api.create_client)(owner, c"interface".as_ptr()) };
    if handle.is_null() {
        return;
    }
    if let Ok(mut active) = ACTIVE.lock() {
        *active = Some(Companion { api, handle, owner });
    }
}

/// Must run before the instance is destroyed.
pub(crate) fn detach(owner: Handle) {
    let mut active = ACTIVE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if active.as_ref().is_some_and(|client| client.owner == owner) {
        *active = None;
    }
}

/// A small RGBA copy of the current picture, as shown in the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Average blocks of a BGRX image down to `target` pixels across.
fn shrink(data: &[u8], width: usize, height: usize, stride: usize, target: usize) -> Option<Frame> {
    if width == 0
        || height == 0
        || stride < width * 4
        || data.len() < stride * (height - 1) + width * 4
    {
        return None;
    }
    let out_width = target.min(width).max(1);
    let out_height = (height * out_width / width).max(1);
    let mut rgba = Vec::with_capacity(out_width * out_height * 4);
    // Four samples per block remove most aliasing at a fixed cost.
    let sample = |position: usize, count: usize, size: usize, quarter: usize| {
        ((position * 4 + quarter) * size / (count * 4)).min(size - 1)
    };
    for y in 0..out_height {
        let rows = [
            sample(y, out_height, height, 1),
            sample(y, out_height, height, 3),
        ];
        for x in 0..out_width {
            let columns = [
                sample(x, out_width, width, 1),
                sample(x, out_width, width, 3),
            ];
            let mut sum = [0u32; 3];
            for row in rows {
                for column in columns {
                    let at = row * stride + column * 4;
                    sum[0] += u32::from(data[at + 2]);
                    sum[1] += u32::from(data[at + 1]);
                    sum[2] += u32::from(data[at]);
                }
            }
            rgba.extend(sum.map(|value| (value / 4) as u8));
            rgba.push(255);
        }
    }
    Some(Frame {
        width: out_width as u32,
        height: out_height as u32,
        rgba,
    })
}

/// Copy the displayed picture, reduced to `target_width`. Blocks for the
/// time mpv needs to read the picture back: call it off the UI thread.
pub fn frame(target_width: u32) -> Option<Frame> {
    let active = ACTIVE.lock().ok()?;
    let client = active.as_ref()?;
    let arguments = [
        c"screenshot-raw".as_ptr(),
        c"window".as_ptr(),
        std::ptr::null(),
    ];
    let mut result = Node {
        value: NodeValue { int64: 0 },
        format: 0,
    };
    // SAFETY: live handle, NULL-terminated argument list, writable result.
    if unsafe { (client.api.command_ret)(client.handle, arguments.as_ptr(), &mut result) } < 0 {
        return None;
    }
    // SAFETY: mpv filled `result`; it stays valid until free_node below.
    let frame = unsafe { read_frame(&result, target_width as usize) };
    // SAFETY: `result` was filled by mpv and is released exactly once.
    unsafe { (client.api.free_node)(&mut result) };
    frame
}

unsafe fn read_frame(result: &Node, target: usize) -> Option<Frame> {
    if result.format != FORMAT_MAP {
        return None;
    }
    // SAFETY: the format states which union member is valid.
    let list = unsafe { result.value.list.as_ref() }?;
    let (mut width, mut height, mut stride) = (0i64, 0i64, 0i64);
    let mut packed = false;
    let mut bytes: Option<&ByteArray> = None;
    for index in 0..usize::try_from(list.num).ok()?.min(16) {
        // SAFETY: a map holds `num` keys and `num` values.
        let (key, node) = unsafe {
            (
                CStr::from_ptr(*list.keys.add(index)).to_bytes(),
                &*list.values.add(index),
            )
        };
        // SAFETY: as above, the format selects the member.
        unsafe {
            match (key, node.format) {
                (b"w", FORMAT_INT64) => width = node.value.int64,
                (b"h", FORMAT_INT64) => height = node.value.int64,
                (b"stride", FORMAT_INT64) => stride = node.value.int64,
                (b"format", FORMAT_STRING) => {
                    packed = CStr::from_ptr(node.value.string).to_bytes() == b"bgr0";
                }
                (b"data", FORMAT_BYTES) => bytes = node.value.bytes.as_ref(),
                _ => {}
            }
        }
    }
    let bytes = bytes.filter(|bytes| packed && !bytes.data.is_null())?;
    // SAFETY: mpv owns `size` readable bytes at `data` until free_node.
    let data = unsafe { std::slice::from_raw_parts(bytes.data.cast::<u8>(), bytes.size) };
    shrink(
        data,
        usize::try_from(width).ok()?,
        usize::try_from(height).ok()?,
        usize::try_from(stride).ok()?,
        target,
    )
}

fn property(client: &Companion, name: &CStr) -> Option<String> {
    // SAFETY: live handle and a NUL-terminated name.
    let value = unsafe { (client.api.get_string)(client.handle, name.as_ptr()) };
    if value.is_null() {
        return None;
    }
    // SAFETY: a non-null result is a NUL-terminated string we must free.
    let text = unsafe { CStr::from_ptr(value) }
        .to_string_lossy()
        .into_owned();
    // SAFETY: allocated by mpv and released exactly once.
    unsafe { (client.api.free)(value.cast()) };
    (!text.is_empty()).then_some(text)
}

/// Facts about the running stream, for the interface only.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StreamFacts {
    /// Playback time up to which data is already available.
    pub buffered_until: Option<f64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub decoder: Option<String>,
    pub dropped_frames: Option<u64>,
    /// Frame rate of the file, before any display adjustment.
    pub fps: Option<f64>,
}

pub fn stream_facts() -> StreamFacts {
    let Ok(active) = ACTIVE.lock() else {
        return StreamFacts::default();
    };
    let Some(client) = active.as_ref() else {
        return StreamFacts::default();
    };
    let number = |name| property(client, name).and_then(|value| value.parse::<u32>().ok());
    StreamFacts {
        fps: property(client, c"container-fps").and_then(|value| value.parse().ok()),
        buffered_until: property(client, c"demuxer-cache-time")
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|value| value.is_finite() && *value >= 0.0),
        width: number(c"video-params/w"),
        height: number(c"video-params/h"),
        video_codec: property(client, c"video-format"),
        audio_codec: property(client, c"audio-codec-name"),
        decoder: property(client, c"hwdec-current"),
        dropped_frames: property(client, c"frame-drop-count").and_then(|value| value.parse().ok()),
    }
}

/// Cosmetic settings the interface may change. Everything else stays with
/// the player thread.
const TUNABLE: &[&str] = &[
    "panscan",
    "sub-scale",
    "sub-pos",
    "sub-color",
    "sub-back-color",
    "sub-border-style",
    "sub-outline-size",
    "sub-shadow-offset",
    "sub-outline-color",
    "sub-blur",
    "sub-font",
    "sub-margin-y",
    "sub-line-spacing",
    "sub-ass-override",
];

/// Returns whether mpv accepted the value.
pub fn tune(name: &str, value: &str) -> bool {
    if !TUNABLE.contains(&name) {
        return false;
    }
    let (Ok(name), Ok(value)) = (CString::new(name), CString::new(value)) else {
        return false;
    };
    let Ok(active) = ACTIVE.lock() else {
        return false;
    };
    active.as_ref().is_some_and(|client| {
        // SAFETY: live handle and NUL-terminated strings.
        unsafe { (client.api.set_string)(client.handle, name.as_ptr(), value.as_ptr()) >= 0 }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_shrink_to_the_requested_width_in_rgba_order() {
        // 8x4 BGRX with two padding bytes per row: left blue, right red.
        let (width, height, stride) = (8usize, 4usize, 34usize);
        let mut data = vec![0u8; stride * height];
        for y in 0..height {
            for x in 0..width {
                let at = y * stride + x * 4;
                data[at + if x < 4 { 0 } else { 2 }] = 200;
            }
        }
        let frame = shrink(&data, width, height, stride, 2).unwrap();
        assert_eq!((frame.width, frame.height), (2, 1));
        assert_eq!(frame.rgba, [0, 0, 200, 255, 200, 0, 0, 255]);
        assert!(shrink(&data[..40], width, height, stride, 2).is_none());
        assert!(shrink(&data, 0, height, stride, 2).is_none());
    }

    #[test]
    fn only_cosmetic_settings_are_accepted() {
        assert!(!tune("load-scripts", "yes"));
        assert!(!tune("sub-scale", "1"), "no engine is running");
    }
}

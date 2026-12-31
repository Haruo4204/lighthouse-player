//! Windows `wid` child-window embedding (swarm 01 §4.1/§5).
//!
//! Compiled only on `cfg(all(windows, feature = "libmpv"))`,
//! against raw Win32 declarations to avoid a `windows`-crate
//! dependency. The pure decisions (geometry, DPI, fullscreen
//! rect, message translation, wheel/click state machines) live
//! in `crate::geometry` and are unit-tested headlessly; this
//! module is the thin unsafe shell around them. It is
//! type-checked standalone for `x86_64-pc-windows-msvc` (see
//! below) but has **not run on Windows**: E1–E3 in
//! `docs/PLAYER_SPIKE.md` §5 (child visibility/airspace, input/
//! focus, geometry on real hardware) remain the gate before any
//! behaviour is claimed.
//!
//! Standalone type-check (no linker, no C toolchain, no deps —
//! the full-crate Windows check needs `lib.exe` for unrelated
//! C dependencies):
//!
//! ```text
//! # harness.rs:  #[path = ".../geometry.rs"] mod geometry;
//! #              #[path = ".../windows_embed.rs"] pub mod windows_embed;
//! rustc --edition 2021 --crate-type lib \
//!   --target x86_64-pc-windows-msvc --emit=metadata harness.rs
//! ```
//!
//! # Shape
//!
//! We own a container child window sized to the video rectangle
//! (reserved bars around it — nothing GPUI-drawn ever overlaps
//! it) and pass *its* HWND as mpv's `wid`; mpv creates its own
//! child inside. A transparent input-capture sibling sits above
//! the container and forwards input to the app's sink.
//!
//! # Creation contract
//!
//! - Call [`EmbeddedSurface::create_with_sink`] on the thread
//!   that owns the parent (GPUI foreground) window, with the
//!   parent's HWND and the initial video rect in **physical
//!   pixels** in parent client coordinates
//!   (`geometry::physical_rect_of` converts logical layout).
//!   The surface is `!Send`/`!Sync` and every method must be
//!   called from the creating thread; `try_set_bounds` reports
//!   [`EmbedError::WrongThread`] instead of issuing Win32 calls
//!   from the wrong thread.
//! - Pass `wid_value()` to `LibMpvEngine::load_from(.., Some(wid))`
//!   *after* creation and keep the surface alive for the whole
//!   life of the engine: mpv's window is a grandchild of the
//!   container.
//! - Shutdown order: stop/destroy the mpv engine first, then
//!   drop (or [`EmbeddedSurface::destroy`]) the surface, then
//!   destroy the parent. Dropping on the wrong thread leaks the
//!   child windows rather than calling `DestroyWindow` where
//!   Win32 would refuse it — a leak is recoverable, a
//!   use-after-destroy is not.
//! - An empty initial rect is legal (create hidden-sized, size
//!   later); a null/non-window parent is
//!   [`EmbedError::InvalidParent`].
//!
//! # Resize / DPI / fullscreen
//!
//! The app owns layout and the parent window's fullscreen state;
//! the surface only sizes its two children, atomically via
//! `DeferWindowPos`, skipping no-op resizes so per-frame layout
//! callbacks are cheap. Entry points:
//! [`EmbeddedSurface::try_set_bounds`] (physical),
//! [`EmbeddedSurface::set_bounds_logical`] (logical + scale),
//! [`EmbeddedSurface::apply_dpi_change`] (`WM_DPICHANGED`: new
//! DPI + logical rect; the parent adopts Windows' suggested
//! rect itself), and [`EmbeddedSurface::set_fullscreen`]
//! (client rect + reserved bars; fullscreen + bars hidden fills
//! the client, everything else insets — see
//! `geometry::video_rect`). Call these from layout/resize
//! handling, never from inside GPUI `render`.
//!
//! # Input forwarding
//!
//! The capture proc translates messages with
//! `geometry::translate_message` and calls the sink
//! synchronously on the UI thread. Design choices, for E2 to
//! verify on hardware:
//! - `WM_MOUSEACTIVATE` returns `MA_NOACTIVATE`: clicking the
//!   video does **not** steal keyboard focus from the GPUI
//!   parent, so app shortcuts (Ctrl+K, Space, …) keep working
//!   through GPUI's own key handling. Key messages are still
//!   translated and forwarded if focus ever lands on the
//!   capture window, and [`EmbeddedSurface::focus_parent`] /
//!   [`EmbeddedSurface::focus_capture`] make the choice explicit
//!   if E2 shows wheel delivery needs capture focus (wheel
//!   messages go to the focus window unless "scroll inactive
//!   windows" routing delivers them to the window under the
//!   pointer).
//! - The sink is taken out of the capture state while it runs,
//!   so it may call surface methods that touch capture state
//!   (cursor visibility) without aliasing; input arriving
//!   re-entrantly during the sink is dropped, not queued. The
//!   sink must not destroy the surface synchronously — queue
//!   that to the app loop like any other command.
//! - A panicking sink is caught (`catch_unwind`: unwinding
//!   across the Win32 callback would abort the process) and
//!   disabled thereafter; playback and the window survive.
//! - `MouseMove` is forwarded unthrottled (it drives cursor
//!   auto-hide); the app coalesces it like any other pointer
//!   stream. `MouseLeave` is armed via `TrackMouseEvent` on
//!   first entry and re-armed on re-entry.
//! - Cursor auto-hide is `WM_SETCURSOR`-based
//!   ([`EmbeddedSurface::set_cursor_visible`]), not the
//!   reference-counted `ShowCursor`, so it cannot unbalance the
//!   system cursor count.
//!
//! # DirectComposition fallback (E1)
//!
//! GPUI on Windows composites through DirectComposition. If E1
//! on Haruo shows the child HWND invisible or buried under the
//! GPUI visual tree (airspace failure), the known fallback is
//! `GPUI_DISABLE_DIRECT_COMPOSITION=1` — but it must be set
//! **before** `gpui_platform::application()` / process start;
//! nothing in this crate can toggle it at runtime, and setting
//! the env var from player code after the window exists is a
//! no-op that would only look like a fix. If E1 needs it, the
//! app entry point sets it programmatically before creating the
//! application and the limitation is documented; the ladder
//! after that is owned top-level video window → software render
//! API → out-of-process host (`docs/PLAYER_SPIKE.md` §5). Until
//! E1 runs, do not pre-emptively disable DirectComposition:
//! it changes GPUI's whole compositing path for every screen.
//!
//! Review notes (headless, unverified on Windows):
//! - The capture sibling must not clip the container's painting:
//!   the container deliberately omits `WS_CLIPSIBLINGS`, and the
//!   capture class has a null background brush, claims
//!   `WM_ERASEBKGND`, and validates its paint rect, so video
//!   shows through while the capture window stays topmost for
//!   input. E1 verifies this; if it fails, `WS_EX_TRANSPARENT`
//!   is the fallback to test (it may pass mouse input through,
//!   breaking input forwarding).
//! - Class registration is attempted on every creation and
//!   `ERROR_CLASS_ALREADY_EXISTS` is success: no `Once` to cache
//!   a transient failure forever, and Win32 serialises
//!   registration itself. The class names are app-specific; a
//!   foreign registration under the same name would be reused
//!   as-is.

use std::ffi::c_void;
use std::fmt;
use std::marker::PhantomData;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::thread::ThreadId;

use crate::geometry::{
    msg, physical_rect_of, rescale_rect, scale_from_dpi, translate_message, validate_scale,
    video_rect,
};

/// Geometry/input types the app needs alongside the surface,
/// re-exported so callers do not need a separate `geometry`
/// path (that module is crate-private).
pub use crate::geometry::{
    ClickAction, ClickDisambiguator, EmbedInput, EmbedKey, Modifiers, PhysicalRect,
    WheelAccumulator, DEFAULT_CLICK_WINDOW_MS, WHEEL_DELTA,
};

/// A Win32 window handle as a plain integer, matching how the
/// app obtains the GPUI window's HWND.
pub type Hwnd = isize;

/// Sink for input forwarded from the capture window. Called
/// synchronously on the creating (UI) thread; see the module
/// docs for the re-entrancy and panic contract.
pub type InputSink = Box<dyn FnMut(EmbedInput)>;

type WndProc = unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize;

const WS_CHILD: u32 = 0x4000_0000;
const WS_VISIBLE: u32 = 0x1000_0000;
const WS_CLIPSIBLINGS: u32 = 0x0400_0000;
const WS_CLIPCHILDREN: u32 = 0x0200_0000;
/// Keep clicks/creation of our children from generating
/// `WM_PARENTNOTIFY` noise in the GPUI parent, which does not
/// know these children exist.
const WS_EX_NOPARENTNOTIFY: u32 = 0x0000_0004;
const SWP_NOSIZE: u32 = 0x0001;
const SWP_NOMOVE: u32 = 0x0002;
const SWP_NOZORDER: u32 = 0x0004;
const SWP_NOACTIVATE: u32 = 0x0010;
/// Do not copy old client bits on resize: mpv redraws the new
/// size, and copied bits smear during live resize (E3 verifies).
const SWP_NOCOPYBITS: u32 = 0x0100;
const SW_HIDE: i32 = 0;
const SW_SHOW: i32 = 5;
const SW_SHOWNA: i32 = 8;
const BLACK_BRUSH: i32 = 4;
const WM_ERASEBKGND: u32 = 0x0014;
const WM_PAINT: u32 = 0x000F;
const WM_SETCURSOR: u32 = 0x0020;
const WM_MOUSEACTIVATE: u32 = 0x0021;
const WM_CONTEXTMENU: u32 = 0x007B;
const WM_NCDESTROY: u32 = 0x0082;
const MA_NOACTIVATE: isize = 3;
const HTCLIENT: isize = 1;
const CS_DBLCLKS: u32 = 0x0008;
const IDC_ARROW: usize = 32512;
const GWLP_USERDATA: i32 = -21;
const ERROR_CLASS_ALREADY_EXISTS: u32 = 1410;
const VK_SHIFT: i32 = 0x10;
const VK_CONTROL: i32 = 0x11;
const VK_MENU: i32 = 0x12;
const TME_LEAVE: u32 = 0x0000_0002;
const HOVER_DEFAULT: u32 = 0xFFFF_FFFF;

#[repr(C)]
struct WndClassW {
    style: u32,
    lpfn_wnd_proc: Option<WndProc>,
    cb_cls_extra: i32,
    cb_wnd_extra: i32,
    h_instance: isize,
    h_icon: isize,
    h_cursor: isize,
    hbr_background: isize,
    lpsz_menu_name: *const u16,
    lpsz_class_name: *const u16,
}

#[repr(C)]
struct TrackMouseEvent {
    cb_size: u32,
    flags: u32,
    hwnd_track: Hwnd,
    hover_time: u32,
}

#[link(name = "user32")]
extern "system" {
    fn RegisterClassW(class: *const WndClassW) -> u16;
    fn CreateWindowExW(
        ex_style: u32,
        class_name: *const u16,
        window_name: *const u16,
        style: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        parent: Hwnd,
        menu: isize,
        instance: isize,
        param: *mut c_void,
    ) -> Hwnd;
    fn SetWindowPos(
        hwnd: Hwnd,
        insert_after: Hwnd,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        flags: u32,
    ) -> i32;
    fn BeginDeferWindowPos(count: i32) -> isize;
    fn DeferWindowPos(
        hdwp: isize,
        hwnd: Hwnd,
        insert_after: Hwnd,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        flags: u32,
    ) -> isize;
    fn EndDeferWindowPos(hdwp: isize) -> i32;
    fn ShowWindow(hwnd: Hwnd, cmd: i32) -> i32;
    fn DestroyWindow(hwnd: Hwnd) -> i32;
    fn IsWindow(hwnd: Hwnd) -> i32;
    fn DefWindowProcW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize;
    fn ValidateRect(hwnd: Hwnd, rect: *const c_void) -> i32;
    fn GetWindowLongPtrW(hwnd: Hwnd, index: i32) -> isize;
    fn SetWindowLongPtrW(hwnd: Hwnd, index: i32, value: isize) -> isize;
    fn GetKeyState(vk: i32) -> i16;
    fn SetFocus(hwnd: Hwnd) -> Hwnd;
    fn SetCursor(cursor: isize) -> isize;
    fn LoadCursorW(instance: isize, cursor_name: usize) -> isize;
    fn TrackMouseEvent(event: *mut TrackMouseEvent) -> i32;
    fn GetWindowThreadProcessId(hwnd: Hwnd, process_id: *mut u32) -> u32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(module_name: *const u16) -> isize;
    fn GetLastError() -> u32;
    fn SetLastError(error: u32);
    fn GetCurrentThreadId() -> u32;
}

#[link(name = "gdi32")]
extern "system" {
    fn GetStockObject(object: i32) -> isize;
}

/// Why an embedding operation failed. `os_error` is the Win32
/// `GetLastError` code at the failing call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmbedError {
    /// Parent HWND was null or not a live window.
    InvalidParent,
    RegisterClass {
        os_error: u32,
    },
    CreateWindow {
        which: &'static str,
        os_error: u32,
    },
    InstallInputState {
        os_error: u32,
    },
    SetBounds {
        os_error: u32,
    },
    /// Called from a thread other than the creating thread.
    WrongThread,
    /// Parent window belongs to a different thread than the
    /// caller. Children created here would be owned by the
    /// caller's thread while parented into the GPUI window's
    /// thread — attached input queues, broken focus/resize
    /// semantics. Create the surface on the parent's thread.
    ParentWrongThread,
    /// Non-finite / non-positive layout scale. Bounds are left
    /// untouched rather than collapsing the video to 0×0.
    InvalidScale,
}

impl fmt::Display for EmbedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidParent => write!(f, "parent HWND is null or not a window"),
            Self::RegisterClass { os_error } => {
                write!(
                    f,
                    "could not register the video window class (Win32 error {os_error})"
                )
            }
            Self::CreateWindow { which, os_error } => {
                write!(
                    f,
                    "could not create the {which} child window (Win32 error {os_error})"
                )
            }
            Self::InstallInputState { os_error } => {
                write!(
                    f,
                    "could not install input state on the capture window (Win32 error {os_error})"
                )
            }
            Self::SetBounds { os_error } => {
                write!(
                    f,
                    "could not move/resize the video child windows (Win32 error {os_error})"
                )
            }
            Self::WrongThread => {
                write!(
                    f,
                    "embedded surface used from a thread other than its creating thread"
                )
            }
            Self::ParentWrongThread => {
                write!(
                    f,
                    "parent window belongs to a different thread than the caller"
                )
            }
            Self::InvalidScale => {
                write!(f, "layout scale is not finite and positive")
            }
        }
    }
}

impl std::error::Error for EmbedError {}

/// State owned by the capture window, stored in `GWLP_USERDATA`
/// and reclaimed on `WM_NCDESTROY`.
struct CaptureState {
    sink: Option<InputSink>,
    cursor_visible: bool,
    tracking_leave: bool,
}

fn modifiers_snapshot() -> Modifiers {
    // SAFETY: GetKeyState is a pure query for any virtual key.
    let down = |vk: i32| unsafe { GetKeyState(vk) } as u16 & 0x8000 != 0;
    let mut modifiers = Modifiers::NONE;
    if down(VK_SHIFT) {
        modifiers = modifiers | Modifiers::SHIFT;
    }
    if down(VK_CONTROL) {
        modifiers = modifiers | Modifiers::CTRL;
    }
    if down(VK_MENU) {
        modifiers = modifiers | Modifiers::ALT;
    }
    modifiers
}

/// The capture state pointer for `hwnd`, or null before install /
/// after `WM_NCDESTROY` reclaimed it.
fn capture_state_ptr(hwnd: Hwnd) -> *mut CaptureState {
    // SAFETY: querying userdata of a window Win32 delivered to
    // our proc (or one we own); the value is only ever the
    // Box::into_raw pointer installed at creation, or 0.
    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut CaptureState }
}

unsafe extern "system" fn container_proc(
    hwnd: Hwnd,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    if message == WM_ERASEBKGND {
        // Claiming the erase (painting nothing) avoids flicker
        // during resize; mpv's child covers the rect once playing
        // and the black class brush covers pre-first-frame paints
        // that go through DefWindowProcW (E3 verifies).
        return 1;
    }
    // SAFETY: forwarding the exact message Win32 delivered.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

unsafe extern "system" fn capture_proc(
    hwnd: Hwnd,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    match message {
        WM_NCDESTROY => {
            let state = capture_state_ptr(hwnd);
            if !state.is_null() {
                // SAFETY: clearing userdata first so no later
                // message can observe the pointer, then reclaiming
                // the Box installed at creation exactly once —
                // WM_NCDESTROY is the last message a window gets.
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    drop(Box::from_raw(state));
                }
            }
        }
        WM_ERASEBKGND => {
            // Claim the erase and paint nothing: the video beneath
            // must show through (module notes; E1 verifies).
            return 1;
        }
        WM_PAINT => {
            // Validate the whole client area without painting, or
            // WM_PAINT re-queues forever.
            // SAFETY: hwnd is live; null rect = whole client area.
            unsafe { ValidateRect(hwnd, std::ptr::null()) };
            return 0;
        }
        WM_MOUSEACTIVATE => {
            // Clicking the video must not steal keyboard focus
            // from the GPUI parent (module docs, input design).
            return MA_NOACTIVATE;
        }
        WM_CONTEXTMENU => {
            // SecondaryDown is already forwarded; suppress the
            // system menu DefWindowProcW would otherwise show.
            return 0;
        }
        WM_SETCURSOR if lparam & 0xFFFF == HTCLIENT => {
            let state = capture_state_ptr(hwnd);
            // SAFETY: state is null or the live installed Box;
            // only read here, on the window's own thread.
            if !state.is_null() && !unsafe { (*state).cursor_visible } {
                // SAFETY: SetCursor(NULL) hides the cursor until
                // the next WM_SETCURSOR; no reference counting.
                unsafe { SetCursor(0) };
                return 1;
            }
        }
        _ => {}
    }

    let Some(input) = translate_message(message, wparam, lparam, modifiers_snapshot()) else {
        // SAFETY: forwarding the exact message Win32 delivered.
        return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
    };

    let state = capture_state_ptr(hwnd);
    if !state.is_null() {
        // SAFETY: state is the live installed Box and this proc
        // runs on its window's thread. No reference into it is
        // held across the sink call below: the sink may call
        // back into surface methods that touch this state.
        unsafe {
            match input {
                EmbedInput::MouseMove { .. } if !(*state).tracking_leave => {
                    let mut event = TrackMouseEvent {
                        cb_size: std::mem::size_of::<TrackMouseEvent>() as u32,
                        flags: TME_LEAVE,
                        hwnd_track: hwnd,
                        hover_time: HOVER_DEFAULT,
                    };
                    if TrackMouseEvent(&mut event) != 0 {
                        (*state).tracking_leave = true;
                    }
                }
                EmbedInput::MouseLeave => (*state).tracking_leave = false,
                _ => {}
            }
        }
        // SAFETY: as above; taking the sink out is what makes
        // re-entrant surface calls from inside it sound.
        let sink = unsafe { (*state).sink.take() };
        if let Some(mut sink) = sink {
            let result = catch_unwind(AssertUnwindSafe(|| sink(input)));
            // The sink may have destroyed the window (contract
            // says queue it instead, but do not deref freed state
            // if it did): only restore if userdata still points
            // at the same state. A panicked sink is dropped, not
            // restored — it is disabled from here on.
            if result.is_ok() && capture_state_ptr(hwnd) == state {
                // SAFETY: userdata unchanged => state still live.
                unsafe { (*state).sink = Some(sink) };
            }
        }
    }
    // WM_XBUTTONDOWN requires returning TRUE when processed.
    if message == msg::XBUTTON_DOWN {
        1
    } else {
        0
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[derive(Clone, Copy)]
enum ClassKind {
    Container,
    Capture,
}

impl ClassKind {
    fn name(self) -> &'static str {
        match self {
            Self::Container => "ChezHaruoCinemaVideo",
            Self::Capture => "ChezHaruoCinemaInput",
        }
    }

    fn which(self) -> &'static str {
        match self {
            Self::Container => "video container",
            Self::Capture => "input capture",
        }
    }
}

fn register_class(kind: ClassKind) -> Result<(), EmbedError> {
    let class_name = wide(kind.name());
    // SAFETY: GetModuleHandleW(NULL) returns the exe instance;
    // GetStockObject(BLACK_BRUSH) is a stock brush that must not
    // be deleted; LoadCursorW(NULL, IDC_ARROW) is a shared system
    // cursor. The class struct outlives the call. CS_DBLCLKS is
    // required or double-click messages (fullscreen toggle) are
    // never delivered.
    let class = WndClassW {
        style: CS_DBLCLKS,
        lpfn_wnd_proc: Some(match kind {
            ClassKind::Container => container_proc,
            ClassKind::Capture => capture_proc,
        }),
        cb_cls_extra: 0,
        cb_wnd_extra: 0,
        h_instance: unsafe { GetModuleHandleW(std::ptr::null()) },
        h_icon: 0,
        h_cursor: unsafe { LoadCursorW(0, IDC_ARROW) },
        hbr_background: match kind {
            ClassKind::Container => unsafe { GetStockObject(BLACK_BRUSH) },
            // Null brush: the capture window must not paint over
            // the video beneath it.
            ClassKind::Capture => 0,
        },
        lpsz_menu_name: std::ptr::null(),
        lpsz_class_name: class_name.as_ptr(),
    };
    // SAFETY: class points to valid, NUL-terminated data.
    if unsafe { RegisterClassW(&class) } != 0 {
        return Ok(());
    }
    // SAFETY: reading the calling thread's last-error code.
    let os_error = unsafe { GetLastError() };
    if os_error == ERROR_CLASS_ALREADY_EXISTS {
        Ok(())
    } else {
        Err(EmbedError::RegisterClass { os_error })
    }
}

/// Black child window that hosts mpv's picture *under* a transparent
/// webview, which keeps all input. Unlike [`EmbeddedSurface`] it has no
/// capture sibling and is a plain handle: the parent window destroys it.
#[derive(Clone, Copy, Debug)]
pub struct VideoBackdrop(Hwnd);

const HWND_BOTTOM: Hwnd = 1;

impl VideoBackdrop {
    /// Call on the parent's thread. The window starts hidden.
    pub fn create(parent: Hwnd, width: i32, height: i32) -> Result<Self, EmbedError> {
        // SAFETY: IsWindow accepts any value.
        if parent == 0 || unsafe { IsWindow(parent) } == 0 {
            return Err(EmbedError::InvalidParent);
        }
        register_class(ClassKind::Container)?;
        let class = wide(ClassKind::Container.name());
        // SAFETY: parent is a live window, the class is registered above,
        // and every pointer outlives the call.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOPARENTNOTIFY,
                class.as_ptr(),
                std::ptr::null(),
                // Without WS_CLIPSIBLINGS on purpose: Windows would
                // otherwise cut away everything under the webview, and
                // its transparent page would show nothing.
                WS_CHILD | WS_CLIPCHILDREN,
                0,
                0,
                width.max(1),
                height.max(1),
                parent,
                0,
                GetModuleHandleW(std::ptr::null()),
                std::ptr::null_mut(),
            )
        };
        if hwnd == 0 {
            // SAFETY: reads the calling thread's last error.
            return Err(EmbedError::CreateWindow {
                which: "video backdrop",
                os_error: unsafe { GetLastError() },
            });
        }
        Ok(Self(hwnd))
    }

    pub fn hwnd(self) -> Hwnd {
        self.0
    }

    /// Fill the parent and stay behind its other children.
    pub fn resize(self, width: i32, height: i32) {
        // SAFETY: SetWindowPos fails harmlessly for a destroyed window.
        unsafe {
            SetWindowPos(
                self.0,
                HWND_BOTTOM,
                0,
                0,
                width.max(1),
                height.max(1),
                SWP_NOACTIVATE | SWP_NOCOPYBITS,
            );
        }
    }

    pub fn set_visible(self, visible: bool) {
        // SAFETY: ShowWindow fails harmlessly for a destroyed window.
        unsafe {
            ShowWindow(self.0, if visible { SW_SHOWNA } else { SW_HIDE });
        }
    }
}

/// A child window we own. Destroyed on drop, on the thread that
/// created it (Win32 rule), which in the app is the GPUI
/// foreground thread.
pub struct ChildWindow {
    hwnd: Hwnd,
    creator: ThreadId,
    /// `*mut ()` makes this `!Send`/`!Sync`.
    _not_send: PhantomData<*mut ()>,
}

impl ChildWindow {
    fn create(parent: Hwnd, kind: ClassKind, rect: PhysicalRect) -> Result<Self, EmbedError> {
        register_class(kind)?;
        let class = wide(kind.name());
        // SAFETY: parent was validated by the caller; class is
        // registered above; all pointers are valid for the call.
        // The container omits WS_CLIPSIBLINGS so the capture
        // sibling above it cannot clip video painting; the
        // capture window keeps it so it never paints outside its
        // own rect. Both clip children (mpv's grandchild).
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOPARENTNOTIFY,
                class.as_ptr(),
                std::ptr::null(),
                WS_CHILD
                    | WS_VISIBLE
                    | WS_CLIPCHILDREN
                    | match kind {
                        ClassKind::Container => 0,
                        ClassKind::Capture => WS_CLIPSIBLINGS,
                    },
                rect.x,
                rect.y,
                rect.width,
                rect.height,
                parent,
                0,
                GetModuleHandleW(std::ptr::null()),
                std::ptr::null_mut(),
            )
        };
        if hwnd == 0 {
            // SAFETY: reading the calling thread's last-error code.
            let os_error = unsafe { GetLastError() };
            return Err(EmbedError::CreateWindow {
                which: kind.which(),
                os_error,
            });
        }
        Ok(Self {
            hwnd,
            creator: std::thread::current().id(),
            _not_send: PhantomData,
        })
    }

    pub fn hwnd(&self) -> Hwnd {
        self.hwnd
    }

    /// Value for mpv's `wid` option.
    pub fn wid_value(&self) -> i64 {
        crate::geometry::wid_value(self.hwnd)
    }

    fn check_thread(&self) -> Result<(), EmbedError> {
        if std::thread::current().id() == self.creator {
            Ok(())
        } else {
            Err(EmbedError::WrongThread)
        }
    }

    fn set_bounds(&self, rect: PhysicalRect) -> Result<(), EmbedError> {
        self.check_thread()?;
        // SAFETY: hwnd is live (owned by self) and this is its
        // creating thread.
        let ok = unsafe {
            SetWindowPos(
                self.hwnd,
                0,
                rect.x,
                rect.y,
                rect.width,
                rect.height,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOCOPYBITS,
            )
        };
        if ok == 0 {
            // SAFETY: reading the calling thread's last-error code.
            Err(EmbedError::SetBounds {
                os_error: unsafe { GetLastError() },
            })
        } else {
            Ok(())
        }
    }

    fn set_visible(&self, visible: bool) {
        // SAFETY: hwnd is live (owned by self). ShowWindow's
        // return (previous visibility) is not needed; the
        // surface tracks visibility itself.
        unsafe { ShowWindow(self.hwnd, if visible { SW_SHOW } else { SW_HIDE }) };
    }
}

impl Drop for ChildWindow {
    fn drop(&mut self) {
        if self.hwnd != 0 {
            if std::thread::current().id() == self.creator {
                // SAFETY: hwnd is live and owned; mpv's grandchild
                // must already be stopped/destroyed by the caller
                // (shutdown order, module docs).
                unsafe { DestroyWindow(self.hwnd) };
            } else {
                // Win32 refuses DestroyWindow from another thread;
                // leak the child rather than pretend it is gone.
                debug_assert!(
                    false,
                    "ChildWindow dropped on the wrong thread; leaking HWND"
                );
            }
            self.hwnd = 0;
        }
    }
}

/// Container + input-capture sibling over the video rectangle.
/// See the module docs for the creation, resize/DPI/fullscreen,
/// input, and shutdown contracts.
pub struct EmbeddedSurface {
    // Declaration order is drop order: capture (topmost) is
    // destroyed before the container beneath it.
    capture: ChildWindow,
    container: ChildWindow,
    parent: Hwnd,
    rect: PhysicalRect,
    visible: bool,
    fullscreen: bool,
    scale: f64,
}

impl EmbeddedSurface {
    /// Create both children of `parent` (the GPUI window's HWND)
    /// at `rect` in physical pixels, forwarding capture-window
    /// input to `sink` (`None` = swallow input, e.g. before the
    /// player session exists).
    pub fn create_with_sink(
        parent: Hwnd,
        rect: PhysicalRect,
        sink: Option<InputSink>,
    ) -> Result<Self, EmbedError> {
        // SAFETY: IsWindow is a pure query; a stale handle simply
        // reports false. (It cannot prove the handle is *our*
        // parent — that remains the caller's contract.)
        if parent == 0 || unsafe { IsWindow(parent) } == 0 {
            return Err(EmbedError::InvalidParent);
        }
        // SAFETY: pure queries on a live window / this thread.
        // The children must be owned by the parent's thread or
        // Win32 attaches the two input queues and focus/resize
        // behaviour goes sideways; fail honestly so the app
        // falls back to libmpv's own window instead.
        let parent_thread = unsafe { GetWindowThreadProcessId(parent, std::ptr::null_mut()) };
        if parent_thread == 0 || parent_thread != unsafe { GetCurrentThreadId() } {
            return Err(EmbedError::ParentWrongThread);
        }
        let container = ChildWindow::create(parent, ClassKind::Container, rect)?;
        // On failure the container drops here and destroys itself.
        let capture = ChildWindow::create(parent, ClassKind::Capture, rect)?;

        let state = Box::into_raw(Box::new(CaptureState {
            sink,
            cursor_visible: true,
            tracking_leave: false,
        }));
        // SAFETY: capture is live and ours; SetLastError(0) first
        // so a 0 return (previous userdata was 0) is
        // distinguishable from failure.
        let installed = unsafe {
            SetLastError(0);
            let previous = SetWindowLongPtrW(capture.hwnd(), GWLP_USERDATA, state as isize);
            previous != 0 || GetLastError() == 0
        };
        if !installed {
            // SAFETY: reading last-error, then reclaiming the Box
            // that was never installed. capture/container drop and
            // destroy themselves as this returns.
            let os_error = unsafe { GetLastError() };
            drop(unsafe { Box::from_raw(state) });
            return Err(EmbedError::InstallInputState { os_error });
        }

        let surface = Self {
            capture,
            container,
            parent,
            rect,
            visible: true,
            fullscreen: false,
            scale: 1.0,
        };
        // Creation order already puts capture on top; make it
        // explicit so a future creation-order change cannot
        // silently bury input under the video.
        // Same thread by construction; z-order is best-effort.
        let _ = surface.bring_to_front();
        Ok(surface)
    }

    /// Create without an input sink, tuple rect. Kept for the
    /// original spike call shape; prefer
    /// [`Self::create_with_sink`].
    pub fn create(parent: Hwnd, rect: (i32, i32, i32, i32)) -> Result<Self, String> {
        Self::create_with_sink(parent, PhysicalRect::from(rect), None).map_err(|e| e.to_string())
    }

    /// `wid` value to pass to `LibMpvEngine::load_from`.
    pub fn wid_value(&self) -> i64 {
        self.container.wid_value()
    }

    pub fn container_hwnd(&self) -> Hwnd {
        self.container.hwnd()
    }

    pub fn capture_hwnd(&self) -> Hwnd {
        self.capture.hwnd()
    }

    pub fn parent_hwnd(&self) -> Hwnd {
        self.parent
    }

    /// Last successfully applied bounds, physical pixels.
    pub fn bounds(&self) -> PhysicalRect {
        self.rect
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn is_fullscreen(&self) -> bool {
        self.fullscreen
    }

    /// Scale factor last seen via `set_bounds_logical` /
    /// `apply_dpi_change` (1.0 until then).
    pub fn scale(&self) -> f64 {
        self.scale
    }

    /// Move/resize both children atomically (`DeferWindowPos`)
    /// in physical pixels. A no-op when `rect` is unchanged, so
    /// calling this from every layout pass is cheap. On error
    /// the stored bounds stay at the old rect, so the next call
    /// retries rather than believing a move that failed.
    pub fn try_set_bounds(&mut self, rect: PhysicalRect) -> Result<(), EmbedError> {
        self.container.check_thread()?;
        if rect == self.rect {
            return Ok(());
        }
        const FLAGS: u32 = SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOCOPYBITS;
        // SAFETY: both HWNDs are live, owned, and on their
        // creating thread (checked above). The HDWP handle is
        // consumed by EndDeferWindowPos; a failed DeferWindowPos
        // returns null and frees the batch itself, so on any
        // failure we fall back to sequential moves to get both
        // children to `rect`.
        let deferred_ok = unsafe {
            let hdwp = BeginDeferWindowPos(2);
            if hdwp == 0 {
                false
            } else {
                let hdwp = DeferWindowPos(
                    hdwp,
                    self.container.hwnd(),
                    0,
                    rect.x,
                    rect.y,
                    rect.width,
                    rect.height,
                    FLAGS,
                );
                let hdwp = if hdwp == 0 {
                    0
                } else {
                    DeferWindowPos(
                        hdwp,
                        self.capture.hwnd(),
                        0,
                        rect.x,
                        rect.y,
                        rect.width,
                        rect.height,
                        FLAGS,
                    )
                };
                hdwp != 0 && EndDeferWindowPos(hdwp) != 0
            }
        };
        if !deferred_ok {
            // Sequential fallback: container first (video), then
            // capture (input follows the picture).
            self.container.set_bounds(rect)?;
            self.capture.set_bounds(rect)?;
        }
        self.rect = rect;
        Ok(())
    }

    /// [`Self::try_set_bounds`] from GPUI logical pixels at
    /// `scale` (floor origin / ceil far edge, so no seam).
    pub fn set_bounds_logical(
        &mut self,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        scale: f64,
    ) -> Result<(), EmbedError> {
        // A bad scale (0 before first layout, NaN) must not
        // collapse the video to the empty rect physical_rect_of
        // returns for it: keep the last good bounds and say so.
        let scale = validate_scale(scale).ok_or(EmbedError::InvalidScale)?;
        // Record the scale only once the bounds it produced are
        // actually applied, so a failed move cannot desync the
        // stored scale from the stored rect.
        self.try_set_bounds(physical_rect_of(x, y, width, height, scale))?;
        self.scale = scale;
        Ok(())
    }

    /// `WM_DPICHANGED` handling for the child: recompute bounds
    /// from the logical layout rect at the new DPI. The parent
    /// window adopts Windows' suggested rect itself; this only
    /// keeps the video child glued to the layout inside it.
    pub fn apply_dpi_change(
        &mut self,
        new_dpi: u32,
        logical_rect: (f64, f64, f64, f64),
    ) -> Result<(), EmbedError> {
        let (x, y, width, height) = logical_rect;
        self.set_bounds_logical(x, y, width, height, scale_from_dpi(new_dpi))
    }

    /// DPI change when only the old physical rect is known:
    /// rescale it from the stored scale to the new DPI's scale.
    /// Prefer [`Self::apply_dpi_change`] — repeated rescaling
    /// accumulates rounding.
    pub fn apply_dpi_change_rescaled(&mut self, new_dpi: u32) -> Result<(), EmbedError> {
        let new_scale = scale_from_dpi(new_dpi);
        let rect = rescale_rect(self.rect, self.scale, new_scale);
        self.try_set_bounds(rect)?;
        self.scale = new_scale;
        Ok(())
    }

    /// Size the children for a fullscreen/windowed transition.
    /// The app toggles the *parent* window's fullscreen itself
    /// (GPUI); call this with the resulting client rect and the
    /// reserved bar heights in physical pixels. Fullscreen with
    /// bars hidden fills the client; every other combination
    /// insets by the bars (`geometry::video_rect`).
    pub fn set_fullscreen(
        &mut self,
        fullscreen: bool,
        client: PhysicalRect,
        top_bar: i32,
        bottom_bar: i32,
        bars_visible: bool,
    ) -> Result<(), EmbedError> {
        let rect = video_rect(client, top_bar, bottom_bar, fullscreen, bars_visible);
        self.try_set_bounds(rect)?;
        self.fullscreen = fullscreen;
        Ok(())
    }

    /// Legacy tuple-shaped bounds setter, ignoring errors.
    /// Prefer [`Self::try_set_bounds`].
    pub fn set_bounds(&mut self, x: i32, y: i32, width: i32, height: i32) {
        let _ = self.try_set_bounds(PhysicalRect::new(x, y, width, height));
    }

    /// Hide/show both children (modal dialogs, menus, error
    /// sheets drawn by GPUI where the video was — swarm 01
    /// §5.1). Hiding takes the capture window down first so it
    /// cannot swallow a click meant for the sheet; showing
    /// brings the container up before input.
    pub fn set_visible(&mut self, visible: bool) -> Result<(), EmbedError> {
        self.container.check_thread()?;
        if visible == self.visible {
            return Ok(());
        }
        if visible {
            self.container.set_visible(true);
            self.capture.set_visible(true);
            // Re-assert z-order: while hidden, GPUI may have
            // created children that would bury input/video.
            let _ = self.bring_to_front();
        } else {
            self.capture.set_visible(false);
            self.container.set_visible(false);
        }
        self.visible = visible;
        Ok(())
    }

    /// Raise container then capture to the top of the parent's
    /// child z-order (e.g. after GPUI creates another child
    /// window): raising only the capture sibling would leave
    /// the video itself buried under whatever GPUI added.
    /// Does not move, resize, or activate.
    pub fn bring_to_front(&self) -> Result<(), EmbedError> {
        self.container.check_thread()?;
        // SAFETY: both HWNDs are live and owned; HWND_TOP (0)
        // with NOMOVE|NOSIZE|NOACTIVATE only changes z-order.
        // Container first, capture second so capture ends topmost.
        unsafe {
            SetWindowPos(
                self.container.hwnd(),
                0,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
            SetWindowPos(
                self.capture.hwnd(),
                0,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
        Ok(())
    }

    /// Show/hide the cursor over the video (fullscreen
    /// auto-hide). Hiding takes effect immediately — call it
    /// only while the pointer is over the video, as the
    /// auto-hide timer implies — and `WM_SETCURSOR` keeps it
    /// hidden until shown again.
    pub fn set_cursor_visible(&self, visible: bool) -> Result<(), EmbedError> {
        self.container.check_thread()?;
        let state = capture_state_ptr(self.capture.hwnd());
        if !state.is_null() {
            // SAFETY: state is the live installed Box; the sink
            // holds no reference into it while running, so this
            // is also safe to call from inside the sink.
            unsafe { (*state).cursor_visible = visible };
        }
        // SAFETY: SetCursor with the shared system arrow, or
        // NULL to hide; neither needs freeing.
        unsafe {
            if visible {
                SetCursor(LoadCursorW(0, IDC_ARROW));
            } else {
                SetCursor(0);
            }
        }
        Ok(())
    }

    /// Return keyboard focus to the GPUI parent (the default
    /// state: clicks on the video never take it, see module
    /// docs). Call after any path that focused the capture
    /// window.
    pub fn focus_parent(&self) -> Result<(), EmbedError> {
        self.container.check_thread()?;
        // SAFETY: parent HWND is the caller's window on this
        // thread (checked at creation).
        unsafe { SetFocus(self.parent) };
        Ok(())
    }

    /// Give keyboard focus to the capture window, so key and
    /// wheel messages route through the sink. Only if E2 shows
    /// the no-activate design loses wheel delivery; the app then
    /// owns re-dispatching shortcuts from `EmbedInput::Key`.
    pub fn focus_capture(&self) -> Result<(), EmbedError> {
        self.container.check_thread()?;
        // SAFETY: capture HWND is live and owned.
        unsafe { SetFocus(self.capture.hwnd()) };
        Ok(())
    }

    /// Destroy both children now instead of at drop. The mpv
    /// engine using this surface's `wid` must already be
    /// stopped/destroyed (shutdown order, module docs).
    pub fn destroy(self) {
        drop(self);
    }
}

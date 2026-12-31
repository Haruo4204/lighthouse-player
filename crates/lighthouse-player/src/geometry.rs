//! Pure geometry + input translation for the Windows `wid`
//! embedding (swarm 01 §5.2), kept cfg-independent so it is
//! unit-tested headlessly even though `windows_embed` itself only
//! compiles on Windows.
//!
//! Everything here is a pure function or a small state machine
//! over plain integers: no Win32 calls. `windows_embed` is the
//! thin unsafe shell that feeds real window messages / HWNDs into
//! these helpers and applies their results. Keeping the decisions
//! here makes resize/DPI/fullscreen/input behaviour testable on
//! the Linux dev VM; the remaining Windows risk is
//! compositing/airspace (E1–E3 in `docs/PLAYER_SPIKE.md` §5), not
//! arithmetic.

// Most of this surface is consumed only by `windows_embed`
// (cfg windows + libmpv) and by the tests below; on other
// targets it would otherwise report as dead code.
#![allow(dead_code)]

// ---------------------------------------------------------------------------
// Rectangles
// ---------------------------------------------------------------------------

/// A rectangle in physical (device) pixels, in the parent
/// window's client coordinates. Width/height are never negative:
/// [`PhysicalRect::new`] clamps them, so an empty rect is the
/// canonical "no video area" value. The origin may be negative
/// (multi-monitor layouts, parent partially off-screen).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PhysicalRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl PhysicalRect {
    pub const EMPTY: Self = Self {
        x: 0,
        y: 0,
        width: 0,
        height: 0,
    };

    pub fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width: width.max(0),
            height: height.max(0),
        }
    }

    pub fn is_empty(self) -> bool {
        // `<=`, not `==`: the fields are public, so a literal
        // rect can bypass `new`'s clamping with a negative size;
        // every consumer must treat that as empty, never feed it
        // to `clamp`/unsigned casts (panic / huge rect).
        self.width <= 0 || self.height <= 0
    }

    /// Exclusive right edge, saturating instead of overflowing.
    pub fn right(self) -> i32 {
        self.x.saturating_add(self.width)
    }

    /// Exclusive bottom edge, saturating instead of overflowing.
    pub fn bottom(self) -> i32 {
        self.y.saturating_add(self.height)
    }

    /// `(x, y, width, height)` for tuple-shaped callers.
    pub fn as_tuple(self) -> (i32, i32, i32, i32) {
        (self.x, self.y, self.width, self.height)
    }
}

impl From<(i32, i32, i32, i32)> for PhysicalRect {
    fn from((x, y, width, height): (i32, i32, i32, i32)) -> Self {
        Self::new(x, y, width, height)
    }
}

/// Convert a logical-pixel rectangle to physical pixels at
/// `scale`: floor the origin, ceil the far edge, so the child
/// window always fully covers the video rectangle (a 1 px gap
/// would show GPUI background as a seam; a 1 px overlap is
/// clipped by the reserved bars). Non-finite input or a
/// non-positive scale yields an empty rect rather than garbage
/// coordinates; finite-but-huge input saturates at `i32` bounds
/// (Rust float→int casts saturate) instead of wrapping.
pub fn physical_rect(x: f64, y: f64, width: f64, height: f64, scale: f64) -> (i32, i32, i32, i32) {
    physical_rect_of(x, y, width, height, scale).as_tuple()
}

/// [`physical_rect`] returning a [`PhysicalRect`].
pub fn physical_rect_of(x: f64, y: f64, width: f64, height: f64, scale: f64) -> PhysicalRect {
    if ![x, y, width, height, scale].iter().all(|v| v.is_finite()) || scale <= 0.0 {
        return PhysicalRect::EMPTY;
    }
    let left = (x * scale).floor();
    let top = (y * scale).floor();
    let right = ((x + width.max(0.0)) * scale).ceil();
    let bottom = ((y + height.max(0.0)) * scale).ceil();
    PhysicalRect::new(
        left as i32,
        top as i32,
        (right - left).max(0.0) as i32,
        (bottom - top).max(0.0) as i32,
    )
}

/// mpv `wid` value for a Windows HWND (as `isize`). HWNDs are
/// 32-bit-significant (swarm 01 §4.1); zero-extend the low bits.
/// Zero maps to zero, which callers must treat as "no embedding"
/// (mpv would open its own window) — `EmbeddedSurface` never
/// hands out a zero `wid` because creation fails first.
pub fn wid_value(hwnd: isize) -> i64 {
    (hwnd as usize as u32) as i64
}

/// Validate a caller-supplied `wid` before it reaches mpv.
/// `None` is the honest headless/own-window mode. `Some(wid)`
/// must be a real 32-bit-significant window handle
/// (`1..=0xFFFF_FFFF`, the range [`wid_value`] produces):
/// `Some(0)` would silently make mpv open its *own* window
/// while the app believes video is embedded (black capture
/// sibling over the layout, input swallowed), and a negative
/// or wider value is not a handle mpv can embed into. Callers
/// (factory, engine, player thread) turn `Err` into an honest
/// init failure instead of forwarding it.
pub fn validate_wid(wid: Option<i64>) -> Result<Option<i64>, &'static str> {
    match wid {
        None => Ok(None),
        Some(wid) if (1..=i64::from(u32::MAX)).contains(&wid) => Ok(Some(wid)),
        Some(_) => Err("invalid wid: not a live child-window handle"),
    }
}

/// A usable layout scale factor, or `None` for non-finite /
/// non-positive input. Resize entry points must reject `None`
/// and keep the previous bounds: feeding a bad scale through
/// [`physical_rect_of`] yields an empty rect, which would
/// collapse the video child to 0×0 on a transient bad report
/// (e.g. scale 0 before first layout) instead of leaving the
/// last good geometry in place.
pub fn validate_scale(scale: f64) -> Option<f64> {
    (scale.is_finite() && scale > 0.0).then_some(scale)
}

// ---------------------------------------------------------------------------
// DPI
// ---------------------------------------------------------------------------

/// The DPI Windows reports at 100% scaling.
pub const BASE_DPI: u32 = 96;

/// Scale factor for a Win32 DPI value (`GetDpiForWindow`,
/// `WM_DPICHANGED` wparam). `0` (API failure / pre-Win10) maps to
/// `1.0`: unscaled is the only safe guess, and the next real DPI
/// notification corrects it.
pub fn scale_from_dpi(dpi: u32) -> f64 {
    if dpi == 0 {
        1.0
    } else {
        f64::from(dpi) / f64::from(BASE_DPI)
    }
}

/// Inverse of [`scale_from_dpi`], rounded to the nearest DPI.
/// Non-finite / non-positive scale yields [`BASE_DPI`].
pub fn dpi_from_scale(scale: f64) -> u32 {
    if !scale.is_finite() || scale <= 0.0 {
        return BASE_DPI;
    }
    (scale * f64::from(BASE_DPI))
        .round()
        .clamp(1.0, f64::from(u32::MAX)) as u32
}

/// Re-express a physical rect computed at `old_scale` at
/// `new_scale` (monitor move / `WM_DPICHANGED` when the caller
/// only has the old physical rect, not the logical layout).
/// Prefer recomputing from logical layout with
/// [`physical_rect_of`] when available — repeated rescaling
/// accumulates rounding. Invalid scales return the rect
/// unchanged: keeping the old bounds beats collapsing the video
/// to nothing on a bad DPI report.
pub fn rescale_rect(rect: PhysicalRect, old_scale: f64, new_scale: f64) -> PhysicalRect {
    if !old_scale.is_finite() || !new_scale.is_finite() || old_scale <= 0.0 || new_scale <= 0.0 {
        return rect;
    }
    physical_rect_of(
        f64::from(rect.x),
        f64::from(rect.y),
        f64::from(rect.width),
        f64::from(rect.height),
        new_scale / old_scale,
    )
}

// ---------------------------------------------------------------------------
// Reserved bars / fullscreen / letterbox
// ---------------------------------------------------------------------------

/// The video rectangle inside a parent client area, given the
/// reserved top/bottom bar heights in the *same* pixel space as
/// `client` (physical pixels for the child window).
///
/// Contract (swarm 01 §5.1, `docs/PLAYER_SPIKE.md` §4):
/// - Windowed: bars are always reserved, so the video rect is
///   `client` inset by both bars regardless of `bars_visible`.
/// - Fullscreen with bars hidden (auto-hide): video fills the
///   whole client area.
/// - Fullscreen with bars shown: same inset as windowed.
///
/// Bars taller than the client area yield an empty rect pinned
/// inside the client area, never a negative size or an origin
/// outside it.
pub fn video_rect(
    client: PhysicalRect,
    top_bar: i32,
    bottom_bar: i32,
    fullscreen: bool,
    bars_visible: bool,
) -> PhysicalRect {
    if fullscreen && !bars_visible {
        return client;
    }
    // Defensive against literal rects with negative size (see
    // `is_empty`): `clamp(0, negative)` would panic.
    let height = client.height.max(0);
    let top = top_bar.clamp(0, height);
    let bottom = bottom_bar.clamp(0, height - top);
    PhysicalRect::new(
        client.x,
        client.y.saturating_add(top),
        client.width,
        height - top - bottom,
    )
}

/// Largest rect of aspect `video_width:video_height` centred in
/// `container` (letterbox/pillarbox). mpv letterboxes inside the
/// `wid` child itself, so this is for seam/colour checks and any
/// future surface that must match mpv's picture area exactly —
/// not for sizing the child, which always gets the full video
/// rectangle. A zero video dimension returns `container`
/// unchanged (unknown aspect: assume fill).
pub fn letterbox_rect(
    container: PhysicalRect,
    video_width: u32,
    video_height: u32,
) -> PhysicalRect {
    if container.is_empty() || video_width == 0 || video_height == 0 {
        return container;
    }
    // Compare aspects in u64 to avoid float rounding at 4K+.
    let cw = container.width as u64;
    let ch = container.height as u64;
    let vw = u64::from(video_width);
    let vh = u64::from(video_height);
    let (w, h) = if cw * vh <= ch * vw {
        (cw, (cw * vh / vw).max(1)) // width-limited
    } else {
        ((ch * vw / vh).max(1), ch) // height-limited
    };
    let w = w as i32;
    let h = h as i32;
    PhysicalRect::new(
        container.x.saturating_add((container.width - w) / 2),
        container.y.saturating_add((container.height - h) / 2),
        w,
        h,
    )
}

// ---------------------------------------------------------------------------
// Input translation (capture-window messages -> EmbedInput)
// ---------------------------------------------------------------------------

/// Win32 message ids the capture window translates. Values are
/// the documented `WM_*` constants; they live here (not in
/// `windows_embed`) so translation is testable headlessly.
pub mod msg {
    pub const MOUSE_MOVE: u32 = 0x0200;
    pub const LBUTTON_DOWN: u32 = 0x0201;
    pub const LBUTTON_UP: u32 = 0x0202;
    pub const LBUTTON_DBLCLK: u32 = 0x0203;
    pub const RBUTTON_DOWN: u32 = 0x0204;
    pub const RBUTTON_DBLCLK: u32 = 0x0206;
    pub const MBUTTON_DOWN: u32 = 0x0207;
    pub const MOUSE_WHEEL: u32 = 0x020A;
    pub const XBUTTON_DOWN: u32 = 0x020B;
    pub const MOUSE_HWHEEL: u32 = 0x020E;
    pub const MOUSE_LEAVE: u32 = 0x02A3;
    pub const KEY_DOWN: u32 = 0x0100;
    pub const SYS_KEY_DOWN: u32 = 0x0104;
    pub const SET_FOCUS: u32 = 0x0007;
    pub const KILL_FOCUS: u32 = 0x0008;
}

/// One wheel notch as Win32 reports it (`WHEEL_DELTA`). Precision
/// touchpads send fractions of this; see [`WheelAccumulator`].
pub const WHEEL_DELTA: i32 = 120;

/// Keyboard modifiers held during an input event, as read by the
/// capture proc via `GetKeyState` (message params alone do not
/// carry them reliably).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Modifiers(u8);

impl Modifiers {
    pub const NONE: Self = Self(0);
    pub const SHIFT: Self = Self(0b001);
    pub const CTRL: Self = Self(0b010);
    pub const ALT: Self = Self(0b100);

    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl std::ops::BitOr for Modifiers {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

/// A key the player cares about, translated from a Win32 virtual
/// key code. Letters/digits arrive as their uppercase ASCII
/// (`VK_A`..=`VK_Z`, `VK_0`..=`VK_9` are defined that way);
/// layout-dependent text input is GPUI's job, not the capture
/// window's — these are shortcut keys only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EmbedKey {
    Space,
    Enter,
    Escape,
    Tab,
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    Char(char),
    Function(u8),
    /// Any other virtual key, passed through uninterpreted so the
    /// app can still bind it.
    Other(u32),
}

/// Translate a Win32 virtual key code (`VK_*`).
pub fn translate_vk(vk: u32) -> EmbedKey {
    match vk {
        0x20 => EmbedKey::Space,     // VK_SPACE
        0x0D => EmbedKey::Enter,     // VK_RETURN
        0x1B => EmbedKey::Escape,    // VK_ESCAPE
        0x09 => EmbedKey::Tab,       // VK_TAB
        0x08 => EmbedKey::Backspace, // VK_BACK
        0x2E => EmbedKey::Delete,    // VK_DELETE
        0x25 => EmbedKey::Left,      // VK_LEFT
        0x27 => EmbedKey::Right,     // VK_RIGHT
        0x26 => EmbedKey::Up,        // VK_UP
        0x28 => EmbedKey::Down,      // VK_DOWN
        0x24 => EmbedKey::Home,      // VK_HOME
        0x23 => EmbedKey::End,       // VK_END
        0x21 => EmbedKey::PageUp,    // VK_PRIOR
        0x22 => EmbedKey::PageDown,  // VK_NEXT
        0x30..=0x39 | 0x41..=0x5A => EmbedKey::Char(char::from(vk as u8)),
        0x70..=0x87 => EmbedKey::Function((vk - 0x70 + 1) as u8), // VK_F1..=VK_F24
        other => EmbedKey::Other(other),
    }
}

/// One input event forwarded from the capture window to the app.
///
/// Coordinates: mouse-button/move coordinates are client
/// coordinates of the capture window, i.e. relative to the video
/// rectangle's top-left in physical pixels (divide by scale for
/// logical). Wheel coordinates are *screen* coordinates — that
/// is what `WM_MOUSEWHEEL` delivers, and converting needs the
/// window rect, which the pure layer does not have; the app
/// rarely needs them (volume), and the asymmetry is documented
/// rather than hidden.
///
/// The app maps these to player commands (click → toggle pause,
/// double-click → toggle fullscreen, wheel → volume, keys → the
/// existing player key map). Policy lives in the app; this enum
/// is deliberately just what happened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmbedInput {
    PrimaryDown {
        x: i32,
        y: i32,
    },
    PrimaryUp {
        x: i32,
        y: i32,
    },
    /// Second click of a double-click. Win32 delivers
    /// `PrimaryDown` for the first click before this, so an app
    /// that toggles pause on `PrimaryDown` *and* fullscreen here
    /// will also flip pause — use [`ClickDisambiguator`] if that
    /// matters, or accept the YouTube-style behaviour.
    PrimaryDoubleClick {
        x: i32,
        y: i32,
    },
    SecondaryDown {
        x: i32,
        y: i32,
    },
    SecondaryDoubleClick {
        x: i32,
        y: i32,
    },
    MiddleDown {
        x: i32,
        y: i32,
    },
    /// Mouse back/forward buttons (`button` is 1 or 2 as Win32
    /// numbers them); conventionally prev/next episode here.
    ExtraButton {
        button: u16,
        x: i32,
        y: i32,
    },
    /// Raw wheel delta in `WHEEL_DELTA` units (120 = one notch,
    /// positive = away from user / right for horizontal). Feed
    /// through [`WheelAccumulator`] for notch steps.
    Wheel {
        delta: i32,
        horizontal: bool,
        screen_x: i32,
        screen_y: i32,
        modifiers: Modifiers,
    },
    MouseMove {
        x: i32,
        y: i32,
    },
    MouseLeave,
    Key {
        key: EmbedKey,
        modifiers: Modifiers,
        /// Auto-repeat (`WM_KEYDOWN` previous-state bit). Shortcut
        /// handlers usually ignore repeats except seek/volume.
        repeat: bool,
    },
    FocusGained,
    FocusLost,
}

/// `GET_X_LPARAM` / `GET_Y_LPARAM`: signed 16-bit halves. The
/// sign extension matters — coordinates go negative when the
/// pointer is captured outside the window or on a monitor left
/// of / above the primary.
fn lparam_xy(lparam: isize) -> (i32, i32) {
    let x = (lparam & 0xFFFF) as u16 as i16 as i32;
    let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
    (x, y)
}

/// Translate one capture-window message. `modifiers` is the
/// caller's `GetKeyState` snapshot. Returns `None` for messages
/// the app does not consume (the proc then defers to
/// `DefWindowProcW`).
pub fn translate_message(
    message: u32,
    wparam: usize,
    lparam: isize,
    modifiers: Modifiers,
) -> Option<EmbedInput> {
    let (x, y) = lparam_xy(lparam);
    match message {
        msg::LBUTTON_DOWN => Some(EmbedInput::PrimaryDown { x, y }),
        msg::LBUTTON_UP => Some(EmbedInput::PrimaryUp { x, y }),
        msg::LBUTTON_DBLCLK => Some(EmbedInput::PrimaryDoubleClick { x, y }),
        msg::RBUTTON_DOWN => Some(EmbedInput::SecondaryDown { x, y }),
        msg::RBUTTON_DBLCLK => Some(EmbedInput::SecondaryDoubleClick { x, y }),
        msg::MBUTTON_DOWN => Some(EmbedInput::MiddleDown { x, y }),
        msg::XBUTTON_DOWN => Some(EmbedInput::ExtraButton {
            // GET_XBUTTON_WPARAM: high word, 1 = back, 2 = forward.
            button: (wparam >> 16) as u16,
            x,
            y,
        }),
        msg::MOUSE_WHEEL | msg::MOUSE_HWHEEL => Some(EmbedInput::Wheel {
            // GET_WHEEL_DELTA_WPARAM: signed high word.
            delta: ((wparam >> 16) & 0xFFFF) as u16 as i16 as i32,
            horizontal: message == msg::MOUSE_HWHEEL,
            screen_x: x,
            screen_y: y,
            modifiers,
        }),
        msg::MOUSE_MOVE => Some(EmbedInput::MouseMove { x, y }),
        msg::MOUSE_LEAVE => Some(EmbedInput::MouseLeave),
        msg::KEY_DOWN | msg::SYS_KEY_DOWN => Some(EmbedInput::Key {
            key: translate_vk(wparam as u32),
            modifiers,
            // lparam bit 30: previous key state (1 = was down).
            repeat: lparam & (1 << 30) != 0,
        }),
        msg::SET_FOCUS => Some(EmbedInput::FocusGained),
        msg::KILL_FOCUS => Some(EmbedInput::FocusLost),
        _ => None,
    }
}

/// Accumulates raw wheel deltas into whole notches, carrying the
/// sub-notch remainder precision touchpads produce. Without this,
/// slow touchpad scrolling (deltas of e.g. 30) would round to
/// zero forever and volume would never move.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WheelAccumulator {
    remainder: i32,
}

impl WheelAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a raw delta; returns whole notches to apply now
    /// (signed, truncating toward zero so direction flips do not
    /// get a free notch from the carried remainder).
    pub fn add(&mut self, delta: i32) -> i32 {
        let total = self.remainder.saturating_add(delta);
        let notches = total / WHEEL_DELTA;
        self.remainder = total - notches * WHEEL_DELTA;
        notches
    }

    pub fn remainder(self) -> i32 {
        self.remainder
    }

    pub fn reset(&mut self) {
        self.remainder = 0;
    }
}

/// What a click sequence resolved to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClickAction {
    Single,
    Double,
}

/// Default single/double-click disambiguation window (the system
/// double-click time defaults to 500 ms; 300 ms keeps pause
/// feeling responsive while catching deliberate double-clicks —
/// the app may pass `GetDoubleClickTime` instead).
pub const DEFAULT_CLICK_WINDOW_MS: u64 = 300;

/// Resolves primary clicks into single vs double without the
/// first click of a double also toggling pause.
///
/// Trade-off, stated plainly: using this delays every single
/// click by `window_ms` (the app must `poll` on a timer / frame
/// tick). Not using it makes pause toggle instantly but a
/// double-click fullscreen also flips pause (down, then double).
/// Either is defensible; this type exists so the choice is the
/// app's, with the state machine already tested.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClickDisambiguator {
    window_ms: u64,
    pending_since: Option<u64>,
}

impl ClickDisambiguator {
    pub fn new(window_ms: u64) -> Self {
        Self {
            window_ms,
            pending_since: None,
        }
    }

    /// A primary-button down at `now_ms` (monotonic). Returns
    /// `Double` if it lands inside the window of a pending click
    /// even when Win32 did not classify it as a double-click
    /// (defensive; with `CS_DBLCLKS` it normally does).
    pub fn on_click(&mut self, now_ms: u64) -> Option<ClickAction> {
        match self.pending_since {
            Some(since) if now_ms.saturating_sub(since) <= self.window_ms => {
                self.pending_since = None;
                Some(ClickAction::Double)
            }
            _ => {
                self.pending_since = Some(now_ms);
                None
            }
        }
    }

    /// Win32 classified this as a double-click: resolve now and
    /// drop the pending single.
    pub fn on_double_click(&mut self) -> ClickAction {
        self.pending_since = None;
        ClickAction::Double
    }

    /// Call on a timer/frame tick; resolves a pending click to
    /// `Single` once the window has passed.
    pub fn poll(&mut self, now_ms: u64) -> Option<ClickAction> {
        match self.pending_since {
            Some(since) if now_ms.saturating_sub(since) > self.window_ms => {
                self.pending_since = None;
                Some(ClickAction::Single)
            }
            _ => None,
        }
    }

    pub fn cancel(&mut self) {
        self.pending_since = None;
    }

    pub fn is_pending(self) -> bool {
        self.pending_since.is_some()
    }
}

impl Default for ClickDisambiguator {
    fn default() -> Self {
        Self::new(DEFAULT_CLICK_WINDOW_MS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_rect_covers_without_seams() {
        assert_eq!(
            physical_rect(0.0, 56.0, 1280.0, 720.0, 1.0),
            (0, 56, 1280, 720)
        );
        // 125% scaling, fractional origin: floor origin, ceil edge.
        let (x, y, w, h) = physical_rect(10.2, 20.6, 100.0, 50.0, 1.25);
        assert_eq!(x, 12); // floor(12.75)
        assert_eq!(y, 25); // floor(25.75)
        assert!(x + w >= ((10.2f64 + 100.0) * 1.25).ceil() as i32);
        assert!(y + h >= ((20.6f64 + 50.0) * 1.25).ceil() as i32);
        // Degenerate input is empty, never negative-sized.
        assert_eq!(physical_rect(f64::NAN, 0.0, 10.0, 10.0, 1.0), (0, 0, 0, 0));
        assert_eq!(physical_rect(0.0, 0.0, -5.0, 10.0, 0.0), (0, 0, 0, 0));
        assert_eq!(physical_rect(5.0, 5.0, 0.0, 0.0, 2.0), (10, 10, 0, 0));
        // Negative logical size clamps to empty at the origin.
        assert_eq!(physical_rect(5.0, 5.0, -10.0, -10.0, 1.0), (5, 5, 0, 0));
        // Huge finite input saturates, never wraps negative.
        let r = physical_rect_of(0.0, 0.0, 1e18, 1e18, 4.0);
        assert_eq!(r.width, i32::MAX);
        assert_eq!(r.height, i32::MAX);
        assert_eq!(r.right(), i32::MAX);
    }

    #[test]
    fn wid_value_zero_extends_low_32_bits() {
        assert_eq!(wid_value(0x1234), 0x1234);
        assert_eq!(wid_value(-1), 0xFFFF_FFFF);
        assert_eq!(wid_value(0), 0);
    }

    #[test]
    fn validate_wid_rejects_zero_negative_and_wide() {
        // None = honest own-window mode; a real handle passes.
        assert_eq!(validate_wid(None), Ok(None));
        assert_eq!(validate_wid(Some(0x1234)), Ok(Some(0x1234)));
        assert_eq!(
            validate_wid(Some(i64::from(u32::MAX))),
            Ok(Some(i64::from(u32::MAX)))
        );
        // Some(0) must never reach mpv: it means "own window"
        // there, silently un-embedding the video.
        assert!(validate_wid(Some(0)).is_err());
        assert!(validate_wid(Some(-1)).is_err());
        assert!(validate_wid(Some(i64::from(u32::MAX) + 1)).is_err());
    }

    #[test]
    fn validate_scale_rejects_non_finite_and_non_positive() {
        assert_eq!(validate_scale(1.25), Some(1.25));
        assert_eq!(validate_scale(0.0), None);
        assert_eq!(validate_scale(-1.0), None);
        assert_eq!(validate_scale(f64::NAN), None);
        assert_eq!(validate_scale(f64::INFINITY), None);
    }

    #[test]
    fn literal_negative_rect_is_empty_and_never_panics() {
        // Public fields let a literal bypass `new`'s clamping.
        let bad = PhysicalRect {
            x: 0,
            y: 0,
            width: -10,
            height: -10,
        };
        assert!(bad.is_empty());
        let r = video_rect(bad, 56, 76, false, true);
        assert!(r.is_empty());
        assert_eq!(letterbox_rect(bad, 1280, 720), bad);
    }

    #[test]
    fn physical_rect_struct_clamps_and_saturates() {
        let r = PhysicalRect::new(-10, 20, -5, 30);
        assert_eq!(r.as_tuple(), (-10, 20, 0, 30));
        assert!(r.is_empty());
        assert_eq!(PhysicalRect::from((1, 2, 3, 4)).bottom(), 6);
        assert_eq!(PhysicalRect::new(i32::MAX - 1, 0, 100, 0).right(), i32::MAX);
    }

    #[test]
    fn dpi_scale_round_trips() {
        assert_eq!(scale_from_dpi(96), 1.0);
        assert_eq!(scale_from_dpi(120), 1.25);
        assert_eq!(scale_from_dpi(192), 2.0);
        assert_eq!(scale_from_dpi(0), 1.0);
        for dpi in [96, 120, 144, 168, 192, 240] {
            assert_eq!(dpi_from_scale(scale_from_dpi(dpi)), dpi);
        }
        assert_eq!(dpi_from_scale(0.0), BASE_DPI);
        assert_eq!(dpi_from_scale(f64::NAN), BASE_DPI);
    }

    #[test]
    fn rescale_rect_tracks_dpi_change() {
        // 100% -> 150%: same logical rect, 1.5x physical.
        let r = PhysicalRect::new(0, 56, 1280, 720);
        assert_eq!(
            rescale_rect(r, 1.0, 1.5),
            PhysicalRect::new(0, 84, 1920, 1080)
        );
        // And back (ceil/floor keep coverage, may grow by 1px).
        let back = rescale_rect(rescale_rect(r, 1.0, 1.25), 1.25, 1.0);
        assert!(back.width >= r.width && back.width <= r.width + 1);
        // Invalid scale: unchanged, not collapsed.
        assert_eq!(rescale_rect(r, 0.0, 2.0), r);
        assert_eq!(rescale_rect(r, 1.0, f64::INFINITY), r);
    }

    #[test]
    fn video_rect_reserves_bars_except_fullscreen_hidden() {
        let client = PhysicalRect::new(0, 0, 1920, 1080);
        // Windowed: bars always reserved, even if "hidden".
        assert_eq!(
            video_rect(client, 56, 76, false, true),
            PhysicalRect::new(0, 56, 1920, 948)
        );
        assert_eq!(
            video_rect(client, 56, 76, false, false),
            PhysicalRect::new(0, 56, 1920, 948)
        );
        // Fullscreen auto-hidden: full client.
        assert_eq!(video_rect(client, 56, 76, true, false), client);
        // Fullscreen bars shown: inset again.
        assert_eq!(
            video_rect(client, 56, 76, true, true),
            PhysicalRect::new(0, 56, 1920, 948)
        );
        // Bars taller than client: empty, origin inside client.
        let tiny = PhysicalRect::new(10, 10, 100, 50);
        let r = video_rect(tiny, 56, 76, false, true);
        assert!(r.is_empty());
        assert!(r.y >= tiny.y && r.y <= tiny.bottom());
        // Negative bar heights clamp to zero.
        assert_eq!(video_rect(client, -5, -5, false, true), client);
    }

    #[test]
    fn letterbox_centres_and_fits() {
        let container = PhysicalRect::new(0, 0, 1920, 1080);
        // 4:3 in 16:9: pillarboxed, height-limited.
        assert_eq!(
            letterbox_rect(container, 640, 480),
            PhysicalRect::new(240, 0, 1440, 1080)
        );
        // 21:9 in 16:9: letterboxed, width-limited.
        let r = letterbox_rect(container, 2520, 1080);
        assert_eq!(r.width, 1920);
        assert!(r.height < 1080 && r.y > 0);
        assert_eq!(r.y * 2 + r.height, 1080, "centred within 1px");
        // Exact aspect fills; unknown aspect fills; empty stays.
        assert_eq!(letterbox_rect(container, 1280, 720), container);
        assert_eq!(letterbox_rect(container, 0, 720), container);
        assert_eq!(
            letterbox_rect(PhysicalRect::EMPTY, 1280, 720),
            PhysicalRect::EMPTY
        );
    }

    fn lparam(x: i32, y: i32) -> isize {
        (((y as u16 as usize) << 16) | (x as u16 as usize)) as isize
    }

    #[test]
    fn translate_mouse_messages() {
        let none = Modifiers::NONE;
        assert_eq!(
            translate_message(msg::LBUTTON_DOWN, 0, lparam(10, 20), none),
            Some(EmbedInput::PrimaryDown { x: 10, y: 20 })
        );
        assert_eq!(
            translate_message(msg::LBUTTON_DBLCLK, 0, lparam(10, 20), none),
            Some(EmbedInput::PrimaryDoubleClick { x: 10, y: 20 })
        );
        assert_eq!(
            translate_message(msg::RBUTTON_DOWN, 0, lparam(1, 2), none),
            Some(EmbedInput::SecondaryDown { x: 1, y: 2 })
        );
        // Negative coordinates sign-extend (captured pointer
        // outside the window / monitor left of primary).
        assert_eq!(
            translate_message(msg::MOUSE_MOVE, 0, lparam(-5, -300), none),
            Some(EmbedInput::MouseMove { x: -5, y: -300 })
        );
        assert_eq!(
            translate_message(msg::MOUSE_LEAVE, 0, 0, none),
            Some(EmbedInput::MouseLeave)
        );
        // XBUTTON1 (back) in the wparam high word.
        assert_eq!(
            translate_message(msg::XBUTTON_DOWN, 1 << 16, lparam(3, 4), none),
            Some(EmbedInput::ExtraButton {
                button: 1,
                x: 3,
                y: 4
            })
        );
        // Unconsumed message: None -> DefWindowProcW.
        assert_eq!(translate_message(0x0010, 0, 0, none), None); // WM_CLOSE
    }

    #[test]
    fn translate_wheel_signed_delta_and_modifiers() {
        let mods = Modifiers::CTRL | Modifiers::SHIFT;
        // Delta -120 (toward user) in high word, screen coords.
        let wparam = ((-120i16 as u16 as usize) << 16) | 0x0008;
        assert_eq!(
            translate_message(msg::MOUSE_WHEEL, wparam, lparam(500, 400), mods),
            Some(EmbedInput::Wheel {
                delta: -120,
                horizontal: false,
                screen_x: 500,
                screen_y: 400,
                modifiers: mods,
            })
        );
        let wparam = 120usize << 16;
        match translate_message(msg::MOUSE_HWHEEL, wparam, lparam(0, 0), Modifiers::NONE) {
            Some(EmbedInput::Wheel {
                delta: 120,
                horizontal: true,
                ..
            }) => {}
            other => panic!("expected horizontal wheel, got {other:?}"),
        }
        assert!(mods.contains(Modifiers::CTRL));
        assert!(!mods.contains(Modifiers::ALT));
        assert!(Modifiers::NONE.is_empty());
    }

    #[test]
    fn translate_keys() {
        assert_eq!(translate_vk(0x20), EmbedKey::Space);
        assert_eq!(translate_vk(0x46), EmbedKey::Char('F'));
        assert_eq!(translate_vk(0x4D), EmbedKey::Char('M'));
        assert_eq!(translate_vk(0x35), EmbedKey::Char('5'));
        assert_eq!(translate_vk(0x70), EmbedKey::Function(1));
        assert_eq!(translate_vk(0x7B), EmbedKey::Function(12));
        assert_eq!(translate_vk(0x25), EmbedKey::Left);
        assert_eq!(translate_vk(0xFF), EmbedKey::Other(0xFF));

        // Repeat bit (lparam bit 30) surfaces; Alt combos arrive
        // as SYS_KEY_DOWN and translate the same way.
        let repeat_lparam = (1isize << 30) | 1;
        assert_eq!(
            translate_message(msg::KEY_DOWN, 0x27, repeat_lparam, Modifiers::SHIFT),
            Some(EmbedInput::Key {
                key: EmbedKey::Right,
                modifiers: Modifiers::SHIFT,
                repeat: true,
            })
        );
        assert_eq!(
            translate_message(msg::SYS_KEY_DOWN, 0x0D, 1, Modifiers::ALT),
            Some(EmbedInput::Key {
                key: EmbedKey::Enter,
                modifiers: Modifiers::ALT,
                repeat: false,
            })
        );
        assert_eq!(
            translate_message(msg::SET_FOCUS, 0, 0, Modifiers::NONE),
            Some(EmbedInput::FocusGained)
        );
    }

    #[test]
    fn wheel_accumulator_carries_sub_notch_remainder() {
        let mut acc = WheelAccumulator::new();
        // Precision touchpad: four 30-unit deltas = one notch.
        assert_eq!(acc.add(30), 0);
        assert_eq!(acc.add(30), 0);
        assert_eq!(acc.add(30), 0);
        assert_eq!(acc.add(30), 1);
        assert_eq!(acc.remainder(), 0);
        // Classic wheel: exact notches, both directions.
        assert_eq!(acc.add(240), 2);
        assert_eq!(acc.add(-120), -1);
        // Direction flip does not mint a free notch.
        assert_eq!(acc.add(90), 0);
        assert_eq!(acc.add(-90), 0);
        assert_eq!(acc.remainder(), 0);
        acc.add(60);
        acc.reset();
        assert_eq!(acc.remainder(), 0);
        // Saturating: absurd deltas cannot overflow.
        assert!(acc.add(i32::MAX) > 0);
    }

    #[test]
    fn click_disambiguator_single_double_and_expiry() {
        let mut d = ClickDisambiguator::new(300);
        // Lone click resolves Single only after the window.
        assert_eq!(d.on_click(1_000), None);
        assert!(d.is_pending());
        assert_eq!(d.poll(1_300), None, "boundary still pending");
        assert_eq!(d.poll(1_301), Some(ClickAction::Single));
        assert_eq!(d.poll(2_000), None, "no double resolution");

        // Win32 double-click cancels the pending single.
        assert_eq!(d.on_click(2_000), None);
        assert_eq!(d.on_double_click(), ClickAction::Double);
        assert_eq!(d.poll(3_000), None);

        // Second click inside window resolves Double even without
        // a DBLCLK message.
        assert_eq!(d.on_click(4_000), None);
        assert_eq!(d.on_click(4_200), Some(ClickAction::Double));

        // Click after expiry starts a fresh pending single.
        assert_eq!(d.on_click(5_000), None);
        assert_eq!(d.on_click(5_500), None);
        assert_eq!(d.poll(5_801), Some(ClickAction::Single));

        // Cancel drops pending (e.g. pointer left / surface hid).
        assert_eq!(d.on_click(6_000), None);
        d.cancel();
        assert_eq!(d.poll(7_000), None);
    }
}

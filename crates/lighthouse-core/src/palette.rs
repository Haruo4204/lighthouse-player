//! Artwork palette extraction: vibrant colour identity from decoded
//! artwork pixels, plus the AA-safe variants text can sit on.
//!
//! Placement: `lighthouse-core`, not `lighthouse-metadata`. A palette is shared
//! vocabulary — the metadata/image layer produces artwork, the app shell
//! consumes colour — and extraction is a pure function of bytes the
//! caller already decoded. Putting it here keeps it free of I/O, async,
//! the database and any image-codec dependency: decoding untrusted
//! JPEG/PNG/WebP stays with the one decoder the app already links
//! (via GPUI/`image` in `cinema-app`), and this module only ever sees a
//! borrowed, already-decoded pixel buffer. `lighthouse-metadata` would have
//! dragged tokio/reqwest/SQLite into every palette consumer and tempted
//! a second codec stack into the default build.
//!
//! # Area-weighted hue, capped saturation (W7)
//!
//! The palette drives the whole app — background, glass, Continue
//! Watching sheet — in the spirit of Concept 2 "Liquid Glass" colour
//! over the Hybrid 6 layout, but it must never turn the app blood
//! red because a night-sky photograph contains one small saturated
//! red patch. Two rules prevent that, for every movie:
//!
//! - **Hue sanity:** chromatic pixels are grouped into area-weighted
//!   hue families (a fragmented blue sky spread over dozens of
//!   histogram bins counts as one large blue family, however small
//!   each bin is). The largest family drives `vibrant`/`accent` and
//!   every surface tint; the second family, only when it covers a
//!   deliberate share of the frame, drives `secondary` (the warm
//!   brown accent against a deep night-blue room). A third, small
//!   saturated patch drives nothing: it is excluded from
//!   `vibrant`/`accent`/`secondary`/`lamp`/`ink` alike.
//! - **Saturation cap:** every artwork-derived theme colour is
//!   darker and less saturated than the old boost-to-0.92/0.95
//!   derivation. Surfaces (`background`/`glass_tint`/`sheet`) cap at
//!   [`MAX_SURFACE_SATURATION`], `room` at [`MAX_ROOM_SATURATION`],
//!   and `vibrant`/`accent`/`secondary`/`lamp`/`ink` at
//!   [`MAX_ACCENT_SATURATION`], with surface lightness ranges pulled
//!   down to match. Only the raw reporting colour (`dominant`) and
//!   the brand-pink identity accent of weak/fallback palettes sit
//!   outside the caps; neither is a movie-derived theme colour.
//!
//! # Guarantees
//!
//! - Pure and deterministic: same pixels in, same palette out, on any
//!   thread. No I/O, no globals, no clock. Call it on the decode
//!   worker, never the UI thread; hand the finished [`ArtworkPalette`]
//!   (a small `Copy` value, `Send + Sync`) to the UI.
//! - Bounded work and memory regardless of input size: at most
//!   [`MAX_PALETTE_SAMPLES`] pixels are sampled (deterministic
//!   per-axis strides, chosen so the sampled grid provably fits the
//!   cap at any aspect ratio) into a fixed 4096-bin histogram
//!   (~64 KiB, heap, freed on return). A 1920×1080 backdrop and a
//!   296×444 poster cost the same.
//! - AA by construction, including translucent sheet glass:
//!   `on_sheet`, `muted_on_sheet` and `accent_text` contrast
//!   ≥ 4.5:1 against `sheet` **at 88% alpha over the brightest
//!   possible artwork** (white — composite luminance only grows with
//!   the underlay, so white is the worst case), hence also against
//!   the opaque `sheet` and at any alpha ≥ 88% over any artwork
//!   (DESIGN_SYSTEM §3.4/§3.5). `on_accent` ≥ 4.5:1 against
//!   `accent_fill`. The derivation loops darken/lighten until the
//!   ratios hold against that worst-case composite, so the guarantee
//!   covers every hue, not just tested ones. Below 88% alpha, and
//!   for `glass_tint` (a tint, not a text surface), there is no text
//!   guarantee.
//! - Weak or missing artwork never yields a broken palette: grey /
//!   near-uniform art keeps its dominant/ink/lamp but takes the brand
//!   pink accent ([`PaletteSource::WeakArtwork`]); empty, fully
//!   transparent or absent art yields [`fallback_palette`] exactly
//!   ([`PaletteSource::Fallback`]), built from DESIGN_SYSTEM tokens.
//!
//! Input pixels are non-premultiplied sRGB. If a decoder hands over
//! premultiplied alpha, un-premultiply first or colours will read dark.

/// Hard cap on pixels examined per extraction, however large the
/// artwork. 16 384 samples (a 128×128 grid's worth) is far past the
/// point where dominant/vibrant selection stabilises for posters and
/// backdrops, and bounds extraction to well under a millisecond of
/// histogram work on the decode worker.
pub const MAX_PALETTE_SAMPLES: usize = 16_384;

/// Largest accepted artwork dimension (either axis). Real poster /
/// backdrop variants are ≤ 1920 px; this only rejects corrupt headers
/// before any arithmetic on them.
pub const MAX_ARTWORK_DIMENSION: u32 = 16_384;

/// Largest accepted pixel count (width × height). Bounds stride
/// arithmetic; sampling cost is already capped by
/// [`MAX_PALETTE_SAMPLES`].
pub const MAX_ARTWORK_PIXELS: u64 = 64 * 1024 * 1024;

/// Default [`PaletteCache`] capacity: a few screens of rails plus hero
/// and detail. Each entry is a palette (~40 bytes) plus a bounded key,
/// so the default cache is tens of KiB.
pub const DEFAULT_PALETTE_CACHE_CAPACITY: usize = 128;

/// Hard ceiling on [`PaletteCache`] capacity, however it is configured.
/// Keeps the cache's linear LRU scan and memory trivially bounded.
pub const MAX_PALETTE_CACHE_CAPACITY: usize = 512;

/// Longest accepted artwork id in a [`PaletteKey`], in bytes. Ids are
/// provider/media identifiers or cache-file names, never URLs with
/// tokens — keep them short and non-secret.
pub const MAX_ARTWORK_ID_BYTES: usize = 256;

/// WCAG AA contrast floor for normal text, the ratio every
/// text-bearing palette pair is derived to meet or beat.
pub const AA_CONTRAST: f32 = 4.5;

/// Minimum `sheet` alpha (permille) at which the AA text guarantee
/// holds over arbitrary artwork. Sheet text colours are derived
/// against `sheet` composited at this alpha over white, the
/// brightest possible underlay; more alpha or darker artwork only
/// improves their contrast. Re-exported from `lighthouse_core` so the
/// shell derives its sheet alphas from this floor, never a copy.
pub const SHEET_MIN_ALPHA_PERMILLE: u16 = 880;

/// Relative-luminance cap for [`ArtworkPalette::room`]. This is the
/// legacy Home/stage room cap (`palette_caps::ROOM` /
/// `stage::ROOM_LUMINANCE_CAP`, both 0.020), moved here so the room
/// tone has one derivation: at a fixed HSL lightness a yellow/green
/// tone carries ~4x a blue tone's luminance, so capping luminance
/// (not lightness) is what keeps every hue equally dark under text.
pub const ROOM_LUMINANCE_CAP: f32 = 0.020;

/// Saturation ceiling for artwork-derived surface colours
/// (`background`, `glass_tint`, `sheet`), every movie, no
/// exceptions. The pre-W7 derivation boosted these to 0.90–0.95,
/// which is how a night-sky still turned the whole app blood red;
/// 0.42 keeps the film's hue legible at surface lightness without
/// neon. `pub(crate)` until `lib.rs` re-exports it for the shell.
pub(crate) const MAX_SURFACE_SATURATION: f32 = 0.42;

/// Saturation ceiling for [`ArtworkPalette::room`]. Was up to 0.88
/// through the legacy encoded→palette curve; 0.45 at the
/// [`ROOM_LUMINANCE_CAP`] luminance is a deep, muted room tone.
pub(crate) const MAX_ROOM_SATURATION: f32 = 0.45;

/// Saturation ceiling for artwork-derived accent colours
/// (`vibrant`, `accent`, `secondary`, `lamp`, `ink`). Accents may
/// run hotter than surfaces, never saturated-primary hot: a pure
/// red patch in the art yields at most a muted brick accent, and
/// only if red is actually a dominant hue family.
pub(crate) const MAX_ACCENT_SATURATION: f32 = 0.55;

/// Minimum share of sampled opaque weight a histogram bin needs to
/// be eligible as the `vibrant`/`accent` swatch, when any bin
/// reaches it. Decision: a saturated speck under 1% (a logo bug, a
/// rating badge, one neon pixel cluster) must not recolour the
/// whole app, however saturated it is; 1% of a poster is still a
/// small but deliberate colour region. Exception: fragmented art
/// where *no* bin reaches 1% (a gradient/photo spread over many
/// bins) falls back to the ≥0.2% significant bins, so vibrant
/// selection never starves. `dominant`/`ink`/`lamp` keep the 0.2%
/// floor — they report or glow, they do not drive the app colour.
const VIBRANT_MIN_COVERAGE: f64 = 0.01;

/// Minimum frame share for the second hue family to become
/// `secondary`. Below 8% a distinct hue is a patch, badge or
/// practical light, not an accent the whole app should wear; the
/// palette stays one-hue (`secondary == accent`) instead. This is
/// the line that keeps a 5% red patch out of a blue/brown film
/// while a 16% warm-brown region still accents it.
const SECONDARY_MIN_FAMILY_COVERAGE: f64 = 0.08;

/// A bin counts toward a hue family only if it is genuinely
/// chromatic: HSL saturation at least this, and a channel spread
/// of at least [`CHROMATIC_MIN_SPREAD`] (HSL saturation alone
/// reads 1.0 for near-white pink and near-black maroon, whose
/// "hue" is quantisation noise, not film colour).
const CHROMATIC_MIN_SATURATION: f32 = 0.15;
const CHROMATIC_MIN_SPREAD: u8 = 24;

// DESIGN_SYSTEM identity tokens (docs/DESIGN_SYSTEM.md §3), the
// fallback palette's source and the weak-artwork accent.
const BG: Srgb = Srgb::new(0x17, 0x12, 0x19);
const BG_DEEP: Srgb = Srgb::new(0x0F, 0x0B, 0x12);
const PANEL: Srgb = Srgb::new(0x24, 0x1B, 0x26);
const TEXT: Srgb = Srgb::new(0xF7, 0xF0, 0xF3);
const TEXT_MUTED: Srgb = Srgb::new(0xB8, 0xA6, 0xB0);
const ACCENT: Srgb = Srgb::new(0xF0, 0xB7, 0xC7);
const ACCENT_HOVER: Srgb = Srgb::new(0xF6, 0xC9, 0xD6);
const ON_ACCENT: Srgb = Srgb::new(0x2A, 0x14, 0x20);

/// An sRGB colour, one byte per channel. The only colour type the
/// palette API speaks; the app shell converts to its GPUI colour type
/// at the boundary (one `rgb(r<<16|g<<8|b)`-style mapping).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Srgb {
    /// Red channel.
    pub r: u8,
    /// Green channel.
    pub g: u8,
    /// Blue channel.
    pub b: u8,
}

impl Srgb {
    /// Build a colour from channels.
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// Packed `0x00RRGGBB`, for renderers that take a packed integer.
    pub const fn to_packed(self) -> u32 {
        ((self.r as u32) << 16) | ((self.g as u32) << 8) | self.b as u32
    }

    /// `#RRGGBB` uppercase hex, for logs and design-token comparison.
    pub fn to_hex(self) -> String {
        format!("#{:02X}{:02X}{:02X}", self.r, self.g, self.b)
    }

    /// WCAG 2.2 relative luminance, 0.0 (black) to 1.0 (white).
    pub fn luminance(self) -> f32 {
        fn linear(c: u8) -> f32 {
            let c = c as f32 / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * linear(self.r) + 0.7152 * linear(self.g) + 0.0722 * linear(self.b)
    }

    /// WCAG contrast ratio against `other`, 1.0 to 21.0. Symmetric.
    pub fn contrast_ratio(self, other: Srgb) -> f32 {
        let (hi, lo) = {
            let (a, b) = (self.luminance(), other.luminance());
            if a >= b {
                (a, b)
            } else {
                (b, a)
            }
        };
        (hi + 0.05) / (lo + 0.05)
    }

    /// HSL saturation, 0.0 (grey) to 1.0 (fully saturated).
    pub fn saturation(self) -> f32 {
        self.to_hsl().1
    }

    /// Linear blend toward `other`; `t` is clamped to `0.0..=1.0`
    /// (`0.0` = self, `1.0` = other). Blends in sRGB space, matching
    /// how the design system's precomputed tints were made.
    pub fn blend(self, other: Srgb, t: f32) -> Srgb {
        let t = t.clamp(0.0, 1.0);
        let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t).round() as u8;
        Srgb::new(
            mix(self.r, other.r),
            mix(self.g, other.g),
            mix(self.b, other.b),
        )
    }

    /// This colour at `alpha_permille` (0–1000) composited over
    /// `under`, as a solid. Lets the shell precompute what a glass
    /// tint will actually look like over a known neighbour, and check
    /// text contrast against the composited result.
    pub fn composite_over(self, under: Srgb, alpha_permille: u16) -> Srgb {
        under.blend(self, alpha_permille.min(1000) as f32 / 1000.0)
    }

    /// Saturation-boosted copy: HSL saturation scaled by `factor`,
    /// hue and lightness preserved. This is the Liquid Glass move —
    /// colour gets more vivid, not lighter or greyer.
    ///
    /// **Never reduces saturation.** `cap` is a ceiling on the
    /// *boost*, not a target: a colour already more saturated than
    /// `cap` (or a `factor` ≤ 1, or a NaN `factor`/`cap`) is
    /// returned unchanged rather than desaturated down to the cap.
    /// Grey stays grey (no hue to boost); callers that need colour
    /// from grey art use the brand accent.
    pub fn boosted_saturation(self, factor: f32, cap: f32) -> Srgb {
        let (h, s, l) = self.to_hsl();
        if s <= f32::EPSILON || factor.is_nan() || factor <= 1.0 {
            return self;
        }
        let cap = if cap.is_nan() { s } else { cap.clamp(0.0, 1.0) };
        let target = (s * factor).min(cap).max(s);
        if target <= s {
            return self;
        }
        let boosted = Srgb::from_hsl(h, target, l);
        // Byte rounding must not quietly undo the promise: if the
        // quantised result reads less saturated than the input,
        // keep the input.
        if boosted.saturation() < s {
            self
        } else {
            boosted
        }
    }

    /// Copy with HSL saturation reduced to at most `cap` (hue and
    /// lightness preserved). The W7 counterpart to
    /// [`Srgb::boosted_saturation`]: where that one never reduces,
    /// this one only reduces — a colour already under the cap, a
    /// grey, or a NaN cap is returned unchanged. Byte rounding is
    /// guarded so the result does not read back above the cap by
    /// more than quantisation noise (~0.01 at dark lightness).
    pub fn capped_saturation(self, cap: f32) -> Srgb {
        let (h, s, l) = self.to_hsl();
        if cap.is_nan() || s <= cap.clamp(0.0, 1.0) {
            return self;
        }
        let mut target = cap.clamp(0.0, 1.0);
        loop {
            let capped = Srgb::from_hsl(h, target, l);
            if capped.saturation() <= cap + 0.01 || target <= 0.0 {
                return capped;
            }
            target = (target - 0.02).max(0.0);
        }
    }

    /// Theme shaping: saturation scaled up a touch (muted art
    /// still reads as its hue) but hard-capped, lightness forced
    /// into `lo..=hi`. Every artwork-derived theme colour goes
    /// through here or [`Srgb::capped_saturation`].
    fn shaped(self, cap: f32, lo: f32, hi: f32) -> Srgb {
        let (h, s, l) = self.to_hsl();
        Srgb::from_hsl(h, (s * 1.12).min(cap), l.clamp(lo, hi)).capped_saturation(cap)
    }

    fn to_hsl(self) -> (f32, f32, f32) {
        let (r, g, b) = (
            self.r as f32 / 255.0,
            self.g as f32 / 255.0,
            self.b as f32 / 255.0,
        );
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let l = (max + min) / 2.0;
        if (max - min).abs() < f32::EPSILON {
            return (0.0, 0.0, l);
        }
        let d = max - min;
        let s = if l > 0.5 {
            d / (2.0 - max - min)
        } else {
            d / (max + min)
        };
        let h = if max == r {
            60.0 * (((g - b) / d) % 6.0)
        } else if max == g {
            60.0 * ((b - r) / d + 2.0)
        } else {
            60.0 * ((r - g) / d + 4.0)
        };
        (if h < 0.0 { h + 360.0 } else { h }, s, l)
    }

    fn from_hsl(h: f32, s: f32, l: f32) -> Srgb {
        let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
        let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
        let m = l - c / 2.0;
        let (r, g, b) = match h {
            h if h < 60.0 => (c, x, 0.0),
            h if h < 120.0 => (x, c, 0.0),
            h if h < 180.0 => (0.0, c, x),
            h if h < 240.0 => (0.0, x, c),
            h if h < 300.0 => (x, 0.0, c),
            _ => (c, 0.0, x),
        };
        let byte = |v: f32| ((v + m).clamp(0.0, 1.0) * 255.0).round() as u8;
        Srgb::new(byte(r), byte(g), byte(b))
    }

    #[cfg(test)]
    fn distance(self, other: Srgb) -> f32 {
        let (dr, dg, db) = (
            self.r as f32 - other.r as f32,
            self.g as f32 - other.g as f32,
            self.b as f32 - other.b as f32,
        );
        (dr * dr + dg * dg + db * db).sqrt()
    }
}

/// Byte order of a decoded pixel buffer. Alpha, where present, is
/// non-premultiplied; pixels below ~6% alpha are ignored and the rest
/// are alpha-weighted, so transparent padding cannot tint a palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    /// 4 bytes/pixel: R, G, B, A. What `image`/GPUI decode produces.
    Rgba8,
    /// 4 bytes/pixel: B, G, R, A. Some Windows surfaces.
    Bgra8,
    /// 3 bytes/pixel: R, G, B, implicitly opaque.
    Rgb8,
}

impl PixelFormat {
    const fn bytes_per_pixel(self) -> usize {
        match self {
            PixelFormat::Rgba8 | PixelFormat::Bgra8 => 4,
            PixelFormat::Rgb8 => 3,
        }
    }
}

/// Why a pixel buffer (or cache key) was rejected. Carries no pixel
/// data and no caller strings, so it is always safe to log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteError {
    /// Width or height was zero, above [`MAX_ARTWORK_DIMENSION`], or
    /// the pixel count exceeded [`MAX_ARTWORK_PIXELS`].
    InvalidDimensions,
    /// Stride was smaller than one row of pixels.
    InvalidStride,
    /// Byte slice shorter than the declared geometry requires.
    BufferTooSmall,
    /// Artwork id was empty or longer than [`MAX_ARTWORK_ID_BYTES`].
    InvalidArtworkId,
}

impl core::fmt::Display for PaletteError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let msg = match self {
            PaletteError::InvalidDimensions => "artwork dimensions out of range",
            PaletteError::InvalidStride => "artwork stride smaller than one pixel row",
            PaletteError::BufferTooSmall => "artwork buffer shorter than declared geometry",
            PaletteError::InvalidArtworkId => "artwork id empty or too long",
        };
        f.write_str(msg)
    }
}

impl std::error::Error for PaletteError {}

/// A borrowed, validated view over decoded artwork pixels. Construct
/// with [`PixelBuffer::new`] (tightly packed) or
/// [`PixelBuffer::with_stride`] (padded rows); validation is O(1) and
/// extraction then cannot read out of bounds.
#[derive(Debug, Clone, Copy)]
pub struct PixelBuffer<'a> {
    bytes: &'a [u8],
    width: u32,
    height: u32,
    stride: usize,
    format: PixelFormat,
}

impl<'a> PixelBuffer<'a> {
    /// Tightly packed buffer: `stride = width × bytes-per-pixel`.
    pub fn new(
        bytes: &'a [u8],
        width: u32,
        height: u32,
        format: PixelFormat,
    ) -> Result<Self, PaletteError> {
        Self::check_dimensions(width, height)?;
        let stride = width as usize * format.bytes_per_pixel();
        Self::with_stride(bytes, width, height, stride, format)
    }

    /// Buffer with an explicit row stride in bytes (≥ one row).
    pub fn with_stride(
        bytes: &'a [u8],
        width: u32,
        height: u32,
        stride: usize,
        format: PixelFormat,
    ) -> Result<Self, PaletteError> {
        Self::check_dimensions(width, height)?;
        let row = width as usize * format.bytes_per_pixel();
        if stride < row {
            return Err(PaletteError::InvalidStride);
        }
        // Last row needs only `row` bytes, not a full stride.
        let needed = stride
            .checked_mul(height as usize - 1)
            .and_then(|n| n.checked_add(row))
            .ok_or(PaletteError::BufferTooSmall)?;
        if bytes.len() < needed {
            return Err(PaletteError::BufferTooSmall);
        }
        Ok(Self {
            bytes,
            width,
            height,
            stride,
            format,
        })
    }

    fn check_dimensions(width: u32, height: u32) -> Result<(), PaletteError> {
        if width == 0
            || height == 0
            || width > MAX_ARTWORK_DIMENSION
            || height > MAX_ARTWORK_DIMENSION
            || width as u64 * height as u64 > MAX_ARTWORK_PIXELS
        {
            return Err(PaletteError::InvalidDimensions);
        }
        Ok(())
    }

    /// Width in pixels.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Height in pixels.
    pub fn height(&self) -> u32 {
        self.height
    }

    fn pixel(&self, x: u32, y: u32) -> (Srgb, u8) {
        let off = y as usize * self.stride + x as usize * self.format.bytes_per_pixel();
        let p = &self.bytes[off..];
        match self.format {
            PixelFormat::Rgba8 => (Srgb::new(p[0], p[1], p[2]), p[3]),
            PixelFormat::Bgra8 => (Srgb::new(p[2], p[1], p[0]), p[3]),
            PixelFormat::Rgb8 => (Srgb::new(p[0], p[1], p[2]), 255),
        }
    }
}

/// Where a palette's colour came from, so the shell can decide how
/// hard to lean on it (e.g. lower glass-tint alpha for weak art).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PaletteSource {
    /// Real artwork with usable colour. Lean on it fully.
    Artwork,
    /// Real artwork, but grey / near-uniform / mostly transparent:
    /// dominant/ink/lamp are the artwork's, the accent is brand pink.
    WeakArtwork,
    /// No usable artwork. The palette is [`fallback_palette`], the
    /// DESIGN_SYSTEM identity, exactly.
    Fallback,
}

/// The full colour identity derived from one artwork.
///
/// Field roles (Hybrid 6 layout, Concept 2 colour):
/// - `background` — whole-app backdrop tint: dominant hue-family
///   colour, saturation-capped, driven deep. Paint the page with this (or a gradient
///   from it to `ink`); it is dark enough for `on_sheet` text but
///   `sheet` is the guaranteed text surface.
/// - `glass_tint` — the Liquid Glass tint for translucent panels
///   over artwork/background. Saturation-capped, mid-dark.
///   Tint only: no text guarantee at arbitrary alpha (see module docs).
/// - `sheet` — opaque (or ≥88% alpha) sheet surface, e.g. the
///   Continue Watching sheet: dominant hue, capped and darkened
///   until `on_sheet`/`muted_on_sheet`/`accent_text` all pass AA,
///   including at 88% alpha over white artwork (worst case).
/// - `dominant` — alpha-weighted centroid (rounded to the nearest
///   byte) of the most populous sampled histogram bin. Not
///   necessarily a literal pixel colour: bins group channels into
///   16-value ranges (4 bits/channel), so each centroid channel is
///   within 0.5 of the bin's sampled weighted mean and inside that
///   bin's 16-value range, but a flat colour reports exactly.
///   `vibrant`/`ink`/`lamp` are bin centroids in the same sense
///   before capping. `dominant` is a raw report, not a theme
///   colour: the theme hue is the area-weighted hue family, which
///   a fragmented sky wins even when no single bin of it does.
/// - `vibrant` — best swatch of the dominant area-weighted hue
///   family, saturation-capped. The colour the artwork *feels*
///   like; use for glows, selection washes, ambient falloff.
///   Not a text colour.
/// - `ink` — darkest representative artwork colour (or a deep shade
///   of dominant). Letterbox, wells, gradient floor.
/// - `lamp` — brightest representative of the dominant/second hue
///   family (never a small saturated patch), capped: the "light
///   source" colour for glows and highlights. Not text.
/// - `accent` — dominant-family accent swatch, capped. Borders,
///   icons, progress fill
///   over dark surfaces; for text use `accent_text`, for a filled
///   button use `accent_fill` + `on_accent`.
/// - `secondary` — best swatch of the second area-weighted hue
///   family (≥40° from `vibrant`, ≥8% of frame; the glow /
///   Continue-Watching accent hue, e.g. warm brown against a
///   night-blue room), capped like `accent`; equals `accent`
///   when the art has no such second hue — one-hue films stay
///   one-hue, and a small saturated patch never becomes it.
/// - `room` — the film's vibrant hue at the
///   [`ROOM_LUMINANCE_CAP`] luminance cap: the whole-app room /
///   stage-bake tone, AA-dark for every hue by construction.
///   Weak/grey art gets the plum identity hue at muted saturation
///   (never an invented saturated hue, never the old ink-blue).
/// - `accent_fill` / `on_accent` — primary-button pair, AA ≥ 4.5:1.
/// - `accent_text` — accent adjusted to pass AA on `sheet`, opaque
///   or at ≥88% alpha over any artwork.
/// - `on_sheet` / `muted_on_sheet` — primary/muted text on `sheet`
///   under the same conditions, AA ≥ 4.5:1 (primary derived with
///   extra headroom so the hierarchy survives bright underlays),
///   tinted toward the artwork rather than flat grey.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ArtworkPalette {
    /// Whole-app background tint (deep, capped dominant hue).
    pub background: Srgb,
    /// Capped translucent-glass tint (no text guarantee; see docs).
    pub glass_tint: Srgb,
    /// AA-safe sheet surface (Continue Watching sheet, panels).
    pub sheet: Srgb,
    /// Rounded alpha-weighted centroid of the most populous sampled
    /// histogram bin (see the struct docs for accuracy).
    pub dominant: Srgb,
    /// Dominant hue-family hero swatch, saturation-capped.
    pub vibrant: Srgb,
    /// Darkest representative artwork colour.
    pub ink: Srgb,
    /// Brightest dominant/second-family representative, capped.
    pub lamp: Srgb,
    /// Dominant-family accent swatch, capped (non-text uses).
    pub accent: Srgb,
    /// Second hue-family swatch (≥40° from `vibrant`, ≥8% of
    /// frame), or `accent` when there is none. Glow / CW accent
    /// hue; not text.
    pub secondary: Srgb,
    /// Vibrant room tone at [`ROOM_LUMINANCE_CAP`]: whole-app
    /// room / stage-bake colour, dark enough for text on any hue.
    pub room: Srgb,
    /// Accent as a filled-button background (AA with `on_accent`).
    pub accent_fill: Srgb,
    /// Text/icon colour on `accent_fill` (AA ≥ 4.5:1).
    pub on_accent: Srgb,
    /// Accent as text/icon on `sheet` (AA ≥ 4.5:1, opaque or
    /// ≥88% alpha over any artwork).
    pub accent_text: Srgb,
    /// Primary text on `sheet` (AA ≥ 4.5:1, same conditions).
    pub on_sheet: Srgb,
    /// Muted text on `sheet` (AA ≥ 4.5:1, same conditions).
    pub muted_on_sheet: Srgb,
    /// Provenance of this palette.
    pub source: PaletteSource,
    /// Share of sampled opaque pixels in the dominant bin, permille
    /// (0–1000). High = flat artwork; the shell may soften glass
    /// effects when this is near 1000. 0 for the fallback palette.
    pub dominant_coverage_permille: u16,
}

/// The DESIGN_SYSTEM identity palette, for missing/unusable artwork.
/// Constant, so the shell can paint first frame before any decode.
pub const fn fallback_palette() -> ArtworkPalette {
    ArtworkPalette {
        background: BG,
        glass_tint: PANEL,
        sheet: BG,
        dominant: PANEL,
        vibrant: ACCENT,
        ink: BG_DEEP,
        lamp: ACCENT_HOVER,
        accent: ACCENT,
        secondary: ACCENT,
        room: BG,
        accent_fill: ACCENT,
        on_accent: ON_ACCENT,
        accent_text: ACCENT,
        on_sheet: TEXT,
        muted_on_sheet: TEXT_MUTED,
        source: PaletteSource::Fallback,
        dominant_coverage_permille: 0,
    }
}

#[derive(Clone, Copy, Default)]
struct Bin {
    weight: u32, // alpha-weighted sample count (alpha/16 units)
    r: u32,
    g: u32,
    b: u32,
}

impl Bin {
    fn centroid(self) -> Srgb {
        // Rounded (not truncated) alpha-weighted mean: within 0.5
        // per channel of the sampled bin's true weighted mean, with
        // no systematic dark bias. Sums fit u32: weight is at most
        // MAX_PALETTE_SAMPLES × 15, channels at most 255 × weight.
        let w = self.weight.max(1);
        let round = |sum: u32| ((sum + w / 2) / w) as u8;
        Srgb::new(round(self.r), round(self.g), round(self.b))
    }
}

/// Deterministic per-axis sampling strides whose sampled grid is
/// **guaranteed** ≤ [`MAX_PALETTE_SAMPLES`] at any aspect ratio.
///
/// A single square stride does not guarantee that: rounding the
/// grid up on both axes overshoots badly on narrow/tall art
/// (38×15477 at stride 6 samples 18 060 > 16 384). Instead pick a
/// target grid (`cols × rows ≤ MAX_PALETTE_SAMPLES`, aspect-matched),
/// then derive strides from it: `step_x = ceil(width / cols)` makes
/// the actual sampled column count `ceil(width / step_x) ≤ cols`,
/// likewise rows, so the product fits the cap by construction.
fn sampling_steps(width: u32, height: u32) -> (u32, u32) {
    if width as u64 * height as u64 <= MAX_PALETTE_SAMPLES as u64 {
        return (1, 1);
    }
    let max = MAX_PALETTE_SAMPLES as u32;
    let aspect = width as f64 / height as f64;
    let mut cols = ((max as f64 * aspect).sqrt().floor() as u32).clamp(1, width);
    let mut rows = (max / cols).clamp(1, height);
    if rows == height {
        // Height is the binding constraint; spend the whole budget
        // on columns instead of leaving samples unused.
        cols = (max / rows).clamp(1, width);
        rows = (max / cols).clamp(1, height);
    }
    debug_assert!(cols as u64 * rows as u64 <= MAX_PALETTE_SAMPLES as u64);
    (width.div_ceil(cols), height.div_ceil(rows))
}

/// Extract a palette from decoded artwork pixels. Infallible: art with
/// no usable colour yields [`fallback_palette`] (check `source`).
/// Pure, deterministic, bounded (see module docs) — run it on the
/// decode worker thread, not the UI thread.
pub fn extract_palette(pixels: PixelBuffer<'_>) -> ArtworkPalette {
    let (step_x, step_y) = sampling_steps(pixels.width, pixels.height);

    // 4 bits/channel histogram with exact centroid sums, so binning
    // only groups near-identical colours; the reported colour is
    // the bin's rounded alpha-weighted centroid (see `dominant`).
    let mut bins = vec![Bin::default(); 4096];
    let mut sampled: u64 = 0;
    let mut opaque_weight: u64 = 0;
    let mut saturation_sum: f64 = 0.0;

    let mut y = 0;
    while y < pixels.height {
        let mut x = 0;
        while x < pixels.width {
            let (c, a) = pixels.pixel(x, y);
            sampled += 1;
            if a >= 16 {
                let w = (a as u32 / 16).max(1);
                let idx = (((c.r >> 4) as usize) << 8)
                    | (((c.g >> 4) as usize) << 4)
                    | (c.b >> 4) as usize;
                let bin = &mut bins[idx];
                bin.weight += w;
                bin.r += c.r as u32 * w;
                bin.g += c.g as u32 * w;
                bin.b += c.b as u32 * w;
                opaque_weight += w as u64;
                saturation_sum += c.saturation() as f64 * w as f64;
            }
            x += step_x;
        }
        y += step_y;
    }

    // No usable colour: fully/mostly transparent or a handful of
    // pixels. Fallback exactly, never a half-derived palette.
    let opaque_fraction = if sampled == 0 {
        0.0
    } else {
        opaque_weight as f64 / (sampled as f64 * 15.0)
    };
    if opaque_weight < 32 * 15 || opaque_fraction < 0.05 {
        return fallback_palette();
    }

    // Significant bins only for swatch selection: ≥0.2% of opaque
    // weight. Iteration order is bin index, ties break toward the
    // lower index — deterministic across runs and platforms.
    let significant = (opaque_weight as f64 * 0.002).max(1.0);
    let mut dominant = (0u32, Srgb::new(0, 0, 0));
    // Chromatic significant bins, for area-weighted hue families.
    let mut chromatic: Vec<(u32, Srgb)> = Vec::new();
    // Fallback vibrant (art with no hue family at/above the 1%
    // floor): saturation-weighted, split by the coverage floor
    // (see VIBRANT_MIN_COVERAGE). This path no longer decides the
    // theme when a real hue family exists — saturation² ×
    // coverage¼ is exactly how an 8% pure-red patch outranked a
    // 72% fragmented night-blue sky.
    let mut vibrant: Option<(f64, Srgb)> = None;
    let mut vibrant_fragmented: Option<(f64, Srgb)> = None;
    for bin in &bins {
        if (bin.weight as f64) < significant {
            continue;
        }
        let c = bin.centroid();
        if bin.weight > dominant.0 {
            dominant = (bin.weight, c);
        }
        if is_chromatic(c) {
            chromatic.push((bin.weight, c));
        }
        let coverage = bin.weight as f64 / opaque_weight as f64;
        let (_, s, l) = c.to_hsl();
        let lightness_fit = 1.0 - (l - 0.5).abs() * 1.2; // 1.0 at l=.5
        let score = (s * s) as f64 * coverage.powf(0.25) * lightness_fit.max(0.05) as f64;
        if vibrant_fragmented.is_none_or(|(v, _)| score > v) {
            vibrant_fragmented = Some((score, c));
        }
        if coverage >= VIBRANT_MIN_COVERAGE && vibrant.is_none_or(|(v, _)| score > v) {
            vibrant = Some((score, c));
        }
    }
    // Fragmented art (no bin ≥1%): fall back to significant bins so
    // a colour spread over many bins can still be the vibrant one.
    let vibrant = vibrant.or(vibrant_fragmented);
    let (dominant_weight, dominant) = dominant;
    let coverage_permille =
        ((dominant_weight as f64 / opaque_weight as f64) * 1000.0).round() as u16;

    // Hue sanity: the largest area-weighted hue family is the
    // film's colour, however fragmented it is across histogram
    // bins; the second family (≥8% of frame) is the accent hue.
    // Anything smaller — the red patch in a night sky — is
    // excluded from every derived colour below.
    let (primary_family, secondary_family) = hue_families(&chromatic, opaque_weight);
    let primary_family = primary_family.filter(|f| f.coverage >= VIBRANT_MIN_COVERAGE);
    let secondary_family = secondary_family
        .filter(|f| f.coverage >= SECONDARY_MIN_FAMILY_COVERAGE && f.best.saturation() >= 0.18);

    let mean_saturation = saturation_sum / opaque_weight as f64;
    // Weak = essentially no colour anywhere: grey art with a real
    // colour family/accent region is not weak, however grey its
    // average is. A sub-1% speck forms no family and the fallback
    // vibrant is the grey bin, so speckled grey stays weak.
    let family_saturation = primary_family.map_or(0.0, |f| f.best.saturation());
    let weak = mean_saturation < 0.06
        && family_saturation < 0.25
        && vibrant.is_none_or(|(_, c)| c.saturation() < 0.25);

    // Vibrant/accent come from the dominant family when one
    // exists; only family-less art uses the saturation-weighted
    // fallback. Accent is brand pink when weak or near-grey.
    let vibrant_raw = match primary_family {
        Some(f) => f.best,
        None => vibrant.map(|(_, c)| c).unwrap_or(dominant),
    };
    let accent_raw = if weak || vibrant_raw.saturation() < 0.18 {
        ACCENT
    } else {
        vibrant_raw
    };

    // Tint base for glass/background/sheet/room: the dominant
    // family's area-weighted centroid (deep night blue for a
    // night sky, not its single most populous bin and never the
    // red patch). Family-less art keeps the old blend rules;
    // blending complementary hues makes brown mud, so distant
    // hues keep the dominant hue.
    let tint_base = if weak {
        dominant
    } else if let Some(f) = primary_family {
        f.centroid
    } else if dominant.saturation() < 0.18 && vibrant_raw.saturation() >= 0.30 {
        dominant.blend(vibrant_raw, 0.75)
    } else if hue_gap_deg(dominant.to_hsl().0, vibrant_raw.to_hsl().0) <= 70.0 {
        dominant.blend(vibrant_raw, 0.40)
    } else {
        dominant
    };

    // Ink/lamp: darkest/brightest representative, restricted to
    // achromatic bins plus the dominant/second hue families when
    // families exist — a small saturated patch is neither the
    // letterbox nor the light source. Lamp scores brightness
    // first, warmth and saturation as tiebreaks (a glowing amber
    // beats flat white of the same luminance).
    let family_hues: [Option<f32>; 2] = [
        primary_family.map(|f| f.centre_hue),
        secondary_family.map(|f| f.centre_hue),
    ];
    let eligible = |c: Srgb| {
        if primary_family.is_none() || !is_chromatic(c) {
            return true;
        }
        let hue = c.to_hsl().0;
        if family_hues
            .iter()
            .flatten()
            .any(|&h| hue_gap_deg(hue, h) <= 25.0)
        {
            return true;
        }
        // A third hue may still be ink/lamp when it is a
        // deliberate region (≥12% of frame around its hue — an
        // amber practical), never when it is a small patch.
        let neighbourhood: u64 = chromatic
            .iter()
            .filter(|&&(_, o)| hue_gap_deg(o.to_hsl().0, hue) <= 22.5)
            .map(|&(w, _)| w as u64)
            .sum();
        neighbourhood as f64 / opaque_weight as f64 >= 0.12
    };
    let mut ink: Option<(f32, Srgb)> = None;
    let mut lamp: Option<(f32, Srgb)> = None;
    for bin in &bins {
        if (bin.weight as f64) < significant {
            continue;
        }
        let c = bin.centroid();
        if !eligible(c) {
            continue;
        }
        let lum = c.luminance();
        if ink.is_none_or(|(l, _)| lum < l) {
            ink = Some((lum, c));
        }
        let warmth = (c.r as f32 - c.b as f32) / 255.0;
        let lamp_score = lum + 0.08 * warmth + 0.10 * c.saturation();
        if lamp.is_none_or(|(sc, _)| lamp_score > sc) {
            lamp = Some((lamp_score, c));
        }
    }
    // Fall back to derived shade/tint when the art has no
    // genuinely dark/bright representative (e.g. one flat
    // colour). The shade derives from the tint base, never a raw
    // dominant bin that might be the excluded patch.
    let ink = match ink {
        Some((lum, c)) if lum <= 0.25 => c.capped_saturation(MAX_ACCENT_SATURATION),
        _ => tint_base
            .blend(BG_DEEP, 0.65)
            .capped_saturation(MAX_ACCENT_SATURATION),
    };
    let lamp_raw = match lamp {
        Some((_, c)) if c.luminance() >= 0.30 => c,
        // A warm second family is the light source even when it
        // is not bright in absolute terms (brown interior against
        // a night sky): shaping lifts it to lamp lightness.
        Some((_, c))
            if secondary_family.is_some_and(|f| {
                hue_gap_deg(c.to_hsl().0, f.centre_hue) <= 25.0 && c.luminance() >= 0.05
            }) =>
        {
            c
        }
        _ if weak => dominant.blend(ACCENT_HOVER, 0.55),
        _ => vibrant_raw.blend(Srgb::new(255, 255, 255), 0.45),
    };

    // --- Capped derivation (darker, less saturated, every movie) ---
    // Weak art: identity pink exactly, and plum-leaning surfaces
    // below, so grey posters still sit inside the Chez Haruo
    // identity instead of washing it out.
    let vibrant = if weak {
        ACCENT
    } else {
        vibrant_raw.shaped(MAX_ACCENT_SATURATION, 0.28, 0.55)
    };
    let accent = if accent_raw == ACCENT {
        ACCENT
    } else {
        accent_raw.shaped(MAX_ACCENT_SATURATION, 0.30, 0.58)
    };
    // Secondary: the second hue family, capped like accent.
    // Family-less art keeps the old ≥40° bin search (capped);
    // a sub-8% second hue stays one-hue (`secondary == accent`).
    let secondary = if weak {
        ACCENT
    } else if let Some(f) = secondary_family {
        f.best.shaped(MAX_ACCENT_SATURATION, 0.30, 0.58)
    } else if primary_family.is_some() {
        accent
    } else {
        let vibrant_hue = vibrant_raw.to_hsl().0;
        let mut best: Option<(f64, Srgb)> = None;
        let mut best_fragmented: Option<(f64, Srgb)> = None;
        for bin in &bins {
            if (bin.weight as f64) < significant {
                continue;
            }
            let c = bin.centroid();
            let (hue, s, l) = c.to_hsl();
            if hue_gap_deg(hue, vibrant_hue) < 40.0 {
                continue;
            }
            let coverage = bin.weight as f64 / opaque_weight as f64;
            let lightness_fit = 1.0 - (l - 0.5).abs() * 1.2;
            let score = (s * s) as f64 * coverage.powf(0.25) * lightness_fit.max(0.05) as f64;
            if best_fragmented.is_none_or(|(v, _)| score > v) {
                best_fragmented = Some((score, c));
            }
            if coverage >= VIBRANT_MIN_COVERAGE && best.is_none_or(|(v, _)| score > v) {
                best = Some((score, c));
            }
        }
        match best.or(best_fragmented) {
            // A grey "secondary" is no hue at all; stay one-hue.
            Some((_, c)) if c.saturation() >= 0.18 => c.shaped(MAX_ACCENT_SATURATION, 0.30, 0.58),
            _ => accent,
        }
    };
    let lamp = lamp_raw.shaped(MAX_ACCENT_SATURATION, 0.45, 0.72);
    // Glass tint: dominant-family hue, capped, held darker than
    // the old mid-dark so alpha glass reads as coloured shade.
    let glass_tint = tint_base.shaped(MAX_SURFACE_SATURATION, 0.12, 0.24);
    let glass_tint = if weak {
        glass_tint
            .blend(PANEL, 0.5)
            .capped_saturation(MAX_SURFACE_SATURATION)
    } else {
        glass_tint
    };
    let glass_tint = cap_surface_luminance(glass_tint, 0.08);
    // Background: whole-app tint — same family, deeper than glass.
    let background = tint_base.shaped(MAX_SURFACE_SATURATION, 0.05, 0.11);
    let background = if weak {
        background
            .blend(BG, 0.5)
            .capped_saturation(MAX_SURFACE_SATURATION)
    } else {
        background
    };
    let background = cap_surface_luminance(background, 0.03);
    // Room: dominant-family hue at the luminance cap, saturation
    // scaled by the family's mean saturation but hard-capped
    // (was up to 0.88). Weak art rooms in muted plum identity.
    let room = if weak {
        luminance_capped_tone(BG.to_hsl().0, 0.32, ROOM_LUMINANCE_CAP)
    } else {
        let strength = primary_family.map_or_else(|| tint_base.saturation(), |f| f.mean_saturation);
        let saturation = (0.16 + 0.40 * strength).clamp(0.16, MAX_ROOM_SATURATION);
        luminance_capped_tone(tint_base.to_hsl().0, saturation, ROOM_LUMINANCE_CAP)
            .capped_saturation(MAX_ROOM_SATURATION)
    };

    // --- AA-safe derivation (hue kept, lightness moved to comply) ---
    // Sheet starts as a capped dark version of the art and darkens
    // until cream text passes with headroom both opaque and at the
    // minimum glass alpha over white artwork; terminates at black.
    // The second condition is the F6 fix: deriving text against the
    // opaque sheet alone left muted/accent text below AA once the
    // sheet went translucent over bright art.
    let white = Srgb::new(255, 255, 255);
    let worst_sheet = |s: Srgb| s.composite_over(white, SHEET_MIN_ALPHA_PERMILLE);
    let mut sheet = tint_base.shaped(MAX_SURFACE_SATURATION, 0.06, 0.14);
    if weak {
        sheet = sheet
            .blend(BG, 0.4)
            .capped_saturation(MAX_SURFACE_SATURATION);
    }
    while sheet.contrast_ratio(TEXT) < AA_CONTRAST + 2.0
        || worst_sheet(sheet).contrast_ratio(TEXT) < AA_CONTRAST + 0.5
    {
        let next = sheet.blend(Srgb::new(0, 0, 0), 0.18);
        if next == sheet {
            break;
        }
        sheet = next;
    }
    // All sheet text is derived against the worst-case composite
    // (88% sheet over white): any darker underlay or higher alpha
    // darkens the surface and only improves contrast for these
    // light text colours. The sheet loop above bounds the composite
    // so white itself passes with margin — lightening terminates
    // with the ratio met, not merely at white. Primary text gets
    // extra headroom so primary/muted hierarchy survives bright
    // underlays, where both would otherwise converge on AA.
    let against = worst_sheet(sheet);
    let on_sheet = lighten_until(TEXT.blend(accent, 0.10), against, AA_CONTRAST + 0.5);
    let muted_on_sheet = lighten_until(TEXT_MUTED.blend(accent, 0.18), against, AA_CONTRAST);
    let accent_text = lighten_until(accent, against, AA_CONTRAST);
    // Filled accent: lighten toward cream until dark plum text passes.
    // Terminates at white (16:1+ against ON_ACCENT).
    let mut accent_fill = accent;
    while accent_fill.contrast_ratio(ON_ACCENT) < AA_CONTRAST {
        let next = accent_fill.blend(Srgb::new(255, 255, 255), 0.16);
        if next == accent_fill {
            break;
        }
        accent_fill = next;
    }

    ArtworkPalette {
        background,
        glass_tint,
        sheet,
        dominant,
        vibrant,
        ink,
        lamp,
        accent,
        secondary,
        room,
        accent_fill,
        on_accent: ON_ACCENT,
        accent_text,
        on_sheet,
        muted_on_sheet,
        source: if weak {
            PaletteSource::WeakArtwork
        } else {
            PaletteSource::Artwork
        },
        dominant_coverage_permille: coverage_permille.min(1000),
    }
}

/// Shortest circular distance between two hues, degrees 0–180.
fn hue_gap_deg(a: f32, b: f32) -> f32 {
    let d = (a - b).abs() % 360.0;
    d.min(360.0 - d)
}

/// Genuinely chromatic (see [`CHROMATIC_MIN_SATURATION`]).
fn is_chromatic(c: Srgb) -> bool {
    let spread = c.r.max(c.g).max(c.b) - c.r.min(c.g).min(c.b);
    spread >= CHROMATIC_MIN_SPREAD && c.saturation() >= CHROMATIC_MIN_SATURATION
}

/// One area-weighted hue family: every chromatic bin within
/// 22.5° of `centre_hue`, however fragmented across bins.
#[derive(Clone, Copy)]
struct HueFamily {
    centre_hue: f32,
    /// Share of sampled opaque weight, 0.0–1.0.
    coverage: f64,
    /// Area-weighted RGB centroid of the family.
    centroid: Srgb,
    /// Best bin in the family (saturation² × coverage¼ ×
    /// lightness fit — ranking *within* a family is safe; the
    /// family itself was chosen by area).
    best: Srgb,
    /// Area-weighted mean HSL saturation of the family.
    mean_saturation: f32,
}

/// The two largest hue families in `chromatic` (weight, centroid)
/// bins, largest first. Hues are bucketed at 15° with
/// half-weight neighbour smoothing (a sky gradient straddling a
/// bucket edge still counts as one family, but a red patch at
/// 358° does not merge into the warm-brown family at 28°);
/// membership is ±22.5° of the centre hue and the second family
/// must sit ≥45° of bucket-centre hue from the first.
/// Deterministic: ties break toward the lower bucket.
fn hue_families(
    chromatic: &[(u32, Srgb)],
    opaque_weight: u64,
) -> (Option<HueFamily>, Option<HueFamily>) {
    if chromatic.is_empty() || opaque_weight == 0 {
        return (None, None);
    }
    let mut buckets = [0u64; 24];
    for &(w, c) in chromatic {
        buckets[((c.to_hsl().0 / 15.0) as usize).min(23)] += w as u64;
    }
    let smoothed = |i: usize| 2 * buckets[i] + buckets[(i + 23) % 24] + buckets[(i + 1) % 24];
    let bucket_centre = |i: usize| i as f32 * 15.0 + 7.5;
    let mut primary_bucket = 0usize;
    for i in 1..24 {
        if smoothed(i) > smoothed(primary_bucket) {
            primary_bucket = i;
        }
    }
    if smoothed(primary_bucket) == 0 {
        return (None, None);
    }
    // Family centre: area-weighted circular mean of bins near
    // the winning bucket, so a family centred on a bucket edge
    // reports its true hue, not the bucket's.
    let centre_near = |near_hue: f32| {
        let (mut sin, mut cos) = (0.0f64, 0.0f64);
        for &(w, c) in chromatic {
            let hue = c.to_hsl().0;
            if hue_gap_deg(hue, near_hue) <= 22.5 {
                let rad = (hue as f64).to_radians();
                sin += rad.sin() * w as f64;
                cos += rad.cos() * w as f64;
            }
        }
        let deg = sin.atan2(cos).to_degrees() as f32;
        if deg < 0.0 {
            deg + 360.0
        } else {
            deg
        }
    };
    let build = |centre_hue: f32, exclude: Option<f32>| -> Option<HueFamily> {
        let (mut weight, mut r, mut g, mut b, mut sat_sum) = (0u64, 0u64, 0u64, 0u64, 0f64);
        let mut best: Option<(f64, Srgb)> = None;
        for &(w, c) in chromatic {
            let (hue, s, l) = c.to_hsl();
            if hue_gap_deg(hue, centre_hue) > 22.5 {
                continue;
            }
            if exclude.is_some_and(|e| hue_gap_deg(hue, e) <= 22.5) {
                continue;
            }
            weight += w as u64;
            r += c.r as u64 * w as u64;
            g += c.g as u64 * w as u64;
            b += c.b as u64 * w as u64;
            sat_sum += s as f64 * w as f64;
            let coverage = w as f64 / opaque_weight as f64;
            let lightness_fit = (1.0 - (l - 0.5).abs() * 1.2).max(0.05);
            let score = (s * s) as f64 * coverage.powf(0.25) * lightness_fit as f64;
            if best.is_none_or(|(v, _)| score > v) {
                best = Some((score, c));
            }
        }
        let (_, best) = best?;
        let round = |sum: u64| ((sum + weight / 2) / weight.max(1)) as u8;
        Some(HueFamily {
            centre_hue,
            coverage: weight as f64 / opaque_weight as f64,
            centroid: Srgb::new(round(r), round(g), round(b)),
            best,
            mean_saturation: (sat_sum / weight.max(1) as f64) as f32,
        })
    };
    let primary_centre = centre_near(bucket_centre(primary_bucket));
    let primary = build(primary_centre, None);
    let mut secondary_bucket: Option<usize> = None;
    for i in 0..24 {
        if hue_gap_deg(bucket_centre(i), primary_centre) < 45.0 || smoothed(i) == 0 {
            continue;
        }
        if secondary_bucket.is_none_or(|b| smoothed(i) > smoothed(b)) {
            secondary_bucket = Some(i);
        }
    }
    let secondary = secondary_bucket.and_then(|i| {
        // Anchor the secondary to its strongest actual swatch.
        // A bucket midpoint can pull a small, very saturated
        // neighbour into the accent family even when the two
        // swatches are farther apart than the family radius.
        let seed = chromatic
            .iter()
            .filter(|&&(_, colour)| (colour.to_hsl().0 / 15.0) as usize == i)
            .max_by_key(|&&(weight, _)| weight)
            .map_or_else(|| bucket_centre(i), |&(_, colour)| colour.to_hsl().0);
        let centre = centre_near(seed);
        // The circular mean can drift toward the primary; a
        // "second family" under 40° away is the same hue.
        if hue_gap_deg(centre, primary_centre) < 40.0 {
            None
        } else {
            build(centre, Some(primary_centre))
        }
    });
    (primary, secondary)
}

fn cap_surface_luminance(colour: Srgb, cap: f32) -> Srgb {
    if colour.luminance() < cap {
        return colour;
    }
    let (hue, saturation, _) = colour.to_hsl();
    luminance_capped_tone(hue, saturation, cap)
}

/// The tone for `hue`/`saturation` whose relative luminance is
/// `cap`: binary-search HSL lightness (luminance is monotonic in
/// lightness at fixed hue/saturation). 24 iterations resolve far
/// below one 8-bit step; extraction runs once per artwork.
fn luminance_capped_tone(hue: f32, saturation: f32, cap: f32) -> Srgb {
    let saturation = saturation.clamp(0.0, 1.0);
    let (mut lo, mut hi) = (0.0f32, 0.65f32);
    for _ in 0..24 {
        let mid = (lo + hi) / 2.0;
        if Srgb::from_hsl(hue, saturation, mid).luminance() < cap {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    Srgb::from_hsl(hue, saturation, lo)
}

/// Lighten `c` toward white until it reaches `ratio` on `against`.
/// Terminates: the blend strictly moves unless already white, and
/// callers pass an `against` (worst-case sheet composite, bounded
/// by the sheet-darkening loop) on which white passes every ratio
/// used here.
fn lighten_until(c: Srgb, against: Srgb, ratio: f32) -> Srgb {
    let mut c = c;
    while c.contrast_ratio(against) < ratio {
        let next = c.blend(Srgb::new(255, 255, 255), 0.16);
        if next == c {
            break;
        }
        c = next;
    }
    c
}

/// Extract, or fall back: `None` (missing artwork) and invalid
/// geometry both yield [`fallback_palette`] instead of an error, for
/// call sites that would rather paint identity colour than handle a
/// failure. Use [`PixelBuffer::new`] + [`extract_palette`] directly
/// when the distinction matters (logging corrupt artwork, say).
pub fn palette_or_fallback(pixels: Option<PixelBuffer<'_>>) -> ArtworkPalette {
    match pixels {
        Some(p) => extract_palette(p),
        None => fallback_palette(),
    }
}

/// Non-cryptographic content hash (FNV-1a 64) for cache keys. Hash the
/// *encoded* artwork bytes when you have them (smaller than decoded
/// pixels, and available before decode, so a cache hit can skip the
/// decode-for-palette entirely). A collision costs a wrong tint for
/// one artwork, never correctness or security — the key also carries
/// the artwork id and byte length. Never use this for integrity.
pub fn artwork_content_hash(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Cache identity for one artwork's palette: stable artwork id plus
/// content hash and length, so replaced artwork under the same id
/// (new poster for the same title) misses instead of serving stale
/// colour. Construct via [`PaletteKey::new`]; ids are bounded and
/// must be non-secret (media id, provider id, cache file name — not a
/// token-bearing URL).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PaletteKey {
    artwork_id: Box<str>,
    content_hash: u64,
    content_len: u64,
}

impl PaletteKey {
    /// Key from an artwork id and its encoded (or decoded) bytes.
    pub fn new(artwork_id: &str, artwork_bytes: &[u8]) -> Result<Self, PaletteError> {
        Self::from_parts(
            artwork_id,
            artwork_content_hash(artwork_bytes),
            artwork_bytes.len() as u64,
        )
    }

    /// Key from precomputed parts, when the caller already hashed the
    /// bytes for the image cache and should not hash twice.
    pub fn from_parts(
        artwork_id: &str,
        content_hash: u64,
        content_len: u64,
    ) -> Result<Self, PaletteError> {
        if artwork_id.is_empty() || artwork_id.len() > MAX_ARTWORK_ID_BYTES {
            return Err(PaletteError::InvalidArtworkId);
        }
        Ok(Self {
            artwork_id: artwork_id.into(),
            content_hash,
            content_len,
        })
    }

    /// The artwork id part of the key.
    pub fn artwork_id(&self) -> &str {
        &self.artwork_id
    }
}

/// Bounded in-memory LRU palette cache. Not internally synchronised:
/// own it on the decode/metadata side, or wrap in a `Mutex` — palette
/// values are `Copy`, so hand copies to the UI and never hold a lock
/// across a frame. Capacity is clamped to
/// `1..=MAX_PALETTE_CACHE_CAPACITY`; eviction is least-recently-used.
#[derive(Debug)]
pub struct PaletteCache {
    capacity: usize,
    // MRU at the back. Linear scan: capacity ≤ 512 and hits are
    // per-artwork, not per-frame, so a hash map would buy nothing.
    entries: Vec<(PaletteKey, ArtworkPalette)>,
    hits: u64,
    misses: u64,
}

impl Default for PaletteCache {
    fn default() -> Self {
        Self::new(DEFAULT_PALETTE_CACHE_CAPACITY)
    }
}

impl PaletteCache {
    /// Cache holding at most `capacity` palettes (clamped to
    /// `1..=MAX_PALETTE_CACHE_CAPACITY`).
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.clamp(1, MAX_PALETTE_CACHE_CAPACITY);
        Self {
            capacity,
            entries: Vec::with_capacity(capacity),
            hits: 0,
            misses: 0,
        }
    }

    /// Configured (clamped) capacity.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Palettes currently held.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the cache holds nothing.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Cumulative hit/miss counts, for perf evidence and tuning.
    pub fn stats(&self) -> (u64, u64) {
        (self.hits, self.misses)
    }

    /// Look up without extracting. On a hit the entry becomes
    /// most-recently-used. Check this *before* decoding artwork for
    /// palette purposes: a hit means no decode, no extraction.
    pub fn get(&mut self, key: &PaletteKey) -> Option<ArtworkPalette> {
        match self.entries.iter().position(|(k, _)| k == key) {
            Some(i) => {
                self.hits += 1;
                let entry = self.entries.remove(i);
                let palette = entry.1;
                self.entries.push(entry);
                Some(palette)
            }
            None => {
                self.misses += 1;
                None
            }
        }
    }

    /// Insert or refresh a palette, evicting least-recently-used
    /// entries past capacity. Fallback palettes are refused: caching
    /// "no artwork yet" under a real key would poison the entry when
    /// the artwork arrives. (Weak-artwork palettes are cached — they
    /// are a fact about those bytes, and the hash guards replacement.)
    pub fn insert(&mut self, key: PaletteKey, palette: ArtworkPalette) {
        if palette.source == PaletteSource::Fallback {
            return;
        }
        if let Some(i) = self.entries.iter().position(|(k, _)| k == &key) {
            self.entries.remove(i);
        }
        self.entries.push((key, palette));
        while self.entries.len() > self.capacity {
            self.entries.remove(0);
        }
    }

    /// Cache-or-extract in one call, for when pixels are already
    /// decoded (the common path: palette rides along with the poster
    /// decode on the worker thread).
    pub fn get_or_extract(&mut self, key: PaletteKey, pixels: PixelBuffer<'_>) -> ArtworkPalette {
        if let Some(p) = self.get(&key) {
            return p;
        }
        let palette = extract_palette(pixels);
        self.insert(key, palette);
        palette
    }

    /// Drop every entry (profile switch, artwork cache clear).
    /// Hit/miss counters keep running.
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Synthetic RGBA image from horizontal bands of (colour, rows).
    fn bands(width: u32, spec: &[(Srgb, u32)]) -> (Vec<u8>, u32) {
        let height: u32 = spec.iter().map(|(_, rows)| rows).sum();
        let mut bytes = Vec::with_capacity((width * height * 4) as usize);
        for (c, rows) in spec {
            for _ in 0..*rows {
                for _ in 0..width {
                    bytes.extend_from_slice(&[c.r, c.g, c.b, 255]);
                }
            }
        }
        (bytes, height)
    }

    fn palette_of(bytes: &[u8], w: u32, h: u32) -> ArtworkPalette {
        extract_palette(PixelBuffer::new(bytes, w, h, PixelFormat::Rgba8).unwrap())
    }

    fn assert_aa(p: &ArtworkPalette) {
        // Opaque sheet, plus the translucent worst case: sheet at
        // the 88% alpha floor over white (brightest possible
        // artwork) and over other bright underlays. Muted/accent
        // text derived against the opaque sheet alone failed the
        // white case (F6) — this is the regression guard.
        let unders = [
            Srgb::new(255, 255, 255),
            Srgb::new(255, 235, 0),
            Srgb::new(0, 255, 255),
            Srgb::new(255, 0, 255),
        ];
        for alpha in [SHEET_MIN_ALPHA_PERMILLE, 940, 1000] {
            for under in unders {
                let surface = p.sheet.composite_over(under, alpha);
                assert!(
                    p.on_sheet.contrast_ratio(surface) >= AA_CONTRAST + 0.5,
                    "on_sheet alpha {alpha} under {under:?}: {p:?}"
                );
                assert!(
                    p.muted_on_sheet.contrast_ratio(surface) >= AA_CONTRAST,
                    "muted_on_sheet alpha {alpha} under {under:?}: {p:?}"
                );
                assert!(
                    p.accent_text.contrast_ratio(surface) >= AA_CONTRAST,
                    "accent_text alpha {alpha} under {under:?}: {p:?}"
                );
            }
        }
        assert!(
            p.on_accent.contrast_ratio(p.accent_fill) >= AA_CONTRAST,
            "{p:?}"
        );
    }

    /// W7 saturation caps on every artwork-derived theme colour
    /// (raw `dominant` and the weak/fallback brand accent exempt).
    fn assert_caps(p: &ArtworkPalette) {
        for (name, c, cap) in [
            ("background", p.background, MAX_SURFACE_SATURATION),
            ("glass_tint", p.glass_tint, MAX_SURFACE_SATURATION),
            ("sheet", p.sheet, MAX_SURFACE_SATURATION),
            ("room", p.room, MAX_ROOM_SATURATION),
            ("vibrant", p.vibrant, MAX_ACCENT_SATURATION),
            ("accent", p.accent, MAX_ACCENT_SATURATION),
            ("secondary", p.secondary, MAX_ACCENT_SATURATION),
            ("lamp", p.lamp, MAX_ACCENT_SATURATION),
            ("ink", p.ink, MAX_ACCENT_SATURATION),
        ] {
            if p.source != PaletteSource::Artwork
                && matches!(name, "vibrant" | "accent" | "secondary")
            {
                continue; // brand-pink identity, not movie colour
            }
            assert!(
                c.saturation() <= cap + 0.01,
                "{name} saturation {} > cap {cap}: {p:?}",
                c.saturation()
            );
        }
    }

    #[test]
    fn vibrant_swatch_beats_populous_grey() {
        // 80% desaturated slate, 20% saturated teal: dominant is the
        // slate, but vibrant/accent/glass must carry the teal family,
        // saturation-capped (W7: no longer boosted past the art).
        let slate = Srgb::new(0x5A, 0x60, 0x68);
        let teal = Srgb::new(0x0E, 0x7C, 0x86);
        let (bytes, h) = bands(64, &[(slate, 80), (teal, 20)]);
        let p = palette_of(&bytes, 64, h);
        assert_eq!(p.source, PaletteSource::Artwork);
        assert_eq!(p.dominant, slate);
        assert!(
            p.vibrant.distance(teal) < p.vibrant.distance(slate),
            "{p:?}"
        );
        assert!(
            p.vibrant.saturation() <= MAX_ACCENT_SATURATION + 0.01
                && p.vibrant.saturation() < teal.saturation(),
            "capped: {:?} vs {:?}",
            p.vibrant,
            teal
        );
        assert!(p.glass_tint.saturation() > slate.saturation(), "{p:?}");
        assert!(
            p.background.saturation() > 0.25
                && p.background.saturation() <= MAX_SURFACE_SATURATION + 0.01,
            "{p:?}"
        );
        assert_caps(&p);
        assert!(p.background.luminance() < p.glass_tint.luminance(), "{p:?}");
        assert_aa(&p);
    }

    #[test]
    fn ink_and_lamp_come_from_dark_and_bright_regions() {
        let (bytes, h) = bands(
            64,
            &[
                (Srgb::new(0x12, 0x0A, 0x2E), 40), // deep violet ink
                (Srgb::new(0x7A, 0x1E, 0x3C), 40), // wine dominant-ish
                (Srgb::new(0xF5, 0xC0, 0x6B), 20), // amber lamp
            ],
        );
        let p = palette_of(&bytes, 64, h);
        assert!(p.ink.luminance() < 0.05, "{p:?}");
        assert!(p.lamp.r > p.lamp.b, "warm lamp: {p:?}");
        assert!(p.lamp.luminance() > 0.35, "{p:?}");
        assert_aa(&p);
    }

    #[test]
    fn aa_holds_across_hue_wheel_and_lightness() {
        // Property sweep: every hue at several lightnesses as a solid
        // poster must still produce AA text pairs and a capped but
        // still hue-legible glass tint.
        for hue in (0..360).step_by(15) {
            for lightness in [0.15, 0.35, 0.55, 0.75, 0.92] {
                let c = Srgb::from_hsl(hue as f32, 0.85, lightness);
                let (bytes, h) = bands(32, &[(c, 32)]);
                let p = palette_of(&bytes, 32, h);
                assert_aa(&p);
                assert!(
                    p.glass_tint.saturation() > 0.30
                        && p.glass_tint.saturation() <= MAX_SURFACE_SATURATION + 0.01,
                    "hue {hue} l {lightness}: {p:?}"
                );
                assert_caps(&p);
                assert!(p.sheet.luminance() < 0.12, "hue {hue}: {p:?}");
            }
        }
    }

    #[test]
    fn grey_art_is_weak_with_brand_accent_but_keeps_ink_lamp() {
        let (bytes, h) = bands(
            64,
            &[
                (Srgb::new(0x2A, 0x2A, 0x2A), 50),
                (Srgb::new(0x8A, 0x8A, 0x8A), 30),
                (Srgb::new(0xE8, 0xE8, 0xE8), 20),
            ],
        );
        let p = palette_of(&bytes, 64, h);
        assert_eq!(p.source, PaletteSource::WeakArtwork);
        assert_eq!(p.accent, ACCENT);
        assert!(p.ink.luminance() < p.lamp.luminance(), "{p:?}");
        assert_aa(&p);
    }

    #[test]
    fn missing_transparent_and_tiny_art_fall_back_exactly() {
        assert_eq!(palette_or_fallback(None), fallback_palette());
        let transparent = [200u8, 30, 90, 0].repeat(64 * 64);
        assert_eq!(palette_of(&transparent, 64, 64), fallback_palette());
        let tiny = [255u8, 0, 0, 255].repeat(4);
        assert_eq!(palette_of(&tiny, 2, 2), fallback_palette());
        assert_aa(&fallback_palette());
    }

    #[test]
    fn transparent_padding_does_not_tint() {
        // Half the frame is transparent magenta padding; the visible
        // art is blue. Dominant must be blue, never magenta.
        let mut bytes = Vec::new();
        for _ in 0..64 * 32 {
            bytes.extend_from_slice(&[30, 80, 200, 255]);
        }
        for _ in 0..64 * 32 {
            bytes.extend_from_slice(&[255, 0, 255, 0]);
        }
        let p = palette_of(&bytes, 64, 64);
        assert_eq!(p.dominant, Srgb::new(30, 80, 200));
    }

    #[test]
    fn formats_and_stride_agree() {
        let c = Srgb::new(0xC0, 0x39, 0x2B);
        let (rgba, h) = bands(48, &[(c, 48)]);
        let rgb: Vec<u8> = rgba.chunks(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
        let bgra: Vec<u8> = rgba
            .chunks(4)
            .flat_map(|p| [p[2], p[1], p[0], p[3]])
            .collect();
        let a = palette_of(&rgba, 48, h);
        let b = extract_palette(PixelBuffer::new(&rgb, 48, h, PixelFormat::Rgb8).unwrap());
        let d = extract_palette(PixelBuffer::new(&bgra, 48, h, PixelFormat::Bgra8).unwrap());
        assert_eq!(a, b);
        assert_eq!(a, d);
        // Padded stride: 8 junk bytes after each row.
        let mut padded = Vec::new();
        for row in rgba.chunks(48 * 4) {
            padded.extend_from_slice(row);
            padded.extend_from_slice(&[0xEE; 8]);
        }
        let e = extract_palette(
            PixelBuffer::with_stride(&padded, 48, h, 48 * 4 + 8, PixelFormat::Rgba8).unwrap(),
        );
        assert_eq!(a, e);
    }

    #[test]
    fn invalid_geometry_is_rejected_not_panicked() {
        let bytes = vec![0u8; 64];
        assert_eq!(
            PixelBuffer::new(&bytes, 0, 4, PixelFormat::Rgba8).unwrap_err(),
            PaletteError::InvalidDimensions
        );
        assert_eq!(
            PixelBuffer::new(&bytes, MAX_ARTWORK_DIMENSION + 1, 4, PixelFormat::Rgba8).unwrap_err(),
            PaletteError::InvalidDimensions
        );
        assert_eq!(
            PixelBuffer::new(&bytes, 64, 64, PixelFormat::Rgba8).unwrap_err(),
            PaletteError::BufferTooSmall
        );
        assert_eq!(
            PixelBuffer::with_stride(&bytes, 4, 4, 8, PixelFormat::Rgba8).unwrap_err(),
            PaletteError::InvalidStride
        );
    }

    #[test]
    fn extraction_is_deterministic_and_size_independent() {
        let spec = [
            (Srgb::new(0x1B, 0x2A, 0x6B), 60),
            (Srgb::new(0xE8, 0x5D, 0x04), 25),
            (Srgb::new(0xFA, 0xA3, 0x07), 15),
        ];
        let (small, hs) = bands(64, &spec);
        let (large, hl) = bands(
            1024,
            &[(spec[0].0, 960), (spec[1].0, 400), (spec[2].0, 240)],
        );
        let a = palette_of(&small, 64, hs);
        assert_eq!(a, palette_of(&small, 64, hs));
        let b = palette_of(&large, 1024, hl);
        assert_eq!(a.dominant, b.dominant);
        assert_eq!(a.vibrant, b.vibrant);
        assert_eq!(a.accent, b.accent);
    }

    #[test]
    fn secondary_is_distinct_hue_and_room_is_capped_vibrant() {
        // Teal majority + orange minority: vibrant/room stay teal,
        // secondary carries the orange glow/CW hue (the shell's old
        // private accent histogram, now single-sourced here).
        let (bytes, h) = bands(
            64,
            &[(Srgb::new(0, 150, 160), 60), (Srgb::new(240, 120, 20), 40)],
        );
        let p = palette_of(&bytes, 64, h);
        let hue_gap = |a: Srgb, b: Srgb| {
            let d = (a.to_hsl().0 - b.to_hsl().0).abs();
            d.min(360.0 - d)
        };
        assert!(hue_gap(p.secondary, p.vibrant) >= 40.0, "{p:?}");
        assert!((15.0..=45.0).contains(&p.secondary.to_hsl().0), "{p:?}");
        assert!(p.room.luminance() <= ROOM_LUMINANCE_CAP + 0.002, "{p:?}");
        assert!(
            p.room.saturation() >= 0.35 && p.room.saturation() <= MAX_ROOM_SATURATION + 0.01,
            "capped room: {p:?}"
        );
        assert_caps(&p);
        assert_aa(&p);

        // One-hue art: secondary is exactly accent, nothing invented.
        let (bytes, h) = bands(64, &[(Srgb::new(220, 30, 30), 64)]);
        let p = palette_of(&bytes, 64, h);
        assert_eq!(p.secondary, p.accent, "{p:?}");
        assert!(p.room.r > 45 && p.room.luminance() <= ROOM_LUMINANCE_CAP + 0.002);

        // White-majority art rooms by its saturated minority.
        let (bytes, h) = bands(
            64,
            &[(Srgb::new(255, 255, 255), 60), (Srgb::new(10, 30, 90), 40)],
        );
        let p = palette_of(&bytes, 64, h);
        assert!(
            p.room.b > p.room.r
                && p.room.b >= 45
                && p.room.saturation() <= MAX_ROOM_SATURATION + 0.01,
            "{p:?}"
        );

        // Grey art: weak, muted plum-identity room, brand secondary.
        let (bytes, h) = bands(64, &[(Srgb::new(80, 80, 80), 64)]);
        let p = palette_of(&bytes, 64, h);
        assert_eq!(p.source, PaletteSource::WeakArtwork);
        assert_eq!(p.secondary, ACCENT);
        assert!(p.room.saturation() <= 0.45, "muted: {p:?}");
        assert!(p.room.r > p.room.g, "plum-leaning, not ink-blue: {p:?}");
        assert!(p.room.luminance() <= ROOM_LUMINANCE_CAP + 0.002);
    }

    #[test]
    fn cache_lru_bounds_and_refuses_fallback() {
        let mut cache = PaletteCache::new(2);
        let art = |c: Srgb| {
            let (bytes, h) = bands(32, &[(c, 32)]);
            palette_of(&bytes, 32, h)
        };
        let k = |id: &str| PaletteKey::new(id, id.as_bytes()).unwrap();
        cache.insert(k("a"), art(Srgb::new(200, 40, 40)));
        cache.insert(k("b"), art(Srgb::new(40, 200, 40)));
        assert!(cache.get(&k("a")).is_some()); // a now MRU
        cache.insert(k("c"), art(Srgb::new(40, 40, 200))); // evicts b
        assert_eq!(cache.len(), 2);
        assert!(cache.get(&k("b")).is_none());
        assert!(cache.get(&k("a")).is_some());
        // Fallback never cached (would poison a later real artwork).
        cache.insert(k("d"), fallback_palette());
        assert!(cache.get(&k("d")).is_none());
        // Same id, replaced artwork bytes => different key => miss.
        let replaced = PaletteKey::new("a", b"different-bytes").unwrap();
        assert!(cache.get(&replaced).is_none());
        let (hits, misses) = cache.stats();
        assert!(hits >= 2 && misses >= 3);
        // Capacity clamps.
        assert_eq!(PaletteCache::new(0).capacity(), 1);
        assert_eq!(
            PaletteCache::new(usize::MAX).capacity(),
            MAX_PALETTE_CACHE_CAPACITY
        );
    }

    #[test]
    fn get_or_extract_caches_and_key_validation() {
        let mut cache = PaletteCache::default();
        assert_eq!(cache.capacity(), DEFAULT_PALETTE_CACHE_CAPACITY);
        let (bytes, h) = bands(32, &[(Srgb::new(0x6A, 0x0D, 0xAD), 32)]);
        let key = PaletteKey::new("tt123:poster", b"encoded-bytes").unwrap();
        let first = cache.get_or_extract(
            key.clone(),
            PixelBuffer::new(&bytes, 32, h, PixelFormat::Rgba8).unwrap(),
        );
        // Second call with different pixels still serves the cache:
        // identity is the key, not the buffer.
        let (other, ho) = bands(32, &[(Srgb::new(0, 255, 0), 32)]);
        let second = cache.get_or_extract(
            key,
            PixelBuffer::new(&other, 32, ho, PixelFormat::Rgba8).unwrap(),
        );
        assert_eq!(first, second);
        assert_eq!(
            PaletteKey::new("", b"x").unwrap_err(),
            PaletteError::InvalidArtworkId
        );
        assert!(PaletteKey::new(&"x".repeat(MAX_ARTWORK_ID_BYTES + 1), b"x").is_err());
    }

    #[test]
    fn palette_is_copy_send_sync_for_ui_handoff() {
        fn assert_traits<T: Copy + Send + Sync>() {}
        assert_traits::<ArtworkPalette>();
        assert_traits::<Srgb>();
        // Small enough to copy per tile/frame without thought.
        assert!(core::mem::size_of::<ArtworkPalette>() <= 64);
    }

    #[test]
    fn sheet_text_passes_aa_at_88_percent_over_bright_art() {
        // F6 regression, explicit: bright/yellow art makes the
        // lightest sheet, so its 88%-over-white composite is the
        // hardest surface muted/accent text must survive.
        for c in [
            Srgb::new(0xF5, 0xC0, 0x6B),
            Srgb::new(0xFF, 0xEB, 0x00),
            Srgb::new(0x0E, 0x7C, 0x86),
            Srgb::new(0xFF, 0xFF, 0xFF),
        ] {
            let (bytes, h) = bands(64, &[(c, 64)]);
            let p = palette_of(&bytes, 64, h);
            let surface = p
                .sheet
                .composite_over(Srgb::new(255, 255, 255), SHEET_MIN_ALPHA_PERMILLE);
            assert!(
                p.muted_on_sheet.contrast_ratio(surface) >= AA_CONTRAST,
                "{p:?}"
            );
            assert!(
                p.accent_text.contrast_ratio(surface) >= AA_CONTRAST,
                "{p:?}"
            );
            assert!(
                p.on_sheet.contrast_ratio(surface) >= AA_CONTRAST + 0.5,
                "{p:?}"
            );
            // Hierarchy survives the bright underlay.
            assert!(
                p.on_sheet.contrast_ratio(surface) > p.muted_on_sheet.contrast_ratio(surface),
                "{p:?}"
            );
            assert_aa(&p);
        }
        assert_aa(&fallback_palette());
    }

    #[test]
    fn boosted_saturation_never_reduces() {
        // F7 regression: cap below current saturation used to
        // desaturate down to the cap.
        let red = Srgb::new(255, 0, 0);
        assert_eq!(red.boosted_saturation(1.45, 0.92), red);
        assert_eq!(red.boosted_saturation(2.0, 0.0), red);
        // Factor ≤ 1 / NaN inputs are no-ops, never a reduction.
        let teal = Srgb::new(0x0E, 0x7C, 0x86);
        assert_eq!(teal.boosted_saturation(0.5, 0.95), teal);
        assert_eq!(teal.boosted_saturation(1.0, 0.95), teal);
        assert_eq!(teal.boosted_saturation(f32::NAN, 0.95), teal);
        assert_eq!(teal.boosted_saturation(1.6, f32::NAN), teal);
        // Property sweep: saturation never drops, for any
        // factor/cap combination, including extremes.
        for r in (0..=255).step_by(51) {
            for g in (0..=255).step_by(51) {
                for b in (0..=255).step_by(51) {
                    let c = Srgb::new(r as u8, g as u8, b as u8);
                    for factor in [0.0, 0.5, 1.0, 1.4, 10.0, f32::INFINITY, f32::NAN] {
                        for cap in [0.0, 0.3, 0.92, 1.0, f32::NAN] {
                            let boosted = c.boosted_saturation(factor, cap);
                            assert!(
                                boosted.saturation() >= c.saturation(),
                                "{c:?} factor {factor} cap {cap} -> {boosted:?}"
                            );
                        }
                    }
                }
            }
        }
        // And a genuine boost still boosts.
        assert!(teal.boosted_saturation(1.6, 0.95).saturation() > teal.saturation());
    }

    #[test]
    fn sampling_never_exceeds_max_samples() {
        // Regression: a single square stride sampled 18 060 pixels
        // from 38×15477. Per-axis strides must fit the cap at every
        // aspect ratio, including the dimension extremes.
        let sampled = |w: u32, h: u32| {
            let (sx, sy) = sampling_steps(w, h);
            assert!(sx >= 1 && sy >= 1, "{w}x{h}");
            (w.div_ceil(sx) as u64) * (h.div_ceil(sy) as u64)
        };
        for w in [1, 2, 3, 17, 38, 100, 296, 1280, 1920, 16_384] {
            for h in [1, 2, 3, 17, 100, 444, 1080, 15_477, 16_384] {
                if w as u64 * h as u64 > MAX_ARTWORK_PIXELS {
                    continue;
                }
                assert!(
                    sampled(w, h) <= MAX_PALETTE_SAMPLES as u64,
                    "{w}x{h} sampled {}",
                    sampled(w, h)
                );
            }
        }
        assert!(sampled(38, 15_477) <= MAX_PALETTE_SAMPLES as u64);
        // The cap is a budget, not a starvation diet: large art
        // still uses a healthy share of it, small art is sampled
        // exhaustively.
        assert!(sampled(1920, 1080) > (MAX_PALETTE_SAMPLES / 2) as u64);
        assert!(sampled(38, 15_477) > (MAX_PALETTE_SAMPLES / 2) as u64);
        assert_eq!(sampling_steps(128, 128), (1, 1));
        assert_eq!(sampled(100, 100), 100 * 100);
    }

    #[test]
    fn dominant_is_rounded_bin_centroid() {
        // Two colours in the same 4-bit bin (r 16..=31): dominant
        // is their rounded weighted mean, not a literal pixel and
        // not truncated toward black.
        let (bytes, h) = bands(64, &[(Srgb::new(16, 0, 0), 32), (Srgb::new(31, 0, 0), 32)]);
        let p = palette_of(&bytes, 64, h);
        assert_eq!(p.dominant, Srgb::new(24, 0, 0)); // mean 23.5 rounds up
        assert_eq!(p.dominant_coverage_permille, 1000);
        // 3:1 mix: mean 19.75 -> 20.
        let (bytes, h) = bands(64, &[(Srgb::new(16, 0, 0), 48), (Srgb::new(31, 0, 0), 16)]);
        assert_eq!(palette_of(&bytes, 64, h).dominant, Srgb::new(20, 0, 0));
        // A flat colour is still reported exactly.
        let (bytes, h) = bands(64, &[(Srgb::new(0x5A, 0x60, 0x68), 64)]);
        assert_eq!(
            palette_of(&bytes, 64, h).dominant,
            Srgb::new(0x5A, 0x60, 0x68)
        );
    }

    #[test]
    fn tiny_saturated_speck_does_not_drive_vibrant() {
        // Coverage-floor decision: <1% saturated speck on grey art
        // is ignored for vibrant/accent (brand pink, weak art);
        // a ≥1% colour region still drives the palette.
        let grey = Srgb::new(0x80, 0x80, 0x80);
        let red = Srgb::new(255, 0, 0);
        let (bytes, h) = bands(100, &[(grey, 995), (red, 5)]); // 0.5% red
        let p = palette_of(&bytes, 100, h);
        assert_eq!(p.source, PaletteSource::WeakArtwork, "{p:?}");
        assert_eq!(p.vibrant, ACCENT, "{p:?}");
        assert_eq!(p.accent, ACCENT, "{p:?}");
        assert_eq!(p.dominant, grey, "{p:?}");
        assert_aa(&p);

        let (bytes, h) = bands(100, &[(grey, 980), (red, 20)]); // 2% red
        let p = palette_of(&bytes, 100, h);
        assert_eq!(p.source, PaletteSource::Artwork, "{p:?}");
        assert!(
            p.vibrant.r > p.vibrant.g && p.vibrant.r > p.vibrant.b,
            "{p:?}"
        );
        assert_ne!(p.accent, ACCENT, "{p:?}");
        assert_aa(&p);
    }

    #[test]
    fn fragmented_art_still_gets_a_vibrant_swatch() {
        // No bin reaches the 1% floor (colour spread over 128+
        // bins): vibrant selection falls back to significant bins
        // instead of starving into weak/brand.
        let mut bytes = Vec::new();
        for i in 0..256u32 {
            let c = Srgb::new(((i % 16) * 16) as u8, ((i / 16) * 16) as u8, 128);
            for _ in 0..256 {
                bytes.extend_from_slice(&[c.r, c.g, c.b, 255]);
            }
        }
        let p = palette_of(&bytes, 256, 256);
        assert!(p.dominant_coverage_permille < 10, "{p:?}");
        assert_eq!(p.source, PaletteSource::Artwork, "{p:?}");
        assert!(
            p.vibrant.saturation() > 0.45 && p.vibrant.saturation() <= MAX_ACCENT_SATURATION + 0.01,
            "{p:?}"
        );
        assert_caps(&p);
        assert_aa(&p);
    }

    #[test]
    fn srgb_helpers() {
        let pink = ACCENT;
        assert_eq!(pink.to_hex(), "#F0B7C7");
        assert_eq!(pink.to_packed(), 0xF0B7C7);
        assert!((Srgb::new(255, 255, 255).contrast_ratio(Srgb::new(0, 0, 0)) - 21.0).abs() < 0.1);
        // Glass composite: 88% sheet over white stays AA for on_sheet.
        let p = fallback_palette();
        let composited = p.sheet.composite_over(Srgb::new(255, 255, 255), 880);
        assert!(p.on_sheet.contrast_ratio(composited) >= AA_CONTRAST);
        // Boosting grey is a no-op, boosting colour raises saturation.
        assert_eq!(
            Srgb::new(128, 128, 128).boosted_saturation(2.0, 0.9),
            Srgb::new(128, 128, 128)
        );
        let muted_teal = Srgb::new(0x4A, 0x7A, 0x80);
        assert!(muted_teal.boosted_saturation(1.6, 0.95).saturation() > muted_teal.saturation());
    }

    #[test]
    fn saltlight_night_sky_is_blue_with_warm_brown_accent() {
        // W7 regression: 72% fragmented night blue (12 shades),
        // 16% warm brown, 8% saturated red patch, 4% pale stars.
        // Pre-fix the red patch won vibrant/accent at saturation
        // 0.92 (#DD0910) and room sat at 0.88 — the app went
        // blood red. The dominant area-weighted hue (blue) must
        // drive the theme, brown must be the accent hue, and red
        // must drive nothing.
        let blues = [
            (8, 18, 48),
            (12, 28, 64),
            (16, 36, 78),
            (10, 24, 58),
            (20, 44, 92),
            (6, 14, 38),
            (14, 32, 72),
            (18, 40, 84),
            (9, 22, 54),
            (22, 48, 98),
            (11, 26, 60),
            (15, 34, 76),
        ];
        let mut spec: Vec<(Srgb, u32)> = blues
            .iter()
            .map(|&(r, g, b)| (Srgb::new(r, g, b), 6))
            .collect();
        spec.push((Srgb::new(122, 79, 45), 10));
        spec.push((Srgb::new(150, 98, 55), 6));
        spec.push((Srgb::new(214, 16, 22), 8));
        spec.push((Srgb::new(205, 214, 232), 4));
        let (bytes, h) = bands(100, &spec);
        let p = palette_of(&bytes, 100, h);
        assert_eq!(p.source, PaletteSource::Artwork);
        // Deep night blue surfaces/room/vibrant/accent.
        for c in [
            p.background,
            p.glass_tint,
            p.sheet,
            p.room,
            p.vibrant,
            p.accent,
        ] {
            assert!(
                (200.0..=245.0).contains(&c.to_hsl().0) && c.b > c.r,
                "night blue expected: {c:?} in {p:?}"
            );
        }
        assert!(p.background.luminance() < 0.02, "deep: {p:?}");
        assert!(p.room.luminance() <= ROOM_LUMINANCE_CAP + 0.002, "{p:?}");
        // Warm brown accent hue (secondary), not the red patch.
        assert!(
            (15.0..=45.0).contains(&p.secondary.to_hsl().0)
                && p.secondary.r > p.secondary.g
                && p.secondary.g > p.secondary.b,
            "warm brown secondary: {p:?}"
        );
        // No derived colour is red-hued.
        for c in [
            p.background,
            p.glass_tint,
            p.sheet,
            p.vibrant,
            p.ink,
            p.lamp,
            p.accent,
            p.secondary,
            p.room,
            p.accent_fill,
            p.accent_text,
        ] {
            let hue = c.to_hsl().0;
            assert!(
                !(hue >= 345.0 || hue <= 12.0),
                "red leaked into derived colour {c:?}: {p:?}"
            );
        }
        assert_caps(&p);
        assert_aa(&p);
    }

    #[test]
    fn small_red_patch_never_drives_theme() {
        // 85% deep blue, 10% warm brown, 5% pure red. Pre-fix
        // vibrant/accent/lamp were pure red at saturation 1.00.
        let (bytes, h) = bands(
            100,
            &[
                (Srgb::new(14, 32, 72), 85),
                (Srgb::new(130, 84, 48), 10),
                (Srgb::new(255, 0, 0), 5),
            ],
        );
        let p = palette_of(&bytes, 100, h);
        for c in [p.background, p.room, p.vibrant, p.accent] {
            assert!(
                (200.0..=245.0).contains(&c.to_hsl().0),
                "blue theme expected: {c:?} in {p:?}"
            );
        }
        assert!(
            (15.0..=45.0).contains(&p.secondary.to_hsl().0),
            "warm brown secondary: {p:?}"
        );
        assert!(
            (15.0..=45.0).contains(&p.lamp.to_hsl().0),
            "warm lamp, not red patch: {p:?}"
        );
        assert_caps(&p);
        assert_aa(&p);

        // Sub-8% second hue: stays one-hue, patch ignored even
        // as secondary.
        let (bytes, h) = bands(
            100,
            &[(Srgb::new(14, 32, 72), 95), (Srgb::new(255, 0, 0), 5)],
        );
        let p = palette_of(&bytes, 100, h);
        assert_eq!(p.secondary, p.accent, "{p:?}");
        assert!((200.0..=245.0).contains(&p.vibrant.to_hsl().0), "{p:?}");
        assert_caps(&p);
        assert_aa(&p);
    }

    #[test]
    fn saturation_capped_and_darker_for_saturated_art() {
        // A fully saturated poster of any hue: caps hold, the
        // background is deep, AA still passes. (Pre-W7 these
        // surfaces ran at saturation 0.90–0.95.)
        for hue in (0..360).step_by(30) {
            let c = Srgb::from_hsl(hue as f32, 1.0, 0.5);
            let (bytes, h) = bands(64, &[(c, 64)]);
            let p = palette_of(&bytes, 64, h);
            assert_caps(&p);
            assert!(p.background.luminance() < 0.03, "hue {hue}: {p:?}");
            assert!(p.glass_tint.luminance() < 0.08, "hue {hue}: {p:?}");
            assert_aa(&p);
        }
        // capped_saturation only reduces, preserves hue.
        let red = Srgb::new(255, 0, 0);
        let capped = red.capped_saturation(MAX_ACCENT_SATURATION);
        assert!(
            capped.saturation() <= MAX_ACCENT_SATURATION + 0.01,
            "{capped:?}"
        );
        assert!(hue_gap_deg(capped.to_hsl().0, 0.0) < 1.0, "{capped:?}");
        assert_eq!(red.capped_saturation(f32::NAN), red);
        let muted = Srgb::new(0x4A, 0x7A, 0x80);
        assert_eq!(muted.capped_saturation(0.9), muted);
    }
}

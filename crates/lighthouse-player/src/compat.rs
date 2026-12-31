//! Codec/HDR compatibility classification (SPI-04, SPI-06, SPI-25).
//!
//! Given what a stream *is* (probed from mpv properties, not
//! guessed from its name — name parsing alone never filters) and
//! what the machine/display can do, classify as playable, playable
//! with an honest warning, or blocked, each with a plain-language
//! reason for badges/UI. Desktop libmpv software-decodes and
//! tone-maps a lot, so `Blocked` is rare and reserved for things
//! that genuinely cannot produce correct picture/sound here:
//! encrypted content and empty streams. Dolby Vision without a
//! compatible base layer warns loudly rather than showing a
//! green/purple picture in silence.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdrKind {
    Sdr,
    Hdr10,
    Hdr10Plus,
    Hlg,
    /// Dolby Vision with profile number (5, 7, 8, …).
    DolbyVision {
        profile: u8,
    },
}

impl HdrKind {
    pub fn badge(self) -> Option<&'static str> {
        match self {
            Self::Sdr => None,
            Self::Hdr10 => Some("HDR10"),
            Self::Hdr10Plus => Some("HDR10+"),
            Self::Hlg => Some("HLG"),
            Self::DolbyVision { .. } => Some("Dolby Vision"),
        }
    }

    /// Honest badge data for what will actually be *shown*, not
    /// just what the stream contains. A plain "Dolby Vision" /
    /// "HDR10" label on an SDR display (tone-mapped), a DV base
    /// layer, or Profile 5 (colours may be wrong) overclaims;
    /// `label` names the conversion and `degraded` lets the UI
    /// tone it as a warning instead of a feature. `None` for SDR:
    /// no badge, nothing to claim. Unknown HDR (`MediaProbe::hdr`
    /// is `None`) likewise gets no badge — see
    /// [`MediaProbe::hdr_badge`].
    pub fn honest_badge(self, caps: &DisplayCaps) -> Option<HdrBadge> {
        let badge = |label, detail, degraded| {
            Some(HdrBadge {
                label,
                detail,
                degraded,
            })
        };
        match self {
            Self::Sdr => None,
            Self::Hdr10 if caps.hdr_display => {
                badge("HDR10", "HDR10 stream, shown in HDR.", false)
            }
            Self::Hdr10 => badge(
                "HDR10 \u{b7} tone-mapped",
                "HDR10 stream tone-mapped for this SDR display; brightness may differ from the original.",
                true,
            ),
            Self::Hdr10Plus if caps.hdr_display => badge(
                "HDR10+",
                "HDR10+ stream shown in HDR; its dynamic metadata may be ignored.",
                false,
            ),
            Self::Hdr10Plus => badge(
                "HDR10+ \u{b7} tone-mapped",
                "HDR10+ stream tone-mapped for this SDR display; brightness may differ from the original.",
                true,
            ),
            Self::Hlg if caps.hdr_display => badge("HLG", "HLG stream, shown in HDR.", false),
            Self::Hlg => badge(
                "HLG \u{b7} tone-mapped",
                "HLG stream tone-mapped for this SDR display; brightness may differ from the original.",
                true,
            ),
            Self::DolbyVision { profile: 5 } if caps.dolby_vision_display => badge(
                "Dolby Vision",
                "Dolby Vision Profile 5, shown natively.",
                false,
            ),
            Self::DolbyVision { profile: 5 } => badge(
                "Dolby Vision P5 \u{b7} colours may be wrong",
                "Dolby Vision Profile 5 has no standard HDR fallback layer; colours may look wrong on this display. An HDR10 or SDR stream will look correct.",
                true,
            ),
            Self::DolbyVision { profile: 7 } => badge(
                "Dolby Vision P7 \u{b7} base layer",
                "Dolby Vision Profile 7: the base layer plays and the enhancement layer is ignored, so it may look slightly less rich than on a DV TV.",
                true,
            ),
            Self::DolbyVision { .. } if caps.dolby_vision_display => badge(
                "Dolby Vision",
                "Dolby Vision stream, shown natively.",
                false,
            ),
            Self::DolbyVision { .. } => badge(
                "Dolby Vision \u{b7} HDR layer",
                "Dolby Vision stream shown via its compatible HDR layer on this display.",
                true,
            ),
        }
    }
}

/// Badge data from [`HdrKind::honest_badge`]: short `label` for
/// the chip, plain-language `detail` for tooltip/diagnostics,
/// and `degraded` when the shown picture materially differs
/// from the source (tone-mapped, base layer only, Profile 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HdrBadge {
    pub label: &'static str,
    pub detail: &'static str,
    pub degraded: bool,
}

/// What the stream contains, from probing (mpv `video-params`,
/// `track-list`). All fields optional: unknown is honest.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaProbe {
    pub video_codec: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub bit_depth: Option<u8>,
    pub hdr: Option<HdrKind>,
    pub audio_codecs: Vec<String>,
    pub has_video: bool,
    pub has_audio: bool,
    /// DRM/encrypted: we cannot and will not decrypt.
    pub encrypted: bool,
}

impl MediaProbe {
    /// Honest HDR badge for this probe, or `None` when HDR is
    /// SDR or simply unknown — an unprobed stream never earns
    /// an HDR/DV badge from its filename or a guess.
    pub fn hdr_badge(&self, caps: &DisplayCaps) -> Option<HdrBadge> {
        self.hdr.and_then(|hdr| hdr.honest_badge(caps))
    }
}

/// What this machine/display can do. Filled from the Windows
/// spike (E6) / mpv `hwdec-current` verification; conservative
/// defaults assume nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DisplayCaps {
    pub hdr_display: bool,
    /// Display + pipeline genuinely present Dolby Vision (not
    /// just an HDR panel). Default false: never claim native DV
    /// on an unverified pipeline.
    pub dolby_vision_display: bool,
    pub hw_hevc_10bit: bool,
    pub hw_av1: bool,
    pub hw_vp9: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Compatibility {
    Playable,
    /// Plays, but the user should know this first. Reasons are
    /// plain language, most important first.
    PlayableWithWarning(Vec<&'static str>),
    /// Cannot produce correct playback here; reason is plain
    /// language and suggests picking another stream.
    Blocked(&'static str),
}

impl Compatibility {
    pub fn is_playable(&self) -> bool {
        !matches!(self, Self::Blocked(_))
    }
}

/// Resource bound: beyond 8K, software decode is not a sane
/// fallback on consumer hardware and buffers explode (SPI-23).
pub const MAX_WIDTH: u32 = 7680;
pub const MAX_HEIGHT: u32 = 4320;

/// Normalize a probed codec name to the canonical spelling the
/// classifier matches on. mpv reports canonical names (`h264`,
/// `hevc`, `av1`), but probes assembled from track metadata also
/// carry label spellings (`H.264`, `x265`, `av01`, `dts-hd`);
/// without folding, a known codec fell into the "unusual format"
/// warning and a DTS-HD-only track missed its PCM explanation.
fn normalize_codec(raw: &str) -> String {
    let folded: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| !matches!(c, '.' | '-' | '_' | ' '))
        .collect();
    match folded.as_str() {
        "x264" => "h264".to_owned(),
        "x265" => "hevc".to_owned(),
        "av01" => "av1".to_owned(),
        "vp09" => "vp9".to_owned(),
        "dtshd" | "dtshdma" | "dtsx" => "dts".to_owned(),
        "mlp" => "truehd".to_owned(),
        _ => folded,
    }
}

pub fn classify_compatibility(probe: &MediaProbe, caps: &DisplayCaps) -> Compatibility {
    if probe.encrypted {
        return Compatibility::Blocked(
            "This stream is copy-protected and cannot be played here. \
             Try a different stream for this title.",
        );
    }
    if !probe.has_video && !probe.has_audio {
        return Compatibility::Blocked(
            "This stream contains no playable video or audio. \
             Try a different stream for this title.",
        );
    }
    // Dimensions only bound a video stream: an audio-only probe
    // carrying stale/cover-art dimensions is not ">8K video".
    if probe.has_video
        && (probe.width.unwrap_or(0) > MAX_WIDTH || probe.height.unwrap_or(0) > MAX_HEIGHT)
    {
        return Compatibility::Blocked(
            "This stream is larger than 8K, which this player does not attempt. \
             Try a 4K or lower stream.",
        );
    }

    let mut warnings: Vec<&'static str> = Vec::new();
    let codec = probe
        .video_codec
        .as_deref()
        .map(normalize_codec)
        .unwrap_or_default();
    let pixels = u64::from(probe.width.unwrap_or(0)) * u64::from(probe.height.unwrap_or(0));
    let is_4k = pixels >= 3840 * 1600;
    let ten_bit = probe.bit_depth.unwrap_or(8) >= 10;

    // HDR/codec warnings describe a picture; an audio-only
    // stream with stale video fields must not collect them.
    match if probe.has_video { probe.hdr } else { None } {
        Some(HdrKind::DolbyVision { profile: 5 }) if !caps.dolby_vision_display => warnings.push(
            "Dolby Vision Profile 5 has no standard HDR fallback layer; \
             colours may look wrong on this display. An HDR10 or SDR stream will look correct.",
        ),
        Some(HdrKind::DolbyVision { profile: 7 }) => warnings.push(
            "Dolby Vision Profile 7: the base layer will play; the enhancement \
             layer is ignored, so it may look slightly less rich than on a DV TV.",
        ),
        Some(HdrKind::DolbyVision { .. }) if !caps.dolby_vision_display => warnings.push(
            "Dolby Vision: playback uses the compatible HDR layer on this display.",
        ),
        Some(HdrKind::Hdr10Plus) if !caps.hdr_display => warnings.push(
            "HDR10+ will be tone-mapped for this SDR display; brightness may differ from the original.",
        ),
        Some(HdrKind::Hdr10 | HdrKind::Hlg) if !caps.hdr_display => warnings.push(
            "HDR will be tone-mapped for this SDR display; brightness may differ from the original.",
        ),
        _ => {}
    }

    match codec.as_str() {
        _ if !probe.has_video => {}
        "hevc" | "h265" => {
            if ten_bit && !caps.hw_hevc_10bit {
                warnings.push(if is_4k {
                    "4K 10-bit HEVC without hardware decoding: playback may stutter \
                     and use a lot of CPU."
                } else {
                    "10-bit HEVC will be software-decoded; CPU use will be higher."
                });
            }
        }
        "av1" => {
            if !caps.hw_av1 && is_4k {
                warnings.push(
                    "4K AV1 without hardware decoding is very CPU-heavy and may stutter. \
                     A lower-resolution or HEVC stream will play more smoothly.",
                );
            } else if !caps.hw_av1 && ten_bit {
                warnings.push("10-bit AV1 will be software-decoded; CPU use will be higher.");
            }
        }
        "vp9" => {
            if !caps.hw_vp9 && is_4k {
                warnings.push("4K VP9 will be software-decoded and may stutter.");
            }
        }
        "h264" | "avc" | "" => {}
        _ => warnings.push(
            "Unusual video format: playback will be attempted, but may fail. \
             Another stream is a safer choice.",
        ),
    }

    // Audio: DTS/TrueHD always list and decode to PCM (SPI-06);
    // that is information, not a warning that blocks choice. Only
    // flag when *every* audio track is one users report as silent
    // on other players, so the badge explains itself.
    let has_lossless_only = probe.has_audio
        && !probe.audio_codecs.is_empty()
        && probe
            .audio_codecs
            .iter()
            .all(|c| matches!(normalize_codec(c).as_str(), "dts" | "truehd"));
    if has_lossless_only {
        warnings.push(
            "Audio is DTS/TrueHD: it will be decoded to standard PCM sound \
             (no receiver passthrough), so it will not be silent.",
        );
    }

    if warnings.is_empty() {
        Compatibility::Playable
    } else {
        Compatibility::PlayableWithWarning(warnings)
    }
}

/// Verify hardware decoding actually engaged (SPI-05 / Workstream
/// A): compare mpv's `hwdec-current` against what was requested.
/// `auto-safe` silently resolving to software at 4K is a perf
/// cliff the UI/diagnostics should name, not hide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwdecVerdict {
    /// Hardware decode confirmed active.
    Hardware,
    /// Software decode, expected (requested or small file).
    SoftwareExpected,
    /// Software decode where hardware was expected: warn + the
    /// capped-retry path may apply.
    SoftwareUnexpected,
    /// mpv has not reported yet (or reported something
    /// unrecognised, which is never upgraded to a claim).
    Unknown,
}

impl HwdecVerdict {
    pub fn is_hardware(self) -> bool {
        matches!(self, Self::Hardware)
    }

    pub fn is_software(self) -> bool {
        matches!(self, Self::SoftwareExpected | Self::SoftwareUnexpected)
    }

    /// One-shot plain-language notice for the verdicts the user
    /// should hear about; `None` when there is nothing to warn
    /// about (hardware confirmed, expected software, unknown).
    pub fn notice(self) -> Option<&'static str> {
        match self {
            Self::SoftwareUnexpected => Some(
                "Hardware decoding did not engage for this stream, so it is \
                 software-decoding: CPU use will be higher and it may stutter.",
            ),
            _ => None,
        }
    }
}

/// `hwdec-current` values that genuinely mean a hardware decoder
/// is active (mpv API names, `-copy` variants included). Anything
/// else — an echoed `auto-safe`, a future/unknown string, garbage
/// from a hostile or broken engine — is `Unknown`, never
/// `Hardware`: claiming hardware decode we cannot name is exactly
/// the silent-fallback dishonesty SPI-05 exists to prevent.
const HWDEC_HARDWARE_APIS: &[&str] = &[
    "vaapi",
    "nvdec",
    "d3d11va",
    "dxva2",
    "videotoolbox",
    "mediacodec",
    "cuda",
    "drm",
    "vulkan",
    "mmal",
    "rkmpp",
    "v4l2m2m",
];

/// Sanitize an engine-reported `hwdec-current` value (T2-4):
/// trim, strip control characters, cap length, lowercase.
/// `None`/empty means mpv has not reported (property unavailable)
/// — distinct from `Some("no")`, which is a real report of
/// software decoding and must survive sanitization so
/// [`verify_hwdec`] can name silent software fallback.
pub fn sanitize_hwdec_current(raw: Option<&str>) -> Option<String> {
    let cleaned: String = raw?
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect::<String>()
        .trim()
        .to_ascii_lowercase();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

pub fn verify_hwdec(requested: &str, current: Option<&str>, probe: &MediaProbe) -> HwdecVerdict {
    let Some(current) = current else {
        return HwdecVerdict::Unknown;
    };
    let current = current.trim().to_ascii_lowercase();
    if current.is_empty() {
        return HwdecVerdict::Unknown;
    }
    if current != "no" {
        let api = current.strip_suffix("-copy").unwrap_or(&current);
        return if HWDEC_HARDWARE_APIS.contains(&api) {
            HwdecVerdict::Hardware
        } else {
            HwdecVerdict::Unknown
        };
    }
    // current == "no": software.
    let requested_hw = !matches!(requested.trim().to_ascii_lowercase().as_str(), "no" | "");
    let pixels = u64::from(probe.width.unwrap_or(0)) * u64::from(probe.height.unwrap_or(0));
    if requested_hw && pixels >= 2560 * 1080 {
        HwdecVerdict::SoftwareUnexpected
    } else {
        HwdecVerdict::SoftwareExpected
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(codec: &str, w: u32, h: u32, bits: u8, hdr: HdrKind) -> MediaProbe {
        MediaProbe {
            video_codec: Some(codec.to_owned()),
            width: Some(w),
            height: Some(h),
            bit_depth: Some(bits),
            hdr: Some(hdr),
            audio_codecs: vec!["aac".to_owned()],
            has_video: true,
            has_audio: true,
            encrypted: false,
        }
    }

    #[test]
    fn ordinary_streams_are_playable() {
        let caps = DisplayCaps {
            hdr_display: true,
            dolby_vision_display: false,
            hw_hevc_10bit: true,
            hw_av1: true,
            hw_vp9: true,
        };
        assert_eq!(
            classify_compatibility(&probe("h264", 1920, 1080, 8, HdrKind::Sdr), &caps),
            Compatibility::Playable
        );
        assert_eq!(
            classify_compatibility(&probe("hevc", 3840, 2160, 10, HdrKind::Hdr10), &caps),
            Compatibility::Playable
        );
    }

    #[test]
    fn dv_profiles_warn_honestly_never_silent() {
        let caps = DisplayCaps::default();
        for profile in [5u8, 7, 8] {
            let result = classify_compatibility(
                &probe("hevc", 3840, 2160, 10, HdrKind::DolbyVision { profile }),
                &caps,
            );
            match result {
                Compatibility::PlayableWithWarning(reasons) => {
                    assert!(reasons[0].contains("Dolby Vision"), "{reasons:?}");
                }
                other => panic!("profile {profile}: {other:?}"),
            }
        }
    }

    #[test]
    fn hdr_on_sdr_and_software_decode_warn() {
        let caps = DisplayCaps::default();
        let result = classify_compatibility(&probe("av1", 3840, 2160, 10, HdrKind::Hdr10), &caps);
        match result {
            Compatibility::PlayableWithWarning(reasons) => {
                assert!(reasons.iter().any(|r| r.contains("tone-mapped")));
                assert!(reasons.iter().any(|r| r.contains("AV1")));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn blocked_only_for_encrypted_empty_and_absurd() {
        let caps = DisplayCaps::default();
        let mut p = probe("hevc", 3840, 2160, 10, HdrKind::Hdr10);
        p.encrypted = true;
        assert!(matches!(
            classify_compatibility(&p, &caps),
            Compatibility::Blocked(_)
        ));
        let empty = MediaProbe::default();
        assert!(matches!(
            classify_compatibility(&empty, &caps),
            Compatibility::Blocked(_)
        ));
        let huge = probe("hevc", 15360, 8640, 10, HdrKind::Sdr);
        assert!(matches!(
            classify_compatibility(&huge, &caps),
            Compatibility::Blocked(_)
        ));
        // Unknown codec warns, does not block: mpv may play it.
        let odd = probe("vc1", 1920, 1080, 8, HdrKind::Sdr);
        assert!(classify_compatibility(&odd, &caps).is_playable());
    }

    #[test]
    fn dts_truehd_only_audio_explains_pcm() {
        let mut p = probe("h264", 1920, 1080, 8, HdrKind::Sdr);
        p.audio_codecs = vec!["truehd".to_owned()];
        match classify_compatibility(&p, &DisplayCaps::default()) {
            Compatibility::PlayableWithWarning(reasons) => {
                assert!(reasons[0].contains("PCM"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn codec_aliases_and_audio_only_probes_classify_honestly() {
        let caps = DisplayCaps {
            hdr_display: true,
            hw_hevc_10bit: true,
            hw_av1: true,
            hw_vp9: true,
            ..DisplayCaps::default()
        };
        // Label spellings of known codecs are not "unusual format".
        for codec in ["H.264", "x264", " x265 ", "H265", "av01", "VP09"] {
            assert_eq!(
                classify_compatibility(&probe(codec, 1920, 1080, 8, HdrKind::Sdr), &caps),
                Compatibility::Playable,
                "{codec}"
            );
        }
        // DTS-HD / MLP spellings still earn the PCM explanation.
        let mut p = probe("h264", 1920, 1080, 8, HdrKind::Sdr);
        p.audio_codecs = vec!["DTS-HD MA".to_owned()];
        match classify_compatibility(&p, &caps) {
            Compatibility::PlayableWithWarning(reasons) => {
                assert!(reasons[0].contains("PCM"), "{reasons:?}")
            }
            other => panic!("{other:?}"),
        }
        // Audio-only: stale video fields (codec, HDR, >8K dims)
        // must not block or warn; there is no picture to describe.
        let audio_only = MediaProbe {
            video_codec: Some("vc1".to_owned()),
            width: Some(15_360),
            height: Some(8_640),
            bit_depth: Some(10),
            hdr: Some(HdrKind::DolbyVision { profile: 5 }),
            audio_codecs: vec!["aac".to_owned()],
            has_video: false,
            has_audio: true,
            encrypted: false,
        };
        assert_eq!(
            classify_compatibility(&audio_only, &DisplayCaps::default()),
            Compatibility::Playable
        );
        // The hwdec notice is one clean sentence, no run of spaces.
        let notice = HwdecVerdict::SoftwareUnexpected.notice().unwrap();
        assert!(!notice.contains("  "), "{notice:?}");
    }

    #[test]
    fn hwdec_verification_names_silent_software() {
        let p4k = probe("hevc", 3840, 2160, 10, HdrKind::Hdr10);
        assert_eq!(
            verify_hwdec("auto-safe", Some("d3d11va"), &p4k),
            HwdecVerdict::Hardware
        );
        assert_eq!(
            verify_hwdec("auto-safe", Some("no"), &p4k),
            HwdecVerdict::SoftwareUnexpected
        );
        assert_eq!(
            verify_hwdec("no", Some("no"), &p4k),
            HwdecVerdict::SoftwareExpected
        );
        assert_eq!(verify_hwdec("auto-safe", None, &p4k), HwdecVerdict::Unknown);
    }

    #[test]
    fn hwdec_current_sanitization_keeps_no_distinct_from_unknown() {
        assert_eq!(sanitize_hwdec_current(None), None);
        assert_eq!(sanitize_hwdec_current(Some("")), None);
        assert_eq!(sanitize_hwdec_current(Some("  \u{7} ")), None);
        assert_eq!(
            sanitize_hwdec_current(Some(" D3D11VA ")).as_deref(),
            Some("d3d11va")
        );
        // "no" is a real software-decode report, not "unknown".
        assert_eq!(sanitize_hwdec_current(Some("no")).as_deref(), Some("no"));
        let long = "x".repeat(500);
        assert_eq!(sanitize_hwdec_current(Some(&long)).unwrap().len(), 64);
    }

    #[test]
    fn hwdec_unknown_strings_never_claim_hardware() {
        let p4k = probe("hevc", 3840, 2160, 10, HdrKind::Hdr10);
        for current in ["auto-safe", "auto", "yes", "d3d11va-copy", "nvdec"] {
            let expected = if current.contains("copy") || current == "nvdec" {
                HwdecVerdict::Hardware
            } else {
                HwdecVerdict::Unknown
            };
            assert_eq!(
                verify_hwdec("auto-safe", Some(current), &p4k),
                expected,
                "{current}"
            );
        }
        assert_eq!(
            verify_hwdec("auto-safe", Some("totally-made-up"), &p4k),
            HwdecVerdict::Unknown
        );
        // Small file in software is expected, not a warning.
        let p720 = probe("h264", 1280, 720, 8, HdrKind::Sdr);
        assert_eq!(
            verify_hwdec("auto-safe", Some("no"), &p720),
            HwdecVerdict::SoftwareExpected
        );
        assert!(HwdecVerdict::SoftwareUnexpected.notice().is_some());
        assert!(HwdecVerdict::Hardware.notice().is_none());
        assert!(HwdecVerdict::Unknown.notice().is_none());
    }

    #[test]
    fn hdr_badge_is_honest_about_what_is_shown() {
        let sdr_caps = DisplayCaps::default();
        let hdr_caps = DisplayCaps {
            hdr_display: true,
            ..DisplayCaps::default()
        };
        let dv_caps = DisplayCaps {
            hdr_display: true,
            dolby_vision_display: true,
            ..DisplayCaps::default()
        };
        // SDR and unknown HDR earn no badge.
        assert_eq!(HdrKind::Sdr.honest_badge(&hdr_caps), None);
        let mut unknown = probe("hevc", 3840, 2160, 10, HdrKind::Hdr10);
        unknown.hdr = None;
        assert_eq!(unknown.hdr_badge(&hdr_caps), None);
        // Native HDR claims plainly; SDR display names tone-mapping.
        let native = HdrKind::Hdr10.honest_badge(&hdr_caps).unwrap();
        assert_eq!(native.label, "HDR10");
        assert!(!native.degraded);
        let mapped = HdrKind::Hdr10.honest_badge(&sdr_caps).unwrap();
        assert!(mapped.label.contains("tone-mapped"), "{}", mapped.label);
        assert!(mapped.degraded);
        assert!(HdrKind::Hdr10Plus.honest_badge(&sdr_caps).unwrap().degraded);
        assert!(HdrKind::Hlg.honest_badge(&sdr_caps).unwrap().degraded);
        // DV never claims native without a DV pipeline.
        for profile in [5u8, 7, 8] {
            let b = HdrKind::DolbyVision { profile }
                .honest_badge(&hdr_caps)
                .unwrap();
            assert!(b.degraded, "profile {profile}: {b:?}");
            assert_ne!(b.label, "Dolby Vision", "profile {profile}");
        }
        let p5 = HdrKind::DolbyVision { profile: 5 }
            .honest_badge(&sdr_caps)
            .unwrap();
        assert!(p5.label.contains("colours may be wrong"));
        // Verified DV pipeline: P5/P8 native, P7 still base-layer.
        assert!(
            !HdrKind::DolbyVision { profile: 5 }
                .honest_badge(&dv_caps)
                .unwrap()
                .degraded
        );
        assert!(
            !HdrKind::DolbyVision { profile: 8 }
                .honest_badge(&dv_caps)
                .unwrap()
                .degraded
        );
        assert!(
            HdrKind::DolbyVision { profile: 7 }
                .honest_badge(&dv_caps)
                .unwrap()
                .degraded
        );
        // Classify agrees: no DV warning on a DV pipeline (except P7).
        let p8 = probe("hevc", 3840, 2160, 10, HdrKind::DolbyVision { profile: 8 });
        let caps = DisplayCaps {
            hw_hevc_10bit: true,
            ..dv_caps
        };
        assert_eq!(classify_compatibility(&p8, &caps), Compatibility::Playable);
    }
}

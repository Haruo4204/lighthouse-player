//! Subtitle file encoding detection (SPI-10, Workstream A).
//!
//! External subtitles arrive as bytes fetched by the app's
//! hardened client. mpv/libass needs the right `sub-codepage` or
//! Arabic (Windows-1256) and legacy European (Windows-1252) subs
//! render as mojibake. Detection is conservative and bounded:
//! BOM first, then strict UTF-8, then a legacy heuristic that
//! distinguishes Arabic-script byte ranges from Latin-1. The
//! result is a codepage *name* for mpv; decoding stays in libass.
//! Oversized files are refused before any of this (SPI-23 cap).
//! The legacy heuristic scans the whole bounded body, not a
//! head sample: an ASS file can carry >64 KiB of styles/fonts
//! before its first (cp1256) dialogue line, and a head-only
//! sample declared such files UTF-8 (team-13 audit).
//!
//! Detection is a heuristic and can be wrong on short or sparse
//! files, so two stronger signals outrank it: an explicit user
//! codepage override ([`resolve_subtitle_encoding`], the picker's
//! "Text encoding" choice) and the subtitle's declared language
//! ([`detect_subtitle_encoding_for_language`] — an `ara` legacy
//! file is cp1256, not a guess). Windows-1250/1251 are
//! manual-override only: their byte ranges overlap cp1252/1256
//! too much to auto-detect honestly.

/// Refuse subtitle files larger than this before parsing
/// (a real SRT/ASS is well under 2 MiB; 8 MiB is generous).
pub const MAX_SUBTITLE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubtitleEncoding {
    Utf8,
    Utf16Le,
    Utf16Be,
    /// BOM-detected only; never guessed from content.
    Utf32Le,
    /// BOM-detected only; never guessed from content.
    Utf32Be,
    /// Arabic legacy encoding.
    Windows1256,
    /// Western European legacy encoding.
    Windows1252,
    /// Cyrillic legacy encoding. Manual override only — never
    /// auto-detected (byte ranges overlap cp1252/cp1256).
    Windows1251,
    /// Central European legacy encoding. Manual override only.
    Windows1250,
    /// Greek legacy encoding. Language-hint/manual only.
    Windows1253,
    /// Turkish legacy encoding. Language-hint/manual only.
    Windows1254,
    /// Hebrew legacy encoding. Language-hint/manual only.
    Windows1255,
    /// Baltic legacy encoding. Language-hint/manual only.
    Windows1257,
    /// Vietnamese legacy encoding. Language-hint/manual only.
    Windows1258,
    /// Thai legacy encoding. Language-hint/manual only.
    Windows874,
    /// Japanese legacy encoding. Language-hint/manual only.
    ShiftJis,
    /// Korean legacy encoding. Language-hint/manual only.
    EucKr,
    /// Simplified-Chinese legacy encoding. Hint/manual only.
    Gb18030,
    /// Traditional-Chinese legacy encoding. Hint/manual only.
    Big5,
    /// Central European ISO encoding (addon `SubEncoding`).
    Iso8859_2,
    /// Classic Mac OS Roman (addon `SubEncoding: MacRoman`).
    MacRoman,
    /// Could not tell; let mpv/libass guess (`auto`).
    Unknown,
}

impl SubtitleEncoding {
    /// Value for mpv's `sub-codepage` option/property.
    pub fn mpv_codepage(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Utf16Le => "utf-16le",
            Self::Utf16Be => "utf-16be",
            Self::Utf32Le => "utf-32le",
            Self::Utf32Be => "utf-32be",
            Self::Windows1256 => "cp1256",
            Self::Windows1252 => "cp1252",
            Self::Windows1251 => "cp1251",
            Self::Windows1250 => "cp1250",
            Self::Windows1253 => "cp1253",
            Self::Windows1254 => "cp1254",
            Self::Windows1255 => "cp1255",
            Self::Windows1257 => "cp1257",
            Self::Windows1258 => "cp1258",
            Self::Windows874 => "cp874",
            Self::ShiftJis => "shift_jis",
            Self::EucKr => "euc-kr",
            Self::Gb18030 => "gb18030",
            Self::Big5 => "big5",
            Self::Iso8859_2 => "iso-8859-2",
            // iconv's name for MacRoman.
            Self::MacRoman => "macintosh",
            Self::Unknown => "auto",
        }
    }

    /// Parse a codepage name as a user/settings value might spell
    /// it (`cp1256`, `windows-1256`, `1256`, `utf8`, …),
    /// case-insensitively. `auto`/empty parse to
    /// [`Unknown`](Self::Unknown) (meaning: detect). Unrecognized
    /// names return `None` so a typo'd setting fails loudly
    /// instead of silently becoming a wrong codepage.
    pub fn from_codepage_name(name: &str) -> Option<Self> {
        let normalized: String = name
            .trim()
            .to_ascii_lowercase()
            .chars()
            .filter(|c| !matches!(c, '-' | '_' | ' ' | '|'))
            .collect();
        // Addon `SubEncoding` values seen live include
        // `Unknown|0`; that is "detect", not a typo.
        if normalized.starts_with("unknown") {
            return Some(Self::Unknown);
        }
        Some(match normalized.as_str() {
            "" | "auto" => Self::Unknown,
            // Pure ASCII is valid UTF-8; mpv needs no codepage.
            "utf8" | "ascii" | "usascii" => Self::Utf8,
            "utf16le" | "utf16" => Self::Utf16Le,
            "utf16be" => Self::Utf16Be,
            "utf32le" | "utf32" => Self::Utf32Le,
            "utf32be" => Self::Utf32Be,
            "cp1256" | "windows1256" | "1256" | "ms1256" => Self::Windows1256,
            "cp1252" | "windows1252" | "1252" | "ms1252" | "latin1" | "iso88591" => {
                Self::Windows1252
            }
            "cp1251" | "windows1251" | "1251" | "ms1251" => Self::Windows1251,
            "cp1250" | "windows1250" | "1250" | "ms1250" => Self::Windows1250,
            "cp1253" | "windows1253" | "1253" | "ms1253" => Self::Windows1253,
            "cp1254" | "windows1254" | "1254" | "ms1254" => Self::Windows1254,
            "cp1255" | "windows1255" | "1255" | "ms1255" => Self::Windows1255,
            "cp1257" | "windows1257" | "1257" | "ms1257" => Self::Windows1257,
            "cp1258" | "windows1258" | "1258" | "ms1258" => Self::Windows1258,
            "cp874" | "windows874" | "874" | "ms874" => Self::Windows874,
            "shiftjis" | "sjis" | "shiftjisx0213" => Self::ShiftJis,
            "euckr" => Self::EucKr,
            "gb18030" | "gbk" | "gb2312" => Self::Gb18030,
            "big5" | "big5hkscs" => Self::Big5,
            "iso88592" | "latin2" => Self::Iso8859_2,
            "macroman" | "macintosh" | "mac" => Self::MacRoman,
            _ => return None,
        })
    }

    /// `true` for the single-byte legacy codepages, where the
    /// declared language is a decisive hint.
    fn is_legacy_single_byte(self) -> bool {
        matches!(
            self,
            Self::Windows1256
                | Self::Windows1252
                | Self::Windows1251
                | Self::Windows1250
                | Self::Windows1253
                | Self::Windows1254
                | Self::Windows1255
                | Self::Windows1257
                | Self::Windows1258
                | Self::Windows874
                | Self::Iso8859_2
                | Self::MacRoman
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodingError {
    TooLarge { bytes: usize },
    Empty,
}

/// Detect the encoding of subtitle bytes. The legacy heuristic
/// scans the whole body; cost is bounded by the 8 MiB cap.
pub fn detect_subtitle_encoding(bytes: &[u8]) -> Result<SubtitleEncoding, EncodingError> {
    if bytes.is_empty() {
        return Err(EncodingError::Empty);
    }
    if bytes.len() > MAX_SUBTITLE_BYTES {
        return Err(EncodingError::TooLarge { bytes: bytes.len() });
    }
    // BOMs are unambiguous.
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return Ok(SubtitleEncoding::Utf8);
    }
    // UTF-32 BOMs first: FF FE 00 00 starts with the UTF-16LE
    // BOM and must not be misread as UTF-16.
    if bytes.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) {
        return Ok(SubtitleEncoding::Utf32Le);
    }
    if bytes.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) {
        return Ok(SubtitleEncoding::Utf32Be);
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        return Ok(SubtitleEncoding::Utf16Le);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return Ok(SubtitleEncoding::Utf16Be);
    }
    // UTF-16 without BOM: NULs concentrated on one parity in what
    // is mostly ASCII markup/timestamps.
    if bytes.len() >= 100 {
        let sample = &bytes[..bytes.len().min(4096)];
        let even_nuls = sample.iter().step_by(2).filter(|b| **b == 0).count();
        let odd_nuls = sample
            .iter()
            .skip(1)
            .step_by(2)
            .filter(|b| **b == 0)
            .count();
        let pairs = sample.len() / 2;
        if odd_nuls * 4 > pairs && even_nuls == 0 {
            return Ok(SubtitleEncoding::Utf16Le);
        }
        if even_nuls * 4 > pairs && odd_nuls == 0 {
            return Ok(SubtitleEncoding::Utf16Be);
        }
    }
    // Arabic-script UTF-16 without BOM and with dialogue dense
    // enough that ASCII markup no longer carries the NUL-parity
    // test above: Arabic-block codepoints (U+0600..=U+06FF) put
    // 0x06 in the high byte, ASCII markup puts 0x00 there, so the
    // high-byte parity is concentrated in {0x00, 0x06}. Neither
    // byte occurs in cp1256/UTF-8 subtitle text (0x06 is a
    // control, 0x00 a NUL), so this cannot steal a legacy or
    // UTF-8 Arabic file; without it such a file fell through to
    // the legacy heuristic and an `ara` hint forced cp1256 onto
    // UTF-16 bytes. The low-byte parity must not show the same
    // concentration (that would be the other endianness).
    if bytes.len() >= 40 {
        let sample = &bytes[..bytes.len().min(4096)];
        let pairs = sample.len() / 2;
        let count_parity = |skip: usize, wanted: &[u8]| {
            sample
                .iter()
                .skip(skip)
                .step_by(2)
                .filter(|b| wanted.contains(b))
                .count()
        };
        // LE: high byte is odd. BE: high byte is even.
        for (high_skip, encoding) in [
            (1, SubtitleEncoding::Utf16Le),
            (0, SubtitleEncoding::Utf16Be),
        ] {
            let arabic_high = count_parity(high_skip, &[0x06]);
            let high = arabic_high + count_parity(high_skip, &[0x00]);
            let low = count_parity(1 - high_skip, &[0x00, 0x06]);
            if arabic_high >= 8 && high * 2 > pairs && low * 4 <= pairs {
                return Ok(encoding);
            }
        }
    }
    if std::str::from_utf8(bytes).is_ok() {
        return Ok(SubtitleEncoding::Utf8);
    }
    // Legacy single-byte: distinguish Arabic (cp1256) from Latin
    // (cp1252) by byte distribution over the *whole* bounded
    // body (<=8 MiB, already refused above). A head sample
    // missed dialogue after a large ASS header and declared
    // the file UTF-8. In cp1256, Arabic letters occupy
    // 0xC1..=0xED densely; in cp1252 those bytes are accented
    // Latin, which in real words are *isolated* high bytes
    // between ASCII letters (caf\u{e9}), whereas Arabic-script
    // words are runs of high bytes. Run structure is therefore
    // part of the decision: accent-dense French must not be
    // confidently called cp1256 merely because \u{e9} (0xE9)
    // sits inside the Arabic letter range.
    let mut arabic_range = 0usize;
    let mut high = 0usize;
    let mut ascii_letters = 0usize;
    let mut high_in_runs = 0usize;
    let mut distinct_high = [false; 128];
    let mut run = 0usize;
    for &b in bytes {
        if b >= 0x80 {
            high += 1;
            distinct_high[usize::from(b - 0x80)] = true;
            if (0xC1..=0xED).contains(&b) {
                arabic_range += 1;
            }
            run += 1;
        } else {
            if run >= 2 {
                high_in_runs += run;
            }
            run = 0;
            if b.is_ascii_alphabetic() {
                ascii_letters += 1;
            }
        }
    }
    if run >= 2 {
        high_in_runs += run;
    }
    if high == 0 {
        // Pure ASCII that failed UTF-8 cannot happen; be safe.
        return Ok(SubtitleEncoding::Utf8);
    }
    // Judge by letters, not raw bytes: an SRT's ASCII timestamps,
    // indices, and markup dilute the high-byte ratio of a real
    // cp1256 file far below any raw-ratio threshold, which used
    // to misclassify sparse Arabic dialogue as cp1252. Arabic
    // legacy text has high bytes as most of its *letters*,
    // concentrated in the letter range; Latin legacy text is
    // mostly ASCII letters with sparse accents.
    let letters = ascii_letters + high;
    let high_letter_ratio = high as f64 / letters.max(1) as f64;
    let distinct = distinct_high.iter().filter(|seen| **seen).count();
    if high_letter_ratio <= 0.35 {
        Ok(SubtitleEncoding::Windows1252)
    } else if arabic_range * 2 > high && high_in_runs * 2 >= high && distinct >= 4 {
        Ok(SubtitleEncoding::Windows1256)
    } else if high_in_runs * 2 < high {
        // Dense but isolated accents inside ASCII words: Latin.
        Ok(SubtitleEncoding::Windows1252)
    } else {
        // Dense high bytes with too little structure to name a
        // codepage honestly (a lone repeated accent byte, or a
        // non-Arabic legacy script): let the language hint or
        // mpv's `auto` decide instead of guessing cp1256.
        Ok(SubtitleEncoding::Unknown)
    }
}

/// Detect encoding with the subtitle's declared language as a
/// hint. Unicode/BOM results stand as detected; only the legacy
/// single-byte decision uses the hint, where it is decisive:
/// Arabic-script languages (`ar`/`ara`, `fa`, `ur`, …) resolve
/// to cp1256 and Cyrillic-script languages to cp1251, instead of
/// leaving a sparse file to the byte heuristic.
pub fn detect_subtitle_encoding_for_language(
    bytes: &[u8],
    language: Option<&str>,
) -> Result<SubtitleEncoding, EncodingError> {
    let detected = detect_subtitle_encoding(bytes)?;
    if !detected.is_legacy_single_byte() && detected != SubtitleEncoding::Unknown {
        return Ok(detected);
    }
    let Some(tag) = language.and_then(lighthouse_core::canonical_language_tag) else {
        return Ok(detected);
    };
    let primary = tag.primary_language().to_owned();
    // Script/region decides the Chinese legacy codepage.
    let full = tag.as_str().to_ascii_lowercase();
    if matches!(full.as_str(), "zh-hant" | "zh-tw" | "zh-hk" | "zh-mo") {
        return Ok(SubtitleEncoding::Big5);
    }
    Ok(match primary.as_str() {
        // Arabic-script languages in legacy Windows codepages.
        "ar" | "fa" | "ur" | "ps" | "sd" => SubtitleEncoding::Windows1256,
        // Cyrillic-script languages.
        "ru" | "uk" | "bg" | "sr" | "mk" | "be" => SubtitleEncoding::Windows1251,
        // Central European Latin.
        "pl" | "cs" | "sk" | "sl" | "hr" | "bs" | "hu" | "ro" => SubtitleEncoding::Windows1250,
        // Western European / cp1252 Latin. Symmetric with the
        // Arabic arm: a declared Western language is decisive
        // too, so a dense-accent file the byte heuristic called
        // cp1256 (or could not name) is not left as Arabic
        // mojibake when the addon already said `eng`/`fra`/….
        "en" | "es" | "fr" | "de" | "it" | "pt" | "nl" | "sv" | "da" | "no" | "nb" | "nn"
        | "fi" | "id" | "ms" | "eu" | "gl" | "ca" | "is" | "ga" | "cy" | "af" | "sq" | "sw"
        | "tl" => SubtitleEncoding::Windows1252,
        // Scripts whose legacy codepage the byte heuristic
        // cannot name (it returned cp1256/Unknown for these):
        // the declared language is decisive, exactly as for
        // Arabic. Live OpenSubtitles-v3 `SubEncoding` values
        // confirm CP1255/CP1253/CP1254/GB18030/Big5 occur.
        "he" => SubtitleEncoding::Windows1255,
        "el" => SubtitleEncoding::Windows1253,
        "tr" => SubtitleEncoding::Windows1254,
        "th" => SubtitleEncoding::Windows874,
        "vi" => SubtitleEncoding::Windows1258,
        "lt" | "lv" | "et" => SubtitleEncoding::Windows1257,
        "ja" => SubtitleEncoding::ShiftJis,
        "ko" => SubtitleEncoding::EucKr,
        "zh" => SubtitleEncoding::Gb18030,
        _ => detected,
    })
}

/// Resolve the codepage to hand mpv: an explicit user override
/// (anything but [`Unknown`](SubtitleEncoding::Unknown)/`auto`)
/// always wins — the user looking at mojibake knows better than
/// the heuristic — otherwise detect, using the declared
/// language as a hint. Size/empty refusal applies either way:
/// an override does not make an oversized file safe to parse.
pub fn resolve_subtitle_encoding(
    override_encoding: Option<SubtitleEncoding>,
    bytes: &[u8],
    language: Option<&str>,
) -> Result<SubtitleEncoding, EncodingError> {
    if bytes.is_empty() {
        return Err(EncodingError::Empty);
    }
    if bytes.len() > MAX_SUBTITLE_BYTES {
        return Err(EncodingError::TooLarge { bytes: bytes.len() });
    }
    match override_encoding {
        Some(encoding) if encoding != SubtitleEncoding::Unknown => Ok(encoding),
        _ => detect_subtitle_encoding_for_language(bytes, language),
    }
}

/// Resolve the codepage for a fetched subtitle whose addon
/// declared `SubEncoding` (`declared`, already sanitized at
/// resolution; re-bounded here so no caller can smuggle an
/// arbitrary mpv property value through it — only the
/// [`SubtitleEncoding::from_codepage_name`] allowlist parses).
///
/// Precedence, in order:
/// 1. **The bytes themselves when they are Unicode.** BOM /
///    UTF-16 / valid UTF-8 stands regardless of the declared
///    value. This is load-bearing, not pedantry: the app's
///    production fetch (`fetch_plain`) transcodes cp1256/cp1252
///    to UTF-8 before publishing, so forwarding a declared
///    `CP1256` for that file would make libass decode UTF-8
///    bytes as cp1256 — mojibake where plain `auto` was right.
/// 2. **The declared legacy codepage** when the bytes are still
///    legacy (fetch left cp1250/cp1251/cp1255/GB18030/… byte-
///    identical). The addon knows its file; this outranks the
///    byte heuristic and the language hint, which cannot name
///    those codepages honestly.
/// 3. **Detection with the language hint** — declared missing,
///    `Unknown|0`, unparseable/junk, or a declared Unicode
///    encoding the legacy bytes contradict (a mislabelled
///    `UTF-8` must not force legacy bytes through UTF-8).
pub fn resolve_declared_subtitle_encoding(
    declared: Option<&str>,
    bytes: &[u8],
    language: Option<&str>,
) -> Result<SubtitleEncoding, EncodingError> {
    let detected = detect_subtitle_encoding(bytes)?;
    if matches!(
        detected,
        SubtitleEncoding::Utf8
            | SubtitleEncoding::Utf16Le
            | SubtitleEncoding::Utf16Be
            | SubtitleEncoding::Utf32Le
            | SubtitleEncoding::Utf32Be
    ) {
        return Ok(detected);
    }
    // Legacy/unknown bytes: a declared legacy codepage wins.
    // Bounded + allowlist-parsed; anything else is ignored,
    // never forwarded raw to `sub-codepage`.
    if let Some(name) = declared.filter(|name| name.len() <= 32) {
        if let Some(encoding) = SubtitleEncoding::from_codepage_name(name) {
            if encoding.is_legacy_single_byte()
                || matches!(
                    encoding,
                    SubtitleEncoding::ShiftJis
                        | SubtitleEncoding::EucKr
                        | SubtitleEncoding::Gb18030
                        | SubtitleEncoding::Big5
                )
            {
                return Ok(encoding);
            }
        }
    }
    detect_subtitle_encoding_for_language(bytes, language)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bom_and_utf8_detection() {
        assert_eq!(
            detect_subtitle_encoding(&[0xEF, 0xBB, 0xBF, b'1']),
            Ok(SubtitleEncoding::Utf8)
        );
        assert_eq!(
            detect_subtitle_encoding("1\n00:00:01,000 --> 00:00:02,000\nمرحبا\n".as_bytes()),
            Ok(SubtitleEncoding::Utf8)
        );
        assert_eq!(
            detect_subtitle_encoding(&[0xFF, 0xFE, b'1', 0]),
            Ok(SubtitleEncoding::Utf16Le)
        );
        assert_eq!(
            detect_subtitle_encoding(&[0xFE, 0xFF, 0, b'1']),
            Ok(SubtitleEncoding::Utf16Be)
        );
    }

    #[test]
    fn utf16_without_bom_detected_by_nul_parity() {
        let text = "1\n00:00:01,000 --> 00:00:02,000\nHello world, this is a subtitle line.\n";
        let le: Vec<u8> = text.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        assert_eq!(detect_subtitle_encoding(&le), Ok(SubtitleEncoding::Utf16Le));
        let be: Vec<u8> = text.encode_utf16().flat_map(|u| u.to_be_bytes()).collect();
        assert_eq!(detect_subtitle_encoding(&be), Ok(SubtitleEncoding::Utf16Be));
    }

    #[test]
    fn dense_arabic_utf16_without_bom_is_not_cp1256() {
        // Long Arabic monologue lines: ASCII timestamps/spaces
        // are under the >25%-of-pairs NUL-parity threshold, so
        // only the 0x06 high-byte concentration identifies
        // UTF-16. The `ara` hint must not force cp1256 onto it.
        let dialogue = "السلام عليكم ورحمة الله وبركاته كيف حالك اليوم يا صديقي العزيز ".repeat(8);
        let mut text = String::new();
        for cue in 1..=10 {
            text.push_str(&format!(
                "{cue}\n00:00:{cue:02},000 --> 00:00:{cue:02},900\n{dialogue}\n\n"
            ));
        }
        let le: Vec<u8> = text.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        assert_eq!(detect_subtitle_encoding(&le), Ok(SubtitleEncoding::Utf16Le));
        assert_eq!(
            detect_subtitle_encoding_for_language(&le, Some("ara")),
            Ok(SubtitleEncoding::Utf16Le)
        );
        let be: Vec<u8> = text.encode_utf16().flat_map(|u| u.to_be_bytes()).collect();
        assert_eq!(detect_subtitle_encoding(&be), Ok(SubtitleEncoding::Utf16Be));
        // The same dialogue as UTF-8 / cp1256 is not stolen.
        assert_eq!(
            detect_subtitle_encoding(text.as_bytes()),
            Ok(SubtitleEncoding::Utf8)
        );
        let mut cp1256 = Vec::new();
        for _ in 0..40 {
            cp1256.extend_from_slice(&[0xC7, 0xE1, 0xD3, 0xE1, 0xC7, 0xE3, b' ']);
        }
        assert_eq!(
            detect_subtitle_encoding(&cp1256),
            Ok(SubtitleEncoding::Windows1256)
        );
    }

    #[test]
    fn western_language_hint_outranks_cp1256_heuristic() {
        // Dense legacy bytes the heuristic alone calls cp1256;
        // a declared Western language resolves them as cp1252,
        // symmetric with `ara` resolving sparse bytes as cp1256.
        let mut legacy = Vec::new();
        for _ in 0..40 {
            legacy.extend_from_slice(&[0xC7, 0xE1, 0xD3, 0xE1, 0xC7, 0xE3, b' ']);
        }
        assert_eq!(
            detect_subtitle_encoding(&legacy),
            Ok(SubtitleEncoding::Windows1256)
        );
        for lang in ["eng", "fra", "deu", "spa", "por"] {
            assert_eq!(
                detect_subtitle_encoding_for_language(&legacy, Some(lang)),
                Ok(SubtitleEncoding::Windows1252),
                "{lang}"
            );
        }
        // Unnameable dense bytes + Western hint: cp1252, not auto.
        assert_eq!(
            detect_subtitle_encoding_for_language(&[0xE9; 200], Some("fra")),
            Ok(SubtitleEncoding::Windows1252)
        );
        // Unicode detection still stands over the hint.
        assert_eq!(
            detect_subtitle_encoding_for_language("café".as_bytes(), Some("fra")),
            Ok(SubtitleEncoding::Utf8)
        );
    }

    #[test]
    fn windows1256_arabic_vs_1252_latin() {
        // cp1256 bytes for Arabic letters (0xC1..=0xED range),
        // space-separated words, invalid as UTF-8.
        let mut arabic = Vec::new();
        for _ in 0..40 {
            arabic.extend_from_slice(&[0xC7, 0xE1, 0xD3, 0xE1, 0xC7, 0xE3, b' ']);
        }
        assert_eq!(
            detect_subtitle_encoding(&arabic),
            Ok(SubtitleEncoding::Windows1256)
        );
        assert_eq!(SubtitleEncoding::Windows1256.mpv_codepage(), "cp1256");

        // cp1252 French: mostly ASCII, sparse é/è accents (0xE9/0xE8).
        let mut french = b"1\n00:00:01,000 --> 00:00:02,000\n".to_vec();
        for _ in 0..20 {
            french.extend_from_slice(b"caf\xE9 tr\xE8s bien, o\xF9 est la gare? ");
        }
        assert_eq!(
            detect_subtitle_encoding(&french),
            Ok(SubtitleEncoding::Windows1252)
        );
    }

    #[test]
    fn realistic_cp1256_srt_with_timestamps_not_misread_as_1252() {
        // A real SRT shape: ASCII indices/timestamps dilute the
        // high-byte ratio; sparse Arabic dialogue must still be
        // cp1256 (the old raw-ratio heuristic said cp1252).
        let mut srt = Vec::new();
        for cue in 1..=30 {
            srt.extend_from_slice(
                format!("{cue}\n00:00:{cue:02},000 --> 00:00:{cue:02},900\n").as_bytes(),
            );
            // cp1256 Arabic words (letter-range bytes), one short line.
            srt.extend_from_slice(&[
                0xC7, 0xE1, 0xD3, 0xE1, 0xC7, 0xE3, b' ', 0xDA, 0xE1, 0xED, 0xDF, 0xE3,
            ]);
            srt.extend_from_slice(b"\n\n");
        }
        assert_eq!(
            detect_subtitle_encoding(&srt),
            Ok(SubtitleEncoding::Windows1256)
        );
        // Same shape, French cp1252 dialogue: stays cp1252.
        let mut french = Vec::new();
        for cue in 1..=30 {
            french.extend_from_slice(
                format!("{cue}\n00:00:{cue:02},000 --> 00:00:{cue:02},900\n").as_bytes(),
            );
            french.extend_from_slice(b"Bonjour, o\xF9 est la gare? Tr\xE8s bien.\n\n");
        }
        assert_eq!(
            detect_subtitle_encoding(&french),
            Ok(SubtitleEncoding::Windows1252)
        );
    }

    #[test]
    fn language_hint_and_user_override_outrank_heuristic() {
        // Sparse legacy bytes the heuristic alone calls cp1252.
        let sparse: &[u8] = b"1\n00:00:01,000 --> 00:00:02,000\nHello \xC7\xE1\xD3\xE1\xC7\xE3 world this is a line\n";
        assert_eq!(
            detect_subtitle_encoding(sparse),
            Ok(SubtitleEncoding::Windows1252)
        );
        // Declared Arabic (either spelling) resolves to cp1256.
        for lang in ["ara", "ar", "AR"] {
            assert_eq!(
                detect_subtitle_encoding_for_language(sparse, Some(lang)),
                Ok(SubtitleEncoding::Windows1256),
                "{lang}"
            );
        }
        assert_eq!(
            detect_subtitle_encoding_for_language(sparse, Some("rus")),
            Ok(SubtitleEncoding::Windows1251)
        );
        // Unicode detection is not overridden by the hint.
        assert_eq!(
            detect_subtitle_encoding_for_language("مرحبا".as_bytes(), Some("ara")),
            Ok(SubtitleEncoding::Utf8)
        );
        // Explicit user override wins over detection and hint...
        assert_eq!(
            resolve_subtitle_encoding(
                Some(SubtitleEncoding::Windows1256),
                b"plain ascii",
                Some("en")
            ),
            Ok(SubtitleEncoding::Windows1256)
        );
        // ...but auto/None detect, and caps still refuse.
        assert_eq!(
            resolve_subtitle_encoding(Some(SubtitleEncoding::Unknown), sparse, Some("ara")),
            Ok(SubtitleEncoding::Windows1256)
        );
        assert_eq!(
            resolve_subtitle_encoding(Some(SubtitleEncoding::Windows1256), &[], None),
            Err(EncodingError::Empty)
        );
    }

    #[test]
    fn codepage_names_parse_with_aliases() {
        for name in ["cp1256", "windows-1256", "Windows1256", "1256", " cp1256 "] {
            assert_eq!(
                SubtitleEncoding::from_codepage_name(name),
                Some(SubtitleEncoding::Windows1256),
                "{name}"
            );
        }
        assert_eq!(
            SubtitleEncoding::from_codepage_name("utf-8"),
            Some(SubtitleEncoding::Utf8)
        );
        assert_eq!(
            SubtitleEncoding::from_codepage_name("auto"),
            Some(SubtitleEncoding::Unknown)
        );
        assert_eq!(SubtitleEncoding::from_codepage_name("cp9999"), None);
        assert_eq!(
            SubtitleEncoding::from_codepage_name("shift-jis"),
            Some(SubtitleEncoding::ShiftJis)
        );
        // Round-trip: every mpv codepage name parses back.
        for encoding in [
            SubtitleEncoding::Utf8,
            SubtitleEncoding::Utf16Le,
            SubtitleEncoding::Utf16Be,
            SubtitleEncoding::Utf32Le,
            SubtitleEncoding::Utf32Be,
            SubtitleEncoding::Windows1256,
            SubtitleEncoding::Windows1252,
            SubtitleEncoding::Windows1251,
            SubtitleEncoding::Windows1250,
            SubtitleEncoding::Windows1253,
            SubtitleEncoding::Windows1254,
            SubtitleEncoding::Windows1255,
            SubtitleEncoding::Windows1257,
            SubtitleEncoding::Windows1258,
            SubtitleEncoding::Windows874,
            SubtitleEncoding::ShiftJis,
            SubtitleEncoding::EucKr,
            SubtitleEncoding::Gb18030,
            SubtitleEncoding::Big5,
            SubtitleEncoding::Iso8859_2,
            SubtitleEncoding::MacRoman,
            SubtitleEncoding::Unknown,
        ] {
            assert_eq!(
                SubtitleEncoding::from_codepage_name(encoding.mpv_codepage()),
                Some(encoding)
            );
        }
    }

    #[test]
    fn utf32_bom_not_misread_as_utf16() {
        assert_eq!(
            detect_subtitle_encoding(&[0xFF, 0xFE, 0x00, 0x00, b'1', 0, 0, 0]),
            Ok(SubtitleEncoding::Utf32Le)
        );
        assert_eq!(
            detect_subtitle_encoding(&[0x00, 0x00, 0xFE, 0xFF, 0, 0, 0, b'1']),
            Ok(SubtitleEncoding::Utf32Be)
        );
        assert_eq!(SubtitleEncoding::Utf32Le.mpv_codepage(), "utf-32le");
    }

    #[test]
    fn large_ass_header_does_not_hide_cp1256_dialogue() {
        // Team-13: >64 KiB of ASCII ASS header before cp1256
        // dialogue. The old 64 KiB sample saw no high bytes and
        // declared UTF-8, ignoring even an Arabic hint.
        let mut ass = b"[Script Info]\n".to_vec();
        ass.resize(70 * 1024, b';');
        ass.extend_from_slice(b"\n[Events]\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,");
        for _ in 0..40 {
            ass.extend_from_slice(&[0xC7, 0xE1, 0xD3, 0xE1, 0xC7, 0xE3, b' ']);
        }
        assert_eq!(
            detect_subtitle_encoding(&ass),
            Ok(SubtitleEncoding::Windows1256)
        );
        assert_eq!(
            detect_subtitle_encoding_for_language(&ass, Some("ara")),
            Ok(SubtitleEncoding::Windows1256)
        );
    }

    #[test]
    fn accent_dense_latin_is_not_confidently_cp1256() {
        // Isolated accents inside ASCII words, dense enough to
        // cross the old ratio threshold: Latin, not Arabic.
        let mut french = Vec::new();
        for _ in 0..60 {
            french.extend_from_slice(b"\xE9t\xE9 \xE0 la caf\xE9t\xE9ria tr\xE8s \xE9l\xE8ve ");
        }
        assert_eq!(
            detect_subtitle_encoding(&french),
            Ok(SubtitleEncoding::Windows1252)
        );
        // A lone repeated accent byte has no structure to name:
        // honest Unknown (hint/auto decides), never cp1256.
        assert_eq!(
            detect_subtitle_encoding(&[0xE9; 200]),
            Ok(SubtitleEncoding::Unknown)
        );
        assert_eq!(
            detect_subtitle_encoding_for_language(&[0xE9; 200], Some("ara")),
            Ok(SubtitleEncoding::Windows1256)
        );
    }

    #[test]
    fn language_hint_names_non_arabic_legacy_codepages() {
        // Dense legacy bytes (Hebrew cp1255 shape: 0xE0..=0xFA
        // runs) the heuristic alone cannot name correctly.
        let mut legacy = Vec::new();
        for _ in 0..40 {
            legacy.extend_from_slice(&[0xE0, 0xE1, 0xE2, 0xE3, 0xE4, b' ']);
        }
        for (lang, expected) in [
            ("heb", SubtitleEncoding::Windows1255),
            ("ell", SubtitleEncoding::Windows1253),
            ("tur", SubtitleEncoding::Windows1254),
            ("tha", SubtitleEncoding::Windows874),
            ("vie", SubtitleEncoding::Windows1258),
            ("jpn", SubtitleEncoding::ShiftJis),
            ("kor", SubtitleEncoding::EucKr),
            ("zho", SubtitleEncoding::Gb18030),
            ("zh-Hant", SubtitleEncoding::Big5),
            ("zh-Hans", SubtitleEncoding::Gb18030),
        ] {
            assert_eq!(
                detect_subtitle_encoding_for_language(&legacy, Some(lang)),
                Ok(expected),
                "{lang}"
            );
        }
        // Live addon `SubEncoding` spellings parse.
        for (name, expected) in [
            ("CP1256", SubtitleEncoding::Windows1256),
            ("CP1255", SubtitleEncoding::Windows1255),
            ("GB18030", SubtitleEncoding::Gb18030),
            ("Big5", SubtitleEncoding::Big5),
            ("ISO-8859-2", SubtitleEncoding::Iso8859_2),
            ("MacRoman", SubtitleEncoding::MacRoman),
            ("ASCII", SubtitleEncoding::Utf8),
            ("Unknown|0", SubtitleEncoding::Unknown),
        ] {
            assert_eq!(
                SubtitleEncoding::from_codepage_name(name),
                Some(expected),
                "{name}"
            );
        }
    }

    #[test]
    fn declared_encoding_forwarding_respects_transcoded_utf8() {
        // Legacy bytes the heuristic/language cannot name:
        // declared codepage is authoritative (live CP1255 etc.).
        let mut legacy = Vec::new();
        for _ in 0..40 {
            legacy.extend_from_slice(&[0xE0, 0xE1, 0xE2, 0xE3, 0xE4, b' ']);
        }
        for (declared, expected) in [
            ("CP1255", SubtitleEncoding::Windows1255),
            ("CP1250", SubtitleEncoding::Windows1250),
            ("GB18030", SubtitleEncoding::Gb18030),
            ("Big5", SubtitleEncoding::Big5),
            ("ISO-8859-2", SubtitleEncoding::Iso8859_2),
            ("MacRoman", SubtitleEncoding::MacRoman),
        ] {
            assert_eq!(
                resolve_declared_subtitle_encoding(Some(declared), &legacy, Some("eng")),
                Ok(expected),
                "{declared}"
            );
        }
        // Transcoded file: valid UTF-8 stands even though the
        // addon declared CP1256 — forwarding it would
        // double-decode. Same for a UTF-16 BOM file.
        assert_eq!(
            resolve_declared_subtitle_encoding(
                Some("CP1256"),
                "1\n00:00:01,000 --> 00:00:02,000\n\u{645}\u{631}\u{62d}\u{628}\u{627}\n"
                    .as_bytes(),
                Some("ara")
            ),
            Ok(SubtitleEncoding::Utf8)
        );
        assert_eq!(
            resolve_declared_subtitle_encoding(Some("CP1256"), &[0xFF, 0xFE, b'1', 0], Some("ara")),
            Ok(SubtitleEncoding::Utf16Le)
        );
        // Junk / Unknown / mislabelled-Unicode declarations fall
        // back to detection with the language hint, never raw.
        for declared in ["Unknown|0", "cp9999", "UTF-8", "auto", "\u{202e}CP1256;rm"] {
            assert_eq!(
                resolve_declared_subtitle_encoding(Some(declared), &legacy, Some("heb")),
                Ok(SubtitleEncoding::Windows1255),
                "{declared}"
            );
        }
        // Over-long declared values are ignored, not parsed.
        let long = format!("CP1255{}", " ".repeat(64));
        assert_eq!(
            resolve_declared_subtitle_encoding(Some(&long), &legacy, Some("ell")),
            Ok(SubtitleEncoding::Windows1253)
        );
        assert_eq!(
            resolve_declared_subtitle_encoding(None, &legacy, Some("ell")),
            Ok(SubtitleEncoding::Windows1253)
        );
        // Caps still refuse.
        assert_eq!(
            resolve_declared_subtitle_encoding(Some("CP1256"), &[], Some("ara")),
            Err(EncodingError::Empty)
        );
    }

    #[test]
    fn size_cap_and_empty_refused() {
        assert_eq!(detect_subtitle_encoding(&[]), Err(EncodingError::Empty));
        let huge = vec![b'a'; MAX_SUBTITLE_BYTES + 1];
        assert!(matches!(
            detect_subtitle_encoding(&huge),
            Err(EncodingError::TooLarge { .. })
        ));
    }
}

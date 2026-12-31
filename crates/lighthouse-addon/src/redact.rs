//! Redaction of config-token-bearing URLs and free text for error
//! strings and logs (V5).
//!
//! Configurable addons encode secrets in the URL path prefix
//! (`https://host/<config-token>/manifest.json`), and transport
//! errors (reqwest) embed the full request URL in both `Display`
//! and `Debug`. Redaction therefore lives in this crate, at error
//! construction time — not only at the service/UI boundary — so no
//! caller that logs or displays an [`crate::AddonError`] directly
//! can leak a token. The metadata service's `redact_url` /
//! `redact_text` delegate here.
//!
//! Deliberately over-masking: this is only for error display, never
//! for fetching. Origin (scheme/host/port) and protocol structure
//! (`/catalog/movie/top/search=…`) are preserved for diagnosis;
//! everything that could be a secret is collapsed to `…`.

use url::Url;

const PROTOCOL_SEGMENTS: [&str; 6] = [
    "catalog",
    "meta",
    "stream",
    "subtitles",
    "manifest.json",
    "configure",
];

/// Redact a URL for display in errors/logs: origin plus a masked
/// path, query and fragment dropped entirely, credentials dropped.
/// Everything before the first protocol segment (`catalog`/`meta`/
/// `stream`/`subtitles`/`manifest.json`/`configure`) collapses to
/// `…` (that is where config tokens live); extra-argument values
/// (`search=…`) and token-like segments are masked wherever they
/// appear. A path with no protocol segment (artwork, base URL) has
/// every segment masked except an allowlisted static-file name
/// (`logo.png`; a token filename like `mysecrettoken.png` masks),
/// since any segment there could be a short token the token-shape
/// heuristic would miss.
pub fn redact_url(raw: &str) -> String {
    let trimmed = raw.trim();
    // Protocol-relative URL (`//host/<token>/manifest.json`): parse
    // under a dummy scheme so positional masking applies, then drop
    // the scheme again.
    if let Some(rest) = trimmed.strip_prefix("//") {
        if let Ok(url) = Url::parse(&format!("https://{rest}")) {
            let redacted = redact_parsed_url(&url);
            return format!(
                "//{}",
                redacted.strip_prefix("https://").unwrap_or(&redacted)
            );
        }
    }
    match Url::parse(trimmed) {
        Ok(url) => redact_parsed_url(&url),
        Err(_) => redact_relative_path(trimmed).unwrap_or_else(|| mask_token_like_words(raw)),
    }
}

fn redact_parsed_url(url: &Url) -> String {
    if !matches!(url.scheme(), "http" | "https") {
        // Host is diagnosis, not a secret; path/query may hold tokens.
        return match url.host_str() {
            Some(host) => format!("{}://{}/…", url.scheme(), redact_host(host)),
            None => format!("{}://…", url.scheme()),
        };
    }
    let segments: Vec<&str> = url
        .path_segments()
        .map(|parts| parts.filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();
    let mut out = redact_origin(url);
    out.push_str(&redact_path_segments(&segments));
    if url.query().is_some() {
        out.push_str("?…");
    }
    out
}

/// Bare path (`catalog/<token>/top.json`, `configure/<token>`,
/// `mysecrettoken.png`) quoted without scheme/host: positional
/// masking still applies. `None` when it is not path-shaped.
fn redact_relative_path(trimmed: &str) -> Option<String> {
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    if hostname_like(trimmed) {
        return Some(redact_host(trimmed));
    }
    let (path, query) = match trimmed.split_once('?') {
        Some((path, _)) => (path, true),
        None => (trimmed, false),
    };
    let path = path.split('#').next().unwrap_or(path);
    if !path.contains('/') && !is_static_file_name(path) {
        return None;
    }
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segments.is_empty() {
        return None;
    }
    let masked = redact_path_segments(&segments);
    // redact_path_segments leads with '/'; bare input stays bare.
    let mut out = if path.starts_with('/') {
        masked
    } else {
        masked.strip_prefix('/').unwrap_or(&masked).to_owned()
    };
    if query {
        out.push_str("?…");
    }
    Some(out)
}

/// Masked path (leading `/` per segment). Positional allowlist
/// (S5): protocol shape is `/{resource}/{type}/{id}[/{extra}…]`;
/// only known resources/types/catalog-ids/extra keys survive —
/// a token at offset 1, 2, or >=3, or after `configure/` /
/// `manifest.json`, is masked whatever its shape (all-letter,
/// all-digit, dotted, short). Over-masking a custom type/id costs
/// diagnosis detail only.
fn redact_path_segments(segments: &[&str]) -> String {
    let mut out = String::new();
    match segments.iter().position(|s| PROTOCOL_SEGMENTS.contains(s)) {
        Some(first) => {
            if first > 0 {
                out.push_str("/…");
            }
            let resource = segments[first];
            for (offset, segment) in segments[first..].iter().enumerate() {
                out.push('/');
                out.push_str(&redact_protocol_segment(resource, offset, segment));
            }
        }
        None => {
            let mut mask_next = false;
            for segment in segments {
                out.push('/');
                if mask_next {
                    out.push('…');
                    mask_next = false;
                } else if is_secret_label(segment) {
                    out.push_str(&redact_segment(segment));
                    mask_next = true;
                } else if is_allowlisted_static_file_name(segment) {
                    out.push_str(segment);
                } else {
                    // Any other segment of a non-protocol path may be
                    // a config token (short ones included); mask it.
                    out.push('…');
                }
            }
        }
    }
    out
}

fn masked_segment(segment: &str) -> String {
    if segment.ends_with(".json") {
        "….json".to_owned()
    } else {
        "…".to_owned()
    }
}

fn redact_protocol_segment(resource: &str, offset: usize, segment: &str) -> String {
    const TYPES: [&str; 8] = [
        "movie", "series", "tv", "channel", "other", "anime", "radio", "podcast",
    ];
    const CATALOG_IDS: [&str; 10] = [
        "top",
        "search",
        "new",
        "popular",
        "featured",
        "trending",
        "latest",
        "recommended",
        "all",
        "home",
    ];
    const EXTRA_KEYS: [&str; 10] = [
        "search", "genre", "skip", "sort", "order", "filter", "year", "country", "language", "type",
    ];
    match offset {
        0 => segment.to_owned(),
        // Nothing after configure/manifest.json is structure.
        _ if matches!(resource, "configure" | "manifest.json") => masked_segment(segment),
        1 => {
            let core = segment.strip_suffix(".json").unwrap_or(segment);
            if TYPES.contains(&core) {
                segment.to_owned()
            } else {
                masked_segment(segment)
            }
        }
        2 if !segment.contains('=') => {
            let core = segment.strip_suffix(".json").unwrap_or(segment);
            if CATALOG_IDS.contains(&core) || is_imdb_id(core) {
                segment.to_owned()
            } else {
                masked_segment(segment)
            }
        }
        // Extra arguments (`search=…&skip=…`): allowlisted keys
        // survive, every value and bare segment is masked.
        _ => segment
            .split('&')
            .map(|part| match part.split_once('=') {
                Some((key, _)) if EXTRA_KEYS.contains(&key) => format!("{key}=…"),
                _ => "…".to_owned(),
            })
            .collect::<Vec<_>>()
            .join("&"),
    }
}

/// IMDb id (`tt1234567`, optionally `:season:episode`): a public
/// content id, safe diagnosis detail.
fn is_imdb_id(core: &str) -> bool {
    let mut parts = core.split(':');
    let Some(head) = parts.next() else {
        return false;
    };
    head.len() >= 9
        && head.starts_with("tt")
        && head[2..].chars().all(|c| c.is_ascii_digit())
        && parts.all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

/// Redact every URL (and any bare token-like word) inside free text
/// — the shape reqwest/serde error strings arrive in.
pub fn redact_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        // Any scheme, any case (`HTTPS://`, `ftp://`, `ws://`): a
        // short config token in the path is only masked by the
        // position-based URL redaction, so the scan must not miss
        // URLs whose scheme is not lowercase http(s).
        let start = [find_scheme_start(rest), find_protocol_relative_start(rest)]
            .into_iter()
            .flatten()
            .min();
        let Some(start) = start else {
            out.push_str(&mask_token_like_words(rest));
            break;
        };
        out.push_str(&mask_token_like_words(&rest[..start]));
        let candidate = &rest[start..];
        let end = candidate
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '(' | ')' | '[' | ']')
            })
            .unwrap_or(candidate.len());
        let (url_part, tail) = candidate.split_at(end);
        let trimmed = url_part.trim_end_matches(['.', ';', ',']);
        out.push_str(&redact_url(trimmed));
        out.push_str(&url_part[trimmed.len()..]);
        rest = tail;
    }
    out
}

/// Byte index where a `scheme://` URL starts in `text`, if any.
/// Scheme: ASCII alpha then alphanumerics/`+`/`-`/`.`, per RFC 3986.
fn find_scheme_start(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut search_from = 0;
    while let Some(rel) = text[search_from..].find("://") {
        let sep = search_from + rel;
        let mut start = sep;
        while start > 0 {
            let b = bytes[start - 1];
            if b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.') {
                start -= 1;
            } else {
                break;
            }
        }
        if start < sep && bytes[start].is_ascii_alphabetic() {
            return Some(start);
        }
        search_from = sep + 3;
    }
    None
}

/// Byte index where a protocol-relative URL (`//host/path`)
/// starts in `text`, if any. Requires a host-like authority
/// (dotted or `localhost`, optional port) followed by `/`, so
/// prose `//` comments do not match.
fn find_protocol_relative_start(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut search_from = 0;
    while let Some(rel) = text[search_from..].find("//") {
        let start = search_from + rel;
        let boundary = start == 0
            || matches!(
                bytes[start - 1],
                b' ' | b'\t' | b'\n' | b'\r' | b'"' | b'\'' | b'(' | b'[' | b'='
            );
        if boundary {
            let authority = &text[start + 2..];
            let host_len = authority
                .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':')))
                .unwrap_or(authority.len());
            let host = &authority[..host_len];
            let host_name = host.split(':').next().unwrap_or(host);
            if (host_name.contains('.') || host_name == "localhost")
                && authority[host_len..].starts_with('/')
            {
                return Some(start);
            }
        }
        search_from = start + 2;
    }
    None
}

/// Origin for display with token-like host labels masked: a config
/// token used as a subdomain (`https://<token>.addons.example.org/…`)
/// must not survive just because it sits in the authority. IP
/// literals and ordinary labels (`addons`, `cdn`) are kept.
/// Origin (`scheme://host[:port]`) for display, token-like host
/// labels masked (S3). Use at every origin display site; raw
/// origins are for identity comparison only.
pub fn redact_origin(url: &Url) -> String {
    match url.host_str() {
        Some(host) => {
            let mut out = format!("{}://{}", url.scheme(), redact_host(host));
            if let Some(port) = url.port() {
                out.push_str(&format!(":{port}"));
            }
            out
        }
        None => url.origin().ascii_serialization(),
    }
}

/// Host for display with token-like labels masked (S3): a config
/// token used as a subdomain must not reach errors/logs/UI.
pub fn redact_host(host: &str) -> String {
    // IPv6 literal (host_str keeps brackets off; colons give it away)
    // and IPv4 literals are diagnosis, never tokens.
    if host.contains(':') || host.parse::<std::net::IpAddr>().is_ok() {
        return if host.contains(':') {
            format!("[{host}]")
        } else {
            host.to_owned()
        };
    }
    host.split('.')
        .map(|label| {
            if host_label_token_like(label) {
                "…"
            } else {
                label
            }
        })
        .collect::<Vec<_>>()
        .join(".")
}

/// Is this host label shaped like a config token used as a
/// subdomain (C4)? Shape heuristics that require mixed
/// letter+digit miss all-letter (`mysecrettokenvalue`), all-digit
/// (`1234567890123`), and short (`abc123`) token labels, so:
///
/// - any label of 11+ chars masks, whatever its charset — a long
///   legitimate label (`configuration.…`) over-masks, which costs
///   diagnosis detail only;
/// - a short label mixing letters and digits (4+ chars, credential
///   charset) masks — `abc123` is indistinguishable from a token,
///   and over-masking `oauth2`-style labels is the same trade;
/// - an all-digit label of 6+ chars masks (numeric token/PIN
///   subdomain); shorter numeric labels are ordinary structure.
///
/// Short all-letter labels (`addons`, `cdn`) cannot be told apart
/// from a short all-letter token and stay — that residual is
/// inherent to shape-based host redaction.
fn host_label_token_like(label: &str) -> bool {
    if label.len() >= 11 {
        return true;
    }
    if token_like(label) || short_token_like(label) {
        return true;
    }
    let credential_charset = label
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '~'));
    if !credential_charset {
        return false;
    }
    let has_digit = label.chars().any(|c| c.is_ascii_digit());
    let has_letter = label.chars().any(|c| c.is_ascii_alphabetic());
    (label.len() >= 4 && has_digit && has_letter) || (label.len() >= 6 && has_digit && !has_letter)
}

/// Short credential-shaped value: 8+ chars mixing letters and digits
/// in the credential charset. Used only positionally (protocol id
/// segment, host label) where a secret can hide below the long-token
/// threshold; over-masking there costs only diagnosis detail.
fn short_token_like(segment: &str) -> bool {
    let core = segment.strip_suffix(".json").unwrap_or(segment);
    core.len() >= 8
        && core
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '~'))
        && core.chars().any(|c| c.is_ascii_digit())
        && core.chars().any(|c| c.is_ascii_alphabetic())
}

fn is_secret_label(segment: &str) -> bool {
    matches!(
        segment.to_ascii_lowercase().as_str(),
        "config" | "token" | "api_key" | "apikey" | "auth" | "secret" | "key" | "password"
    )
}

fn is_static_file_name(segment: &str) -> bool {
    let lower = segment.to_ascii_lowercase();
    [".png", ".jpg", ".jpeg", ".webp", ".svg", ".gif", ".ico"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

/// Only an allowlisted stem (`logo.png`, `poster.jpg`) is safe to
/// keep for diagnosis; any other static-file name may be a token
/// filename (`mysecrettoken.png`, S5) and masks.
fn is_allowlisted_static_file_name(segment: &str) -> bool {
    let lower = segment.to_ascii_lowercase();
    let Some((stem, _)) = lower.rsplit_once('.') else {
        return false;
    };
    is_static_file_name(segment)
        && matches!(
            stem,
            "logo"
                | "poster"
                | "background"
                | "banner"
                | "icon"
                | "favicon"
                | "thumb"
                | "thumbnail"
                | "cover"
                | "artwork"
                | "placeholder"
                | "default"
                | "avatar"
                | "splash"
                | "hero"
                | "fanart"
        )
}

fn redact_segment(segment: &str) -> String {
    if let Some((key, _value)) = segment.split_once('=') {
        // Extra arguments (`search=…`, config `key=value` pairs): the
        // value is user/config data, never display it. A token-like
        // key means the whole segment is a token with padding.
        if token_like(key) {
            return "…".to_owned();
        }
        return format!("{key}=…");
    }
    if token_like(segment) {
        "…".to_owned()
    } else {
        segment.to_owned()
    }
}

/// Heuristic for config-token-shaped path segments: long, credential
/// charset, and either mixed letters+digits, all-hex, or carrying
/// config-string separators (`|`). Deliberately over-masks — this is
/// only for error display.
fn token_like(segment: &str) -> bool {
    let core = segment
        .strip_suffix(".json")
        .or_else(|| segment.strip_suffix(".jpg"))
        .or_else(|| segment.strip_suffix(".png"))
        .or_else(|| segment.strip_suffix(".webp"))
        .unwrap_or(segment);
    if core.len() < 16 {
        return core.len() >= 8 && core.contains('|');
    }
    let credential_charset = core
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~' | '%' | '+' | '|'));
    if !credential_charset {
        return core.contains('|');
    }
    let has_digit = core.chars().any(|c| c.is_ascii_digit());
    let has_letter = core.chars().any(|c| c.is_ascii_alphabetic());
    let all_hex = core.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    (has_digit && has_letter) || all_hex || core.contains('|')
}

/// Is this word a plain lowercase hostname (`addons.example.org`)?
/// Hosts are diagnosis, not secrets, and must survive redaction even
/// when long and digit-bearing. Config tokens/JWTs virtually always
/// carry uppercase, `_`, or a non-hostname shape, so they still mask.
fn hostname_like(word: &str) -> bool {
    let mut labels = word.split('.');
    let mut count = 0;
    let mut last = "";
    for label in &mut labels {
        count += 1;
        last = label;
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        {
            return false;
        }
    }
    count >= 2 && last.len() >= 2 && last.chars().all(|c| c.is_ascii_lowercase())
}

/// Mask bare token-like words in text that is not part of a URL — a
/// config token quoted on its own still must not reach an error
/// string. Covers long mixed alphanumeric tokens, long
/// single-charset runs, `|`-joined config strings, and
/// `:`/`!`-joined tokens (C4); plain hostnames and `host:port`
/// authorities are kept (token labels in them masked).
fn mask_token_like_words(text: &str) -> String {
    text.split_inclusive(char::is_whitespace)
        .map(|chunk| {
            let word = chunk.trim_end();
            let suffix = &chunk[word.len()..];
            // Bare protocol path (`catalog/<token>/top.json`):
            // positional masking, not shape heuristics.
            let core = word.trim_matches(|c: char| {
                matches!(
                    c,
                    '"' | '\'' | '(' | ')' | '[' | ']' | '<' | '>' | ',' | ';'
                )
            });
            if core.contains('/') && core.split('/').any(|seg| PROTOCOL_SEGMENTS.contains(&seg)) {
                let start = word.find(core).unwrap_or(0);
                return format!(
                    "{}{}{}{suffix}",
                    &word[..start],
                    redact_url(core),
                    &word[start + core.len()..]
                );
            }
            // Split path/query-shaped chunks so a token embedded as
            // one component of a malformed URL (`ht tp://host/<TOKEN>/x`,
            // `?key=<TOKEN>`) is masked even though the whole chunk
            // is not token-shaped.
            let masked: String = word
                .split_inclusive(['/', '?', '&', '='])
                .map(mask_token_like_component)
                .collect();
            format!("{masked}{suffix}")
        })
        .collect()
}

fn mask_token_like_component(component: &str) -> String {
    // A bare hostname carrying a token label
    // (`<token>.addons.example.org` quoted without a scheme) keeps
    // its ordinary labels but masks the token one.
    let trimmed_host = component.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.');
    if trimmed_host.contains('.') && trimmed_host.split('.').any(host_label_token_like) {
        let masked = redact_host(trimmed_host);
        return component.replacen(trimmed_host, &masked, 1);
    }
    // Bare `host:port` / `ip:port` is diagnosis, not a
    // separator-joined token (C4): keep it, with any token label in
    // the host masked. Without this guard the widened bare-token
    // shapes below would swallow `addons.example.org:443` whole.
    let authority =
        component.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != ':');
    if let Some((host, port)) = authority.rsplit_once(':') {
        if !port.is_empty()
            && port.chars().all(|c| c.is_ascii_digit())
            && (hostname_like(host) || host.parse::<std::net::IpAddr>().is_ok())
        {
            let masked = format!("{}:{port}", redact_host(host));
            return component.replacen(authority, &masked, 1);
        }
    }
    // Token static filename quoted bare (`mysecrettoken.png`).
    let bare = component.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.');
    if is_static_file_name(bare) && !is_allowlisted_static_file_name(bare) {
        return component.replacen(bare, "…", 1);
    }
    let (core, separator) = match component.strip_suffix(['/', '?', '&', '=']) {
        Some(core) => (core, &component[core.len()..]),
        None => (component, ""),
    };
    let trimmed = core.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    // Align with token_like's 16-char threshold (S5): 16-19 char
    // bare tokens must not survive.
    let long_mixed = trimmed.len() >= 16 && token_like(trimmed);
    let config_string = trimmed.len() >= 8 && trimmed.contains('|') && token_like(trimmed);
    // C4 bare shapes token_like misses: a long single-charset run
    // (all-letter `mysecrettokenvalue`, all-digit) at the same
    // 16-char threshold, and a `:`/`!`-joined token
    // (`abc123:def456token789xyz`, `abc123token456!xyz789`) whose
    // separators break the credential charset — mask it whole so
    // no fragment survives. The joined check requires every char
    // to be alphanumeric or `:`/`!`, so timestamps
    // (`2026-12-28T03:28:23Z`, `-` breaks it) and paths survive;
    // `host:port` was already handled above.
    let long_single_run = trimmed.len() >= 16 && trimmed.chars().all(|c| c.is_ascii_alphanumeric());
    let separator_joined = {
        let alnum_len = trimmed
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .count();
        alnum_len >= 16
            && trimmed.contains([':', '!'])
            && trimmed
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '!'))
            && trimmed.chars().any(|c| c.is_ascii_digit())
            && trimmed.chars().any(|c| c.is_ascii_alphabetic())
            && !trimmed.starts_with([':', '!'])
            && !trimmed.ends_with([':', '!'])
    };
    if (long_mixed || config_string || long_single_run || separator_joined)
        && !hostname_like(trimmed)
    {
        // Preserve surrounding punctuation (`"…"`, `(…)`).
        let start = core.find(trimmed).unwrap_or(0);
        format!(
            "{}…{}{separator}",
            &core[..start],
            &core[start + trimmed.len()..]
        )
    } else {
        component.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "SECRETTOKEN1234567890abcdefXYZ";

    #[test]
    fn redact_url_masks_path_prefix_token_keeps_protocol_shape() {
        let redacted = redact_url(&format!(
            "https://addons.example.org/{TOKEN}/catalog/movie/top/search=hello.json?api_key={TOKEN}"
        ));
        assert!(!redacted.contains(TOKEN), "{redacted}");
        assert!(!redacted.contains("hello"), "{redacted}");
        assert!(
            redacted.contains("/catalog/movie/top/search=…"),
            "{redacted}"
        );
        // Short path-prefix tokens collapse too (position, not shape).
        let redacted = redact_url("https://addons.example.org/abc123/manifest.json");
        assert_eq!(redacted, "https://addons.example.org/…/manifest.json");
        // Credentials and fragment never survive.
        let redacted = redact_url(&format!(
            "https://user:{TOKEN}@addons.example.org/{TOKEN}/manifest.json#{TOKEN}"
        ));
        assert!(!redacted.contains(TOKEN), "{redacted}");
        assert!(redacted.ends_with("/…/manifest.json"), "{redacted}");
    }

    #[test]
    fn redact_url_masks_non_protocol_path_segments() {
        // Artwork/base paths: any segment could be a short token.
        assert_eq!(
            redact_url("https://cdn.example.org/abc123/logo.png"),
            "https://cdn.example.org/…/logo.png"
        );
        assert_eq!(
            redact_url(&format!("https://cdn.example.org/{TOKEN}/poster.jpg")),
            "https://cdn.example.org/…/poster.jpg"
        );
        assert_eq!(
            redact_url("https://addons.example.org/config/abc123"),
            "https://addons.example.org/config/…"
        );
        assert_eq!(
            redact_url(&format!("ftp://example.org/{TOKEN}")),
            "ftp://example.org/…"
        );
    }

    #[test]
    fn redact_text_masks_urls_and_bare_tokens_keeps_hosts() {
        let text = format!(
            "error sending request for url (http://127.0.0.1:7000/{TOKEN}/catalog/movie/top.json) \
             from addons.example.org with key {TOKEN} and cfg aaaabbbb|ccccdddd"
        );
        let redacted = redact_text(&text);
        assert!(!redacted.contains(TOKEN), "{redacted}");
        assert!(!redacted.contains("aaaabbbb"), "{redacted}");
        assert!(redacted.contains("127.0.0.1:7000"), "{redacted}");
        assert!(redacted.contains("addons.example.org"), "{redacted}");
        assert!(redacted.contains("/…/catalog/movie/top.json"), "{redacted}");
        // Malformed URL (not caught by the http(s):// scan): the
        // token component is still masked.
        let redacted = redact_text(&format!("bad url ht tp://cdn.example.org/{TOKEN}/en.srt"));
        assert!(!redacted.contains(TOKEN), "{redacted}");
        assert!(redacted.contains("cdn.example.org"), "{redacted}");
    }
}

#[cfg(test)]
mod chaos_tests {
    use super::*;

    #[test]
    fn redact_text_masks_any_scheme_and_case() {
        // Short prefix token: only position-based URL redaction can
        // mask it, so the scheme scan must find these URLs at all.
        for text in [
            "failed HTTPS://addons.example.org/abc123/manifest.json end",
            "failed Http://addons.example.org/abc123/manifest.json end",
            "failed ftp://addons.example.org/abc123/manifest.json end",
            "failed ws://addons.example.org/abc123/manifest.json end",
        ] {
            let redacted = redact_text(text);
            assert!(!redacted.contains("abc123"), "{text} -> {redacted}");
        }
    }
    #[test]
    fn redact_masks_token_subdomain_and_short_catalog_id() {
        let redacted = redact_url("https://SECRETTOKEN1234567890.addons.example.org/manifest.json");
        assert!(
            !redacted.to_ascii_lowercase().contains("secrettoken"),
            "{redacted}"
        );
        assert!(redacted.contains("addons.example.org"), "{redacted}");
        let redacted = redact_url("https://addons.example.org/catalog/movie/abc123token.json");
        assert!(!redacted.contains("abc123token"), "{redacted}");
        assert!(redacted.contains("/catalog/movie/….json"), "{redacted}");
        // Plain catalog ids and hosts survive.
        assert_eq!(
            redact_url("https://addons.example.org/catalog/movie/top.json"),
            "https://addons.example.org/catalog/movie/top.json"
        );
        // Bare token-subdomain hostname in free text.
        let redacted = redact_text("dial secrettoken1234567890.addons.example.org failed");
        assert!(!redacted.contains("secrettoken"), "{redacted}");
        assert!(redacted.contains("addons.example.org"), "{redacted}");
    }

    #[test]
    fn redact_s5_residual_shapes() {
        // Token at protocol offset 1 (type position), bare path and URL.
        for input in [
            "catalog/abc123token/top.json",
            "https://addons.example.org/catalog/abc123token/top.json",
        ] {
            let redacted = redact_url(input);
            assert!(!redacted.contains("abc123token"), "{input} -> {redacted}");
        }
        let redacted = redact_text("failed catalog/abc123token/top.json end");
        assert!(!redacted.contains("abc123token"), "{redacted}");
        // Token at offset >= 3 and after configure/.
        for input in [
            "https://addons.example.org/catalog/movie/top/abc123token",
            "https://addons.example.org/configure/abc123token",
            "https://addons.example.org/manifest.json/abc123token",
        ] {
            let redacted = redact_url(input);
            assert!(!redacted.contains("abc123token"), "{input} -> {redacted}");
        }
        // 11-char mixed host label.
        let redacted = redact_url("https://abc123token1.addons.example.org/manifest.json");
        assert!(!redacted.contains("abc123token1"), "{redacted}");
        assert!(redacted.contains("addons.example.org"), "{redacted}");
        // All-letter / all-digit / dotted ids at offset 2.
        for id in ["mysecrettoken", "123456789", "abc123.token456"] {
            let redacted = redact_url(&format!(
                "https://addons.example.org/catalog/movie/{id}.json"
            ));
            assert!(!redacted.contains(id), "{id} -> {redacted}");
        }
        // Token static filename; plain logo name still kept.
        let redacted = redact_url("https://cdn.example.org/mysecrettoken.png");
        assert!(!redacted.contains("mysecrettoken"), "{redacted}");
        assert_eq!(
            redact_url("https://cdn.example.org/logo.png"),
            "https://cdn.example.org/logo.png"
        );
        // 16-19 char bare tokens (token_like threshold is 16).
        for bare in ["abc123token45678", "abc123token4567890"] {
            let redacted = redact_text(&format!("key {bare} end"));
            assert!(!redacted.contains(bare), "{bare} -> {redacted}");
        }
        // Protocol-relative URL, direct and in free text.
        let redacted = redact_url("//addons.example.org/abc123/manifest.json");
        assert!(!redacted.contains("abc123"), "{redacted}");
        assert!(redacted.contains("addons.example.org"), "{redacted}");
        let redacted = redact_text("failed //addons.example.org/abc123/manifest.json end");
        assert!(!redacted.contains("abc123"), "{redacted}");
        // Diagnosis shapes that must survive.
        assert_eq!(
            redact_url("https://addons.example.org/meta/movie/tt1234567.json"),
            "https://addons.example.org/meta/movie/tt1234567.json"
        );
        assert_eq!(
            redact_url("https://addons.example.org/catalog/movie/top/search=hello.json"),
            "https://addons.example.org/catalog/movie/top/search=…"
        );
    }

    #[test]
    fn redact_c4_token_subdomain_shapes() {
        // All-letter, all-digit, and short mixed token subdomains
        // (challenge-security C4): shape heuristics that require
        // mixed letter+digit at length >= 8 miss all of these.
        for (url, token) in [
            (
                "https://mysecrettokenvalue.addons.example.org/manifest.json",
                "mysecrettokenvalue",
            ),
            (
                "https://1234567890123.addons.example.org/manifest.json",
                "1234567890123",
            ),
            ("https://abc123.addons.example.org/manifest.json", "abc123"),
            // Short all-digit label below the long-label threshold.
            ("https://123456.addons.example.org/manifest.json", "123456"),
        ] {
            let redacted = redact_url(url);
            assert!(!redacted.contains(token), "{url} -> {redacted}");
            assert!(redacted.contains("addons.example.org"), "{redacted}");
            assert!(redacted.ends_with("/manifest.json"), "{redacted}");
            // Same host quoted bare in free text, and as a bare
            // hostname argument.
            let host = url
                .strip_prefix("https://")
                .and_then(|rest| rest.split('/').next())
                .unwrap();
            let redacted = redact_text(&format!("dial {host} failed"));
            assert!(!redacted.contains(token), "{host} -> {redacted}");
            assert!(redacted.contains("addons.example.org"), "{redacted}");
            assert!(!redact_host(host).contains(token), "{host}");
            assert!(!redact_url(host).contains(token), "{host}");
        }
        // Ordinary short labels survive.
        assert_eq!(
            redact_url("https://cdn.addons.example.org/manifest.json"),
            "https://cdn.addons.example.org/manifest.json"
        );
        assert_eq!(redact_host("addons.example.org"), "addons.example.org");
    }

    #[test]
    fn redact_c4_bare_token_shapes() {
        // Bare all-letter token, and separator-joined tokens whose
        // `:` / `!` breaks the credential charset (C4).
        for bare in [
            "mysecrettokenvalue",
            "abc123:def456token789xyz",
            "abc123token456!xyz789",
        ] {
            let redacted = redact_text(&format!("key {bare} end"));
            assert!(!redacted.contains(bare), "{bare} -> {redacted}");
            // No fragment of a separator-joined token survives either.
            for fragment in bare.split([':', '!']) {
                assert!(
                    !redacted.contains(fragment),
                    "{bare} fragment {fragment} -> {redacted}"
                );
            }
            assert!(redacted.contains("key … end"), "{redacted}");
        }
        // Diagnosis shapes that must survive: host:port, IP:port,
        // timestamps, and ordinary prose.
        let redacted = redact_text(
            "dial addons.example.org:443 and 127.0.0.1:7000 at 2026-12-28T03:28:23Z failed",
        );
        assert!(redacted.contains("addons.example.org:443"), "{redacted}");
        assert!(redacted.contains("127.0.0.1:7000"), "{redacted}");
        assert!(redacted.contains("2026-12-28T03:28:23Z"), "{redacted}");
        assert_eq!(
            redact_text("configuration required for this addon"),
            "configuration required for this addon"
        );
    }
}

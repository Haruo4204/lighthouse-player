//! Validation, URL building, hardened HTTP fetching, and stream policy.
//!
//! Addons are untrusted third-party servers. Everything here assumes a
//! hostile or buggy peer. Egress rules (which hosts/addresses may be
//! dialed, per trust class) live in [`crate::egress`]; this module adds
//! manifest validation, a response-size ceiling enforced while
//! streaming, and a per-request timeout. The un-suffixed entry points
//! (`build_client`, `fetch_json`, `fetch_manifest`, `validate_base_url`)
//! default to [`TrustClass::Public`]; use the `_with_class` variants
//! with [`TrustClass::ConfirmedLocal`] only for URLs derived from a
//! user-typed, explicitly confirmed local base.

use std::collections::HashSet;
use std::fmt;
use std::time::Duration;

use serde::de::DeserializeOwned;
use url::{Host, Url};

use crate::egress::{
    build_client_for, class_for_addon_supplied_url, validate_addon_supplied_url,
    validate_egress_url, validate_egress_url_str, EgressError, TrustClass,
};
use crate::redact::{redact_host, redact_text, redact_url};
use crate::types::{Manifest, Stream, Subtitle};

/// Per-request timeout for addon calls.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// Hard ceiling on an addon response body (4 MiB). Catalog pages of 100
/// previews fit comfortably; anything larger is treated as abuse/bug.
pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// Maximum redirects followed for one addon request.
pub const MAX_REDIRECTS: usize = 5;
/// Standard catalog page size; `skip` advances in multiples of this.
pub const CATALOG_PAGE_SIZE: u32 = 100;

/// What kind of transport failure an [`HttpError`] was, mirroring
/// reqwest's own classification without retaining the reqwest error
/// (whose `Display`/`Debug` embed the full request URL — config
/// token and all).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpErrorKind {
    Builder,
    Redirect,
    Status,
    Timeout,
    Connect,
    Body,
    Decode,
    Request,
    Other,
}

impl fmt::Display for HttpErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Builder => "builder",
            Self::Redirect => "redirect",
            Self::Status => "status",
            Self::Timeout => "timeout",
            Self::Connect => "connect",
            Self::Body => "body",
            Self::Decode => "decode",
            Self::Request => "request",
            Self::Other => "other",
        })
    }
}

/// A transport failure, sanitized at construction (V5/F2): the
/// reqwest error is consumed and only its kind, HTTP status, a
/// **redacted** URL, and a redacted message (including the source
/// chain) are stored. Fields are private and there is no public
/// constructor, so no `HttpError` can carry a raw config-token URL
/// in `Display`, `Debug`, or through an accessor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpError {
    kind: HttpErrorKind,
    status: Option<u16>,
    /// Redacted request URL (see [`redact_url`]), if reqwest had one.
    url: Option<String>,
    /// Redacted message, source chain appended.
    message: String,
}

impl HttpError {
    pub fn kind(&self) -> HttpErrorKind {
        self.kind
    }

    pub fn status(&self) -> Option<u16> {
        self.status
    }

    /// The request URL with any config token masked out.
    pub fn url(&self) -> Option<&str> {
        self.url.as_deref()
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for HttpError {}

impl From<reqwest::Error> for HttpError {
    fn from(error: reqwest::Error) -> Self {
        let kind = if error.is_builder() {
            HttpErrorKind::Builder
        } else if error.is_redirect() {
            HttpErrorKind::Redirect
        } else if error.is_status() {
            HttpErrorKind::Status
        } else if error.is_timeout() {
            HttpErrorKind::Timeout
        } else if error.is_connect() {
            HttpErrorKind::Connect
        } else if error.is_body() {
            HttpErrorKind::Body
        } else if error.is_decode() {
            HttpErrorKind::Decode
        } else if error.is_request() {
            HttpErrorKind::Request
        } else {
            HttpErrorKind::Other
        };
        let status = error.status().map(|status| status.as_u16());
        let url = error.url().map(|url| redact_url(url.as_str()));
        // Message + source chain, redacted as a whole: reqwest's
        // Display embeds the full token URL, and a source (redirect
        // policy, resolver, TLS) may quote URLs/hosts too.
        let mut message = error.to_string();
        let mut source = std::error::Error::source(&error);
        while let Some(cause) = source {
            let cause_text = cause.to_string();
            if !cause_text.is_empty() && !message.contains(&cause_text) {
                message.push_str(": ");
                message.push_str(&cause_text);
            }
            source = cause.source();
        }
        Self {
            kind,
            status,
            url,
            message: redact_text(&message),
        }
    }
}

/// Errors from addon validation/transport.
///
/// V5/F2 invariant: no variant carries a raw URL or config token in
/// `Display` or `Debug`. URL-bearing payloads are redacted at
/// construction ([`HttpError`], `InvalidManifestUrl`,
/// `InvalidJson`), and the manual `Display`/`Debug` impls redact
/// string payloads again, so even a directly constructed variant
/// cannot leak a token through formatting. (Variant fields remain
/// public for matching; the invariant is about what the crate
/// stores and what formatting shows.)
pub enum AddonError {
    EmptyField(&'static str),
    EmptyResources,
    EmptyTypes,
    EmptyResourceName,
    /// A manifest field exceeds a size/count cap or carries control /
    /// bidi-override characters or a `.`/`..` path segment. `reason`
    /// is a static description; the offending value is never stored,
    /// so formatting cannot leak it.
    InvalidManifestField {
        field: &'static str,
        reason: &'static str,
    },
    DuplicateCatalog {
        kind: String,
        id: String,
    },
    EmptyCatalogField {
        kind: String,
        id: String,
    },
    /// `value` is stored redacted (see [`redact_url`]).
    InvalidManifestUrl {
        field: &'static str,
        value: String,
    },
    InvalidBaseUrl(String),
    /// A fetch was attempted with an [`AddonClient`] built for a
    /// different trust class than the fetch requested. Refused
    /// before any dialing: the client/class pairing is enforced by
    /// construction, never by caller convention (A1).
    ClientTrustClassMismatch {
        client_class: TrustClass,
        requested_class: TrustClass,
    },
    Egress(EgressError),
    Http(HttpError),
    HttpStatus(u16),
    ResponseTooLarge,
    /// Redacted serde error message (the raw error is not retained).
    InvalidJson(String),
}

impl fmt::Display for AddonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyField(field) => write!(f, "manifest field `{field}` must not be empty"),
            Self::EmptyResources => f.write_str("manifest must declare at least one resource"),
            Self::EmptyTypes => f.write_str("manifest must declare at least one content type"),
            Self::EmptyResourceName => f.write_str("manifest resource name must not be empty"),
            Self::InvalidManifestField { field, reason } => {
                write!(f, "manifest field `{field}` is invalid: {reason}")
            }
            Self::DuplicateCatalog { kind, id } => write!(
                f,
                "duplicate catalog `{}` for type `{}`",
                redact_text(id),
                redact_text(kind)
            ),
            Self::EmptyCatalogField { kind, id } => write!(
                f,
                "catalog `{}` of type `{}` has an empty field",
                redact_text(id),
                redact_text(kind)
            ),
            Self::InvalidManifestUrl { field, value } => write!(
                f,
                "manifest field `{field}` is not a valid http(s) URL: {}",
                redact_url(value)
            ),
            Self::InvalidBaseUrl(message) => {
                write!(f, "invalid addon base URL: {}", redact_text(message))
            }
            Self::ClientTrustClassMismatch {
                client_class,
                requested_class,
            } => write!(
                f,
                "addon client was built for {client_class:?} but the fetch requested {requested_class:?}"
            ),
            Self::Egress(error) => write!(f, "egress policy refused the URL: {error}"),
            Self::Http(error) => write!(f, "addon request failed: {error}"),
            Self::HttpStatus(status) => write!(f, "addon returned HTTP {status}"),
            Self::ResponseTooLarge => {
                write!(f, "addon response exceeded {MAX_RESPONSE_BYTES} bytes")
            }
            Self::InvalidJson(message) => {
                write!(f, "addon returned invalid JSON: {}", redact_text(message))
            }
        }
    }
}

impl fmt::Debug for AddonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Same shape as the derived impl, but every string payload is
        // redacted first so Debug can never print a config token.
        match self {
            Self::EmptyField(field) => f.debug_tuple("EmptyField").field(field).finish(),
            Self::EmptyResources => f.write_str("EmptyResources"),
            Self::EmptyTypes => f.write_str("EmptyTypes"),
            Self::EmptyResourceName => f.write_str("EmptyResourceName"),
            Self::InvalidManifestField { field, reason } => f
                .debug_struct("InvalidManifestField")
                .field("field", field)
                .field("reason", reason)
                .finish(),
            Self::DuplicateCatalog { kind, id } => f
                .debug_struct("DuplicateCatalog")
                .field("kind", &redact_text(kind))
                .field("id", &redact_text(id))
                .finish(),
            Self::EmptyCatalogField { kind, id } => f
                .debug_struct("EmptyCatalogField")
                .field("kind", &redact_text(kind))
                .field("id", &redact_text(id))
                .finish(),
            Self::InvalidManifestUrl { field, value } => f
                .debug_struct("InvalidManifestUrl")
                .field("field", field)
                .field("value", &redact_url(value))
                .finish(),
            Self::InvalidBaseUrl(message) => f
                .debug_tuple("InvalidBaseUrl")
                .field(&redact_text(message))
                .finish(),
            Self::ClientTrustClassMismatch {
                client_class,
                requested_class,
            } => f
                .debug_struct("ClientTrustClassMismatch")
                .field("client_class", client_class)
                .field("requested_class", requested_class)
                .finish(),
            Self::Egress(error) => f.debug_tuple("Egress").field(error).finish(),
            Self::Http(error) => f.debug_tuple("Http").field(error).finish(),
            Self::HttpStatus(status) => f.debug_tuple("HttpStatus").field(status).finish(),
            Self::ResponseTooLarge => f.write_str("ResponseTooLarge"),
            Self::InvalidJson(message) => f
                .debug_tuple("InvalidJson")
                .field(&redact_text(message))
                .finish(),
        }
    }
}

impl std::error::Error for AddonError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Egress(error) => Some(error),
            Self::Http(error) => Some(error),
            _ => None,
        }
    }
}

impl From<EgressError> for AddonError {
    fn from(error: EgressError) -> Self {
        Self::Egress(error)
    }
}

impl From<reqwest::Error> for AddonError {
    fn from(error: reqwest::Error) -> Self {
        Self::Http(HttpError::from(error))
    }
}

impl From<serde_json::Error> for AddonError {
    fn from(error: serde_json::Error) -> Self {
        Self::InvalidJson(redact_text(&error.to_string()))
    }
}

fn check_http_url(field: &'static str, value: &str, class: TrustClass) -> Result<(), AddonError> {
    check_artwork_declaration(
        field,
        value,
        |raw| validate_egress_url_str(raw, class),
        |url| validate_egress_url(url, class),
    )
}

/// Artwork declaration check under a caller-supplied validator pair
/// (raw-string and parsed-URL forms of the same policy), so the
/// base-scoped manifest check can reuse the plaintext-declaration
/// exception without widening it to other local origins.
fn check_artwork_declaration(
    field: &'static str,
    value: &str,
    validate_raw: impl Fn(&str) -> Result<Url, EgressError>,
    validate_parsed: impl Fn(&Url) -> Result<(), EgressError>,
) -> Result<(), AddonError> {
    // Logo/background are addon-supplied artwork URLs: same egress
    // gate as any other addon-supplied URL for this trust class,
    // with one exception — plain `http` to an otherwise-public host
    // does not invalidate the whole manifest. Real official addons
    // still ship `http://` logos (verified live 2026-12-28:
    // OpenSubtitles v3), and artwork is cosmetic: the fetch-time
    // egress gate still refuses to dial it in plaintext, exactly as
    // it does for `http` catalog posters, so accepting the
    // declaration grants no network access. The host itself must
    // still pass every other rule (global, no credentials, standard
    // port), proven by re-validating the same URL upgraded to
    // `https`; a private/loopback/credentialed/custom-port `http`
    // logo is refused as before.
    let invalid = || AddonError::InvalidManifestUrl {
        field,
        // Stored redacted: a logo/background URL may carry a token.
        value: redact_url(value),
    };
    match validate_raw(value) {
        Ok(_) => Ok(()),
        Err(EgressError::PlaintextRemote) => {
            let mut upgraded = Url::parse(value.trim()).map_err(|_| invalid())?;
            if !matches!(upgraded.port(), None | Some(80)) {
                return Err(invalid());
            }
            upgraded.set_scheme("https").map_err(|_| invalid())?;
            let _ = upgraded.set_port(None);
            validate_parsed(&upgraded).map_err(|_| invalid())
        }
        Err(_) => Err(invalid()),
    }
}

/// Manifest size/count caps. Deserialization salvage already truncates
/// some arrays, but a manifest that *declares* thousands of catalogs
/// (each becoming a fan-out job), resources, or types — or megabyte
/// identifiers — is broken/hostile, not merely large: validation
/// refuses it outright instead of planning unbounded work. Caps are
/// far above legitimate addons (dozens of catalogs at most).
pub const MAX_MANIFEST_ID_CHARS: usize = 256;
pub const MAX_MANIFEST_NAME_CHARS: usize = 512;
pub const MAX_MANIFEST_VERSION_CHARS: usize = 128;
pub const MAX_MANIFEST_DESCRIPTION_CHARS: usize = 8_192;
pub const MAX_MANIFEST_RESOURCES_VALIDATED: usize = 32;
pub const MAX_MANIFEST_TYPES: usize = 32;
pub const MAX_MANIFEST_CATALOGS_VALIDATED: usize = 256;
pub const MAX_MANIFEST_ID_PREFIXES: usize = 64;
pub const MAX_CATALOG_EXTRAS: usize = 32;
pub const MAX_CATALOG_EXTRA_OPTIONS: usize = 256;
pub const MAX_MANIFEST_ID_PREFIX_CHARS: usize = 128;
pub const MAX_CATALOG_EXTRA_NAME_CHARS: usize = 64;
pub const MAX_CATALOG_EXTRA_OPTION_CHARS: usize = 256;
/// Aggregate catalog caps across the whole manifest. The per-catalog
/// caps alone multiply out (256 catalogs x 32 extras x 256 options)
/// to retained/fingerprinted/rendered bulk no legitimate addon
/// approaches; totals keep the stored manifest proportionate.
pub const MAX_MANIFEST_CATALOG_EXTRAS_TOTAL: usize = 1_024;
pub const MAX_MANIFEST_CATALOG_EXTRA_OPTIONS_TOTAL: usize = 16_384;
/// Aggregate bytes of catalog text (kind/id/name, extra names and
/// options) across the whole manifest.
pub const MAX_MANIFEST_CATALOG_BYTES: usize = 256 * 1024;
/// Caps for the retained forward-compat manifest fields (`config`,
/// `addonCatalogs`, `epgProvider`): their contents are stored in the
/// DB and re-parsed on every extension list/query, and a future
/// config screen will render them, so they get the same
/// length/control hygiene as the modelled fields plus serialized-size
/// budgets for the raw JSON values (`default`, unknown subfields,
/// `epgProvider`). Legitimate declarations are a few hundred bytes.
pub const MAX_MANIFEST_CONFIG_FIELDS: usize = 128;
pub const MAX_CONFIG_KEY_CHARS: usize = 128;
pub const MAX_CONFIG_TYPE_CHARS: usize = 64;
pub const MAX_CONFIG_TITLE_CHARS: usize = 512;
pub const MAX_CONFIG_OPTIONS: usize = 256;
/// Serialized-size budget for one retained raw JSON value (a config
/// `default`, one entry's unknown-subfield map, `epgProvider`).
pub const MAX_RETAINED_JSON_BYTES: usize = 8_192;
/// Serialized-size budget for one config field's `options` list.
pub const MAX_CONFIG_OPTIONS_BYTES: usize = 16_384;
/// Unknown subfields retained per config/addon-catalog entry.
pub const MAX_RETAINED_EXTRA_FIELDS: usize = 32;
/// Aggregate budget across every retained field in one manifest, so
/// many individually-legal entries cannot add up to permanent DB /
/// re-parse bulk.
pub const MAX_MANIFEST_RETAINED_BYTES: usize = 64 * 1024;

fn invalid_field(field: &'static str, reason: &'static str) -> AddonError {
    AddonError::InvalidManifestField { field, reason }
}

/// Length + character hygiene for one manifest text field. Control
/// characters (NUL, ESC, DEL, C1) and bidi overrides/isolates are
/// refused everywhere: they corrupt logs/UI and can spoof names.
/// `allow_newline` is only for free-text description.
fn check_manifest_text(
    field: &'static str,
    value: &str,
    max_chars: usize,
    allow_newline: bool,
) -> Result<(), AddonError> {
    if value.chars().count() > max_chars {
        return Err(invalid_field(field, "exceeds the maximum length"));
    }
    let bad = value.chars().any(|c| {
        (c.is_control() && !(allow_newline && matches!(c, '\n' | '\t')))
            || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}' | '\u{feff}')
    });
    if bad {
        return Err(invalid_field(
            field,
            "contains control or bidi-override characters",
        ));
    }
    Ok(())
}

/// A value that becomes one URL path segment (catalog type/id, content
/// type, resource name) must never be a dot segment: `Url::set_path`
/// normalizes `.`/`..` away, escaping the resource namespace (and,
/// under a config-token base, one level toward the token root). The
/// URL builders also percent-encode dot segments as defense in depth
/// for values that never passed manifest validation.
fn check_path_segment(field: &'static str, value: &str) -> Result<(), AddonError> {
    check_manifest_text(field, value, 128, false)?;
    if matches!(value.trim(), "." | "..") {
        return Err(invalid_field(field, "must not be a dot path segment"));
    }
    Ok(())
}

/// One identifier that is matched verbatim (content type, ID prefix,
/// catalog kind/id, extra name, config key/type): empty, blank, or
/// whitespace-padded spellings can never match what they claim — and
/// an empty ID prefix matches *every* ID (`starts_with("")`),
/// silently widening the addon's scope to all content. Refuse them
/// instead of storing a declaration whose meaning differs from its
/// spelling.
fn check_identifier(field: &'static str, value: &str, max_chars: usize) -> Result<(), AddonError> {
    if value.trim().is_empty() {
        return Err(invalid_field(field, "must not contain empty entries"));
    }
    if value.trim() != value {
        return Err(invalid_field(
            field,
            "must not contain whitespace-padded entries",
        ));
    }
    check_manifest_text(field, value, max_chars, false)
}

/// A declared identifier list (`types`, `idPrefixes`, per-resource or
/// manifest-level): non-empty when declared, each entry a clean
/// identifier, no duplicates (a duplicate is ambiguous in scope and
/// fingerprint logic and serves no legitimate addon). `path_segment`
/// additionally applies the dot-segment refusal for values that
/// become URL path segments (types, not prefixes).
fn check_identifier_list(
    field: &'static str,
    values: &[String],
    max_chars: usize,
    path_segment: bool,
) -> Result<(), AddonError> {
    if values.is_empty() {
        return Err(invalid_field(field, "must not declare an empty list"));
    }
    let mut seen = HashSet::with_capacity(values.len());
    for value in values {
        check_identifier(field, value, max_chars)?;
        if path_segment {
            check_path_segment(field, value)?;
        }
        if !seen.insert(value.as_str()) {
            return Err(invalid_field(field, "declares duplicate entries"));
        }
    }
    Ok(())
}

/// Estimated serialized size of a retained raw JSON value, refusing
/// anything over `max_bytes` and any string (value or object key)
/// carrying control/bidi characters. Iterative with early exit: a
/// hostile value is measured without allocating its serialization,
/// and every node charges overhead so node count is bounded by the
/// same budget. Newlines/tabs are allowed inside retained strings
/// (a text config default may be multi-line); other controls are not.
fn retained_json_size(
    field: &'static str,
    value: &serde_json::Value,
    max_bytes: usize,
) -> Result<usize, AddonError> {
    fn charge(
        total: &mut usize,
        amount: usize,
        field: &'static str,
        max: usize,
    ) -> Result<(), AddonError> {
        *total = total
            .checked_add(amount)
            .filter(|total| *total <= max)
            .ok_or_else(|| invalid_field(field, "retained JSON exceeds the size budget"))?;
        Ok(())
    }
    let mut total = 0usize;
    let mut stack: Vec<&serde_json::Value> = vec![value];
    while let Some(node) = stack.pop() {
        charge(&mut total, 8, field, max_bytes)?;
        match node {
            serde_json::Value::Null | serde_json::Value::Bool(_) => {}
            serde_json::Value::Number(number) => {
                charge(&mut total, number.to_string().len(), field, max_bytes)?;
            }
            serde_json::Value::String(text) => {
                check_manifest_text(field, text, max_bytes, true)?;
                charge(&mut total, text.len(), field, max_bytes)?;
            }
            serde_json::Value::Array(items) => stack.extend(items.iter()),
            serde_json::Value::Object(map) => {
                for (key, item) in map {
                    check_manifest_text(field, key, MAX_CONFIG_KEY_CHARS, false)?;
                    charge(&mut total, key.len(), field, max_bytes)?;
                    stack.push(item);
                }
            }
        }
    }
    Ok(total)
}

/// [`retained_json_size`] for an entry's unknown-subfield map, plus
/// an entry-count cap.
fn retained_extra_size(
    field: &'static str,
    extra: &serde_json::Map<String, serde_json::Value>,
) -> Result<usize, AddonError> {
    if extra.len() > MAX_RETAINED_EXTRA_FIELDS {
        return Err(invalid_field(field, "declares too many unknown subfields"));
    }
    let mut total = 0usize;
    for (key, value) in extra {
        check_manifest_text(field, key, MAX_CONFIG_KEY_CHARS, false)?;
        total += key.len() + retained_json_size(field, value, MAX_RETAINED_JSON_BYTES)?;
        if total > MAX_RETAINED_JSON_BYTES {
            return Err(invalid_field(
                field,
                "retained JSON exceeds the size budget",
            ));
        }
    }
    Ok(total)
}

/// Charge `amount` against the manifest-wide retained-fields budget.
fn charge_retained_total(
    total: &mut usize,
    amount: usize,
    field: &'static str,
) -> Result<(), AddonError> {
    *total = total
        .checked_add(amount)
        .filter(|total| *total <= MAX_MANIFEST_RETAINED_BYTES)
        .ok_or_else(|| invalid_field(field, "retained manifest fields exceed the size budget"))?;
    Ok(())
}

impl Manifest {
    /// Validate the structural rules Chez Haruo relies on. Unknown fields
    /// and unknown resource/type names are tolerated for forward
    /// compatibility; empty identifiers, duplicate catalogs, absurd
    /// sizes/counts, control characters, and dot-segment path values
    /// are not.
    pub fn validate(&self) -> Result<(), AddonError> {
        self.validate_with_class(TrustClass::Public)
    }

    /// [`Manifest::validate`] under a trust class: logo/background
    /// URLs must pass that class's egress policy, so a confirmed-local
    /// addon's same-network artwork is accepted while a public addon's
    /// private/loopback artwork is refused at install time. Plain
    /// `http` artwork on an otherwise-public host is accepted as a
    /// declaration (official addons ship it; see `check_http_url`) —
    /// the fetch-time gate still refuses to dial it in plaintext.
    pub fn validate_with_class(&self, class: TrustClass) -> Result<(), AddonError> {
        for (field, value, max) in [
            ("id", &self.id, MAX_MANIFEST_ID_CHARS),
            ("name", &self.name, MAX_MANIFEST_NAME_CHARS),
            ("version", &self.version, MAX_MANIFEST_VERSION_CHARS),
        ] {
            if value.trim().is_empty() {
                return Err(AddonError::EmptyField(field));
            }
            check_manifest_text(field, value, max, false)?;
        }
        if let Some(description) = &self.description {
            check_manifest_text(
                "description",
                description,
                MAX_MANIFEST_DESCRIPTION_CHARS,
                true,
            )?;
        }
        if let Some(email) = &self.contact_email {
            check_manifest_text("contactEmail", email, 320, false)?;
        }
        if self.resources.is_empty() {
            return Err(AddonError::EmptyResources);
        }
        if self.resources.len() > MAX_MANIFEST_RESOURCES_VALIDATED {
            return Err(invalid_field("resources", "declares too many resources"));
        }
        // `behaviorHints` needs no size/duplicate check here: it is
        // five typed bools and unknown subfields are dropped at
        // parse, never retained, so no oversized hint payload can be
        // stored. adult/p2p/configurationRequired are install-time
        // policy (disabled-with-reason in the service layer), not
        // manifest invalidity — e.g. configurationRequired without
        // configurable occurs in the wild and must keep validating.
        for resource in &self.resources {
            if resource.name().trim().is_empty() {
                return Err(AddonError::EmptyResourceName);
            }
            check_identifier("resources", resource.name(), 128)?;
            check_path_segment("resources", resource.name())?;
            if let Some(types) = resource.types() {
                if types.len() > MAX_MANIFEST_TYPES {
                    return Err(invalid_field("resources", "declares too many types"));
                }
                check_identifier_list("resources", types, 128, true)?;
            }
            if let Some(prefixes) = resource.id_prefixes() {
                if prefixes.len() > MAX_MANIFEST_ID_PREFIXES {
                    return Err(invalid_field("resources", "declares too many idPrefixes"));
                }
                check_identifier_list("resources", prefixes, MAX_MANIFEST_ID_PREFIX_CHARS, false)?;
            }
        }
        if self.types.is_empty()
            && !self
                .resources
                .iter()
                .any(|r| r.types().is_some_and(|types| !types.is_empty()))
        {
            // No types anywhere: the addon can never be called.
            // But an empty manifest-level list with per-resource
            // types is live in the wild (verified 2026-12-28:
            // StremThru List's unconfigured manifest declares
            // `types: []` with `catalog` typed movie/series, and
            // stremio-core routes by the resource's own types), so
            // that shape validates — the service layer disables
            // `configurationRequired` addons with a reason instead
            // of the manifest being uninstallable.
            return Err(AddonError::EmptyTypes);
        }
        if self.types.len() > MAX_MANIFEST_TYPES {
            return Err(invalid_field("types", "declares too many types"));
        }
        if !self.types.is_empty() {
            check_identifier_list("types", &self.types, 128, true)?;
        }
        if let Some(prefixes) = &self.id_prefixes {
            if prefixes.len() > MAX_MANIFEST_ID_PREFIXES {
                return Err(invalid_field("idPrefixes", "declares too many idPrefixes"));
            }
            check_identifier_list("idPrefixes", prefixes, MAX_MANIFEST_ID_PREFIX_CHARS, false)?;
        }
        if self.catalogs.len() > MAX_MANIFEST_CATALOGS_VALIDATED {
            return Err(invalid_field("catalogs", "declares too many catalogs"));
        }
        if self.config.len() > MAX_MANIFEST_CONFIG_FIELDS {
            return Err(invalid_field("config", "declares too many config fields"));
        }
        if self.addon_catalogs.len() > MAX_MANIFEST_CATALOGS_VALIDATED {
            return Err(invalid_field("addonCatalogs", "declares too many catalogs"));
        }
        let mut seen = HashSet::new();
        let mut extras_total = 0usize;
        let mut options_total = 0usize;
        let mut catalog_bytes = 0usize;
        for catalog in &self.catalogs {
            // `name` is optional in the protocol (minimal examples omit
            // it); only kind/id are required. UI falls back via
            // `CatalogDef::display_name`.
            if catalog.kind.trim().is_empty() || catalog.id.trim().is_empty() {
                return Err(AddonError::EmptyCatalogField {
                    kind: catalog.kind.clone(),
                    id: catalog.id.clone(),
                });
            }
            check_identifier("catalogs", &catalog.kind, 128)?;
            check_identifier("catalogs", &catalog.id, 128)?;
            check_path_segment("catalogs", &catalog.kind)?;
            check_path_segment("catalogs", &catalog.id)?;
            check_manifest_text("catalogs", &catalog.name, MAX_MANIFEST_NAME_CHARS, false)?;
            catalog_bytes += catalog.kind.len() + catalog.id.len() + catalog.name.len();
            if catalog.extra.len() > MAX_CATALOG_EXTRAS {
                return Err(invalid_field("catalogs", "declares too many extras"));
            }
            extras_total += catalog.extra.len();
            if extras_total > MAX_MANIFEST_CATALOG_EXTRAS_TOTAL {
                return Err(invalid_field(
                    "catalogs",
                    "declares too many extras in total",
                ));
            }
            // Duplicate extra names within one catalog are ambiguous:
            // required-ness and options would depend on which entry a
            // lookup happens to hit first.
            let mut extra_names = HashSet::with_capacity(catalog.extra.len());
            for extra in &catalog.extra {
                check_identifier("catalogs", &extra.name, MAX_CATALOG_EXTRA_NAME_CHARS)?;
                if !extra_names.insert(extra.name.as_str()) {
                    return Err(invalid_field("catalogs", "declares duplicate extras"));
                }
                catalog_bytes += extra.name.len();
                if let Some(limit) = extra.options_limit {
                    // A limit of 0 selects nothing, one above the
                    // option count (or the option cap when no options
                    // are declared) is a declaration that cannot mean
                    // what it says.
                    let ceiling = extra
                        .options
                        .as_ref()
                        .map_or(MAX_CATALOG_EXTRA_OPTIONS, Vec::len);
                    if limit == 0 || limit as usize > ceiling {
                        return Err(invalid_field(
                            "catalogs",
                            "declares an invalid optionsLimit",
                        ));
                    }
                }
                if let Some(options) = &extra.options {
                    if options.len() > MAX_CATALOG_EXTRA_OPTIONS {
                        return Err(invalid_field("catalogs", "declares too many extra options"));
                    }
                    options_total += options.len();
                    if options_total > MAX_MANIFEST_CATALOG_EXTRA_OPTIONS_TOTAL {
                        return Err(invalid_field(
                            "catalogs",
                            "declares too many extra options in total",
                        ));
                    }
                    let mut seen_options = HashSet::with_capacity(options.len());
                    for option in options {
                        if option.trim().is_empty() {
                            return Err(invalid_field(
                                "catalogs",
                                "must not contain empty entries",
                            ));
                        }
                        check_manifest_text(
                            "catalogs",
                            option,
                            MAX_CATALOG_EXTRA_OPTION_CHARS,
                            false,
                        )?;
                        if !seen_options.insert(option.as_str()) {
                            return Err(invalid_field(
                                "catalogs",
                                "declares duplicate extra options",
                            ));
                        }
                        catalog_bytes += option.len();
                    }
                }
            }
            if catalog_bytes > MAX_MANIFEST_CATALOG_BYTES {
                return Err(invalid_field(
                    "catalogs",
                    "catalog declarations exceed the size budget",
                ));
            }
            if !seen.insert((catalog.kind.as_str(), catalog.id.as_str())) {
                return Err(AddonError::DuplicateCatalog {
                    kind: catalog.kind.clone(),
                    id: catalog.id.clone(),
                });
            }
        }
        // Retained forward-compat fields: contents, not just counts
        // (A2). These are stored raw in the DB, re-parsed per query,
        // and will be rendered by a future config screen.
        let mut retained_total = 0usize;
        // Duplicate config keys are ambiguous in exactly the place it
        // matters most: which field (e.g. a password) a value belongs
        // to. Empty/padded keys and types render as broken fields.
        let mut config_keys = HashSet::with_capacity(self.config.len());
        for field in &self.config {
            check_identifier("config", &field.key, MAX_CONFIG_KEY_CHARS)?;
            check_identifier("config", &field.kind, MAX_CONFIG_TYPE_CHARS)?;
            if !config_keys.insert(field.key.as_str()) {
                return Err(invalid_field("config", "declares duplicate keys"));
            }
            let mut entry = field.key.len() + field.kind.len();
            if let Some(title) = &field.title {
                check_manifest_text("config", title, MAX_CONFIG_TITLE_CHARS, false)?;
                entry += title.len();
            }
            if let Some(default) = &field.default_value {
                entry += retained_json_size("config", default, MAX_RETAINED_JSON_BYTES)?;
            }
            if let Some(options) = &field.options {
                if options.len() > MAX_CONFIG_OPTIONS {
                    return Err(invalid_field("config", "declares too many options"));
                }
                let mut config_options_total = 0usize;
                for (index, option) in options.iter().enumerate() {
                    // Duplicate select options are indistinguishable
                    // choices; `Value` equality is exact, so distinct
                    // spellings of a number are not conflated.
                    if options[..index].contains(option) {
                        return Err(invalid_field("config", "declares duplicate options"));
                    }
                    config_options_total +=
                        retained_json_size("config", option, MAX_CONFIG_OPTIONS_BYTES)?;
                    if config_options_total > MAX_CONFIG_OPTIONS_BYTES {
                        return Err(invalid_field(
                            "config",
                            "retained JSON exceeds the size budget",
                        ));
                    }
                }
                entry += config_options_total;
            }
            entry += retained_extra_size("config", &field.extra)?;
            charge_retained_total(&mut retained_total, entry, "config")?;
        }
        let mut seen_addon_catalogs = HashSet::with_capacity(self.addon_catalogs.len());
        for catalog in &self.addon_catalogs {
            if catalog.kind.trim().is_empty() || catalog.id.trim().is_empty() {
                return Err(invalid_field(
                    "addonCatalogs",
                    "catalog type and id must not be empty",
                ));
            }
            check_identifier("addonCatalogs", &catalog.kind, 128)?;
            check_identifier("addonCatalogs", &catalog.id, 128)?;
            check_path_segment("addonCatalogs", &catalog.kind)?;
            check_path_segment("addonCatalogs", &catalog.id)?;
            if !seen_addon_catalogs.insert((catalog.kind.as_str(), catalog.id.as_str())) {
                return Err(invalid_field(
                    "addonCatalogs",
                    "declares duplicate catalogs",
                ));
            }
            let mut entry = catalog.kind.len() + catalog.id.len();
            if let Some(name) = &catalog.name {
                check_manifest_text("addonCatalogs", name, MAX_MANIFEST_NAME_CHARS, false)?;
                entry += name.len();
            }
            entry += retained_extra_size("addonCatalogs", &catalog.extra)?;
            charge_retained_total(&mut retained_total, entry, "addonCatalogs")?;
        }
        if let Some(epg) = &self.epg_provider {
            let size = retained_json_size("epgProvider", epg, MAX_RETAINED_JSON_BYTES)?;
            charge_retained_total(&mut retained_total, size, "epgProvider")?;
        }
        for (field, url) in [("logo", &self.logo), ("background", &self.background)] {
            if let Some(url) = url {
                check_manifest_text(field, url, 2_048, false)?;
                check_http_url(field, url, class)?;
            }
        }
        Ok(())
    }

    /// [`Manifest::validate_with_class`] plus base-scoped artwork:
    /// logo/background are addon-supplied URLs, so under a
    /// confirmed-local grant they may be same-origin with `base`
    /// or public — never another LAN/loopback origin the user did
    /// not confirm (T16-2; `validate_with_class(ConfirmedLocal)`
    /// alone accepts artwork on any local host). The plain-`http`
    /// public declaration exception is preserved.
    pub fn validate_for_base(&self, base: &Url, class: TrustClass) -> Result<(), AddonError> {
        self.validate_with_class(class)?;
        let confirmed_local_base = (class == TrustClass::ConfirmedLocal).then_some(base);
        for (field, url) in [("logo", &self.logo), ("background", &self.background)] {
            if let Some(url) = url {
                check_artwork_declaration(
                    field,
                    url,
                    |raw| validate_addon_supplied_url(raw, confirmed_local_base),
                    |parsed| {
                        validate_egress_url(
                            parsed,
                            class_for_addon_supplied_url(parsed, confirmed_local_base),
                        )
                    },
                )?;
            }
        }
        Ok(())
    }
}

/// Parse and validate an addon base URL (the directory the manifest and
/// resources live under; a trailing `/manifest.json` is accepted and
/// stripped, since addons are commonly shared by their manifest URL).
///
/// Defaults to [`TrustClass::Public`]: `https` on port 443 to a global
/// host. For a base the user typed that points at their own network,
/// use [`validate_base_url_with_class`] with
/// [`TrustClass::ConfirmedLocal`] after the explicit local grant (see
/// `url_requires_local_grant`). Embedded credentials, query strings,
/// and fragments are always rejected; a path prefix is allowed —
/// configurable addons encode their configuration there.
pub fn validate_base_url(raw: &str) -> Result<Url, AddonError> {
    validate_base_url_with_class(raw, TrustClass::Public)
}

/// [`validate_base_url`] under an explicit trust class.
pub fn validate_base_url_with_class(raw: &str, class: TrustClass) -> Result<Url, AddonError> {
    let mut url = validate_egress_url_str(raw.trim(), class)
        .map_err(|e| AddonError::InvalidBaseUrl(redact_text(&e.to_string())))?;
    if url.query().is_some() || url.fragment().is_some() {
        return Err(AddonError::InvalidBaseUrl(
            "query strings and fragments are not allowed".into(),
        ));
    }
    // Normalize: drop a trailing manifest.json and trailing slashes so the
    // builders below can append path segments uniformly.
    let path = url.path().trim_end_matches('/').to_owned();
    let path = path
        .strip_suffix("/manifest.json")
        .map(str::to_owned)
        .unwrap_or(path);
    url.set_path(&path);
    Ok(url)
}

/// Percent-encode one path segment. Unreserved characters plus the
/// sub-delims and `:`/`@` that legitimately appear in protocol IDs
/// (e.g. episode IDs `tt0108778:1:1`) pass through; everything else —
/// notably `/`, `?`, `#`, `%`, and whitespace — is encoded so an ID can
/// never break out of its segment.
fn encode_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'.'
            | b'_'
            | b'~'
            | b'!'
            | b'$'
            | b'&'
            | b'\''
            | b'('
            | b')'
            | b'*'
            | b'+'
            | b','
            | b';'
            | b'='
            | b':'
            | b'@' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Percent-encode an extra-argument key or value. Stricter than a path
/// segment: `&` and `=` are encoded so a search string cannot inject
/// additional extra arguments.
fn encode_extra_component(component: &str) -> String {
    let mut out = String::with_capacity(component.len());
    for byte in component.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// [`encode_segment`] for a segment that stands alone between
/// slashes: a bare `.`/`..` must not reach `Url::set_path`, which
/// normalizes dot segments away and escapes the resource namespace
/// (`/TOKEN/catalog/../top.json` -> `/TOKEN/top.json`). Percent-
/// encoding the dots does not help — WHATWG URL parsing treats
/// `%2E%2E` (and `.%2E`, `%2E.`) as a dot segment too — so dot
/// segments become a sentinel that no decoding layer can turn back
/// into traversal; the addon simply will not match it. Manifest
/// validation refuses dot segments outright; this covers values
/// that never passed it (direct builder calls, legacy manifests).
fn encode_path_segment(segment: &str) -> String {
    match segment {
        "." => "_dot_".to_owned(),
        ".." => "_dotdot_".to_owned(),
        _ => encode_segment(segment),
    }
}

fn resource_url(base: &Url, resource: &str, kind: &str, id: &str, extras: &[(&str, &str)]) -> Url {
    let mut url = base.clone();
    let prefix = url.path().trim_end_matches('/');
    // The id segment stands alone only when extras follow it;
    // otherwise `.json` is appended (`..` -> `...json`, not a dot
    // segment), so plain encoding preserves that spelling.
    let id_segment = if extras.is_empty() {
        encode_segment(id)
    } else {
        encode_path_segment(id)
    };
    let mut path = format!(
        "{prefix}/{}/{}/{}",
        encode_segment(resource),
        encode_path_segment(kind),
        id_segment
    );
    if !extras.is_empty() {
        let joined = extras
            .iter()
            .map(|(k, v)| {
                format!(
                    "{}={}",
                    encode_extra_component(k),
                    encode_extra_component(v)
                )
            })
            .collect::<Vec<_>>()
            .join("&");
        path.push('/');
        path.push_str(&joined);
    }
    path.push_str(".json");
    url.set_path(&path);
    url
}

/// `GET {base}/manifest.json`
pub fn manifest_url(base: &Url) -> Url {
    let mut url = base.clone();
    let prefix = url.path().trim_end_matches('/').to_owned();
    url.set_path(&format!("{prefix}/manifest.json"));
    url
}

/// `GET {base}/catalog/{type}/{id}[/{extra}].json`
///
/// `extras` are ordered `(key, value)` pairs such as
/// `("search", "game of thrones")`, `("genre", "Drama")`, `("skip", "100")`.
pub fn catalog_url(base: &Url, kind: &str, id: &str, extras: &[(&str, &str)]) -> Url {
    resource_url(base, "catalog", kind, id, extras)
}

/// `GET {base}/meta/{type}/{id}.json`
pub fn meta_url(base: &Url, kind: &str, id: &str) -> Url {
    resource_url(base, "meta", kind, id, &[])
}

/// `GET {base}/stream/{type}/{id}.json` (`id` is a video ID for episodes).
pub fn stream_url(base: &Url, kind: &str, id: &str) -> Url {
    resource_url(base, "stream", kind, id, &[])
}

/// `GET {base}/subtitles/{type}/{id}.json`
pub fn subtitles_url(base: &Url, kind: &str, id: &str) -> Url {
    resource_url(base, "subtitles", kind, id, &[])
}

/// Subtitles with extra arguments (e.g. `videoID`, `videoSize`).
pub fn subtitles_url_with_extra(base: &Url, kind: &str, id: &str, extras: &[(&str, &str)]) -> Url {
    resource_url(base, "subtitles", kind, id, extras)
}

/// The hardened addon HTTP client, as an opaque wrapper (A1).
///
/// The inner `reqwest::Client` — filtering DNS resolver, per-hop
/// redirect egress re-check, `referer(false)`, `no_proxy()`,
/// decompression pinned off — is private, and there is deliberately
/// no constructor from a caller-supplied client, no `Deref`, and no
/// accessor for the inner client. The only way to obtain one is
/// `build_client_for` / `build_client_for_base` (or [`build_client`]
/// for public traffic), so `fetch_json*` / `fetch_manifest*` can
/// never be paired with a default-policy client that would honor
/// environment proxies or follow redirects through loopback/LAN
/// intermediates before the final-origin check fires. The trust
/// class the client was built for travels with it, and a fetch
/// requesting a different class is refused before dialing
/// ([`AddonError::ClientTrustClassMismatch`]).
#[derive(Clone)]
pub struct AddonClient {
    inner: reqwest::Client,
    class: TrustClass,
    scope: ClientScope,
}

/// Which initial URLs an [`AddonClient`] may dial (T16-1). The
/// redirect/DNS policy cannot refuse an IP-literal *initial* URL,
/// so the client itself validates it — egress safety must not rest
/// on every caller remembering to validate first.
#[derive(Clone)]
pub(crate) enum ClientScope {
    /// Generic per-class client (`build_client_for`): initial URLs
    /// must pass that trust class. A generic confirmed-local client
    /// is a caller-asserted grant; prefer a base-scoped client.
    Class,
    /// Per-addon client (`build_client_for_base`): initial URLs
    /// must be same-origin with the base (inheriting its grant) or
    /// pass the public policy — another LAN/loopback origin is
    /// refused pre-dial even under `ConfirmedLocal`.
    Base(Url),
    /// Artwork client with the explicit loopback opt-in
    /// (`build_client_for_public_or_loopback_artwork`, image-cache
    /// dev fixtures): public policy, or plain http(s) to a
    /// loopback host with no credentials. Nothing else widens.
    PublicOrLoopback,
}

impl AddonClient {
    /// Wrap a client built by the egress builders. Crate-private:
    /// outside callers cannot mint an `AddonClient` around an
    /// arbitrary `reqwest::Client`.
    pub(crate) fn from_hardened(
        inner: reqwest::Client,
        class: TrustClass,
        scope: ClientScope,
    ) -> Self {
        Self {
            inner,
            class,
            scope,
        }
    }

    /// The trust class this client's egress policy enforces.
    pub fn trust_class(&self) -> TrustClass {
        self.class
    }

    /// Validate an initial URL against this client's scope.
    fn validate_initial(&self, url: &Url) -> Result<(), AddonError> {
        match &self.scope {
            ClientScope::Class => validate_egress_url(url, self.class)?,
            ClientScope::Base(base) => {
                if self.class == TrustClass::Public {
                    // A public client never inherits a local grant,
                    // whatever base it was built beside.
                    validate_egress_url(url, TrustClass::Public)?;
                } else {
                    validate_addon_supplied_url(url.as_str(), Some(base))?;
                }
            }
            ClientScope::PublicOrLoopback => {
                if let Err(public_error) = validate_egress_url(url, TrustClass::Public) {
                    let loopback = matches!(url.scheme(), "http" | "https")
                        && url.username().is_empty()
                        && url.password().is_none()
                        && match url.host() {
                            Some(Host::Ipv4(ip)) => ip.is_loopback(),
                            Some(Host::Ipv6(ip)) => ip.is_loopback(),
                            Some(Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
                            None => false,
                        };
                    if !loopback {
                        return Err(public_error.into());
                    }
                }
            }
        }
        Ok(())
    }

    /// Start a GET through the hardened client, for the streaming
    /// callers (artwork, subtitles) that cannot use `fetch_json*`'s
    /// JSON body handling. The initial URL is validated against
    /// this client's scope (T16-1) and the redirect/DNS/proxy
    /// policy applies to every hop; an off-policy initial URL is
    /// refused before any dialing.
    pub fn get(&self, url: Url) -> Result<reqwest::RequestBuilder, AddonError> {
        self.validate_initial(&url)?;
        Ok(self.inner.get(url))
    }

    fn ensure_class(&self, requested: TrustClass) -> Result<(), AddonError> {
        if self.class == requested {
            Ok(())
        } else {
            Err(AddonError::ClientTrustClassMismatch {
                client_class: self.class,
                requested_class: requested,
            })
        }
    }
}

impl fmt::Debug for AddonClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never expose the inner client; the class is the only
        // diagnostic a log line needs.
        f.debug_struct("AddonClient")
            .field("class", &self.class)
            .finish_non_exhaustive()
    }
}

/// Build the shared HTTP client for public addon traffic. Equivalent
/// to `build_client_for(TrustClass::Public)`. For a confirmed-local
/// addon use `build_client_for_base` so the grant stays scoped to
/// that base.
pub fn build_client() -> Result<AddonClient, AddonError> {
    build_client_for(TrustClass::Public)
}

/// Fetch and decode a JSON addon response under
/// [`TrustClass::Public`]. See [`fetch_json_with_class`].
pub async fn fetch_json<T: DeserializeOwned>(
    client: &AddonClient,
    url: &Url,
) -> Result<T, AddonError> {
    fetch_json_with_class(client, url, TrustClass::Public).await
}

/// Fetch and decode a JSON addon response, enforcing the egress
/// policy for `class` on the initial URL (the client's redirect
/// policy re-checks every hop), requiring the final URL after
/// redirects to stay on the initial origin — cross-origin JSON redirects
/// would let another origin serve content cached under this addon's
/// identity — and enforcing [`MAX_RESPONSE_BYTES`] while streaming
/// the body. `client` must have been built for `class`
/// ([`AddonClient`] makes any other pairing unrepresentable or
/// refused), so DNS answers are always filtered for the same class.
pub async fn fetch_json_with_class<T: DeserializeOwned>(
    client: &AddonClient,
    url: &Url,
    class: TrustClass,
) -> Result<T, AddonError> {
    fetch_json_inner(client, url, class, None, &[], None).await
}

/// [`fetch_json_with_class`] with a caller-chosen per-request
/// timeout (fan-out callers use a shorter budget for stream/subtitle
/// addons than for manifests). The timeout covers connect, redirects,
/// and body streaming; dropping the future cancels the request.
pub async fn fetch_json_with_timeout<T: DeserializeOwned>(
    client: &AddonClient,
    url: &Url,
    class: TrustClass,
    timeout: Duration,
) -> Result<T, AddonError> {
    fetch_json_inner(client, url, class, Some(timeout), &[], None).await
}

/// A request to a documented web API: like [`fetch_json_with_timeout`],
/// with the headers that API asks for, and a JSON body for `POST`.
/// Redirects to another origin are refused, so a key never leaves it.
pub async fn fetch_api_json<T: DeserializeOwned>(
    client: &AddonClient,
    url: &Url,
    class: TrustClass,
    timeout: Duration,
    headers: &[(&str, &str)],
    body: Option<String>,
) -> Result<T, AddonError> {
    fetch_json_inner(client, url, class, Some(timeout), headers, body).await
}

/// May a JSON response's final URL stand in for the initial URL?
/// Same origin (scheme/host/port), or the canonical http:80 ->
/// https:443 same-host upgrade. Anything else — including same
/// host on a different port/scheme (S2) — is another origin
/// serving content under this addon's identity.
fn json_final_origin_allowed(initial: &Url, final_url: &Url) -> bool {
    if initial.scheme() == final_url.scheme()
        && initial.host_str() == final_url.host_str()
        && initial.port_or_known_default() == final_url.port_or_known_default()
    {
        return true;
    }
    initial.scheme() == "http"
        && initial.port_or_known_default() == Some(80)
        && final_url.scheme() == "https"
        && final_url.port_or_known_default() == Some(443)
        && initial.host_str() == final_url.host_str()
}

async fn fetch_json_inner<T: DeserializeOwned>(
    client: &AddonClient,
    url: &Url,
    class: TrustClass,
    timeout: Option<Duration>,
    headers: &[(&str, &str)],
    body: Option<String>,
) -> Result<T, AddonError> {
    client.ensure_class(class)?;
    // Scope, not just class (T16-1): a base-scoped confirmed-local
    // client may not fetch JSON from another local origin.
    client.validate_initial(url)?;
    let mut request = match body {
        Some(body) => client
            .inner
            .post(url.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body),
        None => client.inner.get(url.clone()),
    };
    for (name, value) in headers {
        let mut value = reqwest::header::HeaderValue::from_str(value)
            .map_err(|_| AddonError::InvalidBaseUrl("malformed request header".into()))?;
        value.set_sensitive(true);
        request = request.header(*name, value);
    }
    if let Some(timeout) = timeout {
        request = request.timeout(timeout);
    }
    let mut response = request.send().await?;
    if !json_final_origin_allowed(url, response.url()) {
        return Err(EgressError::CrossHostRedirect {
            from: redact_host(url.host_str().unwrap_or_default()),
            to: redact_host(response.url().host_str().unwrap_or_default()),
        }
        .into());
    }
    if !response.status().is_success() {
        return Err(AddonError::HttpStatus(response.status().as_u16()));
    }
    if response
        .content_length()
        .is_some_and(|len| len > MAX_RESPONSE_BYTES as u64)
    {
        return Err(AddonError::ResponseTooLarge);
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let capacity = response
        .content_length()
        .map_or(0, |len| (len as usize).min(MAX_RESPONSE_BYTES));
    let mut body: Vec<u8> = Vec::with_capacity(capacity);
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(AddonError::ResponseTooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    parse_json_body(&body, content_type.as_deref())
}

/// Decode an addon JSON body directly into `T` from the byte slice
/// (no intermediate `Value` tree; the salvage deserializers in
/// `types.rs` stream and budget their arrays, A3 — decoding as
/// `serde_json::Value` first would defeat that and re-walk the whole
/// tree on conversion). Rejects clearly non-JSON content types
/// (an HTML captive-portal/WAF page served with 200 is not an addon
/// response; the error says so instead of a bare serde failure).
/// Missing/generic types (`text/plain`, `application/octet-stream`)
/// are tolerated — real addons mislabel — and a UTF-8 BOM, which
/// some proxies prepend, is stripped.
fn parse_json_body<T: DeserializeOwned>(
    body: &[u8],
    content_type: Option<&str>,
) -> Result<T, AddonError> {
    if let Some(content_type) = content_type {
        let essence = content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let clearly_not_json = essence.starts_with("image/")
            || essence.starts_with("video/")
            || essence.starts_with("audio/")
            || matches!(
                essence.as_str(),
                "text/html" | "application/xhtml+xml" | "application/xml" | "text/xml"
            );
        if clearly_not_json {
            return Err(AddonError::InvalidJson(format!(
                "unexpected content-type {}",
                redact_text(&essence)
            )));
        }
    }
    let body = body.strip_prefix(b"\xef\xbb\xbf").unwrap_or(body);
    if body.iter().all(|b| b.is_ascii_whitespace()) {
        return Err(AddonError::InvalidJson("empty response body".into()));
    }
    Ok(serde_json::from_slice(body)?)
}

/// Fetch, size-limit, decode, and validate an addon's manifest under
/// [`TrustClass::Public`]. See [`fetch_manifest_with_class`].
pub async fn fetch_manifest(client: &AddonClient, base: &Url) -> Result<Manifest, AddonError> {
    fetch_manifest_with_class(client, base, TrustClass::Public).await
}

/// [`fetch_manifest`] under an explicit trust class; the manifest is
/// validated for that base (logo/background scoped to the base
/// origin or public, T16-2).
pub async fn fetch_manifest_with_class(
    client: &AddonClient,
    base: &Url,
    class: TrustClass,
) -> Result<Manifest, AddonError> {
    let manifest: Manifest = fetch_json_with_class(client, &manifest_url(base), class).await?;
    manifest.validate_for_base(base, class)?;
    tracing::debug!(addon = %redact_text(&manifest.id), version = %redact_text(&manifest.version), "fetched addon manifest");
    Ok(manifest)
}

/// How Chez Haruo may use a stream in the MVP. Manual `Debug`
/// redacts the (possibly signed) URL (S4).
#[derive(Clone, PartialEq, Eq)]
pub enum StreamClass {
    /// Direct media URL the player can open: `https`, global host,
    /// no credentials (or same-origin with a confirmed-local base
    /// under [`classify_stream_for`]).
    Playable(Url),
    /// Link to open in the user's browser (e.g. a licensed service
    /// page). Same egress gate as [`StreamClass::Playable`]; the UI
    /// must still show the destination host before opening.
    External(Url),
    /// Present in the UI as unavailable, with a reason.
    Unsupported(UnsupportedReason),
}

impl fmt::Debug for StreamClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Playable(url) => f
                .debug_tuple("Playable")
                .field(&redact_url(url.as_str()))
                .finish(),
            Self::External(url) => f
                .debug_tuple("External")
                .field(&redact_url(url.as_str()))
                .finish(),
            Self::Unsupported(reason) => f.debug_tuple("Unsupported").field(reason).finish(),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum UnsupportedReason {
    /// `infoHash` streams need a torrent engine, which the MVP does
    /// not ship; Chez Haruo only plays content from sources the user
    /// is authorized to use, so peer-to-peer sources are not offered.
    Torrent,
    /// `ytId` streams need a YouTube playback path, not in the MVP.
    YouTube,
    /// No recognized source field was set.
    MissingSource,
    /// A source field was set but is not a parseable URL. Stored
    /// redacted: the raw value may embed a config token.
    InvalidUrl(String),
    /// A URL with a scheme the MVP player policy refuses (ftp, rtmp, …).
    UnsupportedScheme(String),
    /// An http(s) URL refused by the egress policy: plaintext remote,
    /// loopback/LAN/metadata target, embedded credentials, non-443
    /// public port, local hostname, numeric-host spelling, …
    Egress(EgressError),
}

impl fmt::Debug for UnsupportedReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Redact string payloads so Debug cannot print a config token
        // embedded in an addon-supplied URL.
        match self {
            Self::Torrent => f.write_str("Torrent"),
            Self::YouTube => f.write_str("YouTube"),
            Self::MissingSource => f.write_str("MissingSource"),
            Self::InvalidUrl(value) => f
                .debug_tuple("InvalidUrl")
                .field(&redact_text(value))
                .finish(),
            Self::UnsupportedScheme(scheme) => f
                .debug_tuple("UnsupportedScheme")
                .field(&redact_text(scheme))
                .finish(),
            Self::Egress(error) => f.debug_tuple("Egress").field(error).finish(),
        }
    }
}

/// Gate one addon-supplied URL string for playback/external/subtitle
/// use. Non-http(s) schemes keep their dedicated reason; everything
/// else goes through the egress policy for the applicable class.
fn gate_addon_url(raw: &str, confirmed_local_base: Option<&Url>) -> Result<Url, UnsupportedReason> {
    let raw = raw.trim();
    let parsed = Url::parse(raw).map_err(|_| UnsupportedReason::InvalidUrl(redact_text(raw)))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(UnsupportedReason::UnsupportedScheme(
            parsed.scheme().to_owned(),
        ));
    }
    validate_addon_supplied_url(raw, confirmed_local_base).map_err(UnsupportedReason::Egress)
}

/// Classify a stream for playback under the public egress gate:
/// `Playable`/`External` only for `https` URLs to global hosts with
/// no credentials. Plaintext-remote, loopback/LAN/metadata, and
/// credentialed URLs are `Unsupported` with the egress reason.
/// Priority follows the protocol's "exactly one source field" rule,
/// with direct URLs preferred when an addon (incorrectly) sends
/// several — but a source that fails its gate does not shadow the
/// next one: classification falls through `url` → `externalUrl` →
/// `infoHash` → `ytId`, so a broken/private `url` cannot hide a
/// valid external link. When every present URL source fails, the
/// first (`url`) reason is reported so diagnostics do not regress.
pub fn classify_stream(stream: &Stream) -> StreamClass {
    classify_stream_for(stream, None)
}

/// [`classify_stream`] for a confirmed-local addon: a stream URL
/// same-origin with `confirmed_local_base` inherits the grant (local
/// streaming servers work); cross-origin URLs still face the public
/// gate, and `externalUrl` always faces the public gate — it leaves
/// the app for the user's browser.
pub fn classify_stream_for(stream: &Stream, confirmed_local_base: Option<&Url>) -> StreamClass {
    // Empty/whitespace source fields are absent, not sources: an
    // addon emitting `"url": ""` alongside a real `externalUrl`
    // must not shadow it (payload normalization for buggy addons).
    fn present(field: &Option<String>) -> Option<&str> {
        field.as_deref().map(str::trim).filter(|v| !v.is_empty())
    }
    // First gate failure wins the diagnostic slot; later sources are
    // still tried (fallthrough), they just do not replace the reason
    // if they fail too.
    let mut first_reason: Option<UnsupportedReason> = None;
    if let Some(raw) = present(&stream.url) {
        match gate_addon_url(raw, confirmed_local_base) {
            Ok(url) => return StreamClass::Playable(url),
            Err(reason) => first_reason = Some(reason),
        }
    }
    if let Some(raw) = present(&stream.external_url) {
        // Always the public gate, even on fallthrough from a
        // confirmed-local `url`: the link leaves the app.
        match gate_addon_url(raw, None) {
            Ok(url) => return StreamClass::External(url),
            Err(reason) => {
                first_reason.get_or_insert(reason);
            }
        }
    }
    if present(&stream.info_hash).is_some() {
        return StreamClass::Unsupported(UnsupportedReason::Torrent);
    }
    if present(&stream.yt_id).is_some() {
        return StreamClass::Unsupported(UnsupportedReason::YouTube);
    }
    StreamClass::Unsupported(first_reason.unwrap_or(UnsupportedReason::MissingSource))
}

/// Gate a subtitle URL for fetching through the hardened client:
/// same public egress policy as streams. Subtitle URLs must never be
/// handed to the player to fetch itself.
pub fn classify_subtitle(subtitle: &Subtitle) -> Result<Url, UnsupportedReason> {
    classify_subtitle_for(subtitle, None)
}

/// [`classify_subtitle`] for a confirmed-local addon (same-origin
/// subtitle URLs inherit the grant).
pub fn classify_subtitle_for(
    subtitle: &Subtitle,
    confirmed_local_base: Option<&Url>,
) -> Result<Url, UnsupportedReason> {
    gate_addon_url(&subtitle.url, confirmed_local_base)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(json: &str) -> Stream {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn stream_gate_refuses_non_global_and_plaintext() {
        // V9: scheme-only classification used to call all of these
        // Playable/External.
        for (json, why) in [
            (
                r#"{"url":"http://cdn.example.org/movie.mkv"}"#,
                "plaintext remote",
            ),
            (
                r#"{"url":"https://169.254.169.254/latest/meta-data"}"#,
                "metadata",
            ),
            (r#"{"url":"https://192.168.1.10/movie.mkv"}"#, "LAN"),
            (r#"{"url":"http://127.0.0.1:11470/movie.mkv"}"#, "loopback"),
            (
                r#"{"url":"https://user:pass@cdn.example.org/movie.mkv"}"#,
                "credentials",
            ),
            (
                r#"{"url":"https://cdn.example.org:8443/movie.mkv"}"#,
                "non-443 port",
            ),
            (r#"{"url":"https://2130706433/movie.mkv"}"#, "numeric host"),
            (
                r#"{"externalUrl":"http://127.0.0.1:7000/watch"}"#,
                "loopback external",
            ),
            (
                r#"{"externalUrl":"http://service.example.org/watch"}"#,
                "plaintext external",
            ),
        ] {
            assert!(
                matches!(
                    classify_stream(&stream(json)),
                    StreamClass::Unsupported(UnsupportedReason::Egress(_))
                ),
                "{why} must be Unsupported with an egress reason"
            );
        }
        assert!(matches!(
            classify_stream(&stream(r#"{"url":"https://cdn.example.org/movie.mkv"}"#)),
            StreamClass::Playable(_)
        ));
        assert!(matches!(
            classify_stream(&stream(
                r#"{"externalUrl":"https://service.example.org/watch/1"}"#
            )),
            StreamClass::External(_)
        ));
    }

    #[test]
    fn stream_gate_confirmed_local_same_origin_only() {
        let base = Url::parse("http://127.0.0.1:7000").unwrap();
        let local = stream(r#"{"url":"http://127.0.0.1:7000/movie.mkv"}"#);
        assert!(matches!(
            classify_stream_for(&local, Some(&base)),
            StreamClass::Playable(_)
        ));
        // Same addon, different LAN host: still refused.
        let other_lan = stream(r#"{"url":"http://192.168.1.10/movie.mkv"}"#);
        assert!(matches!(
            classify_stream_for(&other_lan, Some(&base)),
            StreamClass::Unsupported(UnsupportedReason::Egress(_))
        ));
        // externalUrl never inherits the local grant.
        let external = stream(r#"{"externalUrl":"http://127.0.0.1:7000/watch"}"#);
        assert!(matches!(
            classify_stream_for(&external, Some(&base)),
            StreamClass::Unsupported(UnsupportedReason::Egress(_))
        ));
    }

    #[test]
    fn stream_gate_bad_url_falls_through_without_widening_local_grant() {
        let base = Url::parse("http://127.0.0.1:7000").unwrap();
        // Cross-origin `url` fails the gate; the good public
        // externalUrl is reached instead of being shadowed.
        let s = stream(
            r#"{"url":"http://192.168.1.10/movie.mkv",
                "externalUrl":"https://service.example.org/watch"}"#,
        );
        assert!(matches!(
            classify_stream_for(&s, Some(&base)),
            StreamClass::External(_)
        ));
        // Fallthrough does not widen the grant: a same-origin
        // externalUrl still faces the public gate and fails, and the
        // reported reason stays the `url` one.
        let s = stream(
            r#"{"url":"http://192.168.1.10/movie.mkv",
                "externalUrl":"http://127.0.0.1:7000/watch"}"#,
        );
        let url_only = stream(r#"{"url":"http://192.168.1.10/movie.mkv"}"#);
        assert_eq!(
            classify_stream_for(&s, Some(&base)),
            classify_stream_for(&url_only, Some(&base))
        );
    }

    #[test]
    fn addon_error_display_and_debug_contain_no_config_token() {
        // F2: every variant that can carry a URL/string payload must
        // format without the token, even when constructed directly
        // with a raw token URL (redaction at construction is the
        // first line; Display/Debug redaction is the second).
        const TOKEN: &str = "SECRETTOKEN1234567890abcdefXYZ";
        let token_url = format!("https://addons.example.org/{TOKEN}/catalog/movie/top.json");
        let errors = [
            AddonError::InvalidManifestUrl {
                field: "logo",
                value: format!("https://addons.example.org/{TOKEN}/logo.png"),
            },
            AddonError::InvalidBaseUrl(format!("bad base {token_url}")),
            AddonError::InvalidJson(format!("expected value near {token_url}")),
            AddonError::DuplicateCatalog {
                kind: "movie".into(),
                id: TOKEN.into(),
            },
            AddonError::EmptyCatalogField {
                kind: "movie".into(),
                id: TOKEN.into(),
            },
        ];
        for error in &errors {
            assert!(
                !error.to_string().contains(TOKEN),
                "Display leaked token: {error}"
            );
            assert!(
                !format!("{error:?}").contains(TOKEN),
                "Debug leaked token: {error:?}"
            );
        }
        // Diagnosis survives: host and protocol shape still shown.
        let error = AddonError::InvalidBaseUrl(format!("bad base {token_url}"));
        assert!(error.to_string().contains("addons.example.org"), "{error}");
        assert!(
            error.to_string().contains("/catalog/movie/top.json"),
            "{error}"
        );
    }

    #[test]
    fn s2_json_final_origin_must_match() {
        let ok = |a: &str, b: &str| {
            json_final_origin_allowed(&Url::parse(a).unwrap(), &Url::parse(b).unwrap())
        };
        assert!(ok(
            "https://addon.example.org:8443/manifest.json",
            "https://addon.example.org:8443/other.json"
        ));
        assert!(ok(
            "http://nas.local/manifest.json",
            "https://nas.local/other.json"
        ));
        // Same host, different port/scheme: another origin (S2).
        assert!(!ok(
            "https://addon.example.org:8443/manifest.json",
            "https://addon.example.org/manifest.json"
        ));
        assert!(!ok(
            "http://nas.local:7000/manifest.json",
            "https://nas.local/admin/"
        ));
        assert!(!ok(
            "https://addon.example.org/manifest.json",
            "https://cdn.example.net/manifest.json"
        ));
        assert!(!ok(
            "https://nas.local/manifest.json",
            "http://nas.local/manifest.json"
        ));
    }

    #[test]
    fn manifest_url_error_stores_redacted_value() {
        // F2 at construction: a token-carrying logo that fails egress
        // is stored redacted, not merely formatted redacted.
        const TOKEN: &str = "SECRETTOKEN1234567890abcdefXYZ";
        let manifest: Manifest = serde_json::from_str(&format!(
            r#"{{"id":"org.example.logo","version":"1.0.0","name":"Logo",
                "resources":["catalog"],"types":["movie"],"catalogs":[],
                "logo":"https://127.0.0.1/{TOKEN}/logo.png"}}"#
        ))
        .unwrap();
        match manifest.validate() {
            Err(AddonError::InvalidManifestUrl { field, value }) => {
                assert_eq!(field, "logo");
                assert!(!value.contains(TOKEN), "stored value leaked: {value}");
                assert!(value.contains("127.0.0.1"), "{value}");
            }
            other => panic!("expected InvalidManifestUrl, got {other:?}"),
        }
    }

    #[test]
    fn unsupported_reason_debug_contains_no_config_token() {
        const TOKEN: &str = "SECRETTOKEN1234567890abcdefXYZ";
        // Unparseable stream URL embedding a bare token.
        let sub = Subtitle {
            id: "1".into(),
            url: format!("ht tp://cdn.example.org/{TOKEN}/en.srt"),
            lang: "eng".into(),
            label: None,
            encoding: None,
            fps_milli: None,
            release_name: None,
            subtitle_file_name: None,
        };
        let reason = classify_subtitle(&sub).unwrap_err();
        assert!(
            !format!("{reason:?}").contains(TOKEN),
            "Debug leaked token: {reason:?}"
        );
        // Directly constructed variant formats redacted too.
        let reason =
            UnsupportedReason::InvalidUrl(format!("https://cdn.example.org/{TOKEN}/en.srt"));
        assert!(!format!("{reason:?}").contains(TOKEN), "{reason:?}");
    }

    #[test]
    fn subtitle_gate() {
        let ok: Subtitle = serde_json::from_str(
            r#"{"id":"1","url":"https://cdn.example.org/en.srt","lang":"eng"}"#,
        )
        .unwrap();
        assert!(classify_subtitle(&ok).is_ok());
        for raw in [
            "http://cdn.example.org/en.srt",
            "https://127.0.0.1/en.srt",
            "https://user:pass@cdn.example.org/en.srt",
        ] {
            let sub = Subtitle {
                id: "1".into(),
                url: raw.into(),
                lang: "eng".into(),
                label: None,
                encoding: None,
                fps_milli: None,
                release_name: None,
                subtitle_file_name: None,
            };
            assert!(
                matches!(classify_subtitle(&sub), Err(UnsupportedReason::Egress(_))),
                "{raw} refused"
            );
        }
    }
}

#[cfg(test)]
mod chaos_tests {
    use super::*;

    fn stream(json: &str) -> Stream {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn classify_trims_and_skips_empty_source_fields() {
        // Whitespace-padded playable URL (addons emit these).
        assert!(matches!(
            classify_stream(&stream(
                r#"{"url":"  https://cdn.example.org/movie.mkv  "}"#
            )),
            StreamClass::Playable(_)
        ));
        // Empty url must not shadow a real externalUrl / infoHash.
        assert!(matches!(
            classify_stream(&stream(
                r#"{"url":"","externalUrl":"https://service.example.org/watch/1"}"#
            )),
            StreamClass::External(_)
        ));
        assert_eq!(
            classify_stream(&stream(r#"{"url":"   ","infoHash":"abc123"}"#)),
            StreamClass::Unsupported(UnsupportedReason::Torrent)
        );
        // Empty infoHash/ytId are not sources.
        assert_eq!(
            classify_stream(&stream(r#"{"infoHash":"","ytId":""}"#)),
            StreamClass::Unsupported(UnsupportedReason::MissingSource)
        );
        // Subtitle URL whitespace is trimmed before gating.
        let sub = Subtitle {
            id: "1".into(),
            url: " https://cdn.example.org/en.srt ".into(),
            lang: "eng".into(),
            label: None,
            encoding: None,
            fps_milli: None,
            release_name: None,
            subtitle_file_name: None,
        };
        assert!(classify_subtitle(&sub).is_ok());
    }

    #[test]
    fn classify_refuses_encoded_and_malformed_hosts() {
        // Percent-encoded host: a downstream player may decode
        // %31%32%37.0.0.1 to 127.0.0.1 even though reqwest would not.
        for raw in [
            "https://%31%32%37.0.0.1/movie.mkv",
            "https://cdn..example.org/movie.mkv",
            "https://.cdn.example.org/movie.mkv",
        ] {
            let s = stream(&format!(r#"{{"url":"{raw}"}}"#));
            assert!(
                matches!(classify_stream(&s), StreamClass::Unsupported(_)),
                "{raw} must be refused"
            );
        }
    }

    #[test]
    fn parse_json_body_content_type_bom_empty() {
        let ok: serde_json::Value =
            parse_json_body(b"{\"a\":1}", Some("application/json; charset=utf-8")).unwrap();
        assert_eq!(ok["a"], 1);
        // Mislabelled-but-JSON and BOM-prefixed bodies are tolerated.
        assert!(parse_json_body::<serde_json::Value>(b"{\"a\":1}", Some("text/plain")).is_ok());
        assert!(parse_json_body::<serde_json::Value>(b"\xef\xbb\xbf{\"a\":1}", None).is_ok());
        // HTML/image 200s (captive portal, WAF) are named as such.
        for ct in ["text/html", "image/png", "application/xml"] {
            match parse_json_body::<serde_json::Value>(b"<html>nope</html>", Some(ct)) {
                Err(AddonError::InvalidJson(msg)) => assert!(msg.contains(ct), "{msg}"),
                other => panic!("{ct}: expected InvalidJson, got {other:?}"),
            }
        }
        assert!(matches!(
            parse_json_body::<serde_json::Value>(b"  ", Some("application/json")),
            Err(AddonError::InvalidJson(_))
        ));
    }

    #[test]
    fn concurrent_classification_chaos() {
        // Gate3 shape at this layer: many addons' payloads classified
        // concurrently; malformed/unavailable entries never poison
        // the playable ones and nothing panics.
        let payloads: Vec<String> = (0..64)
            .map(|i| match i % 4 {
                0 => format!(r#"{{"url":"https://cdn{i}.example.org/m.mkv"}}"#),
                1 => r#"{"url":"https://169.254.169.254/latest/meta-data"}"#.into(),
                2 => r#"{"url":"::junk","name":"broken"}"#.into(),
                _ => r#"{"infoHash":"abc"}"#.into(),
            })
            .collect();
        let handles: Vec<_> = payloads
            .into_iter()
            .map(|json| {
                std::thread::spawn(move || {
                    let s: Stream = serde_json::from_str(&json).unwrap();
                    classify_stream(&s)
                })
            })
            .collect();
        let classes: Vec<StreamClass> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(
            classes
                .iter()
                .filter(|c| matches!(c, StreamClass::Playable(_)))
                .count(),
            16
        );
        assert_eq!(
            classes
                .iter()
                .filter(|c| matches!(c, StreamClass::Unsupported(_)))
                .count(),
            48
        );
    }

    #[test]
    fn stream_class_debug_redacts_signed_url_s4() {
        const SECRET: &str = "SECRETTOKEN1234567890abcdef";
        let class = classify_stream(&stream(&format!(
            r#"{{"url":"https://cdn.example.org/{SECRET}/movie.mkv?sig={SECRET}"}}"#
        )));
        assert!(matches!(class, StreamClass::Playable(_)));
        let debug = format!("{class:?}");
        assert!(!debug.contains(SECRET), "{debug}");
        assert!(debug.contains("cdn.example.org"), "{debug}");
    }
}

#[cfg(test)]
mod a1_a2_tests {
    use super::*;

    fn manifest_with(extra: &str) -> Manifest {
        serde_json::from_str(&format!(
            r#"{{"id":"org.example.a2","version":"1","name":"A2",
                "resources":["catalog"],"types":["movie"],"catalogs":[],
                {extra}}}"#
        ))
        .expect("fixture parses")
    }

    #[test]
    fn a2_config_contents_are_capped() {
        // Audit probe: every one of these validated Ok before A2.
        let big = "x".repeat(100_000);
        for (label, extra) in [
            (
                "huge key with NUL",
                format!(r#""config":[{{"key":"{big}\u0000","type":"text"}}]"#),
            ),
            (
                "huge title with bidi override",
                format!(r#""config":[{{"key":"k","type":"text","title":"{big}\u202e"}}]"#),
            ),
            (
                "huge type",
                format!(r#""config":[{{"key":"k","type":"{big}"}}]"#),
            ),
            (
                "huge default",
                format!(r#""config":[{{"key":"k","type":"text","default":"{big}"}}]"#),
            ),
            (
                "control char in small default",
                r#""config":[{"key":"k","type":"text","default":"a\u0000b"}]"#.to_owned(),
            ),
            (
                "too many options",
                format!(
                    r#""config":[{{"key":"k","type":"select","options":[{}]}}]"#,
                    vec![r#""o""#; 10_000].join(",")
                ),
            ),
            (
                "huge option",
                format!(r#""config":[{{"key":"k","type":"select","options":["{big}"]}}]"#),
            ),
            (
                "huge unknown subfield",
                format!(r#""config":[{{"key":"k","type":"text","future":"{big}"}}]"#),
            ),
            (
                "bidi in nested unknown subfield",
                r#""config":[{"key":"k","type":"text","future":{"x":["\u202e"]}}]"#.to_owned(),
            ),
        ] {
            let m = manifest_with(&extra);
            assert!(
                matches!(
                    m.validate(),
                    Err(AddonError::InvalidManifestField {
                        field: "config",
                        ..
                    })
                ),
                "{label} must be refused"
            );
        }
    }

    #[test]
    fn a2_addon_catalog_contents_are_capped() {
        let big = "x".repeat(100_000);
        for (label, extra) in [
            (
                "dot-segment type",
                r#""addonCatalogs":[{"type":"..","id":"top"}]"#.to_owned(),
            ),
            (
                "empty id",
                r#""addonCatalogs":[{"type":"movie","id":""}]"#.to_owned(),
            ),
            (
                "empty type",
                r#""addonCatalogs":[{"type":"","id":"top"}]"#.to_owned(),
            ),
            (
                "huge name with NUL",
                format!(r#""addonCatalogs":[{{"type":"movie","id":"top","name":"{big}\u0000"}}]"#),
            ),
            (
                "huge unknown subfield",
                format!(r#""addonCatalogs":[{{"type":"movie","id":"top","future":"{big}"}}]"#),
            ),
        ] {
            let m = manifest_with(&extra);
            assert!(
                matches!(
                    m.validate(),
                    Err(AddonError::InvalidManifestField {
                        field: "addonCatalogs",
                        ..
                    })
                ),
                "{label} must be refused"
            );
        }
    }

    #[test]
    fn a2_epg_provider_is_capped() {
        let big = "x".repeat(500_000);
        let m = manifest_with(&format!(r#""epgProvider":"{big}""#));
        assert!(matches!(
            m.validate(),
            Err(AddonError::InvalidManifestField {
                field: "epgProvider",
                ..
            })
        ));
        let m = manifest_with(r#""epgProvider":{"name":"a\u202eb"}"#);
        assert!(m.validate().is_err(), "bidi in epgProvider");
        // Legit shapes still pass.
        manifest_with(r#""epgProvider":true"#)
            .validate()
            .expect("bool epgProvider");
        manifest_with(r#""epgProvider":{"name":"Guide","url":"https://example.org/epg"}"#)
            .validate()
            .expect("small object epgProvider");
    }

    #[test]
    fn a2_retained_aggregate_is_capped_and_legit_config_passes() {
        // Each entry is individually under its per-value budget, but
        // 128 of them must not add up to unbounded retained bulk.
        let entries: Vec<String> = (0..128)
            .map(|i| {
                format!(
                    r#"{{"key":"k{i}","type":"text","default":"{}"}}"#,
                    "d".repeat(4_000)
                )
            })
            .collect();
        let m = manifest_with(&format!(r#""config":[{}]"#, entries.join(",")));
        assert!(m.validate().is_err(), "aggregate retained budget");

        // A realistic configurable manifest is untouched.
        manifest_with(
            r#""config":[
                 {"key":"apiKey","type":"password","title":"API key","required":true},
                 {"key":"quality","type":"select","title":"Quality",
                  "default":"hd","options":["sd","hd","uhd"]},
                 {"key":"note","type":"text","default":"line one\nline two"}],
               "addonCatalogs":[{"type":"movie","id":"other-top","name":"Other Top"}]"#,
        )
        .validate()
        .expect("legit retained fields validate");
    }

    fn manifest_catalogs(catalogs: &str) -> Manifest {
        serde_json::from_str(&format!(
            r#"{{"id":"org.example.hardening","version":"1","name":"H",
                "resources":["catalog"],"types":["movie"],
                "catalogs":[{catalogs}]}}"#
        ))
        .expect("fixture parses")
    }

    #[test]
    fn hardening_id_prefixes_and_types_reject_empty_duplicate_padded() {
        // An empty prefix matches every ID (`starts_with("")`), so a
        // declared `[""]` silently widens the addon to all IDs: the
        // single most dangerous manifest value. Whitespace-only and
        // padded entries never match the IDs/types they claim, and
        // duplicates are pure ambiguity in scope/fingerprint logic.
        for (label, extra) in [
            ("empty manifest prefix", r#""idPrefixes":[""]"#),
            ("blank manifest prefix", r#""idPrefixes":["  "]"#),
            ("padded manifest prefix", r#""idPrefixes":[" tt"]"#),
            ("duplicate manifest prefix", r#""idPrefixes":["tt","tt"]"#),
            ("empty manifest prefix list", r#""idPrefixes":[]"#),
        ] {
            assert!(
                manifest_with(extra).validate().is_err(),
                "{label} must be refused"
            );
        }
        for (label, resources, types) in [
            (
                "empty resource prefix",
                r#"[{"name":"stream","types":["movie"],"idPrefixes":[""]}]"#,
                r#"["movie"]"#,
            ),
            (
                "duplicate resource prefix",
                r#"[{"name":"stream","types":["movie"],"idPrefixes":["tt","tt"]}]"#,
                r#"["movie"]"#,
            ),
            (
                "empty resource prefix list",
                r#"[{"name":"stream","types":["movie"],"idPrefixes":[]}]"#,
                r#"["movie"]"#,
            ),
            (
                "empty resource type",
                r#"[{"name":"stream","types":[""],"idPrefixes":["tt"]}]"#,
                r#"["movie"]"#,
            ),
            (
                "duplicate resource type",
                r#"[{"name":"stream","types":["movie","movie"]}]"#,
                r#"["movie"]"#,
            ),
            (
                "empty resource type list",
                r#"[{"name":"stream","types":[]}]"#,
                r#"["movie"]"#,
            ),
            (
                "duplicate manifest type",
                r#"["catalog"]"#,
                r#"["movie","movie"]"#,
            ),
            ("padded manifest type", r#"["catalog"]"#, r#"[" movie"]"#),
        ] {
            let m: Manifest = serde_json::from_str(&format!(
                r#"{{"id":"org.example.h","version":"1","name":"H",
                    "resources":{resources},"types":{types},"catalogs":[]}}"#
            ))
            .expect("fixture parses");
            assert!(m.validate().is_err(), "{label} must be refused");
        }
    }

    #[test]
    fn hardening_catalog_extras_reject_empty_duplicate_and_bad_limit() {
        for (label, catalogs) in [
            (
                "empty extra name",
                r#"{"type":"movie","id":"top","extra":[{"name":""}]}"#,
            ),
            (
                "padded extra name",
                r#"{"type":"movie","id":"top","extra":[{"name":" search"}]}"#,
            ),
            (
                "duplicate extra name",
                r#"{"type":"movie","id":"top","extra":[
                    {"name":"search"},{"name":"search","isRequired":true}]}"#,
            ),
            (
                "empty extra option",
                r#"{"type":"movie","id":"top","extra":[
                    {"name":"genre","options":["Drama",""]}]}"#,
            ),
            (
                "duplicate extra option",
                r#"{"type":"movie","id":"top","extra":[
                    {"name":"genre","options":["Drama","Drama"]}]}"#,
            ),
            (
                "zero optionsLimit",
                r#"{"type":"movie","id":"top","extra":[
                    {"name":"genre","options":["Drama"],"optionsLimit":0}]}"#,
            ),
            (
                "optionsLimit above options",
                r#"{"type":"movie","id":"top","extra":[
                    {"name":"genre","options":["Drama"],"optionsLimit":2}]}"#,
            ),
            (
                "optionsLimit above cap",
                r#"{"type":"movie","id":"top","extra":[
                    {"name":"genre","optionsLimit":4294967295}]}"#,
            ),
            ("padded catalog id", r#"{"type":"movie","id":" top"}"#),
        ] {
            assert!(
                manifest_catalogs(catalogs).validate().is_err(),
                "{label} must be refused"
            );
        }
        // Same extra name in *different* catalogs is normal.
        manifest_catalogs(
            r#"{"type":"movie","id":"a","extra":[{"name":"search"}]},
               {"type":"movie","id":"b","extra":[
                   {"name":"search"},
                   {"name":"genre","options":["Drama","Comedy"],"optionsLimit":1}]}"#,
        )
        .validate()
        .expect("legit extras validate");
    }

    #[test]
    fn hardening_catalog_aggregates_are_capped() {
        // Per-catalog caps alone allow 256 catalogs x 32 extras x
        // 256 options: retained/fingerprinted/UI bulk far beyond any
        // legitimate addon, so totals are capped too.
        let extras: Vec<String> = (0..32)
            .map(|i| format!(r#"{{"name":"extra{i}"}}"#))
            .collect();
        let catalogs: Vec<String> = (0..33)
            .map(|i| {
                format!(
                    r#"{{"type":"movie","id":"c{i}","extra":[{}]}}"#,
                    extras.join(",")
                )
            })
            .collect();
        assert!(
            manifest_catalogs(&catalogs.join(",")).validate().is_err(),
            "aggregate extras must be refused"
        );

        let options: Vec<String> = (0..256).map(|i| format!(r#""o{i}""#)).collect();
        let catalogs: Vec<String> = (0..65)
            .map(|i| {
                format!(
                    r#"{{"type":"movie","id":"c{i}","extra":[
                        {{"name":"genre","options":[{}]}}]}}"#,
                    options.join(",")
                )
            })
            .collect();
        assert!(
            manifest_catalogs(&catalogs.join(",")).validate().is_err(),
            "aggregate extra options must be refused"
        );

        // Aggregate catalog text bytes, with counts well under caps.
        let fat_options: Vec<String> = (0..10)
            .map(|i| format!(r#""{}{i}""#, "x".repeat(250)))
            .collect();
        let catalogs: Vec<String> = (0..100)
            .map(|i| {
                format!(
                    r#"{{"type":"movie","id":"c{i}","name":"{}","extra":[
                        {{"name":"genre","options":[{}]}}]}}"#,
                    "n".repeat(512),
                    fat_options.join(",")
                )
            })
            .collect();
        assert!(
            manifest_catalogs(&catalogs.join(",")).validate().is_err(),
            "aggregate catalog bytes must be refused"
        );
    }

    #[test]
    fn hardening_config_and_addon_catalog_duplicates_rejected() {
        for (label, extra) in [
            (
                "duplicate config key",
                r#""config":[{"key":"apiKey","type":"password"},
                             {"key":"apiKey","type":"text"}]"#,
            ),
            ("empty config key", r#""config":[{"key":"","type":"text"}]"#),
            (
                "padded config key",
                r#""config":[{"key":" apiKey","type":"password"}]"#,
            ),
            (
                "empty config type",
                r#""config":[{"key":"apiKey","type":""}]"#,
            ),
            (
                "duplicate config option",
                r#""config":[{"key":"q","type":"select","options":["hd","hd"]}]"#,
            ),
            (
                "duplicate addon catalog",
                r#""addonCatalogs":[{"type":"movie","id":"top"},
                                     {"type":"movie","id":"top"}]"#,
            ),
        ] {
            assert!(
                manifest_with(extra).validate().is_err(),
                "{label} must be refused"
            );
        }
    }

    #[test]
    fn hardening_behavior_hints_are_bounded_bools_not_rejected() {
        // Hints are five typed bools; unknown subfields are dropped
        // at parse, never retained, so there is no oversized hint
        // payload to refuse. adult/p2p/configurationRequired are
        // install-disabled policy (service layer), not invalidity:
        // configurationRequired without configurable occurs in the
        // wild and must keep validating.
        let big = "x".repeat(100_000);
        let m = manifest_with(&format!(
            r#""behaviorHints":{{"adult":true,"p2p":true,
                "configurationRequired":true,"future":"{big}"}},
               "idPrefixes":["tt","tmdb:"]"#
        ));
        assert!(m.behavior_hints.adult && m.behavior_hints.configuration_required);
        m.validate().expect("bounded hints validate");
    }

    /// Poll a future once; the mismatch refusal must be ready
    /// immediately, i.e. before any dialing.
    fn poll_once<F: std::future::Future>(future: F) -> std::task::Poll<F::Output> {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let mut future = std::pin::pin!(future);
        future.as_mut().poll(&mut cx)
    }

    #[test]
    fn a1_addon_client_is_opaque_and_carries_trust_class() {
        // Constructible only through the hardened builders; the
        // class they were built for travels with the client.
        let public = build_client().expect("public client builds");
        assert_eq!(public.trust_class(), TrustClass::Public);
        let local = crate::egress::build_client_for(TrustClass::ConfirmedLocal)
            .expect("local client builds");
        assert_eq!(local.trust_class(), TrustClass::ConfirmedLocal);
        let base = Url::parse("http://127.0.0.1:7000").unwrap();
        let scoped = crate::egress::build_client_for_base(&base, TrustClass::ConfirmedLocal)
            .expect("base client builds");
        assert_eq!(scoped.clone().trust_class(), TrustClass::ConfirmedLocal);
        assert!(format!("{public:?}").contains("Public"));
    }

    #[test]
    fn a1_fetch_refuses_client_trust_class_mismatch_before_dialing() {
        let url = Url::parse("https://addon.example.org/manifest.json").unwrap();
        let public = build_client().unwrap();
        let local = crate::egress::build_client_for(TrustClass::ConfirmedLocal).unwrap();

        // A confirmed-local client must not be usable through the
        // public entry point, and vice versa: the pairing is
        // enforced, not conventional (A1).
        for poll in [
            poll_once(fetch_json::<serde_json::Value>(&local, &url)),
            poll_once(fetch_json_with_class::<serde_json::Value>(
                &public,
                &url,
                TrustClass::ConfirmedLocal,
            )),
            poll_once(fetch_json_with_timeout::<serde_json::Value>(
                &local,
                &url,
                TrustClass::Public,
                Duration::from_secs(1),
            )),
            poll_once(async {
                fetch_manifest_with_class(&public, &url, TrustClass::ConfirmedLocal)
                    .await
                    .map(|_| serde_json::Value::Null)
            }),
        ] {
            match poll {
                std::task::Poll::Ready(Err(AddonError::ClientTrustClassMismatch { .. })) => {}
                other => panic!("expected immediate mismatch refusal, got {other:?}"),
            }
        }
    }
}

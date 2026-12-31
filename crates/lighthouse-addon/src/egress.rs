//! Egress policy: which URLs Chez Haruo may dial, per trust class.
//!
//! Addons are untrusted. Every URL an addon supplies (artwork, stream,
//! subtitle, external link, redirect target) is [`TrustClass::Public`]:
//! `https` on port 443, no embedded credentials, and only globally
//! routable addresses — checked for IP literals at URL validation time
//! and for hostnames inside the DNS resolver, so the addresses that are
//! validated are the addresses that are dialed (no pre-resolve TOCTOU).
//!
//! The one exception is a base URL the *user typed* and explicitly
//! confirmed as local ([`TrustClass::ConfirmedLocal`]): `http` to
//! localhost/private/LAN names and non-443 ports are allowed for URLs
//! derived from that base. The grant is narrow: redirects out of a
//! confirmed-local addon may only land on public `https` targets or stay
//! on the same authority, and the resolver still filters non-global
//! answers for public-looking names, so a local addon cannot bounce the
//! client at other LAN hosts or cloud metadata endpoints.
//!
//! `IpAddr::is_global` is unstable, so the non-global ranges are a
//! hand-written table below. No new dependencies: DNS uses
//! `std::net::ToSocketAddrs` on a process-wide bounded worker pool
//! (F7), never a fresh thread per lookup.

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use url::{Host, Url};

use crate::redact::redact_host;

use crate::transport::{AddonClient, AddonError, ClientScope, MAX_REDIRECTS, REQUEST_TIMEOUT};

/// How much the origin of a URL is trusted for egress purposes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustClass {
    /// Addon-supplied URL (artwork, stream, subtitle, external,
    /// redirect target, or a public addon base). `https` only, port
    /// 443 or none, no credentials, global addresses only, no
    /// local/mDNS/single-label hostnames.
    Public,
    /// URL derived from a base the user typed themselves and, when it
    /// points at the local network, explicitly confirmed. `http` to
    /// localhost/private/LAN names and custom ports are allowed.
    /// Never use this class for a URL an addon supplied unless it is
    /// same-origin with the confirmed base (see
    /// [`class_for_addon_supplied_url`]).
    ConfirmedLocal,
}

/// Why a URL or resolved address was refused by the egress policy.
/// Messages deliberately carry at most a host name, never a full URL,
/// so config tokens in paths cannot leak through error strings.
#[derive(Clone, PartialEq, Eq)]
pub enum EgressError {
    MissingHost,
    UnsupportedScheme(String),
    CredentialsNotAllowed,
    PlaintextRemote,
    NonGlobalAddress(IpAddr),
    BlockedHostname(String),
    SingleLabelHostname(String),
    NumericHostname(String),
    PortNotAllowed(u16),
    TooManyRedirects,
    RedirectLoop,
    InvalidHostname(String),
    CrossHostRedirect { from: String, to: String },
    ResolvedNonGlobal(String),
}

// Manual Display/Debug (S3): host payloads may be token-subdomains
// (`<token>.addons.example.org`); formatting must mask token-like
// labels even when the variant was constructed with the raw host.
// Raw values remain available for matching/comparison only.
impl std::fmt::Display for EgressError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingHost => f.write_str("URL has no host"),
            Self::UnsupportedScheme(scheme) => {
                write!(f, "URL scheme `{}` is not allowed", redact_host(scheme))
            }
            Self::CredentialsNotAllowed => {
                f.write_str("credentials must not be embedded in the URL")
            }
            Self::PlaintextRemote => {
                f.write_str("plaintext http to a non-local host is not allowed")
            }
            Self::NonGlobalAddress(ip) => {
                write!(f, "address {ip} is not a global unicast address")
            }
            Self::BlockedHostname(host) => {
                write!(
                    f,
                    "hostname `{}` is a local-network name",
                    redact_host(host)
                )
            }
            Self::SingleLabelHostname(host) => {
                write!(
                    f,
                    "single-label hostname `{}` is not allowed",
                    redact_host(host)
                )
            }
            Self::NumericHostname(host) => write!(
                f,
                "numeric hostname `{}` is not a canonical dotted-quad IPv4 address",
                redact_host(host)
            ),
            Self::PortNotAllowed(port) => {
                write!(f, "port {port} is not allowed for public addon traffic")
            }
            Self::TooManyRedirects => f.write_str("too many redirects"),
            Self::RedirectLoop => f.write_str("redirect loop"),
            Self::InvalidHostname(host) => write!(
                f,
                "hostname `{}` is malformed (encoded or empty label)",
                redact_host(host)
            ),
            Self::CrossHostRedirect { from, to } => write!(
                f,
                "redirect from `{}` to a different host `{}` refused for JSON",
                redact_host(from),
                redact_host(to)
            ),
            Self::ResolvedNonGlobal(host) => write!(
                f,
                "host `{}` resolved only to non-global addresses",
                redact_host(host)
            ),
        }
    }
}

impl std::fmt::Debug for EgressError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Same shape as derived, host payloads redacted (S3).
        match self {
            Self::MissingHost => f.write_str("MissingHost"),
            Self::UnsupportedScheme(scheme) => f
                .debug_tuple("UnsupportedScheme")
                .field(&redact_host(scheme))
                .finish(),
            Self::CredentialsNotAllowed => f.write_str("CredentialsNotAllowed"),
            Self::PlaintextRemote => f.write_str("PlaintextRemote"),
            Self::NonGlobalAddress(ip) => f.debug_tuple("NonGlobalAddress").field(ip).finish(),
            Self::BlockedHostname(host) => f
                .debug_tuple("BlockedHostname")
                .field(&redact_host(host))
                .finish(),
            Self::SingleLabelHostname(host) => f
                .debug_tuple("SingleLabelHostname")
                .field(&redact_host(host))
                .finish(),
            Self::NumericHostname(host) => f
                .debug_tuple("NumericHostname")
                .field(&redact_host(host))
                .finish(),
            Self::PortNotAllowed(port) => f.debug_tuple("PortNotAllowed").field(port).finish(),
            Self::TooManyRedirects => f.write_str("TooManyRedirects"),
            Self::RedirectLoop => f.write_str("RedirectLoop"),
            Self::InvalidHostname(host) => f
                .debug_tuple("InvalidHostname")
                .field(&redact_host(host))
                .finish(),
            Self::CrossHostRedirect { from, to } => f
                .debug_struct("CrossHostRedirect")
                .field("from", &redact_host(from))
                .field("to", &redact_host(to))
                .finish(),
            Self::ResolvedNonGlobal(host) => f
                .debug_tuple("ResolvedNonGlobal")
                .field(&redact_host(host))
                .finish(),
        }
    }
}

impl std::error::Error for EgressError {}

/// Is this address a global unicast address we may dial for
/// [`TrustClass::Public`] traffic? Hand-written table (the std
/// `is_global` is unstable). IPv4-mapped, IPv4-compatible, 6to4, and
/// NAT64-embedded IPv4 forms are unwrapped and re-checked; anything
/// outside IPv6 global unicast `2000::/3` (ULA, link-local, multicast,
/// loopback, unspecified, discard, NAT64, …) is non-global.
pub fn is_global_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_global_ipv4(v4),
        IpAddr::V6(v6) => is_global_ipv6(v6),
    }
}

fn is_global_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !matches!(
        (a, b, c),
        (0, _, _)              // 0.0.0.0/8 "this host", incl. unspecified
        | (10, _, _)           // private
        | (127, _, _)          // loopback
        | (169, 254, _)        // link-local, incl. 169.254.169.254 metadata
        | (192, 168, _)        // private
        | (192, 0, 0)          // 192.0.0.0/24 IETF special-purpose
        | (192, 0, 2)          // TEST-NET-1 documentation
        | (198, 51, 100)       // TEST-NET-2 documentation
        | (203, 0, 113)        // TEST-NET-3 documentation
    ) && !(a == 100 && (64..128).contains(&b)) // 100.64.0.0/10 CGNAT
        && !(a == 172 && (16..32).contains(&b)) // 172.16.0.0/12 private
        && !(a == 198 && (18..20).contains(&b)) // 198.18.0.0/15 benchmarking
        && a < 224 // 224.0.0.0/4 multicast + 240.0.0.0/4 reserved/broadcast
}

fn is_global_ipv6(ip: Ipv6Addr) -> bool {
    let seg = ip.segments();
    // IPv4-mapped ::ffff:a.b.c.d and IPv4-compatible ::a.b.c.d
    // (the latter also covers :: and ::1, whose embedded 0.0.0.0 /
    // 0.0.0.1 are non-global under the v4 table).
    if seg[..5] == [0, 0, 0, 0, 0] && (seg[5] == 0xffff || seg[5] == 0) {
        return is_global_ipv4(Ipv4Addr::from(u32::from(seg[6]) << 16 | u32::from(seg[7])));
    }
    // 6to4 2002::/16 embeds an IPv4 address in bits 16..48; re-check it
    // so 2002:7f00:1:: cannot smuggle loopback.
    if seg[0] == 0x2002 {
        return is_global_ipv4(Ipv4Addr::from(u32::from(seg[1]) << 16 | u32::from(seg[2])));
    }
    // Only 2000::/3 is global unicast. This excludes ULA (fc00::/7),
    // link-local (fe80::/10), site-local (fec0::/10), multicast
    // (ff00::/8), discard (100::/64), NAT64 (64:ff9b::/96, whose
    // embedded address we do not trust a translator with), loopback,
    // and unspecified.
    if seg[0] & 0xe000 != 0x2000 {
        return false;
    }
    // Special-purpose ranges inside 2000::/3.
    !matches!(
        (seg[0], seg[1]),
        (0x2001, 0x0000) // Teredo 2001::/32 (embeds IPv4, tunnel endpoint)
        | (0x2001, 0x0002) // benchmarking 2001:2::/48
        | (0x2001, 0x0db8) // documentation 2001:db8::/32
    ) && !(seg[0] == 0x2001 && (0x0020..0x0030).contains(&seg[1])) // ORCHIDv2 2001:20::/28
        && !(seg[0] == 0x3fff && seg[1] & 0xf000 == 0) // documentation 3fff::/20 (RFC 9637)
}

/// Hostnames that name the local network rather than the public DNS:
/// `localhost`, `*.localhost`, `*.local` (mDNS), `*.internal`,
/// `home.arpa` / `*.home.arpa`. Input must already be lowercased with
/// any trailing dot stripped (the `url` crate lowercases domains).
fn is_local_hostname(host: &str) -> bool {
    host == "localhost"
        || host == "home.arpa"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".home.arpa")
}

/// Is every label of this hostname numeric (decimal, octal-looking, or
/// `0x` hex)? Such hosts are IP-literal spellings, not DNS names:
/// `2130706433`, `0x7f000001`, `0177.0.0.1`, `127.1`. The WHATWG URL
/// parser normalizes most of these to a dotted quad (or rejects them),
/// so this is defense-in-depth for raw-string entry points and future
/// parser changes; only a canonical dotted quad is acceptable, and
/// that arrives as `Host::Ipv4`, never as a domain.
fn is_numeric_hostname(host: &str) -> bool {
    !host.is_empty()
        && host.split('.').all(|label| {
            let hex = label
                .strip_prefix("0x")
                .or_else(|| label.strip_prefix("0X"));
            match hex {
                Some(digits) => !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_hexdigit()),
                None => !label.is_empty() && label.bytes().all(|b| b.is_ascii_digit()),
            }
        })
}

fn is_canonical_dotted_quad(host: &str) -> bool {
    let labels: Vec<&str> = host.split('.').collect();
    labels.len() == 4
        && labels.iter().all(|label| {
            !label.is_empty()
                && label.bytes().all(|b| b.is_ascii_digit())
                && (label.len() == 1 || !label.starts_with('0'))
                && label.parse::<u8>().is_ok()
        })
}

/// Reject numeric-only host spellings in a raw URL string before the
/// URL parser normalizes them away (e.g. `https://2130706433/` parses
/// to `127.0.0.1`, and `https://134744072/` to a *global* address that
/// would otherwise pass [`TrustClass::Public`]). Canonical dotted
/// quads pass; the parsed literal is then checked by
/// [`validate_egress_url`].
fn reject_numeric_hostname_in_raw(raw: &str) -> Result<(), EgressError> {
    let Some((_, rest)) = raw.split_once("://") else {
        return Ok(()); // no authority; the URL parser will reject it
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or("");
    if host_port.starts_with('[') {
        return Ok(()); // bracketed IPv6 literal; checked after parsing
    }
    let host = host_port.split(':').next().unwrap_or("");
    if is_numeric_hostname(host) && !is_canonical_dotted_quad(host) {
        return Err(EgressError::NumericHostname(host.to_owned()));
    }
    Ok(())
}

/// Validate a URL against the egress policy for `class`. This checks
/// scheme, credentials, port, IP literals, and hostname shape; for
/// public hostnames the resolved addresses are additionally filtered
/// at connect time by the resolver in [`build_client_for`], so a name
/// that resolves (or rebinds) to a private address is never dialed.
pub fn validate_egress_url(url: &Url, class: TrustClass) -> Result<(), EgressError> {
    match url.scheme() {
        "https" => {}
        "http" => {}
        other => return Err(EgressError::UnsupportedScheme(other.to_owned())),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(EgressError::CredentialsNotAllowed);
    }
    let host = url.host().ok_or(EgressError::MissingHost)?;
    // `local_target`: the host is inherently local/private, so plain
    // http is not a plaintext-remote problem under ConfirmedLocal.
    let local_target = match host {
        Host::Ipv4(ip) => !is_global_ip(IpAddr::V4(ip)),
        Host::Ipv6(ip) => !is_global_ip(IpAddr::V6(ip)),
        Host::Domain(domain) => {
            let name = domain.trim_end_matches('.');
            // Percent-encoded or empty-label hosts: reqwest would
            // fail DNS, but a downstream consumer (player, browser)
            // may decode `cdn%2eexample.org` / `%31%32%37.0.0.1`
            // into a different host than the one validated here.
            // Valid DNS names never contain `%` or empty labels.
            if name.contains('%') || name.starts_with('.') || name.contains("..") || name.is_empty()
            {
                return Err(EgressError::InvalidHostname(name.to_owned()));
            }
            if is_numeric_hostname(name) && !is_canonical_dotted_quad(name) {
                return Err(EgressError::NumericHostname(name.to_owned()));
            }
            if !name.contains('.') {
                // Single-label hosts resolve via search domains / mDNS
                // to who-knows-where; only exact `localhost` under a
                // confirmed-local grant is allowed.
                if !(class == TrustClass::ConfirmedLocal && name == "localhost") {
                    return Err(EgressError::SingleLabelHostname(name.to_owned()));
                }
                true
            } else if is_local_hostname(name) {
                if class == TrustClass::Public {
                    return Err(EgressError::BlockedHostname(name.to_owned()));
                }
                true
            } else {
                false
            }
        }
    };
    match class {
        TrustClass::Public => {
            if url.scheme() != "https" {
                return Err(EgressError::PlaintextRemote);
            }
            if let Some(port) = url.port() {
                if port != 443 {
                    return Err(EgressError::PortNotAllowed(port));
                }
            }
            match host {
                Host::Ipv4(ip) if !is_global_ip(IpAddr::V4(ip)) => {
                    Err(EgressError::NonGlobalAddress(IpAddr::V4(ip)))
                }
                Host::Ipv6(ip) if !is_global_ip(IpAddr::V6(ip)) => {
                    Err(EgressError::NonGlobalAddress(IpAddr::V6(ip)))
                }
                _ => Ok(()),
            }
        }
        TrustClass::ConfirmedLocal => {
            // The grant covers the user's own network, not plaintext
            // to the public internet.
            if url.scheme() == "http" && !local_target {
                return Err(EgressError::PlaintextRemote);
            }
            Ok(())
        }
    }
}

/// Parse a raw URL string and validate it, including rejecting
/// numeric-only hostname spellings (`2130706433`, `0x7f000001`,
/// `0177.0.0.1`, `127.1`) that the URL parser would silently
/// normalize. Use this for addon-supplied URL strings; use
/// [`validate_egress_url`] when the `Url` is already parsed.
pub fn validate_egress_url_str(raw: &str, class: TrustClass) -> Result<Url, EgressError> {
    reject_numeric_hostname_in_raw(raw.trim())?;
    let url = Url::parse(raw.trim())
        .map_err(|_| EgressError::UnsupportedScheme("unparseable URL".into()))?;
    validate_egress_url(&url, class)?;
    Ok(url)
}

/// Does this (already shape-validated) base URL point at the local
/// network, so installing it needs the user's explicit local grant?
/// True for plain `http`, non-global IP literals, and local hostnames.
/// A public hostname that merely *resolves* private is not flagged
/// here; the [`TrustClass::Public`] resolver refuses to dial it.
pub fn url_requires_local_grant(url: &Url) -> bool {
    if url.scheme() == "http" {
        return true;
    }
    match url.host() {
        Some(Host::Ipv4(ip)) => !is_global_ip(IpAddr::V4(ip)),
        Some(Host::Ipv6(ip)) => !is_global_ip(IpAddr::V6(ip)),
        Some(Host::Domain(domain)) => {
            let name = domain.trim_end_matches('.');
            is_local_hostname(name) || !name.contains('.')
        }
        None => true,
    }
}

/// The trust class to fetch a user-typed addon base (and URLs derived
/// from it) with: [`TrustClass::Public`] when the base satisfies the
/// public policy, otherwise [`TrustClass::ConfirmedLocal`] — which the
/// caller must only use after the local grant when
/// [`url_requires_local_grant`] is true. (A public `https` base on a
/// non-443 port lands in ConfirmedLocal without needing a grant.)
pub fn trust_class_for_base(url: &Url) -> TrustClass {
    if validate_egress_url(url, TrustClass::Public).is_ok() {
        TrustClass::Public
    } else {
        TrustClass::ConfirmedLocal
    }
}

fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Which class an addon-supplied URL (poster, stream, subtitle, …)
/// may be fetched under, given the addon's confirmed-local base if it
/// has one. Same-origin with that base inherits the grant; anything
/// else is [`TrustClass::Public`], so a local addon cannot point
/// artwork at other LAN hosts and a public addon cannot point it at
/// the LAN at all.
pub fn class_for_addon_supplied_url(url: &Url, confirmed_local_base: Option<&Url>) -> TrustClass {
    match confirmed_local_base {
        Some(base) if same_origin(url, base) => TrustClass::ConfirmedLocal,
        _ => TrustClass::Public,
    }
}

/// Validate an addon-supplied URL string under
/// [`class_for_addon_supplied_url`], including numeric-host rejection.
pub fn validate_addon_supplied_url(
    raw: &str,
    confirmed_local_base: Option<&Url>,
) -> Result<Url, EgressError> {
    reject_numeric_hostname_in_raw(raw.trim())?;
    let url = Url::parse(raw.trim())
        .map_err(|_| EgressError::UnsupportedScheme("unparseable URL".into()))?;
    validate_egress_url(
        &url,
        class_for_addon_supplied_url(&url, confirmed_local_base),
    )?;
    Ok(url)
}

/// Pure redirect decision, factored out of the reqwest policy closure
/// so it is unit-testable without a server. `previous` is the chain of
/// URLs already requested, starting with the initial request.
///
/// A hop is followed iff the target passes [`TrustClass::Public`]
/// (https, 443, global, no credentials), or — under a confirmed-local
/// grant — it stays on the initial authority without downgrading to
/// plaintext (an `http`→`https` upgrade on the same host to port 443
/// is also allowed). Full egress re-check per hop; cap
/// [`MAX_REDIRECTS`].
fn redirect_decision(class: TrustClass, previous: &[Url], target: &Url) -> Result<(), EgressError> {
    if previous.len() > MAX_REDIRECTS {
        return Err(EgressError::TooManyRedirects);
    }
    // Loop (including self-redirect): refuse immediately instead of
    // burning the whole redirect budget on a cycle. Fragments are
    // not sent over the wire, so compare without them.
    let mut target_key = target.clone();
    target_key.set_fragment(None);
    if previous.iter().any(|prev| {
        let mut prev_key = prev.clone();
        prev_key.set_fragment(None);
        prev_key == target_key
    }) {
        return Err(EgressError::RedirectLoop);
    }
    if !target.username().is_empty() || target.password().is_some() {
        return Err(EgressError::CredentialsNotAllowed);
    }
    if validate_egress_url(target, TrustClass::Public).is_ok() {
        return Ok(());
    }
    if class == TrustClass::ConfirmedLocal {
        if let Some(initial) = previous.first() {
            let same_host = target.host_str() == initial.host_str();
            let same_authority =
                same_host && target.port_or_known_default() == initial.port_or_known_default();
            // Upgrade only from the standard http port: a custom
            // local port is a different service, and bouncing it
            // into the https:443 origin crosses origins (S2).
            let upgrade = initial.scheme() == "http"
                && initial.port_or_known_default() == Some(80)
                && target.scheme() == "https"
                && same_host
                && target.port_or_known_default() == Some(443);
            // Monotonic chain: once a hop has left the initial host
            // (e.g. to a public CDN), the chain may not return to
            // the local authority at an intermediary's choosing.
            let chain_stayed_local = previous
                .iter()
                .all(|prev| prev.host_str() == initial.host_str());
            // http only same-origin (same_authority + no downgrade);
            // https may also arrive via the upgrade path. Downgrade
            // is judged against the whole chain, not just the
            // initial URL: http -> https (upgrade) -> http on the
            // same authority is still a downgrade (T16-3).
            let no_downgrade = !(target.scheme() == "http"
                && previous.iter().any(|prev| prev.scheme() == "https"));
            if no_downgrade
                && chain_stayed_local
                && (same_authority || upgrade)
                && validate_egress_url(target, TrustClass::ConfirmedLocal).is_ok()
            {
                return Ok(());
            }
        }
    }
    // Report the most specific reason: why the target fails the
    // class it was actually requested under.
    Err(validate_egress_url(target, class)
        .err()
        .unwrap_or(EgressError::BlockedHostname(
            target.host_str().unwrap_or_default().to_owned(),
        )))
}

/// Pure address filter for the DNS resolver. Public: keep only global
/// addresses. ConfirmedLocal: keep everything for inherently local
/// names (and the exact granted host, for split-horizon names the user
/// typed), but still filter non-global answers for public-looking
/// names so a redirect/rebind cannot reach the LAN through this
/// client. An empty result is an error — the victim is never dialed.
fn filter_resolved_addrs(
    host: &str,
    addrs: Vec<SocketAddr>,
    class: TrustClass,
    granted_host: Option<&str>,
) -> Result<Vec<SocketAddr>, EgressError> {
    let name = host.trim_end_matches('.');
    // Keep-all only for inherently local names (pinned by
    // security_proof's confirmed-local localhost dev flow; such
    // names are unreachable from a public base via redirect/initial
    // validation) or the exact granted host (S1). A public-looking
    // name without a grant is always rebinding-filtered.
    let keep_all = class == TrustClass::ConfirmedLocal
        && (is_local_hostname(name) || granted_host == Some(name));
    if keep_all {
        return if addrs.is_empty() {
            Err(EgressError::ResolvedNonGlobal(host.to_owned()))
        } else {
            Ok(dedupe_cap_addrs(addrs))
        };
    }
    let global: Vec<SocketAddr> = dedupe_cap_addrs(
        addrs
            .into_iter()
            .filter(|addr| is_global_ip(addr.ip()))
            .collect(),
    );
    if global.is_empty() {
        Err(EgressError::ResolvedNonGlobal(host.to_owned()))
    } else {
        Ok(global)
    }
}

/// Bound resolver answers: dedupe (order-preserving) and cap, so a
/// hostile DNS answer cannot make the connector churn through
/// hundreds of addresses per request.
fn dedupe_cap_addrs(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    const MAX_RESOLVED_ADDRS: usize = 32;
    let mut out: Vec<SocketAddr> = Vec::new();
    for addr in addrs {
        if !out.contains(&addr) {
            out.push(addr);
            if out.len() >= MAX_RESOLVED_ADDRS {
                break;
            }
        }
    }
    out
}

/// Hard cap on DNS lookups running at once, process-wide (F7).
/// `getaddrinfo` blocks and can hang for a long time on a hostile or
/// broken resolver; one thread per lookup let an addon fan-out (or
/// a redirect/artwork flood naming many hosts) spawn unbounded
/// threads. The pool is global, not per-client — clients are built
/// per addon, so a per-client bound would multiply by addon count.
pub const MAX_CONCURRENT_DNS_LOOKUPS: usize = 16;
/// Hard cap on lookups waiting for a pool worker. Beyond this the
/// lookup fails fast instead of queueing (and pinning its future,
/// host string, and waker) without bound; the request errors and
/// the caller may retry, which is the correct backpressure for a
/// resolver that is already saturated.
pub const MAX_QUEUED_DNS_LOOKUPS: usize = 128;

type DnsJob = Box<dyn FnOnce() + Send + 'static>;

/// Fixed-size worker pool with a bounded queue: the only threads
/// DNS ever runs on. Workers are spawned once, lazily, and live for
/// the process (they only ever run `getaddrinfo` + filtering).
struct DnsPool {
    tx: std::sync::mpsc::SyncSender<DnsJob>,
}

impl DnsPool {
    /// Spawn `workers` threads draining a queue of `queue` jobs.
    /// `None` if not even one worker could be spawned — the caller
    /// then fails the lookup closed rather than falling back to an
    /// unbounded thread-per-lookup.
    fn new(workers: usize, queue: usize) -> Option<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<DnsJob>(queue);
        let rx = Arc::new(Mutex::new(rx));
        let mut spawned = 0usize;
        for _ in 0..workers {
            let rx = Arc::clone(&rx);
            let worker = std::thread::Builder::new()
                .name("cinema-dns".to_owned())
                .spawn(move || loop {
                    // Hold the lock only to take the next job; the
                    // blocking lookup runs unlocked so workers truly
                    // run in parallel up to the cap.
                    let job = {
                        let guard = rx.lock().expect("dns pool mutex");
                        guard.recv()
                    };
                    match job {
                        Ok(job) => job(),
                        // Pool dropped: no more lookups will arrive.
                        Err(_) => return,
                    }
                });
            match worker {
                Ok(_) => spawned += 1,
                Err(_) => break,
            }
        }
        (spawned > 0).then_some(Self { tx })
    }

    /// Queue `job`, or refuse it (saturated / pool gone) without
    /// blocking the caller and without spawning anything.
    fn submit(&self, job: DnsJob) -> Result<(), DnsJob> {
        self.tx.try_send(job).map_err(|e| match e {
            std::sync::mpsc::TrySendError::Full(job)
            | std::sync::mpsc::TrySendError::Disconnected(job) => job,
        })
    }
}

/// The process-wide pool, created on first lookup. `Mutex<Option>`
/// rather than `OnceLock` so a spawn failure is retried on the next
/// lookup instead of being latched for the process lifetime.
fn dns_pool() -> Option<Arc<DnsPool>> {
    static POOL: Mutex<Option<Arc<DnsPool>>> = Mutex::new(None);
    let mut guard = POOL.lock().expect("dns pool mutex");
    if guard.is_none() {
        *guard = DnsPool::new(MAX_CONCURRENT_DNS_LOOKUPS, MAX_QUEUED_DNS_LOOKUPS).map(Arc::new);
    }
    guard.clone()
}

/// Minimal one-shot channel future so DNS can run on a pool worker
/// (std `getaddrinfo` blocks) without a tokio dependency in this crate.
struct Oneshot<T> {
    rx: std::sync::mpsc::Receiver<T>,
    waker: Arc<Mutex<Option<Waker>>>,
}

impl<T> Future for Oneshot<T> {
    type Output = T;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        if let Ok(value) = self.rx.try_recv() {
            return Poll::Ready(value);
        }
        *self.waker.lock().expect("waker mutex") = Some(cx.waker().clone());
        // Re-check after registering: the sender sends before taking
        // the waker, so if it already ran, the value is visible now.
        match self.rx.try_recv() {
            Ok(value) => Poll::Ready(value),
            Err(_) => Poll::Pending,
        }
    }
}

/// reqwest DNS resolver enforcing the egress policy at connect time:
/// hostname shape is re-checked pre-DNS for Public, and resolved
/// addresses are filtered by [`filter_resolved_addrs`]. The validated
/// addresses are the dialed addresses, which is what defeats DNS
/// rebinding (a public-then-private answer sequence never dials the
/// private answer).
#[derive(Debug, Clone)]
pub struct FilteringResolver {
    class: TrustClass,
    granted_host: Option<String>,
}

impl FilteringResolver {
    pub fn new(class: TrustClass) -> Self {
        Self {
            class,
            granted_host: None,
        }
    }

    /// Resolver for a confirmed-local addon whose user-typed base host
    /// is `granted_host`; that exact name may resolve to non-global
    /// addresses (split-horizon LAN names), all other public-looking
    /// names are still filtered.
    pub fn for_granted_host(class: TrustClass, granted_host: Option<String>) -> Self {
        Self {
            class,
            granted_host,
        }
    }
}

impl reqwest::dns::Resolve for FilteringResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        let class = self.class;
        let granted_host = self.granted_host.clone();
        Box::pin(async move {
            // Pre-DNS hostname gate (defense in depth: URL validation
            // already ran, but a client can be used directly).
            let trimmed = host.trim_end_matches('.');
            if class == TrustClass::Public && (is_local_hostname(trimmed) || !trimmed.contains('.'))
            {
                return Err(Box::new(EgressError::BlockedHostname(host))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            let waker = Arc::new(Mutex::new(None::<Waker>));
            let (tx, rx) = std::sync::mpsc::channel();
            let thread_waker = Arc::clone(&waker);
            // F7: bounded process-wide pool, never a thread per
            // lookup. Saturation (or a pool that could not spawn)
            // fails this lookup fast; it must not fall back to
            // spawning, blocking the executor, or queueing forever.
            // A dropped future likewise leaves at most one bounded
            // job behind, whose result send simply goes nowhere.
            let submitted = dns_pool().map(|pool| {
                pool.submit(Box::new(move || {
                    // Port 0: reqwest substitutes the URL's port/scheme
                    // default for resolved addresses.
                    let result = (host.as_str(), 0)
                        .to_socket_addrs()
                        .map(|iter| iter.collect::<Vec<_>>())
                        .map_err(|e| e.to_string())
                        .and_then(|addrs| {
                            filter_resolved_addrs(&host, addrs, class, granted_host.as_deref())
                                .map_err(|e| e.to_string())
                        });
                    let _ = tx.send(result);
                    if let Some(waker) = thread_waker.lock().expect("waker mutex").take() {
                        waker.wake();
                    }
                }))
            });
            if !matches!(submitted, Some(Ok(()))) {
                return Err(Box::<dyn std::error::Error + Send + Sync>::from(
                    "DNS resolver saturated; lookup refused",
                ));
            }
            let addrs = Oneshot { rx, waker }
                .await
                .map_err(Box::<dyn std::error::Error + Send + Sync>::from)?;
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Build the hardened HTTP client for a trust class: filtering DNS
/// resolver, redirect policy with full egress re-check per hop (cap
/// [`MAX_REDIRECTS`]), `referer(false)` so config-token URLs never
/// leak to redirect targets, `no_proxy()` so environment proxy
/// variables are never silently honored, and decompression pinned off
/// (`no_gzip`/`no_brotli`/`no_zstd`/`no_deflate` exist regardless of
/// feature selection in reqwest 0.12 and become effective if a future
/// dependency enables those features by unification; today none of
/// them are enabled).
///
/// The result is the opaque [`AddonClient`] (A1): there is no way
/// to obtain one around a caller-supplied `reqwest::Client`, and
/// the client validates initial URLs against its scope itself
/// (T16-1), since IP literals bypass the DNS resolver.
pub fn build_client_for(class: TrustClass) -> Result<AddonClient, AddonError> {
    Ok(AddonClient::from_hardened(
        build_client_with_resolver(class, FilteringResolver::new(class))?,
        class,
        ClientScope::Class,
    ))
}

/// Artwork client with the explicit loopback opt-in (image-cache
/// `allow_local_http`, dev fixtures/tests): public egress policy
/// plus plain http(s) to loopback hosts only. Redirects and DNS
/// stay on the public policy, so a loopback poster cannot bounce
/// the client at another local service.
pub fn build_client_for_public_or_loopback_artwork() -> Result<AddonClient, AddonError> {
    Ok(AddonClient::from_hardened(
        build_client_with_resolver(
            TrustClass::Public,
            FilteringResolver::new(TrustClass::Public),
        )?,
        TrustClass::Public,
        ClientScope::PublicOrLoopback,
    ))
}

/// Like [`build_client_for`], but for fetching URLs derived from a
/// specific user-typed `base`: under [`TrustClass::ConfirmedLocal`]
/// the resolver additionally allows the base's exact hostname to
/// resolve to non-global addresses. Prefer this for per-addon clients.
/// The exact host allowed to resolve to non-global addresses for a
/// client built from `base`, if any. Only a base that actually
/// required the user's local grant ([`url_requires_local_grant`])
/// gets one (S1): a public `https` base on a non-443 port is
/// [`TrustClass::ConfirmedLocal`] for port purposes but was never
/// granted private-DNS access, so its name stays rebinding-filtered.
fn granted_host_for_base(base: &Url, class: TrustClass) -> Option<String> {
    if class != TrustClass::ConfirmedLocal || !url_requires_local_grant(base) {
        return None;
    }
    base.host_str().map(|h| h.trim_end_matches('.').to_owned())
}

pub fn build_client_for_base(base: &Url, class: TrustClass) -> Result<AddonClient, AddonError> {
    let granted_host = granted_host_for_base(base, class);
    Ok(AddonClient::from_hardened(
        build_client_with_resolver(
            class,
            FilteringResolver::for_granted_host(class, granted_host),
        )?,
        class,
        // Initial URLs are scoped to this base's origin (or
        // public): the grant never widens to other local origins.
        ClientScope::Base(base.clone()),
    ))
}

fn build_client_with_resolver(
    class: TrustClass,
    resolver: FilteringResolver,
) -> Result<reqwest::Client, AddonError> {
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        match redirect_decision(class, attempt.previous(), attempt.url()) {
            Ok(()) => attempt.follow(),
            Err(e) => attempt.error(e.to_string()),
        }
    });
    Ok(reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .connect_timeout(Duration::from_secs(10))
        .redirect(policy)
        .referer(false)
        .no_proxy()
        .no_gzip()
        .no_brotli()
        .no_zstd()
        .no_deflate()
        .dns_resolver(Arc::new(resolver))
        .user_agent(concat!("Lighthouse/", env!("CARGO_PKG_VERSION")))
        .build()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(raw: &str) -> Url {
        Url::parse(raw).expect("test URL parses")
    }

    #[test]
    fn global_ip_table_ipv4() {
        for global in [
            "8.8.8.8",
            "1.1.1.1",
            "93.184.216.34",
            "100.63.255.255",
            "100.128.0.1",
            "172.15.0.1",
            "172.32.0.1",
            "198.17.0.1",
            "198.20.0.1",
            "223.255.255.1",
        ] {
            assert!(is_global_ip(global.parse().unwrap()), "{global} is global");
        }
        for non_global in [
            "0.0.0.0",
            "0.1.2.3", // unspecified / this-host
            "10.0.0.5",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1", // private
            "100.64.0.1",
            "100.127.255.255", // CGNAT
            "127.0.0.1",
            "127.255.255.255", // loopback
            "169.254.169.254",
            "169.254.0.1", // link-local / metadata
            "192.0.0.1",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1", // special/documentation
            "198.18.0.1",
            "198.19.255.255", // benchmarking
            "224.0.0.1",
            "239.1.1.1", // multicast
            "240.0.0.1",
            "255.255.255.255", // reserved / broadcast
        ] {
            assert!(
                !is_global_ip(non_global.parse().unwrap()),
                "{non_global} is non-global"
            );
        }
    }

    #[test]
    fn global_ip_table_ipv6() {
        for global in [
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
            "2a00:1450:4000::1",
        ] {
            assert!(is_global_ip(global.parse().unwrap()), "{global} is global");
        }
        for non_global in [
            "::",
            "::1", // unspecified / loopback
            "fc00::1",
            "fd12:3456::1", // ULA
            "fe80::1",
            "febf::1",            // link-local
            "fec0::1",            // site-local (deprecated)
            "ff02::1",            // multicast
            "2001:db8::1",        // documentation
            "2001::1",            // Teredo
            "2001:2::1",          // benchmarking
            "2001:20::1",         // ORCHIDv2
            "100::1",             // discard-only
            "64:ff9b::a9fe:a9fe", // NAT64 embedding 169.254.169.254
            "64:ff9b::808:808",   // NAT64 embedding a global address: still refused
        ] {
            assert!(
                !is_global_ip(non_global.parse().unwrap()),
                "{non_global} is non-global"
            );
        }
    }

    #[test]
    fn v4_mapped_and_compatible_unwrap() {
        // Mapped/compatible forms inherit the embedded address's class.
        assert!(!is_global_ip("::ffff:127.0.0.1".parse().unwrap()));
        assert!(!is_global_ip("::ffff:192.168.1.1".parse().unwrap()));
        assert!(!is_global_ip("::ffff:a9fe:a9fe".parse().unwrap())); // 169.254.169.254
        assert!(is_global_ip("::ffff:8.8.8.8".parse().unwrap()));
        assert!(!is_global_ip("::127.0.0.1".parse().unwrap()));
        assert!(is_global_ip("::8.8.8.8".parse().unwrap()));
        // 6to4 embedding loopback vs a global address.
        assert!(!is_global_ip("2002:7f00:1::1".parse().unwrap()));
        assert!(is_global_ip("2002:808:808::1".parse().unwrap()));

        // And at URL level, both spellings are refused for Public.
        for raw in [
            "https://[::ffff:127.0.0.1]/poster.jpg",
            "https://[::ffff:7f00:1]/poster.jpg",
        ] {
            assert!(
                matches!(
                    validate_egress_url(&url(raw), TrustClass::Public),
                    Err(EgressError::NonGlobalAddress(_))
                ),
                "{raw} refused"
            );
        }
    }

    #[test]
    fn poster_private_literal_refused() {
        // V1 proof shape: addon-supplied poster at a private literal.
        for raw in [
            "https://127.0.0.1:8443/poster.jpg",
            "http://127.0.0.1:11470/poster.jpg",
            "https://192.168.1.1/poster.jpg",
            "https://10.0.0.5/poster.jpg",
            "https://169.254.169.254/latest/meta-data",
            "https://[::1]/poster.jpg",
            "https://[fd00::1]/poster.jpg",
        ] {
            assert!(
                validate_egress_url_str(raw, TrustClass::Public).is_err(),
                "{raw} refused for Public"
            );
            assert!(
                validate_addon_supplied_url(raw, None).is_err(),
                "{raw} refused as addon-supplied"
            );
        }
        // A confirmed-local base does not bless other LAN hosts.
        let base = url("http://127.0.0.1:7000");
        assert!(
            validate_addon_supplied_url("https://192.168.1.1/poster.jpg", Some(&base)).is_err()
        );
        // Same-origin artwork inherits the grant.
        assert!(
            validate_addon_supplied_url("http://127.0.0.1:7000/poster.jpg", Some(&base)).is_ok()
        );
    }

    #[test]
    fn numeric_ip_literal_rejection() {
        for raw in [
            "https://2130706433/", // 127.0.0.1 as one decimal number
            "https://134744072/",  // 8.8.8.8 as one decimal number (global, still refused)
            "https://0x7f000001/", // hex
            "https://0177.0.0.1/", // octal-looking
            "https://127.1/",      // short form
            "https://0x7f.1/",     // mixed hex
            "http://2130706433:7000/",
        ] {
            assert!(
                matches!(
                    validate_egress_url_str(raw, TrustClass::Public),
                    Err(EgressError::NumericHostname(_))
                ),
                "{raw} rejected as numeric hostname"
            );
            assert!(
                validate_egress_url_str(raw, TrustClass::ConfirmedLocal).is_err(),
                "{raw} rejected even confirmed-local"
            );
        }
        // Canonical dotted quad is a literal, judged by the IP table.
        assert!(validate_egress_url_str("https://8.8.8.8/", TrustClass::Public).is_ok());
        assert!(matches!(
            validate_egress_url_str("https://127.0.0.1/", TrustClass::Public),
            Err(EgressError::NonGlobalAddress(_))
        ));
    }

    #[test]
    fn hostname_pre_dns_rejection() {
        for raw in [
            "https://foo.localhost/",
            "https://nas.local/",
            "https://svc.internal/",
            "https://router.home.arpa/",
            "https://home.arpa/",
            "https://localhost/",
            "https://intranet/", // single-label
            "https://example./", // single label + trailing dot
        ] {
            assert!(
                validate_egress_url_str(raw, TrustClass::Public).is_err(),
                "{raw} refused for Public"
            );
        }
        // Confirmed-local: localhost and LAN names over http are the
        // point of the grant; other single-label hosts are not.
        assert!(
            validate_egress_url_str("http://localhost:7000/", TrustClass::ConfirmedLocal).is_ok()
        );
        assert!(
            validate_egress_url_str("http://nas.local:7000/", TrustClass::ConfirmedLocal).is_ok()
        );
        assert!(
            validate_egress_url_str("http://svc.internal:7000/", TrustClass::ConfirmedLocal)
                .is_ok()
        );
        assert!(matches!(
            validate_egress_url_str("http://nas:7000/", TrustClass::ConfirmedLocal),
            Err(EgressError::SingleLabelHostname(_))
        ));
        // The grant never covers plaintext to the public internet.
        assert!(matches!(
            validate_egress_url_str("http://addon.example.org/", TrustClass::ConfirmedLocal),
            Err(EgressError::PlaintextRemote)
        ));
        assert!(matches!(
            validate_egress_url_str("http://8.8.8.8/", TrustClass::ConfirmedLocal),
            Err(EgressError::PlaintextRemote)
        ));
    }

    #[test]
    fn public_scheme_port_credentials() {
        assert!(validate_egress_url_str("https://addon.example.org/", TrustClass::Public).is_ok());
        assert!(
            validate_egress_url_str("https://addon.example.org:443/", TrustClass::Public).is_ok()
        );
        assert!(matches!(
            validate_egress_url_str("https://addon.example.org:8443/", TrustClass::Public),
            Err(EgressError::PortNotAllowed(8443))
        ));
        assert!(matches!(
            validate_egress_url_str("http://addon.example.org/", TrustClass::Public),
            Err(EgressError::PlaintextRemote)
        ));
        for class in [TrustClass::Public, TrustClass::ConfirmedLocal] {
            assert!(matches!(
                validate_egress_url_str("https://user:pass@addon.example.org/", class),
                Err(EgressError::CredentialsNotAllowed)
            ));
            assert!(matches!(
                validate_egress_url_str("ftp://addon.example.org/", class),
                Err(EgressError::UnsupportedScheme(_))
            ));
        }
        // User-typed base on a custom https port: ConfirmedLocal class,
        // but no local grant needed.
        let base = url("https://addon.example.org:8443");
        assert_eq!(trust_class_for_base(&base), TrustClass::ConfirmedLocal);
        assert!(!url_requires_local_grant(&base));
        assert!(url_requires_local_grant(&url("http://127.0.0.1:7000")));
        assert!(url_requires_local_grant(&url("https://192.168.1.5:8443")));
        assert!(url_requires_local_grant(&url("https://nas.local")));
        assert!(!url_requires_local_grant(&url("https://addon.example.org")));
        assert_eq!(
            trust_class_for_base(&url("https://addon.example.org")),
            TrustClass::Public
        );
    }

    fn sock(raw: &str) -> SocketAddr {
        raw.parse().unwrap()
    }

    #[test]
    fn dns_filtering_public() {
        // Mixed answers: private ones are dropped, never dialed.
        let kept = filter_resolved_addrs(
            "addon.example.org",
            vec![sock("10.0.0.5:0"), sock("93.184.216.34:0"), sock("[::1]:0")],
            TrustClass::Public,
            None,
        )
        .unwrap();
        assert_eq!(kept, [sock("93.184.216.34:0")]);

        // All non-global (rebinding answer): error, victim never dialed.
        for addrs in [
            vec![sock("169.254.169.254:0")],
            vec![sock("192.168.1.1:0"), sock("[fd00::1]:0")],
            vec![],
        ] {
            assert!(matches!(
                filter_resolved_addrs("addon.example.org", addrs, TrustClass::Public, None),
                Err(EgressError::ResolvedNonGlobal(_))
            ));
        }
    }

    #[test]
    fn dns_filtering_confirmed_local() {
        // Local names keep their private answers under the grant.
        let kept = filter_resolved_addrs(
            "nas.local",
            vec![sock("192.168.1.5:0")],
            TrustClass::ConfirmedLocal,
            Some("nas.local"),
        )
        .unwrap();
        assert_eq!(kept, [sock("192.168.1.5:0")]);
        let kept = filter_resolved_addrs(
            "localhost",
            vec![sock("127.0.0.1:0"), sock("[::1]:0")],
            TrustClass::ConfirmedLocal,
            Some("localhost"),
        )
        .unwrap();
        assert_eq!(kept.len(), 2);

        // A public-looking name through the confirmed-local client is
        // still filtered: the grant is not a LAN-wide pass.
        assert!(matches!(
            filter_resolved_addrs(
                "evil.example.org",
                vec![sock("169.254.169.254:0")],
                TrustClass::ConfirmedLocal,
                None,
            ),
            Err(EgressError::ResolvedNonGlobal(_))
        ));
        // Unless that exact name is the granted base host
        // (split-horizon name the user typed).
        let kept = filter_resolved_addrs(
            "addon.example.org",
            vec![sock("192.168.1.5:0")],
            TrustClass::ConfirmedLocal,
            Some("addon.example.org"),
        )
        .unwrap();
        assert_eq!(kept, [sock("192.168.1.5:0")]);
    }

    #[test]
    fn redirect_policy_public() {
        let initial = [url("https://addon.example.org/catalog/movie/top.json")];
        // Same-host and cross-host global https are followed (artwork
        // CDNs); JSON same-host is enforced again in fetch_json.
        assert!(redirect_decision(
            TrustClass::Public,
            &initial,
            &url("https://addon.example.org/other.json")
        )
        .is_ok());
        assert!(redirect_decision(
            TrustClass::Public,
            &initial,
            &url("https://cdn.example.net/poster.jpg")
        )
        .is_ok());
        for target in [
            "http://127.0.0.1:11470/admin/delete", // V2 plaintext loopback bounce
            "http://localhost:7000/",
            "https://127.0.0.1/",
            "https://192.168.1.1:8443/",
            "https://169.254.169.254/latest/meta-data",
            "https://user:pass@cdn.example.net/poster.jpg", // credentialed target
            "https://cdn.example.net:8443/poster.jpg",      // non-443 public port
            "http://cdn.example.net/poster.jpg",            // plaintext downgrade
            "https://nas.local/poster.jpg",
        ] {
            assert!(
                redirect_decision(TrustClass::Public, &initial, &url(target)).is_err(),
                "redirect to {target} refused"
            );
        }
    }

    #[test]
    fn redirect_policy_confirmed_local() {
        let initial = [url("http://127.0.0.1:7000/catalog/movie/top.json")];
        // Same-origin http stays; public https is fine; other LAN
        // hosts and metadata are not reachable via redirect.
        assert!(redirect_decision(
            TrustClass::ConfirmedLocal,
            &initial,
            &url("http://127.0.0.1:7000/other.json")
        )
        .is_ok());
        assert!(redirect_decision(
            TrustClass::ConfirmedLocal,
            &initial,
            &url("https://cdn.example.net/poster.jpg")
        )
        .is_ok());
        for target in [
            "http://127.0.0.1:11470/admin", // same host, other service/port
            "http://192.168.1.1/admin",     // other LAN host
            "https://169.254.169.254/latest/meta-data",
            "https://user:pass@127.0.0.1:7000/", // credentials, even same-origin
        ] {
            assert!(
                redirect_decision(TrustClass::ConfirmedLocal, &initial, &url(target)).is_err(),
                "redirect to {target} refused"
            );
        }
        // http -> https upgrade on the same host to 443 is allowed;
        // https -> http downgrade on a local authority is not.
        let lan = [url("http://nas.local/catalog/movie/top.json")];
        assert!(redirect_decision(
            TrustClass::ConfirmedLocal,
            &lan,
            &url("https://nas.local/other.json")
        )
        .is_ok());
        let lan_tls = [url("https://nas.local:8443/catalog/movie/top.json")];
        assert!(redirect_decision(
            TrustClass::ConfirmedLocal,
            &lan_tls,
            &url("https://nas.local:8443/other.json")
        )
        .is_ok());
        assert!(redirect_decision(
            TrustClass::ConfirmedLocal,
            &lan_tls,
            &url("http://nas.local:8443/other.json")
        )
        .is_err());
    }

    #[test]
    fn redirect_cap_is_five() {
        // previous() holds the initial request plus each followed hop;
        // the 6th redirect attempt (7 entries would exceed) — pin the
        // exact boundary: 5 hops followed, 6th refused.
        let hop = |n: usize| url(&format!("https://addon.example.org/{n}.json"));
        let chain: Vec<Url> = (0..=MAX_REDIRECTS).map(hop).collect(); // initial + 5 hops
        assert!(redirect_decision(TrustClass::Public, &chain[..MAX_REDIRECTS], &hop(99)).is_ok());
        assert!(matches!(
            redirect_decision(TrustClass::Public, &chain, &hop(99)),
            Err(EgressError::TooManyRedirects)
        ));
    }

    #[test]
    fn s1_public_https_custom_port_gets_no_private_dns_grant() {
        // Adding :8443 must not disable DNS-rebinding protection:
        // no local grant was prompted for this public name.
        let base = url("https://addon.example.org:8443");
        assert_eq!(
            granted_host_for_base(&base, TrustClass::ConfirmedLocal),
            None
        );
        assert!(matches!(
            filter_resolved_addrs(
                "addon.example.org",
                vec![sock("192.168.1.5:0")],
                TrustClass::ConfirmedLocal,
                granted_host_for_base(&base, TrustClass::ConfirmedLocal).as_deref(),
            ),
            Err(EgressError::ResolvedNonGlobal(_))
        ));
        // A base that genuinely requires the local grant keeps it,
        // scoped to its exact host.
        let local = url("https://nas.local:8443");
        assert_eq!(
            granted_host_for_base(&local, TrustClass::ConfirmedLocal).as_deref(),
            Some("nas.local")
        );
        // Another public-looking name gets no grant either.
        assert!(matches!(
            filter_resolved_addrs(
                "other.example.org",
                vec![sock("192.168.1.6:0")],
                TrustClass::ConfirmedLocal,
                Some("nas.local"),
            ),
            Err(EgressError::ResolvedNonGlobal(_))
        ));
    }

    #[test]
    fn s2_redirect_upgrade_only_from_port_80_and_monotonic() {
        // http on a custom local port may not "upgrade" into the
        // https:443 origin (a different service/tenant).
        let custom = [url("http://nas.local:7000/catalog/movie/top.json")];
        assert!(redirect_decision(
            TrustClass::ConfirmedLocal,
            &custom,
            &url("https://nas.local/admin/")
        )
        .is_err());
        // Once the chain leaves the local host for a public origin,
        // it may not come back to the local authority.
        let chain = [
            url("http://nas.local/catalog/movie/top.json"),
            url("https://cdn.example.net/poster.jpg"),
        ];
        assert!(redirect_decision(
            TrustClass::ConfirmedLocal,
            &chain,
            &url("http://nas.local/other.json")
        )
        .is_err());
    }

    #[test]
    fn s3_egress_error_display_and_debug_mask_token_subdomain() {
        let host = "secrettoken1234567890.addons.example.org";
        for error in [
            EgressError::BlockedHostname(host.to_owned()),
            EgressError::ResolvedNonGlobal(host.to_owned()),
            EgressError::CrossHostRedirect {
                from: host.to_owned(),
                to: "cdn.example.net".to_owned(),
            },
        ] {
            for rendered in [error.to_string(), format!("{error:?}")] {
                assert!(!rendered.contains("secrettoken"), "{rendered}");
                assert!(
                    rendered.contains("addons.example.org") || rendered.contains("cdn.example.net"),
                    "{rendered}"
                );
            }
        }
    }

    #[test]
    fn clients_build_for_both_classes() {
        build_client_for(TrustClass::Public).expect("public client builds");
        build_client_for(TrustClass::ConfirmedLocal).expect("confirmed-local client builds");
        build_client_for_base(&url("http://127.0.0.1:7000"), TrustClass::ConfirmedLocal)
            .expect("per-base client builds");
    }

    #[test]
    fn documentation_v6_3fff_is_not_global() {
        for ip in ["3fff::1", "3fff:0fff:ffff::1"] {
            assert!(!is_global_ip(ip.parse().unwrap()), "{ip}");
        }
        // Just outside 3fff::/20 remains global.
        assert!(is_global_ip("3fff:1000::1".parse().unwrap()));
    }
}

#[cfg(test)]
mod chaos_tests {
    use super::*;

    fn url(raw: &str) -> Url {
        Url::parse(raw).expect("test URL parses")
    }

    #[test]
    fn redirect_loop_refused_before_cap() {
        let a = url("https://addon.example.org/a.json");
        let b = url("https://addon.example.org/b.json");
        // A -> B -> A is a loop even though the cap is not reached.
        assert!(redirect_decision(TrustClass::Public, &[a.clone(), b], &a).is_err());
        // Self-redirect is a loop too.
        assert!(redirect_decision(TrustClass::Public, std::slice::from_ref(&a), &a).is_err());
    }

    #[test]
    fn encoded_or_empty_label_hosts_refused() {
        for raw in ["https://%31%32%37.0.0.1/", "https://cdn..example.org/"] {
            assert!(
                validate_egress_url_str(raw, TrustClass::Public).is_err(),
                "{raw} refused"
            );
        }
        // Percent-encoded dots are normalized by the URL parser
        // before validation, and the returned URL carries the
        // normalized host (no `%` reaches a downstream consumer).
        let normalized =
            validate_egress_url_str("https://cdn%2eexample.org/", TrustClass::Public).unwrap();
        assert_eq!(normalized.host_str(), Some("cdn.example.org"));
        assert!(!normalized.as_str().contains('%'));
        // Trailing-dot FQDN remains acceptable.
        assert!(validate_egress_url_str("https://addon.example.org./", TrustClass::Public).is_ok());
    }

    #[test]
    fn dns_filter_dedupes_and_caps() {
        let mut addrs: Vec<SocketAddr> = (0..100)
            .map(|i| format!("93.184.216.{i}:0").parse().unwrap())
            .collect();
        addrs.push(addrs[0]);
        addrs.push("10.0.0.5:0".parse().unwrap());
        let kept =
            filter_resolved_addrs("addon.example.org", addrs, TrustClass::Public, None).unwrap();
        assert!(kept.len() <= 32, "capped, got {}", kept.len());
        let mut deduped = kept.clone();
        deduped.sort();
        deduped.dedup();
        assert_eq!(kept.len(), deduped.len(), "no duplicates");
    }

    #[test]
    fn dns_pool_bounds_threads_and_queue_f7() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // 2 workers, queue of 2: at most 2 jobs ever run at once,
        // at most 2 more wait, and the next submission is refused
        // outright — no thread is spawned for it.
        let pool = DnsPool::new(2, 2).expect("pool spawns");
        let running = Arc::new(AtomicUsize::new(0));
        let max_running = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();

        for _ in 0..2 {
            let (running, max_running) = (Arc::clone(&running), Arc::clone(&max_running));
            let (started_tx, done_tx) = (started_tx.clone(), done_tx.clone());
            let release_rx = Arc::clone(&release_rx);
            pool.submit(Box::new(move || {
                let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                max_running.fetch_max(now, Ordering::SeqCst);
                let _ = started_tx.send(());
                // Block like a hung getaddrinfo until released.
                let _ = release_rx.lock().expect("release mutex").recv();
                running.fetch_sub(1, Ordering::SeqCst);
                let _ = done_tx.send(());
            }))
            .unwrap_or_else(|_| panic!("worker job accepted"));
        }
        // Both workers are busy before anything else is submitted,
        // so the queue state below is deterministic.
        for _ in 0..2 {
            started_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("both workers started");
        }
        assert_eq!(running.load(Ordering::SeqCst), 2);

        // Queue accepts exactly its capacity…
        for _ in 0..2 {
            let done_tx = done_tx.clone();
            pool.submit(Box::new(move || {
                let _ = done_tx.send(());
            }))
            .unwrap_or_else(|_| panic!("queued job accepted"));
        }
        // …and the next lookup is refused, not spawned or queued.
        assert!(
            pool.submit(Box::new(|| {})).is_err(),
            "saturated pool must refuse instead of spawning a thread"
        );

        // Release the hung lookups; queued jobs then drain.
        release_tx.send(()).unwrap();
        release_tx.send(()).unwrap();
        for _ in 0..4 {
            done_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("all accepted jobs complete");
        }
        assert_eq!(max_running.load(Ordering::SeqCst), 2, "never above the cap");
    }

    #[test]
    fn dns_global_pool_is_shared_and_bounded_f7() {
        const {
            assert!(MAX_CONCURRENT_DNS_LOOKUPS > 0 && MAX_CONCURRENT_DNS_LOOKUPS <= 64);
            assert!(MAX_QUEUED_DNS_LOOKUPS > 0);
        }
        // One pool for every client/resolver in the process.
        let a = dns_pool().expect("global pool spawns");
        let b = dns_pool().expect("global pool spawns");
        assert!(
            Arc::ptr_eq(&a, &b),
            "pool must be process-wide, not per-client"
        );
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        a.submit(Box::new(move || {
            let _ = tx.send(());
        }))
        .unwrap_or_else(|_| panic!("global pool accepts work"));
        rx.recv_timeout(Duration::from_secs(10))
            .expect("global pool runs jobs");
    }
}

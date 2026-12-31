//! Addon health recording + degraded policy (Team 14b): the caller
//! side of `lighthouse-db`'s schema-v7 `extension_health` table.
//!
//! Every network fan-out in this crate (catalog/search rows, meta
//! details, stream/subtitle resolution, and the manual
//! refresh/update-preview probes) records exactly **one** outcome
//! per addon per call: a success when the addon answered with a
//! usable payload, otherwise a failure carrying only the closed
//! [`ExtensionErrorKind`] category. Error *text* is never recorded
//! — addon/transport strings can embed config-token URLs, and the
//! DB schema refuses free text for exactly that reason; the mapping
//! below reads only the error's variant/kind, never its payload.
//!
//! Policy: an addon with at least
//! [`DEGRADED_FAILURE_THRESHOLD`] consecutive recorded failures is
//! *degraded*. Degraded addons are deprioritized in fan-out spawn
//! order and, until [`DEGRADED_RECOVERY_PROBE_AFTER_SECS`] have
//! passed since their last recorded failure, skipped entirely —
//! fresh cache is still served, stale cache still falls back, and
//! the skipped row/outcome says why. Once the cooldown elapses the
//! next fan-out sends exactly **one** recovery-probe job for that
//! addon (its other catalogs stay skipped for that call); a probe
//! success clears the failure streak, a probe failure restarts the
//! cooldown. Explicit single-addon actions (opening details,
//! refresh/update preview) always probe: user intent outranks the
//! breaker, and they are the manual recovery path.
//!
//! A transient fault absorbed by the fan-out's single bounded
//! retry (see `service::fetch_addon_json_retrying`) records only
//! the job's final outcome: retry success is a success with no
//! failure streak, retry failure records the second error's kind.
//!
//! Deliberately not recorded: cache hits (no network evidence),
//! planning skips (disabled / unsupported / no manifest — asking
//! the wrong question is not ill health), soft-deadline `Pending`/pending-row
//! abandonments (stream and catalog paint-early) and deadline cut-offs of jobs that never started
//! (queue starvation is our scheduling, not the addon's fault),
//! panicked join tasks (outcome unknown), and local failures
//! (client construction, DB errors). Recording itself is
//! best-effort: a health write failure is logged (redacted) and
//! never fails the query that produced the outcome, and a health
//! *read* failure fails open (no skipping) rather than blanking a
//! screen.

use std::collections::HashMap;

use lighthouse_addon::{AddonError, HttpErrorKind};
use lighthouse_db::{Database, ExtensionErrorKind, ExtensionHealth};

use crate::service::{redact_text, ServiceError};

/// Consecutive recorded failures at which an addon is degraded:
/// deprioritized in fan-out and skipped between recovery probes.
pub const DEGRADED_FAILURE_THRESHOLD: i64 = 3;

/// Seconds after a degraded addon's last recorded failure before
/// the next fan-out may send it one recovery-probe job.
pub const DEGRADED_RECOVERY_PROBE_AFTER_SECS: i64 = 300;

/// Row/outcome message for a degraded skip. Static text: it must
/// never carry addon-supplied strings.
pub(crate) const DEGRADED_SKIP_MESSAGE: &str =
    "temporarily skipped: addon has failed repeatedly; will retry automatically";

/// One recorded fan-out outcome for one addon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HealthOutcome {
    Success,
    Failure(ExtensionErrorKind),
}

/// Map a transport error onto the closed health category. Reads
/// only the variant (and the HTTP error *kind*); payload strings —
/// which may carry token-bearing URLs — are never inspected, let
/// alone stored.
pub(crate) fn error_kind(error: &AddonError) -> ExtensionErrorKind {
    match error {
        AddonError::HttpStatus(_) => ExtensionErrorKind::HttpStatus,
        AddonError::Http(http) if http.kind() == HttpErrorKind::Timeout => {
            ExtensionErrorKind::Timeout
        }
        AddonError::Http(_) => ExtensionErrorKind::Network,
        AddonError::InvalidJson(_) => ExtensionErrorKind::InvalidResponse,
        AddonError::ResponseTooLarge => ExtensionErrorKind::ResponseTooLarge,
        // Manifest-shape validation failures (empty fields, bad
        // catalogs/artwork URLs, …).
        AddonError::EmptyField(_)
        | AddonError::EmptyResources
        | AddonError::EmptyTypes
        | AddonError::EmptyResourceName
        | AddonError::InvalidManifestField { .. }
        | AddonError::DuplicateCatalog { .. }
        | AddonError::EmptyCatalogField { .. }
        | AddonError::InvalidManifestUrl { .. } => ExtensionErrorKind::InvalidManifest,
        // Egress refusals, base-URL and trust-class mismatches are
        // policy/local-configuration outcomes, not a clean fit for
        // any reachability category.
        AddonError::InvalidBaseUrl(_)
        | AddonError::ClientTrustClassMismatch { .. }
        | AddonError::Egress(_) => ExtensionErrorKind::Unknown,
    }
}

/// Map a service-boundary error onto a health category, for paths
/// where the transport error was already converted (manifest
/// fetch/validate, meta validate). `None` means "not evidence
/// about the addon" (local DB/internal state, identity/consent
/// refusals, disabled/not-installed) and must not be recorded.
/// `NotFound` is `None` here because a definitive 404 proves the
/// addon answered; callers record that as a success explicitly.
pub(crate) fn service_error_kind(error: &ServiceError) -> Option<ExtensionErrorKind> {
    Some(match error {
        ServiceError::HttpStatus(_) => ExtensionErrorKind::HttpStatus,
        ServiceError::Network(_) => ExtensionErrorKind::Network,
        ServiceError::ResponseTooLarge => ExtensionErrorKind::ResponseTooLarge,
        ServiceError::InvalidResponse(_) => ExtensionErrorKind::InvalidResponse,
        ServiceError::InvalidManifest(_) => ExtensionErrorKind::InvalidManifest,
        ServiceError::InvalidUrl(_)
        | ServiceError::NotFound(_)
        | ServiceError::ExtensionNotFound(_)
        | ServiceError::ExtensionDisabled(_)
        | ServiceError::Unsupported(_)
        | ServiceError::IdentityConflict { .. }
        | ServiceError::ReconsentRequired { .. }
        | ServiceError::Database(_)
        | ServiceError::Internal(_) => return None,
    })
}

/// What a fan-out may do with one addon, from its recorded health.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GateDecision {
    /// Not degraded: query normally.
    Normal,
    /// Degraded, but the recovery cooldown has elapsed: query
    /// exactly one job for this addon in this fan-out, spawned
    /// after every healthy job.
    Probe,
    /// Degraded and still cooling down: do not query. Fresh/stale
    /// cache may still serve; otherwise the row/outcome reports
    /// the skip.
    Skip,
}

/// Snapshot of every recorded health row, loaded once per fan-out
/// (one query, not one per addon/catalog).
#[derive(Debug, Default)]
pub(crate) struct HealthGate {
    by_id: HashMap<String, ExtensionHealth>,
}

impl HealthGate {
    /// Load the snapshot. Fails open: a read error yields an empty
    /// gate (nothing skipped) and a redacted warning — health
    /// bookkeeping must never blank a screen.
    pub(crate) fn load(db: &Database) -> Self {
        match db.list_extension_health() {
            Ok(rows) => Self {
                by_id: rows
                    .into_iter()
                    .map(|row| (row.extension_id.clone(), row))
                    .collect(),
            },
            Err(e) => {
                tracing::warn!(
                    error = %redact_text(&e.to_string()),
                    "extension health read failed; fan-out proceeds ungated"
                );
                Self::default()
            }
        }
    }

    pub(crate) fn decision(&self, addon_id: &str, now: i64) -> GateDecision {
        let Some(health) = self.by_id.get(addon_id) else {
            return GateDecision::Normal;
        };
        if !health.is_degraded(DEGRADED_FAILURE_THRESHOLD) {
            return GateDecision::Normal;
        }
        // Cooldown runs from the last recorded failure (the last
        // check is the fallback for a row shape that should not
        // exist). A failure timestamp in the future means the
        // clock moved backwards after recording; elapsed time is
        // then unknowable, so fail open to a single probe rather
        // than skipping for an unbounded skew.
        let last_failure = health.last_failure_at.unwrap_or(health.last_checked_at);
        if last_failure > now
            || now.saturating_sub(last_failure) >= DEGRADED_RECOVERY_PROBE_AFTER_SECS
        {
            GateDecision::Probe
        } else {
            GateDecision::Skip
        }
    }
}

/// Aggregates one fan-out's per-job outcomes into one recorded
/// outcome per addon. An addon with ten catalogs failing in one
/// outage records one failure, not ten; any success in the call
/// wins over failures (the addon demonstrably answered), and the
/// first failure noted supplies the category — callers note in
/// deterministic plan order so the category is stable.
#[derive(Debug, Default)]
pub(crate) struct OutcomeCollector {
    order: Vec<String>,
    by_id: HashMap<String, HealthOutcome>,
}

impl OutcomeCollector {
    pub(crate) fn note(&mut self, addon_id: &str, outcome: HealthOutcome) {
        match self.by_id.get_mut(addon_id) {
            None => {
                self.order.push(addon_id.to_owned());
                self.by_id.insert(addon_id.to_owned(), outcome);
            }
            Some(existing) => {
                if outcome == HealthOutcome::Success {
                    *existing = HealthOutcome::Success;
                }
                // Failure after failure keeps the first category;
                // failure after success keeps the success.
            }
        }
    }

    /// Record every aggregated outcome, best-effort.
    pub(crate) fn flush(self, db: &Database, now: i64) {
        for addon_id in &self.order {
            if let Some(outcome) = self.by_id.get(addon_id) {
                record(db, addon_id, *outcome, now);
            }
        }
    }
}

/// Record one outcome, best-effort: failures are logged with the
/// addon id redacted and the closed kind only — never error text.
pub(crate) fn record(db: &Database, addon_id: &str, outcome: HealthOutcome, now: i64) {
    let result = match outcome {
        HealthOutcome::Success => db.record_extension_success(addon_id, now),
        HealthOutcome::Failure(kind) => db.record_extension_failure(addon_id, kind, now),
    };
    if let Err(e) = result {
        tracing::warn!(
            addon = %redact_text(addon_id),
            error = %redact_text(&e.to_string()),
            "extension health record failed"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::{now_secs, CatalogQuery, MetadataService};
    use crate::streams::{AddonOutcomeStatus, NotQueriedReason, StreamRequest};
    use crate::test_support::{FixtureResponse, FixtureServer};
    use lighthouse_core::MediaKind;
    use lighthouse_db::Database;

    const TOKEN: &str = "SECRETTOKEN1234567890";

    fn service() -> MetadataService {
        MetadataService::new(Database::open_in_memory().unwrap()).unwrap()
    }

    fn health(svc: &MetadataService, id: &str) -> ExtensionHealth {
        svc.extension_health(id).unwrap().unwrap()
    }

    /// Seed `failures` consecutive failures ending at `at`.
    fn seed_failures(svc: &MetadataService, id: &str, failures: i64, at: i64) {
        let db = svc.database();
        let db = db.lock().unwrap();
        for _ in 0..failures {
            db.record_extension_failure(id, ExtensionErrorKind::Network, at)
                .unwrap();
        }
    }

    #[test]
    fn error_kind_mapping_is_closed_and_token_free() {
        // Payload strings are never read into the recorded kind:
        // a token-bearing payload maps to the bare category.
        let cases = [
            (AddonError::HttpStatus(500), ExtensionErrorKind::HttpStatus),
            (
                AddonError::InvalidJson(format!("https://x.example/{TOKEN}")),
                ExtensionErrorKind::InvalidResponse,
            ),
            (
                AddonError::ResponseTooLarge,
                ExtensionErrorKind::ResponseTooLarge,
            ),
            (
                AddonError::EmptyField("id"),
                ExtensionErrorKind::InvalidManifest,
            ),
            (
                AddonError::InvalidBaseUrl(format!("https://x.example/{TOKEN}")),
                ExtensionErrorKind::Unknown,
            ),
        ];
        for (error, expected) in cases {
            let kind = error_kind(&error);
            assert_eq!(kind, expected);
            assert!(!kind.as_str().contains(TOKEN));
        }
        // Service-boundary mapping: local/consent outcomes are not
        // addon-health evidence.
        assert_eq!(
            service_error_kind(&ServiceError::Network(TOKEN.into())),
            Some(ExtensionErrorKind::Network)
        );
        assert_eq!(
            service_error_kind(&ServiceError::NotFound(TOKEN.into())),
            None
        );
        assert_eq!(
            service_error_kind(&ServiceError::ReconsentRequired { changes: vec![] }),
            None
        );
        assert_eq!(
            service_error_kind(&ServiceError::Internal(TOKEN.into())),
            None
        );
    }

    #[test]
    fn gate_decision_threshold_cooldown_and_clock_skew() {
        let db = Database::open_in_memory().unwrap();
        // Install a record directly so health rows can attach.
        let record = lighthouse_db::InstalledExtension {
            id: "org.example.gate".into(),
            name: "Gate".into(),
            version: "1.0.0".into(),
            manifest_url: Some("https://example.org/manifest.json".into()),
            transport_url: Some("https://example.org".into()),
            manifest_json: None,
            enabled: true,
            installed_at: 1,
            updated_at: 1,
        };
        db.install_extension(&record).unwrap();
        let now = 1_000_000;
        assert_eq!(
            HealthGate::load(&db).decision(&record.id, now),
            GateDecision::Normal,
            "no health row = never checked = normal"
        );
        for _ in 0..DEGRADED_FAILURE_THRESHOLD - 1 {
            db.record_extension_failure(&record.id, ExtensionErrorKind::Timeout, now)
                .unwrap();
        }
        assert_eq!(
            HealthGate::load(&db).decision(&record.id, now),
            GateDecision::Normal,
            "below threshold"
        );
        db.record_extension_failure(&record.id, ExtensionErrorKind::Timeout, now)
            .unwrap();
        let gate = HealthGate::load(&db);
        assert_eq!(gate.decision(&record.id, now), GateDecision::Skip);
        assert_eq!(
            gate.decision(&record.id, now + DEGRADED_RECOVERY_PROBE_AFTER_SECS - 1),
            GateDecision::Skip
        );
        assert_eq!(
            gate.decision(&record.id, now + DEGRADED_RECOVERY_PROBE_AFTER_SECS),
            GateDecision::Probe,
            "cooldown elapsed = one recovery probe"
        );
        assert_eq!(
            gate.decision(&record.id, now - 86_400),
            GateDecision::Probe,
            "clock moved backwards: fail open to a probe, never skip unboundedly"
        );
        db.record_extension_success(&record.id, now + 400).unwrap();
        assert_eq!(
            HealthGate::load(&db).decision(&record.id, now + 400),
            GateDecision::Normal,
            "probe success clears degradation"
        );
    }

    #[test]
    fn collector_aggregates_one_outcome_per_addon() {
        let mut collector = OutcomeCollector::default();
        collector.note("a", HealthOutcome::Failure(ExtensionErrorKind::Timeout));
        collector.note("a", HealthOutcome::Failure(ExtensionErrorKind::Network));
        collector.note("b", HealthOutcome::Failure(ExtensionErrorKind::HttpStatus));
        collector.note("b", HealthOutcome::Success);
        collector.note("c", HealthOutcome::Success);
        collector.note("c", HealthOutcome::Failure(ExtensionErrorKind::Network));
        assert_eq!(
            collector.by_id["a"],
            HealthOutcome::Failure(ExtensionErrorKind::Timeout),
            "first failure category wins"
        );
        assert_eq!(collector.by_id["b"], HealthOutcome::Success);
        assert_eq!(collector.by_id["c"], HealthOutcome::Success);
        assert_eq!(collector.order, ["a", "b", "c"]);
    }

    #[tokio::test]
    async fn catalog_fan_out_records_success_and_one_failure_per_addon() {
        let server = FixtureServer::start().await;
        let svc = service();
        let a = svc.install_extension(&server.url("/a")).await.unwrap();
        let broken = svc.install_extension(&server.url("/broken")).await.unwrap();
        // Install itself records nothing (identity is only
        // established by the fetch; see module docs).
        assert!(svc.extension_health(a.id()).unwrap().is_none());

        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        assert!(page.rows.iter().any(|r| !r.entries.is_empty()));
        let a_health = health(&svc, a.id());
        assert!(a_health.is_healthy(), "{a_health:?}");
        assert_eq!(a_health.consecutive_failures, 0);
        let broken_health = health(&svc, broken.id());
        assert_eq!(broken_health.consecutive_failures, 1);
        assert_eq!(
            broken_health.last_error_kind,
            Some(ExtensionErrorKind::HttpStatus)
        );

        // A has two browse catalogs; both 500ing in one fan-out is
        // one recorded failure, not two. (Fresh cache from the
        // first call would mask the fetch, so use a search query:
        // different cache keys, two search catalogs.)
        server.set_route(
            "/a/catalog/movie/search/search=fixture.json",
            FixtureResponse::status(500),
        );
        server.set_route(
            "/a/catalog/series/search/search=fixture.json",
            FixtureResponse::status(500),
        );
        let page = svc
            .catalogs(&CatalogQuery::search("fixture"))
            .await
            .unwrap();
        assert!(page
            .rows
            .iter()
            .filter(|r| r.addon_id == a.id())
            .all(|r| r.error.is_some()));
        assert_eq!(
            health(&svc, a.id()).consecutive_failures,
            1,
            "one outage, one failure, however many catalogs"
        );
    }

    #[tokio::test]
    async fn degraded_addon_skipped_then_single_probe_recovers() {
        let server = FixtureServer::start().await;
        let svc = service();
        let a = svc.install_extension(&server.url("/a")).await.unwrap();

        // Degraded, still cooling down: no network, skipped rows.
        seed_failures(&svc, a.id(), DEGRADED_FAILURE_THRESHOLD, now_secs());
        let hits = server.hits("/a/catalog/");
        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        assert_eq!(server.hits("/a/catalog/"), hits, "degraded = not queried");
        assert_eq!(page.rows.len(), 2, "rows are reported, not dropped");
        assert!(page.rows.iter().all(|r| r
            .error
            .as_deref()
            .is_some_and(|e| e.contains("temporarily skipped"))));
        assert_eq!(
            health(&svc, a.id()).consecutive_failures,
            DEGRADED_FAILURE_THRESHOLD,
            "a skip is not another failure"
        );

        // Cooldown elapsed (seeded in the past on a fresh service
        // so timestamps can be old): exactly one of A's two browse
        // catalogs is probed; success clears the streak.
        let svc = service();
        let a = svc.install_extension(&server.url("/a")).await.unwrap();
        seed_failures(
            &svc,
            a.id(),
            DEGRADED_FAILURE_THRESHOLD,
            now_secs() - DEGRADED_RECOVERY_PROBE_AFTER_SECS - 60,
        );
        let hits = server.hits("/a/catalog/");
        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        assert_eq!(
            server.hits("/a/catalog/") - hits,
            1,
            "one recovery probe job, not the whole catalog set"
        );
        assert_eq!(
            page.rows.iter().filter(|r| !r.entries.is_empty()).count(),
            1
        );
        assert_eq!(
            page.rows
                .iter()
                .filter(|r| r
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("temporarily skipped")))
                .count(),
            1
        );
        let recovered = health(&svc, a.id());
        assert!(recovered.is_healthy(), "{recovered:?}");
        assert_eq!(recovered.consecutive_failures, 0);

        // Next fan-out is normal again (the unprobed catalog now
        // fetches; the probed one may serve fresh cache).
        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        assert!(page
            .rows
            .iter()
            .all(|r| r.error.is_none() && !r.entries.is_empty()));
    }

    #[tokio::test]
    async fn degraded_probe_failure_restarts_cooldown_and_cache_still_serves() {
        let server = FixtureServer::start().await;
        let svc = service();
        let a = svc.install_extension(&server.url("/a")).await.unwrap();
        // Warm the cache, then degrade: fresh cache still serves
        // with no network even while degraded.
        svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        seed_failures(&svc, a.id(), DEGRADED_FAILURE_THRESHOLD, now_secs());
        let hits = server.hits("/a/catalog/");
        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        assert_eq!(server.hits("/a/catalog/"), hits);
        assert!(page
            .rows
            .iter()
            .all(|r| !r.entries.is_empty() && r.from_cache));

        // Probe failure: seeded past cooldown, catalogs now 500.
        let svc = service();
        let a = svc.install_extension(&server.url("/a")).await.unwrap();
        server.set_route("/a/catalog/movie/top.json", FixtureResponse::status(500));
        server.set_route("/a/catalog/series/top.json", FixtureResponse::status(500));
        seed_failures(
            &svc,
            a.id(),
            DEGRADED_FAILURE_THRESHOLD,
            now_secs() - DEGRADED_RECOVERY_PROBE_AFTER_SECS - 60,
        );
        let hits = server.hits("/a/catalog/");
        svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        assert_eq!(server.hits("/a/catalog/") - hits, 1, "single probe");
        let after = health(&svc, a.id());
        assert_eq!(after.consecutive_failures, DEGRADED_FAILURE_THRESHOLD + 1);
        assert_eq!(after.last_error_kind, Some(ExtensionErrorKind::HttpStatus));
        // Cooldown restarted from the probe failure: immediate
        // retry is skipped, no further network.
        let hits = server.hits("/a/catalog/");
        svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        assert_eq!(server.hits("/a/catalog/"), hits);
    }

    #[tokio::test]
    async fn details_and_refresh_record_and_always_probe() {
        let server = FixtureServer::start().await;
        let svc = service();
        let a = svc.install_extension(&server.url("/a")).await.unwrap();

        // Meta 500 records a failure; explicit details still query
        // a degraded addon (user intent = manual probe) and a
        // success clears the streak.
        server.set_route("/a/meta/movie/tt0000001.json", FixtureResponse::status(500));
        assert!(svc
            .details_by_id(a.id(), MediaKind::Movie, "tt0000001")
            .await
            .is_err());
        let failed = health(&svc, a.id());
        assert_eq!(failed.consecutive_failures, 1);
        assert_eq!(failed.last_error_kind, Some(ExtensionErrorKind::HttpStatus));

        seed_failures(&svc, a.id(), DEGRADED_FAILURE_THRESHOLD, now_secs());
        server.set_route(
            "/a/meta/movie/tt0000001.json",
            FixtureResponse::json(
                r#"{"meta":{"id":"tt0000001","type":"movie","name":"Fixture Film One"}}"#,
            ),
        );
        svc.details_by_id(a.id(), MediaKind::Movie, "tt0000001")
            .await
            .unwrap();
        assert!(health(&svc, a.id()).is_healthy());

        // A definitive 404 proves the addon answered: recorded as
        // success, not failure.
        seed_failures(&svc, a.id(), 1, now_secs());
        assert!(svc
            .details_by_id(a.id(), MediaKind::Movie, "tt9999999")
            .await
            .is_err());
        assert_eq!(health(&svc, a.id()).consecutive_failures, 0);

        // Refresh is the other manual probe: manifest fetch
        // success clears, failure records its kind.
        seed_failures(&svc, a.id(), DEGRADED_FAILURE_THRESHOLD, now_secs());
        svc.refresh_extension(a.id()).await.unwrap();
        assert!(health(&svc, a.id()).is_healthy());
        server.set_route("/a/manifest.json", FixtureResponse::status(503));
        assert!(svc.refresh_extension(a.id()).await.is_err());
        let failed = health(&svc, a.id());
        assert_eq!(failed.consecutive_failures, 1);
        assert_eq!(failed.last_error_kind, Some(ExtensionErrorKind::HttpStatus));
    }

    #[tokio::test]
    async fn stream_fan_out_records_and_degraded_is_not_queried() {
        let server = FixtureServer::start().await;
        server.set_route(
            "/s/manifest.json",
            FixtureResponse::json(
                r#"{"id":"org.example.dev-fixture-stream","version":"0.1.0",
                    "name":"Dev Fixture Stream (test only)",
                    "resources":["stream"],"types":["movie"],"catalogs":[]}"#,
            ),
        );
        server.set_route(
            "/s/stream/movie/tt0000001.json",
            FixtureResponse::status(500),
        );
        let svc = service();
        let s = svc.install_extension(&server.url("/s")).await.unwrap();
        let request = StreamRequest::new(MediaKind::Movie, "tt0000001");

        let resolution = svc.streams(&request).await.unwrap();
        assert_eq!(resolution.outcomes[0].status, AddonOutcomeStatus::Http(500));
        let failed = health(&svc, s.id());
        assert_eq!(failed.consecutive_failures, 1);
        assert_eq!(failed.last_error_kind, Some(ExtensionErrorKind::HttpStatus));

        // Degraded + cooling down: named not-queried outcome, no
        // network, no extra failure recorded.
        seed_failures(&svc, s.id(), DEGRADED_FAILURE_THRESHOLD, now_secs());
        let hits = server.hits("/s/stream/");
        let resolution = svc.streams(&request).await.unwrap();
        assert_eq!(server.hits("/s/stream/"), hits);
        assert_eq!(
            resolution.outcomes[0].status,
            AddonOutcomeStatus::Unsupported(NotQueriedReason::Degraded)
        );
        assert!(!resolution.outcomes[0].queried);
        assert_eq!(
            health(&svc, s.id()).consecutive_failures,
            DEGRADED_FAILURE_THRESHOLD + 1
        );

        // Wrong-shaped payload is an invalid-response failure, not
        // a success, once the addon is queryable again.
        let svc = service();
        let s = svc.install_extension(&server.url("/s")).await.unwrap();
        server.set_route(
            "/s/stream/movie/tt0000001.json",
            FixtureResponse::json(r#"{"nope":[]}"#),
        );
        let resolution = svc.streams(&request).await.unwrap();
        assert_eq!(resolution.outcomes[0].status, AddonOutcomeStatus::Invalid);
        assert_eq!(
            health(&svc, s.id()).last_error_kind,
            Some(ExtensionErrorKind::InvalidResponse)
        );
    }

    #[tokio::test]
    async fn stored_manifest_id_mismatch_fails_closed() {
        let server = FixtureServer::start().await;
        let svc = service();
        let a = svc.install_extension(&server.url("/a")).await.unwrap();
        assert!(svc
            .get_extension(a.id())
            .unwrap()
            .unwrap()
            .manifest
            .is_some());

        // Tamper/drift: stored manifest now claims a different id
        // than the record it is stored under. Query planning must
        // not run under the manifest's namespace while cache and
        // settings key off the record id.
        {
            let db = svc.database();
            let db = db.lock().unwrap();
            let mut record = db.get_installed_extension(a.id()).unwrap().unwrap();
            record.manifest_json = Some(
                record
                    .manifest_json
                    .unwrap()
                    .replace("org.example.dev-fixture-a", "org.example.impostor"),
            );
            db.install_extension(&record).unwrap();
        }
        let info = svc.get_extension(a.id()).unwrap().unwrap();
        assert!(info.manifest.is_none(), "mismatched manifest dropped");
        let hits = server.hits("/a/catalog/");
        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        assert_eq!(server.hits("/a/catalog/"), hits, "nothing planned/fetched");
        assert!(page.rows.iter().all(|r| r.error.is_some()));
    }
}

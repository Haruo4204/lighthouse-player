//! Curated default addon registry + first-launch seeding.
//!
//! Cinema ships `registry/default-addons.json` (embedded below):
//! verified manifest URLs and integration definitions for remote
//! Stremio-protocol services. No third-party backend code, API keys
//! or secrets are bundled. Each entry is classified by its terms:
//! `ship_default` entries auto-register on first launch,
//! `guided` entries are one-tap in-app enables / guided setup
//! (credentials, subscription, or terms that do not permit a silent
//! default), `opt_in` entries are listed only. See
//! `docs/audit/evidence/preconfigured-terms.md`.
//!
//! Seeding is idempotent and user-respecting: an entry recorded as
//! seeded is never reinstalled after the user removes it, enabled
//! state and per-addon settings are never touched by registry
//! updates, and a failed install (offline, provider down) is
//! reported and retried on a later launch instead of failing
//! startup or leaving an empty-looking app.
//!
//! Lifecycle invariants (all covered by tests below):
//! - Removal/disable is sticky across relaunches and registry
//!   version bumps; a registry update never re-enables, reinstalls,
//!   re-points (changed manifest URL), or reconfigures an entry the
//!   user already has or had. Reclassification does not override
//!   the user either: a dismissed guided entry reclassified
//!   `ship_default` is not auto-installed, and a removed
//!   ship-default reclassified `guided` is not re-offered. A
//!   registry manifest-URL change for an installed entry preserves
//!   the existing installation and is flagged in
//!   [`SeedReport::url_changes`], never applied silently.
//! - Installs are bound: the manifest is preview-fetched, its id
//!   must equal the registry entry id, and the install is confirmed
//!   via `install_extension_bound` with the previewed manifest's
//!   consent fingerprint. An id mismatch (or a manifest that flips
//!   between preview and confirm) persists nothing — in particular
//!   it never uninstalls a pre-existing addon that happens to carry
//!   the mismatched id.
//! - `registry_version` is monotonic in stored state, and a stale
//!   (downgraded) registry never silently installs or re-offers
//!   entries a newer registry may have reclassified.
//! - Corrupt lifecycle state is quarantined verbatim under a
//!   side key and seeding fails safe: current ship-defaults are
//!   marked seeded without installing, so corruption can never
//!   resurrect an addon the user removed.
//! - Credential providers are refused by every path here; they
//!   need the configure flow with the user's own credentials.
//! - State saves merge (union of seeded/dismissed ids, max
//!   version), so a dismissal recorded while seeding is fetching
//!   manifests is never clobbered by the seed's final save.

use serde::Deserialize;

use lighthouse_addon::{build_client_for_base, fetch_manifest_with_class};

use crate::service::{validate_addon_base, ExtensionInfo, MetadataService, ServiceError};

pub const EMBEDDED_REGISTRY_JSON: &str = include_str!("../../../registry/default-addons.json");

const SEEDED_KEY: &str = "default_addon_registry_state";
/// Verbatim copy of the first corrupt lifecycle-state value found,
/// kept for diagnosis. First corrupt value wins; later corruption
/// does not overwrite the evidence.
const QUARANTINE_KEY: &str = "default_addon_registry_state.quarantine";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegistryClass {
    ShipDefault,
    Guided,
    OptIn,
}

/// Unknown fields are rejected: the registry must never grow a
/// field this build does not understand (above all, nothing
/// secret-shaped may ride along silently).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegistryEntry {
    pub id: String,
    pub name: String,
    pub manifest_url: String,
    pub classification: RegistryClass,
    /// catalog / meta / stream / subtitles (informational, UI copy).
    #[serde(default)]
    pub provides: Vec<String>,
    /// True when the user must supply credentials/subscription.
    #[serde(default)]
    pub requires_credentials: bool,
    #[serde(default)]
    pub setup_note: Option<String>,
    /// Evidence URL for the classification decision.
    #[serde(default)]
    pub terms_evidence: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DefaultRegistry {
    pub registry_version: u32,
    #[serde(default)]
    pub addons: Vec<RegistryEntry>,
    /// Curation notes shipped in the JSON (not UI copy).
    #[serde(default)]
    pub notes: Option<String>,
    /// Registry curation date shipped in the JSON.
    #[serde(default)]
    pub updated: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistryError {
    Parse(String),
    Invalid(String),
}

impl std::fmt::Display for RegistryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Parse(e) => write!(f, "registry parse failed: {e}"),
            Self::Invalid(e) => write!(f, "registry invalid: {e}"),
        }
    }
}
impl std::error::Error for RegistryError {}

impl DefaultRegistry {
    pub fn embedded() -> Result<Self, RegistryError> {
        Self::parse(EMBEDDED_REGISTRY_JSON)
    }

    pub fn parse(json: &str) -> Result<Self, RegistryError> {
        let reg: Self =
            serde_json::from_str(json).map_err(|e| RegistryError::Parse(e.to_string()))?;
        reg.validate()?;
        Ok(reg)
    }

    fn validate(&self) -> Result<(), RegistryError> {
        if self.registry_version == 0 {
            return Err(RegistryError::Invalid("registry_version 0".into()));
        }
        let mut seen = std::collections::HashSet::new();
        let mut seen_urls = std::collections::HashSet::new();
        for e in &self.addons {
            if e.id.is_empty()
                || e.id.chars().any(|c| c.is_whitespace() || c.is_control())
                || e.name.trim().is_empty()
                || !seen.insert(&e.id)
                || !seen_urls.insert(&e.manifest_url)
            {
                return Err(RegistryError::Invalid(format!("bad/duplicate id {}", e.id)));
            }
            let url = &e.manifest_url;
            // HTTPS only, no embedded credentials, manifest endpoint.
            // The exact `/manifest.json` suffix also refuses query
            // strings/fragments, where a token could hide.
            if !url.starts_with("https://") || url.contains('@') || !url.ends_with("/manifest.json")
            {
                return Err(RegistryError::Invalid(format!(
                    "entry {} manifest_url not a credential-free https manifest",
                    e.id
                )));
            }
            if e.classification == RegistryClass::ShipDefault && e.requires_credentials {
                return Err(RegistryError::Invalid(format!(
                    "entry {} requires credentials but is ship_default",
                    e.id
                )));
            }
        }
        Ok(())
    }

    pub fn ship_defaults(&self) -> impl Iterator<Item = &RegistryEntry> {
        self.addons
            .iter()
            .filter(|e| e.classification == RegistryClass::ShipDefault)
    }
    pub fn guided(&self) -> impl Iterator<Item = &RegistryEntry> {
        self.addons
            .iter()
            .filter(|e| e.classification == RegistryClass::Guided)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SeedReport {
    pub installed: Vec<String>,
    pub already_present: Vec<String>,
    /// (entry id, error) — retried next launch, never fatal.
    pub failed: Vec<(String, String)>,
    /// (entry id, reason) deliberately not acted on this launch:
    /// stale-registry downgrade guard, corrupt-state recovery.
    /// Not a failure; nothing is retried until the condition
    /// changes (a current registry, a new entry id).
    pub skipped: Vec<(String, String)>,
    /// Guided entries awaiting one-tap enable / setup in UI.
    pub guided_pending: Vec<String>,
    /// (entry id, detail) the registry's manifest URL for an
    /// already-installed entry differs from the installed one.
    /// The existing installation is preserved exactly as-is
    /// (never silently re-pointed); this flags the divergence
    /// for the UI/user to resolve. The detail deliberately
    /// carries neither URL: an installed URL can embed a
    /// user-configured token.
    pub url_changes: Vec<(String, String)>,
}

// ---- Lifecycle state ---------------------------------------------------

enum StateLoad {
    Absent,
    Valid(serde_json::Value),
    /// Present but unparseable or wrong-shaped; carries the raw
    /// stored text for quarantine.
    Corrupt(String),
    /// Lock poisoned / DB read failed: state is unknown, so every
    /// caller must fail closed (install/offer nothing new).
    Unavailable,
}

/// Shape contract for stored state. Unknown keys are tolerated
/// (forward compatibility; they are preserved on save), but the
/// keys this build acts on must have exactly the expected types —
/// a half-readable state is corruption, not a partial truth.
fn state_shape_valid(state: &serde_json::Value) -> bool {
    let Some(obj) = state.as_object() else {
        return false;
    };
    for key in ["seeded_ids", "guided_dismissed_ids"] {
        if let Some(v) = obj.get(key) {
            let Some(arr) = v.as_array() else {
                return false;
            };
            if arr.iter().any(|i| !i.is_string()) {
                return false;
            }
        }
    }
    if let Some(v) = obj.get("registry_version") {
        if v.as_u64().is_none() {
            return false;
        }
    }
    true
}

fn load_state(service: &MetadataService) -> StateLoad {
    let db = service.database();
    let Ok(db) = db.lock() else {
        return StateLoad::Unavailable;
    };
    match db.get_app_setting_raw(SEEDED_KEY) {
        Ok(None) => StateLoad::Absent,
        Ok(Some(raw)) => match serde_json::from_str::<serde_json::Value>(&raw) {
            Ok(value) if state_shape_valid(&value) => StateLoad::Valid(value),
            _ => StateLoad::Corrupt(raw),
        },
        Err(_) => StateLoad::Unavailable,
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Preserve the first corrupt state value verbatim (as a JSON
/// string) under the quarantine key. Never logs the raw value.
fn quarantine_raw(db: &lighthouse_db::Database, raw: &str) {
    match db.get_app_setting_raw(QUARANTINE_KEY) {
        Ok(None) => {
            let _ = db.set_app_setting(
                QUARANTINE_KEY,
                &serde_json::Value::String(raw.to_owned()),
                now_secs(),
            );
            tracing::warn!("registry lifecycle state corrupt; quarantined, seeding fails safe");
        }
        Ok(Some(_)) => {
            tracing::warn!("registry lifecycle state corrupt; earlier quarantine preserved");
        }
        Err(_) => {}
    }
}

fn ids_of(state: &serde_json::Value, key: &str) -> Vec<String> {
    state
        .get(key)
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Merge two state snapshots: seeded/dismissed ids union (they are
/// sticky and never legitimately removed), registry version max,
/// unknown keys preserved from both with `incoming` winning.
/// This is what makes concurrent seed/dismiss saves safe.
fn merge_state(current: &serde_json::Value, incoming: &serde_json::Value) -> serde_json::Value {
    let mut merged = current.clone();
    if let (Some(dst), Some(src)) = (merged.as_object_mut(), incoming.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    for key in ["seeded_ids", "guided_dismissed_ids"] {
        // Only write the key if either side carries it: absence of
        // `seeded_ids` after corrupt-state recovery is meaningful
        // (see `dismiss_guided`), and union must not invent it.
        if current.get(key).is_none() && incoming.get(key).is_none() {
            continue;
        }
        let mut union = ids_of(current, key);
        for id in ids_of(incoming, key) {
            if !union.contains(&id) {
                union.push(id);
            }
        }
        merged[key] = serde_json::json!(union);
    }
    let version = current
        .get("registry_version")
        .and_then(|v| v.as_u64())
        .unwrap_or(0)
        .max(
            incoming
                .get("registry_version")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
        );
    if current.get("registry_version").is_some() || incoming.get("registry_version").is_some() {
        merged["registry_version"] = serde_json::json!(version);
    }
    merged
}

/// Persist state, merging with whatever is currently stored so a
/// concurrent dismissal/seed is never clobbered. A corrupt stored
/// value is quarantined before being replaced.
fn save_state(service: &MetadataService, incoming: &serde_json::Value) -> Result<(), ServiceError> {
    let db = service.database();
    let db = db
        .lock()
        .map_err(|_| ServiceError::Internal("database lock poisoned".into()))?;
    let to_write = match db.get_app_setting_raw(SEEDED_KEY) {
        Ok(None) => incoming.clone(),
        Ok(Some(raw)) => match serde_json::from_str::<serde_json::Value>(&raw) {
            Ok(current) if state_shape_valid(&current) => merge_state(&current, incoming),
            _ => {
                quarantine_raw(&db, &raw);
                incoming.clone()
            }
        },
        Err(e) => return Err(ServiceError::from(e)),
    };
    db.set_app_setting(SEEDED_KEY, &to_write, now_secs())
        .map_err(ServiceError::from)
}

// ---- Bound install -----------------------------------------------------

/// Preview-fetch the entry's manifest, require its id to equal the
/// registry id, then confirm via the fingerprint-bound install.
/// Nothing is persisted on mismatch or on a manifest that changes
/// between preview and confirm, and no pre-existing addon is ever
/// uninstalled to clean up after a mismatch.
async fn bound_install(
    service: &MetadataService,
    entry: &RegistryEntry,
) -> Result<ExtensionInfo, ServiceError> {
    let (base, class) = validate_addon_base(&entry.manifest_url)?;
    let client = build_client_for_base(&base, class).map_err(ServiceError::from)?;
    let manifest = fetch_manifest_with_class(&client, &base, class)
        .await
        .map_err(ServiceError::from)?;
    if manifest.id != entry.id {
        return Err(ServiceError::Unsupported(format!(
            "manifest answered with different id {}; refusing to install as {}",
            manifest.id, entry.id
        )));
    }
    let fingerprint = MetadataService::manifest_consent_fingerprint(&manifest);
    service
        .install_extension_bound(&entry.manifest_url, &entry.id, &fingerprint)
        .await
}

// ---- Seeding -----------------------------------------------------------

/// First-launch / registry-update seeding. Safe to call every
/// launch: already-seeded entries are skipped even if the user
/// uninstalled or disabled them (user config is preserved), new
/// ship-default entries from a newer registry are added, guided
/// entries are reported for the UI and never silently enabled.
pub async fn seed_default_addons(
    service: &MetadataService,
    registry: &DefaultRegistry,
) -> Result<SeedReport, ServiceError> {
    let installed: Vec<(String, Option<String>)> = service
        .list_extensions()?
        .into_iter()
        .map(|i| (i.id().to_owned(), i.record.manifest_url.clone()))
        .collect();
    let installed_ids: Vec<String> = installed.iter().map(|(id, _)| id.clone()).collect();

    let mut report = SeedReport::default();
    let mut state = match load_state(service) {
        StateLoad::Absent => serde_json::json!({}),
        StateLoad::Valid(state) => state,
        StateLoad::Corrupt(raw) => {
            // Fail safe: quarantine the evidence and mark every
            // current ship-default as seeded *without* installing,
            // so a removed default can never be resurrected by
            // corruption. New entry ids in a future registry still
            // seed normally; guided entries are re-offered once
            // (dismissal is sticky again from here).
            {
                let db = service.database();
                if let Ok(db) = db.lock() {
                    quarantine_raw(&db, &raw);
                };
            }
            report.skipped.push((
                "registry_state".into(),
                "corrupt lifecycle state quarantined; current defaults marked \
                 seeded without installing"
                    .into(),
            ));
            serde_json::json!({
                "seeded_ids": registry.ship_defaults().map(|e| e.id.clone()).collect::<Vec<_>>(),
                "guided_dismissed_ids": [],
                "registry_version": registry.registry_version,
                "recovered_from_corrupt_state": true,
            })
        }
        StateLoad::Unavailable => {
            return Err(ServiceError::Internal(
                "registry lifecycle state unavailable; refusing to seed blind".into(),
            ));
        }
    };

    // A dismissal recorded against corrupt state writes no
    // `seeded_ids` (it cannot know the defaults); the recovery
    // flag plus absent seeded list means "mark current defaults
    // seeded, install none of them" here.
    let recovered_without_seeded = state
        .get("recovered_from_corrupt_state")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        && state.get("seeded_ids").is_none();
    let mut seeded: Vec<String> = if recovered_without_seeded {
        report.skipped.push((
            "registry_state".into(),
            "recovered from corrupt lifecycle state; current defaults marked \
             seeded without installing"
                .into(),
        ));
        registry.ship_defaults().map(|e| e.id.clone()).collect()
    } else {
        ids_of(&state, "seeded_ids")
    };
    let dismissed = ids_of(&state, "guided_dismissed_ids");
    let seen_version = state
        .get("registry_version")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    // Monotonicity: a registry older than one already seen (app
    // rollback, stale embed) must not silently install or re-offer
    // entries the newer registry may have reclassified/removed.
    let downgrade = (registry.registry_version as u64) < seen_version;

    // Registry URL change for an installed entry: preserve the
    // existing installation untouched and flag the divergence in
    // the report — never silently re-point (or silently ignore)
    // it, whatever the entry's current classification. Flagged
    // on every seed until the user resolves it; resolving is a
    // user act (reinstall/reconfigure), not seeding's.
    for entry in &registry.addons {
        if let Some((_, Some(installed_url))) = installed.iter().find(|(id, _)| id == &entry.id) {
            if installed_url.trim_end_matches('/') != entry.manifest_url.trim_end_matches('/') {
                report.url_changes.push((
                    entry.id.clone(),
                    "registry manifest URL changed for installed entry; \
                     existing installation preserved, not re-pointed"
                        .into(),
                ));
            }
        }
    }

    // Preflight: if lifecycle state cannot be persisted, install
    // nothing — an unrecorded seed could resurrect after removal.
    let has_candidate = !downgrade
        && registry.ship_defaults().any(|e| {
            !e.requires_credentials
                && !seeded.contains(&e.id)
                && !dismissed.contains(&e.id)
                && !installed_ids.contains(&e.id)
        });
    if has_candidate {
        save_state(service, &state)?;
    }

    for entry in registry.ship_defaults() {
        if seeded.contains(&entry.id) {
            report.already_present.push(entry.id.clone());
            continue;
        }
        if installed_ids.contains(&entry.id) {
            // User installed it themselves (possibly disabled, with
            // settings): record as seeded, touch nothing.
            seeded.push(entry.id.clone());
            report.already_present.push(entry.id.clone());
            continue;
        }
        if dismissed.contains(&entry.id) {
            // Dismissed/completed as a guided entry, since
            // reclassified ship_default: the user's dismissal
            // wins over the reclassification — never auto-install.
            // Tombstone it as seeded so the refusal is permanent
            // even if classifications flip again.
            seeded.push(entry.id.clone());
            report.skipped.push((
                entry.id.clone(),
                "previously dismissed as guided; reclassification to \
                 ship_default does not override dismissal"
                    .into(),
            ));
            continue;
        }
        if entry.requires_credentials {
            // Parse-time validation refuses this; refuse again here
            // so a directly-constructed registry cannot bypass it.
            report.failed.push((
                entry.id.clone(),
                "ship_default requires credentials; refusing silent install".into(),
            ));
            continue;
        }
        if downgrade {
            report.skipped.push((
                entry.id.clone(),
                format!(
                    "registry version {} is older than seen version {seen_version}; \
                     refusing silent install from a stale registry",
                    registry.registry_version
                ),
            ));
            continue;
        }
        match bound_install(service, entry).await {
            Ok(_) => {
                seeded.push(entry.id.clone());
                report.installed.push(entry.id.clone());
            }
            Err(e) => report.failed.push((entry.id.clone(), e.to_string())),
        }
    }
    for entry in registry.guided() {
        // `seeded` here means the entry was already delivered as a
        // ship-default (and since removed, or it would be
        // installed above): reclassification to guided must not
        // re-offer what the user already had and removed.
        if installed_ids.contains(&entry.id)
            || dismissed.contains(&entry.id)
            || seeded.contains(&entry.id)
        {
            continue;
        }
        if downgrade {
            report.skipped.push((
                entry.id.clone(),
                format!(
                    "registry version {} is older than seen version {seen_version}; \
                     not re-offering guided entry from a stale registry",
                    registry.registry_version
                ),
            ));
            continue;
        }
        report.guided_pending.push(entry.id.clone());
    }
    state["seeded_ids"] = serde_json::json!(seeded);
    state["registry_version"] =
        serde_json::json!(seen_version.max(registry.registry_version as u64));
    save_state(service, &state)?;
    Ok(report)
}

/// One-tap guided enable: the user's tap is the consent act, then
/// the bound install path (preview fetch, registry-id check,
/// consent-fingerprint confirm, behavior-hint gating, health
/// recording) runs. Nothing is fetched before this is called.
/// Credential providers are refused here — they need the configure
/// flow with the user's own credentials, never a bundled secret.
/// Non-guided entries are refused too: ship-defaults seed (or
/// don't) by classification, opt-ins are manual-only.
///
/// Note the app's UI flow additionally shows a manifest preview
/// sheet and confirms via [`enable_guided_bound`] with that
/// preview's fingerprint; this entry point binds the install to
/// the manifest fetched at tap time and to the registry id, which
/// is the strongest binding available without a shown preview.
///
/// On success the entry is recorded as completed/dismissed, so
/// uninstalling it later never re-offers it as a fresh suggestion.
pub async fn enable_guided(
    service: &MetadataService,
    entry: &RegistryEntry,
) -> Result<ExtensionInfo, ServiceError> {
    check_guided_enableable(entry)?;
    let info = bound_install(service, entry).await?;
    dismiss_guided(service, &entry.id);
    Ok(info)
}

/// Guided enable bound to a manifest preview the user was shown:
/// `consent_fingerprint` is
/// [`MetadataService::manifest_consent_fingerprint`] over the
/// previewed manifest, and the confirm fetch must answer with the
/// registry id and that exact scope or nothing is persisted.
pub async fn enable_guided_bound(
    service: &MetadataService,
    entry: &RegistryEntry,
    consent_fingerprint: &str,
) -> Result<ExtensionInfo, ServiceError> {
    check_guided_enableable(entry)?;
    let info = service
        .install_extension_bound(&entry.manifest_url, &entry.id, consent_fingerprint)
        .await?;
    dismiss_guided(service, &entry.id);
    Ok(info)
}

fn check_guided_enableable(entry: &RegistryEntry) -> Result<(), ServiceError> {
    if entry.requires_credentials {
        return Err(ServiceError::Unsupported(format!(
            "{} requires personal credentials; use guided setup",
            entry.id
        )));
    }
    if entry.classification != RegistryClass::Guided {
        return Err(ServiceError::Unsupported(format!(
            "{} is not a guided entry; refusing guided enable",
            entry.id
        )));
    }
    Ok(())
}

/// Record a guided entry as dismissed/completed so it is never
/// re-offered (sticky across registry updates and uninstalls).
/// Best-effort: a poisoned DB lock drops the dismissal (logged by
/// the save path's absence) rather than failing the caller, but
/// corrupt stored state is quarantined — never silently replaced
/// in a way that loses seeded ids (see the recovery flag).
pub fn dismiss_guided(service: &MetadataService, entry_id: &str) {
    if entry_id.trim().is_empty() {
        return;
    }
    let mut state = match load_state(service) {
        StateLoad::Absent => serde_json::json!({}),
        StateLoad::Valid(state) => state,
        StateLoad::Corrupt(raw) => {
            let db = service.database();
            if let Ok(db) = db.lock() {
                quarantine_raw(&db, &raw);
            };
            // No `seeded_ids` key: this path cannot know the
            // ship-defaults, and inventing an empty list would
            // resurrect removed defaults at next seed. The flag
            // tells seeding to mark current defaults seeded.
            serde_json::json!({ "recovered_from_corrupt_state": true })
        }
        StateLoad::Unavailable => return,
    };
    let mut ids = ids_of(&state, "guided_dismissed_ids");
    if !ids.iter().any(|i| i == entry_id) {
        ids.push(entry_id.to_owned());
    }
    state["guided_dismissed_ids"] = serde_json::json!(ids);
    if let Err(e) = save_state(service, &state) {
        tracing::warn!(error = %e, "guided dismissal could not be persisted");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{FixtureResponse, FixtureServer};
    use lighthouse_db::Database;

    const A: &str = "org.example.dev-fixture-a";
    const B: &str = "org.example.dev-fixture-b";

    fn entry(id: &str, class: &str, creds: bool) -> String {
        format!(
            r#"{{"id":"{id}","name":"{id}","manifest_url":"https://example.org/{id}/manifest.json","classification":"{class}","requires_credentials":{creds}}}"#
        )
    }

    fn reg_entry(
        server: &FixtureServer,
        id: &str,
        path: &str,
        class: RegistryClass,
    ) -> RegistryEntry {
        RegistryEntry {
            id: id.into(),
            name: id.into(),
            manifest_url: format!("{}{path}", server.base),
            classification: class,
            provides: vec![],
            requires_credentials: false,
            setup_note: None,
            terms_evidence: None,
        }
    }

    fn svc() -> MetadataService {
        MetadataService::new(Database::open_in_memory().unwrap()).unwrap()
    }

    fn stored_state(svc: &MetadataService) -> serde_json::Value {
        let db = svc.database();
        let db = db.lock().unwrap();
        db.get_app_setting(SEEDED_KEY).unwrap().unwrap()
    }

    fn set_setting(svc: &MetadataService, id: &str, key: &str, value: serde_json::Value) {
        let db = svc.database();
        let db = db.lock().unwrap();
        db.set_extension_setting(id, key, &value, 1_700_000_000)
            .unwrap();
    }

    fn get_setting(svc: &MetadataService, id: &str, key: &str) -> Option<serde_json::Value> {
        let db = svc.database();
        let db = db.lock().unwrap();
        db.get_extension_setting(id, key).unwrap()
    }

    #[test]
    fn embedded_registry_parses_and_validates() {
        let reg = DefaultRegistry::embedded().expect("embedded registry");
        assert!(reg.registry_version >= 1);
        // No silent auto-enable in the shipped registry today, and
        // no credential provider is ever a ship-default.
        assert!(reg.ship_defaults().all(|e| !e.requires_credentials));
    }

    #[test]
    fn rejects_http_credentials_and_credential_defaults() {
        let bad = format!(
            r#"{{"registry_version":1,"addons":[{}]}}"#,
            entry("a", "ship_default", true)
        );
        assert!(DefaultRegistry::parse(&bad).is_err());
        let http = r#"{"registry_version":1,"addons":[{"id":"a","name":"a","manifest_url":"http://x.example/manifest.json","classification":"guided"}]}"#;
        assert!(DefaultRegistry::parse(http).is_err());
        let cred = r#"{"registry_version":1,"addons":[{"id":"a","name":"a","manifest_url":"https://user:pass@x.example/manifest.json","classification":"guided"}]}"#;
        assert!(DefaultRegistry::parse(cred).is_err());
        // Token hiding in a query string: suffix check refuses it.
        let query = r#"{"registry_version":1,"addons":[{"id":"a","name":"a","manifest_url":"https://x.example/manifest.json?api_key=zzz","classification":"guided"}]}"#;
        assert!(DefaultRegistry::parse(query).is_err());
    }

    #[test]
    fn unknown_registry_fields_rejected() {
        // A secret-shaped field must fail loudly, never ride along.
        let secret = r#"{"registry_version":1,"addons":[{"id":"a","name":"a","manifest_url":"https://x.example/manifest.json","classification":"guided","api_key":"zzz"}]}"#;
        assert!(DefaultRegistry::parse(secret).is_err());
        let top = r#"{"registry_version":1,"addons":[],"token":"zzz"}"#;
        assert!(DefaultRegistry::parse(top).is_err());
    }

    #[test]
    fn duplicate_ids_rejected() {
        let dup = format!(
            r#"{{"registry_version":1,"addons":[{},{}]}}"#,
            entry("a", "guided", false),
            entry("a", "opt_in", false)
        );
        assert!(DefaultRegistry::parse(&dup).is_err());
    }

    #[tokio::test]
    async fn seeding_installs_defaults_once_and_respects_removal() {
        let server = FixtureServer::start().await;
        let svc = svc();
        let reg = DefaultRegistry {
            registry_version: 1,
            addons: vec![
                reg_entry(&server, A, "/a/manifest.json", RegistryClass::ShipDefault),
                reg_entry(&server, B, "/b/manifest.json", RegistryClass::Guided),
            ],
            notes: None,
            updated: None,
        };
        let r = seed_default_addons(&svc, &reg).await.unwrap();
        assert_eq!(r.installed, [A]);
        assert_eq!(r.guided_pending, [B]);
        assert_eq!(svc.list_extensions().unwrap().len(), 1);
        // User removes it; registry update must not reinstall.
        assert!(svc.uninstall_extension(A).unwrap());
        let r2 = seed_default_addons(&svc, &reg).await.unwrap();
        assert!(r2.installed.is_empty());
        assert!(svc.list_extensions().unwrap().is_empty());
    }

    #[tokio::test]
    async fn seeding_idempotent_and_disable_sticky() {
        let server = FixtureServer::start().await;
        let svc = svc();
        let reg = |v| DefaultRegistry {
            registry_version: v,
            addons: vec![reg_entry(
                &server,
                A,
                "/a/manifest.json",
                RegistryClass::ShipDefault,
            )],
            notes: None,
            updated: None,
        };
        seed_default_addons(&svc, &reg(1)).await.unwrap();
        let hits_after_seed = server.hits("/a/manifest.json");
        assert!(hits_after_seed >= 1);
        assert!(svc.set_extension_enabled(A, false).unwrap());
        // Relaunch + registry version bump: no refetch, no re-enable.
        let r = seed_default_addons(&svc, &reg(2)).await.unwrap();
        assert!(r.installed.is_empty() && r.failed.is_empty());
        assert_eq!(r.already_present, [A]);
        assert_eq!(server.hits("/a/manifest.json"), hits_after_seed);
        let infos = svc.list_extensions().unwrap();
        assert_eq!(infos.len(), 1);
        assert!(!infos[0].enabled(), "disable must be sticky");
        assert_eq!(stored_state(&svc)["registry_version"], 2);
    }

    #[tokio::test]
    async fn registry_update_preserves_user_config_and_adds_new_default() {
        let server = FixtureServer::start().await;
        server.set_route(
            "/c/manifest.json",
            FixtureResponse::json(
                r#"{"id":"org.example.dev-fixture-c","version":"0.1.0",
                    "name":"Dev Fixture Addon C (test only)",
                    "resources":["catalog"],"types":["movie"],
                    "catalogs":[{"type":"movie","id":"top","name":"Fixture C Top"}]}"#,
            ),
        );
        let svc = svc();
        let v1 = DefaultRegistry {
            registry_version: 1,
            addons: vec![
                reg_entry(&server, A, "/a/manifest.json", RegistryClass::ShipDefault),
                reg_entry(&server, B, "/b/manifest.json", RegistryClass::Guided),
            ],
            notes: None,
            updated: None,
        };
        seed_default_addons(&svc, &v1).await.unwrap();
        // User config: disable A, store a per-addon setting, dismiss B.
        assert!(svc.set_extension_enabled(A, false).unwrap());
        set_setting(&svc, A, "quality", serde_json::json!("hd"));
        dismiss_guided(&svc, B);
        let a_url_before = svc.list_extensions().unwrap()[0]
            .record
            .manifest_url
            .clone();

        // v2: A re-pointed at a different URL, B still guided,
        // C is a new ship-default, D a new guided entry.
        let v2 = DefaultRegistry {
            registry_version: 2,
            addons: vec![
                reg_entry(
                    &server,
                    A,
                    "/broken/manifest.json",
                    RegistryClass::ShipDefault,
                ),
                reg_entry(&server, B, "/b/manifest.json", RegistryClass::Guided),
                reg_entry(
                    &server,
                    "org.example.dev-fixture-c",
                    "/c/manifest.json",
                    RegistryClass::ShipDefault,
                ),
                reg_entry(
                    &server,
                    "org.example.dev-fixture-d",
                    "/d/manifest.json",
                    RegistryClass::Guided,
                ),
            ],
            notes: None,
            updated: None,
        };
        let r = seed_default_addons(&svc, &v2).await.unwrap();
        assert_eq!(r.installed, ["org.example.dev-fixture-c"]);
        assert_eq!(r.guided_pending, ["org.example.dev-fixture-d"]);
        let infos = svc.list_extensions().unwrap();
        let a = infos.iter().find(|i| i.id() == A).unwrap();
        assert!(!a.enabled(), "update must not re-enable");
        assert_eq!(
            a.record.manifest_url, a_url_before,
            "update must not re-point"
        );
        assert_eq!(
            get_setting(&svc, A, "quality"),
            Some(serde_json::json!("hd")),
            "update must preserve per-addon settings"
        );
        // Removal of the newly seeded default is sticky too.
        assert!(svc
            .uninstall_extension("org.example.dev-fixture-c")
            .unwrap());
        let r2 = seed_default_addons(&svc, &v2).await.unwrap();
        assert!(r2.installed.is_empty());
        assert!(svc
            .list_extensions()
            .unwrap()
            .iter()
            .all(|i| i.id() != "org.example.dev-fixture-c"));
    }

    #[tokio::test]
    async fn manifest_id_mismatch_refused_and_preexisting_untouched() {
        let server = FixtureServer::start().await;
        let svc = svc();
        // User already installed B themselves, disabled, configured.
        svc.install_extension(&server.url("/b/manifest.json"))
            .await
            .unwrap();
        assert!(svc.set_extension_enabled(B, false).unwrap());
        set_setting(&svc, B, "quality", serde_json::json!("sd"));
        // Registry expects a different id at B's URL (provider
        // changed identity / registry is stale): refuse, persist
        // nothing, and above all do not uninstall the user's B.
        let reg = DefaultRegistry {
            registry_version: 1,
            addons: vec![reg_entry(
                &server,
                "org.example.expected",
                "/b/manifest.json",
                RegistryClass::ShipDefault,
            )],
            notes: None,
            updated: None,
        };
        let r = seed_default_addons(&svc, &reg).await.unwrap();
        assert!(r.installed.is_empty());
        assert_eq!(r.failed.len(), 1);
        assert_eq!(r.failed[0].0, "org.example.expected");
        let infos = svc.list_extensions().unwrap();
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].id(), B);
        assert!(!infos[0].enabled());
        assert_eq!(
            get_setting(&svc, B, "quality"),
            Some(serde_json::json!("sd"))
        );
        // Not marked seeded: a fixed provider can still seed later.
        let r2 = seed_default_addons(&svc, &reg).await.unwrap();
        assert_eq!(r2.failed.len(), 1);
    }

    #[tokio::test]
    async fn enable_guided_sticky_completion_and_refusals() {
        let server = FixtureServer::start().await;
        let svc = svc();
        let guided_b = reg_entry(&server, B, "/b/manifest.json", RegistryClass::Guided);
        let info = enable_guided(&svc, &guided_b).await.unwrap();
        assert_eq!(info.id(), B);
        let reg = DefaultRegistry {
            registry_version: 1,
            addons: vec![guided_b.clone()],
            notes: None,
            updated: None,
        };
        let r = seed_default_addons(&svc, &reg).await.unwrap();
        assert!(r.guided_pending.is_empty());
        // Completion is sticky: uninstall does not re-offer it.
        assert!(svc.uninstall_extension(B).unwrap());
        let r = seed_default_addons(&svc, &reg).await.unwrap();
        assert!(
            r.guided_pending.is_empty(),
            "completed guided entry re-offered"
        );

        // Id mismatch: refused, nothing installed, not dismissed.
        let wrong = reg_entry(
            &server,
            "org.example.wrong",
            "/b/manifest.json",
            RegistryClass::Guided,
        );
        assert!(enable_guided(&svc, &wrong).await.is_err());
        assert!(svc.list_extensions().unwrap().is_empty());
        let reg = DefaultRegistry {
            registry_version: 1,
            addons: vec![wrong],
            notes: None,
            updated: None,
        };
        let r = seed_default_addons(&svc, &reg).await.unwrap();
        assert_eq!(r.guided_pending, ["org.example.wrong"]);

        // Credential provider: refused before any fetch.
        let mut cred = reg_entry(
            &server,
            "org.example.cred",
            "/cred/manifest.json",
            RegistryClass::Guided,
        );
        cred.requires_credentials = true;
        assert!(matches!(
            enable_guided(&svc, &cred).await,
            Err(ServiceError::Unsupported(_))
        ));
        assert_eq!(server.hits("/cred/"), 0);

        // Non-guided classifications cannot use the guided path.
        for class in [RegistryClass::ShipDefault, RegistryClass::OptIn] {
            let e = reg_entry(&server, A, "/a/manifest.json", class);
            assert!(enable_guided(&svc, &e).await.is_err());
        }
        assert_eq!(server.hits("/a/manifest.json"), 0);
    }

    #[tokio::test]
    async fn enable_guided_bound_requires_preview_fingerprint() {
        let server = FixtureServer::start().await;
        let svc = svc();
        let guided_b = reg_entry(&server, B, "/b/manifest.json", RegistryClass::Guided);
        // Wrong fingerprint: bound install refuses, persists nothing.
        assert!(enable_guided_bound(&svc, &guided_b, "deadbeef")
            .await
            .is_err());
        assert!(svc.list_extensions().unwrap().is_empty());
        // Fingerprint of the exact fixture-B manifest the preview
        // would have shown: installs.
        let raw: serde_json::Value = serde_json::from_str(
            r#"{"id":"org.example.dev-fixture-b","version":"0.2.0",
                "name":"Dev Fixture Addon B (test only)",
                "resources":["catalog","meta"],"types":["movie"],
                "catalogs":[{"type":"movie","id":"search","name":"Fixture B Search",
                  "extra":[{"name":"search","isRequired":true}]}]}"#,
        )
        .unwrap();
        let manifest =
            <lighthouse_addon::Manifest as serde::Deserialize>::deserialize(&raw).unwrap();
        let fingerprint = MetadataService::manifest_consent_fingerprint(&manifest);
        let info = enable_guided_bound(&svc, &guided_b, &fingerprint)
            .await
            .unwrap();
        assert_eq!(info.id(), B);
    }

    #[tokio::test]
    async fn credential_ship_default_refused_at_seed() {
        let server = FixtureServer::start().await;
        let svc = svc();
        let mut e = reg_entry(
            &server,
            "org.example.cred",
            "/cred/manifest.json",
            RegistryClass::ShipDefault,
        );
        e.requires_credentials = true;
        let reg = DefaultRegistry {
            registry_version: 1,
            addons: vec![e],
            notes: None,
            updated: None,
        };
        let r = seed_default_addons(&svc, &reg).await.unwrap();
        assert!(r.installed.is_empty());
        assert_eq!(r.failed.len(), 1);
        assert_eq!(server.hits("/cred/"), 0);
        assert!(svc.list_extensions().unwrap().is_empty());
    }

    #[tokio::test]
    async fn hinted_default_never_silently_enabled() {
        let server = FixtureServer::start().await;
        server.set_route(
            "/hinted/manifest.json",
            FixtureResponse::json(
                r#"{"id":"org.example.hinted","version":"0.1.0",
                    "name":"Hinted Fixture (test only)",
                    "resources":["catalog"],"types":["movie"],
                    "catalogs":[{"type":"movie","id":"top","name":"Hinted Top"}],
                    "behaviorHints":{"adult":true}}"#,
            ),
        );
        let svc = svc();
        let reg = DefaultRegistry {
            registry_version: 1,
            addons: vec![reg_entry(
                &server,
                "org.example.hinted",
                "/hinted/manifest.json",
                RegistryClass::ShipDefault,
            )],
            notes: None,
            updated: None,
        };
        let r = seed_default_addons(&svc, &reg).await.unwrap();
        assert_eq!(r.installed, ["org.example.hinted"]);
        let infos = svc.list_extensions().unwrap();
        assert!(!infos[0].enabled(), "hinted default must start disabled");
    }

    #[tokio::test]
    async fn corrupt_state_quarantined_and_removal_sticky() {
        let server = FixtureServer::start().await;
        let svc = svc();
        let reg = DefaultRegistry {
            registry_version: 1,
            addons: vec![
                reg_entry(&server, A, "/a/manifest.json", RegistryClass::ShipDefault),
                reg_entry(&server, B, "/b/manifest.json", RegistryClass::Guided),
            ],
            notes: None,
            updated: None,
        };
        seed_default_addons(&svc, &reg).await.unwrap();
        assert!(svc.uninstall_extension(A).unwrap());
        dismiss_guided(&svc, B);
        // Corrupt the stored state raw, as disk/bitrot damage would.
        {
            let db = svc.database();
            let db = db.lock().unwrap();
            db.connection()
                .execute(
                    "UPDATE app_settings SET value_json = '{\"seeded_ids\":[' \
                     WHERE key = 'default_addon_registry_state'",
                    [],
                )
                .unwrap();
        }
        let r = seed_default_addons(&svc, &reg).await.unwrap();
        assert!(
            r.installed.is_empty(),
            "corruption resurrected a removed default"
        );
        assert!(svc.list_extensions().unwrap().is_empty());
        assert!(r.skipped.iter().any(|(id, _)| id == "registry_state"));
        // Evidence quarantined verbatim; state rebuilt fail-safe.
        {
            let db = svc.database();
            let db = db.lock().unwrap();
            assert_eq!(
                db.get_app_setting(QUARANTINE_KEY).unwrap(),
                Some(serde_json::json!("{\"seeded_ids\":["))
            );
        }
        let state = stored_state(&svc);
        assert_eq!(state["seeded_ids"], serde_json::json!([A]));
        assert_eq!(state["recovered_from_corrupt_state"], true);
        // Stable afterwards: still no resurrection, quarantine kept.
        let r2 = seed_default_addons(&svc, &reg).await.unwrap();
        assert!(r2.installed.is_empty() && r2.skipped.is_empty());
    }

    #[tokio::test]
    async fn wrong_shape_state_quarantined_and_dismissal_recovery() {
        let server = FixtureServer::start().await;
        let svc = svc();
        let reg = DefaultRegistry {
            registry_version: 1,
            addons: vec![
                reg_entry(&server, A, "/a/manifest.json", RegistryClass::ShipDefault),
                reg_entry(&server, B, "/b/manifest.json", RegistryClass::Guided),
            ],
            notes: None,
            updated: None,
        };
        // Valid JSON, wrong shape (seeded_ids not strings).
        {
            let db = svc.database();
            let db = db.lock().unwrap();
            db.set_app_setting(
                SEEDED_KEY,
                &serde_json::json!({"seeded_ids": [42]}),
                1_700_000_000,
            )
            .unwrap();
        }
        // Dismissal lands first (as it can in the app): it must
        // quarantine, record the dismissal, and not invent an
        // empty seeded list that would resurrect defaults.
        dismiss_guided(&svc, B);
        let r = seed_default_addons(&svc, &reg).await.unwrap();
        assert!(r.installed.is_empty());
        assert!(r.guided_pending.is_empty(), "dismissal lost in recovery");
        assert!(svc.list_extensions().unwrap().is_empty());
        let db = svc.database();
        let db = db.lock().unwrap();
        let quarantined = db.get_app_setting(QUARANTINE_KEY).unwrap().unwrap();
        assert!(quarantined
            .as_str()
            .is_some_and(|s| s.contains("seeded_ids")));
    }

    #[tokio::test]
    async fn monotonic_version_downgrade_refuses_silent_install() {
        let server = FixtureServer::start().await;
        let svc = svc();
        // v2 seen first (guided only): stored version becomes 2.
        let v2_guided = DefaultRegistry {
            registry_version: 2,
            addons: vec![reg_entry(
                &server,
                B,
                "/b/manifest.json",
                RegistryClass::Guided,
            )],
            notes: None,
            updated: None,
        };
        seed_default_addons(&svc, &v2_guided).await.unwrap();
        // Rollback to v1 where A was a ship-default: no silent
        // install, no guided re-offer, version stays 2, A unseeded.
        let v1 = DefaultRegistry {
            registry_version: 1,
            addons: vec![
                reg_entry(&server, A, "/a/manifest.json", RegistryClass::ShipDefault),
                reg_entry(&server, B, "/b/manifest.json", RegistryClass::Guided),
            ],
            notes: None,
            updated: None,
        };
        let r = seed_default_addons(&svc, &v1).await.unwrap();
        assert!(r.installed.is_empty() && r.guided_pending.is_empty());
        assert_eq!(r.skipped.len(), 2);
        assert!(svc.list_extensions().unwrap().is_empty());
        assert_eq!(stored_state(&svc)["registry_version"], 2);
        // Back on a current registry, A seeds normally.
        let v2 = DefaultRegistry {
            registry_version: 2,
            addons: vec![reg_entry(
                &server,
                A,
                "/a/manifest.json",
                RegistryClass::ShipDefault,
            )],
            notes: None,
            updated: None,
        };
        let r = seed_default_addons(&svc, &v2).await.unwrap();
        assert_eq!(r.installed, [A]);
    }

    #[tokio::test]
    async fn guided_dismissed_then_reclassified_ship_default_is_not_auto_installed() {
        let server = FixtureServer::start().await;
        let svc = svc();
        let reg = |v, class| DefaultRegistry {
            registry_version: v,
            addons: vec![reg_entry(&server, B, "/b/manifest.json", class)],
            notes: None,
            updated: None,
        };
        // Offered as guided; user dismisses it. No fetch yet.
        let r = seed_default_addons(&svc, &reg(1, RegistryClass::Guided))
            .await
            .unwrap();
        assert_eq!(r.guided_pending, [B]);
        dismiss_guided(&svc, B);
        // Registry reclassifies it ship_default: dismissal wins,
        // no silent install, no fetch, refusal is reported.
        let r = seed_default_addons(&svc, &reg(2, RegistryClass::ShipDefault))
            .await
            .unwrap();
        assert!(r.installed.is_empty() && r.failed.is_empty());
        assert!(
            r.skipped
                .iter()
                .any(|(id, reason)| id == B && reason.contains("does not override dismissal")),
            "dismissal refusal not reported: {:?}",
            r.skipped
        );
        assert!(svc.list_extensions().unwrap().is_empty());
        assert_eq!(server.hits("/b/manifest.json"), 0);
        // Sticky across further bumps and a flip back to guided.
        let r = seed_default_addons(&svc, &reg(3, RegistryClass::ShipDefault))
            .await
            .unwrap();
        assert!(r.installed.is_empty());
        let r = seed_default_addons(&svc, &reg(4, RegistryClass::Guided))
            .await
            .unwrap();
        assert!(r.guided_pending.is_empty());
        assert!(svc.list_extensions().unwrap().is_empty());
        assert_eq!(server.hits("/b/manifest.json"), 0);
    }

    #[tokio::test]
    async fn removed_ship_default_reclassified_guided_is_not_reoffered() {
        let server = FixtureServer::start().await;
        let svc = svc();
        let reg = |v, class| DefaultRegistry {
            registry_version: v,
            addons: vec![reg_entry(&server, A, "/a/manifest.json", class)],
            notes: None,
            updated: None,
        };
        let r = seed_default_addons(&svc, &reg(1, RegistryClass::ShipDefault))
            .await
            .unwrap();
        assert_eq!(r.installed, [A]);
        // User removes the default; registry reclassifies it
        // guided: it must not come back as a fresh suggestion.
        assert!(svc.uninstall_extension(A).unwrap());
        let hits = server.hits("/a/manifest.json");
        for v in [2, 3] {
            let r = seed_default_addons(&svc, &reg(v, RegistryClass::Guided))
                .await
                .unwrap();
            assert!(
                r.guided_pending.is_empty(),
                "removed default re-offered as guided at v{v}"
            );
            assert!(r.installed.is_empty() && r.failed.is_empty());
        }
        assert!(svc.list_extensions().unwrap().is_empty());
        assert_eq!(server.hits("/a/manifest.json"), hits);
    }

    #[tokio::test]
    async fn registry_url_change_for_installed_entry_is_flagged_not_silent() {
        let server = FixtureServer::start().await;
        let svc = svc();
        let reg = |v, path, class| DefaultRegistry {
            registry_version: v,
            addons: vec![reg_entry(&server, A, path, class)],
            notes: None,
            updated: None,
        };
        let r = seed_default_addons(
            &svc,
            &reg(1, "/a/manifest.json", RegistryClass::ShipDefault),
        )
        .await
        .unwrap();
        assert_eq!(r.installed, [A]);
        assert!(r.url_changes.is_empty());
        // Same URL on relaunch: still nothing flagged.
        let r = seed_default_addons(
            &svc,
            &reg(1, "/a/manifest.json", RegistryClass::ShipDefault),
        )
        .await
        .unwrap();
        assert!(r.url_changes.is_empty());
        // User config that must survive the URL change untouched.
        assert!(svc.set_extension_enabled(A, false).unwrap());
        set_setting(&svc, A, "quality", serde_json::json!("hd"));
        let url_before = svc.list_extensions().unwrap()[0]
            .record
            .manifest_url
            .clone()
            .unwrap();
        let hits_a = server.hits("/a/manifest.json");

        // Registry re-points A: existing install preserved exactly
        // (URL, disabled state, settings), no fetch of either URL,
        // and the divergence is flagged in the report.
        let r = seed_default_addons(
            &svc,
            &reg(2, "/broken/manifest.json", RegistryClass::ShipDefault),
        )
        .await
        .unwrap();
        assert!(r.installed.is_empty() && r.failed.is_empty());
        assert_eq!(r.url_changes.len(), 1, "URL change not flagged: {r:?}");
        assert_eq!(r.url_changes[0].0, A);
        assert!(r.url_changes[0].1.contains("preserved"));
        // Detail carries neither URL (installed URLs can bear tokens).
        assert!(!r.url_changes[0].1.contains(&url_before));
        assert!(!r.url_changes[0].1.contains("/broken/"));
        let infos = svc.list_extensions().unwrap();
        assert_eq!(infos.len(), 1);
        assert_eq!(
            infos[0].record.manifest_url.as_deref(),
            Some(url_before.as_str())
        );
        assert!(!infos[0].enabled(), "URL change must not re-enable");
        assert_eq!(
            get_setting(&svc, A, "quality"),
            Some(serde_json::json!("hd"))
        );
        assert_eq!(server.hits("/a/manifest.json"), hits_a);
        assert_eq!(server.hits("/broken/"), 0);

        // Flagged under any classification, and an installed entry
        // is never re-offered as guided while flagged.
        let r = seed_default_addons(
            &svc,
            &reg(3, "/broken/manifest.json", RegistryClass::Guided),
        )
        .await
        .unwrap();
        assert_eq!(r.url_changes.len(), 1);
        assert_eq!(r.url_changes[0].0, A);
        assert!(r.guided_pending.is_empty());
        assert_eq!(
            svc.list_extensions().unwrap()[0]
                .record
                .manifest_url
                .as_deref(),
            Some(url_before.as_str())
        );
    }

    #[tokio::test]
    async fn guided_enable_fetches_nothing_before_tap() {
        // Backend equivalent of the UI rule: seeding/reporting a
        // guided entry as pending (the pre-tap surface) performs
        // no network fetch and installs nothing; only the tap —
        // `enable_guided` — fetches.
        let server = FixtureServer::start().await;
        let svc = svc();
        let guided_b = reg_entry(&server, B, "/b/manifest.json", RegistryClass::Guided);
        let reg = DefaultRegistry {
            registry_version: 1,
            addons: vec![guided_b.clone()],
            notes: None,
            updated: None,
        };
        let r = seed_default_addons(&svc, &reg).await.unwrap();
        assert_eq!(r.guided_pending, [B]);
        assert_eq!(server.hits("/b/manifest.json"), 0, "fetched before tap");
        assert!(svc.list_extensions().unwrap().is_empty());
        // The tap.
        let info = enable_guided(&svc, &guided_b).await.unwrap();
        assert_eq!(info.id(), B);
        assert!(server.hits("/b/manifest.json") >= 1);
    }

    #[test]
    fn merge_state_unions_ids_and_preserves_unknown_keys() {
        let current = serde_json::json!({
            "seeded_ids": ["a"],
            "guided_dismissed_ids": ["b"],
            "registry_version": 3,
            "future_key": {"x": 1},
        });
        let incoming = serde_json::json!({
            "seeded_ids": ["a", "c"],
            "guided_dismissed_ids": [],
            "registry_version": 2,
        });
        let merged = merge_state(&current, &incoming);
        assert_eq!(merged["seeded_ids"], serde_json::json!(["a", "c"]));
        assert_eq!(merged["guided_dismissed_ids"], serde_json::json!(["b"]));
        assert_eq!(merged["registry_version"], 3);
        assert_eq!(merged["future_key"], serde_json::json!({"x": 1}));
        // Absent seeded_ids (corrupt-recovery dismissal) stays absent
        // when neither side carries it.
        let merged = merge_state(
            &serde_json::json!({"recovered_from_corrupt_state": true}),
            &serde_json::json!({"guided_dismissed_ids": ["b"]}),
        );
        assert!(merged.get("seeded_ids").is_none());
        assert_eq!(merged["recovered_from_corrupt_state"], true);
    }
}

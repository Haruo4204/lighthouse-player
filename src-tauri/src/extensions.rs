use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use lighthouse_addon::{
    build_client_for_base, fetch_manifest_with_class, redact_text, trust_class_for_base,
    url_requires_local_grant, validate_base_url_with_class, Manifest, TrustClass,
};
use lighthouse_metadata::{registry, ExtensionInfo, MetadataService};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};
use ts_rs::TS;
use url::Url;
use uuid::Uuid;

use crate::{library, providers, watch::now_secs, AppState};

const DISMISSED: &str = "tauri_guided_dismissed";

#[derive(Serialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct ExtensionCard {
    pub id: String,
    pub name: String,
    pub version: String,
    pub host: Option<String>,
    pub enabled: bool,
    pub warnings: Vec<String>,
    pub health: String,
}

#[derive(Serialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct ExtensionSuggestion {
    pub id: String,
    pub name: String,
    pub host: String,
    pub description: String,
}

#[derive(Serialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct ExtensionCatalog {
    pub installed: Vec<ExtensionCard>,
    pub suggested: Vec<ExtensionSuggestion>,
}

#[derive(Serialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct ExtensionPreview {
    pub ticket: String,
    pub local_grant: bool,
    pub replacement: bool,
    pub host: String,
    pub name: Option<String>,
    pub version: Option<String>,
    pub resources: Vec<String>,
    pub warnings: Vec<String>,
}

enum Ticket {
    Grant {
        url: String,
        guided: Option<String>,
    },
    Install {
        url: String,
        id: String,
        fingerprint: String,
        guided: Option<String>,
        replacement: bool,
    },
    Update {
        id: String,
        fingerprint: String,
    },
}

#[derive(Default)]
pub struct ExtensionTickets(Mutex<HashMap<Uuid, (Instant, Ticket)>>);

impl ExtensionTickets {
    fn issue(&self, ticket: Ticket) -> Result<String, String> {
        let mut tickets = self.0.lock().map_err(|_| "Extension preview unavailable")?;
        tickets.retain(|_, (issued, _)| issued.elapsed() < Duration::from_secs(600));
        if tickets.len() >= 16 {
            if let Some(oldest) = tickets
                .iter()
                .min_by_key(|(_, (issued, _))| *issued)
                .map(|(key, _)| *key)
            {
                tickets.remove(&oldest);
            }
        }
        let id = Uuid::new_v4();
        tickets.insert(id, (Instant::now(), ticket));
        Ok(id.to_string())
    }

    fn take(&self, id: Uuid) -> Result<Ticket, String> {
        self.0
            .lock()
            .map_err(|_| "Extension preview unavailable")?
            .remove(&id)
            .filter(|(issued, _)| issued.elapsed() < Duration::from_secs(600))
            .map(|(_, ticket)| ticket)
            .ok_or_else(|| "Preview expired. Open a fresh preview.".into())
    }
}

fn metadata(state: &AppState) -> Result<&MetadataService, String> {
    state
        .home
        .metadata()
        .ok_or("Extensions are unavailable".into())
}

fn suggestions() -> Result<registry::DefaultRegistry, String> {
    registry::DefaultRegistry::embedded()
        .map_err(|_| "The extension registry is unavailable".into())
}

/// Public builds register the bundled starter manifests. Personal builds
/// can also fetch catalog starters from the guided registry.
pub(crate) const PUBLIC_RELEASE: bool = option_env!("LIGHTHOUSE_PUBLIC_RELEASE").is_some();

#[derive(Deserialize)]
struct BundledStarter {
    url: String,
    manifest: serde_json::Value,
}

fn bundled_starters() -> &'static [BundledStarter] {
    static STARTERS: std::sync::LazyLock<Vec<BundledStarter>> = std::sync::LazyLock::new(|| {
        serde_json::from_str(include_str!("../../registry/starter-manifests.json"))
            .expect("valid bundled starter manifests")
    });
    &STARTERS
}

fn is_bundled_starter(id: &str) -> bool {
    bundled_starters()
        .iter()
        .any(|starter| starter.manifest["id"].as_str() == Some(id))
}

/// Register the reviewed manifests before showing the window. A later
/// install, disable, or removal by the viewer takes precedence.
pub(crate) fn register_bundled_starters(db: &lighthouse_db::Database) -> Result<(), String> {
    let dismissed: Vec<String> = db
        .get_app_setting(DISMISSED)
        .map_err(|_| "Could not read starter extensions")?
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default();
    let now = now_secs();
    for starter in bundled_starters() {
        let base = validate_base_url_with_class(&starter.url, TrustClass::Public)
            .map_err(|error| redact_text(&error.to_string()))?;
        let manifest = Manifest::deserialize(&starter.manifest)
            .map_err(|error| redact_text(&error.to_string()))?;
        manifest
            .validate_with_class(TrustClass::Public)
            .map_err(|error| redact_text(&error.to_string()))?;
        if !warnings(&manifest).is_empty() {
            return Err("A bundled starter needs individual setup".into());
        }
        if dismissed.contains(&manifest.id)
            || db
                .get_installed_extension(&manifest.id)
                .map_err(|_| "Could not check a starter extension")?
                .is_some()
        {
            continue;
        }
        db.install_extension(&lighthouse_db::InstalledExtension {
            id: manifest.id,
            name: manifest.name,
            version: manifest.version,
            manifest_url: Some(lighthouse_addon::manifest_url(&base).to_string()),
            transport_url: Some(base.to_string()),
            manifest_json: Some(starter.manifest.to_string()),
            enabled: true,
            installed_at: now,
            updated_at: now,
        })
        .map_err(|_| "Could not register a starter extension")?;
    }
    Ok(())
}

fn starter_entry(entry: &registry::RegistryEntry) -> bool {
    !PUBLIC_RELEASE && known_starter(entry)
}

fn may_suggest(entry: &registry::RegistryEntry, public: bool) -> bool {
    !(public && entry.id.starts_with("org.stremio."))
}

fn known_starter(entry: &registry::RegistryEntry) -> bool {
    matches!(
        entry.id.as_str(),
        "tmdb-addon"
            | "pw.ers.netflix-catalog"
            | "community.anime.kitsu"
            | "org.stremio.opensubtitlesv3"
    ) && !entry.requires_credentials
        && entry
            .provides
            .iter()
            .any(|resource| matches!(resource.as_str(), "catalog" | "subtitles"))
        && entry.provides.iter().all(|resource| {
            matches!(
                resource.as_str(),
                "catalog" | "search" | "meta" | "subtitles"
            )
        })
}

fn dismissed_suggestions(state: &AppState) -> Result<Vec<String>, String> {
    Ok(library::database(state)?
        .get_app_setting(DISMISSED)
        .map_err(|_| "Could not read extension suggestions")?
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default())
}

fn host(url: &Url) -> String {
    url.host_str().map_or_else(
        || "Unknown host".into(),
        |value| match url.port() {
            Some(port) => format!("{value}:{port}"),
            None => value.into(),
        },
    )
}

fn warnings(manifest: &Manifest) -> Vec<String> {
    let hints = &manifest.behavior_hints;
    [
        (hints.adult, "Provides adult content"),
        (hints.p2p, "May expose your network address to peers"),
        (
            hints.configuration_required,
            "Requires provider configuration",
        ),
        (!manifest.config.is_empty(), "Provides configuration fields"),
    ]
    .into_iter()
    .filter(|(present, _)| *present)
    .map(|(_, text)| text.into())
    .collect()
}

fn installed_card(metadata: &MetadataService, info: &ExtensionInfo) -> ExtensionCard {
    let health = metadata
        .extension_health(&info.record.id)
        .ok()
        .flatten()
        .map_or_else(
            || "Unchecked".into(),
            |health| {
                if health.is_healthy() {
                    "Healthy".into()
                } else if health.consecutive_failures > 0 {
                    "Not answering right now".into()
                } else {
                    "Unchecked".into()
                }
            },
        );
    ExtensionCard {
        id: info.record.id.clone(),
        name: redact_text(&info.record.name),
        version: redact_text(&info.record.version),
        host: info
            .record
            .transport_url
            .as_deref()
            .and_then(|raw| Url::parse(raw).ok())
            .map(|url| host(&url)),
        enabled: info.enabled(),
        warnings: info.manifest.as_ref().map(warnings).unwrap_or_default(),
        health,
    }
}

/// Something is installed that has titles, or the starters are on their way.
pub(crate) fn titles_expected(state: &AppState) -> bool {
    !PUBLIC_RELEASE
        || metadata(state)
            .and_then(|metadata| metadata.list_extensions().map_err(|e| e.to_string()))
            .is_ok_and(|installed| {
                installed.iter().any(|info| {
                    info.record.enabled
                        && info
                            .manifest
                            .as_ref()
                            .is_some_and(|manifest| !manifest.catalogs.is_empty())
                })
            })
}

#[tauri::command]
pub fn extensions_list(state: State<'_, AppState>) -> Result<ExtensionCatalog, String> {
    let metadata = metadata(&state)?;
    let installed = metadata
        .list_extensions()
        .map_err(|error| redact_text(&error.to_string()))?;
    let dismissed = dismissed_suggestions(&state)?;
    let suggested = suggestions()?
        .guided()
        .filter(|entry| {
            !starter_entry(entry)
                && may_suggest(entry, PUBLIC_RELEASE)
                && !dismissed.contains(&entry.id)
                && !installed.iter().any(|info| info.record.id == entry.id)
        })
        .map(|entry| ExtensionSuggestion {
            id: entry.id.clone(),
            name: entry.name.clone(),
            host: Url::parse(&entry.manifest_url)
                .map(|url| host(&url))
                .unwrap_or_default(),
            description: entry.setup_note.clone().unwrap_or_default(),
        })
        .collect();
    Ok(ExtensionCatalog {
        installed: installed
            .iter()
            .map(|info| installed_card(metadata, info))
            .collect(),
        suggested,
    })
}

fn starter_manifest_matches(entry: &registry::RegistryEntry, manifest: &Manifest) -> bool {
    manifest.id == entry.id
        && warnings(manifest).is_empty()
        && manifest
            .resources
            .iter()
            .any(|resource| matches!(resource.name(), "catalog" | "subtitles"))
        && manifest.resources.iter().all(|resource| {
            entry
                .provides
                .iter()
                .any(|expected| expected == resource.name())
        })
}

#[cfg(test)]
mod starter_tests {
    use super::*;

    #[test]
    fn bundled_starters_preserve_user_choices() {
        let db = lighthouse_db::Database::open_in_memory().unwrap();
        register_bundled_starters(&db).unwrap();
        let installed = db.list_installed_extensions().unwrap();
        assert_eq!(installed.len(), 9);
        assert!(installed.iter().all(|entry| entry.enabled));

        let disabled = "com.stremio.torrentio.addon";
        db.set_extension_enabled(disabled, false, 1).unwrap();
        let removed = "org.example.archivemoviesearch";
        db.uninstall_extension(removed).unwrap();
        db.set_app_setting(DISMISSED, &serde_json::json!([removed]), 1)
            .unwrap();

        register_bundled_starters(&db).unwrap();
        assert!(
            !db.get_installed_extension(disabled)
                .unwrap()
                .unwrap()
                .enabled
        );
        assert!(db.get_installed_extension(removed).unwrap().is_none());
    }

    #[test]
    fn starter_catalogs_reject_scope_changes_and_configuration() {
        let registry = suggestions().unwrap();
        let entry = registry
            .guided()
            .find(|entry| entry.id == "community.anime.kitsu")
            .unwrap();
        assert!(known_starter(entry));
        assert!(may_suggest(entry, true));
        let subtitles = registry
            .guided()
            .find(|entry| entry.id == "org.stremio.opensubtitlesv3")
            .unwrap();
        assert!(known_starter(subtitles));
        assert!(may_suggest(subtitles, false) && !may_suggest(subtitles, true));
        let manifest = |id: &str, resources: &[&str], configuration_required| {
            serde_json::from_value(serde_json::json!({
                "id": id, "name": "Sample catalog", "version": "1.0.0",
                "types": ["series"], "resources": resources,
                "behaviorHints": { "configurationRequired": configuration_required }
            }))
            .unwrap()
        };
        assert!(starter_manifest_matches(
            entry,
            &manifest(&entry.id, &["catalog", "subtitles"], false)
        ));
        assert!(!starter_manifest_matches(
            entry,
            &manifest(&entry.id, &["catalog", "stream"], false)
        ));
        assert!(!starter_manifest_matches(
            entry,
            &manifest(&entry.id, &["catalog"], true)
        ));
        assert!(!starter_manifest_matches(
            entry,
            &manifest("different.addon", &["catalog"], false)
        ));
    }

    /// Every starter really installs today. Needs the internet:
    /// `cargo test -p lighthouse-tauri starters_install -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn starters_install_live() {
        let database = lighthouse_db::Database::open_in_memory().unwrap();
        let service = MetadataService::new(database).unwrap();
        let mut failed = Vec::new();
        for entry in suggestions().unwrap().guided().filter(|e| starter_entry(e)) {
            let result = enable_starter(&service, entry).await;
            println!("{}: {result:?}", entry.id);
            if result.is_err() {
                failed.push(entry.id.clone());
            }
        }
        assert!(failed.is_empty(), "{failed:?}");
    }
}

async fn enable_starter(
    service: &MetadataService,
    entry: &registry::RegistryEntry,
) -> Result<(), String> {
    let base = validate_base_url_with_class(&entry.manifest_url, TrustClass::Public)
        .map_err(|error| redact_text(&error.to_string()))?;
    let client = build_client_for_base(&base, TrustClass::Public)
        .map_err(|error| redact_text(&error.to_string()))?;
    let manifest = fetch_manifest_with_class(&client, &base, TrustClass::Public)
        .await
        .map_err(|error| redact_text(&error.to_string()))?;
    if !starter_manifest_matches(entry, &manifest) {
        return Err("The provider’s current capabilities need an individual review.".into());
    }
    let fingerprint = MetadataService::manifest_consent_fingerprint(&manifest);
    registry::enable_guided_bound(service, entry, &fingerprint)
        .await
        .map_err(|error| redact_text(&error.to_string()))?;
    Ok(())
}

pub async fn start_catalogs(app: AppHandle) {
    if let Err(error) = provision_catalogs(&app).await {
        tracing::warn!(%error, "Starter catalogs could not be initialized");
    }
}

/// Install one of the official services through the access that is
/// configured for it. Takes over from a community copy with the same ID.
pub(crate) async fn connect_official(
    service: &MetadataService,
    which: providers::Service,
) -> Result<(), String> {
    let access = providers::access(which).ok_or("This service is not set up")?;
    let info = service
        .install_extension_replacing(access.base.as_str())
        .await
        .map_err(|error| match error {
            lighthouse_metadata::ServiceError::HttpStatus(401 | 403) => {
                "The service did not accept this key.".to_owned()
            }
            _ => "The service did not answer. Try again in a moment.".to_owned(),
        })?;
    if !info.enabled() {
        let _ = service.set_extension_enabled(&info.record.id, true);
    }
    Ok(())
}

/// Forget that a provider was set up or removed before.
pub(crate) fn offer_again(state: &AppState, id: &str) -> Result<(), String> {
    let mut dismissed = dismissed_suggestions(state)?;
    dismissed.retain(|entry| entry != id);
    library::database(state)?
        .set_app_setting(DISMISSED, &serde_json::json!(dismissed), now_secs())
        .map_err(|_| "Could not save extension suggestions".into())
}

async fn provision_catalogs(app: &AppHandle) -> Result<(), String> {
    let state = app.state::<AppState>();
    if state.home.is_sample() || !state.db_available {
        return Ok(());
    }
    let service = metadata(&state)?;
    let registry = suggestions()?;
    let dismissed = dismissed_suggestions(&state)?;
    let installed = service
        .list_extensions()
        .map_err(|error| redact_text(&error.to_string()))?;
    let mut requests = tokio::task::JoinSet::new();
    for which in providers::SERVICES {
        let (Some(access), id) = (providers::access(which), which.extension_id()) else {
            continue;
        };
        let current = installed.iter().find(|item| item.record.id == id);
        let direct = current
            .and_then(|item| Url::parse(item.record.transport_url.as_deref()?).ok())
            .is_some_and(|url| url.origin() == access.base.origin());
        if direct || (current.is_none() && dismissed.iter().any(|entry| entry == id)) {
            continue;
        }
        let service = service.clone();
        requests.spawn(async move { (id.to_owned(), connect_official(&service, which).await) });
    }
    let direct_tmdb = providers::access(providers::Service::Tmdb).is_some();
    for entry in registry.guided().filter(|entry| {
        starter_entry(entry)
            && !(direct_tmdb && entry.id == providers::Service::Tmdb.extension_id())
            && !dismissed.contains(&entry.id)
            && !installed.iter().any(|item| item.record.id == entry.id)
    }) {
        let entry = entry.clone();
        let service = service.clone();
        requests.spawn(async move {
            let mut result = enable_starter(&service, &entry).await;
            // A service that is slow or restarting gets two more chances.
            for pause in [4, 20] {
                if result.is_ok() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_secs(pause)).await;
                result = enable_starter(&service, &entry).await;
            }
            (entry.id, result)
        });
    }
    while let Some(result) = requests.join_next().await {
        match result {
            Ok((id, Ok(()))) => {
                if let Err(error) = remember_dismissal(&state, &id) {
                    tracing::warn!(%id, %error, "Could not record starter catalog setup");
                }
                let _ = app.emit("extensions-changed", ());
            }
            Ok((id, Err(error))) => tracing::warn!(%id, %error, "Starter catalog unavailable"),
            Err(error) => tracing::warn!(%error, "Starter catalog setup interrupted"),
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn extension_check_sources(
    id: String,
    title_id: String,
    state: State<'_, AppState>,
) -> Result<String, String> {
    use lighthouse_core::MediaKind;
    let service = metadata(&state)?;
    let title_id = title_id.trim();
    let parts: Vec<_> = title_id.split(':').collect();
    let (imdb, kind) = match parts.as_slice() {
        [imdb] => (*imdb, MediaKind::Movie),
        [imdb, season, episode]
            if season.parse::<u32>().is_ok()
                && episode.parse::<u32>().is_ok_and(|number| number > 0) =>
        {
            (*imdb, MediaKind::Episode)
        }
        _ => return Err("Enter an IMDb movie ID or an IMDb ID with season and episode.".into()),
    };
    if title_id.len() > 48
        || !imdb.strip_prefix("tt").is_some_and(|digits| {
            (7..=12).contains(&digits.len()) && digits.bytes().all(|digit| digit.is_ascii_digit())
        })
    {
        return Err("Enter an IMDb title ID, optionally followed by season and episode.".into());
    }
    let report = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        service.streams(&lighthouse_metadata::StreamRequest::new(kind, title_id)),
    )
    .await
    .map_err(|_| "The source check timed out.")?
    .map_err(|_| "Could not check available sources.")?;
    let result = report
        .outcomes
        .iter()
        .find(|outcome| outcome.addon_id == id)
        .ok_or("This extension is unavailable.")?;
    let compatible = result.accepted
        + report
            .torrents
            .iter()
            .filter(|source| source.addon_id == id)
            .count();
    if compatible > 0 {
        return Ok(format!(
            "{compatible} compatible {} found.",
            if compatible == 1 { "video" } else { "videos" }
        ));
    }
    if result.status.is_failure() {
        return Err("The extension could not complete the source check.".into());
    }
    Ok(if !result.queried {
        "This extension does not handle the selected title."
    } else if result.returned > 0 {
        "The extension responded without a compatible video."
    } else {
        "The extension responded with no videos for this title."
    }
    .into())
}

#[tauri::command]
pub fn extension_dismiss(id: String, state: State<'_, AppState>) -> Result<(), String> {
    if !suggestions()?.guided().any(|entry| entry.id == id) {
        return Err("Unknown extension suggestion".into());
    }
    remember_dismissal(&state, &id)
}

fn remember_dismissal(state: &AppState, id: &str) -> Result<(), String> {
    let db = library::database(state)?;
    let mut dismissed: Vec<String> = db
        .get_app_setting(DISMISSED)
        .map_err(|_| "Could not read extension suggestions")?
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default();
    if !dismissed.iter().any(|entry| entry == id) {
        dismissed.push(id.into());
        db.set_app_setting(DISMISSED, &serde_json::json!(dismissed), now_secs())
            .map_err(|_| "Could not save extension suggestions")?;
    }
    Ok(())
}

#[tauri::command]
pub async fn extension_preview(
    address: Option<String>,
    suggestion: Option<String>,
    state: State<'_, AppState>,
) -> Result<ExtensionPreview, String> {
    let url = match (&suggestion, address) {
        (Some(id), None) => suggestions()?
            .guided()
            .find(|entry| &entry.id == id && !entry.requires_credentials)
            .map(|entry| entry.manifest_url.clone())
            .ok_or("Unknown extension suggestion")?,
        (None, Some(url)) if !url.trim().is_empty() && url.len() <= 4096 => url.trim().to_owned(),
        _ => return Err("Enter one extension manifest address".into()),
    };
    let base = validate_base_url_with_class(&url, TrustClass::ConfirmedLocal)
        .map_err(|error| redact_text(&error.to_string()))?;
    if url_requires_local_grant(&base) {
        return Ok(ExtensionPreview {
            ticket: state.extensions.issue(Ticket::Grant {
                url,
                guided: suggestion,
            })?,
            local_grant: true,
            replacement: false,
            host: host(&base),
            name: None,
            version: None,
            resources: Vec::new(),
            warnings: vec!["This extension will connect to a host on your local network".into()],
        });
    }
    fetch_preview(&state, url, suggestion).await
}

#[tauri::command]
pub async fn extension_grant(
    ticket: Uuid,
    state: State<'_, AppState>,
) -> Result<ExtensionPreview, String> {
    let Ticket::Grant { url, guided } = state.extensions.take(ticket)? else {
        return Err("Local-network consent is unavailable".into());
    };
    fetch_preview(&state, url, guided).await
}

async fn fetch_preview(
    state: &AppState,
    url: String,
    guided: Option<String>,
) -> Result<ExtensionPreview, String> {
    let base = validate_base_url_with_class(&url, TrustClass::ConfirmedLocal)
        .map_err(|error| redact_text(&error.to_string()))?;
    let class = trust_class_for_base(&base);
    let client =
        build_client_for_base(&base, class).map_err(|error| redact_text(&error.to_string()))?;
    let manifest = fetch_manifest_with_class(&client, &base, class)
        .await
        .map_err(|error| redact_text(&error.to_string()))?;
    if guided.as_ref().is_some_and(|id| id != &manifest.id) {
        return Err("The manifest does not match the suggested extension".into());
    }
    let replacement = metadata(state)?
        .get_extension(&manifest.id)
        .map_err(|error| redact_text(&error.to_string()))?
        .and_then(|info| info.record.transport_url)
        .and_then(|raw| Url::parse(&raw).ok())
        .is_some_and(|other| other.origin() != base.origin());
    let ticket = state.extensions.issue(Ticket::Install {
        url,
        id: manifest.id.clone(),
        fingerprint: MetadataService::manifest_consent_fingerprint(&manifest),
        guided,
        replacement,
    })?;
    Ok(preview(
        ticket,
        host(&base),
        replacement,
        &manifest,
        Vec::new(),
    ))
}

fn preview(
    ticket: String,
    host: String,
    replacement: bool,
    manifest: &Manifest,
    mut notes: Vec<String>,
) -> ExtensionPreview {
    notes.extend(warnings(manifest));
    ExtensionPreview {
        ticket,
        local_grant: false,
        replacement,
        host,
        name: Some(redact_text(&manifest.name)),
        version: Some(redact_text(&manifest.version)),
        resources: manifest
            .resources
            .iter()
            .map(|resource| {
                let types = resource.types().unwrap_or(&manifest.types);
                redact_text(&format!("{} · {}", resource.name(), types.join(", ")))
            })
            .collect(),
        warnings: notes,
    }
}

#[tauri::command]
pub async fn extension_preview_update(
    id: String,
    state: State<'_, AppState>,
) -> Result<ExtensionPreview, String> {
    let metadata = metadata(&state)?;
    let report = metadata
        .preview_extension_update(&id)
        .await
        .map_err(|error| redact_text(&error.to_string()))?;
    let host = metadata
        .get_extension(&id)
        .ok()
        .flatten()
        .and_then(|info| info.record.transport_url)
        .and_then(|raw| Url::parse(&raw).ok())
        .map(|url| host(&url))
        .unwrap_or_default();
    let ticket = state.extensions.issue(Ticket::Update {
        id,
        fingerprint: report.consent_fingerprint,
    })?;
    Ok(preview(
        ticket,
        host,
        false,
        &report.manifest,
        report
            .changes
            .into_iter()
            .map(|change| redact_text(&change))
            .collect(),
    ))
}

#[tauri::command]
pub async fn extension_confirm(
    ticket: Uuid,
    replacement: bool,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let metadata = metadata(&state)?;
    match state.extensions.take(ticket)? {
        Ticket::Grant { .. } => return Err("Preview the extension before installing".into()),
        Ticket::Update { id, fingerprint } => {
            metadata
                .confirm_extension_update(&id, &fingerprint)
                .await
                .map_err(|error| redact_text(&error.to_string()))?;
        }
        Ticket::Install {
            url,
            id,
            fingerprint,
            guided,
            replacement: expected,
        } => {
            if replacement != expected {
                return Err("Review the replacement before confirming".into());
            }
            if replacement {
                metadata
                    .install_extension_replacing_bound(&url, &id, &fingerprint)
                    .await
            } else {
                metadata
                    .install_extension_bound(&url, &id, &fingerprint)
                    .await
            }
            .map_err(|error| redact_text(&error.to_string()))?;
            if let Some(guided) = guided {
                remember_dismissal(&state, &guided)?;
            }
        }
    }
    Ok(())
}

#[tauri::command]
pub fn extension_set_enabled(
    id: String,
    enabled: bool,
    confirm_risk: bool,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let metadata = metadata(&state)?;
    let extension = metadata
        .get_extension(&id)
        .map_err(|error| redact_text(&error.to_string()))?
        .ok_or("Extension unavailable")?;
    if enabled && extension.disabled_reason.is_some() && !confirm_risk {
        return Err("Review this extension's warnings before enabling".into());
    }
    metadata
        .set_extension_enabled(&id, enabled)
        .map_err(|error| redact_text(&error.to_string()))?;
    Ok(())
}

#[tauri::command]
pub fn extension_remove(id: String, state: State<'_, AppState>) -> Result<(), String> {
    if is_bundled_starter(&id)
        || providers::SERVICES
            .iter()
            .any(|service| service.extension_id() == id)
        || suggestions()?
            .guided()
            .any(|entry| entry.id == id && starter_entry(entry))
    {
        remember_dismissal(&state, &id)?;
    }
    metadata(&state)?
        .uninstall_extension(&id)
        .map_err(|error| redact_text(&error.to_string()))?;
    Ok(())
}

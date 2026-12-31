//! Connections to the official TMDB and OpenSubtitles.com services.
//!
//! Both need a key. Nothing secret is part of the program: the key is the
//! viewer's own, entered in Settings and encrypted for this Windows
//! account, or it stays on a gateway of the publisher whose address is set
//! when the release is built (`LIGHTHOUSE_TMDB_GATEWAY`,
//! `LIGHTHOUSE_OPENSUBTITLES_GATEWAY`; see docs/PROVIDERS.md).

use lighthouse_db::Database;
use lighthouse_metadata::official::{
    self, Access, Api, OPENSUBTITLES_API, OPENSUBTITLES_ID, TMDB_API, TMDB_ID,
};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, State};
use ts_rs::TS;
use url::Url;

use crate::{extensions, library, watch::now_secs, AppState};

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub enum Service {
    Tmdb,
    OpenSubtitles,
}

pub(crate) const SERVICES: [Service; 2] = [Service::Tmdb, Service::OpenSubtitles];

#[derive(Serialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct ServiceState {
    pub service: Service,
    pub connected: bool,
    /// Part of this release; the viewer needs no key.
    pub included: bool,
}

impl Service {
    fn api(self) -> Api {
        match self {
            Self::Tmdb => Api::Tmdb,
            Self::OpenSubtitles => Api::OpenSubtitles,
        }
    }
    pub(crate) fn extension_id(self) -> &'static str {
        match self {
            Self::Tmdb => TMDB_ID,
            Self::OpenSubtitles => OPENSUBTITLES_ID,
        }
    }
    fn setting(self) -> &'static str {
        match self {
            Self::Tmdb => "service_key_tmdb",
            Self::OpenSubtitles => "service_key_opensubtitles",
        }
    }
    /// The gateway chosen for this build. A development run may name its own.
    fn gateway(self) -> Option<Url> {
        let (built, name) = match self {
            Self::Tmdb => (
                option_env!("LIGHTHOUSE_TMDB_GATEWAY"),
                "LIGHTHOUSE_TMDB_GATEWAY",
            ),
            Self::OpenSubtitles => (
                option_env!("LIGHTHOUSE_OPENSUBTITLES_GATEWAY"),
                "LIGHTHOUSE_OPENSUBTITLES_GATEWAY",
            ),
        };
        let chosen = std::env::var(name).ok();
        let address = chosen.as_deref().or(built)?;
        Url::parse(address).ok().filter(|url| {
            url.scheme() == "https"
                || (cfg!(debug_assertions) && lighthouse_addon::url_requires_local_grant(url))
        })
    }
    fn with_key(self, key: String) -> Option<Access> {
        let address = match self {
            Self::Tmdb => TMDB_API,
            Self::OpenSubtitles => OPENSUBTITLES_API,
        };
        Some(Access {
            base: Url::parse(address).ok()?,
            key: Some(key),
        })
    }
}

/// Encrypted by Windows for the signed-in account, so a copied database
/// does not give the key away.
#[cfg(windows)]
fn guarded(data: &[u8], lock: bool) -> Option<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(data.len()).ok()?,
        pbData: data.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    let none = std::ptr::null_mut();
    // SAFETY: `input` describes `data`, which outlives the call and is only
    // read; `output` is filled by Windows and released once below.
    unsafe {
        let done = if lock {
            CryptProtectData(
                &input,
                std::ptr::null(),
                std::ptr::null(),
                none,
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                none.cast(),
                std::ptr::null(),
                none,
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if done == 0 || output.pbData.is_null() {
            return None;
        }
        let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(output.pbData.cast());
        Some(bytes)
    }
}

#[cfg(not(windows))]
fn guarded(_: &[u8], _: bool) -> Option<Vec<u8>> {
    None
}

fn saved_key(db: &Database, service: Service) -> Option<String> {
    use base64::Engine;
    let saved = db.get_app_setting(service.setting()).ok()??;
    let sealed = base64::engine::general_purpose::STANDARD
        .decode(saved.as_str()?)
        .ok()?;
    String::from_utf8(guarded(&sealed, false)?).ok()
}

fn save_key(db: &Database, service: Service, key: &str) -> Result<(), String> {
    use base64::Engine;
    let sealed = guarded(key.as_bytes(), true).ok_or("Windows could not protect the key")?;
    let text = base64::engine::general_purpose::STANDARD.encode(sealed);
    db.set_app_setting(service.setting(), &serde_json::json!(text), now_secs())
        .map_err(|_| "Could not save the key".into())
}

/// Open the connections before anything asks a catalog.
pub(crate) fn restore(db: Option<&Database>) {
    for service in SERVICES {
        let access = db
            .and_then(|db| saved_key(db, service))
            .and_then(|key| service.with_key(key))
            .or_else(|| service.gateway().map(|base| Access { base, key: None }));
        official::configure(service.api(), access);
    }
}

pub(crate) fn access(service: Service) -> Option<Access> {
    official::access(service.api())
}

#[tauri::command]
pub fn services(state: State<'_, AppState>) -> Vec<ServiceState> {
    let metadata = state.home.metadata();
    SERVICES
        .into_iter()
        .map(|service| {
            let access = access(service);
            ServiceState {
                service,
                connected: access.is_some()
                    && metadata.is_some_and(|metadata| {
                        metadata
                            .get_extension(service.extension_id())
                            .ok()
                            .flatten()
                            .is_some_and(|extension| extension.enabled())
                    }),
                included: access.is_some_and(|access| access.key.is_none()),
            }
        })
        .collect()
}

/// Connect with the viewer's key, or disconnect when there is none.
#[tauri::command]
pub async fn service_connect(
    service: Service,
    key: Option<String>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let metadata = state
        .home
        .metadata()
        .ok_or("Extensions are unavailable")?
        .clone();
    if let Some(key) = key {
        let key = key.trim().to_owned();
        if !(16..=2_048).contains(&key.len()) || !key.chars().all(|c| c.is_ascii_graphic()) {
            return Err("That does not look like an API key.".into());
        }
        let before = access(service);
        official::configure(service.api(), service.with_key(key.clone()));
        if let Err(error) = extensions::connect_official(&metadata, service).await {
            official::configure(service.api(), before);
            return Err(error);
        }
        save_key(&*library::database(&state)?, service, &key)?;
    } else {
        {
            let db = library::database(&state)?;
            db.delete_app_setting(service.setting())
                .map_err(|_| "Could not remove the key")?;
            restore(Some(&db));
        }
        if access(service).is_none() {
            let _ = metadata.uninstall_extension(service.extension_id());
            extensions::offer_again(&state, service.extension_id())?;
        }
        // Whatever stood in for the service before comes back.
        tauri::async_runtime::spawn(extensions::start_catalogs(app.clone()));
    }
    let _ = app.emit("extensions-changed", ());
    Ok(())
}

/// Make the subtitle search ask for the languages this viewer uses.
pub(crate) fn set_languages(db: &Database) {
    let wanted = crate::settings::playback_preferences(db)
        .ok()
        .and_then(|preferences| {
            preferences
                .languages
                .subtitles
                .preferred_language()
                .map(|tag| tag.as_str().to_owned())
        });
    official::set_subtitle_languages(wanted.into_iter().collect());
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_never_stored_in_the_clear() {
        let db = Database::open_in_memory().unwrap();
        let key = "an-example-key-for-testing";
        save_key(&db, Service::Tmdb, key).unwrap();
        let raw = db
            .get_app_setting(Service::Tmdb.setting())
            .unwrap()
            .unwrap();
        assert!(!raw.to_string().contains("example"));
        assert_eq!(saved_key(&db, Service::Tmdb).as_deref(), Some(key));
        assert_eq!(saved_key(&db, Service::OpenSubtitles), None);
    }
}

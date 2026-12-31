//! Signed updates.
//!
//! A release is built with two public values: where its update manifest is
//! (`LIGHTHOUSE_UPDATE_ENDPOINT`, HTTPS) and which key signs its installers
//! (`LIGHTHOUSE_UPDATE_KEY`, the public half). Without them the app has no
//! update channel and says so. The private key never comes near this code:
//! see docs/UPDATES.md.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lighthouse_db::Database;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_updater::{Update, UpdaterExt};
use ts_rs::TS;

use crate::{watch::now_secs, AppState};

const ATTEMPT: &str = "update_attempt";
const CHECK_TIMEOUT: Duration = Duration::from_secs(20);
/// Home, the player engine and the catalogs come first.
const FIRST_CHECK: Duration = Duration::from_secs(25);
const NEXT_CHECK: Duration = Duration::from_secs(6 * 60 * 60);
/// Copies of the library kept from before earlier updates.
const COPIES: usize = 3;

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct AvailableUpdate {
    pub version: String,
    pub notes: Option<String>,
    /// ISO day.
    pub date: Option<String>,
}

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct UpdateState {
    pub current: String,
    /// This build knows where its updates come from.
    pub configured: bool,
    pub available: Option<AvailableUpdate>,
    /// The version whose installation did not finish.
    pub failed: Option<String>,
    /// The version that this one replaced, once after an update.
    pub updated_from: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct Progress {
    received: u64,
    total: Option<u64>,
}

/// Written just before the installer starts, and read by whichever version
/// opens next.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Attempt {
    from: String,
    to: String,
}

#[derive(Default)]
pub struct Updates {
    found: Mutex<Option<Update>>,
    failed: Mutex<Option<String>>,
    updated_from: Mutex<Option<String>>,
    installing: tokio::sync::Mutex<()>,
}

fn setting(name: &str, built: Option<&'static str>) -> Option<String> {
    // Only a development build takes these from the environment. A release
    // trusts nothing but what it was built with.
    let given = cfg!(debug_assertions)
        .then(|| std::env::var(name).ok())
        .flatten();
    given
        .or_else(|| built.map(str::to_owned))
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn channel() -> Option<(url::Url, String)> {
    let endpoint = setting(
        "LIGHTHOUSE_UPDATE_ENDPOINT",
        option_env!("LIGHTHOUSE_UPDATE_ENDPOINT"),
    )?;
    let key = setting(
        "LIGHTHOUSE_UPDATE_KEY",
        option_env!("LIGHTHOUSE_UPDATE_KEY"),
    )?;
    let endpoint = url::Url::parse(&endpoint).ok()?;
    (endpoint.scheme() == "https" || cfg!(debug_assertions)).then_some((endpoint, key))
}

/// What became of the last attempt, told from the version that runs now.
fn outcome(attempt: &Attempt, current: &str) -> (Option<String>, Option<String>) {
    if attempt.to == current {
        (None, Some(attempt.from.clone()))
    } else if attempt.from == current {
        (Some(attempt.to.clone()), None)
    } else {
        // Installed by hand since; the attempt no longer matters.
        (None, None)
    }
}

fn describe(update: &Update) -> AvailableUpdate {
    AvailableUpdate {
        version: update.version.clone(),
        notes: update
            .body
            .as_deref()
            .map(|notes| notes.chars().take(4_000).collect()),
        date: update.date.map(|date| date.date().to_string()),
    }
}

fn state_of(app: &AppHandle) -> UpdateState {
    let updates = app.state::<Updates>();
    let read = |value: &Mutex<Option<String>>| value.lock().ok().and_then(|value| value.clone());
    UpdateState {
        current: app.package_info().version.to_string(),
        configured: channel().is_some(),
        available: updates
            .found
            .lock()
            .ok()
            .and_then(|found| found.as_ref().map(describe)),
        failed: read(&updates.failed),
        updated_from: read(&updates.updated_from),
    }
}

async fn check(app: &AppHandle) -> Result<(), String> {
    let (endpoint, key) = channel().ok_or("This build has no update channel.")?;
    let unavailable = |_| "Updates could not be checked. Try again later.".to_owned();
    let found = app
        .updater_builder()
        .pubkey(key)
        .endpoints(vec![endpoint])
        .map_err(unavailable)?
        .timeout(CHECK_TIMEOUT)
        .build()
        .map_err(unavailable)?
        .check()
        .await
        .map_err(unavailable)?;
    *app.state::<Updates>()
        .found
        .lock()
        .map_err(|_| "Updates are unavailable")? = found;
    let _ = app.emit("update-state", state_of(app));
    Ok(())
}

/// Look for a newer version from time to time, if the viewer wants that.
pub(crate) async fn watch(app: AppHandle) {
    if let Some(db) = app.state::<AppState>().db.clone() {
        if let Ok(db) = db.lock() {
            let attempt = db
                .get_app_setting(ATTEMPT)
                .ok()
                .flatten()
                .and_then(|value| serde_json::from_value::<Attempt>(value).ok());
            if let Some(attempt) = attempt {
                let current = app.package_info().version.to_string();
                let (failed, updated_from) = outcome(&attempt, &current);
                let updates = app.state::<Updates>();
                if let Ok(mut slot) = updates.failed.lock() {
                    *slot = failed;
                }
                if let Ok(mut slot) = updates.updated_from.lock() {
                    *slot = updated_from;
                }
                let _ = db.delete_app_setting(ATTEMPT);
            }
        }
    }
    if channel().is_none() {
        return;
    }
    tokio::time::sleep(FIRST_CHECK).await;
    loop {
        let wanted = app
            .state::<AppState>()
            .db
            .as_ref()
            .and_then(|db| Some(crate::settings::check_updates(&*db.lock().ok()?)))
            .unwrap_or(false);
        if wanted {
            let _ = check(&app).await;
        }
        tokio::time::sleep(NEXT_CHECK).await;
    }
}

/// A copy of the library, settings and history from before the update.
fn keep_copy(db: &Arc<Mutex<Database>>, data_dir: &Path, version: &str) -> Result<(), String> {
    let failed = |_| "Your library could not be backed up, so nothing was installed.".to_owned();
    let directory = data_dir.join("before-updates");
    std::fs::create_dir_all(&directory).map_err(failed)?;
    let name = format!("library-{version}-{}.db", now_secs());
    db.lock()
        .map_err(|_| "The library is unavailable")?
        .backup_to(directory.join(name))
        .map_err(|_| "Your library could not be backed up, so nothing was installed.")?;
    let mut copies: Vec<_> = std::fs::read_dir(&directory)
        .map_err(failed)?
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("library-"))
        .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
        .collect();
    copies.sort();
    let extra = copies.len().saturating_sub(COPIES);
    for (_, path) in copies.into_iter().take(extra) {
        let _ = std::fs::remove_file(path);
    }
    Ok(())
}

#[tauri::command]
pub fn update_state(app: AppHandle) -> UpdateState {
    state_of(&app)
}

#[tauri::command]
pub async fn update_check(app: AppHandle) -> Result<UpdateState, String> {
    check(&app).await?;
    Ok(state_of(&app))
}

/// Download, verify and start the installer. On success the app closes and
/// the new version opens; on failure this version keeps running untouched.
#[tauri::command]
pub async fn update_install(
    app: AppHandle,
    updates: State<'_, Updates>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let _only = updates
        .installing
        .try_lock()
        .map_err(|_| "The update is already being installed.")?;
    let update = updates
        .found
        .lock()
        .map_err(|_| "Updates are unavailable")?
        .clone()
        .ok_or("There is no update to install.")?;
    let mut received = 0;
    let mut told = std::time::Instant::now();
    let window = app.clone();
    // The signature is checked here, before anything is kept or run.
    let installer = update
        .download(
            move |chunk, total| {
                received += chunk as u64;
                if told.elapsed() > Duration::from_millis(100) || Some(received) == total {
                    told = std::time::Instant::now();
                    let _ = window.emit("update-progress", Progress { received, total });
                }
            },
            || {},
        )
        .await
        .map_err(|error| match error {
            tauri_plugin_updater::Error::Minisign(_)
            | tauri_plugin_updater::Error::Base64(_)
            | tauri_plugin_updater::Error::SignatureUtf8(_)
            | tauri_plugin_updater::Error::SignedVersionMismatch { .. }
            | tauri_plugin_updater::Error::MissingSignedVersion => {
                "The update could not be verified, so it was not installed."
            }
            _ => "The update could not be downloaded. Lighthouse was not changed.",
        })?;
    let current = app.package_info().version.to_string();
    let (db, data_dir) = match (&state.db, &state.data_dir) {
        (Some(db), Some(dir)) => (db.clone(), dir.clone()),
        _ => return Err("The library is unavailable, so nothing was installed.".into()),
    };
    let attempt = Attempt {
        from: current.clone(),
        to: update.version.clone(),
    };
    tauri::async_runtime::spawn_blocking(move || {
        keep_copy(&db, &data_dir, &current)?;
        db.lock()
            .map_err(|_| "The library is unavailable")?
            .set_app_setting(ATTEMPT, &serde_json::json!(attempt), now_secs())
            .map_err(|_| "The library is unavailable".to_owned())
    })
    .await
    .map_err(|_| "The update stopped")??;
    if let Ok(mut player) = state.player.lock() {
        player.shutdown();
    }
    // Starts the installer and ends this process.
    update.install(installer).map_err(|_| {
        "The installer could not be started. Lighthouse was not changed; restart it before playing."
            .to_owned()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_next_start_tells_whether_an_update_worked() {
        let attempt = Attempt {
            from: "0.2.0".into(),
            to: "0.3.0".into(),
        };
        assert_eq!(outcome(&attempt, "0.3.0"), (None, Some("0.2.0".into())));
        assert_eq!(outcome(&attempt, "0.2.0"), (Some("0.3.0".into()), None));
        assert_eq!(outcome(&attempt, "0.4.0"), (None, None));
    }

    #[test]
    fn the_library_is_copied_before_an_update_and_old_copies_go() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Mutex::new(
            Database::open(dir.path().join("cinema.db")).unwrap(),
        ));
        db.lock()
            .unwrap()
            .set_app_setting("kept", &serde_json::json!("yes"), 1)
            .unwrap();
        for version in ["0.1.0", "0.2.0", "0.3.0", "0.4.0", "0.5.0"] {
            keep_copy(&db, dir.path(), version).unwrap();
        }
        let copies: Vec<_> = std::fs::read_dir(dir.path().join("before-updates"))
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .collect();
        assert_eq!(copies.len(), COPIES);
        let copy = Database::open(&copies[0]).unwrap();
        assert_eq!(
            copy.get_app_setting("kept").unwrap(),
            Some(serde_json::json!("yes"))
        );
    }
}

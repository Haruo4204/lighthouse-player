use std::path::PathBuf;

use tauri::{AppHandle, Emitter, Manager, State};

#[cfg(windows)]
use crate::player_window;

use crate::settings::SettingChange;
use crate::types::{PlayerStatusSnapshot, StartupInfo, StreamFacts};
use crate::AppState;

const MAX_PATH_LEN: usize = 4096;

#[tauri::command]
pub fn get_startup_info(state: State<'_, AppState>) -> Result<StartupInfo, String> {
    let mut installed_addons_count = 0usize;
    let mut continue_watching_count = 0usize;

    if let Some(db_arc) = &state.db {
        if let Ok(db) = db_arc.lock() {
            if let Ok(addons) = db.list_installed_extensions() {
                installed_addons_count = addons.len();
            }
            if let Ok(profiles) = db.list_profiles() {
                if let Some(profile) = profiles.first() {
                    if let Ok(cw) = db.continue_watching(profile.id, 24) {
                        continue_watching_count = cw.len();
                    }
                }
            }
        }
    }

    let (mpv_available, mpv_unavailable_reason) = match state.player.lock() {
        Ok(player) => (
            player.is_mpv_available(),
            player.unavailable_reason().map(str::to_owned),
        ),
        Err(_) => (false, Some("Player state lock poisoned".to_owned())),
    };

    let sample_video_path = find_sample_video();

    Ok(StartupInfo {
        app_name: "Lighthouse".to_owned(),
        data_dir: state
            .data_dir
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        db_available: state.db_available,
        db_error: state.db_error.clone(),
        installed_addons_count,
        continue_watching_count,
        mpv_available,
        mpv_unavailable_reason,
        sample_video_path,
    })
}

pub(crate) fn find_sample_video() -> Option<String> {
    let candidates = [
        PathBuf::from("test_assets/sample.mp4"),
        PathBuf::from("test_assets/sample.mkv"),
        PathBuf::from("test_assets/sample.webm"),
    ];
    for candidate in candidates {
        if candidate.is_file() {
            if let Ok(canon) = candidate.canonicalize() {
                return Some(canon.to_string_lossy().into_owned());
            }
        }
    }
    None
}

#[tauri::command]
pub fn player_play_local(
    path: String,
    state: State<'_, AppState>,
    _app: AppHandle,
) -> Result<(), String> {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_PATH_LEN {
        return Err("Invalid video file path".to_owned());
    }
    let path_buf = PathBuf::from(trimmed);
    let mut player = state
        .player
        .lock()
        .map_err(|_| "Player state lock poisoned".to_owned())?;
    if player.is_active() {
        player.stop()?;
    }
    if let Ok(db) = crate::library::database(&state) {
        player.prepare_preferences(&crate::settings::playback_preferences(&db)?, None);
    }
    player.play_local(path_buf)?;
    show_player(&_app, &mut player)
}

pub(crate) fn show_player(
    _app: &AppHandle,
    _player: &mut crate::player_host::PlayerHost,
) -> Result<(), String> {
    #[cfg(windows)]
    if let Err(err) = player_window::show(_app) {
        let _ = _player.stop();
        let _ = player_window::hide(_app);
        return Err(format!("Could not show the video: {err}"));
    }
    Ok(())
}

#[tauri::command]
pub fn player_speed(speed: f64, state: State<'_, AppState>) -> Result<(), String> {
    state
        .player
        .lock()
        .map_err(|_| "Playback is unavailable")?
        .set_speed(speed)
}

#[tauri::command]
pub fn player_delay(kind: String, seconds: f64, state: State<'_, AppState>) -> Result<(), String> {
    state
        .player
        .lock()
        .map_err(|_| "Playback is unavailable")?
        .set_delay(&kind, seconds)
}

#[tauri::command]
pub fn player_toggle_pause(state: State<'_, AppState>) -> Result<(), String> {
    let mut player = state
        .player
        .lock()
        .map_err(|_| "Player state lock poisoned".to_owned())?;
    player.toggle_pause()
}

#[tauri::command]
pub fn player_seek(position_secs: f64, state: State<'_, AppState>) -> Result<(), String> {
    if !position_secs.is_finite() || position_secs < 0.0 {
        return Err("Seek position must be a non-negative finite number".to_owned());
    }
    let mut player = state
        .player
        .lock()
        .map_err(|_| "Player state lock poisoned".to_owned())?;
    player.seek(position_secs)
}

#[tauri::command]
pub fn player_set_volume(volume: f64, state: State<'_, AppState>) -> Result<(), String> {
    if !volume.is_finite() {
        return Err("Volume must be a finite number".to_owned());
    }
    let mut player = state
        .player
        .lock()
        .map_err(|_| "Player state lock poisoned".to_owned())?;
    player.set_volume(volume)
}

#[tauri::command]
pub fn player_toggle_mute(state: State<'_, AppState>) -> Result<(), String> {
    let mut player = state
        .player
        .lock()
        .map_err(|_| "Player state lock poisoned".to_owned())?;
    player.toggle_mute()
}

#[tauri::command]
pub fn player_stop(_app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let mut player = state
        .player
        .lock()
        .map_err(|_| "Player state lock poisoned".to_owned())?;
    let stopped = player.stop();
    crate::settings::remember_volume(&state, &mut player);
    if player.take_progress_changed() {
        let _ = _app.emit("watch-progress-changed", ());
    }
    // The page is opaque again, so the video surface can always go away.
    #[cfg(windows)]
    player_window::hide(&_app).map_err(|err| err.to_string())?;
    stopped
}

#[tauri::command]
pub fn player_get_snapshot(
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<PlayerStatusSnapshot, String> {
    let mut player = state
        .player
        .lock()
        .map_err(|_| "Player state lock poisoned".to_owned())?;
    let mut snapshot = player.poll_snapshot();
    if player.take_progress_changed() {
        let _ = app.emit("watch-progress-changed", ());
    }
    if let Some((session, request, language)) = player.take_preferred_subtitle() {
        tauri::async_runtime::spawn(crate::subtitles::load_preferred(
            app.clone(),
            session,
            request,
            language,
        ));
    }
    if let Some((card, episode)) = player.take_next_preparation() {
        tauri::async_runtime::spawn(crate::watch::prepare_next(app.clone(), card, episode));
    }
    if let Some((session, card, episode)) = player.take_next_episode() {
        snapshot.starting_next = true;
        tauri::async_runtime::spawn(crate::watch::autoplay(app.clone(), session, card, episode));
    }
    Ok(snapshot)
}

/// A small copy of the picture for the glass controls: width and height as
/// little-endian u32, then RGBA rows. Empty when there is no picture.
#[tauri::command]
pub async fn player_frame(width: u32) -> tauri::ipc::Response {
    let frame = tauri::async_runtime::spawn_blocking(move || {
        lighthouse_player::companion::frame(width.clamp(64, 960))
    })
    .await
    .ok()
    .flatten();
    tauri::ipc::Response::new(frame.map_or_else(Vec::new, |frame| {
        let mut bytes = Vec::with_capacity(frame.rgba.len() + 8);
        bytes.extend(frame.width.to_le_bytes());
        bytes.extend(frame.height.to_le_bytes());
        bytes.extend(frame.rgba);
        bytes
    }))
}

#[tauri::command]
pub async fn player_stream_facts() -> StreamFacts {
    let facts = tauri::async_runtime::spawn_blocking(lighthouse_player::companion::stream_facts)
        .await
        .unwrap_or_default();
    StreamFacts {
        buffered_until: facts.buffered_until,
        width: facts.width,
        height: facts.height,
        video_codec: facts.video_codec,
        audio_codec: facts.audio_codec,
        decoder: facts.decoder,
        dropped_frames: facts
            .dropped_frames
            .and_then(|count| u32::try_from(count).ok()),
    }
}

/// Keep subtitles clear of the controls while those are on screen.
#[tauri::command]
pub async fn player_controls_visible(visible: bool) {
    let _ = tauri::async_runtime::spawn_blocking(move || {
        lighthouse_player::companion::tune("sub-pos", if visible { "88" } else { "100" })
    })
    .await;
}

#[tauri::command]
pub fn player_switch_quality(quality: u16, state: State<'_, AppState>) -> Result<(), String> {
    state
        .player
        .lock()
        .map_err(|_| "Playback is unavailable")?
        .switch_quality(quality)
}

#[tauri::command]
pub fn player_select_track(
    kind: String,
    id: Option<i32>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let (language, original) = {
        let mut player = state.player.lock().map_err(|_| "Playback is unavailable")?;
        let language = player.select_track(&kind, id)?;
        let original = language
            .as_deref()
            .is_some_and(|language| player.is_original_audio(language));
        (language, original)
    };
    // The choice becomes the default for the next video.
    if let Some(change) = match (kind.as_str(), id, language) {
        ("subtitle", None, _) => Some(SettingChange::Subtitle("off".into())),
        ("subtitle", _, Some(language)) => Some(SettingChange::Subtitle(language)),
        // Choosing the original means "the original", also for the next title.
        ("audio", _, Some(_)) if original => Some(SettingChange::Audio(String::new())),
        ("audio", _, Some(language)) => Some(SettingChange::Audio(language)),
        _ => None,
    } {
        if let Err(error) = crate::settings::settings_change(change, state) {
            tracing::warn!(%error, "track language could not be remembered");
        }
    }
    Ok(())
}

#[tauri::command]
pub fn player_toggle_fullscreen(app: AppHandle) -> Result<bool, String> {
    let window = app.get_window("main");
    let window = window.ok_or_else(|| "The main window is unavailable".to_owned())?;
    let next = !window.is_fullscreen().map_err(|err| err.to_string())?;
    window.set_fullscreen(next).map_err(|err| err.to_string())?;
    Ok(next)
}

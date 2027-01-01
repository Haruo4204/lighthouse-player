mod browser;
pub mod commands;
mod extensions;
mod genres;
mod home;
mod library;
pub mod player_host;
#[cfg(windows)]
mod player_window;
mod providers;
mod recommend;
mod settings;
mod subtitles;
mod taste;
mod torrent;
pub mod types;
mod updates;
mod watch;
#[cfg(windows)]
mod window_icon;

use std::sync::{Arc, Mutex};

use tauri::Manager;

pub struct AppState {
    pub data_dir: Option<std::path::PathBuf>,
    pub db_available: bool,
    pub db_error: Option<String>,
    pub db: Option<Arc<Mutex<lighthouse_db::Database>>>,
    pub player: Mutex<player_host::PlayerHost>,
    home: home::HomeService,
    watch: watch::WatchChoices,
    browse: browser::BrowseCursors,
    extensions: extensions::ExtensionTickets,
    subtitles: subtitles::SubtitleChoices,
    pub torrents: tokio::sync::OnceCell<Arc<torrent::TorrentHost>>,
}

pub fn run() {
    let data_dir = resolve_data_dir();
    let (db, db_available, db_error) = open_database(data_dir.as_deref());
    {
        let db = db.as_ref().and_then(|db| db.lock().ok());
        providers::restore(db.as_deref());
        if let Some(db) = db.as_deref() {
            providers::set_languages(db);
            settings::apply_title_language(db);
        }
    }
    let home = home::HomeService::new(db.clone(), data_dir.as_deref());
    if extensions::PUBLIC_RELEASE && !home.is_sample() {
        if let Some(db) = db.as_ref().and_then(|db| db.lock().ok()) {
            if let Err(error) = extensions::register_bundled_starters(&db) {
                tracing::warn!(%error, "Could not register built-in extensions");
            }
        }
    }

    if let Some(directory) = data_dir.as_deref().and_then(subtitle_fonts) {
        lighthouse_player::set_subtitle_fonts(&directory);
    }

    let state = AppState {
        data_dir,
        db_available,
        db_error,
        db,
        player: Mutex::new(player_host::PlayerHost::new()),
        home,
        watch: watch::WatchChoices::default(),
        torrents: tokio::sync::OnceCell::new(),
        browse: browser::BrowseCursors::default(),
        extensions: extensions::ExtensionTickets::default(),
        subtitles: subtitles::SubtitleChoices::default(),
    };

    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(state)
        .manage(updates::Updates::default())
        .register_asynchronous_uri_scheme_protocol("artwork", |context, request, responder| {
            let app = context.app_handle().clone();
            tauri::async_runtime::spawn(async move {
                let state = app.state::<AppState>();
                responder.respond(home::artwork_response(&state.home, request.uri().path()).await);
            });
        })
        .setup(|app| {
            #[cfg(windows)]
            {
                player_window::initialize(app.handle());
                if let Some(window) = app.get_webview_window(player_window::MAIN_LABEL) {
                    window_icon::apply(&window);
                }
            }
            #[cfg(not(windows))]
            app.state::<AppState>()
                .player
                .lock()
                .expect("player state at startup")
                .spawn_engine(None);
            settings::restore_appearance(&app.state::<AppState>());
            tauri::async_runtime::spawn(extensions::start_catalogs(app.handle().clone()));
            tauri::async_runtime::spawn(updates::watch(app.handle().clone()));
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() == "main" && matches!(event, tauri::WindowEvent::Destroyed) {
                let state = window.state::<AppState>();
                if let Ok(mut player) = state.player.lock() {
                    player.shutdown();
                }
                window.app_handle().exit(0);
                return;
            }
            #[cfg(windows)]
            if let (player_window::MAIN_LABEL, tauri::WindowEvent::Resized(size)) =
                (window.label(), event)
            {
                player_window::resize(size.width, size.height);
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_startup_info,
            commands::player_play_local,
            commands::player_toggle_pause,
            commands::player_seek,
            commands::player_set_volume,
            commands::player_toggle_mute,
            commands::player_stop,
            commands::player_get_snapshot,
            commands::player_toggle_fullscreen,
            commands::player_select_track,
            commands::player_switch_quality,
            commands::player_frame,
            commands::player_stream_facts,
            commands::player_controls_visible,
            settings::player_appearance,
            commands::player_speed,
            commands::player_delay,
            subtitles::player_find_subtitles,
            subtitles::player_load_subtitle,
            home::home_snapshot,
            home::home_personal,
            taste::welcome,
            taste::welcome_finish,
            taste::taste_reset,
            home::title_related,
            home::titles_prepare,
            home::home_set_saved,
            watch::watch_details,
            watch::watch_trailer,
            watch::watch_sources,
            watch::watch_play,
            browser::browse_page,
            browser::home_shelf_page,
            browser::search_titles,
            browser::person_titles,
            browser::recent_searches,
            browser::record_search,
            browser::clear_recent_searches,
            library::library_snapshot,
            library::library_collection,
            library::library_create_collection,
            library::library_edit_collection,
            library::library_collection_member,
            library::library_mark_watched,
            library::library_dismiss,
            library::library_clear_history,
            extensions::extensions_list,
            extensions::extension_dismiss,
            extensions::extension_check_sources,
            extensions::extension_preview,
            extensions::extension_grant,
            extensions::extension_preview_update,
            extensions::extension_confirm,
            extensions::extension_set_enabled,
            extensions::extension_remove,
            providers::services,
            providers::service_connect,
            settings::settings_view,
            settings::settings_change,
            settings::license_overview,
            updates::update_state,
            updates::update_check,
            updates::update_install,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Lighthouse");
}

/// The subtitle fonts, as files the playback engine can open.
fn subtitle_fonts(data_dir: &std::path::Path) -> Option<std::path::PathBuf> {
    macro_rules! fonts {
        ($($name:literal),*) => {
            [$(($name, include_bytes!(concat!("../../assets/fonts/subtitles/", $name)).as_slice())),*]
        };
    }
    let directory = data_dir.join("fonts");
    std::fs::create_dir_all(&directory).ok()?;
    for (name, data) in fonts![
        "1-Medium-Latin.ttf",
        "1-SemiBold-Latin.ttf",
        "1-Bold-Latin.ttf",
        "2-Medium-Arabic.ttf",
        "2-SemiBold-Arabic.ttf",
        "2-Bold-Arabic.ttf"
    ] {
        let path = directory.join(name);
        let present = std::fs::metadata(&path).is_ok_and(|file| file.len() == data.len() as u64);
        if !present {
            std::fs::write(&path, data).ok()?;
        }
    }
    Some(directory)
}

fn resolve_data_dir() -> Option<std::path::PathBuf> {
    if let Some(dir) = std::env::var_os(lighthouse_core::DATA_DIR_ENV_VAR).filter(|v| !v.is_empty())
    {
        return Some(std::path::PathBuf::from(dir));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            if exe_dir
                .join(lighthouse_core::PORTABLE_MARKER_FILE)
                .is_file()
            {
                return Some(exe_dir.join(lighthouse_core::PORTABLE_DATA_DIR_NAME));
            }
        }
    }
    #[cfg(windows)]
    {
        std::env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .map(|appdata| std::path::PathBuf::from(appdata).join("ChezHaruoCinema"))
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|home| std::path::PathBuf::from(home).join(".local/share/lighthouse"))
    }
}

fn open_database(
    data_dir: Option<&std::path::Path>,
) -> (
    Option<Arc<Mutex<lighthouse_db::Database>>>,
    bool,
    Option<String>,
) {
    let Some(dir) = data_dir else {
        return (
            None,
            false,
            Some("No platform data directory available".to_owned()),
        );
    };
    if let Err(err) = std::fs::create_dir_all(dir) {
        return (
            None,
            false,
            Some(format!("Failed to create data directory: {err}")),
        );
    }
    let db_path = dir.join("cinema.db");
    match lighthouse_db::Database::open(&db_path) {
        Ok(db) => (Some(Arc::new(Mutex::new(db))), true, None),
        Err(err) => (None, false, Some(format!("Database open failed: {err}"))),
    }
}

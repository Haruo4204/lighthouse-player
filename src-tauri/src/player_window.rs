//! Video inside the main window.
//!
//! mpv draws into a child window that sits behind the webview. While a video
//! is open the page is transparent, so the picture shows through and the
//! page draws the controls above it. There is no second window to manage.

use std::sync::OnceLock;

use lighthouse_player::windows_embed::VideoBackdrop;
use tauri::window::Color;
use tauri::{AppHandle, Manager};

use crate::AppState;

pub const MAIN_LABEL: &str = "main";

static BACKDROP: OnceLock<VideoBackdrop> = OnceLock::new();

pub fn initialize(app: &AppHandle) {
    let state = app.state::<AppState>();
    let mut player = state.player.lock().expect("player state at startup");
    match create_backdrop(app) {
        Ok(backdrop) => {
            let wid = backdrop.wid_value();
            let _ = BACKDROP.set(backdrop);
            player.spawn_engine(Some(wid));
        }
        Err(error) => player.mark_unavailable(format!("Could not prepare the player: {error}")),
    }
}

fn create_backdrop(app: &AppHandle) -> Result<VideoBackdrop, String> {
    let window = app
        .get_window(MAIN_LABEL)
        .ok_or("the main window is missing")?;
    let size = window.inner_size().map_err(|error| error.to_string())?;
    let parent = window.hwnd().map_err(|error| error.to_string())?;
    VideoBackdrop::create(parent.0 as isize, size.width as i32, size.height as i32)
        .map_err(|error| error.to_string())
}

/// Follow the main window's client area.
pub fn resize(width: u32, height: u32) {
    if width > 0 && height > 0 {
        if let Some(backdrop) = BACKDROP.get() {
            backdrop.resize(width as i32, height as i32);
        }
    }
}

/// The page paints its own background; this only decides what is behind it.
fn set_page_transparent(app: &AppHandle, transparent: bool) -> tauri::Result<()> {
    if let Some(webview) = app.get_webview(MAIN_LABEL) {
        let color = if transparent {
            Color(0, 0, 0, 0)
        } else {
            Color(11, 10, 12, 255)
        };
        webview.set_background_color(Some(color))?;
    }
    Ok(())
}

pub fn show(app: &AppHandle) -> tauri::Result<()> {
    set_page_transparent(app, true)?;
    if let Some(window) = app.get_window(MAIN_LABEL) {
        if window.is_minimized()? {
            window.unminimize()?;
        }
        let size = window.inner_size()?;
        resize(size.width, size.height);
    }
    if let Some(backdrop) = BACKDROP.get() {
        backdrop.set_visible(true);
    }
    Ok(())
}

pub fn hide(app: &AppHandle) -> tauri::Result<()> {
    set_page_transparent(app, false)?;
    if let Some(backdrop) = BACKDROP.get() {
        backdrop.set_visible(false);
    }
    if let Some(window) = app.get_window(MAIN_LABEL) {
        if window.is_fullscreen()? {
            window.set_fullscreen(false)?;
        }
    }
    Ok(())
}

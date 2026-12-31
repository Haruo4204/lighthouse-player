use lighthouse_core::{
    LanguageTag, Preferences, PreferencesLoad, SubtitlePreference, PREFERENCES_SETTINGS_KEY,
};
use lighthouse_db::Database;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tauri::State;
use ts_rs::TS;

use crate::{library, watch::now_secs, AppState};

#[derive(Serialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct SettingsView {
    pub compact_sidebar: bool,
    pub reduce_motion: bool,
    pub full_motion: bool,
    pub sample_artwork: bool,
    pub sample_available: bool,
    /// Home follows the viewer's taste.
    pub personalize: bool,
    /// Pictures of unwatched episodes are blurred.
    pub hide_spoilers: bool,
    /// Titles in their original language instead of English.
    pub original_titles: bool,
    /// Look for a newer version when Lighthouse starts.
    pub check_updates: bool,
    pub resume: bool,
    pub volume: u16,
    pub speed: f64,
    pub autoplay: bool,
    pub audio: String,
    pub subtitle: String,
}

#[derive(Deserialize)]
#[serde(tag = "name", content = "value", rename_all = "camelCase")]
pub enum SettingChange {
    CompactSidebar(bool),
    ReduceMotion(bool),
    FullMotion(bool),
    SampleArtwork(bool),
    Personalize(bool),
    HideSpoilers(bool),
    OriginalTitles(bool),
    CheckUpdates(bool),
    Resume(bool),
    Volume(u16),
    Speed(f64),
    Autoplay(bool),
    Audio(String),
    Subtitle(String),
}

fn appearance(db: &Database) -> Result<Map<String, Value>, String> {
    Ok(db
        .get_app_setting("settings")
        .map_err(|_| "Could not read appearance settings")?
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default())
}

pub(crate) fn sample_enabled(db: Option<&Database>) -> bool {
    sample_available()
        && db
            .and_then(|db| appearance(db).ok())
            .and_then(|appearance| {
                appearance
                    .get("show_sample_artwork")
                    .and_then(Value::as_bool)
            })
            .unwrap_or(true)
}

pub(crate) fn personalize(db: &Database) -> bool {
    appearance(db)
        .ok()
        .and_then(|settings| settings.get("personalize").and_then(Value::as_bool))
        .unwrap_or(true)
}

pub(crate) fn check_updates(db: &Database) -> bool {
    appearance(db)
        .ok()
        .and_then(|settings| settings.get("check_updates").and_then(Value::as_bool))
        .unwrap_or(true)
}

pub(crate) fn apply_title_language(db: &Database) {
    let original = appearance(db)
        .ok()
        .and_then(|settings| settings.get("original_titles").and_then(Value::as_bool))
        .unwrap_or(false);
    lighthouse_metadata::known::show_original_titles(original);
}

fn sample_available() -> bool {
    std::env::var("CHEZ_HARUO_CINEMA_SAMPLE").as_deref() == Ok("1")
}

fn stored_preferences(db: &Database) -> Result<PreferencesLoad<Value>, String> {
    let raw = db
        .get_app_setting(PREFERENCES_SETTINGS_KEY)
        .map_err(|_| "Could not read playback preferences")?;
    Ok(Preferences::load_stored_value(raw, |value| {
        serde_json::from_value(value.clone()).map_err(|err| err.to_string())
    }))
}

pub(crate) fn playback_preferences(db: &Database) -> Result<Preferences, String> {
    Ok(stored_preferences(db)?.session_preferences())
}

fn write_preferences(
    db: &Database,
    prefs: &Preferences,
    stored: PreferencesLoad<Value>,
) -> Result<(), String> {
    let plan = prefs.plan_save(stored).map_err(|err| err.to_string())?;
    let value = serde_json::to_value(prefs).map_err(|_| "Could not encode playback preferences")?;
    if let Some(quarantine) = plan.quarantine() {
        if let Some(previous) = db
            .get_app_setting(quarantine.key())
            .map_err(|_| "Could not read the preserved preferences")?
        {
            if previous != *quarantine.raw() {
                return Err(
                    "A different unreadable preferences blob has already been preserved".into(),
                );
            }
        }
        db.set_app_setting(quarantine.key(), quarantine.raw(), now_secs())
            .map_err(|_| "Could not preserve previous preferences")?;
    }
    db.set_app_setting(plan.preferences_key(), &value, now_secs())
        .map_err(|_| "Could not save playback preferences".into())
}

fn view(db: &Database) -> Result<SettingsView, String> {
    let appearance = appearance(db)?;
    let pref = playback_preferences(db)?;
    let set = |key: &str| {
        appearance
            .get(key)
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    Ok(SettingsView {
        compact_sidebar: set("compact_sidebar"),
        reduce_motion: set("reduce_motion"),
        full_motion: set("full_motion"),
        sample_artwork: appearance
            .get("show_sample_artwork")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        sample_available: sample_available(),
        personalize: personalize(db),
        hide_spoilers: set("hide_spoilers"),
        original_titles: set("original_titles"),
        check_updates: check_updates(db),
        resume: pref.playback.resume_where_left_off,
        volume: pref.playback.volume_percent(),
        speed: pref.playback.speed_multiplier(),
        autoplay: pref.playback.autoplay_next_episode,
        audio: pref
            .languages
            .audio
            .as_ref()
            .map(|tag| tag.as_str().to_owned())
            // The original language is the standard choice.
            .filter(|tag| tag != "und")
            .unwrap_or_default(),
        subtitle: match &pref.languages.subtitles {
            SubtitlePreference::Automatic => "automatic".into(),
            SubtitlePreference::Off => "off".into(),
            SubtitlePreference::Preferred(tag) => tag.as_str().into(),
        },
    })
}

#[tauri::command]
pub fn settings_view(state: State<'_, AppState>) -> Result<SettingsView, String> {
    view(&*library::database(&state)?)
}

#[tauri::command]
pub fn settings_change(
    change: SettingChange,
    state: State<'_, AppState>,
) -> Result<SettingsView, String> {
    let db = library::database(&state)?;
    let field = match change {
        SettingChange::CompactSidebar(value) => Some(("compact_sidebar", value)),
        SettingChange::ReduceMotion(value) => Some(("reduce_motion", value)),
        SettingChange::FullMotion(value) => Some(("full_motion", value)),
        SettingChange::Personalize(value) => Some(("personalize", value)),
        SettingChange::HideSpoilers(value) => Some(("hide_spoilers", value)),
        SettingChange::OriginalTitles(value) => Some(("original_titles", value)),
        SettingChange::CheckUpdates(value) => Some(("check_updates", value)),
        SettingChange::SampleArtwork(value) => Some(("show_sample_artwork", value)),
        _ => None,
    };
    if let Some((key, value)) = field {
        let mut settings = appearance(&db)?;
        settings.insert(key.into(), Value::Bool(value));
        if key == "reduce_motion" {
            settings.remove("full_motion");
        } else if key == "full_motion" && value {
            settings.insert("reduce_motion".into(), Value::Bool(false));
        }
        db.set_app_setting("settings", &Value::Object(settings), now_secs())
            .map_err(|_| "Could not save appearance")?;
        if key == "original_titles" {
            apply_title_language(&db);
            state.home.forget_records();
        }
    } else {
        let stored = stored_preferences(&db)?;
        let mut pref = stored.session_preferences();
        match change {
            SettingChange::Resume(value) => pref.playback.resume_where_left_off = value,
            SettingChange::Autoplay(value) => pref.playback.autoplay_next_episode = value,
            SettingChange::Volume(value) => pref
                .playback
                .set_volume_percent(value)
                .map_err(|error| error.to_string())?,
            SettingChange::Speed(value) => pref
                .playback
                .set_speed_multiplier(value)
                .map_err(|error| error.to_string())?,
            SettingChange::Audio(value) => {
                pref.languages.audio = if value.trim().is_empty() {
                    None
                } else {
                    Some(
                        LanguageTag::parse(&value)
                            .map_err(|_| "Enter a language code such as en or ar")?,
                    )
                };
            }
            SettingChange::Subtitle(value) => pref.set_subtitle_preference(match value.as_str() {
                "automatic" => SubtitlePreference::Automatic,
                "off" => SubtitlePreference::Off,
                _ => SubtitlePreference::Preferred(
                    LanguageTag::parse(&value)
                        .map_err(|_| "Enter a language code such as en or ar")?,
                ),
            }),
            _ => return Err("Unknown setting".into()),
        }
        write_preferences(&db, &pref, stored)?;
        crate::providers::set_languages(&db);
    }
    view(&db)
}

/// Keep the volume the viewer last used.
pub(crate) fn remember_volume(state: &AppState, player: &mut crate::player_host::PlayerHost) {
    let Some((volume, muted)) = player.take_volume_change() else {
        return;
    };
    let saved = library::database(state).and_then(|db| {
        let stored = stored_preferences(&db)?;
        let mut preferences = stored.session_preferences();
        preferences
            .playback
            .set_volume_percent(volume)
            .map_err(|error| error.to_string())?;
        preferences.playback.muted = muted;
        write_preferences(&db, &preferences, stored)
    });
    if let Err(error) = saved {
        tracing::warn!(%error, "volume could not be remembered");
    }
}

const APPEARANCE_KEY: &str = "player_appearance";

/// How subtitles and the picture are drawn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase", default)]
pub struct PlayerAppearance {
    /// modern, system or serif.
    pub subtitle_font: String,
    /// 1.0 is the standard size.
    pub subtitle_size: f64,
    /// regular, medium or bold.
    pub subtitle_weight: String,
    /// white, yellow, cyan or green.
    pub subtitle_color: String,
    /// soft, strong or outline.
    pub subtitle_shadow: String,
    /// Opacity of the box behind the text; 0 leaves it out.
    pub subtitle_background: f64,
    /// low, standard or high.
    pub subtitle_position: String,
    /// Draw subtitles that bring their own styling as they were made.
    pub subtitle_styles: bool,
    /// Crop the picture to fill the window instead of adding bars.
    pub fill: bool,
    /// What earlier versions called the shadow; read once, never written.
    #[serde(skip_serializing)]
    #[ts(skip)]
    subtitle_edge: String,
}

impl Default for PlayerAppearance {
    fn default() -> Self {
        Self {
            subtitle_font: "modern".into(),
            subtitle_size: 1.0,
            subtitle_weight: "medium".into(),
            subtitle_color: "white".into(),
            subtitle_shadow: "soft".into(),
            subtitle_background: 0.0,
            subtitle_position: "standard".into(),
            subtitle_styles: true,
            fill: false,
            subtitle_edge: String::new(),
        }
    }
}

impl PlayerAppearance {
    /// Unknown or out-of-range values fall back to the standard look.
    fn options(&self) -> Vec<(&'static str, String)> {
        let within = |value: f64, low: f64, high: f64, standard: f64| {
            if value.is_finite() {
                value.clamp(low, high)
            } else {
                standard
            }
        };
        let size = within(self.subtitle_size, 0.5, 2.5, 1.0);
        let background = within(self.subtitle_background, 0.0, 1.0, 0.0);
        let color = match self.subtitle_color.as_str() {
            "yellow" => "#FFF2D479",
            "cyan" => "#FF9FE3F0",
            "green" => "#FFA8E6A1",
            _ => "#FFFFFFFF",
        };
        let font = match (self.subtitle_font.as_str(), self.subtitle_weight.as_str()) {
            ("system", "bold") => "Segoe UI Bold",
            ("system", "regular") => "Segoe UI",
            ("system", _) => "Segoe UI Semibold",
            ("serif", "bold") => "Times New Roman Bold",
            ("serif", _) => "Times New Roman",
            (_, "regular") => "Lighthouse Subtitles",
            (_, "bold") => "Lighthouse Subtitles Bold",
            _ => "Lighthouse Subtitles Semibold",
        };
        // Edge colour and width, blur, and the drop shadow's distance.
        let (edge, outline, blur, shadow, back) = match self.subtitle_shadow.as_str() {
            "strong" => ("#E6000000", "1.7", "1.6", "1.4", "#B0000000"),
            "outline" => ("#FF000000", "1.8", "0", "0", "#00000000"),
            _ => ("#C0000000", "1.5", "1.7", "1.2", "#A0000000"),
        };
        let boxed = background > 0.0;
        vec![
            ("sub-font", font.into()),
            ("sub-scale", format!("{size}")),
            ("sub-color", color.into()),
            (
                "sub-border-style",
                if boxed {
                    "background-box"
                } else {
                    "outline-and-shadow"
                }
                .into(),
            ),
            ("sub-outline-color", edge.into()),
            ("sub-outline-size", if boxed { "0" } else { outline }.into()),
            ("sub-blur", if boxed { "0" } else { blur }.into()),
            ("sub-shadow-offset", if boxed { "5" } else { shadow }.into()),
            (
                "sub-back-color",
                if boxed {
                    format!("#{:02X}000000", (background * 255.0).round() as u8)
                } else {
                    back.into()
                },
            ),
            (
                "sub-margin-y",
                match self.subtitle_position.as_str() {
                    "low" => "26",
                    "high" => "104",
                    _ => "46",
                }
                .into(),
            ),
            ("sub-line-spacing", "2".into()),
            (
                "sub-ass-override",
                if self.subtitle_styles {
                    "scale"
                } else {
                    "force"
                }
                .into(),
            ),
            ("panscan", if self.fill { "1" } else { "0" }.into()),
        ]
    }

    /// Settings of an earlier version in today's terms.
    fn current(mut self) -> Self {
        if std::mem::take(&mut self.subtitle_edge) == "box" {
            self.subtitle_background = 0.72;
        }
        self
    }

    fn apply(&self) {
        for (name, value) in self.options() {
            if !lighthouse_player::companion::tune(name, &value) {
                tracing::debug!(name, "player appearance option was not applied");
            }
        }
    }
}

fn saved_appearance(state: &AppState) -> PlayerAppearance {
    library::database(state)
        .ok()
        .and_then(|db| db.get_app_setting(APPEARANCE_KEY).ok().flatten())
        .and_then(|value| serde_json::from_value::<PlayerAppearance>(value).ok())
        .unwrap_or_default()
        .current()
}

pub(crate) fn restore_appearance(state: &AppState) {
    saved_appearance(state).apply();
}

/// Read the current look, or save and apply a new one.
#[tauri::command]
pub async fn player_appearance(
    change: Option<PlayerAppearance>,
    state: State<'_, AppState>,
) -> Result<PlayerAppearance, String> {
    let Some(change) = change else {
        return Ok(saved_appearance(&state));
    };
    change.apply();
    let value = serde_json::to_value(&change).map_err(|_| "Could not save subtitle appearance")?;
    library::database(&state)?
        .set_app_setting(APPEARANCE_KEY, &value, now_secs())
        .map_err(|_| "Could not save subtitle appearance")?;
    Ok(change)
}

#[tauri::command]
pub fn license_overview() -> Vec<String> {
    include_str!("../../THIRD_PARTY_NOTICES.md")
        .lines()
        .skip_while(|line| *line != "## Overview")
        .skip(1)
        .take_while(|line| !line.starts_with("## "))
        .filter_map(|line| line.strip_prefix("- "))
        .map(|line| line.replace("&quot;", "\""))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::PlayerAppearance;

    #[test]
    fn unknown_appearance_values_fall_back_to_the_standard_look() {
        let odd = PlayerAppearance {
            subtitle_font: "url(x)".into(),
            subtitle_size: f64::NAN,
            subtitle_weight: "?".into(),
            subtitle_color: "url(x)".into(),
            subtitle_shadow: "?".into(),
            subtitle_background: f64::INFINITY,
            subtitle_position: "?".into(),
            ..PlayerAppearance::default()
        };
        assert_eq!(odd.options(), PlayerAppearance::default().options());
        let partial: PlayerAppearance = serde_json::from_str(r#"{"subtitleSize":1.4}"#).unwrap();
        assert_eq!(partial.subtitle_color, "white");
    }

    #[test]
    fn a_box_chosen_in_an_earlier_version_stays() {
        let old: PlayerAppearance =
            serde_json::from_str(r#"{"subtitleColor":"yellow","subtitleEdge":"box"}"#).unwrap();
        let current = old.current();
        assert!(current
            .options()
            .contains(&("sub-back-color", "#B8000000".into())));
        assert_eq!(current.subtitle_background, 0.72);
        assert_eq!(current.subtitle_color, "yellow");
    }
}

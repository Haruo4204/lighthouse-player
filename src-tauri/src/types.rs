use serde::{Deserialize, Serialize};
use ts_rs::TS;

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct StartupInfo {
    pub app_name: String,
    pub data_dir: Option<String>,
    pub db_available: bool,
    pub db_error: Option<String>,
    pub installed_addons_count: usize,
    pub continue_watching_count: usize,
    pub mpv_available: bool,
    pub mpv_unavailable_reason: Option<String>,
    pub sample_video_path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub enum PlaybackPhase {
    Idle,
    Loading,
    Playing,
    Paused,
    Ended,
    Error,
}

impl PlaybackPhase {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Loading | Self::Playing | Self::Paused)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct PlayerStatusSnapshot {
    pub phase: PlaybackPhase,
    pub buffering: bool,
    pub quality: Option<u16>,
    pub qualities: Vec<u16>,
    pub position_secs: f64,
    pub duration_secs: f64,
    pub volume: f64,
    pub muted: bool,
    pub mpv_available: bool,
    pub unavailable_reason: Option<String>,
    pub error_message: Option<String>,
    pub active_title: Option<String>,
    pub tracks: Vec<PlaybackTrack>,
    pub speed: f64,
    pub subtitle_delay: f64,
    pub audio_delay: f64,
    pub subtitle_session: Option<String>,
    /// The library title being played; absent for local files.
    pub card: Option<String>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub next_season: Option<u32>,
    pub next_episode: Option<u32>,
    /// The next episode is being opened automatically.
    pub starting_next: bool,
}

/// Technical details, shown separately from the ordinary menus.
#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct StreamFacts {
    pub buffered_until: Option<f64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub decoder: Option<String>,
    pub dropped_frames: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct PlaybackTrack {
    pub id: i32,
    pub kind: String,
    /// Normalized language tag, when the video states one.
    pub language: Option<String>,
    /// Title given by the video, when it adds something to the language.
    pub title: Option<String>,
    /// Codec and channels, for the technical view.
    pub detail: String,
    pub forced: bool,
    pub hearing_impaired: bool,
    pub external: bool,
    pub selected: bool,
}

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct WatchDetails {
    pub title: String,
    pub description: Option<String>,
    pub year: Option<u16>,
    pub rating: Option<f32>,
    pub age_rating: Option<String>,
    pub genres: Vec<String>,
    pub runtime_minutes: Option<u32>,
    pub episodes: Vec<WatchEpisode>,
    pub cast: Vec<String>,
    pub directors: Vec<String>,
    pub has_logo: bool,
    /// Why a series has no episode list, in viewer language.
    pub episodes_error: Option<String>,
    /// What the main Play button starts.
    pub next: Option<WatchNext>,
}

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct WatchNext {
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub resuming: bool,
    pub remaining_minutes: Option<u32>,
}

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct WatchEpisode {
    pub season: u32,
    pub episode: u32,
    pub title: String,
    pub description: Option<String>,
    pub runtime_minutes: Option<u32>,
    pub air_date: Option<String>,
    pub fraction: f64,
    pub watched: bool,
    pub unavailable: Option<String>,
    pub has_thumbnail: bool,
}

/// A preview clip: a direct file, or a YouTube trailer ID.
#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct WatchTrailer {
    pub file: Option<String>,
    pub youtube: Option<String>,
}

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct WatchSource {
    pub id: String,
    pub title: String,
    pub quality: Option<String>,
}

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct HomeCard {
    pub id: String,
    pub title: String,
    pub kind: String,
    pub description: Option<String>,
    pub year: Option<u16>,
    pub rating: Option<f32>,
    pub genres: Vec<String>,
    pub runtime_minutes: Option<u32>,
    pub anime: bool,
    pub upcoming: bool,
    pub has_poster: bool,
    pub has_backdrop: bool,
    pub saved: bool,
    /// ISO release date, when a catalog states one.
    pub released: Option<String>,
    /// Sort keys, highest first: widely watched, talked about right now,
    /// and well rated by enough people.
    pub popularity: f32,
    pub trend: f32,
    pub acclaim: f32,
    /// Match with local viewing history.
    pub score: f32,
}

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct HomeProgress {
    pub card: HomeCard,
    pub fraction: f64,
    pub remaining_minutes: Option<u32>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
}

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct HomeShelf {
    pub id: String,
    pub name: String,
    pub paginated: bool,
    pub cards: Vec<HomeCard>,
}

/// Home as it is arranged for this viewer.
#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct HomeArrangement {
    pub featured: Vec<HomeCard>,
    pub shelves: Vec<HomeShelf>,
}

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct HomeSnapshot {
    pub profile_name: Option<String>,
    pub featured: Vec<HomeCard>,
    pub continue_watching: Vec<HomeProgress>,
    pub shelves: Vec<HomeShelf>,
    pub has_addons: bool,
    pub refresh_failed: bool,
    pub sample: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_ts_bindings() {
        StartupInfo::export_all().expect("export StartupInfo");
        PlaybackPhase::export_all().expect("export PlaybackPhase");
        PlayerStatusSnapshot::export_all().expect("export PlayerStatusSnapshot");
        HomeSnapshot::export_all().expect("export HomeSnapshot");
    }
}

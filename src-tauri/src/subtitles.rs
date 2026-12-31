use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use lighthouse_addon::{redact_text, trust_class_for_base, TrustClass};
use lighthouse_metadata::{MetadataService, ResolvedSubtitle, SubtitleFetcher, SubtitleRequest};
use serde::Serialize;
use tauri::{AppHandle, Manager, State};
use ts_rs::TS;
use url::Url;
use uuid::Uuid;

use crate::AppState;

type Choices = Vec<(Uuid, ResolvedSubtitle)>;

#[derive(Default)]
pub struct SubtitleChoices(Mutex<Option<(Uuid, Choices)>>);

#[derive(Serialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct ExternalSubtitle {
    pub id: String,
    pub language: String,
    pub title: String,
    pub provider: String,
}

fn title(subtitle: &ResolvedSubtitle) -> String {
    subtitle
        .label
        .as_deref()
        .or(subtitle.release_name.as_deref())
        .or(subtitle.subtitle_file_name.as_deref())
        .map(redact_text)
        // Some providers name a file by its number, of which nothing is left.
        .filter(|title| title.chars().any(char::is_alphanumeric))
        .unwrap_or_else(|| redact_text(&subtitle.addon_name))
}

/// Languages offered first when nothing else is known about the viewer.
const COMMON: [&str; 2] = ["ar", "en"];
const PER_LANGUAGE: usize = 8;
const MOST: usize = 160;

/// Ask every subtitle provider, by the title's own ID and by its IMDb ID.
pub(crate) async fn search(
    service: &MetadataService,
    request: &SubtitleRequest,
) -> Option<Vec<ResolvedSubtitle>> {
    let shared = request.shared_id.as_ref().map(|id| SubtitleRequest {
        external_id: id.clone(),
        shared_id: None,
        ..request.clone()
    });
    let (own, shared) = tokio::join!(service.subtitles(request), async {
        match &shared {
            Some(shared) => service.subtitles(shared).await.ok(),
            None => None,
        }
    });
    let mut reports = own.ok().into_iter().chain(shared).peekable();
    reports.peek()?;
    let mut seen = HashSet::new();
    Some(
        reports
            .flat_map(|report| report.subtitles)
            .filter(|subtitle| seen.insert(subtitle.url.to_string()))
            .collect(),
    )
}

fn words(name: &str) -> Vec<String> {
    name.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

/// `S02E05` or `2x05` in a release name.
fn numbered(words: &[String]) -> Option<(u32, u32)> {
    words.iter().find_map(|word| {
        let (season, episode) = match word.strip_prefix('s') {
            Some(rest) => rest.split_once('e')?,
            None => word.split_once('x')?,
        };
        let digits = |text: &str| {
            let end = text
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(text.len());
            text[..end].parse::<u32>().ok()
        };
        // `1920x1080` is a picture size.
        Some((digits(season)?, digits(episode)?)).filter(|(season, _)| *season < 60)
    })
}

/// Where a copy was made. Copies from one source share their timing.
fn origin(words: &[String]) -> Option<&'static str> {
    let has = |name: &str| words.iter().any(|word| word == name);
    if ["bluray", "bdrip", "brrip", "bdremux", "bd", "blu"]
        .into_iter()
        .any(has)
    {
        Some("disc")
    } else if [
        "webrip", "webdl", "web", "amzn", "nf", "dsnp", "hmax", "atvp",
    ]
    .into_iter()
    .any(has)
    {
        Some("web")
    } else if ["hdtv", "pdtv", "hdtvrip"].into_iter().any(has) {
        Some("broadcast")
    } else if ["dvdrip", "dvd", "dvdscr"].into_iter().any(has) {
        Some("dvd")
    } else if ["cam", "ts", "telesync", "hdts", "hdcam"]
        .into_iter()
        .any(has)
    {
        Some("cinema")
    } else {
        None
    }
}

/// How likely a subtitle fits this very video. Below zero means it is
/// probably for something else and is never chosen automatically.
fn fit(
    subtitle: &ResolvedSubtitle,
    video: &[String],
    episode: Option<(u32, u32)>,
    fps: Option<f64>,
) -> i32 {
    let names = [
        subtitle.release_name.as_deref(),
        subtitle.subtitle_file_name.as_deref(),
        subtitle.label.as_deref(),
    ];
    let release: Vec<String> = names.into_iter().flatten().flat_map(words).collect();
    let mut score = 0;
    if let (Some(wanted), Some(found)) = (episode, numbered(&release)) {
        score += if wanted == found { 30 } else { -1_000 };
    }
    if !video.is_empty() && !release.is_empty() {
        let common = video
            .iter()
            .filter(|word| word.len() > 1 && release.contains(word))
            .collect::<HashSet<_>>()
            .len();
        score += i32::try_from(common.min(12)).unwrap_or(12) * 3;
        // The group name closes a release name, before the file type.
        let group = video
            .iter()
            .rev()
            .find(|word| !matches!(word.as_str(), "mkv" | "mp4" | "avi" | "m2ts" | "ts"));
        if group.is_some_and(|group| group.len() > 2 && release.contains(group)) {
            score += 25;
        }
        match (origin(video), origin(&release)) {
            (Some(a), Some(b)) if a == b => score += 18,
            (Some(_), Some(_)) => score -= 12,
            _ => {}
        }
    } else if origin(&release) == Some("cinema") {
        score -= 12;
    }
    // A subtitle timed for another frame rate drifts by minutes.
    if let (Some(fps), Some(made_for)) = (fps, subtitle.fps_milli) {
        let gap = (fps - f64::from(made_for) / 1_000.0).abs();
        score += if gap < 0.06 {
            12
        } else if gap > 0.5 {
            -40
        } else {
            0
        };
    }
    score
}

/// Best matches first within each language; the viewer's language first,
/// then Arabic and English, then the rest by name.
fn arrange(
    found: Vec<ResolvedSubtitle>,
    request: &SubtitleRequest,
    preferred: Option<&str>,
    fps: Option<f64>,
) -> Vec<ResolvedSubtitle> {
    let video = request.filename.as_deref().map(words).unwrap_or_default();
    let id = request.shared_id.as_deref().unwrap_or(&request.external_id);
    let episode = id.starts_with("tt").then(|| {
        let mut parts = id.split(':').skip(1).map(str::parse::<u32>);
        Some((parts.next()?.ok()?, parts.next()?.ok()?))
    });
    let mut scored: Vec<_> = found
        .into_iter()
        .map(|subtitle| {
            let language = lighthouse_player::normalize_lang(&subtitle.lang);
            let place = if preferred == Some(language.as_str()) {
                0
            } else {
                COMMON
                    .iter()
                    .position(|common| *common == language)
                    .map_or(COMMON.len() + 1, |index| index + 1)
            };
            let fit = fit(&subtitle, &video, episode.flatten(), fps);
            (place, language, fit, subtitle)
        })
        .filter(|(_, _, fit, _)| *fit > -500)
        .collect();
    scored.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)).then(b.2.cmp(&a.2)));
    let mut kept: HashMap<String, usize> = HashMap::new();
    let mut names = HashSet::new();
    scored
        .into_iter()
        .filter(|(_, language, _, subtitle)| {
            // The same file is often uploaded more than once.
            let name = subtitle
                .release_name
                .as_deref()
                .or(subtitle.subtitle_file_name.as_deref())
                .map(|name| words(name).join(" "));
            if name.is_some_and(|name| !names.insert((language.clone(), name))) {
                return false;
            }
            let count = kept.entry(language.clone()).or_default();
            *count += 1;
            *count <= PER_LANGUAGE
        })
        .map(|(_, _, _, subtitle)| subtitle)
        .take(MOST)
        .collect()
}

async fn frame_rate() -> Option<f64> {
    tauri::async_runtime::spawn_blocking(lighthouse_player::companion::stream_facts)
        .await
        .ok()?
        .fps
}

#[tauri::command]
pub async fn player_find_subtitles(
    state: State<'_, AppState>,
) -> Result<Vec<ExternalSubtitle>, String> {
    let (session, request) = state
        .player
        .lock()
        .map_err(|_| "Playback is unavailable")?
        .subtitle_query()
        .ok_or("Start a movie or episode to find subtitles")?;
    let metadata = state.home.metadata().ok_or("Extensions are unavailable")?;
    let found = search(metadata, &request)
        .await
        .ok_or("Could not find external subtitles")?;
    let preferred = {
        let db = crate::library::database(&state)?;
        let preferences = crate::settings::playback_preferences(&db)?;
        match preferences.languages.subtitles {
            lighthouse_core::SubtitlePreference::Preferred(tag) => Some(tag.as_str().to_owned()),
            _ => None,
        }
    };
    let candidates: Choices = arrange(found, &request, preferred.as_deref(), frame_rate().await)
        .into_iter()
        .map(|subtitle| (Uuid::new_v4(), subtitle))
        .collect();
    let view = candidates
        .iter()
        .map(|(id, subtitle)| ExternalSubtitle {
            id: id.to_string(),
            language: subtitle.lang.clone(),
            title: title(subtitle),
            provider: redact_text(&subtitle.addon_name),
        })
        .collect();
    let player = state.player.lock().map_err(|_| "Playback is unavailable")?;
    if !player
        .subtitle_query()
        .is_some_and(|(active, _)| session == active)
    {
        return Err("Playback changed. Find subtitles for the current title.".into());
    }
    *state
        .subtitles
        .0
        .lock()
        .map_err(|_| "Subtitle selection is unavailable")? = Some((session, candidates));
    Ok(view)
}

#[tauri::command]
pub async fn player_load_subtitle(id: Uuid, state: State<'_, AppState>) -> Result<(), String> {
    let (session, subtitle) = {
        let player = state.player.lock().map_err(|_| "Playback is unavailable")?;
        let (session, _) = player.subtitle_query().ok_or("Playback is unavailable")?;
        let choices = state
            .subtitles
            .0
            .lock()
            .map_err(|_| "Subtitle selection is unavailable")?;
        let (_, candidates) = choices
            .as_ref()
            .filter(|(active, _)| *active == session)
            .ok_or("Find subtitles for the current title")?;
        let (_, subtitle) = candidates
            .iter()
            .find(|(key, _)| *key == id)
            .ok_or("Choose a current subtitle")?;
        (session, subtitle.clone())
    };
    install_subtitle(&state, session, &subtitle, false).await
}

pub(crate) async fn load_preferred(
    app: AppHandle,
    session: Uuid,
    request: SubtitleRequest,
    language: String,
) {
    let state = app.state::<AppState>();
    let Some(metadata) = state.home.metadata() else {
        return;
    };
    let Some(found) = search(metadata, &request).await else {
        return;
    };
    let ordered = arrange(found, &request, Some(&language), frame_rate().await);
    let waiting = || {
        state
            .player
            .lock()
            .is_ok_and(|player| player.awaiting_preferred_subtitle(session))
    };
    // English is the most widely available second choice.
    let mut languages = vec![language.as_str()];
    if language != "en" {
        languages.push("en");
    }
    for wanted in languages {
        if wanted != language
            && state
                .player
                .lock()
                .is_ok_and(|mut player| player.use_embedded_subtitle(session, wanted))
        {
            return;
        }
        for subtitle in ordered
            .iter()
            .filter(|subtitle| lighthouse_player::normalize_lang(&subtitle.lang) == wanted)
            .take(4)
        {
            if !waiting() {
                return;
            }
            if install_subtitle(&state, session, subtitle, true)
                .await
                .is_ok()
            {
                return;
            }
        }
    }
}

async fn install_subtitle(
    state: &AppState,
    session: Uuid,
    subtitle: &ResolvedSubtitle,
    automatic: bool,
) -> Result<(), String> {
    let service = state.home.metadata().ok_or("Extensions are unavailable")?;
    let extension = service
        .get_extension(&subtitle.addon_id)
        .map_err(|_| "The subtitle extension is unavailable")?
        .filter(|extension| extension.enabled())
        .ok_or("The subtitle extension is unavailable")?;
    let base = extension
        .record
        .transport_url
        .as_deref()
        .and_then(|address| Url::parse(address).ok())
        .filter(|address| trust_class_for_base(address) == TrustClass::ConfirmedLocal);
    let directory = state
        .data_dir
        .as_ref()
        .ok_or("The subtitle cache is unavailable")?
        .join("subtitles");
    let fetcher =
        SubtitleFetcher::new(&directory).map_err(|_| "Could not open the subtitle cache")?;
    let file = fetcher
        .fetch_plain(subtitle, base.as_ref())
        .await
        .map_err(|_| "Could not download a supported subtitle file")?;
    let label = title(subtitle);
    let mut player = state.player.lock().map_err(|_| "Playback is unavailable")?;
    if automatic && !player.awaiting_preferred_subtitle(session) {
        return Err("Playback changed while loading subtitles".into());
    }
    player.add_external_subtitle(session, &file.path, &subtitle.lang, &label)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lighthouse_core::MediaKind;

    fn subtitle(lang: &str, release: &str, fps: u32) -> ResolvedSubtitle {
        ResolvedSubtitle {
            addon_id: "test".into(),
            addon_name: "Test".into(),
            also_from: Vec::new(),
            id: release.into(),
            lang: lang.into(),
            label: None,
            url: Url::parse(&format!(
                "https://subs.example/{lang}/{}",
                words(release).join("-")
            ))
            .unwrap(),
            encoding: None,
            fps_milli: Some(fps),
            release_name: Some(release.into()),
            subtitle_file_name: None,
        }
    }

    fn releases(found: &[ResolvedSubtitle]) -> Vec<&str> {
        found
            .iter()
            .filter_map(|subtitle| subtitle.release_name.as_deref())
            .collect()
    }

    #[test]
    fn the_matching_release_comes_first_and_other_episodes_are_dropped() {
        let mut request = SubtitleRequest::new(MediaKind::Episode, "tt0903747:2:5");
        request.filename = Some("Show.S02E05.1080p.BluRay.x264-GROUP.mkv".into());
        let found = vec![
            subtitle("ru", "Show.S02E05.1080p.BluRay.x264-GROUP", 23_976),
            subtitle("en", "Show.S02E05.HDTV.XviD-LOL", 23_976),
            subtitle("en", "Show.S02E05.720p.BluRay.x264-GROUP", 23_976),
            subtitle("en", "Show.S02E06.1080p.BluRay.x264-GROUP", 23_976),
            subtitle("ar", "Show 2x05 WEB", 25_000),
            subtitle("ar", "Show.S02E05.BluRay", 23_976),
            subtitle("ar", "Show S02E05 BluRay", 23_976),
        ];
        let ordered = arrange(found, &request, Some("en"), Some(23.976));
        assert_eq!(
            releases(&ordered),
            [
                "Show.S02E05.720p.BluRay.x264-GROUP",
                "Show.S02E05.HDTV.XviD-LOL",
                "Show.S02E05.BluRay",
                "Show 2x05 WEB",
                "Show.S02E05.1080p.BluRay.x264-GROUP",
            ]
        );
    }

    #[test]
    fn a_picture_size_is_not_an_episode() {
        assert_eq!(numbered(&words("Film 1920x1080 x264")), None);
        assert_eq!(numbered(&words("Show.S1E12v2")), Some((1, 12)));
        assert_eq!(numbered(&words("Show 3x07 HDTV")), Some((3, 7)));
    }

    #[test]
    fn one_language_cannot_crowd_out_the_others() {
        let request = SubtitleRequest::new(MediaKind::Movie, "tt1375666");
        let mut found: Vec<_> = (0..40)
            .map(|index| subtitle("en", &format!("Film cut {index}"), 23_976))
            .collect();
        found.push(subtitle("ar", "Film", 23_976));
        let ordered = arrange(found, &request, None, None);
        assert_eq!(ordered.len(), PER_LANGUAGE + 1);
        assert_eq!(ordered[0].lang, "ar");
    }
}

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lighthouse_core::{MediaItem, MediaKind, Profile};
use lighthouse_metadata::{
    NotQueriedReason, StreamPlan, StreamRequest, SubtitleRequest, TorrentSource,
};
use lighthouse_player::GatedStream;
use tauri::{AppHandle, Emitter, Manager, State};
use uuid::Uuid;

use lighthouse_addon::egress::{trust_class_for_base, TrustClass};

use crate::commands;
use crate::home::TitleRecord;
use crate::player_host::{NowPlaying, PlaybackCandidate, ProgressTarget, VideoSource};
use crate::types::{WatchDetails, WatchEpisode, WatchNext, WatchSource, WatchTrailer};
use crate::AppState;

const MAX_SOURCES: usize = 30;
const MAX_RETAINED_CHOICES: usize = 4 * MAX_SOURCES;

#[derive(Clone)]
struct PlaybackChoice {
    candidate: PlaybackCandidate,
    media: MediaItem,
    episode: Option<(u32, u32)>,
    card: Uuid,
    /// `None` while the episode list is still being looked up.
    next_episode: Option<Option<(u32, u32)>>,
    /// Asked of providers that had not all answered yet.
    unfinished: Option<StreamRequest>,
}

struct Found {
    source: VideoSource,
    title: String,
    quality: Option<u16>,
    subtitles: Option<SubtitleRequest>,
}

/// Play does not wait longer than this for a details page that is slow.
const DETAILS_PATIENCE: Duration = Duration::from_millis(250);

#[derive(Default)]
pub struct WatchChoices(Mutex<VecDeque<(Uuid, PlaybackChoice)>>);

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn minutes(seconds: u32) -> u32 {
    (seconds + 30) / 60
}

#[tauri::command]
pub async fn watch_details(id: Uuid, state: State<'_, AppState>) -> Result<WatchDetails, String> {
    let item = state.home.watch_item(id)?;
    let record = state.home.title_record(id, &item).await;
    let progress = saved_progress(&state, &item);
    let redact = lighthouse_addon::redact_text;
    let movie_next = || {
        let saved = progress.iter().find(|(episode, _, _)| episode.is_none());
        let resuming =
            saved.is_some_and(|(_, progress, _)| progress.resume_position_secs().is_some());
        WatchNext {
            season: None,
            episode: None,
            resuming,
            remaining_minutes: saved
                .filter(|_| resuming)
                .map(|(_, progress, _)| (progress.remaining_secs() / 60.0).ceil() as u32),
        }
    };
    let series = item.kind == MediaKind::Series;
    let Some(detail) = &record.detail else {
        return Ok(WatchDetails {
            title: redact(&item.title),
            description: item.description.as_deref().map(redact),
            year: item.year,
            rating: item.rating,
            age_rating: record.age_rating.clone(),
            genres: item.genres.clone(),
            runtime_minutes: None,
            episodes: Vec::new(),
            cast: Vec::new(),
            directors: Vec::new(),
            has_logo: false,
            episodes_error: series.then(|| EPISODES_UNAVAILABLE.into()),
            next: (!series).then(movie_next),
        });
    };
    let today = chrono::Utc::now().date_naive().to_string();
    let details = detail.details();
    let extras = detail.extras();
    state
        .home
        .set_details_art(id, extras.logo_url.as_deref(), &details.episodes);
    let episode_progress = progress
        .iter()
        .filter_map(|(episode, progress, updated)| Some(((*episode)?, *progress, *updated)))
        .collect::<Vec<_>>();
    let by_number = episode_progress
        .iter()
        .map(|(number, progress, _)| (*number, *progress))
        .collect::<std::collections::HashMap<_, _>>();
    let episodes = details
        .episodes
        .iter()
        .map(|episode| {
            let number = (episode.season_number, episode.episode_number);
            let progress = by_number.get(&number);
            WatchEpisode {
                season: number.0,
                episode: number.1,
                title: redact(&episode.title),
                description: episode.description.as_deref().map(redact),
                runtime_minutes: episode.runtime_secs.map(minutes),
                air_date: episode.air_date.clone(),
                fraction: progress.map_or(0.0, |progress| progress.fraction()),
                watched: progress.is_some_and(|progress| progress.is_finished()),
                has_thumbnail: episode.thumbnail_url.is_some(),
                unavailable: detail.episode_label_at(number.0, number.1, Some(&today)),
            }
        })
        .collect::<Vec<_>>();
    let next = if series {
        let playable = detail.playable_episodes_at(Some(&today));
        lighthouse_metadata::next_up_episode(&playable, &episode_progress)
            .map(|next| WatchNext {
                season: Some(next.episode.season_number),
                episode: Some(next.episode.episode_number),
                resuming: next.resume_position_secs.is_some(),
                remaining_minutes: next
                    .remaining_secs
                    .filter(|_| next.resume_position_secs.is_some())
                    .map(|seconds| (seconds / 60.0).ceil() as u32),
            })
            // Everything is watched: Play starts over.
            .or_else(|| {
                playable
                    .iter()
                    .min_by_key(|episode| {
                        (
                            episode.season_number == 0,
                            episode.season_number,
                            episode.episode_number,
                        )
                    })
                    .map(|episode| WatchNext {
                        season: Some(episode.season_number),
                        episode: Some(episode.episode_number),
                        resuming: false,
                        remaining_minutes: None,
                    })
            })
    } else {
        Some(movie_next())
    };
    Ok(WatchDetails {
        title: redact(&details.item.title),
        description: details
            .item
            .description
            .as_deref()
            .or(item.description.as_deref())
            .map(redact),
        year: details.item.year.or(item.year),
        rating: details.item.rating.or(item.rating),
        age_rating: record.age_rating.clone(),
        genres: details.item.genres.clone(),
        runtime_minutes: extras.runtime_secs.map(minutes),
        episodes_error: (series && episodes.is_empty()).then(|| EPISODES_UNAVAILABLE.into()),
        episodes,
        cast: extras
            .cast
            .iter()
            .take(8)
            .map(|name| redact(name))
            .collect(),
        directors: extras
            .directors
            .iter()
            .take(3)
            .map(|name| redact(name))
            .collect(),
        has_logo: extras.logo_url.is_some(),
        next,
    })
}

const EPISODES_UNAVAILABLE: &str =
    "The episode list could not be loaded. Check your connection and try again.";

type SavedProgress = Vec<(Option<(u32, u32)>, lighthouse_core::WatchProgress, i64)>;

fn saved_progress(state: &AppState, item: &MediaItem) -> SavedProgress {
    let Ok(db) = crate::library::database(state) else {
        return Vec::new();
    };
    let Some(profile) = db
        .list_profiles()
        .ok()
        .and_then(|profiles| profiles.into_iter().next())
    else {
        return Vec::new();
    };
    db.list_all_playback_progress(profile.id)
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| entry.media.id == item.id)
        .map(|entry| (entry.episode, entry.progress, entry.updated_at))
        .collect()
}

#[tauri::command]
pub async fn watch_trailer(
    id: Uuid,
    state: State<'_, AppState>,
) -> Result<Option<WatchTrailer>, String> {
    let item = state.home.watch_item(id)?;
    let record = state.home.title_record(id, &item).await;
    let youtube = record.trailer.clone().map(|id| WatchTrailer {
        file: None,
        youtube: Some(id),
    });
    let Some(detail) = &record.detail else {
        return Ok(youtube);
    };
    let base = state
        .home
        .metadata()
        .and_then(|service| service.get_extension(&detail.addon_id).ok().flatten())
        .filter(|extension| extension.enabled())
        .and_then(|extension| url::Url::parse(extension.record.transport_url.as_deref()?).ok())
        .filter(|base| trust_class_for_base(base) == TrustClass::ConfirmedLocal);
    let trailers = &detail.extras().trailer_streams;
    let file = trailers.iter().find_map(|stream| {
        let gate = GatedStream::from_stream(stream, base.as_ref()).ok()?;
        let url = gate.url();
        let path = url.path().to_ascii_lowercase();
        let direct = path.ends_with(".mp4") || path.ends_with(".webm");
        (direct && gate.headers().headers().is_empty()).then(|| url.as_str().to_owned())
    });
    if file.is_some() {
        return Ok(Some(WatchTrailer {
            file,
            youtube: None,
        }));
    }
    Ok(youtube.or_else(|| {
        trailers
            .iter()
            .filter_map(|stream| stream.yt_id.clone())
            .find(|id| {
                id.len() == 11
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            })
            .map(|id| WatchTrailer {
                file: None,
                youtube: Some(id),
            })
    }))
}

fn no_source_message(report: &lighthouse_metadata::StreamResolution) -> &'static str {
    let offers_streams = |reason| {
        !matches!(
            reason,
            lighthouse_metadata::AddonOutcomeStatus::Unsupported(
                NotQueriedReason::Disabled
                    | NotQueriedReason::NoResource
                    | NotQueriedReason::NoManifest
            )
        )
    };
    if !report
        .outcomes
        .iter()
        .any(|outcome| offers_streams(outcome.status))
    {
        "No playback extension is installed. Add one in Settings, under Extensions."
    } else if report.unsupported_total() > 0 {
        "The providers returned no compatible video for this title."
    } else if report.failures().next().is_some() {
        "The playback providers did not respond. Check your connection and try again."
    } else if !report.outcomes.iter().any(|outcome| outcome.queried) {
        "Your playback extensions do not cover this title."
    } else {
        "No video was found for this title."
    }
}

/// Episode IDs most playback extensions understand. Catalog-specific IDs
/// (such as `tmdb:…`) are accepted by few of them, so a known IMDb ID is
/// used whenever the episode numbering is the same.
fn playable_id(external_id: &str, imdb: Option<&str>, episode: Option<(u32, u32)>) -> String {
    let own_numbering = ["tt", "kitsu:", "mal:", "anilist:", "anidb:"]
        .iter()
        .any(|prefix| external_id.starts_with(prefix));
    match (imdb, episode) {
        (Some(imdb), Some((season, number))) if !own_numbering => {
            format!("{imdb}:{season}:{number}")
        }
        (Some(imdb), None) if external_id.starts_with("tmdb:") => imdb.to_owned(),
        _ => external_id.to_owned(),
    }
}

/// What can be asked of providers when only the title's shared ID is known.
fn direct_request(
    item: &MediaItem,
    imdb: Option<&str>,
    episode: Option<(u32, u32)>,
) -> Option<StreamRequest> {
    let (kind, id) = match (item.kind, episode, imdb) {
        (MediaKind::Movie, None, Some(imdb)) => (MediaKind::Movie, imdb.to_owned()),
        // Anime catalogs count episodes in their own way.
        (_, Some((season, number)), Some(imdb))
            if ["tt", "tmdb:"]
                .iter()
                .any(|prefix| item.id.external_id.starts_with(prefix)) =>
        {
            (MediaKind::Episode, format!("{imdb}:{season}:{number}"))
        }
        _ => return None,
    };
    Some(StreamRequest::new(kind, id).with_library_key(item.id.clone()))
}

fn next_episode(record: &TitleRecord, current: (u32, u32)) -> Option<(u32, u32)> {
    let detail = record.detail.as_ref()?;
    let today = chrono::Utc::now().date_naive().to_string();
    detail
        .details()
        .episodes
        .iter()
        .map(|episode| (episode.season_number, episode.episode_number))
        .filter(|&(season, number)| {
            (season, number) > current
                && detail
                    .episode_play_target_at(season, number, Some(&today))
                    .is_some()
        })
        .min()
}

fn stream_plan(
    item: &MediaItem,
    record: &TitleRecord,
    episode: Option<(u32, u32)>,
) -> Result<StreamPlan, String> {
    let today = chrono::Utc::now().date_naive().to_string();
    let imdb = record.imdb_id.as_deref();
    let target = record.detail.as_ref().and_then(|detail| match episode {
        Some((season, number)) => detail.episode_play_target_at(season, number, Some(&today)),
        None => detail.play_target_at(Some(&today)),
    });
    if let Some(target) = target {
        let mut plan = target.stream_plan(Some(item.id.clone()));
        if let StreamPlan::Query(request) = &mut plan {
            request.external_id = playable_id(&request.external_id, imdb, episode);
        }
        return Ok(plan);
    }
    let listed = record
        .detail
        .as_ref()
        .is_some_and(|detail| !detail.details().episodes.is_empty());
    // An episode chosen from an earlier list (Continue Watching) while no
    // list can be had now: its number is all most providers need.
    if let Some(request) = direct_request(item, imdb, episode).filter(|_| !listed) {
        return Ok(StreamPlan::Query(request));
    }
    if record.detail.is_some() {
        Err("Choose an available movie or episode".into())
    } else if item.kind == MediaKind::Movie && episode.is_none() {
        Ok(StreamPlan::Query(
            StreamRequest::new(item.kind, &item.id.external_id).with_library_key(item.id.clone()),
        ))
    } else {
        Err(EPISODES_UNAVAILABLE.into())
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlaybackPreset {
    id: String,
    provides: Vec<String>,
    prefer_direct: bool,
}

fn source_priority<'a>(ids: impl IntoIterator<Item = &'a str>, https: bool) -> (bool, usize) {
    static PRESETS: std::sync::LazyLock<Vec<PlaybackPreset>> = std::sync::LazyLock::new(|| {
        serde_json::from_str(include_str!("../../registry/playback-presets.json"))
            .expect("valid bundled playback presets")
    });
    ids.into_iter()
        .filter_map(|id| {
            PRESETS.iter().enumerate().find(|(_, preset)| {
                preset.id == id && preset.provides.iter().any(|resource| resource == "stream")
            })
        })
        .map(|(index, preset)| (!(https && preset.prefer_direct), index))
        .min()
        .unwrap_or((true, usize::MAX))
}

/// Everything in a report that can be played, best first.
async fn playable(
    state: &AppState,
    report: &lighthouse_metadata::StreamResolution,
    request: &StreamRequest,
    item: &MediaItem,
    episode: Option<(u32, u32)>,
) -> Vec<Found> {
    let subtitles = subtitle_request(request.kind, &request.external_id, item);
    let mut direct: Vec<_> = report.streams.iter().collect();
    direct.sort_by_key(|stream| {
        source_priority(
            std::iter::once(stream.addon_id.as_str())
                .chain(stream.also_from.iter().map(String::as_str)),
            stream.url.scheme() == "https",
        )
    });
    let mut found: Vec<Found> = direct
        .into_iter()
        .filter_map(|stream| {
            let gate = GatedStream::from_stream(
                &stream.to_addon_stream(),
                report.confirmed_local_base_for(&stream.addon_id),
            )
            .ok()?;
            Some(Found {
                source: VideoSource::Direct(gate),
                title: lighthouse_addon::redact_text(&stream.addon_name),
                quality: stream.resolution,
                subtitles: subtitles.clone().map(|request| request.for_stream(stream)),
            })
        })
        .take(MAX_SOURCES)
        .collect();
    if found.len() == MAX_SOURCES || report.torrents.is_empty() {
        return found;
    }
    if let Some(host) = torrent_host(state).await {
        let room = MAX_SOURCES - found.len();
        let mut peers: Vec<_> = report.torrents.iter().collect();
        peers.sort_by_key(|source| source_priority([source.addon_id.as_str()], false));
        found.extend(peers.into_iter().take(room).map(|source| Found {
            source: VideoSource::Torrent(host.clone(), source.clone(), episode),
            title: "Video".into(),
            quality: source.resolution,
            subtitles: subtitles.clone().map(|request| request.for_torrent(source)),
        }));
    }
    found
}

#[tauri::command]
pub async fn watch_sources(
    id: Uuid,
    season: Option<u32>,
    episode: Option<u32>,
    // Only ask the providers, so that their answers are saved when Play is
    // pressed. Contacts no video host, and asks no peer for the title.
    prepare: Option<bool>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Vec<WatchSource>, String> {
    let prepare = prepare == Some(true);
    if season.is_some() != episode.is_some() {
        return Err("Select a complete episode".into());
    }
    let episode = season.zip(episode);
    let item = state.home.watch_item(id)?;
    if state.home.is_upcoming(id) {
        return Err("This title has not been released yet.".into());
    }
    let mut found = Vec::new();
    let mut next = Some(None);
    let mut unfinished = None;
    if state.home.is_sample() {
        let file = commands::find_sample_video().ok_or("The local sample clip is missing")?;
        let gate = GatedStream::from_local_file(std::path::Path::new(&file))
            .map_err(|error| error.to_string())?;
        found.push(Found {
            source: VideoSource::Direct(gate),
            title: "Local sample".to_owned(),
            quality: None,
            subtitles: None,
        });
    } else {
        let metadata = state
            .home
            .metadata()
            .ok_or("Source discovery is unavailable")?;
        // Runs on by itself, so that the details are there next time.
        let mut lookup = {
            let (app, item) = (app.clone(), item.clone());
            tauri::async_runtime::spawn(async move {
                let state = app.state::<AppState>();
                state.home.title_record(id, &item).await
            })
        };
        const UNKNOWN: &str = "Details are unavailable";
        let direct = direct_request(&item, state.home.known_imdb_id(&item).as_deref(), episode);
        let mut record = match &direct {
            Some(_) => tokio::time::timeout(DETAILS_PATIENCE, &mut lookup)
                .await
                .ok()
                .transpose()
                .map_err(|_| UNKNOWN)?,
            None => Some((&mut lookup).await.map_err(|_| UNKNOWN)?),
        };
        let mut plan = match (&record, direct) {
            (Some(record), _) => stream_plan(&item, record, episode)?,
            (None, Some(request)) => StreamPlan::Query(request),
            (None, None) => return Err(UNKNOWN.into()),
        };
        let mut problem = None;
        loop {
            match &plan {
                StreamPlan::Query(request) if prepare => {
                    let report = metadata
                        .streams(request)
                        .await
                        .map_err(|_| "Could not find sources")?;
                    if !report.torrents.is_empty() {
                        if let Some(host) = torrent_host(&state).await {
                            let _ = host.session().await;
                        }
                    }
                    return Ok(Vec::new());
                }
                StreamPlan::Exclusive { .. } if prepare => return Ok(Vec::new()),
                StreamPlan::Query(request) => {
                    let report = metadata
                        .streams_first(request)
                        .await
                        .map_err(|_| "Could not find sources")?;
                    found = playable(&state, &report, request, &item, episode).await;
                    unfinished = report.is_partial().then(|| request.clone());
                    if found.is_empty() {
                        problem = Some(no_source_message(&report));
                    }
                }
                StreamPlan::Exclusive { video_id, streams } => {
                    let detail = record
                        .as_ref()
                        .and_then(|record| record.detail.as_ref())
                        .ok_or("Source details are unavailable")?;
                    found = embedded(&state, detail, video_id, streams, &item, episode).await?;
                }
                StreamPlan::Unavailable { .. } => return Err("This title is unavailable".into()),
            }
            if !found.is_empty() || record.is_some() {
                break;
            }
            // Nothing under the shared ID. The full details may know better.
            let late = (&mut lookup).await.map_err(|_| UNKNOWN)?;
            let better = stream_plan(&item, &late, episode);
            record = Some(late);
            match better {
                Ok(better) if better != plan => plan = better,
                _ => break,
            }
        }
        if let Some(problem) = problem.filter(|_| found.is_empty()) {
            return Err(problem.into());
        }
        if let Some(current) = episode {
            next = record.map(|record| next_episode(&record, current));
        }
    }

    if found.is_empty() {
        return Err("No compatible video is available for this title.".into());
    }
    if let Some(shared) = found
        .iter()
        .find_map(|found| found.subtitles.as_ref())
        .filter(|request| !request.external_id.starts_with("tt"))
        .and_then(|request| state.home.metadata()?.shared_video_id(&request.external_id))
    {
        for request in found
            .iter_mut()
            .filter_map(|found| found.subtitles.as_mut())
        {
            request.shared_id = Some(shared.clone());
        }
    }
    let mut choices = state
        .watch
        .0
        .lock()
        .map_err(|_| "Sources are unavailable")?;
    Ok(found
        .into_iter()
        .map(|found| {
            let choice_id = Uuid::new_v4();
            let Found {
                source,
                title,
                quality,
                subtitles,
            } = found;
            choices.push_back((
                choice_id,
                PlaybackChoice {
                    candidate: PlaybackCandidate {
                        source,
                        quality,
                        subtitles,
                    },
                    media: item.clone(),
                    episode,
                    card: id,
                    next_episode: next,
                    unfinished: unfinished.clone(),
                },
            ));
            if choices.len() > MAX_RETAINED_CHOICES {
                choices.pop_front();
            }
            WatchSource {
                id: choice_id.to_string(),
                title,
                quality: quality.map(|height| format!("{height}p")),
            }
        })
        .collect())
}

/// Streams that came with the title's own details.
async fn embedded(
    state: &AppState,
    detail: &lighthouse_metadata::DetailedDetailResult,
    video_id: &str,
    streams: &[lighthouse_addon::Stream],
    item: &MediaItem,
    episode: Option<(u32, u32)>,
) -> Result<Vec<Found>, String> {
    let extension = state
        .home
        .metadata()
        .and_then(|metadata| metadata.get_extension(&detail.addon_id).ok()?)
        .filter(|extension| extension.enabled())
        .ok_or("Source extension is unavailable")?;
    let base = extension
        .record
        .transport_url
        .as_deref()
        .and_then(|raw| url::Url::parse(raw).ok())
        .filter(|url| trust_class_for_base(url) == TrustClass::ConfirmedLocal);
    let kind = if episode.is_some() {
        MediaKind::Episode
    } else {
        item.kind
    };
    let subtitles = subtitle_request(kind, video_id, item);
    let mut found = Vec::new();
    for stream in streams.iter().take(MAX_SOURCES) {
        let (source, quality) = if let Ok(gate) = GatedStream::from_stream(stream, base.as_ref()) {
            (VideoSource::Direct(gate), None)
        } else if let Some((source, host)) =
            TorrentSource::from_stream(stream, &detail.addon_id).zip(torrent_host(state).await)
        {
            let quality = source.resolution;
            (VideoSource::Torrent(host.clone(), source, episode), quality)
        } else {
            continue;
        };
        found.push(Found {
            source,
            title: "Video".into(),
            quality,
            subtitles: subtitles.clone(),
        });
    }
    Ok(found)
}

/// While the first source opens, find out which of the others answer. The
/// player moves on to one of those when the first takes too long.
async fn check_others(app: AppHandle, play: Uuid) {
    let state = app.state::<AppState>();
    let waiting = |state: &AppState| {
        state
            .player
            .lock()
            .map(|player| player.waiting_sources(play))
            .unwrap_or_default()
    };
    // Peers take seconds to find, so torrents are asked at once.
    let torrents = |sources: Vec<(usize, VideoSource)>| {
        let mut host = None;
        let mut wanted = Vec::new();
        for (_, source) in sources {
            if let VideoSource::Torrent(from, source, _) = source {
                host = Some(from);
                wanted.push(source);
            }
        }
        wanted.truncate(3);
        if let Some(host) = host {
            host.look_up(wanted);
        }
    };
    let first = waiting(&state);
    if !first
        .iter()
        .any(|(_, source)| matches!(source, VideoSource::Direct(_)))
    {
        torrents(first);
        return;
    }
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    let others = waiting(&state);
    let mut checks = tokio::task::JoinSet::new();
    for (index, source) in others.iter().take(4) {
        if let VideoSource::Direct(gate) = source {
            let (index, gate) = (*index, gate.clone());
            checks.spawn(async move { (index, answers(&gate).await) });
        }
    }
    torrents(others);
    while let Some(result) = checks.join_next().await {
        if let (Ok((index, true)), Ok(mut player)) = (result, state.player.lock()) {
            player.note_answering(play, index);
        }
    }
}

/// Whether a video address delivers something that is not a web page.
async fn answers(gate: &GatedStream) -> bool {
    let url = gate.url().clone();
    let class = trust_class_for_base(&url);
    let Ok(client) = lighthouse_addon::egress::build_client_for_base(&url, class) else {
        return false;
    };
    let Ok(mut request) = client.get(url) else {
        return false;
    };
    for (name, value) in gate.headers().headers() {
        request = request.header(name, value);
    }
    let answer = request
        .header("range", "bytes=0-1023")
        .timeout(Duration::from_secs(6))
        .send()
        .await;
    answer.is_ok_and(|answer| {
        answer.status().is_success()
            && !answer
                .headers()
                .get("content-type")
                .and_then(|kind| kind.to_str().ok())
                .is_some_and(|kind| kind.starts_with("text/html"))
    })
}

/// Whatever was not known when playback started.
async fn complete_choice(app: AppHandle, play: Uuid, choice: PlaybackChoice, autoplay: bool) {
    let state = app.state::<AppState>();
    let sources = async {
        let request = choice.unfinished.as_ref()?;
        let report = state.home.metadata()?.streams(request).await.ok()?;
        let late = playable(&state, &report, request, &choice.media, choice.episode).await;
        let late = late
            .into_iter()
            .map(|found| PlaybackCandidate {
                source: found.source,
                quality: found.quality,
                subtitles: found.subtitles,
            })
            .collect();
        state.player.lock().ok()?.add_candidates(play, late);
        Some(())
    };
    let next = async {
        let current = choice.episode.filter(|_| choice.next_episode.is_none())?;
        let record = state.home.title_record(choice.card, &choice.media).await;
        let next = next_episode(&record, current);
        state.player.lock().ok()?.set_next(play, next, autoplay);
        Some(())
    };
    tokio::join!(sources, next);
}

pub(crate) async fn prepare_next(app: AppHandle, card: Uuid, (season, number): (u32, u32)) {
    let state = app.state();
    let _ = watch_sources(
        card,
        Some(season),
        Some(number),
        Some(true),
        app.clone(),
        state,
    )
    .await;
}

async fn torrent_host(state: &AppState) -> Option<&std::sync::Arc<crate::torrent::TorrentHost>> {
    let directory = state.data_dir.as_ref()?.join("torrent-cache");
    state
        .torrents
        .get_or_try_init(|| crate::torrent::TorrentHost::start(directory))
        .await
        .ok()
}

fn subtitle_request(
    kind: MediaKind,
    external_id: &str,
    item: &MediaItem,
) -> Option<SubtitleRequest> {
    matches!(kind, MediaKind::Movie | MediaKind::Episode)
        .then(|| SubtitleRequest::new(kind, external_id).with_library_key(item.id.clone()))
}

#[tauri::command]
pub fn watch_play(
    ids: Vec<Uuid>,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<f64, String> {
    play_choices(&ids, &state, &app, None)
}

fn original_language(state: &AppState, media: &MediaItem) -> Option<&'static str> {
    if crate::home::is_anime(media, None) {
        return Some("ja");
    }
    // A film can be known under its catalog's ID and its public one.
    std::iter::once(media.id.external_id.clone())
        .chain(state.home.known_imdb_id(media))
        .find_map(|id| lighthouse_metadata::known::known(&id)?.language)
}

fn play_choices(
    ids: &[Uuid],
    state: &AppState,
    app: &AppHandle,
    previous_session: Option<Uuid>,
) -> Result<f64, String> {
    let (choice, candidates) = {
        let choices = state
            .watch
            .0
            .lock()
            .map_err(|_| "Sources are unavailable")?;
        let mut selected = ids
            .iter()
            .take(MAX_SOURCES)
            .filter_map(|id| choices.iter().find(|(key, _)| key == id))
            .map(|(_, choice)| choice);
        let first = selected.next().ok_or("Find sources for this title again")?;
        let mut candidates = vec![first.candidate.clone()];
        for choice in
            selected.filter(|choice| choice.card == first.card && choice.episode == first.episode)
        {
            if !candidates
                .iter()
                .any(|candidate| candidate.source.same_video(&choice.candidate.source))
            {
                candidates.push(choice.candidate.clone());
            }
        }
        (first.clone(), candidates)
    };
    let mut player = state.player.lock().map_err(|_| "Playback is unavailable")?;
    if previous_session.is_some_and(|session| !player.awaiting_next_episode(session)) {
        return Ok(0.0);
    }
    if !player.is_mpv_available() {
        return Err(player
            .unavailable_reason()
            .unwrap_or("The playback engine is unavailable")
            .to_owned());
    }
    if player.is_active() {
        player.stop()?;
    }
    crate::settings::remember_volume(state, &mut player);
    let database = state
        .db
        .as_ref()
        .ok_or("Playback progress needs a local database")?;
    let (profile, resume, preferences) = {
        let db = database
            .lock()
            .map_err(|_| "The local database is unavailable")?;
        let profile = match db
            .list_profiles()
            .map_err(|_| "Could not read profiles")?
            .into_iter()
            .next()
        {
            Some(profile) => profile,
            None => {
                let profile = Profile::new("Local");
                db.create_profile(&profile, now_secs())
                    .map_err(|_| "Could not create a profile")?;
                profile
            }
        };
        db.upsert_media_item(&choice.media, now_secs())
            .map_err(|_| "Could not save the title")?;
        let resume = db
            .get_playback_progress(profile.id, &choice.media.id, choice.episode)
            .map_err(|_| "Could not read playback progress")?
            .and_then(|record| record.progress.resume_position_secs())
            .unwrap_or(0.0);
        let preferences = crate::settings::playback_preferences(&db)?;
        (
            profile.id,
            if preferences.playback.resume_where_left_off {
                resume
            } else {
                0.0
            },
            preferences,
        )
    };
    let target = Some(ProgressTarget {
        db: database.clone(),
        profile,
        media: choice.media.id.clone(),
        episode: choice.episode,
    });
    player.prepare_preferences(&preferences, original_language(state, &choice.media));
    // Subtitles are looked up while the video opens, not after.
    if let Some((service, request)) = state
        .home
        .metadata()
        .cloned()
        .zip(candidates.first().and_then(|first| first.subtitles.clone()))
    {
        tauri::async_runtime::spawn(async move {
            crate::subtitles::search(&service, &request).await;
        });
    }
    player.play_candidates(candidates, choice.media.title.clone(), resume, target)?;
    player.set_now_playing(NowPlaying {
        card: choice.card,
        episode: choice.episode,
        next: choice.next_episode.flatten(),
    });
    let autoplay = preferences.playback.autoplay_next_episode;
    if autoplay {
        player.queue_next_episode(choice.card, choice.next_episode.flatten());
    }
    commands::show_player(app, &mut player)?;
    let play = player.play_id();
    tauri::async_runtime::spawn(check_others(app.clone(), play));
    if choice.unfinished.is_some() || (choice.episode.is_some() && choice.next_episode.is_none()) {
        tauri::async_runtime::spawn(complete_choice(app.clone(), play, choice, autoplay));
    }
    Ok(resume)
}

pub(crate) async fn autoplay(app: AppHandle, session: Uuid, card: Uuid, episode: (u32, u32)) {
    let sources = watch_sources(
        card,
        Some(episode.0),
        Some(episode.1),
        None,
        app.clone(),
        app.state(),
    )
    .await;
    let main = app.clone();
    // Playback starts on the main thread, like every player command: starting
    // it elsewhere would hold the player while waiting for the window, as the
    // window's own thread waits for the player.
    let _ = main.run_on_main_thread(move || {
        let state = app.state::<AppState>();
        let result = sources.and_then(|sources| {
            let ids = sources
                .iter()
                .filter_map(|source| Uuid::parse_str(&source.id).ok())
                .collect::<Vec<_>>();
            play_choices(&ids, &state, &app, Some(session))
        });
        if let Err(error) = result {
            let waiting = state.player.lock().is_ok_and(|mut player| {
                player.next_episode_failed();
                player.awaiting_next_episode(session)
            });
            if waiting {
                let _ = app.emit("watch-autoplay-error", error);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{playable_id, source_priority};

    #[test]
    fn curated_https_sources_lead_and_other_providers_keep_their_order() {
        let torrentio = source_priority(["com.stremio.torrentio.addon"], false);
        let comet = source_priority(["comet.elfhosted.com"], true);
        assert!(torrentio < comet);
        for id in [
            "org.example.archivemoviesearch",
            "community.stremiojellyfin",
            "com.elfhosted.stremthru.store",
        ] {
            assert!(source_priority([id], true) < torrentio);
            assert!(source_priority([id], false) > torrentio);
        }
        assert!(source_priority(["org.stremio.opensubtitlesv3"], true) > comet);
    }

    #[test]
    fn episodes_use_the_shared_id_only_when_numbering_matches() {
        let imdb = Some("tt0944947");
        assert_eq!(
            playable_id("tmdb:1399:2:3", imdb, Some((2, 3))),
            "tt0944947:2:3"
        );
        assert_eq!(playable_id("kitsu:12:3", imdb, Some((1, 3))), "kitsu:12:3");
        assert_eq!(
            playable_id("tt0944947:2:3", None, Some((2, 3))),
            "tt0944947:2:3"
        );
        assert_eq!(
            playable_id("tmdb:603", Some("tt0133093"), None),
            "tt0133093"
        );
        assert_eq!(
            playable_id("tmdb:1399:2:3", None, Some((2, 3))),
            "tmdb:1399:2:3"
        );
    }
}

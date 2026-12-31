use std::collections::{BTreeSet, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lighthouse_core::{MediaId, Preferences, WatchProgress};
use lighthouse_db::Database;
use lighthouse_metadata::{SubtitleRequest, TorrentSource};
use lighthouse_player::{
    EngineError, EngineEvent, GatedStream, MpvEngine, ThreadedEngine, TrackKind,
};
use uuid::Uuid;

use crate::types::{PlaybackPhase, PlaybackTrack, PlayerStatusSnapshot};

#[derive(Clone)]
pub(crate) struct PlaybackCandidate {
    pub source: VideoSource,
    pub quality: Option<u16>,
    pub subtitles: Option<SubtitleRequest>,
}

#[derive(Clone)]
pub(crate) enum VideoSource {
    Direct(GatedStream),
    Torrent(
        Arc<crate::torrent::TorrentHost>,
        TorrentSource,
        Option<(u32, u32)>,
    ),
}

impl VideoSource {
    pub fn same_video(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Direct(left), Self::Direct(right)) => left == right,
            (Self::Torrent(_, left, _), Self::Torrent(_, right, _)) => {
                left.info_hash == right.info_hash && left.file_index == right.file_index
            }
            _ => false,
        }
    }
}

const SOURCE_TIMEOUT: Duration = Duration::from_secs(12);
const TORRENT_TIMEOUT: Duration = Duration::from_secs(28);
/// How long a source may keep the viewer waiting once another one has shown
/// that it answers.
const SOURCE_PATIENCE: Duration = Duration::from_millis(3_500);
/// A swarm that has answered still has to deliver the first pieces.
const SWARM_PATIENCE: Duration = Duration::from_secs(9);
/// Sources found earlier than this could expire before they are used.
const NEXT_PREPARED_SECS: f64 = 90.0;
/// Used until the viewer chooses a language.
const DEFAULT_LANGUAGE: &str = "en";
/// Saved audio setting that keeps whatever the video marks as its own.
const ORIGINAL_AUDIO: &str = "und";
/// Sources tried without a sign of life from any of them.
const MAX_ATTEMPTS: usize = 3;
/// Sources tried in all, when others keep answering.
const MAX_PROMISING_ATTEMPTS: usize = 6;

pub struct ProgressTarget {
    pub db: Arc<Mutex<Database>>,
    pub profile: Uuid,
    pub media: MediaId,
    pub episode: Option<(u32, u32)>,
}

/// Owns the playback engine and its UI-facing state.
pub struct PlayerHost {
    engine: Option<ThreadedEngine>,
    mpv_available: bool,
    unavailable_reason: Option<String>,
    phase: PlaybackPhase,
    position_secs: f64,
    duration_secs: f64,
    volume: f64,
    speed: f64,
    subtitle_delay: f64,
    audio_delay: f64,
    muted: bool,
    error_message: Option<String>,
    active_title: Option<String>,
    tracks: Vec<PlaybackTrack>,
    progress_target: Option<ProgressTarget>,
    last_checkpoint: Option<(Instant, WatchProgress)>,
    loaded_at: Instant,
    progress_changed: bool,
    track_preferences: Option<lighthouse_player::TrackPreferences>,
    original_audio: Option<String>,
    candidates: Vec<PlaybackCandidate>,
    active_candidate: Option<usize>,
    alternates: VecDeque<usize>,
    attempts: usize,
    /// Direct sources that answered a short check. Torrents know this
    /// about themselves.
    answering: HashSet<usize>,
    /// One press of Play, however many sources it takes.
    play_id: Uuid,
    failed_candidates: HashSet<usize>,
    load_paused: bool,
    torrent: Option<crate::torrent::TorrentLease>,
    stall_started: Option<Instant>,
    apply_track_preferences: bool,
    requested_subtitle_language: Option<String>,
    manual_subtitle: bool,
    subtitle_request: Option<SubtitleRequest>,
    session_id: Uuid,
    next_episode: Option<(Uuid, (u32, u32))>,
    next_prepared: bool,
    now_playing: Option<NowPlaying>,
    starting_next: bool,
    volume_changed: bool,
}

/// Which title the interface is showing controls for.
#[derive(Clone, Copy)]
pub struct NowPlaying {
    pub card: Uuid,
    pub episode: Option<(u32, u32)>,
    pub next: Option<(u32, u32)>,
}

/// Describe a track for people: language and purpose first, codec apart.
fn viewer_track(track: &lighthouse_player::TrackInfo) -> Option<PlaybackTrack> {
    let kind = match track.kind {
        TrackKind::Audio => "audio",
        TrackKind::Subtitle => "subtitle",
        TrackKind::Video => return None,
    };
    let mut detail = Vec::new();
    if !track.codec.is_empty() {
        detail.push(lighthouse_player::codec_label(&track.codec));
    }
    if let Some(channels) = track.channels.filter(|count| *count > 0 && kind == "audio") {
        detail.push(match channels {
            1 => "Mono".into(),
            2 => "Stereo".into(),
            6 => "5.1".into(),
            8 => "7.1".into(),
            other => format!("{other} channels"),
        });
    }
    Some(PlaybackTrack {
        id: i32::try_from(track.id).ok()?,
        kind: kind.into(),
        language: track
            .lang
            .as_deref()
            .map(lighthouse_player::normalize_lang)
            .filter(|tag| !tag.is_empty() && tag != "und"),
        title: track
            .title
            .as_deref()
            .map(lighthouse_addon::redact_text)
            .filter(|title| title.chars().any(char::is_alphanumeric)),
        detail: detail.join(" · "),
        forced: track.is_forced_like(),
        hearing_impaired: track.is_sdh_like(),
        external: track.external,
        selected: track.selected,
    })
}

impl Default for PlayerHost {
    fn default() -> Self {
        Self::new()
    }
}

impl PlayerHost {
    pub fn new() -> Self {
        Self {
            engine: None,
            mpv_available: false,
            unavailable_reason: None,
            phase: PlaybackPhase::Idle,
            position_secs: 0.0,
            duration_secs: 0.0,
            volume: 85.0,
            speed: 1.0,
            subtitle_delay: 0.0,
            audio_delay: 0.0,
            muted: false,
            error_message: None,
            active_title: None,
            tracks: Vec::new(),
            progress_target: None,
            last_checkpoint: None,
            loaded_at: Instant::now(),
            progress_changed: false,
            track_preferences: None,
            original_audio: None,
            candidates: Vec::new(),
            active_candidate: None,
            alternates: VecDeque::new(),
            attempts: 0,
            answering: HashSet::new(),
            play_id: Uuid::nil(),
            failed_candidates: HashSet::new(),
            load_paused: false,
            torrent: None,
            stall_started: None,
            apply_track_preferences: false,
            requested_subtitle_language: None,
            manual_subtitle: false,
            subtitle_request: None,
            session_id: Uuid::nil(),
            next_episode: None,
            next_prepared: false,
            now_playing: None,
            starting_next: false,
            volume_changed: false,
        }
    }

    pub fn mark_unavailable(&mut self, reason: String) {
        self.mpv_available = false;
        self.unavailable_reason = Some(reason.clone());
        self.phase = PlaybackPhase::Error;
        self.error_message = Some(reason);
    }

    pub fn spawn_engine(&mut self, wid: Option<i64>) {
        let (engine, unavailable_cause) = ThreadedEngine::spawn_default(wid);
        self.mpv_available = unavailable_cause.is_none();
        self.unavailable_reason = unavailable_cause.map(|cause| cause.user_message().to_owned());
        self.engine = Some(engine);
        if !self.mpv_available {
            self.phase = PlaybackPhase::Error;
            self.error_message = self.unavailable_reason.clone().or_else(|| {
                Some("libmpv-2.dll is missing. Place libmpv-2.dll beside the executable to enable playback.".to_owned())
            });
        }
    }

    pub fn is_mpv_available(&self) -> bool {
        self.mpv_available
    }

    pub fn unavailable_reason(&self) -> Option<&str> {
        self.unavailable_reason.as_deref()
    }

    pub fn is_active(&self) -> bool {
        self.phase.is_active()
    }

    pub fn play_local(&mut self, path: PathBuf) -> Result<(), String> {
        if !self.mpv_available {
            return Err(self
                .unavailable_reason
                .clone()
                .unwrap_or_else(|| "libmpv-2.dll is not available".to_owned()));
        }
        let gated = GatedStream::from_local_file(&path).map_err(|err| err.to_string())?;
        let title = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("Local Video")
            .to_owned();

        self.play(gated, title, 0.0, None)
    }

    fn play(
        &mut self,
        gate: GatedStream,
        title: String,
        resume: f64,
        target: Option<ProgressTarget>,
    ) -> Result<(), String> {
        self.play_candidates(
            vec![PlaybackCandidate {
                source: VideoSource::Direct(gate),
                quality: None,
                subtitles: None,
            }],
            title,
            resume,
            target,
        )
    }

    pub(crate) fn play_candidates(
        &mut self,
        candidates: Vec<PlaybackCandidate>,
        title: String,
        resume: f64,
        target: Option<ProgressTarget>,
    ) -> Result<(), String> {
        self.checkpoint(true);
        self.candidates = candidates;
        self.active_candidate = None;
        self.failed_candidates.clear();
        self.load_paused = false;
        self.alternates = (0..self.candidates.len()).collect();
        self.attempts = 0;
        self.answering.clear();
        self.play_id = Uuid::new_v4();
        self.next_prepared = false;
        self.active_title = Some(title);
        self.position_secs = resume;
        self.duration_secs = 0.0;
        self.progress_target = target;
        self.last_checkpoint = None;
        self.subtitle_delay = 0.0;
        self.audio_delay = 0.0;
        self.next_episode = None;
        self.now_playing = None;
        self.starting_next = false;
        if self.try_next_source() {
            Ok(())
        } else {
            Err("The available videos could not be opened.".into())
        }
    }

    fn try_next_source(&mut self) -> bool {
        self.torrent = None;
        if self.active_candidate.is_some() {
            if let Some(engine) = &mut self.engine {
                let _ = engine.stop();
                engine.discard_pending_events();
            }
        }
        while let Some(index) = self.next_alternate() {
            self.attempts += 1;
            let candidate = self.candidates[index].clone();
            match self.load_candidate(index, candidate) {
                Ok(()) => return true,
                Err(error) => {
                    self.failed_candidates.insert(index);
                    tracing::warn!(%error, "video source could not be opened");
                }
            }
        }
        self.phase = PlaybackPhase::Error;
        self.error_message = Some(
            "The available videos could not be played. Return to the title and try again.".into(),
        );
        false
    }

    /// The best source that is known to answer, else simply the next one.
    fn next_alternate(&mut self) -> Option<usize> {
        let ready = self
            .alternates
            .iter()
            .position(|index| self.answers(*index));
        let most = if ready.is_some() {
            MAX_PROMISING_ATTEMPTS
        } else {
            MAX_ATTEMPTS
        };
        if self.attempts >= most {
            return None;
        }
        self.alternates.remove(ready.unwrap_or(0))
    }

    fn answers(&self, index: usize) -> bool {
        self.answering.contains(&index)
            || matches!(
                self.candidates.get(index).map(|candidate| &candidate.source),
                Some(VideoSource::Torrent(host, source, _)) if host.is_reachable(source)
            )
    }

    /// How long the source being opened may still take.
    fn open_timeout(&self) -> Duration {
        let torrent = self.torrent.is_some();
        let most = if torrent {
            TORRENT_TIMEOUT
        } else {
            SOURCE_TIMEOUT
        };
        if self.attempts >= MAX_PROMISING_ATTEMPTS
            || !self.alternates.iter().any(|index| self.answers(*index))
        {
            return most;
        }
        let described = torrent
            && self
                .active_candidate
                .is_some_and(|index| self.answers(index));
        if described {
            SWARM_PATIENCE
        } else {
            SOURCE_PATIENCE
        }
    }

    pub(crate) fn play_id(&self) -> Uuid {
        self.play_id
    }

    /// The next sources in line while the first one is still opening.
    pub(crate) fn waiting_sources(&self, play: Uuid) -> Vec<(usize, VideoSource)> {
        if self.play_id != play || self.phase != PlaybackPhase::Loading {
            return Vec::new();
        }
        self.alternates
            .iter()
            .filter_map(|index| Some((*index, self.candidates.get(*index)?.source.clone())))
            .collect()
    }

    pub(crate) fn note_answering(&mut self, play: Uuid, index: usize) {
        if self.play_id == play {
            self.answering.insert(index);
        }
    }

    /// Sources from providers that answered after playback was started. They
    /// add qualities to choose from, and are there if the first ones fail.
    pub(crate) fn add_candidates(&mut self, play: Uuid, late: Vec<PlaybackCandidate>) {
        if self.play_id != play {
            return;
        }
        for candidate in late {
            if self
                .candidates
                .iter()
                .any(|known| known.source.same_video(&candidate.source))
            {
                continue;
            }
            self.alternates.push_back(self.candidates.len());
            self.candidates.push(candidate);
        }
    }

    /// The episode after this one, found out after playback was started.
    pub(crate) fn set_next(&mut self, play: Uuid, next: Option<(u32, u32)>, autoplay: bool) {
        if self.play_id != play {
            return;
        }
        if let Some(now) = &mut self.now_playing {
            now.next = next;
            let card = now.card;
            if autoplay {
                self.queue_next_episode(card, next);
            }
        }
    }

    /// Once, shortly before the end: the episode that will follow.
    pub(crate) fn take_next_preparation(&mut self) -> Option<(Uuid, (u32, u32))> {
        let near = self.phase == PlaybackPhase::Playing
            && self.duration_secs > 0.0
            && self.duration_secs - self.position_secs < NEXT_PREPARED_SECS;
        if !near || self.next_prepared {
            return None;
        }
        let next = self.next_episode?;
        self.next_prepared = true;
        Some(next)
    }

    pub(crate) fn switch_quality(&mut self, quality: u16) -> Result<(), String> {
        if !matches!(self.phase, PlaybackPhase::Playing | PlaybackPhase::Paused) {
            return Err("Wait until playback starts to switch quality.".into());
        }
        let current = self
            .active_candidate
            .ok_or("Video quality is unavailable.")?;
        if self.candidates[current].quality == Some(quality) {
            return Ok(());
        }
        let mut alternatives = self
            .candidates
            .iter()
            .enumerate()
            .filter(|(index, item)| {
                item.quality == Some(quality) && !self.failed_candidates.contains(index)
            })
            .map(|(index, _)| index)
            .take(MAX_ATTEMPTS - 1)
            .collect::<VecDeque<_>>();
        if alternatives.is_empty() {
            return Err("This video quality is unavailable.".into());
        }
        alternatives.push_back(current);
        self.alternates = alternatives;
        self.attempts = 0;
        self.load_paused = self.phase == PlaybackPhase::Paused;
        self.checkpoint(true);
        self.try_next_source()
            .then_some(())
            .ok_or_else(|| "Could not switch video quality.".into())
    }

    fn load_candidate(&mut self, index: usize, candidate: PlaybackCandidate) -> Result<(), String> {
        let engine = self
            .engine
            .as_mut()
            .ok_or("Playback engine is unavailable")?;
        let (gate, torrent) = match candidate.source {
            VideoSource::Direct(gate) => (gate, None),
            VideoSource::Torrent(host, source, episode) => {
                let (gate, lease) = host.activate(source, episode)?;
                (gate, Some(lease))
            }
        };
        engine
            .load(&gate, self.position_secs)
            .map_err(|err| format_engine_error(&err))?;
        self.torrent = torrent;
        self.active_candidate = Some(index);
        self.error_message = None;
        self.duration_secs = 0.0;
        self.phase = PlaybackPhase::Loading;
        self.tracks.clear();
        self.session_id = Uuid::new_v4();
        self.subtitle_request = candidate.subtitles;
        self.loaded_at = Instant::now();
        self.stall_started = None;
        self.apply_track_preferences = self.track_preferences.is_some();
        self.requested_subtitle_language = None;
        self.manual_subtitle = false;

        if self.load_paused {
            let _ = engine.pause();
        } else {
            let _ = engine.resume();
        }
        let _ = engine.set_volume(self.volume);
        let _ = engine.set_muted(self.muted);
        let _ = engine.set_speed(self.speed);
        let _ = engine.set_audio_delay(self.audio_delay);
        let _ = engine.set_sub_delay(self.subtitle_delay);
        Ok(())
    }

    /// `original` is the language the title was made in, when it is known.
    pub fn prepare_preferences(&mut self, preferences: &Preferences, original: Option<&str>) {
        self.original_audio = original.map(str::to_owned);
        self.volume = f64::from(preferences.playback.volume_percent());
        self.muted = preferences.playback.muted;
        self.speed = preferences.playback.speed_multiplier();
        use lighthouse_player::SubtitlePreference as TrackSubtitle;
        self.track_preferences = Some(lighthouse_player::TrackPreferences {
            audio_language: match &preferences.languages.audio {
                // Without a known original language the video's own first
                // choice plays, which is the original in most releases.
                Some(tag) if tag.as_str() != ORIGINAL_AUDIO => Some(tag.as_str().to_owned()),
                _ => original.map(str::to_owned),
            },
            subtitle: match &preferences.languages.subtitles {
                lighthouse_core::SubtitlePreference::Automatic => {
                    TrackSubtitle::Language(DEFAULT_LANGUAGE.into())
                }
                lighthouse_core::SubtitlePreference::Off => TrackSubtitle::Off,
                lighthouse_core::SubtitlePreference::Preferred(tag) => {
                    TrackSubtitle::Language(tag.as_str().into())
                }
            },
            forced_subtitles: preferences.languages.prefer_forced_subtitles,
            prefer_sdh: preferences.languages.prefer_sdh_subtitles,
        });
    }

    pub fn toggle_pause(&mut self) -> Result<(), String> {
        let engine = self
            .engine
            .as_mut()
            .ok_or_else(|| "Player engine is not initialized".to_owned())?;
        match self.phase {
            PlaybackPhase::Playing => {
                engine.pause().map_err(|err| format_engine_error(&err))?;
                self.phase = PlaybackPhase::Paused;
            }
            PlaybackPhase::Paused => {
                engine.resume().map_err(|err| format_engine_error(&err))?;
                self.phase = PlaybackPhase::Playing;
            }
            _ => {}
        }
        Ok(())
    }

    pub fn seek(&mut self, position_secs: f64) -> Result<(), String> {
        let engine = self
            .engine
            .as_mut()
            .ok_or_else(|| "Player engine is not initialized".to_owned())?;
        let clamped = if self.duration_secs > 0.0 {
            position_secs.clamp(0.0, self.duration_secs)
        } else {
            position_secs.max(0.0)
        };
        engine
            .seek_to(clamped)
            .map_err(|err| format_engine_error(&err))?;
        self.position_secs = clamped;
        Ok(())
    }

    pub fn set_volume(&mut self, volume: f64) -> Result<(), String> {
        let clamped = volume.clamp(0.0, 100.0);
        let engine = self
            .engine
            .as_mut()
            .ok_or_else(|| "Player engine is not initialized".to_owned())?;
        engine
            .set_volume(clamped)
            .map_err(|err| format_engine_error(&err))?;
        self.volume = clamped;
        self.volume_changed = true;
        if clamped > 0.0 && self.muted {
            let _ = engine.set_muted(false);
            self.muted = false;
        }
        Ok(())
    }

    pub fn set_speed(&mut self, speed: f64) -> Result<(), String> {
        if !speed.is_finite() || !(0.25..=4.0).contains(&speed) {
            return Err("Invalid playback speed".into());
        }
        self.engine
            .as_mut()
            .ok_or("Player engine is not initialized")?
            .set_speed(speed)
            .map_err(|error| format_engine_error(&error))?;
        self.speed = speed;
        Ok(())
    }

    pub fn set_delay(&mut self, kind: &str, seconds: f64) -> Result<(), String> {
        if !seconds.is_finite() || !(-30.0..=30.0).contains(&seconds) {
            return Err("Invalid track delay".into());
        }
        let engine = self
            .engine
            .as_mut()
            .ok_or("Player engine is not initialized")?;
        match kind {
            "audio" => {
                engine
                    .set_audio_delay(seconds)
                    .map_err(|error| format_engine_error(&error))?;
                self.audio_delay = seconds;
            }
            "subtitle" => {
                engine
                    .set_sub_delay(seconds)
                    .map_err(|error| format_engine_error(&error))?;
                self.subtitle_delay = seconds;
            }
            _ => return Err("Unknown track type".into()),
        }
        Ok(())
    }

    pub fn toggle_mute(&mut self) -> Result<(), String> {
        let next = !self.muted;
        let engine = self
            .engine
            .as_mut()
            .ok_or_else(|| "Player engine is not initialized".to_owned())?;
        engine
            .set_muted(next)
            .map_err(|err| format_engine_error(&err))?;
        self.muted = next;
        self.volume_changed = true;
        Ok(())
    }

    pub fn stop(&mut self) -> Result<(), String> {
        self.alternates.clear();
        self.poll_snapshot();
        self.checkpoint(true);
        if let Some(engine) = &mut self.engine {
            engine.stop().map_err(|err| format_engine_error(&err))?;
            engine.discard_pending_events();
        }
        self.phase = PlaybackPhase::Idle;
        self.position_secs = 0.0;
        self.duration_secs = 0.0;
        self.error_message = None;
        self.active_title = None;
        self.progress_target = None;
        self.next_episode = None;
        self.now_playing = None;
        self.starting_next = false;
        self.tracks.clear();
        self.candidates.clear();
        self.torrent = None;
        self.active_candidate = None;
        self.subtitle_request = None;
        self.stall_started = None;
        Ok(())
    }

    pub fn set_now_playing(&mut self, now_playing: NowPlaying) {
        self.now_playing = Some(now_playing);
    }

    /// Volume and mute, once, after the viewer changed either.
    pub fn take_volume_change(&mut self) -> Option<(u16, bool)> {
        std::mem::take(&mut self.volume_changed).then_some((self.volume.round() as u16, self.muted))
    }

    pub fn next_episode_failed(&mut self) {
        self.starting_next = false;
    }

    pub fn queue_next_episode(&mut self, card: Uuid, episode: Option<(u32, u32)>) {
        self.next_episode = episode.map(|episode| (card, episode));
    }

    pub fn subtitle_query(&self) -> Option<(Uuid, SubtitleRequest)> {
        if !self.is_active() {
            return None;
        }
        Some((self.session_id, self.subtitle_request.clone()?))
    }

    pub fn take_preferred_subtitle(&mut self) -> Option<(Uuid, SubtitleRequest, String)> {
        if !self.is_active() || self.manual_subtitle {
            return None;
        }
        Some((
            self.session_id,
            self.subtitle_request.clone()?,
            self.requested_subtitle_language.take()?,
        ))
    }

    pub fn awaiting_preferred_subtitle(&self, session: Uuid) -> bool {
        self.is_active() && self.session_id == session && !self.manual_subtitle
    }

    /// Fall back to a subtitle inside the video. A choice made by the viewer
    /// always wins over this.
    pub fn use_embedded_subtitle(&mut self, session: Uuid, language: &str) -> bool {
        if !self.awaiting_preferred_subtitle(session) {
            return false;
        }
        let found = self.tracks.iter().find(|track| {
            track.kind == "subtitle"
                && track
                    .language
                    .as_deref()
                    .is_some_and(|tag| lighthouse_player::normalize_lang(tag) == language)
        });
        let Some(id) = found.map(|track| i64::from(track.id)) else {
            return false;
        };
        self.engine
            .as_mut()
            .is_some_and(|engine| engine.select_subtitle_track(Some(id)).is_ok())
    }

    pub fn add_external_subtitle(
        &mut self,
        session: Uuid,
        path: &std::path::Path,
        language: &str,
        title: &str,
    ) -> Result<(), String> {
        if !self.is_active() || self.session_id != session {
            return Err("Playback changed. Find subtitles for the current title.".into());
        }
        self.apply_track_preferences = false;
        self.manual_subtitle = true;
        self.requested_subtitle_language = None;
        self.engine
            .as_mut()
            .ok_or("Playback is unavailable")?
            .add_subtitle_file_with_metadata(path, Some(language), Some(title))
            .map_err(|error| format_engine_error(&error))
    }

    pub fn take_next_episode(&mut self) -> Option<(Uuid, Uuid, (u32, u32))> {
        if self.phase != PlaybackPhase::Ended {
            return None;
        }
        let (card, episode) = self.next_episode.take()?;
        self.starting_next = true;
        Some((self.session_id, card, episode))
    }

    pub fn awaiting_next_episode(&self, session_id: Uuid) -> bool {
        self.phase == PlaybackPhase::Ended && self.session_id == session_id
    }

    /// Returns the language of the chosen track, when the video states one.
    pub fn select_track(&mut self, kind: &str, id: Option<i32>) -> Result<Option<String>, String> {
        let id = match (kind, id) {
            ("subtitle", None) => None,
            ("subtitle" | "audio", Some(id))
                if self
                    .tracks
                    .iter()
                    .any(|track| track.kind == kind && track.id == id) =>
            {
                Some(i64::from(id))
            }
            _ => return Err("This track is unavailable".into()),
        };
        let engine = self
            .engine
            .as_mut()
            .ok_or("Player engine is not initialized")?;
        let result = if kind == "audio" {
            engine.select_audio_track(id)
        } else {
            engine.select_subtitle_track(id)
        };
        result.map_err(|error| format_engine_error(&error))?;
        if kind == "subtitle" {
            self.manual_subtitle = true;
            self.apply_track_preferences = false;
            self.requested_subtitle_language = None;
        }
        let language = id.and_then(|id| {
            self.tracks
                .iter()
                .find(|track| track.kind == kind && i64::from(track.id) == id)?
                .language
                .clone()
        });
        // Keep the choice when another source of the same video opens.
        if let Some(preferences) = &mut self.track_preferences {
            use lighthouse_player::SubtitlePreference;
            match (kind, id, &language) {
                ("audio", _, Some(language)) => preferences.audio_language = Some(language.clone()),
                ("subtitle", None, _) => preferences.subtitle = SubtitlePreference::Off,
                ("subtitle", _, Some(language)) => {
                    preferences.subtitle = SubtitlePreference::Language(language.clone());
                }
                _ => {}
            }
        }
        Ok(language)
    }

    /// Whether `language` is the one this title was made in.
    pub fn is_original_audio(&self, language: &str) -> bool {
        self.original_audio.as_deref() == Some(&lighthouse_player::normalize_lang(language))
    }

    pub fn take_progress_changed(&mut self) -> bool {
        std::mem::take(&mut self.progress_changed)
    }

    fn checkpoint(&mut self, force: bool) {
        let Some(target) = self.progress_target.as_ref() else {
            return;
        };
        if self.duration_secs <= 0.0 {
            return;
        }
        let Ok(progress) = WatchProgress::new(self.position_secs, self.duration_secs) else {
            return;
        };
        if let Some((when, saved)) = self.last_checkpoint {
            if saved == progress || (!force && when.elapsed() < Duration::from_secs(10)) {
                return;
            }
        } else if !force && self.loaded_at.elapsed() < Duration::from_secs(10) {
            return;
        }
        let database = target.db.lock().map_err(|_| "Database lock poisoned");
        let written = database.and_then(|db| {
            db.save_playback_progress(
                target.profile,
                &target.media,
                target.episode,
                progress,
                crate::watch::now_secs(),
            )
            .map_err(|_| "Could not save playback progress")
        });
        if written.is_ok() {
            self.last_checkpoint = Some((Instant::now(), progress));
            self.progress_changed = true;
        } else {
            self.error_message = written.err().map(str::to_owned);
        }
    }

    pub fn poll_snapshot(&mut self) -> PlayerStatusSnapshot {
        let mut checkpoint_now = false;
        if let Some(engine) = &mut self.engine {
            let events = engine.drain_events(lighthouse_player::MAX_EVENTS_PER_POLL);
            for event in events {
                match event {
                    EngineEvent::FileLoaded { duration_secs } => {
                        self.duration_secs = duration_secs.max(0.0);
                        if self.load_paused && self.phase == PlaybackPhase::Loading {
                            self.phase = PlaybackPhase::Paused;
                        }
                    }
                    EngineEvent::PlaybackStarted => {
                        if self.phase == PlaybackPhase::Loading {
                            // A later failure gets its own tries.
                            self.attempts = 0;
                            self.phase = if self.load_paused {
                                PlaybackPhase::Paused
                            } else {
                                PlaybackPhase::Playing
                            };
                        }
                    }
                    EngineEvent::Resumed => {
                        if self.phase == PlaybackPhase::Paused {
                            self.phase = PlaybackPhase::Playing;
                        }
                    }
                    EngineEvent::Position {
                        position_secs,
                        duration_secs,
                    } => {
                        if self.phase != PlaybackPhase::Loading {
                            self.position_secs = position_secs.max(0.0);
                        }
                        if duration_secs > 0.0 {
                            self.duration_secs = duration_secs;
                        }
                    }
                    EngineEvent::Paused => {
                        if matches!(self.phase, PlaybackPhase::Playing | PlaybackPhase::Paused) {
                            self.phase = PlaybackPhase::Paused;
                            checkpoint_now = true;
                        }
                    }
                    EngineEvent::Buffering { .. } => {
                        self.stall_started.get_or_insert_with(Instant::now);
                    }
                    EngineEvent::BufferingEnded => self.stall_started = None,
                    EngineEvent::Seeked { position_secs } => {
                        self.position_secs = position_secs.max(0.0);
                        checkpoint_now = true;
                    }
                    EngineEvent::TracksChanged(tracks) => {
                        self.tracks = tracks.iter().filter_map(viewer_track).collect();
                    }
                    EngineEvent::Ended => {
                        if self.phase == PlaybackPhase::Loading
                            || (self.phase.is_active()
                                && ended_before_duration(
                                    self.active_candidate
                                        .map(|index| &self.candidates[index].source),
                                    self.duration_secs,
                                    self.position_secs,
                                ))
                        {
                            self.phase = PlaybackPhase::Error;
                            checkpoint_now = true;
                        } else if self.phase.is_active() {
                            self.phase = PlaybackPhase::Ended;
                            self.torrent = None;
                            self.position_secs = self.duration_secs;
                            checkpoint_now = true;
                        }
                    }
                    EngineEvent::Error(msg) => {
                        self.phase = PlaybackPhase::Error;
                        tracing::warn!(%msg, "video source failed");
                        self.error_message = Some(msg);
                        checkpoint_now = true;
                    }
                    EngineEvent::Shutdown => {
                        self.phase = PlaybackPhase::Idle;
                        self.torrent = None;
                    }
                    _ => {}
                }
            }
            if self.phase.is_active() && self.apply_track_preferences {
                if let Some(tracks) = engine
                    .snapshot()
                    .map(|snapshot| snapshot.tracks)
                    .filter(|tracks| !tracks.is_empty())
                {
                    if let Some(preferences) = &self.track_preferences {
                        self.apply_track_preferences = false;
                        let plan = lighthouse_player::resolve_preferences(&tracks, preferences);
                        if let Some(id) = plan.audio {
                            let _ = engine.select_audio_track(id);
                        }
                        if let Some(id) = plan.subtitle {
                            let _ = engine.select_subtitle_track(id);
                        }
                        if let lighthouse_player::SubtitlePreference::Language(language) =
                            &preferences.subtitle
                        {
                            let preferred = lighthouse_player::normalize_lang(language);
                            let satisfied = tracks.iter().any(|track| {
                                track.kind == TrackKind::Subtitle
                                    && track.lang.as_deref().is_some_and(|tag| {
                                        lighthouse_player::normalize_lang(tag) == preferred
                                    })
                            });
                            if !satisfied {
                                self.requested_subtitle_language = Some(preferred);
                            }
                        }
                    }
                }
            }
            if let Some(err) = engine.take_command_error() {
                self.error_message = Some(format_engine_error(&err));
            }
        }
        self.checkpoint(checkpoint_now);
        let open_timeout = self.open_timeout();
        let timed_out = (self.phase == PlaybackPhase::Loading
            && self.loaded_at.elapsed() >= open_timeout)
            || (self.phase == PlaybackPhase::Playing
                && self
                    .stall_started
                    .is_some_and(|started| started.elapsed() >= SOURCE_TIMEOUT));
        if timed_out || self.phase == PlaybackPhase::Error {
            if let Some(index) = self.active_candidate {
                // Slow is not broken: it may be needed after all.
                let only_slow = self.phase == PlaybackPhase::Loading
                    && self.loaded_at.elapsed() < SOURCE_TIMEOUT;
                if only_slow {
                    self.alternates.push_back(index);
                } else {
                    self.failed_candidates.insert(index);
                }
                if !self.try_next_source() {
                    self.active_candidate = None;
                }
            }
        }
        let qualities = self
            .candidates
            .iter()
            .enumerate()
            .filter(|(index, _)| !self.failed_candidates.contains(index))
            .filter_map(|(_, item)| item.quality)
            .collect::<BTreeSet<_>>();
        PlayerStatusSnapshot {
            phase: self.phase,
            buffering: self.stall_started.is_some(),
            quality: self
                .active_candidate
                .and_then(|index| self.candidates[index].quality),
            qualities: qualities.into_iter().rev().collect(),
            position_secs: self.position_secs,
            duration_secs: self.duration_secs,
            volume: self.volume,
            muted: self.muted,
            mpv_available: self.mpv_available,
            unavailable_reason: self.unavailable_reason.clone(),
            error_message: self.error_message.clone(),
            active_title: self.active_title.clone(),
            tracks: self.tracks.clone(),
            speed: self.speed,
            subtitle_delay: self.subtitle_delay,
            audio_delay: self.audio_delay,
            subtitle_session: self
                .is_active()
                .then_some(self.session_id)
                .filter(|_| self.subtitle_request.is_some())
                .map(|session| session.to_string()),
            card: self.now_playing.map(|now| now.card.to_string()),
            season: self.now_playing.and_then(|now| now.episode).map(|at| at.0),
            episode: self.now_playing.and_then(|now| now.episode).map(|at| at.1),
            next_season: self.now_playing.and_then(|now| now.next).map(|at| at.0),
            next_episode: self.now_playing.and_then(|now| now.next).map(|at| at.1),
            starting_next: self.starting_next,
        }
    }

    pub fn shutdown(&mut self) {
        self.torrent = None;
        self.alternates.clear();
        self.poll_snapshot();
        self.checkpoint(true);
        if let Some(mut engine) = self.engine.take() {
            let _ = engine.shutdown_timeout(Duration::from_millis(800));
        }
    }
}

fn ended_before_duration(source: Option<&VideoSource>, duration: f64, position: f64) -> bool {
    let remote = match source {
        Some(VideoSource::Direct(source)) => source.url().scheme() != "file",
        Some(VideoSource::Torrent(..)) => true,
        None => false,
    };
    // The last time-position report can precede a normal EOF.
    let tolerance = (duration * 0.05).clamp(2.0, 10.0);
    remote && duration - position > tolerance
}

fn format_engine_error(err: &EngineError) -> String {
    match err {
        EngineError::Unavailable(reason) | EngineError::CommandFailed(reason) => reason.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_remote_read_is_a_failure_but_normal_eof_is_not() {
        let source = VideoSource::Direct(
            GatedStream::from_stream(
                &lighthouse_addon::Stream {
                    url: Some("https://example.com/video.mp4".into()),
                    ..Default::default()
                },
                None,
            )
            .unwrap(),
        );
        assert!(ended_before_duration(Some(&source), 100.0, 34.0));
        assert!(!ended_before_duration(Some(&source), 100.0, 99.0));
        assert!(!ended_before_duration(Some(&source), 0.0, 34.0));
    }

    #[test]
    fn next_episode_is_taken_only_after_end_and_belongs_to_that_session() {
        let mut player = PlayerHost::new();
        let session = Uuid::new_v4();
        let card = Uuid::new_v4();
        player.session_id = session;
        player.phase = PlaybackPhase::Playing;
        player.queue_next_episode(card, Some((1, 2)));
        assert_eq!(player.take_next_episode(), None);
        player.phase = PlaybackPhase::Ended;
        assert_eq!(player.take_next_episode(), Some((session, card, (1, 2))));
        assert_eq!(player.take_next_episode(), None);
        assert!(player.awaiting_next_episode(session));
        player.stop().unwrap();
        assert!(!player.awaiting_next_episode(session));
    }

    #[test]
    fn a_forced_first_checkpoint_creates_resume_progress() {
        let database = Database::open_in_memory().unwrap();
        let profile = lighthouse_core::Profile::new("Viewer");
        let media = MediaId::new("sample", "movie").unwrap();
        database.create_profile(&profile, 1).unwrap();
        database
            .upsert_media_item(
                &lighthouse_core::MediaItem::new(
                    media.clone(),
                    lighthouse_core::MediaKind::Movie,
                    "Sample",
                ),
                1,
            )
            .unwrap();
        let db = Arc::new(Mutex::new(database));
        let mut player = PlayerHost::new();
        player.progress_target = Some(ProgressTarget {
            db: db.clone(),
            profile: profile.id,
            media: media.clone(),
            episode: None,
        });
        player.position_secs = 16.0;
        player.duration_secs = 100.0;
        player.checkpoint(false);
        player.checkpoint(true);
        let record = db
            .lock()
            .unwrap()
            .get_playback_progress(profile.id, &media, None)
            .unwrap()
            .unwrap();
        assert_eq!(record.progress.resume_position_secs(), Some(16.0));
    }

    #[test]
    fn a_source_that_answers_goes_before_one_that_may_not() {
        let candidate = |name: &str| super::PlaybackCandidate {
            source: super::VideoSource::Direct(
                GatedStream::from_stream(
                    &lighthouse_addon::Stream {
                        url: Some(format!("https://video.example/{name}.mp4")),
                        ..Default::default()
                    },
                    None,
                )
                .unwrap(),
            ),
            quality: Some(1080),
            subtitles: None,
        };
        let mut player = PlayerHost::new();
        player.candidates = ["a", "b", "c"].map(candidate).to_vec();
        player.alternates = (0..3).collect();
        assert_eq!(player.next_alternate(), Some(0));
        player.attempts = 1;
        assert_eq!(player.open_timeout(), super::SOURCE_TIMEOUT);
        let play = player.play_id();
        player.note_answering(play, 2);
        assert_eq!(player.open_timeout(), super::SOURCE_PATIENCE);
        assert_eq!(player.next_alternate(), Some(2));
        player.attempts = super::MAX_ATTEMPTS;
        assert_eq!(player.next_alternate(), None);

        // Late answers join once, behind the others.
        player.add_candidates(play, vec![candidate("b"), candidate("d")]);
        assert_eq!(player.candidates.len(), 4);
        assert_eq!(player.alternates, [1, 3]);
    }
}

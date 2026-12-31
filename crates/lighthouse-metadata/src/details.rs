//! Service-facing details (D-3 wiring): carries
//! [`DetailedMediaDetails`] — item/episodes **plus** the playback
//! hints `13fb764` preserved (`defaultVideoId`, raw video IDs,
//! `available`, exclusive `video.streams`, live/scheduled flags) —
//! through the shape the service/app actually consume, instead of
//! dropping the hints at the `DetailResult` boundary.
//!
//! Rules enforced here, so Play / Next Up / episode rows cannot
//! each re-derive (and diverge on) them:
//!
//! - **Raw play-target IDs.** A target's `video_id` is the addon's
//!   video ID verbatim (`custom-video-9`, `tmdb:603:2:7`), never a
//!   reconstructed `{external_id}:{season}:{episode}` when a hint
//!   exists. Reconstruction is only the legacy fallback for an
//!   episode row with no hint at all.
//! - **Unavailable is skipped, never hidden.** `available: false`
//!   (or a future `released` date, when the caller supplies
//!   `today`) videos stay in [`DetailedDetailResult::targets`]
//!   with a label, but Play, per-episode targets, and Next Up
//!   skip them. If every hinted video is unavailable there is
//!   **no** fallback to querying the meta ID — that would bypass
//!   the unavailability the addon just declared.
//! - **Exclusive streams suppress fan-out.** A target with
//!   exclusive streams yields [`StreamPlan::Exclusive`], never a
//!   [`StreamRequest`]: the serving addon must not be bypassed
//!   and other addons must not be asked for that video. Callers
//!   match on the plan, so the exclusive case cannot be
//!   accidentally fanned out.
//! - **Identity stays the requested key.** Construction
//!   canonicalizes item/episodes to `identity.requested_id`
//!   (alias is diagnostic only, D-4); the raw external/video IDs
//!   are stream-query identity, never library keys.
//!
//! Wiring: `service.rs::details_inner` maps via
//! `detail_into_detailed_details`, merges over the stale-cache /
//! stored / preview copies, and `DetailResult` carries the hints
//! + extras, so [`DetailedDetailResult::from_detail_result`] /
//!   [`DetailedDetailResult::to_detail_result`] bridge the shapes
//!   without losing them (M-1).

use std::fmt;

use lighthouse_addon::Stream;
use lighthouse_core::{Episode, MediaId, MediaIdentity, MediaKind, Season, WatchProgress};

use crate::addon::{
    merge_richer_detailed_details, DetailedMediaDetails, DetailsPlaybackHints, VideoPlaybackHint,
};
use crate::discovery::CacheFreshness;
use crate::next_up::{next_up_episode, NextUp};
use crate::service::{redact_text, DetailReport, DetailResult};
use crate::streams::StreamRequest;
use crate::MediaDetails;

/// Whether a video may be offered as a Play/Next-Up target, and
/// how to label it when it may not. `Unknown` (addon declared
/// nothing) is playable but unlabelled — absence of `available`
/// is not a claim of availability, and it is not a refusal
/// either.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Availability {
    /// Addon declared `available: true`.
    Available,
    /// Nothing declared (and no future release date known).
    Unknown,
    /// Declared unavailable, with no future date to point at.
    Unavailable,
    /// Not out yet: declared unavailable with a future
    /// `released`, or a future `released` with no explicit
    /// `available: true` overriding it.
    Scheduled { released: String },
}

impl Availability {
    /// True when Play/Next-Up must skip this video.
    pub fn is_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable | Self::Scheduled { .. })
    }

    /// Row label for unavailable/scheduled videos; `None` when
    /// there is nothing honest to label.
    pub fn label(&self) -> Option<String> {
        match self {
            Self::Available | Self::Unknown => None,
            Self::Unavailable => Some("Unavailable".to_owned()),
            Self::Scheduled { released } => Some(format!("Unavailable \u{b7} releases {released}")),
        }
    }
}

/// One playable unit of a detail: a raw video ID plus everything
/// the picker needs to decide *how* its streams are obtained.
/// Constructed only by [`DetailedDetailResult`]; unavailable
/// targets appear in `targets()` (labelled) but are never
/// returned by the `*_play_target*` selectors.
#[derive(Clone, PartialEq)]
pub struct PlayTarget {
    /// Raw addon video ID, verbatim. For the legacy no-hint
    /// fallback this is the external/meta ID (movie/channel) or
    /// the reconstructed episode ID.
    pub video_id: String,
    /// Stream-query kind: `Episode` for numbered videos, else
    /// the item's kind (`Series` for an unnumbered default
    /// video, queried as `series` like meta).
    pub kind: MediaKind,
    pub season_number: Option<u32>,
    pub episode_number: Option<u32>,
    /// Sanitized video/episode title; may be empty.
    pub title: String,
    pub availability: Availability,
    /// Exclusive streams declared for this video; non-empty
    /// suppresses stream fan-out (see [`StreamPlan`]).
    pub exclusive_streams: Vec<Stream>,
    /// This is the `defaultVideoId` (or sole-video) target.
    pub is_default: bool,
}

impl fmt::Debug for PlayTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // S4: raw IDs/titles are addon-controlled and exclusive
        // stream URLs may be signed; count, never contents.
        f.debug_struct("PlayTarget")
            .field("video_id", &redact_text(&self.video_id))
            .field("kind", &self.kind)
            .field("season_number", &self.season_number)
            .field("episode_number", &self.episode_number)
            .field("availability", &self.availability)
            .field("exclusive_streams", &self.exclusive_streams.len())
            .field("is_default", &self.is_default)
            .finish_non_exhaustive()
    }
}

impl PlayTarget {
    pub fn numbering(&self) -> Option<(u32, u32)> {
        match (self.season_number, self.episode_number) {
            (Some(season), Some(episode)) => Some((season, episode)),
            _ => None,
        }
    }

    pub fn is_playable(&self) -> bool {
        !self.availability.is_unavailable()
    }

    pub fn is_exclusive(&self) -> bool {
        !self.exclusive_streams.is_empty()
    }

    /// Row label when unavailable/scheduled, else `None`.
    pub fn label(&self) -> Option<String> {
        self.availability.label()
    }

    /// How to obtain this target's streams. Exclusive targets
    /// never produce a fan-out request, and unavailable targets
    /// produce neither — the match is the enforcement.
    pub fn stream_plan(&self, library_key: Option<MediaId>) -> StreamPlan {
        if self.availability.is_unavailable() {
            return StreamPlan::Unavailable {
                video_id: self.video_id.clone(),
                availability: self.availability.clone(),
            };
        }
        if self.is_exclusive() {
            return StreamPlan::Exclusive {
                video_id: self.video_id.clone(),
                streams: self.exclusive_streams.clone(),
            };
        }
        let mut request = StreamRequest::new(self.kind, self.video_id.clone());
        request.library_key = library_key;
        StreamPlan::Query(request)
    }

    /// The fan-out request, when [`Self::stream_plan`] is
    /// [`StreamPlan::Query`]; `None` for exclusive/unavailable.
    pub fn stream_request(&self, library_key: Option<MediaId>) -> Option<StreamRequest> {
        match self.stream_plan(library_key) {
            StreamPlan::Query(request) => Some(request),
            StreamPlan::Exclusive { .. } | StreamPlan::Unavailable { .. } => None,
        }
    }
}

/// How a [`PlayTarget`]'s streams are obtained.
#[derive(Clone, PartialEq)]
pub enum StreamPlan {
    /// Offer exactly these streams; do not query any addon
    /// (exclusive `video.streams`).
    Exclusive {
        video_id: String,
        streams: Vec<Stream>,
    },
    /// Fan out to installed stream addons for this raw ID.
    Query(StreamRequest),
    /// Declared unavailable/scheduled: offer nothing, label it.
    Unavailable {
        video_id: String,
        availability: Availability,
    },
}

impl fmt::Debug for StreamPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exclusive { video_id, streams } => f
                .debug_struct("Exclusive")
                .field("video_id", &redact_text(video_id))
                .field("streams", &streams.len())
                .finish(),
            Self::Query(request) => f
                .debug_struct("Query")
                .field("kind", &request.kind)
                .field("external_id", &redact_text(&request.external_id))
                .finish_non_exhaustive(),
            Self::Unavailable {
                video_id,
                availability,
            } => f
                .debug_struct("Unavailable")
                .field("video_id", &redact_text(video_id))
                .field("availability", availability)
                .finish(),
        }
    }
}

/// [`DetailResult`] with the playback hints carried through:
/// the service-facing detail shape Play/Next-Up/episode rows
/// should consume.
#[derive(Debug, Clone, PartialEq)]
pub struct DetailedDetailResult {
    pub addon_id: String,
    /// Raw requested external ID (stream/meta identity, not the
    /// library key — that is `identity.requested_id`).
    pub external_id: String,
    pub identity: MediaIdentity,
    pub detailed: DetailedMediaDetails,
    /// Seasons derived from the episodes, in number order.
    pub seasons: Vec<Season>,
    pub from_cache: bool,
}

impl DetailedDetailResult {
    /// Canonicalize item/episodes to the requested library key
    /// and derive seasons, mirroring `details_inner`.
    pub fn new(
        addon_id: impl Into<String>,
        external_id: impl Into<String>,
        identity: MediaIdentity,
        detailed: DetailedMediaDetails,
        from_cache: bool,
    ) -> Self {
        let mut detailed = detailed;
        let requested = identity.requested_id.clone();
        detailed.details.item.id = requested.clone();
        for episode in &mut detailed.details.episodes {
            episode.series_id = requested.clone();
        }
        let mut season_numbers: Vec<u32> = detailed
            .details
            .episodes
            .iter()
            .map(|episode| episode.season_number)
            .collect();
        season_numbers.sort_unstable();
        season_numbers.dedup();
        Self {
            addon_id: addon_id.into(),
            external_id: external_id.into(),
            identity,
            detailed,
            seasons: season_numbers
                .into_iter()
                .map(|number| Season::new(requested.clone(), number))
                .collect(),
            from_cache,
        }
    }

    /// Bridge from the service shape; hints/extras ride along on
    /// `DetailResult` itself (M-1), so nothing is re-attached.
    pub fn from_detail_result(result: DetailResult) -> Self {
        Self {
            addon_id: result.addon_id,
            external_id: result.external_id,
            identity: result.identity,
            detailed: DetailedMediaDetails {
                details: result.details,
                playback: result.playback,
                extras: result.extras,
            },
            seasons: result.seasons,
            from_cache: result.from_cache,
        }
    }

    /// The service shape for existing persistence/display
    /// callers, hints/extras included.
    pub fn to_detail_result(&self) -> DetailResult {
        DetailResult {
            addon_id: self.addon_id.clone(),
            external_id: self.external_id.clone(),
            identity: self.identity.clone(),
            details: self.detailed.details.clone(),
            playback: self.detailed.playback.clone(),
            extras: self.detailed.extras.clone(),
            seasons: self.seasons.clone(),
            from_cache: self.from_cache,
        }
    }

    /// Sparse-refetch merge (D-2/D-3): this result merged over a
    /// richer known copy, so known availability/exclusivity/
    /// `defaultVideoId` survive a thin response. Identity,
    /// addon, and external ID stay this result's.
    pub fn merged_over(self, base: &DetailedDetailResult) -> Self {
        let merged = merge_richer_detailed_details(&base.detailed, self.detailed);
        Self::new(
            self.addon_id,
            self.external_id,
            self.identity,
            merged,
            self.from_cache,
        )
    }

    pub fn details(&self) -> &MediaDetails {
        &self.detailed.details
    }

    pub fn playback(&self) -> &DetailsPlaybackHints {
        &self.detailed.playback
    }

    pub fn extras(&self) -> &crate::addon::DetailExtras {
        &self.detailed.extras
    }

    /// Every hinted video as a labelled target, payload order,
    /// unavailable included (never hidden). A declared
    /// `defaultVideoId` with no listed video still yields its
    /// target. Empty when the addon declared no videos/default
    /// (the legacy fallback lives in [`Self::play_target_at`]).
    pub fn targets_at(&self, today: Option<&str>) -> Vec<PlayTarget> {
        let mut targets: Vec<PlayTarget> = self
            .playback()
            .videos
            .iter()
            .map(|hint| self.target_for_hint(hint, today))
            .collect();
        if let Some(default_id) = &self.playback().default_video_id {
            if self.playback().video(default_id).is_none() {
                targets.push(self.synthetic_default_target(default_id));
            }
        }
        targets
    }

    pub fn targets(&self) -> Vec<PlayTarget> {
        self.targets_at(None)
    }

    /// Availability of one numbered episode across all its
    /// copies: playable if any copy is, else scheduled if any
    /// copy is, else unavailable; `Unknown` with no hint.
    pub fn episode_availability_at(
        &self,
        season: u32,
        episode: u32,
        today: Option<&str>,
    ) -> Availability {
        let mut scheduled: Option<Availability> = None;
        let mut saw_copy = false;
        for hint in self.playback().videos.iter().filter(|hint| {
            hint.season_number == Some(season) && hint.episode_number == Some(episode)
        }) {
            saw_copy = true;
            match availability_of(hint, today) {
                Availability::Available => return Availability::Available,
                Availability::Unknown => return Availability::Unknown,
                availability @ Availability::Scheduled { .. } => {
                    scheduled.get_or_insert(availability);
                }
                Availability::Unavailable => {}
            }
        }
        if !saw_copy {
            return Availability::Unknown;
        }
        scheduled.unwrap_or(Availability::Unavailable)
    }

    pub fn episode_label_at(
        &self,
        season: u32,
        episode: u32,
        today: Option<&str>,
    ) -> Option<String> {
        self.episode_availability_at(season, episode, today).label()
    }

    /// Episodes Next Up may target: unavailable/scheduled rows
    /// removed, unknown kept.
    pub fn playable_episodes_at(&self, today: Option<&str>) -> Vec<Episode> {
        self.details()
            .episodes
            .iter()
            .filter(|episode| {
                !self
                    .episode_availability_at(episode.season_number, episode.episode_number, today)
                    .is_unavailable()
            })
            .cloned()
            .collect()
    }

    /// The `defaultVideoId`/sole-video target, when playable.
    pub fn default_play_target_at(&self, today: Option<&str>) -> Option<PlayTarget> {
        if let Some(default_id) = self.playback().default_video_id.clone() {
            return self.video_play_target_at(&default_id, today);
        }
        match self.playback().videos.as_slice() {
            [only] => {
                let target = self.target_for_hint(only, today);
                target.is_playable().then_some(target)
            }
            _ => None,
        }
    }

    /// Play with no episode selected: playable default, else
    /// first playable numbered video (specials last), else
    /// first playable unnumbered video. With no hints at all,
    /// the legacy fallback (first episode row reconstructed,
    /// else the external ID). `None` when every hinted video is
    /// unavailable — never a meta-ID bypass.
    pub fn play_target_at(&self, today: Option<&str>) -> Option<PlayTarget> {
        if let Some(target) = self.default_play_target_at(today) {
            return Some(target);
        }
        // First playable numbered video, specials last (Next-Up
        // order); payload order breaks duplicate-numbering ties.
        let mut numbered: Vec<(usize, PlayTarget)> = self
            .targets_at(today)
            .into_iter()
            .enumerate()
            .filter(|(_, target)| target.numbering().is_some() && target.is_playable())
            .collect();
        numbered.sort_by_key(|(index, target)| {
            let (season, episode) = target.numbering().expect("filtered numbered");
            (season == 0, season, episode, *index)
        });
        if let Some((_, target)) = numbered.into_iter().next() {
            return Some(target);
        }
        if let Some(target) = self
            .targets_at(today)
            .into_iter()
            .find(|target| target.numbering().is_none() && target.is_playable())
        {
            return Some(target);
        }
        // Hints existed but none is playable: unavailable is a
        // refusal, not a reason to query the meta ID instead.
        if !self.playback().videos.is_empty() || self.playback().default_video_id.is_some() {
            return None;
        }
        // Legacy no-hint fallback.
        let mut episodes: Vec<&Episode> = self.details().episodes.iter().collect();
        episodes.sort_by_key(|episode| {
            (
                episode.season_number == 0,
                episode.season_number,
                episode.episode_number,
            )
        });
        if let Some(episode) = episodes.first() {
            return self.episode_play_target_at(
                episode.season_number,
                episode.episode_number,
                today,
            );
        }
        Some(PlayTarget {
            video_id: self.external_id.clone(),
            kind: self.details().item.kind,
            season_number: None,
            episode_number: None,
            title: self.details().item.title.clone(),
            availability: Availability::Unknown,
            exclusive_streams: Vec::new(),
            is_default: false,
        })
    }

    pub fn play_target(&self) -> Option<PlayTarget> {
        self.play_target_at(None)
    }

    /// Target for one numbered episode: the first playable
    /// copy's raw ID; `None` when every copy is unavailable.
    /// With no hint for the numbering, the reconstructed ID —
    /// but only for an episode row that actually exists.
    pub fn episode_play_target_at(
        &self,
        season: u32,
        episode: u32,
        today: Option<&str>,
    ) -> Option<PlayTarget> {
        let mut saw_copy = false;
        for hint in self.playback().videos.iter().filter(|hint| {
            hint.season_number == Some(season) && hint.episode_number == Some(episode)
        }) {
            saw_copy = true;
            let target = self.target_for_hint(hint, today);
            if target.is_playable() {
                return Some(target);
            }
        }
        if saw_copy {
            return None;
        }
        let row = self
            .details()
            .episodes
            .iter()
            .find(|row| row.season_number == season && row.episode_number == episode)?;
        Some(PlayTarget {
            video_id: format!("{}:{season}:{episode}", self.external_id),
            kind: MediaKind::Episode,
            season_number: Some(season),
            episode_number: Some(episode),
            title: row.title.clone(),
            availability: Availability::Unknown,
            exclusive_streams: Vec::new(),
            is_default: false,
        })
    }

    /// Target for an exact raw video ID (or the declared
    /// default, listed or not); `None` when unknown or
    /// unavailable. IDs are never invented here.
    pub fn video_play_target_at(&self, video_id: &str, today: Option<&str>) -> Option<PlayTarget> {
        if let Some(hint) = self.playback().video(video_id) {
            let target = self.target_for_hint(hint, today);
            return target.is_playable().then_some(target);
        }
        if self.playback().default_video_id.as_deref() == Some(video_id) {
            return Some(self.synthetic_default_target(video_id));
        }
        None
    }

    /// Next Up over playable episodes only, with its raw-ID
    /// target: unavailable/future episodes are skipped, not
    /// offered and then failed in the picker.
    pub fn next_up_target_at(
        &self,
        progress: &[((u32, u32), WatchProgress, i64)],
        today: Option<&str>,
    ) -> Option<(NextUp, PlayTarget)> {
        let next = next_up_episode(&self.playable_episodes_at(today), progress)?;
        let target = self.episode_play_target_at(
            next.episode.season_number,
            next.episode.episode_number,
            today,
        )?;
        Some((next, target))
    }

    fn target_for_hint(&self, hint: &VideoPlaybackHint, today: Option<&str>) -> PlayTarget {
        let playback = self.playback();
        PlayTarget {
            video_id: hint.video_id.clone(),
            kind: if hint.season_number.is_some() && hint.episode_number.is_some() {
                MediaKind::Episode
            } else {
                self.details().item.kind
            },
            season_number: hint.season_number,
            episode_number: hint.episode_number,
            title: hint.title.clone(),
            availability: availability_of(hint, today),
            exclusive_streams: hint.exclusive_streams.clone(),
            is_default: playback.default_video_id.as_deref() == Some(hint.video_id.as_str())
                || (playback.default_video_id.is_none() && playback.videos.len() == 1),
        }
    }

    fn synthetic_default_target(&self, video_id: &str) -> PlayTarget {
        PlayTarget {
            video_id: video_id.to_owned(),
            kind: self.details().item.kind,
            season_number: None,
            episode_number: None,
            title: self.details().item.title.clone(),
            availability: Availability::Unknown,
            exclusive_streams: Vec::new(),
            is_default: true,
        }
    }

    pub fn next_up_target(
        &self,
        progress: &[((u32, u32), WatchProgress, i64)],
    ) -> Option<(NextUp, PlayTarget)> {
        self.next_up_target_at(progress, None)
    }
}

/// A `today` the caller may compare release dates against:
/// strict `YYYY-MM-DD` shape only (lexical order is date order
/// for validated hint dates). Anything else infers nothing.
fn valid_today(today: Option<&str>) -> Option<&str> {
    let today = today?;
    let bytes = today.as_bytes();
    let shaped = bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| index == 4 || index == 7 || byte.is_ascii_digit());
    shaped.then_some(today)
}

fn availability_of(hint: &VideoPlaybackHint, today: Option<&str>) -> Availability {
    let future_release = match (valid_today(today), hint.released.as_deref()) {
        (Some(today), Some(released)) if released > today => Some(released.to_owned()),
        _ => None,
    };
    match hint.available {
        Some(true) => Availability::Available,
        Some(false) => match future_release {
            Some(released) => Availability::Scheduled { released },
            None => Availability::Unavailable,
        },
        None => match future_release {
            Some(released) => Availability::Scheduled { released },
            None => Availability::Unknown,
        },
    }
}

/// [`DetailedDetailResult`] plus cache freshness, mirroring
/// [`DetailReport`] so stale-served details stay labelled.
#[derive(Debug, Clone, PartialEq)]
pub struct DetailedDetailReport {
    pub result: DetailedDetailResult,
    pub freshness: CacheFreshness,
}

impl DetailedDetailReport {
    pub fn from_report(report: DetailReport) -> Self {
        Self {
            result: DetailedDetailResult::from_detail_result(report.result),
            freshness: report.freshness,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::addon::detail_to_detailed_details;
    use lighthouse_addon::MetaDetail;

    fn detailed(json: &str, external_id: &str) -> DetailedDetailResult {
        let meta: MetaDetail = serde_json::from_str(json).unwrap();
        let detailed = detail_to_detailed_details("org-example", &meta).unwrap();
        let requested = detailed.details.item.id.clone();
        DetailedDetailResult::new(
            "org.example",
            external_id,
            MediaIdentity::new(requested, None),
            detailed,
            false,
        )
    }

    #[test]
    fn unavailable_default_movie_is_labelled_and_never_bypassed() {
        let result = detailed(
            r#"{"id":"custom-1","type":"movie","name":"Custom",
                "behaviorHints":{"defaultVideoId":"custom-video-9"},
                "videos":[{"id":"custom-video-9","title":"Custom","available":false,
                    "streams":[{"url":"https://example.org/exclusive.mp4"}]}]}"#,
            "custom-1",
        );
        let targets = result.targets();
        assert_eq!(targets.len(), 1, "unavailable is labelled, not hidden");
        assert_eq!(targets[0].video_id, "custom-video-9");
        assert!(targets[0].is_default);
        assert_eq!(targets[0].label().as_deref(), Some("Unavailable"));
        assert!(matches!(
            targets[0].stream_plan(None),
            StreamPlan::Unavailable { .. }
        ));
        // No Play target, and no fallback to the meta ID.
        assert_eq!(result.play_target(), None);
        assert_eq!(result.default_play_target_at(None), None);
        assert_eq!(result.video_play_target_at("custom-video-9", None), None);
    }

    #[test]
    fn exclusive_default_movie_uses_raw_id_and_suppresses_fanout() {
        let result = detailed(
            r#"{"id":"custom-1","type":"movie","name":"Custom",
                "behaviorHints":{"defaultVideoId":"custom-video-9","isLive":true},
                "videos":[{"id":"custom-video-9","title":"Custom","available":true,
                    "streams":[{"url":"https://example.org/secret-token.mp4"}]}]}"#,
            "custom-1",
        );
        assert!(result.playback().is_live, "live flag carried through");
        let target = result.play_target().unwrap();
        assert_eq!(target.video_id, "custom-video-9", "raw ID, not external");
        assert_eq!(target.kind, MediaKind::Movie);
        assert!(target.is_exclusive());
        assert_eq!(target.stream_request(None), None, "no fan-out request");
        match target.stream_plan(Some(result.identity.requested_id.clone())) {
            StreamPlan::Exclusive { video_id, streams } => {
                assert_eq!(video_id, "custom-video-9");
                assert_eq!(streams.len(), 1);
                assert_eq!(
                    streams[0].url.as_deref(),
                    Some("https://example.org/secret-token.mp4")
                );
            }
            other => panic!("expected exclusive plan, got {other:?}"),
        }
        let debug = format!("{target:?}");
        assert!(
            !debug.contains("secret-token"),
            "debug leaks stream: {debug}"
        );
    }

    #[test]
    fn series_play_and_next_up_skip_unavailable_and_use_raw_episode_ids() {
        let result = detailed(
            r#"{"id":"tt0000001","type":"series","name":"Show",
                "videos":[
                  {"id":"tt0000001:1:1","title":"Pilot","season":1,"episode":1,"available":false},
                  {"id":"tmdb:603:2:7","title":"Second","season":1,"episode":2,"available":true},
                  {"id":"tt0000001:0:1","title":"Special","season":0,"episode":1}
                ]}"#,
            "tt0000001",
        );
        assert_eq!(
            result.episode_label_at(1, 1, None).as_deref(),
            Some("Unavailable")
        );
        assert_eq!(result.episode_play_target_at(1, 1, None), None);
        let second = result.episode_play_target_at(1, 2, None).unwrap();
        assert_eq!(second.video_id, "tmdb:603:2:7", "raw ID, not reconstructed");
        assert_eq!(second.kind, MediaKind::Episode);
        match second.stream_plan(Some(result.identity.requested_id.clone())) {
            StreamPlan::Query(request) => {
                assert_eq!(request.external_id, "tmdb:603:2:7");
                assert_eq!(request.kind, MediaKind::Episode);
                assert_eq!(
                    request.library_key,
                    Some(result.identity.requested_id.clone())
                );
            }
            other => panic!("expected query plan, got {other:?}"),
        }
        // Play and Next Up skip the unavailable pilot (and the
        // special sorts last).
        assert_eq!(result.play_target().unwrap().video_id, "tmdb:603:2:7");
        let (next, target) = result.next_up_target(&[]).unwrap();
        assert_eq!(
            (next.episode.season_number, next.episode.episode_number),
            (1, 2)
        );
        assert_eq!(target.video_id, "tmdb:603:2:7");
        assert_eq!(result.playable_episodes_at(None).len(), 2);
    }

    #[test]
    fn future_release_is_scheduled_labelled_and_skipped_only_with_today() {
        let result = detailed(
            r#"{"id":"tt0000001","type":"series","name":"Show",
                "behaviorHints":{"hasScheduledVideos":true},
                "videos":[
                  {"id":"tt0000001:1:1","title":"Pilot","season":1,"episode":1,
                   "released":"2099-01-01"},
                  {"id":"tt0000001:1:2","title":"Second","season":1,"episode":2,
                   "available":true,"released":"2099-01-01"}
                ]}"#,
            "tt0000001",
        );
        assert!(result.playback().has_scheduled_videos);
        // Without `today` nothing is inferred from the date.
        assert_eq!(result.episode_label_at(1, 1, None), None);
        assert_eq!(
            result.episode_label_at(1, 1, Some("2026-12-28")).as_deref(),
            Some("Unavailable \u{b7} releases 2099-01-01")
        );
        // Explicit available:true wins over a future date.
        assert_eq!(result.episode_label_at(1, 2, Some("2026-12-28")), None);
        assert_eq!(
            result.play_target_at(Some("2026-12-28")).unwrap().video_id,
            "tt0000001:1:2"
        );
        // A malformed `today` infers nothing.
        assert_eq!(result.episode_label_at(1, 1, Some("soon")), None);
    }

    #[test]
    fn duplicate_numbering_uses_first_playable_copy() {
        let result = detailed(
            r#"{"id":"tt0000001","type":"series","name":"Show",
                "videos":[
                  {"id":"copy-a","title":"Pilot A","season":1,"episode":1,"available":false},
                  {"id":"copy-b","title":"Pilot B","season":1,"episode":1,"available":true}
                ]}"#,
            "tt0000001",
        );
        assert_eq!(result.targets().len(), 2, "both copies kept");
        assert_eq!(result.episode_label_at(1, 1, None), None);
        assert_eq!(
            result.episode_play_target_at(1, 1, None).unwrap().video_id,
            "copy-b"
        );
    }

    #[test]
    fn no_hint_fallback_is_external_id_or_reconstructed_episode() {
        // Movie with no videos/default: query the meta ID.
        let movie = detailed(
            r#"{"id":"tt0000001","type":"movie","name":"Film"}"#,
            "tt0000001",
        );
        assert!(movie.targets().is_empty());
        let target = movie.play_target().unwrap();
        assert_eq!(target.video_id, "tt0000001");
        assert_eq!(target.kind, MediaKind::Movie);
        assert!(matches!(target.stream_plan(None), StreamPlan::Query(_)));

        // Legacy series episodes with hints stripped: first
        // regular episode, reconstructed ID, specials last.
        let mut series = detailed(
            r#"{"id":"tt0000001","type":"series","name":"Show",
                "videos":[
                  {"id":"tt0000001:0:1","title":"Special","season":0,"episode":1},
                  {"id":"tt0000001:1:1","title":"Pilot","season":1,"episode":1}
                ]}"#,
            "tt0000001",
        );
        series.detailed.playback = DetailsPlaybackHints::default();
        let target = series.play_target().unwrap();
        assert_eq!(target.video_id, "tt0000001:1:1");
        assert_eq!(target.numbering(), Some((1, 1)));
        // Reconstruction only for rows that exist.
        assert_eq!(series.episode_play_target_at(9, 9, None), None);
        assert_eq!(
            series.episode_play_target_at(0, 1, None).unwrap().video_id,
            "tt0000001:0:1"
        );
    }

    #[test]
    fn legacy_bridge_and_sparse_merge_preserve_hints() {
        let rich = detailed(
            r#"{"id":"custom-1","type":"movie","name":"Custom",
                "behaviorHints":{"defaultVideoId":"custom-video-9"},
                "videos":[{"id":"custom-video-9","title":"Custom","available":false,
                    "streams":[{"url":"https://example.org/exclusive.mp4"}]}]}"#,
            "custom-1",
        );
        let legacy = rich.to_detail_result();
        assert_eq!(legacy.addon_id, "org.example");
        assert_eq!(legacy.external_id, "custom-1");
        let bridged = DetailedDetailResult::from_detail_result(legacy);
        assert_eq!(bridged, rich);

        // Sparse refetch (no videos/default) merged over the
        // rich copy keeps unavailability + exclusivity.
        let sparse = detailed(
            r#"{"id":"custom-1","type":"movie","name":"Custom"}"#,
            "custom-1",
        );
        let merged = sparse.merged_over(&rich);
        assert_eq!(merged.play_target(), None);
        assert_eq!(merged.targets().len(), 1);
        assert!(merged.targets()[0].is_exclusive());
    }
}

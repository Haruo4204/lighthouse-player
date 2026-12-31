//! Engine factory: real libmpv when it loads, honest
//! [`UnavailableEngine`] when it does not (T2-1/T2-3).
//!
//! [`load_default_or_unavailable`] is the one call the app makes
//! at player construction. It never fails and never panics: a
//! missing DLL, a wrong-architecture DLL, missing symbols, an
//! incompatible client API, an init failure, or a build without
//! the `libmpv` feature all produce a boxed
//! [`UnavailableEngine`] carrying the classified
//! [`UnavailableCause`], so the UI can show the right
//! plain-language message and browsing keeps working.
//!
//! The returned engine is `Box<dyn MpvEngine + Send>` so it can
//! be moved onto the player thread
//! (`crate::ThreadedEngine::spawn_boxed` / `spawn_default`);
//! creation itself should ideally happen on that thread —
//! `ThreadedEngine::spawn_default` does exactly that.

use std::path::Path;

use crate::engine::{EngineError, MpvEngine, UnavailableEngine};
use crate::errors::{classify_engine_error, UnavailableCause};

/// Outcome of an engine-creation attempt: always an engine,
/// plus the honest cause when that engine is the unavailable
/// fallback.
pub struct EngineFactoryOutcome {
    /// The engine to hand to the player / player thread. Either
    /// the real libmpv engine or [`UnavailableEngine`].
    pub engine: Box<dyn MpvEngine + Send>,
    /// `Some(cause)` when `engine` is the unavailable fallback;
    /// `None` when a real engine was created.
    pub unavailable_cause: Option<UnavailableCause>,
    /// Human-readable detail for diagnostics (never contains a
    /// stream URL or header value). `None` on success.
    pub detail: Option<String>,
}

impl EngineFactoryOutcome {
    /// True when a real engine was created. False means playback
    /// will report the unavailable cause; everything else in the
    /// app is unaffected.
    pub fn is_available(&self) -> bool {
        self.unavailable_cause.is_none()
    }

    fn unavailable(error: EngineError) -> Self {
        let cause = classify_engine_error(&error)
            .unavailable_cause()
            .unwrap_or(UnavailableCause::Other);
        let detail = match &error {
            EngineError::Unavailable(reason) => reason.clone(),
            // A creation-time command failure is an init failure,
            // not a missing DLL; keep the original message as
            // detail but classify honestly.
            EngineError::CommandFailed(message) => UnavailableCause::InitFailed.reason(message),
        };
        let cause = match &error {
            EngineError::CommandFailed(_) => UnavailableCause::InitFailed,
            EngineError::Unavailable(_) => cause,
        };
        Self {
            engine: Box::new(UnavailableEngine::new(detail.clone())),
            unavailable_cause: Some(cause),
            detail: Some(detail),
        }
    }
}

impl std::fmt::Debug for EngineFactoryOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineFactoryOutcome")
            .field("available", &self.is_available())
            .field("unavailable_cause", &self.unavailable_cause)
            .field("detail", &self.detail)
            .finish_non_exhaustive()
    }
}

/// Wrap any engine-creation result: success boxes the engine,
/// failure boxes an [`UnavailableEngine`] preserving the
/// classified cause. Exposed so tests (and future engine kinds)
/// exercise the exact fallback path without a DLL.
pub fn or_unavailable<E: MpvEngine + Send + 'static>(
    result: Result<E, EngineError>,
) -> EngineFactoryOutcome {
    match result {
        Ok(engine) => EngineFactoryOutcome {
            engine: Box::new(engine),
            unavailable_cause: None,
            detail: None,
        },
        Err(error) => EngineFactoryOutcome::unavailable(error),
    }
}

/// An invalid `wid` (`Some(0)`, negative, wider than a handle)
/// is an init failure, never forwarded: mpv treats `wid=0` as
/// "open my own window", which would silently un-embed video
/// the app believes is inside its layout. Checked before any
/// DLL work (and before the `NotBuiltIn` answer) so the cause
/// names the actual defect in every build flavour.
fn invalid_wid_outcome(wid: Option<i64>) -> Option<EngineFactoryOutcome> {
    crate::geometry::validate_wid(wid).err().map(|reason| {
        EngineFactoryOutcome::unavailable(EngineError::Unavailable(
            UnavailableCause::InitFailed.reason(reason),
        ))
    })
}

/// Load libmpv from beside the executable (the shipping layout),
/// or fall back to [`UnavailableEngine`] with the honest cause.
///
/// `wid` is the Windows child-window handle for video embedding,
/// `None` elsewhere/headless. Without the `libmpv` cargo feature
/// this always returns the fallback with
/// [`UnavailableCause::NotBuiltIn`] — it does not pretend a DLL
/// was even looked for.
pub fn load_default_or_unavailable(wid: Option<i64>) -> EngineFactoryOutcome {
    if let Some(outcome) = invalid_wid_outcome(wid) {
        return outcome;
    }
    #[cfg(feature = "libmpv")]
    {
        or_unavailable(crate::LibMpvEngine::load_default(wid))
    }
    #[cfg(not(feature = "libmpv"))]
    {
        let _ = wid;
        EngineFactoryOutcome::unavailable(EngineError::Unavailable(
            UnavailableCause::NotBuiltIn
                .reason("this build was compiled without the libmpv feature"),
        ))
    }
}

/// Like [`load_default_or_unavailable`], from an explicit library
/// path. The path must come from the app's own layout, never
/// from addon/config input (T2-7). Without the `libmpv` feature
/// the path is not touched and the cause is `NotBuiltIn`.
pub fn load_from_or_unavailable(path: &Path, wid: Option<i64>) -> EngineFactoryOutcome {
    if let Some(outcome) = invalid_wid_outcome(wid) {
        return outcome;
    }
    #[cfg(feature = "libmpv")]
    {
        or_unavailable(crate::LibMpvEngine::load_from(path, wid))
    }
    #[cfg(not(feature = "libmpv"))]
    {
        let _ = (path, wid);
        EngineFactoryOutcome::unavailable(EngineError::Unavailable(
            UnavailableCause::NotBuiltIn
                .reason("this build was compiled without the libmpv feature"),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::FakeEngine;

    #[test]
    fn success_boxes_engine_with_no_cause() {
        let outcome = or_unavailable(Ok(FakeEngine::new()));
        assert!(outcome.is_available());
        assert_eq!(outcome.unavailable_cause, None);
        assert_eq!(outcome.detail, None);
        let mut engine = outcome.engine;
        assert!(engine.pause().is_ok());
    }

    #[test]
    fn failure_boxes_unavailable_preserving_cause() {
        for cause in [
            UnavailableCause::LibraryMissing,
            UnavailableCause::LibraryUnloadable,
            UnavailableCause::SymbolsMissing,
            UnavailableCause::ApiIncompatible,
            UnavailableCause::InitFailed,
        ] {
            let outcome =
                or_unavailable::<FakeEngine>(Err(EngineError::Unavailable(cause.reason("detail"))));
            assert!(!outcome.is_available());
            assert_eq!(outcome.unavailable_cause, Some(cause));
            let mut engine = outcome.engine;
            // Playback commands fail with the same classified
            // cause; settings/stop still succeed (graceful UI).
            match engine.pause() {
                Err(EngineError::Unavailable(reason)) => {
                    assert!(reason.contains(cause.tag()), "{reason}");
                }
                other => panic!("expected Unavailable, got {other:?}"),
            }
            assert!(engine.set_volume(50.0).is_ok());
            assert!(engine.stop().is_ok());
            assert!(engine.track_list().is_empty());
            assert_eq!(engine.hwdec_current(), None);
        }
    }

    #[test]
    fn command_failure_at_creation_is_init_failed_not_missing_dll() {
        let outcome = or_unavailable::<FakeEngine>(Err(EngineError::CommandFailed(
            "option rejected".to_owned(),
        )));
        assert_eq!(
            outcome.unavailable_cause,
            Some(UnavailableCause::InitFailed)
        );
    }

    #[test]
    fn load_from_missing_path_falls_back_with_honest_cause() {
        // No real DLL involved: a nonexistent path. With the
        // libmpv feature this is LibraryMissing; without it the
        // feature was never built in and we say exactly that.
        let outcome =
            load_from_or_unavailable(Path::new("/nonexistent/chez-haruo/libmpv-2.dll"), None);
        assert!(!outcome.is_available());
        #[cfg(feature = "libmpv")]
        assert_eq!(
            outcome.unavailable_cause,
            Some(UnavailableCause::LibraryMissing)
        );
        #[cfg(not(feature = "libmpv"))]
        assert_eq!(
            outcome.unavailable_cause,
            Some(UnavailableCause::NotBuiltIn)
        );
    }

    #[test]
    fn invalid_wid_is_init_failed_never_forwarded_or_masked() {
        // Some(0) would make mpv open its own window while the
        // app thinks video is embedded; it must surface as an
        // init failure in every build flavour, ahead of both
        // LibraryMissing and NotBuiltIn.
        for wid in [Some(0), Some(-1), Some(i64::from(u32::MAX) + 1)] {
            let outcome = load_default_or_unavailable(wid);
            assert!(!outcome.is_available());
            assert_eq!(
                outcome.unavailable_cause,
                Some(UnavailableCause::InitFailed),
                "wid {wid:?}"
            );
            let outcome = load_from_or_unavailable(Path::new("/nonexistent/libmpv-2.dll"), wid);
            assert_eq!(
                outcome.unavailable_cause,
                Some(UnavailableCause::InitFailed),
                "wid {wid:?}"
            );
        }
    }

    #[test]
    fn load_default_never_panics_and_is_honest_without_feature() {
        // In the dev VM there is no DLL beside the test binary,
        // so even with the feature this must fall back (missing),
        // never claim a real engine. If a DLL ever appears beside
        // the test binary this assertion needs revisiting — that
        // would be real-engine territory (E1-E7), not a unit test.
        let outcome = load_default_or_unavailable(None);
        #[cfg(not(feature = "libmpv"))]
        {
            assert!(!outcome.is_available());
            assert_eq!(
                outcome.unavailable_cause,
                Some(UnavailableCause::NotBuiltIn)
            );
        }
        #[cfg(feature = "libmpv")]
        {
            assert!(!outcome.is_available());
            assert_eq!(
                outcome.unavailable_cause,
                Some(UnavailableCause::LibraryMissing)
            );
        }
    }
}

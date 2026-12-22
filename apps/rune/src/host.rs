//! DSH host state and the reused `session-view` contract implementation.
use opencode_kit::model::Transcript;
use rune_knobs::Knobs;
use session_view::{TimelineHost, ViewState};

use crate::NOW_MS_BASE;
use crate::model::adapter::{SESSION_ID, fixture_transcript};

/// Host state: the reused view state, knobs, and the current transcript.
pub struct DshState {
  pub(crate) knobs: Knobs,
  pub(crate) clock: f64,
  pub(crate) now_ms: i64,
  pub(crate) transcript: Transcript,
  pub(crate) view: ViewState,
}

impl DshState {
  /// Builds the fixture-backed host state.
  pub fn fresh() -> Self {
    Self {
      knobs: Knobs::default(),
      clock: 0.0,
      now_ms: NOW_MS_BASE,
      transcript: fixture_transcript(),
      view: ViewState::default(),
    }
  }
}

impl TimelineHost for DshState {
  fn knobs(&self) -> &Knobs {
    &self.knobs
  }

  fn clock(&self) -> f64 {
    self.clock
  }

  fn now_ms(&self) -> i64 {
    self.now_ms
  }

  fn active_session_id(&self) -> Option<&str> {
    Some(SESSION_ID)
  }

  fn transcript(&self, session: &str) -> Option<&Transcript> {
    (session == SESSION_ID).then_some(&self.transcript)
  }

  session_view::delegate_view_state!(view);
}

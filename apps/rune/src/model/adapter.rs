//! Builds the OpenCode `Transcript` the reused timeline renders.
//!
//! Live events reach `Transcript` as OpenCode-shaped JSON through `apply`. The fixture below uses
//! the same path, so a drifted event name or payload fails the build instead of rendering less.

use opencode_kit::model::Transcript;
use serde_json::json;

use crate::NOW_MS_BASE;

/// Session id used by the fixture.
pub const SESSION_ID: &str = "ses_dsh_slice0";

/// Applies one event and fails when `Transcript` drops it.
fn apply(transcript: &mut Transcript, ty: &str, event: serde_json::Value, now: i64) {
  assert!(
    transcript.apply(ty, &event, now),
    "fixture event was dropped: {ty}"
  );
}

/// Builds the fixture through `apply`, the path live events use.
pub fn fixture_transcript() -> Transcript {
  let now = NOW_MS_BASE;
  let mut transcript = Transcript::new(SESSION_ID.to_owned(), Vec::new());

  apply(
    &mut transcript,
    "session.prompted",
    json!({
      "sessionID": SESSION_ID,
      "messageID": "msg_user_1",
      "text": "Refactor the gateway retry loop and add tests for the reconnect path.",
      "time": { "created": now },
    }),
    now,
  );

  apply(
    &mut transcript,
    "session.step.started",
    json!({
      "sessionID": SESSION_ID,
      "assistantMessageID": "msg_assistant_1",
      "started": now + 1_000,
      "agent": "build",
    }),
    now + 1_000,
  );

  apply(
    &mut transcript,
    "session.text.started",
    json!({
      "sessionID": SESSION_ID,
      "assistantMessageID": "msg_assistant_1",
      "ordinal": 0,
    }),
    now + 1_100,
  );

  let text = "The loop already centralizes backoff in ConnectionController. I'll extract the jitter schedule into a pure function, then cover the revoked-cookie path with a fake-host test.";
  apply(
    &mut transcript,
    "session.text.delta",
    json!({
      "sessionID": SESSION_ID,
      "assistantMessageID": "msg_assistant_1",
      "ordinal": 0,
      "delta": text,
    }),
    now + 1_200,
  );

  apply(
    &mut transcript,
    "session.text.ended",
    json!({
      "sessionID": SESSION_ID,
      "assistantMessageID": "msg_assistant_1",
      "ordinal": 0,
      "text": text,
    }),
    now + 1_300,
  );

  apply(
    &mut transcript,
    "session.step.ended",
    json!({
      "sessionID": SESSION_ID,
      "assistantMessageID": "msg_assistant_1",
      "eventCreated": now + 1_400,
    }),
    now + 1_400,
  );

  apply(
    &mut transcript,
    "session.execution.succeeded",
    json!({
      "sessionID": SESSION_ID,
      "eventCreated": now + 1_500,
      "executionEventID": "evt_run_1",
    }),
    now + 1_500,
  );

  transcript
}

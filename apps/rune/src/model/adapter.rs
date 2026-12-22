//! Translates durable DSH Session events and live assistant chunks into `Transcript` calls.
//!
//! Every call goes through OpenCode's own `Transcript::apply`. The fixture below uses that same
//! path, so a drifted event name or payload fails the test instead of rendering less.

use std::collections::HashMap;

use opencode_kit::model::Transcript;
use serde_json::{Value, json};

use crate::NOW_MS_BASE;
use crate::assistant_stream::TimedChunk;

/// Session id used by the fixture.
pub const SESSION_ID: &str = "ses_dsh_slice0";

/// One `Transcript::apply` call the adapter produced.
#[derive(Debug)]
pub struct Event {
  /// OpenCode event name.
  pub ty: &'static str,
  /// Event payload.
  pub data: Value,
}

/// Applies adapter events and returns how many `Transcript` refused.
///
/// A refusal is a legitimate answer for host data (a message a window no longer carries, a
/// duplicate prompt, a delta whose part never started), so it must not end the render thread.
pub fn apply_all(transcript: &mut Transcript, events: Vec<Event>, now: i64) -> usize {
  let mut dropped = 0;
  for event in events {
    if !transcript.apply(event.ty, &event.data, now) {
      dropped += 1;
    }
  }
  dropped
}

/// Builds the fixture through `apply`, the path live events use.
///
/// The fixture is fixed data, so a refused call is a bug in the adapter and fails the test.
pub fn fixture_transcript() -> Transcript {
  let now = NOW_MS_BASE;
  let mut transcript = Transcript::new(SESSION_ID.to_owned(), Vec::new());

  let dropped = apply_all(
    &mut transcript,
    vec![
      Event {
        ty: "session.prompted",
        data: json!({
          "sessionID": SESSION_ID,
          "messageID": "msg_user_1",
          "text": "Refactor the gateway retry loop and add tests for the reconnect path.",
          "time": { "created": now },
        }),
      },
      Event {
        ty: "session.step.started",
        data: json!({
          "sessionID": SESSION_ID,
          "assistantMessageID": "msg_assistant_1",
          "started": now + 1_000,
          "agent": "build",
        }),
      },
      Event {
        ty: "session.text.ended",
        data: json!({
          "sessionID": SESSION_ID,
          "assistantMessageID": "msg_assistant_1",
          "ordinal": 0,
          "text": "The loop already centralizes backoff in ConnectionController. I'll extract the jitter schedule into a pure function, then cover the revoked-cookie path with a fake-host test.",
        }),
      },
      Event {
        ty: "session.step.ended",
        data: json!({
          "sessionID": SESSION_ID,
          "assistantMessageID": "msg_assistant_1",
          "eventCreated": now + 1_400,
        }),
      },
      Event {
        ty: "session.execution.succeeded",
        data: json!({
          "sessionID": SESSION_ID,
          "eventCreated": now + 1_500,
          "executionEventID": "evt_run_1",
        }),
      },
    ],
    now,
  );
  assert_eq!(dropped, 0, "the fixture must render every event");

  transcript
}

/// Translates one durable Session event.
///
/// `step_message` names the assistant message that owns the event's turn step, which the fold
/// records when it opens a step or settles an attempt. Unsupported events return no calls.
pub fn durable(
  session_id: &str,
  event: &Value,
  step_message: Option<&str>,
  now: i64,
) -> Vec<Event> {
  let kind = event["type"].as_str().unwrap_or_default();
  let data = &event["data"];
  let time = event["time"].as_i64().unwrap_or(now);
  match kind {
    "user/message" if is_direct_user(data) => vec![Event {
      ty: "session.prompted",
      data: json!({
        "sessionID": session_id,
        "messageID": data["id"],
        "text": block_text(&data["content"]),
        "time": { "created": time },
      }),
    }],
    "assistant/message" => {
      let message = &data["message"];
      let id = message["id"].as_str().unwrap_or_default();
      assistant_message(session_id, id, message, time)
    }
    "tool/call" => {
      let Some(message) = step_message else {
        return Vec::new();
      };
      let arguments = data["arguments"].as_str().unwrap_or_default();
      let input = serde_json::from_str::<Value>(arguments).unwrap_or(Value::Null);
      vec![Event {
        ty: "session.tool.called",
        data: json!({
          "sessionID": session_id,
          "assistantMessageID": message,
          "id": data["callId"],
          "name": data["name"],
          "input": input,
        }),
      }]
    }
    "tool/result" => {
      let Some(message) = step_message else {
        return Vec::new();
      };
      let result = &data["message"];
      let failed = result["isError"].as_bool().unwrap_or(false);
      vec![Event {
        ty: if failed {
          "session.tool.failed"
        } else {
          "session.tool.success"
        },
        data: json!({
          "sessionID": session_id,
          "assistantMessageID": message,
          "id": result["toolCallId"],
          "content": result["content"],
          "error": data["error"],
          "metadata": data["meta"],
        }),
      }]
    }
    "step/end" => match step_message {
      Some(message) => vec![Event {
        ty: "session.step.ended",
        data: json!({
          "sessionID": session_id,
          "assistantMessageID": message,
          "eventCreated": time,
        }),
      }],
      None => Vec::new(),
    },
    _ => Vec::new(),
  }
}

/// Translates the settlement the `end` frame released onto the streaming message.
pub fn settlement(session_id: &str, event: &Value, attempt_id: &str, now: i64) -> Vec<Event> {
  let time = event["time"].as_i64().unwrap_or(now);
  match event["type"].as_str().unwrap_or_default() {
    "assistant/message" => {
      let data = &event["data"];
      assistant_message(session_id, attempt_id, &data["message"], time)
    }
    // A log-only attempt keeps its stream but enters no model history.
    "assistant/attempt" => vec![Event {
      ty: "session.step.failed",
      data: json!({
        "sessionID": session_id,
        "assistantMessageID": attempt_id,
        "eventCreated": time,
      }),
    }],
    _ => Vec::new(),
  }
}

/// Builds the assistant step for one settled message.
fn assistant_message(session_id: &str, message_id: &str, message: &Value, time: i64) -> Vec<Event> {
  if message_id.is_empty() {
    return Vec::new();
  }
  let mut events = vec![Event {
    ty: "session.step.started",
    data: json!({
      "sessionID": session_id,
      "assistantMessageID": message_id,
      "started": time,
      "model": message["source"]["model"],
      "agent": message["source"]["agent"],
    }),
  }];
  let (mut text, mut reasoning) = (0u64, 0u64);
  for block in message["content"].as_array().into_iter().flatten() {
    match block["type"].as_str().unwrap_or_default() {
      "text" => {
        events.push(Event {
          ty: "session.text.ended",
          data: json!({
            "sessionID": session_id,
            "assistantMessageID": message_id,
            "ordinal": text,
            "text": block["text"],
          }),
        });
        text += 1;
      }
      "reasoning" => {
        events.push(Event {
          ty: "session.reasoning.ended",
          data: json!({
            "sessionID": session_id,
            "assistantMessageID": message_id,
            "ordinal": reasoning,
            "text": block["text"],
          }),
        });
        reasoning += 1;
      }
      "tool-call" => {
        let input = block["arguments"]
          .as_str()
          .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
          .or_else(|| block.get("input").cloned())
          .unwrap_or(Value::Null);
        events.push(Event {
          ty: "session.tool.called",
          data: json!({
            "sessionID": session_id,
            "assistantMessageID": message_id,
            "id": block["id"],
            "name": block["name"],
            "input": input,
          }),
        });
      }
      _ => {}
    }
  }
  events.push(Event {
    ty: "session.step.ended",
    data: json!({
      "sessionID": session_id,
      "assistantMessageID": message_id,
      "eventCreated": time,
    }),
  });
  events
}

/// Translates one live model chunk into transcript calls.
///
/// `ordinal` is the per-kind part ordinal the fold assigned; `open` asks for the matching
/// `.started` call that a delta needs before it can append.
pub fn chunk(
  session_id: &str,
  attempt_id: &str,
  timed: &TimedChunk,
  ordinal: u64,
  open: bool,
) -> Vec<Event> {
  let chunk = &timed.chunk;
  let delta = match chunk["type"].as_str().unwrap_or_default() {
    "text-delta" => Some("session.text.delta"),
    "reasoning-delta" => Some("session.reasoning.delta"),
    _ => None,
  };
  let Some(delta) = delta else {
    return Vec::new();
  };
  let mut events = Vec::new();
  if open {
    events.push(Event {
      ty: if delta == "session.text.delta" {
        "session.text.started"
      } else {
        "session.reasoning.started"
      },
      data: json!({
        "sessionID": session_id,
        "assistantMessageID": attempt_id,
        "ordinal": ordinal,
      }),
    });
  }
  let text = chunk["text"].as_str().unwrap_or_default();
  if !text.is_empty() {
    events.push(Event {
      ty: delta,
      data: json!({
        "sessionID": session_id,
        "assistantMessageID": attempt_id,
        "ordinal": ordinal,
        "delta": text,
      }),
    });
  }
  events
}

/// Assigns per-kind part ordinals for one live attempt.
#[derive(Default)]
pub struct Ordinals {
  text: u64,
  reasoning: u64,
  assigned: HashMap<(u64, bool), u64>,
}

impl Ordinals {
  /// Ordinal for this content block, plus whether its part still needs a `.started` call.
  pub fn take(&mut self, index: u64, is_text: bool) -> (u64, bool) {
    if let Some(ordinal) = self.assigned.get(&(index, is_text)) {
      return (*ordinal, false);
    }
    let counter = if is_text {
      &mut self.text
    } else {
      &mut self.reasoning
    };
    let ordinal = *counter;
    *counter += 1;
    self.assigned.insert((index, is_text), ordinal);
    (ordinal, true)
  }
}

/// Whether a user message came from a human prompt rather than injected context.
fn is_direct_user(data: &Value) -> bool {
  data["source"]["kind"].as_str().unwrap_or("user") == "user"
}

/// Joins the text blocks of a message's content.
fn block_text(content: &Value) -> String {
  content
    .as_array()
    .into_iter()
    .flatten()
    .filter(|block| block["type"] == "text")
    .filter_map(|block| block["text"].as_str())
    .collect::<Vec<_>>()
    .join("")
}

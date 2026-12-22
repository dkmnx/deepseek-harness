//! Live assistant fold: revision continuity, dense chunk indexes, and settlement staging.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::model::adapter::Ordinals;

/// Durable settlement kinds the Host stages until its matching `end` frame.
const SETTLEMENTS: [&str; 2] = ["assistant/message", "assistant/attempt"];

/// One live attempt as the Host reports it.
struct Attempt {
  id: String,
  started_after_seq: u64,
  turn: u64,
  step: u64,
  next_index: u64,
}

/// What the store must do after folding one frame or durable event.
#[derive(Debug, PartialEq)]
pub enum Action {
  /// Open the assistant step and stream the chunks that follow.
  Start {
    /// Attempt identity and transcript message identity.
    attempt_id: String,
    /// Chunks the opening baseline already covered.
    chunks: Vec<LiveChunk>,
  },
  /// One dense model chunk inside the open attempt.
  Chunk {
    /// Attempt the chunk belongs to.
    attempt_id: String,
    /// The chunk and the part ordinal it belongs to.
    chunk: LiveChunk,
  },
  /// The durable settlement the `end` frame released.
  Settle {
    /// Attempt identity the settlement replaces.
    attempt_id: String,
    /// Durable `assistant/message` or `assistant/attempt` entry.
    entry: Value,
  },
  /// The attempt was abandoned; its transient rows must disappear.
  Abandon {
    /// Attempt identity to discard.
    attempt_id: String,
  },
  /// The fold lost continuity; reopen the follow stream and rebuild.
  Rebaseline,
  /// Nothing visible changed.
  Idle,
}

/// One stream chunk with its Session timestamp and part position.
#[derive(Clone, Debug, PartialEq)]
pub struct LiveChunk {
  /// Session time of the chunk.
  pub time: i64,
  /// Raw `StreamChunk` value.
  pub chunk: Value,
  /// Per-kind part ordinal the chunk appends to.
  pub ordinal: u64,
  /// Whether the part still needs its `.started` call.
  pub open: bool,
}

/// Fold state for one followed Session.
#[derive(Default)]
pub struct LiveTail {
  revision: u64,
  attempt: Option<Attempt>,
  pending: BTreeMap<u64, Value>,
  steps: BTreeMap<(u64, u64), String>,
  ordinals: Ordinals,
}

impl LiveTail {
  /// Drops attempt, staging, and step identity for a new follow generation.
  ///
  /// `steps` carries message ids the rebuilt transcript does not contain, so a stale entry would
  /// target a message that no longer exists.
  pub fn reset(&mut self) {
    self.revision = 0;
    self.attempt = None;
    self.pending.clear();
    self.steps.clear();
    self.ordinals = Ordinals::default();
  }

  /// Records the assistant message that owns one durable turn step.
  pub fn record_step(&mut self, turn: u64, step: u64, message: &str) {
    if !message.is_empty() {
      self.steps.insert((turn, step), message.to_owned());
    }
  }

  /// Adopts the opening baseline and returns the chunks it already covered.
  pub fn adopt(&mut self, baseline: &Value) -> Option<Action> {
    let revision = baseline["revision"].as_u64().unwrap_or_default();
    let Some(active) = baseline
      .get("activeAttempt")
      .filter(|value| !value.is_null())
    else {
      self.revision = revision;
      self.attempt = None;
      return None;
    };
    let attempt_id = active["attemptId"].as_str().unwrap_or_default().to_owned();
    if attempt_id.is_empty() {
      return Some(Action::Rebaseline);
    }
    let next_index = active["nextIndex"].as_u64().unwrap_or_default();
    let (turn, step) = (
      active["turn"].as_u64().unwrap_or_default(),
      active["step"].as_u64().unwrap_or_default(),
    );
    let records = active["stream"]
      .as_array()
      .map(Vec::as_slice)
      .unwrap_or(&[]);
    self.ordinals = Ordinals::default();
    let chunks: Vec<LiveChunk> = expand(records, next_index)
      .into_iter()
      .map(|timed| live_chunk(timed, &mut self.ordinals))
      .collect();
    self.revision = revision;
    self.attempt = Some(Attempt {
      id: attempt_id.clone(),
      started_after_seq: active["startedAfterSeq"].as_u64().unwrap_or_default(),
      turn,
      step,
      next_index: chunks.len() as u64,
    });
    self.steps.insert((turn, step), attempt_id.clone());
    Some(Action::Start { attempt_id, chunks })
  }

  /// Whether the open attempt owns this durable settlement event.
  ///
  /// Only append-origin settlements belong to a live attempt; an edited or replaced message is a
  /// later durable fact and renders directly.
  pub fn stages(&self, event: &Value) -> bool {
    let Some(attempt) = &self.attempt else {
      return false;
    };
    if !SETTLEMENTS.contains(&event["type"].as_str().unwrap_or_default()) {
      return false;
    }
    if !matches!(event["surfaceOp"].as_str(), None | Some("append")) {
      return false;
    }
    let data = &event["data"];
    data["turn"].as_u64() == Some(attempt.turn)
      && data["step"].as_u64() == Some(attempt.step)
      && event["seq"].as_u64().unwrap_or_default() > attempt.started_after_seq
  }

  /// Stages one durable settlement until its `end` frame arrives.
  pub fn stage(&mut self, event: Value) -> bool {
    let seq = event["seq"].as_u64().unwrap_or_default();
    self.pending.insert(seq, event).is_none()
  }

  /// Folds one assistant-stream frame.
  pub fn accept(&mut self, frame: &Value) -> Vec<Action> {
    let revision = frame["revision"].as_u64().unwrap_or_default();
    let start = frame["type"].as_str() == Some("start");
    if start && revision == 1 && self.revision != 0 {
      // A new Agent lifecycle restarts the revision series, so a staged settlement from the
      // previous one has no `end` coming and must be rebuilt from a snapshot.
      if !self.pending.is_empty() {
        return vec![Action::Rebaseline];
      }
      self.attempt = None;
      self.ordinals = Ordinals::default();
      self.revision = 0;
    }
    if revision != self.revision + 1 {
      return vec![Action::Rebaseline];
    }
    self.revision = revision;
    let kind = frame["type"].as_str().unwrap_or_default();
    let attempt_id = frame["attemptId"].as_str().unwrap_or_default();
    match kind {
      "start" => {
        if self.attempt.is_some() || !self.pending.is_empty() {
          return vec![Action::Rebaseline];
        }
        // Content block indexes restart at zero for each attempt, so the part ordinals must too.
        self.ordinals = Ordinals::default();
        let turn = frame["turn"].as_u64().unwrap_or_default();
        let step = frame["step"].as_u64().unwrap_or_default();
        self.attempt = Some(Attempt {
          id: attempt_id.to_owned(),
          started_after_seq: frame["startedAfterSeq"].as_u64().unwrap_or_default(),
          turn,
          step,
          next_index: 0,
        });
        self.steps.insert((turn, step), attempt_id.to_owned());
        vec![Action::Start {
          attempt_id: attempt_id.to_owned(),
          chunks: Vec::new(),
        }]
      }
      "chunk" => {
        let Some(attempt) = &mut self.attempt else {
          // A chunk for an attempt this client never saw start; its settlement renders on its own.
          return vec![Action::Idle];
        };
        if attempt.id != attempt_id {
          return vec![Action::Idle];
        }
        if frame["index"].as_u64() != Some(attempt.next_index) {
          return vec![Action::Rebaseline];
        }
        attempt.next_index += 1;
        let timed = TimedChunk {
          time: frame["time"].as_i64().unwrap_or_default(),
          chunk: frame["chunk"].clone(),
        };
        vec![Action::Chunk {
          attempt_id: attempt_id.to_owned(),
          chunk: live_chunk(timed, &mut self.ordinals),
        }]
      }
      "end" => {
        let Some(attempt) = self.attempt.take() else {
          return vec![Action::Idle];
        };
        if attempt.id != attempt_id || frame["index"].as_u64() != Some(attempt.next_index) {
          return vec![Action::Rebaseline];
        }
        match frame["outcome"]["kind"].as_str().unwrap_or_default() {
          "committed" => {
            let seq = frame["outcome"]["seq"].as_u64().unwrap_or_default();
            let wanted = frame["outcome"]["eventType"].as_str().unwrap_or_default();
            match self.pending.remove(&seq) {
              Some(entry) if entry["type"].as_str() == Some(wanted) => vec![Action::Settle {
                attempt_id: attempt.id.clone(),
                entry,
              }],
              _ => vec![Action::Rebaseline],
            }
          }
          "abandoned" if self.pending.is_empty() => vec![Action::Abandon {
            attempt_id: attempt.id,
          }],
          _ => vec![Action::Rebaseline],
        }
      }
      _ => vec![Action::Idle],
    }
  }

  /// Returns the transcript message id that owns one durable turn step.
  pub fn step_message(&self, turn: u64, step: u64) -> Option<&str> {
    self.steps.get(&(turn, step)).map(String::as_str)
  }
}

/// One stream chunk with its Session timestamp.
#[derive(Clone, Debug, PartialEq)]
pub struct TimedChunk {
  /// Session time of the chunk.
  pub time: i64,
  /// Raw `StreamChunk` value.
  pub chunk: Value,
}

/// Assigns the part position of one chunk.
fn live_chunk(timed: TimedChunk, ordinals: &mut Ordinals) -> LiveChunk {
  let kind = timed.chunk["type"].as_str().unwrap_or_default();
  let (ordinal, open) = match kind {
    "text-delta" => ordinals.take(timed.chunk["index"].as_u64().unwrap_or_default(), true),
    "reasoning-delta" => ordinals.take(timed.chunk["index"].as_u64().unwrap_or_default(), false),
    _ => (0, false),
  };
  LiveChunk {
    time: timed.time,
    chunk: timed.chunk,
    ordinal,
    open,
  }
}

/// Expands compact stream records into timed chunks, bounded by `limit`.
fn expand(records: &[Value], limit: u64) -> Vec<TimedChunk> {
  let mut chunks = Vec::new();
  for record in records {
    if chunks.len() as u64 >= limit {
      break;
    }
    match record["type"].as_str().unwrap_or_default() {
      "chunk" => chunks.push(TimedChunk {
        time: record["time"].as_i64().unwrap_or_default(),
        chunk: record["chunk"].clone(),
      }),
      kind @ ("text-chunks" | "reasoning-chunks" | "tool-call-chunks") => {
        let members = if kind == "tool-call-chunks" {
          record["args"].as_array()
        } else {
          record["texts"].as_array()
        };
        let Some(members) = members else { continue };
        let index = record["index"].as_u64().unwrap_or_default();
        let mut time = record["time0"].as_i64().unwrap_or_default();
        for (position, member) in members.iter().enumerate() {
          if chunks.len() as u64 >= limit {
            break;
          }
          if position > 0 {
            time += record["dt"][position - 1].as_i64().unwrap_or_default();
          }
          let text = member.as_str().unwrap_or_default();
          let chunk = match kind {
            "text-chunks" => json!({ "type": "text-delta", "index": index, "text": text }),
            "reasoning-chunks" => {
              json!({ "type": "reasoning-delta", "index": index, "text": text })
            }
            _ => json!({
              "type": "tool-call-delta",
              "index": index,
              "id": record["id"],
              "name": record.get("name").cloned().unwrap_or(Value::Null),
              "argumentsDelta": text,
            }),
          };
          chunks.push(TimedChunk { time, chunk });
        }
      }
      _ => {}
    }
  }
  chunks
}

#[cfg(test)]
mod tests {
  use super::*;

  fn chunk_frame(revision: u64, index: u64) -> Value {
    json!({
      "type": "chunk",
      "attemptId": "attempt-1",
      "revision": revision,
      "index": index,
      "time": 10,
      "chunk": { "type": "text-delta", "index": 0, "text": "hi" },
    })
  }

  fn start_frame(revision: u64) -> Value {
    json!({
      "type": "start",
      "attemptId": "attempt-1",
      "revision": revision,
      "startedAfterSeq": 3,
      "turn": 1,
      "step": 1,
    })
  }

  #[test]
  fn dense_chunks_stream_in_order() {
    let mut tail = LiveTail::default();
    assert!(matches!(
      tail.accept(&start_frame(1)).as_slice(),
      [Action::Start { .. }]
    ));
    match tail.accept(&chunk_frame(2, 0)).as_slice() {
      [Action::Chunk { chunk, .. }] => {
        assert!(chunk.open, "the first delta opens its part");
        assert_eq!(chunk.ordinal, 0);
      }
      other => panic!("expected a chunk, got {other:?}"),
    }
    match tail.accept(&chunk_frame(3, 1)).as_slice() {
      [Action::Chunk { chunk, .. }] => assert!(!chunk.open, "later deltas append"),
      other => panic!("expected a chunk, got {other:?}"),
    }
  }

  #[test]
  fn retried_attempt_restarts_part_ordinals() {
    let mut tail = LiveTail::default();
    tail.accept(&start_frame(1));
    tail.accept(&chunk_frame(2, 0));
    tail.stage(json!({
      "type": "assistant/attempt",
      "seq": 9,
      "data": { "turn": 1, "step": 1, "stream": [] },
    }));
    tail.accept(&json!({
      "type": "end",
      "attemptId": "attempt-1",
      "revision": 3,
      "index": 1,
      "outcome": { "kind": "committed", "eventType": "assistant/attempt", "seq": 9 },
    }));
    tail.accept(&json!({
      "type": "start",
      "attemptId": "attempt-2",
      "revision": 4,
      "startedAfterSeq": 3,
      "turn": 2,
      "step": 1,
    }));
    let next = json!({
      "type": "chunk",
      "attemptId": "attempt-2",
      "revision": 5,
      "index": 0,
      "time": 11,
      "chunk": { "type": "text-delta", "index": 0, "text": "again" },
    });
    match tail.accept(&next).as_slice() {
      [Action::Chunk { attempt_id, chunk }] => {
        assert_eq!(attempt_id, "attempt-2");
        assert!(chunk.open, "a new attempt starts a fresh part");
        assert_eq!(chunk.ordinal, 0);
      }
      other => panic!("expected a chunk, got {other:?}"),
    }
  }

  #[test]
  fn revision_gap_rebaselines() {
    let mut tail = LiveTail::default();
    tail.accept(&start_frame(1));
    assert_eq!(tail.accept(&chunk_frame(3, 0)), vec![Action::Rebaseline]);
  }

  #[test]
  fn skipped_chunk_index_rebaselines() {
    let mut tail = LiveTail::default();
    tail.accept(&start_frame(1));
    assert_eq!(tail.accept(&chunk_frame(2, 1)), vec![Action::Rebaseline]);
  }

  #[test]
  fn settlement_waits_for_matching_end() {
    let mut tail = LiveTail::default();
    tail.accept(&start_frame(1));
    tail.accept(&chunk_frame(2, 0));
    let settlement = json!({
      "type": "assistant/message",
      "seq": 9,
      "data": { "turn": 1, "step": 1, "message": { "id": "msg-1", "content": [] } },
    });
    assert!(tail.stages(&settlement));
    assert!(tail.stage(settlement));
    let end = json!({
      "type": "end",
      "attemptId": "attempt-1",
      "revision": 3,
      "index": 1,
      "outcome": { "kind": "committed", "eventType": "assistant/message", "seq": 9 },
    });
    match tail.accept(&end).as_slice() {
      [Action::Settle { attempt_id, entry }] => {
        assert_eq!(attempt_id, "attempt-1");
        assert_eq!(entry["seq"], 9);
      }
      other => panic!("expected a settlement, got {other:?}"),
    }
  }

  #[test]
  fn abandoned_attempt_discards_chunks() {
    let mut tail = LiveTail::default();
    tail.accept(&start_frame(1));
    tail.accept(&chunk_frame(2, 0));
    let end = json!({
      "type": "end",
      "attemptId": "attempt-1",
      "revision": 3,
      "index": 1,
      "outcome": { "kind": "abandoned" },
    });
    assert_eq!(
      tail.accept(&end),
      vec![Action::Abandon {
        attempt_id: "attempt-1".to_owned()
      }]
    );
  }

  #[test]
  fn baseline_replays_the_covered_prefix() {
    let mut tail = LiveTail::default();
    let baseline = json!({
      "revision": 4,
      "activeAttempt": {
        "attemptId": "attempt-1",
        "startedAfterSeq": 2,
        "turn": 1,
        "step": 1,
        "nextIndex": 2,
        "stream": [{
          "type": "text-chunks",
          "time0": 5,
          "index": 0,
          "dt": [1, 1],
          "texts": ["a", "b", "c"],
        }],
      },
    });
    match tail.adopt(&baseline) {
      Some(Action::Start { attempt_id, chunks }) => {
        assert_eq!(attempt_id, "attempt-1");
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[1].chunk["text"], "b");
        assert_eq!(chunks[1].time, 6);
        assert!(chunks[0].open && !chunks[1].open);
      }
      other => panic!("expected an adopted attempt, got {other:?}"),
    }
  }
}

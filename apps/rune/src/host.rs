//! DSH host state, transport events, and the reused `session-view` contract.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, channel};
use std::thread;

use opencode_kit::model::Transcript;
use rune::TextEdit;
use rune_knobs::Knobs;
use session_view::{TimelineHost, ViewState};

use crate::NOW_MS_BASE;
use crate::assistant_stream::{Action, LiveTail};
use crate::model::adapter::{self, SESSION_ID, fixture_transcript};
use crate::session::{SessionSearchItem, SessionSummary};
use crate::transport::follow::{self, Follow, FollowEvent};
use crate::transport::{self, Config, Event};

/// Connection state shown in the shell.
#[derive(Debug, Default)]
pub enum Conn {
  /// No host configured or headless scene.
  #[default]
  Disconnected,
  /// The worker is connecting or retrying.
  Connecting,
  /// `/connect` and the event stream succeeded.
  Ready {
    /// Host home reported in the ready frame.
    home: String,
  },
  /// The token was rejected; the worker stopped.
  AuthRequired(String),
  /// The trust fence refused this source; the worker stopped.
  Refused(String),
}

impl Conn {
  /// Short text for the status line.
  pub fn label(&self) -> &str {
    match self {
      Self::Disconnected => "Not connected",
      Self::Connecting => "Connecting",
      Self::Ready { .. } => "Connected",
      Self::AuthRequired(_) => "Token required",
      Self::Refused(_) => "Source refused",
    }
  }
}

/// One followed Session: the rendered transcript, its durable cursor, and the live fold.
#[derive(Default)]
pub struct SessionTranscript {
  /// Rendered transcript; written only through `model::adapter`.
  pub model: Transcript,
  /// Last durable seq applied or staged.
  pub cursor: u64,
  /// Live attempt fold for the current follow generation.
  pub live: LiveTail,
  /// Whether the opening window left older messages on the Host.
  pub has_more: bool,
  /// Durable entries the adapter does not render.
  pub dropped: u64,
}

impl SessionTranscript {
  pub(crate) fn start(session_id: &str) -> Self {
    Self {
      model: Transcript::new(session_id.to_owned(), Vec::new()),
      cursor: 0,
      live: LiveTail::default(),
      has_more: false,
      dropped: 0,
    }
  }
}

/// Outcome of one host search request.
type SearchResult = (u64, Result<Vec<SessionSearchItem>, String>);

/// Delay before a reopen attempt, so a failing stream cannot spin on the render thread.
const REOPEN_DELAY: std::time::Duration = std::time::Duration::from_millis(500);

/// Consecutive reopen attempts allowed without progress before the shell gives up.
const REOPEN_LIMIT: u32 = 6;

/// Host state: connection, sessions, transcripts, follow streams, and host search.
pub struct DshState {
  pub(crate) conn: Conn,
  pub(crate) last_error: String,
  pub(crate) sessions: Vec<SessionSummary>,
  pub(crate) filter: TextEdit,
  pub(crate) events: Option<Receiver<Event>>,
  pub(crate) pending: Option<Config>,
  pub(crate) config: Option<Config>,
  pub(crate) selected: Option<String>,
  pub(crate) transcripts: HashMap<String, SessionTranscript>,
  pub(crate) follow: Option<Follow>,
  /// Shell repaint signal, handed to every follow worker.
  pub(crate) wake: Option<rune::Waker>,
  /// Reopen attempts since the stream last delivered something.
  pub(crate) reopen_attempts: u32,
  /// Follow-stream failure shown beside the connection status.
  pub(crate) follow_error: String,
  pub(crate) search_seq: u64,
  pub(crate) search_rx: Option<Receiver<SearchResult>>,
  pub(crate) search_items: Vec<SessionSearchItem>,
  pub(crate) search_error: String,
  pub(crate) knobs: Knobs,
  pub(crate) clock: f64,
  pub(crate) now_ms: i64,
  pub(crate) view: ViewState,
}

/// Whether this run renders headlessly (snap/tree/script/frames/trace).
pub fn headless() -> bool {
  std::env::args().any(|arg| {
    arg == "--snap" || arg == "--trace" || arg == "--frames" || arg == "--tree" || arg == "--script"
  })
}

impl DshState {
  /// Builds a disconnected state without reading arguments, the environment, or stdin.
  pub(crate) fn offline() -> Self {
    Self {
      conn: Conn::Disconnected,
      last_error: String::new(),
      sessions: Vec::new(),
      filter: TextEdit::new(""),
      events: None,
      pending: None,
      config: None,
      selected: None,
      transcripts: HashMap::new(),
      follow: None,
      wake: None,
      reopen_attempts: 0,
      follow_error: String::new(),
      search_seq: 0,
      search_rx: None,
      search_items: Vec::new(),
      search_error: String::new(),
      knobs: Knobs::default(),
      clock: 0.0,
      now_ms: NOW_MS_BASE,
      view: ViewState::default(),
    }
  }

  /// Builds the state from the host and token environment.
  pub fn fresh() -> Self {
    let headless = headless();
    let (base, token) = if headless {
      (String::new(), None)
    } else {
      connection_config()
    };
    let pending = token
      .filter(|value| !value.is_empty())
      .map(|token| Config { base, token });
    let mut state = Self::offline();
    state.conn = if headless {
      Conn::Disconnected
    } else if pending.is_some() {
      Conn::Connecting
    } else {
      Conn::AuthRequired("set DSH_TOKEN or pass --token-stdin".to_owned())
    };
    state.pending = pending;
    state
  }

  /// Starts the connection worker, or stays offline for headless scenes.
  pub fn start(&mut self, wake: rune::Waker, headless: bool) {
    if headless {
      self.pending = None;
      return;
    }
    self.wake = Some(wake.clone());
    if let Some(config) = self.pending.take() {
      self.config = Some(config.clone());
      self.events = Some(transport::spawn(config, wake));
    }
  }

  /// Selects a Session and opens its follow stream.
  ///
  /// Selecting the current Session again retries a stream that gave up, which is the recovery the
  /// reopen-limit banner names.
  pub fn select(&mut self, session_id: &str) {
    if self.selected.as_deref() == Some(session_id) {
      if self.follow.is_none() {
        self.reopen_attempts = 0;
        self.follow_error.clear();
        self.open_follow(None);
      }
      return;
    }
    self.selected = Some(session_id.to_owned());
    self.reopen_attempts = 0;
    self.follow_error.clear();
    // Only the selected Session follows, so its transcript is the only one worth retaining.
    self.transcripts.clear();
    self
      .transcripts
      .insert(session_id.to_owned(), SessionTranscript::start(session_id));
    self.open_follow(None);
  }

  /// The transcript of the selected Session.
  pub fn selected_transcript(&self) -> Option<&Transcript> {
    self
      .selected
      .as_ref()
      .and_then(|session| self.transcripts.get(session))
      .map(|transcript| &transcript.model)
  }

  /// Requests host content search for the filter query; an empty query clears results.
  pub fn request_search(&mut self) {
    let query = self.filter.text.trim().to_owned();
    self.search_seq += 1;
    self.search_items.clear();
    self.search_rx = None;
    self.search_error.clear();
    if query.is_empty() {
      return;
    }
    let Some(config) = self.config.clone() else {
      self.search_error = "no host connection".to_owned();
      return;
    };
    let seq = self.search_seq;
    let (tx, rx) = channel();
    self.search_rx = Some(rx);
    thread::spawn(move || {
      let result = transport::search_sessions(&config, &query);
      let _ = tx.send((seq, result));
    });
  }

  /// Opens the follow worker. The transcript keeps rendering until a snapshot replaces it.
  fn open_follow(&mut self, delay: Option<std::time::Duration>) {
    self.follow = None;
    let (Some(config), Some(session_id)) = (self.config.clone(), self.selected.clone()) else {
      return;
    };
    let Some(wake) = self.wake.clone() else {
      return;
    };
    self.follow = Some(follow::open(config, session_id, wake, delay));
  }

  fn transcript_mut(&mut self, session_id: &str) -> &mut SessionTranscript {
    self
      .transcripts
      .entry(session_id.to_owned())
      .or_insert_with(|| SessionTranscript::start(session_id))
  }

  fn apply_events(&mut self, session_id: &str, events: Vec<adapter::Event>) {
    if events.is_empty() {
      return;
    }
    let now = self.now_ms;
    let transcript = self.transcript_mut(session_id);
    transcript.dropped += adapter::apply_all(&mut transcript.model, events, now) as u64;
  }

  /// Rebuilds one transcript from a follow snapshot; returns whether a reopen is needed.
  pub(crate) fn adopt_snapshot(
    &mut self,
    records: Vec<serde_json::Value>,
    cursor: u64,
    has_more: bool,
    baseline: Option<serde_json::Value>,
  ) -> bool {
    let Some(session_id) = self.selected.clone() else {
      return false;
    };
    {
      let transcript = self.transcript_mut(&session_id);
      transcript.model = Transcript::new(session_id.clone(), Vec::new());
      transcript.cursor = 0;
      transcript.live.reset();
      transcript.has_more = has_more;
      transcript.dropped = 0;
    }
    let mut last = 0;
    for record in records {
      if record["type"] != "event" {
        continue;
      }
      let event = &record["event"];
      let seq = event["seq"].as_u64().unwrap_or(last);
      last = last.max(seq);
      self.apply_durable(&session_id, event.clone());
    }
    let action = {
      let transcript = self.transcript_mut(&session_id);
      transcript.cursor = cursor.max(last);
      baseline.and_then(|baseline| transcript.live.adopt(&baseline))
    };
    action.is_some_and(|action| self.run_action(&session_id, action))
  }

  /// Applies one durable event and advances the cursor.
  fn apply_durable(&mut self, session_id: &str, event: serde_json::Value) -> bool {
    let (turn, step) = (
      event["data"]["turn"].as_u64().unwrap_or_default(),
      event["data"]["step"].as_u64().unwrap_or_default(),
    );
    let now = self.now_ms;
    let transcript = self.transcript_mut(session_id);
    let seq = event["seq"].as_u64().unwrap_or_default();
    if seq <= transcript.cursor {
      return false;
    }
    if transcript.live.stages(&event) {
      transcript.live.stage(event);
      transcript.cursor = seq;
      return true;
    }
    let message = transcript.live.step_message(turn, step).map(str::to_owned);
    let kind = event["type"].as_str().unwrap_or_default().to_owned();
    let events = adapter::durable(session_id, &event, message.as_deref(), now);
    if !events.is_empty() {
      transcript.dropped += adapter::apply_all(&mut transcript.model, events, now) as u64;
    }
    if kind == "assistant/message" {
      let id = event["data"]["message"]["id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
      transcript.live.record_step(turn, step, &id);
    }
    transcript.cursor = seq;
    true
  }

  /// Applies one fold action; returns whether the follow stream must reopen.
  fn run_action(&mut self, session_id: &str, action: Action) -> bool {
    let now = self.now_ms;
    match action {
      Action::Start { attempt_id, chunks } => {
        let transcript = self.transcript_mut(session_id);
        transcript.dropped += adapter::apply_all(
          &mut transcript.model,
          vec![adapter::Event {
            ty: "session.step.started",
            data: serde_json::json!({
              "sessionID": session_id,
              "assistantMessageID": attempt_id,
              "started": now,
            }),
          }],
          now,
        ) as u64;
        for chunk in chunks {
          let events = adapter::chunk(
            session_id,
            &attempt_id,
            &crate::assistant_stream::TimedChunk {
              time: chunk.time,
              chunk: chunk.chunk.clone(),
            },
            chunk.ordinal,
            chunk.open,
          );
          transcript.dropped += adapter::apply_all(&mut transcript.model, events, now) as u64;
        }
        false
      }
      Action::Chunk { attempt_id, chunk } => {
        let events = adapter::chunk(
          session_id,
          &attempt_id,
          &crate::assistant_stream::TimedChunk {
            time: chunk.time,
            chunk: chunk.chunk,
          },
          chunk.ordinal,
          chunk.open,
        );
        self.apply_events(session_id, events);
        false
      }
      Action::Settle { attempt_id, entry } => {
        let turn = entry["data"]["turn"].as_u64().unwrap_or_default();
        let step = entry["data"]["step"].as_u64().unwrap_or_default();
        let events = adapter::settlement(session_id, &entry, &attempt_id, now);
        self.apply_events(session_id, events);
        let transcript = self.transcript_mut(session_id);
        if entry["type"] == "assistant/message"
          && entry["data"]["interrupted"].as_bool() != Some(true)
        {
          transcript.live.record_step(turn, step, &attempt_id);
        }
        false
      }
      // The abandoned attempt's rows must disappear, so the stream reopens for a clean baseline.
      Action::Abandon { .. } | Action::Rebaseline => true,
      Action::Idle => false,
    }
  }

  /// Applies one follow-stream event; returns whether the stream must reopen.
  ///
  /// Any durable or live delivery is progress, so it clears the reopen budget; a stream that keeps
  /// closing before it delivers anything exhausts the budget instead of looping.
  fn handle_follow(&mut self, session_id: &str, event: FollowEvent) -> bool {
    match event {
      FollowEvent::Snapshot {
        records,
        cursor,
        has_more,
        baseline,
      } => {
        let previous = self
          .transcripts
          .get(session_id)
          .map(|transcript| transcript.cursor)
          .unwrap_or_default();
        let reopened = self.adopt_snapshot(records, cursor, has_more, baseline);
        if cursor > previous {
          self.reopen_attempts = 0;
        }
        self.follow_error.clear();
        reopened
      }
      FollowEvent::Entry { event } => {
        let seq = event["seq"].as_u64().unwrap_or_default();
        let cursor = self
          .transcripts
          .get(session_id)
          .map(|transcript| transcript.cursor)
          .unwrap_or_default();
        if seq > cursor + 1 {
          // A missing durable entry leaves a hole no later entry can fill.
          self.follow_error = format!("session gap after seq {cursor}");
          return true;
        }
        self.reopen_attempts = 0;
        self.follow_error.clear();
        self.apply_durable(session_id, event);
        false
      }
      FollowEvent::Frame { frame } => {
        self.reopen_attempts = 0;
        self.follow_error.clear();
        let actions = self.transcript_mut(session_id).live.accept(&frame);
        for action in actions {
          if self.run_action(session_id, action) {
            return true;
          }
        }
        false
      }
      FollowEvent::Failed { code, message } => {
        self.follow_error = format!("{code}: {message}");
        true
      }
      FollowEvent::Closed => true,
    }
  }

  /// Reopens the follow stream within the attempt budget; returns whether it acted.
  fn reopen_follow(&mut self) -> bool {
    if self.selected.is_none() {
      return false;
    }
    if self.reopen_attempts >= REOPEN_LIMIT {
      // The worker is gone, so the retry path must see no stream to drop.
      self.follow = None;
      self.follow_error = "the session stream keeps failing; select the session again".to_owned();
      return true;
    }
    self.reopen_attempts += 1;
    // The worker waits before connecting, so the render thread never blocks or needs a timer.
    self.open_follow(Some(REOPEN_DELAY));
    true
  }

  /// Drains transport, follow, and search events; returns whether anything changed.
  pub(crate) fn poll_network(&mut self) -> bool {
    let mut changed = false;
    let events = self.events.take();
    if let Some(events) = &events {
      while let Ok(event) = events.try_recv() {
        self.apply(event);
        changed = true;
      }
    }
    self.events = events;

    let follow = self.follow.take();
    let mut reopen = false;
    if let (Some(stream), Some(session_id)) = (&follow, self.selected.clone()) {
      while let Ok(event) = stream.events.try_recv() {
        changed = true;
        if self.handle_follow(&session_id, event) {
          reopen = true;
          break;
        }
      }
    }
    self.follow = follow;
    if reopen {
      changed |= self.reopen_follow();
    }

    let mut search = self.search_rx.take();
    if let Some(receiver) = &search
      && let Ok((seq, result)) = receiver.try_recv()
    {
      if seq == self.search_seq {
        match result {
          Ok(items) => {
            self.search_items = items;
            self.search_error.clear();
          }
          Err(error) => {
            self.search_error = error;
            self.search_items.clear();
          }
        }
      }
      changed = true;
      search = None;
    }
    self.search_rx = search;

    changed
  }

  /// Applies one worker event.
  pub(crate) fn apply(&mut self, event: Event) {
    match event {
      Event::Ready { home } => {
        self.last_error.clear();
        self.conn = Conn::Ready { home };
      }
      Event::Sessions(sessions) => {
        self.last_error.clear();
        self.sessions = sessions;
      }
      Event::AuthRequired(message) => self.conn = Conn::AuthRequired(message),
      Event::Refused(message) => self.conn = Conn::Refused(message),
      Event::Reconnecting(message) => {
        self.last_error = message;
        if !matches!(self.conn, Conn::AuthRequired(_) | Conn::Refused(_)) {
          self.conn = Conn::Connecting;
        }
      }
    }
  }
}

fn arg(name: &str) -> Option<String> {
  let mut args = std::env::args();
  while let Some(value) = args.next() {
    if value == name {
      return args.next();
    }
  }
  None
}

/// Reads the Host URL and token from arguments or the environment.
pub fn connection_config() -> (String, Option<String>) {
  let base = arg("--host")
    .or_else(|| std::env::var("DSH_HOST").ok())
    .unwrap_or_else(|| "http://127.0.0.1:3080".to_owned());
  let base = if base.contains("://") {
    base
  } else {
    format!("http://{base}")
  };
  let token = if std::env::args().any(|arg| arg == "--token-stdin") {
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    Some(line.trim().to_owned())
  } else {
    std::env::var("DSH_TOKEN").ok()
  };
  (base, token)
}

/// Deterministic rows for headless snapshots.
pub fn fixture_sessions() -> Vec<SessionSummary> {
  vec![
    SessionSummary {
      session_id: "ses_alpha_fixture".to_owned(),
      updated_at: NOW_MS_BASE,
      running: true,
      blank: false,
      agent_available: true,
      parent_session_id: None,
      cwd: Some("/work/deepseek-harness".to_owned()),
    },
    SessionSummary {
      session_id: "ses_beta_fixture".to_owned(),
      updated_at: NOW_MS_BASE - 60_000,
      running: false,
      blank: false,
      agent_available: true,
      parent_session_id: None,
      cwd: Some("/work/deepseek-harness".to_owned()),
    },
    SessionSummary {
      session_id: "ses_gamma_fixture".to_owned(),
      updated_at: NOW_MS_BASE - 120_000,
      running: false,
      blank: true,
      agent_available: false,
      parent_session_id: None,
      cwd: None,
    },
  ]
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
    self.selected.as_deref()
  }

  fn transcript(&self, session: &str) -> Option<&Transcript> {
    self
      .transcripts
      .get(session)
      .map(|transcript| &transcript.model)
  }

  session_view::delegate_view_state!(view);
}

/// The scaffold timeline fixture, installed into the transcript map.
pub fn install_fixture(state: &mut DshState) {
  state.selected = Some(SESSION_ID.to_owned());
  state.transcripts.insert(
    SESSION_ID.to_owned(),
    SessionTranscript {
      model: fixture_transcript(),
      ..SessionTranscript::start(SESSION_ID)
    },
  );
}

/// Replays a fixture follow stream through the real fold for the `live` scene.
pub fn install_live_fixture(state: &mut DshState) {
  let session = "ses_live_fixture";
  state.selected = Some(session.to_owned());
  state
    .transcripts
    .insert(session.to_owned(), SessionTranscript::start(session));
  let now = NOW_MS_BASE;
  state.adopt_snapshot(
    vec![serde_json::json!({
      "type": "event",
      "event": {
        "seq": 1,
        "time": now,
        "type": "user/message",
        "data": {
          "id": "msg_live_user",
          "role": "user",
          "source": { "kind": "user" },
          "content": [{ "type": "text", "text": "Explain the retry backoff." }],
        },
      },
    })],
    1,
    false,
    Some(serde_json::json!({
      "revision": 2,
      "activeAttempt": {
        "attemptId": "msg_live_attempt",
        "startedAfterSeq": 1,
        "turn": 1,
        "step": 1,
        "nextIndex": 2,
        "stream": [{
          "type": "text-chunks",
          "time0": now,
          "index": 0,
          "dt": [1, 1],
          "texts": ["The backoff doubles ", "from 250 ms ", "up to 10 s."],
        }],
      },
    })),
  );
  let actions = state
    .transcript_mut(session)
    .live
    .accept(&serde_json::json!({
      "type": "chunk",
      "attemptId": "msg_live_attempt",
      "revision": 3,
      "index": 2,
      "time": now + 10,
      "chunk": { "type": "text-delta", "index": 0, "text": " Only a revoked cookie halts." },
    }));
  for action in actions {
    state.run_action(session, action);
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use opencode_kit::model::{Message, Part};
  use serde_json::{Value, json};
  use std::sync::mpsc::channel;

  const SESSION: &str = "ses_live_test";

  fn state() -> DshState {
    let mut state = DshState::fresh();
    state.selected = Some(SESSION.to_owned());
    state
      .transcripts
      .insert(SESSION.to_owned(), SessionTranscript::start(SESSION));
    state
  }

  fn rendered(state: &DshState) -> String {
    let Some(transcript) = state.selected_transcript() else {
      return String::new();
    };
    let mut out = String::new();
    for message in &transcript.messages {
      match message {
        Message::User { text, .. } => out.push_str(&format!("{text}\n")),
        Message::Assistant(assistant) => {
          for part in assistant.parts.iter() {
            if let Part::Text { text } = part {
              out.push_str(&format!("{text}\n"));
            }
          }
        }
        _ => {}
      }
    }
    out
  }

  fn user_event() -> Value {
    json!({
      "type": "event",
      "event": {
        "seq": 1,
        "time": NOW_MS_BASE,
        "type": "user/message",
        "data": {
          "id": "msg_user",
          "role": "user",
          "source": { "kind": "user" },
          "content": [{ "type": "text", "text": "Explain the retry backoff." }],
        },
      },
    })
  }

  fn baseline() -> Value {
    json!({
      "revision": 2,
      "activeAttempt": {
        "attemptId": "attempt-live",
        "startedAfterSeq": 1,
        "turn": 1,
        "step": 1,
        "nextIndex": 2,
        "stream": [{
          "type": "text-chunks",
          "time0": NOW_MS_BASE,
          "index": 0,
          "dt": [1, 1],
          "texts": ["The backoff doubles ", "from 250 ms ", "up to 10 s."],
        }],
      },
    })
  }

  fn chunk_frame(revision: u64, index: u64, text: &str) -> Value {
    json!({
      "type": "chunk",
      "attemptId": "attempt-live",
      "revision": revision,
      "index": index,
      "time": NOW_MS_BASE + 10,
      "chunk": { "type": "text-delta", "index": 0, "text": text },
    })
  }

  fn snapshot(state: &mut DshState) {
    let opened = state.handle_follow(
      SESSION,
      FollowEvent::Snapshot {
        records: vec![user_event()],
        cursor: 1,
        has_more: false,
        baseline: Some(baseline()),
      },
    );
    assert!(!opened, "a valid snapshot needs no reopen");
  }

  #[test]
  fn snapshot_and_live_chunk_render_through_the_adapter() {
    let mut state = state();
    snapshot(&mut state);
    let text = rendered(&state);
    assert!(text.contains("Explain the retry backoff."), "{text}");
    assert!(text.contains("The backoff doubles from 250 ms "), "{text}");

    let opened = state.handle_follow(
      SESSION,
      FollowEvent::Frame {
        frame: chunk_frame(3, 2, " Only a revoked cookie halts."),
      },
    );
    assert!(!opened);
    assert!(
      rendered(&state).contains("The backoff doubles from 250 ms  Only a revoked cookie halts."),
      "{}",
      rendered(&state)
    );
  }

  #[test]
  fn settlement_is_staged_until_its_end_frame() {
    let mut state = state();
    snapshot(&mut state);
    state.handle_follow(
      SESSION,
      FollowEvent::Frame {
        frame: chunk_frame(3, 2, " Only a revoked cookie halts."),
      },
    );
    let settlement = json!({
      "seq": 2,
      "time": NOW_MS_BASE + 20,
      "type": "assistant/message",
      "data": {
        "turn": 1,
        "step": 1,
        "message": {
          "id": "msg_durable",
          "role": "assistant",
          "source": { "kind": "model" },
          "content": [{ "type": "text", "text": "The backoff doubles from 250 ms up to 10 s. Only a revoked cookie halts." }],
        },
      },
    });
    assert!(!state.handle_follow(SESSION, FollowEvent::Entry { event: settlement }));
    // The durable entry is staged: the streaming text is unchanged until the end frame.
    assert!(
      rendered(&state).contains("Only a revoked cookie halts."),
      "{}",
      rendered(&state)
    );
    assert!(
      !rendered(&state).contains("up to 10 s."),
      "settlement rendered before its end frame: {}",
      rendered(&state)
    );

    let end = json!({
      "type": "end",
      "attemptId": "attempt-live",
      "revision": 4,
      "index": 3,
      "outcome": { "kind": "committed", "eventType": "assistant/message", "seq": 2 },
    });
    assert!(!state.handle_follow(SESSION, FollowEvent::Frame { frame: end }));
    let text = rendered(&state);
    assert!(text.contains("up to 10 s."), "{text}");
    assert!(text.contains("Only a revoked cookie halts."), "{text}");
  }

  #[test]
  fn abandoned_attempt_reopens_for_a_clean_baseline() {
    let mut state = state();
    snapshot(&mut state);
    state.handle_follow(
      SESSION,
      FollowEvent::Frame {
        frame: chunk_frame(3, 2, "partial"),
      },
    );
    let end = json!({
      "type": "end",
      "attemptId": "attempt-live",
      "revision": 4,
      "index": 3,
      "outcome": { "kind": "abandoned" },
    });
    assert!(state.handle_follow(SESSION, FollowEvent::Frame { frame: end }));
  }

  #[test]
  fn revision_gap_reopens_without_rendering() {
    let mut state = state();
    snapshot(&mut state);
    let before = rendered(&state);
    let opened = state.handle_follow(
      SESSION,
      FollowEvent::Frame {
        frame: chunk_frame(9, 2, "never rendered"),
      },
    );
    assert!(opened);
    assert_eq!(rendered(&state), before);
  }

  #[test]
  fn durable_gap_reopens() {
    let mut state = state();
    snapshot(&mut state);
    let event = json!({
      "seq": 4,
      "time": NOW_MS_BASE,
      "type": "user/message",
      "data": {
        "id": "msg_gap",
        "role": "user",
        "source": { "kind": "user" },
        "content": [{ "type": "text", "text": "lost" }],
      },
    });
    assert!(state.handle_follow(SESSION, FollowEvent::Entry { event }));
  }

  fn step_end(seq: u64) -> serde_json::Value {
    json!({
      "type": "event",
      "event": { "seq": seq, "time": NOW_MS_BASE, "type": "step/end", "data": { "turn": 1, "step": 1 } },
    })
  }

  #[test]
  fn rebuilt_snapshot_ignores_the_previous_step_identity() {
    let mut state = state();
    snapshot(&mut state);
    let records = vec![
      user_event(),
      json!({
        "type": "event",
        "event": {
          "seq": 2,
          "time": NOW_MS_BASE,
          "type": "assistant/attempt",
          "data": { "turn": 1, "step": 1, "stream": [] },
        },
      }),
      step_end(3),
    ];
    let opened = state.handle_follow(
      SESSION,
      FollowEvent::Snapshot {
        records,
        cursor: 3,
        has_more: false,
        baseline: None,
      },
    );
    assert!(!opened);
    let text = rendered(&state);
    assert!(text.contains("Explain the retry backoff."), "{text}");
    assert!(!text.contains("Only a revoked cookie halts"), "{text}");
    assert_eq!(
      state.transcripts[SESSION].dropped, 0,
      "a stale step identity must not be applied to the rebuilt transcript"
    );
  }

  #[test]
  fn retried_attempt_restarts_ordinals_and_opens_on_an_empty_delta() {
    let mut state = state();
    snapshot(&mut state);
    state.handle_follow(
      SESSION,
      FollowEvent::Frame {
        frame: chunk_frame(3, 2, "draft"),
      },
    );
    let settlement = json!({
      "seq": 2,
      "time": NOW_MS_BASE + 20,
      "type": "assistant/message",
      "surfaceOp": "append",
      "data": {
        "turn": 1,
        "step": 1,
        "message": {
          "id": "msg_first",
          "role": "assistant",
          "source": { "kind": "model" },
          "content": [{ "type": "text", "text": "first" }],
        },
      },
    });
    state.handle_follow(SESSION, FollowEvent::Entry { event: settlement });
    state.handle_follow(
      SESSION,
      FollowEvent::Frame {
        frame: json!({
          "type": "end",
          "attemptId": "attempt-live",
          "revision": 4,
          "index": 3,
          "outcome": { "kind": "committed", "eventType": "assistant/message", "seq": 2 },
        }),
      },
    );
    state.handle_follow(
      SESSION,
      FollowEvent::Frame {
        frame: json!({
          "type": "start",
          "attemptId": "attempt-2",
          "revision": 5,
          "startedAfterSeq": 2,
          "turn": 2,
          "step": 1,
        }),
      },
    );
    state.handle_follow(
      SESSION,
      FollowEvent::Frame {
        frame: json!({
          "type": "chunk",
          "attemptId": "attempt-2",
          "revision": 6,
          "index": 0,
          "time": NOW_MS_BASE + 30,
          "chunk": { "type": "text-delta", "index": 0, "text": "" },
        }),
      },
    );
    state.handle_follow(
      SESSION,
      FollowEvent::Frame {
        frame: json!({
          "type": "chunk",
          "attemptId": "attempt-2",
          "revision": 7,
          "index": 1,
          "time": NOW_MS_BASE + 31,
          "chunk": { "type": "text-delta", "index": 0, "text": "retry text" },
        }),
      },
    );
    let text = rendered(&state);
    assert!(text.contains("retry text"), "{text}");
    assert_eq!(state.transcripts[SESSION].dropped, 0);
  }

  #[test]
  fn settlement_replaces_the_streaming_message_in_place() {
    let mut state = state();
    snapshot(&mut state);
    state.handle_follow(
      SESSION,
      FollowEvent::Frame {
        frame: chunk_frame(3, 2, "draft"),
      },
    );
    let settlement = json!({
      "seq": 2,
      "time": NOW_MS_BASE + 20,
      "type": "assistant/message",
      "surfaceOp": "append",
      "data": {
        "turn": 1,
        "step": 1,
        "message": {
          "id": "msg_durable",
          "role": "assistant",
          "source": { "kind": "model" },
          "content": [{ "type": "text", "text": "settled" }],
        },
      },
    });
    state.handle_follow(SESSION, FollowEvent::Entry { event: settlement });
    state.handle_follow(
      SESSION,
      FollowEvent::Frame {
        frame: json!({
          "type": "end",
          "attemptId": "attempt-live",
          "revision": 4,
          "index": 3,
          "outcome": { "kind": "committed", "eventType": "assistant/message", "seq": 2 },
        }),
      },
    );
    let assistant = state
      .selected_transcript()
      .expect("transcript")
      .messages
      .iter()
      .filter(|message| matches!(message, Message::Assistant(_)))
      .count();
    assert_eq!(assistant, 1, "the settlement reuses the streaming message");
    assert_eq!(rendered(&state), "Explain the retry backoff.\nsettled\n");
  }

  #[test]
  fn edited_settlement_renders_without_staging() {
    let mut state = state();
    snapshot(&mut state);
    let edited = json!({
      "seq": 2,
      "time": NOW_MS_BASE + 20,
      "type": "assistant/message",
      "surfaceOp": "replace",
      "data": {
        "turn": 1,
        "step": 1,
        "message": {
          "id": "msg_edited",
          "role": "assistant",
          "source": { "kind": "model" },
          "content": [{ "type": "text", "text": "edited" }],
        },
      },
    });
    assert!(!state.handle_follow(SESSION, FollowEvent::Entry { event: edited }));
    assert!(rendered(&state).contains("edited"), "{}", rendered(&state));
  }

  #[test]
  fn reopen_budget_bounds_a_failing_stream() {
    let mut state = state();
    state.follow = Some(follow::open(
      Config {
        base: "http://127.0.0.1:1".to_owned(),
        token: "unused".to_owned(),
      },
      SESSION.to_owned(),
      std::sync::Arc::new(|| {}),
      None,
    ));
    state.reopen_attempts = REOPEN_LIMIT;
    assert!(state.handle_follow(SESSION, FollowEvent::Closed));
    assert!(state.reopen_follow());
    assert!(state.follow_error.contains("select the session again"));
    assert_eq!(state.reopen_attempts, REOPEN_LIMIT);
    assert!(
      state.follow.is_none(),
      "the dead stream must not stay attached"
    );
  }

  #[test]
  fn selecting_the_dead_session_retries() {
    let mut state = state();
    state.reopen_attempts = REOPEN_LIMIT;
    assert!(state.reopen_follow());
    assert!(state.follow_error.contains("select the session again"));
    state.select(SESSION);
    assert_eq!(state.reopen_attempts, 0);
    assert!(state.follow_error.is_empty());
  }

  #[test]
  fn superseded_search_result_is_dropped() {
    let mut state = state();
    state.search_seq = 2;
    let (tx, rx) = channel();
    tx.send((
      1,
      Ok(vec![SessionSearchItem {
        session_id: "stale".to_owned(),
        snippet: "old".to_owned(),
      }]),
    ))
    .unwrap();
    state.search_rx = Some(rx);
    state.poll_network();
    assert!(state.search_items.is_empty());

    let (tx, rx) = channel();
    tx.send((
      2,
      Ok(vec![SessionSearchItem {
        session_id: "fresh".to_owned(),
        snippet: "new".to_owned(),
      }]),
    ))
    .unwrap();
    state.search_rx = Some(rx);
    state.poll_network();
    assert_eq!(state.search_items.len(), 1);
    assert_eq!(state.search_items[0].session_id, "fresh");
  }
}

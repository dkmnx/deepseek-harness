//! DSH host state, transport events, and the reused `session-view` contract.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;

use opencode_feature_panels::{
  PanelRegistration, PanelSessionCtx, PanelTabDesc, PanelViewCtx, PanelsHost, SessionPane,
  SideState,
};
use opencode_kit::model::{Attachment, Pending, Transcript};
use rune::{TextEdit, TextStyle, text_input};
use rune_knobs::Knobs;
use serde_json::Value;
use session_view::composer::ComposerHost;
use session_view::dock::{Dock, DockHost};
use session_view::palette::Pal;
use session_view::{TimelineHost, ViewState};

use crate::NOW_MS_BASE;
use crate::assistant_stream::{Action, LiveTail};
use crate::changes::{self, ChangesSummary, FileDiff};
use crate::interaction::{self, Interaction};
use crate::job::{self, JobRow};
use crate::model::adapter::{self, SESSION_ID, fixture_transcript};
use crate::session::{SessionSearchItem, SessionSummary};
use crate::settings::{self, Settings};
use crate::transport::follow::{self, Follow, FollowEvent};
use crate::transport::stream::{self, StreamEvent};
use crate::transport::{self, Config, Event};

/// Panel plugin id for the DSH subagent list.
pub const SUBAGENTS_PLUGIN: &str = "dsh-subagents";
/// Panel plugin id for the DSH background-job list.
pub const JOBS_PLUGIN: &str = "dsh-jobs";
/// Panel plugin id for the DSH settings list.
pub const SETTINGS_PLUGIN: &str = "dsh-settings";
/// Panel plugin id for the DSH workspace-changes list.
pub const CHANGES_PLUGIN: &str = "dsh-changes";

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
  /// The bundled sidecar could not start.
  Failed(String),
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
      Self::Failed(_) => "Host failed",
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

/// One file upload still in flight.
pub struct Uploading {
  /// Upload identity used by the cancel hook.
  pub id: String,
  /// Display name shown on the chip.
  pub name: String,
}

/// Result of one file upload worker.
pub struct UploadDone {
  /// Upload identity.
  pub id: String,
  /// Session the upload was started for.
  pub session: String,
  /// Display name.
  pub name: String,
  /// Media type guessed from the file name.
  pub mime: String,
  /// File bytes kept for the composer chip.
  pub bytes: Arc<[u8]>,
  /// Host receipt id, or the failure text.
  pub result: Result<String, String>,
}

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
  pub(crate) shared: Option<transport::Shared>,
  pub(crate) selected: Option<String>,
  pub(crate) transcripts: HashMap<String, SessionTranscript>,
  pub(crate) follow: Option<Follow>,
  /// Shell repaint signal, handed to every follow worker.
  pub(crate) wake: Option<rune::Waker>,
  /// Bundled `dsh web` sidecar started when no host was provisioned.
  pub(crate) sidecar: Option<crate::sidecar::Sidecar>,
  pub(crate) sidecar_rx: Option<Receiver<crate::sidecar::StartupResult>>,
  /// Whether the current generation delivered a session list.
  pub(crate) sessions_loaded: bool,
  /// Reopen attempts since the stream last delivered something.
  pub(crate) reopen_attempts: u32,
  /// Follow-stream failure shown beside the connection status.
  pub(crate) follow_error: String,
  /// Composer drafts per Session; memory-only.
  pub(crate) drafts: HashMap<String, TextEdit>,
  /// Draft handed to the composer while no Session is selected.
  pub(crate) empty_draft: TextEdit,
  /// Session with a prompt awaiting its host reply.
  pub(crate) send_in_flight: Option<String>,
  /// Text of the prompt in flight, cleared from the draft only on acceptance.
  pub(crate) sent_text: String,
  /// Composer failure shown beside the draft.
  pub(crate) send_error: String,
  /// Number of attachments the in-flight prompt carried.
  pub(crate) sent_receipts: usize,
  /// Process nonce mixed into client-minted request ids so a restart cannot collide.
  pub(crate) nonce: u128,
  pub(crate) prompt_tx: Sender<Result<(), transport::RpcError>>,
  pub(crate) prompt_rx: Receiver<Result<(), transport::RpcError>>,
  /// Client-minted prompt identity counter.
  pub(crate) request_seq: u64,
  /// Pending Host waterfalls in arrival order.
  pub(crate) interactions: Vec<Interaction>,
  /// Reused dock state.
  pub(crate) dock: Dock,
  /// Dock face shown on the previous frame, for `dock::morph`.
  pub(crate) dock_shown: Option<String>,
  /// Uploaded files attached to the next prompt, per Session.
  pub(crate) attachments: HashMap<String, Vec<Attachment>>,
  /// Host receipt for each attachment, in the same order.
  pub(crate) receipts: HashMap<String, Vec<Option<String>>>,
  /// Uploads still in flight, per Session.
  pub(crate) uploading: HashMap<String, Vec<Uploading>>,
  pub(crate) upload_tx: Sender<UploadDone>,
  pub(crate) upload_rx: Receiver<UploadDone>,
  pub(crate) reply_tx: Sender<(String, Result<(), transport::RpcError>)>,
  pub(crate) reply_rx: Receiver<(String, Result<(), transport::RpcError>)>,
  pub(crate) cancel_tx: Sender<Result<(), transport::RpcError>>,
  pub(crate) cancel_rx: Receiver<Result<(), transport::RpcError>>,
  pub(crate) search_seq: u64,
  pub(crate) search_rx: Option<Receiver<SearchResult>>,
  pub(crate) search_items: Vec<SessionSearchItem>,
  pub(crate) search_error: String,
  pub(crate) knobs: Knobs,
  pub(crate) clock: f64,
  pub(crate) now_ms: i64,
  pub(crate) view: ViewState,
  pub(crate) side: rune::Tracked<SideState>,
  /// Background jobs visible to the selected Session.
  pub(crate) jobs: Vec<JobRow>,
  pub(crate) jobs_stream: Option<stream::Stream>,
  pub(crate) jobs_opened_at: f64,
  pub(crate) jobs_error: String,
  /// Session whose jobs tab was already opened automatically.
  pub(crate) jobs_tab_session: Option<String>,
  pub(crate) jobs_tx: Sender<Result<(), transport::RpcError>>,
  pub(crate) jobs_rx: Receiver<Result<(), transport::RpcError>>,
  /// Settings namespaces from `settings/describe`, when loaded.
  pub(crate) settings: Option<Settings>,
  pub(crate) settings_error: String,
  pub(crate) settings_selected: Option<String>,
  pub(crate) settings_tx: Sender<Result<Value, transport::RpcError>>,
  pub(crate) settings_rx: Receiver<Result<Value, transport::RpcError>>,
  pub(crate) settings_edit: TextEdit,
  pub(crate) settings_editing: bool,
  pub(crate) settings_write_tx: Sender<Result<Value, transport::RpcError>>,
  pub(crate) settings_write_rx: Receiver<Result<Value, transport::RpcError>>,
  pub(crate) model_tx: Sender<Result<Value, transport::RpcError>>,
  pub(crate) model_rx: Receiver<Result<Value, transport::RpcError>>,
  pub(crate) settings_notice: String,
  /// Turn -> sequence of each `workspace/changes` event seen in the log.
  pub(crate) changes_events: BTreeMap<i64, u64>,
  pub(crate) changes: Option<ChangesSummary>,
  pub(crate) changes_selected: Option<usize>,
  pub(crate) changes_diff: Option<FileDiff>,
  pub(crate) changes_error: String,
  pub(crate) changes_summary_tx: Sender<Result<Value, String>>,
  pub(crate) changes_summary_rx: Receiver<Result<Value, String>>,
  pub(crate) changes_diff_tx: Sender<Result<Value, String>>,
  pub(crate) changes_diff_rx: Receiver<Result<Value, String>>,
  /// Session whose summary was requested, to drop a late reply after a switch.
  pub(crate) changes_summary_for: Option<String>,
  /// Session and file whose comparison was requested.
  pub(crate) changes_diff_for: Option<(String, usize)>,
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
    let (prompt_tx, prompt_rx) = channel();
    let (upload_tx, upload_rx) = channel();
    let (reply_tx, reply_rx) = channel();
    let (cancel_tx, cancel_rx) = channel();
    let (jobs_tx, jobs_rx) = channel();
    let (settings_tx, settings_rx) = channel();
    let (settings_write_tx, settings_write_rx) = channel();
    let (model_tx, model_rx) = channel();
    let (changes_summary_tx, changes_summary_rx) = channel();
    let (changes_diff_tx, changes_diff_rx) = channel();
    Self {
      conn: Conn::Disconnected,
      last_error: String::new(),
      sessions: Vec::new(),
      filter: TextEdit::new(""),
      events: None,
      pending: None,
      config: None,
      shared: None,
      selected: None,
      transcripts: HashMap::new(),
      follow: None,
      wake: None,
      sidecar: None,
      sidecar_rx: None,
      sessions_loaded: false,
      reopen_attempts: 0,
      follow_error: String::new(),
      drafts: HashMap::new(),
      empty_draft: TextEdit::new(""),
      send_in_flight: None,
      sent_text: String::new(),
      send_error: String::new(),
      sent_receipts: 0,
      nonce: process_nonce(),
      prompt_tx,
      prompt_rx,
      request_seq: 0,
      interactions: Vec::new(),
      dock: Dock::default(),
      dock_shown: None,
      attachments: HashMap::new(),
      receipts: HashMap::new(),
      uploading: HashMap::new(),
      upload_tx,
      upload_rx,
      reply_tx,
      reply_rx,
      cancel_tx,
      cancel_rx,
      search_seq: 0,
      search_rx: None,
      search_items: Vec::new(),
      search_error: String::new(),
      knobs: Knobs::default(),
      clock: 0.0,
      now_ms: NOW_MS_BASE,
      view: ViewState::default(),
      side: rune::Tracked::new(SideState::default()),
      jobs: Vec::new(),
      jobs_stream: None,
      jobs_opened_at: 0.0,
      jobs_error: String::new(),
      jobs_tab_session: None,
      jobs_tx,
      jobs_rx,
      settings: None,
      settings_error: String::new(),
      settings_selected: None,
      settings_tx,
      settings_rx,
      settings_edit: TextEdit::new(""),
      settings_editing: false,
      settings_write_tx,
      settings_write_rx,
      model_tx,
      model_rx,
      settings_notice: String::new(),
      changes_events: BTreeMap::new(),
      changes: None,
      changes_selected: None,
      changes_diff: None,
      changes_error: String::new(),
      changes_summary_tx,
      changes_summary_rx,
      changes_diff_tx,
      changes_diff_rx,
      changes_summary_for: None,
      changes_diff_for: None,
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
    } else if pending.is_some() || crate::sidecar::locate().is_some() {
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
      let connection = transport::spawn(config, wake);
      self.events = Some(connection.events);
      self.shared = Some(connection.shared);
      return;
    }
    // No host was provisioned, so start the bundled sidecar and wait for its startup line.
    if let Some(path) = crate::sidecar::locate() {
      self.start_sidecar(path);
    }
  }

  /// Starts the sidecar at `path` and keeps its handle for shutdown.
  pub(crate) fn start_sidecar(&mut self, path: PathBuf) {
    let (sidecar, rx) = crate::sidecar::spawn(&path);
    self.sidecar = Some(sidecar);
    self.sidecar_rx = Some(rx);
    self.conn = Conn::Connecting;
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
    self.jobs.clear();
    self.jobs_stream = None;
    self.jobs_error.clear();
    self.jobs_tab_session = None;
    self.changes_events.clear();
    self.changes = None;
    self.changes_selected = None;
    self.changes_diff = None;
    self.changes_error.clear();
    self.open_follow(None);
    self.open_subagents_tab(session_id);
  }

  /// Subagent Sessions whose direct parent is `session_id`, newest first.
  pub fn children_of(&self, session_id: &str) -> Vec<&SessionSummary> {
    let mut children: Vec<&SessionSummary> = self
      .sessions
      .iter()
      .filter(|summary| summary.parent_session_id.as_deref() == Some(session_id))
      .collect();
    children.sort_by_key(|summary| std::cmp::Reverse(summary.updated_at));
    children
  }

  /// Opens the subagent tab for a Session that has children.
  fn open_subagents_tab(&mut self, session_id: &str) {
    if self.children_of(session_id).is_empty() {
      return;
    }
    let key = format!("{SUBAGENTS_PLUGIN}:{session_id}");
    opencode_feature_panels::state::open_side_tab_for_session(
      self, session_id, &key, None, false, false,
    );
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
    let (Some(config), Some(shared)) = (self.config.clone(), self.shared.clone()) else {
      self.search_error = "no host connection".to_owned();
      return;
    };
    let seq = self.search_seq;
    let (tx, rx) = channel();
    self.search_rx = Some(rx);
    thread::spawn(move || {
      let result = transport::search_sessions(&shared, &config.base, &query);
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
    if kind == "workspace/changes" && turn > 0 {
      self.changes_events.insert(turn as i64, seq);
    }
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

  /// The draft of the selected Session, or the shared empty draft.
  fn draft(&self) -> &TextEdit {
    self
      .selected
      .as_ref()
      .and_then(|session| self.drafts.get(session))
      .unwrap_or(&self.empty_draft)
  }

  fn draft_mut(&mut self) -> &mut TextEdit {
    match self.selected.clone() {
      Some(session) => self
        .drafts
        .entry(session)
        .or_insert_with(|| TextEdit::new("")),
      None => &mut self.empty_draft,
    }
  }

  fn uploading_for(&self, session: &str) -> bool {
    self
      .uploading
      .get(session)
      .is_some_and(|items| !items.is_empty())
  }

  /// Whether a prompt can be sent now.
  fn can_send(&self) -> bool {
    matches!(self.conn, Conn::Ready { .. })
      && self
        .selected
        .as_deref()
        .is_some_and(|session| !self.uploading_for(session))
      && self.send_in_flight.is_none()
  }

  /// Sends the selected Session's draft and uploaded attachments as one prompt.
  fn try_send_prompt(&mut self) {
    if !self.can_send() {
      return;
    }
    let Some(session) = self.selected.clone() else {
      return;
    };
    let text = self.draft().text.trim().to_owned();
    let receipts: Option<Vec<String>> = self
      .receipts
      .get(&session)
      .map(|items| items.iter().cloned().collect::<Option<Vec<_>>>())
      .unwrap_or_else(|| Some(Vec::new()));
    let Some(receipts) = receipts else {
      self.send_error = "wait for the upload to finish".to_owned();
      return;
    };
    if text.is_empty() && receipts.is_empty() {
      return;
    }
    let (Some(config), Some(shared)) = (self.config.clone(), self.shared.clone()) else {
      self.send_error = "not connected".to_owned();
      return;
    };
    let mut content = Vec::new();
    if !text.is_empty() {
      content.push(serde_json::json!({ "type": "text", "text": text }));
    }
    for receipt in &receipts {
      content.push(serde_json::json!({ "type": "file", "receiptId": receipt }));
    }
    self.request_seq += 1;
    // The Host drops a prompt whose `requestId` matches an earlier accepted prompt in the Session
    // log, so the id carries a per-run nonce.
    let request_id = format!("rune-{:x}-{}", self.nonce, self.request_seq);
    let tx = self.prompt_tx.clone();
    let wake = self.wake.clone();
    self.send_in_flight = Some(session.clone());
    self.sent_text = self.draft().text.clone();
    self.sent_receipts = receipts.len();
    self.send_error.clear();
    thread::spawn(move || {
      let result = transport::prompt(
        &shared,
        &config.base,
        &request_id,
        &session,
        Value::Array(content),
      );
      let _ = tx.send(result);
      if let Some(wake) = wake {
        (wake)();
      }
    });
  }

  /// Starts an upload worker for one picked file.
  fn start_upload(&mut self, path: PathBuf) {
    let Some(name) = path
      .file_name()
      .and_then(|name| name.to_str())
      .map(str::to_owned)
    else {
      self.send_error = "the file has no name".to_owned();
      return;
    };
    let (Some(session), Some(config), Some(shared)) = (
      self.selected.clone(),
      self.config.clone(),
      self.shared.clone(),
    ) else {
      self.send_error = "select a session before attaching a file".to_owned();
      return;
    };
    self.request_seq += 1;
    let id = format!("upload-{}", self.request_seq);
    self
      .uploading
      .entry(session.clone())
      .or_default()
      .push(Uploading {
        id: id.clone(),
        name: name.clone(),
      });
    let tx = self.upload_tx.clone();
    let wake = self.wake.clone();
    thread::spawn(move || {
      let result = match std::fs::read(&path) {
        Ok(bytes) => {
          let result = transport::upload(&shared, &config.base, &session, &name, &bytes);
          (bytes, result)
        }
        Err(error) => (Vec::new(), Err(format!("cannot read the file: {error}"))),
      };
      let _ = tx.send(UploadDone {
        id,
        session,
        mime: mime_for(&name),
        name,
        bytes: Arc::from(result.0),
        result: result.1,
      });
      if let Some(wake) = wake {
        (wake)();
      }
    });
  }

  /// Sends one `$events/result` reply for `event_id`.
  fn send_outcome(&mut self, event_id: &str, outcome: Value) -> Result<(), String> {
    let (Some(config), Some(shared)) = (self.config.clone(), self.shared.clone()) else {
      return Err("not connected".to_owned());
    };
    let Some(client_id) = shared.client_id().filter(|id| !id.is_empty()) else {
      return Err("the event stream is not ready".to_owned());
    };
    let tx = self.reply_tx.clone();
    let wake = self.wake.clone();
    let id = event_id.to_owned();
    thread::spawn(move || {
      let result = transport::answer_event(&shared, &config.base, &client_id, &id, outcome);
      let _ = tx.send((id, result));
      if let Some(wake) = wake {
        (wake)();
      }
    });
    Ok(())
  }

  /// Answers one queued waterfall; `None` suppresses the reply.
  fn reply(&mut self, id: &str, outcome: Option<Value>) {
    let Some(outcome) = outcome else {
      return;
    };
    let Some(index) = self.interactions.iter().position(|item| item.id == id) else {
      return;
    };
    if self.interactions[index].responding {
      return;
    }
    self.interactions[index].responding = true;
    if let Err(error) = self.send_outcome(id, outcome) {
      if let Some(item) = self.interactions.iter_mut().find(|item| item.id == id) {
        item.responding = false;
      }
      self.follow_error = error;
    }
  }

  /// Drops one pending waterfall and its dock form state.
  fn drop_interaction(&mut self, id: &str) {
    self.interactions.retain(|item| item.id != id);
    self.dock.forget(id);
  }

  /// Delegates the permission the dock is showing to the next answerer.
  pub fn delegate_shown(&mut self) {
    if let Some(pending) = session_view::dock::permission::asked(self) {
      let id = pending.id().to_owned();
      self.reply(&id, Some(interaction::next_outcome()));
    }
  }

  /// Applies composer, upload, reply, and cancel worker results.
  fn poll_composer(&mut self) -> bool {
    let mut changed = false;

    while let Ok(result) = self.prompt_rx.try_recv() {
      changed = true;
      let Some(session) = self.send_in_flight.take() else {
        continue;
      };
      match result {
        Ok(()) => {
          if let Some(draft) = self.drafts.get_mut(&session)
            && let Some(rest) = draft.text.strip_prefix(&self.sent_text)
          {
            draft.text = rest.trim_start().to_owned();
          }
          let sent = self.sent_receipts;
          if let Some(list) = self.attachments.get_mut(&session)
            && sent <= list.len()
          {
            list.drain(..sent);
          }
          if let Some(list) = self.receipts.get_mut(&session)
            && sent <= list.len()
          {
            list.drain(..sent);
          }
          self.sent_text.clear();
          self.sent_receipts = 0;
          self.send_error.clear();
        }
        Err(error) => self.send_error = error.to_string(),
      }
    }

    while let Ok(done) = self.upload_rx.try_recv() {
      changed = true;
      let still_wanted = self.uploading.get_mut(&done.session).is_some_and(|items| {
        let before = items.len();
        items.retain(|item| item.id != done.id);
        items.len() != before
      });
      if !still_wanted {
        // The user cancelled this upload, so a late receipt must not attach.
        continue;
      }
      match done.result {
        Ok(receipt) => {
          self
            .attachments
            .entry(done.session.clone())
            .or_default()
            .push(Attachment {
              mime: done.mime,
              name: done.name,
              bytes: done.bytes,
              media: None,
            });
          self
            .receipts
            .entry(done.session)
            .or_default()
            .push(Some(receipt));
          self.send_error.clear();
        }
        Err(error) => self.send_error = error,
      }
    }

    while let Ok((id, result)) = self.reply_rx.try_recv() {
      changed = true;
      match result {
        Ok(()) => {
          self.drop_interaction(&id);
          self.follow_error.clear();
        }
        Err(error) => {
          if let Some(item) = self.interactions.iter_mut().find(|item| item.id == id) {
            item.responding = false;
          }
          self.follow_error = error.to_string();
        }
      }
    }

    while let Ok(result) = self.cancel_rx.try_recv() {
      changed = true;
      if let Err(error) = result {
        self.send_error = error.to_string();
      }
    }

    changed
  }

  /// Opens the `job/list` stream for the selected Session.
  fn open_jobs_stream(&mut self) {
    let (Some(config), Some(wake), Some(session)) = (
      self.config.clone(),
      self.wake.clone(),
      self.selected.clone(),
    ) else {
      return;
    };
    let payload = serde_json::json!({ "args": { "request": { "sessionId": session } } });
    self.jobs_stream = Some(stream::open(config, "job/list".to_owned(), payload, wake));
  }

  /// Applies one `job/list` frame; returns whether the rows changed.
  fn apply_jobs_frame(&mut self, value: &Value) -> bool {
    let Some(rows) = job::parse_frame(value) else {
      return false;
    };
    self.jobs = rows;
    if !self.jobs.is_empty() {
      let Some(session) = self.selected.clone() else {
        return true;
      };
      if self.jobs_tab_session.as_deref() != Some(session.as_str()) {
        self.jobs_tab_session = Some(session.clone());
        let key = format!("{JOBS_PLUGIN}:{session}");
        opencode_feature_panels::state::open_side_tab_for_session(
          self, &session, &key, None, false, false,
        );
      }
    }
    true
  }

  /// Stops one background job on the human's behalf.
  pub fn kill_job(&mut self, job_id: &str) {
    let (Some(session), Some(config), Some(shared)) = (
      self.selected.clone(),
      self.config.clone(),
      self.shared.clone(),
    ) else {
      self.jobs_error = "not connected".to_owned();
      return;
    };
    let tx = self.jobs_tx.clone();
    let wake = self.wake.clone();
    let id = job_id.to_owned();
    thread::spawn(move || {
      let result = transport::kill_job(&shared, &config.base, &session, &id);
      let _ = tx.send(result);
      if let Some(wake) = wake {
        (wake)();
      }
    });
  }

  /// Drains the job stream and kill results; returns whether anything changed.
  fn poll_jobs(&mut self) -> bool {
    let mut changed = false;
    while let Ok(result) = self.jobs_rx.try_recv() {
      changed = true;
      match result {
        Ok(()) => self.jobs_error.clear(),
        Err(error) => self.jobs_error = error.to_string(),
      }
    }
    if !matches!(self.conn, Conn::Ready { .. }) || self.selected.is_none() {
      return changed;
    }
    if self.jobs_stream.is_none() && self.clock >= self.jobs_opened_at + 1.0 {
      self.jobs_opened_at = self.clock;
      self.open_jobs_stream();
    }
    let mut events = Vec::new();
    if let Some(stream) = &self.jobs_stream {
      while let Ok(event) = stream.events.try_recv() {
        events.push(event);
      }
    }
    for event in events {
      changed = true;
      match event {
        StreamEvent::Item(value) => {
          self.apply_jobs_frame(&value);
        }
        StreamEvent::Closed => {
          self.jobs_stream = None;
          break;
        }
      }
    }
    changed
  }

  /// Opens the Settings tab and loads the namespaces.
  pub fn open_settings_panel(&mut self) {
    let Some(session) = self.selected.clone() else {
      self.settings_error = "select a session first".to_owned();
      return;
    };
    let key = format!("{SETTINGS_PLUGIN}:{session}");
    opencode_feature_panels::state::open_side_tab_for_session(
      self, &session, &key, None, false, false,
    );
    self.refresh_settings();
  }

  /// Re-reads every settings namespace.
  pub fn refresh_settings(&mut self) {
    let (Some(config), Some(shared)) = (self.config.clone(), self.shared.clone()) else {
      self.settings_error = "not connected".to_owned();
      return;
    };
    let tx = self.settings_tx.clone();
    let wake = self.wake.clone();
    self.settings_error.clear();
    thread::spawn(move || {
      let result = transport::settings_describe(&shared, &config.base);
      let _ = tx.send(result);
      if let Some(wake) = wake {
        (wake)();
      }
    });
  }

  /// Applies one `settings/describe` reply.
  fn apply_settings(&mut self, value: &Value) -> bool {
    match settings::parse_describe(value) {
      Some(parsed) => {
        if self.settings_selected.is_none() {
          self.settings_selected = parsed.namespaces.first().map(|ns| ns.ns.clone());
        }
        self.settings = Some(parsed);
        self.settings_error.clear();
        true
      }
      None => {
        self.settings_error = "the host returned no settings namespaces".to_owned();
        false
      }
    }
  }

  /// Starts editing the selected namespace's value as JSON.
  pub fn begin_settings_edit(&mut self) {
    let Some(namespace) = self.selected_settings() else {
      return;
    };
    self.settings_edit = TextEdit::new(settings::pretty(&namespace.value));
    self.settings_editing = true;
    self.settings_error.clear();
  }

  /// Leaves the editor without writing.
  pub fn cancel_settings_edit(&mut self) {
    self.settings_editing = false;
    self.settings_error.clear();
  }

  /// Writes the edited JSON as one `settings/update` patch.
  pub fn save_settings_edit(&mut self) {
    let Some(namespace) = self.selected_settings() else {
      return;
    };
    let text = self.settings_edit.text.trim();
    let patch = match serde_json::from_str::<Value>(text) {
      Ok(value) if value.is_object() => value,
      Ok(_) => {
        self.settings_error = "settings must be a JSON object".to_owned();
        return;
      }
      Err(error) => {
        self.settings_error = format!("invalid JSON: {error}");
        return;
      }
    };
    let (Some(config), Some(shared)) = (self.config.clone(), self.shared.clone()) else {
      self.settings_error = "not connected".to_owned();
      return;
    };
    let tx = self.settings_write_tx.clone();
    let wake = self.wake.clone();
    let ns = namespace.ns.clone();
    let revision = namespace.revision;
    self.settings_error.clear();
    thread::spawn(move || {
      let result = transport::settings_update(&shared, &config.base, &ns, patch, revision);
      let _ = tx.send(result);
      if let Some(wake) = wake {
        (wake)();
      }
    });
  }

  /// Applies the selected model namespace to the selected Session.
  pub fn apply_default_model(&mut self) {
    let Some(namespace) = self.settings.as_ref().and_then(|settings| {
      settings
        .namespaces
        .iter()
        .find(|ns| ns.ns == "agent-default-model")
    }) else {
      self.settings_error = "no agent-default-model namespace".to_owned();
      return;
    };
    let (Some(provider), Some(model)) = (
      namespace.value["provider"].as_str(),
      namespace.value["model"].as_str(),
    ) else {
      self.settings_error = "the model namespace names no provider and model".to_owned();
      return;
    };
    let Some(session) = self.selected.clone() else {
      self.settings_error = "select a session first".to_owned();
      return;
    };
    let (Some(config), Some(shared)) = (self.config.clone(), self.shared.clone()) else {
      self.settings_error = "not connected".to_owned();
      return;
    };
    let mut selection = serde_json::json!({ "provider": provider, "model": model });
    if let Some(effort) = namespace.value["reasoningEffort"].as_str() {
      selection["reasoningEffort"] = serde_json::json!(effort);
    }
    let label = format!("{provider}/{model}");
    let tx = self.model_tx.clone();
    let wake = self.wake.clone();
    self.settings_error.clear();
    thread::spawn(move || {
      let result = transport::select_model(&shared, &config.base, &session, selection);
      let _ = tx.send(result);
      if let Some(wake) = wake {
        (wake)();
      }
    });
    self.settings_notice = format!("applying {label}");
  }

  /// The currently selected settings namespace.
  fn selected_settings(&self) -> Option<&settings::SettingsNamespace> {
    self.settings.as_ref().and_then(|settings| {
      settings
        .namespaces
        .iter()
        .find(|ns| Some(ns.ns.as_str()) == self.settings_selected.as_deref())
    })
  }

  /// Applies one namespace view returned by a write.
  fn apply_settings_namespace(&mut self, value: &Value) -> bool {
    let Some(namespace) = settings::parse_namespace(value) else {
      return false;
    };
    let Some(settings) = &mut self.settings else {
      return false;
    };
    match settings
      .namespaces
      .iter_mut()
      .find(|entry| entry.ns == namespace.ns)
    {
      Some(entry) => *entry = namespace,
      None => settings.namespaces.push(namespace),
    }
    true
  }

  /// Opens the Changes tab and loads the latest summarized turn.
  pub fn open_changes_panel(&mut self) {
    let Some(session) = self.selected.clone() else {
      self.changes_error = "select a session first".to_owned();
      return;
    };
    let key = format!("{CHANGES_PLUGIN}:{session}");
    opencode_feature_panels::state::open_side_tab_for_session(
      self, &session, &key, None, false, false,
    );
    self.refresh_changes();
  }

  /// Re-reads the latest summarized turn's changed files.
  pub fn refresh_changes(&mut self) {
    let Some((_, seq)) = self.latest_change() else {
      self.changes_error = "no workspace changes in this session".to_owned();
      return;
    };
    let (Some(session), Some(config), Some(shared)) = (
      self.selected.clone(),
      self.config.clone(),
      self.shared.clone(),
    ) else {
      self.changes_error = "not connected".to_owned();
      return;
    };
    let tx = self.changes_summary_tx.clone();
    let wake = self.wake.clone();
    self.changes_error.clear();
    self.changes_summary_for = Some(session.clone());
    self.changes_selected = None;
    self.changes_diff = None;
    thread::spawn(move || {
      let result = transport::changes_summary(&shared, &config.base, &session, seq);
      let _ = tx.send(result);
      if let Some(wake) = wake {
        (wake)();
      }
    });
  }

  /// Reads the comparison for one listed file.
  pub fn select_change(&mut self, index: usize) {
    let Some((_, seq)) = self.latest_change() else {
      return;
    };
    let (Some(session), Some(config), Some(shared)) = (
      self.selected.clone(),
      self.config.clone(),
      self.shared.clone(),
    ) else {
      self.changes_error = "not connected".to_owned();
      return;
    };
    let tx = self.changes_diff_tx.clone();
    let wake = self.wake.clone();
    self.changes_selected = Some(index);
    self.changes_diff = None;
    self.changes_error.clear();
    self.changes_diff_for = Some((session.clone(), index));
    thread::spawn(move || {
      let result = transport::changes_diff(&shared, &config.base, &session, seq, index);
      let _ = tx.send(result);
      if let Some(wake) = wake {
        (wake)();
      }
    });
  }

  /// The highest summarized turn and its event sequence.
  fn latest_change(&self) -> Option<(i64, u64)> {
    self
      .changes_events
      .iter()
      .next_back()
      .map(|(turn, seq)| (*turn, *seq))
  }

  /// Applies one `changes.summary` reply.
  fn apply_changes_summary(&mut self, value: &Value) -> bool {
    let Some(summary) = changes::parse_summary(value) else {
      self.changes_error = "the host returned no change summary".to_owned();
      return false;
    };
    self.changes = Some(summary);
    self.changes_selected = None;
    self.changes_diff = None;
    self.changes_error.clear();
    true
  }

  /// Applies one `changes.diff` reply.
  fn apply_changes_diff(&mut self, value: &Value) -> bool {
    let Some(diff) = changes::parse_diff(value) else {
      self.changes_error = "the host returned no comparison".to_owned();
      return false;
    };
    self.changes_diff = Some(diff);
    self.changes_error.clear();
    true
  }

  /// Drains the change summary and comparison reads; returns whether anything changed.
  fn poll_changes(&mut self) -> bool {
    let mut changed = false;
    while let Ok(result) = self.changes_summary_rx.try_recv() {
      changed = true;
      let wanted = self.changes_summary_for.clone();
      match result {
        Ok(value) => {
          if wanted.is_some() && wanted.as_deref() == self.selected.as_deref() {
            self.apply_changes_summary(&value);
          }
        }
        Err(error) => {
          if wanted.is_some() && wanted.as_deref() == self.selected.as_deref() {
            self.changes_error = error;
          }
        }
      }
    }
    while let Ok(result) = self.changes_diff_rx.try_recv() {
      changed = true;
      let wanted = self.changes_diff_for.clone();
      let current = self
        .selected
        .as_ref()
        .zip(self.changes_selected)
        .map(|(session, index)| (session.clone(), index));
      match result {
        Ok(value) => {
          if wanted == current {
            self.apply_changes_diff(&value);
          }
        }
        Err(error) => {
          if wanted == current {
            self.changes_error = error;
          }
        }
      }
    }
    changed
  }

  /// Drains the settings read; returns whether anything changed.
  fn poll_settings(&mut self) -> bool {
    let Ok(result) = self.settings_rx.try_recv() else {
      return false;
    };
    match result {
      Ok(value) => {
        self.apply_settings(&value);
      }
      Err(error) => self.settings_error = error.to_string(),
    }
    true
  }

  /// Drains settings writes and model selections; returns whether anything changed.
  fn poll_settings_writes(&mut self) -> bool {
    let mut changed = false;
    while let Ok(result) = self.settings_write_rx.try_recv() {
      changed = true;
      match result {
        Ok(value) => {
          self.apply_settings_namespace(&value);
          self.settings_editing = false;
          self.settings_error.clear();
          self.settings_notice = "settings saved".to_owned();
        }
        Err(error) => self.settings_error = error.to_string(),
      }
    }
    while let Ok(result) = self.model_rx.try_recv() {
      changed = true;
      match result {
        Ok(value) => {
          let selected = value["selected"].clone();
          self.settings_notice = format!(
            "model set to {}",
            selected["model"].as_str().unwrap_or_default()
          );
          self.settings_error.clear();
        }
        Err(error) => self.settings_error = error.to_string(),
      }
    }
    changed
  }

  /// Drains transport, follow, and search events; returns whether anything changed.
  pub(crate) fn poll_network(&mut self) -> bool {
    let mut changed = false;
    changed |= self.poll_composer();
    changed |= self.poll_jobs();
    changed |= self.poll_settings();
    changed |= self.poll_settings_writes();
    changed |= self.poll_changes();

    if let Some(rx) = &self.sidecar_rx
      && let Ok(result) = rx.try_recv()
    {
      self.sidecar_rx = None;
      changed = true;
      match result {
        Ok(startup) => {
          let base = startup.base.clone();
          let token = startup.token.clone();
          // Keep the token in the OS credential store, keyed by origin, off the render thread.
          thread::spawn(move || crate::sidecar::store_token(&startup));
          if let Some(wake) = self.wake.clone() {
            let config = Config { base, token };
            self.config = Some(config.clone());
            let connection = transport::spawn(config, wake);
            self.events = Some(connection.events);
            self.shared = Some(connection.shared);
            self.conn = Conn::Connecting;
          }
        }
        Err(message) => self.conn = Conn::Failed(message),
      }
    }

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
        self.clear_interactions();
        self.conn = Conn::Ready { home };
      }
      Event::Sessions(sessions) => {
        self.last_error.clear();
        self.sessions = sessions;
        self.sessions_loaded = true;
      }
      Event::Waterfall {
        event,
        event_id,
        request,
      } => {
        let incoming = Interaction {
          event,
          id: event_id.clone(),
          request,
          responding: false,
        };
        if !incoming.is_known() || incoming.pending("").is_none() {
          // Delegate events this client cannot answer so another answerer in the chain can.
          let _ = self.send_outcome(&event_id, interaction::next_outcome());
          return;
        }
        if let Some(existing) = self
          .interactions
          .iter_mut()
          .find(|item| item.id == event_id)
        {
          // A replayed generation resends the same id; keep the queue position.
          existing.request = incoming.request;
        } else {
          self.interactions.push(incoming);
        }
      }
      Event::Cancelled { event_id } => self.drop_interaction(&event_id),
      Event::AuthRequired(message) => self.conn = Conn::AuthRequired(message),
      Event::Refused(message) => self.conn = Conn::Refused(message),
      Event::Reconnecting(message) => {
        self.last_error = message;
        // The Host redelivers only still-pending waterfalls on the next generation.
        self.clear_interactions();
        if !matches!(self.conn, Conn::AuthRequired(_) | Conn::Refused(_)) {
          self.conn = Conn::Connecting;
        }
      }
    }
  }

  /// Drops every pending waterfall and its dock form state.
  fn clear_interactions(&mut self) {
    for item in self.interactions.drain(..) {
      self.dock.forget(&item.id);
    }
  }
}

/// A per-run value mixed into client-minted ids so a restart cannot repeat one.
pub(crate) fn process_nonce() -> u128 {
  let nanos = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map(|elapsed| elapsed.as_nanos())
    .unwrap_or(0);
  nanos ^ ((u128::from(std::process::id())) << 96)
}

/// Guesses a media type from a file name for the composer chip.
fn mime_for(name: &str) -> String {
  let lower = name.to_lowercase();
  let ext = lower.rsplit('.').next().unwrap_or_default();
  match ext {
    "png" => "image/png",
    "jpg" | "jpeg" => "image/jpeg",
    "gif" => "image/gif",
    "webp" => "image/webp",
    "pdf" => "application/pdf",
    "json" => "application/json",
    "md" => "text/markdown",
    "txt" => "text/plain",
    _ => "application/octet-stream",
  }
  .to_owned()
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

/// Deterministic workspace changes for the `changes` scene.
pub fn fixture_changes() -> (ChangesSummary, FileDiff) {
  let summary = ChangesSummary {
    turn: 2,
    cwd: "/work/deepseek-harness".to_owned(),
    total: 2,
    added: 4,
    deleted: 1,
    files: vec![
      crate::changes::ChangedFile {
        path: "src/main.rs".to_owned(),
        display: "src/main.rs".to_owned(),
        added: 4,
        deleted: 1,
        binary: false,
        oversized: false,
      },
      crate::changes::ChangedFile {
        path: "assets/logo.png".to_owned(),
        display: "assets/logo.png".to_owned(),
        added: 0,
        deleted: 0,
        binary: true,
        oversized: false,
      },
    ],
  };
  let diff = FileDiff::Text {
    before: true,
    after: true,
    coarse: false,
    hunks: vec![crate::changes::Hunk {
      old_start: 1,
      old_lines: 1,
      new_start: 1,
      new_lines: 2,
      lines: vec![
        "-let retry = 3;".to_owned(),
        "+let retry = 5;".to_owned(),
        "+let jitter = true;".to_owned(),
      ],
    }],
  };
  (summary, diff)
}

/// Deterministic settings for the `settings` scene.
pub fn fixture_settings() -> Settings {
  Settings {
    writable: true,
    namespaces: vec![
      crate::settings::SettingsNamespace {
        ns: "agent-default-model".to_owned(),
        revision: 1,
        value: serde_json::json!({ "provider": "deepseek", "model": "deepseek-chat" }),
        user: Some(serde_json::json!({ "model": "deepseek-chat" })),
      },
      crate::settings::SettingsNamespace {
        ns: "connection".to_owned(),
        revision: 2,
        value: serde_json::json!({ "reconnect": true }),
        user: None,
      },
      crate::settings::SettingsNamespace {
        ns: "ui-settings-general".to_owned(),
        revision: 3,
        value: serde_json::json!({ "theme": "system" }),
        user: None,
      },
    ],
  }
}

/// Deterministic background jobs for the `jobs` scene.
pub fn fixture_jobs() -> Vec<crate::job::JobRow> {
  vec![
    crate::job::JobRow {
      id: "bash-1".to_owned(),
      kind: "bash".to_owned(),
      label: "cargo test".to_owned(),
      status: "running".to_owned(),
      progress: Some("12 passed".to_owned()),
      detail: None,
      exit_code: None,
      started_at: NOW_MS_BASE - 30_000,
    },
    crate::job::JobRow {
      id: "bash-2".to_owned(),
      kind: "bash".to_owned(),
      label: "pnpm build".to_owned(),
      status: "completed".to_owned(),
      progress: None,
      detail: None,
      exit_code: Some(0),
      started_at: NOW_MS_BASE - 600_000,
    },
  ]
}

/// Fixture rows with one subagent child of the alpha session.
pub fn fixture_sessions_with_child() -> Vec<SessionSummary> {
  let mut sessions = fixture_sessions();
  sessions.push(SessionSummary {
    session_id: "ses_child_fixture".to_owned(),
    updated_at: NOW_MS_BASE - 30_000,
    running: false,
    blank: false,
    agent_available: true,
    parent_session_id: Some("ses_alpha_fixture".to_owned()),
    cwd: Some("/work/deepseek-harness".to_owned()),
  });
  sessions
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

impl ComposerHost for DshState {
  fn composer_edit(&self) -> &TextEdit {
    self.draft()
  }

  fn composer_edit_mut(&mut self) -> &mut TextEdit {
    self.draft_mut()
  }

  fn composer_send(&mut self, _tx: &mut rune::Tx) {
    if !matches!(self.conn, Conn::Ready { .. }) {
      self.send_error = "not connected".to_owned();
      return;
    }
    let Some(session) = self.selected.clone() else {
      self.send_error = "select a session first".to_owned();
      return;
    };
    if self.send_in_flight.is_some() {
      return;
    }
    if self.uploading_for(&session) {
      self.send_error = "wait for the upload to finish".to_owned();
      return;
    }
    self.try_send_prompt();
  }

  fn composer_stop(&mut self, _tx: &mut rune::Tx) {
    let (Some(session), Some(config), Some(shared)) = (
      self.selected.clone(),
      self.config.clone(),
      self.shared.clone(),
    ) else {
      self.send_error = "not connected".to_owned();
      return;
    };
    let tx = self.cancel_tx.clone();
    let wake = self.wake.clone();
    thread::spawn(move || {
      let result = transport::cancel(&shared, &config.base, &session);
      let _ = tx.send(result);
      if let Some(wake) = wake {
        (wake)();
      }
    });
  }

  fn composer_attachments(&self) -> &[Attachment] {
    self
      .selected
      .as_ref()
      .and_then(|session| self.attachments.get(session))
      .map(Vec::as_slice)
      .unwrap_or(&[])
  }

  fn composer_remove_attachment(&mut self, identity: &str) {
    let Some(session) = self.selected.clone() else {
      return;
    };
    let Some(list) = self.attachments.get_mut(&session) else {
      return;
    };
    let Some(index) = list
      .iter()
      .position(|attachment| session_view::images::identity(attachment) == identity)
    else {
      return;
    };
    list.remove(index);
    if let Some(receipts) = self.receipts.get_mut(&session)
      && index < receipts.len()
    {
      receipts.remove(index);
    }
  }

  fn composer_pick_attachment(&mut self, tx: &mut rune::Tx) {
    let options = rune::FileDialogOptions {
      title: "Attach a file".to_owned(),
      ..Default::default()
    };
    tx.open_file(options, |state: &mut DshState, result, _tx| {
      if let Ok(Some(path)) = result {
        state.start_upload(path);
      }
    });
  }

  fn composer_uploading(&self) -> Vec<(String, String, u32)> {
    self
      .selected
      .as_ref()
      .and_then(|session| self.uploading.get(session))
      .map(|items| {
        items
          .iter()
          .map(|item| (item.id.clone(), item.name.clone(), 0))
          .collect()
      })
      .unwrap_or_default()
  }

  fn composer_cancel_upload(&mut self, id: &str) {
    for items in self.uploading.values_mut() {
      items.retain(|item| item.id != id);
    }
  }

  fn composer_face(&self, p: &session_view::palette::Pal) -> Option<Vec<rune::El>> {
    session_view::dock::face(self, p)
  }

  fn composer_face_bare(&self) -> bool {
    session_view::dock::bare(self)
  }

  fn composer_face_transition(&self) -> rune::Transition {
    session_view::dock::face_transition(&self.knobs)
  }
}

impl DockHost for DshState {
  fn dock(&self) -> &Dock {
    &self.dock
  }

  fn dock_mut(&mut self) -> &mut Dock {
    &mut self.dock
  }

  fn dock_pending(&self, id: &str) -> Vec<Pending> {
    self
      .interactions
      .iter()
      .filter_map(|item| item.pending(id))
      .collect()
  }

  fn dock_parent(&self, _id: &str) -> Option<String> {
    None
  }

  fn dock_permission_menu(&self, _id: &str, trigger: rune::El) -> rune::El {
    trigger
  }

  fn dock_automation_schedule(&self, _trigger: &opencode_kit::model::AutomationTrigger) -> String {
    String::new()
  }

  fn dock_reply_permission(&mut self, id: &str, decision: &str) {
    let outcome = interaction::approval_outcome(decision);
    self.reply(id, outcome);
  }

  fn dock_submit_form(&mut self, id: &str) {
    let Some(request) = self
      .interactions
      .iter()
      .find(|item| item.id == id)
      .map(|item| item.request.clone())
    else {
      return;
    };
    let answer = interaction::question_answer(&self.dock, id, &request);
    self.reply(
      id,
      Some(serde_json::json!({ "kind": "result", "value": answer })),
    );
  }

  fn dock_dismiss_form(&mut self, id: &str) {
    self.reply(id, Some(interaction::next_outcome()));
  }

  fn dock_waiting(&self, id: &str) -> bool {
    self.interactions.iter().any(|item| item.id == id)
  }

  fn dock_busy(&self, id: &str) -> bool {
    self
      .interactions
      .iter()
      .find(|item| item.id == id)
      .is_some_and(|item| item.responding)
  }
}

impl DshState {
  /// Renders the latest summarized turn and the selected file's comparison.
  fn render_changes(&self, p: &Pal, ctx: &PanelViewCtx<'_>) -> rune::El {
    let mut list = rune::col()
      .key(format!("dsh-changes-{}", ctx.tab.id))
      .w_full()
      .gap(4.0)
      .padding(8.0);
    if !self.changes_error.is_empty() {
      list = list
        .child(rune::text(self.changes_error.clone()).color(p.danger))
        .child(
          rune::row()
            .key("changes-refresh")
            .radius(6.0)
            .px(6.0)
            .center_y()
            .on_press(|s: &mut DshState| s.refresh_changes())
            .child(rune::text("Retry").color(p.text)),
        );
      return list;
    }
    let Some(summary) = &self.changes else {
      return list.child(rune::text("Loading changes…").color(p.muted));
    };
    list = list
      .child(rune::text(format!(
        "Turn {} · +{} -{} · {} files",
        summary.turn, summary.added, summary.deleted, summary.total
      )))
      .child(rune::text(summary.cwd.clone()).color(p.faint));
    for (index, file) in summary.files.iter().enumerate() {
      let selected = self.changes_selected == Some(index);
      list = list.child(
        rune::row()
          .key(format!("changes-file-{}", file.path))
          .w_full()
          .radius(6.0)
          .px(8.0)
          .py(4.0)
          .gap(6.0)
          .center_y()
          .on_press(move |s: &mut DshState| s.select_change(index))
          .child(rune::text(file.display.clone()).color(if selected { p.text } else { p.muted }))
          .child(rune::text(file.counts()).color(p.faint)),
      );
    }
    if let Some(diff) = &self.changes_diff {
      list = list.child(
        rune::col()
          .key("changes-diff")
          .w_full()
          .padding(6.0)
          .child(rune::text(diff.text(4000)).color(p.muted)),
      );
    }
    list
  }

  /// Renders the settings namespace list and the selected namespace value.
  fn render_settings(&self, p: &Pal, ctx: &PanelViewCtx<'_>) -> rune::El {
    let mut list = rune::col()
      .key(format!("dsh-settings-{}", ctx.tab.id))
      .w_full()
      .gap(4.0)
      .padding(8.0);
    if !self.settings_error.is_empty() {
      list = list
        .child(rune::text(self.settings_error.clone()).color(p.danger))
        .child(
          rune::row()
            .key("settings-refresh")
            .radius(6.0)
            .px(6.0)
            .center_y()
            .on_press(|s: &mut DshState| s.refresh_settings())
            .child(rune::text("Retry").color(p.text)),
        );
      return list;
    }
    let Some(settings) = &self.settings else {
      return list.child(rune::text("Loading settings…").color(p.muted));
    };
    if !settings.writable {
      list = list.child(rune::text("read-only profile").color(p.muted));
    }
    for namespace in &settings.namespaces {
      let id = namespace.ns.clone();
      let selected = self.settings_selected.as_deref() == Some(namespace.ns.as_str());
      list = list.child(
        rune::row()
          .key(format!("settings-ns-{}", namespace.ns))
          .w_full()
          .radius(6.0)
          .px(8.0)
          .py(4.0)
          .gap(6.0)
          .center_y()
          .on_press(move |s: &mut DshState| {
            s.settings_selected = Some(id.clone());
            s.settings_editing = false;
            s.settings_error.clear();
          })
          .child(rune::text(namespace.ns.clone()).color(if selected { p.text } else { p.muted }))
          .child(rune::text(format!("rev {}", namespace.revision)).color(p.faint))
          .children(
            namespace
              .user
              .is_some()
              .then(|| rune::text("override").color(p.faint)),
          ),
      );
    }
    let Some(selected) = self.selected_settings() else {
      return list;
    };
    if self.settings_editing {
      list = list
        .child(
          text_input(&self.settings_edit, TextStyle::new(11.0, 400.0))
            .key("settings-edit")
            .label("Settings JSON")
            .on_edit(|s: &mut DshState| &mut s.settings_edit),
        )
        .child(
          rune::row()
            .key("settings-actions")
            .gap(8.0)
            .center_y()
            .child(
              rune::row()
                .key("settings-save")
                .radius(6.0)
                .px(6.0)
                .center_y()
                .on_press(|s: &mut DshState| s.save_settings_edit())
                .child(rune::text("Save").color(p.text)),
            )
            .child(
              rune::row()
                .key("settings-cancel")
                .radius(6.0)
                .px(6.0)
                .center_y()
                .on_press(|s: &mut DshState| s.cancel_settings_edit())
                .child(rune::text("Cancel").color(p.muted)),
            ),
        );
    } else {
      let mut value = settings::pretty(&selected.value);
      if value.len() > 4000 {
        value.truncate(4000);
      }
      list = list
        .child(
          rune::col()
            .key("settings-value")
            .w_full()
            .padding(6.0)
            .child(rune::text(value).color(p.muted)),
        )
        .child(
          rune::row()
            .key("settings-actions")
            .gap(8.0)
            .center_y()
            .child(
              rune::row()
                .key("settings-edit-button")
                .radius(6.0)
                .px(6.0)
                .center_y()
                .on_press(|s: &mut DshState| s.begin_settings_edit())
                .child(rune::text("Edit").color(p.text)),
            )
            .children((selected.ns == "agent-default-model").then(|| {
              rune::row()
                .key("settings-apply-model")
                .radius(6.0)
                .px(6.0)
                .center_y()
                .on_press(|s: &mut DshState| s.apply_default_model())
                .child(rune::text("Use for this session").color(p.text))
            })),
        );
    }
    if !self.settings_notice.is_empty() {
      list = list.child(rune::text(self.settings_notice.clone()).color(p.muted));
    }
    list
  }

  /// Renders the background-job panel body.
  fn render_jobs(&self, p: &Pal, ctx: &PanelViewCtx<'_>) -> rune::El {
    let mut list = rune::col()
      .key(format!("dsh-jobs-{}", ctx.tab.id))
      .w_full()
      .gap(4.0)
      .padding(8.0);
    if !self.jobs_error.is_empty() {
      list = list.child(rune::text(self.jobs_error.clone()).color(p.danger));
    }
    for row in &self.jobs {
      let id = row.id.clone();
      let label = if row.label.is_empty() {
        row.id.clone()
      } else {
        row.label.clone()
      };
      list = list.child(
        rune::row()
          .key(&row.id)
          .w_full()
          .radius(6.0)
          .px(8.0)
          .py(4.0)
          .gap(6.0)
          .center_y()
          .child(rune::text(row.kind.clone()).color(p.faint))
          .child(rune::text(label).color(p.text))
          .child(rune::text(row.state_text()).color(p.muted))
          .children((row.live()).then(|| {
            rune::row()
              .key(format!("kill-{}", row.id))
              .radius(6.0)
              .px(6.0)
              .center_y()
              .on_press(move |s: &mut DshState| s.kill_job(&id))
              .child(rune::text("Stop").color(p.danger))
          })),
      );
    }
    list
  }
}

impl opencode_kernel::AppEnv for DshState {
  fn clock(&self) -> f64 {
    self.clock
  }

  fn now_ms(&self) -> i64 {
    self.now_ms
  }

  fn active_session_id(&self) -> Option<&str> {
    self.selected.as_deref()
  }
}

impl PanelsHost for DshState {
  fn side(&self) -> &SideState {
    &self.side
  }

  fn side_mut(&mut self) -> &mut SideState {
    &mut self.side
  }

  fn session_directory(&self, sid: &str) -> Option<&str> {
    self
      .sessions
      .iter()
      .find(|summary| summary.session_id == sid)
      .and_then(|summary| summary.cwd.as_deref())
  }

  fn knobs(&self) -> &Knobs {
    &self.knobs
  }

  fn panel_providers(&self) -> Vec<PanelRegistration> {
    vec![
      PanelRegistration::new(CHANGES_PLUGIN, 10, SessionPane::Side, false),
      PanelRegistration::new(SETTINGS_PLUGIN, 20, SessionPane::Side, false),
      PanelRegistration::new(JOBS_PLUGIN, 30, SessionPane::Side, false),
      PanelRegistration::new(SUBAGENTS_PLUGIN, 40, SessionPane::Side, false),
    ]
  }

  fn panel_list(&self, ctx: &PanelSessionCtx<'_>) -> Vec<PanelTabDesc> {
    match ctx.plugin {
      CHANGES_PLUGIN => {
        let mut tab = PanelTabDesc::new(ctx.session_id, "Changes");
        tab.badge = self
          .changes
          .as_ref()
          .map(|summary| summary.total.to_string());
        tab.fallback = true;
        vec![tab]
      }
      SETTINGS_PLUGIN => {
        let mut tab = PanelTabDesc::new(ctx.session_id, "Settings");
        tab.badge = self
          .settings
          .as_ref()
          .map(|settings| settings.namespaces.len().to_string());
        tab.fallback = true;
        vec![tab]
      }
      JOBS_PLUGIN => {
        if self.jobs.is_empty() {
          return Vec::new();
        }
        let running = self.jobs.iter().filter(|row| row.live()).count();
        let mut tab = PanelTabDesc::new(ctx.session_id, "Jobs");
        tab.badge = Some(if running > 0 {
          running.to_string()
        } else {
          self.jobs.len().to_string()
        });
        tab.fallback = true;
        vec![tab]
      }
      SUBAGENTS_PLUGIN => {
        let children = self.children_of(ctx.session_id);
        if children.is_empty() {
          return Vec::new();
        }
        let mut tab = PanelTabDesc::new(ctx.session_id, "Subagents");
        tab.badge = Some(children.len().to_string());
        tab.fallback = true;
        vec![tab]
      }
      _ => Vec::new(),
    }
  }

  fn panel_render(&self, p: &Pal, ctx: &PanelViewCtx<'_>) -> rune::El {
    if ctx.plugin == CHANGES_PLUGIN {
      return self.render_changes(p, ctx);
    }
    if ctx.plugin == SETTINGS_PLUGIN {
      return self.render_settings(p, ctx);
    }
    if ctx.plugin == JOBS_PLUGIN {
      return self.render_jobs(p, ctx);
    }
    if ctx.plugin != SUBAGENTS_PLUGIN {
      return rune::el();
    }
    let mut list = rune::col()
      .key(format!("dsh-subagents-{}", ctx.tab.id))
      .w_full()
      .gap(4.0)
      .padding(8.0);
    for child in self.children_of(ctx.session_id) {
      let id = child.session_id.clone();
      list = list.child(
        rune::row()
          .key(&child.session_id)
          .w_full()
          .radius(6.0)
          .px(8.0)
          .py(4.0)
          .gap(6.0)
          .center_y()
          .on_press(move |s: &mut DshState| s.select(&id))
          .child(rune::text(crate::short_id(&child.session_id)).color(p.text))
          .children(
            (!crate::cwd_label(&child.cwd).is_empty())
              .then(|| rune::text(crate::cwd_label(&child.cwd)).color(p.muted)),
          ),
      );
    }
    list
  }
}

/// Installs a finished tool call for the `tools` scene.
pub fn install_tools(state: &mut DshState) {
  let session = "ses_tools_fixture";
  state.selected = Some(session.to_owned());
  state.conn = Conn::Ready {
    home: "/work/deepseek-harness".to_owned(),
  };
  state
    .transcripts
    .insert(session.to_owned(), SessionTranscript::start(session));
  let now = NOW_MS_BASE;
  let events = vec![
    adapter::Event {
      ty: "session.prompted",
      data: serde_json::json!({
        "sessionID": session,
        "messageID": "msg_tools_user",
        "text": "Run the test suite.",
        "time": { "created": now },
      }),
    },
    adapter::Event {
      ty: "session.step.started",
      data: serde_json::json!({
        "sessionID": session,
        "assistantMessageID": "msg_tools_assistant",
        "started": now + 1_000,
      }),
    },
    adapter::Event {
      ty: "session.text.ended",
      data: serde_json::json!({
        "sessionID": session,
        "assistantMessageID": "msg_tools_assistant",
        "ordinal": 0,
        "text": "Running the tests now.",
      }),
    },
    adapter::Event {
      ty: "session.tool.called",
      data: serde_json::json!({
        "sessionID": session,
        "assistantMessageID": "msg_tools_assistant",
        "id": "call-1",
        "name": "shell",
        "input": { "command": "cargo test" },
      }),
    },
    adapter::Event {
      ty: "session.tool.success",
      data: serde_json::json!({
        "sessionID": session,
        "assistantMessageID": "msg_tools_assistant",
        "id": "call-1",
        "content": [{ "type": "text", "text": "12 passed" }],
        "metadata": { "exitCode": 0 },
      }),
    },
    adapter::Event {
      ty: "session.step.ended",
      data: serde_json::json!({
        "sessionID": session,
        "assistantMessageID": "msg_tools_assistant",
        "eventCreated": now + 1_400,
      }),
    },
  ];
  let transcript = state.transcript_mut(session);
  transcript.dropped += adapter::apply_all(&mut transcript.model, events, now) as u64;
}

/// Installs a pending approval request for the `approval` scene.
pub fn install_approval(state: &mut DshState) {
  install_fixture(state);
  state.conn = Conn::Ready {
    home: "/work/deepseek-harness".to_owned(),
  };
  state.interactions.push(Interaction {
    event: interaction::APPROVAL.to_owned(),
    id: "evt-approval".to_owned(),
    request: serde_json::json!({
      "toolName": "shell",
      "callId": "call-1",
      "reason": "Run the test suite",
    }),
    responding: false,
  });
}

/// Installs a pending user question for the `question` scene.
pub fn install_question(state: &mut DshState) {
  install_fixture(state);
  state.conn = Conn::Ready {
    home: "/work/deepseek-harness".to_owned(),
  };
  state.interactions.push(Interaction {
    event: interaction::QUESTIONS.to_owned(),
    id: "evt-question".to_owned(),
    request: serde_json::json!({
      "questions": [{
        "id": "q1",
        "question": "Which target should the build use?",
        "options": [{ "label": "debug" }, { "label": "release" }],
      }],
    }),
    responding: false,
  });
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
  use std::sync::atomic::{AtomicU64, Ordering};
  use std::sync::mpsc::channel;

  static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);

  /// A state with its own Session id, so parallel tests never share `opencode-kit` stream marks.
  fn state() -> DshState {
    let session = format!("ses_test_{}", NEXT_SESSION.fetch_add(1, Ordering::Relaxed));
    let mut state = DshState::fresh();
    state.selected = Some(session.clone());
    state
      .transcripts
      .insert(session.clone(), SessionTranscript::start(&session));
    state
  }

  fn session(state: &DshState) -> String {
    state.selected.clone().expect("selected session")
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

  fn user_event(session: &str) -> Value {
    json!({
      "type": "event",
      "event": {
        "seq": 1,
        "time": NOW_MS_BASE,
        "type": "user/message",
        "data": {
          "id": format!("msg_user_{session}"),
          "role": "user",
          "source": { "kind": "user" },
          "content": [{ "type": "text", "text": "Explain the retry backoff." }],
        },
      },
    })
  }

  fn baseline(session: &str) -> Value {
    json!({
      "revision": 2,
      "activeAttempt": {
        "attemptId": format!("attempt-{session}"),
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

  fn chunk_frame(session: &str, revision: u64, index: u64, text: &str) -> Value {
    json!({
      "type": "chunk",
      "attemptId": format!("attempt-{session}"),
      "revision": revision,
      "index": index,
      "time": NOW_MS_BASE + 10,
      "chunk": { "type": "text-delta", "index": 0, "text": text },
    })
  }

  fn end_frame(session: &str, revision: u64, index: u64, outcome: Value) -> Value {
    json!({
      "type": "end",
      "attemptId": format!("attempt-{session}"),
      "revision": revision,
      "index": index,
      "outcome": outcome,
    })
  }

  fn snapshot(state: &mut DshState) {
    let session = session(state);
    let opened = state.handle_follow(
      &session,
      FollowEvent::Snapshot {
        records: vec![user_event(&session)],
        cursor: 1,
        has_more: false,
        baseline: Some(baseline(&session)),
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

    let session = session(&state);
    let opened = state.handle_follow(
      &session,
      FollowEvent::Frame {
        frame: chunk_frame(&session, 3, 2, " Only a revoked cookie halts."),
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
    let session = session(&state);
    state.handle_follow(
      &session,
      FollowEvent::Frame {
        frame: chunk_frame(&session, 3, 2, " Only a revoked cookie halts."),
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
          "id": format!("msg_durable_{session}"),
          "role": "assistant",
          "source": { "kind": "model" },
          "content": [{ "type": "text", "text": "The backoff doubles from 250 ms up to 10 s. Only a revoked cookie halts." }],
        },
      },
    });
    assert!(!state.handle_follow(&session, FollowEvent::Entry { event: settlement }));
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

    let end = end_frame(
      &session,
      4,
      3,
      json!({ "kind": "committed", "eventType": "assistant/message", "seq": 2 }),
    );
    assert!(!state.handle_follow(&session, FollowEvent::Frame { frame: end }));
    let text = rendered(&state);
    assert!(text.contains("up to 10 s."), "{text}");
    assert!(text.contains("Only a revoked cookie halts."), "{text}");
  }

  #[test]
  fn abandoned_attempt_reopens_for_a_clean_baseline() {
    let mut state = state();
    snapshot(&mut state);
    let session = session(&state);
    state.handle_follow(
      &session,
      FollowEvent::Frame {
        frame: chunk_frame(&session, 3, 2, "partial"),
      },
    );
    let end = end_frame(&session, 4, 3, json!({ "kind": "abandoned" }));
    assert!(state.handle_follow(&session, FollowEvent::Frame { frame: end }));
  }

  #[test]
  fn revision_gap_reopens_without_rendering() {
    let mut state = state();
    snapshot(&mut state);
    let session = session(&state);
    let before = rendered(&state);
    let opened = state.handle_follow(
      &session,
      FollowEvent::Frame {
        frame: chunk_frame(&session, 9, 2, "never rendered"),
      },
    );
    assert!(opened);
    assert_eq!(rendered(&state), before);
  }

  #[test]
  fn durable_gap_reopens() {
    let mut state = state();
    snapshot(&mut state);
    let session = session(&state);
    let event = json!({
      "seq": 4,
      "time": NOW_MS_BASE,
      "type": "user/message",
      "data": {
        "id": format!("msg_gap_{session}"),
        "role": "user",
        "source": { "kind": "user" },
        "content": [{ "type": "text", "text": "lost" }],
      },
    });
    assert!(state.handle_follow(&session, FollowEvent::Entry { event }));
  }

  fn step_end(seq: u64) -> Value {
    json!({
      "type": "event",
      "event": { "seq": seq, "time": NOW_MS_BASE, "type": "step/end", "data": { "turn": 1, "step": 1 } },
    })
  }

  #[test]
  fn rebuilt_snapshot_ignores_the_previous_step_identity() {
    let mut state = state();
    snapshot(&mut state);
    let session = session(&state);
    let records = vec![
      user_event(&session),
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
      &session,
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
      state.transcripts[&session].dropped, 0,
      "a stale step identity must not be applied to the rebuilt transcript"
    );
  }

  #[test]
  fn retried_attempt_restarts_ordinals_and_opens_on_an_empty_delta() {
    let mut state = state();
    snapshot(&mut state);
    let session = session(&state);
    state.handle_follow(
      &session,
      FollowEvent::Frame {
        frame: chunk_frame(&session, 3, 2, "draft"),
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
          "id": format!("msg_first_{session}"),
          "role": "assistant",
          "source": { "kind": "model" },
          "content": [{ "type": "text", "text": "first" }],
        },
      },
    });
    state.handle_follow(&session, FollowEvent::Entry { event: settlement });
    state.handle_follow(
      &session,
      FollowEvent::Frame {
        frame: end_frame(
          &session,
          4,
          3,
          json!({ "kind": "committed", "eventType": "assistant/message", "seq": 2 }),
        ),
      },
    );
    let second = format!("attempt-2-{session}");
    state.handle_follow(
      &session,
      FollowEvent::Frame {
        frame: json!({
          "type": "start",
          "attemptId": second,
          "revision": 5,
          "startedAfterSeq": 2,
          "turn": 2,
          "step": 1,
        }),
      },
    );
    state.handle_follow(
      &session,
      FollowEvent::Frame {
        frame: json!({
          "type": "chunk",
          "attemptId": second,
          "revision": 6,
          "index": 0,
          "time": NOW_MS_BASE + 30,
          "chunk": { "type": "text-delta", "index": 0, "text": "" },
        }),
      },
    );
    state.handle_follow(
      &session,
      FollowEvent::Frame {
        frame: json!({
          "type": "chunk",
          "attemptId": second,
          "revision": 7,
          "index": 1,
          "time": NOW_MS_BASE + 31,
          "chunk": { "type": "text-delta", "index": 0, "text": "retry text" },
        }),
      },
    );
    let text = rendered(&state);
    assert!(text.contains("retry text"), "{text}");
    assert_eq!(state.transcripts[&session].dropped, 0);
  }

  #[test]
  fn settlement_replaces_the_streaming_message_in_place() {
    let mut state = state();
    snapshot(&mut state);
    let session = session(&state);
    state.handle_follow(
      &session,
      FollowEvent::Frame {
        frame: chunk_frame(&session, 3, 2, "draft"),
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
          "id": format!("msg_durable_{session}"),
          "role": "assistant",
          "source": { "kind": "model" },
          "content": [{ "type": "text", "text": "settled" }],
        },
      },
    });
    state.handle_follow(&session, FollowEvent::Entry { event: settlement });
    state.handle_follow(
      &session,
      FollowEvent::Frame {
        frame: end_frame(
          &session,
          4,
          3,
          json!({ "kind": "committed", "eventType": "assistant/message", "seq": 2 }),
        ),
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
    let session = session(&state);
    let edited = json!({
      "seq": 2,
      "time": NOW_MS_BASE + 20,
      "type": "assistant/message",
      "surfaceOp": "replace",
      "data": {
        "turn": 1,
        "step": 1,
        "message": {
          "id": format!("msg_edited_{session}"),
          "role": "assistant",
          "source": { "kind": "model" },
          "content": [{ "type": "text", "text": "edited" }],
        },
      },
    });
    assert!(!state.handle_follow(&session, FollowEvent::Entry { event: edited }));
    assert!(rendered(&state).contains("edited"), "{}", rendered(&state));
  }

  #[test]
  fn reopen_budget_bounds_a_failing_stream() {
    let mut state = state();
    let session = session(&state);
    state.follow = Some(follow::open(
      Config {
        base: "http://127.0.0.1:1".to_owned(),
        token: "unused".to_owned(),
      },
      session.clone(),
      std::sync::Arc::new(|| {}),
      None,
    ));
    state.reopen_attempts = REOPEN_LIMIT;
    assert!(state.handle_follow(&session, FollowEvent::Closed));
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
    let session = session(&state);
    state.reopen_attempts = REOPEN_LIMIT;
    assert!(state.reopen_follow());
    assert!(state.follow_error.contains("select the session again"));
    state.select(&session);
    assert_eq!(state.reopen_attempts, 0);
    assert!(state.follow_error.is_empty());
  }

  fn ready_state() -> DshState {
    let mut state = state();
    state.conn = Conn::Ready {
      home: "/home".to_owned(),
    };
    state.config = Some(Config {
      base: "http://127.0.0.1:1".to_owned(),
      token: "unused".to_owned(),
    });
    state.shared = Some(transport::Shared::default());
    state
  }

  #[test]
  fn prompt_clears_the_draft_only_on_acceptance() {
    let mut state = ready_state();
    let session_id = session(&state);
    state.draft_mut().text = "hello".to_owned();
    state.send_in_flight = Some(session_id);
    state.sent_text = "hello".to_owned();
    state.prompt_tx.send(Ok(())).unwrap();
    state.poll_network();
    assert!(
      state.draft().text.is_empty(),
      "accepted send clears the draft"
    );
    assert!(state.send_in_flight.is_none());

    state.draft_mut().text = "keep me".to_owned();
    state.send_in_flight = Some(session(&state));
    state.sent_text = "keep me".to_owned();
    state
      .prompt_tx
      .send(Err(transport::RpcError::Remote {
        code: "gateway/bad-request".to_owned(),
        message: "no".to_owned(),
      }))
      .unwrap();
    state.poll_network();
    assert_eq!(
      state.draft().text,
      "keep me",
      "a failed send keeps the draft"
    );
    assert!(state.send_error.contains("gateway/bad-request"));
    assert!(state.send_in_flight.is_none());
  }

  #[test]
  fn duplicate_submit_is_ignored() {
    let mut state = ready_state();
    state.draft_mut().text = "again".to_owned();
    state.send_in_flight = Some(session(&state));
    state.try_send_prompt();
    assert_eq!(
      state.request_seq, 0,
      "no second prompt while one is in flight"
    );
  }

  #[test]
  fn send_requires_a_ready_connection() {
    let mut state = state();
    state.draft_mut().text = "hello".to_owned();
    state.try_send_prompt();
    assert_eq!(state.request_seq, 0);
    assert!(state.send_in_flight.is_none());
  }

  #[test]
  fn waterfall_queue_dedupes_and_cancels() {
    let mut state = ready_state();
    let session = session(&state);
    let approval = || Event::Waterfall {
      event: interaction::APPROVAL.to_owned(),
      event_id: "evt-1".to_owned(),
      request: json!({ "toolName": "shell" }),
    };
    state.apply(approval());
    state.apply(approval());
    assert_eq!(state.interactions.len(), 1, "a replayed id keeps one entry");
    assert_eq!(state.dock_pending(&session).len(), 1);
    state.apply(Event::Cancelled {
      event_id: "evt-1".to_owned(),
    });
    assert!(state.interactions.is_empty());
  }

  #[test]
  fn unknown_waterfalls_are_delegated_not_queued() {
    let mut state = ready_state();
    state.apply(Event::Waterfall {
      event: "other/event".to_owned(),
      event_id: "evt-9".to_owned(),
      request: json!({}),
    });
    assert!(state.interactions.is_empty());
  }

  #[test]
  fn permission_reply_needs_a_live_generation() {
    let mut state = ready_state();
    state.apply(Event::Waterfall {
      event: interaction::APPROVAL.to_owned(),
      event_id: "evt-1".to_owned(),
      request: json!({ "toolName": "shell" }),
    });
    state.dock_reply_permission("evt-1", "once");
    assert!(
      state.follow_error.contains("not ready"),
      "{}",
      state.follow_error
    );
    assert!(!state.interactions[0].responding);
  }

  #[test]
  fn always_decision_is_suppressed() {
    let mut state = ready_state();
    state.apply(Event::Waterfall {
      event: interaction::APPROVAL.to_owned(),
      event_id: "evt-1".to_owned(),
      request: json!({ "toolName": "shell" }),
    });
    state.dock_reply_permission("evt-1", "always");
    assert!(state.follow_error.is_empty());
    assert!(!state.interactions[0].responding);
  }

  #[test]
  fn question_submit_needs_a_live_generation() {
    let mut state = ready_state();
    state.apply(Event::Waterfall {
      event: interaction::QUESTIONS.to_owned(),
      event_id: "evt-2".to_owned(),
      request: json!({
        "questions": [{ "id": "q1", "question": "Pick one", "options": [{ "label": "a" }] }],
      }),
    });
    state.dock_submit_form("evt-2");
    assert!(
      state.follow_error.contains("not ready"),
      "{}",
      state.follow_error
    );
  }

  fn live_state(
    script: Vec<Value>,
    prompt_delay: std::time::Duration,
    upload_delay: std::time::Duration,
  ) -> (DshState, crate::test_host::Requests) {
    let ws = crate::test_host::fake_ws_events(script);
    let (base, requests, _) = crate::test_host::fake_api(ws, true, prompt_delay, upload_delay);
    let mut state = DshState::offline();
    state.pending = Some(Config {
      base,
      token: "good".to_owned(),
    });
    state.start(std::sync::Arc::new(|| {}), false);
    (state, requests)
  }

  fn pump_until(state: &mut DshState, done: impl Fn(&DshState) -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
      state.poll_network();
      if done(state) {
        return;
      }
      thread::sleep(std::time::Duration::from_millis(5));
    }
    state.poll_network();
    assert!(done(state), "timed out waiting for host progress");
  }

  fn pump_for(state: &mut DshState, span: std::time::Duration) {
    let deadline = std::time::Instant::now() + span;
    while std::time::Instant::now() < deadline {
      state.poll_network();
      thread::sleep(std::time::Duration::from_millis(5));
    }
    state.poll_network();
  }

  fn select_fixture(state: &mut DshState) {
    state.selected = Some("ses_alpha".to_owned());
    state.transcripts.insert(
      "ses_alpha".to_owned(),
      SessionTranscript::start("ses_alpha"),
    );
  }

  #[test]
  fn waterfall_replies_reach_the_host() {
    let script = vec![
      json!({
        "type": "waterfall",
        "event": interaction::APPROVAL,
        "eventId": "evt-1",
        "agentId": "agent-1",
        "request": { "toolName": "shell", "reason": "run" },
      }),
      json!({
        "type": "waterfall",
        "event": interaction::QUESTIONS,
        "eventId": "evt-2",
        "agentId": "agent-1",
        "request": { "questions": [{ "id": "q1", "question": "Pick", "options": [{ "label": "a" }] }] },
      }),
      json!({
        "type": "waterfall",
        "event": "other/event",
        "eventId": "evt-3",
        "agentId": "agent-1",
        "request": {},
      }),
    ];
    let (mut state, requests) =
      live_state(script, std::time::Duration::ZERO, std::time::Duration::ZERO);
    select_fixture(&mut state);
    pump_until(&mut state, |state| {
      state.interactions.iter().any(|item| item.id == "evt-1")
        && state.interactions.iter().any(|item| item.id == "evt-2")
        && state.follow_error.is_empty()
    });
    assert!(
      !state.interactions.iter().any(|item| item.id == "evt-3"),
      "an unknown waterfall is delegated, not queued"
    );

    state.dock_reply_permission("evt-1", "once");
    state
      .dock
      .picks
      .insert("evt-2/q1".to_owned(), vec!["a".to_owned()]);
    state.dock_submit_form("evt-2");
    pump_until(&mut state, |state| {
      state.interactions.is_empty()
        && crate::test_host::result_args(&requests)
          .iter()
          .any(|args| args["eventId"] == "evt-3")
    });

    let args = crate::test_host::result_args(&requests);
    let reply = |id: &str| {
      args
        .iter()
        .find(|args| args["eventId"] == id)
        .cloned()
        .unwrap_or_else(|| panic!("no reply for {id}: {args:?}"))
    };
    let approval = reply("evt-1");
    assert_eq!(approval["clientId"], "client-1");
    assert_eq!(approval["outcome"]["value"], "allowed-once");
    let question = reply("evt-2");
    assert_eq!(question["outcome"]["value"]["answers"][0]["id"], "q1");
    assert_eq!(
      question["outcome"]["value"]["answers"][0]["selected"][0],
      "a"
    );
    let unknown = reply("evt-3");
    assert_eq!(unknown["outcome"], json!({ "kind": "next" }));
    assert!(
      !state.dock.picks.keys().any(|key| key.starts_with("evt-2/")),
      "answered form state is forgotten"
    );
  }

  #[test]
  fn reject_and_delegate_send_their_outcomes() {
    let script = vec![
      json!({
        "type": "waterfall",
        "event": interaction::APPROVAL,
        "eventId": "evt-4",
        "agentId": "agent-1",
        "request": { "toolName": "shell" },
      }),
      json!({
        "type": "waterfall",
        "event": interaction::APPROVAL,
        "eventId": "evt-5",
        "agentId": "agent-1",
        "request": { "toolName": "shell" },
      }),
    ];
    let (mut state, requests) =
      live_state(script, std::time::Duration::ZERO, std::time::Duration::ZERO);
    select_fixture(&mut state);
    pump_until(&mut state, |state| state.interactions.len() == 2);
    state.dock_reply_permission("evt-4", "reject");
    state.reply("evt-5", Some(interaction::next_outcome()));
    pump_until(&mut state, |state| state.interactions.is_empty());
    let args = crate::test_host::result_args(&requests);
    let outcome = |id: &str| {
      args
        .iter()
        .find(|args| args["eventId"] == id)
        .map(|args| args["outcome"].clone())
        .unwrap_or_else(|| panic!("no reply for {id}"))
    };
    assert_eq!(
      outcome("evt-4"),
      json!({ "kind": "result", "value": "rejected" })
    );
    assert_eq!(outcome("evt-5"), json!({ "kind": "next" }));
  }

  #[test]
  fn cancel_frames_drop_the_dock_entry() {
    let script = vec![
      json!({
        "type": "waterfall",
        "event": interaction::APPROVAL,
        "eventId": "evt-6",
        "agentId": "agent-1",
        "request": { "toolName": "shell" },
      }),
      json!({ "type": "cancel", "eventId": "evt-6" }),
    ];
    let (mut state, _) = live_state(script, std::time::Duration::ZERO, std::time::Duration::ZERO);
    select_fixture(&mut state);
    pump_for(&mut state, std::time::Duration::from_millis(300));
    assert!(state.interactions.is_empty());
  }

  #[test]
  fn reconnect_clears_pending_interactions() {
    let mut state = ready_state();
    state.apply(Event::Waterfall {
      event: interaction::APPROVAL.to_owned(),
      event_id: "evt-7".to_owned(),
      request: json!({ "toolName": "shell" }),
    });
    assert_eq!(state.interactions.len(), 1);
    state.apply(Event::Reconnecting("lost".to_owned()));
    assert!(
      state.interactions.is_empty(),
      "a lost generation has no live requests"
    );
  }

  #[test]
  fn send_uses_a_unique_request_id() {
    let (mut state, requests) =
      live_state(vec![], std::time::Duration::ZERO, std::time::Duration::ZERO);
    pump_until(&mut state, |state| matches!(state.conn, Conn::Ready { .. }));
    select_fixture(&mut state);
    state.draft_mut().text = "hi".to_owned();
    state.try_send_prompt();
    pump_for(&mut state, std::time::Duration::from_millis(300));
    let requests = requests.lock().unwrap();
    let body = requests
      .iter()
      .find(|(path, _, _)| path == "/api/session/prompt")
      .map(|(_, _, body)| body.clone())
      .expect("prompt request");
    let body: Value = serde_json::from_str(&body).unwrap();
    let request_id = body["payload"]["args"]["request"]["requestId"]
      .as_str()
      .unwrap_or_default()
      .to_owned();
    assert_eq!(request_id, format!("rune-{:x}-1", state.nonce));
    assert_ne!(request_id, "rune-1", "a restart must not repeat an id");
    drop(requests);
  }

  fn temp_file(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
      "dsh-rune-{tag}-{:x}.txt",
      std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0)
    ));
    std::fs::write(&path, b"payload").unwrap();
    path
  }

  #[test]
  fn sending_keeps_other_sessions_composer_state() {
    let mut state = ready_state();
    let a = session(&state);
    let b = "ses_other_composer".to_owned();
    state.attachments.insert(
      a.clone(),
      vec![Attachment {
        mime: "text/plain".to_owned(),
        name: "a.txt".to_owned(),
        bytes: Arc::from(vec![1u8, 2, 3]),
        media: None,
      }],
    );
    state
      .receipts
      .insert(a.clone(), vec![Some("rcpt-a".to_owned())]);
    state.drafts.insert(a.clone(), TextEdit::new("hello A"));
    state.drafts.insert(b.clone(), TextEdit::new("keep B"));
    state
      .receipts
      .insert(b.clone(), vec![Some("rcpt-b".to_owned())]);

    state.send_in_flight = Some(a.clone());
    state.sent_text = "hello A".to_owned();
    state.sent_receipts = 1;
    state.prompt_tx.send(Ok(())).unwrap();
    state.poll_network();

    assert_eq!(state.drafts[&a].text, "", "A's sent prefix clears");
    assert!(
      state.attachments[&a].is_empty(),
      "A's sent receipt is consumed"
    );
    assert_eq!(state.drafts[&b].text, "keep B", "B's draft is untouched");
    assert_eq!(
      state.receipts[&b],
      vec![Some("rcpt-b".to_owned())],
      "B's receipt is untouched"
    );
    assert_eq!(
      state.attachments.get(&b).map(Vec::len).unwrap_or_default(),
      0,
      "B never owned A's attachment"
    );
  }
  #[test]
  fn cancelled_upload_does_not_attach() {
    let (mut state, _) = live_state(
      vec![],
      std::time::Duration::ZERO,
      std::time::Duration::from_millis(150),
    );
    pump_until(&mut state, |state| matches!(state.conn, Conn::Ready { .. }));
    select_fixture(&mut state);
    state.start_upload(temp_file("cancel"));
    let id = state.uploading["ses_alpha"][0].id.clone();
    state.composer_cancel_upload(&id);
    pump_for(&mut state, std::time::Duration::from_millis(400));
    assert!(state.composer_attachments().is_empty());
    assert!(
      state
        .uploading
        .get("ses_alpha")
        .is_none_or(|items| items.is_empty())
    );
  }

  #[test]
  fn concurrent_uploads_all_attach() {
    let (mut state, _) = live_state(
      vec![],
      std::time::Duration::ZERO,
      std::time::Duration::from_millis(80),
    );
    pump_until(&mut state, |state| matches!(state.conn, Conn::Ready { .. }));
    select_fixture(&mut state);
    state.start_upload(temp_file("one"));
    state.start_upload(temp_file("two"));
    pump_until(&mut state, |state| state.composer_attachments().len() == 2);
    assert_eq!(state.composer_uploading().len(), 0);
  }
  #[test]
  fn workspace_changes_events_are_tracked() {
    let mut state = state();
    let session = session(&state);
    let event = json!({
      "seq": 5,
      "time": NOW_MS_BASE,
      "type": "workspace/changes",
      "data": { "turn": 2 },
    });
    state.apply_durable(&session, event);
    assert_eq!(state.changes_events.get(&2), Some(&5));
  }

  #[test]
  fn changes_summary_and_diff_parse_into_the_panel_state() {
    let mut state = state();
    let summary = json!({
      "turn": 2,
      "cwd": "/work",
      "total": 1,
      "added": 3,
      "deleted": 1,
      "files": [{ "path": "src/main.rs", "display": "src/main.rs", "added": 3, "deleted": 1 }],
    });
    assert!(state.apply_changes_summary(&summary));
    assert_eq!(state.changes.as_ref().expect("summary").files.len(), 1);
    let diff = json!({
      "kind": "text",
      "path": "src/main.rs",
      "display": "src/main.rs",
      "before": true,
      "after": true,
      "coarse": false,
      "hunks": [{ "oldStart": 1, "oldLines": 1, "newStart": 1, "newLines": 1, "lines": ["-a", "+b"] }],
    });
    assert!(state.apply_changes_diff(&diff));
    let text = state.changes_diff.as_ref().expect("diff").text(1000);
    assert!(text.contains("+b"), "{text}");
  }

  #[test]
  fn refresh_changes_without_events_reports_the_error() {
    let mut state = state();
    state.refresh_changes();
    assert!(state.changes_error.contains("no workspace changes"));
  }

  #[test]
  fn begin_settings_edit_fills_the_namespace_value() {
    let mut state = ready_state();
    state.settings = Some(fixture_settings());
    state.settings_selected = Some("agent-default-model".to_owned());
    state.begin_settings_edit();
    assert!(state.settings_editing);
    assert!(
      state.settings_edit.text.contains("deepseek-chat"),
      "{}",
      state.settings_edit.text
    );
  }

  #[test]
  fn save_settings_edit_rejects_invalid_json() {
    let mut state = ready_state();
    state.settings = Some(fixture_settings());
    state.settings_selected = Some("agent-default-model".to_owned());
    state.begin_settings_edit();
    state.settings_edit.text = "{".to_owned();
    state.save_settings_edit();
    assert!(state.settings_error.contains("invalid JSON"));
    assert!(state.settings_editing);
  }

  #[test]
  fn save_settings_edit_without_a_connection_reports_the_error() {
    let mut state = state();
    state.settings = Some(fixture_settings());
    state.settings_selected = Some("agent-default-model".to_owned());
    state.begin_settings_edit();
    state.save_settings_edit();
    assert!(state.settings_error.contains("not connected"));
  }

  #[test]
  fn apply_settings_namespace_updates_the_entry() {
    let mut state = ready_state();
    state.settings = Some(fixture_settings());
    let value = json!({
      "ns": "agent-default-model",
      "revision": 9,
      "value": { "provider": "deepseek", "model": "deepseek-reasoner" },
      "user": { "model": "deepseek-reasoner" },
    });
    assert!(state.apply_settings_namespace(&value));
    let entry = state
      .settings
      .as_ref()
      .expect("settings")
      .namespaces
      .iter()
      .find(|ns| ns.ns == "agent-default-model")
      .expect("entry");
    assert_eq!(entry.revision, 9);
    assert_eq!(entry.value["model"], "deepseek-reasoner");
  }

  #[test]
  fn apply_default_model_without_a_connection_reports_the_error() {
    let mut state = state();
    state.settings = Some(fixture_settings());
    state.apply_default_model();
    assert!(state.settings_error.contains("not connected"));
  }

  #[test]
  fn settings_reply_loads_namespaces() {
    let mut state = ready_state();
    let value = json!({
      "writable": true,
      "namespaces": [
        { "ns": "connection", "revision": 2, "value": { "reconnect": true } },
        { "ns": "agent-default-model", "revision": 1, "value": { "model": "deepseek-chat" } },
      ],
    });
    assert!(state.apply_settings(&value));
    let settings = state.settings.as_ref().expect("settings");
    assert_eq!(settings.namespaces.len(), 2);
    assert_eq!(settings.namespaces[0].ns, "agent-default-model");
    assert_eq!(
      state.settings_selected.as_deref(),
      Some("agent-default-model"),
      "the first namespace is selected"
    );
  }

  #[test]
  fn refresh_settings_without_a_connection_reports_the_error() {
    let mut state = state();
    state.refresh_settings();
    assert!(state.settings_error.contains("not connected"));
  }

  #[test]
  fn jobs_frame_updates_rows_and_opens_the_tab() {
    let mut state = ready_state();
    let session = "ses_alpha";
    state.selected = Some(session.to_owned());
    state
      .transcripts
      .insert(session.to_owned(), SessionTranscript::start(session));
    let frame = json!({
      "type": "rows",
      "jobs": [
        { "id": "bash-1", "kind": "bash", "label": "cargo test", "status": "running", "progress": "3/10", "startedAt": 1 },
        { "id": "bash-2", "kind": "bash", "label": "pnpm build", "status": "completed", "startedAt": 2 },
      ],
    });
    assert!(state.apply_jobs_frame(&frame));
    assert_eq!(state.jobs.len(), 2);
    assert!(
      state
        .jobs
        .iter()
        .any(|row| row.id == "bash-1" && row.live())
    );
    let tabs = state
      .side
      .sessions
      .get(session)
      .map(|side| side.tab_state.tabs.all.clone())
      .unwrap_or_default();
    assert!(
      tabs.iter().any(|key| key.starts_with("dsh-jobs:")),
      "tabs: {tabs:?}"
    );
  }

  #[test]
  fn kill_job_without_a_connection_reports_the_error() {
    let mut state = state();
    state.kill_job("bash-1");
    assert!(state.jobs_error.contains("not connected"));
  }

  #[test]
  fn selecting_a_parent_places_the_subagents_tab() {
    let mut state = DshState::offline();
    state.sessions = fixture_sessions_with_child();
    state.select("ses_alpha_fixture");
    let tabs = state
      .side
      .sessions
      .get("ses_alpha_fixture")
      .map(|side| side.tab_state.tabs.all.clone())
      .unwrap_or_default();
    assert!(
      tabs.iter().any(|key| key.starts_with("dsh-subagents:")),
      "tabs: {tabs:?}"
    );
    let region = opencode_feature_panels::state::resolve_side_region(&state).expect("region");
    let keys: Vec<&str> = region
      .entries
      .iter()
      .map(|entry| entry.key.as_str())
      .collect();
    assert!(
      keys.iter().any(|key| key.starts_with("dsh-subagents:")),
      "entries: {keys:?}"
    );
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

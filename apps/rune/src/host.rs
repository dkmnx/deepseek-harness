//! DSH host state, transport events, and the reused `session-view` contract.

use std::sync::mpsc::Receiver;

use opencode_kit::model::Transcript;
use rune::TextEdit;
use rune_knobs::Knobs;
use session_view::{TimelineHost, ViewState};

use crate::NOW_MS_BASE;
use crate::model::adapter::{SESSION_ID, fixture_transcript};
use crate::session::SessionSummary;
use crate::transport::{self, Config, Event};

/// Connection state shown in the shell.
#[derive(Debug, Default)]
pub enum Conn {
  /// No host configured yet.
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

/// Host state: connection, session rows, filter text, and the reused view state.
pub struct DshState {
  pub(crate) conn: Conn,
  pub(crate) last_error: String,
  pub(crate) sessions: Vec<SessionSummary>,
  pub(crate) filter: TextEdit,
  pub(crate) events: Option<Receiver<Event>>,
  pub(crate) pending: Option<Config>,
  pub(crate) show_timeline: bool,
  pub(crate) transcript: Transcript,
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
    let conn = if headless {
      Conn::Disconnected
    } else if pending.is_some() {
      Conn::Connecting
    } else {
      Conn::AuthRequired("set DSH_TOKEN or pass --token-stdin".to_owned())
    };
    Self {
      conn,
      last_error: String::new(),
      sessions: Vec::new(),
      filter: TextEdit::new(""),
      events: None,
      pending,
      show_timeline: false,
      transcript: fixture_transcript(),
      knobs: Knobs::default(),
      clock: 0.0,
      now_ms: NOW_MS_BASE,
      view: ViewState::default(),
    }
  }

  /// Starts the connection worker, or stays offline for headless scenes.
  pub fn start(&mut self, wake: rune::Waker, headless: bool) {
    if headless {
      self.pending = None;
      return;
    }
    if let Some(config) = self.pending.take() {
      self.events = Some(transport::spawn(config, wake));
    }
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
    Some(SESSION_ID)
  }

  fn transcript(&self, session: &str) -> Option<&Transcript> {
    (session == SESSION_ID).then_some(&self.transcript)
  }

  session_view::delegate_view_state!(view);
}

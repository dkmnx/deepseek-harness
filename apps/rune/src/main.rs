//! DSH Rune shell: host connection, session list, and the reused timeline.

use rune::TextStyle;
use rune::{Cx, El, Tx, Waker, col, row, text, text_input};

use host::{Conn, DshState};
use model::adapter::SESSION_ID;
use session::SessionSummary;
use session_view::palette::Pal;

mod host;
mod model;
mod p0_apis;
mod session;
mod transport;

/// Fixed wall-clock base so headless snapshots are deterministic.
pub(crate) const NOW_MS_BASE: i64 = 1_700_000_000_000;

fn setup(s: &mut DshState, waker: Waker) {
  let headless = host::headless();
  s.view.setup(waker.clone(), headless);
  s.start(waker, headless);
}

fn poll(s: &mut DshState, now: f64, tx: &mut Tx) -> bool {
  s.clock = now;
  s.now_ms = NOW_MS_BASE + (now * 1000.0) as i64;
  let mut changed = false;
  let events = s.events.take();
  if let Some(events) = &events {
    while let Ok(event) = events.try_recv() {
      s.apply(event);
      changed = true;
    }
  }
  s.events = events;
  changed | session_view::poll(s, now, tx)
}

fn short_id(id: &str) -> String {
  let chars: Vec<char> = id.chars().collect();
  if chars.len() <= 18 {
    return id.to_owned();
  }
  let head: String = chars.iter().take(8).collect();
  let tail: String = chars.iter().skip(chars.len() - 6).collect();
  format!("{head}…{tail}")
}

fn cwd_label(cwd: &Option<String>) -> String {
  cwd
    .as_deref()
    .and_then(|path| path.rsplit(['\\', '/']).next())
    .unwrap_or_default()
    .to_owned()
}

fn session_row(summary: &SessionSummary, p: &Pal) -> El {
  let (marker, color) = if summary.running {
    ("●", p.success)
  } else if summary.agent_available {
    ("●", p.muted)
  } else {
    ("○", p.faint)
  };
  let id = short_id(&summary.session_id);
  let label = if summary.blank {
    format!("{id} (new)")
  } else {
    id
  };
  let cwd = cwd_label(&summary.cwd);
  row()
    .key(&summary.session_id)
    .h(28.0)
    .w_full()
    .radius(6.0)
    .px(8.0)
    .gap(8.0)
    .center_y()
    .child(text(marker).color(color))
    .child(text(label).color(p.text))
    .children((!cwd.is_empty()).then(|| text(cwd).color(p.muted)))
}

fn status(s: &DshState, p: &Pal) -> El {
  let detail = match &s.conn {
    Conn::AuthRequired(message) | Conn::Refused(message) => message.clone(),
    Conn::Ready { home } => home.clone(),
    Conn::Connecting => {
      if s.last_error.is_empty() {
        format!("{} sessions", s.sessions.len())
      } else {
        s.last_error.clone()
      }
    }
    Conn::Disconnected => String::new(),
  };
  col()
    .w_full()
    .gap(4.0)
    .child(text(s.conn.label()).color(p.text))
    .child(text(detail).color(p.muted))
}

fn view(s: &DshState, cx: &mut Cx<DshState>) -> El {
  session_view::scroller::set_device_scale(cx.env().scale);
  let p = session_view::palette::pal(cx.system_dark());
  let query = s.filter.text.as_str();
  let mut visible: Vec<&SessionSummary> = s
    .sessions
    .iter()
    .filter(|summary| summary.matches(query))
    .collect();
  visible.sort_by_key(|summary| std::cmp::Reverse(summary.updated_at));
  let rows: Vec<El> = visible
    .iter()
    .map(|summary| session_row(summary, &p))
    .collect();

  let sidebar = col()
    .key("dsh-sidebar")
    .w(300.0)
    .h_full()
    .fill(p.bg_deep)
    .padding(10.0)
    .gap(8.0)
    .child(text("Sessions").color(p.text))
    .child(
      row()
        .w_full()
        .radius(6.0)
        .fill(p.layer1)
        .padding(6.0)
        .child(
          text_input(&s.filter, TextStyle::new(13.0, 440.0))
            .key("dsh-filter")
            .label("Filter sessions")
            .on_edit(|s: &mut DshState| &mut s.filter),
        ),
    )
    .child(col().key("dsh-sessions").w_full().children(rows));

  let body = if s.show_timeline {
    col()
      .key("dsh-timeline")
      .w_full()
      .grow(1.0)
      .shrink()
      .min_h(0.0)
      .child(session_view::read_only(
        s,
        &p,
        SESSION_ID,
        Some(&s.transcript),
      ))
  } else {
    col()
      .key("dsh-empty")
      .w_full()
      .child(text("Select a session to read its transcript.").color(p.muted))
  };

  let main = col()
    .key("dsh-main")
    .grow(1.0)
    .h_full()
    .radius(10.0)
    .fill(p.bg_base)
    .padding(18.0)
    .gap(10.0)
    .child(status(s, &p))
    .child(body);

  col()
    .key("dsh-root")
    .w_full()
    .h_full()
    .fill(p.bg_deep)
    .padding(8.0)
    .child(row().w_full().h_full().gap(8.0).child(sidebar).child(main))
    .children(session_view::overlays(s, &p, cx))
}

fn main() {
  if std::env::args().any(|arg| arg == "--sessions") {
    let (base, token) = host::connection_config();
    let Some(token) = token.filter(|value| !value.is_empty()) else {
      eprintln!("set DSH_TOKEN or pass --token-stdin");
      std::process::exit(1);
    };
    match transport::fetch_sessions(&transport::Config { base, token }) {
      Ok(sessions) => {
        println!("{}", serde_json::to_string(&sessions).unwrap_or_default());
      }
      Err(error) => {
        eprintln!("{error}");
        std::process::exit(1);
      }
    }
    return;
  }

  let spec = rune::AppSpec {
    scenes: &[
      ("list", |s: &mut DshState| {
        s.conn = Conn::Ready {
          home: "/work/deepseek-harness".to_owned(),
        };
        s.sessions = host::fixture_sessions();
      }),
      ("auth", |s: &mut DshState| {
        s.conn = Conn::AuthRequired("set DSH_TOKEN or pass --token-stdin".to_owned());
      }),
      ("filtered", |s: &mut DshState| {
        s.conn = Conn::Ready {
          home: "/work/deepseek-harness".to_owned(),
        };
        s.sessions = host::fixture_sessions();
        s.filter = rune::TextEdit::new("alpha");
      }),
      ("session", |s: &mut DshState| {
        s.show_timeline = true;
        s.transcript = model::adapter::fixture_transcript();
      }),
    ],
    fonts: rune_theme_opencode::FONTS,
    families: rune_theme_opencode::FAMILIES,
    setup: Some(setup),
    poll: Some(poll),
    ..rune::AppSpec::new("DSH (Rune)", (1280.0, 820.0), DshState::fresh, view)
  };
  rune::run(spec);
}
#[cfg(test)]
mod ui_tests {
  use super::*;
  use rune::rune_a11y::{Action as A11yAction, ActionData};
  use rune::{Env, Runtime};

  fn state() -> DshState {
    let mut state = DshState::fresh();
    state.conn = Conn::Ready {
      home: "/work/deepseek-harness".to_owned(),
    };
    state.sessions = host::fixture_sessions();
    state.pending = None;
    state
  }

  #[test]
  fn typing_the_filter_updates_the_query() {
    let mut runtime = Runtime::new(state(), view, (1280.0, 820.0), Env::new(true, 1.0));
    runtime.frame(0.0);
    assert!(runtime.accessibility_action(
      "dsh-filter",
      A11yAction::SetValue,
      Some(ActionData::Value("alpha".into())),
    ));
    runtime.frame(0.0);
    assert_eq!(runtime.state.filter.text, "alpha");
    let visible = runtime
      .state
      .sessions
      .iter()
      .filter(|summary| summary.matches(&runtime.state.filter.text))
      .count();
    assert_eq!(visible, 1, "only the alpha fixture row matches");
  }
}

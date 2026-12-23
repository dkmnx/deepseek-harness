//! DSH Rune shell: host connection, session list, and the reused timeline.

use rune::TextStyle;
use rune::{Cx, El, Tx, Waker, col, row, text, text_input};

use host::{Conn, DshState};
use session::SessionSummary;
use session_view::palette::Pal;

mod assistant_stream;
mod changes;
mod host;
mod interaction;
mod job;
mod model;
mod p0_apis;
mod session;
mod settings;
mod sidecar;
#[cfg(test)]
mod test_host;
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
  let mut changed = s.poll_network();
  changed |= session_view::poll(s, now, tx);
  changed |= session_view::dock::permission::sync(s);
  changed |= session_view::dock::question::poll(s, now, tx);
  let shown = session_view::dock::shown(s);
  if shown != s.dock_shown {
    s.dock_shown = shown;
    session_view::dock::morph(s, tx);
    changed = true;
  }
  changed
}

/// Routes keys the reused dock owns, then the shell's delegate chord and permission Escape.
fn on_key(s: &mut DshState, ev: &rune::KeyEvent, tx: &mut Tx) -> bool {
  if session_view::dock::question_key(s, ev, tx) {
    return true;
  }
  if session_view::dock::permission::asked(s).is_none() {
    return false;
  }
  let mods = ev.mods;
  let chord = (mods.ctrl || mods.cmd)
    && mods.shift
    && matches!(&ev.key, rune::Key::Text(text) if text.eq_ignore_ascii_case("d"));
  if ev.key == rune::Key::Escape || chord {
    s.delegate_shown();
    return true;
  }
  false
}

pub(crate) fn short_id(id: &str) -> String {
  let chars: Vec<char> = id.chars().collect();
  if chars.len() <= 18 {
    return id.to_owned();
  }
  let head: String = chars.iter().take(8).collect();
  let tail: String = chars.iter().skip(chars.len() - 6).collect();
  format!("{head}…{tail}")
}

pub(crate) fn cwd_label(cwd: &Option<String>) -> String {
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
  let id = summary.session_id.clone();
  row()
    .key(&summary.session_id)
    .h(28.0)
    .w_full()
    .radius(6.0)
    .px(8.0)
    .gap(8.0)
    .center_y()
    .on_press(move |s: &mut DshState| s.select(&id))
    .child(text(marker).color(color))
    .child(text(label).color(p.text))
    .children((!cwd.is_empty()).then(|| text(cwd).color(p.muted)))
}

fn status(s: &DshState, p: &Pal) -> El {
  let detail = if !s.follow_error.is_empty() {
    s.follow_error.clone()
  } else {
    match &s.conn {
      Conn::AuthRequired(message) | Conn::Refused(message) | Conn::Failed(message) => {
        message.clone()
      }
      Conn::Ready { home } if !s.last_error.is_empty() => s.last_error.clone(),
      Conn::Ready { home } => home.clone(),
      Conn::Connecting => {
        if s.last_error.is_empty() {
          format!("{} sessions", s.sessions.len())
        } else {
          s.last_error.clone()
        }
      }
      Conn::Disconnected => String::new(),
    }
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

  let hits: Vec<El> = s
    .search_items
    .iter()
    .map(|item| {
      let id = item.session_id.clone();
      row()
        .key(format!("hit-{}", item.session_id))
        .w_full()
        .radius(6.0)
        .px(8.0)
        .py(4.0)
        .gap(6.0)
        .on_press(move |s: &mut DshState| s.select(&id))
        .child(text(short_id(&item.session_id)).color(p.text))
        .child(text(item.snippet.clone()).color(p.muted))
    })
    .collect();
  let search_note = if s.search_error.is_empty() {
    String::new()
  } else {
    s.search_error.clone()
  };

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
            .on_edit(|s: &mut DshState| &mut s.filter)
            .on_submit(|s: &mut DshState, _tx: &mut Tx| s.request_search()),
        ),
    )
    .children((!search_note.is_empty()).then(|| text(search_note).color(p.danger)))
    .children((!hits.is_empty()).then(|| {
      col()
        .key("dsh-search-hits")
        .w_full()
        .gap(4.0)
        .child(text("Host matches").color(p.muted))
        .children(hits)
    }))
    .child(col().key("dsh-sessions").w_full().children(rows));

  let older = s
    .selected
    .as_ref()
    .and_then(|session| s.transcripts.get(session))
    .is_some_and(|transcript| transcript.has_more);
  let body = match (s.selected.clone(), s.selected_transcript()) {
    (Some(session), Some(transcript)) => col()
      .key("dsh-timeline")
      .w_full()
      .grow(1.0)
      .shrink()
      .min_h(0.0)
      .children(older.then(|| {
        row()
          .key("dsh-older")
          .w_full()
          .padding(6.0)
          .child(text("Earlier history is not loaded.").color(p.muted))
      }))
      .child(session_view::read_only(s, &p, &session, Some(transcript))),
    _ => col()
      .key("dsh-empty")
      .w_full()
      .child(text("Select a session to read its transcript.").color(p.muted)),
  };

  let pending = s.interactions.len();
  let permission = session_view::dock::permission::asked(s).is_some();
  let pending_row = (pending > 0).then(|| {
    row()
      .key("dsh-pending")
      .w_full()
      .gap(8.0)
      .center_y()
      .child(text(format!("Request 1 of {pending}")).color(p.muted))
      .children(permission.then(|| {
        row()
          .key("dsh-delegate")
          .radius(6.0)
          .px(8.0)
          .h(24.0)
          .center_y()
          .fill(p.layer1)
          .on_press(|s: &mut DshState| s.delegate_shown())
          .child(text("Delegate").color(p.text))
      }))
  });
  let composer_note = if s.send_error.is_empty() {
    String::new()
  } else {
    s.send_error.clone()
  };

  let main = col()
    .key("dsh-main")
    .grow(1.0)
    .h_full()
    .radius(10.0)
    .fill(p.bg_base)
    .padding(18.0)
    .gap(10.0)
    .child(
      row()
        .key("dsh-header")
        .w_full()
        .gap(8.0)
        .center_y()
        .child(status(s, &p))
        .child(
          row()
            .key("dsh-changes-button")
            .radius(6.0)
            .px(8.0)
            .h(24.0)
            .center_y()
            .fill(p.layer1)
            .on_press(|s: &mut DshState| s.open_changes_panel())
            .child(text("Changes").color(p.text)),
        )
        .child(
          row()
            .key("dsh-settings-button")
            .radius(6.0)
            .px(8.0)
            .h(24.0)
            .center_y()
            .fill(p.layer1)
            .on_press(|s: &mut DshState| s.open_settings_panel())
            .child(text("Settings").color(p.text)),
        )
        .children(opencode_feature_panels::view::side_toggle(s, &p)),
    )
    .child(body)
    .children(pending_row)
    .children((!composer_note.is_empty()).then(|| text(composer_note).color(p.danger)))
    .child(session_view::composer::composer(s, &p));

  let side =
    opencode_feature_panels::view::side_region(s, &p, cx.window_size().0, 0.0, [0.0, 0.0], cx);
  col()
    .key("dsh-root")
    .w_full()
    .h_full()
    .fill(p.bg_deep)
    .padding(8.0)
    .child(
      row()
        .w_full()
        .h_full()
        .gap(8.0)
        .child(sidebar)
        .child(main)
        .child(side),
    )
    .children(session_view::overlays(s, &p, cx))
}

/// Folds a snapshot through the app's own `adopt_snapshot`; returns message, part, and drop counts.
fn fold_records(
  session: &str,
  records: Vec<serde_json::Value>,
  cursor: u64,
  has_more: bool,
) -> (usize, usize, u64) {
  let mut state = host::DshState::offline();
  state.selected = Some(session.to_owned());
  state
    .transcripts
    .insert(session.to_owned(), host::SessionTranscript::start(session));
  state.adopt_snapshot(records, cursor, has_more, None);
  let Some(transcript) = state.transcripts.get(session) else {
    return (0, 0, 0);
  };
  let parts = transcript
    .model
    .messages
    .iter()
    .map(|message| match message {
      opencode_kit::model::Message::Assistant(assistant) => assistant.parts.len(),
      _ => 1,
    })
    .sum();
  (transcript.model.messages.len(), parts, transcript.dropped)
}

/// Opens the `$events` generation and waits for its ready frame.
fn live_connection(config: transport::Config) -> transport::Connection {
  let connection = transport::spawn(config, std::sync::Arc::new(|| {}));
  match connection
    .events
    .recv_timeout(std::time::Duration::from_secs(15))
  {
    Ok(transport::Event::Ready { .. }) => connection,
    other => {
      eprintln!("event stream not ready: {other:?}");
      std::process::exit(1);
    }
  }
}

/// Reads the host and token or exits with the standard message.
fn diagnostic_config() -> transport::Config {
  let (base, token) = host::connection_config();
  let Some(token) = token.filter(|value| !value.is_empty()) else {
    eprintln!("set DSH_TOKEN or pass --token-stdin");
    std::process::exit(1);
  };
  transport::Config { base, token }
}

fn main() {
  if let Some(index) = std::env::args().position(|arg| arg == "--changes-probe") {
    let Some(session) = std::env::args().nth(index + 1) else {
      eprintln!("usage: dsh-rune --changes-probe <sessionId>");
      std::process::exit(1);
    };
    let config = diagnostic_config();
    let _connection = live_connection(config.clone());
    let shared = _connection.shared.clone();
    let stream = transport::follow::open(
      config.clone(),
      session.clone(),
      std::sync::Arc::new(|| {}),
      None,
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut change: Option<(u64, i64)> = None;
    while std::time::Instant::now() < deadline {
      let Ok(event) = stream
        .events
        .recv_timeout(std::time::Duration::from_millis(500))
      else {
        continue;
      };
      match event {
        transport::follow::FollowEvent::Snapshot { records, .. } => {
          for record in records {
            if record["type"] != "event" || record["event"]["type"] != "workspace/changes" {
              continue;
            }
            let seq = record["event"]["seq"].as_u64().unwrap_or_default();
            let turn = record["event"]["data"]["turn"].as_i64().unwrap_or_default();
            if turn > 0 && change.is_none_or(|(seen, _)| seq > seen) {
              change = Some((seq, turn));
            }
          }
          break;
        }
        transport::follow::FollowEvent::Entry { event } => {
          if event["type"] == "workspace/changes" {
            let seq = event["seq"].as_u64().unwrap_or_default();
            let turn = event["data"]["turn"].as_i64().unwrap_or_default();
            if turn > 0 && change.is_none_or(|(seen, _)| seq > seen) {
              change = Some((seq, turn));
            }
          }
        }
        transport::follow::FollowEvent::Closed => break,
        _ => {}
      }
    }
    let Some((seq, turn)) = change else {
      println!("{}", serde_json::json!({ "found": false }));
      std::process::exit(1);
    };
    let summary = transport::changes_summary(&shared, &config.base, &session, seq)
      .map(|value| {
        serde_json::json!({
          "turn": value["turn"],
          "total": value["total"],
          "added": value["added"],
          "deleted": value["deleted"],
          "files": value["files"].as_array().map(Vec::len).unwrap_or(0),
        })
      })
      .map_err(|error| serde_json::json!({ "error": error }))
      .unwrap_or_else(|error| error);
    let diff = transport::changes_diff(&shared, &config.base, &session, seq, 0)
      .map(|value| {
        serde_json::json!({
          "kind": value["kind"],
          "hunks": value["hunks"].as_array().map(Vec::len).unwrap_or(0),
        })
      })
      .map_err(|error| serde_json::json!({ "error": error }))
      .unwrap_or_else(|error| error);
    println!(
      "{}",
      serde_json::json!({ "found": true, "seq": seq, "turn": turn, "summary": summary, "diff": diff })
    );
    return;
  }

  if let Some(index) = std::env::args().position(|arg| arg == "--settings-write-probe") {
    let (Some(ns), Some(patch)) = (
      std::env::args().nth(index + 1),
      std::env::args().nth(index + 2),
    ) else {
      eprintln!("usage: dsh-rune --settings-write-probe <ns> <json-patch>");
      std::process::exit(1);
    };
    let patch: serde_json::Value = match serde_json::from_str(&patch) {
      Ok(value) => value,
      Err(error) => {
        eprintln!("invalid patch: {error}");
        std::process::exit(1);
      }
    };
    let config = diagnostic_config();
    let connection = live_connection(config.clone());
    let shared = connection.shared.clone();
    let describe = transport::settings_describe(&shared, &config.base).unwrap_or_else(|error| {
      eprintln!("{error}");
      std::process::exit(1);
    });
    let revision = describe["namespaces"]
      .as_array()
      .into_iter()
      .flatten()
      .find(|namespace| namespace["ns"] == ns.as_str())
      .map(|namespace| namespace["revision"].as_i64().unwrap_or_default())
      .unwrap_or_default();
    match transport::settings_update(&shared, &config.base, &ns, patch, revision) {
      Ok(value) => println!(
        "{}",
        serde_json::json!({ "ns": value["ns"], "revision": value["revision"] })
      ),
      Err(error) => {
        eprintln!("{error}");
        std::process::exit(1);
      }
    }
    return;
  }

  if std::env::args().any(|arg| arg == "--settings-probe") {
    let config = diagnostic_config();
    let _connection = live_connection(config.clone());
    let shared = _connection.shared.clone();
    match transport::settings_describe(&shared, &config.base) {
      Ok(value) => {
        let namespaces = value["namespaces"].as_array().cloned().unwrap_or_default();
        let names: Vec<String> = namespaces
          .iter()
          .filter_map(|namespace| namespace["ns"].as_str().map(str::to_owned))
          .collect();
        let models = namespaces
          .iter()
          .find(|namespace| namespace["ns"] == "models")
          .map(|namespace| namespace["values"].clone())
          .unwrap_or(serde_json::Value::Null);
        println!(
          "{}",
          serde_json::json!({
            "writable": value["writable"],
            "namespaces": names,
            "models": models,
          })
        );
      }
      Err(error) => {
        eprintln!("{error}");
        std::process::exit(1);
      }
    }
    return;
  }

  if let Some(index) = std::env::args().position(|arg| arg == "--jobs-probe") {
    let Some(session) = std::env::args().nth(index + 1) else {
      eprintln!("usage: dsh-rune --jobs-probe <sessionId>");
      std::process::exit(1);
    };
    let config = diagnostic_config();
    let payload = serde_json::json!({ "args": { "request": { "sessionId": session } } });
    let stream = transport::stream::open(
      config,
      "job/list".to_owned(),
      payload,
      std::sync::Arc::new(|| {}),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let mut summary = serde_json::json!({ "rows": 0, "received": false });
    while std::time::Instant::now() < deadline {
      let Ok(event) = stream
        .events
        .recv_timeout(std::time::Duration::from_millis(500))
      else {
        continue;
      };
      match event {
        transport::stream::StreamEvent::Item(value) => {
          if let Some(rows) = job::parse_frame(&value) {
            summary["rows"] = rows.len().into();
            summary["received"] = true.into();
            break;
          }
        }
        transport::stream::StreamEvent::Closed => break,
      }
    }
    println!("{}", serde_json::to_string(&summary).unwrap_or_default());
    if summary["received"] == false {
      std::process::exit(1);
    }
    return;
  }

  if let Some(index) = std::env::args().position(|arg| arg == "--sidecar-probe") {
    let explicit = std::env::args().nth(index + 1);
    let Some(path) = explicit
      .map(std::path::PathBuf::from)
      .or_else(sidecar::locate)
    else {
      eprintln!("usage: dsh-rune --sidecar-probe [<path-to-sidecar>]");
      std::process::exit(1);
    };
    let mut state = host::DshState::offline();
    state.wake = Some(std::sync::Arc::new(|| {}));
    state.start_sidecar(path);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while std::time::Instant::now() < deadline {
      state.poll_network();
      if state.sessions_loaded
        || matches!(
          state.conn,
          Conn::AuthRequired(_) | Conn::Refused(_) | Conn::Failed(_)
        )
      {
        break;
      }
      std::thread::sleep(std::time::Duration::from_millis(200));
    }
    let loaded = state.sessions_loaded;
    let failure = match &state.conn {
      Conn::Failed(message) | Conn::Refused(message) | Conn::AuthRequired(message) => {
        message.clone()
      }
      _ => state.last_error.clone(),
    };
    println!(
      "{}",
      serde_json::json!({
        "sessionsLoaded": loaded,
        "sessions": state.sessions.len(),
        "conn": state.conn.label(),
        "error": if loaded { String::new() } else { failure },
      })
    );
    drop(state);
    if !loaded {
      std::process::exit(1);
    }
    return;
  }

  if let Some(index) = std::env::args().position(|arg| arg == "--create") {
    let Some(cwd) = std::env::args().nth(index + 1) else {
      eprintln!("usage: dsh-rune --create <cwd>");
      std::process::exit(1);
    };
    let config = diagnostic_config();
    let connection = live_connection(config.clone());
    let Some(cookie) = connection.shared.cookie() else {
      eprintln!("no cookie");
      std::process::exit(1);
    };
    match transport::rpc(
      &config.base,
      &cookie,
      "session/create",
      serde_json::json!({ "request": { "cwd": cwd } }),
    ) {
      Ok(value) => println!("{}", value["sessionId"].as_str().unwrap_or_default()),
      Err(error) => {
        eprintln!("{error}");
        std::process::exit(1);
      }
    }
    return;
  }

  if let Some(index) = std::env::args().position(|arg| arg == "--send") {
    let (Some(session), Some(text)) = (
      std::env::args().nth(index + 1),
      std::env::args().nth(index + 2),
    ) else {
      eprintln!("usage: dsh-rune --send <sessionId> <text>");
      std::process::exit(1);
    };
    let config = diagnostic_config();
    let connection = live_connection(config.clone());
    let shared = connection.shared;
    let receipt = match transport::upload(
      &shared,
      &config.base,
      &session,
      "rune-attach.txt",
      b"attached by dsh-rune\n",
    ) {
      Ok(receipt) => receipt,
      Err(error) => {
        eprintln!("upload failed: {error}");
        std::process::exit(1);
      }
    };
    let content = serde_json::json!([
      { "type": "text", "text": text },
      { "type": "file", "receiptId": receipt },
    ]);
    let request_id = format!("rune-diag-{:x}", host::process_nonce());
    match transport::prompt(&shared, &config.base, &request_id, &session, content) {
      Ok(()) => println!(
        "{}",
        serde_json::json!({ "accepted": true, "receipt": receipt })
      ),
      Err(error) => {
        eprintln!("prompt failed: {error}");
        std::process::exit(1);
      }
    }
    return;
  }

  if let Some(index) = std::env::args().position(|arg| arg == "--follow") {
    let Some(session) = std::env::args().nth(index + 1) else {
      eprintln!("usage: dsh-rune --follow <sessionId>");
      std::process::exit(1);
    };
    let config = diagnostic_config();
    // The app holds the `$events` generation open while it follows, so the diagnostic does too.
    let _connection = live_connection(config.clone());
    let stream = transport::follow::open(config, session.clone(), std::sync::Arc::new(|| {}), None);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut summary = serde_json::json!({
      "snapshot": false,
      "cursor": 0,
      "records": 0,
      "entries": 0,
      "frames": 0,
      "types": Vec::<String>::new(),
    });
    while std::time::Instant::now() < deadline {
      let Ok(event) = stream
        .events
        .recv_timeout(std::time::Duration::from_millis(500))
      else {
        continue;
      };
      match event {
        transport::follow::FollowEvent::Snapshot {
          records,
          cursor,
          has_more,
          ..
        } => {
          summary["snapshot"] = true.into();
          summary["cursor"] = cursor.into();
          summary["records"] = records.len().into();
          summary["hasMore"] = has_more.into();
          let types: Vec<String> = records
            .iter()
            .filter_map(|record| record["event"]["type"].as_str().map(str::to_owned))
            .collect();
          summary["types"] = serde_json::json!(types);
          let folded = fold_records(&session, records, cursor, has_more);
          summary["messages"] = folded.0.into();
          summary["parts"] = folded.1.into();
          summary["dropped"] = folded.2.into();
          break;
        }
        transport::follow::FollowEvent::Entry { .. } => {
          summary["entries"] = (summary["entries"].as_u64().unwrap_or(0) + 1).into();
        }
        transport::follow::FollowEvent::Frame { .. } => {
          summary["frames"] = (summary["frames"].as_u64().unwrap_or(0) + 1).into();
        }
        transport::follow::FollowEvent::Failed { code, message } => {
          summary["error"] = serde_json::json!(format!("{code}: {message}"));
          break;
        }
        transport::follow::FollowEvent::Closed => break,
      }
    }
    println!("{}", serde_json::to_string(&summary).unwrap_or_default());
    if summary["snapshot"] == false {
      std::process::exit(1);
    }
    return;
  }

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
      ("session", |s: &mut DshState| host::install_fixture(s)),
      ("live", |s: &mut DshState| host::install_live_fixture(s)),
      ("changes", |s: &mut DshState| {
        s.conn = Conn::Ready {
          home: "/work/deepseek-harness".to_owned(),
        };
        s.sessions = host::fixture_sessions();
        s.select("ses_alpha_fixture");
        let (summary, diff) = host::fixture_changes();
        s.changes = Some(summary);
        s.changes_diff = Some(diff);
        s.changes_selected = Some(0);
        let key = format!("{}:ses_alpha_fixture", host::CHANGES_PLUGIN);
        opencode_feature_panels::state::open_side_tab_for_session(
          s,
          "ses_alpha_fixture",
          &key,
          None,
          false,
          false,
        );
      }),
      ("settings", |s: &mut DshState| {
        s.conn = Conn::Ready {
          home: "/work/deepseek-harness".to_owned(),
        };
        s.sessions = host::fixture_sessions();
        s.select("ses_alpha_fixture");
        s.settings = Some(host::fixture_settings());
        s.settings_selected = Some("agent-default-model".to_owned());
        let key = format!("{}:ses_alpha_fixture", host::SETTINGS_PLUGIN);
        opencode_feature_panels::state::open_side_tab_for_session(
          s,
          "ses_alpha_fixture",
          &key,
          None,
          false,
          false,
        );
      }),
      ("settings-edit", |s: &mut DshState| {
        s.conn = Conn::Ready {
          home: "/work/deepseek-harness".to_owned(),
        };
        s.sessions = host::fixture_sessions();
        s.select("ses_alpha_fixture");
        s.settings = Some(host::fixture_settings());
        s.settings_selected = Some("agent-default-model".to_owned());
        s.settings_editing = true;
        s.settings_edit = rune::TextEdit::new(
          "{\n  \"provider\": \"deepseek\",\n  \"model\": \"deepseek-chat\"\n}",
        );
        let key = format!("{}:ses_alpha_fixture", host::SETTINGS_PLUGIN);
        opencode_feature_panels::state::open_side_tab_for_session(
          s,
          "ses_alpha_fixture",
          &key,
          None,
          false,
          false,
        );
      }),
      ("jobs", |s: &mut DshState| {
        s.conn = Conn::Ready {
          home: "/work/deepseek-harness".to_owned(),
        };
        s.sessions = host::fixture_sessions();
        s.select("ses_alpha_fixture");
        s.jobs = host::fixture_jobs();
        let key = format!("{}:ses_alpha_fixture", host::JOBS_PLUGIN);
        opencode_feature_panels::state::open_side_tab_for_session(
          s,
          "ses_alpha_fixture",
          &key,
          None,
          false,
          false,
        );
      }),
      ("subagents", |s: &mut DshState| {
        s.conn = Conn::Ready {
          home: "/work/deepseek-harness".to_owned(),
        };
        s.sessions = host::fixture_sessions_with_child();
        s.select("ses_alpha_fixture");
      }),
      ("tools", |s: &mut DshState| host::install_tools(s)),
      ("approval", |s: &mut DshState| host::install_approval(s)),
      ("question", |s: &mut DshState| host::install_question(s)),
    ],
    fonts: rune_theme_opencode::FONTS,
    families: rune_theme_opencode::FAMILIES,
    setup: Some(setup),
    poll: Some(poll),
    on_key: Some(on_key),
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
  fn clicking_send_submits_once_and_keeps_the_draft_until_accepted() {
    let mut state = state();
    state.selected = Some("ses_alpha_fixture".to_owned());
    state.transcripts.insert(
      "ses_alpha_fixture".to_owned(),
      host::SessionTranscript::start("ses_alpha_fixture"),
    );
    // The fake Host holds the prompt reply, so the in-flight state is deterministic.
    let ws = test_host::fake_ws_events(vec![]);
    let (base, _, _) = test_host::fake_api(
      ws,
      true,
      std::time::Duration::from_millis(800),
      std::time::Duration::ZERO,
    );
    state.config = Some(transport::Config {
      base,
      token: "good".to_owned(),
    });
    state.shared = Some(transport::shared_for_test("dsh-auth=test"));
    state.drafts.insert(
      "ses_alpha_fixture".to_owned(),
      rune::TextEdit::new("ship it"),
    );
    let mut runtime = Runtime::new(state, view, (1280.0, 820.0), Env::new(true, 1.0));
    runtime.frame(0.0);
    assert!(runtime.accessibility_action("submit", A11yAction::Click, None));
    runtime.frame(0.0);
    assert_eq!(runtime.state.request_seq, 1);
    assert_eq!(
      runtime.state.send_in_flight.as_deref(),
      Some("ses_alpha_fixture")
    );
    assert_eq!(
      runtime.state.drafts["ses_alpha_fixture"].text, "ship it",
      "the draft stays until accepted"
    );
    assert!(runtime.accessibility_action("submit", A11yAction::Click, None));
    runtime.frame(0.0);
    assert_eq!(runtime.state.request_seq, 1, "a second click is ignored");
  }

  #[test]
  fn typing_a_custom_answer_lands_in_the_reply_batch() {
    let mut state = state();
    host::install_question(&mut state);
    let mut runtime = Runtime::new(state, view, (1280.0, 820.0), Env::new(true, 1.0));
    runtime.frame(0.0);
    session_view::dock::question::type_text(&mut runtime.state, "custom value");
    let question = runtime
      .state
      .interactions
      .first()
      .expect("question")
      .clone();
    let answer = interaction::question_answer(&runtime.state.dock, &question.id, &question.request);
    assert_eq!(answer["answers"][0]["custom"], "custom value");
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

//! One `session/follow` stream on its own authenticated socket.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use tungstenite::stream::MaybeTlsStream;

use super::mux;
use super::{Config, connect};

/// What the UI learns from one follow stream.
#[derive(Debug)]
pub enum FollowEvent {
  /// Opening window: durable records, the covered cursor, and any assistant baseline.
  Snapshot {
    /// Durable entries in the opening window.
    records: Vec<Value>,
    /// Last durable seq the window covered.
    cursor: u64,
    /// Whether the Host holds older messages the window does not include.
    has_more: bool,
    /// Compact live attempt the Host still holds, when one is open.
    baseline: Option<Value>,
  },
  /// One durable event entry.
  Entry {
    /// The Session event.
    event: Value,
  },
  /// One live assistant-stream frame.
  Frame {
    /// The `start`, `chunk`, or `end` frame.
    frame: Value,
  },
  /// The Host refused or failed this stream.
  Failed {
    /// Host error code, or `stream`.
    code: String,
    /// Host error message.
    message: String,
  },
  /// The stream ended; the caller reopens it.
  Closed,
}

/// A running follow stream. Dropping it requests closure.
pub struct Follow {
  stop: Sender<()>,
  pub(crate) events: Receiver<FollowEvent>,
}

impl Drop for Follow {
  fn drop(&mut self) {
    let _ = self.stop.send(());
  }
}

/// Opens `session/follow` for one Session and returns its event stream.
///
/// `wake` runs after each event so a resting window repaints without input. `delay` holds the
/// first connection attempt, which backs off a reopen without a timer on the render thread.
pub fn open(
  config: Config,
  session_id: String,
  wake: rune::Waker,
  delay: Option<Duration>,
) -> Follow {
  let (stop_tx, stop_rx) = channel();
  let (tx, rx) = channel();
  thread::spawn(move || run(config, session_id, &tx, &stop_rx, &wake, delay));
  Follow {
    stop: stop_tx,
    events: rx,
  }
}

fn run(
  config: Config,
  session_id: String,
  tx: &Sender<FollowEvent>,
  stop: &Receiver<()>,
  wake: &rune::Waker,
  delay: Option<Duration>,
) {
  let send = |event: FollowEvent| {
    let sent = tx.send(event).is_ok();
    (wake)();
    sent
  };
  if let Some(delay) = delay {
    let until = std::time::Instant::now() + delay;
    while std::time::Instant::now() < until {
      if stop.try_recv().is_ok() {
        return;
      }
      thread::sleep(Duration::from_millis(25));
    }
  }
  let (cookie, ws) = match connect(&config) {
    Ok(value) => value,
    Err(_) => {
      send(FollowEvent::Closed);
      return;
    }
  };
  let mut socket = match mux::open(&ws, &cookie) {
    Ok(value) => value,
    Err(_) => {
      send(FollowEvent::Closed);
      return;
    }
  };
  if let MaybeTlsStream::Plain(stream) = socket.get_ref() {
    // Short reads let the worker notice `Drop` without a long socket stall.
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
  }
  let payload = json!({
    "args": {
      "request": {
        "address": { "kind": "session", "sessionId": session_id },
        "activate": true,
        "assistantStream": true,
      }
    }
  });
  let (stream_id, open) = mux::open_stream("session/follow", payload);
  if mux::send(&mut socket, &open).is_err() {
    send(FollowEvent::Closed);
    return;
  }
  loop {
    if stop.try_recv().is_ok() {
      let _ = socket.close(None);
      send(FollowEvent::Closed);
      return;
    }
    let value = match next_value(&mut socket, &stream_id) {
      Read::Value(value) => value,
      Read::Skip => continue,
      Read::Failed { code, message } => {
        send(FollowEvent::Failed { code, message });
        return;
      }
      Read::Stop => {
        send(FollowEvent::Closed);
        return;
      }
    };
    let event = match value["type"].as_str().unwrap_or_default() {
      "snapshot" => FollowEvent::Snapshot {
        records: value["records"].as_array().cloned().unwrap_or_default(),
        cursor: value["cursor"].as_u64().unwrap_or_default(),
        has_more: value["hasMore"].as_bool().unwrap_or(false),
        baseline: value
          .get("assistantStream")
          .filter(|value| !value.is_null())
          .cloned(),
      },
      "event" => FollowEvent::Entry {
        event: value["event"].clone(),
      },
      "assistant-stream" => FollowEvent::Frame {
        frame: value["frame"].clone(),
      },
      _ => continue,
    };
    if !send(event) {
      return;
    }
  }
}

/// One read outcome from the follow socket.
enum Read {
  /// One item value on this stream.
  Value(Value),
  /// A frame for another stream, or a transport keepalive.
  Skip,
  /// The Host sent a terminal error for this stream.
  Failed {
    /// Host error code.
    code: String,
    /// Host error message.
    message: String,
  },
  /// The socket ended or failed.
  Stop,
}

/// Reads the next value for this stream, treating read timeouts as a chance to check `stop`.
fn next_value(socket: &mut mux::Socket, stream_id: &str) -> Read {
  loop {
    let message = match socket.read() {
      Ok(message) => message,
      Err(tungstenite::Error::Io(error))
        if matches!(
          error.kind(),
          std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ) =>
      {
        return Read::Skip;
      }
      Err(_) => return Read::Stop,
    };
    let text = match message {
      tungstenite::Message::Text(text) => text,
      tungstenite::Message::Close(_) => return Read::Stop,
      _ => continue,
    };
    let Ok(frame) = serde_json::from_str::<Value>(text.as_str()) else {
      return Read::Stop;
    };
    if frame["streamId"].as_str() != Some(stream_id) {
      continue;
    }
    match frame["type"].as_str().unwrap_or_default() {
      "item" => match frame.get("value").cloned() {
        Some(value) => return Read::Value(value),
        None => continue,
      },
      "error" => {
        return Read::Failed {
          code: frame["error"]["code"]
            .as_str()
            .unwrap_or("stream")
            .to_owned(),
          message: frame["error"]["message"]
            .as_str()
            .unwrap_or("the host failed this stream")
            .to_owned(),
        };
      }
      _ => return Read::Stop,
    }
  }
}

//! One generic Remote stream on its own authenticated socket.
//!
//! Used for endpoints whose payload is a snapshot or whole-set stream, such as `job/list`. The
//! stream ends when the Host closes it, when the socket fails, or when the handle drops.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::Duration;

use serde_json::Value;
use tungstenite::Message;
use tungstenite::stream::MaybeTlsStream;

use super::mux;
use super::{Config, connect};

/// What one generic stream delivers.
#[derive(Debug)]
pub enum StreamEvent {
  /// One item value from the Host.
  Item(Value),
  /// The stream or socket ended.
  Closed,
}

/// A running Remote stream. Dropping it requests closure.
pub struct Stream {
  stop: Sender<()>,
  pub(crate) events: Receiver<StreamEvent>,
}

impl Drop for Stream {
  fn drop(&mut self) {
    let _ = self.stop.send(());
  }
}

/// Opens `endpoint` with `payload` and forwards its item values.
pub fn open(config: Config, endpoint: String, payload: Value, wake: rune::Waker) -> Stream {
  let (stop_tx, stop_rx) = channel();
  let (tx, rx) = channel();
  thread::spawn(move || run(config, endpoint, payload, &tx, &stop_rx, &wake));
  Stream {
    stop: stop_tx,
    events: rx,
  }
}

fn run(
  config: Config,
  endpoint: String,
  payload: Value,
  tx: &Sender<StreamEvent>,
  stop: &Receiver<()>,
  wake: &rune::Waker,
) {
  let send = |event: StreamEvent| {
    let sent = tx.send(event).is_ok();
    (wake)();
    sent
  };
  let (cookie, ws) = match connect(&config) {
    Ok(value) => value,
    Err(_) => {
      send(StreamEvent::Closed);
      return;
    }
  };
  let mut socket = match mux::open(&ws, &cookie) {
    Ok(value) => value,
    Err(_) => {
      send(StreamEvent::Closed);
      return;
    }
  };
  if let MaybeTlsStream::Plain(stream) = socket.get_ref() {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
  }
  let (stream_id, open) = mux::open_stream(&endpoint, payload);
  if mux::send(&mut socket, &open).is_err() {
    send(StreamEvent::Closed);
    return;
  }
  loop {
    if stop.try_recv().is_ok() {
      let _ = socket.close(None);
      send(StreamEvent::Closed);
      return;
    }
    let message = match socket.read() {
      Ok(message) => message,
      Err(tungstenite::Error::Io(error))
        if matches!(
          error.kind(),
          std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ) =>
      {
        continue;
      }
      Err(_) => {
        send(StreamEvent::Closed);
        return;
      }
    };
    let text = match message {
      Message::Text(text) => text,
      Message::Close(_) => {
        send(StreamEvent::Closed);
        return;
      }
      _ => continue,
    };
    let Ok(frame) = serde_json::from_str::<Value>(text.as_str()) else {
      send(StreamEvent::Closed);
      return;
    };
    if frame["streamId"].as_str() != Some(stream_id.as_str()) {
      continue;
    }
    match frame["type"].as_str().unwrap_or_default() {
      "item" => {
        if let Some(value) = frame.get("value")
          && !send(StreamEvent::Item(value.clone()))
        {
          return;
        }
      }
      "end" | "error" => {
        send(StreamEvent::Closed);
        return;
      }
      _ => {}
    }
  }
}

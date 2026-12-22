//! Remote mux framing: one WebSocket carries every logical stream.

use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};
use url::Url;

/// The authenticated socket type.
pub type Socket = WebSocket<MaybeTlsStream<TcpStream>>;

/// One Host-to-client frame. Unknown fields are ignored; unknown frame types fail.
#[derive(Debug)]
pub enum ServerFrame {
  /// One logical stream item.
  Item {
    stream_id: String,
    value: Option<Value>,
  },
  /// A terminal stream error.
  Error {
    stream_id: String,
    error: StreamError,
  },
  /// Clean end of one logical stream.
  End { stream_id: String },
}

/// Error fields carried by a terminal stream frame.
#[derive(Debug, Deserialize)]
pub struct StreamError {
  pub code: String,
  pub message: String,
}

/// Failure opening the mux socket.
#[derive(Debug)]
pub enum OpenError {
  /// The upgrade was refused with an HTTP status.
  Status(u16),
  /// The socket or handshake failed.
  Transport(String),
}

impl OpenError {
  /// Classifies a tungstenite failure; an HTTP refusal keeps its status.
  pub fn from_tungstenite(error: tungstenite::Error) -> Self {
    match error {
      tungstenite::Error::Http(response) => Self::Status(response.status().as_u16()),
      other => Self::Transport(other.to_string()),
    }
  }
}

/// Opens the authenticated mux socket with connect and handshake timeouts.
pub fn open(ws: &Url, cookie: &str) -> Result<Socket, OpenError> {
  let host = ws
    .host_str()
    .ok_or_else(|| OpenError::Transport("missing host".to_owned()))?;
  let port = ws.port_or_known_default().unwrap_or(80);
  let address = format!("{host}:{port}");
  let addr = address
    .to_socket_addrs()
    .map_err(|error| OpenError::Transport(error.to_string()))?
    .next()
    .ok_or_else(|| OpenError::Transport("host did not resolve".to_owned()))?;
  let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(15))
    .map_err(|error| OpenError::Transport(error.to_string()))?;
  stream
    .set_read_timeout(Some(Duration::from_secs(15)))
    .map_err(|error| OpenError::Transport(error.to_string()))?;
  stream
    .set_write_timeout(Some(Duration::from_secs(15)))
    .map_err(|error| OpenError::Transport(error.to_string()))?;

  let mut request = ws
    .as_str()
    .into_client_request()
    .map_err(|error| OpenError::Transport(error.to_string()))?;
  request.headers_mut().insert(
    "cookie",
    HeaderValue::from_str(cookie).map_err(|error| OpenError::Transport(error.to_string()))?,
  );
  let (socket, _) = tungstenite::client::client(request, MaybeTlsStream::Plain(stream)).map_err(
    |error| match error {
      tungstenite::HandshakeError::Failure(error) => OpenError::from_tungstenite(error),
      tungstenite::HandshakeError::Interrupted(_) => {
        OpenError::Transport("handshake interrupted".to_owned())
      }
    },
  )?;
  Ok(socket)
}

/// Allocates a stream id and encodes its `open` frame.
pub fn open_stream(endpoint: &str, payload: Value) -> (String, Value) {
  static NEXT: AtomicU64 = AtomicU64::new(1);
  let stream_id = format!("{endpoint}-{}", NEXT.fetch_add(1, Ordering::Relaxed));
  let frame = json!({
    "type": "open",
    "streamId": stream_id,
    "endpoint": endpoint,
    "payload": payload,
  });
  (stream_id, frame)
}

/// Sends one client frame.
pub fn send(socket: &mut Socket, frame: &Value) -> Result<(), String> {
  socket
    .send(Message::Text(frame.to_string().into()))
    .map_err(|error| error.to_string())
}

/// Reads and validates one Host frame.
pub fn read(socket: &mut Socket) -> Result<ServerFrame, String> {
  loop {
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
      Err(error) => return Err(error.to_string()),
    };
    let text = match message {
      Message::Text(text) => text,
      Message::Close(_) => return Err("socket closed".to_owned()),
      _ => continue,
    };
    let value: Value =
      serde_json::from_str(text.as_str()).map_err(|error| format!("invalid frame: {error}"))?;
    let kind = value["type"].as_str().unwrap_or_default();
    let stream_id = value["streamId"].as_str().unwrap_or_default().to_owned();
    if stream_id.is_empty() {
      return Err("frame without streamId".to_owned());
    }
    match kind {
      "item" => {
        return Ok(ServerFrame::Item {
          stream_id,
          value: value.get("value").cloned(),
        });
      }
      "error" => {
        let error: StreamError = serde_json::from_value(value["error"].clone())
          .map_err(|error| format!("invalid stream error: {error}"))?;
        return Ok(ServerFrame::Error { stream_id, error });
      }
      "end" => return Ok(ServerFrame::End { stream_id }),
      other => return Err(format!("unknown frame type {other:?}")),
    }
  }
}

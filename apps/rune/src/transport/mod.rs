//! Host connection: `/connect` bootstrap, unary RPC, and the Remote mux socket.

pub mod follow;
pub mod mux;

#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use crate::session::SessionSummary;

/// Where to connect and which launch token to present.
#[derive(Clone)]
pub struct Config {
  /// Host origin, for example `http://127.0.0.1:3080`.
  pub base: String,
  /// Launch token printed by the host.
  pub token: String,
}

impl std::fmt::Debug for Config {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Config")
      .field("base", &self.base)
      .field("token", &"<redacted>")
      .finish()
  }
}

/// What the UI learns from the connection worker.
#[derive(Debug)]
pub enum Event {
  /// The host accepted the token and `$events` sent its ready item.
  Ready { home: String },
  /// The session list for the current generation.
  Sessions(Vec<SessionSummary>),
  /// The token was rejected; retrying cannot help.
  AuthRequired(String),
  /// The trust fence or host configuration refused this source.
  Refused(String),
  /// A transient failure; the worker is retrying.
  Reconnecting(String),
}

/// Failure from one RPC call.
#[derive(Debug)]
pub enum RpcError {
  /// HTTP status outside 2xx, or an envelope `ok: false`.
  Remote { code: String, message: String },
  /// The transport itself failed.
  Transport(String),
}

impl std::fmt::Display for RpcError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::Remote { code, message } => write!(f, "{code}: {message}"),
      Self::Transport(message) => f.write_str(message),
    }
  }
}

/// Starts the connection worker and returns the event stream the UI polls.
///
/// `wake` runs after every event so an idle shell repaints without input.
pub fn spawn(config: Config, wake: Arc<dyn Fn() + Send + Sync>) -> Receiver<Event> {
  let (tx, rx) = channel();
  let events = Events { tx, wake };
  thread::spawn(move || run(config, &events));
  rx
}

struct Events {
  tx: Sender<Event>,
  wake: Arc<dyn Fn() + Send + Sync>,
}

impl Events {
  fn send(&self, event: Event) {
    let _ = self.tx.send(event);
    (self.wake)();
  }
}

fn run(config: Config, events: &Events) {
  let mut attempt = 0u32;
  loop {
    match generation(&config, events) {
      Generation::Halt => return,
      Generation::Retry => {
        attempt = attempt.saturating_add(1);
        thread::sleep(backoff(attempt));
      }
      Generation::Reconnect => {
        attempt = 1;
        thread::sleep(backoff(attempt));
      }
    }
  }
}

enum Generation {
  Halt,
  Retry,
  Reconnect,
}

fn generation(config: &Config, events: &Events) -> Generation {
  let (cookie, ws) = match connect(config) {
    Ok(value) => value,
    Err(ConnectError::Status(401)) => {
      events.send(Event::AuthRequired(
        "token rejected; set DSH_TOKEN again".to_owned(),
      ));
      return Generation::Halt;
    }
    Err(ConnectError::Status(403)) => {
      events.send(Event::Refused(
        "source refused by the host trust fence".to_owned(),
      ));
      return Generation::Halt;
    }
    Err(ConnectError::Status(400)) => {
      events.send(Event::Refused(
        "the host rejected the connect request (interactions)".to_owned(),
      ));
      return Generation::Halt;
    }
    Err(ConnectError::Status(status)) => {
      events.send(Event::Reconnecting(format!(
        "connect failed with HTTP {status}"
      )));
      return Generation::Retry;
    }
    Err(ConnectError::Unsupported(message)) => {
      events.send(Event::Refused(message));
      return Generation::Halt;
    }
    Err(ConnectError::Transport(message)) => {
      events.send(Event::Reconnecting(message));
      return Generation::Retry;
    }
  };

  let mut socket = match mux::open(&ws, &cookie) {
    Ok(value) => value,
    Err(mux::OpenError::Status(403)) => {
      events.send(Event::Refused(
        "mux upgrade refused by the host trust fence".to_owned(),
      ));
      return Generation::Halt;
    }
    Err(mux::OpenError::Status(status)) => {
      events.send(Event::Reconnecting(format!(
        "mux upgrade failed with HTTP {status}"
      )));
      return Generation::Retry;
    }
    Err(mux::OpenError::Transport(message)) => {
      events.send(Event::Reconnecting(message));
      return Generation::Retry;
    }
  };

  let (events_stream, open) = mux::open_stream("$events", json!({ "args": {} }));
  if let Err(error) = mux::send(&mut socket, &open) {
    events.send(Event::Reconnecting(error));
    return Generation::Retry;
  }

  match mux::read(&mut socket) {
    Ok(mux::ServerFrame::Item {
      value: Some(value), ..
    }) if value["type"] == "ready" => {
      let home = value["host"]["home"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
      events.send(Event::Ready { home });
    }
    Ok(_) => {
      events.send(Event::Reconnecting("event stream was not ready".to_owned()));
      return Generation::Retry;
    }
    Err(error) => {
      events.send(Event::Reconnecting(error));
      return Generation::Retry;
    }
  }

  match list_sessions(&config.base, &cookie) {
    Ok(sessions) => events.send(Event::Sessions(sessions)),
    Err(error) => {
      // A unary failure while the socket is still open must not stall the generation.
      events.send(Event::Reconnecting(error.to_string()));
      return Generation::Reconnect;
    }
  }

  loop {
    match mux::read(&mut socket) {
      Ok(mux::ServerFrame::End { stream_id }) => {
        events.send(Event::Reconnecting(format!(
          "event stream {stream_id} ended"
        )));
        return Generation::Reconnect;
      }
      Ok(mux::ServerFrame::Error { stream_id, error }) => {
        events.send(Event::Reconnecting(format!(
          "{stream_id}: {}: {}",
          error.code, error.message
        )));
        return Generation::Reconnect;
      }
      Ok(mux::ServerFrame::Item { stream_id, .. }) => {
        if stream_id != events_stream {
          events.send(Event::Reconnecting(format!(
            "unexpected stream {stream_id}"
          )));
          return Generation::Reconnect;
        }
      }
      Err(error) => {
        events.send(Event::Reconnecting(error));
        return Generation::Reconnect;
      }
    }
  }
}

fn backoff(attempt: u32) -> Duration {
  let cap_ms = [500u64, 1_000, 2_000, 4_000, 8_000, 10_000]
    .get((attempt as usize).saturating_sub(1))
    .copied()
    .unwrap_or(10_000);
  let nanos = SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map(|elapsed| elapsed.subsec_nanos() as u64)
    .unwrap_or(0);
  let half = cap_ms / 2;
  Duration::from_millis(half + nanos % (half + 1))
}

#[derive(Debug)]
pub(crate) enum ConnectError {
  Status(u16),
  Unsupported(String),
  Transport(String),
}

impl std::fmt::Display for ConnectError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::Status(status) => write!(f, "HTTP {status}"),
      Self::Unsupported(message) | Self::Transport(message) => f.write_str(message),
    }
  }
}

fn agent() -> ureq::Agent {
  ureq::AgentBuilder::new()
    .redirects(0)
    .timeout_connect(Duration::from_secs(15))
    .timeout_read(Duration::from_secs(15))
    .timeout_write(Duration::from_secs(15))
    .build()
}

/// Connection failures from `ureq` print the request URL, which carries the launch token. Keep only
/// the failure kind so the token cannot reach a banner, log, or error message.
fn transport_text(error: ureq::Transport) -> String {
  match std::error::Error::source(&error) {
    Some(source) => format!("connection failed: {}: {source}", error.kind()),
    None => format!("connection failed: {}", error.kind()),
  }
}

pub(crate) fn connect(config: &Config) -> Result<(String, Url), ConnectError> {
  let mut url = Url::parse(&format!("{}/connect", config.base.trim_end_matches('/')))
    .map_err(|error| ConnectError::Transport(error.to_string()))?;
  url
    .query_pairs_mut()
    .append_pair("token", &config.token)
    .append_pair("interactions", "answer");
  match agent().get(url.as_str()).call() {
    Ok(response) if response.status() == 302 => {
      let cookie = response
        .all("set-cookie")
        .first()
        .and_then(|value| value.split(';').next())
        .map(str::to_owned)
        .ok_or_else(|| ConnectError::Transport("the host returned no cookie".to_owned()))?;
      let location = response.header("location").ok_or_else(|| {
        ConnectError::Transport("the host returned no mux destination".to_owned())
      })?;
      let target = url
        .join(location)
        .map_err(|error| ConnectError::Transport(error.to_string()))?;
      let ws = Url::parse(
        &target
          .as_str()
          .replacen("http://", "ws://", 1)
          .replacen("https://", "wss://", 1),
      )
      .map_err(|_| {
        ConnectError::Transport("the host returned an invalid mux destination".to_owned())
      })?;
      if ws.scheme() == "wss" {
        return Err(ConnectError::Unsupported(
          "TLS sockets are not supported yet; use a plain loopback host".to_owned(),
        ));
      }
      Ok((cookie, ws))
    }
    Ok(response) => Err(ConnectError::Status(response.status())),
    Err(ureq::Error::Status(status, _)) => Err(ConnectError::Status(status)),
    Err(ureq::Error::Transport(error)) => Err(ConnectError::Transport(transport_text(error))),
  }
}

/// Fetch the session list once, for diagnostics and headless verification.
pub fn fetch_sessions(config: &Config) -> Result<Vec<SessionSummary>, String> {
  let (cookie, _ws) = connect(config).map_err(|error| error.to_string())?;
  list_sessions(&config.base, &cookie).map_err(|error| error.to_string())
}

/// Search session content on the host.
pub fn search_sessions(
  config: &Config,
  query: &str,
) -> Result<Vec<crate::session::SessionSearchItem>, String> {
  let (cookie, _ws) = connect(config).map_err(|error| error.to_string())?;
  let value = rpc(
    &config.base,
    &cookie,
    "session/search",
    json!({ "request": { "query": query } }),
  )
  .map_err(|error| error.to_string())?;
  #[derive(Deserialize)]
  struct SearchValue {
    items: Vec<crate::session::SessionSearchItem>,
  }
  let search: SearchValue =
    serde_json::from_value(value).map_err(|error| format!("invalid search result: {error}"))?;
  Ok(search.items)
}

fn list_sessions(base: &str, cookie: &str) -> Result<Vec<SessionSummary>, RpcError> {
  let value = rpc(base, cookie, "session/list", json!({ "_request": {} }))?;
  #[derive(Deserialize)]
  struct ListValue {
    items: Vec<SessionSummary>,
  }
  let list: ListValue = serde_json::from_value(value)
    .map_err(|error| RpcError::Transport(format!("invalid session list: {error}")))?;
  Ok(list.items)
}

/// Calls one unary endpoint on `/api` and unwraps the response value.
pub fn rpc(base: &str, cookie: &str, endpoint: &str, args: Value) -> Result<Value, RpcError> {
  let url = format!("{}/api/{endpoint}", base.trim_end_matches('/'));
  let rpc_id = next_rpc_id();
  let body = json!({
    "type": "client-request",
    "rpcId": rpc_id,
    "method": endpoint,
    "payload": { "args": args },
  });
  let response = agent()
    .post(&url)
    .set("content-type", "application/json")
    .set("cookie", cookie)
    .send_string(&body.to_string());
  let response = match response {
    Ok(response) => response,
    Err(ureq::Error::Status(status, _)) => {
      return Err(RpcError::Remote {
        code: format!("http/{status}"),
        message: format!("HTTP {status}"),
      });
    }
    Err(ureq::Error::Transport(error)) => return Err(RpcError::Transport(transport_text(error))),
  };
  let envelope: Value = response
    .into_json()
    .map_err(|_| RpcError::Transport("the host returned a non-JSON response".to_owned()))?;
  if envelope["rpcId"].as_str() != Some(rpc_id.as_str()) {
    return Err(RpcError::Transport("rpcId mismatch".to_owned()));
  }
  match envelope["result"]["ok"].as_bool() {
    Some(true) => Ok(envelope["result"]["value"].clone()),
    Some(false) => Err(RpcError::Remote {
      code: envelope["result"]["error"]["code"]
        .as_str()
        .unwrap_or("gateway/internal")
        .to_owned(),
      message: envelope["result"]["error"]["message"]
        .as_str()
        .unwrap_or("call failed")
        .to_owned(),
    }),
    None => Err(RpcError::Transport(
      "the host returned an invalid result envelope".to_owned(),
    )),
  }
}

fn next_rpc_id() -> String {
  static NEXT: AtomicU64 = AtomicU64::new(1);
  format!("rpc-{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

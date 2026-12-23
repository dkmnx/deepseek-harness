//! Host connection: `/connect` bootstrap, unary RPC, and the Remote mux socket.

pub mod follow;
pub mod mux;
pub mod stream;

#[cfg(test)]
mod tests;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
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
  Ready {
    /// Host home reported in the ready frame.
    home: String,
  },
  /// The session list for the current generation.
  Sessions(Vec<SessionSummary>),
  /// One pending agent-scoped waterfall the client may answer.
  Waterfall {
    /// Event name, for example `approval/request`.
    event: String,
    /// Correlation id used in the reply.
    event_id: String,
    /// Projected request fields.
    request: Value,
  },
  /// The Host withdrew one pending waterfall.
  Cancelled {
    /// Correlation id of the withdrawn request.
    event_id: String,
  },
  /// The token was rejected; retrying cannot help.
  AuthRequired(String),
  /// The trust fence or host configuration refused this source.
  Refused(String),
  /// A transient failure; the worker is retrying.
  Reconnecting(String),
}

/// Credentials of the current `$events` generation, shared with unary callers.
///
/// The Host revokes a Cookie when its socket closes, so callers read the current value and treat
/// a missing one as "not connected".
#[derive(Clone, Default)]
pub struct Shared {
  cookie: Arc<Mutex<Option<String>>>,
  client_id: Arc<Mutex<Option<String>>>,
}

impl Shared {
  /// The Cookie of the live generation.
  pub fn cookie(&self) -> Option<String> {
    self.cookie.lock().ok().and_then(|value| value.clone())
  }

  /// The client id from the live generation's ready frame.
  pub fn client_id(&self) -> Option<String> {
    self.client_id.lock().ok().and_then(|value| value.clone())
  }

  fn set_cookie(&self, value: Option<&str>) {
    if let Ok(mut slot) = self.cookie.lock() {
      *slot = value.map(str::to_owned);
    }
  }

  fn set_client_id(&self, value: Option<&str>) {
    if let Ok(mut slot) = self.client_id.lock() {
      *slot = value.map(str::to_owned);
    }
  }
}

/// A generation handle with a fixed Cookie and client id, for tests that call unary helpers.
#[cfg(test)]
pub(crate) fn shared_for_test(cookie: &str) -> Shared {
  let shared = Shared::default();
  shared.set_cookie(Some(cookie));
  shared.set_client_id(Some("client-1"));
  shared
}

/// The event stream and credentials of one connection worker.
pub struct Connection {
  /// Events the UI polls.
  pub events: Receiver<Event>,
  /// Credentials of the current generation.
  pub shared: Shared,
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

/// Starts the connection worker and returns its event stream and shared credentials.
///
/// `wake` runs after every event so an idle shell repaints without input.
pub fn spawn(config: Config, wake: Arc<dyn Fn() + Send + Sync>) -> Connection {
  let (tx, rx) = channel();
  let shared = Shared::default();
  let events = Events { tx, wake };
  let worker_shared = shared.clone();
  thread::spawn(move || run(config, &events, &worker_shared));
  Connection { events: rx, shared }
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

fn run(config: Config, events: &Events, shared: &Shared) {
  let mut attempt = 0u32;
  loop {
    match generation(&config, events, shared) {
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

fn generation(config: &Config, events: &Events, shared: &Shared) -> Generation {
  shared.set_cookie(None);
  shared.set_client_id(None);
  let result = generation_inner(config, events, shared);
  shared.set_cookie(None);
  shared.set_client_id(None);
  result
}

fn generation_inner(config: &Config, events: &Events, shared: &Shared) -> Generation {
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

  shared.set_cookie(Some(&cookie));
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
      let client_id = value["clientId"].as_str().unwrap_or_default();
      if !client_id.is_empty() {
        shared.set_client_id(Some(client_id));
      }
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
      Ok(mux::ServerFrame::Item { stream_id, value }) => {
        if stream_id != events_stream {
          events.send(Event::Reconnecting(format!(
            "unexpected stream {stream_id}"
          )));
          return Generation::Reconnect;
        }
        if let Some(value) = value {
          forward_event(&value, events);
        }
      }
      Err(error) => {
        events.send(Event::Reconnecting(error));
        return Generation::Reconnect;
      }
    }
  }
}

/// Forwards one `$events` item the UI handles: pending waterfalls and their cancellations.
fn forward_event(value: &Value, events: &Events) {
  match value["type"].as_str().unwrap_or_default() {
    "waterfall" => {
      let event = value["event"].as_str().unwrap_or_default().to_owned();
      let event_id = value["eventId"].as_str().unwrap_or_default().to_owned();
      if event_id.is_empty() {
        return;
      }
      events.send(Event::Waterfall {
        event,
        event_id,
        request: value["request"].clone(),
      });
    }
    "cancel" => {
      let event_id = value["eventId"].as_str().unwrap_or_default().to_owned();
      if !event_id.is_empty() {
        events.send(Event::Cancelled { event_id });
      }
    }
    _ => {}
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

fn live_cookie(shared: &Shared) -> Result<String, RpcError> {
  shared
    .cookie()
    .ok_or_else(|| RpcError::Transport("not connected".to_owned()))
}

/// Search session content on the host.
pub fn search_sessions(
  shared: &Shared,
  base: &str,
  query: &str,
) -> Result<Vec<crate::session::SessionSearchItem>, String> {
  let cookie = live_cookie(shared).map_err(|error| error.to_string())?;
  let value = rpc(
    base,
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

/// Sends one prompt into a Session's inbox.
///
/// `content` is the wire `PromptContentPart[]`: text, file receipts, or inline images.
pub fn prompt(
  shared: &Shared,
  base: &str,
  request_id: &str,
  session_id: &str,
  content: Value,
) -> Result<(), RpcError> {
  let cookie = live_cookie(shared)?;
  rpc(
    base,
    &cookie,
    "session/prompt",
    json!({
      "request": {
        "requestId": request_id,
        "sessionId": session_id,
        "mode": "queue",
        "content": content,
      }
    }),
  )?;
  Ok(())
}

/// Cancels the active turn of a Session without dropping its queued input.
pub fn cancel(shared: &Shared, base: &str, session_id: &str) -> Result<(), RpcError> {
  let cookie = live_cookie(shared)?;
  rpc(
    base,
    &cookie,
    "session/cancel",
    json!({ "request": { "sessionId": session_id } }),
  )?;
  Ok(())
}

/// Reads every settings namespace's redacted values and schema.
pub fn settings_describe(shared: &Shared, base: &str) -> Result<Value, RpcError> {
  let cookie = live_cookie(shared)?;
  rpc(base, &cookie, "settings/describe", json!({}))
}

/// Merges `patch` into one settings namespace and returns its new redacted view.
pub fn settings_update(
  shared: &Shared,
  base: &str,
  ns: &str,
  patch: Value,
  expected_revision: i64,
) -> Result<Value, RpcError> {
  let cookie = live_cookie(shared)?;
  rpc(
    base,
    &cookie,
    "settings/update",
    json!({ "ns": ns, "patch": patch, "expectedRevision": expected_revision }),
  )
}

/// Selects one model for a Session.
pub fn select_model(
  shared: &Shared,
  base: &str,
  session_id: &str,
  selection: Value,
) -> Result<Value, RpcError> {
  let cookie = live_cookie(shared)?;
  let mut request = selection;
  request["sessionId"] = json!(session_id);
  rpc(
    base,
    &cookie,
    "session/selectModel",
    json!({ "request": request }),
  )
}

/// Reads one announced workspace-change summary for a Session event.
pub fn changes_summary(
  shared: &Shared,
  base: &str,
  session_id: &str,
  seq: u64,
) -> Result<Value, String> {
  let cookie = shared.cookie().ok_or_else(|| "not connected".to_owned())?;
  let mut url = Url::parse(&format!(
    "{}/api/changes.summary",
    base.trim_end_matches('/')
  ))
  .map_err(|error| error.to_string())?;
  url
    .query_pairs_mut()
    .append_pair("sessionId", session_id)
    .append_pair("seq", &seq.to_string());
  get_json(&cookie, &url)
}

/// Reads one changed file's turn-start and turn-end comparison.
pub fn changes_diff(
  shared: &Shared,
  base: &str,
  session_id: &str,
  seq: u64,
  index: usize,
) -> Result<Value, String> {
  let cookie = shared.cookie().ok_or_else(|| "not connected".to_owned())?;
  let mut url = Url::parse(&format!("{}/api/changes.diff", base.trim_end_matches('/')))
    .map_err(|error| error.to_string())?;
  url
    .query_pairs_mut()
    .append_pair("sessionId", session_id)
    .append_pair("seq", &seq.to_string())
    .append_pair("index", &index.to_string());
  get_json(&cookie, &url)
}

fn get_json(cookie: &str, url: &Url) -> Result<Value, String> {
  let response = agent().get(url.as_str()).set("cookie", cookie).call();
  let response = match response {
    Ok(response) => response,
    Err(ureq::Error::Status(status, _)) => {
      return Err(if status == 404 {
        "no changes are recorded for that event".to_owned()
      } else {
        format!("changes request failed: HTTP {status}")
      });
    }
    Err(ureq::Error::Transport(error)) => return Err(transport_text(error)),
  };
  response
    .into_json()
    .map_err(|_| "the host returned a non-JSON changes reply".to_owned())
}

/// Stops one background job on a human's behalf.
pub fn kill_job(
  shared: &Shared,
  base: &str,
  session_id: &str,
  job_id: &str,
) -> Result<(), RpcError> {
  let cookie = live_cookie(shared)?;
  rpc(
    base,
    &cookie,
    "job/kill",
    json!({ "request": { "sessionId": session_id, "jobId": job_id } }),
  )?;
  Ok(())
}

/// Answers one pending waterfall through `$events/result`.
///
/// `outcome` is `{kind:'next'}`, `{kind:'result', value?}`, or `{kind:'rejected', error}`.
pub fn answer_event(
  shared: &Shared,
  base: &str,
  client_id: &str,
  event_id: &str,
  outcome: Value,
) -> Result<(), RpcError> {
  let cookie = live_cookie(shared)?;
  rpc(
    base,
    &cookie,
    "$events/result",
    json!({
      "clientId": client_id,
      "eventId": event_id,
      "outcome": outcome,
    }),
  )?;
  Ok(())
}

/// Uploads one file for a Session and returns its receipt id.
///
/// The route answers HTTP 200 with `{ok, value|error}` even on failure, so the body decides.
pub fn upload(
  shared: &Shared,
  base: &str,
  session_id: &str,
  name: &str,
  bytes: &[u8],
) -> Result<String, String> {
  let cookie = shared.cookie().ok_or_else(|| "not connected".to_owned())?;
  let mut url = Url::parse(&format!(
    "{}/api/session/uploadFileBinary",
    base.trim_end_matches('/')
  ))
  .map_err(|error| error.to_string())?;
  url
    .query_pairs_mut()
    .append_pair("sessionId", session_id)
    .append_pair("name", name);
  let response = agent()
    .post(url.as_str())
    .set("content-type", "application/octet-stream")
    .set("cookie", &cookie)
    .send_bytes(bytes);
  let response = match response {
    Ok(response) => response,
    Err(ureq::Error::Status(status, _)) => return Err(format!("upload failed: HTTP {status}")),
    Err(ureq::Error::Transport(error)) => return Err(transport_text(error)),
  };
  let body: Value = response
    .into_json()
    .map_err(|_| "the host returned a non-JSON upload reply".to_owned())?;
  if body["ok"].as_bool() != Some(true) {
    let code = body["error"]["code"].as_str().unwrap_or("gateway/internal");
    let message = body["error"]["message"].as_str().unwrap_or("upload failed");
    return Err(format!("{code}: {message}"));
  }
  body["value"]["receiptId"]
    .as_str()
    .map(str::to_owned)
    .ok_or_else(|| "the upload reply carried no receipt".to_owned())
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

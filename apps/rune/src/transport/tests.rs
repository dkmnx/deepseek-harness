//! Fake-host tests for the connect, mux, and reconnect paths.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::json;

use super::{Config, Event, fetch_sessions, spawn};

#[derive(Clone, Copy)]
enum Http {
  Accept,
  Unauthorized,
  Missing,
}

#[derive(Clone, Copy)]
enum List {
  Ok,
  Unauthorized,
  WrongRpcId,
  MissingOk,
}

#[derive(Clone, Copy)]
enum Ws {
  Ready,
  EmitFirst,
  Malformed,
  Reject409,
  ReadyThenClose,
}

struct Host {
  base: String,
  connects: Arc<Mutex<Vec<String>>>,
}

fn sessions() -> serde_json::Value {
  json!({
    "items": [
      {
        "sessionId": "ses_alpha",
        "updatedAt": 1_700_000_000_000i64,
        "running": true,
        "blank": false,
        "agentAvailable": true,
        "cwd": "/work/alpha"
      },
      {
        "sessionId": "ses_beta",
        "updatedAt": 1_699_999_940_000i64,
        "running": false,
        "blank": false,
        "agentAvailable": false,
        "parentSessionId": "ses_alpha"
      }
    ]
  })
}

fn http_response(stream: &mut TcpStream, status: &str, extra: &str) {
  let response =
    format!("HTTP/1.1 {status}\r\n{extra}Content-Length: 0\r\nConnection: close\r\n\r\n");
  let _ = stream.write_all(response.as_bytes());
}

fn read_request(stream: &mut TcpStream) -> String {
  let mut buffer = Vec::new();
  let mut chunk = [0u8; 2048];
  let mut headers_end = None;
  while headers_end.is_none() {
    match stream.read(&mut chunk) {
      Ok(0) | Err(_) => break,
      Ok(read) => {
        buffer.extend_from_slice(&chunk[..read]);
        headers_end = buffer
          .windows(4)
          .position(|window| window == b"\r\n\r\n")
          .map(|at| at + 4);
      }
    }
  }
  if let Some(end) = headers_end {
    let headers = String::from_utf8_lossy(&buffer[..end]).to_lowercase();
    let length = headers
      .lines()
      .find_map(|line| line.strip_prefix("content-length:"))
      .and_then(|value| value.trim().parse::<usize>().ok())
      .unwrap_or(0);
    while buffer.len() < end + length {
      match stream.read(&mut chunk) {
        Ok(0) | Err(_) => break,
        Ok(read) => buffer.extend_from_slice(&chunk[..read]),
      }
    }
  }
  String::from_utf8_lossy(&buffer).into_owned()
}

fn fake_http(
  http: Vec<Http>,
  list: Vec<List>,
  ws_port: u16,
  connects: Arc<Mutex<Vec<String>>>,
) -> u16 {
  let listener = TcpListener::bind("127.0.0.1:0").unwrap();
  let port = listener.local_addr().unwrap().port();
  let steps = Arc::new(Mutex::new(VecDeque::from(http)));
  let list_steps = Arc::new(Mutex::new(VecDeque::from(list)));
  thread::spawn(move || {
    for stream in listener.incoming() {
      let Ok(mut stream) = stream else { continue };
      let request = read_request(&mut stream);
      let path = request.lines().next().unwrap_or_default();
      if path.contains("/connect") {
        let token = path
          .split("token=")
          .nth(1)
          .and_then(|rest| rest.split('&').next())
          .unwrap_or_default()
          .to_owned();
        connects.lock().unwrap().push(token);
        match steps.lock().unwrap().pop_front().unwrap_or(Http::Accept) {
          Http::Accept => {
            let location = format!("ws://127.0.0.1:{ws_port}/api/remote.mux");
            http_response(
              &mut stream,
              "302 Found",
              &format!("Location: {location}\r\nSet-Cookie: dsh-auth=test; Path=/\r\n"),
            );
          }
          Http::Unauthorized => http_response(&mut stream, "401 Unauthorized", ""),
          Http::Missing => http_response(&mut stream, "404 Not Found", ""),
        }
      } else if path.contains("/api/session/list") {
        let parsed = request
          .split("\r\n\r\n")
          .nth(1)
          .and_then(|body| serde_json::from_str::<serde_json::Value>(body).ok());
        let rpc_id = parsed
          .as_ref()
          .and_then(|body| body["rpcId"].as_str().map(str::to_owned))
          .unwrap_or_else(|| "rpc-unknown".to_owned());
        let args_valid = parsed
          .as_ref()
          .and_then(|body| body["payload"]["args"].as_object())
          .is_some_and(|args| {
            args
              .get("_request")
              .is_some_and(serde_json::Value::is_object)
          });
        let mode = list_steps.lock().unwrap().pop_front().unwrap_or(List::Ok);
        let envelope = if !args_valid {
          json!({
            "type": "server-response",
            "rpcId": rpc_id,
            "result": { "ok": false, "error": {
              "code": "gateway/arguments-invalid",
              "message": "session/list: args fields do not match the descriptor",
              "details": {}
            } },
          })
        } else if matches!(mode, List::Unauthorized) {
          http_response(&mut stream, "401 Unauthorized", "");
          continue;
        } else {
          let id = if matches!(mode, List::WrongRpcId) {
            "rpc-other".to_owned()
          } else {
            rpc_id
          };
          let result = if matches!(mode, List::MissingOk) {
            json!({})
          } else {
            json!({ "ok": true, "value": sessions() })
          };
          json!({ "type": "server-response", "rpcId": id, "result": result })
        };
        let body = envelope.to_string();
        let response = format!(
          "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
          body.len()
        );
        let _ = stream.write_all(response.as_bytes());
      } else {
        http_response(&mut stream, "404 Not Found", "");
      }
    }
  });
  port
}

fn fake_ws(actions: Vec<Ws>) -> u16 {
  let listener = TcpListener::bind("127.0.0.1:0").unwrap();
  let port = listener.local_addr().unwrap().port();
  let steps = Arc::new(Mutex::new(VecDeque::from(actions)));
  thread::spawn(move || {
    for stream in listener.incoming() {
      let Ok(stream) = stream else { continue };
      let action = steps.lock().unwrap().pop_front().unwrap_or(Ws::Ready);
      match action {
        Ws::Reject409 => {
          let mut stream = stream;
          let _ = stream.write_all(b"HTTP/1.1 409 Conflict\r\nContent-Length: 0\r\n\r\n");
        }
        Ws::Ready | Ws::ReadyThenClose | Ws::EmitFirst | Ws::Malformed => {
          let Ok(mut socket) = tungstenite::accept(stream) else {
            continue;
          };
          let _ = socket.read();
          let ready = json!({
            "type": "item",
            "streamId": "x",
            "value": { "type": "ready", "clientId": "client-1", "host": { "home": "/home" } },
          });
          match action {
            Ws::EmitFirst => {
              let emit = json!({ "type": "item", "streamId": "x", "value": { "type": "emit", "event": "x", "args": [] } });
              let _ = socket.send(tungstenite::Message::Text(emit.to_string().into()));
            }
            Ws::Malformed => {
              let _ = socket.send(tungstenite::Message::Text("not json".into()));
            }
            Ws::ReadyThenClose => {
              let _ = socket.send(tungstenite::Message::Text(ready.to_string().into()));
              thread::sleep(Duration::from_millis(50));
              let _ = socket.close(None);
            }
            Ws::Ready => {
              let _ = socket.send(tungstenite::Message::Text(ready.to_string().into()));
              thread::sleep(Duration::from_millis(250));
            }
            _ => {}
          }
        }
      }
    }
  });
  port
}

fn host(http: Vec<Http>, ws: Vec<Ws>, list: Vec<List>) -> Host {
  let connects = Arc::new(Mutex::new(Vec::new()));
  let ws_port = fake_ws(ws);
  let port = fake_http(http, list, ws_port, Arc::clone(&connects));
  Host {
    base: format!("http://127.0.0.1:{port}"),
    connects,
  }
}

/// A host whose mux socket serves one scripted `session/follow` stream per connection.
fn follow_host(scripts: Vec<Vec<serde_json::Value>>) -> (Host, Arc<Mutex<Vec<serde_json::Value>>>) {
  let opens = Arc::new(Mutex::new(Vec::new()));
  let ws_port = fake_follow(scripts, Arc::clone(&opens));
  let connects = Arc::new(Mutex::new(Vec::new()));
  let port = fake_http(
    vec![Http::Accept; 8],
    vec![List::Ok; 8],
    ws_port,
    Arc::clone(&connects),
  );
  (
    Host {
      base: format!("http://127.0.0.1:{port}"),
      connects,
    },
    opens,
  )
}

fn fake_follow(
  scripts: Vec<Vec<serde_json::Value>>,
  opens: Arc<Mutex<Vec<serde_json::Value>>>,
) -> u16 {
  let listener = TcpListener::bind("127.0.0.1:0").unwrap();
  let port = listener.local_addr().unwrap().port();
  let steps = Arc::new(Mutex::new(VecDeque::from(scripts)));
  thread::spawn(move || {
    for stream in listener.incoming() {
      let Ok(stream) = stream else { continue };
      let Ok(mut socket) = tungstenite::accept(stream) else {
        continue;
      };
      let Ok(tungstenite::Message::Text(open)) = socket.read() else {
        continue;
      };
      let Ok(frame) = serde_json::from_str::<serde_json::Value>(open.as_str()) else {
        continue;
      };
      opens.lock().unwrap().push(frame.clone());
      let stream_id = frame["streamId"].as_str().unwrap_or("x").to_owned();
      let valid = frame["endpoint"] == "session/follow"
        && frame["payload"]["args"]["request"]["address"]["sessionId"].is_string()
        && frame["payload"]["args"]["request"]["assistantStream"] == true;
      let script = steps.lock().unwrap().pop_front().unwrap_or_default();
      if valid {
        for value in script {
          let item = json!({ "type": "item", "streamId": stream_id, "value": value });
          let _ = socket.send(tungstenite::Message::Text(item.to_string().into()));
        }
      }
      let _ = socket.send(tungstenite::Message::Text(
        json!({ "type": "end", "streamId": stream_id })
          .to_string()
          .into(),
      ));
      thread::sleep(Duration::from_millis(100));
      let _ = socket.close(None);
    }
  });
  port
}

fn config(host: &Host, token: &str) -> Config {
  Config {
    base: host.base.clone(),
    token: token.to_owned(),
  }
}

fn next(rx: &std::sync::mpsc::Receiver<Event>) -> Event {
  rx.recv_timeout(Duration::from_secs(5))
    .expect("worker event")
}

fn start(host: &Host) -> std::sync::mpsc::Receiver<Event> {
  spawn(config(host, "good"), Arc::new(|| {})).events
}

#[test]
fn lists_sessions_after_ready() {
  let host = host(vec![Http::Accept; 8], vec![Ws::Ready; 8], vec![List::Ok; 8]);
  let rx = start(&host);
  assert!(matches!(next(&rx), Event::Ready { .. }));
  match next(&rx) {
    Event::Sessions(sessions) => {
      assert_eq!(sessions.len(), 2);
      assert_eq!(sessions[0].cwd.as_deref(), Some("/work/alpha"));
      assert_eq!(sessions[1].parent_session_id.as_deref(), Some("ses_alpha"));
    }
    other => panic!("expected sessions, got {other:?}"),
  }
}

#[test]
fn lists_sessions_without_a_socket() {
  let host = host(vec![Http::Accept], vec![], vec![List::Ok]);
  let sessions = fetch_sessions(&config(&host, "good")).expect("session list");
  assert_eq!(sessions.len(), 2);
}

#[test]
fn transient_connect_status_retries_instead_of_halting() {
  let host = host(
    vec![Http::Missing, Http::Accept, Http::Accept, Http::Accept],
    vec![Ws::Ready; 4],
    vec![List::Ok; 4],
  );
  let rx = start(&host);
  match next(&rx) {
    Event::Reconnecting(message) => assert!(message.contains("404"), "{message}"),
    other => panic!("expected a retry, got {other:?}"),
  }
  assert!(matches!(next(&rx), Event::Ready { .. }));
}

#[test]
fn rejected_token_stops_the_worker() {
  let host = host(
    vec![Http::Unauthorized; 4],
    vec![Ws::Ready],
    vec![List::Ok; 4],
  );
  let rx = start(&host);
  assert!(matches!(next(&rx), Event::AuthRequired(_)));
  assert_eq!(host.connects.lock().unwrap().len(), 1);
}

#[test]
fn non_ready_first_item_retries() {
  let host = host(
    vec![Http::Accept; 8],
    vec![Ws::EmitFirst, Ws::Ready],
    vec![List::Ok; 8],
  );
  let rx = start(&host);
  assert!(matches!(next(&rx), Event::Reconnecting(_)));
  assert!(matches!(next(&rx), Event::Ready { .. }));
}

#[test]
fn malformed_frame_retries() {
  let host = host(
    vec![Http::Accept; 8],
    vec![Ws::Malformed, Ws::Ready],
    vec![List::Ok; 8],
  );
  let rx = start(&host);
  assert!(matches!(next(&rx), Event::Reconnecting(_)));
  assert!(matches!(next(&rx), Event::Ready { .. }));
}

#[test]
fn revoked_cookie_reruns_connect_and_halts() {
  let host = host(
    vec![Http::Accept, Http::Unauthorized],
    vec![Ws::ReadyThenClose],
    vec![List::Ok],
  );
  let rx = start(&host);
  assert!(matches!(next(&rx), Event::Ready { .. }));
  assert!(matches!(next(&rx), Event::Sessions(_)));
  assert!(matches!(next(&rx), Event::Reconnecting(_)));
  assert!(matches!(next(&rx), Event::AuthRequired(_)));
  assert_eq!(host.connects.lock().unwrap().len(), 2);
}

#[test]
fn duplicate_socket_409_is_retried() {
  let host = host(
    vec![Http::Accept; 8],
    vec![Ws::Reject409, Ws::Ready],
    vec![List::Ok; 8],
  );
  let rx = start(&host);
  assert!(matches!(next(&rx), Event::Reconnecting(_)));
  assert!(matches!(next(&rx), Event::Ready { .. }));
}

#[test]
fn list_failure_rebootstraps_with_a_live_socket() {
  let host = host(
    vec![Http::Accept; 8],
    vec![Ws::Ready],
    vec![List::Unauthorized, List::Ok],
  );
  let rx = start(&host);
  assert!(matches!(next(&rx), Event::Ready { .. }));
  assert!(matches!(next(&rx), Event::Reconnecting(_)));
  assert!(matches!(next(&rx), Event::Ready { .. }));
  assert!(matches!(next(&rx), Event::Sessions(_)));
  assert!(host.connects.lock().unwrap().len() >= 2);
}

#[test]
fn rpc_id_mismatch_is_a_transport_error() {
  let host = host(vec![Http::Accept], vec![], vec![List::WrongRpcId]);
  let error = fetch_sessions(&config(&host, "good")).expect_err("mismatch");
  assert!(error.contains("rpcId mismatch"), "{error}");
}

#[test]
fn missing_result_ok_is_invalid() {
  let host = host(vec![Http::Accept], vec![], vec![List::MissingOk]);
  let error = fetch_sessions(&config(&host, "good")).expect_err("invalid envelope");
  assert!(error.contains("invalid result"), "{error}");
}

#[test]
fn follow_stream_parses_snapshot_entries_and_frames() {
  let script = vec![
    json!({
      "type": "snapshot",
      "header": { "id": "ses_alpha" },
      "cursor": 4,
      "records": [{ "type": "event", "event": { "seq": 4, "type": "user/message", "data": {} } }],
      "hasMore": true,
      "projections": { "asOfSeq": 4, "values": {} },
      "assistantStream": { "revision": 2, "activeAttempt": { "attemptId": "a1" } },
    }),
    json!({
      "type": "event",
      "event": { "seq": 5, "type": "assistant/message", "data": {} },
    }),
    json!({
      "type": "assistant-stream",
      "frame": { "type": "chunk", "attemptId": "a1", "revision": 3, "index": 0, "time": 1, "chunk": {} },
    }),
  ];
  let (host, opens) = follow_host(vec![script]);
  let follow = super::follow::open(
    config(&host, "good"),
    "ses_alpha".to_owned(),
    Arc::new(|| {}),
    None,
  );
  let rx = &follow.events;
  let next = |rx: &std::sync::mpsc::Receiver<super::follow::FollowEvent>| {
    rx.recv_timeout(Duration::from_secs(5))
      .expect("follow event")
  };
  match next(rx) {
    super::follow::FollowEvent::Snapshot {
      records,
      cursor,
      has_more,
      baseline,
    } => {
      assert_eq!(records.len(), 1);
      assert_eq!(cursor, 4);
      assert!(has_more);
      assert_eq!(baseline.expect("baseline")["revision"], 2);
    }
    other => panic!("expected a snapshot, got {other:?}"),
  }
  match next(rx) {
    super::follow::FollowEvent::Entry { event } => assert_eq!(event["seq"], 5),
    other => panic!("expected an entry, got {other:?}"),
  }
  match next(rx) {
    super::follow::FollowEvent::Frame { frame } => assert_eq!(frame["revision"], 3),
    other => panic!("expected a frame, got {other:?}"),
  }
  assert!(matches!(next(rx), super::follow::FollowEvent::Closed));
  let opens = opens.lock().unwrap();
  assert_eq!(opens.len(), 1);
  assert_eq!(
    opens[0]["payload"]["args"]["request"]["address"]["sessionId"],
    "ses_alpha"
  );
}

#[test]
fn token_never_reaches_events_or_debug() {
  let sentinel = "SENTINEL_TOKEN_abc123";
  let config = Config {
    base: "http://127.0.0.1:1".to_owned(),
    token: sentinel.to_owned(),
  };
  assert!(!format!("{config:?}").contains(sentinel));
  let rx = spawn(config, Arc::new(|| {})).events;
  let event = next(&rx);
  let text = format!("{event:?}");
  assert!(!text.contains(sentinel), "{text}");
  assert!(text.contains("connection failed"), "{text}");
}

// --- Unary prompt/cancel/result/upload and forwarded waterfalls ---

use crate::test_host::{fake_api, fake_ws_events, fake_ws_stream};

#[test]
fn prompt_cancel_and_result_share_the_generation_cookie() {
  let ws = fake_ws_events(vec![]);
  let (base, requests, connects) = fake_api(ws, true, Duration::ZERO, Duration::ZERO);
  let connection = spawn(
    Config {
      base: base.clone(),
      token: "good".to_owned(),
    },
    Arc::new(|| {}),
  );
  let rx = connection.events;
  assert!(matches!(next(&rx), Event::Ready { .. }));
  let shared = connection.shared;
  super::prompt(
    &shared,
    &base,
    "req-1",
    "ses_alpha",
    json!([{ "type": "text", "text": "hi" }]),
  )
  .expect("prompt");
  super::cancel(&shared, &base, "ses_alpha").expect("cancel");
  let hits = super::search_sessions(&shared, &base, "alpha").expect("search");
  assert!(hits.is_empty());
  super::answer_event(
    &shared,
    &base,
    "client-1",
    "evt-1",
    json!({ "kind": "result", "value": "allowed-once" }),
  )
  .expect("result");
  assert_eq!(
    *connects.lock().unwrap(),
    1,
    "unary calls reuse the generation cookie instead of a new /connect"
  );
  let requests = requests.lock().unwrap();
  let prompt = requests
    .iter()
    .find(|(path, _, _)| path == "/api/session/prompt")
    .expect("prompt request");
  assert!(prompt.1.contains("cookie: dsh-auth=test"));
  let body: serde_json::Value = serde_json::from_str(&prompt.2).unwrap();
  assert_eq!(body["method"], "session/prompt");
  assert_eq!(body["payload"]["args"]["request"]["requestId"], "req-1");
  assert_eq!(body["payload"]["args"]["request"]["sessionId"], "ses_alpha");
  assert_eq!(body["payload"]["args"]["request"]["mode"], "queue");
  assert_eq!(
    body["payload"]["args"]["request"]["content"][0]["text"],
    "hi"
  );
  assert!(
    requests
      .iter()
      .any(|(path, _, _)| path == "/api/session/search"),
    "search reused the generation cookie"
  );
  let cancel = requests
    .iter()
    .find(|(path, _, _)| path == "/api/session/cancel")
    .expect("cancel request");
  let body: serde_json::Value = serde_json::from_str(&cancel.2).unwrap();
  assert_eq!(body["payload"]["args"]["request"]["sessionId"], "ses_alpha");
  let result = requests
    .iter()
    .find(|(path, _, _)| path == "/api/$events/result")
    .expect("result request");
  let body: serde_json::Value = serde_json::from_str(&result.2).unwrap();
  let args = body["payload"]["args"].as_object().expect("args object");
  let mut keys: Vec<&str> = args.keys().map(String::as_str).collect();
  keys.sort_unstable();
  assert_eq!(keys, ["clientId", "eventId", "outcome"]);
  assert_eq!(args["clientId"], "client-1");
  assert_eq!(args["eventId"], "evt-1");
  assert_eq!(args["outcome"]["kind"], "result");
  assert_eq!(args["outcome"]["value"], "allowed-once");
}

#[test]
fn upload_sends_octet_stream_and_parses_the_receipt() {
  let (base, requests, _) = fake_api(1, true, Duration::ZERO, Duration::ZERO);
  let shared = super::Shared::default();
  shared.set_cookie(Some("dsh-auth=test"));
  let receipt = super::upload(&shared, &base, "ses_alpha", "notes.txt", b"hello").expect("upload");
  assert_eq!(receipt, "rcpt-1");
  let requests = requests.lock().unwrap();
  let (path, headers, body) = requests
    .iter()
    .find(|(path, _, _)| path.starts_with("/api/session/uploadFileBinary?"))
    .expect("upload request");
  assert!(path.contains("sessionId=ses_alpha"), "{path}");
  assert!(path.contains("name=notes.txt"), "{path}");
  assert!(headers.contains("content-type: application/octet-stream"));
  assert!(headers.contains("cookie: dsh-auth=test"));
  assert_eq!(body, "hello");
}

#[test]
fn upload_failure_reports_the_host_error() {
  let (base, _, _) = fake_api(1, false, Duration::ZERO, Duration::ZERO);
  let shared = super::Shared::default();
  shared.set_cookie(Some("dsh-auth=test"));
  let error = super::upload(&shared, &base, "ses_alpha", "big.bin", b"x").expect_err("failure");
  assert!(error.contains("file-upload/too-large"), "{error}");
  assert!(error.contains("too big"), "{error}");
}

#[test]
fn waterfall_and_cancel_frames_reach_the_ui() {
  let ws = fake_ws_events(vec![
    json!({
      "type": "waterfall",
      "event": "approval/request",
      "eventId": "evt-1",
      "agentId": "agent-1",
      "request": { "toolName": "shell", "reason": "run tests" },
    }),
    json!({ "type": "cancel", "eventId": "evt-1" }),
  ]);
  let (base, _, _) = fake_api(ws, true, Duration::ZERO, Duration::ZERO);
  let connection = spawn(
    Config {
      base,
      token: "good".to_owned(),
    },
    Arc::new(|| {}),
  );
  let rx = connection.events;
  assert!(matches!(next(&rx), Event::Ready { .. }));
  assert!(matches!(next(&rx), Event::Sessions(_)));
  match next(&rx) {
    Event::Waterfall {
      event,
      event_id,
      request,
    } => {
      assert_eq!(event, "approval/request");
      assert_eq!(event_id, "evt-1");
      assert_eq!(request["toolName"], "shell");
    }
    other => panic!("expected a waterfall, got {other:?}"),
  }
  match next(&rx) {
    Event::Cancelled { event_id } => assert_eq!(event_id, "evt-1"),
    other => panic!("expected a cancellation, got {other:?}"),
  }
}

#[test]
fn generic_stream_forwards_job_rows() {
  let ws = fake_ws_stream(vec![json!({
    "type": "rows",
    "jobs": [{ "id": "bash-1", "kind": "bash", "label": "cargo test", "status": "running", "startedAt": 1 }],
  })]);
  let (base, _, _) = fake_api(ws, true, Duration::ZERO, Duration::ZERO);
  let stream = super::stream::open(
    Config {
      base,
      token: "good".to_owned(),
    },
    "job/list".to_owned(),
    json!({ "args": { "request": { "sessionId": "ses_alpha" } } }),
    Arc::new(|| {}),
  );
  match stream
    .events
    .recv_timeout(Duration::from_secs(5))
    .expect("stream item")
  {
    super::stream::StreamEvent::Item(value) => {
      assert_eq!(value["type"], "rows");
      assert_eq!(value["jobs"][0]["id"], "bash-1");
    }
    other => panic!("expected an item, got {other:?}"),
  }
}

#[test]
fn kill_job_sends_the_fenced_request() {
  let (base, requests, _) = fake_api(1, true, Duration::ZERO, Duration::ZERO);
  let shared = super::shared_for_test("dsh-auth=test");
  super::kill_job(&shared, &base, "ses_alpha", "bash-1").expect("kill");
  let requests = requests.lock().unwrap();
  let (path, _, body) = requests
    .iter()
    .find(|(path, _, _)| path == "/api/job/kill")
    .expect("kill request");
  let body: serde_json::Value = serde_json::from_str(body).unwrap();
  assert_eq!(body["method"], "job/kill");
  assert_eq!(body["payload"]["args"]["request"]["sessionId"], "ses_alpha");
  assert_eq!(body["payload"]["args"]["request"]["jobId"], "bash-1");
}

#[test]
fn settings_update_sends_the_namespace_patch_and_revision() {
  let (base, requests, _) = fake_api(1, true, Duration::ZERO, Duration::ZERO);
  let shared = super::shared_for_test("dsh-auth=test");
  super::settings_update(
    &shared,
    &base,
    "connection",
    json!({ "reconnect": false }),
    2,
  )
  .expect("update");
  let requests = requests.lock().unwrap();
  let (_, _, body) = requests
    .iter()
    .find(|(path, _, _)| path == "/api/settings/update")
    .expect("settings request");
  let body: serde_json::Value = serde_json::from_str(body).unwrap();
  assert_eq!(body["method"], "settings/update");
  assert_eq!(body["payload"]["args"]["ns"], "connection");
  assert_eq!(body["payload"]["args"]["patch"]["reconnect"], false);
  assert_eq!(body["payload"]["args"]["expectedRevision"], 2);
}

#[test]
fn select_model_sends_the_selection_for_the_session() {
  let (base, requests, _) = fake_api(1, true, Duration::ZERO, Duration::ZERO);
  let shared = super::shared_for_test("dsh-auth=test");
  let value = super::select_model(
    &shared,
    &base,
    "ses_alpha",
    json!({ "provider": "deepseek", "model": "deepseek-chat" }),
  )
  .expect("select");
  assert_eq!(value["selected"]["model"], "deepseek-chat");
  let requests = requests.lock().unwrap();
  let (_, _, body) = requests
    .iter()
    .find(|(path, _, _)| path == "/api/session/selectModel")
    .expect("selectModel request");
  let body: serde_json::Value = serde_json::from_str(body).unwrap();
  assert_eq!(body["payload"]["args"]["request"]["sessionId"], "ses_alpha");
  assert_eq!(body["payload"]["args"]["request"]["provider"], "deepseek");
  assert_eq!(body["payload"]["args"]["request"]["model"], "deepseek-chat");
}

#[test]
fn changes_routes_send_the_event_coordinates() {
  let (base, requests, _) = fake_api(1, true, Duration::ZERO, Duration::ZERO);
  let shared = super::shared_for_test("dsh-auth=test");
  let summary = super::changes_summary(&shared, &base, "ses_alpha", 7).expect("summary");
  assert_eq!(summary["total"], 1);
  let diff = super::changes_diff(&shared, &base, "ses_alpha", 7, 0).expect("diff");
  assert_eq!(diff["kind"], "text");
  let requests = requests.lock().unwrap();
  let path = |prefix: &str| {
    requests
      .iter()
      .find(|(path, _, _)| path.starts_with(prefix))
      .map(|(path, _, _)| path.clone())
      .unwrap_or_else(|| panic!("no request for {prefix}"))
  };
  let summary_path = path("/api/changes.summary?");
  assert!(
    summary_path.contains("sessionId=ses_alpha"),
    "{summary_path}"
  );
  assert!(summary_path.contains("seq=7"), "{summary_path}");
  let diff_path = path("/api/changes.diff?");
  assert!(diff_path.contains("sessionId=ses_alpha"), "{diff_path}");
  assert!(diff_path.contains("seq=7"), "{diff_path}");
  assert!(diff_path.contains("index=0"), "{diff_path}");
}

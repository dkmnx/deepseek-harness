//! Scripted fake Host for transport and host tests.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

/// One recorded HTTP request: path with query, lowercased headers, body.
pub type Requests = Arc<Mutex<Vec<(String, String, String)>>>;

pub fn sessions() -> Value {
  json!({
    "items": [
      {
        "sessionId": "ses_alpha",
        "updatedAt": 1_700_000_000_000i64,
        "running": true,
        "blank": false,
        "agentAvailable": true,
        "cwd": "/work/alpha"
      }
    ]
  })
}

pub fn http_response(stream: &mut TcpStream, status: &str, extra: &str) {
  let response =
    format!("HTTP/1.1 {status}\r\n{extra}Content-Length: 0\r\nConnection: close\r\n\r\n");
  let _ = stream.write_all(response.as_bytes());
}

pub fn read_request(stream: &mut TcpStream) -> String {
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

fn rpc_reply(stream: &mut TcpStream, request_body: &str, value: Value) {
  let parsed = serde_json::from_str::<Value>(request_body).ok();
  let rpc_id = parsed
    .as_ref()
    .and_then(|body| body["rpcId"].as_str().map(str::to_owned))
    .unwrap_or_else(|| "rpc-unknown".to_owned());
  let envelope = json!({
    "type": "server-response",
    "rpcId": rpc_id,
    "result": { "ok": true, "value": value },
  });
  let body = envelope.to_string();
  let response = format!(
    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
    body.len()
  );
  let _ = stream.write_all(response.as_bytes());
}

fn json_response(stream: &mut TcpStream, value: Value) {
  let body = value.to_string();
  let response = format!(
    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
    body.len()
  );
  let _ = stream.write_all(response.as_bytes());
}

/// Starts a Host that answers `/connect`, `session/list`, prompt, cancel, result, and upload.
///
/// `prompt_delay` holds each prompt reply, so a test can inspect the in-flight state.
pub fn fake_api(
  ws_port: u16,
  upload_ok: bool,
  prompt_delay: Duration,
  upload_delay: Duration,
) -> (String, Requests, Arc<Mutex<usize>>) {
  let listener = TcpListener::bind("127.0.0.1:0").unwrap();
  let port = listener.local_addr().unwrap().port();
  let requests: Requests = Arc::new(Mutex::new(Vec::new()));
  let connects = Arc::new(Mutex::new(0usize));
  let seen = Arc::clone(&requests);
  let connects_seen = Arc::clone(&connects);
  thread::spawn(move || {
    for stream in listener.incoming() {
      let Ok(mut stream) = stream else { continue };
      let request = read_request(&mut stream);
      let first = request.lines().next().unwrap_or_default().to_owned();
      let path = first.split(' ').nth(1).unwrap_or_default().to_owned();
      let (head, body) = request.split_once("\r\n\r\n").unwrap_or((&request, ""));
      seen
        .lock()
        .unwrap()
        .push((path.clone(), head.to_lowercase(), body.to_owned()));
      if path.starts_with("/connect") {
        *connects_seen.lock().unwrap() += 1;
        let location = format!("ws://127.0.0.1:{ws_port}/api/remote.mux");
        http_response(
          &mut stream,
          "302 Found",
          &format!("Location: {location}\r\nSet-Cookie: dsh-auth=test; Path=/\r\n"),
        );
      } else if path.starts_with("/api/session/list") {
        rpc_reply(&mut stream, body, sessions());
      } else if path.starts_with("/api/session/prompt") {
        if !prompt_delay.is_zero() {
          thread::sleep(prompt_delay);
        }
        rpc_reply(&mut stream, body, json!({ "accepted": true }));
      } else if path.starts_with("/api/session/cancel") {
        rpc_reply(&mut stream, body, json!({ "accepted": true }));
      } else if path.starts_with("/api/session/search") {
        rpc_reply(&mut stream, body, json!({ "items": [], "hasMore": false }));
      } else if path.starts_with("/api/job/kill") {
        rpc_reply(&mut stream, body, json!({ "outcome": "requested" }));
      } else if path.starts_with("/api/changes.summary") {
        json_response(
          &mut stream,
          json!({
            "turn": 2,
            "cwd": "/work",
            "total": 1,
            "added": 3,
            "deleted": 1,
            "files": [{ "path": "src/main.rs", "display": "src/main.rs", "added": 3, "deleted": 1 }],
          }),
        );
      } else if path.starts_with("/api/changes.diff") {
        json_response(
          &mut stream,
          json!({
            "kind": "text",
            "path": "src/main.rs",
            "display": "src/main.rs",
            "before": true,
            "after": true,
            "coarse": false,
            "hunks": [{ "oldStart": 1, "oldLines": 1, "newStart": 1, "newLines": 1, "lines": ["-a", "+b"] }],
          }),
        );
      } else if path.starts_with("/api/settings/update") {
        rpc_reply(
          &mut stream,
          body,
          json!({ "ns": "connection", "revision": 3, "value": { "reconnect": false } }),
        );
      } else if path.starts_with("/api/session/selectModel") {
        rpc_reply(
          &mut stream,
          body,
          json!({ "selected": { "provider": "deepseek", "model": "deepseek-chat" } }),
        );
      } else if path.starts_with("/api/$events/result") {
        rpc_reply(&mut stream, body, Value::Null);
      } else if path.starts_with("/api/session/uploadFileBinary") {
        if !upload_delay.is_zero() {
          thread::sleep(upload_delay);
        }
        let reply = if upload_ok {
          json!({ "ok": true, "value": { "receiptId": "rcpt-1", "file": {} } })
        } else {
          json!({ "ok": false, "error": {
            "code": "file-upload/too-large",
            "message": "too big",
            "details": {}
          } })
        };
        let body = reply.to_string();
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
  (format!("http://127.0.0.1:{port}"), requests, connects)
}

/// A mux socket that echoes the client's stream id and sends `script` after `ready`.
pub fn fake_ws_events(script: Vec<Value>) -> u16 {
  let listener = TcpListener::bind("127.0.0.1:0").unwrap();
  let port = listener.local_addr().unwrap().port();
  thread::spawn(move || {
    for stream in listener.incoming() {
      let Ok(stream) = stream else { continue };
      let Ok(mut socket) = tungstenite::accept(stream) else {
        continue;
      };
      let Ok(tungstenite::Message::Text(open)) = socket.read() else {
        continue;
      };
      let Ok(frame) = serde_json::from_str::<Value>(open.as_str()) else {
        continue;
      };
      let stream_id = frame["streamId"].as_str().unwrap_or("x").to_owned();
      let ready = json!({
        "type": "item",
        "streamId": stream_id,
        "value": { "type": "ready", "clientId": "client-1", "host": { "home": "/home" } },
      });
      let _ = socket.send(tungstenite::Message::Text(ready.to_string().into()));
      for value in &script {
        let item = json!({ "type": "item", "streamId": stream_id, "value": value });
        let _ = socket.send(tungstenite::Message::Text(item.to_string().into()));
      }
      thread::sleep(Duration::from_secs(5));
    }
  });
  port
}

/// A mux socket that serves one generic Remote stream: echoes the client stream id, sends `script`
/// as items, then holds the socket open.
pub fn fake_ws_stream(script: Vec<Value>) -> u16 {
  let listener = TcpListener::bind("127.0.0.1:0").unwrap();
  let port = listener.local_addr().unwrap().port();
  thread::spawn(move || {
    for stream in listener.incoming() {
      let Ok(stream) = stream else { continue };
      let Ok(mut socket) = tungstenite::accept(stream) else {
        continue;
      };
      let Ok(tungstenite::Message::Text(open)) = socket.read() else {
        continue;
      };
      let Ok(frame) = serde_json::from_str::<Value>(open.as_str()) else {
        continue;
      };
      let stream_id = frame["streamId"].as_str().unwrap_or("x").to_owned();
      for value in &script {
        let item = json!({ "type": "item", "streamId": stream_id, "value": value });
        let _ = socket.send(tungstenite::Message::Text(item.to_string().into()));
      }
      thread::sleep(Duration::from_secs(3));
    }
  });
  port
}

/// Parses recorded `$events/result` calls into their `payload.args` objects.
pub fn result_args(requests: &Requests) -> Vec<Value> {
  requests
    .lock()
    .unwrap()
    .iter()
    .filter(|(path, _, _)| path == "/api/$events/result")
    .filter_map(|(_, _, body)| serde_json::from_str::<Value>(body).ok())
    .filter_map(|envelope| envelope["payload"]["args"].as_object().cloned())
    .map(Value::Object)
    .collect()
}

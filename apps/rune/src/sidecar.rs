//! Bundled `dsh web` sidecar: spawn, parse its startup line, and store the token.
//!
//! The Host accepts no token from the environment or flags; it prints one `dsh web: <url>?token=…`
//! line on stdout after the listener is bound. That line carries the token in its query, so it is
//! parsed here and never logged or formatted into an error.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::thread;

/// Credential-store service under which the sidecar token is kept.
pub const CREDENTIAL_SERVICE: &str = "dsh-rune-sidecar";

/// Environment variable that points at a specific sidecar executable.
pub const SIDECAR_ENV: &str = "DSH_SIDECAR";

/// Startup facts parsed from the sidecar's printed line.
#[derive(Clone)]
pub struct Startup {
  /// Host origin, for example `http://127.0.0.1:63937`.
  pub base: String,
  /// Launch token from the printed URL query.
  pub token: String,
}

impl std::fmt::Debug for Startup {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Startup")
      .field("base", &self.base)
      .field("token", &"<redacted>")
      .finish()
  }
}

/// Result of waiting for the sidecar's startup line.
pub type StartupResult = Result<Startup, String>;

/// Executable name of the bundled single-file runtime for this platform.
pub fn exe_name() -> String {
  let platform = if cfg!(target_os = "windows") {
    "win"
  } else if cfg!(target_os = "macos") {
    "macos"
  } else {
    "linux"
  };
  let arch = if cfg!(target_arch = "aarch64") {
    "arm64"
  } else {
    "x64"
  };
  let ext = if cfg!(target_os = "windows") {
    ".exe"
  } else {
    ""
  };
  format!("deepseek-harness-sdk-runtime-{platform}-{arch}{ext}")
}

/// Finds the sidecar: explicit `DSH_SIDECAR`, beside the binary, or under `sidecar/`.
pub fn locate() -> Option<PathBuf> {
  if let Ok(explicit) = std::env::var(SIDECAR_ENV) {
    let path = PathBuf::from(explicit);
    return path.is_file().then_some(path);
  }
  let name = exe_name();
  let exe = std::env::current_exe().ok()?;
  let dir = exe.parent()?;
  let beside = dir.join(&name);
  if beside.is_file() {
    return Some(beside);
  }
  let nested = dir.join("sidecar").join(&name);
  nested.is_file().then_some(nested)
}

/// Parses the Host's `dsh web: <url>?token=…` startup line.
pub fn parse_startup(line: &str) -> Option<Startup> {
  let rest = line.trim().strip_prefix("dsh web:")?.trim();
  let url = url::Url::parse(rest).ok()?;
  let token = url
    .query_pairs()
    .find_map(|(key, value)| (key == "token").then(|| value.into_owned()))
    .filter(|value| !value.is_empty())?;
  let base = format!("{}://{}", url.scheme(), url.authority());
  Some(Startup { base, token })
}

/// A running sidecar. Dropping it terminates the process.
pub struct Sidecar {
  child: Option<Child>,
}

impl Sidecar {
  /// Terminates the sidecar and waits for it to exit.
  pub fn stop(&mut self) {
    if let Some(mut child) = self.child.take() {
      let _ = child.kill();
      let _ = child.wait();
    }
  }
}

impl Drop for Sidecar {
  fn drop(&mut self) {
    self.stop();
  }
}

/// Spawns `<path> web --port 0 --host 127.0.0.1 --no-open` and waits for its startup line.
///
/// The returned receiver yields exactly one result: the parsed origin and token, or an error
/// description that never contains the startup line.
pub fn spawn(path: &Path) -> (Sidecar, Receiver<StartupResult>) {
  let mut command = Command::new(path);
  command.args(["web", "--port", "0", "--host", "127.0.0.1", "--no-open"]);
  spawn_command(command)
}

fn spawn_command(mut command: Command) -> (Sidecar, Receiver<StartupResult>) {
  let (tx, rx) = channel();
  command
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
  #[cfg(windows)]
  {
    use std::os::windows::process::CommandExt;
    // A separate process group keeps the console's Ctrl+C from reaching the child directly.
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    command.creation_flags(CREATE_NEW_PROCESS_GROUP);
  }
  let mut child = match command.spawn() {
    Ok(child) => child,
    Err(error) => {
      let _ = tx.send(Err(format!("cannot start the sidecar: {error}")));
      return (Sidecar { child: None }, rx);
    }
  };
  let stdout = child.stdout.take();
  let stderr = child.stderr.take();
  if let Some(stderr) = stderr {
    // Drain stderr so the child never blocks on a full pipe; keep nothing, since it may echo
    // operator-specific paths and is not needed for the startup handshake.
    thread::spawn(move || {
      let mut reader = BufReader::new(stderr);
      let mut line = String::new();
      while reader
        .read_line(&mut line)
        .map(|read| read > 0)
        .unwrap_or(false)
      {
        line.clear();
      }
    });
  }
  thread::spawn(move || {
    let Some(stdout) = stdout else {
      let _ = tx.send(Err("the sidecar produced no output".to_owned()));
      return;
    };
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    loop {
      line.clear();
      match reader.read_line(&mut line) {
        Ok(0) | Err(_) => {
          let _ = tx.send(Err(
            "the sidecar exited before printing its startup line".to_owned(),
          ));
          return;
        }
        Ok(_) => {
          if let Some(startup) = parse_startup(&line) {
            let _ = tx.send(Ok(startup));
            // Keep draining so the child never blocks writing further output.
            while reader
              .read_line(&mut line)
              .map(|read| read > 0)
              .unwrap_or(false)
            {
              line.clear();
            }
            return;
          }
        }
      }
    }
  });
  (Sidecar { child: Some(child) }, rx)
}

/// Stores the sidecar token in the OS credential store, keyed by origin.
///
/// Blocking; call from the reader thread, never from the render thread.
pub fn store_token(startup: &Startup) {
  let credentials = rune::credentials::Credentials::system();
  let _ = credentials.write(CREDENTIAL_SERVICE, &startup.base, startup.token.as_bytes());
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::time::Duration;

  #[test]
  fn startup_line_parses_origin_and_token() {
    let startup =
      parse_startup("dsh web: http://127.0.0.1:63937/?token=abc-DEF_123\n").expect("startup");
    assert_eq!(startup.base, "http://127.0.0.1:63937");
    assert_eq!(startup.token, "abc-DEF_123");
    assert!(!format!("{startup:?}").contains("abc-DEF_123"));
  }

  #[test]
  fn unrelated_lines_and_missing_tokens_are_ignored() {
    assert!(parse_startup("dsh: warning: 1 entry did not activate").is_none());
    assert!(parse_startup("dsh web: http://127.0.0.1:1/").is_none());
    assert!(parse_startup("dsh web: http://127.0.0.1:1/?token=").is_none());
  }

  #[cfg(windows)]
  fn fake_sidecar_command() -> Command {
    let mut command = Command::new("cmd");
    command.args([
      "/C",
      "echo dsh: warning& echo dsh web: http://127.0.0.1:4567/?token=secret-token",
    ]);
    command
  }

  #[cfg(not(windows))]
  fn fake_sidecar_command() -> Command {
    let mut command = Command::new("sh");
    command.args([
      "-c",
      "echo 'dsh: warning'; echo 'dsh web: http://127.0.0.1:4567/?token=secret-token'",
    ]);
    command
  }

  #[test]
  fn spawn_reports_the_startup_line_and_skips_other_output() {
    let (mut sidecar, rx) = spawn_command(fake_sidecar_command());
    let startup = rx
      .recv_timeout(Duration::from_secs(10))
      .expect("startup result")
      .expect("startup");
    assert_eq!(startup.base, "http://127.0.0.1:4567");
    assert_eq!(startup.token, "secret-token");
    sidecar.stop();
  }

  #[cfg(windows)]
  #[test]
  fn spawn_failure_is_reported_without_a_running_child() {
    let (mut sidecar, rx) = spawn(Path::new("Z:\\missing\\sidecar.exe"));
    let error = rx
      .recv_timeout(Duration::from_secs(5))
      .expect("result")
      .expect_err("missing file");
    assert!(error.contains("cannot start the sidecar"), "{error}");
    sidecar.stop();
  }
}

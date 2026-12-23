//! Background-job rows from the `job/list` stream.

use serde::Deserialize;
use serde_json::Value;

/// One visible background job as the Host projects it.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobRow {
  /// Registry id.
  pub id: String,
  /// Producer kind, for example `bash`.
  #[serde(default)]
  pub kind: String,
  /// One-line label.
  #[serde(default)]
  pub label: String,

  /// `running`, `stopping`, `completed`, `killed`, or `failed`.
  #[serde(default)]
  pub status: String,
  /// Live progress line.
  #[serde(default)]
  pub progress: Option<String>,
  /// Terminal reason.
  #[serde(default)]
  pub detail: Option<String>,
  /// Process exit code once settled.
  #[serde(default)]
  pub exit_code: Option<i32>,
  /// Registration time in Unix milliseconds.
  #[serde(default)]
  pub started_at: i64,
}

impl JobRow {
  /// Whether the job still runs or is stopping.
  pub fn live(&self) -> bool {
    self.status == "running" || self.status == "stopping"
  }

  /// The state text shown after the label.
  pub fn state_text(&self) -> String {
    if let Some(progress) = self.progress.as_deref().filter(|text| !text.is_empty()) {
      return progress.to_owned();
    }
    if let Some(detail) = self.detail.as_deref().filter(|text| !text.is_empty()) {
      return detail.to_owned();
    }
    if let Some(code) = self.exit_code {
      return format!("exit {code}");
    }
    self.status.clone()
  }
}

/// Parses one `job/list` frame; unknown frames yield `None`.
pub fn parse_frame(value: &Value) -> Option<Vec<JobRow>> {
  if value["type"].as_str() != Some("rows") {
    return None;
  }
  let jobs = value["jobs"].as_array()?;
  let mut rows = Vec::with_capacity(jobs.len());
  for job in jobs {
    match serde_json::from_value::<JobRow>(job.clone()) {
      Ok(row) => rows.push(row),
      Err(_) => continue,
    }
  }
  rows.sort_by_key(|row| std::cmp::Reverse(row.started_at));
  Some(rows)
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn rows_frame_parses_newest_first() {
    let frame = json!({
      "type": "rows",
      "jobs": [
        { "id": "bash-1", "kind": "bash", "label": "pnpm test", "status": "completed", "startedAt": 100, "exitCode": 0 },
        { "id": "bash-2", "kind": "bash", "label": "watch", "status": "running", "progress": "3/10", "startedAt": 200 },
      ],
    });
    let rows = parse_frame(&frame).expect("rows");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].id, "bash-2");
    assert!(rows[0].live());
    assert_eq!(rows[0].state_text(), "3/10");
    assert_eq!(rows[1].state_text(), "exit 0");
    assert!(!rows[1].live());
  }

  #[test]
  fn other_frames_are_ignored() {
    assert!(parse_frame(&json!({ "type": "status" })).is_none());
    assert!(parse_frame(&json!({ "type": "rows" })).is_none());
  }
}

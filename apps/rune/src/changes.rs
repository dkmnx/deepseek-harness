//! Workspace change summaries and per-file comparisons served for `workspace/changes` events.

use serde_json::Value;

/// One file changed during a turn.
#[derive(Clone, Debug, Default)]
pub struct ChangedFile {
  /// Path relative to the Session working directory, or an absolute path outside it.
  pub path: String,
  /// Sort key and label the Host serves.
  pub display: String,
  /// Lines added.
  pub added: i64,
  /// Lines deleted.
  pub deleted: i64,
  /// The Host reported the file as binary.
  pub binary: bool,
  /// A captured side exceeded the plugin's byte cap.
  pub oversized: bool,
}

impl ChangedFile {
  /// The line-count label shown beside the file.
  pub fn counts(&self) -> String {
    if self.binary {
      return "binary".to_owned();
    }
    if self.oversized {
      return "large".to_owned();
    }
    format!("+{} -{}", self.added, self.deleted)
  }
}

/// Files changed during one top-level turn.
#[derive(Clone, Debug, Default)]
pub struct ChangesSummary {
  /// The summarized turn.
  pub turn: i64,
  /// Working directory the listed paths are relative to.
  pub cwd: String,
  /// Changed files in the Host's display order.
  pub files: Vec<ChangedFile>,
  /// Complete changed-file count, including files beyond the cap.
  pub total: i64,
  /// Lines added over every changed file.
  pub added: i64,
  /// Lines deleted over every changed file.
  pub deleted: i64,
}

/// One unified-diff hunk.
#[derive(Clone, Debug, Default)]
pub struct Hunk {
  /// First line in the turn-start content.
  pub old_start: i64,
  /// Hunk lines from the turn-start content.
  pub old_lines: i64,
  /// First line in the turn-end content.
  pub new_start: i64,
  /// Hunk lines from the turn-end content.
  pub new_lines: i64,
  /// Hunk body, each line prefixed with `+`, `-`, or a space.
  pub lines: Vec<String>,
}

/// One listed file's comparison.
#[derive(Clone, Debug)]
pub enum FileDiff {
  /// A line comparison.
  Text {
    /// Whether the file existed at turn start.
    before: bool,
    /// Whether the file existed at turn end.
    after: bool,
    /// Hunks in file order.
    hunks: Vec<Hunk>,
    /// The comparison hit its timeout and shows every line as replaced.
    coarse: bool,
  },
  /// The Host serves no lines for a binary file.
  Binary,
  /// The Host serves no lines for a file above its byte cap.
  Oversized,
}

impl FileDiff {
  /// The text shown for one comparison, capped at `limit` characters.
  pub fn text(&self, limit: usize) -> String {
    let mut out = String::new();
    match self {
      Self::Binary => out.push_str("binary file: no comparison"),
      Self::Oversized => out.push_str("file too large: no comparison"),
      Self::Text {
        before,
        after,
        hunks,
        coarse,
      } => {
        if !before {
          out.push_str("new file\n");
        } else if !after {
          out.push_str("deleted file\n");
        }
        if *coarse {
          out.push_str("comparison timed out; every line shown as replaced\n");
        }
        for hunk in hunks {
          out.push_str(&format!(
            "@@ -{},{} +{},{} @@\n",
            hunk.old_start, hunk.old_lines, hunk.new_start, hunk.new_lines
          ));
          for line in &hunk.lines {
            out.push_str(line);
            out.push('\n');
          }
        }
      }
    }
    if out.len() > limit {
      out.truncate(limit);
      out.push('…');
    }
    out
  }
}

/// Parses the `changes.summary` reply.
pub fn parse_summary(value: &Value) -> Option<ChangesSummary> {
  let files = value["files"].as_array()?;
  let mut parsed = Vec::with_capacity(files.len());
  for file in files {
    let Some(path) = file["path"].as_str().filter(|path| !path.is_empty()) else {
      continue;
    };
    parsed.push(ChangedFile {
      path: path.to_owned(),
      display: file["display"].as_str().unwrap_or(path).to_owned(),
      added: file["added"].as_i64().unwrap_or_default(),
      deleted: file["deleted"].as_i64().unwrap_or_default(),
      binary: file["binary"].as_bool() == Some(true),
      oversized: file["oversized"].as_bool() == Some(true),
    });
  }
  let total = value["total"].as_i64().unwrap_or(parsed.len() as i64);
  Some(ChangesSummary {
    turn: value["turn"].as_i64().unwrap_or_default(),
    cwd: value["cwd"].as_str().unwrap_or_default().to_owned(),
    files: parsed,
    total,
    added: value["added"].as_i64().unwrap_or_default(),
    deleted: value["deleted"].as_i64().unwrap_or_default(),
  })
}

/// Parses the `changes.diff` reply.
pub fn parse_diff(value: &Value) -> Option<FileDiff> {
  match value["kind"].as_str()? {
    "binary" => Some(FileDiff::Binary),
    "oversized" => Some(FileDiff::Oversized),
    "text" => {
      let hunks = value["hunks"]
        .as_array()?
        .iter()
        .map(|hunk| Hunk {
          old_start: hunk["oldStart"].as_i64().unwrap_or_default(),
          old_lines: hunk["oldLines"].as_i64().unwrap_or_default(),
          new_start: hunk["newStart"].as_i64().unwrap_or_default(),
          new_lines: hunk["newLines"].as_i64().unwrap_or_default(),
          lines: hunk["lines"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|line| line.as_str().map(str::to_owned))
            .collect(),
        })
        .collect();
      Some(FileDiff::Text {
        before: value["before"].as_bool().unwrap_or(true),
        after: value["after"].as_bool().unwrap_or(true),
        hunks,
        coarse: value["coarse"].as_bool() == Some(true),
      })
    }
    _ => None,
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn summary_parses_files_and_totals() {
    let value = json!({
      "turn": 3,
      "cwd": "/work",
      "total": 12,
      "added": 40,
      "deleted": 5,
      "files": [
        { "path": "src/a.rs", "display": "src/a.rs", "added": 10, "deleted": 2 },
        { "path": "logo.png", "display": "logo.png", "added": 0, "deleted": 0, "binary": true },
      ],
    });
    let summary = parse_summary(&value).expect("summary");
    assert_eq!(summary.turn, 3);
    assert_eq!(summary.total, 12);
    assert_eq!(summary.files.len(), 2);
    assert_eq!(summary.files[0].counts(), "+10 -2");
    assert_eq!(summary.files[1].counts(), "binary");
  }

  #[test]
  fn diff_parses_hunks_and_refusals() {
    let text = json!({
      "kind": "text",
      "path": "src/a.rs",
      "display": "src/a.rs",
      "before": true,
      "after": true,
      "coarse": false,
      "hunks": [{ "oldStart": 1, "oldLines": 1, "newStart": 1, "newLines": 2, "lines": ["-old", "+new", "+more"] }],
    });
    let diff = parse_diff(&text).expect("diff");
    let rendered = diff.text(4000);
    assert!(rendered.contains("@@ -1,1 +1,2 @@"));
    assert!(rendered.contains("+new"));
    assert_eq!(
      parse_diff(&json!({ "kind": "binary", "path": "a", "display": "a" }))
        .expect("binary")
        .text(100),
      "binary file: no comparison"
    );
    assert!(parse_diff(&json!({ "kind": "other" })).is_none());
  }
}

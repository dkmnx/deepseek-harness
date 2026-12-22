//! Session list rows as the Host sends them.

use serde::Deserialize;

/// One visible Session row from `session/list`.
#[derive(Clone, Debug, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummary {
  /// Session identity.
  pub session_id: String,
  /// Last activity, in Unix milliseconds.
  pub updated_at: i64,
  /// Whether an Agent turn is running.
  pub running: bool,
  /// Whether the Session has no messages yet.
  pub blank: bool,
  /// Whether a live Agent owns the Session.
  pub agent_available: bool,
  /// Direct-parent subagent address, when present.
  #[serde(default)]
  pub parent_session_id: Option<String>,
  /// Working directory recorded for the Session.
  #[serde(default)]
  pub cwd: Option<String>,
}

impl SessionSummary {
  /// Whether the row matches a local filter query, case-insensitively.
  pub fn matches(&self, query: &str) -> bool {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
      return true;
    }
    let haystacks = [
      self.session_id.to_lowercase(),
      self.cwd.clone().unwrap_or_default().to_lowercase(),
      self
        .parent_session_id
        .clone()
        .unwrap_or_default()
        .to_lowercase(),
    ];
    haystacks.iter().any(|value| value.contains(&query))
  }
}
/// One host search hit.
#[derive(Clone, Debug, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSearchItem {
  /// Session identity.
  pub session_id: String,
  /// Matching text excerpt.
  pub snippet: String,
}

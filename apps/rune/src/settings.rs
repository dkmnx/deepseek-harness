//! Settings namespaces as `settings/describe` reports them.

use serde_json::Value;

/// One settings namespace's redacted values and revision.
#[derive(Clone, Debug, Default)]
pub struct SettingsNamespace {
  /// Namespace key, for example `agent-default-model`.
  pub ns: String,
  /// Revision to echo on a write.
  pub revision: i64,
  /// Resolved redacted values (defaults plus composition base plus user layer).
  pub value: Value,
  /// Raw user section, when one exists; presence marks a user override.
  pub user: Option<Value>,
}

/// Parses one namespace view from `settings/describe` or a write reply.
pub fn parse_namespace(value: &Value) -> Option<SettingsNamespace> {
  Some(SettingsNamespace {
    ns: value["ns"].as_str()?.to_owned(),
    revision: value["revision"].as_i64().unwrap_or_default(),
    value: value["value"].clone(),
    user: value.get("user").filter(|user| !user.is_null()).cloned(),
  })
}

/// One `settings/describe` reply.
#[derive(Clone, Debug)]
pub struct Settings {
  /// Whether the profile accepts writes.
  pub writable: bool,
  /// Namespaces in provider order.
  pub namespaces: Vec<SettingsNamespace>,
}

/// Parses a `settings/describe` value; unknown shapes yield `None`.
pub fn parse_describe(value: &Value) -> Option<Settings> {
  let namespaces = value["namespaces"].as_array()?;
  let mut parsed = Vec::with_capacity(namespaces.len());
  for namespace in namespaces {
    let Some(ns) = namespace["ns"].as_str() else {
      continue;
    };
    parsed.push(SettingsNamespace {
      ns: ns.to_owned(),
      revision: namespace["revision"].as_i64().unwrap_or_default(),
      value: namespace["value"].clone(),
      user: namespace
        .get("user")
        .filter(|user| !user.is_null())
        .cloned(),
    });
  }
  parsed.sort_by(|left, right| left.ns.cmp(&right.ns));
  Some(Settings {
    writable: value["writable"].as_bool().unwrap_or(false),
    namespaces: parsed,
  })
}

/// Pretty-prints a value for one namespace's read-only view.
pub fn pretty(value: &Value) -> String {
  serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn describe_parses_sorted_namespaces() {
    let value = json!({
      "writable": true,
      "hasDocument": true,
      "namespaces": [
        { "ns": "connection", "revision": 2, "value": { "reconnect": true } },
        { "ns": "agent-default-model", "revision": 1, "value": { "provider": "deepseek", "model": "x" }, "user": { "model": "x" } },
      ],
    });
    let settings = parse_describe(&value).expect("settings");
    assert!(settings.writable);
    assert_eq!(settings.namespaces.len(), 2);
    assert_eq!(settings.namespaces[0].ns, "agent-default-model");
    assert_eq!(settings.namespaces[0].revision, 1);
    assert_eq!(settings.namespaces[0].value["model"], "x");
    assert!(settings.namespaces[0].user.is_some());
    assert!(settings.namespaces[1].user.is_none());
  }

  #[test]
  fn unknown_shapes_are_ignored() {
    assert!(parse_describe(&json!({ "writable": true })).is_none());
  }
}

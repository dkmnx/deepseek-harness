//! Pending Host waterfalls mapped onto the reused dock and back into wire replies.

use opencode_kit::model::{Field, FieldKind, FieldOption, Pending};
use serde_json::{Value, json};
use session_view::dock::Dock;

/// Event name for a tool approval request.
pub const APPROVAL: &str = "approval/request";
/// Event name for a user question request.
pub const QUESTIONS: &str = "user-questions/request";

/// One pending waterfall the client may answer.
#[derive(Clone, Debug)]
pub struct Interaction {
  /// Event name, for example `approval/request`.
  pub event: String,
  /// Correlation id used in the reply.
  pub id: String,
  /// Projected request fields.
  pub request: Value,
  /// Whether a reply is already on its way.
  pub responding: bool,
}

impl Interaction {
  /// Whether this client knows how to answer the event.
  pub fn is_known(&self) -> bool {
    self.event == APPROVAL || self.event == QUESTIONS
  }

  /// Maps the request into the dock's `Pending` value for `session`.
  ///
  /// The wire carries the Agent, not the Session, so the shell attributes the request to the
  /// session it is showing.
  pub fn pending(&self, session: &str) -> Option<Pending> {
    match self.event.as_str() {
      APPROVAL => Some(Pending::Permission {
        id: self.id.clone(),
        session: session.to_owned(),
        action: self.request["toolName"]
          .as_str()
          .unwrap_or("tool")
          .to_owned(),
        resources: Vec::new(),
        message: approval_message(&self.request),
        input: None,
        can_save: false,
        automation: None,
        required: false,
      }),
      QUESTIONS => {
        let fields = question_fields(&self.request)?;
        Some(Pending::Form {
          id: self.id.clone(),
          session: session.to_owned(),
          directory: None,
          title: self.request["questions"][0]["header"]
            .as_str()
            .unwrap_or("Question")
            .to_owned(),
          fields,
          kind: Some("question".to_owned()),
        })
      }
      _ => None,
    }
  }
}

/// The reason line shown on the permission dock.
fn approval_message(request: &Value) -> String {
  if let Some(text) = request["displayReason"]["en"].as_str() {
    return text.to_owned();
  }
  if let Some(text) = request["reason"].as_str() {
    return text.to_owned();
  }
  let tool = request["toolName"].as_str().unwrap_or("tool");
  format!("Allow {tool} to run?")
}

/// Maps DSH questions onto dock form fields, or `None` when any question lacks an id.
///
/// The dock shows `Field.description` as the prompt, so the question text lives there; `detail`
/// follows it and `header` becomes the field title.
fn question_fields(request: &Value) -> Option<Vec<Field>> {
  let questions = request["questions"].as_array()?;
  if questions.is_empty() {
    return None;
  }
  let mut fields = Vec::with_capacity(questions.len());
  for question in questions {
    let key = question["id"].as_str().filter(|id| !id.is_empty())?;
    let options: Vec<FieldOption> = question["options"]
      .as_array()
      .into_iter()
      .flatten()
      .filter_map(|option| {
        let label = option["label"].as_str()?;
        Some(FieldOption {
          value: label.to_owned(),
          label: label.to_owned(),
          description: option["description"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        })
      })
      .collect();
    let text = question["question"].as_str().unwrap_or_default();
    let description = match question["detail"]
      .as_str()
      .filter(|value| !value.is_empty())
    {
      Some(detail) => format!("{text}\n\n{detail}"),
      None => text.to_owned(),
    };
    let title = question["header"]
      .as_str()
      .filter(|value| !value.is_empty())
      .unwrap_or(text);
    fields.push(Field {
      key: key.to_owned(),
      title: title.to_owned(),
      description,
      kind: if question["multiSelect"].as_bool() == Some(true) {
        FieldKind::Multi
      } else {
        FieldKind::Text
      },
      options,
      custom: true,
      required: true,
      min_items: None,
      max_items: None,
    });
  }
  Some(fields)
}

/// The reply outcome for one permission decision, or `None` when DSH has no such grant.
pub fn approval_outcome(decision: &str) -> Option<Value> {
  match decision {
    "once" => Some(json!({ "kind": "result", "value": "allowed-once" })),
    "reject" => Some(json!({ "kind": "result", "value": "rejected" })),
    // DSH has no persistent approval grant, so the dock hides "always" and never sends it.
    _ => None,
  }
}

/// The outcome that delegates a request to the next answerer.
pub fn next_outcome() -> Value {
  json!({ "kind": "next" })
}

/// Builds the `user-questions/request` reply from the dock's per-field state.
///
/// Keys are `"{form_id}/{question_id}"`, matching `Dock`'s own field map. `Dock::answer` collapses
/// multi-select and custom text into one value, so the batch is built here instead.
pub fn question_answer(dock: &Dock, form_id: &str, request: &Value) -> Value {
  let mut answers = Vec::new();
  for question in request["questions"].as_array().into_iter().flatten() {
    let Some(id) = question["id"].as_str() else {
      continue;
    };
    let key = format!("{form_id}/{id}");
    let selected = dock.picks.get(&key).cloned().unwrap_or_default();
    let custom = dock
      .custom_on(&key)
      .then(|| dock.typed.get(&key))
      .flatten()
      .map(|edit| edit.text.trim().to_owned())
      .filter(|text| !text.is_empty());
    let mut item = json!({ "id": id, "selected": selected });
    if let Some(custom) = custom {
      item["custom"] = json!(custom);
    }
    answers.push(item);
  }
  json!({ "answers": answers })
}

#[cfg(test)]
mod tests {
  use super::*;

  fn approval() -> Interaction {
    Interaction {
      event: APPROVAL.to_owned(),
      id: "evt-1".to_owned(),
      request: json!({
        "toolName": "shell",
        "callId": "call-1",
        "reason": "run the test suite",
      }),
      responding: false,
    }
  }

  fn questions() -> Interaction {
    Interaction {
      event: QUESTIONS.to_owned(),
      id: "evt-2".to_owned(),
      request: json!({
        "questions": [
          {
            "id": "q1",
            "question": "Which target?",
            "options": [{ "label": "debug" }, { "label": "release", "description": "optimized" }],
          },
          {
            "id": "q2",
            "question": "Which checks?",
            "multiSelect": true,
            "options": [{ "label": "unit" }, { "label": "lint" }],
          },
        ],
      }),
      responding: false,
    }
  }

  #[test]
  fn approval_maps_to_a_permission_without_save() {
    match approval().pending("ses_1").expect("pending") {
      Pending::Permission {
        id,
        session,
        action,
        message,
        can_save,
        ..
      } => {
        assert_eq!(id, "evt-1");
        assert_eq!(session, "ses_1");
        assert_eq!(action, "shell");
        assert_eq!(message, "run the test suite");
        assert!(!can_save, "DSH has no persistent approval grant");
      }
      other => panic!("expected a permission, got {other:?}"),
    }
  }

  #[test]
  fn decisions_map_to_dsh_outcomes() {
    assert_eq!(
      approval_outcome("once"),
      Some(json!({ "kind": "result", "value": "allowed-once" }))
    );
    assert_eq!(
      approval_outcome("reject"),
      Some(json!({ "kind": "result", "value": "rejected" }))
    );
    assert_eq!(approval_outcome("always"), None);
    assert_eq!(next_outcome(), json!({ "kind": "next" }));
  }

  #[test]
  fn questions_map_to_form_fields() {
    match questions().pending("ses_1").expect("pending") {
      Pending::Form { fields, .. } => {
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].key, "q1");
        assert_eq!(
          fields[0].description, "Which target?",
          "the dock renders description as the prompt"
        );
        assert_eq!(fields[0].kind, FieldKind::Text);
        assert_eq!(fields[0].options.len(), 2);
        assert_eq!(fields[0].options[1].description, "optimized");
        assert!(fields[0].required && fields[0].custom);
        assert_eq!(fields[1].kind, FieldKind::Multi);
      }
      other => panic!("expected a form, got {other:?}"),
    }
  }

  #[test]
  fn header_and_detail_keep_the_question_text_as_the_prompt() {
    let request = json!({
      "questions": [{
        "id": "q1",
        "header": "Build target",
        "question": "Which target should the build use?",
        "detail": "The choice changes the output directory.",
      }],
    });
    let fields = question_fields(&request).expect("fields");
    assert_eq!(fields[0].title, "Build target");
    assert!(
      fields[0]
        .description
        .contains("Which target should the build use?"),
      "{}",
      fields[0].description
    );
    assert!(fields[0].description.contains("output directory"));
  }

  #[test]
  fn a_question_without_an_id_is_not_renderable() {
    let broken = Interaction {
      event: QUESTIONS.to_owned(),
      id: "evt-4".to_owned(),
      request: json!({
        "questions": [{ "id": "q1", "question": "one" }, { "question": "missing id" }],
      }),
      responding: false,
    };
    assert!(broken.pending("ses_1").is_none());
    let blank = Interaction {
      event: QUESTIONS.to_owned(),
      id: "evt-6".to_owned(),
      request: json!({ "questions": [{ "id": "", "question": "one" }] }),
      responding: false,
    };
    assert!(
      blank.pending("ses_1").is_none(),
      "an empty id cannot be answered"
    );
    let empty = Interaction {
      event: QUESTIONS.to_owned(),
      id: "evt-5".to_owned(),
      request: json!({ "questions": [] }),
      responding: false,
    };
    assert!(empty.pending("ses_1").is_none());
  }

  #[test]
  fn answers_keep_every_selected_option() {
    let mut dock = Dock::default();
    dock
      .picks
      .insert("evt-2/q1".to_owned(), vec!["debug".to_owned()]);
    dock.picks.insert(
      "evt-2/q2".to_owned(),
      vec!["unit".to_owned(), "lint".to_owned()],
    );
    let request = questions().request;
    let answer = question_answer(&dock, "evt-2", &request);
    assert_eq!(
      answer,
      json!({
        "answers": [
          { "id": "q1", "selected": ["debug"] },
          { "id": "q2", "selected": ["unit", "lint"] },
        ]
      })
    );
  }

  #[test]
  fn unknown_events_have_no_pending_and_are_delegated() {
    let unknown = Interaction {
      event: "something/else".to_owned(),
      id: "evt-3".to_owned(),
      request: json!({}),
      responding: false,
    };
    assert!(!unknown.is_known());
    assert!(unknown.pending("ses_1").is_none());
  }
}

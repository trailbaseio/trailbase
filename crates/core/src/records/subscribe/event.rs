use axum::response::sse::Event as SseEvent;
use serde::{Deserialize, Serialize};
use serde_repr::{Deserialize_repr, Serialize_repr};
use std::sync::Arc;
use trailbase_schema::json::{FileMetadataSanitizer, record_to_json_expand_ref};

use crate::AppState;
use crate::records::file_token::build_file_metadata_sanitizer;
use crate::records::{RecordApi, RecordError};

pub type Record = Vec<(String, trailbase_sqlite::Value)>;

#[derive(Debug, Clone, Copy, Deserialize_repr, Serialize_repr, PartialEq)]
#[repr(i64)]
pub enum EventErrorStatus {
  /// Unknown or unspecified error.
  Unknown = 0,
  /// Access forbidden.
  Forbidden = 1,
  /// Server-side event-loss, e.g. a buffer ran out of capacity. This does not account for
  /// additional losses that may happen between the TrailBase server and the client. This
  /// needs to be determined client-side based on event `seq` numbers.
  Loss = 2,
  /// Failed ot serialize the change event to JSON.
  Serialization = 3,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct EventError {
  pub status: EventErrorStatus,
  pub message: Option<String>,
}

/// Pre-serialized EventPayload with custom Serializer (skips records, which are for filtering
/// only).
#[derive(Debug, Clone)]
pub enum EventPayload {
  Insert {
    json: Box<serde_json::value::RawValue>,
    record: Record,
  },
  Update {
    json: Box<serde_json::value::RawValue>,
    record: Record,
  },
  Delete {
    json: Box<serde_json::value::RawValue>,
    record: Record,
  },
  Error(Box<serde_json::value::RawValue>),
  Ping,
}

impl EventPayload {
  pub fn insert(json: Box<serde_json::value::RawValue>, record: Record) -> Self {
    return Self::Insert { json, record };
  }

  pub fn update(json: Box<serde_json::value::RawValue>, record: Record) -> Self {
    return Self::Update { json, record };
  }

  pub fn delete(json: Box<serde_json::value::RawValue>, record: Record) -> Self {
    return Self::Delete { json, record };
  }

  pub fn error(err: &EventError) -> Self {
    return Self::Error(serde_json::value::to_raw_value(err).unwrap_or_default());
  }

  pub fn ping() -> Self {
    return Self::Ping;
  }

  #[inline]
  pub fn into_sse_event(
    self: Arc<EventPayload>,
    state: &AppState,
    api: &RecordApi,
    seq: i64,
  ) -> Result<SseEvent, RecordError> {
    /// What's ultimately serialized and sent to clients. Contains a per-subscription sequence number
    /// to discover event loss.
    #[derive(Clone, Serialize)]
    #[serde(untagged)]
    pub enum ChangeEvent<'a> {
      Forward {
        #[serde(flatten)]
        event: Arc<EventPayload>,
        // Sequence number is counted by each subscription handler to detect event loss due to network
        // issues.
        // NOTE: Is signed because Avro doesn't support unsigned.
        seq: i64,
      },
      Insert {
        #[serde(rename = "Insert")]
        insert: trailbase_schema::json::Value<'a>,
        seq: i64,
      },
      Update {
        #[serde(rename = "Update")]
        update: trailbase_schema::json::Value<'a>,
        seq: i64,
      },
      Delete {
        #[serde(rename = "Delete")]
        delete: trailbase_schema::json::Value<'a>,
        seq: i64,
      },
    }

    fn build_record<'a>(
      state: &AppState,
      api: &'a RecordApi,
      record: &'a Record,
    ) -> Result<trailbase_schema::json::Value<'a>, RecordError> {
      let file_metadata_sanitizer = if api.has_file_columns() {
        let record_id = record
          .iter()
          .find(|(k, _v)| {
            return *k == api.record_pk_column().column.name;
          })
          .ok_or(RecordError::Internal("pk not found".into()))?;

        Some(build_file_metadata_sanitizer(
          state.file_token_key(),
          api.table_name(),
          &record_id.1,
        ))
      } else {
        None
      };

      let json_obj = record_to_json_expand_ref(
        api.columns(),
        api.expand(),
        record,
        // NOTE: We don't support actual expansion for subscriptions.
        None,
        file_metadata_sanitizer
          .as_ref()
          .map(|sanitizer| sanitizer as &FileMetadataSanitizer),
      )
      .map_err(|err| RecordError::Internal(err.into()))?;

      return Ok(trailbase_schema::json::Value::Object(json_obj));
    }

    let ev: ChangeEvent = match &*self {
      Self::Ping => {
        return Ok(SseEvent::default().comment("ping"));
      }
      Self::Insert { record, .. } => {
        if api.has_excluded_columns() || !api.expand().is_empty() {
          ChangeEvent::Insert {
            insert: build_record(state, api, record)?,
            seq,
          }
        } else {
          ChangeEvent::Forward { event: self, seq }
        }
      }
      Self::Update { record, .. } => {
        if api.has_excluded_columns() || !api.expand().is_empty() {
          ChangeEvent::Update {
            update: build_record(state, api, record)?,
            seq,
          }
        } else {
          ChangeEvent::Forward { event: self, seq }
        }
      }
      Self::Delete { record, .. } => {
        if api.has_excluded_columns() || !api.expand().is_empty() {
          ChangeEvent::Delete {
            delete: build_record(state, api, record)?,
            seq,
          }
        } else {
          ChangeEvent::Forward { event: self, seq }
        }
      }
      Self::Error(_) => ChangeEvent::Forward { event: self, seq },
    };

    let s = serde_json::to_string(&ev).map_err(|err| RecordError::Internal(err.into()))?;
    return Ok(SseEvent::default().data(&s));
  }

  #[cfg(feature = "ws")]
  #[inline]
  pub fn into_ws_event(
    self: Arc<EventPayload>,
    state: &AppState,
    api: &RecordApi,
  ) -> Result<axum::extract::ws::Message, RecordError> {
    if api.has_excluded_columns() {
      return Err(RecordError::Internal(
        "APIs with excluded columns not yet supported in WS mode".into(),
      ));
    }

    return match *self {
      Self::Ping => Err(RecordError::Internal("not implemented".into())),
      _ => Ok(axum::extract::ws::Message::Text(
        serde_json::to_string(&*self)
          .map_err(|err| RecordError::Internal(err.into()))?
          .into(),
      )),
    };
  }
}

impl serde::Serialize for EventPayload {
  fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
  where
    S: serde::Serializer,
  {
    match *self {
      EventPayload::Insert { ref json, .. } => {
        serializer.serialize_newtype_variant("EventPayload", 0, "Insert", json)
      }
      EventPayload::Update { ref json, .. } => {
        serializer.serialize_newtype_variant("EventPayload", 1, "Update", json)
      }
      EventPayload::Delete { ref json, .. } => {
        serializer.serialize_newtype_variant("EventPayload", 2, "Delete", json)
      }
      EventPayload::Error(ref __field0) => serde::Serializer::serialize_newtype_variant(
        serializer,
        "EventPayload",
        3,
        "Error",
        __field0,
      ),
      EventPayload::Ping => {
        serde::Serializer::serialize_unit_variant(serializer, "EventPayload", 4, "Ping")
      }
    }
  }
}

impl PartialEq for EventPayload {
  fn eq(&self, other: &Self) -> bool {
    return match (self, other) {
      (Self::Insert { json: lhs, .. }, Self::Insert { json: rhs, .. }) => lhs.get() == rhs.get(),
      (Self::Update { json: lhs, .. }, Self::Update { json: rhs, .. }) => lhs.get() == rhs.get(),
      (Self::Delete { json: lhs, .. }, Self::Delete { json: rhs, .. }) => lhs.get() == rhs.get(),
      (Self::Error(lhs), Self::Error(rhs)) => lhs.get() == rhs.get(),
      (Self::Ping, Self::Ping) => true,
      _ => false,
    };
  }
}

/// Represents a serialized change event that needs further filtering, e.g. ACLs.
#[derive(Debug)]
pub struct EventCandidate {
  pub payload: Arc<EventPayload>,
  /// Sequence number is counted by the central broker thread to detect event loss due to
  /// overflowing buffers.
  pub seq: i64,
}

#[cfg(test)]
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub enum TestJsonEventPayload {
  Update(trailbase_schema::json::JsonObject),
  Insert(trailbase_schema::json::JsonObject),
  Delete(trailbase_schema::json::JsonObject),
  Error {
    status: EventErrorStatus,
    message: Option<String>,
  },
  Ping,
}

#[cfg(test)]
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct TestChangeEvent {
  #[serde(flatten)]
  pub event: TestJsonEventPayload,
  pub seq: Option<i64>,
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn serialization_sse_event_test() {
    let json = r#"
            {
              "Error": {
                "status": 1,
                "message": "test"
              },
              "seq": 3
            }
        "#;

    let test_event = serde_json::from_str::<TestChangeEvent>(json).unwrap();
    assert_eq!(Some(3), test_event.seq);
    assert_eq!(
      TestJsonEventPayload::Error {
        status: EventErrorStatus::Forbidden,
        message: Some("test".to_string()),
      },
      test_event.event
    );
  }
}

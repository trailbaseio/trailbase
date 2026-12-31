use axum::extract::{Path, RawQuery, State};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use tokio::time::{Duration, sleep, timeout};
use trailbase_sqlite::params;

use crate::User;
use crate::app_state::{AppState, TestStateOptions, test_config, test_state};
use crate::config::proto;
use crate::records::subscribe::event::{EventErrorStatus, TestChangeEvent, TestJsonEventPayload};
use crate::records::subscribe::handler::{
  SubscriptionQuery, add_subscription_sse_and_ws_handler, subscribe_sse,
};
use crate::records::test_utils::add_record_api_config;
use crate::records::{RecordApi, RecordError};
use crate::test_util::*;
use crate::util::uuid_to_b64;

async fn setup_world_readable(excluded_columns: &[String], expand: &[String]) -> AppState {
  let state = test_state(None).await.unwrap();
  let conn = state.conn().clone();

  conn
    .execute(
      "\
      CREATE TABLE test ( \
        id      INTEGER PRIMARY KEY, \
        text    TEXT, \
        other   TEXT \
      ) STRICT \
      ",
      (),
    )
    .await
    .unwrap();

  state.rebuild_connection_metadata().await.unwrap();

  // Register message table as record api with moderator read access.
  add_record_api_config(
    &state,
    proto::RecordApiConfig {
      name: Some("api_name".to_string()),
      table_name: Some("test".to_string()),
      enable_subscriptions: Some(true),
      acl_world: [
        proto::PermissionFlag::Create as i32,
        proto::PermissionFlag::Read as i32,
      ]
      .into(),
      excluded_columns: excluded_columns.to_vec(),
      expand: expand.to_vec(),
      ..Default::default()
    },
  )
  .await
  .unwrap();

  return state;
}

#[tokio::test]
async fn subscribe_to_record_test() {
  let state = setup_world_readable(&[], &[]).await;
  let conn = state.conn().clone();

  let record_id_raw = 0;
  let rowid: i64 = conn
    .write_query_row_get(
      "INSERT INTO test (id, text) VALUES ($1, 'foo') RETURNING _rowid_",
      [trailbase_sqlite::Value::Integer(record_id_raw)],
      0,
    )
    .await
    .unwrap()
    .unwrap();

  assert_eq!(rowid, record_id_raw);

  let manager = state.subscription_manager();
  let api = state.lookup_record_api("api_name").unwrap();
  let mut stream = subscribe_to_records(state.clone(), api, "0", None, /* filter= */ None).await;

  assert_eq!(1, manager.num_record_subscriptions());

  // Make sure rebuilding connection metadata doesn't drop subscriptions.
  state.rebuild_connection_metadata().await.unwrap();

  assert_eq!(1, manager.num_record_subscriptions());

  // Make sure updating config doesn't drop subscriptions.
  state
    .validate_and_update_config((**state.get_config()).clone(), None)
    .await
    .unwrap();

  // First event is "connection established".
  assert!(matches!(
    stream.next().await.unwrap().event,
    TestJsonEventPayload::Ping
  ));

  // This should do nothing since nobody is subscribed to id = 5.
  let _ = conn
    .execute(
      "INSERT INTO test (id, text) VALUES ($1, 'baz')",
      [trailbase_sqlite::Value::Integer(5)],
    )
    .await
    .unwrap();

  conn
    .execute(
      "UPDATE test SET text = $1 WHERE _rowid_ = $2",
      params!("bar", rowid),
    )
    .await
    .unwrap();

  let expected = serde_json::json!({
    "id": record_id_raw,
    "text": "bar",
    "other": serde_json::Value::Null,
  });
  match stream.next().await.unwrap().event {
    TestJsonEventPayload::Update(obj) => {
      assert_eq!(Value::Object(obj.clone()), expected);
    }
    x => {
      panic!("Expected update, got: {x:?}");
    }
  };

  conn
    .execute("DELETE FROM test WHERE _rowid_ = $1", params!(rowid))
    .await
    .unwrap();

  match stream.next().await.unwrap().event {
    TestJsonEventPayload::Delete(obj) => {
      assert_eq!(Value::Object(obj.clone()), expected);
    }
    x => {
      panic!("Expected delete, got: {x:?}");
    }
  }

  // Implicitly await for scheduled cleanups to go through.
  conn.read_query_row("SELECT 1", ()).await.unwrap();
}

pub async fn subscribe_to_records(
  state: AppState,
  api: RecordApi,
  record: &str,
  user: Option<User>,
  filter: Option<&str>,
  // ) -> kanal::AsyncReceiver<TestChangeEvent> {
) -> std::pin::Pin<Box<dyn futures_util::Stream<Item = TestChangeEvent>>> {
  let filter = filter.map(|f| SubscriptionQuery::parse(f).unwrap().filter.unwrap());
  let response = subscribe_sse(state, api, record.to_string(), filter, user)
    .await
    .unwrap();

  assert_eq!(200, response.status());

  let cnt = Arc::new(AtomicI64::default());
  let stream = response.into_data_stream();

  return stream
    .take_while(|bytes| std::future::ready(bytes.is_ok()))
    .filter_map(move |bytes| {
      let cnt = cnt.clone();

      return async move {
        let Ok(bytes) = bytes.as_ref() else {
          return None;
        };
        let payload = String::from_utf8_lossy(&bytes).to_string();

        cnt.fetch_add(1, Ordering::SeqCst);
        if cnt.load(Ordering::SeqCst) == 1 {
          // Make sure we have an explicit ping as a first message to establish connection.
          assert!(payload.contains("ping"));

          return Some(TestChangeEvent {
            event: TestJsonEventPayload::Ping,
            seq: None,
          });
        }

        // Ignore heartbeats.
        if let Some((_a, b)) = payload.split_once("data: ") {
          return Some(serde_json::from_str(b).unwrap());
        }
        return None;
      };
    })
    .boxed();
}

#[tokio::test]
async fn subscribe_sse_disables_proxy_buffering() {
  let state = setup_world_readable(&[], &[]).await;

  state
    .conn()
    .execute(
      "INSERT INTO test (id, text) VALUES ($1, 'foo')",
      [trailbase_sqlite::Value::Integer(0)],
    )
    .await
    .unwrap();

  let api = state.lookup_record_api("api_name").unwrap();

  // Both arms of subscribe_sse: the whole table, and one record.
  for record in ["*", "0"] {
    let response = subscribe_sse(state.clone(), api.clone(), record.to_string(), None, None)
      .await
      .unwrap();

    assert!(response.status().is_success());

    let headers = response.headers();
    assert_eq!(
      "text/event-stream",
      headers.get(axum::http::header::CONTENT_TYPE).unwrap(),
    );
    assert_eq!(
      vec!["no-cache"],
      headers
        .get_all(axum::http::header::CACHE_CONTROL)
        .iter()
        .collect::<Vec<_>>(),
    );
    assert_eq!("no", headers.get("x-accel-buffering").unwrap());
  }
}

async fn take_test_events(
  stream: std::pin::Pin<Box<dyn futures_util::Stream<Item = TestChangeEvent>>>,
  n: usize,
) -> Vec<TestChangeEvent> {
  return timeout(Duration::from_secs(4), stream.take(n).collect())
    .await
    .unwrap();
}

#[tokio::test]
async fn subscribe_to_table_test() {
  let state = setup_world_readable(&[], &[]).await;
  let conn = state.conn().clone();

  let manager = state.subscription_manager();
  let api = state.lookup_record_api("api_name").unwrap();

  {
    let mut stream = subscribe_to_records(state.clone(), api, "*", None, /* filter= */ None).await;

    assert_eq!(1, manager.num_table_subscriptions());
    // First event is "connection established".
    assert!(matches!(
      stream.next().await.unwrap().event,
      TestJsonEventPayload::Ping
    ));

    let record_id_raw = 0;
    conn
      .execute(
        "INSERT INTO test (id, text) VALUES ($1, 'foo')",
        params!(record_id_raw),
      )
      .await
      .unwrap();

    conn
      .execute(
        "UPDATE test SET text = $1 WHERE id = $2",
        params!("bar", record_id_raw),
      )
      .await
      .unwrap();

    match stream.next().await.unwrap().event {
      TestJsonEventPayload::Insert(obj) => {
        let expected = serde_json::json!({
          "id": record_id_raw,
          "text": "foo",
          "other": serde_json::Value::Null,
        });
        assert_eq!(Value::Object(obj.clone()), expected);
      }
      x => {
        panic!("Expected insert, got: {x:?}");
      }
    };

    let expected = serde_json::json!({
      "id": record_id_raw,
      "text": "bar",
      "other": serde_json::Value::Null,
    });
    match stream.next().await.unwrap().event {
      TestJsonEventPayload::Update(obj) => {
        assert_eq!(Value::Object(obj.clone()), expected);
      }
      x => {
        panic!("Expected update, got: {x:?}");
      }
    };

    conn
      .execute("DELETE FROM test WHERE id = $1", params!(record_id_raw))
      .await
      .unwrap();

    match stream.next().await.unwrap().event {
      TestJsonEventPayload::Delete(obj) => {
        assert_eq!(Value::Object(obj.clone()), expected);
      }
      x => {
        panic!("Expected delete, got: {x:?}");
      }
    }
  }

  // Implicitly await for scheduled cleanups to go through.
  conn.read_query_row("SELECT 1", ()).await.unwrap();

  assert_eq!(0, manager.num_table_subscriptions());

  sleep(Duration::from_millis(10)).await;

  assert_eq!(0, manager.num_connection_entries());
}

#[tokio::test]
async fn subscribe_to_table_with_excluded_columns_test() {
  let state = setup_world_readable(
    /* excluded_columns= */ &["other".to_string()],
    /* expanded= */ &[],
  )
  .await;
  let conn = state.conn().clone();

  let manager = state.subscription_manager();
  let api = state.lookup_record_api("api_name").unwrap();

  {
    let mut stream = subscribe_to_records(state.clone(), api, "*", None, /* filter= */ None).await;

    assert_eq!(1, manager.num_table_subscriptions());
    // First event is "connection established".
    assert!(matches!(
      stream.next().await.unwrap().event,
      TestJsonEventPayload::Ping
    ));

    let record_id_raw = 0;
    conn
      .execute(
        "INSERT INTO test (id, text) VALUES ($1, 'foo')",
        params!(record_id_raw),
      )
      .await
      .unwrap();

    conn
      .execute(
        "UPDATE test SET text = $1 WHERE id = $2",
        params!("bar", record_id_raw),
      )
      .await
      .unwrap();

    match stream.next().await.unwrap().event {
      TestJsonEventPayload::Insert(obj) => {
        let expected = serde_json::json!({
          "id": record_id_raw,
          "text": "foo",
        });
        assert_eq!(Value::Object(obj.clone()), expected);
      }
      x => {
        panic!("Expected insert, got: {x:?}");
      }
    };

    let expected = serde_json::json!({
      "id": record_id_raw,
      "text": "bar",
    });
    match stream.next().await.unwrap().event {
      TestJsonEventPayload::Update(obj) => {
        assert_eq!(Value::Object(obj.clone()), expected);
      }
      x => {
        panic!("Expected update, got: {x:?}");
      }
    };

    conn
      .execute("DELETE FROM test WHERE id = $1", params!(record_id_raw))
      .await
      .unwrap();

    match stream.next().await.unwrap().event {
      TestJsonEventPayload::Delete(obj) => {
        assert_eq!(Value::Object(obj.clone()), expected);
      }
      x => {
        panic!("Expected delete, got: {x:?}");
      }
    }
  }

  // Implicitly await for scheduled cleanups to go through.
  conn.read_query_row("SELECT 1", ()).await.unwrap();

  assert_eq!(0, manager.num_table_subscriptions());

  sleep(Duration::from_millis(10)).await;

  assert_eq!(0, manager.num_connection_entries());
}

#[tokio::test]
async fn subscription_lifecycle_test() {
  let state = setup_world_readable(&[], &[]).await;
  let conn = state.conn().clone();

  let record_id_raw = 0;
  let record_id = trailbase_sqlite::Value::Integer(record_id_raw);
  let rowid: i64 = conn
    .write_query_row_get(
      "INSERT INTO test (id, text) VALUES ($1, 'foo') RETURNING _rowid_",
      [record_id],
      0,
    )
    .await
    .unwrap()
    .unwrap();

  assert_eq!(rowid, record_id_raw);

  let sse = add_subscription_sse_and_ws_handler(
    State(state.clone()),
    Path(("api_name".to_string(), record_id_raw.to_string())),
    None,
    RawQuery(None),
    axum::extract::Request::default(),
  )
  .await;

  let manager = state.subscription_manager();
  assert_eq!(1, manager.num_record_subscriptions());

  drop(sse);

  // Implicitly await for the cleanup to be scheduled on the sqlite executor.
  conn.read_query_row("SELECT 1", ()).await.unwrap();

  assert_eq!(0, manager.num_record_subscriptions());
}

async fn setup_with_tight_acls() -> AppState {
  #[derive(serde::Serialize, schemars::JsonSchema)]
  struct StringArray(Vec<String>);

  let config = {
    let mut config = test_config();

    config.schemas.push(crate::config::proto::JsonSchemaConfig {
      name: Some("StringArray".to_string()),
      schema: Some(serde_json::to_string_pretty(&schemars::schema_for!(StringArray)).unwrap()),
    });

    config
  };

  let state = test_state(Some(TestStateOptions {
    config: Some(config),
    ..Default::default()
  }))
  .await
  .unwrap();
  let conn = state.conn().clone();

  conn
    .execute(
      "\
      CREATE TABLE test ( \
        id          INTEGER PRIMARY KEY, \
        user        BLOB NOT NULL, \
        text        TEXT, \
        json        TEXT CHECK(jsonschema('StringArray', json)) DEFAULT '[]' \
      ) STRICT \
      ",
      (),
    )
    .await
    .unwrap();

  state.rebuild_connection_metadata().await.unwrap();

  // Register message table as record api with moderator read access.
  add_record_api_config(
    &state,
    proto::RecordApiConfig {
      name: Some("api_name".to_string()),
      table_name: Some("test".to_string()),
      enable_subscriptions: Some(true),
      acl_authenticated: [proto::PermissionFlag::Read as i32].into(),
      read_access_rule: Some(
        "EXISTS(SELECT 1 FROM test AS m WHERE _USER_.id = _ROW_.user)".to_string(),
      ),
      ..Default::default()
    },
  )
  .await
  .unwrap();

  return state;
}

#[tokio::test]
async fn subscription_acl_test() {
  futures_util::future::join_all((0..0).map(|_| {
    tokio::spawn(async {
      let state = setup_with_tight_acls().await;
      let conn = state.conn();

      let sse_or = add_subscription_sse_and_ws_handler(
        State(state.clone()),
        Path(("api_name".to_string(), "*".to_string())),
        None,
        RawQuery(None),
        axum::extract::Request::default(),
      )
      .await;

      assert!(matches!(sse_or, Err(RecordError::Forbidden)));

      let TestUserAndLogin {
        user: user_x,
        login: user_x_tokens,
      } = create_and_login_user_for_test(
        &state,
        UserIdentifier::Email("user_x@test.org".to_string()),
        "Secret!1!!",
      )
      .await
      .unwrap();

      // Check that we can subscribe to table wide changes.
      {
        let _ = add_subscription_sse_and_ws_handler(
          State(state.clone()),
          Path(("api_name".to_string(), "*".to_string())),
          User::from_auth_token(&state, &user_x_tokens.auth_token),
          RawQuery(None),
          axum::extract::Request::default(),
        )
        .await
        .unwrap();
      }

      let record_id_raw = 0;
      let record_id = trailbase_sqlite::Value::Integer(record_id_raw);
      let _rowid: i64 = conn
        .write_query_row_get(
          "INSERT INTO test (id, user, text) VALUES ($1, $2, 'foo') RETURNING _rowid_",
          params!(record_id.clone(), user_x.id.into_bytes(),),
          0,
        )
        .await
        .unwrap()
        .unwrap();

      // Assert user_x can subscribe to their record.
      {
        let _ = add_subscription_sse_and_ws_handler(
          State(state.clone()),
          Path(("api_name".to_string(), record_id_raw.to_string())),
          User::from_auth_token(&state, &user_x_tokens.auth_token),
          RawQuery(None),
          axum::extract::Request::default(),
        )
        .await
        .unwrap();
      }

      // Assert user_y cannot subscribe to user_x's record.
      {
        let TestUserAndLogin {
          user: _user_y,
          login: user_y_tokens,
        } = create_and_login_user_for_test(
          &state,
          UserIdentifier::Email("user_y@bar.com".to_string()),
          "Secret!1!!",
        )
        .await
        .unwrap();

        let sse_or = add_subscription_sse_and_ws_handler(
          State(state.clone()),
          Path(("api_name".to_string(), record_id_raw.to_string())),
          User::from_auth_token(&state, &user_y_tokens.auth_token),
          RawQuery(None),
          axum::extract::Request::default(),
        )
        .await;

        assert!(matches!(sse_or, Err(RecordError::Forbidden)));
      }
    })
  }))
  .await;
}

#[tokio::test]
async fn test_acl_selective_table_subs() {
  let state = setup_with_tight_acls().await;
  let conn = state.conn();

  let manager = state.subscription_manager();
  let api = state.lookup_record_api("api_name").unwrap();

  let TestUserAndLogin {
    user: user_x,
    login: user_x_tokens,
  } = create_and_login_user_for_test(
    &state,
    UserIdentifier::Email("user_x@test.org".to_string()),
    "Secret!1!!",
  )
  .await
  .unwrap();

  let TestUserAndLogin {
    user: _user_y,
    login: user_y_tokens,
  } = create_and_login_user_for_test(
    &state,
    UserIdentifier::Email("user_y@bar.com".to_string()),
    "Secret!1!!",
  )
  .await
  .unwrap();

  // Assert events for table subscriptions are selective on ACLs.
  {
    let mut user_x_subscription = subscribe_to_records(
      state.clone(),
      api.clone(),
      "*",
      User::from_auth_token(&state, &user_x_tokens.auth_token),
      /* filter= */ None,
    )
    .await;

    // First event is "connection established".
    assert!(matches!(
      user_x_subscription.next().await.unwrap().event,
      TestJsonEventPayload::Ping
    ));

    let mut user_y_subscription = subscribe_to_records(
      state.clone(),
      api.clone(),
      "*",
      User::from_auth_token(&state, &user_y_tokens.auth_token),
      /* filter= */ None,
    )
    .await;

    assert_eq!(2, manager.num_table_subscriptions());

    let record_id_raw = 1;
    conn
      .execute(
        "INSERT INTO test (id, user, text) VALUES ($1, $2, 'foo')",
        params!(record_id_raw, user_x.id.into_bytes()),
      )
      .await
      .unwrap();

    match user_x_subscription.next().await.unwrap().event {
      TestJsonEventPayload::Insert(obj) => {
        let expected = serde_json::json!({
          "id": record_id_raw,
          "user": uuid_to_b64(&user_x.id),
          "text": "foo",
          "json": Vec::<String>::new(),
        });
        assert_eq!(Value::Object(obj.clone()), expected);
      }
      x => {
        panic!("Expected insert, got: {x:?}");
      }
    };
    assert!(matches!(
      user_y_subscription.next().await.unwrap().event,
      TestJsonEventPayload::Ping
    ));

    // User y should *not* have received the insert event.
    assert!(
      timeout(Duration::from_millis(250), user_y_subscription.next())
        .await
        .is_err(),
    );

    let got = timeout(Duration::from_millis(100), user_y_subscription.next()).await;
    assert!(got.is_err(), "Got: {got:?}");
  }

  // Implicitly await for scheduled cleanups to go through.
  conn.read_query_row("SELECT 1", ()).await.unwrap();

  assert_eq!(0, manager.num_table_subscriptions());
}

#[tokio::test]
async fn subscription_acl_change_owner() {
  let state = setup_with_tight_acls().await;
  let conn = state.conn();

  let TestUserAndLogin {
    user: user_x,
    login: user_x_tokens,
  } = create_and_login_user_for_test(
    &state,
    UserIdentifier::Email("user_x@test.org".to_string()),
    "Secret!1!!",
  )
  .await
  .unwrap();

  let record_id = 0;
  let _rowid: i64 = conn
    .write_query_row_get(
      "INSERT INTO test (id, user, text) VALUES ($1, $2, 'foo') RETURNING _rowid_",
      params!(record_id, user_x.id.into_bytes()),
      0,
    )
    .await
    .unwrap()
    .unwrap();

  let manager = state.subscription_manager();
  let api = state.lookup_record_api("api_name").unwrap();
  let mut stream = subscribe_to_records(
    state.clone(),
    api,
    &record_id.to_string(),
    User::from_auth_token(&state, &user_x_tokens.auth_token),
    /* filter= */ None,
  )
  .await;

  assert_eq!(1, manager.num_record_subscriptions());
  // First event is "connection established".
  assert!(matches!(
    stream.next().await.unwrap().event,
    TestJsonEventPayload::Ping,
  ));

  conn
    .execute(
      "UPDATE test SET text = $1 WHERE id = $2",
      params!("bar", record_id),
    )
    .await
    .unwrap();

  // Unset the owner. This Update should no longer be delivered.
  conn
    .execute(
      "UPDATE test SET user = $1 WHERE id = $2",
      params!(Vec::<u8>::new(), record_id),
    )
    .await
    .unwrap();

  match stream.next().await.unwrap().event {
    TestJsonEventPayload::Update(obj) => {
      let expected = serde_json::json!({
        "id": record_id,
        "user": uuid_to_b64(&user_x.id),
        "text": "bar",
        "json": Vec::<String>::new(),
      });
      assert_eq!(Value::Object(obj), expected);
    }
    x => {
      panic!("Expected update, got: {x:?}");
    }
  }

  match stream.next().await.unwrap().event {
    TestJsonEventPayload::Error { status, .. } => {
      assert_eq!(EventErrorStatus::Forbidden, status);
    }
    x => {
      panic!("Expected error, got: {x:?}");
    }
  }

  drop(stream);

  // Make sure the subscription was cleaned up after the access error.
  // assert!(stream.is_closed());
  assert_eq!(0, manager.num_record_subscriptions());
}

#[tokio::test]
async fn subscription_filter_test() {
  let state = setup_world_readable(&[], &[]).await;
  let conn = state.conn().clone();

  let manager = state.subscription_manager();
  let api = state.lookup_record_api("api_name").unwrap();

  {
    let stream = subscribe_to_records(
      state.clone(),
      api.clone(),
      "*",
      /* user= */ None,
      Some("filter[$and][0][id][$gt]=5&filter[$and][1][id][$lt]=100"),
    )
    .await;

    assert_eq!(1, manager.num_table_subscriptions());

    conn
      .execute("INSERT INTO test (id, text) VALUES ($1, 'foo')", params!(1))
      .await
      .unwrap();

    // This one should get through.
    conn
      .execute(
        "INSERT INTO test (id, text) VALUES ($1, 'foo')",
        params!(25),
      )
      .await
      .unwrap();

    let events = take_test_events(stream, 2).await;

    assert!(matches!(events[0].event, TestJsonEventPayload::Ping));

    match &events[1].event {
      TestJsonEventPayload::Insert(obj) => {
        let expected = serde_json::json!({
          "id": 25,
          "text": "foo",
          "other": serde_json::Value::Null,
        });
        assert_eq!(Value::Object(obj.clone()), expected);
      }
      x => {
        panic!("Expected insert, got: {x:?}");
      }
    };
  }

  // Implicitly await for scheduled cleanups to go through.
  conn.read_query_row("SELECT 1", ()).await.unwrap();

  assert_eq!(0, manager.num_table_subscriptions());
}

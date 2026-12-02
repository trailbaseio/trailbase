use axum::extract::{Path, Query, RawQuery, State};
use const_format::formatcp;
use futures_util::StreamExt;
use serde_json::json;
use std::assert_matches;
use tokio::time::{Duration, timeout};
use trailbase_sqlite::params;

use crate::app_state::*;
use crate::auth::User;
use crate::config::proto::{ConflictResolutionStrategy, PermissionFlag, RecordApiConfig};
use crate::constants::{TENANT_MEMBER_TABLE, TENANT_TABLE};
use crate::extract::Either;
use crate::records::RecordError;
use crate::records::create_record::{CreateRecordQuery, create_record_handler};
use crate::records::list_records::{ListOrGeoJSONResponse, ListRecordsQuery, list_records_handler};
use crate::records::subscribe::event::TestJsonEventPayload;
use crate::records::subscribe::tests::subscribe_to_records;
use crate::records::test_utils::*;
use crate::test_util::*;

async fn add_new_tenant_with_one_member(
  state: &AppState,
  email: &str,
  template_name: &str,
  tenant_name: &str,
) -> (uuid::Uuid, TestUserAndLogin) {
  let user = create_user_for_test(
    state,
    UserIdentifier::Email(email.to_string()),
    "Secret!1!!",
  )
  .await;

  let tenant_id = uuid::Uuid::from_bytes(
    state
      .user_conn()
      .write_query_row_get::<[u8; 16]>(
        formatcp!("INSERT INTO \"{TENANT_TABLE}\" (name, template) VALUES ($1, $2) RETURNING id;"),
        params!(tenant_name.to_string(), template_name.to_string()),
        0,
      )
      .await
      .unwrap()
      .unwrap(),
  );

  state
    .user_conn()
    .execute(
      formatcp!("INSERT INTO \"{TENANT_MEMBER_TABLE}\" (tenant, \"user\") VALUES ($1, $2);"),
      params!(tenant_id.into_bytes(), user.id.into_bytes()),
    )
    .await
    .unwrap();

  let login =
    login_user_with_tenant_for_test(&state, user.user.clone(), Some(tenant_id), &user.password)
      .await
      .unwrap();

  {
    let user = User::from_auth_token(&state, &login.auth_token).unwrap();
    assert_eq!(tenant_id, user.tenant.as_ref().unwrap().id);
    assert_eq!(template_name, user.tenant.as_ref().unwrap().template);
  }

  return (tenant_id, TestUserAndLogin { user, login });
}

#[allow(irrefutable_let_patterns)]
#[cfg(not(feature = "pg-test"))]
#[tokio::test]
async fn multi_tenant_record_api_create() {
  const API_NAME: &str = "simple_api";
  const TEMPLATE_NAME: &str = "test_template";

  let config = {
    let mut config = test_config();
    config
      .tenant_templates
      .push(crate::config::proto::TenantTemplateConfig {
        name: Some(TEMPLATE_NAME.to_string()),
      });
    config
  };

  let state = test_state(Some(TestStateOptions {
    config: Some(config),
    ..Default::default()
  }))
  .await
  .unwrap();

  let (
    _tenant_x,
    TestUserAndLogin {
      user: user_x,
      login: user_x_tokens,
    },
  ) = add_new_tenant_with_one_member(&state, "user_x@test.org", TEMPLATE_NAME, "tenant_x").await;

  let (
    _tenant_y,
    TestUserAndLogin {
      user: _user_y,
      login: user_y_tokens,
    },
  ) = add_new_tenant_with_one_member(&state, "user_y@test.org", TEMPLATE_NAME, "tenant_y").await;

  let template_migrations = state
    .data_dir()
    .root()
    .join("templates")
    .join(TEMPLATE_NAME);
  std::fs::create_dir_all(&template_migrations).unwrap();

  let conn = state.conn();
  std::fs::write(
    template_migrations.join("V0__simple.sql"),
    format!(
      "\
        CREATE TABLE simple ( \
         owner   {uuid} PRIMARY KEY CHECK(is_uuid(owner)), \
         value   INTEGER \
         ) {strict}; \
      ",
      strict = strict(conn),
      uuid = uuid_column(conn),
    ),
  )
  .unwrap();

  // QUESTION: Rebuild is currently not needed since we don't read templates. Is this something we
  // should do?
  state.rebuild_connection_metadata().await.unwrap();

  add_record_api_config(
    &state,
    RecordApiConfig {
      name: Some(API_NAME.to_string()),
      table_name: Some(format!("{TEMPLATE_NAME}.simple")),
      tenant_template: Some(TEMPLATE_NAME.to_string()),
      conflict_resolution: Some(ConflictResolutionStrategy::Replace as i32),
      acl_authenticated: [PermissionFlag::Create as i32, PermissionFlag::Read as i32].into(),
      create_access_rule: Some("_USER_.id = _REQ_.owner AND _USER_.tenant IS NOT NULL".to_string()),
      read_access_rule: Some("_USER_.tenant IS NOT NULL".to_string()),
      enable_subscriptions: Some(true),
      ..Default::default()
    },
  )
  .await
  .unwrap();

  let user_x_state = User::from_auth_token(&state, &user_x_tokens.auth_token).unwrap();

  let api = state.lookup_record_api(API_NAME).unwrap();
  let mut stream = subscribe_to_records(
    state.clone(),
    api,
    "*",
    Some(user_x_state.clone()),
    /* filter= */ None,
  )
  .await;

  let manager = state.subscription_manager();
  assert_eq!(1, manager.num_table_subscriptions());

  // First event is "connection established".
  assert!(matches!(
    timeout(Duration::from_millis(500), stream.next())
      .await
      .unwrap()
      .unwrap()
      .event,
    TestJsonEventPayload::Ping,
  ));

  let value = json!({
    "owner": crate::util::uuid_to_b64(&user_x.id),
    "value": 0,
  });

  let _ = create_record_handler(
    State(state.clone()),
    Path(API_NAME.to_string()),
    Query(CreateRecordQuery::default()),
    Some(user_x_state.clone()),
    Either::Json(json_row_from_value(value.clone()).unwrap().into()),
  )
  .await
  .unwrap();

  // FIXME: We never receive the insert because the create_record_handler will acquire a new
  // connection independent from the one we subscribed to.
  match timeout(Duration::from_millis(1000), stream.next())
    .await
    .unwrap()
    .unwrap()
    .event
  {
    TestJsonEventPayload::Insert(obj) => {
      assert_eq!(value, serde_json::Value::Object(obj));
    }
    x => {
      panic!("Expected update, got: {x:?}");
    }
  }

  let ListOrGeoJSONResponse::List(list) = list_records_handler(
    State(state.clone()),
    Path(API_NAME.to_string()),
    Query(ListRecordsQuery::default()),
    RawQuery(Some("count=TRUE".to_string())),
    Some(user_x_state.clone()),
  )
  .await
  .unwrap()
  .0
  else {
    panic!("not a list");
  };

  assert_eq!(Some(1), list.total_count);

  // Make sure a user off a different tenant is isolated.
  let ListOrGeoJSONResponse::List(list) = list_records_handler(
    State(state.clone()),
    Path(API_NAME.to_string()),
    Query(ListRecordsQuery::default()),
    RawQuery(Some("count=TRUE".to_string())),
    Some(User::from_auth_token(&state, &user_y_tokens.auth_token).unwrap()),
  )
  .await
  .unwrap()
  .0
  else {
    panic!("not a list");
  };

  assert_eq!(Some(0), list.total_count);

  // Make sure we fail if user is logged in w/o a tenant.
  let user_x_wo_tenant = login_user_with_tenant_for_test(
    &state,
    user_x.user.clone(),
    /* tenant_id =*/ None,
    &user_x.password,
  )
  .await
  .unwrap();

  assert_matches!(
    list_records_handler(
      State(state.clone()),
      Path(API_NAME.to_string()),
      Query(ListRecordsQuery::default()),
      RawQuery(Some("count=TRUE".to_string())),
      Some(User::from_auth_token(&state, &user_x_wo_tenant.auth_token).unwrap()),
    )
    .await
    .err(),
    Some(RecordError::Forbidden)
  );
}

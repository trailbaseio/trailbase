use askama::Template;
use axum::{
  Json,
  extract::{Path, Query, RawQuery, State},
};
use base64::prelude::*;
use compact_str::{CompactString, ToCompactString};
use itertools::Itertools;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::convert::TryInto;
use std::sync::LazyLock;
use trailbase_qs::OrderPrecedent;
use trailbase_schema::db::QualifiedNameEscaped;
use trailbase_schema::json::{
  FileMetadataSanitizer, JsonError, record_to_json_expand, record_to_json_expand_ref,
};
use trailbase_sqlite::{ConnectionType, Value};

use crate::aes::{KeyType, decrypt, encrypt, generate_random_key};
use crate::app_state::AppState;
use crate::auth::user::User;
use crate::listing::{WhereClause, build_filter_where_clause, limit_or_default};
use crate::records::expand::{ExpandedTable, build_expand_tables_params};
use crate::records::file_token::build_file_metadata_sanitizer;
use crate::records::{Permission, RecordError};
use crate::util::row_id_column;

/// JSON response containing the listed records.
#[derive(Debug, Serialize)]
pub struct ListResponse {
  /// Encrypted cursor for pagination - Round-trip to get the next page.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub cursor: Option<String>,
  /// The total number of records matching the query.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub total_count: Option<usize>,
  /// Actual record data for records matching the query.
  pub records: Vec<Box<serde_json::value::RawValue>>,
}

#[derive(Debug)]
pub enum ListOrGeoJSONResponse {
  List(ListResponse),
  #[cfg(any(feature = "geos", feature = "geos-static"))]
  GeoJSON(geos::geojson::FeatureCollection),
}

// Transparent serializer. We could probably have an Either instead.
impl Serialize for ListOrGeoJSONResponse {
  fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
  where
    S: serde::Serializer,
  {
    return match self {
      Self::List(v) => v.serialize(serializer),
      #[cfg(any(feature = "geos", feature = "geos-static"))]
      Self::GeoJSON(v) => v.serialize(serializer),
    };
  }
}

/// Query parameters supported by list API, e.g. `?geojson=true`.
#[derive(Debug, Default, Deserialize)]
pub struct ListRecordsQuery {
  /// If true, return GeoJSON FeatureCollection.
  ///
  /// Default: false.
  #[allow(unused)]
  pub geojson: Option<String>,
  /// If true, return cursor if possible. Not all collections and PKs are cursorable.
  /// This may be useful for GeoJSON implementations that do not support `foreign_members`
  /// (https://tools.ietf.org/html/rfc7946#section-6).
  ///
  /// Default: false.
  pub skip_cursor: Option<bool>,
}

/// Lists records matching the given filters
#[utoipa::path(
  get,
  path = "/{name}",
  tag = "records",
  responses(
    (status = 200, description = "Matching records.")
  )
)]
pub async fn list_records_handler(
  State(state): State<AppState>,
  Path(api_name): Path<String>,
  Query(query): Query<ListRecordsQuery>,
  RawQuery(raw_url_query): RawQuery,
  user: Option<User>,
) -> Result<Json<ListOrGeoJSONResponse>, RecordError> {
  let Some(api) = state.lookup_record_api(&api_name) else {
    return Err(RecordError::ApiNotFound);
  };

  // NOTE: We only check table-level access here. The per-record filtering is part of the query to
  // hide inaccessible records..
  api.check_table_level_access(Permission::Read, user.as_ref())?;

  let conn = api
    .conn(user.as_ref().and_then(|u| u.tenant.as_ref()))
    .await?;
  let table_name = api.table_name();
  let pk_meta = api.record_pk_column();
  let pk_column = &pk_meta.column;
  let pk_index = pk_meta.index;
  let is_table = api.is_table();
  let has_file_column = api.has_file_columns();

  #[cfg(any(feature = "geos", feature = "geos-static"))]
  let geojson_geometry_column = if let Some(column) = query.geojson {
    let meta = api.column_metadata_by_name(&column).ok_or_else(|| {
      return RecordError::BadRequest("Invalid geometry column");
    })?;
    if !meta.is_geometry {
      return Err(RecordError::BadRequest("Invalid geometry column"));
    }

    Some(meta)
  } else {
    None
  };

  let trailbase_qs::Query {
    limit,
    cursor,
    count,
    expand: query_expand,
    order,
    filter: filter_params,
    offset,
  } = raw_url_query
    .as_ref()
    .map_or_else(
      || Ok(Default::default()),
      |query| trailbase_qs::Query::parse(query),
    )
    .map_err(|_err| {
      return RecordError::BadRequest("Invalid query");
    })?;

  if let Some(ref order) = order {
    for (col, _) in &order.columns {
      if col.starts_with('_') {
        return Err(RecordError::BadRequest("Invalid order column"));
      }

      // Make sure column exists and is not excluded.
      let Some(meta) = api.column_metadata_by_name(col) else {
        return Err(RecordError::BadRequest("Invalid order column"));
      };

      // Should we allow ordering by JSON?
      if meta.json.is_some() {
        return Err(RecordError::BadRequest("Invalid order column"));
      }
    }
  }

  // Where clause contains column filters and cursor depending on what's present. This will drop any
  // filters for columns unknown, thus preventing any SQL template injection.
  let WhereClause {
    clause: filter_clause,
    mut params,
  } = build_filter_where_clause("_ROW_", api.columns(), filter_params)
    .map_err(|_err| RecordError::BadRequest("Invalid filter params"))?;

  let limit: usize =
    limit_or_default(limit, api.listing_hard_limit()).map_err(RecordError::BadRequest)?;

  // User properties
  params.extend_from_slice(&[
    (
      Cow::Borrowed(":__limit"),
      // NOTE: We want to query at least one record, otherwise limit=0 isn't very meaningful. It
      // may be used to query the total count.
      Value::Integer(limit.max(1) as i64),
    ),
    (
      Cow::Borrowed(":__user_id"),
      user
        .as_ref()
        .map_or(Value::Null, |u| Value::Blob(u.id.into())),
    ),
    (
      Cow::Borrowed(":__tenant_id"),
      user
        .as_ref()
        .and_then(|u| u.tenant.as_ref().map(|t| Value::Blob(t.id.into())))
        .unwrap_or(Value::Null),
    ),
  ]);

  if let Some(offset) = offset {
    params.push((
      Cow::Borrowed(":__offset"),
      Value::Integer(
        offset
          .try_into()
          .map_err(|_| RecordError::BadRequest("Invalid offset"))?,
      ),
    ));
  }

  // NOTE: We lost the ability to cursor VIEWs when we moved to `_rowid_`. They currently only
  // support OFFSET. We could restore functionality where a cursor-able PK is included.
  // NOTE: We cannot use cursors if there's a custom order/sorting defined.
  // NOTE: Multiple order criteria only matter for non-unique columns, i.e. ordering on PK
  // and then on another column makes no difference.
  let supports_cursor = is_table
    && order
      .as_ref()
      .is_none_or(|o| o.columns.is_empty() || (pk_column.name == o.columns[0].0));
  let cursor_clause = if let Some(encrypted_cursor) = cursor {
    if !supports_cursor {
      return Err(RecordError::BadRequest(
        "Only TABLEs with PK primary order support cursors. Use offset instead.",
      ));
    }

    params.push((
      Cow::Borrowed(":cursor"),
      Value::Integer(decrypt_cursor(
        &EPHEMERAL_CURSOR_KEY,
        &api_name,
        &encrypted_cursor,
      )?),
    ));

    // We already check above that primary order criteria must be none or PK.
    match order.as_ref() {
      Some(ord)
        if ord
          .columns
          .first()
          .is_some_and(|(_c, o)| *o == OrderPrecedent::Ascending) =>
      {
        Some(format!("_ROW_.{}> :cursor", row_id_column(conn.connection_type())).to_string())
      }
      // Descending:
      _ => Some(format!("_ROW_.{} < :cursor", row_id_column(conn.connection_type())).to_string()),
    }
  } else {
    None
  };

  let order_clause = order.as_ref().map_or_else(
    || fmt_order(&pk_column.name, OrderPrecedent::Descending),
    |o| {
      o.columns
        .iter()
        .map(|(col, ord)| fmt_order(col, ord.clone()))
        .join(",")
    },
  );

  let config_expand = api.expand();
  let expanded_tables = query_expand
    .map(|expand| {
      let metadata = api.connection_metadata();

      // This will drop any unknown expanded columns, thus also prevent any SQL template injection.
      for col_name in &expand.columns {
        if !config_expand.iter().any(|c| *c == col_name) {
          return Err(RecordError::BadRequest("Invalid expansion"));
        }
      }

      return build_expand_tables_params(&api, metadata, &expand.columns);
    })
    .transpose()?;

  // NOTE: The template relies on load-bearing underscores for "_rowid_" and "_total_count_" to
  // have them be stripped later on by `rows_to_json`.
  let list_query = match conn.connection_type() {
    ConnectionType::Pg => ListRecordQueryTemplatePg {
      table_name,
      column_metadata: api.columns(),
      // NOTE: We're using the read access rule to filter accessible rows as opposed to blocking
      // access early as we do for READs.
      read_access_clause: api.read_access_rule().unwrap_or("TRUE"),
      filter_clause: &filter_clause,
      cursor_clause: cursor_clause.as_deref(),
      order_clause: &order_clause,
      expanded_tables: expanded_tables.as_deref().unwrap_or_default(),
      count: count.unwrap_or(false),
      offset: offset.is_some(),
      is_table,
    }
    .render(),
    ConnectionType::Sqlite => ListRecordQueryTemplateSqlite {
      table_name,
      column_metadata: api.columns(),
      // NOTE: We're using the read access rule to filter accessible rows as opposed to blocking
      // access early as we do for READs.
      read_access_clause: api.read_access_rule().unwrap_or("TRUE"),
      filter_clause: &filter_clause,
      cursor_clause: cursor_clause.as_deref(),
      order_clause: &order_clause,
      expanded_tables: expanded_tables.as_deref().unwrap_or_default(),
      count: count.unwrap_or(false),
      offset: offset.is_some(),
      is_table,
    }
    .render(),
  }
  .map_err(|err| RecordError::Internal(err.into()))?;

  // Execute the query.
  let mut rows = conn.read_query_rows(list_query, params).await?;

  let Some(last_row) = rows.last() else {
    // Query result is empty:
    return Ok(Json(ListOrGeoJSONResponse::List(ListResponse {
      cursor: None,
      total_count: Some(0),
      records: vec![],
    })));
  };

  let total_count = if count == Some(true) {
    // Total count is in the final column for VIEWS and the penultimate for TABLES.
    let count_index = last_row.len() - if is_table { 2 } else { 1 };
    debug_assert_eq!(
      rows
        .column(count_index)
        .map(|c| c.name.as_str())
        .unwrap_or_default(),
      "_total_count_"
    );

    let value = &last_row[count_index];
    let Value::Integer(count) = value else {
      return Err(RecordError::Internal(
        format!("expected count, got {value:?}").into(),
      ));
    };

    Some(*count as usize)
  } else {
    None
  };

  // For ?limit=0 we still query one record to get the total count.
  if limit == 0 {
    return Ok(Json(ListOrGeoJSONResponse::List(ListResponse {
      cursor: None,
      total_count,
      records: vec![],
    })));
  }

  let cursor: Option<String> = if !query.skip_cursor.unwrap_or(false) && supports_cursor {
    // The SQL query template returns thw row id as the last column.
    let value = &last_row[last_row.len() - 1];
    let Value::Integer(rowid) = value else {
      return Err(RecordError::Internal(
        format!("expected integer cursor, got {value:?}").into(),
      ));
    };
    Some(encrypt_cursor(&EPHEMERAL_CURSOR_KEY, &api_name, *rowid)?)
  } else {
    None
  };

  let records = if let Some(expanded_tables) = expanded_tables
    && !expanded_tables.is_empty()
  {
    rows
      .iter_mut()
      .map(|row| {
        let mut curr = row.split_off(api.columns().len());

        let mut expand: Vec<(CompactString, _)> = Vec::with_capacity(expanded_tables.len());
        for expanded in &expanded_tables {
          let next = curr.split_off(expanded.num_columns);

          // We don't support file tokens on expanded foreign `FileUpload(s)` columns.
          let foreign_value = record_to_json_expand(
            &expanded.metadata.column_metadata,
            &[],
            &curr,
            None,
            /* file_metadata_sanitizer= */ None,
          )
          .map_err(|err| RecordError::Internal(err.into()))?;

          expand.push((
            expanded.local_column_name.to_compact_string(),
            foreign_value,
          ));

          curr = next;
        }

        let file_metadata_sanitizer =
          if has_file_column && let Ok(record_id) = row.get_value(pk_index) {
            Some(build_file_metadata_sanitizer(
              state.file_token_key(),
              api.table_name(),
              record_id,
            ))
          } else {
            None
          };

        return record_to_json_expand_ref(
          api.columns(),
          config_expand,
          row,
          Some(expand),
          file_metadata_sanitizer
            .as_ref()
            .map(|sanitizer| sanitizer as &FileMetadataSanitizer),
        )
        .map_err(|err| RecordError::Internal(err.into()));
      })
      .collect::<Result<Vec<_>, RecordError>>()?
  } else {
    rows
      .iter()
      .map(|row| {
        let file_metadata_sanitizer =
          if has_file_column && let Ok(record_id) = row.get_value(pk_index) {
            Some(build_file_metadata_sanitizer(
              state.file_token_key(),
              api.table_name(),
              record_id,
            ))
          } else {
            None
          };

        record_to_json_expand_ref(
          api.columns(),
          config_expand,
          row,
          None,
          file_metadata_sanitizer
            .as_ref()
            .map(|sanitizer| sanitizer as &FileMetadataSanitizer),
        )
      })
      .collect::<Result<Vec<_>, JsonError>>()
      .map_err(|err| RecordError::Internal(err.into()))?
  };

  #[cfg(any(feature = "geos", feature = "geos-static"))]
  if let Some(meta) = geojson_geometry_column {
    return Ok(Json(ListOrGeoJSONResponse::GeoJSON(
      trailbase_schema::json::build_feature_collection(
        meta,
        &pk_column.name,
        cursor,
        total_count,
        records,
      )
      .map_err(|err| RecordError::Internal(err.into()))?,
    )));
  }

  return Ok(Json(ListOrGeoJSONResponse::List(ListResponse {
    cursor,
    total_count,
    records: records
      .into_iter()
      .map(|obj| {
        return serde_json::value::to_raw_value(&trailbase_schema::json::Value::Object(obj));
      })
      .collect::<Result<Vec<_>, _>>()
      .map_err(|err| RecordError::Internal(err.into()))?,
  })));
}

#[inline]
fn fmt_order(col: &str, order: OrderPrecedent) -> String {
  return format!(
    r#"_ROW_."{col}" {}"#,
    match order {
      OrderPrecedent::Descending => "DESC",
      OrderPrecedent::Ascending => "ASC",
    }
  );
}

/// Encrypts the cookie's value with authenticated encryption providing
/// confidentiality, integrity, and authenticity.
fn encrypt_cursor(key: &KeyType, api_name: &str, cursor: i64) -> Result<String, RecordError> {
  let input = cursor.to_string();

  let encrypted = encrypt(key, api_name.as_bytes(), input.as_bytes())
    .map_err(|_| RecordError::Internal("Failed to encode cursor".into()))?;

  return Ok(BASE64_URL_SAFE.encode(&encrypted));
}

fn decrypt_cursor(key: &KeyType, api_name: &str, encoded: &str) -> Result<i64, RecordError> {
  let cipher_text = BASE64_URL_SAFE
    .decode(encoded)
    .map_err(|_| RecordError::BadRequest("Bad cursor: b64"))?;

  let value = decrypt(key, api_name.as_bytes(), &cipher_text)
    .map_err(|_| RecordError::BadRequest("Bad cursor"))?;

  // For record ids we use the row_id, i.e. we expect this ot be an i64.
  return String::from_utf8_lossy(&value)
    .parse()
    .map_err(|_| RecordError::BadRequest("Bad cursor"));
}

#[derive(Template)]
#[template(escape = "none", path = "list_record_query.sql")]
struct ListRecordQueryTemplateSqlite<'a> {
  table_name: &'a QualifiedNameEscaped,
  column_metadata: &'a [trailbase_schema::db::metadata::ColumnMetadata],
  read_access_clause: &'a str,
  filter_clause: &'a str,
  cursor_clause: Option<&'a str>,
  order_clause: &'a str,
  expanded_tables: &'a [ExpandedTable<'a>],
  count: bool,
  offset: bool,
  is_table: bool,
}

#[derive(Template)]
#[template(escape = "none", path = "list_record_query_pg.sql")]
struct ListRecordQueryTemplatePg<'a> {
  table_name: &'a QualifiedNameEscaped,
  column_metadata: &'a [trailbase_schema::db::metadata::ColumnMetadata],
  read_access_clause: &'a str,
  filter_clause: &'a str,
  cursor_clause: Option<&'a str>,
  order_clause: &'a str,
  expanded_tables: &'a [ExpandedTable<'a>],
  count: bool,
  offset: bool,
  is_table: bool,
}

// Ephemeral key for encrypting cursors, i.e. cursors cannot be re-used across TB restarts.
static EPHEMERAL_CURSOR_KEY: LazyLock<KeyType> = LazyLock::new(generate_random_key);

#[cfg(test)]
mod tests {
  #![allow(irrefutable_let_patterns)]

  use serde::Deserialize;
  use std::assert_matches;
  use trailbase_schema::db::metadata::ColumnMetadata;
  use trailbase_schema::db::parse_sql::{Bump, parse_into_statement};
  use trailbase_schema::db::sqlite::{Column, QualifiedName};
  use trailbase_schema::json_schema::{FileUploadData, FileUploadRequest, FileUploadResponse};
  use trailbase_sqlite::Value;

  use super::*;
  use crate::app_state::*;
  use crate::auth::user::User;
  use crate::config::proto::{self, PermissionFlag};
  use crate::connection::ConnectionEntry;
  use crate::extract::Either;
  use crate::records::RecordError;
  use crate::records::create_record::{CreateRecordQuery, create_record_handler};
  use crate::records::test_utils::*;
  use crate::util::{id_to_b64, urlencode};

  fn sanitize_template(template: &str) {
    let allocator = Bump::new();
    assert!(
      parse_into_statement(&allocator, template).is_ok(),
      "{template}"
    );
    assert!(!template.contains("\n\n"), "{template}");
  }

  fn index_column_metadata() -> ColumnMetadata {
    return ColumnMetadata {
      index: 0,
      column: Column {
        name: "index".to_string(),
        type_name: "integer".to_string(),
        data_type: trailbase_schema::db::sqlite::ColumnDataType::Integer,
        affinity_type: trailbase_schema::db::sqlite::ColumnAffinityType::Integer,
        options: vec![],
      },
      json: None,
      is_file: false,
      is_geometry: false,
      is_fk: false,
    };
  }

  fn a_column_metadata() -> ColumnMetadata {
    return ColumnMetadata {
      index: 0,
      column: Column {
        name: "a".to_string(),
        type_name: "text".to_string(),
        data_type: trailbase_schema::db::sqlite::ColumnDataType::Text,
        affinity_type: trailbase_schema::db::sqlite::ColumnAffinityType::Text,
        options: vec![],
      },
      json: None,
      is_file: false,
      is_geometry: false,
      is_fk: false,
    };
  }

  #[test]
  fn test_list_records_template() {
    sanitize_template(
      &ListRecordQueryTemplateSqlite {
        table_name: &QualifiedName::parse("table").unwrap().into(),
        column_metadata: &vec![a_column_metadata(), index_column_metadata()],
        read_access_clause: "TRUE",
        filter_clause: "TRUE",
        cursor_clause: Some("TRUE"),
        order_clause: "NULL",
        expanded_tables: &[],
        count: false,
        offset: false,
        is_table: true,
      }
      .render()
      .unwrap(),
    );

    sanitize_template(
      &ListRecordQueryTemplateSqlite {
        table_name: &QualifiedName {
          name: "table".to_string(),
          database_schema: Some("db".to_string()),
        }
        .into(),
        column_metadata: &vec![a_column_metadata(), index_column_metadata()],
        read_access_clause: "_USER_.id IS NOT NULL",
        filter_clause: "a = 'value'",
        cursor_clause: None,
        order_clause: "'index' ASC",
        expanded_tables: &[],
        count: true,
        offset: true,
        is_table: false,
      }
      .render()
      .unwrap(),
    );
  }

  #[test]
  fn test_cursor_encryption() {
    let api_name = "test_api";

    let key = generate_random_key();

    let value: i64 = 3298473294;
    let encrypted = encrypt_cursor(&key, api_name, value).unwrap();
    let decrypted = decrypt_cursor(&key, api_name, &encrypted).unwrap();

    assert_eq!(value, decrypted);
  }

  #[tokio::test]
  async fn test_list_records_template_with_expansions() {
    let state = test_state(None).await.unwrap();
    let conn = state.conn();

    conn
      .execute_batch(format!(
        r#"
          CREATE TABLE "other" ("index" {serial} PRIMARY KEY) {strict};

          CREATE TABLE "table" (
              tid     {serial} PRIMARY KEY,
              "drop"  TEXT,
              "index" INTEGER REFERENCES "other"("index")
            ) {strict};
        "#,
        strict = strict(&conn),
        serial = serial_column(&conn),
      ))
      .await
      .unwrap();

    state.rebuild_connection_metadata().await.unwrap();

    // NOTE: needs to happen after rebuild metadata above.
    let ConnectionEntry {
      connection: conn,
      metadata: connection_metadata,
    } = state.connection_manager().main_entry();

    add_record_api_config(
      &state,
      proto::RecordApiConfig {
        name: Some("api".to_string()),
        table_name: Some("table".to_string()),
        acl_world: [PermissionFlag::Read as i32].into(),
        ..Default::default()
      },
    )
    .await
    .unwrap();

    let api = state.lookup_record_api("api").unwrap();

    let expanded_tables =
      build_expand_tables_params(&api, &connection_metadata, &["index"]).unwrap();

    assert_eq!(expanded_tables.len(), 1);
    assert_eq!(expanded_tables[0].local_column_name, "index");
    assert_eq!(expanded_tables[0].foreign_table_name, "other");
    assert_eq!(expanded_tables[0].foreign_column_name, "index");

    let query = match conn.connection_type() {
      ConnectionType::Sqlite => ListRecordQueryTemplateSqlite {
        table_name: &QualifiedName {
          name: "table".to_string(),
          database_schema: Some("main".to_string()),
        }
        .into(),
        column_metadata: api.columns(),
        read_access_clause: "_USER_.id != X'F000'",
        filter_clause: "TRUE",
        cursor_clause: None,
        order_clause: "tid",
        expanded_tables: &expanded_tables,
        count: true,
        offset: false,
        is_table: true,
      }
      .render()
      .unwrap(),
      ConnectionType::Pg => ListRecordQueryTemplatePg {
        table_name: &QualifiedName {
          name: "table".to_string(),
          database_schema: None,
        }
        .into(),
        column_metadata: api.columns(),
        read_access_clause: "_USER_.id != uuid_v7()",
        filter_clause: "TRUE",
        cursor_clause: None,
        order_clause: "tid",
        expanded_tables: &expanded_tables,
        count: true,
        offset: false,
        is_table: true,
      }
      .render()
      .unwrap(),
    };

    sanitize_template(&query);

    let params = vec![
      (Cow::Borrowed(":__limit"), Value::Integer(100)),
      (
        Cow::Borrowed(":__user_id"),
        Value::Blob(uuid::Uuid::now_v7().into()),
      ),
      (Cow::Borrowed(":__tenant_id"), Value::Null),
    ];

    let result = conn.read_query_rows(query.clone(), params.clone()).await;
    if let Err(err) = result {
      panic!("ERROR (\n\t{query},\n\t{params:?}\n): {err:?}");
    }
  }

  fn is_auth_err(error: &RecordError) -> bool {
    return match error {
      RecordError::Forbidden => true,
      _ => false,
    };
  }

  #[tokio::test]
  async fn test_record_api_list_simple() {
    #[derive(Debug, PartialEq, Deserialize)]
    struct Entry {
      id: i64,
      index: String,
      nullable: Option<i64>,
    }

    let state = test_state(None).await.unwrap();
    let conn = state.conn();

    conn
      .execute_batch(format!(
        r#"
          CREATE TABLE "table" (
            id         INTEGER PRIMARY KEY,
            "index"    TEXT NOT NULL DEFAULT '',
            nullable   INTEGER
          ) {strict};

          INSERT INTO "table" (id, "index", nullable) VALUES (1, '1', 1), (2, '2', NULL), (3, '3', NULL);
        "#,
        strict = strict(conn),
      ))
      .await
      .unwrap();

    state.rebuild_connection_metadata().await.unwrap();

    add_record_api_config(
      &state,
      proto::RecordApiConfig {
        name: Some("api".to_string()),
        table_name: Some("table".to_string()),
        acl_world: [PermissionFlag::Read as i32].into(),
        ..Default::default()
      },
    )
    .await
    .unwrap();

    let Json(ListOrGeoJSONResponse::List(response)) = list_records_handler(
      State(state.clone()),
      Path("api".to_string()),
      Query(ListRecordsQuery::default()),
      RawQuery(None),
      None,
    )
    .await
    .unwrap() else {
      panic!("not a list");
    };

    assert_eq!(3, response.records.len());

    fn to_entry(raw: &serde_json::value::RawValue) -> Entry {
      return serde_json::from_str(raw.get()).unwrap();
    }

    let first = to_entry(&response.records[0]);

    let Json(ListOrGeoJSONResponse::List(response)) = list_records_handler(
      State(state.clone()),
      Path("api".to_string()),
      Query(ListRecordsQuery::default()),
      RawQuery(Some(format!("filter[id]={}", first.id))),
      None,
    )
    .await
    .unwrap() else {
      panic!("not a list");
    };

    assert_eq!(1, response.records.len());
    assert_eq!(first, to_entry(&response.records[0]));

    let Json(ListOrGeoJSONResponse::List(null_response)) = list_records_handler(
      State(state.clone()),
      Path("api".to_string()),
      Query(ListRecordsQuery::default()),
      RawQuery(Some("filter[nullable][$is]=NULL".to_string())),
      None,
    )
    .await
    .unwrap() else {
      panic!("not a list");
    };

    assert_eq!(2, null_response.records.len());

    let Json(ListOrGeoJSONResponse::List(not_null_response)) = list_records_handler(
      State(state.clone()),
      Path("api".to_string()),
      Query(ListRecordsQuery::default()),
      RawQuery(Some("filter[nullable][$is]=!NULL".to_string())),
      None,
    )
    .await
    .unwrap() else {
      panic!("not a list");
    };
    assert_eq!(1, not_null_response.records.len());
  }

  #[tokio::test]
  async fn test_record_api_list_messages_api() {
    let state = test_state(None).await.unwrap();
    let conn = state.conn();

    create_chat_message_app_tables(&state).await.unwrap();
    let room0 = add_room(conn, "room0").await.unwrap();
    let room1 = add_room(conn, "room1").await.unwrap();

    add_record_api_config(
      &state,
      proto::RecordApiConfig {
        name: Some("messages_api".to_string()),
        table_name: Some("message".to_string()),
        acl_authenticated: [PermissionFlag::Create as i32, PermissionFlag::Read as i32].into(),
        read_access_rule: Some(
          "\
            _ROW_._owner = _USER_.id OR \
            EXISTS( \
              SELECT 1 FROM room_members WHERE room = _ROW_.room AND \"user\" = _USER_.id \
            ) \
          "
          .to_string(),
        ),
        ..Default::default()
      },
    )
    .await
    .unwrap();

    {
      // Unauthenticated users cannot list
      let response = list_message_api_records(&state, None, None).await;
      assert!(
        is_auth_err(response.as_ref().err().unwrap()),
        "{response:?}"
      );
    }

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

    add_user_to_room(conn, user_x.id, room0).await.unwrap();
    send_message(conn, user_x.id, room0, "user_x to room0")
      .await
      .unwrap();

    let TestUserAndLogin {
      user: user_y,
      login: user_y_tokens,
    } = create_and_login_user_for_test(
      &state,
      UserIdentifier::Email("user_y@foo.baz".to_string()),
      "Secret!1!!",
    )
    .await
    .unwrap();

    add_user_to_room(conn, user_y.id, room0).await.unwrap();
    send_message(conn, user_y.id, room0, "user_y to room0")
      .await
      .unwrap();

    add_user_to_room(conn, user_y.id, room1).await.unwrap();
    send_message(conn, user_y.id, room1, "user_y to room1")
      .await
      .unwrap();

    {
      // User X can list the messages they have access to, i.e. room0.
      let resp = list_message_api_records(&state, Some(&user_x_tokens.auth_token), None)
        .await
        .unwrap();

      assert_eq!(resp.records.len(), 2);

      let messages: Vec<Message> = resp.records.iter().map(to_message_raw).collect();

      assert_eq!(
        &["user_y to room0", "user_x to room0"],
        messages
          .iter()
          .map(|m| m.data.as_str())
          .collect::<Vec<_>>()
          .as_slice(),
      );

      let first = &messages[0];
      let resp_by_id = list_message_api_records(
        &state,
        Some(&user_x_tokens.auth_token),
        Some(format!("filter[mid]={}", first.mid)),
      )
      .await
      .unwrap();

      assert_eq!(resp_by_id.records.len(), 1, "mid: {}", first.mid);
      assert_eq!(*first, to_message_raw(&resp_by_id.records[0]));
    }

    {
      // Test total count.
      //
      // User X can list the messages they have access to, i.e. room0.
      let resp = list_message_api_records(
        &state,
        Some(&user_x_tokens.auth_token),
        Some("count=TRUE".to_string()),
      )
      .await
      .unwrap();

      assert_eq!(resp.records.len(), 2);
      assert_eq!(resp.total_count, Some(2));

      let messages: Vec<Message> = resp.records.iter().map(to_message_raw).collect();

      assert_eq!(
        &["user_y to room0", "user_x to room0"],
        messages
          .iter()
          .map(|m| m.data.as_str())
          .collect::<Vec<_>>()
          .as_slice(),
      );

      // Edge case for limit=0. It's a convenient way to just get the total count of records.
      let resp = list_message_api_records(
        &state,
        Some(&user_x_tokens.auth_token),
        Some("count=TRUE&limit=0".to_string()),
      )
      .await
      .unwrap();

      assert_eq!(resp.records.len(), 0);
      assert_eq!(resp.total_count, Some(2));

      // Let's paginate
      let resp0 = list_message_api_records(
        &state,
        Some(&user_x_tokens.auth_token),
        Some("count=1&limit=1".to_string()),
      )
      .await
      .unwrap();

      assert_eq!(resp0.records.len(), 1);
      assert_eq!("user_y to room0", to_message_raw(&resp0.records[0]).data);
      assert_eq!(resp0.total_count, Some(2));

      let cursor = resp0.cursor.unwrap();
      let resp1 = list_message_api_records(
        &state,
        Some(&user_x_tokens.auth_token),
        Some(format!("count=1&limit=1&cursor={cursor}")),
      )
      .await
      .unwrap();

      assert_eq!(resp1.records.len(), 1);
      assert_eq!("user_x to room0", to_message_raw(&resp1.records[0]).data);
      assert_eq!(resp1.total_count, Some(2));
      let cursor = resp1.cursor.unwrap();

      let resp2 = list_message_api_records(
        &state,
        Some(&user_x_tokens.auth_token),
        Some(format!("count=1&limit=1&cursor={cursor}")),
      )
      .await
      .unwrap();

      assert_eq!(resp2.records.len(), 0);
      assert!(resp2.cursor.is_none());
    }

    {
      // User Y can list the messages they have access to, i.e. room0 & room1.
      let arr = list_message_api_records(
        &state,
        Some(&user_y_tokens.auth_token),
        Some("".to_string()),
      )
      .await
      .unwrap()
      .records;
      assert_eq!(arr.len(), 3);

      let limited_arr = list_message_api_records(
        &state,
        Some(&user_y_tokens.auth_token),
        Some("limit=1".to_string()),
      )
      .await
      .unwrap()
      .records;
      assert_eq!(limited_arr.len(), 1);

      // Composite filter
      let messages: Vec<Message> = arr.iter().map(to_message_raw).collect();
      let first = &messages[0].mid;
      let third = &messages[2].mid;
      let filtered_arr = list_message_api_records(
        &state,
        Some(&user_y_tokens.auth_token),
        Some(format!(
          "filter[$or][0][mid]={first}&filter[$or][1][mid][$eq]={third}"
        )),
      )
      .await
      .unwrap()
      .records;

      assert_eq!(filtered_arr.len(), 2);
      let filtd_messages: Vec<Message> = filtered_arr.iter().map(to_message_raw).collect();
      assert_eq!(first, &filtd_messages[0].mid);
      assert_eq!(third, &filtd_messages[1].mid);
    }

    {
      // Filter by column with name that needs escaping.
      let arr_asc = list_message_api_records(
        &state,
        Some(&user_y_tokens.auth_token),
        Some(format!("table=0")),
      )
      .await
      .unwrap()
      .records;
      assert!(arr_asc.len() > 0);
    }

    {
      // Offset
      let result0 = list_message_api_records(
        &state,
        Some(&user_y_tokens.auth_token),
        Some(format!("offset=0")),
      )
      .await
      .unwrap()
      .records;
      assert_eq!(result0.len(), 3);

      let result1 = list_message_api_records(
        &state,
        Some(&user_y_tokens.auth_token),
        Some(format!("offset=1")),
      )
      .await
      .unwrap()
      .records;
      assert_eq!(result1.len(), 2);
    }

    {
      // Ordering by message id;
      let arr_asc = list_message_api_records(
        &state,
        Some(&user_y_tokens.auth_token),
        Some(format!("order={}", urlencode("+mid"))),
      )
      .await
      .unwrap()
      .records;

      let arr_asc = arr_asc.iter().map(|v| to_object(v)).collect::<Vec<_>>();
      assert_eq!(arr_asc.len(), 3);

      // Ordering by 'table', which needs proper escaping;
      let arr_table_asc = list_message_api_records(
        &state,
        Some(&user_y_tokens.auth_token),
        Some(format!("order={}", urlencode("+table"))),
      )
      .await
      .unwrap()
      .records;
      assert_eq!(arr_table_asc.len(), 3);

      // The following assertion would be flaky in case the UUIDv7 message IDs were minted in the
      // same time slot.
      // assert!(to_message(arr_asc[0].clone()).mid < to_message(arr_asc[1].clone()).mid);

      let arr_desc = list_message_api_records(
        &state,
        Some(&user_y_tokens.auth_token),
        Some("order=-mid".to_string()),
      )
      .await
      .unwrap()
      .records;

      let arr_desc = arr_desc.iter().map(|v| to_object(v)).collect::<Vec<_>>();
      assert_eq!(arr_desc.len(), 3);
      assert_eq!(arr_asc, arr_desc.into_iter().rev().collect::<Vec<_>>());

      // Ordering and cursor work well together.
      let cursor_middle = list_message_api_records(
        &state,
        Some(&user_y_tokens.auth_token),
        // We're basically getting a cursor to the third element.
        Some("order=-mid&limit=2".to_string()),
      )
      .await
      .unwrap()
      .cursor
      .unwrap();

      let cursored_desc = list_message_api_records(
        &state,
        Some(&user_y_tokens.auth_token),
        Some(format!(
          "order={}&cursor={cursor_middle}",
          urlencode("-mid")
        )),
      )
      .await
      .unwrap()
      .records;

      let mut cursored_desc = cursored_desc
        .iter()
        .map(|v| to_object(v))
        .collect::<Vec<_>>();
      assert_eq!(cursored_desc.len(), 1);

      assert_eq!(
        to_message(cursored_desc.swap_remove(0)),
        to_message(arr_asc[0].clone())
      );

      // NOTE: Ascending ordering by PK column is no longer allowed, since PK might no longer
      // strictly monotonically increase like the _rowid_ by which we cursor.
      // let mut cursored_asc = list_message_api_records(
      //   &state,
      //   Some(&user_y_token.auth_token),
      //   Some(format!(
      //     "order={}&cursor={cursor_middle}",
      //     urlencode("+mid")
      //   )),
      // )
      // .await
      // .unwrap()
      // .records;
      //
      // assert_eq!(cursored_asc.len(), 1);
      // assert_eq!(
      //   to_message(cursored_asc.swap_remove(0)),
      //   to_message(arr_asc[2].clone())
      // );

      // Ordering and cursor return an error when PK is not primary order cirteria.
      assert!(
        list_message_api_records(
          &state,
          Some(&user_y_tokens.auth_token),
          Some(format!(
            "order={}&cursor={cursor_middle}",
            urlencode("+room,+mid")
          )),
        )
        .await
        .is_err()
      );
    }

    {
      // Filter by room
      let arr0 = list_message_api_records(
        &state,
        Some(&user_y_tokens.auth_token),
        Some(format!("filter[room]={}", id_to_b64(&room0))),
      )
      .await
      .unwrap()
      .records;

      assert_eq!(arr0.len(), 2, "{arr0:?}");

      let arr1 = list_message_api_records(
        &state,
        Some(&user_y_tokens.auth_token),
        Some(format!("filter[room][$eq]={}", id_to_b64(&room1))),
      )
      .await
      .unwrap()
      .records;
      assert_eq!(arr1.len(), 1);
    }
  }

  #[tokio::test]
  async fn test_filter_rejects_json_columns() {
    let state = test_state(None).await.unwrap();
    let conn = state.conn();

    conn
      .execute_batch(format!(
        r#"
          CREATE TABLE "table" (
            id         INTEGER PRIMARY KEY,
            data       TEXT NOT NULL DEFAULT '',
            file       {json} CHECK(jsonschema('std.FileUpload', file))
          ) {strict};

          INSERT INTO "table" (id, data) VALUES (1, 'a'), (2, 'aa'), (3, 'b');
        "#,
        strict = strict(conn),
        json = json_column(&conn),
      ))
      .await
      .unwrap();

    state.rebuild_connection_metadata().await.unwrap();

    add_record_api_config(
      &state,
      proto::RecordApiConfig {
        name: Some("api".to_string()),
        table_name: Some("table".to_string()),
        acl_world: [PermissionFlag::Read as i32].into(),
        ..Default::default()
      },
    )
    .await
    .unwrap();

    // Make sure setup works in principle.
    let Json(ListOrGeoJSONResponse::List(response)) = list_records_handler(
      State(state.clone()),
      Path("api".to_string()),
      Query(ListRecordsQuery::default()),
      RawQuery(Some("filter[data][$like]=a%".to_string())),
      None,
    )
    .await
    .unwrap() else {
      panic!("not a list");
    };

    assert_eq!(2, response.records.len());

    // Then make sure file filter fails
    assert_matches!(
      list_records_handler(
        State(state.clone()),
        Path("api".to_string()),
        Query(ListRecordsQuery::default()),
        RawQuery(Some("filter[file][$like]=a%".to_string())),
        None,
      )
      .await
      .err(),
      Some(RecordError::BadRequest("Invalid filter params"))
    );
  }

  async fn list_message_api_records(
    state: &AppState,
    auth_token: Option<&str>,
    query: Option<String>,
  ) -> Result<ListResponse, RecordError> {
    let json_response = list_records_handler(
      State(state.clone()),
      Path("messages_api".to_string()),
      Query(ListRecordsQuery::default()),
      RawQuery(query),
      auth_token.and_then(|token| User::from_auth_token(&state, token)),
    )
    .await?;

    let Json(ListOrGeoJSONResponse::List(response)) = json_response else {
      panic!("not a list response: {json_response:?}");
    };

    return Ok(response);
  }

  #[tokio::test]
  async fn test_record_api_list_view_api() {
    let state = test_state(None).await.unwrap();
    let conn = state.conn();

    conn
      .execute_batch(format!(
        r#"
          CREATE TABLE data (
            id       INTEGER PRIMARY KEY,
            data     TEXT NOT NULL,
            flag     INTEGER NOT NULL DEFAULT 0
          ) {strict};

          INSERT INTO data (id, data, flag) VALUES (0, 'msg0', 1), (1, 'msg1', 1), (2, 'msg2', 0);

          CREATE VIEW data_view AS SELECT * FROM data;

          CREATE VIEW data_view_filtered AS SELECT
              d.*,
              CAST(CONCAT('prefix_', d.data) AS TEXT) AS prefixed
            FROM data AS d
            WHERE d.flag > 0;
        "#,
        strict = strict(conn),
      ))
      .await
      .unwrap();

    state.rebuild_connection_metadata().await.unwrap();

    add_record_api_config(
      &state,
      proto::RecordApiConfig {
        name: Some("data_view_api".to_string()),
        table_name: Some("data_view".to_string()),
        acl_world: [PermissionFlag::Read as i32].into(),
        ..Default::default()
      },
    )
    .await
    .unwrap();

    let Json(ListOrGeoJSONResponse::List(resp)) = list_records_handler(
      State(state.clone()),
      Path("data_view_api".to_string()),
      Query(ListRecordsQuery::default()),
      RawQuery(Some("count=TRUE".to_string())),
      None,
    )
    .await
    .unwrap() else {
      panic!("not a list");
    };

    assert_eq!(3, resp.records.len());
    assert_eq!(3, resp.total_count.unwrap());

    add_record_api_config(
      &state,
      proto::RecordApiConfig {
        name: Some("data_view_filtered_api".to_string()),
        table_name: Some("data_view_filtered".to_string()),
        acl_world: [PermissionFlag::Read as i32].into(),
        ..Default::default()
      },
    )
    .await
    .unwrap();

    let Json(ListOrGeoJSONResponse::List(resp_filtered0)) = list_records_handler(
      State(state.clone()),
      Path("data_view_filtered_api".to_string()),
      Query(ListRecordsQuery::default()),
      RawQuery(Some("count=TRUE&offset=0".to_string())),
      None,
    )
    .await
    .unwrap() else {
      panic!("not a list");
    };

    assert_eq!(2, resp_filtered0.records.len());
    assert_eq!(2, resp_filtered0.total_count.unwrap());

    let Json(ListOrGeoJSONResponse::List(resp_filtered1)) = list_records_handler(
      State(state.clone()),
      Path("data_view_filtered_api".to_string()),
      Query(ListRecordsQuery::default()),
      RawQuery(Some("count=TRUE&filter[prefixed]=prefix_msg0".to_string())),
      None,
    )
    .await
    .unwrap() else {
      panic!("not a list");
    };

    assert_eq!(1, resp_filtered1.records.len());
    assert_eq!(1, resp_filtered1.total_count.unwrap());
  }

  #[tokio::test]
  async fn test_list_table_with_file_columns() {
    let state = test_state(None).await.unwrap();
    let conn = state.conn();

    const TABLE_NAME: &str = "table 😍";
    const API_NAME: &str = "test_api";

    conn
      .execute_batch(format!(
        r#"
          CREATE TABLE "{TABLE_NAME}" (
            id           {uuid} PRIMARY KEY NOT NULL CHECK(is_uuid_v7(id)) DEFAULT(uuid_v7()),
            file         {json} CHECK(jsonschema('std.FileUpload', file)),
            files        {json} CHECK(jsonschema('std.FileUploads', files)),
            "test 😍"    TEXT NOT NULL DEFAULT('')
          ) {strict};
        "#,
        strict = strict(conn),
        uuid = uuid_column(&conn),
        json = json_column(&conn),
      ))
      .await
      .unwrap();

    state.rebuild_connection_metadata().await.unwrap();

    add_record_api_config(
      &state,
      proto::RecordApiConfig {
        name: Some(API_NAME.to_string()),
        table_name: Some(TABLE_NAME.to_string()),
        acl_world: [
          PermissionFlag::Create as i32,
          PermissionFlag::Read as i32,
          PermissionFlag::Delete as i32,
          PermissionFlag::Update as i32,
        ]
        .into(),
        ..Default::default()
      },
    )
    .await
    .unwrap();

    let file0 = FileUploadData {
      name: Some("foo0".to_string()),
      filename: Some("bar0".to_string()),
      content_type: Some("baz0".to_string()),
      data: vec![0, 1, 2, 3, 4, 5],
    };

    let file1 = FileUploadData {
      name: Some("foo1".to_string()),
      filename: Some("bar1".to_string()),
      content_type: Some("baz1".to_string()),
      data: vec![0, 1, 1, 2],
    };

    let file2 = FileUploadData {
      name: Some("foo2".to_string()),
      filename: Some("bar2".to_string()),
      content_type: Some("baz2".to_string()),
      data: vec![42, 5, 42, 5],
    };

    #[derive(Serialize)]
    struct PartialRequestSchema {
      file: FileUploadRequest,
      files: Vec<FileUploadRequest>,
    }

    #[derive(Deserialize)]
    struct PartialResponseSchema {
      file: FileUploadResponse,
      files: Vec<FileUploadResponse>,
    }

    let request = serde_json::to_value(&PartialRequestSchema {
      file: FileUploadRequest::Data(file0.clone()),
      files: vec![
        FileUploadRequest::Data(file1.clone()),
        FileUploadRequest::Data(file2.clone()),
      ],
    })
    .unwrap();

    let _ = create_record_handler(
      State(state.clone()),
      Path(API_NAME.to_string()),
      Query(CreateRecordQuery::default()),
      None,
      Either::Json(json_row_from_value(request.clone()).unwrap().into()),
    )
    .await
    .unwrap();

    let Json(ListOrGeoJSONResponse::List(list_response)) = list_records_handler(
      State(state.clone()),
      Path(API_NAME.to_string()),
      Query(ListRecordsQuery::default()),
      RawQuery(Some("count=true".to_string())),
      None,
    )
    .await
    .unwrap() else {
      panic!("not a list response");
    };

    let ListResponse {
      cursor,
      total_count,
      records,
    } = list_response;

    assert_eq!(Some(1), total_count);
    assert!(cursor.is_some());
    let records: Vec<_> = records
      .into_iter()
      .map(|record| serde_json::from_str::<PartialResponseSchema>(record.get()).unwrap())
      .collect();

    assert!(records[0].file.token.is_some());
    assert!(records[0].files[0].token.is_some());
    assert!(records[0].files[1].token.is_some());

    // NOTE: we test the round-tripping of tokens in the read_record's tests.
  }

  // TODO: enable PostGIS with oliphaunt-wasix.
  #[cfg(all(
    any(feature = "geos", feature = "geos-static"),
    not(feature = "pg-test")
  ))]
  #[tokio::test]
  async fn test_record_api_geojson_list() {
    let state = test_state(None).await.unwrap();
    let conn = state.conn();

    let name = "geometry";

    conn
      .execute_batch(format!(
        r#"
          CREATE TABLE "{name}" (
            id            INTEGER PRIMARY KEY,
            description   TEXT,
            geom          {blob} CHECK(ST_IsValid(geom))
          ) {strict};

          INSERT INTO "{name}" (id, description, geom) VALUES
            ( 3, 'Colloseo',     ST_GeomFromText('POINT(12.4924 41.8902)', 4326)),
            ( 7, 'A Line',       ST_GeomFromText('LINESTRING(10 20, 20 30)', 4326)),
            ( 8, 'br-quadrant',  ST_MakeEnvelope(0, -0, 180, -90)),
            (21, 'null',         NULL);
        "#,
        strict = strict(conn),
        blob = blob_column(conn),
      ))
      .await
      .unwrap();

    state.rebuild_connection_metadata().await.unwrap();

    add_record_api_config(
      &state,
      proto::RecordApiConfig {
        name: Some(name.to_string()),
        table_name: Some(name.to_string()),
        acl_world: [PermissionFlag::Read as i32].into(),
        ..Default::default()
      },
    )
    .await
    .unwrap();

    {
      let Json(ListOrGeoJSONResponse::GeoJSON(response)) = list_records_handler(
        State(state.clone()),
        Path(name.to_string()),
        Query(ListRecordsQuery {
          geojson: Some("geom".to_string()),
          ..Default::default()
        }),
        RawQuery(None),
        None,
      )
      .await
      .unwrap() else {
        panic!("not GeoJSON");
      };

      assert_eq!(4, response.features.len());
    }

    {
      // Test that stored point is `within` a filter bounding box.
      let Json(ListOrGeoJSONResponse::GeoJSON(response)) = list_records_handler(
        State(state.clone()),
        Path(name.to_string()),
        Query(ListRecordsQuery {
          geojson: Some("geom".to_string()),
          ..Default::default()
        }),
        RawQuery(Some(format!(
          "filter[geom][@within]={polygon}",
          // Colloseo @ 12.4924 41.8902
          polygon = urlencode("POLYGON ((12 40, 12 42, 13 42, 13 40, 12 40))")
        ))),
        None,
      )
      .await
      .unwrap() else {
        panic!("not GeoJSON");
      };

      assert_eq!(1, response.features.len());
      assert_eq!(
        Some(geos::geojson::feature::Id::Number(3.into())),
        response.features[0].id
      );
    }

    {
      // Test that stored polygon `contains` a filter point.
      let Json(ListOrGeoJSONResponse::GeoJSON(response)) = list_records_handler(
        State(state.clone()),
        Path(name.to_string()),
        Query(ListRecordsQuery {
          geojson: Some("geom".to_string()),
          ..Default::default()
        }),
        RawQuery(Some(format!(
          "filter[geom][@contains]={point}",
          point = urlencode("POINT (12 -40)")
        ))),
        None,
      )
      .await
      .unwrap() else {
        panic!("not GeoJSON");
      };

      assert_eq!(1, response.features.len());
      assert_eq!(
        Some(geos::geojson::feature::Id::Number(8.into())),
        response.features[0].id
      );
    }
  }
}

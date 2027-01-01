use chrono::Duration;
use const_format::formatcp;
use serde::{Deserialize, Serialize};
use trailbase_sqlite::traits::{SyncConnection, SyncTransaction};
use trailbase_sqlite::{Connection, params};
use uuid::Uuid;
use validator::ValidateEmail;

use crate::AppState;
use crate::auth::AuthError;
use crate::auth::password::hash_password;
use crate::auth::tenant::DbTenant;
use crate::auth::tokens::{FreshTokens, mint_new_tokens};
use crate::auth::user::DbUser;
use crate::auth::util::{
  get_unverified_user_by_email, get_user_by_email, get_user_by_id, get_user_by_username,
  validate_and_normalize_email_address, validate_and_normalize_username,
};
use crate::constants::{TENANT_MEMBER_TABLE, TENANT_TABLE, USER_TABLE};

#[derive(Clone)]
pub enum UserReference {
  Email(String),
  Username(String),
  Id(uuid::Uuid),
}

impl UserReference {
  pub fn parse(user: impl AsRef<str>) -> Result<Self, String> {
    let user = user.as_ref().trim();
    if user.contains("@") {
      if !user.validate_email() {
        return Err(format!("invalid email address: {user}"));
      }
      return Ok(Self::Email(user.to_string()));
    }

    // TODO: We could do more validation, e.g. username characters, UUID version, etc.
    return Ok(
      crate::util::parse_uuid(user).map_or_else(|_err| Self::Username(user.to_string()), Self::Id),
    );
  }

  async fn lookup_user(&self, user_conn: &Connection) -> Result<DbUser, AuthError> {
    return match self {
      Self::Email(email) => get_user_by_email(user_conn, email).await,
      Self::Username(username) => get_user_by_username(user_conn, username).await,
      Self::Id(uuid) => get_user_by_id(user_conn, uuid).await,
    };
  }
}

pub async fn change_password(
  user_conn: &trailbase_sqlite::Connection,
  user: UserReference,
  password: &str,
) -> Result<Uuid, AuthError> {
  let db_user = user.lookup_user(user_conn).await?;

  let hashed_password = hash_password(password.to_string()).await?;

  const UPDATE_PASSWORD_QUERY: &str =
    formatcp!(r#"UPDATE "{USER_TABLE}" SET password_hash = $1 WHERE id = $2 RETURNING id"#);

  return user_conn
    .write_query_row_get(
      UPDATE_PASSWORD_QUERY,
      params!(hashed_password, db_user.id),
      0,
    )
    .await?
    .map(Uuid::from_bytes)
    .ok_or(AuthError::NotFound);
}

pub async fn change_email(
  user_conn: &trailbase_sqlite::Connection,
  user: UserReference,
  new_email: &str,
) -> Result<Uuid, AuthError> {
  let normalized_email = validate_and_normalize_email_address(new_email)?;
  let db_user = user.lookup_user(user_conn).await?;

  const UPDATE_EMAIL_QUERY: &str =
    formatcp!(r#"UPDATE "{USER_TABLE}" SET email = $1 WHERE id = $2 RETURNING id"#);

  return user_conn
    .write_query_row_get(UPDATE_EMAIL_QUERY, params!(normalized_email, db_user.id), 0)
    .await?
    .map(Uuid::from_bytes)
    .ok_or(AuthError::NotFound);
}

pub async fn change_username(
  user_conn: &trailbase_sqlite::Connection,
  user: UserReference,
  new_username: &str,
) -> Result<Uuid, AuthError> {
  let normalized_username = validate_and_normalize_username(new_username)?;
  let db_user = user.lookup_user(user_conn).await?;

  const UPDATE_USERNAME_QUERY: &str =
    formatcp!(r#"UPDATE "{USER_TABLE}" SET username = $1 WHERE id = $2 RETURNING id"#);

  return user_conn
    .write_query_row_get(
      UPDATE_USERNAME_QUERY,
      params!(normalized_username, db_user.id),
      0,
    )
    .await?
    .map(Uuid::from_bytes)
    .ok_or(AuthError::NotFound);
}

pub async fn add_user(
  user_conn: &trailbase_sqlite::Connection,
  email: &str,
  password: &str,
  verified: bool,
) -> Result<Uuid, AuthError> {
  let normalized_email = validate_and_normalize_email_address(email)?;
  if password.is_empty() {
    return Err(AuthError::BadRequest("Password must not be empty"));
  }
  let hashed_password = hash_password(password.to_string()).await?;

  let user = if verified {
    const ADD_USER_QUERY: &str = formatcp!(
      r#"INSERT INTO "{USER_TABLE}" (email, password_hash) VALUES ($1, $2) RETURNING {columns}"#,
      columns = DbUser::COLUMNS
    );

    DbUser::from_row(
      user_conn
        .write_query_row(ADD_USER_QUERY, params!(normalized_email, hashed_password))
        .await?
        .ok_or(AuthError::NotFound)?,
    )?
  } else {
    const ADD_USER_QUERY: &str = formatcp!(
      r#"INSERT INTO "{USER_TABLE}" (unverified_email, password_hash) VALUES ($1, $2) RETURNING {columns}"#,
      columns = DbUser::COLUMNS
    );

    DbUser::from_row(
      user_conn
        .write_query_row(ADD_USER_QUERY, params!(normalized_email, hashed_password))
        .await?
        .ok_or(AuthError::NotFound)?,
    )?
  };

  return Ok(user.uuid());
}

pub async fn delete_user(
  user_conn: &trailbase_sqlite::Connection,
  user: UserReference,
) -> Result<(), AuthError> {
  let db_user = user.lookup_user(user_conn).await?;

  const DELETE_QUERY: &str = formatcp!(r#"DELETE FROM "{USER_TABLE}" WHERE id = $1"#);

  let rows_affected = user_conn.execute(DELETE_QUERY, params!(db_user.id)).await?;
  if rows_affected > 0 {
    return Ok(());
  }

  return Err(AuthError::NotFound);
}

pub async fn set_verified(
  user_conn: &trailbase_sqlite::Connection,
  email: &str,
  verified: bool,
) -> Result<Uuid, AuthError> {
  let normalized_email = validate_and_normalize_email_address(email)?;

  return if verified {
    let db_user = get_unverified_user_by_email(user_conn, &normalized_email).await?;

    let Some(unverified_email) = db_user.unverified_email else {
      return Err(AuthError::Precondition("User not unverified"));
    };

    const SET_VERIFIED_QUERY: &str = formatcp!(
      r#"UPDATE "{USER_TABLE}" SET email = $1, unverified_email = NULL WHERE id = $2 RETURNING id"#
    );

    user_conn
      .write_query_row_get(SET_VERIFIED_QUERY, params!(unverified_email, db_user.id), 0)
      .await?
      .map(Uuid::from_bytes)
      .ok_or(AuthError::NotFound)
  } else {
    let db_user = get_user_by_email(user_conn, &normalized_email).await?;

    let Some(email) = db_user.email else {
      return Err(AuthError::Precondition(
        "User does not have verified email address",
      ));
    };

    const SET_UNVERIFIED_QUERY: &str = formatcp!(
      r#"UPDATE "{USER_TABLE}" SET email = NULL, unverified_email = $1 WHERE id = $2 RETURNING id"#
    );

    user_conn
      .write_query_row_get(SET_UNVERIFIED_QUERY, params!(email, db_user.id), 0)
      .await?
      .map(Uuid::from_bytes)
      .ok_or(AuthError::NotFound)
  };
}

pub async fn invalidate_sessions(
  user_conn: &trailbase_sqlite::Connection,
  session_conn: &trailbase_sqlite::Connection,
  user: UserReference,
) -> Result<(), AuthError> {
  let db_user = user.lookup_user(user_conn).await?;

  crate::auth::util::delete_all_sessions_for_user(session_conn, Uuid::from_bytes(db_user.id))
    .await?;

  return Ok(());
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AuthTokens {
  pub auth_token: String,
  pub refresh_token: Option<String>,
  pub csrf_token: String,
}

pub async fn mint_auth_tokens(
  state: &AppState,
  user: UserReference,
) -> Result<AuthTokens, AuthError> {
  return mint_auth_tokens_impl(state, &user.lookup_user(state.user_conn()).await?, None).await;
}

pub(crate) async fn mint_auth_tokens_impl(
  state: &AppState,
  db_user: &DbUser,
  tenant_id: Option<uuid::Uuid>,
) -> Result<AuthTokens, AuthError> {
  let auth_and_refresh_token_ttl = (Duration::hours(12), Duration::hours(0));

  let FreshTokens {
    auth_token_claims: (auth_token_claims, _ttl),
    refresh_token,
  } = mint_new_tokens(state, db_user, tenant_id, Some(auth_and_refresh_token_ttl)).await?;

  let auth_token = state
    .jwt()
    .encode(&auth_token_claims)
    .map_err(|err| AuthError::Internal(err.into()))?;

  return Ok(AuthTokens {
    auth_token,
    refresh_token: refresh_token.map(|(token, _ttl)| token),
    csrf_token: auth_token_claims.csrf_token.into_string(),
  });
}

pub async fn promote_user_to_admin(
  user_conn: &trailbase_sqlite::Connection,
  user: UserReference,
) -> Result<Uuid, AuthError> {
  let db_user = user.lookup_user(user_conn).await?;

  const PROMOTE_ADMIN_QUERY: &str =
    formatcp!(r#"UPDATE "{USER_TABLE}" SET admin = TRUE WHERE id = $1 RETURNING id"#);

  return user_conn
    .write_query_row_get(PROMOTE_ADMIN_QUERY, params!(db_user.id), 0)
    .await?
    .map(Uuid::from_bytes)
    .ok_or(AuthError::NotFound);
}

pub async fn demote_admin_to_user(
  user_conn: &trailbase_sqlite::Connection,
  user: UserReference,
) -> Result<Uuid, AuthError> {
  let db_user = user.lookup_user(user_conn).await?;

  const DEMOTE_ADMIN_QUERY: &str =
    formatcp!(r#"UPDATE "{USER_TABLE}" SET admin = FALSE WHERE id = $1 RETURNING id"#);

  return user_conn
    .write_query_row_get(DEMOTE_ADMIN_QUERY, params!(db_user.id), 0)
    .await?
    .map(Uuid::from_bytes)
    .ok_or(AuthError::NotFound);
}

#[derive(Clone, Debug, PartialEq)]
pub struct ImportUser {
  pub email: String,
  pub password_hash: String,
  pub verified: bool,
}

pub async fn import_users(
  user_conn: &trailbase_sqlite::Connection,
  users: Vec<ImportUser>,
) -> Result<(), AuthError> {
  // First validate the users.
  for user in &users {
    if !trailbase_extension::password::valid_hash(&user.password_hash) {
      return Err(AuthError::BadRequest("Invalid Hash"));
    }

    let _ = validate_and_normalize_email_address(&user.email)?;
  }

  // FIXME
  user_conn
    .transaction(|mut tx| -> Result<(), trailbase_sqlite::Error> {
      const IMPORT_USER_QUERY: &str = formatcp!(
        r#"INSERT INTO "{USER_TABLE}" (email, unverified_email, password_hash) VALUES ($1, $2, $3)"#
      );

      for user in users {
        let email = user.email;
        tx.execute(
          IMPORT_USER_QUERY,
          params!(
            if user.verified {
              trailbase_sqlite::Value::Text(email.clone())
            } else {
              trailbase_sqlite::Value::Null
            },
            if user.verified {
              trailbase_sqlite::Value::Null
            } else {
              trailbase_sqlite::Value::Text(email.clone())
            },
            user.password_hash,
          ),
        )
        .map_err(|err| {
          trailbase_sqlite::Error::Other(format!("Failed to insert '{email}':{err}").into())
        })?;
      }

      tx.commit()
        .map_err(|err| trailbase_sqlite::Error::Other(err.into()))?;

      return Ok(());
    })
    .await
    .map_err(|err| AuthError::FailedDependency(err.into()))?;

  return Ok(());
}

pub enum TenantReference {
  Name(String),
  Id(uuid::Uuid),
}

impl TenantReference {
  pub fn parse(tenant: impl AsRef<str>) -> Result<Self, String> {
    let tenant = tenant.as_ref();
    if tenant.is_empty() {
      return Err("empty tenant reference".to_string());
    }

    if let Ok(id) = Uuid::parse_str(tenant) {
      return Ok(Self::Id(id));
    }
    return Ok(Self::Name(tenant.to_string()));
  }

  async fn lookup_tenant(&self, user_conn: &Connection) -> Result<DbTenant, AuthError> {
    return match self {
      Self::Name(name) => DbTenant::from_row(
        user_conn
          .read_query_row(
            formatcp!(
              "SELECT {columns} FROM {TENANT_TABLE} WHERE name = $1",
              columns = DbTenant::COLUMNS
            ),
            params!(name.clone()),
          )
          .await?
          .ok_or_else(|| AuthError::NotFound)?,
      ),
      Self::Id(uuid) => DbTenant::from_row(
        user_conn
          .read_query_row(
            formatcp!(
              "SELECT {columns} FROM {TENANT_TABLE} WHERE id = $1",
              columns = DbTenant::COLUMNS
            ),
            params!(uuid.into_bytes()),
          )
          .await?
          .ok_or_else(|| AuthError::NotFound)?,
      ),
    };
  }
}

pub async fn add_user_to_tenant(
  user_conn: &trailbase_sqlite::Connection,
  user: UserReference,
  tenant: TenantReference,
) -> Result<(), AuthError> {
  let db_user = user.lookup_user(user_conn).await?;
  let db_tenant = tenant.lookup_tenant(user_conn).await?;

  user_conn
    .write_query_row(
      formatcp!("INSERT INTO {TENANT_MEMBER_TABLE} (tenant, \"user\") VALUES ($1, $2)"),
      params!(db_tenant.id, db_user.id),
    )
    .await?;

  return Ok(());
}

pub async fn remove_user_from_tenant(
  user_conn: &trailbase_sqlite::Connection,
  user: UserReference,
  tenant: TenantReference,
) -> Result<(), AuthError> {
  let db_user = user.lookup_user(user_conn).await?;
  let db_tenant = tenant.lookup_tenant(user_conn).await?;

  user_conn
    .write_query_row(
      formatcp!("DELETE FROM {TENANT_MEMBER_TABLE} WHERE tenant = $1 AND \"user\" = $2"),
      params!(db_tenant.id, db_user.id),
    )
    .await?;

  return Ok(());
}

#[cfg(test)]
mod tests {
  use base64::prelude::*;

  use super::*;
  use crate::app_state::test_state;

  #[test]
  fn test_parse_user_reference() {
    let UserReference::Email(email) = UserReference::parse("  user@test.org ").unwrap() else {
      panic!("expected email");
    };
    assert_eq!(email, "user@test.org");

    let UserReference::Username(username) = UserReference::parse("  foo ").unwrap() else {
      panic!("expected username");
    };
    assert_eq!(username, "foo");

    let uuid = uuid::Uuid::new_v4();
    let UserReference::Id(_) = UserReference::parse(uuid.to_string()).unwrap() else {
      panic!("expected uuid");
    };

    let UserReference::Id(_) =
      UserReference::parse(BASE64_URL_SAFE.encode(uuid.into_bytes())).unwrap()
    else {
      panic!("expected uuid");
    };
  }

  #[tokio::test]
  async fn test_cli_commands() {
    let state = test_state(None).await.unwrap();
    const EMAIL: &str = "test@test.org";
    const PASSWORD: &str = "Sectet1!11";

    add_user(state.user_conn(), EMAIL, PASSWORD, true)
      .await
      .unwrap();

    set_verified(state.user_conn(), EMAIL, false).await.unwrap();
    set_verified(state.user_conn(), "TEST@test.org", true)
      .await
      .unwrap();

    import_users(
      state.user_conn(),
      vec![
        ImportUser {
          email: "other1@test.org".into(),
          password_hash: trailbase_extension::password::hash_password(PASSWORD).unwrap(),
          verified: true,
        },
        ImportUser {
          email: "other2@test.org".into(),
          password_hash: trailbase_extension::password::hash_password(PASSWORD).unwrap(),
          verified: false,
        },
      ],
    )
    .await
    .unwrap();
  }
}

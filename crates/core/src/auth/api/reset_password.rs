use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use chrono::Duration;
use const_format::formatcp;
use mini_moka::sync::Cache;
use serde::Deserialize;
use std::sync::LazyLock;
use trailbase_sqlite::params;
use ts_rs::TS;
use utoipa::{IntoParams, ToSchema};

use crate::app_state::AppState;
use crate::auth::AuthError;
use crate::auth::jwt::PasswordResetTokenClaims;
use crate::auth::password::{hash_password, validate_password_policy};
use crate::auth::util::{
  delete_all_sessions_for_user, user_by_email, user_by_username,
  validate_and_normalize_email_address, validate_and_normalize_username, validate_redirect,
};
use crate::constants::USER_TABLE;
use crate::email::Email;
use crate::extract::Either;
use crate::util::urlencode;

#[derive(Debug, Default, Deserialize, IntoParams, ToSchema, TS)]
pub struct ResetPasswordParams {
  redirect_uri: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema, TS)]
#[serde(untagged)]
pub enum ResetPasswordRequest {
  Email {
    email: String,
    #[serde(flatten)]
    params: ResetPasswordParams,
  },
  Username {
    username: String,
    #[serde(flatten)]
    params: ResetPasswordParams,
  },
}

/// Request a password reset.
#[utoipa::path(
  post,
  path = "/reset_password/request",
  tag = "auth",
  params(ResetPasswordParams),
  request_body = ResetPasswordRequest,
  responses(
    (status = 200, description = "Success or user not found, when redirect_uri not present."),
    (status = 303, description = "Success or user not found, when redirect_uri present"),
    (status = 400, description = "Malformed email address."),
  )
)]
pub async fn reset_password_request_handler(
  State(state): State<AppState>,
  Query(query): Query<ResetPasswordParams>,
  either_request: Either<ResetPasswordRequest>,
) -> Result<Response, AuthError> {
  let request = match either_request {
    Either::Json(req) => req,
    Either::Multipart(req, _) => req,
    Either::Form(req) => req,
  };

  fn success_response(redirect_uri: Option<String>) -> Response {
    if let Some(redirect) = redirect_uri {
      return Redirect::to(&format!(
        "{redirect}?alert={msg}",
        msg = urlencode("Password reset email sent")
      ))
      .into_response();
    }
    return (StatusCode::OK, "Password reset email sent").into_response();
  }

  let (normalized_email, redirect_uri) = match request {
    ResetPasswordRequest::Email { email, params } => {
      let redirect_uri = validate_redirect(&state, query.redirect_uri.or(params.redirect_uri))?;
      let normalized_email = validate_and_normalize_email_address(&email)?;

      rate_limit_reset_attempts(normalized_email.clone())?;

      // We need to check the email is associated with actual user to not just send emails to
      // anyone.
      let Ok(user) = user_by_email(&state, &normalized_email).await else {
        // In case we don't find a user we still reply with a success to avoid leaking
        // users' email addresses.
        return Ok(success_response(redirect_uri));
      };

      debug_assert_eq!(Some(normalized_email.as_str()), user.email.as_deref());

      (normalized_email, redirect_uri)
    }
    ResetPasswordRequest::Username { username, params } => {
      let redirect_uri = validate_redirect(&state, query.redirect_uri.or(params.redirect_uri))?;
      let normalized_username = validate_and_normalize_username(&username)?;

      rate_limit_reset_attempts(normalized_username.clone())?;

      let Ok(user) = user_by_username(&state, &normalized_username).await else {
        // In case we don't find a user we still reply with a success to avoid leaking usernames.
        return Ok(success_response(redirect_uri));
      };

      let Some(email) = user.email else {
        // In case the user doesn't have an email address, there's no way to reset the
        // password right now. Reply with success to avoid leaking this fact.
        return Ok(success_response(redirect_uri));
      };

      (email.into_string(), redirect_uri)
    }
  };

  let password_reset_claims = PasswordResetTokenClaims::new(&normalized_email, TOKEN_TTL);
  let token = state
    .jwt()
    .encode(&password_reset_claims)
    .map_err(|err| AuthError::Internal(err.into()))?;

  let email = Email::password_reset_email(&state, &normalized_email, &token)
    .map_err(|err| AuthError::Internal(err.into()))?;
  email
    .send()
    .await
    .map_err(|err| AuthError::Internal(err.into()))?;

  return Ok(success_response(redirect_uri));
}

#[derive(Debug, Default, Deserialize, IntoParams, ToSchema)]
pub struct ResetPasswordUpdateParams {
  redirect_uri: Option<String>,
}

#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct ResetPasswordUpdateRequest {
  pub password: String,
  pub password_repeat: String,

  /// Token claims round-tripped via email => auth-ui => here.
  pub password_reset_token: String,

  #[serde(flatten)]
  pub params: ResetPasswordUpdateParams,
}

/// Endpoint for setting a new password after the user has requested a reset and provided a
/// replacement password.
#[utoipa::path(
  post,
  path = "/reset_password/update",
  tag = "auth",
  params(ResetPasswordUpdateParams),
  request_body = ResetPasswordUpdateRequest,
  responses(
    (status = 303, description = "Success. Redirect to provided `redirect_uri` or login page."),
    (status = 400, description = "Bad request: invalid redirect_uri."),
    (status = 401, description = "Unauthorized: invalid reset code."),
  )
)]
pub async fn reset_password_update_handler(
  State(state): State<AppState>,
  Query(query): Query<ResetPasswordUpdateParams>,
  either_request: Either<ResetPasswordUpdateRequest>,
) -> Result<Response, AuthError> {
  let request = match either_request {
    Either::Json(req) => req,
    Either::Multipart(req, _) => req,
    Either::Form(req) => req,
  };

  let redirect_uri = validate_redirect(&state, query.redirect_uri.or(request.params.redirect_uri))?;

  let auth_options = state.auth_options();
  validate_password_policy(
    &request.password,
    &request.password_repeat,
    auth_options.password_options(),
  )?;

  let password_reset_claims =
    PasswordResetTokenClaims::from_password_reset_token(state.jwt(), &request.password_reset_token)
      .map_err(|_err| AuthError::BadRequest("Invalid token"))?;

  let hashed_password = hash_password(request.password).await?;
  const UPDATE_PASSWORD_QUERY: &str = formatcp!(
    "\
      UPDATE \"{USER_TABLE}\" \
        SET password_hash = $1 \
        WHERE email = $2 \
        RETURNING id
    "
  );

  let Some(user_id): Option<[u8; 16]> = state
    .user_conn()
    .write_query_row_get(
      UPDATE_PASSWORD_QUERY,
      params!(hashed_password, password_reset_claims.sub),
      0,
    )
    .await?
  else {
    return Err(AuthError::Unauthorized);
  };

  // Log out existing sessions (in line with change_password's default).
  delete_all_sessions_for_user(state.session_conn(), uuid::Uuid::from_bytes(user_id)).await?;

  return if let Some(redirect) = redirect_uri {
    Ok(
      Redirect::to(&format!(
        "{redirect}?alert={msg}",
        msg = urlencode("Password reset")
      ))
      .into_response(),
    )
  } else {
    Ok((StatusCode::OK, "Password reset").into_response())
  };
}

const TOKEN_TTL: Duration = Duration::minutes(60);

// Track login attempts for abuse prevention.
fn rate_limit_reset_attempts(id: String) -> Result<(), AuthError> {
  const RATE_LIMIT: Duration = Duration::minutes(60);
  static ATTEMPTS: LazyLock<Cache<String, ()>> = LazyLock::new(|| {
    Cache::builder()
      .time_to_live(RATE_LIMIT.to_std().expect("const"))
      .max_capacity(2048)
      .build()
  });

  if ATTEMPTS.get(&id).is_some() {
    return Err(AuthError::TooManyRequests);
  }
  ATTEMPTS.insert(id, ());

  return Ok(());
}

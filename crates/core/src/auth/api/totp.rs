use axum::{
  extract::{Json, Query, State},
  http::StatusCode,
  response::{IntoResponse, Response},
};
use base64::prelude::*;
use const_format::formatcp;
use serde::{Deserialize, Serialize};
use totp_rs::{Algorithm, Builder, Secret, Totp};
use trailbase_sqlite::params;
use ts_rs::TS;
use utoipa::{IntoParams, ToSchema};

use crate::app_state::AppState;
use crate::auth::util::{user_by_email, user_by_username};
use crate::auth::{AuthError, User};
use crate::constants::USER_TABLE;
use crate::extract::Either;

#[derive(Debug, Default, Deserialize, Serialize, IntoParams)]
pub struct RegisterTotpParams {
  pub png: Option<bool>,
}

#[derive(Debug, Deserialize, Serialize, ToSchema, TS)]
#[ts(export)]
pub struct RegisterTotpResponse {
  // FIXME: This won't work for auth-ui. We'll need a redirect and SSG QR.
  pub totp_url: String,
  pub png: Option<String>,
}

/// Sign-up user for TOTP second factor.
#[utoipa::path(
  get,
  path = "/totp/register",
  tag = "auth",
  params(RegisterTotpParams),
  responses(
    (status = 200, description = "TOTP secret and QR code URI.", body = RegisterTotpResponse)
  )
)]
pub async fn register_totp_request_handler(
  State(state): State<AppState>,
  Query(query): Query<RegisterTotpParams>,
  user: User,
) -> Result<Response, AuthError> {
  if state.demo_mode() {
    return Err(AuthError::BadRequest("Disallowed in demo"));
  }

  let secret = Secret::generate();

  // Generate QR code URI for authenticator apps
  let app_name = state
    .access_config(|c| c.server.application_name.clone())
    .unwrap_or_else(|| "TrailBase".to_string());

  let account = user.email.as_deref().or(user.username.as_deref());

  let totp = new_totp(&secret, Some(&app_name), account)?;

  return Ok(
    Json(RegisterTotpResponse {
      // Fails if no account was set or includes ":" (The latter is disallowed).
      totp_url: totp
        .to_url()
        .map_err(|err| AuthError::Internal(err.into()))?,
      png: if query.png.unwrap_or(false) {
        Some(
          BASE64_STANDARD.encode(
            totp
              .to_qr_png()
              .map_err(|err| AuthError::Internal(err.into()))?,
          ),
        )
      } else {
        None
      },
    })
    .into_response(),
  );
}

#[derive(Debug, Deserialize, Serialize, ToSchema, TS)]
#[ts(export)]
pub struct ConfirmRegisterTotpRequest {
  pub totp_url: String,
  pub totp: String,
}

/// Verify the current user's TOTP
#[utoipa::path(
  post,
  path = "/totp/confirm",
  tag = "auth",
  request_body = ConfirmRegisterTotpRequest,
  responses(
    (status = 200, description = "TOTP verified")
  )
)]
pub async fn register_totp_confirm_handler(
  State(state): State<AppState>,
  user: User,
  either_request: Either<ConfirmRegisterTotpRequest>,
) -> Result<Response, AuthError> {
  let (request, _json) = match either_request {
    Either::Json(req) => (req, true),
    Either::Multipart(req, _) => (req, false),
    Either::Form(req) => (req, false),
  };

  let totp =
    Totp::from_url(&request.totp_url).map_err(|_err| AuthError::BadRequest("invalid totp url"))?;
  if totp.check_current(&request.totp).is_none() {
    return Err(AuthError::BadRequest("invalid TOTP code"));
  }

  // IMPORTANT: W/o explicitly checking against a pre-existing totp secrect we require it to be
  // null. Otherwise, stolen tokens would be enough to lock out the actual account owner by
  // overriding the TOTP secret.
  const UPDATE_QUERY: &str = formatcp!(
    r#"UPDATE "{USER_TABLE}" SET totp_secret = $1 WHERE id = $2 AND totp_secret IS NULL"#
  );

  let affected_rows = state
    .user_conn()
    .execute(
      UPDATE_QUERY,
      params!(totp.secret().to_base32(), user.id.into_bytes()),
    )
    .await?;

  if affected_rows == 0 {
    return Err(AuthError::Precondition(
      "TOTP already registered or user not found",
    ));
  }

  debug_assert_eq!(1, affected_rows);

  return Ok((StatusCode::OK, "TOTP enabled").into_response());
}

#[derive(Debug, Default, Deserialize, TS, ToSchema)]
#[ts(export)]
pub struct DisableTotpRequest {
  pub totp: String,
}

#[utoipa::path(
  post,
  path = "/totp/unregister",
  tag = "auth",
  request_body = DisableTotpRequest,
  responses(
    (status = 200, description = "TOTP disabled successfully.")
  )
)]
pub async fn unregister_totp_handler(
  State(state): State<AppState>,
  user: User,
  either_request: Either<DisableTotpRequest>,
) -> Result<Response, AuthError> {
  let (request, _json) = match either_request {
    Either::Json(req) => (req, true),
    Either::Multipart(req, _) => (req, false),
    Either::Form(req) => (req, false),
  };

  let db_user = if let Some(ref email) = user.email {
    user_by_email(&state, email).await?
  } else if let Some(ref username) = user.username {
    user_by_username(&state, username).await?
  } else {
    return Err(AuthError::Internal(
      "Neither username nor email associated".into(),
    ));
  };

  let Some(secret) = db_user
    .totp_secret
    .as_deref()
    .map(Secret::try_from_base32)
    .and_then(|r| r.ok())
  else {
    return Err(AuthError::BadRequest("TOTP not enabled for this user"));
  };

  let totp = new_totp(&secret, None, None)?;
  if totp.check_current(&request.totp).is_none() {
    return Err(AuthError::Unauthorized);
  }

  const UPDATE_QUERY: &str =
    formatcp!(r#"UPDATE "{USER_TABLE}" SET totp_secret = NULL WHERE id = $1"#);

  state
    .user_conn()
    .execute(UPDATE_QUERY, params!(user.id.into_bytes()))
    .await?;

  return Ok((StatusCode::OK, "TOTP disabled").into_response());
}

pub(crate) fn new_totp(
  secret: &Secret,
  app_name: Option<&str>,
  account: Option<&str>,
) -> Result<Totp, AuthError> {
  return Builder::new()
    // QUESTION: should we require a stronger hashing algorithm. Presumably most serious
    // authenticator apps support it but not all client library implementations. Many will just
    // ignore it.
    //
    // * `skew` is the number of steps allowed as network delay. 1 would mean one step before
    //   current step and one step after are valid.
    // * `step` is the number of seconds per step. [rfc-6238](https://tools.ietf.org/html/rfc6238#section-5.2)
    //   recommends 30 seconds.
    .with_algorithm(Algorithm::SHA1)
    .with_digits(6)
    .with_skew(1)
    .with_step_duration(30)
    .with_secret(secret.as_bytes())
    .with_issuer(app_name)
    .with_account_name(account.unwrap_or_default())
    .build()
    .map_err(|err| AuthError::Internal(err.into()));
}

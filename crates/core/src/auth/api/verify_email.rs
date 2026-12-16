use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use chrono::Duration;
use const_format::formatcp;
use mini_moka::sync::Cache;
use serde::Deserialize;
use std::sync::LazyLock;
use trailbase_sqlite::params;
use utoipa::IntoParams;

use crate::app_state::AppState;
use crate::auth::AuthError;
use crate::auth::jwt::EmailVerificationTokenClaims;
use crate::auth::util::{validate_and_normalize_email_address, validate_redirect};
use crate::constants::USER_TABLE;
use crate::email::Email;
use crate::util::{b64_to_uuid, urlencode};

#[derive(Debug, Default, Deserialize, IntoParams)]
pub struct EmailVerificationParams {
  pub email: String,
  pub redirect_uri: Option<String>,
}

/// Request a new email to verify email address.
#[utoipa::path(
  get,
  path = "/verify_email/trigger",
  tag = "auth",
  params(EmailVerificationParams),
  responses(
    (status = 200, description = "Email verification sent or user not found, when redirect_uri not present."),
    (status = 303, description = "Email verification sent or user not found, when redirect_uri present."),
    (status = 400, description = "Malformed email address."),
  )
)]
pub async fn email_verification_request_handler(
  State(state): State<AppState>,
  Query(query): Query<EmailVerificationParams>,
) -> Result<Response, AuthError> {
  let redirect_uri = validate_redirect(&state, query.redirect_uri)?;
  let normalized_email = validate_and_normalize_email_address(&query.email)?;

  rate_limit_verify_email_attempts(normalized_email.clone())?;

  let success_response = || {
    if let Some(ref redirect) = redirect_uri {
      Redirect::to(&format!(
        "{redirect}?alert={msg}",
        msg = urlencode("Verification email sent")
      ))
      .into_response()
    } else {
      (StatusCode::OK, "Verification email sent").into_response()
    }
  };

  const PENDING_USER_QUERY: &str =
    formatcp!(r#"SELECT id FROM "{USER_TABLE}" WHERE unverified_email = $1"#);

  let Some(user_id) = state
    .user_conn()
    .read_query_row_get::<[u8; 16]>(PENDING_USER_QUERY, params!(normalized_email.clone()), 0)
    .await?
  else {
    // In case we don't find a user we still reply with a success to avoid leaking
    // users' email addresses.
    return Ok(success_response());
  };

  let claims = EmailVerificationTokenClaims::new(
    &uuid::Uuid::from_bytes(user_id),
    normalized_email.clone(),
    EMAIL_VERIFICATION_TTL,
  );
  let token = state
    .jwt()
    .encode(&claims)
    .map_err(|err| AuthError::Internal(err.into()))?;

  let email = Email::verification_email(&state, &normalized_email, &token, redirect_uri.as_deref())
    .map_err(|err| AuthError::Internal(err.into()))?;
  email
    .send()
    .await
    .map_err(|err| AuthError::FailedDependency(format!("Failed to send Email {err}.").into()))?;

  return Ok(success_response());
}

#[derive(Debug, Default, Deserialize, IntoParams)]
pub(crate) struct VerifyEmailParams {
  /// The token claims round-tripped via email link.
  #[serde(rename = "_claims")]
  pub claims: String,

  ///  Redirect URI.
  pub redirect_uri: Option<String>,
}

#[utoipa::path(
  get,
  path = "/verify_email/confirm",
  tag = "auth",
  responses(
    (status = 200, description = "Email verified, when redirect_uri not present"),
    (status = 303, description = "Email verified, when redirect_uri present"),
    (status = 400, description = "Bad request: invalid redirect_uri."),
    (status = 401, description = "Unauthorized: invalid reset code."),
  )
)]
pub(crate) async fn email_verification_confirm_handler(
  State(state): State<AppState>,
  Query(query): Query<VerifyEmailParams>,
) -> Result<Response, AuthError> {
  let redirect_uri = validate_redirect(&state, query.redirect_uri)?;

  let claims = EmailVerificationTokenClaims::decode(state.jwt(), &query.claims)
    .map_err(|_err| AuthError::BadRequest("invalid token"))?;

  let user_id = b64_to_uuid(&claims.sub).map_err(|_err| AuthError::Unauthorized)?;

  const UPDATE_CODE_QUERY: &str = formatcp!(
    "\
      UPDATE \"{USER_TABLE}\" SET
        email = $1, \
        unverified_email = NULL
      WHERE unverified_email = $1 AND id = $2 \
    "
  );

  let rows_affected = state
    .user_conn()
    .execute(
      UPDATE_CODE_QUERY,
      params!(claims.email.clone(), user_id.into_bytes()),
    )
    .await?;

  return match rows_affected {
    0 => Err(AuthError::Unauthorized),
    1 => {
      if let Some(redirect) = redirect_uri {
        Ok(
          Redirect::to(&format!(
            "{redirect}?alert={msg}",
            msg = urlencode("email verified")
          ))
          .into_response(),
        )
      } else {
        Ok((StatusCode::OK, "email verified").into_response())
      }
    }
    _ => panic!("email verification affected multiple users: {rows_affected}"),
  };
}

pub const EMAIL_VERIFICATION_TTL: Duration = Duration::hours(2);

// Track login attempts for abuse prevention.
fn rate_limit_verify_email_attempts(id: String) -> Result<(), AuthError> {
  const RATE_LIMIT_SEC: i64 = 4 * 3600;
  static ATTEMPTS: LazyLock<Cache<String, ()>> = LazyLock::new(|| {
    Cache::builder()
      .time_to_live(std::time::Duration::from_secs(RATE_LIMIT_SEC as u64))
      .max_capacity(2048)
      .build()
  });

  if ATTEMPTS.get(&id).is_some() {
    return Err(AuthError::TooManyRequests);
  }
  ATTEMPTS.insert(id, ());

  return Ok(());
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::app_state::{TestStateOptions, test_state};
  use crate::config::proto;
  use crate::email::{Mailer, testing::TestAsyncSmtpTransport};
  use std::sync::Arc;

  #[tokio::test]
  async fn test_verify_email_trigger_and_subject_bound_confirm() {
    let mailer = TestAsyncSmtpTransport::new();
    let mut config = crate::app_state::test_config();
    config.email.user_verification_template = Some(proto::EmailTemplate {
      subject: None,
      body: Some("{{ TOKEN }}".to_string()),
    });

    let state = test_state(Some(TestStateOptions {
      mailer: Some(Mailer::Smtp(Arc::new(mailer.clone()))),
      config: Some(config),
      ..Default::default()
    }))
    .await
    .unwrap();

    let pending_email = "pending_verify_trigger@test.org";
    let verified_email = "already_verified_trigger@test.org";

    let pending_id: [u8; 16] = state
      .user_conn()
      .write_query_row_get(
        formatcp!(r#"INSERT INTO "{USER_TABLE}" (unverified_email) VALUES ($1) RETURNING id"#),
        params!(pending_email),
        0,
      )
      .await
      .unwrap()
      .unwrap();

    state
      .user_conn()
      .execute(
        formatcp!(r#"INSERT INTO "{USER_TABLE}" (email) VALUES ($1)"#),
        params!(verified_email),
      )
      .await
      .unwrap();

    // Triggering for an already-verified email succeeds silently without sending mail.
    email_verification_request_handler(
      State(state.clone()),
      Query(EmailVerificationParams {
        email: verified_email.to_string(),
        redirect_uri: None,
      }),
    )
    .await
    .unwrap();
    assert!(mailer.get_logs().is_empty());

    // Triggering for an unverified signup sends a verification token bound to the pending user.
    email_verification_request_handler(
      State(state.clone()),
      Query(EmailVerificationParams {
        email: pending_email.to_string(),
        redirect_uri: None,
      }),
    )
    .await
    .unwrap();
    let logs = mailer.get_logs();
    assert_eq!(logs.len(), 1);

    let decoded_body = String::from_utf8_lossy(
      &quoted_printable::decode(logs[0].1.as_bytes(), quoted_printable::ParseMode::Robust).unwrap(),
    )
    .to_string();
    let token = decoded_body.lines().last().unwrap().trim().to_string();

    // A token carrying a different user's id must not verify the pending account.
    let wrong_user_claims = EmailVerificationTokenClaims::new(
      &uuid::Uuid::new_v4(),
      pending_email.to_string(),
      EMAIL_VERIFICATION_TTL,
    );
    let wrong_token = state.jwt().encode(&wrong_user_claims).unwrap();
    assert!(matches!(
      email_verification_confirm_handler(
        State(state.clone()),
        Query(VerifyEmailParams {
          claims: wrong_token,
          ..Default::default()
        }),
      )
      .await,
      Err(AuthError::Unauthorized)
    ));

    // Confirming with the matching subject succeeds once and clears unverified_email.
    email_verification_confirm_handler(
      State(state.clone()),
      Query(VerifyEmailParams {
        claims: token.clone(),
        ..Default::default()
      }),
    )
    .await
    .unwrap();

    let confirmed_id: Option<[u8; 16]> = state
      .user_conn()
      .read_query_row_get(
        formatcp!(r#"SELECT id FROM "{USER_TABLE}" WHERE email = $1 AND unverified_email IS NULL"#),
        params!(pending_email),
        0,
      )
      .await
      .unwrap();
    assert_eq!(confirmed_id, Some(pending_id));

    // Replaying the token after verification fails.
    assert!(matches!(
      email_verification_confirm_handler(
        State(state),
        Query(VerifyEmailParams {
          claims: token,
          ..Default::default()
        }),
      )
      .await,
      Err(AuthError::Unauthorized)
    ));
  }
}

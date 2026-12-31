use axum::extract::{Extension, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use const_format::formatcp;
use serde::Deserialize;
use trailbase_sqlite::params;
use ts_rs::TS;
use utoipa::{IntoParams, ToSchema};

use crate::app_state::AppState;
use crate::auth::api::totp::new_totp;
use crate::auth::jwt::EmailChangeTokenClaims;
use crate::auth::util::{user_by_id, validate_and_normalize_email_address, validate_redirect};
use crate::auth::{AuthError, HasRoot, User};
use crate::constants::USER_TABLE;
use crate::email::Email;
use crate::extract::Either;
use crate::util::{b64_to_uuid, urlencode};

#[derive(Debug, Default, Deserialize, IntoParams, ToSchema, TS)]
pub struct ChangeEmailParams {
  /// Success (and error if err_redirect_uri not present) redirect target for non-JSON requests.
  pub redirect_uri: Option<String>,
  /// Error redirect target for non-JSON requests.
  pub err_redirect_uri: Option<String>,
}

#[derive(Debug, Default, Deserialize, ToSchema, TS)]
#[ts(export)]
pub struct ChangeEmailRequest {
  pub csrf_token: String,
  /// Old email address. Only required in form mode.
  pub old_email: Option<String>,
  pub new_email: Option<String>,

  /// Required TOTP, if user has multi-factor auth activated to avoid account takeover with stolen
  /// tokens.
  ///
  /// QUESTION: should we require a password to make account takeovers harder for single-factor
  /// accounts? Wouldn't work for OAuth accounts.
  pub totp: Option<String>,

  #[serde(flatten)]
  pub params: ChangeEmailParams,
}

/// Request an email change.
#[utoipa::path(
  post,
  path = "/change_email/request",
  tag = "auth",
  params(ChangeEmailParams),
  request_body = ChangeEmailRequest,
  responses(
    (status = 200, description = "Success, when redirect_uri is not present and JSON input"),
    (status = 303, description = "Success, when redirect_uri is present or HTML form input"),
    (status = 400, description = "Bad request."),
    (status = 403, description = "User conflict."),
    (status = 429, description = "Too many attempts."),
  )
)]
pub async fn change_email_request_handler(
  State(state): State<AppState>,
  user: User,
  Query(query): Query<ChangeEmailParams>,
  either_request: Either<ChangeEmailRequest>,
) -> Result<Response, AuthError> {
  use crate::config::proto::UserIdentifier;

  if state.demo_mode() {
    return Err(AuthError::BadRequest("Disallowed in demo"));
  }

  let (request, json) = match either_request {
    Either::Json(req) => (req, true),
    Either::Multipart(req, _) => (req, false),
    Either::Form(req) => (req, false),
  };

  if request.csrf_token != user.csrf_token {
    return Err(AuthError::BadRequest("Invalid CSRF token"));
  }

  let redirect_uri = validate_redirect(&state, query.redirect_uri.or(request.params.redirect_uri))?;
  let err_redirect_uri = validate_redirect(
    &state,
    query.err_redirect_uri.or(request.params.err_redirect_uri),
  )?;

  // Validate TOTP
  let Ok(db_user) = user_by_id(&state, &user.id).await else {
    return Err(AuthError::Forbidden);
  };

  if let Some(ref totp_secret) = db_user.totp_secret {
    let Some(user_totp) = request.totp else {
      return Err(AuthError::BadRequest("MFA user requires TOTP"));
    };

    let totp = new_totp(
      &totp_rs::Secret::try_from_base32(totp_secret)
        .map_err(|err| AuthError::Internal(err.into()))?,
      None,
      None,
    )?;
    if totp.check_current(&user_totp).is_none() {
      return Err(AuthError::Unauthorized);
    }
  }

  let new_email = if let Some(new_email) = request.new_email {
    validate_and_normalize_email_address(&new_email)?
  } else {
    // Remove email address.
    let user_identifier = state.access_config(|c| c.auth.user_identifier);
    match (
      user_identifier
        .and_then(|ui| ui.try_into().ok())
        .unwrap_or(UserIdentifier::Undefined),
      user.username.as_ref(),
    ) {
      (UserIdentifier::RequireUsername | UserIdentifier::OnlyUsername, Some(u))
        if !u.is_empty() =>
      {
        const UNSET_EMAIL_QUERY: &str = formatcp!(
          "\
            UPDATE \"{USER_TABLE}\" SET \
              email = NULL, \
              unverified_email = NULL \
            WHERE \
              id = $1; \
          "
        );

        let rows_affected = state
          .user_conn()
          .execute(UNSET_EMAIL_QUERY, params!(user.id.into_bytes()))
          .await?;

        return match rows_affected {
          0 => Err(AuthError::Conflict),
          1 => {
            if !json && let Some(ref redirect_uri) = redirect_uri {
              Ok(Redirect::to(redirect_uri).into_response())
            } else {
              Ok(StatusCode::OK.into_response())
            }
          }
          _ => unreachable!("affected multiple users?"),
        };
      }
      _ => {
        return Err(AuthError::BadRequest("Cannot unset email"));
      }
    }
  };

  let old_email = db_user.email.as_deref().unwrap_or_default();

  // NOTE: Require `old_email` in form-mode. This is pretty arbitrary, we could do away with this
  // entirely :shrug:.
  if !json {
    let Some(ref old_email_req) = request.old_email else {
      const MSG: &str = "`old_email` missing from request";
      if let Some(ref redirect_uri) = err_redirect_uri.or(redirect_uri) {
        return Ok(
          Redirect::to(&format!("{redirect_uri}?alert={msg}", msg = urlencode(MSG)))
            .into_response(),
        );
      }
      return Err(AuthError::BadRequest(MSG));
    };

    if validate_and_normalize_email_address(old_email_req)? != old_email {
      const MSG: &str = "`old_email` does not match";
      if let Some(ref redirect_uri) = err_redirect_uri.or(redirect_uri) {
        return Ok(
          Redirect::to(&format!("{redirect_uri}?alert={msg}", msg = urlencode(MSG)))
            .into_response(),
        );
      }
      return Err(AuthError::BadRequest(MSG));
    }
  }

  let claims = EmailChangeTokenClaims::new(
    &db_user.uuid(),
    old_email.to_string(),
    new_email.clone(),
    chrono::Duration::hours(4),
  );
  let token = state
    .jwt()
    .encode(&claims)
    .map_err(|err| AuthError::Internal(err.into()))?;

  let email =
    Email::change_email_address_email(&state, &new_email, &token, redirect_uri.as_deref())
      .map_err(|err| AuthError::Internal(err.into()))?;
  email
    .send()
    .await
    .map_err(|err| AuthError::Internal(err.into()))?;

  let msg = format!("Verification mail sent to {new_email}.");
  if !json && let Some(ref redirect_uri) = redirect_uri {
    return Ok(
      Redirect::to(&format!(
        "{redirect_uri}?alert={msg}",
        msg = urlencode(&msg)
      ))
      .into_response(),
    );
  }

  return Ok((StatusCode::OK, msg).into_response());
}

#[derive(Debug, Default, Deserialize, IntoParams)]
pub(crate) struct ChangeEmailConfigParams {
  /// The token claims round-tripped via email link.
  pub claims: String,

  ///  Redirect URI.
  pub redirect_uri: Option<String>,
}

/// Confirm a change of email address.
#[utoipa::path(
  get,
  path = "/change_email/confirm",
  tag = "auth",
  responses(
    (status = 200, description = "Success, when redirect_uri is not present."),
    (status = 303, description = "Success, when redirect_uri is present."),
  )
)]
pub async fn change_email_confirm_handler(
  State(state): State<AppState>,
  Query(query): Query<ChangeEmailConfigParams>,
  Extension(HasRoot(has_root)): Extension<HasRoot>,
  // user: Option<User>,
) -> Result<Response, AuthError> {
  if state.demo_mode() {
    return Err(AuthError::BadRequest("Disallowed in demo"));
  }

  let redirect_uri = validate_redirect(&state, query.redirect_uri)?;
  let claims = EmailChangeTokenClaims::decode(state.jwt(), &query.claims)
    .map_err(|_err| AuthError::BadRequest("Invalid token"))?;
  let user_id = b64_to_uuid(&claims.sub).map_err(|_err| AuthError::BadRequest("Invalid token"))?;

  const CHANGE_EMAIL_QUERY: &str = formatcp!(
    "\
      UPDATE \"{USER_TABLE}\" \
      SET \
        email = $1, \
        unverified_email = NULL \
      WHERE \
        email = $2 AND \
        id = $3 \
    "
  );

  let rows_affected = state
    .user_conn()
    .execute(
      CHANGE_EMAIL_QUERY,
      params!(claims.new_email, claims.old_email, user_id.into_bytes()),
    )
    .await?;

  return match rows_affected {
    0 => Err(AuthError::Conflict),
    1 => {
      if let Some(redirect) = redirect_uri {
        Ok(Redirect::to(&redirect).into_response())
      } else if has_root {
        Ok(Redirect::to("/").into_response())
      } else {
        Ok((StatusCode::OK, "email changed").into_response())
      }
    }
    _ => panic!("emails updated for multiple users at once: {rows_affected}"),
  };
}

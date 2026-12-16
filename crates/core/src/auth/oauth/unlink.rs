use axum::extract::{Extension, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use chrono::Duration;
use const_format::formatcp;
use serde::Deserialize;
use trailbase_sqlite::named_params;
use ts_rs::TS;
use utoipa::ToSchema;

use crate::app_state::AppState;
use crate::auth::jwt::UnlinkOAuthTokenClaims;
use crate::auth::password::{hash_password, validate_password_policy};
use crate::auth::util::{user_by_id, validate_redirect};
use crate::auth::{AuthError, HasRoot, User};
use crate::constants::USER_TABLE;
use crate::email::Email;
use crate::extract::Either;
use crate::util::{b64_to_uuid, urlencode};

pub type UnlinkOAuthParams = super::link::LinkOAuthParams;

/// Request to unlink an OAuth account and turn it into a password-based account.
///
/// IMPORTANT: This is a two-step process requiring a known-email, otherwise stolen tokens would be
/// enough to capture the account and make it inaccessible for the legitimate owner.
#[utoipa::path(
  get,
  path = "/oauth/unlink/request",
  tag = "auth",
  params(UnlinkOAuthParams),
  responses(
    (status = 200, description = "Success, when redirect_uri not present."),
    (status = 303, description = "Success, when redirect_uri present."),
  )
)]
pub async fn unlink_oauth_request_handler(
  State(state): State<AppState>,
  Query(query): Query<UnlinkOAuthParams>,
  user: User,
) -> Result<Response, AuthError> {
  if state.demo_mode() {
    return Err(AuthError::BadRequest("Disallowed in demo"));
  }

  let redirect_uri = validate_redirect(&state, query.redirect_uri)?;
  let err_redirect_uri = validate_redirect(&state, query.err_redirect_uri)?;

  // We look up the user to have the latest email (avoid stale tokens).
  let db_user = user_by_id(&state, &user.id).await?;
  let Some(email) = db_user.email else {
    // Otherwise, stolen tokens would be enough to make an account inaccessible to the legitimate
    // user. We at least need verification via email.
    const MSG: &str = "Unlinking requires email";

    return if let Some(ref redirect_uri) = err_redirect_uri.or(redirect_uri) {
      return Ok(
        Redirect::to(&format!("{redirect_uri}?alert={msg}", msg = urlencode(MSG))).into_response(),
      );
    } else {
      Err(AuthError::Precondition("Unlinking requires email"))
    };
  };

  let unlink_oauth_claims = UnlinkOAuthTokenClaims::new(&user.id, TOKEN_TTL);
  let token = state
    .jwt()
    .encode(&unlink_oauth_claims)
    .map_err(|err| AuthError::Internal(err.into()))?;

  let email = Email::oauth_unlink_email(&state, &email, &token)
    .map_err(|err| AuthError::Internal(err.into()))?;
  email
    .send()
    .await
    .map_err(|err| AuthError::Internal(err.into()))?;

  if let Some(ref redirect) = redirect_uri {
    Ok(
      Redirect::to(&format!(
        "{redirect}?alert={msg}",
        msg = urlencode("Email verification sent")
      ))
      .into_response(),
    )
  } else {
    Ok((StatusCode::OK, "Email verification sent").into_response())
  }
}

#[derive(Debug, Default, Deserialize, ToSchema, TS)]
#[ts(export)]
pub struct UnlinkOAuthConfirmRequest {
  pub new_password: String,
  pub new_password_repeat: Option<String>,

  // The token claims round-tripped via email => auth-ui form => here.
  pub claims: String,

  #[serde(flatten)]
  pub params: UnlinkOAuthParams,
}

#[utoipa::path(
  post,
  path = "/oauth/unlink/update",
  tag = "auth",
  params(UnlinkOAuthParams),
  request_body = UnlinkOAuthConfirmRequest,
  responses(
    (status = 200, description = "Success, when redirect_uri is not present."),
    (status = 303, description = "Success, when redirect_uri is present."),
  )
)]
pub async fn unlink_oauth_confirm_handler(
  State(state): State<AppState>,
  Query(query): Query<UnlinkOAuthParams>,
  // user: User,
  Extension(HasRoot(has_root)): Extension<HasRoot>,
  either_request: Either<UnlinkOAuthConfirmRequest>,
) -> Result<Response, AuthError> {
  if state.demo_mode() {
    return Err(AuthError::BadRequest("Disallowed in demo"));
  }

  let (request, json) = match either_request {
    Either::Json(req) => (req, true),
    Either::Multipart(req, _) => (req, false),
    Either::Form(req) => (req, false),
  };

  let redirect_uri = validate_redirect(&state, query.redirect_uri.or(request.params.redirect_uri))?;
  let err_redirect_uri = validate_redirect(
    &state,
    query.err_redirect_uri.or(request.params.err_redirect_uri),
  )?;

  let claims = UnlinkOAuthTokenClaims::from_unlink_oauth_token(state.jwt(), &request.claims)
    .map_err(|_err| AuthError::BadRequest("Invalid token"))?;

  let user_id = b64_to_uuid(&claims.sub).map_err(|_err| AuthError::BadRequest("Invalid sub"))?;

  if let Err(err) = validate_password_policy(
    &request.new_password,
    request
      .new_password_repeat
      .as_ref()
      .unwrap_or(&request.new_password),
    state.auth_options().password_options(),
  ) {
    if !json && let Some(redirect_uri) = err_redirect_uri.or(redirect_uri) {
      return Ok(
        Redirect::to(&format!(
          "{redirect_uri}?alert={msg}",
          msg = urlencode(&err.to_string())
        ))
        .into_response(),
      );
    }
    return Err(err);
  }

  let db_user = user_by_id(&state, &user_id).await?;
  if db_user.provider_id == 0 {
    return Err(AuthError::Precondition(
      "Not an OAuth user. Use change-password to reset your password.",
    ));
  }

  let new_password_hash = hash_password(request.new_password).await?;

  const QUERY: &str = formatcp!(
    "\
      UPDATE \"{USER_TABLE}\" SET \
        password_hash = :new_password_hash, \
        provider_id = 0, \
        provider_user_id = NULL, \
        provider_avatar_url = NULL \
      WHERE  \
        id = :user_id \
    "
  );

  let rows_affected = state
    .user_conn()
    .execute(
      QUERY,
      named_params! {
        ":user_id": user_id.into_bytes(),
        ":new_password_hash": new_password_hash,
      },
    )
    .await?;

  return match rows_affected {
    0 => {
      // Stale tokens for deleted user?
      const MSG: &str = "user not found";
      if !json && let Some(redirect_uri) = err_redirect_uri.or(redirect_uri) {
        Ok(
          Redirect::to(&format!("{redirect_uri}?alert={msg}", msg = urlencode(MSG)))
            .into_response(),
        )
      } else {
        Err(AuthError::NotFound)
      }
    }
    1 => {
      if let Some(ref redirect) = redirect_uri {
        Ok(
          Redirect::to(&format!(
            "{redirect}?alert={msg}",
            msg = urlencode("account unlinked")
          ))
          .into_response(),
        )
      } else if has_root {
        Ok(Redirect::to("/").into_response())
      } else {
        Ok((StatusCode::OK, "account unlinked").into_response())
      }
    }
    _ => panic!("multiple users affected: {rows_affected}: broken query?"),
  };
}

const TOKEN_TTL: Duration = Duration::minutes(60);

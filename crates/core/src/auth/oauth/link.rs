use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use chrono::Duration;
use const_format::formatcp;
use oauth2::{CsrfToken, PkceCodeChallenge, Scope};
use serde::Deserialize;
use tower_cookies::Cookies;
use trailbase_sqlite::named_params;
use ts_rs::TS;
use utoipa::{IntoParams, ToSchema};

use crate::app_state::AppState;
use crate::auth::oauth::state::OAuthStateClaims;
use crate::auth::options::OAuthEntry;
use crate::auth::password::{check_user_password, hash_password, validate_password_policy};
use crate::auth::util::{SameSite, new_cookie, user_by_id, validate_redirect};
use crate::auth::{AuthError, User};
use crate::config::proto;
use crate::constants::{COOKIE_OAUTH_STATE, USER_TABLE};
use crate::extract::Either;
use crate::util::{urlencode, uuid_to_b64};

#[derive(Debug, Default, Deserialize, IntoParams, ToSchema, TS)]
pub(crate) struct LinkOAuthParams {
  /// Success (and error if err_redirect_uri not present) redirect target for non-JSON requests.
  pub redirect_uri: Option<String>,
  /// Error redirect target for non-JSON requests.
  pub err_redirect_uri: Option<String>,
}

#[derive(Debug, Default, Deserialize, ToSchema, TS)]
#[ts(export)]
pub struct LinkOAuthRequest {
  /// Name of the to-be-linked provider.
  pub provider: String,

  /// We require the old-password.
  pub old_password: Option<String>,

  #[serde(flatten)]
  pub params: LinkOAuthParams,
}

/// Link an OAuth account to an existing "password" account.
#[utoipa::path(
  post,
  path = "/oauth/link",
  tag = "auth",
  params(LinkOAuthParams),
  request_body = LinkOAuthRequest,
  responses(
    (status = 200, description = "Success, when redirect_uri not present."),
    (status = 303, description = "Success, when redirect_uri present."),
  )
)]
pub async fn link_oauth_handler(
  State(state): State<AppState>,
  Query(query): Query<LinkOAuthParams>,
  user: User,
  cookies: Cookies,
  either_request: Either<LinkOAuthRequest>,
) -> Result<Redirect, AuthError> {
  if state.demo_mode() {
    return Err(AuthError::BadRequest("Disallowed in demo"));
  }

  let (request, json) = match either_request {
    Either::Json(req) => (req, true),
    Either::Multipart(req, _) => (req, false),
    Either::Form(req) => (req, false),
  };

  let auth_options = state.auth_options();
  let Some(OAuthEntry {
    provider,
    client: oauth_client,
    ..
  }) = auth_options.lookup_oauth_provider(&request.provider)
  else {
    return Err(AuthError::OAuthProviderNotFound);
  };

  let redirect_uri = validate_redirect(&state, query.redirect_uri.or(request.params.redirect_uri))?;
  let err_redirect_uri = validate_redirect(
    &state,
    query.err_redirect_uri.or(request.params.err_redirect_uri),
  )?;

  let db_user = user_by_id(&state, &user.id).await?;
  if db_user.provider_id > 0 && db_user.provider_id == provider.provider() as i64 {
    // User is already an OAuth account and wants to relink.
    //
    // QUESTION: Should we allow re-linking with the same OAuth provider? There isn't really a
    // strong reason not to but also not sure what the user-case would be :shrug:.
    return Err(AuthError::Precondition(
      "relinking with the same provider not supported",
    ));
  }

  // Validate old password (unless the user is an OAuth user already and wants to relink).
  if db_user.password_hash.is_some() {
    let Some(old_password) = request.old_password else {
      return Err(AuthError::BadRequest("missing `old_password`"));
    };

    // TODO: It would probably be good practice to check TOTP as well for users of multi-factor
    // auth.
    if let Err(_err) = check_user_password(&db_user, old_password).await {
      const MSG: &str = "invalid `old_password`";
      if !json && let Some(redirect_uri) = err_redirect_uri.or(redirect_uri) {
        return Ok(Redirect::to(&format!(
          "{redirect_uri}?alert={msg}",
          msg = urlencode(MSG)
        )));
      }
      return Err(AuthError::BadRequest(MSG));
    };
  }

  let user_identifier = state
    .access_config(|c| c.auth.user_identifier)
    .and_then(|ui| ui.try_into().ok())
    .unwrap_or(proto::UserIdentifier::Undefined);

  // Also use PKCE between TrailBase and the external auth provider. Is is independent from PKCE
  // between the client and TrailBase.
  let (server_pkce_code_challenge, server_pkce_code_verifier) =
    PkceCodeChallenge::new_random_sha256();

  let (authorize_url, csrf_state) = oauth_client
    .authorize_url(CsrfToken::new_random)
    .add_scopes(
      provider
        .oauth_scopes(user_identifier)
        .into_iter()
        .map(Scope::new),
    )
    .set_pkce_challenge(server_pkce_code_challenge)
    .url();

  let oauth_state = OAuthStateClaims {
    // Set short-lived CSRF and PkceCodeVerifier cookies for the callback.
    exp: (chrono::Utc::now() + STATE_TTL).timestamp(),
    csrf_secret: csrf_state.secret().to_string(),
    pkce_code_verifier: server_pkce_code_verifier.secret().to_string(),
    redirect_uri,
    response_type: None,
    user_pkce_code_challenge: None,
    tenant: user.tenant.as_ref().map(|t| uuid_to_b64(&t.id)),
    user: Some(uuid_to_b64(&user.id)),
  };

  cookies.add(new_cookie(
    &state,
    COOKIE_OAUTH_STATE,
    // Encoding as JWT token for tamper proofing. This doesn't encrypt anything but merely adds a
    // signature. None of the state handed to the user needs to be hidden from the user.
    state
      .jwt()
      .encode(&oauth_state)
      .map_err(|err| AuthError::Internal(err.into()))?,
    Duration::minutes(5),
    // NOTE: we need cookie to be included when redirected back from oauth provider, thus:
    SameSite::None,
  ));

  Ok(Redirect::to(authorize_url.as_str()))
}

type UnlinkOAuthParams = LinkOAuthParams;

#[derive(Debug, Default, Deserialize, ToSchema, TS)]
#[ts(export)]
pub struct UnlinkOAuthRequest {
  pub new_password: String,
  pub new_password_repeat: Option<String>,

  #[serde(flatten)]
  pub params: UnlinkOAuthParams,
}

/// Unlink an OAuth account and turn it into a password-based account.
#[utoipa::path(
  post,
  path = "/oauth/unlink",
  tag = "auth",
  params(UnlinkOAuthParams),
  request_body = UnlinkOAuthRequest,
  responses(
    (status = 200, description = "Success, when redirect_uri not present."),
    (status = 303, description = "Success, when redirect_uri present."),
  )
)]
pub async fn unlink_oauth_handler(
  State(state): State<AppState>,
  Query(query): Query<UnlinkOAuthParams>,
  user: User,
  either_request: Either<UnlinkOAuthRequest>,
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

  let db_user = user_by_id(&state, &user.id).await?;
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

  // FIXME: We need to turn this into a 2-step process: request unlink + JWT email => unlink.
  // Otherwise w/o an old-password to validate against, a stolen token would be enough to capture a
  // users account, i.e. change the password making it inaccessible and unrecoverable for the owner.
  let rows_affected = state
    .user_conn()
    .execute(
      QUERY,
      named_params! {
        ":user_id": user.id.into_bytes(),
        ":new_password_hash": new_password_hash,
      },
    )
    .await?;

  return match rows_affected {
    0 => {
      // Stale tokens for deleted user?
      Err(AuthError::NotFound)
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
      } else {
        Ok((StatusCode::OK, "account unlinked").into_response())
      }
    }
    _ => panic!("multiple users affected: {rows_affected}: broken query?"),
  };
}

const STATE_TTL: Duration = Duration::minutes(5);

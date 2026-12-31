use axum::Json;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use chrono::Duration;
use oauth2::{CsrfToken, PkceCodeChallenge, Scope};
use serde::{Deserialize, Serialize};
use tower_cookies::Cookies;
use ts_rs::TS;
use utoipa::{IntoParams, ToSchema};

use crate::app_state::AppState;
use crate::auth::oauth::state::OAuthStateClaims;
use crate::auth::options::OAuthEntry;
use crate::auth::password::check_user_password;
use crate::auth::util::{SameSite, new_cookie, user_by_id, validate_redirect};
use crate::auth::{AuthError, User};
use crate::config::proto;
use crate::constants::COOKIE_OAUTH_STATE;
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
  pub old_password: String,

  #[serde(flatten)]
  pub params: LinkOAuthParams,
}

#[derive(Debug, Serialize, Deserialize, ToSchema, TS)]
#[ts(export)]
pub struct LinkOAuthResponse {
  /// External OAuth provider authorization URL to navigate the browser to.
  pub authorize_url: String,
}

/// Link an OAuth account to an existing "password" account.
#[utoipa::path(
  post,
  path = "/oauth/link",
  tag = "auth",
  params(LinkOAuthParams),
  request_body = LinkOAuthRequest,
  responses(
    (status = 200, description = "Success for JSON requests: returns external provider authorization URL.", body = LinkOAuthResponse),
    (status = 303, description = "Success for form requests: redirects to external provider authorization URL."),
  )
)]
pub async fn link_oauth_handler(
  State(state): State<AppState>,
  Query(query): Query<LinkOAuthParams>,
  user: User,
  cookies: Cookies,
  either_request: Either<LinkOAuthRequest>,
) -> Result<Response, AuthError> {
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
    log::debug!("Oauth provider '{}' not found", request.provider);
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

  if db_user.password_hash.is_none() || db_user.provider_id > 0 {
    // NOTE: We cannot easily support direct re-linking of an OAuth account with anohter OAuth
    // account. Otherwise, stolen tokens could lead to an account take-over locking out the
    // actual owner. We rely on old-password as a "second factor".
    return Err(AuthError::Precondition(
      "OAuth accounts cannot be linked with another OAuth provider. Unlink first.",
    ));
  }

  // Validate old password.
  //
  // TODO: It would probably be good practice to check TOTP as well for users of multi-factor
  // auth.
  if let Err(_err) = check_user_password(&db_user, request.old_password).await {
    const MSG: &str = "invalid `old_password`";
    return if !json && let Some(redirect_uri) = err_redirect_uri.or(redirect_uri) {
      Ok(Redirect::to(&format!("{redirect_uri}?alert={msg}", msg = urlencode(MSG))).into_response())
    } else {
      Err(AuthError::BadRequest(MSG))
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

  return if json {
    Ok(
      Json(LinkOAuthResponse {
        authorize_url: authorize_url.into(),
      })
      .into_response(),
    )
  } else {
    Ok(Redirect::to(authorize_url.as_str()).into_response())
  };
}

const STATE_TTL: Duration = Duration::minutes(5);

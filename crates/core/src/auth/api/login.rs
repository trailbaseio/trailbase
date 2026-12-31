use axum::extract::{Extension, Json, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use chrono::{Duration, Utc};
use const_format::formatcp;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;
use tower_cookies::Cookies;
use trailbase_sqlite::params;
use ts_rs::TS;
use utoipa::ToSchema;

use crate::app_state::AppState;
use crate::auth::api::totp::new_totp;
use crate::auth::jwt::PendingAuthTokenClaims;
use crate::auth::login_params::{
  LoginInputParams, LoginParams, TenantIdentifier, build_and_validate_input_params,
};
use crate::auth::password::{check_user_password, sleep_for_password_check_equivalent};
use crate::auth::tokens::{FreshTokens, mint_new_tokens};
use crate::auth::user::DbUser;
use crate::auth::util::{
  SameSite, get_tenant_id_by_name, new_cookie, remove_cookie, user_by_email, user_by_id,
  user_by_username, validate_and_normalize_email_address, validate_and_normalize_username,
};
use crate::auth::{AuthError, HasRoot};
use crate::constants::{
  AUTHORIZATION_CODE_TABLE, COOKIE_AUTH_TOKEN, COOKIE_REFRESH_TOKEN,
  DEFAULT_AUTHORIZATION_CODE_TTL, DEFAULT_MFA_TOKEN_TTL, VERIFICATION_CODE_LENGTH,
};
use crate::extract::Either;
use crate::rand::random_alphanumeric;
use crate::util::urlencode;

#[derive(Debug, Deserialize, TS, ToSchema)]
#[serde(untagged)]
#[ts(export)]
pub enum LoginRequest {
  EmailOrUsername {
    email_or_username: String,
    password: String,

    #[serde(flatten)]
    params: LoginInputParams,
  },
  // QUESTION: Should we remove the options below in favor of always deriving it?
  Email {
    email: String,
    password: String,

    #[serde(flatten)]
    params: LoginInputParams,
  },
  Username {
    username: String,
    password: String,

    #[serde(flatten)]
    params: LoginInputParams,
  },
}

enum UserIdentifier {
  Email(String),
  Username(String),
}

#[derive(Debug, Serialize, Deserialize, TS, ToSchema)]
#[ts(export)]
pub struct LoginResponse {
  pub auth_token: String,
  pub refresh_token: Option<String>,
  pub csrf_token: String,
}

#[derive(Debug, Serialize, Deserialize, TS, ToSchema)]
#[ts(export)]
pub struct MfaTokenResponse {
  pub mfa_token: String,
}

/// Log in users by email and password.
#[utoipa::path(
  post,
  path = "/login",
  tag= "auth",
  params(LoginInputParams),
  request_body = LoginRequest,
  responses(
    (status = 200, description = "Auth, refresh & CSRF tokens.", body = LoginResponse),
    (status = 303, description = "Form Fail OR Auth, refresh & CSRF tokens via cookies."),
    (status = 401, description = "Unauthorized"),
    (status = 403, description = "Forbidden, when login succeeded but MFA is needed.", body = MfaTokenResponse),
  )
)]
pub(crate) async fn login_handler(
  State(state): State<AppState>,
  Query(query_login_input): Query<LoginInputParams>,
  Extension(HasRoot(has_root)): Extension<HasRoot>,
  cookies: Cookies,
  either_request: Either<LoginRequest>,
) -> Result<Response, AuthError> {
  let (request, json) = match either_request {
    Either::Json(req) => (req, true),
    Either::Form(req) => (req, false),
    Either::Multipart(req, _) => (req, false),
  };

  // Validate inputs.
  let (user_identifier, password, params) = match request {
    LoginRequest::EmailOrUsername {
      email_or_username,
      password,
      params,
    } => {
      if email_or_username.contains('@') {
        (
          UserIdentifier::Email(validate_and_normalize_email_address(&email_or_username)?),
          password,
          params,
        )
      } else {
        (
          UserIdentifier::Username(validate_and_normalize_username(&email_or_username)?),
          password,
          params,
        )
      }
    }
    LoginRequest::Email {
      email,
      password,
      params,
    } => (
      UserIdentifier::Email(validate_and_normalize_email_address(&email)?),
      password,
      params,
    ),
    LoginRequest::Username {
      username,
      password,
      params,
    } => (
      UserIdentifier::Username(validate_and_normalize_username(&username)?),
      password,
      params,
    ),
  };

  let login_params = build_and_validate_input_params(
    &state,
    // NOTE: Merge form and query input but prioritize explicit query parameters over hidden form
    // inputs etc.
    query_login_input.merge(LoginInputParams {
      redirect_uri: params.redirect_uri.clone(),
      mfa_redirect_uri: params.mfa_redirect_uri.clone(),
      response_type: params.response_type,
      pkce_code_challenge: params.pkce_code_challenge,
      tenant: params.tenant,
    }),
  )?;

  let rate_limit_id = match &user_identifier {
    UserIdentifier::Email(email) => email.to_lowercase(),
    UserIdentifier::Username(username) => username.clone(),
  };

  if !state.demo_mode() {
    // NOTE: This may also prevent valid logins from passing, i.e. someone could DoS a valid
    // account. We rely on generic auth-router-wide rate limiting for DoS protection.
    let attempts = FAILED_LOGIN_ATTEMPTS.get(&rate_limit_id).unwrap_or(0);
    if attempts > FAILED_LOGIN_RATE_LIMIT {
      return Err(AuthError::TooManyRequests);
    }
  }

  // Check credentials.
  let db_user = match check_credentials(&state, user_identifier, password).await {
    Err(err) => {
      let attempts = FAILED_LOGIN_ATTEMPTS.get(&rate_limit_id).unwrap_or(0);
      FAILED_LOGIN_ATTEMPTS.insert(rate_limit_id, attempts + 1);

      if !json && let Some(redirect_uri) = params.redirect_uri.as_deref() {
        return Ok(auth_error_to_response(err, &cookies, Some(redirect_uri)));
      }

      return Err(err);
    }
    Ok(db_user) => db_user,
  };

  // Does the user require multi-factor auth (MFA)?
  if db_user.totp_secret.is_some() {
    let mfa_token = state
      .jwt()
      .encode(&PendingAuthTokenClaims::new(
        db_user.uuid(),
        DEFAULT_MFA_TOKEN_TTL,
      ))
      .map_err(|err| AuthError::Internal(err.into()))?;

    if json {
      return Ok((StatusCode::FORBIDDEN, Json(MfaTokenResponse { mfa_token })).into_response());
    } else {
      let Some(mfa_redirect) = params.mfa_redirect_uri else {
        return Err(AuthError::BadRequest("?mfa_redirect required"));
      };

      return Ok(Redirect::to(&format!("{mfa_redirect}?mfa_token={mfa_token}")).into_response());
    }
  }

  // Otherwise build auth token or authorization code responses.
  return match login_params {
    // Auth-token flow.
    LoginParams::Password {
      redirect_uri,
      tenant,
    } => {
      let tenant: Option<uuid::Uuid> = match tenant {
        Some(TenantIdentifier::Id(id)) => Some(id),
        Some(TenantIdentifier::Name(name)) => {
          Some(get_tenant_id_by_name(state.user_conn(), name).await?)
        }
        None => None,
      };

      build_auth_token_flow_response(
        &state,
        db_user,
        tenant,
        &cookies,
        redirect_uri,
        json,
        has_root,
      )
      .await
    }
    // Authorization-code flow.
    LoginParams::AuthorizationCodeFlowWithPkce {
      redirect_uri,
      pkce_code_challenge,
      tenant,
    } => {
      let tenant: Option<uuid::Uuid> = match tenant {
        Some(TenantIdentifier::Id(id)) => Some(id),
        Some(TenantIdentifier::Name(name)) => {
          Some(get_tenant_id_by_name(state.user_conn(), name).await?)
        }
        None => None,
      };

      build_authorization_code_flow_and_pkce_response(
        &state,
        &db_user,
        tenant,
        redirect_uri,
        pkce_code_challenge,
      )
      .await
    }
  };
}

async fn check_credentials(
  state: &AppState,
  id: UserIdentifier,
  password: String,
) -> Result<DbUser, AuthError> {
  let maybe_db_user = match id {
    UserIdentifier::Email(normalized_email) => user_by_email(state, &normalized_email).await,
    UserIdentifier::Username(username) => user_by_username(state, &username).await,
  };

  let db_user = match maybe_db_user {
    Ok(db_user) => db_user,
    Err(_err) => {
      // To avoid leaking account presence w/o burning cycles, we have to wait here for a roughly
      // check equivalent amount of time. We don't just hash nonsense because hashing is quite
      // expensive: tens of milliseconds for release builds and hundreds for debug builds.
      sleep_for_password_check_equivalent().await;

      // Don't let the error code reveal account pressence either.
      return Err(AuthError::Unauthorized);
    }
  };

  check_user_password(&db_user, password).await?;

  return Ok(db_user);
}

/// Log users in with (email, password). On success return tokens (json-case) or set cookies and
/// redirect.
///
/// This is the simplest case, i.e. a client calls `/_/auth/login` directly with user credentials
/// to log in and retrieve tokens. This works for well for password-based login and custom auth
/// UIs.
/// This is also what the built-in auth UI uses by default to pass tokens as cookies. However, the
/// cookie-based approach only works for web-apps hosted with the same origin like the admin UI.
/// Otherwise, the cookies will be inaccessible and the "authentication code" flow below is needed
/// to get the tokens to your app.
pub(crate) async fn build_auth_token_flow_response_with_ttl(
  state: &AppState,
  db_user: DbUser,
  tenant_id: Option<uuid::Uuid>,
  cookies: &Cookies,
  redirect: Option<String>,
  is_json: bool,
  has_root: bool,
  auth_and_refresh_token_ttl: Option<(Duration, Duration)>,
) -> Result<Response, AuthError> {
  let build_new_tokens = async || -> Result<(String, FreshTokens), AuthError> {
    let fresh_tokens =
      mint_new_tokens(state, &db_user, tenant_id, auth_and_refresh_token_ttl).await?;

    let auth_token = state
      .jwt()
      .encode(&fresh_tokens.auth_token_claims.0)
      .map_err(|err| AuthError::Internal(err.into()))?;

    return Ok((auth_token, fresh_tokens));
  };

  return match build_new_tokens().await {
    Ok((auth_token, fresh_tokens)) if is_json => {
      let FreshTokens {
        auth_token_claims: (auth_token_claims, _),
        refresh_token,
      } = fresh_tokens;

      Ok(
        Json(LoginResponse {
          auth_token,
          refresh_token: refresh_token.map(|(token, _ttl)| token),
          csrf_token: auth_token_claims.csrf_token.into_string(),
        })
        .into_response(),
      )
    }
    Ok((auth_token, fresh_tokens)) => {
      let FreshTokens {
        auth_token_claims: (_, auth_token_ttl),
        refresh_token,
      } = fresh_tokens;

      cookies.add(new_cookie(
        state,
        COOKIE_AUTH_TOKEN,
        auth_token,
        auth_token_ttl,
        SameSite::Strict,
      ));

      if let Some((refresh_token, ttl)) = refresh_token {
        cookies.add(new_cookie(
          state,
          COOKIE_REFRESH_TOKEN,
          refresh_token,
          ttl,
          SameSite::Strict,
        ));
      }

      if let Some(ref redirect) = redirect {
        Ok(Redirect::to(redirect).into_response())
      } else if has_root {
        Ok(Redirect::to("/").into_response())
      } else {
        Ok((StatusCode::OK, "logged in").into_response())
      }
    }
    Err(err) if is_json => Err(err),
    Err(err) => Ok(auth_error_to_response(err, cookies, redirect.as_deref())),
  };
}

pub(crate) async fn build_auth_token_flow_response(
  state: &AppState,
  db_user: DbUser,
  tenant_id: Option<uuid::Uuid>,
  cookies: &Cookies,
  redirect: Option<String>,
  is_json: bool,
  has_root: bool,
) -> Result<Response, AuthError> {
  return build_auth_token_flow_response_with_ttl(
    state, db_user, tenant_id, cookies, redirect, is_json, has_root, None,
  )
  .await;
}

/// Password-based login using "authentication code flow" and required Proof-Key-for-Key-Exchange
/// (PKCE) (RFC7636).
///
/// Whenever a web auth UI is used (TrailBase's or an external OAuth provider's) the question
/// becomes how to get the tokens to the application? - especially if it's not a web app or it is
/// served from a different origin...
/// The "authentication code flow" answers this question with: upon successful sign-in, redirect
/// the user to a registered callback address: `<callback>?code=<auth_code>`.
/// Native client-side applications or SPAs can achieve this by registering a callback with a
/// custom scheme, e.g. "my-app://callback" and awaiting the `auth_code`.
///
/// Tokens can be lengthy, thus sending them as a query parameter is brittle (and interceptable).
/// The "authentication code flow" therefore uses an intermediary `auth_code`, which can
/// subsequently be exchanged (typically together with another secret) by calling an token exchange
/// HTTP endpoint from the client directly (here `/api/auth/v1/token`).
///
/// PKCE is an elegant protocol to establish the additional secret that is send alongside the auth
/// code w/o baking a secret into the client app (i.e. not really a secret), while protecting
/// against man-in-the-middle attacks by a malicious or infected browser/Webview. TrailBase
/// therefore **requires** PKCE when using "authentication code flow".
///
/// An example using the two-step "authentication code flow" with PKCE can be found in
/// `/examples/blog/flutter`.
async fn build_authorization_code_flow_and_pkce_response(
  state: &AppState,
  db_user: &DbUser,
  tenant_id: Option<uuid::Uuid>,
  redirect: String,
  pkce_code_challenge: String,
) -> Result<Response, AuthError> {
  // We generate a random code for the auth_code flow.
  let authorization_code = random_alphanumeric(VERIFICATION_CODE_LENGTH);

  const QUERY: &str = formatcp!(
    "\
      INSERT INTO \
        '{AUTHORIZATION_CODE_TABLE}' (user, tenant, authorization_code, pkce_code_challenge, expires) \
      VALUES \
        ($1, $2, $3, $4, $5)
    "
  );

  let rows_affected = state
    .session_conn()
    .execute(
      QUERY,
      params!(
        db_user.id,
        tenant_id.map(|uuid| uuid.into_bytes()),
        authorization_code.clone(),
        pkce_code_challenge,
        (Utc::now() + DEFAULT_AUTHORIZATION_CODE_TTL).timestamp(),
      ),
    )
    .await?;

  return match rows_affected {
    0 => Err(AuthError::BadRequest("invalid user")),
    1 => Ok(Redirect::to(&format!("{redirect}?code={authorization_code}")).into_response()),
    _ => {
      panic!("code challenge update affected multiple users: {rows_affected}");
    }
  };
}

#[derive(Debug, Default, Deserialize, TS, ToSchema)]
#[ts(export)]
pub struct LoginMfaRequest {
  pub mfa_token: String,
  pub totp: Option<String>,

  #[serde(flatten)]
  pub params: LoginInputParams,
}

/// Log in users by email and password.
#[utoipa::path(
  post,
  path = "/login_mfa",
  tag= "auth",
  params(LoginInputParams),
  request_body = LoginMfaRequest,
  responses(
    (status = 200, description = "Auth & refresh tokens.", body = LoginResponse)
  )
)]
pub(crate) async fn login_mfa_handler(
  State(state): State<AppState>,
  Query(query_login_input): Query<LoginInputParams>,
  Extension(HasRoot(has_root)): Extension<HasRoot>,
  cookies: Cookies,
  either_request: Either<LoginMfaRequest>,
) -> Result<Response, AuthError> {
  let (
    LoginMfaRequest {
      mfa_token,
      totp,
      params:
        LoginInputParams {
          response_type,
          pkce_code_challenge,
          redirect_uri,
          mfa_redirect_uri,
          tenant,
        },
    },
    json,
  ) = match either_request {
    Either::Json(req) => (req, true),
    Either::Form(req) => (req, false),
    Either::Multipart(req, _) => (req, false),
  };

  let Some(user_totp) = totp else {
    return Err(AuthError::BadRequest("TOTP missing"));
  };

  // Validate input params.
  let params = build_and_validate_input_params(
    &state,
    // NOTE: Merge form and query input but prioritize explicit query parameters over hidden form
    // inputs etc.
    query_login_input.merge(LoginInputParams {
      redirect_uri: redirect_uri.clone(),
      mfa_redirect_uri: mfa_redirect_uri.clone(),
      response_type,
      pkce_code_challenge,
      tenant,
    }),
  )?;

  let PendingAuthTokenClaims { sub, .. } =
    PendingAuthTokenClaims::from_pending_auth_token(state.jwt(), &mfa_token)
      .map_err(|_err| AuthError::Unauthorized)?;

  let attempts = MFA_LOGIN_ATTEMPTS.get(&sub).unwrap_or(0);
  if attempts > MFA_RATE_LIMIT {
    return Err(AuthError::TooManyRequests);
  }

  // Check credentials.
  let db_user: DbUser = user_by_id(
    &state,
    &crate::util::b64_to_uuid(&sub).map_err(|_err| AuthError::Unauthorized)?,
  )
  .await
  .map_err(|_| {
    // Don't leak if user wasn't found or password was wrong.
    return AuthError::Unauthorized;
  })?;

  let Some(totp_secret) = &db_user.totp_secret else {
    return Err(AuthError::FailedDependency("TOTP not enabled".into()));
  };

  let totp = new_totp(
    &totp_rs::Secret::try_from_base32(totp_secret)
      .map_err(|err| AuthError::Internal(err.into()))?,
    None,
    None,
  )?;
  if totp.check_current(&user_totp).is_none() {
    let attempts = MFA_LOGIN_ATTEMPTS.get(&sub).unwrap_or(0);
    MFA_LOGIN_ATTEMPTS.insert(sub, attempts + 1);

    return Err(AuthError::Unauthorized);
  }

  // Otherwise build auth token or authorization code responses.
  return match params {
    // Auth-token flow.
    LoginParams::Password {
      redirect_uri,
      tenant,
    } => {
      let tenant: Option<uuid::Uuid> = match tenant {
        Some(TenantIdentifier::Id(id)) => Some(id),
        Some(TenantIdentifier::Name(name)) => {
          Some(get_tenant_id_by_name(state.user_conn(), name).await?)
        }
        None => None,
      };

      build_auth_token_flow_response(
        &state,
        db_user,
        tenant,
        &cookies,
        redirect_uri,
        json,
        has_root,
      )
      .await
    }
    // Authorization-code flow.
    LoginParams::AuthorizationCodeFlowWithPkce {
      redirect_uri,
      pkce_code_challenge,
      tenant,
    } => {
      let tenant: Option<uuid::Uuid> = match tenant {
        Some(TenantIdentifier::Id(id)) => Some(id),
        Some(TenantIdentifier::Name(name)) => {
          Some(get_tenant_id_by_name(state.user_conn(), name).await?)
        }
        None => None,
      };

      build_authorization_code_flow_and_pkce_response(
        &state,
        &db_user,
        tenant,
        redirect_uri,
        pkce_code_challenge,
      )
      .await
    }
  };
}

fn auth_error_to_response(err: AuthError, cookies: &Cookies, redirect: Option<&str>) -> Response {
  let err_response: Response = err.into_response();
  let status = err_response.status();

  if !status.is_client_error() {
    // We also want to unset existing cookies.
    remove_cookie(cookies, COOKIE_AUTH_TOKEN);
    remove_cookie(cookies, COOKIE_REFRESH_TOKEN);
  }

  if let Some(redirect) = redirect {
    return Redirect::to(&format!(
      "{redirect}?alert={msg}",
      msg = urlencode(&format!("Login Failed: {status}")),
    ))
    .into_response();
  }

  return err_response;
}

const FAILED_LOGIN_RATE_LIMIT: usize = 3;

static FAILED_LOGIN_ATTEMPTS: LazyLock<mini_moka::sync::Cache<String, usize>> =
  LazyLock::new(|| {
    mini_moka::sync::Cache::builder()
      .time_to_live(std::time::Duration::from_secs(60))
      .max_capacity(1024)
      .build()
  });

const MFA_RATE_LIMIT: usize = 3;

static MFA_LOGIN_ATTEMPTS: LazyLock<mini_moka::sync::Cache<String, usize>> = LazyLock::new(|| {
  mini_moka::sync::Cache::builder()
    .time_to_live(std::time::Duration::from_mins(5))
    .max_capacity(1024)
    .build()
});

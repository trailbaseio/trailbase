use axum::extract::{Extension, Form, Json, Path, Query, State};
use axum::response::{IntoResponse, Redirect};
use axum::routing::{Router, get, post};
use axum_test::{TestServer, TestServerConfig};
use base64::prelude::*;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::HashMap;
use tower_cookies::{CookieManagerLayer, Cookies, cookie::SameSite};
use uuid::Uuid;

use crate::api::AuthTokenClaims;
use crate::app_state::{AppState, TestStateOptions, test_state};
use crate::auth::api::token::{
  AuthCodeToTokenRequest, TokenResponse as TokenHandlerResponse, auth_code_to_token_handler,
};
use crate::auth::login_params::{LoginInputParams, ResponseType};
use crate::auth::oauth::link::{
  LinkOAuthParams, LinkOAuthRequest, LinkOAuthResponse, link_oauth_handler,
};
use crate::auth::oauth::providers::test::{TestOAuthProvider, TestUser};
use crate::auth::oauth::state::OAuthStateClaims;
use crate::auth::oauth::unlink::{
  UnlinkOAuthConfirmRequest, UnlinkOAuthParams, unlink_oauth_confirm_handler,
  unlink_oauth_request_handler,
};
use crate::auth::oauth::{callback, list_providers, login};
use crate::auth::user::DbUser;
use crate::auth::util::derive_pkce_code_challenge;
use crate::auth::{AuthError, HasRoot};
use crate::config::proto;
use crate::constants::{
  AUTH_API_PATH, COOKIE_AUTH_TOKEN, COOKIE_OAUTH_STATE, COOKIE_REFRESH_TOKEN, SESSION_TABLE,
  USER_TABLE,
};
use crate::extract::Either;

#[derive(Debug, Deserialize, Serialize)]
struct AuthQuery {
  response_type: String,
  client_id: String,
  state: String,
  code_challenge: String,
  code_challenge_method: String,
  redirect_uri: String,
  scope: String,
}

#[derive(Debug, Deserialize, Serialize)]
struct TokenRequest {
  grant_type: String,
  code: String,
  code_verifier: String,
  redirect_uri: String,
}

#[derive(Debug, Deserialize, Serialize)]
struct TokenResponse {
  pub access_token: String,
  pub token_type: String,
  pub request: TokenRequest,
}

const EXTERNAL_USER_ID: &str = "ExternalUserId";
const EXTERNAL_USER_EMAIL: &str = "foo@bar.com";
const AUTH_PATH: &str = "/auth";
const TOKEN_PATH: &str = "/token";
const USER_INFO_PATH: &str = "/user";

fn setup_fake_oauth_server() -> TestServer {
  let app = Router::new()
    // AUTH endpoint takes: app info, desired auth flow (e.g. PKCE) and provides a redirect to the
    // provider's login form. Called by TB's /oauth/<provider>/login handler.
    .route(
      AUTH_PATH,
      get(|Query(query): Query<AuthQuery>| async {
        // Silly pipe-through. Just makes it easier to test the query arguments.
        return Json(query);
      }),
    )
    // TOKEN endpoint converts auth_code + PKCE_code_verifier into tokens. Called by TB's callback
    // handler to get external tokens and call the USER_INFO endpoint below.
    .route(
      TOKEN_PATH,
      post(|Form(req): Form<TokenRequest>| async move {
        Json(TokenResponse {
          access_token: "opaque_token".to_string(),
          token_type: "Bearer".to_string(),
          request: req,
        })
      }),
    )
    // USER_INFO endpoint provides user information given an autorized get request, e.g. tokens in
    // the cookies. Called by TB's /oauth/<provider>/callback.
    .route(
      USER_INFO_PATH,
      get(|| async {
        Json(TestUser {
          id: EXTERNAL_USER_ID.to_string(),
          email: EXTERNAL_USER_EMAIL.to_string(),
          verified: true,
        })
      }),
    );

  return TestServer::new_with_config(
    app,
    TestServerConfig {
      transport: Some(axum_test::Transport::HttpRandomPort),
      ..Default::default()
    },
  );
}

async fn setup_fake_oauth_server_and_state(site_url: &str) -> (TestServer, AppState) {
  let server = setup_fake_oauth_server();

  let state = test_state(Some(TestStateOptions {
    config: Some({
      let mut config = proto::Config::new_with_custom_defaults();
      config.server.site_url = Some(site_url.to_string());
      config.auth.oauth_providers = [(
        TestOAuthProvider::NAME.to_string(),
        proto::OAuthProviderConfig {
          client_id: Some("test_client_id".to_string()),
          client_secret: Some("test_client_secret".to_string()),
          provider_id: Some(proto::OAuthProviderId::Test as i32),
          // OIDC paths
          auth_url: Some(server.server_url(AUTH_PATH).unwrap().to_string()),
          token_url: Some(server.server_url(TOKEN_PATH).unwrap().to_string()),
          user_api_url: Some(server.server_url(USER_INFO_PATH).unwrap().to_string()),
          ..Default::default()
        },
      )]
      .into();
      config
    }),
    ..Default::default()
  }))
  .await
  .unwrap();

  // List OAuth providers and make sure our fake OIDC provider is in there.
  let auth_options = state.auth_options();
  let providers = auth_options.list_oauth_providers();
  assert_eq!(providers.len(), 1);
  assert_eq!(providers[0].name, TestOAuthProvider::NAME);

  let Json(response) = list_providers::list_configured_providers_handler(State(state.clone()))
    .await
    .unwrap();
  assert_eq!(response.providers.len(), 1);
  assert_eq!(response.providers[0].0, TestOAuthProvider::NAME);

  return (server, state);
}

#[tokio::test]
async fn test_oauth_login_flow_without_pkce() {
  let site_url = "https://bar.org";
  let (_server, state) = setup_fake_oauth_server_and_state(site_url).await;

  // Call TB's OAuth login handler, which will produce a redirect for users to get the external
  // auth provider's login form.
  let cookies = Cookies::default();
  let redirect_uri = format!("{site_url}/login-success-welcome");
  let external_redirect: Redirect = login::login_with_external_auth_provider(
    State(state.clone()),
    Path(TestOAuthProvider::NAME.to_string()),
    Query(LoginInputParams {
      redirect_uri: Some(redirect_uri.to_string()),
      mfa_redirect_uri: None,
      response_type: None,
      pkce_code_challenge: None,
      tenant: None,
    }),
    cookies.clone(),
  )
  .await
  .unwrap();

  // Extract ephemeral OAuth cookie state set by TB in login handler.
  let oauth_state: OAuthStateClaims = state
    .jwt()
    .decode(cookies.get(COOKIE_OAUTH_STATE).unwrap().value())
    .unwrap();

  // Call the fake server's auth endpoint.
  let (redirect_uri_external_login, referrer_policy) = get_redirect_location(external_redirect);
  assert_eq!(None, referrer_policy);
  let redirect_uri_external_login = redirect_uri_external_login.unwrap();
  // NOTE: The dummy implementation just pipes the input query params through. We could do the
  // following assertions equally on `redirect_uri_external_login`
  let redirect_uri_external_login_url = url::Url::parse(&redirect_uri_external_login).unwrap();
  let query_params: HashMap<Cow<'_, str>, Cow<'_, str>> =
    redirect_uri_external_login_url.query_pairs().collect();

  let auth_query: AuthQuery = reqwest::get(&redirect_uri_external_login)
    .await
    .unwrap()
    .json()
    .await
    .unwrap();

  assert_eq!(query_params.get("client_id").unwrap(), "test_client_id");
  assert_eq!(auth_query.client_id, "test_client_id");
  // NOTE: the response type is between TB and the external provider. Not between the user and TB.
  assert_eq!(auth_query.response_type, "code");
  assert_eq!(auth_query.state, oauth_state.csrf_secret);
  assert_eq!(
    auth_query.redirect_uri,
    format!(
      "{site_url}/{AUTH_API_PATH}/oauth/{}/callback",
      TestOAuthProvider::NAME
    )
  );
  assert_eq!(
    auth_query.code_challenge,
    derive_pkce_code_challenge(&oauth_state.pkce_code_verifier)
  );

  // Pretend to be the browser and call TB's OAuth callback handler.
  let internal_redirect = callback::callback_from_external_auth_provider_get(
    State(state.clone()),
    Path(TestOAuthProvider::NAME.to_string()),
    Extension(HasRoot(false)),
    cookies.clone(),
    Query(callback::CallbackQuery {
      state: auth_query.state.clone(),
      code: Some(auth_query.code_challenge.clone()),
      error: None,
    }),
  )
  .await
  .unwrap();

  let (location, referrer_policy) = get_redirect_location(internal_redirect);
  assert_eq!(location, Some(redirect_uri));
  assert_eq!(referrer_policy.as_deref(), Some("no-referrer"));

  // Check user exists.
  let db_user = DbUser::from_row(
    state
      .user_conn()
      .read_query_row(
        format!(
          "SELECT {columns} FROM {USER_TABLE} WHERE provider_user_id = $1",
          columns = DbUser::COLUMNS
        ),
        (EXTERNAL_USER_ID,),
      )
      .await
      .unwrap()
      .unwrap(),
  )
  .unwrap();
  assert_eq!(EXTERNAL_USER_EMAIL, db_user.email.as_deref().unwrap());

  // Is logged in.
  assert!(session_exists(&state, db_user.uuid()).await);

  // And we have tokens.
  let auth_token = cookies.get(COOKIE_AUTH_TOKEN).unwrap().value().to_string();
  let decoded_claims = state.jwt().decode::<AuthTokenClaims>(&auth_token).unwrap();
  assert_eq!(db_user.email.as_deref(), decoded_claims.email.as_deref());
  let refresh_token = cookies
    .get(COOKIE_REFRESH_TOKEN)
    .unwrap()
    .value()
    .to_string();
  assert!(!refresh_token.is_empty(), "{refresh_token}");
}

#[tokio::test]
async fn test_oauth_login_flow_with_pkce() {
  let site_url = "https://bar.org";
  let (_server, state) = setup_fake_oauth_server_and_state(site_url).await;

  // Call TB's OAuth login handler, which will produce a redirect for users to get the external
  // auth provider's login form.
  let cookies = Cookies::default();
  let redirect_uri = format!("{site_url}/login-success-welcome");
  let (pkce_code_challenge, pkce_code_verifier) = oauth2::PkceCodeChallenge::new_random_sha256();
  let external_redirect: Redirect = login::login_with_external_auth_provider(
    State(state.clone()),
    Path(TestOAuthProvider::NAME.to_string()),
    Query(LoginInputParams {
      redirect_uri: Some(redirect_uri.to_string()),
      mfa_redirect_uri: None,
      response_type: Some(ResponseType::Code),
      pkce_code_challenge: Some(pkce_code_challenge.as_str().to_string()),
      tenant: None,
    }),
    cookies.clone(),
  )
  .await
  .unwrap();

  // Extract ephemeral OAuth cookie state set by TB in login handler.
  let oauth_state: OAuthStateClaims = state
    .jwt()
    .decode(cookies.get(COOKIE_OAUTH_STATE).unwrap().value())
    .unwrap();

  // Call the fake server's auth endpoint.
  let (redirect_uri_external_login, referrer_policy) = get_redirect_location(external_redirect);
  let redirect_uri_external_login = redirect_uri_external_login.unwrap();
  assert_eq!(None, referrer_policy);
  // NOTE: The dummy implementation just pipes the input query params through. We could do the
  // following assertions equally on `redirect_uri_external_login`
  let redirect_uri_external_login_url = url::Url::parse(&redirect_uri_external_login).unwrap();
  let query_params: HashMap<Cow<'_, str>, Cow<'_, str>> =
    redirect_uri_external_login_url.query_pairs().collect();

  let auth_query: AuthQuery = reqwest::get(&redirect_uri_external_login)
    .await
    .unwrap()
    .json()
    .await
    .unwrap();

  assert_eq!(query_params.get("client_id").unwrap(), "test_client_id");
  assert_eq!(auth_query.client_id, "test_client_id");
  // NOTE: the response type is between TB and the external provider. Not between the user and TB.
  assert_eq!(auth_query.response_type, "code");
  assert_eq!(auth_query.state, oauth_state.csrf_secret);
  assert_eq!(
    auth_query.redirect_uri,
    format!(
      "{site_url}/{AUTH_API_PATH}/oauth/{}/callback",
      TestOAuthProvider::NAME
    )
  );
  assert_eq!(
    auth_query.code_challenge,
    derive_pkce_code_challenge(&oauth_state.pkce_code_verifier)
  );

  // Pretend to be the browser and call TB's OAuth callback handler.
  let internal_redirect = callback::callback_from_external_auth_provider_get(
    State(state.clone()),
    Path(TestOAuthProvider::NAME.to_string()),
    Extension(HasRoot(false)),
    cookies.clone(),
    Query(callback::CallbackQuery {
      state: auth_query.state.clone(),
      code: Some(auth_query.code_challenge.clone()),
      error: None,
    }),
  )
  .await
  .unwrap();

  let (location_str, referrer_policy) = get_redirect_location(internal_redirect);
  let location_str = location_str.unwrap();
  assert_eq!(referrer_policy.as_deref(), Some("no-referrer"));
  let location = url::Url::parse(&location_str).unwrap();
  assert!(location_str.starts_with(&format!("{redirect_uri}?code=")));

  let auth_code_re = Regex::new(r"^code=(.*)$").unwrap();
  let captures = auth_code_re.captures(&location.query().unwrap()).unwrap();
  let auth_code = captures.get(1).unwrap();
  assert!(!auth_code.is_empty());

  // Check user exists.
  let db_user = DbUser::from_row(
    state
      .user_conn()
      .read_query_row(
        format!(
          "SELECT {columns} FROM {USER_TABLE} WHERE provider_user_id = $1",
          columns = DbUser::COLUMNS
        ),
        (EXTERNAL_USER_ID,),
      )
      .await
      .unwrap()
      .unwrap(),
  )
  .unwrap();
  assert_eq!(EXTERNAL_USER_EMAIL, db_user.email.as_deref().unwrap());

  // And session does not yet exist before upgrading auth_code + verifier to tokens.
  assert!(!session_exists(&state, db_user.uuid()).await);

  // Upgrade to tokens, i.e. complete log-in.
  let Json(token_response): Json<TokenHandlerResponse> = auth_code_to_token_handler(
    State(state.clone()),
    Json(AuthCodeToTokenRequest {
      authorization_code: Some(auth_code.as_str().to_string()),
      pkce_code_verifier: Some(pkce_code_verifier.secret().to_string()),
    }),
  )
  .await
  .unwrap();

  // And check session exists.
  assert!(session_exists(&state, db_user.uuid()).await);

  assert!(token_response.refresh_token != "");
  assert!(token_response.csrf_token != "");

  let decoded_claims = state
    .jwt()
    .decode::<AuthTokenClaims>(&token_response.auth_token)
    .unwrap();
  assert_eq!(
    BASE64_URL_SAFE.decode(&decoded_claims.sub).unwrap(),
    db_user.uuid().into_bytes()
  );
  assert_eq!(
    EXTERNAL_USER_EMAIL,
    decoded_claims.email.as_deref().unwrap()
  );
}

#[tokio::test]
async fn test_apple_oauth_login_uses_form_post_response_mode() {
  // Apple's provider uses hardcoded appleid.apple.com URLs and no network requests are made:
  // we only inspect the generated redirect URL and the OAuth state cookie.
  let site_url = "https://bar.org";
  let state = test_state(Some(TestStateOptions {
    config: Some({
      let mut config = proto::Config::new_with_custom_defaults();
      config.server.site_url = Some(site_url.to_string());
      config.auth.oauth_providers = [(
        "apple".to_string(),
        proto::OAuthProviderConfig {
          client_id: Some("test_client_id".to_string()),
          client_secret: Some("test_client_secret".to_string()),
          provider_id: Some(proto::OAuthProviderId::Apple as i32),
          ..Default::default()
        },
      )]
      .into();
      config
    }),
    ..Default::default()
  }))
  .await
  .unwrap();

  // Call TB's OAuth login handler for Apple, which produces the redirect to Apple's
  // authorization endpoint.
  let cookies = Cookies::default();
  let redirect_uri = format!("{site_url}/login-success-welcome");
  let external_redirect: Redirect = login::login_with_external_auth_provider(
    State(state.clone()),
    Path("apple".to_string()),
    Query(LoginInputParams {
      redirect_uri: Some(redirect_uri),
      mfa_redirect_uri: None,
      response_type: None,
      pkce_code_challenge: None,
      tenant: None,
    }),
    cookies.clone(),
  )
  .await
  .unwrap();

  let (location, _) = get_redirect_location(external_redirect);
  let location = location.unwrap();

  let authorize_url = url::Url::parse(&location).unwrap();
  assert_eq!(authorize_url.host_str(), Some("appleid.apple.com"));
  assert_eq!(authorize_url.path(), "/auth/authorize");

  let query_params: HashMap<Cow<'_, str>, Cow<'_, str>> = authorize_url.query_pairs().collect();
  // Apple rejects authorization requests requesting user-info scopes without
  // `response_mode=form_post`.
  assert_eq!(query_params.get("response_mode").unwrap(), "form_post");
  assert_eq!(query_params.get("response_type").unwrap(), "code");
  assert_eq!(query_params.get("scope").unwrap(), "name email");
  assert_eq!(
    query_params.get("redirect_uri").unwrap(),
    format!("{site_url}/{AUTH_API_PATH}/oauth/apple/callback").as_str()
  );

  // The `state` sent to Apple must roundtrip the CSRF secret stored in the state cookie.
  let oauth_state: OAuthStateClaims = state
    .jwt()
    .decode(cookies.get(COOKIE_OAUTH_STATE).unwrap().value())
    .unwrap();
  assert_eq!(
    query_params.get("state").unwrap(),
    oauth_state.csrf_secret.as_str()
  );

  // The OAuth state cookie has to be attached to Apple's cross-site form POST callback
  // and thus requires SameSite=None.
  assert_eq!(
    cookies.get(COOKIE_OAUTH_STATE).unwrap().same_site(),
    Some(SameSite::None)
  );
  assert_eq!(
    cookies.get(COOKIE_OAUTH_STATE).unwrap().http_only(),
    Some(true)
  );
}

#[tokio::test]
async fn test_oauth_login_flow_with_form_post_callback() {
  let site_url = "https://bar.org";
  let (_server, state) = setup_fake_oauth_server_and_state(site_url).await;

  // Call TB's OAuth login handler, which will produce a redirect for users to get the external
  // auth provider's login form.
  let cookies = Cookies::default();
  let redirect_uri = format!("{site_url}/login-success-welcome");
  let external_redirect: Redirect = login::login_with_external_auth_provider(
    State(state.clone()),
    Path(TestOAuthProvider::NAME.to_string()),
    Query(LoginInputParams {
      redirect_uri: Some(redirect_uri.to_string()),
      mfa_redirect_uri: None,
      response_type: None,
      pkce_code_challenge: None,
      tenant: None,
    }),
    cookies.clone(),
  )
  .await
  .unwrap();

  // Redirect-response providers, like this test provider, must not request form_post.
  let (location, _) = get_redirect_location(external_redirect);
  let authorize_url = url::Url::parse(&location.unwrap()).unwrap();
  let query_params: HashMap<Cow<'_, str>, Cow<'_, str>> = authorize_url.query_pairs().collect();
  assert!(!query_params.contains_key("response_mode"));
  assert_eq!(
    cookies.get(COOKIE_OAUTH_STATE).unwrap().same_site(),
    Some(SameSite::None)
  );

  // Call the fake server's auth endpoint.
  let auth_query: AuthQuery = reqwest::get(authorize_url.as_str())
    .await
    .unwrap()
    .json()
    .await
    .unwrap();

  // Pretend to be the external provider responding with `response_mode=form_post`: POST the
  // code/state as a form to TB's OAuth callback handler.
  let internal_redirect = callback::callback_from_external_auth_provider_post(
    State(state.clone()),
    Path(TestOAuthProvider::NAME.to_string()),
    Extension(HasRoot(false)),
    cookies.clone(),
    Form(callback::CallbackQuery {
      state: auth_query.state.clone(),
      code: Some(auth_query.code_challenge.clone()),
      error: None,
    }),
  )
  .await
  .unwrap();

  let (location, referrer_policy) = get_redirect_location(internal_redirect);
  assert_eq!(location, Some(redirect_uri));
  assert_eq!(referrer_policy.as_deref(), Some("no-referrer"));

  // Check user exists and is logged in.
  let db_user = DbUser::from_row(
    state
      .user_conn()
      .read_query_row(
        format!(
          "SELECT {columns} FROM {USER_TABLE} WHERE provider_user_id = $1",
          columns = DbUser::COLUMNS
        ),
        (EXTERNAL_USER_ID,),
      )
      .await
      .unwrap()
      .unwrap(),
  )
  .unwrap();
  assert_eq!(EXTERNAL_USER_EMAIL, db_user.email.as_deref().unwrap());

  // Is logged in.
  assert!(session_exists(&state, db_user.uuid()).await);

  // And we have tokens.
  let auth_token = cookies.get(COOKIE_AUTH_TOKEN).unwrap().value().to_string();
  let decoded_claims = state.jwt().decode::<AuthTokenClaims>(&auth_token).unwrap();
  assert_eq!(db_user.email.as_deref(), decoded_claims.email.as_deref());
}

#[tokio::test]
async fn test_oauth_callback_rejects_invalid_state() {
  let site_url = "https://bar.org";
  let (_server, state) = setup_fake_oauth_server_and_state(site_url).await;

  // A prior login sets the OAuth state cookie.
  let cookies = Cookies::default();
  let external_redirect: Redirect = login::login_with_external_auth_provider(
    State(state.clone()),
    Path(TestOAuthProvider::NAME.to_string()),
    Query(LoginInputParams {
      redirect_uri: Some(format!("{site_url}/login-success-welcome")),
      mfa_redirect_uri: None,
      response_type: None,
      pkce_code_challenge: None,
      tenant: None,
    }),
    cookies.clone(),
  )
  .await
  .unwrap();

  let (location, _) = get_redirect_location(external_redirect);
  let authorize_url = url::Url::parse(&location.unwrap()).unwrap();
  let auth_query: AuthQuery = reqwest::get(authorize_url.as_str())
    .await
    .unwrap()
    .json()
    .await
    .unwrap();

  // The form_post callback must reject a response whose state doesn't match the CSRF secret
  // stored in the state cookie.
  let result = callback::callback_from_external_auth_provider_post(
    State(state.clone()),
    Path(TestOAuthProvider::NAME.to_string()),
    Extension(HasRoot(false)),
    cookies.clone(),
    Form(callback::CallbackQuery {
      state: "tampered".to_string(),
      code: Some(auth_query.code_challenge.clone()),
      error: None,
    }),
  )
  .await;
  assert!(matches!(
    result,
    Err(AuthError::BadRequest("invalid state"))
  ));

  // Similarly, without a state cookie from a prior login the callback must reject, too.
  let result = callback::callback_from_external_auth_provider_post(
    State(state.clone()),
    Path(TestOAuthProvider::NAME.to_string()),
    Extension(HasRoot(false)),
    Cookies::default(),
    Form(callback::CallbackQuery {
      state: auth_query.state.clone(),
      code: Some(auth_query.code_challenge.clone()),
      error: None,
    }),
  )
  .await;
  assert!(matches!(
    result,
    Err(AuthError::BadRequest("missing state"))
  ));
}

#[tokio::test]
async fn test_oauth_form_post_callback_via_http_router() {
  let site_url = "https://bar.org";
  let (_server, state) = setup_fake_oauth_server_and_state(site_url).await;

  // Build the real OAuth router (as mounted by the server) with the cookie and HasRoot
  // extension layers.
  let router: Router = Router::from(crate::auth::oauth::oauth_router())
    .layer(Extension(HasRoot(false)))
    .layer(CookieManagerLayer::new())
    .with_state(state.clone());
  let server = TestServer::new(router);

  // Trigger a login. Forwarding the resulting state cookie like a browser would: note that
  // `SameSite=None` cookies require `Secure` and aren't forwarded by the test server's jar
  // over plain HTTP, so it's passed along manually.
  let redirect_uri = format!("{site_url}/login-success-welcome");
  let login_response = server
    .get(&format!(
      "/oauth/{}/login?redirect_uri={redirect_uri}",
      TestOAuthProvider::NAME
    ))
    .await;
  login_response.assert_status(axum::http::StatusCode::SEE_OTHER);

  // Complete the external login like the browser would.
  let location = login_response
    .headers()
    .get("location")
    .unwrap()
    .to_str()
    .unwrap()
    .to_string();
  let auth_query: AuthQuery = reqwest::get(&location).await.unwrap().json().await.unwrap();

  // Pretend to be the external provider responding with `response_mode=form_post`: the
  // callback is reached via a real HTTP POST through the router.
  let state_cookie = login_response
    .headers()
    .get("set-cookie")
    .unwrap()
    .to_str()
    .unwrap()
    .split(';')
    .next()
    .unwrap()
    .to_string();
  let callback_response = server
    .post(&format!("/oauth/{}/callback", TestOAuthProvider::NAME))
    .add_header("cookie", &state_cookie)
    .form(&[
      ("state", auth_query.state.clone()),
      ("code", auth_query.code_challenge.clone()),
    ])
    .await;
  callback_response.assert_status(axum::http::StatusCode::SEE_OTHER);
  assert!(
    callback_response
      .headers()
      .get("location")
      .unwrap()
      .to_str()
      .unwrap()
      .starts_with(&redirect_uri)
  );
}

#[tokio::test]
async fn test_oauth_link_unlink() {
  let site_url = "https://bar.org";
  let redirect_uri = format!("{site_url}/login-success-welcome");

  let email = "alice@test.org";
  let password = "secret!1!!";

  let server = setup_fake_oauth_server();
  let (state, mailer, user) = crate::auth::auth_test::setup_state_and_test_user(
    email,
    password,
    Some({
      let mut config = crate::auth::auth_test::build_test_config_with_trivial_tokens();
      config.server.site_url = Some(site_url.to_string());
      config.auth.oauth_providers = [(
        TestOAuthProvider::NAME.to_string(),
        proto::OAuthProviderConfig {
          client_id: Some("test_client_id".to_string()),
          client_secret: Some("test_client_secret".to_string()),
          provider_id: Some(proto::OAuthProviderId::Test as i32),
          // OIDC paths
          auth_url: Some(server.server_url(AUTH_PATH).unwrap().to_string()),
          token_url: Some(server.server_url(TOKEN_PATH).unwrap().to_string()),
          user_api_url: Some(server.server_url(USER_INFO_PATH).unwrap().to_string()),
          ..Default::default()
        },
      )]
      .into();
      config
    }),
    false,
  )
  .await;

  let cookies = Cookies::default();
  let link_response = link_oauth_handler(
    State(state.clone()),
    Query(LinkOAuthParams {
      redirect_uri: Some(redirect_uri.clone()),
      ..Default::default()
    }),
    user.clone(),
    cookies.clone(),
    Either::Json(LinkOAuthRequest {
      provider: TestOAuthProvider::NAME.to_string(),
      old_password: password.to_string(),
      ..Default::default()
    }),
  )
  .await
  .unwrap();

  // Extract ephemeral OAuth cookie state set by TB in link handler.
  let oauth_state: OAuthStateClaims = state
    .jwt()
    .decode(cookies.get(COOKIE_OAUTH_STATE).unwrap().value())
    .unwrap();

  // JSON link request returns 200 OK with `{ authorize_url }` (never a 303 redirect).
  assert_eq!(link_response.status(), axum::http::StatusCode::OK);
  assert!(link_response.headers().get("location").is_none());
  let body = axum::body::to_bytes(link_response.into_body(), usize::MAX)
    .await
    .unwrap();
  let LinkOAuthResponse {
    authorize_url: redirect_uri_external_login,
  } = serde_json::from_slice(&body).unwrap();
  // NOTE: The dummy implementation just pipes the input query params through. We could do the
  // following assertions equally on `redirect_uri_external_login`
  let redirect_uri_external_login_url = url::Url::parse(&redirect_uri_external_login).unwrap();
  let query_params: HashMap<Cow<'_, str>, Cow<'_, str>> =
    redirect_uri_external_login_url.query_pairs().collect();

  let auth_query: AuthQuery = reqwest::get(&redirect_uri_external_login)
    .await
    .unwrap()
    .json()
    .await
    .unwrap();

  assert_eq!(query_params.get("client_id").unwrap(), "test_client_id");
  assert_eq!(auth_query.client_id, "test_client_id");
  // NOTE: the response type is between TB and the external provider. Not between the user and TB.
  assert_eq!(auth_query.response_type, "code");
  assert_eq!(auth_query.state, oauth_state.csrf_secret);
  assert_eq!(
    auth_query.redirect_uri,
    format!(
      "{site_url}/{AUTH_API_PATH}/oauth/{}/callback",
      TestOAuthProvider::NAME
    )
  );
  assert_eq!(
    auth_query.code_challenge,
    derive_pkce_code_challenge(&oauth_state.pkce_code_verifier)
  );

  // Pretend to be the browser and call TB's OAuth callback handler.
  let internal_redirect = callback::callback_from_external_auth_provider_get(
    State(state.clone()),
    Path(TestOAuthProvider::NAME.to_string()),
    Extension(HasRoot(false)),
    cookies.clone(),
    Query(callback::CallbackQuery {
      state: auth_query.state.clone(),
      code: Some(auth_query.code_challenge.clone()),
      error: None,
    }),
  )
  .await
  .unwrap();

  let (location, referrer_policy) = get_redirect_location(internal_redirect);
  assert_eq!(location, Some(redirect_uri));
  assert_eq!(referrer_policy.as_deref(), Some("no-referrer"));

  // Check user is now an OAuth user.
  let db_user_linked = DbUser::from_row(
    state
      .user_conn()
      .read_query_row(
        format!(
          "SELECT {columns} FROM {USER_TABLE} WHERE id = $1",
          columns = DbUser::COLUMNS
        ),
        (user.id.into_bytes(),),
      )
      .await
      .unwrap()
      .unwrap(),
  )
  .unwrap();

  assert_eq!(None, db_user_linked.password_hash);
  assert!(db_user_linked.provider_id > 0);

  // Now after linking, let's unlink again.

  // Sends email.
  unlink_oauth_request_handler(
    State(state.clone()),
    Query(UnlinkOAuthParams::default()),
    user.clone(),
  )
  .await
  .unwrap();

  assert_eq!(mailer.get_logs().len(), 2);

  // Then steal the verification code from the DB and verify.
  let verification_email_token: String =
    crate::auth::auth_test::extract_email_verification_token(&mailer.get_logs()[1].1);

  unlink_oauth_confirm_handler(
    State(state.clone()),
    Query(LinkOAuthParams::default()),
    Extension(HasRoot(false)),
    Either::Json(UnlinkOAuthConfirmRequest {
      new_password: password.to_string(),
      new_password_repeat: None,
      claims: verification_email_token,
      params: Default::default(),
    }),
  )
  .await
  .unwrap();

  // Check user is not an OAuth user anymore.
  let db_user_unlinked = DbUser::from_row(
    state
      .user_conn()
      .read_query_row(
        format!(
          "SELECT {columns} FROM {USER_TABLE} WHERE id = $1",
          columns = DbUser::COLUMNS
        ),
        (user.id.into_bytes(),),
      )
      .await
      .unwrap()
      .unwrap(),
  )
  .unwrap();

  assert!(db_user_unlinked.password_hash.is_some());
  assert_eq!(0, db_user_unlinked.provider_id);
}

#[tokio::test]
async fn test_oauth_link_json_vs_form_via_http_router() {
  use crate::test_util::{TestUserAndLogin, UserIdentifier, create_and_login_user_for_test};

  let site_url = "https://bar.org";
  let email = "alice@test.org";
  let password = "secret!1!!";

  let oauth_server = setup_fake_oauth_server();
  let state = test_state(Some(TestStateOptions {
    config: Some({
      let mut config = crate::auth::auth_test::build_test_config_with_trivial_tokens();
      config.server.site_url = Some(site_url.to_string());
      config.auth.oauth_providers = [(
        TestOAuthProvider::NAME.to_string(),
        proto::OAuthProviderConfig {
          client_id: Some("test_client_id".to_string()),
          client_secret: Some("test_client_secret".to_string()),
          provider_id: Some(proto::OAuthProviderId::Test as i32),
          auth_url: Some(oauth_server.server_url(AUTH_PATH).unwrap().to_string()),
          token_url: Some(oauth_server.server_url(TOKEN_PATH).unwrap().to_string()),
          user_api_url: Some(oauth_server.server_url(USER_INFO_PATH).unwrap().to_string()),
          ..Default::default()
        },
      )]
      .into();
      config
    }),
    ..Default::default()
  }))
  .await
  .unwrap();

  let TestUserAndLogin { login: tokens, .. } =
    create_and_login_user_for_test(&state, UserIdentifier::Email(email.to_string()), password)
      .await
      .unwrap();

  let router: Router = Router::from(crate::auth::oauth::oauth_router())
    .layer(Extension(HasRoot(false)))
    .layer(CookieManagerLayer::new())
    .with_state(state.clone());
  let server = TestServer::new(router);

  let auth_header = format!("Bearer {}", tokens.auth_token);

  // 1. JSON request must return 200 OK with `{ authorize_url }` (never 303 redirect, which breaks
  // browser fetch due to cross-origin CORS on the OAuth provider) and set the OAuth state cookie.
  let json_resp = server
    .post("/oauth/link")
    .add_header("authorization", &auth_header)
    .add_header("csrf-token", &tokens.csrf_token)
    .json(&serde_json::json!({
      "provider": TestOAuthProvider::NAME,
      "old_password": password,
      "redirect_uri": null,
      "err_redirect_uri": null,
    }))
    .await;
  json_resp.assert_status(axum::http::StatusCode::OK);
  assert!(json_resp.headers().get("location").is_none());
  assert!(json_resp.headers().get_all("set-cookie").iter().any(|h| {
    h.to_str()
      .unwrap_or("")
      .starts_with(&format!("{COOKIE_OAUTH_STATE}="))
  }));
  let LinkOAuthResponse { authorize_url } = json_resp.json();
  assert!(authorize_url.starts_with(oauth_server.server_url(AUTH_PATH).unwrap().as_str()));

  // 2. Form request must still return 303 See Other with Location pointing to the OAuth provider.
  let form_resp = server
    .post("/oauth/link")
    .add_header("authorization", &auth_header)
    .add_header("csrf-token", &tokens.csrf_token)
    .form(&[
      ("provider", TestOAuthProvider::NAME),
      ("old_password", password),
    ])
    .await;
  form_resp.assert_status(axum::http::StatusCode::SEE_OTHER);
  let form_location = form_resp
    .headers()
    .get("location")
    .unwrap()
    .to_str()
    .unwrap();
  assert!(form_location.starts_with(oauth_server.server_url(AUTH_PATH).unwrap().as_str()));
  assert!(form_resp.headers().get_all("set-cookie").iter().any(|h| {
    h.to_str()
      .unwrap_or("")
      .starts_with(&format!("{COOKIE_OAUTH_STATE}="))
  }));

  // 3. Wrong password: JSON returns 400 Bad Request, Form with err_redirect_uri returns 303.
  let bad_pw_json = server
    .post("/oauth/link")
    .add_header("authorization", &auth_header)
    .add_header("csrf-token", &tokens.csrf_token)
    .json(&serde_json::json!({
      "provider": TestOAuthProvider::NAME,
      "old_password": "wrong-password",
    }))
    .await;
  bad_pw_json.assert_status(axum::http::StatusCode::BAD_REQUEST);

  let bad_pw_form = server
    .post("/oauth/link")
    .add_header("authorization", &auth_header)
    .add_header("csrf-token", &tokens.csrf_token)
    .form(&[
      ("provider", TestOAuthProvider::NAME),
      ("old_password", "wrong-password"),
      ("err_redirect_uri", "/_/auth/profile"),
    ])
    .await;
  bad_pw_form.assert_status(axum::http::StatusCode::SEE_OTHER);
  assert!(
    bad_pw_form
      .headers()
      .get("location")
      .unwrap()
      .to_str()
      .unwrap()
      .starts_with("/_/auth/profile?alert=")
  );

  // 4. Unauthenticated request returns 401 Unauthorized.
  let unauth_resp = server
    .post("/oauth/link")
    .json(&serde_json::json!({
      "provider": TestOAuthProvider::NAME,
      "old_password": password,
    }))
    .await;
  unauth_resp.assert_status(axum::http::StatusCode::UNAUTHORIZED);

  // 5. Invalid provider returns 405 Method Not Allowed (AuthError::OAuthProviderNotFound).
  let bad_provider_resp = server
    .post("/oauth/link")
    .add_header("authorization", &auth_header)
    .add_header("csrf-token", &tokens.csrf_token)
    .json(&serde_json::json!({
      "provider": "nonexistent",
      "old_password": password,
    }))
    .await;
  bad_provider_resp.assert_status(axum::http::StatusCode::METHOD_NOT_ALLOWED);
}

fn get_redirect_location<T: IntoResponse>(response: T) -> (Option<String>, Option<String>) {
  let response = response.into_response();
  let headers = response.headers();

  return (
    headers
      .get("location")
      .and_then(|h| h.to_str().map(|s| s.to_string()).ok()),
    headers
      .get("referrer-policy")
      .and_then(|h| h.to_str().map(|s| s.to_string()).ok()),
  );
}

async fn session_exists(state: &AppState, user_id: Uuid) -> bool {
  return state
    .session_conn()
    .read_query_row_get(
      format!("SELECT EXISTS(SELECT 1 FROM {SESSION_TABLE} WHERE user = $1)"),
      (user_id.into_bytes(),),
      0,
    )
    .await
    .unwrap()
    .unwrap();
}

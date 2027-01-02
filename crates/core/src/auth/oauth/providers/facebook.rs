use async_trait::async_trait;
use oauth2::TokenResponse as _;
use serde::{Deserialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::time::Duration;
use url::Url;

use crate::auth::AuthError;
use crate::auth::oauth::provider::{OAuthClient, TokenResponse};
use crate::auth::oauth::providers::{OAuthProviderError, OAuthProviderRegistryEntry};
use crate::auth::oauth::{OAuthClientSettings, OAuthProvider, OAuthUser};
use crate::auth::util::validate_and_normalize_email_address;
use crate::config::proto;

const AUTH_URL: &str = "https://www.facebook.com/v27.0/dialog/oauth";
const TOKEN_URL: &str = "https://graph.facebook.com/v27.0/oauth/access_token";
const USER_API_URL: &str = "https://graph.facebook.com/v27.0/me";
const GRAPH_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Default, Deserialize, Debug)]
pub struct FacebookUserPictureData {
  url: Option<String>,
}

#[derive(Default, Deserialize, Debug)]
pub struct FacebookUserPicture {
  data: FacebookUserPictureData,
}

// https://developers.facebook.com/docs/graph-api/reference/user/#default-public-profile-fields
#[derive(Default, Deserialize, Debug)]
pub struct FacebookUser {
  id: String,
  email: Option<String>,
  picture: Option<FacebookUserPicture>,
}

impl TryFrom<FacebookUser> for OAuthUser {
  type Error = AuthError;

  fn try_from(user: FacebookUser) -> Result<Self, Self::Error> {
    let email = user
      .email
      .filter(|email| !email.trim().is_empty())
      .map(|email| validate_and_normalize_email_address(&email))
      .transpose()?;
    let verified = email.is_some();

    return Ok(OAuthUser {
      provider_user_id: user.id,
      provider_id: proto::OAuthProviderId::Facebook,
      email,
      username: None,
      verified,
      avatar: user.picture.and_then(|picture| picture.data.url),
    });
  }
}

pub(crate) struct FacebookOAuthProvider {
  client_id: String,
  client_secret: String,
}

impl FacebookOAuthProvider {
  const ID: proto::OAuthProviderId = proto::OAuthProviderId::Facebook;
  const NAME: &'static str = "facebook";
  const DISPLAY_NAME: &'static str = "Facebook";

  fn new(config: &proto::OAuthProviderConfig) -> Result<Self, OAuthProviderError> {
    let Some(client_id) = config.client_id.clone() else {
      return Err(OAuthProviderError::Missing(
        "Facebook client id".to_string(),
      ));
    };
    let Some(client_secret) = config.client_secret.clone() else {
      return Err(OAuthProviderError::Missing(
        "Facebook client secret".to_string(),
      ));
    };

    return Ok(Self {
      client_id,
      client_secret,
    });
  }

  pub fn registry_entry() -> OAuthProviderRegistryEntry {
    OAuthProviderRegistryEntry {
      id: Self::ID,
      factory_name: Self::NAME,
      factory_display_name: Self::DISPLAY_NAME,
      factory: Box::new(|_name: &str, config: &proto::OAuthProviderConfig| {
        Ok(Box::new(Self::new(config)?))
      }),
    }
  }

  async fn exchange_at(
    &self,
    http_client: &reqwest::Client,
    mut endpoint: Url,
    redirect_uri: &str,
    auth_code: &str,
  ) -> Result<TokenResponse, AuthError> {
    endpoint.query_pairs_mut().extend_pairs([
      ("client_id", self.client_id.as_str()),
      ("redirect_uri", redirect_uri),
      ("client_secret", self.client_secret.as_str()),
      ("code", auth_code),
    ]);

    return graph_json("token", http_client.get(endpoint)).await;
  }

  async fn fetch_user_at(
    &self,
    http_client: &reqwest::Client,
    mut endpoint: Url,
    token_response: &TokenResponse,
  ) -> Result<OAuthUser, AuthError> {
    if *token_response.token_type() != oauth2::basic::BasicTokenType::Bearer {
      return Err(AuthError::Internal(
        format!("Unexpected token type: {:?}", token_response.token_type()).into(),
      ));
    }

    let access_token = token_response.access_token().secret();
    let appsecret_proof = hmac_sha256_hex(self.client_secret.as_bytes(), access_token.as_bytes());
    endpoint.query_pairs_mut().extend_pairs([
      ("fields", "id,email,picture.type(large)"),
      ("appsecret_proof", appsecret_proof.as_str()),
    ]);

    let user: FacebookUser = graph_json(
      "profile",
      http_client.get(endpoint).bearer_auth(access_token),
    )
    .await?;
    return user.try_into();
  }
}

/// RFC 2104 HMAC-SHA256 hex digest for Meta Graph API `appsecret_proof`.
fn hmac_sha256_hex(secret: &[u8], msg: &[u8]) -> String {
  const BLOCK_SIZE: usize = 64;
  let mut key_block = [0u8; BLOCK_SIZE];
  if secret.len() > BLOCK_SIZE {
    let mut hasher = Sha256::new();
    hasher.update(secret);
    key_block[..32].copy_from_slice(&hasher.finalize());
  } else {
    key_block[..secret.len()].copy_from_slice(secret);
  }

  let mut ipad = [0x36u8; BLOCK_SIZE];
  let mut opad = [0x5cu8; BLOCK_SIZE];
  for idx in 0..BLOCK_SIZE {
    ipad[idx] ^= key_block[idx];
    opad[idx] ^= key_block[idx];
  }

  let mut inner = Sha256::new();
  inner.update(ipad);
  inner.update(msg);
  let inner_digest = inner.finalize();

  let mut outer = Sha256::new();
  outer.update(opad);
  outer.update(inner_digest);
  return hex::encode(outer.finalize());
}

async fn graph_json<T: DeserializeOwned>(
  operation: &'static str,
  request: reqwest::RequestBuilder,
) -> Result<T, AuthError> {
  // Meta's token endpoint carries client_secret in query parameters; keep raw reqwest
  // errors, URLs, and response bodies out of returned errors and logs.
  fn failed() -> AuthError {
    AuthError::FailedDependency("Facebook Graph request failed".into())
  }

  let response = request.timeout(GRAPH_TIMEOUT).send().await.map_err(|err| {
    let class = if err.is_timeout() {
      "timeout"
    } else {
      "transport"
    };
    log::warn!("Facebook Graph operation={operation} class={class}");
    failed()
  })?;

  let status = response.status();
  if !status.is_success() {
    log::warn!(
      "Facebook Graph operation={operation} class=http status={}",
      status.as_u16()
    );
    return Err(failed());
  }

  return response.json().await.map_err(|_| {
    log::warn!(
      "Facebook Graph operation={operation} class=decode status={}",
      status.as_u16()
    );
    failed()
  });
}

#[async_trait]
impl OAuthProvider for FacebookOAuthProvider {
  fn provider(&self) -> proto::OAuthProviderId {
    return Self::ID;
  }

  fn name(&self) -> &str {
    return Self::NAME;
  }

  fn display_name(&self) -> &str {
    return Self::DISPLAY_NAME;
  }

  fn settings(&self) -> Result<OAuthClientSettings, AuthError> {
    return Ok(OAuthClientSettings {
      auth_url: Url::parse(AUTH_URL).expect("fixed Facebook authorization URL"),
      token_url: Url::parse(TOKEN_URL).expect("fixed Facebook token URL"),
      client_id: self.client_id.clone(),
      client_secret: self.client_secret.clone(),
    });
  }

  fn oauth_scopes(&self, _: proto::UserIdentifier) -> Vec<String> {
    return vec!["email".to_string()];
  }

  fn uses_provider_pkce(&self) -> bool {
    return false;
  }

  async fn exchange_code(
    &self,
    http_client: &reqwest::Client,
    oauth_client: &OAuthClient,
    auth_code: String,
    _server_pkce_code_verifier: String,
  ) -> Result<TokenResponse, AuthError> {
    let redirect_uri = oauth_client
      .redirect_uri()
      .ok_or_else(|| AuthError::Internal("Missing Facebook callback URL".into()))?;

    return self
      .exchange_at(
        http_client,
        oauth_client.token_uri().url().clone(),
        redirect_uri.as_str(),
        &auth_code,
      )
      .await;
  }

  async fn get_user(
    &self,
    http_client: &reqwest::Client,
    token_response: &TokenResponse,
  ) -> Result<OAuthUser, AuthError> {
    let endpoint = Url::parse(USER_API_URL).expect("fixed Facebook profile URL");
    return self
      .fetch_user_at(http_client, endpoint, token_response)
      .await;
  }
}

#[cfg(test)]
mod tests {
  use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::get,
  };
  use serde_json::json;
  use std::collections::HashMap;
  use tower_cookies::Cookies;

  use super::*;
  use crate::app_state::{TestStateOptions, test_state};
  use crate::auth::login_params::{LoginInputParams, ResponseType};
  use crate::auth::oauth::{login, state::OAuthStateClaims};
  use crate::constants::COOKIE_OAUTH_STATE;

  fn test_provider() -> FacebookOAuthProvider {
    FacebookOAuthProvider {
      client_id: "fixture-id".to_string(),
      client_secret: "fixture-secret".to_string(),
    }
  }

  #[test]
  fn test_hmac_sha256_rfc4231_vectors() {
    // RFC 4231 Test Case 2.
    assert_eq!(
      hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?"),
      "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );

    // RFC 4231 Test Case 6 (key length > 64 bytes).
    let long_key = [0xaa_u8; 131];
    assert_eq!(
      hmac_sha256_hex(
        &long_key,
        b"Test Using Larger Than Block-Size Key - Hash Key First"
      ),
      "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
    );
  }

  #[test]
  fn test_facebook_endpoints_and_pkce_flag() {
    let provider = test_provider();
    let settings = provider.settings().unwrap();
    assert_eq!(
      settings.auth_url.as_str(),
      "https://www.facebook.com/v27.0/dialog/oauth"
    );
    assert_eq!(
      settings.token_url.as_str(),
      "https://graph.facebook.com/v27.0/oauth/access_token"
    );
    assert_eq!(
      provider.oauth_scopes(proto::UserIdentifier::OnlyEmail),
      ["email"]
    );
    assert!(!provider.uses_provider_pkce());
  }

  #[tokio::test]
  async fn test_facebook_token_exchange_and_profile_request() {
    const CALLBACK: &str = "https://example.org/api/auth/v1/oauth/facebook/callback";

    let app = Router::new()
      .route(
        "/token",
        get(|Query(q): Query<HashMap<String, String>>| async move {
          assert_eq!(q.len(), 4);
          assert_eq!(q["client_id"], "fixture-id");
          assert_eq!(q["redirect_uri"], CALLBACK);
          assert_eq!(q["client_secret"], "fixture-secret");
          assert_eq!(q["code"], "synthetic-code");
          Json(json!({
            "access_token": "synthetic-token",
            "token_type": "bearer",
            "expires_in": 3600
          }))
        }),
      )
      .route(
        "/me",
        get(
          |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| async move {
            assert_eq!(headers["authorization"], "Bearer synthetic-token");
            assert_eq!(q.len(), 2);
            assert_eq!(q["fields"], "id,email,picture.type(large)");
            assert_eq!(
              q["appsecret_proof"],
              hmac_sha256_hex(b"fixture-secret", b"synthetic-token")
            );
            Json(json!({
              "id": "12345",
              "email": "reader@example.org",
              "picture": { "data": { "url": "https://scontent.example.fbcdn.net/avatar.png" } }
            }))
          },
        ),
      )
      .route(
        "/rejected",
        get(|| async { (StatusCode::UNAUTHORIZED, "synthetic-code fixture-secret") }),
      )
      .route(
        "/redirect",
        get(|State(url): State<String>| async move {
          axum::response::Redirect::temporary(&format!("{url}/me"))
        }),
      );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server_url = format!("http://{}", listener.local_addr().unwrap());
    let app = app.with_state(server_url.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let http_client = reqwest::Client::builder()
      .redirect(reqwest::redirect::Policy::none())
      .build()
      .unwrap();
    let provider = test_provider();

    let token = provider
      .exchange_at(
        &http_client,
        Url::parse(&format!("{server_url}/token")).unwrap(),
        CALLBACK,
        "synthetic-code",
      )
      .await
      .unwrap();

    let user = provider
      .fetch_user_at(
        &http_client,
        Url::parse(&format!("{server_url}/me")).unwrap(),
        &token,
      )
      .await
      .unwrap();

    assert_eq!(user.provider_id, proto::OAuthProviderId::Facebook);
    assert_eq!(user.provider_user_id, "12345");
    assert_eq!(user.email.as_deref(), Some("reader@example.org"));
    assert!(user.verified);
    assert_eq!(
      user.avatar.as_deref(),
      Some("https://scontent.example.fbcdn.net/avatar.png")
    );

    for path in ["rejected", "redirect"] {
      let err = provider
        .exchange_at(
          &http_client,
          Url::parse(&format!("{server_url}/{path}")).unwrap(),
          CALLBACK,
          "synthetic-code",
        )
        .await
        .unwrap_err()
        .to_string();
      assert_eq!(err, "FailedDep: Facebook Graph request failed");
      assert!(!err.contains("fixture-secret"));
      assert!(!err.contains("synthetic-code"));
    }

    server.abort();
  }

  #[test]
  fn test_facebook_missing_email_marks_unverified() {
    let missing: FacebookUser = serde_json::from_value(json!({ "id": "123" })).unwrap();
    let oauth_user = OAuthUser::try_from(missing).unwrap();
    assert_eq!(oauth_user.email, None);
    assert!(!oauth_user.verified);

    let empty: FacebookUser = serde_json::from_value(json!({ "id": "123", "email": "" })).unwrap();
    let oauth_user = OAuthUser::try_from(empty).unwrap();
    assert_eq!(oauth_user.email, None);
    assert!(!oauth_user.verified);
  }

  #[tokio::test]
  async fn test_facebook_authorization_omits_pkce_challenge() {
    let site = "https://example.org";
    let frontend = format!("{site}/auth/oauth/callback");
    let mut config = proto::Config::new_with_custom_defaults();
    config.server.site_url = Some(site.to_string());
    config.auth.oauth_providers = [(
      "facebook".to_string(),
      proto::OAuthProviderConfig {
        client_id: Some("fixture-id".to_string()),
        client_secret: Some("fixture-secret".to_string()),
        provider_id: Some(proto::OAuthProviderId::Facebook as i32),
        ..Default::default()
      },
    )]
    .into();

    let state = test_state(Some(TestStateOptions {
      config: Some(config),
      ..Default::default()
    }))
    .await
    .unwrap();

    let cookies = Cookies::default();
    let (challenge, _) = oauth2::PkceCodeChallenge::new_random_sha256();
    let response = login::login_with_external_auth_provider(
      State(state.clone()),
      Path("facebook".to_string()),
      Query(LoginInputParams {
        redirect_uri: Some(frontend.clone()),
        mfa_redirect_uri: None,
        response_type: Some(ResponseType::Code),
        pkce_code_challenge: Some(challenge.as_str().to_string()),
        tenant: None,
      }),
      cookies.clone(),
    )
    .await
    .unwrap()
    .into_response();

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let target = Url::parse(response.headers()["location"].to_str().unwrap()).unwrap();
    assert_eq!(target.host_str(), Some("www.facebook.com"));
    assert_eq!(target.path(), "/v27.0/dialog/oauth");

    let query: HashMap<_, _> = target.query_pairs().into_owned().collect();
    assert_eq!(
      query["redirect_uri"],
      format!("{site}/api/auth/v1/oauth/facebook/callback")
    );
    assert_eq!(query["scope"], "email");
    assert_eq!(query["response_type"], "code");
    assert!(!query.contains_key("code_challenge"));

    let cookie = cookies.get(COOKIE_OAUTH_STATE).unwrap();
    let signed: OAuthStateClaims = state.jwt().decode(cookie.value()).unwrap();
    assert_eq!(query["state"], signed.csrf_secret);
    assert_eq!(signed.redirect_uri.as_deref(), Some(frontend.as_str()));
    assert_eq!(
      signed.user_pkce_code_challenge.as_deref(),
      Some(challenge.as_str())
    );
  }
}

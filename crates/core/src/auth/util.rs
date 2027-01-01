use base64::prelude::*;
use chrono::Duration;
use const_format::formatcp;
use regex::Regex;
use sha2::{Digest, Sha256};
use std::sync::LazyLock;
use tower_cookies::{Cookie, Cookies, cookie};
use trailbase_sqlite::params;
use validator::ValidateEmail;

use crate::AppState;
use crate::auth::AuthError;
use crate::auth::user::DbUser;
use crate::constants::{
  COOKIE_AUTH_TOKEN, COOKIE_OAUTH_STATE, COOKIE_REFRESH_TOKEN, SESSION_TABLE, TENANT_TABLE,
  USER_TABLE,
};

pub use tower_cookies::cookie::SameSite;

/// Strips plus-addressing, e.g. foo+spam@test.org becomes foo@test.org.
///
/// NOTE: We're not currently using this, see argument on `validate_and_normalize_email_address`.
#[allow(unused)]
fn strip_plus_email_addressing(email_address: &str) -> String {
  static PLUS_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("[+].*?@").expect("covered by tests"));
  return PLUS_PATTERN.replace(email_address, "@").to_string();
}

/// Validates the given email addresses and returns a best-effort normalized address, .i.e. trim
/// whitespaces and lower-case conversion.
///
/// We're deliberately do not try to collapse equivalent email addresses, e.g., plus addressing
/// like "foo+spam@test.org". There's no robust way to do so, since different providers have
/// different rules, e.g. GMail strips all periods.
///
/// Even if we could, it would be rude to reply on an address different than what the user
/// provided, e.g. "foo+filter@test.org". Even if we did some equivalency checks, the original
/// address should remain untouched as the primary means of contact.
///
/// Moreover, email addresses are never robust abuse detection. If you know about "plus addressing"
/// you can also registers a domain and get infinite unique addresses or use burner email services.
/// Instead, for critical use-cases one should rely on stronger IDs such as phone numbers or better
/// photo ids.
pub fn validate_and_normalize_email_address(email_address: &str) -> Result<String, AuthError> {
  let email_address = email_address.trim();
  if !email_address.validate_email() {
    return Err(AuthError::BadRequest("Invalid email"));
  }

  return Ok(email_address.to_string());
}

/// Validate that username are at least 3 characters, start with a character and other wise
/// alphanumeric.
pub fn validate_and_normalize_username(username: &str) -> Result<String, AuthError> {
  let trimmed = username.trim();
  if trimmed.len() < 3 {
    return Err(AuthError::BadRequest("username too short"));
  }
  if trimmed.len() > 32 {
    return Err(AuthError::BadRequest("username too long"));
  }

  // TODO: We may want to make this more configurable and/or allow other word-chracters like '-'
  // or '_'.
  if trimmed.chars().enumerate().all(|(i, c)| {
    return match i {
      0 => c.is_alphabetic(),
      _ => c.is_alphanumeric(),
    };
  }) {
    return Ok(trimmed.to_string());
  }

  return Err(AuthError::BadRequest(
    "username contains invalid characters",
  ));
}

#[inline]
fn validate_redirect_impl(
  site: Option<&url::Url>,
  custom_uri_schemes: &[String],
  redirect_allow_list: &[String],
  redirect: &str,
  dev: bool,
) -> Result<(), AuthError> {
  // Always accept redirects relative to current site. Reject protocol-relative URLs, e.g.
  // "//bad.com" or "/\\bad.com", as well as backslashes and control characters, which
  // browsers may strip or normalize into protocol-relative URLs.
  if let Some(rest) = redirect.strip_prefix("/") {
    if rest.starts_with('/')
      || rest
        .chars()
        .any(|c| c == '\\' || c.is_control() || c.is_whitespace())
    {
      return Err(AuthError::BadRequest("invalid redirect"));
    }
    return Ok(());
  }

  if let Ok(url) = url::Url::parse(redirect) {
    let scheme = url.scheme();
    if let Some(site) = site
      && url.host() == site.host()
      && scheme == site.scheme()
    {
      return Ok(());
    }

    // Allow custom schemes for mobile apps, desktop and SPAs.
    if scheme != "http" && scheme != "https" {
      for custom_scheme in custom_uri_schemes {
        if url.scheme() == custom_scheme {
          return Ok(());
        }
      }
    }

    // Allow explicitly allow-listed redirect uri.
    if redirect_allow_list
      .iter()
      .find(|allowed| *allowed == redirect)
      .is_some()
    {
      return Ok(());
    }

    if dev
      && match url.host() {
        Some(url::Host::Ipv4(ip)) if ip.is_loopback() => true,
        Some(url::Host::Ipv6(ip)) if ip.is_loopback() => true,
        Some(url::Host::Domain("localhost")) => true,
        _ => false,
      }
    {
      return Ok(());
    }
  }

  return Err(AuthError::BadRequest("invalid redirect"));
}

/// Validates up to two redirects, typically from query parameter and/or request body.
pub(crate) fn validate_redirect<T: AsRef<str>>(
  state: &AppState,
  redirect_uri: Option<T>,
) -> Result<Option<T>, AuthError> {
  if let Some(ref redirect_uri) = redirect_uri {
    let site: &Option<url::Url> = &state.site_url();

    let config = state.get_config();

    validate_redirect_impl(
      site.as_ref(),
      &config.auth.custom_uri_schemes,
      &config.auth.redirect_uri_allowlist,
      redirect_uri.as_ref(),
      state.dev_mode(),
    )?;
  }
  return Ok(redirect_uri);
}

pub(crate) fn new_cookie(
  state: &AppState,
  key: &'static str,
  value: String,
  ttl: Duration,
  same_site: SameSite,
) -> Cookie<'static> {
  // TODO: We may want to make `same_site` configurable. By default we pick the strict setting,
  // i.e. have browsers not attach the cookie when coming from another site. This can prevent
  // some o the most blatant XSS attacks, however generally isn't enough. For example,
  // same-origin user-generated content can by-pass this. When cookies are used, forms should
  // also check the CSRF token.
  return new_cookie_opts(
    key,
    value,
    ttl,
    /* tls_only= */ secure_tls_only(state),
    same_site,
  );
}

#[inline]
fn secure_tls_only(state: &AppState) -> bool {
  // Be strict in prod-mode and when the site is configured with HTTPS/TLS.
  if state.dev_mode() {
    return false;
  }

  if let Some(ref url) = **state.site_url() {
    return url.scheme() == "https";
  }
  return false;
}

#[inline]
fn new_cookie_opts(
  key: &'static str,
  value: String,
  ttl: Duration,
  tls_only: bool,
  same_site: SameSite,
) -> Cookie<'static> {
  return Cookie::build((key, value))
    .path("/")
    // Not available to client-side JS.
    .http_only(true)
    // Only send cookie over HTTPs.
    .secure(tls_only)
    // Only include cookie if request originates from origin site.
    .same_site(same_site)
    .max_age(cookie::time::Duration::seconds(ttl.num_seconds()))
    .build();
}

/// Removes cookie with the given `key`.
///
/// NOTE: Removing a cookie from the jar doesn't reliably force the browser to remove the cookie,
/// thus override them.
pub(crate) fn remove_cookie(cookies: &Cookies, key: &'static str) {
  if cookies.get(key).is_some() {
    cookies.add(new_cookie_opts(
      key,
      "".to_string(),
      Duration::seconds(1),
      /* tls_only= */ false,
      // Use Lax. Browsers reject None w/o secure=1.
      SameSite::Lax,
    ));
  }
}

pub(crate) fn remove_all_cookies(cookies: &Cookies) {
  for cookie in [COOKIE_AUTH_TOKEN, COOKIE_REFRESH_TOKEN, COOKIE_OAUTH_STATE] {
    remove_cookie(cookies, cookie);
  }
}

pub async fn user_by_email(state: &AppState, email: &str) -> Result<DbUser, AuthError> {
  return get_user_by_email(state.user_conn(), email).await;
}

pub async fn get_user_by_email(
  user_conn: &trailbase_sqlite::Connection,
  email: &str,
) -> Result<DbUser, AuthError> {
  const QUERY: &str = formatcp!(
    r#"SELECT {columns} FROM "{USER_TABLE}" WHERE email = $1"#,
    columns = DbUser::COLUMNS
  );

  let db_user = user_conn
    .read_query_row(QUERY, params!(email.to_string()))
    .await
    .map_err(|err| {
      debug_assert!(false, "GET USER BY EMAIL query failed: {err}");

      return AuthError::NotFound;
    })?
    .map(DbUser::from_row)
    .transpose()?;

  return db_user.ok_or_else(|| AuthError::NotFound);
}

pub async fn get_unverified_user_by_email(
  user_conn: &trailbase_sqlite::Connection,
  unverified_email: &str,
) -> Result<DbUser, AuthError> {
  const QUERY: &str = formatcp!(
    r#"SELECT {columns} FROM "{USER_TABLE}" WHERE unverified_email = $1"#,
    columns = DbUser::COLUMNS
  );

  let db_user = user_conn
    .read_query_row(QUERY, params!(unverified_email.to_string()))
    .await
    .map_err(|err| {
      debug_assert!(false, "GET USER BY EMAIL query failed: {err}");

      return AuthError::NotFound;
    })?
    .map(DbUser::from_row)
    .transpose()?;

  return db_user.ok_or_else(|| AuthError::NotFound);
}

pub async fn user_by_username(state: &AppState, username: &str) -> Result<DbUser, AuthError> {
  return get_user_by_username(state.user_conn(), username).await;
}

pub async fn get_user_by_username(
  user_conn: &trailbase_sqlite::Connection,
  username: &str,
) -> Result<DbUser, AuthError> {
  const QUERY: &str = formatcp!(
    r#"SELECT {columns} FROM "{USER_TABLE}" WHERE username = $1"#,
    columns = DbUser::COLUMNS
  );

  let db_user = user_conn
    .read_query_row(QUERY, params!(username.to_string()))
    .await
    .map_err(|err| {
      debug_assert!(false, "GET USER BY USERNAME query failed: {err}");

      return AuthError::NotFound;
    })?
    .map(DbUser::from_row)
    .transpose()?;

  return db_user.ok_or_else(|| AuthError::NotFound);
}

pub async fn user_by_id(state: &AppState, id: &uuid::Uuid) -> Result<DbUser, AuthError> {
  return get_user_by_id(state.user_conn(), id).await;
}

pub async fn get_user_by_id(
  user_conn: &trailbase_sqlite::Connection,
  id: &uuid::Uuid,
) -> Result<DbUser, AuthError> {
  const QUERY: &str = formatcp!(
    r#"SELECT {columns} FROM "{USER_TABLE}" WHERE id = $1"#,
    columns = DbUser::COLUMNS
  );

  let db_user = user_conn
    .read_query_row(QUERY, params!(id.into_bytes()))
    .await
    .map_err(|err| {
      debug_assert!(false, "GET USER BY ID query failed: {err}");

      return AuthError::NotFound;
    })?
    .map(DbUser::from_row)
    .transpose()?;

  return db_user.ok_or_else(|| AuthError::NotFound);
}

pub(crate) async fn is_admin(state: &AppState, user_id: &uuid::Uuid) -> bool {
  const QUERY: &str = formatcp!(r#"SELECT admin FROM "{USER_TABLE}" WHERE id = $1"#);

  return match state
    .user_conn()
    .read_query_row_get::<i64>(QUERY, params!(user_id.into_bytes()), 0)
    .await
  {
    Ok(Some(row)) => row > 0,
    Ok(None) => false,
    Err(err) => {
      debug_assert!(false, "IS ADMIN query failed: {err}");

      false
    }
  };
}

pub async fn get_tenant_id_by_name(
  user_conn: &trailbase_sqlite::Connection,
  tenant_name: impl std::string::ToString,
) -> Result<uuid::Uuid, AuthError> {
  let id = user_conn
    .read_query_row_get::<[u8; 16]>(
      formatcp!("SELECT id FROM \"{TENANT_TABLE}\" WHERE name = $1"),
      params!(tenant_name.to_string()),
      0,
    )
    .await
    .map_err(|err| AuthError::Internal(format!("failed to query tenant: {err}").into()))?
    .ok_or(AuthError::NotFound)?;

  return Ok(uuid::Uuid::from_bytes(id));
}

pub(crate) async fn delete_all_sessions_for_user(
  session_conn: &trailbase_sqlite::Connection,
  user_id: uuid::Uuid,
) -> Result<usize, AuthError> {
  const QUERY: &str = formatcp!(r#"DELETE FROM "{SESSION_TABLE}" WHERE user = $1"#);

  return Ok(session_conn.execute(QUERY, (user_id.into_bytes(),)).await?);
}

pub(crate) async fn delete_session(
  state: &AppState,
  refresh_token: String,
) -> Result<usize, AuthError> {
  const QUERY: &str = formatcp!(r#"DELETE FROM "{SESSION_TABLE}" WHERE refresh_token = $1"#);

  return state
    .session_conn()
    .execute(QUERY, params!(refresh_token))
    .await
    .map_err(|err| {
      debug_assert!(false, "DELETE SESSIONS query failed: {err}");

      return AuthError::Internal(err.into());
    });
}

/// Derives the code challenge given the verifier as base64UrlNoPad(sha256([codeVerifier])).
///
/// NOTE: We could also use oauth2::PkceCodeChallenge.
pub(crate) fn derive_pkce_code_challenge(pkce_code_verifier: &str) -> String {
  let mut sha = Sha256::new();
  sha.update(pkce_code_verifier);
  // NOTE: This is NO_PAD as per the spec.
  return BASE64_URL_SAFE_NO_PAD.encode(sha.finalize());
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::app_state::test_state;

  #[test]
  fn test_validate_email() {
    let normalized = validate_and_normalize_email_address(" fOO@test.org   ").unwrap();
    assert_eq!("fOO@test.org", normalized);

    assert!(validate_and_normalize_email_address("foo!test.org").is_err());

    assert_eq!(
      strip_plus_email_addressing("foo+spam@test.org"),
      "foo@test.org"
    );
  }

  #[test]
  fn test_validate_redirect_impl() {
    let empty_site: Option<url::Url> = None;
    assert!(validate_redirect_impl(empty_site.as_ref(), &[], &[], "", true).is_err());
    assert!(validate_redirect_impl(empty_site.as_ref(), &[], &[], "/somewhere", false).is_ok());
    for bad in [
      "//bad.com",
      "/\\bad.com",
      "/\t/bad.com",
      "/\n/bad.com",
      "///bad.com",
    ] {
      assert!(validate_redirect_impl(empty_site.as_ref(), &[], &[], bad, true).is_err());
    }

    assert!(
      validate_redirect_impl(
        empty_site.as_ref(),
        &["custom".to_string()],
        &[],
        "custom://somewhere",
        false
      )
      .is_ok()
    );
    assert!(
      validate_redirect_impl(empty_site.as_ref(), &[], &[], "http://localhost", false).is_err()
    );
    assert!(
      validate_redirect_impl(empty_site.as_ref(), &[], &[], "http://127.0.0.1", false).is_err()
    );
    assert!(
      validate_redirect_impl(empty_site.as_ref(), &[], &[], "http://localhost", true).is_ok()
    );

    let site = Some(url::Url::parse("https://test.org").unwrap());
    assert!(validate_redirect_impl(site.as_ref(), &[], &[], "/somewhere", false).is_ok());
    assert!(
      validate_redirect_impl(site.as_ref(), &[], &[], "https://test.org/somewhere", false).is_ok()
    );
    assert!(
      validate_redirect_impl(
        site.as_ref(),
        &[],
        &[],
        "https://other.org/somewhere",
        false
      )
      .is_err()
    );
    assert!(
      validate_redirect_impl(
        site.as_ref(),
        &[],
        &[],
        "custom://test.org/somewhere",
        false
      )
      .is_err()
    );
    assert!(
      validate_redirect_impl(
        site.as_ref(),
        &["custom".to_string()],
        &[],
        "custom://test.org/somewhere",
        false
      )
      .is_ok()
    );
    assert!(
      validate_redirect_impl(
        site.as_ref(),
        &[],
        &["https://test.org/somewhere".to_string()],
        "https://test.org/somewhere",
        false
      )
      .is_ok()
    );
  }

  #[tokio::test]
  async fn test_validate_redirect() {
    let state = test_state(None).await.unwrap();

    assert!(validate_redirect::<String>(&state, None).is_ok());
    assert!(validate_redirect(&state, Some("invalid")).is_err());

    let redirect = "https://test.org";
    assert!(validate_redirect(&state, Some(redirect)).is_ok());
    assert!(validate_redirect(&state, Some("http://invalid.org")).is_err());

    for loopback in ["http://localhost", "http://127.0.0.1"] {
      assert!(validate_redirect(&state, Some(loopback)).is_ok());
    }

    assert!(validate_redirect(&state, Some("invalid://something")).is_err());
    let custom = "test-scheme://something";
    assert!(validate_redirect(&state, Some(custom)).is_ok());
  }
}

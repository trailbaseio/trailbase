use askama::Template;
use askama::filters::Safe;
use itertools::Itertools;
use rust_embed::RustEmbed;
use trailbase_auth_config::OAuthProvider;

pub use trailbase_auth_config::{LoginIdentifier, RegistrationIdentifier};

#[derive(RustEmbed, Clone)]
#[folder = "ui/dist/"]
pub struct AuthAssets;

/// Render a slice of tuples into an unescpaed query string.
///
/// Careful, this should only be used on safe, static inputs only. We want HTML
/// escaping by default, it's safer for dynamic inputs like `alert`.
pub fn render_safe_query_params(params: &[(&str, &str)]) -> Safe<String> {
  if params.is_empty() {
    return Safe(String::new());
  }
  return Safe(format!(
    "?{}",
    params.iter().map(|(k, v)| format!("{k}={v}")).join("&")
  ));
}

#[derive(Template)]
#[template(path = "login/index.html")]
pub struct LoginTemplate<'a> {
  pub state: String,
  pub alert: &'a str,
  pub enable_registration: bool,
  pub enable_otp: bool,
  pub login_identifier: LoginIdentifier,
  pub oauth_providers: &'a [OAuthProvider],
  pub oauth_query_params: &'a [(&'a str, &'a str)],
  pub title: Option<&'a str>,
  pub icon_url: Option<&'a str>,
}

#[derive(Template)]
#[template(path = "login_mfa/index.html")]
pub struct LoginMfaTemplate<'a> {
  pub state: String,
  pub alert: &'a str,
}

#[derive(Template)]
#[template(path = "otp/request/index.html")]
pub struct OtpRequestTemplate<'a> {
  pub state: String,
  pub alert: &'a str,
}

#[derive(Template)]
#[template(path = "otp/login/index.html")]
pub struct OtpLoginTemplate<'a> {
  pub state: String,
  pub alert: &'a str,
  pub code: &'a str,
}

#[derive(Template)]
#[template(path = "register/index.html")]
pub struct RegisterTemplate<'a> {
  pub state: String,
  pub alert: &'a str,
  pub registration_identifier: RegistrationIdentifier,
}

#[derive(Template)]
#[template(path = "reset_password/request/index.html")]
pub struct ResetPasswordRequestTemplate<'a> {
  pub state: String,
  pub alert: &'a str,
}

#[derive(Template)]
#[template(path = "reset_password/update/index.html")]
pub struct ResetPasswordUpdateTemplate<'a> {
  pub state: String,
  pub alert: &'a str,
}

#[derive(Template)]
#[template(path = "change_password/index.html")]
pub struct ChangePasswordTemplate<'a> {
  pub state: String,
  pub alert: &'a str,
}

#[derive(Template)]
#[template(path = "change_email/index.html")]
pub struct ChangeEmailTemplate<'a> {
  pub state: String,
  pub alert: &'a str,
}

#[derive(Template)]
#[template(path = "change_username/index.html")]
pub struct ChangeUsernameTemplate<'a> {
  pub state: String,
  pub alert: &'a str,
}

#[derive(Template)]
#[template(path = "unlink/update/index.html")]
pub struct UnlinkOAuthUpdateTemplate<'a> {
  pub state: String,
  pub alert: &'a str,
}

pub fn hidden_input<T>(name: &str, value: Option<T>) -> String
where
  T: AsRef<str>,
{
  if let Some(value) = value {
    return format!(
      r#"<input name="{name}" type="hidden" value="{value}" />"#,
      value = value.as_ref()
    );
  }
  return "".to_string();
}

pub fn redirect_uri<T>(redirect_uri: Option<T>) -> String
where
  T: AsRef<str>,
{
  return hidden_input("redirect_uri", redirect_uri);
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn test_login_template_escaping() {
    let state = hidden_input("TEST", Some("FOO"));
    let alert = "<><>";
    let redirect_uri = "http://localhost:42";

    let template = LoginTemplate {
      state: state.clone(),
      alert,
      enable_registration: true,
      enable_otp: true,
      login_identifier: LoginIdentifier::EmailOrUsername,
      oauth_providers: &[],
      oauth_query_params: &[("redirect_uri", redirect_uri)],
      title: Some("test"),
      icon_url: Some("https://picsum.photos/300/200"),
    }
    .render()
    .unwrap();

    assert!(template.contains(&state), "{template}"); // Not escaped.
    assert!(!template.contains(&redirect_uri), "{template}"); // Not escaped.
    // Missing because no oauth provider given.
    assert!(!template.contains("foo=bar"), "{template}"); // Not escaped.
    assert!(!template.contains(alert), "{template}"); // Is escaped.

    let oauth_template = LoginTemplate {
      state: state.clone(),
      alert: "",
      enable_registration: false,
      enable_otp: false,
      login_identifier: LoginIdentifier::OnlyEmail,
      oauth_providers: &[OAuthProvider {
        name: "name".to_string(),
        display_name: "Fancy Name".to_string(),
        img_name: "oidc".to_string(),
      }],
      oauth_query_params: &[("redirect_uri", redirect_uri), ("foo", "bar")],
      title: None,
      icon_url: None,
    }
    .render()
    .unwrap();

    assert!(oauth_template.contains(&state), "{template}"); // Not escaped.
    assert!(oauth_template.contains(&redirect_uri), "{template}"); // Not escaped.
    assert!(oauth_template.contains("foo=bar"), "{template}"); // Not escaped.
  }

  #[test]
  fn test_login_mfa_template_escaping() {
    let state = hidden_input("TEST", Some("FOO"));
    let alert = "<><>";
    let redirect_uri = "http://localhost:42";

    let template = LoginMfaTemplate {
      state: state.clone(),
      alert,
    }
    .render()
    .unwrap();

    assert!(template.contains(&state), "{template}"); // Not escaped.
    assert!(!template.contains(&redirect_uri), "{template}"); // Not escaped.
    // Missing because no oauth provider given.
    assert!(!template.contains("foo=bar"), "{template}"); // Not escaped.
    assert!(!template.contains(alert), "{template}"); // Is escaped.
  }

  #[test]
  fn test_register_template_escaping() {
    let state = hidden_input("TEST", Some("FOO"));
    let alert = "<><>";

    let template = RegisterTemplate {
      state: state.clone(),
      alert,
      registration_identifier: RegistrationIdentifier::OnlyEmail,
    }
    .render()
    .unwrap();

    assert!(template.contains(&state), "{template}"); // Not escaped.
    assert!(!template.contains(alert), "{template}"); // Is escaped.
  }

  #[test]
  fn test_reset_password_request_template_escaping() {
    let state = hidden_input("TEST", Some("FOO"));
    let alert = "<><>";

    let template = ResetPasswordRequestTemplate {
      state: state.clone(),
      alert,
    }
    .render()
    .unwrap();

    assert!(template.contains(&state), "{template}"); // Not escaped.
    assert!(!template.contains(alert), "{template}"); // Is escaped.
  }

  #[test]
  fn test_reset_password_update_template_escaping() {
    let state = hidden_input("TEST", Some("FOO"));
    let alert = "<><>";

    let template = ResetPasswordUpdateTemplate {
      state: state.clone(),
      alert,
    }
    .render()
    .unwrap();

    assert!(template.contains(&state), "{template}"); // Not escaped.
    assert!(!template.contains(alert), "{template}"); // Is escaped.
  }

  #[test]
  fn test_change_password_template_escaping() {
    let state = hidden_input("TEST", Some("FOO"));
    let alert = "<><>";

    let template = ChangePasswordTemplate {
      state: state.clone(),
      alert,
    }
    .render()
    .unwrap();

    assert!(template.contains(&state), "{template}"); // Not escaped.
    assert!(!template.contains(alert), "{template}"); // Is escaped.
  }

  #[test]
  fn test_change_email_template_escaping() {
    let state = hidden_input("TEST", Some("FOO"));
    let alert = "<><>";

    let template = ChangeEmailTemplate {
      state: state.clone(),
      alert,
    }
    .render()
    .unwrap();

    assert!(template.contains(&state), "{template}"); // Not escaped.
    assert!(!template.contains(alert), "{template}"); // Is escaped.
  }
}

use clap::{Args, Parser, Subcommand, ValueEnum, ValueHint};
use clap_complete::{ArgValueCompleter, CompletionCandidate, Shell};

use trailbase::api::JsonSchemaMode;

#[derive(ValueEnum, Clone, Copy, Debug)]
pub enum JsonSchemaModeArg {
  /// Insert mode.
  Insert,
  /// Read/Select mode.
  Select,
  /// Update mode.
  Update,
}

impl From<JsonSchemaModeArg> for JsonSchemaMode {
  fn from(value: JsonSchemaModeArg) -> Self {
    match value {
      JsonSchemaModeArg::Insert => Self::Insert,
      JsonSchemaModeArg::Select => Self::Select,
      JsonSchemaModeArg::Update => Self::Update,
    }
  }
}

/// Command line arguments for TrailBase's CLI.
///
/// NOTE: a good rule of thumb for thinking of proto config vs CLI options: if it requires a
/// server restart, it should probably be a CLI option and a config option otherwise.
#[derive(Parser, Debug, Clone, Default)]
#[command(name = "trail", version, about, long_about = None, disable_version_flag = true)]
pub struct CommandLineArgs {
  /// Directory for runtime files including the databases. Will be created by TrailBase if dir
  /// doesn't exist.
  #[arg(long, env, value_hint = ValueHint::DirPath)]
  pub depot: Option<std::path::PathBuf>,

  /// DEPRECATED: Use --depot instead
  #[arg(long, env, hide = true, value_hint = ValueHint::DirPath)]
  pub data_dir: Option<std::path::PathBuf>,

  /// Public url used to access TrailBase. This is necessary for sending valid auth emails and
  /// OAuth2 redirects, i.e. after users authenticating externally.
  #[arg(long, env, value_hint = ValueHint::Url)]
  pub public_url: Option<url::Url>,

  /// Print `trail` version.
  #[arg(long)]
  pub version: bool,

  /// Generate shell auto-completion files.
  ///
  /// $ trail --sell-completion=bash | sudo tee /usr/share/bash-completion/completions/trail
  ///
  /// $ trail --sell-completion=zsh | sudo tee /usr/local/share/zsh/site-functions/_trail
  ///
  /// Any location in $FPATH will do. The leading "_" is critical.
  #[arg(long, value_enum)]
  pub shell_completion: Option<Shell>,

  #[command(subcommand)]
  pub cmd: Option<SubCommands>,
}

#[derive(Subcommand, Debug, Clone)]
pub enum SubCommands {
  /// Starts the HTTP server.
  Run(ServerArgs),
  /// Export JSON Schema definitions.
  Schema(JsonSchemaArgs),
  /// Export OpenAPI definitions.
  #[command(name = "openapi")]
  OpenApi {
    #[command(subcommand)]
    cmd: Option<OpenApiSubCommands>,
  },
  /// Manages database migrations.
  Migration {
    #[command(subcommand)]
    cmd: Option<MigrationCommands>,
  },
  /// Creates new empty migration file.
  Tenant {
    #[command(subcommand)]
    cmd: Option<TenantCommands>,
  },
  /// Manage admin users (list, demote, promote).
  Admin {
    #[command(subcommand)]
    cmd: Option<AdminSubCommands>,
  },
  /// Manage users. Unlike the admin UI this will also let you change admin users.
  User {
    #[command(subcommand)]
    cmd: Option<UserSubCommands>,
  },
  /// Programmatically send emails.
  Email(EmailArgs),
  /// Manage WASM components
  Components {
    #[command(subcommand)]
    cmd: Option<ComponentSubCommands>,
  },
  /// Manage backups.
  Backups {
    #[command(subcommand)]
    cmd: Option<BackupSubCommands>,
  },
  /// Starts a local MCP server connected to a running TrailBase server @[ADDRESS].
  #[cfg(feature = "mcp")]
  Mcp {
    /// URL of the TrailBase server the MCP talks to (Default: http://localhost:4000).
    #[arg(value_hint = ValueHint::Url)]
    address: Option<String>,
    /// Credentials (auth+refresh tokens) of an admin user to authenticate requests to the
    /// TrailBase server. Either from the admin UI's profile dialog or `trail user mint`.
    /// For example:
    ///   `trail mcp --tokens=$(trail --depot=client/testfixture user mint admin@localhost)`
    #[arg(long, env, conflicts_with = "user", required_unless_present = "user")]
    tokens: Option<String>,
    /// When the `--depot` is accessible, tokens can be minted internally for a given user.
    #[arg(long)]
    user: Option<String>,
  },
}

#[derive(Args, Clone, Debug)]
pub struct ServerArgs {
  /// Socket address the HTTP server binds to, e.g. "0.0.0.0:80" for TCP or "unix:/tmp/tb.sock" for
  /// UDS (Default: localhost:4000).
  #[arg(short, long, env, default_value = "localhost:4000",  value_hint = clap::ValueHint::Other, add = ArgValueCompleter::new(host_and_port_completer))]
  pub address: String,

  /// Optional socket address to start a separately served admin server for both UI and APIs.
  #[arg(long, env)]
  pub admin_address: Option<String>,

  /// Optional path to static assets that will be served at the HTTP root.
  #[arg(long, env, value_hint = ValueHint::DirPath)]
  pub public_dir: Option<String>,

  /// Enable SPA fallback: serve index.html for routes (paths without file extensions).
  /// File requests (e.g., /favicon.ico) will still return 404 if not found.
  /// Use with --public-dir.
  #[arg(long, env, default_value_t = false)]
  pub spa: bool,

  /// Optional path to MaxmindDB geoip database. Can be used to map logged IPs to a geo location.
  #[arg(long, env, value_hint = ValueHint::FilePath)]
  pub geoip_db_path: Option<std::path::PathBuf>,

  /// Start with DBs and config in read-only mode, i.e. all writes will fail. Only supported with
  /// SQLite. Writes to the HTTP access logs DB are excluded.
  #[arg(long)]
  pub read_only: bool,

  /// Use permissive CORS and cookies to allow for cross-origin requests when developing the UI
  /// using externally hosted UI, e.g. using a dev server.
  #[arg(long)]
  pub dev: bool,

  /// In demo mode, PII will be redacted from the logs.
  #[arg(long)]
  pub demo: bool,

  #[arg(long, default_value_t = false)]
  pub stderr_logging: bool,

  /// Limit the set of allowed origins the HTTP server will answer to.
  #[arg(long, default_value = "*")]
  pub cors_allowed_origins: Vec<String>,

  /// Number of threads the WASM runtime uses (Default: #cpus).
  #[arg(long, env)]
  pub runtime_threads: Option<usize>,

  /// Optional list of additional WASM components to load besides `<depot>/wasm/*.wasm`.
  #[arg(long, env, value_hint = ValueHint::FilePath)]
  pub runtime_extra_components: Option<Vec<std::path::PathBuf>>,

  /// Optional path to sandboxed root Filesystem accessible by WASM guests.
  #[arg(long, env, value_hint = ValueHint::DirPath)]
  pub runtime_root_fs: Option<std::path::PathBuf>,

  /// Postgres URL, like: postgresql://<user>:<pass>@localhost:<port>/<db>.
  #[arg(long, env, value_hint = ValueHint::Url)]
  pub experimental_pg: Option<String>,
}

#[derive(Args, Clone, Debug)]
pub struct JsonSchemaArgs {
  /// Name of the table to infer the JSON Schema from.
  pub api: String,

  /// Use-case for the type that determines which columns/fields will be required [Default:
  /// Insert].
  #[arg(long, env)]
  pub mode: Option<JsonSchemaModeArg>,
}

#[derive(Args, Clone, Debug)]
pub struct EmailArgs {
  /// Receiver address, e.g. foo@bar.baz.
  #[arg(long, env)]
  pub to: String,

  /// Subject line of the email to be sent.
  #[arg(long, env)]
  pub subject: String,

  /// Email body, i.e. the actual message.
  #[arg(long, env)]
  pub body: String,
}

#[derive(Subcommand, Debug, Clone)]
pub enum OpenApiSubCommands {
  Print {
    /// Include admin endpoints.
    #[arg(long)]
    admin: bool,
  },
}

#[derive(Subcommand, Debug, Clone)]
pub enum MigrationCommands {
  /// Creates a new versioned migration file under <depot>/migrations/<db>.
  New {
    /// Optional database name (Default: "main").
    db: Option<String>,
    /// Optional suffix used for the generated migration file: U<timestamp>__<suffix>.sql.
    suffix: Option<String>,
  },
  /// Applies all migrations w/o starting a server.
  Apply,
}

#[derive(Subcommand, Debug, Clone)]
pub enum TenantCommands {
  /// Creates a new template, i.e. a group of DB schemas/migrations tenants refer to.
  NewTemplate {
    /// Name of new template.
    name: String,
    /// Optional suffix used for the generated migration file: <templates>/<name>/U<timestamp>__<suffix>.sql.
    suffix: Option<String>,
  },
  /// Creates a new versioned migration for the given `template`.
  NewMigration {
    template: String,
    /// Optional suffix used for the generated migration file: <templates>/<template>/U<timestamp>__<suffix>.sql.
    suffix: Option<String>,
  },
  /// Creates a new tenant using the given template
  NewTenant {
    /// Name of new tenant.
    name: String,
    /// Name of template the tenant uses.
    #[arg(long)]
    template: String,
  },
}

#[derive(Subcommand, Debug, Clone)]
pub enum AdminSubCommands {
  /// Lists admin users.
  List,
  /// Demotes admin user to normal user.
  Demote {
    /// Admin in question, either email, username or UUID.
    user: String,
  },
  /// Promotes user to admin.
  Promote {
    /// User in question, either email, username or UUID.
    user: String,
  },
}

// TODO: Add "create user" (low priority since users can be created via the UI).
#[derive(Subcommand, Debug, Clone)]
pub enum UserSubCommands {
  /// Change a user's password.
  ChangePassword {
    /// User in question, either email, username or UUID.
    user: String,
    /// New password to set for user.
    password: String,
  },
  /// Change a user's email.
  ChangeEmail {
    /// User in question, either email, username or UUID.
    user: String,
    /// New email address to set for user.
    new_email: String,
  },
  /// Change Username.
  ChangeUsername {
    /// User in question, either email, username or UUID.
    user: String,
    /// New username .
    new_username: String,
  },
  /// Adds a new and verified user.
  Add {
    /// Email address of the new user.
    email: String,
    /// Password - not checked against policies.
    password: String,
    /// User's verification state to set.
    #[arg(long, default_value = "true")]
    verified: bool,
  },
  /// Change a user's verification state.
  Verify {
    /// Email address of the new user.
    email: String,
    /// User's verification state to set.
    #[arg(long, default_value = "true")]
    verified: bool,
  },
  /// Delete a user.
  Delete {
    /// User in question, either email, username or UUID.
    user: String,
  },
  /// Add user to tenant.
  AddToTenant {
    /// User in question, either email, username or UUID.
    user: String,
    /// Tenant in question, either name or UUID.
    tenant: String,
  },
  /// Remove user from tenant.
  RemoveFromTenant {
    /// User in question, either email, username or UUID.
    user: String,
    /// Tenant in question, either name or UUID.
    tenant: String,
  },
  /// Invalidate user session, thus requiring them to re-auth when their auth token expires.
  InvalidateSession {
    /// User in question, either email, username or UUID.
    user: String,
  },
  /// Mint tokens for the given user: auth & refresh.
  Mint {
    /// User in question, either email, username or UUID.
    user: String,
  },
  /// Import users from a file.
  Import {
    /// In dry-run mode users will only be validated and not imported.
    #[arg(long, short = 'n', default_value_t = false)]
    dry_run: bool,
    /// Path to Auth0 exported users as ND JSON file.
    #[arg(long)]
    auth0_json: Option<String>,
  },
  /// Export users to stdout.
  Export,
}

#[derive(Subcommand, Debug, Clone)]
pub enum ComponentSubCommands {
  /// Add new WASM component.
  Add {
    /// File-system path or url for wasm component to install.
    reference: String,
  },
  /// Remove/delete WASM component.
  Remove { reference: String },
  /// List available first-party components.
  List,
  /// List installed components.
  Installed,
  /// Update all installed first-party components.
  Update,
}

#[derive(Subcommand, Debug, Clone)]
pub enum BackupSubCommands {
  /// List backups.
  List,
  /// Trigger a new backup
  Trigger,
  /// List available first-party components.
  Restore {
    /// Backup to restore.
    timestamp: i64,
  },
}

fn host_and_port_completer(current: &std::ffi::OsStr) -> Vec<CompletionCandidate> {
  let Some(current) = current.to_str() else {
    return Vec::new();
  };

  const DEFAULTS: &[&str] = &["localhost:4000", "0.0.0.0:4000"];

  if current.is_empty() {
    return DEFAULTS.iter().map(CompletionCandidate::new).collect();
  }

  if !current.contains(":") {
    for default in DEFAULTS {
      if default.starts_with(current) {
        return vec![CompletionCandidate::new(default)];
      }
    }

    return vec![CompletionCandidate::new(format!("{current}:4000"))];
  }

  return Vec::new();
}

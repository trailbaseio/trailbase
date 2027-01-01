#![allow(clippy::needless_return)]

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use base64::prelude::*;
use chrono::TimeZone;
use clap::{CommandFactory, Parser};
use clap_complete::{CompleteEnv, generate};
use compact_str::CompactString;
use itertools::Itertools;
use serde::Serialize;
use std::io::Write;
use std::str::FromStr;
use trailbase::api::cli::{TenantReference, UserReference};
use trailbase::api::{self, Email, JsonSchemaMode};
use trailbase::config::proto::{self, Config};
use trailbase::constants::USER_TABLE;
use trailbase::{AppState, DataDir, DbUser, InitArgs, Server, ServerOptions, SocketAddr};
use trailbase_wasm_component_repo::{
  ComponentReference, download_component, find_component, find_component_by_filename,
  install_wasm_component, list_installed_wasm_components, repo,
};

use trailbase_cli::{
  AdminSubCommands, BackupSubCommands, CommandLineArgs, ComponentSubCommands, MigrationCommands,
  OpenApiSubCommands, SubCommands, TenantCommands, UserSubCommands,
};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

fn init_logger(dev: bool, base_level: Option<&str>) {
  // NOTE: "scanner" is a spammy custom log target of the lemon SQLite parser:
  //  https://github.com/gwenn/lemon-rs/blob/f1b3ff556ca503152f948dbf63e644dd163b5e21/src/lexer/scan.rs#L156
  let default = format!(
    "{},trailbase_refinery=warn,tracing::span=warn,scanner=warn",
    base_level.unwrap_or("info")
  );

  env_logger::Builder::from_env(if dev {
    env_logger::Env::new().default_filter_or(format!("{default},trailbase=debug"))
  } else {
    env_logger::Env::new().default_filter_or(default)
  })
  .format_timestamp_micros()
  .init();
}

async fn async_main(
  cmd: SubCommands,
  data_dir: DataDir,
  public_url: Option<url::Url>,
  wasm_tokio_runtime: Option<tokio::runtime::Handle>,
) -> Result<(), BoxError> {
  match cmd {
    SubCommands::Run(cmd) => {
      // First set up SQLite C extensions auto-loading for `sqlean` and `sqlite-vec`.
      let status = unsafe { rusqlite::ffi::sqlite3_auto_extension(Some(init_vector_search)) };
      if status != 0 {
        return Err("Failed to load extensions".into());
      }

      if cmd.read_only && cmd.experimental_pg.is_some() {
        return Err("--read-only + PG is not supported".into());
      }

      let (_new, state) = AppState::init(InitArgs {
        data_dir: data_dir.clone(),
        public_url: if cmd.dev {
          public_url.or_else(|| url::Url::parse(&format!("http://{}", cmd.address)).ok())
        } else {
          public_url.clone()
        },
        geoip_db_path: cmd.geoip_db_path.clone(),
        read_only: cmd.read_only,
        dev: cmd.dev,
        demo: cmd.demo,
        wasm_tokio_runtime,
        wasm_extra_components: cmd.runtime_extra_components,
        wasm_filesystem_root: cmd.runtime_root_fs.clone(),
        pg_uri: cmd.experimental_pg.clone(),
      })
      .await?;

      let app = Server::init(
        state,
        SocketAddr::parse(&cmd.address)?,
        ServerOptions {
          admin_address: cmd
            .admin_address
            .map(|a| SocketAddr::parse(&a))
            .transpose()?,
          public_dir: cmd.public_dir.map(|p| p.into()),
          public_dir_spa: cmd.spa,
          log_responses: cmd.dev || cmd.stderr_logging,
          cors_allowed_origins: cmd.cors_allowed_origins,
          tls_key: None,
          tls_cert: None,
          custom_router: None,
        },
      )
      .await?;

      app.serve().await?;
    }
    SubCommands::OpenApi { cmd } => match cmd {
      Some(OpenApiSubCommands::Print { admin }) => {
        let config = config_textproto_or_default(&data_dir);
        let json = trailbase::openapi::build_api_definitions_from_config(
          &config,
          trailbase_sqlite::ConnectionType::Sqlite,
          admin,
        )
        .to_pretty_json()?;
        println!("{json}");
      }
      None => {
        CommandLineArgs::command()
          .find_subcommand_mut("openapi")
          .map(|cmd| cmd.print_help());
      }
    },
    SubCommands::Schema(cmd) => {
      let (_new_db, state) = AppState::init(InitArgs {
        data_dir,
        public_url,
        ..Default::default()
      })
      .await?;

      let api_name = &cmd.api;
      let Some(api) = state.lookup_record_api(api_name) else {
        return Err(format!("Could not find api: '{api_name}'").into());
      };

      let mode: Option<JsonSchemaMode> = cmd.mode.map(|m| m.into());

      let json_schema = trailbase::api::build_api_json_schema(&state, &api, mode)?;

      println!("{}", serde_json::to_string_pretty(&json_schema)?);
    }
    SubCommands::Migration { cmd } => {
      match cmd {
        Some(MigrationCommands::New { db, suffix }) => {
          let dir = data_dir
            .migrations_path()
            .join(db.as_deref().unwrap_or("main"));
          if !dir.exists() {
            std::fs::create_dir_all(&dir)?;
          }

          write_new_migration_file(&dir, suffix.as_deref())?;
        }
        Some(MigrationCommands::Apply) => {
          let (new_db, _state) = AppState::init(InitArgs {
            data_dir,
            public_url,
            ..Default::default()
          })
          .await?;

          if new_db {
            eprintln!("Fresh database initialized");
          } else {
            eprintln!("Migrations applied");
          }
        }
        None => {
          CommandLineArgs::command()
            .find_subcommand_mut("migration")
            .map(|cmd| cmd.print_help());
        }
      };
    }
    SubCommands::Tenant { cmd } => {
      let (_new_db, state) = AppState::init(InitArgs {
        data_dir,
        public_url,
        ..Default::default()
      })
      .await?;

      match cmd {
        Some(TenantCommands::NewTemplate { name, suffix }) => {
          let mut config = (**state.get_config()).clone();
          config.tenant_templates.push(proto::TenantTemplateConfig {
            name: Some(name.clone()),
          });
          state.validate_and_update_config(config, None).await?;

          let dir = state.data_dir().template_migrations_dir(&name);
          if !dir.exists() {
            std::fs::create_dir_all(&dir)?;
          }

          write_new_migration_file(&dir, suffix.as_deref())?;
        }
        Some(TenantCommands::NewMigration { template, suffix }) => {
          if state
            .get_config()
            .tenant_templates
            .iter()
            .find(|t| t.name.as_deref() == Some(&template))
            .is_none()
          {
            return Err("template not found".into());
          }

          let dir = state.data_dir().template_migrations_dir(&template);
          if !dir.exists() {
            std::fs::create_dir_all(&dir)?;
          }

          write_new_migration_file(&dir, suffix.as_deref())?;
        }
        Some(TenantCommands::NewTenant { name, template }) => {
          trailbase::api::create_new_tenant(&state, template, name).await?;
        }
        None => {
          CommandLineArgs::command()
            .find_subcommand_mut("tenant")
            .map(|cmd| cmd.print_help());
        }
      }
    }
    SubCommands::Admin { cmd } => {
      let (_new_db, state) = AppState::init(InitArgs {
        data_dir,
        public_url,
        ..Default::default()
      })
      .await?;

      match cmd {
        Some(AdminSubCommands::List) => {
          let users: Vec<DbUser> = state
            .user_conn()
            .read_query_rows(format!("SELECT * FROM {USER_TABLE} WHERE admin > 0"), ())
            .await?
            .into_iter()
            .map(DbUser::from_row)
            .collect::<Result<_, _>>()?;

          println!("{: >36}\temail\tusername\tcreated\tupdated", "id");
          for user in users {
            let id = user.uuid();

            println!(
              "{id}\t{email}\t{username}\t{created:?}\t{updated:?}",
              email = user.email.as_deref().unwrap_or("-"),
              username = user.username.as_deref().unwrap_or("-"),
              created = chrono::Utc.timestamp_opt(user.created, 0),
              updated = chrono::Utc.timestamp_opt(user.updated, 0),
            );
          }
        }
        Some(AdminSubCommands::Demote { user }) => {
          let id =
            api::cli::demote_admin_to_user(state.user_conn(), UserReference::parse(user)?).await?;

          eprintln!("Demoted admin to user for '{id}'");
        }
        Some(AdminSubCommands::Promote { user }) => {
          let id =
            api::cli::promote_user_to_admin(state.user_conn(), UserReference::parse(user)?).await?;

          eprintln!("Promoted user to admin for '{id}'");
        }
        None => {
          CommandLineArgs::command()
            .find_subcommand_mut("admin")
            .map(|cmd| cmd.print_help());
        }
      };
    }
    SubCommands::User { cmd } => {
      let (_new_db, state) = AppState::init(InitArgs {
        data_dir,
        public_url,
        ..Default::default()
      })
      .await?;

      match cmd {
        Some(UserSubCommands::ChangePassword { user, password }) => {
          let id =
            api::cli::change_password(state.user_conn(), UserReference::parse(user)?, &password)
              .await?;

          eprintln!("Updated password for '{id}'");
        }
        Some(UserSubCommands::ChangeEmail { user, new_email }) => {
          let id =
            api::cli::change_email(state.user_conn(), UserReference::parse(user)?, &new_email)
              .await?;

          eprintln!("Updated email for '{id}'");
        }
        Some(UserSubCommands::ChangeUsername { user, new_username }) => {
          api::cli::change_username(
            state.user_conn(),
            UserReference::parse(user)?,
            &new_username,
          )
          .await?;
        }
        Some(UserSubCommands::Add {
          email,
          password,
          verified,
        }) => {
          api::cli::add_user(state.user_conn(), &email, &password, verified).await?;

          eprintln!("Added user '{email}'");
        }
        Some(UserSubCommands::Verify { email, verified }) => {
          let id = api::cli::set_verified(state.user_conn(), &email, verified).await?;

          eprintln!("Set verified={verified} for '{id}'");
        }
        Some(UserSubCommands::Delete { user }) => {
          api::cli::delete_user(state.user_conn(), UserReference::parse(&user)?).await?;

          eprintln!("Deleted user '{user}'");
        }
        Some(UserSubCommands::AddToTenant { user, tenant }) => {
          let user = UserReference::parse(user)?;
          let tenant = TenantReference::parse(tenant)?;

          trailbase::api::cli::add_user_to_tenant(state.user_conn(), user, tenant).await?;
        }
        Some(UserSubCommands::RemoveFromTenant { user, tenant }) => {
          let user = UserReference::parse(user)?;
          let tenant = TenantReference::parse(tenant)?;

          trailbase::api::cli::remove_user_from_tenant(state.user_conn(), user, tenant).await?;
        }
        Some(UserSubCommands::InvalidateSession { user }) => {
          api::cli::invalidate_sessions(
            state.user_conn(),
            state.session_conn(),
            UserReference::parse(&user)?,
          )
          .await?;

          eprintln!("Sessions invalidated for '{user}'");
        }
        Some(UserSubCommands::Mint { user }) => {
          let tokens = api::cli::mint_auth_tokens(&state, UserReference::parse(&user)?).await?;

          eprintln!(
            "\
              auth: \"Bearer {auth_token}\"\n\
              🔄: \"{refresh_token}\"\n\
            ",
            auth_token = tokens.auth_token,
            refresh_token = tokens.refresh_token.as_deref().unwrap_or("no-session"),
          );

          println!(
            "{}",
            BASE64_STANDARD.encode(serde_json::to_string(&tokens)?)
          );
        }
        Some(UserSubCommands::Import {
          dry_run,
          auth0_json,
        }) => {
          if let Some(auth0_json) = auth0_json {
            let contents = std::fs::read_to_string(&auth0_json)?;
            let users = trailbase_cli::import::read_auth0_nd_json(&contents)?;

            eprintln!("Importing {} users.", users.len());

            if !dry_run {
              api::cli::import_users(state.user_conn(), users).await?;
            }
          } else {
            return Err("Missing '--auth0_json' path".into());
          }
        }
        Some(UserSubCommands::Export) => {
          let users: Vec<DbUser> = state
            .user_conn()
            .read_query_rows("SELECT * FROM _user WHERE password_hash IS NOT NULL", ())
            .await?
            .into_iter()
            .map(DbUser::from_row)
            .collect::<Result<_, _>>()?;

          eprintln!("Found {} users.", users.len());

          #[derive(Serialize)]
          struct ExportUserCommon {
            id: uuid::Uuid,
            #[serde(skip_serializing_if = "Option::is_none")]
            username: Option<CompactString>,
            password_hash: CompactString,
            admin: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            totp_secret: Option<CompactString>,
            created: i64,
            updated: i64,
          }

          #[derive(Serialize)]
          struct WithEmail {
            email: CompactString,
            verified: bool,
            #[serde(flatten)]
            common: ExportUserCommon,
          }

          for user in users {
            let DbUser {
              id,
              email,
              unverified_email,
              username,
              password_hash,
              admin,
              totp_secret,
              created,
              updated,
              ..
            } = user;

            let Some(password_hash) = password_hash else {
              continue;
            };

            let common = ExportUserCommon {
              id: uuid::Uuid::from_bytes(id),
              username,
              password_hash,
              admin,
              totp_secret,
              created,
              updated,
            };

            // Write as JSONL (List), i.e. newline separated "array".
            let verified = unverified_email.is_none();
            if let Some(email) = email.or(unverified_email) {
              println!(
                "{}",
                serde_json::to_string(&WithEmail {
                  email,
                  verified,
                  common,
                })?
              );
            } else {
              println!("{}", serde_json::to_string(&common)?);
            }
          }
        }
        None => {
          CommandLineArgs::command()
            .find_subcommand_mut("user")
            .map(|cmd| cmd.print_help());
        }
      };
    }
    SubCommands::Email(cmd) => {
      let (_new_db, state) = AppState::init(InitArgs {
        data_dir,
        public_url,
        ..Default::default()
      })
      .await?;

      let email = Email::new(&state, &cmd.to, cmd.subject, cmd.body)?;
      email.send().await?;

      let c = state.get_config().email.clone();
      match (c.smtp_host, c.smtp_port, c.smtp_username, c.smtp_password) {
        (Some(host), Some(port), Some(username), Some(_)) => {
          eprintln!("Sent email using: {username}@{host}:{port}");
        }
        _ => {
          eprintln!("Sent email using system's sendmail");
        }
      };
    }
    SubCommands::Components { cmd } => {
      match cmd {
        Some(ComponentSubCommands::Add { reference }) => {
          let paths = match ComponentReference::from_str(&reference)? {
            ComponentReference::Name(name) => {
              let component_def = find_component(&name).ok_or("component not found")?;
              let (url, bytes) = download_component(&component_def).await?;

              let filename = url.path();
              install_wasm_component(&data_dir.wasm_path(), filename, std::io::Cursor::new(bytes))
                .await?
            }
            ComponentReference::Url(url) => {
              log::info!("Downloading {url}");
              let bytes = reqwest::get(url.clone()).await?.bytes().await?;
              install_wasm_component(
                &data_dir.wasm_path(),
                url.path(),
                std::io::Cursor::new(bytes),
              )
              .await?
            }
            ComponentReference::Path(path) => {
              let bytes = std::fs::read(&path)?;
              install_wasm_component(&data_dir.wasm_path(), &path, std::io::Cursor::new(bytes))
                .await?
            }
          };

          eprintln!("Added: {paths:?}");
        }
        Some(ComponentSubCommands::Remove { reference }) => {
          match ComponentReference::from_str(&reference)? {
            ComponentReference::Url(_) => {
              return Err("URLs not supported for component removal".into());
            }
            ComponentReference::Name(name) => {
              let component_def = find_component(&name).ok_or("component not found")?;
              let wasm_dir = data_dir.wasm_path();

              let filenames: Vec<_> = component_def
                .files
                .into_iter()
                .map(|f| wasm_dir.join(f))
                .collect();

              for filename in &filenames {
                std::fs::remove_file(filename)?;
              }
              eprintln!("Removed: {filenames:?}");
            }
            ComponentReference::Path(path) => {
              std::fs::remove_file(&path)?;

              eprintln!("Removed: {path:?}");
            }
          }
        }
        Some(ComponentSubCommands::List) => {
          println!("Components:\n\n{}", repo().iter().map(|c| &c.id).join("\n"));
        }
        Some(ComponentSubCommands::Installed) => {
          let components = list_installed_wasm_components(&data_dir.wasm_path())?;

          for component in components {
            let output = serde_json::to_string_pretty(
              &component
                .packages
                .iter()
                .filter(|p| {
                  return !matches!(p.namespace.as_str(), "wasi" | "root");
                })
                .collect::<Vec<_>>(),
            )?;

            println!(
              "{} - interfaces: {output}",
              component.path.to_string_lossy()
            );
          }
        }
        Some(ComponentSubCommands::Update) => {
          let installed_components = list_installed_wasm_components(&data_dir.wasm_path())?;

          for installed_component in installed_components {
            let Some(filename) = installed_component.path.file_name() else {
              continue;
            };

            let components_repo = repo();
            let Some(component_def) =
              find_component_by_filename(&components_repo, &filename.to_string_lossy())
            else {
              log::warn!(
                "Skipping {:?}, not a first-party component",
                installed_component.path
              );
              continue;
            };

            let (url, bytes) = download_component(&component_def).await?;
            let filename = url.path();
            let paths =
              install_wasm_component(&data_dir.wasm_path(), filename, std::io::Cursor::new(bytes))
                .await?;

            eprintln!("Updated : {paths:?}");
          }
        }
        _ => {
          CommandLineArgs::command()
            .find_subcommand_mut("components")
            .map(|cmd| cmd.print_help());
        }
      };
    }
    SubCommands::Backups { cmd } => match cmd {
      Some(BackupSubCommands::List) => {
        let backups = api::find_backups(&data_dir).await?;
        println!("Found {} backups", backups.len());

        for backup in backups {
          println!(
            "{}: @{} ({:?})",
            backup.timestamp.timestamp(),
            backup.timestamp,
            backup.path
          );
        }
      }
      Some(BackupSubCommands::Trigger) => {
        let (_new_db, state) = AppState::init(InitArgs {
          data_dir: data_dir.clone(),
          public_url,
          ..Default::default()
        })
        .await?;

        let backup_window_size =
          state.access_config(|c| c.server.backup_window_size.unwrap_or(5)) as usize;

        if backup_window_size == 0 {
          eprintln!("Skipping backup. Window size explicitly set to 0");
          return Ok(());
        }

        api::backup_all(&data_dir, state.connection_manager(), &state.get_config()).await?;
        api::delete_backups(&data_dir, backup_window_size).await?;

        eprintln!("Backup succeeded.");
      }
      Some(BackupSubCommands::Restore { timestamp }) => {
        let instant = chrono::DateTime::from_timestamp(timestamp, 0).ok_or("invalid timestamp")?;

        let backup = api::Backup {
          path: data_dir.backup_path().join(instant.timestamp().to_string()),
          timestamp: instant,
        };

        api::restore_all(&data_dir, &backup).await?;

        eprintln!("Backup restored.");
      }
      _ => {
        CommandLineArgs::command()
          .find_subcommand_mut("backups")
          .map(|cmd| cmd.print_help());
      }
    },
    #[cfg(feature = "mcp")]
    SubCommands::Mcp {
      address,
      tokens,
      user,
    } => {
      use trailbase_client::{Client, ClientOptions, Tokens};

      let address = url::Url::parse(address.as_deref().unwrap_or("http://localhost:4000"))?;
      let config = config_textproto_or_default(&data_dir);

      let tokens: Tokens = match (tokens, user) {
        (Some(tokens), None) => {
          let tokens = BASE64_STANDARD
            .decode(&tokens)
            .map_or(tokens, |b| String::from_utf8_lossy(&b).to_string());

          serde_json::from_str(&tokens)?
        }
        (None, Some(user)) => {
          let (_new_db, state) = AppState::init(InitArgs {
            data_dir,
            public_url,
            ..Default::default()
          })
          .await?;

          let trailbase::api::cli::AuthTokens {
            auth_token,
            refresh_token,
            csrf_token,
          } = api::cli::mint_auth_tokens(&state, UserReference::parse(&user)?).await?;

          Tokens {
            auth_token,
            refresh_token,
            csrf_token: Some(csrf_token),
          }
        }
        _ => {
          CommandLineArgs::command()
            .find_subcommand_mut("mcp")
            .map(|cmd| cmd.print_help());

          eprintln!("\nEither `--tokens` or `--user` (plus `--depot`) need to be provided");

          std::process::exit(1);
        }
      };

      let client = Client::new(
        address.clone(),
        Some(ClientOptions {
          tokens: Some(tokens),
          ..Default::default()
        }),
      )?;

      // Make sure tokens are valid and up-to-date.
      let refreshed = client.refresh().await?;
      eprintln!("tokens refreshed: {refreshed}");

      let json = trailbase::openapi::build_api_definitions_from_config(
        &config,
        trailbase_sqlite::ConnectionType::Sqlite,
        /* include_admin= */ true,
      )
      .to_json()?;

      let headers = {
        use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};

        let Some(Tokens {
          auth_token,
          refresh_token,
          csrf_token,
        }) = client.tokens()
        else {
          return Err("Missing tokens".into());
        };

        let mut headers = HeaderMap::new();
        headers.insert(
          AUTHORIZATION,
          HeaderValue::from_str(&format!("Bearer {auth_token}"))?,
        );
        if let Some(refresh_token) = refresh_token {
          headers.insert("Refresh-Token", HeaderValue::from_str(&refresh_token)?);
        }
        if let Some(csrf_token) = csrf_token {
          headers.insert("CSRF-Token", HeaderValue::from_str(&csrf_token)?);
        }

        headers
      };

      let mut server = rmcp_openapi::Server::builder()
        // QUESTION: Can we avoid the serialization/deserialization detour?
        .openapi_spec(serde_json::from_str(&json)?)
        .default_headers(headers)
        .base_url(address)
        // .authorization_mode(rmcp_openapi::AuthorizationMode::PassthroughSilent)
        .build();

      server.load_openapi_spec()?;

      // Serve over stdio instead of HTTP
      eprintln!("start listening on stdio");
      let service = rmcp::service::serve_server(
        trailbase_cli::mcp::McpServer::from(client, server),
        rmcp::transport::stdio(),
      )
      .await?;

      eprintln!("started waiting");

      // QUESTION: is this needed?
      service.waiting().await?;
    }
  }

  return Ok(());
}

fn main() -> Result<(), BoxError> {
  // Check if the `COMPLETE` env is set to handle dynamic CLI auto-completion.
  CompleteEnv::with_factory(CommandLineArgs::command)
    .bin("trail")
    .complete();

  // Install the process-wide rustls crypto provider. Since rustls 0.23.39 there is no more
  // implicit default. W/o this any TLS traffic incoming and outgoing (e.g. via WASM components)
  // would panic.
  tokio_rustls::rustls::crypto::aws_lc_rs::default_provider()
    .install_default()
    .expect("Failed to install rustls crypto");

  let CommandLineArgs {
    data_dir,
    depot,
    public_url,
    version,
    cmd,
    shell_completion,
  } = CommandLineArgs::parse();

  let mut warn_data_dir = false;
  let data_dir = if let Some(data_dir) = data_dir {
    assert!(
      depot.is_none(),
      "Cannot specify both: --data-dir and --depot."
    );

    warn_data_dir = true;
    data_dir
  } else if let Some(depot) = depot {
    depot
  } else {
    std::path::PathBuf::from(DataDir::DEFAULT)
  };

  if let Some(SubCommands::Run(ref cmd)) = cmd {
    init_logger(cmd.dev, Some("info"));
  } else {
    // For none-run-server commands, lower the log level to keep the spam at bay, e.g. SMTP
    // fallback.
    init_logger(false, Some("warn"));
  }

  // Need to delay warning until after logger was initialized.
  if warn_data_dir {
    log::warn!("--data_dir and $DATA_DIR are deprecated, use --depot and $DEPOT instead.");
  }

  if version {
    let version = trailbase_build::get_version_info!();
    let tag = version.git_version_tag.as_deref().unwrap_or("?");
    let date = version
      .git_commit_date
      .as_deref()
      .unwrap_or_default()
      .trim();

    println!("trail {tag} ({date})");
    println!("sqlite: {}", rusqlite::version());

    return Ok(());
  }

  if let Some(shell) = shell_completion {
    let mut cmd = CommandLineArgs::command();
    generate(shell, &mut cmd, "trail", &mut std::io::stdout());
    return Ok(());
  }

  let Some(cmd) = cmd else {
    let _ = CommandLineArgs::command().print_help();
    return Ok(());
  };

  let wasm_tokio_runtime = if let SubCommands::Run(ref cmd) = cmd {
    let num_threads: usize = cmd
      .runtime_threads
      .unwrap_or_else(|| std::thread::available_parallelism().map_or(0, |n| n.into()));

    if num_threads > 0 {
      log::info!("Created dedicated WASM runtime with {num_threads} threads");
      Some(
        tokio::runtime::Builder::new_multi_thread()
          .thread_name("WASM")
          .worker_threads(num_threads)
          .enable_all()
          .build()?,
      )
    } else {
      None
    }
  } else {
    None
  };

  let main_runtime = tokio::runtime::Builder::new_multi_thread()
    .enable_all()
    .build()?;

  main_runtime.block_on(async_main(
    cmd,
    DataDir(data_dir),
    public_url,
    wasm_tokio_runtime.as_ref().map(|rt| rt.handle().clone()),
  ))?;

  if let Some(wasm_tokio_runtime) = wasm_tokio_runtime {
    wasm_tokio_runtime.shutdown_timeout(tokio::time::Duration::from_secs(10));
  }

  return Ok(());
}

#[allow(unsafe_code)]
#[unsafe(no_mangle)]
extern "C" fn init_vector_search(
  _db: *mut rusqlite::ffi::sqlite3,
  _pz_err_msg: *mut *mut std::os::raw::c_char,
  _p_api: *const rusqlite::ffi::sqlite3_api_routines,
) -> ::std::os::raw::c_int {
  // Add sqlite-vec extension.
  unsafe {
    sqlite_vec::sqlite3_vec_init();
  }

  return 0;
}

fn config_textproto_or_default(data_dir: &DataDir) -> Config {
  return trailbase::config::maybe_load_config_textproto_unverified(data_dir)
    .ok()
    .flatten()
    .unwrap_or_else(Config::new_with_custom_defaults);
}

fn write_new_migration_file(dir: &std::path::Path, suffix: Option<&str>) -> Result<(), BoxError> {
  let path = dir.join(api::new_unique_migration_filename(
    suffix.unwrap_or("change"),
  ));
  let mut migration_file = std::fs::File::create_new(&path)?;
  migration_file.write_all(b"-- new database migration\n")?;

  eprintln!("Created empty migration file: {path:?}");

  return Ok(());
}

//! `sf server`: run and set up the control plane.

use std::{net::SocketAddr, path::PathBuf, time::Duration};

use anyhow::{Context, bail};
use clap::{Args, Subcommand, ValueEnum};
use sf_core::compute::{EgressDefault, IsolationLevel};
use sf_db::{
    AuditActor, AuditContext, AuditCredential, Db, ModelPriceRow, ProviderKind, Providers,
    SecretKey, Tenancy,
};
use sf_server::app::{self, ServerConfig};
use sf_server::voice;
use tokio_util::sync::CancellationToken;

use crate::voice_model;

/// Subcommands of `sf server`.
#[derive(Subcommand)]
pub enum ServerCommand {
    /// Run the control plane: API, node link, gateway, scheduler
    Run(RunArgs),
    /// First-run setup: create the admin, an org, a project, an API key and a node join token
    Bootstrap(BootstrapArgs),
    /// Issue a one-time node join token
    CreateJoinToken(CreateJoinTokenArgs),
    /// Store a model provider credential, encrypted
    AddProvider(AddProviderArgs),
    /// Set the price of a model, used to turn token counts into cost
    SetPrice(SetPriceArgs),
    /// Add or remove prepaid credit for an org
    GrantCredit(GrantCreditArgs),
    /// Set a user's sign-in password
    SetPassword(SetPasswordArgs),
    /// Download and verify the voice dictation model
    VoiceModel(VoiceModelArgs),
}

/// Connection to the database.
#[derive(Args)]
pub struct DatabaseArgs {
    /// Postgres connection URL
    #[arg(long, env = "SF_DATABASE_URL")]
    database_url: String,
}

/// The instance secret.
#[derive(Args)]
pub struct SecretArgs {
    /// 64 hex characters; encrypts provider credentials and signs session
    /// tokens. Generate one with `openssl rand -hex 32` and keep it safe.
    #[arg(long, env = "SF_SECRET_KEY", hide_env_values = true)]
    secret_key: String,
}

/// Arguments of `sf server run`.
#[derive(Args)]
pub struct RunArgs {
    #[command(flatten)]
    database: DatabaseArgs,
    #[command(flatten)]
    secret: SecretArgs,
    /// Address to listen on
    #[arg(long, env = "SF_LISTEN", default_value = "127.0.0.1:8080")]
    listen: SocketAddr,
    /// URL at which nodes reach this server; defaults to http://<listen>
    #[arg(long, env = "SF_PUBLIC_URL")]
    public_url: Option<String>,
    /// Directory for artifacts and large tool output
    #[arg(long, env = "SF_DATA_DIR", default_value = ".sf/data")]
    data_dir: PathBuf,
    /// Blob store URL: file:///abs/path or s3://bucket/prefix
    #[arg(long, env = "SF_BLOB_STORE")]
    blob_store: Option<String>,
    /// AWS region for the S3 blob store
    #[arg(long, env = "SF_S3_REGION")]
    s3_region: Option<String>,
    /// Endpoint URL for an S3-compatible blob store
    #[arg(long, env = "SF_S3_ENDPOINT")]
    s3_endpoint: Option<String>,
    /// Weakest isolation a session's computer may have
    #[arg(long, env = "SF_MIN_ISOLATION", value_enum, default_value = "micro-vm")]
    min_isolation: Isolation,
    /// Default outbound network policy for new computers
    #[arg(long, env = "SF_DEFAULT_EGRESS", value_enum, default_value = "allow")]
    default_egress: DefaultEgress,
    /// Directory containing the built web UI to serve
    #[arg(long, env = "SF_WEB_DIR")]
    web_dir: Option<PathBuf>,
    /// Allow provider test requests to reach non-public addresses
    #[arg(long, env = "SF_ALLOW_PRIVATE_PROVIDERS", default_value_t = false)]
    allow_private_providers: bool,
    /// Directory holding voice model files instead of <data-dir>/voice
    #[arg(long, env = "SF_VOICE_MODEL_DIR")]
    voice_model_dir: Option<PathBuf>,
}

/// Isolation levels accepted on the command line.
#[derive(Clone, Copy, ValueEnum)]
pub enum Isolation {
    /// Shared host kernel
    Container,
    /// Userspace kernel such as gVisor
    UserspaceKernel,
    /// Hardware-virtualised guest such as Firecracker
    MicroVm,
}

impl From<Isolation> for IsolationLevel {
    fn from(value: Isolation) -> Self {
        match value {
            Isolation::Container => Self::Container,
            Isolation::UserspaceKernel => Self::UserspaceKernel,
            Isolation::MicroVm => Self::MicroVm,
        }
    }
}

/// Default egress policies accepted on the command line.
#[derive(Clone, Copy, ValueEnum)]
pub enum DefaultEgress {
    /// Allow outbound traffic unless a host is denied
    Allow,
    /// Deny outbound traffic unless a host is allowed
    Deny,
}

impl From<DefaultEgress> for EgressDefault {
    fn from(value: DefaultEgress) -> Self {
        match value {
            DefaultEgress::Allow => Self::Allow,
            DefaultEgress::Deny => Self::Deny,
        }
    }
}

/// Arguments of `sf server bootstrap`.
#[derive(Args)]
pub struct BootstrapArgs {
    #[command(flatten)]
    database: DatabaseArgs,
    /// Email of the instance admin
    #[arg(long)]
    admin_email: String,
    /// Slug of the first org
    #[arg(long, default_value = "default")]
    org: String,
    /// Slug of the first project
    #[arg(long, default_value = "default")]
    project: String,
}

/// Arguments of `sf server create-join-token`.
#[derive(Args)]
pub struct CreateJoinTokenArgs {
    #[command(flatten)]
    database: DatabaseArgs,
    /// Name of the pool nodes join
    #[arg(long, default_value = "default")]
    pool: String,
    /// Slug of the org that owns the pool; omit for an instance pool
    #[arg(long)]
    org: Option<String>,
    /// Hours until the token expires
    #[arg(long, default_value_t = 24)]
    ttl_hours: u32,
}

/// Provider kinds accepted on the command line.
#[derive(Clone, Copy, ValueEnum)]
pub enum Kind {
    /// Anthropic Messages API
    Anthropic,
    /// OpenAI Chat Completions API
    Openai,
    /// Any OpenAI-compatible endpoint (OpenRouter, vLLM, …)
    OpenaiCompatible,
}

impl From<Kind> for ProviderKind {
    fn from(value: Kind) -> Self {
        match value {
            Kind::Anthropic => Self::Anthropic,
            Kind::Openai => Self::OpenAi,
            Kind::OpenaiCompatible => Self::OpenAiCompatible,
        }
    }
}

/// Arguments of `sf server add-provider`.
#[derive(Args)]
pub struct AddProviderArgs {
    #[command(flatten)]
    database: DatabaseArgs,
    #[command(flatten)]
    secret: SecretArgs,
    /// Name used in model ids: `<name>/<model>`
    #[arg(long)]
    name: String,
    /// Wire protocol of the provider
    #[arg(long, value_enum)]
    kind: Kind,
    /// Base URL; required for openai-compatible
    #[arg(long)]
    base_url: Option<String>,
    /// Org slug to grant access to; omit to allow every organisation
    #[arg(long)]
    org: Option<String>,
    /// Name of the environment variable holding the provider's API key. The
    /// key is never taken from the command line, where other users could see it.
    #[arg(long)]
    api_key_env: String,
}

/// Arguments of `sf server set-price`.
#[derive(Args)]
pub struct SetPriceArgs {
    #[command(flatten)]
    database: DatabaseArgs,
    /// Wire protocol of the provider
    #[arg(long, value_enum)]
    kind: Kind,
    /// Model name as the provider knows it
    #[arg(long)]
    model: String,
    /// Dollars per million uncached input tokens
    #[arg(long)]
    input: f64,
    /// Dollars per million cached input tokens
    #[arg(long, default_value_t = 0.0)]
    cached_input: f64,
    /// Dollars per million output tokens
    #[arg(long)]
    output: f64,
}

/// Arguments of `sf server grant-credit`.
#[derive(Args)]
pub struct GrantCreditArgs {
    #[command(flatten)]
    database: DatabaseArgs,
    /// Org slug
    #[arg(long)]
    org: String,
    /// Amount in dollars; negative values remove credit
    #[arg(long, allow_negative_numbers = true)]
    dollars: f64,
}

/// Arguments of `sf server set-password`.
#[derive(Args)]
pub struct SetPasswordArgs {
    #[command(flatten)]
    database: DatabaseArgs,
    /// Email of the user whose password to set
    #[arg(long)]
    email: String,
    /// Name of the environment variable holding the password. The password is
    /// never taken from the command line, where other users could see it.
    #[arg(long)]
    password_env: String,
}

/// Arguments of `sf server voice-model`.
#[derive(Args)]
pub struct VoiceModelArgs {
    #[command(subcommand)]
    command: VoiceModelCommand,
}

/// Subcommands of `sf server voice-model`.
#[derive(Subcommand)]
pub enum VoiceModelCommand {
    /// Download and verify the speech model files
    Fetch(VoiceModelFetchArgs),
    /// Check the installed speech model files
    Verify(VoiceModelVerifyArgs),
}

/// Directory options shared by `sf server voice-model` commands.
#[derive(Args)]
pub struct VoiceModelDirArgs {
    /// Directory for artifacts and large tool output
    #[arg(long, env = "SF_DATA_DIR", default_value = ".sf/data")]
    data_dir: PathBuf,
    /// Directory holding voice model files instead of <data-dir>/voice
    #[arg(long, env = "SF_VOICE_MODEL_DIR")]
    voice_model_dir: Option<PathBuf>,
}

/// Arguments of `sf server voice-model fetch`.
#[derive(Args)]
pub struct VoiceModelFetchArgs {
    #[command(flatten)]
    dirs: VoiceModelDirArgs,
    /// Base URL to download from; defaults to the pinned Hugging Face revision
    #[arg(long, env = "SF_VOICE_MODEL_SOURCE")]
    source: Option<String>,
}

/// Arguments of `sf server voice-model verify`.
#[derive(Args)]
pub struct VoiceModelVerifyArgs {
    #[command(flatten)]
    dirs: VoiceModelDirArgs,
}

async fn connect(args: &DatabaseArgs) -> anyhow::Result<Db> {
    let db = Db::connect(&args.database_url, 5)
        .await
        .context("failed to connect to the database")?;
    db.migrate().await.context("failed to run migrations")?;
    Ok(db)
}

fn dollars_to_micros(dollars: f64) -> anyhow::Result<u64> {
    if !dollars.is_finite() || dollars < 0.0 {
        bail!("a price must be a non-negative number");
    }
    let micros = (dollars * 1_000_000.0).round();
    if micros > 9.0e15 {
        bail!("price is too large");
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "range checked above"
    )]
    Ok(micros as u64)
}

fn signed_dollars_to_micros(dollars: f64) -> anyhow::Result<i64> {
    if !dollars.is_finite() {
        bail!("a credit amount must be a finite number");
    }
    let micros = (dollars * 1_000_000.0).round();
    if micros.abs() > 9.0e15 {
        bail!("credit amount is too large");
    }
    #[expect(clippy::cast_possible_truncation, reason = "range checked above")]
    Ok(micros as i64)
}

/// Builds a placeholder key for commands that do not use provider credentials.
fn placeholder_key() -> anyhow::Result<SecretKey> {
    SecretKey::from_hex(&"0".repeat(64))
        .ok()
        .context("failed to build a placeholder key")
}

fn cli_audit_context() -> AuditContext {
    AuditContext {
        credential: Some(AuditCredential::Cli),
        ..AuditContext::default()
    }
}

fn validate_provider_base_url(base_url: Option<&str>) -> anyhow::Result<Option<&str>> {
    let Some(base_url) = base_url else {
        return Ok(None);
    };
    let parsed = reqwest::Url::parse(base_url)
        .map_err(|_| anyhow::anyhow!("provider base_url must be an http(s) url"))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        bail!("provider base_url must be an http(s) url");
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        bail!("provider base_url must not include credentials, a query or a fragment");
    }
    Ok(Some(base_url))
}

/// Runs an `sf server` subcommand.
pub async fn run(command: ServerCommand) -> anyhow::Result<()> {
    match command {
        ServerCommand::Run(args) => {
            let public_url = args
                .public_url
                .unwrap_or_else(|| format!("http://{}", args.listen));
            let (voice_dir, voice_dir_override) = match args.voice_model_dir {
                Some(dir) => (dir, true),
                None => (args.data_dir.join("voice"), false),
            };
            let config = ServerConfig {
                database_url: args.database.database_url,
                listen: args.listen,
                public_url,
                secret_key_hex: args.secret.secret_key,
                blob_dir: args.data_dir.join("blobs"),
                blob_store: args.blob_store,
                s3_region: args.s3_region,
                s3_endpoint: args.s3_endpoint,
                heartbeat_secs: 10,
                lease_secs: 30,
                node_loss_grace: Duration::from_secs(60),
                default_min_isolation: args.min_isolation.into(),
                default_egress: args.default_egress.into(),
                workspace_dir: "/workspace".to_owned(),
                web_dir: args.web_dir,
                allow_private_providers: args.allow_private_providers,
                voice_dir,
                voice_dir_override,
            };
            let listen = config.listen;
            let server = app::build(config).await.context("failed to start")?;
            let shutdown = CancellationToken::new();
            let on_signal = shutdown.clone();
            tokio::spawn(async move {
                if tokio::signal::ctrl_c().await.is_ok() {
                    on_signal.cancel();
                }
            });
            tracing::info!(%listen, "control plane listening");
            server.run(shutdown).await.context("server failed")?;
            Ok(())
        }
        ServerCommand::Bootstrap(args) => {
            let db = connect(&args.database).await?;
            let output = app::bootstrap(&db, &args.admin_email, &args.org, &args.project)
                .await
                .context("bootstrap failed")?;
            println!("org:        {}", output.org_slug);
            println!("project:    {}", output.project_slug);
            println!("api key:    {}", output.api_key);
            println!("join token: {}", output.join_token);
            println!();
            println!("These two secrets are shown once. The join token expires in 24 hours.");
            Ok(())
        }
        ServerCommand::CreateJoinToken(args) => {
            let db = connect(&args.database).await?;
            let ttl = time::Duration::hours(i64::from(args.ttl_hours));
            let token = app::create_join_token(&db, &args.pool, args.org.as_deref(), ttl)
                .await
                .context("failed to create join token")?;
            println!("join token: {token}");
            Ok(())
        }
        ServerCommand::AddProvider(args) => {
            let credential = std::env::var(&args.api_key_env)
                .ok()
                .filter(|value| !value.is_empty())
                .with_context(|| format!("environment variable {} is not set", args.api_key_env))?;
            let key = SecretKey::from_hex(&args.secret.secret_key)
                .ok()
                .context("the secret key must be exactly 64 hex characters")?;
            let kind: ProviderKind = args.kind.into();
            if matches!(kind, ProviderKind::OpenAiCompatible) && args.base_url.is_none() {
                bail!("--base-url is required for an openai-compatible provider");
            }
            let base_url = validate_provider_base_url(args.base_url.as_deref())?;
            let db = connect(&args.database).await?;
            let org = match &args.org {
                Some(slug) => Some(
                    Tenancy::new(db.clone())
                        .get_org_by_slug(slug)
                        .await?
                        .with_context(|| format!("no org with slug {slug}"))?
                        .id,
                ),
                None => None,
            };
            let id = Providers::new(db, key)
                .create_audited(
                    org,
                    &args.name,
                    kind,
                    base_url,
                    &credential,
                    &[],
                    AuditActor::Cli,
                    &cli_audit_context(),
                )
                .await
                .context("failed to store the provider")?;
            println!("provider {} stored as {id}", args.name);
            Ok(())
        }
        ServerCommand::SetPrice(args) => {
            let db = connect(&args.database).await?;
            let key = placeholder_key()?;
            Providers::new(db, key)
                .set_price_audited(
                    args.kind.into(),
                    &args.model,
                    ModelPriceRow {
                        input_micros_per_mtok: dollars_to_micros(args.input)?,
                        cached_input_micros_per_mtok: dollars_to_micros(args.cached_input)?,
                        output_micros_per_mtok: dollars_to_micros(args.output)?,
                    },
                    AuditActor::Cli,
                    &cli_audit_context(),
                )
                .await
                .context("failed to store the price")?;
            println!("price for {} stored", args.model);
            Ok(())
        }
        ServerCommand::GrantCredit(args) => {
            let db = connect(&args.database).await?;
            let tenancy = Tenancy::new(db);
            let org = tenancy
                .get_org_by_slug(&args.org)
                .await?
                .with_context(|| format!("no org with slug {}", args.org))?;
            let delta = signed_dollars_to_micros(args.dollars)?;
            let balance = tenancy
                .add_credit_audited(org.id, delta, AuditActor::Cli, &cli_audit_context())
                .await
                .context("failed to add credit")?;
            let dollars = balance as f64 / 1_000_000.0;
            println!("org {} credit: ${dollars:.2}", org.slug);
            Ok(())
        }
        ServerCommand::SetPassword(args) => {
            let password = std::env::var(&args.password_env)
                .ok()
                .filter(|value| !value.is_empty())
                .with_context(|| {
                    format!("environment variable {} is not set", args.password_env)
                })?;
            let db = connect(&args.database).await?;
            Tenancy::new(db)
                .set_password_audited(
                    &args.email,
                    &password,
                    AuditActor::Cli,
                    &cli_audit_context(),
                )
                .await
                .context("failed to set password")?;
            println!("password set for {}", args.email);
            Ok(())
        }
        ServerCommand::VoiceModel(args) => match args.command {
            VoiceModelCommand::Fetch(args) => {
                let (voice_dir, direct) = voice_destination(&args.dirs);
                let manifest = voice::pinned();
                let source = args
                    .source
                    .unwrap_or_else(|| voice_model::default_source(manifest));
                voice_model::fetch(manifest, &voice_dir, direct, &source).await?;
                Ok(())
            }
            VoiceModelCommand::Verify(args) => {
                let (voice_dir, direct) = voice_destination(&args.dirs);
                let manifest = voice::pinned();
                if !voice_model::verify(manifest, &voice_dir, direct).await? {
                    bail!("voice model files are missing or invalid");
                }
                Ok(())
            }
        },
    }
}

fn voice_destination(args: &VoiceModelDirArgs) -> (PathBuf, bool) {
    match &args.voice_model_dir {
        Some(dir) => (dir.clone(), true),
        None => (args.data_dir.join("voice"), false),
    }
}

#[cfg(test)]
mod tests {
    use super::{dollars_to_micros, signed_dollars_to_micros, validate_provider_base_url};

    #[test]
    fn provider_base_urls_reject_embedded_credentials_and_query() {
        assert_eq!(
            validate_provider_base_url(Some("https://example.test/v1")).expect("valid url"),
            Some("https://example.test/v1")
        );
        assert!(
            validate_provider_base_url(None)
                .expect("absent url")
                .is_none()
        );
        for invalid in [
            "https://user:supersecret@example.test/v1",
            "https://example.test/v1?api_key=supersecret",
            "https://example.test/v1#supersecret",
            "ftp://example.test",
            "not a url",
        ] {
            assert!(
                validate_provider_base_url(Some(invalid)).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn dollars_convert_to_micro_dollars() {
        assert_eq!(dollars_to_micros(0.0).ok(), Some(0));
        assert_eq!(dollars_to_micros(3.0).ok(), Some(3_000_000));
        assert_eq!(dollars_to_micros(0.25).ok(), Some(250_000));
    }

    #[test]
    fn negative_and_non_finite_prices_are_rejected() {
        assert!(dollars_to_micros(-1.0).is_err());
        assert!(dollars_to_micros(f64::NAN).is_err());
        assert!(dollars_to_micros(f64::INFINITY).is_err());
    }

    #[test]
    fn credit_amounts_convert_with_sign() {
        assert_eq!(signed_dollars_to_micros(0.0).ok(), Some(0));
        assert_eq!(signed_dollars_to_micros(2.5).ok(), Some(2_500_000));
        assert_eq!(signed_dollars_to_micros(-1.25).ok(), Some(-1_250_000));
        assert!(signed_dollars_to_micros(f64::NAN).is_err());
        assert!(signed_dollars_to_micros(f64::NEG_INFINITY).is_err());
    }
}

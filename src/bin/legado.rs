use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use legado_engine::http::{
    ensure_private_dir, load_or_create_token, AuthMode, Limits, Server, ServerConfig,
};

#[derive(Parser, Debug)]
#[command(
    name = "legado",
    version,
    about = "Legado (阅读 3.0) source engine and its optional HTTP service"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Run the HTTP service (the default when no subcommand is given).
    Serve(Box<ServeArgs>),
    /// Print the bearer token, optionally creating it.
    Token(TokenArgs),
    /// Print the version.
    Version,
}

#[derive(Args, Debug)]
struct ServeArgs {
    /// Address to listen on. Keep it on loopback unless a tunnel terminates TLS.
    #[arg(long, default_value = "127.0.0.1:8787")]
    listen: SocketAddr,
    /// Data directory: token, sources.json, cookies and downloads.
    #[arg(long, env = "LEGADO_STORAGE")]
    storage: Option<PathBuf>,
    /// Use this token instead of the token file (visible in the process list).
    #[arg(long, env = "LEGADO_TOKEN", hide_env_values = true)]
    token: Option<String>,
    /// Token file. Defaults to <storage>/http-token.
    #[arg(long)]
    token_file: Option<PathBuf>,
    /// Disable authentication. Only accepted on a loopback listen address.
    #[arg(long)]
    no_auth: bool,
    /// Maximum request body, in bytes.
    #[arg(long)]
    max_body_bytes: Option<usize>,
    /// Concurrent engine calls.
    #[arg(long)]
    max_concurrency: Option<usize>,
    /// Concurrent download jobs.
    #[arg(long)]
    max_downloads: Option<usize>,
    /// In-flight calls before new calls get 429.
    #[arg(long)]
    max_calls: Option<usize>,
    /// Deadline for one HTTP call, in seconds.
    #[arg(long)]
    call_timeout_secs: Option<u64>,
    /// Deadline for one download job, in seconds.
    #[arg(long)]
    download_timeout_secs: Option<u64>,
    /// Requests per second per client; 0 disables rate limiting.
    #[arg(long)]
    rate_limit: Option<f64>,
    /// Burst size for the rate limiter.
    #[arg(long)]
    rate_burst: Option<f64>,
    /// Largest image the /v1/image endpoint returns, in MiB.
    #[arg(long)]
    max_image_mb: Option<usize>,
    /// Allow this origin in CORS; repeat for several origins. Use "*" for any.
    #[arg(long)]
    cors_origin: Vec<String>,
    /// Allow URLs that resolve to loopback, private or metadata addresses.
    #[arg(long)]
    allow_private_networks: bool,
    /// Trust X-Forwarded-For / CF-Connecting-IP / X-Real-IP for rate limiting.
    #[arg(long)]
    trust_proxy: bool,
    /// Proxy used by the engine for source requests.
    #[arg(long)]
    proxy: Option<String>,
    /// Per-request engine timeout, in seconds.
    #[arg(long)]
    timeout_secs: Option<u64>,
    /// Ignore the system proxy.
    #[arg(long)]
    direct: bool,
    /// Cookie / variable namespace inside the engine.
    #[arg(long)]
    user_ns: Option<String>,
    /// Do not log one line per request.
    #[arg(long)]
    no_request_log: bool,
    /// Emit JSON logs.
    #[arg(long)]
    log_json: bool,
    /// Default log filter when RUST_LOG is not set.
    #[arg(long, default_value = "info")]
    log_level: String,
}

#[derive(Args, Debug)]
struct TokenArgs {
    #[arg(long, env = "LEGADO_STORAGE")]
    storage: Option<PathBuf>,
    #[arg(long)]
    token_file: Option<PathBuf>,
    /// Create a token if the file does not exist yet.
    #[arg(long)]
    generate: bool,
}

fn main() {
    if let Err(error) = run() {
        eprintln!("error: {error:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Some(Command::Serve(args)) => serve(*args),
        Some(Command::Token(args)) => token(args),
        Some(Command::Version) => {
            println!("legado-http {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        None => serve(ServeArgs::default()),
    }
}

impl Default for ServeArgs {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:8787".parse().expect("valid default address"),
            storage: None,
            token: None,
            token_file: None,
            no_auth: false,
            max_body_bytes: None,
            max_concurrency: None,
            max_downloads: None,
            max_calls: None,
            call_timeout_secs: None,
            download_timeout_secs: None,
            rate_limit: None,
            rate_burst: None,
            max_image_mb: None,
            cors_origin: Vec::new(),
            allow_private_networks: false,
            trust_proxy: false,
            proxy: None,
            timeout_secs: None,
            direct: false,
            user_ns: None,
            no_request_log: false,
            log_json: false,
            log_level: "info".to_string(),
        }
    }
}

fn serve(args: ServeArgs) -> Result<()> {
    init_logging(&args.log_level, args.log_json)?;
    let storage = args.storage.clone().unwrap_or_else(default_storage);
    ensure_private_dir(&storage)
        .with_context(|| format!("prepare storage {}", storage.display()))?;
    let token_file = args
        .token_file
        .clone()
        .unwrap_or_else(|| storage.join("http-token"));
    let (auth, generated) = resolve_auth(&args, &token_file)?;
    if !args.listen.ip().is_loopback() {
        if !auth.enabled() {
            bail!("refusing to listen on {} without a token", args.listen);
        }
        eprintln!(
            "warning: {} is not loopback; the bearer token travels in clear text unless a \
             TLS tunnel (cloudflared / tailscale) sits in front",
            args.listen
        );
    }
    if let Some(token) = &generated {
        eprintln!("generated token (stored in {}):", token_file.display());
        eprintln!("  {token}");
        eprintln!(
            "read it later with: legado token --storage {}",
            storage.display()
        );
    }

    let defaults = Limits::default();
    let limits = Limits {
        max_body_bytes: args.max_body_bytes.unwrap_or(defaults.max_body_bytes),
        max_concurrency: args
            .max_concurrency
            .unwrap_or(defaults.max_concurrency)
            .max(1),
        max_downloads: args.max_downloads.unwrap_or(defaults.max_downloads).max(1),
        max_calls: args.max_calls.unwrap_or(defaults.max_calls).max(1),
        call_timeout: Duration::from_secs(
            args.call_timeout_secs
                .unwrap_or(defaults.call_timeout.as_secs())
                .max(1),
        ),
        download_timeout: Duration::from_secs(
            args.download_timeout_secs
                .unwrap_or(defaults.download_timeout.as_secs())
                .max(1),
        ),
        rate_limit_per_sec: args.rate_limit.unwrap_or(defaults.rate_limit_per_sec),
        rate_burst: args.rate_burst.unwrap_or(defaults.rate_burst),
        max_image_bytes: args
            .max_image_mb
            .map(|mib| mib.saturating_mul(1024 * 1024))
            .unwrap_or(defaults.max_image_bytes),
        max_jobs: defaults.max_jobs,
    };
    let config = ServerConfig {
        listen: args.listen,
        storage: storage.clone(),
        auth,
        limits,
        cors_origins: args.cors_origin,
        allow_private_networks: args.allow_private_networks,
        trust_proxy: args.trust_proxy,
        proxy: args.proxy,
        timeout_secs: args.timeout_secs,
        direct: args.direct,
        user_ns: args.user_ns,
        log_requests: !args.no_request_log,
    };

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(
            std::thread::available_parallelism()
                .map(|count| count.get())
                .unwrap_or(2)
                .min(8),
        )
        .build()
        .context("build the HTTP runtime")?;
    let server = runtime
        .block_on(Server::bind(config))
        .context("start the HTTP server")?;
    let address = server.local_addr();
    eprintln!("legado http listening on http://{address}");
    eprintln!("storage: {}", storage.display());
    eprintln!(
        "token file: {} (legado token --storage {})",
        token_file.display(),
        storage.display()
    );
    let handle = server.shutdown_handle();
    runtime.spawn(async move {
        shutdown_signal().await;
        eprintln!("shutting down");
        handle.shutdown();
    });
    // `run` hands the server back so the engine (which owns a Tokio runtime)
    // is dropped outside the async context.
    let server = runtime
        .block_on(server.run())
        .context("run the HTTP server")?;
    drop(server);
    Ok(())
}

fn resolve_auth(args: &ServeArgs, token_file: &Path) -> Result<(AuthMode, Option<String>)> {
    if args.no_auth {
        if !args.listen.ip().is_loopback() {
            bail!("--no-auth is only allowed on a loopback listen address");
        }
        return Ok((AuthMode::Disabled, None));
    }
    if let Some(token) = args
        .token
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        if token.len() < 16 {
            bail!("--token must be at least 16 characters");
        }
        return Ok((AuthMode::Token(token.to_string()), None));
    }
    let existed = token_file.exists();
    let token = load_or_create_token(token_file, true)?;
    Ok((AuthMode::Token(token.clone()), (!existed).then_some(token)))
}

fn token(args: TokenArgs) -> Result<()> {
    let storage = args.storage.unwrap_or_else(default_storage);
    let path = args
        .token_file
        .unwrap_or_else(|| storage.join("http-token"));
    let token = load_or_create_token(&path, args.generate)?;
    println!("{token}");
    Ok(())
}

fn init_logging(level: &str, json: bool) -> Result<()> {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level));
    let builder = tracing_subscriber::fmt().with_env_filter(filter);
    if json {
        builder
            .json()
            .try_init()
            .map_err(|error| anyhow::anyhow!("{error}"))?;
    } else {
        builder
            .with_target(false)
            .try_init()
            .map_err(|error| anyhow::anyhow!("{error}"))?;
    }
    Ok(())
}

fn default_storage() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty()) {
        return PathBuf::from(dir).join("legado");
    }
    #[cfg(windows)]
    if let Some(dir) = std::env::var_os("LOCALAPPDATA").filter(|value| !value.is_empty()) {
        return PathBuf::from(dir).join("legado");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
        return PathBuf::from(home).join(".local/share/legado");
    }
    PathBuf::from("legado-data")
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut terminate = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

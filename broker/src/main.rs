mod scoped;

use std::{
    collections::HashMap,
    env, fmt, fs,
    net::SocketAddr,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use clap::{Parser, Subcommand};
use http_body_util::{BodyExt, Full};
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode,
    body::{Frame, Incoming},
    header::{AUTHORIZATION, CONNECTION, HeaderValue},
    server::conn::http1,
};
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    server::graceful::GracefulShutdown,
};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, UnixListener, UnixStream},
    process::Command,
    signal::unix::{SignalKind, signal},
    sync::{Mutex, Notify, OwnedSemaphorePermit, Semaphore},
    time::{Instant, interval_at, sleep, sleep_until, timeout},
};
use tracing::{error, info, warn};

const MAX_REQUEST_BYTES: usize = 8 * 1024;
const MAX_REFERENCE_BYTES: usize = 2 * 1024;
const MAX_REASON_CHARS: usize = 300;
const MAX_SECRET_BYTES: usize = 64 * 1024;
const DEFAULT_SOCKET: &str = "/run/proton-pass/broker.sock";
const DEFAULT_SESSION_DIR: &str = "/var/lib/proton-pass/session";
const DEFAULT_TOKEN_FILE: &str = "/run/secrets/proton_pass_agent_token";
const DEFAULT_PASS_CLI: &str = "/usr/local/bin/pass-cli";
const SESSION_PROBE_ARGUMENTS: &[&str] = &["info", "--output", "json"];
/// A network bearer token must carry enough entropy to resist guessing.
const MIN_AUTH_TOKEN_BYTES: usize = 32;
const MAX_AUTH_TOKEN_BYTES: usize = 512;
const MAX_AUTH_TOKENS: usize = 8;
const MAX_TCP_CONNECTIONS: usize = 64;
const TCP_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
const TCP_BODY_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Shutdown bounds. Kubernetes needs `terminationGracePeriodSeconds` above
/// the preStop delay plus both values.
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_LOGOUT_WAIT: Duration = Duration::from_secs(15);
/// Login backoff is off by default, so the Unix-socket behaviour of existing
/// deployments is unchanged. The Helm chart enables it.
const DEFAULT_LOGIN_BACKOFF_SECONDS: u64 = 0;
const DEFAULT_LOGIN_BACKOFF_MAX_SECONDS: u64 = 300;
const MAX_LOGIN_BACKOFF_SECONDS: u64 = 86_400;

#[derive(Parser)]
#[command(version, about = "Unix-socket broker for scoped Proton Pass lookups")]
struct Cli {
    #[command(subcommand)]
    command: Option<BrokerCommand>,
}

#[derive(Subcommand)]
enum BrokerCommand {
    Serve,
    Healthcheck {
        /// Only check that the broker process answers (liveness). Without
        /// this flag the check also requires a valid Proton Pass session.
        #[arg(long)]
        live: bool,
    },
    /// Run only native scope verification commands with an internal deadline.
    Scoped {
        #[arg(long)]
        session_dir: PathBuf,
        #[arg(last = true, num_args = 1..)]
        arguments: Vec<String>,
    },
}

#[derive(Clone)]
struct Config {
    socket: PathBuf,
    session_dir: PathBuf,
    token_file: PathBuf,
    pass_cli: PathBuf,
    command_timeout: Duration,
    session_check_interval: Duration,
    /// Optional TCP listener. `None` keeps the broker Unix-socket only.
    listen_addr: Option<SocketAddr>,
    /// Bearer token file. Required whenever `listen_addr` is set.
    auth_token_file: Option<PathBuf>,
    /// Accept secret files that are also readable by their group. Kubernetes
    /// adds `0440` to Secret volumes when `fsGroup` is set.
    allow_group_readable_secrets: bool,
    /// Run `pass-cli logout --force` on SIGTERM/SIGINT.
    logout_on_shutdown: bool,
    login_backoff_initial: Duration,
    login_backoff_max: Duration,
}

impl Config {
    fn from_env() -> Result<Self> {
        let listen_addr = match env::var("PROTON_PASS_LISTEN_ADDR") {
            Ok(value) if value.trim().is_empty() => None,
            Ok(value) => Some(value.trim().parse::<SocketAddr>().context(
                "PROTON_PASS_LISTEN_ADDR must be an IP address and port, for example 0.0.0.0:8080",
            )?),
            Err(env::VarError::NotPresent) => None,
            Err(error) => return Err(error.into()),
        };
        let auth_token_file = env::var_os("PROTON_PASS_AUTH_TOKEN_FILE")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);

        let login_backoff_initial = env_backoff(
            "PROTON_PASS_LOGIN_BACKOFF_SECONDS",
            DEFAULT_LOGIN_BACKOFF_SECONDS,
        )?;
        let login_backoff_max = env_backoff(
            "PROTON_PASS_LOGIN_BACKOFF_MAX_SECONDS",
            DEFAULT_LOGIN_BACKOFF_MAX_SECONDS,
        )?;
        if login_backoff_initial > login_backoff_max {
            bail!(
                "PROTON_PASS_LOGIN_BACKOFF_SECONDS must not exceed PROTON_PASS_LOGIN_BACKOFF_MAX_SECONDS"
            );
        }

        Ok(Self {
            listen_addr,
            auth_token_file,
            allow_group_readable_secrets: env_bool(
                "PROTON_PASS_ALLOW_GROUP_READABLE_SECRETS",
                false,
            )?,
            logout_on_shutdown: env_bool("PROTON_PASS_LOGOUT_ON_SHUTDOWN", false)?,
            login_backoff_initial,
            login_backoff_max,
            socket: env_path("PROTON_PASS_SOCKET", DEFAULT_SOCKET),
            session_dir: env_path("PROTON_PASS_SESSION_DIR", DEFAULT_SESSION_DIR),
            token_file: env_path("PROTON_PASS_TOKEN_FILE", DEFAULT_TOKEN_FILE),
            pass_cli: env_path("PROTON_PASS_CLI", DEFAULT_PASS_CLI),
            command_timeout: Duration::from_secs(env_u64(
                "PROTON_PASS_COMMAND_TIMEOUT_SECONDS",
                60,
            )?),
            session_check_interval: Duration::from_secs(env_u64(
                "PROTON_PASS_SESSION_CHECK_SECONDS",
                300,
            )?),
        })
    }
}

fn env_path(name: &str, default: &str) -> PathBuf {
    env::var_os(name)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(default))
}

fn env_u64(name: &str, default: u64) -> Result<u64> {
    match env::var(name) {
        Ok(value) => value
            .parse::<u64>()
            .with_context(|| format!("{name} must be a positive integer")),
        Err(env::VarError::NotPresent) => Ok(default),
        Err(error) => Err(error.into()),
    }
}

/// Backoff settings are bounded, so a deadline never overflows `Instant`.
fn env_backoff(name: &str, default: u64) -> Result<Duration> {
    let seconds = env_u64(name, default)?;
    if seconds > MAX_LOGIN_BACKOFF_SECONDS {
        bail!("{name} must not exceed {MAX_LOGIN_BACKOFF_SECONDS}");
    }
    Ok(Duration::from_secs(seconds))
}

fn env_bool(name: &str, default: bool) -> Result<bool> {
    match env::var(name) {
        Ok(value) => match value.trim() {
            "true" | "1" => Ok(true),
            "false" | "0" => Ok(false),
            _ => bail!("{name} must be true or false"),
        },
        Err(env::VarError::NotPresent) => Ok(default),
        Err(error) => Err(error.into()),
    }
}

/// Tracks consecutive failed session recoveries. Many pods log in with one
/// agent token, so a failing login must not be retried on every request or
/// every probe.
#[derive(Default)]
struct LoginBackoff {
    failures: u32,
    retry_at: Option<Instant>,
}

struct AuthManager {
    config: Config,
    command_gate: Arc<Mutex<()>>,
    healthy: AtomicBool,
    login_backoff: StdMutex<LoginBackoff>,
    backoff_changed: Notify,
}

#[derive(Debug)]
struct PassCliCommandError {
    command: String,
    detail: String,
}

impl fmt::Display for PassCliCommandError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "pass-cli command failed: {}", self.command)
    }
}

impl std::error::Error for PassCliCommandError {}

fn is_recoverable_session_failure(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<PassCliCommandError>()
            .is_some_and(|command_error| {
                let detail = command_error.detail.to_ascii_lowercase();
                detail.contains("aead")
                    || detail.contains("local key")
                    || (detail.contains("decrypt") && detail.contains("session"))
                    || detail.contains("non-existent session")
                    || detail.contains("session has been invalidated")
                    || detail.contains("session invalidated")
            })
    })
}

impl AuthManager {
    fn new(config: Config) -> Self {
        Self {
            config,
            command_gate: Arc::new(Mutex::new(())),
            healthy: AtomicBool::new(false),
            login_backoff: StdMutex::new(LoginBackoff::default()),
            backoff_changed: Notify::new(),
        }
    }

    fn lock_backoff(&self) -> std::sync::MutexGuard<'_, LoginBackoff> {
        // The state is a plain counter; a poisoned lock stays usable.
        self.login_backoff
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Remaining suppression time and failure count while a login backoff is
    /// active.
    fn login_backoff_remaining(&self) -> Option<(Duration, u32)> {
        let backoff = self.lock_backoff();
        let retry_at = backoff.retry_at?;
        retry_at
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .map(|remaining| (remaining, backoff.failures))
    }

    fn record_recovery_success(&self) {
        let mut backoff = self.lock_backoff();
        if backoff.retry_at.is_some() {
            *backoff = LoginBackoff::default();
            self.backoff_changed.notify_one();
        }
    }

    /// Exponential backoff, shortened by up to 20% jitter, so that replicas
    /// which fail together do not retry together, also at the maximum. The
    /// maximum is a hard cap. An initial delay of zero disables the backoff.
    fn record_recovery_failure(&self) {
        if self.config.login_backoff_initial.is_zero() {
            return;
        }
        let mut backoff = self.lock_backoff();
        backoff.failures = backoff.failures.saturating_add(1);
        let exponent = (backoff.failures - 1).min(16);
        let base = self
            .config
            .login_backoff_initial
            .saturating_mul(1u32 << exponent)
            .min(self.config.login_backoff_max);
        let jitter_permille = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| u64::from(elapsed.subsec_nanos()) % 200);
        let delay = base - base.mul_f64(jitter_permille as f64 / 1000.0);
        backoff.retry_at = Some(Instant::now() + delay);
        self.backoff_changed.notify_one();
    }

    fn is_healthy(&self) -> bool {
        self.healthy.load(Ordering::Relaxed)
    }

    async fn ensure_authenticated(&self) -> Result<()> {
        let _guard = self.command_gate.lock().await;
        self.ensure_authenticated_locked().await
    }

    async fn check_session_periodically(&self) {
        if let Err(error) = self.ensure_authenticated().await {
            warn!(error = %error, "Initial Proton Pass authentication failed");
        }

        let period = self.config.session_check_interval;
        let mut ticker = (!period.is_zero()).then(|| interval_at(Instant::now() + period, period));
        loop {
            let retry_at = self.lock_backoff().retry_at;
            tokio::select! {
                _ = self.backoff_changed.notified() => continue,
                _ = async {
                    match retry_at {
                        Some(deadline) => sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => {}
                _ = async {
                    match &mut ticker {
                        Some(ticker) => { ticker.tick().await; }
                        None => std::future::pending().await,
                    }
                } => {}
            }
            if let Err(error) = self.ensure_authenticated().await {
                warn!(error = %error, "Proton Pass session check failed");
            }
        }
    }

    async fn ensure_authenticated_locked(&self) -> Result<()> {
        let probe_error = match self
            .run_pass_cli(SESSION_PROBE_ARGUMENTS, HashMap::new())
            .await
        {
            Ok(_) => {
                self.record_recovery_success();
                self.healthy.store(true, Ordering::Relaxed);
                return Ok(());
            }
            Err(error) => error,
        };

        self.healthy.store(false, Ordering::Relaxed);

        if let Some((remaining, failures)) = self.login_backoff_remaining() {
            return Err(probe_error.context(format!(
                "Proton Pass login is suppressed for {}s after {failures} consecutive failed recoveries; the next attempt follows automatically",
                remaining.as_secs().max(1)
            )));
        }

        match self.recover_session(&probe_error).await {
            Ok(()) => {
                self.record_recovery_success();
                self.healthy.store(true, Ordering::Relaxed);
                Ok(())
            }
            Err(error) => {
                self.record_recovery_failure();
                Err(error)
            }
        }
    }

    async fn recover_session(&self, probe_error: &anyhow::Error) -> Result<()> {
        // Normal path: re-login from the scoped token. A connectivity failure
        // can make `info` fail while the local session remains valid; in that
        // case pass-cli answers `Already authenticated` to `login`. Preserve
        // the session unless pass-cli explicitly identifies local corruption.
        let login_error = match self.login_and_validate().await {
            Ok(()) => return Ok(()),
            Err(error) => error,
        };

        if !is_recoverable_session_failure(probe_error)
            && !is_recoverable_session_failure(&login_error)
        {
            return Err(login_error.context(
                "Proton Pass login failed without evidence of a recoverable session failure; preserving session state",
            ));
        }

        // Recovery path: a stale or desynced local session — e.g. a local key
        // that no longer matches the encrypted session database, surfacing as
        // an AEAD decryption error — makes pass-cli fail on *every* command,
        // including login itself. Purge the local session state and retry from
        // a clean slate. The scoped token remains the source of truth, so the
        // session is always rebuildable.
        warn!("Proton Pass login failed; purging local session state and retrying");
        self.purge_session_state()?;
        self.login_and_validate()
            .await
            .context("Proton Pass login failed after purging local session state")?;
        Ok(())
    }

    /// Log out of this pod's own session. Other pods hold independent sessions
    /// from the same agent token and stay valid. Waits for an in-flight CLI
    /// call, within a fixed bound.
    async fn logout(&self) {
        let wait = self.config.command_timeout.min(MAX_LOGOUT_WAIT);
        let result = timeout(wait, async {
            let _guard = self.command_gate.lock().await;
            self.run_pass_cli(&["logout", "--force"], HashMap::new())
                .await
        })
        .await;
        self.healthy.store(false, Ordering::Relaxed);
        match result {
            Ok(Ok(_)) => info!("Proton Pass session logged out"),
            Ok(Err(error)) => warn!(error = %error, "Proton Pass logout failed"),
            Err(_) => warn!("Proton Pass logout timed out"),
        }
    }

    async fn login_and_validate(&self) -> Result<()> {
        let token = read_token(
            &self.config.token_file,
            self.config.allow_group_readable_secrets,
        )?;
        let mut environment = HashMap::new();
        environment.insert("PROTON_PASS_PERSONAL_ACCESS_TOKEN".to_string(), token);

        self.run_pass_cli(&["login"], environment)
            .await
            .context("Proton Pass login failed")?;
        self.run_pass_cli(SESSION_PROBE_ARGUMENTS, HashMap::new())
            .await
            .context("Proton Pass session validation failed after login")?;
        Ok(())
    }

    /// Remove pass-cli's local session state (`<session_dir>/.session`, which
    /// holds the encrypted session database and the local key). Used to recover
    /// from an undecryptable session that would otherwise block every command.
    fn purge_session_state(&self) -> Result<()> {
        let state = self.config.session_dir.join(".session");
        match fs::remove_dir_all(&state) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context("Unable to purge local Proton Pass session state"),
        }
    }

    /// Resolve under the command gate, which the request acquires before detaching.
    async fn resolve_with_session(&self, reference: &str, reason: &str) -> Result<String> {
        if !self.is_healthy() {
            self.ensure_authenticated_locked().await?;
        }

        match self.resolve_locked(reference, reason).await {
            Ok(secret) => {
                self.healthy.store(true, Ordering::Relaxed);
                Ok(secret)
            }
            Err(first_error) => {
                warn!("Secret lookup failed; validating the Proton Pass session");

                if self
                    .run_pass_cli(SESSION_PROBE_ARGUMENTS, HashMap::new())
                    .await
                    .is_ok()
                {
                    return Err(first_error);
                }

                self.healthy.store(false, Ordering::Relaxed);
                if self.ensure_authenticated_locked().await.is_err() {
                    return Err(first_error.context("Session recovery failed"));
                }

                let retry = self.resolve_locked(reference, reason).await;
                if retry.is_err()
                    && self
                        .run_pass_cli(SESSION_PROBE_ARGUMENTS, HashMap::new())
                        .await
                        .is_err()
                {
                    self.healthy.store(false, Ordering::Relaxed);
                    self.record_recovery_failure();
                }
                retry
            }
        }
    }

    async fn resolve_locked(&self, reference: &str, reason: &str) -> Result<String> {
        let mut environment = HashMap::new();
        environment.insert("PROTON_PASS_AGENT_REASON".to_string(), reason.to_string());
        let arguments = pass_cli_view_arguments(reference);
        let output = self
            .run_pass_cli(
                &arguments.iter().map(String::as_str).collect::<Vec<_>>(),
                environment,
            )
            .await?;

        if output.len() > MAX_SECRET_BYTES {
            bail!("Resolved secret exceeds the configured output limit");
        }

        Ok(output.trim_end_matches(['\r', '\n']).to_string())
    }

    async fn run_pass_cli(
        &self,
        arguments: &[&str],
        extra_environment: HashMap<String, String>,
    ) -> Result<String> {
        let mut command = Command::new(&self.config.pass_cli);
        command
            .args(arguments)
            .env_clear()
            .env("HOME", "/var/lib/proton-pass")
            .env("PROTON_PASS_SESSION_DIR", &self.config.session_dir)
            .env("PROTON_PASS_KEY_PROVIDER", "fs")
            .env("SSL_CERT_FILE", "/etc/ssl/certs/ca-certificates.crt")
            .envs(extra_environment)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        for proxy in ["HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY"] {
            if let Ok(value) = env::var(proxy) {
                command.env(proxy, value);
            }
        }

        let child = command.spawn().context("Unable to start pass-cli")?;
        let output = timeout(self.config.command_timeout, child.wait_with_output())
            .await
            .context("pass-cli command timed out")??;

        if !output.status.success() {
            // Surface pass-cli's own diagnostics in the broker log so failures
            // (expired token, undecryptable session, network) are not opaque.
            // stderr carries error text only; the secret value, if any, is on
            // stdout and is never logged. The HTTP response stays generic.
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            let snippet: String = detail.chars().take(500).collect();
            warn!(
                command = arguments.first().copied().unwrap_or("?"),
                detail = if snippet.is_empty() {
                    "no stderr output"
                } else {
                    &snippet
                },
                "pass-cli command failed"
            );
            return Err(PassCliCommandError {
                command: arguments.first().copied().unwrap_or("?").to_string(),
                detail: snippet,
            }
            .into());
        }

        String::from_utf8(output.stdout).context("pass-cli returned invalid UTF-8")
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResolveRequest {
    reference: String,
    reason: String,
}

#[derive(Serialize)]
struct ResolveResponse<'a> {
    value: &'a str,
}

#[derive(Serialize)]
struct ErrorResponse<'a> {
    error: &'a str,
}

type ResponseBody = Full<Bytes>;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_target(false)
        .without_time()
        .init();

    let cli = Cli::parse();
    match cli.command.unwrap_or(BrokerCommand::Serve) {
        BrokerCommand::Serve => serve(Config::from_env()?).await,
        BrokerCommand::Healthcheck { live } => healthcheck(&Config::from_env()?.socket, live).await,
        BrokerCommand::Scoped {
            session_dir,
            arguments,
        } => {
            let result = match Config::from_env() {
                Ok(config) => scoped::run(&config, &session_dir, &arguments).await,
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                // Neither raw child output nor rejected argument values are diagnostics.
                if error.is::<scoped::DeadlineExceeded>() {
                    scoped::report_failure(
                        b"Scoped pass-cli deadline exceeded; session preserved\n",
                    );
                    std::process::exit(124);
                }
                scoped::report_failure(b"Scoped pass-cli execution failed; session preserved\n");
                std::process::exit(1);
            }
            Ok(())
        }
    }
}

/// How a listener authenticates its clients. The Unix socket relies on the
/// filesystem permissions of its directory. The TCP listener has no such
/// boundary, so every request must carry a configured bearer token.
#[derive(Clone)]
enum ListenerAccess {
    Socket,
    Bearer {
        token_file: PathBuf,
        allow_group_read: bool,
    },
}

async fn serve(config: Config) -> Result<()> {
    // Fail closed before any listener exists: a network listener without a
    // usable token file must never start.
    let tcp_access = match (&config.listen_addr, &config.auth_token_file) {
        (Some(_), None) => bail!(
            "PROTON_PASS_LISTEN_ADDR requires PROTON_PASS_AUTH_TOKEN_FILE; refusing to start an unauthenticated network listener"
        ),
        (Some(_), Some(token_file)) => {
            load_auth_tokens(token_file, config.allow_group_readable_secrets).context(
                "Broker auth token file is unusable; refusing to start the network listener",
            )?;
            Some(ListenerAccess::Bearer {
                token_file: token_file.clone(),
                allow_group_read: config.allow_group_readable_secrets,
            })
        }
        (None, Some(_)) => {
            warn!(
                "PROTON_PASS_AUTH_TOKEN_FILE is set but PROTON_PASS_LISTEN_ADDR is not; no network listener starts"
            );
            None
        }
        (None, None) => None,
    };

    fs::create_dir_all(&config.session_dir).context("Unable to create session directory")?;
    fs::set_permissions(&config.session_dir, fs::Permissions::from_mode(0o700))
        .context("Unable to secure session directory")?;

    let socket_parent = config
        .socket
        .parent()
        .ok_or_else(|| anyhow!("Socket path has no parent directory"))?;
    fs::create_dir_all(socket_parent).context("Unable to create socket directory")?;

    if config.socket.exists() {
        fs::remove_file(&config.socket).context("Unable to remove stale broker socket")?;
    }

    let listener = UnixListener::bind(&config.socket).context("Unable to bind broker socket")?;
    fs::set_permissions(&config.socket, fs::Permissions::from_mode(0o660))
        .context("Unable to set broker socket permissions")?;

    // The TCP listener exists only together with its bearer access rule.
    let tcp = match (&config.listen_addr, tcp_access) {
        (Some(address), Some(access)) => Some((
            TcpListener::bind(address)
                .await
                .context("Unable to bind broker TCP listener")?,
            access,
        )),
        _ => None,
    };
    let tcp_slots = Arc::new(Semaphore::new(MAX_TCP_CONNECTIONS));
    let graceful = GracefulShutdown::new();

    let mut terminate = signal(SignalKind::terminate()).context("Unable to listen for SIGTERM")?;
    let mut interrupt = signal(SignalKind::interrupt()).context("Unable to listen for SIGINT")?;

    // Authenticate in the background so the socket answers liveness checks
    // while a slow or failing login runs.
    let manager = Arc::new(AuthManager::new(config.clone()));
    let periodic_manager = Arc::clone(&manager);
    let session_checks = tokio::spawn(async move {
        periodic_manager.check_session_periodically().await;
    });

    info!(socket = %config.socket.display(), "Proton Pass broker is listening");
    if let Some((listener, _)) = &tcp {
        info!(address = ?listener.local_addr().ok(), "Proton Pass broker TCP listener requires bearer authentication");
    }

    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _) = accepted.context("Unable to accept broker connection")?;
                spawn_connection(
                    &graceful,
                    stream,
                    Arc::clone(&manager),
                    ListenerAccess::Socket,
                    "unix".to_string(),
                    None,
                );
            }
            accepted = accept_tcp(tcp.as_ref().map(|(listener, _)| listener)) => {
                let Some((_, access)) = &tcp else { continue };
                match accepted {
                    Ok((stream, peer)) => {
                        let Ok(permit) = Arc::clone(&tcp_slots).try_acquire_owned() else {
                            warn!(peer = %peer, "Rejecting TCP connection: too many open connections");
                            continue;
                        };
                        spawn_connection(
                            &graceful,
                            stream,
                            Arc::clone(&manager),
                            access.clone(),
                            peer.to_string(),
                            Some(permit),
                        );
                    }
                    Err(error) => {
                        // A transient accept failure must not stop the broker.
                        warn!(error = %error, "Unable to accept broker TCP connection");
                        sleep(Duration::from_millis(100)).await;
                    }
                }
            }
            _ = terminate.recv() => {
                info!("Received SIGTERM; shutting down Proton Pass broker");
                break;
            }
            _ = interrupt.recv() => {
                info!("Received SIGINT; shutting down Proton Pass broker");
                break;
            }
        }
    }

    // Stop accepting, then let in-flight requests finish within a fixed bound.
    // Idle keep-alive connections close at once.
    drop(listener);
    drop(tcp);
    let _ = fs::remove_file(&config.socket);
    let finish = async {
        if timeout(SHUTDOWN_DRAIN_TIMEOUT, graceful.shutdown())
            .await
            .is_err()
        {
            warn!("Open broker connections did not finish before the shutdown deadline");
        }
        session_checks.abort();
        let _ = session_checks.await;
        if config.logout_on_shutdown {
            manager.logout().await;
        }
    };
    // A second signal ends the drain and the logout at once.
    tokio::select! {
        () = finish => {}
        _ = terminate.recv() => warn!("Second shutdown signal; exiting without drain or logout"),
        _ = interrupt.recv() => warn!("Second shutdown signal; exiting without drain or logout"),
    }
    Ok(())
}

/// Accept on the optional TCP listener; wait forever when there is none.
async fn accept_tcp(
    listener: Option<&TcpListener>,
) -> std::io::Result<(tokio::net::TcpStream, SocketAddr)> {
    match listener {
        Some(listener) => listener.accept().await,
        None => std::future::pending().await,
    }
}

/// Serve one connection on its own task. A TCP connection holds a connection
/// slot (`permit`) until it closes and must send its headers promptly; hyper
/// applies the header timeout also while a keep-alive connection is idle.
fn spawn_connection<S>(
    graceful: &GracefulShutdown,
    stream: S,
    manager: Arc<AuthManager>,
    access: ListenerAccess,
    peer: String,
    permit: Option<OwnedSemaphorePermit>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let service = hyper::service::service_fn(move |request| {
        handle_request(request, Arc::clone(&manager), access.clone(), peer.clone())
    });

    let mut builder = http1::Builder::new();
    if permit.is_some() {
        builder
            .timer(TokioTimer::new())
            .header_read_timeout(TCP_HEADER_READ_TIMEOUT);
    }
    let connection = graceful.watch(builder.serve_connection(TokioIo::new(stream), service));
    tokio::spawn(async move {
        if let Err(error) = connection.await {
            warn!(error = %error, "Broker connection failed");
        }
        drop(permit);
    });
}

/// Reject the request unless the listener's access rule admits it. Returns the
/// response to send when the request is not admitted.
fn authorize_request(
    headers: &HeaderMap,
    access: &ListenerAccess,
    peer: &str,
) -> Option<Response<ResponseBody>> {
    let ListenerAccess::Bearer {
        token_file,
        allow_group_read,
    } = access
    else {
        return None;
    };

    // Re-read per request: a rotated Secret takes effect without a restart,
    // and an unreadable file denies every request.
    let tokens = match load_auth_tokens(token_file, *allow_group_read) {
        Ok(tokens) => tokens,
        Err(error) => {
            error!(error = %error, "Broker auth tokens are unavailable; denying request");
            return Some(json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                serde_json::json!({"error": "authentication unavailable"}),
            ));
        }
    };
    if bearer_authorized(headers, &tokens) {
        return None;
    }

    warn!(peer = %peer, "Rejected request without a valid bearer token");
    let mut response = json_response(
        StatusCode::UNAUTHORIZED,
        serde_json::json!({"error": "unauthorized"}),
    );
    response.headers_mut().insert(
        hyper::header::WWW_AUTHENTICATE,
        hyper::header::HeaderValue::from_static("Bearer"),
    );
    Some(response)
}

async fn handle_request(
    request: Request<Incoming>,
    manager: Arc<AuthManager>,
    access: ListenerAccess,
    peer: String,
) -> Result<Response<ResponseBody>, std::convert::Infallible> {
    if let Some(denied) = authorize_request(request.headers(), &access, &peer) {
        return Ok(denied);
    }

    let mut response = match (request.method(), request.uri().path()) {
        (&Method::GET, "/livez") => {
            json_response(StatusCode::OK, serde_json::json!({"status": "alive"}))
        }
        (&Method::GET, "/healthz") => {
            if manager.is_healthy() {
                json_response(StatusCode::OK, serde_json::json!({"status": "ok"}))
            } else {
                json_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    serde_json::json!({"status": "unhealthy"}),
                )
            }
        }
        (&Method::POST, "/v1/resolve") => match read_limited_body(request.into_body(), &access)
            .await
        {
            Ok(body) => match serde_json::from_slice::<ResolveRequest>(&body) {
                Ok(payload) => match resolve_detached(manager, payload).await {
                    Ok(value) => match serde_json::to_value(ResolveResponse { value: &value }) {
                        Ok(json) => json_response(StatusCode::OK, json),
                        Err(_) => internal_error(),
                    },
                    Err(error) => {
                        error!(error = %error, "Proton Pass secret resolution failed");
                        json_response(
                            StatusCode::BAD_GATEWAY,
                            serde_json::to_value(ErrorResponse {
                                error: "secret resolution failed",
                            })
                            .unwrap_or_default(),
                        )
                    }
                },
                Err(_) => json_response(
                    StatusCode::BAD_REQUEST,
                    serde_json::to_value(ErrorResponse {
                        error: "invalid request",
                    })
                    .unwrap_or_default(),
                ),
            },
            Err(status) => json_response(
                status,
                serde_json::to_value(ErrorResponse {
                    error: "invalid request",
                })
                .unwrap_or_default(),
            ),
        },
        _ => json_response(
            StatusCode::NOT_FOUND,
            serde_json::to_value(ErrorResponse { error: "not found" }).unwrap_or_default(),
        ),
    };

    if response.status() == StatusCode::REQUEST_TIMEOUT {
        response
            .headers_mut()
            .insert(CONNECTION, HeaderValue::from_static("close"));
    }
    Ok(response)
}

/// Wait for the command gate on the request task so abandoned requests leave
/// the queue. Once the gate is held, detach the lookup so an in-flight recovery
/// still finishes and records its backoff if the client disconnects.
async fn resolve_detached(manager: Arc<AuthManager>, payload: ResolveRequest) -> Result<String> {
    validate_reference(&payload.reference)?;
    validate_reason(&payload.reason)?;
    let guard = Arc::clone(&manager.command_gate).lock_owned().await;
    tokio::spawn(async move {
        let _guard = guard;
        manager
            .resolve_with_session(&payload.reference, &payload.reason)
            .await
    })
    .await
    .context("Secret lookup task failed")?
}

async fn read_limited_body(
    mut body: Incoming,
    access: &ListenerAccess,
) -> std::result::Result<Vec<u8>, StatusCode> {
    let read = async {
        let mut collected = Vec::new();
        while let Some(frame) = body.frame().await {
            let frame: Frame<Bytes> = frame.map_err(|_| StatusCode::BAD_REQUEST)?;
            if let Ok(data) = frame.into_data() {
                if collected.len() + data.len() > MAX_REQUEST_BYTES {
                    return Err(StatusCode::PAYLOAD_TOO_LARGE);
                }
                collected.extend_from_slice(&data);
            }
        }
        Ok(collected)
    };

    match access {
        ListenerAccess::Socket => read.await,
        ListenerAccess::Bearer { .. } => timeout(TCP_BODY_READ_TIMEOUT, read)
            .await
            .map_err(|_| StatusCode::REQUEST_TIMEOUT)?,
    }
}

fn json_response(status: StatusCode, value: serde_json::Value) -> Response<ResponseBody> {
    let body =
        serde_json::to_vec(&value).unwrap_or_else(|_| b"{\"error\":\"internal error\"}".to_vec());
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .header("cache-control", "no-store")
        .body(Full::new(Bytes::from(body)))
        .unwrap_or_else(|_| internal_error())
}

fn internal_error() -> Response<ResponseBody> {
    Response::builder()
        .status(StatusCode::INTERNAL_SERVER_ERROR)
        .header("content-type", "application/json")
        .header("cache-control", "no-store")
        .body(Full::new(Bytes::from_static(
            b"{\"error\":\"internal error\"}",
        )))
        .expect("static response must be valid")
}

/// Reference scheme. `pass://` carries opaque, keyset-bound IDs (legacy);
/// `proton://` carries stable vault and item names resolved by pass-cli.
enum ReferenceScheme {
    Id,
    Name,
}

/// A reference split into its scheme and three `/`-separated components.
struct ParsedReference<'a> {
    scheme: ReferenceScheme,
    first: &'a str,
    second: &'a str,
    field: &'a str,
}

/// Split a `pass://` or `proton://` reference into its components without
/// validating them. Returns `None` for unknown schemes.
fn split_reference(reference: &str) -> Option<ParsedReference<'_>> {
    let (scheme, remainder) = if let Some(rest) = reference.strip_prefix("pass://") {
        (ReferenceScheme::Id, rest)
    } else {
        (ReferenceScheme::Name, reference.strip_prefix("proton://")?)
    };

    let mut components = remainder.splitn(3, '/');
    Some(ParsedReference {
        scheme,
        first: components.next().unwrap_or_default(),
        second: components.next().unwrap_or_default(),
        field: components.next().unwrap_or_default(),
    })
}

fn validate_reference(reference: &str) -> Result<()> {
    if reference.len() > MAX_REFERENCE_BYTES {
        bail!("Secret reference is too long");
    }
    if !reference.is_ascii() || reference.chars().any(char::is_whitespace) {
        bail!("Secret reference must be ASCII without whitespace");
    }

    let parsed = split_reference(reference)
        .ok_or_else(|| anyhow!("Secret reference must start with pass:// or proton://"))?;

    if parsed.first.is_empty() || parsed.second.is_empty() || parsed.field.is_empty() {
        match parsed.scheme {
            ReferenceScheme::Id => {
                bail!("Secret reference must contain share ID, item ID, and field")
            }
            ReferenceScheme::Name => {
                bail!("Secret reference must contain vault name, item title, and field")
            }
        }
    }
    if parsed.field.ends_with('/') {
        bail!("Secret reference must not end with a slash");
    }
    Ok(())
}

/// Build the `pass-cli item view` argument list for a reference. The reference
/// is assumed to have passed [`validate_reference`]. `pass://` references are
/// forwarded as a positional URI; `proton://` references are translated into
/// the named `--vault-name/--item-title/--field` flags so pass-cli resolves the
/// keyset-bound IDs at runtime.
fn pass_cli_view_arguments(reference: &str) -> Vec<String> {
    match split_reference(reference) {
        Some(ParsedReference {
            scheme: ReferenceScheme::Name,
            first,
            second,
            field,
        }) => vec![
            "item".to_string(),
            "view".to_string(),
            "--vault-name".to_string(),
            first.to_string(),
            "--item-title".to_string(),
            second.to_string(),
            "--field".to_string(),
            field.to_string(),
        ],
        _ => vec![
            "item".to_string(),
            "view".to_string(),
            reference.to_string(),
        ],
    }
}

fn validate_reason(reason: &str) -> Result<()> {
    if reason.trim().is_empty() {
        bail!("Audit reason must not be empty");
    }
    if reason.chars().count() > MAX_REASON_CHARS {
        bail!("Audit reason is too long");
    }
    Ok(())
}

/// Reject a secret file that other users can access. The group read bit is
/// tolerated only when the operator opted in; it never allows group write,
/// group execute or any access for others.
fn check_private_file(path: &Path, allow_group_read: bool, label: &str) -> Result<()> {
    let metadata = fs::metadata(path).with_context(|| format!("Unable to inspect {label}"))?;
    let forbidden = if allow_group_read { 0o037 } else { 0o077 };
    if metadata.permissions().mode() & forbidden != 0 {
        if allow_group_read {
            bail!("{label} must not be writable by its group or accessible by others");
        }
        bail!("{label} must not be accessible by group or others");
    }
    Ok(())
}

fn read_token(path: &Path, allow_group_read: bool) -> Result<String> {
    check_private_file(path, allow_group_read, "Proton Pass token file")?;

    let token = fs::read_to_string(path)
        .context("Unable to read Proton Pass token file")?
        .trim()
        .to_string();
    if !token.starts_with("pst_") || !token.contains("::") {
        bail!("Proton Pass token file has an invalid format");
    }
    Ok(token)
}

/// Load the bearer tokens that may use the network listener, one per line.
/// Several tokens allow a rotation without downtime. An unreadable or empty
/// file is an error, so callers fail closed.
fn load_auth_tokens(path: &Path, allow_group_read: bool) -> Result<Vec<String>> {
    check_private_file(path, allow_group_read, "Broker auth token file")?;
    let content = fs::read_to_string(path).context("Unable to read broker auth token file")?;

    let mut tokens = Vec::new();
    for line in content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        if line.len() < MIN_AUTH_TOKEN_BYTES {
            bail!("Broker auth tokens must be at least {MIN_AUTH_TOKEN_BYTES} characters");
        }
        // Clients would otherwise hold a credential for the Proton account.
        if line.starts_with("pst_") {
            bail!("Broker auth tokens must not be Proton Pass agent tokens");
        }
        if line.len() > MAX_AUTH_TOKEN_BYTES || !line.bytes().all(|byte| byte.is_ascii_graphic()) {
            bail!("Broker auth token file has an invalid format");
        }
        tokens.push(line.to_string());
    }
    if tokens.is_empty() {
        bail!("Broker auth token file contains no token");
    }
    if tokens.len() > MAX_AUTH_TOKENS {
        bail!("Broker auth token file contains more than {MAX_AUTH_TOKENS} tokens");
    }
    Ok(tokens)
}

/// Compare without an early exit on the first differing byte. Only the length
/// of the longer input influences the running time.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let mut difference = left.len() ^ right.len();
    for index in 0..left.len().max(right.len()) {
        difference |= usize::from(
            left.get(index).copied().unwrap_or(0) ^ right.get(index).copied().unwrap_or(0),
        );
    }
    std::hint::black_box(difference) == 0
}

/// True only for exactly one `Authorization: Bearer <token>` header whose token
/// equals a configured token. Every configured token is compared.
fn bearer_authorized(headers: &HeaderMap, tokens: &[String]) -> bool {
    let mut values = headers.get_all(AUTHORIZATION).iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return false;
    };
    let Some((scheme, presented)) = value.to_str().ok().and_then(|v| v.split_once(' ')) else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("bearer") || presented.is_empty() {
        return false;
    }

    let mut matched = false;
    for token in tokens {
        matched |= constant_time_eq(presented.as_bytes(), token.as_bytes());
    }
    matched
}

async fn healthcheck(socket: &Path, live: bool) -> Result<()> {
    let path = if live { "/livez" } else { "/healthz" };
    let mut stream = timeout(Duration::from_secs(5), UnixStream::connect(socket))
        .await
        .context("Broker healthcheck connection timed out")??;
    stream
        .write_all(
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .context("Unable to send healthcheck request")?;

    let mut response = Vec::with_capacity(512);
    timeout(Duration::from_secs(5), stream.read_to_end(&mut response))
        .await
        .context("Broker healthcheck response timed out")??;

    if response.starts_with(b"HTTP/1.1 200") {
        Ok(())
    } else {
        bail!("Broker is unhealthy")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::PermissionsExt,
        sync::atomic::{AtomicU64, Ordering},
    };

    #[test]
    fn accepts_valid_reference() {
        assert!(validate_reference("pass://share_123/item_456/password").is_ok());
    }

    #[test]
    fn accepts_valid_name_reference() {
        assert!(validate_reference("proton://docker-secrets/traefik/CF_TUNNEL_ID").is_ok());
    }

    #[test]
    fn rejects_reference_without_field() {
        assert!(validate_reference("pass://share_123/item_456").is_err());
    }

    #[test]
    fn rejects_name_reference_without_field() {
        assert!(validate_reference("proton://docker-secrets/traefik").is_err());
    }

    #[test]
    fn rejects_invalid_reference_scheme() {
        assert!(validate_reference("https://share/item/password").is_err());
    }

    #[test]
    fn id_reference_is_forwarded_as_positional_uri() {
        assert_eq!(
            pass_cli_view_arguments("pass://share_123/item_456/password"),
            vec!["item", "view", "pass://share_123/item_456/password"]
        );
    }

    #[test]
    fn name_reference_is_translated_to_named_flags() {
        assert_eq!(
            pass_cli_view_arguments("proton://docker-secrets/traefik/CF_TUNNEL_ID"),
            vec![
                "item",
                "view",
                "--vault-name",
                "docker-secrets",
                "--item-title",
                "traefik",
                "--field",
                "CF_TUNNEL_ID",
            ]
        );
    }

    #[test]
    fn rejects_reference_with_whitespace() {
        assert!(validate_reference("pass://share id/item/password").is_err());
    }

    #[test]
    fn validates_audit_reason() {
        assert!(validate_reason("Semaphore deploy karakeep").is_ok());
        assert!(validate_reason(" ").is_err());
        assert!(validate_reason(&"x".repeat(301)).is_err());
    }

    #[test]
    fn token_file_must_be_private() {
        let directory = tempfile::tempdir().expect("temp directory");
        let token_path = directory.path().join("token");
        fs::write(&token_path, "pst_example::key\n").expect("write token");

        fs::set_permissions(&token_path, fs::Permissions::from_mode(0o644))
            .expect("set permissions");
        assert!(read_token(&token_path, false).is_err());

        fs::set_permissions(&token_path, fs::Permissions::from_mode(0o400))
            .expect("set permissions");
        assert_eq!(read_token(&token_path, false).unwrap(), "pst_example::key");
    }

    #[tokio::test]
    async fn broker_resolves_secret_without_logging_the_value() {
        let test = BrokerTest::new();
        let manager = Arc::new(AuthManager::new(test.config()));
        manager.ensure_authenticated().await.unwrap();

        let secret = resolve_detached(
            manager,
            ResolveRequest {
                reference: "pass://share_123/item_456/password".into(),
                reason: "Semaphore deploy karakeep".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(secret, "super-secret");

        let log = fs::read_to_string(&test.log_path).unwrap();
        assert!(log.contains("item view pass://share_123/item_456/password"));
        assert!(log.contains("reason=Semaphore deploy karakeep"));
        assert!(!log.contains("super-secret"));
    }

    #[tokio::test]
    async fn cancelled_request_does_not_run_a_queued_lookup() {
        use std::{
            future::{Future, poll_fn},
            task::Poll,
        };

        let test = BrokerTest::new();
        let manager = Arc::new(AuthManager::new(test.config()));
        manager.ensure_authenticated().await.unwrap();

        let gate = manager.command_gate.lock().await;
        let mut queued = Box::pin(resolve_detached(
            Arc::clone(&manager),
            ResolveRequest {
                reference: "pass://share_123/item_456/password".into(),
                reason: "cancelled lookup".into(),
            },
        ));
        poll_fn(|context| {
            assert!(queued.as_mut().poll(context).is_pending());
            Poll::Ready(())
        })
        .await;
        // Let any detached task queue behind the gate before dropping the request.
        tokio::task::yield_now().await;
        drop(queued);
        drop(gate);

        resolve_detached(
            manager,
            ResolveRequest {
                reference: "pass://share_123/item_456/password".into(),
                reason: "active lookup".into(),
            },
        )
        .await
        .unwrap();
        let log = fs::read_to_string(&test.log_path).unwrap();
        assert!(log.contains("reason=active lookup"));
        assert!(!log.contains("reason=cancelled lookup"));
    }

    #[tokio::test]
    async fn broker_logs_in_from_token_when_session_is_missing() {
        let test = BrokerTest::new();
        fs::write(&test.state_path, "logged-out").unwrap();

        let manager = AuthManager::new(test.config());
        manager.ensure_authenticated().await.unwrap();

        let log = fs::read_to_string(&test.log_path).unwrap();
        assert!(log.contains("login token=pst_example::key"));
        assert!(manager.is_healthy());
    }

    #[tokio::test]
    async fn broker_recovers_from_undecryptable_session() {
        let test = BrokerTest::new_self_heal();
        let state = test.session_path.join(".session");

        let manager = AuthManager::new(test.config());
        manager.ensure_authenticated().await.unwrap();

        // The first login is blocked by the corrupt session; the broker purges
        // the local state and a retry creates a fresh, valid session.
        assert!(manager.is_healthy());
        assert!(state.join("valid").exists());
        assert!(!state.join("corrupt").exists());
    }

    #[tokio::test]
    async fn broker_preserves_valid_session_during_transient_network_failure() {
        let test = BrokerTest::new_transient_network_failure();
        let state = test.session_path.join(".session");
        let valid = state.join("valid");

        let manager = AuthManager::new(test.config());
        let error = manager.ensure_authenticated().await.unwrap_err();

        assert!(!manager.is_healthy());
        assert!(valid.exists());
        assert!(error.to_string().contains("preserving session state"));

        fs::write(&test.state_path, "network-up").unwrap();
        manager.ensure_authenticated().await.unwrap();
        assert!(manager.is_healthy());
        assert!(valid.exists());
    }

    #[tokio::test]
    async fn broker_rebuilds_explicitly_invalidated_session() {
        let test = BrokerTest::new_invalidated_session();
        let state = test.session_path.join(".session");

        let manager = AuthManager::new(test.config());
        manager.ensure_authenticated().await.unwrap();

        assert!(manager.is_healthy());
        assert!(state.join("valid").exists());
        assert!(!state.join("invalidated").exists());
    }

    #[test]
    fn purge_session_state_is_idempotent_when_absent() {
        let test = BrokerTest::new();
        let manager = AuthManager::new(test.config());
        // No .session directory exists yet; purging must succeed regardless.
        manager.purge_session_state().unwrap();
        manager.purge_session_state().unwrap();
    }

    #[test]
    fn group_readable_secret_is_accepted_only_when_enabled() {
        let directory = tempfile::tempdir().expect("temp directory");
        let token_path = directory.path().join("token");
        fs::write(&token_path, "pst_example::key\n").expect("write token");

        fs::set_permissions(&token_path, fs::Permissions::from_mode(0o440))
            .expect("set permissions");
        assert!(read_token(&token_path, false).is_err());
        assert_eq!(read_token(&token_path, true).unwrap(), "pst_example::key");

        // The opt-in never admits group write, group execute or other access.
        for mode in [0o460, 0o450, 0o404, 0o444] {
            fs::set_permissions(&token_path, fs::Permissions::from_mode(mode))
                .expect("set permissions");
            assert!(read_token(&token_path, true).is_err(), "mode {mode:o}");
        }
    }

    fn auth_headers(values: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(AUTHORIZATION, value.parse().unwrap());
        }
        headers
    }

    const TOKEN_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const TOKEN_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn bearer_authorization_accepts_only_a_configured_token() {
        let tokens = vec![TOKEN_A.to_string(), TOKEN_B.to_string()];
        assert!(bearer_authorized(
            &auth_headers(&[&format!("Bearer {TOKEN_A}")]),
            &tokens
        ));
        assert!(bearer_authorized(
            &auth_headers(&[&format!("bearer {TOKEN_B}")]),
            &tokens
        ));

        // Missing, wrong, truncated, extended, empty, other scheme, duplicate.
        assert!(!bearer_authorized(&HeaderMap::new(), &tokens));
        assert!(!bearer_authorized(
            &auth_headers(&["Bearer cccccccccccccccccccccccccccccccccccccccc"]),
            &tokens
        ));
        assert!(!bearer_authorized(
            &auth_headers(&[&format!("Bearer {}", &TOKEN_A[1..])]),
            &tokens
        ));
        assert!(!bearer_authorized(
            &auth_headers(&[&format!("Bearer {TOKEN_A}x")]),
            &tokens
        ));
        assert!(!bearer_authorized(&auth_headers(&["Bearer "]), &tokens));
        assert!(!bearer_authorized(&auth_headers(&["Bearer"]), &tokens));
        assert!(!bearer_authorized(
            &auth_headers(&[&format!("Basic {TOKEN_A}")]),
            &tokens
        ));
        assert!(!bearer_authorized(
            &auth_headers(&[&format!("Bearer {TOKEN_A}"), &format!("Bearer {TOKEN_A}")]),
            &tokens
        ));
    }

    #[test]
    fn bearer_authorization_fails_closed_without_configured_tokens() {
        assert!(!bearer_authorized(
            &auth_headers(&[&format!("Bearer {TOKEN_A}")]),
            &[]
        ));
        assert!(!bearer_authorized(&auth_headers(&["Bearer "]), &[]));
    }

    #[test]
    fn constant_time_comparison_matches_equality() {
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(b"token", b"token"));
        assert!(!constant_time_eq(b"token", b"tokeN"));
        assert!(!constant_time_eq(b"token", b"token2"));
        assert!(!constant_time_eq(b"token2", b"token"));
        assert!(!constant_time_eq(b"", b"x"));
        // Zero padding of the shorter input must not hide a length difference.
        assert!(!constant_time_eq(b"token", b"token\0"));
        assert!(!constant_time_eq(b"", b"\0"));
    }

    #[test]
    fn auth_token_file_rejects_unusable_content() {
        let directory = tempfile::tempdir().expect("temp directory");
        let path = directory.path().join("auth");
        let write = |content: &str| {
            fs::write(&path, content).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
        };
        let _ = fs::remove_file(&path);
        assert!(load_auth_tokens(&path, false).is_err(), "missing file");

        for content in [
            "",
            "\n  \n",
            "short-token",
            "contains a space and is long enough to pass the minimum size",
            "pst_agent-token-that-is-long-enough::0123456789abcdef",
            &"x".repeat(MAX_AUTH_TOKEN_BYTES + 1),
        ] {
            let _ = fs::remove_file(&path);
            write(content);
            assert!(load_auth_tokens(&path, false).is_err(), "{content:?}");
        }

        let _ = fs::remove_file(&path);
        write(&format!("{TOKEN_A}\n\n{TOKEN_B}\n"));
        assert_eq!(
            load_auth_tokens(&path, false).unwrap(),
            vec![TOKEN_A.to_string(), TOKEN_B.to_string()]
        );

        let _ = fs::remove_file(&path);
        write(&format!("{TOKEN_A}\n").repeat(MAX_AUTH_TOKENS + 1));
        assert!(load_auth_tokens(&path, false).is_err(), "too many tokens");

        let _ = fs::remove_file(&path);
        fs::write(&path, format!("{TOKEN_A}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_auth_tokens(&path, false).is_err(), "world readable");
    }

    #[tokio::test]
    async fn failed_recovery_suppresses_further_logins_during_backoff() {
        let test = BrokerTest::new_login_failing();
        let mut config = test.config();
        config.login_backoff_initial = Duration::from_secs(30);
        config.login_backoff_max = Duration::from_secs(60);
        let manager = AuthManager::new(config);

        let first = manager.ensure_authenticated().await.unwrap_err();
        assert!(!first.to_string().contains("suppressed"));
        let second = manager.ensure_authenticated().await.unwrap_err();
        assert!(
            second.to_string().contains("suppressed"),
            "unexpected error: {second}"
        );
        assert!(!manager.is_healthy());

        let log = fs::read_to_string(&test.log_path).unwrap();
        assert_eq!(log.matches("login attempt").count(), 1);
    }

    #[tokio::test]
    async fn default_configuration_retries_login_without_backoff() {
        let test = BrokerTest::new_login_failing();
        let manager = AuthManager::new(test.config());
        assert_eq!(DEFAULT_LOGIN_BACKOFF_SECONDS, 0);

        for _ in 0..3 {
            let error = manager.ensure_authenticated().await.unwrap_err();
            assert!(!error.to_string().contains("suppressed"));
        }
        assert!(manager.login_backoff_remaining().is_none());
        let log = fs::read_to_string(&test.log_path).unwrap();
        assert_eq!(log.matches("login attempt").count(), 3);
    }

    #[tokio::test]
    async fn login_is_retried_after_the_backoff_expires() {
        let test = BrokerTest::new_login_failing();
        let mut config = test.config();
        config.login_backoff_initial = Duration::from_millis(10);
        config.login_backoff_max = Duration::from_millis(10);
        let manager = AuthManager::new(config);

        manager.ensure_authenticated().await.unwrap_err();
        tokio::time::sleep(Duration::from_millis(60)).await;
        let second = manager.ensure_authenticated().await.unwrap_err();
        assert!(!second.to_string().contains("suppressed"));

        let log = fs::read_to_string(&test.log_path).unwrap();
        assert_eq!(log.matches("login attempt").count(), 2);
    }

    #[tokio::test]
    async fn backoff_grows_exponentially_up_to_its_maximum() {
        let test = BrokerTest::new();
        let mut config = test.config();
        config.login_backoff_initial = Duration::from_secs(10);
        config.login_backoff_max = Duration::from_secs(40);
        let manager = AuthManager::new(config);

        let mut remaining = Vec::new();
        for _ in 0..5 {
            manager.record_recovery_failure();
            remaining.push(manager.login_backoff_remaining().unwrap().0);
        }
        // Each delay is the base shortened by less than 20%, also at the cap.
        for (delay, base) in remaining.iter().zip([10u64, 20, 40, 40, 40]) {
            assert!(*delay <= Duration::from_secs(base));
            assert!(*delay > Duration::from_secs(base * 8 / 10) - Duration::from_secs(1));
        }

        manager.record_recovery_success();
        assert!(manager.login_backoff_remaining().is_none());
    }

    #[tokio::test]
    async fn successful_probe_clears_the_backoff() {
        let test = BrokerTest::new_transient_network_failure();
        let mut config = test.config();
        config.login_backoff_initial = Duration::from_secs(30);
        let manager = AuthManager::new(config);

        manager.ensure_authenticated().await.unwrap_err();
        assert!(manager.login_backoff_remaining().is_some());

        fs::write(&test.state_path, "network-up").unwrap();
        manager.ensure_authenticated().await.unwrap();
        assert!(manager.login_backoff_remaining().is_none());
    }

    #[tokio::test]
    async fn logout_runs_the_forced_logout_command() {
        let test = BrokerTest::new();
        let manager = AuthManager::new(test.config());
        manager.ensure_authenticated().await.unwrap();

        manager.logout().await;

        assert!(!manager.is_healthy());
        let log = fs::read_to_string(&test.log_path).unwrap();
        assert!(log.contains("logout --force"));
    }

    struct BrokerTest {
        _directory: tempfile::TempDir,
        pass_cli_path: PathBuf,
        token_path: PathBuf,
        session_path: PathBuf,
        state_path: PathBuf,
        log_path: PathBuf,
    }

    impl BrokerTest {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let directory = tempfile::tempdir().unwrap();
            let pass_cli_path = directory.path().join("pass-cli");
            let token_path = directory.path().join("token");
            let session_path = directory.path().join("session");
            let state_path = directory.path().join("state");
            let log_path = directory.path().join(format!(
                "commands-{}.log",
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));

            fs::create_dir(&session_path).unwrap();
            fs::write(&token_path, "pst_example::key\n").unwrap();
            fs::set_permissions(&token_path, fs::Permissions::from_mode(0o400)).unwrap();
            fs::write(&state_path, "logged-in").unwrap();

            let script = format!(
                r#"#!/bin/sh
set -eu
state="{}"
log="{}"
case "$1" in
  info)
    test "$(cat "$state")" = "logged-in"
    ;;
  login)
    printf 'login token=%s\n' "$PROTON_PASS_PERSONAL_ACCESS_TOKEN" >> "$log"
    printf 'logged-in' > "$state"
    ;;
  item)
    printf 'item view %s reason=%s\n' "$3" "$PROTON_PASS_AGENT_REASON" >> "$log"
    printf 'super-secret\n'
    ;;
  logout)
    printf 'logout %s\n' "$2" >> "$log"
    ;;
  *)
    exit 1
    ;;
esac
"#,
                state_path.display(),
                log_path.display()
            );
            fs::write(&pass_cli_path, script).unwrap();
            fs::set_permissions(&pass_cli_path, fs::Permissions::from_mode(0o700)).unwrap();

            Self {
                _directory: directory,
                pass_cli_path,
                token_path,
                session_path,
                state_path,
                log_path,
            }
        }

        /// Build a harness whose mock pass-cli starts with a corrupt local
        /// session: `login` fails while `<session_dir>/.session/corrupt` exists
        /// and no `valid` marker is present, mimicking an undecryptable session
        /// that blocks every command until the state is purged.
        fn new_self_heal() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let pass_cli_path = directory.path().join("pass-cli");
            let token_path = directory.path().join("token");
            let session_path = directory.path().join("session");
            let state_path = directory.path().join("state");
            let log_path = directory.path().join("commands-self-heal.log");

            fs::create_dir(&session_path).unwrap();
            fs::write(&token_path, "pst_example::key\n").unwrap();
            fs::set_permissions(&token_path, fs::Permissions::from_mode(0o400)).unwrap();

            let state = session_path.join(".session");
            fs::create_dir_all(&state).unwrap();
            fs::write(state.join("corrupt"), "x").unwrap();

            let script = r#"#!/bin/sh
set -eu
sd="$PROTON_PASS_SESSION_DIR/.session"
case "$1" in
  info)
    test -f "$sd/valid"
    ;;
  login)
    if [ -f "$sd/corrupt" ]; then
      echo 'Error: AEAD decryption error while opening local session' >&2
      exit 1
    fi
    mkdir -p "$sd"
    : > "$sd/valid"
    ;;
  *)
    exit 1
    ;;
esac
"#;
            fs::write(&pass_cli_path, script).unwrap();
            fs::set_permissions(&pass_cli_path, fs::Permissions::from_mode(0o700)).unwrap();

            Self {
                _directory: directory,
                pass_cli_path,
                token_path,
                session_path,
                state_path,
                log_path,
            }
        }

        /// Build a harness with a valid persisted session while network access
        /// is temporarily unavailable. `info` reports DNS failure and `login`
        /// correctly refuses to replace the already-authenticated session.
        fn new_transient_network_failure() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let pass_cli_path = directory.path().join("pass-cli");
            let token_path = directory.path().join("token");
            let session_path = directory.path().join("session");
            let state_path = directory.path().join("network-state");
            let log_path = directory.path().join("commands-network.log");

            let state = session_path.join(".session");
            fs::create_dir_all(&state).unwrap();
            fs::write(state.join("valid"), "x").unwrap();
            fs::write(&state_path, "network-down").unwrap();
            fs::write(&token_path, "pst_example::key\n").unwrap();
            fs::set_permissions(&token_path, fs::Permissions::from_mode(0o400)).unwrap();

            let script = format!(
                r#"#!/bin/sh
set -eu
network_state="{}"
sd="$PROTON_PASS_SESSION_DIR/.session"
case "$1" in
  info)
    if [ "$(cat "$network_state")" = "network-down" ]; then
      echo 'Error: failed to connect to host: error resolving destination' >&2
      exit 1
    fi
    test -f "$sd/valid"
    ;;
  login)
    if [ -f "$sd/valid" ]; then
      echo 'Error: Already authenticated' >&2
      exit 1
    fi
    exit 1
    ;;
  *)
    exit 1
    ;;
esac
"#,
                state_path.display()
            );
            fs::write(&pass_cli_path, script).unwrap();
            fs::set_permissions(&pass_cli_path, fs::Permissions::from_mode(0o700)).unwrap();

            Self {
                _directory: directory,
                pass_cli_path,
                token_path,
                session_path,
                state_path,
                log_path,
            }
        }

        /// Build a harness with local state that the service explicitly reports
        /// as invalidated. The first login sees the still-present local marker;
        /// after the broker purges it, a second login creates a valid session.
        fn new_invalidated_session() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let pass_cli_path = directory.path().join("pass-cli");
            let token_path = directory.path().join("token");
            let session_path = directory.path().join("session");
            let state_path = directory.path().join("state");
            let log_path = directory.path().join("commands-invalidated.log");

            let state = session_path.join(".session");
            fs::create_dir_all(&state).unwrap();
            fs::write(state.join("invalidated"), "x").unwrap();
            fs::write(&token_path, "pst_example::key\n").unwrap();
            fs::set_permissions(&token_path, fs::Permissions::from_mode(0o400)).unwrap();

            let script = r#"#!/bin/sh
set -eu
sd="$PROTON_PASS_SESSION_DIR/.session"
case "$1" in
  info)
    if [ -f "$sd/invalidated" ]; then
      echo 'Error: failed to authenticate: non-existent session' >&2
      exit 1
    fi
    test -f "$sd/valid"
    ;;
  login)
    if [ -f "$sd/invalidated" ]; then
      echo 'Error: Already authenticated' >&2
      exit 1
    fi
    mkdir -p "$sd"
    : > "$sd/valid"
    ;;
  *)
    exit 1
    ;;
esac
"#;
            fs::write(&pass_cli_path, script).unwrap();
            fs::set_permissions(&pass_cli_path, fs::Permissions::from_mode(0o700)).unwrap();

            Self {
                _directory: directory,
                pass_cli_path,
                token_path,
                session_path,
                state_path,
                log_path,
            }
        }

        /// Build a harness whose `login` always fails, counting each attempt.
        fn new_login_failing() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let pass_cli_path = directory.path().join("pass-cli");
            let token_path = directory.path().join("token");
            let session_path = directory.path().join("session");
            let state_path = directory.path().join("state");
            let log_path = directory.path().join("commands-login-failing.log");

            fs::create_dir(&session_path).unwrap();
            fs::write(&token_path, "pst_example::key\n").unwrap();
            fs::set_permissions(&token_path, fs::Permissions::from_mode(0o400)).unwrap();

            let script = format!(
                r#"#!/bin/sh
set -eu
case "$1" in
  info)
    echo 'Error: failed to authenticate: invalid token' >&2
    exit 1
    ;;
  login)
    printf 'login attempt\n' >> "{}"
    echo 'Error: failed to authenticate: invalid token' >&2
    exit 1
    ;;
  *)
    exit 1
    ;;
esac
"#,
                log_path.display()
            );
            fs::write(&pass_cli_path, script).unwrap();
            fs::set_permissions(&pass_cli_path, fs::Permissions::from_mode(0o700)).unwrap();

            Self {
                _directory: directory,
                pass_cli_path,
                token_path,
                session_path,
                state_path,
                log_path,
            }
        }

        fn config(&self) -> Config {
            Config {
                socket: self.session_path.join("broker.sock"),
                session_dir: self.session_path.clone(),
                token_file: self.token_path.clone(),
                pass_cli: self.pass_cli_path.clone(),
                command_timeout: Duration::from_secs(2),
                session_check_interval: Duration::from_secs(300),
                listen_addr: None,
                auth_token_file: None,
                allow_group_readable_secrets: false,
                logout_on_shutdown: false,
                login_backoff_initial: Duration::ZERO,
                login_backoff_max: Duration::from_secs(300),
            }
        }
    }
}

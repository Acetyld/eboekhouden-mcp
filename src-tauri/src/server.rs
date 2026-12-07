//! `eb-mcp-server`: the core of EB MCP without windows, for a server behind an MCP gateway (Bifrost).
//!
//! The same tools, sign-in, approval queue and request log as the app, set up from the environment:
//!
//! - `EB_MCP_TOKEN` (required, at least 32 characters): the bearer token the gateway sends.
//! - `EB_MCP_DATA` (default `/data`): `accounts.json` (the account list, as the app writes it, with each
//!   account's rights), and the request log and approval history EB MCP keeps there.
//! - `EB_MCP_ACCOUNT_<id>_USERNAME` and `_PASSWORD` per account (`creds::env_name`): there is no 1Password app
//!   or Keychain on a server.
//! - `EB_MCP_LISTEN` (default `0.0.0.0:47821`) and `EB_MCP_HOSTS` (default `eb-mcp,localhost,127.0.0.1`): the
//!   address to bind and the Host names a request may use, comma-separated, without a port.
//! - `EB_MCP_KEEP_SIGNED_IN` (default `true`): Blijf ingelogd. With `false`, `EB_MCP_IDLE_MINUTES` (default 30).
//! - `EB_MCP_CHAT_APPROVAL` (default `true`): Akkoord in de chat. There is no window to approve in, so a change
//!   that needs approval waits until the AI client calls `akkoord_geven`, which it may do only after the user
//!   said yes to that change in the chat (tools.rs). With `false` such a change can only be withdrawn.
//!
//! Nothing here reads files on another computer: tools that take a path read it on the server.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use uuid::Uuid;

use crate::accounts::AccountStore;
use crate::ebapi::EbClient;
use crate::signin::{SessionJar, SigninEvent, SigninView};
use crate::state::{AppEvent, AppState};
use crate::{approvals, creds, logstore, mcp, signin};

/// How the server was asked to run.
pub struct Config {
    pub token: String,
    pub data: PathBuf,
    pub listen: SocketAddr,
    pub hosts: Vec<String>,
    pub keep_signed_in: bool,
    pub idle_minutes: u32,
    pub chat_approval: bool,
    pub credentials: HashMap<Uuid, (String, String)>,
}

/// The shortest token the server accepts: the app makes 64 hex characters.
const MIN_TOKEN: usize = 32;

/// How often the request log and the approval history are saved at most, when they changed (as in the app).
const SAVE_EVERY: Duration = Duration::from_secs(30);

/// How often Blijf ingelogd asks e-Boekhouden whether each session still stands (as in the app).
const KEEP_ALIVE_EVERY: Duration = Duration::from_secs(5 * 60);

impl Config {
    /// The configuration from the process's environment. The accounts are read from `EB_MCP_DATA` first,
    /// since their ids name the credential variables.
    pub fn from_env() -> Result<(Self, AccountStore), String> {
        Self::from(|name| std::env::var(name).ok())
    }

    fn from(var: impl Fn(&str) -> Option<String>) -> Result<(Self, AccountStore), String> {
        let token = var("EB_MCP_TOKEN").unwrap_or_default().trim().to_owned();
        if token.chars().count() < MIN_TOKEN {
            return Err(format!(
                "EB_MCP_TOKEN ontbreekt of is korter dan {MIN_TOKEN} tekens"
            ));
        }
        let data = PathBuf::from(var("EB_MCP_DATA").unwrap_or_else(|| "/data".into()));
        let listen = var("EB_MCP_LISTEN")
            .unwrap_or_else(|| "0.0.0.0:47821".into())
            .parse()
            .map_err(|e| format!("EB_MCP_LISTEN is geen adres met poort: {e}"))?;
        let hosts = list(
            var("EB_MCP_HOSTS")
                .as_deref()
                .unwrap_or("eb-mcp,localhost,127.0.0.1"),
        );
        if hosts.is_empty() {
            return Err("EB_MCP_HOSTS noemt geen enkele host".into());
        }
        let keep_signed_in = flag(var("EB_MCP_KEEP_SIGNED_IN"), true, "EB_MCP_KEEP_SIGNED_IN")?;
        let idle_minutes = match var("EB_MCP_IDLE_MINUTES") {
            Some(v) => v
                .trim()
                .parse::<u32>()
                .ok()
                .filter(|m| *m > 0)
                .ok_or("EB_MCP_IDLE_MINUTES is geen positief aantal minuten")?,
            None => 30,
        };
        let chat_approval = flag(var("EB_MCP_CHAT_APPROVAL"), true, "EB_MCP_CHAT_APPROVAL")?;
        let accounts = AccountStore::open(&data)
            .map_err(|e| format!("accounts.json in {} niet te lezen: {e}", data.display()))?;
        let mut credentials = HashMap::new();
        for account in accounts.list() {
            let username = var(&creds::env_name(account.id, "USERNAME"));
            let password = var(&creds::env_name(account.id, "PASSWORD"));
            if let (Some(username), Some(password)) = (username, password)
                && !username.trim().is_empty()
                && !password.is_empty()
            {
                credentials.insert(account.id, (username.trim().to_owned(), password));
            }
        }
        Ok((
            Self {
                token,
                data,
                listen,
                hosts,
                keep_signed_in,
                idle_minutes,
                chat_approval,
                credentials,
            },
            accounts,
        ))
    }
}

fn list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|h| h.trim().to_ascii_lowercase())
        .filter(|h| !h.is_empty())
        .collect()
}

fn flag(value: Option<String>, default: bool, name: &str) -> Result<bool, String> {
    match value
        .as_deref()
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        None | Some("") => Ok(default),
        Some("1" | "true" | "ja" | "yes" | "on") => Ok(true),
        Some("0" | "false" | "nee" | "no" | "off") => Ok(false),
        Some(other) => Err(format!("{name} is geen ja of nee: {other:?}")),
    }
}

/// A sign-in on the server: no window follows it, the log says how it ended.
struct Logged;

impl SigninView for Logged {
    fn step(&self, event: &SigninEvent) {
        log::info!(
            "sign-in {}: {:?}{}",
            event.account_id,
            event.step,
            event
                .message
                .as_deref()
                .map(|m| format!(" ({m})"))
                .unwrap_or_default()
        );
    }
}

/// Sets up the core from `config` and serves until the process is stopped.
pub async fn run(config: Config, accounts: AccountStore) -> Result<(), String> {
    let account_count = accounts.list().len();
    let missing: Vec<String> = accounts
        .list()
        .iter()
        .filter(|a| !config.credentials.contains_key(&a.id))
        .map(|a| a.label.clone())
        .collect();
    creds::use_environment(config.credentials);

    let state = Arc::new(AppState::new(
        accounts,
        EbClient::production(),
        Arc::new(SessionJar::default()),
    ));
    state.log.open(logstore::log_file(&config.data));
    state.approvals.open(approvals::history_file(&config.data));
    // A call through a gateway may not stay open for minutes: a change that needs approval answers at once.
    state.set_approval_wait(None);
    state.set_chat_approval(config.chat_approval);

    let signing = state.clone();
    state.on_sign_in(move |id| {
        let view: Arc<dyn SigninView> = Arc::new(Logged);
        tokio::spawn(signin::sign_in(
            view,
            signing.clone(),
            signing.signins.clone(),
            id,
        ));
    });

    // Saved when changed, every SAVE_EVERY, after each change of the queue, and when the process stops.
    let saving = state.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(SAVE_EVERY).await;
            save(&saving).await;
        }
    });
    let mut events = state.events.subscribe();
    let watching = state.clone();
    tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(AppEvent::ApprovalsChanged)
                | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    save_approvals(&watching).await
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    // Every minute: with Blijf ingelogd the check that keeps the sessions alive, otherwise idle sign-out.
    let (keep, idle) = (
        config.keep_signed_in,
        Duration::from_secs(u64::from(config.idle_minutes) * 60),
    );
    let idle_state = state.clone();
    tokio::spawn(async move {
        let mut kept_alive: Option<std::time::Instant> = None;
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            if keep {
                if kept_alive.is_none_or(|at| at.elapsed() >= KEEP_ALIVE_EVERY) {
                    kept_alive = Some(std::time::Instant::now());
                    idle_state.keep_alive_all().await;
                }
            } else {
                idle_state.sign_out_idle(idle);
            }
        }
    });

    log::info!(
        "EB MCP {} serves {} on {} (hosts {}), {} account(s), Blijf ingelogd {}, akkoord in de chat {}",
        env!("CARGO_PKG_VERSION"),
        mcp::PATH,
        config.listen,
        config.hosts.join(", "),
        account_count,
        if keep { "aan" } else { "uit" },
        if config.chat_approval { "aan" } else { "uit" },
    );
    if !missing.is_empty() {
        log::warn!(
            "no credentials in the environment for: {}",
            missing.join(", ")
        );
    }

    let router = mcp::router_for(
        state.clone(),
        Arc::new(RwLock::new(config.token)),
        &config.hosts,
    );
    let result = tokio::select! {
        served = mcp::serve_at(config.listen, router) => served.map_err(|e| format!("de server stopte: {e}")),
        _ = stopped() => Ok(()),
    };
    state.sign_out_all("eb-mcp-server stopt");
    save(&state).await;
    result
}

/// Resolves when the process is asked to stop (SIGTERM from Docker, or Ctrl-C).
async fn stopped() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(term) => term,
            Err(_) => return std::future::pending().await,
        };
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn save(state: &Arc<AppState>) {
    if state.log.dirty() {
        let saving = Arc::clone(state);
        match tokio::task::spawn_blocking(move || saving.log.save()).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => log::warn!("request log not saved: {e}"),
            Err(e) => log::warn!("request log not saved: {e}"),
        }
    }
    save_approvals(state).await;
}

async fn save_approvals(state: &Arc<AppState>) {
    if !state.approvals.dirty() {
        return;
    }
    let saving = Arc::clone(state);
    match tokio::task::spawn_blocking(move || saving.approvals.save()).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => log::warn!("approval history not saved: {e}"),
        Err(e) => log::warn!("approval history not saved: {e}"),
    }
}

/// A plain logger to standard error, for `docker logs`. Never logs a password: nothing in the core does.
pub struct StderrLog;

impl log::Log for StderrLog {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            eprintln!("{} {}: {}", record.level(), record.target(), record.args());
        }
    }

    fn flush(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir_with_account() -> (PathBuf, Uuid) {
        let dir = std::env::temp_dir().join(format!("eb-mcp-server-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let id = Uuid::new_v4();
        let accounts = serde_json::json!([{
            "id": id, "label": "Test B.V.", "username": "", "store": "onePassword",
            "opRef": "op://Kluis/item", "administration": null,
            "rights": {"change": "ask", "delete": "ask", "send": "ask", "heavy": "ask"}
        }]);
        std::fs::write(dir.join("accounts.json"), accounts.to_string()).unwrap();
        (dir, id)
    }

    #[test]
    fn reads_the_environment_with_defaults() {
        let (dir, id) = dir_with_account();
        let env: HashMap<String, String> = [
            ("EB_MCP_TOKEN".to_owned(), "x".repeat(40)),
            ("EB_MCP_DATA".to_owned(), dir.display().to_string()),
            (
                creds::env_name(id, "USERNAME"),
                " dion@example.nl ".to_owned(),
            ),
            (creds::env_name(id, "PASSWORD"), "geheim".to_owned()),
        ]
        .into();
        let (config, accounts) = Config::from(|n| env.get(n).cloned()).unwrap();
        assert_eq!(accounts.list().len(), 1);
        assert_eq!(config.listen, "0.0.0.0:47821".parse().unwrap());
        assert_eq!(config.hosts, ["eb-mcp", "localhost", "127.0.0.1"]);
        assert!(config.keep_signed_in && config.chat_approval);
        assert_eq!(
            config.credentials.get(&id),
            Some(&("dion@example.nl".to_owned(), "geheim".to_owned()))
        );
    }

    #[test]
    fn refuses_a_short_token_and_a_bad_flag() {
        let (dir, _) = dir_with_account();
        let data = dir.display().to_string();
        let short: HashMap<&str, String> = [
            ("EB_MCP_TOKEN", "kort".to_owned()),
            ("EB_MCP_DATA", data.clone()),
        ]
        .into();
        assert!(Config::from(|n| short.get(n).cloned()).is_err());
        let bad: HashMap<&str, String> = [
            ("EB_MCP_TOKEN", "x".repeat(40)),
            ("EB_MCP_DATA", data),
            ("EB_MCP_CHAT_APPROVAL", "misschien".to_owned()),
        ]
        .into();
        assert!(Config::from(|n| bad.get(n).cloned()).is_err());
    }

    #[test]
    fn names_the_credential_variables_by_account_id() {
        let id = Uuid::parse_str("0a1b2c3d-0000-4000-8000-00000000abcd").unwrap();
        assert_eq!(
            creds::env_name(id, "PASSWORD"),
            "EB_MCP_ACCOUNT_0A1B2C3D00004000800000000000ABCD_PASSWORD"
        );
    }
}

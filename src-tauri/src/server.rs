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
//! - `EB_MCP_CHAT_APPROVAL` (default `false`): Akkoord in de chat. There is no window to approve in, so a change
//!   that needs approval is refused. With `true`, adding and changing wait until the AI client calls
//!   `akkoord_geven`, which it may do only after the user said yes to that change in the chat (tools.rs). The
//!   server cannot check that the user said it, so deleting, sending and far-reaching changes stay refused
//!   either way: they only run for an account that allows them without approval.
//! - `EB_MCP_CHAT_APPROVAL_DANGER` (default `false`, only with `EB_MCP_CHAT_APPROVAL`): the chat may also approve
//!   deleting, sending and far-reaching changes. Only for a server that a phone approval of the user opens,
//!   such as the Bifrost gateway's mcp-gate (Face ID, then open for a few hours). EB MCP still cannot check the
//!   yes in the chat itself.
//! - `AKKOORD_SLEUTEL` (optional, at least 32 characters): the secret this server shares with the approval service
//!   `akkoord` of the gateway, and `AKKOORD_DOEL`, the name `akkoord` has for this server. With both, the tools
//!   `akkoord_voorbeeld` and `akkoord_uitvoeren` exist (tools/akkoord.rs): `akkoord` shows the user a card with
//!   every change and carries out what they approved, each with a proof signed with the secret.
//! - `AKKOORD_ALLEEN` (default `false`): a change that asks approval goes through `akkoord` only; `akkoord_geven`,
//!   `uitvoeren` and the queue refuse it. What an account allows without approval still runs.
//! - `EB_MCP_FILES` (optional, an existing folder): the only folder a tool reads a file from by path (`pad`) or
//!   saves a file in (`map`). Without it both are refused, and a file comes in the call or through the upload
//!   service (upload.rs). A path is followed through its links first, so a link out of the folder is refused.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use uuid::Uuid;

use crate::accounts::AccountStore;
use crate::ebapi::EbClient;
use crate::signin::{SessionJar, SigninEvent, SigninView};
use crate::state::{AppEvent, AppState, now_ms};
use crate::tools::{Akkoord, Sleutel};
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
    pub chat_approval_danger: bool,
    pub akkoord: Option<Sleutel>,
    pub akkoord_alleen: bool,
    pub files: Option<PathBuf>,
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
        let chat_approval = flag(var("EB_MCP_CHAT_APPROVAL"), false, "EB_MCP_CHAT_APPROVAL")?;
        let chat_approval_danger = flag(
            var("EB_MCP_CHAT_APPROVAL_DANGER"),
            false,
            "EB_MCP_CHAT_APPROVAL_DANGER",
        )?;
        if chat_approval_danger && !chat_approval {
            return Err(
                "EB_MCP_CHAT_APPROVAL_DANGER vraagt ook EB_MCP_CHAT_APPROVAL=true".to_owned(),
            );
        }
        let gezet = |name: &str| {
            var(name)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        let akkoord = gezet("AKKOORD_SLEUTEL")
            .map(|sleutel| {
                let doel = gezet("AKKOORD_DOEL").unwrap_or_default();
                Sleutel::new(&sleutel, &doel, now_ms() / 1000)
            })
            .transpose()?;
        let akkoord_alleen = flag(gezet("AKKOORD_ALLEEN"), false, "AKKOORD_ALLEEN")?;
        let files = match var("EB_MCP_FILES")
            .map(|f| f.trim().to_owned())
            .filter(|f| !f.is_empty())
        {
            // Followed through its links once, here: a path is compared with the folder as it really is.
            Some(folder) => Some(
                std::fs::canonicalize(&folder)
                    .ok()
                    .filter(|f| f.is_dir())
                    .ok_or(format!("EB_MCP_FILES is geen bestaande map: {folder}"))?,
            ),
            None => None,
        };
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
                chat_approval_danger,
                akkoord,
                akkoord_alleen,
                files,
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
    state.set_headless();
    state.set_chat_approval(config.chat_approval);
    state.set_chat_approval_danger(config.chat_approval_danger);
    // Before the router is made: without the key the tools of `akkoord` do not exist.
    let akkoord = config.akkoord.is_some();
    if let Some(sleutel) = config.akkoord {
        state.set_akkoord(Akkoord::new(sleutel));
    }
    state.set_akkoord_alleen(config.akkoord_alleen);
    crate::tools::limit_files_to(config.files.clone());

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
        "EB MCP {} serves {} on {} (hosts {}), {} account(s), Blijf ingelogd {}, akkoord in de chat {}{}, dienst akkoord {}{}, bestanden {}",
        env!("CARGO_PKG_VERSION"),
        mcp::PATH,
        config.listen,
        config.hosts.join(", "),
        account_count,
        if keep { "aan" } else { "uit" },
        if config.chat_approval { "aan" } else { "uit" },
        if config.chat_approval_danger {
            " (ook verwijderen, versturen en ingrijpend)"
        } else {
            ""
        },
        if akkoord { "aan" } else { "uit" },
        if config.akkoord_alleen {
            " (enige weg)"
        } else {
            ""
        },
        config
            .files
            .as_ref()
            .map_or("uit".to_owned(), |f| f.display().to_string()),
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
        Some(mcp::SERVER_SESSION_IDLE),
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
        assert!(config.keep_signed_in);
        assert!(!config.chat_approval, "approving in the chat is asked for");
        assert_eq!(config.files, None, "no folder to read or save files in");
        assert_eq!(
            config.credentials.get(&id),
            Some(&("dion@example.nl".to_owned(), "geheim".to_owned()))
        );
    }

    /// Akkoord in de chat is asked for, and the folder for files is an existing one, followed through its links.
    #[test]
    fn reads_chat_approval_and_the_folder_for_files() {
        let (dir, _) = dir_with_account();
        let files = dir.join("bestanden");
        std::fs::create_dir_all(&files).unwrap();
        let env = |files: String| -> HashMap<&str, String> {
            [
                ("EB_MCP_TOKEN", "x".repeat(40)),
                ("EB_MCP_DATA", dir.display().to_string()),
                ("EB_MCP_CHAT_APPROVAL", "ja".to_owned()),
                ("EB_MCP_FILES", files),
            ]
            .into()
        };
        let set = env(format!(" {} ", files.display()));
        let (config, _) = Config::from(|n| set.get(n).cloned()).unwrap();
        assert!(config.chat_approval);
        assert_eq!(config.files, Some(std::fs::canonicalize(&files).unwrap()));
        let gone = env(dir.join("weg").display().to_string());
        let Err(error) = Config::from(|n| gone.get(n).cloned()) else {
            panic!("a folder that is not there is refused");
        };
        assert!(error.contains("EB_MCP_FILES"), "{error}");
        let file = env(dir.join("accounts.json").display().to_string());
        assert!(Config::from(|n| file.get(n).cloned()).is_err());
    }

    /// The approval service is off unless its secret is there, and half a configuration stops the start.
    #[test]
    fn reads_the_settings_of_akkoord() {
        let (dir, _) = dir_with_account();
        let config = |set: &[(&str, &str)]| {
            Config::from(|name| match name {
                "EB_MCP_TOKEN" => Some("x".repeat(40)),
                "EB_MCP_DATA" => Some(dir.display().to_string()),
                _ => set
                    .iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, v)| (*v).to_owned()),
            })
            .map(|(config, _)| (config.akkoord.is_some(), config.akkoord_alleen))
        };
        let lang = "s".repeat(32);
        assert_eq!(config(&[]), Ok((false, false)));
        let leeg = [("AKKOORD_SLEUTEL", " "), ("AKKOORD_ALLEEN", "")];
        assert_eq!(config(&leeg), Ok((false, false)));
        let doel = ("AKKOORD_DOEL", "eboekhouden_wijzigen");
        let sleutel = ("AKKOORD_SLEUTEL", lang.as_str());
        assert_eq!(config(&[sleutel, doel]), Ok((true, false)));
        // Closed without a key too: then nothing that asks approval gets through.
        assert_eq!(config(&[("AKKOORD_ALLEEN", "true")]), Ok((false, true)));
        assert!(config(&[sleutel]).unwrap_err().contains("AKKOORD_DOEL"));
        let kort = config(&[("AKKOORD_SLEUTEL", "geheim"), doel]).unwrap_err();
        assert!(kort.contains("AKKOORD_SLEUTEL"), "{kort}");
        assert!(!kort.contains("geheim"), "{kort}");
        assert!(config(&[("AKKOORD_ALLEEN", "misschien")]).is_err());
    }

    /// Approving deleting, sending and far-reaching changes in the chat is asked for, and only with chat approval.
    #[test]
    fn reads_chat_approval_for_danger_only_with_chat_approval() {
        let (dir, _) = dir_with_account();
        let env = |chat: &str| -> HashMap<&str, String> {
            [
                ("EB_MCP_TOKEN", "x".repeat(40)),
                ("EB_MCP_DATA", dir.display().to_string()),
                ("EB_MCP_CHAT_APPROVAL", chat.to_owned()),
                ("EB_MCP_CHAT_APPROVAL_DANGER", "true".to_owned()),
            ]
            .into()
        };
        let on = env("true");
        let (config, _) = Config::from(|n| on.get(n).cloned()).unwrap();
        assert!(config.chat_approval && config.chat_approval_danger);
        let off = env("false");
        assert!(Config::from(|n| off.get(n).cloned()).is_err());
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

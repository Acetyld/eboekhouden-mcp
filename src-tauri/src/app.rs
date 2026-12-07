//! The menu-bar app: Tauri's windows, tray, menus, notifications and updates around the core in the
//! other modules. Only in builds with the `app` feature (the default); `eb-mcp-server` runs the core without it.

use crate::{
    accounts, approvals, connect, creds, glass, logstore, mcp, reqlog, secrets, settings, signin,
    state, statement, tools, tray, updates,
};

use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, State, WindowEvent,
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
};
use uuid::Uuid;

use crate::accounts::{Account, AccountInput, AccountStore, Store};
use crate::ebapi::EbClient;
use crate::settings::{Settings, SettingsStore};
use crate::signin::{SessionJar, Signins};
use crate::state::{AppState, SessionView};

const PANEL: &str = "panel";
pub(crate) const MAIN: &str = "main";

/// What the UI shows about the local server. The token itself never leaves Rust
/// unless the user asks to copy it.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ServerInfo {
    url: String,
    token_tail: String,
    running: bool,
    error: Option<String>,
    sessions: usize,
    log_count: usize,
    /// How many tools the server offers.
    tool_count: usize,
}

struct Server {
    token: Arc<RwLock<String>>,
    store: Box<dyn secrets::SecretStore>,
    error: Mutex<Option<String>>,
}

impl Server {
    fn token(&self) -> String {
        self.token.read().unwrap().clone()
    }
}

/// An account with what is happening to it right now.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AccountView {
    #[serde(flatten)]
    account: Account,
    session: Option<SessionView>,
    signing_in: bool,
    /// The newest step of this account's latest sign-in since EB MCP started, its end state included.
    signin: Option<signin::SigninEvent>,
}

type Shared<'a, T> = State<'a, Arc<T>>;

/// Events go to EB MCP's two windows, the main window and the tray panel.
pub(crate) fn to_our_windows<S: Serialize + Clone>(app: &AppHandle, event: &str, payload: S) {
    for label in [MAIN, PANEL] {
        let _ = app.emit_to(label, event, payload.clone());
    }
}

#[tauri::command]
fn server_info(server: Shared<'_, Server>, app_state: Shared<'_, AppState>) -> ServerInfo {
    let error = server.error.lock().unwrap().clone();
    ServerInfo {
        url: mcp::url(),
        token_tail: secrets::token_tail(&server.token()).to_owned(),
        running: error.is_none(),
        error,
        sessions: app_state.session_count(),
        log_count: app_state.log.len(),
        tool_count: tools::tool_count(),
    }
}

/// Something the user should know from the start of this run (a damaged accounts.json that was kept aside).
struct StartupNotice(Option<String>);

/// The notice of this start, if any; the UI shows it once it has loaded.
#[tauri::command]
fn startup_notice(notice: State<'_, StartupNotice>) -> Option<String> {
    notice.0.clone()
}

#[tauri::command]
fn accounts_list(
    app_state: Shared<'_, AppState>,
    signins: Shared<'_, Signins>,
) -> Vec<AccountView> {
    let sessions = app_state.sessions();
    app_state
        .accounts
        .list()
        .into_iter()
        .map(|account| {
            let (signing_in, signin) = signins.state_of(account.id);
            AccountView {
                session: sessions
                    .iter()
                    .find(|s| s.account_id == account.id)
                    .cloned(),
                signing_in,
                signin,
                account,
            }
        })
        .collect()
}

fn start_sign_in(app: &AppHandle, id: Uuid) {
    let (state, signins) = (
        app.state::<Arc<AppState>>().inner().clone(),
        app.state::<Arc<Signins>>().inner().clone(),
    );
    let view: Arc<dyn signin::SigninView> = Arc::new(Windows(app.clone()));
    tauri::async_runtime::spawn(signin::sign_in(view, state, signins, id));
}

/// A sign-in as the windows follow it: each step to every window, the focus back after 1Password's prompt or
/// Touch ID, and the panel closed at the end when the user has moved on.
struct Windows(AppHandle);

impl signin::SigninView for Windows {
    fn step(&self, event: &signin::SigninEvent) {
        to_our_windows(&self.0, "signin", event.clone());
    }

    fn after_prompt(&self) {
        refocus_after_prompt(&self.0);
    }

    fn ended(&self) {
        // The panel stayed open for this sign-in; if the user has moved on meanwhile, it closes now.
        hide_unfocused_panel(&self.0);
    }
}

/// The Login items in 1Password for the account picker; never a password.
#[tauri::command]
async fn op_items(app: AppHandle) -> Result<Vec<creds::OpItem>, creds::OpListError> {
    let items = creds::op_items().await;
    refocus_after_prompt(&app);
    items
}

/// 1Password's consent prompt and Touch ID take the focus. Without a Dock icon EB MCP then
/// sits behind other apps and looks gone, so the open main window comes back to the front.
/// The panel stays open during a sign-in (see the panel's focus handler in `run`); when it is
/// open, it was where the user started, so it gets the focus last.
pub(crate) fn refocus_main(app: &AppHandle) {
    if let Some(main) = app.get_webview_window(MAIN)
        && main.is_visible().unwrap_or(false)
    {
        let _ = main.unminimize();
        let _ = main.set_focus();
    }
    if let Some(panel) = app.get_webview_window(PANEL)
        && panel.is_visible().unwrap_or(false)
    {
        let _ = panel.set_focus();
    }
}

/// Brings EB MCP back after a prompt of 1Password or Touch ID, unless the user has gone on to another app
/// meanwhile: then the window stays where it is, and whatever they are typing in keeps the focus.
pub(crate) fn refocus_after_prompt(app: &AppHandle) {
    if stays_behind(front_app().as_deref()) {
        return;
    }
    refocus_main(app);
}

/// Whether the app in front is one the user went to on their own: not EB MCP itself, not 1Password and not
/// one of macOS's own agents that ask for Touch ID or a password. An unknown front app counts as ours.
fn stays_behind(front: Option<&str>) -> bool {
    front.is_some_and(|id| {
        let id = id.to_ascii_lowercase();
        id != "dev.sherin.ebmcp"
            && !id.starts_with("com.1password.")
            && !id.starts_with("com.agilebits.")
            && id != "com.apple.securityagent"
            && id != "com.apple.localauthentication.uiagent"
            && id != "com.apple.coreservices.uiagent"
    })
}

/// The bundle identifier of the app that has the keyboard now.
#[cfg(target_os = "macos")]
fn front_app() -> Option<String> {
    use objc2::msg_send;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2_foundation::NSString;
    let class = AnyClass::get(c"NSWorkspace")?;
    // SAFETY: plain getters of AppKit that return an object or nil, and may be called from any thread.
    unsafe {
        let workspace: Option<Retained<AnyObject>> = msg_send![class, sharedWorkspace];
        let front: Option<Retained<AnyObject>> = msg_send![&*workspace?, frontmostApplication];
        let id: Option<Retained<NSString>> = msg_send![&*front?, bundleIdentifier];
        id.map(|id| id.to_string())
    }
}

/// Elsewhere the window comes back as before: Windows Hello and 1Password leave EB MCP behind them.
#[cfg(not(target_os = "macos"))]
fn front_app() -> Option<String> {
    None
}

/// The panel does not hide on focus loss while a sign-in runs (its focus handler in `run`). When the
/// last sign-in ends and the panel is open without the focus, nothing would close it any more, so it
/// hides here, as a menu the user has left.
pub(crate) fn hide_unfocused_panel(app: &AppHandle) {
    if app
        .try_state::<Arc<Signins>>()
        .is_some_and(|signins| signins.any_running())
    {
        return;
    }
    if let Some(panel) = app.get_webview_window(PANEL)
        && panel.is_visible().unwrap_or(false)
        && !panel.is_focused().unwrap_or(true)
    {
        let _ = panel.hide();
    }
}

/// The user left the open panel (it lost the focus, or they clicked outside EB MCP): it hides, as a menu does. Not
/// during a sign-in, which takes the focus itself; `hide_unfocused_panel` closes it when that sign-in ends. The moment
/// is kept, so the tray click that caused it does not open the panel again (`PANEL_REOPEN_GUARD`).
fn hide_left_panel(app: &AppHandle) {
    let Some(panel) = app.get_webview_window(PANEL) else {
        return;
    };
    if app
        .try_state::<Arc<Signins>>()
        .is_some_and(|signins| signins.any_running())
        || !panel.is_visible().unwrap_or(false)
    {
        return;
    }
    let _ = panel.hide();
    if let Some(hidden) = app.try_state::<PanelHidden>() {
        *hidden.0.lock().unwrap() = Some(Instant::now());
    }
}

/// Mouse clicks outside EB MCP, which macOS reports to an app that asks for them.
#[cfg(target_os = "macos")]
mod outside_clicks {
    use std::ptr::NonNull;

    use block2::RcBlock;
    use objc2::msg_send;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject};

    /// `NSEventMaskLeftMouseDown | NSEventMaskRightMouseDown | NSEventMaskOtherMouseDown`.
    const MOUSE_DOWN: u64 = (1 << 1) | (1 << 3) | (1 << 25);

    /// Calls `on_click`, on the main thread, for every mouse button pressed in another app, on the desktop or in the
    /// menu bar, for as long as the app runs. Clicks in EB MCP's own windows and on its own menu-bar icon are not
    /// reported: a global monitor only sees events meant for others. Mouse events need no permission from the user.
    pub fn watch(on_click: impl Fn() + 'static) {
        let Some(events) = AnyClass::get(c"NSEvent") else {
            return;
        };
        let handler = RcBlock::new(move |_event: NonNull<AnyObject>| on_click());
        // SAFETY: +addGlobalMonitorForEventsMatchingMask:handler: takes an NSEventMask (an unsigned 64-bit integer)
        // and a block that gets the NSEvent and returns nothing; AppKit copies the block. It returns the monitor
        // object, or nil.
        let monitor: Option<Retained<AnyObject>> = unsafe {
            msg_send![events, addGlobalMonitorForEventsMatchingMask: MOUSE_DOWN, handler: &*handler]
        };
        match monitor {
            // Never removed: the panel can open at any moment until the app quits.
            Some(monitor) => std::mem::forget(monitor),
            None => log::warn!(
                "no monitor for clicks outside EB MCP; the panel closes on focus loss only"
            ),
        }
    }
}

/// Saving checks the account right away by signing in once through e-Boekhouden's API (signin.rs).
#[tauri::command]
fn account_add(
    app: AppHandle,
    app_state: Shared<'_, AppState>,
    input: AccountInput,
    password: Option<String>,
) -> Result<Account, String> {
    if input.store == Store::System && password.as_deref().unwrap_or_default().is_empty() {
        return Err("Vul het wachtwoord in".into());
    }
    let account = app_state.accounts.add(input)?;
    if account.store == Store::System
        && let Err(e) = creds::save_password(account.id, password.as_deref().unwrap_or_default())
    {
        let _ = app_state.accounts.remove(account.id);
        return Err(format!("Het wachtwoord kon niet in de sleutelhanger: {e}"));
    }
    start_sign_in(&app, account.id);
    Ok(account)
}

/// A new password is optional: empty keeps the one in the store.
#[tauri::command]
fn account_update(
    app_state: Shared<'_, AppState>,
    id: Uuid,
    input: AccountInput,
    password: Option<String>,
) -> Result<Account, String> {
    let before = app_state
        .accounts
        .get(id)
        .ok_or("Dit account bestaat niet meer")?;
    if input.store == Store::System
        && before.store != Store::System
        && password.as_deref().unwrap_or_default().is_empty()
    {
        return Err("Vul het wachtwoord in voor de sleutelhanger".into());
    }
    let account = app_state.accounts.update(id, input)?;
    // A kind of change turned off: what this account still had waiting of that kind is refused. Other sign-in
    // details: what waits was asked for the old ones, so it lapses. The store changed first (approve in
    // tools.rs reads it again after it put a proposal up, so none slips through in between).
    let now = state::now_ms();
    let rights = account.rights;
    let turned_off = app_state.approvals.end_account_where(
        id,
        |proposal| {
            let kind = accounts::Kind::of(&proposal.tool, proposal.danger);
            (rights.level(kind) == accounts::Level::Off)
                .then(|| approvals::Answer::Refused(approvals::turned_off(rights, kind)))
        },
        now,
    );
    let ended = turned_off
        + if account.username != before.username || account.op_ref != before.op_ref {
            app_state.approvals.end_account(
                id,
                approvals::Answer::Lapsed(approvals::LAPSED_ACCOUNT_CHANGED.into()),
                now,
            )
        } else {
            0
        };
    if ended > 0 {
        let _ = app_state.events.send(state::AppEvent::ApprovalsChanged);
    }
    match account.store {
        Store::System => {
            if let Some(password) = password.filter(|p| !p.is_empty()) {
                creds::save_password(id, &password)?;
            }
        }
        // Switching to 1Password takes the old password out of the system store.
        Store::OnePassword => creds::delete_password(id)?,
    }
    Ok(account)
}

#[tauri::command]
fn account_remove(
    app_state: Shared<'_, AppState>,
    signins: Shared<'_, Signins>,
    id: Uuid,
) -> Result<(), String> {
    signins.cancel(id);
    app_state.sign_out(id, "account verwijderd");
    creds::delete_password(id)?;
    app_state.accounts.remove(id)?;
    // After the store: approve (tools.rs) reads it again once its proposal is up.
    if app_state.approvals.end_account(
        id,
        approvals::Answer::Refused(approvals::REFUSED_ACCOUNT_GONE.into()),
        state::now_ms(),
    ) > 0
    {
        let _ = app_state.events.send(state::AppEvent::ApprovalsChanged);
    }
    signins.forget(id);
    let _ = app_state.events.send(state::AppEvent::SessionsChanged);
    Ok(())
}

/// The changes AI clients asked for that wait for the user's approval, oldest first.
#[tauri::command]
fn approvals_list(app_state: Shared<'_, AppState>) -> Vec<approvals::Proposal> {
    app_state.approvals.list()
}

/// The user's answer to one of them. Only Goedkeuren (`approve`) lets the request go to e-Boekhouden; the change
/// then runs in the background, in the task of the tool that asked (tools.rs, `write_tool`).
#[tauri::command]
fn approval_decide(app_state: Shared<'_, AppState>, id: u64, approve: bool) -> Result<(), String> {
    let answered = app_state.approvals.decide(id, approve, state::now_ms());
    let _ = app_state.events.send(state::AppEvent::ApprovalsChanged);
    if answered {
        Ok(())
    } else {
        Err("Dit voorstel wacht niet meer: het is al beantwoord of vervallen".into())
    }
}

/// Akkoord, "Terug naar de AI-client": the user sends a waiting proposal back with a remark instead of approving
/// or refusing it. Nothing goes to e-Boekhouden. The AI client gets the remark as the answer to its call (or
/// through `akkoord_status`), with the sheet as the user left it when the proposal is a statement, so it can
/// make a new proposal from there.
#[tauri::command]
fn approval_return(app_state: Shared<'_, AppState>, id: u64, remark: String) -> Result<(), String> {
    let remark = returned_remark(&remark)?;
    let answered = app_state
        .approvals
        .give_back(id, &remark, returned_message, state::now_ms());
    let _ = app_state.events.send(state::AppEvent::ApprovalsChanged);
    match answered {
        Some(true) => Ok(()),
        _ => Err("Dit voorstel wacht niet meer: het is al beantwoord of vervallen".into()),
    }
}

/// The remark of a proposal that goes back, as one tidy text. It has to say something: without a remark the
/// AI client would not know what to change.
fn returned_remark(remark: &str) -> Result<String, String> {
    const MAX: usize = 2000;
    let remark = remark
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if remark.is_empty() {
        return Err("Schrijf wat er anders moet: zonder opmerking weet de AI-client niet wat hij moet aanpassen".into());
    }
    if remark.chars().count() > MAX {
        return Err(format!("De opmerking is langer dan {MAX} tekens"));
    }
    Ok(remark)
}

/// What the AI client hears of a proposal the user sent back.
fn returned_message(remark: &str, statement: Option<&statement::Statement>) -> String {
    let mut message = format!(
        "De gebruiker heeft dit voorstel in EB MCP teruggestuurd met een opmerking; er is niets gewijzigd in \
         e-Boekhouden. De opmerking van de gebruiker: {remark:?}. Pas het voorstel daarop aan en doe de aanroep \
         opnieuw; vraag het de gebruiker als de opmerking niet duidelijk is."
    );
    if let Some(statement) = statement {
        message.push_str(&format!(
            " Zo stond het controlescherm toen de gebruiker het terugstuurde, in de parameters van \
             afschrift_inlezen (neem over wat de gebruiker zelf heeft ingesteld): {}",
            statement.as_args()
        ));
    }
    message
}

/// Akkoord, the sheet "Afschrift controleren": the lines of the statement a waiting proposal reads in, with
/// what goes along and why not.
#[tauri::command]
fn approval_statement(app_state: Shared<'_, AppState>, id: u64) -> Result<statement::View, String> {
    app_state
        .approvals
        .statement(id)
        .ok_or_else(|| "Dit voorstel wacht niet meer of heeft geen afschrift.".to_owned())
}

/// One change on that sheet: the columns, the start line, the account, a rule, a tick. The proposal follows, so
/// what is approved is what the sheet shows.
#[tauri::command]
fn approval_statement_edit(
    app_state: Shared<'_, AppState>,
    id: u64,
    edit: statement::Edit,
) -> Result<statement::View, String> {
    let view = app_state
        .approvals
        .statement_edit(id, edit)
        .ok_or_else(|| "Dit voorstel wacht niet meer of heeft geen afschrift.".to_owned())??;
    let _ = app_state.events.send(state::AppEvent::ApprovalsChanged);
    Ok(view)
}

/// One answer for several proposals: exactly the ids the user saw, so one that came up meanwhile is never
/// approved unseen. Says which were answered now and which were not waiting any more.
#[tauri::command]
fn approvals_decide_all(
    app_state: Shared<'_, AppState>,
    ids: Vec<u64>,
    approve: bool,
) -> approvals::DecideAll {
    let done = app_state
        .approvals
        .decide_all(&ids, approve, state::now_ms());
    let _ = app_state.events.send(state::AppEvent::ApprovalsChanged);
    done
}

/// What AI clients changed or asked to change, newest first, without the technical data.
#[tauri::command]
fn approvals_history(
    app_state: Shared<'_, AppState>,
    limit: Option<usize>,
) -> Vec<approvals::Record> {
    app_state.approvals.history(limit)
}

/// One proposal with its technical data: the tool's arguments, the request body and the result.
/// Akkoord: the file a waiting proposal sends along, for its preview: the bytes the tool read, which are what
/// goes out after Goedkeuren. Only the file of a proposal that still waits; any other id is refused.
#[tauri::command]
fn approval_file(
    app_state: Shared<'_, AppState>,
    id: u64,
) -> Result<approvals::FilePreview, String> {
    let (file, sent) = app_state
        .approvals
        .waiting_file(id)
        .ok_or_else(|| "Dit voorstel wacht niet meer of heeft geen bestand.".to_owned())?;
    Ok(file.preview(&sent))
}

/// Akkoord: opens the file of a waiting proposal in its own app (Voorvertoning, the PDF reader), or shows it in
/// Finder or Explorer with `reveal`. Only the file of a proposal that still waits, and opening only a PDF or
/// an image: the AI client named the file, and opening anything else could run it.
#[tauri::command]
fn approval_file_open(
    app: AppHandle,
    app_state: Shared<'_, AppState>,
    id: u64,
    reveal: bool,
) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    let (file, _) = app_state
        .approvals
        .waiting_file(id)
        .ok_or_else(|| "Dit voorstel wacht niet meer of heeft geen bestand.".to_owned())?;
    if !std::path::Path::new(&file.path).is_file() {
        return Err(format!("{} staat niet meer op {}.", file.name, file.path));
    }
    if !reveal && !file.openable {
        return Err(format!(
            "{} is geen pdf of afbeelding: zo'n bestand opent EB MCP niet zelf. Bekijk het in zijn map.",
            file.name
        ));
    }
    if reveal {
        app.opener().reveal_item_in_dir(&file.path)
    } else {
        app.opener().open_path(&file.path, None::<&str>)
    }
    .map_err(|e| e.to_string())
}

#[tauri::command]
fn approval_get(app_state: Shared<'_, AppState>, id: u64) -> Result<approvals::Detail, String> {
    app_state
        .approvals
        .get(id)
        .ok_or_else(|| "Dit voorstel staat niet meer in de geschiedenis".into())
}

/// The usernames and 1Password references of the accounts: an export masks them wherever they show up.
fn hidden_account_values(app_state: &AppState) -> Vec<String> {
    let mut hidden = Vec::new();
    for account in app_state.accounts.list() {
        hidden.push(account.username);
        hidden.extend(account.op_ref);
    }
    hidden
}

/// Where an export goes: Downloads, or the app's config folder when that fails.
fn export_dirs(app: &AppHandle) -> Result<Vec<std::path::PathBuf>, String> {
    let dirs: Vec<std::path::PathBuf> = [app.path().download_dir(), app.path().app_config_dir()]
        .into_iter()
        .filter_map(Result::ok)
        .collect();
    if dirs.is_empty() {
        return Err("Er is geen map gevonden om de export in te bewaren.".into());
    }
    Ok(dirs)
}

/// The whole approval history with its technical data, as one gzip file in Downloads (or the app's config
/// folder): a header line, then one record per line, oldest first. Returns its absolute path.
#[tauri::command]
async fn approvals_export(
    app: AppHandle,
    app_state: Shared<'_, AppState>,
) -> Result<String, String> {
    let hidden = hidden_account_values(&app_state);
    let dirs = export_dirs(&app)?;
    let state = app_state.inner().clone();
    let written = tauri::async_runtime::spawn_blocking(move || {
        let exported_at = chrono::Local::now();
        let mut failures = Vec::new();
        for dir in &dirs {
            match state.approvals.export(dir, &hidden, &exported_at) {
                Ok(path) => return Ok(path),
                Err(e) => {
                    log::warn!("approval history export not written: {e}");
                    failures.push(e);
                }
            }
        }
        Err(failures.join("; "))
    })
    .await
    .map_err(|e| format!("De export kon niet worden gemaakt: {e}"))?;
    written
        .map(|path| path.to_string_lossy().into_owned())
        .map_err(|e| format!("De export kon niet worden bewaard: {e}"))
}

#[tauri::command]
fn signin_start(app: AppHandle, id: Uuid) {
    start_sign_in(&app, id);
}

/// Alles inloggen: starts a sign-in for every account without a session that stands. They run side by side,
/// a few at a time (signin.rs, `Signins`); the ids come back so the window can show each one as started.
#[tauri::command]
fn signin_all(app: AppHandle, app_state: Shared<'_, AppState>) -> Vec<Uuid> {
    let ids = app_state.signed_out_accounts();
    for id in &ids {
        start_sign_in(&app, *id);
    }
    ids
}

/// Instellingen › Diagnose: the last sign-ins, step by step, without passwords, codes or cookies.
#[tauri::command]
fn signin_traces(signins: Shared<'_, Signins>) -> Vec<signin::Trace> {
    signins.traces()
}

/// Opens the folder with EB MCP's log files in Finder or Explorer.
#[tauri::command]
fn open_log_dir(app: AppHandle) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    let dir = app.path().app_log_dir().map_err(|e| e.to_string())?;
    app.opener()
        .open_path(dir.to_string_lossy(), None::<&str>)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn signin_cancel(signins: Shared<'_, Signins>, id: Uuid) {
    signins.cancel(id);
}

#[tauri::command]
fn signin_code(signins: Shared<'_, Signins>, id: Uuid, code: String) -> Result<(), String> {
    signins.give_code(id, code)
}

#[tauri::command]
fn sign_out(app_state: Shared<'_, AppState>, id: Uuid) {
    app_state.sign_out(id, "Uitloggen gekozen");
}

#[tauri::command]
fn sign_out_all(app_state: Shared<'_, AppState>) {
    app_state.sign_out_all("Alles uitloggen gekozen");
}

/// The request log, newest first and without bodies.
#[tauri::command]
fn log_list(app_state: Shared<'_, AppState>) -> Vec<reqlog::Entry> {
    app_state.log.list()
}

/// One entry with its request and response, already masked.
#[tauri::command]
fn log_get(app_state: Shared<'_, AppState>, id: u64) -> Option<reqlog::Entry> {
    app_state.log.get(id)
}

/// Leegmaken empties the log on disk too, so it waits off the main thread for a save that may be running.
#[tauri::command]
async fn log_clear(app_state: Shared<'_, AppState>) -> Result<(), String> {
    let state = app_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || state.log.clear())
        .await
        .map_err(|e| format!("Leegmaken lukte niet: {e}"))?;
    let _ = app_state.events.send(state::AppEvent::LogChanged);
    Ok(())
}

/// How often the request log is saved at most, when it changed.
const LOG_SAVE_INTERVAL: Duration = Duration::from_secs(30);

/// How often Blijf ingelogd asks e-Boekhouden whether each session still stands. How long e-Boekhouden keeps
/// an unused session is not published; five minutes is well inside the half hour its sessions were seen to
/// last, and costs one small request per account.
const KEEP_ALIVE_EVERY: Duration = Duration::from_secs(5 * 60);

/// Saves the request log and the approval history when they changed, compressing them off the async
/// runtime's threads.
async fn save_log(app_state: &Arc<AppState>) {
    if app_state.log.dirty() {
        let state = Arc::clone(app_state);
        match tauri::async_runtime::spawn_blocking(move || state.log.save()).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => log::warn!("request log not saved: {e}"),
            Err(e) => log::warn!("request log not saved: {e}"),
        }
    }
    save_approvals(app_state).await;
}

/// Saves the approval history when it changed: after every change of the queue or the history, and with the
/// request log.
async fn save_approvals(app_state: &Arc<AppState>) {
    if !app_state.approvals.dirty() {
        return;
    }
    let state = Arc::clone(app_state);
    match tauri::async_runtime::spawn_blocking(move || state.approvals.save()).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => log::warn!("approval history not saved: {e}"),
        Err(e) => log::warn!("approval history not saved: {e}"),
    }
}

/// The main window's page with the proposals (src/router.ts).
const APPROVALS_ROUTE: &str = "/akkoord";

/// How long proposals that come up close together are gathered into one notification.
const NOTIFY_GATHER: Duration = Duration::from_secs(2);

/// Remembers the highest proposal id that was considered for a notification, so each proposal is
/// announced at most once.
struct Arrivals {
    seen: u64,
}

impl Arrivals {
    /// The waiting proposals that came up since the last look; `last_id` is the highest id given out now.
    fn fresh(&mut self, waiting: &[approvals::Proposal], last_id: u64) -> Vec<approvals::Proposal> {
        let fresh = waiting
            .iter()
            .filter(|p| p.id > self.seen)
            .cloned()
            .collect();
        self.seen = self.seen.max(last_id);
        fresh
    }
}

/// The notification for proposals that came up together: its title and its text, each change with its
/// account.
fn notification_text(fresh: &[approvals::Proposal]) -> (String, String) {
    const SHOWN: usize = 3;
    let title = match fresh.len() {
        1 => "EB MCP: 1 wijziging wacht op je akkoord".to_owned(),
        n => format!("EB MCP: {n} wijzigingen wachten op je akkoord"),
    };
    let mut lines: Vec<String> = fresh
        .iter()
        .take(SHOWN)
        .map(|p| format!("{} ({})", p.title, p.account))
        .collect();
    if fresh.len() > SHOWN {
        lines.push(format!("en nog {}", fresh.len() - SHOWN));
    }
    (title, lines.join("\n"))
}

/// Where each notification of this run leads, by the id it was shown with, so a click on an older one opens
/// its own proposal and not that of the newest. Only the last few are kept; a click the system reports
/// without its notification, or on one that is no longer kept, leads to the Akkoord page with all that wait.
#[derive(Default)]
struct NotificationRoutes {
    next: i32,
    routes: std::collections::VecDeque<(i32, String)>,
}

impl NotificationRoutes {
    const KEPT: usize = 32;

    /// Keeps the route of a notification that is about to show and gives the id to show it with.
    fn add(&mut self, route: String) -> i32 {
        self.next = self.next.checked_add(1).unwrap_or(1);
        if self.routes.len() == Self::KEPT {
            self.routes.pop_front();
        }
        self.routes.push_back((self.next, route));
        self.next
    }

    /// The route of the notification with this id.
    fn route(&self, id: Option<i32>) -> String {
        id.and_then(|id| self.routes.iter().find(|(kept, _)| *kept == id))
            .map_or_else(|| APPROVALS_ROUTE.to_owned(), |(_, route)| route.clone())
    }
}

/// Where a click on the notification for `fresh` leads: the proposal itself when there is one, else the
/// Akkoord page with all that wait.
fn notification_route(fresh: &[approvals::Proposal]) -> String {
    match fresh {
        [one] => format!("{APPROVALS_ROUTE}?open={}", one.id),
        _ => APPROVALS_ROUTE.to_owned(),
    }
}

/// Whether one of EB MCP's windows has the focus: then the user sees the proposal in the app already.
fn any_window_focused(app: &AppHandle) -> bool {
    [MAIN, PANEL].into_iter().any(|label| {
        app.get_webview_window(label)
            .is_some_and(|w| w.is_visible().unwrap_or(false) && w.is_focused().unwrap_or(false))
    })
}

/// A system notification for proposals that came up. When notifications are not allowed or not available,
/// nothing happens: the count in the menu bar and the app itself show what waits.
fn notify_waiting(app: &AppHandle, fresh: &[approvals::Proposal], id: i32) {
    use tauri::plugin::PermissionState;
    use tauri_plugin_notification::NotificationExt;
    let notification = app.notification();
    let allowed = match notification.permission_state() {
        Ok(PermissionState::Granted) => true,
        Ok(PermissionState::Prompt | PermissionState::PromptWithRationale) => matches!(
            notification.request_permission(),
            Ok(PermissionState::Granted)
        ),
        Ok(PermissionState::Denied) | Err(_) => false,
    };
    if !allowed {
        log::info!("no notification for a waiting change: notifications are not allowed");
        return;
    }
    let (title, body) = notification_text(fresh);
    if let Err(e) = notification.builder().id(id).title(title).body(body).show() {
        log::info!("no notification for a waiting change: {e}");
    }
}

/// A debug export of the request log for a bug report: one gzip file in Downloads (or, when that
/// fails, the app's config folder) with the log, the statistics and the last sign-ins. Returns its
/// absolute path. Accounts appear by label only.
#[tauri::command]
async fn log_export(
    app: AppHandle,
    app_state: Shared<'_, AppState>,
    signins: Shared<'_, Signins>,
) -> Result<String, String> {
    let sessions = app_state.sessions();
    let hidden = hidden_account_values(&app_state);
    let accounts: Vec<logstore::ExportAccount> = app_state
        .accounts
        .list()
        .into_iter()
        .map(|account| logstore::ExportAccount {
            signed_in: sessions
                .iter()
                .any(|s| s.account_id == account.id && !s.expired),
            label: account.label,
            administration: account.administration,
            store: account.store,
            rights: account.rights,
        })
        .collect();
    // Oldest first, like the entries.
    let mut traces = signins.traces();
    traces.reverse();
    let dirs = export_dirs(&app)?;
    let state = app_state.inner().clone();
    let written = tauri::async_runtime::spawn_blocking(move || {
        let input = logstore::ExportInput {
            accounts: &accounts,
            traces: &traces,
            hidden: &hidden,
            exported_at: chrono::Local::now(),
        };
        let mut failures = Vec::new();
        for dir in &dirs {
            match logstore::export(dir, &state.log, &input) {
                Ok(path) => return Ok(path),
                Err(e) => {
                    log::warn!("debug export not written: {e}");
                    failures.push(e);
                }
            }
        }
        Err(failures.join("; "))
    })
    .await
    .map_err(|e| format!("De export kon niet worden gemaakt: {e}"))?;
    written
        .map(|path| path.to_string_lossy().into_owned())
        .map_err(|e| format!("De export kon niet worden bewaard: {e}"))
}

/// Shows an export from `log_export` or `approvals_export` in Finder or Explorer. Only those files: any other
/// path is refused.
#[tauri::command]
fn log_export_reveal(app: AppHandle, path: String) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    let path = std::path::PathBuf::from(path);
    if !logstore::is_export(&path) {
        return Err("Dit exportbestand bestaat niet meer.".into());
    }
    app.opener()
        .reveal_item_in_dir(&path)
        .map_err(|e| format!("Het exportbestand kon niet worden getoond: {e}"))
}

#[tauri::command]
fn stats(app_state: Shared<'_, AppState>, since: Option<u64>) -> reqlog::StatsView {
    app_state.log.stats(since)
}

/// The full token, only when the user asks to see or copy it.
#[tauri::command]
fn token_reveal(server: Shared<'_, Server>) -> String {
    server.token()
}

/// A new token; linked clients then need their file written again.
#[tauri::command]
fn token_renew(server: Shared<'_, Server>) -> Result<String, String> {
    let token = secrets::renew_token(server.store.as_ref())?;
    *server.token.write().unwrap() = token.clone();
    Ok(secrets::token_tail(&token).to_owned())
}

/// Next to the app's own executable: inside the .app bundle, or target/<profile> in development.
fn bridge_path() -> std::path::PathBuf {
    let name = if cfg!(windows) {
        "eb-mcp-bridge.exe"
    } else {
        "eb-mcp-bridge"
    };
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(name)))
        .unwrap_or_else(|| name.into())
}

/// The bridge Claude Desktop starts. It finds the token file of the installed app by itself;
/// development builds keep their own file (secrets::token_file) and pass it.
fn bridge(app: &AppHandle) -> connect::Bridge {
    let token_file = cfg!(debug_assertions)
        .then(|| app.path().app_config_dir().ok())
        .flatten()
        .map(|dir| secrets::token_file(&dir));
    connect::Bridge {
        path: bridge_path(),
        token_file,
    }
}

#[tauri::command]
fn clients_status(app: AppHandle, server: Shared<'_, Server>) -> Vec<connect::ClientStatus> {
    let paths = connect::Paths::system();
    let (token, bridge) = (server.token(), bridge(&app));
    [
        connect::Client::Claude,
        connect::Client::Cursor,
        connect::Client::ClaudeCode,
        connect::Client::Codex,
    ]
    .into_iter()
    .map(|c| connect::status(&paths, c, &mcp::url(), &token, &bridge))
    .collect()
}

#[tauri::command]
fn connect_preview(
    app: AppHandle,
    server: Shared<'_, Server>,
    client: connect::Client,
) -> Result<connect::Preview, String> {
    connect::preview(
        &connect::Paths::system(),
        client,
        &mcp::url(),
        &server.token(),
        &bridge(&app),
    )
}

#[tauri::command]
fn connect_link(
    app: AppHandle,
    server: Shared<'_, Server>,
    client: connect::Client,
) -> Result<(), String> {
    let needs_bridge = matches!(client, connect::Client::Claude | connect::Client::Codex);
    if needs_bridge && !bridge_path().is_file() {
        return Err(
            "De brug (eb-mcp-bridge) ontbreekt naast de app. Installeer EB MCP opnieuw.".into(),
        );
    }
    connect::link(
        &connect::Paths::system(),
        client,
        &mcp::url(),
        &server.token(),
        &bridge(&app),
    )
}

#[tauri::command]
fn connect_unlink(client: connect::Client) -> Result<(), String> {
    connect::unlink(&connect::Paths::system(), client)
}

/// Settings to paste into any other MCP client that speaks HTTP. Contains the token: only on request.
#[tauri::command]
fn other_client_settings(server: Shared<'_, Server>) -> String {
    let value = serde_json::json!({ "e-boekhouden": { "url": mcp::url(), "headers": { "Authorization": format!("Bearer {}", server.token()) } } });
    serde_json::to_string_pretty(&value).unwrap_or_default()
}

/// Before restarting into an update: refuse new tool calls, wait (at most 30 s) for the running ones, then sign
/// every session out at e-Boekhouden. `false` puts things back when the user chose to wait.
#[tauri::command]
async fn prepare_update_restart(
    app_state: Shared<'_, AppState>,
    ready: bool,
) -> Result<(), String> {
    if !ready {
        app_state.set_updating(false);
        return Ok(());
    }
    app_state.set_updating(true);
    for _ in 0..60 {
        if app_state.log.running() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // Sessions are only in memory, so forgetting them is immediate.
    app_state.sign_out_all("herstart voor een update");
    // The request log and its statistics carry over into the new version.
    save_log(app_state.inner()).await;
    Ok(())
}

#[tauri::command]
fn running_calls(app_state: Shared<'_, AppState>) -> usize {
    app_state.log.running()
}

/// The page knows whether an update waits for the user (updates.ts); the menu-bar icon shows it.
#[tauri::command]
fn tray_update_waiting(
    waiting: bool,
    state: Shared<'_, tray::UpdateWaiting>,
    app_state: Shared<'_, AppState>,
) {
    state.set(waiting);
    // Any event makes the icon read the state again.
    let _ = app_state.events.send(state::AppEvent::SessionsChanged);
}

#[tauri::command]
fn settings_get(settings: Shared<'_, SettingsStore>) -> Settings {
    settings.get()
}

#[tauri::command]
fn settings_set(
    app: AppHandle,
    settings: Shared<'_, SettingsStore>,
    app_state: Shared<'_, AppState>,
    value: Settings,
) -> Result<(), String> {
    let before = settings.get();
    let (appearance, dock) = (value.appearance, value.show_in_dock);
    let wait = approval_wait(&value);
    settings.set(value)?;
    // Tool calls that start from now on wait this long; a call that waits already keeps its own limit.
    app_state.set_approval_wait(wait);
    // Only what changed: setting the Dock policy deactivates the app and brings the window back
    // (apply_dock), which should not happen when only the idle time changed.
    if appearance != before.appearance {
        apply_appearance(&app, appearance);
    }
    if dock != before.show_in_dock {
        apply_dock(&app, dock);
    }
    Ok(())
}

/// How long a tool call waits for the user's approval under these settings (state.rs, tools.rs).
fn approval_wait(settings: &Settings) -> Option<Duration> {
    settings
        .wait_for_approval
        .then(|| Duration::from_secs(u64::from(settings.wait_minutes) * 60))
}

/// macOS: with the Dock icon EB MCP is a regular app (Dock, Cmd+Tab); without it only the menu-bar
/// icon shows. Either way it keeps running in the background when its window is closed.
fn apply_dock(app: &AppHandle, show: bool) {
    #[cfg(target_os = "macos")]
    {
        let policy = if show {
            tauri::ActivationPolicy::Regular
        } else {
            tauri::ActivationPolicy::Accessory
        };
        let _ = app.set_activation_policy(policy);
        // Changing the policy deactivates the app and sends the window behind the others, which looks like
        // it closed. Once macOS has applied it, the window that was open comes back to the front.
        let handle = app.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let _ = handle.show();
            refocus_main(&handle);
        });
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (app, show);
}

/// Started by the login item: stay in the menu bar instead of opening the window.
const AUTOSTART_ARG: &str = "--autostart";

#[tauri::command]
fn autostart_get(app: AppHandle) -> Result<bool, String> {
    use tauri_plugin_autostart::ManagerExt;
    app.autolaunch().is_enabled().map_err(|e| e.to_string())
}

#[tauri::command]
fn autostart_set(app: AppHandle, enabled: bool) -> Result<bool, String> {
    use tauri_plugin_autostart::ManagerExt;
    let manager = app.autolaunch();
    if enabled {
        manager.enable()
    } else {
        manager.disable()
    }
    .map_err(|e| format!("Openen bij inloggen lukte niet: {e}"))?;
    manager.is_enabled().map_err(|e| e.to_string())
}

/// Sets EB MCP's windows (main and panel) to light, dark or the system's choice; the pages
/// follow through prefers-color-scheme.
fn apply_appearance(app: &AppHandle, appearance: settings::Appearance) {
    let theme = match appearance {
        settings::Appearance::System => None,
        settings::Appearance::Light => Some(tauri::Theme::Light),
        settings::Appearance::Dark => Some(tauri::Theme::Dark),
    };
    for label in [MAIN, PANEL] {
        if let Some(window) = app.get_webview_window(label) {
            let _ = window.set_theme(theme);
        }
    }
}

/// For a sign-in that stopped at a step EB MCP does not know: the user goes on in their own browser.
#[tauri::command]
fn open_eboekhouden(app: AppHandle) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    app.opener()
        .open_url(signin::LOGIN_URL, None::<&str>)
        .map_err(|e| e.to_string())
}

/// The 1Password CLI's install guide, for the picker when `op` is missing.
#[tauri::command]
fn open_op_install(app: AppHandle) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    app.opener()
        .open_url(
            "https://developer.1password.com/docs/cli/get-started/",
            None::<&str>,
        )
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn open_main(app: AppHandle, route: Option<String>) {
    if let Some(panel) = app.get_webview_window(PANEL) {
        let _ = panel.hide();
    }
    if let Some(main) = app.get_webview_window(MAIN) {
        let _ = main.show();
        let _ = main.set_focus();
        if let Some(route) = route {
            let _ = main.eval(format!(
                "window.location.hash = {}",
                serde_json::to_string(&route).unwrap_or_default()
            ));
        }
    }
}

/// Quitting signs every session out at e-Boekhouden first.
#[tauri::command]
async fn quit(app: AppHandle, app_state: Shared<'_, AppState>) -> Result<(), String> {
    quit_now(&app, app_state.inner()).await;
    Ok(())
}

/// Signs every session out and saves the request log, then quits.
async fn quit_now(app: &AppHandle, app_state: &Arc<AppState>) {
    app_state.sign_out_all("EB MCP afgesloten");
    save_log(app_state).await;
    app.exit(0);
}

/// Sent to the main window when Stop EB MCP (Cmd+Q) is chosen while AI calls still run; it asks first.
#[cfg(target_os = "macos")]
const QUIT_REQUESTED: &str = "quit-requested";

/// The macOS menu bar, as every Mac app has it, with the app's own parts in it: the pages under Weergave
/// (Cmd+1 to Cmd+5), the accounts' actions under Archief, the usual Edit menu (copy and paste in fields need
/// it), a Window menu and Help. Every item does what a button in the app does; none is the only way to it.
#[cfg(target_os = "macos")]
fn build_menu(app: &tauri::App) -> tauri::Result<()> {
    use tauri::menu::{AboutMetadata, Menu, MenuItem, PredefinedMenuItem, Submenu};
    let sep = || PredefinedMenuItem::separator(app);
    let item =
        |id: &str, text: &str, keys: Option<&str>| MenuItem::with_id(app, id, text, true, keys);
    let about = AboutMetadata {
        name: Some("EB MCP".into()),
        comments: Some("e-Boekhouden MCP: je boekhouding voor AI-clients.".into()),
        website: Some(WEBSITE.into()),
        ..Default::default()
    };
    let app_menu = Submenu::with_items(
        app,
        "EB MCP",
        true,
        &[
            &PredefinedMenuItem::about(app, Some("Over EB MCP"), Some(about))?,
            &item(MENU_UPDATES, "Zoek naar updates…", None)?,
            &sep()?,
            &item(MENU_SETTINGS, "Instellingen…", Some("CmdOrCtrl+,"))?,
            &sep()?,
            &PredefinedMenuItem::services(app, Some("Voorzieningen"))?,
            &sep()?,
            &PredefinedMenuItem::hide(app, Some("Verberg EB MCP"))?,
            &PredefinedMenuItem::hide_others(app, Some("Verberg andere"))?,
            &PredefinedMenuItem::show_all(app, Some("Toon alles"))?,
            &sep()?,
            &item(MENU_QUIT, "Stop EB MCP", Some("CmdOrCtrl+Q"))?,
        ],
    )?;
    let file_menu = Submenu::with_items(
        app,
        "Archief",
        true,
        &[
            &item(MENU_ADD_ACCOUNT, "Account toevoegen…", Some("CmdOrCtrl+N"))?,
            &sep()?,
            &item(
                MENU_SIGN_IN_ALL,
                "Alles inloggen",
                Some("CmdOrCtrl+Shift+I"),
            )?,
            &item(
                MENU_SIGN_OUT_ALL,
                "Alles uitloggen",
                Some("CmdOrCtrl+Shift+U"),
            )?,
            &sep()?,
            &item(MENU_OPEN_EB, "Open e-Boekhouden", Some("CmdOrCtrl+Shift+O"))?,
            &sep()?,
            &item(MENU_SETTINGS_FILE, "Instellingen…", None)?,
            &item(MENU_UPDATES_FILE, "Zoek naar updates…", None)?,
            &sep()?,
            &PredefinedMenuItem::close_window(app, Some("Sluit venster"))?,
        ],
    )?;
    let edit_menu = Submenu::with_items(
        app,
        "Wijzig",
        true,
        &[
            &PredefinedMenuItem::undo(app, Some("Herstel"))?,
            &PredefinedMenuItem::redo(app, Some("Opnieuw"))?,
            &sep()?,
            &PredefinedMenuItem::cut(app, Some("Knip"))?,
            &PredefinedMenuItem::copy(app, Some("Kopieer"))?,
            &PredefinedMenuItem::paste(app, Some("Plak"))?,
            &PredefinedMenuItem::select_all(app, Some("Selecteer alles"))?,
        ],
    )?;
    let pages: Vec<MenuItem<tauri::Wry>> = MENU_PAGES
        .iter()
        .enumerate()
        .map(|(i, (id, text, _))| item(id, text, Some(&format!("CmdOrCtrl+{}", i + 1))))
        .collect::<tauri::Result<_>>()?;
    let view_menu = Submenu::with_id(app, "view", "Weergave", true)?;
    for page in &pages {
        view_menu.append(page)?;
    }
    view_menu.append_items(&[
        &sep()?,
        &item(
            MENU_SIDEBAR,
            "Zijbalk tonen of verbergen",
            Some("Ctrl+Cmd+S"),
        )?,
        &sep()?,
        &PredefinedMenuItem::fullscreen(app, Some("Schermvullende weergave"))?,
    ])?;
    let window_menu = Submenu::with_items(
        app,
        "Venster",
        true,
        &[
            &PredefinedMenuItem::minimize(app, Some("Minimaliseer"))?,
            &PredefinedMenuItem::maximize(app, Some("Zoom"))?,
            &sep()?,
            &item(MENU_MAIN_WINDOW, "EB MCP", Some("CmdOrCtrl+0"))?,
            &sep()?,
            &PredefinedMenuItem::bring_all_to_front(app, Some("Alles op voorgrond"))?,
        ],
    )?;
    let help_menu = Submenu::with_items(
        app,
        "Help",
        true,
        &[
            &item(MENU_HELP_SITE, "Website van EB MCP", None)?,
            &item(MENU_HELP_SOURCE, "EB MCP op GitHub", None)?,
            &sep()?,
            &item(MENU_HELP_CONNECT, "Een AI-client koppelen…", None)?,
            &item(MENU_HELP_DIAGNOSE, "Diagnose van het inloggen…", None)?,
            &sep()?,
            &item(MENU_HELP_ISSUE, "Meld een probleem…", None)?,
        ],
    )?;
    // macOS adds its own items to these two: the open windows under Venster, the search field under Help.
    window_menu.set_as_windows_menu_for_nsapp()?;
    help_menu.set_as_help_menu_for_nsapp()?;
    app.set_menu(Menu::with_items(
        app,
        &[
            &app_menu,
            &file_menu,
            &edit_menu,
            &view_menu,
            &window_menu,
            &help_menu,
        ],
    )?)?;
    app.on_menu_event(|app, event| {
        let id = event.id().as_ref();
        let open_url = |url: &str| {
            use tauri_plugin_opener::OpenerExt;
            let _ = app.opener().open_url(url, None::<&str>);
        };
        match menu_action(id) {
            MenuAction::Page(route) => open_main(app.clone(), Some(route.into())),
            MenuAction::MainWindow => open_main(app.clone(), None),
            MenuAction::Updates => updates::check_for_updates_natively(app.clone()),
            MenuAction::SignInAll => {
                // On the Accounts page, where each sign-in shows how it goes.
                open_main(app.clone(), Some("/accounts".into()));
                let state = app.state::<Arc<AppState>>();
                for id in state.signed_out_accounts() {
                    start_sign_in(app, id);
                }
            }
            MenuAction::SignOutAll => {
                app.state::<Arc<AppState>>()
                    .sign_out_all("Alles uitloggen gekozen (menu)");
            }
            MenuAction::ToggleSidebar => {
                open_main(app.clone(), None);
                let _ = app.emit_to(MAIN, MENU_EVENT, MENU_SIDEBAR);
            }
            MenuAction::Url(url) => open_url(url),
            MenuAction::Quit => {
                let state = app.state::<Arc<AppState>>();
                // Calls that still run would fail, and changes that wait for approval would lapse: ask first.
                if state.log.running() > 0 || state.approvals.count() > 0 {
                    open_main(app.clone(), None);
                    let _ = app.emit_to(MAIN, QUIT_REQUESTED, state.log.running());
                } else {
                    let (app, state) = (app.clone(), Arc::clone(&state));
                    tauri::async_runtime::spawn(async move { quit_now(&app, &state).await });
                }
            }
            MenuAction::None => {}
        }
    });
    Ok(())
}

/// What a menu item does. Apart from the menu itself so it can be checked without a running app.
#[cfg(target_os = "macos")]
#[derive(Debug, PartialEq, Eq)]
enum MenuAction {
    /// Shows the main window on this route.
    Page(&'static str),
    MainWindow,
    Updates,
    SignInAll,
    SignOutAll,
    ToggleSidebar,
    /// Opens this address in the browser.
    Url(&'static str),
    Quit,
    None,
}

#[cfg(target_os = "macos")]
fn menu_action(id: &str) -> MenuAction {
    if let Some((_, _, route)) = MENU_PAGES.iter().find(|(page, _, _)| *page == id) {
        return MenuAction::Page(route);
    }
    match id {
        MENU_SETTINGS | MENU_SETTINGS_FILE | MENU_HELP_DIAGNOSE => {
            MenuAction::Page("/instellingen")
        }
        // The page opens its Account toevoegen sheet for this query (AccountsView).
        MENU_ADD_ACCOUNT => MenuAction::Page("/accounts?nieuw=1"),
        MENU_HELP_CONNECT => MenuAction::Page("/koppelen"),
        MENU_MAIN_WINDOW => MenuAction::MainWindow,
        MENU_UPDATES | MENU_UPDATES_FILE => MenuAction::Updates,
        MENU_SIGN_IN_ALL => MenuAction::SignInAll,
        MENU_SIGN_OUT_ALL => MenuAction::SignOutAll,
        MENU_SIDEBAR => MenuAction::ToggleSidebar,
        MENU_OPEN_EB => MenuAction::Url(signin::LOGIN_URL),
        MENU_HELP_SITE => MenuAction::Url(WEBSITE),
        MENU_HELP_SOURCE => MenuAction::Url(SOURCE),
        MENU_HELP_ISSUE => MenuAction::Url(ISSUES),
        MENU_QUIT => MenuAction::Quit,
        _ => MenuAction::None,
    }
}

/// The pages under Weergave, in the sidebar's order: menu id, name and route. Cmd+1 is the first.
#[cfg(target_os = "macos")]
const MENU_PAGES: [(&str, &str, &str); 5] = [
    ("page-dashboard", "Dashboard", "/dashboard"),
    ("page-accounts", "Accounts", "/accounts"),
    ("page-akkoord", "Akkoord", "/akkoord"),
    ("page-verzoeken", "Verzoeken", "/verzoeken"),
    ("page-koppelen", "Koppelen", "/koppelen"),
];
#[cfg(target_os = "macos")]
const WEBSITE: &str = "https://sherin.dev/eb-mcp/";
#[cfg(target_os = "macos")]
const SOURCE: &str = "https://github.com/SherinBloemendaal/eboekhouden-mcp";
#[cfg(target_os = "macos")]
const ISSUES: &str = "https://github.com/SherinBloemendaal/eboekhouden-mcp/issues/new";
/// Sent to the main window for a menu item the page itself has to carry out; the payload is the item's id.
#[cfg(target_os = "macos")]
const MENU_EVENT: &str = "menu";
#[cfg(target_os = "macos")]
const MENU_SETTINGS: &str = "settings";
#[cfg(target_os = "macos")]
const MENU_SETTINGS_FILE: &str = "settings-file";
#[cfg(target_os = "macos")]
const MENU_UPDATES: &str = "check-updates";
#[cfg(target_os = "macos")]
const MENU_UPDATES_FILE: &str = "check-updates-file";
#[cfg(target_os = "macos")]
const MENU_QUIT: &str = "quit";
#[cfg(target_os = "macos")]
const MENU_ADD_ACCOUNT: &str = "add-account";
#[cfg(target_os = "macos")]
const MENU_SIGN_IN_ALL: &str = "sign-in-all";
#[cfg(target_os = "macos")]
const MENU_SIGN_OUT_ALL: &str = "sign-out-all";
#[cfg(target_os = "macos")]
const MENU_OPEN_EB: &str = "open-eboekhouden";
#[cfg(target_os = "macos")]
const MENU_SIDEBAR: &str = "toggle-sidebar";
#[cfg(target_os = "macos")]
const MENU_MAIN_WINDOW: &str = "main-window";
#[cfg(target_os = "macos")]
const MENU_HELP_SITE: &str = "help-site";
#[cfg(target_os = "macos")]
const MENU_HELP_SOURCE: &str = "help-source";
#[cfg(target_os = "macos")]
const MENU_HELP_CONNECT: &str = "help-connect";
#[cfg(target_os = "macos")]
const MENU_HELP_DIAGNOSE: &str = "help-diagnose";
#[cfg(target_os = "macos")]
const MENU_HELP_ISSUE: &str = "help-issue";

/// The panel takes the height of its content (PanelView measures it), between limits that keep it
/// on screen. On Windows it opens above the tray, so the bottom edge stays where it is.
#[tauri::command]
fn panel_fit(app: AppHandle, height: f64) {
    let Some(panel) = app.get_webview_window(PANEL) else {
        return;
    };
    let height = height.clamp(PANEL_MIN_HEIGHT, PANEL_MAX_HEIGHT);
    let scale = panel.scale_factor().unwrap_or(1.0);
    let before = panel.outer_size().ok();
    if before.is_some_and(|s| (s.height as f64 - height * scale).abs() < 1.0) {
        return;
    }
    let _ = panel.set_size(tauri::LogicalSize::new(PANEL_WIDTH, height));
    if cfg!(target_os = "windows")
        && let (Some(before), Ok(pos), Ok(after)) =
            (before, panel.outer_position(), panel.outer_size())
    {
        let shift = before.height as i32 - after.height as i32;
        let _ = panel.set_position(PhysicalPosition::new(pos.x, pos.y + shift));
    }
}

const PANEL_WIDTH: f64 = 336.0;
const PANEL_MIN_HEIGHT: f64 = 160.0;
const PANEL_MAX_HEIGHT: f64 = 640.0;
/// Room kept between the panel and the edges of the screen's work area, in logical pixels.
const PANEL_SCREEN_MARGIN: f64 = 8.0;

/// When the panel last hid because it lost the focus. A click on the tray icon takes the focus
/// from the open panel before the click's mouse-up arrives, so that click would open it again.
#[derive(Default)]
struct PanelHidden(Mutex<Option<Instant>>);

/// A tray click this soon after the panel hid on focus loss is the click that hid it.
const PANEL_REOPEN_GUARD: Duration = Duration::from_millis(250);

/// Keeps a span (`start`, `len`) inside an area (`area_start`, `area_len`) with `margin` to spare
/// on both sides. An area too small for it gets the span at its start.
fn clamp_span(start: f64, len: f64, area_start: f64, area_len: f64, margin: f64) -> f64 {
    let (min, max) = (area_start + margin, area_start + area_len - margin - len);
    if max < min {
        min
    } else {
        start.clamp(min, max)
    }
}

/// The work area (without menu bar, Dock or taskbar) of the screen holding a point, in physical
/// pixels: (x, y, width, height).
fn work_area_at(app: &AppHandle, x: f64, y: f64) -> Option<(f64, f64, f64, f64)> {
    let monitor = app.monitor_from_point(x, y).ok().flatten().or_else(|| {
        app.available_monitors().ok()?.into_iter().find(|m| {
            let (pos, size) = (m.position(), m.size());
            x >= f64::from(pos.x)
                && x < f64::from(pos.x) + f64::from(size.width)
                && y >= f64::from(pos.y)
                && y < f64::from(pos.y) + f64::from(size.height)
        })
    })?;
    let area = monitor.work_area();
    Some((
        f64::from(area.position.x),
        f64::from(area.position.y),
        f64::from(area.size.width),
        f64::from(area.size.height),
    ))
}

fn toggle_panel(app: &AppHandle, rect: tauri::Rect) {
    let Some(panel) = app.get_webview_window(PANEL) else {
        return;
    };
    if panel.is_visible().unwrap_or(false) {
        let _ = panel.hide();
        return;
    }
    if let Some(hidden) = app.try_state::<PanelHidden>()
        && hidden
            .0
            .lock()
            .unwrap()
            .take()
            .is_some_and(|at| at.elapsed() < PANEL_REOPEN_GUARD)
    {
        return;
    }
    let scale = panel.scale_factor().unwrap_or(1.0);
    let (pos, size) = (
        rect.position.to_physical::<f64>(scale),
        rect.size.to_physical::<f64>(scale),
    );
    let width = panel
        .outer_size()
        .map(|s| s.width as f64)
        .unwrap_or(336.0 * scale);
    let height = panel
        .outer_size()
        .map(|s| s.height as f64)
        .unwrap_or(540.0 * scale);
    // Centred under the icon on macOS; on Windows the tray sits at the bottom, so open above it.
    let mut x = pos.x + size.width / 2.0 - width / 2.0;
    let mut y = if cfg!(target_os = "windows") {
        pos.y - height - 8.0 * scale
    } else {
        pos.y + size.height + 6.0 * scale
    };
    // An icon near the edge of the screen would put part of the panel off it. On macOS the panel
    // hangs from the menu bar, so only its x moves; the Windows tray can sit on any edge.
    if let Some((area_x, area_y, area_width, area_height)) =
        work_area_at(app, pos.x + size.width / 2.0, pos.y + size.height / 2.0)
    {
        let margin = PANEL_SCREEN_MARGIN * scale;
        x = clamp_span(x, width, area_x, area_width, margin);
        if cfg!(target_os = "windows") {
            y = clamp_span(y, height, area_y, area_height, margin);
        }
    }
    let _ = panel.set_position(PhysicalPosition::new(x.round() as i32, y.round() as i32));
    let _ = panel.show();
    let _ = panel.set_focus();
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        // First, so a second start hands over before anything else sets up: it shows the running
        // app's window and quits.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            open_main(app.clone(), None);
        }))
        .plugin(tauri_plugin_notification::init())
        .plugin(
            tauri_plugin_log::Builder::new()
                .level(log::LevelFilter::Info)
                .build(),
        )
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec![AUTOSTART_ARG]),
        ))
        .manage(updates::UpdateListener::default())
        .manage(PanelHidden::default())
        // A new page in the main window does not listen for Sparkle's relaunch question until it says so (updates.rs).
        .on_page_load(|webview, payload| {
            if webview.label() == MAIN && payload.event() == tauri::webview::PageLoadEvent::Started
            {
                webview.state::<updates::UpdateListener>().page_loading();
                // The page that loads reports its own glass shapes; the old page's go.
                if let Some(main) = webview.app_handle().get_webview_window(MAIN) {
                    glass::page_loading(&main);
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            server_info,
            panel_fit,
            autostart_get,
            autostart_set,
            accounts_list,
            account_add,
            account_update,
            account_remove,
            signin_start,
            signin_cancel,
            signin_code,
            sign_out,
            sign_out_all,
            settings_get,
            settings_set,
            open_eboekhouden,
            op_items,
            signin_traces,
            signin_all,
            approvals_list,
            approval_decide,
            approval_return,
            approval_statement,
            approval_statement_edit,
            approvals_decide_all,
            approvals_history,
            approval_get,
            approval_file,
            approval_file_open,
            approvals_export,
            open_log_dir,
            open_op_install,
            log_list,
            log_get,
            log_clear,
            log_export,
            log_export_reveal,
            stats,
            token_reveal,
            token_renew,
            clients_status,
            connect_preview,
            connect_link,
            connect_unlink,
            other_client_settings,
            prepare_update_restart,
            running_calls,
            tray_update_waiting,
            startup_notice,
            updates::update_channel,
            updates::check_for_updates_natively,
            updates::update_listening,
            updates::update_relaunch,
            open_main,
            glass::set_glass,
            quit
        ])
        .setup(|app| {
            // macOS updates through Sparkle; Windows through Tauri's updater, only in builds that carry its
            // configuration (release builds, scripts/release-config.mjs).
            #[cfg(target_os = "macos")]
            updates::setup(app);
            #[cfg(not(target_os = "macos"))]
            if app.config().plugins.0.contains_key("updater") {
                app.handle()
                    .plugin(tauri_plugin_updater::Builder::new().build())?;
            }

            let dir = app.path().app_config_dir()?;
            let (accounts, notice) =
                AccountStore::open_or_recover(&dir).map_err(std::io::Error::other)?;
            app.manage(StartupNotice(notice));
            let settings = Arc::new(SettingsStore::open(&dir));
            apply_appearance(app.handle(), settings.get().appearance);
            apply_dock(app.handle(), settings.get().show_in_dock);
            #[cfg(target_os = "macos")]
            build_menu(app)?;
            // macOS 26: real Liquid Glass behind the sidebar card (glass.rs), set up before the window first shows.
            glass::setup(app);
            // The main window starts hidden (tauri.conf.json), so a start by the login item stays
            // in the menu bar without a window flashing up; any other start shows it.
            if !std::env::args().any(|a| a == AUTOSTART_ARG)
                && let Some(main) = app.get_webview_window(MAIN)
            {
                let _ = main.show();
                let _ = main.set_focus();
            }
            let app_state = Arc::new(AppState::new(
                accounts,
                EbClient::production(),
                Arc::new(SessionJar::default()),
            ));
            // The request log and its statistics of earlier runs, and the approval history, before the
            // server takes its first call. What still waited for an answer when EB MCP stopped lapses.
            app_state.log.open(logstore::log_file(&dir));
            app_state.approvals.open(approvals::history_file(&dir));
            app_state.set_approval_wait(approval_wait(&settings.get()));
            // Calls logged by 0.4.0 carry no wait yet: their proposals' records know when it began and ended.
            for detail in app_state.approvals.since(0) {
                let record = &detail.record;
                if record.decision != Some(approvals::Decision::Auto) {
                    app_state.log.backfill_wait(
                        record.proposal.id,
                        &record.proposal.tool,
                        record.proposal.asked_at,
                        record.decided_at,
                    );
                }
            }
            app.manage(app_state.clone());
            app.manage(settings.clone());
            app.manage(app_state.signins.clone());
            // The `inloggen` tool starts a sign-in exactly as the windows do.
            let handle = app.handle().clone();
            app_state.on_sign_in(move |id| start_sign_in(&handle, id));

            // The request log is saved when it changed, at most every LOG_SAVE_INTERVAL, and at quit.
            let saving = app_state.clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    tokio::time::sleep(LOG_SAVE_INTERVAL).await;
                    save_log(&saving).await;
                }
            });

            // A click on a notification of a waiting change opens the main window at Akkoord, on the proposal
            // when that notification was about one. An older notification still leads to its own proposal.
            let clicked = Arc::new(std::sync::Mutex::new(NotificationRoutes::default()));
            {
                use tauri_plugin_notification::NotificationExt;
                let (handle, clicked) = (app.handle().clone(), clicked.clone());
                let _ = app.notification().on_action(move |performed| {
                    let route = clicked
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .route(performed.notification().map(|n| n.id()));
                    open_main(handle.clone(), Some(route));
                });
            }

            // Proposals that came up while no EB MCP window had the focus get a notification; those close
            // together share one.
            let (arrived, mut arrivals) = tokio::sync::mpsc::unbounded_channel::<()>();
            let (handle, notifying, choices) =
                (app.handle().clone(), app_state.clone(), settings.clone());
            tauri::async_runtime::spawn(async move {
                let mut seen = Arrivals {
                    seen: notifying.approvals.last_id(),
                };
                while arrivals.recv().await.is_some() {
                    tokio::time::sleep(NOTIFY_GATHER).await;
                    while arrivals.try_recv().is_ok() {}
                    let fresh =
                        seen.fresh(&notifying.approvals.list(), notifying.approvals.last_id());
                    // Off in Instellingen: what came up is still marked as seen, so turning it on again
                    // does not announce old proposals.
                    if !fresh.is_empty()
                        && choices.get().notify_approvals
                        && !any_window_focused(&handle)
                    {
                        let id = clicked
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .add(notification_route(&fresh));
                        notify_waiting(&handle, &fresh, id);
                    }
                }
            });

            // Forward state changes to every window. A change of the queue or the history also updates the
            // count in the menu bar, may lead to a notification and is saved. The app never takes the focus
            // for it: the user answers when it suits them, also when an AI client waits in its call.
            let mut events = app_state.events.subscribe();
            let handle = app.handle().clone();
            let watching = app_state.clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    let event = match events.recv().await {
                        Ok(event) => event,
                        // Events were dropped while this loop was busy: one of them may have been about
                        // the queue, so the count and the windows catch up as if it was.
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            state::AppEvent::ApprovalsChanged
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    };
                    if matches!(event, state::AppEvent::ApprovalsChanged) {
                        let _ = arrived.send(());
                        let saving = watching.clone();
                        tauri::async_runtime::spawn(async move { save_approvals(&saving).await });
                    }
                    to_our_windows(&handle, "state", event);
                }
            });

            // Every minute: idle sign-out, or with Blijf ingelogd the check that keeps the sessions alive.
            let idle_state = app_state.clone();
            tauri::async_runtime::spawn(async move {
                let mut kept_alive: Option<std::time::Instant> = None;
                loop {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    let now = settings.get();
                    if now.keep_signed_in {
                        // Right after it is turned on, then every KEEP_ALIVE_EVERY.
                        if kept_alive.is_none_or(|at| at.elapsed() >= KEEP_ALIVE_EVERY) {
                            kept_alive = Some(std::time::Instant::now());
                            idle_state.keep_alive_all().await;
                        }
                    } else {
                        kept_alive = None;
                        idle_state
                            .sign_out_idle(Duration::from_secs(u64::from(now.idle_minutes) * 60));
                    }
                }
            });

            // The MCP token lives in a file only the user can read (secrets::token_store), where
            // the bridge reads it too without a Keychain prompt. Release builds move the token of an
            // older version out of the Keychain once, so clients linked with it keep working.
            let token_store = secrets::token_store(&dir);
            #[cfg(not(debug_assertions))]
            secrets::migrate_token(token_store.as_ref(), &secrets::SystemStore);
            let server = match secrets::load_or_create_token(token_store.as_ref()) {
                Ok(token) => {
                    let token = Arc::new(RwLock::new(token));
                    let server = Arc::new(Server {
                        token: token.clone(),
                        store: token_store,
                        error: Mutex::new(None),
                    });
                    let (serve_state, report, events) =
                        (app_state.clone(), server.clone(), app_state.events.clone());
                    tauri::async_runtime::spawn(async move {
                        if let Err(e) = mcp::serve(serve_state, token).await {
                            log::error!("MCP server stopped: {e}");
                            *report.error.lock().unwrap() =
                                Some(format!("Poort {} is niet vrij: {e}", mcp::PORT));
                            // The windows read server_info again on a state event; without one they
                            // keep showing the server as running.
                            let _ = events.send(state::AppEvent::SessionsChanged);
                        }
                    });
                    server
                }
                Err(e) => Arc::new(Server {
                    token: Arc::new(RwLock::new(String::new())),
                    store: token_store,
                    error: Mutex::new(Some(format!(
                        "Het MCP-token in {} kon niet worden gelezen of bewaard: {e}",
                        secrets::token_file(&dir).display()
                    ))),
                }),
            };
            let tray_server = server.clone();
            app.manage(server);

            // macOS: a template image the menu bar colours itself, one per state of the app (tray.rs).
            TrayIconBuilder::with_id(tray::TRAY_ID)
                .icon(tray::first_icon()?)
                .icon_as_template(cfg!(target_os = "macos"))
                .tooltip("EB MCP")
                .show_menu_on_left_click(false)
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        rect,
                        ..
                    } = event
                    {
                        toggle_panel(tray.app_handle(), rect);
                    }
                })
                .build(app)?;

            // The icon follows the state of the app from here on: who is signed in, a call that runs, what needs
            // the user.
            let update_waiting = Arc::new(tray::UpdateWaiting::default());
            app.manage(update_waiting.clone());
            let tray_state = app_state.clone();
            tray::watch(app.handle().clone(), app_state.clone(), move || {
                let sessions = tray_state.sessions();
                tray::Facts {
                    server_stopped: tray_server.error.lock().unwrap().is_some(),
                    session_expired: sessions.iter().any(|s| s.expired),
                    signing_in: tray_state.signins.any_running(),
                    running_calls: tray_state.log.running(),
                    update_waiting: update_waiting.get(),
                    signed_in: sessions.iter().filter(|s| !s.expired).count(),
                }
            });

            // The panel closes when it loses the focus, like a menu. Not during a sign-in: Touch ID
            // and 1Password's prompt take the focus, and the panel shows how the sign-in goes.
            if let Some(panel) = app.get_webview_window(PANEL) {
                let handle = app.handle().clone();
                panel.on_window_event(move |event| {
                    if let WindowEvent::Focused(false) = event {
                        hide_left_panel(&handle);
                    }
                });
            }
            // macOS does not always hand the focus to an app that is not in front (activation is a request since
            // macOS 14), and a panel that never had the focus never loses it. So a click anywhere outside EB MCP
            // closes the panel too, whether it had the focus or not.
            #[cfg(target_os = "macos")]
            {
                let handle = app.handle().clone();
                outside_clicks::watch(move || hide_left_panel(&handle));
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the main window keeps the app (and the server) running in the menu bar.
            if window.label() == MAIN
                && let WindowEvent::CloseRequested { api, .. } = event
            {
                api.prevent_close();
                let _ = window.hide();
            }
            // A click in the main window leaves the panel too, also when the panel never had the focus to lose.
            if window.label() == MAIN
                && let WindowEvent::Focused(true) = event
            {
                hide_left_panel(window.app_handle());
            }
            if let WindowEvent::ThemeChanged(_) = event {
                glass::theme_changed(window.app_handle(), window.label());
            }
            // Gone for good (the app quits): its glass views are forgotten without touching the window.
            if let WindowEvent::Destroyed = event {
                glass::window_destroyed(window.app_handle(), window.label());
            }
        })
        .build(tauri::generate_context!())
        .expect("EB MCP kon niet starten")
        .run(|app, event| match event {
            // Any other way out (an updater's relaunch, the system ending the app): the request log
            // is saved once more when it changed since the last save.
            tauri::RunEvent::Exit => {
                if let Some(state) = app.try_state::<Arc<AppState>>() {
                    if let Err(e) = state.log.save() {
                        log::warn!("request log not saved at exit: {e}");
                    }
                    if let Err(e) = state.approvals.save() {
                        log::warn!("approval history not saved at exit: {e}");
                    }
                }
            }
            // A click on the Dock icon (when it shows) opens the window again.
            #[cfg(target_os = "macos")]
            tauri::RunEvent::Reopen {
                has_visible_windows: false,
                ..
            } => open_main(app.clone(), None),
            _ => {}
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proposal(id: u64, title: &str) -> approvals::Proposal {
        approvals::Proposal {
            id,
            account_id: Uuid::nil(),
            account: "Studio Noord".into(),
            client: "Claude".into(),
            tool: "mutatie_toevoegen".into(),
            title: title.into(),
            lines: Vec::new(),
            danger: false,
            asked_at: 1,
            file: None,
            statement: None,
        }
    }

    #[test]
    fn a_remark_that_goes_back_is_tidied_and_has_to_say_something() {
        assert_eq!(
            returned_remark("  De bakker   is privé \n\n  doe die apart ").unwrap(),
            "De bakker is privé\ndoe die apart"
        );
        assert!(
            returned_remark(" \n ")
                .unwrap_err()
                .contains("zonder opmerking")
        );
        assert!(
            returned_remark(&"a".repeat(2001))
                .unwrap_err()
                .contains("2000")
        );
        let plain = returned_message("Fout bedrag", None);
        assert!(
            plain.contains("\"Fout bedrag\"") && plain.contains("er is niets gewijzigd"),
            "{plain}"
        );
        assert!(!plain.contains("afschrift_inlezen"));
        let mut read =
            statement::Statement::new("k.csv", b"Datum;Omschrijving;Bedrag\n01-02-2026;A;-1,50")
                .unwrap();
        read.ledgers = vec![statement::Ledger {
            id: 1,
            code: "1820".into(),
            name: "Credit card".into(),
        }];
        let with = returned_message("Fout bedrag", Some(&read));
        assert!(
            with.contains("afschrift_inlezen") && with.contains("\"rekening\":\"1820\""),
            "{with}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn every_menu_item_leads_somewhere_and_the_pages_follow_the_sidebar() {
        // The pages in the sidebar's order, each on its own route.
        let routes: Vec<&str> = MENU_PAGES.iter().map(|(_, _, route)| *route).collect();
        assert_eq!(
            routes,
            [
                "/dashboard",
                "/accounts",
                "/akkoord",
                "/verzoeken",
                "/koppelen"
            ]
        );
        for (id, _, route) in MENU_PAGES {
            assert_eq!(menu_action(id), MenuAction::Page(route));
        }
        // Every item of our own has an action, and no two share an id.
        let ours = [
            MENU_SETTINGS,
            MENU_SETTINGS_FILE,
            MENU_UPDATES,
            MENU_UPDATES_FILE,
            MENU_QUIT,
            MENU_ADD_ACCOUNT,
            MENU_SIGN_IN_ALL,
            MENU_SIGN_OUT_ALL,
            MENU_OPEN_EB,
            MENU_SIDEBAR,
            MENU_MAIN_WINDOW,
            MENU_HELP_SITE,
            MENU_HELP_SOURCE,
            MENU_HELP_CONNECT,
            MENU_HELP_DIAGNOSE,
            MENU_HELP_ISSUE,
        ];
        let mut ids: Vec<&str> = ours
            .iter()
            .copied()
            .chain(MENU_PAGES.iter().map(|(id, _, _)| *id))
            .collect();
        for id in &ids {
            assert_ne!(menu_action(id), MenuAction::None, "{id}");
        }
        let count = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), count);
        // What matters most: the right thing behind the items that act.
        assert_eq!(menu_action(MENU_SIGN_IN_ALL), MenuAction::SignInAll);
        assert_eq!(menu_action(MENU_SIGN_OUT_ALL), MenuAction::SignOutAll);
        assert_eq!(menu_action(MENU_QUIT), MenuAction::Quit);
        assert_eq!(
            menu_action(MENU_ADD_ACCOUNT),
            MenuAction::Page("/accounts?nieuw=1")
        );
        assert_eq!(
            menu_action(MENU_OPEN_EB),
            MenuAction::Url(signin::LOGIN_URL)
        );
        // Only our own site, the project and e-Boekhouden's sign-in page are ever opened.
        for id in ours {
            if let MenuAction::Url(url) = menu_action(id) {
                assert!(
                    url.starts_with("https://sherin.dev/")
                        || url.starts_with("https://github.com/SherinBloemendaal/eboekhouden-mcp")
                        || url == signin::LOGIN_URL,
                    "{url}"
                );
            }
        }
        // An id the menu does not know (a predefined item) does nothing here.
        assert_eq!(menu_action("copy"), MenuAction::None);
    }

    #[test]
    fn the_window_does_not_come_forward_over_an_app_the_user_went_to() {
        assert!(stays_behind(Some("com.apple.Safari")));
        assert!(stays_behind(Some("com.anthropic.claudefordesktop")));
        for ours in [
            "dev.sherin.ebmcp",
            "com.1password.1password",
            "com.apple.SecurityAgent",
            "com.apple.LocalAuthentication.UIAgent",
        ] {
            assert!(!stays_behind(Some(ours)), "{ours}");
        }
        assert!(!stays_behind(None));
    }

    #[test]
    fn proposals_that_come_up_together_share_one_notification() {
        let mut seen = Arrivals { seen: 4 };
        // 3 was there before EB MCP started looking; 5 was answered before the look.
        let waiting = [
            proposal(3, "Oud"),
            proposal(6, "Eerste"),
            proposal(7, "Tweede"),
        ];
        let fresh = seen.fresh(&waiting, 7);
        assert_eq!(fresh.iter().map(|p| p.id).collect::<Vec<_>>(), vec![6, 7]);
        assert_eq!(
            notification_text(&fresh),
            (
                "EB MCP: 2 wijzigingen wachten op je akkoord".to_owned(),
                "Eerste (Studio Noord)\nTweede (Studio Noord)".to_owned()
            )
        );
        assert!(seen.fresh(&waiting, 7).is_empty(), "announced once");
        let one = seen.fresh(&[proposal(6, "Eerste"), proposal(8, "Derde")], 8);
        assert_eq!(
            notification_text(&one),
            (
                "EB MCP: 1 wijziging wacht op je akkoord".to_owned(),
                "Derde (Studio Noord)".to_owned()
            )
        );
        let many: Vec<_> = (10..15).map(|n| proposal(n, &format!("Nr {n}"))).collect();
        assert_eq!(
            notification_text(&many).1,
            "Nr 10 (Studio Noord)\nNr 11 (Studio Noord)\nNr 12 (Studio Noord)\nen nog 2"
        );
        // A click opens the one proposal, or the page with all of them.
        assert_eq!(notification_route(&one), "/akkoord?open=8");
        assert_eq!(notification_route(&many), "/akkoord");
        // Each notification keeps its own route: a click on an older one opens its own proposal.
        let mut routes = NotificationRoutes::default();
        let first = routes.add("/akkoord?open=8".into());
        let second = routes.add("/akkoord?open=9".into());
        assert_ne!(first, second);
        assert_eq!(routes.route(Some(first)), "/akkoord?open=8");
        assert_eq!(routes.route(Some(second)), "/akkoord?open=9");
        // A click without its notification, or on one long gone, opens the page with all that wait.
        assert_eq!(routes.route(None), "/akkoord");
        assert_eq!(routes.route(Some(999)), "/akkoord");
        for n in 0..NotificationRoutes::KEPT {
            routes.add(format!("/akkoord?open={}", 100 + n));
        }
        assert_eq!(routes.route(Some(first)), "/akkoord");
        assert_eq!(routes.routes.len(), NotificationRoutes::KEPT);
    }

    #[test]
    fn the_panel_stays_on_the_screen() {
        // A 2560 px wide work area starting at 0, 672 px panel, 16 px margin.
        let clamp = |x| clamp_span(x, 672.0, 0.0, 2560.0, 16.0);
        assert_eq!(clamp(1000.0), 1000.0, "room enough: unchanged");
        assert_eq!(clamp(2300.0), 2560.0 - 16.0 - 672.0, "near the right edge");
        assert_eq!(clamp(-40.0), 16.0, "near the left edge");
        // A second screen to the left of the main one has a negative origin.
        assert_eq!(clamp_span(-100.0, 672.0, -1920.0, 1920.0, 16.0), -688.0);
        // An area narrower than the panel keeps its start.
        assert_eq!(clamp_span(50.0, 672.0, 0.0, 600.0, 16.0), 16.0);
    }
}

//! What the menu-bar icon shows: one picture per state of EB MCP, so a glance tells whether anyone is signed in, an
//! AI client is at work or something needs the user.
//!
//! On macOS the pictures are template images (`icons/tray*.svg`, rendered by `scripts/build-icons.sh`): one colour,
//! which the menu bar tints itself, so the states differ in shape and never in colour. Windows has no template
//! images and keeps the coloured app icon; there, as everywhere, the tooltip names the state.
//!
//! `watch` follows the app's events and draws the icon again whenever the state changed. How many changes wait for
//! approval stands next to the icon as before (`badge`) and goes with every state.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tauri::AppHandle;

use crate::state::AppState;

pub const TRAY_ID: &str = "eb-mcp";

/// How long one frame of the three dots stands while an AI client is at work.
const FRAME: Duration = Duration::from_millis(400);
/// The dots stay at least this long, so a call that takes a moment does not make the icon flicker.
const BUSY_AT_LEAST: Duration = Duration::from_secs(1);
/// With nothing moving, the state is still read again this often: a sign-in that starts or ends sends no event of
/// the kind `watch` listens to.
const QUIET_CHECK: Duration = Duration::from_secs(2);

/// What the app knows that the icon can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Facts {
    /// The MCP server does not run (its port is taken, or its token could not be read).
    pub server_stopped: bool,
    /// A session that e-Boekhouden no longer knows.
    pub session_expired: bool,
    /// A sign-in runs.
    pub signing_in: bool,
    /// MCP calls that run right now.
    pub running_calls: usize,
    /// An update waits for the user (macOS: downloaded, waiting for the restart).
    pub update_waiting: bool,
    /// Accounts with a session that stands.
    pub signed_in: usize,
}

/// The state the icon shows. When several hold, the first in this order wins: what stops everything first, then what
/// needs the user, then what is going on, then how things stand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Stopped,
    Attention,
    SigningIn,
    Busy,
    Update,
    SignedIn,
    SignedOut,
}

impl State {
    pub fn of(facts: &Facts) -> Self {
        if facts.server_stopped {
            Self::Stopped
        } else if facts.session_expired {
            Self::Attention
        } else if facts.signing_in {
            Self::SigningIn
        } else if facts.running_calls > 0 {
            Self::Busy
        } else if facts.update_waiting {
            Self::Update
        } else if facts.signed_in > 0 {
            Self::SignedIn
        } else {
            Self::SignedOut
        }
    }

    /// What the tooltip says about this state.
    pub fn dutch(self, facts: &Facts) -> String {
        match self {
            Self::Stopped => "de MCP-server draait niet".to_owned(),
            Self::Attention => "een sessie is verlopen".to_owned(),
            Self::SigningIn => "bezig met inloggen".to_owned(),
            Self::Busy => "een AI-client is bezig".to_owned(),
            Self::Update => "er staat een update klaar".to_owned(),
            Self::SignedIn if facts.signed_in == 1 => "1 account ingelogd".to_owned(),
            Self::SignedIn => format!("{} accounts ingelogd", facts.signed_in),
            Self::SignedOut => "niet ingelogd".to_owned(),
        }
    }

    /// The template image of this state. `frame` picks the frame of the three dots while busy.
    #[cfg(target_os = "macos")]
    fn image(self, frame: usize) -> &'static [u8] {
        match self {
            Self::Stopped => include_bytes!("../icons/tray-gestopt@2x.png"),
            Self::Attention => include_bytes!("../icons/tray-aandacht@2x.png"),
            Self::SigningIn => include_bytes!("../icons/tray-inloggen@2x.png"),
            Self::Busy => match frame % 3 {
                0 => include_bytes!("../icons/tray-bezig-1@2x.png"),
                1 => include_bytes!("../icons/tray-bezig-2@2x.png"),
                _ => include_bytes!("../icons/tray-bezig-3@2x.png"),
            },
            Self::Update => include_bytes!("../icons/tray-update@2x.png"),
            Self::SignedIn => include_bytes!("../icons/tray-ingelogd@2x.png"),
            Self::SignedOut => include_bytes!("../icons/tray@2x.png"),
        }
    }
}

/// The icon the menu bar starts with, before the first state is read.
pub fn first_icon() -> tauri::Result<tauri::image::Image<'static>> {
    #[cfg(target_os = "macos")]
    let bytes: &[u8] = include_bytes!("../icons/tray@2x.png");
    // Windows has no template icons and the taskbar can be light or dark, so it gets the coloured app icon.
    #[cfg(not(target_os = "macos"))]
    let bytes: &[u8] = include_bytes!("../icons/32x32.png");
    tauri::image::Image::from_bytes(bytes)
}

/// The count of changes that wait for the user: the title next to the icon (macOS). Nothing when none wait.
pub fn badge(waiting: usize) -> Option<String> {
    (waiting > 0).then(|| waiting.to_string())
}

/// The tooltip: the state, and the changes that wait when there are any.
pub fn tooltip(state: State, facts: &Facts, waiting: usize) -> String {
    let state = state.dutch(facts);
    match waiting {
        0 => format!("EB MCP: {state}"),
        1 => format!("EB MCP: 1 wijziging wacht op je akkoord, {state}"),
        n => format!("EB MCP: {n} wijzigingen wachten op je akkoord, {state}"),
    }
}

/// What the page told the app about an update that waits (`tray_update_waiting`): only the page knows.
#[derive(Default)]
pub struct UpdateWaiting(AtomicBool);

impl UpdateWaiting {
    pub fn set(&self, waiting: bool) {
        self.0.store(waiting, Ordering::Relaxed);
    }

    pub fn get(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// What stands in the menu bar right now, so it is only drawn again when it changed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Shown {
    state: State,
    frame: usize,
    title: Option<String>,
    tooltip: String,
}

fn draw(app: &AppHandle, shown: &Shown, icon_changed: bool) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        return;
    };
    #[cfg(target_os = "macos")]
    {
        if icon_changed {
            match tauri::image::Image::from_bytes(shown.state.image(shown.frame)) {
                Ok(image) => {
                    let _ = tray.set_icon(Some(image));
                    // A new image is not a template by itself: without this the menu bar would not tint it.
                    let _ = tray.set_icon_as_template(true);
                }
                Err(e) => log::warn!("menu-bar icon not drawn: {e}"),
            }
        }
        let _ = tray.set_title(shown.title.clone());
    }
    #[cfg(not(target_os = "macos"))]
    let _ = icon_changed;
    let _ = tray.set_tooltip(Some(shown.tooltip.clone()));
}

/// Follows the app for as long as it runs and keeps the menu-bar icon in step. `facts` reads what the app knows.
pub fn watch(app: AppHandle, app_state: Arc<AppState>, facts: impl Fn() -> Facts + Send + 'static) {
    let mut events = app_state.events.subscribe();
    tauri::async_runtime::spawn(async move {
        let mut shown: Option<Shown> = None;
        // Since when the dots show, and which frame is up.
        let mut busy_since: Option<Instant> = None;
        let mut frame = 0usize;
        loop {
            let now = facts();
            let mut state = State::of(&now);
            // A call that just ended keeps its dots for the rest of the second, unless something weightier came up.
            if state != State::Busy
                && matches!(state, State::Update | State::SignedIn | State::SignedOut)
                && busy_since.is_some_and(|since| since.elapsed() < BUSY_AT_LEAST)
            {
                state = State::Busy;
            }
            if state == State::Busy {
                busy_since.get_or_insert_with(Instant::now);
            } else {
                busy_since = None;
                frame = 0;
            }
            let waiting = app_state.approvals.count();
            let next = Shown {
                state,
                frame,
                title: badge(waiting),
                tooltip: tooltip(state, &now, waiting),
            };
            if shown.as_ref() != Some(&next) {
                let icon_changed = shown
                    .as_ref()
                    .is_none_or(|was| was.state != next.state || was.frame != next.frame);
                let (handle, drawing) = (app.clone(), next.clone());
                // The menu bar is AppKit's: it is only touched on the main thread.
                let _ = app.run_on_main_thread(move || draw(&handle, &drawing, icon_changed));
                shown = Some(next);
            }
            let pause = if state == State::Busy {
                FRAME
            } else {
                QUIET_CHECK
            };
            match tokio::time::timeout(pause, events.recv()).await {
                // The pause ran out: the next frame of the dots, or the quiet check.
                Err(_) => {
                    if state == State::Busy {
                        frame = (frame + 1) % 3;
                    }
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
                // An event, or events that were dropped: read the state again.
                Ok(_) => {}
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_weightiest_state_wins() {
        let all = Facts {
            server_stopped: true,
            session_expired: true,
            signing_in: true,
            running_calls: 2,
            update_waiting: true,
            signed_in: 1,
        };
        assert_eq!(State::of(&all), State::Stopped);
        let mut facts = Facts {
            server_stopped: false,
            ..all
        };
        assert_eq!(State::of(&facts), State::Attention);
        facts.session_expired = false;
        assert_eq!(State::of(&facts), State::SigningIn);
        facts.signing_in = false;
        assert_eq!(State::of(&facts), State::Busy);
        facts.running_calls = 0;
        assert_eq!(State::of(&facts), State::Update);
        facts.update_waiting = false;
        assert_eq!(State::of(&facts), State::SignedIn);
        facts.signed_in = 0;
        assert_eq!(State::of(&facts), State::SignedOut);
        assert_eq!(State::of(&Facts::default()), State::SignedOut);
    }

    #[test]
    fn the_count_stands_next_to_the_icon_only_when_changes_wait() {
        assert_eq!(badge(0), None);
        assert_eq!(badge(1).as_deref(), Some("1"));
        assert_eq!(badge(12).as_deref(), Some("12"));
    }

    #[test]
    fn the_tooltip_names_the_state_and_what_waits() {
        let none = Facts::default();
        assert_eq!(tooltip(State::SignedOut, &none, 0), "EB MCP: niet ingelogd");
        let two = Facts {
            signed_in: 2,
            ..none
        };
        assert_eq!(
            tooltip(State::SignedIn, &two, 0),
            "EB MCP: 2 accounts ingelogd"
        );
        let one = Facts {
            signed_in: 1,
            ..none
        };
        assert_eq!(
            tooltip(State::SignedIn, &one, 1),
            "EB MCP: 1 wijziging wacht op je akkoord, 1 account ingelogd"
        );
        assert_eq!(
            tooltip(State::Busy, &one, 12),
            "EB MCP: 12 wijzigingen wachten op je akkoord, een AI-client is bezig"
        );
        assert_eq!(
            tooltip(State::Stopped, &none, 0),
            "EB MCP: de MCP-server draait niet"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn every_state_has_a_picture_that_reads_as_an_image() {
        let states = [
            State::Stopped,
            State::Attention,
            State::SigningIn,
            State::Busy,
            State::Update,
            State::SignedIn,
            State::SignedOut,
        ];
        for state in states {
            for frame in 0..3 {
                let image = tauri::image::Image::from_bytes(state.image(frame)).unwrap();
                assert_eq!((image.width(), image.height()), (36, 36), "{state:?}");
            }
        }
        // The three frames of the dots differ, or nothing would move.
        assert_ne!(State::Busy.image(0), State::Busy.image(1));
        assert_ne!(State::Busy.image(1), State::Busy.image(2));
    }
}

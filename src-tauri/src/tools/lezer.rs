//! What a write tool may use to prepare its change. `Lezer` holds the app's state in a private field and
//! offers only reads, so the part of a write tool that prepares (`plan_...`) cannot change anything at
//! e-Boekhouden: the compiler refuses it. The change itself is `Plan::doen`, which gets the whole `EbMcp`
//! and runs only after the approval (`write_tool`) or after the proof of `akkoord` (`akkoord_uitvoeren`).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{EbMcp, Halt, Run};
use crate::ebapi::ApiCall;
use crate::stand;
use crate::state::AppState;
use crate::write::Built;

type Uitkomst = Pin<Box<dyn Future<Output = Result<Value, Halt>> + Send>>;
type Doen = Box<dyn FnOnce(EbMcp, Arc<Run>, Arc<Built>) -> Uitkomst + Send>;

/// What a write tool made of its arguments and of what e-Boekhouden has now.
pub(in crate::tools) enum Plan {
    /// Nothing has to change: the answer, for which no approval is needed.
    Klaar(Value),
    Wijziging(Wijziging),
}

/// A change that is ready to go out, and has not.
pub(in crate::tools) struct Wijziging {
    pub built: Arc<Built>,
    /// This call reaches further than the tool usually does (`Kind::of`).
    pub heavier: bool,
    /// Sends the change. Called once, after the approval.
    pub doen: Doen,
}

impl Plan {
    pub fn new<F, Fut>(built: Built, heavier: bool, doen: F) -> Self
    where
        F: FnOnce(EbMcp, Arc<Run>, Arc<Built>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Value, Halt>> + Send + 'static,
    {
        Self::Wijziging(Wijziging {
            built: Arc::new(built),
            heavier,
            doen: Box::new(move |this, run, built| Box::pin(doen(this, run, built))),
        })
    }
}

/// Reads e-Boekhouden for the tools, and does nothing else.
#[derive(Clone)]
pub struct Lezer {
    /// Private to this module on purpose: `AppState` can change things.
    state: Arc<AppState>,
    geheugen: Geheugen,
}

/// The lists that nearly every change needs and that hardly change, kept for a moment while `akkoord` asks for
/// the previews of one card: up to 50 changes, against 60 calls a minute. Never used to carry out a change, and
/// never outside an akkoord call.
type Geheugen = Arc<Mutex<HashMap<(uuid::Uuid, String), (Instant, ApiCall)>>>;
const ONTHOUDEN: Duration = Duration::from_secs(30);
const STAMLIJSTEN: &[&str] = &[
    "administratie/accountantinfo",
    "btwinfo/all",
    "btwinfo/btwplichtig",
    "factuursetting",
    "grootboekrekening/gridtable",
    "import/gridtable",
];

impl Lezer {
    pub(super) fn new(state: Arc<AppState>) -> Self {
        Self {
            state,
            geheugen: Geheugen::default(),
        }
    }

    /// One read, with the whole answer: for what e-Boekhouden may answer without a body.
    pub(super) async fn lees(&self, run: &Run, path: &str, query: &[(String, String)]) -> ApiCall {
        let get = || {
            self.state
                .api_get(run.account.id, path, query, Some(run.id), &run.client)
        };
        let Some(stand) = stand::nu() else {
            return get().await;
        };
        let geheugen = || self.geheugen.lock().unwrap_or_else(|e| e.into_inner());
        let bewaren = stand.geheugen && STAMLIJSTEN.contains(&path);
        let key = (run.account.id, format!("{path}?{query:?}"));
        let onthouden = if bewaren {
            let mut all = geheugen();
            all.retain(|_, (at, _)| at.elapsed() < ONTHOUDEN);
            all.get(&key).map(|(_, call)| call.clone())
        } else {
            None
        };
        let call = match onthouden {
            Some(call) => call,
            None => {
                let call = get().await;
                if bewaren && call.ok() {
                    geheugen().insert(key, (Instant::now(), call.clone()));
                }
                call
            }
        };
        if call.ok() {
            stand.onthoud(path, query, call.json.as_ref().unwrap_or(&Value::Null));
        } else {
            stand.mislukte_lezing(call.status);
        }
        call
    }

    /// Forgets the lists: a change is about to go out.
    pub(super) fn vergeet(&self) {
        self.geheugen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// A relatie as it is now, for its name on a card. Kept for a moment like the lists: a card with many
    /// bookings names the same few relaties. A change to a relatie does not read it here.
    pub(super) async fn relatie_nu(&self, run: &Run, id: u64) -> Result<Value, String> {
        let key = (run.account.id, format!("naam van relatie {id}"));
        let geheugen = || self.geheugen.lock().unwrap_or_else(|e| e.into_inner());
        let bekend = geheugen()
            .get(&key)
            .filter(|(at, _)| at.elapsed() < ONTHOUDEN && stand::nu().is_some_and(|s| s.geheugen))
            .map(|(_, call)| call.clone());
        let call = match bekend {
            Some(call) => call,
            None => self.lees(run, &format!("relatie/{id}"), &[]).await,
        };
        if !call.ok() {
            return Err(call.error.unwrap_or_default());
        }
        let relatie = call.json.clone().unwrap_or_default();
        geheugen().insert(key, (Instant::now(), call));
        Ok(relatie)
    }

    /// One read that must give something.
    pub(super) async fn fetch(
        &self,
        run: &Run,
        path: &str,
        query: Vec<(String, String)>,
    ) -> Result<Value, String> {
        let call = self.lees(run, path, &query).await;
        match (call.ok(), call.json) {
            (true, Some(json)) => Ok(json),
            // An id e-Boekhouden does not know (any more) comes back as an empty answer (204), seen live.
            (true, None) => Err(format!(
                "e-Boekhouden gaf niets terug op {path}: dit bestaat niet (meer), of het id klopt niet"
            )),
            _ => Err(call
                .error
                .unwrap_or_else(|| format!("e-Boekhouden gaf {} op {path}", call.status))),
        }
    }

    /// Whether the signed-in user is an accountant, from `POST auth`: the check e-Boekhouden's own app makes at
    /// startup. It changes nothing.
    pub(super) async fn accountant_flag(&self, run: &Run) -> Result<Value, String> {
        let flag = self
            .state
            .api_accountant_flag(run.account.id, Some(run.id), &run.client)
            .await;
        if let (Err(_), Some(stand)) = (&flag, stand::nu()) {
            stand.mislukte_lezing(0);
        }
        flag
    }

    /// Whether the classic site still knows this session, with the page the browser itself loads to keep
    /// that session alive.
    pub(super) async fn klassieke_sessie(&self, run: &Run) -> bool {
        let (call, page) = self
            .state
            .api_classic(
                run.account.id,
                "updatesessie.asp",
                &[],
                Some(run.id),
                &run.client,
            )
            .await;
        let leeft = page
            .as_ref()
            .is_some_and(|p| (200..300).contains(&call.status) && !p.asks_login());
        if let (false, Some(stand)) = (leeft, stand::nu()) {
            stand.mislukte_lezing(0);
        }
        leeft
    }

    /// Opens an editor session for a sjabloon: the hash it gets, for reading its layout.
    pub(super) async fn editor_open(&self, run: &Run, path: &str) -> Result<String, String> {
        let (call, hash) = self
            .state
            .api_editor_open(run.account.id, path, Some(run.id), &run.client)
            .await;
        match hash {
            Some(hash) if call.error.is_none() => Ok(hash),
            _ => Err(call
                .error
                .unwrap_or_else(|| "e-Boekhouden opende de sjabloon-editor niet".into())),
        }
    }

    /// Reads in an open editor session.
    pub(super) async fn editor_lees(&self, run: &Run, path: &str) -> ApiCall {
        self.state
            .api_editor(run.account.id, "GET", path, None, Some(run.id), &run.client)
            .await
    }

    /// Closes an editor session without saving: the sjabloon stays as it is.
    pub(super) async fn editor_sluit(
        &self,
        run: &Run,
        hash: &str,
        document: Value,
    ) -> Result<(), String> {
        let body = json!({"saveChanges": false, "saveData": editor_document(hash, document)});
        let call = self
            .state
            .api_editor(
                run.account.id,
                "POST",
                &format!("api/session/end/{hash}"),
                Some(&body),
                Some(run.id),
                &run.client,
            )
            .await;
        match call.error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

/// As the editor does when it ends a session: the document carries the hash of the session it belongs to.
pub(super) fn editor_document(hash: &str, mut document: Value) -> Value {
    if let Some(object) = document.as_object_mut() {
        object.insert("sessionHash".into(), json!(hash));
    }
    document
}

//! What a call of the approval service `akkoord` may do at e-Boekhouden (tools/akkoord.rs), kept with the
//! running task. Outside such a call nothing here applies, and EB MCP works as it always did.
//!
//! - While it prepares (`Fase::Lezen`), only a read that is known to change nothing goes out. That is a second
//!   lock behind `Lezer`: some of e-Boekhouden's GETs act (`aangifte/pay/{id}` starts a payment), which the
//!   compiler cannot see. ebapi.rs asks `weiger` right before every request, so nothing goes around it.
//! - It keeps what was read, for the fingerprint, and how each change ended, so an outcome that is not certain
//!   is never told as a failure.
//! - Nothing of the call goes into the request log (reqlog.rs): what a preview holds may not stay behind.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::Value;

use crate::approvals::Line;
use crate::ebapi::ApiCall;

tokio::task_local! {
    static STAND: Arc<Stand>;
}

/// GETs the write tools read with that `tools::allowed_path` does not know, checked one by one in the tools
/// that use them: they fetch a record, a list or a model for a form. `{}` is one id: it has a digit in it.
const LEESPADEN: &[&str] = &[
    "aanmaansjabloon/{}",
    "aanmaansjabloon/soort/e",
    "abonnement/model",
    "abonnement/{}",
    "activiteit/{}",
    "administratie/incassoinfo",
    "administratie/isbtwberekeningadministration",
    "administratie/mijngegevens",
    "artikelgroep",
    "artikelgroep/{}",
    "btwinfo/info/verk",
    "eenheid",
    "eenheid/{}",
    "emailsjabloonab/forfactuur",
    "emailsjabloonab/forofferte",
    "emailsjabloonab/{}",
    "factuur/maildata/{}/{}",
    "factuur/incassoinfo",
    "factuurextra/{}",
    "folder/gekoppeldgridtable",
    "folder/{}/koppel",
    "import/countimport",
    "import/gridtable",
    "import/opmerking/{}",
    "importfile/csv/response",
    "importregel/gridtable",
    "importregel/{}",
    "kostenplaats",
    "kostenplaats/getbyactiviteitid/{}",
    "kostenplaats/getbyartikelid/{}",
    "kostenplaats/{}",
    "offerte/getmaildata/{}/{}",
    "offerte/{}",
    // The lines of a part of a quote, worked out and given back; nothing is saved.
    "offerteregel/herberekenbedrag/{}/{}",
    "offerteregel/percentagebedrag/{}/{}",
    "offertestatus/gridtable",
    "project/{}",
    "rekeninggroep/{}",
    "skillsource/relatie/mijngegevens/factuuradres",
    "setting/administratie.niet-btw-plichtig",
    "setting/administratie.use-extended-btwcodes",
    "setting/administratie.use-kostenplaatsen",
    "setting/administratie.use-rgs",
    "setting/administratie.use-voorraad",
    "standaardfactuur/model",
    "standaardfactuur/{}",
    "user",
    "user/selectlist",
    "vasteactivamutatie/boekingencount",
];

/// Reads the map allows that still leave a trace: opening a message marks it as read.
const LAAT_SPOOR: &[&str] = &["bericht/{}"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fase {
    /// Nothing may change.
    Lezen,
    /// The user's proof was checked: the change goes out.
    Uitvoeren,
}

/// How a change that was sent ended, as far as is certain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Afloop {
    Gelukt,
    /// e-Boekhouden certainly did not do it.
    Geweigerd,
    /// It may have happened: no answer, a broken connection, or an error of the server itself.
    Onzeker,
}

/// One answer e-Boekhouden gave while the change was prepared.
#[derive(Clone, Debug)]
pub struct Lezing {
    pub path: String,
    pub query: Vec<(String, String)>,
    pub json: Value,
}

pub struct Stand {
    fase: Mutex<Fase>,
    /// Lists that hardly change may come from the short memory of a moment ago (`Lezer`): a preview only.
    pub geheugen: bool,
    lezingen: Mutex<Vec<Lezing>>,
    schrijvingen: Mutex<Vec<Afloop>>,
    /// What the record has now and loses, by its name on the card.
    verdwijnt: Mutex<Vec<(String, String)>>,
    /// What the change holds and its own lines do not say.
    erbij: Mutex<Vec<Line>>,
    /// The session the call began in.
    sessie: Mutex<Option<String>>,
    /// A read got no usable answer, so what was prepared says nothing about what e-Boekhouden has.
    storing: AtomicBool,
}

fn open<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|e| e.into_inner())
}

impl Stand {
    pub fn lezen(geheugen: bool) -> Arc<Self> {
        Arc::new(Self {
            fase: Mutex::new(Fase::Lezen),
            geheugen,
            lezingen: Mutex::default(),
            schrijvingen: Mutex::default(),
            verdwijnt: Mutex::default(),
            erbij: Mutex::default(),
            sessie: Mutex::default(),
            storing: AtomicBool::new(false),
        })
    }

    /// From here the change may go out. Only `akkoord_uitvoeren` calls this, after its checks.
    pub fn uitvoeren(&self) {
        *open(&self.fase) = Fase::Uitvoeren;
    }

    pub fn fase(&self) -> Fase {
        *open(&self.fase)
    }

    pub fn lezingen(&self) -> Vec<Lezing> {
        open(&self.lezingen).clone()
    }

    pub fn schrijvingen(&self) -> Vec<Afloop> {
        open(&self.schrijvingen).clone()
    }

    pub fn verdwenen(&self) -> Vec<(String, String)> {
        open(&self.verdwijnt).clone()
    }

    pub fn erbij(&self) -> Vec<Line> {
        open(&self.erbij).clone()
    }

    /// Whether this is the session the call began in; the first one it asks for is.
    pub fn zelfde_sessie(&self, key: &str) -> bool {
        open(&self.sessie).get_or_insert_with(|| key.to_owned()) == key
    }

    /// Notes a read without a usable answer: no connection, no session, too busy or a fault of the server.
    pub fn mislukte_lezing(&self, status: u16) {
        if matches!(status, 0..=399 | 401 | 408 | 429 | 500..) {
            self.storing.store(true, Ordering::Relaxed);
        }
    }

    pub fn storing(&self) -> bool {
        self.storing.load(Ordering::Relaxed)
    }

    pub fn onthoud(&self, path: &str, query: &[(String, String)], json: &Value) {
        if self.fase() == Fase::Lezen {
            open(&self.lezingen).push(Lezing {
                path: path.to_owned(),
                query: query.to_vec(),
                json: json.clone(),
            });
        }
    }
}

/// Runs `werk` as part of an akkoord call.
pub async fn met<T>(stand: Arc<Stand>, werk: impl Future<Output = T>) -> T {
    STAND.scope(stand, werk).await
}

/// The akkoord call this task works for, if any.
pub fn nu() -> Option<Arc<Stand>> {
    STAND.try_with(Arc::clone).ok()
}

/// Tells the card what a change takes away without a new value in its place. Outside an akkoord call nobody
/// listens: the approval window shows what it always showed.
pub fn verdwijnt(wat: &str, oud: &str) {
    if let Some(stand) = nu() {
        open(&stand.verdwijnt).push((wat.to_owned(), oud.to_owned()));
    }
}

/// Tells the card what a change holds that its lines in the approval window do not say.
pub fn erbij(line: Line) {
    if let Some(stand) = nu() {
        open(&stand.erbij).push(line);
    }
}

/// Whether this GET is known to change nothing at e-Boekhouden.
fn is_lezing(path: &str) -> bool {
    let path = path.trim_matches('/').to_ascii_lowercase();
    let past = |patroon: &&str| {
        let (want, got): (Vec<&str>, Vec<&str>) =
            (patroon.split('/').collect(), path.split('/').collect());
        want.len() == got.len()
            && want
                .iter()
                .zip(&got)
                .all(|(w, g)| *w == "{}" && g.contains(|c: char| c.is_ascii_digit()) || w == g)
    };
    if LAAT_SPOOR.iter().any(past) {
        return false;
    }
    crate::tools::allowed_with_ids(&path) || LEESPADEN.iter().any(past)
}

/// What a request is, for the lock.
#[derive(Clone, Copy)]
pub enum Verzoek<'a> {
    /// A call on the API, with its method.
    Api(&'a str, &'a str),
    /// A page of the classic site.
    Klassiek(&'a str),
    /// A job on the hub, or anything in the sjabloon editor: opening it already makes a session there.
    Hub,
    Editor {
        opslaan: bool,
    },
}

impl Verzoek<'_> {
    fn leest(&self) -> bool {
        match self {
            Self::Api(method, path) => *method == "GET" && is_lezing(path),
            Self::Klassiek(page) => *page == "updatesessie.asp",
            Self::Hub => false,
            Self::Editor { .. } => false,
        }
    }

    /// Whether it changes something, once changes may go out.
    fn wijzigt(&self) -> bool {
        match self {
            Self::Editor { opslaan } => *opslaan,
            _ => !self.leest(),
        }
    }
}

/// The refusal of a request that may not go out now; `None` when it may, or outside an akkoord call.
pub fn weiger(verzoek: Verzoek<'_>) -> Option<String> {
    let stand = nu()?;
    if stand.fase() == Fase::Uitvoeren || verzoek.leest() {
        return None;
    }
    Some(NIET_TIJDENS_VOORBEELD.to_owned())
}

pub const NIET_TIJDENS_VOORBEELD: &str = "Voor deze wijziging moet EB MCP in e-Boekhouden iets openen dat daar zelf al een spoor achterlaat, en een voorbeeld mag dat niet. Er is niets gewijzigd. Doe deze wijziging in e-Boekhouden zelf.";

/// Notes that a change goes out now. Until `afgelopen` its outcome is uncertain, also when the task stops.
pub struct Onderweg(Option<(Arc<Stand>, usize)>);

pub fn vertrekt(verzoek: Verzoek<'_>) -> Onderweg {
    Onderweg(nu().filter(|_| verzoek.wijzigt()).map(|stand| {
        let mut all = open(&stand.schrijvingen);
        all.push(Afloop::Onzeker);
        let at = all.len() - 1;
        drop(all);
        (stand, at)
    }))
}

impl Onderweg {
    /// The answer came. `verbonden`: the request reached e-Boekhouden, or may have.
    pub fn afgelopen(self, call: &ApiCall, verbonden: bool) {
        self.einde(afloop(call, verbonden));
    }

    pub fn einde(self, afloop: Afloop) {
        if let Some((stand, at)) = self.0 {
            open(&stand.schrijvingen)[at] = afloop;
        }
    }
}

fn afloop(call: &ApiCall, verbonden: bool) -> Afloop {
    match call.status {
        _ if !verbonden => Afloop::Geweigerd,
        // Some of e-Boekhouden's own screens take this for a refusal and others for no confirmation.
        200..=299 if call.json == Some(Value::Bool(false)) => Afloop::Onzeker,
        200..=299 if call.error.is_none() => Afloop::Gelukt,
        // The same answers the tools take for a certain "no". Any other says nothing about what it did.
        300..=399 | 400 | 401 | 403 | 404 | 429 => Afloop::Geweigerd,
        _ => Afloop::Onzeker,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn while_preparing_only_a_known_read_goes_out() {
        // Outside an akkoord call nothing is refused.
        assert!(weiger(Verzoek::Api("DELETE", "mutatie/5")).is_none());
        let stand = Stand::lezen(true);
        met(stand.clone(), async {
            for path in [
                "relatie/12",
                "mutatie/nr/7/model",
                "bericht/gridtable",
                "offerte/4",
                "factuur/maildata/12/3",
                "importregel/9",
                "Administratie/isBtwBerekeningAdministration",
                "offerteregel/percentageBedrag/7/50",
                "project/3",
                // The paths of one word, which the test below does not see.
                "artikelgroep",
                "bic",
                "eenheid",
                "factuursetting",
                "kostenplaats",
                "rekeninggroep",
                "user",
                "vasteactivagroep",
            ] {
                assert!(weiger(Verzoek::Api("GET", path)).is_none(), "{path}");
            }
            for (method, path) in [
                ("POST", "relatie"),
                ("PUT", "mutatie"),
                ("DELETE", "mutatie/5"),
                // GETs that act.
                ("GET", "aangifte/pay/12"),
                ("GET", "icpopgave/dosend/2026/K/3"),
                ("GET", "icpopgave/2026/K/3"),
                ("GET", "bericht/12"),
                ("GET", "incassobestand/create"),
                ("GET", "factuur/abonnementenfactureren"),
                ("GET", "voorraad/actualiseer"),
                ("GET", "auth/switch/1"),
                ("GET", "factuursjabloon/editor/3/NL"),
                ("GET", "onbekend/iets"),
            ] {
                assert!(
                    weiger(Verzoek::Api(method, path)).is_some(),
                    "{method} {path}"
                );
            }
            assert!(weiger(Verzoek::Klassiek("updatesessie.asp")).is_none());
            assert!(weiger(Verzoek::Klassiek("ing.asp")).is_some());
            assert!(weiger(Verzoek::Hub).is_some());
            assert!(weiger(Verzoek::Editor { opslaan: false }).is_some());
            stand.uitvoeren();
            assert!(weiger(Verzoek::Api("DELETE", "mutatie/5")).is_none());
        })
        .await;
    }

    /// Every path in the tools that no call sends with POST, PUT or DELETE next to it is a known read, or stands
    /// here as one that does something or serves a tool that only reads. A new read that is in neither list would
    /// make a card impossible, or count as a change that went out.
    #[test]
    fn every_read_of_the_tools_is_known() {
        const ANDERS: &[&str] = &[
            // These act, or leave a trace.
            "aangifte/pay",
            "aangifte/pay/1",
            "aangifte/paystatus",
            "aangifte/paystatusgrid",
            "bericht/1",
            "bericht/archive",
            "bericht/markread",
            "factuur/abonnementenfactureren",
            "icpopgave/1/1/1",
            "incassobestand/create",
            "klantenlisting/1/bevestigen",
            "klantenlisting/process",
            "voorraad/actualiseer",
            // The lines of a quote: "herberekenBedrag" and "percentageBedrag" are in the list by name.
            "offerteregel/1/1/1",
            // Files a reading tool or a change that went out already gives.
            "factuur/1/print",
            "folder/1/download",
            "incassobestand/download/1",
            "offerte/pdf/1",
            "openpost/export/betaalbestand/download",
            "skillsource/factuur/recent/pdf/1",
            // The settings are in the list by name.
            "setting/1",
            // Sent as a change, with the method on another line.
            "btw-aangifte/correcties/toggleignore",
            "factuur/normaal/1",
            "import/verwerk",
            "importfile/uploadfile",
            // Files of EB MCP itself.
            "../data/get-paths.txt",
            "../icons/128x128.png",
        ];
        const BRONNEN: &[&str] = &[
            include_str!("tools.rs"),
            include_str!("tools/afschrift.rs"),
            include_str!("tools/artikelen.rs"),
            include_str!("tools/artikelen/producten.rs"),
            include_str!("tools/artikelen/standaardfacturen.rs"),
            include_str!("tools/btw_aangifte.rs"),
            include_str!("tools/btw_aangifte/betaallink.rs"),
            include_str!("tools/btw_aangifte/icp.rs"),
            include_str!("tools/btw_aangifte/omzet.rs"),
            include_str!("tools/inrichting/beginbalans.rs"),
            include_str!("tools/inrichting/importregels.rs"),
            include_str!("tools/inrichting/vaste_activa.rs"),
            include_str!("tools/mijn_gegevens.rs"),
            include_str!("tools/open_posten_acties.rs"),
            include_str!("tools/rekeningschema.rs"),
            include_str!("tools/uren_beheer.rs"),
            include_str!("tools/verkoop.rs"),
        ];
        // "factuur/{id}/print" as "factuur/1/print"; `None` for a text that is no path.
        let pad = |tekst: &str| -> Option<String> {
            let mut out = String::new();
            let mut in_naam = false;
            for c in tekst.chars() {
                match c {
                    '{' => {
                        in_naam = true;
                        out.push('1');
                    }
                    '}' => in_naam = false,
                    _ if in_naam => {}
                    c if c.is_ascii_alphanumeric() || "/-.".contains(c) => out.push(c),
                    _ => return None,
                }
            }
            let kop = out.split('/').next().unwrap_or_default().to_owned();
            let ander = ["image", "application", "text", "api", "anthropic", "1", ""];
            (out.contains('/') && !ander.contains(&kop.as_str())).then(|| out.to_lowercase())
        };
        let mut gezien = 0;
        for bron in BRONNEN {
            // A checkout on Windows has other line ends.
            let bron = bron.replace("\r\n", "\n");
            let bron = bron.split("#[cfg(test)]\nmod ").next().unwrap();
            let bron = bron.split("fn server_instructions(").next().unwrap();
            // Every odd piece between quotes on a line is a text.
            for regel in bron.lines().filter(|r| !r.trim_start().starts_with("//")) {
                let stukken: Vec<&str> = regel.split('"').collect();
                for (i, tekst) in stukken.iter().enumerate().skip(1).step_by(2) {
                    let Some(pad) = pad(tekst) else { continue };
                    let voor = stukken[..i].iter().rev().take(3);
                    if voor.clone().any(|s| ["POST", "PUT", "DELETE"].contains(s))
                        || ANDERS.contains(&pad.as_str())
                    {
                        continue;
                    }
                    gezien += 1;
                    if !is_lezing(&pad) {
                        println!("unknown read: {pad} in {regel}");
                        gezien += 10_000;
                    }
                }
            }
        }
        assert!((100..10_000).contains(&gezien), "{gezien}");
    }

    #[test]
    fn only_a_certain_refusal_counts_as_not_done() {
        let call = |status, json: Option<Value>, error: Option<&str>| ApiCall {
            method: "POST",
            path: "relatie".into(),
            query: Vec::new(),
            status,
            duration_ms: 0,
            bytes: 0,
            rows: None,
            json,
            error: error.map(str::to_owned),
        };
        let fout = Some("fout");
        assert_eq!(
            afloop(&call(200, Some(Value::Bool(true)), None), true),
            Afloop::Gelukt
        );
        assert_eq!(afloop(&call(204, None, None), true), Afloop::Gelukt);
        assert_eq!(
            afloop(&call(200, Some(Value::Bool(false)), None), true),
            Afloop::Onzeker
        );
        assert_eq!(afloop(&call(0, None, fout), false), Afloop::Geweigerd);
        for status in [302, 400, 401, 403, 404, 429] {
            assert_eq!(
                afloop(&call(status, None, fout), true),
                Afloop::Geweigerd,
                "{status}"
            );
        }
        // No answer, a server fault, an answer that cannot be read.
        for status in [0, 200, 408, 409, 422, 500, 502, 503, 504] {
            assert_eq!(
                afloop(&call(status, None, fout), true),
                Afloop::Onzeker,
                "{status}"
            );
        }
    }
}

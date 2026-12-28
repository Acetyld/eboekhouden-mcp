//! The two tools of `akkoord` against a stand-in for e-Boekhouden. The stand-in notes every request that is not a
//! plain read, so "nothing went out" is checked at the other end, not in EB MCP.

use std::collections::BTreeMap;

use axum::http::{Method, StatusCode, Uri};
use axum::response::IntoResponse;

use super::*;
use crate::accounts::{AccountInput, Store};
use crate::approvals::Status as Stand2;

const SLEUTEL: &str = "0123456789abcdef0123456789abcdef";
const DOEL: &str = "eboekhouden_wijzigen";

/// How the stand-in answers a change.
#[derive(Clone, Debug)]
enum Antwoord {
    Json(Value),
    Fout(StatusCode),
    /// Takes the change and says nothing for this long.
    Traag(Duration),
}

#[derive(Default)]
struct Nep {
    boek: Mutex<BTreeMap<String, Value>>,
    /// Every request that is no plain read, in order.
    gezien: Mutex<Vec<(String, Value)>>,
    /// The answer to the next changes; the last one stays.
    antwoorden: Mutex<Vec<Antwoord>>,
}

impl Nep {
    fn zet(&self, path: &str, value: Value) {
        self.boek.lock().unwrap().insert(path.to_owned(), value);
    }

    fn antwoordt(&self, antwoorden: &[Antwoord]) {
        *self.antwoorden.lock().unwrap() = antwoorden.to_vec();
    }

    fn gezien(&self) -> Vec<(String, Value)> {
        self.gezien.lock().unwrap().clone()
    }

    async fn start(self: Arc<Self>) -> String {
        let nep = self;
        let app = axum::Router::new().fallback(
            move |method: Method, uri: Uri, body: axum::body::Bytes| {
                let nep = nep.clone();
                async move {
                    let path = uri.path().trim_start_matches("/v1/api/").to_owned();
                    // A GET that does something at e-Boekhouden counts as a change.
                    let doet = [
                        "aangifte/pay",
                        "icpopgave/",
                        "incassobestand/create",
                        "bericht/8",
                    ]
                    .iter()
                    .any(|p| path.starts_with(p));
                    if method == Method::GET && !doet {
                        return match nep.boek.lock().unwrap().get(&path) {
                            Some(value) => axum::Json(value.clone()).into_response(),
                            None => StatusCode::NOT_FOUND.into_response(),
                        };
                    }
                    let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    nep.gezien
                        .lock()
                        .unwrap()
                        .push((format!("{method} {path}"), body));
                    let antwoord = {
                        let mut rij = nep.antwoorden.lock().unwrap();
                        match rij.len() {
                            0 => Antwoord::Json(json!(true)),
                            1 => rij[0].clone(),
                            _ => rij.remove(0),
                        }
                    };
                    match antwoord {
                        Antwoord::Json(value) => axum::Json(value).into_response(),
                        Antwoord::Fout(status) => {
                            (status, axum::Json(json!({"message": "Dat kan niet"}))).into_response()
                        }
                        Antwoord::Traag(duur) => {
                            tokio::time::sleep(duur).await;
                            axum::Json(json!(true)).into_response()
                        }
                    }
                }
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://127.0.0.1:{port}/v1/api/")
    }
}

fn grid(namen: &[&str], data: Value) -> Value {
    let kolommen: Vec<Value> = namen.iter().map(|n| json!({"name": n})).collect();
    json!({"colMetadata": kolommen, "data": data, "rowCount": data.as_array().map_or(0, Vec::len)})
}

fn mutatie(nr: u64, omschrijving: &str) -> Value {
    json!({
        "folderKoppelId": nr,
        "mutatie": {"betalingsKenmerk": "", "boekstuk": "", "datum": "2026-11-06T00:00:00", "factuur": "", "inEx": "IN", "nr": nr,
                    "omschrijving": omschrijving, "rekening": 11, "relatieId": 0, "soort": 6, "termijn": 0},
        "mutatieRegels": [{"bedrag": 1439.9, "bedragExclusief": 1439.9, "bedragInclusief": 1439.9, "btw": 0, "btwCode": "GEEN", "index": 0,
                           "kostenplaats": 0, "omschrijving": omschrijving, "tegenRekening": 45}]
    })
}

fn input(rights: Rights) -> AccountInput {
    AccountInput {
        label: "Voorbeeld B.V.".into(),
        username: "a@voorbeeld.example".into(),
        store: Store::System,
        op_ref: None,
        op_title: None,
        op_vault: None,
        rights,
    }
}

struct Proef {
    nep: Arc<Nep>,
    state: Arc<AppState>,
    mcp: EbMcp,
    account: uuid::Uuid,
}

impl Proef {
    async fn new(rights: Rights) -> Self {
        Self::met(rights, |_| {}).await
    }

    async fn met(rights: Rights, instellen: impl FnOnce(&AppState)) -> Self {
        let nep = Arc::new(Nep::default());
        nep.zet(
            "grootboekrekening/gridtable",
            grid(
                &["id", "code", "omschrijving", "categorie", "inactief"],
                json!([
                    [11, "1010", "Bank", "Betalingsmiddelen", false],
                    [45, "4550", "Bankkosten", "Winst en Verlies", false],
                    [46, "4560", "Software", "Winst en Verlies", false],
                    [80, "8000", "Omzet", "Winst en Verlies", false],
                    [13, "1300", "Debiteuren", "Debiteuren", false]
                ]),
            ),
        );
        nep.zet(
            "btwinfo/all",
            json!([{"code": "GEEN", "omschrijving": "Geen btw", "percentage": 0, "soort": ""},
                   {"code": "HOOG_VERK_21", "omschrijving": "Hoog", "percentage": 21, "soort": "VERK"}]),
        );
        nep.zet(
            "mutatie/nr/16/model",
            mutatie(16, "Voorbeeldleverancier licenties"),
        );
        nep.zet(
            "mutatie/nr/17/model",
            mutatie(17, "Voorbeeldleverancier hosting"),
        );
        let jar = Arc::new(crate::state::testing::FakeJar::default());
        let state = Arc::new(crate::state::testing::state_with(
            jar,
            &nep.clone().start().await,
        ));
        let account = state.accounts.add(input(rights)).unwrap();
        state.jar_put("sessie", vec![("auth-token".into(), "jwt".into())]);
        state.add_session(account.id, &account.label, "sessie");
        state.set_headless();
        state.set_approval_wait(None);
        state.set_akkoord(Akkoord::new(Sleutel::new(SLEUTEL, DOEL, 0).unwrap()));
        instellen(&state);
        Self {
            nep,
            mcp: EbMcp::new(state.clone()),
            state,
            account: account.id,
        }
    }

    fn rechten(&self, rights: Rights) {
        self.state
            .accounts
            .update(self.account, input(rights))
            .unwrap();
    }

    async fn voorbeeld(&self, opdracht: &str) -> Value {
        antwoord(
            self.mcp
                .akkoord_voorbeeld(Parameters(VoorbeeldArgs {
                    opdracht: opdracht.to_owned(),
                }))
                .await,
        )
    }

    /// A preview that must come, and the proof `akkoord` makes for it.
    async fn kaart(&self, opdracht: &str) -> (Value, String) {
        let kaart = self.voorbeeld(opdracht).await;
        assert_eq!(kaart["ok"], true, "{kaart}");
        let bewijs = bewijs_voor(&kaart, opdracht);
        (kaart, bewijs)
    }

    async fn uitvoeren(&self, opdracht: &str, kaart: &Value, bewijs: &str) -> Value {
        antwoord(
            self.mcp
                .akkoord_uitvoeren(Parameters(AkkoordUitvoerenArgs {
                    opdracht: opdracht.to_owned(),
                    vingerafdruk: kaart["vingerafdruk"].as_str().unwrap().to_owned(),
                    bewijs: bewijs.to_owned(),
                }))
                .await,
        )
    }
}

fn antwoord(result: Result<CallToolResult, McpError>) -> Value {
    let result = serde_json::to_value(result.unwrap()).unwrap();
    assert_ne!(result["isError"], true, "{result}");
    let value: Value =
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    bewaar("antwoord", &value);
    value
}

fn bewijs_voor(kaart: &Value, opdracht: &str) -> String {
    static NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let nonce = format!("{:032x}", NONCE.fetch_add(1, Ordering::SeqCst));
    bewijs::maak(
        SLEUTEL,
        DOEL,
        kaart["vingerafdruk"].as_str().unwrap(),
        opdracht,
        unix_nu() + 110,
        &nonce,
    )
}

/// Every answer the tests get goes to a folder when asked (`AKKOORD_STALEN`), to be read there with the schema
/// of the contract itself.
fn bewaar(wat: &str, value: &Value) {
    if let Some(map) = std::env::var_os("AKKOORD_STALEN") {
        let naam = format!("{wat}-{}.json", uuid::Uuid::new_v4());
        std::fs::write(std::path::Path::new(&map).join(naam), value.to_string()).unwrap();
    }
}

/// For the tests of the write tools themselves: prepares the same call for `akkoord`, with the rights as they are
/// now, and checks that nothing went out (`gezien` counts what the stand-in was asked to change) and that neither
/// the log nor the queue holds anything of it. Gives the preview, or `None` for a tool that is no change.
pub(in crate::tools) async fn meekijken(
    state: &Arc<AppState>,
    tool: &str,
    arguments: &Value,
    gezien: impl Fn() -> usize,
) -> Option<Value> {
    if !ACTIES.contains(&tool) {
        return None;
    }
    let voor = (
        gezien(),
        state.log.list().len(),
        state.approvals.list().len(),
        state.approvals.history(None).len(),
    );
    let stand = Stand::lezen(true);
    let opdracht = json!({"actie": tool, "gegevens": arguments}).to_string();
    let kaart = EbMcp::new(state.clone())
        .voorbeeld(&opdracht, &stand)
        .await
        .unwrap_or_else(|fout| json!({"ok": false, "fout": fout}));
    let na = (
        gezien(),
        state.log.list().len(),
        state.approvals.list().len(),
        state.approvals.history(None).len(),
    );
    assert_eq!(voor, na, "{tool}: a preview left something behind");
    assert!(stand.schrijvingen().is_empty(), "{tool}");
    bewaar(tool, &kaart);
    state.client.nieuwe_minuut();
    Some(kaart)
}

fn wijzig(nr: u64, code: &str) -> String {
    json!({"actie": "mutatie_wijzigen", "gegevens": {"nr": nr, "regels": [{"tegenrekening": code, "bedrag": 1439.9, "btw_code": "GEEN", "omschrijving": "Voorbeeldleverancier licenties"}]}}).to_string()
}

fn verwijder() -> String {
    json!({"actie": "mutatie_verwijderen", "gegevens": {"nr": 16}}).to_string()
}

fn relatie() -> String {
    json!({"actie": "relatie_toevoegen", "gegevens": {"bedrijf": "Nieuwe klant B.V.", "code": "NIEUW"}}).to_string()
}

const ALLES_VRIJ: Rights = Rights {
    change: Level::Auto,
    delete: Level::Auto,
    send: Level::Ask,
    heavy: Level::Ask,
};

#[test]
fn every_write_tool_can_go_on_a_card() {
    let schrijven: BTreeSet<String> = EbMcp::routers()
        .list_all()
        .into_iter()
        .filter(|t| t.annotations.as_ref().and_then(|a| a.read_only_hint) != Some(true))
        .map(|t| t.name.to_string())
        .filter(|naam| !NOT_THROUGH_UITVOEREN.contains(&naam.as_str()))
        .collect();
    let acties: BTreeSet<String> = ACTIES.iter().map(|a| (*a).to_owned()).collect();
    assert_eq!(schrijven, acties);
    assert_eq!(acties.len(), ACTIES.len());
}

#[tokio::test]
async fn the_two_tools_exist_only_with_a_key() {
    let state = Arc::new(crate::state::testing::state_with(
        Default::default(),
        "http://127.0.0.1:9/v1/api/",
    ));
    let zonder = EbMcp::new(state.clone()).tool_names();
    assert!(
        !zonder
            .iter()
            .any(|t| t.starts_with("akkoord_v") || t.starts_with("akkoord_u"))
    );
    state.set_akkoord(Akkoord::new(Sleutel::new(SLEUTEL, DOEL, 0).unwrap()));
    let met: BTreeSet<String> = EbMcp::new(state).tool_names().into_iter().collect();
    let erbij: Vec<&String> = met.iter().filter(|t| !zonder.contains(t)).collect();
    assert_eq!(erbij, ["akkoord_uitvoeren", "akkoord_voorbeeld"]);
    let voorbeeld = EbMcp::routers().map["akkoord_voorbeeld"].attr.clone();
    assert_eq!(voorbeeld.annotations.unwrap().read_only_hint, Some(true));
}

/// The hard demand: at every level a preview reads and nothing else.
#[tokio::test]
async fn a_preview_sends_nothing_at_any_level() {
    let proef = Proef::new(Rights::OFF).await;
    let opdrachten = [wijzig(16, "4560"), verwijder(), relatie()];
    proef.nep.zet(
        "mutatie/gridtable",
        grid(
            &["id", "mutatieNr", "soort", "bedrag"],
            json!([[777, 16, "Geld uit", 1439.9]]),
        ),
    );
    for (rechten, ok, vrij) in [
        (Rights::OFF, false, [false, false, false]),
        (Rights::ASK, true, [false, false, false]),
        (Rights::AUTO, true, [true, false, true]),
        (ALLES_VRIJ, true, [true, true, true]),
    ] {
        proef.rechten(rechten);
        for (opdracht, vrij) in opdrachten.iter().zip(vrij) {
            let kaart = proef.voorbeeld(opdracht).await;
            assert_eq!(kaart["ok"], ok, "{rechten:?} {kaart}");
            if ok {
                assert_eq!(kaart["vrij"], vrij, "{rechten:?} {opdracht}");
            }
        }
    }
    assert_eq!(proef.nep.gezien(), []);
    assert!(proef.state.log.list().is_empty(), "no content in the log");
    assert!(proef.state.approvals.list().is_empty());
    assert!(proef.state.approvals.history(None).is_empty());
}

#[tokio::test]
async fn a_card_shows_the_old_and_the_new_value_and_the_yes_carries_it_out() {
    let proef = Proef::new(Rights::ASK).await;
    let opdracht = wijzig(16, "4560");
    let (kaart, bewijs) = proef.kaart(&opdracht).await;
    assert_eq!(kaart["soort"], "wijzigen");
    assert_eq!(kaart["titel"], "Mutatie 16 wijzigen (Geld uitgegeven)");
    assert!(kaart["onder"].as_str().unwrap().contains("Voorbeeld B.V."));
    assert!(kaart["kort"].as_str().unwrap().contains("16"));
    let rijen: Vec<Value> = kaart["delen"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["soort"] == "rijen")
        .flat_map(|d| d["items"].as_array().unwrap().clone())
        .collect();
    assert_eq!(rijen.len(), 1, "{kaart}");
    assert_eq!(rijen[0]["nr"], "mutatie 16");
    assert!(
        rijen[0]["oud"].as_str().unwrap().contains("4550"),
        "{kaart}"
    );
    assert!(
        rijen[0]["nieuw"].as_str().unwrap().contains("4560"),
        "{kaart}"
    );
    assert!(
        rijen[0]["nieuw"].as_str().unwrap().contains("€ 1.439,90"),
        "{kaart}"
    );
    assert_eq!(proef.nep.gezien(), []);

    let uitkomst = proef.uitvoeren(&opdracht, &kaart, &bewijs).await;
    assert_eq!(uitkomst["status"], "gedaan", "{uitkomst}");
    let gezien = proef.nep.gezien();
    assert_eq!(gezien.len(), 1);
    assert_eq!(gezien[0].0, "PUT mutatie");
    assert_eq!(gezien[0].1["mutatieRegels"][0]["tegenRekening"], 46);
    let historie = proef.state.approvals.history(None);
    assert_eq!(historie.len(), 1);
    assert_eq!(historie[0].status, Stand2::Done);
    assert_eq!(historie[0].decision, Some(approvals::Decision::Approved));
    assert!(proef.state.log.list().is_empty(), "no content in the log");
}

#[tokio::test]
async fn a_proof_that_does_not_hold_changes_nothing() {
    let proef = Proef::new(ALLES_VRIJ).await;
    let opdracht = wijzig(16, "4560");
    let (kaart, goed) = proef.kaart(&opdracht).await;
    let afdruk = kaart["vingerafdruk"].as_str().unwrap();
    let maak = |sleutel: &str, doel: &str, afdruk: &str, opdracht: &str, tot: u64| {
        bewijs::maak(
            sleutel,
            doel,
            afdruk,
            opdracht,
            tot,
            "00000000000000000000000000000abc",
        )
    };
    let tot = unix_nu() + 110;
    let andere_sleutel = "f".repeat(32);
    for (wat, bewijs) in [
        ("empty", String::new()),
        ("nonsense", "ja.hij.zei".to_owned()),
        (
            "another key",
            maak(&andere_sleutel, DOEL, afdruk, &opdracht, tot),
        ),
        (
            "another server",
            maak(SLEUTEL, "teams_verbleif_send", afdruk, &opdracht, tot),
        ),
        (
            "another card",
            maak(SLEUTEL, DOEL, &"0".repeat(64), &opdracht, tot),
        ),
        (
            "another change",
            maak(SLEUTEL, DOEL, afdruk, &wijzig(17, "4560"), tot),
        ),
        (
            "expired",
            maak(SLEUTEL, DOEL, afdruk, &opdracht, unix_nu() - 1),
        ),
        (
            "too far ahead",
            maak(SLEUTEL, DOEL, afdruk, &opdracht, unix_nu() + 86_400),
        ),
    ] {
        let uitkomst = proef.uitvoeren(&opdracht, &kaart, &bewijs).await;
        assert_eq!(uitkomst["status"], "mislukt", "{wat}: {uitkomst}");
    }
    // The right proof with another change than it was made for.
    let ander = proef.uitvoeren(&wijzig(17, "4560"), &kaart, &goed).await;
    assert_eq!(ander["status"], "mislukt", "{ander}");
    assert_eq!(proef.nep.gezien(), []);
    // Once is once.
    let eerste = proef.uitvoeren(&opdracht, &kaart, &goed).await;
    assert_eq!(eerste["status"], "gedaan", "{eerste}");
    let tweede = proef.uitvoeren(&opdracht, &kaart, &goed).await;
    assert_eq!(tweede["status"], "onbekend", "{tweede}");
    assert_eq!(proef.nep.gezien().len(), 1);
}

#[tokio::test]
async fn what_changed_after_the_card_stops_it() {
    let proef = Proef::new(Rights::ASK).await;
    let opdracht = wijzig(16, "4560");
    let (kaart, bewijs) = proef.kaart(&opdracht).await;
    // The same content gives the same fingerprint, and another booking changing does not matter.
    proef.nep.zet("mutatie/nr/17/model", mutatie(17, "Anders"));
    assert_eq!(
        proef.voorbeeld(&opdracht).await["vingerafdruk"],
        kaart["vingerafdruk"]
    );
    // A field the change does not touch counts too: the whole booking goes back to e-Boekhouden.
    let mut nu = mutatie(16, "Voorbeeldleverancier licenties");
    nu["mutatie"]["boekstuk"] = json!("INK-9");
    proef.nep.zet("mutatie/nr/16/model", nu);
    let uitkomst = proef.uitvoeren(&opdracht, &kaart, &bewijs).await;
    assert_eq!(uitkomst["status"], "gewijzigd", "{uitkomst}");
    assert_eq!(proef.nep.gezien(), []);
    assert!(proef.state.approvals.history(None).is_empty());
    // Another account with the same name of books: the yes was for this one.
    let (opnieuw, bewijs) = proef.kaart(&opdracht).await;
    assert_ne!(opnieuw["vingerafdruk"], kaart["vingerafdruk"]);
    let uitkomst = proef.uitvoeren(&opdracht, &opnieuw, &bewijs).await;
    assert_eq!(uitkomst["status"], "gedaan", "{uitkomst}");
}

#[tokio::test]
async fn an_unknown_outcome_is_never_tried_again() {
    for (antwoord, verwacht) in [
        (Antwoord::Fout(StatusCode::BAD_GATEWAY), "onbekend"),
        (Antwoord::Fout(StatusCode::GATEWAY_TIMEOUT), "onbekend"),
        (
            Antwoord::Fout(StatusCode::INTERNAL_SERVER_ERROR),
            "onbekend",
        ),
        (Antwoord::Fout(StatusCode::BAD_REQUEST), "mislukt"),
    ] {
        let proef = Proef::new(Rights::ASK).await;
        proef.nep.antwoordt(std::slice::from_ref(&antwoord));
        let opdracht = wijzig(16, "4560");
        let (kaart, bewijs) = proef.kaart(&opdracht).await;
        let uitkomst = proef.uitvoeren(&opdracht, &kaart, &bewijs).await;
        assert_eq!(uitkomst["status"], verwacht, "{antwoord:?} {uitkomst}");
        assert_eq!(proef.nep.gezien().len(), 1, "{antwoord:?}: sent once");
        let nog_eens = proef.uitvoeren(&opdracht, &kaart, &bewijs).await;
        assert_eq!(nog_eens["status"], "onbekend", "{nog_eens}");
        assert_eq!(proef.nep.gezien().len(), 1, "{antwoord:?}: not sent again");
    }
}

/// A change that takes longer than `akkoord` listens is followed to its end by EB MCP itself.
#[tokio::test]
async fn a_slow_change_is_unknown_and_gets_its_outcome_in_the_history() {
    let proef = Proef::new(Rights::ASK).await;
    proef
        .nep
        .antwoordt(&[Antwoord::Traag(UITVOEREN_MAX + Duration::from_secs(1))]);
    let opdracht = wijzig(16, "4560");
    let (kaart, bewijs) = proef.kaart(&opdracht).await;
    let uitkomst = proef.uitvoeren(&opdracht, &kaart, &bewijs).await;
    assert_eq!(uitkomst["status"], "onbekend", "{uitkomst}");
    let status = || proef.state.approvals.history(None)[0].status;
    assert_eq!(status(), Stand2::Running);
    for _ in 0..60 {
        if status() != Stand2::Running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(status(), Stand2::Done);
    assert_eq!(proef.nep.gezien().len(), 1);
}

/// Eighteen changes in one yes run one after the other, also when they come in at once.
#[tokio::test]
async fn many_changes_of_one_card_run_one_at_a_time() {
    let proef = Proef::new(Rights::ASK).await;
    let mut kaarten = Vec::new();
    for nr in 101..119 {
        proef.nep.zet(
            &format!("mutatie/nr/{nr}/model"),
            mutatie(nr, "Voorbeeldleverancier licenties"),
        );
        let opdracht = wijzig(nr, "4560");
        let (kaart, bewijs) = proef.kaart(&opdracht).await;
        kaarten.push((opdracht, kaart, bewijs));
    }
    let groepen: BTreeSet<String> = kaarten.iter().map(|k| k.1["groep"].to_string()).collect();
    assert_eq!(groepen.len(), 1, "{groepen:?}");
    // Nine at a time: together they make more calls than a minute allows.
    for negen in kaarten.chunks(9) {
        proef.state.client.nieuwe_minuut();
        let samen = negen
            .iter()
            .map(|(opdracht, kaart, bewijs)| proef.uitvoeren(opdracht, kaart, bewijs));
        for uitkomst in futures_util::future::join_all(samen).await {
            assert_eq!(uitkomst["status"], "gedaan", "{uitkomst}");
        }
    }
    assert_eq!(proef.nep.gezien().len(), 18);
}

/// Deleting says that it cannot be undone, and an action the source does not know is no preview.
#[tokio::test]
async fn a_card_warns_and_refuses_what_it_does_not_know() {
    let proef = Proef::new(ALLES_VRIJ).await;
    proef.nep.zet(
        "mutatie/gridtable",
        grid(
            &["id", "mutatieNr", "soort", "bedrag"],
            json!([[777, 16, "Geld uit", 1439.9]]),
        ),
    );
    let (kaart, _) = proef.kaart(&verwijder()).await;
    assert_eq!(kaart["soort"], "verwijderen");
    assert_eq!(
        kaart["delen"][0],
        json!({"soort": "let", "tekst": kaart::ONHERROEPELIJK})
    );
    for opdracht in [
        "geen json".to_owned(),
        json!({"actie": "mutatie_wijzigen"}).to_string(),
        json!({"actie": "mutaties", "gegevens": {}}).to_string(),
        json!({"actie": "akkoord_geven", "gegevens": {"voorstel_id": 1}}).to_string(),
        json!({"actie": "akkoord_uitvoeren", "gegevens": {}}).to_string(),
        json!({"actie": "relatie_toevoegen", "gegevens": {"bedrijf": "X", "code": "X", "verzonnen": 1}}).to_string(),
        json!({"actie": "relatie_toevoegen", "gegevens": {}, "extra": 1}).to_string(),
        json!({"actie": "mutatie_wijzigen", "gegevens": {"nr": 404, "omschrijving": "x"}}).to_string(),
        json!({"actie": "mutatie_wijzigen", "gegevens": {"nr": 16, "account": "Ander"}}).to_string(),
    ] {
        let kaart = proef.voorbeeld(&opdracht).await;
        assert_eq!(kaart["ok"], false, "{opdracht}");
        assert!(!kaart["fout"].as_str().unwrap().is_empty());
    }
    assert_eq!(proef.nep.gezien(), []);
}

/// Opening a message, a payment link and an ICP form does something at e-Boekhouden although it is a GET. The
/// door refuses them while a card is made, whatever a tool would do.
#[tokio::test]
async fn a_read_that_does_something_is_refused_while_a_card_is_made() {
    let proef = Proef::new(ALLES_VRIJ).await;
    let run = Run {
        id: 0,
        client: "test".into(),
        account: proef.state.accounts.get(proef.account).unwrap(),
        write: None,
    };
    for path in [
        "aangifte/pay/3",
        "icpopgave/2026/K1/3",
        "bericht/8",
        "incassobestand/create",
    ] {
        let call = stand::met(Stand::lezen(true), proef.mcp.lezer.lees(&run, path, &[])).await;
        assert!(!call.ok(), "{path}");
        assert_eq!(proef.nep.gezien(), [], "{path}");
    }
}

/// With `AKKOORD_ALLEEN` every other way to approve is closed, and what needs no approval still runs.
#[tokio::test]
async fn akkoord_alleen_closes_the_other_ways() {
    let regel =
        |code: &str| serde_json::from_str::<Value>(&wijzig(16, code)).unwrap()["gegevens"].clone();
    let roep = async |proef: &Proef, tool: &str, arguments: Value| {
        call(proef.state.clone(), tool, arguments).await
    };
    // Without the setting: the change waits, and the chat approves it, as before.
    let nu = Proef::met(Rights::ASK, |state| {
        state.set_chat_approval(true);
        state.set_chat_approval_danger(true);
    })
    .await;
    let (_, tekst) = roep(&nu, "mutatie_wijzigen", regel("4560")).await;
    assert!(tekst.contains("wacht"), "{tekst}");
    assert_eq!(nu.state.approvals.list().len(), 1);
    let (fout, tekst) = roep(
        &nu,
        "uitvoeren",
        json!({"actie": "mutatie_wijzigen", "gegevens": regel("4560")}),
    )
    .await;
    assert!(!fout, "{tekst}");
    assert_eq!(nu.nep.gezien().len(), 1, "{tekst}");

    let dicht = Proef::met(Rights::ASK, |state| {
        state.set_chat_approval(true);
        state.set_chat_approval_danger(true);
        state.set_akkoord_alleen(true);
    })
    .await;
    for (tool, arguments) in [
        ("mutatie_wijzigen", regel("4560")),
        (
            "uitvoeren",
            json!({"actie": "mutatie_wijzigen", "gegevens": regel("4560")}),
        ),
        (
            "akkoord_geven",
            json!({"voorstel_id": 1, "administratie": "Voorbeeld B.V.", "wijziging": "x", "details": ""}),
        ),
    ] {
        let (fout, tekst) = roep(&dicht, tool, arguments).await;
        assert!(fout, "{tool}: {tekst}");
        assert!(tekst.contains("klaarzetten"), "{tool}: {tekst}");
    }
    assert_eq!(dicht.nep.gezien(), []);
    assert!(dicht.state.approvals.list().is_empty());
    // The way that is left.
    let opdracht = wijzig(16, "4560");
    let (kaart, bewijs) = dicht.kaart(&opdracht).await;
    let uitkomst = dicht.uitvoeren(&opdracht, &kaart, &bewijs).await;
    assert_eq!(uitkomst["status"], "gedaan", "{uitkomst}");
    // What the account allows without approval runs as it did.
    dicht.rechten(Rights::AUTO);
    let (fout, tekst) = roep(&dicht, "mutatie_wijzigen", regel("4560")).await;
    assert!(!fout, "{tekst}");
    assert_eq!(dicht.nep.gezien().len(), 2);
}

/// The write tools that the tests of the tools themselves do not call through a client: each gets a card, sends
/// nothing for it, and goes out once with the proof.
#[tokio::test]
async fn the_other_write_tools_get_a_card_and_go_out_with_it() {
    let proef = Proef::new(ALLES_VRIJ).await;
    let zet = |path: &str, value: Value| proef.nep.zet(path, value);
    let factuur = json!({"id": 73, "nummer": "F00073", "relatieId": 3, "datum": "2026-12-01T00:00:00", "termijn": 14, "totaal": 121.0,
        "sjabloonId": 5, "inEx": "EX", "type": "V", "factuurtekst": "", "kenmerk": "", "verwerkt": false});
    zet("factuur/73", factuur.clone());
    zet("abonnement/73", {
        let mut abonnement = factuur;
        abonnement["nummer"] = json!("Hosting");
        abonnement
    });
    zet(
        "standaardfactuur/73",
        json!({"id": 73, "nummer": "Onderhoud", "sjabloonId": 5, "emailSjabloonId": 6, "inEx": "EX", "type": "V", "relatieId": 0}),
    );
    zet(
        "factuurextra/73",
        json!({"id": 73, "startDatum": {"year": 2026, "month": 11, "day": 11}, "expiratieDatum": {"year": 2026, "month": 12, "day": 11}, "per": "M"}),
    );
    zet(
        "factuuritem/griditems",
        json!([{"id": 9001, "omschrijving": "Werk", "aantal": 1, "prijs": 100.0, "prijsExcl": 100.0, "prijsIncl": 121.0, "btw": "HOOG_VERK_21", "btwCode": "HOOG_VERK_21", "grootboekId": 80, "index": 0}]),
    );
    zet(
        "factuur/normaal/gridtable",
        grid(
            &[
                "id",
                "nummer",
                "relatie",
                "datum",
                "bedragExcl",
                "bedragIncl",
                "verwerkt",
            ],
            json!([[
                73,
                "F00073",
                "Voorbeeldklant",
                "2026-12-01T00:00:00",
                100.0,
                121.0,
                null
            ]]),
        ),
    );
    zet("factuur/nextfactuurnummer", json!("F00074"));
    zet(
        "factuursetting",
        json!({"factuurSjabloonId": 5, "verwerken": false}),
    );
    zet("factuur/expiredabonnementencount", json!({"expired": 1}));
    zet(
        "abonnement/gridtable",
        grid(
            &["id", "nummer", "bedrijf", "expiratieDatum", "totaal"],
            json!([
                [74, "Later", "Klant B", "2027-02-01T00:00:00", 60.5],
                [73, "Hosting", "Klant A", "2026-12-11T00:00:00", 121.0]
            ]),
        ),
    );
    let relatie_3 = json!({"id": 3, "bedrijf": "Voorbeeldklant", "code": "VK", "plaats": "Utrecht", "bp": "B", "email": "oud@klant.example"});
    zet("relatie/3", relatie_3);
    zet(
        "user",
        json!({"id": 5, "email": "a@voorbeeld.example", "volledigeNaam": "A. Tester"}),
    );
    zet("offerte/nummer/next", json!("OF-8"));
    zet(
        "offertesjabloon/gridtable",
        grid(
            &["id", "naam", "inactief"],
            json!([[9, "Standaard", false]]),
        ),
    );
    zet(
        "offertestatus/gridtable",
        grid(
            &["id", "status"],
            json!([[11, "Ingevoerd"], [12, "Akkoord"]]),
        ),
    );
    zet(
        "offerte/7",
        json!({"id": 7, "nummer": "OF-7", "relatieId": 3, "datum": "2026-12-01T00:00:00", "vervalDatum": "2026-12-31T00:00:00", "totaalIncl": 121.0,
               "inEx": "EX", "statusId": 11, "sjabloonId": 9, "kenmerk": "", "notitie": "", "interneNotitie": "", "gebruikerId": 5}),
    );
    zet(
        "offerteregel/getbyofferteid/7",
        json!([{"id": 71, "omschrijving": "Ontwerp", "aantal": 1, "prijsExcl": 100.0, "prijsIncl": 121.0, "btwCode": "HOOG_VERK_21", "grootboekId": 80}]),
    );
    zet(
        "folder/5",
        json!({"id": 5, "naam": "bon.pdf", "soort": "F", "isDeleted": false, "koppelCount": 0}),
    );
    zet(
        "folder/5/koppel",
        json!({"koppelImport": [], "koppelMutatie": [], "koppelOfferte": [], "koppelRelatie": []}),
    );
    zet(
        "artikel/31",
        json!({"id": 31, "code": "UUR", "omschrijving": "Advies per uur", "groepId": 4, "eenheidId": 6, "inkoopPrijsExclusief": 0, "prijsExclusief": 100.0,
               "prijsInclusief": 121.0, "prijsLeading": "EX", "btw": "HOOG_VERK_21", "grootboekrekeningId": 80, "actief": 1, "inVoorraad": true, "datum": "2026-01-02T00:00:00"}),
    );
    zet("kostenplaats/GetByArtikelId/31", json!([]));
    zet("btwinfo/btwplichtig", json!(true));
    zet(
        "setting/administratie.use-voorraad",
        json!({"value": "False"}),
    );
    zet(
        "setting/administratie.use-kostenplaatsen",
        json!({"value": "False"}),
    );
    zet(
        "grootboekrekening/selectlist/actief/VWBAL",
        json!([{"id": 80, "code": "8000", "omschrijving": "Omzet"}]),
    );
    zet(
        "artikelgroep/4",
        json!({"id": 4, "code": "DIENST", "omschrijving": "Diensten"}),
    );
    zet(
        "eenheid/6",
        json!({"id": 6, "enkelvoud": "uur", "meervoud": "uren"}),
    );
    zet(
        "artikelgroep",
        json!([{"id": 4, "code": "DIENST", "omschrijving": "Diensten"}]),
    );
    zet(
        "eenheid",
        json!([{"id": 6, "enkelvoud": "uur", "meervoud": "uren"}]),
    );
    zet(
        "artikelgroep/gridtable",
        grid(
            &["id", "code", "omschrijving"],
            json!([[4, "DIENST", "Diensten"]]),
        ),
    );
    zet(
        "eenheid/gridtable",
        grid(
            &["id", "enkelvoud", "meervoud"],
            json!([[6, "uur", "uren"]]),
        ),
    );
    zet(
        "EmailSjabloonAb/6",
        json!({"id": 6, "naam": "Factuur", "subject": "Uw factuur", "body": "<p>Hierbij</p>", "vanNaam": "A", "vanEmail": "a@voorbeeld.example", "cc": "", "bcc": "", "voorFactuur": true}),
    );
    zet(
        "emailsjabloonab/forfactuur",
        json!([{"id": 6, "naam": "Factuur"}]),
    );
    zet(
        "factuursjabloon/active",
        json!([{"id": 5, "naam": "Standaard"}]),
    );
    zet(
        "factuursjabloon/gridtable",
        grid(
            &["id", "naam", "inactief", "type"],
            json!([[5, "Standaard", false, "E"]]),
        ),
    );
    zet(
        "factuursjabloon/5",
        json!({"id": 5, "naam": "Standaard", "inactief": false, "type": "E"}),
    );
    zet(
        "aanmaansjabloon/8",
        json!({"id": 8, "naam": "Herinnering", "soort": "E", "onderwerp": "Oud", "tekstEmail": "Tekst"}),
    );
    zet(
        "grootboekrekening/bankgiro",
        json!([{"id": 11, "code": "1010", "omschrijving": "Bank", "iban": "NL91ABNA0417164300"}]),
    );
    let gegevens = json!({"bedrijf": "Voorbeeld B.V.", "naam": "A", "contactpersoon": "A", "geslacht": "v", "adres": "Straat 1", "postcode": "1234 AB", "plaats": "Utrecht",
        "land": "Nederland", "telefoon": "030", "mobiel": "", "email": "oud@voorbeeld.example", "emailFactuur": "oud@voorbeeld.example", "fax": "", "website": "",
        "kvk": "", "obNummer": "", "btwId": "", "iban": "NL91ABNA0417164300", "bic": "ABNANL2A"});
    zet("administratie/mijngegevens", gegevens.clone());
    zet("skillsource/relatie/mijngegevens/factuuradres", gegevens);
    zet(
        "offertevoortgang/gridtable/7",
        grid(
            &["id", "datum", "medewerker", "soort", "onderwerp"],
            json!([[21, "2026-11-11T10:00:00", "A", "Telefoon", "Gebeld"]]),
        ),
    );
    zet(
        "offertevoortgang/getordefault/21",
        json!({"id": 21, "onderwerp": "Gebeld", "voortgangsoortId": 1}),
    );
    zet(
        "voortgangsoort/selectlist",
        json!([{"id": 1, "naam": "Telefoon"}]),
    );
    let regel = json!({"omschrijving": "Werk", "aantal": 1, "prijs": 100.0, "btw_code": "HOOG_VERK_21", "tegenrekening": "8000"});
    let id = |id: u64| json!({"id": id});
    // The tool, its arguments, and what the card has to say.
    let zaken: Vec<(&str, Value, &[&str])> = vec![
        (
            "factuur_wijzigen",
            json!({"id": 73, "kenmerk": "PO-9"}),
            &["F00073", "PO-9"],
        ),
        (
            "factuur_wijzigen",
            json!({"id": 73, "regels_wijzigen": [{"id": 9001, "prijs": 110.0}]}),
            &["€ 110,00", "€ 100,00"],
        ),
        ("factuur_crediteren", id(73), &["F00073", "Voorbeeldklant"]),
        ("factuur_verwerken", id(73), &["F00073", "€ 121,00"]),
        (
            "factuur_verwijderen",
            id(73),
            &["F00073", "Voorbeeldklant", "€ 121,00"],
        ),
        (
            "abonnement_toevoegen",
            json!({"relatie_id": 3, "naam": "Onderhoud", "per": "maand", "termijn": 14, "regels": [regel]}),
            &["Onderhoud", "Voorbeeldklant"],
        ),
        (
            "abonnement_wijzigen",
            json!({"id": 73, "per": "kwartaal"}),
            &["Hosting", "kwartaal", "maand"],
        ),
        (
            "abonnement_verwijderen",
            id(73),
            &["Hosting", "Voorbeeldklant"],
        ),
        (
            "abonnementen_factureren",
            json!({}),
            &["Klant A", "Hosting", "€ 121,00"],
        ),
        (
            "offerte_toevoegen",
            json!({"relatie_id": 3, "regels": [regel]}),
            &["volgende vrije nummer, nu OF-8", "Voorbeeldklant"],
        ),
        (
            "offerte_wijzigen",
            json!({"id": 7, "kenmerk": "K-2"}),
            &["OF-7", "K-2"],
        ),
        (
            "offerte_wijzigen",
            json!({"id": 7, "status_id": 12}),
            &["OF-7"],
        ),
        ("offerte_verwijderen", id(7), &["OF-7", "Voorbeeldklant"]),
        (
            "offerte_voortgang_wijzigen",
            json!({"offerte_id": 7, "id": 21, "onderwerp": "Teruggebeld"}),
            &["Gebeld", "Teruggebeld"],
        ),
        (
            "relatie_wijzigen",
            json!({"id": 3, "email": "nieuw@klant.example"}),
            &["oud@klant.example", "nieuw@klant.example"],
        ),
        ("relatie_verwijderen", id(3), &["Voorbeeldklant", "VK"]),
        (
            "archief_koppelen",
            json!({"bestand_id": 5, "mutatie_nr": 16}),
            &["bon.pdf", "mutatie 16"],
        ),
        (
            "archief_verwijderen",
            json!({"bestand_id": 5}),
            &["bon.pdf"],
        ),
        (
            "archief_uploaden",
            json!({"naam": "bon.pdf", "inhoud_base64": "JVBERi0xLjQgZWVu"}),
            &["bon.pdf", "bestanden"],
        ),
        (
            "artikel_toevoegen",
            json!({"code": "SEO", "omschrijving": "Zoeken", "prijs": 50.0, "btw_code": "HOOG_VERK_21", "tegenrekening": "8000", "groep_id": 4, "eenheid_id": 6}),
            &["SEO", "€ 50,00"],
        ),
        (
            "artikel_wijzigen",
            json!({"id": 31, "prijs": 110.0}),
            &["UUR", "€ 100,00", "€ 110,00"],
        ),
        ("artikel_verwijderen", id(31), &["UUR", "€ 100,00"]),
        (
            "artikelgroep_toevoegen",
            json!({"code": "NIEUW", "omschrijving": "Nieuw"}),
            &["NIEUW"],
        ),
        (
            "artikelgroep_wijzigen",
            json!({"id": 4, "omschrijving": "Advies"}),
            &["Diensten", "Advies"],
        ),
        ("artikelgroep_verwijderen", id(4), &["DIENST"]),
        (
            "eenheid_toevoegen",
            json!({"enkelvoud": "dag", "meervoud": "dagen"}),
            &["dagen"],
        ),
        (
            "eenheid_wijzigen",
            json!({"id": 6, "meervoud": "uurtjes"}),
            &["uren", "uurtjes"],
        ),
        ("eenheid_verwijderen", id(6), &["uren"]),
        (
            "standaardfactuur_toevoegen",
            json!({"naam": "Maand", "regels": [regel]}),
            &["Maand"],
        ),
        (
            "standaardfactuur_wijzigen",
            json!({"id": 73, "naam": "Groot onderhoud"}),
            &["Onderhoud", "Groot onderhoud"],
        ),
        ("standaardfactuur_verwijderen", id(73), &["Onderhoud"]),
        (
            "emailsjabloon_toevoegen",
            json!({"naam": "Nieuw", "onderwerp": "Dag", "bericht": "Hallo", "van_naam": "A", "van_email": "a@voorbeeld.example"}),
            &["Hallo", "a@voorbeeld.example"],
        ),
        (
            "emailsjabloon_wijzigen",
            json!({"id": 6, "onderwerp": "Factuur van ons"}),
            &["Uw factuur", "Factuur van ons"],
        ),
        ("emailsjabloon_verwijderen", id(6), &["Uw factuur"]),
        (
            "sjabloon_toevoegen",
            json!({"soort": "aanmaan", "naam": "Streng", "onderwerp": "Betaal", "bericht": "Nu"}),
            &["Streng", "Betaal"],
        ),
        (
            "sjabloon_wijzigen",
            json!({"soort": "aanmaan", "id": 8, "onderwerp": "Nieuw onderwerp"}),
            &["Oud", "Nieuw onderwerp"],
        ),
        (
            "sjabloon_verwijderen",
            json!({"soort": "aanmaan", "id": 8}),
            &["Herinnering"],
        ),
        (
            "bedrijfsgegevens_wijzigen",
            json!({"email": "nieuw@voorbeeld.example"}),
            &["oud@voorbeeld.example", "nieuw@voorbeeld.example"],
        ),
        (
            "factuuradres_wijzigen",
            json!({"email": "nieuw@voorbeeld.example"}),
            &["oud@voorbeeld.example", "nieuw@voorbeeld.example"],
        ),
    ];
    let mut mis = Vec::new();
    for (actie, gegevens, woorden) in zaken {
        proef.state.client.nieuwe_minuut();
        let opdracht = json!({"actie": actie, "gegevens": gegevens}).to_string();
        let voor = proef.nep.gezien().len();
        let kaart = proef.voorbeeld(&opdracht).await;
        bewaar(actie, &kaart);
        if kaart["ok"] != true {
            mis.push(format!("{actie}: {}", kaart["fout"]));
            continue;
        }
        assert_eq!(
            proef.nep.gezien().len(),
            voor,
            "{actie}: a preview sends nothing"
        );
        let tekst = kaart.to_string();
        for woord in woorden {
            if !tekst.contains(woord) {
                mis.push(format!("{actie}: no {woord:?} in {tekst}"));
            }
        }
        let bewijs = bewijs_voor(&kaart, &opdracht);
        let uitkomst = proef.uitvoeren(&opdracht, &kaart, &bewijs).await;
        // Whatever the stand-in answers, the change went out, and it is never told as "nothing happened".
        let weg = proef.nep.gezien().len() - voor;
        if weg == 0 || !["gedaan", "onbekend"].contains(&uitkomst["status"].as_str().unwrap()) {
            mis.push(format!("{actie}: {weg} sent, {uitkomst}"));
        }
    }
    assert!(mis.is_empty(), "{}", mis.join("\n"));
}

/// A file that goes along is on the card, and the yes is for that file: another content under the same name stops
/// it.
#[tokio::test]
async fn an_attachment_is_part_of_the_yes() {
    let proef = Proef::new(Rights::ASK).await;
    let boeking = |inhoud: &str| {
        json!({"actie": "mutatie_toevoegen", "gegevens": {
            "soort": "geld_uitgegeven", "datum": "2026-11-06", "rekening": "1010", "omschrijving": "Parkeren",
            "regels": [{"tegenrekening": "4550", "bedrag": 2.5}], "bijlage_naam": "bon.pdf", "bijlage_base64": inhoud}})
        .to_string()
    };
    let (een, twee) = (boeking("JVBERi0xLjQgZWVu"), boeking("JVBERi0xLjQgdHdl"));
    let (kaart, _) = proef.kaart(&een).await;
    let (ander, bewijs) = proef.kaart(&twee).await;
    assert_ne!(kaart["vingerafdruk"], ander["vingerafdruk"]);
    let bestanden: Vec<&Value> = kaart["delen"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["soort"] == "bestanden")
        .collect();
    assert_eq!(bestanden.len(), 1, "{kaart}");
    assert!(
        bestanden[0]["items"][0]
            .as_str()
            .unwrap()
            .contains("bon.pdf")
    );
    // Booked, but the file did not come along: done, and it says what is missing.
    proef.nep.antwoordt(&[
        Antwoord::Json(json!({"mutNr": 3908, "mutId": 4770877556u64})),
        Antwoord::Fout(StatusCode::BAD_REQUEST),
    ]);
    let uitkomst = proef.uitvoeren(&twee, &ander, &bewijs).await;
    assert_eq!(uitkomst["status"], "gedaan", "{uitkomst}");
    let tekst = uitkomst["tekst"].as_str().unwrap();
    assert!(
        tekst.contains("3908") && tekst.contains("Let op"),
        "{tekst}"
    );
    // Booked, and then the line goes dead: nobody knows about the file.
    let (kaart, bewijs) = proef.kaart(&een).await;
    proef.nep.antwoordt(&[
        Antwoord::Json(json!({"mutNr": 3909, "mutId": 4770877557u64})),
        Antwoord::Fout(StatusCode::BAD_GATEWAY),
    ]);
    let uitkomst = proef.uitvoeren(&een, &kaart, &bewijs).await;
    assert_eq!(uitkomst["status"], "onbekend", "{uitkomst}");
    assert!(
        uitkomst["tekst"].as_str().unwrap().contains("3909"),
        "{uitkomst}"
    );
}

/// A call that was given up before its turn starts nothing.
#[tokio::test]
async fn a_call_given_up_starts_no_change() {
    let proef = Proef::new(Rights::ASK).await;
    let opdracht = wijzig(16, "4560");
    let (kaart, bewijs) = proef.kaart(&opdracht).await;
    let beurt = proef.state.akkoord().unwrap().beurt.clone();
    let bezet = beurt.lock_owned().await;
    let weg = tokio::time::timeout(
        Duration::from_millis(100),
        proef.uitvoeren(&opdracht, &kaart, &bewijs),
    )
    .await;
    assert!(weg.is_err(), "it waits for its turn");
    drop(bezet);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(proef.nep.gezien(), []);
}

/// Rights taken away after the card, and an account that is gone, stop the change.
#[tokio::test]
async fn rights_taken_away_after_the_card_stop_it() {
    let proef = Proef::new(Rights::ASK).await;
    let opdracht = wijzig(16, "4560");
    let (kaart, bewijs) = proef.kaart(&opdracht).await;
    proef.rechten(Rights::OFF);
    let uitkomst = proef.uitvoeren(&opdracht, &kaart, &bewijs).await;
    assert_eq!(uitkomst["status"], "mislukt", "{uitkomst}");
    assert_eq!(proef.nep.gezien(), []);
}

/// Two payments of one relatie on one card: the first changes the list the second was read from, and the second
/// still goes. A change to the invoice it pays does stop it.
#[test]
fn only_the_rows_a_change_names_count() {
    let lijst = |saldi: [f64; 2], ook: &str| Lezing {
        path: "openpost/gridtable/openpost".into(),
        query: vec![("relatieId".into(), "3".into())],
        json: grid(
            &["id", "factuur", "openstaand", "omschrijving"],
            json!([[1001, "F1", saldi[0], "a"], [1002, "F2", saldi[1], ook]]),
        ),
    };
    let gegevens = json!({"betalingen": [{"factuur": "F2", "bedrag": 50}]});
    let deel = |l: Lezing| gelezen_deel(&[l], &gegevens, false);
    let eerst = deel(lijst([100.0, 50.0], "b"));
    assert_eq!(eerst.len(), 1);
    assert_eq!(eerst, deel(lijst([0.0, 50.0], "b")));
    assert_ne!(eerst, deel(lijst([100.0, 40.0], "b")));
    assert_ne!(eerst, deel(lijst([100.0, 50.0], "anders")));
    // A change that reaches further counts the whole list.
    let alles = |l: Lezing| gelezen_deel(&[l], &gegevens, true);
    assert_ne!(
        alles(lijst([100.0, 50.0], "b")),
        alles(lijst([0.0, 50.0], "b"))
    );
}

/// Two new invoices on one card get the same number proposed; the first one uses it up. The second still goes.
#[tokio::test]
async fn the_next_free_number_is_not_part_of_the_yes() {
    let proef = Proef::new(Rights::ASK).await;
    proef.nep.zet("factuur/nextfactuurnummer", json!("F00009"));
    proef.nep.zet(
        "factuursetting",
        json!({"factuurSjabloonId": 5, "verwerken": false}),
    );
    proef.nep.zet(
        "relatie/3",
        json!({"id": 3, "bedrijf": "Voorbeeldklant", "code": "VK", "termijn": 14}),
    );
    let opdracht = json!({"actie": "factuur_toevoegen", "gegevens": {"relatie_id": 3, "datum": "2026-12-01", "regels": [{"omschrijving": "Werk", "aantal": 1, "prijs": 100.0, "btw_code": "HOOG_VERK_21", "tegenrekening": "8000"}]}}).to_string();
    let (kaart, bewijs) = proef.kaart(&opdracht).await;
    let tekst = kaart["delen"].to_string();
    assert!(
        tekst.contains("eerstvolgende vrije nummer, nu F00009"),
        "{kaart}"
    );
    assert!(
        tekst.contains("Voorbeeldklant"),
        "the relatie has its name: {kaart}"
    );
    assert!(
        !kaart["titel"].as_str().unwrap().contains("F00009"),
        "{kaart}"
    );
    proef.nep.zet("factuur/nextfactuurnummer", json!("F00010"));
    proef
        .nep
        .antwoordt(&[Antwoord::Json(json!({"id": 900, "nummer": "F00010"}))]);
    let uitkomst = proef.uitvoeren(&opdracht, &kaart, &bewijs).await;
    assert_eq!(uitkomst["status"], "gedaan", "{uitkomst}");
    assert!(
        uitkomst["tekst"].as_str().unwrap().contains("F00010"),
        "{uitkomst}"
    );
}

/// What `akkoord` hands over and gets back is in no line of the log, whatever comes of it.
#[tokio::test]
async fn nothing_of_a_change_is_in_the_log() {
    static REGELS: Mutex<Vec<String>> = Mutex::new(Vec::new());
    struct Vang;
    impl log::Log for Vang {
        fn enabled(&self, _: &log::Metadata) -> bool {
            true
        }
        fn log(&self, record: &log::Record) {
            REGELS
                .lock()
                .unwrap()
                .push(format!("{} {}", record.target(), record.args()));
        }
        fn flush(&self) {}
    }
    log::set_logger(&Vang).expect("no other test sets the logger");
    log::set_max_level(log::LevelFilter::Trace);
    let proef = Proef::new(Rights::ASK).await;
    proef
        .nep
        .zet("mutatie/nr/16/model", mutatie(16, "Oudgeheim7731"));
    let opdracht = json!({"actie": "mutatie_wijzigen", "gegevens": {"nr": 16, "omschrijving": "Nieuwgeheim7731"}}).to_string();
    let (kaart, bewijs) = proef.kaart(&opdracht).await;
    proef.voorbeeld(&opdracht.replace("16", "404")).await;
    proef
        .uitvoeren(&opdracht, &kaart, "fout.Bewijsgeheim7731.x")
        .await;
    proef.nep.antwoordt(&[
        Antwoord::Fout(StatusCode::BAD_GATEWAY),
        Antwoord::Json(json!(true)),
    ]);
    let uitkomst = proef.uitvoeren(&opdracht, &kaart, &bewijs).await;
    assert_eq!(uitkomst["status"], "onbekend", "{uitkomst}");
    let (kaart, bewijs) = proef.kaart(&opdracht).await;
    let uitkomst = proef.uitvoeren(&opdracht, &kaart, &bewijs).await;
    assert_eq!(uitkomst["status"], "gedaan", "{uitkomst}");
    let regels = REGELS.lock().unwrap().clone();
    assert!(regels.iter().any(|r| r.contains("akkoord_uitvoeren")));
    let fout: Vec<&String> = regels.iter().filter(|r| r.contains("geheim7731")).collect();
    assert!(fout.is_empty(), "{fout:?}");
    assert!(!regels.iter().any(|r| r.contains(SLEUTEL)));
    // Only the start of a fingerprint.
    let afdruk = kaart["vingerafdruk"].as_str().unwrap();
    assert!(!regels.iter().any(|r| r.contains(&afdruk[..9])));
}

/// Calls a tool over HTTP, the way a client reaches it: whether it answered with an error, and its text.
async fn call(state: Arc<AppState>, tool: &str, arguments: Value) -> (bool, String) {
    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mcp = crate::mcp::router(state, Arc::new(std::sync::RwLock::new(TOKEN.to_owned())));
    tokio::spawn(async move { axum::serve(listener, mcp).await.unwrap() });
    let http = reqwest::Client::new();
    let post = async |body: Value, session: Option<String>| {
        let mut request = http
            .post(format!("http://127.0.0.1:{port}{}", crate::mcp::PATH))
            .bearer_auth(TOKEN)
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-06-18")
            .json(&body);
        if let Some(session) = session {
            request = request.header("mcp-session-id", session);
        }
        request.send().await.unwrap()
    };
    let init = post(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "title": "Claude", "version": "1"}}}), None).await;
    let session = init
        .headers()
        .get("mcp-session-id")
        .map(|v| v.to_str().unwrap().to_owned());
    post(
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        session.clone(),
    )
    .await;
    let body = post(json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": {"name": tool, "arguments": arguments}}), session)
        .await
        .text()
        .await
        .unwrap();
    let answer = body
        .lines()
        .map(|l| l.strip_prefix("data:").unwrap_or(l))
        .filter_map(|d| serde_json::from_str::<Value>(d.trim()).ok())
        .find(|v| v.get("id").is_some())
        .unwrap_or_else(|| panic!("no answer in {body}"));
    (
        answer["result"]["isError"] == true,
        answer["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
    )
}
